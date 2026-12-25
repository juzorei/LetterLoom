//! IMAP synchronization over TLS (rustls).
//!
//! Network access is isolated in this module. Scripted duplex sessions exercise
//! the IMAP exchange without contacting a mail provider.

use std::collections::{BTreeMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{bail, Context, Result};
use async_imap::imap_proto::{AttributeValue, MailboxDatum, Response, Status};
use async_imap::types::Flag;
use async_imap::{Authenticator, Session};
use serde::Serialize;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::TcpStream;
use tokio::time::timeout;
use tokio_rustls::rustls::pki_types::ServerName;
use tokio_rustls::rustls::{ClientConfig, RootCertStore};
use tokio_rustls::TlsConnector;

use crate::config::{AccountConfig, Config, Credential};
use crate::db::{Database, NewMessage};
use crate::mime::parse_message;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
const IO_TIMEOUT: Duration = Duration::from_secs(60);
const LOGOUT_TIMEOUT: Duration = Duration::from_secs(10);

/// Result of synchronizing one folder.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SyncReport {
    pub account: String,
    pub folder: String,
    pub uidvalidity: i64,
    pub last_uid: u32,
    /// Number of new UIDs requested in this run.
    pub fetched: usize,
    /// Number of messages parsed and stored in this run.
    pub stored: usize,
    /// Messages that were skipped (expunged, missing body or unparseable MIME).
    pub skipped: usize,
    /// Number of stored messages whose flags were refreshed from the server.
    pub flags_updated: usize,
    /// Number of local messages deleted because their UID was missing on the
    /// server (`--prune`).
    pub pruned: usize,
    /// True when a UIDVALIDITY change forced a folder reset before syncing.
    pub uidvalidity_reset: bool,
    /// Human-readable warnings collected while syncing.
    pub warnings: Vec<String>,
}

/// Selects configured accounts: one by exact name, or all accounts.
pub fn select_accounts<'a>(
    config: &'a Config,
    name: Option<&str>,
) -> Result<Vec<&'a AccountConfig>> {
    match name {
        Some(name) => match config.account(name) {
            Some(account) => Ok(vec![account]),
            None => {
                let available = config
                    .accounts
                    .iter()
                    .map(|a| a.name.as_str())
                    .collect::<Vec<_>>()
                    .join(", ");
                bail!(
                    "account '{name}' is not defined in config (available accounts: {})",
                    if available.is_empty() {
                        "none".to_string()
                    } else {
                        available
                    }
                )
            }
        },
        None => Ok(config.accounts.iter().collect()),
    }
}

/// Computes the UID SEARCH expression for messages newer than `last_uid`.
/// Returns `None` when no larger UID can exist.
pub fn next_uid_search(last_uid: u32) -> Option<String> {
    last_uid.checked_add(1).map(|next| format!("UID {next}:*"))
}

/// Filters server-returned UIDs to those strictly greater than `last_uid`,
/// sorted ascending, de-duplicated and optionally truncated to `limit`.
///
/// The explicit `> last_uid` filter matters: per RFC 3501, `UID n:*` always
/// includes the last message of the mailbox even when its UID is below `n`.
pub fn filter_uids_to_fetch<I>(uids: I, last_uid: u32, limit: Option<usize>) -> Vec<u32>
where
    I: IntoIterator<Item = u32>,
{
    let mut selected: Vec<u32> = uids.into_iter().filter(|uid| *uid > last_uid).collect();
    selected.sort_unstable();
    selected.dedup();
    if let Some(limit) = limit {
        selected.truncate(limit);
    }
    selected
}

fn flag_to_string(flag: &Flag<'_>) -> String {
    match flag {
        Flag::Seen => "\\Seen".to_string(),
        Flag::Answered => "\\Answered".to_string(),
        Flag::Flagged => "\\Flagged".to_string(),
        Flag::Deleted => "\\Deleted".to_string(),
        Flag::Draft => "\\Draft".to_string(),
        Flag::Recent => "\\Recent".to_string(),
        Flag::MayCreate => "\\*".to_string(),
        Flag::Custom(value) => value.to_string(),
    }
}

/// Formats IMAP flags into a space-separated string for storage.
pub fn format_flags<'a, I>(flags: I) -> String
where
    I: IntoIterator<Item = Flag<'a>>,
{
    flags
        .into_iter()
        .map(|flag| flag_to_string(&flag))
        .collect::<Vec<_>>()
        .join(" ")
}

/// Normalizes a whitespace-separated flag list: sorts tokens and removes
/// duplicates (`"\\Seen  \\Flagged \\Seen"` -> `"\\Flagged \\Seen"`).
fn normalize_flags(flags: &str) -> String {
    let mut tokens: Vec<&str> = flags.split_whitespace().collect();
    tokens.sort_unstable();
    tokens.dedup();
    tokens.join(" ")
}

/// Compares two flag lists as case-insensitive token sets. IMAP flags are
/// case-insensitive and servers may return them in any order.
fn same_flag_set(left: &str, right: &str) -> bool {
    fn canonical(flags: &str) -> Vec<String> {
        let mut tokens: Vec<String> = flags
            .split_whitespace()
            .map(|token| token.to_ascii_lowercase())
            .collect();
        tokens.sort_unstable();
        tokens.dedup();
        tokens
    }
    canonical(left) == canonical(right)
}

/// Converts `(uid, flags)` fetch results from the server into a UID-sorted,
/// de-duplicated list. Entries without a UID (unsolicited or malformed
/// responses) are ignored; for duplicate UIDs the last entry wins.
pub fn parse_uid_flags<I>(responses: I) -> Vec<(u32, String)>
where
    I: IntoIterator<Item = (Option<u32>, String)>,
{
    let mut by_uid: BTreeMap<u32, String> = BTreeMap::new();
    for (uid, flags) in responses {
        if let Some(uid) = uid {
            by_uid.insert(uid, normalize_flags(&flags));
        }
    }
    by_uid.into_iter().collect()
}

/// Computes which already stored messages need a `flags` update to match the
/// server state. Only local UIDs that are present on the server with a
/// different flag set are returned, ordered by UID. Remote-only UIDs are new
/// messages handled by the regular fetch path and are ignored here.
pub fn plan_flag_updates(local: &[(u32, String)], remote: &[(u32, String)]) -> Vec<(u32, String)> {
    let local_by_uid: BTreeMap<u32, &str> = local
        .iter()
        .map(|(uid, flags)| (*uid, flags.as_str()))
        .collect();
    let remote_by_uid: BTreeMap<u32, &str> = remote
        .iter()
        .map(|(uid, flags)| (*uid, flags.as_str()))
        .collect();
    let mut updates = Vec::new();
    for (uid, remote_flags) in remote_by_uid {
        match local_by_uid.get(&uid) {
            Some(local_flags) if same_flag_set(local_flags, remote_flags) => {}
            Some(_) => updates.push((uid, normalize_flags(remote_flags))),
            None => {}
        }
    }
    updates
}

/// Returns locally stored UIDs that are no longer present on the server,
/// sorted ascending.
///
/// Safety rule: when `remote_uids` is empty, nothing is pruned. An empty
/// server response can mean that the mailbox state could not be reported
/// properly; deleting the entire local folder in that case would be
/// destructive. Consequently `--prune` never empties a folder whose server
/// copy is reported as empty.
pub fn uids_to_prune(local_uids: &[u32], remote_uids: &[u32]) -> Vec<u32> {
    if remote_uids.is_empty() {
        return Vec::new();
    }
    let remote: HashSet<u32> = remote_uids.iter().copied().collect();
    let local: HashSet<u32> = local_uids.iter().copied().collect();
    let mut prune: Vec<u32> = local
        .into_iter()
        .filter(|uid| !remote.contains(uid))
        .collect();
    prune.sort_unstable();
    prune
}

/// These errors occur only after a matching tagged completion. Optional
/// commands may warn and continue; any other error must end the session.
#[derive(Debug, thiserror::Error)]
enum UnusableReply {
    #[error("{0} was rejected by the server")]
    Rejected(String),
    #[error("UID SEARCH completed without a SEARCH response")]
    MissingSearch,
    #[error("UID SEARCH returned invalid UID 0")]
    ZeroUid,
}

/// async-imap 0.12's uid_search and FETCH streams stop even on NO or BAD.
/// Only use the collected data after this command's own tagged OK.
async fn checked_command<T>(
    session: &mut Session<T>,
    command: &str,
    mut collect: impl FnMut(&Response<'_>),
) -> Result<()>
where
    T: AsyncRead + AsyncWrite + Unpin + std::fmt::Debug + Send,
{
    timeout(IO_TIMEOUT, async {
        let request = session.run_command(command).await?;
        let mut rejected = false;
        while let Some(response) = session.read_response().await? {
            match response.parsed() {
                Response::Data {
                    status: Status::Bye,
                    ..
                } => bail!("server closed the session during {command}"),
                Response::Data {
                    status: Status::No | Status::Bad,
                    ..
                } => {
                    // Drain through the tagged completion before reusing the session.
                    rejected = true;
                }
                Response::Done { tag, status, .. } if tag == &request => {
                    if *status != Status::Ok || rejected {
                        bail!(UnusableReply::Rejected(command.to_owned()));
                    }
                    return Ok(());
                }
                data => collect(data),
            }
        }
        bail!("connection closed before {command} completed")
    })
    .await
    .with_context(|| format!("{command} timed out"))?
}

async fn checked_uid_search<T>(session: &mut Session<T>, query: &str) -> Result<Vec<u32>>
where
    T: AsyncRead + AsyncWrite + Unpin + std::fmt::Debug + Send,
{
    let mut uids = None;
    checked_command(session, &format!("UID SEARCH {query}"), |response| {
        if let Response::MailboxData(MailboxDatum::Search(ids)) = response {
            uids.get_or_insert_with(Vec::new).extend_from_slice(ids);
        }
    })
    .await?;
    let uids = uids.context(UnusableReply::MissingSearch)?;
    if uids.contains(&0) {
        bail!(UnusableReply::ZeroUid);
    }
    Ok(uids)
}

fn fetch_uid(attrs: &[AttributeValue<'_>]) -> Option<u32> {
    let mut ids = attrs.iter().filter_map(|attr| match attr {
        AttributeValue::Uid(id) => Some(*id),
        _ => None,
    });
    let id = ids.next()?;
    (id != 0 && ids.next().is_none()).then_some(id)
}

fn fetch_flags(attrs: &[AttributeValue<'_>]) -> Option<String> {
    attrs.iter().find_map(|attr| match attr {
        AttributeValue::Flags(flags) => {
            Some(format_flags(flags.iter().map(|f| Flag::from(f.as_ref()))))
        }
        _ => None,
    })
}

async fn fetch_message<T>(session: &mut Session<T>, uid: u32) -> Result<Option<(Vec<u8>, String)>>
where
    T: AsyncRead + AsyncWrite + Unpin + std::fmt::Debug + Send,
{
    let command = format!("UID FETCH {uid} (UID FLAGS BODY.PEEK[])");
    let mut message = None;
    checked_command(session, &command, |response| {
        let Response::Fetch(_, attrs) = response else {
            return;
        };
        if message.is_some() || fetch_uid(attrs) != Some(uid) {
            return;
        }
        // Fetch::body() also accepts partial BODY[]<offset> responses.
        let body = attrs.iter().find_map(|attr| match attr {
            AttributeValue::BodySection {
                section: None,
                index: None,
                data: Some(data),
            } if !data.is_empty() => Some(data),
            _ => None,
        });
        if let Some(body) = body {
            message = Some((body.to_vec(), fetch_flags(attrs).unwrap_or_default()));
        }
    })
    .await?;
    Ok(message)
}

async fn fetch_remote_uid_flags<T>(session: &mut Session<T>) -> Result<Vec<(u32, String)>>
where
    T: AsyncRead + AsyncWrite + Unpin + std::fmt::Debug + Send,
{
    let mut fetches = Vec::new();
    checked_command(session, "UID FETCH 1:* (UID FLAGS)", |response| {
        if let Response::Fetch(_, attrs) = response {
            if let Some(flags) = fetch_flags(attrs) {
                fetches.push((fetch_uid(attrs), flags));
            }
        }
    })
    .await?;
    Ok(parse_uid_flags(fetches))
}

/// SASL authenticator for the IMAP `XOAUTH2` mechanism.
pub struct XOAuth2Authenticator<'a> {
    username: &'a str,
    access_token: &'a str,
}

impl<'a> XOAuth2Authenticator<'a> {
    pub fn new(username: &'a str, access_token: &'a str) -> Self {
        Self {
            username,
            access_token,
        }
    }

    fn initial_response(&self) -> String {
        format!(
            "user={}\x01auth=Bearer {}\x01\x01",
            self.username, self.access_token
        )
    }
}

impl Authenticator for XOAuth2Authenticator<'_> {
    type Response = Vec<u8>;

    fn process(&mut self, challenge: &[u8]) -> Self::Response {
        if challenge.is_empty() {
            self.initial_response().into_bytes()
        } else {
            // A non-empty challenge after the initial response is an error
            // from the server (typically base64 JSON). An empty reply lets the
            // server fail the exchange instead of retrying authentication.
            Vec::new()
        }
    }
}

/// Uses the *ring* crypto provider, which builds without external toolchains
/// (important for Windows). rustls 0.23.48+ deprecates it because it lacks
/// post-quantum key exchange; that is acceptable for LetterLoom 1.0.
#[allow(deprecated)]
fn tls_crypto_provider() -> Arc<tokio_rustls::rustls::crypto::CryptoProvider> {
    Arc::new(tokio_rustls::rustls::crypto::ring::default_provider())
}

async fn connect_session(
    account: &AccountConfig,
    credential: &Credential,
) -> Result<Session<tokio_rustls::client::TlsStream<TcpStream>>> {
    if !account.imap_tls {
        bail!(
            "account '{}': imap_tls = false is not supported; LetterLoom 1.0 requires IMAP over TLS (implicit TLS, usually port 993)",
            account.name
        );
    }

    let host = account.imap_host.as_str();
    let port = account.imap_port;
    tracing::debug!(account = %account.name, host, port, "connecting to IMAP server");

    let tcp = timeout(CONNECT_TIMEOUT, TcpStream::connect((host, port)))
        .await
        .with_context(|| format!("IMAP connection to {host}:{port} timed out"))?
        .with_context(|| {
            format!(
                "failed to connect to IMAP server {host}:{port} for account '{}'",
                account.name
            )
        })?;
    let _ = tcp.set_nodelay(true);

    let mut roots = RootCertStore::empty();
    roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    let provider = tls_crypto_provider();
    let tls_config = ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .context("failed to configure TLS protocol versions for IMAP")?
        .with_root_certificates(roots)
        .with_no_client_auth();
    let connector = TlsConnector::from(Arc::new(tls_config));
    let server_name = ServerName::try_from(account.imap_host.clone())
        .with_context(|| format!("invalid IMAP hostname '{host}' for TLS"))?;

    let tls_stream = timeout(CONNECT_TIMEOUT, connector.connect(server_name, tcp))
        .await
        .with_context(|| format!("TLS handshake with IMAP server {host}:{port} timed out"))?
        .with_context(|| {
            format!(
                "TLS handshake with IMAP server {host}:{port} failed (certificate or protocol error)"
            )
        })?;

    let mut client = async_imap::Client::new(tls_stream);
    let greeting = timeout(CONNECT_TIMEOUT, client.read_response())
        .await
        .with_context(|| format!("timed out waiting for IMAP greeting from {host}:{port}"))?
        .with_context(|| format!("failed to read IMAP greeting from {host}:{port}"))?;
    if greeting.is_none() {
        bail!("IMAP server {host}:{port} closed the connection before sending a greeting");
    }

    let session = match credential {
        Credential::Password(password) => timeout(
            CONNECT_TIMEOUT,
            client.login(account.username.as_str(), password),
        )
        .await
        .with_context(|| format!("IMAP login to {host}:{port} timed out"))?
        .map_err(|(err, _client)| err)
        .with_context(|| {
            format!(
                "IMAP login failed for account '{}' (check username, password and server settings)",
                account.name
            )
        })?,
        Credential::AccessToken(token) => {
            let authenticator = XOAuth2Authenticator::new(account.username.as_str(), token);
            timeout(
                CONNECT_TIMEOUT,
                client.authenticate("XOAUTH2", authenticator),
            )
            .await
            .with_context(|| format!("IMAP XOAUTH2 authentication to {host}:{port} timed out"))?
            .map_err(|(err, _client)| err)
            .with_context(|| {
                format!(
                    "IMAP XOAUTH2 authentication failed for account '{}' (check the OAuth2 access token and server settings)",
                    account.name
                )
            })?
        }
    };
    Ok(session)
}

/// Synchronizes one configured account (all its folders, or just
/// `folder_override`) and returns one report per folder.
///
/// Progress (`uidvalidity`, `last_uid`) never passes an unprocessed UID.
/// Later messages can still be stored after a local MIME parse failure.
pub fn sync_account(
    db: &mut Database,
    account: &AccountConfig,
    folder_override: Option<&str>,
    limit: Option<usize>,
    prune: bool,
) -> Result<Vec<SyncReport>> {
    if limit == Some(0) {
        bail!("--limit must be at least 1");
    }
    let credential = account.credential()?;
    let account_id = db.upsert_account(account)?;

    let folders: Vec<String> = match folder_override {
        Some(folder) => vec![folder.to_string()],
        None => account.folders.clone(),
    };
    if folders.is_empty() {
        bail!("account '{}' has no folders to sync", account.name);
    }

    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .context("failed to start async runtime for IMAP")?;
    runtime.block_on(sync_account_async(
        db,
        account_id,
        account,
        &credential,
        &folders,
        limit,
        prune,
    ))
}

async fn sync_account_async(
    db: &mut Database,
    account_id: i64,
    account: &AccountConfig,
    credential: &Credential,
    folders: &[String],
    limit: Option<usize>,
    prune: bool,
) -> Result<Vec<SyncReport>> {
    let mut session = connect_session(account, credential).await?;
    let mut reports = Vec::with_capacity(folders.len());
    for folder in folders {
        let report =
            sync_folder(&mut session, db, account_id, account, folder, limit, prune).await?;
        reports.push(report);
    }
    let _ = timeout(LOGOUT_TIMEOUT, session.logout()).await;
    Ok(reports)
}

async fn sync_folder<T>(
    session: &mut Session<T>,
    db: &mut Database,
    account_id: i64,
    account: &AccountConfig,
    folder_name: &str,
    limit: Option<usize>,
    prune: bool,
) -> Result<SyncReport>
where
    T: AsyncRead + AsyncWrite + Unpin + std::fmt::Debug + Send,
{
    let folder = db.get_or_create_folder(account_id, folder_name)?;

    let mailbox = timeout(IO_TIMEOUT, session.examine(folder_name))
        .await
        .with_context(|| format!("IMAP EXAMINE '{folder_name}' timed out"))?
        .with_context(|| {
            format!(
                "IMAP EXAMINE failed for folder '{folder_name}' (account '{}'); check that the folder exists",
                account.name
            )
        })?;

    // UIDVALIDITY change invalidates every stored UID in this folder.
    let mut uidvalidity = folder.uidvalidity;
    let mut uidvalidity_reset = false;
    if let Some(remote_uidvalidity) = mailbox.uid_validity.map(i64::from) {
        if remote_uidvalidity != folder.uidvalidity {
            tracing::debug!(
                account = %account.name,
                folder = folder_name,
                old = folder.uidvalidity,
                new = remote_uidvalidity,
                "UIDVALIDITY changed; resetting folder"
            );
            db.reset_folder(folder.id, remote_uidvalidity)?;
            uidvalidity = remote_uidvalidity;
            uidvalidity_reset = true;
        }
    }
    let mut last_uid: u32 = if uidvalidity_reset {
        0
    } else {
        u32::try_from(folder.last_uid).unwrap_or(0)
    };

    let selected_uids = match next_uid_search(last_uid) {
        None => Vec::new(),
        Some(search_query) => {
            let found = checked_uid_search(session, &search_query)
                .await
                .with_context(|| {
                    format!(
                        "IMAP UID SEARCH failed in folder '{folder_name}' (account '{}')",
                        account.name
                    )
                })?;
            // Apply the limit to successful imports, not to SEARCH results.
            filter_uids_to_fetch(found, last_uid, None)
        }
    };

    let already_stored = db.stored_uids_after(folder.id, last_uid)?;
    let mut fetched = 0usize;
    let mut stored = 0usize;
    let mut skipped = 0usize;
    let mut warnings: Vec<String> = Vec::new();

    for uid in selected_uids {
        if !already_stored.contains(&uid) {
            if limit == Some(stored) {
                break;
            }
            fetched += 1;
            let Some((body, flags)) = fetch_message(session, uid).await.with_context(|| {
                format!(
                    "IMAP UID FETCH {uid} failed in folder '{folder_name}' (account '{}')",
                    account.name
                )
            })?
            else {
                warnings.push(format!(
                    "UID {uid}: no matching body; stopped fetching new mail for retry"
                ));
                skipped += 1;
                break;
            };
            let parsed = match parse_message(&body) {
                Ok(parsed) => parsed,
                Err(err) => {
                    warnings.push(format!(
                        "UID {uid}: could not parse MIME ({err}); will retry on next sync"
                    ));
                    skipped += 1;
                    continue;
                }
            };
            let new_message = NewMessage::from_parsed(account_id, folder.id, uid, flags, &parsed);
            db.upsert_message(&new_message).with_context(|| {
                format!("failed to store message UID {uid} in folder '{folder_name}'")
            })?;
            stored += 1;
        }
        // Catch up through previously saved UIDs only when no gap remains.
        if skipped == 0 {
            last_uid = uid;
            db.update_folder_progress(folder.id, uidvalidity, i64::from(last_uid))?;
        }
    }

    // A rejected optional command only warrants a warning. On a disconnect
    // or timeout, abort before sending any further command on this session.
    let mut flags_updated = 0usize;
    let mut pruned = 0usize;
    match fetch_remote_uid_flags(session).await {
        Ok(remote_flags) => {
            let local_flags = db.folder_message_flags(folder.id)?;
            let updates = plan_flag_updates(&local_flags, &remote_flags);
            flags_updated = db.apply_flag_updates(folder.id, &updates)?;

            if prune {
                match checked_uid_search(session, "ALL").await {
                    Err(err) if err.is::<UnusableReply>() => {
                        warnings.push(format!("prune skipped in '{folder_name}': {err:#}"))
                    }
                    Err(err) => {
                        return Err(err)
                            .with_context(|| format!("prune interrupted in '{folder_name}'"))
                    }
                    Ok(uids) if uids.is_empty() && !local_flags.is_empty() => {
                        warnings.push(format!(
                            "prune skipped: server reported no messages in folder '{folder_name}', local messages kept"
                        ));
                    }
                    Ok(uids) => {
                        let local: Vec<u32> = local_flags.iter().map(|(uid, _)| *uid).collect();
                        let to_prune = uids_to_prune(&local, &uids);
                        if !to_prune.is_empty() {
                            pruned = db.delete_messages_by_uid(folder.id, &to_prune)?;
                        }
                    }
                }
            }
        }
        Err(err) if err.is::<UnusableReply>() => {
            warnings.push(format!(
                "could not refresh flags from server ({err:#}); flag updates{} skipped",
                if prune { " and prune" } else { "" }
            ));
        }
        Err(err) => {
            return Err(err).with_context(|| format!("flag refresh interrupted in '{folder_name}'"))
        }
    }

    Ok(SyncReport {
        account: account.name.clone(),
        folder: folder_name.to_string(),
        uidvalidity,
        last_uid,
        fetched,
        stored,
        skipped,
        flags_updated,
        pruned,
        uidvalidity_reset,
        warnings,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    struct SyncOutcome {
        report: Result<SyncReport>,
        commands: Vec<String>,
        uids: Vec<u32>,
        cursor: i64,
    }

    fn body(uid: u32) -> String {
        let mail = format!("Subject: Test {uid}\r\n\r\nmail");
        format!(
            "* 3 FETCH (UID {uid} FLAGS () BODY[] {{{}}}\r\n{mail})\r\n",
            mail.len()
        )
    }

    // The flags response is deliberately incomplete: it cannot prove that UID 2 is gone.
    async fn scripted_sync(search: &str, fetch_three: &str, prune: Option<&str>) -> SyncOutcome {
        let mut db = Database::open_in_memory().unwrap();
        scripted_sync_with_db(&mut db, search, fetch_three, prune, None).await
    }

    const FLAGS_REPLY: &str = "* 1 FETCH (UID 1 FLAGS (\\Seen))\r\n";

    async fn scripted_sync_with_db(
        db: &mut Database,
        search: &str,
        fetch_three: &str,
        prune: Option<&str>,
        limit: Option<usize>,
    ) -> SyncOutcome {
        scripted_sync_with_flags(db, search, fetch_three, prune, limit, FLAGS_REPLY).await
    }

    async fn scripted_sync_with_flags(
        db: &mut Database,
        search: &str,
        fetch_three: &str,
        prune: Option<&str>,
        limit: Option<usize>,
        flags: &str,
    ) -> SyncOutcome {
        use tokio::io::{duplex, AsyncBufReadExt, AsyncWriteExt, BufReader};
        let (stream, server) = duplex(4096);
        let serve = async {
            let mut server = BufReader::new(server);
            server.write_all(b"* OK ready\r\n").await.unwrap();
            let mut commands = Vec::new();
            let mut line = String::new();
            while server.read_line(&mut line).await.unwrap() != 0 {
                let (tag, command) = line.trim_end().split_once(' ').unwrap();
                commands.push(command.to_owned());
                let reply = match command {
                    s if s.starts_with("LOGIN ") => "".to_string(),
                    "SELECT \"INBOX\"" | "EXAMINE \"INBOX\"" => {
                        "* OK [UIDVALIDITY 42] valid\r\n".into()
                    }
                    "UID SEARCH UID 3:*" => search.into(),
                    s if s.starts_with("UID FETCH 3 ") => fetch_three.into(),
                    s if s.starts_with("UID FETCH 4 ") => body(4),
                    s if s.starts_with("UID FETCH 5 ") => body(5),
                    "UID FETCH 1:* (UID FLAGS)" => flags.into(),
                    "UID SEARCH ALL" => prune.expect("unexpected prune").to_string(),
                    _ => panic!("unexpected IMAP command: {command}"),
                };
                if command == "UID SEARCH ALL"
                    || reply.contains("{tag}")
                    || reply.ends_with("EOF")
                    || reply.ends_with("TIMEOUT")
                {
                    server
                        .write_all(
                            reply
                                .trim_end_matches("EOF")
                                .trim_end_matches("TIMEOUT")
                                .replace("{tag}", tag)
                                .as_bytes(),
                        )
                        .await
                        .unwrap();
                    if reply.ends_with("EOF") {
                        break;
                    }
                } else {
                    server
                        .write_all(format!("{reply}{tag} OK done\r\n").as_bytes())
                        .await
                        .unwrap();
                }
                line.clear();
            }
            commands
        };
        let sync = async {
            let mut client = async_imap::Client::new(stream);
            let connection: &mut async_imap::Connection<_> = &mut client;
            connection.read_response().await.unwrap().unwrap();
            let mut session = client.login("test", "dummy").await.unwrap();
            let account = test_account();
            let id = db.upsert_account(&account).unwrap();
            let folder = db.get_or_create_folder(id, "INBOX").unwrap();
            if folder.uidvalidity == 0 {
                db.update_folder_progress(folder.id, 42, 2).unwrap();
                let parsed = parse_message(b"Subject: Seed\r\n\r\nmail").unwrap();
                for uid in [1, 2] {
                    db.upsert_message(&NewMessage::from_parsed(
                        id,
                        folder.id,
                        uid,
                        String::new(),
                        &parsed,
                    ))
                    .unwrap();
                }
            }
            let report = sync_folder(
                &mut session,
                db,
                id,
                &account,
                "INBOX",
                limit,
                prune.is_some(),
            )
            .await;
            let cursor = db.folder_state(id, "INBOX").unwrap().unwrap().last_uid;
            let uids = db
                .folder_message_flags(folder.id)
                .unwrap()
                .into_iter()
                .map(|(uid, _)| uid)
                .collect();
            (report, cursor, uids)
        };
        let (commands, (report, cursor, uids)) = tokio::join!(serve, sync);
        SyncOutcome {
            report,
            commands,
            uids,
            cursor,
        }
    }

    #[tokio::test(start_paused = true)]
    async fn sync_reads_without_marking_mail_seen() {
        let result = scripted_sync("* SEARCH 3\r\n", &body(3), None).await;
        assert_eq!(result.report.unwrap().stored, 1);
        assert!(result.commands.iter().any(|s| s == "EXAMINE \"INBOX\""));
        assert!(result
            .commands
            .iter()
            .any(|s| s == "UID FETCH 3 (UID FLAGS BODY.PEEK[])"));
    }

    #[tokio::test(start_paused = true)]
    async fn sync_only_stores_the_requested_uid_once() {
        let responses = format!(
            "{}* 3 FETCH (UID 3 FLAGS ())\r\n{}{}{}",
            body(99),
            body(7).replace("UID 7 ", ""),
            body(3),
            body(3)
        );
        let result = scripted_sync("* SEARCH 3\r\n", &responses, None).await;
        let report = result.report.unwrap();
        assert_eq!(result.cursor, 3);
        assert_eq!(result.uids, [1, 2, 3]);
        assert_eq!((report.last_uid, report.stored, report.skipped), (3, 1, 0));
    }

    #[tokio::test(start_paused = true)]
    async fn sync_stops_before_missing_or_unusable_uid_even_when_a_later_uid_exists() {
        for data in [
            "",
            "* 3 FETCH (UID 3 FLAGS ())\r\n",
            "* 3 FETCH (UID 3 BODY[] NIL)\r\n",
            &body(99),
            &body(3).replace("UID 3 ", ""),
            "* 3 FETCH (UID 3 BODY[] \"\")\r\n",
        ] {
            let result = scripted_sync("* SEARCH 3 4\r\n", data, None).await;
            let report = result.report.unwrap();
            assert_eq!(result.cursor, 2, "{data:?}");
            assert_eq!(result.uids, [1, 2]);
            assert_eq!((report.last_uid, report.stored, report.skipped), (2, 0, 1));
            assert!(!report.warnings.is_empty());
        }
    }

    #[tokio::test(start_paused = true)]
    async fn partial_body_is_not_a_complete_message_even_at_offset_zero() {
        for section in ["BODY[]<0>", "BODY[]<20>", "BODY[TEXT]"] {
            let fragment = body(3).replace("BODY[]", section);
            let result = scripted_sync("* SEARCH 3 4\r\n", &fragment, None).await;
            assert_eq!(result.cursor, 2, "{section}");
            assert_eq!(result.uids, [1, 2]);
            assert_eq!(result.report.unwrap().stored, 0);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn fetch_requires_a_matching_tagged_ok_before_persisting() {
        for end in [
            "{tag} NO rejected\r\n",
            "{tag} BAD rejected\r\n",
            "other OK done\r\n{tag} NO failed\r\n",
            "* BYE abort\r\n{tag} OK done\r\n",
            "EOF",
            "other OK done\r\nTIMEOUT",
        ] {
            let result =
                scripted_sync("* SEARCH 3 4\r\n", &format!("{}{end}", body(3)), None).await;
            assert_eq!(result.cursor, 2, "{end:?}");
            assert_eq!(result.uids, [1, 2]);
            assert!(result.report.is_err(), "{end:?}");
            assert!(result.commands.last().unwrap().starts_with("UID FETCH 3 "));
        }
    }

    #[tokio::test(start_paused = true)]
    async fn invalid_mime_does_not_starve_later_mail_or_consume_the_limit() {
        let mut db = Database::open_in_memory().unwrap();
        let search = "* SEARCH 3 4 5\r\n";
        let bad = "* 3 FETCH (UID 3 BODY[] {8}\r\nbroken\r\n)\r\n";
        assert!(parse_message(b"broken\r\n").is_err());
        let first = scripted_sync_with_db(&mut db, search, bad, None, Some(1)).await;
        assert_eq!(first.uids, [1, 2, 4]);
        assert_eq!(first.cursor, 2);
        let report = first.report.unwrap();
        assert_eq!((report.fetched, report.stored, report.skipped), (2, 1, 1));
        assert!(!report.warnings.is_empty());

        let second = scripted_sync_with_db(&mut db, search, bad, None, Some(1)).await;
        assert_eq!(second.uids, [1, 2, 4, 5]);
        assert_eq!(second.cursor, 2);
        assert!(!second
            .commands
            .iter()
            .any(|s| s.starts_with("UID FETCH 4 ")));
        assert_eq!(second.report.unwrap().stored, 1);

        let fixed = scripted_sync_with_db(&mut db, search, &body(3), None, Some(1)).await;
        assert_eq!(fixed.uids, [1, 2, 3, 4, 5]);
        assert_eq!(fixed.cursor, 5);
        let report = fixed.report.unwrap();
        assert_eq!((report.fetched, report.stored, report.skipped), (1, 1, 0));
    }

    #[tokio::test(start_paused = true)]
    async fn prune_rejects_any_search_result_containing_uid_zero() {
        for reply in [
            "* SEARCH 0\r\n{tag} OK done\r\n",
            "* SEARCH 1\r\n* SEARCH 0\r\n{tag} OK done\r\n",
        ] {
            let result = scripted_sync("* SEARCH\r\n", "", Some(reply)).await;
            assert_eq!(result.uids, [1, 2]);
            let report = result.report.unwrap();
            assert_eq!(report.pruned, 0);
            assert!(!report.warnings.is_empty());
        }
    }

    #[tokio::test(start_paused = true)]
    async fn incomplete_incremental_search_cannot_skip_a_uid() {
        for reply in [
            "* SEARCH 4\r\n{tag} NO partial\r\n",
            "* SEARCH 0 4\r\n{tag} OK done\r\n",
        ] {
            let result = scripted_sync(reply, "", None).await;
            assert_eq!(result.cursor, 2);
            assert_eq!(result.uids, [1, 2]);
            assert!(result.report.is_err());
            assert_eq!(result.commands.last().unwrap(), "UID SEARCH UID 3:*");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn rejected_flag_refresh_neither_updates_flags_nor_runs_prune() {
        let mut db = Database::open_in_memory().unwrap();
        let result = scripted_sync_with_flags(
            &mut db,
            "* SEARCH\r\n",
            "",
            Some("* SEARCH 1\r\n{tag} OK done\r\n"),
            None,
            &format!("{FLAGS_REPLY}{{tag}} NO failed\r\n"),
        )
        .await;
        assert_eq!(result.commands.last().unwrap(), "UID FETCH 1:* (UID FLAGS)");
        assert_eq!(result.uids, [1, 2]);
        let report = result.report.unwrap();
        assert_eq!((report.flags_updated, report.pruned), (0, 0));
        assert!(!report.warnings.is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn interrupted_flag_refresh_aborts_the_session_before_prune() {
        for end in ["* BYE closing\r\n{tag} OK done\r\n", "EOF", "TIMEOUT"] {
            let mut db = Database::open_in_memory().unwrap();
            let result = scripted_sync_with_flags(
                &mut db,
                "* SEARCH\r\n",
                "",
                Some("* SEARCH 1\r\n{tag} OK done\r\n"),
                None,
                &format!("{FLAGS_REPLY}{end}"),
            )
            .await;
            assert_eq!(result.commands.last().unwrap(), "UID FETCH 1:* (UID FLAGS)");
            assert!(result.report.is_err(), "{end:?}");
            assert_eq!(result.uids, [1, 2]);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn interrupted_prune_aborts_the_session_without_deleting_mail() {
        for end in ["EOF", "", "* BYE closing\r\n{tag} OK done\r\n"] {
            let reply = format!("* SEARCH 1\r\n{end}");
            let result = scripted_sync("* SEARCH\r\n", "", Some(&reply)).await;
            assert_eq!(result.uids, [1, 2], "{reply:?}");
            assert!(result.report.is_err(), "{reply:?}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn prune_keeps_local_mail_without_a_confirmed_nonempty_search() {
        for reply in [
            "* SEARCH 1\r\n{tag} NO failed\r\n",
            "* SEARCH 1\r\n{tag} BAD failed\r\n",
            "* SEARCH 1\r\n* NO incomplete\r\n{tag} OK done\r\n",
            "* SEARCH 1\r\nother OK unrelated\r\n{tag} NO failed\r\n",
            "{tag} OK done\r\n",
            "* SEARCH\r\n{tag} OK done\r\n",
        ] {
            let result = scripted_sync("* SEARCH\r\n", "", Some(reply)).await;
            let report = result.report.unwrap();
            assert_eq!(result.uids, [1, 2], "{reply:?}");
            assert_eq!(report.pruned, 0);
            assert!(!report.warnings.is_empty(), "{reply:?}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn prune_uses_all_search_results_instead_of_partial_flags() {
        let result = scripted_sync(
            "* SEARCH\r\n",
            "",
            Some("* SEARCH 2\r\n* SEARCH 5\r\n{tag} OK done\r\n"),
        )
        .await;
        assert_eq!(result.report.unwrap().pruned, 1);
        assert_eq!(result.uids, [2]);
    }

    #[test]
    fn uid_search_starts_after_last_uid() {
        assert_eq!(next_uid_search(0).as_deref(), Some("UID 1:*"));
        assert_eq!(next_uid_search(41).as_deref(), Some("UID 42:*"));
        assert_eq!(next_uid_search(u32::MAX), None);
    }

    #[test]
    fn filters_out_old_uids_sorts_dedups_and_limits() {
        // 10 is returned by a server for "UID 11:*" per RFC 3501; it must be dropped.
        let selected = filter_uids_to_fetch([15, 3, 11, 10, 15, 12], 10, None);
        assert_eq!(selected, vec![11, 12, 15]);

        let limited = filter_uids_to_fetch([15, 11, 12], 10, Some(2));
        assert_eq!(limited, vec![11, 12]);

        assert!(filter_uids_to_fetch([1, 2, 10], 10, None).is_empty());
        assert!(filter_uids_to_fetch([], 0, Some(5)).is_empty());
    }

    #[test]
    fn formats_flags_for_storage() {
        let flags = [
            Flag::from("\\Seen"),
            Flag::from("\\Flagged"),
            Flag::from("$Important"),
        ];
        assert_eq!(format_flags(flags), "\\Seen \\Flagged $Important");
        assert_eq!(format_flags(std::iter::empty::<Flag<'_>>()), "");
    }

    #[test]
    fn selects_accounts_by_name_or_all() {
        let config = Config::from_toml_str(
            r#"
[[accounts]]
name = "personal"
email = "me@example.com"
imap_host = "imap.example.com"
smtp_host = "smtp.example.com"
username = "me@example.com"
password_env = "PERSONAL_PASSWORD"

[[accounts]]
name = "work"
email = "work@example.com"
imap_host = "imap.example.org"
smtp_host = "smtp.example.org"
username = "work@example.org"
password_env = "WORK_PASSWORD"
"#,
        )
        .unwrap();
        assert_eq!(select_accounts(&config, None).unwrap().len(), 2);
        assert_eq!(
            select_accounts(&config, Some("work")).unwrap()[0].name,
            "work"
        );
        let err = select_accounts(&config, Some("missing"))
            .unwrap_err()
            .to_string();
        assert!(err.contains("missing"));
        assert!(err.contains("personal"));
    }

    fn test_account() -> AccountConfig {
        AccountConfig {
            name: "personal".to_string(),
            email: "me@example.com".to_string(),
            imap_host: "imap.invalid".to_string(),
            imap_port: 993,
            imap_tls: true,
            smtp_host: "smtp.invalid".to_string(),
            smtp_port: 465,
            smtp_tls: true,
            username: "me@example.com".to_string(),
            password_env: "LETTERLOOM_NEVER_SET_PASSWORD".to_string(),
            oauth2: None,
            folders: vec!["INBOX".to_string()],
        }
    }

    #[test]
    fn zero_limit_is_rejected_before_any_network_access() {
        let mut db = Database::open_in_memory().unwrap();
        let account = test_account();
        let err = sync_account(&mut db, &account, None, Some(0), false).unwrap_err();
        assert!(err.to_string().contains("at least 1"));
    }

    #[test]
    fn xoauth2_authenticator_sends_bearer_and_rejects_error_challenge() {
        let mut auth = XOAuth2Authenticator::new("me@example.com", "ya29.secret-token");
        assert_eq!(
            auth.process(&[]),
            b"user=me@example.com\x01auth=Bearer ya29.secret-token\x01\x01".to_vec()
        );
        assert!(auth.process(b"{\"status\":\"400\"}").is_empty());
        assert!(auth.process(b"bad challenge").is_empty());
    }

    #[test]
    fn parse_uid_flags_sorts_normalizes_and_skips_missing_uid() {
        let parsed = parse_uid_flags([
            (Some(5), "\\Seen  \\Flagged".to_string()),
            (None, "\\Deleted".to_string()),
            (Some(2), String::new()),
            (Some(5), "\\Seen".to_string()),
        ]);
        // Sorted by UID; duplicate entries keep the last value; no-UID entries are dropped.
        assert_eq!(parsed, vec![(2, String::new()), (5, "\\Seen".to_string())]);

        assert_eq!(
            parse_uid_flags([(Some(1), "\\Seen \\Flagged \\Seen".to_string())]),
            vec![(1, "\\Flagged \\Seen".to_string())]
        );
        assert!(parse_uid_flags([]).is_empty());
    }

    #[test]
    fn plan_flag_updates_only_returns_changed_stored_uids() {
        let local = vec![
            (1, "\\Seen".to_string()),
            (2, String::new()),
            (3, "\\Answered".to_string()),
            (4, "\\Seen \\Flagged".to_string()),
            (5, "\\seen".to_string()),
        ];
        let remote = vec![
            (1, "\\Seen".to_string()),
            (2, "\\Seen \\Flagged".to_string()),
            (3, "\\Answered".to_string()),
            (4, "\\Flagged \\Seen".to_string()),
            (5, "\\Seen".to_string()),
            (6, "\\Seen".to_string()),
        ];
        // 1, 3, 4 (order only), 5 (case only) and remote-only 6 produce no update.
        assert_eq!(
            plan_flag_updates(&local, &remote),
            vec![(2, "\\Flagged \\Seen".to_string())]
        );

        // A cleared flag set is propagated as an empty string.
        let cleared = vec![(1, String::new())];
        assert_eq!(
            plan_flag_updates(&local, &cleared),
            vec![(1, String::new())]
        );
        assert!(plan_flag_updates(&local, &[]).is_empty());
        assert!(plan_flag_updates(&[], &remote).is_empty());
    }

    #[test]
    fn uids_to_prune_lists_missing_local_uids_but_never_prunes_on_empty_remote() {
        assert_eq!(uids_to_prune(&[1, 2, 3, 2], &[2, 4]), vec![1, 3]);
        assert_eq!(uids_to_prune(&[1, 2], &[1, 2]), Vec::<u32>::new());
        assert!(uids_to_prune(&[], &[1, 2]).is_empty());

        // Safety rule: an empty server response must not delete the folder.
        assert!(uids_to_prune(&[1, 2, 3], &[]).is_empty());
    }

    #[test]
    fn sync_report_serializes_for_json_output() {
        let report = SyncReport {
            account: "personal".to_string(),
            folder: "INBOX".to_string(),
            uidvalidity: 42,
            last_uid: 7,
            fetched: 3,
            stored: 2,
            skipped: 1,
            flags_updated: 4,
            pruned: 0,
            uidvalidity_reset: false,
            warnings: vec!["sample warning".to_string()],
        };
        let value = serde_json::to_value(&report).unwrap();
        assert_eq!(value["account"], "personal");
        assert_eq!(value["folder"], "INBOX");
        assert_eq!(value["uidvalidity"], 42);
        assert_eq!(value["last_uid"], 7);
        assert_eq!(value["fetched"], 3);
        assert_eq!(value["stored"], 2);
        assert_eq!(value["skipped"], 1);
        assert_eq!(value["flags_updated"], 4);
        assert_eq!(value["pruned"], 0);
        assert_eq!(value["uidvalidity_reset"], false);
        assert_eq!(value["warnings"][0], "sample warning");
    }
}

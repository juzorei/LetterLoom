//! IMAP synchronization over TLS (rustls).
//!
//! Network access is isolated in this module; UID selection and flag/date
//! handling are pure functions covered by unit tests. Real IMAP behavior can
//! only be verified against a live mailbox.

use std::sync::Arc;
use std::time::Duration;

use anyhow::{bail, Context, Result};
use async_imap::types::Flag;
use async_imap::{Authenticator, Session};
use futures_util::TryStreamExt;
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
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyncReport {
    pub account: String,
    pub folder: String,
    pub uidvalidity: i64,
    pub last_uid: u32,
    /// Number of new UIDs selected for fetching in this run.
    pub fetched: usize,
    /// Number of messages parsed and stored in this run.
    pub stored: usize,
    /// Messages that were skipped (expunged, missing body or unparseable MIME).
    pub skipped: usize,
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
/// Progress (`uidvalidity`, `last_uid`) is committed after every stored or
/// skipped message, so an interrupted sync resumes without re-fetching
/// already-processed UIDs.
pub fn sync_account(
    db: &mut Database,
    account: &AccountConfig,
    folder_override: Option<&str>,
    limit: Option<usize>,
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
    ))
}

async fn sync_account_async(
    db: &mut Database,
    account_id: i64,
    account: &AccountConfig,
    credential: &Credential,
    folders: &[String],
    limit: Option<usize>,
) -> Result<Vec<SyncReport>> {
    let mut session = connect_session(account, credential).await?;
    let outcome: Result<Vec<SyncReport>> = async {
        let mut reports = Vec::with_capacity(folders.len());
        for folder in folders {
            let report = sync_folder(&mut session, db, account_id, account, folder, limit).await?;
            reports.push(report);
        }
        Ok(reports)
    }
    .await;
    let _ = timeout(LOGOUT_TIMEOUT, session.logout()).await;
    outcome
}

async fn sync_folder<T>(
    session: &mut Session<T>,
    db: &mut Database,
    account_id: i64,
    account: &AccountConfig,
    folder_name: &str,
    limit: Option<usize>,
) -> Result<SyncReport>
where
    T: AsyncRead + AsyncWrite + Unpin + std::fmt::Debug + Send,
{
    let folder = db.get_or_create_folder(account_id, folder_name)?;

    let mailbox = timeout(IO_TIMEOUT, session.select(folder_name))
        .await
        .with_context(|| format!("IMAP SELECT '{folder_name}' timed out"))?
        .with_context(|| {
            format!(
                "IMAP SELECT failed for folder '{folder_name}' (account '{}'); check that the folder exists",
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
            let found: std::collections::HashSet<u32> =
                timeout(IO_TIMEOUT, session.uid_search(&search_query))
                    .await
                    .with_context(|| format!("IMAP UID SEARCH in '{folder_name}' timed out"))?
                    .with_context(|| {
                        format!(
                            "IMAP UID SEARCH failed in folder '{folder_name}' (account '{}')",
                            account.name
                        )
                    })?;
            filter_uids_to_fetch(found, last_uid, limit)
        }
    };

    let fetched = selected_uids.len();
    let mut stored = 0usize;
    let mut skipped = 0usize;
    let mut warnings: Vec<String> = Vec::new();

    db.update_folder_progress(folder.id, uidvalidity, i64::from(last_uid))?;

    for uid in selected_uids {
        let fetch_query = "(UID FLAGS RFC822)";
        let fetches: Vec<async_imap::types::Fetch> = {
            let stream = timeout(IO_TIMEOUT, session.uid_fetch(uid.to_string(), fetch_query))
                .await
                .with_context(|| format!("IMAP UID FETCH {uid} in '{folder_name}' timed out"))?
                .with_context(|| {
                    format!(
                        "IMAP UID FETCH {uid} failed in folder '{folder_name}' (account '{}')",
                        account.name
                    )
                })?;
            timeout(IO_TIMEOUT, stream.try_collect::<Vec<_>>())
                .await
                .with_context(|| {
                    format!("IMAP UID FETCH {uid} in '{folder_name}' timed out while reading")
                })?
                .with_context(|| {
                    format!("IMAP UID FETCH {uid} failed while reading in folder '{folder_name}'")
                })?
        };

        if fetches.is_empty() {
            warnings.push(format!(
                "UID {uid}: server returned no data (message may have been expunged); skipped"
            ));
            skipped += 1;
            last_uid = last_uid.max(uid);
            db.update_folder_progress(folder.id, uidvalidity, i64::from(last_uid))?;
            continue;
        }

        for fetch in fetches {
            let item_uid = fetch.uid.unwrap_or(uid);
            let Some(body) = fetch.body() else {
                warnings.push(format!(
                    "UID {item_uid}: response has no RFC822 body; skipped"
                ));
                skipped += 1;
                last_uid = last_uid.max(item_uid);
                db.update_folder_progress(folder.id, uidvalidity, i64::from(last_uid))?;
                continue;
            };

            match parse_message(body) {
                Ok(parsed) => {
                    let flags = format_flags(fetch.flags());
                    let new_message =
                        NewMessage::from_parsed(account_id, folder.id, item_uid, flags, &parsed);
                    db.upsert_message(&new_message).with_context(|| {
                        format!("failed to store message UID {item_uid} in folder '{folder_name}'")
                    })?;
                    stored += 1;
                    last_uid = last_uid.max(item_uid);
                    db.update_folder_progress(folder.id, uidvalidity, i64::from(last_uid))?;
                }
                Err(err) => {
                    warnings.push(format!(
                        "UID {item_uid}: could not parse MIME ({err}); skipped"
                    ));
                    skipped += 1;
                    last_uid = last_uid.max(item_uid);
                    db.update_folder_progress(folder.id, uidvalidity, i64::from(last_uid))?;
                }
            }
        }
    }

    db.update_folder_progress(folder.id, uidvalidity, i64::from(last_uid))?;

    Ok(SyncReport {
        account: account.name.clone(),
        folder: folder_name.to_string(),
        uidvalidity,
        last_uid,
        fetched,
        stored,
        skipped,
        uidvalidity_reset,
        warnings,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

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

    #[test]
    fn zero_limit_is_rejected_before_any_network_access() {
        let mut db = Database::open_in_memory().unwrap();
        let account = AccountConfig {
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
        };
        let err = sync_account(&mut db, &account, None, Some(0)).unwrap_err();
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
}

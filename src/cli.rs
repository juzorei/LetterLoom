//! Command-line interface for LetterLoom.

use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use chrono::NaiveDate;
use clap::{Args, Parser, Subcommand};

use crate::config::Config;
use crate::db::{Database, ListFilter, MessageDetail};
use crate::export::{render_export, ExportFormat};
use crate::imap_sync::{select_accounts, sync_account};
use crate::mcp;
use crate::sanitize::{html_to_text, sanitize_html};
use crate::smtp_send::{prepare, send_prepared, OutgoingAttachment, SendRequest};

/// Local-first email core with IMAP sync, SMTP sending, SQLite FTS5 search
/// and a read-only MCP stdio server for AI agents.
#[derive(Debug, Parser)]
#[command(name = "letterloom", version, about, long_about = None)]
pub struct Cli {
    /// Path to the TOML configuration file.
    #[arg(
        long,
        global = true,
        value_name = "PATH",
        default_value = "letterloom.toml"
    )]
    pub config: PathBuf,

    /// Emit a single JSON document to stdout instead of tabular text.
    #[arg(long, global = true)]
    pub json: bool,

    #[command(subcommand)]
    pub command: Command,
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// Manage configured accounts.
    Account {
        #[command(subcommand)]
        command: AccountCommand,
    },
    /// Synchronize new messages from IMAP into the local SQLite database.
    Sync(SyncArgs),
    /// List recent indexed messages.
    List(ListArgs),
    /// Full-text search over indexed messages.
    Search(SearchArgs),
    /// Show one indexed message with headers, body and attachments.
    Show(ShowArgs),
    /// Download an attachment by its id (shown by `show`).
    Download(DownloadArgs),
    /// Export indexed messages as mbox or JSON Lines.
    Export(ExportArgs),
    /// Show mailbox statistics for indexed messages.
    Stats(StatsArgs),
    /// Change a local message flag (local database only; no server changes).
    Mark(MarkArgs),
    /// Delete a message from the local database only (never touches the server).
    Delete(DeleteArgs),
    /// Check configuration, credentials availability and database integrity.
    Doctor(DoctorArgs),
    /// Send a message via SMTP.
    Send(SendArgs),
    /// Run the MCP stdio server (read-only tools).
    Mcp,
}

#[derive(Debug, Subcommand)]
pub enum AccountCommand {
    /// List configured accounts (passwords are never printed).
    List,
}

#[derive(Debug, Args)]
pub struct SyncArgs {
    /// Sync only this account (default: all configured accounts).
    #[arg(long, value_name = "NAME")]
    pub account: Option<String>,
    /// Sync only this folder (default: folders listed in the account config).
    #[arg(long, value_name = "FOLDER")]
    pub folder: Option<String>,
    /// Maximum number of new messages to store per folder (MIME failures do not count).
    #[arg(long, value_name = "N", value_parser = parse_limit)]
    pub limit: Option<usize>,
    /// Delete local messages whose UID no longer exists on the server.
    #[arg(long)]
    pub prune: bool,
}

#[derive(Debug, Args)]
pub struct ListArgs {
    /// Only messages of this account.
    #[arg(long, value_name = "NAME")]
    pub account: Option<String>,
    /// Only messages in this folder.
    #[arg(long, value_name = "FOLDER")]
    pub folder: Option<String>,
    /// Maximum number of messages to show.
    #[arg(long, value_name = "N", default_value_t = 50, value_parser = parse_limit)]
    pub limit: usize,
    /// Only unread messages (flags not containing \Seen).
    #[arg(long)]
    pub unread: bool,
    /// Only messages whose sender address or name contains this text (case-insensitive).
    #[arg(long, value_name = "SUBSTRING", value_parser = parse_non_empty)]
    pub from: Option<String>,
    /// Only messages whose subject contains this text (case-insensitive).
    #[arg(long, value_name = "SUBSTRING", value_parser = parse_non_empty)]
    pub subject: Option<String>,
    /// Only messages dated on or after this day (YYYY-MM-DD).
    #[arg(long, value_name = "YYYY-MM-DD", value_parser = parse_iso_date)]
    pub since: Option<String>,
    /// Only messages dated before this day (YYYY-MM-DD).
    #[arg(long, value_name = "YYYY-MM-DD", value_parser = parse_iso_date)]
    pub before: Option<String>,
}

#[derive(Debug, Args)]
pub struct SearchArgs {
    /// FTS5 query: words are AND-ed; use "quoted phrases" and trailing * for prefix search.
    #[arg(value_name = "QUERY")]
    pub query: String,
    /// Maximum number of results to show.
    #[arg(long, value_name = "N", default_value_t = 20, value_parser = parse_limit)]
    pub limit: usize,
    /// Only results from this account.
    #[arg(long, value_name = "NAME")]
    pub account: Option<String>,
    /// Only results from this folder.
    #[arg(long, value_name = "FOLDER")]
    pub folder: Option<String>,
}

#[derive(Debug, Args)]
pub struct ShowArgs {
    /// Local message id (from list or search).
    #[arg(value_name = "ID", value_parser = parse_positive_id)]
    pub id: i64,
}

#[derive(Debug, Args)]
pub struct DownloadArgs {
    /// Attachment id shown by `letterloom show`.
    #[arg(value_name = "ID", value_parser = parse_positive_id)]
    pub attachment_id: i64,
    /// Destination file path.
    #[arg(long, value_name = "PATH")]
    pub output: PathBuf,
}

#[derive(Debug, Args)]
pub struct ExportArgs {
    /// Output format.
    #[arg(long, value_enum, default_value = "mbox")]
    pub format: ExportFormat,
    /// Destination file path (default: stdout). Parent directories are created.
    #[arg(long, value_name = "PATH")]
    pub output: Option<PathBuf>,
    /// Only messages of this account.
    #[arg(long, value_name = "NAME")]
    pub account: Option<String>,
    /// Only messages in this folder.
    #[arg(long, value_name = "FOLDER")]
    pub folder: Option<String>,
}

#[derive(Debug, Args)]
pub struct StatsArgs {
    /// Only include this account.
    #[arg(long, value_name = "NAME")]
    pub account: Option<String>,
    /// Only include this folder.
    #[arg(long, value_name = "FOLDER")]
    pub folder: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum MarkState {
    Seen,
    Unseen,
    Flagged,
    Unflagged,
}

#[derive(Debug, Args)]
pub struct MarkArgs {
    /// Local message id (from list or search).
    #[arg(value_name = "ID", value_parser = parse_positive_id)]
    pub id: i64,
    /// Flag state to set.
    #[arg(value_enum)]
    pub state: MarkState,
}

#[derive(Debug, Args)]
pub struct DeleteArgs {
    /// Local message id (from list or search).
    #[arg(value_name = "ID", value_parser = parse_positive_id)]
    pub id: i64,
    /// Confirm local deletion. Never deletes from the mail server.
    #[arg(long)]
    pub yes: bool,
}

#[derive(Debug, Args)]
pub struct DoctorArgs {}

#[derive(Debug, Args)]
pub struct SendArgs {
    /// Account name from the config file.
    #[arg(long, value_name = "NAME")]
    pub account: String,
    /// Recipient address(es). Repeat the flag or separate with commas.
    #[arg(
        long = "to",
        required = true,
        value_name = "ADDRESS",
        value_delimiter = ',',
        action = clap::ArgAction::Append
    )]
    pub to: Vec<String>,
    /// Cc recipient address(es). Repeat the flag or separate with commas.
    #[arg(
        long = "cc",
        value_name = "ADDRESS",
        value_delimiter = ',',
        action = clap::ArgAction::Append
    )]
    pub cc: Vec<String>,
    /// Bcc recipient address(es). Repeat the flag or separate with commas.
    #[arg(
        long = "bcc",
        value_name = "ADDRESS",
        value_delimiter = ',',
        action = clap::ArgAction::Append
    )]
    pub bcc: Vec<String>,
    /// Reply-To address.
    #[arg(long, value_name = "ADDRESS")]
    pub reply_to: Option<String>,
    /// Message subject.
    #[arg(long, value_name = "TEXT")]
    pub subject: String,
    /// Plain-text body.
    #[arg(long, value_name = "TEXT")]
    pub body: String,
    /// Optional HTML file; sent as a multipart/alternative HTML part.
    #[arg(long, value_name = "FILE")]
    pub html: Option<PathBuf>,
    /// Attach a file (repeatable). Maximum 25 MiB per file.
    #[arg(long = "attachment", value_name = "FILE", action = clap::ArgAction::Append)]
    pub attachments: Vec<PathBuf>,
    /// Print the prepared message without connecting to SMTP or reading the password.
    #[arg(long)]
    pub dry_run: bool,
}

fn parse_limit(raw: &str) -> std::result::Result<usize, String> {
    let value: usize = raw
        .parse()
        .map_err(|_| format!("invalid limit '{raw}': expected a positive integer"))?;
    if !(1..=1000).contains(&value) {
        return Err(format!("limit must be between 1 and 1000 (got {value})"));
    }
    Ok(value)
}

fn parse_positive_id(raw: &str) -> std::result::Result<i64, String> {
    let value: i64 = raw
        .parse()
        .map_err(|_| format!("invalid message id '{raw}': expected a positive integer"))?;
    if value < 1 {
        return Err("message id must be at least 1".to_string());
    }
    Ok(value)
}

fn parse_non_empty(raw: &str) -> std::result::Result<String, String> {
    if raw.trim().is_empty() {
        Err("value must not be empty".to_string())
    } else {
        Ok(raw.to_string())
    }
}

fn parse_iso_date(raw: &str) -> std::result::Result<String, String> {
    if raw.len() != 10 {
        return Err(format!("invalid date '{raw}': expected YYYY-MM-DD"));
    }
    let parsed = NaiveDate::parse_from_str(raw, "%Y-%m-%d")
        .map_err(|_| format!("invalid date '{raw}': expected YYYY-MM-DD"))?;
    if parsed.format("%Y-%m-%d").to_string() != raw {
        return Err(format!("invalid date '{raw}': expected YYYY-MM-DD"));
    }
    Ok(raw.to_string())
}

fn one_line(value: &str) -> String {
    value.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn print_json<T: serde::Serialize>(value: &T) -> Result<()> {
    println!("{}", serde_json::to_string_pretty(value)?);
    Ok(())
}

/// Executes a parsed CLI command.
pub fn run(cli: Cli) -> Result<()> {
    let config = Config::load(&cli.config)?;
    let db_path = config.database_path(&cli.config);
    let json = cli.json;
    match cli.command {
        Command::Account {
            command: AccountCommand::List,
        } => cmd_account_list(&config, json),
        Command::Sync(args) => cmd_sync(&config, &db_path, args, json),
        Command::List(args) => cmd_list(&db_path, args, json),
        Command::Search(args) => cmd_search(&db_path, args, json),
        Command::Show(args) => cmd_show(&db_path, args, json),
        Command::Download(args) => cmd_download(&db_path, args),
        Command::Export(args) => cmd_export(&db_path, args),
        Command::Stats(args) => cmd_stats(&db_path, args, json),
        Command::Mark(args) => cmd_mark(&db_path, args, json),
        Command::Delete(args) => cmd_delete(&db_path, args, json),
        Command::Doctor(args) => cmd_doctor(&config, &cli.config, &db_path, args, json),
        Command::Send(args) => cmd_send(&config, args),
        Command::Mcp => mcp::serve_stdio(&config, &db_path),
    }
}

fn cmd_account_list(config: &Config, json: bool) -> Result<()> {
    if json {
        let accounts: Vec<serde_json::Value> = config
            .accounts
            .iter()
            .map(|account| {
                serde_json::json!({
                    "name": account.name,
                    "email": account.email,
                    "imap_host": account.imap_host,
                    "imap_port": account.imap_port,
                    "imap_tls": account.imap_tls,
                    "smtp_host": account.smtp_host,
                    "smtp_port": account.smtp_port,
                    "smtp_tls": account.smtp_tls,
                    "username": account.username,
                    "folders": account.folders,
                })
            })
            .collect();
        return print_json(&serde_json::json!({
            "count": accounts.len(),
            "accounts": accounts
        }));
    }
    if config.accounts.is_empty() {
        println!("No accounts configured.");
        return Ok(());
    }
    println!("NAME\tEMAIL\tIMAP\tSMTP\tUSERNAME\tFOLDERS");
    for account in &config.accounts {
        println!(
            "{}\t{}\t{}:{}\t{}:{}\t{}\t{}",
            account.name,
            account.email,
            account.imap_host,
            account.imap_port,
            account.smtp_host,
            account.smtp_port,
            account.username,
            account.folders.join(",")
        );
    }
    Ok(())
}

fn cmd_sync(config: &Config, db_path: &Path, args: SyncArgs, json: bool) -> Result<()> {
    if args
        .folder
        .as_deref()
        .is_some_and(|folder| folder.trim().is_empty())
    {
        bail!("--folder must not be empty");
    }
    let accounts = select_accounts(config, args.account.as_deref())?;
    if accounts.is_empty() {
        bail!("no accounts configured");
    }

    let mut db = Database::open(db_path)?;
    let mut failures = 0usize;
    let mut json_reports: Vec<serde_json::Value> = Vec::new();
    let mut json_errors: Vec<serde_json::Value> = Vec::new();
    for account in accounts {
        match sync_account(
            &mut db,
            account,
            args.folder.as_deref(),
            args.limit,
            args.prune,
        ) {
            Ok(reports) => {
                for report in reports {
                    if json {
                        json_reports.push(serde_json::to_value(&report)?);
                    } else {
                        println!(
                            "account={} folder={} fetched={} stored={} skipped={} flags_updated={} pruned={} uidvalidity={} last_uid={}{}",
                            report.account,
                            report.folder,
                            report.fetched,
                            report.stored,
                            report.skipped,
                            report.flags_updated,
                            report.pruned,
                            report.uidvalidity,
                            report.last_uid,
                            if report.uidvalidity_reset {
                                " uidvalidity_reset=true"
                            } else {
                                ""
                            }
                        );
                    }
                    for warning in &report.warnings {
                        eprintln!(
                            "warning: {warning} (account '{}', folder '{}')",
                            report.account, report.folder
                        );
                    }
                }
            }
            Err(err) => {
                let message = format!("{err:#}");
                eprintln!("error: account '{}': {message}", account.name);
                if json {
                    json_errors.push(serde_json::json!({
                        "account": account.name,
                        "error": message,
                    }));
                }
                failures += 1;
            }
        }
    }
    if json {
        print_json(&serde_json::json!({
            "reports": json_reports,
            "errors": json_errors,
        }))?;
    }
    if failures > 0 {
        bail!("sync failed for {failures} account(s)");
    }
    Ok(())
}

fn cmd_list(db_path: &Path, args: ListArgs, json: bool) -> Result<()> {
    let db = Database::open(db_path)?;
    let filter = ListFilter {
        account: args.account,
        folder: args.folder,
        unread: args.unread,
        from: args.from,
        subject: args.subject,
        since: args.since,
        before: args.before,
    };
    let messages = db.list_messages_filtered(&filter, args.limit)?;
    if json {
        let messages: Vec<serde_json::Value> = messages
            .iter()
            .map(|message| {
                serde_json::json!({
                    "id": message.id,
                    "account": message.account,
                    "folder": message.folder,
                    "uid": message.uid,
                    "date": message.date,
                    "from": message.from_display(),
                    "from_addr": message.from_addr,
                    "from_name": message.from_name,
                    "subject": message.subject,
                    "has_attachments": message.has_attachments,
                })
            })
            .collect();
        return print_json(&serde_json::json!({
            "count": messages.len(),
            "messages": messages,
        }));
    }
    println!("ID\tDATE\tFROM\tSUBJECT");
    for message in messages {
        println!(
            "{}\t{}\t{}\t{}",
            message.id,
            one_line(&message.date),
            one_line(&message.from_display()),
            one_line(&message.subject)
        );
    }
    Ok(())
}

fn cmd_search(db_path: &Path, args: SearchArgs, json: bool) -> Result<()> {
    let query = args.query.trim();
    if query.is_empty() {
        bail!("search query must not be empty");
    }
    if args
        .folder
        .as_deref()
        .is_some_and(|folder| folder.trim().is_empty())
    {
        bail!("--folder must not be empty");
    }
    let db = Database::open(db_path)?;
    let hits = db.search_messages_filtered(
        query,
        args.account.as_deref(),
        args.folder.as_deref(),
        args.limit,
    )?;
    if json {
        let results: Vec<serde_json::Value> = hits
            .iter()
            .map(|hit| {
                serde_json::json!({
                    "id": hit.id,
                    "date": hit.date,
                    "from": hit.from_display(),
                    "from_addr": hit.from_addr,
                    "from_name": hit.from_name,
                    "subject": hit.subject,
                    "snippet": hit.snippet,
                })
            })
            .collect();
        return print_json(&serde_json::json!({
            "query": query,
            "count": results.len(),
            "results": results,
        }));
    }
    println!("ID\tDATE\tFROM\tSUBJECT\tSNIPPET");
    for hit in hits {
        println!(
            "{}\t{}\t{}\t{}\t{}",
            hit.id,
            one_line(&hit.date),
            one_line(&hit.from_display()),
            one_line(&hit.subject),
            one_line(&hit.snippet)
        );
    }
    Ok(())
}

fn cmd_show(db_path: &Path, args: ShowArgs, json: bool) -> Result<()> {
    let db = Database::open(db_path)?;
    let Some(message) = db.get_message(args.id)? else {
        bail!("message {} not found", args.id);
    };
    if json {
        return print_json(&message_detail_json(&message));
    }
    print!("{}", render_message(&message));
    Ok(())
}

/// JSON representation used by `show --json`: every stored message field,
/// sanitized HTML, the effective plain-text body (with sanitized HTML
/// fallback) and attachment metadata.
fn message_detail_json(message: &MessageDetail) -> serde_json::Value {
    let body_html = message
        .body_html
        .as_deref()
        .map(sanitize_html)
        .filter(|html| !html.trim().is_empty());
    let body_text = if !message.body_text.trim().is_empty() {
        message.body_text.clone()
    } else {
        body_html.as_deref().map(html_to_text).unwrap_or_default()
    };
    serde_json::json!({
        "id": message.id,
        "account_id": message.account_id,
        "folder_id": message.folder_id,
        "account": message.account,
        "folder": message.folder,
        "uid": message.uid,
        "message_id": message.message_id,
        "subject": message.subject,
        "from_addr": message.from_addr,
        "from_name": message.from_name,
        "from": message.from_display(),
        "to_addrs": message.to_addrs,
        "cc_addrs": message.cc_addrs,
        "date": message.date,
        "flags": message.flags,
        "body_text": &body_text,
        "body_html": &body_html,
        "body": &body_text,
        "has_attachments": message.has_attachments,
        "attachments": &message.attachments,
    })
}

// Do not open and close a second handle to a SQLite file on Unix: closing
// it could release the process's POSIX locks on that inode.
#[cfg(unix)]
fn is_same_file(left: &Path, right: &Path) -> std::io::Result<bool> {
    use std::os::unix::fs::MetadataExt;
    let (a, b) = (left.metadata()?, right.metadata()?);
    Ok((a.dev(), a.ino()) == (b.dev(), b.ino()))
}

#[cfg(not(unix))]
use same_file::is_same_file;

fn write_output(db: &Path, output: &Path, data: &[u8]) -> Result<()> {
    use std::io::Write;

    let name = output.file_name().context("output must name a file")?;
    // Path::file_name strips trailing separators and '/.'. Do not silently
    // turn a directory-only path into a request to replace an existing file.
    if !output
        .as_os_str()
        .as_encoded_bytes()
        .ends_with(name.as_encoded_bytes())
    {
        bail!("output must name a file, not a directory");
    }
    let parent = output
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    fs::create_dir_all(parent)?;
    let parent = parent.canonicalize()?;
    let target = parent.join(name);
    #[cfg(windows)]
    if name.to_string_lossy().ends_with(['.', ' ']) || name.to_string_lossy().contains(':') {
        bail!("ambiguous Windows output filename");
    }
    let exists = match target.symlink_metadata() {
        Ok(meta) if !meta.is_file() => {
            bail!("refusing to replace a link or non-regular file with SQLite output")
        }
        Ok(meta) if meta.permissions().readonly() => bail!("refusing to replace a read-only file"),
        Ok(_) => true,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => false,
        Err(err) => return Err(err.into()),
    };
    if !db.as_os_str().is_empty() {
        const SIDECARS: [&str; 3] = ["wal", "shm", "journal"];
        let resolved = db.canonicalize()?;
        // Even before a sidecar exists, its base name can be a hard link,
        // short name or other alias for the open database.
        if let Some((base, _)) = name
            .to_str()
            .and_then(|s| s.rsplit_once('-'))
            .filter(|(_, suffix)| SIDECARS.iter().any(|s| s.eq_ignore_ascii_case(suffix)))
        {
            let base = parent.join(base);
            if base.try_exists()? && is_same_file(&base, db)? {
                bail!("refusing to overwrite a SQLite sidecar file");
            }
        }
        if exists {
            if is_same_file(&target, db)? {
                bail!("refusing to overwrite the SQLite database");
            }
            // Also reject unrelated names linked to an existing sidecar.
            for base in [db, resolved.as_path()] {
                for suffix in SIDECARS {
                    let mut path = base.as_os_str().to_owned();
                    path.push(format!("-{suffix}"));
                    let sidecar = Path::new(&path);
                    if sidecar.try_exists()? && is_same_file(&target, sidecar)? {
                        bail!("refusing to overwrite a SQLite sidecar file");
                    }
                }
            }
        }
    }
    let mut temp = tempfile::NamedTempFile::new_in(parent)?;
    temp.write_all(data)?;
    temp.as_file().sync_all()?;
    temp.persist(target)?;
    Ok(())
}

fn cmd_download(db_path: &Path, args: DownloadArgs) -> Result<()> {
    let db = Database::open(db_path)?;
    let Some(attachment) = db.attachment_content(args.attachment_id)? else {
        bail!("attachment {} not found", args.attachment_id);
    };
    write_output(db.file_path()?, &args.output, &attachment.data)
        .with_context(|| format!("failed to write {}", args.output.display()))?;
    println!(
        "saved {} ({} bytes) from attachment {} -> {}",
        attachment.filename,
        attachment.data.len(),
        args.attachment_id,
        args.output.display()
    );
    Ok(())
}

fn cmd_export(db_path: &Path, args: ExportArgs) -> Result<()> {
    if args
        .folder
        .as_deref()
        .is_some_and(|folder| folder.trim().is_empty())
    {
        bail!("--folder must not be empty");
    }
    let db = Database::open(db_path)?;
    let messages = db.export_messages(args.account.as_deref(), args.folder.as_deref())?;
    let rendered = render_export(&messages, args.format)?;
    match args.output {
        Some(path) => {
            write_output(db.file_path()?, &path, rendered.as_bytes())
                .with_context(|| format!("failed to write {}", path.display()))?;
            println!(
                "exported {} message(s) as {} -> {}",
                messages.len(),
                args.format.label(),
                path.display()
            );
        }
        None => {
            use std::io::Write;
            let stdout = std::io::stdout();
            let mut lock = stdout.lock();
            lock.write_all(rendered.as_bytes())?;
            lock.flush()?;
        }
    }
    Ok(())
}

/// Renders a message for `letterloom show`. HTML fallback is sanitized again
/// before being converted to plain text.
pub fn render_message(message: &MessageDetail) -> String {
    let mut out = String::new();
    out.push_str(&format!("Id: {}\n", message.id));
    out.push_str(&format!("Account: {}\n", message.account));
    out.push_str(&format!("Folder: {}\n", message.folder));
    out.push_str(&format!("UID: {}\n", message.uid));
    if let Some(message_id) = &message.message_id {
        out.push_str(&format!("Message-ID: {message_id}\n"));
    }
    out.push_str(&format!("Date: {}\n", message.date));
    out.push_str(&format!("From: {}\n", message.from_display()));
    out.push_str(&format!("To: {}\n", message.to_addrs));
    out.push_str(&format!("Cc: {}\n", message.cc_addrs));
    out.push_str(&format!("Subject: {}\n", message.subject));
    out.push_str(&format!("Flags: {}\n", message.flags));

    if message.attachments.is_empty() {
        out.push_str("Attachments: none\n");
    } else {
        out.push_str(&format!("Attachments: {}\n", message.attachments.len()));
        for attachment in &message.attachments {
            out.push_str(&format!(
                "  - [{}] {} ({}, {} bytes)\n",
                attachment.id, attachment.filename, attachment.content_type, attachment.size
            ));
        }
    }

    out.push('\n');
    let body = if !message.body_text.trim().is_empty() {
        message.body_text.clone()
    } else if let Some(html) = &message.body_html {
        html_to_text(&sanitize_html(html))
    } else {
        String::new()
    };

    if body.trim().is_empty() {
        out.push_str("(no text body)\n");
    } else {
        out.push_str(&body);
        if !body.ends_with('\n') {
            out.push('\n');
        }
    }
    out
}

fn cmd_stats(db_path: &Path, args: StatsArgs, json: bool) -> Result<()> {
    if args
        .folder
        .as_deref()
        .is_some_and(|folder| folder.trim().is_empty())
    {
        bail!("--folder must not be empty");
    }
    let db = Database::open(db_path)?;
    let stats = db.stats(args.account.as_deref(), args.folder.as_deref())?;
    if json {
        return print_json(&stats);
    }
    println!("Messages: {}", stats.total_messages);
    println!("Unread: {}", stats.unread_messages);
    println!(
        "Messages with attachments: {}",
        stats.messages_with_attachments
    );
    println!("Attachments: {}", stats.total_attachments);
    println!("Body bytes: {}", stats.body_bytes);
    println!("Attachment bytes: {}", stats.attachment_bytes);
    if !stats.folders.is_empty() {
        println!();
        println!(
            "ACCOUNT\tFOLDER\tMESSAGES\tUNREAD\tWITH_ATTACHMENTS\tATTACHMENTS\tBODY_BYTES\tATTACHMENT_BYTES"
        );
        for folder in &stats.folders {
            println!(
                "{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}",
                folder.account,
                folder.folder,
                folder.total_messages,
                folder.unread_messages,
                folder.messages_with_attachments,
                folder.total_attachments,
                folder.body_bytes,
                folder.attachment_bytes
            );
        }
    }
    Ok(())
}

fn cmd_mark(db_path: &Path, args: MarkArgs, json: bool) -> Result<()> {
    let (flag, enabled, state) = match args.state {
        MarkState::Seen => ("\\Seen", true, "seen"),
        MarkState::Unseen => ("\\Seen", false, "unseen"),
        MarkState::Flagged => ("\\Flagged", true, "flagged"),
        MarkState::Unflagged => ("\\Flagged", false, "unflagged"),
    };
    let mut db = Database::open(db_path)?;
    let Some(flags) = db.update_message_flags(args.id, flag, enabled)? else {
        bail!("message {} not found", args.id);
    };
    if json {
        return print_json(&serde_json::json!({
            "id": args.id,
            "state": state,
            "flags": flags,
        }));
    }
    println!("message {}: flags = {}", args.id, flags);
    Ok(())
}

fn cmd_delete(db_path: &Path, args: DeleteArgs, json: bool) -> Result<()> {
    if !args.yes {
        bail!(
            "--yes is required to delete local message {}; this removes the local SQLite row only and never changes the server mailbox",
            args.id
        );
    }
    let mut db = Database::open(db_path)?;
    if !db.delete_message_by_id(args.id)? {
        bail!("message {} not found", args.id);
    }
    if json {
        return print_json(&serde_json::json!({
            "id": args.id,
            "status": "deleted",
            "scope": "local",
        }));
    }
    println!(
        "deleted local message {} (server mailbox unchanged)",
        args.id
    );
    Ok(())
}

fn env_ready(name: &str) -> bool {
    let name = name.trim();
    !name.is_empty()
        && std::env::var(name)
            .map(|value| !value.trim().is_empty())
            .unwrap_or(false)
}

fn cmd_doctor(
    config: &Config,
    config_path: &Path,
    db_path: &Path,
    _args: DoctorArgs,
    json: bool,
) -> Result<()> {
    let mut problems: Vec<String> = Vec::new();
    let mut warnings: Vec<String> = Vec::new();
    let db_existed = db_path.exists();
    let db = match Database::open(db_path) {
        Ok(db) => Some(db),
        Err(err) => {
            problems.push(format!("database: {err:#}"));
            None
        }
    };
    let mut integrity: Option<String> = None;
    let mut schema_version: Option<i64> = None;
    if let Some(db) = &db {
        match db.integrity_check() {
            Ok(result) => {
                if result != "ok" {
                    problems.push(format!("SQLite integrity_check returned '{result}'"));
                }
                integrity = Some(result);
            }
            Err(err) => problems.push(format!("SQLite integrity check failed: {err:#}")),
        }
        match db.schema_version() {
            Ok(version) => {
                schema_version = Some(version);
                if version != crate::db::SCHEMA_VERSION {
                    problems.push(format!(
                        "database schema version {version} does not match expected version {}",
                        crate::db::SCHEMA_VERSION
                    ));
                }
            }
            Err(err) => problems.push(format!("could not read database schema version: {err:#}")),
        }
    }

    let mut accounts_json: Vec<serde_json::Value> = Vec::new();
    for account in &config.accounts {
        let (auth_json, ready) = if let Some(oauth2) = &account.oauth2 {
            let access_name = oauth2
                .access_token_env
                .as_deref()
                .map(str::trim)
                .filter(|name| !name.is_empty());
            let refresh_name = oauth2
                .refresh_token_env
                .as_deref()
                .map(str::trim)
                .filter(|name| !name.is_empty());
            let client_id_name = oauth2
                .client_id_env
                .as_deref()
                .map(str::trim)
                .filter(|name| !name.is_empty());
            let client_secret_name = oauth2
                .client_secret_env
                .as_deref()
                .map(str::trim)
                .filter(|name| !name.is_empty());
            let token_url_configured = oauth2
                .token_url
                .as_deref()
                .map(|url| !url.trim().is_empty())
                .unwrap_or(false);
            let access_set = access_name.is_some_and(env_ready);
            let refresh_set = refresh_name.is_some_and(env_ready);
            let client_id_set = client_id_name.is_some_and(env_ready);
            let client_secret_set = client_secret_name.map(env_ready);
            let can_refresh = refresh_set
                && client_id_set
                && token_url_configured
                && client_secret_set.unwrap_or(true);
            let ready = access_set || can_refresh;
            (
                serde_json::json!({
                    "kind": "oauth2",
                    "access_token_env": access_name,
                    "access_token_set": access_set,
                    "refresh_token_env": refresh_name,
                    "refresh_token_set": refresh_set,
                    "client_id_env": client_id_name,
                    "client_id_set": client_id_set,
                    "client_secret_env": client_secret_name,
                    "client_secret_set": client_secret_set,
                    "token_url_configured": token_url_configured,
                    "refresh_flow_ready": can_refresh,
                }),
                ready,
            )
        } else {
            let password_env = account.password_env.trim();
            let password_set = env_ready(password_env);
            (
                serde_json::json!({
                    "kind": "password",
                    "password_env": if password_env.is_empty() { None } else { Some(password_env) },
                    "password_env_set": password_set,
                }),
                password_set,
            )
        };
        if !ready {
            warnings.push(format!(
                "account '{}': credentials are not currently available from environment variables",
                account.name
            ));
        }
        let indexed = db
            .as_ref()
            .and_then(|db| db.account_message_count(&account.name).ok());
        accounts_json.push(serde_json::json!({
            "name": account.name,
            "email": account.email,
            "auth": auth_json,
            "credential_ready": ready,
            "indexed_messages": indexed,
        }));
    }

    let status = if !problems.is_empty() {
        "error"
    } else if !warnings.is_empty() {
        "warnings"
    } else {
        "ok"
    };
    let report = serde_json::json!({
        "status": status,
        "config": config_path.display().to_string(),
        "database": {
            "path": db_path.display().to_string(),
            "existed_before_check": db_existed,
            "integrity": integrity,
            "schema_version": schema_version,
            "expected_schema_version": crate::db::SCHEMA_VERSION,
        },
        "accounts": accounts_json,
        "warnings": &warnings,
        "problems": &problems,
    });
    if json {
        print_json(&report)?;
    } else {
        println!("Status: {status}");
        println!("Config: {}", config_path.display());
        println!(
            "Database: {} (existed={db_existed}, integrity={}, schema={:?}, expected={})",
            db_path.display(),
            integrity.as_deref().unwrap_or("unknown"),
            schema_version,
            crate::db::SCHEMA_VERSION
        );
        if config.accounts.is_empty() {
            println!("Accounts: none configured");
        } else {
            println!("Accounts:");
            for (account, item) in config.accounts.iter().zip(accounts_json.iter()) {
                println!(
                    "  - {} <{}>: kind={} credential_ready={} indexed_messages={}",
                    account.name,
                    account.email,
                    item["auth"]["kind"].as_str().unwrap_or("unknown"),
                    item["credential_ready"],
                    item["indexed_messages"]
                );
            }
        }
        for warning in &warnings {
            println!("warning: {warning}");
        }
        for problem in &problems {
            println!("problem: {problem}");
        }
    }
    if !problems.is_empty() {
        bail!("doctor found {} problem(s)", problems.len());
    }
    Ok(())
}

const MAX_ATTACHMENT_BYTES: u64 = 25 * 1024 * 1024;

fn attachment_content_type(filename: &str) -> &'static str {
    let extension = filename
        .rsplit_once('.')
        .map(|(_, extension)| extension.to_ascii_lowercase())
        .unwrap_or_default();
    match extension.as_str() {
        "pdf" => "application/pdf",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "txt" => "text/plain",
        "json" => "application/json",
        "csv" => "text/csv",
        "zip" => "application/zip",
        "html" | "htm" => "text/html",
        _ => "application/octet-stream",
    }
}

fn load_attachment(path: &Path) -> Result<OutgoingAttachment> {
    let metadata = fs::metadata(path)
        .with_context(|| format!("failed to read attachment metadata '{}'", path.display()))?;
    if !metadata.is_file() {
        bail!("attachment '{}' is not a regular file", path.display());
    }
    if metadata.len() > MAX_ATTACHMENT_BYTES {
        bail!(
            "attachment '{}' is {} bytes; maximum allowed size is {} bytes (25 MiB)",
            path.display(),
            metadata.len(),
            MAX_ATTACHMENT_BYTES
        );
    }
    let filename = path
        .file_name()
        .and_then(|name| name.to_str())
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .ok_or_else(|| {
            anyhow::anyhow!(
                "attachment path '{}' has no usable file name",
                path.display()
            )
        })?
        .to_string();
    let data = fs::read(path).with_context(|| format!("failed to read '{}'", path.display()))?;
    Ok(OutgoingAttachment {
        content_type: attachment_content_type(&filename).to_string(),
        filename,
        data,
    })
}

fn cmd_send(config: &Config, args: SendArgs) -> Result<()> {
    let Some(account) = config.account(&args.account) else {
        let available = config
            .accounts
            .iter()
            .map(|a| a.name.as_str())
            .collect::<Vec<_>>()
            .join(", ");
        bail!(
            "account '{}' is not defined in config (available accounts: {})",
            args.account,
            if available.is_empty() {
                "none".to_string()
            } else {
                available
            }
        );
    };

    let html = match &args.html {
        Some(path) => Some(
            fs::read_to_string(path)
                .with_context(|| format!("failed to read HTML file '{}'", path.display()))?,
        ),
        None => None,
    };

    let attachments = args
        .attachments
        .iter()
        .map(|path| load_attachment(path))
        .collect::<Result<Vec<_>>>()?;

    let request = SendRequest {
        to: args.to,
        cc: args.cc,
        bcc: args.bcc,
        reply_to: args.reply_to,
        subject: args.subject,
        body: args.body,
        html,
        attachments,
    };
    let prepared = prepare(account, &request)?;

    if args.dry_run {
        print!("{}", prepared.preview());
        return Ok(());
    }

    let credential = account.credential()?;
    let response = send_prepared(account, &credential, &prepared)?;
    println!(
        "Message sent: {} -> {} ({})",
        prepared.envelope_from(),
        prepared.envelope_to().join(", "),
        one_line(&response)
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::Command::*;
    use crate::config::DEFAULT_CONFIG_PATH;
    use crate::db::Attachment;
    use clap::Parser;

    #[test]
    fn parses_account_list_with_global_config() {
        let cli =
            Cli::try_parse_from(["letterloom", "--config", "/tmp/ll.toml", "account", "list"])
                .unwrap();
        assert_eq!(cli.config, PathBuf::from("/tmp/ll.toml"));
        assert!(matches!(
            cli.command,
            Account {
                command: AccountCommand::List
            }
        ));

        // Global flags are also accepted after the subcommand.
        let cli =
            Cli::try_parse_from(["letterloom", "account", "list", "--config", "x.toml"]).unwrap();
        assert_eq!(cli.config, PathBuf::from("x.toml"));
    }

    #[test]
    fn uses_default_config_and_list_defaults() {
        let cli = Cli::try_parse_from(["letterloom", "list"]).unwrap();
        assert_eq!(cli.config, PathBuf::from(DEFAULT_CONFIG_PATH));
        match cli.command {
            List(args) => {
                assert_eq!(args.account, None);
                assert_eq!(args.folder, None);
                assert_eq!(args.limit, 50);
            }
            other => panic!("unexpected command: {other:?}"),
        }
    }

    #[test]
    fn parses_sync_options() {
        let cli = Cli::try_parse_from([
            "letterloom",
            "--config",
            "c.toml",
            "sync",
            "--account",
            "personal",
            "--folder",
            "INBOX",
            "--limit",
            "25",
            "--prune",
        ])
        .unwrap();
        match cli.command {
            Sync(args) => {
                assert_eq!(args.account.as_deref(), Some("personal"));
                assert_eq!(args.folder.as_deref(), Some("INBOX"));
                assert_eq!(args.limit, Some(25));
                assert!(args.prune);
            }
            other => panic!("unexpected command: {other:?}"),
        }

        let cli = Cli::try_parse_from(["letterloom", "sync"]).unwrap();
        match cli.command {
            Sync(args) => {
                assert_eq!(args.account, None);
                assert_eq!(args.folder, None);
                assert_eq!(args.limit, None);
                assert!(!args.prune);
            }
            other => panic!("unexpected command: {other:?}"),
        }
    }

    #[test]
    fn parses_export_options() {
        let cli = Cli::try_parse_from(["letterloom", "export"]).unwrap();
        match cli.command {
            Export(args) => {
                assert_eq!(args.format, ExportFormat::Mbox);
                assert_eq!(args.output, None);
                assert_eq!(args.account, None);
                assert_eq!(args.folder, None);
            }
            other => panic!("unexpected command: {other:?}"),
        }

        let cli = Cli::try_parse_from([
            "letterloom",
            "--config",
            "c.toml",
            "export",
            "--format",
            "jsonl",
            "--output",
            "out/archive.jsonl",
            "--account",
            "personal",
            "--folder",
            "INBOX",
        ])
        .unwrap();
        assert_eq!(cli.config, PathBuf::from("c.toml"));
        match cli.command {
            Export(args) => {
                assert_eq!(args.format, ExportFormat::Jsonl);
                assert_eq!(args.output, Some(PathBuf::from("out/archive.jsonl")));
                assert_eq!(args.account.as_deref(), Some("personal"));
                assert_eq!(args.folder.as_deref(), Some("INBOX"));
            }
            other => panic!("unexpected command: {other:?}"),
        }

        let cli = Cli::try_parse_from(["letterloom", "export", "--format", "mbox"]).unwrap();
        match cli.command {
            Export(args) => assert_eq!(args.format, ExportFormat::Mbox),
            other => panic!("unexpected command: {other:?}"),
        }

        assert!(Cli::try_parse_from(["letterloom", "export", "--format", "xml"]).is_err());
        assert!(Cli::try_parse_from(["letterloom", "export", "--output"]).is_err());
    }

    #[test]
    fn rejects_invalid_limits_and_ids() {
        for bad in ["0", "-1", "1001", "abc"] {
            let result = Cli::try_parse_from(["letterloom", "list", "--limit", bad]);
            assert!(result.is_err(), "limit '{bad}' should be rejected");
            let result = Cli::try_parse_from(["letterloom", "search", "hi", "--limit", bad]);
            assert!(result.is_err(), "search limit '{bad}' should be rejected");
        }
        assert!(Cli::try_parse_from(["letterloom", "list", "--limit", "1000"]).is_ok());
        assert!(Cli::try_parse_from(["letterloom", "search", "hi", "--limit", "1"]).is_ok());

        for bad in ["0", "-5", "abc", "1.5"] {
            assert!(Cli::try_parse_from(["letterloom", "show", bad]).is_err());
        }
        assert!(Cli::try_parse_from(["letterloom", "show", "42"]).is_ok());
    }

    #[test]
    fn parses_global_json_flag_at_any_position() {
        let before = Cli::try_parse_from(["letterloom", "--json", "list"]).unwrap();
        assert!(before.json);
        let after = Cli::try_parse_from(["letterloom", "list", "--json"]).unwrap();
        assert!(after.json);
        let account = Cli::try_parse_from(["letterloom", "account", "list", "--json"]).unwrap();
        assert!(account.json);
        let default = Cli::try_parse_from(["letterloom", "list"]).unwrap();
        assert!(!default.json);
    }

    #[test]
    fn parses_list_filters_and_validates_dates() {
        let cli = Cli::try_parse_from([
            "letterloom",
            "list",
            "--account",
            "personal",
            "--folder",
            "INBOX",
            "--limit",
            "10",
            "--unread",
            "--from",
            "Alice",
            "--subject",
            "budget",
            "--since",
            "2025-04-01",
            "--before",
            "2025-05-01",
        ])
        .unwrap();
        match cli.command {
            List(args) => {
                assert_eq!(args.account.as_deref(), Some("personal"));
                assert_eq!(args.folder.as_deref(), Some("INBOX"));
                assert_eq!(args.limit, 10);
                assert!(args.unread);
                assert_eq!(args.from.as_deref(), Some("Alice"));
                assert_eq!(args.subject.as_deref(), Some("budget"));
                assert_eq!(args.since.as_deref(), Some("2025-04-01"));
                assert_eq!(args.before.as_deref(), Some("2025-05-01"));
            }
            other => panic!("unexpected command: {other:?}"),
        }

        let defaults = Cli::try_parse_from(["letterloom", "list"]).unwrap();
        match defaults.command {
            List(args) => {
                assert!(!args.unread);
                assert_eq!(args.from, None);
                assert_eq!(args.subject, None);
                assert_eq!(args.since, None);
                assert_eq!(args.before, None);
            }
            other => panic!("unexpected command: {other:?}"),
        }

        for bad in [
            "2025-13-01",
            "2025-02-30",
            "2025-4-1",
            "01-04-2025",
            "today",
        ] {
            assert!(
                Cli::try_parse_from(["letterloom", "list", "--since", bad]).is_err(),
                "since '{bad}' should be rejected"
            );
            assert!(
                Cli::try_parse_from(["letterloom", "list", "--before", bad]).is_err(),
                "before '{bad}' should be rejected"
            );
        }
        assert!(Cli::try_parse_from(["letterloom", "list", "--from", ""]).is_err());
        assert!(Cli::try_parse_from(["letterloom", "list", "--subject", "   "]).is_err());
    }

    #[test]
    fn parses_search_account_and_folder_filters() {
        let cli = Cli::try_parse_from([
            "letterloom",
            "search",
            "invoice",
            "--account",
            "work",
            "--folder",
            "Archive",
            "--limit",
            "3",
        ])
        .unwrap();
        match cli.command {
            Search(args) => {
                assert_eq!(args.query, "invoice");
                assert_eq!(args.limit, 3);
                assert_eq!(args.account.as_deref(), Some("work"));
                assert_eq!(args.folder.as_deref(), Some("Archive"));
            }
            other => panic!("unexpected command: {other:?}"),
        }
        let defaults = Cli::try_parse_from(["letterloom", "search", "invoice"]).unwrap();
        match defaults.command {
            Search(args) => {
                assert_eq!(args.account, None);
                assert_eq!(args.folder, None);
            }
            other => panic!("unexpected command: {other:?}"),
        }
    }

    #[test]
    fn parses_search_query_and_limit() {
        let cli = Cli::try_parse_from(["letterloom", "search", "budget forecast"]).unwrap();
        match cli.command {
            Search(args) => {
                assert_eq!(args.query, "budget forecast");
                assert_eq!(args.limit, 20);
            }
            other => panic!("unexpected command: {other:?}"),
        }
        let cli = Cli::try_parse_from(["letterloom", "search", "budget", "--limit", "5"]).unwrap();
        match cli.command {
            Search(args) => assert_eq!(args.limit, 5),
            other => panic!("unexpected command: {other:?}"),
        }
        assert!(Cli::try_parse_from(["letterloom", "search"]).is_err());
    }

    #[test]
    fn parses_show() {
        let cli = Cli::try_parse_from(["letterloom", "show", "7"]).unwrap();
        match cli.command {
            Show(args) => assert_eq!(args.id, 7),
            other => panic!("unexpected command: {other:?}"),
        }
        assert!(Cli::try_parse_from(["letterloom", "show"]).is_err());
    }

    #[test]
    fn parses_send_variants() {
        let cli = Cli::try_parse_from([
            "letterloom",
            "send",
            "--account",
            "personal",
            "--to",
            "alice@example.com,bob@example.com",
            "--to",
            "Carol <carol@example.com>",
            "--subject",
            "Hi",
            "--body",
            "Hello there",
            "--html",
            "mail.html",
            "--dry-run",
        ])
        .unwrap();
        match cli.command {
            Send(args) => {
                assert_eq!(args.account, "personal");
                assert_eq!(
                    args.to,
                    vec![
                        "alice@example.com".to_string(),
                        "bob@example.com".to_string(),
                        "Carol <carol@example.com>".to_string()
                    ]
                );
                assert_eq!(args.subject, "Hi");
                assert_eq!(args.body, "Hello there");
                assert_eq!(args.html, Some(PathBuf::from("mail.html")));
                assert!(args.dry_run);
            }
            other => panic!("unexpected command: {other:?}"),
        }

        // Required flags are enforced.
        assert!(Cli::try_parse_from([
            "letterloom",
            "send",
            "--account",
            "personal",
            "--subject",
            "Hi",
            "--body",
            "x"
        ])
        .is_err());
        assert!(Cli::try_parse_from([
            "letterloom",
            "send",
            "--account",
            "personal",
            "--to",
            "a@example.com",
            "--subject",
            "Hi"
        ])
        .is_err());
        assert!(Cli::try_parse_from([
            "letterloom",
            "send",
            "--to",
            "a@example.com",
            "--subject",
            "Hi",
            "--body",
            "x"
        ])
        .is_err());
    }

    #[test]
    fn parses_mcp() {
        let cli = Cli::try_parse_from(["letterloom", "--config", "c.toml", "mcp"]).unwrap();
        assert!(matches!(cli.command, Mcp));
        assert_eq!(cli.config, PathBuf::from("c.toml"));
    }

    #[test]
    fn shorter_flags_are_not_required_and_help_works() {
        let err = Cli::try_parse_from(["letterloom", "--help"]).unwrap_err();
        assert_eq!(err.kind(), clap::error::ErrorKind::DisplayHelp);
    }

    #[test]
    fn one_line_collapses_whitespace() {
        assert_eq!(one_line("a\tb\r\n c   d"), "a b c d");
    }

    #[test]
    fn message_detail_json_includes_fields_sanitized_body_and_attachments() {
        let message = MessageDetail {
            id: 3,
            account_id: 1,
            folder_id: 2,
            account: "personal".to_string(),
            folder: "INBOX".to_string(),
            uid: 42,
            message_id: Some("<m@example.com>".to_string()),
            subject: "Report".to_string(),
            from_addr: "alice@example.com".to_string(),
            from_name: Some("Alice".to_string()),
            to_addrs: "me@example.com".to_string(),
            cc_addrs: "carol@example.com".to_string(),
            date: "2025-04-15T10:00:00+00:00".to_string(),
            flags: "\\Seen".to_string(),
            body_text: String::new(),
            body_html: Some(
                "<p>Hello <b>Bob</b></p><script>alert('xss')</script><p>Bye</p>".to_string(),
            ),
            has_attachments: true,
            attachments: vec![Attachment {
                id: 1,
                filename: "report.pdf".to_string(),
                content_type: "application/pdf".to_string(),
                size: 2048,
            }],
        };
        let value = message_detail_json(&message);
        assert_eq!(value["id"], 3);
        assert_eq!(value["account_id"], 1);
        assert_eq!(value["folder_id"], 2);
        assert_eq!(value["account"], "personal");
        assert_eq!(value["folder"], "INBOX");
        assert_eq!(value["uid"], 42);
        assert_eq!(value["message_id"], "<m@example.com>");
        assert_eq!(value["subject"], "Report");
        assert_eq!(value["from_addr"], "alice@example.com");
        assert_eq!(value["from_name"], "Alice");
        assert_eq!(value["from"], "Alice <alice@example.com>");
        assert_eq!(value["to_addrs"], "me@example.com");
        assert_eq!(value["cc_addrs"], "carol@example.com");
        assert_eq!(value["date"], "2025-04-15T10:00:00+00:00");
        assert_eq!(value["flags"], "\\Seen");
        assert_eq!(value["has_attachments"], true);
        assert_eq!(value["attachments"][0]["filename"], "report.pdf");
        assert_eq!(value["attachments"][0]["content_type"], "application/pdf");
        assert_eq!(value["attachments"][0]["size"], 2048);
        assert!(value["attachments"][0].get("data").is_none());

        let body = value["body"].as_str().unwrap();
        assert!(body.contains("Hello Bob"));
        assert!(body.contains("Bye"));
        assert!(!body.contains("alert('xss')"));
        assert_eq!(value["body_text"], value["body"]);
        let html = value["body_html"].as_str().unwrap();
        assert!(!html.to_lowercase().contains("<script"));
    }

    #[test]
    fn render_message_shows_headers_attachments_and_sanitized_html_fallback() {
        let message = MessageDetail {
            id: 3,
            account_id: 1,
            folder_id: 2,
            account: "personal".to_string(),
            folder: "INBOX".to_string(),
            uid: 42,
            message_id: Some("<m@example.com>".to_string()),
            subject: "Report".to_string(),
            from_addr: "alice@example.com".to_string(),
            from_name: Some("Alice".to_string()),
            to_addrs: "me@example.com".to_string(),
            cc_addrs: String::new(),
            date: "2025-04-15T10:00:00+00:00".to_string(),
            flags: "\\Seen".to_string(),
            body_text: String::new(),
            body_html: Some(
                "<p>Hello <b>Bob</b></p><script>alert('xss')</script><p>Bye</p>".to_string(),
            ),
            has_attachments: true,
            attachments: vec![
                Attachment {
                    id: 1,
                    filename: "report.pdf".to_string(),
                    content_type: "application/pdf".to_string(),
                    size: 2048,
                },
                Attachment {
                    id: 2,
                    filename: "notes.txt".to_string(),
                    content_type: "text/plain".to_string(),
                    size: 12,
                },
            ],
        };
        let rendered = render_message(&message);
        assert!(rendered.contains("Id: 3\n"));
        assert!(rendered.contains("Account: personal\n"));
        assert!(rendered.contains("Folder: INBOX\n"));
        assert!(rendered.contains("UID: 42\n"));
        assert!(rendered.contains("Message-ID: <m@example.com>\n"));
        assert!(rendered.contains("From: Alice <alice@example.com>\n"));
        assert!(rendered.contains("Subject: Report\n"));
        assert!(rendered.contains("Attachments: 2\n"));
        assert!(rendered.contains("  - [1] report.pdf (application/pdf, 2048 bytes)\n"));
        assert!(rendered.contains("  - [2] notes.txt (text/plain, 12 bytes)\n"));
        assert!(rendered.contains("Hello Bob"));
        assert!(rendered.contains("Bye"));
        assert!(!rendered.contains("<script"));
        assert!(!rendered.contains("alert('xss')"));
    }
}

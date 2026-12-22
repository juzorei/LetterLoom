//! Command-line interface for LetterLoom.

use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use clap::{Args, Parser, Subcommand};

use crate::config::Config;
use crate::db::{Database, MessageDetail};
use crate::export::{render_export, ExportFormat};
use crate::imap_sync::{select_accounts, sync_account};
use crate::mcp;
use crate::sanitize::{html_to_text, sanitize_html};
use crate::smtp_send::{prepare, send_prepared, SendRequest};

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
    /// Maximum number of new messages to fetch per folder.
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
}

#[derive(Debug, Args)]
pub struct SearchArgs {
    /// FTS5 query: words are AND-ed; use "quoted phrases" and trailing * for prefix search.
    #[arg(value_name = "QUERY")]
    pub query: String,
    /// Maximum number of results to show.
    #[arg(long, value_name = "N", default_value_t = 20, value_parser = parse_limit)]
    pub limit: usize,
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
    /// Message subject.
    #[arg(long, value_name = "TEXT")]
    pub subject: String,
    /// Plain-text body.
    #[arg(long, value_name = "TEXT")]
    pub body: String,
    /// Optional HTML file; sent as a multipart/alternative HTML part.
    #[arg(long, value_name = "FILE")]
    pub html: Option<PathBuf>,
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

fn one_line(value: &str) -> String {
    value.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Executes a parsed CLI command.
pub fn run(cli: Cli) -> Result<()> {
    let config = Config::load(&cli.config)?;
    let db_path = config.database_path(&cli.config);
    match cli.command {
        Command::Account {
            command: AccountCommand::List,
        } => cmd_account_list(&config),
        Command::Sync(args) => cmd_sync(&config, &db_path, args),
        Command::List(args) => cmd_list(&db_path, args),
        Command::Search(args) => cmd_search(&db_path, args),
        Command::Show(args) => cmd_show(&db_path, args),
        Command::Download(args) => cmd_download(&db_path, args),
        Command::Export(args) => cmd_export(&db_path, args),
        Command::Send(args) => cmd_send(&config, args),
        Command::Mcp => mcp::serve_stdio(&config, &db_path),
    }
}

fn cmd_account_list(config: &Config) -> Result<()> {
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

fn cmd_sync(config: &Config, db_path: &Path, args: SyncArgs) -> Result<()> {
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
                    for warning in report.warnings {
                        eprintln!(
                            "warning: {warning} (account '{}', folder '{}')",
                            report.account, report.folder
                        );
                    }
                }
            }
            Err(err) => {
                eprintln!("error: account '{}': {err:#}", account.name);
                failures += 1;
            }
        }
    }
    if failures > 0 {
        bail!("sync failed for {failures} account(s)");
    }
    Ok(())
}

fn cmd_list(db_path: &Path, args: ListArgs) -> Result<()> {
    let db = Database::open(db_path)?;
    let messages = db.list_messages(args.account.as_deref(), args.folder.as_deref(), args.limit)?;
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

fn cmd_search(db_path: &Path, args: SearchArgs) -> Result<()> {
    let query = args.query.trim();
    if query.is_empty() {
        bail!("search query must not be empty");
    }
    let db = Database::open(db_path)?;
    let hits = db.search_messages(query, args.limit)?;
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

fn cmd_show(db_path: &Path, args: ShowArgs) -> Result<()> {
    let db = Database::open(db_path)?;
    let Some(message) = db.get_message(args.id)? else {
        bail!("message {} not found", args.id);
    };
    print!("{}", render_message(&message));
    Ok(())
}

fn cmd_download(db_path: &Path, args: DownloadArgs) -> Result<()> {
    let db = Database::open(db_path)?;
    let Some(attachment) = db.attachment_content(args.attachment_id)? else {
        bail!("attachment {} not found", args.attachment_id);
    };
    if let Some(parent) = args.output.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    }
    std::fs::write(&args.output, &attachment.data)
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
            if let Some(parent) = path.parent() {
                if !parent.as_os_str().is_empty() {
                    fs::create_dir_all(parent).with_context(|| {
                        format!(
                            "failed to create export directory '{}'",
                            parent.display()
                        )
                    })?;
                }
            }
            fs::write(&path, rendered.as_bytes())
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

    let request = SendRequest {
        to: args.to,
        subject: args.subject,
        body: args.body,
        html,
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

        let cli =
            Cli::try_parse_from(["letterloom", "export", "--format", "mbox"]).unwrap();
        match cli.command {
            Export(args) => assert_eq!(args.format, ExportFormat::Mbox),
            other => panic!("unexpected command: {other:?}"),
        }

        assert!(Cli::try_parse_from(["letterloom", "export", "--format", "xml"]).is_err());
        assert!(
            Cli::try_parse_from(["letterloom", "export", "--output"]).is_err()
        );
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

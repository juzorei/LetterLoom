//! End-to-end smoke tests that run the compiled `letterloom` binary.
//! No network access is required or performed.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use serde_json::{json, Value};

const BIN: &str = env!("CARGO_BIN_EXE_letterloom");

fn write_config(dir: &Path) -> PathBuf {
    let path = dir.join("letterloom.toml");
    fs::write(
        &path,
        r#"
database = "data/smoke.db"

[[accounts]]
name = "personal"
email = "me@example.com"
imap_host = "imap.example.com"
imap_port = 993
imap_tls = true
smtp_host = "smtp.example.com"
smtp_port = 465
smtp_tls = true
username = "me@example.com"
password_env = "LETTERLOOM_SMOKE_SECRET"
folders = ["INBOX"]
"#,
    )
    .unwrap();
    path
}

#[test]
fn mcp_stdio_roundtrip_emits_only_json_rpc_on_stdout() {
    let dir = tempfile::tempdir().unwrap();
    let config = write_config(dir.path());

    let requests = [
        json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2024-11-05",
                "capabilities": {},
                "clientInfo": { "name": "smoke-test", "version": "1.0" }
            }
        }),
        json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }),
        json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list" }),
        json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": { "name": "mail_accounts", "arguments": {} }
        }),
        json!({ "jsonrpc": "2.0", "id": 4, "method": "ping" }),
        json!({ "jsonrpc": "2.0", "id": 5, "method": "resources/list" }),
    ];
    let input = requests
        .iter()
        .map(Value::to_string)
        .collect::<Vec<_>>()
        .join("\n")
        + "\n";

    let mut child = Command::new(BIN)
        .args(["--config", config.to_str().unwrap(), "mcp"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn letterloom mcp");
    {
        let mut stdin = child.stdin.take().expect("stdin piped");
        stdin.write_all(input.as_bytes()).unwrap();
    }
    let output = child.wait_with_output().expect("wait for mcp server");

    assert!(
        output.status.success(),
        "server exited with {:?}, stderr: {}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("MCP server ready"), "stderr: {stderr}");

    let stdout = String::from_utf8(output.stdout).expect("stdout must be UTF-8");
    let responses: Vec<Value> = stdout
        .lines()
        .map(|line| {
            serde_json::from_str(line)
                .unwrap_or_else(|e| panic!("non-JSON stdout line: {line:?} ({e})"))
        })
        .collect();
    assert_eq!(
        responses.len(),
        5,
        "initialized notification must not be answered"
    );

    assert_eq!(responses[0]["id"], 1);
    assert_eq!(responses[0]["result"]["protocolVersion"], "2024-11-05");
    assert_eq!(responses[0]["result"]["serverInfo"]["name"], "letterloom");
    assert!(responses[0]["result"]["capabilities"]["tools"].is_object());

    assert_eq!(responses[1]["id"], 2);
    let names: Vec<&str> = responses[1]["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    assert_eq!(
        names,
        vec![
            "mail_list",
            "mail_search",
            "mail_get",
            "mail_accounts",
            "mail_folders",
            "mail_stats"
        ]
    );

    assert_eq!(responses[2]["id"], 3);
    let accounts_text = responses[2]["result"]["content"][0]["text"]
        .as_str()
        .unwrap();
    assert!(!accounts_text.to_lowercase().contains("password"));
    let accounts: Value = serde_json::from_str(accounts_text).unwrap();
    assert_eq!(accounts["count"], 1);
    assert_eq!(accounts["accounts"][0]["name"], "personal");
    assert_eq!(accounts["accounts"][0]["indexed_messages"], 0);

    assert_eq!(responses[3]["id"], 4);
    assert_eq!(responses[3]["result"], json!({}));

    assert_eq!(responses[4]["id"], 5);
    assert_eq!(responses[4]["error"]["code"], -32601);
}

#[test]
fn account_list_prints_config_without_password_value() {
    let dir = tempfile::tempdir().unwrap();
    let config = write_config(dir.path());
    let output = Command::new(BIN)
        .args(["--config", config.to_str().unwrap(), "account", "list"])
        .env("LETTERLOOM_SMOKE_SECRET", "super-secret-value-123")
        .output()
        .unwrap();
    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("personal"));
    assert!(stdout.contains("me@example.com"));
    assert!(stdout.contains("imap.example.com"));
    assert!(stdout.contains("smtp.example.com"));
    assert!(!stdout.contains("super-secret-value-123"));
    assert!(!stdout.to_lowercase().contains("password"));
}

#[test]
fn show_missing_message_and_unknown_account_fail_with_clear_errors() {
    let dir = tempfile::tempdir().unwrap();
    let config = write_config(dir.path());
    let config_arg = config.to_str().unwrap();

    let output = Command::new(BIN)
        .args(["--config", config_arg, "show", "123"])
        .output()
        .unwrap();
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("message 123 not found"), "stderr: {stderr}");

    let output = Command::new(BIN)
        .args([
            "--config",
            config_arg,
            "sync",
            "--account",
            "does-not-exist",
        ])
        .env_remove("LETTERLOOM_SMOKE_SECRET")
        .output()
        .unwrap();
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("does-not-exist"), "stderr: {stderr}");
    assert!(stderr.contains("personal"), "stderr: {stderr}");
}

#[test]
fn send_dry_run_prints_message_and_needs_no_password_env() {
    let dir = tempfile::tempdir().unwrap();
    let config = write_config(dir.path());
    let output = Command::new(BIN)
        .args([
            "--config",
            config.to_str().unwrap(),
            "send",
            "--account",
            "personal",
            "--to",
            "alice@example.com",
            "--subject",
            "Dry run",
            "--body",
            "Hello from the smoke test",
            "--dry-run",
        ])
        .env_remove("LETTERLOOM_SMOKE_SECRET")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("From: me@example.com"));
    assert!(stdout.contains("To: alice@example.com"));
    assert!(stdout.contains("Subject: Dry run"));
    assert!(stdout.contains("Hello from the smoke test"));
}

#[test]
fn list_search_and_show_work_on_an_indexed_database() {
    use letterloom::config::Config;
    use letterloom::db::{Database, NewAttachment, NewMessage};

    let dir = tempfile::tempdir().unwrap();
    let config_path = write_config(dir.path());
    let config = Config::load(&config_path).unwrap();
    let db_path = config.database_path(&config_path);

    let message_id = {
        let mut db = Database::open(&db_path).unwrap();
        let account_id = db.upsert_account(&config.accounts[0]).unwrap();
        let folder = db.get_or_create_folder(account_id, "INBOX").unwrap();
        let message = NewMessage {
            account_id,
            folder_id: folder.id,
            uid: 7,
            message_id: Some("<m7@example.com>".to_string()),
            subject: "Quarterly budget".to_string(),
            from_addr: "alice@example.com".to_string(),
            from_name: Some("Alice".to_string()),
            to_addrs: "me@example.com".to_string(),
            cc_addrs: String::new(),
            date: "2025-04-17T09:12:00Z".to_string(),
            flags: "\\Seen".to_string(),
            body_text: "The forecast is ready for review.".to_string(),
            body_html: Some(
                "<p>The forecast is ready for review.</p><script>alert('xss')</script>".to_string(),
            ),
            attachments: vec![NewAttachment {
                filename: "report.pdf".to_string(),
                content_type: "application/pdf".to_string(),
                size: 7,
                data: b"PDFDATA".to_vec(),
            }],
        };
        db.upsert_message(&message).unwrap()
    };
    let config_arg = config_path.to_str().unwrap();

    let output = Command::new(BIN)
        .args(["--config", config_arg, "list", "--account", "personal"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.starts_with("ID\tDATE\tFROM\tSUBJECT\n"));
    assert!(stdout.contains(&format!(
        "{message_id}\t2025-04-17T09:12:00Z\tAlice <alice@example.com>\tQuarterly budget"
    )));

    let output = Command::new(BIN)
        .args(["--config", config_arg, "search", "forecast"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.starts_with("ID\tDATE\tFROM\tSUBJECT\tSNIPPET\n"));
    assert!(stdout.contains("Quarterly budget"));
    assert!(stdout.contains("[forecast]"));

    let output = Command::new(BIN)
        .args(["--config", config_arg, "show", &message_id.to_string()])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("Message-ID: <m7@example.com>"));
    assert!(stdout.contains("From: Alice <alice@example.com>"));
    assert!(stdout.contains("Attachments: 1"));
    assert!(stdout.contains("  - [1] report.pdf (application/pdf, 7 bytes)"));
    assert!(stdout.contains("The forecast is ready for review."));
    assert!(!stdout.contains("<script"));
    assert!(!stdout.contains("alert('xss')"));

    let download_path = dir.path().join("downloaded.pdf");
    let output = Command::new(BIN)
        .args([
            "--config",
            config_arg,
            "download",
            "1",
            "--output",
            download_path.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(std::fs::read(&download_path).unwrap(), b"PDFDATA");
    assert!(String::from_utf8_lossy(&output.stdout).contains("saved report.pdf"));

    let output = Command::new(BIN)
        .args(["--config", config_arg, "search", "nomatchhere"])
        .output()
        .unwrap();
    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert_eq!(stdout.lines().count(), 1);
    assert!(stdout.starts_with("ID\tDATE\tFROM\tSUBJECT\tSNIPPET"));
}

#[test]
fn stats_mark_delete_doctor_and_json_output_work() {
    use letterloom::config::Config;
    use letterloom::db::{Database, NewAttachment, NewMessage};

    let dir = tempfile::tempdir().unwrap();
    let config_path = write_config(dir.path());
    let config = Config::load(&config_path).unwrap();
    let db_path = config.database_path(&config_path);

    let message_id = {
        let mut db = Database::open(&db_path).unwrap();
        let account_id = db.upsert_account(&config.accounts[0]).unwrap();
        let folder = db.get_or_create_folder(account_id, "INBOX").unwrap();
        let message = NewMessage {
            account_id,
            folder_id: folder.id,
            uid: 7,
            message_id: Some("<m7@example.com>".to_string()),
            subject: "Quarterly budget".to_string(),
            from_addr: "alice@example.com".to_string(),
            from_name: Some("Alice".to_string()),
            to_addrs: "me@example.com".to_string(),
            cc_addrs: String::new(),
            date: "2025-04-17T09:12:00Z".to_string(),
            flags: String::new(),
            body_text: "The forecast is ready for review.".to_string(),
            body_html: None,
            attachments: vec![NewAttachment {
                filename: "report.pdf".to_string(),
                content_type: "application/pdf".to_string(),
                size: 7,
                data: b"PDFDATA".to_vec(),
            }],
        };
        db.upsert_message(&message).unwrap()
    };
    let config_arg = config_path.to_str().unwrap();

    // Global --json works before and after the subcommand.
    let output = Command::new(BIN)
        .args(["--config", config_arg, "--json", "list", "--unread"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let listed: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(listed["count"], 1);
    assert_eq!(listed["messages"][0]["id"], message_id);
    assert_eq!(listed["messages"][0]["subject"], "Quarterly budget");

    let output = Command::new(BIN)
        .args([
            "--config",
            config_arg,
            "list",
            "--json",
            "--from",
            "ALICE",
            "--subject",
            "budget",
            "--since",
            "2025-04-17",
            "--before",
            "2025-04-18",
        ])
        .output()
        .unwrap();
    assert!(output.status.success());
    let listed: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(listed["count"], 1);

    let output = Command::new(BIN)
        .args([
            "--config",
            config_arg,
            "--json",
            "search",
            "forecast",
            "--account",
            "personal",
            "--folder",
            "inbox",
        ])
        .output()
        .unwrap();
    assert!(output.status.success());
    let searched: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(searched["count"], 1);

    let output = Command::new(BIN)
        .args([
            "--config",
            config_arg,
            "--json",
            "show",
            &message_id.to_string(),
        ])
        .output()
        .unwrap();
    assert!(output.status.success());
    let shown: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(shown["id"], message_id);
    assert!(!shown["body_text"].as_str().unwrap().contains("<script"));
    assert_eq!(shown["attachments"][0]["filename"], "report.pdf");

    let output = Command::new(BIN)
        .args([
            "--config", config_arg, "--json", "stats", "--folder", "inbox",
        ])
        .output()
        .unwrap();
    assert!(output.status.success());
    let stats: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(stats["total_messages"], 1);
    assert_eq!(stats["unread_messages"], 1);
    assert_eq!(stats["total_attachments"], 1);
    assert_eq!(stats["attachment_bytes"], 7);

    let output = Command::new(BIN)
        .args([
            "--config",
            config_arg,
            "--json",
            "mark",
            &message_id.to_string(),
            "seen",
        ])
        .output()
        .unwrap();
    assert!(output.status.success());
    let marked: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(marked["flags"], "\\Seen");

    let output = Command::new(BIN)
        .args([
            "--config",
            config_arg,
            "--json",
            "mark",
            &message_id.to_string(),
            "flagged",
        ])
        .output()
        .unwrap();
    assert!(output.status.success());
    let marked: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(marked["flags"], "\\Seen \\Flagged");

    let output = Command::new(BIN)
        .args(["--config", config_arg, "--json", "stats"])
        .output()
        .unwrap();
    assert!(output.status.success());
    let stats: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(stats["unread_messages"], 0);

    let output = Command::new(BIN)
        .args(["--config", config_arg, "delete", &message_id.to_string()])
        .output()
        .unwrap();
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("--yes"), "stderr: {stderr}");

    let output = Command::new(BIN)
        .args([
            "--config",
            config_arg,
            "--json",
            "delete",
            &message_id.to_string(),
            "--yes",
        ])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let deleted: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(deleted["status"], "deleted");
    assert_eq!(deleted["scope"], "local");

    let output = Command::new(BIN)
        .args(["--config", config_arg, "list"])
        .output()
        .unwrap();
    assert!(output.status.success());
    assert_eq!(String::from_utf8_lossy(&output.stdout).lines().count(), 1);

    let output = Command::new(BIN)
        .args(["--config", config_arg, "--json", "doctor"])
        .env_remove("LETTERLOOM_SMOKE_SECRET")
        .output()
        .unwrap();
    assert!(output.status.success());
    let doctor: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(doctor["status"], "warnings");
    assert_eq!(doctor["database"]["integrity"], "ok");
    assert_eq!(doctor["accounts"][0]["credential_ready"], false);
    assert!(!String::from_utf8_lossy(&output.stdout).contains("super-secret"));

    let output = Command::new(BIN)
        .args(["--config", config_arg, "--json", "doctor"])
        .env("LETTERLOOM_SMOKE_SECRET", "super-secret-value")
        .output()
        .unwrap();
    assert!(output.status.success());
    let doctor: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(doctor["status"], "ok");
    assert_eq!(doctor["accounts"][0]["credential_ready"], true);
    assert!(!String::from_utf8_lossy(&output.stdout).contains("super-secret-value"));
}

#[test]
fn send_dry_run_with_attachments_cc_bcc_and_reply_to() {
    let dir = tempfile::tempdir().unwrap();
    let config = write_config(dir.path());
    let attachment = dir.path().join("notes.txt");
    fs::write(&attachment, b"attachment contents").unwrap();
    let output = Command::new(BIN)
        .args([
            "--config",
            config.to_str().unwrap(),
            "send",
            "--account",
            "personal",
            "--to",
            "alice@example.com",
            "--cc",
            "bob@example.com,carol@example.com",
            "--bcc",
            "hidden@example.com",
            "--reply-to",
            "reply@example.com",
            "--subject",
            "Report",
            "--body",
            "See attached",
            "--attachment",
            attachment.to_str().unwrap(),
            "--dry-run",
        ])
        .env_remove("LETTERLOOM_SMOKE_SECRET")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("Cc: bob@example.com, carol@example.com"));
    assert!(stdout.contains("Bcc: hidden@example.com"));
    assert!(stdout.contains("Reply-To: reply@example.com"));
    assert!(stdout.contains("multipart/mixed"));
    assert!(stdout.contains("attachment 1: notes.txt (text/plain, 19 bytes)"));

    let missing = Command::new(BIN)
        .args([
            "--config",
            config.to_str().unwrap(),
            "send",
            "--account",
            "personal",
            "--to",
            "alice@example.com",
            "--subject",
            "Report",
            "--body",
            "See attached",
            "--attachment",
            "does-not-exist.bin",
            "--dry-run",
        ])
        .env_remove("LETTERLOOM_SMOKE_SECRET")
        .output()
        .unwrap();
    assert!(!missing.status.success());
    let stderr = String::from_utf8_lossy(&missing.stderr);
    assert!(
        stderr.contains("failed to read attachment"),
        "stderr: {stderr}"
    );
}

fn run_output(root: &Path, command: &[&str], path: &str) -> std::process::Output {
    Command::new(BIN)
        .current_dir(root)
        .args(command)
        .args(["--output", path])
        .output()
        .unwrap()
}

#[test]
fn export_rejects_sqlite_files_and_aliases() {
    use letterloom::db::Database;
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write_config(root);
    let db = root.join("data/smoke.db");
    Database::open(&db).unwrap();
    fs::hard_link(&db, root.join("alias")).unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink(&db, root.join("link")).unwrap();
    for output in [
        "data/../data/smoke.db",
        "data/smoke.db",
        "alias",
        #[cfg(unix)]
        "link",
        #[cfg(windows)]
        "data/SMOKE.DB-JOURNAL",
        "alias-journal",
        "data/smoke.db-journal",
        "data/smoke.db-wal",
        "data/smoke.db-shm",
    ] {
        let result = run_output(root, &["export"], output);
        assert!(!result.status.success(), "{output} was overwritten");
        assert!(
            String::from_utf8_lossy(&result.stderr).contains("SQLite"),
            "{result:?}"
        );
        assert_eq!(
            Database::open(&db).unwrap().integrity_check().unwrap(),
            "ok"
        );
    }
}

#[test]
fn export_refuses_read_only_output_before_replacement() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write_config(root);
    let path = root.join("archive");
    fs::write(&path, b"previous").unwrap();
    let original = path.metadata().unwrap().permissions();
    let mut protected = original.clone();
    protected.set_readonly(true);
    fs::set_permissions(&path, protected).unwrap();
    let result = run_output(root, &["export"], "archive");
    fs::set_permissions(&path, original).unwrap();
    assert!(!result.status.success());
    assert_eq!(fs::read(path).unwrap(), b"previous");
    assert!(
        String::from_utf8_lossy(&result.stderr).contains("read-only"),
        "{result:?}"
    );
}

#[test]
fn export_replaces_only_the_output_directory_entry() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write_config(root);
    let previous = root.join("previous");
    fs::write(&previous, b"previous").unwrap();
    fs::hard_link(&previous, root.join("output")).unwrap();
    let invalid = run_output(root, &["export"], "output/");
    assert!(!invalid.status.success());
    assert_eq!(fs::read(root.join("output")).unwrap(), b"previous");
    let result = run_output(root, &["export"], "output");
    assert!(result.status.success(), "{result:?}");
    assert_eq!(fs::read(previous).unwrap(), b"previous");
    assert!(fs::read(root.join("output")).unwrap().is_empty());
}

#[test]
fn download_rejects_the_active_database_and_its_sidecars() {
    use letterloom::config::Config;
    use letterloom::db::{Database, NewAttachment, NewMessage};
    use letterloom::mime::parse_message;

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let config = Config::load(&write_config(root)).unwrap();
    let path = root.join("data/smoke.db");
    let mut db = Database::open(&path).unwrap();
    let id = db.upsert_account(&config.accounts[0]).unwrap();
    let folder = db.get_or_create_folder(id, "INBOX").unwrap();
    let parsed = parse_message(b"Subject: Test\r\n\r\nmail").unwrap();
    let mut message = NewMessage::from_parsed(id, folder.id, 1, String::new(), &parsed);
    message.attachments.push(NewAttachment {
        filename: "test.txt".into(),
        content_type: "text/plain".into(),
        size: 4,
        data: b"test".to_vec(),
    });
    db.upsert_message(&message).unwrap();
    drop(db);
    for output in [
        "data/smoke.db",
        "data/smoke.db-journal",
        "data/smoke.db-wal",
        "data/smoke.db-shm",
    ] {
        let result = run_output(root, &["download", "1"], output);
        assert!(!result.status.success(), "{output} was overwritten");
        assert!(
            String::from_utf8_lossy(&result.stderr).contains("SQLite"),
            "{result:?}"
        );
    }
    let result = run_output(root, &["download", "1"], "nested/attachment");
    assert!(result.status.success(), "{result:?}");
    assert_eq!(fs::read(root.join("nested/attachment")).unwrap(), b"test");
}

#[test]
fn export_writes_mbox_and_jsonl_to_stdout_and_files() {
    use letterloom::config::Config;
    use letterloom::db::{Database, NewAttachment, NewMessage};

    let dir = tempfile::tempdir().unwrap();
    let config_path = write_config(dir.path());
    let config = Config::load(&config_path).unwrap();
    let db_path = config.database_path(&config_path);
    {
        let mut db = Database::open(&db_path).unwrap();
        let account_id = db.upsert_account(&config.accounts[0]).unwrap();
        let inbox = db.get_or_create_folder(account_id, "INBOX").unwrap();
        let archive = db.get_or_create_folder(account_id, "Archive").unwrap();

        let make = |folder_id: i64, uid: u32, date: &str, subject: &str, body: &str| NewMessage {
            account_id,
            folder_id,
            uid,
            message_id: Some(format!("<{uid}@example.com>")),
            subject: subject.to_string(),
            from_addr: "alice@example.com".to_string(),
            from_name: Some("Alice".to_string()),
            to_addrs: "bob@example.com".to_string(),
            cc_addrs: "carol@example.com".to_string(),
            date: date.to_string(),
            flags: "\\Seen".to_string(),
            body_text: body.to_string(),
            body_html: Some("<p>html fallback</p>".to_string()),
            attachments: Vec::new(),
        };

        // Inserted out of chronological order to verify export sorting.
        let mut later = make(
            inbox.id,
            9,
            "2025-04-17T11:12:00+02:00",
            "Second export",
            "Hello export\nFrom the body",
        );
        later.attachments.push(NewAttachment {
            filename: "report.pdf".to_string(),
            content_type: "application/pdf".to_string(),
            size: 3,
            data: b"PDF".to_vec(),
        });
        db.upsert_message(&later).unwrap();
        db.upsert_message(&make(
            inbox.id,
            4,
            "2025-04-15T10:30:00Z",
            "Oldest export",
            "Oldest body",
        ))
        .unwrap();
        db.upsert_message(&make(
            archive.id,
            1,
            "2025-04-16T08:00:00Z",
            "Archived export",
            "Archive body",
        ))
        .unwrap();
    }
    let config_arg = config_path.to_str().unwrap();

    // Default format is mbox, printed to stdout.
    let output = Command::new(BIN)
        .args(["--config", config_arg, "export"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(stdout.starts_with("From alice@example.com Tue Apr 15 10:30:00 2025\n"));
    let oldest_pos = stdout.find("Subject: Oldest export\n").unwrap();
    let archived_pos = stdout.find("Subject: Archived export\n").unwrap();
    let second_pos = stdout.find("Subject: Second export\n").unwrap();
    assert!(oldest_pos < archived_pos && archived_pos < second_pos);
    assert_eq!(stdout.matches("From alice@example.com ").count(), 3);
    assert!(stdout.contains("From: Alice <alice@example.com>\n"));
    assert!(stdout.contains("To: bob@example.com\n"));
    assert!(stdout.contains("Cc: carol@example.com\n"));
    assert!(stdout.contains("Message-ID: <4@example.com>\n"));
    assert!(stdout.contains("Oldest body\n\n"));
    assert!(stdout.contains(">From the body\n"));
    assert!(stdout.ends_with("\n\n"));

    // JSON Lines with account and folder filters (folder is case-insensitive).
    let output = Command::new(BIN)
        .args([
            "--config",
            config_arg,
            "export",
            "--format",
            "jsonl",
            "--account",
            "personal",
            "--folder",
            "inbox",
        ])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8(output.stdout).unwrap();
    let records: Vec<Value> = stdout
        .lines()
        .map(|line| serde_json::from_str(line).expect("every jsonl line must be JSON"))
        .collect();
    assert_eq!(records.len(), 2);
    assert_eq!(records[0]["subject"], "Oldest export");
    assert_eq!(records[1]["subject"], "Second export");
    assert_eq!(records[1]["account"], "personal");
    assert_eq!(records[1]["folder"], "INBOX");
    assert_eq!(records[1]["uid"], 9);
    assert_eq!(records[1]["message_id"], "<9@example.com>");
    assert_eq!(records[1]["from_addr"], "alice@example.com");
    assert_eq!(records[1]["from_name"], "Alice");
    assert_eq!(records[1]["to_addrs"], "bob@example.com");
    assert_eq!(records[1]["cc_addrs"], "carol@example.com");
    assert_eq!(records[1]["date"], "2025-04-17T11:12:00+02:00");
    assert_eq!(records[1]["flags"], "\\Seen");
    assert_eq!(records[1]["body_text"], "Hello export\nFrom the body");
    assert_eq!(records[1]["attachments"][0]["filename"], "report.pdf");
    assert_eq!(
        records[1]["attachments"][0]["content_type"],
        "application/pdf"
    );
    assert_eq!(records[1]["attachments"][0]["size"], 3);
    assert!(records[1]["attachments"][0].get("data").is_none());

    // --output writes the file and creates missing parent directories.
    let out_path = dir
        .path()
        .join("nested")
        .join("exports")
        .join("archive.jsonl");
    let output = Command::new(BIN)
        .args([
            "--config",
            config_arg,
            "export",
            "--format",
            "jsonl",
            "--folder",
            "Archive",
            "--output",
            out_path.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("exported 1 message(s)"), "stdout: {stdout}");
    assert!(stdout.contains("jsonl"), "stdout: {stdout}");
    let written = fs::read_to_string(&out_path).unwrap();
    let lines: Vec<Value> = written
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(lines.len(), 1);
    assert_eq!(lines[0]["subject"], "Archived export");
    assert_eq!(lines[0]["folder"], "Archive");
}

#[test]
fn oauth2_account_list_and_dry_run_never_print_or_require_secrets() {
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("letterloom.toml");
    fs::write(
        &config,
        r#"
database = "data/oauth.db"

[[accounts]]
name = "oauth"
email = "oauth@example.com"
imap_host = "imap.example.com"
smtp_host = "smtp.example.com"
username = "oauth@example.com"

[accounts.oauth2]
access_token_env = "LETTERLOOM_SMOKE_OAUTH_ACCESS"
refresh_token_env = "LETTERLOOM_SMOKE_OAUTH_REFRESH"
client_id_env = "LETTERLOOM_SMOKE_OAUTH_CLIENT_ID"
client_secret_env = "LETTERLOOM_SMOKE_OAUTH_CLIENT_SECRET"
token_url = "https://oauth.invalid/token"
"#,
    )
    .unwrap();
    let config_arg = config.to_str().unwrap();

    let output = Command::new(BIN)
        .args(["--config", config_arg, "account", "list"])
        .env("LETTERLOOM_SMOKE_OAUTH_ACCESS", "access-secret-123")
        .env("LETTERLOOM_SMOKE_OAUTH_REFRESH", "refresh-secret-123")
        .env("LETTERLOOM_SMOKE_OAUTH_CLIENT_ID", "client-id")
        .env("LETTERLOOM_SMOKE_OAUTH_CLIENT_SECRET", "client-secret-123")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("oauth"));
    for secret in [
        "access-secret-123",
        "refresh-secret-123",
        "client-secret-123",
    ] {
        assert!(!stdout.contains(secret), "account list leaked a secret");
    }

    let output = Command::new(BIN)
        .args([
            "--config",
            config_arg,
            "send",
            "--account",
            "oauth",
            "--to",
            "alice@example.com",
            "--subject",
            "OAuth dry run",
            "--body",
            "Hello over OAuth2",
            "--dry-run",
        ])
        .env_remove("LETTERLOOM_SMOKE_OAUTH_ACCESS")
        .env_remove("LETTERLOOM_SMOKE_OAUTH_REFRESH")
        .env_remove("LETTERLOOM_SMOKE_OAUTH_CLIENT_ID")
        .env_remove("LETTERLOOM_SMOKE_OAUTH_CLIENT_SECRET")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("From: oauth@example.com"));
    assert!(stdout.contains("Subject: OAuth dry run"));
    assert!(stdout.contains("Hello over OAuth2"));

    let output = Command::new(BIN)
        .args(["--config", config_arg, "sync", "--account", "oauth"])
        .env_remove("LETTERLOOM_SMOKE_OAUTH_ACCESS")
        .env_remove("LETTERLOOM_SMOKE_OAUTH_REFRESH")
        .env_remove("LETTERLOOM_SMOKE_OAUTH_CLIENT_ID")
        .env_remove("LETTERLOOM_SMOKE_OAUTH_CLIENT_SECRET")
        .output()
        .unwrap();
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("LETTERLOOM_SMOKE_OAUTH_REFRESH"));
    for secret in [
        "access-secret-123",
        "refresh-secret-123",
        "client-secret-123",
    ] {
        assert!(!stderr.contains(secret), "sync error leaked a secret");
    }
}

#[test]
fn help_and_version_work() {
    let output = Command::new(BIN).arg("--help").output().unwrap();
    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    for command in [
        "account", "sync", "list", "search", "show", "download", "export", "stats", "mark",
        "delete", "doctor", "send", "mcp",
    ] {
        assert!(stdout.contains(command), "help should mention {command}");
    }
    let output = Command::new(BIN).arg("--version").output().unwrap();
    assert!(output.status.success());
    assert!(String::from_utf8_lossy(&output.stdout).contains(env!("CARGO_PKG_VERSION")));
}

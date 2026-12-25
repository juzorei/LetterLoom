//! SQLite storage: schema migrations, accounts/folders, message upserts,
//! attachments metadata and FTS5 full-text search.

use std::collections::HashSet;
use std::fs;
use std::path::Path;
use std::time::Duration;

use anyhow::{anyhow, bail, Context, Result};
use chrono::{SecondsFormat, Utc};
use rusqlite::{params, Connection, OptionalExtension, Transaction};
use serde::Serialize;

use crate::config::AccountConfig;
use crate::mime::ParsedMessage;

/// Schema version stored in `PRAGMA user_version`.
pub const SCHEMA_VERSION: i64 = 2;

/// Initial schema (version 1).
const MIGRATION_V1: &str = r#"
CREATE TABLE accounts (
    id INTEGER PRIMARY KEY,
    name TEXT NOT NULL UNIQUE,
    email TEXT NOT NULL,
    imap_host TEXT NOT NULL,
    imap_port INTEGER NOT NULL,
    imap_tls INTEGER NOT NULL DEFAULT 1,
    smtp_host TEXT NOT NULL,
    smtp_port INTEGER NOT NULL,
    smtp_tls INTEGER NOT NULL DEFAULT 1,
    username TEXT NOT NULL,
    created_at TEXT NOT NULL
);

CREATE TABLE folders (
    id INTEGER PRIMARY KEY,
    account_id INTEGER NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
    name TEXT NOT NULL,
    uidvalidity INTEGER NOT NULL DEFAULT 0,
    last_uid INTEGER NOT NULL DEFAULT 0,
    UNIQUE(account_id, name)
);

CREATE TABLE messages (
    id INTEGER PRIMARY KEY,
    account_id INTEGER NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
    folder_id INTEGER NOT NULL REFERENCES folders(id) ON DELETE CASCADE,
    uid INTEGER NOT NULL,
    message_id TEXT,
    subject TEXT NOT NULL DEFAULT '',
    from_addr TEXT NOT NULL DEFAULT '',
    from_name TEXT,
    to_addrs TEXT NOT NULL DEFAULT '',
    cc_addrs TEXT NOT NULL DEFAULT '',
    date TEXT NOT NULL DEFAULT '',
    flags TEXT NOT NULL DEFAULT '',
    body_text TEXT NOT NULL DEFAULT '',
    body_html TEXT,
    has_attachments INTEGER NOT NULL DEFAULT 0,
    created_at TEXT NOT NULL,
    UNIQUE(folder_id, uid)
);

CREATE TABLE attachments (
    id INTEGER PRIMARY KEY,
    message_id INTEGER NOT NULL REFERENCES messages(id) ON DELETE CASCADE,
    filename TEXT NOT NULL,
    content_type TEXT NOT NULL,
    size INTEGER NOT NULL DEFAULT 0
);

CREATE INDEX idx_messages_folder_date ON messages(folder_id, date);
CREATE INDEX idx_messages_account_date ON messages(account_id, date);
CREATE INDEX idx_attachments_message ON attachments(message_id);

CREATE VIRTUAL TABLE messages_fts USING fts5(
    subject,
    from_addr,
    to_addrs,
    body_text,
    content='messages',
    content_rowid='id'
);
"#;

/// Stored account metadata (never includes a password).
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct Account {
    pub id: i64,
    pub name: String,
    pub email: String,
    pub imap_host: String,
    pub imap_port: i64,
    pub imap_tls: bool,
    pub smtp_host: String,
    pub smtp_port: i64,
    pub smtp_tls: bool,
    pub username: String,
    pub created_at: String,
}

/// Per-folder synchronization state.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct FolderState {
    pub id: i64,
    pub account_id: i64,
    pub name: String,
    pub uidvalidity: i64,
    pub last_uid: i64,
}

/// Attachment metadata stored for a message.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct Attachment {
    pub id: i64,
    pub filename: String,
    pub content_type: String,
    pub size: i64,
}

/// Attachment metadata supplied when inserting a message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewAttachment {
    pub filename: String,
    pub content_type: String,
    pub size: i64,
    pub data: Vec<u8>,
}

/// Stored attachment metadata and content.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttachmentContent {
    pub filename: String,
    pub content_type: String,
    pub data: Vec<u8>,
}

/// A parsed, normalized message ready to be upserted.
#[derive(Debug, Clone)]
pub struct NewMessage {
    pub account_id: i64,
    pub folder_id: i64,
    pub uid: u32,
    pub message_id: Option<String>,
    pub subject: String,
    pub from_addr: String,
    pub from_name: Option<String>,
    pub to_addrs: String,
    pub cc_addrs: String,
    pub date: String,
    pub flags: String,
    pub body_text: String,
    pub body_html: Option<String>,
    pub attachments: Vec<NewAttachment>,
}

impl NewMessage {
    /// Builds a `NewMessage` from a parsed MIME message.
    pub fn from_parsed(
        account_id: i64,
        folder_id: i64,
        uid: u32,
        flags: impl Into<String>,
        parsed: &ParsedMessage,
    ) -> Self {
        Self {
            account_id,
            folder_id,
            uid,
            message_id: parsed.message_id.clone(),
            subject: parsed.subject.clone(),
            from_addr: parsed.from_addr.clone(),
            from_name: parsed.from_name.clone(),
            to_addrs: parsed.to_addrs.join(", "),
            cc_addrs: parsed.cc_addrs.join(", "),
            date: parsed.date.clone(),
            flags: flags.into(),
            body_text: parsed.body_text.clone(),
            body_html: parsed.body_html.clone(),
            attachments: parsed
                .attachments
                .iter()
                .map(|a| NewAttachment {
                    filename: a.filename.clone(),
                    content_type: a.content_type.clone(),
                    size: i64::try_from(a.size).unwrap_or(i64::MAX),
                    data: a.data.clone(),
                })
                .collect(),
        }
    }
}

/// Formats a sender for display as `Name <addr>` (or just the available part).
pub fn format_sender(name: Option<&str>, addr: &str) -> String {
    match name.map(str::trim).filter(|n| !n.is_empty()) {
        Some(name) if !addr.is_empty() => format!("{name} <{addr}>"),
        Some(name) => name.to_string(),
        None => addr.to_string(),
    }
}

/// Lightweight message row for listings.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct MessageSummary {
    pub id: i64,
    pub account: String,
    pub folder: String,
    pub uid: i64,
    pub date: String,
    pub from_addr: String,
    pub from_name: Option<String>,
    pub subject: String,
    pub has_attachments: bool,
}

impl MessageSummary {
    /// Sender formatted for display.
    pub fn from_display(&self) -> String {
        format_sender(self.from_name.as_deref(), &self.from_addr)
    }
}

/// Complete message with sanitized HTML and attachment metadata.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct MessageDetail {
    pub id: i64,
    pub account_id: i64,
    pub folder_id: i64,
    pub account: String,
    pub folder: String,
    pub uid: i64,
    pub message_id: Option<String>,
    pub subject: String,
    pub from_addr: String,
    pub from_name: Option<String>,
    pub to_addrs: String,
    pub cc_addrs: String,
    pub date: String,
    pub flags: String,
    pub body_text: String,
    pub body_html: Option<String>,
    pub has_attachments: bool,
    pub attachments: Vec<Attachment>,
}

impl MessageDetail {
    /// Sender formatted for display.
    pub fn from_display(&self) -> String {
        format_sender(self.from_name.as_deref(), &self.from_addr)
    }
}

/// Optional filters for [`Database::list_messages_filtered`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ListFilter {
    pub account: Option<String>,
    pub folder: Option<String>,
    /// Only messages whose flags do not contain `\Seen`.
    pub unread: bool,
    /// Case-insensitive substring matched against `from_addr` or `from_name`.
    pub from: Option<String>,
    /// Case-insensitive substring matched against the subject.
    pub subject: Option<String>,
    /// Inclusive lower date bound (`YYYY-MM-DD`, compared against the stored
    /// ISO date prefix).
    pub since: Option<String>,
    /// Exclusive upper date bound (`YYYY-MM-DD`, compared against the stored
    /// ISO date prefix).
    pub before: Option<String>,
}

/// One full-text search result.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct SearchHit {
    pub id: i64,
    pub date: String,
    pub from_addr: String,
    pub from_name: Option<String>,
    pub subject: String,
    pub snippet: String,
}

impl SearchHit {
    /// Sender formatted for display.
    pub fn from_display(&self) -> String {
        format_sender(self.from_name.as_deref(), &self.from_addr)
    }
}

/// Handle to the local SQLite database.
pub struct Database {
    conn: Connection,
}

fn now_utc() -> String {
    Utc::now().to_rfc3339_opts(SecondsFormat::Secs, true)
}

/// Converts free-form user input into a safe FTS5 MATCH expression.
///
/// Every term is wrapped in double quotes, so FTS5 operators typed by a user
/// (`OR`, `NOT`, `NEAR`, `-`, `:`) are treated as literal words. Quoted phrases
/// are preserved. A trailing `*` on an unquoted word becomes a prefix query.
/// Returns `None` when the input contains no searchable token.
pub fn build_fts_query(input: &str) -> Option<String> {
    let mut tokens: Vec<String> = Vec::new();
    let mut chars = input.chars().peekable();

    while let Some(&c) = chars.peek() {
        if c.is_whitespace() {
            chars.next();
            continue;
        }
        if c == '"' {
            chars.next();
            let mut phrase = String::new();
            while let Some(ch) = chars.next() {
                if ch == '"' {
                    if chars.peek() == Some(&'"') {
                        phrase.push('"');
                        chars.next();
                    } else {
                        break;
                    }
                } else {
                    phrase.push(ch);
                }
            }
            let phrase = phrase.trim();
            if phrase.chars().any(|ch| ch.is_alphanumeric()) {
                tokens.push(format!("\"{}\"", phrase.replace('"', "\"\"")));
            }
        } else {
            let mut word = String::new();
            while let Some(&ch) = chars.peek() {
                if ch.is_whitespace() || ch == '"' {
                    break;
                }
                word.push(ch);
                chars.next();
            }
            if chars.peek() == Some(&'"') {
                chars.next();
            }
            if word.is_empty() {
                continue;
            }
            let prefix = word.ends_with('*') && word.len() > 1;
            let stem = if prefix {
                &word[..word.len() - 1]
            } else {
                word.as_str()
            };
            if !stem.chars().any(|ch| ch.is_alphanumeric()) {
                continue;
            }
            let escaped = stem.replace('"', "\"\"");
            if prefix {
                tokens.push(format!("\"{escaped}\"*"));
            } else {
                tokens.push(format!("\"{escaped}\""));
            }
        }
    }

    if tokens.is_empty() {
        None
    } else {
        Some(tokens.join(" "))
    }
}

impl Database {
    /// Opens (creating if necessary) the database file, configures the
    /// connection and applies pending migrations.
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref();
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent).with_context(|| {
                    format!("failed to create database directory '{}'", parent.display())
                })?;
            }
        }
        let conn = Connection::open(path)
            .with_context(|| format!("failed to open database '{}'", path.display()))?;
        let mut db = Self { conn };
        db.configure()?;
        db.migrate().context("failed to migrate database")?;
        Ok(db)
    }

    /// SQLite's actual filename, which can differ from the supplied path (e.g. a URI).
    pub(crate) fn file_path(&self) -> Result<&Path> {
        self.conn
            .path()
            .map(Path::new)
            .context("cannot determine SQLite database path")
    }

    /// Opens an in-memory database (used by tests).
    pub fn open_in_memory() -> Result<Self> {
        let conn = Connection::open_in_memory().context("failed to open in-memory database")?;
        let mut db = Self { conn };
        db.configure()?;
        db.migrate()
            .context("failed to migrate in-memory database")?;
        Ok(db)
    }

    fn configure(&self) -> Result<()> {
        self.conn
            .busy_timeout(Duration::from_secs(5))
            .context("failed to set SQLite busy timeout")?;
        self.conn
            .execute_batch(
                "PRAGMA foreign_keys = ON;
                 PRAGMA journal_mode = WAL;
                 PRAGMA synchronous = NORMAL;",
            )
            .context("failed to configure SQLite pragmas")?;
        Ok(())
    }

    /// Applies schema migrations based on `PRAGMA user_version`.
    pub fn migrate(&mut self) -> Result<()> {
        let version: i64 = self
            .conn
            .query_row("PRAGMA user_version", [], |row| row.get(0))
            .context("failed to read PRAGMA user_version")?;
        if version > SCHEMA_VERSION {
            bail!(
                "database schema version {version} is newer than supported version {SCHEMA_VERSION}; upgrade LetterLoom"
            );
        }
        if version < 1 {
            let tx = self.conn.transaction()?;
            tx.execute_batch(MIGRATION_V1)
                .context("failed to apply schema migration v1")?;
            tx.pragma_update(None, "user_version", 1)?;
            tx.commit()?;
        }
        if version < 2 {
            let tx = self.conn.transaction()?;
            tx.execute_batch(
                "ALTER TABLE attachments ADD COLUMN data BLOB;\n\
                 UPDATE attachments SET data = X'' WHERE data IS NULL;",
            )
            .context("failed to apply schema migration v2")?;
            tx.pragma_update(None, "user_version", 2)?;
            tx.commit()?;
        }
        Ok(())
    }

    /// Current schema version.
    pub fn schema_version(&self) -> Result<i64> {
        Ok(self
            .conn
            .query_row("PRAGMA user_version", [], |row| row.get(0))?)
    }

    /// Inserts or updates an account row from configuration. Never touches
    /// passwords (there is no password column).
    pub fn upsert_account(&mut self, cfg: &AccountConfig) -> Result<i64> {
        let now = now_utc();
        self.conn
            .execute(
                "INSERT INTO accounts
                    (name, email, imap_host, imap_port, imap_tls, smtp_host, smtp_port, smtp_tls, username, created_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
                 ON CONFLICT(name) DO UPDATE SET
                    email = excluded.email,
                    imap_host = excluded.imap_host,
                    imap_port = excluded.imap_port,
                    imap_tls = excluded.imap_tls,
                    smtp_host = excluded.smtp_host,
                    smtp_port = excluded.smtp_port,
                    smtp_tls = excluded.smtp_tls,
                    username = excluded.username",
                params![
                    cfg.name.as_str(),
                    cfg.email.as_str(),
                    cfg.imap_host.as_str(),
                    i64::from(cfg.imap_port),
                    i64::from(cfg.imap_tls),
                    cfg.smtp_host.as_str(),
                    i64::from(cfg.smtp_port),
                    i64::from(cfg.smtp_tls),
                    cfg.username.as_str(),
                    now,
                ],
            )
            .with_context(|| format!("failed to upsert account '{}'", cfg.name))?;
        let id = self.conn.query_row(
            "SELECT id FROM accounts WHERE name = ?1",
            [cfg.name.as_str()],
            |row| row.get(0),
        )?;
        Ok(id)
    }

    /// Lists stored accounts ordered by name.
    pub fn list_accounts(&self) -> Result<Vec<Account>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, name, email, imap_host, imap_port, imap_tls,
                    smtp_host, smtp_port, smtp_tls, username, created_at
             FROM accounts
             ORDER BY name COLLATE NOCASE, name",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok(Account {
                id: row.get(0)?,
                name: row.get(1)?,
                email: row.get(2)?,
                imap_host: row.get(3)?,
                imap_port: row.get(4)?,
                imap_tls: row.get::<_, i64>(5)? != 0,
                smtp_host: row.get(6)?,
                smtp_port: row.get(7)?,
                smtp_tls: row.get::<_, i64>(8)? != 0,
                username: row.get(9)?,
                created_at: row.get(10)?,
            })
        })?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .context("failed to list accounts")
    }

    /// Number of indexed messages for a configured account name.
    pub fn account_message_count(&self, account_name: &str) -> Result<i64> {
        let count = self.conn.query_row(
            "SELECT COUNT(*)
             FROM messages m
             JOIN accounts a ON a.id = m.account_id
             WHERE a.name = ?1",
            [account_name],
            |row| row.get(0),
        )?;
        Ok(count)
    }

    /// Returns the folder row, creating an empty one if it does not exist.
    pub fn get_or_create_folder(&mut self, account_id: i64, name: &str) -> Result<FolderState> {
        self.conn.execute(
            "INSERT INTO folders (account_id, name, uidvalidity, last_uid)
             VALUES (?1, ?2, 0, 0)
             ON CONFLICT(account_id, name) DO NOTHING",
            params![account_id, name],
        )?;
        self.folder_state(account_id, name)?
            .ok_or_else(|| anyhow!("failed to create folder '{name}'"))
    }

    /// Looks up a folder row without creating it.
    pub fn folder_state(&self, account_id: i64, name: &str) -> Result<Option<FolderState>> {
        let folder = self
            .conn
            .query_row(
                "SELECT id, account_id, name, uidvalidity, last_uid
                 FROM folders
                 WHERE account_id = ?1 AND name = ?2",
                params![account_id, name],
                |row| {
                    Ok(FolderState {
                        id: row.get(0)?,
                        account_id: row.get(1)?,
                        name: row.get(2)?,
                        uidvalidity: row.get(3)?,
                        last_uid: row.get(4)?,
                    })
                },
            )
            .optional()?;
        Ok(folder)
    }

    /// Updates folder progress after a successful fetch/upsert.
    pub fn update_folder_progress(
        &mut self,
        folder_id: i64,
        uidvalidity: i64,
        last_uid: i64,
    ) -> Result<()> {
        self.conn.execute(
            "UPDATE folders SET uidvalidity = ?1, last_uid = ?2 WHERE id = ?3",
            params![uidvalidity, last_uid, folder_id],
        )?;
        Ok(())
    }

    /// Handles a UIDVALIDITY change: removes all messages and search-index rows
    /// of the folder, resets `last_uid` to 0 and stores the new UIDVALIDITY.
    pub fn reset_folder(&mut self, folder_id: i64, uidvalidity: i64) -> Result<()> {
        let tx = self.conn.transaction()?;
        delete_folder_from_fts(&tx, folder_id)?;
        tx.execute("DELETE FROM messages WHERE folder_id = ?1", [folder_id])?;
        tx.execute(
            "UPDATE folders SET uidvalidity = ?1, last_uid = 0 WHERE id = ?2",
            params![uidvalidity, folder_id],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// Inserts a new message or replaces the existing row for `(folder_id, uid)`
    /// and refreshes the FTS index in the same transaction.
    pub fn upsert_message(&mut self, msg: &NewMessage) -> Result<i64> {
        let tx = self.conn.transaction()?;
        let existing: Option<i64> = tx
            .query_row(
                "SELECT id FROM messages WHERE folder_id = ?1 AND uid = ?2",
                params![msg.folder_id, i64::from(msg.uid)],
                |row| row.get(0),
            )
            .optional()?;

        let has_attachments = i64::from(!msg.attachments.is_empty());
        let id = if let Some(id) = existing {
            delete_message_from_fts(&tx, id)?;
            tx.execute(
                "UPDATE messages SET
                    account_id = ?1,
                    message_id = ?2,
                    subject = ?3,
                    from_addr = ?4,
                    from_name = ?5,
                    to_addrs = ?6,
                    cc_addrs = ?7,
                    date = ?8,
                    flags = ?9,
                    body_text = ?10,
                    body_html = ?11,
                    has_attachments = ?12
                 WHERE id = ?13",
                params![
                    msg.account_id,
                    msg.message_id.as_deref(),
                    msg.subject.as_str(),
                    msg.from_addr.as_str(),
                    msg.from_name.as_deref(),
                    msg.to_addrs.as_str(),
                    msg.cc_addrs.as_str(),
                    msg.date.as_str(),
                    msg.flags.as_str(),
                    msg.body_text.as_str(),
                    msg.body_html.as_deref(),
                    has_attachments,
                    id,
                ],
            )?;
            tx.execute("DELETE FROM attachments WHERE message_id = ?1", [id])?;
            id
        } else {
            tx.execute(
                "INSERT INTO messages
                    (account_id, folder_id, uid, message_id, subject, from_addr, from_name,
                     to_addrs, cc_addrs, date, flags, body_text, body_html, has_attachments, created_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15)",
                params![
                    msg.account_id,
                    msg.folder_id,
                    i64::from(msg.uid),
                    msg.message_id.as_deref(),
                    msg.subject.as_str(),
                    msg.from_addr.as_str(),
                    msg.from_name.as_deref(),
                    msg.to_addrs.as_str(),
                    msg.cc_addrs.as_str(),
                    msg.date.as_str(),
                    msg.flags.as_str(),
                    msg.body_text.as_str(),
                    msg.body_html.as_deref(),
                    has_attachments,
                    now_utc(),
                ],
            )?;
            tx.last_insert_rowid()
        };

        for attachment in &msg.attachments {
            tx.execute(
                "INSERT INTO attachments (message_id, filename, content_type, size, data)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                params![
                    id,
                    attachment.filename.as_str(),
                    attachment.content_type.as_str(),
                    attachment.size,
                    attachment.data.as_slice(),
                ],
            )?;
        }

        tx.execute(
            "INSERT INTO messages_fts (rowid, subject, from_addr, to_addrs, body_text)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![
                id,
                msg.subject.as_str(),
                msg.from_addr.as_str(),
                msg.to_addrs.as_str(),
                msg.body_text.as_str(),
            ],
        )?;
        tx.commit()?;
        Ok(id)
    }

    /// Lists newest messages first. Optional account/folder filters are exact
    /// (folder names are compared case-insensitively).
    pub fn list_messages(
        &self,
        account: Option<&str>,
        folder: Option<&str>,
        limit: usize,
    ) -> Result<Vec<MessageSummary>> {
        let filter = ListFilter {
            account: account.map(str::to_string),
            folder: folder.map(str::to_string),
            ..ListFilter::default()
        };
        self.list_messages_filtered(&filter, limit)
    }

    /// Lists newest messages first, applying all optional [`ListFilter`]
    /// criteria in SQL.
    pub fn list_messages_filtered(
        &self,
        filter: &ListFilter,
        limit: usize,
    ) -> Result<Vec<MessageSummary>> {
        let limit = limit.clamp(1, 1000) as i64;
        let mut stmt = self.conn.prepare(
            r#"SELECT m.id, a.name, f.name, m.uid, m.date, m.from_addr, m.from_name, m.subject, m.has_attachments
             FROM messages m
             JOIN accounts a ON a.id = m.account_id
             JOIN folders f ON f.id = m.folder_id
             WHERE (?1 IS NULL OR a.name = ?1)
               AND (?2 IS NULL OR f.name = ?2 COLLATE NOCASE)
               AND (?3 = 0 OR instr(lower(m.flags), '\seen') = 0)
               AND (?4 IS NULL OR (
                        instr(lower(m.from_addr), lower(?4)) > 0
                        OR instr(lower(COALESCE(m.from_name, '')), lower(?4)) > 0
                   ))
               AND (?5 IS NULL OR instr(lower(m.subject), lower(?5)) > 0)
               AND (?6 IS NULL OR (m.date != '' AND substr(m.date, 1, 10) >= ?6))
               AND (?7 IS NULL OR (m.date != '' AND substr(m.date, 1, 10) < ?7))
             ORDER BY datetime(m.date) DESC, m.id DESC
             LIMIT ?8"#,
        )?;
        let rows = stmt.query_map(
            params![
                filter.account.as_deref(),
                filter.folder.as_deref(),
                i64::from(filter.unread),
                filter.from.as_deref(),
                filter.subject.as_deref(),
                filter.since.as_deref(),
                filter.before.as_deref(),
                limit,
            ],
            |row| {
                Ok(MessageSummary {
                    id: row.get(0)?,
                    account: row.get(1)?,
                    folder: row.get(2)?,
                    uid: row.get(3)?,
                    date: row.get(4)?,
                    from_addr: row.get(5)?,
                    from_name: row.get(6)?,
                    subject: row.get(7)?,
                    has_attachments: row.get::<_, i64>(8)? != 0,
                })
            },
        )?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .context("failed to list messages")
    }

    /// FTS5 search over subject, from_addr, to_addrs and body_text.
    pub fn search_messages(&self, query: &str, limit: usize) -> Result<Vec<SearchHit>> {
        self.search_messages_filtered(query, None, None, limit)
    }

    /// FTS5 search with optional exact account and case-insensitive folder
    /// filters applied in SQL.
    pub fn search_messages_filtered(
        &self,
        query: &str,
        account: Option<&str>,
        folder: Option<&str>,
        limit: usize,
    ) -> Result<Vec<SearchHit>> {
        let Some(fts_query) = build_fts_query(query) else {
            return Ok(Vec::new());
        };
        let limit = limit.clamp(1, 1000) as i64;
        let mut stmt = self.conn.prepare(
            "SELECT m.id, m.date, m.from_addr, m.from_name, m.subject,
                    snippet(messages_fts, -1, '[', ']', '…', 16) AS snippet
             FROM messages_fts
             JOIN messages m ON m.id = messages_fts.rowid
             JOIN accounts a ON a.id = m.account_id
             JOIN folders f ON f.id = m.folder_id
             WHERE messages_fts MATCH ?1
               AND (?2 IS NULL OR a.name = ?2)
               AND (?3 IS NULL OR f.name = ?3 COLLATE NOCASE)
             ORDER BY bm25(messages_fts), datetime(m.date) DESC, m.id DESC
             LIMIT ?4",
        )?;
        let rows = stmt.query_map(params![fts_query, account, folder, limit], |row| {
            Ok(SearchHit {
                id: row.get(0)?,
                date: row.get(1)?,
                from_addr: row.get(2)?,
                from_name: row.get(3)?,
                subject: row.get(4)?,
                snippet: row.get(5)?,
            })
        })?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .context("full-text search failed")
    }

    /// Returns a full message by its local id.
    pub fn get_message(&self, id: i64) -> Result<Option<MessageDetail>> {
        let detail = self
            .conn
            .query_row(
                "SELECT m.id, m.account_id, m.folder_id, a.name, f.name, m.uid, m.message_id,
                        m.subject, m.from_addr, m.from_name, m.to_addrs, m.cc_addrs, m.date,
                        m.flags, m.body_text, m.body_html, m.has_attachments
                 FROM messages m
                 JOIN accounts a ON a.id = m.account_id
                 JOIN folders f ON f.id = m.folder_id
                 WHERE m.id = ?1",
                [id],
                message_detail_from_row,
            )
            .optional()?;

        let Some(mut detail) = detail else {
            return Ok(None);
        };
        detail.attachments = load_attachments(&self.conn, id)?;
        Ok(Some(detail))
    }

    /// Returns every message matching the optional account (exact) and folder
    /// (case-insensitive) filters, ordered by date then local id (oldest
    /// first), with full body text and attachment metadata. Unlike
    /// [`Database::list_messages`] this method is not capped at 1000 rows.
    pub fn export_messages(
        &self,
        account: Option<&str>,
        folder: Option<&str>,
    ) -> Result<Vec<MessageDetail>> {
        let mut messages = {
            let mut stmt = self.conn.prepare(
                "SELECT m.id, m.account_id, m.folder_id, a.name, f.name, m.uid, m.message_id,
                        m.subject, m.from_addr, m.from_name, m.to_addrs, m.cc_addrs, m.date,
                        m.flags, m.body_text, m.body_html, m.has_attachments
                 FROM messages m
                 JOIN accounts a ON a.id = m.account_id
                 JOIN folders f ON f.id = m.folder_id
                 WHERE (?1 IS NULL OR a.name = ?1)
                   AND (?2 IS NULL OR f.name = ?2 COLLATE NOCASE)
                 ORDER BY datetime(m.date) ASC, m.id ASC",
            )?;
            let rows = stmt.query_map(params![account, folder], message_detail_from_row)?;
            rows.collect::<rusqlite::Result<Vec<_>>>()
                .context("failed to export messages")?
        };
        for message in &mut messages {
            message.attachments = load_attachments(&self.conn, message.id)?;
        }
        Ok(messages)
    }

    /// UIDs already imported beyond the sync cursor, e.g. after a MIME error.
    pub(crate) fn stored_uids_after(&self, folder_id: i64, last_uid: u32) -> Result<HashSet<u32>> {
        let mut stmt = self
            .conn
            .prepare("SELECT uid FROM messages WHERE folder_id = ?1 AND uid > ?2")?;
        let rows = stmt.query_map(params![folder_id, last_uid], |row| row.get(0))?;
        rows.collect::<rusqlite::Result<_>>()
            .context("failed to read stored UIDs beyond the sync cursor")
    }

    /// Returns `(uid, flags)` for every stored message in a folder, ordered by
    /// UID.
    pub fn folder_message_flags(&self, folder_id: i64) -> Result<Vec<(u32, String)>> {
        let mut stmt = self
            .conn
            .prepare("SELECT uid, flags FROM messages WHERE folder_id = ?1 ORDER BY uid")?;
        let rows = stmt.query_map([folder_id], |row| {
            let uid: i64 = row.get(0)?;
            Ok((u32::try_from(uid).unwrap_or(0), row.get::<_, String>(1)?))
        })?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .context("failed to read folder message flags")
    }

    /// Applies `(uid, flags)` updates to stored messages of a folder and
    /// returns how many rows were changed. Unknown UIDs are ignored.
    pub fn apply_flag_updates(
        &mut self,
        folder_id: i64,
        updates: &[(u32, String)],
    ) -> Result<usize> {
        let tx = self.conn.transaction()?;
        let mut changed = 0usize;
        for (uid, flags) in updates {
            changed += tx.execute(
                "UPDATE messages SET flags = ?1 WHERE folder_id = ?2 AND uid = ?3",
                params![flags.as_str(), folder_id, i64::from(*uid)],
            )?;
        }
        tx.commit()?;
        Ok(changed)
    }

    /// Deletes messages of a folder by UID, removing their FTS entries and
    /// (through `ON DELETE CASCADE`) their attachments. Returns the number of
    /// deleted messages; unknown UIDs are ignored.
    pub fn delete_messages_by_uid(&mut self, folder_id: i64, uids: &[u32]) -> Result<usize> {
        let tx = self.conn.transaction()?;
        let mut deleted = 0usize;
        for uid in uids {
            let id: Option<i64> = tx
                .query_row(
                    "SELECT id FROM messages WHERE folder_id = ?1 AND uid = ?2",
                    params![folder_id, i64::from(*uid)],
                    |row| row.get(0),
                )
                .optional()?;
            if let Some(id) = id {
                delete_message_from_fts(&tx, id)?;
                tx.execute("DELETE FROM messages WHERE id = ?1", [id])?;
                deleted += 1;
            }
        }
        tx.commit()?;
        Ok(deleted)
    }

    /// Aggregated message, unread and attachment statistics per folder,
    /// optionally filtered by exact account name and case-insensitive folder.
    pub fn stats(&self, account: Option<&str>, folder: Option<&str>) -> Result<MailStats> {
        let mut stmt = self.conn.prepare(
            r#"SELECT a.name, f.name,
                      COUNT(m.id),
                      COALESCE(SUM(CASE WHEN m.id IS NOT NULL AND instr(lower(m.flags), '\seen') = 0 THEN 1 ELSE 0 END), 0),
                      COALESCE(SUM(CASE WHEN m.has_attachments != 0 THEN 1 ELSE 0 END), 0),
                      COALESCE(SUM((SELECT COUNT(*) FROM attachments att WHERE att.message_id = m.id)), 0),
                      COALESCE(SUM(COALESCE(length(CAST(m.body_text AS BLOB)), 0)), 0),
                      COALESCE(SUM((SELECT COALESCE(SUM(att.size), 0) FROM attachments att WHERE att.message_id = m.id)), 0)
               FROM folders f
               JOIN accounts a ON a.id = f.account_id
               LEFT JOIN messages m ON m.folder_id = f.id
               WHERE (?1 IS NULL OR a.name = ?1)
                 AND (?2 IS NULL OR f.name = ?2 COLLATE NOCASE)
               GROUP BY a.name, f.name
               ORDER BY a.name COLLATE NOCASE, f.name COLLATE NOCASE"#,
        )?;
        let rows = stmt.query_map(params![account, folder], |row| {
            Ok(FolderStats {
                account: row.get(0)?,
                folder: row.get(1)?,
                total_messages: row.get(2)?,
                unread_messages: row.get(3)?,
                messages_with_attachments: row.get(4)?,
                total_attachments: row.get(5)?,
                body_bytes: row.get(6)?,
                attachment_bytes: row.get(7)?,
            })
        })?;
        let folders = rows
            .collect::<rusqlite::Result<Vec<_>>>()
            .context("failed to compute mailbox statistics")?;
        let mut totals = MailStats {
            total_messages: 0,
            unread_messages: 0,
            messages_with_attachments: 0,
            total_attachments: 0,
            body_bytes: 0,
            attachment_bytes: 0,
            folders: Vec::new(),
        };
        for folder in &folders {
            totals.total_messages += folder.total_messages;
            totals.unread_messages += folder.unread_messages;
            totals.messages_with_attachments += folder.messages_with_attachments;
            totals.total_attachments += folder.total_attachments;
            totals.body_bytes += folder.body_bytes;
            totals.attachment_bytes += folder.attachment_bytes;
        }
        totals.folders = folders;
        Ok(totals)
    }

    /// Adds or removes one local IMAP flag (for example `\Seen` or `\Flagged`)
    /// on a message. Returns the new flags string, or `None` if the message
    /// does not exist. This only updates the local SQLite row.
    pub fn update_message_flags(
        &mut self,
        id: i64,
        flag: &str,
        enabled: bool,
    ) -> Result<Option<String>> {
        let flag = flag.trim();
        if !flag.starts_with('\\') || flag.len() < 2 || flag.chars().any(char::is_whitespace) {
            bail!("invalid IMAP flag '{flag}'");
        }
        let current: Option<String> = self
            .conn
            .query_row("SELECT flags FROM messages WHERE id = ?1", [id], |row| {
                row.get(0)
            })
            .optional()?;
        let Some(current) = current else {
            return Ok(None);
        };
        let mut flags: Vec<String> = current
            .split_whitespace()
            .filter(|existing| !existing.eq_ignore_ascii_case(flag))
            .map(str::to_string)
            .collect();
        if enabled {
            flags.push(flag.to_string());
        }
        let updated = flags.join(" ");
        self.conn.execute(
            "UPDATE messages SET flags = ?1 WHERE id = ?2",
            params![updated, id],
        )?;
        Ok(Some(updated))
    }

    /// Deletes one local message by local id, removing its FTS row and
    /// cascading attachment rows. Returns `false` if the message does not
    /// exist. This never changes the server mailbox.
    pub fn delete_message_by_id(&mut self, id: i64) -> Result<bool> {
        let tx = self.conn.transaction()?;
        let exists: Option<i64> = tx
            .query_row("SELECT id FROM messages WHERE id = ?1", [id], |row| {
                row.get(0)
            })
            .optional()?;
        if exists.is_none() {
            return Ok(false);
        }
        delete_message_from_fts(&tx, id)?;
        tx.execute("DELETE FROM messages WHERE id = ?1", [id])?;
        tx.commit()?;
        Ok(true)
    }

    /// Runs SQLite `PRAGMA integrity_check` and returns the first result row.
    pub fn integrity_check(&self) -> Result<String> {
        let result: String = self
            .conn
            .query_row("PRAGMA integrity_check", [], |row| row.get(0))
            .context("SQLite integrity check failed to run")?;
        Ok(result)
    }

    /// Return attachment metadata and contents by attachment id.
    pub fn attachment_content(&self, attachment_id: i64) -> Result<Option<AttachmentContent>> {
        let row = self
            .conn
            .query_row(
                "SELECT filename, content_type, data FROM attachments WHERE id = ?1",
                params![attachment_id],
                |row| {
                    let data: Option<Vec<u8>> = row.get(2)?;
                    Ok(AttachmentContent {
                        filename: row.get(0)?,
                        content_type: row.get(1)?,
                        data: data.unwrap_or_default(),
                    })
                },
            )
            .optional()?;
        Ok(row)
    }
}

/// Per-folder message counts and byte totals.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct FolderStats {
    pub account: String,
    pub folder: String,
    pub total_messages: i64,
    pub unread_messages: i64,
    pub messages_with_attachments: i64,
    pub total_attachments: i64,
    pub body_bytes: i64,
    pub attachment_bytes: i64,
}

/// Aggregate mailbox statistics returned by `letterloom stats`.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct MailStats {
    pub total_messages: i64,
    pub unread_messages: i64,
    pub messages_with_attachments: i64,
    pub total_attachments: i64,
    pub body_bytes: i64,
    pub attachment_bytes: i64,
    pub folders: Vec<FolderStats>,
}

/// Maps a message row selected with the full column list to `MessageDetail`.
fn message_detail_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<MessageDetail> {
    Ok(MessageDetail {
        id: row.get(0)?,
        account_id: row.get(1)?,
        folder_id: row.get(2)?,
        account: row.get(3)?,
        folder: row.get(4)?,
        uid: row.get(5)?,
        message_id: row.get(6)?,
        subject: row.get(7)?,
        from_addr: row.get(8)?,
        from_name: row.get(9)?,
        to_addrs: row.get(10)?,
        cc_addrs: row.get(11)?,
        date: row.get(12)?,
        flags: row.get(13)?,
        body_text: row.get(14)?,
        body_html: row.get(15)?,
        has_attachments: row.get::<_, i64>(16)? != 0,
        attachments: Vec::new(),
    })
}

/// Loads attachment metadata (never the contents) for one message.
fn load_attachments(conn: &Connection, message_id: i64) -> Result<Vec<Attachment>> {
    let mut stmt = conn.prepare(
        "SELECT id, filename, content_type, size
         FROM attachments
         WHERE message_id = ?1
         ORDER BY id",
    )?;
    let rows = stmt.query_map([message_id], |row| {
        Ok(Attachment {
            id: row.get(0)?,
            filename: row.get(1)?,
            content_type: row.get(2)?,
            size: row.get(3)?,
        })
    })?;
    rows.collect::<rusqlite::Result<Vec<_>>>()
        .context("failed to load attachment metadata")
}

/// Removes one message's tokens from the external-content FTS5 index using the
/// documented `'delete'` command. Must run before the `messages` row is changed
/// or removed, because the command takes the old column values explicitly.
fn delete_message_from_fts(tx: &Transaction<'_>, message_id: i64) -> Result<()> {
    let old: Option<(String, String, String, String)> = tx
        .query_row(
            "SELECT subject, from_addr, to_addrs, body_text FROM messages WHERE id = ?1",
            [message_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .optional()?;
    if let Some((subject, from_addr, to_addrs, body_text)) = old {
        tx.execute(
            "INSERT INTO messages_fts (messages_fts, rowid, subject, from_addr, to_addrs, body_text)
             VALUES ('delete', ?1, ?2, ?3, ?4, ?5)",
            params![message_id, subject, from_addr, to_addrs, body_text],
        )?;
    }
    Ok(())
}

fn delete_folder_from_fts(tx: &Transaction<'_>, folder_id: i64) -> Result<()> {
    let ids: Vec<i64> = {
        let mut stmt = tx.prepare("SELECT id FROM messages WHERE folder_id = ?1")?;
        let rows = stmt.query_map([folder_id], |row| row.get(0))?;
        rows.collect::<rusqlite::Result<Vec<_>>>()?
    };
    for id in ids {
        delete_message_from_fts(tx, id)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;

    fn account_cfg(name: &str, email: &str) -> AccountConfig {
        Config::from_toml_str(&format!(
            r#"
[[accounts]]
name = "{name}"
email = "{email}"
imap_host = "imap.example.com"
smtp_host = "smtp.example.com"
username = "{email}"
password_env = "LETTERLOOM_DB_TEST_PASSWORD"
"#
        ))
        .unwrap()
        .accounts
        .remove(0)
    }

    fn new_message(
        account_id: i64,
        folder_id: i64,
        uid: u32,
        date: &str,
        subject: &str,
        body: &str,
    ) -> NewMessage {
        NewMessage {
            account_id,
            folder_id,
            uid,
            message_id: Some(format!("<{uid}@example.com>")),
            subject: subject.to_string(),
            from_addr: "alice@example.com".to_string(),
            from_name: Some("Alice".to_string()),
            to_addrs: "bob@example.com".to_string(),
            cc_addrs: String::new(),
            date: date.to_string(),
            flags: "\\Seen".to_string(),
            body_text: body.to_string(),
            body_html: Some("<p>safe</p>".to_string()),
            attachments: Vec::new(),
        }
    }

    fn seed(db: &mut Database) -> (i64, FolderState) {
        let account_id = db
            .upsert_account(&account_cfg("personal", "me@example.com"))
            .unwrap();
        let folder = db.get_or_create_folder(account_id, "INBOX").unwrap();
        (account_id, folder)
    }

    #[test]
    fn migrations_create_schema_and_are_idempotent() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("nested").join("data").join("test.db");
        {
            let mut db = Database::open(&db_path).unwrap();
            assert_eq!(db.schema_version().unwrap(), SCHEMA_VERSION);
            db.migrate().unwrap();
            assert_eq!(db.schema_version().unwrap(), SCHEMA_VERSION);
        }
        {
            let mut db = Database::open(&db_path).unwrap();
            db.migrate().unwrap();
            let count: i64 = db
                .conn
                .query_row(
                    "SELECT COUNT(*) FROM sqlite_master WHERE type IN ('table') AND name IN
                     ('accounts','folders','messages','attachments','messages_fts')",
                    [],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(count, 5);
            assert!(db.list_accounts().unwrap().is_empty());
        }
    }

    #[test]
    fn foreign_keys_cascade_attachments() {
        let mut db = Database::open_in_memory().unwrap();
        let (account_id, folder) = seed(&mut db);
        let mut msg = new_message(
            account_id,
            folder.id,
            1,
            "2025-04-15T10:00:00+00:00",
            "Hi",
            "Body",
        );
        msg.attachments.push(NewAttachment {
            filename: "a.txt".to_string(),
            content_type: "text/plain".to_string(),
            size: 3,
            data: Vec::new(),
        });
        let id = db.upsert_message(&msg).unwrap();
        db.conn
            .execute("DELETE FROM messages WHERE id = ?1", [id])
            .unwrap();
        let attachments: i64 = db
            .conn
            .query_row("SELECT COUNT(*) FROM attachments", [], |row| row.get(0))
            .unwrap();
        assert_eq!(attachments, 0);
    }

    #[test]
    fn upsert_account_updates_metadata_and_keeps_id() {
        let mut db = Database::open_in_memory().unwrap();
        let cfg = account_cfg("personal", "first@example.com");
        let id1 = db.upsert_account(&cfg).unwrap();
        let created1 = db.list_accounts().unwrap()[0].created_at.clone();
        let cfg2 = account_cfg("personal", "second@example.com");
        let id2 = db.upsert_account(&cfg2).unwrap();
        assert_eq!(id1, id2);
        let accounts = db.list_accounts().unwrap();
        assert_eq!(accounts.len(), 1);
        assert_eq!(accounts[0].email, "second@example.com");
        assert_eq!(accounts[0].created_at, created1);
        assert!(accounts[0].imap_tls);
    }

    #[test]
    fn fts_search_finds_subject_from_to_and_body() {
        let mut db = Database::open_in_memory().unwrap();
        let (account_id, folder) = seed(&mut db);
        let mut msg = new_message(
            account_id,
            folder.id,
            1,
            "2025-04-15T10:00:00+00:00",
            "Quarterly budget report",
            "The forecast for next year is ready. Привет, мир!",
        );
        msg.from_addr = "finance@example.com".to_string();
        msg.to_addrs = "board@example.com".to_string();
        db.upsert_message(&msg).unwrap();

        let hits = db.search_messages("forecast", 20).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].subject, "Quarterly budget report");
        assert!(hits[0].snippet.contains("forecast"));
        assert!(hits[0].snippet.contains('['));

        assert_eq!(db.search_messages("Quarterly", 20).unwrap().len(), 1);
        assert_eq!(
            db.search_messages("finance@example.com", 20).unwrap().len(),
            1
        );
        assert_eq!(
            db.search_messages("board@example.com", 20).unwrap().len(),
            1
        );
        assert_eq!(db.search_messages("мир", 20).unwrap().len(), 1);
        assert_eq!(db.search_messages("forec*", 20).unwrap().len(), 1);
        assert_eq!(
            db.search_messages("\"budget report\"", 20).unwrap().len(),
            1
        );
        assert_eq!(
            db.search_messages("\"report budget\"", 20).unwrap().len(),
            0
        );
        assert!(db.search_messages("   ", 20).unwrap().is_empty());
        assert!(db.search_messages("---", 20).unwrap().is_empty());
        assert!(db
            .search_messages("nonexistentterm", 20)
            .unwrap()
            .is_empty());
        // FTS operators typed by the user must not cause syntax errors.
        assert!(db
            .search_messages("OR NOT NEAR(\"x\" : y", 20)
            .unwrap()
            .is_empty());
    }

    #[test]
    fn repeated_uid_updates_in_place_and_refreshes_fts() {
        let mut db = Database::open_in_memory().unwrap();
        let (account_id, folder) = seed(&mut db);
        let mut first = new_message(
            account_id,
            folder.id,
            42,
            "2025-04-15T10:00:00+00:00",
            "Alpha project",
            "oldtoken content",
        );
        first.attachments.push(NewAttachment {
            filename: "old.txt".to_string(),
            content_type: "text/plain".to_string(),
            size: 10,
            data: Vec::new(),
        });
        let id1 = db.upsert_message(&first).unwrap();

        let mut second = new_message(
            account_id,
            folder.id,
            42,
            "2025-04-15T10:05:00+00:00",
            "Beta project",
            "newtoken content",
        );
        second.attachments = vec![
            NewAttachment {
                filename: "new.pdf".to_string(),
                content_type: "application/pdf".to_string(),
                size: 200,
                data: Vec::new(),
            },
            NewAttachment {
                filename: "second.txt".to_string(),
                content_type: "text/plain".to_string(),
                size: 5,
                data: Vec::new(),
            },
        ];
        let id2 = db.upsert_message(&second).unwrap();
        assert_eq!(id1, id2);

        let count: i64 = db
            .conn
            .query_row("SELECT COUNT(*) FROM messages", [], |row| row.get(0))
            .unwrap();
        assert_eq!(count, 1);

        assert!(db.search_messages("oldtoken", 20).unwrap().is_empty());
        assert!(db.search_messages("Alpha", 20).unwrap().is_empty());
        assert_eq!(db.search_messages("newtoken", 20).unwrap().len(), 1);
        assert_eq!(db.search_messages("Beta", 20).unwrap().len(), 1);

        let detail = db.get_message(id1).unwrap().unwrap();
        assert_eq!(detail.subject, "Beta project");
        assert_eq!(detail.uid, 42);
        assert_eq!(detail.attachments.len(), 2);
        assert_eq!(detail.attachments[0].filename, "new.pdf");
        assert_eq!(detail.attachments[0].content_type, "application/pdf");
        assert_eq!(detail.attachments[0].size, 200);
        assert_eq!(detail.attachments[1].filename, "second.txt");
        assert!(detail.has_attachments);
    }

    #[test]
    fn reset_folder_clears_messages_fts_and_attachments() {
        let mut db = Database::open_in_memory().unwrap();
        let (account_id, folder) = seed(&mut db);
        let mut msg = new_message(
            account_id,
            folder.id,
            7,
            "2025-04-15T10:00:00+00:00",
            "Reset target",
            "uniqueword",
        );
        msg.attachments.push(NewAttachment {
            filename: "x.bin".to_string(),
            content_type: "application/octet-stream".to_string(),
            size: 1,
            data: Vec::new(),
        });
        let id = db.upsert_message(&msg).unwrap();
        assert_eq!(db.search_messages("uniqueword", 20).unwrap().len(), 1);

        db.reset_folder(folder.id, 999).unwrap();
        let state = db.folder_state(account_id, "INBOX").unwrap().unwrap();
        assert_eq!(state.uidvalidity, 999);
        assert_eq!(state.last_uid, 0);
        assert!(db.get_message(id).unwrap().is_none());
        assert!(db.search_messages("uniqueword", 20).unwrap().is_empty());

        // The index still works after resetting.
        let replacement = new_message(
            account_id,
            folder.id,
            1,
            "2025-04-16T10:00:00+00:00",
            "Fresh start",
            "replacementword",
        );
        db.upsert_message(&replacement).unwrap();
        assert_eq!(db.search_messages("replacementword", 20).unwrap().len(), 1);
        assert!(db.search_messages("uniqueword", 20).unwrap().is_empty());
    }

    #[test]
    fn list_messages_filtered_applies_unread_sender_subject_and_dates() {
        let mut db = Database::open_in_memory().unwrap();
        let (account_id, inbox) = seed(&mut db);
        let work_id = db
            .upsert_account(&account_cfg("work", "work@example.com"))
            .unwrap();
        let work_inbox = db.get_or_create_folder(work_id, "INBOX").unwrap();

        let mut seen = new_message(
            account_id,
            inbox.id,
            1,
            "2025-04-15T10:00:00+00:00",
            "Quarterly budget",
            "one",
        );
        seen.from_addr = "alice@example.com".to_string();
        seen.from_name = Some("Alice".to_string());
        seen.flags = "\\Seen".to_string();
        db.upsert_message(&seen).unwrap();

        let mut unread_named = new_message(
            account_id,
            inbox.id,
            2,
            "2025-04-17T10:00:00+00:00",
            "Weekly forecast",
            "two",
        );
        unread_named.from_addr = "bob@example.com".to_string();
        unread_named.from_name = Some("Bob Builder".to_string());
        unread_named.flags = String::new();
        db.upsert_message(&unread_named).unwrap();

        let mut flagged = new_message(
            account_id,
            inbox.id,
            3,
            "2025-04-16T10:00:00+00:00",
            "Invoice overdue",
            "three",
        );
        flagged.from_addr = "carol@example.org".to_string();
        flagged.from_name = None;
        flagged.flags = "\\Flagged".to_string();
        db.upsert_message(&flagged).unwrap();

        let mut undated = new_message(account_id, inbox.id, 4, "", "No date message", "four");
        undated.flags = "\\Seen".to_string();
        db.upsert_message(&undated).unwrap();

        let mut work_msg = new_message(
            work_id,
            work_inbox.id,
            1,
            "2025-04-16T12:00:00+00:00",
            "Work budget",
            "five",
        );
        work_msg.from_addr = "boss@work.example".to_string();
        work_msg.from_name = None;
        work_msg.flags = String::new();
        db.upsert_message(&work_msg).unwrap();

        let list = |filter: ListFilter| db.list_messages_filtered(&filter, 50).unwrap();

        let unread = list(ListFilter {
            unread: true,
            ..ListFilter::default()
        });
        assert_eq!(
            unread
                .iter()
                .map(|m| m.subject.as_str())
                .collect::<Vec<_>>(),
            vec!["Weekly forecast", "Work budget", "Invoice overdue"]
        );
        assert!(unread.iter().all(|m| m.uid != 4));

        let from_addr = list(ListFilter {
            from: Some("BOB@EXAMPLE".to_string()),
            ..ListFilter::default()
        });
        assert_eq!(from_addr.len(), 1);
        assert_eq!(from_addr[0].uid, 2);

        let from_name = list(ListFilter {
            from: Some("builder".to_string()),
            ..ListFilter::default()
        });
        assert_eq!(from_name.len(), 1);
        assert_eq!(from_name[0].uid, 2);

        let subject = list(ListFilter {
            subject: Some("BUDGET".to_string()),
            ..ListFilter::default()
        });
        assert_eq!(
            subject
                .iter()
                .map(|m| m.subject.as_str())
                .collect::<Vec<_>>(),
            vec!["Work budget", "Quarterly budget"]
        );

        let since = list(ListFilter {
            since: Some("2025-04-16".to_string()),
            ..ListFilter::default()
        });
        assert_eq!(
            since.iter().map(|m| m.subject.as_str()).collect::<Vec<_>>(),
            vec!["Weekly forecast", "Work budget", "Invoice overdue"]
        );
        assert!(since
            .iter()
            .all(|m| m.account == "personal" || m.account == "work"));

        let before = list(ListFilter {
            before: Some("2025-04-16".to_string()),
            ..ListFilter::default()
        });
        assert_eq!(before.len(), 1);
        assert_eq!(before[0].subject, "Quarterly budget");

        let window = list(ListFilter {
            since: Some("2025-04-16".to_string()),
            before: Some("2025-04-17".to_string()),
            ..ListFilter::default()
        });
        assert_eq!(
            window
                .iter()
                .map(|m| m.subject.as_str())
                .collect::<Vec<_>>(),
            vec!["Work budget", "Invoice overdue"]
        );

        let combined = list(ListFilter {
            account: Some("personal".to_string()),
            folder: Some("inbox".to_string()),
            unread: true,
            from: Some("example".to_string()),
            subject: Some("forecast".to_string()),
            ..ListFilter::default()
        });
        assert_eq!(combined.len(), 1);
        assert_eq!(combined[0].subject, "Weekly forecast");
    }

    #[test]
    fn search_messages_filtered_by_account_and_folder() {
        let mut db = Database::open_in_memory().unwrap();
        let (personal_id, inbox) = seed(&mut db);
        let archive = db.get_or_create_folder(personal_id, "Archive").unwrap();
        let work_id = db
            .upsert_account(&account_cfg("work", "work@example.com"))
            .unwrap();
        let work_inbox = db.get_or_create_folder(work_id, "INBOX").unwrap();

        let mut personal_inbox = new_message(
            personal_id,
            inbox.id,
            1,
            "2025-04-15T10:00:00+00:00",
            "Forecast personal",
            "forecast body",
        );
        personal_inbox.from_addr = "alice@example.com".to_string();
        db.upsert_message(&personal_inbox).unwrap();

        let mut personal_archive = new_message(
            personal_id,
            archive.id,
            1,
            "2025-04-16T10:00:00+00:00",
            "Forecast archived",
            "forecast body",
        );
        personal_archive.from_addr = "alice@example.com".to_string();
        db.upsert_message(&personal_archive).unwrap();

        let mut work = new_message(
            work_id,
            work_inbox.id,
            1,
            "2025-04-17T10:00:00+00:00",
            "Forecast work",
            "forecast body",
        );
        work.from_addr = "boss@work.example".to_string();
        db.upsert_message(&work).unwrap();

        assert_eq!(db.search_messages("forecast", 20).unwrap().len(), 3);

        let personal = db
            .search_messages_filtered("forecast", Some("personal"), None, 20)
            .unwrap();
        let mut personal_subjects: Vec<&str> =
            personal.iter().map(|h| h.subject.as_str()).collect();
        personal_subjects.sort_unstable();
        assert_eq!(
            personal_subjects,
            vec!["Forecast archived", "Forecast personal"]
        );

        let inbox_only = db
            .search_messages_filtered("forecast", None, Some("inbox"), 20)
            .unwrap();
        let mut inbox_subjects: Vec<&str> = inbox_only.iter().map(|h| h.subject.as_str()).collect();
        inbox_subjects.sort_unstable();
        assert_eq!(inbox_subjects, vec!["Forecast personal", "Forecast work"]);

        let specific = db
            .search_messages_filtered("forecast", Some("personal"), Some("ARCHIVE"), 20)
            .unwrap();
        assert_eq!(specific.len(), 1);
        assert_eq!(specific[0].subject, "Forecast archived");

        assert!(db
            .search_messages_filtered("forecast", Some("nobody"), None, 20)
            .unwrap()
            .is_empty());
        assert!(db
            .search_messages_filtered("forecast", None, Some("Missing"), 20)
            .unwrap()
            .is_empty());
    }

    #[test]
    fn list_messages_orders_and_filters() {
        let mut db = Database::open_in_memory().unwrap();
        let (account_id, inbox) = seed(&mut db);
        let archive = db.get_or_create_folder(account_id, "Archive").unwrap();
        let work_id = db
            .upsert_account(&account_cfg("work", "work@example.com"))
            .unwrap();
        let work_inbox = db.get_or_create_folder(work_id, "INBOX").unwrap();

        db.upsert_message(&new_message(
            account_id,
            inbox.id,
            1,
            "2025-04-15T10:00:00+00:00",
            "Oldest",
            "one",
        ))
        .unwrap();
        db.upsert_message(&new_message(
            account_id,
            inbox.id,
            2,
            "2025-04-17T10:00:00+00:00",
            "Newest personal",
            "two",
        ))
        .unwrap();
        db.upsert_message(&new_message(
            account_id,
            archive.id,
            1,
            "2025-04-16T10:00:00+00:00",
            "Archived",
            "three",
        ))
        .unwrap();
        db.upsert_message(&new_message(
            work_id,
            work_inbox.id,
            1,
            "2025-04-16T12:00:00+02:00",
            "Work mail",
            "four",
        ))
        .unwrap();

        let all = db.list_messages(None, None, 50).unwrap();
        assert_eq!(all.len(), 4);
        assert_eq!(all[0].subject, "Newest personal");
        assert_eq!(all[1].subject, "Work mail");
        assert_eq!(all[2].subject, "Archived");
        assert_eq!(all[3].subject, "Oldest");

        let personal = db.list_messages(Some("personal"), None, 50).unwrap();
        assert_eq!(personal.len(), 3);
        assert!(personal.iter().all(|m| m.account == "personal"));

        let inbox_only = db.list_messages(None, Some("inbox"), 50).unwrap();
        assert_eq!(inbox_only.len(), 3);
        assert!(inbox_only.iter().all(|m| m.folder == "INBOX"));

        let limited = db
            .list_messages(Some("personal"), Some("Archive"), 1)
            .unwrap();
        assert_eq!(limited.len(), 1);
        assert_eq!(limited[0].subject, "Archived");
        assert!(db
            .list_messages(Some("nobody"), None, 50)
            .unwrap()
            .is_empty());
    }

    #[test]
    fn get_message_returns_none_for_unknown_id() {
        let db = Database::open_in_memory().unwrap();
        assert!(db.get_message(999).unwrap().is_none());
    }

    #[test]
    fn build_fts_query_quotes_tokens_and_supports_prefix() {
        assert_eq!(
            build_fts_query("hello world").as_deref(),
            Some("\"hello\" \"world\"")
        );
        assert_eq!(build_fts_query("budget*").as_deref(), Some("\"budget\"*"));
        assert_eq!(
            build_fts_query("\"exact phrase\" tail").as_deref(),
            Some("\"exact phrase\" \"tail\"")
        );
        assert_eq!(build_fts_query("").as_deref(), None);
        assert_eq!(build_fts_query("   ").as_deref(), None);
        assert_eq!(build_fts_query("!!! ---").as_deref(), None);
        assert_eq!(
            build_fts_query("x\" OR 1=1 --").as_deref(),
            Some("\"x\" \"OR\" \"1=1\"")
        );
    }

    #[test]
    fn from_parsed_builds_joined_addresses_and_attachments() {
        let parsed =
            crate::mime::parse_message(crate::mime::tests::RAW_FIXTURE.as_bytes()).unwrap();
        let msg = NewMessage::from_parsed(1, 2, 3, "\\Seen", &parsed);
        assert_eq!(msg.uid, 3);
        assert_eq!(
            msg.to_addrs,
            "Bob Recipient <bob@example.com>, carol@example.com"
        );
        assert_eq!(msg.cc_addrs, "Dave <dave@example.com>");
        assert_eq!(msg.flags, "\\Seen");
        assert_eq!(msg.attachments.len(), 1);
        assert_eq!(msg.attachments[0].filename, "report.txt");
        assert_eq!(msg.attachments[0].size, 18);
    }

    #[test]
    fn export_messages_returns_all_matching_rows_sorted_with_content() {
        let mut db = Database::open_in_memory().unwrap();
        let (account_id, inbox) = seed(&mut db);
        let archive = db.get_or_create_folder(account_id, "Archive").unwrap();
        let work_id = db
            .upsert_account(&account_cfg("work", "work@example.com"))
            .unwrap();
        let work_inbox = db.get_or_create_folder(work_id, "INBOX").unwrap();

        let mut first = new_message(
            account_id,
            inbox.id,
            10,
            "2025-04-17T10:00:00+00:00",
            "Second",
            "second body",
        );
        first.from_name = Some("Alice".to_string());
        first.attachments.push(NewAttachment {
            filename: "report.pdf".to_string(),
            content_type: "application/pdf".to_string(),
            size: 2048,
            data: b"PDF".to_vec(),
        });
        let first_id = db.upsert_message(&first).unwrap();

        let older = db
            .upsert_message(&new_message(
                account_id,
                inbox.id,
                3,
                "2025-04-15T10:00:00+00:00",
                "Oldest",
                "old body",
            ))
            .unwrap();
        db.upsert_message(&new_message(
            account_id,
            archive.id,
            1,
            "2025-04-16T10:00:00+00:00",
            "Archived",
            "archive body",
        ))
        .unwrap();
        db.upsert_message(&new_message(
            work_id,
            work_inbox.id,
            1,
            "2025-04-18T10:00:00+00:00",
            "Work",
            "work body",
        ))
        .unwrap();

        let all = db.export_messages(None, None).unwrap();
        assert_eq!(all.len(), 4);
        assert_eq!(
            all.iter().map(|m| m.subject.as_str()).collect::<Vec<_>>(),
            vec!["Oldest", "Archived", "Second", "Work"]
        );
        assert_eq!(all[0].id, older);

        let personal = db.export_messages(Some("personal"), None).unwrap();
        assert_eq!(personal.len(), 3);
        assert!(personal.iter().all(|m| m.account == "personal"));
        assert_eq!(personal[2].id, first_id);
        assert_eq!(personal[2].uid, 10);
        assert_eq!(personal[2].body_text, "second body");
        assert_eq!(personal[2].message_id.as_deref(), Some("<10@example.com>"));
        assert_eq!(personal[2].attachments.len(), 1);
        assert_eq!(personal[2].attachments[0].filename, "report.pdf");
        assert_eq!(personal[2].attachments[0].content_type, "application/pdf");
        assert_eq!(personal[2].attachments[0].size, 2048);

        let inbox_only = db.export_messages(None, Some("inbox")).unwrap();
        assert_eq!(inbox_only.len(), 3);
        assert!(inbox_only.iter().all(|m| m.folder == "INBOX"));

        let specific = db
            .export_messages(Some("personal"), Some("Archive"))
            .unwrap();
        assert_eq!(specific.len(), 1);
        assert_eq!(specific[0].subject, "Archived");

        assert!(db.export_messages(Some("nobody"), None).unwrap().is_empty());
        assert!(db
            .export_messages(None, Some("Missing"))
            .unwrap()
            .is_empty());
    }

    #[test]
    fn apply_flag_updates_changes_only_matching_messages() {
        let mut db = Database::open_in_memory().unwrap();
        let (account_id, folder) = seed(&mut db);
        let first = db
            .upsert_message(&new_message(
                account_id,
                folder.id,
                1,
                "2025-04-15T10:00:00+00:00",
                "One",
                "one",
            ))
            .unwrap();
        let second = db
            .upsert_message(&new_message(
                account_id,
                folder.id,
                2,
                "2025-04-16T10:00:00+00:00",
                "Two",
                "two",
            ))
            .unwrap();

        assert_eq!(
            db.folder_message_flags(folder.id).unwrap(),
            vec![(1u32, "\\Seen".to_string()), (2u32, "\\Seen".to_string())]
        );

        let changed = db
            .apply_flag_updates(
                folder.id,
                &[
                    (2, "\\Flagged \\Seen".to_string()),
                    (99, "\\Deleted".to_string()),
                ],
            )
            .unwrap();
        assert_eq!(changed, 1);
        assert_eq!(db.get_message(first).unwrap().unwrap().flags, "\\Seen");
        assert_eq!(
            db.get_message(second).unwrap().unwrap().flags,
            "\\Flagged \\Seen"
        );
        assert_eq!(
            db.folder_message_flags(folder.id).unwrap(),
            vec![
                (1u32, "\\Seen".to_string()),
                (2u32, "\\Flagged \\Seen".to_string())
            ]
        );
    }

    #[test]
    fn delete_messages_by_uid_removes_messages_fts_and_attachments() {
        let mut db = Database::open_in_memory().unwrap();
        let (account_id, folder) = seed(&mut db);
        let mut removed = new_message(
            account_id,
            folder.id,
            5,
            "2025-04-15T10:00:00+00:00",
            "Removed message",
            "uniqueprunetoken",
        );
        removed.attachments.push(NewAttachment {
            filename: "gone.bin".to_string(),
            content_type: "application/octet-stream".to_string(),
            size: 4,
            data: b"data".to_vec(),
        });
        let removed_id = db.upsert_message(&removed).unwrap();
        let kept_id = db
            .upsert_message(&new_message(
                account_id,
                folder.id,
                6,
                "2025-04-16T10:00:00+00:00",
                "Kept message",
                "keepthisword",
            ))
            .unwrap();

        assert_eq!(db.delete_messages_by_uid(folder.id, &[5, 77]).unwrap(), 1);
        assert!(db.get_message(removed_id).unwrap().is_none());
        assert!(db
            .search_messages("uniqueprunetoken", 20)
            .unwrap()
            .is_empty());
        assert_eq!(db.search_messages("Removed", 20).unwrap().len(), 0);
        let attachments: i64 = db
            .conn
            .query_row("SELECT COUNT(*) FROM attachments", [], |row| row.get(0))
            .unwrap();
        assert_eq!(attachments, 0);

        assert!(db.get_message(kept_id).unwrap().is_some());
        assert_eq!(db.search_messages("keepthisword", 20).unwrap().len(), 1);
        assert_eq!(
            db.folder_message_flags(folder.id).unwrap(),
            vec![(6u32, "\\Seen".to_string())]
        );
    }

    #[test]
    fn stats_reports_totals_and_folder_filters() {
        let mut db = Database::open_in_memory().unwrap();
        let (account_id, inbox) = seed(&mut db);
        let archive = db.get_or_create_folder(account_id, "Archive").unwrap();
        let work_id = db
            .upsert_account(&account_cfg("work", "work@example.com"))
            .unwrap();
        let work_inbox = db.get_or_create_folder(work_id, "INBOX").unwrap();

        let mut first = new_message(
            account_id,
            inbox.id,
            1,
            "2025-04-15T10:00:00+00:00",
            "First",
            "hello",
        );
        first.flags = String::new();
        first.attachments.push(NewAttachment {
            filename: "a.pdf".to_string(),
            content_type: "application/pdf".to_string(),
            size: 100,
            data: vec![1, 2, 3],
        });
        db.upsert_message(&first).unwrap();
        let mut second = new_message(
            account_id,
            inbox.id,
            2,
            "2025-04-16T10:00:00+00:00",
            "Second",
            "world!!",
        );
        second.attachments.push(NewAttachment {
            filename: "b.txt".to_string(),
            content_type: "text/plain".to_string(),
            size: 25,
            data: vec![1],
        });
        second.attachments.push(NewAttachment {
            filename: "c.txt".to_string(),
            content_type: "text/plain".to_string(),
            size: 50,
            data: vec![2],
        });
        db.upsert_message(&second).unwrap();
        db.upsert_message(&new_message(
            account_id,
            archive.id,
            1,
            "2025-04-17T10:00:00+00:00",
            "Archived",
            "old",
        ))
        .unwrap();
        db.upsert_message(&new_message(
            work_id,
            work_inbox.id,
            1,
            "2025-04-18T10:00:00+00:00",
            "Work",
            "task",
        ))
        .unwrap();

        let all = db.stats(None, None).unwrap();
        assert_eq!(all.total_messages, 4);
        assert_eq!(all.unread_messages, 1);
        assert_eq!(all.messages_with_attachments, 2);
        assert_eq!(all.total_attachments, 3);
        assert_eq!(all.attachment_bytes, 175);
        assert_eq!(all.folders.len(), 3);
        assert_eq!(
            all.folders
                .iter()
                .map(|folder| (
                    folder.account.as_str(),
                    folder.folder.as_str(),
                    folder.total_messages
                ))
                .collect::<Vec<_>>(),
            vec![
                ("personal", "Archive", 1),
                ("personal", "INBOX", 2),
                ("work", "INBOX", 1)
            ]
        );

        let personal = db.stats(Some("personal"), None).unwrap();
        assert_eq!(personal.total_messages, 3);
        assert_eq!(personal.folders.len(), 2);
        let inbox_stats = db.stats(Some("personal"), Some("inbox")).unwrap();
        assert_eq!(inbox_stats.total_messages, 2);
        assert_eq!(inbox_stats.unread_messages, 1);
        assert_eq!(inbox_stats.total_attachments, 3);
        assert_eq!(inbox_stats.folders.len(), 1);
        assert_eq!(inbox_stats.folders[0].body_bytes, 5 + 7);

        let empty = db.stats(Some("nobody"), None).unwrap();
        assert_eq!(empty.total_messages, 0);
        assert!(empty.folders.is_empty());
    }

    #[test]
    fn update_message_flags_preserves_other_flags_and_reports_missing() {
        let mut db = Database::open_in_memory().unwrap();
        let (account_id, folder) = seed(&mut db);
        let mut msg = new_message(
            account_id,
            folder.id,
            1,
            "2025-04-15T10:00:00+00:00",
            "Flags",
            "body",
        );
        msg.flags = "\\Seen \\Flagged".to_string();
        let id = db.upsert_message(&msg).unwrap();

        let flags = db
            .update_message_flags(id, "\\Seen", false)
            .unwrap()
            .unwrap();
        assert_eq!(flags, "\\Flagged");
        let flags = db
            .update_message_flags(id, "\\Answered", true)
            .unwrap()
            .unwrap();
        assert_eq!(flags, "\\Flagged \\Answered");
        let flags = db
            .update_message_flags(id, "\\Flagged", true)
            .unwrap()
            .unwrap();
        assert_eq!(flags, "\\Answered \\Flagged");
        assert_eq!(
            db.get_message(id).unwrap().unwrap().flags,
            "\\Answered \\Flagged"
        );
        assert!(db
            .update_message_flags(999, "\\Seen", true)
            .unwrap()
            .is_none());
        assert!(db.update_message_flags(id, "Seen", true).is_err());
        assert!(db.update_message_flags(id, "\\Seen bad", true).is_err());
    }

    #[test]
    fn delete_message_by_id_removes_fts_and_attachments_only() {
        let mut db = Database::open_in_memory().unwrap();
        let (account_id, folder) = seed(&mut db);
        let mut msg = new_message(
            account_id,
            folder.id,
            1,
            "2025-04-15T10:00:00+00:00",
            "Delete me",
            "uniquedeletetoken",
        );
        msg.attachments.push(NewAttachment {
            filename: "a.txt".to_string(),
            content_type: "text/plain".to_string(),
            size: 3,
            data: b"abc".to_vec(),
        });
        let id = db.upsert_message(&msg).unwrap();
        let kept = db
            .upsert_message(&new_message(
                account_id,
                folder.id,
                2,
                "2025-04-16T10:00:00+00:00",
                "Keep me",
                "keep token",
            ))
            .unwrap();

        assert!(db.delete_message_by_id(id).unwrap());
        assert!(!db.delete_message_by_id(id).unwrap());
        assert!(!db.delete_message_by_id(12345).unwrap());
        assert!(db.get_message(id).unwrap().is_none());
        assert!(db.get_message(kept).unwrap().is_some());
        assert!(db
            .search_messages("uniquedeletetoken", 20)
            .unwrap()
            .is_empty());
        assert_eq!(db.search_messages("keep", 20).unwrap().len(), 1);
        let attachments: i64 = db
            .conn
            .query_row("SELECT COUNT(*) FROM attachments", [], |row| row.get(0))
            .unwrap();
        assert_eq!(attachments, 0);
    }

    #[test]
    fn integrity_check_returns_ok() {
        let db = Database::open_in_memory().unwrap();
        assert_eq!(db.integrity_check().unwrap(), "ok");
    }
}

//! Minimal MCP (Model Context Protocol) server over stdio.
//!
//! Transport: newline-delimited JSON-RPC 2.0 on stdin/stdout. Diagnostics go to
//! stderr only. The 1.0 tool surface is read-only: `mail_list`, `mail_search`,
//! `mail_get`, `mail_accounts`, `mail_folders` and `mail_stats`. Sending mail
//! from MCP is deliberately not exposed in 1.0.

use std::io::{self, BufRead, BufWriter, Write};
use std::path::Path;

use anyhow::{Context, Result};
use serde_json::{json, Map, Value};

use crate::config::Config;
use crate::db::{Database, MessageDetail};
use crate::sanitize::{html_to_text, sanitize_html};

/// Server name reported in `initialize`.
pub const SERVER_NAME: &str = "letterloom";
/// Protocol version used when the client does not request one.
pub const DEFAULT_PROTOCOL_VERSION: &str = "2024-11-05";

const PARSE_ERROR: i64 = -32700;
const INVALID_REQUEST: i64 = -32600;
const METHOD_NOT_FOUND: i64 = -32601;
const INVALID_PARAMS: i64 = -32602;

const LIST_DEFAULT_LIMIT: usize = 50;
const LIST_MAX_LIMIT: usize = 500;
const SEARCH_DEFAULT_LIMIT: usize = 20;
const SEARCH_MAX_LIMIT: usize = 200;

const KNOWN_TOOLS: &str =
    "mail_list, mail_search, mail_get, mail_accounts, mail_folders, mail_stats";

struct RpcError {
    code: i64,
    message: String,
}

impl RpcError {
    fn method_not_found(method: &str) -> Self {
        Self {
            code: METHOD_NOT_FOUND,
            message: format!("Method not found: {method}"),
        }
    }

    fn invalid_params(message: impl Into<String>) -> Self {
        Self {
            code: INVALID_PARAMS,
            message: message.into(),
        }
    }
}

fn success_response(id: Value, result: Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": result,
    })
}

fn error_response(id: Value, code: i64, message: impl Into<String>) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": {
            "code": code,
            "message": message.into(),
        },
    })
}

/// MCP request dispatcher. Kept separate from the stdio loop so it can be
/// exercised directly in unit tests.
pub struct McpServer<'a> {
    config: &'a Config,
    db: &'a mut Database,
}

impl<'a> McpServer<'a> {
    pub fn new(config: &'a Config, db: &'a mut Database) -> Self {
        Self { config, db }
    }

    /// Parses one input line and handles it. Returns `None` for notifications
    /// and for messages that must not receive a reply.
    pub fn handle_line(&mut self, line: &str) -> Option<Value> {
        match serde_json::from_str::<Value>(line) {
            Ok(value) => self.handle_request(value),
            Err(err) => Some(error_response(
                Value::Null,
                PARSE_ERROR,
                format!("Parse error: {err}"),
            )),
        }
    }

    /// Handles a parsed JSON-RPC message. Notifications (requests without an
    /// `id` member) never produce a response.
    pub fn handle_request(&mut self, request: Value) -> Option<Value> {
        let Some(obj) = request.as_object() else {
            return Some(error_response(
                Value::Null,
                INVALID_REQUEST,
                "Invalid Request: expected a JSON object",
            ));
        };
        let id = obj.get("id").cloned().unwrap_or(Value::Null);
        let has_id = obj.contains_key("id");

        if obj.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
            return Some(error_response(
                id,
                INVALID_REQUEST,
                "Invalid Request: jsonrpc must be \"2.0\"",
            ));
        }
        let Some(method) = obj.get("method").and_then(Value::as_str) else {
            return Some(error_response(
                id,
                INVALID_REQUEST,
                "Invalid Request: method must be a string",
            ));
        };

        if !has_id {
            // Notifications never get a response. `notifications/initialized`
            // and `notifications/cancelled` are expected and simply ignored.
            if method != "notifications/initialized" && method != "notifications/cancelled" {
                tracing::debug!(method, "ignoring unknown notification");
            }
            return None;
        }

        let params = obj.get("params").cloned().unwrap_or(Value::Null);
        let outcome: std::result::Result<Value, RpcError> = match method {
            "initialize" => Ok(self.initialize(&params)),
            "ping" => Ok(json!({})),
            "tools/list" => Ok(json!({ "tools": tool_definitions() })),
            "tools/call" => self.call_tool(&params),
            other => Err(RpcError::method_not_found(other)),
        };

        Some(match outcome {
            Ok(result) => success_response(id, result),
            Err(err) => error_response(id, err.code, err.message),
        })
    }

    fn initialize(&self, params: &Value) -> Value {
        let protocol_version = params
            .get("protocolVersion")
            .and_then(Value::as_str)
            .filter(|v| !v.trim().is_empty())
            .unwrap_or(DEFAULT_PROTOCOL_VERSION);
        json!({
            "protocolVersion": protocol_version,
            "capabilities": {
                "tools": { "listChanged": false }
            },
            "serverInfo": {
                "name": SERVER_NAME,
                "version": env!("CARGO_PKG_VERSION")
            },
            "instructions": "LetterLoom provides read-only access to a local email archive (SQLite + FTS5). Sync mail separately with `letterloom sync`. Tools: mail_list, mail_search, mail_get, mail_accounts, mail_folders and mail_stats. Search covers subject, sender, recipients and plain-text body; use quotes for phrases and a trailing * for prefix matching. HTML is sanitized before being returned and attachments are metadata only."
        })
    }

    fn call_tool(&mut self, params: &Value) -> std::result::Result<Value, RpcError> {
        let Some(obj) = params.as_object() else {
            return Err(RpcError::invalid_params(
                "tools/call params must be a JSON object",
            ));
        };
        let Some(name) = obj.get("name").and_then(Value::as_str) else {
            return Err(RpcError::invalid_params(
                "tools/call requires a string 'name'",
            ));
        };
        let args = match obj.get("arguments") {
            None | Some(Value::Null) => json!({}),
            Some(value) => value.clone(),
        };

        let outcome: std::result::Result<String, String> = match name {
            "mail_list" => self.tool_mail_list(&args),
            "mail_search" => self.tool_mail_search(&args),
            "mail_get" => self.tool_mail_get(&args),
            "mail_accounts" => self.tool_mail_accounts(&args),
            "mail_folders" => self.tool_mail_folders(&args),
            "mail_stats" => self.tool_mail_stats(&args),
            other => Err(format!(
                "Unknown tool '{other}'. Available tools: {KNOWN_TOOLS}."
            )),
        };

        match outcome {
            Ok(text) => Ok(json!({
                "content": [{ "type": "text", "text": text }]
            })),
            Err(message) => Ok(json!({
                "content": [{ "type": "text", "text": format!("Error: {message}") }],
                "isError": true
            })),
        }
    }

    fn tool_mail_list(&mut self, args: &Value) -> std::result::Result<String, String> {
        let map = args_object(args)?;
        reject_unknown_keys(map, &["account", "folder", "limit"])?;
        let account = optional_string(map, "account")?;
        let folder = optional_string(map, "folder")?;
        let limit = optional_limit(map, "limit", LIST_DEFAULT_LIMIT, 1, LIST_MAX_LIMIT)?;

        let rows = self
            .db
            .list_messages(account.as_deref(), folder.as_deref(), limit)
            .map_err(db_error)?;
        let messages: Vec<Value> = rows
            .iter()
            .map(|m| {
                json!({
                    "id": m.id,
                    "account": m.account,
                    "folder": m.folder,
                    "uid": m.uid,
                    "date": m.date,
                    "from": m.from_display(),
                    "from_addr": m.from_addr,
                    "from_name": m.from_name,
                    "subject": m.subject,
                    "has_attachments": m.has_attachments
                })
            })
            .collect();
        to_pretty_json(&json!({
            "count": messages.len(),
            "messages": messages
        }))
    }

    fn tool_mail_search(&mut self, args: &Value) -> std::result::Result<String, String> {
        let map = args_object(args)?;
        reject_unknown_keys(map, &["query", "limit"])?;
        let query = required_string(map, "query")?;
        let limit = optional_limit(map, "limit", SEARCH_DEFAULT_LIMIT, 1, SEARCH_MAX_LIMIT)?;

        let rows = self.db.search_messages(&query, limit).map_err(db_error)?;
        let results: Vec<Value> = rows
            .iter()
            .map(|hit| {
                json!({
                    "id": hit.id,
                    "date": hit.date,
                    "from": hit.from_display(),
                    "from_addr": hit.from_addr,
                    "from_name": hit.from_name,
                    "subject": hit.subject,
                    "snippet": hit.snippet
                })
            })
            .collect();
        to_pretty_json(&json!({
            "query": query,
            "count": results.len(),
            "results": results
        }))
    }

    fn tool_mail_get(&mut self, args: &Value) -> std::result::Result<String, String> {
        let map = args_object(args)?;
        reject_unknown_keys(map, &["id"])?;
        let id = required_positive_id(map, "id")?;

        let message = self
            .db
            .get_message(id)
            .map_err(db_error)?
            .ok_or_else(|| format!("Message {id} not found"))?;
        to_pretty_json(&message_to_json(&message))
    }

    fn tool_mail_folders(&mut self, args: &Value) -> std::result::Result<String, String> {
        let map = args_object(args)?;
        reject_unknown_keys(map, &["account", "folder"])?;
        let account = optional_string(map, "account")?;
        let folder = optional_string(map, "folder")?;
        let stats = self
            .db
            .stats(account.as_deref(), folder.as_deref())
            .map_err(db_error)?;
        to_pretty_json(&json!({
            "count": stats.folders.len(),
            "folders": stats.folders
        }))
    }

    fn tool_mail_stats(&mut self, args: &Value) -> std::result::Result<String, String> {
        let map = args_object(args)?;
        reject_unknown_keys(map, &["account", "folder"])?;
        let account = optional_string(map, "account")?;
        let folder = optional_string(map, "folder")?;
        let stats = self
            .db
            .stats(account.as_deref(), folder.as_deref())
            .map_err(db_error)?;
        to_pretty_json(&json!({
            "filters": {
                "account": account,
                "folder": folder
            },
            "total_messages": stats.total_messages,
            "unread_messages": stats.unread_messages,
            "messages_with_attachments": stats.messages_with_attachments,
            "total_attachments": stats.total_attachments,
            "body_bytes": stats.body_bytes,
            "attachment_bytes": stats.attachment_bytes,
            "folders": stats.folders
        }))
    }

    fn tool_mail_accounts(&mut self, args: &Value) -> std::result::Result<String, String> {
        let map = args_object(args)?;
        reject_unknown_keys(map, &[])?;

        let mut accounts: Vec<Value> = Vec::with_capacity(self.config.accounts.len());
        for account in &self.config.accounts {
            let indexed = self
                .db
                .account_message_count(&account.name)
                .map_err(db_error)?;
            accounts.push(json!({
                "name": account.name,
                "email": account.email,
                "username": account.username,
                "imap": {
                    "host": account.imap_host,
                    "port": account.imap_port,
                    "tls": account.imap_tls
                },
                "smtp": {
                    "host": account.smtp_host,
                    "port": account.smtp_port,
                    "tls": account.smtp_tls
                },
                "folders": account.folders,
                "indexed_messages": indexed
            }));
        }
        to_pretty_json(&json!({
            "count": accounts.len(),
            "accounts": accounts
        }))
    }
}

fn message_to_json(message: &MessageDetail) -> Value {
    // Defense in depth: stored HTML is already sanitized, sanitize again before
    // handing it to an AI client.
    let body_html = message
        .body_html
        .as_deref()
        .map(sanitize_html)
        .filter(|html| !html.trim().is_empty());
    let body_text = if message.body_text.trim().is_empty() {
        body_html
            .as_deref()
            .map(html_to_text)
            .unwrap_or_else(|| message.body_text.clone())
    } else {
        message.body_text.clone()
    };
    let attachments: Vec<Value> = message
        .attachments
        .iter()
        .map(|a| {
            json!({
                "id": a.id,
                "filename": a.filename,
                "content_type": a.content_type,
                "size": a.size
            })
        })
        .collect();

    json!({
        "id": message.id,
        "account": message.account,
        "folder": message.folder,
        "uid": message.uid,
        "message_id": message.message_id,
        "subject": message.subject,
        "from": message.from_display(),
        "from_addr": message.from_addr,
        "from_name": message.from_name,
        "to": message.to_addrs,
        "cc": message.cc_addrs,
        "date": message.date,
        "flags": message.flags,
        "body_text": body_text,
        "body_html": body_html,
        "has_attachments": message.has_attachments,
        "attachments": attachments
    })
}

fn db_error(err: anyhow::Error) -> String {
    format!("database error: {err:#}")
}

fn to_pretty_json(value: &Value) -> std::result::Result<String, String> {
    serde_json::to_string_pretty(value).map_err(|err| format!("failed to serialize result: {err}"))
}

fn args_object(args: &Value) -> std::result::Result<&Map<String, Value>, String> {
    args.as_object()
        .ok_or_else(|| "arguments must be a JSON object".to_string())
}

fn reject_unknown_keys(
    map: &Map<String, Value>,
    allowed: &[&str],
) -> std::result::Result<(), String> {
    let mut unknown: Vec<&str> = map
        .keys()
        .filter(|key| !allowed.contains(&key.as_str()))
        .map(String::as_str)
        .collect();
    if unknown.is_empty() {
        return Ok(());
    }
    unknown.sort_unstable();
    if allowed.is_empty() {
        Err(format!(
            "Unknown argument(s): {}. This tool takes no arguments.",
            unknown.join(", ")
        ))
    } else {
        Err(format!(
            "Unknown argument(s): {}. Allowed arguments: {}.",
            unknown.join(", "),
            allowed.join(", ")
        ))
    }
}

fn optional_string(
    map: &Map<String, Value>,
    key: &str,
) -> std::result::Result<Option<String>, String> {
    match map.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(value)) => {
            let trimmed = value.trim();
            if trimmed.is_empty() {
                Err(format!("'{key}' must be a non-empty string"))
            } else {
                Ok(Some(trimmed.to_string()))
            }
        }
        Some(_) => Err(format!("'{key}' must be a string")),
    }
}

fn required_string(map: &Map<String, Value>, key: &str) -> std::result::Result<String, String> {
    match optional_string(map, key)? {
        Some(value) => Ok(value),
        None => Err(format!("Missing required argument '{key}'")),
    }
}

fn required_positive_id(map: &Map<String, Value>, key: &str) -> std::result::Result<i64, String> {
    match map.get(key) {
        None | Some(Value::Null) => Err(format!("Missing required argument '{key}'")),
        Some(Value::Number(number)) => match number.as_i64() {
            Some(value) if value >= 1 => Ok(value),
            _ => Err(format!("'{key}' must be a positive integer")),
        },
        Some(_) => Err(format!("'{key}' must be a positive integer")),
    }
}

fn optional_limit(
    map: &Map<String, Value>,
    key: &str,
    default: usize,
    min: usize,
    max: usize,
) -> std::result::Result<usize, String> {
    match map.get(key) {
        None | Some(Value::Null) => Ok(default),
        Some(Value::Number(number)) => match number.as_i64() {
            Some(value) if value >= min as i64 && value <= max as i64 => Ok(value as usize),
            _ => Err(format!(
                "'{key}' must be an integer between {min} and {max}"
            )),
        },
        Some(_) => Err(format!(
            "'{key}' must be an integer between {min} and {max}"
        )),
    }
}

fn tool_definitions() -> Value {
    json!([
        {
            "name": "mail_list",
            "description": "List recent indexed emails, newest first. Optionally filter by account name and folder name. Returns id, date, sender, subject, account, folder and attachment flag. Use mail_get with an id to read a message.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "account": {
                        "type": "string",
                        "description": "Exact account name from letterloom.toml, for example \"personal\"."
                    },
                    "folder": {
                        "type": "string",
                        "description": "Folder name, for example \"INBOX\"."
                    },
                    "limit": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": LIST_MAX_LIMIT,
                        "default": LIST_DEFAULT_LIMIT,
                        "description": "Maximum number of messages to return."
                    }
                },
                "additionalProperties": false
            },
            "annotations": { "readOnlyHint": true }
        },
        {
            "name": "mail_search",
            "description": "Full-text search (SQLite FTS5) across subject, sender, recipients and plain-text body. Multiple words are combined with AND. Wrap words in double quotes for an exact phrase and use a trailing * for prefix matching, for example: invoice \"payment terms\" 2025*. Returns matching ids with a highlighted snippet.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "query": {
                        "type": "string",
                        "minLength": 1,
                        "description": "Search query."
                    },
                    "limit": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": SEARCH_MAX_LIMIT,
                        "default": SEARCH_DEFAULT_LIMIT,
                        "description": "Maximum number of results to return."
                    }
                },
                "required": ["query"],
                "additionalProperties": false
            },
            "annotations": { "readOnlyHint": true }
        },
        {
            "name": "mail_get",
            "description": "Fetch one indexed email by its local numeric id: headers, plain-text body, sanitized HTML body and attachment metadata (names, content types, sizes). Attachment contents are not stored.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "id": {
                        "type": "integer",
                        "minimum": 1,
                        "description": "Local message id returned by mail_list or mail_search."
                    }
                },
                "required": ["id"],
                "additionalProperties": false
            },
            "annotations": { "readOnlyHint": true }
        },
        {
            "name": "mail_accounts",
            "description": "List configured accounts (names, addresses, IMAP/SMTP hosts, folders and how many messages are indexed locally). Passwords and secrets are never returned.",
            "inputSchema": {
                "type": "object",
                "properties": {},
                "additionalProperties": false
            },
            "annotations": { "readOnlyHint": true }
        },
        {
            "name": "mail_folders",
            "description": "List indexed folders with per-folder message counts, unread counts, attachment counts and stored byte sizes. Optionally filter by exact account name and folder name. Read-only.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "account": {
                        "type": "string",
                        "description": "Exact account name from letterloom.toml."
                    },
                    "folder": {
                        "type": "string",
                        "description": "Folder name, for example \"INBOX\" (case-insensitive)."
                    }
                },
                "additionalProperties": false
            },
            "annotations": { "readOnlyHint": true }
        },
        {
            "name": "mail_stats",
            "description": "Return aggregate mailbox statistics for indexed messages: total and unread messages, messages with attachments, attachment count, stored body and attachment byte totals, plus per-folder breakdown. Optionally filter by exact account name and folder name. Read-only.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "account": {
                        "type": "string",
                        "description": "Exact account name from letterloom.toml."
                    },
                    "folder": {
                        "type": "string",
                        "description": "Folder name, for example \"INBOX\" (case-insensitive)."
                    }
                },
                "additionalProperties": false
            },
            "annotations": { "readOnlyHint": true }
        }
    ])
}

/// Runs the MCP stdio server until stdin is closed.
///
/// All diagnostics are written to stderr; stdout carries only newline-delimited
/// JSON-RPC responses.
pub fn serve_stdio(config: &Config, db_path: &Path) -> Result<()> {
    let mut db = Database::open(db_path).with_context(|| {
        format!(
            "failed to open database '{}' for MCP server",
            db_path.display()
        )
    })?;
    let mut server = McpServer::new(config, &mut db);

    eprintln!(
        "letterloom {} MCP server ready (stdio, read-only tools: {KNOWN_TOOLS})",
        env!("CARGO_PKG_VERSION")
    );

    let stdin = io::stdin();
    let stdout = io::stdout();
    let mut input = stdin.lock();
    let mut output = BufWriter::new(stdout.lock());
    let mut line = String::new();

    loop {
        line.clear();
        let bytes = input
            .read_line(&mut line)
            .context("failed to read from stdin")?;
        if bytes == 0 {
            break;
        }
        if line.trim().is_empty() {
            continue;
        }
        let response = server.handle_line(&line);
        if let Some(response) = response {
            if let Some(error) = response.get("error") {
                eprintln!(
                    "letterloom mcp: JSON-RPC error {}: {}",
                    error.get("code").and_then(Value::as_i64).unwrap_or(0),
                    error.get("message").and_then(Value::as_str).unwrap_or("")
                );
            }
            let serialized = serde_json::to_string(&response)
                .context("failed to serialize JSON-RPC response")?;
            writeln!(output, "{serialized}").context("failed to write to stdout")?;
            output.flush().context("failed to flush stdout")?;
        }
    }

    eprintln!("letterloom MCP server: input closed, shutting down");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::{NewAttachment, NewMessage};

    fn test_config() -> Config {
        Config::from_toml_str(
            r#"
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
password_env = "LETTERLOOM_MCP_TEST_PASSWORD"
folders = ["INBOX", "Archive"]
"#,
        )
        .unwrap()
    }

    fn message(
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
            to_addrs: "me@example.com".to_string(),
            cc_addrs: String::new(),
            date: date.to_string(),
            flags: "\\Seen".to_string(),
            body_text: body.to_string(),
            body_html: Some("<p>Hello <b>there</b></p>".to_string()),
            attachments: Vec::new(),
        }
    }

    fn seeded_db(config: &Config) -> Database {
        let mut db = Database::open_in_memory().unwrap();
        let account_id = db.upsert_account(&config.accounts[0]).unwrap();
        let inbox = db.get_or_create_folder(account_id, "INBOX").unwrap();
        let archive = db.get_or_create_folder(account_id, "Archive").unwrap();

        let mut first = message(
            account_id,
            inbox.id,
            1,
            "2025-04-15T10:00:00+00:00",
            "Quarterly budget",
            "The forecast is ready. Please review the numbers.",
        );
        first.body_html = Some(
            "<p>Hello</p><script>alert('xss')</script><a href=\"javascript:alert(1)\">bad</a>"
                .to_string(),
        );
        first.attachments.push(NewAttachment {
            filename: "report.pdf".to_string(),
            content_type: "application/pdf".to_string(),
            size: 1234,
            data: Vec::new(),
        });
        db.upsert_message(&first).unwrap();

        let second = message(
            account_id,
            archive.id,
            7,
            "2025-04-16T12:00:00+00:00",
            "Archived newsletter",
            "Weekly digest with a forecast summary.",
        );
        db.upsert_message(&second).unwrap();
        db
    }

    fn request(server: &mut McpServer<'_>, value: Value) -> Value {
        server
            .handle_request(value)
            .expect("request with id must produce a response")
    }

    fn call_tool(server: &mut McpServer<'_>, name: &str, arguments: Value) -> Value {
        request(
            server,
            json!({
                "jsonrpc": "2.0",
                "id": 99,
                "method": "tools/call",
                "params": { "name": name, "arguments": arguments }
            }),
        )
    }

    fn tool_text(response: &Value) -> String {
        response["result"]["content"][0]["text"]
            .as_str()
            .expect("tool result text")
            .to_string()
    }

    #[test]
    fn initialize_negotiates_protocol_version_and_reports_capabilities() {
        let config = test_config();
        let mut db = Database::open_in_memory().unwrap();
        let mut server = McpServer::new(&config, &mut db);

        let response = request(
            &mut server,
            json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "initialize",
                "params": {
                    "protocolVersion": "2025-03-26",
                    "capabilities": {},
                    "clientInfo": { "name": "test", "version": "0.1" }
                }
            }),
        );
        assert_eq!(response["jsonrpc"], "2.0");
        assert_eq!(response["id"], 1);
        let result = &response["result"];
        assert_eq!(result["protocolVersion"], "2025-03-26");
        assert!(result["capabilities"]["tools"].is_object());
        assert_eq!(result["serverInfo"]["name"], "letterloom");
        assert_eq!(result["serverInfo"]["version"], env!("CARGO_PKG_VERSION"));
        assert!(result["instructions"].as_str().is_some());

        let fallback = request(
            &mut server,
            json!({ "jsonrpc": "2.0", "id": "init-2", "method": "initialize" }),
        );
        assert_eq!(fallback["result"]["protocolVersion"], "2024-11-05");
        assert_eq!(fallback["id"], "init-2");
    }

    #[test]
    fn notifications_get_no_response() {
        let config = test_config();
        let mut db = Database::open_in_memory().unwrap();
        let mut server = McpServer::new(&config, &mut db);

        assert!(server
            .handle_request(json!({"jsonrpc": "2.0", "method": "notifications/initialized"}))
            .is_none());
        assert!(server
            .handle_request(json!({"jsonrpc": "2.0", "method": "notifications/cancelled", "params": {"requestId": 1}}))
            .is_none());
        assert!(server
            .handle_request(json!({"jsonrpc": "2.0", "method": "ping"}))
            .is_none());
    }

    #[test]
    fn ping_returns_empty_result() {
        let config = test_config();
        let mut db = Database::open_in_memory().unwrap();
        let mut server = McpServer::new(&config, &mut db);
        let response = request(
            &mut server,
            json!({"jsonrpc": "2.0", "id": 5, "method": "ping"}),
        );
        assert_eq!(response["result"], json!({}));
    }

    #[test]
    fn tools_list_exposes_only_read_only_mail_tools() {
        let config = test_config();
        let mut db = Database::open_in_memory().unwrap();
        let mut server = McpServer::new(&config, &mut db);
        let response = request(
            &mut server,
            json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"}),
        );
        let tools = response["result"]["tools"].as_array().unwrap();
        let names: Vec<&str> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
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
        assert!(!names.contains(&"mail_send"));

        for tool in tools {
            assert_eq!(tool["annotations"]["readOnlyHint"], true);
            assert_eq!(tool["inputSchema"]["type"], "object");
            assert!(tool["description"].as_str().is_some_and(|d| !d.is_empty()));
        }
        let search = tools.iter().find(|t| t["name"] == "mail_search").unwrap();
        assert_eq!(search["inputSchema"]["required"], json!(["query"]));
        let get = tools.iter().find(|t| t["name"] == "mail_get").unwrap();
        assert_eq!(get["inputSchema"]["required"], json!(["id"]));
    }

    #[test]
    fn mail_list_returns_newest_first_and_supports_filters() {
        let config = test_config();
        let mut db = seeded_db(&config);
        let mut server = McpServer::new(&config, &mut db);

        let response = call_tool(&mut server, "mail_list", json!({}));
        assert!(response["result"].get("isError").is_none());
        let payload: Value = serde_json::from_str(&tool_text(&response)).unwrap();
        assert_eq!(payload["count"], 2);
        assert_eq!(payload["messages"][0]["subject"], "Archived newsletter");
        assert_eq!(payload["messages"][1]["subject"], "Quarterly budget");
        assert_eq!(payload["messages"][1]["from"], "Alice <alice@example.com>");
        assert_eq!(payload["messages"][1]["account"], "personal");
        assert_eq!(payload["messages"][1]["folder"], "INBOX");

        let limited = call_tool(
            &mut server,
            "mail_list",
            json!({"account": "personal", "folder": "INBOX", "limit": 1}),
        );
        let payload: Value = serde_json::from_str(&tool_text(&limited)).unwrap();
        assert_eq!(payload["count"], 1);
        assert_eq!(payload["messages"][0]["subject"], "Quarterly budget");

        let empty = call_tool(&mut server, "mail_list", json!({"account": "nobody"}));
        let payload: Value = serde_json::from_str(&tool_text(&empty)).unwrap();
        assert_eq!(payload["count"], 0);

        let invalid = call_tool(&mut server, "mail_list", json!({"limit": 0}));
        assert_eq!(invalid["result"]["isError"], true);
        let invalid = call_tool(&mut server, "mail_list", json!({"folder": 5}));
        assert_eq!(invalid["result"]["isError"], true);
        let invalid = call_tool(&mut server, "mail_list", json!({"bogus": true}));
        assert_eq!(invalid["result"]["isError"], true);
        assert!(tool_text(&invalid).starts_with("Error:"));
    }

    #[test]
    fn mail_search_full_text_and_validation() {
        let config = test_config();
        let mut db = seeded_db(&config);
        let mut server = McpServer::new(&config, &mut db);

        let response = call_tool(&mut server, "mail_search", json!({"query": "forecast"}));
        assert!(response["result"].get("isError").is_none());
        let payload: Value = serde_json::from_str(&tool_text(&response)).unwrap();
        assert_eq!(payload["count"], 2);
        assert_eq!(payload["query"], "forecast");
        assert!(payload["results"][0]["snippet"]
            .as_str()
            .unwrap()
            .contains("forecast"));

        let one = call_tool(
            &mut server,
            "mail_search",
            json!({"query": "quarterly", "limit": 1}),
        );
        let payload: Value = serde_json::from_str(&tool_text(&one)).unwrap();
        assert_eq!(payload["count"], 1);
        assert_eq!(payload["results"][0]["subject"], "Quarterly budget");

        let none = call_tool(
            &mut server,
            "mail_search",
            json!({"query": "nothingmatches"}),
        );
        let payload: Value = serde_json::from_str(&tool_text(&none)).unwrap();
        assert_eq!(payload["count"], 0);
        assert_eq!(payload["results"], json!([]));

        for bad_args in [
            json!({}),
            json!({"query": ""}),
            json!({"query": "   "}),
            json!({"query": 123}),
            json!({"query": "forecast", "limit": 0}),
            json!({"query": "forecast", "limit": 201}),
            json!({"query": "forecast", "limit": "10"}),
            json!({"query": "forecast", "extra": 1}),
        ] {
            let invalid = call_tool(&mut server, "mail_search", bad_args.clone());
            assert_eq!(
                invalid["result"]["isError"], true,
                "expected isError for args {bad_args}"
            );
        }
    }

    #[test]
    fn mail_get_returns_sanitized_message_and_attachments() {
        let config = test_config();
        let mut db = seeded_db(&config);
        let mut server = McpServer::new(&config, &mut db);

        let list = call_tool(&mut server, "mail_list", json!({"folder": "INBOX"}));
        let payload: Value = serde_json::from_str(&tool_text(&list)).unwrap();
        let id = payload["messages"][0]["id"].as_i64().unwrap();

        let response = call_tool(&mut server, "mail_get", json!({"id": id}));
        assert!(response["result"].get("isError").is_none());
        let message: Value = serde_json::from_str(&tool_text(&response)).unwrap();
        assert_eq!(message["id"], id);
        assert_eq!(message["subject"], "Quarterly budget");
        assert_eq!(message["from"], "Alice <alice@example.com>");
        let body_text = message["body_text"].as_str().unwrap();
        assert!(body_text.contains("forecast"));
        let body_html = message["body_html"].as_str().unwrap();
        assert!(body_html.contains("<p>Hello</p>"));
        assert!(!body_html.to_lowercase().contains("<script"));
        assert!(!body_html.contains("alert('xss')"));
        assert!(!body_html.contains("javascript:"));
        assert_eq!(message["attachments"].as_array().unwrap().len(), 1);
        assert_eq!(message["attachments"][0]["filename"], "report.pdf");
        assert_eq!(message["attachments"][0]["content_type"], "application/pdf");
        assert_eq!(message["attachments"][0]["size"], 1234);
        assert_eq!(message["has_attachments"], true);

        for bad_args in [
            json!({}),
            json!({"id": 0}),
            json!({"id": -1}),
            json!({"id": "1"}),
            json!({"id": 1.5}),
            json!({"id": 1, "extra": true}),
        ] {
            let invalid = call_tool(&mut server, "mail_get", bad_args.clone());
            assert_eq!(
                invalid["result"]["isError"], true,
                "expected isError for args {bad_args}"
            );
        }

        let missing = call_tool(&mut server, "mail_get", json!({"id": 999999}));
        assert_eq!(missing["result"]["isError"], true);
        assert!(tool_text(&missing).contains("not found"));
    }

    #[test]
    fn mail_accounts_lists_config_without_secrets() {
        let config = test_config();
        let mut db = seeded_db(&config);
        let mut server = McpServer::new(&config, &mut db);

        let response = call_tool(&mut server, "mail_accounts", json!({}));
        assert!(response["result"].get("isError").is_none());
        let text = tool_text(&response);
        assert!(!text.to_lowercase().contains("password"));
        let payload: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(payload["count"], 1);
        let account = &payload["accounts"][0];
        assert_eq!(account["name"], "personal");
        assert_eq!(account["email"], "me@example.com");
        assert_eq!(account["imap"]["host"], "imap.example.com");
        assert_eq!(account["imap"]["port"], 993);
        assert_eq!(account["smtp"]["tls"], true);
        assert_eq!(account["folders"], json!(["INBOX", "Archive"]));
        assert_eq!(account["indexed_messages"], 2);

        let invalid = call_tool(&mut server, "mail_accounts", json!({"unexpected": 1}));
        assert_eq!(invalid["result"]["isError"], true);
    }

    #[test]
    fn unknown_tool_and_protocol_errors() {
        let config = test_config();
        let mut db = Database::open_in_memory().unwrap();
        let mut server = McpServer::new(&config, &mut db);

        let unknown_tool = call_tool(&mut server, "mail_send", json!({}));
        assert_eq!(unknown_tool["result"]["isError"], true);
        assert!(tool_text(&unknown_tool).contains("Unknown tool"));

        let unknown_method = request(
            &mut server,
            json!({"jsonrpc": "2.0", "id": 3, "method": "resources/list"}),
        );
        assert_eq!(unknown_method["error"]["code"], METHOD_NOT_FOUND);
        assert!(unknown_method["error"]["message"]
            .as_str()
            .unwrap()
            .contains("resources/list"));
        assert!(unknown_method.get("result").is_none());

        let missing_name = request(
            &mut server,
            json!({"jsonrpc": "2.0", "id": 4, "method": "tools/call", "params": {}}),
        );
        assert_eq!(missing_name["error"]["code"], INVALID_PARAMS);

        let bad_params = request(
            &mut server,
            json!({"jsonrpc": "2.0", "id": 5, "method": "tools/call", "params": []}),
        );
        assert_eq!(bad_params["error"]["code"], INVALID_PARAMS);

        let malformed = server.handle_line("{not json").unwrap();
        assert_eq!(malformed["error"]["code"], PARSE_ERROR);
        assert_eq!(malformed["id"], Value::Null);

        let non_object = server.handle_line("[1, 2, 3]").unwrap();
        assert_eq!(non_object["error"]["code"], INVALID_REQUEST);

        let wrong_version = request(
            &mut server,
            json!({"jsonrpc": "1.0", "id": 6, "method": "ping"}),
        );
        assert_eq!(wrong_version["error"]["code"], INVALID_REQUEST);

        let missing_method = request(&mut server, json!({"jsonrpc": "2.0", "id": 7}));
        assert_eq!(missing_method["error"]["code"], INVALID_REQUEST);
    }

    #[test]
    fn tool_call_accepts_null_or_missing_arguments_for_mail_accounts() {
        let config = test_config();
        let mut db = Database::open_in_memory().unwrap();
        let mut server = McpServer::new(&config, &mut db);

        let a = request(
            &mut server,
            json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": "mail_accounts"}}),
        );
        assert!(a["result"].get("isError").is_none());
        let b = request(
            &mut server,
            json!({"jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": {"name": "mail_accounts", "arguments": null}}),
        );
        assert!(b["result"].get("isError").is_none());
        let payload: Value = serde_json::from_str(&tool_text(&b)).unwrap();
        assert_eq!(payload["count"], 1);
    }

    #[test]
    fn mail_folders_and_stats_report_counts_without_content() {
        let config = test_config();
        let mut db = seeded_db(&config);
        let mut server = McpServer::new(&config, &mut db);

        let folders = call_tool(&mut server, "mail_folders", json!({}));
        assert!(folders["result"].get("isError").is_none());
        let payload: Value = serde_json::from_str(&tool_text(&folders)).unwrap();
        assert_eq!(payload["count"], 2);
        let inbox = payload["folders"]
            .as_array()
            .unwrap()
            .iter()
            .find(|folder| folder["folder"] == "INBOX")
            .unwrap();
        assert_eq!(inbox["total_messages"], 1);
        assert_eq!(inbox["unread_messages"], 0);
        assert_eq!(inbox["messages_with_attachments"], 1);
        assert_eq!(inbox["total_attachments"], 1);
        assert!(inbox.get("body_text").is_none());

        let stats = call_tool(&mut server, "mail_stats", json!({"folder": "inbox"}));
        assert!(stats["result"].get("isError").is_none());
        let payload: Value = serde_json::from_str(&tool_text(&stats)).unwrap();
        assert_eq!(payload["filters"]["folder"], "inbox");
        assert_eq!(payload["total_messages"], 1);
        assert_eq!(payload["unread_messages"], 0);
        assert_eq!(payload["total_attachments"], 1);
        assert_eq!(payload["attachment_bytes"], 1234);
        assert_eq!(payload["folders"].as_array().unwrap().len(), 1);

        let invalid = call_tool(&mut server, "mail_stats", json!({"bogus": 1}));
        assert_eq!(invalid["result"]["isError"], true);
    }
}

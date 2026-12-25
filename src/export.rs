//! Rendering of locally stored messages as mbox or JSON Lines.
//!
//! The export is built from the normalized SQLite rows, not from the original
//! MIME source (which is not stored), so it is intentionally lossy: see the
//! README for the exact limitations.

use anyhow::Result;
use chrono::{DateTime, Utc};
use serde::Serialize;

use crate::db::{Attachment, MessageDetail};
use crate::sanitize::{html_to_text, sanitize_html};

/// Supported export formats.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum ExportFormat {
    Mbox,
    Jsonl,
}

impl ExportFormat {
    /// Name of the format as accepted by `--format`.
    pub fn label(self) -> &'static str {
        match self {
            Self::Mbox => "mbox",
            Self::Jsonl => "jsonl",
        }
    }
}

fn clean_header(value: &str) -> String {
    value
        .chars()
        .map(|c| if c == '\r' || c == '\n' { ' ' } else { c })
        .collect::<String>()
        .trim()
        .to_string()
}

/// Sender address for the mbox `From ` separator line. Whitespace is not
/// allowed there, so it is replaced with underscores.
fn mbox_sender(message: &MessageDetail) -> String {
    let addr = clean_header(&message.from_addr);
    if addr.is_empty() {
        "MAILER-DAEMON".to_string()
    } else {
        addr.split_whitespace().collect::<Vec<_>>().join("_")
    }
}

/// Converts a stored RFC 3339 (or RFC 2822) date to the `asctime` format used
/// on mbox separator lines, in UTC. Unknown dates fall back to the Unix epoch.
fn mbox_date(date: &str) -> String {
    let parsed = DateTime::parse_from_rfc3339(date)
        .or_else(|_| DateTime::parse_from_rfc2822(date))
        .ok();
    match parsed {
        Some(dt) => dt
            .with_timezone(&Utc)
            .format("%a %b %e %H:%M:%S %Y")
            .to_string(),
        None => "Thu Jan  1 00:00:00 1970".to_string(),
    }
}

/// Plain-text body: stored `body_text`, falling back to sanitized HTML
/// converted to text for rows that have no plain-text part.
fn export_body(message: &MessageDetail) -> String {
    if !message.body_text.trim().is_empty() {
        message.body_text.clone()
    } else if let Some(html) = &message.body_html {
        html_to_text(&sanitize_html(html))
    } else {
        String::new()
    }
}

/// Escapes body lines that would otherwise be mistaken for an mbox message
/// separator (`From ` at the start of a line becomes `>From `).
fn escape_mbox_body(body: &str) -> String {
    let normalized = body.replace("\r\n", "\n").replace('\r', "\n");
    normalized
        .split('\n')
        .map(|line| {
            if line.starts_with("From ") {
                format!(">{line}")
            } else {
                line.to_string()
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Formats one message as an mbox entry: separator line, selected headers, a
/// blank line, the plain-text body and a terminating blank line.
pub fn format_mbox_message(message: &MessageDetail) -> String {
    let mut out = String::new();
    out.push_str(&format!(
        "From {} {}\n",
        mbox_sender(message),
        mbox_date(&message.date)
    ));
    let from = clean_header(&message.from_display());
    if !from.is_empty() {
        out.push_str(&format!("From: {from}\n"));
    }
    let to = clean_header(&message.to_addrs);
    if !to.is_empty() {
        out.push_str(&format!("To: {to}\n"));
    }
    let cc = clean_header(&message.cc_addrs);
    if !cc.is_empty() {
        out.push_str(&format!("Cc: {cc}\n"));
    }
    out.push_str(&format!("Subject: {}\n", clean_header(&message.subject)));
    let date = DateTime::parse_from_rfc3339(&message.date)
        .map(|dt| dt.to_rfc2822())
        .unwrap_or_else(|_| clean_header(&message.date));
    out.push_str(&format!("Date: {date}\n"));
    if let Some(message_id) = message
        .message_id
        .as_deref()
        .map(clean_header)
        .filter(|id| !id.is_empty())
    {
        out.push_str(&format!("Message-ID: {message_id}\n"));
    }
    out.push('\n');

    let body = escape_mbox_body(&export_body(message));
    let body = body.trim_end_matches('\n');
    if !body.is_empty() {
        out.push_str(body);
        out.push('\n');
    }
    // Blank line terminating the entry (and separating it from the next one).
    out.push('\n');
    out
}

/// Formats all messages as a single mbox stream.
pub fn format_mbox(messages: &[MessageDetail]) -> String {
    messages.iter().map(format_mbox_message).collect()
}

#[derive(Debug, Serialize)]
struct ExportRecord<'a> {
    id: i64,
    account: &'a str,
    folder: &'a str,
    uid: i64,
    message_id: Option<&'a str>,
    subject: &'a str,
    from_addr: &'a str,
    from_name: Option<&'a str>,
    to_addrs: &'a str,
    cc_addrs: &'a str,
    date: &'a str,
    flags: &'a str,
    body_text: &'a str,
    attachments: &'a [Attachment],
}

/// Formats all messages as JSON Lines (one JSON object per line, ending with
/// a newline). Attachment contents are never included.
pub fn format_jsonl(messages: &[MessageDetail]) -> Result<String> {
    let mut out = String::new();
    for message in messages {
        let record = ExportRecord {
            id: message.id,
            account: &message.account,
            folder: &message.folder,
            uid: message.uid,
            message_id: message.message_id.as_deref(),
            subject: &message.subject,
            from_addr: &message.from_addr,
            from_name: message.from_name.as_deref(),
            to_addrs: &message.to_addrs,
            cc_addrs: &message.cc_addrs,
            date: &message.date,
            flags: &message.flags,
            body_text: &message.body_text,
            attachments: &message.attachments,
        };
        out.push_str(&serde_json::to_string(&record)?);
        out.push('\n');
    }
    Ok(out)
}

/// Renders messages in the requested format.
pub fn render_export(messages: &[MessageDetail], format: ExportFormat) -> Result<String> {
    match format {
        ExportFormat::Mbox => Ok(format_mbox(messages)),
        ExportFormat::Jsonl => format_jsonl(messages),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn detail() -> MessageDetail {
        MessageDetail {
            id: 5,
            account_id: 1,
            folder_id: 2,
            account: "personal".to_string(),
            folder: "INBOX".to_string(),
            uid: 42,
            message_id: Some("<m42@example.com>".to_string()),
            subject: "Report\nline".to_string(),
            from_addr: "alice@example.com".to_string(),
            from_name: Some("Alice".to_string()),
            to_addrs: "bob@example.com".to_string(),
            cc_addrs: "carol@example.com".to_string(),
            date: "2025-04-17T11:12:00+02:00".to_string(),
            flags: "\\Seen".to_string(),
            body_text: "Hello Bob\nFrom Alice\nbye".to_string(),
            body_html: Some("<p>fallback</p>".to_string()),
            has_attachments: true,
            attachments: vec![Attachment {
                id: 9,
                filename: "report.pdf".to_string(),
                content_type: "application/pdf".to_string(),
                size: 2048,
            }],
        }
    }

    #[test]
    fn mbox_message_has_separator_headers_body_and_blank_line() {
        let rendered = format_mbox_message(&detail());
        assert!(rendered.starts_with("From alice@example.com Thu Apr 17 09:12:00 2025\n"));
        assert!(rendered.contains("From: Alice <alice@example.com>\n"));
        assert!(rendered.contains("To: bob@example.com\n"));
        assert!(rendered.contains("Cc: carol@example.com\n"));
        assert!(rendered.contains("Subject: Report line\n"));
        assert!(rendered.contains("Date: Thu, 17 Apr 2025 11:12:00 +0200\n"));
        assert!(rendered.contains("Message-ID: <m42@example.com>\n"));
        assert!(rendered.contains("\n\nHello Bob\n>From Alice\nbye\n\n"));
        assert!(rendered.ends_with("\n\n"));
        assert_eq!(format_mbox(&[detail()]), rendered);
        assert_eq!(format_mbox(&[]), "");
    }

    #[test]
    fn mbox_falls_back_to_sanitized_html_and_handles_missing_sender_date() {
        let mut message = detail();
        message.from_addr = String::new();
        message.from_name = None;
        message.body_text = String::new();
        message.body_html = Some("<p>Hello <b>Bob</b></p><script>bad()</script>".to_string());
        message.date = "not a date".to_string();
        message.message_id = None;
        message.to_addrs = String::new();
        message.cc_addrs = String::new();
        let rendered = format_mbox_message(&message);
        assert!(rendered.starts_with("From MAILER-DAEMON Thu Jan  1 00:00:00 1970\n"));
        assert!(!rendered.contains("From: "));
        assert!(!rendered.contains("To: "));
        assert!(!rendered.contains("Cc: "));
        assert!(!rendered.contains("Message-ID: "));
        assert!(rendered.contains("Hello Bob"));
        assert!(!rendered.contains("bad()"));
    }

    #[test]
    fn jsonl_emits_metadata_body_and_attachment_metadata_without_contents() {
        let rendered = format_jsonl(&[detail()]).unwrap();
        assert_eq!(rendered.lines().count(), 1);
        let value: serde_json::Value = serde_json::from_str(rendered.trim()).unwrap();
        assert_eq!(value["id"], 5);
        assert_eq!(value["account"], "personal");
        assert_eq!(value["folder"], "INBOX");
        assert_eq!(value["uid"], 42);
        assert_eq!(value["message_id"], "<m42@example.com>");
        assert_eq!(value["subject"], "Report\nline");
        assert_eq!(value["from_addr"], "alice@example.com");
        assert_eq!(value["from_name"], "Alice");
        assert_eq!(value["to_addrs"], "bob@example.com");
        assert_eq!(value["cc_addrs"], "carol@example.com");
        assert_eq!(value["date"], "2025-04-17T11:12:00+02:00");
        assert_eq!(value["flags"], "\\Seen");
        assert_eq!(value["body_text"], "Hello Bob\nFrom Alice\nbye");
        assert_eq!(value["attachments"][0]["filename"], "report.pdf");
        assert_eq!(value["attachments"][0]["content_type"], "application/pdf");
        assert_eq!(value["attachments"][0]["size"], 2048);
        assert!(value["attachments"][0].get("data").is_none());
        assert!(value.get("body_html").is_none());

        assert_eq!(format_jsonl(&[]).unwrap(), "");
        assert_eq!(
            render_export(&[detail()], ExportFormat::Jsonl).unwrap(),
            rendered
        );
    }
}

//! MIME parsing: raw RFC 5322 bytes -> normalized fields, sanitized HTML,
//! plain text and attachment metadata.

use mail_parser::{Addr, Address, MessageParser, MimeHeaders, PartType};
use thiserror::Error;

use crate::sanitize::{html_to_text, sanitize_html};

/// Errors produced while parsing a raw message.
#[derive(Debug, Error)]
pub enum MimeError {
    /// `mail-parser` could not recognize the input as a MIME message.
    #[error("could not parse message as MIME")]
    Unparseable,
}

/// Attachment metadata and contents.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedAttachment {
    pub filename: String,
    pub content_type: String,
    pub size: usize,
    pub data: Vec<u8>,
}

/// Normalized representation of a parsed message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedMessage {
    pub message_id: Option<String>,
    pub subject: String,
    pub from_addr: String,
    pub from_name: Option<String>,
    pub to_addrs: Vec<String>,
    pub cc_addrs: Vec<String>,
    pub date: String,
    pub body_text: String,
    pub body_html: Option<String>,
    pub attachments: Vec<ParsedAttachment>,
}

/// Removes control characters from a header value so it is safe to store and
/// print on one line.
fn clean_header(value: &str) -> String {
    value
        .chars()
        .map(|c| {
            if c == '\r' || c == '\n' || c == '\t' {
                ' '
            } else {
                c
            }
        })
        .collect::<String>()
        .trim()
        .to_string()
}

fn format_addr(addr: &Addr<'_>) -> Option<String> {
    let email = clean_header(addr.address()?);
    if email.is_empty() {
        return None;
    }
    match addr.name().map(clean_header).filter(|n| !n.is_empty()) {
        Some(name) => Some(format!("{name} <{email}>")),
        None => Some(email),
    }
}

fn format_addresses(address: Option<&Address<'_>>) -> Vec<String> {
    let Some(address) = address else {
        return Vec::new();
    };
    address.iter().filter_map(format_addr).collect()
}

/// Parses a raw RFC 5322 / MIME message.
///
/// HTML parts are sanitized with [`sanitize_html`] before being stored in
/// `body_html`. If the message has no usable `text/plain` part, `body_text` is
/// derived from the sanitized HTML so it remains searchable and showable.
pub fn parse_message(raw: &[u8]) -> Result<ParsedMessage, MimeError> {
    let parser = MessageParser::default();
    let message = parser.parse(raw).ok_or(MimeError::Unparseable)?;

    let from = message.from().and_then(|a| a.first());
    let from_addr = from
        .and_then(|a| a.address())
        .map(clean_header)
        .unwrap_or_default();
    let from_name = from
        .and_then(|a| a.name())
        .map(clean_header)
        .filter(|n| !n.is_empty());

    let subject = message.subject().map(clean_header).unwrap_or_default();
    let message_id = message
        .message_id()
        .map(clean_header)
        .filter(|id| !id.is_empty())
        .map(|id| {
            // mail-parser strips the angle brackets; keep the conventional
            // RFC 5322 form in storage and output.
            let inner = id.trim_matches(|c| c == '<' || c == '>');
            if inner.is_empty() {
                id
            } else {
                format!("<{inner}>")
            }
        });
    let to_addrs = format_addresses(message.to());
    let cc_addrs = format_addresses(message.cc());
    let date = message.date().map(|d| d.to_rfc3339()).unwrap_or_default();

    // Only treat an actual text/html MIME part as HTML. mail-parser synthesizes
    // an HTML view from text/plain parts, which we do not want to store.
    let body_html = message
        .html_part(0)
        .and_then(|part| match &part.body {
            PartType::Html(html) => Some(html.as_ref()),
            _ => None,
        })
        .map(sanitize_html)
        .filter(|html| !html.trim().is_empty());

    let mut body_text = message
        .body_text(0)
        .map(|text| text.into_owned())
        .unwrap_or_default();
    if body_text.trim().is_empty() {
        if let Some(html) = &body_html {
            body_text = html_to_text(html);
        }
    }

    let attachments = message
        .attachments()
        .map(|part| {
            let filename = part
                .attachment_name()
                .map(clean_header)
                .filter(|name| !name.is_empty())
                .unwrap_or_else(|| "attachment".to_string());
            let content_type = part
                .content_type()
                .map(|ct| match ct.subtype() {
                    Some(subtype) if !subtype.is_empty() => {
                        format!("{}/{}", ct.ctype(), subtype)
                    }
                    _ => ct.ctype().to_string(),
                })
                .unwrap_or_else(|| "application/octet-stream".to_string());
            let data = part.contents().to_vec();
            ParsedAttachment {
                filename,
                content_type: clean_header(&content_type),
                size: data.len(),
                data,
            }
        })
        .collect();

    Ok(ParsedMessage {
        message_id,
        subject,
        from_addr,
        from_name,
        to_addrs,
        cc_addrs,
        date,
        body_text,
        body_html,
        attachments,
    })
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// Self-contained fixture: multipart/mixed containing multipart/alternative
    /// (text/plain + HTML with hostile markup) and a small text attachment.
    pub const RAW_FIXTURE: &str = concat!(
        "From: Alice Example <alice@example.com>\r\n",
        "To: Bob Recipient <bob@example.com>, carol@example.com\r\n",
        "Cc: Dave <dave@example.com>\r\n",
        "Date: Tue, 15 Apr 2025 10:30:00 +0000\r\n",
        "Subject: Quarterly report\r\n",
        "Message-ID: <abc123@example.com>\r\n",
        "MIME-Version: 1.0\r\n",
        "Content-Type: multipart/mixed; boundary=\"outer-boundary\"\r\n",
        "\r\n",
        "--outer-boundary\r\n",
        "Content-Type: multipart/alternative; boundary=\"inner-boundary\"\r\n",
        "\r\n",
        "--inner-boundary\r\n",
        "Content-Type: text/plain; charset=\"utf-8\"\r\n",
        "Content-Transfer-Encoding: quoted-printable\r\n",
        "\r\n",
        "Hello Bob,=0D=0Athe quarterly report is attached.=0D=0A\r\n",
        "--inner-boundary\r\n",
        "Content-Type: text/html; charset=\"utf-8\"\r\n",
        "Content-Transfer-Encoding: quoted-printable\r\n",
        "\r\n",
        "<html><body><p>Hello <b>Bob</b>, the quarterly report is attached.</p>\r\n",
        "<script>alert('xss')</script>\r\n",
        "<img src=\"https://tracker.example/pixel.gif\" onerror=\"alert(1)\">\r\n",
        "<iframe src=\"https://evil.example\"></iframe>\r\n",
        "</body></html>\r\n",
        "--inner-boundary--\r\n",
        "--outer-boundary\r\n",
        "Content-Type: text/plain; name=\"report.txt\"\r\n",
        "Content-Disposition: attachment; filename=\"report.txt\"\r\n",
        "Content-Transfer-Encoding: base64\r\n",
        "\r\n",
        "SGVsbG8gYXR0YWNobWVudCEK\r\n",
        "--outer-boundary--\r\n",
    );

    #[test]
    fn parses_multipart_fixture_with_attachment() {
        let parsed = parse_message(RAW_FIXTURE.as_bytes()).unwrap();
        assert_eq!(parsed.subject, "Quarterly report");
        assert_eq!(parsed.from_addr, "alice@example.com");
        assert_eq!(parsed.from_name.as_deref(), Some("Alice Example"));
        assert_eq!(parsed.message_id.as_deref(), Some("<abc123@example.com>"));
        assert_eq!(
            parsed.to_addrs,
            vec![
                "Bob Recipient <bob@example.com>".to_string(),
                "carol@example.com".to_string()
            ]
        );
        assert_eq!(parsed.cc_addrs, vec!["Dave <dave@example.com>".to_string()]);
        assert_eq!(parsed.date, "2025-04-15T10:30:00Z");

        assert!(parsed.body_text.contains("Hello Bob,"));
        assert!(parsed
            .body_text
            .contains("the quarterly report is attached."));

        let html = parsed.body_html.as_deref().expect("html part expected");
        assert!(html.contains("Hello <b>Bob</b>"));
        let lower = html.to_lowercase();
        assert!(!lower.contains("<script"));
        assert!(!lower.contains("alert('xss')"));
        assert!(!lower.contains("<iframe"));
        assert!(!lower.contains("onerror"));
        assert!(!html.contains("evil.example"));

        assert_eq!(parsed.attachments.len(), 1);
        let attachment = &parsed.attachments[0];
        assert_eq!(attachment.filename, "report.txt");
        assert_eq!(attachment.content_type, "text/plain");
        assert_eq!(attachment.size, "Hello attachment!\n".len());
    }

    #[test]
    fn html_only_message_gets_text_fallback_without_scripts() {
        let raw = concat!(
            "From: sender@example.com\r\n",
            "To: receiver@example.com\r\n",
            "Subject: =?UTF-8?B?0J/RgNC40LLQtdGC?=\r\n",
            "Date: Wed, 16 Apr 2025 12:00:00 +0300\r\n",
            "Content-Type: text/html; charset=utf-8\r\n",
            "\r\n",
            "<p>First paragraph</p><p>Second &amp; <b>last</b></p>",
            "<script>steal()</script>"
        );
        let parsed = parse_message(raw.as_bytes()).unwrap();
        assert_eq!(parsed.subject, "Привет");
        assert_eq!(parsed.date, "2025-04-16T12:00:00+03:00");
        let text = &parsed.body_text;
        assert!(text.contains("First paragraph"));
        assert!(text.contains("Second & last"));
        assert!(!text.contains("steal()"));
        assert!(text.contains('\n'));
        assert!(parsed.attachments.is_empty());
        let html = parsed.body_html.unwrap();
        assert!(!html.to_lowercase().contains("<script"));
    }

    #[test]
    fn plain_only_message_has_no_html() {
        let raw = concat!(
            "From: a@example.com\r\n",
            "To: b@example.com\r\n",
            "Subject: Plain text\r\n",
            "Date: Thu, 17 Apr 2025 08:00:00 +0000\r\n",
            "Content-Type: text/plain; charset=utf-8\r\n",
            "\r\n",
            "Just text.\r\nSecond line.\r\n"
        );
        let parsed = parse_message(raw.as_bytes()).unwrap();
        assert_eq!(parsed.subject, "Plain text");
        assert!(parsed.body_text.contains("Just text."));
        assert!(parsed.body_html.is_none());
        assert!(parsed.attachments.is_empty());
    }
}

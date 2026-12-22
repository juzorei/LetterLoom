//! Outgoing mail: builds MIME messages with `lettre` and sends them over
//! SMTP with rustls (implicit TLS on port 465, STARTTLS on other TLS ports).

use std::time::Duration;

use anyhow::{bail, Context, Result};
use lettre::message::{header::ContentType, Attachment, Mailbox, MultiPart, SinglePart};
use lettre::transport::smtp::authentication::{Credentials, Mechanism, DEFAULT_MECHANISMS};
use lettre::transport::smtp::client::{Tls, TlsParameters};
use lettre::{Message, SmtpTransport, Transport};

use crate::config::{AccountConfig, Credential};

const SMTP_TIMEOUT: Duration = Duration::from_secs(30);

/// File attachment loaded for an outgoing message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutgoingAttachment {
    pub filename: String,
    pub content_type: String,
    pub data: Vec<u8>,
}

/// User-supplied fields for an outgoing message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SendRequest {
    pub to: Vec<String>,
    pub cc: Vec<String>,
    pub bcc: Vec<String>,
    pub reply_to: Option<String>,
    pub subject: String,
    pub body: String,
    /// Optional HTML alternative. The plain-text `body` is always sent too.
    pub html: Option<String>,
    pub attachments: Vec<OutgoingAttachment>,
}

/// A validated, fully built message ready to print (`--dry-run`) or send.
#[derive(Debug)]
pub struct PreparedMessage {
    message: Message,
    envelope_from: String,
    envelope_to: Vec<String>,
    preview: String,
}

impl PreparedMessage {
    /// Rendered preview shown by `send --dry-run`.
    pub fn preview(&self) -> &str {
        &self.preview
    }

    /// The built MIME message.
    pub fn message(&self) -> &Message {
        &self.message
    }

    /// Envelope sender (the account's email address).
    pub fn envelope_from(&self) -> &str {
        &self.envelope_from
    }

    /// Envelope recipients (bare addresses).
    pub fn envelope_to(&self) -> &[String] {
        &self.envelope_to
    }
}

/// How letter should secure the SMTP connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TlsMode {
    /// Implicit TLS from the first byte (SMTPS, typically port 465).
    Wrapper,
    /// Plain TCP upgraded with mandatory STARTTLS (typically port 587).
    Starttls,
    /// No TLS; only accepted for loopback relays.
    Plaintext,
}

/// Returns `true` for host names that resolve to the local machine.
pub fn is_loopback_host(host: &str) -> bool {
    let cleaned = host
        .trim()
        .trim_start_matches('[')
        .trim_end_matches(']')
        .trim_end_matches('.')
        .to_ascii_lowercase();
    cleaned == "localhost" || cleaned == "::1" || cleaned.starts_with("127.")
}

/// Chooses the SMTP security mode. Plaintext is refused for non-loopback hosts
/// so credentials and mail never travel unencrypted to a remote server.
pub fn tls_mode(account: &AccountConfig) -> Result<TlsMode> {
    if account.smtp_tls {
        Ok(if account.smtp_port == 465 {
            TlsMode::Wrapper
        } else {
            TlsMode::Starttls
        })
    } else if is_loopback_host(&account.smtp_host) {
        Ok(TlsMode::Plaintext)
    } else {
        bail!(
            "account '{}': smtp_tls = false is only allowed for loopback relays (localhost, 127.0.0.1, ::1); enable TLS for remote host '{}'",
            account.name,
            account.smtp_host
        )
    }
}

fn validate_subject(subject: &str) -> Result<()> {
    if subject.contains('\r') || subject.contains('\n') {
        bail!("subject must not contain CR or LF characters");
    }
    Ok(())
}

fn render_preview(account: &AccountConfig, req: &SendRequest) -> String {
    let mut out = String::new();
    out.push_str(&format!("From: {}\n", account.email));
    out.push_str(&format!("To: {}\n", req.to.join(", ")));
    if !req.cc.is_empty() {
        out.push_str(&format!("Cc: {}\n", req.cc.join(", ")));
    }
    if !req.bcc.is_empty() {
        out.push_str(&format!("Bcc: {}\n", req.bcc.join(", ")));
    }
    if let Some(reply_to) = &req.reply_to {
        out.push_str(&format!("Reply-To: {reply_to}\n"));
    }
    out.push_str(&format!("Subject: {}\n", req.subject));
    let has_attachments = !req.attachments.is_empty();
    if has_attachments {
        out.push_str(&format!(
            "Content-Type: multipart/mixed; body + {} attachment(s)\n",
            req.attachments.len()
        ));
    }
    if let Some(html) = &req.html {
        if has_attachments {
            out.push_str("Body: multipart/alternative; text/plain + text/html\n");
        } else {
            out.push_str("Content-Type: multipart/alternative; text/plain + text/html\n");
        }
        out.push_str("\n--- text/plain ---\n");
        out.push_str(&req.body);
        if !req.body.ends_with('\n') {
            out.push('\n');
        }
        out.push_str(&format!("--- text/html ({} bytes) ---\n", html.len()));
        out.push_str(html);
        if !html.ends_with('\n') {
            out.push('\n');
        }
    } else {
        if has_attachments {
            out.push_str("Body: text/plain; charset=utf-8\n\n");
        } else {
            out.push_str("Content-Type: text/plain; charset=utf-8\n\n");
        }
        out.push_str(&req.body);
        if !req.body.ends_with('\n') {
            out.push('\n');
        }
    }
    for (index, attachment) in req.attachments.iter().enumerate() {
        out.push_str(&format!(
            "--- attachment {}: {} ({}, {} bytes) ---\n",
            index + 1,
            attachment.filename,
            attachment.content_type,
            attachment.data.len()
        ));
    }
    out
}

fn parse_address(raw: &str, label: &str) -> Result<Mailbox> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        bail!("{label} address must not be empty");
    }
    trimmed
        .parse()
        .with_context(|| format!("invalid {label} address '{trimmed}'"))
}

/// Validates the request and builds the MIME message without touching the
/// network or reading any password.
pub fn prepare(account: &AccountConfig, req: &SendRequest) -> Result<PreparedMessage> {
    validate_subject(&req.subject)?;

    if req.to.is_empty() {
        bail!("at least one recipient is required (--to)");
    }

    let from_mailbox: Mailbox = account.email.trim().parse().with_context(|| {
        format!(
            "invalid sender email '{}' in account '{}'",
            account.email, account.name
        )
    })?;
    let envelope_from = from_mailbox.email.to_string();

    let mut to_mailboxes: Vec<Mailbox> = Vec::with_capacity(req.to.len());
    for raw in &req.to {
        to_mailboxes.push(parse_address(raw, "recipient")?);
    }
    let mut cc_mailboxes: Vec<Mailbox> = Vec::with_capacity(req.cc.len());
    for raw in &req.cc {
        cc_mailboxes.push(parse_address(raw, "cc recipient")?);
    }
    let mut bcc_mailboxes: Vec<Mailbox> = Vec::with_capacity(req.bcc.len());
    for raw in &req.bcc {
        bcc_mailboxes.push(parse_address(raw, "bcc recipient")?);
    }
    let reply_to_mailbox = match &req.reply_to {
        Some(raw) => Some(parse_address(raw, "reply-to")?),
        None => None,
    };

    let mut envelope_to: Vec<String> = Vec::new();
    for mailbox in to_mailboxes
        .iter()
        .chain(cc_mailboxes.iter())
        .chain(bcc_mailboxes.iter())
    {
        let address = mailbox.email.to_string();
        if !envelope_to.contains(&address) {
            envelope_to.push(address);
        }
    }

    let mut builder = Message::builder()
        .from(from_mailbox)
        .subject(req.subject.clone());
    for mailbox in to_mailboxes {
        builder = builder.to(mailbox);
    }
    for mailbox in cc_mailboxes {
        builder = builder.cc(mailbox);
    }
    for mailbox in bcc_mailboxes {
        builder = builder.bcc(mailbox);
    }
    if let Some(reply_to) = reply_to_mailbox {
        builder = builder.reply_to(reply_to);
    }

    let message = if req.attachments.is_empty() {
        match &req.html {
            Some(html) => builder
                .multipart(MultiPart::alternative_plain_html(
                    req.body.clone(),
                    html.clone(),
                ))
                .context("failed to build multipart/alternative message")?,
            None => builder
                .header(ContentType::TEXT_PLAIN)
                .body(req.body.clone())
                .context("failed to build text/plain message")?,
        }
    } else {
        let mut mixed = if let Some(html) = &req.html {
            MultiPart::mixed().multipart(MultiPart::alternative_plain_html(
                req.body.clone(),
                html.clone(),
            ))
        } else {
            MultiPart::mixed().singlepart(SinglePart::plain(req.body.clone()))
        };
        for attachment in &req.attachments {
            let content_type = ContentType::parse(&attachment.content_type)
                .unwrap_or_else(|_| ContentType::parse("application/octet-stream").unwrap());
            let part = Attachment::new(attachment.filename.clone())
                .body(attachment.data.clone(), content_type);
            mixed = mixed.singlepart(part);
        }
        builder
            .multipart(mixed)
            .context("failed to build multipart/mixed message")?
    };

    Ok(PreparedMessage {
        message,
        envelope_from,
        envelope_to,
        preview: render_preview(account, req),
    })
}

/// Chooses lettre credentials and authentication mechanisms for a resolved
/// credential.
///
/// Passwords use the default PLAIN/LOGIN mechanisms. Access tokens are passed
/// to the server through XOAUTH2 (`user=...\x01auth=Bearer ...\x01\x01`).
pub fn smtp_auth(username: &str, credential: &Credential) -> (Credentials, Vec<Mechanism>) {
    match credential {
        Credential::Password(password) => (
            Credentials::new(username.to_string(), password.clone()),
            DEFAULT_MECHANISMS.to_vec(),
        ),
        Credential::AccessToken(token) => (
            Credentials::new(username.to_string(), token.clone()),
            vec![Mechanism::Xoauth2],
        ),
    }
}

/// Sends a prepared message using the account's SMTP settings.
///
/// Certificate verification is always enabled (rustls + webpki roots).
/// Returns the SMTP server's response line on success.
pub fn send_prepared(
    account: &AccountConfig,
    credential: &Credential,
    prepared: &PreparedMessage,
) -> Result<String> {
    let mode = tls_mode(account)?;
    let mut builder =
        SmtpTransport::builder_dangerous(account.smtp_host.as_str()).port(account.smtp_port);

    if mode != TlsMode::Plaintext {
        let tls_parameters = TlsParameters::new(account.smtp_host.clone()).with_context(|| {
            format!(
                "invalid SMTP TLS domain '{}' for account '{}'",
                account.smtp_host, account.name
            )
        })?;
        builder = builder.tls(match mode {
            TlsMode::Wrapper => Tls::Wrapper(tls_parameters),
            TlsMode::Starttls => Tls::Required(tls_parameters),
            TlsMode::Plaintext => unreachable!("plaintext handled above"),
        });
    }

    let (credentials, mechanisms) = smtp_auth(&account.username, credential);
    let mailer = builder
        .credentials(credentials)
        .authentication(mechanisms)
        .timeout(Some(SMTP_TIMEOUT))
        .build();

    tracing::debug!(
        account = %account.name,
        host = %account.smtp_host,
        port = account.smtp_port,
        mode = ?mode,
        "sending message over SMTP"
    );

    let response = mailer.send(&prepared.message).with_context(|| {
        format!(
            "SMTP send failed for account '{}' via {}:{}",
            account.name, account.smtp_host, account.smtp_port
        )
    })?;

    Ok(format!(
        "{} {}",
        response.code(),
        response.message().collect::<Vec<_>>().join(" ")
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;

    fn account(host: &str, port: u16, tls: bool) -> AccountConfig {
        AccountConfig {
            name: "personal".to_string(),
            email: "me@example.com".to_string(),
            imap_host: "imap.example.com".to_string(),
            imap_port: 993,
            imap_tls: true,
            smtp_host: host.to_string(),
            smtp_port: port,
            smtp_tls: tls,
            username: "me@example.com".to_string(),
            password_env: "LETTERLOOM_SMTP_TEST_PASSWORD".to_string(),
            oauth2: None,
            folders: vec!["INBOX".to_string()],
        }
    }

    fn plain_request() -> SendRequest {
        SendRequest {
            to: vec![
                "Alice <alice@example.com>".to_string(),
                "bob@example.com".to_string(),
            ],
            cc: Vec::new(),
            bcc: Vec::new(),
            reply_to: None,
            subject: "Hello from LetterLoom".to_string(),
            body: "Test body\nsecond line".to_string(),
            html: None,
            attachments: Vec::new(),
        }
    }

    #[test]
    fn prepares_plain_text_message() {
        let acc = account("smtp.example.com", 465, true);
        let prepared = prepare(&acc, &plain_request()).unwrap();
        assert_eq!(prepared.envelope_from(), "me@example.com");
        assert_eq!(
            prepared.envelope_to(),
            &["alice@example.com", "bob@example.com"]
        );

        let preview = prepared.preview();
        assert!(preview.contains("From: me@example.com"));
        assert!(preview.contains("To: Alice <alice@example.com>, bob@example.com"));
        assert!(preview.contains("Subject: Hello from LetterLoom"));
        assert!(preview.contains("Content-Type: text/plain"));
        assert!(preview.contains("Test body\nsecond line"));

        let raw = String::from_utf8_lossy(&prepared.message().formatted()).to_string();
        assert!(raw.contains("Content-Type: text/plain"));
        assert!(raw.contains("To: Alice <alice@example.com>, bob@example.com"));
        assert!(raw.contains("Subject: Hello from LetterLoom"));
    }

    #[test]
    fn prepares_multipart_alternative_with_html() {
        let acc = account("smtp.example.com", 587, true);
        let mut req = plain_request();
        req.html = Some("<p>Test <b>HTML</b></p>".to_string());
        let prepared = prepare(&acc, &req).unwrap();
        let raw = String::from_utf8_lossy(&prepared.message().formatted()).to_string();
        assert!(raw.contains("multipart/alternative"));
        assert!(raw.contains("Content-Type: text/plain"));
        assert!(raw.contains("Content-Type: text/html"));
        assert!(raw.contains("Test body"));
        assert!(raw.contains("Test <b>HTML</b>"));
        assert!(prepared.preview().contains("--- text/html"));
        assert!(prepared.preview().contains("<p>Test <b>HTML</b></p>"));
    }

    #[test]
    fn rejects_invalid_inputs() {
        let acc = account("smtp.example.com", 465, true);

        let mut req = plain_request();
        req.to.clear();
        assert!(prepare(&acc, &req).is_err());

        let mut req = plain_request();
        req.to = vec!["not an address".to_string()];
        let err = prepare(&acc, &req).unwrap_err().to_string();
        assert!(err.contains("invalid recipient"));

        let mut req = plain_request();
        req.to = vec!["a@example.com\r\nBcc: evil@example.com".to_string()];
        assert!(prepare(&acc, &req).is_err());

        let mut req = plain_request();
        req.subject = "Hello\r\nBcc: evil@example.com".to_string();
        let err = prepare(&acc, &req).unwrap_err().to_string();
        assert!(err.contains("CR or LF"));

        let mut bad_account = acc.clone();
        bad_account.email = "not-an-email".to_string();
        let err = prepare(&bad_account, &plain_request())
            .unwrap_err()
            .to_string();
        assert!(err.contains("invalid sender email"));
    }

    #[test]
    fn selects_smtp_tls_mode_by_port_and_refuses_plaintext_remote() {
        assert_eq!(
            tls_mode(&account("smtp.example.com", 465, true)).unwrap(),
            TlsMode::Wrapper
        );
        assert_eq!(
            tls_mode(&account("smtp.example.com", 587, true)).unwrap(),
            TlsMode::Starttls
        );
        assert_eq!(
            tls_mode(&account("localhost", 1025, false)).unwrap(),
            TlsMode::Plaintext
        );
        assert_eq!(
            tls_mode(&account("127.0.0.1", 25, false)).unwrap(),
            TlsMode::Plaintext
        );
        assert_eq!(
            tls_mode(&account("[::1]", 25, false)).unwrap(),
            TlsMode::Plaintext
        );

        let err = tls_mode(&account("smtp.example.com", 25, false))
            .unwrap_err()
            .to_string();
        assert!(err.contains("loopback"));
        assert!(err.contains("smtp_tls = false"));
    }

    #[test]
    fn plaintext_remote_send_is_refused_before_connecting() {
        let acc = account("smtp.example.com", 2525, false);
        let prepared = prepare(&acc, &plain_request()).unwrap();
        let err = send_prepared(&acc, &Credential::Password("unused".to_string()), &prepared)
            .unwrap_err()
            .to_string();
        assert!(err.contains("loopback"));
    }

    #[test]
    fn loopback_detection() {
        assert!(is_loopback_host("localhost"));
        assert!(is_loopback_host("LOCALHOST."));
        assert!(is_loopback_host("127.0.0.1"));
        assert!(is_loopback_host("127.1.2.3"));
        assert!(is_loopback_host("::1"));
        assert!(is_loopback_host("[::1]"));
        assert!(!is_loopback_host("smtp.example.com"));
        assert!(!is_loopback_host("10.0.0.1"));
        assert!(!is_loopback_host("localhost.evil.example"));
    }

    #[test]
    fn selects_smtp_credentials_and_mechanisms() {
        let (credentials, mechanisms) = smtp_auth(
            "me@example.com",
            &Credential::Password("app-password".to_string()),
        );
        assert_eq!(mechanisms, vec![Mechanism::Plain, Mechanism::Login]);
        assert_eq!(
            Mechanism::Plain.response(&credentials, None).unwrap(),
            "\0me@example.com\0app-password"
        );

        let (credentials, mechanisms) = smtp_auth(
            "me@example.com",
            &Credential::AccessToken("access-token-123".to_string()),
        );
        assert_eq!(mechanisms, vec![Mechanism::Xoauth2]);
        assert_eq!(
            Mechanism::Xoauth2.response(&credentials, None).unwrap(),
            "user=me@example.com\x01auth=Bearer access-token-123\x01\x01"
        );
    }

    #[test]
    fn config_helper_type_is_usable() {
        // Ensures the test helper stays in sync with Config parsing.
        let cfg = Config::from_toml_str(
            r#"
[[accounts]]
name = "personal"
email = "me@example.com"
imap_host = "imap.example.com"
smtp_host = "smtp.example.com"
username = "me@example.com"
password_env = "X"
"#,
        )
        .unwrap();
        assert_eq!(cfg.accounts[0].smtp_port, 465);
    }

    #[test]
    fn prepares_cc_bcc_reply_to_and_attachments() {
        let acc = account("smtp.example.com", 465, true);
        let mut req = plain_request();
        req.cc = vec!["Carol <carol@example.com>".to_string()];
        req.bcc = vec!["dave@example.com".to_string()];
        req.reply_to = Some("support@example.com".to_string());
        req.attachments = vec![OutgoingAttachment {
            filename: "report.txt".to_string(),
            content_type: "text/plain".to_string(),
            data: b"attachment body".to_vec(),
        }];
        let prepared = prepare(&acc, &req).unwrap();
        assert_eq!(
            prepared.envelope_to(),
            &[
                "alice@example.com",
                "bob@example.com",
                "carol@example.com",
                "dave@example.com"
            ]
        );
        let raw = String::from_utf8_lossy(&prepared.message().formatted()).to_string();
        assert!(raw.contains("Cc: Carol <carol@example.com>"));
        assert!(raw.contains("Reply-To: support@example.com"));
        assert!(!raw.contains("Bcc: dave@example.com"));
        assert!(raw.contains("multipart/mixed"));
        assert!(raw.contains("report.txt"));
        assert!(raw.contains("attachment body"));
        let preview = prepared.preview();
        assert!(preview.contains("Cc: Carol <carol@example.com>"));
        assert!(preview.contains("Bcc: dave@example.com"));
        assert!(preview.contains("Reply-To: support@example.com"));
        assert!(preview.contains("attachment 1: report.txt (text/plain, 15 bytes)"));
    }

    #[test]
    fn multipart_attachments_with_html_body() {
        let acc = account("smtp.example.com", 587, true);
        let mut req = plain_request();
        req.html = Some("<p>HTML body</p>".to_string());
        req.attachments = vec![OutgoingAttachment {
            filename: "image.png".to_string(),
            content_type: "image/png".to_string(),
            data: vec![1, 2, 3, 4],
        }];
        let prepared = prepare(&acc, &req).unwrap();
        let raw = String::from_utf8_lossy(&prepared.message().formatted()).to_string();
        assert!(raw.contains("multipart/mixed"));
        assert!(raw.contains("multipart/alternative"));
        assert!(raw.contains("image/png"));
        assert!(raw.contains("HTML body"));
    }

    #[test]
    fn rejects_invalid_cc_bcc_and_reply_to() {
        let acc = account("smtp.example.com", 465, true);
        let mut req = plain_request();
        req.cc = vec!["bad cc".to_string()];
        assert!(prepare(&acc, &req).is_err());
        let mut req = plain_request();
        req.bcc = vec!["bad@".to_string()];
        assert!(prepare(&acc, &req).is_err());
        let mut req = plain_request();
        req.reply_to = Some(String::new());
        assert!(prepare(&acc, &req).is_err());
    }
}

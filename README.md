# LetterLoom

[![CI](https://github.com/juzorei/LetterLoom/actions/workflows/ci.yml/badge.svg?branch=main)](https://github.com/juzorei/LetterLoom/actions/workflows/ci.yml)
[![License: AGPL-3.0-only](https://img.shields.io/badge/license-AGPL--3.0--only-blue.svg)](LICENSE)
[![Rust](https://img.shields.io/badge/rust-stable-orange.svg)](https://www.rust-lang.org/)

Local-first email core and MCP server for AI agents in one Rust binary. It synchronizes mail over IMAP, stores it in SQLite with FTS5 search, sends mail over SMTP and exposes **read-only** tools through MCP stdio.

## Why LetterLoom

- Your mail archive stays local in one SQLite file.
- AI agents get read-only access through MCP, without sending mail.
- Full-text search across subject, from, to and body with FTS5.
- No desktop UI framework, cloud service or telemetry.

## Features

- IMAP over implicit TLS with `UIDVALIDITY`/`last_uid` tracking and resume after interruption.
- MIME parsing: headers, `text/plain`, HTML, attachments metadata and contents.
- HTML sanitization: scripts, frames, forms, event handlers and `javascript:` URLs removed.
- SQLite FTS5 search with snippets and Unicode support.
- SMTP with implicit TLS (465) or STARTTLS, `--html` multipart messages, `--dry-run`.
- MCP stdio server with `mail_accounts`, `mail_list`, `mail_search`, `mail_get`.

## Quick start

```bash
git clone https://github.com/juzorei/LetterLoom.git
cd LetterLoom
cargo build --release

cp letterloom.example.toml letterloom.toml
# edit letterloom.toml
export LETTERLOOM_PERSONAL_PASSWORD="app-password"

./target/release/letterloom --config letterloom.toml account list
./target/release/letterloom --config letterloom.toml sync
./target/release/letterloom --config letterloom.toml list --limit 20
./target/release/letterloom --config letterloom.toml search "invoice"
```

## Configuration

`letterloom.toml` defines one or more `[[accounts]]` entries:

```toml
database = "data/letterloom.db"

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
password_env = "LETTERLOOM_PERSONAL_PASSWORD"
folders = ["INBOX"]
```

Passwords are read from environment variables and never stored in the config file.

## CLI

| Command | Description |
| --- | --- |
| `account list` | List configured accounts without passwords |
| `sync [--account NAME] [--folder INBOX] [--limit N]` | Fetch new messages into SQLite |
| `list [--account NAME] [--folder FOLDER] [--limit 50]` | List recent messages |
| `search "query" [--limit 20]` | Full-text search |
| `show <id>` | Show headers, body and attachments metadata |
| `download <attachment-id> --output PATH` | Save an attachment to a file |
| `send --account NAME --to ... --subject ... --body ... [--html FILE] [--dry-run]` | Send via SMTP |
| `mcp` | Run the read-only MCP stdio server |

## MCP server

`letterloom --config letterloom.toml mcp` exposes read-only tools: `mail_accounts`, `mail_list`, `mail_search`, `mail_get`.

## Limitations

- No OAuth2/XOAUTH2, EWS/Graph, PGP/S-MIME or desktop UI.
- No Sent copy, flag/expunge synchronization or OAuth2.
- IMAP/SMTP require network access to real mail servers for end-to-end testing.

## Development

```bash
cargo fmt --all -- --check
cargo clippy --all-targets -- -D warnings
cargo test
```

## License

AGPL-3.0-only. See [`LICENSE`](LICENSE).

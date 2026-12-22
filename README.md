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
- Authentication with passwords or OAuth2: IMAP and SMTP `XOAUTH2` access tokens, including a refresh-token flow.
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

`letterloom.toml` defines one or more `[[accounts]]` entries. Each account authenticates either with a password or with OAuth2. Passwords, access tokens, refresh tokens and client secrets are always read from environment variables and never stored in the configuration file.

### Password authentication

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

Export `LETTERLOOM_PERSONAL_PASSWORD` before running `sync` or `send`:

```bash
export LETTERLOOM_PERSONAL_PASSWORD="app-password"
```

### OAuth2 / XOAUTH2

For OAuth2 accounts, omit `password_env` and add an `[accounts.oauth2]` block:

```toml
[[accounts]]
name = "gmail"
email = "me@gmail.com"
imap_host = "imap.gmail.com"
imap_port = 993
imap_tls = true
smtp_host = "smtp.gmail.com"
smtp_port = 465
smtp_tls = true
username = "me@gmail.com"
folders = ["INBOX"]

[accounts.oauth2]
access_token_env = "GMAIL_ACCESS_TOKEN"           # optional if the refresh flow is used
refresh_token_env = "GMAIL_REFRESH_TOKEN"         # optional
client_id_env = "GMAIL_CLIENT_ID"                 # required for refresh
client_secret_env = "GMAIL_CLIENT_SECRET"         # optional (public clients may omit)
token_url = "https://oauth2.googleapis.com/token" # required for refresh
```

The OAuth2 block accepts only the fields shown above. At least one of `password_env` or an `oauth2` block must be configured for every account.

Notes on OAuth2:

- If `access_token_env` names a set, non-empty environment variable, that access token is used directly for IMAP and SMTP. No network request is made.
- If the access token is unset or empty and `refresh_token_env`, `client_id_env` and `token_url` are configured, LetterLoom performs a refresh-token grant: it sends an HTTP `POST` to `token_url` with a form-encoded body containing `grant_type=refresh_token`, `refresh_token`, `client_id` and, when `client_secret_env` is set and non-empty, `client_secret`. The `access_token` field of the JSON response is used for the current run.
- Refreshed access tokens are kept in memory for the current process only; they are not written back to the environment, the config file or the SQLite database.
- `client_secret_env` may be omitted for public OAuth2 clients.
- IMAP uses SASL `XOAUTH2` (`user=<username>\x01auth=Bearer <token>\x01\x01`); SMTP uses `AUTH XOAUTH2`. Password accounts keep using IMAP `LOGIN` and SMTP `PLAIN`/`LOGIN`.
- Token values and client secrets are never printed, logged, stored or included in error messages; diagnostics mention only environment variable names.
- `send --dry-run` never reads passwords or tokens, so it works without any secret environment variables.

## CLI

| Command | Description |
| --- | --- |
| `account list` | List configured accounts without passwords or tokens |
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

- No interactive OAuth2 consent/browser flow: tokens must be supplied through environment variables or obtained with the refresh-token grant (which requires an existing refresh token). Refreshed access tokens are not cached across runs.
- No EWS/Graph, PGP/S-MIME or desktop UI.
- No Sent copy or flag/expunge synchronization.
- IMAP/SMTP require network access to real mail servers for end-to-end testing.

## Development

```bash
cargo fmt --all -- --check
cargo clippy --all-targets -- -D warnings
cargo test
```

## License

AGPL-3.0-only. See [`LICENSE`](LICENSE).

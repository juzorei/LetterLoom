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
- Flag refresh from the server on every sync, and optional local pruning of messages that no longer exist on the server (`sync --prune`).
- Archive export to mbox or JSON Lines (`export`) with account/folder filters.
- Mailbox statistics (`stats`) and local-only flag changes (`mark`) and local message deletion (`delete --yes`).
- Filtered message listing and search by account, folder, unread state, sender, subject and date range.
- Global `--json` output for scripts and automation (`account list`, `sync`, `list`, `search`, `show`, `stats`, `mark`, `delete`, `doctor`).
- Configuration and database diagnostics with `doctor` (secret values are never printed).
- Authentication with passwords or OAuth2: IMAP and SMTP `XOAUTH2` access tokens, including a refresh-token flow.
- MIME parsing: headers, `text/plain`, HTML, attachments metadata and contents.
- HTML sanitization: scripts, frames, forms, event handlers and `javascript:` URLs removed.
- SQLite FTS5 search with snippets and Unicode support.
- SMTP with implicit TLS (465) or STARTTLS, `--html` multipart messages, `--cc`/`--bcc`/`--reply-to`, repeatable `--attachment` (25 MiB per file) and `--dry-run`.
- MCP stdio server with `mail_accounts`, `mail_list`, `mail_search`, `mail_get`, `mail_folders` and `mail_stats`.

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
| `sync [--account NAME] [--folder INBOX] [--limit N] [--prune]` | Fetch new messages and refresh flags; `--prune` also removes local messages whose UID is missing on the server |
| `list [--account NAME] [--folder FOLDER] [--limit 50] [--unread] [--from TEXT] [--subject TEXT] [--since YYYY-MM-DD] [--before YYYY-MM-DD]` | List recent messages with optional filters |
| `search "query" [--limit 20] [--account NAME] [--folder FOLDER]` | Full-text search with optional account/folder filters |
| `show <id>` | Show headers, body and attachments metadata |
| `download <attachment-id> --output PATH` | Save an attachment to a file |
| `export [--format mbox\|jsonl] [--output PATH] [--account NAME] [--folder FOLDER]` | Export indexed messages (default `--format mbox`; stdout unless `--output` is given) |
| `stats [--account NAME] [--folder FOLDER]` | Show message, unread, attachment and byte totals plus per-folder rows |
| `mark <id> seen\|unseen\|flagged\|unflagged` | Set a local flag on one message (local SQLite only) |
| `delete <id> --yes` | Delete one message from the local SQLite database only (server is unchanged) |
| `doctor` | Check config, credential environment variables (set/unset only), database schema and SQLite integrity |
| `send --account NAME --to ... [--cc ...] [--bcc ...] [--reply-to ...] --subject ... --body ... [--html FILE] [--attachment FILE ...] [--dry-run]` | Send via SMTP, optionally with HTML and file attachments |
| `mcp` | Run the read-only MCP stdio server |

Global options:

- `--config PATH` selects the TOML configuration file (default `letterloom.toml`).
- `--json` can be placed before or after the subcommand and emits one JSON document on stdout for `account list`, `sync`, `list`, `search`, `show`, `stats`, `mark`, `delete` and `doctor`. Warnings and progress go to stderr. `doctor --json` exits non-zero only when it finds database/config problems; missing credential environment variables are reported as warnings.

`sync` opens folders read-only with `EXAMINE` and requests `BODY.PEEK[]` so that downloading mail does not mark it as read. It accepts only a complete `BODY[]` for the requested UID after the matching tagged `OK`. A missing or partial body (including `BODY[]<0>`) stops new downloads for that folder with a warning. A rejected message fetch, disconnect or timeout ends the session.

If a complete message fails MIME parsing, `sync` warns and continues with later UIDs. The `last_uid` cursor stays before the first unprocessed message. The next sync retries that message without downloading already stored messages again. `--limit N` counts newly stored messages per folder, not fetch attempts, so even `--limit 1` lets later mail through.

`sync --prune` checks a separate `UID SEARCH ALL`, not the flag refresh. It removes missing local UIDs only after receiving a nonempty search result and a matching tagged `OK`. Any search result containing UID `0` is invalid, even alongside valid UIDs. An invalid, empty, missing or incomplete result never triggers deletion. A change in `UIDVALIDITY` still resets the folder independently of pruning.

`export --output` and `download --output` write a temporary file in the destination directory and replace the destination only after a successful write and sync. They reject read-only files, symbolic links, the active SQLite database and its `-wal`, `-shm` and `-journal` files, including hard links to those SQLite files.

`mark` and `delete` never push changes to the mail server. `delete --yes` removes the local message, its FTS entry and its attachments without rewinding the sync cursor.

## MCP server

`letterloom --config letterloom.toml mcp` exposes read-only tools:

- `mail_accounts` — configured accounts, servers and indexed message counts.
- `mail_list` — recent messages with optional account, folder and limit filters.
- `mail_search` — FTS5 search with a highlighted snippet.
- `mail_get` — one message with sanitized HTML, plain text and attachment metadata.
- `mail_folders` — per-folder message, unread and attachment counts with stored byte totals.
- `mail_stats` — aggregate mailbox statistics with optional account/folder filters.

## Limitations

- No interactive OAuth2 consent/browser flow: tokens must be supplied through environment variables or obtained with the refresh-token grant (which requires an existing refresh token). Refreshed access tokens are not cached across runs.
- No EWS/Graph, PGP/S-MIME or desktop UI.
- No Sent copy and no server-side changes: flag updates are one-way (server to local). A later `sync` can restore server flags over local edits. `--prune` never empties a folder based on an empty search result.
- `send` attachments are read into memory and capped at 25 MiB per file; there is no streaming or resumable upload. Common MIME types are inferred from the file extension and unknown extensions fall back to `application/octet-stream`.
- `export` renders from the normalized SQLite rows, not from the original MIME source (raw MIME is not stored). Each message is rebuilt from `From`/`To`/`Cc`/`Subject`/`Date`/`Message-ID` headers plus the stored plain-text body; HTML-only mail is converted to text after sanitization. HTML parts, raw MIME structure, attachment contents, flags-as-mailbox-status and all other headers are not exported.
- mbox output is a basic, uncompressed mbox stream: each message starts with `From <sender> <asctime>` (UTC, derived from the stored date; unknown dates use the Unix epoch), body lines starting with `From ` are escaped as `>From `, and entries end with a blank line. The `Date` header converts stored RFC 3339 dates to RFC 2822 and preserves their UTC offset. There are no `Content-Length`, `Status`/`X-Status` or `X-Keywords` headers; mbox variants and streaming for very large archives are not implemented (the export is built in memory).
- JSON Lines output has one object per message with `id`, `account`, `folder`, `uid`, `message_id`, `subject`, `from_addr`, `from_name`, `to_addrs`, `cc_addrs`, `date`, `flags`, `body_text` and `attachments` metadata (`id`, `filename`, `content_type`, `size` only, never contents).
- Both export formats are ordered by message date and local id (oldest first), export all matching rows (no 1000-row `list` cap), match `--account` exactly and `--folder` case-insensitively, and write nothing to stdout except the export body (the summary is printed only when `--output` is used).
- IMAP/SMTP require network access to real mail servers for end-to-end testing.

## Development

```bash
cargo fmt --all -- --check
cargo clippy --all-targets -- -D warnings
cargo test
```

## License

AGPL-3.0-only. See [`LICENSE`](LICENSE).

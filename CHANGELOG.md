# Changelog

All notable changes to LetterLoom are documented in this file.
The format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/).

## [1.0.0] - 2026-12-23

### Added
- Global `--json` output for `account list`, `sync`, `list`, `search`, `show`, `stats`, `mark`, `delete` and `doctor`.
- `list` filters: `--unread`, `--from`, `--subject`, `--since` and `--before`.
- `search` filters: `--account` and `--folder`.
- `stats` command with message, unread, attachment and byte totals plus per-folder rows.
- `mark` command to set local `seen`, `unseen`, `flagged` or `unflagged` state.
- `delete <id> --yes` for local-only deletion of a message, its FTS row and stored attachment rows.
- `doctor` command checking configuration, credential environment variable presence (without printing secrets), database schema version and SQLite integrity.
- SMTP `--cc`, `--bcc`, `--reply-to` and repeatable `--attachment` (25 MiB per file, MIME type inferred from extension).
- MCP tools `mail_folders` and `mail_stats`.
- `export` command for mbox and JSON Lines archives with account/folder filters.
- IMAP flag refresh on sync and `sync --prune` for removing local messages whose UID disappeared from the server.
- OAuth2/XOAUTH2 authentication for IMAP and SMTP with a refresh-token flow.
- Attachment storage and `download` command; HTML sanitization; SQLite FTS5 search.

### Changed
- `send --dry-run` reports Cc, Bcc, Reply-To and attachment metadata without reading secrets.
- JSON mode emits a single JSON document on stdout and keeps warnings/progress on stderr.

## [0.1.0] - 2026-12-21

### Added
- Initial local-first email core: IMAP sync, SQLite storage, FTS5 search, SMTP sending and read-only MCP stdio server.

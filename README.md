# LetterLoom

Local-first email core and MCP server for AI agents in one Rust binary. It synchronizes mail over IMAP, stores it in SQLite with FTS5 search, sends mail over SMTP and exposes **read-only** tools through MCP stdio.

## Build

```bash
cargo build --release
cp letterloom.example.toml letterloom.toml
```

## Configuration

Edit `letterloom.toml`: account name, email, IMAP/SMTP hosts and ports, username, folder list and the name of the environment variable that holds the password:

```bash
export LETTERLOOM_PERSONAL_PASSWORD="app-password"
```

Passwords are never stored in the config file.

## CLI

```bash
letterloom --config letterloom.toml account list
letterloom --config letterloom.toml sync [--account NAME] [--folder INBOX] [--limit N]
letterloom --config letterloom.toml list [--account NAME] [--folder FOLDER] [--limit 50]
letterloom --config letterloom.toml search "query" [--limit 20]
letterloom --config letterloom.toml show <id>
letterloom --config letterloom.toml send --account NAME --to ADDR --subject TEXT --body TEXT [--html FILE] [--dry-run]
letterloom --config letterloom.toml mcp
```

## MCP server

`letterloom mcp` exposes read-only tools: `mail_accounts`, `mail_list`, `mail_search`, `mail_get`.

## Notes

- IMAP uses implicit TLS (port 993). SMTP uses implicit TLS on port 465 and STARTTLS on other TLS-enabled ports.
- HTML bodies are sanitized; attachments are stored as metadata only.
- MCP tools do not include sending mail.

## Limitations

- No OAuth2/XOAUTH2, EWS/Graph, PGP/S-MIME or desktop UI.
- No attachment content storage, Sent copy or flag/expunge synchronization.

## License

AGPL-3.0-only. See `LICENSE`.

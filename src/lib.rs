//! LetterLoom: local-first email core with an MCP server for AI agents.
//!
//! Copyright (C) 2026 LetterLoom contributors.
//! Licensed under the GNU Affero General Public License v3.0 or later.

pub mod cli;
pub mod config;
pub mod db;
pub mod imap_sync;
pub mod mcp;
pub mod mime;
pub mod sanitize;
pub mod smtp_send;

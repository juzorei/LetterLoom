//! Configuration loading for `letterloom.toml`.
//!
//! Secrets are never stored in the configuration file: each account references
//! an environment variable via `password_env`, and the value is read on demand.

use std::collections::HashSet;
use std::env;
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use serde::Deserialize;

/// Default path of the configuration file.
pub const DEFAULT_CONFIG_PATH: &str = "letterloom.toml";

/// Top-level configuration.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    /// Path to the SQLite database. Relative paths are resolved against the
    /// directory that contains the configuration file.
    #[serde(default = "default_database")]
    pub database: String,
    /// Configured mail accounts.
    #[serde(default)]
    pub accounts: Vec<AccountConfig>,
}

/// One mail account. Passwords are never part of this structure.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AccountConfig {
    pub name: String,
    pub email: String,
    pub imap_host: String,
    #[serde(default = "default_imap_port")]
    pub imap_port: u16,
    #[serde(default = "default_true")]
    pub imap_tls: bool,
    pub smtp_host: String,
    #[serde(default = "default_smtp_port")]
    pub smtp_port: u16,
    #[serde(default = "default_true")]
    pub smtp_tls: bool,
    pub username: String,
    pub password_env: String,
    #[serde(default = "default_folders")]
    pub folders: Vec<String>,
}

fn default_database() -> String {
    "data/letterloom.db".to_string()
}

fn default_imap_port() -> u16 {
    993
}

fn default_smtp_port() -> u16 {
    465
}

fn default_true() -> bool {
    true
}

fn default_folders() -> Vec<String> {
    vec!["INBOX".to_string()]
}

impl AccountConfig {
    /// Reads the account password from the environment variable named by
    /// `password_env`. The returned error never includes the secret value.
    pub fn password(&self) -> Result<String> {
        if self.password_env.trim().is_empty() {
            bail!(
                "account '{}' has an empty password_env; set it to the name of an environment variable",
                self.name
            );
        }
        let value = env::var(&self.password_env).map_err(|_| {
            anyhow::anyhow!(
                "environment variable '{}' for account '{}' is not set (or is not valid UTF-8)",
                self.password_env,
                self.name
            )
        })?;
        if value.is_empty() {
            bail!(
                "environment variable '{}' for account '{}' is empty",
                self.password_env,
                self.name
            );
        }
        Ok(value)
    }
}

impl Config {
    /// Loads and validates a configuration file.
    pub fn load(path: &Path) -> Result<Self> {
        let raw = fs::read_to_string(path)
            .with_context(|| format!("failed to read config file '{}'", path.display()))?;
        let config: Config = toml::from_str(&raw)
            .with_context(|| format!("failed to parse config file '{}'", path.display()))?;
        config.validate()?;
        Ok(config)
    }

    /// Parses configuration from a TOML string (used by tests and tooling).
    pub fn from_toml_str(raw: &str) -> Result<Self> {
        let config: Config = toml::from_str(raw).context("failed to parse config")?;
        config.validate()?;
        Ok(config)
    }

    /// Validates cross-field invariants.
    pub fn validate(&self) -> Result<()> {
        if self.database.trim().is_empty() {
            bail!("config: 'database' must not be empty");
        }
        let mut seen = HashSet::new();
        for account in &self.accounts {
            let name = account.name.trim();
            if name.is_empty() {
                bail!("config: account name must not be empty");
            }
            if name != account.name {
                bail!(
                    "config: account name '{}' has leading or trailing whitespace",
                    account.name
                );
            }
            if !seen.insert(account.name.as_str()) {
                bail!("config: duplicate account name '{}'", account.name);
            }
            if account.email.trim().is_empty() {
                bail!("config: account '{}' has an empty email", account.name);
            }
            if account.imap_host.trim().is_empty() {
                bail!("config: account '{}' has an empty imap_host", account.name);
            }
            if account.smtp_host.trim().is_empty() {
                bail!("config: account '{}' has an empty smtp_host", account.name);
            }
            if account.username.trim().is_empty() {
                bail!("config: account '{}' has an empty username", account.name);
            }
            if account.password_env.trim().is_empty() {
                bail!(
                    "config: account '{}' has an empty password_env",
                    account.name
                );
            }
            if account.imap_port == 0 {
                bail!("config: account '{}' has imap_port = 0", account.name);
            }
            if account.smtp_port == 0 {
                bail!("config: account '{}' has smtp_port = 0", account.name);
            }
            if account.folders.is_empty() {
                bail!(
                    "config: account '{}' must list at least one folder in 'folders'",
                    account.name
                );
            }
            if account.folders.iter().any(|f| f.trim().is_empty()) {
                bail!(
                    "config: account '{}' contains an empty folder name",
                    account.name
                );
            }
        }
        Ok(())
    }

    /// Finds an account by its exact name.
    pub fn account(&self, name: &str) -> Option<&AccountConfig> {
        self.accounts.iter().find(|a| a.name == name)
    }

    /// Resolves the database path. Relative paths are interpreted relative to
    /// the directory of `config_path`.
    pub fn database_path(&self, config_path: &Path) -> PathBuf {
        let db = Path::new(&self.database);
        if db.is_absolute() {
            db.to_path_buf()
        } else {
            let base = config_path.parent().unwrap_or_else(|| Path::new("."));
            base.join(db)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_toml() -> &'static str {
        r#"
database = "data/test.db"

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
password_env = "LETTERLOOM_TEST_PASSWORD"
folders = ["INBOX", "Archive"]
"#
    }

    #[test]
    fn parses_full_config() {
        let cfg = Config::from_toml_str(sample_toml()).unwrap();
        assert_eq!(cfg.database, "data/test.db");
        assert_eq!(cfg.accounts.len(), 1);
        let acc = &cfg.accounts[0];
        assert_eq!(acc.name, "personal");
        assert_eq!(acc.imap_port, 993);
        assert!(acc.imap_tls);
        assert_eq!(acc.smtp_port, 465);
        assert!(acc.smtp_tls);
        assert_eq!(acc.folders, vec!["INBOX", "Archive"]);
    }

    #[test]
    fn applies_defaults() {
        let cfg = Config::from_toml_str(
            r#"
[[accounts]]
name = "work"
email = "work@example.com"
imap_host = "imap.example.com"
smtp_host = "smtp.example.com"
username = "work@example.com"
password_env = "LETTERLOOM_WORK_PASSWORD"
"#,
        )
        .unwrap();
        assert_eq!(cfg.database, "data/letterloom.db");
        let acc = &cfg.accounts[0];
        assert_eq!(acc.imap_port, 993);
        assert!(acc.imap_tls);
        assert_eq!(acc.smtp_port, 465);
        assert!(acc.smtp_tls);
        assert_eq!(acc.folders, vec!["INBOX"]);
    }

    #[test]
    fn rejects_unknown_fields_and_duplicates() {
        let unknown = r#"
[[accounts]]
name = "a"
email = "a@example.com"
imap_host = "imap.example.com"
smtp_host = "smtp.example.com"
username = "a"
password_env = "X"
password = "must-not-be-in-config"
"#;
        assert!(Config::from_toml_str(unknown).is_err());

        let duplicate = r#"
[[accounts]]
name = "a"
email = "a@example.com"
imap_host = "imap.example.com"
smtp_host = "smtp.example.com"
username = "a"
password_env = "X"

[[accounts]]
name = "a"
email = "b@example.com"
imap_host = "imap.example.com"
smtp_host = "smtp.example.com"
username = "b"
password_env = "Y"
"#;
        assert!(Config::from_toml_str(duplicate).is_err());
    }

    #[test]
    fn password_is_loaded_from_environment() {
        let mut acc = Config::from_toml_str(sample_toml())
            .unwrap()
            .accounts
            .remove(0);
        acc.password_env = "LETTERLOOM_UNIT_TEST_PASSWORD_1".to_string();
        env::set_var(&acc.password_env, "s3cret");
        assert_eq!(acc.password().unwrap(), "s3cret");
        env::remove_var(&acc.password_env);
        let err = acc.password().unwrap_err().to_string();
        assert!(err.contains("LETTERLOOM_UNIT_TEST_PASSWORD_1"));
        assert!(!err.contains("s3cret"));
    }

    #[test]
    fn missing_password_env_is_reported_without_secret() {
        let acc = Config::from_toml_str(sample_toml())
            .unwrap()
            .accounts
            .remove(0);
        env::remove_var(&acc.password_env);
        let err = acc.password().unwrap_err().to_string();
        assert!(err.contains("LETTERLOOM_TEST_PASSWORD"));
    }

    #[test]
    fn resolves_database_relative_to_config() {
        let cfg = Config::from_toml_str(sample_toml()).unwrap();
        let resolved = cfg.database_path(Path::new("/etc/letterloom/letterloom.toml"));
        assert_eq!(resolved, PathBuf::from("/etc/letterloom/data/test.db"));
    }

    #[test]
    fn loads_from_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("letterloom.toml");
        fs::write(&path, sample_toml()).unwrap();
        let cfg = Config::load(&path).unwrap();
        assert_eq!(cfg.accounts[0].name, "personal");
    }
}

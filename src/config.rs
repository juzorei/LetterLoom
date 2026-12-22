//! Configuration loading for `letterloom.toml`.
//!
//! Secrets are never stored in the configuration file: each account references
//! environment variables via `password_env` or an `[accounts.oauth2]` block,
//! and the values are read on demand.

use std::collections::HashSet;
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{bail, Context, Result};
use serde::Deserialize;

/// Default path of the configuration file.
pub const DEFAULT_CONFIG_PATH: &str = "letterloom.toml";

const TOKEN_REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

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
    #[serde(default)]
    pub password_env: String,
    /// Optional OAuth2 settings (IMAP/SMTP XOAUTH2 and refresh token flow).
    #[serde(default)]
    pub oauth2: Option<OAuth2Config>,
    #[serde(default = "default_folders")]
    pub folders: Vec<String>,
}

/// OAuth2 settings for one account. All values are names of environment
/// variables (or the token endpoint URL); no secrets are stored in the config.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OAuth2Config {
    /// Environment variable holding an access token. Optional when the refresh
    /// token flow is configured.
    #[serde(default)]
    pub access_token_env: Option<String>,
    /// Environment variable holding a refresh token.
    #[serde(default)]
    pub refresh_token_env: Option<String>,
    /// Environment variable holding the OAuth2 client id (required for refresh).
    #[serde(default)]
    pub client_id_env: Option<String>,
    /// Environment variable holding the OAuth2 client secret (optional for
    /// public clients).
    #[serde(default)]
    pub client_secret_env: Option<String>,
    /// Token endpoint URL used for the refresh token grant.
    #[serde(default)]
    pub token_url: Option<String>,
}

/// Resolved authentication secret for an account.
///
/// The secret value is never included in `Debug` output.
#[derive(Clone, PartialEq, Eq)]
pub enum Credential {
    Password(String),
    AccessToken(String),
}

impl std::fmt::Debug for Credential {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Credential::Password(_) => f.write_str("Credential::Password(<redacted>)"),
            Credential::AccessToken(_) => f.write_str("Credential::AccessToken(<redacted>)"),
        }
    }
}

impl Credential {
    /// Short label describing the credential kind, never the secret itself.
    pub fn kind(&self) -> &'static str {
        match self {
            Credential::Password(_) => "password",
            Credential::AccessToken(_) => "oauth2",
        }
    }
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

    /// Resolves the authentication credential for this account.
    ///
    /// Without an `oauth2` block the password is read from `password_env`. With
    /// an `oauth2` block, a token from `access_token_env` is used when that
    /// environment variable is set and non-empty; otherwise the refresh token
    /// flow is attempted. Secrets are never included in error messages.
    pub fn credential(&self) -> Result<Credential> {
        let Some(oauth2) = &self.oauth2 else {
            return Ok(Credential::Password(self.password()?));
        };

        let access_token_env = non_empty_name(&oauth2.access_token_env);
        if let Some(var) = access_token_env {
            if let Some(token) = env_non_empty(var) {
                return Ok(Credential::AccessToken(token));
            }
        }

        let refresh_token_env = non_empty_name(&oauth2.refresh_token_env);
        let client_id_env = non_empty_name(&oauth2.client_id_env);
        let token_url = non_empty_name(&oauth2.token_url);

        let (Some(refresh_token_env), Some(client_id_env), Some(token_url)) =
            (refresh_token_env, client_id_env, token_url)
        else {
            let mut missing = Vec::new();
            if refresh_token_env.is_none() {
                missing.push("refresh_token_env");
            }
            if client_id_env.is_none() {
                missing.push("client_id_env");
            }
            if token_url.is_none() {
                missing.push("token_url");
            }
            let access_reason = match access_token_env {
                Some(var) => format!("environment variable '{var}' is not set or empty"),
                None => "no access_token_env is configured".to_string(),
            };
            bail!(
                "account '{}': OAuth2 access token is unavailable ({}) and the refresh flow is incomplete (missing {})",
                self.name,
                access_reason,
                missing.join(", ")
            );
        };

        let refresh_token = required_env(refresh_token_env, &self.name, "refresh token")?;
        let client_id = required_env(client_id_env, &self.name, "client_id")?;
        let client_secret = match non_empty_name(&oauth2.client_secret_env) {
            Some(var) => Some(required_env(var, &self.name, "client_secret")?),
            None => None,
        };

        let token = refresh_access_token(
            token_url,
            &refresh_token,
            &client_id,
            client_secret.as_deref(),
        )
        .with_context(|| format!("account '{}': OAuth2 token refresh failed", self.name))?;
        Ok(Credential::AccessToken(token))
    }
}

fn non_empty_name(value: &Option<String>) -> Option<&str> {
    value
        .as_deref()
        .map(str::trim)
        .filter(|name| !name.is_empty())
}

fn env_non_empty(name: &str) -> Option<String> {
    env::var(name).ok().filter(|value| !value.is_empty())
}

fn required_env(name: &str, account: &str, what: &str) -> Result<String> {
    match env::var(name) {
        Ok(value) if !value.is_empty() => Ok(value),
        Ok(_) => bail!(
            "environment variable '{}' for the OAuth2 {what} of account '{account}' is empty",
            name
        ),
        Err(_) => bail!(
            "environment variable '{}' for the OAuth2 {what} of account '{account}' is not set (or is not valid UTF-8)",
            name
        ),
    }
}

#[derive(serde::Serialize)]
struct TokenRefreshForm<'a> {
    grant_type: &'a str,
    refresh_token: &'a str,
    client_id: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    client_secret: Option<&'a str>,
}

#[derive(Deserialize)]
struct TokenResponse {
    access_token: Option<String>,
}

/// Exchanges an OAuth2 refresh token for an access token.
///
/// Sends a form-encoded POST body (`grant_type=refresh_token`, `refresh_token`,
/// `client_id` and, when supplied, `client_secret`) and expects a JSON response
/// containing `access_token`. Error messages never include the supplied secrets
/// or the raw response body.
pub fn refresh_access_token(
    token_url: &str,
    refresh_token: &str,
    client_id: &str,
    client_secret: Option<&str>,
) -> Result<String> {
    let token_url = token_url.trim();
    if token_url.is_empty() {
        bail!("OAuth2 token_url must not be empty");
    }

    let form = TokenRefreshForm {
        grant_type: "refresh_token",
        refresh_token,
        client_id,
        client_secret,
    };
    let client = reqwest::blocking::Client::builder()
        .timeout(TOKEN_REQUEST_TIMEOUT)
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .context("failed to build HTTP client for OAuth2 token refresh")?;

    let response = client
        .post(token_url)
        .form(&form)
        .send()
        .map_err(|err| {
            anyhow::anyhow!("OAuth2 token refresh request to '{token_url}' failed: {err}")
        })?;

    let status = response.status();
    let body = response
        .text()
        .context("failed to read OAuth2 token refresh response")?;

    if !status.is_success() {
        match token_error_code(&body) {
            Some(code) => bail!(
                "OAuth2 token refresh failed with HTTP {} ({code})",
                status.as_u16()
            ),
            None => bail!("OAuth2 token refresh failed with HTTP {}", status.as_u16()),
        }
    }

    let parsed: TokenResponse =
        serde_json::from_str(&body).context("OAuth2 token refresh response is not valid JSON")?;
    match parsed.access_token {
        Some(token) if !token.is_empty() => Ok(token),
        _ => bail!("OAuth2 token refresh response did not contain a non-empty access_token"),
    }
}

/// Extracts a short, safe `error` code from an OAuth2 error response. The raw
/// response body is never included in error messages.
fn token_error_code(body: &str) -> Option<String> {
    #[derive(Deserialize)]
    struct ErrorBody {
        error: Option<String>,
    }
    let parsed: ErrorBody = serde_json::from_str(body).ok()?;
    let error = parsed.error?;
    let sanitized: String = error
        .chars()
        .take(64)
        .take_while(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'))
        .collect();
    if sanitized.is_empty() {
        None
    } else {
        Some(sanitized)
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
            if account.password_env.trim().is_empty() && account.oauth2.is_none() {
                bail!(
                    "config: account '{}' must set password_env or provide an oauth2 block",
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

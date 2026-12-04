//! Bot configuration, read from a TOML file.

use std::{collections::BTreeMap, path::PathBuf};

use anyhow::{Context, Result};
use serde::Deserialize;

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub matrix: MatrixConfig,
    #[serde(default)]
    pub bot: BotConfig,
    /// Named HTTP services plugins can talk to, see [`ServiceConfig`].
    #[serde(default)]
    pub services: BTreeMap<String, ServiceConfig>,
    /// Per plugin tables, `[plugins.<name>]`. Each plugin reads its own.
    #[serde(default)]
    pub plugins: BTreeMap<String, toml::Table>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MatrixConfig {
    pub homeserver: String,
    /// Localpart or full mxid.
    pub user: String,
    /// An existing access token to use instead of a password, e.g. one made
    /// with continuwuity's `!admin users issue-token` on an OIDC-only server.
    /// Only read on first start; the session is saved afterwards.
    pub access_token: Option<String>,
    /// Read the access token from this file instead.
    pub access_token_file: Option<PathBuf>,
    /// Used only for the first login (and cross-signing bootstrap).
    pub password: Option<String>,
    /// Read the password from this file instead (e.g. a sops secret).
    pub password_file: Option<PathBuf>,
    #[serde(default = "default_device_name")]
    pub device_name: String,
    /// Where the session, the encrypted store and generated keys live.
    #[serde(default = "default_data_dir")]
    pub data_dir: PathBuf,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BotConfig {
    /// Text prefixes that start a command, tried in order.
    #[serde(default = "default_prefixes")]
    pub prefixes: Vec<String>,
    /// Users allowed to talk to the bot at all. Empty means everyone.
    /// Entries may be full mxids or `:server.name` to allow a whole server.
    #[serde(default)]
    pub allowed_users: Vec<String>,
    /// Users allowed to run admin only commands.
    #[serde(default)]
    pub admins: Vec<String>,
    /// Join rooms when invited by an allowed user.
    #[serde(default = "yes")]
    pub autojoin: bool,
    /// Publish MSC4391 command descriptions into joined rooms.
    #[serde(default = "yes")]
    pub advertise_commands: bool,
    /// Plugins to leave disabled even if configured.
    #[serde(default)]
    pub disabled_plugins: Vec<String>,
}

impl Default for BotConfig {
    fn default() -> Self {
        toml::from_str("").expect("defaults")
    }
}

/// A local service, e.g. `[services.metube]`.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ServiceConfig {
    pub url: String,
    /// Extra headers sent with each request (e.g. auth tokens).
    #[serde(default)]
    pub headers: BTreeMap<String, String>,
    /// Like `headers` but each value is read from a file.
    #[serde(default)]
    pub header_files: BTreeMap<String, PathBuf>,
    pub basic_auth_user: Option<String>,
    pub basic_auth_password_file: Option<PathBuf>,
    /// Accept self signed certificates.
    #[serde(default)]
    pub insecure: bool,
    #[serde(default = "default_timeout")]
    pub timeout_secs: u64,
}

fn default_device_name() -> String {
    "meowbot".into()
}
fn default_data_dir() -> PathBuf {
    std::env::var_os("STATE_DIRECTORY")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("data"))
}
fn default_prefixes() -> Vec<String> {
    vec!["!".into(), "/".into()]
}
fn default_timeout() -> u64 {
    30
}
fn yes() -> bool {
    true
}

impl Config {
    pub fn load(path: &std::path::Path) -> Result<Self> {
        let text = std::fs::read_to_string(path)
            .with_context(|| format!("reading config {}", path.display()))?;
        let config: Self =
            toml::from_str(&text).with_context(|| format!("parsing config {}", path.display()))?;
        Ok(config)
    }

    pub fn access_token(&self) -> Result<Option<String>> {
        if let Some(t) = &self.matrix.access_token {
            return Ok(Some(t.trim().to_owned()));
        }
        if let Some(f) = &self.matrix.access_token_file {
            let t = std::fs::read_to_string(f)
                .with_context(|| format!("reading access token file {}", f.display()))?;
            return Ok(Some(t.trim().to_owned()));
        }
        Ok(std::env::var("MEOWBOT_ACCESS_TOKEN")
            .ok()
            .map(|t| t.trim().to_owned()))
    }

    pub fn password(&self) -> Result<Option<String>> {
        if let Some(p) = &self.matrix.password {
            return Ok(Some(p.clone()));
        }
        if let Some(f) = &self.matrix.password_file {
            let p = std::fs::read_to_string(f)
                .with_context(|| format!("reading password file {}", f.display()))?;
            return Ok(Some(p.trim_end().to_owned()));
        }
        if let Ok(p) = std::env::var("MEOWBOT_PASSWORD") {
            return Ok(Some(p));
        }
        Ok(None)
    }
}

/// Whether `user` matches any entry of an allow list.
pub fn matches_list(list: &[String], user: &str) -> bool {
    list.iter().any(|entry| {
        if entry.starts_with(':') {
            user.ends_with(entry.as_str())
        } else {
            entry == user
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn minimal_config_parses() {
        let c: Config = toml::from_str(
            r#"
            [matrix]
            homeserver = "http://localhost:6167"
            user = "meowbot"
            [services.metube]
            url = "http://localhost:8081"
            [plugins.metube]
            audio_format = "opus"
            "#,
        )
        .unwrap();
        assert_eq!(c.bot.prefixes, vec!["!", "/"]);
        assert!(c.bot.autojoin);
        assert_eq!(c.plugins["metube"]["audio_format"].as_str(), Some("opus"));
    }

    #[test]
    fn allow_lists() {
        let l = vec!["@a:x".to_owned(), ":y.org".to_owned()];
        assert!(matches_list(&l, "@a:x"));
        assert!(matches_list(&l, "@b:y.org"));
        assert!(!matches_list(&l, "@b:x"));
    }
}

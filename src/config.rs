//! Bot configuration, read from a TOML file.

use std::{collections::BTreeMap, path::PathBuf};

use anyhow::{Context, Result};
pub use meowbot_matrix::config::MatrixConfig;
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

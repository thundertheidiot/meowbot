//! `[matrix]` in the bot's config.

use std::path::PathBuf;

use anyhow::{Context, Result};
use serde::Deserialize;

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

fn default_device_name() -> String {
    "meowbot".into()
}
fn default_data_dir() -> PathBuf {
    std::env::var_os("STATE_DIRECTORY")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("data"))
}

impl MatrixConfig {
    pub fn access_token(&self) -> Result<Option<String>> {
        if let Some(t) = &self.access_token {
            return Ok(Some(t.trim().to_owned()));
        }
        if let Some(f) = &self.access_token_file {
            let t = std::fs::read_to_string(f)
                .with_context(|| format!("reading access token file {}", f.display()))?;
            return Ok(Some(t.trim().to_owned()));
        }
        Ok(std::env::var("MEOWBOT_ACCESS_TOKEN")
            .ok()
            .map(|t| t.trim().to_owned()))
    }

    pub fn password(&self) -> Result<Option<String>> {
        if let Some(p) = &self.password {
            return Ok(Some(p.clone()));
        }
        if let Some(f) = &self.password_file {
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

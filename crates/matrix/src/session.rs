//! Login, session persistence and encryption keys.
//!
//! On first start the bot logs in with its password, or adopts a
//! pre-made access token (for servers that only allow OIDC logins), generates a random
//! passphrase for its encrypted SQLite store (which holds the Olm device keys),
//! bootstraps cross-signing and creates server side key backup + recovery,
//! writing the recovery key next to the store. Later starts restore the saved
//! session and reuse the same device and keys.
//!
//! Layout of `data_dir`:
//!   session.json       access token + device id
//!   store/             encrypted matrix-sdk state and crypto store
//!   store-passphrase   generated, protects store/
//!   recovery-key       generated, restores keys/backup if the store is lost;
//!                      that only helps if a copy of it lives outside data_dir,
//!                      so back it up after first start

use std::{
    fs,
    io::Write,
    os::unix::fs::{OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, bail};
use base64::Engine;
use futures_util::future::{BoxFuture, FutureExt};
use matrix_sdk::{
    Client, SessionMeta, SessionTokens,
    authentication::matrix::MatrixSession,
    encryption::{BackupDownloadStrategy, EncryptionSettings, recovery::RecoveryState},
    ruma::{OwnedDeviceId, OwnedUserId},
};
use rand::RngCore;
use serde::{Deserialize, Serialize};
use tracing::{info, warn};

use crate::config::MatrixConfig;

#[derive(Serialize, Deserialize)]
struct SavedSession {
    homeserver: String,
    session: MatrixSession,
}

pub struct Paths {
    pub data_dir: PathBuf,
}

impl Paths {
    fn session(&self) -> PathBuf {
        self.data_dir.join("session.json")
    }
    fn store(&self) -> PathBuf {
        self.data_dir.join("store")
    }
    fn passphrase(&self) -> PathBuf {
        self.data_dir.join("store-passphrase")
    }
    fn recovery_key(&self) -> PathBuf {
        self.data_dir.join("recovery-key")
    }
}

/// Write a file only the bot user can read.
pub fn write_secret(path: &Path, contents: &str) -> Result<()> {
    let tmp = path.with_extension("tmp");
    let mut f = fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .mode(0o600)
        .open(&tmp)
        .with_context(|| format!("writing {}", tmp.display()))?;
    f.write_all(contents.as_bytes())?;
    f.sync_all()?;
    fs::rename(&tmp, path)?;
    Ok(())
}

fn load_or_generate_passphrase(paths: &Paths) -> Result<String> {
    let path = paths.passphrase();
    if path.exists() {
        return Ok(fs::read_to_string(&path)?.trim().to_owned());
    }
    if paths.store().exists() {
        bail!(
            "{} exists but {} is missing; the store can't be opened. Delete the data dir to start over",
            paths.store().display(),
            path.display()
        );
    }
    let mut bytes = [0u8; 32];
    rand::rng().fill_bytes(&mut bytes);
    let passphrase = base64::engine::general_purpose::STANDARD_NO_PAD.encode(bytes);
    write_secret(&path, &passphrase)?;
    info!("generated a new store passphrase");
    Ok(passphrase)
}

/// Build a client and log in, restoring the previous session when possible.
pub fn connect(config: MatrixConfig) -> BoxFuture<'static, Result<(Client, Paths)>> {
    async move { log_in(&config).await }.boxed()
}

async fn log_in(config: &MatrixConfig) -> Result<(Client, Paths)> {
    let paths = Paths {
        data_dir: config.data_dir.clone(),
    };
    fs::create_dir_all(&paths.data_dir)
        .with_context(|| format!("creating {}", paths.data_dir.display()))?;
    fs::set_permissions(&paths.data_dir, fs::Permissions::from_mode(0o700))?;

    let passphrase = load_or_generate_passphrase(&paths)?;
    let saved: Option<SavedSession> = match fs::read_to_string(paths.session()) {
        Ok(text) => Some(serde_json::from_str(&text).context("parsing session.json")?),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(e.into()),
    };
    if saved.is_none() && paths.store().exists() {
        // a store without a session belongs to a device we can't log back into
        warn!("store exists without a session, starting with a fresh store");
        fs::remove_dir_all(paths.store())?;
    }

    let homeserver = saved
        .as_ref()
        .map(|s| s.homeserver.clone())
        .unwrap_or_else(|| config.homeserver.clone());
    let client = Client::builder()
        .homeserver_url(&homeserver)
        .sqlite_store(paths.store(), Some(&passphrase))
        .with_encryption_settings(EncryptionSettings {
            auto_enable_cross_signing: true,
            auto_enable_backups: true,
            backup_download_strategy: BackupDownloadStrategy::AfterDecryptionFailure,
        })
        .build()
        .await
        .context("building matrix client")?;

    match saved {
        Some(saved) => {
            info!(user = %saved.session.meta.user_id, device = %saved.session.meta.device_id, "restoring session");
            client.restore_session(saved.session).await?;
        }
        None if let Some(token) = config.access_token()? => {
            let session = session_from_token(&client, token).await?;
            info!(user = %session.meta.user_id, device = %session.meta.device_id, "using the configured access token");
            client.restore_session(session.clone()).await?;
            let saved = SavedSession {
                homeserver: client.homeserver().to_string(),
                session,
            };
            write_secret(&paths.session(), &serde_json::to_string_pretty(&saved)?)?;
        }
        None => {
            let password = config.password()?.context(
                "first start needs an access token (matrix.access_token, access_token_file, \
                 MEOWBOT_ACCESS_TOKEN) or a password (matrix.password, password_file, MEOWBOT_PASSWORD)",
            )?;
            let response = client
                .matrix_auth()
                .login_username(&config.user, &password)
                .initial_device_display_name(&config.device_name)
                .send()
                .await
                .context("logging in")?;
            info!(user = %response.user_id, device = %response.device_id, "logged in with a new device");
            let session = client
                .matrix_auth()
                .session()
                .context("no session after login")?;
            let saved = SavedSession {
                homeserver: client.homeserver().to_string(),
                session,
            };
            write_secret(&paths.session(), &serde_json::to_string_pretty(&saved)?)?;
        }
    }
    Ok((client, paths))
}

/// Ask the server who a token belongs to, so it can be restored as a session.
async fn session_from_token(client: &Client, token: String) -> Result<MatrixSession> {
    #[derive(Deserialize)]
    struct WhoAmI {
        user_id: OwnedUserId,
        device_id: Option<OwnedDeviceId>,
    }
    let url = client
        .homeserver()
        .join("_matrix/client/v3/account/whoami")?;
    let response = reqwest::Client::new()
        .get(url)
        .bearer_auth(&token)
        .send()
        .await
        .context("checking the access token")?;
    if !response.status().is_success() {
        bail!(
            "the homeserver rejected the access token ({}): {}",
            response.status(),
            response.text().await.unwrap_or_default()
        );
    }
    let who: WhoAmI = response.json().await.context("reading whoami")?;
    let device_id = who.device_id.context(
        "the access token has no device; encryption needs one (use a normal user token)",
    )?;
    Ok(MatrixSession {
        meta: SessionMeta {
            user_id: who.user_id,
            device_id,
        },
        tokens: SessionTokens {
            access_token: token,
            refresh_token: None,
        },
    })
}

/// Make sure cross-signing, key backup and recovery are set up. Run after the
/// first sync so the client knows the account's state.
pub fn ensure_keys<'a>(client: &'a Client, paths: &'a Paths) -> BoxFuture<'a, Result<()>> {
    set_up_keys(client, paths).boxed()
}

async fn set_up_keys(client: &Client, paths: &Paths) -> Result<()> {
    let encryption = client.encryption();
    encryption.wait_for_e2ee_initialization_tasks().await;

    // Password logins bootstrap this automatically. With a token there is no
    // password, but servers let a first upload through without one (MSC3967).
    if let Err(e) = encryption.bootstrap_cross_signing_if_needed(None).await {
        warn!("bootstrapping cross-signing failed: {e}");
    }

    let recovery = encryption.recovery();
    let key_path = paths.recovery_key();
    match recovery.state() {
        RecoveryState::Enabled => info!("recovery enabled, all secrets available locally"),
        // Not yet known: enabling now could replace the account's existing
        // secret storage, and with it the key to every older backup.
        RecoveryState::Unknown => {
            warn!("recovery state not known yet, leaving recovery alone until the next start");
        }
        RecoveryState::Disabled => {
            info!("enabling recovery and key backup");
            let key = recovery
                .enable()
                .wait_for_backups_to_upload()
                .await
                .context("enabling recovery")?;
            write_secret(&key_path, &key)?;
            warn!(
                path = %key_path.display(),
                "saved the generated recovery key; copy it somewhere outside the data dir, \
                 it is what restores the bot's keys if the data dir is lost"
            );
        }
        RecoveryState::Incomplete => match fs::read_to_string(&key_path) {
            Ok(key) => {
                recovery
                    .recover(key.trim())
                    .await
                    .context("recovering secrets with the saved recovery key")?;
                info!("recovered secrets from secret storage");
            }
            Err(_) => warn!(
                "secret storage is set up but secrets are missing and no recovery key is saved at {}",
                key_path.display()
            ),
        },
    }

    match encryption.cross_signing_status().await {
        Some(status) if status.is_complete() => info!("cross-signing ready"),
        other => warn!(?other, "cross-signing incomplete"),
    }
    Ok(())
}

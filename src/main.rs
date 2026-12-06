//! meowbot: a pluggable matrix bot.

use std::path::PathBuf;

use anyhow::Result;
use tokio::signal::unix::{SignalKind, signal};
use tracing_subscriber::EnvFilter;

#[tokio::main]
async fn main() -> Result<()> {
    // matrix-sdk uses rustls' aws-lc-rs backend and LiveKit's websocket
    // stack pulls in ring; with both compiled in rustls refuses to guess.
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| EnvFilter::new("info,matrix_sdk=warn,matrix_sdk_crypto=warn")),
        )
        .init();

    let path = std::env::args_os()
        .nth(1)
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("MEOWBOT_CONFIG").map(PathBuf::from))
        .unwrap_or_else(|| PathBuf::from("meowbot.toml"));
    let config = meowbot::config::Config::load(&path)?;

    let (bot, paths) = meowbot::bot::Bot::new(config).await?;
    let mut sigterm = signal(SignalKind::terminate())?;
    tokio::select! {
        r = bot.clone().run(paths) => r,
        _ = tokio::signal::ctrl_c() => {
            tracing::info!("shutting down");
            bot.shutdown().await;
            Ok(())
        }
        _ = sigterm.recv() => {
            tracing::info!("terminated, shutting down");
            bot.shutdown().await;
            Ok(())
        }
    }
}

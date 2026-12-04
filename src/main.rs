//! meowbot: a pluggable matrix bot.

use std::path::PathBuf;

use anyhow::Result;
use tracing_subscriber::EnvFilter;

#[tokio::main]
async fn main() -> Result<()> {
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
    tokio::select! {
        r = bot.run(paths) => r,
        _ = tokio::signal::ctrl_c() => {
            tracing::info!("shutting down");
            Ok(())
        }
    }
}

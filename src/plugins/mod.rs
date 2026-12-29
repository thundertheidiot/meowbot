//! Built in plugins.
//!
//! To add one: create `src/plugins/<name>.rs` with a `load` function
//! (see [`help`]) and add a line to [`PLUGINS`].

use crate::plugin::Loader;

pub mod arr;
pub mod help;
pub mod metube;
#[cfg(feature = "music")]
pub mod music;
pub mod notify;
pub mod prowlarr;
pub mod qbittorrent;
pub mod radarr;
pub mod sonarr;

/// Every plugin the bot knows about, in load order.
pub const PLUGINS: &[(&str, Loader)] = &[
    ("help", help::load),
    ("metube", metube::load),
    #[cfg(feature = "music")]
    ("music", music::load),
    ("notify", notify::load),
    ("prowlarr", prowlarr::load),
    ("qbittorrent", qbittorrent::load),
    ("radarr", radarr::load),
    ("sonarr", sonarr::load),
];

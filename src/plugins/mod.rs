//! Built in plugins.
//!
//! To add one: create `src/plugins/<name>.rs` with a `load` function
//! (see [`ping`]) and add a line to [`PLUGINS`].

use crate::plugin::Loader;

pub mod arr;
pub mod help;
pub mod metube;
pub mod ping;
pub mod poll;
pub mod prowlarr;
pub mod qbittorrent;
pub mod radarr;
pub mod sonarr;

/// Every plugin the bot knows about, in load order.
pub const PLUGINS: &[(&str, Loader)] = &[
    ("help", help::load),
    ("metube", metube::load),
    ("ping", ping::load),
    ("poll", poll::load),
    ("prowlarr", prowlarr::load),
    ("qbittorrent", qbittorrent::load),
    ("radarr", radarr::load),
    ("sonarr", sonarr::load),
];

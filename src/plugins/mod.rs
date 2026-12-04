//! Built in plugins.
//!
//! To add one: create `src/plugins/<name>.rs` with a `load` function
//! (see [`ping`]) and add a line to [`PLUGINS`].

use crate::plugin::Loader;

pub mod help;
pub mod metube;
pub mod ping;
pub mod poll;

/// Every plugin the bot knows about, in load order.
pub const PLUGINS: &[(&str, Loader)] = &[
    ("help", help::load),
    ("metube", metube::load),
    ("ping", ping::load),
    ("poll", poll::load),
];

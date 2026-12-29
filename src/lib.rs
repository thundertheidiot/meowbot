//! meowbot: a pluggable matrix bot framework.
//!
//! - [`command`]: declare commands once; they are parsed from text or MSC4391
//!   structured invocations and advertised to clients for autocompletion.
//! - [`plugin`]: the [`plugin::Plugin`] trait and the per message [`plugin::Ctx`].
//! - [`services`]: HTTP clients for local services from the config.
//! - [`plugins`]: the built in plugins and the registry new ones are added to.
//! - [`polls`]: polls as a selection interface for plugins.
//! - [`markdown`]: putting outside text into markdown replies safely.

pub mod bot;
pub mod command;
pub mod config;
pub mod markdown;
pub mod plugin;
pub mod plugins;
pub mod polls;
pub mod services;

pub use meowbot_matrix::{erased, mx, session};

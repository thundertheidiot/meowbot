//! The bot's side of matrix-sdk: login, sync, events and sending.
//!
//! This is a crate of its own for build times. Rust compiles a library's async
//! functions in whichever crate awaits them, so awaiting matrix-sdk from the
//! bot recompiled most of it on every change to a plugin. Everything here
//! returns boxed futures, which keeps that code in this crate; it only
//! rebuilds when this crate or the dependencies change. So don't await
//! matrix-sdk in the bot, add a function to [`mx`].

// matrix-sdk's sync future nests deeper than the default 128
#![recursion_limit = "256"]

pub mod config;
pub mod erased;
pub mod mx;
pub mod session;

//! The plugin interface.
//!
//! A plugin declares commands (which become MSC4391 descriptions and get
//! parsed for it) and reacts to them; it can also watch every message or run
//! background tasks. See `plugins/ping.rs` for the smallest example.

use std::sync::Arc;

use anyhow::{Context as _, Result};
use async_trait::async_trait;
use matrix_sdk::{
    Room,
    ruma::{
        OwnedEventId, OwnedUserId,
        events::{
            reaction::ReactionEventContent,
            relation::Annotation,
            room::message::{
                AddMentions, FileMessageEventContent, ForwardThread, ReplyMetadata,
                RoomMessageEventContent,
            },
        },
    },
};
use serde::de::DeserializeOwned;

use crate::{
    bot::Bot,
    command::{CommandSpec, Invocation},
    config::Config,
    services::Services,
};

#[async_trait]
pub trait Plugin: Send + Sync + 'static {
    /// Short unique name, also the key of its `[plugins.<name>]` table.
    fn name(&self) -> &'static str;

    /// Commands this plugin handles.
    fn commands(&self) -> Vec<CommandSpec> {
        Vec::new()
    }

    /// Called for each invocation of one of [`commands`](Self::commands).
    /// An `Err` is reported back to the sender.
    async fn on_command(&self, _ctx: &Ctx, _invocation: &Invocation) -> Result<()> {
        Ok(())
    }

    /// Called for every text message that is not a command.
    async fn on_message(&self, _ctx: &Ctx) -> Result<()> {
        Ok(())
    }

    /// Called once after the first sync; spawn background work here.
    async fn start(&self, _bot: &Bot) -> Result<()> {
        Ok(())
    }
}

/// Escape text so markdown shows it as is (torrent names love `_` and `*`).
pub fn escape_markdown(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        if matches!(
            c,
            '\\' | '`' | '*' | '_' | '[' | ']' | '<' | '>' | '#' | '|' | '~'
        ) {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

/// What a plugin's loader gets to build itself from.
pub struct Setup<'a> {
    pub name: &'a str,
    /// The `[plugins.<name>]` table, empty if absent.
    pub table: toml::Table,
    /// Whether a `[plugins.<name>]` table exists at all.
    pub configured: bool,
    pub services: &'a Services,
    pub config: &'a Config,
}

impl Setup<'_> {
    /// Deserialize the plugin's table into its own config type.
    pub fn parse<T: DeserializeOwned>(&self) -> Result<T> {
        toml::Value::Table(self.table.clone())
            .try_into()
            .with_context(|| format!("parsing [plugins.{}]", self.name))
    }
}

/// Builds a plugin, or returns `None` when it should stay off.
pub type Loader = fn(&Setup) -> Result<Option<Arc<dyn Plugin>>>;

/// Context of the message being handled.
#[derive(Clone)]
pub struct Ctx {
    pub bot: Bot,
    pub room: Room,
    pub sender: OwnedUserId,
    pub event_id: OwnedEventId,
    /// Plain text body of the message (the caption, for a file).
    pub body: String,
    /// The file, when the command came as the caption of an upload (MSC2530).
    pub file: Option<FileMessageEventContent>,
}

impl Ctx {
    pub fn services(&self) -> &Services {
        self.bot.services()
    }

    pub fn is_admin(&self) -> bool {
        self.bot.is_admin(&self.sender)
    }

    /// Send a markdown message as a reply to the triggering event.
    pub async fn reply(&self, markdown: impl AsRef<str>) -> Result<OwnedEventId> {
        let content = RoomMessageEventContent::text_markdown(markdown.as_ref()).make_reply_to(
            ReplyMetadata::new(&self.event_id, &self.sender, None),
            ForwardThread::Yes,
            AddMentions::No,
        );
        Ok(self.room.send(content).await?.response.event_id)
    }

    /// Send a markdown notice (not a reply).
    pub async fn notice(&self, markdown: impl AsRef<str>) -> Result<OwnedEventId> {
        let content = RoomMessageEventContent::notice_markdown(markdown.as_ref());
        Ok(self.room.send(content).await?.response.event_id)
    }

    /// React to the triggering event, returning the reaction's id.
    pub async fn react(&self, key: &str) -> Result<OwnedEventId> {
        let content =
            ReactionEventContent::new(Annotation::new(self.event_id.clone(), key.to_owned()));
        Ok(self.room.send(content).await?.response.event_id)
    }

    /// Remove an event the bot sent earlier (e.g. a progress reaction).
    pub async fn redact(&self, event_id: &OwnedEventId) -> Result<()> {
        self.room.redact(event_id, None, None).await?;
        Ok(())
    }
}

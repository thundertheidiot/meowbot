//! Demo of interactive polls: `!poll` posts a poll; the first answer closes
//! it and the bot announces the choice. See [`crate::polls`].

use std::sync::Arc;

use anyhow::Result;
use async_trait::async_trait;
use matrix_sdk::ruma::events::room::message::RoomMessageEventContent;
use tracing::warn;

use crate::{
    command::{CommandSpec, Invocation},
    plugin::{Ctx, Plugin, Setup},
    polls::Answer,
};

const QUESTION: &str = "What's your favourite animal?";
const ANSWERS: &[(&str, &str)] = &[
    ("cat", "🐱 Cat"),
    ("cat2", "🐱 Cat"),
    ("cat3", "🐱 Cat"),
    ("cat4", "🐱 Cat"),
    ("cat5", "🐱 Cat"),
    ("cat6", "🐱 Cat"),
    ("cat7", "🐱 Cat"),
    ("cat8", "🐱 Cat"),
    ("cat9", "🐱 Cat"),
    ("cat10", "🐱 Cat"),
    ("cat11", "🐱 Cat"),
    ("cat12", "🐱 Cat"),
    ("cat13", "🐱 Cat"),
    ("fox", "🦊 Fox"),
    ("axolotl", "🦎 Axolotl"),
    ("other", "🤷 Something else"),
];

pub struct PollDemo;

pub fn load(_setup: &Setup) -> Result<Option<Arc<dyn Plugin>>> {
    Ok(Some(Arc::new(PollDemo)))
}

#[async_trait]
impl Plugin for PollDemo {
    fn name(&self) -> &'static str {
        "poll"
    }

    fn commands(&self) -> Vec<CommandSpec> {
        vec![CommandSpec::new(
            "poll",
            "Post a demo poll; the first answer closes it",
        )]
    }

    async fn on_command(&self, ctx: &Ctx, _inv: &Invocation) -> Result<()> {
        let answers = ANSWERS
            .iter()
            .map(|(id, text)| Answer::new(*id, *text))
            .collect();
        let poll = ctx
            .bot
            .polls()
            .ask(&ctx.room, QUESTION, answers, None)
            .await?;
        let room = ctx.room.clone();
        tokio::spawn(async move {
            let Some(choice) = poll.choice(None).await else {
                return;
            };
            let text = format!("{} chose **{}**", choice.sender, choice.id);
            if let Err(e) = room
                .send(RoomMessageEventContent::notice_markdown(text))
                .await
            {
                warn!("poll: announcing failed: {e:#}");
            }
        });
        Ok(())
    }
}

//! Demo of interactive polls: `!poll` posts a poll; the first answer closes
//! it and the bot announces the choice.
//!
//! Uses the unstable MSC3381 event types (`org.matrix.msc3381.poll.*`), which
//! is what current clients send and render. Open polls are kept in memory
//! only, so a poll started before a restart is never closed by the bot.

use std::{
    collections::VecDeque,
    sync::{Arc, Mutex},
};

use anyhow::{Context as _, Result};
use async_trait::async_trait;
use matrix_sdk::{
    Room, RoomState,
    ruma::{
        OwnedEventId, OwnedRoomId,
        events::{
            poll::unstable_end::UnstablePollEndEventContent,
            poll::unstable_response::OriginalSyncUnstablePollResponseEvent,
            poll::unstable_start::{
                NewUnstablePollStartEventContent, UnstablePollAnswer, UnstablePollAnswers,
                UnstablePollStartContentBlock,
            },
            room::message::RoomMessageEventContent,
        },
    },
};
use tracing::warn;

use crate::{
    bot::Bot,
    command::CommandSpec,
    plugin::{Ctx, Plugin, Setup},
};

/// How many unanswered polls to remember; the oldest are forgotten first.
const MAX_OPEN: usize = 64;

const QUESTION: &str = "What's your favourite animal?";
const ANSWERS: &[(&str, &str)] = &[
    ("cat", "🐱 Cat"),
    ("fox", "🦊 Fox"),
    ("axolotl", "🦎 Axolotl"),
    ("other", "🤷 Something else"),
];

struct OpenPoll {
    room: OwnedRoomId,
    event: OwnedEventId,
}

#[derive(Default)]
pub struct PollDemo {
    open: Arc<Mutex<VecDeque<OpenPoll>>>,
}

pub fn load(_setup: &Setup) -> Result<Option<Arc<dyn Plugin>>> {
    Ok(Some(Arc::new(PollDemo::default())))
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

    async fn on_command(&self, ctx: &Ctx, _inv: &crate::command::Invocation) -> Result<()> {
        let answers: Vec<UnstablePollAnswer> = ANSWERS
            .iter()
            .map(|(id, text)| UnstablePollAnswer::new(*id, *text))
            .collect();
        let fallback = std::iter::once(QUESTION.to_owned())
            .chain(
                ANSWERS
                    .iter()
                    .enumerate()
                    .map(|(i, (_, text))| format!("{}. {text}", i + 1)),
            )
            .collect::<Vec<_>>()
            .join("\n");
        let block = UnstablePollStartContentBlock::new(
            QUESTION,
            UnstablePollAnswers::try_from(answers).context("building the poll")?,
        );
        let event = ctx
            .room
            .send(NewUnstablePollStartEventContent::plain_text(fallback, block))
            .await?
            .response
            .event_id;

        let mut open = self.open.lock().unwrap();
        if open.len() >= MAX_OPEN {
            open.pop_front();
        }
        open.push_back(OpenPoll {
            room: ctx.room.room_id().to_owned(),
            event,
        });
        Ok(())
    }

    async fn start(&self, bot: &Bot) -> Result<()> {
        let open = self.open.clone();
        let me = bot.user_id().to_owned();
        bot.client().add_event_handler(
            move |ev: OriginalSyncUnstablePollResponseEvent, room: Room| {
                let open = open.clone();
                let me = me.clone();
                async move {
                    if ev.sender == me || room.state() != RoomState::Joined {
                        return;
                    }
                    if let Err(e) = close_poll(&open, &ev, &room).await {
                        warn!("closing poll failed: {e:#}");
                    }
                }
            },
        );
        Ok(())
    }
}

async fn close_poll(
    open: &Mutex<VecDeque<OpenPoll>>,
    ev: &OriginalSyncUnstablePollResponseEvent,
    room: &Room,
) -> Result<()> {
    let poll_id = &ev.content.relates_to.event_id;
    // The first response wins: whoever removes the entry closes the poll.
    let claimed = {
        let mut open = open.lock().unwrap();
        let pos = open
            .iter()
            .position(|p| p.event == *poll_id && p.room == room.room_id());
        pos.and_then(|i| open.remove(i))
    };
    if claimed.is_none() {
        return Ok(());
    }

    // Only answers that exist count; an empty or bogus vote leaves the poll open.
    let choice = ev
        .content
        .poll_response
        .answers
        .iter()
        .find_map(|id| ANSWERS.iter().find(|(a, _)| a == id));
    let Some((_, text)) = choice else {
        if let Some(p) = claimed {
            open.lock().unwrap().push_back(p);
        }
        return Ok(());
    };

    room.send(UnstablePollEndEventContent::new(
        format!("Poll closed: {text}"),
        poll_id.clone(),
    ))
    .await?;
    room.send(RoomMessageEventContent::notice_markdown(format!(
        "{} chose **{text}**",
        ev.sender
    )))
    .await?;
    Ok(())
}

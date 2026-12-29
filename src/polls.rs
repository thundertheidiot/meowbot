//! Polls as a selection interface.
//!
//! A plugin posts a poll with [`Polls::ask`] and awaits [`Poll::choice`]:
//! the first valid answer from an allowed voter closes the poll and is
//! returned. The bot owns one [`Polls`] (see [`Bot::polls`](crate::bot::Bot::polls))
//! and feeds it every poll response.
//!
//! Uses the unstable MSC3381 event types (`org.matrix.msc3381.poll.*`), which
//! is what current clients send and render. Open polls are kept in memory
//! only, so a poll started before a restart never closes.

use std::{
    collections::VecDeque,
    sync::{Arc, Mutex},
    time::Duration,
};

use anyhow::{Context as _, Result, bail};
use matrix_sdk::{
    Room,
    ruma::{
        OwnedEventId, OwnedRoomId, OwnedUserId, RoomId, UserId,
        events::poll::{
            start::PollAnswers,
            unstable_end::UnstablePollEndEventContent,
            unstable_response::OriginalSyncUnstablePollResponseEvent,
            unstable_start::{
                NewUnstablePollStartEventContent, UnstablePollAnswer, UnstablePollAnswers,
                UnstablePollStartContentBlock, UnstablePollStartEventContent,
            },
        },
    },
};
use tokio::sync::oneshot;
use tracing::warn;

use crate::{erased::Erased, mx};

/// How many open polls to remember; the oldest are forgotten first.
const MAX_OPEN: usize = 64;

/// Most answers a poll can have (MSC3381).
pub const MAX_ANSWERS: usize = PollAnswers::MAX_LENGTH;

/// One answer of a poll: `id` comes back in the [`Choice`], `text` is shown.
#[derive(Debug, Clone, PartialEq)]
pub struct Answer {
    pub id: String,
    pub text: String,
}

impl Answer {
    pub fn new(id: impl Into<String>, text: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            text: text.into(),
        }
    }
}

/// The answer that closed a poll.
#[derive(Debug, Clone, PartialEq)]
pub struct Choice {
    pub id: String,
    pub text: String,
    pub sender: OwnedUserId,
}

struct Open {
    room: OwnedRoomId,
    event: OwnedEventId,
    answers: Vec<Answer>,
    /// Only this user's answer counts; anyone's when `None`.
    voter: Option<OwnedUserId>,
    tx: oneshot::Sender<Choice>,
}

/// The open polls of the bot.
#[derive(Clone, Default)]
pub struct Polls {
    open: Arc<Mutex<VecDeque<Open>>>,
}

/// Post an MSC3381 poll without installing an in-memory waiter. The notify
/// plugin tracks its polls alongside text replies across restarts.
pub(crate) async fn send_poll(
    room: &Erased<Room>,
    question: &str,
    answers: &[Answer],
) -> Result<OwnedEventId> {
    if answers.len() > MAX_ANSWERS {
        bail!("a poll can have at most {MAX_ANSWERS} answers");
    }
    let fallback = std::iter::once(question.to_owned())
        .chain(
            answers
                .iter()
                .enumerate()
                .map(|(i, a)| format!("{}. {}", i + 1, a.text)),
        )
        .collect::<Vec<_>>()
        .join("\n");
    let block = UnstablePollStartContentBlock::new(
        question,
        UnstablePollAnswers::try_from(
            answers
                .iter()
                .map(|a| UnstablePollAnswer::new(&a.id, &a.text))
                .collect::<Vec<_>>(),
        )
        .context("building the poll")?,
    );
    let event = mx::send(
        room,
        UnstablePollStartEventContent::from(NewUnstablePollStartEventContent::plain_text(
            fallback, block,
        )),
    )
    .await?;

    Ok(event)
}

impl Polls {
    /// Post a poll in `room`. With `voter`, only that user can close it.
    pub async fn ask(
        &self,
        room: &Erased<Room>,
        question: &str,
        answers: Vec<Answer>,
        voter: Option<OwnedUserId>,
    ) -> Result<Poll> {
        let event = send_poll(room, question, &answers).await?;
        let (tx, rx) = oneshot::channel();
        self.insert(Open {
            room: room.room_id().to_owned(),
            event: event.clone(),
            answers,
            voter,
            tx,
        });
        Ok(Poll {
            polls: self.clone(),
            room: room.clone(),
            event,
            rx,
        })
    }

    fn insert(&self, poll: Open) {
        let mut open = self.open.lock().unwrap();
        if open.len() >= MAX_OPEN {
            // dropping its sender makes the waiting `choice` return `None`
            open.pop_front();
        }
        open.push_back(poll);
    }

    /// Take the poll `event` out if `answers` (the ids a response selected)
    /// is a valid vote from `sender`, returning it with the chosen answer.
    fn claim(
        &self,
        room: &RoomId,
        event: &OwnedEventId,
        sender: &UserId,
        answers: &[String],
    ) -> Option<(Open, Answer)> {
        let mut open = self.open.lock().unwrap();
        let i = open
            .iter()
            .position(|p| p.event == *event && p.room == room)?;
        let poll = &open[i];
        if poll.voter.as_deref().is_some_and(|v| v != sender) {
            return None;
        }
        // an empty or unknown answer leaves the poll open
        let answer = answers
            .iter()
            .find_map(|id| poll.answers.iter().find(|a| a.id == *id))?
            .clone();
        Some((open.remove(i)?, answer))
    }

    /// Stop tracking a poll; `false` if it was already closed.
    fn forget(&self, room: &RoomId, event: &OwnedEventId) -> bool {
        let mut open = self.open.lock().unwrap();
        match open
            .iter()
            .position(|p| p.event == *event && p.room == room)
        {
            Some(i) => open.remove(i).is_some(),
            None => false,
        }
    }

    /// Handle a poll response; the bot calls this for every one it sees.
    pub(crate) async fn on_response(
        &self,
        ev: &OriginalSyncUnstablePollResponseEvent,
        room: &Room,
    ) {
        let event = &ev.content.relates_to.event_id;
        let Some((poll, answer)) = self.claim(
            room.room_id(),
            event,
            &ev.sender,
            &ev.content.poll_response.answers,
        ) else {
            return;
        };
        if let Err(e) = mx::send(
            room,
            UnstablePollEndEventContent::new(
                format!("Poll closed: {}", answer.text),
                event.clone(),
            ),
        )
        .await
        {
            warn!("ending poll failed: {e:#}");
        }
        let _ = poll.tx.send(Choice {
            id: answer.id,
            text: answer.text,
            sender: ev.sender.clone(),
        });
    }
}

/// A poll the bot posted, waiting for its answer.
pub struct Poll {
    polls: Polls,
    room: Erased<Room>,
    event: OwnedEventId,
    rx: oneshot::Receiver<Choice>,
}

impl Poll {
    pub fn event_id(&self) -> &OwnedEventId {
        &self.event
    }

    /// Wait for the answer. `None` when `timeout` passed first (the poll is
    /// then ended) or the poll was forgotten to make room for newer ones.
    pub async fn choice(mut self, timeout: Option<Duration>) -> Option<Choice> {
        let Some(timeout) = timeout else {
            return self.rx.await.ok();
        };
        if let Ok(got) = tokio::time::timeout(timeout, &mut self.rx).await {
            return got.ok();
        }
        if !self.polls.forget(self.room.room_id(), &self.event) {
            // answered just as the timeout hit
            return self.rx.try_recv().ok();
        }
        if let Err(e) = mx::send(
            &self.room,
            UnstablePollEndEventContent::new("Poll expired", self.event.clone()),
        )
        .await
        {
            warn!("ending expired poll failed: {e:#}");
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use matrix_sdk::ruma::{event_id, room_id, user_id};

    use super::*;

    fn open(
        polls: &Polls,
        event: &OwnedEventId,
        voter: Option<&UserId>,
    ) -> oneshot::Receiver<Choice> {
        let (tx, rx) = oneshot::channel();
        polls.insert(Open {
            room: room_id!("!r:x").to_owned(),
            event: event.clone(),
            answers: vec![Answer::new("a", "A"), Answer::new("b", "B")],
            voter: voter.map(ToOwned::to_owned),
            tx,
        });
        rx
    }

    #[test]
    fn claims_only_valid_votes() {
        let polls = Polls::default();
        let ev = event_id!("$p").to_owned();
        let _rx = open(&polls, &ev, Some(user_id!("@me:x")));
        let room = room_id!("!r:x");
        // someone else, an unknown answer, no answer, another room
        assert!(
            polls
                .claim(room, &ev, user_id!("@other:x"), &["a".into()])
                .is_none()
        );
        assert!(
            polls
                .claim(room, &ev, user_id!("@me:x"), &["zzz".into()])
                .is_none()
        );
        assert!(polls.claim(room, &ev, user_id!("@me:x"), &[]).is_none());
        assert!(
            polls
                .claim(room_id!("!o:x"), &ev, user_id!("@me:x"), &["a".into()])
                .is_none()
        );
        let (_, answer) = polls
            .claim(room, &ev, user_id!("@me:x"), &["b".into()])
            .unwrap();
        assert_eq!(answer, Answer::new("b", "B"));
        // the first answer wins
        assert!(
            polls
                .claim(room, &ev, user_id!("@me:x"), &["a".into()])
                .is_none()
        );
        assert!(!polls.forget(room, &ev));
    }

    #[test]
    fn anyone_can_answer_open_polls() {
        let polls = Polls::default();
        let ev = event_id!("$p").to_owned();
        let _rx = open(&polls, &ev, None);
        assert!(
            polls
                .claim(room_id!("!r:x"), &ev, user_id!("@any:y"), &["a".into()])
                .is_some()
        );
    }

    #[test]
    fn oldest_polls_are_forgotten() {
        let polls = Polls::default();
        let first = event_id!("$first").to_owned();
        let mut rx = open(&polls, &first, None);
        for i in 0..MAX_OPEN {
            let ev = OwnedEventId::try_from(format!("$e{i}")).unwrap();
            drop(open(&polls, &ev, None));
        }
        assert!(matches!(
            rx.try_recv(),
            Err(oneshot::error::TryRecvError::Closed)
        ));
        assert!(!polls.forget(room_id!("!r:x"), &first));
    }
}

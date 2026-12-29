//! Durable routing for a single Matrix room and user. A question has two
//! Matrix event IDs, but only one answer can consume its route. Ordinary
//! notifications keep accepting replies. Subscriptions read, never dequeue.

use std::{collections::VecDeque, path::PathBuf, sync::Arc};

use anyhow::{Context, Result};
use matrix_sdk::{
    Client, Room, RoomState,
    ruma::{
        OwnedEventId, OwnedRoomId, OwnedUserId, RoomId, UserId,
        events::{
            poll::{
                unstable_end::UnstablePollEndEventContent,
                unstable_response::OriginalSyncUnstablePollResponseEvent,
            },
            room::message::{
                MessageType, OriginalSyncRoomMessageEvent, Relation,
                sanitize::remove_plain_reply_fallback,
            },
        },
    },
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::Mutex;

use super::{MAX_MESSAGE, Target};
use crate::session::write_secret;
use tracing::{error, warn};

const HISTORY: usize = 256;

#[derive(Clone, Serialize, Deserialize)]
pub(super) struct Route {
    pub target: Target,
    pub message: OwnedEventId,
    pub poll: Option<OwnedEventId>,
    pub options: Vec<String>,
    pub allow_text: bool,
}

#[derive(Clone, Serialize, Deserialize)]
pub(super) struct Delivery {
    pub id: String,
    pub at: u64,
    pub data: Value,
}

pub(super) struct Page {
    pub cursor: String,
    pub truncated: bool,
    pub more: bool,
    pub items: Vec<Delivery>,
}

#[derive(Clone, Serialize, Deserialize)]
struct Journal {
    room: OwnedRoomId,
    user: OwnedUserId,
    generation: String,
    tip: u64,
    routes: VecDeque<Route>,
    events: VecDeque<(Target, Delivery)>,
}

impl Journal {
    fn page(&self, target: &Target, cursor: Option<&str>, limit: usize) -> Page {
        // A null cursor starts at the current tip. An expired or foreign
        // generation must report the gap instead of silently replaying history.
        let base = self.tip - self.events.len() as u64;
        let position = cursor
            .and_then(|s| s.split_once(':'))
            .filter(|(generation, _)| *generation == self.generation)
            .and_then(|(_, n)| n.parse().ok())
            .filter(|n| (base..=self.tip).contains(n));
        let mut page = Page {
            cursor: format!("{}:{}", self.generation, self.tip),
            truncated: cursor.is_some() && position.is_none(),
            more: false,
            items: Vec::new(),
        };
        let Some(position) = position else {
            return page;
        };
        for (i, (to, event)) in self
            .events
            .iter()
            .enumerate()
            .skip((position - base) as usize)
        {
            if to != target {
                continue;
            }
            if page.items.len() == limit {
                page.more = true;
                page.cursor = format!("{}:{}", self.generation, base + i as u64);
                break;
            }
            page.items.push(event.clone());
        }
        page
    }
}

pub(super) struct Replies {
    user: OwnedUserId,
    // Avoid missing a fast answer while Matrix has published the message
    // but not yet returned its event ID to the sender.
    pub publishing: Mutex<()>,
    path: PathBuf,
    state: Arc<Mutex<Journal>>,
}

enum Answer<'a> {
    Text(&'a str),
    Vote(&'a [String]),
}

pub(super) async fn end_poll(room: &Room, event: OwnedEventId, text: &str) {
    if let Err(e) = room
        .send(UnstablePollEndEventContent::new(text, event))
        .await
    {
        warn!("notify: ending poll failed: {e}");
    }
}

impl Replies {
    pub fn listen(self: &Arc<Self>, client: &Client, room: &RoomId) {
        let replies = self.clone();
        client.add_room_event_handler(room, move |ev: OriginalSyncRoomMessageEvent, room: Room| {
            let replies = replies.clone();
            async move {
                let MessageType::Text(text) = &ev.content.msgtype else {
                    return;
                };
                let parent = match ev.content.relates_to {
                    Some(Relation::Reply(reply)) => reply.in_reply_to.event_id,
                    Some(Relation::Thread(t)) if !t.is_falling_back => match t.in_reply_to {
                        Some(reply) => reply.event_id,
                        None => return,
                    },
                    _ => return,
                };
                let body = remove_plain_reply_fallback(&text.body).trim();
                replies
                    .receive(&room, &ev.sender, parent, ev.event_id, Answer::Text(body))
                    .await;
            }
        });
        let replies = self.clone();
        client.add_room_event_handler(
            room,
            move |ev: OriginalSyncUnstablePollResponseEvent, room: Room| {
                let replies = replies.clone();
                async move {
                    replies
                        .receive(
                            &room,
                            &ev.sender,
                            ev.content.relates_to.event_id,
                            ev.event_id,
                            Answer::Vote(&ev.content.poll_response.answers),
                        )
                        .await;
                }
            },
        );
    }

    async fn receive(
        &self,
        room: &Room,
        sender: &UserId,
        parent: OwnedEventId,
        id: OwnedEventId,
        answer: Answer<'_>,
    ) {
        if room.state() != RoomState::Joined {
            return;
        }
        match self.record(sender, parent, id, answer).await {
            Ok(Some(poll)) => end_poll(room, poll, "Question answered").await,
            Ok(None) => (),
            Err(e) => error!("notify: recording answer failed: {e:#}"),
        }
    }

    async fn record(
        &self,
        sender: &UserId,
        parent: OwnedEventId,
        id: OwnedEventId,
        answer: Answer<'_>,
    ) -> Result<Option<OwnedEventId>> {
        if sender != self.user {
            return Ok(None);
        }
        // Wait for in-flight sends to register their event IDs, but never
        // hold the publication barrier during a disk write or a poll end.
        drop(self.publishing.lock().await);
        let state = self.state.clone().lock_owned().await;
        let Some((i, route)) = state
            .routes
            .iter()
            .enumerate()
            .find(|(_, r)| r.message == parent || r.poll.as_ref() == Some(&parent))
        else {
            return Ok(None);
        };
        if state.events.iter().any(|(_, e)| e.id == id.as_str()) {
            return Ok(None);
        }
        let (text, choice) = match answer {
            Answer::Text(text)
                if route.allow_text && !text.is_empty() && text.len() <= MAX_MESSAGE =>
            {
                (text, None)
            }
            Answer::Vote([option]) if route.poll.as_ref() == Some(&parent) => {
                let Some(index) = (0..route.options.len()).find(|i| (i + 1).to_string() == *option)
                else {
                    return Ok(None);
                };
                (route.options[index].as_str(), Some(index + 1))
            }
            _ => return Ok(None),
        };
        let delivery = Delivery {
            id: id.to_string(),
            at: matrix_sdk::ruma::MilliSecondsSinceUnixEpoch::now()
                .get()
                .into(),
            data: json!({"message_id": route.message, "poll_id": route.poll, "sender": sender, "text": text, "choice": choice}),
        };
        let mut next = state.clone();
        let poll = route.poll.clone();
        if poll.is_some() {
            next.routes.remove(i);
        }
        next.tip += 1;
        next.events.push_back((route.target.clone(), delivery));
        if next.events.len() > HISTORY {
            next.events.pop_front();
        }
        self.save(state, next).await?;
        Ok(poll)
    }

    pub fn open(path: PathBuf, room: OwnedRoomId, user: OwnedUserId) -> Result<Self> {
        let saved: Option<Journal> = match std::fs::read(&path) {
            Ok(bytes) => Some(serde_json::from_slice(&bytes).context("reading notify replies")?),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => return Err(e.into()),
        };
        let state = match saved {
            Some(j) if j.user == user && j.room == room => j,
            _ => {
                let j = Journal {
                    room,
                    user: user.clone(),
                    generation: format!("{:032x}", rand::random::<u128>()),
                    tip: 0,
                    routes: VecDeque::new(),
                    events: VecDeque::new(),
                };
                write_secret(&path, &serde_json::to_string(&j)?)?;
                j
            }
        };
        Ok(Self {
            user,
            path,
            state: Arc::new(Mutex::new(state)),
            publishing: Mutex::new(()),
        })
    }

    pub async fn poll(
        &self,
        target: &Target,
        cursor: Option<&str>,
        limit: usize,
    ) -> Result<Page, String> {
        Ok(self.state.lock().await.page(target, cursor, limit))
    }

    // Keep sync disk IO off the runtime. Publish the new state only after
    // atomic replacement, even if the calling HTTP request gets cancelled.
    async fn save(
        &self,
        mut guard: tokio::sync::OwnedMutexGuard<Journal>,
        next: Journal,
    ) -> Result<()> {
        let path = self.path.clone();
        tokio::task::spawn_blocking(move || {
            write_secret(&path, &serde_json::to_string(&next)?)?;
            *guard = next;
            Ok(())
        })
        .await?
    }

    pub async fn track(&self, route: Route) -> Result<Option<OwnedEventId>> {
        let state = self.state.clone().lock_owned().await;
        let mut next = state.clone();
        next.routes.push_back(route);
        let expired = if next.routes.len() > HISTORY {
            next.routes.pop_front().and_then(|route| route.poll)
        } else {
            None
        };
        self.save(state, next).await?;
        Ok(expired)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use matrix_sdk::ruma::{event_id, room_id, user_id};

    fn open(path: &std::path::Path) -> Replies {
        Replies::open(
            path.to_owned(),
            room_id!("!r:x").to_owned(),
            user_id!("@me:x").to_owned(),
        )
        .unwrap()
    }

    fn path() -> PathBuf {
        std::env::temp_dir().join(format!("notify-{}.json", rand::random::<u128>()))
    }

    fn route() -> Route {
        Route {
            target: Target {
                source: "desktop".into(),
                session: "a".into(),
            },
            message: event_id!("$message").to_owned(),
            poll: None,
            allow_text: true,
            options: vec![],
        }
    }

    #[tokio::test]
    async fn replies_survive_restarts_and_are_scoped_and_replayable() {
        let path = path();
        let r = open(&path);
        let target = route().target;
        let start = r.poll(&target, None, 50).await.unwrap().cursor;
        r.track(route()).await.unwrap();
        drop(r);
        let r = open(&path);
        for (id, body) in [("$a", "hello"), ("$a", "duplicate"), ("$b", "world")] {
            r.record(
                &r.user,
                route().message,
                id.try_into().unwrap(),
                Answer::Text(body),
            )
            .await
            .unwrap();
        }
        drop(r);
        let r = open(&path);
        for other in [
            Target {
                source: "laptop".into(),
                ..target.clone()
            },
            Target {
                session: "b".into(),
                ..target.clone()
            },
        ] {
            assert!(
                r.poll(&other, Some(&start), 50)
                    .await
                    .unwrap()
                    .items
                    .is_empty()
            );
        }
        let first = r.poll(&target, Some(&start), 1).await.unwrap();
        assert!(first.more && !first.truncated);
        assert_eq!(first.items[0].data["text"], "hello");
        let second = r.poll(&target, Some(&first.cursor), 1).await.unwrap();
        assert!(!second.more && !second.truncated);
        assert_eq!(second.items[0].data["text"], "world");
        assert_eq!(
            r.poll(&target, Some(&start), 50).await.unwrap().items.len(),
            2
        );
        assert!(
            r.poll(&target, Some("invalid"), 50)
                .await
                .unwrap()
                .truncated
        );
        std::fs::remove_file(path).unwrap();
    }

    #[tokio::test]
    async fn only_first_authorized_valid_answer_closes_a_question() {
        let path = path();
        let r = open(&path);
        let target = route().target;
        let start = r.poll(&target, None, 50).await.unwrap().cursor;
        let poll = event_id!("$poll").to_owned();
        r.track(Route {
            poll: Some(poll.clone()),
            options: vec!["yes".into(), "no".into()],
            allow_text: false,
            ..route()
        })
        .await
        .unwrap();
        let selected = ["2".into()];
        for (who, parent, answer) in [
            (user_id!("@other:x"), &poll, Answer::Vote(&selected)),
            (&*r.user, &poll, Answer::Vote(&[])),
            (&*r.user, &poll, Answer::Vote(&["3".into()])),
            (&*r.user, &route().message, Answer::Vote(&selected)),
            (&*r.user, &route().message, Answer::Text("not allowed")),
        ] {
            assert!(
                r.record(who, parent.clone(), event_id!("$bad").into(), answer)
                    .await
                    .unwrap()
                    .is_none()
            );
        }
        assert_eq!(
            r.record(
                &r.user,
                poll.clone(),
                event_id!("$v").into(),
                Answer::Vote(&selected)
            )
            .await
            .unwrap(),
            Some(poll)
        );
        let next_poll = event_id!("$second").to_owned();
        r.track(Route {
            poll: Some(next_poll.clone()),
            options: vec!["yes".into(), "no".into()],
            ..route()
        })
        .await
        .unwrap();
        assert_eq!(
            r.record(
                &r.user,
                route().message,
                event_id!("$t").into(),
                Answer::Text("other")
            )
            .await
            .unwrap(),
            Some(next_poll.clone())
        );
        assert!(
            r.record(
                &r.user,
                next_poll,
                event_id!("$late").into(),
                Answer::Vote(&selected)
            )
            .await
            .unwrap()
            .is_none()
        );
        let events = r.poll(&target, Some(&start), 50).await.unwrap().items;
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].data["choice"], 2);
        assert_eq!(events[0].data["text"], "no");
        assert_eq!(events[1].data["text"], "other");
        std::fs::remove_file(path).unwrap();
    }
}

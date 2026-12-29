//! matrix-sdk calls behind boxed futures.
//!
//! matrix-sdk's request futures are enormous, and rustc proves them `Send`
//! again in every async fn that holds one across an await (each
//! `#[async_trait]` method, each spawn). That took most of this crate's
//! compile time. Boxing them here, with owned arguments, needs one proof per
//! function; callers only see a small `Send` box. Prefer these over calling
//! `Room` directly from plugins.

use futures_util::future::{BoxFuture, FutureExt};
use matrix_sdk::{
    Client, HttpResult, Result, Room,
    deserialized_responses::{RawAnySyncOrStrippedState, TimelineEvent},
    ruma::{
        EventId, OwnedEventId, OwnedRoomId, RoomAliasId,
        events::{AnyMessageLikeEventContent, StateEventType},
    },
};

/// Send a message-like event, returning its id.
pub fn send(
    room: &Room,
    content: impl Into<AnyMessageLikeEventContent>,
) -> BoxFuture<'static, Result<OwnedEventId>> {
    send_any(room.clone(), content.into())
}

fn send_any(
    room: Room,
    content: AnyMessageLikeEventContent,
) -> BoxFuture<'static, Result<OwnedEventId>> {
    async move { Ok(room.send(content).await?.response.event_id) }.boxed()
}

pub fn redact(room: &Room, event: &EventId) -> BoxFuture<'static, Result<()>> {
    let (room, event) = (room.clone(), event.to_owned());
    async move {
        room.redact(&event, None, None).await?;
        Ok(())
    }
    .boxed()
}

/// Fetch an event, from the cache or the server.
pub fn event(room: &Room, event: &EventId) -> BoxFuture<'static, Result<TimelineEvent>> {
    let (room, event) = (room.clone(), event.to_owned());
    async move { room.event(&event, None).await }.boxed()
}

pub fn typing(room: &Room, typing: bool) -> BoxFuture<'static, Result<()>> {
    let room = room.clone();
    async move { room.typing_notice(typing).await }.boxed()
}

pub fn resolve_alias(
    client: &Client,
    alias: &RoomAliasId,
) -> BoxFuture<'static, HttpResult<OwnedRoomId>> {
    let (client, alias) = (client.clone(), alias.to_owned());
    async move { Ok(client.resolve_room_alias(&alias).await?.room_id) }.boxed()
}

/// All state events of a type, from the local store.
pub fn state_events(
    room: &Room,
    ty: StateEventType,
) -> BoxFuture<'static, Result<Vec<RawAnySyncOrStrippedState>>> {
    let room = room.clone();
    async move { room.get_state_events(ty).await }.boxed()
}

/// One state event, from the local store.
pub fn state_event(
    room: &Room,
    ty: StateEventType,
    key: String,
) -> BoxFuture<'static, Result<Option<RawAnySyncOrStrippedState>>> {
    let room = room.clone();
    async move { room.get_state_event(ty, &key).await }.boxed()
}

/// Send a state event of any type.
pub fn send_state(
    room: &Room,
    ty: &'static str,
    key: String,
    content: serde_json::Value,
) -> BoxFuture<'static, Result<()>> {
    let room = room.clone();
    async move {
        room.send_state_event_raw(ty, &key, content).await?;
        Ok(())
    }
    .boxed()
}

#[cfg(test)]
mod tests {
    use matrix_sdk::ruma::{
        event_id,
        events::{
            MessageLikeEventContent,
            poll::{
                unstable_end::UnstablePollEndEventContent,
                unstable_start::{
                    NewUnstablePollStartEventContent, UnstablePollAnswer, UnstablePollAnswers,
                    UnstablePollStartContentBlock, UnstablePollStartEventContent,
                },
            },
            reaction::ReactionEventContent,
            relation::Annotation,
            room::message::RoomMessageEventContent,
        },
    };

    use super::*;

    /// `send` goes through the `Any` enum; what's sent has to stay the same.
    #[test]
    fn any_content_is_sent_unchanged() {
        fn check<T>(content: T)
        where
            T: MessageLikeEventContent + Clone + Into<AnyMessageLikeEventContent>,
        {
            let any: AnyMessageLikeEventContent = content.clone().into();
            assert_eq!(any.event_type(), content.event_type());
            assert_eq!(
                serde_json::to_value(&any).unwrap(),
                serde_json::to_value(&content).unwrap()
            );
        }
        let id = event_id!("$e").to_owned();
        check(RoomMessageEventContent::text_markdown("**hi**"));
        check(ReactionEventContent::new(Annotation::new(
            id.clone(),
            "x".into(),
        )));
        check(UnstablePollEndEventContent::new("done", id));
        let answers = UnstablePollAnswers::try_from(vec![UnstablePollAnswer::new("1", "one")]);
        let block = UnstablePollStartContentBlock::new("which?", answers.unwrap());
        check(UnstablePollStartEventContent::from(
            NewUnstablePollStartEventContent::plain_text("which?", block),
        ));
    }
}

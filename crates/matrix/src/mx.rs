//! matrix-sdk calls behind boxed futures.
//!
//! Two reasons to go through here instead of awaiting matrix-sdk directly, both
//! about build times. matrix-sdk's futures are compiled in the crate that
//! awaits them, which should be this one (see the crate docs). They are also
//! so big that rustc takes seconds to prove one `Send`, and it does that again
//! in every async fn that holds one across an await; callers of these functions
//! only hold a small `Send` box.

use std::sync::Arc;

use futures_util::future::{BoxFuture, FutureExt};
use matrix_sdk::{
    Client, HttpResult, Result, Room,
    config::SyncSettings,
    deserialized_responses::{RawAnySyncOrStrippedState, TimelineEvent},
    event_handler::RawEvent,
    ruma::{
        EventId, OwnedEventId, OwnedRoomId, OwnedUserId, RoomAliasId, RoomId,
        api::client::state::get_state_events,
        events::{
            AnyMessageLikeEventContent, AnyStateEvent, StateEventType,
            poll::unstable_response::OriginalSyncUnstablePollResponseEvent,
            room::{
                member::{StrippedRoomMemberEvent, SyncRoomMemberEvent},
                message::OriginalSyncRoomMessageEvent,
            },
        },
        serde::Raw,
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

/// All state events of a room, asked from the server.
pub fn fetch_state(room: &Room) -> BoxFuture<'static, HttpResult<Vec<Raw<AnyStateEvent>>>> {
    let (client, room) = (room.client(), room.room_id().to_owned());
    async move {
        let request = get_state_events::v3::Request::new(room);
        Ok(client.send(request).await?.room_state)
    }
    .boxed()
}

pub fn join(room: &Room) -> BoxFuture<'static, Result<()>> {
    let room = room.clone();
    async move { room.join().await }.boxed()
}

/// Who invited us to a room we have an invite for.
pub fn inviter(room: &Room) -> BoxFuture<'static, Result<OwnedUserId>> {
    let room = room.clone();
    async move { Ok(room.invite_details().await?.inviter_id) }.boxed()
}

/// Whether a room is encrypted, asking the server if we don't know yet.
pub fn is_encrypted(room: &Room) -> BoxFuture<'static, Result<bool>> {
    let room = room.clone();
    async move { Ok(room.latest_encryption_state().await?.is_encrypted()) }.boxed()
}

/// Sync once with the default settings.
pub fn sync_once(client: &Client) -> BoxFuture<'static, Result<()>> {
    let client = client.clone();
    async move {
        client.sync_once(SyncSettings::default()).await?;
        Ok(())
    }
    .boxed()
}

/// Sync until something fails.
pub fn sync(client: &Client) -> BoxFuture<'static, Result<()>> {
    let client = client.clone();
    async move { client.sync(SyncSettings::default()).await }.boxed()
}

type Handler<E> = Arc<dyn Fn(E, Room, RawEvent) -> BoxFuture<'static, ()> + Send + Sync>;

/// Defines a function that registers a handler for one event type, in one room
/// or in all of them.
macro_rules! handlers {
    ($($(#[$doc:meta])* $name:ident($event:ty);)*) => {$(
        $(#[$doc])*
        pub fn $name(
            client: &Client,
            room: Option<&RoomId>,
            handler: impl Fn($event, Room, RawEvent) -> BoxFuture<'static, ()> + Send + Sync + 'static,
        ) {
            fn add(client: &Client, room: Option<&RoomId>, handler: Handler<$event>) {
                let handler = move |ev: $event, room: Room, raw: RawEvent| handler(ev, room, raw);
                match room {
                    Some(room) => client.add_room_event_handler(room, handler),
                    None => client.add_event_handler(handler),
                };
            }
            add(client, room, Arc::new(handler));
        }
    )*};
}

handlers! {
    on_message(OriginalSyncRoomMessageEvent);
    on_poll_response(OriginalSyncUnstablePollResponseEvent);
    /// Membership changes in rooms we are invited to.
    on_invite_member(StrippedRoomMemberEvent);
    /// Membership changes in rooms we are in.
    on_member(SyncRoomMemberEvent);
}

#[cfg(feature = "to-device")]
pub use to_device::{device, send_to_devices};

#[cfg(feature = "to-device")]
mod to_device {
    use matrix_sdk::{
        encryption::identities::Device,
        ruma::{DeviceId, OwnedDeviceId, UserId, events::AnyToDeviceEventContent},
    };
    use matrix_sdk_crypto::CollectStrategy;

    use super::*;

    /// A user's device, asking the server for the user's keys if it's new to us.
    pub fn device(
        client: &Client,
        user: &UserId,
        device: &DeviceId,
    ) -> BoxFuture<'static, Option<Device>> {
        let (client, user, device) = (client.clone(), user.to_owned(), device.to_owned());
        async move {
            let encryption = client.encryption();
            if let Ok(Some(known)) = encryption.get_device(&user, &device).await {
                return Some(known);
            }
            let _ = encryption.get_user_devices(&user).await;
            encryption.get_device(&user, &device).await.ok().flatten()
        }
        .boxed()
    }

    /// Send an Olm encrypted to-device event to each device, returning the ones
    /// it couldn't be encrypted for.
    pub fn send_to_devices(
        client: &Client,
        devices: Vec<Device>,
        ty: &'static str,
        content: Raw<AnyToDeviceEventContent>,
    ) -> BoxFuture<'static, Result<Vec<(OwnedUserId, OwnedDeviceId)>>> {
        let client = client.clone();
        async move {
            client
                .encryption()
                .encrypt_and_send_raw_to_device(
                    devices.iter().collect(),
                    ty,
                    content,
                    CollectStrategy::AllDevices,
                )
                .await
        }
        .boxed()
    }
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

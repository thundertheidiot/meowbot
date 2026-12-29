//! The bot: owns the client, the plugins and the command registry, and turns
//! sync events into plugin calls.

use std::{collections::HashMap, sync::Arc, time::Duration};

use anyhow::{Result, bail};
use futures_util::{
    StreamExt, TryStreamExt,
    future::{BoxFuture, FutureExt},
    stream,
};
use matrix_sdk::{
    Client, Room, RoomState,
    config::SyncSettings,
    event_handler::RawEvent,
    ruma::{
        OwnedUserId, UserId,
        api::client::state::get_state_events,
        events::{
            OriginalStateEvent, StaticEventContent,
            poll::unstable_response::OriginalSyncUnstablePollResponseEvent,
            room::{
                member::{MembershipState, StrippedRoomMemberEvent, SyncRoomMemberEvent},
                message::{
                    FileMessageEventContent, MessageType, OriginalSyncRoomMessageEvent, Relation,
                },
            },
        },
    },
};
use serde::Deserialize;
use tracing::{debug, error, info, warn};

use crate::{
    command::{
        self, BlankCommandDescriptionEventContent, CommandDescriptionEventContent, Commands,
        Invocation, InvocationBlock, ParseError, Source,
    },
    config::{Config, matches_list},
    erased::Erased,
    markdown::code,
    mx,
    plugin::{Ctx, Plugin, Setup},
    polls::Polls,
    services::Services,
    session::{self, Paths},
};

/// The part of a message event that `OriginalSyncRoomMessageEvent` drops:
/// the MSC4391 structured invocation.
#[derive(Deserialize)]
struct StructuredMessage {
    content: StructuredContent,
}

#[derive(Deserialize)]
struct StructuredContent {
    #[serde(rename = "org.matrix.msc4391.command")]
    command: Option<InvocationBlock>,
}

/// The caption of a file message (MSC2530): with a `filename`, a `body`
/// that differs from it is the caption; without one, `body` is the name.
pub fn file_caption(file: &FileMessageEventContent) -> Option<&str> {
    let name = file.filename.as_deref()?;
    (file.body != name).then_some(file.body.as_str())
}

/// Retry delay for sync failures; gives up only when the session is gone.
#[derive(Default)]
struct Backoff(u32);

/// A sync that ran this long before failing was healthy, so the next
/// failure starts the backoff over.
const HEALTHY_SYNC: Duration = Duration::from_secs(300);

impl Backoff {
    fn reset(&mut self) {
        self.0 = 0;
    }

    async fn wait(&mut self, e: matrix_sdk::Error) -> Result<()> {
        use matrix_sdk::ruma::api::error::ErrorKind;
        if let Some(ErrorKind::UnknownToken(_)) = e.client_api_error_kind() {
            bail!(
                "the access token was rejected ({e}); delete session.json and store/ in the data dir and log in again (or issue a new token)"
            );
        }
        let secs = 2u64.pow(self.0.min(6)); // up to ~1 minute
        self.0 += 1;
        warn!("sync failed, retrying in {secs}s: {e}");
        tokio::time::sleep(Duration::from_secs(secs)).await;
        Ok(())
    }
}

struct Inner {
    client: Client,
    config: Config,
    services: Services,
    user_id: OwnedUserId,
    plugins: Vec<Arc<dyn Plugin>>,
    commands: Commands,
    polls: Polls,
    /// command name -> index into `plugins`
    owners: HashMap<String, usize>,
}

/// Cheap to clone handle to the running bot.
#[derive(Clone)]
pub struct Bot(Erased<Inner>);

impl Bot {
    /// Log in and load every enabled plugin from `plugins::PLUGINS`.
    ///
    /// Boxed, like [`run`](Self::run) and [`shutdown`](Self::shutdown), so
    /// their code is compiled in this crate and not once more in the binary.
    pub fn new(config: Config) -> BoxFuture<'static, Result<(Self, Paths)>> {
        Self::load(config).boxed()
    }

    async fn load(config: Config) -> Result<(Self, Paths)> {
        let services = Services::from_config(&config.services)?;
        let (client, paths) = session::connect(&config).await?;
        let user_id = client.user_id().expect("logged in").to_owned();

        let mut plugins: Vec<Arc<dyn Plugin>> = Vec::new();
        for (name, load) in crate::plugins::PLUGINS {
            if config.bot.disabled_plugins.iter().any(|d| d == name) {
                info!(plugin = name, "disabled by config");
                continue;
            }
            let mut table = config.plugins.get(*name).cloned().unwrap_or_default();
            let configured = config.plugins.contains_key(*name);
            if let Some(toml::Value::Boolean(false)) = table.remove("enabled") {
                info!(plugin = name, "disabled by its table");
                continue;
            }
            let setup = Setup {
                name,
                table,
                configured,
                services: &services,
                config: &config,
            };
            match load(&setup)? {
                Some(p) => {
                    info!(plugin = name, "loaded");
                    plugins.push(p);
                }
                None => info!(plugin = name, "not configured, skipped"),
            }
        }

        let mut specs = Vec::new();
        let mut owners = HashMap::new();
        for (i, p) in plugins.iter().enumerate() {
            for spec in p.commands() {
                for name in std::iter::once(&spec.name).chain(&spec.aliases) {
                    if let Some(prev) = owners.insert(name.clone(), i) {
                        bail!(
                            "command `{name}` is claimed by both {} and {}",
                            plugins[prev].name(),
                            p.name()
                        );
                    }
                }
                specs.push(spec);
            }
        }

        let bot = Self(Erased::new(Inner {
            client,
            config,
            services,
            user_id,
            plugins,
            commands: Commands::new(specs),
            polls: Polls::default(),
            owners,
        }));
        Ok((bot, paths))
    }

    pub fn client(&self) -> &Client {
        &self.0.client
    }
    pub fn config(&self) -> &Config {
        &self.0.config
    }
    pub fn services(&self) -> &Services {
        &self.0.services
    }
    pub fn commands(&self) -> &Commands {
        &self.0.commands
    }
    /// Open polls, for asking users to pick something.
    pub fn polls(&self) -> &Polls {
        &self.0.polls
    }
    pub fn user_id(&self) -> &UserId {
        &self.0.user_id
    }
    /// The prefix shown in help and usage texts.
    pub fn prefix(&self) -> &str {
        self.config()
            .bot
            .prefixes
            .first()
            .map_or("!", String::as_str)
    }

    pub fn is_allowed(&self, user: &UserId) -> bool {
        let bot = &self.config().bot;
        bot.allowed_users.is_empty()
            || matches_list(&bot.allowed_users, user.as_str())
            || matches_list(&bot.admins, user.as_str())
    }

    pub fn is_admin(&self, user: &UserId) -> bool {
        matches_list(&self.config().bot.admins, user.as_str())
    }

    /// Let every plugin clean up before the process exits.
    pub fn shutdown(&self) -> BoxFuture<'_, ()> {
        self.stop_plugins().boxed()
    }

    async fn stop_plugins(&self) {
        for p in &self.0.plugins {
            if tokio::time::timeout(Duration::from_secs(10), p.stop())
                .await
                .is_err()
            {
                warn!(plugin = p.name(), "stop timed out");
            }
        }
    }

    /// Sync forever.
    pub fn run(self, paths: Paths) -> BoxFuture<'static, Result<()>> {
        self.sync_forever(paths).boxed()
    }

    async fn sync_forever(self, paths: Paths) -> Result<()> {
        let client = self.client().clone();

        // Initial sync without handlers so we don't answer old messages.
        info!("initial sync");
        let mut backoff = Backoff::default();
        loop {
            match client.sync_once(SyncSettings::default()).await {
                Ok(_) => break,
                Err(e) => backoff.wait(e).await?,
            }
        }
        if let Err(e) = session::ensure_keys(&client, &paths).await {
            error!("setting up encryption keys failed: {e:#}");
        }

        let bot = self.clone();
        client.add_event_handler(
            move |ev: OriginalSyncRoomMessageEvent, room: Room, raw: RawEvent| {
                let bot = bot.clone();
                async move { bot.on_message(ev, room, raw).await }
            },
        );
        let bot = self.clone();
        client.add_event_handler(
            move |ev: OriginalSyncUnstablePollResponseEvent, room: Room| {
                let bot = bot.clone();
                async move {
                    if ev.sender != bot.user_id()
                        && room.state() == RoomState::Joined
                        && bot.is_allowed(&ev.sender)
                    {
                        bot.polls().on_response(&ev, &room).await;
                    }
                }
            },
        );
        let bot = self.clone();
        client.add_event_handler(move |ev: StrippedRoomMemberEvent, room: Room| {
            let bot = bot.clone();
            async move { bot.on_invite(ev, room).await }
        });
        let bot = self.clone();
        client.add_event_handler(move |ev: SyncRoomMemberEvent, room: Room| {
            let bot = bot.clone();
            async move {
                if ev.state_key() == bot.user_id()
                    && *ev.membership() == MembershipState::Join
                    && ev
                        .as_original()
                        .and_then(|o| o.unsigned.prev_content.as_ref())
                        .is_none_or(|prev| prev.membership != MembershipState::Join)
                {
                    bot.advertise(&room).await;
                }
            }
        });

        for room in client.joined_rooms() {
            let bot = self.clone();
            tokio::spawn(async move { bot.advertise(&room).await });
        }
        // invites that arrived while the bot was offline
        for room in client.invited_rooms() {
            match room.invite_details().await {
                Ok(invite) => self.accept_invite(room, &invite.inviter_id),
                Err(e) => warn!(room = %room.room_id(), "reading invite failed: {e}"),
            }
        }
        for p in &self.0.plugins {
            if let Err(e) = p.start(&self).await {
                error!(plugin = p.name(), "start failed: {e:#}");
            }
        }

        info!(user = %self.user_id(), commands = self.commands().specs().len(), "ready");
        // `sync` resumes from the stored token, so retrying never replays
        // events we already handled.
        let mut backoff = Backoff::default();
        loop {
            let started = tokio::time::Instant::now();
            if let Err(e) = client.sync(SyncSettings::default()).await {
                // `sync` only returns on failure; a long run before it means
                // this is a new outage, not the same one going on
                if started.elapsed() >= HEALTHY_SYNC {
                    backoff.reset();
                }
                backoff.wait(e).await?;
            }
        }
    }

    async fn on_invite(&self, ev: StrippedRoomMemberEvent, room: Room) {
        if ev.state_key == self.user_id() {
            self.accept_invite(room, &ev.sender);
        }
    }

    fn accept_invite(&self, room: Room, inviter: &UserId) {
        if !self.config().bot.autojoin {
            return;
        }
        if !self.is_allowed(inviter) {
            info!(room = %room.room_id(), %inviter, "ignoring invite from a user not allowed");
            return;
        }
        tokio::spawn(async move {
            // the server may not be ready for the join right away
            for attempt in 0..5u32 {
                match room.join().await {
                    Ok(_) => {
                        info!(room = %room.room_id(), "joined");
                        return;
                    }
                    Err(e) => {
                        warn!(room = %room.room_id(), attempt, "join failed: {e}");
                        tokio::time::sleep(Duration::from_secs(2u64.pow(attempt))).await;
                    }
                }
            }
        });
    }

    async fn on_message(&self, ev: OriginalSyncRoomMessageEvent, room: Room, raw: RawEvent) {
        if ev.sender == self.user_id() || room.state() != RoomState::Joined {
            return;
        }
        if matches!(ev.content.relates_to, Some(Relation::Replacement(_))) {
            return; // edits
        }
        if !self.is_allowed(&ev.sender) {
            return;
        }
        // text, or a file whose caption may be a command
        let (body, file) = match &ev.content.msgtype {
            MessageType::Text(text) => (text.body.as_str(), None),
            MessageType::File(file) => match file_caption(file) {
                Some(caption) => (caption, Some(file.clone())),
                None => return,
            },
            _ => return,
        };

        let block = serde_json::from_str::<StructuredMessage>(raw.get())
            .ok()
            .and_then(|m| m.content.command);
        let structured = block.is_some();
        let parsed = match &block {
            Some(block) => {
                // a structured command addressed to another bot
                let mentions = ev.content.mentions.as_ref();
                if mentions.is_some_and(|m| !m.user_ids.contains(self.user_id())) {
                    return;
                }
                self.commands().parse_structured(block)
            }
            None => self
                .commands()
                .parse_text(body, &self.config().bot.prefixes),
        };

        let ctx = Ctx {
            bot: self.clone(),
            room: Erased::new(room),
            sender: ev.sender.clone(),
            event_id: ev.event_id.clone(),
            body: body.to_owned(),
            file,
        };

        match parsed {
            Ok(invocation) => {
                tokio::spawn(async move { ctx.bot.dispatch(&ctx, invocation).await });
            }
            Err(ParseError::NotACommand) => {
                for p in &self.0.plugins {
                    if let Err(e) = p.on_message(&ctx).await {
                        warn!(plugin = p.name(), "on_message failed: {e:#}");
                    }
                }
            }
            Err(ParseError::Unknown(name)) => {
                // Text commands may belong to another bot sharing the prefix;
                // only complain when the client addressed us explicitly.
                if structured {
                    let _ = ctx.reply(format!("unknown command {}", code(&name))).await;
                }
                debug!(%name, "unknown command");
            }
            Err(ParseError::BadArgs { command, reason }) => {
                let usage = self
                    .commands()
                    .get(&command)
                    .map(|s| s.usage(self.prefix()))
                    .unwrap_or_default();
                let _ = ctx
                    .reply(format!("{reason}\n\nusage: {}", code(&usage)))
                    .await;
            }
        }
    }

    async fn dispatch(&self, ctx: &Ctx, invocation: Invocation) {
        let Some(&owner) = self.0.owners.get(&invocation.command) else {
            return;
        };
        let spec = self.commands().get(&invocation.command);
        if spec.is_some_and(|s| s.admin_only) && !ctx.is_admin() {
            let _ = ctx.reply("that command is for admins only").await;
            return;
        }
        let plugin = &self.0.plugins[owner];
        info!(
            plugin = plugin.name(),
            command = %invocation.command,
            sender = %ctx.sender,
            structured = invocation.source == Source::Structured,
            "command"
        );
        let _ = mx::typing(&ctx.room, true).await;
        let result = plugin.on_command(ctx, &invocation).await;
        let _ = mx::typing(&ctx.room, false).await;
        if let Err(e) = result {
            warn!(plugin = plugin.name(), command = %invocation.command, "failed: {e:#}");
            let _ = ctx.reply(format!("⚠️ {e:#}")).await;
        }
    }

    /// Publish MSC4391 command descriptions to a room, updating changed ones
    /// and blanking descriptions of commands that no longer exist.
    pub async fn advertise(&self, room: &Room) {
        if !self.config().bot.advertise_commands {
            return;
        }
        if let Err(e) = self.try_advertise(room).await {
            warn!(room = %room.room_id(), "could not publish command descriptions: {e:#}");
        }
    }

    async fn try_advertise(&self, room: &Room) -> Result<()> {
        let me = self.user_id();
        // Ask the server: the local store can miss our own recent state
        // changes (seen after a quick restart), and then nothing would fix them.
        let existing: HashMap<String, CommandDescriptionEventContent> = self
            .client()
            .send(get_state_events::v3::Request::new(
                room.room_id().to_owned(),
            ))
            .await?
            .room_state
            .into_iter()
            .filter(|raw| {
                raw.get_field::<String>("type").ok().flatten().as_deref()
                    == Some(CommandDescriptionEventContent::TYPE)
            })
            .filter_map(|raw| {
                raw.deserialize_as_unchecked::<OriginalStateEvent<CommandDescriptionEventContent>>()
                    .ok()
            })
            .filter(|ev| ev.sender == me)
            .map(|ev| (ev.state_key, ev.content))
            .collect();

        let wanted: HashMap<String, CommandDescriptionEventContent> = self
            .commands()
            .specs()
            .iter()
            .map(|spec| {
                let key = command::state_key(&spec.name, me.as_str());
                (key, spec.description_content())
            })
            .collect();

        // Changed or new descriptions, then blanks (`None`) for commands that
        // went away. Already blanked ones don't parse, so they aren't in `existing`.
        let updates = wanted
            .iter()
            .filter(|(key, content)| existing.get(*key) != Some(content))
            .map(|(key, content)| (key.clone(), Some(content.clone())))
            .chain(
                existing
                    .keys()
                    .filter(|key| !wanted.contains_key(*key))
                    .map(|key| (key.clone(), None)),
            );

        let changed = stream::iter(updates)
            .then(|(key, content)| async move {
                match content {
                    Some(content) => room.send_state_event_for_key(&key, content).await,
                    None => {
                        room.send_state_event_for_key(&key, BlankCommandDescriptionEventContent {})
                            .await
                    }
                }
            })
            .try_collect::<Vec<_>>()
            .await?
            .len();
        if changed > 0 {
            info!(room = %room.room_id(), changed, "published command descriptions");
        }
        Ok(())
    }
}

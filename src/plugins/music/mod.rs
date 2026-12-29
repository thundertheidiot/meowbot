//! Music: streams songs from Navidrome into the room's call (Element Call /
//! MatrixRTC), in encrypted rooms too.
//!
//! `!play <query>` joins the room's call if the bot isn't in it yet and plays
//! the best match right away; `!add` queues it instead. The query is matched
//! fuzzily (see [`search`]); when several different songs match about as
//! well, a poll that only the asker can answer picks one. `!search` always
//! asks when there is more than one match, and `!random [n]` queues random
//! songs. `!repeat [off|all|one]` and `!shuffle [on|off]` set (or toggle) how
//! the queue plays. `!skip`, `!clear`, `!np`, `!queue` and `!volume` do what
//! they say and `!stop` leaves the call. The bot also leaves on its own when it has been
//! alone in the call for `leave_when_alone_secs`.
//!
//! Each room's call is a [`Session`]: a MatrixRTC membership (see [`rtc`]),
//! a LiveKit connection publishing one stereo Opus track fed by the
//! [`player`], and in encrypted rooms the media key handed to everyone in
//! the call. The vendored LiveKit (vendor/livekit) is patched for stereo,
//! full-band Opus; upstream only sends mono speech-mode audio.
//!
//! Needs `[services.navidrome]` (the server's base url), a Navidrome API key
//! in `api_key_file` (or `api_key`), and ffmpeg.

mod player;
mod rtc;
mod search;
mod subsonic;

use std::{
    collections::HashMap,
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use anyhow::{Context as _, Result, bail};
use async_trait::async_trait;
use futures_util::future::{BoxFuture, FutureExt};
use livekit::{
    e2ee::{
        E2eeOptions, EncryptionType,
        key_provider::{KeyDerivationAlgorithm, KeyProvider, KeyProviderOptions},
    },
    prelude::{Room as LkRoom, RoomEvent, RoomOptions},
};
use matrix_sdk::{
    Client, Room,
    ruma::{OwnedRoomId, events::room::message::RoomMessageEventContent},
};
use serde::Deserialize;
use tokio::sync::{Mutex, oneshot};
use tracing::{info, warn};

use self::{
    player::{PlayerCommand, PlayerEvent, PlayerHandle, PlayerOpts, Repeat, Status},
    rtc::{KeyShare, Rtc},
    subsonic::{Song, Subsonic},
};
use crate::{
    bot::Bot,
    command::{CommandSpec, Invocation, Param},
    markdown::{code, escape},
    plugin::{Ctx, Plugin, Setup},
    plugins::arr::offer,
    polls::MAX_ANSWERS,
};

/// Most songs `!queue` lists.
const MAX_LISTED: usize = 15;
/// How often a session checks who is in the call.
const TICK: Duration = Duration::from_secs(2);
/// Refresh our call membership when it has less than this left.
const MEMBERSHIP_MARGIN: Duration = Duration::from_secs(30 * 60);

/// `[plugins.music]`
#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    /// The Navidrome API key ("Players & API keys" in the web UI).
    pub api_key: Option<String>,
    /// Read the API key from this file instead.
    pub api_key_file: Option<PathBuf>,
    /// The `[services.<name>]` table with the Navidrome url.
    pub service: String,
    /// Opus bitrate in bits/s (stereo; at most 510000).
    pub bitrate: u64,
    /// Starting volume in percent, 0-200.
    pub volume: u32,
    /// Redundant audio (RED) against packet loss, at ~2x bandwidth. LiveKit
    /// can't do it for encrypted tracks, so encrypted rooms never get it.
    pub red: bool,
    /// Post "now playing" notices in the room.
    pub announce: bool,
    /// Leave the call after being alone in it this long; 0 = never.
    pub leave_when_alone_secs: u64,
    /// Songs in a song poll (1-19).
    pub max_results: usize,
    /// Close a song poll unanswered after this long.
    pub poll_timeout_mins: u64,
    /// Default count for `!random`.
    pub random_count: usize,
    /// The ffmpeg binary that decodes songs.
    pub ffmpeg: String,
    /// Only admins may use the music commands.
    pub admin_only: bool,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            api_key: None,
            api_key_file: None,
            service: "navidrome".into(),
            bitrate: 128_000,
            volume: 100,
            red: false,
            announce: true,
            leave_when_alone_secs: 120,
            max_results: 10,
            poll_timeout_mins: 15,
            random_count: 10,
            ffmpeg: "ffmpeg".into(),
            admin_only: false,
        }
    }
}

pub fn load(setup: &Setup) -> Result<Option<Arc<dyn Plugin>>> {
    let cfg: Config = setup.parse()?;
    let Some(svc) = setup.services.get(&cfg.service) else {
        if setup.configured {
            bail!(
                "[plugins.music] needs a [services.{}] table with the Navidrome url",
                cfg.service
            );
        }
        return Ok(None);
    };
    let api_key = match (&cfg.api_key, &cfg.api_key_file) {
        (Some(k), _) => k.trim().to_owned(),
        (None, Some(f)) => std::fs::read_to_string(f)
            .with_context(|| format!("reading {}", f.display()))?
            .trim()
            .to_owned(),
        (None, None) => bail!("[plugins.music] needs api_key_file (or api_key)"),
    };
    // one answer of the poll is "none of these"
    if !(1..MAX_ANSWERS).contains(&cfg.max_results) {
        bail!("[plugins.music] max_results must be 1-{}", MAX_ANSWERS - 1);
    }
    Ok(Some(Arc::new(Music {
        subsonic: Arc::new(Subsonic::new(svc.clone(), api_key)),
        cfg: Arc::new(cfg),
        sessions: Arc::new(Mutex::new(HashMap::new())),
        next_id: Arc::new(AtomicU64::new(0)),
    })))
}

/// A running session, as the plugin sees it.
struct SessionHandle {
    id: u64,
    player: PlayerHandle,
    stop: Option<oneshot::Sender<()>>,
    task: tokio::task::JoinHandle<()>,
}

type Sessions = Arc<Mutex<HashMap<OwnedRoomId, SessionHandle>>>;

/// Cheap to clone, so a poll answered later can still reach the player.
#[derive(Clone)]
pub struct Music {
    cfg: Arc<Config>,
    subsonic: Arc<Subsonic>,
    sessions: Sessions,
    next_id: Arc<AtomicU64>,
}

impl Music {
    fn spec(&self, name: &str, description: &str) -> CommandSpec {
        let spec = CommandSpec::new(name, description);
        if self.cfg.admin_only {
            spec.admin_only()
        } else {
            spec
        }
    }

    /// The room's player, joining the call first if needed.
    async fn player(&self, ctx: &Ctx) -> Result<PlayerHandle> {
        let mut sessions = self.sessions.lock().await;
        let room_id = ctx.room.room_id().to_owned();
        if let Some(s) = sessions.get(&room_id) {
            if !s.task.is_finished() {
                return Ok(s.player.clone());
            }
            sessions.remove(&room_id);
        }
        let reaction = ctx.react("📞").await.ok();
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let started = self.launch(ctx, id).await;
        if let Some(r) = reaction {
            let _ = ctx.redact(&r).await;
        }
        let session = started?;
        let player = session.player.clone();
        sessions.insert(room_id, session);
        Ok(player)
    }

    /// Join the call and run the session. Boxed so the session's huge future
    /// stays out of the commands' futures (see [`crate::erased`]). The caller
    /// holds `sessions`, so the session can't remove itself before it's added.
    fn launch(&self, ctx: &Ctx, id: u64) -> BoxFuture<'static, Result<SessionHandle>> {
        let client = ctx.bot.client().clone();
        let room = Room::clone(&ctx.room);
        let (cfg, subsonic) = (self.cfg.clone(), self.subsonic.clone());
        let sessions = self.sessions.clone();
        async move {
            let session = Session::start(client, room, &cfg, subsonic).await?;
            let player = session.player.clone();
            let (stop, stop_rx) = oneshot::channel();
            Ok(SessionHandle {
                id,
                player,
                stop: Some(stop),
                task: tokio::spawn(session.run(stop_rx, sessions, id)),
            })
        }
        .boxed()
    }

    /// Leave calls we are still shown in after a run that ended without
    /// leaving (crash, kill); that would last until the membership expires.
    fn leave_stale_calls(&self, bot: &Bot) {
        let client = bot.client().clone();
        let subsonic = self.subsonic.clone();
        let sessions = self.sessions.clone();
        tokio::spawn(async move {
            for room in client.joined_rooms() {
                // held so a `!play` can't join this call meanwhile
                let sessions = sessions.lock().await;
                if !sessions.contains_key(room.room_id())
                    && rtc::has_stale_membership(&client, &room).await
                {
                    info!(room = %room.room_id(), "leaving a call left over from the last run");
                    if let Err(e) = rtc::leave_call(&client, &room).await {
                        warn!(room = %room.room_id(), "leaving stale call failed: {e:#}");
                    }
                }
            }
            if let Err(e) = subsonic.ping().await {
                warn!("Navidrome isn't answering: {e:#}");
            }
        });
    }

    /// The room's player if the bot is in its call.
    async fn existing_player(&self, ctx: &Ctx) -> Option<PlayerHandle> {
        let sessions = self.sessions.lock().await;
        sessions
            .get(ctx.room.room_id())
            .filter(|s| !s.task.is_finished())
            .map(|s| s.player.clone())
    }

    /// Play `song` now or queue it, joining the call if needed.
    async fn take(&self, ctx: &Ctx, song: Song, now: bool) -> Result<()> {
        let player = self.player(ctx).await?;
        let text = format!(
            "{} {}",
            if now { "▶️ Playing" } else { "➕ Queued" },
            escape(&song.to_string())
        );
        player.send(if now {
            PlayerCommand::PlayNow(vec![song])
        } else {
            PlayerCommand::Enqueue(vec![song])
        });
        ctx.reply(text).await?;
        Ok(())
    }

    /// `!play`, `!add` and `!search`: take the match if there is one clear
    /// match, else let the sender pick in a poll.
    async fn find(&self, ctx: &Ctx, query: &str, now: bool, always_ask: bool) -> Result<()> {
        let results = search::search(&self.subsonic, query, self.cfg.max_results).await?;
        let pick = if always_ask {
            match results.as_slice() {
                [only] => Some(&only.song),
                _ => None,
            }
        } else {
            search::clear_winner(&results)
        };
        if let Some(song) = pick {
            return self.take(ctx, song.clone(), now).await;
        }
        if results.is_empty() {
            bail!("no songs match {}", code(query));
        }
        let labels = results
            .iter()
            .map(|r| {
                let album = r
                    .song
                    .album
                    .as_deref()
                    .map(|a| format!(" [{a}]"))
                    .unwrap_or_default();
                format!("{}{album}", r.song)
            })
            .collect();
        let songs: Vec<Song> = results.into_iter().map(|r| r.song).collect();
        let this = self.clone();
        offer(
            ctx,
            &format!("Which song? ({query})"),
            labels,
            Duration::from_secs(self.cfg.poll_timeout_mins * 60),
            move |ctx, i| async move {
                let song = songs.get(i).cloned().context("no such song")?;
                this.take(&ctx, song, now).await
            },
        )
        .await
    }
}

/// The repeat and shuffle modes, if any is on, like " (🔀 shuffle, 🔁 repeat all)".
fn modes(st: &Status) -> String {
    let mut on = Vec::new();
    if st.shuffle {
        on.push("🔀 shuffle".to_owned());
    }
    match st.repeat {
        Repeat::Off => {}
        Repeat::All => on.push("🔁 repeat all".to_owned()),
        Repeat::One => on.push("🔂 repeat one".to_owned()),
    }
    if on.is_empty() {
        String::new()
    } else {
        format!(" ({})", on.join(", "))
    }
}

#[async_trait]
impl Plugin for Music {
    fn name(&self) -> &'static str {
        "music"
    }

    fn commands(&self) -> Vec<CommandSpec> {
        vec![
            self.spec(
                "play",
                "Play a song in this room's call now, joining it if needed",
            )
            .tail(Param::string("query", "Song to search for")),
            self.spec("add", "Queue a song for this room's call")
                .tail(Param::string("query", "Song to search for")),
            self.spec("search", "Search songs and pick one to queue in a poll")
                .tail(Param::string("query", "Song to search for")),
            self.spec("repeat", "Set or toggle repeat (off → all → one)")
                .alias("loop")
                .param(Param::choice("mode", &["off", "all", "one"], "Repeat mode").optional()),
            self.spec("shuffle", "Set or toggle playing the queue in random order")
                .param(Param::choice("state", &["on", "off"], "Shuffle on or off").optional()),
            self.spec("random", "Queue random songs").param(
                Param::integer("count", "How many songs").default(self.cfg.random_count as i64),
            ),
            self.spec("skip", "Skip the current song"),
            self.spec("clear", "Empty the queue"),
            self.spec("np", "Show the song that's playing"),
            self.spec("queue", "List the queued songs"),
            self.spec("volume", "Show or set the volume")
                .alias("vol")
                .param(Param::integer("percent", "0-200").optional()),
            self.spec("join", "Join this room's call and wait for songs"),
            self.spec("stop", "Stop the music and leave the call"),
        ]
    }

    async fn on_command(&self, ctx: &Ctx, inv: &Invocation) -> Result<()> {
        match inv.command.as_str() {
            "play" | "add" | "search" => {
                let query = inv.args.str("query").unwrap_or_default();
                let cmd = inv.command.as_str();
                self.find(ctx, query, cmd == "play", cmd == "search")
                    .await?;
            }
            "random" => {
                let n = inv
                    .args
                    .int("count")
                    .unwrap_or(self.cfg.random_count as i64)
                    .clamp(1, 100) as usize;
                let songs = self.subsonic.random(n).await?;
                if songs.is_empty() {
                    bail!("the library is empty");
                }
                let player = self.player(ctx).await?;
                let text = format!("🎲 Queued {} random songs", songs.len());
                player.enqueue(songs);
                ctx.reply(text).await?;
            }
            "join" => {
                self.player(ctx).await?;
                ctx.react("👍").await?;
            }
            "stop" => {
                let handle = self.sessions.lock().await.remove(ctx.room.room_id());
                match handle {
                    Some(mut h) => {
                        if let Some(stop) = h.stop.take() {
                            let _ = stop.send(());
                        }
                        // let it leave the call before confirming
                        let _ = tokio::time::timeout(Duration::from_secs(10), h.task).await;
                        ctx.react("👋").await?;
                    }
                    None => {
                        ctx.reply("I'm not in this room's call").await?;
                    }
                }
            }
            cmd => {
                let Some(player) = self.existing_player(ctx).await else {
                    ctx.reply("I'm not in this room's call").await?;
                    return Ok(());
                };
                let text = match cmd {
                    "skip" => {
                        player.send(PlayerCommand::Skip);
                        "⏭️ Skipped".to_owned()
                    }
                    "clear" => {
                        player.send(PlayerCommand::Clear);
                        "🧹 Queue cleared".to_owned()
                    }
                    "repeat" => {
                        let mode = match inv.args.str("mode").and_then(Repeat::parse) {
                            Some(m) => m,
                            None => player.status.borrow().repeat.next(),
                        };
                        player.send(PlayerCommand::SetRepeat(mode));
                        match mode {
                            Repeat::Off => "➡️ Repeat off",
                            Repeat::All => "🔁 Repeating the queue",
                            Repeat::One => "🔂 Repeating the current song",
                        }
                        .to_owned()
                    }
                    "shuffle" => {
                        let on = match inv.args.str("state") {
                            Some(s) => s == "on",
                            None => !player.status.borrow().shuffle,
                        };
                        player.send(PlayerCommand::SetShuffle(on));
                        if on {
                            "🔀 Shuffle on"
                        } else {
                            "➡️ Shuffle off"
                        }
                        .to_owned()
                    }
                    "np" => {
                        let st = player.status.borrow();
                        match &st.now_playing {
                            Some(s) => format!("🎵 {}{}", escape(&s.to_string()), modes(&st)),
                            None => "nothing is playing".to_owned(),
                        }
                    }
                    "queue" => {
                        let st = player.status.borrow();
                        let mut out = match &st.now_playing {
                            Some(s) => format!("🎵 {}\n", escape(&s.to_string())),
                            None => String::new(),
                        };
                        if st.queue.is_empty() {
                            out.push_str("the queue is empty");
                            out.push_str(&modes(&st));
                        } else {
                            out.push_str(&format!("**{} queued**{}\n", st.queue.len(), modes(&st)));
                            for (i, s) in st.queue.iter().take(MAX_LISTED).enumerate() {
                                out.push_str(&format!("\n{}. {}", i + 1, escape(&s.to_string())));
                            }
                            if st.queue.len() > MAX_LISTED {
                                out.push_str(&format!(
                                    "\n\n…and {} more",
                                    st.queue.len() - MAX_LISTED
                                ));
                            }
                        }
                        out
                    }
                    "volume" => match inv.args.int("percent") {
                        Some(v) => {
                            let v = v.clamp(0, 200);
                            player.send(PlayerCommand::SetVolume(v as f32 / 100.0));
                            format!("🔊 {v}%")
                        }
                        None => format!("🔊 {:.0}%", player.status.borrow().volume * 100.0),
                    },
                    _ => return Ok(()),
                };
                ctx.reply(text).await?;
            }
        }
        Ok(())
    }

    async fn start(&self, bot: &Bot) -> Result<()> {
        self.leave_stale_calls(bot);
        Ok(())
    }

    async fn stop(&self) {
        let handles: Vec<SessionHandle> =
            self.sessions.lock().await.drain().map(|(_, h)| h).collect();
        for mut h in handles {
            if let Some(stop) = h.stop.take() {
                let _ = stop.send(());
            }
            let _ = tokio::time::timeout(Duration::from_secs(5), h.task).await;
        }
    }
}

/// The bot in one room's call.
struct Session {
    room: Room,
    rtc: Rtc,
    transport: rtc::Transport,
    lk_room: LkRoom,
    lk_events: tokio::sync::mpsc::UnboundedReceiver<RoomEvent>,
    player: PlayerHandle,
    player_events: tokio::sync::mpsc::UnboundedReceiver<PlayerEvent>,
    keys: Option<KeyShare>,
    client: Client,
    announce: bool,
    leave_when_alone: Option<Duration>,
}

impl Session {
    async fn start(
        client: Client,
        room: Room,
        cfg: &Config,
        subsonic: Arc<Subsonic>,
    ) -> Result<Self> {
        let mut rtc = Rtc::new(client.clone())?;
        let transports = rtc.discover_transports(&room).await?;
        let creds = rtc.get_credentials(&room, &transports).await?;
        let encrypted = room
            .latest_encryption_state()
            .await
            .context("checking room encryption")?
            .is_encrypted();
        info!(room = %room.room_id(), sfu = %creds.sfu_url, encrypted, "joining call");

        rtc.join_call(&room, &creds.transport).await?;
        match Self::connect(
            client.clone(),
            room.clone(),
            cfg,
            subsonic,
            &creds,
            encrypted,
        )
        .await
        {
            Ok((lk_room, lk_events, player, player_events, keys)) => {
                if encrypted {
                    rtc.check_identity(
                        &creds.transport,
                        lk_room.local_participant().identity().as_str(),
                    );
                }
                Ok(Self {
                    room,
                    rtc,
                    transport: creds.transport,
                    lk_room,
                    lk_events,
                    player,
                    player_events,
                    keys,
                    client,
                    announce: cfg.announce,
                    leave_when_alone: (cfg.leave_when_alone_secs > 0)
                        .then(|| Duration::from_secs(cfg.leave_when_alone_secs)),
                })
            }
            Err(e) => {
                if let Err(e) = rtc.leave_call(&room).await {
                    warn!("leaving the call failed: {e:#}");
                }
                Err(e)
            }
        }
    }

    #[allow(clippy::type_complexity)]
    async fn connect(
        client: Client,
        room: Room,
        cfg: &Config,
        subsonic: Arc<Subsonic>,
        creds: &rtc::LiveKitCredentials,
        encrypted: bool,
    ) -> Result<(
        LkRoom,
        tokio::sync::mpsc::UnboundedReceiver<RoomEvent>,
        PlayerHandle,
        tokio::sync::mpsc::UnboundedReceiver<PlayerEvent>,
        Option<KeyShare>,
    )> {
        let mut opts = RoomOptions::default();
        opts.auto_subscribe = false; // we only publish
        let key_provider = encrypted.then(|| {
            KeyProvider::new(KeyProviderOptions {
                key_ring_size: rtc::KEY_RING_SIZE,
                // Element Call imports media keys as HKDF key material;
                // LiveKit's default PBKDF2 derives a different AES key, so
                // receivers would silently fail to decrypt our audio
                key_derivation_algorithm: KeyDerivationAlgorithm::HKDF,
                ..Default::default()
            })
        });
        // `e2ee`, not `encryption`: the latter also encrypts data channel
        // packets, which Element Call doesn't expect
        #[allow(deprecated)]
        {
            opts.e2ee = key_provider.clone().map(|key_provider| E2eeOptions {
                encryption_type: EncryptionType::Gcm,
                key_provider,
            });
        }
        let (lk_room, lk_events) = LkRoom::connect(&creds.sfu_url, &creds.jwt, opts)
            .await
            .context("connecting to LiveKit")?;

        // the key has to be in place before the track is published
        let keys = key_provider.map(|provider| {
            let identity = lk_room.local_participant().identity();
            KeyShare::new(client.clone(), room.clone(), provider, identity)
        });

        let (player, player_events) = player::spawn(
            &lk_room,
            subsonic,
            PlayerOpts {
                volume: cfg.volume.min(200) as f32 / 100.0,
                bitrate: cfg.bitrate,
                red: cfg.red,
                ffmpeg: cfg.ffmpeg.clone(),
            },
        )
        .await?;
        Ok((lk_room, lk_events, player, player_events, keys))
    }

    async fn run(mut self, mut stop: oneshot::Receiver<()>, sessions: Sessions, id: u64) {
        let room_id = self.room.room_id().to_owned();
        let mut tick = tokio::time::interval(TICK);
        let mut alone_since = Some(tokio::time::Instant::now());
        let reason = loop {
            tokio::select! {
                _ = &mut stop => break None,
                ev = self.player_events.recv() => match ev {
                    Some(PlayerEvent::NowPlaying(song)) if self.announce => {
                        self.say(format!("🎵 Now playing: {}", escape(&song.to_string()))).await;
                    }
                    Some(PlayerEvent::Error(song, e)) => {
                        warn!(room = %room_id, "couldn't play {song}: {e}");
                        self.say(format!("⚠️ Couldn't play {}", escape(&song.to_string()))).await;
                    }
                    Some(_) => {}
                    None => break Some("the player stopped".to_owned()),
                },
                ev = self.lk_events.recv() => match ev {
                    Some(RoomEvent::Disconnected { reason }) => {
                        break Some(format!("disconnected from the call ({reason:?})"));
                    }
                    None => break Some("the call connection closed".to_owned()),
                    Some(RoomEvent::E2eeStateChanged { participant, state }) => {
                        info!(room = %room_id, participant = %participant.identity(), ?state, "media encryption state changed");
                    }
                    _ => {}
                },
                _ = tick.tick() => {
                    let members = match rtc::call_members(&self.room, &self.client).await {
                        Ok(m) => m,
                        Err(e) => {
                            warn!(room = %room_id, "reading call members failed: {e:#}");
                            continue;
                        }
                    };
                    if let Some(keys) = &mut self.keys {
                        keys.update(&members, &self.lk_room).await;
                    }
                    if members.is_empty() {
                        let since = *alone_since.get_or_insert_with(tokio::time::Instant::now);
                        if self.leave_when_alone.is_some_and(|d| since.elapsed() >= d) {
                            info!(room = %room_id, "alone in the call, leaving");
                            break None;
                        }
                    } else {
                        alone_since = None;
                    }
                    if self.rtc.membership_expiring(MEMBERSHIP_MARGIN)
                        && let Err(e) = self.rtc.refresh_membership(&self.room, &self.transport).await
                    {
                        warn!(room = %room_id, "refreshing call membership failed: {e:#}");
                    }
                }
            }
        };

        self.player.send(PlayerCommand::Shutdown);
        self.lk_room.close().await.ok();
        if let Err(e) = self.rtc.leave_call(&self.room).await {
            warn!(room = %room_id, "leaving the call failed: {e:#}");
        }
        if let Some(reason) = reason {
            warn!(room = %room_id, "left the call: {reason}");
            self.say(format!("⚠️ Left the call: {}", escape(&reason)))
                .await;
        }
        let mut sessions = sessions.lock().await;
        if sessions.get(&room_id).is_some_and(|s| s.id == id) {
            sessions.remove(&room_id);
        }
    }

    async fn say(&self, markdown: String) {
        if let Err(e) = self
            .room
            .send(RoomMessageEventContent::notice_markdown(markdown))
            .await
        {
            warn!(room = %self.room.room_id(), "sending notice failed: {e}");
        }
    }
}

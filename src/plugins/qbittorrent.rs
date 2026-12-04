//! qBittorrent: announces finished torrents in the configured rooms,
//! `!downloads` lists what is still downloading, and `!torrent` adds a magnet
//! link or a .torrent file (uploaded with `!torrent` as its caption, or
//! replied to) and replies in its thread when that torrent finishes.
//!
//! Needs a `[services.qbittorrent]` table. Through a whitelisted subnet (e.g.
//! the reverse proxy's address in `AuthSubnetWhitelist`) no login is needed;
//! otherwise set `username` and `password_file` in `[plugins.qbittorrent]`.
//!
//! qBittorrent WebUI API used (v2, qBittorrent 5.3): `POST /api/v2/auth/login`
//! (form `username`, `password`; answers 2xx with a session cookie, named
//! `SID` or `QBT_SID_<port>`, and 401/403 or `Fails.` otherwise; requests
//! without a valid session get 403), `GET /api/v2/sync/maindata?rid=` (changes
//! since `rid`: `{rid, full_update, torrents: {hash: partial torrent},
//! torrents_removed: [hash]}`), `GET /api/v2/torrents/info?filter=downloading`,
//! and `POST /api/v2/torrents/add` (form `urls`, `category`; 5.x answers
//! `{"success_count", "failure_count", "pending_count", ...}`, older ones
//! `Ok.`/`Fails.`). Torrent hashes are the v1 info hash in lowercase hex.
//! Watching the changes keeps each poll small however many torrents seed.

use std::{
    collections::{HashMap, HashSet},
    path::PathBuf,
    sync::{Arc, Mutex},
    time::Duration,
};

use anyhow::{Context as _, Result, bail};
use async_trait::async_trait;
use matrix_sdk::{
    Room, RoomState,
    ruma::{
        OwnedRoomAliasId, OwnedRoomId,
        events::room::{
            MediaSource,
            message::{
                FileMessageEventContent, MessageType, OriginalSyncRoomMessageEvent, Relation,
                RoomMessageEventContent,
            },
        },
    },
};
use reqwest::{RequestBuilder, StatusCode, header};
use serde::{Deserialize, de::DeserializeOwned};
use tracing::{info, warn};

use super::arr::{human_size, truncate};
use crate::{
    bot::Bot,
    command::{CommandSpec, Invocation, Param},
    markdown::{code, escape as escape_markdown},
    plugin::{Ctx, Plugin, Setup},
    services::Service,
};

/// Most torrents `!downloads` lists.
const MAX_LISTED: usize = 15;
/// qBittorrent's ETA for "never".
const ETA_INFINITE: i64 = 8_640_000;

/// `[plugins.qbittorrent]`
#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    /// Rooms (ids) told when a torrent finishes; empty turns that off.
    pub notify_rooms: Vec<String>,
    /// Only announce torrents in these categories; empty means all.
    pub categories: Vec<String>,
    /// How often to ask qBittorrent for changes.
    pub poll_interval_secs: u64,
    /// WebUI login, when the bot isn't in the auth whitelist.
    pub username: Option<String>,
    pub password_file: Option<PathBuf>,
    /// Only admins may run `!downloads` and `!torrent`.
    pub admin_only: bool,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            notify_rooms: Vec::new(),
            categories: Vec::new(),
            poll_interval_secs: 30,
            username: None,
            password_file: None,
            admin_only: false,
        }
    }
}

/// A WebUI client that logs in when asked to and keeps the session cookie.
pub struct Client {
    svc: Service,
    login: Option<(String, String)>,
    cookie: Mutex<Option<String>>,
}

/// The `name=value` part of a `Set-Cookie` header.
pub fn session_cookie(set_cookie: &str) -> Option<String> {
    let pair = set_cookie.split(';').next()?.trim();
    let (name, value) = pair.split_once('=')?;
    (name.contains("SID") && !value.is_empty()).then(|| pair.to_owned())
}

impl Client {
    async fn log_in(&self) -> Result<()> {
        let Some((user, password)) = &self.login else {
            bail!(
                "qBittorrent wants a login: whitelist the bot's address or set username and password_file in [plugins.qbittorrent]"
            );
        };
        let resp = self
            .svc
            .post("api/v2/auth/login")?
            .form(&[("username", user), ("password", password)])
            .send()
            .await
            .context("logging in to qBittorrent")?;
        let cookie = resp
            .headers()
            .get_all(header::SET_COOKIE)
            .iter()
            .filter_map(|v| v.to_str().ok())
            .find_map(session_cookie);
        let status = resp.status();
        let body = resp.text().await.unwrap_or_default();
        match cookie {
            Some(c) if status.is_success() && body.trim() != "Fails." => {
                *self.cookie.lock().unwrap() = Some(c);
                Ok(())
            }
            _ => bail!("qBittorrent refused the login (HTTP {status})"),
        }
    }

    /// Send a request, logging in again once when the session is missing.
    async fn send(
        &self,
        what: &str,
        build: impl Fn() -> Result<RequestBuilder>,
    ) -> Result<reqwest::Response> {
        let with_cookie = || -> Result<RequestBuilder> {
            let mut req = build()?;
            if let Some(c) = self.cookie.lock().unwrap().as_deref() {
                req = req.header(header::COOKIE, c);
            }
            Ok(req)
        };
        let mut resp = with_cookie()?
            .send()
            .await
            .with_context(|| what.to_owned())?;
        if resp.status() == StatusCode::FORBIDDEN {
            self.log_in().await?;
            resp = with_cookie()?
                .send()
                .await
                .with_context(|| what.to_owned())?;
        }
        let status = resp.status();
        if !status.is_success() {
            bail!("{what}: qBittorrent answered HTTP {status}");
        }
        Ok(resp)
    }

    /// GET a JSON path.
    pub async fn get<T: DeserializeOwned>(
        &self,
        path: &str,
        query: &[(&str, String)],
    ) -> Result<T> {
        let what = format!("GET {path}");
        let resp = self
            .send(&what, || Ok(self.svc.get(path)?.query(query)))
            .await?;
        resp.json().await.with_context(|| format!("reading {path}"))
    }

    /// Add a torrent by magnet/URL or as a .torrent file.
    pub async fn add(&self, source: &Source, category: Option<&str>) -> Result<()> {
        let resp = self
            .send("adding the torrent", || {
                let req = self.svc.post("api/v2/torrents/add")?;
                Ok(match source {
                    Source::Link(link) => {
                        let mut form = vec![("urls", link.clone())];
                        if let Some(c) = category {
                            form.push(("category", c.to_owned()));
                        }
                        req.form(&form)
                    }
                    Source::File { name, bytes } => {
                        let part = reqwest::multipart::Part::bytes(bytes.clone())
                            .file_name(name.clone())
                            .mime_str("application/x-bittorrent")?;
                        let mut form = reqwest::multipart::Form::new().part("torrents", part);
                        if let Some(c) = category {
                            form = form.text("category", c.to_owned());
                        }
                        req.multipart(form)
                    }
                })
            })
            .await?;
        let body = resp.text().await.unwrap_or_default();
        add_outcome(&body)
    }
}

/// What `!torrent` adds.
#[derive(Debug, Clone, PartialEq)]
pub enum Source {
    /// A magnet link or an http(s) link to a .torrent.
    Link(String),
    /// The contents of a .torrent file.
    File { name: String, bytes: Vec<u8> },
}

impl Source {
    /// The v1 info hash qBittorrent will know the torrent by, if it has one.
    pub fn hash(&self) -> Option<String> {
        match self {
            Self::Link(link) => info_hash(link),
            Self::File { bytes, .. } => torrent_info_hash(bytes),
        }
    }
}

/// Where the bencoded value starting at `start` ends (exclusive). Walks
/// nested lists and dicts with a depth counter instead of recursing, so a
/// hostile file of `llll…` can't overflow the stack, and lengths are added
/// with overflow checks, so the end is always past `start`.
fn bencode_end(data: &[u8], start: usize) -> Option<usize> {
    let mut i = start;
    let mut depth = 0usize;
    loop {
        match *data.get(i)? {
            b'i' => i = i + data[i..].iter().position(|&b| b == b'e')? + 1,
            b'l' | b'd' => {
                depth += 1;
                i += 1;
            }
            b'e' if depth > 0 => {
                depth -= 1;
                i += 1;
            }
            b'0'..=b'9' => {
                let colon = i + data[i..].iter().position(|&b| b == b':')?;
                let len: usize = std::str::from_utf8(&data[i..colon]).ok()?.parse().ok()?;
                i = colon.checked_add(1)?.checked_add(len)?;
                if i > data.len() {
                    return None;
                }
            }
            _ => return None,
        }
        if depth == 0 {
            return Some(i);
        }
    }
}

/// The v1 info hash of a .torrent file: sha1 of its bencoded `info` value.
pub fn torrent_info_hash(data: &[u8]) -> Option<String> {
    use sha1::{Digest, Sha1};
    if data.first() != Some(&b'd') {
        return None;
    }
    let mut i = 1;
    while *data.get(i)? != b'e' {
        let key_end = bencode_end(data, i)?;
        let key = &data[i..key_end];
        let value_end = bencode_end(data, key_end)?;
        if key.ends_with(b":info") && key.starts_with(b"4:") {
            let digest = Sha1::digest(&data[key_end..value_end]);
            return Some(digest.iter().map(|b| format!("{b:02x}")).collect());
        }
        i = value_end;
    }
    None
}

/// Read the answer of `POST /api/v2/torrents/add`.
pub fn add_outcome(body: &str) -> Result<()> {
    #[derive(Deserialize)]
    struct Counts {
        #[serde(default)]
        success_count: u64,
        #[serde(default)]
        failure_count: u64,
        #[serde(default)]
        pending_count: u64,
    }
    let body = body.trim();
    if body == "Fails." {
        bail!("qBittorrent didn't take it (a bad link, or already added?)");
    }
    match serde_json::from_str::<Counts>(body) {
        Ok(c) if c.failure_count > 0 || c.success_count + c.pending_count == 0 => {
            bail!("qBittorrent didn't take it (a bad link, or already added?)")
        }
        _ => Ok(()),
    }
}

/// The v1 info hash (lowercase hex) of a magnet link, from its
/// `xt=urn:btih:` part, in hex or base32.
pub fn info_hash(magnet: &str) -> Option<String> {
    let query = magnet.strip_prefix("magnet:?")?;
    let btih = query.split('&').find_map(|kv| {
        let (k, v) = kv.split_once('=')?;
        (k == "xt").then_some(v)?.strip_prefix("urn:btih:")
    })?;
    match btih.len() {
        40 if btih.chars().all(|c| c.is_ascii_hexdigit()) => Some(btih.to_ascii_lowercase()),
        32 => base32_hex(btih),
        _ => None,
    }
}

/// RFC 4648 base32 (no padding) to lowercase hex.
fn base32_hex(text: &str) -> Option<String> {
    let mut bits: u64 = 0;
    let mut nbits = 0;
    let mut out = String::new();
    for c in text.chars() {
        let v = match c.to_ascii_uppercase() {
            c @ 'A'..='Z' => c as u64 - 'A' as u64,
            c @ '2'..='7' => c as u64 - '2' as u64 + 26,
            _ => return None,
        };
        bits = (bits << 5) | v;
        nbits += 5;
        if nbits >= 8 {
            nbits -= 8;
            out.push_str(&format!("{:02x}", (bits >> nbits) & 0xff));
        }
    }
    Some(out)
}

/// Accept magnet links and http(s) links (to a .torrent); returns it trimmed.
pub fn check_link(raw: &str) -> Result<String> {
    let link = raw.trim();
    if link.starts_with("magnet:?") && link.contains("xt=urn:") {
        return Ok(link.to_owned());
    }
    match url::Url::parse(link) {
        Ok(u) if matches!(u.scheme(), "http" | "https") && u.host().is_some() => {
            Ok(link.to_owned())
        }
        _ => bail!("that's not a magnet link or an http(s) link to a torrent"),
    }
}

/// What the watcher keeps per torrent.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Torrent {
    pub name: String,
    pub progress: f64,
    pub size: i64,
    pub category: String,
}

impl Torrent {
    pub fn done(&self) -> bool {
        self.progress >= 1.0
    }
}

/// A torrent in a `maindata` answer; only changed fields are present.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct Partial {
    pub name: Option<String>,
    pub progress: Option<f64>,
    pub size: Option<i64>,
    pub category: Option<String>,
}

impl Partial {
    fn apply(self, t: &mut Torrent) {
        if let Some(v) = self.name {
            t.name = v;
        }
        if let Some(v) = self.progress {
            t.progress = v;
        }
        if let Some(v) = self.size {
            t.size = v;
        }
        if let Some(v) = self.category {
            t.category = v;
        }
    }
}

/// The parts of `GET /api/v2/sync/maindata` the watcher reads.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct MainData {
    pub rid: i64,
    #[serde(default)]
    pub full_update: bool,
    #[serde(default)]
    pub torrents: HashMap<String, Partial>,
    #[serde(default)]
    pub torrents_removed: Vec<String>,
}

/// Every torrent qBittorrent has, as last seen.
#[derive(Debug, Default)]
pub struct Watch {
    pub rid: i64,
    pub torrents: HashMap<String, Torrent>,
    /// False until the first answer, which only sets the baseline.
    started: bool,
}

impl Watch {
    /// Fold in an update; returns the torrents that finished since the last one.
    /// Torrents first seen already finished (the first answer, a torrent added
    /// complete) are not announced.
    pub fn apply(&mut self, update: MainData) -> Vec<(String, Torrent)> {
        let before: HashMap<String, bool> = self
            .torrents
            .iter()
            .map(|(h, t)| (h.clone(), t.done()))
            .collect();
        if update.full_update {
            // a full list replaces ours; missing hashes are gone
            let keep: HashSet<&String> = update.torrents.keys().collect();
            self.torrents.retain(|h, _| keep.contains(h));
        }
        for (hash, partial) in update.torrents {
            partial.apply(self.torrents.entry(hash).or_default());
        }
        for hash in &update.torrents_removed {
            self.torrents.remove(hash);
        }
        self.rid = update.rid;
        let announce = std::mem::replace(&mut self.started, true);
        if !announce {
            return Vec::new();
        }
        let mut done: Vec<(String, Torrent)> = self
            .torrents
            .iter()
            .filter(|(h, t)| t.done() && before.get(*h) == Some(&false))
            .map(|(h, t)| (h.clone(), t.clone()))
            .collect();
        done.sort_by(|a, b| a.1.name.cmp(&b.1.name));
        done
    }
}

/// The announcement for a finished torrent.
pub fn finished_text(t: &Torrent) -> String {
    let mut text = format!("✅ downloaded **{}**", escape_markdown(&t.name));
    if t.size > 0 {
        text.push_str(&format!(" · {}", human_size(t.size as u64)));
    }
    if !t.category.is_empty() {
        text.push_str(&format!(" · {}", escape_markdown(&t.category)));
    }
    text
}

/// A torrent from `GET /api/v2/torrents/info`.
#[derive(Debug, Clone, Deserialize)]
pub struct Info {
    pub name: String,
    #[serde(default)]
    pub progress: f64,
    #[serde(default)]
    pub size: i64,
    #[serde(default)]
    pub dlspeed: i64,
    #[serde(default)]
    pub eta: i64,
    #[serde(default)]
    pub state: String,
}

/// `1h 5m`, `3m`, `45s`
pub fn human_eta(secs: i64) -> String {
    if !(0..ETA_INFINITE).contains(&secs) {
        return "∞".into();
    }
    let (h, m, s) = (secs / 3600, secs % 3600 / 60, secs % 60);
    match (h, m) {
        (0, 0) => format!("{s}s"),
        (0, _) => format!("{m}m"),
        (h, _) if h >= 48 => format!("{}d", h / 24),
        _ => format!("{h}h {m}m"),
    }
}

/// One `!downloads` line.
pub fn download_line(t: &Info) -> String {
    let mut line = format!(
        "- **{}** · {:.0}% of {}",
        escape_markdown(&truncate(&t.name, 100)),
        (t.progress * 100.0).floor(),
        human_size(t.size.max(0) as u64)
    );
    if t.dlspeed > 0 {
        line.push_str(&format!(
            " · {}/s · {} left",
            human_size(t.dlspeed as u64),
            human_eta(t.eta)
        ));
    } else {
        // stalledDL, queuedDL, stoppedDL, metaDL, ...
        line.push_str(&format!(" · {}", t.state));
    }
    line
}

/// Torrents added with `!torrent`, waiting to be reported in their thread.
pub struct Pending<T = Ctx> {
    /// hash -> (when it was added, in insertion order; who asked)
    by_hash: HashMap<String, (u64, T)>,
    next: u64,
}

impl<T> Default for Pending<T> {
    fn default() -> Self {
        Self {
            by_hash: HashMap::new(),
            next: 0,
        }
    }
}

impl<T> Pending<T> {
    /// Remember who asked for `hash`, forgetting the oldest request when full.
    fn insert(&mut self, hash: String, ctx: T) {
        if self.by_hash.len() >= MAX_REQUESTS
            && !self.by_hash.contains_key(&hash)
            && let Some(oldest) = self
                .by_hash
                .iter()
                .min_by_key(|(_, (seq, _))| *seq)
                .map(|(h, _)| h.clone())
        {
            self.by_hash.remove(&oldest);
        }
        self.by_hash.insert(hash, (self.next, ctx));
        self.next += 1;
    }

    fn remove(&mut self, hash: &str) -> Option<T> {
        self.by_hash.remove(hash).map(|(_, ctx)| ctx)
    }

    /// Take the requests whose torrent is already finished: added complete,
    /// or finished before the request was recorded, so no change will ever
    /// announce them.
    fn take_finished(&mut self, torrents: &HashMap<String, Torrent>) -> Vec<(T, Torrent)> {
        let done: Vec<String> = self
            .by_hash
            .keys()
            .filter(|h| torrents.get(*h).is_some_and(Torrent::done))
            .cloned()
            .collect();
        done.into_iter()
            .filter_map(|h| Some((self.remove(&h)?, torrents.get(&h)?.clone())))
            .collect()
    }
}

type Requests = Arc<Mutex<Pending>>;
/// Most `!torrent` torrents waited on at once.
const MAX_REQUESTS: usize = 256;

pub struct Qbittorrent {
    client: Arc<Client>,
    cfg: Config,
    requests: Requests,
    watching: std::sync::atomic::AtomicBool,
}

/// Ways to find a configured room: as written, and for room v12 ids (which
/// have no server part) also without the `:server` people tend to add.
pub fn room_candidates(entry: &str) -> Vec<&str> {
    let entry = entry.trim();
    let mut out = vec![entry];
    if entry.starts_with('!')
        && let Some((id, _server)) = entry.split_once(':')
    {
        out.push(id);
    }
    out
}

/// The joined room a configured id or alias names.
async fn find_room(bot: &Bot, entry: &str) -> Option<Room> {
    let client = bot.client();
    if entry.starts_with('#') {
        let alias = OwnedRoomAliasId::try_from(entry).ok()?;
        let id = client.resolve_room_alias(&alias).await.ok()?.room_id;
        return client
            .get_room(&id)
            .filter(|r| r.state() == RoomState::Joined);
    }
    room_candidates(entry).into_iter().find_map(|c| {
        let id = OwnedRoomId::try_from(c).ok()?;
        client
            .get_room(&id)
            .filter(|r| r.state() == RoomState::Joined)
    })
}

/// Ask for changes forever; report finished `!magnet` torrents in their
/// thread and announce the others in the notify rooms.
async fn watch(bot: Bot, client: Arc<Client>, cfg: Config, requests: Requests) {
    let mut state = Watch::default();
    let mut failing = false;
    let mut warned_rooms = HashSet::new();
    let interval = Duration::from_secs(cfg.poll_interval_secs.max(1));
    loop {
        match client
            .get::<MainData>("api/v2/sync/maindata", &[("rid", state.rid.to_string())])
            .await
        {
            Ok(update) => {
                if failing {
                    info!("qbittorrent: reachable again");
                    failing = false;
                }
                for (hash, t) in state.apply(update) {
                    let text = finished_text(&t);
                    let asked = requests.lock().unwrap().remove(&hash);
                    if let Some(ctx) = &asked
                        && let Err(e) = ctx.reply(&text).await
                    {
                        warn!("qbittorrent: replying failed: {e:#}");
                    }
                    if !cfg.categories.is_empty() && !cfg.categories.contains(&t.category) {
                        continue;
                    }
                    for entry in &cfg.notify_rooms {
                        let Some(room) = find_room(&bot, entry).await else {
                            if warned_rooms.insert(entry.clone()) {
                                warn!(room = %entry, "qbittorrent: the bot is not in this notify room (or the id is wrong)");
                            }
                            continue;
                        };
                        // already told in the thread there
                        if asked
                            .as_ref()
                            .is_some_and(|c| c.room.room_id() == room.room_id())
                        {
                            continue;
                        }
                        if let Err(e) = room
                            .send(RoomMessageEventContent::notice_markdown(&text))
                            .await
                        {
                            warn!(room = %entry, "qbittorrent: announcing failed: {e:#}");
                        }
                    }
                }
                let already = requests.lock().unwrap().take_finished(&state.torrents);
                for (ctx, t) in already {
                    if let Err(e) = ctx.reply(finished_text(&t)).await {
                        warn!("qbittorrent: replying failed: {e:#}");
                    }
                }
            }
            Err(e) => {
                // warn once per outage, not every poll
                if !failing {
                    warn!("qbittorrent: polling failed: {e:#}");
                    failing = true;
                }
            }
        }
        tokio::time::sleep(interval).await;
    }
}

impl Qbittorrent {
    /// Start the watcher once.
    fn ensure_watching(&self, bot: &Bot) {
        if self
            .watching
            .swap(true, std::sync::atomic::Ordering::SeqCst)
        {
            return;
        }
        tokio::spawn(watch(
            bot.clone(),
            self.client.clone(),
            self.cfg.clone(),
            self.requests.clone(),
        ));
    }

    async fn downloads(&self, ctx: &Ctx) -> Result<()> {
        let mut list: Vec<Info> = self
            .client
            .get(
                "api/v2/torrents/info",
                &[("filter", "downloading".to_owned())],
            )
            .await?;
        if list.is_empty() {
            ctx.reply("nothing is downloading").await?;
            return Ok(());
        }
        // fastest first, then furthest along
        list.sort_by(|a, b| {
            b.dlspeed
                .cmp(&a.dlspeed)
                .then(b.progress.total_cmp(&a.progress))
        });
        let total = list.len();
        let mut lines: Vec<String> = list.iter().take(MAX_LISTED).map(download_line).collect();
        if total > MAX_LISTED {
            lines.push(format!("- … and {} more", total - MAX_LISTED));
        }
        ctx.reply(format!("**downloading ({total})**\n\n{}", lines.join("\n")))
            .await?;
        Ok(())
    }

    /// Add a torrent and remember who asked, to reply when it finishes.
    async fn add_and_track(
        &self,
        ctx: &Ctx,
        source: Source,
        category: Option<String>,
    ) -> Result<()> {
        // start watching before adding, so the torrent is in the baseline unfinished
        self.ensure_watching(&ctx.bot);
        self.client.add(&source, category.as_deref()).await?;
        let hash = source.hash();
        if let Some(hash) = &hash {
            self.requests
                .lock()
                .unwrap()
                .insert(hash.clone(), ctx.clone());
        }
        let _ = ctx.react("⬇️").await;
        let tail = if hash.is_some() {
            ", I'll reply here when it's done"
        } else {
            ""
        };
        ctx.reply(format!("added to qBittorrent{tail}")).await?;
        Ok(())
    }

    async fn torrent(&self, ctx: &Ctx, inv: &Invocation) -> Result<()> {
        let category = inv
            .args
            .str("category")
            .map(str::trim)
            .filter(|c| !c.is_empty())
            .map(str::to_owned);
        if let Some(link) = inv.args.str("link").filter(|l| !l.trim().is_empty()) {
            let source = Source::Link(check_link(link)?);
            return self.add_and_track(ctx, source, category).await;
        }
        // a .torrent uploaded with `!torrent` as its caption
        if let Some(file) = &ctx.file {
            let source = download_torrent(&ctx.bot, file).await?;
            return self.add_and_track(ctx, source, category).await;
        }
        // `!torrent` sent as a reply to a .torrent file
        if let Some(file) = replied_file(ctx).await? {
            let source = download_torrent(&ctx.bot, &file).await?;
            return self.add_and_track(ctx, source, category).await;
        }
        bail!(
            "give me a magnet link, upload the .torrent with `{p}torrent` as its caption, or reply `{p}torrent` to one",
            p = ctx.bot.prefix()
        )
    }
}

/// Largest .torrent file accepted.
const MAX_TORRENT_BYTES: usize = 10 * 1024 * 1024;

/// The file the command message replies to, if it replies to one.
async fn replied_file(ctx: &Ctx) -> Result<Option<FileMessageEventContent>> {
    let message = |ev: matrix_sdk::deserialized_responses::TimelineEvent| {
        ev.raw()
            .deserialize_as_unchecked::<OriginalSyncRoomMessageEvent>()
            .ok()
    };
    let command = message(ctx.room.event(&ctx.event_id, None).await?);
    let target = match command.and_then(|c| c.content.relates_to) {
        Some(Relation::Reply(reply)) => reply.in_reply_to.event_id,
        // in a thread: the message replied to, else the thread's root
        Some(Relation::Thread(thread)) => match thread.in_reply_to {
            Some(r) if !thread.is_falling_back => r.event_id,
            _ => thread.event_id,
        },
        _ => return Ok(None),
    };
    let replied = message(ctx.room.event(&target, None).await?);
    match replied.map(|r| r.content.msgtype) {
        Some(MessageType::File(f)) => Ok(Some(f)),
        Some(_) => bail!("that message is not a file; reply to a .torrent file"),
        None => bail!("couldn't read the message you replied to"),
    }
}

/// The file's name, checked to be a .torrent.
pub fn torrent_name(file: &FileMessageEventContent) -> Result<String> {
    let name = file.filename.clone().unwrap_or_else(|| file.body.clone());
    let mime = file.info.as_ref().and_then(|i| i.mimetype.as_deref());
    if !name.to_ascii_lowercase().ends_with(".torrent") && mime != Some("application/x-bittorrent")
    {
        bail!("{} doesn't look like a .torrent file", code(&name));
    }
    Ok(name)
}

/// Download (and decrypt) a .torrent file from the homeserver.
async fn download_torrent(bot: &Bot, file: &FileMessageEventContent) -> Result<Source> {
    let name = torrent_name(file)?;
    if file
        .info
        .as_ref()
        .and_then(|i| i.size)
        .is_some_and(|s| u64::from(s) > MAX_TORRENT_BYTES as u64)
    {
        bail!("{} is too big for a .torrent file", code(&name));
    }
    let bytes = download_capped(bot.client(), &file.source, MAX_TORRENT_BYTES)
        .await
        .context("downloading the file")?;
    if bytes.first() != Some(&b'd') {
        bail!("{} is not a valid .torrent file", code(&name));
    }
    Ok(Source::File { name, bytes })
}

/// Download a file from the homeserver, giving up once it passes `max`
/// bytes, and decrypt it when it is encrypted. matrix-sdk's own download
/// reads the whole body whatever its size, and the size in the event is only
/// what the sender claims.
async fn download_capped(
    client: &matrix_sdk::Client,
    source: &MediaSource,
    max: usize,
) -> Result<Vec<u8>> {
    let uri = match source {
        MediaSource::Plain(uri) => uri,
        MediaSource::Encrypted(file) => &file.url,
    };
    let (server, media_id) = uri.parts().context("the file has a bad mxc:// URI")?;
    let token = client.access_token().context("not logged in")?;
    let http = reqwest::Client::builder()
        .timeout(Duration::from_secs(120))
        .build()?;
    let homeserver = client.homeserver();
    let authed = homeserver.join(&format!(
        "_matrix/client/v1/media/download/{server}/{media_id}"
    ))?;
    let mut resp = http.get(authed).bearer_auth(&token).send().await?;
    // servers without authenticated media (MSC3916) don't know the endpoint
    if !resp.status().is_success() {
        let status = resp.status();
        let body = resp.text().await.unwrap_or_default();
        if status != StatusCode::METHOD_NOT_ALLOWED && !body.contains("M_UNRECOGNIZED") {
            bail!("the homeserver answered HTTP {status}");
        }
        let legacy = homeserver.join(&format!("_matrix/media/v3/download/{server}/{media_id}"))?;
        resp = http
            .get(legacy)
            .bearer_auth(&token)
            .send()
            .await?
            .error_for_status()
            .context("the homeserver refused the download")?;
    }
    if resp.content_length().is_some_and(|n| n > max as u64) {
        bail!("the file is bigger than {}", human_size(max as u64));
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = resp.chunk().await? {
        if bytes.len() + chunk.len() > max {
            bail!("the file is bigger than {}", human_size(max as u64));
        }
        bytes.extend_from_slice(&chunk);
    }
    match source {
        MediaSource::Plain(_) => Ok(bytes),
        MediaSource::Encrypted(file) => {
            use std::io::Read;
            let mut cursor = std::io::Cursor::new(bytes);
            let mut reader =
                matrix_sdk_crypto::AttachmentDecryptor::new(&mut cursor, (**file).clone().into())
                    .context("the file's encryption info is unusable")?;
            let mut plain = Vec::new();
            reader
                .read_to_end(&mut plain)
                .context("decrypting the file")?;
            Ok(plain)
        }
    }
}

/// Check the config; the plugin needs a `[services.qbittorrent]` table.
fn build(svc: Option<&Service>, cfg: Config) -> Result<Option<Qbittorrent>> {
    let Some(svc) = svc else { return Ok(None) };
    if let Some(bad) = cfg
        .notify_rooms
        .iter()
        .find(|r| !(r.starts_with('!') || r.starts_with('#')) || r.trim().len() < 2)
    {
        bail!("[plugins.qbittorrent] `{bad}` is not a room id (!abc) or alias (#name:server)");
    }
    let login = match (&cfg.username, &cfg.password_file) {
        (Some(user), Some(file)) => {
            let password = std::fs::read_to_string(file)
                .with_context(|| format!("reading {}", file.display()))?;
            Some((user.clone(), password.trim_end().to_owned()))
        }
        (None, None) => None,
        _ => bail!("[plugins.qbittorrent] username and password_file go together"),
    };
    Ok(Some(Qbittorrent {
        client: Arc::new(Client {
            svc: svc.clone(),
            login,
            cookie: Mutex::new(None),
        }),
        cfg,
        requests: Arc::default(),
        watching: Default::default(),
    }))
}

pub fn load(setup: &Setup) -> Result<Option<Arc<dyn Plugin>>> {
    if setup.services.get("qbittorrent").is_none() {
        return Ok(None);
    }
    Ok(build(setup.services.get("qbittorrent"), setup.parse()?)?
        .map(|p| Arc::new(p) as Arc<dyn Plugin>))
}

#[async_trait]
impl Plugin for Qbittorrent {
    fn name(&self) -> &'static str {
        "qbittorrent"
    }

    fn commands(&self) -> Vec<CommandSpec> {
        let mut specs = vec![
            CommandSpec::new("downloads", "List the torrents qBittorrent is downloading")
                .alias("torrents")
                .alias("qbit"),
            CommandSpec::new(
                "torrent",
                "Add a magnet link or .torrent file to qBittorrent; I reply when it's downloaded",
            )
            .alias("magnet")
            // the link comes first so positional words never land in `category`
            .tail(
                Param::string(
                    "link",
                    "magnet:?xt=... or an http(s) link; or upload a .torrent with this as its caption",
                )
                .optional(),
            )
            .param(Param::string("category", "qBittorrent category, e.g. radarr").optional()),
        ];
        if self.cfg.admin_only {
            specs = specs.into_iter().map(CommandSpec::admin_only).collect();
        }
        specs
    }

    async fn on_command(&self, ctx: &Ctx, inv: &Invocation) -> Result<()> {
        match inv.command.as_str() {
            "torrent" => self.torrent(ctx, inv).await,
            _ => self.downloads(ctx).await,
        }
    }

    async fn start(&self, bot: &Bot) -> Result<()> {
        if !self.cfg.notify_rooms.is_empty() {
            self.ensure_watching(bot);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn pending_requests_evict_oldest_and_settle_finished() {
        use std::collections::HashMap;

        use super::{MAX_REQUESTS, Pending, Torrent};
        let mut p: Pending<usize> = Pending::default();
        for i in 0..MAX_REQUESTS {
            p.insert(format!("h{i}"), i);
        }
        p.insert("new".into(), 999);
        assert_eq!(p.by_hash.len(), MAX_REQUESTS);
        assert!(!p.by_hash.contains_key("h0"), "the oldest goes first");
        assert!(p.by_hash.contains_key("h1"));
        let torrents = HashMap::from([
            (
                "h1".to_owned(),
                Torrent {
                    progress: 1.0,
                    ..Torrent::default()
                },
            ),
            (
                "h2".to_owned(),
                Torrent {
                    progress: 0.5,
                    ..Torrent::default()
                },
            ),
        ]);
        let done = p.take_finished(&torrents);
        assert_eq!(done.iter().map(|(v, _)| *v).collect::<Vec<_>>(), [1]);
        assert!(p.by_hash.contains_key("h2"));
        assert_eq!(p.remove("h2"), Some(2));
    }

    #[test]
    fn hostile_torrent_files_are_rejected() {
        // deep nesting used to recurse once per level and overflow the stack
        let mut deep = b"d4:info".to_vec();
        deep.extend(std::iter::repeat_n(b'l', 1_000_000));
        assert_eq!(super::torrent_info_hash(&deep), None);
        let mut closed = b"d4:info".to_vec();
        closed.extend(std::iter::repeat_n(b'l', 100_000));
        closed.extend(std::iter::repeat_n(b'e', 100_000));
        closed.push(b'e');
        assert!(super::torrent_info_hash(&closed).is_some());
        // a length that wraps around used to panic, or loop forever in release
        for key in ["4:info", "1:x"] {
            let mut wrap = format!("d{key}").into_bytes();
            wrap.extend_from_slice(format!("{}:", usize::MAX - 8).as_bytes());
            wrap.push(b'e');
            assert_eq!(super::torrent_info_hash(&wrap), None);
        }
    }

    use serde_json::json;

    use super::*;
    use crate::plugins::arr::tests::service;

    fn data(v: serde_json::Value) -> MainData {
        serde_json::from_value(v).unwrap()
    }

    #[test]
    fn announces_only_new_completions() {
        let mut w = Watch::default();
        // baseline: one done, one downloading; nothing announced
        let first = w.apply(data(json!({"rid": 1, "full_update": true, "torrents": {
            "a": {"name": "Old", "progress": 1.0, "size": 10, "category": "radarr"},
            "b": {"name": "New_Movie", "progress": 0.5, "size": 4_200_000_000u64, "category": "radarr"}
        }})));
        assert!(first.is_empty());
        assert_eq!(w.rid, 1);
        // partial updates: progress only
        assert!(
            w.apply(data(
                json!({"rid": 2, "torrents": {"b": {"progress": 0.9}}})
            ))
            .is_empty()
        );
        let done = w.apply(data(
            json!({"rid": 3, "torrents": {"b": {"progress": 1.0}}}),
        ));
        assert_eq!(done.len(), 1);
        assert_eq!(done[0].0, "b");
        let done: Vec<Torrent> = done.into_iter().map(|(_, t)| t).collect();
        assert_eq!(done[0].name, "New_Movie");
        assert_eq!(
            finished_text(&done[0]),
            "✅ downloaded **New\\_Movie** · 4.2 GB · radarr"
        );
        // staying done is not announced again
        assert!(
            w.apply(data(
                json!({"rid": 4, "torrents": {"b": {"name": "New_Movie"}}})
            ))
            .is_empty()
        );
        // added already complete: not announced; removed: forgotten
        assert!(w.apply(data(json!({"rid": 5, "torrents": {"c": {"name": "Seeded", "progress": 1.0}}, "torrents_removed": ["a"]}))).is_empty());
        assert!(!w.torrents.contains_key("a"));
        // a new one that downloads and finishes is announced
        w.apply(data(
            json!({"rid": 6, "torrents": {"d": {"name": "D", "progress": 0.0}}}),
        ));
        assert_eq!(
            w.apply(data(
                json!({"rid": 7, "torrents": {"d": {"progress": 1.0}}})
            ))
            .len(),
            1
        );
    }

    #[test]
    fn full_update_after_a_restart() {
        let mut w = Watch::default();
        w.apply(data(json!({"rid": 1, "full_update": true, "torrents": {
            "a": {"name": "A", "progress": 0.2}, "b": {"name": "B", "progress": 0.3}
        }})));
        // qBittorrent restarted: a full list where a finished and b is gone
        let done = w.apply(data(json!({"rid": 1, "full_update": true, "torrents": {
            "a": {"name": "A", "progress": 1.0}
        }})));
        assert_eq!(
            done.iter()
                .map(|(_, t)| t.name.as_str())
                .collect::<Vec<_>>(),
            ["A"]
        );
        assert!(!w.torrents.contains_key("b"));
    }

    #[test]
    fn cookies() {
        assert_eq!(
            session_cookie("QBT_SID_8090=abc/def; HttpOnly; SameSite=Lax; path=/").as_deref(),
            Some("QBT_SID_8090=abc/def")
        );
        assert_eq!(
            session_cookie("SID=xyz; path=/").as_deref(),
            Some("SID=xyz")
        );
        assert_eq!(session_cookie("other=1"), None);
        assert_eq!(session_cookie("SID=; path=/"), None);
    }

    #[test]
    fn listing() {
        let t: Info = serde_json::from_value(json!({
            "name": "Some*Show", "progress": 0.456, "size": 1_400_000_000u64,
            "dlspeed": 3_100_000, "eta": 3900, "state": "downloading"
        }))
        .unwrap();
        assert_eq!(
            download_line(&t),
            "- **Some\\*Show** · 45% of 1.4 GB · 3.1 MB/s · 1h 5m left"
        );
        let stalled = Info {
            dlspeed: 0,
            state: "stalledDL".into(),
            ..t
        };
        assert_eq!(
            download_line(&stalled),
            "- **Some\\*Show** · 45% of 1.4 GB · stalledDL"
        );
        assert_eq!(human_eta(45), "45s");
        assert_eq!(human_eta(600), "10m");
        assert_eq!(human_eta(3 * 86400), "3d");
        assert_eq!(human_eta(ETA_INFINITE), "∞");
    }

    #[test]
    fn config_checks() {
        let svc = service("http://127.0.0.1:1", None);
        let cfg = |s: &str| toml::from_str::<Config>(s).unwrap();
        assert!(build(None, Config::default()).unwrap().is_none());
        assert!(
            build(
                Some(&svc),
                cfg("notify_rooms = [\"!abc:meowcloud.net\", \"!abc\", \"#alias:x\"]")
            )
            .is_ok()
        );
        assert!(build(Some(&svc), cfg("notify_rooms = [\"abc\"]")).is_err());
        assert!(build(Some(&svc), cfg("username = \"admin\"")).is_err());
        assert!(toml::from_str::<Config>("typo = 1").is_err());
    }

    #[test]
    fn rooms() {
        // room v12 ids have no server part; people add one anyway
        assert_eq!(
            room_candidates("!g86gyx:meowcloud.net"),
            ["!g86gyx:meowcloud.net", "!g86gyx"]
        );
        assert_eq!(room_candidates("!g86gyx"), ["!g86gyx"]);
        assert_eq!(room_candidates("#room:x"), ["#room:x"]);
    }

    #[test]
    fn magnets() {
        let hex = "79e9b3927f13509fb983c660a028129039ed56e1";
        assert_eq!(
            info_hash(&format!("magnet:?xt=urn:btih:{}&dn=x", hex.to_uppercase())).as_deref(),
            Some(hex)
        );
        // the same hash in base32
        assert_eq!(
            info_hash("magnet:?dn=x&xt=urn:btih:PHU3HET7CNIJ7OMDYZQKAKASSA462VXB").as_deref(),
            Some(hex)
        );
        assert_eq!(info_hash("magnet:?xt=urn:btmh:1220abcd"), None);
        assert_eq!(info_hash("https://x/y.torrent"), None);
        assert!(check_link(&format!(" magnet:?xt=urn:btih:{hex} ")).is_ok());
        assert!(check_link("https://example.com/a.torrent").is_ok());
        assert!(check_link("magnet:?dn=nohash").is_err());
        assert!(check_link("hello").is_err());
    }

    #[test]
    fn torrent_files() {
        // a single file torrent: d 8:announce ... 4:info d ... e e
        let info =
            b"d6:lengthi3e4:name5:a.bin12:piece lengthi16384e6:pieces20:aaaaaaaaaaaaaaaaaaaae";
        let mut file = b"d8:announce17:http://x/announce4:info".to_vec();
        file.extend_from_slice(info);
        file.push(b'e');
        let expected: String = {
            use sha1::{Digest, Sha1};
            Sha1::digest(info)
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect()
        };
        assert_eq!(torrent_info_hash(&file), Some(expected));
        assert_eq!(torrent_info_hash(b"not bencode"), None);
        assert_eq!(torrent_info_hash(b"d3:fooi1ee"), None);
        assert_eq!(torrent_info_hash(b"d4:info"), None);

        let named =
            |name: &str| FileMessageEventContent::plain(name.to_owned(), "mxc://x/y".into());
        assert_eq!(
            torrent_name(&named("Movie.torrent")).unwrap(),
            "Movie.torrent"
        );
        assert!(torrent_name(&named("cat.png")).is_err());

        // captions: a filename plus a different body
        let mut f = named("/torrent --category=radarr");
        assert_eq!(crate::bot::file_caption(&f), None);
        f.filename = Some("Movie.torrent".into());
        assert_eq!(
            crate::bot::file_caption(&f),
            Some("/torrent --category=radarr")
        );
        f.body = "Movie.torrent".into();
        assert_eq!(crate::bot::file_caption(&f), None);
    }

    /// The hash of a real .torrent made by mktorrent, if `MEOW_TORRENT` and
    /// `MEOW_TORRENT_HASH` point at one.
    #[test]
    #[ignore = "set MEOW_TORRENT and MEOW_TORRENT_HASH"]
    fn real_torrent_hash() {
        let data = std::fs::read(std::env::var("MEOW_TORRENT").unwrap()).unwrap();
        assert_eq!(
            torrent_info_hash(&data).unwrap(),
            std::env::var("MEOW_TORRENT_HASH").unwrap()
        );
    }

    #[test]
    fn torrent_command_parses() {
        let p = build(
            Some(&service("http://127.0.0.1:1", None)),
            Config::default(),
        )
        .unwrap()
        .unwrap();
        let cmds = crate::command::Commands::new(p.commands());
        let prefixes = ["!".to_owned()];
        let inv = cmds
            .parse_text("!torrent magnet:?xt=urn:btih:abc&dn=x", &prefixes)
            .unwrap();
        assert_eq!(inv.args.str("link"), Some("magnet:?xt=urn:btih:abc&dn=x"));
        assert_eq!(inv.args.str("category"), None);
        let inv = cmds
            .parse_text(
                "!torrent --category=radarr magnet:?xt=urn:btih:abc",
                &prefixes,
            )
            .unwrap();
        assert_eq!(inv.args.str("category"), Some("radarr"));
        assert_eq!(inv.args.str("link"), Some("magnet:?xt=urn:btih:abc"));
        let inv = cmds
            .parse_text("!torrent --category=radarr", &prefixes)
            .unwrap();
        assert_eq!(inv.args.str("link"), None);
    }

    #[test]
    fn add_answers() {
        assert!(add_outcome("Ok.").is_ok());
        assert!(add_outcome("Fails.").is_err());
        assert!(add_outcome(r#"{"added_torrent_ids":["x"],"failure_count":0,"pending_count":0,"success_count":1}"#).is_ok());
        assert!(
            add_outcome(
                r#"{"added_torrent_ids":[],"failure_count":0,"pending_count":1,"success_count":0}"#
            )
            .is_ok()
        );
        assert!(
            add_outcome(
                r#"{"added_torrent_ids":[],"failure_count":1,"pending_count":0,"success_count":0}"#
            )
            .is_err()
        );
        assert!(
            add_outcome(
                r#"{"added_torrent_ids":[],"failure_count":0,"pending_count":0,"success_count":0}"#
            )
            .is_err()
        );
    }

    /// Needs a throwaway qBittorrent on `QBIT_URL` (with `QBIT_USER` and
    /// `QBIT_PASSWORD` when it wants a login): logs in and reads the state.
    #[tokio::test]
    #[ignore = "needs a running qBittorrent, set QBIT_URL"]
    async fn live_login_and_maindata() {
        let client = Client {
            svc: service(&std::env::var("QBIT_URL").expect("QBIT_URL"), None),
            login: std::env::var("QBIT_USER")
                .ok()
                .map(|u| (u, std::env::var("QBIT_PASSWORD").unwrap_or_default())),
            cookie: Mutex::new(None),
        };
        let data: MainData = client
            .get("api/v2/sync/maindata", &[("rid", "0".into())])
            .await
            .unwrap();
        println!(
            "rid {} full {} torrents {}",
            data.rid,
            data.full_update,
            data.torrents.len()
        );
        assert!(data.full_update);
        let _: Vec<Info> = client
            .get("api/v2/torrents/info", &[("filter", "downloading".into())])
            .await
            .unwrap();
    }
}

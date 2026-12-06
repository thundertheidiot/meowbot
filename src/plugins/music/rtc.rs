//! MatrixRTC signalling: transport discovery, LiveKit token acquisition, the
//! `org.matrix.msc3401.call.member` membership state event that makes
//! Element Call (and friends) show us as a participant, and the media key
//! exchange for calls in encrypted rooms.
//!
//! Mirrors what matrix-js-sdk's `MembershipManager` does for "legacy" (state
//! event based) memberships, which every current MatrixRTC client still
//! parses, and its `RTCEncryptionManager` + `ToDeviceKeyTransport` for keys.
//!
//! E2EE: in an encrypted room Element Call encrypts media per participant.
//! Every member picks a random key, publishes with it, and sends it to each
//! other member's device in an Olm encrypted to-device message
//! (`io.element.call.encryption_keys`); receivers ignore keys that came in
//! the clear. The key goes through LiveKit's HKDF derivation (salt
//! `LKFrameEncryptionKey`) on both ends, so the raw bytes are what we hand
//! the LiveKit key provider (which must be set to HKDF, not its PBKDF2
//! default). We only publish, so we never need anyone
//! else's key, only to give ours to everyone in the call.

use std::{
    collections::{HashMap, HashSet},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, anyhow, bail};
use base64::Engine;
use livekit::{e2ee::key_provider::KeyProvider, prelude::ParticipantIdentity};
use matrix_sdk::{
    Client, Room,
    deserialized_responses::RawAnySyncOrStrippedState,
    ruma::{OwnedDeviceId, OwnedUserId, events::StateEventType, serde::Raw},
};
use matrix_sdk_crypto::CollectStrategy;
use rand::RngCore;
use serde_json::{Value, json};
use tracing::{debug, info, warn};

pub const CALL_MEMBER_EVENT: &str = "org.matrix.msc3401.call.member";
/// The to-device event carrying a media key to members with state event
/// memberships.
pub const ENCRYPTION_KEYS_EVENT: &str = "io.element.call.encryption_keys";
/// The room-wide call. Element Call sends `call_id: ""` in state events but
/// uses `m.call#ROOM` as the slot id everywhere else.
pub const SLOT_ID: &str = "m.call#ROOM";
/// How long a membership is valid for, from its `created_ts`. Refreshed
/// before it runs out.
pub const MEMBERSHIP_EXPIRES: Duration = Duration::from_secs(4 * 60 * 60);
/// Media key ring size of our LiveKit key provider; our key index cycles
/// through it. Receivers keep 256 keys per member, so any index is fine.
pub const KEY_RING_SIZE: i32 = 16;
/// Wait this long after sending a new key before encrypting with it, so it
/// reaches everyone first (Element Call's `useKeyDelay`).
const USE_KEY_DELAY: Duration = Duration::from_secs(1);

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

/// A LiveKit transport as advertised by a homeserver or another member.
#[derive(Debug, Clone)]
pub struct Transport {
    /// SFU websocket URL. Present => tokens come from the homeserver
    /// (`/rtc/livekit/get_token`, MSC4195 current).
    pub url: Option<String>,
    /// lk-jwt-service base URL. Present => tokens come straight from the
    /// JWT service with an OpenID token (MSC4195 legacy).
    pub livekit_service_url: Option<String>,
    pub server_name: Option<String>,
}

impl Transport {
    fn from_json(v: &Value) -> Option<Self> {
        let ty = v.get("type")?.as_str()?;
        if ty != "m.livekit" && ty != "livekit" {
            return None;
        }
        let s = |k: &str| v.get(k).and_then(Value::as_str).map(str::to_owned);
        let t = Transport {
            url: s("url"),
            livekit_service_url: s("livekit_service_url"),
            server_name: s("server_name"),
        };
        (t.url.is_some() || t.livekit_service_url.is_some()).then_some(t)
    }

    /// How we advertise it in our own membership. Legacy state events always
    /// use the `livekit` type (see matrix-js-sdk `makeMyMembership`).
    fn to_foci_json(&self, room: &Room) -> Value {
        let mut o = json!({ "type": "livekit" });
        if let Some(u) = &self.url {
            o["url"] = json!(u);
        }
        if let Some(sn) = &self.server_name {
            o["server_name"] = json!(sn);
        }
        if let Some(svc) = &self.livekit_service_url {
            o["livekit_service_url"] = json!(svc);
            o["livekit_alias"] = json!(room.room_id());
        }
        o
    }
}

pub struct LiveKitCredentials {
    pub sfu_url: String,
    pub jwt: String,
    pub transport: Transport,
}

/// One device in the room's call, from its membership state event.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Member {
    pub user_id: OwnedUserId,
    pub device_id: OwnedDeviceId,
    /// When this membership started; a rejoin gets a new one and needs
    /// the key again.
    pub created_ts: u64,
}

impl Member {
    fn parse(ev: &Value, now: u64) -> Option<Self> {
        let content = ev.get("content")?;
        // `{}` is a left membership
        let device_id = content.get("device_id")?.as_str()?;
        let user_id = ev.get("sender")?.as_str()?;
        let origin_ts = ev.get("origin_server_ts").and_then(Value::as_u64)?;
        let created_ts = content
            .get("created_ts")
            .and_then(Value::as_u64)
            .unwrap_or(origin_ts);
        // memberships go stale when their client vanishes without leaving
        let expires_at = match content.get("expires_ts").and_then(Value::as_u64) {
            Some(ts) => ts,
            None => created_ts + content.get("expires").and_then(Value::as_u64)?,
        };
        if expires_at <= now {
            return None;
        }
        Some(Self {
            user_id: user_id.try_into().ok()?,
            device_id: device_id.into(),
            created_ts,
        })
    }
}

/// The devices currently in the room's call, from the local state store
/// (kept current by the bot's sync), ourselves excluded.
pub async fn call_members(room: &Room, me: &Client) -> Result<Vec<Member>> {
    let (my_user, my_device) = (me.user_id(), me.device_id());
    let now = now_ms();
    let mut out = Vec::new();
    for raw in room
        .get_state_events(StateEventType::from(CALL_MEMBER_EVENT))
        .await?
    {
        let RawAnySyncOrStrippedState::Sync(raw) = raw else {
            continue;
        };
        let Ok(ev) = serde_json::from_str::<Value>(raw.json().get()) else {
            continue;
        };
        let Some(m) = Member::parse(&ev, now) else {
            continue;
        };
        if Some(&*m.user_id) == my_user && Some(&*m.device_id) == my_device {
            continue;
        }
        out.push(m);
    }
    Ok(out)
}

pub struct Rtc {
    client: Client,
    http: reqwest::Client,
    hs: String,
    token: String,
    /// `created_ts` and `expires` of our current membership, once joined.
    membership: Option<(u64, u64)>,
}

impl Rtc {
    pub fn new(client: Client) -> Result<Self> {
        let hs = client
            .homeserver()
            .to_string()
            .trim_end_matches('/')
            .to_owned();
        let token = client.access_token().context("not logged in")?;
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(30))
            .user_agent(concat!("meowbot/", env!("CARGO_PKG_VERSION")))
            .build()?;
        Ok(Self {
            client,
            http,
            hs,
            token,
            membership: None,
        })
    }

    /// `user:device`: our `membershipID`, the member id legacy state event
    /// memberships use, and the LiveKit identity on `livekit_service_url`
    /// transports.
    pub fn member_id(&self) -> String {
        member_id(&self.client)
    }

    /// Log our LiveKit identity next to what receivers will file our key
    /// under, warning when it matches none of them.
    pub fn check_identity(&self, transport: &Transport, identity: &str) {
        let user = self
            .client
            .user_id()
            .map(|u| u.as_str())
            .unwrap_or_default();
        let member = self.member_id();
        let hashed = expected_hashed_identity(user, &member);
        let mut expected = Vec::new();
        if transport.url.is_some() {
            expected.push(hashed.clone());
        }
        if transport.livekit_service_url.is_some() {
            expected.push(member.clone());
        }
        if expected.iter().any(|e| e == identity) {
            info!(
                identity,
                ?expected,
                "LiveKit identity matches what call members expect"
            );
        } else {
            warn!(
                identity, ?expected, hashed, legacy = %member,
                "LiveKit identity differs from what call members will file our media key under; they won't be able to decrypt us"
            );
        }
    }

    async fn get_json(&self, url: &str) -> Result<Value> {
        let r = self.http.get(url).bearer_auth(&self.token).send().await?;
        let status = r.status();
        let body: Value = r.json().await.unwrap_or(Value::Null);
        if !status.is_success() {
            bail!("GET {url} -> {status}: {body}");
        }
        Ok(body)
    }

    async fn post_json(&self, url: &str, body: &Value, auth: bool) -> Result<Value> {
        let mut req = self.http.post(url).json(body);
        if auth {
            req = req.bearer_auth(&self.token);
        }
        let r = req.send().await?;
        let status = r.status();
        let resp: Value = r.json().await.unwrap_or(Value::Null);
        if !status.is_success() {
            bail!("POST {url} -> {status}: {resp}");
        }
        Ok(resp)
    }

    /// Find LiveKit transports, most preferred first:
    /// 1. the homeserver's `/rtc/transports` (stable, then unstable),
    /// 2. `.well-known/matrix/client` `org.matrix.msc4143.rtc_foci`,
    /// 3. whatever the members already in the call are using.
    pub async fn discover_transports(&self, room: &Room) -> Result<Vec<Transport>> {
        let mut out = Vec::new();

        for path in [
            "/_matrix/client/v1/rtc/transports",
            "/_matrix/client/unstable/org.matrix.msc4143/rtc/transports",
        ] {
            match self.get_json(&format!("{}{path}", self.hs)).await {
                Ok(v) => {
                    let list = v.get("rtc_transports").or_else(|| v.get("transports"));
                    out.extend(
                        list.and_then(Value::as_array)
                            .into_iter()
                            .flatten()
                            .filter_map(Transport::from_json),
                    );
                    if !out.is_empty() {
                        debug!("transports from {path}: {out:?}");
                        break;
                    }
                }
                Err(e) => debug!("{e:#}"),
            }
        }

        if out.is_empty() {
            let server = self
                .client
                .user_id()
                .context("not logged in")?
                .server_name();
            let wk = self
                .http
                .get(format!("https://{server}/.well-known/matrix/client"))
                .send()
                .await
                .ok();
            if let Some(wk) = wk
                && let Ok(v) = wk.json::<Value>().await
            {
                out.extend(
                    v.get("org.matrix.msc4143.rtc_foci")
                        .and_then(Value::as_array)
                        .into_iter()
                        .flatten()
                        .filter_map(Transport::from_json),
                );
                if !out.is_empty() {
                    debug!("transports from .well-known: {out:?}");
                }
            }
        }

        if out.is_empty() {
            for raw in room
                .get_state_events(StateEventType::from(CALL_MEMBER_EVENT))
                .await?
            {
                let RawAnySyncOrStrippedState::Sync(raw) = raw else {
                    continue;
                };
                let Ok(ev) = serde_json::from_str::<Value>(raw.json().get()) else {
                    continue;
                };
                out.extend(
                    ev["content"]["foci_preferred"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter_map(Transport::from_json),
                );
            }
            if !out.is_empty() {
                debug!("transports from existing call members: {out:?}");
            }
        }

        if out.is_empty() {
            bail!(
                "no LiveKit transport found (the homeserver has no MatrixRTC backend and nobody is in a call)"
            );
        }
        Ok(out)
    }

    /// Get a LiveKit JWT for the room's call, trying each transport in turn.
    pub async fn get_credentials(
        &self,
        room: &Room,
        transports: &[Transport],
    ) -> Result<LiveKitCredentials> {
        let mut last_err = anyhow!("no transports");
        for t in transports {
            if let Some(sfu_url) = &t.url {
                match self.token_via_homeserver(room, t, sfu_url).await {
                    Ok(jwt) => {
                        return Ok(LiveKitCredentials {
                            sfu_url: sfu_url.clone(),
                            jwt,
                            transport: t.clone(),
                        });
                    }
                    Err(e) => {
                        warn!("homeserver get_token failed: {e:#}");
                        last_err = e;
                    }
                }
            }
            if let Some(svc) = &t.livekit_service_url {
                match self.token_via_jwt_service(room, svc).await {
                    Ok((sfu_url, jwt)) => {
                        // advertise it as a pure legacy transport, since
                        // that's how we actually got our identity
                        let transport = Transport {
                            url: None,
                            server_name: None,
                            ..t.clone()
                        };
                        return Ok(LiveKitCredentials {
                            sfu_url,
                            jwt,
                            transport,
                        });
                    }
                    Err(e) => {
                        warn!("lk-jwt-service failed: {e:#}");
                        last_err = e;
                    }
                }
            }
        }
        Err(last_err)
    }

    /// Current MSC4195 flow: ask our own homeserver, which forwards to its
    /// lk-jwt-service app service (or relays over federation).
    async fn token_via_homeserver(
        &self,
        room: &Room,
        t: &Transport,
        sfu_url: &str,
    ) -> Result<String> {
        let mut body = json!({
            "url": sfu_url,
            "room_id": room.room_id(),
            "slot_id": SLOT_ID,
            "member_id": self.member_id(),
        });
        if let Some(sn) = &t.server_name {
            body["server_name"] = json!(sn);
        }
        let mut last = anyhow!("unreachable");
        for path in [
            "/_matrix/client/v1/rtc/livekit/get_token",
            "/_matrix/client/unstable/io.element.msc4195/rtc/livekit/get_token",
        ] {
            match self
                .post_json(&format!("{}{path}", self.hs), &body, true)
                .await
            {
                Ok(v) => {
                    return v["jwt"]
                        .as_str()
                        .map(str::to_owned)
                        .context("no jwt in response");
                }
                Err(e) => last = e,
            }
        }
        Err(last)
    }

    /// Legacy flow: OpenID token from the homeserver, handed to lk-jwt-service.
    async fn token_via_jwt_service(&self, room: &Room, svc: &str) -> Result<(String, String)> {
        let user = self.client.user_id().context("not logged in")?;
        let device = self.client.device_id().context("not logged in")?;
        let openid = self
            .post_json(
                &format!(
                    "{}/_matrix/client/v3/user/{}/openid/request_token",
                    self.hs, user
                ),
                &json!({}),
                true,
            )
            .await?;
        let svc = svc.trim_end_matches('/');

        // `/sfu/get` first: it's the only endpoint that gives us the plain
        // `user:device` identity, which is what receivers file our media key
        // under for a `livekit_service_url` transport. `/get_token` hashes
        // the identity (fine for subscribers, but nobody would decrypt us),
        // so it's only a fallback for services without `/sfu/get`.
        let attempts = [
            (
                format!("{svc}/sfu/get"),
                json!({ "room": room.room_id(), "openid_token": openid, "device_id": device }),
            ),
            (
                format!("{svc}/get_token"),
                json!({
                    "room_id": room.room_id(),
                    "slot_id": SLOT_ID,
                    "openid_token": openid,
                    "member": {
                        "id": self.member_id(),
                        "claimed_user_id": user,
                        "claimed_device_id": device,
                    },
                }),
            ),
        ];
        let mut last = anyhow!("unreachable");
        for (url, body) in attempts {
            match self.post_json(&url, &body, false).await {
                Ok(v) => {
                    let sfu = v["url"].as_str().context("no url in response")?.to_owned();
                    let jwt = v["jwt"].as_str().context("no jwt in response")?.to_owned();
                    return Ok((sfu, jwt));
                }
                Err(e) => last = e,
            }
        }
        Err(last)
    }

    /// Announce ourselves in the call.
    pub async fn join_call(&mut self, room: &Room, transport: &Transport) -> Result<()> {
        let created_ts = now_ms();
        let expires = MEMBERSHIP_EXPIRES.as_millis() as u64;
        self.send_membership(room, transport, created_ts, expires)
            .await?;
        self.membership = Some((created_ts, expires));
        info!(room = %room.room_id(), "joined the call");
        Ok(())
    }

    /// Whether the membership runs out within `margin`.
    pub fn membership_expiring(&self, margin: Duration) -> bool {
        self.membership.is_some_and(|(created, expires)| {
            (created + expires).saturating_sub(now_ms()) < margin.as_millis() as u64
        })
    }

    /// Push our membership's expiry out by another [`MEMBERSHIP_EXPIRES`],
    /// keeping `created_ts` so that others don't see it as a rejoin.
    pub async fn refresh_membership(&mut self, room: &Room, transport: &Transport) -> Result<()> {
        let (created_ts, _) = self.membership.context("not in the call")?;
        let expires = now_ms().saturating_sub(created_ts) + MEMBERSHIP_EXPIRES.as_millis() as u64;
        self.send_membership(room, transport, created_ts, expires)
            .await?;
        self.membership = Some((created_ts, expires));
        debug!(room = %room.room_id(), "refreshed call membership");
        Ok(())
    }

    async fn send_membership(
        &self,
        room: &Room,
        transport: &Transport,
        created_ts: u64,
        expires: u64,
    ) -> Result<()> {
        let content = json!({
            "application": "m.call",
            "call_id": "",
            "scope": "m.room",
            "device_id": self.client.device_id().context("not logged in")?,
            "membershipID": self.member_id(),
            "expires": expires,
            "created_ts": created_ts,
            "m.call.intent": "audio",
            "focus_active": { "type": "livekit", "focus_selection": "multi_sfu" },
            "foci_preferred": [transport.to_foci_json(room)],
        });
        room.send_state_event_raw(CALL_MEMBER_EVENT, &state_key(&self.client, room), content)
            .await
            .context("sending call membership")?;
        Ok(())
    }

    pub async fn leave_call(&mut self, room: &Room) -> Result<()> {
        leave_call(&self.client, room).await?;
        self.membership = None;
        info!(room = %room.room_id(), "left the call");
        Ok(())
    }
}

fn member_id(client: &Client) -> String {
    format!(
        "{}:{}",
        client.user_id().map(|u| u.as_str()).unwrap_or_default(),
        client.device_id().map(|d| d.as_str()).unwrap_or_default()
    )
}

/// Our membership's state key: `_@user:server_DEVICE_m.call`. Rooms with
/// MSC3757/MSC3779 owned state use it without the leading underscore.
fn state_key(client: &Client, room: &Room) -> String {
    let key = format!(
        "{}_{}_m.call",
        client.user_id().map(|u| u.as_str()).unwrap_or_default(),
        client.device_id().map(|d| d.as_str()).unwrap_or_default()
    );
    let version = room.version().map(|v| v.to_string()).unwrap_or_default();
    if version.starts_with("org.matrix.msc3757") || version.starts_with("org.matrix.msc3779") {
        key
    } else {
        format!("_{key}")
    }
}

/// An empty membership content means "left".
pub async fn leave_call(client: &Client, room: &Room) -> Result<()> {
    room.send_state_event_raw(CALL_MEMBER_EVENT, &state_key(client, room), json!({}))
        .await?;
    Ok(())
}

/// Whether the store still shows us in the room's call, e.g. after a crash.
pub async fn has_stale_membership(client: &Client, room: &Room) -> bool {
    let Ok(Some(RawAnySyncOrStrippedState::Sync(raw))) = room
        .get_state_event(
            StateEventType::from(CALL_MEMBER_EVENT),
            &state_key(client, room),
        )
        .await
    else {
        return false;
    };
    serde_json::from_str::<Value>(raw.json().get())
        .ok()
        .and_then(|ev| ev.get("content")?.as_object().map(|c| !c.is_empty()))
        .unwrap_or(false)
}

/// Our media key for an E2EE call and who has it.
pub struct KeyShare {
    client: Client,
    room: Room,
    provider: KeyProvider,
    identity: ParticipantIdentity,
    key: Vec<u8>,
    index: i32,
    /// Members that have the current key.
    shared: HashSet<Member>,
    /// When a send to a device last failed, to not retry it every tick.
    failed: HashMap<(OwnedUserId, OwnedDeviceId), tokio::time::Instant>,
}

impl KeyShare {
    /// Pick our first key and give it to the key provider for `identity`,
    /// our LiveKit identity. Do this before publishing.
    pub fn new(
        client: Client,
        room: Room,
        provider: KeyProvider,
        identity: ParticipantIdentity,
    ) -> Self {
        let key = new_key();
        provider.set_key(&identity, 0, key.clone());
        Self {
            client,
            room,
            provider,
            identity,
            key,
            index: 0,
            shared: HashSet::new(),
            failed: HashMap::new(),
        }
    }

    /// Bring key distribution in line with who is in the call: when someone
    /// left, switch to a new key everyone remaining gets (so leavers can't
    /// keep listening); otherwise send the current key to members that
    /// don't have it yet.
    pub async fn update(&mut self, members: &[Member], lk_room: &livekit::Room) {
        let current: HashSet<&Member> = members.iter().collect();
        let left = self.shared.iter().any(|m| !current.contains(m));
        if left {
            self.index = (self.index + 1) % KEY_RING_SIZE;
            self.key = new_key();
            self.provider
                .set_key(&self.identity, self.index, self.key.clone());
            self.shared.clear();
            self.failed.clear();
            info!(room = %self.room.room_id(), index = self.index, "a member left, rotating the media key");
            self.send(members).await;
            tokio::time::sleep(USE_KEY_DELAY).await;
            for ((identity, _), cryptor) in lk_room.e2ee_manager().frame_cryptors() {
                if identity == self.identity {
                    cryptor.set_key_index(self.index);
                }
            }
            return;
        }
        let missing: Vec<Member> = members
            .iter()
            .filter(|m| !self.shared.contains(*m))
            .filter(|m| {
                self.failed
                    .get(&(m.user_id.clone(), m.device_id.clone()))
                    .is_none_or(|t| t.elapsed() > Duration::from_secs(30))
            })
            .cloned()
            .collect();
        if !missing.is_empty() {
            self.send(&missing).await;
        }
    }

    async fn send(&mut self, to: &[Member]) {
        let encryption = self.client.encryption();
        let mut devices = Vec::new();
        for m in to {
            let mut device = encryption
                .get_device(&m.user_id, &m.device_id)
                .await
                .ok()
                .flatten();
            if device.is_none() {
                // a device we haven't seen yet: ask the server for the user's keys
                let _ = encryption.get_user_devices(&m.user_id).await;
                device = encryption
                    .get_device(&m.user_id, &m.device_id)
                    .await
                    .ok()
                    .flatten();
            }
            match device {
                Some(d) => devices.push((m, d)),
                None => {
                    warn!(user = %m.user_id, device = %m.device_id, "no keys for call member's device, can't send it the media key");
                    self.failed.insert(
                        (m.user_id.clone(), m.device_id.clone()),
                        tokio::time::Instant::now(),
                    );
                }
            }
        }
        if devices.is_empty() {
            return;
        }

        let key_b64 = base64::engine::general_purpose::STANDARD.encode(&self.key);
        let media_key = json!({ "index": self.index, "key": key_b64 });
        let member_id = member_id(&self.client);
        let content = json!({
            "room_id": self.room.room_id(),
            "member_id": member_id,
            "media_key": media_key,
            // deprecated duplicates still read by older clients
            "keys": media_key,
            "member": {
                "claimed_device_id": self.client.device_id(),
                "id": member_id,
            },
            "session": { "application": "m.call", "call_id": "", "scope": "m.room" },
            "sent_ts": now_ms(),
        });
        let content = match serde_json::value::to_raw_value(&content) {
            Ok(c) => Raw::from_json(c),
            Err(e) => {
                warn!("serializing media key: {e}");
                return;
            }
        };
        let recipients = devices.iter().map(|(_, d)| d).collect();
        let failures = match encryption
            .encrypt_and_send_raw_to_device(
                recipients,
                ENCRYPTION_KEYS_EVENT,
                content,
                CollectStrategy::AllDevices,
            )
            .await
        {
            Ok(f) => f,
            Err(e) => {
                warn!(room = %self.room.room_id(), "sending media key failed: {e}");
                let now = tokio::time::Instant::now();
                for (m, _) in &devices {
                    self.failed
                        .insert((m.user_id.clone(), m.device_id.clone()), now);
                }
                return;
            }
        };
        for (m, _) in devices {
            let id = (m.user_id.clone(), m.device_id.clone());
            if failures.contains(&id) {
                warn!(user = %m.user_id, device = %m.device_id, "couldn't encrypt the media key for call member");
                self.failed.insert(id, tokio::time::Instant::now());
            } else {
                info!(user = %m.user_id, device = %m.device_id, index = self.index, "sent media key");
                self.failed.remove(&id);
                self.shared.insert(m.clone());
            }
        }
    }
}

/// The LiveKit identity current matrix-js-sdk clients expect for a member
/// whose transport has a `url` (MSC4195): unpadded base64 of
/// sha256(`["@user:server", member_id]`). Receivers file our media key under
/// this; if the SFU gave us anything else they can't decrypt us.
pub fn expected_hashed_identity(user_id: &str, member_id: &str) -> String {
    use sha2::{Digest, Sha256};
    let json = serde_json::to_vec(&[user_id, member_id]).unwrap_or_default();
    base64::engine::general_purpose::STANDARD_NO_PAD.encode(Sha256::digest(json))
}

fn new_key() -> Vec<u8> {
    let mut key = vec![0u8; 32];
    rand::rng().fill_bytes(&mut key);
    key
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn membership_parsing() {
        let now = 1_000_000;
        let ev = json!({
            "sender": "@a:x", "origin_server_ts": now - 10,
            "content": { "device_id": "DEV", "created_ts": now - 100, "expires": 1000 },
        });
        let m = Member::parse(&ev, now).unwrap();
        assert_eq!(m.device_id.as_str(), "DEV");
        assert_eq!(m.created_ts, now - 100);

        let expired = json!({
            "sender": "@a:x", "origin_server_ts": now - 2000,
            "content": { "device_id": "DEV", "expires": 1000 },
        });
        assert!(Member::parse(&expired, now).is_none());

        let left = json!({ "sender": "@a:x", "origin_server_ts": now, "content": {} });
        assert!(Member::parse(&left, now).is_none());
    }
}

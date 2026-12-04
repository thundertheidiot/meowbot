//! Dev tool for end to end checks of meowbot against the local test homeserver.
//!
//! Logs in as @tester:localhost (session and store under dev/data), then:
//!   tester send <room_id> <text> [extra_json] [wait_secs]
//!                                              send an m.room.message (encrypted in encrypted rooms; extra_json
//!                                              may be "" to skip), then print every reply from @meowbot:localhost
//!                                              for wait_secs (default 30)
//!   tester state <room_id>                      print the MSC4391 command_description state events

use std::{fs, path::PathBuf, time::Duration};

use anyhow::{Context, Result, bail};
use matrix_sdk::{
    Client, Room,
    authentication::matrix::MatrixSession,
    config::SyncSettings,
    ruma::{
        OwnedRoomId,
        api::client::state::get_state_events,
        events::room::message::{MessageType, OriginalSyncRoomMessageEvent},
    },
};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

const HOMESERVER: &str = "http://127.0.0.1:6167";
const USER: &str = "tester";
const PASSWORD: &str = "tester";
/// Whose replies to print; override with $MEOWBOT_USER (e.g. @meowtoken:localhost).
fn bot_user() -> String {
    std::env::var("MEOWBOT_USER").unwrap_or_else(|_| "@meowbot:localhost".to_owned())
}
const LISTEN_SECS: u64 = 30;
const DESCRIPTION_EVENT: &str = "org.matrix.msc4391.command_description";

#[derive(Serialize, Deserialize)]
struct SavedSession {
    session: MatrixSession,
}

fn data_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("dev/data")
}

/// Build a client for @tester, logging in once and reusing the saved device afterwards.
async fn connect() -> Result<Client> {
    let dir = data_dir();
    fs::create_dir_all(&dir)?;
    let session_path = dir.join("tester-session.json");
    let store = dir.join("tester-store");

    let saved: Option<SavedSession> = match fs::read_to_string(&session_path) {
        Ok(text) => Some(serde_json::from_str(&text).context("parsing tester-session.json")?),
        Err(_) => None,
    };
    if saved.is_none() && store.exists() {
        // a store without its session belongs to a device we cannot log back into
        fs::remove_dir_all(&store)?;
    }

    let client = Client::builder()
        .homeserver_url(HOMESERVER)
        .sqlite_store(&store, None)
        .build()
        .await
        .context("building client")?;

    match saved {
        Some(saved) => {
            client.restore_session(saved.session).await?;
            eprintln!("tester: restored session {:?}", client.device_id());
        }
        None => {
            let resp = client
                .matrix_auth()
                .login_username(USER, PASSWORD)
                .initial_device_display_name("meowbot e2e tester")
                .send()
                .await
                .context("logging in as tester")?;
            eprintln!("tester: logged in, device {}", resp.device_id);
            let session = client
                .matrix_auth()
                .session()
                .context("no session after login")?;
            fs::write(
                &session_path,
                serde_json::to_string_pretty(&SavedSession { session })?,
            )?;
        }
    }
    Ok(client)
}

fn parse_room(arg: Option<&String>) -> Result<OwnedRoomId> {
    let arg = arg.context("missing room_id")?;
    Ok(OwnedRoomId::try_from(arg.as_str())?)
}

async fn send(client: &Client, args: &[String]) -> Result<()> {
    let room_id = parse_room(args.first())?;
    let text = args.get(1).context("missing text")?;
    let mut content = json!({ "msgtype": "m.text", "body": text });
    if let Some(extra) = args.get(2).filter(|s| !s.is_empty()) {
        let extra: Value = serde_json::from_str(extra).context("extra_json is not JSON")?;
        let Value::Object(extra): Value = extra else {
            bail!("extra_json must be a JSON object");
        };
        merge(&mut content, extra);
    }

    // sync first: a fresh tester store (after dev/reset.sh) doesn't know its rooms yet
    client.sync_once(SyncSettings::default()).await?;
    let room = client
        .get_room(&room_id)
        .with_context(|| format!("not joined to {room_id}"))?;

    // print replies from the bot in this room; registered before sending so none is missed
    let target = room_id.clone();
    let bot = bot_user();
    client.add_event_handler(move |ev: OriginalSyncRoomMessageEvent, room: Room| {
        let target = target.clone();
        let bot = bot.clone();
        async move {
            if ev.sender.as_str() != bot || room.room_id() != target {
                return;
            }
            let body = match &ev.content.msgtype {
                MessageType::Text(t) => t.body.clone(),
                other => format!("<{} message> {}", other.msgtype(), other.body()),
            };
            println!("reply {} from {}: {}", ev.event_id, ev.sender, body);
        }
    });

    let sent = room.send_raw("m.room.message", content).await?;
    println!("sent {}", sent.response.event_id);

    // Sync until the listen window ends; Elapsed means the window is over.
    let wait = args
        .get(3)
        .map(|s| s.parse::<u64>())
        .transpose()?
        .unwrap_or(LISTEN_SECS);
    let _ = tokio::time::timeout(
        Duration::from_secs(wait),
        client.sync(SyncSettings::default()),
    )
    .await;
    println!("listened {wait}s, done");
    Ok(())
}

fn merge(content: &mut Value, extra: Map<String, Value>) {
    if let Value::Object(map) = content {
        for (k, v) in extra {
            map.insert(k, v);
        }
    }
}

async fn state(client: &Client, args: &[String]) -> Result<()> {
    let room_id = parse_room(args.first())?;
    client.sync_once(SyncSettings::default()).await?;
    let events = client
        .send(get_state_events::v3::Request::new(room_id))
        .await?
        .room_state;
    let mut n = 0;
    for raw in events {
        let ev: Value = serde_json::from_str(raw.json().get())?;
        if ev["type"] != DESCRIPTION_EVENT {
            continue;
        }
        n += 1;
        println!(
            "state_key={} sender={} content={}",
            ev["state_key"].as_str().unwrap_or("?"),
            ev["sender"].as_str().unwrap_or("?"),
            ev["content"]
        );
    }
    println!("{n} command_description events");
    Ok(())
}

#[tokio::main]
async fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let client = connect().await?;
    match args.first().map(String::as_str) {
        Some("send") => send(&client, &args[1..]).await,
        Some("state") => state(&client, &args[1..]).await,
        _ => bail!("usage: tester send <room_id> <text> [extra_json] | tester state <room_id>"),
    }
}

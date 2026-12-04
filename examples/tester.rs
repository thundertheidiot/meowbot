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
        events::{
            OriginalStateEvent, StaticEventContent,
            room::message::{MessageType, OriginalSyncRoomMessageEvent},
        },
    },
};
use meowbot::command::CommandDescriptionEventContent;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

const HOMESERVER: &str = "http://127.0.0.1:6167";
const USER: &str = "tester";
const PASSWORD: &str = "tester";
/// Whose replies to print; override with $MEOWBOT_USER (e.g. @meowtoken:localhost).
fn bot_user() -> String {
    std::env::var("MEOWBOT_USER").unwrap_or_else(|_| "@meowbot:localhost".to_owned())
}
const LISTEN_SECS: u64 = 30;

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
    let mut content = Map::from_iter([
        ("msgtype".to_owned(), Value::from("m.text")),
        ("body".to_owned(), Value::from(text.as_str())),
    ]);
    if let Some(extra) = args.get(2).filter(|s| !s.is_empty()) {
        let extra: Map<String, Value> =
            serde_json::from_str(extra).context("extra_json must be a JSON object")?;
        content.extend(extra);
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

    let sent = room
        .send_raw("m.room.message", Value::Object(content))
        .await?;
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

async fn state(client: &Client, args: &[String]) -> Result<()> {
    let room_id = parse_room(args.first())?;
    client.sync_once(SyncSettings::default()).await?;
    // from the server, not the local store, so this shows what clients see
    let events: Vec<_> = client
        .send(get_state_events::v3::Request::new(room_id))
        .await?
        .room_state
        .into_iter()
        .filter(|raw| {
            raw.get_field::<String>("type").ok().flatten().as_deref()
                == Some(CommandDescriptionEventContent::TYPE)
        })
        .collect();
    let total = events.len();
    let descriptions: Vec<_> = events
        .iter()
        .filter_map(|raw| {
            raw.deserialize_as_unchecked::<OriginalStateEvent<CommandDescriptionEventContent>>()
                .ok()
        })
        .collect();
    for ev in &descriptions {
        println!(
            "state_key={} sender={} content={}",
            ev.state_key,
            ev.sender,
            serde_json::to_string(&ev.content)?
        );
    }
    println!(
        "{} command_description events, {} blank",
        descriptions.len(),
        total - descriptions.len()
    );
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

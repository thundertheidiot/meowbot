//! `!yt <url>`: sends a link to MeTube (the yt-dlp web UI) to download as audio
//! (or video with `--video`). With `notify_on_finish`, it then watches MeTube's
//! history and replies in the thread when the download finishes or fails.
//!
//! MeTube API used (2026.11.24): `POST /add` with a JSON body, answering
//! `{"status": "ok"|"error", "msg": ...}`; `GET /history` answering
//! `{"queue": [...], "pending": [...], "done": [...]}` where each entry has
//! `url`, `title`, `status` ("finished" or "error"), `msg` and `timestamp`.

use std::{collections::HashSet, sync::Arc, time::Duration};

use anyhow::{Context as _, Result, anyhow, bail};
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use tokio::time::Instant;
use tracing::warn;
use url::Url;

use crate::{
    command::{CommandSpec, Invocation, Param},
    markdown::{code, escape},
    plugin::{Ctx, Plugin, Setup},
    services::Service,
};

/// Audio formats MeTube accepts with `download_type: "audio"` (format_catalog.py).
pub const AUDIO_FORMATS: &[&str] = &["auto", "m4a", "mp3", "opus", "wav", "flac"];

/// How often `/history` is polled after a download was queued.
const POLL_INTERVAL: Duration = Duration::from_secs(10);
/// Longest error text put into a reply.
const MAX_MSG_CHARS: usize = 500;

const REACT_PENDING: &str = "⏳";
const REACT_OK: &str = "✅";
const REACT_ERR: &str = "❌";

/// `[plugins.metube]`
#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    /// Format used for audio downloads when `!yt` gets no `format`.
    pub audio_format: String,
    /// Watch the history and reply when each download finishes.
    pub notify_on_finish: bool,
    /// Stop watching after this many minutes.
    pub finish_timeout_mins: u64,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            audio_format: "mp3".to_owned(),
            notify_on_finish: true,
            finish_timeout_mins: 60,
        }
    }
}

/// One download as asked for, before it becomes an `/add` body.
#[derive(Debug, Clone, PartialEq)]
pub struct Request {
    pub url: String,
    pub audio: bool,
    /// Audio format; ignored (MeTube wants `any`) for video.
    pub format: String,
    pub chapters: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum DownloadType {
    Audio,
    Video,
}

/// The JSON body of `POST /add`.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct AddBody<'a> {
    pub url: &'a str,
    pub download_type: DownloadType,
    pub quality: &'static str,
    pub format: &'a str,
    pub auto_start: bool,
    pub split_by_chapters: bool,
}

impl<'a> From<&'a Request> for AddBody<'a> {
    fn from(req: &'a Request) -> Self {
        Self {
            url: &req.url,
            download_type: if req.audio {
                DownloadType::Audio
            } else {
                DownloadType::Video
            },
            quality: "best",
            format: if req.audio { &req.format } else { "any" },
            auto_start: true,
            split_by_chapters: req.chapters,
        }
    }
}

/// The JSON answer of `POST /add`.
#[derive(Debug, Deserialize)]
struct AddResponse {
    status: AddStatus,
    msg: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "lowercase")]
enum AddStatus {
    Ok,
    Error,
}

#[derive(Debug, Clone, PartialEq)]
pub enum AddOutcome {
    /// MeTube accepted the URL; `msg` is its note, e.g. "Already in queue".
    Queued { msg: Option<String> },
    /// MeTube refused it, with the reason.
    Rejected(String),
}

/// Read the answer of `POST /add`. `http_ok` is whether the HTTP status was 2xx.
pub fn parse_add_response(http_ok: bool, body: &str) -> AddOutcome {
    match (http_ok, serde_json::from_str::<AddResponse>(body)) {
        (
            true,
            Ok(AddResponse {
                status: AddStatus::Ok,
                msg,
            }),
        ) => AddOutcome::Queued { msg },
        (
            _,
            Ok(AddResponse {
                status: AddStatus::Error,
                msg,
            }),
        ) => AddOutcome::Rejected(msg.unwrap_or_else(|| "unknown error".into())),
        _ => {
            let text = body.trim();
            AddOutcome::Rejected(if text.is_empty() {
                "MeTube did not answer with a status".to_owned()
            } else {
                text.chars().take(MAX_MSG_CHARS).collect()
            })
        }
    }
}

/// The parts of MeTube's `GET /history` answer the plugin reads.
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
pub struct History {
    #[serde(default)]
    pub done: Vec<HistoryEntry>,
}

/// One entry of the `done` list.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct HistoryEntry {
    pub url: String,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub status: EntryStatus,
    #[serde(default)]
    pub msg: Option<String>,
    #[serde(default)]
    pub timestamp: Option<u64>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum EntryStatus {
    Finished,
    Error,
    #[default]
    #[serde(other)]
    Other,
}

/// A finished (or failed) download, ready to report.
#[derive(Debug, Clone, PartialEq)]
pub struct Finished {
    pub url: String,
    pub title: String,
    pub ok: bool,
    pub msg: Option<String>,
    pub timestamp: Option<u64>,
}

impl From<&HistoryEntry> for Finished {
    fn from(e: &HistoryEntry) -> Self {
        Self {
            url: e.url.clone(),
            title: e
                .title
                .clone()
                .filter(|t| !t.is_empty())
                .unwrap_or_else(|| e.url.clone()),
            ok: e.status == EntryStatus::Finished,
            msg: e.msg.clone(),
            timestamp: e.timestamp,
        }
    }
}

/// The YouTube video id of a URL, for the forms yt-dlp and people use.
pub fn video_id(url: &str) -> Option<String> {
    let u = Url::parse(url).ok()?;
    let host = u.host_str()?.to_ascii_lowercase();
    if host == "youtu.be" {
        return u
            .path_segments()?
            .next()
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
    }
    if host == "youtube.com" || host.ends_with(".youtube.com") {
        if let Some((_, v)) = u.query_pairs().find(|(k, _)| k == "v") {
            return Some(v.into_owned()).filter(|s| !s.is_empty());
        }
        let mut segs = u.path_segments()?;
        return match (segs.next(), segs.next()) {
            (Some("shorts" | "embed" | "live" | "v"), Some(id)) if !id.is_empty() => {
                Some(id.to_owned())
            }
            _ => None,
        };
    }
    None
}

fn normalize(url: &str) -> String {
    match Url::parse(url.trim()) {
        Ok(mut u) => {
            u.set_fragment(None);
            u.to_string().trim_end_matches('/').to_owned()
        }
        Err(_) => url.trim().trim_end_matches('/').to_owned(),
    }
}

/// Whether two URLs name the same download: same YouTube video id when both
/// have one (MeTube stores yt-dlp's `webpage_url`, which may differ in form),
/// otherwise the same URL once normalised.
pub fn same_target(a: &str, b: &str) -> bool {
    match (video_id(a), video_id(b)) {
        (Some(x), Some(y)) => x == y,
        _ => normalize(a) == normalize(b),
    }
}

/// Entries of the `done` list for `url`.
pub fn done_for<'a>(history: &'a History, url: &'a str) -> impl Iterator<Item = &'a HistoryEntry> {
    history
        .done
        .iter()
        .filter(move |e| same_target(&e.url, url))
}

/// Timestamps of the `done` entries for `url` that already exist, so that a
/// later download of the same URL is not mistaken for an old result.
pub fn seen_timestamps(history: &History, url: &str) -> HashSet<u64> {
    done_for(history, url).filter_map(|e| e.timestamp).collect()
}

/// The first entry for `url` in `done` that was not in `seen`.
pub fn new_finished(history: &History, url: &str, seen: &HashSet<u64>) -> Option<Finished> {
    done_for(history, url)
        .find(|e| e.timestamp.is_none_or(|ts| !seen.contains(&ts)))
        .map(Finished::from)
}

/// Accept only http(s) URLs with a host; returns the trimmed input.
pub fn check_url(raw: &str) -> Result<String> {
    let raw = raw.trim();
    let u = Url::parse(raw).map_err(|_| anyhow!("{} is not a URL", code(raw)))?;
    if !matches!(u.scheme(), "http" | "https") || u.host().is_none() {
        bail!("only http(s) links can be sent to MeTube");
    }
    Ok(raw.to_owned())
}

fn truncate(text: &str) -> String {
    text.chars().take(MAX_MSG_CHARS).collect()
}

async fn post_add(svc: &Service, req: &Request) -> Result<AddOutcome> {
    let resp = svc
        .post("add")?
        .json(&AddBody::from(req))
        .send()
        .await
        .context("POST /add")?;
    let http_ok = resp.status().is_success();
    let body = resp.text().await.context("reading /add answer")?;
    Ok(parse_add_response(http_ok, &body))
}

async fn fetch_history(svc: &Service) -> Result<History> {
    let resp = svc.get("history")?.send().await.context("GET /history")?;
    let resp = resp.error_for_status().context("GET /history")?;
    resp.json().await.context("reading /history")
}

async fn say(ctx: &Ctx, markdown: &str) {
    if let Err(e) = ctx.reply(markdown).await {
        warn!("metube: reply failed: {e:#}");
    }
}

/// Poll `/history` until `url` shows up in `done` (or the timeout passes),
/// then reply in the thread of the original command.
async fn watch(ctx: Ctx, svc: Service, url: String, seen: HashSet<u64>, timeout: Duration) {
    let started = Instant::now();
    loop {
        tokio::time::sleep(POLL_INTERVAL).await;
        match fetch_history(&svc).await {
            Ok(history) => {
                if let Some(done) = new_finished(&history, &url, &seen) {
                    let text = if done.ok {
                        format!("{REACT_OK} downloaded **{}**", escape(&done.title))
                    } else {
                        let msg = done.msg.as_deref().unwrap_or("no message from MeTube");
                        format!("{REACT_ERR} failed: {}", escape(&truncate(msg)))
                    };
                    say(&ctx, &text).await;
                    return;
                }
            }
            Err(e) => warn!("metube: polling history: {e:#}"),
        }
        if started.elapsed() >= timeout {
            say(
                &ctx,
                &format!("gave up waiting for {} to finish", code(&url)),
            )
            .await;
            return;
        }
    }
}

pub struct Metube {
    svc: Service,
    cfg: Config,
}

/// Decide whether the plugin is on: it needs a `[services.metube]` table.
fn build(svc: Option<&Service>, mut cfg: Config) -> Result<Option<Arc<dyn Plugin>>> {
    let Some(svc) = svc else { return Ok(None) };
    cfg.audio_format = cfg.audio_format.trim().to_ascii_lowercase();
    if !AUDIO_FORMATS.contains(&cfg.audio_format.as_str()) {
        bail!(
            "[plugins.metube] audio_format `{}` must be one of {}",
            cfg.audio_format,
            AUDIO_FORMATS.join(", ")
        );
    }
    Ok(Some(Arc::new(Metube {
        svc: svc.clone(),
        cfg,
    })))
}

pub fn load(setup: &Setup) -> Result<Option<Arc<dyn Plugin>>> {
    if setup.services.get("metube").is_none() {
        return Ok(None);
    }
    let cfg: Config = setup.parse()?;
    build(setup.services.get("metube"), cfg)
}

#[async_trait]
impl Plugin for Metube {
    fn name(&self) -> &'static str {
        "metube"
    }

    fn commands(&self) -> Vec<CommandSpec> {
        vec![
            CommandSpec::new("yt", "Send a video to MeTube, as audio by default")
                .alias("youtube")
                .param(Param::string("url", "Link to download"))
                .param(
                    Param::choice(
                        "format",
                        AUDIO_FORMATS,
                        "Audio format (default: the configured audio_format)",
                    )
                    .optional(),
                )
                .param(Param::boolean(
                    "video",
                    "Download the video instead of audio",
                ))
                .param(Param::boolean("chapters", "Split the download by chapters")),
        ]
    }

    async fn on_command(&self, ctx: &Ctx, inv: &Invocation) -> Result<()> {
        let url = check_url(inv.args.str("url").unwrap_or_default())?;
        let req = Request {
            url: url.clone(),
            audio: !inv.args.bool("video"),
            format: inv
                .args
                .str("format")
                .map(str::to_owned)
                .unwrap_or_else(|| self.cfg.audio_format.clone()),
            chapters: inv.args.bool("chapters"),
        };

        let pending = match ctx.react(REACT_PENDING).await {
            Ok(id) => Some(id),
            Err(e) => {
                warn!("metube: react failed: {e:#}");
                None
            }
        };
        // Taken before queueing, so an old finished entry is not reported.
        let seen = if self.cfg.notify_on_finish {
            match fetch_history(&self.svc).await {
                Ok(h) => seen_timestamps(&h, &url),
                Err(e) => {
                    warn!("metube: no baseline history: {e:#}");
                    HashSet::new()
                }
            }
        } else {
            HashSet::new()
        };

        let outcome = match post_add(&self.svc, &req).await {
            Ok(o) => o,
            Err(e) => AddOutcome::Rejected(format!("{e:#}")),
        };
        if let Some(id) = pending
            && let Err(e) = ctx.redact(&id).await
        {
            warn!("metube: redacting ⏳ failed: {e:#}");
        }

        match outcome {
            AddOutcome::Queued { msg } => {
                if let Err(e) = ctx.react(REACT_OK).await {
                    warn!("metube: react failed: {e:#}");
                }
                let kind = if req.audio {
                    format!("**{}**", req.format)
                } else {
                    "**video**".into()
                };
                let chapters = if req.chapters {
                    " split by chapters"
                } else {
                    ""
                };
                let mut text = format!("queued {kind} download of {}{chapters}", code(&url));
                if let Some(msg) = msg.filter(|m| !m.is_empty()) {
                    text.push_str(&format!(" ({})", escape(&truncate(&msg))));
                }
                say(ctx, &text).await;
                if self.cfg.notify_on_finish {
                    let timeout =
                        Duration::from_secs(self.cfg.finish_timeout_mins.saturating_mul(60));
                    tokio::spawn(watch(ctx.clone(), self.svc.clone(), url, seen, timeout));
                }
            }
            AddOutcome::Rejected(msg) => {
                if let Err(e) = ctx.react(REACT_ERR).await {
                    warn!("metube: react failed: {e:#}");
                }
                say(
                    ctx,
                    &format!("{REACT_ERR} MeTube: {}", escape(&truncate(&msg))),
                )
                .await;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use serde_json::{Value, json};

    use super::*;

    fn body(req: &Request) -> Value {
        serde_json::to_value(AddBody::from(req)).unwrap()
    }

    fn history(v: Value) -> History {
        serde_json::from_value(v).unwrap()
    }

    fn req(audio: bool) -> Request {
        Request {
            url: "https://youtu.be/dQw4w9WgXcQ".into(),
            audio,
            format: "opus".into(),
            chapters: false,
        }
    }

    #[test]
    fn add_body_shapes() {
        let a = body(&req(true));
        assert_eq!(a["url"], "https://youtu.be/dQw4w9WgXcQ");
        assert_eq!(a["download_type"], "audio");
        assert_eq!(a["quality"], "best");
        assert_eq!(a["format"], "opus");
        assert_eq!(a["auto_start"], true);
        assert_eq!(a["split_by_chapters"], false);
        let v = body(&Request {
            chapters: true,
            ..req(false)
        });
        assert_eq!(v["download_type"], "video");
        assert_eq!(v["format"], "any");
        assert_eq!(v["split_by_chapters"], true);
    }

    #[test]
    fn add_answers() {
        assert_eq!(
            parse_add_response(true, r#"{"status":"ok"}"#),
            AddOutcome::Queued { msg: None }
        );
        assert_eq!(
            parse_add_response(true, r#"{"status":"ok","msg":"Already in queue: x"}"#),
            AddOutcome::Queued {
                msg: Some("Already in queue: x".into())
            }
        );
        assert_eq!(
            parse_add_response(true, r#"{"status":"error","msg":"Unsupported URL"}"#),
            AddOutcome::Rejected("Unsupported URL".into())
        );
        // a 400 from aiohttp is plain text, not JSON
        assert_eq!(
            parse_add_response(false, "400: missing 'url'"),
            AddOutcome::Rejected("400: missing 'url'".into())
        );
        assert!(matches!(
            parse_add_response(false, ""),
            AddOutcome::Rejected(_)
        ));
    }

    #[test]
    fn video_ids() {
        assert_eq!(
            video_id("https://youtu.be/dQw4w9WgXcQ?t=5").as_deref(),
            Some("dQw4w9WgXcQ")
        );
        assert_eq!(
            video_id("https://www.youtube.com/watch?v=dQw4w9WgXcQ&list=x").as_deref(),
            Some("dQw4w9WgXcQ")
        );
        assert_eq!(
            video_id("https://m.youtube.com/shorts/abc").as_deref(),
            Some("abc")
        );
        assert_eq!(video_id("https://example.com/watch?v=abc"), None);
        assert_eq!(video_id("not a url"), None);
    }

    #[test]
    fn same_target_is_lenient() {
        assert!(same_target(
            "https://youtu.be/abc",
            "https://www.youtube.com/watch?v=abc"
        ));
        assert!(!same_target(
            "https://youtu.be/abc",
            "https://www.youtube.com/watch?v=abd"
        ));
        assert!(same_target("https://ex.com/a/#x", "https://ex.com/a"));
        assert!(!same_target("https://ex.com/a", "https://ex.com/b"));
    }

    const HISTORY: &str = r#"{
        "queue": [{"url": "https://www.youtube.com/watch?v=abc", "status": "downloading", "timestamp": 5}],
        "pending": [],
        "done": [
            {"url": "https://www.youtube.com/watch?v=abc", "title": "Old", "status": "finished", "msg": null, "timestamp": 100},
            {"url": "https://www.youtube.com/watch?v=zzz", "title": "Other", "status": "finished", "timestamp": 200},
            {"url": "https://youtu.be/abc", "title": "", "status": "error", "msg": "ERROR: private", "timestamp": 300}
        ]
    }"#;

    #[test]
    fn finds_only_new_done_entries() {
        let h: History = serde_json::from_str(HISTORY).unwrap();
        let url = "https://youtu.be/abc";
        let seen = seen_timestamps(&h, url);
        assert_eq!(seen, HashSet::from([100, 300]));
        // nothing new yet
        assert_eq!(new_finished(&h, url, &seen), None);
        // a fresh entry (timestamp 400) is picked up even with an older one present
        let mut h2 = h.clone();
        h2.done.push(serde_json::from_value(json!({
            "url": "https://www.youtube.com/watch?v=abc", "title": "New", "status": "finished", "timestamp": 400
        })).unwrap());
        let got = new_finished(&h2, url, &seen).unwrap();
        assert_eq!(got.title, "New");
        assert!(got.ok);
        assert_eq!(got.timestamp, Some(400));
    }

    #[test]
    fn reports_failure_with_message() {
        let h: History = serde_json::from_str(HISTORY).unwrap();
        let got = new_finished(&h, "https://youtu.be/abc", &HashSet::from([100])).unwrap();
        assert!(!got.ok);
        assert_eq!(got.msg.as_deref(), Some("ERROR: private"));
        assert_eq!(got.title, "https://youtu.be/abc");
    }

    #[test]
    fn empty_or_odd_history_is_safe() {
        assert_eq!(
            new_finished(&history(json!({})), "https://a.b/c", &HashSet::new()),
            None
        );
        // unknown statuses and missing optional fields are tolerated
        let h = history(json!({"done": [{"url": "https://a.b/c", "status": "weird"}]}));
        let got = new_finished(&h, "https://a.b/c", &HashSet::new()).unwrap();
        assert!(!got.ok);
        assert_eq!(got.title, "https://a.b/c");
        // a malformed answer is an error, not an empty history
        assert!(serde_json::from_value::<History>(json!({"done": 3})).is_err());
    }

    #[test]
    fn url_checks() {
        assert!(check_url("https://youtu.be/abc").is_ok());
        assert!(check_url("  http://example.com/x ").is_ok());
        assert!(check_url("ftp://example.com/x").is_err());
        assert!(check_url("javascript:alert(1)").is_err());
        assert!(check_url("hello").is_err());
    }

    #[test]
    fn config_defaults() {
        let c: Config = toml::Table::new().try_into().unwrap();
        assert_eq!(c.audio_format, "mp3");
        assert!(c.notify_on_finish);
        assert_eq!(c.finish_timeout_mins, 60);
        let c: Config = toml::from_str("audio_format = \"opus\"\nfinish_timeout_mins = 5").unwrap();
        assert_eq!(c.audio_format, "opus");
        assert_eq!(c.finish_timeout_mins, 5);
        // a misspelt key is an error, not silently ignored
        assert!(toml::from_str::<Config>("format = \"opus\"").is_err());
    }

    /// Needs a MeTube on `METUBE_URL` (see dev/README.md): queues a real
    /// download, then waits for MeTube to report it finished or failed.
    #[tokio::test]
    #[ignore = "needs a running MeTube, set METUBE_URL"]
    async fn live_add_and_history() {
        let url = std::env::var("METUBE_URL").unwrap_or_else(|_| "http://127.0.0.1:8081".into());
        let cfg: crate::config::ServiceConfig = toml::from_str(&format!("url = {url:?}")).unwrap();
        let services = BTreeMap::from([("metube".to_owned(), cfg)]);
        let svc = crate::services::Services::from_config(&services).unwrap();
        let svc = svc.get("metube").unwrap();
        let target = std::env::var("METUBE_TEST_URL")
            .unwrap_or_else(|_| "https://www.youtube.com/watch?v=jNQXAC9IVRw".into());
        let before = fetch_history(svc).await.unwrap();
        let seen = seen_timestamps(&before, &target);
        let req = Request {
            url: target.clone(),
            audio: true,
            format: "mp3".into(),
            chapters: false,
        };
        let outcome = post_add(svc, &req).await.unwrap();
        println!("add outcome: {outcome:?}");
        assert!(matches!(outcome, AddOutcome::Queued { .. }), "{outcome:?}");
        for _ in 0..90 {
            tokio::time::sleep(Duration::from_secs(2)).await;
            let h = fetch_history(svc).await.unwrap();
            if let Some(done) = new_finished(&h, &target, &seen) {
                println!("finished: {done:?}");
                return;
            }
        }
        panic!("no finished entry for {target} after 3 minutes");
    }

    #[test]
    fn disabled_without_service_and_rejects_bad_format() {
        assert!(build(None, Config::default()).unwrap().is_none());
        let cfg: crate::config::ServiceConfig =
            toml::from_str(r#"url = "http://127.0.0.1:8081""#).unwrap();
        let services = BTreeMap::from([("metube".to_owned(), cfg)]);
        let svc = crate::services::Services::from_config(&services).unwrap();
        let s = svc.get("metube").unwrap();
        assert!(build(Some(s), Config::default()).unwrap().is_some());
        let bad = Config {
            audio_format: "aac".into(),
            ..Config::default()
        };
        assert!(build(Some(s), bad).is_err());
        let upper = Config {
            audio_format: " OPUS ".into(),
            ..Config::default()
        };
        assert!(build(Some(s), upper).unwrap().is_some());
    }
}

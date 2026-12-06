//! Shared code for the *arr plugins (Radarr, Sonarr, Prowlarr).
//!
//! - [`Api`]: JSON requests to a `[services.<name>]` service, with the app's
//!   own error messages.
//! - [`offer`]: post a list as a poll and act on the pick in the background.
//! - [`Library`]: a whole "search, pick, add" plugin for apps that keep a
//!   library (Radarr, Sonarr), parameterised by a [`Kind`].
//!
//! Radarr and Sonarr (v4 and v5 alike) share `/api/v3`: `GET <lookup>?term=`
//! answers resources whose `id` is set only once they are in the library,
//! `GET /api/v3/qualityprofile` (`id`, `name`), `GET /api/v3/rootfolder`
//! (`path`, `accessible`, `freeSpace`), and `POST <add>` takes a looked up
//! resource plus `qualityProfileId`, `rootFolderPath`, `monitored` and the
//! app's own options. Validation failures come back as a 400 with
//! `[{"propertyName", "errorMessage"}, ...]`, other errors as `{"message"}`.

use std::{future::Future, marker::PhantomData, sync::Arc, time::Duration};

use anyhow::{Context as _, Result, anyhow, bail};
use async_trait::async_trait;
use serde::{Deserialize, de::DeserializeOwned};
use serde_json::{Value, json};
use tracing::warn;

use crate::{
    command::{Args, CommandSpec, Invocation, Param},
    markdown::{code, escape, link_url},
    plugin::{Ctx, Plugin, Setup},
    polls::{Answer, MAX_ANSWERS},
    services::Service,
};

/// Poll answer id for "none of these".
const NONE_ID: &str = "none";
/// Longest overview put into a reply.
const MAX_OVERVIEW_CHARS: usize = 300;
/// Longest error text put into a reply.
const MAX_MSG_CHARS: usize = 500;
/// Longest release title shown in a poll answer.
const MAX_RELEASE_TITLE_CHARS: usize = 90;
/// The apps keep search results this long; grabs after that fail.
const RELEASE_CACHE_MINS: u64 = 30;
/// Wait before retrying a failed lookup.
const RETRY_DELAY: Duration = Duration::from_secs(3);

/// `1.4 GB`, decimal units like the *arr UIs.
pub fn human_size(bytes: u64) -> String {
    const UNITS: &[&str] = &["B", "KB", "MB", "GB", "TB"];
    let mut v = bytes as f64;
    let mut unit = 0;
    while v >= 1000.0 && unit < UNITS.len() - 1 {
        v /= 1000.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} B")
    } else {
        format!("{v:.1} {}", UNITS[unit])
    }
}

pub fn truncate(text: &str, max: usize) -> String {
    let mut out: String = text.chars().take(max).collect();
    if text.chars().count() > max {
        out.push('…');
    }
    out
}

/// A readable reason from a failed answer of `app`.
pub fn error_message(app: &str, status: u16, body: &str) -> String {
    if status == 401 {
        return format!("{app} rejected the API key");
    }
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Validation {
        error_message: String,
    }
    #[derive(Deserialize)]
    struct Message {
        message: String,
    }
    if let Ok(errs) = serde_json::from_str::<Vec<Validation>>(body)
        && !errs.is_empty()
    {
        let msgs: Vec<_> = errs.into_iter().map(|e| e.error_message).collect();
        return truncate(&msgs.join("; "), MAX_MSG_CHARS);
    }
    if let Ok(m) = serde_json::from_str::<Message>(body) {
        return truncate(&m.message, MAX_MSG_CHARS);
    }
    let text = body.trim();
    if text.is_empty() {
        format!("{app} answered HTTP {status}")
    } else {
        format!("HTTP {status}: {}", truncate(text, MAX_MSG_CHARS))
    }
}

/// Whether a failed request is worth retrying: timeouts, refused
/// connections, and the app saying it could not reach its metadata server
/// (api.radarr.video, skyhook.sonarr.tv), which is sometimes slow or briefly
/// down (Cloudflare 52x).
pub fn is_transient(e: &anyhow::Error) -> bool {
    e.chain().any(|c| {
        c.downcast_ref::<reqwest::Error>()
            .is_some_and(|r| r.is_timeout() || r.is_connect())
    }) || format!("{e:#}").contains("Unable to communicate with")
}

/// JSON requests to one *arr app.
#[derive(Debug, Clone)]
pub struct Api {
    pub svc: Service,
    /// Display name, e.g. "Radarr".
    pub app: &'static str,
}

impl Api {
    /// Send a request and read a JSON answer, with the app's error on failure.
    pub async fn send<T: DeserializeOwned>(
        &self,
        req: reqwest::RequestBuilder,
        what: &str,
    ) -> Result<T> {
        let resp = req.send().await.with_context(|| what.to_owned())?;
        let status = resp.status();
        // an auth proxy in front of the app answers with a login page instead
        let json = resp
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| v.contains("json"));
        let body = resp
            .text()
            .await
            .with_context(|| format!("reading {what}"))?;
        if !status.is_success() {
            bail!(
                "{what}: {}",
                error_message(self.app, status.as_u16(), &body)
            );
        }
        if !json {
            bail!(
                "{what}: {} did not answer with JSON (is the API behind a login page?)",
                self.app
            );
        }
        serde_json::from_str(&body).with_context(|| format!("parsing {what}"))
    }

    pub async fn get<T: DeserializeOwned>(&self, path: &str, what: &str) -> Result<T> {
        self.send(self.svc.get(path)?, what).await
    }

    pub async fn post<T: DeserializeOwned>(
        &self,
        path: &str,
        body: &Value,
        what: &str,
    ) -> Result<T> {
        self.send(self.svc.post(path)?.json(body), what).await
    }
}

/// Run `attempt`, once more after a transient failure. A final transient
/// failure gets `hint` (what is probably slow or down) as context.
pub async fn retrying<T, F, Fut>(attempt: F, hint: &str) -> Result<T>
where
    F: Fn() -> Fut,
    Fut: Future<Output = Result<T>>,
{
    let err = match attempt().await {
        Ok(v) => return Ok(v),
        Err(e) if is_transient(&e) => {
            warn!("retrying after: {e:#}");
            tokio::time::sleep(RETRY_DELAY).await;
            match attempt().await {
                Ok(v) => return Ok(v),
                Err(e) => e,
            }
        }
        Err(e) => return Err(e),
    };
    if is_transient(&err) {
        Err(err.context(hint.to_owned()))
    } else {
        Err(err)
    }
}

/// Post `labels` as a poll only the sender can answer (plus "none of these"),
/// then in the background call `act` with the index of the pick. Expiry,
/// "none" and errors from `act` are reported in the room.
pub async fn offer<F, Fut>(
    ctx: &Ctx,
    question: &str,
    labels: Vec<String>,
    timeout: Duration,
    act: F,
) -> Result<()>
where
    F: FnOnce(Ctx, usize) -> Fut + Send + 'static,
    Fut: Future<Output = Result<()>> + Send,
{
    if labels.len() >= MAX_ANSWERS {
        bail!("at most {} choices fit in a poll", MAX_ANSWERS - 1);
    }
    let answers = labels
        .into_iter()
        .enumerate()
        .map(|(i, text)| Answer::new(i.to_string(), text))
        .chain(std::iter::once(Answer::new(NONE_ID, "❌ none of these")))
        .collect();
    let poll = ctx
        .bot
        .polls()
        .ask(&ctx.room, question, answers, Some(ctx.sender.clone()))
        .await?;
    let ctx = ctx.clone();
    tokio::spawn(async move {
        let result = match poll.choice(Some(timeout)).await {
            None => ctx
                .reply("nothing picked, the poll expired")
                .await
                .map(drop),
            Some(c) => match c.id.parse::<usize>() {
                Ok(i) => act(ctx.clone(), i).await,
                Err(_) => ctx.reply("ok, never mind").await.map(drop),
            },
        };
        if let Err(e) = result {
            warn!("acting on a poll answer failed: {e:#}");
            let _ = ctx.reply(format!("⚠️ {e:#}")).await;
        }
    });
    Ok(())
}

/// A release from an interactive search (`GET /api/v3/release`), which
/// searches every indexer and judges each result against the quality profile.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Release {
    pub guid: String,
    pub indexer_id: i64,
    pub title: String,
    #[serde(default)]
    pub indexer: Option<String>,
    #[serde(default)]
    pub size: Option<u64>,
    #[serde(default)]
    pub seeders: Option<i64>,
    #[serde(default)]
    pub protocol: Option<String>,
    #[serde(default)]
    pub quality: Option<QualityWrap>,
    /// The profile or another rule turned it down; it can still be grabbed.
    #[serde(default)]
    pub rejected: bool,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct QualityWrap {
    pub quality: QualityName,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct QualityName {
    pub name: String,
}

/// Read a release search answer: accepted releases first, each group in the
/// app's own order (best first).
pub fn parse_releases(body: Value) -> Result<Vec<Release>> {
    let Value::Array(items) = body else {
        bail!("the release answer is not a list");
    };
    let mut out: Vec<Release> = items
        .into_iter()
        .filter_map(|r| serde_json::from_value(r).ok())
        .collect();
    out.sort_by_key(|r| r.rejected);
    Ok(out)
}

/// `Bluray-1080p · 8.4 GB · 120 seeders · Knaben · Title.2021.1080p…`
pub fn release_label(r: &Release) -> String {
    let mut parts = Vec::new();
    if r.rejected {
        parts.push("⚠️".to_owned());
    }
    if let Some(q) = &r.quality {
        parts.push(q.quality.name.clone());
    }
    if let Some(size) = r.size.filter(|s| *s > 0) {
        parts.push(human_size(size));
    }
    match (r.protocol.as_deref(), r.seeders) {
        (Some("usenet"), _) => parts.push("usenet".into()),
        (_, Some(s)) => parts.push(format!("{s} seeders")),
        _ => {}
    }
    if let Some(ix) = r.indexer.as_deref().filter(|i| !i.is_empty()) {
        parts.push(ix.to_owned());
    }
    parts.push(truncate(&r.title, MAX_RELEASE_TITLE_CHARS));
    parts.join(" · ")
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct QualityProfile {
    pub id: i64,
    pub name: String,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RootFolder {
    pub path: String,
    #[serde(default = "yes")]
    pub accessible: bool,
    #[serde(default)]
    pub free_space: Option<i64>,
}

fn yes() -> bool {
    true
}

/// The wanted profile (by name, any case) or the first one.
pub fn pick_profile<'a>(
    app: &str,
    profiles: &'a [QualityProfile],
    wanted: Option<&str>,
) -> Result<&'a QualityProfile> {
    match wanted {
        Some(name) => profiles
            .iter()
            .find(|p| p.name.eq_ignore_ascii_case(name.trim()))
            .ok_or_else(|| {
                let names: Vec<_> = profiles.iter().map(|p| p.name.as_str()).collect();
                anyhow!(
                    "{app} has no quality profile `{name}` (it has: {})",
                    names.join(", ")
                )
            }),
        None => profiles
            .first()
            .ok_or_else(|| anyhow!("{app} has no quality profiles")),
    }
}

/// The wanted root folder or the accessible one with the most free space.
pub fn pick_root<'a>(
    app: &str,
    roots: &'a [RootFolder],
    wanted: Option<&str>,
) -> Result<&'a RootFolder> {
    let trim = |p: &str| p.trim_end_matches('/').to_owned();
    match wanted {
        Some(path) => roots
            .iter()
            .find(|r| trim(&r.path) == trim(path))
            .ok_or_else(|| {
                let paths: Vec<_> = roots.iter().map(|r| r.path.as_str()).collect();
                anyhow!(
                    "{app} has no root folder `{path}` (it has: {})",
                    paths.join(", ")
                )
            }),
        None => roots
            .iter()
            .filter(|r| r.accessible)
            .max_by_key(|r| r.free_space.unwrap_or(0))
            .ok_or_else(|| anyhow!("{app} has no accessible root folder")),
    }
}

/// A looked up movie or series: the fields every kind reads, plus the
/// resource as the app sent it, which is what the add endpoint wants back.
#[derive(Debug, Clone, PartialEq)]
pub struct Item {
    pub title: String,
    pub year: Option<i64>,
    /// Set (non zero) once it is in the library.
    pub id: Option<i64>,
    pub monitored: bool,
    pub overview: Option<String>,
    pub raw: Value,
}

impl Item {
    pub fn from_raw(raw: Value) -> Option<Self> {
        #[derive(Deserialize)]
        struct View {
            title: String,
            #[serde(default)]
            year: Option<i64>,
            #[serde(default)]
            id: Option<i64>,
            #[serde(default)]
            monitored: bool,
            #[serde(default)]
            overview: Option<String>,
        }
        let v: View = serde_json::from_value(raw.clone()).ok()?;
        Some(Self {
            title: v.title,
            year: v.year,
            id: v.id,
            monitored: v.monitored,
            overview: v.overview,
            raw,
        })
    }

    pub fn in_library(&self) -> bool {
        self.id.is_some_and(|id| id > 0)
    }

    /// `Title (Year)`
    pub fn name(&self) -> String {
        match self.year.filter(|y| *y > 0) {
            Some(y) => format!("{} ({y})", self.title),
            None => self.title.clone(),
        }
    }

    /// A positive integer field of the raw resource, e.g. `tmdbId`.
    pub fn int(&self, key: &str) -> Option<i64> {
        self.raw.get(key).and_then(Value::as_i64).filter(|v| *v > 0)
    }

    /// A non empty string field of the raw resource, e.g. `imdbId`.
    pub fn str(&self, key: &str) -> Option<&str> {
        self.raw
            .get(key)
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
    }

    pub fn imdb_link(&self) -> Option<String> {
        self.str("imdbId")
            .filter(|id| id.chars().all(|c| c.is_ascii_alphanumeric()))
            .map(|id| format!("https://www.imdb.com/title/{id}/"))
    }
}

/// Read a lookup answer, skipping entries that don't parse.
pub fn parse_items(body: Value) -> Result<Vec<Item>> {
    let Value::Array(items) = body else {
        bail!("the lookup answer is not a list");
    };
    Ok(items.into_iter().filter_map(Item::from_raw).collect())
}

/// `[plugins.radarr]` / `[plugins.sonarr]`. Options only one app reads are
/// listed in its [`Kind::EXTRA_KEYS`] and rejected elsewhere.
#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct LibraryConfig {
    /// Quality profile name for new items; the first profile when unset.
    pub quality_profile: Option<String>,
    /// Root folder path for new items; the one with most free space when unset.
    pub root_folder: Option<String>,
    /// Start searching as soon as something is added (ignored with
    /// `pick_release`, which searches and lets you choose instead).
    pub search_on_add: bool,
    /// After adding, search interactively and pick the release in a poll.
    pub pick_release: bool,
    /// How long an interactive release search may take; it asks every indexer.
    pub release_timeout_secs: u64,
    /// How many search results go into the poll.
    pub max_results: usize,
    /// Close the poll unanswered after this many minutes.
    pub poll_timeout_mins: u64,
    /// Only admins may add things.
    pub admin_only: bool,
    /// How long a search may take; the app asks its metadata server, which
    /// can be slow.
    pub lookup_timeout_secs: u64,
    /// Radarr: when a movie counts as available (announced|inCinemas|released).
    pub minimum_availability: String,
    /// Sonarr: which episodes to monitor (all, future, missing, ...).
    pub monitor: String,
    /// Sonarr: put episodes into season folders.
    pub season_folder: bool,
    /// Sonarr: root folder for `--anime` series; `root_folder` rules when unset.
    pub anime_root_folder: Option<String>,
    /// Base URL of the app's web UI, for links to an item's page; the
    /// service `url` when unset. Set it when the bot reaches the API on an
    /// internal address.
    pub web_url: Option<String>,
}

impl Default for LibraryConfig {
    fn default() -> Self {
        Self {
            quality_profile: None,
            root_folder: None,
            search_on_add: true,
            pick_release: true,
            release_timeout_secs: 120,
            max_results: 10,
            poll_timeout_mins: 30,
            admin_only: false,
            lookup_timeout_secs: 60,
            minimum_availability: "released".to_owned(),
            monitor: "all".to_owned(),
            season_folder: true,
            anime_root_folder: None,
            web_url: None,
        }
    }
}

const COMMON_KEYS: &[&str] = &[
    "quality_profile",
    "root_folder",
    "search_on_add",
    "pick_release",
    "release_timeout_secs",
    "max_results",
    "poll_timeout_mins",
    "admin_only",
    "lookup_timeout_secs",
    "web_url",
];

/// Match `value` against allowed spellings, any case, returning the canonical one.
pub fn one_of(key: &str, value: &str, allowed: &[&str]) -> Result<String> {
    allowed
        .iter()
        .find(|a| a.eq_ignore_ascii_case(value.trim()))
        .map(|a| (*a).to_owned())
        .ok_or_else(|| {
            anyhow!(
                "`{key}` is `{value}`, it must be one of {}",
                allowed.join(", ")
            )
        })
}

/// What differs between library apps.
pub trait Kind: Send + Sync + 'static {
    /// Plugin and service name, e.g. "radarr".
    const NAME: &'static str;
    /// Display name, e.g. "Radarr".
    const APP: &'static str;
    /// What it keeps, e.g. "movie".
    const NOUN: &'static str;
    const COMMAND: &'static str;
    const ALIASES: &'static [&'static str];
    const LOOKUP_PATH: &'static str;
    const ADD_PATH: &'static str;
    /// Its metadata server, named when lookups keep failing.
    const UPSTREAM: &'static str;
    /// Web UI route of an item, before its `titleSlug`, e.g. "movie".
    const PAGE_PATH: &'static str;
    /// `[plugins.<name>]` keys only this kind reads.
    const EXTRA_KEYS: &'static [&'static str] = &[];

    /// Extra command flags, before the query.
    fn params() -> Vec<Param> {
        Vec::new()
    }
    /// Check and normalise the kind's own options.
    fn check(_cfg: &mut LibraryConfig) -> Result<()> {
        Ok(())
    }
    /// The root folder to add into; `None` picks the roomiest.
    fn root_folder<'a>(cfg: &'a LibraryConfig, _args: &Args) -> Option<&'a str> {
        cfg.root_folder.as_deref()
    }
    /// Fields set on the looked up resource when adding, besides
    /// `qualityProfileId`, `rootFolderPath` and `monitored`.
    fn add_fields(cfg: &LibraryConfig, args: &Args) -> Vec<(&'static str, Value)>;
    /// Short extra text for the poll answer, e.g. "3 seasons".
    fn detail(_item: &Item) -> Option<String> {
        None
    }
    fn link(item: &Item) -> Option<String>;
    /// How an item already in the library is doing, e.g. "downloaded".
    fn status(item: &Item) -> String;
    /// Whether everything of it is downloaded, so there is nothing to pick.
    fn complete(item: &Item) -> bool;
    /// Parts to search releases for separately, as (number, label), e.g.
    /// seasons; empty when the item is searched as a whole.
    fn parts(_item: &Item) -> Vec<(i64, String)> {
        Vec::new()
    }
    /// The query of `GET /api/v3/release` for a library item (and part).
    fn release_query(id: i64, part: Option<i64>) -> Vec<(&'static str, String)>;
}

/// The poll answer text for an item.
pub fn label<K: Kind>(item: &Item) -> String {
    let mut text = item.name();
    if let Some(d) = K::detail(item) {
        text.push_str(&format!(" · {d}"));
    }
    if item.in_library() {
        text.push_str(" · in library");
    }
    text
}

/// The JSON body of the add request.
pub fn add_body<K: Kind>(
    item: &Item,
    cfg: &LibraryConfig,
    args: &Args,
    quality_profile_id: i64,
    root_folder: &str,
) -> Value {
    let mut body = match &item.raw {
        Value::Object(m) => m.clone(),
        _ => serde_json::Map::new(),
    };
    body.remove("id");
    body.insert("qualityProfileId".into(), json!(quality_profile_id));
    body.insert("rootFolderPath".into(), json!(root_folder));
    body.insert("monitored".into(), json!(true));
    for (k, v) in K::add_fields(cfg, args) {
        body.insert(k.to_owned(), v);
    }
    Value::Object(body)
}

/// `**Title (Year)**`, linked when there is a page for it.
pub fn describe<K: Kind>(item: &Item) -> String {
    let text = format!("**{}**", escape(&item.name()));
    match K::link(item).as_deref().and_then(link_url) {
        Some(link) => format!("[{text}]({link})"),
        None => text,
    }
}

fn overview(item: &Item) -> String {
    item.overview
        .as_deref()
        .map(str::trim)
        .filter(|o| !o.is_empty())
        .map(|o| {
            // one quoted paragraph, so a line break can't end the quote
            let flat = o.split_whitespace().collect::<Vec<_>>().join(" ");
            format!("\n\n> {}", escape(&truncate(&flat, MAX_OVERVIEW_CHARS)))
        })
        .unwrap_or_default()
}

/// The item's page in the app's web UI under `web`, e.g.
/// `https://radarr.example/movie/the-matrix-603`.
pub fn page_url<K: Kind>(web: &url::Url, item: &Item) -> Option<String> {
    let slug = item.str("titleSlug").filter(|s| {
        s.chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    })?;
    let url = web.join(&format!("{}/{slug}", K::PAGE_PATH)).ok()?;
    link_url(url.as_str())
}

/// "Search, pick, add" for a library app.
pub struct Library<K> {
    api: Api,
    cfg: Arc<LibraryConfig>,
    /// Base of the web UI, ending in `/`.
    web: url::Url,
    kind: PhantomData<K>,
}

impl<K> Clone for Library<K> {
    fn clone(&self) -> Self {
        Self {
            api: self.api.clone(),
            cfg: self.cfg.clone(),
            web: self.web.clone(),
            kind: PhantomData,
        }
    }
}

impl<K: Kind> Library<K> {
    /// Check the config; the plugin needs a `[services.<name>]` table.
    pub fn build(svc: Option<&Service>, table: &toml::Table) -> Result<Option<Self>> {
        let Some(svc) = svc else { return Ok(None) };
        let wrap = |e: anyhow::Error| e.context(format!("[plugins.{}]", K::NAME));
        if let Some(key) = table
            .keys()
            .find(|k| !COMMON_KEYS.contains(&k.as_str()) && !K::EXTRA_KEYS.contains(&k.as_str()))
        {
            bail!("[plugins.{}] has no option `{key}`", K::NAME);
        }
        let mut cfg: LibraryConfig = toml::Value::Table(table.clone())
            .try_into()
            .with_context(|| format!("parsing [plugins.{}]", K::NAME))?;
        if !(1..MAX_ANSWERS).contains(&cfg.max_results) {
            bail!(
                "[plugins.{}] max_results must be between 1 and {}",
                K::NAME,
                MAX_ANSWERS - 1
            );
        }
        K::check(&mut cfg).map_err(wrap)?;
        let mut web = match cfg.web_url.as_deref() {
            Some(raw) => url::Url::parse(raw)
                .ok()
                .filter(|u| matches!(u.scheme(), "http" | "https") && u.host().is_some())
                .ok_or_else(|| {
                    anyhow!(
                        "[plugins.{}] web_url `{raw}` is not an http(s) URL",
                        K::NAME
                    )
                })?,
            None => svc.base.clone(),
        };
        if !web.path().ends_with('/') {
            web.set_path(&format!("{}/", web.path()));
        }
        Ok(Some(Self {
            api: Api {
                svc: svc.clone(),
                app: K::APP,
            },
            cfg: Arc::new(cfg),
            web,
            kind: PhantomData,
        }))
    }

    pub fn load(setup: &Setup) -> Result<Option<Arc<dyn Plugin>>> {
        Ok(Self::build(setup.services.get(K::NAME), &setup.table)?
            .map(|p| Arc::new(p) as Arc<dyn Plugin>))
    }

    pub async fn lookup(&self, term: &str) -> Result<Vec<Item>> {
        let timeout = Duration::from_secs(self.cfg.lookup_timeout_secs);
        let attempt = || async {
            let req = self
                .api
                .svc
                .get(K::LOOKUP_PATH)?
                .query(&[("term", term)])
                .timeout(timeout);
            parse_items(self.api.send(req, "lookup").await?)
        };
        let hint = format!(
            "{}'s search is slow or down right now (its metadata server, {}), try again in a bit",
            K::APP,
            K::UPSTREAM
        );
        retrying(attempt, &hint).await
    }

    /// Quality profile id and root folder for a new item.
    pub async fn placement(&self, args: &Args) -> Result<(i64, String)> {
        let (profiles, roots) = tokio::try_join!(
            self.api
                .get::<Vec<QualityProfile>>("api/v3/qualityprofile", "quality profiles"),
            self.api
                .get::<Vec<RootFolder>>("api/v3/rootfolder", "root folders"),
        )?;
        let profile = pick_profile(K::APP, &profiles, self.cfg.quality_profile.as_deref())?;
        let root = pick_root(K::APP, &roots, K::root_folder(&self.cfg, args))?;
        Ok((profile.id, root.path.clone()))
    }

    pub async fn add(&self, item: &Item, args: &Args) -> Result<Item> {
        let (profile, root) = self.placement(args).await?;
        // picking a release replaces the automatic search
        let cfg = LibraryConfig {
            search_on_add: self.cfg.search_on_add && !self.cfg.pick_release,
            ..(*self.cfg).clone()
        };
        let body = add_body::<K>(item, &cfg, args, profile, &root);
        let raw: Value = self.api.post(K::ADD_PATH, &body, "adding").await?;
        Item::from_raw(raw).ok_or_else(|| anyhow!("{} answered the add oddly", K::APP))
    }

    /// Search releases of a library item (or one part of it).
    pub async fn releases(&self, id: i64, part: Option<i64>) -> Result<Vec<Release>> {
        let req = self
            .api
            .svc
            .get("api/v3/release")?
            .query(&K::release_query(id, part))
            .timeout(Duration::from_secs(self.cfg.release_timeout_secs));
        parse_releases(self.api.send(req, "release search").await?)
    }

    /// Hand a release from the last search to the download client.
    pub async fn grab(&self, r: &Release) -> Result<()> {
        let body = json!({ "guid": r.guid, "indexerId": r.indexer_id });
        let _: Value = self.api.post("api/v3/release", &body, "grabbing").await?;
        Ok(())
    }

    fn poll_timeout(&self) -> Duration {
        Duration::from_secs(self.cfg.poll_timeout_mins.saturating_mul(60))
    }

    /// Ask which part (season) to pick a release for, if there are several.
    async fn choose_part(&self, ctx: &Ctx, item: Item) -> Result<()> {
        let Some(id) = item.id.filter(|id| *id > 0) else {
            bail!("{} did not say which id it gave {}", K::APP, item.name());
        };
        let parts = K::parts(&item);
        match parts.len() {
            0 => self.choose_release(ctx, &item, id, None).await,
            1 => self.choose_release(ctx, &item, id, Some(parts[0].0)).await,
            _ => {
                let mut parts = parts;
                parts.truncate(MAX_ANSWERS - 1);
                let labels = parts.iter().map(|(_, l)| l.clone()).collect();
                let question = format!("Which part of {} should be downloaded?", item.name());
                let me = self.clone();
                offer(
                    ctx,
                    &question,
                    labels,
                    self.poll_timeout(),
                    move |ctx, i| async move {
                        me.choose_release(&ctx, &item, id, Some(parts[i].0)).await
                    },
                )
                .await
            }
        }
    }

    /// Search releases and ask which one to grab.
    async fn choose_release(
        &self,
        ctx: &Ctx,
        item: &Item,
        id: i64,
        part: Option<i64>,
    ) -> Result<()> {
        // the poll is cramped; the app's own page lists every release
        let page = match page_url::<K>(&self.web, item) {
            Some(url) => format!(" ([all releases in {}]({url}))", K::APP),
            None => String::new(),
        };
        ctx.reply(format!(
            "🔎 searching releases of {}…{page}",
            escape(&item.name())
        ))
        .await?;
        let mut releases = self.releases(id, part).await?;
        if releases.is_empty() {
            ctx.reply(format!(
                "no releases found; {} keeps it monitored and grabs one when it shows up",
                K::APP
            ))
            .await?;
            return Ok(());
        }
        let total = releases.len();
        releases.truncate(self.cfg.max_results);
        let labels = releases.iter().map(release_label).collect();
        let question = format!(
            "Which release of {}? (best {} of {total}, ⚠️ = turned down by the profile)",
            item.name(),
            releases.len()
        );
        // the app forgets search results after a while
        let timeout = self
            .poll_timeout()
            .min(Duration::from_secs((RELEASE_CACHE_MINS - 5) * 60));
        let me = self.clone();
        offer(ctx, &question, labels, timeout, move |ctx, i| async move {
            let r = &releases[i];
            me.grab(r).await?;
            ctx.reply(format!("⬇️ grabbing **{}**", escape(&r.title)))
                .await?;
            Ok(())
        })
        .await
    }

    async fn picked(&self, ctx: &Ctx, item: &Item, args: &Args) -> Result<()> {
        if item.in_library() {
            ctx.reply(format!(
                "{} is already in {} ({})",
                describe::<K>(item),
                K::APP,
                K::status(item)
            ))
            .await?;
            if self.cfg.pick_release && !K::complete(item) {
                return self.choose_part(ctx, item.clone()).await;
            }
            return Ok(());
        }
        let added = self.add(item, args).await?;
        let searching = if self.cfg.search_on_add && !self.cfg.pick_release {
            ", searching for it"
        } else {
            ""
        };
        ctx.reply(format!(
            "✅ added {} to {}{searching}{}",
            describe::<K>(&added),
            K::APP,
            overview(&added)
        ))
        .await?;
        if self.cfg.pick_release {
            return self.choose_part(ctx, added).await;
        }
        Ok(())
    }
}

#[async_trait]
impl<K: Kind> Plugin for Library<K> {
    fn name(&self) -> &'static str {
        K::NAME
    }

    fn commands(&self) -> Vec<CommandSpec> {
        let mut spec = CommandSpec::new(
            K::COMMAND,
            &format!("Search {} for a {} and pick one to add", K::APP, K::NOUN),
        );
        for alias in K::ALIASES {
            spec = spec.alias(alias);
        }
        for p in K::params() {
            spec = spec.param(p);
        }
        spec = spec.tail(Param::string(
            "query",
            "Title to search for, or an id like tmdb:603 / tvdb:81189",
        ));
        if self.cfg.admin_only {
            spec = spec.admin_only();
        }
        vec![spec]
    }

    async fn on_command(&self, ctx: &Ctx, inv: &Invocation) -> Result<()> {
        let query = inv.args.str("query").unwrap_or_default().trim().to_owned();
        if query.is_empty() {
            bail!(
                "what {}? e.g. `{}{} <title>`",
                K::NOUN,
                ctx.bot.prefix(),
                K::COMMAND
            );
        }
        let mut items = self.lookup(&query).await?;
        if items.is_empty() {
            ctx.reply(format!("no {} found for {}", K::NOUN, code(&query)))
                .await?;
            return Ok(());
        }
        items.truncate(self.cfg.max_results);
        let labels = items.iter().map(label::<K>).collect();
        let question = format!("Which {} should be added? (results for “{query}”)", K::NOUN);
        let timeout = Duration::from_secs(self.cfg.poll_timeout_mins.saturating_mul(60));
        let me = self.clone();
        let args = inv.args.clone();
        offer(ctx, &question, labels, timeout, move |ctx, i| async move {
            match items.get(i) {
                Some(item) => me.picked(&ctx, item, &args).await,
                None => Ok(()),
            }
        })
        .await
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use std::collections::BTreeMap;

    use super::*;
    use crate::services::Services;

    pub fn service(url: &str, key: Option<&str>) -> Service {
        let mut text = format!("url = {url:?}");
        if let Some(key) = key {
            text.push_str(&format!("\nheaders = {{ \"X-Api-Key\" = {key:?} }}"));
        }
        let cfg: crate::config::ServiceConfig = toml::from_str(&text).unwrap();
        Services::from_config(&BTreeMap::from([("svc".to_owned(), cfg)]))
            .unwrap()
            .get("svc")
            .unwrap()
            .clone()
    }

    #[test]
    fn error_messages() {
        assert_eq!(
            error_message("Radarr", 401, ""),
            "Radarr rejected the API key"
        );
        assert_eq!(
            error_message(
                "Radarr",
                400,
                r#"[{"propertyName":"TmdbId","errorMessage":"This movie has already been added","severity":"error"}]"#
            ),
            "This movie has already been added"
        );
        assert_eq!(error_message("X", 500, r#"{"message":"boom"}"#), "boom");
        assert_eq!(error_message("Sonarr", 502, ""), "Sonarr answered HTTP 502");
        assert_eq!(
            error_message("X", 502, "Bad Gateway"),
            "HTTP 502: Bad Gateway"
        );
    }

    #[test]
    fn transient_errors() {
        assert!(is_transient(&anyhow!(
            "lookup: Search for 'x' failed. Unable to communicate with RadarrAPI. HTTP request failed: [521:521]"
        )));
        assert!(is_transient(&anyhow!(
            "lookup: Search for 'x' failed. Unable to communicate with SkyHook."
        )));
        assert!(!is_transient(&anyhow!(
            "lookup: Radarr rejected the API key"
        )));
    }

    #[test]
    fn picks_profiles_and_roots() {
        let profiles: Vec<QualityProfile> = serde_json::from_value(
            json!([{"id": 1, "name": "Any"}, {"id": 4, "name": "HD-1080p"}]),
        )
        .unwrap();
        assert_eq!(pick_profile("R", &profiles, None).unwrap().id, 1);
        assert_eq!(
            pick_profile("R", &profiles, Some("hd-1080p")).unwrap().id,
            4
        );
        let e = pick_profile("R", &profiles, Some("4K"))
            .unwrap_err()
            .to_string();
        assert!(e.contains("Any, HD-1080p"), "{e}");
        assert!(pick_profile("R", &[], None).is_err());

        let roots: Vec<RootFolder> = serde_json::from_value(json!([
            {"path": "/media/movies", "accessible": true, "freeSpace": 10},
            {"path": "/media/movies_2/", "accessible": true, "freeSpace": 50},
            {"path": "/gone", "accessible": false, "freeSpace": 999}
        ]))
        .unwrap();
        assert_eq!(
            pick_root("R", &roots, None).unwrap().path,
            "/media/movies_2/"
        );
        assert_eq!(
            pick_root("R", &roots, Some("/media/movies/")).unwrap().path,
            "/media/movies"
        );
        assert_eq!(
            pick_root("R", &roots, Some("/media/movies_2"))
                .unwrap()
                .path,
            "/media/movies_2/"
        );
        assert!(pick_root("R", &roots, Some("/nope")).is_err());
        assert!(pick_root("R", &roots[2..], None).is_err());
    }

    #[test]
    fn items() {
        let items = parse_items(json!([
            {"title": "A", "year": 1999, "imdbId": "tt1", "tmdbId": 603},
            {"title": "B", "year": 0, "id": 12, "tmdbId": 0, "imdbId": ""},
            {"year": 2020}
        ]))
        .unwrap();
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].name(), "A (1999)");
        assert!(!items[0].in_library());
        assert_eq!(items[0].int("tmdbId"), Some(603));
        assert_eq!(
            items[0].imdb_link().as_deref(),
            Some("https://www.imdb.com/title/tt1/")
        );
        assert_eq!(items[1].name(), "B");
        assert!(items[1].in_library());
        assert_eq!(items[1].int("tmdbId"), None);
        assert_eq!(items[1].imdb_link(), None);
        let odd = Item::from_raw(json!({"title": "C", "imdbId": "tt1) [x](y"})).unwrap();
        assert_eq!(odd.imdb_link(), None);
        assert!(parse_items(json!({"message": "nope"})).is_err());
    }

    /// An app that accepts connections but never answers: the request gives
    /// up after its timeout, is retried once, and says what went wrong.
    #[tokio::test]
    async fn retries_once_after_a_timeout() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let accepted = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let count = accepted.clone();
        tokio::spawn(async move {
            let mut held = Vec::new();
            while let Ok((sock, _)) = listener.accept().await {
                count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                held.push(sock);
            }
        });
        let api = Api {
            svc: service(&format!("http://127.0.0.1:{port}"), None),
            app: "Radarr",
        };
        let attempt = || async {
            let req = api.svc.get("x")?.timeout(Duration::from_millis(300));
            api.send::<Value>(req, "lookup").await
        };
        let err = retrying(attempt, "try again later").await.unwrap_err();
        assert!(format!("{err:#}").contains("try again later"), "{err:#}");
        assert_eq!(accepted.load(std::sync::atomic::Ordering::SeqCst), 2);
    }

    #[test]
    fn releases_and_labels() {
        let r = parse_releases(json!([
            {"guid": "a", "indexerId": 1, "title": "Movie.2021.2160p.BluRay.REMUX", "size": 60_000_000_000u64,
             "seeders": 40, "protocol": "torrent", "indexer": "Knaben", "rejected": true,
             "quality": {"quality": {"id": 31, "name": "Remux-2160p"}}},
            {"guid": "b", "indexerId": 2, "title": "Movie.2021.1080p.WEB-DL", "size": 6_400_000_000u64,
             "seeders": 120, "protocol": "torrent", "indexer": "YTS", "rejected": false,
             "quality": {"quality": {"id": 3, "name": "WEBDL-1080p"}}},
            {"guid": "c", "indexerId": 3, "title": "Movie.2021.720p", "protocol": "usenet"},
            {"title": "no guid"}
        ]))
        .unwrap();
        assert_eq!(
            r.iter().map(|r| r.guid.as_str()).collect::<Vec<_>>(),
            ["b", "c", "a"]
        );
        assert_eq!(
            release_label(&r[0]),
            "WEBDL-1080p · 6.4 GB · 120 seeders · YTS · Movie.2021.1080p.WEB-DL"
        );
        assert_eq!(release_label(&r[1]), "usenet · Movie.2021.720p");
        assert!(release_label(&r[2]).starts_with("⚠️ · Remux-2160p · 60.0 GB · 40 seeders"));
        assert_eq!(human_size(999), "999 B");
        assert_eq!(human_size(1_500_000), "1.5 MB");
    }

    #[test]
    fn one_of_is_case_insensitive() {
        assert_eq!(
            one_of("k", "INCINEMAS", &["inCinemas"]).unwrap(),
            "inCinemas"
        );
        assert!(one_of("k", "soon", &["inCinemas"]).is_err());
    }
}

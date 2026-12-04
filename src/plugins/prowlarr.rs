//! `!grab <query>`: searches every Prowlarr indexer, posts the best releases
//! (most seeders first) as a poll, and sends the one the sender picks to
//! Prowlarr's download client. `--type=movies|tv|anime|music|books|software`
//! narrows the search to that category.
//!
//! Needs a `[services.prowlarr]` table whose requests carry the API key, e.g.
//! `header_files = { "X-Api-Key" = "/run/secrets/prowlarr_api_key" }`.
//!
//! Prowlarr API used (v1): `GET /api/v1/search?query=&type=search&categories=`
//! answering releases (`guid`, `indexerId`, `indexer`, `title`, `size`,
//! `seeders`, `protocol`, `infoUrl`), and `POST /api/v1/search` with
//! `{"guid", "indexerId"}` to grab one. Prowlarr only remembers search
//! results for 30 minutes, so a grab must follow within that.

use std::{sync::Arc, time::Duration};

use anyhow::{Result, bail};
use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{Value, json};

use super::arr::{Api, human_size, offer, truncate};
use crate::{
    command::{CommandSpec, Invocation, Param},
    plugin::{Ctx, Plugin, Setup, escape_markdown},
    polls::MAX_ANSWERS,
    services::Service,
};

/// Prowlarr keeps search results this long; grabs after that fail.
const CACHE_MINS: u64 = 30;
/// Longest release title shown in a poll answer.
const MAX_TITLE_CHARS: usize = 120;

/// `--type` values and the newznab categories they search.
pub const TYPES: &[(&str, Option<u32>)] = &[
    ("any", None),
    ("movies", Some(2000)),
    ("tv", Some(5000)),
    ("anime", Some(5070)),
    ("music", Some(3000)),
    ("books", Some(7000)),
    ("software", Some(4000)),
];

/// `[plugins.prowlarr]`
#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    /// How many releases go into the poll.
    pub max_results: usize,
    /// Close the poll unanswered after this many minutes (at most 30).
    pub poll_timeout_mins: u64,
    /// Only admins may grab releases.
    pub admin_only: bool,
    /// How long a search may take; slow indexers hold it up.
    pub search_timeout_secs: u64,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            max_results: 10,
            poll_timeout_mins: 15,
            admin_only: false,
            search_timeout_secs: 90,
        }
    }
}

/// The parts of a Prowlarr release the plugin reads.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Release {
    pub guid: String,
    pub indexer_id: i64,
    #[serde(default)]
    pub indexer: Option<String>,
    pub title: String,
    #[serde(default)]
    pub size: Option<u64>,
    #[serde(default)]
    pub seeders: Option<i64>,
    #[serde(default)]
    pub protocol: Option<String>,
    #[serde(default)]
    pub info_url: Option<String>,
}

/// Read a search answer, skipping entries that don't parse, best first:
/// most seeders, then largest (usenet releases have no seeders).
pub fn parse_releases(body: Value) -> Result<Vec<Release>> {
    let Value::Array(items) = body else {
        bail!("Prowlarr's search answer is not a list");
    };
    let mut out: Vec<Release> = items
        .into_iter()
        .filter_map(|r| serde_json::from_value(r).ok())
        .collect();
    out.sort_by_key(|r| std::cmp::Reverse((r.seeders.unwrap_or(-1), r.size.unwrap_or(0))));
    Ok(out)
}

/// The poll answer text for a release.
pub fn label(r: &Release) -> String {
    let mut parts = vec![truncate(&r.title, MAX_TITLE_CHARS)];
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
    parts.join(" · ")
}

/// The query string of a search.
pub fn search_query(query: &str, category: Option<u32>) -> Vec<(&'static str, String)> {
    let mut q = vec![
        ("query", query.to_owned()),
        ("type", "search".to_owned()),
        ("limit", "100".to_owned()),
    ];
    if let Some(c) = category {
        q.push(("categories", c.to_string()));
    }
    q
}

/// The JSON body of a grab.
pub fn grab_body(r: &Release) -> Value {
    json!({ "guid": r.guid, "indexerId": r.indexer_id })
}

#[derive(Clone)]
pub struct Prowlarr {
    api: Api,
    cfg: Arc<Config>,
}

impl Prowlarr {
    async fn search(&self, query: &str, category: Option<u32>) -> Result<Vec<Release>> {
        let req = self
            .api
            .svc
            .get("api/v1/search")?
            .query(&search_query(query, category))
            .timeout(Duration::from_secs(self.cfg.search_timeout_secs));
        parse_releases(self.api.send(req, "search").await?)
    }

    async fn grab(&self, ctx: &Ctx, r: &Release) -> Result<()> {
        let _: Value = self
            .api
            .post("api/v1/search", &grab_body(r), "grabbing")
            .await?;
        let title = match r.info_url.as_deref().filter(|u| u.starts_with("http")) {
            Some(url) => format!("[**{}**]({url})", escape_markdown(&r.title)),
            None => format!("**{}**", escape_markdown(&r.title)),
        };
        ctx.reply(format!("⬇️ sent {title} to the download client"))
            .await?;
        Ok(())
    }
}

/// Check the config; the plugin needs a `[services.prowlarr]` table.
fn build(svc: Option<&Service>, cfg: Config) -> Result<Option<Prowlarr>> {
    let Some(svc) = svc else { return Ok(None) };
    if !(1..MAX_ANSWERS).contains(&cfg.max_results) {
        bail!(
            "[plugins.prowlarr] max_results must be between 1 and {}",
            MAX_ANSWERS - 1
        );
    }
    if !(1..=CACHE_MINS).contains(&cfg.poll_timeout_mins) {
        bail!(
            "[plugins.prowlarr] poll_timeout_mins must be between 1 and {CACHE_MINS}, Prowlarr forgets search results after that"
        );
    }
    Ok(Some(Prowlarr {
        api: Api {
            svc: svc.clone(),
            app: "Prowlarr",
        },
        cfg: Arc::new(cfg),
    }))
}

pub fn load(setup: &Setup) -> Result<Option<Arc<dyn Plugin>>> {
    if setup.services.get("prowlarr").is_none() {
        return Ok(None);
    }
    Ok(build(setup.services.get("prowlarr"), setup.parse()?)?
        .map(|p| Arc::new(p) as Arc<dyn Plugin>))
}

#[async_trait]
impl Plugin for Prowlarr {
    fn name(&self) -> &'static str {
        "prowlarr"
    }

    fn commands(&self) -> Vec<CommandSpec> {
        let types: Vec<&str> = TYPES.iter().map(|(t, _)| *t).collect();
        let mut spec = CommandSpec::new(
            "grab",
            "Search Prowlarr's indexers and send a release to the download client",
        )
        .alias("prowlarr")
        .param(Param::choice("type", &types, "What to search for").default("any"))
        .tail(Param::string("query", "What to search for"));
        if self.cfg.admin_only {
            spec = spec.admin_only();
        }
        vec![spec]
    }

    async fn on_command(&self, ctx: &Ctx, inv: &Invocation) -> Result<()> {
        let query = inv.args.str("query").unwrap_or_default().trim().to_owned();
        if query.is_empty() {
            bail!(
                "search for what? e.g. `{}grab --type=movies <title>`",
                ctx.bot.prefix()
            );
        }
        let ty = inv.args.str("type").unwrap_or("any");
        let category = TYPES.iter().find(|(t, _)| *t == ty).and_then(|(_, c)| *c);
        let mut releases = self.search(&query, category).await?;
        if releases.is_empty() {
            ctx.reply(format!("no releases found for `{query}`"))
                .await?;
            return Ok(());
        }
        releases.truncate(self.cfg.max_results);
        let labels = releases.iter().map(label).collect();
        let question = format!("Which release should be grabbed? (results for “{query}”)");
        let timeout = Duration::from_secs(self.cfg.poll_timeout_mins.saturating_mul(60));
        let me = self.clone();
        offer(ctx, &question, labels, timeout, move |ctx, i| async move {
            match releases.get(i) {
                Some(r) => me.grab(&ctx, r).await,
                None => Ok(()),
            }
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plugins::arr::tests::service;

    fn releases() -> Vec<Release> {
        parse_releases(json!([
            {"guid": "a", "indexerId": 1, "indexer": "Knaben", "title": "Show S01 1080p",
             "size": 4_200_000_000u64, "seeders": 12, "protocol": "torrent", "infoUrl": "https://ix/a"},
            {"guid": "b", "indexerId": 2, "indexer": "YTS", "title": "Show S01 720p",
             "size": 1_400_000_000u64, "seeders": 300, "protocol": "torrent"},
            {"guid": "c", "indexerId": 3, "title": "Show S01 usenet", "size": 9_000_000_000u64, "protocol": "usenet"},
            {"title": "no guid"}
        ]))
        .unwrap()
    }

    #[test]
    fn parses_and_sorts_by_seeders() {
        let r = releases();
        assert_eq!(r.len(), 3);
        assert_eq!(
            r.iter().map(|r| r.guid.as_str()).collect::<Vec<_>>(),
            ["b", "a", "c"]
        );
        assert!(parse_releases(json!({"message": "x"})).is_err());
    }

    #[test]
    fn labels() {
        let r = releases();
        assert_eq!(label(&r[0]), "Show S01 720p · 1.4 GB · 300 seeders · YTS");
        assert_eq!(
            label(&r[1]),
            "Show S01 1080p · 4.2 GB · 12 seeders · Knaben"
        );
        assert_eq!(label(&r[2]), "Show S01 usenet · 9.0 GB · usenet");
        let long = Release {
            title: "x".repeat(300),
            ..r[0].clone()
        };
        assert!(label(&long).starts_with(&format!("{}…", "x".repeat(MAX_TITLE_CHARS))));
    }

    #[test]
    fn requests() {
        assert_eq!(
            search_query("dune", Some(2000)),
            vec![
                ("query", "dune".to_owned()),
                ("type", "search".to_owned()),
                ("limit", "100".to_owned()),
                ("categories", "2000".to_owned()),
            ]
        );
        assert_eq!(search_query("dune", None).len(), 3);
        assert_eq!(
            grab_body(&releases()[0]),
            json!({"guid": "b", "indexerId": 2})
        );
    }

    #[test]
    fn config_checks() {
        let svc = service("http://127.0.0.1:1", None);
        let cfg = |s: &str| toml::from_str::<Config>(s).unwrap();
        assert!(build(None, Config::default()).unwrap().is_none());
        assert!(build(Some(&svc), Config::default()).unwrap().is_some());
        assert!(build(Some(&svc), cfg("poll_timeout_mins = 31")).is_err());
        assert!(build(Some(&svc), cfg("poll_timeout_mins = 30")).is_ok());
        assert!(build(Some(&svc), cfg("max_results = 20")).is_err());
        assert!(toml::from_str::<Config>("typo = 1").is_err());
    }
}

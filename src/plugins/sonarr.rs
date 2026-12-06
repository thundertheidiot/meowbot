//! `!series <title>`: searches Sonarr, posts the results as a poll, and adds
//! the series the sender picks (monitored, missing episodes searched for).
//! `--anime` adds it as an anime series, into `anime_root_folder` when set.
//! See [`super::arr`]; works with Sonarr v4 and v5 (both serve `/api/v3`).
//!
//! Needs a `[services.sonarr]` table whose requests carry the API key, e.g.
//! `header_files = { "X-Api-Key" = "/run/secrets/sonarr_api_key" }`.

use std::sync::Arc;

use serde_json::{Value, json};

use super::arr::{Item, Kind, Library, LibraryConfig, one_of};
use crate::{
    command::{Args, Param},
    plugin::{Plugin, Setup},
};

/// Values Sonarr accepts for `addOptions.monitor` that make sense when adding.
pub const MONITOR: &[&str] = &[
    "all",
    "future",
    "missing",
    "existing",
    "recent",
    "pilot",
    "firstSeason",
    "lastSeason",
    "none",
];

pub struct Sonarr;

impl Kind for Sonarr {
    const NAME: &'static str = "sonarr";
    const APP: &'static str = "Sonarr";
    const NOUN: &'static str = "series";
    const COMMAND: &'static str = "series";
    const ALIASES: &'static [&'static str] = &["show", "tv", "sonarr"];
    const LOOKUP_PATH: &'static str = "api/v3/series/lookup";
    const ADD_PATH: &'static str = "api/v3/series";
    const UPSTREAM: &'static str = "skyhook.sonarr.tv";
    const PAGE_PATH: &'static str = "series";
    const EXTRA_KEYS: &'static [&'static str] = &["monitor", "season_folder", "anime_root_folder"];

    fn params() -> Vec<Param> {
        vec![Param::boolean("anime", "Add it as an anime series")]
    }

    fn check(cfg: &mut LibraryConfig) -> anyhow::Result<()> {
        cfg.monitor = one_of("monitor", &cfg.monitor, MONITOR)?;
        Ok(())
    }

    fn root_folder<'a>(cfg: &'a LibraryConfig, args: &Args) -> Option<&'a str> {
        match cfg.anime_root_folder.as_deref() {
            Some(anime) if args.bool("anime") => Some(anime),
            _ => cfg.root_folder.as_deref(),
        }
    }

    fn add_fields(cfg: &LibraryConfig, args: &Args) -> Vec<(&'static str, Value)> {
        let mut fields = vec![
            ("seasonFolder", json!(cfg.season_folder)),
            (
                "addOptions",
                json!({
                    "monitor": cfg.monitor,
                    "searchForMissingEpisodes": cfg.search_on_add,
                    "searchForCutoffUnmetEpisodes": false,
                }),
            ),
        ];
        if args.bool("anime") {
            fields.push(("seriesType", json!("anime")));
        }
        fields
    }

    fn detail(item: &Item) -> Option<String> {
        let seasons = item
            .raw
            .get("seasons")?
            .as_array()?
            .iter()
            .filter(|s| s.get("seasonNumber").and_then(Value::as_i64).unwrap_or(0) > 0)
            .count();
        match seasons {
            0 => None,
            1 => Some("1 season".into()),
            n => Some(format!("{n} seasons")),
        }
    }

    fn link(item: &Item) -> Option<String> {
        item.int("tvdbId")
            .map(|id| format!("https://www.thetvdb.com/dereferrer/series/{id}"))
            .or_else(|| item.imdb_link())
    }

    fn complete(item: &Item) -> bool {
        let stats = item.raw.get("statistics");
        let count = |k: &str| {
            stats
                .and_then(|s| s.get(k))
                .and_then(Value::as_i64)
                .unwrap_or(0)
        };
        count("episodeCount") > 0 && count("episodeFileCount") >= count("episodeCount")
    }

    fn parts(item: &Item) -> Vec<(i64, String)> {
        let Some(seasons) = item.raw.get("seasons").and_then(Value::as_array) else {
            return Vec::new();
        };
        seasons
            .iter()
            .filter_map(|s| {
                let n = s.get("seasonNumber")?.as_i64().filter(|n| *n > 0)?;
                let stats = s.get("statistics");
                let episodes = stats
                    .and_then(|st| {
                        st.get("totalEpisodeCount")
                            .or_else(|| st.get("episodeCount"))
                    })
                    .and_then(Value::as_i64)
                    .filter(|e| *e > 0);
                let have = stats
                    .and_then(|st| st.get("episodeFileCount"))
                    .and_then(Value::as_i64)
                    .unwrap_or(0);
                let label = match episodes {
                    Some(e) if have > 0 => format!("Season {n} ({have}/{e} episodes downloaded)"),
                    Some(e) => format!("Season {n} ({e} episodes)"),
                    None => format!("Season {n}"),
                };
                Some((n, label))
            })
            .collect()
    }

    fn release_query(id: i64, part: Option<i64>) -> Vec<(&'static str, String)> {
        let mut q = vec![("seriesId", id.to_string())];
        if let Some(season) = part {
            q.push(("seasonNumber", season.to_string()));
        }
        q
    }

    fn status(item: &Item) -> String {
        let monitored = if item.monitored {
            "monitored"
        } else {
            "not monitored"
        };
        let stats = item.raw.get("statistics");
        let count = |k: &str| stats.and_then(|s| s.get(k)).and_then(Value::as_i64);
        match (count("episodeFileCount"), count("episodeCount")) {
            (Some(have), Some(all)) if all > 0 => {
                format!("{monitored}, {have}/{all} episodes downloaded")
            }
            _ => monitored.to_owned(),
        }
    }
}

pub fn load(setup: &Setup) -> anyhow::Result<Option<Arc<dyn Plugin>>> {
    Library::<Sonarr>::load(setup)
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;
    use crate::plugins::arr::{add_body, label, page_url, parse_items, tests::service};

    fn found() -> Vec<Item> {
        parse_items(json!([
            {"title": "Severance", "year": 2022, "tvdbId": 371980, "imdbId": "tt11280740",
             "titleSlug": "severance", "seriesType": "standard", "seasonFolder": false,
             "seasons": [{"seasonNumber": 0}, {"seasonNumber": 1}, {"seasonNumber": 2}]},
            {"title": "Frieren", "year": 2023, "tvdbId": 424536, "id": 7, "monitored": true,
             "seasons": [{"seasonNumber": 1}],
             "statistics": {"episodeFileCount": 20, "episodeCount": 28}},
            {"title": "Pilot Only", "seasons": []}
        ]))
        .unwrap()
    }

    fn args(anime: bool) -> Args {
        Args(BTreeMap::from([("anime".to_owned(), json!(anime))]))
    }

    #[test]
    fn labels_links_status() {
        let f = found();
        assert_eq!(label::<Sonarr>(&f[0]), "Severance (2022) · 2 seasons");
        assert_eq!(
            label::<Sonarr>(&f[1]),
            "Frieren (2023) · 1 season · in library"
        );
        assert_eq!(label::<Sonarr>(&f[2]), "Pilot Only");
        assert_eq!(
            Sonarr::link(&f[0]).as_deref(),
            Some("https://www.thetvdb.com/dereferrer/series/371980")
        );
        let web = url::Url::parse("https://sonarr.example/").unwrap();
        assert_eq!(
            page_url::<Sonarr>(&web, &f[0]).as_deref(),
            Some("https://sonarr.example/series/severance")
        );
        assert_eq!(
            Sonarr::status(&f[1]),
            "monitored, 20/28 episodes downloaded"
        );
        assert_eq!(Sonarr::status(&f[0]), "not monitored");
        assert!(!Sonarr::complete(&f[1]) && !Sonarr::complete(&f[0]));
        assert_eq!(
            Sonarr::parts(&f[0]),
            vec![(1, "Season 1".to_owned()), (2, "Season 2".to_owned())]
        );
        let added = parse_items(json!([{"title": "X", "id": 3, "seasons": [
            {"seasonNumber": 1, "statistics": {"episodeFileCount": 2, "episodeCount": 8, "totalEpisodeCount": 10}},
            {"seasonNumber": 2, "statistics": {"episodeFileCount": 0, "totalEpisodeCount": 6}}
        ]}]))
        .unwrap();
        assert_eq!(
            Sonarr::parts(&added[0]),
            vec![
                (1, "Season 1 (2/10 episodes downloaded)".to_owned()),
                (2, "Season 2 (6 episodes)".to_owned())
            ]
        );
        assert_eq!(
            Sonarr::release_query(3, Some(2)),
            vec![
                ("seriesId", "3".to_owned()),
                ("seasonNumber", "2".to_owned())
            ]
        );
    }

    #[test]
    fn add_body_and_anime() {
        let f = found();
        let cfg = LibraryConfig {
            anime_root_folder: Some("/media/anime".into()),
            ..LibraryConfig::default()
        };
        let b = add_body::<Sonarr>(&f[0], &cfg, &args(false), 4, "/media/series");
        assert_eq!(b["tvdbId"], 371980);
        assert_eq!(b["qualityProfileId"], 4);
        assert_eq!(b["rootFolderPath"], "/media/series");
        assert_eq!(b["monitored"], true);
        assert_eq!(b["seasonFolder"], true);
        assert_eq!(b["seriesType"], "standard");
        assert_eq!(
            b["addOptions"],
            json!({"monitor": "all", "searchForMissingEpisodes": true, "searchForCutoffUnmetEpisodes": false})
        );
        let b = add_body::<Sonarr>(&f[0], &cfg, &args(true), 4, "/media/anime");
        assert_eq!(b["seriesType"], "anime");
        assert_eq!(Sonarr::root_folder(&cfg, &args(true)), Some("/media/anime"));
        assert_eq!(Sonarr::root_folder(&cfg, &args(false)), None);
        let plain = LibraryConfig::default();
        assert_eq!(Sonarr::root_folder(&plain, &args(true)), None);
    }

    #[test]
    fn config_checks() {
        let svc = service("http://127.0.0.1:1", None);
        let build = |s: &str| Library::<Sonarr>::build(Some(&svc), &toml::from_str(s).unwrap());
        assert!(build("").unwrap().is_some());
        assert!(build("monitor = \"firstseason\"").is_ok());
        assert!(build("monitor = \"everything\"").is_err());
        assert!(build("season_folder = false\nanime_root_folder = \"/media/anime\"").is_ok());
        // radarr-only option
        assert!(build("minimum_availability = \"released\"").is_err());
    }

    /// Needs a throwaway Sonarr on `SONARR_URL` with `SONARR_API_KEY` (see
    /// dev/README.md): adds Severance without searching, and checks that
    /// adding it again is refused.
    #[tokio::test]
    #[ignore = "adds to a Sonarr, set SONARR_URL and SONARR_API_KEY of a throwaway one"]
    async fn live_add() {
        let svc = service(
            &std::env::var("SONARR_URL").expect("SONARR_URL"),
            Some(&std::env::var("SONARR_API_KEY").expect("SONARR_API_KEY")),
        );
        let lib = Library::<Sonarr>::build(
            Some(&svc),
            &toml::from_str("search_on_add = false").unwrap(),
        )
        .unwrap()
        .unwrap();
        let found = lib.lookup("severance").await.unwrap();
        println!(
            "{:#?}",
            found.iter().map(label::<Sonarr>).collect::<Vec<_>>()
        );
        let item = found
            .iter()
            .find(|i| i.int("tvdbId") == Some(371980))
            .unwrap();
        if !item.in_library() {
            let added = lib.add(item, &args(false)).await.unwrap();
            assert!(added.in_library(), "{added:?}");
        }
        let again = lib.add(item, &args(false)).await.unwrap_err().to_string();
        println!("second add: {again}");
        assert!(again.contains("already"), "{again}");
    }
}

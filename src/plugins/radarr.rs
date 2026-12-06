//! `!movie <title>`: searches Radarr, posts the results as a poll, and adds
//! the movie the sender picks (monitored, searched for). See [`super::arr`].
//!
//! Needs a `[services.radarr]` table whose requests carry the API key, e.g.
//! `header_files = { "X-Api-Key" = "/run/secrets/radarr_api_key" }`.

use serde_json::{Value, json};

use super::arr::{Item, Kind, Library, LibraryConfig, one_of};
use std::sync::Arc;

use crate::{
    command::Args,
    plugin::{Plugin, Setup},
};

/// Values Radarr accepts for `minimumAvailability`.
pub const AVAILABILITIES: &[&str] = &["announced", "inCinemas", "released"];

pub struct Radarr;

impl Kind for Radarr {
    const NAME: &'static str = "radarr";
    const APP: &'static str = "Radarr";
    const NOUN: &'static str = "movie";
    const COMMAND: &'static str = "movie";
    const ALIASES: &'static [&'static str] = &["radarr"];
    const LOOKUP_PATH: &'static str = "api/v3/movie/lookup";
    const ADD_PATH: &'static str = "api/v3/movie";
    const UPSTREAM: &'static str = "api.radarr.video";
    const PAGE_PATH: &'static str = "movie";
    const EXTRA_KEYS: &'static [&'static str] = &["minimum_availability"];

    fn check(cfg: &mut LibraryConfig) -> anyhow::Result<()> {
        cfg.minimum_availability = one_of(
            "minimum_availability",
            &cfg.minimum_availability,
            AVAILABILITIES,
        )?;
        Ok(())
    }

    fn add_fields(cfg: &LibraryConfig, _args: &Args) -> Vec<(&'static str, Value)> {
        vec![
            ("minimumAvailability", json!(cfg.minimum_availability)),
            (
                "addOptions",
                json!({ "searchForMovie": cfg.search_on_add, "monitor": "movieOnly" }),
            ),
        ]
    }

    fn link(item: &Item) -> Option<String> {
        item.int("tmdbId")
            .map(|id| format!("https://www.themoviedb.org/movie/{id}"))
            .or_else(|| item.imdb_link())
    }

    fn complete(item: &Item) -> bool {
        item.raw
            .get("hasFile")
            .and_then(Value::as_bool)
            .unwrap_or(false)
    }

    fn release_query(id: i64, _part: Option<i64>) -> Vec<(&'static str, String)> {
        vec![("movieId", id.to_string())]
    }

    fn status(item: &Item) -> String {
        let has_file = item
            .raw
            .get("hasFile")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        match (has_file, item.monitored) {
            (true, _) => "downloaded",
            (false, true) => "monitored, not downloaded yet",
            (false, false) => "not monitored",
        }
        .to_owned()
    }
}

pub fn load(setup: &Setup) -> anyhow::Result<Option<Arc<dyn Plugin>>> {
    Library::<Radarr>::load(setup)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plugins::arr::{add_body, label, page_url, parse_items, tests::service};

    fn found() -> Vec<Item> {
        parse_items(json!([
            {"title": "The Matrix", "year": 1999, "tmdbId": 603, "imdbId": "tt0133093",
             "overview": "Neo.", "titleSlug": "the-matrix-603", "folder": "The Matrix (1999)"},
            {"title": "The Matrix Reloaded", "year": 2003, "tmdbId": 604, "id": 12, "hasFile": true, "monitored": true},
            {"title": "Untitled", "imdbId": "tt9"}
        ]))
        .unwrap()
    }

    #[test]
    fn labels_links_status() {
        let f = found();
        assert_eq!(label::<Radarr>(&f[0]), "The Matrix (1999)");
        assert_eq!(
            label::<Radarr>(&f[1]),
            "The Matrix Reloaded (2003) · in library"
        );
        assert_eq!(
            Radarr::link(&f[0]).as_deref(),
            Some("https://www.themoviedb.org/movie/603")
        );
        assert_eq!(
            Radarr::link(&f[2]).as_deref(),
            Some("https://www.imdb.com/title/tt9/")
        );
        let web = url::Url::parse("https://radarr.example/sub/").unwrap();
        assert_eq!(
            page_url::<Radarr>(&web, &f[0]).as_deref(),
            Some("https://radarr.example/sub/movie/the-matrix-603")
        );
        assert_eq!(page_url::<Radarr>(&web, &f[2]), None);
        assert_eq!(Radarr::status(&f[1]), "downloaded");
        assert_eq!(Radarr::status(&f[0]), "not monitored");
        assert!(Radarr::complete(&f[1]) && !Radarr::complete(&f[0]));
        assert!(Radarr::parts(&f[0]).is_empty());
        assert_eq!(
            Radarr::release_query(12, None),
            vec![("movieId", "12".to_owned())]
        );
    }

    #[test]
    fn add_body_keeps_the_lookup_and_sets_options() {
        let f = found();
        let cfg = LibraryConfig::default();
        let b = add_body::<Radarr>(&f[0], &cfg, &Args::default(), 4, "/media/movies");
        assert_eq!(b["tmdbId"], 603);
        assert_eq!(b["titleSlug"], "the-matrix-603");
        assert_eq!(b["qualityProfileId"], 4);
        assert_eq!(b["rootFolderPath"], "/media/movies");
        assert_eq!(b["monitored"], true);
        assert_eq!(b["minimumAvailability"], "released");
        assert_eq!(
            b["addOptions"],
            json!({"searchForMovie": true, "monitor": "movieOnly"})
        );
        let cfg = LibraryConfig {
            search_on_add: false,
            ..cfg
        };
        let b = add_body::<Radarr>(&f[1], &cfg, &Args::default(), 4, "/m");
        assert!(b.get("id").is_none());
        assert_eq!(b["addOptions"]["searchForMovie"], false);
    }

    #[test]
    fn config_checks() {
        let svc = service("http://127.0.0.1:1", None);
        let build = |s: &str| Library::<Radarr>::build(Some(&svc), &toml::from_str(s).unwrap());
        assert!(
            Library::<Radarr>::build(None, &toml::Table::new())
                .unwrap()
                .is_none()
        );
        assert!(build("").unwrap().is_some());
        assert!(build("max_results = 0").is_err());
        assert!(build("max_results = 20").is_err());
        assert!(build("max_results = 19").is_ok());
        assert!(build("minimum_availability = \"soon\"").is_err());
        assert!(build("minimum_availability = \"incinemas\"").is_ok());
        // typos and sonarr-only options
        assert!(build("typo = 1").is_err());
        assert!(build("monitor = \"all\"").is_err());
    }

    /// Read only: searches a real Radarr on `RADARR_URL` with `RADARR_API_KEY`.
    #[tokio::test]
    #[ignore = "needs a running Radarr, set RADARR_URL and RADARR_API_KEY"]
    async fn live_lookup_only() {
        let svc = service(
            &std::env::var("RADARR_URL").expect("RADARR_URL"),
            Some(&std::env::var("RADARR_API_KEY").expect("RADARR_API_KEY")),
        );
        let term = std::env::var("ARR_TERM").unwrap_or_else(|_| "five nights at freddy's 2".into());
        let lib = Library::<Radarr>::build(Some(&svc), &toml::Table::new())
            .unwrap()
            .unwrap();
        let started = std::time::Instant::now();
        let found = lib.lookup(&term).await.unwrap();
        let labels: Vec<_> = found.iter().take(10).map(label::<Radarr>).collect();
        println!("{:.1?}: {labels:#?}", started.elapsed());
        assert!(!found.is_empty());
    }

    /// Needs a throwaway Radarr on `RADARR_URL` with `RADARR_API_KEY` (see
    /// dev/README.md): adds The Matrix without searching, and checks that
    /// adding it again is refused.
    #[tokio::test]
    #[ignore = "adds to a Radarr, set RADARR_URL and RADARR_API_KEY of a throwaway one"]
    async fn live_add() {
        let svc = service(
            &std::env::var("RADARR_URL").expect("RADARR_URL"),
            Some(&std::env::var("RADARR_API_KEY").expect("RADARR_API_KEY")),
        );
        let lib = Library::<Radarr>::build(
            Some(&svc),
            &toml::from_str("search_on_add = false").unwrap(),
        )
        .unwrap()
        .unwrap();
        let found = lib.lookup("tmdb:603").await.unwrap();
        let matrix = &found[0];
        if !matrix.in_library() {
            assert!(
                lib.add(matrix, &Args::default())
                    .await
                    .unwrap()
                    .in_library()
            );
        }
        let again = lib
            .add(matrix, &Args::default())
            .await
            .unwrap_err()
            .to_string();
        println!("second add: {again}");
        assert!(again.contains("already"), "{again}");
    }
}

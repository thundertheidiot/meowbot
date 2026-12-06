//! Minimal Subsonic API client, enough for Navidrome: search, random songs
//! and building authenticated stream URLs.
//!
//! Authenticates with a Navidrome API key (`nds_...`, made under "Players &
//! API keys" in the web UI), sent as the `apiKey` query parameter on its own:
//! Navidrome rejects it combined with `u`/`t`/`s`. It has to be a query
//! parameter rather than a header so that stream URLs handed to ffmpeg
//! authenticate themselves.

use anyhow::{Context, Result, bail};
use serde::Deserialize;
use serde_json::Value;

use crate::services::Service;

const API_VERSION: &str = "1.16.1";
const CLIENT_NAME: &str = "meowbot";

#[derive(Debug, Clone, Deserialize)]
pub struct Song {
    pub id: String,
    pub title: String,
    #[serde(default)]
    pub artist: Option<String>,
    #[serde(default)]
    pub album: Option<String>,
    /// Seconds.
    #[serde(default)]
    pub duration: Option<u64>,
}

impl std::fmt::Display for Song {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.artist {
            Some(a) => write!(f, "{a} – {}", self.title)?,
            None => write!(f, "{}", self.title)?,
        }
        if let Some(d) = self.duration {
            write!(f, " ({}:{:02})", d / 60, d % 60)?;
        }
        Ok(())
    }
}

pub struct Subsonic {
    svc: Service,
    api_key: String,
}

impl Subsonic {
    pub fn new(svc: Service, api_key: String) -> Self {
        Self { svc, api_key }
    }

    fn auth_params(&self) -> [(&'static str, &str); 3] {
        [
            ("apiKey", self.api_key.as_str()),
            ("v", API_VERSION),
            ("c", CLIENT_NAME),
        ]
    }

    async fn call(&self, endpoint: &str, params: &[(&str, String)]) -> Result<Value> {
        let resp = self
            .svc
            .get(&format!("rest/{endpoint}"))?
            .query(&self.auth_params())
            .query(&[("f", "json")])
            .query(params)
            .send()
            .await
            .with_context(|| format!("subsonic {endpoint}"))?;
        let status = resp.status();
        let body: Value = resp
            .json()
            .await
            .with_context(|| format!("subsonic {endpoint}: bad json ({status})"))?;
        let r = &body["subsonic-response"];
        if !status.is_success() || r["status"] != "ok" {
            bail!("subsonic {endpoint} failed ({status}): {}", r["error"]);
        }
        Ok(r.clone())
    }

    fn songs(v: &Value) -> Result<Vec<Song>> {
        match v {
            Value::Null => Ok(vec![]),
            Value::Array(_) => Ok(serde_json::from_value(v.clone())?),
            // Some servers collapse single-element lists into an object.
            Value::Object(_) => Ok(vec![serde_json::from_value(v.clone())?]),
            _ => bail!("unexpected song list: {v}"),
        }
    }

    pub async fn ping(&self) -> Result<()> {
        self.call("ping", &[]).await.map(drop)
    }

    pub async fn search(&self, query: &str, count: usize) -> Result<Vec<Song>> {
        let r = self
            .call(
                "search3",
                &[
                    ("query", query.into()),
                    ("songCount", count.to_string()),
                    ("artistCount", "0".into()),
                    ("albumCount", "0".into()),
                ],
            )
            .await?;
        Self::songs(&r["searchResult3"]["song"])
    }

    pub async fn random(&self, count: usize) -> Result<Vec<Song>> {
        let r = self
            .call("getRandomSongs", &[("size", count.to_string())])
            .await?;
        Self::songs(&r["randomSongs"]["song"])
    }

    /// A self-authenticating URL for the original file (`format=raw`, no
    /// server-side transcoding). ffmpeg reads it directly, so seekable
    /// containers like m4a with a trailing moov atom still work.
    pub fn stream_url(&self, id: &str) -> String {
        let mut url = self.svc.url("rest/stream").expect("valid service url");
        {
            let mut q = url.query_pairs_mut();
            for (k, v) in self.auth_params() {
                q.append_pair(k, v);
            }
            q.append_pair("id", id);
            q.append_pair("format", "raw");
        }
        url.into()
    }
}

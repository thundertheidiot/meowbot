//! HTTP clients for local services declared under `[services.<name>]`.

use std::{collections::BTreeMap, sync::Arc, time::Duration};

use anyhow::{Context, Result, anyhow};
use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use url::Url;

use crate::config::ServiceConfig;

/// One configured service: a base URL plus a client carrying its auth.
#[derive(Debug, Clone)]
pub struct Service {
    pub name: String,
    pub base: Url,
    pub client: reqwest::Client,
}

impl Service {
    fn build(name: &str, cfg: &ServiceConfig) -> Result<Self> {
        let mut base = Url::parse(&cfg.url).with_context(|| format!("service {name}: bad url"))?;
        // so that `join("add")` keeps any path prefix
        if !base.path().ends_with('/') {
            base.set_path(&format!("{}/", base.path()));
        }

        let mut headers = HeaderMap::new();
        let mut put = |k: &str, v: &str| -> Result<()> {
            headers.insert(
                HeaderName::from_bytes(k.as_bytes())?,
                HeaderValue::from_str(v.trim_end())?,
            );
            Ok(())
        };
        for (k, v) in &cfg.headers {
            put(k, v)?;
        }
        for (k, f) in &cfg.header_files {
            let v = std::fs::read_to_string(f)
                .with_context(|| format!("service {name}: reading {}", f.display()))?;
            put(k, &v)?;
        }
        if let Some(user) = &cfg.basic_auth_user {
            use base64::Engine;
            let password = match &cfg.basic_auth_password_file {
                Some(f) => std::fs::read_to_string(f)?.trim_end().to_owned(),
                None => String::new(),
            };
            let token =
                base64::engine::general_purpose::STANDARD.encode(format!("{user}:{password}"));
            put("authorization", &format!("Basic {token}"))?;
        }

        let client = reqwest::Client::builder()
            .default_headers(headers)
            .timeout(Duration::from_secs(cfg.timeout_secs))
            .danger_accept_invalid_certs(cfg.insecure)
            .user_agent(concat!("meowbot/", env!("CARGO_PKG_VERSION")))
            .build()?;
        Ok(Self {
            name: name.to_owned(),
            base,
            client,
        })
    }

    /// Absolute URL for a path relative to the service base.
    pub fn url(&self, path: &str) -> Result<Url> {
        Ok(self.base.join(path.trim_start_matches('/'))?)
    }

    pub fn get(&self, path: &str) -> Result<reqwest::RequestBuilder> {
        Ok(self.client.get(self.url(path)?))
    }

    pub fn post(&self, path: &str) -> Result<reqwest::RequestBuilder> {
        Ok(self.client.post(self.url(path)?))
    }
}

/// All configured services, shared by every plugin.
#[derive(Debug, Clone, Default)]
pub struct Services(Arc<BTreeMap<String, Service>>);

impl Services {
    pub fn from_config(cfg: &BTreeMap<String, ServiceConfig>) -> Result<Self> {
        let services = cfg
            .iter()
            .map(|(name, c)| Ok((name.clone(), Service::build(name, c)?)))
            .collect::<Result<_>>()?;
        Ok(Self(Arc::new(services)))
    }

    pub fn get(&self, name: &str) -> Option<&Service> {
        self.0.get(name)
    }

    /// Like [`get`](Self::get) but an error naming the missing config table.
    pub fn require(&self, name: &str) -> Result<&Service> {
        self.get(name).ok_or_else(|| {
            anyhow!("service `{name}` is not configured, add a [services.{name}] table")
        })
    }
}

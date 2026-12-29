//! The poll transport of the MCP Events extension, which hands replies back to
//! the session that asked.
//!
//! Beta specification:
//! <https://github.com/modelcontextprotocol/ext-events/blob/c77b84395eff0ae32f53b0516c2214fe276ed050/specification/beta/events/events.mdx>
//!
//! rmcp doesn't know this extension, so its methods arrive as custom requests.
//! Whose replies a poll reads comes from the bearer token and the session in
//! `_meta`, never from the subscription's arguments.

use std::time::{SystemTime, UNIX_EPOCH};

use axum::http::request::Parts;
use base64::{Engine as _, prelude::BASE64_STANDARD};
use chrono::{DateTime, SecondsFormat};
use rmcp::{
    ErrorData, RoleServer,
    model::{
        CustomRequest, CustomResult, ErrorCode, ExtensionCapabilities, JsonObject, ProtocolVersion,
    },
    service::RequestContext,
};
use serde::Deserialize;
use serde_json::{Value, json};
use tracing::error;

use super::{Delivery, Page, Replies, Target, origin, target};

const EXTENSION: &str = "io.modelcontextprotocol/events";
const REPLY: &str = "reply";

const NOT_FOUND: ErrorCode = ErrorCode(-32023);
const FORBIDDEN: ErrorCode = ErrorCode(-32024);
const UNSUPPORTED: ErrorCode = ErrorCode(-32026);

const MAX_EVENTS: usize = 50;
/// albedo refuses results over 256 KiB, so stay clear of that.
const MAX_RESULT: usize = 200 * 1024;
const NEXT_POLL_MS: u64 = 3_000;

/// Where polls read from. Reading must not consume anything: a client polls an
/// old cursor again when it could not save the last page.
pub(super) trait Feed: Sync {
    fn poll(
        &self,
        target: &Target,
        cursor: Option<&str>,
        limit: usize,
    ) -> impl Future<Output = Result<Page, String>> + Send;
}

impl Feed for Replies {
    async fn poll(
        &self,
        target: &Target,
        cursor: Option<&str>,
        limit: usize,
    ) -> Result<Page, String> {
        Replies::poll(self, target, cursor, limit).await
    }
}

/// What `capabilities.extensions` says when replies are on.
pub(super) fn capability() -> ExtensionCapabilities {
    ExtensionCapabilities::from([(EXTENSION.into(), JsonObject::new())])
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PollParams {
    name: String,
    arguments: Option<JsonObject>,
    cursor: Option<String>,
    max_age_ms: Option<u64>,
    max_events: Option<usize>,
}

/// Answers `events/*`. Without a feed the extension is not offered.
pub(super) async fn handle<F: Feed>(
    feed: Option<&F>,
    request: CustomRequest,
    context: RequestContext<RoleServer>,
) -> Result<CustomResult, ErrorData> {
    let modern = context
        .protocol_version()
        .is_some_and(|version| version >= ProtocolVersion::V_2026_07_28);
    let Some(feed) = feed.filter(|_| modern) else {
        return Err(unknown_method(request.method));
    };
    match request.method.as_str() {
        "events/list" => Ok(CustomResult(list())),
        "events/poll" => poll(feed, request, &context).await.map(CustomResult),
        "events/stream" | "events/subscribe" => Err(ErrorData::new(
            UNSUPPORTED,
            "only poll delivery is supported",
            Some(json!({ "feature": "deliveryMode" })),
        )),
        _ => Err(unknown_method(request.method)),
    }
}

fn unknown_method(method: String) -> ErrorData {
    ErrorData::new(ErrorCode::METHOD_NOT_FOUND, method, None)
}

fn list() -> Value {
    json!({
        "resultType": "complete",
        "events": [{
            "name": REPLY,
            "description": "The user answered a message or poll this session sent.",
            "delivery": ["poll"],
            "inputSchema": { "type": "object", "additionalProperties": false },
            "payloadSchema": {
                "type": "object",
                "properties": {
                    "message_id": { "type": "string", "description": "The message or question answered." },
                    "poll_id": { "type": ["string", "null"] },
                    "sender": { "type": "string" },
                    "text": { "type": "string", "description": "The reply, or the label voted for." },
                    "choice": { "type": ["integer", "null"], "description": "The option voted for, from 1." },
                },
            },
        }],
    })
}

async fn poll<F: Feed>(
    feed: &F,
    request: CustomRequest,
    context: &RequestContext<RoleServer>,
) -> Result<Value, ErrorData> {
    let params: PollParams = request
        .params_as()
        .map_err(|e| ErrorData::invalid_params(e.to_string(), None))?
        .ok_or_else(|| ErrorData::invalid_params("missing params", None))?;
    // rmcp only checks this header for the methods it knows.
    if named(context).as_deref() != Some(params.name.as_str()) {
        return Err(ErrorData::new(
            ErrorCode::HEADER_MISMATCH,
            "the Mcp-Name header must match params.name",
            None,
        ));
    }
    if params.name != REPLY {
        return Err(ErrorData::new(
            NOT_FOUND,
            "unknown event",
            Some(json!({ "kind": "event" })),
        ));
    }
    if params.arguments.is_some_and(|a| !a.is_empty()) {
        return Err(ErrorData::invalid_params("reply takes no arguments", None));
    }
    let mut limit = match params.max_events {
        Some(0) => {
            return Err(ErrorData::invalid_params(
                "maxEvents must be positive",
                None,
            ));
        }
        limit => limit.unwrap_or(MAX_EVENTS).min(MAX_EVENTS),
    };
    let (source, session) = origin(context).map_err(|e| ErrorData::new(FORBIDDEN, e, None))?;
    let target = session
        .and_then(|session| target(source, &session))
        .ok_or_else(|| {
            ErrorData::new(
                FORBIDDEN,
                "replies need the calling session in _meta[\"sh.albedo/session\"]",
                None,
            )
        })?;
    // Null starts from now, so there is nothing old to skip.
    let oldest = params
        .cursor
        .as_ref()
        .and(params.max_age_ms)
        .map_or(0, |age| now().saturating_sub(age));

    loop {
        let page = feed
            .poll(&target, params.cursor.as_deref(), limit)
            .await
            .map_err(|e| {
                error!("notify: reading replies failed: {e}");
                ErrorData::internal_error("reading replies failed", None)
            })?;
        let count = page.items.len();
        let result = render(page, oldest);
        // The cursor covers the whole page, so ask for a shorter page instead
        // of cutting this one.
        if count > 1 && result.to_string().len() > MAX_RESULT {
            limit = count / 2;
            continue;
        }
        return Ok(result);
    }
}

fn render(page: Page, oldest: u64) -> Value {
    let (events, expired): (Vec<Delivery>, Vec<Delivery>) =
        page.items.into_iter().partition(|item| item.at >= oldest);
    let events: Vec<Value> = events
        .into_iter()
        .map(|item| {
            json!({
                "eventId": item.id,
                "name": REPLY,
                "timestamp": rfc3339(item.at),
                "data": item.data,
            })
        })
        .collect();
    json!({
        "resultType": "complete",
        "events": events,
        "cursor": page.cursor,
        "truncated": page.truncated || !expired.is_empty(),
        "hasMore": page.more,
        "nextPollMs": NEXT_POLL_MS,
    })
}

/// The request's one `Mcp-Name` header, decoded.
fn named(context: &RequestContext<RoleServer>) -> Option<String> {
    let parts = context.extensions.get::<Parts>()?;
    let mut values = parts.headers.get_all("mcp-name").iter();
    let value = values.next()?.to_str().ok()?;
    if values.next().is_some() {
        return None;
    }
    match value
        .strip_prefix("=?base64?")
        .and_then(|v| v.strip_suffix("?="))
    {
        Some(encoded) => String::from_utf8(BASE64_STANDARD.decode(encoded).ok()?).ok(),
        None => Some(value.to_owned()),
    }
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

/// Unix milliseconds as RFC 3339 in UTC.
fn rfc3339(ms: u64) -> String {
    // Keep four-digit years, whatever a remote homeserver claims.
    let ms = ms.min(253_402_300_799_999) as i64;
    DateTime::from_timestamp_millis(ms)
        .unwrap_or_default()
        .to_rfc3339_opts(SecondsFormat::Millis, true)
}

#[cfg(test)]
mod tests {
    use std::{collections::BTreeMap, sync::Arc};

    use axum::{Router, middleware};
    use rmcp::{
        ServerHandler,
        model::{ServerCapabilities, ServerConfig},
        transport::streamable_http_server::{
            StreamableHttpServerConfig, StreamableHttpService, session::local::LocalSessionManager,
        },
    };

    use super::*;
    use crate::plugins::notify::{SourceConfig, authorize, load_tokens};

    const TOKEN: &str = "events-test-token-one";
    const OTHER: &str = "events-test-token-two";
    const VERSION: &str = "2026-07-28";

    /// Replies for one target, with the index of the next one as the cursor.
    #[derive(Clone)]
    struct Fake {
        target: Target,
        items: Vec<(String, u64, Value)>,
    }

    impl Feed for Fake {
        async fn poll(
            &self,
            target: &Target,
            cursor: Option<&str>,
            limit: usize,
        ) -> Result<Page, String> {
            if cursor == Some("broken") {
                return Err("secret detail".into());
            }
            let items: &[_] = if *target == self.target {
                &self.items
            } else {
                &[]
            };
            let start = cursor.map_or(items.len(), |c| c.parse().unwrap());
            let end = items.len().min(start + limit);
            Ok(Page {
                cursor: end.to_string(),
                truncated: false,
                more: end < items.len(),
                items: items[start.min(end)..end]
                    .iter()
                    .cloned()
                    .map(|(id, at, data)| Delivery { id, at, data })
                    .collect(),
            })
        }
    }

    #[derive(Clone)]
    struct Stub(Option<Fake>);

    impl ServerHandler for Stub {
        fn get_info(&self) -> ServerConfig {
            let mut capabilities = ServerCapabilities::default();
            if self.0.is_some() {
                capabilities.extensions = Some(capability());
            }
            ServerConfig::new(capabilities)
        }

        async fn on_custom_request(
            &self,
            request: CustomRequest,
            context: RequestContext<RoleServer>,
        ) -> Result<CustomResult, ErrorData> {
            handle(self.0.as_ref(), request, context).await
        }
    }

    /// Serves `stub` as notify does: bearer tokens in front of rmcp.
    async fn serve(stub: Stub) -> String {
        let dir = std::env::temp_dir().join(format!("meowbot-events-{:x}", rand::random::<u64>()));
        std::fs::create_dir(&dir).unwrap();
        let mut sources = BTreeMap::new();
        for (name, token) in [("one", TOKEN), ("two", OTHER)] {
            let file = dir.join(name);
            std::fs::write(&file, token).unwrap();
            let source: SourceConfig = serde_json::from_value(json!({
                "machine": "desktop", "harness": "albedo", "token_file": file,
            }))
            .unwrap();
            sources.insert(name.to_owned(), source);
        }
        let tokens = load_tokens(sources).unwrap();
        std::fs::remove_dir_all(&dir).unwrap();

        let service = StreamableHttpService::new(
            move || Ok(stub.clone()),
            Arc::new(LocalSessionManager::default()),
            StreamableHttpServerConfig::default(),
        );
        let app = Router::new()
            .nest_service("/mcp", service)
            .layer(middleware::from_fn_with_state(tokens, authorize));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/mcp", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        url
    }

    /// One request framed as albedo frames it.
    struct Call<'a> {
        token: &'a str,
        session: Option<&'a str>,
        name: Option<&'a str>,
    }

    const CALL: Call = Call {
        token: TOKEN,
        session: Some("s1"),
        name: Some(REPLY),
    };

    impl Call<'_> {
        async fn send(&self, url: &str, method: &str, mut params: Value) -> (u16, Value) {
            let mut meta = json!({
                "io.modelcontextprotocol/protocolVersion": VERSION,
                "io.modelcontextprotocol/clientInfo": { "name": "albedo", "version": "1" },
                "io.modelcontextprotocol/clientCapabilities": { "extensions": { EXTENSION: {} } },
            });
            if let Some(id) = self.session {
                meta["sh.albedo/session"] = json!({ "id": id, "name": "a session" });
            }
            params["_meta"] = meta;
            let mut request = reqwest::Client::new()
                .post(url)
                .bearer_auth(self.token)
                .header("accept", "application/json, text/event-stream")
                .header("content-type", "application/json")
                .header("mcp-protocol-version", VERSION)
                .header("mcp-method", method);
            if let Some(name) = self.name {
                request = request.header("mcp-name", name);
            }
            let body = json!({ "jsonrpc": "2.0", "id": 1, "method": method, "params": params });
            let response = request.body(body.to_string()).send().await.unwrap();
            let status = response.status().as_u16();
            let text = response.text().await.unwrap();
            let answer = serde_json::from_str(&text).ok().or_else(|| {
                text.lines()
                    .filter_map(|line| line.strip_prefix("data:"))
                    .find_map(|data| serde_json::from_str(data.trim()).ok())
            });
            (status, answer.unwrap_or(Value::String(text)))
        }

        async fn poll(&self, url: &str, params: Value) -> (u16, Value) {
            self.send(url, "events/poll", params).await
        }
    }

    fn fake(items: Vec<(String, u64, Value)>) -> Stub {
        Stub(Some(Fake {
            target: Target {
                source: "one".into(),
                session: "s1".into(),
            },
            items,
        }))
    }

    fn items(count: usize, text: &str) -> Vec<(String, u64, Value)> {
        (0..count)
            .map(|i| (format!("$e{i}"), now(), json!({ "text": text })))
            .collect()
    }

    fn params(cursor: Option<&str>) -> Value {
        json!({ "name": REPLY, "arguments": {}, "cursor": cursor, "maxEvents": 50 })
    }

    #[tokio::test]
    async fn discovers_and_lists_the_reply_event() {
        let url = serve(fake(vec![])).await;
        let call = Call { name: None, ..CALL };
        let (status, answer) = call.send(&url, "server/discover", json!({})).await;
        assert_eq!(status, 200, "{answer}");
        let result = &answer["result"];
        assert_eq!(result["capabilities"]["extensions"][EXTENSION], json!({}));
        assert!(
            result["supportedVersions"]
                .as_array()
                .unwrap()
                .contains(&json!(VERSION)),
            "{answer}"
        );

        let (status, answer) = call.send(&url, "events/list", json!({})).await;
        assert_eq!(status, 200, "{answer}");
        assert_eq!(answer["result"]["resultType"], "complete");
        let events = answer["result"]["events"].as_array().unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0]["name"], REPLY);
        assert_eq!(events[0]["delivery"], json!(["poll"]));
        assert!(events[0]["inputSchema"].is_object() && events[0]["payloadSchema"].is_object());
    }

    #[tokio::test]
    async fn polls_from_the_tip_then_from_a_cursor() {
        let at = 1_709_210_096_789;
        let url = serve(fake(vec![("$a".into(), at, json!({ "text": "yes" }))])).await;
        // null and absent both start from now
        for params in [params(None), json!({ "name": REPLY })] {
            let (_, answer) = CALL.poll(&url, params).await;
            assert_eq!(answer["result"]["events"], json!([]), "{answer}");
            assert_eq!(answer["result"]["cursor"], "1");
        }
        let (status, answer) = CALL.poll(&url, params(Some("0"))).await;
        assert_eq!(status, 200);
        assert_eq!(
            answer["result"],
            json!({
                "resultType": "complete",
                "events": [{
                    "eventId": "$a",
                    "name": REPLY,
                    "timestamp": "2024-02-29T12:34:56.789Z",
                    "data": { "text": "yes" },
                }],
                "cursor": "1",
                "truncated": false,
                "hasMore": false,
                "nextPollMs": NEXT_POLL_MS,
            })
        );
    }

    #[tokio::test]
    async fn only_the_asking_source_and_session_see_a_reply() {
        let url = serve(fake(items(1, "hi"))).await;
        for call in [
            Call {
                token: OTHER,
                ..CALL
            },
            Call {
                session: Some("s2"),
                ..CALL
            },
        ] {
            let (_, answer) = call.poll(&url, params(Some("0"))).await;
            assert_eq!(answer["result"]["events"], json!([]), "{answer}");
        }
        let (_, answer) = Call {
            session: None,
            ..CALL
        }
        .poll(&url, params(Some("0")))
        .await;
        assert_eq!(answer["error"]["code"], -32024, "{answer}");
        // a session named in the arguments is refused, not used
        let mut named = params(Some("0"));
        named["arguments"] = json!({ "session": "s1" });
        let (_, answer) = Call {
            session: Some("s2"),
            ..CALL
        }
        .poll(&url, named)
        .await;
        assert_eq!(answer["error"]["code"], -32602, "{answer}");
        let (status, _) = Call {
            token: "not-a-configured-token",
            ..CALL
        }
        .poll(&url, params(None))
        .await;
        assert_eq!(status, 401);
    }

    #[tokio::test]
    async fn refuses_bad_requests() {
        let url = serve(fake(items(1, "hi"))).await;
        for name in [None, Some("other"), Some("=?base64?!?=")] {
            let (status, answer) = Call { name, ..CALL }.poll(&url, params(None)).await;
            assert_eq!((status, &answer["error"]["code"]), (400, &json!(-32020)));
        }
        let encoded = Call {
            name: Some("=?base64?cmVwbHk=?="),
            ..CALL
        };
        let (status, answer) = encoded.poll(&url, params(None)).await;
        assert_eq!(status, 200);
        assert!(answer["result"].is_object(), "{answer}");

        let unknown = Call {
            name: Some("other"),
            ..CALL
        };
        let (_, answer) = unknown.poll(&url, json!({ "name": "other" })).await;
        assert_eq!(answer["error"]["code"], -32023, "{answer}");
        for bad in [
            json!({}),
            json!({ "name": REPLY, "cursor": 1 }),
            json!({ "name": REPLY, "maxEvents": 0 }),
            json!({ "name": REPLY, "maxAgeMs": -1 }),
        ] {
            let (_, answer) = CALL.poll(&url, bad.clone()).await;
            assert_eq!(answer["error"]["code"], -32602, "{bad}: {answer}");
        }
        let (_, answer) = CALL.send(&url, "events/stream", params(None)).await;
        assert_eq!(answer["error"]["code"], -32026, "{answer}");
        let (_, answer) = CALL.poll(&url, params(Some("broken"))).await;
        assert_eq!(answer["error"]["code"], -32603, "{answer}");
        assert!(!answer.to_string().contains("secret"), "{answer}");
    }

    #[tokio::test]
    async fn is_absent_when_replies_are_off() {
        let url = serve(Stub(None)).await;
        let (_, answer) = CALL.send(&url, "server/discover", json!({})).await;
        assert!(answer["result"]["capabilities"]["extensions"].is_null());
        for method in ["events/list", "events/poll"] {
            let (status, answer) = CALL.send(&url, method, params(None)).await;
            assert_eq!((status, &answer["error"]["code"]), (404, &json!(-32601)));
        }
    }

    #[tokio::test]
    async fn pages_stay_within_count_and_size() {
        let url = serve(fake(items(60, "hi"))).await;
        let mut many = params(Some("0"));
        many["maxEvents"] = json!(1000);
        let (_, answer) = CALL.poll(&url, many).await;
        assert_eq!(answer["result"]["events"].as_array().unwrap().len(), 50);
        assert_eq!(answer["result"]["hasMore"], true);

        // 50 of these are over the size limit; every one still arrives once
        let url = serve(fake(items(50, &"x".repeat(12_000)))).await;
        let (mut cursor, mut seen) = ("0".to_owned(), vec![]);
        loop {
            let (_, answer) = CALL.poll(&url, params(Some(&cursor))).await;
            let result = &answer["result"];
            assert!(result.to_string().len() <= MAX_RESULT);
            for event in result["events"].as_array().unwrap() {
                seen.push(event["eventId"].as_str().unwrap().to_owned());
            }
            cursor = result["cursor"].as_str().unwrap().to_owned();
            if result["hasMore"] == false {
                break;
            }
        }
        assert_eq!(seen, (0..50).map(|i| format!("$e{i}")).collect::<Vec<_>>());
    }

    #[tokio::test]
    async fn max_age_skips_old_replies_and_says_so() {
        let mut items = items(2, "hi");
        items[0].1 = now() - 600_000;
        let url = serve(fake(items)).await;
        let mut aged = params(Some("0"));
        aged["maxAgeMs"] = json!(300_000);
        let (_, answer) = CALL.poll(&url, aged).await;
        let result = &answer["result"];
        assert_eq!(result["events"].as_array().unwrap().len(), 1);
        assert_eq!(result["events"][0]["eventId"], "$e1");
        assert_eq!(result["truncated"], true);
        assert_eq!(result["cursor"], "2");
    }

    #[test]
    fn timestamps_keep_four_digit_years() {
        assert_eq!(rfc3339(0), "1970-01-01T00:00:00.000Z");
        assert_eq!(rfc3339(u64::MAX), "9999-12-31T23:59:59.999Z");
    }
}

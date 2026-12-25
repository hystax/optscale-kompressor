//! The HTTP surface, driven the way a client drives it.
//!
//! Every test here goes through the real [`axum::Router`] — middleware, body
//! limit, error envelope and all — because most of what this crate owns lives
//! in the layers rather than in the handlers, and a test that called a handler
//! directly would assert none of it.

// Each test file is its own binary, and none of them uses all of this.
#![allow(dead_code)]

pub(crate) mod deployment;

use std::sync::Arc;

use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use http_body_util::BodyExt;
use kompressor_core::config::{ApiKey, AuthMode, RefsBackend};
use kompressor_core::{AppCore, Config};
use kompressor_engine::RefId;
use kompressor_stats::{StatsConfig, StatsHandle, StatsSink};
use kompressor_store::types::{Lookup, PutMeta, RefStore, StoreError, StoreStats, Tenant};
use serde_json::{Value, json};
use tower::ServiceExt;

// ---------------------------------------------------------------------------
// harness
// ---------------------------------------------------------------------------

pub(crate) struct Harness {
    pub(crate) router: Router,
    pub(crate) sink: StatsSink,
    pub(crate) stats: Option<StatsHandle>,
    pub(crate) _dir: Option<tempfile::TempDir>,
}

impl Harness {
    /// A server with in-memory refs and no statistics: what most assertions
    /// here need, and nothing that touches the disk.
    pub(crate) fn memory() -> Harness {
        Harness::build(|_| {}, None, None)
    }

    /// A server whose configuration is tweaked before anything is built.
    pub(crate) fn with_config(tweak: impl FnOnce(&mut Config)) -> Harness {
        Harness::build(tweak, None, None)
    }

    /// A server writing to a real statistics database, for the reporting
    /// endpoints: the queries under test are SQL over a real schema, and an
    /// in-memory fake would test none of it.
    pub(crate) fn with_stats() -> Harness {
        Harness::with_stats_and(|_| {}, kompressor_server::router)
    }

    /// Statistics on, a further config tweak, and the router to serve.
    pub(crate) fn with_stats_and(
        tweak: impl FnOnce(&mut Config),
        make_router: fn(Arc<kompressor_server::ServerState>) -> Router,
    ) -> Harness {
        let dir = tempfile::tempdir().expect("a temp dir");
        let path = dir.path().join("stats.db");
        let (sink, handle) =
            kompressor_stats::spawn(&StatsConfig::at(&path)).expect("the writer starts");
        let sink_for_core = sink.clone();
        let mut harness = Harness::build_with(
            move |config| {
                config.stats.enabled = true;
                config.stats.path = path.clone();
                tweak(config);
            },
            Some(sink_for_core),
            Some(dir),
            make_router,
        );
        harness.sink = sink;
        harness.stats = Some(handle);
        harness
    }

    pub(crate) fn build(
        tweak: impl FnOnce(&mut Config),
        sink: Option<StatsSink>,
        dir: Option<tempfile::TempDir>,
    ) -> Harness {
        Harness::build_with(tweak, sink, dir, kompressor_server::router)
    }

    pub(crate) fn build_with(
        tweak: impl FnOnce(&mut Config),
        sink: Option<StatsSink>,
        dir: Option<tempfile::TempDir>,
        make_router: fn(Arc<kompressor_server::ServerState>) -> Router,
    ) -> Harness {
        let mut config = Config::default();
        config.refs.backend = RefsBackend::Memory;
        config.stats.enabled = false;
        tweak(&mut config);

        let sink = sink.unwrap_or_else(kompressor_stats::null_sink);
        let refs = kompressor_core::build_ref_store(&config).expect("a memory store opens");
        let core = Arc::new(AppCore::new(config, refs, sink.clone()));
        let state = kompressor_server::ServerState::new(core);
        Harness {
            router: make_router(state),
            sink,
            stats: None,
            _dir: dir,
        }
    }

    /// A server whose ref store answers every call with an error.
    pub(crate) fn broken_store() -> Harness {
        let mut config = Config::default();
        config.refs.backend = RefsBackend::Memory;
        config.stats.enabled = false;
        let core = Arc::new(AppCore::new(
            config,
            Arc::new(BrokenStore),
            kompressor_stats::null_sink(),
        ));
        let state = kompressor_server::ServerState::new(core);
        Harness {
            router: kompressor_server::router(state),
            sink: kompressor_stats::null_sink(),
            stats: None,
            _dir: None,
        }
    }

    pub(crate) async fn send(&self, request: Request<Body>) -> (StatusCode, Value, String) {
        let response = self
            .router
            .clone()
            .oneshot(request)
            .await
            .expect("the router answers");
        let status = response.status();
        let request_id = response
            .headers()
            .get("x-request-id")
            .and_then(|value| value.to_str().ok())
            .unwrap_or_default()
            .to_string();
        let bytes = response
            .into_body()
            .collect()
            .await
            .expect("a body")
            .to_bytes();
        let value = serde_json::from_slice(&bytes)
            .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&bytes).into_owned()));
        (status, value, request_id)
    }

    pub(crate) async fn post(&self, path: &str, body: Value) -> (StatusCode, Value) {
        let (status, value, _) = self.post_with(path, body, &[]).await;
        (status, value)
    }

    pub(crate) async fn post_with(
        &self,
        path: &str,
        body: Value,
        headers: &[(&str, &str)],
    ) -> (StatusCode, Value, String) {
        let mut request = Request::builder()
            .method("POST")
            .uri(path)
            .header("content-type", "application/json");
        for (name, value) in headers {
            request = request.header(*name, *value);
        }
        let request = request
            .body(Body::from(serde_json::to_vec(&body).expect("a body")))
            .expect("a request");
        self.send(request).await
    }

    pub(crate) async fn get(&self, path: &str) -> (StatusCode, Value) {
        let (status, value, _) = self.get_with(path, &[]).await;
        (status, value)
    }

    pub(crate) async fn delete_with(
        &self,
        path: &str,
        headers: &[(&str, &str)],
    ) -> (StatusCode, Value) {
        let mut request = Request::builder().method("DELETE").uri(path);
        for (name, value) in headers {
            request = request.header(*name, *value);
        }
        let request = request.body(Body::empty()).expect("a request");
        let (status, value, _) = self.send(request).await;
        (status, value)
    }

    pub(crate) async fn get_with(
        &self,
        path: &str,
        headers: &[(&str, &str)],
    ) -> (StatusCode, Value, String) {
        let mut request = Request::builder().method("GET").uri(path);
        for (name, value) in headers {
            request = request.header(*name, *value);
        }
        let request = request.body(Body::empty()).expect("a request");
        self.send(request).await
    }
}

/// A store that will not answer, for the probes.
pub(crate) struct BrokenStore;

impl RefStore for BrokenStore {
    fn put_many(
        &self,
        _tenant: &Tenant,
        _refs: &[(RefId, String)],
        _meta: &PutMeta,
    ) -> Result<(), StoreError> {
        Err(broken())
    }

    fn get(&self, _tenant: &Tenant, _id: &RefId, _touch: bool) -> Result<Lookup, StoreError> {
        Err(broken())
    }

    fn touch_many(&self, _tenant: &Tenant, _ids: &[RefId]) -> Result<usize, StoreError> {
        Err(broken())
    }

    fn purge_expired(&self, _now: u64) -> Result<u64, StoreError> {
        Err(broken())
    }

    fn stats(&self) -> Result<StoreStats, StoreError> {
        Err(broken())
    }

    fn stats_for(
        &self,
        _tenant: &kompressor_store::types::Tenant,
    ) -> Result<StoreStats, StoreError> {
        Err(broken())
    }
}

pub(crate) fn broken() -> StoreError {
    StoreError::CorruptRow {
        id: "k_000000000000".to_string(),
        detail: "this store is broken on purpose",
    }
}

/// A payload big and repetitive enough that every compressor is interested.
pub(crate) fn log_payload(lines: usize) -> String {
    (0..lines)
        .map(|i| {
            format!(
                "2026-01-02T03:04:{:02}Z INFO worker heartbeat seq={i} queue=7 latency_ms=12",
                i % 60
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

pub(crate) fn keyed_config(config: &mut Config) {
    config.auth.mode = AuthMode::ApiKeys;
    config.auth.secret = "cluster-secret".to_string();
    config.auth.keys = vec![
        ApiKey {
            key: "sk-alpha".to_string(),
            tenant: "team-a".to_string(),
            enabled: true,
            mode: None,
        },
        ApiKey {
            key: "sk-bravo".to_string(),
            tenant: "team-b".to_string(),
            enabled: true,
            mode: None,
        },
        ApiKey {
            key: "sk-retired".to_string(),
            tenant: "team-c".to_string(),
            enabled: false,
            mode: None,
        },
    ];
}

/// The first handle a compressed conversation offers the model.
pub(crate) fn handle_in(value: &Value) -> String {
    let text = value.to_string();
    let found = kompressor_engine::refs_in(&text);
    assert!(
        !found.is_empty(),
        "the response carries a handle: {text:.400}"
    );
    found[0].to_string()
}

/// A body as text, whatever `send` made of it.
pub(crate) fn text(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        other => other.to_string(),
    }
}

// ---------------------------------------------------------------------------
// cache analysis
// ---------------------------------------------------------------------------

pub(crate) fn proxied_turn(
    time_ms: i64,
    tenant: &str,
    read: u32,
    write: u32,
    keep_warm: bool,
) -> kompressor_stats::Event {
    kompressor_stats::Event::ProxyRequest(kompressor_stats::ProxyRequestEvent {
        prefix: None,
        context: None,
        timing: None,
        time_ms,
        tenant: tenant.into(),
        request_id: format!("req-{time_ms}-{keep_warm}"),
        api_family: "anthropic_messages".into(),
        model: Some("claude-opus-5-5".into()),
        upstream: "https://api.anthropic.com".into(),
        status: Some(200),
        stream: !keep_warm,
        strip_usage: false,
        prompt_tokens: Some(8),
        completion_tokens: Some(if keep_warm { 1 } else { 120 }),
        cache_read_tokens: Some(read),
        cache_write_tokens: Some(write),
        cache_write_1h_tokens: Some(0),
        shadow_prompt_tokens: None,
        conversation: Some("0123456789abcdef".into()),
        retrieve_rounds: 0,
        retrieve_tokens_injected: 0,
        upstream_ms: Some(800.0),
        total_ms: (!keep_warm).then_some(900.0),
        error: None,
        keep_warm,
    })
}

pub(crate) fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64
}

/// A GET whose body is kept as text, with the headers a download is judged by.
pub(crate) async fn get_raw(
    harness: &Harness,
    path: &str,
    headers: &[(&str, &str)],
) -> (StatusCode, String, String, String) {
    let mut request = Request::builder().method("GET").uri(path);
    for (name, value) in headers {
        request = request.header(*name, *value);
    }
    let response = harness
        .router
        .clone()
        .oneshot(request.body(Body::empty()).expect("a request"))
        .await
        .expect("the router answers");
    let status = response.status();
    let header = |name| {
        response
            .headers()
            .get(name)
            .and_then(|value| value.to_str().ok())
            .unwrap_or_default()
            .to_string()
    };
    let (content_type, disposition) = (header("content-type"), header("content-disposition"));
    let bytes = response
        .into_body()
        .collect()
        .await
        .expect("a body")
        .to_bytes();
    (
        status,
        content_type,
        disposition,
        String::from_utf8(bytes.to_vec()).expect("utf-8"),
    )
}

// ---------------------------------------------------------------------------
// the statistics JSON API, as automation uses it
// ---------------------------------------------------------------------------

/// Every read-only statistics route that answers JSON, with a query that is
/// valid on each. `{from}`/`{to}` are filled in by [`stats_routes`].
pub(crate) const STATS_ROUTES: [&str; 12] = [
    "stats/summary",
    "stats/histogram?bucket=1h",
    "stats/by_type",
    "stats/retrievals",
    "stats/requests?request_id=auto-1",
    "stats/store",
    "stats/live?window=15m",
    "stats/cache?window=2h",
    "stats/analysis?from={from}&to={to}",
    "stats/analysis/retrievals?from={from}&to={to}",
    "stats/analysis/latency?from={from}&to={to}",
    "stats/analysis/compare?from={from}&to={to}",
];

pub(crate) fn stats_routes(version: &str, from: i64, to: i64) -> Vec<String> {
    STATS_ROUTES
        .iter()
        .map(|route| {
            format!("/{version}/")
                + &route
                    .replace("{from}", &from.to_string())
                    .replace("{to}", &to.to_string())
        })
        .collect()
}

/// A server holding one compression, one retrieval and two proxied turns for
/// `tenant`, all inside the returned `(from, to)`.
pub(crate) async fn seeded(
    harness: &Harness,
    tenant: &str,
    headers: &[(&str, &str)],
) -> (i64, i64) {
    let (status, compressed, _) = harness
        .post_with(
            "/v1/compress",
            json!({
                "messages": [{"role": "user", "content": log_payload(400)}],
                "request_id": "auto-1"
            }),
            headers,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{compressed}");
    let handle = handle_in(&compressed["messages"]);
    let (status, _, _) = harness
        .post_with(
            "/v1/retrieve",
            json!({ "ref": handle, "request_id": "auto-1" }),
            headers,
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    let t = now_ms() - 60_000;
    harness.sink.send(proxied_turn(t, tenant, 0, 40_000, false));
    harness
        .sink
        .send(proxied_turn(t + 1_000, tenant, 40_000, 2_000, false));
    harness.sink.flush().expect("the batch commits");
    (t - 1, now_ms() + 1)
}

pub(crate) fn keys(value: &Value) -> Vec<&str> {
    let mut keys: Vec<&str> = value
        .as_object()
        .unwrap_or_else(|| panic!("an object, not {value}"))
        .keys()
        .map(String::as_str)
        .collect();
    keys.sort_unstable();
    keys
}

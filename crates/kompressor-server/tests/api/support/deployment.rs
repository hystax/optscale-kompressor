//! The Maintenance page and the backup it takes, over HTTP.
//!
//! Against real files: a statistics database the writer is filling and a
//! SQLite ref store holding a fragment, both in a directory of the test's
//! own. What comes back is unpacked and opened, because an archive that
//! downloads is not yet one that restores.

use std::io::Read;
use std::sync::Arc;

use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use http_body_util::BodyExt;
use kompressor_core::AppCore;
use kompressor_core::config::{Config, RefsBackend};
use kompressor_stats::StatsConfig;
use serde_json::{Value, json};
use tower::ServiceExt;

pub(crate) struct Deployment {
    pub(crate) router: Router,
    pub(crate) dir: tempfile::TempDir,
    pub(crate) sink: kompressor_stats::StatsSink,
    pub(crate) _stats: kompressor_stats::StatsHandle,
}

/// A server over on-disk databases, with `tweak` applied to its
/// configuration and `make_router` choosing the listener.
pub(crate) fn deployment(
    tweak: impl FnOnce(&mut Config),
    make_router: fn(Arc<kompressor_server::ServerState>) -> Router,
) -> Deployment {
    let dir = tempfile::tempdir().expect("a directory");
    let mut config = Config::default();
    config.stats.enabled = true;
    config.stats.path = dir.path().join("stats.db");
    config.refs.backend = RefsBackend::Sqlite;
    config.refs.path = dir.path().join("refs.db");
    tweak(&mut config);
    let (sink, stats) =
        kompressor_stats::spawn(&StatsConfig::at(&config.stats.path)).expect("the writer starts");
    let refs = kompressor_core::build_ref_store(&config).expect("the store opens");
    let core = Arc::new(AppCore::new(config, refs, sink.clone()));
    Deployment {
        router: make_router(kompressor_server::ServerState::new(core)),
        dir,
        sink,
        _stats: stats,
    }
}

pub(crate) fn backing_up(config: &mut Config) {
    config.maintenance.backup = true;
}

pub(crate) struct Answer {
    pub(crate) status: StatusCode,
    pub(crate) headers: axum::http::HeaderMap,
    pub(crate) body: Vec<u8>,
}

impl Answer {
    pub(crate) fn json(&self) -> Value {
        serde_json::from_slice(&self.body).unwrap_or(Value::Null)
    }
    pub(crate) fn header(&self, name: &str) -> &str {
        self.headers
            .get(name)
            .and_then(|value| value.to_str().ok())
            .unwrap_or("")
    }
}

pub(crate) async fn send(
    deployment: &Deployment,
    method: &str,
    path: &str,
    headers: &[(&str, &str)],
) -> Answer {
    let mut request = Request::builder().method(method).uri(path);
    for (name, value) in headers {
        request = request.header(*name, *value);
    }
    let body = if method == "POST" && path.ends_with("/compress") {
        request = request.header("content-type", "application/json");
        let log: String = (0..400)
            .map(|i| {
                format!(
                    "WARN worker-{i}: connection refused from 10.0.0.{} after {}ms\n",
                    i % 251,
                    i * 7
                )
            })
            .collect();
        Body::from(json!({"messages": [{"role": "tool", "content": log}]}).to_string())
    } else {
        Body::empty()
    };
    dispatch(deployment, request.body(body).expect("a request")).await
}

/// A POST carrying `body` as JSON.
pub(crate) async fn post_json(deployment: &Deployment, path: &str, body: Value) -> Answer {
    let request = Request::builder()
        .method("POST")
        .uri(path)
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .expect("a request");
    dispatch(deployment, request).await
}

pub(crate) async fn dispatch(deployment: &Deployment, request: Request<Body>) -> Answer {
    let response = deployment
        .router
        .clone()
        .oneshot(request)
        .await
        .expect("an answer");
    Answer {
        status: response.status(),
        headers: response.headers().clone(),
        body: response
            .into_body()
            .collect()
            .await
            .expect("a whole body")
            .to_bytes()
            .to_vec(),
    }
}

/// Every entry of the archive, by name.
pub(crate) fn unpack(archive: &[u8]) -> Vec<(String, Vec<u8>)> {
    tar::Archive::new(flate2::read::GzDecoder::new(archive))
        .entries()
        .expect("a tar")
        .map(|entry| {
            let mut entry = entry.expect("an entry");
            let name = entry.path().unwrap().to_string_lossy().into_owned();
            let mut bytes = Vec::new();
            entry.read_to_end(&mut bytes).unwrap();
            (name, bytes)
        })
        .collect()
}

/// What is in the data directory besides the databases and their logs.
pub(crate) fn strays(deployment: &Deployment) -> Vec<String> {
    std::fs::read_dir(deployment.dir.path())
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|name| !name.starts_with("stats.db") && !name.starts_with("refs.db"))
        .collect()
}

pub(crate) fn acting(config: &mut Config) {
    config.maintenance.actions = true;
}

/// Commit what the writer holds, so the status reads it back.
pub(crate) fn flushed(deployment: &Deployment) {
    deployment.sink.flush().expect("the writer commits");
}

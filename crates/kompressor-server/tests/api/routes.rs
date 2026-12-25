//! The route census: every `(method, path)` this crate serves.
//!
//! The list in `fixtures/routes.txt` is the contract. A handler lost while code
//! moves between files, or a route added without anyone deciding it is part of
//! the interface, fails here by name.
//!
//! axum cannot enumerate a router's routes, so the paths to ask for come from
//! two places: every route registered in the crate's source, and every path in
//! the list. Each is requested with each method against the assembled routers,
//! and what is neither the router's own 404 nor its 405 is served.
//!
//! Every request goes out without a credential to a server that wants one, so
//! a handler refuses before it does anything.
//!
//! To record a deliberate change:
//! `KOMPRESSOR_RECORD_FIXTURES=1 cargo test -p kompressor-server --test api routes`.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use kompressor_core::config::{ApiKey, AuthMode, RefsBackend};
use kompressor_core::{AppCore, Config};
use kompressor_server::error::ErrorEnvelope;
use tower::ServiceExt;

/// HEAD is not asked for: axum answers it wherever there is a GET.
const METHODS: [&str; 6] = ["GET", "POST", "PUT", "PATCH", "DELETE", "OPTIONS"];

/// The assembled routers, by the name the list gives them.
fn routers() -> [(&'static str, Router); 2] {
    let mut config = Config::default();
    config.refs.backend = RefsBackend::Memory;
    config.refs.browse = true;
    config.stats.enabled = false;
    config.auth.mode = AuthMode::ApiKeys;
    config.auth.keys = vec![ApiKey {
        key: "sk-census".into(),
        tenant: "census".into(),
        enabled: true,
        mode: None,
    }];
    let refs = kompressor_core::build_ref_store(&config).expect("a memory store opens");
    let core = Arc::new(AppCore::new(config, refs, kompressor_stats::null_sink()));
    let state = kompressor_server::ServerState::new(core);
    [
        ("main", kompressor_server::router(state.clone())),
        ("stats", kompressor_server::stats_listener_router(state)),
    ]
}

/// Whether `router` has a handler for this method and path.
async fn serves(router: &Router, method: &str, path: &str) -> bool {
    let concrete = path
        .split('/')
        .map(|part| if part.starts_with('{') { "x" } else { part })
        .collect::<Vec<_>>()
        .join("/");
    let request = Request::builder()
        .method(method)
        .uri(concrete)
        .body(Body::empty())
        .expect("a request");
    let response = router
        .clone()
        .oneshot(request)
        .await
        .expect("the router answers");
    match response.status() {
        StatusCode::METHOD_NOT_ALLOWED => false,
        // A handler's own 404 carries the envelope it was built from; the
        // router's was given one by the middleware and carries none.
        StatusCode::NOT_FOUND => response.extensions().get::<ErrorEnvelope>().is_some(),
        _ => true,
    }
}

/// What the source registers.
#[derive(Default)]
struct Registered {
    /// Paths as written, before any prefix.
    routes: BTreeSet<String>,
    /// The prefixes routers are nested under.
    prefixes: BTreeSet<String>,
}

fn sources(dir: &Path, found: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(dir).expect("a source directory") {
        let path = entry.expect("an entry").path();
        let name = path.file_name().unwrap_or_default().to_string_lossy();
        if path.is_dir() {
            sources(&path, found);
        } else if name.ends_with(".rs") && !name.ends_with("tests.rs") {
            found.push(path);
        }
    }
}

/// The string literal `text` starts with.
fn literal(text: &str) -> Option<String> {
    let rest = text.trim_start().strip_prefix('"')?;
    rest.split_once('"').map(|(path, _)| path.to_string())
}

fn registered() -> Registered {
    let mut files = Vec::new();
    sources(
        &Path::new(env!("CARGO_MANIFEST_DIR")).join("src"),
        &mut files,
    );
    let mut all = Registered::default();
    for file in files {
        let text = std::fs::read_to_string(&file).expect("a source file");
        let text = text.replace("\r\n", "\n");
        let code: String = text
            .split("#[cfg(test)]\nmod tests {")
            .next()
            .unwrap_or_default()
            .lines()
            .filter(|line| !line.trim_start().starts_with("//"))
            .flat_map(|line| [line, "\n"])
            .collect();
        for call in [".route_service(", ".nest_service(", ".fallback("] {
            assert!(
                !code.contains(call),
                "{} uses {call}…), which this census cannot see; teach it to",
                file.display()
            );
        }
        for call in code.split(".nest(").skip(1) {
            let prefix = literal(call)
                .unwrap_or_else(|| panic!("{}: a prefix that is no literal", file.display()));
            all.prefixes.insert(prefix);
        }
        for call in code.split(".route(").skip(1) {
            if let Some(path) = literal(call) {
                all.routes.insert(path);
                continue;
            }
            // The dashboards register one route per view, from a table of
            // `View::X => "/path"` arms in the same file.
            let argument = call.split(',').next().unwrap_or_default().trim();
            assert!(
                ["view.api_path()", "view.page_path()"].contains(&argument),
                "{} registers a route at {argument}, which this census cannot read; teach it to",
                file.display()
            );
            let arms = code.split("=> ").skip(1).filter_map(literal);
            all.routes.extend(arms.filter(|path| path.starts_with('/')));
        }
    }
    all
}

fn recorded_at() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/routes.txt")
}

#[tokio::test]
async fn the_routers_serve_exactly_the_recorded_routes() {
    let Registered { routes, prefixes } = registered();
    assert!(
        routes.len() > 50,
        "only {} routes were found in the source: the census is not reading it",
        routes.len()
    );
    let recorded = std::fs::read_to_string(recorded_at()).unwrap_or_default();
    let recorded: BTreeSet<&str> = recorded.lines().filter(|line| !line.is_empty()).collect();

    let mut paths: BTreeSet<String> = recorded
        .iter()
        .filter_map(|line| line.split_whitespace().last())
        .map(str::to_string)
        .collect();
    for route in &routes {
        paths.insert(route.clone());
        paths.extend(prefixes.iter().map(|prefix| format!("{prefix}{route}")));
    }

    let mut served = BTreeSet::new();
    let mut answered = BTreeSet::new();
    for (name, router) in routers() {
        for path in &paths {
            for method in METHODS {
                if serves(&router, method, path).await {
                    served.insert(format!("{name:<5} {method:<6} {path}"));
                    answered.insert(path.clone());
                }
            }
        }
    }

    let unmounted: Vec<&String> = routes
        .iter()
        .filter(|route| {
            !answered.contains(*route)
                && !prefixes
                    .iter()
                    .any(|prefix| answered.contains(&format!("{prefix}{route}")))
        })
        .collect();
    assert!(
        unmounted.is_empty(),
        "registered in the source and served by neither router: {unmounted:#?}"
    );

    if std::env::var_os("KOMPRESSOR_RECORD_FIXTURES").is_some() {
        let mut text = served.into_iter().collect::<Vec<_>>().join("\n");
        text.push('\n');
        std::fs::write(recorded_at(), text).expect("the list is written");
        return;
    }
    let served: BTreeSet<&str> = served.iter().map(String::as_str).collect();
    let lost: Vec<_> = recorded.difference(&served).collect();
    let new: Vec<_> = served.difference(&recorded).collect();
    assert!(
        lost.is_empty() && new.is_empty(),
        "the routes differ from tests/fixtures/routes.txt\n\
         recorded and no longer served: {lost:#?}\n\
         served and not recorded: {new:#?}"
    );
}

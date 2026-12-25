//! Running the surfaces.
//!
//! The HTTP API, the MCP tool server and the reverse proxy are three framings of
//! one engine over one set of retained fragments, so by default they share a
//! process and a listener. Splitting them across listeners is a deployment
//! decision — exposing the proxy publicly while keeping the API on a private
//! address — not an architectural one, so it is configuration rather than three
//! binaries.

mod logging;
mod schedule;
mod shutdown;

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Instant;

use axum::Router;
use kompressor_core::{AppCore, Config, build_ref_store};
use kompressor_proxy::UpstreamClient;
use kompressor_server::ServerState;

use crate::error::{CliError, CliResult};

use self::logging::{init_logging, init_logging_to};
use self::schedule::{maintenance, scheduled_backups, scheduled_optimize};
use self::shutdown::shutdown_signal;

pub(crate) use shutdown::{STOP_LINE, Supervision};

/// Which surfaces to run. Selecting none runs all three, because a bare `serve`
/// should do the obvious thing.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Surfaces {
    pub api: bool,
    pub mcp: bool,
    pub proxy: bool,
}

impl Surfaces {
    pub(crate) fn resolve(api: bool, mcp: bool, proxy: bool) -> Surfaces {
        if !api && !mcp && !proxy {
            return Surfaces {
                api: true,
                mcp: true,
                proxy: true,
            };
        }
        Surfaces { api, mcp, proxy }
    }
}

/// Everything a running process owns, kept together so shutdown can flush it.
struct Running {
    _databases: kompressor_core::backup::ServiceGuard,
    stats: kompressor_stats::writer::StatsHandle,
}

/// Build the shared core from a configuration.
fn build_core(config: Config) -> Result<(Arc<AppCore>, Running), CliError> {
    let databases = kompressor_core::backup::service_guard(&config)
        .map_err(|e| CliError::Runtime(e.to_string()))?;
    // What each file holds before it is opened, since opening migrates it:
    // the Maintenance page says whether this start changed a schema.
    let before = |path: &std::path::Path| {
        path.is_file()
            .then(|| kompressor_store::sqlite::facts(path).ok())
            .flatten()
            .map(|facts| facts.schema_version)
    };
    let sqlite = config.refs.backend == kompressor_core::config::RefsBackend::Sqlite;
    let (refs_before, stats_before) = (before(&config.refs.path), before(&config.stats.path));
    let mut opened = Vec::new();
    let mut record = |database: &str, path: &std::path::Path, from, started: Instant| {
        if let Ok(facts) = kompressor_store::sqlite::facts(path) {
            opened.push(kompressor_core::runtime::Opened {
                database: database.into(),
                from,
                to: facts.schema_version,
                took_ms: started.elapsed().as_millis().min(u128::from(u64::MAX)) as u64,
            });
        }
    };

    let started = Instant::now();
    let refs = build_ref_store(&config).map_err(|e| CliError::Runtime(e.to_string()))?;
    if sqlite {
        record("refs.db", &config.refs.path, refs_before, started);
    }

    let mut stats_config = kompressor_stats::config::StatsConfig::at(config.stats.path.clone());
    stats_config.enabled = config.stats.enabled;
    stats_config.channel_capacity = config.stats.queue_size;
    stats_config.flush_interval = config.stats.flush_interval;
    stats_config.retention_days = config.stats.retention_days;
    stats_config.context_retention_days = config.stats.context_retention_days;
    if config.stats.enabled
        && let Some(parent) = config.stats.path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent).map_err(|e| CliError::Runtime(e.to_string()))?;
    }
    let started = Instant::now();
    let (sink, handle) = kompressor_stats::writer::spawn(&stats_config)
        .map_err(|e| CliError::Runtime(e.to_string()))?;
    if config.stats.enabled {
        record("stats.db", &config.stats.path, stats_before, started);
    }

    let core = Arc::new(AppCore::new(config, refs, sink));
    for opened in opened {
        core.runtime().opened(opened);
    }
    Ok((
        core,
        Running {
            stats: handle,
            _databases: databases,
        },
    ))
}

/// What the intercept listener serves.
///
/// A connection arriving through CONNECT is a proxied request and nothing else:
/// the client believes it is talking to the provider, so the API and MCP
/// surfaces have no meaning on it and mounting them would answer paths the
/// provider also owns.
fn surfaces_for_intercept(core: &Arc<AppCore>) -> Surfaces {
    let _ = core;
    Surfaces {
        api: false,
        mcp: false,
        proxy: true,
    }
}

/// Compose the selected surfaces into one router.
///
/// Order matters, and only in one place: the proxy claims everything no other
/// surface named, because it has to forward paths this binary has never heard of
/// to an upstream that has. Merging it first would let it swallow `/v1/compress`.
fn compose(core: &Arc<AppCore>, surfaces: Surfaces, client: UpstreamClient) -> Router {
    // The probes go on every listener, whatever it serves. With per-surface
    // addresses a proxy-only listener would otherwise have no `/healthz` at
    // all — and because the proxy is a catch-all, the probe would not 404, it
    // would be *forwarded to the provider*, so an orchestrator reads the
    // provider's 404 as a dead process while the proxy is serving normally.
    let mut app = Router::new().merge(kompressor_server::ops_router(ServerState::new(
        core.clone(),
    )));

    if surfaces.api {
        let state = ServerState::new(core.clone());
        app = app.merge(kompressor_server::api_router(state));
    }
    if surfaces.mcp {
        app = app.merge(kompressor_mcp::mcp_router(core.clone()));
    }
    if surfaces.proxy && core.config().proxy.enabled {
        app = app.merge(kompressor_proxy::proxy_router(core.clone(), client));
    }
    app
}

/// The client upstream requests go through, rebuilt — and so reconnected —
/// when the provider's edge refuses a stale connection and every
/// `proxy.upstream_reconnect_interval`. See [`kompressor_proxy::client`].
fn upstream_client(config: &Config) -> Result<UpstreamClient, CliError> {
    let connect_timeout = config.proxy.upstream_connect_timeout;
    let read_timeout = config.proxy.upstream_read_timeout;
    let build = move || {
        reqwest::Client::builder()
            .connect_timeout(connect_timeout)
            .read_timeout(read_timeout)
            // The proxy re-reads bodies it may need to resend for a retrieval
            // round, so redirects are followed by us rather than silently by
            // the client.
            .redirect(reqwest::redirect::Policy::none())
            .build()
    };
    UpstreamClient::rebuilding(build, Some(config.proxy.upstream_reconnect_interval))
        .map_err(|e| CliError::Runtime(format!("could not build the upstream client: {e}")))
}

/// Serve the MCP tools over stdin and stdout until the launching runtime hangs
/// up.
///
/// The other surfaces are reached over a socket, so a client finds them by URL.
/// An agent runtime instead *spawns* its tool servers and talks to them down a
/// pipe, which is why this is a separate entry point rather than a flag on
/// [`run`]: there is no address to bind and no listener to compose, and the
/// process must keep stdout clear for the protocol.
///
/// That last point is why logging goes to **stderr** here. Every other command
/// logs to stdout; here a single stray line on stdout is a protocol violation
/// that the runtime reports as a broken server. Stderr is the channel MCP
/// leaves a stdio server for exactly this, and runtimes keep it — Claude
/// Desktop in its per-server log file.
///
/// It used to be off entirely, which was safe and left proxy mode mute: a
/// fronted server that did not start, did not answer `initialize`, or was
/// skipped for its configuration vanished from the tool list with nothing
/// anywhere to say why.
///
/// The store this opens is the one named by `config`, which is how a fragment
/// the proxy elided becomes one this server can hand back: the wrap points both
/// at the same configuration, so a handle minted on the proxy resolves here.
pub(crate) async fn run_stdio(config: Config) -> CliResult {
    // rmcp logs every handshake and notification at `info`, peer info and all,
    // which in a per-server log buries the lines that say a fronted server was
    // skipped. Held to `warn` here; `RUST_LOG` still overrides the whole filter.
    let log = kompressor_core::config::LogConfig {
        level: format!("{},rmcp=warn", config.log.level),
        ..config.log.clone()
    };
    init_logging_to(&log, std::io::stderr, Some(false));
    let (core, running) = build_core(config)?;
    let (stop, rx) = tokio::sync::watch::channel(false);
    let upkeep = maintenance(core.clone(), rx);
    let result = kompressor_mcp::serve_stdio(core)
        .await
        .map_err(|e| CliError::runtime("the stdio tool server stopped", e));

    let _ = stop.send(true);
    let _ = upkeep.await;

    // Retrievals are recorded like any other work, and this process owns the
    // queue they are written from. Exiting the moment the pipe closes would
    // drop whatever the last call queued, so the same drain `run` performs
    // happens here.
    if let Err(error) = running.stats.shutdown() {
        tracing::warn!(%error, "statistics did not flush cleanly on shutdown");
    }
    result
}

/// The listeners being served; one ending is the process's to notice.
type Servers = tokio::task::JoinSet<std::io::Result<()>>;

/// Bind the intercept listener and load its certificate authority, when
/// `proxy.intercept.listen` names an address.
async fn bind_intercept(
    config: &Config,
) -> Result<Option<kompressor_proxy::intercept::Intercept>, CliError> {
    let intercept = &config.proxy.intercept;
    Ok(match intercept.listen.as_deref() {
        Some(address) => Some(
            kompressor_proxy::intercept::Intercept::bind(
                address,
                &intercept.intercept_hosts,
                &intercept.ca_path,
                &intercept.alpn,
                intercept.leaf_cache_entries,
            )
            .await
            .map_err(|e| CliError::Runtime(e.to_string()))?,
        ),
        None => None,
    })
}

/// Say which surfaces this address serves, and compose them.
fn announce_surfaces(
    core: &Arc<AppCore>,
    addr: SocketAddr,
    selected: Surfaces,
    client: &UpstreamClient,
) -> Router {
    let mut enabled = Vec::new();
    if selected.api {
        enabled.push("api");
    }
    if selected.mcp {
        enabled.push("mcp");
    }
    if selected.proxy {
        enabled.push("proxy");
    }
    tracing::info!(address = %addr, surfaces = %enabled.join(","), mode = %core.config().engine.mode, "listening");
    core.runtime().listening(addr.to_string(), &enabled);
    compose(core, selected, client.clone())
}

/// Serve `app` on `listener` until told to stop.
fn serve_listener(
    servers: &mut Servers,
    listener: tokio::net::TcpListener,
    app: Router,
    shutdown: &tokio::sync::watch::Receiver<bool>,
) {
    let mut rx = shutdown.clone();
    servers.spawn(async move {
        axum::serve(listener, app)
            .with_graceful_shutdown(async move {
                while !*rx.borrow() {
                    if rx.changed().await.is_err() {
                        break;
                    }
                }
            })
            .await
    });
}

/// Serve the proxy to the connections the intercept listener accepts.
fn serve_intercept(
    servers: &mut Servers,
    bound: kompressor_proxy::intercept::Intercept,
    core: &Arc<AppCore>,
    client: &UpstreamClient,
    shutdown: &tokio::sync::watch::Receiver<bool>,
) {
    let intercept = &core.config().proxy.intercept;
    tracing::info!(
        address = %bound.address(),
        hosts = %intercept.intercept_hosts.join(","),
        ca = %bound.certificate_path().display(),
        fingerprint = %bound.fingerprint(),
        "intercepting"
    );
    core.runtime()
        .listening(bound.address().to_string(), &["interception"]);
    let app = compose(core, surfaces_for_intercept(core), client.clone());
    let mut rx = shutdown.clone();
    servers.spawn(async move {
        bound
            .serve(app, async move {
                while !*rx.borrow() {
                    if rx.changed().await.is_err() {
                        break;
                    }
                }
            })
            .await;
        Ok(())
    });
}

/// Bind and serve until interrupted, or until the supervisor asks it to stop
/// (see [`Supervision`]).
pub(crate) async fn run(
    config: Config,
    surfaces: Surfaces,
    listen: Option<String>,
    supervision: Supervision,
) -> CliResult {
    init_logging(&config.log);
    crate::fdlimit::raise();
    let listen = listen.unwrap_or_else(|| config.server.listen.clone());
    let grace = config.server.shutdown_grace;
    let client = upstream_client(&config)?;
    let (core, running) = build_core(config)?;
    let groups = listener_groups(core.config(), surfaces, &listen);
    if groups.is_empty() {
        return Err(CliError::Usage("no enabled surface to serve".into()));
    }
    let mut servers = tokio::task::JoinSet::new();
    let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
    // Bind every address before serving any of them, so a typo in one surface
    // does not leave a process that appears healthy on the others.
    let mut bound = Vec::new();
    for (address, selected) in groups {
        let addr: SocketAddr = address
            .parse()
            .map_err(|e| CliError::Usage(format!("invalid listen address {address:?}: {e}")))?;
        let listener = tokio::net::TcpListener::bind(addr)
            .await
            .map_err(|e| CliError::Runtime(format!("could not bind {addr}: {e}")))?;
        bound.push((addr, listener, selected));
    }
    let stats_listener = bind_stats_listener(core.config(), &bound).await?;
    // Bound here, with the rest, and not where it is served: a certificate
    // authority that cannot be loaded has to stop the process before anything
    // answers. Failing after the listeners above were already serving left a
    // crash-looping agent whose health check passed for a moment on every
    // restart.
    let intercept_listener = bind_intercept(core.config()).await?;
    for (addr, listener, selected) in bound {
        let app = announce_surfaces(&core, addr, selected, &client);
        serve_listener(&mut servers, listener, app, &shutdown_rx);
    }
    if let Some((addr, listener)) = stats_listener {
        tracing::info!(address = %addr, "live statistics at http://{addr}/, cache analysis at http://{addr}/cache");
        core.runtime().listening(addr.to_string(), &["statistics"]);
        let app = kompressor_server::stats_listener_router(ServerState::new(core.clone()));
        serve_listener(&mut servers, listener, app, &shutdown_rx);
    }
    // The intercept listener, for clients that pin their own base URL and so
    // can never be pointed at the proxy. It serves the same router the ordinary
    // listeners do -- it only differs in how a connection reaches it -- and it
    // joins the same JoinSet, so `shutdown_grace` already covers it.
    if let Some(bound) = intercept_listener {
        serve_intercept(&mut servers, bound, &core, &client, &shutdown_rx);
    }

    let backups = scheduled_backups(core.clone(), shutdown_rx.clone());
    let optimizes = scheduled_optimize(core.clone(), shutdown_rx.clone());
    let upkeep = maintenance(core.clone(), shutdown_rx);
    let mut serve_error = None;
    tokio::select! {
        _ = shutdown_signal(supervision) => {},
        result = servers.join_next() => {
            serve_error = Some(format!("listener stopped unexpectedly: {result:?}"));
        }
    }
    let _ = shutdown_tx.send(true);
    if tokio::time::timeout(grace, async {
        while servers.join_next().await.is_some() {}
    })
    .await
    .is_err()
    {
        servers.abort_all();
        while servers.join_next().await.is_some() {}
    }

    let _ = upkeep.await;
    // A backup under way when the stop came is finished, not cut short: the
    // task checks for shutdown between backups, never inside one.
    if let Some(backups) = backups {
        let _ = backups.await;
    }
    if let Some(optimizes) = optimizes {
        let _ = optimizes.await;
    }

    // Statistics are written off the request path, so a process that exits the
    // moment the listener closes loses whatever was still queued. The shutdown
    // grace is what that queue is drained within.
    tracing::info!(?grace, "draining statistics");
    if let Err(error) = running.stats.shutdown() {
        // Losing the last few statistics rows is not worth a non-zero exit: the
        // work they describe already happened and already reached the caller.
        tracing::warn!(%error, "statistics did not flush cleanly on shutdown");
    }
    if let Some(error) = serve_error {
        return Err(CliError::Runtime(error));
    }
    Ok(())
}

/// Bind `server.stats_listen`, when it names an address.
///
/// Separate from [`listener_groups`] because it is not a surface: it serves
/// the live statistics whatever surfaces were selected, so `serve --proxy`
/// still has its dashboard. Sharing an address with a surface listener is
/// refused rather than merged — the API surface already serves
/// `/v1/stats/live` on its own listener, and a second bind would fail with a
/// less useful message.
async fn bind_stats_listener(
    config: &Config,
    surfaces: &[(SocketAddr, tokio::net::TcpListener, Surfaces)],
) -> Result<Option<(SocketAddr, tokio::net::TcpListener)>, CliError> {
    let address = config.server.stats_listen.trim();
    if address.is_empty() {
        return Ok(None);
    }
    let addr: SocketAddr = address
        .parse()
        .map_err(|e| CliError::Usage(format!("invalid server.stats_listen {address:?}: {e}")))?;
    if surfaces.iter().any(|(bound, _, _)| *bound == addr) {
        return Err(CliError::Usage(format!(
            "server.stats_listen {addr} is already a surface listener; give it a port of its \
             own, or leave it empty and use /v1/stats/live on the API listener"
        )));
    }
    if !config.stats.enabled {
        tracing::warn!(
            address = %addr,
            "server.stats_listen is set but statistics are disabled; not listening"
        );
        return Ok(None);
    }
    let listener = tokio::net::TcpListener::bind(addr).await.map_err(|e| {
        CliError::Runtime(format!("could not bind server.stats_listen {addr}: {e}"))
    })?;
    Ok(Some((addr, listener)))
}

fn listener_groups(
    config: &Config,
    surfaces: Surfaces,
    shared: &str,
) -> BTreeMap<String, Surfaces> {
    let mut groups = BTreeMap::<String, Surfaces>::new();
    for (enabled, address, select) in [
        (surfaces.api, &config.server.api_listen, 0),
        (surfaces.mcp, &config.server.mcp_listen, 1),
        (
            surfaces.proxy && config.proxy.enabled,
            &config.server.proxy_listen,
            2,
        ),
    ] {
        if !enabled {
            continue;
        }
        let entry = groups
            .entry(if address.is_empty() {
                shared.to_string()
            } else {
                address.clone()
            })
            .or_default();
        match select {
            0 => entry.api = true,
            1 => entry.mcp = true,
            _ => entry.proxy = true,
        }
    }
    groups
}

#[cfg(test)]
mod logging_tests;

#[cfg(test)]
mod tests;

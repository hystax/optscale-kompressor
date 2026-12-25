//! A CONNECT listener that compresses clients which pin their own base URL.
//!
//! Everything else in this crate assumes the client was pointed at the proxy.
//! Some cannot be: Claude Desktop sets `ANTHROPIC_BASE_URL` itself when it
//! spawns a session, overwriting the inherited environment and `settings.json`
//! alike, so there is no value to set. It does honour a proxy setting and a
//! certificate authority, and that is what this serves.
//!
//! The shape is deliberately small. One listener, one decision, two outcomes:
//!
//! ```text
//! CONNECT host:443
//!   ├─ host not on the allow list ... 200, then bytes are copied, never read
//!   └─ host on the allow list ....... 200, TLS terminated with a minted leaf,
//!                                     the decrypted request served by the
//!                                     router this binary already builds
//! ```
//!
//! The second branch ends in [`axum::Router`] — the same one `axum::serve`
//! feeds on the ordinary listener. Nothing downstream knows the difference,
//! which is why no mount, route or handler changes to support this.

mod allow;
mod ca;
mod connect;
mod tunnel;

pub use allow::AllowList;
pub use ca::{Authority, CaError};
pub use connect::{Refusal, Target};

use std::net::SocketAddr;
use std::sync::Arc;

use axum::Router;
use hyper_util::rt::{TokioExecutor, TokioIo};
use hyper_util::server::conn::auto::Builder as ServerBuilder;
use tokio::net::{TcpListener, TcpStream};
use tokio_rustls::TlsAcceptor;

/// The origin an intercepted request was addressed to, attached to every
/// request decrypted on that connection.
///
/// Taken from the `CONNECT` the client opened with, never from the request's
/// own headers: it is what the client asked to reach, and the router uses it
/// to keep the request on that host. A request on the ordinary listener has
/// none, and is routed by path as before.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InterceptedOrigin {
    pub host: String,
    pub port: u16,
}

/// Why the listener could not start. Failures once it is running are logged
/// per connection and never stop the loop.
#[derive(Debug, thiserror::Error)]
pub enum InterceptError {
    #[error("intercept listen address {address:?} is not an address: {source}")]
    Address {
        address: String,
        #[source]
        source: std::net::AddrParseError,
    },
    #[error("could not bind the intercept listener on {address}: {source}")]
    Bind {
        address: SocketAddr,
        #[source]
        source: std::io::Error,
    },
    #[error(transparent)]
    Ca(#[from] CaError),
}

/// Everything the accept loop needs, resolved once at startup.
pub struct Intercept {
    listener: TcpListener,
    address: SocketAddr,
    allow: AllowList,
    authority: Arc<Authority>,
}

impl Intercept {
    /// Bind the listener and load or create the authority.
    ///
    /// Both happen before serving so a misconfiguration is a startup failure
    /// rather than a connection that fails mysteriously later.
    pub async fn bind(
        address: &str,
        hosts: &[String],
        ca_dir: &std::path::Path,
        alpn: &[String],
        leaf_cache_entries: usize,
    ) -> Result<Self, InterceptError> {
        let address: SocketAddr = address.parse().map_err(|source| InterceptError::Address {
            address: address.to_string(),
            source,
        })?;
        if !address.ip().is_loopback() {
            // There is no credential on a CONNECT, and every host off the
            // allow list is dialled from this machine.
            tracing::warn!(
                %address,
                "the intercept listener is not on loopback: anyone who can reach it can \
                 connect through it to any host and port this machine can, its own \
                 loopback services included"
            );
        }
        let authority = Authority::load_or_create(ca_dir, alpn, leaf_cache_entries)?;
        let listener = TcpListener::bind(address)
            .await
            .map_err(|source| InterceptError::Bind { address, source })?;
        // What the socket got, not what was asked for. Port 0 means "pick
        // one", and reporting the request back would log `:0` and hand callers
        // an address nothing is listening on.
        let address = listener.local_addr().unwrap_or(address);
        Ok(Intercept {
            listener,
            address,
            allow: AllowList::new(hosts),
            authority: Arc::new(authority),
        })
    }

    /// Where it is listening, for logging.
    pub fn address(&self) -> SocketAddr {
        self.address
    }

    /// The certificate an operator has to trust.
    pub fn certificate_path(&self) -> std::path::PathBuf {
        self.authority.certificate_path()
    }

    /// The authority's fingerprint, for recognising it in a trust store.
    pub fn fingerprint(&self) -> String {
        self.authority.fingerprint()
    }

    /// Accept until `shutdown` resolves, then finish the requests under way.
    ///
    /// Returns when the last intercepted answer has been sent; how long that
    /// may take is the caller's to bound, and dropping this future ends every
    /// connection. Tunnels are cut at once: nothing here can tell a tunnel
    /// between requests from one in the middle of an answer, and an idle one
    /// would hold the shutdown to its bound every time.
    ///
    /// One task per connection, and a failing connection never takes the loop
    /// with it: a proxy that stops accepting because one client misbehaved
    /// takes every other client down too.
    pub async fn serve<F>(self, router: Router, shutdown: F)
    where
        F: std::future::Future<Output = ()> + Send + 'static,
    {
        let Intercept {
            listener,
            allow,
            authority,
            ..
        } = self;

        if allow.is_empty() {
            // Worth saying out loud: this is a working listener that will
            // tunnel everything, which looks identical to a broken one.
            tracing::warn!(
                "intercept is listening with no intercept_hosts; every connection will be tunnelled"
            );
        }

        tokio::pin!(shutdown);
        let (stop, stopping) = tokio::sync::watch::channel(false);
        let mut connections = tokio::task::JoinSet::new();
        let mut refused = AcceptErrors::default();
        loop {
            let accepted = tokio::select! {
                _ = &mut shutdown => break,
                // Reaped as they end, or the set grows for as long as this runs.
                Some(_) = connections.join_next() => continue,
                accepted = listener.accept() => accepted,
            };
            let (stream, peer) = match accepted {
                Ok(pair) => pair,
                Err(error) => {
                    if let Some(pause) = refused.pause_after(&error) {
                        tokio::select! {
                            _ = &mut shutdown => break,
                            _ = tokio::time::sleep(pause) => {}
                        }
                    }
                    continue;
                }
            };
            let allow = allow.clone();
            let authority = Arc::clone(&authority);
            let router = router.clone();
            let stopping = stopping.clone();
            connections.spawn(async move {
                if let Err(error) = handle(stream, allow, authority, router, stopping).await {
                    tracing::debug!(%peer, %error, "intercept connection ended");
                }
            });
        }
        drop(listener);
        let _ = stop.send(true);
        while connections.join_next().await.is_some() {}
    }
}

/// How long the accept loop waits after an error that is the process's own.
const ACCEPT_PAUSE: std::time::Duration = std::time::Duration::from_secs(1);

/// How often such an error is logged while it lasts.
const ACCEPT_WARN_EVERY: std::time::Duration = std::time::Duration::from_secs(30);

/// What the accept loop does about errors.
///
/// Out of descriptors, `accept` fails at once and leaves the connection
/// queued, so retrying at once fails again: measured at half a million
/// warnings and 110 MB of log a second, on a full core, until something closed.
#[derive(Default)]
struct AcceptErrors {
    warned: Option<tokio::time::Instant>,
    unlogged: u64,
}

impl AcceptErrors {
    /// Log `error` if it is due, and say how long to wait before accepting
    /// again. `None` where only the one connection failed.
    fn pause_after(&mut self, error: &std::io::Error) -> Option<std::time::Duration> {
        use std::io::ErrorKind;
        if matches!(
            error.kind(),
            ErrorKind::ConnectionRefused
                | ErrorKind::ConnectionAborted
                | ErrorKind::ConnectionReset
        ) {
            tracing::debug!(%error, "a connection was gone before it was accepted");
            return None;
        }
        if self
            .warned
            .is_none_or(|at| at.elapsed() >= ACCEPT_WARN_EVERY)
        {
            tracing::warn!(%error, unlogged = self.unlogged, "intercept accept failed");
            self.warned = Some(tokio::time::Instant::now());
            self.unlogged = 0;
        } else {
            self.unlogged += 1;
        }
        Some(ACCEPT_PAUSE)
    }
}

/// How long a client has to finish the TLS handshake. Like the `CONNECT`
/// before it, a client that stops half way must not hold a socket for ever.
const TLS_HANDSHAKE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(15);

/// How long a client has to send its `CONNECT` request line and headers.
const CONNECT_READ_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(15);

/// An intercepted connection after its handshake.
type Decrypted = tokio_rustls::server::TlsStream<tokio::io::BufReader<TcpStream>>;

/// Resolves when the listener has been told to stop.
async fn stopped(mut stopping: tokio::sync::watch::Receiver<bool>) {
    // An error is the listener gone, which is as good as told.
    let _ = stopping.wait_for(|stop| *stop).await;
}

/// One connection, from its request line to whichever of the two ends it
/// reaches.
async fn handle(
    stream: TcpStream,
    allow: AllowList,
    authority: Arc<Authority>,
    router: Router,
    stopping: tokio::sync::watch::Receiver<bool>,
) -> std::io::Result<()> {
    // Until a request is being served there is nothing to finish.
    let opened = tokio::select! {
        opened = open(stream, allow, authority) => opened?,
        _ = stopped(stopping.clone()) => return Ok(()),
    };
    match opened {
        Some((tls, target)) => serve_intercepted(tls, target, router, stopping).await,
        None => Ok(()),
    }
}

/// Everything before a request can arrive: the `CONNECT`, and then the whole of
/// a tunnel or the TLS handshake. `Some` is an intercepted connection to serve.
async fn open(
    stream: TcpStream,
    allow: AllowList,
    authority: Arc<Authority>,
) -> std::io::Result<Option<(Decrypted, connect::Target)>> {
    tunnel::keep_alive(&stream);
    // A client that connects and says nothing must not hold a task and a
    // socket for ever: nothing has been authenticated yet, so the wait is
    // bounded. Dropping the future closes the connection.
    let read = tokio::time::timeout(CONNECT_READ_TIMEOUT, connect::read_connect(stream)).await;
    let (target, mut reader) = match read {
        Ok(Ok(pair)) => pair,
        Ok(Err((refusal, mut reader))) => {
            connect::refuse(reader.get_mut(), &refusal).await;
            return Ok(None);
        }
        Err(_) => return Ok(None),
    };

    if !allow.intercepts(&target.host) {
        // Dial before answering. A 200 sent first leaves a failed dial to
        // surface as a TLS handshake that dies for no stated reason, and the
        // client reports whatever it was doing at the time: for a token
        // refresh, "authentication failed".
        let mut upstream = match tunnel::dial(&target).await {
            Ok(upstream) => upstream,
            Err(error) => {
                tracing::warn!(%target, %error, "could not reach a tunnelled host; answered 502");
                connect::refuse(reader.get_mut(), &connect::Refusal::Unreachable).await;
                return Ok(None);
            }
        };
        tunnel::keep_alive(&upstream);
        connect::accept(reader.get_mut()).await?;
        let copied = tunnel::relay(&mut reader, &mut upstream).await?;
        tracing::debug!(host = %target.host, sent = copied.0, received = copied.1, "tunnelled");
        return Ok(None);
    }

    connect::accept(reader.get_mut()).await?;

    let config = match authority.server_config(&target.host) {
        Ok(config) => config,
        Err(error) => {
            // Minting failed, so the handshake cannot happen. Tunnelling
            // instead would be worse than failing: the operator asked for this
            // host to be compressed and would see it silently not be.
            tracing::warn!(host = %target.host, %error, "could not mint a leaf; refusing");
            return Ok(None);
        }
    };

    let alpn_offered: Vec<String> = config
        .alpn_protocols
        .iter()
        .map(|p| String::from_utf8_lossy(p).into_owned())
        .collect();
    let handshake = TlsAcceptor::from(config).accept(reader);
    let tls = match tokio::time::timeout(TLS_HANDSHAKE_TIMEOUT, handshake).await {
        Ok(Ok(tls)) => tls,
        Err(_) => {
            tracing::debug!(host = %target.host, "the client did not finish its TLS handshake");
            return Ok(None);
        }
        Ok(Err(error)) => {
            // Two causes, and they are indistinguishable from this side: the
            // client rejected the certificate, or it offered an ALPN protocol
            // this listener does not advertise. Both end as a handshake EOF.
            // An earlier version of this named only the certificate, and sent
            // the first person to hit the ALPN case looking at trust stores
            // for an hour.
            tracing::warn!(
                host = %target.host,
                %error,
                alpn = ?alpn_offered,
                "TLS handshake failed: either this client does not trust the kompressor CA, \
                 or it offered a protocol absent from proxy.intercept.alpn"
            );
            return Ok(None);
        }
    };

    tracing::debug!(host = %target.host, "intercepted");
    Ok(Some((tls, target)))
}

/// Serve the decrypted requests of one connection until the client is done, or
/// until the ones under way are once the listener is stopping.
async fn serve_intercepted(
    tls: Decrypted,
    target: connect::Target,
    router: Router,
    stopping: tokio::sync::watch::Receiver<bool>,
) -> std::io::Result<()> {
    let origin = InterceptedOrigin {
        host: target.host.clone(),
        port: target.port,
    };
    let tagged = tower::ServiceExt::map_request(router, move |mut request: http::Request<_>| {
        request.extensions_mut().insert(origin.clone());
        request
    });
    let service = hyper_util::service::TowerToHyperService::new(tagged);
    let builder = ServerBuilder::new(TokioExecutor::new());
    let connection = builder.serve_connection_with_upgrades(TokioIo::new(tls), service);
    tokio::pin!(connection);
    let served = tokio::select! {
        served = connection.as_mut() => served,
        _ = stopped(stopping) => {
            connection.as_mut().graceful_shutdown();
            connection.await
        }
    };
    if let Err(error) = served {
        tracing::debug!(host = %target.host, %error, "intercepted connection ended");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Error, ErrorKind};

    #[tokio::test(start_paused = true)]
    async fn running_out_of_descriptors_pauses_the_loop_and_is_logged_now_and_then() {
        let mut errors = AcceptErrors::default();
        let full = Error::other("Too many open files");
        for _ in 0..10 {
            assert_eq!(errors.pause_after(&full), Some(ACCEPT_PAUSE));
            tokio::time::advance(ACCEPT_PAUSE).await;
        }
        assert_eq!(errors.unlogged, 9, "one line for the lot");
        tokio::time::advance(ACCEPT_WARN_EVERY).await;
        errors.pause_after(&full);
        assert_eq!(errors.unlogged, 0, "and another once it is due");
    }

    #[test]
    fn one_client_giving_up_does_not_hold_the_others() {
        let mut errors = AcceptErrors::default();
        let gone = Error::from(ErrorKind::ConnectionAborted);
        assert_eq!(errors.pause_after(&gone), None);
    }
}

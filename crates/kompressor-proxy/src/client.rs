//! The HTTP client every upstream request goes through, and when to replace it.
//!
//! `reqwest` keeps a connection to a provider for as long as something uses it:
//! it is closed only after `pool_idle_timeout` (90 s) with no request on it,
//! and there is no way to flush the pool or cap a connection's age. That is
//! wrong when the network changes under a running proxy. A connection opened
//! before a VPN came up keeps its source address and leaves through the old
//! interface — on macOS a TCP socket stays on the route it was opened on — so
//! it goes on reaching the provider from a network the user meant to leave.
//! When that network is one the provider's edge refuses, every request is a
//! `403`, and a client retrying every two seconds keeps the connection busy, so
//! the idle timeout never runs out. A user report had ten minutes of that,
//! ended only by the client giving up; a packet capture showed the pooled
//! connection on the LAN interface while new connections used the tunnel.
//!
//! A new `reqwest::Client` is the one way to get a new connection, so this
//! holds the current client and builds a new one:
//!
//! - when the provider's edge refuses a request ([`UpstreamClient::reconnect`]),
//!   after which the request is sent once more on the new client; and
//! - when the client is older than `proxy.upstream_reconnect_interval`, so a
//!   connection on a stale route that is *not* refused — traffic quietly
//!   leaving outside the VPN — does not outlive that interval either.
//!
//! Requests already in flight keep the connection they started on: the old
//! client is dropped, and its connections close once their last stream ends.

use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

/// A client younger than this is not rebuilt again on a refusal: on a network the
/// edge refuses whatever the connection, rebuilding for every request would
/// add a TLS handshake and a second refusal to each, and fix nothing.
const MIN_RECONNECT_INTERVAL: Duration = Duration::from_secs(10);

type Build = Box<dyn Fn() -> reqwest::Result<reqwest::Client> + Send + Sync>;

/// The client upstream requests are sent with. See the module documentation.
///
/// Cheap to clone: every clone shares one current client, so every listener a
/// process serves reconnects together.
#[derive(Clone)]
pub struct UpstreamClient(Arc<Inner>);

struct Inner {
    /// How to make a new one. `None` for a client handed in ready-made, which
    /// is then used as it is for the life of the process.
    build: Option<Build>,
    /// Replace the client once it is this old. `None` keeps it until a refusal.
    max_age: Option<Duration>,
    /// [`MIN_RECONNECT_INTERVAL`], except in tests.
    min_reconnect: Duration,
    current: RwLock<Current>,
}

#[derive(Clone)]
struct Current {
    client: reqwest::Client,
    built: Instant,
    /// Bumped on every rebuild, so concurrent requests that were all refused
    /// on the same stale connection rebuild it once between them.
    generation: u64,
}

/// A client and the generation it belongs to, as [`UpstreamClient::get`] hands
/// it out.
#[derive(Clone)]
pub(crate) struct Lease {
    pub(crate) client: reqwest::Client,
    pub(crate) generation: u64,
}

impl UpstreamClient {
    /// A client that is rebuilt with `build` when refused, and when older than
    /// `max_age` (`None` or zero: only when refused).
    pub fn rebuilding<F>(build: F, max_age: Option<Duration>) -> reqwest::Result<UpstreamClient>
    where
        F: Fn() -> reqwest::Result<reqwest::Client> + Send + Sync + 'static,
    {
        UpstreamClient::rebuilding_with_floor(build, max_age, MIN_RECONNECT_INTERVAL)
    }

    /// [`UpstreamClient::rebuilding`], with the shortest time between two
    /// reconnects set by the caller: for tests, which cannot wait ten seconds
    /// for a client to be old enough to replace.
    #[doc(hidden)]
    pub fn rebuilding_with_floor<F>(
        build: F,
        max_age: Option<Duration>,
        min_reconnect: Duration,
    ) -> reqwest::Result<UpstreamClient>
    where
        F: Fn() -> reqwest::Result<reqwest::Client> + Send + Sync + 'static,
    {
        let client = build()?;
        Ok(UpstreamClient(Arc::new(Inner {
            build: Some(Box::new(build)),
            max_age: max_age.filter(|age| !age.is_zero()),
            min_reconnect,
            current: RwLock::new(Current {
                client,
                built: Instant::now(),
                generation: 0,
            }),
        })))
    }

    /// A client used as it is: never rebuilt, so a refusal is relayed rather
    /// than retried on what would be the same connection.
    pub fn fixed(client: reqwest::Client) -> UpstreamClient {
        UpstreamClient(Arc::new(Inner {
            build: None,
            max_age: None,
            min_reconnect: MIN_RECONNECT_INTERVAL,
            current: RwLock::new(Current {
                client,
                built: Instant::now(),
                generation: 0,
            }),
        }))
    }

    /// The client to send with now, rebuilt first if it is past its age.
    pub(crate) fn get(&self) -> Lease {
        let current = self.read();
        let aged = self
            .0
            .max_age
            .is_some_and(|max_age| current.built.elapsed() >= max_age);
        let lease = Lease {
            client: current.client,
            generation: current.generation,
        };
        if !aged {
            return lease;
        }
        // A client that cannot be rebuilt has no `max_age`; one whose rebuild
        // failed keeps going on the old client, which still works.
        self.replace(lease.generation, "age").unwrap_or(lease)
    }

    /// The upstream's edge refused a request sent on `refused`: the client to
    /// send it again with, or `None` to relay the refusal as it is.
    ///
    /// Someone else may have rebuilt the client since `refused` was handed
    /// out, in which case the request goes again on that one. Otherwise a new
    /// one is built, unless the current one is itself younger than
    /// [`MIN_RECONNECT_INTERVAL`] — a new connection refused too — or this
    /// client cannot be rebuilt at all.
    pub(crate) fn reconnect(&self, refused: &Lease) -> Option<Lease> {
        self.0.build.as_ref()?;
        let current = self.read();
        if current.generation != refused.generation {
            return Some(Lease {
                client: current.client,
                generation: current.generation,
            });
        }
        if current.built.elapsed() < self.0.min_reconnect {
            return None;
        }
        self.replace(refused.generation, "refused")
    }

    /// Build a new client in place of generation `stale`. When another caller
    /// got there first, theirs is returned instead of building a second.
    fn replace(&self, stale: u64, why: &'static str) -> Option<Lease> {
        let build = self.0.build.as_ref()?;
        let mut current = self.0.current.write().unwrap_or_else(|e| e.into_inner());
        if current.generation != stale {
            return Some(Lease {
                client: current.client.clone(),
                generation: current.generation,
            });
        }
        match build() {
            Ok(client) => {
                let age = current.built.elapsed();
                current.client = client;
                current.built = Instant::now();
                current.generation += 1;
                // The age is the point when it is the refusal that triggered
                // it: a connection minutes old on a network that changed under
                // it is what this is here for.
                if why == "refused" {
                    tracing::warn!(
                        generation = current.generation,
                        replaced_age_s = age.as_secs(),
                        "the upstream's edge refused the request; reconnecting on a new client"
                    );
                } else {
                    tracing::debug!(
                        generation = current.generation,
                        replaced_age_s = age.as_secs(),
                        "replaced the upstream client"
                    );
                }
                Some(Lease {
                    client: current.client.clone(),
                    generation: current.generation,
                })
            }
            Err(error) => {
                // Building can only fail on TLS setup, which worked at startup;
                // keep what works rather than fail the request over it.
                tracing::warn!(%error, "could not build a new upstream client; keeping the old one");
                None
            }
        }
    }

    fn read(&self) -> Current {
        self.0
            .current
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }
}

impl From<reqwest::Client> for UpstreamClient {
    fn from(client: reqwest::Client) -> Self {
        UpstreamClient::fixed(client)
    }
}

/// Whether a `403` body is the provider's edge refusing the network the
/// request came from, rather than the API refusing the request.
///
/// Anthropic's edge answers `{"error":{"type":"forbidden","message":"Request
/// not allowed"}}` before the request reaches the API; the API's own `403` is a
/// `permission_error`, about the key, which no new connection changes. OpenAI
/// names the region outright.
pub(crate) fn is_edge_refusal(body: &[u8]) -> bool {
    let Ok(value) = serde_json::from_slice::<serde_json::Value>(body) else {
        return false;
    };
    let error = &value["error"];
    error["type"] == "forbidden" || error["code"] == "unsupported_country_region_territory"
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rebuilding(max_age: Option<Duration>) -> UpstreamClient {
        UpstreamClient::rebuilding(|| reqwest::Client::builder().build(), max_age).unwrap()
    }

    fn age(client: &UpstreamClient, by: Duration) {
        let mut current = client.0.current.write().unwrap();
        current.built -= by;
    }

    #[test]
    fn the_edges_refusal_is_told_apart_from_the_apis() {
        assert!(is_edge_refusal(
            br#"{"error":{"type":"forbidden","message":"Request not allowed"}}"#
        ));
        assert!(is_edge_refusal(
            br#"{"error":{"code":"unsupported_country_region_territory","message":"x"}}"#
        ));
        assert!(!is_edge_refusal(
            br#"{"type":"error","error":{"type":"permission_error","message":"no"}}"#
        ));
        assert!(!is_edge_refusal(b"<html>403</html>"));
    }

    #[test]
    fn a_refused_client_is_replaced_and_the_next_refusal_on_it_is_not() {
        let client = rebuilding(None);
        let first = client.get();
        age(&client, MIN_RECONNECT_INTERVAL);
        let second = client
            .reconnect(&first)
            .expect("a stale client is replaced");
        assert_eq!(second.generation, first.generation + 1);
        assert_eq!(client.get().generation, second.generation);
        // The new connection was refused too: the network itself is refused,
        // and rebuilding again would only add a handshake to every request.
        assert!(client.reconnect(&second).is_none());
    }

    #[test]
    fn requests_refused_on_the_same_connection_rebuild_it_once() {
        let client = rebuilding(None);
        let a = client.get();
        let b = client.get();
        age(&client, MIN_RECONNECT_INTERVAL);
        let after_a = client.reconnect(&a).unwrap();
        let after_b = client.reconnect(&b).unwrap();
        assert_eq!(after_a.generation, 1);
        assert_eq!(
            after_b.generation, 1,
            "the second refusal reuses the first's rebuild"
        );
    }

    #[test]
    fn a_client_past_its_age_is_replaced_before_it_is_used() {
        let client = rebuilding(Some(Duration::from_secs(300)));
        assert_eq!(client.get().generation, 0);
        age(&client, Duration::from_secs(301));
        assert_eq!(client.get().generation, 1);
        assert_eq!(client.get().generation, 1);
    }

    #[test]
    fn a_zero_age_means_no_age_limit() {
        let client = rebuilding(Some(Duration::ZERO));
        age(&client, Duration::from_secs(86_400));
        assert_eq!(client.get().generation, 0);
    }

    #[test]
    fn a_client_handed_in_is_never_replaced() {
        let client = UpstreamClient::fixed(reqwest::Client::new());
        let lease = client.get();
        age(&client, Duration::from_secs(86_400));
        assert!(client.reconnect(&lease).is_none());
        assert_eq!(client.get().generation, 0);
    }
}

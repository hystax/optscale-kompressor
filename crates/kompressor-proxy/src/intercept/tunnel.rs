//! The blind relay, for everything this listener does not intercept.
//!
//! A tunnelled connection is copied byte for byte and never decrypted. That is
//! the whole point: a client configured to use this proxy sends all its
//! traffic here, and all of it that is not on the allow list has to reach its
//! origin unexamined.

use std::future::Future;
use std::io;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use futures_util::stream::{FuturesUnordered, StreamExt};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpStream;

use super::connect::Target;

/// How long resolving and connecting to an origin may take, all addresses
/// together.
///
/// Without a bound the operating system decides, and on macOS that is about
/// 75 s *per address*. The client cannot tell a slow dial from a dead proxy,
/// and Claude Code reports a token refresh that never connected as an
/// authentication failure.
const DIAL_TIMEOUT: Duration = Duration::from_secs(10);

/// How long one attempt runs alone before the next address is tried beside
/// it: RFC 8305's recommended "Connection Attempt Delay".
const ATTEMPT_DELAY: Duration = Duration::from_millis(250);

/// Connect to `target`, racing its addresses the way RFC 8305 describes.
///
/// `TcpStream::connect` tries the resolved addresses one after another, and a
/// network that publishes AAAA records but drops IPv6 — what most VPNs do to
/// stop leaks — turns every IPv6 address into a full operating-system connect
/// timeout before IPv4 is tried. Every Anthropic host has an IPv6 address.
/// Node, which the client runs on, falls back by itself, and so does the
/// `reqwest` client on the intercepted path; this tunnel was the one hop that
/// did not, so the integration failed on networks where the client alone
/// worked.
///
/// The host is resolved as a `(host, port)` pair rather than a `host:port`
/// string, so an IPv6 literal is not split at its last colon.
pub async fn dial(target: &Target) -> io::Result<TcpStream> {
    let attempt = async {
        let addresses: Vec<SocketAddr> =
            tokio::net::lookup_host((target.host.as_str(), target.port))
                .await?
                .collect();
        race(addresses, ATTEMPT_DELAY, TcpStream::connect).await
    };
    match tokio::time::timeout(DIAL_TIMEOUT, attempt).await {
        Ok(result) => result,
        Err(_) => Err(io::Error::new(
            io::ErrorKind::TimedOut,
            format!("no address answered within {}s", DIAL_TIMEOUT.as_secs()),
        )),
    }
}

/// How long the direction still open may carry nothing once the other has
/// ended.
///
/// Counted from the last byte, not from the close, so a client that ends its
/// request and then reads a long answer keeps it. An origin that never answers
/// the close, because the route to it went with a VPN, does not keep both
/// sockets for ever.
const HALF_CLOSED_IDLE: Duration = Duration::from_secs(60);

/// When a silent connection is probed, how often, and how many probes may go
/// unanswered. A quiet tunnel whose peer is alive answers and is kept, which
/// is why this is not an idle timeout.
const KEEPALIVE_IDLE: Duration = Duration::from_secs(60);
const KEEPALIVE_INTERVAL: Duration = Duration::from_secs(15);
#[cfg(any(unix, windows))]
const KEEPALIVE_PROBES: u32 = 4;

/// Have the operating system notice a peer that vanished without closing.
///
/// Best effort: a platform that refuses the option leaves the tunnel as it
/// would have been without it.
pub fn keep_alive(stream: &TcpStream) {
    let probes = socket2::TcpKeepalive::new()
        .with_time(KEEPALIVE_IDLE)
        .with_interval(KEEPALIVE_INTERVAL);
    #[cfg(any(unix, windows))]
    let probes = probes.with_retries(KEEPALIVE_PROBES);
    if let Err(error) = socket2::SockRef::from(stream).set_tcp_keepalive(&probes) {
        tracing::debug!(%error, "could not enable keepalive on a tunnelled connection");
    }
}

/// Copy in both directions until both have ended, or one has and the other
/// has been silent for [`HALF_CLOSED_IDLE`].
///
/// `tokio::io::copy_bidirectional` waits for both without a bound, which left
/// two descriptors behind for every client that closed on an origin that did
/// not.
///
/// Errors are returned rather than logged here so the caller can report them
/// with the connection's context attached.
pub async fn relay<S>(client: &mut S, upstream: &mut TcpStream) -> io::Result<(u64, u64)>
where
    S: AsyncRead + AsyncWrite + Unpin + ?Sized,
{
    let (from_client, to_client) = tokio::io::split(client);
    let (from_upstream, to_upstream) = upstream.split();
    let (sent, received) = (AtomicU64::new(0), AtomicU64::new(0));
    {
        let up = pump(from_client, to_upstream, &sent);
        let down = pump(from_upstream, to_client, &received);
        tokio::pin!(up, down);
        tokio::select! {
            ended = &mut up => {
                ended?;
                drain(down, &received).await?;
            }
            ended = &mut down => {
                ended?;
                drain(up, &sent).await?;
            }
        }
    }
    Ok((sent.into_inner(), received.into_inner()))
}

/// Copy one direction to its end and pass the end on, counting as it goes.
async fn pump<R, W>(mut from: R, mut to: W, moved: &AtomicU64) -> io::Result<()>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let mut buffer = vec![0u8; 8 * 1024];
    loop {
        let read = from.read(&mut buffer).await?;
        if read == 0 {
            return to.shutdown().await;
        }
        to.write_all(&buffer[..read]).await?;
        to.flush().await?;
        moved.fetch_add(read as u64, Ordering::Relaxed);
    }
}

/// Let the remaining direction finish, for as long as it is moving bytes.
async fn drain<F>(mut rest: Pin<&mut F>, moved: &AtomicU64) -> io::Result<()>
where
    F: Future<Output = io::Result<()>>,
{
    loop {
        let before = moved.load(Ordering::Relaxed);
        match tokio::time::timeout(HALF_CLOSED_IDLE, rest.as_mut()).await {
            Ok(ended) => return ended,
            Err(_) if moved.load(Ordering::Relaxed) == before => return Ok(()),
            Err(_) => {}
        }
    }
}

/// Start an attempt per address, `delay` apart, and keep the first to connect.
///
/// A failed attempt starts the next address at once rather than waiting out
/// the delay. The connector is a parameter so the race can be tested without
/// a network that drops packets.
async fn race<T, F, Fut>(addresses: Vec<SocketAddr>, delay: Duration, connect: F) -> io::Result<T>
where
    F: Fn(SocketAddr) -> Fut,
    Fut: Future<Output = io::Result<T>>,
{
    let mut queue = interleave(addresses).into_iter();
    let mut attempts = FuturesUnordered::new();
    match queue.next() {
        Some(address) => attempts.push(connect(address)),
        None => {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                "the host resolved to no address",
            ));
        }
    }
    loop {
        let more = queue.len() > 0;
        tokio::select! {
            // `attempts` is never empty here: it is refilled or the function
            // returns whenever an attempt ends.
            Some(result) = attempts.next() => match result {
                Ok(stream) => return Ok(stream),
                Err(error) => match queue.next() {
                    Some(address) => attempts.push(connect(address)),
                    None if attempts.is_empty() => return Err(error),
                    None => {}
                },
            },
            _ = tokio::time::sleep(delay), if more => {
                if let Some(address) = queue.next() {
                    attempts.push(connect(address));
                }
            }
        }
    }
}

/// Alternate address families, starting with the resolver's first choice, so
/// a family that is unreachable costs one attempt delay rather than every
/// address it has.
fn interleave(addresses: Vec<SocketAddr>) -> Vec<SocketAddr> {
    let Some(first) = addresses.first() else {
        return addresses;
    };
    let preferred_v6 = first.is_ipv6();
    let (mut preferred, mut other): (Vec<_>, Vec<_>) = addresses
        .into_iter()
        .partition(|address| address.is_ipv6() == preferred_v6);
    let mut out = Vec::with_capacity(preferred.len() + other.len());
    preferred.reverse();
    other.reverse();
    loop {
        match (preferred.pop(), other.pop()) {
            (None, None) => break,
            (a, b) => out.extend(a.into_iter().chain(b)),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    #[tokio::test]
    async fn copies_both_directions_without_looking() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        // An echo that also greets, so both directions carry bytes.
        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            socket.write_all(b"hello").await.unwrap();
            let mut buf = [0u8; 5];
            socket.read_exact(&mut buf).await.unwrap();
            socket.write_all(&buf).await.unwrap();
        });

        let (mut client, mut proxy_side) = tokio::io::duplex(1024);
        let target = Target {
            host: "127.0.0.1".to_string(),
            port: addr.port(),
        };
        let relayed = tokio::spawn(async move {
            let mut upstream = dial(&target).await.unwrap();
            relay(&mut proxy_side, &mut upstream).await
        });

        let mut greeting = [0u8; 5];
        client.read_exact(&mut greeting).await.unwrap();
        assert_eq!(&greeting, b"hello");
        client.write_all(b"world").await.unwrap();
        let mut echoed = [0u8; 5];
        client.read_exact(&mut echoed).await.unwrap();
        assert_eq!(&echoed, b"world");

        drop(client);
        let (from_client, to_client) = relayed.await.unwrap().unwrap();
        assert_eq!(from_client, 5);
        assert_eq!(to_client, 10);
    }

    /// A client end, the relay between, and the origin's end of the tunnel.
    async fn tunnelled() -> (
        tokio::io::DuplexStream,
        TcpStream,
        tokio::task::JoinHandle<io::Result<(u64, u64)>>,
    ) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut upstream = TcpStream::connect(listener.local_addr().unwrap())
            .await
            .unwrap();
        let (origin, _) = listener.accept().await.unwrap();
        let (client, mut proxy_side) = tokio::io::duplex(1024);
        let relayed = tokio::spawn(async move { relay(&mut proxy_side, &mut upstream).await });
        (client, origin, relayed)
    }

    #[tokio::test]
    async fn an_origin_that_never_closes_does_not_outlive_its_client() {
        let (mut client, mut origin, relayed) = tunnelled().await;
        client.write_all(b"bye").await.unwrap();
        drop(client);
        let mut got = Vec::new();
        // Reads to the end: the client's close was passed on.
        origin.read_to_end(&mut got).await.unwrap();
        assert_eq!(got, b"bye");

        // The origin still holds its socket and says nothing.
        tokio::time::pause();
        let started = tokio::time::Instant::now();
        let relayed = relayed.await.unwrap().unwrap();
        assert_eq!(relayed, (3, 0));
        assert!(started.elapsed() <= HALF_CLOSED_IDLE + Duration::from_secs(1));
    }

    #[tokio::test]
    async fn a_half_closed_tunnel_lasts_while_the_answer_is_coming() {
        let (mut client, mut origin, relayed) = tunnelled().await;
        client.shutdown().await.unwrap();
        assert_eq!(origin.read(&mut [0u8; 1]).await.unwrap(), 0);

        tokio::time::pause();
        let mut byte = [0u8; 1];
        for _ in 0..5 {
            tokio::time::advance(HALF_CLOSED_IDLE * 2 / 3).await;
            origin.write_all(b"x").await.unwrap();
            // The clock stands still while bytes cross a real socket.
            tokio::time::resume();
            client.read_exact(&mut byte).await.unwrap();
            tokio::time::pause();
        }
        assert!(!relayed.is_finished(), "well past the bound, still moving");
        drop(origin);
        assert_eq!(relayed.await.unwrap().unwrap(), (0, 5));
    }

    #[tokio::test]
    async fn a_tunnelled_socket_is_probed() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let stream = TcpStream::connect(listener.local_addr().unwrap())
            .await
            .unwrap();
        assert!(!socket2::SockRef::from(&stream).keepalive().unwrap());
        keep_alive(&stream);
        assert!(socket2::SockRef::from(&stream).keepalive().unwrap());
    }

    #[tokio::test]
    async fn a_refused_origin_is_an_error_not_a_hang() {
        // Port 1 on loopback has nothing on it.
        let target = Target {
            host: "127.0.0.1".to_string(),
            port: 1,
        };
        assert!(dial(&target).await.is_err());
    }

    fn v4(last: u8) -> SocketAddr {
        SocketAddr::from(([192, 0, 2, last], 443))
    }

    fn v6(last: u16) -> SocketAddr {
        SocketAddr::from(([0x2001, 0xdb8, 0, 0, 0, 0, 0, last], 443))
    }

    #[test]
    fn families_alternate_from_the_resolvers_first_choice() {
        assert_eq!(
            interleave(vec![v6(1), v6(2), v6(3), v4(1)]),
            vec![v6(1), v4(1), v6(2), v6(3)]
        );
        assert_eq!(
            interleave(vec![v4(1), v4(2), v6(1)]),
            vec![v4(1), v6(1), v4(2)]
        );
        assert!(interleave(Vec::new()).is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn a_silent_ipv6_address_costs_one_attempt_delay_not_a_timeout() {
        // The VPN case: the AAAA address never answers and the A address does.
        let started = tokio::time::Instant::now();
        let won = race(vec![v6(1), v4(1)], ATTEMPT_DELAY, |address| async move {
            if address.is_ipv6() {
                std::future::pending::<()>().await;
            }
            Ok::<_, io::Error>(address)
        })
        .await
        .unwrap();
        assert_eq!(won, v4(1));
        assert_eq!(started.elapsed(), ATTEMPT_DELAY);
    }

    #[tokio::test(start_paused = true)]
    async fn a_refused_address_moves_on_without_waiting() {
        let started = tokio::time::Instant::now();
        let won = race(vec![v6(1), v4(1)], ATTEMPT_DELAY, |address| async move {
            if address.is_ipv6() {
                return Err(io::Error::from(io::ErrorKind::ConnectionRefused));
            }
            Ok(address)
        })
        .await
        .unwrap();
        assert_eq!(won, v4(1));
        assert_eq!(started.elapsed(), Duration::ZERO);
    }

    #[tokio::test(start_paused = true)]
    async fn every_address_failing_reports_the_last_error() {
        let error = race(vec![v6(1), v4(1)], ATTEMPT_DELAY, |_| async {
            Err::<(), _>(io::Error::from(io::ErrorKind::ConnectionRefused))
        })
        .await
        .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::ConnectionRefused);
    }

    #[tokio::test]
    async fn no_address_is_an_error_not_a_hang() {
        let error = race(Vec::new(), ATTEMPT_DELAY, |address| async move {
            Ok::<_, io::Error>(address)
        })
        .await
        .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::NotFound);
    }
}

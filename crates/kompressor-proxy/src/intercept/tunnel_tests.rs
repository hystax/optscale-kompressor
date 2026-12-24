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

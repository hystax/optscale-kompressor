//! The intercept listener gives back every descriptor a client cost it.
//!
//! A tunnel whose client had closed used to wait without a bound for the origin
//! to close too, so an origin that never did, as after a VPN change, left two
//! descriptors behind per client until `accept` failed with "Too many open
//! files".
//!
//! Alone in its file, and one test, because it counts the descriptors of the
//! whole process: a test running beside it would be counted too.
#![cfg(unix)]

use std::time::Duration;

use axum::Router;
use kompressor_proxy::intercept::Intercept;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

const CLIENTS: usize = 20;

fn open_descriptors() -> usize {
    std::fs::read_dir("/dev/fd")
        .expect("the descriptor table")
        .count()
}

#[tokio::test]
async fn clients_that_close_leave_no_descriptors_behind() {
    let ca_dir = tempfile::tempdir().expect("ca dir");
    let intercept = Intercept::bind(
        "127.0.0.1:0",
        &["api.anthropic.com".to_string()],
        ca_dir.path(),
        &["http/1.1".to_string()],
        8,
    )
    .await
    .expect("bind");
    let proxy = intercept.address();
    tokio::spawn(intercept.serve(Router::new(), std::future::pending()));
    let origin = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let connect = format!("CONNECT {} HTTP/1.1\r\n\r\n", origin.local_addr().unwrap());

    let before = open_descriptors();
    let mut held = Vec::new();
    for _ in 0..CLIENTS {
        let mut client = TcpStream::connect(proxy).await.unwrap();
        client.write_all(connect.as_bytes()).await.unwrap();
        let (mut at_origin, _) = origin.accept().await.unwrap();
        let mut reply = Vec::new();
        while !reply.ends_with(b"\r\n\r\n") {
            reply.push(client.read_u8().await.expect("a reply to CONNECT"));
        }
        assert!(reply.starts_with(b"HTTP/1.1 200"));
        drop(client);
        // The close reached the origin, which keeps its own end open.
        assert_eq!(at_origin.read(&mut [0u8; 1]).await.unwrap(), 0);
        held.push(at_origin);
    }

    // Everything on a real socket has happened; only timers are left, and a
    // paused clock runs straight through them.
    tokio::time::pause();
    tokio::time::sleep(Duration::from_secs(300)).await;

    let leaked = open_descriptors() as i64 - (before + held.len()) as i64;
    assert_eq!(leaked, 0, "descriptors left behind by {CLIENTS} clients");
}

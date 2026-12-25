//! The intercept listener, end to end.
//!
//! The unit tests cover parsing, matching and the authority. What they cannot
//! show is the thing the module exists for: that a client which believes it is
//! talking to a provider reaches our router instead, and that a client talking
//! to anything else is not touched. Both are checked here against a real
//! socket, a real handshake and a real `CONNECT`.

use std::path::PathBuf;

use axum::Router;
use axum::routing::get;
use kompressor_proxy::intercept::Intercept;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

fn temp_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "kompressor-intercept-{name}-{}-{:?}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    dir
}

/// A router that says who answered, so a response cannot be mistaken for one
/// from somewhere else.
fn router() -> Router {
    Router::new().route("/v1/messages", get(|| async { "served by the router" }))
}

#[tokio::test]
async fn an_intercepted_host_reaches_our_router() {
    let ca_dir = temp_dir("router");
    let intercept = Intercept::bind(
        "127.0.0.1:0",
        &["api.anthropic.com".to_string()],
        &ca_dir,
        &["http/1.1".to_string()],
        8,
    )
    .await
    .expect("bind");
    let proxy = intercept.address();
    let ca_pem = std::fs::read(intercept.certificate_path()).expect("ca pem");

    let (stop_tx, stop_rx) = tokio::sync::oneshot::channel::<()>();
    tokio::spawn(intercept.serve(router(), async move {
        let _ = stop_rx.await;
    }));

    // A client that believes it is talking to the provider: it resolves and
    // trusts nothing of ours except the CA, and names the provider's host.
    let client = reqwest::Client::builder()
        .proxy(reqwest::Proxy::all(format!("http://{proxy}")).expect("proxy"))
        .add_root_certificate(reqwest::Certificate::from_pem(&ca_pem).expect("cert"))
        // Nothing listens on the real address in this test, and nothing needs
        // to: an intercepted connection never reaches an origin.
        .danger_accept_invalid_certs(false)
        .build()
        .expect("client");

    let response = client
        .get("https://api.anthropic.com/v1/messages")
        .send()
        .await
        .expect("request");
    assert!(response.status().is_success(), "{:?}", response.status());
    assert_eq!(response.text().await.unwrap(), "served by the router");

    let _ = stop_tx.send(());
    let _ = std::fs::remove_dir_all(&ca_dir);
}

#[tokio::test]
async fn an_intercepted_request_carries_the_origin_it_was_addressed_to() {
    use axum::Extension;
    use kompressor_proxy::intercept::InterceptedOrigin;

    let ca_dir = temp_dir("origin");
    let intercept = Intercept::bind(
        "127.0.0.1:0",
        &["api.anthropic.com".to_string()],
        &ca_dir,
        &["http/1.1".to_string()],
        8,
    )
    .await
    .expect("bind");
    let proxy = intercept.address();
    let ca_pem = std::fs::read(intercept.certificate_path()).expect("ca pem");

    let echo = Router::new().route(
        "/v1/code/sessions",
        get(
            |Extension(origin): Extension<InterceptedOrigin>| async move {
                format!("{}:{}", origin.host, origin.port)
            },
        ),
    );
    let (stop_tx, stop_rx) = tokio::sync::oneshot::channel::<()>();
    tokio::spawn(intercept.serve(echo, async move {
        let _ = stop_rx.await;
    }));

    let client = reqwest::Client::builder()
        .proxy(reqwest::Proxy::all(format!("http://{proxy}")).expect("proxy"))
        .add_root_certificate(reqwest::Certificate::from_pem(&ca_pem).expect("cert"))
        .build()
        .expect("client");
    let response = client
        .get("https://api.anthropic.com/v1/code/sessions")
        .send()
        .await
        .expect("request");
    assert!(response.status().is_success(), "{:?}", response.status());
    assert_eq!(response.text().await.unwrap(), "api.anthropic.com:443");

    let _ = stop_tx.send(());
    let _ = std::fs::remove_dir_all(&ca_dir);
}

#[tokio::test]
async fn any_other_host_is_tunnelled_untouched() {
    // An origin that is not HTTP at all, so anything that reads or rewrites
    // the stream would corrupt it.
    let origin = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin_addr = origin.local_addr().unwrap();
    tokio::spawn(async move {
        let (mut socket, _) = origin.accept().await.unwrap();
        let mut buf = [0u8; 4];
        socket.read_exact(&mut buf).await.unwrap();
        socket.write_all(b"pong").await.unwrap();
    });

    let ca_dir = temp_dir("tunnel");
    let intercept = Intercept::bind(
        "127.0.0.1:0",
        &["api.anthropic.com".to_string()],
        &ca_dir,
        &["http/1.1".to_string()],
        8,
    )
    .await
    .expect("bind");
    let proxy = intercept.address();

    let (stop_tx, stop_rx) = tokio::sync::oneshot::channel::<()>();
    tokio::spawn(intercept.serve(router(), async move {
        let _ = stop_rx.await;
    }));

    let mut stream = TcpStream::connect(proxy).await.unwrap();
    stream
        .write_all(
            format!("CONNECT {origin_addr} HTTP/1.1\r\nHost: {origin_addr}\r\n\r\n").as_bytes(),
        )
        .await
        .unwrap();

    let mut head = Vec::new();
    let mut byte = [0u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        stream.read_exact(&mut byte).await.unwrap();
        head.push(byte[0]);
    }
    assert!(
        String::from_utf8_lossy(&head).starts_with("HTTP/1.1 200"),
        "{}",
        String::from_utf8_lossy(&head)
    );

    // Bytes that are not TLS and not HTTP cross unchanged.
    stream.write_all(b"ping").await.unwrap();
    let mut pong = [0u8; 4];
    stream.read_exact(&mut pong).await.unwrap();
    assert_eq!(&pong, b"pong");

    let _ = stop_tx.send(());
    let _ = std::fs::remove_dir_all(&ca_dir);
}

#[tokio::test]
async fn a_request_that_is_not_connect_is_refused_in_http() {
    let ca_dir = temp_dir("refuse");
    let intercept = Intercept::bind(
        "127.0.0.1:0",
        &["api.anthropic.com".to_string()],
        &ca_dir,
        &["http/1.1".to_string()],
        8,
    )
    .await
    .expect("bind");
    let proxy = intercept.address();

    let (stop_tx, stop_rx) = tokio::sync::oneshot::channel::<()>();
    tokio::spawn(intercept.serve(router(), async move {
        let _ = stop_rx.await;
    }));

    // Somebody opened the port in a browser. A closed socket would read as a
    // dead process; a status line says what happened.
    let mut stream = TcpStream::connect(proxy).await.unwrap();
    stream
        .write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\n\r\n")
        .await
        .unwrap();
    let mut answer = String::new();
    stream.read_to_string(&mut answer).await.unwrap();
    assert!(answer.starts_with("HTTP/1.1 405"), "{answer}");

    let _ = stop_tx.send(());
    let _ = std::fs::remove_dir_all(&ca_dir);
}

#[tokio::test]
async fn a_client_that_stalls_in_the_handshake_is_let_go() {
    let ca_dir = temp_dir("stalled");
    let intercept = Intercept::bind(
        "127.0.0.1:0",
        &["api.anthropic.com".to_string()],
        &ca_dir,
        &["http/1.1".to_string()],
        8,
    )
    .await
    .expect("bind");
    let proxy = intercept.address();
    tokio::spawn(intercept.serve(router(), std::future::pending()));

    let mut client = TcpStream::connect(proxy).await.unwrap();
    client
        .write_all(b"CONNECT api.anthropic.com:443 HTTP/1.1\r\n\r\n")
        .await
        .unwrap();
    let mut reply = Vec::new();
    while !reply.ends_with(b"\r\n\r\n") {
        reply.push(client.read_u8().await.expect("a reply to CONNECT"));
    }
    assert!(reply.starts_with(b"HTTP/1.1 200"));

    // The client says nothing more and keeps its socket open.
    tokio::time::pause();
    let closed = tokio::time::timeout(
        std::time::Duration::from_secs(300),
        client.read(&mut [0u8; 1]),
    )
    .await
    .expect("the listener closed the connection");
    assert_eq!(closed.unwrap(), 0);
    let _ = std::fs::remove_dir_all(&ca_dir);
}

/// A restart must not cut an answer that is being written, and must not wait
/// for a tunnel nobody is using.
#[tokio::test]
async fn a_stop_waits_for_the_intercepted_request_under_way() {
    let ca_dir = temp_dir("graceful");
    let intercept = Intercept::bind(
        "127.0.0.1:0",
        &["api.anthropic.com".to_string()],
        &ca_dir,
        &["h2".to_string(), "http/1.1".to_string()],
        8,
    )
    .await
    .expect("bind");
    let proxy = intercept.address();
    let ca_pem = std::fs::read(intercept.certificate_path()).expect("ca pem");
    let (arrived_tx, mut arrived) = tokio::sync::mpsc::channel::<()>(1);
    let answer = std::sync::Arc::new(tokio::sync::Notify::new());
    let held = answer.clone();
    let slow = Router::new().route(
        "/v1/messages",
        get(move || async move {
            arrived_tx.send(()).await.unwrap();
            held.notified().await;
            "the whole answer"
        }),
    );
    let (stop_tx, stop_rx) = tokio::sync::oneshot::channel::<()>();
    let mut serving = tokio::spawn(intercept.serve(slow, async move {
        let _ = stop_rx.await;
    }));

    let origin = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut tunnel = TcpStream::connect(proxy).await.unwrap();
    let connect = format!("CONNECT {} HTTP/1.1\r\n\r\n", origin.local_addr().unwrap());
    tunnel.write_all(connect.as_bytes()).await.unwrap();
    let _origin_end = origin.accept().await.unwrap();

    let client = reqwest::Client::builder()
        .proxy(reqwest::Proxy::all(format!("http://{proxy}")).expect("proxy"))
        .add_root_certificate(reqwest::Certificate::from_pem(&ca_pem).expect("cert"))
        .build()
        .expect("client");
    let request = tokio::spawn(client.get("https://api.anthropic.com/v1/messages").send());
    arrived.recv().await.expect("the request is under way");

    stop_tx.send(()).unwrap();
    let early = tokio::time::timeout(std::time::Duration::from_millis(200), &mut serving).await;
    assert!(early.is_err(), "stopped with a request under way");
    answer.notify_one();
    let response = request.await.unwrap().expect("an answer");
    assert_eq!(response.text().await.unwrap(), "the whole answer");
    tokio::time::timeout(std::time::Duration::from_secs(5), serving)
        .await
        .expect("nothing left to wait for, the tunnel included")
        .unwrap();
    let _ = std::fs::remove_dir_all(&ca_dir);
}

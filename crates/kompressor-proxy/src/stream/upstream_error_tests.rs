use super::pull::{Pull, next_chunk};
use super::*;
use futures_util::stream::BoxStream;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

#[tokio::test]
async fn a_truncated_upstream_body_is_not_a_clean_end() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let mut request = [0u8; 1024];
        assert!(socket.read(&mut request).await.unwrap() > 0);
        socket
            .write_all(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nContent-Type: text/event-stream\r\n\r\n5\r\nhello\r\nA\r\nabc")
            .await
            .unwrap();
    });
    let response = reqwest::Client::new()
        .get(format!("http://{address}"))
        .send()
        .await
        .unwrap();
    let mut body: BoxStream<'static, reqwest::Result<Bytes>> = Box::pin(response.bytes_stream());
    let (tx, _rx) = tokio::sync::mpsc::channel(2);
    assert!(matches!(
        next_chunk(&mut body, &tx, Duration::from_secs(1), false, false, None).await,
        Pull::Chunk(_)
    ));
    let mut failed = false;
    for _ in 0..4 {
        match next_chunk(&mut body, &tx, Duration::from_secs(1), false, false, None).await {
            Pull::Chunk(_) => continue,
            Pull::UpstreamError(_) => {
                failed = true;
                break;
            }
            Pull::HeldTooLong => unreachable!("no deadline was given"),
            Pull::Done | Pull::ClientGone => break,
        }
    }
    assert!(
        failed,
        "the truncated chunked body must produce a transport error"
    );
    server.await.unwrap();
}

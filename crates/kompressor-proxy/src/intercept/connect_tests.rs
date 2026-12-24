use super::*;
use tokio::io::AsyncReadExt;

fn block_on<F: std::future::Future>(future: F) -> F::Output {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(future)
}

/// A reader that counts what is pulled out of it, so a test can say how
/// much of an endless input was actually consumed.
struct Counted<R> {
    inner: R,
    pulled: std::sync::Arc<std::sync::atomic::AtomicUsize>,
}

impl<R: tokio::io::AsyncRead + Unpin> tokio::io::AsyncRead for Counted<R> {
    fn poll_read(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        let before = buf.filled().len();
        let poll = std::pin::Pin::new(&mut self.inner).poll_read(cx, buf);
        self.pulled.fetch_add(
            buf.filled().len() - before,
            std::sync::atomic::Ordering::Relaxed,
        );
        poll
    }
}

/// A request line that never ends is refused once the header allowance is
/// spent — not after the whole of it has been buffered. `read_line` has no
/// limit of its own, so 64 MiB of `A` used to be read into one `String`
/// before the size was looked at.
#[test]
fn an_endless_request_line_is_refused_at_the_cap() {
    let pulled = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let input = Counted {
        inner: tokio::io::repeat(b'A').take(64 << 20),
        pulled: pulled.clone(),
    };
    let result = block_on(read_connect(input));
    assert!(matches!(result, Err((Refusal::Unreadable, _))));
    let pulled = pulled.load(std::sync::atomic::Ordering::Relaxed);
    assert!(
        pulled <= MAX_HEADER_BYTES + 64 * 1024,
        "{pulled} bytes were read before the refusal"
    );
}

/// The same for one header with no newline after a valid request line.
#[test]
fn an_endless_header_is_refused_at_the_cap() {
    let pulled = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let head: &[u8] = b"CONNECT api.anthropic.com:443 HTTP/1.1\r\nX-Pad: ";
    let input = Counted {
        inner: head.chain(tokio::io::repeat(b'A').take(64 << 20)),
        pulled: pulled.clone(),
    };
    let result = block_on(read_connect(input));
    assert!(matches!(result, Err((Refusal::Unreadable, _))));
    assert!(pulled.load(std::sync::atomic::Ordering::Relaxed) <= MAX_HEADER_BYTES + 64 * 1024);
}

/// Many small headers that together pass the allowance are refused too.
#[test]
fn headers_that_add_up_past_the_cap_are_refused() {
    let mut request = b"CONNECT api.anthropic.com:443 HTTP/1.1\r\n".to_vec();
    for i in 0..2_000 {
        request.extend_from_slice(format!("X-H{i}: value\r\n").as_bytes());
    }
    request.extend_from_slice(b"\r\n");
    assert!(request.len() > MAX_HEADER_BYTES);
    let result = block_on(read_connect(&request[..]));
    assert!(matches!(result, Err((Refusal::Unreadable, _))));
}

/// An ordinary request still reads, and the bytes after the blank line —
/// the start of the TLS handshake — are left for the tunnel.
#[test]
fn a_normal_request_reads_and_leaves_the_handshake_bytes() {
    let request: &[u8] =
        b"CONNECT api.anthropic.com:443 HTTP/1.1\r\nHost: api.anthropic.com:443\r\nProxy-Connection: keep-alive\r\n\r\n\x16\x03\x01hello";
    let (target, mut reader) = match block_on(read_connect(request)) {
        Ok(pair) => pair,
        Err((refusal, _)) => panic!("refused: {refusal:?}"),
    };
    assert_eq!(
        (target.host.as_str(), target.port),
        ("api.anthropic.com", 443)
    );
    let mut rest = Vec::new();
    block_on(reader.read_to_end(&mut rest)).unwrap();
    assert_eq!(rest, b"\x16\x03\x01hello");
}

/// Input that ends before the blank line, or is empty, is unreadable.
#[test]
fn a_request_cut_short_is_unreadable() {
    for input in [
        &b""[..],
        b"CONNECT a:1 HTTP/1.1\r\n",
        b"CONNECT a:1 HTTP/1.1\r\nHost: a",
    ] {
        assert!(
            matches!(block_on(read_connect(input)), Err((Refusal::Unreadable, _))),
            "{:?}",
            String::from_utf8_lossy(input)
        );
    }
}

#[test]
fn parses_a_normal_connect() {
    let t = parse_request_line("CONNECT api.anthropic.com:443 HTTP/1.1").unwrap();
    assert_eq!(t.host, "api.anthropic.com");
    assert_eq!(t.port, 443);
}

#[test]
fn lowercases_the_host_so_matching_need_not() {
    assert_eq!(
        parse_request_line("CONNECT API.Anthropic.COM:443 HTTP/1.1")
            .unwrap()
            .host,
        "api.anthropic.com"
    );
}

#[test]
fn a_bracketed_ipv6_literal_keeps_its_port() {
    let t = parse_request_line("CONNECT [2001:db8::1]:443 HTTP/1.1").unwrap();
    assert_eq!(t.host, "2001:db8::1");
    assert_eq!(t.port, 443);
    assert_eq!(t.to_string(), "[2001:db8::1]:443");
}

#[test]
fn anything_but_connect_is_405() {
    // A browser opened the port directly. Saying so beats a dead socket.
    assert_eq!(
        parse_request_line("GET / HTTP/1.1").unwrap_err(),
        Refusal::NotConnect
    );
    assert!(Refusal::NotConnect.status_line().contains("405"));
}

#[test]
fn malformed_authorities_are_400() {
    for line in [
        "CONNECT api.anthropic.com HTTP/1.1",
        "CONNECT :443 HTTP/1.1",
        "CONNECT api.anthropic.com:https HTTP/1.1",
        "CONNECT api.anthropic.com:99999 HTTP/1.1",
    ] {
        assert_eq!(
            parse_request_line(line).unwrap_err(),
            Refusal::BadAuthority,
            "{line}"
        );
    }
}

#[test]
fn an_empty_line_is_unreadable_rather_than_a_panic() {
    assert_eq!(parse_request_line("").unwrap_err(), Refusal::Unreadable);
}

#[tokio::test]
async fn reads_the_request_and_stops_at_the_blank_line() {
    let wire = b"CONNECT api.anthropic.com:443 HTTP/1.1\r\nHost: api.anthropic.com:443\r\nProxy-Connection: keep-alive\r\n\r\n\x16\x03\x01";
    let (target, mut reader) = read_connect(&wire[..]).await.unwrap();
    assert_eq!(target.to_string(), "api.anthropic.com:443");
    // The TLS ClientHello's first byte must still be there to be read.
    let mut rest = Vec::new();
    tokio::io::AsyncReadExt::read_to_end(&mut reader, &mut rest)
        .await
        .unwrap();
    assert_eq!(rest, b"\x16\x03\x01");
}

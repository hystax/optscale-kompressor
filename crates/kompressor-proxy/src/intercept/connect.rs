//! Reading the `CONNECT` request a proxy-configured client opens with.
//!
//! Only enough HTTP to answer one method. Everything this listener serves
//! arrives as `CONNECT host:port HTTP/1.1`, and anything else is refused
//! rather than guessed at: this is not a general proxy and should not look
//! like one.

use std::fmt;

use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

/// The authority a client asked to reach.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Target {
    pub host: String,
    pub port: u16,
}

impl fmt::Display for Target {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.host.contains(':') {
            // an IPv6 literal, which needs its brackets back to be an authority
            write!(f, "[{}]:{}", self.host, self.port)
        } else {
            write!(f, "{}:{}", self.host, self.port)
        }
    }
}

/// Why a request line was not a CONNECT this listener will serve.
#[derive(Debug, PartialEq, Eq)]
pub enum Refusal {
    /// A method other than CONNECT. A browser pointed here by accident, or a
    /// client that thinks this is an origin server.
    NotConnect,
    /// CONNECT with an authority that does not parse.
    BadAuthority,
    /// The client hung up, or sent a header block longer than any real one.
    Unreadable,
    /// The origin of a tunnelled host could not be reached. Answered before
    /// the tunnel opens, so the client sees a proxy error instead of a
    /// handshake that dies after "200 Connection Established".
    Unreachable,
}

impl Refusal {
    /// The status line to answer with. A refusal is still an HTTP response:
    /// closing the socket silently makes a client retry rather than report.
    pub fn status_line(&self) -> &'static str {
        match self {
            Refusal::NotConnect => "HTTP/1.1 405 Method Not Allowed\r\n\r\n",
            Refusal::BadAuthority => "HTTP/1.1 400 Bad Request\r\n\r\n",
            Refusal::Unreadable => "HTTP/1.1 400 Bad Request\r\n\r\n",
            Refusal::Unreachable => "HTTP/1.1 502 Bad Gateway\r\n\r\n",
        }
    }
}

/// Header blocks larger than this are a client doing something other than
/// opening a tunnel.
const MAX_HEADER_BYTES: usize = 16 * 1024;

/// Parse one request line. Split out from the reading so it can be tested
/// without a socket, which is most of what is worth testing here.
pub(super) fn parse_request_line(line: &str) -> Result<Target, Refusal> {
    let mut parts = line.split_whitespace();
    let method = parts.next().ok_or(Refusal::Unreadable)?;
    if !method.eq_ignore_ascii_case("CONNECT") {
        return Err(Refusal::NotConnect);
    }
    let authority = parts.next().ok_or(Refusal::BadAuthority)?;
    // CONNECT carries `host:port`, always with the port: RFC 9110 requires it,
    // and a bare host here means something other than a tunnel is happening.
    let (host, port) = authority.rsplit_once(':').ok_or(Refusal::BadAuthority)?;
    let host = host.trim_matches(|c| c == '[' || c == ']');
    if host.is_empty() {
        return Err(Refusal::BadAuthority);
    }
    let port: u16 = port.parse().map_err(|_| Refusal::BadAuthority)?;
    Ok(Target {
        host: host.to_ascii_lowercase(),
        port,
    })
}

/// Read the request line and drain the headers, leaving the stream positioned
/// at the client's first TLS byte.
///
/// Returns the reader as well: it may have buffered bytes past the header
/// block, and dropping it would drop the beginning of the handshake.
pub(super) async fn read_connect<S>(
    stream: S,
) -> Result<(Target, BufReader<S>), (Refusal, BufReader<S>)>
where
    S: tokio::io::AsyncRead + Unpin,
{
    let mut reader = BufReader::new(stream);
    let mut left = MAX_HEADER_BYTES;

    let line = match read_line_within(&mut reader, &mut left).await {
        Some(line) if !line.is_empty() => line,
        _ => return Err((Refusal::Unreadable, reader)),
    };
    let target = match parse_request_line(line.trim_end()) {
        Ok(t) => t,
        Err(e) => return Err((e, reader)),
    };

    // Drain to the blank line. A CONNECT has no body, so whatever follows the
    // headers belongs to the tunnel.
    loop {
        match read_line_within(&mut reader, &mut left).await {
            Some(header) if header.is_empty() => return Err((Refusal::Unreadable, reader)),
            Some(header) if header.trim().is_empty() => break,
            Some(_) => {}
            None => return Err((Refusal::Unreadable, reader)),
        }
    }

    Ok((target, reader))
}

/// One line, newline included, taken out of the `left` bytes the whole header
/// block may still use. `Some("")` is end of input; `None` is a read error, a
/// line that is not UTF-8, or one that does not end within the allowance.
///
/// `read_line` cannot be used for this: it has no limit, so checking the total
/// *after* it returns let a client that never sends a newline grow the buffer
/// without bound, on a listener that reads before it authenticates anything.
async fn read_line_within<S>(reader: &mut BufReader<S>, left: &mut usize) -> Option<String>
where
    S: tokio::io::AsyncRead + Unpin,
{
    let mut line = Vec::new();
    loop {
        let available = reader.fill_buf().await.ok()?;
        if available.is_empty() {
            break;
        }
        let (take, ended) = match available.iter().position(|byte| *byte == b'\n') {
            Some(at) => (at + 1, true),
            None => (available.len(), false),
        };
        if take > *left {
            return None;
        }
        *left -= take;
        line.extend_from_slice(&available[..take]);
        reader.consume(take);
        if ended {
            break;
        }
    }
    String::from_utf8(line).ok()
}

/// Tell the client its tunnel is open. Everything after this is its own bytes.
pub(super) async fn accept<S>(stream: &mut S) -> std::io::Result<()>
where
    S: tokio::io::AsyncWrite + Unpin,
{
    stream
        .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
        .await?;
    stream.flush().await
}

/// Answer a refusal, best effort: the client may already be gone.
pub(super) async fn refuse<S>(stream: &mut S, refusal: &Refusal)
where
    S: tokio::io::AsyncWrite + Unpin,
{
    let _ = stream.write_all(refusal.status_line().as_bytes()).await;
    let _ = stream.flush().await;
}

#[cfg(test)]
#[path = "connect_tests.rs"]
mod tests;

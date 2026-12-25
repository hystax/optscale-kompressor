//! Decoding a request body that arrived compressed, and putting it back.
//!
//! A proxy that reads bodies has to speak the encodings its clients use, and
//! the cost of not doing so is invisible: the body fails to parse, the request
//! is forwarded untouched, every health check stays green and nothing is ever
//! compressed. Measured against codex-cli 0.155.1, which sends
//! `content-encoding: zstd` on **every** request while still declaring
//! `content-type: application/json` — so the content type cannot be used to
//! tell an encoded body from a plain one, and a proxy that reads the body
//! without consulting the encoding compresses nothing at all for that client.
//!
//! # What is decoded, and what is refused
//!
//! An encoding this module does not know is not a failure and not a guess: it
//! is left alone, which lands the request on the same fail-open path it took
//! before. Multiple codings (`gzip, br`) are refused for the same reason —
//! unwrapping the outer layer would produce bytes that are still encoded, and
//! the honest answer is that we do not handle it.
//!
//! # Bombs
//!
//! Decompression is bounded by the same `max_body_bytes` that bounds the read.
//! Without that, a few kilobytes of zstd expands to as much memory as the
//! sender likes, which turns a compression proxy into a way to kill the host.
//! The bound is on the *decoded* size and the decoder is stopped at it rather
//! than asked how big the result will be, because the header that answers that
//! question is written by the sender.

use std::io::Read;

use bytes::Bytes;
use http::HeaderMap;

/// A content coding this proxy can read and write.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum BodyEncoding {
    /// Not encoded, or an encoding we leave alone.
    #[default]
    Identity,
    Zstd,
    Gzip,
    Deflate,
}

impl BodyEncoding {
    /// The coding named by `content-encoding`, or [`Identity`] for a header
    /// that is absent, empty, `identity`, or something we do not handle.
    ///
    /// [`Identity`]: BodyEncoding::Identity
    pub fn from_headers(headers: &HeaderMap) -> BodyEncoding {
        let Some(value) = headers
            .get(http::header::CONTENT_ENCODING)
            .and_then(|v| v.to_str().ok())
        else {
            return BodyEncoding::Identity;
        };
        let value = value.trim();
        // A list means layered codings. Unwrapping one layer leaves bytes that
        // are still encoded, so this declines rather than half-decoding.
        if value.contains(',') {
            return BodyEncoding::Identity;
        }
        match value.to_ascii_lowercase().as_str() {
            "zstd" => BodyEncoding::Zstd,
            "gzip" | "x-gzip" => BodyEncoding::Gzip,
            "deflate" => BodyEncoding::Deflate,
            _ => BodyEncoding::Identity,
        }
    }

    /// Whether this coding actually transforms the bytes.
    pub fn is_encoded(self) -> bool {
        self != BodyEncoding::Identity
    }

    /// The header value to send for this coding.
    pub fn header_value(self) -> Option<&'static str> {
        match self {
            BodyEncoding::Identity => None,
            BodyEncoding::Zstd => Some("zstd"),
            BodyEncoding::Gzip => Some("gzip"),
            BodyEncoding::Deflate => Some("deflate"),
        }
    }

    /// Decode `raw`, refusing to produce more than `limit` bytes.
    ///
    /// `None` means the body could not be decoded — truncated, corrupt, or
    /// over the limit — and the caller forwards what arrived instead.
    pub fn decode(self, raw: &[u8], limit: usize) -> Option<Bytes> {
        if !self.is_encoded() {
            return Some(Bytes::copy_from_slice(raw));
        }
        let reader: Box<dyn Read> = match self {
            BodyEncoding::Zstd => Box::new(zstd::stream::read::Decoder::new(raw).ok()?),
            // `Multi`: a gzip stream may be several members end to end, and
            // `GzDecoder` stops at the end of the first without an error —
            // the body comes back cut short, and the limit below is checked
            // against the part that was read.
            BodyEncoding::Gzip => Box::new(flate2::read::MultiGzDecoder::new(raw)),
            BodyEncoding::Deflate => Box::new(flate2::read::ZlibDecoder::new(raw)),
            BodyEncoding::Identity => unreachable!("handled above"),
        };
        // `limit + 1` so a body that lands exactly on the limit is accepted and
        // one byte over is refused, rather than the boundary being ambiguous.
        let mut out = Vec::new();
        let mut capped = reader.take(limit as u64 + 1);
        capped.read_to_end(&mut out).ok()?;
        if out.len() > limit {
            tracing::warn!(
                limit,
                "a compressed request body expanded past proxy.max_body_bytes"
            );
            return None;
        }
        Some(Bytes::from(out))
    }

    /// Re-encode `plain` in this coding.
    ///
    /// `None` means the encoder failed, and the caller has to decide what to
    /// send — there is no correct fallback here, because a body labelled with
    /// a coding it is not in is worse than either alternative.
    pub fn encode(self, plain: &[u8]) -> Option<Bytes> {
        match self {
            BodyEncoding::Identity => Some(Bytes::copy_from_slice(plain)),
            // Level 3 is the zstd default: this is on the request path, and
            // spending milliseconds to save bytes on a body whose point is to
            // carry fewer tokens is the wrong trade.
            BodyEncoding::Zstd => zstd::stream::encode_all(plain, 3).ok().map(Bytes::from),
            BodyEncoding::Gzip => {
                let mut e = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
                std::io::Write::write_all(&mut e, plain).ok()?;
                e.finish().ok().map(Bytes::from)
            }
            BodyEncoding::Deflate => {
                let mut e =
                    flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::fast());
                std::io::Write::write_all(&mut e, plain).ok()?;
                e.finish().ok().map(Bytes::from)
            }
        }
    }
}

#[cfg(test)]
#[path = "bodycodec_tests.rs"]
mod tests;

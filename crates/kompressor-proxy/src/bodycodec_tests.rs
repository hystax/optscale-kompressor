use super::*;

fn headers(value: &str) -> HeaderMap {
    let mut h = HeaderMap::new();
    if !value.is_empty() {
        h.insert(
            "content-encoding",
            http::HeaderValue::from_str(value).unwrap(),
        );
    }
    h
}

#[test]
fn the_codings_this_proxy_reads_are_recognised_whatever_their_case() {
    assert_eq!(
        BodyEncoding::from_headers(&headers("zstd")),
        BodyEncoding::Zstd
    );
    assert_eq!(
        BodyEncoding::from_headers(&headers("ZSTD")),
        BodyEncoding::Zstd
    );
    assert_eq!(
        BodyEncoding::from_headers(&headers(" gzip ")),
        BodyEncoding::Gzip
    );
    assert_eq!(
        BodyEncoding::from_headers(&headers("deflate")),
        BodyEncoding::Deflate
    );
}

#[test]
fn an_absent_or_identity_header_is_not_an_encoding() {
    assert_eq!(
        BodyEncoding::from_headers(&headers("")),
        BodyEncoding::Identity
    );
    assert_eq!(
        BodyEncoding::from_headers(&headers("identity")),
        BodyEncoding::Identity
    );
    assert!(!BodyEncoding::from_headers(&headers("")).is_encoded());
}

#[test]
fn a_coding_we_do_not_handle_is_left_alone_rather_than_guessed_at() {
    // Brotli is real and we do not read it. Claiming Identity here sends
    // the request down the fail-open path, which is the behaviour that
    // existed before this module and is the right one.
    assert_eq!(
        BodyEncoding::from_headers(&headers("br")),
        BodyEncoding::Identity
    );
    // Layered codings: unwrapping one leaves bytes that are still encoded.
    assert_eq!(
        BodyEncoding::from_headers(&headers("gzip, br")),
        BodyEncoding::Identity
    );
}

#[test]
fn every_coding_round_trips() {
    let plain = br#"{"model":"gpt-5.5","input":[{"role":"user","content":"hello"}]}"#;
    for coding in [
        BodyEncoding::Zstd,
        BodyEncoding::Gzip,
        BodyEncoding::Deflate,
        BodyEncoding::Identity,
    ] {
        let encoded = coding.encode(plain).expect("encodes");
        let decoded = coding.decode(&encoded, 1 << 20).expect("decodes");
        assert_eq!(&decoded[..], &plain[..], "{coding:?} did not round-trip");
    }
}

/// RFC 1952 lets a gzip stream be several members end to end, and a client
/// that compresses in chunks sends exactly that. Read to the first
/// member's end, the body is cut short without an error: JSON that spans
/// members does not parse and is forwarded uncompressed, and a first
/// member that happens to be whole JSON would be rewritten and sent on
/// without the rest.
#[test]
fn gzip_reads_all_members_and_checks_the_combined_limit() {
    let mut encoded = BodyEncoding::Gzip.encode(b"first").unwrap().to_vec();
    encoded.extend_from_slice(&BodyEncoding::Gzip.encode(b"second").unwrap());
    assert_eq!(
        BodyEncoding::Gzip.decode(&encoded, 11).unwrap(),
        "firstsecond"
    );
    // The limit is on what all the members decode to, not on each.
    assert!(BodyEncoding::Gzip.decode(&encoded, 10).is_none());
    // A second member cut short is a body that did not arrive whole.
    let mut truncated = encoded.clone();
    truncated.pop();
    assert!(BodyEncoding::Gzip.decode(&truncated, 100).is_none());
    // And bytes after the last member that are no member at all are not
    // dropped on the floor: the body is forwarded as it came instead.
    encoded.extend_from_slice(b"not gzip");
    assert!(BodyEncoding::Gzip.decode(&encoded, 100).is_none());
}

/// The same holds for zstd, which is what codex sends: frames end to end
/// are one body.
#[test]
fn zstd_reads_all_frames_and_checks_the_combined_limit() {
    let mut encoded = BodyEncoding::Zstd.encode(b"first").unwrap().to_vec();
    encoded.extend_from_slice(&BodyEncoding::Zstd.encode(b"second").unwrap());
    assert_eq!(
        BodyEncoding::Zstd.decode(&encoded, 11).unwrap(),
        "firstsecond"
    );
    assert!(BodyEncoding::Zstd.decode(&encoded, 10).is_none());
}

#[test]
fn a_body_that_expands_past_the_limit_is_refused() {
    // The reason the limit is on the decoded size: this is 10 MB of zeroes
    // in a few hundred bytes, and a proxy that trusts the sender's idea of
    // how big a body is has handed them the host's memory.
    let bomb = zstd::stream::encode_all(&vec![0u8; 10 << 20][..], 3).unwrap();
    assert!(bomb.len() < 4096, "the point is that the input is small");
    assert!(BodyEncoding::Zstd.decode(&bomb, 1 << 20).is_none());
    // The same bytes are fine under a limit that permits them.
    assert!(BodyEncoding::Zstd.decode(&bomb, 32 << 20).is_some());
}

#[test]
fn a_body_exactly_on_the_limit_is_accepted() {
    let plain = vec![b'x'; 1000];
    let encoded = BodyEncoding::Zstd.encode(&plain).unwrap();
    assert!(BodyEncoding::Zstd.decode(&encoded, 1000).is_some());
    assert!(BodyEncoding::Zstd.decode(&encoded, 999).is_none());
}

#[test]
fn a_corrupt_body_is_a_decline_not_a_panic() {
    assert!(
        BodyEncoding::Zstd
            .decode(b"not zstd at all", 1 << 20)
            .is_none()
    );
    assert!(
        BodyEncoding::Gzip
            .decode(b"not gzip at all", 1 << 20)
            .is_none()
    );
}

#[test]
fn what_codex_sends_is_read_as_zstd() {
    // The measured shape: zstd body, JSON content type. Reading the content
    // type alone says "plain JSON" and produces an unparseable body.
    let mut h = HeaderMap::new();
    h.insert(
        "content-type",
        http::HeaderValue::from_static("application/json"),
    );
    h.insert("content-encoding", http::HeaderValue::from_static("zstd"));
    assert_eq!(BodyEncoding::from_headers(&h), BodyEncoding::Zstd);
}

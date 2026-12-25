use super::*;

#[test]
fn the_signature_matches_the_one_aws_publishes() {
    // "Example 1: GET Object" from the Signature Version 4 documentation.
    let headers = [
        (
            "host".to_string(),
            "examplebucket.s3.amazonaws.com".to_string(),
        ),
        ("range".to_string(), "bytes=0-9".to_string()),
        ("x-amz-content-sha256".to_string(), empty_hash().to_string()),
        ("x-amz-date".to_string(), "20130524T000000Z".to_string()),
    ];
    let header = sign(
        "GET",
        "/test.txt",
        "",
        &headers,
        empty_hash(),
        &Credentials {
            access_key_id: "AKIAIOSFODNN7EXAMPLE",
            secret_access_key: "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY",
            region: "us-east-1",
        },
        "20130524T000000Z",
    );
    assert_eq!(
        header,
        concat!(
            "AWS4-HMAC-SHA256 Credential=AKIAIOSFODNN7EXAMPLE/20130524/us-east-1/s3/aws4_request, ",
            "SignedHeaders=host;range;x-amz-content-sha256;x-amz-date, ",
            "Signature=f0e8bdb87c964420e857bd35b5d6ed310bd44f0170aba48dd91039c6036bdb41"
        )
    );
}

#[test]
fn keys_are_encoded_the_way_the_signature_wants() {
    assert_eq!(encode("a b/c+d~e", true), "a%20b/c%2Bd~e");
    assert_eq!(encode("a/b", false), "a%2Fb");
}

#[test]
fn a_listing_is_read_for_archives_and_nothing_else() {
    let xml = "<ListBucketResult><IsTruncated>false</IsTruncated>\
            <Contents><Key>kompressor/kompressor-backup-20261120-071530.tar.gz</Key><Size>42</Size></Contents>\
            <Contents><Key>kompressor/kompressor-backup-20261120-071530.tar.gz.sha256</Key><Size>90</Size></Contents>\
            <Contents><Key>kompressor/notes.txt</Key><Size>1</Size></Contents>\
            </ListBucketResult>";
    let found: Vec<_> = blocks(xml, "Contents")
        .filter_map(|entry| {
            let key = unescape(tag(entry, "Key")?);
            let name = key.strip_prefix("kompressor/")?;
            backup::archive_time(name)?;
            Some(name.to_string())
        })
        .collect();
    assert_eq!(found, vec!["kompressor-backup-20261120-071530.tar.gz"]);
}

#[test]
fn the_prefix_is_kept_to_a_folder_whatever_it_was_written_as() {
    let client = |prefix: &str| {
        let mut config = S3Config {
            enabled: true,
            bucket: "b".into(),
            access_key_id: "k".into(),
            secret_access_key: "s".into(),
            ..S3Config::default()
        };
        config.prefix = prefix.into();
        S3::new(&config).expect("valid")
    };
    assert_eq!(client("").prefix(), "");
    assert_eq!(client("/").prefix(), "");
    assert_eq!(client("backups").prefix(), "backups/");
    assert_eq!(client("/a/b/").prefix(), "a/b/");
    assert_eq!(client("x").destination("n"), "s3://b/x/n");
}

#[test]
fn settings_that_cannot_work_are_named() {
    let mut config = S3Config::default();
    assert!(config.problem().expect("no bucket").contains("bucket"));
    config.bucket = "b".into();
    assert!(config.problem().expect("no keys").contains("access_key_id"));
    config.access_key_id = "k".into();
    config.secret_access_key = "s".into();
    assert_eq!(config.problem(), None);
    config.endpoint = "ftp://x".into();
    assert!(config.problem().expect("scheme").contains("endpoint"));
    assert!(
        !format!("{:?}", config).contains("\"s\""),
        "secret in Debug"
    );
}

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::sync::{Arc, Mutex};

/// What the fake store holds, and every request it saw.
#[derive(Default)]
struct Store {
    objects: HashMap<String, Vec<u8>>,
    uploads: HashMap<String, Vec<(u32, Vec<u8>)>>,
    seen: Vec<String>,
    /// Refuse every request with this status, when set.
    refuse: Option<u16>,
    completion_error: bool,
    listing: Option<String>,
}

/// A store that speaks enough S3 to be uploaded to: it checks each
/// request is signed and that its payload is the one signed for.
fn fake_store() -> (String, Arc<Mutex<Store>>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("a port");
    let url = format!("http://{}", listener.local_addr().expect("addr"));
    let store = Arc::new(Mutex::new(Store::default()));
    let shared = store.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let store = shared.clone();
            std::thread::spawn(move || serve(stream, store));
        }
    });
    (url, store)
}

fn serve(stream: std::net::TcpStream, store: Arc<Mutex<Store>>) {
    let mut reader = BufReader::new(stream.try_clone().expect("clone"));
    let mut out = stream;
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).unwrap_or(0) == 0 {
            return;
        }
        let mut parts = line.split_whitespace();
        let (method, target) = (
            parts.next().unwrap_or("").to_string(),
            parts.next().unwrap_or("").to_string(),
        );
        let mut headers = HashMap::new();
        loop {
            let mut header = String::new();
            reader.read_line(&mut header).expect("header");
            let header = header.trim_end().to_string();
            if header.is_empty() {
                break;
            }
            if let Some((name, value)) = header.split_once(':') {
                headers.insert(name.to_ascii_lowercase(), value.trim().to_string());
            }
        }
        let length: usize = headers
            .get("content-length")
            .and_then(|v| v.parse().ok())
            .unwrap_or(0);
        let mut body = vec![0u8; length];
        reader.read_exact(&mut body).expect("body");
        let (path, query) = target.split_once('?').unwrap_or((&target, ""));
        let query: HashMap<&str, &str> = query
            .split('&')
            .filter(|pair| !pair.is_empty())
            .map(|pair| pair.split_once('=').unwrap_or((pair, "")))
            .collect();
        let mut store = store.lock().expect("lock");
        store.seen.push(format!("{method} {target}"));
        let signed = headers
            .get("authorization")
            .is_some_and(|a| a.starts_with("AWS4-HMAC-SHA256 Credential=AK/"))
            && headers.get("x-amz-content-sha256") == Some(&sha256_hex(&body));
        let (status, reply, extra): (u16, String, String) = if !signed {
            (
                403,
                "<Error><Code>SignatureDoesNotMatch</Code><Message>bad</Message></Error>".into(),
                String::new(),
            )
        } else if let Some(code) = store.refuse {
            (
                code,
                "<Error><Code>AccessDenied</Code><Message>no</Message></Error>".into(),
                String::new(),
            )
        } else {
            let key = path.trim_start_matches("/bucket/").to_string();
            match (
                method.as_str(),
                query.contains_key("uploads"),
                query.get("uploadId"),
                query.get("partNumber"),
            ) {
                ("PUT" | "POST", _, _, _)
                    if headers.get("if-none-match").is_some_and(|v| v == "*")
                        && store.objects.contains_key(&key) =>
                {
                    (412, String::new(), String::new())
                }
                ("POST", true, _, _) => {
                    store.uploads.insert("u1".into(), Vec::new());
                    (200, "<InitiateMultipartUploadResult><UploadId>u1</UploadId></InitiateMultipartUploadResult>".into(), String::new())
                }
                ("PUT", _, Some(_), Some(number)) => {
                    let number: u32 = number.parse().expect("number");
                    store
                        .uploads
                        .get_mut("u1")
                        .expect("started")
                        .push((number, body));
                    (200, String::new(), format!("ETag: \"etag{number}\"\r\n"))
                }
                ("POST", _, Some(_), _) if store.completion_error => (
                    200,
                    r#"<Error xmlns="s3"><Code>InvalidPart</Code></Error>"#.into(),
                    String::new(),
                ),
                ("POST", _, Some(_), _) => {
                    let mut parts = store.uploads.remove("u1").expect("started");
                    parts.sort();
                    let whole: Vec<u8> = parts.into_iter().flat_map(|(_, bytes)| bytes).collect();
                    store.objects.insert(key, whole);
                    (
                        200,
                        "<CompleteMultipartUploadResult/>".into(),
                        String::new(),
                    )
                }
                ("DELETE", _, Some(_), _) => {
                    store.uploads.remove("u1");
                    (204, String::new(), String::new())
                }
                ("PUT", ..) => {
                    store.objects.insert(key, body);
                    (200, String::new(), String::new())
                }
                ("DELETE", ..) => {
                    store.objects.remove(&key);
                    (204, String::new(), String::new())
                }
                ("GET", ..) if !query.contains_key("list-type") => {
                    let data = store.objects.get(&key).unwrap();
                    (200, String::from_utf8(data.clone()).unwrap(), String::new())
                }
                ("GET", ..) if store.listing.is_some() => {
                    (200, store.listing.clone().unwrap(), String::new())
                }
                ("GET", ..) => {
                    let prefix = query
                        .get("prefix")
                        .copied()
                        .unwrap_or("")
                        .replace("%2F", "/");
                    let mut keys: Vec<_> = store.objects.iter().collect();
                    keys.sort();
                    let items: String = keys
                        .into_iter()
                        .filter(|(k, _)| k.starts_with(prefix.as_str()))
                        .map(|(k, v)| {
                            format!(
                                "<Contents><Key>{k}</Key><Size>{}</Size></Contents>",
                                v.len()
                            )
                        })
                        .collect();
                    (
                        200,
                        format!(
                            "<ListBucketResult><IsTruncated>false</IsTruncated>{items}</ListBucketResult>"
                        ),
                        String::new(),
                    )
                }
                _ => (400, String::new(), String::new()),
            }
        };
        let _ = write!(
            out,
            "HTTP/1.1 {status} X\r\n{extra}Content-Length: {}\r\n\r\n{reply}",
            reply.len()
        );
    }
}

fn configured(endpoint: &str, keep: u32) -> Config {
    let mut config = Config::default();
    config.maintenance.s3 = S3Config {
        enabled: true,
        endpoint: endpoint.to_string(),
        bucket: "bucket".into(),
        prefix: "kompressor".into(),
        access_key_id: "AK".into(),
        secret_access_key: "SK".into(),
        keep,
        ..S3Config::default()
    };
    config
}

#[test]
fn an_archive_goes_up_with_its_checksum_and_the_old_ones_are_pruned() {
    let (url, store) = fake_store();
    let config = configured(&url, 2);
    let dir = tempfile::tempdir().expect("dir");
    for (index, ms) in [1_000_000_000_000_i64, 1_000_000_100_000, 1_000_000_200_000]
        .into_iter()
        .enumerate()
    {
        let name = backup::archive_name(ms);
        let path = dir.path().join(&name);
        std::fs::write(&path, format!("archive {index}")).expect("write");
        let done = upload_archive(&config, &path, &name).expect("uploaded");
        assert_eq!(done.bytes, format!("archive {index}").len() as u64);
        assert_eq!(done.destination, format!("s3://bucket/kompressor/{name}"));
    }
    let kept = S3::new(&config.maintenance.s3)
        .expect("client")
        .list()
        .expect("list");
    assert_eq!(kept.len(), 2, "keep = 2: {kept:?}");
    let held = store.lock().expect("lock");
    assert!(
        held.objects
            .keys()
            .all(|k| k.starts_with("kompressor/kompressor-backup-"))
    );
    assert_eq!(held.objects.len(), 4, "two archives and their checksums");
    let newest = backup::archive_name(1_000_000_200_000);
    let sum = held.objects[&format!("kompressor/{newest}.sha256")].clone();
    assert_eq!(
        String::from_utf8(sum).expect("text"),
        format!("{}  {newest}\n", sha256_hex(b"archive 2"))
    );
}

#[test]
fn an_incomplete_listing_never_authorizes_a_replacement() {
    let (url, store) = fake_store();
    let mut config = configured(&url, 1);
    let dir = tempfile::tempdir().unwrap();
    config.maintenance.backup_dir = dir.path().to_owned();
    let name = backup::archive_name(1_000_000_000_000);
    std::fs::write(dir.path().join(&name), b"local").unwrap();
    for listing in [
        "<ListBucketResult><IsTruncated>false</IsTruncated>",
        "<ListBucketResult><IsTruncated>false</IsTruncated><Contents><Key>kompressor/a</Key></Contents></ListBucketResult>",
        "<ListBucketResult><IsTruncated>true</IsTruncated></ListBucketResult>",
    ] {
        store.lock().unwrap().listing = Some(listing.into());
        assert!(sync_newest(&config).is_err());
    }
    assert!(
        store
            .lock()
            .unwrap()
            .seen
            .iter()
            .all(|request| request.starts_with("GET "))
    );
}

#[test]
fn an_incomplete_upload_does_not_displace_a_verified_archive() {
    let (url, store) = fake_store();
    let config = configured(&url, 2);
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("archive");
    std::fs::write(&path, b"good").unwrap();
    let first = backup::archive_name(1_000_000_000_000);
    let partial = backup::archive_name(1_000_000_001_000);
    let last = backup::archive_name(1_000_000_002_000);
    upload_archive(&config, &path, &first).unwrap();
    store
        .lock()
        .unwrap()
        .objects
        .insert(format!("kompressor/{partial}"), b"partial".to_vec());
    let uploaded = upload_archive(&config, &path, &last).unwrap();
    assert!(uploaded.removed.is_empty());
    assert_eq!(store.lock().unwrap().objects.len(), 5);
}

#[test]
fn concurrent_uploads_cannot_replace_an_archive() {
    let (url, store) = fake_store();
    let mut client = S3::new(&configured(&url, 0).maintenance.s3).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let name = backup::archive_name(1_000_000_000_000);
    let path = dir.path().join(&name);
    let key = format!("kompressor/{name}");
    store
        .lock()
        .unwrap()
        .objects
        .insert(key.clone(), b"first".to_vec());
    std::fs::write(&path, b"later").unwrap();
    for limit in [10, 1] {
        client.single_max = limit;
        let error = client
            .put_file(&path, &name, &sha256_hex(b"later"))
            .unwrap_err();
        assert!(error.to_string().contains("412"));
        assert_eq!(store.lock().unwrap().objects[&key], b"first");
        assert!(store.lock().unwrap().uploads.is_empty());
    }
}

#[test]
fn a_damaged_archive_is_never_uploaded_as_a_new_backup() {
    let (url, store) = fake_store();
    let dir = tempfile::tempdir().unwrap();
    let name = backup::archive_name(1_000_000_000_000);
    let path = dir.path().join(&name);
    std::fs::write(&path, b"good").unwrap();
    backup::write_checksum(&path).unwrap();
    std::fs::write(&path, b"oops").unwrap();
    let error = upload_archive(&configured(&url, 1), &path, &name).unwrap_err();
    assert!(error.to_string().contains("local checksum"));
    std::fs::write(backup::checksum_path(&path), b"partial").unwrap();
    assert!(upload_archive(&configured(&url, 1), &path, &name).is_err());
    assert!(store.lock().unwrap().seen.is_empty());
}

#[test]
fn a_large_archive_is_sent_in_parts_and_comes_back_whole() {
    let (url, store) = fake_store();
    let config = configured(&url, 0);
    let mut client = S3::new(&config.maintenance.s3).expect("client");
    client.single_max = 10;
    client.part_size = 7;
    let dir = tempfile::tempdir().expect("dir");
    let path = dir.path().join("big");
    let content: Vec<u8> = (0..100u8).collect();
    std::fs::write(&path, &content).expect("write");
    let name = backup::archive_name(1_000_000_000_000);
    let sent = client
        .put_file(&path, &name, &sha256_hex(&content))
        .expect("sent");
    assert_eq!(sent, 100);
    assert_eq!(
        store.lock().expect("lock").objects[&format!("kompressor/{name}")],
        content
    );
}

#[test]
fn multipart_completion_needs_a_success_body_even_on_http_200() {
    let (url, store) = fake_store();
    store.lock().unwrap().completion_error = true;
    let mut client = S3::new(&configured(&url, 0).maintenance.s3).unwrap();
    client.single_max = 1;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("archive");
    std::fs::write(&path, b"test").unwrap();
    let error = client
        .put_file(&path, "archive", &sha256_hex(b"test"))
        .unwrap_err();
    assert!(error.to_string().contains("InvalidPart"));
    assert!(store.lock().unwrap().uploads.is_empty());
}

#[test]
fn a_refusal_is_reported_with_the_stores_reason_and_no_key() {
    let (url, store) = fake_store();
    store.lock().expect("lock").refuse = Some(403);
    let config = configured(&url, 0);
    let error = S3::new(&config.maintenance.s3)
        .expect("client")
        .probe()
        .expect_err("refused")
        .to_string();
    assert!(
        error.contains("403") && error.contains("AccessDenied: no"),
        "{error}"
    );
    assert!(!error.contains("SK"), "{error}");
}

#[test]
fn the_newest_local_archive_is_uploaded_once() {
    let (url, store) = fake_store();
    let dir = tempfile::tempdir().expect("dir");
    let mut config = configured(&url, 0);
    config.maintenance.backup_dir = dir.path().to_path_buf();
    assert!(sync_newest(&config).expect("nothing to do").is_none());
    let name = backup::archive_name(1_000_000_000_000);
    std::fs::write(dir.path().join(&name), b"one").expect("write");
    let (synced, uploaded) = sync_newest(&config).expect("synced").expect("one");
    assert_eq!(synced, name);
    assert!(uploaded.is_some());
    let (_, again) = sync_newest(&config).expect("synced").expect("one");
    assert!(again.is_none(), "already in the bucket");
    let puts = store
        .lock()
        .expect("lock")
        .seen
        .iter()
        .filter(|r| r.starts_with("PUT"))
        .count();
    assert_eq!(puts, 2, "the archive and its checksum, once");

    let checksum = format!("kompressor/{name}.sha256");
    std::fs::write(dir.path().join(&name), b"two").unwrap();
    assert!(
        sync_newest(&config)
            .unwrap_err()
            .to_string()
            .contains("different checksum")
    );
    store.lock().unwrap().objects.remove(&checksum);
    assert!(
        sync_newest(&config)
            .unwrap_err()
            .to_string()
            .contains("different contents")
    );
    assert_eq!(
        store.lock().unwrap().objects[&format!("kompressor/{name}")],
        b"one"
    );
    assert!(!store.lock().unwrap().objects.contains_key(&checksum));
    std::fs::write(dir.path().join(&name), b"one").unwrap();
    let (_, repaired) = sync_newest(&config).unwrap().unwrap();
    assert!(repaired.is_some());
    assert!(store.lock().unwrap().objects.contains_key(&checksum));

    // One a wrong clock dated far ahead does not stand in for the newest.
    let ahead = backup::archive_name(4_000_000_000_000);
    std::fs::write(dir.path().join(&ahead), b"ahead").expect("write");
    let (still, _) = sync_newest(&config).expect("synced").expect("one");
    assert_eq!(still, name);

    std::fs::write(dir.path().join(&name), b"different").unwrap();
    assert!(
        sync_newest(&config)
            .unwrap_err()
            .to_string()
            .contains("different size")
    );
    assert_eq!(
        store.lock().unwrap().objects[&format!("kompressor/{name}")],
        b"one"
    );
}

//! An off-site copy of the backup archives, on S3-compatible object storage.
//!
//! A backup on the disk it backs up survives a bad migration, not a dead
//! disk. With `[maintenance.s3]` on, every scheduled archive is also written
//! to a bucket — AWS S3, MinIO, Cloudflare R2, Backblaze B2, Wasabi, Ceph —
//! together with its `.sha256`, so a copy fetched with any S3 client is
//! checked with `sha256sum -c` and restored with `kompressor restore`.
//!
//! # What this speaks
//!
//! S3 REST calls signed with Signature Version 4: `PutObject`
//! (an archive up to [`SINGLE_PUT_MAX`] goes in one, streamed from the file),
//! the multipart calls for a larger one, `ListObjectsV2`, `DeleteObject` and
//! `GetObject` when checking an existing upload or repairing its checksum.
//! There is no SDK behind it: the request is built and signed here, over the
//! HTTP client and the SHA-256 the crate already has, so a self-hosted store's
//! quirks are one place to read.
//!
//! Every request carries the real SHA-256 of its payload, not
//! `UNSIGNED-PAYLOAD`: the store checks the archive it received is the one
//! that was read, and a plain-HTTP MinIO accepts it as readily as AWS.
//!
//! # Safety
//!
//! Only names [`backup::archive_name`] writes (and their `.sha256`) are ever
//! deleted, and only under the configured prefix, so pointing this at a
//! bucket that holds other things cannot cost any of them. A failed upload
//! costs nothing already stored: the remote copies past `keep` are removed
//! only after the new one is in place.
//!
//! Everything here blocks, like the rest of [`backup`]: call it from
//! `spawn_blocking`.

use std::fs::File;
use std::path::Path;
use std::time::Duration;

use reqwest::Method;
use reqwest::blocking::{Body, Client};
use ring::{digest, hmac};
use serde::{Deserialize, Serialize};

use crate::backup;
use crate::config::{Config, S3Config};
use crate::error::CoreError;

/// The largest archive sent as one `PutObject`. Above this it goes in parts:
/// S3 takes 5 GiB in one, and a part is held in memory.
pub const SINGLE_PUT_MAX: u64 = 1 << 30;

/// The size of one part of a multipart upload. At 128 MiB the 10,000 parts S3
/// allows reach well past a terabyte.
pub const PART_SIZE: u64 = 128 << 20;

/// How long a call that moves no archive may take.
const CALL_TIMEOUT: Duration = Duration::from_secs(60);

/// How long one that does may take: an archive over a slow link.
const UPLOAD_TIMEOUT: Duration = Duration::from_secs(3_600);

/// An archive in the bucket.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Remote {
    pub name: String,
    pub bytes: u64,
    /// When it was taken, from its name, as [`backup::Archive`] has it.
    pub created_at_ms: i64,
}

/// What an upload did.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Uploaded {
    pub name: String,
    pub bytes: u64,
    /// `s3://bucket/prefix/name`.
    pub destination: String,
    /// Older archives removed from the bucket to keep `keep`.
    pub removed: Vec<String>,
}

/// A client for the bucket `config` names.
pub struct S3 {
    config: S3Config,
    http: Client,
    single_max: u64,
    part_size: u64,
}

impl S3 {
    pub fn new(config: &S3Config) -> Result<S3, CoreError> {
        if let Some(problem) = config.problem() {
            return Err(CoreError::BadRequest(problem));
        }
        let http = Client::builder()
            .user_agent(concat!("kompressor/", env!("CARGO_PKG_VERSION")))
            .connect_timeout(Duration::from_secs(15))
            .build()
            .map_err(|error| CoreError::ObjectStore(format!("http client: {error}")))?;
        Ok(S3 {
            config: config.clone(),
            http,
            single_max: SINGLE_PUT_MAX,
            part_size: PART_SIZE,
        })
    }

    /// Where an object called `name` is, for people: `s3://bucket/prefix/name`.
    pub fn destination(&self, name: &str) -> String {
        format!("s3://{}/{}{}", self.config.bucket, self.prefix(), name)
    }

    /// The key prefix, `""` or ending in a slash.
    fn prefix(&self) -> String {
        let trimmed = self.config.prefix.trim().trim_matches('/');
        if trimmed.is_empty() {
            String::new()
        } else {
            format!("{trimmed}/")
        }
    }

    fn key(&self, name: &str) -> String {
        format!("{}{}", self.prefix(), name)
    }

    /// Check the bucket can be listed and written to: list it, then write
    /// and remove a small object. Returns how long it took.
    pub fn probe(&self) -> Result<Duration, CoreError> {
        let started = std::time::Instant::now();
        self.list_page(None, 1, &mut |_, _| {})?;
        let name = ".kompressor-probe";
        self.put_bytes(name, b"kompressor can write here\n")?;
        // A key that may write and not delete is a configuration `keep`
        // would trip over, but not one that stops backups.
        if let Err(error) = self.delete(name) {
            tracing::warn!(%error, "the probe object was written but could not be removed");
        }
        Ok(started.elapsed())
    }

    /// The archives in the bucket under the prefix, newest first.
    pub fn list(&self) -> Result<Vec<Remote>, CoreError> {
        self.archives(false)
    }

    fn archives(&self, complete_only: bool) -> Result<Vec<Remote>, CoreError> {
        let mut found = Vec::new();
        let mut checksums = std::collections::HashSet::new();
        self.visit_objects(|name, bytes| {
            if complete_only
                && let Some(archive) = name.strip_suffix(".sha256")
                && backup::archive_time(archive).is_some()
                && bytes == checksum_size(archive)
            {
                checksums.insert(archive.to_string());
            }
            if let Some(created_at_ms) = backup::archive_time(name) {
                found.push(Remote {
                    name: name.to_string(),
                    bytes,
                    created_at_ms,
                });
            }
        })?;
        // A failed upload must not cost a previous good backup its slot.
        if complete_only {
            found.retain(|archive| archive.bytes > 0 && checksums.contains(&archive.name));
        }
        found.sort_by_key(|remote| std::cmp::Reverse(remote.created_at_ms));
        Ok(found)
    }

    fn visit_objects(&self, mut visit: impl FnMut(&str, u64)) -> Result<(), CoreError> {
        let mut token = None;
        while let Some(next) = self.list_page(token.as_deref(), 1_000, &mut visit)? {
            token = Some(next);
        }
        Ok(())
    }

    fn list_page(
        &self,
        token: Option<&str>,
        max: u32,
        visit: &mut impl FnMut(&str, u64),
    ) -> Result<Option<String>, CoreError> {
        let mut query = vec![
            ("list-type".to_string(), "2".to_string()),
            ("max-keys".to_string(), max.to_string()),
            ("prefix".to_string(), self.prefix()),
        ];
        if let Some(token) = token {
            query.push(("continuation-token".to_string(), token.to_string()));
        }
        let body = self
            .call(Method::GET, None, &query, empty_hash(), None, CALL_TIMEOUT)?
            .text()
            .map_err(|error| CoreError::ObjectStore(format!("listing: {error}")))?;
        // A partial listing is not evidence that an object is absent.
        if !body.trim_end().ends_with("</ListBucketResult>") {
            return Err(CoreError::ObjectStore("incomplete bucket listing".into()));
        }
        let prefix = self.prefix();
        for entry in blocks(&body, "Contents") {
            let invalid = || CoreError::ObjectStore("invalid bucket listing entry".into());
            let key = unescape(tag(entry, "Key").ok_or_else(invalid)?);
            let name = key.strip_prefix(&prefix).ok_or_else(invalid)?;
            let bytes = tag(entry, "Size")
                .and_then(|s| s.trim().parse().ok())
                .ok_or_else(invalid)?;
            visit(name, bytes);
        }
        match tag(&body, "IsTruncated").map(str::trim) {
            Some("false") => Ok(None),
            Some("true") => tag(&body, "NextContinuationToken")
                .map(unescape)
                .filter(|next| !next.is_empty() && Some(next.as_str()) != token)
                .map(Some)
                .ok_or_else(|| CoreError::ObjectStore("invalid bucket continuation token".into())),
            _ => Err(CoreError::ObjectStore("incomplete bucket listing".into())),
        }
    }

    pub fn delete(&self, name: &str) -> Result<(), CoreError> {
        self.call(
            Method::DELETE,
            Some(&self.key(name)),
            &[],
            empty_hash(),
            None,
            CALL_TIMEOUT,
        )
        .map(drop)
    }

    pub fn put_bytes(&self, name: &str, bytes: &[u8]) -> Result<(), CoreError> {
        self.call(
            Method::PUT,
            Some(&self.key(name)),
            &[],
            &sha256_hex(bytes),
            Some(Body::from(bytes.to_vec())),
            CALL_TIMEOUT,
        )
        .map(drop)
    }

    /// Write the file at `path` as the object `name`; whole when it is small
    /// enough, in parts when it is not. `sha256` is the file's digest, which
    /// the single request signs.
    pub fn put_file(&self, path: &Path, name: &str, sha256: &str) -> Result<u64, CoreError> {
        let file = File::open(path)?;
        let bytes = file.metadata()?.len();
        if bytes <= self.single_max {
            self.call(
                Method::PUT,
                Some(&self.key(name)),
                &[],
                sha256,
                Some(Body::sized(file, bytes)),
                UPLOAD_TIMEOUT,
            )?;
        } else {
            self.put_parts(file, bytes, name)?;
        }
        Ok(bytes)
    }

    /// A multipart upload, aborted if any part fails so the store is not left
    /// holding (and billing) the pieces.
    fn put_parts(&self, mut file: File, bytes: u64, name: &str) -> Result<(), CoreError> {
        let key = self.key(name);
        let started = self
            .call(
                Method::POST,
                Some(&key),
                &[("uploads".to_string(), String::new())],
                empty_hash(),
                None,
                CALL_TIMEOUT,
            )?
            .text()
            .map_err(|error| CoreError::ObjectStore(format!("multipart start: {error}")))?;
        let id = tag(&started, "UploadId")
            .map(unescape)
            .filter(|id| !id.is_empty())
            .ok_or_else(|| {
                CoreError::ObjectStore("the store did not return an upload id".to_string())
            })?;
        let uploaded = self.send_parts(&mut file, bytes, &key, &id);
        if uploaded.is_err() {
            let _ = self.call(
                Method::DELETE,
                Some(&key),
                &[("uploadId".to_string(), id.clone())],
                empty_hash(),
                None,
                CALL_TIMEOUT,
            );
        }
        uploaded
    }

    fn send_parts(
        &self,
        file: &mut File,
        bytes: u64,
        key: &str,
        id: &str,
    ) -> Result<(), CoreError> {
        use std::io::Read;
        let mut etags = Vec::new();
        let mut left = bytes;
        while left > 0 {
            let size = left.min(self.part_size);
            let mut part = vec![0u8; size as usize];
            file.read_exact(&mut part)?;
            let number = etags.len() + 1;
            let response = self.call(
                Method::PUT,
                Some(key),
                &[
                    ("partNumber".to_string(), number.to_string()),
                    ("uploadId".to_string(), id.to_string()),
                ],
                &sha256_hex(&part),
                Some(Body::from(part)),
                UPLOAD_TIMEOUT,
            )?;
            let etag = response
                .headers()
                .get("etag")
                .and_then(|value| value.to_str().ok())
                .map(str::to_string)
                .ok_or_else(|| {
                    CoreError::ObjectStore(format!("part {number} came back without an ETag"))
                })?;
            etags.push(etag);
            left -= size;
        }
        let mut manifest = String::from("<CompleteMultipartUpload>");
        for (index, etag) in etags.iter().enumerate() {
            manifest.push_str(&format!(
                "<Part><PartNumber>{}</PartNumber><ETag>{}</ETag></Part>",
                index + 1,
                escape(etag)
            ));
        }
        manifest.push_str("</CompleteMultipartUpload>");
        let done = self
            .call(
                Method::POST,
                Some(key),
                &[("uploadId".to_string(), id.to_string())],
                &sha256_hex(manifest.as_bytes()),
                Some(Body::from(manifest)),
                CALL_TIMEOUT,
            )?
            .text()
            .map_err(|error| CoreError::ObjectStore(format!("multipart completion: {error}")))?;
        // A 200 can precede an error or an interrupted response. Only a
        // complete result permits writing the checksum and pruning backups.
        let result = done.trim_end();
        let complete = result
            .split_once("<CompleteMultipartUploadResult")
            .is_some_and(|(_, rest)| {
                rest.split_once('>').is_some_and(|(attributes, tail)| {
                    (attributes.ends_with('/') && tail.is_empty())
                        || tail.ends_with("</CompleteMultipartUploadResult>")
                })
            });
        if !complete || result.contains("<Error") {
            return Err(CoreError::ObjectStore(format!(
                "completing the upload: {}",
                describe_error(&done)
            )));
        }
        Ok(())
    }

    /// Where a request goes: the URL, the host it is signed for, and the
    /// canonical path.
    fn target(&self, key: Option<&str>) -> Result<(String, String, String), CoreError> {
        let base = if self.config.endpoint.trim().is_empty() {
            format!("https://s3.{}.amazonaws.com", self.config.region.trim())
        } else {
            self.config.endpoint.trim().to_string()
        };
        let url = url::Url::parse(&base)
            .map_err(|error| CoreError::ObjectStore(format!("endpoint: {error}")))?;
        let host = url
            .host_str()
            .ok_or_else(|| CoreError::ObjectStore("the endpoint has no host".to_string()))?;
        let mut authority = host.to_string();
        if let Some(port) = url.port() {
            authority = format!("{authority}:{port}");
        }
        let base_path = url.path().trim_end_matches('/');
        let bucket = self.config.bucket.trim();
        let (authority, path) = if self.config.path_style {
            (
                authority,
                format!(
                    "{base_path}/{bucket}{}",
                    key.map_or(String::new(), |k| format!("/{k}"))
                ),
            )
        } else {
            (
                format!("{bucket}.{authority}"),
                format!("{base_path}/{}", key.unwrap_or("")),
            )
        };
        let path = encode(&path, true);
        Ok((format!("{}://{authority}", url.scheme()), authority, path))
    }

    /// Send one signed request and return the response when it succeeded.
    fn call(
        &self,
        method: Method,
        key: Option<&str>,
        query: &[(String, String)],
        payload_hash: &str,
        body: Option<Body>,
        timeout: Duration,
    ) -> Result<reqwest::blocking::Response, CoreError> {
        let (origin, host, path) = self.target(key)?;
        let mut pairs: Vec<(String, String)> = query
            .iter()
            .map(|(name, value)| (encode(name, false), encode(value, false)))
            .collect();
        pairs.sort();
        let canonical_query = pairs
            .iter()
            .map(|(name, value)| format!("{name}={value}"))
            .collect::<Vec<_>>()
            .join("&");
        let now = backup::civil(
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|since| since.as_millis() as i64)
                .unwrap_or(0),
        );
        let amz_date = format!(
            "{:04}{:02}{:02}T{:02}{:02}{:02}Z",
            now.0, now.1, now.2, now.3, now.4, now.5
        );
        // The listing and the upload are separate requests. A second writer
        // may have claimed the same second-resolution name in between.
        let create_archive = key.is_some_and(|k| k.ends_with(".tar.gz"))
            && ((method == Method::PUT && query.is_empty())
                || (method == Method::POST && query.iter().any(|(k, _)| k == "uploadId")));
        let mut headers = vec![
            ("host".to_string(), host),
            ("x-amz-content-sha256".to_string(), payload_hash.to_string()),
            ("x-amz-date".to_string(), amz_date.clone()),
        ];
        if create_archive {
            headers.push(("if-none-match".to_string(), "*".to_string()));
        }
        let signed = sign(
            method.as_str(),
            &path,
            &canonical_query,
            &headers,
            payload_hash,
            &Credentials {
                access_key_id: &self.config.access_key_id,
                secret_access_key: &self.config.secret_access_key,
                region: self.config.region.trim(),
            },
            &amz_date,
        );
        let url = if canonical_query.is_empty() {
            format!("{origin}{path}")
        } else {
            format!("{origin}{path}?{canonical_query}")
        };
        let mut request = self
            .http
            .request(method.clone(), &url)
            .timeout(timeout)
            .header("x-amz-content-sha256", payload_hash)
            .header("x-amz-date", &amz_date)
            .header("authorization", signed);
        if create_archive {
            request = request.header("if-none-match", "*");
        }
        request = match body {
            Some(body) => request.body(body),
            None => request,
        };
        let what = format!("{method} {}", key.unwrap_or("(bucket)"));
        let response = request
            .send()
            .map_err(|error| CoreError::ObjectStore(format!("{what}: {}", error.without_url())))?;
        if response.status().is_success() {
            return Ok(response);
        }
        let status = response.status();
        let text = response.text().unwrap_or_default();
        Err(CoreError::ObjectStore(format!(
            "{what}: {status} {}",
            describe_error(&text)
        )))
    }
}

/// The part of an S3 error body worth showing: its code and message.
fn describe_error(body: &str) -> String {
    let code = tag(body, "Code").map(unescape);
    let message = tag(body, "Message").map(unescape);
    match (code, message) {
        (Some(code), Some(message)) => format!("{code}: {message}"),
        (Some(code), None) => code,
        _ => {
            let trimmed: String = body.trim().chars().take(200).collect();
            trimmed
        }
    }
}

struct Credentials<'a> {
    access_key_id: &'a str,
    secret_access_key: &'a str,
    region: &'a str,
}

/// The `Authorization` header value for a Signature Version 4 request.
/// `headers` are the ones signed, lowercase-named; `canonical_path` and
/// `canonical_query` are already encoded.
fn sign(
    method: &str,
    canonical_path: &str,
    canonical_query: &str,
    headers: &[(String, String)],
    payload_hash: &str,
    credentials: &Credentials,
    amz_date: &str,
) -> String {
    let mut sorted: Vec<&(String, String)> = headers.iter().collect();
    sorted.sort();
    let canonical_headers: String = sorted
        .iter()
        .map(|(name, value)| format!("{name}:{}\n", value.trim()))
        .collect();
    let signed_headers = sorted
        .iter()
        .map(|(name, _)| name.as_str())
        .collect::<Vec<_>>()
        .join(";");
    let canonical = format!(
        "{method}\n{canonical_path}\n{canonical_query}\n{canonical_headers}\n{signed_headers}\n{payload_hash}"
    );
    let day = &amz_date[..8];
    let scope = format!("{day}/{}/s3/aws4_request", credentials.region);
    let to_sign = format!(
        "AWS4-HMAC-SHA256\n{amz_date}\n{scope}\n{}",
        sha256_hex(canonical.as_bytes())
    );
    let mut key = hmac_sha256(
        format!("AWS4{}", credentials.secret_access_key).as_bytes(),
        day.as_bytes(),
    );
    for part in [credentials.region, "s3", "aws4_request"] {
        key = hmac_sha256(&key, part.as_bytes());
    }
    let signature = hex(&hmac_sha256(&key, to_sign.as_bytes()));
    format!(
        "AWS4-HMAC-SHA256 Credential={}/{scope}, SignedHeaders={signed_headers}, Signature={signature}",
        credentials.access_key_id
    )
}

fn hmac_sha256(key: &[u8], data: &[u8]) -> Vec<u8> {
    hmac::sign(&hmac::Key::new(hmac::HMAC_SHA256, key), data)
        .as_ref()
        .to_vec()
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn sha256_hex(data: &[u8]) -> String {
    hex(digest::digest(&digest::SHA256, data).as_ref())
}

fn empty_hash() -> &'static str {
    "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
}

/// Percent-encode as SigV4 wants: everything but `A-Za-z0-9-_.~`, and the
/// slash too unless `keep_slash`.
fn encode(text: &str, keep_slash: bool) -> String {
    let mut out = String::with_capacity(text.len());
    for byte in text.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(byte as char)
            }
            b'/' if keep_slash => out.push('/'),
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

/// The text of the first `<name>…</name>` in `xml`.
fn tag<'a>(xml: &'a str, name: &str) -> Option<&'a str> {
    let open = format!("<{name}>");
    let start = xml.find(&open)? + open.len();
    let end = xml[start..].find(&format!("</{name}>"))?;
    Some(&xml[start..start + end])
}

/// The text between each `<name>` and `</name>` in `xml`.
fn blocks<'a>(xml: &'a str, name: &'a str) -> impl Iterator<Item = &'a str> {
    let mut rest = xml;
    std::iter::from_fn(move || {
        let found = tag(rest, name)?;
        let close = format!("</{name}>");
        let end = rest.find(&close)? + close.len();
        rest = &rest[end..];
        Some(found)
    })
}

fn unescape(text: &str) -> String {
    text.replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&amp;", "&")
}

fn escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

fn checksum_size(name: &str) -> u64 {
    // 64 hex digits, two spaces, the archive name and a newline.
    (64 + 2 + name.len() + 1) as u64
}

// A damaged local copy must never get a fresh checksum and displace
// healthy backups during remote retention.
fn upload_digest(path: &Path) -> Result<String, CoreError> {
    let digest = backup::sha256_file(path)?;
    if backup::checksum_state(path, &digest) == backup::ChecksumMatch::Differs {
        return Err(CoreError::ObjectStore(format!(
            "{} differs from its local checksum",
            path.display()
        )));
    }
    Ok(digest)
}

/// Copy `archive` to the bucket as `name`, with its checksum beside it, then
/// remove what is past `keep`. The archive is read, not changed.
pub fn upload_archive(config: &Config, archive: &Path, name: &str) -> Result<Uploaded, CoreError> {
    if backup::archive_time(name).is_none() {
        return Err(CoreError::BadRequest(format!(
            "{name:?} is not a name this writes archives under"
        )));
    }
    let s3 = S3::new(&config.maintenance.s3)?;
    let sha256 = upload_digest(archive)?;
    let bytes = s3.put_file(archive, name, &sha256)?;
    finish_upload(&s3, name, bytes, &sha256)
}

fn finish_upload(s3: &S3, name: &str, bytes: u64, sha256: &str) -> Result<Uploaded, CoreError> {
    // The checksum goes after the archive: one there, in the bucket, is
    // proof the archive finished uploading.
    s3.put_bytes(
        &format!("{name}.sha256"),
        format!("{sha256}  {name}\n").as_bytes(),
    )?;
    let mut removed = Vec::new();
    if s3.config.keep > 0 {
        // Pruning is housekeeping: an archive that is up is not a failed
        // backup because an older one could not be removed.
        match s3.archives(true) {
            Ok(remote) => {
                // One dated in the future takes no slot; see
                // `backup::archives_until`.
                let now_ms = backup::now_ms();
                for old in remote
                    .iter()
                    .filter(|remote| remote.created_at_ms <= now_ms)
                    .skip(s3.config.keep as usize)
                {
                    if s3.delete(&old.name).is_ok() {
                        let _ = s3.delete(&format!("{}.sha256", old.name));
                        removed.push(old.name.clone());
                    }
                }
            }
            Err(error) => tracing::warn!(%error, "the bucket's old archives were not pruned"),
        }
    }
    Ok(Uploaded {
        name: name.to_string(),
        bytes,
        destination: s3.destination(name),
        removed,
    })
}

/// Make sure the newest archive in `maintenance.backup_dir` is in the bucket,
/// uploading it if it is not. `Ok(None)` when there is nothing to upload;
/// otherwise its name, and what the upload did if one was needed.
///
/// What a scheduled backup calls after writing one — and what retries an
/// upload that failed, or catches up after the bucket was turned on, without
/// taking another backup.
pub fn sync_newest(config: &Config) -> Result<Option<(String, Option<Uploaded>)>, CoreError> {
    let dir = &config.maintenance.backup_dir;
    if dir.as_os_str().is_empty() {
        return Ok(None);
    }
    let Some(newest) = backup::archives_until(dir, backup::now_ms())
        .into_iter()
        .next()
    else {
        return Ok(None);
    };
    let s3 = S3::new(&config.maintenance.s3)?;
    // The archive PUT can succeed while the checksum PUT fails.
    let checksum = format!("{}.sha256", newest.name);
    let mut archive_bytes = None;
    let mut checksum_present = false;
    s3.visit_objects(|name, bytes| {
        if name == newest.name {
            archive_bytes = Some(bytes);
        }
        checksum_present |= name == checksum && bytes == checksum_size(&newest.name);
    })?;
    if archive_bytes.is_some_and(|bytes| bytes != newest.bytes) {
        return Err(CoreError::ObjectStore(format!(
            "{} already exists with a different size, refusing to overwrite it",
            newest.name
        )));
    }
    let path = dir.join(&newest.name);
    let uploaded = if let Some(bytes) = archive_bytes {
        let sha256 = upload_digest(&path)?;
        if checksum_present {
            // Independent deployments can produce equal-length archives in the same second.
            use std::io::Read;
            let remote = s3.call(
                Method::GET,
                Some(&s3.key(&checksum)),
                &[],
                empty_hash(),
                None,
                UPLOAD_TIMEOUT,
            )?;
            let expected = format!("{sha256}  {}\n", newest.name);
            let mut actual = Vec::new();
            remote
                .take(expected.len() as u64 + 1)
                .read_to_end(&mut actual)?;
            if actual != expected.as_bytes() {
                return Err(CoreError::ObjectStore(format!(
                    "{} already exists with a different checksum",
                    newest.name
                )));
            }
            return Ok(Some((newest.name, None)));
        }
        // Names have only second resolution. A same-size object might be
        // another deployment's backup. Verify it before repairing its sidecar
        // and never overwrite the archive during a retry.
        let remote = s3.call(
            Method::GET,
            Some(&s3.key(&newest.name)),
            &[],
            empty_hash(),
            None,
            UPLOAD_TIMEOUT,
        )?;
        if backup::sha256_reader(remote)? != sha256 {
            return Err(CoreError::ObjectStore(format!(
                "{} already exists with different contents, refusing to replace its checksum",
                newest.name
            )));
        }
        finish_upload(&s3, &newest.name, bytes, &sha256)?
    } else {
        upload_archive(config, &path, &newest.name)?
    };
    Ok(Some((newest.name, Some(uploaded))))
}

#[cfg(test)]
#[path = "s3_tests.rs"]
mod tests;

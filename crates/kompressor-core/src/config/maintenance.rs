//! `[maintenance]` and its S3 target.

use std::path::PathBuf;
use std::time::Duration;

use serde::{Deserialize, Serialize};

/// Backups on a schedule, and what the Maintenance page may do over HTTP.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct MaintenanceConfig {
    /// Serve `POST /v1/maintenance/backup`: a gzipped tar of every database
    /// this process keeps, whole.
    ///
    /// Off by default, for the reason `refs.browse` is and more: the archive
    /// holds every tenant's statistics and every stored fragment — tool
    /// output, which can be a `.env` read. Even when on, it is served only to
    /// a caller that may act for every tenant: anyone under
    /// `auth.mode = "none"`, where there is one tenant, and otherwise only a
    /// caller presenting `auth.secret`.
    ///
    /// `kompressor backup` on the host needs none of this: it reads the files
    /// directly, as whoever runs it.
    pub backup: bool,
    /// Serve the housekeeping actions: `POST
    /// /v1/maintenance/databases/{name}/check` (a full integrity check) and
    /// `…/checkpoint` (fold the write-ahead log into the database).
    ///
    /// Apart from `backup` because the grant is a different one: these read
    /// nothing out, but they are work on every tenant's database, so they are
    /// off by default and limited to the same callers. What the page *shows*
    /// about each database needs neither setting.
    pub actions: bool,
    /// Serve `POST /v1/maintenance/statistics/erase`: delete every statistic
    /// this deployment has recorded, for every tenant, rollups included. The
    /// Maintenance page's danger zone.
    ///
    /// Apart from `actions` because nothing those do loses anything, and this
    /// loses all of it: off by default, limited to the same callers, and the
    /// request must spell out what it is asking for. There is no undoing it
    /// short of `kompressor restore`.
    pub erase: bool,
    /// Where `serve` writes a backup on a schedule. Empty, the default, takes
    /// none. The directory is created if it is missing, readable by its
    /// owner alone.
    ///
    /// Under the shipped systemd unit only the state directory is writable:
    /// use a directory inside it (`/var/lib/kompressor/backups`), or add the
    /// path to the unit's `ReadWritePaths`. A backup on the disk it backs up
    /// survives a bad migration, not a dead disk — copy it off the host.
    pub backup_dir: PathBuf,
    /// How often. A backup is taken when the newest archive in `backup_dir`
    /// is older than this, so the schedule holds across restarts and a
    /// service that was down takes one when it comes back. Zero takes none.
    #[serde(with = "humantime_serde")]
    pub backup_every: Duration,
    /// How many archives to keep in `backup_dir`; older ones are removed
    /// after each scheduled backup. Zero keeps them all. Only files this
    /// names itself (`kompressor-backup-<UTC>.tar.gz`) are ever removed.
    pub backup_keep: u32,
    /// How old the last backup may be before the Health page warns
    /// (`last_backup`), and three times that before it is `bad`. Zero, the
    /// default, follows the schedule — twice `backup_every`, so one missed
    /// backup is a warning — and with no schedule says nothing: a deployment
    /// that has not asked for backups is not nagged about them. Set it to be
    /// held to an age whoever takes them.
    #[serde(with = "humantime_serde")]
    pub backup_max_age: Duration,
    /// How often `serve` gathers the query planner's statistics on each
    /// database (`ANALYZE`, sampled: quick on a large file) — what the page's
    /// Optimize does by hand. Due when the last optimize on record is older
    /// than this, so it holds across restarts. Zero takes none.
    #[serde(with = "humantime_serde")]
    pub optimize_every: Duration,
    /// An off-site copy of every archive, on S3-compatible object storage.
    pub s3: S3Config,
}

/// Where backup archives are copied to, off this host: any S3-compatible
/// object store (AWS S3, MinIO, Cloudflare R2, Backblaze B2, Wasabi, Ceph…).
///
/// Off by default. When on, `serve` uploads each scheduled archive (with its
/// `.sha256`) after writing it, and the Maintenance page can upload one on
/// demand. Nothing is ever downloaded or restored from here by the service:
/// fetch an archive with any S3 client and give it to `kompressor restore`.
///
/// The archive holds every tenant's statistics and fragments, so the bucket
/// should be private, and the credentials should be able to write (and, with
/// `keep`, delete) under `prefix` and nothing else.
#[derive(Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct S3Config {
    /// Copy archives to the bucket below.
    pub enabled: bool,
    /// The service's URL, `https://minio.internal:9000`. Empty is AWS S3 in
    /// `region`.
    pub endpoint: String,
    /// The region requests are signed for. Most S3-compatible stores accept
    /// any value; some (R2) want `auto`.
    pub region: String,
    pub bucket: String,
    /// A key prefix ("folder") the archives are kept under.
    pub prefix: String,
    pub access_key_id: String,
    /// Replaced by `<redacted>` wherever the configuration is shown.
    pub secret_access_key: String,
    /// Address the bucket as `endpoint/bucket/key` rather than
    /// `bucket.endpoint/key`. What a store at your own address needs; AWS
    /// takes either.
    pub path_style: bool,
    /// How many archives to keep in the bucket; older ones (and their
    /// `.sha256`) are removed after each upload. Zero keeps them all, and is
    /// the default: a bucket's own lifecycle rules are the safer place to
    /// expire objects. Only names this writes itself are ever removed.
    pub keep: u32,
}

impl Default for S3Config {
    fn default() -> Self {
        S3Config {
            enabled: false,
            endpoint: String::new(),
            region: "us-east-1".to_string(),
            bucket: String::new(),
            prefix: "kompressor/".to_string(),
            access_key_id: String::new(),
            secret_access_key: String::new(),
            path_style: true,
            keep: 0,
        }
    }
}

impl std::fmt::Debug for S3Config {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("S3Config")
            .field("enabled", &self.enabled)
            .field("endpoint", &self.endpoint)
            .field("region", &self.region)
            .field("bucket", &self.bucket)
            .field("prefix", &self.prefix)
            .field("access_key_id", &self.access_key_id)
            .field("secret_access_key", &"<redacted>")
            .field("path_style", &self.path_style)
            .field("keep", &self.keep)
            .finish()
    }
}

impl S3Config {
    /// Where the archives go, for people: `s3://bucket/prefix/`.
    pub fn location(&self) -> String {
        let prefix = self.prefix.trim().trim_matches('/');
        if prefix.is_empty() {
            format!("s3://{}/", self.bucket.trim())
        } else {
            format!("s3://{}/{prefix}/", self.bucket.trim())
        }
    }

    /// What is wrong with the settings, when something is. Only checked when
    /// `enabled`.
    pub fn problem(&self) -> Option<String> {
        if self.bucket.trim().is_empty() {
            return Some("maintenance.s3.bucket is empty".into());
        }
        if self.access_key_id.is_empty() || self.secret_access_key.is_empty() {
            return Some(
                "maintenance.s3.access_key_id and secret_access_key must both be set".into(),
            );
        }
        if self.region.trim().is_empty() {
            return Some("maintenance.s3.region is empty".into());
        }
        if !self.endpoint.is_empty() {
            match url::Url::parse(&self.endpoint) {
                Ok(url) if matches!(url.scheme(), "http" | "https") && url.host().is_some() => {}
                _ => {
                    return Some(format!(
                        "maintenance.s3.endpoint {:?} is not an http(s) URL",
                        self.endpoint
                    ));
                }
            }
        }
        None
    }
}

impl Default for MaintenanceConfig {
    fn default() -> Self {
        MaintenanceConfig {
            backup: false,
            actions: false,
            erase: false,
            backup_dir: PathBuf::new(),
            backup_every: Duration::from_secs(24 * 3_600),
            backup_keep: 7,
            backup_max_age: Duration::ZERO,
            optimize_every: Duration::from_secs(24 * 3_600),
            s3: S3Config::default(),
        }
    }
}

impl MaintenanceConfig {
    /// How old the last backup may be before it is a warning, when the
    /// deployment expects backups at all: `backup_max_age`, or failing that
    /// twice the scheduled interval.
    pub fn max_age(&self) -> Option<Duration> {
        if !self.backup_max_age.is_zero() {
            return Some(self.backup_max_age);
        }
        self.schedule().map(|(_, every)| every.saturating_mul(2))
    }

    /// The schedule, when there is one: a directory and an interval.
    pub fn schedule(&self) -> Option<(&std::path::Path, Duration)> {
        (!self.backup_dir.as_os_str().is_empty() && !self.backup_every.is_zero())
            .then_some((self.backup_dir.as_path(), self.backup_every))
    }
}

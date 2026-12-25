//! Pointing an agent at the proxy by editing the settings file it reads.
//!
//! Environment variables only reach a process this command launches. An agent
//! hosted inside an editor is started by the editor, inherits the editor's
//! environment, and never sees ours — so for those the base URL has to go into
//! the settings file the agent reads for itself.
//!
//! That turns a one-line change into shared mutable state on disk, and the
//! problems are the usual ones:
//!
//! * **Two sessions, one file.** Read-modify-write from two terminals loses one
//!   of the updates. A lock serialises them.
//! * **The second session sees the first one's URL.** Whoever exits last must
//!   restore what was there *before any of us*, not what it happened to observe
//!   on the way in — otherwise the last session out writes a dead proxy's URL
//!   back into the file. So the first claimant records the original and later
//!   ones inherit it.
//! * **A session that is killed restores nothing.** Its claim would pin the file
//!   forever, so a claim is only believed while its owner is alive.
//!
//! All three are handled by one sidecar file next to the settings, recording who
//! currently owns each key and what the value was before the first of them
//! arrived.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use super::paths::{self, ProcessId, marker_is_stale};
use crate::error::CliError;

/// One process's claim on one settings key.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub(super) struct Holder {
    pub(super) pid: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    start_time: Option<u64>,
    /// The file this holder keeps locked while it runs; see [`paths::hold`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    lock: Option<PathBuf>,
}

impl Holder {
    /// This process, holding the lock next to `file` that proves it is alive.
    pub(super) fn me(file: &Path) -> Holder {
        let id = ProcessId::current();
        let lock = held_path(file);
        Holder {
            pid: id.pid,
            start_time: id.start_time,
            lock: paths::hold(&lock).ok().map(|()| lock),
        }
    }

    /// Whether this holder still runs, where that can be proven: by its lock,
    /// or by its pid and start time. `None` otherwise — no lock or one that
    /// could not be checked, and no start time, as outside Linux. A dead
    /// holder's lock file is removed on the way; see [`paths::reap_if_dead`].
    fn proven_alive(&self) -> Option<bool> {
        if let Some(alive) = self.lock.as_deref().and_then(paths::reap_if_dead) {
            return Some(alive);
        }
        self.start_time.map(|_| self.pid_alive())
    }

    /// Whether the pid runs, which off Linux it is always taken to.
    fn pid_alive(&self) -> bool {
        ProcessId {
            pid: self.pid,
            start_time: self.start_time,
        }
        .is_alive()
    }
}

/// The lock this process holds next to `file` while it has a claim on it.
fn held_path(file: &Path) -> PathBuf {
    sibling(
        file,
        &format!(".kompressor-wrap.{}.held", std::process::id()),
    )
}

/// Give up the lock [`Holder::me`] took next to `file`.
pub(super) fn let_go(file: &Path) {
    paths::let_go(&held_path(file));
}

/// Everyone currently claiming one key, and what the key held before any of
/// them touched it.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub(super) struct Claim {
    /// The pre-wrap value. `None` means the key did not exist, and restoring it
    /// means removing the key rather than writing an empty string.
    #[serde(default)]
    pub(super) original: Option<String>,
    #[serde(default)]
    pub(super) holders: Vec<Holder>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub(super) struct Owners {
    #[serde(flatten)]
    pub(super) keys: BTreeMap<String, Claim>,
}

/// A settings file and the JSON object inside it that holds environment values.
pub(crate) struct Target {
    /// The settings file itself.
    pub settings: PathBuf,
    /// The object the key lives in, e.g. `env`.
    pub section: &'static str,
}

impl Target {
    /// Claude Code's project-local settings, relative to `root`.
    pub(crate) fn claude_code(root: &Path) -> Target {
        Target {
            settings: root.join(".claude").join("settings.local.json"),
            section: "env",
        }
    }

    fn owners_path(&self) -> PathBuf {
        sibling(&self.settings, ".kompressor-wrap.json")
    }

    fn lock_path(&self) -> PathBuf {
        sibling(&self.settings, ".kompressor-wrap.lock")
    }
}

pub(super) fn sibling(settings: &Path, name: &str) -> PathBuf {
    settings
        .parent()
        .map(|dir| dir.join(name))
        .unwrap_or_else(|| PathBuf::from(name))
}

/// An advisory lock held for the length of a read-modify-write.
///
/// `create_new` is the whole mechanism: it is atomic, so exactly one process
/// wins the race. A lock whose owner died is broken after
/// [`LOCK_STALE_AFTER`], because the alternative is a crashed session wedging
/// every future wrap in the project.
pub(super) struct Lock {
    path: PathBuf,
}

const LOCK_STALE_AFTER: Duration = Duration::from_secs(30);

/// How long [`Lock::acquire`] waits for a held lock before giving up.
///
/// Longer than [`LOCK_STALE_AFTER`], so a lock left by a session that died
/// mid-edit is always broken within the wait rather than reported. A live
/// holder keeps it for one read-modify-write, milliseconds, so the wait is
/// only ever this long when that holder crashed.
const LOCK_WAIT: Duration = Duration::from_secs(35);

/// How often `PermissionDenied` is retried before it counts as an error.
///
/// On Windows a file that a scanner or indexer has open, or that is being
/// deleted, refuses `create_new` with access denied for a moment. A directory
/// that is genuinely read-only still fails, after about a second.
const DENIED_RETRIES: u32 = 20;

impl Lock {
    pub(super) fn acquire(path: PathBuf) -> Result<Lock, CliError> {
        Lock::acquire_within(path, LOCK_WAIT)
    }

    /// [`Lock::acquire`], giving up after `wait`.
    fn acquire_within(path: PathBuf, wait: Duration) -> Result<Lock, CliError> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|error| {
                CliError::runtime("could not create the settings directory", error)
            })?;
        }
        let started = std::time::Instant::now();
        let mut denied = 0;
        loop {
            match std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&path)
            {
                Ok(_) => return Ok(Lock { path }),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                    if let Ok(meta) = std::fs::metadata(&path) {
                        let stale = meta
                            .modified()
                            .ok()
                            .and_then(|m| m.elapsed().ok())
                            .map(|age| age > LOCK_STALE_AFTER)
                            .unwrap_or(false);
                        // Only retried at once when the removal worked. One
                        // that fails -- on Windows, a file another process
                        // holds open without delete sharing -- falls through
                        // to the wait and the deadline below, rather than
                        // spinning on it for ever.
                        if stale && std::fs::remove_file(&path).is_ok() {
                            continue;
                        }
                    }
                    if started.elapsed() > wait {
                        return Err(CliError::Runtime(format!(
                            "timed out locking {}",
                            path.display()
                        )));
                    }
                    std::thread::sleep(Duration::from_millis(50));
                }
                Err(e)
                    if e.kind() == std::io::ErrorKind::PermissionDenied
                        && denied < DENIED_RETRIES =>
                {
                    denied += 1;
                    std::thread::sleep(Duration::from_millis(50));
                }
                Err(error) => return Err(CliError::runtime("could not lock settings", error)),
            }
        }
    }
}

impl Drop for Lock {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

/// The settings file as an object; an absent file is an empty one.
///
/// Anything else that is not a JSON object is an error, never an empty map.
/// Treating a file with a trailing comma as empty was how a claim replaced the
/// user's permissions and hooks with `{"env":{…}}`, and the ownership record
/// keeps one value, not the file, so nothing could put them back.
pub(crate) fn read_json(path: &Path) -> Result<Map<String, Value>, CliError> {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Map::new()),
        Err(error) => {
            return Err(CliError::runtime(
                &format!("could not read {}", path.display()),
                error,
            ));
        }
    };
    match serde_json::from_str::<Value>(&text) {
        Ok(Value::Object(object)) => Ok(object),
        Ok(_) => Err(CliError::Runtime(format!(
            "{} is not a JSON object; fix it and run this again — it was left untouched",
            path.display()
        ))),
        Err(error) => Err(CliError::Runtime(format!(
            "{} is not valid JSON ({error}); fix it and run this again — it was left untouched",
            path.display()
        ))),
    }
}

pub(crate) fn write_json(path: &Path, object: &Map<String, Value>) -> Result<(), CliError> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)
            .map_err(|e| CliError::runtime(&format!("could not create {}", dir.display()), e))?;
    }
    let text = serde_json::to_string_pretty(&Value::Object(object.clone()))
        .map_err(|e| CliError::runtime("could not render the settings", e))?;
    paths::replace(path, &(text + "\n"))
        .map_err(|e| CliError::runtime(&format!("could not write {}", path.display()), e))
}

pub(super) fn read_owners(path: &Path) -> Owners {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_default()
}

pub(super) fn write_owners(path: &Path, owners: &Owners) -> Result<(), CliError> {
    if owners.keys.is_empty() {
        let _ = std::fs::remove_file(path);
        return Ok(());
    }
    // The settings directory may not exist yet: a project that has never been
    // configured has no `.claude/`, and the ownership record can be written
    // before anything puts one there.
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)
            .map_err(|e| CliError::runtime(&format!("could not create {}", dir.display()), e))?;
    }
    let text = serde_json::to_string_pretty(owners)
        .map_err(|e| CliError::runtime("could not render the ownership record", e))?;
    // Owner-only: for codex and opencode the recorded original is the whole of
    // the agent's configuration file, which may hold a token.
    paths::write_private(path, &(text + "\n"))
        .map_err(|e| CliError::runtime(&format!("could not write {}", path.display()), e))
}

/// Drop every claim whose owner is gone.
pub(super) fn sweep(claim: &mut Claim, owners_path: &Path) {
    claim.holders.retain(|holder| match holder.proven_alive() {
        Some(alive) => alive,
        // Liveness cannot be proven; fall back to age, or a holder whose lock
        // cannot be read would pin the file for good.
        None => holder.pid_alive() && !marker_is_stale(owners_path),
    });
}

/// Drop every holder, for `unwrap`, and the locks the dead ones left behind.
pub(super) fn clear(claim: &mut Claim) {
    for holder in claim.holders.drain(..) {
        if let Some(lock) = holder.lock {
            paths::reap_if_dead(&lock);
        }
    }
}

/// Point `key` at `value`, recording this process as an owner.
///
/// Returns whether the file was changed, so a caller can stay quiet when there
/// was nothing to do.
pub(crate) fn claim(target: &Target, key: &str, value: &str) -> Result<bool, CliError> {
    let _lock = Lock::acquire(target.lock_path())?;
    let owners_path = target.owners_path();
    let mut owners = read_owners(&owners_path);

    let mut settings = read_json(&target.settings)?;
    let section = settings
        .entry(target.section.to_string())
        .or_insert_with(|| Value::Object(Map::new()));
    if !section.is_object() {
        return Err(CliError::Runtime(format!(
            "{} has a non-object `{}` and this command will not overwrite it",
            target.settings.display(),
            target.section
        )));
    }
    let mut current = section.get(key).and_then(Value::as_str).map(str::to_string);

    let mut claim = owners.keys.remove(key).unwrap_or_default();
    let had_holders = !claim.holders.is_empty();
    sweep(&mut claim, &owners_path);
    // The original is recorded once, by the first live claimant. A later session
    // observing a proxy URL must not adopt it as "the original" — restoring that
    // on exit would leave the file pointing at a proxy that is gone.
    //
    // That holds for a session that died, too. Its record is still here with
    // every holder swept, and the file still says what it wrote: the proxy URL.
    // Reading that as the original threw away the one copy of the user's real
    // value, so the next clean exit "restored" the dead proxy and removed the
    // record that `unwrap` would have needed. What the dead session owed is
    // paid first — its recorded original is the value this key had.
    if had_holders && claim.holders.is_empty() {
        current = claim.original.clone();
    }
    if claim.holders.is_empty() {
        claim.original = current.clone();
    }
    claim.holders.retain(|h| h.pid != std::process::id());
    claim.holders.push(Holder::me(&target.settings));
    owners.keys.insert(key.to_string(), claim);
    // Before the settings: an edit nothing recorded is one nothing can undo.
    write_owners(&owners_path, &owners)?;

    let changed = current.as_deref() != Some(value);
    if changed {
        section
            .as_object_mut()
            .expect("checked above")
            .insert(key.to_string(), Value::String(value.to_string()));
        write_json(&target.settings, &settings)?;
    }
    Ok(changed)
}

/// What a release decided to do, so the caller can report it accurately.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Released {
    /// The key was put back the way it was found.
    Restored,
    /// Another live session still owns it, so it was left in place.
    StillInUse,
    /// Nothing here was ours.
    NotOurs,
}

/// Give up this process's claim on `key`, restoring the original if it was the
/// last one holding it.
///
/// `force` is `unwrap`: the user is asking for their settings back, so every
/// claim is dropped and the restore happens regardless of who else is running.
pub(crate) fn release(target: &Target, key: &str, force: bool) -> Result<Released, CliError> {
    let _lock = Lock::acquire(target.lock_path())?;
    let owners_path = target.owners_path();
    let mut owners = read_owners(&owners_path);
    // One lock covers every key this process holds in the file, so it goes
    // with the last of them — including when an `unwrap` dropped this one.
    let mine = |c: &Claim| c.holders.iter().any(|h| h.pid == std::process::id());
    let Some(mut claim) = owners.keys.remove(key) else {
        if !owners.keys.values().any(mine) {
            let_go(&target.settings);
        }
        return Ok(Released::NotOurs);
    };
    sweep(&mut claim, &owners_path);
    if force {
        clear(&mut claim);
    } else {
        claim.holders.retain(|h| h.pid != std::process::id());
    }
    if !owners.keys.values().any(mine) {
        let_go(&target.settings);
    }

    if !claim.holders.is_empty() {
        owners.keys.insert(key.to_string(), claim);
        write_owners(&owners_path, &owners)?;
        return Ok(Released::StillInUse);
    }

    // Read before the ownership record changes: a file that stopped parsing
    // mid-session keeps its claim, so `unwrap` can finish the job once it is
    // fixed.
    let mut settings = read_json(&target.settings)?;
    if let Some(Value::Object(section)) = settings.get_mut(target.section) {
        match &claim.original {
            Some(original) => {
                section.insert(key.to_string(), Value::String(original.clone()));
            }
            None => {
                section.remove(key);
            }
        }
        // An `env` block we emptied is one we created; leaving `"env": {}` behind
        // is litter in a file the user owns.
        let drop_section = section.is_empty();
        if drop_section {
            settings.remove(target.section);
        }
    }
    if settings.is_empty() {
        let _ = std::fs::remove_file(&target.settings);
    } else {
        write_json(&target.settings, &settings)?;
    }
    write_owners(&owners_path, &owners)?;
    Ok(Released::Restored)
}

#[cfg(test)]
#[path = "settings_tests.rs"]
mod tests;

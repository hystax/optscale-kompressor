use super::*;

struct Scratch(PathBuf);
impl Scratch {
    fn new(tag: &str) -> Scratch {
        let dir =
            std::env::temp_dir().join(format!("kompressor-settings-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Scratch(dir)
    }
    fn target(&self) -> Target {
        Target::claude_code(&self.0)
    }
}
impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn value_at(target: &Target, key: &str) -> Option<String> {
    read_json(&target.settings)
        .ok()?
        .get(target.section)?
        .get(key)?
        .as_str()
        .map(str::to_string)
}

#[test]
fn a_first_claim_in_a_new_directory_has_a_liveness_lock() {
    let scratch = Scratch::new("first-lock");
    let target = scratch.target();
    assert!(!target.settings.parent().unwrap().exists());
    claim(&target, "ANTHROPIC_BASE_URL", "http://127.0.0.1:8817").unwrap();
    let owners = read_owners(&target.owners_path());
    let holder = &owners.keys["ANTHROPIC_BASE_URL"].holders[0];
    assert!(holder.lock.is_some());
    assert_eq!(holder.proven_alive(), Some(true));
    release(&target, "ANTHROPIC_BASE_URL", false).unwrap();
}

#[test]
fn a_claim_writes_the_url_and_a_release_takes_it_back_out() {
    let scratch = Scratch::new("roundtrip");
    let target = scratch.target();
    assert!(claim(&target, "ANTHROPIC_BASE_URL", "http://127.0.0.1:8817").unwrap());
    assert_eq!(
        value_at(&target, "ANTHROPIC_BASE_URL").as_deref(),
        Some("http://127.0.0.1:8817")
    );
    assert_eq!(
        release(&target, "ANTHROPIC_BASE_URL", false).unwrap(),
        Released::Restored
    );
    assert_eq!(
        value_at(&target, "ANTHROPIC_BASE_URL"),
        None,
        "a key that did not exist before must not exist after"
    );
}

#[test]
fn a_pre_existing_value_is_restored_exactly() {
    let scratch = Scratch::new("preexisting");
    let target = scratch.target();
    std::fs::create_dir_all(target.settings.parent().unwrap()).unwrap();
    std::fs::write(
        &target.settings,
        r#"{"env":{"ANTHROPIC_BASE_URL":"https://my-gateway.internal"},"other":1}"#,
    )
    .unwrap();

    claim(&target, "ANTHROPIC_BASE_URL", "http://127.0.0.1:8817").unwrap();
    release(&target, "ANTHROPIC_BASE_URL", false).unwrap();

    assert_eq!(
        value_at(&target, "ANTHROPIC_BASE_URL").as_deref(),
        Some("https://my-gateway.internal")
    );
    let settings = read_json(&target.settings).unwrap();
    assert_eq!(
        settings.get("other").and_then(Value::as_i64),
        Some(1),
        "unrelated settings must survive untouched"
    );
}

/// The bug this whole module exists to prevent: a second session records the
/// *first session's proxy URL* as the original, and restores a dead proxy.
#[test]
fn a_second_claimant_inherits_the_true_original() {
    let scratch = Scratch::new("inherit");
    let target = scratch.target();
    std::fs::create_dir_all(target.settings.parent().unwrap()).unwrap();
    std::fs::write(
        &target.settings,
        r#"{"env":{"ANTHROPIC_BASE_URL":"https://real.example"}}"#,
    )
    .unwrap();

    // Session one, still running: a live holder that is not this process.
    claim(&target, "ANTHROPIC_BASE_URL", "http://127.0.0.1:8817").unwrap();
    let owners_path = target.owners_path();
    let mut owners = read_owners(&owners_path);
    let first = owners.keys.get_mut("ANTHROPIC_BASE_URL").unwrap();
    first.holders[0].pid = 1; // pid 1 exists and is not us
    first.holders[0].start_time = None;
    write_owners(&owners_path, &owners).unwrap();

    // Session two claims a different port and then exits.
    claim(&target, "ANTHROPIC_BASE_URL", "http://127.0.0.1:8818").unwrap();
    assert_eq!(
        release(&target, "ANTHROPIC_BASE_URL", false).unwrap(),
        Released::StillInUse,
        "session one is still running, so nothing may be restored yet"
    );
    assert_eq!(
        value_at(&target, "ANTHROPIC_BASE_URL").as_deref(),
        Some("http://127.0.0.1:8818"),
        "and session two's URL stays until its own proxy is gone"
    );

    // Now session one goes too.
    assert_eq!(
        release(&target, "ANTHROPIC_BASE_URL", true).unwrap(),
        Released::Restored
    );
    assert_eq!(
        value_at(&target, "ANTHROPIC_BASE_URL").as_deref(),
        Some("https://real.example"),
        "the restored value is the pre-wrap one, not the first session's proxy"
    );
}

/// `wrap --attach`, SIGKILL, `wrap --attach` again, Ctrl-C. The second
/// session finds the dead one's record and the dead one's proxy URL in the
/// file. It must leave by putting back what the user had, not the URL of
/// a proxy that is gone.
#[test]
fn a_claim_after_a_dead_session_keeps_the_real_original() {
    if !cfg!(target_os = "linux") {
        return;
    }
    for original in [Some("https://original.example"), None] {
        let scratch = Scratch::new(if original.is_some() {
            "reclaim"
        } else {
            "reclaim-none"
        });
        let target = scratch.target();
        std::fs::create_dir_all(target.settings.parent().unwrap()).unwrap();
        let owners_path = target.owners_path();
        let mut owners = Owners::default();
        owners.keys.insert(
            "ANTHROPIC_BASE_URL".into(),
            Claim {
                original: original.map(str::to_string),
                holders: vec![Holder {
                    pid: 0,
                    start_time: Some(1),
                    lock: None,
                }],
            },
        );
        write_owners(&owners_path, &owners).unwrap();
        std::fs::write(
            &target.settings,
            r#"{"env":{"ANTHROPIC_BASE_URL":"http://127.0.0.1:8817"},"keep":1}"#,
        )
        .unwrap();

        // Same port as the dead session: nothing in the file changes, and
        // that must not be read as "the original is the proxy".
        claim(&target, "ANTHROPIC_BASE_URL", "http://127.0.0.1:8817").unwrap();
        assert_eq!(
            read_owners(&owners_path).keys["ANTHROPIC_BASE_URL"]
                .original
                .as_deref(),
            original,
            "the record must still hold the user's value"
        );
        release(&target, "ANTHROPIC_BASE_URL", false).unwrap();
        assert_eq!(
            value_at(&target, "ANTHROPIC_BASE_URL").as_deref(),
            original,
            "the dead proxy's URL was restored as if it were the user's"
        );
        let text = std::fs::read_to_string(&target.settings).unwrap();
        assert!(text.contains("\"keep\""), "unrelated keys survive: {text}");
    }
}

/// The ownership record keeps the original value to restore — for codex
/// and opencode, the whole configuration file. It is owner-only.
#[cfg(unix)]
#[test]
fn the_ownership_record_is_readable_by_its_owner_alone() {
    use std::os::unix::fs::PermissionsExt;
    let scratch = Scratch::new("private-owners");
    let target = scratch.target();
    let owners_path = target.owners_path();
    let mut owners = Owners::default();
    owners.keys.insert(
        "k".into(),
        Claim {
            original: Some("token = \"sk-not-for-everyone\"".into()),
            holders: vec![Holder::me(&target.settings)],
        },
    );
    write_owners(&owners_path, &owners).unwrap();
    let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode(&owners_path), 0o600);

    std::fs::set_permissions(&owners_path, std::fs::Permissions::from_mode(0o644)).unwrap();
    write_owners(&owners_path, &owners).unwrap();
    assert_eq!(
        mode(&owners_path),
        0o600,
        "an older, looser file is tightened"
    );
}

#[test]
fn a_dead_holders_claim_does_not_pin_the_file() {
    let scratch = Scratch::new("dead");
    let target = scratch.target();
    std::fs::create_dir_all(target.settings.parent().unwrap()).unwrap();
    let owners_path = target.owners_path();
    let mut owners = Owners::default();
    owners.keys.insert(
        "ANTHROPIC_BASE_URL".into(),
        Claim {
            original: Some("https://original.example".into()),
            holders: vec![Holder {
                pid: 0,
                start_time: Some(1),
                lock: None,
            }],
        },
    );
    write_owners(&owners_path, &owners).unwrap();
    std::fs::write(
        &target.settings,
        r#"{"env":{"ANTHROPIC_BASE_URL":"http://127.0.0.1:9999"}}"#,
    )
    .unwrap();

    if cfg!(target_os = "linux") {
        assert_eq!(
            release(&target, "ANTHROPIC_BASE_URL", false).unwrap(),
            Released::Restored,
            "a claim held only by a dead process must not block the restore"
        );
        assert_eq!(
            value_at(&target, "ANTHROPIC_BASE_URL").as_deref(),
            Some("https://original.example")
        );
    }
}

/// A peer at `lock`, under a pid that is certainly running (1 is init on
/// Unix): only the lock can tell whether the session itself is.
fn add_peer(target: &Target, lock: PathBuf) {
    let owners_path = target.owners_path();
    let mut owners = read_owners(&owners_path);
    owners
        .keys
        .get_mut("ANTHROPIC_BASE_URL")
        .unwrap()
        .holders
        .push(Holder {
            pid: 1,
            start_time: None,
            lock: Some(lock),
        });
    write_owners(&owners_path, &owners).unwrap();
}

fn claimed(scratch: &Scratch) -> Target {
    let target = scratch.target();
    std::fs::create_dir_all(target.settings.parent().unwrap()).unwrap();
    std::fs::write(
        &target.settings,
        r#"{"env":{"ANTHROPIC_BASE_URL":"https://original.example"}}"#,
    )
    .unwrap();
    claim(&target, "ANTHROPIC_BASE_URL", "http://127.0.0.1:9998").unwrap();
    target
}

/// A session killed with its window closed leaves its lock file, held by
/// no one. On Windows and macOS that used to read as alive for twelve
/// hours, and the file stayed pointed at the proxy.
#[test]
fn a_killed_peers_claim_does_not_pin_the_file() {
    let scratch = Scratch::new("killed");
    let target = claimed(&scratch);
    let lock = sibling(&target.settings, "peer.held");
    std::fs::write(&lock, "").unwrap();
    add_peer(&target, lock.clone());

    assert_eq!(
        release(&target, "ANTHROPIC_BASE_URL", false).unwrap(),
        Released::Restored
    );
    assert_eq!(
        value_at(&target, "ANTHROPIC_BASE_URL").as_deref(),
        Some("https://original.example")
    );
    assert!(!lock.exists(), "the corpse's lock is cleared away");
}

#[test]
fn a_live_peers_claim_keeps_the_file() {
    let scratch = Scratch::new("live-peer");
    let target = claimed(&scratch);
    let lock = sibling(&target.settings, "peer.held");
    paths::hold(&lock).unwrap();
    add_peer(&target, lock.clone());

    assert_eq!(
        release(&target, "ANTHROPIC_BASE_URL", false).unwrap(),
        Released::StillInUse
    );
    paths::let_go(&lock);
}

/// A holder whose lock cannot be read, and with no start time to go by, is
/// believed only until the claim goes stale, as one with no lock is. Read
/// as alive for good, it would pin the file for good.
#[cfg(unix)]
#[test]
fn an_unreadable_lock_ages_out_rather_than_pinning_the_file() {
    let scratch = Scratch::new("unreadable");
    let target = claimed(&scratch);
    // A path through a file: opening it fails, and not as missing.
    add_peer(&target, target.settings.join("held"));
    let owners_path = target.owners_path();
    let claim = read_owners(&owners_path).keys["ANTHROPIC_BASE_URL"].clone();

    let mut fresh = claim.clone();
    sweep(&mut fresh, &owners_path);
    assert_eq!(fresh.holders.len(), 2, "believed while fresh");

    let day_ago = std::time::SystemTime::now() - Duration::from_secs(24 * 3600);
    std::fs::File::options()
        .write(true)
        .open(&owners_path)
        .unwrap()
        .set_modified(day_ago)
        .unwrap();
    let mut stale = claim;
    sweep(&mut stale, &owners_path);
    assert_eq!(stale.holders.len(), 1, "only this live process is left");
    let_go(&target.settings);
}

#[test]
fn releasing_something_we_never_claimed_is_not_an_error() {
    let scratch = Scratch::new("notours");
    assert_eq!(
        release(&scratch.target(), "ANTHROPIC_BASE_URL", true).unwrap(),
        Released::NotOurs
    );
}

#[test]
fn a_non_object_env_block_is_refused_rather_than_overwritten() {
    let scratch = Scratch::new("hostile");
    let target = scratch.target();
    std::fs::create_dir_all(target.settings.parent().unwrap()).unwrap();
    std::fs::write(&target.settings, r#"{"env":"not an object"}"#).unwrap();
    assert!(
        claim(&target, "ANTHROPIC_BASE_URL", "http://127.0.0.1:8817").is_err(),
        "a file we do not understand is left alone"
    );
}

#[test]
fn a_lock_error_is_reported_before_editing_settings() {
    let scratch = Scratch::new("lock-error");
    let path = scratch.0.join("file");
    std::fs::write(&path, "keep").unwrap();
    assert!(Lock::acquire(path.join("settings.lock")).is_err());
    assert_eq!(std::fs::read_to_string(path).unwrap(), "keep");
}

#[test]
fn the_lock_is_exclusive_and_self_releasing() {
    let scratch = Scratch::new("lock");
    let path = scratch.0.join("l.lock");
    {
        let _held = Lock::acquire(path.clone()).unwrap();
        assert!(path.exists(), "the lock file is the lock");
    }
    assert!(!path.exists(), "and it is gone once dropped");
}

/// A settings file that does not parse is one this command cannot merge
/// into, and replacing it with `{"env":{…}}` loses everything else in it
/// for good: the ownership record keeps one value, not the file. The claim
/// must refuse and leave the bytes exactly as they were.
#[test]
fn a_settings_file_that_does_not_parse_is_refused_not_replaced() {
    let scratch = Scratch::new("malformed");
    let target = scratch.target();
    std::fs::create_dir_all(target.settings.parent().unwrap()).unwrap();
    let original = r#"{"permissions":{"deny":["Bash(rm *)"]},}"#;
    std::fs::write(&target.settings, original).unwrap();

    let error = claim(&target, "ANTHROPIC_BASE_URL", "http://127.0.0.1:8817")
        .expect_err("a file that does not parse must not be overwritten");
    assert!(error.to_string().contains("settings.local.json"), "{error}");
    assert_eq!(std::fs::read_to_string(&target.settings).unwrap(), original);
    assert_eq!(
        release(&target, "ANTHROPIC_BASE_URL", false).unwrap(),
        Released::NotOurs,
        "a refused claim records no owner"
    );
    assert_eq!(std::fs::read_to_string(&target.settings).unwrap(), original);
}

/// The user broke the file mid-session. Restoring by rewriting it from an
/// empty object would delete what they were in the middle of editing.
#[test]
fn a_release_does_not_rewrite_a_file_that_stopped_parsing() {
    let scratch = Scratch::new("broken-mid-session");
    let target = scratch.target();
    claim(&target, "ANTHROPIC_BASE_URL", "http://127.0.0.1:8817").unwrap();
    let edited = r#"{"env":{"ANTHROPIC_BASE_URL":"http://127.0.0.1:8817"},"hooks":{"#;
    std::fs::write(&target.settings, edited).unwrap();

    assert!(release(&target, "ANTHROPIC_BASE_URL", false).is_err());
    assert_eq!(std::fs::read_to_string(&target.settings).unwrap(), edited);
}

/// A lock a session left as it crashed, not yet stale when the next wrap
/// arrives. That wrap waits it out and breaks it; it used to give up after
/// five seconds, and a wrap started within half a minute of a crash
/// refused to run.
#[test]
fn a_crashed_sessions_fresh_lock_is_waited_out_not_reported() {
    let scratch = Scratch::new("crashed-lock");
    std::fs::create_dir_all(&scratch.0).unwrap();
    let path = scratch.0.join("l.lock");
    let file = std::fs::File::create(&path).unwrap();
    let almost_stale = std::time::SystemTime::now() - (LOCK_STALE_AFTER - Duration::from_secs(1));
    file.set_modified(almost_stale).unwrap();
    drop(file);
    let begun = std::time::Instant::now();
    let held = Lock::acquire(path.clone()).expect("the dead lock is broken");
    assert!(begun.elapsed() < LOCK_WAIT, "{:?}", begun.elapsed());
    drop(held);
    assert!(!path.exists());
}

/// A stale lock that cannot be removed -- on Windows, one another process
/// holds open without delete sharing; here, a directory -- is reported
/// once the wait is up. It used to be retried at once, past the deadline
/// check, for ever.
#[cfg(unix)]
#[test]
fn a_stale_lock_that_cannot_be_removed_times_out_instead_of_spinning() {
    let scratch = Scratch::new("stuck-lock");
    let path = scratch.0.join("l.lock");
    std::fs::create_dir_all(path.join("inside")).unwrap();
    let old = std::time::SystemTime::now() - 2 * LOCK_STALE_AFTER;
    std::fs::File::open(&path)
        .unwrap()
        .set_modified(old)
        .unwrap();
    let begun = std::time::Instant::now();
    let result = Lock::acquire_within(path.clone(), Duration::from_millis(300));
    assert!(result.is_err(), "a lock that cannot be broken is not taken");
    assert!(
        begun.elapsed() < Duration::from_secs(5),
        "{:?}",
        begun.elapsed()
    );
    assert!(path.exists(), "and nothing was removed");
}

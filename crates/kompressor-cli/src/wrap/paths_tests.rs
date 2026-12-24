use super::*;

#[test]
fn concurrent_staging_preserves_each_writers_file() {
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("settings.json");
    let first = stage(&target, "first", None, false).unwrap().unwrap();
    let second = stage(&target, "second", None, false).unwrap().unwrap();
    assert_ne!(first, second);
    assert_eq!(std::fs::read_to_string(first).unwrap(), "first");
    assert_eq!(std::fs::read_to_string(second).unwrap(), "second");
}

#[cfg(unix)]
#[test]
fn a_replaced_file_keeps_its_mode_and_the_link_that_names_it() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("dotfiles.toml");
    std::fs::write(&file, "old").unwrap();
    std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o640)).unwrap();
    let link = dir.path().join("config.toml");
    std::os::unix::fs::symlink(&file, &link).unwrap();

    replace(&link, "new").unwrap();
    assert!(link.is_symlink());
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "new");
    let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode(&file), 0o640);

    write_private(&file, "secret").unwrap();
    assert_eq!(mode(&file), 0o600);

    replace(&dir.path().join("fresh"), "text").unwrap();
    assert_eq!(
        std::fs::read_dir(dir.path()).unwrap().count(),
        3,
        "no leftovers"
    );
}

/// A file-size limit stands in for a full disk.
#[cfg(target_os = "linux")]
#[test]
fn a_write_that_fails_leaves_the_file_as_it_was() {
    // The limit is the whole process's, so a child does the writing.
    if let Some(file) = std::env::var_os("KOMPRESSOR_TEST_REPLACE") {
        assert!(replace(Path::new(&file), &"y".repeat(200_000)).is_err());
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("config.toml");
    std::fs::write(&file, "x".repeat(200_000)).unwrap();
    {
        let status = std::process::Command::new("sh")
            .arg("-c")
            .arg("trap '' XFSZ; ulimit -f 64; exec \"$0\" --exact wrap::paths::tests::a_write_that_fails_leaves_the_file_as_it_was")
            .arg(std::env::current_exe().unwrap())
            .env("KOMPRESSOR_TEST_REPLACE", &file)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .unwrap();
        assert!(status.success(), "the child saw the write fail");
        assert_eq!(std::fs::metadata(&file).unwrap().len(), 200_000);
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }
}

#[test]
fn this_process_is_alive_and_a_reused_pid_is_not() {
    let me = ProcessId::current();
    assert!(me.is_alive(), "the running process must count as alive");

    if let Some(start_time) = me.start_time {
        // Same pid, a start time that cannot be ours: the record describes a
        // process that no longer exists even though the pid is in use.
        let impostor = ProcessId {
            pid: me.pid,
            start_time: Some(start_time + 1),
        };
        assert!(
            !impostor.is_alive(),
            "a start time that does not match means the pid was reused"
        );
    }
}

#[test]
fn a_held_file_reads_alive_and_an_abandoned_one_dead() {
    let dir = std::env::temp_dir().join(format!("kompressor-hold-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("session");
    assert_eq!(reap_if_dead(&path), Some(false), "no file, no holder");

    hold(&path).unwrap();
    hold(&path).unwrap(); // a second hold is a no-op, not a conflict
    assert_eq!(reap_if_dead(&path), Some(true));
    assert!(path.exists(), "a live holder's file is left alone");

    let_go(&path);
    assert!(!path.exists());

    // What a killed session leaves: the file, with no one holding it.
    std::fs::write(&path, "").unwrap();
    assert_eq!(reap_if_dead(&path), Some(false));
    assert!(!path.exists(), "and it is cleared away");
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn a_pid_that_cannot_exist_is_dead() {
    // 0 is never a normal process; on Linux /proc/0 does not exist.
    if cfg!(target_os = "linux") {
        assert!(!ProcessId::of(0).is_alive());
    }
}

#[test]
fn the_layout_hangs_off_one_explicit_root() {
    let paths = Paths::at("/tmp/kompressor-home-test");
    assert_eq!(
        paths.clients(8817),
        PathBuf::from("/tmp/kompressor-home-test/run/clients-8817")
    );
    assert_eq!(
        paths.proxy_config(8817),
        PathBuf::from("/tmp/kompressor-home-test/run/proxy-8817.toml")
    );
    assert_eq!(
        paths.proxy_log(8817),
        PathBuf::from("/tmp/kompressor-home-test/logs/proxy-8817.log")
    );
}

#[test]
fn a_stat_line_with_a_parenthesised_name_still_parses() {
    // Not a call into /proc: the point is the parsing rule, and a process
    // named `(weird) name` is the case that breaks a naive split.
    let stat = "42 ((weird) name) S 1 42 42 0 -1 4194304 100 0 0 0 5 6 0 0 20 0 1 0 987654 0";
    let after_name = &stat[stat.rfind(')').unwrap() + 1..];
    let field = after_name.split_whitespace().nth(19);
    assert_eq!(field, Some("987654"), "field 22 is the start time");
}

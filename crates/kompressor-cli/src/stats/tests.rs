use super::source::{Source, choose_config, named_by, open_local};
use super::window::{now_ms, parse_date, parse_instant, parse_relative};
use std::path::{Path, PathBuf};

/// A config file naming `db` as its stats path, and whether `db` exists.
fn config_naming(dir: &Path, name: &str, db: &str, exists: bool) -> PathBuf {
    let db = dir.join(db);
    if exists {
        std::fs::write(&db, b"").unwrap();
    }
    let path = dir.join(name);
    std::fs::write(
        &path,
        format!("[stats]\npath = {:?}\n", db.to_str().unwrap()),
    )
    .unwrap();
    path
}

#[test]
fn a_found_config_naming_a_missing_database_gives_way_to_the_system_one() {
    let dir = tempfile::tempdir().unwrap();
    let user = config_naming(dir.path(), "user.toml", "gone.db", false);
    let system = config_naming(dir.path(), "system.toml", "live.db", true);
    let chosen = choose_config(None, Some(user.clone()), Some(system.clone())).unwrap();
    assert_eq!(chosen.config.stats.path, dir.path().join("live.db"));
    assert_eq!(chosen.from.as_deref(), Some(system.as_path()));
    let note = chosen.note.expect("the switch is announced");
    assert!(note.contains(user.to_str().unwrap()), "{note}");
    assert!(note.contains("gone.db"), "{note}");
}

#[test]
fn a_found_config_naming_a_live_database_keeps_it() {
    let dir = tempfile::tempdir().unwrap();
    let user = config_naming(dir.path(), "user.toml", "mine.db", true);
    let system = config_naming(dir.path(), "system.toml", "live.db", true);
    let chosen = choose_config(None, Some(user.clone()), Some(system)).unwrap();
    assert_eq!(chosen.config.stats.path, dir.path().join("mine.db"));
    assert_eq!(chosen.from.as_deref(), Some(user.as_path()));
    assert!(chosen.note.is_none());
}

#[test]
fn an_explicit_config_is_taken_literally_even_when_its_database_is_missing() {
    let dir = tempfile::tempdir().unwrap();
    let named = config_naming(dir.path(), "named.toml", "gone.db", false);
    let system = config_naming(dir.path(), "system.toml", "live.db", true);
    let chosen = choose_config(Some(named), None, Some(system)).unwrap();
    assert_eq!(chosen.config.stats.path, dir.path().join("gone.db"));
    assert!(chosen.note.is_none());
}

#[test]
fn with_no_live_database_anywhere_the_found_config_stands() {
    let dir = tempfile::tempdir().unwrap();
    let user = config_naming(dir.path(), "user.toml", "gone.db", false);
    let system = config_naming(dir.path(), "system.toml", "also-gone.db", false);
    let chosen = choose_config(None, Some(user.clone()), Some(system)).unwrap();
    assert_eq!(chosen.from.as_deref(), Some(user.as_path()));
    assert!(chosen.note.is_none());
}

#[test]
fn nothing_found_reads_the_system_config() {
    let dir = tempfile::tempdir().unwrap();
    let system = config_naming(dir.path(), "system.toml", "live.db", true);
    let chosen = choose_config(None, None, Some(system.clone())).unwrap();
    assert_eq!(chosen.from.as_deref(), Some(system.as_path()));
    assert!(chosen.note.is_none());
}

#[test]
fn a_report_only_the_file_has_says_why_the_file_was_not_read() {
    let local = named_by(
        open_local(Path::new("/nonexistent/stats.db"))
            .err()
            .unwrap(),
        Some(Path::new("/home/someone/.config/kompressor/config.toml")),
    );
    let source = Source::Remote {
        base: "http://127.0.0.1:8817/v1".into(),
        local,
    };
    let message = source
        .only_local("the HTML report")
        .err()
        .unwrap()
        .to_string();
    assert!(message.contains("no statistics database"), "{message}");
    assert!(
        message.contains("/home/someone/.config/kompressor/config.toml"),
        "{message}"
    );
    assert!(!message.contains("user that owns the file"), "{message}");
}

#[test]
fn an_absent_window_bound_takes_its_default() {
    assert_eq!(parse_instant(None, 0).unwrap(), 0);
    assert_eq!(parse_instant(Some("  "), i64::MAX).unwrap(), i64::MAX);
}

#[test]
fn epoch_milliseconds_are_taken_literally() {
    assert_eq!(
        parse_instant(Some("1700000000000"), 0).unwrap(),
        1_700_000_000_000
    );
}

#[test]
fn a_calendar_date_is_utc_midnight() {
    // 2023-11-14T00:00:00Z, checkable against any epoch converter.
    assert_eq!(
        parse_instant(Some("2023-11-14"), 0).unwrap(),
        1_699_920_000_000
    );
    // the epoch itself, and a leap day
    assert_eq!(parse_date("1970-01-01"), Some(0));
    assert_eq!(parse_date("2024-02-29"), Some(1_709_164_800_000));
}

#[test]
fn a_span_is_measured_backwards_from_now() {
    let day_ago = parse_instant(Some("1d"), 0).unwrap();
    let delta = now_ms() - day_ago;
    assert!((86_400_000..86_400_000 + 5_000).contains(&delta), "{delta}");
}

/// The bound comes straight from the command line, in whatever script the
/// user types. A unit that is not ASCII is not a unit — and must be refused
/// as bad usage, not by panicking on a byte offset inside the character.
#[test]
fn a_bound_ending_in_a_multi_byte_character_is_a_usage_error_not_a_panic() {
    for bound in ["7д", "7日", "12час", "5\u{00e9}", "\u{1f600}", "д"] {
        assert_eq!(
            parse_instant(Some(bound), 0).unwrap_err().code(),
            2,
            "{bound}"
        );
    }
    assert_eq!(parse_relative("7д"), None);
    assert_eq!(parse_relative(""), None);
    assert_eq!(parse_relative("d"), None);
}

#[test]
fn a_span_is_a_whole_non_negative_number_and_a_known_unit() {
    assert_eq!(parse_relative("30s"), Some(30_000));
    assert_eq!(parse_relative("15m"), Some(900_000));
    assert_eq!(parse_relative("24h"), Some(86_400_000));
    assert_eq!(parse_relative("7d"), Some(604_800_000));
    assert_eq!(parse_relative("0d"), Some(0));
    // A negative span would name a time in the future.
    assert_eq!(parse_relative("-5d"), None);
    assert_eq!(parse_instant(Some("-5d"), 0).unwrap_err().code(), 2);
    assert_eq!(parse_relative("7w"), None);
    assert_eq!(parse_relative("1.5h"), None);
    // Overflow is refused rather than wrapped.
    assert_eq!(parse_relative("9223372036854775807d"), None);
}

#[test]
fn an_unparseable_bound_is_a_usage_error() {
    assert_eq!(
        parse_instant(Some("last tuesday"), 0).unwrap_err().code(),
        2
    );
}

use super::*;

fn scanned(text: &str) -> (u8, u8, u8, u8) {
    let mut found = Volatile::default();
    scan_volatile(text.as_bytes(), &mut found);
    (found.timestamps, found.dates, found.uuids, found.jwts)
}

const UUID: &str = "123e4567-e89b-12d3-a456-426614174000";
const NOTHING: (u8, u8, u8, u8) = (0, 0, 0, 0);

#[test]
fn a_date_is_ten_characters_naming_a_day_that_can_exist() {
    let one = (0, 1, 0, 0);
    for (text, expected) in [
        ("2026-11-20", one),
        ("2026-11-2", NOTHING),
        ("2026-11-201", NOTHING),
        ("2026-01-01", one),
        ("2026-12-31", one),
        ("2026-00-10", NOTHING),
        ("2026-13-10", NOTHING),
        ("2026-10-00", NOTHING),
        ("2026-10-32", NOTHING),
        ("2026/11/20", NOTHING),
        ("v2026-11-20", NOTHING),
        ("12026-11-20", NOTHING),
        ("(2026-11-20)", one),
        ("", NOTHING),
    ] {
        assert_eq!(scanned(text), expected, "{text:?}");
    }
}

#[test]
fn a_time_counts_only_straight_after_a_date_and_only_whole() {
    let stamp = (1, 0, 0, 0);
    let date = (0, 1, 0, 0);
    for (text, expected) in [
        ("2026-11-20T10:15:00", stamp),
        ("2026-11-20t10:15:00", stamp),
        ("2026-11-20 10:15:00", stamp),
        ("2026-11-20T10:15:00.123Z", stamp),
        ("2026-11-20T10:15:0", date),
        ("2026-11-20T10:15", date),
        ("2026-11-20_10:15:00", date),
        ("10:15:00", NOTHING),
    ] {
        assert_eq!(scanned(text), expected, "{text:?}");
    }
}

#[test]
fn a_uuid_is_thirty_six_characters_with_its_dashes_in_place() {
    let one = (0, 0, 1, 0);
    assert_eq!(scanned(UUID), one);
    assert_eq!(scanned(&UUID.to_uppercase()), one);
    assert_eq!(scanned(&UUID[..35]), NOTHING);
    assert_eq!(scanned(&format!("{UUID}0")), NOTHING);
    assert_eq!(scanned(&format!("{UUID}.")), one);
    assert_eq!(scanned(&format!("x{UUID}")), NOTHING);
    assert_eq!(scanned(&UUID.replace('-', "0")), NOTHING);
    assert_eq!(scanned(&UUID.replace('e', "g")), NOTHING);
}

#[test]
fn a_token_is_three_dotted_runs_of_at_least_ten() {
    let one = (0, 0, 0, 1);
    for (text, expected) in [
        ("eyJhbGciOi.eyJzdWIiOi.c2lnbmF0dX", one),
        ("eyJhbGciO.eyJzdWIiOi.c2lnbmF0dX", NOTHING),
        ("eyJhbGciOi.eyJzdWIiO.c2lnbmF0dX", NOTHING),
        ("eyJhbGciOi.eyJzdWIiOi.c2lnbmF0d", NOTHING),
        ("eyJhbGciOi.eyJzdWIiOi", NOTHING),
        ("abJhbGciOi.eyJzdWIiOi.c2lnbmF0dX", NOTHING),
        ("Bearer eyJhbGciOi.eyJz_WIiOi.c2ln-mF0dX,", one),
    ] {
        assert_eq!(scanned(text), expected, "{text:?}");
    }
}

#[test]
fn every_value_is_counted_once_and_the_count_does_not_wrap() {
    assert_eq!(
        scanned(&format!("2026-11-20T10:15:00Z {UUID} 2026-11-21")),
        (1, 1, 1, 0)
    );
    assert_eq!(scanned(&"2026-11-20 ".repeat(300)), (0, 255, 0, 0));
}

//! `--since` and `--until`.

use crate::error::CliError;

/// Parse a window bound.
///
/// Three spellings, because the three questions asked of this are different:
/// `1700000000000` when copying a timestamp out of a row, `2026-08-28` when
/// looking at a day, and `7d` when asking what happened recently.
pub(super) fn parse_instant(value: Option<&str>, default: i64) -> Result<i64, CliError> {
    let Some(value) = value.map(str::trim).filter(|v| !v.is_empty()) else {
        return Ok(default);
    };

    if let Ok(millis) = value.parse::<i64>() {
        return Ok(millis);
    }
    if let Some(ago) = parse_relative(value) {
        return Ok(now_ms().saturating_sub(ago));
    }
    if let Some(millis) = parse_date(value) {
        return Ok(millis);
    }
    Err(CliError::Usage(format!(
        "'{value}' is not a time: use epoch milliseconds, YYYY-MM-DD, or a span like 7d"
    )))
}

/// `30s`, `15m`, `24h`, `7d` as milliseconds.
pub(super) fn parse_relative(value: &str) -> Option<i64> {
    // The unit is the last *character*. Cutting one byte off the end is not
    // the same thing: `7д` ends in a two-byte character, the cut lands inside
    // it, and `split_at` panics — on a command-line argument.
    let (at, _) = value.char_indices().next_back()?;
    let (digits, unit) = value.split_at(at);
    let amount: i64 = digits.parse().ok()?;
    // A span is how long ago. `-5d` would otherwise be five days from now.
    if amount < 0 {
        return None;
    }
    let scale = match unit {
        "s" => 1_000,
        "m" => 60_000,
        "h" => 3_600_000,
        "d" => 86_400_000,
        _ => return None,
    };
    amount.checked_mul(scale)
}

/// `YYYY-MM-DD` as milliseconds since the epoch, UTC midnight.
pub(super) fn parse_date(value: &str) -> Option<i64> {
    let mut parts = value.split('-');
    let year: i64 = parts.next()?.parse().ok()?;
    let month: i64 = parts.next()?.parse().ok()?;
    let day: i64 = parts.next()?.parse().ok()?;
    if parts.next().is_some() || !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    Some(days_from_civil(year, month, day) * 86_400_000)
}

/// Days from 1970-01-01 to `y-m-d`, by Howard Hinnant's civil-date algorithm.
///
/// Written out rather than pulled in as a dependency: this is the only date
/// arithmetic in the CLI, and a calendar crate is a large surface to carry for
/// one function whose correctness is checkable against known dates in a test.
fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let year = year - i64::from(month <= 2);
    let era = if year >= 0 { year } else { year - 399 } / 400;
    let year_of_era = year - era * 400;
    let day_of_year = (153 * (month + if month > 2 { -3 } else { 9 }) + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

/// Wall clock in milliseconds, or zero if the clock is before the epoch.
pub(super) fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

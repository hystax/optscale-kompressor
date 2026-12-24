//! Values that change on every request: dates, times, UUIDs and tokens.

use kompressor_stats::context::Volatile;

fn digits(bytes: &[u8]) -> bool {
    !bytes.is_empty() && bytes.iter().all(u8::is_ascii_digit)
}

pub(super) fn two(bytes: &[u8]) -> u32 {
    u32::from(bytes[0] - b'0') * 10 + u32::from(bytes[1] - b'0')
}

/// `YYYY-MM-DD` at the start of `at`, with a month and a day that exist.
fn is_date(at: &[u8]) -> bool {
    at.len() >= 10
        && digits(&at[0..4])
        && at[4] == b'-'
        && digits(&at[5..7])
        && at[7] == b'-'
        && digits(&at[8..10])
        && (1..=12).contains(&two(&at[5..7]))
        && (1..=31).contains(&two(&at[8..10]))
}

/// `[Tt ]HH:MM:SS` at the start of `at`.
fn is_time(at: &[u8]) -> bool {
    at.len() >= 9
        && matches!(at[0], b'T' | b't' | b' ')
        && digits(&at[1..3])
        && at[3] == b':'
        && digits(&at[4..6])
        && at[6] == b':'
        && digits(&at[7..9])
}

/// An 8-4-4-4-12 run of hex digits at the start of `at`.
fn is_uuid(at: &[u8]) -> bool {
    at.len() >= 36
        && at[..36].iter().enumerate().all(|(index, byte)| {
            if matches!(index, 8 | 13 | 18 | 23) {
                *byte == b'-'
            } else {
                byte.is_ascii_hexdigit()
            }
        })
        && at.get(36).is_none_or(|next| !next.is_ascii_alphanumeric())
}

fn base64url(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_'
}

/// `eyJ…` followed by two more dot-separated base64url runs. Returns its
/// length, so the scan can step over it.
fn jwt_len(at: &[u8]) -> Option<usize> {
    if !at.starts_with(b"eyJ") {
        return None;
    }
    let mut position = 0;
    for part in 0..3 {
        let run = at[position..]
            .iter()
            .take_while(|byte| base64url(**byte))
            .count();
        if run < 10 {
            return None;
        }
        position += run;
        if part < 2 {
            if at.get(position) != Some(&b'.') {
                return None;
            }
            position += 1;
        }
    }
    Some(position)
}

fn bump(count: &mut u8) {
    *count = count.saturating_add(1);
}

/// Count the volatile-looking values in `text`. By byte shape rather than by
/// pattern, so the cost is one pass and nothing is compiled.
pub(super) fn scan_volatile(text: &[u8], into: &mut Volatile) {
    let mut index = 0;
    while index < text.len() {
        let at = &text[index..];
        let boundary = index == 0 || !text[index - 1].is_ascii_alphanumeric();
        if boundary && at[0].is_ascii_digit() && is_date(at) {
            if is_time(&at[10..]) {
                bump(&mut into.timestamps);
                index += 19;
                continue;
            }
            if at.get(10).is_none_or(|next| !next.is_ascii_digit()) {
                bump(&mut into.dates);
                index += 10;
                continue;
            }
        }
        if boundary && at[0].is_ascii_hexdigit() && is_uuid(at) {
            bump(&mut into.uuids);
            index += 36;
            continue;
        }
        if boundary && let Some(length) = jwt_len(at) {
            bump(&mut into.jwts);
            index += length;
            continue;
        }
        index += 1;
    }
}

#[cfg(test)]
#[path = "volatile_tests.rs"]
mod tests;

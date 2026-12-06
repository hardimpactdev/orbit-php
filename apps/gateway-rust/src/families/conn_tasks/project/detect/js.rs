//! The JavaScript behaviour the TypeScript inspection relied on: `String.prototype.localeCompare` (ICU root collation) for the
//! orders it stored, and `Date.parse` for registry and exception dates.

use std::cmp::Ordering;

/// Printable ASCII in ICU root order (measured with Deno's `localeCompare`); a letter's two cases share one primary weight.
const ASCII_ORDER: &str = " _-,;:!?.'\"()[]{}@*/\\&#%`^+<=>|~$0123456789aAbBcCdDeEfFgGhHiIjJkKlLmMnNoOpPqQrRsStTuUvVwWxXyYzZ";

fn primary(c: char) -> u32 {
    if c.is_ascii_alphabetic() {
        let lower = c.to_ascii_lowercase();
        return ASCII_ORDER.find(lower).map_or(0, |index| index as u32);
    }
    match ASCII_ORDER.find(c) {
        Some(index) if c.is_ascii() => index as u32,
        // Outside printable ASCII: after it, by code point. Package names and repository paths stay in ASCII.
        _ => 1_000 + c as u32,
    }
}

/// `a.localeCompare(b)` for the ASCII text inspection sorts: primary weights first, then lowercase before uppercase.
pub(crate) fn locale_compare(a: &str, b: &str) -> Ordering {
    let order = a.chars().map(primary).cmp(b.chars().map(primary));
    if order != Ordering::Equal {
        return order;
    }
    a.chars()
        .map(|c| c.is_ascii_uppercase())
        .cmp(b.chars().map(|c| c.is_ascii_uppercase()))
}

/// `Date.parse` for the ISO 8601 forms registries and records use, in milliseconds since the epoch. A date-time without an offset
/// counts as UTC (the Swamp Node ran in UTC). Other text is `NaN`, here `None`.
pub(crate) fn date_parse(text: &str) -> Option<i64> {
    let bytes = text.as_bytes();
    let mut index = 0;
    let digits = |index: &mut usize, count: usize| -> Option<i64> {
        let slice = bytes.get(*index..*index + count)?;
        if !slice.iter().all(u8::is_ascii_digit) {
            return None;
        }
        *index += count;
        std::str::from_utf8(slice).ok()?.parse().ok()
    };
    let expect = |index: &mut usize, byte: u8| -> bool {
        if bytes.get(*index) == Some(&byte) {
            *index += 1;
            true
        } else {
            false
        }
    };
    let year = match bytes.first() {
        Some(b'+') | Some(b'-') => {
            let negative = bytes[0] == b'-';
            index = 1;
            let year = digits(&mut index, 6)?;
            if negative && year == 0 {
                return None;
            }
            if negative { -year } else { year }
        }
        _ => digits(&mut index, 4)?,
    };
    let (mut month, mut day) = (1, 1);
    if expect(&mut index, b'-') {
        month = digits(&mut index, 2)?;
        if expect(&mut index, b'-') {
            day = digits(&mut index, 2)?;
        }
    }
    let (mut hour, mut minute, mut second, mut millis) = (0, 0, 0, 0);
    let mut offset_minutes = 0;
    if expect(&mut index, b'T') || expect(&mut index, b't') || expect(&mut index, b' ') {
        hour = digits(&mut index, 2)?;
        if !expect(&mut index, b':') {
            return None;
        }
        minute = digits(&mut index, 2)?;
        if expect(&mut index, b':') {
            second = digits(&mut index, 2)?;
            if expect(&mut index, b'.') || expect(&mut index, b',') {
                let start = index;
                while bytes.get(index).is_some_and(u8::is_ascii_digit) {
                    index += 1;
                }
                let fraction = &text[start..index];
                if fraction.is_empty() {
                    return None;
                }
                millis = format!("{:0<3}", &fraction[..fraction.len().min(3)])
                    .parse()
                    .ok()?;
            }
        }
        match bytes.get(index) {
            Some(b'Z') | Some(b'z') => index += 1,
            Some(&sign @ (b'+' | b'-')) => {
                index += 1;
                let hours = digits(&mut index, 2)?;
                expect(&mut index, b':');
                let minutes = digits(&mut index, 2)?;
                offset_minutes = (hours * 60 + minutes) * if sign == b'+' { 1 } else { -1 };
            }
            _ => {}
        }
    }
    if index != bytes.len()
        || !(1..=12).contains(&month)
        // V8 accepts any day up to 31 and rolls an overflow into the next month (2026-02-30 is March 2).
        || !(1..=31).contains(&day)
        || hour > 24
        || minute > 59
        || second > 59
        || (hour == 24 && (minute, second, millis) != (0, 0, 0))
    {
        return None;
    }
    let days = days_from_civil(year, month, day);
    Some(((days * 24 + hour) * 60 + minute - offset_minutes) * 60_000 + second * 1_000 + millis)
}

/// Days since 1970-01-01 of a proleptic Gregorian date (Howard Hinnant's algorithm).
fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = year.div_euclid(400);
    let yoe = year - era * 400;
    let mp = (month + 9) % 12;
    let doy = (153 * mp + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// `new Date(ms).toISOString()`.
pub(crate) fn iso_string(ms: i64) -> String {
    let days = ms.div_euclid(86_400_000);
    let rest = ms.rem_euclid(86_400_000);
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}.{:03}Z",
        rest / 3_600_000,
        rest / 60_000 % 60,
        rest / 1_000 % 60,
        rest % 1_000
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sorts_like_locale_compare() {
        let mut names = [
            "ab-", "Ab", "a2", "a.b", "aB", "a10", "a-b", "ab", "a_b", "a1", "A", "a",
        ];
        names.sort_by(|a, b| locale_compare(a, b));
        assert_eq!(
            names,
            [
                "a", "A", "a_b", "a-b", "a.b", "a1", "a10", "a2", "ab", "aB", "Ab", "ab-"
            ]
        );
    }

    #[test]
    fn parses_iso_dates_as_date_parse_does() {
        assert_eq!(date_parse("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(
            date_parse("2024-05-17T10:31:39+00:00"),
            Some(1_715_941_899_000)
        );
        assert_eq!(
            date_parse("2024-05-17T12:31:39.5+02:00"),
            Some(1_715_941_899_500)
        );
        assert_eq!(date_parse("2024-05-17"), Some(1_715_904_000_000));
        assert_eq!(date_parse("2024-02-30"), Some(1_709_251_200_000));
        assert_eq!(date_parse("2024-02-32"), None);
        assert_eq!(date_parse("yesterday"), None);
        assert_eq!(iso_string(1_715_941_899_500), "2024-05-17T10:31:39.500Z");
    }
}

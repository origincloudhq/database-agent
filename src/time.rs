//! The times the service sends: RFC 3339 in UTC.

use std::time::{Duration, SystemTime};

/// `YYYY-MM-DDTHH:MM:SS`, an optional fraction, and `Z` or `+00:00`; from 1970 on.
pub fn parse_utc(text: &str) -> Option<SystemTime> {
    let rest = text
        .strip_suffix('Z')
        .or_else(|| text.strip_suffix("+00:00"))?;
    let (seconds, fraction) = rest
        .split_once('.')
        .map_or((rest, None), |(s, f)| (s, Some(f)));
    if fraction.is_some_and(|f| f.is_empty() || !f.bytes().all(|b| b.is_ascii_digit())) {
        return None;
    }
    let shape = b"dddd-dd-ddTdd:dd:dd";
    if seconds.len() != shape.len()
        || !seconds.bytes().zip(shape).all(|(b, &s)| match s {
            b'd' => b.is_ascii_digit(),
            s => b == s,
        })
    {
        return None;
    }
    let number = |from: usize, to: usize| seconds[from..to].parse::<u64>().ok();
    let (year, month, day) = (number(0, 4)?, number(5, 7)?, number(8, 10)?);
    let (hour, minute, second) = (number(11, 13)?, number(14, 16)?, number(17, 19)?);
    let leap = year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
    let length = match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => 28 + u64::from(leap),
        _ => return None,
    };
    if year < 1970 || day == 0 || day > length || hour > 23 || minute > 59 || second > 60 {
        return None;
    }
    // Days since 1970-01-01, with the year counted from March, so that the leap
    // day is its last.
    let y = if month <= 2 { year - 1 } else { year };
    let of_year = (153 * ((month + 9) % 12) + 2) / 5 + day - 1;
    let of_era = (y % 400) * 365 + (y % 400) / 4 - (y % 400) / 100 + of_year;
    let days = (y / 400) * 146_097 + of_era - 719_468;
    let since = days * 86_400 + hour * 3600 + minute * 60 + second;
    SystemTime::UNIX_EPOCH.checked_add(Duration::from_secs(since))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn seconds(text: &str) -> Option<u64> {
        parse_utc(text).map(|t| t.duration_since(SystemTime::UNIX_EPOCH).unwrap().as_secs())
    }

    #[test]
    fn reads_utc_times() {
        assert_eq!(seconds("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(seconds("2000-02-29T12:34:56Z"), Some(951_827_696));
        assert_eq!(seconds("2027-01-26T09:30:00Z"), Some(1_800_955_800));
        assert_eq!(
            seconds("2027-01-26T09:30:00.123+00:00"),
            Some(1_800_955_800)
        );
        for bad in [
            "",
            "2027-01-26",
            "2027-01-26T09:30:00",
            "2027-01-26T09:30:00+01:00",
            "2027-02-29T00:00:00Z",
            "2027-13-01T00:00:00Z",
            "2027-01-26T24:00:00Z",
            "2027-01-26 09:30:00Z",
            "+027-01-26T09:30:00Z",
            "2027-01-26T09:30:00.Z",
        ] {
            assert_eq!(seconds(bad), None, "{bad}");
        }
    }
}

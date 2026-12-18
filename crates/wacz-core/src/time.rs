//! Timestamp parsing to microseconds since the Unix epoch (DuckDB's TIMESTAMP).

/// Days since 1970-01-01 for a proleptic Gregorian date (Howard Hinnant's
/// `days_from_civil`).
fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146097 + doe - 719468
}

fn micros(y: i64, mo: i64, d: i64, h: i64, mi: i64, s: i64, us: i64) -> Option<i64> {
    let valid = (1..=12).contains(&mo)
        && (1..=31).contains(&d)
        && (0..=23).contains(&h)
        && (0..=59).contains(&mi)
        && (0..=60).contains(&s);
    if !valid {
        return None;
    }
    let days = days_from_civil(y, mo, d);
    Some(((days * 86400 + h * 3600 + mi * 60 + s) * 1_000_000) + us)
}

fn num(s: &str) -> Option<i64> {
    if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    s.parse().ok()
}

/// Parse a CDX timestamp (`YYYYMMDDhhmmss`, possibly shorter, possibly with
/// extra sub-second digits). Missing trailing fields default to their minimum,
/// as in the Wayback convention.
pub fn parse_cdx_ts(ts: &str) -> Option<i64> {
    if ts.len() < 4 || !ts.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let field = |a: usize, b: usize, default: i64| -> i64 {
        ts.get(a..b).and_then(num).unwrap_or(default)
    };
    let us = ts.get(14..).filter(|f| !f.is_empty()).map(|frac| {
        let digits: String = frac.chars().take(6).collect();
        let n = num(&digits).unwrap_or(0);
        n * 10i64.pow(6 - digits.len() as u32)
    });
    micros(
        field(0, 4, 1970),
        field(4, 6, 1),
        field(6, 8, 1),
        field(8, 10, 0),
        field(10, 12, 0),
        field(12, 14, 0),
        us.unwrap_or(0),
    )
}

/// Parse an ISO 8601 / RFC 3339 timestamp as written in `pages.jsonl`
/// (`2024-01-01T12:00:00Z`, optional fractional seconds, optional offset).
pub fn parse_iso_ts(s: &str) -> Option<i64> {
    let s = s.trim();
    let (date, rest) = s.split_once(['T', ' ']).unwrap_or((s, ""));
    let mut dp = date.splitn(3, '-');
    let (y, mo, d) = (num(dp.next()?)?, num(dp.next()?)?, num(dp.next()?)?);
    if rest.is_empty() {
        return micros(y, mo, d, 0, 0, 0, 0);
    }
    // Split off a zone designator: Z, +hh:mm, -hh:mm.
    let (clock, offset_secs) = if let Some(c) = rest.strip_suffix(['Z', 'z']) {
        (c, 0)
    } else if let Some(i) = rest.rfind(['+', '-']) {
        let (c, z) = rest.split_at(i);
        let sign = if z.starts_with('-') { -1 } else { 1 };
        let z = z[1..].replace(':', "");
        let hh = num(z.get(0..2)?)?;
        let mm = z.get(2..4).and_then(num).unwrap_or(0);
        (c, sign * (hh * 3600 + mm * 60))
    } else {
        (rest, 0)
    };
    let (hms, frac) = clock.split_once('.').unwrap_or((clock, ""));
    let mut tp = hms.splitn(3, ':');
    let h = num(tp.next()?)?;
    let mi = tp.next().map(num).unwrap_or(Some(0))?;
    let sec = tp.next().map(num).unwrap_or(Some(0))?;
    let us = if frac.is_empty() {
        0
    } else {
        let digits: String = frac.chars().take(6).collect();
        num(&digits)? * 10i64.pow(6 - digits.len() as u32)
    };
    micros(y, mo, d, h, mi, sec, us).map(|t| t - offset_secs * 1_000_000)
}

#[cfg(test)]
mod tests {
    use super::*;

    const T: i64 = 1_704_110_400_000_000; // 2024-01-01T12:00:00Z

    #[test]
    fn cdx() {
        assert_eq!(parse_cdx_ts("20240101120000"), Some(T));
        assert_eq!(parse_cdx_ts("2024010112"), Some(T));
        assert_eq!(parse_cdx_ts("20240101120000123"), Some(T + 123_000));
        assert_eq!(parse_cdx_ts("1970"), Some(0));
        assert_eq!(parse_cdx_ts("abc"), None);
        assert_eq!(parse_cdx_ts("20241301000000"), None);
    }

    #[test]
    fn iso() {
        assert_eq!(parse_iso_ts("2024-01-01T12:00:00Z"), Some(T));
        assert_eq!(parse_iso_ts("2024-01-01T12:00:00.5Z"), Some(T + 500_000));
        assert_eq!(parse_iso_ts("2024-01-01T13:00:00+01:00"), Some(T));
        assert_eq!(parse_iso_ts("2024-01-01T07:00:00-05:00"), Some(T));
        assert_eq!(parse_iso_ts("2024-01-01"), Some(T - 12 * 3600 * 1_000_000));
        assert_eq!(parse_iso_ts("nope"), None);
    }
}

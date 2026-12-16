//! Forgiving accessors for JSON from public feeds.
//!
//! Government and community feeds change field types without notice: a
//! number becomes a string, "10+" shows up in a visibility field, a time is
//! an epoch one day and ISO 8601 the next. Parsers read through these
//! helpers so one odd field skips a value, not the whole feed.

use serde_json::Value;

/// A number, or a string holding one ("12", "10+", " 3.5 ").
pub fn num(v: Option<&Value>) -> Option<f64> {
    match v? {
        Value::Number(n) => n.as_f64(),
        Value::String(s) => s
            .trim()
            .trim_end_matches('+')
            .trim_start_matches('P')
            .parse()
            .ok(),
        _ => None,
    }
    .filter(|f: &f64| f.is_finite())
}

pub fn int(v: Option<&Value>) -> Option<i64> {
    num(v).map(|f| f.round() as i64)
}

/// A non-empty, trimmed string. Numbers are rendered as strings.
pub fn string(v: Option<&Value>) -> Option<String> {
    let s = match v? {
        Value::String(s) => s.trim().to_string(),
        Value::Number(n) => n.to_string(),
        _ => return None,
    };
    (!s.is_empty()).then_some(s)
}

/// Unix seconds from an epoch number (seconds or milliseconds) or an ISO
/// 8601 / "YYYY-MM-DD HH:MM:SS" UTC string.
pub fn time(v: Option<&Value>) -> Option<i64> {
    match v? {
        Value::Number(n) => {
            let t = n.as_f64()?;
            Some(if t > 1e11 {
                (t / 1000.0) as i64
            } else {
                t as i64
            })
        }
        Value::String(s) => parse_iso8601(s).or_else(|| s.trim().parse::<i64>().ok()),
        _ => None,
    }
}

/// Parses `2026-12-15T20:38:45Z`, `2026-12-15 20:38:45`, with optional
/// fractional seconds and a `Z` or `+00:00` suffix. Other offsets are applied.
pub fn parse_iso8601(s: &str) -> Option<i64> {
    let s = s.trim();
    let b = s.as_bytes();
    if b.len() < 16 || b[4] != b'-' || b[7] != b'-' || !(b[10] == b'T' || b[10] == b' ') {
        return None;
    }
    let p = |r: std::ops::Range<usize>| s.get(r)?.parse::<i64>().ok();
    let (y, mo, d, h, mi) = (p(0..4)?, p(5..7)?, p(8..10)?, p(11..13)?, p(14..16)?);
    let mut rest = &s[16..];
    let mut sec = 0;
    if let Some(r) = rest.strip_prefix(':') {
        sec = r.get(0..2)?.parse().ok()?;
        rest = &r[2..];
    }
    if let Some(r) = rest.strip_prefix('.') {
        rest = r.trim_start_matches(|c: char| c.is_ascii_digit());
    }
    let offset = match rest {
        "" | "Z" | "z" | "+00:00" | "UTC" | " UTC" => 0,
        r if (r.starts_with('+') || r.starts_with('-')) && r.len() >= 6 => {
            let sign = if r.starts_with('-') { -1 } else { 1 };
            sign * (r.get(1..3)?.parse::<i64>().ok()? * 3600
                + r.get(4..6)?.parse::<i64>().ok()? * 60)
        }
        _ => return None,
    };
    if !(1..=12).contains(&mo) || !(1..=31).contains(&d) || h > 23 || mi > 59 || sec > 60 {
        return None;
    }
    Some(days_from_civil(y, mo, d) * 86_400 + h * 3600 + mi * 60 + sec - offset)
}

/// Days since 1970-01-01 (Howard Hinnant's algorithm).
fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// An altitude in feet from the many ways feeds write one: 35000, "35000",
/// "FL350", 350 (hundreds of feet), "SFC". `hundreds_below` decides when a
/// bare number is in hundreds of feet: values under it are scaled by 100.
pub fn altitude_ft(v: Option<&Value>, hundreds_below: f64) -> Option<i32> {
    let v = v?;
    if let Value::String(s) = v {
        let u = s.trim().to_ascii_uppercase();
        if u == "SFC" || u == "SURFACE" || u == "GND" || u == "GROUND" {
            return Some(0);
        }
        if let Some(fl) = u.strip_prefix("FL") {
            return fl.trim().parse::<f64>().ok().map(|f| (f * 100.0) as i32);
        }
    }
    let n = num(Some(v))?;
    Some(if n < hundreds_below {
        (n * 100.0).round() as i32
    } else {
        n.round() as i32
    })
}

/// FNV-1a: a stable, dependency-free id for records that lack one.
pub fn stable_id(parts: &[&str]) -> String {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for p in parts {
        for b in p.bytes().chain(std::iter::once(0x1f)) {
            h ^= u64::from(b);
            h = h.wrapping_mul(0x0100_0000_01b3);
        }
    }
    format!("{h:016x}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn numbers_in_strings() {
        assert_eq!(num(Some(&json!("10+"))), Some(10.0));
        assert_eq!(num(Some(&json!(" 3.5 "))), Some(3.5));
        assert_eq!(num(Some(&json!("P6"))), Some(6.0));
        assert_eq!(num(Some(&json!("VRB"))), None);
        assert_eq!(num(Some(&json!(null))), None);
        assert_eq!(num(None), None);
    }

    #[test]
    fn times() {
        assert_eq!(parse_iso8601("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(parse_iso8601("2026-12-15T20:38:45Z"), Some(1_797_367_125));
        assert_eq!(parse_iso8601("2026-12-15 20:38:45"), Some(1_797_367_125));
        assert_eq!(
            parse_iso8601("2026-12-15T20:38:45.123Z"),
            Some(1_797_367_125)
        );
        assert_eq!(
            parse_iso8601("2026-12-15T12:38:45-08:00"),
            Some(1_797_367_125)
        );
        assert_eq!(parse_iso8601("2026-12-15T20:38Z"), Some(1_797_367_080));
        assert_eq!(parse_iso8601("yesterday"), None);
        assert_eq!(
            time(Some(&json!(1_797_367_125_000_i64))),
            Some(1_797_367_125)
        );
        assert_eq!(time(Some(&json!(1_797_367_125))), Some(1_797_367_125));
        assert_eq!(time(Some(&json!("1797367125"))), Some(1_797_367_125));
    }

    #[test]
    fn altitudes() {
        assert_eq!(altitude_ft(Some(&json!("FL350")), 1000.0), Some(35_000));
        assert_eq!(altitude_ft(Some(&json!("SFC")), 1000.0), Some(0));
        assert_eq!(altitude_ft(Some(&json!(350)), 1000.0), Some(35_000));
        assert_eq!(altitude_ft(Some(&json!(35000)), 1000.0), Some(35_000));
        assert_eq!(altitude_ft(Some(&json!("240")), 1000.0), Some(24_000));
        assert_eq!(altitude_ft(Some(&json!(500)), 0.0), Some(500));
    }

    #[test]
    fn ids_are_stable_and_distinct() {
        assert_eq!(stable_id(&["a", "b"]), stable_id(&["a", "b"]));
        assert_ne!(stable_id(&["ab", ""]), stable_id(&["a", "b"]));
    }
}

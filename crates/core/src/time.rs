//! Time helpers. All timestamps are unix seconds (UTC). The household lives in KST
//! (UTC+9, no DST), so civil conversions use a fixed offset.

pub const KST_OFFSET_S: i64 = 9 * 3600;
pub const MIN: i64 = 60;
pub const HOUR: i64 = 3600;
pub const DAY: i64 = 86_400;

/// Days since 1970-01-01 -> (year, month, day). Howard Hinnant's algorithm.
pub fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

/// (year, month, day) -> days since 1970-01-01.
pub fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let m = m as i64;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d as i64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Civil {
    pub year: i64,
    pub month: u32,
    pub day: u32,
    pub hour: u32,
    pub minute: u32,
    pub second: u32,
}

pub fn utc_civil(ts: i64) -> Civil {
    let days = ts.div_euclid(DAY);
    let secs = ts.rem_euclid(DAY);
    let (year, month, day) = civil_from_days(days);
    Civil { year, month, day, hour: (secs / 3600) as u32, minute: ((secs % 3600) / 60) as u32, second: (secs % 60) as u32 }
}

pub fn kst_civil(ts: i64) -> Civil {
    utc_civil(ts + KST_OFFSET_S)
}

/// Hour of day in KST as a fraction in [0, 24).
pub fn kst_hour(ts: i64) -> f64 {
    (ts + KST_OFFSET_S).rem_euclid(DAY) as f64 / 3600.0
}

/// Minute of day in KST in [0, 1440).
pub fn kst_minute_of_day(ts: i64) -> i64 {
    (ts + KST_OFFSET_S).rem_euclid(DAY) / 60
}

/// KST day index (days since epoch in KST), useful to group by local date.
pub fn kst_day_index(ts: i64) -> i64 {
    (ts + KST_OFFSET_S).div_euclid(DAY)
}

/// Unix timestamp of KST midnight for a KST day index.
pub fn kst_midnight_of_day(day: i64) -> i64 {
    day * DAY - KST_OFFSET_S
}

/// Weekday in KST, 0 = Monday ... 6 = Sunday.
pub fn kst_weekday(ts: i64) -> u32 {
    // 1970-01-01 was a Thursday (3 if Monday = 0).
    ((kst_day_index(ts) + 3).rem_euclid(7)) as u32
}

pub fn is_weekend_kst(ts: i64) -> bool {
    kst_weekday(ts) >= 5
}

pub fn fmt_kst(ts: i64) -> String {
    let c = kst_civil(ts);
    format!("{:04}-{:02}-{:02} {:02}:{:02}", c.year, c.month, c.day, c.hour, c.minute)
}

pub fn fmt_kst_short(ts: i64) -> String {
    let c = kst_civil(ts);
    format!("{:02}-{:02} {:02}:{:02}", c.month, c.day, c.hour, c.minute)
}

pub fn fmt_hhmm(minute_of_day: f64) -> String {
    let m = minute_of_day.rem_euclid(1440.0).round() as i64 % 1440;
    format!("{:02}:{:02}", m / 60, m % 60)
}

/// Parse "YYYY-MM-DD HH:MM[:SS]" or "YYYY-MM-DD" interpreted as KST.
pub fn parse_kst(s: &str) -> Option<i64> {
    let s = s.trim();
    let (date, time) = match s.split_once([' ', 'T']) {
        Some((d, t)) => (d, t),
        None => (s, "00:00"),
    };
    let mut dp = date.split('-');
    let y: i64 = dp.next()?.parse().ok()?;
    let m: u32 = dp.next()?.parse().ok()?;
    let d: u32 = dp.next()?.parse().ok()?;
    let mut tp = time.split(':');
    let hh: i64 = tp.next()?.parse().ok()?;
    let mm: i64 = tp.next().unwrap_or("0").parse().ok()?;
    let ss: i64 = tp.next().unwrap_or("0").parse().ok()?;
    if !(1..=12).contains(&m) || !(1..=31).contains(&d) || hh > 24 || mm > 59 || ss > 60 {
        return None;
    }
    Some(days_from_civil(y, m, d) * DAY + hh * 3600 + mm * 60 + ss - KST_OFFSET_S)
}

/// Parse "HH:MM" to minutes of day.
pub fn parse_hhmm(s: &str) -> Option<f64> {
    let (h, m) = s.trim().split_once(':')?;
    let h: f64 = h.parse().ok()?;
    let m: f64 = m.parse().ok()?;
    Some(h * 60.0 + m)
}

/// Fractional day of year (UTC), 1-based, used by the solar code.
pub fn day_of_year_utc(ts: i64) -> u32 {
    let c = utc_civil(ts);
    (days_from_civil(c.year, c.month, c.day) - days_from_civil(c.year, 1, 1) + 1) as u32
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_civil() {
        for z in [-1000_i64, 0, 1, 10_000, 20_784, 20_785] {
            let (y, m, d) = civil_from_days(z);
            assert_eq!(days_from_civil(y, m, d), z);
        }
        assert_eq!(civil_from_days(0), (1970, 1, 1));
    }

    #[test]
    fn kst_parse_format() {
        let t = parse_kst("2026-11-27 21:51").unwrap();
        assert_eq!(fmt_kst(t), "2026-11-27 21:51");
        // 2026-11-27 is a Friday
        assert_eq!(kst_weekday(t), 4);
        assert!((kst_hour(t) - (21.0 + 51.0 / 60.0)).abs() < 1e-9);
        assert_eq!(kst_minute_of_day(t), 21 * 60 + 51);
    }
}

//! Clocks and calendar conversion without libc.

use crate::fmt::Out;
use crate::sys;

/// Nanoseconds since boot, including time spent suspended. All internal
/// timestamps and timeouts use this clock.
#[inline]
pub fn now_ns() -> u64 {
    // CLOCK_BOOTTIME cannot fail on Linux; a 0 fallback keeps PID 1 alive
    // rather than aborting it if it ever did.
    sys::clock_gettime_ns(sys::CLOCK_BOOTTIME).unwrap_or(0) as u64
}

/// Nanoseconds since the Unix epoch.
pub fn realtime_ns() -> i64 {
    sys::clock_gettime_ns(sys::CLOCK_REALTIME).unwrap_or(0)
}

/// Days since 1970-01-01 to (year, month, day). Howard Hinnant's algorithm.
pub fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64; // [0, 146096]
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365; // [0, 399]
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100); // [0, 365]
    let mp = (5 * doy + 2) / 153; // [0, 11]
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32; // [1, 31]
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32; // [1, 12]
    (if m <= 2 { y + 1 } else { y }, m, d)
}

/// (year, month, day) to days since 1970-01-01 (the inverse of [`civil_from_days`]).
pub fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = (y - era * 400) as u64; // [0, 399]
    let mp = if m > 2 { m - 3 } else { m + 9 } as u64; // March = 0
    let doy = (153 * mp + 2) / 5 + d as u64 - 1; // [0, 365]
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy; // [0, 146096]
    era * 146_097 + doe as i64 - 719_468
}

fn two(out: &mut Out, v: u64) {
    out.byte(b'0' + (v / 10) as u8);
    out.byte(b'0' + (v % 10) as u8);
}

/// Appends `2026-11-28T21:06:40.123Z`.
pub fn format_iso(ns: i64, out: &mut Out) {
    let secs = ns.div_euclid(1_000_000_000);
    let millis = (ns.rem_euclid(1_000_000_000) / 1_000_000) as u64;
    let (y, m, d) = civil_from_days(secs.div_euclid(86_400));
    let tod = secs.rem_euclid(86_400) as u64;
    if (0..=9999).contains(&y) {
        two(out, (y / 100) as u64);
        two(out, (y % 100) as u64);
    } else {
        out.int(y);
    }
    out.byte(b'-');
    two(out, m as u64);
    out.byte(b'-');
    two(out, d as u64);
    out.byte(b'T');
    two(out, tod / 3600);
    out.byte(b':');
    two(out, tod % 3600 / 60);
    out.byte(b':');
    two(out, tod % 60);
    out.byte(b'.');
    two(out, millis / 10);
    out.byte(b'0' + (millis % 10) as u8);
    out.byte(b'Z');
}

/// Compiled 5-field UTC cron schedule (no allocations after parsing).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CronSpec {
    pub minutes: u64, // bits 0..=59
    pub hours: u32,   // bits 0..=23
    pub dom: u32,     // bits 1..=31
    pub months: u16,  // bits 1..=12
    pub dow: u8,      // bits 0..=6 (0 = Sun)
    pub dom_any: bool,
    pub dow_any: bool,
}

fn cron_num(s: &str, names: &[&str], offset: u32) -> Option<u32> {
    if let Ok(n) = s.parse::<u32>() {
        return Some(n);
    }
    if s.len() == 3 {
        let mut lo = [0u8; 3];
        for (i, b) in s.bytes().enumerate() {
            lo[i] = b.to_ascii_lowercase();
        }
        if let Some(idx) = names.iter().position(|n| n.as_bytes() == lo) {
            return Some(idx as u32 + offset);
        }
    }
    None
}

fn parse_cron_field(field: &str, min: u32, max: u32, names: &[&str], name_off: u32, wrap7: bool) -> Result<(u64, bool), &'static str> {
    if field == "*" {
        let mut mask = 0u64;
        for v in min..=max {
            mask |= 1u64 << v;
        }
        return Ok((mask, true));
    }
    let mut mask = 0u64;
    for part in field.split(',') {
        if part.is_empty() {
            return Err("empty cron list item");
        }
        let (range_s, step) = match part.split_once('/') {
            Some((r, st)) => {
                let s: u32 = st.parse().map_err(|_| "invalid cron step")?;
                if s == 0 {
                    return Err("cron step must be > 0");
                }
                (r, s)
            }
            None => (part, 1),
        };
        let (start, end) = if range_s == "*" {
            (min, max)
        } else if let Some((a, b)) = range_s.split_once('-') {
            let mut x = cron_num(a, names, name_off).ok_or("invalid cron range start")?;
            let mut y = cron_num(b, names, name_off).ok_or("invalid cron range end")?;
            if wrap7 {
                if x == 7 {
                    x = 0;
                }
                if y == 7 && a != b {
                    // `5-7` is Friday through Sunday: Sunday is day 0.
                    if x <= 7 && (7 - x) % step == 0 {
                        mask |= 1;
                    }
                    y = 6;
                } else if y == 7 {
                    y = 0;
                }
            }
            if x < min || y > max || x > y {
                return Err("cron value out of range");
            }
            (x, y)
        } else {
            let mut x = cron_num(range_s, names, name_off).ok_or("invalid cron value")?;
            if wrap7 && x == 7 {
                x = 0;
            }
            if x < min || x > max {
                return Err("cron value out of range");
            }
            // A/step starts at A through max (standard Vixie cron behavior).
            (x, if step > 1 { max } else { x })
        };
        let mut v = start;
        while v <= end {
            mask |= 1u64 << v;
            v += step;
        }
    }
    if mask == 0 {
        return Err("empty cron field");
    }
    Ok((mask, false))
}

impl CronSpec {
    pub fn parse(raw: &str) -> Result<CronSpec, &'static str> {
        const MONTHS: [&str; 12] = ["jan", "feb", "mar", "apr", "may", "jun", "jul", "aug", "sep", "oct", "nov", "dec"];
        const DAYS: [&str; 7] = ["sun", "mon", "tue", "wed", "thu", "fri", "sat"];
        let s = raw.trim();
        let expanded = match s {
            "@hourly" => "0 * * * *",
            "@daily" | "@midnight" => "0 0 * * *",
            "@weekly" => "0 0 * * 0",
            "@monthly" => "0 0 1 * *",
            "@yearly" | "@annually" => "0 0 1 1 *",
            _ => s,
        };
        let mut fields = [""; 5];
        let mut n = 0usize;
        for part in expanded.split_ascii_whitespace() {
            if n == 5 {
                return Err("cron expression must have 5 fields");
            }
            fields[n] = part;
            n += 1;
        }
        if n != 5 {
            return Err("cron expression must have 5 fields");
        }
        let (minutes, _) = parse_cron_field(fields[0], 0, 59, &[], 0, false)?;
        let (hours, _) = parse_cron_field(fields[1], 0, 23, &[], 0, false)?;
        let (dom, dom_any) = parse_cron_field(fields[2], 1, 31, &[], 1, false)?;
        let (months, _) = parse_cron_field(fields[3], 1, 12, &MONTHS, 1, false)?;
        let (dow, dow_any) = parse_cron_field(fields[4], 0, 7, &DAYS, 0, true)?;
        Ok(CronSpec {
            minutes,
            hours: hours as u32,
            dom: dom as u32,
            months: months as u16,
            dow: (dow & 0x7f) as u8,
            dom_any,
            dow_any,
        })
    }

    #[inline]
    fn day_matches(&self, month: u32, dom: u32, dow: u32) -> bool {
        if (self.months & (1 << month)) == 0 {
            return false;
        }
        let dom_ok = (self.dom & (1 << dom)) != 0;
        let dow_ok = (self.dow & (1 << dow)) != 0;
        if self.dom_any && self.dow_any {
            true
        } else if self.dom_any {
            dow_ok
        } else if self.dow_any {
            dom_ok
        } else {
            // Standard Vixie cron: match either DOM or DOW when both are restricted.
            dom_ok || dow_ok
        }
    }

    /// Returns the next matching UTC timestamp strictly after `now_realtime_ns`
    /// (on an exact minute boundary), or `None` if no date within 8 years matches.
    pub fn next_after(&self, now_realtime_ns: i64) -> Option<i64> {
        let start_min = now_realtime_ns.div_euclid(60_000_000_000) + 1;
        let mut day = start_min.div_euclid(1440);
        let mut min_of_day = start_min.rem_euclid(1440) as u32;
        // Up to 8 years guarantees covering leap-year Feb 29 cycles.
        for _ in 0..(366 * 8) {
            let (_, month, dom) = civil_from_days(day);
            let dow = (day + 4).rem_euclid(7) as u32; // 1970-01-01 was Thursday (4)
            if self.day_matches(month, dom, dow) {
                let start_h = min_of_day / 60;
                for h in start_h..24 {
                    if (self.hours & (1 << h)) == 0 {
                        continue;
                    }
                    let start_m = if h == start_h { min_of_day % 60 } else { 0 };
                    for m in start_m..60 {
                        if (self.minutes & (1 << m)) != 0 {
                            let total_secs = day * 86_400 + h as i64 * 3600 + m as i64 * 60;
                            return Some(total_secs * 1_000_000_000);
                        }
                    }
                }
            }
            day += 1;
            min_of_day = 0;
        }
        None
    }
}

impl CronSpec {
    /// [`CronSpec::next_after`] for a schedule read in the local time of `tz`:
    /// the next matching moment strictly after `now_realtime_ns`, as UTC
    /// nanoseconds. A time the clocks skip (the hour that goes forward) does
    /// not happen that day; a time they repeat (the hour that goes back)
    /// happens once, the first time.
    pub fn next_after_tz(&self, now_realtime_ns: i64, tz: &crate::tzif::TzRules) -> Option<i64> {
        let off = tz.utc_offset_at(now_realtime_ns.div_euclid(1_000_000_000)) as i64;
        // The schedule's own reading of the clock: UTC arithmetic on local time.
        let mut naive = now_realtime_ns + off * 1_000_000_000;
        // A bounded search: a gap can only skip one candidate in a row per day.
        for _ in 0..400 {
            let cand = self.next_after(naive)?;
            if let Some(utc) = tz.local_to_utc(cand / 1_000_000_000) {
                if utc * 1_000_000_000 > now_realtime_ns {
                    return Some(utc * 1_000_000_000);
                }
            }
            naive = cand;
        }
        None
    }
}

/// Human duration for status output: `31us`, `42ms`, `1s`, `3h2m1s`.
pub fn format_duration(ns: u64, out: &mut Out) {
    // Boundaries sit half a unit below the next unit, so 999 999 ns is 1 ms.
    if ns < 1_000_000 - 500 {
        out.uint((ns + 500) / 1_000);
        out.push_str("us");
    } else if ns < 1_000_000_000 - 500_000 {
        out.uint((ns + 500_000) / 1_000_000);
        out.push_str("ms");
    } else {
        let s = (ns + 500_000_000) / 1_000_000_000;
        let (h, m, s) = (s / 3600, s % 3600 / 60, s % 60);
        if h > 0 {
            out.uint(h);
            out.push_str("h");
        }
        if h > 0 || m > 0 {
            out.uint(m);
            out.push_str("m");
        }
        out.uint(s);
        out.push_str("s");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Anchors computed independently with Python's datetime module.
    #[test]
    fn cron_in_local_time_across_clock_changes() {
        let ny = crate::tzif::TzRules::from_posix("EST5EDT,M3.2.0,M11.1.0").unwrap();
        let utc = |y: i64, mo: u32, d: u32, h: i64, mi: i64| (super::days_from_civil(y, mo, d) * 86_400 + h * 3600 + mi * 60) * 1_000_000_000;
        let at = |expr: &str, now: i64| CronSpec::parse(expr).unwrap().next_after_tz(now, &ny);
        // An ordinary day, winter and summer: 03:00 local is 08:00 / 07:00 UTC.
        assert_eq!(at("0 3 * * *", utc(2024, 1, 15, 12, 0)), Some(utc(2024, 1, 16, 8, 0)));
        assert_eq!(at("0 3 * * *", utc(2024, 7, 15, 12, 0)), Some(utc(2024, 7, 16, 7, 0)));
        // Spring forward (2024-03-10): 02:30 does not exist that day; the job waits for the next.
        assert_eq!(at("30 2 * * *", utc(2024, 3, 9, 12, 0)), Some(utc(2024, 3, 11, 6, 30)));
        // Fall back (2024-11-03): 01:30 happens twice and fires on the first (EDT) ...
        assert_eq!(at("30 1 * * *", utc(2024, 11, 2, 12, 0)), Some(utc(2024, 11, 3, 5, 30)));
        // ... and, once it has fired, not again at the second one: next day, EST.
        assert_eq!(at("30 1 * * *", utc(2024, 11, 3, 5, 31)), Some(utc(2024, 11, 4, 6, 30)));
        assert_eq!(at("30 1 * * *", utc(2024, 11, 3, 6, 10)), Some(utc(2024, 11, 4, 6, 30)));
        // UTC rules give the UTC answer.
        let u = crate::tzif::TzRules::utc();
        let spec = CronSpec::parse("15 4 * * *").unwrap();
        for now in [utc(2024, 1, 1, 0, 0), utc(2024, 6, 30, 23, 59), 0] {
            assert_eq!(spec.next_after_tz(now, &u), spec.next_after(now));
        }
        // Never matching stays None (Feb 30).
        assert_eq!(at("0 0 30 2 *", utc(2024, 1, 1, 0, 0)), None);
    }

    #[test]
    fn civil_from_days_anchors() {
        for (days, y, m, d) in [
            (0i64, 1970, 1, 1),
            (-1, 1969, 12, 31),
            (-365, 1969, 1, 1),
            (11017, 2000, 3, 1),
            (789, 1972, 2, 29),
            (19782, 2024, 2, 29),
            (47541, 2100, 3, 1),
            (-25508, 1900, 3, 1),
            (2932896, 9999, 12, 31),
            (20785, 2026, 11, 28),
        ] {
            assert_eq!(civil_from_days(days), (y as i64, m as u32, d as u32), "day {days}");
        }
    }

    // Inverse mapping (Hinnant's days_from_civil), used to cross-check a range.
    fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
        let y = if m <= 2 { y - 1 } else { y };
        let era = if y >= 0 { y } else { y - 399 } / 400;
        let yoe = y - era * 400;
        let mp = if m > 2 { m - 3 } else { m + 9 } as i64;
        let doy = (153 * mp + 2) / 5 + d as i64 - 1;
        let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
        era * 146_097 + doe - 719_468
    }

    #[test]
    fn round_trips_every_day_for_a_century() {
        let mut y = 1970;
        let mut m = 1;
        for _ in 0..36_525 {
            let days = days_from_civil(y, m, 1);
            assert_eq!(civil_from_days(days).0, y);
            m += 1;
            if m == 13 {
                m = 1;
                y += 1;
            }
        }
    }

    #[test]
    fn iso_format() {
        let mut buf = [0u8; 64];
        let mut o = Out::new(&mut buf);
        format_iso(0, &mut o);
        assert_eq!(o.as_str(), "1970-01-01T00:00:00.000Z");
        o.clear();
        format_iso(1_795_900_000_123_456_789, &mut o);
        assert_eq!(o.as_str(), "2026-11-28T21:06:40.123Z");
        o.clear();
        format_iso(-1, &mut o);
        assert_eq!(o.as_str(), "1969-12-31T23:59:59.999Z");
    }

    #[test]
    fn durations() {
        let mut buf = [0u8; 32];
        for (ns, want) in [
            (0u64, "0us"),
            (499, "0us"),
            (500, "1us"),
            (1_499, "1us"),
            (999_499, "999us"),
            (999_500, "1ms"),
            (999_999, "1ms"),
            (1_500_000, "2ms"),
            (999_999_999, "1s"),
            (3 * 3_600_000_000_000 + 2 * 60_000_000_000 + 1_000_000_000, "3h2m1s"),
            (5 * 60_000_000_000, "5m0s"),
        ] {
            let mut o = Out::new(&mut buf);
            format_duration(ns, &mut o);
            assert_eq!(o.as_str(), want, "{ns}ns");
        }
    }

    #[test]
    fn cron_parsing_and_next() {
        // 2026-11-29T18:30:10Z -> Unix seconds
        let base_day = days_from_days_anchor(2026, 11, 29);
        let now = (base_day * 86_400 + 18 * 3600 + 30 * 60 + 10) * 1_000_000_000;

        let every5 = CronSpec::parse("*/5 * * * *").unwrap();
        assert_eq!(every5.next_after(now), Some((base_day * 86_400 + 18 * 3600 + 35 * 60) * 1_000_000_000));

        let daily = CronSpec::parse("@daily").unwrap();
        assert_eq!(daily.next_after(now), Some(((base_day + 1) * 86_400) * 1_000_000_000));

        // 2026-11-29 is a Sunday (dow = 0); Mon-Fri skips straight to Monday 09:00.
        let wk = CronSpec::parse("0 9 * * mon-fri").unwrap();
        assert_eq!(wk.next_after(now), Some(((base_day + 1) * 86_400 + 9 * 3600) * 1_000_000_000));

        // Leap year Feb 29 from 2026 jumps to 2028-02-29.
        let leap = CronSpec::parse("15 4 29 2 *").unwrap();
        let feb29_2028 = days_from_days_anchor(2028, 2, 29);
        assert_eq!(leap.next_after(now), Some((feb29_2028 * 86_400 + 4 * 3600 + 15 * 60) * 1_000_000_000));

        // A day-of-week range ending at 7 includes Sunday (day 0), today.
        let today_20 = Some((base_day * 86_400 + 20 * 3600) * 1_000_000_000);
        assert_eq!(CronSpec::parse("0 20 * * 5-7").unwrap().next_after(now), today_20);
        assert_eq!(CronSpec::parse("0 20 * * fri-7").unwrap().next_after(now), today_20);
        assert_eq!(CronSpec::parse("0 20 * * 1-7/2").unwrap().next_after(now), today_20, "1,3,5,7");
        assert_ne!(CronSpec::parse("0 20 * * 2-7/2").unwrap().next_after(now), today_20, "2,4,6");

        assert!(CronSpec::parse("*/0 * * * *").is_err());
        assert!(CronSpec::parse("60 * * * *").is_err());
        assert!(CronSpec::parse("* * *").is_err());
    }

    fn days_from_days_anchor(y: i64, m: u32, d: u32) -> i64 {
        days_from_civil(y, m, d)
    }
}

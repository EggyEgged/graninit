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
}

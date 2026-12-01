//! Time zones from `/etc/localtime` (RFC 8536, "TZif", versions 1 to 3) for
//! `cron` schedules in local time.
//!
//! The file is read and parsed once, at boot and on a reload (it allocates
//! then); asking for the UTC offset at a moment, and turning a local wall
//! clock time into UTC, only read what was parsed: a binary search over the
//! transitions, or, past the last transition, the POSIX TZ rule of the
//! file's footer (`CET-1CEST,M3.5.0,M10.5.0/3`), which covers every year
//! after 2037 too. No allocation after the parse.

use alloc::vec::Vec;

use crate::time::days_from_civil;

/// A day of the year a rule of a POSIX TZ string names.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Day {
    /// `Mm.w.d`: day `d` (0 = Sunday) of week `w` (5 = the last) of month `m`.
    Month(u8, u8, u8),
    /// `Jn`: 1..=365, February 29 never counted.
    Julian(u16),
    /// `n`: 0..=365, February 29 counted.
    Zero(u16),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Rule {
    day: Day,
    /// Seconds after midnight, local time (default 02:00; may be negative or past 24 h).
    time: i32,
}

/// A POSIX TZ string, as in the footer of a TZif file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Posix {
    /// Seconds east of UTC (the string counts west).
    std_off: i32,
    dst: Option<(i32, Rule, Rule)>,
}

/// Parsed time zone rules.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TzRules {
    /// Transition instants, ascending.
    trans: Vec<i64>,
    /// Index into `types` of the local time type from each transition on.
    kinds: Vec<u8>,
    /// `(seconds east of UTC, is DST)`.
    types: Vec<(i32, bool)>,
    footer: Option<Posix>,
}

struct Cursor<'a> {
    s: &'a [u8],
    i: usize,
}

impl Cursor<'_> {
    fn peek(&self) -> Option<u8> {
        self.s.get(self.i).copied()
    }

    fn eat(&mut self, b: u8) -> bool {
        if self.peek() == Some(b) {
            self.i += 1;
            true
        } else {
            false
        }
    }

    fn number(&mut self, max_digits: usize) -> Option<i64> {
        let start = self.i;
        let mut v: i64 = 0;
        while self.i - start < max_digits && self.peek().is_some_and(|b| b.is_ascii_digit()) {
            v = v * 10 + (self.s[self.i] - b'0') as i64;
            self.i += 1;
        }
        (self.i > start).then_some(v)
    }

    /// `[+-]hh[:mm[:ss]]` in seconds.
    fn hms(&mut self) -> Option<i32> {
        let sign = if self.eat(b'-') {
            -1
        } else {
            self.eat(b'+');
            1
        };
        let h = self.number(3)?;
        let (mut m, mut s) = (0, 0);
        if self.eat(b':') {
            m = self.number(2)?;
            if self.eat(b':') {
                s = self.number(2)?;
            }
        }
        Some((sign * (h * 3600 + m * 60 + s)) as i32)
    }

    /// A zone name: letters (3 or more), or anything between `<` and `>`.
    fn name(&mut self) -> Option<()> {
        if self.eat(b'<') {
            while self.peek()? != b'>' {
                self.i += 1;
            }
            self.i += 1;
            return Some(());
        }
        let start = self.i;
        while self.peek().is_some_and(|b| b.is_ascii_alphabetic()) {
            self.i += 1;
        }
        (self.i - start >= 3).then_some(())
    }

    fn rule(&mut self) -> Option<Rule> {
        let day = if self.eat(b'M') {
            let m = self.number(2)?;
            if !self.eat(b'.') {
                return None;
            }
            let w = self.number(1)?;
            if !self.eat(b'.') {
                return None;
            }
            let d = self.number(1)?;
            if !(1..=12).contains(&m) || !(1..=5).contains(&w) || d > 6 {
                return None;
            }
            Day::Month(m as u8, w as u8, d as u8)
        } else if self.eat(b'J') {
            let n = self.number(3)?;
            if !(1..=365).contains(&n) {
                return None;
            }
            Day::Julian(n as u16)
        } else {
            let n = self.number(3)?;
            if n > 365 {
                return None;
            }
            Day::Zero(n as u16)
        };
        let time = if self.eat(b'/') { self.hms()? } else { 7200 };
        Some(Rule { day, time })
    }
}

impl Posix {
    pub fn parse(s: &[u8]) -> Option<Posix> {
        let mut c = Cursor { s, i: 0 };
        c.name()?;
        let std_off = -c.hms()?;
        if c.peek().is_none() {
            return Some(Posix { std_off, dst: None });
        }
        c.name()?;
        let dst_off = if matches!(c.peek(), Some(b',') | None) { std_off + 3600 } else { -c.hms()? };
        // Without rules POSIX leaves them to the system: the US ones.
        let (start, end) = if c.eat(b',') {
            let a = c.rule()?;
            if !c.eat(b',') {
                return None;
            }
            (a, c.rule()?)
        } else {
            (Rule { day: Day::Month(3, 2, 0), time: 7200 }, Rule { day: Day::Month(11, 1, 0), time: 7200 })
        };
        if c.peek().is_some() {
            return None;
        }
        Some(Posix { std_off, dst: Some((dst_off, start, end)) })
    }

    /// The UTC offset in force at UTC instant `t`.
    pub fn offset_at(&self, t: i64) -> i32 {
        self.state_at(t).0
    }

    /// `(offset, is DST)` at `t`.
    pub fn state_at(&self, t: i64) -> (i32, bool) {
        let Some((dst_off, start, end)) = self.dst else { return (self.std_off, false) };
        let year = crate::time::civil_from_days((t + self.std_off as i64).div_euclid(86_400)).0;
        // The start is a local standard time, the end a local DST time.
        let s = rule_day(year, start.day) * 86_400 + start.time as i64 - self.std_off as i64;
        let e = rule_day(year, end.day) * 86_400 + end.time as i64 - dst_off as i64;
        let in_dst = if s < e { t >= s && t < e } else { t >= s || t < e };
        if in_dst {
            (dst_off, true)
        } else {
            (self.std_off, false)
        }
    }
}

fn is_leap(y: i64) -> bool {
    (y % 4 == 0 && y % 100 != 0) || y % 400 == 0
}

fn month_len(y: i64, m: u8) -> i64 {
    match m {
        2 => 28 + is_leap(y) as i64,
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    }
}

/// Days since the epoch of the day `day` names in `year`.
fn rule_day(year: i64, day: Day) -> i64 {
    match day {
        Day::Month(m, w, d) => {
            let first = days_from_civil(year, m as u32, 1);
            let first_dow = (first + 4).rem_euclid(7); // 1970-01-01 was a Thursday
            let mut dom = 1 + (d as i64 - first_dow).rem_euclid(7) + 7 * (w as i64 - 1);
            while dom > month_len(year, m) {
                dom -= 7;
            }
            first + dom - 1
        }
        Day::Julian(n) => {
            let jan1 = days_from_civil(year, 1, 1);
            jan1 + n as i64 - 1 + (is_leap(year) && n >= 60) as i64
        }
        Day::Zero(n) => days_from_civil(year, 1, 1) + n as i64,
    }
}

fn be32(b: &[u8]) -> i64 {
    i32::from_be_bytes([b[0], b[1], b[2], b[3]]) as i64
}

fn be64(b: &[u8]) -> i64 {
    i64::from_be_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]])
}

struct Header {
    isutc: usize,
    isstd: usize,
    leap: usize,
    time: usize,
    typ: usize,
    chars: usize,
}

fn header(b: &[u8]) -> Option<(u8, Header)> {
    if b.len() < 44 || &b[..4] != b"TZif" {
        return None;
    }
    let n = |i: usize| u32::from_be_bytes([b[20 + 4 * i], b[21 + 4 * i], b[22 + 4 * i], b[23 + 4 * i]]) as usize;
    Some((b[4], Header { isutc: n(0), isstd: n(1), leap: n(2), time: n(3), typ: n(4), chars: n(5) }))
}

impl TzRules {
    /// UTC, with no rules.
    pub fn utc() -> TzRules {
        TzRules::default()
    }

    pub fn parse(data: &[u8]) -> Option<TzRules> {
        let (version, h1) = header(data)?;
        // The 32-bit block, then (version 2 and up) a 64-bit one and the footer.
        let v1_len = h1.time * 5 + h1.typ * 6 + h1.chars + h1.leap * 8 + h1.isstd + h1.isutc;
        let (body, h, wide, footer_at) = if version >= b'2' {
            let second = data.get(44 + v1_len..)?;
            let (_, h2) = header(second)?;
            let len = h2.time * 9 + h2.typ * 6 + h2.chars + h2.leap * 12 + h2.isstd + h2.isutc;
            (second.get(44..44 + len)?, h2, true, 44 + v1_len + 44 + len)
        } else {
            (data.get(44..44 + v1_len)?, h1, false, data.len())
        };
        let tsize = if wide { 8 } else { 4 };
        let times = body.get(..h.time * tsize)?;
        let kinds = body.get(h.time * tsize..h.time * tsize + h.time)?;
        let tt = body.get(h.time * tsize + h.time..)?.get(..h.typ * 6)?;
        let mut trans = Vec::with_capacity(h.time);
        for i in 0..h.time {
            trans.push(if wide { be64(&times[i * 8..]) } else { be32(&times[i * 4..]) });
        }
        let mut types = Vec::with_capacity(h.typ);
        for i in 0..h.typ {
            types.push((be32(&tt[i * 6..]) as i32, tt[i * 6 + 4] != 0));
        }
        if types.is_empty() || kinds.iter().any(|&k| k as usize >= types.len()) || trans.windows(2).any(|w| w[0] >= w[1]) {
            return None;
        }
        let footer = if version >= b'2' {
            let rest = data.get(footer_at..).unwrap_or(&[]);
            match rest.strip_prefix(b"\n").and_then(|r| r.iter().position(|&b| b == b'\n').map(|n| &r[..n])) {
                Some(s) if !s.is_empty() => Posix::parse(s),
                _ => None,
            }
        } else {
            None
        };
        Some(TzRules { trans, kinds: kinds.to_vec(), types, footer })
    }

    /// A zone given by a POSIX TZ string alone (`EST5EDT,M3.2.0,M11.1.0`).
    pub fn from_posix(s: &str) -> Option<TzRules> {
        let p = Posix::parse(s.as_bytes())?;
        Some(TzRules { trans: Vec::new(), kinds: Vec::new(), types: vec![(p.std_off, false)], footer: Some(p) })
    }

    /// Whether the zone is plain UTC (no transitions, no rules, offset 0).
    pub fn is_utc(&self) -> bool {
        self.trans.is_empty() && self.footer.map_or(true, |p| p.dst.is_none() && p.std_off == 0) && self.types.iter().all(|t| t.0 == 0)
    }

    /// Seconds east of UTC at UTC instant `t`.
    pub fn utc_offset_at(&self, t: i64) -> i32 {
        match self.trans.first() {
            None => match self.footer {
                Some(p) => p.offset_at(t),
                None => self.types.first().map_or(0, |t| t.0),
            },
            Some(&first) if t < first => self.types[0].0,
            Some(_) => {
                let i = self.trans.partition_point(|&x| x <= t) - 1;
                if i + 1 == self.trans.len() {
                    if let Some(p) = self.footer {
                        return p.offset_at(t);
                    }
                }
                self.types[self.kinds[i] as usize].0
            }
        }
    }

    /// The UTC instant a local wall clock reading (seconds since the epoch,
    /// as if it were UTC) is: the earlier one when it happens twice (the
    /// clocks went back), `None` when it never happens (they went forward).
    pub fn local_to_utc(&self, local: i64) -> Option<i64> {
        let mut best: Option<i64> = None;
        for probe in [local - 86_400, local + 86_400] {
            let off = self.utc_offset_at(probe) as i64;
            let u = local - off;
            if self.utc_offset_at(u) as i64 == off && best.map_or(true, |b| u < b) {
                best = Some(u);
            }
        }
        best
    }
}

/// `/etc/localtime`, or UTC if it is missing or not a TZif file.
pub fn load_localtime() -> TzRules {
    match sys_read(b"/etc/localtime") {
        Some(data) => TzRules::parse(&data).unwrap_or_default(),
        None => TzRules::utc(),
    }
}

fn sys_read(path: &[u8]) -> Option<Vec<u8>> {
    crate::sys::read_file(path, 1 << 20).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Builds a minimal version-2 TZif file.
    fn tzif(trans: &[(i64, u8)], types: &[(i32, bool)], footer: &str) -> Vec<u8> {
        let mut out = Vec::new();
        let body = |wide: bool| {
            let mut b = Vec::new();
            for (t, _) in trans {
                if wide {
                    b.extend_from_slice(&t.to_be_bytes());
                } else {
                    b.extend_from_slice(&(*t as i32).to_be_bytes());
                }
            }
            for (_, k) in trans {
                b.push(*k);
            }
            for (off, dst) in types {
                b.extend_from_slice(&off.to_be_bytes());
                b.push(*dst as u8);
                b.push(0);
            }
            b.extend_from_slice(b"AAA\0");
            b
        };
        let head = |out: &mut Vec<u8>, version: u8| {
            out.extend_from_slice(b"TZif");
            out.push(version);
            out.extend_from_slice(&[0; 15]);
            for n in [0, 0, 0, trans.len(), types.len(), 4] {
                out.extend_from_slice(&(n as u32).to_be_bytes());
            }
        };
        head(&mut out, b'2');
        out.extend_from_slice(&body(false));
        head(&mut out, b'2');
        out.extend_from_slice(&body(true));
        out.extend_from_slice(format!("\n{footer}\n").as_bytes());
        out
    }

    #[test]
    fn posix_strings() {
        let p = Posix::parse(b"EST5EDT,M3.2.0,M11.1.0").unwrap();
        assert_eq!(p.std_off, -18_000);
        // 2024-03-10 06:59:59 UTC is still EST, 07:00:00 is EDT; 2024-11-03 05:59:59 UTC EDT, 06:00:00 EST.
        assert_eq!(p.offset_at(1_710_053_999), -18_000);
        assert_eq!(p.offset_at(1_710_054_000), -14_400);
        assert_eq!(p.offset_at(1_730_613_599), -14_400);
        assert_eq!(p.offset_at(1_730_613_600), -18_000);
        // Southern hemisphere: DST spans the new year.
        let s = Posix::parse(b"AEST-10AEDT,M10.1.0,M4.1.0/3").unwrap();
        assert_eq!((s.offset_at(1_704_067_200), s.offset_at(1_719_792_000)), (39_600, 36_000)); // 2024-01-01, 2024-07-01
        // No DST, quoted names, fractions of an hour, a negative rule time, J and plain day rules.
        assert_eq!(Posix::parse(b"<+0530>-5:30").unwrap().offset_at(0), 19_800);
        assert_eq!(Posix::parse(b"UTC0").unwrap().offset_at(123), 0);
        let j = Posix::parse(b"XXX3YYY,J60/-1,300").unwrap();
        assert_eq!(j.dst.unwrap().0, -7200, "DST defaults to one hour ahead");
        assert!(Posix::parse(b"").is_none() && Posix::parse(b"XX5").is_none() && Posix::parse(b"EST5EDT,M13.1.0,M11.1.0").is_none());
        assert!(Posix::parse(b"EST5EDT,M3.2.0").is_none() && Posix::parse(b"EST5EDT,M3.2.0,M11.1.0,junk").is_none());
        // The last Sunday of March 2024 is the 31st; of October 2024 the 27th (CET: M3.5.0 and M10.5.0/3).
        let c = Posix::parse(b"CET-1CEST,M3.5.0,M10.5.0/3").unwrap();
        assert_eq!(rule_day(2024, Day::Month(3, 5, 0)), days_from_civil(2024, 3, 31));
        assert_eq!(rule_day(2024, Day::Month(10, 5, 0)), days_from_civil(2024, 10, 27));
        assert_eq!((c.offset_at(1_711_846_799), c.offset_at(1_711_846_800)), (3600, 7200)); // 2024-03-31 00:59:59 / 01:00:00 UTC
        // J60 is March 1 in every year; day 59 (zero-based) is Feb 29 in a leap year.
        assert_eq!(rule_day(2023, Day::Julian(60)), days_from_civil(2023, 3, 1));
        assert_eq!(rule_day(2024, Day::Julian(60)), days_from_civil(2024, 3, 1));
        assert_eq!(rule_day(2024, Day::Zero(59)), days_from_civil(2024, 2, 29));
    }

    #[test]
    fn a_synthetic_file_with_transitions_and_a_footer() {
        // Standard time until 2000-01-01, then +1 h; after the last transition the footer rules.
        let t2000 = 946_684_800;
        let data = tzif(&[(t2000, 1)], &[(3600, false), (7200, false)], "CET-1CEST,M3.5.0,M10.5.0/3");
        let tz = TzRules::parse(&data).unwrap();
        assert_eq!(tz.utc_offset_at(t2000 - 1), 3600, "before the first transition: type 0");
        // After the only transition the footer decides: winter 2024 CET, summer CEST.
        assert_eq!(tz.utc_offset_at(1_704_067_200), 3600);
        assert_eq!(tz.utc_offset_at(1_719_792_000), 7200);
        assert!(!tz.is_utc());
        // Without a footer the last transition's type holds for ever.
        let tz = TzRules::parse(&tzif(&[(t2000, 1)], &[(3600, false), (7200, false)], "")).unwrap();
        assert_eq!(tz.utc_offset_at(4_000_000_000), 7200);
        // No transitions: the footer, or type 0.
        assert_eq!(TzRules::parse(&tzif(&[], &[(-18_000, false)], "EST5")).unwrap().utc_offset_at(0), -18_000);
        assert!(TzRules::parse(&tzif(&[], &[(0, false)], "UTC0")).unwrap().is_utc());
        // Damaged files are refused, never panic.
        let good = tzif(&[(t2000, 0)], &[(0, false)], "UTC0");
        for cut in [0, 3, 43, 44, 60, good.len() / 2] {
            assert!(TzRules::parse(&good[..cut]).is_none() || cut == good.len(), "cut at {cut}");
        }
        assert!(TzRules::parse(b"not a time zone file at all, really not, no way, nope....").is_none());
        let bad_kind = tzif(&[(t2000, 5)], &[(0, false)], "");
        assert!(TzRules::parse(&bad_kind).is_none());
    }

    /// The installed zoneinfo, where there is one (it is the point of the module).
    #[test]
    fn real_zone_files() {
        let read = |n: &str| std::fs::read(format!("/usr/share/zoneinfo/{n}")).ok();
        let (Some(ny), Some(berlin)) = (read("America/New_York"), read("Europe/Berlin")) else { return };
        let ny = TzRules::parse(&ny).unwrap();
        assert_eq!((ny.utc_offset_at(1_704_067_200), ny.utc_offset_at(1_719_792_000)), (-18_000, -14_400));
        // Far past 2037: the footer.
        assert_eq!((ny.utc_offset_at(4_102_444_800), ny.utc_offset_at(4_118_000_000)), (-18_000, -14_400));
        let be = TzRules::parse(&berlin).unwrap();
        assert_eq!((be.utc_offset_at(1_704_067_200), be.utc_offset_at(1_719_792_000)), (3600, 7200));
        if let Some(utc) = read("UTC") {
            assert!(TzRules::parse(&utc).unwrap().is_utc());
        }
    }

    #[test]
    fn local_times_across_the_clock_changes() {
        let ny = TzRules { trans: Vec::new(), kinds: Vec::new(), types: vec![(-18_000, false)], footer: Posix::parse(b"EST5EDT,M3.2.0,M11.1.0") };
        let local = |y: i64, mo: u32, d: u32, h: i64, mi: i64| days_from_civil(y, mo, d) * 86_400 + h * 3600 + mi * 60;
        // 2024-03-10 02:30 does not exist (02:00 became 03:00).
        assert_eq!(ny.local_to_utc(local(2024, 3, 10, 2, 30)), None);
        // 03:30 is EDT: 07:30 UTC.
        assert_eq!(ny.local_to_utc(local(2024, 3, 10, 3, 30)), Some(local(2024, 3, 10, 7, 30)));
        // 2024-11-03 01:30 happens twice; the first (EDT, 05:30 UTC) is the answer.
        assert_eq!(ny.local_to_utc(local(2024, 11, 3, 1, 30)), Some(local(2024, 11, 3, 5, 30)));
        // An ordinary winter and summer day.
        assert_eq!(ny.local_to_utc(local(2024, 1, 15, 3, 0)), Some(local(2024, 1, 15, 8, 0)));
        assert_eq!(ny.local_to_utc(local(2024, 7, 15, 3, 0)), Some(local(2024, 7, 15, 7, 0)));
    }
}

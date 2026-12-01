//! `graninit wait-online`: waits until the machine has a default route on an
//! interface other than `lo`, or until a timeout.
//!
//! It is what the `network-online` unit that `graninit import` writes runs
//! when NetworkManager is not in charge (dhcpcd, udhcpc, ifupdown,
//! systemd-networkd, a static configuration...): whatever configured the
//! network, a default route is what "online" means to the services ordered
//! after it. It subscribes to rtnetlink route changes first and then re-reads
//! `/proc/net/route` and `/proc/net/ipv6_route` on every change (and at least
//! once a second), so it neither spawns a shell nor busy-polls.
//!
//! PID 1 never runs it: link/cold.ld keeps this module in the client-only
//! segment.

use alloc::format;

use crate::sys::{self, RawFd};
use crate::time;

/// Help text, kept with this module's code rather than in PID 1's `.rodata`.
#[link_section = ".graninit.cold"]
static USAGE_BYTES: [u8; USAGE.len()] = crate::fmt::const_bytes(USAGE);

const USAGE: &str = "\
usage: graninit wait-online [--timeout SECONDS]

Waits until there is a default route (IPv4 or IPv6) on an interface other
than lo. Exits 0 as soon as there is one, 1 after SECONDS (default 30)
without one.
";

const RTMGRP_IPV4_ROUTE: u32 = 0x40;
const RTMGRP_IPV6_ROUTE: u32 = 0x400;
const RTF_UP: u32 = 0x1;
const RTF_REJECT: u32 = 0x200;
/// Re-read the tables at least this often, whatever rtnetlink says.
const MAX_PAUSE_NS: u64 = 1_000_000_000;

fn print(fd: RawFd, s: &[u8]) {
    let _ = sys::write_all(fd, s);
}

// Plain loops rather than iterator adapters: generic code instantiated for
// this module's closures would be placed with PID 1's (see link/cold.ld).

/// Calls `f` with every line of `text` until it returns true.
fn any_line(text: &[u8], skip: usize, f: &mut dyn FnMut(&[u8]) -> bool) -> bool {
    let (mut start, mut n) = (0, 0);
    for i in 0..=text.len() {
        if i == text.len() || text[i] == b'\n' {
            if n >= skip && f(&text[start..i]) {
                return true;
            }
            n += 1;
            start = i + 1;
        }
    }
    false
}

/// The `n`th whitespace-separated field of `line`.
fn field(line: &[u8], n: usize) -> Option<&[u8]> {
    let (mut i, mut k) = (0, 0);
    loop {
        while i < line.len() && (line[i] == b' ' || line[i] == b'\t') {
            i += 1;
        }
        if i == line.len() {
            return None;
        }
        let start = i;
        while i < line.len() && line[i] != b' ' && line[i] != b'\t' {
            i += 1;
        }
        if k == n {
            return Some(&line[start..i]);
        }
        k += 1;
    }
}

fn hex(field: Option<&[u8]>) -> Option<u32> {
    let f = field?;
    if f.is_empty() || f.len() > 8 {
        return None;
    }
    let mut v = 0u32;
    for &b in f {
        let d = match b {
            b'0'..=b'9' => b - b'0',
            b'a'..=b'f' => b - b'a' + 10,
            b'A'..=b'F' => b - b'A' + 10,
            _ => return None,
        };
        v = v << 4 | d as u32;
    }
    Some(v)
}

fn usable(iface: Option<&[u8]>, flags: Option<u32>) -> bool {
    matches!(iface, Some(i) if i != b"lo") && matches!(flags, Some(f) if f & RTF_UP != 0 && f & RTF_REJECT == 0)
}

/// `/proc/net/route` lists a default route (0.0.0.0/0) that is up and goes
/// through an interface other than `lo`.
pub fn ipv4_default(table: &[u8]) -> bool {
    // Iface Destination Gateway Flags RefCnt Use Metric Mask MTU Window IRTT
    any_line(table, 1, &mut |line| {
        field(line, 1) == Some(b"00000000") && field(line, 7) == Some(b"00000000") && usable(field(line, 0), hex(field(line, 3)))
    })
}

/// `/proc/net/ipv6_route` lists a default route (::/0) that is up, is not
/// the kernel's own unreachable route, and goes through an interface other
/// than `lo`.
pub fn ipv6_default(table: &[u8]) -> bool {
    // dest plen src src_plen next_hop metric refcnt use flags device
    any_line(table, 0, &mut |line| {
        field(line, 0) == Some(b"00000000000000000000000000000000") && field(line, 1) == Some(b"00") && usable(field(line, 9), hex(field(line, 8)))
    })
}

fn has_default_route() -> bool {
    let v4 = sys::read_file(b"/proc/net/route", 1 << 20).map_or(false, |t| ipv4_default(&t));
    v4 || sys::read_file(b"/proc/net/ipv6_route", 1 << 20).map_or(false, |t| ipv6_default(&t))
}

/// Calls `online` until it holds or `timeout_ns` have passed, and `pause`
/// in between with the time left (at most [`MAX_PAUSE_NS`]). Whether it held.
pub fn wait_until(timeout_ns: u64, online: &mut dyn FnMut() -> bool, pause: &mut dyn FnMut(u64)) -> bool {
    let deadline = time::now_ns().saturating_add(timeout_ns);
    loop {
        if online() {
            return true;
        }
        let now = time::now_ns();
        if now >= deadline {
            return false;
        }
        pause((deadline - now).min(MAX_PAUSE_NS));
    }
}

/// An rtnetlink socket subscribed to IPv4 and IPv6 route changes.
fn subscribe() -> Option<RawFd> {
    let fd = sys::socket_raw(sys::AF_NETLINK, sys::SOCK_RAW).ok()?;
    // struct sockaddr_nl: family, pad, pid (0: the kernel assigns one), groups
    let mut sa = [0u8; 12];
    sa[0..2].copy_from_slice(&(sys::AF_NETLINK as u16).to_ne_bytes());
    sa[8..12].copy_from_slice(&(RTMGRP_IPV4_ROUTE | RTMGRP_IPV6_ROUTE).to_ne_bytes());
    // SAFETY: `sa` outlives the call, and its length is passed with it.
    let bound = unsafe { sys::ck(sys::sc3(sys::nr::BIND, fd as usize, sa.as_ptr() as usize, sa.len())) };
    if bound.is_err() {
        sys::close_quiet(fd);
        return None;
    }
    Some(fd)
}

/// Waits up to `ns` for a route change.
fn pause(netlink: Option<RawFd>, ns: u64) {
    let fallback = |ns: u64| sys::clock_nanosleep(sys::CLOCK_MONOTONIC, ns.min(200_000_000));
    let Some(fd) = netlink else { return fallback(ns) };
    let mut buf = [0u8; 8192];
    if sys::set_recv_timeout(fd, ns.div_ceil(1_000_000).max(1)).is_err() {
        return fallback(ns);
    }
    match sys::recv(fd, &mut buf) {
        Ok(_) | Err(sys::Errno::AGAIN) | Err(sys::Errno::INTR) => {}
        // ENOBUFS (changes were lost: the caller re-reads the tables anyway)
        // or worse: never spin on an error that comes back at once.
        Err(_) => fallback(ns),
    }
}

#[cold]
#[inline(never)]
pub fn run(args: &[&str]) -> i32 {
    let mut timeout_s: u64 = 30;
    let mut it = args.iter();
    while let Some(&a) = it.next() {
        match a {
            "-h" | "--help" => {
                print(1, &USAGE_BYTES);
                return 0;
            }
            "-t" | "--timeout" => match it.next().and_then(|v| v.parse::<u64>().ok()) {
                Some(v) if v <= 24 * 3600 => timeout_s = v,
                _ => {
                    print(2, b"graninit: wait-online: --timeout needs a number of seconds (at most 86400)\n");
                    return 2;
                }
            },
            other => {
                print(2, format!("graninit: wait-online: unknown option '{other}'\n").as_bytes());
                print(2, &USAGE_BYTES);
                return 2;
            }
        }
    }
    // Subscribed before the first look, so no change can slip in between.
    let netlink = subscribe();
    let online = wait_until(timeout_s * 1_000_000_000, &mut has_default_route, &mut |ns| pause(netlink, ns));
    if let Some(fd) = netlink {
        sys::close_quiet(fd);
    }
    if online {
        0
    } else {
        print(2, format!("graninit: wait-online: no default route after {timeout_s} s\n").as_bytes());
        1
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Real tables: a DHCP lease on enp1s0 (IPv4), a router advertisement on
    // wlan0 (IPv6), and what a machine without a network has.
    const V4_ONLINE: &[u8] = b"Iface\tDestination\tGateway \tFlags\tRefCnt\tUse\tMetric\tMask\t\tMTU\tWindow\tIRTT                                                       \n\
enp1s0\t00000000\t0102A8C0\t0003\t0\t0\t100\t00000000\t0\t0\t0                                                                               \n\
enp1s0\t0002A8C0\t00000000\t0001\t0\t0\t100\t00FFFFFF\t0\t0\t0                                                                               \n";
    const V4_LAN_ONLY: &[u8] = b"Iface\tDestination\tGateway \tFlags\tRefCnt\tUse\tMetric\tMask\t\tMTU\tWindow\tIRTT                                                       \n\
enp1s0\t0002A8C0\t00000000\t0001\t0\t0\t100\t00FFFFFF\t0\t0\t0                                                                               \n";
    const V6_ONLINE: &[u8] = b"fe800000000000000000000000000000 40 00000000000000000000000000000000 00 00000000000000000000000000000000 00000100 00000001 00000000 00000001    wlan0\n\
00000000000000000000000000000000 00 00000000000000000000000000000000 00 fe80000000000000021122fffe334455 00000400 00000002 00000000 00450003    wlan0\n\
00000000000000000000000000000001 80 00000000000000000000000000000000 00 00000000000000000000000000000000 00000000 00000002 00000000 80200001       lo\n";
    // The kernel's own unreachable default route, on lo.
    const V6_OFFLINE: &[u8] = b"00000000000000000000000000000001 80 00000000000000000000000000000000 00 00000000000000000000000000000000 00000000 00000002 00000000 80200001       lo\n\
00000000000000000000000000000000 00 00000000000000000000000000000000 00 00000000000000000000000000000000 ffffffff 00000001 00000000 00200200       lo\n";

    #[test]
    fn default_routes_are_recognised() {
        assert!(ipv4_default(V4_ONLINE));
        assert!(!ipv4_default(V4_LAN_ONLY), "a subnet route is not a default route");
        assert!(!ipv4_default(b"Iface\tDestination\tGateway \tFlags\tRefCnt\tUse\tMetric\tMask\t\tMTU\tWindow\tIRTT\n"));
        assert!(!ipv4_default(b""));
        // Down, or a reject route, or through lo: not online.
        assert!(!ipv4_default(b"hdr\nenp1s0\t00000000\t0102A8C0\t0002\t0\t0\t100\t00000000\t0\t0\t0\n"));
        assert!(!ipv4_default(b"hdr\nenp1s0\t00000000\t00000000\t0201\t0\t0\t100\t00000000\t0\t0\t0\n"));
        assert!(!ipv4_default(b"hdr\nlo\t00000000\t00000000\t0001\t0\t0\t100\t00000000\t0\t0\t0\n"));
        // The header line never counts, even if it looked like a route.
        assert!(!ipv4_default(b"eth0\t00000000\t00000000\t0001\t0\t0\t0\t00000000\t0\t0\t0\n"));

        assert!(ipv6_default(V6_ONLINE));
        assert!(!ipv6_default(V6_OFFLINE), "the unreachable route on lo is not online");
        assert!(!ipv6_default(b""));
        // A /64 is not a default route.
        assert!(!ipv6_default(b"20010db8000000000000000000000000 40 00000000000000000000000000000000 00 00000000000000000000000000000000 00000100 00000001 00000000 00000001    wlan0\n"));
    }

    #[test]
    fn waiting_ends_when_online_and_is_bounded_without() {
        // Never online: gives up after the timeout, not before and not much later.
        let started = time::now_ns();
        let mut pauses = 0u32;
        let mut longest = 0u64;
        let r = wait_until(
            120_000_000,
            &mut || false,
            &mut |ns| {
                pauses += 1;
                longest = longest.max(ns);
                sys::clock_nanosleep(sys::CLOCK_MONOTONIC, ns.min(20_000_000));
            },
        );
        let took = time::now_ns() - started;
        assert!(!r);
        assert!(took >= 120_000_000 && took < 1_000_000_000, "gave up after {} ms", took / 1_000_000);
        assert!(pauses >= 2 && longest <= 120_000_000, "{pauses} pauses, longest {longest} ns");

        // Online on the third look: returns at once then, without waiting out the timeout.
        let mut looks = 0;
        let started = time::now_ns();
        let r = wait_until(30_000_000_000, &mut || { looks += 1; looks == 3 }, &mut |_| {});
        assert!(r && looks == 3);
        assert!(time::now_ns() - started < 1_000_000_000);

        // A long timeout is still re-checked at least once a second.
        let first = core::cell::Cell::new(0u64);
        wait_until(60_000_000_000, &mut || first.get() != 0, &mut |ns| first.set(ns));
        assert_eq!(first.get(), MAX_PAUSE_NS);

        // Zero: one look, no pause.
        let mut paused = false;
        assert!(!wait_until(0, &mut || false, &mut |_| paused = true));
        assert!(!paused);
    }

    #[test]
    fn route_changes_wake_the_wait() {
        // A recv timeout that is not a whole number of seconds used to be
        // refused (EDOM: microseconds were written as nanoseconds), which
        // would have made every pause a busy fallback.
        let Some(fd) = subscribe() else { return }; // no rtnetlink here
        for ms in [1, 150, 999, 1500] {
            assert_eq!(sys::set_recv_timeout(fd, ms), Ok(()), "a {ms} ms receive timeout was refused");
        }
        let started = time::now_ns();
        pause(Some(fd), 150_000_000);
        let took = time::now_ns() - started;
        sys::close_quiet(fd);
        assert!(took >= 100_000_000 && took < 1_000_000_000, "a 150 ms pause took {} ms", took / 1_000_000);
    }
}

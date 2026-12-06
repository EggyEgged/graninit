//! `graninit mount-local`: mounts the local file systems of `/etc/fstab` other
//! than `/` and enables swap, once the device manager has run.
//!
//! `builtin = "fstab-root"` (PID 1, before the device manager) does `/`;
//! `UUID=`, `LABEL=`, `PARTUUID=` and `PARTLABEL=` entries for other disks need
//! the `/dev/disk/by-*` links that udev makes, so this runs after
//! `udev-trigger`. A link that is still missing after a short wait (udev has
//! not finished, or the system uses BusyBox mdev, which makes none) is looked
//! for by reading the superblocks and partition tables (see `blkid`).
//!
//! PID 1 never runs it: link/cold.ld keeps this module in the client-only
//! segment.

use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;
use core::cell::RefCell;

use crate::blkid::{self, Found};
use crate::builtins::{self, FsckIo, MountJob, Scope};
use crate::sys::{self, RawFd};
use crate::time;

/// Help text, kept with this module's code rather than in PID 1's `.rodata`.
#[link_section = ".graninit.cold"]
static USAGE_BYTES: [u8; USAGE.len()] = crate::fmt::const_bytes(USAGE);

const USAGE: &str = "\
usage: graninit mount-local [--timeout SECONDS]

Mounts the local file systems of /etc/fstab other than / and enables swap.
UUID=, LABEL=, PARTUUID= and PARTLABEL= devices are waited for up to SECONDS
(default 5) in /dev/disk/by-*, then looked for by reading the devices.
Exits 0, or 1 if something that is not marked nofail failed.
";

fn print(fd: RawFd, s: &[u8]) {
    let _ = sys::write_all(fd, s);
}

/// Splits `/dev/disk/by-KIND/VALUE` into the fstab tag and the unescaped value.
fn tag_of(path: &str) -> Option<(&'static str, String)> {
    let rest = path.strip_prefix("/dev/disk/by-")?;
    let (kind, value) = rest.split_once('/')?;
    let tag = match kind {
        "uuid" => "UUID",
        "label" => "LABEL",
        "partuuid" => "PARTUUID",
        "partlabel" => "PARTLABEL",
        _ => return None,
    };
    Some((tag, unescape(value)))
}

/// Undoes udev's `\xHH` escapes (see `builtins::udev_escape`).
fn unescape(s: &str) -> String {
    let b = s.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'\\' && i + 4 <= b.len() && b[i + 1] == b'x' {
            let hex = core::str::from_utf8(&b[i + 2..i + 4]).unwrap_or("zz");
            if let Ok(v) = u8::from_str_radix(hex, 16) {
                out.push(v);
                i += 4;
                continue;
            }
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Waits for `path` to appear, until `deadline` (boot clock).
fn wait_for(path: &str, deadline: u64) -> bool {
    loop {
        if sys::exists(path.as_bytes()) {
            return true;
        }
        let now = time::now_ns();
        if now >= deadline {
            return false;
        }
        sys::clock_nanosleep(sys::CLOCK_MONOTONIC, (deadline - now).min(50_000_000));
    }
}

/// Points `spec` at a device that exists: the link itself, or what the
/// superblocks say. Left alone when nothing is found: the mount then reports
/// the missing device.
fn resolve_spec(spec: &mut String, deadline: u64, scan: &RefCell<Option<Vec<Found>>>) {
    let Some((tag, value)) = tag_of(spec) else { return };
    if wait_for(spec, deadline) {
        return;
    }
    let mut cache = scan.borrow_mut();
    let found = cache.get_or_insert_with(blkid::scan);
    if let Some(dev) = blkid::lookup(found, tag, &value) {
        *spec = dev.to_string();
    }
}

fn effective_timeout_s(default_s: u64, per_job: Option<u64>) -> u64 {
    per_job.unwrap_or(default_s).min(600)
}

#[cold]
#[inline(never)]
pub fn run(args: &[&str]) -> i32 {
    let mut timeout_s: u64 = 5;
    let mut i = 0;
    while i < args.len() {
        match args[i] {
            "--timeout" => {
                i += 1;
                match args.get(i).and_then(|s| s.parse::<u64>().ok()) {
                    Some(v) if v <= 600 => timeout_s = v,
                    _ => {
                        print(2, b"graninit: mount-local: --timeout expects a number of seconds (0-600)\n");
                        return 2;
                    }
                }
            }
            "-h" | "--help" => {
                print(1, &USAGE_BYTES);
                return 0;
            }
            other => {
                print(2, format!("graninit: mount-local: unknown argument '{other}'\n").as_bytes());
                print(2, &USAGE_BYTES);
                return 2;
            }
        }
        i += 1;
    }

    let t0 = time::now_ns();
    let scan: RefCell<Option<Vec<Found>>> = RefCell::new(None);
    let resolve = |mounts: &mut [MountJob], swaps: &mut [(String, bool)]| {
        for m in mounts.iter_mut() {
            let eff = effective_timeout_s(timeout_s, m.device_timeout_s);
            let deadline = t0.saturating_add(eff.saturating_mul(1_000_000_000));
            resolve_spec(&mut m.spec, deadline, &scan);
        }
        let swap_deadline = t0.saturating_add(timeout_s.saturating_mul(1_000_000_000));
        for (spec, _) in swaps.iter_mut() {
            resolve_spec(spec, swap_deadline, &scan);
        }
    };
    let devnull = sys::open(b"/dev/null", sys::o::RDONLY | sys::o::CLOEXEC, 0).unwrap_or(0);
    match builtins::mount_fstab_scoped(b"/etc/fstab", FsckIo { stdin: devnull, out: 2 }, Scope::LocalOnly, Some(&resolve)) {
        Ok((n, problems)) => {
            for p in &problems {
                print(2, format!("graninit: mount-local: {p}\n").as_bytes());
            }
            print(1, format!("graninit: mount-local: {n} mounted or enabled\n").as_bytes());
            if problems.is_empty() {
                0
            } else {
                1
            }
        }
        Err(e) => {
            print(2, format!("graninit: mount-local: cannot read /etc/fstab: {e}\n").as_bytes());
            1
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tags_and_escapes() {
        assert_eq!(tag_of("/dev/disk/by-uuid/abc-1"), Some(("UUID", "abc-1".to_string())));
        assert_eq!(tag_of("/dev/disk/by-label/My\\x20Data"), Some(("LABEL", "My Data".to_string())));
        assert_eq!(tag_of("/dev/disk/by-partlabel/a\\x2fb"), Some(("PARTLABEL", "a/b".to_string())));
        assert_eq!(tag_of("/dev/disk/by-id/ata-x"), None);
        assert_eq!(tag_of("/dev/sda1"), None);
        // What `udev_escape` writes comes back.
        for s in ["plain", "with space", "a/b", "ü ber", "x\\y"] {
            assert_eq!(unescape(&builtins::udev_escape(s)), s, "{s}");
        }
        assert_eq!(unescape("bad\\xZZ"), "bad\\xZZ");
        assert_eq!(effective_timeout_s(5, None), 5);
        assert_eq!(effective_timeout_s(5, Some(30)), 30);
        assert_eq!(effective_timeout_s(5, Some(9999)), 600);
    }
}

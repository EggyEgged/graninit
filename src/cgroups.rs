//! Per-unit Linux cgroup v2 isolation, resource limits, and subtree killing.
//!
//! Only activated when at least one unit configures cgroup v2 isolation,
//! resource limits (`memory_max`, `cpu_quota`, `pids_max`, ...), or
//! `kill_mode = "cgroup" | "mixed"`. Minimal setups without those keys pay zero
//! extra syscalls at boot.

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

use crate::config::{CgroupCfg, LimitVal};
use crate::fmt::Out;
use crate::sys::{self, RawFd};

const ROOT: &str = "/sys/fs/cgroup";
const SLICE: &str = "/sys/fs/cgroup/graninit.slice";
const INIT_SCOPE: &str = "/sys/fs/cgroup/init.scope";

/// Writes `value` into a sysfs/cgroup2 control file (`path` without NUL).
fn write_ctrl(path: &str, value: &[u8]) -> sys::Res<()> {
    let fd = sys::open(path.as_bytes(), sys::o::WRONLY, 0)?;
    let r = sys::write_all(fd, value);
    sys::close_quiet(fd);
    r
}

fn enable_controllers(dir: &str, controllers: &[&str]) {
    let ctrl_path = format!("{dir}/cgroup.subtree_control");
    for c in controllers {
        let mut buf = [0u8; 32];
        let mut out = Out::new(&mut buf);
        out.byte(b'+');
        out.push_str(c);
        out.byte(b'\n');
        let _ = write_ctrl(&ctrl_path, out.as_bytes());
    }
}

fn format_limit(val: LimitVal, suffix: &str) -> Vec<u8> {
    let mut buf = [0u8; 48];
    let mut out = Out::new(&mut buf);
    match val {
        LimitVal::Max => out.push_str("max"),
        LimitVal::Val(n) => out.uint(n),
    }
    out.push_str(suffix);
    out.as_bytes().to_vec()
}

/// Initializes `/sys/fs/cgroup/init.scope` and `/sys/fs/cgroup/graninit.slice`.
///
/// Moves PID 1 into `init.scope` so cgroup v2's "no internal processes" rule
/// allows enabling controllers on the root `cgroup.subtree_control`.
pub fn init_hierarchy() -> Result<Vec<&'static str>, String> {
    match sys::fs_type(ROOT.as_bytes()) {
        Ok(sys::CGROUP2_SUPER_MAGIC) => {}
        Ok(_) => return Err("/sys/fs/cgroup is not unified cgroup2".into()),
        Err(e) => return Err(format!("cannot stat /sys/fs/cgroup: {e}")),
    }
    if let Err(e) = sys::mkdir(INIT_SCOPE.as_bytes(), 0o755) {
        if e != sys::Errno::EXIST {
            return Err(format!("cannot create {INIT_SCOPE}: {e}"));
        }
    }
    let _ = write_ctrl(&format!("{INIT_SCOPE}/cgroup.procs"), b"0\n");

    if let Err(e) = sys::mkdir(SLICE.as_bytes(), 0o755) {
        if e != sys::Errno::EXIST {
            return Err(format!("cannot create {SLICE}: {e}"));
        }
    }

    let avail_bytes = sys::read_file(format!("{ROOT}/cgroup.controllers").as_bytes(), 4096)
        .map_err(|e| format!("cannot read root cgroup.controllers: {e}"))?;
    let avail_str = core::str::from_utf8(&avail_bytes).unwrap_or("");
    let mut active = Vec::new();
    for want in ["cpu", "memory", "pids", "io"] {
        if avail_str.split_ascii_whitespace().any(|c| c == want) {
            active.push(want);
        }
    }
    enable_controllers(ROOT, &active);
    enable_controllers(SLICE, &active);
    Ok(active)
}

/// Creates `/sys/fs/cgroup/graninit.slice/<unit>` (plus a leaf `<unit>/service`
/// when `cfg.delegate` is true), applies configured limits, and returns the
/// NUL-terminated path to the `cgroup.procs` file children should join.
pub fn setup_unit(unit: &str, cfg: &CgroupCfg, controllers: &[&str]) -> Result<Vec<u8>, String> {
    let dir = format!("{SLICE}/{unit}");
    if let Err(e) = sys::mkdir(dir.as_bytes(), 0o755) {
        if e != sys::Errno::EXIST {
            return Err(format!("mkdir {dir}: {e}"));
        }
    }
    if let Some(v) = cfg.memory_max {
        write_ctrl(&format!("{dir}/memory.max"), &format_limit(v, "\n"))
            .map_err(|e| format!("memory.max: {e}"))?;
    }
    if let Some(v) = cfg.memory_high {
        write_ctrl(&format!("{dir}/memory.high"), &format_limit(v, "\n"))
            .map_err(|e| format!("memory.high: {e}"))?;
    }
    if let Some(v) = cfg.cpu_max_us {
        write_ctrl(&format!("{dir}/cpu.max"), &format_limit(v, " 100000\n"))
            .map_err(|e| format!("cpu.max: {e}"))?;
    }
    if let Some(w) = cfg.cpu_weight {
        let mut buf = [0u8; 24];
        let mut out = Out::new(&mut buf);
        out.uint(w as u64);
        out.byte(b'\n');
        write_ctrl(&format!("{dir}/cpu.weight"), out.as_bytes()).map_err(|e| format!("cpu.weight: {e}"))?;
    }
    if let Some(v) = cfg.pids_max {
        write_ctrl(&format!("{dir}/pids.max"), &format_limit(v, "\n"))
            .map_err(|e| format!("pids.max: {e}"))?;
    }

    let procs_dir = if cfg.delegate {
        enable_controllers(&dir, controllers);
        let leaf = format!("{dir}/service");
        if let Err(e) = sys::mkdir(leaf.as_bytes(), 0o755) {
            if e != sys::Errno::EXIST {
                return Err(format!("mkdir {leaf}: {e}"));
            }
        }
        leaf
    } else {
        dir
    };

    let mut procs = format!("{procs_dir}/cgroup.procs").into_bytes();
    procs.push(0);
    Ok(procs)
}

/// Joins the cgroup at `procs_nul` (`...\0`) from the spawning child before `execve`.
/// Must allocate zero heap memory.
#[inline]
pub fn join_self(procs_nul: *const u8) -> sys::Res<()> {
    let fd: RawFd = unsafe {
        sys::ck(sys::sc4(
            sys::nr::OPENAT,
            sys::AT_FDCWD as usize,
            procs_nul as usize,
            (sys::o::WRONLY | sys::o::CLOEXEC) as usize,
            0,
        ))? as RawFd
    };
    let r = sys::write_all(fd, b"0\n");
    sys::close_quiet(fd);
    r
}

/// Parses one `cgroup.procs` line: a decimal PID and nothing else.
fn parse_pid(line: &[u8]) -> Option<i32> {
    if line.is_empty() || line.len() > 10 || !line.iter().all(u8::is_ascii_digit) {
        return None;
    }
    line.iter().try_fold(0i32, |v, &b| v.checked_mul(10)?.checked_add((b - b'0') as i32))
}

/// Streams the PIDs of a `cgroup.procs` file, read through `read` in chunks
/// of any size, to `f`. Only newline-terminated lines count: a line cut off
/// by the end of the data (or by a reader error) is never taken for a PID,
/// since its digits so far are those of some other process's PID.
/// Allocation-free.
pub(crate) fn for_each_pid(mut read: impl FnMut(&mut [u8]) -> sys::Res<usize>, mut f: impl FnMut(i32)) {
    let mut buf = [0u8; 4096];
    // Bytes of an unfinished line at the start of `buf`.
    let mut have = 0;
    // A line longer than the buffer (never a PID) is skipped to its end.
    let mut skipping = false;
    loop {
        if have == buf.len() {
            have = 0;
            skipping = true;
        }
        let end = match read(&mut buf[have..]) {
            Ok(0) | Err(_) => return,
            Ok(n) => have + n,
        };
        let mut start = 0;
        while let Some(nl) = buf[start..end].iter().position(|&b| b == b'\n') {
            if !skipping {
                if let Some(pid) = parse_pid(&buf[start..start + nl]) {
                    f(pid);
                }
            }
            skipping = false;
            start += nl + 1;
        }
        buf.copy_within(start..end, 0);
        have = end - start;
    }
}

/// Deepest cgroup nesting [`kill_unit`] descends into below a unit.
const MAX_DEPTH: u32 = 16;

/// Sends `sig` to every process in the cgroup open as `dir` and in all its
/// descendants (a delegated unit puts its processes in `service/` and may
/// make further cgroups of its own). Returns whether any signal was sent.
fn signal_subtree(dir: RawFd, sig: i32, depth: u32) -> bool {
    let mut signaled = false;
    if let Ok(fd) = sys::openat(dir, b"cgroup.procs", sys::o::RDONLY, 0) {
        for_each_pid(
            |buf| sys::read(fd, buf),
            |pid| {
                if pid > 1 && sys::kill(pid, sig).is_ok() {
                    signaled = true;
                }
            },
        );
        sys::close_quiet(fd);
    }
    if depth < MAX_DEPTH {
        let _ = sys::read_dir_each_fd(dir, |name, dtype| {
            if matches!(dtype, sys::DT_DIR | sys::DT_UNKNOWN) {
                if let Ok(sub) = sys::openat(dir, name, sys::o::RDONLY | sys::o::DIRECTORY | sys::o::NOFOLLOW, 0) {
                    signaled |= signal_subtree(sub, sig, depth + 1);
                    sys::close_quiet(sub);
                }
            }
            true
        });
    }
    signaled
}

/// Returns `true` if `pid` (> 1) currently lives inside `name`'s cgroup subtree
/// (`/sys/fs/cgroup/graninit.slice/<name>`, including delegated child cgroups).
/// Allocation-free: safe to call from PID 1 after `seal_heap()`.
pub fn contains_pid(name: &str, pid: i32) -> bool {
    if pid <= 1 {
        return false;
    }
    let mut path = [0u8; 160];
    let len = {
        let mut out = Out::new(&mut path);
        out.push_str(SLICE);
        out.byte(b'/');
        out.push_str(name);
        out.len()
    };
    let Ok(dir) = sys::open(&path[..len], sys::o::RDONLY | sys::o::DIRECTORY | sys::o::NOFOLLOW, 0) else {
        return false;
    };
    let found = subtree_contains_pid(dir, pid, 0);
    sys::close_quiet(dir);
    found
}

/// Checks if `dir` or any subdirectory (up to `MAX_DEPTH`) contains `pid` in `cgroup.procs`.
pub(crate) fn subtree_contains_pid(dir: RawFd, pid: i32, depth: u32) -> bool {
    let mut found = false;
    if let Ok(fd) = sys::openat(dir, b"cgroup.procs", sys::o::RDONLY, 0) {
        for_each_pid(
            |buf| sys::read(fd, buf),
            |p| {
                if p == pid {
                    found = true;
                }
            },
        );
        sys::close_quiet(fd);
    }
    if found {
        return true;
    }
    if depth < MAX_DEPTH {
        let _ = sys::read_dir_each_fd(dir, |name, dtype| {
            if matches!(dtype, sys::DT_DIR | sys::DT_UNKNOWN) {
                if let Ok(sub) = sys::openat(dir, name, sys::o::RDONLY | sys::o::DIRECTORY | sys::o::NOFOLLOW, 0) {
                    if subtree_contains_pid(sub, pid, depth + 1) {
                        found = true;
                    }
                    sys::close_quiet(sub);
                }
            }
            !found
        });
    }
    found
}

/// Returns the single live PID (> 1) in `name`'s cgroup subtree if there is
/// uniquely one process left; returns `None` if zero or multiple exist.
/// Allocation-free.
pub fn single_child_pid(name: &str) -> Option<i32> {
    let mut path = [0u8; 160];
    let len = {
        let mut out = Out::new(&mut path);
        out.push_str(SLICE);
        out.byte(b'/');
        out.push_str(name);
        out.len()
    };
    let dir = sys::open(&path[..len], sys::o::RDONLY | sys::o::DIRECTORY | sys::o::NOFOLLOW, 0).ok()?;
    let (mut count, mut sole) = (0usize, 0i32);
    subtree_collect_single(dir, 0, &mut count, &mut sole);
    sys::close_quiet(dir);
    if count == 1 && sole > 1 { Some(sole) } else { None }
}

fn subtree_collect_single(dir: RawFd, depth: u32, count: &mut usize, sole: &mut i32) {
    if let Ok(fd) = sys::openat(dir, b"cgroup.procs", sys::o::RDONLY, 0) {
        for_each_pid(
            |buf| sys::read(fd, buf),
            |p| {
                if p > 1 {
                    *count += 1;
                    *sole = p;
                }
            },
        );
        sys::close_quiet(fd);
    }
    if *count <= 1 && depth < MAX_DEPTH {
        let _ = sys::read_dir_each_fd(dir, |name, dtype| {
            if matches!(dtype, sys::DT_DIR | sys::DT_UNKNOWN) {
                if let Ok(sub) = sys::openat(dir, name, sys::o::RDONLY | sys::o::DIRECTORY | sys::o::NOFOLLOW, 0) {
                    subtree_collect_single(sub, depth + 1, count, sole);
                    sys::close_quiet(sub);
                }
            }
            *count <= 1
        });
    }
}

/// Whether `cgroup.events` of the cgroup open as `dir` says `frozen 1`.
fn is_frozen(dir: RawFd) -> bool {
    let Ok(fd) = sys::openat(dir, b"cgroup.events", sys::o::RDONLY, 0) else { return false };
    let mut buf = [0u8; 256];
    let n = sys::read(fd, &mut buf).unwrap_or(0);
    sys::close_quiet(fd);
    buf[..n].split(|&b| b == b'\n').any(|l| l == b"frozen 1")
}

/// Writes `value` to `name` inside the cgroup open as `dir`.
fn write_in(dir: RawFd, name: &[u8], value: &[u8]) -> sys::Res<()> {
    let fd = sys::openat(dir, name, sys::o::WRONLY, 0)?;
    let r = sys::write_all(fd, value);
    sys::close_quiet(fd);
    r
}

/// Freezes the cgroup subtree open as `dir` unless something else already
/// has (that freeze is left alone). Returns whether we froze it, and so must
/// thaw it. Waits a little for the freeze to complete: a frozen process
/// cannot exit, so its PID cannot be handed to some other process between
/// reading `cgroup.procs` and `kill()`.
fn freeze(dir: RawFd) -> bool {
    let mut cur = [0u8; 8];
    let Ok(fd) = sys::openat(dir, b"cgroup.freeze", sys::o::RDONLY, 0) else { return false }; // kernel < 5.2
    let n = sys::read(fd, &mut cur).unwrap_or(0);
    sys::close_quiet(fd);
    if cur[..n].trim_ascii() != b"0" || write_in(dir, b"cgroup.freeze", b"1\n").is_err() {
        return false;
    }
    // Normally a matter of microseconds; a process stuck in the kernel can
    // hold it up, and PID 1 does not wait on it for more than ~20 ms.
    for _ in 0..20 {
        if is_frozen(dir) {
            break;
        }
        sys::clock_nanosleep(sys::CLOCK_MONOTONIC, 1_000_000);
    }
    true
}

/// Signals every process inside unit `name`'s cgroup subtree (nested
/// cgroups included). Returns `true` if `cgroup.kill` or `cgroup.procs`
/// handled the request. Allocation-free: it runs on every stop.
pub fn kill_unit(name: &str, sig: i32) -> bool {
    let mut path = [0u8; 160];
    let mut out = Out::new(&mut path);
    out.push_str(SLICE);
    out.byte(b'/');
    out.push_str(name);
    if out.truncated() {
        return false;
    }
    let Ok(dir) = sys::open(out.as_bytes(), sys::o::RDONLY | sys::o::DIRECTORY | sys::o::NOFOLLOW, 0) else { return false };
    // cgroup.kill (Linux 5.14) is atomic and covers the whole subtree.
    if sig == sys::SIGKILL && write_in(dir, b"cgroup.kill", b"1\n").is_ok() {
        sys::close_quiet(dir);
        return true;
    }
    let thaw = freeze(dir);
    let signaled = signal_subtree(dir, sig, 0);
    if thaw {
        // Signals sent while frozen are delivered now.
        let _ = write_in(dir, b"cgroup.freeze", b"0\n");
    }
    sys::close_quiet(dir);
    signaled
}

/// Removes an empty unit cgroup directory on reload/cleanup.
pub fn remove_unit(name: &str) {
    let mut path = [0u8; 160];
    {
        let mut out = Out::new(&mut path);
        out.push_str(SLICE);
        out.byte(b'/');
        out.push_str(name);
        out.push_str("/service");
        let _ = sys::rmdir(out.as_bytes());
    }
    let mut out = Out::new(&mut path);
    out.push_str(SLICE);
    out.byte(b'/');
    out.push_str(name);
    let _ = sys::rmdir(out.as_bytes());
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A `cgroup.procs` reader that hands out `text` in chunks of the given
    /// sizes (cycled), then optionally fails instead of reporting EOF.
    fn chunked<'a>(text: &'a [u8], sizes: &'a [usize], fail_at_end: bool) -> impl FnMut(&mut [u8]) -> sys::Res<usize> + 'a {
        let (mut off, mut k) = (0usize, 0usize);
        move |buf: &mut [u8]| {
            if off == text.len() {
                return if fail_at_end { Err(sys::Errno::IO) } else { Ok(0) };
            }
            let n = sizes[k % sizes.len()].min(buf.len()).min(text.len() - off);
            k += 1;
            buf[..n].copy_from_slice(&text[off..off + n]);
            off += n;
            Ok(n)
        }
    }

    fn pids_of(text: &[u8], sizes: &[usize], fail_at_end: bool) -> Vec<i32> {
        let mut out = Vec::new();
        for_each_pid(chunked(text, sizes, fail_at_end), |p| out.push(p));
        out
    }

    #[test]
    fn cgroup_procs_beyond_4_kib_are_all_read_and_never_truncated() {
        // ~3000 PIDs of 1..7 digits: well past the 4 KiB the old reader
        // stopped at, with lines straddling every chunk boundary.
        let want: Vec<i32> = (0..3000).map(|i| [7, 42, 913, 4096, 31337, 271828, 4194303][i % 7] + i as i32).collect();
        let text: String = want.iter().map(|p| format!("{p}\n")).collect();
        assert!(text.len() > 3 * 4096);
        for sizes in [&[4096usize][..], &[1], &[3, 7, 1], &[4095, 2, 4096], &[13, 4096, 5]] {
            assert_eq!(pids_of(text.as_bytes(), sizes, false), want, "chunk sizes {sizes:?}");
        }
    }

    #[test]
    fn a_cut_off_line_is_never_taken_for_a_pid() {
        // The old reader parsed "12" out of a truncated "12345": some other
        // process entirely. Without its newline a line is not a PID.
        assert_eq!(pids_of(b"100\n200\n12345", &[4096], false), [100, 200]);
        assert_eq!(pids_of(b"100\n200\n123", &[5, 1], true), [100, 200]);
        assert_eq!(pids_of(b"100\n2", &[4], true), [100]);
        // Exactly 4096 bytes up to a line cut by the end of the buffer.
        let mut text = "9\n".repeat(2047).into_bytes();
        text.extend_from_slice(b"77");
        assert_eq!(text.len(), 4096);
        assert_eq!(pids_of(&text, &[4096], false).len(), 2047);
    }

    #[test]
    fn junk_in_cgroup_procs_is_skipped() {
        let mut text = b"abc\n\n-5\n99999999999\n".to_vec();
        text.extend_from_slice(&[b'1'; 5000]);
        text.extend_from_slice(b"\n4242\n");
        assert_eq!(pids_of(&text, &[4096], false), [4242]);
        assert_eq!(pids_of(&text, &[1000, 9], false), [4242]);
    }

    #[test]
    fn limit_formatting() {
        assert_eq!(format_limit(LimitVal::Max, "\n"), b"max\n");
        assert_eq!(format_limit(LimitVal::Val(536_870_912), "\n"), b"536870912\n");
        assert_eq!(format_limit(LimitVal::Val(50_000), " 100000\n"), b"50000 100000\n");
        assert_eq!(format_limit(LimitVal::Max, " 100000\n"), b"max 100000\n");
    }

    #[test]
    fn subtree_contains_pid_checks_root_and_nested_delegated_dir() {
        let t = crate::paths::tests::Tree::new("cg-contains");
        t.file("cgroup.procs", "100\n200\n");
        t.file("service/cgroup.procs", "333\n");
        let dfd = sys::open(t.root.as_bytes(), sys::o::RDONLY | sys::o::DIRECTORY, 0).unwrap();
        assert!(subtree_contains_pid(dfd, 100, 0));
        assert!(subtree_contains_pid(dfd, 333, 0));
        assert!(!subtree_contains_pid(dfd, 999, 0));
        assert!(!subtree_contains_pid(dfd, 1, 0));
        sys::close_quiet(dfd);
    }
}

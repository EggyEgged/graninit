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

/// Signals every process inside unit `name`'s cgroup subtree. Returns `true`
/// if `cgroup.kill` or `cgroup.procs` handled the request.
pub fn kill_unit(name: &str, sig: i32) -> bool {
    let mut path = [0u8; 160];
    if sig == sys::SIGKILL {
        let mut out = Out::new(&mut path);
        out.push_str(SLICE);
        out.byte(b'/');
        out.push_str(name);
        out.push_str("/cgroup.kill");
        if let Ok(fd) = sys::open(out.as_bytes(), sys::o::WRONLY, 0) {
            let ok = sys::write_all(fd, b"1\n").is_ok();
            sys::close_quiet(fd);
            if ok {
                return true;
            }
        }
    }

    let mut signaled = false;
    for suffix in ["/cgroup.procs", "/service/cgroup.procs"] {
        let mut out = Out::new(&mut path);
        out.push_str(SLICE);
        out.byte(b'/');
        out.push_str(name);
        out.push_str(suffix);
        let Ok(fd) = sys::open(out.as_bytes(), sys::o::RDONLY, 0) else { continue };
        let mut buf = [0u8; 4096];
        let mut len = 0usize;
        loop {
            match sys::read(fd, &mut buf[len..]) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    len += n;
                    if len == buf.len() {
                        break;
                    }
                }
            }
        }
        sys::close_quiet(fd);
        for line in buf[..len].split(|&b| b == b'\n') {
            if line.is_empty() {
                continue;
            }
            let mut pid: i32 = 0;
            let mut valid = true;
            for &b in line {
                if !b.is_ascii_digit() {
                    valid = false;
                    break;
                }
                pid = pid.saturating_mul(10).saturating_add((b - b'0') as i32);
            }
            if valid && pid > 1 {
                if sys::kill(pid, sig).is_ok() {
                    signaled = true;
                }
            }
        }
    }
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

    #[test]
    fn limit_formatting() {
        assert_eq!(format_limit(LimitVal::Max, "\n"), b"max\n");
        assert_eq!(format_limit(LimitVal::Val(536_870_912), "\n"), b"536870912\n");
        assert_eq!(format_limit(LimitVal::Val(50_000), " 100000\n"), b"50000 100000\n");
        assert_eq!(format_limit(LimitVal::Max, " 100000\n"), b"max 100000\n");
    }
}

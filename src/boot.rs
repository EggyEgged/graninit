//! What PID 1 does before anything else: its own descriptors, kernel
//! filesystems, and reading the kernel command line.

use alloc::string::String;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, Ordering};

use crate::sys::{self, RawFd};

pub const CONF_PATH: &[u8] = b"/etc/graninit/graninit.conf";

/// Makes sure descriptors 0, 1 and 2 are open. Services are started by
/// dup-ing onto exactly these numbers, so PID 1 must never have one of them
/// free: a later `open()` could land there and be overwritten.
pub fn ensure_stdio() -> sys::Res<()> {
    let mut filler: Option<RawFd> = None;
    let mut extra_close: Option<RawFd> = None;
    // Bitmask of descriptors 0..3 that need FD_CLOEXEC cleared: either an
    // existing fd that had FD_CLOEXEC set, or one filled directly by open/pipe2
    // (dup3 clears O_CLOEXEC automatically when src != fd).
    let mut clear_cloexec: u8 = 0;
    for fd in 0..3 {
        if let Ok(flags) = sys::fcntl(fd, sys::F_GETFD) {
            if (flags & sys::FD_CLOEXEC) != 0 {
                clear_cloexec |= 1 << fd;
            }
            continue;
        }
        let src = match filler {
            Some(n) if n != fd => n,
            _ => {
                let n = match sys::open(b"/dev/null", sys::o::RDWR, 0) {
                    Ok(n) => n,
                    // No /dev yet: any descriptor keeps the slot occupied.
                    Err(_) => {
                        let [r, w] = sys::pipe2()?;
                        extra_close = Some(w);
                        r
                    }
                };
                filler = Some(n);
                n
            }
        };
        if src != fd {
            sys::dup3(src, fd)?;
        } else {
            clear_cloexec |= 1 << fd;
        }
    }
    if let Some(n) = filler {
        if n > 2 {
            sys::close_quiet(n);
        }
    }
    if let Some(w) = extra_close {
        if w > 2 {
            sys::close_quiet(w);
        }
    }
    // A slot filled by open() or pipe2() above landed there directly, with
    // the O_CLOEXEC every graninit descriptor gets: services that inherit it
    // (`output = "inherit"`) would then start with it closed.
    for fd in 0..3 {
        if (clear_cloexec & (1 << fd)) != 0 {
            let _ = sys::fcntl_arg(fd, sys::F_SETFD, 0);
        }
    }
    Ok(())
}

/// Names PID 1 in listings, makes it the reaper of orphans, and traps
/// Ctrl-Alt-Del.
pub fn name_pid1() {
    let mut name = *b"graninit\0\0\0\0\0\0\0\0";
    let _ = sys::prctl(sys::PR_SET_NAME, name.as_mut_ptr() as usize);
    let _ = sys::prctl(sys::PR_SET_CHILD_SUBREAPER, 1);
    // Out of the box the kernel answers Ctrl-Alt-Del with an immediate
    // reset: no sync, no unmount, and `ctrl_alt_del` in graninit.conf never
    // consulted. With this it sends PID 1 SIGINT instead, handled in
    // supervise.rs. Inside a PID namespace the kernel refuses it (EINVAL),
    // and there is no console keyboard to trap anyway.
    let _ = sys::reboot(sys::LINUX_REBOOT_CMD_CAD_OFF);
}

/// `oom_score_adj` of PID 1 itself: the OOM killer never picks it.
pub const PID1_OOM_SCORE_ADJ: i32 = -1000;

static OOM_PROTECTED: AtomicBool = AtomicBool::new(false);

/// Keeps PID 1 alive under memory pressure. Needs `/proc`, so it runs after
/// [`mount_pseudo`]. Every child resets its own value before `execve` (see
/// `exec`), since the kernel would otherwise hand -1000 down to all of them.
pub fn protect_pid1() -> sys::Res<()> {
    let res = crate::exec::set_own_oom_score_adj(PID1_OOM_SCORE_ADJ);
    OOM_PROTECTED.store(res.is_ok(), Ordering::Relaxed);
    res
}

/// Whether [`protect_pid1`] succeeded, i.e. whether a child that fails to
/// reset its `oom_score_adj` is left immune to the OOM killer.
pub fn pid1_oom_protected() -> bool {
    OOM_PROTECTED.load(Ordering::Relaxed)
}

/// Reads `/proc/cmdline` directly into a stack buffer and parses flags with
/// zero heap allocation.
pub fn read_cmdline_opts() -> Cmdline {
    let Ok(fd) = sys::open(b"/proc/cmdline", sys::o::RDONLY, 0) else {
        return Cmdline::default();
    };
    let mut raw = core::mem::MaybeUninit::<[u8; 2048]>::uninit();
    let buf = unsafe { core::slice::from_raw_parts_mut(raw.as_mut_ptr() as *mut u8, 2048) };
    let n = sys::read(fd, buf).unwrap_or(0);
    sys::close_quiet(fd);
    let slice = &mut buf[..n];
    for b in slice.iter_mut() {
        if *b == 0 {
            *b = b' ';
        }
    }
    match core::str::from_utf8(slice) {
        Ok(s) => parse_cmdline(s),
        Err(_) => Cmdline::default(),
    }
}

/// Longest unit name a kernel command-line override can carry.
pub const CMDLINE_NAME: usize = 48;
/// Most `graninit.mask=` units one command line can name.
pub const CMDLINE_MASKS: usize = 8;

/// What the kernel command line asks of graninit. Fixed-size and `Copy`: it
/// is read before the heap is in use and never allocates.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Cmdline {
    /// `single` / `graninit.rescue` / `graninit.unit=rescue`: only the units
    /// marked `rescue` plus a shell.
    pub rescue: bool,
    /// `quiet` / `graninit.quiet`: no progress messages on the console.
    pub quiet: bool,
    /// `graninit.debug[=1]`: log every spawn, exit, timer and shutdown step.
    pub debug: bool,
    /// `selinux=0|1`: kernel SELinux override.
    pub selinux: Option<bool>,
    /// `enforcing=0|1`: override `SELINUX=enforcing` vs permissive at load.
    pub enforcing: Option<bool>,
    unit: [u8; CMDLINE_NAME],
    unit_len: u8,
    masks: [[u8; CMDLINE_NAME]; CMDLINE_MASKS],
    mask_len: [u8; CMDLINE_MASKS],
    nmasks: u8,
}

impl Default for Cmdline {
    fn default() -> Self {
        Cmdline {
            rescue: false,
            quiet: false,
            debug: false,
            selinux: None,
            enforcing: None,
            unit: [0; CMDLINE_NAME],
            unit_len: 0,
            masks: [[0; CMDLINE_NAME]; CMDLINE_MASKS],
            mask_len: [0; CMDLINE_MASKS],
            nmasks: 0,
        }
    }
}

impl Cmdline {
    /// `graninit.unit=NAME`, or `""`.
    pub fn unit(&self) -> &str {
        let len = (self.unit_len as usize).min(CMDLINE_NAME);
        self.unit.get(..len).and_then(|b| core::str::from_utf8(b).ok()).unwrap_or("")
    }

    pub fn mask_count(&self) -> usize {
        (self.nmasks as usize).min(CMDLINE_MASKS)
    }

    /// The `i`th `graninit.mask=` unit.
    pub fn mask(&self, i: usize) -> &str {
        let Some(m) = self.masks.get(i) else { return "" };
        let len = self.mask_len.get(i).copied().unwrap_or(0) as usize;
        m.get(..len.min(CMDLINE_NAME)).and_then(|b| core::str::from_utf8(b).ok()).unwrap_or("")
    }

    fn set_unit(&mut self, name: &str) {
        if name.len() <= CMDLINE_NAME {
            self.unit[..name.len()].copy_from_slice(name.as_bytes());
            self.unit_len = name.len() as u8;
        }
    }

    fn push_mask(&mut self, name: &str) {
        if name.is_empty() || name.len() > CMDLINE_NAME || (0..self.mask_count()).any(|i| self.mask(i) == name) {
            return;
        }
        let i = self.nmasks as usize;
        if i < CMDLINE_MASKS {
            self.masks[i][..name.len()].copy_from_slice(name.as_bytes());
            self.mask_len[i] = name.len() as u8;
            self.nmasks += 1;
        }
    }

    /// Adds what `other` asked for (the command line comes from two places:
    /// `/proc/cmdline` and the arguments the kernel passed to PID 1).
    pub fn merge(&mut self, other: &Cmdline) {
        self.rescue |= other.rescue;
        self.quiet |= other.quiet;
        self.debug |= other.debug;
        if self.selinux.is_none() {
            self.selinux = other.selinux;
        }
        if self.enforcing.is_none() {
            self.enforcing = other.enforcing;
        }
        if self.unit_len == 0 && other.unit_len != 0 {
            self.unit = other.unit;
            self.unit_len = other.unit_len;
        }
        for i in 0..other.mask_count() {
            self.push_mask(other.mask(i));
        }
    }
}

pub fn parse_cmdline(s: &str) -> Cmdline {
    let mut c = Cmdline::default();
    for token in s.split_ascii_whitespace() {
        let (key, val) = match token.split_once('=') {
            Some((k, v)) => (k, Some(v)),
            None => (token, None),
        };
        match key {
            "single" | "rescue" | "graninit.rescue" | "graninit-rescue" => c.rescue = true,
            "quiet" | "graninit.quiet" | "graninit-quiet" => c.quiet = true,
            "graninit.debug" | "graninit-debug" => c.debug = !matches!(val, Some("0" | "false" | "no" | "off")),
            "graninit.unit" | "graninit-unit" => {
                if let Some(v) = val {
                    if matches!(v, "rescue" | "rescue.target" | "single") {
                        c.rescue = true;
                    }
                    c.set_unit(v);
                }
            }
            "graninit.mask" | "graninit-mask" => {
                for name in val.unwrap_or("").split(',') {
                    c.push_mask(name);
                }
            }
            "selinux" => {
                c.selinux = match val {
                    Some("0" | "false" | "no" | "off") => Some(false),
                    Some("1" | "true" | "yes" | "on") => Some(true),
                    _ => c.selinux,
                };
            }
            "enforcing" => {
                c.enforcing = match val {
                    Some("0" | "false" | "no" | "off") => Some(false),
                    Some("1" | "true" | "yes" | "on") => Some(true),
                    _ => c.enforcing,
                };
            }
            _ => {}
        }
    }
    c
}

fn dev_of(path: &[u8]) -> Option<u64> {
    sys::stat(path).ok().map(|s| s.dev)
}

/// Outcome of [`mount_pseudo`].
pub struct MountReport {
    /// Problems the operator should see.
    pub warnings: Vec<String>,
    /// Mounts refused for lack of permission: normal inside containers.
    pub suppressed: Vec<String>,
}

/// Mounts the kernel filesystems PID 1 and every service rely on. Anything
/// that is already mounted is left alone.
pub fn mount_pseudo(mounts: bool, cgroup2: bool) -> MountReport {
    let mut report = MountReport { warnings: Vec::new(), suppressed: Vec::new() };
    if !mounts {
        return report;
    }
    let nosuid_nodev_noexec = sys::MS_NOSUID | sys::MS_NODEV | sys::MS_NOEXEC;

    let present = |target: &[u8], magics: &[u64]| matches!(sys::fs_type(target), Ok(t) if magics.contains(&t));
    let mut mount_if_needed = |what: &str, src: &[u8], target: &[u8], fstype: &[u8], flags: usize, data: Option<&[u8]>, magics: &[u64]| -> bool {
        if present(target, magics) {
            return true;
        }
        if !matches!(sys::stat(target), Ok(s) if s.is_dir()) {
            let _ = sys::mkdirs(target, 0o755);
        }
        if let Err(e) = sys::mount(Some(src), target, Some(fstype), flags, data) {
            // Fine if it showed up anyway. Without permission (containers) that
            // is expected and only worth a debug line; anything else is a warning.
            if !present(target, magics) {
                let detail = format!("cannot mount {what} on {}: {}", String::from_utf8_lossy(target), e);
                if e == sys::Errno::PERM {
                    report.suppressed.push(detail);
                } else {
                    report.warnings.push(detail);
                }
                return false;
            }
        }
        true
    };

    mount_if_needed("proc", b"proc", b"/proc", b"proc", nosuid_nodev_noexec, None, &[sys::PROC_SUPER_MAGIC]);
    let sys_ok = mount_if_needed("sysfs", b"sysfs", b"/sys", b"sysfs", nosuid_nodev_noexec, None, &[sys::SYSFS_MAGIC]);
    // devtmpfs reports TMPFS_MAGIC through statfs().
    let devtmpfs = [sys::DEVTMPFS_MAGIC, sys::TMPFS_MAGIC];
    let dev_ok = mount_if_needed("devtmpfs", b"devtmpfs", b"/dev", b"devtmpfs", sys::MS_NOSUID, Some(b"mode=0755"), &devtmpfs);

    // pts and shm only live on a tmpfs-style /dev.
    if dev_ok {
        // devtmpfs has no /dev/fd and std* links; systemd and most initramfs
        // tools add them and shells rely on them (`<(...)`, `/dev/stdin`).
        // One lstat when they are already there.
        if sys::lstat(b"/dev/fd").is_err() {
            for (target, link) in [
                (&b"/proc/self/fd"[..], &b"/dev/fd"[..]),
                (b"/proc/self/fd/0", b"/dev/stdin"),
                (b"/proc/self/fd/1", b"/dev/stdout"),
                (b"/proc/self/fd/2", b"/dev/stderr"),
            ] {
                let _ = sys::symlink(target, link);
            }
        }
        mount_if_needed("devpts", b"devpts", b"/dev/pts", b"devpts", sys::MS_NOSUID | sys::MS_NOEXEC, Some(b"mode=0620,gid=5,newinstance,ptmxmode=000"), &[sys::DEVPTS_SUPER_MAGIC]);
        mount_if_needed("shm", b"shm", b"/dev/shm", b"tmpfs", sys::MS_NOSUID | sys::MS_NODEV, Some(b"mode=1777"), &[sys::TMPFS_MAGIC]);
    }

    // /run: only if it is not already its own mount (tmpfs or a bind).
    let run_is_mount = match (dev_of(b"/"), dev_of(b"/run")) {
        (Some(a), Some(b)) => a != b,
        _ => true,
    };
    if !run_is_mount {
        mount_if_needed("tmpfs", b"run", b"/run", b"tmpfs", sys::MS_NOSUID | sys::MS_NODEV, Some(b"mode=0755"), &[sys::TMPFS_MAGIC]);
    }

    if cgroup2
        && sys_ok
        && !matches!(sys::fs_type(b"/sys/fs/cgroup"), Ok(sys::CGROUP2_SUPER_MAGIC) | Ok(sys::TMPFS_MAGIC) | Ok(sys::CGROUP_SUPER_MAGIC))
    {
        // Already unified, or a v1 hierarchy is managed elsewhere.
        let _ = sys::mkdirs(b"/sys/fs/cgroup", 0o755);
        let flags = sys::MS_NOSUID | sys::MS_NODEV | sys::MS_NOEXEC;
        if sys::mount(Some(b"cgroup2"), b"/sys/fs/cgroup", Some(b"cgroup2"), flags, Some(b"nsdelegate")).is_err()
            && sys::mount(Some(b"cgroup2"), b"/sys/fs/cgroup", Some(b"cgroup2"), flags, None).is_err()
        {
            report.suppressed.push(format!("cannot mount cgroup2 on /sys/fs/cgroup: {}", sys::Errno::PERM));
        }
    }
    report
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cmdline_options() {
        assert!(!parse_cmdline("").rescue);
        assert!(parse_cmdline("root=UUID=x ro quiet single").rescue);
        assert!(parse_cmdline("BOOT_IMAGE=/vmlinuz root=/dev/sda1 graninit.rescue=1").rescue);
        assert!(parse_cmdline("ro graninit-quiet").quiet);
        assert!(parse_cmdline("ro quiet").quiet);
        assert!(!parse_cmdline("root=/dev/sda1 resume=UUID=1").quiet);
    }

    #[test]
    fn graninit_overrides() {
        let c = parse_cmdline("ro graninit.unit=rescue graninit.debug graninit.mask=a,b graninit.mask=c,a");
        assert!(c.rescue && c.debug && !c.quiet);
        assert_eq!(c.unit(), "rescue");
        assert_eq!((0..c.mask_count()).map(|i| c.mask(i)).collect::<Vec<_>>(), ["a", "b", "c"]);
        assert!(parse_cmdline("graninit.debug=1").debug && parse_cmdline("graninit.debug=true").debug);
        assert!(!parse_cmdline("graninit.debug=0").debug && !parse_cmdline("ro").debug);
        let other = parse_cmdline("graninit.unit=multi-user.target graninit.mask=x");
        assert!(!other.rescue);
        let mut m = c;
        m.merge(&other);
        assert_eq!(m.unit(), "rescue", "the first unit wins");
        assert_eq!(m.mask_count(), 4);
        // Too many and too long names are dropped, never a panic.
        let many: String = (0..20).map(|i| format!("graninit.mask=u{i} ")).collect();
        assert_eq!(parse_cmdline(&many).mask_count(), CMDLINE_MASKS);
        assert_eq!(parse_cmdline(&format!("graninit.mask={}", "x".repeat(100))).mask_count(), 0);
        assert!(parse_cmdline("graninit.mask=").mask_count() == 0);
    }

    #[test]
    fn selinux_cmdline_flags() {
        let c = parse_cmdline("ro selinux=1 enforcing=0 root=UUID=x");
        assert_eq!(c.selinux, Some(true));
        assert_eq!(c.enforcing, Some(false));
        let e = parse_cmdline("enforcing=1");
        assert_eq!(e.selinux, None);
        assert_eq!(e.enforcing, Some(true));
        let mut merged = e;
        merged.merge(&c);
        assert_eq!(merged.selinux, Some(true));
        assert_eq!(merged.enforcing, Some(true));
    }

}

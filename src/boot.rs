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
    for fd in 0..3 {
        if let Ok(flags) = sys::fcntl(fd, sys::F_GETFD) {
            if (flags & sys::FD_CLOEXEC) != 0 {
                let _ = sys::fcntl_arg(fd, sys::F_SETFD, 0);
            }
            continue;
        }
        let src = match filler {
            Some(n) if n != fd => n,
            _ => {
                let n = sys::open(b"/dev/null", sys::o::RDWR, 0).or_else(|_| {
                    // No /dev yet: any descriptor keeps the slot occupied.
                    let [r, w] = sys::pipe2()?;
                    extra_close = Some(w);
                    Ok(r)
                })?;
                filler = Some(n);
                n
            }
        };
        if src != fd {
            sys::dup3(src, fd)?;
        } else {
            // Landed directly with O_CLOEXEC; services inheriting it need it open.
            let _ = sys::fcntl_arg(fd, sys::F_SETFD, 0);
        }
    }
    for extra in [filler, extra_close].into_iter().flatten() {
        if extra > 2 {
            sys::close_quiet(extra);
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
    // Detach any controlling terminal accidentally inherited from initramfs so
    // /dev/tty1 is always free for display managers (TIOCSCTTY).
    if let Ok(tty) = sys::open(b"/dev/tty", sys::o::RDWR | sys::o::NOCTTY | sys::o::NONBLOCK, 0) {
        let _ = sys::ioctl_us(tty, sys::TIOCNOTTY, 0);
        sys::close_quiet(tty);
    }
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

/// Whether this process is in the root PID namespace, so that as PID 1 it is
/// the global init, whose exit the kernel answers with a panic. If that cannot
/// be determined (no `/proc`), assume it is: never exiting is the safe side.
pub fn in_root_pid_ns() -> bool {
    match sys::stat(b"/proc/self/ns/pid") {
        Ok(st) => st.ino == sys::PROC_PID_INIT_INO,
        Err(_) => true,
    }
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct InlineStr<const N: usize> {
    buf: [u8; N],
    len: u8,
}

impl<const N: usize> Default for InlineStr<N> {
    fn default() -> Self {
        Self { buf: [0; N], len: 0 }
    }
}

impl<const N: usize> InlineStr<N> {
    fn as_str(&self) -> &str {
        let len = (self.len as usize).min(N);
        self.buf.get(..len).and_then(|b| core::str::from_utf8(b).ok()).unwrap_or("")
    }

    fn set(&mut self, s: &str) {
        if s.len() <= N {
            self.buf[..s.len()].copy_from_slice(s.as_bytes());
            self.len = s.len() as u8;
        }
    }
}

/// What the kernel command line asks of graninit. Fixed-size and `Copy`: it
/// is read before the heap is in use and never allocates.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Cmdline {
    /// `single` / `graninit.rescue` / `graninit.unit=rescue`: only the units
    /// marked `rescue` plus a shell.
    pub rescue: bool,
    /// `quiet` / `graninit.quiet`: no progress messages on the console.
    pub quiet: bool,
    /// `graninit.debug[=1]`: log every spawn, exit, timer and shutdown step.
    pub debug: bool,
    /// `graninit.selinux=permissive`: override SELinux enforcing mode.
    pub selinux_permissive: bool,
    unit: InlineStr<CMDLINE_NAME>,
    masks: [InlineStr<CMDLINE_NAME>; CMDLINE_MASKS],
    nmasks: u8,
}

impl Cmdline {
    /// `graninit.unit=NAME`, or `""`.
    pub fn unit(&self) -> &str {
        self.unit.as_str()
    }

    pub fn mask_count(&self) -> usize {
        (self.nmasks as usize).min(CMDLINE_MASKS)
    }

    /// The `i`th `graninit.mask=` unit.
    pub fn mask(&self, i: usize) -> &str {
        self.masks.get(i).map_or("", InlineStr::as_str)
    }

    fn push_mask(&mut self, name: &str) {
        let i = self.nmasks as usize;
        if name.is_empty() || name.len() > CMDLINE_NAME || i >= CMDLINE_MASKS
            || (0..self.mask_count()).any(|j| self.mask(j) == name)
        {
            return;
        }
        self.masks[i].set(name);
        self.nmasks += 1;
    }

    /// Adds what `other` asked for (the command line comes from two places:
    /// `/proc/cmdline` and the arguments the kernel passed to PID 1).
    pub fn merge(&mut self, other: &Cmdline) {
        self.rescue |= other.rescue;
        self.quiet |= other.quiet;
        self.debug |= other.debug;
        self.selinux_permissive |= other.selinux_permissive;
        if self.unit.len == 0 && other.unit.len != 0 {
            self.unit = other.unit;
        }
        for i in 0..other.mask_count() {
            self.push_mask(other.mask(i));
        }
    }
}

pub fn parse_cmdline(s: &str) -> Cmdline {
    let mut c = Cmdline::default();
    for token in s.split_ascii_whitespace() {
        let (key, val) = token.split_once('=').map_or((token, None), |(k, v)| (k, Some(v)));
        match key {
            "single" | "rescue" | "graninit.rescue" | "graninit-rescue" => c.rescue = true,
            "quiet" | "graninit.quiet" | "graninit-quiet" => c.quiet = true,
            "graninit.debug" | "graninit-debug" => c.debug = !matches!(val, Some("0" | "false" | "no" | "off")),
            "graninit.selinux" => c.selinux_permissive = matches!(val, Some("permissive" | "0")),
            "graninit.unit" | "graninit-unit" => if let Some(v) = val {
                c.rescue |= matches!(v, "rescue" | "rescue.target" | "single");
                c.unit.set(v);
            },
            "graninit.mask" | "graninit-mask" => for name in val.unwrap_or("").split(',') { c.push_mask(name); },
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

struct MountSpec {
    what: &'static str,
    src: &'static [u8],
    target: &'static [u8],
    fstype: &'static [u8],
    flags: usize,
    data: Option<&'static [u8]>,
    magics: &'static [u64],
}

/// Mounts the kernel filesystems PID 1 and every service rely on. Anything
/// that is already mounted is left alone.
pub fn mount_pseudo(mounts: bool, cgroup2: bool) -> MountReport {
    let mut report = MountReport { warnings: Vec::new(), suppressed: Vec::new() };
    if !mounts {
        return report;
    }
    const BASE: usize = sys::MS_NOSUID | sys::MS_NODEV | sys::MS_NOEXEC;
    let present = |target: &[u8], magics: &[u64]| matches!(sys::fs_type(target), Ok(t) if magics.contains(&t));
    let mut ensure = |m: &MountSpec| -> bool {
        if present(m.target, m.magics) { return true; }
        if !matches!(sys::stat(m.target), Ok(s) if s.is_dir()) { let _ = sys::mkdirs(m.target, 0o755); }
        if let Err(e) = sys::mount(Some(m.src), m.target, Some(m.fstype), m.flags, m.data) {
            if !present(m.target, m.magics) {
                let detail = format!("cannot mount {} on {}: {e}", m.what, String::from_utf8_lossy(m.target));
                if e == sys::Errno::PERM { report.suppressed.push(detail); } else { report.warnings.push(detail); }
                return false;
            }
        }
        true
    };

    const CORE: [MountSpec; 3] = [
        MountSpec { what: "proc", src: b"proc", target: b"/proc", fstype: b"proc", flags: BASE, data: None, magics: &[sys::PROC_SUPER_MAGIC] },
        MountSpec { what: "sysfs", src: b"sysfs", target: b"/sys", fstype: b"sysfs", flags: BASE, data: None, magics: &[sys::SYSFS_MAGIC] },
        // devtmpfs reports TMPFS_MAGIC through statfs().
        MountSpec { what: "devtmpfs", src: b"devtmpfs", target: b"/dev", fstype: b"devtmpfs", flags: sys::MS_NOSUID, data: Some(b"mode=0755"), magics: &[sys::DEVTMPFS_MAGIC, sys::TMPFS_MAGIC] },
    ];
    let _ = ensure(&CORE[0]);
    let sys_ok = ensure(&CORE[1]);
    if ensure(&CORE[2]) {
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
        const DEV_SUBS: [MountSpec; 2] = [
            MountSpec { what: "devpts", src: b"devpts", target: b"/dev/pts", fstype: b"devpts", flags: sys::MS_NOSUID | sys::MS_NOEXEC, data: Some(b"mode=0620,gid=5,newinstance,ptmxmode=0666"), magics: &[sys::DEVPTS_SUPER_MAGIC] },
            MountSpec { what: "shm", src: b"shm", target: b"/dev/shm", fstype: b"tmpfs", flags: sys::MS_NOSUID | sys::MS_NODEV, data: Some(b"mode=1777"), magics: &[sys::TMPFS_MAGIC] },
        ];
        for m in &DEV_SUBS { ensure(m); }
    }

    // /run: only if it is not already its own mount (tmpfs or a bind).
    if matches!((dev_of(b"/"), dev_of(b"/run")), (Some(a), Some(b)) if a == b) {
        ensure(&MountSpec { what: "tmpfs", src: b"run", target: b"/run", fstype: b"tmpfs", flags: sys::MS_NOSUID | sys::MS_NODEV, data: Some(b"mode=0755"), magics: &[sys::TMPFS_MAGIC] });
    }

    if cgroup2 && sys_ok
        && !present(b"/sys/fs/cgroup", &[sys::CGROUP2_SUPER_MAGIC, sys::TMPFS_MAGIC, sys::CGROUP_SUPER_MAGIC])
    {
        let _ = sys::mkdirs(b"/sys/fs/cgroup", 0o755);
        if sys::mount(Some(b"cgroup2"), b"/sys/fs/cgroup", Some(b"cgroup2"), BASE, Some(b"nsdelegate")).is_err()
            && sys::mount(Some(b"cgroup2"), b"/sys/fs/cgroup", Some(b"cgroup2"), BASE, None).is_err()
        {
            report.suppressed.push(format!("cannot mount cgroup2 on /sys/fs/cgroup: {}", sys::Errno::PERM));
        }
    }
    // Move PID 1 into /sys/fs/cgroup/init.scope so root cgroup stays free of
    // processes (cgroup v2 "no internal processes" rule) and create slices.
    if cgroup2 && sys_ok && present(b"/sys/fs/cgroup", &[sys::CGROUP2_SUPER_MAGIC]) {
        let _ = sys::mkdir(b"/sys/fs/cgroup/init.scope", 0o755);
        let _ = sys::write_attr(b"/sys/fs/cgroup/init.scope/cgroup.procs", b"1\n");
        let _ = sys::mkdir(b"/sys/fs/cgroup/system.slice", 0o755);
        let _ = sys::mkdir(b"/sys/fs/cgroup/user.slice", 0o755);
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

}

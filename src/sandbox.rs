//! What a service process is restricted to (`no_new_privs`, `cap_bounding`,
//! `cap_ambient`, `private_tmp`, `protect_system`, `read_only_paths`,
//! `read_write_paths`), applied by the child between `clone` and `execve`.
//!
//! The child shares PID 1's address space and has a stack of a few KiB, so
//! nothing here allocates or uses a path buffer on the stack: every path is
//! a NUL-terminated string packed when the unit was loaded, and the system
//! calls are the raw ones that take pointers (`sys::mount_c`, ...). What
//! needs room (a canonical path, a copy of `/proc/self/mountinfo`) lives in
//! an anonymous mapping of the mount phase's own, unmapped again at its end.
//!
//! Configured paths are never handed to `mount(2)` as they are: a symlink
//! in one (made by whoever owns a directory on the way) would aim the bind
//! mount, and so a writable hole, anywhere. Each is opened without following
//! a link (`openat2` with `RESOLVE_NO_SYMLINKS`, or component by component),
//! and everything is done through the descriptor (`/proc/self/fd/N`).
//!
//! The order matters. A private mount namespace first, made `MS_SLAVE` at
//! once (otherwise what is mounted below could propagate back to the host's
//! namespace); then `/tmp`; then what is made read-only; then the writable
//! holes in it; capabilities before the user switch (the bounding set) and
//! after it (ambient); `no_new_privs` last.

use alloc::boxed::Box;
use alloc::string::String;
use alloc::vec::Vec;

use crate::config::{ProtectSystem, SandboxCfg};
use crate::sys::{self, Errno, RawFd};

/// A NUL-terminated copy of `s`.
fn cstr(s: &str) -> Result<Box<[u8]>, String> {
    if s.contains('\0') {
        return Err("a path contains a NUL byte".into());
    }
    let mut v = Vec::with_capacity(s.len() + 1);
    v.extend_from_slice(s.as_bytes());
    v.push(0);
    Ok(v.into_boxed_slice())
}

/// `SandboxCfg`, ready to apply without allocating.
#[derive(Debug)]
pub struct SandboxSetup {
    pub no_new_privs: bool,
    /// Capabilities kept in the bounding set.
    pub bounding: Option<u64>,
    pub ambient: u64,
    pub private_tmp: bool,
    pub protect: ProtectSystem,
    pub use_setattr: bool,
    /// Open paths with `openat2(2)` (else one component at a time).
    pub use_openat2: bool,
    /// Read-only: `/usr` and friends for `protect_system`, then `read_only_paths`.
    ro: Vec<Box<[u8]>>,
    /// Writable again inside what is read-only.
    rw: Vec<Box<[u8]>>,
    tmp_dirs: bool,
}

const STRICT_HOLES: [&str; 4] = ["/dev", "/proc", "/sys", "/run"];

impl SandboxSetup {
    pub fn new(cfg: &SandboxCfg, create_dirs: &[String], use_setattr: bool, use_openat2: bool) -> Result<SandboxSetup, String> {
        let mut ro = Vec::new();
        match cfg.protect_system {
            ProtectSystem::Off | ProtectSystem::Strict => {}
            ProtectSystem::Yes => {
                for p in ["/usr", "/boot", "/efi"] {
                    ro.push(cstr(p)?);
                }
            }
            ProtectSystem::Full => {
                for p in ["/usr", "/boot", "/efi", "/etc"] {
                    ro.push(cstr(p)?);
                }
            }
        }
        for p in &cfg.read_only {
            ro.push(cstr(p)?);
        }
        let mut rw = Vec::new();
        if cfg.protect_system == ProtectSystem::Strict {
            for p in STRICT_HOLES {
                rw.push(cstr(p)?);
            }
        }
        for p in create_dirs.iter().chain(cfg.read_write.iter()) {
            rw.push(cstr(p)?);
        }
        if cfg.private_tmp {
            rw.push(cstr("/tmp")?);
            rw.push(cstr("/var/tmp")?);
        }
        Ok(SandboxSetup {
            no_new_privs: cfg.no_new_privs(),
            bounding: cfg.cap_bounding,
            ambient: cfg.cap_ambient,
            private_tmp: cfg.private_tmp,
            protect: cfg.protect_system,
            use_setattr,
            use_openat2,
            ro,
            rw,
            tmp_dirs: cfg.private_tmp,
        })
    }

    /// Whether the process gets a mount namespace of its own, which also
    /// keeps it out of the boot pool: its setup takes longer than a pool
    /// slot should be held.
    pub fn needs_mount_ns(&self) -> bool {
        self.private_tmp || self.protect != ProtectSystem::Off || !self.ro.is_empty()
    }

    /// Mount namespace, `/tmp`, read-only trees and writable holes.
    pub fn mounts(&self) -> Result<(), Errno> {
        if !self.needs_mount_ns() {
            return Ok(());
        }
        sys::unshare(sys::CLONE_NEWNS)?;
        // Before anything is mounted: never propagate back to the host. (`/`
        // must be a mount's root, as it is for PID 1; where it is not, a
        // chroot say, this fails with EINVAL and the unit does not start,
        // rather than a bind mount made now propagating to a shared parent.)
        // SAFETY: the strings are NUL-terminated literals.
        unsafe { sys::mount_c(core::ptr::null(), b"/\0".as_ptr(), core::ptr::null(), sys::MS_SLAVE | sys::MS_REC, core::ptr::null())? };
        if self.tmp_dirs {
            // SAFETY: as above.
            unsafe {
                sys::mount_c(b"tmpfs\0".as_ptr(), b"/tmp\0".as_ptr(), b"tmpfs\0".as_ptr(), sys::MS_NOSUID | sys::MS_NODEV, b"mode=1777\0".as_ptr())?;
                // `/var/tmp` only where it is a real directory (it is often a
                // link to /tmp, which would just be covered twice).
                if is_dir_nofollow(b"/var/tmp\0".as_ptr()) {
                    sys::mount_c(b"tmpfs\0".as_ptr(), b"/var/tmp\0".as_ptr(), b"tmpfs\0".as_ptr(), sys::MS_NOSUID | sys::MS_NODEV, b"mode=1777\0".as_ptr())?;
                }
            }
        }
        // Writable holes only mean something in what is read-only.
        let anything_ro = self.protect != ProtectSystem::Off || !self.ro.is_empty();
        let mut w = Work::new()?;
        if anything_ro && !self.rw.is_empty() {
            // What is read-only already (before this sandbox touches a flag)
            // must stay so inside the holes.
            w.snapshot()?;
        }
        if self.protect == ProtectSystem::Strict {
            let root = Fd(self.open_nolinks(b"/\0".as_ptr())?);
            self.set_ro_tree(&mut w, root.0, true)?;
        }
        for p in &self.ro {
            self.bind_ro(&mut w, p.as_ptr())?;
        }
        if anything_ro {
            for p in &self.rw {
                self.hole(&mut w, p.as_ptr())?;
            }
        }
        Ok(())
    }

    /// The bounding set before the user switch, and `PR_SET_KEEPCAPS` so that
    /// the ambient capabilities survive it. A failure is the unit's: a
    /// service that was to lose capabilities must not run with them.
    pub fn caps_before_user_switch(&self, switching_user: bool) -> Result<(), Errno> {
        self.caps_before_with(switching_user, &mut |option, arg| sys::prctl4(option, arg, 0, 0, 0).map(|_| ()))
    }

    /// [`Self::caps_before_user_switch`] over a `prctl(option, arg)` of its own.
    fn caps_before_with(&self, switching_user: bool, prctl: &mut dyn FnMut(i32, usize) -> Result<(), Errno>) -> Result<(), Errno> {
        if let Some(keep) = self.bounding {
            for cap in 0..64usize {
                if keep >> cap & 1 == 0 {
                    match prctl(sys::PR_CAPBSET_DROP, cap) {
                        Ok(()) => {}
                        // EINVAL: past the last capability this kernel has.
                        Err(Errno::INVAL) => break,
                        Err(e) => return Err(e),
                    }
                }
            }
        }
        if self.ambient != 0 && switching_user {
            prctl(sys::PR_SET_KEEPCAPS, 1)?;
        }
        Ok(())
    }

    /// Ambient capabilities, once the user is the service's.
    pub fn caps_after_user_switch(&self, switched_user: bool) -> Result<(), Errno> {
        if self.ambient == 0 || !switched_user {
            return Ok(());
        }
        let lo = self.ambient as u32;
        let hi = (self.ambient >> 32) as u32;
        // Permitted survived the switch (KEEPCAPS); effective did not.
        sys::capset(&[
            sys::CapData { effective: lo, permitted: lo, inheritable: lo },
            sys::CapData { effective: hi, permitted: hi, inheritable: hi },
        ])?;
        for cap in 0..64usize {
            if self.ambient >> cap & 1 != 0 {
                sys::prctl4(sys::PR_CAP_AMBIENT, sys::PR_CAP_AMBIENT_RAISE, cap, 0, 0)?;
            }
        }
        Ok(())
    }

    pub fn finish(&self) -> Result<(), Errno> {
        if self.no_new_privs {
            sys::prctl4(sys::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0)?;
        }
        Ok(())
    }

    /// `path` as an `O_PATH` descriptor, through no symlink at all (`ELOOP`
    /// where there is one, in the last component too).
    fn open_nolinks(&self, path: *const u8) -> Result<RawFd, Errno> {
        if self.use_openat2 {
            let how = sys::OpenHow { flags: (sys::o::PATH | sys::o::CLOEXEC) as u64, mode: 0, resolve: sys::RESOLVE_NO_SYMLINKS | sys::RESOLVE_NO_MAGICLINKS };
            // SAFETY: `path` is NUL-terminated.
            match unsafe { sys::openat2_c(sys::AT_FDCWD, path, &how) } {
                Err(Errno::NOSYS) => {}
                r => return r,
            }
        }
        // SAFETY: as above.
        unsafe { walk_nolinks(path) }
    }

    /// [`Self::open_nolinks`], where "not there" (and, for `/var/tmp` only,
    /// "a link to somewhere that is covered anyway") means `None`.
    fn open_hole_target(&self, path: *const u8) -> Result<Option<Fd>, Errno> {
        match self.open_nolinks(path) {
            Ok(fd) => Ok(Some(Fd(fd))),
            // Not there on this system: nothing to protect.
            Err(Errno::NOENT) | Err(Errno::NOTDIR) => Ok(None),
            // SAFETY: NUL-terminated.
            Err(Errno::LOOP) if unsafe { cbytes(path) } == b"/var/tmp" => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// The tree at `fd` bound over itself, so that it is a mount of its own
    /// whose flags can change without touching the original.
    fn bind_over(&self, fd: &Fd) -> Result<(), Errno> {
        let mut buf = [0u8; 32];
        let p = sys::fd_path(fd.0, &mut buf);
        // SAFETY: `p` is NUL-terminated (in `buf`).
        unsafe { sys::mount_c(p, p, core::ptr::null(), sys::MS_BIND | sys::MS_REC, core::ptr::null()) }
    }

    /// `path` (a mount point or any directory or file) bound over itself,
    /// read-only.
    fn bind_ro(&self, w: &mut Work, path: *const u8) -> Result<(), Errno> {
        let Some(fd) = self.open_hole_target(path)? else { return Ok(()) };
        self.bind_over(&fd)?;
        drop(fd);
        // Again: the mount made now is what the path names, and it is that
        // one whose flags change (a path swapped meanwhile is a plain
        // directory then, which `mount_setattr` refuses).
        let fd = Fd(self.open_nolinks(path)?);
        self.set_ro_tree(w, fd.0, true)
    }

    /// `path` writable inside what is read-only: bound over itself, then
    /// writable, except for the mounts that were read-only before the
    /// sandbox began, which stay so.
    fn hole(&self, w: &mut Work, path: *const u8) -> Result<(), Errno> {
        let Some(fd) = self.open_hole_target(path)? else { return Ok(()) };
        // Under a mount the administrator made read-only, a directory is no
        // hole to make writable.
        let n = w.canonical(fd.0)?;
        if w.contained_in_ro_mount(n)? {
            return Ok(());
        }
        self.bind_over(&fd)?;
        drop(fd);
        let fd = Fd(self.open_nolinks(path)?);
        self.set_ro_tree(w, fd.0, false)?;
        let n = w.canonical(fd.0)?;
        w.reapply_ro(self, n)
    }

    /// Sets or clears the read-only flag of the mount tree at `fd`. Only
    /// that flag: nosuid, nodev and the like stay as they are.
    ///
    /// `mount(MS_REMOUNT | MS_BIND | MS_RDONLY)` would need every flag
    /// repeated and ignores `MS_REC`, so submounts would stay writable;
    /// `mount_setattr(2)` with `AT_RECURSIVE` does exactly this. Kernels
    /// before 5.12 (or `sandbox_mount_setattr = false`) go through
    /// `/proc/self/mountinfo`, mount by mount.
    fn set_ro_tree(&self, w: &mut Work, fd: RawFd, ro: bool) -> Result<(), Errno> {
        if self.use_setattr {
            let attr = sys::MountAttr {
                attr_set: if ro { sys::MOUNT_ATTR_RDONLY } else { 0 },
                attr_clr: if ro { 0 } else { sys::MOUNT_ATTR_RDONLY },
                propagation: 0,
                userns_fd: 0,
            };
            // SAFETY: the path is a NUL-terminated empty string.
            match unsafe { sys::mount_setattr_c(fd, b"\0".as_ptr(), sys::AT_EMPTY_PATH | sys::AT_RECURSIVE, &attr) } {
                Err(Errno::NOSYS) => {}
                r => return r,
            }
        }
        let n = w.canonical(fd)?;
        w.remount_tree(n, ro)
    }

    /// One mount, made read-only again with the flags it had.
    fn make_ro(&self, mp: *const u8, flags: usize) -> Result<(), Errno> {
        if self.use_setattr {
            let fd = Fd(self.open_nolinks(mp)?);
            let attr = sys::MountAttr { attr_set: sys::MOUNT_ATTR_RDONLY, attr_clr: 0, propagation: 0, userns_fd: 0 };
            // SAFETY: as in `set_ro_tree`.
            match unsafe { sys::mount_setattr_c(fd.0, b"\0".as_ptr(), sys::AT_EMPTY_PATH, &attr) } {
                Err(Errno::NOSYS) => {}
                r => return r,
            }
        }
        // SAFETY: `mp` is NUL-terminated.
        unsafe { sys::mount_c(core::ptr::null(), mp, core::ptr::null(), sys::MS_REMOUNT | sys::MS_BIND | flags | sys::MS_RDONLY, core::ptr::null()) }
    }

}

/// A descriptor closed when it goes out of scope.
struct Fd(RawFd);

impl Drop for Fd {
    fn drop(&mut self) {
        sys::close_quiet(self.0);
    }
}

/// [`SandboxSetup::open_nolinks`] for kernels without `openat2`: from `/`,
/// one component at a time, each opened with `O_NOFOLLOW` and looked at.
///
/// # Safety
/// `path` must be NUL-terminated.
unsafe fn walk_nolinks(path: *const u8) -> Result<RawFd, Errno> {
    // SAFETY: NUL-terminated by the contract.
    let p = unsafe { cbytes(path) };
    if p.first() != Some(&b'/') {
        return Err(Errno::INVAL);
    }
    // SAFETY: a NUL-terminated literal.
    let mut cur = Fd(unsafe { sys::openat_c(sys::AT_FDCWD, b"/\0".as_ptr(), sys::o::PATH | sys::o::DIRECTORY | sys::o::CLOEXEC)? });
    let mut comp = [0u8; 256];
    let mut i = 0;
    while i < p.len() {
        if p[i] == b'/' {
            i += 1;
            continue;
        }
        let mut j = i;
        while j < p.len() && p[j] != b'/' {
            j += 1;
        }
        let name = &p[i..j];
        i = j;
        if name == b"." {
            continue;
        }
        if name.len() >= comp.len() {
            return Err(Errno::NAMETOOLONG);
        }
        comp[..name.len()].copy_from_slice(name);
        comp[name.len()] = 0;
        // SAFETY: `comp` holds a NUL-terminated copy.
        let next = Fd(unsafe { sys::openat_c(cur.0, comp.as_ptr(), sys::o::PATH | sys::o::NOFOLLOW | sys::o::CLOEXEC)? });
        // `O_PATH | O_NOFOLLOW` opens a link itself: is it one?
        if sys::fd_is_symlink(next.0)? {
            return Err(Errno::LOOP);
        }
        cur = next;
    }
    let fd = cur.0;
    core::mem::forget(cur);
    Ok(fd)
}

/// Whether `path` (NUL-terminated) is a directory and not a link.
unsafe fn is_dir_nofollow(path: *const u8) -> bool {
    // SAFETY: `path` is NUL-terminated.
    match unsafe { sys::openat_c(sys::AT_FDCWD, path, sys::o::PATH | sys::o::DIRECTORY | sys::o::NOFOLLOW | sys::o::CLOEXEC) } {
        Ok(fd) => {
            sys::close_quiet(fd);
            true
        }
        Err(_) => false,
    }
}

// ----------------------------------------------------- mountinfo fallback

/// Per-mount flags (`MS_NOSUID`, ...) of a mountinfo options field
/// (`rw,nosuid,nodev,relatime`), `ro` included as `MS_RDONLY`.
pub fn mount_flags_of(opts: &[u8]) -> usize {
    let mut flags = 0;
    for o in opts.split(|&b| b == b',') {
        flags |= match o {
            b"ro" => sys::MS_RDONLY,
            b"nosuid" => sys::MS_NOSUID,
            b"nodev" => sys::MS_NODEV,
            b"noexec" => sys::MS_NOEXEC,
            b"noatime" => sys::MS_NOATIME,
            b"nodiratime" => sys::MS_NODIRATIME,
            b"relatime" => sys::MS_RELATIME,
            b"sync" => sys::MS_SYNCHRONOUS,
            _ => 0,
        };
    }
    flags
}

/// What one `/proc/self/mountinfo` line is.
#[derive(Debug, PartialEq, Eq)]
pub enum Mi {
    /// Not a mount line (empty, too short).
    Skip,
    /// A mount point too long for the buffer.
    TooLong,
    /// The mount point's length (its bytes, with `\040`-style escapes undone
    /// and a NUL after them, are in the buffer) and the mount's flags.
    Mount(usize, usize),
}

/// One `/proc/self/mountinfo` line: the mount point, written into `mp` with
/// a NUL after it, and the mount's flags.
pub fn parse_mountinfo_line(line: &[u8], mp: &mut [u8]) -> Mi {
    let mut f = line.split(|&b| b == b' ');
    let Some(raw) = f.nth(4) else { return Mi::Skip };
    let Some(opts) = f.next() else { return Mi::Skip };
    let mut n = 0;
    let mut i = 0;
    while i < raw.len() {
        let b = if raw[i] == b'\\' && i + 4 <= raw.len() && raw[i + 1..i + 4].iter().all(|c| (b'0'..=b'7').contains(c)) {
            let v = (raw[i + 1] - b'0') as u32 * 64 + (raw[i + 2] - b'0') as u32 * 8 + (raw[i + 3] - b'0') as u32;
            i += 3;
            v as u8
        } else {
            raw[i]
        };
        // One byte stays for the NUL.
        if n + 1 >= mp.len() {
            return Mi::TooLong;
        }
        mp[n] = b;
        n += 1;
        i += 1;
    }
    if mp.is_empty() {
        return Mi::TooLong;
    }
    mp[n] = 0;
    Mi::Mount(n, mount_flags_of(opts))
}

/// `path` (NUL-terminated) as bytes.
unsafe fn cbytes<'a>(p: *const u8) -> &'a [u8] {
    let mut n = 0;
    // SAFETY: NUL-terminated by the caller's contract.
    while unsafe { *p.add(n) } != 0 {
        n += 1;
    }
    unsafe { core::slice::from_raw_parts(p, n) }
}

/// Whether mount point `mp` is `base` or below it.
fn is_under(mp: &[u8], base: &[u8]) -> bool {
    base == b"/" || mp == base || (mp.len() > base.len() && mp.starts_with(base) && mp[base.len()] == b'/')
}

const PATH_BUF: usize = sys::PATH_MAX + 1;
const MI_BUF: usize = 1 << 20;
/// A path, a mount point, the mountinfo of before and the mountinfo of now.
const WORK_LEN: usize = 2 * PATH_BUF + 2 * MI_BUF;

/// Room for what the mount phase reads, in a mapping of its own (the child's
/// stack is a few KiB; the heap is PID 1's, shared and sealed). Demand-paged:
/// costs what the files really take. Unmapped on drop.
struct Work {
    addr: usize,
    /// Bytes of the mountinfo snapshot.
    snap_len: usize,
}

impl Work {
    fn new() -> Result<Work, Errno> {
        Ok(Work { addr: sys::mmap_anon(WORK_LEN)?, snap_len: 0 })
    }

    /// The `i`th region of `len` bytes.
    ///
    /// SAFETY of the callers: the regions never overlap and each is used by
    /// one function at a time.
    #[allow(clippy::mut_from_ref)]
    fn region(&self, off: usize, len: usize) -> &mut [u8] {
        debug_assert!(off + len <= WORK_LEN);
        // SAFETY: inside the mapping, which lives as long as `self`.
        unsafe { core::slice::from_raw_parts_mut((self.addr + off) as *mut u8, len) }
    }

    fn path(&self) -> &mut [u8] {
        self.region(0, PATH_BUF)
    }

    fn mp(&self) -> &mut [u8] {
        self.region(PATH_BUF, PATH_BUF)
    }

    fn snap(&self) -> &mut [u8] {
        self.region(2 * PATH_BUF, MI_BUF)
    }

    fn cur(&self) -> &mut [u8] {
        self.region(2 * PATH_BUF + MI_BUF, MI_BUF)
    }

    /// The canonical path of what `fd` is open on, in `path()` with a NUL;
    /// its length.
    fn canonical(&self, fd: RawFd) -> Result<usize, Errno> {
        let mut buf = [0u8; 32];
        let p = sys::fd_path(fd, &mut buf);
        let out = self.path();
        // SAFETY: `p` is NUL-terminated.
        let n = unsafe { sys::readlink_c(p, &mut out[..PATH_BUF - 1])? };
        out[n] = 0;
        Ok(n)
    }

    /// The mounts of now, in `buf`.
    fn read_mountinfo(buf: &mut [u8]) -> Result<usize, Errno> {
        // SAFETY: a NUL-terminated literal.
        let fd = Fd(unsafe { sys::openat_c(sys::AT_FDCWD, b"/proc/self/mountinfo\0".as_ptr(), sys::o::RDONLY | sys::o::CLOEXEC)? });
        let mut len = 0;
        loop {
            // A full buffer is no proof that the file ended: the mounts past
            // it would be missed, and so left writable.
            if len == buf.len() {
                let mut probe = [0u8; 1];
                return match sys::read(fd.0, &mut probe) {
                    Ok(0) => Ok(len),
                    Ok(_) => Err(Errno::NOMEM),
                    Err(Errno::INTR) => continue,
                    Err(e) => Err(e),
                };
            }
            match sys::read(fd.0, &mut buf[len..]) {
                Ok(0) => return Ok(len),
                Ok(n) => len += n,
                Err(Errno::INTR) => {}
                Err(e) => return Err(e),
            }
        }
    }

    /// Remembers what is mounted now, flags included.
    fn snapshot(&mut self) -> Result<(), Errno> {
        self.snap_len = Self::read_mountinfo(self.snap())?;
        Ok(())
    }

    /// Whether the mount that holds `path()[..n]` (the one with the longest
    /// mount point above it) was read-only in the snapshot.
    fn contained_in_ro_mount(&self, n: usize) -> Result<bool, Errno> {
        let base = &self.path()[..n];
        let mp = self.mp();
        let mut best: Option<(usize, bool)> = None;
        for line in self.snap()[..self.snap_len].split(|&b| b == b'\n') {
            match parse_mountinfo_line(line, mp) {
                Mi::Skip => {}
                Mi::TooLong => return Err(Errno::NAMETOOLONG),
                Mi::Mount(m, flags) => {
                    // A mount on top of another at the same place comes later.
                    if is_under(base, &mp[..m]) && best.map_or(true, |(l, _)| m >= l) {
                        best = Some((m, flags & sys::MS_RDONLY != 0));
                    }
                }
            }
        }
        Ok(best.map_or(false, |(_, ro)| ro))
    }

    /// Every mount at or below `path()[..n]` that was read-only in the
    /// snapshot, read-only again.
    fn reapply_ro(&self, sb: &SandboxSetup, n: usize) -> Result<(), Errno> {
        self.reapply_ro_with(n, &mut |mp, flags| sb.make_ro(mp, flags))
    }

    /// [`Self::reapply_ro`] over a `make_ro(mount point, flags)` of its own.
    fn reapply_ro_with(&self, n: usize, make_ro: &mut dyn FnMut(*const u8, usize) -> Result<(), Errno>) -> Result<(), Errno> {
        let base = &self.path()[..n];
        let mp = self.mp();
        for line in self.snap()[..self.snap_len].split(|&b| b == b'\n') {
            match parse_mountinfo_line(line, mp) {
                Mi::Skip => {}
                Mi::TooLong => return Err(Errno::NAMETOOLONG),
                Mi::Mount(m, flags) => {
                    if flags & sys::MS_RDONLY != 0 && is_under(&mp[..m], base) {
                        make_ro(mp.as_ptr(), flags)?;
                    }
                }
            }
        }
        Ok(())
    }

    /// The fallback of `set_ro_tree`: every mount at or below `path()[..n]`
    /// is remounted with its own flags and `MS_RDONLY` set or cleared. Any
    /// that cannot be is the unit's failure: what stays as it was is a hole.
    fn remount_tree(&self, n: usize, ro: bool) -> Result<(), Errno> {
        // SAFETY: `mp` holds a NUL-terminated copy.
        self.remount_tree_with(n, ro, &mut |mp, flags| unsafe { sys::mount_c(core::ptr::null(), mp, core::ptr::null(), sys::MS_REMOUNT | sys::MS_BIND | flags, core::ptr::null()) })
    }

    /// [`Self::remount_tree`] over a `remount(mount point, flags)` of its own.
    fn remount_tree_with(&self, n: usize, ro: bool, remount: &mut dyn FnMut(*const u8, usize) -> Result<(), Errno>) -> Result<(), Errno> {
        let cur = self.cur();
        let len = Self::read_mountinfo(cur)?;
        let base = &self.path()[..n];
        let mp = self.mp();
        for line in cur[..len].split(|&b| b == b'\n') {
            let (m, flags) = match parse_mountinfo_line(line, mp) {
                Mi::Skip => continue,
                Mi::TooLong => return Err(Errno::NAMETOOLONG),
                Mi::Mount(m, flags) => (m, flags),
            };
            if !is_under(&mp[..m], base) {
                continue;
            }
            // The flags again, with only the read-only bit changed. (Several
            // mounts can share a mount point; the topmost one is what a path
            // reaches, and the same remount on the others is harmless.)
            let flags = if ro { flags | sys::MS_RDONLY } else { flags & !sys::MS_RDONLY };
            remount(mp.as_ptr(), flags)?;
        }
        Ok(())
    }
}

impl Drop for Work {
    fn drop(&mut self) {
        let _ = sys::munmap(self.addr, WORK_LEN);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mountinfo_lines_give_mount_point_and_flags() {
        let mut mp = [0u8; 64];
        let l = b"36 35 98:0 /mnt1 /mnt/my\\040disk rw,nosuid,nodev,noatime master:1 - ext3 /dev/root rw,errors=continue";
        let Mi::Mount(n, f) = parse_mountinfo_line(l, &mut mp) else { panic!() };
        assert_eq!(&mp[..n], b"/mnt/my disk");
        assert_eq!(mp[n], 0, "NUL-terminated");
        assert_eq!(f, sys::MS_NOSUID | sys::MS_NODEV | sys::MS_NOATIME);
        let Mi::Mount(n, f) = parse_mountinfo_line(b"25 1 0:22 / /proc ro,noexec,relatime - proc proc rw", &mut mp) else { panic!() };
        assert_eq!((&mp[..n], f), (&b"/proc"[..], sys::MS_RDONLY | sys::MS_NOEXEC | sys::MS_RELATIME));
        assert_eq!(parse_mountinfo_line(b"short line", &mut mp), Mi::Skip);
        assert_eq!(parse_mountinfo_line(b"", &mut mp), Mi::Skip);
    }

    #[test]
    fn a_mount_point_that_leaves_no_room_for_the_nul_is_too_long() {
        // The old buffer took 512 bytes and then wrote its NUL at index 512.
        let long = [b"1 2 3:4 / ".as_slice(), &[b'x'; 512], b" rw - x y z"].concat();
        let mut exact = [0u8; 512];
        assert_eq!(parse_mountinfo_line(&long, &mut exact), Mi::TooLong);
        let mut roomy = [0u8; 513];
        assert_eq!(parse_mountinfo_line(&long, &mut roomy), Mi::Mount(512, 0));
        assert_eq!(roomy[512], 0);
        let mut tiny = [0u8; 3];
        assert_eq!(parse_mountinfo_line(b"1 2 3:4 / /longer rw - x y z", &mut tiny), Mi::TooLong);
        assert_eq!(parse_mountinfo_line(b"1 2 3:4 / /a rw - x y z", &mut [0u8; 0]), Mi::TooLong);
    }

    #[test]
    fn under_means_the_directory_or_below() {
        assert!(is_under(b"/usr", b"/usr") && is_under(b"/usr/lib", b"/usr") && is_under(b"/anything", b"/"));
        assert!(!is_under(b"/usrx", b"/usr") && !is_under(b"/us", b"/usr"));
    }

    #[test]
    fn setup_lists_what_is_read_only_and_what_is_writable_again() {
        let cfg = SandboxCfg {
            protect_system: ProtectSystem::Strict,
            private_tmp: true,
            read_only: vec!["/srv/static".into()],
            read_write: vec!["/var/lib/app".into()],
            ..SandboxCfg::default()
        };
        let sb = SandboxSetup::new(&cfg, &["/run/app".to_string()], true, true).unwrap();
        let show = |v: &Vec<Box<[u8]>>| v.iter().map(|p| String::from_utf8_lossy(&p[..p.len() - 1]).into_owned()).collect::<Vec<_>>();
        assert_eq!(show(&sb.ro), ["/srv/static"]);
        assert_eq!(show(&sb.rw), ["/dev", "/proc", "/sys", "/run", "/run/app", "/var/lib/app", "/tmp", "/var/tmp"]);
        assert!(sb.needs_mount_ns() && sb.no_new_privs);
        let plain = SandboxSetup::new(&SandboxCfg { cap_bounding: Some(0), ..SandboxCfg::default() }, &[], true, true).unwrap();
        assert!(!plain.needs_mount_ns(), "capabilities alone need no mount namespace");
        let full = SandboxSetup::new(&SandboxCfg { protect_system: ProtectSystem::Full, no_new_privs: Some(false), ..SandboxCfg::default() }, &[], true, true).unwrap();
        assert_eq!(show(&full.ro), ["/usr", "/boot", "/efi", "/etc"]);
        assert!(!full.no_new_privs, "an explicit false stays false");
    }

    fn setup_with(use_openat2: bool) -> SandboxSetup {
        SandboxSetup::new(&SandboxCfg::default(), &[], true, use_openat2).unwrap()
    }

    fn c(s: &str) -> Vec<u8> {
        let mut v = s.as_bytes().to_vec();
        v.push(0);
        v
    }

    /// A directory with a real subdirectory `real/inner`, a file, and links:
    /// `link -> real`, `real/up -> ..`, `dangling -> nowhere`.
    fn tree(name: &str) -> String {
        let d = std::env::temp_dir().join(format!("graninit-sbx-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join("real/inner")).unwrap();
        std::fs::write(d.join("file"), "x").unwrap();
        std::os::unix::fs::symlink("real", d.join("link")).unwrap();
        std::os::unix::fs::symlink("..", d.join("real/up")).unwrap();
        std::os::unix::fs::symlink("nowhere", d.join("dangling")).unwrap();
        d.to_str().unwrap().to_string()
    }

    #[test]
    fn a_symlink_anywhere_in_a_path_is_refused_by_both_ways_of_opening() {
        let root = tree("links");
        for openat2 in [true, false] {
            let sb = setup_with(openat2);
            let open = |p: String| sb.open_nolinks(c(&p).as_ptr());
            // Plain paths open, directories and files alike; `.` and `//` are fine.
            for ok in [format!("{root}/real/inner"), format!("{root}/file"), format!("{root}//real/./inner"), format!("{root}/")] {
                let fd = open(ok.clone()).unwrap_or_else(|e| panic!("openat2={openat2} {ok}: {e:?}"));
                sys::close_quiet(fd);
            }
            // A link in the last place, in the middle, one that dangles, one that goes up.
            for bad in [format!("{root}/link"), format!("{root}/link/inner"), format!("{root}/dangling"), format!("{root}/real/up"), format!("{root}/real/up/real")] {
                assert_eq!(open(bad.clone()).err(), Some(Errno::LOOP), "openat2={openat2} {bad}");
            }
            assert_eq!(open(format!("{root}/missing")).err(), Some(Errno::NOENT));
            assert_eq!(open(format!("{root}/file/below")).err(), Some(Errno::NOTDIR));
            assert_eq!(sb.open_nolinks(c("relative/path").as_ptr()).err().map(|e| e == Errno::LOOP), Some(false));
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_hole_through_a_link_is_a_refusal_not_a_skip() {
        let root = tree("hole");
        let sb = setup_with(true);
        let link = c(&format!("{root}/link"));
        assert_eq!(sb.open_hole_target(link.as_ptr()).err(), Some(Errno::LOOP));
        assert!(sb.open_hole_target(c(&format!("{root}/missing")).as_ptr()).unwrap().is_none());
        assert!(sb.open_hole_target(c(&format!("{root}/real")).as_ptr()).unwrap().is_some());
        // `/var/tmp` as a link (it often is) is covered by `/tmp` anyway.
        if std::fs::symlink_metadata("/var/tmp").map(|m| m.file_type().is_symlink()).unwrap_or(false) {
            assert!(sb.open_hole_target(c("/var/tmp").as_ptr()).unwrap().is_none());
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn the_descriptor_path_is_formatted_without_a_buffer_overrun() {
        let mut buf = [0xffu8; 32];
        let p = sys::fd_path(0, &mut buf);
        assert_eq!(unsafe { cbytes(p) }, b"/proc/self/fd/0");
        let p = sys::fd_path(1234567, &mut buf);
        assert_eq!(unsafe { cbytes(p) }, b"/proc/self/fd/1234567");
        let p = sys::fd_path(i32::MAX, &mut buf);
        assert_eq!(unsafe { cbytes(p) }, b"/proc/self/fd/2147483647");
    }

    #[test]
    fn a_read_only_mount_under_the_hole_is_found_in_the_snapshot() {
        let mut w = Work::new().unwrap();
        let snap = b"1 0 8:1 / / rw - ext4 /dev/sda1 rw\n20 1 8:2 / /srv ro,nosuid - ext4 /dev/sda2 rw\n21 20 8:3 / /srv/rw rw - ext4 /dev/sda3 rw\n";
        w.snap()[..snap.len()].copy_from_slice(snap);
        w.snap_len = snap.len();
        let at = |w: &Work, p: &str| {
            w.path()[..p.len()].copy_from_slice(p.as_bytes());
            w.contained_in_ro_mount(p.len()).unwrap()
        };
        assert!(!at(&w, "/var/lib/app"), "inside the rw root");
        assert!(at(&w, "/srv"), "a read-only mount itself");
        assert!(at(&w, "/srv/data"), "a directory in it");
        assert!(!at(&w, "/srv/rw/data"), "a writable mount inside it is the nearest one");
        assert!(!at(&w, "/srvx"), "only a mount point's own tree");
    }

    fn bounding(keep: u64, ambient: u64) -> SandboxSetup {
        let cfg = SandboxCfg { cap_bounding: Some(keep), cap_ambient: ambient, ..SandboxCfg::default() };
        SandboxSetup::new(&cfg, &[], true, true).unwrap()
    }

    #[test]
    fn a_capability_that_cannot_be_dropped_fails_the_unit() {
        let sb = bounding(1, 0);
        // Every drop works until EINVAL (past the kernel's last capability): done.
        let mut dropped = Vec::new();
        sb.caps_before_with(false, &mut |opt, cap| {
            assert_eq!(opt, sys::PR_CAPBSET_DROP);
            if cap > 40 {
                return Err(Errno::INVAL);
            }
            dropped.push(cap);
            Ok(())
        })
        .unwrap();
        assert_eq!(dropped, (1..=40).collect::<Vec<_>>(), "capability 0 is kept; the rest go until the last one");
        // Any other failure is the unit's, and nothing more is attempted.
        let mut tried = 0;
        let r = sb.caps_before_with(false, &mut |_, cap| {
            tried += 1;
            if cap == 5 {
                Err(Errno::PERM)
            } else {
                Ok(())
            }
        });
        assert_eq!(r, Err(Errno::PERM), "a failed PR_CAPBSET_DROP was ignored");
        assert_eq!(tried, 5);
        // PR_SET_KEEPCAPS before a user switch that is to keep ambient capabilities.
        let sb = bounding(u64::MAX, 1 << 10);
        let r = sb.caps_before_with(true, &mut |opt, _| if opt == sys::PR_SET_KEEPCAPS { Err(Errno::PERM) } else { Ok(()) });
        assert_eq!(r, Err(Errno::PERM), "a failed PR_SET_KEEPCAPS was ignored");
        let mut asked = false;
        sb.caps_before_with(false, &mut |_, _| {
            asked = true;
            Err(Errno::PERM)
        })
        .unwrap();
        assert!(!asked, "KEEPCAPS only when the user changes");
    }

    #[test]
    fn a_mount_that_cannot_be_remounted_fails_the_unit() {
        let w = Work::new().unwrap();
        // The tree is `/`: every mount of this very process is below it.
        w.path()[..2].copy_from_slice(b"/\0");
        let mut seen = Vec::new();
        w.remount_tree_with(1, true, &mut |mp, flags| {
            seen.push((unsafe { cbytes(mp) }.to_vec(), flags));
            Ok(())
        })
        .unwrap();
        assert!(seen.iter().any(|(p, _)| p == b"/proc"), "mounts of the process are walked: {seen:?}");
        assert!(seen.iter().all(|(_, f)| f & sys::MS_RDONLY != 0), "each is made read-only");
        for e in [Errno::PERM, Errno::INVAL, Errno::ACCES, Errno::NOENT, Errno::BUSY] {
            let mut calls = 0;
            let r = w.remount_tree_with(1, true, &mut |_, _| {
                calls += 1;
                Err(e)
            });
            assert_eq!(r, Err(e), "a refused remount was skipped over");
            assert_eq!(calls, 1, "and the rest was not attempted");
        }
    }

    #[test]
    fn a_mountinfo_that_does_not_fit_is_an_error_not_a_truncation() {
        // The real file is far longer than 16 bytes.
        let mut small = [0u8; 16];
        assert_eq!(Work::read_mountinfo(&mut small), Err(Errno::NOMEM));
        let mut big = vec![0u8; 1 << 20];
        let n = Work::read_mountinfo(&mut big).unwrap();
        assert!(n > 0 && n < big.len());
        // Exactly the size of the file is still all of it.
        let mut exact = vec![0u8; n];
        if Work::read_mountinfo(&mut exact) == Ok(n) {
            assert_eq!(&exact[..], &big[..n]);
        }
        // A mount point too long for its buffer fails the walk.
        let w = Work::new().unwrap();
        let long = [b"1 2 3:4 / ".as_slice(), &[b'x'; PATH_BUF], b" rw - x y z\n"].concat();
        w.snap()[..long.len()].copy_from_slice(&long);
        let mut w = w;
        w.snap_len = long.len();
        w.path()[..2].copy_from_slice(b"/\0");
        assert_eq!(w.contained_in_ro_mount(1), Err(Errno::NAMETOOLONG));
        assert_eq!(w.reapply_ro(&bounding(0, 0), 1), Err(Errno::NAMETOOLONG));
    }

    #[test]
    fn mounts_that_were_read_only_stay_so_inside_a_hole() {
        let mut w = Work::new().unwrap();
        let snap = b"1 0 8:1 / / rw - ext4 /dev/sda1 rw\n20 1 8:2 / /data rw - ext4 /dev/sda2 rw\n21 20 8:3 / /data/ro ro,nosuid - ext4 /dev/sda3 rw\n22 20 8:4 / /data/rw rw - ext4 /dev/sda4 rw\n23 1 8:5 / /other ro - ext4 /dev/sda5 rw\n";
        w.snap()[..snap.len()].copy_from_slice(snap);
        w.snap_len = snap.len();
        // The mounts to be made read-only again are the ones that were, under the hole.
        w.path()[..6].copy_from_slice(b"/data\0");
        let mut seen = Vec::new();
        w.reapply_ro_with(5, &mut |mp, flags| {
            seen.push((String::from_utf8_lossy(unsafe { cbytes(mp) }).into_owned(), flags));
            Ok(())
        })
        .unwrap();
        assert_eq!(seen, [("/data/ro".to_string(), sys::MS_RDONLY | sys::MS_NOSUID)], "only a read-only mount below the hole, with the flags it had");
        assert_eq!(w.reapply_ro_with(5, &mut |_, _| Err(Errno::PERM)), Err(Errno::PERM), "a mount that cannot be made read-only again is the unit's failure");
    }

    #[test]
    fn capability_names() {
        use crate::config::capability_bit;
        assert_eq!(capability_bit("CAP_NET_BIND_SERVICE"), Some(10));
        assert_eq!(capability_bit("net_bind_service"), Some(10));
        assert_eq!(capability_bit("CAP_CHECKPOINT_RESTORE"), Some(40));
        assert_eq!(capability_bit("CAP_NOPE"), None);
        assert_eq!(capability_bit("CAP_CHOWN"), Some(0));
    }
}

//! What a service process is restricted to (`no_new_privs`, `cap_bounding`,
//! `cap_ambient`, `private_tmp`, `protect_system`, `read_only_paths`,
//! `read_write_paths`), applied by the child between `clone` and `execve`.
//!
//! The child shares PID 1's address space and has a stack of a few KiB, so
//! nothing here allocates or uses a path buffer on the stack: every path is
//! a NUL-terminated string packed when the unit was loaded, and the system
//! calls are the raw ones that take pointers (`sys::mount_c`, ...). The one
//! exception is the `/proc/self/mountinfo` fallback for kernels without
//! `mount_setattr(2)`, which reads into an anonymous mapping of its own that
//! it unmaps again.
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
use crate::sys::{self, Errno};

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
    /// Read-only: `/usr` and friends for `protect_system`, then `read_only_paths`.
    ro: Vec<Box<[u8]>>,
    /// Writable again inside what is read-only.
    rw: Vec<Box<[u8]>>,
    tmp_dirs: bool,
}

const STRICT_HOLES: [&str; 4] = ["/dev", "/proc", "/sys", "/run"];

impl SandboxSetup {
    pub fn new(cfg: &SandboxCfg, create_dirs: &[String], use_setattr: bool) -> Result<SandboxSetup, String> {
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
        if self.protect == ProtectSystem::Strict {
            self.set_ro(b"/\0".as_ptr(), true, false)?;
        }
        for p in &self.ro {
            self.bind_ro(p.as_ptr())?;
        }
        for p in &self.rw {
            self.hole(p.as_ptr())?;
        }
        Ok(())
    }

    /// The bounding set before the user switch, and `PR_SET_KEEPCAPS` so that
    /// the ambient capabilities survive it.
    pub fn caps_before_user_switch(&self, switching_user: bool) {
        if let Some(keep) = self.bounding {
            for cap in 0..64usize {
                if keep >> cap & 1 == 0 {
                    // EINVAL: past the last capability this kernel has.
                    if sys::prctl4(sys::PR_CAPBSET_DROP, cap, 0, 0, 0) == Err(Errno::INVAL) {
                        break;
                    }
                }
            }
        }
        if self.ambient != 0 && switching_user {
            let _ = sys::prctl(sys::PR_SET_KEEPCAPS, 1);
        }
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

    /// `path` (a mount point or any directory) bound over itself, read-only.
    fn bind_ro(&self, path: *const u8) -> Result<(), Errno> {
        // SAFETY: `path` is NUL-terminated (packed by `cstr`).
        match unsafe { sys::mount_c(path, path, core::ptr::null(), sys::MS_BIND | sys::MS_REC, core::ptr::null()) } {
            Ok(()) => {}
            // Not there on this system: nothing to protect.
            Err(Errno::NOENT) | Err(Errno::NOTDIR) => return Ok(()),
            Err(e) => return Err(e),
        }
        self.set_ro(path, true, true)
    }

    /// `path` writable inside what is read-only: bound over itself, then
    /// writable. Skipped where it does not exist.
    fn hole(&self, path: *const u8) -> Result<(), Errno> {
        // SAFETY: as above.
        match unsafe { sys::mount_c(path, path, core::ptr::null(), sys::MS_BIND | sys::MS_REC, core::ptr::null()) } {
            Ok(()) => {}
            Err(Errno::NOENT) | Err(Errno::NOTDIR) => return Ok(()),
            Err(e) => return Err(e),
        }
        self.set_ro(path, false, true)
    }

    /// Sets or clears the read-only flag of the mount tree at `path`. Only
    /// that flag: nosuid, nodev and the like stay as they are.
    ///
    /// `mount(MS_REMOUNT | MS_BIND | MS_RDONLY)` would need every flag
    /// repeated and ignores `MS_REC`, so submounts would stay writable;
    /// `mount_setattr(2)` with `AT_RECURSIVE` does exactly this. Kernels
    /// before 5.12 (or `sandbox_mount_setattr = false`) go through
    /// `/proc/self/mountinfo`, mount by mount.
    fn set_ro(&self, path: *const u8, ro: bool, bound: bool) -> Result<(), Errno> {
        let _ = bound;
        if self.use_setattr {
            let attr = sys::MountAttr {
                attr_set: if ro { sys::MOUNT_ATTR_RDONLY } else { 0 },
                attr_clr: if ro { 0 } else { sys::MOUNT_ATTR_RDONLY },
                propagation: 0,
                userns_fd: 0,
            };
            // SAFETY: `path` is NUL-terminated.
            match unsafe { sys::mount_setattr_c(sys::AT_FDCWD, path, sys::AT_RECURSIVE, &attr) } {
                Err(Errno::NOSYS) => {}
                r => return r,
            }
        }
        remount_by_mountinfo(path, ro)
    }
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

/// One `/proc/self/mountinfo` line: the mount point (with `\040`-style
/// escapes undone, written into `mp`; its length) and the mount's flags.
pub fn parse_mountinfo_line(line: &[u8], mp: &mut [u8]) -> Option<(usize, usize)> {
    let mut f = line.split(|&b| b == b' ');
    let raw = f.nth(4)?;
    let opts = f.next()?;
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
        if n == mp.len() {
            return None;
        }
        mp[n] = b;
        n += 1;
        i += 1;
    }
    Some((n, mount_flags_of(opts)))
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

/// The fallback of `set_ro`: every mount at or below `path` is remounted
/// with its own flags and `MS_RDONLY` set or cleared.
fn remount_by_mountinfo(path: *const u8, ro: bool) -> Result<(), Errno> {
    const BUF: usize = 1 << 20;
    // SAFETY: `path` is NUL-terminated.
    let base = unsafe { cbytes(path) };
    // SAFETY: a NUL-terminated literal.
    let fd = unsafe { sys::openat_c(sys::AT_FDCWD, b"/proc/self/mountinfo\0".as_ptr(), sys::o::RDONLY | sys::o::CLOEXEC)? };
    // Demand-paged: costs only what the file really takes. Unmapped below.
    let addr = match sys::mmap_anon(BUF) {
        Ok(a) => a,
        Err(e) => {
            sys::close_quiet(fd);
            return Err(e);
        }
    };
    let buf = unsafe { core::slice::from_raw_parts_mut(addr as *mut u8, BUF) };
    let mut len = 0;
    while len < BUF {
        match sys::read(fd, &mut buf[len..]) {
            Ok(0) => break,
            Ok(n) => len += n,
            Err(Errno::INTR) => {}
            Err(_) => break,
        }
    }
    sys::close_quiet(fd);
    let mut result = Ok(());
    let mut mp = [0u8; 512];
    for line in buf[..len].split(|&b| b == b'\n') {
        let Some((n, flags)) = parse_mountinfo_line(line, &mut mp) else { continue };
        if !is_under(&mp[..n], base) {
            continue;
        }
        // The flags again, with only the read-only bit changed. (Several mounts
        // can share a mount point; the topmost one is what a path reaches,
        // and the same remount on the others is harmless.)
        let flags = if ro { flags | sys::MS_RDONLY } else { flags & !sys::MS_RDONLY };
        mp[n] = 0;
        // SAFETY: `mp` holds a NUL-terminated copy.
        match unsafe { sys::mount_c(core::ptr::null(), mp.as_ptr(), core::ptr::null(), sys::MS_REMOUNT | sys::MS_BIND | flags, core::ptr::null()) } {
            Ok(()) => {}
            // Special mounts (autofs, hidden ones) refuse; not worth failing the unit.
            Err(Errno::INVAL | Errno::PERM | Errno::ACCES | Errno::NOENT | Errno::BUSY) => {}
            Err(e) => result = Err(e),
        }
    }
    let _ = sys::munmap(addr, BUF);
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mountinfo_lines_give_mount_point_and_flags() {
        let mut mp = [0u8; 64];
        let l = b"36 35 98:0 /mnt1 /mnt/my\\040disk rw,nosuid,nodev,noatime master:1 - ext3 /dev/root rw,errors=continue";
        let (n, f) = parse_mountinfo_line(l, &mut mp).unwrap();
        assert_eq!(&mp[..n], b"/mnt/my disk");
        assert_eq!(f, sys::MS_NOSUID | sys::MS_NODEV | sys::MS_NOATIME);
        let (n, f) = parse_mountinfo_line(b"25 1 0:22 / /proc ro,noexec,relatime - proc proc rw", &mut mp).unwrap();
        assert_eq!((&mp[..n], f), (&b"/proc"[..], sys::MS_RDONLY | sys::MS_NOEXEC | sys::MS_RELATIME));
        assert!(parse_mountinfo_line(b"short line", &mut mp).is_none());
        assert!(parse_mountinfo_line(b"", &mut mp).is_none());
        // A mount point that does not fit is not parsed.
        let mut tiny = [0u8; 3];
        assert!(parse_mountinfo_line(b"1 2 3:4 / /longer rw - x y z", &mut tiny).is_none());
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
        let sb = SandboxSetup::new(&cfg, &["/run/app".to_string()], true).unwrap();
        let show = |v: &Vec<Box<[u8]>>| v.iter().map(|p| String::from_utf8_lossy(&p[..p.len() - 1]).into_owned()).collect::<Vec<_>>();
        assert_eq!(show(&sb.ro), ["/srv/static"]);
        assert_eq!(show(&sb.rw), ["/dev", "/proc", "/sys", "/run", "/run/app", "/var/lib/app", "/tmp", "/var/tmp"]);
        assert!(sb.needs_mount_ns() && sb.no_new_privs);
        let plain = SandboxSetup::new(&SandboxCfg { cap_bounding: Some(0), ..SandboxCfg::default() }, &[], true).unwrap();
        assert!(!plain.needs_mount_ns(), "capabilities alone need no mount namespace");
        let full = SandboxSetup::new(&SandboxCfg { protect_system: ProtectSystem::Full, no_new_privs: Some(false), ..SandboxCfg::default() }, &[], true).unwrap();
        assert_eq!(show(&full.ro), ["/usr", "/boot", "/efi", "/etc"]);
        assert!(!full.no_new_privs, "an explicit false stays false");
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

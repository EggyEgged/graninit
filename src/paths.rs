//! Finding programs on any distribution's filesystem layout.
//!
//! Distributions disagree on where daemons live: usr-merged systems (Arch,
//! Fedora, Void, recent Debian) reach everything through `/usr/bin`, split-usr
//! systems (older Debian, Devuan, Gentoo, Alpine) spread it over `/sbin`,
//! `/bin` and `/usr/*`, and systemd's helpers sit in `/usr/lib/systemd` or
//! `/lib/systemd`. This module searches those places.
//!
//! None of it runs on a normal boot: `graninit import` resolves paths once and
//! writes them into unit files. PID 1 only searches when a unit names a bare
//! program (no `/`), or a builtin needs a helper and has no `program` set.

use alloc::string::{String, ToString};
use alloc::vec::Vec;

use crate::sys;

/// Where system programs live, in search order. `/usr/local` first so a
/// locally built program overrides the packaged one, as `$PATH` would.
pub const SEARCH_DIRS: [&str; 8] = [
    "/usr/local/sbin",
    "/usr/local/bin",
    "/usr/sbin",
    "/sbin",
    "/usr/bin",
    "/bin",
    "/usr/lib/systemd",
    "/lib/systemd",
];

/// Directories that are searched after `$PATH` for a bare program name:
/// systemd's daemons (e.g. `systemd-udevd`) are not on anyone's `$PATH`.
const EXTRA_DIRS: [&str; 2] = ["/usr/lib/systemd", "/lib/systemd"];

fn join(root: &str, path: &str) -> String {
    let mut s = String::with_capacity(root.len() + path.len());
    s.push_str(root.trim_end_matches('/'));
    s.push_str(path);
    s
}

/// Whether `path` (as seen from inside `root`; `""` is the live system) is an
/// executable regular file. Symlinks are followed *within* `root`, so an
/// absolute link such as `/sbin/getty -> /bin/busybox` in a scratch tree
/// resolves to the scratch tree's BusyBox, not the host's.
pub fn is_executable_in(root: &str, path: &str) -> bool {
    if root.is_empty() || root == "/" {
        return matches!(sys::stat(path.as_bytes()), Ok(s) if s.executable());
    }
    let mut cur = path.to_string();
    for _ in 0..16 {
        let full = join(root, &cur);
        match sys::lstat(full.as_bytes()) {
            Ok(st) if st.is_symlink() => {
                let Ok(Some(target)) = sys::read_link(full.as_bytes()) else { return false };
                let Ok(target) = String::from_utf8(target) else { return false };
                cur = if target.starts_with('/') {
                    target
                } else {
                    let dir = &cur[..cur.rfind('/').unwrap_or(0)];
                    format!("{dir}/{target}")
                };
            }
            // Directory symlinks earlier in the path (`/sbin -> usr/bin`) are
            // relative on every distribution, so the kernel resolves them
            // inside `root` already.
            Ok(_) => return matches!(sys::stat(full.as_bytes()), Ok(s) if s.executable()),
            Err(_) => return false,
        }
    }
    false
}

/// The first of `names` (in priority order) found in `dirs` under `root`.
/// The result is the path as seen from inside `root`.
pub fn find_in(root: &str, dirs: &[&str], names: &[&str]) -> Option<String> {
    for name in names {
        for dir in dirs {
            let path = format!("{dir}/{name}");
            if is_executable_in(root, &path) {
                return Some(path);
            }
        }
    }
    None
}

/// The first of `names` found in [`SEARCH_DIRS`] under `root`.
pub fn find(root: &str, names: &[&str]) -> Option<String> {
    find_in(root, &SEARCH_DIRS, names)
}

/// Resolves a bare program name the way PID 1 does at load time: through the
/// `$PATH` the unit will run with, then systemd's helper directories.
pub fn which(name: &str, path_env: &str) -> Option<String> {
    if name.is_empty() || name.contains('/') {
        return None;
    }
    for dir in path_env.split(':').filter(|d| d.starts_with('/')).chain(EXTRA_DIRS.iter().copied()) {
        let path = format!("{}/{name}", dir.trim_end_matches('/'));
        if is_executable_in("", &path) {
            return Some(path);
        }
    }
    None
}

// ------------------------------------------------------- well-known daemons

/// The device manager of a system.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DeviceManager {
    /// `systemd-udevd` or eudev's `udevd`, with `udevadm` for coldplug.
    Udev { daemon: String, udevadm: Option<String> },
    /// BusyBox `mdev`.
    Mdev { path: String },
}

/// systemd-udevd, then eudev's `udevd`, then BusyBox `mdev`.
pub fn find_device_manager(root: &str) -> Option<DeviceManager> {
    if let Some(daemon) = find(root, &["systemd-udevd", "udevd", "eudev"]) {
        return Some(DeviceManager::Udev { daemon, udevadm: find(root, &["udevadm"]) });
    }
    find(root, &["mdev"]).map(|path| DeviceManager::Mdev { path })
}

/// util-linux `agetty`, a generic `getty` (BusyBox or agetty under another
/// name), `fgetty`, then BusyBox itself.
pub fn find_getty(root: &str) -> Option<String> {
    find(root, &["agetty", "getty", "fgetty"]).or_else(|| find(root, &["busybox"]))
}

/// The system message bus. The reference `dbus-daemon` when installed (Arch
/// installs it next to dbus-broker): `dbus-broker-launch` hands service
/// activation to systemd, which is not there under graninit. Otherwise
/// dbus-broker (Fedora ships only that).
pub fn find_dbus(root: &str) -> Option<String> {
    find(root, &["dbus-daemon", "dbus-broker-launch"])
}

/// elogind lives outside `$PATH`, in a libexec directory that differs by
/// distribution.
/// `seatd`, the minimal seat manager (compositors without logind).
pub fn find_seatd(root: &str) -> Option<String> {
    find(root, &["seatd"])
}

/// `turnstiled`, which makes a user's runtime directory and session
/// services at login without logind.
pub fn find_turnstile(root: &str) -> Option<String> {
    const DIRS: [&str; 3] = ["/usr/libexec", "/usr/lib/turnstile", "/usr/libexec/turnstile"];
    find(root, &["turnstiled"]).or_else(|| find_in(root, &DIRS, &["turnstiled"]))
}

/// `greetd`, a minimal login manager.
pub fn find_greetd(root: &str) -> Option<String> {
    find(root, &["greetd"])
}

pub fn find_elogind(root: &str) -> Option<String> {
    const DIRS: [&str; 5] = ["/usr/libexec/elogind", "/usr/lib/elogind", "/lib/elogind", "/usr/lib64/elogind", "/lib64/elogind"];
    find_in(root, &DIRS, &["elogind"])
}

/// How a getty program expects its arguments.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GettyFlavor {
    /// util-linux `agetty [options] port [baud] [term]`.
    Agetty,
    /// The BusyBox binary itself: `busybox getty [options] baud tty [term]`.
    BusyboxMulticall,
    /// A program named `getty` (BusyBox applet or another agetty-compatible
    /// one): `getty [options] baud tty [term]`, which agetty also accepts.
    Getty,
    /// `fgetty tty`: no baud rate or terminal type.
    Fgetty,
}

pub fn getty_flavor(program: &str) -> GettyFlavor {
    match program.rsplit('/').next().unwrap_or(program) {
        "agetty" => GettyFlavor::Agetty,
        "busybox" => GettyFlavor::BusyboxMulticall,
        "fgetty" => GettyFlavor::Fgetty,
        _ => GettyFlavor::Getty,
    }
}

/// `/sbin` (or another directory) is a symlink into `/usr`: a usr-merged layout.
pub fn is_usr_merged(root: &str) -> bool {
    matches!(sys::lstat(join(root, "/sbin").as_bytes()), Ok(s) if s.is_symlink())
        || matches!(sys::lstat(join(root, "/bin").as_bytes()), Ok(s) if s.is_symlink())
}

/// Lists `dir` (under `root`), sorted; empty if it does not exist.
pub fn list_dir(root: &str, dir: &str) -> Vec<String> {
    let mut names: Vec<String> = match sys::read_dir(join(root, dir).as_bytes()) {
        Ok(entries) => entries.into_iter().map(|e| e.name).collect(),
        Err(_) => Vec::new(),
    };
    names.sort();
    names
}

/// `root` + `path`.
pub fn under(root: &str, path: &str) -> String {
    if root.is_empty() || root == "/" {
        path.to_string()
    } else {
        join(root, path)
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::os::unix::fs::{symlink, PermissionsExt};
    use std::path::Path;

    /// A scratch directory standing in for a distribution's root filesystem.
    pub struct Tree {
        pub root: String,
    }

    impl Tree {
        pub fn new(name: &str) -> Tree {
            // Tests run in parallel and several build the same distribution.
            static SEQ: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
            let n = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let root = std::env::temp_dir().join(format!("graninit-tree-{name}-{}-{n}", std::process::id()));
            let _ = std::fs::remove_dir_all(&root);
            std::fs::create_dir_all(&root).unwrap();
            Tree { root: root.to_str().unwrap().to_string() }
        }
        fn p(&self, rel: &str) -> String {
            format!("{}/{}", self.root, rel.trim_start_matches('/'))
        }
        /// Never write through a symlink: in these trees they may be
        /// absolute and point at the host.
        fn writable(&self, rel: &str) -> String {
            let p = self.p(rel);
            assert!(!std::fs::symlink_metadata(&p).is_ok_and(|m| m.file_type().is_symlink()), "{rel} is a symlink in the test tree");
            std::fs::create_dir_all(Path::new(&p).parent().unwrap()).unwrap();
            p
        }
        /// An executable; an existing file keeps its content.
        pub fn exe(&self, rel: &str) -> &Self {
            let p = self.writable(rel);
            if !Path::new(&p).exists() {
                std::fs::write(&p, "#!/bin/sh\n").unwrap();
            }
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
            self
        }
        pub fn file(&self, rel: &str, text: &str) -> &Self {
            let p = self.writable(rel);
            std::fs::write(&p, text).unwrap();
            self
        }
        pub fn link(&self, rel: &str, target: &str) -> &Self {
            let p = self.p(rel);
            std::fs::create_dir_all(Path::new(&p).parent().unwrap()).unwrap();
            symlink(target, &p).unwrap();
            self
        }
        pub fn dir(&self, rel: &str) -> &Self {
            std::fs::create_dir_all(self.p(rel)).unwrap();
            self
        }
        pub fn read(&self, rel: &str) -> String {
            std::fs::read_to_string(self.p(rel)).unwrap_or_default()
        }
        pub fn exists(&self, rel: &str) -> bool {
            Path::new(&self.p(rel)).exists()
        }
    }

    impl Drop for Tree {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    /// usr-merged: `/sbin`, `/bin`, `/usr/sbin` and `/lib` all lead into `/usr`.
    fn merged(t: &Tree) {
        t.dir("usr/bin").dir("usr/lib").link("bin", "usr/bin").link("sbin", "usr/bin").link("usr/sbin", "bin").link("lib", "usr/lib");
    }

    pub fn arch() -> Tree {
        let t = Tree::new("arch");
        merged(&t);
        t.exe("usr/bin/sh");
        t.exe("usr/bin/agetty").exe("usr/lib/systemd/systemd-udevd").exe("usr/bin/udevadm").exe("usr/bin/dbus-broker-launch").exe("usr/bin/dbus-daemon").exe("usr/bin/kmod").link("usr/bin/modprobe", "kmod").exe("usr/bin/loadkeys").exe("usr/bin/setfont").exe("usr/bin/fsck").exe("usr/lib/systemd/systemd");
        t.file("etc/os-release", "ID=arch\n");
        t
    }

    /// Split-usr Debian (bullseye and older, Devuan).
    pub fn debian() -> Tree {
        let t = Tree::new("debian");
        t.exe("bin/sh");
        t.exe("sbin/agetty").exe("lib/systemd/systemd-udevd").exe("bin/udevadm").exe("usr/bin/dbus-daemon").exe("bin/kmod").link("sbin/modprobe", "/bin/kmod").exe("bin/loadkeys").exe("bin/setfont").exe("sbin/fsck").exe("lib/systemd/systemd");
        t.file("etc/os-release", "ID=debian\n");
        t
    }

    pub fn fedora() -> Tree {
        let t = Tree::new("fedora");
        merged(&t);
        t.exe("usr/bin/sh");
        t.exe("usr/bin/agetty").exe("usr/lib/systemd/systemd-udevd").exe("usr/bin/udevadm").exe("usr/bin/dbus-broker-launch").exe("usr/bin/kmod").link("usr/bin/modprobe", "../bin/kmod").exe("usr/bin/loadkeys").exe("usr/bin/setfont").exe("usr/lib/systemd/systemd");
        t.file("etc/os-release", "ID=fedora\n");
        t
    }

    /// BusyBox applets as absolute symlinks, eudev absent: mdev.
    pub fn alpine() -> Tree {
        let t = Tree::new("alpine");
        t.exe("bin/busybox").link("bin/sh", "/bin/busybox").link("sbin/getty", "/bin/busybox").link("sbin/mdev", "/bin/busybox").link("sbin/modprobe", "/bin/busybox").exe("usr/bin/dbus-daemon").link("sbin/fsck", "/bin/busybox");
        t.file("etc/os-release", "ID=alpine\n");
        t
    }

    pub fn void() -> Tree {
        let t = Tree::new("void");
        merged(&t);
        t.exe("usr/bin/sh");
        t.exe("usr/bin/agetty").exe("usr/bin/udevd").exe("usr/bin/udevadm").exe("usr/bin/dbus-daemon").exe("usr/bin/modprobe").exe("usr/bin/loadkeys").exe("usr/bin/setfont").exe("usr/libexec/elogind/elogind").exe("usr/bin/fsck");
        t.file("etc/os-release", "ID=\"void\"\n");
        t
    }

    #[test]
    fn finds_core_daemons_on_every_layout() {
        let a = arch();
        assert_eq!(find_device_manager(&a.root), Some(DeviceManager::Udev { daemon: "/usr/lib/systemd/systemd-udevd".into(), udevadm: Some("/usr/sbin/udevadm".into()) }));
        assert_eq!(find_getty(&a.root).as_deref(), Some("/usr/sbin/agetty"));
        assert_eq!(find_dbus(&a.root).as_deref(), Some("/usr/sbin/dbus-daemon"), "dbus-daemon preferred when both exist");
        assert_eq!(find(&a.root, &["modprobe"]).as_deref(), Some("/usr/sbin/modprobe"));
        assert!(is_usr_merged(&a.root));

        let d = debian();
        assert_eq!(find_device_manager(&d.root), Some(DeviceManager::Udev { daemon: "/lib/systemd/systemd-udevd".into(), udevadm: Some("/bin/udevadm".into()) }));
        assert_eq!(find_getty(&d.root).as_deref(), Some("/sbin/agetty"));
        assert_eq!(find_dbus(&d.root).as_deref(), Some("/usr/bin/dbus-daemon"));
        // An absolute symlink resolves inside the tree, not on the host.
        assert_eq!(find(&d.root, &["modprobe"]).as_deref(), Some("/sbin/modprobe"));
        assert!(!is_usr_merged(&d.root));

        let f = fedora();
        assert_eq!(find_device_manager(&f.root), Some(DeviceManager::Udev { daemon: "/usr/lib/systemd/systemd-udevd".into(), udevadm: Some("/usr/sbin/udevadm".into()) }));
        assert_eq!(find_dbus(&f.root).as_deref(), Some("/usr/sbin/dbus-broker-launch"));

        let al = alpine();
        assert_eq!(find_device_manager(&al.root), Some(DeviceManager::Mdev { path: "/sbin/mdev".into() }));
        assert_eq!(find_getty(&al.root).as_deref(), Some("/sbin/getty"));
        assert_eq!(getty_flavor("/sbin/getty"), GettyFlavor::Getty);
        assert_eq!(find(&al.root, &["loadkeys"]), None);

        let v = void();
        assert_eq!(find_device_manager(&v.root), Some(DeviceManager::Udev { daemon: "/usr/sbin/udevd".into(), udevadm: Some("/usr/sbin/udevadm".into()) }));
        assert_eq!(find_elogind(&v.root).as_deref(), Some("/usr/libexec/elogind/elogind"));
        assert_eq!(find_elogind(&a.root), None);

        // Seat and session helpers, wherever the distribution keeps them.
        let s = Tree::new("seat");
        s.exe("usr/bin/seatd").exe("usr/bin/greetd").exe("usr/libexec/turnstiled");
        assert_eq!(find_seatd(&s.root).as_deref(), Some("/usr/bin/seatd"));
        assert_eq!(find_greetd(&s.root).as_deref(), Some("/usr/bin/greetd"));
        assert_eq!(find_turnstile(&s.root).as_deref(), Some("/usr/libexec/turnstiled"));
        assert_eq!((find_seatd(&a.root), find_greetd(&a.root), find_turnstile(&a.root)), (None, None, None));

        // Nothing at all: nothing found, no panic.
        let empty = Tree::new("empty");
        assert_eq!(find_device_manager(&empty.root), None);
        assert_eq!(find_getty(&empty.root), None);
    }

    #[test]
    fn dangling_and_non_executable_files_are_not_programs() {
        let t = Tree::new("odd");
        t.file("usr/bin/notexec", "x").link("usr/bin/dangling", "/nowhere/at/all").link("usr/bin/loop", "loop");
        assert!(!is_executable_in(&t.root, "/usr/bin/notexec"));
        assert!(!is_executable_in(&t.root, "/usr/bin/dangling"));
        assert!(!is_executable_in(&t.root, "/usr/bin/loop"));
    }

    #[test]
    fn which_searches_path_then_systemd_dirs() {
        assert_eq!(which("sh", "/nonexistent:/bin:/usr/bin").as_deref().map(|p| p.ends_with("/sh")), Some(true));
        assert_eq!(which("graninit-no-such-program", "/bin:/usr/bin"), None);
        assert_eq!(which("/bin/sh", "/bin"), None);
        assert_eq!(which("", "/bin"), None);
    }
}

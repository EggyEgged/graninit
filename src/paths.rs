//! Finding programs on any distribution's filesystem layout.

use alloc::string::{String, ToString};
use crate::sys;

pub const SEARCH_DIRS: [&str; 8] = [
    "/usr/local/sbin", "/usr/local/bin", "/usr/sbin", "/sbin",
    "/usr/bin", "/bin", "/usr/lib/systemd", "/lib/systemd",
];
const EXTRA_DIRS: [&str; 2] = ["/usr/lib/systemd", "/lib/systemd"];

/// Whether `path` under `root` (`""` = live system) is an executable regular file.
pub fn is_executable_in(root: &str, path: &str) -> bool {
    if root.is_empty() || root == "/" { return matches!(sys::stat(path.as_bytes()), Ok(s) if s.executable()); }
    let prefix = root.trim_end_matches('/');
    let mut cur = path.to_string();
    for _ in 0..16 {
        let full = format!("{prefix}{cur}");
        match sys::lstat(full.as_bytes()) {
            Ok(st) if st.is_symlink() => {
                let Ok(Some(t)) = sys::read_link(full.as_bytes()) else { return false };
                let Ok(t) = String::from_utf8(t) else { return false };
                cur = if t.starts_with('/') { t } else { format!("{}/{t}", &cur[..cur.rfind('/').unwrap_or(0)]) };
            }
            Ok(_) => return matches!(sys::stat(full.as_bytes()), Ok(s) if s.executable()),
            Err(_) => return false,
        }
    }
    false
}

/// The first of `names` (in priority order) found in `dirs` under `root`.
pub fn find_in(root: &str, dirs: &[&str], names: &[&str]) -> Option<String> {
    for name in names {
        for dir in dirs {
            let path = format!("{dir}/{name}");
            if is_executable_in(root, &path) { return Some(path); }
        }
    }
    None
}

/// The first of `names` found in [`SEARCH_DIRS`] under `root`.
pub fn find(root: &str, names: &[&str]) -> Option<String> { find_in(root, &SEARCH_DIRS, names) }

/// Resolves a bare program name through `path_env`, then systemd's helper dirs.
pub fn which(name: &str, path_env: &str) -> Option<String> {
    if name.is_empty() || name.contains('/') { return None; }
    for dir in path_env.split(':').filter(|d| d.starts_with('/')).chain(EXTRA_DIRS) {
        let path = format!("{}/{name}", dir.trim_end_matches('/'));
        if is_executable_in("", &path) { return Some(path); }
    }
    None
}

/// util-linux `agetty`, a generic `getty`, `fgetty`, then BusyBox.
pub fn find_getty(root: &str) -> Option<String> { find(root, &["agetty", "getty", "fgetty", "busybox"]) }

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GettyFlavor { Agetty, BusyboxMulticall, Getty, Fgetty }

pub fn getty_flavor(program: &str) -> GettyFlavor {
    match program.rsplit('/').next().unwrap_or(program) {
        "agetty" => GettyFlavor::Agetty,
        "busybox" => GettyFlavor::BusyboxMulticall,
        "fgetty" => GettyFlavor::Fgetty,
        _ => GettyFlavor::Getty,
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::os::unix::fs::{symlink, PermissionsExt};
    use std::path::Path;

    pub struct Tree { pub root: String }

    impl Tree {
        pub fn new(name: &str) -> Tree {
            static SEQ: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
            let n = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let root = std::env::temp_dir().join(format!("graninit-tree-{name}-{}-{n}", std::process::id()));
            let _ = std::fs::remove_dir_all(&root);
            std::fs::create_dir_all(&root).unwrap();
            Tree { root: root.to_str().unwrap().to_string() }
        }
        fn p(&self, rel: &str) -> String { format!("{}/{}", self.root, rel.trim_start_matches('/')) }
        fn writable(&self, rel: &str) -> String {
            let p = self.p(rel);
            assert!(!std::fs::symlink_metadata(&p).is_ok_and(|m| m.file_type().is_symlink()), "{rel} is a symlink");
            std::fs::create_dir_all(Path::new(&p).parent().unwrap()).unwrap();
            p
        }
        pub fn exe(&self, rel: &str) -> &Self {
            let p = self.writable(rel);
            if !Path::new(&p).exists() { std::fs::write(&p, "#!/bin/sh\n").unwrap(); }
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
            self
        }
        pub fn file(&self, rel: &str, text: &str) -> &Self { std::fs::write(self.writable(rel), text).unwrap(); self }
        pub fn link(&self, rel: &str, target: &str) -> &Self {
            let p = self.p(rel);
            std::fs::create_dir_all(Path::new(&p).parent().unwrap()).unwrap();
            symlink(target, &p).unwrap();
            self
        }
        pub fn dir(&self, rel: &str) -> &Self { std::fs::create_dir_all(self.p(rel)).unwrap(); self }
        pub fn read(&self, rel: &str) -> String { std::fs::read_to_string(self.p(rel)).unwrap_or_default() }
        pub fn exists(&self, rel: &str) -> bool { Path::new(&self.p(rel)).exists() }
    }

    impl Drop for Tree {
        fn drop(&mut self) { let _ = std::fs::remove_dir_all(&self.root); }
    }

    pub fn arch() -> Tree {
        let t = Tree::new("arch");
        t.dir("usr/bin").dir("usr/lib").link("bin", "usr/bin").link("sbin", "usr/bin").link("usr/sbin", "bin").link("lib", "usr/lib")
            .exe("usr/bin/sh").exe("usr/bin/agetty").exe("usr/lib/systemd/systemd-udevd").exe("usr/bin/udevadm")
            .exe("usr/bin/dbus-broker-launch").exe("usr/bin/dbus-daemon").exe("usr/bin/kmod").link("usr/bin/modprobe", "kmod")
            .exe("usr/bin/loadkeys").exe("usr/bin/setfont").exe("usr/bin/fsck").exe("usr/lib/systemd/systemd")
            .file("etc/os-release", "ID=arch\n");
        t
    }

    pub fn debian() -> Tree {
        let t = Tree::new("debian");
        t.exe("bin/sh").exe("sbin/agetty").exe("lib/systemd/systemd-udevd").exe("bin/udevadm")
            .exe("usr/bin/dbus-daemon").exe("bin/kmod").link("sbin/modprobe", "/bin/kmod")
            .exe("bin/loadkeys").exe("bin/setfont").exe("sbin/fsck").exe("lib/systemd/systemd")
            .file("etc/os-release", "ID=debian\n");
        t
    }

    pub fn alpine() -> Tree {
        let t = Tree::new("alpine");
        t.exe("bin/busybox").link("bin/sh", "/bin/busybox").link("sbin/getty", "/bin/busybox")
            .link("sbin/mdev", "/bin/busybox").link("sbin/modprobe", "/bin/busybox")
            .exe("usr/bin/dbus-daemon").link("sbin/fsck", "/bin/busybox").file("etc/os-release", "ID=alpine\n");
        t
    }

    #[test]
    fn finds_getty_and_programs() {
        let (a, d, al, empty) = (arch(), debian(), alpine(), Tree::new("empty"));
        assert_eq!(find_getty(&a.root).as_deref(), Some("/usr/sbin/agetty"));
        assert_eq!(find(&a.root, &["modprobe"]).as_deref(), Some("/usr/sbin/modprobe"));
        assert_eq!(find_getty(&d.root).as_deref(), Some("/sbin/agetty"));
        assert_eq!(find(&d.root, &["modprobe"]).as_deref(), Some("/sbin/modprobe"));
        assert_eq!(find_getty(&al.root).as_deref(), Some("/sbin/getty"));
        assert_eq!(getty_flavor("/sbin/getty"), GettyFlavor::Getty);
        assert_eq!(find(&al.root, &["loadkeys"]), None);
        assert_eq!(find_getty(&empty.root), None);
    }

    #[test]
    fn dangling_and_non_executable_files_are_not_programs() {
        let t = Tree::new("odd");
        t.file("usr/bin/notexec", "x").link("usr/bin/dangling", "/nowhere/at/all").link("usr/bin/loop", "loop");
        for p in ["/usr/bin/notexec", "/usr/bin/dangling", "/usr/bin/loop"] { assert!(!is_executable_in(&t.root, p)); }
    }

    #[test]
    fn which_searches_path_then_systemd_dirs() {
        assert_eq!(which("sh", "/nonexistent:/bin:/usr/bin").as_deref().map(|p| p.ends_with("/sh")), Some(true));
        for p in ["graninit-no-such-program", "/bin/sh", ""] { assert_eq!(which(p, "/bin:/usr/bin"), None); }
    }
}

//! Work PID 1 does itself instead of spawning a process.
//!
//! Setting the hostname, applying sysctl settings and bringing `lo` up are a
//! handful of syscalls each; running `/usr/bin/hostname`, `sysctl --system`
//! and `ip link` for them costs more than everything else in boot put
//! together. Units with `builtin = ...` run these inline.

use alloc::string::{String, ToString};
use alloc::vec::Vec;

use crate::sys::{self, Errno, Res};

fn trim(b: &[u8]) -> &[u8] {
    let start = b.iter().position(|c| !c.is_ascii_whitespace()).unwrap_or(b.len());
    match b.iter().rposition(|c| !c.is_ascii_whitespace()) {
        Some(end) if end >= start => &b[start..=end],
        _ => &[],
    }
}

/// (uid, gid, supplementary groups) for a user, read from `/etc/passwd` and
/// `/etc/group`. There is no NSS: users must exist in those files.
pub fn resolve_user(name: &str, group: Option<&str>) -> Result<(u32, u32, Vec<u32>), String> {
    if name.is_empty() || name.len() > 64 || name.bytes().any(|b| b == b':' || b.is_ascii_whitespace()) {
        return Err(format!("invalid user name '{name}'"));
    }
    let passwd = sys::read_file(b"/etc/passwd", 4 << 20).map_err(|e| format!("cannot read /etc/passwd: {e}"))?;
    let line = passwd
        .split(|&b| b == b'\n')
        .find(|l| l.split(|&b| b == b':').next() == Some(name.as_bytes()))
        .ok_or_else(|| format!("user '{name}' not found in /etc/passwd"))?;
    let fields: Vec<&[u8]> = line.split(|&b| b == b':').collect();
    // name:password:uid:gid:gecos:home:shell
    let parse = |s: &[u8]| core::str::from_utf8(s).ok().and_then(|s| s.trim().parse::<u32>().ok());
    let field = |i: usize| fields.get(i).copied().unwrap_or(b"");
    let uid = parse(field(2)).ok_or_else(|| format!("user '{name}' has no uid"))?;
    let default_gid = parse(field(3)).unwrap_or(0);
    let gid = match group {
        None => default_gid,
        Some(g) => {
            let text = sys::read_file(b"/etc/group", 4 << 20).map_err(|e| format!("cannot read /etc/group: {e}"))?;
            text.split(|&b| b == b'\n')
                .find(|l| l.split(|&b| b == b':').next() == Some(g.as_bytes()))
                .and_then(|l| l.split(|&b| b == b':').nth(2))
                .and_then(parse)
                .ok_or_else(|| format!("group '{g}' not found in /etc/group"))?
        }
    };

    // Supplementary groups: every group listing the user as a member.
    let mut groups = Vec::new();
    if let Ok(text) = sys::read_file(b"/etc/group", 4 << 20) {
        for line in text.split(|&b| b == b'\n') {
            let f: Vec<&[u8]> = line.split(|&b| b == b':').collect();
            // group:password:gid:members
            let (Some(g), Some(members)) = (f.get(2).and_then(|s| parse(s)), f.get(3).copied()) else { continue };
            let member = members.split(|&b| b == b',').any(|m| m == name.as_bytes());
            if member && g != gid && !groups.contains(&g) {
                groups.push(g);
            }
        }
    }
    Ok((uid, gid, groups))
}

/// Parses one `/etc/default/*`-style environment file (`KEY=VALUE`, `#` comments,
/// optional `export ` prefix and single/double quotes) into `out`.
pub fn parse_env_bytes(data: &[u8], out: &mut Vec<(String, String)>) {
    for raw_line in data.split(|&b| b == b'\n') {
        let mut line = trim(raw_line);
        if line.is_empty() || line[0] == b'#' {
            continue;
        }
        if let Some(rest) = line.strip_prefix(b"export ") {
            line = trim(rest);
        }
        let Some(eq) = line.iter().position(|&b| b == b'=') else { continue };
        let key_b = trim(&line[..eq]);
        if key_b.is_empty() || key_b.iter().any(|&b| b == b'\0' || b.is_ascii_whitespace()) {
            continue;
        }
        let mut val_b = trim(&line[eq + 1..]);
        if val_b.len() >= 2 && ((val_b[0] == b'"' && val_b[val_b.len() - 1] == b'"') || (val_b[0] == b'\'' && val_b[val_b.len() - 1] == b'\'')) {
            val_b = &val_b[1..val_b.len() - 1];
        }
        let Ok(key) = core::str::from_utf8(key_b) else { continue };
        let Ok(val) = core::str::from_utf8(val_b) else { continue };
        if let Some(pos) = out.iter().position(|(k, _)| k == key) {
            out[pos].1 = val.to_string();
        } else {
            out.push((key.to_string(), val.to_string()));
        }
    }
}

/// Reads a unit's `env_file` paths (`-path` ignores missing files) into `out`.
pub fn load_env_files(paths: &[String], out: &mut Vec<(String, String)>) -> Result<(), String> {
    for spec in paths {
        let (optional, path) = match spec.strip_prefix('-') {
            Some(p) => (true, p),
            None => (false, spec.as_str()),
        };
        match sys::read_file(path.as_bytes(), 1 << 20) {
            Ok(data) => parse_env_bytes(&data, out),
            Err(sys::Errno::NOENT) if optional => {}
            Err(e) => return Err(format!("cannot read env_file '{path}': {e}")),
        }
    }
    Ok(())
}

/// Sets the kernel hostname from the first line of `file`.
pub fn hostname(file: &[u8]) -> Res<()> {
    let data = sys::read_file(file, 4096)?;
    let first = data.split(|&b| b == b'\n').next().unwrap_or(b"");
    let name = trim(first);
    if name.is_empty() {
        return Err(Errno::INVAL);
    }
    sys::sethostname(name)
}

/// Brings a network interface up (`ip link set dev X up`).
pub fn link_up(dev: &[u8]) -> Res<()> {
    if dev.is_empty() || dev.len() >= sys::IFNAMSIZ {
        return Err(Errno::INVAL);
    }
    let fd = sys::socket_raw(sys::AF_INET, sys::SOCK_DGRAM)?;
    let mut ifr = sys::IfReq { name: [0; sys::IFNAMSIZ], flags: 0, pad: [0; 22] };
    ifr.name[..dev.len()].copy_from_slice(dev);
    let r = sys::ioctl_us(fd, sys::SIOCGIFFLAGS, &ifr as *const sys::IfReq as usize)
        .and_then(|_| {
            ifr.flags |= sys::IFF_UP;
            sys::ioctl_us(fd, sys::SIOCSIFFLAGS, &ifr as *const sys::IfReq as usize)
        })
        .map(|_| ());
    sys::close_quiet(fd);
    r
}

/// Strips a trailing `#`/`;` comment that is not inside quotes.
fn strip_comment(s: &str) -> &str {
    let mut quote = ' ';
    for (i, c) in s.char_indices() {
        match c {
            '"' | '\'' if quote == ' ' => quote = c,
            '"' | '\'' if quote == c => quote = ' ',
            '#' | ';' if quote == ' ' => return &s[..i],
            _ => {}
        }
    }
    s
}

/// Applies `key = value` lines of a sysctl file. Returns (applied, failed).
///
/// `root` is normally empty; tests point it at a scratch directory.
pub fn apply_sysctl_into(text: &[u8], root: &str, errors: &mut Vec<String>) -> (usize, usize) {
    let (mut ok, mut failed) = (0, 0);
    let mut path = String::with_capacity(256);
    for raw in text.split(|&b| b == b'\n') {
        let Ok(line) = core::str::from_utf8(raw) else { continue };
        let line = strip_comment(line).trim();
        if line.is_empty() {
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            errors.push(format!("sysctl: not key = value: {line}"));
            continue;
        };
        let key = key.trim();
        path.clear();
        path.push_str(root);
        path.push_str("/proc/sys/");
        for c in key.chars() {
            path.push(if c == '.' || c == '/' { '/' } else { c });
        }
        let value = value.trim().trim_matches('"').trim_matches('\'');
        let mut buf = Vec::with_capacity(value.len() + 1);
        buf.extend_from_slice(value.as_bytes());
        buf.push(b'\n');
        let _ = sys::mkdirs(path[..path.rfind('/').unwrap()].as_bytes(), 0o755);
        match sys::write_file(path.as_bytes(), &buf, 0o644) {
            Ok(()) => ok += 1,
            Err(e) => {
                failed += 1;
                errors.push(format!("sysctl: {key}: {e}"));
            }
        }
    }
    (ok, failed)
}

/// Unit action for `builtin = "sysctl"`: every `*.conf` in the standard
/// directories, then `/etc/sysctl.conf`.
pub fn apply_sysctl(text: &[u8], errors: &mut Vec<String>) -> (usize, usize) {
    apply_sysctl_into(text, "", errors)
}

pub fn sysctl_all() -> Res<(usize, Vec<String>)> {
    // Standard sysctl.d(5) precedence: earlier directories override later ones
    // with the same basename; files are applied in lexicographical order by basename.
    let mut seen: Vec<(String, String)> = Vec::new();
    for d in ["/run/sysctl.d", "/etc/sysctl.d", "/usr/local/lib/sysctl.d", "/usr/lib/sysctl.d"] {
        if let Ok(entries) = sys::read_dir(d.as_bytes()) {
            for e in entries {
                if e.name.ends_with(".conf") && !seen.iter().any(|(base, _)| base == &e.name) {
                    seen.push((e.name.clone(), format!("{d}/{}", e.name)));
                }
            }
        }
    }
    seen.sort_by(|a, b| a.0.cmp(&b.0));
    let mut files: Vec<String> = seen.into_iter().map(|(_, path)| path).collect();
    files.push("/etc/sysctl.conf".to_string());
    let mut errors = Vec::new();
    let mut ok = 0;
    for file in files {
        match sys::read_file(file.as_bytes(), 4 << 20) {
            Ok(text) => {
                let (o, _) = apply_sysctl(&text, &mut errors);
                ok += o;
            }
            Err(sys::Errno::NOENT) => {}
            Err(e) => errors.push(format!("{file}: {e}")),
        }
    }
    Ok((ok, errors))
}

/// Network and FUSE filesystem types skipped by `builtin = "fstab"` (these
/// should be mounted after networking is up).
const NET_FS: [&str; 10] = [
    "nfs", "nfs4", "cifs", "smb3", "smbfs", "ncpfs", "glusterfs", "ceph", "sshfs", "9p",
];

#[derive(Debug, PartialEq, Eq)]
pub struct FstabEntry {
    pub spec: String,
    pub target: String,
    pub fstype: String,
    pub opts: String,
}

/// Parses one non-comment line of `/etc/fstab`.
pub fn parse_fstab_line(line: &str) -> Option<FstabEntry> {
    let line = line.split('#').next()?.trim();
    if line.is_empty() {
        return None;
    }
    let mut it = line.split_ascii_whitespace();
    let spec = it.next()?.to_string();
    let target = it.next()?.to_string();
    let fstype = it.next()?.to_string();
    let opts = it.next().unwrap_or("defaults").to_string();
    Some(FstabEntry { spec, target, fstype, opts })
}

/// Resolves `UUID=...`, `LABEL=...`, `PARTUUID=...`, `PARTLABEL=...` to their
/// `/dev/disk/by-*` symlink path.
pub fn resolve_mount_spec(spec: &str) -> String {
    if let Some(v) = spec.strip_prefix("UUID=") {
        format!("/dev/disk/by-uuid/{}", v.trim_matches('"'))
    } else if let Some(v) = spec.strip_prefix("LABEL=") {
        format!("/dev/disk/by-label/{}", v.trim_matches('"'))
    } else if let Some(v) = spec.strip_prefix("PARTUUID=") {
        format!("/dev/disk/by-partuuid/{}", v.trim_matches('"'))
    } else if let Some(v) = spec.strip_prefix("PARTLABEL=") {
        format!("/dev/disk/by-partlabel/{}", v.trim_matches('"'))
    } else {
        spec.to_string()
    }
}

/// Splits fstab options into Linux `mount(2)` flags, filesystem-specific data,
/// and whether the entry should be skipped at early boot (`noauto` / `_netdev`).
pub fn parse_mount_opts(opts: &str) -> (usize, String, bool) {
    let mut flags = 0usize;
    let mut data = String::new();
    let mut skip = false;
    for opt in opts.split(',').map(str::trim).filter(|s| !s.is_empty()) {
        match opt {
            "defaults" | "auto" | "nofail" | "user" | "nouser" | "users" | "async" | "suid" | "dev" | "exec" | "rw" => {}
            "noauto" | "_netdev" => skip = true,
            "ro" => flags |= sys::MS_RDONLY,
            "nosuid" => flags |= sys::MS_NOSUID,
            "nodev" => flags |= sys::MS_NODEV,
            "noexec" => flags |= sys::MS_NOEXEC,
            "sync" => flags |= sys::MS_SYNCHRONOUS,
            "remount" => flags |= sys::MS_REMOUNT,
            "noatime" => flags |= sys::MS_NOATIME,
            "nodiratime" => flags |= sys::MS_NODIRATIME,
            "relatime" => flags |= sys::MS_RELATIME,
            "strictatime" => flags |= sys::MS_STRICTATIME,
            "bind" => flags |= sys::MS_BIND,
            other => {
                if !data.is_empty() {
                    data.push(',');
                }
                data.push_str(other);
            }
        }
    }
    (flags, data, skip)
}

fn is_mounted_dir(target: &[u8]) -> bool {
    let Ok(st) = sys::stat(target) else { return false };
    let parent = match target.iter().rposition(|&b| b == b'/') {
        Some(0) | None => b"/" as &[u8],
        Some(i) => &target[..i],
    };
    match sys::stat(parent) {
        Ok(pst) => st.dev != pst.dev,
        Err(_) => false,
    }
}

/// Unit action for `builtin = "remount-rw"`: remounts `/` read-write.
pub fn remount_rw() -> Res<()> {
    sys::mount(None, b"/", None, sys::MS_REMOUNT, None)
}

/// Unit action for `builtin = "fstab"`: remounts `/` read-write (unless `ro`),
/// mounts local filesystems from `/etc/fstab`, and activates swap entries.
pub fn mount_fstab(path: &[u8]) -> Res<(usize, Vec<String>)> {
    let text = match sys::read_file(path, 1 << 20) {
        Ok(t) => t,
        Err(sys::Errno::NOENT) => {
            // Even without /etc/fstab, ensure root is writable.
            let _ = sys::mount(None, b"/", None, sys::MS_REMOUNT, None);
            return Ok((0, Vec::new()));
        }
        Err(e) => return Err(e),
    };
    let s = core::str::from_utf8(&text).map_err(|_| Errno::INVAL)?;
    let mut mounted = 0usize;
    let mut errors = Vec::new();
    let mut saw_root = false;

    for line in s.lines() {
        let Some(entry) = parse_fstab_line(line) else { continue };
        let (flags, data, skip) = parse_mount_opts(&entry.opts);
        let nofail = entry.opts.split(',').any(|o| o.trim() == "nofail");
        if skip || NET_FS.contains(&entry.fstype.as_str()) || entry.fstype.starts_with("fuse.") {
            continue;
        }
        let spec = resolve_mount_spec(&entry.spec);
        if entry.fstype == "swap" {
            match sys::swapon(spec.as_bytes(), 0) {
                Ok(()) | Err(Errno::BUSY) => mounted += 1,
                Err(e) if !nofail => errors.push(format!("fstab: swapon {spec}: {e}")),
                Err(_) => {}
            }
            continue;
        }
        if entry.target == "/" {
            saw_root = true;
            let opt_data = if data.is_empty() { None } else { Some(data.as_bytes()) };
            match sys::mount(Some(spec.as_bytes()), b"/", Some(entry.fstype.as_bytes()), flags | sys::MS_REMOUNT, opt_data) {
                Ok(()) => mounted += 1,
                Err(e) => {
                    // Fallback: simple remount without filesystem-specific data.
                    if sys::mount(None, b"/", None, flags | sys::MS_REMOUNT, None).is_ok() {
                        mounted += 1;
                    } else if !nofail {
                        errors.push(format!("fstab: remount /: {e}"));
                    }
                }
            }
            continue;
        }
        if is_mounted_dir(entry.target.as_bytes()) {
            continue;
        }
        let _ = sys::mkdirs(entry.target.as_bytes(), 0o755);
        let fs = if flags & sys::MS_BIND != 0 { None } else { Some(entry.fstype.as_bytes()) };
        let opt_data = if data.is_empty() { None } else { Some(data.as_bytes()) };
        match sys::mount(Some(spec.as_bytes()), entry.target.as_bytes(), fs, flags, opt_data) {
            Ok(()) | Err(Errno::BUSY) => mounted += 1,
            Err(e) if !nofail => errors.push(format!("fstab: mount {}: {e}", entry.target)),
            Err(_) => {}
        }
    }
    if !saw_root {
        let _ = sys::mount(None, b"/", None, sys::MS_REMOUNT, None);
    }
    Ok((mounted, errors))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trim_keeps_the_last_character() {
        assert_eq!(trim(b"graninit-test\n"), b"graninit-test");
        assert_eq!(trim(b"  1  \r\n"), b"1");
        assert_eq!(trim(b"\n\n"), b"");
        assert_eq!(trim(b"x"), b"x");
    }

    #[test]
    fn sysctl_parsing() {
        // Writes land in a scratch directory, never in the live /proc/sys.
        let root = std::env::temp_dir().join(format!("graninit-sysctl-{}", std::process::id()));
        let root = root.to_str().unwrap().to_string();
        let _ = std::fs::remove_dir_all(&root);
        let mut errors = Vec::new();
        let (ok, failed) = apply_sysctl_into(
            b"# comment\n\nkernel.domainname = \"graninit\"   # trailing\nnet/ipv4/ip_forward=1\nbroken line\n",
            &root,
            &mut errors,
        );
        assert_eq!((ok, failed), (2, 0));
        let read = |p: &str| sys::read_file(format!("{root}{p}").as_bytes(), 256).unwrap();
        assert_eq!(read("/proc/sys/kernel/domainname"), b"graninit\n");
        assert_eq!(read("/proc/sys/net/ipv4/ip_forward"), b"1\n");
        assert_eq!(errors, vec!["sysctl: not key = value: broken line"]);
        let _ = std::fs::remove_dir_all(&root);
        assert_eq!(strip_comment("a = 1 # x"), "a = 1 ");
        assert_eq!(strip_comment("a = \"x # y\" # z"), "a = \"x # y\" ");
        assert_eq!(strip_comment("a = 1"), "a = 1");
    }

    #[test]
    fn resolves_users() {
        let passwd = sys::read_file(b"/etc/passwd", 4 << 20).unwrap();
        let Some(root) = passwd.split(|&b| b == b'\n').find(|l| l.starts_with(b"root:")) else { return };
        let uid: u32 = core::str::from_utf8(root.split(|&b| b == b':').nth(2).unwrap()).unwrap().trim().parse().unwrap();
        assert!(uid < 1000, "root uid {uid}");
        let (u, g, _) = resolve_user("root", None).unwrap();
        assert_eq!(u, 0);
        assert!(g < 1000);
        assert!(resolve_user("no-such-user-graninit", None).unwrap_err().contains("not found"));
        assert!(resolve_user("bad:name", None).is_err());
    }

    #[test]
    fn loopback_is_up() {
        // Reading the flags always works; setting them needs CAP_NET_ADMIN, so
        // without root the call is allowed to be refused (the host's `lo` is
        // already up either way).
        assert!(matches!(link_up(b"lo"), Ok(()) | Err(Errno::PERM)));
        assert_eq!(link_up(b"does-not-exist0").unwrap_err(), Errno(19) /* ENODEV */);
        assert_eq!(link_up(b"").unwrap_err(), Errno::INVAL);
    }

    #[test]
    fn fstab_parsing_and_options() {
        assert_eq!(parse_fstab_line("# comment"), None);
        assert_eq!(parse_fstab_line("   "), None);
        let e = parse_fstab_line("UUID=abcd-1234 /home ext4 defaults,noatime,errors=remount-ro 0 2").unwrap();
        assert_eq!(e.spec, "UUID=abcd-1234");
        assert_eq!(e.target, "/home");
        assert_eq!(e.fstype, "ext4");
        assert_eq!(resolve_mount_spec(&e.spec), "/dev/disk/by-uuid/abcd-1234");
        let (flags, data, skip) = parse_mount_opts(&e.opts);
        assert!(!skip);
        assert_eq!(flags, sys::MS_NOATIME);
        assert_eq!(data, "errors=remount-ro");

        let (flags2, data2, skip2) = parse_mount_opts("ro,nosuid,nodev,noauto,uid=1000");
        assert!(skip2);
        assert_eq!(flags2, sys::MS_RDONLY | sys::MS_NOSUID | sys::MS_NODEV);
        assert_eq!(data2, "uid=1000");
    }

    #[test]
    fn env_file_parsing() {
        let mut out = Vec::new();
        parse_env_bytes(
            b"# comment\nFOO=bar\nexport BAZ=\"hello world\"\nQUOTED='single'\nFOO=override\nbad line\n",
            &mut out,
        );
        assert_eq!(
            out,
            vec![
                ("FOO".to_string(), "override".to_string()),
                ("BAZ".to_string(), "hello world".to_string()),
                ("QUOTED".to_string(), "single".to_string()),
            ]
        );
    }
}

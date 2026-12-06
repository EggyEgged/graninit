//! Work PID 1 does itself instead of spawning a process.
//!
//! Setting the hostname, applying sysctl settings and bringing `lo` up are a
//! handful of syscalls each; running `/usr/bin/hostname`, `sysctl --system`
//! and `ip link` for them costs more than everything else in boot put
//! together. Units with `builtin = ...` run these inline.
//!
//! Everything here reads the files every distribution uses (`/etc/fstab`,
//! `/etc/hostname`, `sysctl.d(5)`, `modules-load.d(5)`, `vconsole.conf(5)`)
//! and falls back to the older per-distribution spellings where they differ.
//! Two jobs genuinely need a program: loading kernel modules (`modprobe`) and
//! the console keymap and font (`loadkeys`, `setfont`). For those this module
//! only works out the command line; the manager runs it in the background so
//! that it never holds up the rest of boot.

use alloc::string::{String, ToString};
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU32, Ordering};

use crate::sys::{self, Errno, RawFd, Res};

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

/// The hostname configured in `file` (its first non-comment line), or in
/// OpenRC's `/etc/conf.d/hostname` (`hostname="..."`, Gentoo and Alpine) when
/// `file` does not exist. `Ok(None)`: neither exists.
pub fn configured_hostname(file: &[u8], conf_d: &[u8]) -> Res<Option<Vec<u8>>> {
    match sys::read_file(file, 4096) {
        Ok(data) => {
            let line = data.split(|&b| b == b'\n').map(trim).find(|l| !l.is_empty() && l[0] != b'#').unwrap_or(b"");
            if line.is_empty() {
                return Err(Errno::INVAL);
            }
            Ok(Some(line.to_vec()))
        }
        Err(Errno::NOENT) => match sys::read_file(conf_d, 4096) {
            Ok(data) => {
                let mut vars = Vec::new();
                parse_env_bytes(&data, &mut vars);
                Ok(vars.into_iter().find(|(k, v)| k == "hostname" && !v.is_empty()).map(|(_, v)| v.into_bytes()))
            }
            Err(Errno::NOENT) => Ok(None),
            Err(e) => Err(e),
        },
        Err(e) => Err(e),
    }
}

/// Sets the kernel hostname from `file` (see [`configured_hostname`]). With
/// no hostname configured anywhere the kernel's own name is kept.
pub fn hostname(file: &[u8]) -> Res<()> {
    match configured_hostname(file, b"/etc/conf.d/hostname")? {
        Some(name) => sys::sethostname(&name),
        None => Ok(()),
    }
}

/// Brings a network interface up (`ip link set dev X up`) with one
/// rtnetlink request; kernels built without netlink sockets get the older
/// `SIOCSIFFLAGS` ioctl instead.
pub fn link_up(dev: &[u8]) -> Res<()> {
    if dev.is_empty() || dev.len() >= sys::IFNAMSIZ || dev.contains(&0) {
        return Err(Errno::INVAL);
    }
    match link_up_netlink(dev) {
        // EAFNOSUPPORT / EPROTONOSUPPORT: no rtnetlink in this kernel.
        Err(Errno(97)) | Err(Errno(93)) => link_up_ioctl(dev),
        r => r,
    }
}

/// Builds the `RTM_SETLINK` request that sets `IFF_UP` on the interface
/// named `dev` (`ifi_index` 0: the kernel looks the name up). Returns the
/// message length.
pub fn link_up_message(dev: &[u8], msg: &mut [u8; 64]) -> usize {
    let attr_len = 4 + dev.len() + 1;
    let total = sys::SIZEOF_NLMSGHDR + sys::SIZEOF_IFINFOMSG + ((attr_len + 3) & !3);
    *msg = [0; 64];
    // struct nlmsghdr
    msg[0..4].copy_from_slice(&(total as u32).to_ne_bytes());
    msg[4..6].copy_from_slice(&sys::RTM_SETLINK.to_ne_bytes());
    msg[6..8].copy_from_slice(&(sys::NLM_F_REQUEST | sys::NLM_F_ACK).to_ne_bytes());
    msg[8..12].copy_from_slice(&1u32.to_ne_bytes());
    // struct ifinfomsg: family AF_UNSPEC, type 0, index 0, flags, change
    let ifi = sys::SIZEOF_NLMSGHDR;
    msg[ifi] = sys::AF_UNSPEC as u8;
    msg[ifi + 8..ifi + 12].copy_from_slice(&(sys::IFF_UP as u32).to_ne_bytes());
    msg[ifi + 12..ifi + 16].copy_from_slice(&(sys::IFF_UP as u32).to_ne_bytes());
    // struct rtattr IFLA_IFNAME + NUL-terminated name
    let rta = ifi + sys::SIZEOF_IFINFOMSG;
    msg[rta..rta + 2].copy_from_slice(&(attr_len as u16).to_ne_bytes());
    msg[rta + 2..rta + 4].copy_from_slice(&sys::IFLA_IFNAME.to_ne_bytes());
    msg[rta + 4..rta + 4 + dev.len()].copy_from_slice(dev);
    total
}

fn link_up_netlink(dev: &[u8]) -> Res<()> {
    let fd = sys::socket_raw(sys::AF_NETLINK, sys::SOCK_RAW)?;
    let mut msg = [0u8; 64];
    let len = link_up_message(dev, &mut msg);
    let r = (|| {
        // The kernel queues the acknowledgement before sendto() returns; the
        // timeout only guards against a kernel that never answers.
        sys::set_recv_timeout(fd, 1000)?;
        sys::send(fd, &msg[..len])?;
        let mut reply = [0u8; 256];
        let n = sys::recv(fd, &mut reply)?;
        if n < sys::SIZEOF_NLMSGHDR + 4 {
            return Err(Errno::IO);
        }
        let ty = u16::from_ne_bytes([reply[4], reply[5]]);
        if ty != sys::NLMSG_ERROR {
            return Err(Errno::IO);
        }
        // struct nlmsgerr: int error (negative errno, 0 for the ACK).
        let at = sys::SIZEOF_NLMSGHDR;
        let err = i32::from_ne_bytes([reply[at], reply[at + 1], reply[at + 2], reply[at + 3]]);
        if err == 0 { Ok(()) } else { Err(Errno(-err)) }
    })();
    sys::close_quiet(fd);
    r
}

fn link_up_ioctl(dev: &[u8]) -> Res<()> {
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

/// One sysctl.d(5) setting. `value` is `None` for a `-key` line without
/// `=`, which excludes that key from glob assignments.
struct SysctlOpt {
    /// `/`-separated path below /proc/sys.
    key: String,
    value: Option<String>,
    ignore_failure: bool,
}

/// Adds the settings of one file. A key set again replaces the earlier
/// setting, as systemd-sysctl does across all its files.
fn parse_sysctl(text: &[u8], opts: &mut Vec<SysctlOpt>, errors: &mut Vec<String>) {
    for raw in text.split(|&b| b == b'\n') {
        let Ok(line) = core::str::from_utf8(raw) else { continue };
        let line = strip_comment(line).trim();
        if line.is_empty() {
            continue;
        }
        let (key, value) = match line.split_once('=') {
            Some((k, v)) => (k.trim(), Some(v.trim().trim_matches('"').trim_matches('\'').to_string())),
            None => (line, None),
        };
        // sysctl.d(5): a leading '-' means a failure to set it is not an
        // error; without a value, the key is only excluded from globs.
        let (ignore_failure, key) = match key.strip_prefix('-') {
            Some(k) => (true, k.trim()),
            None => (false, key),
        };
        if value.is_none() && !ignore_failure {
            errors.push(format!("sysctl: not key = value: {line}"));
            continue;
        }
        let key: String = key.chars().map(|c| if c == '.' { '/' } else { c }).collect();
        if key.is_empty() || key.split('/').any(|c| c.is_empty() || c == "..") {
            if !ignore_failure {
                errors.push(format!("sysctl: bad key: {line}"));
            }
            continue;
        }
        opts.retain(|o| o.key != key);
        opts.push(SysctlOpt { key, value, ignore_failure });
    }
}

fn is_glob(s: &str) -> bool {
    s.contains(['*', '?'])
}

/// `fnmatch` for one path component, with `*` and `?`.
pub(crate) fn glob_match(pat: &[u8], name: &[u8]) -> bool {
    match pat.split_first() {
        None => name.is_empty(),
        Some((b'*', rest)) => (0..=name.len()).any(|i| glob_match(rest, &name[i..])),
        Some((b'?', rest)) => !name.is_empty() && glob_match(rest, &name[1..]),
        Some((c, rest)) => name.first() == Some(c) && glob_match(rest, &name[1..]),
    }
}

/// Keys below `{root}/proc/sys` matching a `/`-separated glob.
fn expand_sysctl_glob(root: &str, key: &str) -> Vec<String> {
    let mut found = vec![String::new()];
    for comp in key.split('/') {
        let mut next = Vec::new();
        for prefix in &found {
            if !is_glob(comp) {
                next.push(if prefix.is_empty() { comp.to_string() } else { format!("{prefix}/{comp}") });
                continue;
            }
            let dir = format!("{root}/proc/sys/{prefix}");
            let _ = sys::read_dir_each(dir.as_bytes(), |name, _| {
                if name != b"." && name != b".." && glob_match(comp.as_bytes(), name) {
                    if let Ok(n) = core::str::from_utf8(name) {
                        next.push(if prefix.is_empty() { n.to_string() } else { format!("{prefix}/{n}") });
                    }
                }
                true
            });
        }
        found = next;
    }
    found.sort();
    found.retain(|k| sys::lstat(format!("{root}/proc/sys/{k}").as_bytes()).is_ok());
    found
}

fn write_sysctl(root: &str, key: &str, value: &str) -> Res<()> {
    let path = format!("{root}/proc/sys/{key}");
    let mut buf = Vec::with_capacity(value.len() + 1);
    buf.extend_from_slice(value.as_bytes());
    buf.push(b'\n');
    if root.is_empty() {
        // Live /proc/sys: the file exists or the key is unknown.
        sys::write_attr(path.as_bytes(), &buf)
    } else {
        let _ = sys::mkdirs(path[..path.rfind('/').unwrap()].as_bytes(), 0o755);
        sys::write_file(path.as_bytes(), &buf, 0o644)
    }
}

/// Applies merged settings. A glob sets every matching key that has no
/// setting (or exclusion) of its own, whatever the order. Returns (applied, failed).
fn apply_sysctl_opts(opts: &[SysctlOpt], root: &str, errors: &mut Vec<String>) -> (usize, usize) {
    let (mut ok, mut failed) = (0, 0);
    let explicit = |k: &str| opts.iter().any(|o| o.key == k && !is_glob(&o.key));
    for o in opts {
        let Some(value) = o.value.as_deref() else { continue };
        let keys = if is_glob(&o.key) {
            expand_sysctl_glob(root, &o.key).into_iter().filter(|k| !explicit(k)).collect()
        } else {
            vec![o.key.clone()]
        };
        for key in keys {
            match write_sysctl(root, &key, value) {
                Ok(()) => ok += 1,
                Err(_) if o.ignore_failure => {}
                Err(e) => {
                    failed += 1;
                    errors.push(format!("sysctl: {}: {e}", key.replace('/', ".")));
                }
            }
        }
    }
    (ok, failed)
}

/// Applies `key = value` lines of a sysctl file. Returns (applied, failed).
///
/// `root` is normally empty; tests point it at a scratch directory.
pub fn apply_sysctl_into(text: &[u8], root: &str, errors: &mut Vec<String>) -> (usize, usize) {
    let mut opts = Vec::new();
    parse_sysctl(text, &mut opts, errors);
    apply_sysctl_opts(&opts, root, errors)
}

/// Unit action for `builtin = "sysctl"`: every `*.conf` in the standard
/// directories, then `/etc/sysctl.conf`.
pub fn apply_sysctl(text: &[u8], errors: &mut Vec<String>) -> (usize, usize) {
    apply_sysctl_into(text, "", errors)
}

/// `*.conf` files of a `*.d` configuration family in their standard order:
/// a file in an earlier directory overrides one with the same name in a
/// later directory, and the survivors are sorted by file name. Missing
/// directories cost one failed `open()` each.
pub fn conf_d_files(root: &str, dirs: &[&str]) -> Vec<String> {
    let mut seen: Vec<(String, String)> = Vec::new();
    for d in dirs {
        let full = format!("{root}{d}");
        let _ = sys::read_dir_each(full.as_bytes(), |name, _| {
            if name.ends_with(b".conf") && !seen.iter().any(|(base, _)| base.as_bytes() == name) {
                if let Ok(n) = core::str::from_utf8(name) {
                    seen.push((n.to_string(), format!("{full}/{n}")));
                }
            }
            true
        });
    }
    sort_pairs(&mut seen);
    seen.into_iter().map(|(_, path)| path).collect()
}

/// Sorts `(name, path)` pairs by name. These are lists of configuration
/// files, a handful long: an insertion sort is plenty, and compiles to a few
/// hundred bytes where the generic stable sort takes kilobytes of PID 1's
/// code.
#[inline(never)]
pub fn sort_pairs(v: &mut [(String, String)]) {
    for i in 1..v.len() {
        let mut j = i;
        while j > 0 && v[j - 1].0 > v[j].0 {
            v.swap(j - 1, j);
            j -= 1;
        }
    }
}

/// sysctl.d(5) directories, highest precedence first (`/lib` for split-usr).
pub const SYSCTL_DIRS: [&str; 5] = ["/etc/sysctl.d", "/run/sysctl.d", "/usr/local/lib/sysctl.d", "/usr/lib/sysctl.d", "/lib/sysctl.d"];

/// Applies every sysctl.d file and `/etc/sysctl.conf` under `root` by
/// writing `<root>/proc/sys/...` directly. Returns (applied, problems).
pub fn sysctl_all_in(root: &str) -> (usize, Vec<String>) {
    let mut files = conf_d_files(root, &SYSCTL_DIRS);
    files.push(format!("{root}/etc/sysctl.conf"));
    let mut errors = Vec::new();
    let mut opts = Vec::new();
    for file in files {
        match sys::read_file(file.as_bytes(), 4 << 20) {
            Ok(text) => parse_sysctl(&text, &mut opts, &mut errors),
            Err(sys::Errno::NOENT) => {}
            Err(e) => errors.push(format!("{file}: {e}")),
        }
    }
    let (ok, _) = apply_sysctl_opts(&opts, root, &mut errors);
    (ok, errors)
}

pub fn sysctl_all() -> Res<(usize, Vec<String>)> {
    Ok(sysctl_all_in(""))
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
    /// Sixth field: `fsck` pass. 0 (also when the field is missing) means
    /// "never check", which is what CoW filesystems and GRANFS use.
    pub passno: u32,
}

/// Undoes fstab(5)'s octal escapes (`\040` for a space in a path).
fn unescape_fstab(field: &str) -> String {
    let b = field.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        let octal = i + 3 < b.len() && b[i + 1..i + 4].iter().all(|c| (b'0'..=b'7').contains(c));
        let value = if octal { (b[i + 1] - b'0') as u16 * 64 + (b[i + 2] - b'0') as u16 * 8 + (b[i + 3] - b'0') as u16 } else { 256 };
        if b[i] == b'\\' && value < 256 {
            out.push(value as u8);
            i += 4;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    String::from_utf8(out).unwrap_or_else(|_| field.to_string())
}

/// Parses one non-comment line of `/etc/fstab`.
pub fn parse_fstab_line(line: &str) -> Option<FstabEntry> {
    let line = line.split('#').next()?.trim();
    if line.is_empty() {
        return None;
    }
    let mut it = line.split_ascii_whitespace();
    let spec = unescape_fstab(it.next()?);
    let target = unescape_fstab(it.next()?);
    let fstype = it.next()?.to_string();
    let opts = it.next().unwrap_or("defaults").to_string();
    let _freq = it.next();
    let passno = it.next().and_then(|p| p.parse().ok()).unwrap_or(0);
    Some(FstabEntry { spec, target, fstype, opts, passno })
}

/// A file-system or partition label as udev spells it in `/dev/disk/by-label`
/// and `by-partlabel` (util-linux's `blkid_encode_string`): letters, digits
/// and `#+-.:=@_` stay, so do bytes of a multi-byte character, anything else
/// (a space, a `/`) becomes `\xHH`.
pub fn udev_escape(label: &str) -> String {
    let mut out = String::with_capacity(label.len());
    for c in label.chars() {
        if c.is_ascii_alphanumeric() || "#+-.:=@_".contains(c) || !c.is_ascii() {
            out.push(c);
        } else {
            out.push_str(&format!("\\x{:02x}", c as u32));
        }
    }
    out
}

/// Resolves `UUID=...`, `LABEL=...`, `PARTUUID=...`, `PARTLABEL=...` to their
/// `/dev/disk/by-*` symlink path.
pub fn resolve_mount_spec(spec: &str) -> String {
    if let Some(v) = spec.strip_prefix("UUID=") {
        format!("/dev/disk/by-uuid/{}", v.trim_matches('"'))
    } else if let Some(v) = spec.strip_prefix("LABEL=") {
        format!("/dev/disk/by-label/{}", udev_escape(v.trim_matches('"')))
    } else if let Some(v) = spec.strip_prefix("PARTUUID=") {
        format!("/dev/disk/by-partuuid/{}", v.trim_matches('"'))
    } else if let Some(v) = spec.strip_prefix("PARTLABEL=") {
        format!("/dev/disk/by-partlabel/{}", udev_escape(v.trim_matches('"')))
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
            "defaults" | "auto" | "nofail" | "user" | "nouser" | "users" => {}
            "rw" => flags &= !sys::MS_RDONLY,
            "suid" => flags &= !sys::MS_NOSUID,
            "dev" => flags &= !sys::MS_NODEV,
            "exec" => flags &= !sys::MS_NOEXEC,
            "async" => flags &= !sys::MS_SYNCHRONOUS,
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
            "bind" | "rbind" => flags |= sys::MS_BIND,
            // userspace-only options that mount(2) would reject
            o if o.starts_with("x-") || o.starts_with("comment=") || o.starts_with("X-mount.") => {}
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

/// Strips options that `MS_REMOUNT` rejects (Btrfs subvolume/device
/// selectors and systemd/userspace hints) while keeping remountable options
/// such as `compress=zstd:1`.
pub fn remount_data(fstype: &str, data: &str) -> String {
    let is_btrfs = fstype.eq_ignore_ascii_case("btrfs");
    let mut out = String::new();
    for opt in data.split(',').map(str::trim).filter(|s| !s.is_empty()) {
        if matches!(opt, "defaults" | "nofail" | "_netdev")
            || opt.starts_with("x-systemd.")
            || opt.starts_with("x-")
            || opt.starts_with("comment=")
            || opt.starts_with("X-mount.")
        {
            continue;
        }
        if is_btrfs && (opt.starts_with("subvol=") || opt.starts_with("subvolid=") || opt.starts_with("device=")) {
            continue;
        }
        if !out.is_empty() {
            out.push(',');
        }
        out.push_str(opt);
    }
    out
}

/// Parses `x-systemd.device-timeout=<dur>` from fstab mount options, in seconds.
pub fn parse_device_timeout(opts: &str) -> Option<u64> {
    for opt in opts.split(',').map(str::trim) {
        let Some(raw) = opt.strip_prefix("x-systemd.device-timeout=") else {
            continue;
        };
        let secs = if let Some(v) = raw.strip_suffix("ms") {
            let ms = v.parse::<u64>().ok()?;
            if ms == 0 { 0 } else { ms.div_ceil(1000) }
        } else if let Some(v) = raw.strip_suffix("min").or_else(|| raw.strip_suffix('m')) {
            v.parse::<u64>().ok()?.saturating_mul(60)
        } else {
            let v = raw.strip_suffix('s').unwrap_or(raw);
            v.parse::<u64>().ok()?
        };
        return Some(secs.min(600));
    }
    None
}

/// One filesystem `builtin = "fstab"` mounts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MountJob {
    /// Device path (`UUID=` etc. resolved to `/dev/disk/by-*`).
    pub spec: String,
    pub target: String,
    pub fstype: String,
    pub flags: usize,
    pub data: String,
    pub nofail: bool,
    pub passno: u32,
    /// Mounts of the same level do not nest inside each other and are
    /// mounted in parallel; level N+1 waits for level N.
    pub level: u32,
    /// Optional `x-systemd.device-timeout=` in seconds.
    pub device_timeout_s: Option<u64>,
}

impl MountJob {
    /// Whether the entry asks for an `fsck` before it is mounted: a non-zero
    /// pass on something that is a device or image (not a bind mount or a
    /// virtual filesystem).
    pub fn wants_fsck(&self) -> bool {
        self.passno > 0 && self.spec.starts_with('/') && self.flags & sys::MS_BIND == 0
    }
}

/// What `/etc/fstab` asks for, worked out without touching the system.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct FstabPlan {
    /// The `/` entry: remounted (read-write unless it says `ro`).
    pub root: Option<MountJob>,
    pub mounts: Vec<MountJob>,
    /// (device or file, nofail)
    pub swaps: Vec<(String, bool)>,
}

/// `outer` is `inner` or one of its parent directories.
fn path_contains(outer: &str, inner: &str) -> bool {
    let outer = outer.trim_end_matches('/');
    outer.is_empty() || inner == outer || (inner.starts_with(outer) && inner.as_bytes().get(outer.len()) == Some(&b'/'))
}

pub fn plan_fstab(text: &str) -> FstabPlan {
    let mut plan = FstabPlan::default();
    for line in text.lines() {
        let Some(entry) = parse_fstab_line(line) else { continue };
        let (flags, data, skip) = parse_mount_opts(&entry.opts);
        let nofail = entry.opts.split(',').any(|o| o.trim() == "nofail");
        let device_timeout_s = parse_device_timeout(&entry.opts);
        if skip || NET_FS.contains(&entry.fstype.as_str()) || entry.fstype.starts_with("fuse") {
            continue;
        }
        let spec = resolve_mount_spec(&entry.spec);
        if entry.fstype == "swap" {
            plan.swaps.push((spec, nofail));
            continue;
        }
        let target = match entry.target.trim_end_matches('/') {
            "" => "/".to_string(),
            t => t.to_string(),
        };
        let job = MountJob { spec, target, fstype: entry.fstype, flags, data, nofail, passno: entry.passno, level: 0, device_timeout_s };
        if job.target == "/" {
            plan.root = Some(job);
        } else if job.target.starts_with('/') {
            plan.mounts.push(job);
        }
    }
    // A mount waits for every mount that contains its target (`/home` before
    // `/home/user/data`) or, for a bind mount, its source; a repeated target
    // stacks in file order. Levels only grow, so this settles within n rounds
    // (a bind mount of its own subtree cannot loop forever).
    let n = plan.mounts.len();
    let waits_for = |a: &MountJob, b: &MountJob, a_first: bool| {
        (path_contains(&a.target, &b.target) && (a.target != b.target || a_first))
            || (b.flags & sys::MS_BIND != 0 && a.target != b.target && path_contains(&a.target, &b.spec))
    };
    for _ in 0..n {
        let mut changed = false;
        for i in 0..n {
            let mut level = plan.mounts[i].level;
            for j in 0..n {
                if j != i && waits_for(&plan.mounts[j], &plan.mounts[i], j < i) {
                    level = level.max(plan.mounts[j].level + 1);
                }
            }
            if level != plan.mounts[i].level && level < n as u32 {
                plan.mounts[i].level = level;
                changed = true;
            }
        }
        if !changed {
            break;
        }
    }
    plan
}

pub(crate) fn is_mounted_dir(target: &[u8]) -> bool {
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

// ------------------------------------------------- parallel mount workers

/// Work that runs in a `CLONE_VM` child: it shares PID 1's memory, so it
/// must not allocate (syscall wrappers that only use the stack are fine).
pub type ParallelOp<T> = fn(&T) -> Res<()>;

struct WorkerSlot<T: 'static> {
    ctid: AtomicU32,
    /// 0: success, otherwise the errno.
    result: AtomicU32,
    job: *const T,
    op: ParallelOp<T>,
}

unsafe extern "C" fn worker_entry<T: 'static>(ctx: *mut core::ffi::c_void) -> ! {
    let slot = unsafe { &*(ctx as *const WorkerSlot<T>) };
    let code = match (slot.op)(unsafe { &*slot.job }) {
        Ok(()) => 0,
        Err(e) => e.0.max(1) as u32,
    };
    slot.result.store(code, Ordering::Release);
    sys::exit_group(0)
}

const WORKERS: usize = 16;
/// `sys::mount` keeps up to four NUL-terminated copies of its arguments on
/// the stack (4 KiB each for long ones).
const WORKER_STACK: usize = 32 << 10;

/// How long a mount worker may take. A mount stuck in the kernel (a dead
/// device) would otherwise hold up PID 1, and so the boot, for good; this is
/// systemd's default mount timeout.
pub const WORKER_TIMEOUT_NS: u64 = 90_000_000_000;

/// Runs `op` on every job, up to 16 at a time, each in its own `CLONE_VM`
/// child (no page-table copy, so starting one costs microseconds). Results
/// are in job order. A single job runs inline. A worker still busy after
/// `timeout_ns` is killed and its job reported as `ETIMEDOUT`.
pub fn run_parallel<T: 'static>(jobs: &[T], op: ParallelOp<T>) -> Vec<Res<()>> {
    run_parallel_within(jobs, op, WORKER_TIMEOUT_NS)
}

pub fn run_parallel_within<T: 'static>(jobs: &[T], op: ParallelOp<T>, timeout_ns: u64) -> Vec<Res<()>> {
    if jobs.len() <= 1 {
        return jobs.iter().map(op).collect();
    }
    let Ok(mut stacks) = crate::heap::MmapBuf::new(WORKERS * WORKER_STACK) else {
        return jobs.iter().map(op).collect();
    };
    let mut results = Vec::with_capacity(jobs.len());
    for chunk in jobs.chunks(WORKERS) {
        let slots: Vec<WorkerSlot<T>> = chunk
            .iter()
            .map(|job| WorkerSlot { ctid: AtomicU32::new(1), result: AtomicU32::new(0), job: job as *const T, op })
            .collect();
        let mut pids = [0i32; WORKERS];
        for (k, slot) in slots.iter().enumerate() {
            let top = unsafe { stacks.as_mut_ptr().add((k + 1) * WORKER_STACK) };
            let ctx = slot as *const WorkerSlot<T> as *mut core::ffi::c_void;
            pids[k] = match unsafe { sys::clone_vm_async(top, worker_entry::<T>, ctx, slot.ctid.as_ptr()) } {
                Ok(pid) => pid,
                Err(_) => {
                    // No process to spare: do it ourselves.
                    let r = op(unsafe { &*slot.job });
                    slot.result.store(r.err().map_or(0, |e| e.0.max(1) as u32), Ordering::Release);
                    slot.ctid.store(0, Ordering::Release);
                    0
                }
            };
        }
        let deadline = crate::time::now_ns().saturating_add(timeout_ns);
        let mut stuck = false;
        for (k, slot) in slots.iter().enumerate() {
            if pids[k] != 0 {
                if !crate::exec::wait_released(&slot.ctid, deadline) {
                    let _ = sys::kill(pids[k], sys::SIGKILL);
                    stuck = true;
                    results.push(Err(Errno::TIMEDOUT));
                    continue;
                }
                let _ = sys::wait_pid(pids[k]);
            }
            results.push(match slot.result.load(Ordering::Acquire) {
                0 => Ok(()),
                e => Err(Errno(e as i32)),
            });
        }
        if stuck {
            // A killed worker may still be inside the kernel, using its stack;
            // when it finally exits the kernel clears its ctid in `slots`.
            // Neither may ever be reused: give both up, and the remaining
            // chunks fresh stacks (the stuck worker is reaped as an orphan).
            core::mem::forget(slots);
            let Ok(fresh) = crate::heap::MmapBuf::new(WORKERS * WORKER_STACK) else {
                core::mem::forget(stacks);
                for job in &jobs[results.len()..] {
                    results.push(op(job));
                }
                return results;
            };
            core::mem::forget(core::mem::replace(&mut stacks, fresh));
        }
    }
    results
}

pub(crate) fn mount_job(job: &MountJob) -> Res<()> {
    let fs = if job.flags & sys::MS_BIND != 0 { None } else { Some(job.fstype.as_bytes()) };
    let data = if job.data.is_empty() { None } else { Some(job.data.as_bytes()) };
    match sys::mount(Some(job.spec.as_bytes()), job.target.as_bytes(), fs, job.flags, data) {
        Ok(()) | Err(Errno::BUSY) => Ok(()),
        Err(e) => Err(e),
    }
}

// -------------------------------------------------------------------- fsck

/// Where `fsck` writes its progress (the console) and reads from.
#[derive(Clone, Copy)]
pub struct FsckIo {
    pub stdin: RawFd,
    pub out: RawFd,
}

/// What an fsck(8) exit status means for mounting.
#[derive(Debug, PartialEq, Eq)]
pub enum FsckOutcome {
    Clean,
    /// Errors were corrected; bit 1 also asks for a reboot.
    Fixed { reboot: bool },
    /// Uncorrected errors (4), operational error (8), ...: do not mount.
    Failed(i32),
}

pub fn fsck_outcome(wait_status: i32) -> FsckOutcome {
    if wait_status & 0x7f != 0 {
        return FsckOutcome::Failed(128 + (wait_status & 0x7f));
    }
    match wait_status >> 8 {
        0 => FsckOutcome::Clean,
        c if c & !3 == 0 => FsckOutcome::Fixed { reboot: c & 2 != 0 },
        c => FsckOutcome::Failed(c),
    }
}

/// Checks the given devices in parallel (`fsck -a DEV` each) and returns one
/// outcome per device. PID 1 does wait here: a filesystem must not be
/// mounted before its check is over. Callers only get here for entries with
/// a non-zero pass that are not mounted yet.
pub(crate) fn run_fsck(fsck: &str, devices: &[&str], io: FsckIo) -> Vec<FsckOutcome> {
    let env = [("PATH".to_string(), crate::manager::DEFAULT_PATH.to_string())];
    let fds = [(io.stdin, 0), (io.out, 1), (io.out, 2)];
    let mut pids = Vec::with_capacity(devices.len());
    for dev in devices {
        let argv = [fsck.to_string(), "-a".to_string(), dev.to_string()];
        let pid = crate::exec::ExecSetup::new(&argv, &env).ok().and_then(|s| s.spawn(&fds, None, true).ok());
        pids.push(pid);
    }
    pids.into_iter()
        .map(|pid| match pid.map(sys::wait_pid) {
            Some(Ok((_, status))) => fsck_outcome(status),
            _ => FsckOutcome::Failed(8),
        })
        .collect()
}

/// Unit action for `builtin = "fstab"`: checks (`fsck`) and remounts `/`
/// read-write (unless `ro`), checks and mounts local filesystems level by
/// level with each level in parallel, and activates swap.
///
/// `fsck` runs only for entries with a non-zero pass that are not mounted
/// yet, and for `/` only while it is still read-only. Entries with pass 0 —
/// the usual setting for btrfs, XFS, ZFS, GRANFS and other filesystems that
/// do not use an offline check — cost nothing beyond the mount.
pub fn mount_fstab(path: &[u8], io: FsckIo) -> Res<(usize, Vec<String>)> {
    mount_fstab_scoped(path, io, Scope::All, None)
}

/// Which part of `/etc/fstab` [`mount_fstab_scoped`] does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Scope {
    /// Everything: `/`, the other filesystems, swap.
    All,
    /// The `/` entry only: what has to happen before the device manager runs
    /// (`builtin = "fstab-root"`).
    RootOnly,
    /// Everything but `/` (`graninit mount-local`, once devices exist).
    LocalOnly,
}

/// Lets the caller point the planned jobs and swap areas at devices before
/// anything is checked or mounted (waiting for udev, reading superblocks).
pub type Resolver<'a> = &'a dyn Fn(&mut [MountJob], &mut [(String, bool)]);

fn should_skip_pre_udev_fsck(scope: Scope, spec: &str, root_ro: bool) -> bool {
    scope == Scope::RootOnly
        && root_ro
        && spec.starts_with('/')
        && matches!(sys::stat(spec.as_bytes()), Err(Errno::NOENT))
}

pub fn mount_fstab_scoped(path: &[u8], io: FsckIo, scope: Scope, resolve: Option<Resolver>) -> Res<(usize, Vec<String>)> {
    let text = match sys::read_file(path, 1 << 20) {
        Ok(t) => t,
        Err(sys::Errno::NOENT) => {
            // Even without /etc/fstab, ensure root is writable.
            if scope != Scope::LocalOnly {
                let _ = sys::mount(None, b"/", None, sys::MS_REMOUNT, None);
            }
            return Ok((0, Vec::new()));
        }
        Err(e) => return Err(e),
    };
    let s = core::str::from_utf8(&text).map_err(|_| Errno::INVAL)?;
    let mut plan = plan_fstab(s);
    // Opaque to the optimizer: `graninit mount-local` passes a closure that
    // lives in the client-only segment, which PID 1's copy must never call.
    let resolve = core::hint::black_box(resolve);
    let mut mounted = 0usize;
    let mut errors = Vec::new();
    let mut fsck_path: Option<Option<String>> = None;
    let mut find_fsck = |errors: &mut Vec<String>| -> Option<String> {
        fsck_path
            .get_or_insert_with(|| {
                let p = crate::paths::find("", &["fsck"]);
                if p.is_none() {
                    errors.push("fstab: no fsck program found; mounting without checking".to_string());
                }
                p
            })
            .clone()
    };

    // `/` first: everything else is mounted below it.
    let mut root_ok = true;
    if scope == Scope::LocalOnly {
        // Not ours: `fstab-root` did it.
    } else if let Some(root) = &plan.root {
        let read_only = sys::fs_flags(b"/").map_or(false, |f| f & sys::ST_RDONLY != 0);
        if root.wants_fsck() && read_only {
            if should_skip_pre_udev_fsck(scope, root.spec.as_str(), read_only) {
                errors.push(format!("fstab: {} missing before udev; skipping pre-udev fsck", root.spec));
            } else if let Some(fsck) = find_fsck(&mut errors) {
                match run_fsck(&fsck, &[root.spec.as_str()], io).pop() {
                    Some(FsckOutcome::Failed(code)) => {
                        root_ok = false;
                        errors.push(format!("fstab: fsck {} failed (exit {code}); / stays read-only", root.spec));
                    }
                    Some(FsckOutcome::Fixed { reboot: true }) => {
                        errors.push(format!("fstab: fsck repaired {}; a reboot is recommended", root.spec))
                    }
                    _ => {}
                }
            }
        }
        if root_ok {
            let rdata = remount_data(&root.fstype, &root.data);
            let opt_data = if rdata.is_empty() { None } else { Some(rdata.as_bytes()) };
            match sys::mount(Some(root.spec.as_bytes()), b"/", Some(root.fstype.as_bytes()), root.flags | sys::MS_REMOUNT, opt_data) {
                Ok(()) => mounted += 1,
                Err(e) => {
                    // Fallback: simple remount without filesystem-specific data so `/` never stays ro.
                    if sys::mount(None, b"/", None, root.flags | sys::MS_REMOUNT, None).is_ok() {
                        mounted += 1;
                        errors.push(format!("fstab: warning: remount / with options failed ({e}); fell back to NULL data"));
                    } else if !root.nofail {
                        errors.push(format!("fstab: remount /: {e}"));
                    }
                }
            }
        }
    } else {
        let _ = sys::mount(None, b"/", None, sys::MS_REMOUNT, None);
    }
    if scope == Scope::RootOnly {
        return Ok((mounted, errors));
    }
    if let Some(r) = resolve {
        r(&mut plan.mounts, &mut plan.swaps);
    }

    // What is already mounted (by the initramfs, or a previous run) is left
    // alone: no check, no mount.
    let pending: Vec<&MountJob> = plan.mounts.iter().filter(|m| !is_mounted_dir(m.target.as_bytes())).collect();

    // fsck by pass, each pass in parallel; a failed check skips the mount.
    let mut skip: Vec<&str> = Vec::new();
    let mut passes: Vec<u32> = pending.iter().filter(|m| m.wants_fsck()).map(|m| m.passno).collect();
    passes.sort_unstable();
    passes.dedup();
    if !passes.is_empty() {
        if let Some(fsck) = find_fsck(&mut errors) {
            for pass in passes {
                let devs: Vec<&MountJob> = pending.iter().copied().filter(|m| m.wants_fsck() && m.passno == pass).collect();
                let names: Vec<&str> = devs.iter().map(|m| m.spec.as_str()).collect();
                for (job, outcome) in devs.iter().zip(run_fsck(&fsck, &names, io)) {
                    match outcome {
                        FsckOutcome::Failed(code) => {
                            skip.push(job.target.as_str());
                            if !job.nofail {
                                errors.push(format!("fstab: fsck {} failed (exit {code}); not mounting {}", job.spec, job.target));
                            }
                        }
                        FsckOutcome::Fixed { reboot: true } => errors.push(format!("fstab: fsck repaired {}; a reboot is recommended", job.spec)),
                        _ => {}
                    }
                }
            }
        }
    }

    let levels = pending.iter().map(|m| m.level).max().map_or(0, |l| l + 1);
    for level in 0..levels {
        let jobs: Vec<MountJob> = pending
            .iter()
            .filter(|m| m.level == level && !skip.contains(&m.target.as_str()))
            .map(|m| (*m).clone())
            .collect();
        for job in &jobs {
            let _ = sys::mkdirs(job.target.as_bytes(), 0o755);
        }
        for (job, result) in jobs.iter().zip(run_parallel(&jobs, mount_job)) {
            match result {
                Ok(()) => mounted += 1,
                Err(e) if !job.nofail => errors.push(format!("fstab: mount {}: {e}", job.target)),
                Err(_) => {}
            }
        }
    }

    // Swap last: a swap file may live on a filesystem mounted above.
    for (spec, nofail) in &plan.swaps {
        match sys::swapon(spec.as_bytes(), 0) {
            Ok(()) | Err(Errno::BUSY) => mounted += 1,
            Err(e) if !nofail => errors.push(format!("fstab: swapon {spec}: {e}")),
            Err(_) => {}
        }
    }
    Ok((mounted, errors))
}

// ---------------------------------------------------------- kernel modules

/// modules-load.d(5) directories, highest precedence first.
pub const MODULES_LOAD_DIRS: [&str; 5] = [
    "/etc/modules-load.d",
    "/run/modules-load.d",
    "/usr/local/lib/modules-load.d",
    "/usr/lib/modules-load.d",
    "/lib/modules-load.d",
];

fn push_module_lines(text: &[u8], out: &mut Vec<String>) {
    for raw in text.split(|&b| b == b'\n') {
        let line = trim(raw);
        if line.is_empty() || line[0] == b'#' || line[0] == b';' {
            continue;
        }
        // `/etc/modules` allows "name args"; options belong in modprobe.d,
        // `modprobe -a` takes names only.
        let name = line.split(|b| b.is_ascii_whitespace()).next().unwrap_or(b"");
        if let Ok(name) = core::str::from_utf8(name) {
            if !name.is_empty() && !out.iter().any(|m| m == name) {
                out.push(name.to_string());
            }
        }
    }
}

/// Modules to load at boot: every `modules-load.d` file, then `/etc/modules`
/// (Debian, Devuan, Alpine). Empty when there is nothing to do, which costs
/// six failed `open()`s and no process.
pub fn modules_to_load(root: &str) -> Vec<String> {
    let mut mods = Vec::new();
    for file in conf_d_files(root, &MODULES_LOAD_DIRS) {
        if let Ok(text) = sys::read_file(file.as_bytes(), 1 << 20) {
            push_module_lines(&text, &mut mods);
        }
    }
    if let Ok(text) = sys::read_file(format!("{root}/etc/modules").as_bytes(), 1 << 20) {
        push_module_lines(&text, &mut mods);
    }
    mods
}

// ------------------------------------------------------- console settings

/// Console keymap and font, from `vconsole.conf(5)` or a distribution's
/// older equivalent.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Vconsole {
    pub keymap: Option<String>,
    pub keymap_toggle: Option<String>,
    pub font: Option<String>,
    pub font_map: Option<String>,
    pub font_unimap: Option<String>,
}

impl Vconsole {
    fn fill(&mut self, vars: &[(String, String)], names: [&str; 5]) {
        let get = |n: &str| vars.iter().rev().find(|(k, v)| k == n && !v.is_empty()).map(|(_, v)| v.clone());
        let slots = [&mut self.keymap, &mut self.keymap_toggle, &mut self.font, &mut self.font_map, &mut self.font_unimap];
        for (slot, name) in slots.into_iter().zip(names) {
            if slot.is_none() && !name.is_empty() {
                *slot = get(name);
            }
        }
    }
}

/// Reads `/etc/vconsole.conf`; without one, Void's `/etc/rc.conf` and
/// OpenRC's `/etc/conf.d/{keymaps,consolefont}`.
pub fn read_vconsole(root: &str) -> Vconsole {
    let mut v = Vconsole::default();
    let read = |rel: &str| {
        let mut vars = Vec::new();
        if let Ok(text) = sys::read_file(format!("{root}{rel}").as_bytes(), 64 << 10) {
            parse_env_bytes(&text, &mut vars);
        }
        vars
    };
    let vc = read("/etc/vconsole.conf");
    if !vc.is_empty() {
        v.fill(&vc, ["KEYMAP", "KEYMAP_TOGGLE", "FONT", "FONT_MAP", "FONT_UNIMAP"]);
        return v;
    }
    v.fill(&read("/etc/rc.conf"), ["KEYMAP", "", "FONT", "FONT_MAP", "FONT_UNIMAP"]);
    // OpenRC installs both conf.d files everywhere but applies them only
    // when the service is in a runlevel: Alpine ships consolefont="default8x16.psf.gz"
    // with the service off (and no such font installed).
    if openrc_enabled(root, "keymaps") {
        v.fill(&read("/etc/conf.d/keymaps"), ["keymap", "", "", "", ""]);
    }
    if openrc_enabled(root, "consolefont") {
        v.fill(&read("/etc/conf.d/consolefont"), ["", "", "consolefont", "consoletranslation", "unicodemap"]);
    }
    v
}

/// The OpenRC service is in one of the runlevels a boot goes through.
fn openrc_enabled(root: &str, service: &str) -> bool {
    ["sysinit", "boot", "default"].iter().any(|level| sys::lstat(format!("{root}/etc/runlevels/{level}/{service}").as_bytes()).is_ok())
}

/// The helper command a builtin needs right now, or `None` if there is
/// nothing to do (no modules listed, no keymap or font configured).
/// `program` is the helper's path.
pub fn helper_argv(builtin: &crate::config::Builtin, program: &str, root: &str) -> Option<Vec<String>> {
    use crate::config::Builtin;
    let mut argv = vec![program.to_string()];
    match builtin {
        Builtin::Modules => {
            let mods = modules_to_load(root);
            if mods.is_empty() {
                return None;
            }
            // One process for all of them; -b honours modprobe.d blacklists.
            argv.push("-a".to_string());
            argv.push("-b".to_string());
            argv.extend(mods);
        }
        Builtin::VconsoleKeymap => {
            let v = read_vconsole(root);
            argv.push("-q".to_string());
            argv.push("-u".to_string());
            argv.push(v.keymap?);
            argv.extend(v.keymap_toggle);
        }
        Builtin::VconsoleFont => {
            let v = read_vconsole(root);
            let font = v.font?;
            // Name the console: the helper has no controlling terminal, and
            // BusyBox setfont otherwise opens /dev/tty and fails ("can't open
            // '/dev/tty'", seen booting Alpine). kbd's setfont takes -C too.
            argv.push("-C".to_string());
            argv.push("/dev/tty1".to_string());
            if let Some(m) = v.font_map {
                argv.push("-m".to_string());
                argv.push(m);
            }
            if let Some(u) = v.font_unimap {
                argv.push("-u".to_string());
                argv.push(u);
            }
            argv.push(font);
        }
        _ => return None,
    }
    Some(argv)
}

#[cfg(test)]
mod tests {
    #[test]
    fn udev_escapes_labels_like_blkid() {
        assert_eq!(udev_escape("plain-1.2_x"), "plain-1.2_x");
        assert_eq!(udev_escape("My Data"), "My\\x20Data");
        assert_eq!(udev_escape("a/b"), "a\\x2fb");
        assert_eq!(udev_escape("Büro"), "Büro");
        assert_eq!(resolve_mount_spec("LABEL=\"My Data\""), "/dev/disk/by-label/My\\x20Data");
        assert_eq!(resolve_mount_spec("PARTLABEL=a b"), "/dev/disk/by-partlabel/a\\x20b");
        assert_eq!(resolve_mount_spec("UUID=1234-ABCD"), "/dev/disk/by-uuid/1234-ABCD");
    }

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
        // rtnetlink checks CAP_NET_ADMIN before looking the name up.
        assert!(matches!(link_up(b"does-not-exist0"), Err(Errno(19) /* ENODEV */) | Err(Errno::PERM)));
        assert_eq!(link_up(b"").unwrap_err(), Errno::INVAL);
        assert_eq!(link_up(b"0123456789abcdef").unwrap_err(), Errno::INVAL);
    }

    #[test]
    fn link_up_netlink_message_layout() {
        let mut msg = [0u8; 64];
        let len = link_up_message(b"lo", &mut msg);
        // nlmsghdr(16) + ifinfomsg(16) + rtattr(4 + "lo\0" padded to 4)
        assert_eq!(len, 16 + 16 + 8);
        let u16_at = |o: usize| u16::from_ne_bytes([msg[o], msg[o + 1]]);
        let u32_at = |o: usize| u32::from_ne_bytes([msg[o], msg[o + 1], msg[o + 2], msg[o + 3]]);
        assert_eq!(u32_at(0), len as u32);
        assert_eq!(u16_at(4), sys::RTM_SETLINK);
        assert_eq!(u16_at(6), sys::NLM_F_REQUEST | sys::NLM_F_ACK);
        assert_eq!(u32_at(16 + 4), 0, "ifi_index 0: look the device up by name");
        assert_eq!(u32_at(16 + 8), sys::IFF_UP as u32, "ifi_flags");
        assert_eq!(u32_at(16 + 12), sys::IFF_UP as u32, "ifi_change");
        assert_eq!(u16_at(32), 7, "rta_len = header + name + NUL");
        assert_eq!(u16_at(34), sys::IFLA_IFNAME);
        assert_eq!(&msg[36..39], b"lo\0");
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
    fn fstab_passno_and_fsck_skipping() {
        let plan = plan_fstab(
            "# root: pass 1\n\
             UUID=r00t / ext4 rw,relatime 0 1\n\
             /dev/sda2 /home ext4 defaults 0 2\n\
             /dev/sda3 /srv/granfs granfs defaults 0 0\n\
             LABEL=data /data btrfs noatime\n\
             tmpfs /tmp tmpfs nosuid,nodev,size=1G 0 2\n\
             /dev/sda4 none swap sw 0 0\n\
             server:/x /net nfs defaults 0 0\n\
             /dev/sdb1 /media/usb vfat noauto 0 2\n\
             sshfs#me@h:/ /mnt/s fuse.sshfs defaults 0 0\n",
        );
        let root = plan.root.as_ref().unwrap();
        assert_eq!((root.spec.as_str(), root.passno), ("/dev/disk/by-uuid/r00t", 1));
        assert!(root.wants_fsck());
        let by = |t: &str| plan.mounts.iter().find(|m| m.target == t).unwrap_or_else(|| panic!("{t} not planned"));
        assert!(by("/home").wants_fsck(), "pass 2 is checked");
        assert!(!by("/srv/granfs").wants_fsck(), "pass 0 is never checked");
        assert!(!by("/data").wants_fsck(), "a missing pass field means 0");
        assert!(!by("/tmp").wants_fsck(), "a virtual filesystem is never checked, whatever its pass");
        assert_eq!(by("/data").spec, "/dev/disk/by-label/data");
        // noauto, network and FUSE entries are not ours to mount at boot.
        assert_eq!(plan.mounts.len(), 4);
        assert_eq!(plan.swaps, vec![("/dev/sda4".to_string(), false)]);
    }

    #[test]
    fn fstab_nested_mounts_wait_for_their_parents() {
        let plan = plan_fstab(
            "/dev/a /home/user/data ext4 defaults 0 0\n\
             /dev/b /home ext4 defaults 0 0\n\
             /dev/c /var xfs defaults 0 0\n\
             /dev/d /var/lib/docker ext4 defaults 0 0\n\
             /var/lib/docker/vol /srv/vol none bind 0 0\n\
             /dev/e /opt ext4 defaults 0 0\n\
             tmpfs /var/tmp/ tmpfs defaults 0 0\n\
             tmpfs /homework tmpfs defaults 0 0\n",
        );
        let level = |t: &str| plan.mounts.iter().find(|m| m.target == t).unwrap().level;
        assert_eq!(level("/home"), 0);
        assert_eq!(level("/var"), 0);
        assert_eq!(level("/opt"), 0);
        assert_eq!(level("/homework"), 0, "/home is not a parent of /homework");
        assert_eq!(level("/home/user/data"), 1, "listed first, still mounted after /home");
        assert_eq!(level("/var/lib/docker"), 1);
        assert_eq!(level("/var/tmp"), 1, "trailing slash");
        assert_eq!(level("/srv/vol"), 2, "a bind mount waits for its source");

        // A bind mount of its own parent's subtree: bounded, no hang.
        let odd = plan_fstab("/a/b /a none bind 0 0\n/x /a/b none bind 0 0\n");
        assert!(odd.mounts.iter().all(|m| m.level < 2));
    }

    #[test]
    fn fstab_escapes_and_short_lines() {
        let e = parse_fstab_line("/dev/sdc1 /mnt/My\\040Disk ext4").unwrap();
        assert_eq!(e.target, "/mnt/My Disk");
        assert_eq!((e.opts.as_str(), e.passno), ("defaults", 0));
        assert_eq!(parse_fstab_line("/dev/x /y ext4 ro 0 junk").unwrap().passno, 0);
        assert_eq!(parse_fstab_line("/dev/x /y\\999 ext4").unwrap().target, "/y\\999");
        assert_eq!(parse_fstab_line("/dev/x"), None);
        let (flags, data, _) = parse_mount_opts("defaults,x-systemd.automount,comment=x,X-mount.mkdir,compress=zstd");
        assert_eq!((flags, data.as_str()), (0, "compress=zstd"));
        assert_eq!(remount_data("btrfs", "subvol=root,subvolid=256,device=/dev/vda2,compress=zstd:1,defaults,x-systemd.device-timeout=10"), "compress=zstd:1");
        assert_eq!(remount_data("btrfs", "subvol=root"), "");
        assert_eq!(parse_device_timeout("defaults,x-systemd.device-timeout=15s,nofail"), Some(15));
        assert_eq!(parse_device_timeout("x-systemd.device-timeout=2min"), Some(120));
        assert_eq!(parse_device_timeout("x-systemd.device-timeout=500ms"), Some(1));
        assert_eq!(parse_device_timeout("defaults"), None);
    }

    #[test]
    fn fsck_exit_codes() {
        assert_eq!(fsck_outcome(0), FsckOutcome::Clean);
        assert_eq!(fsck_outcome(1 << 8), FsckOutcome::Fixed { reboot: false });
        assert_eq!(fsck_outcome(3 << 8), FsckOutcome::Fixed { reboot: true });
        assert_eq!(fsck_outcome(4 << 8), FsckOutcome::Failed(4));
        assert_eq!(fsck_outcome(8 << 8), FsckOutcome::Failed(8));
        assert_eq!(fsck_outcome(9), FsckOutcome::Failed(137), "killed by SIGKILL");
    }

    fn mkdir_op(path: &String) -> Res<()> {
        sys::mkdir(path.as_bytes(), 0o755)
    }

    fn open_for_writing(path: &String) -> Res<()> {
        let fd = sys::open(path.as_bytes(), sys::o::WRONLY, 0)?;
        sys::close_quiet(fd);
        Ok(())
    }

    #[test]
    fn a_hung_mount_worker_times_out_and_the_others_finish() {
        // Opening a FIFO nobody reads blocks like a mount on a dead device.
        let (dir, fifo) = crate::exec::tests::stall_fifo("worker");
        let fifo = String::from_utf8(fifo[..fifo.len() - 1].to_vec()).unwrap();
        let t = crate::paths::tests::Tree::new("hung");
        let mut jobs: Vec<String> = (0..20).map(|i| format!("{}/d{i}", t.root)).collect();
        jobs[5] = fifo;
        let op: ParallelOp<String> = |p| if p.ends_with("fifo") { open_for_writing(p) } else { sys::mkdir(p.as_bytes(), 0o755) };
        let t0 = std::time::Instant::now();
        let results = run_parallel_within(&jobs, op, 300_000_000);
        assert!(t0.elapsed() < std::time::Duration::from_secs(3), "waited {:?}", t0.elapsed());
        for (i, r) in results.iter().enumerate() {
            assert_eq!(*r, if i == 5 { Err(Errno::TIMEDOUT) } else { Ok(()) }, "job {i}");
        }
        assert!(t.exists("d19"), "jobs after the stuck chunk did not run");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn parallel_workers_report_each_result_in_order() {
        let t = crate::paths::tests::Tree::new("parallel");
        // 40 jobs: three rounds of 16 workers, every fifth one bound to fail.
        let jobs: Vec<String> = (0..40)
            .map(|i| if i % 5 == 3 { format!("{}/missing/{i}", t.root) } else { format!("{}/d{i}", t.root) })
            .collect();
        let results = run_parallel(&jobs, mkdir_op);
        assert_eq!(results.len(), 40);
        for (i, r) in results.iter().enumerate() {
            if i % 5 == 3 {
                assert_eq!(*r, Err(Errno::NOENT), "job {i}");
            } else {
                assert_eq!(*r, Ok(()), "job {i}");
                assert!(t.exists(&format!("d{i}")));
            }
        }
        // Already there: EEXIST from the worker, not a crash.
        assert_eq!(run_parallel(&jobs[..2], mkdir_op), vec![Err(Errno::EXIST), Err(Errno::EXIST)]);
        assert!(run_parallel::<String>(&[], mkdir_op).is_empty());
    }

    #[test]
    fn modules_load_d_is_batched_into_one_modprobe() {
        let t = crate::paths::tests::Tree::new("modules");
        // Nothing configured: nothing to run.
        assert!(modules_to_load(&t.root).is_empty());
        assert_eq!(helper_argv(&crate::config::Builtin::Modules, "/sbin/modprobe", &t.root), None);
        t.file("usr/lib/modules-load.d/vendor.conf", "# vendor\nvhost_net\noverridden\n");
        t.file("etc/modules-load.d/vendor.conf", "kvm-intel\n");
        t.file("etc/modules-load.d/zz-local.conf", "; comment\n\nloop\nkvm-intel\n");
        t.file("lib/modules-load.d/net.conf", "br_netfilter\n");
        t.file("etc/modules", "# /etc/modules: Debian/Alpine\nfuse\nlp io=0x378\n");
        // /etc wins over /usr/lib for the same file name; then sorted by name.
        assert_eq!(modules_to_load(&t.root), vec!["br_netfilter", "kvm-intel", "loop", "fuse", "lp"]);
        let argv = helper_argv(&crate::config::Builtin::Modules, "/sbin/modprobe", &t.root).unwrap();
        assert_eq!(argv, vec!["/sbin/modprobe", "-a", "-b", "br_netfilter", "kvm-intel", "loop", "fuse", "lp"]);
    }

    #[test]
    fn vconsole_settings_and_fallbacks() {
        use crate::config::Builtin;
        let t = crate::paths::tests::Tree::new("vconsole");
        assert_eq!(helper_argv(&Builtin::VconsoleKeymap, "/usr/bin/loadkeys", &t.root), None);
        assert_eq!(helper_argv(&Builtin::VconsoleFont, "/usr/bin/setfont", &t.root), None);

        // Void: /etc/rc.conf.
        t.file("etc/rc.conf", "# rc.conf\nKEYMAP=\"de-latin1\"\nFONT=lat9w-16\n#FONT_MAP=x\n");
        assert_eq!(helper_argv(&Builtin::VconsoleKeymap, "/usr/bin/loadkeys", &t.root).unwrap(), vec!["/usr/bin/loadkeys", "-q", "-u", "de-latin1"]);
        assert_eq!(helper_argv(&Builtin::VconsoleFont, "/usr/bin/setfont", &t.root).unwrap(), vec!["/usr/bin/setfont", "-C", "/dev/tty1", "lat9w-16"]);

        // vconsole.conf takes over entirely when present.
        t.file("etc/vconsole.conf", "KEYMAP=us\nKEYMAP_TOGGLE=ru\nFONT=ter-v16n\nFONT_MAP=8859-2\nFONT_UNIMAP=\n");
        assert_eq!(helper_argv(&Builtin::VconsoleKeymap, "/k", &t.root).unwrap(), vec!["/k", "-q", "-u", "us", "ru"]);
        assert_eq!(helper_argv(&Builtin::VconsoleFont, "/f", &t.root).unwrap(), vec!["/f", "-C", "/dev/tty1", "-m", "8859-2", "ter-v16n"]);
        t.file("etc/vconsole.conf", "KEYMAP=fr\n");
        assert_eq!(helper_argv(&Builtin::VconsoleFont, "/f", &t.root), None, "no FONT: no setfont");

        // Gentoo/Alpine OpenRC.
        let g = crate::paths::tests::Tree::new("vconsole-openrc");
        g.file("etc/conf.d/keymaps", "keymap=\"dvorak\"\n").file("etc/conf.d/consolefont", "consolefont=\"default8x16\"\n");
        // Installed but not in a runlevel (Alpine's default): OpenRC applies neither.
        let v = read_vconsole(&g.root);
        assert_eq!((v.keymap.as_deref(), v.font.as_deref()), (None, None));
        g.link("etc/runlevels/boot/keymaps", "/etc/init.d/keymaps").link("etc/runlevels/default/consolefont", "/etc/init.d/consolefont");
        let v = read_vconsole(&g.root);
        assert_eq!((v.keymap.as_deref(), v.font.as_deref()), (Some("dvorak"), Some("default8x16")));
    }

    #[test]
    fn sysctl_d_precedence_and_optional_keys() {
        let t = crate::paths::tests::Tree::new("sysctl-d");
        t.file("usr/lib/sysctl.d/50-default.conf", "kernel.domainname = vendor\nnet.ipv4.ip_forward = 0\n");
        t.file("etc/sysctl.d/50-default.conf", "kernel.domainname = admin\n");
        t.file("lib/sysctl.d/10-split.conf", "vm.swappiness = 10\n");
        t.file("etc/sysctl.conf", "-vm.no_such/../../escape = 1\nvm.overcommit_memory=1\n");
        let (ok, problems) = sysctl_all_in(&t.root);
        assert!(problems.is_empty(), "{problems:?}");
        assert_eq!(ok, 3);
        assert!(!t.exists("proc/escape"), "'..' never leaves /proc/sys");
        assert_eq!(t.read("proc/sys/kernel/domainname"), "admin\n", "/etc overrides /usr/lib");
        assert!(!t.exists("proc/sys/net/ipv4/ip_forward"), "the overridden file is not applied at all");
        assert_eq!(t.read("proc/sys/vm/swappiness"), "10\n");
        assert_eq!(t.read("proc/sys/vm/overcommit_memory"), "1\n");
        // Without a root, a '-' key that cannot be written is silently skipped.
        let mut errors = Vec::new();
        let (applied, failed) = apply_sysctl(b"-graninit.no.such.key = 1\n", &mut errors);
        assert_eq!((applied, failed, errors.len()), (0, 0, 0));
    }

    #[test]
    fn sysctl_d_globs_and_exclusions() {
        // Arch's /usr/lib/sysctl.d/50-default.conf (systemd), in a fake /proc/sys.
        let t = crate::paths::tests::Tree::new("sysctl-glob");
        for dev in ["all", "default", "lo", "eth0"] {
            t.file(&format!("proc/sys/net/ipv4/conf/{dev}/rp_filter"), "0\n");
            t.file(&format!("proc/sys/net/ipv4/conf/{dev}/accept_source_route"), "1\n");
        }
        t.file(
            "usr/lib/sysctl.d/50-default.conf",
            "net.ipv4.conf.default.rp_filter = 2\nnet.ipv4.conf.*.rp_filter = 2\n-net.ipv4.conf.all.rp_filter\n\
             net.ipv4.conf.*.accept_source_route = 0\n-net.ipv4.conf.all.accept_source_route\nnet.ipv4.conf.no?such*.x = 1\n",
        );
        // An explicit key beats the glob even when it comes first.
        t.file("etc/sysctl.d/10-eth0.conf", "net.ipv4.conf.eth0.rp_filter = 1\n");
        let (ok, problems) = sysctl_all_in(&t.root);
        assert!(problems.is_empty(), "{problems:?}");
        assert_eq!(t.read("proc/sys/net/ipv4/conf/all/rp_filter"), "0\n", "excluded from the glob");
        assert_eq!(t.read("proc/sys/net/ipv4/conf/default/rp_filter"), "2\n");
        assert_eq!(t.read("proc/sys/net/ipv4/conf/lo/rp_filter"), "2\n");
        assert_eq!(t.read("proc/sys/net/ipv4/conf/eth0/rp_filter"), "1\n");
        assert_eq!(t.read("proc/sys/net/ipv4/conf/all/accept_source_route"), "1\n");
        assert_eq!(t.read("proc/sys/net/ipv4/conf/lo/accept_source_route"), "0\n");
        // eth0 (explicit), default, lo for rp_filter; default, eth0, lo for accept_source_route.
        assert_eq!(ok, 6);
        // A value-less key without '-' is still a mistake.
        let mut errors = Vec::new();
        apply_sysctl_into(b"net.ipv4.ip_forward\n", &t.root, &mut errors);
        assert_eq!(errors, vec!["sysctl: not key = value: net.ipv4.ip_forward"]);
        assert!(glob_match(b"e*0", b"eth0") && glob_match(b"*", b"") && !glob_match(b"e?h", b"eth0"));
    }

    #[test]
    fn hostname_sources() {
        let t = crate::paths::tests::Tree::new("hostname");
        let f = |rel: &str| format!("{}/{rel}", t.root);
        assert_eq!(configured_hostname(f("etc/hostname").as_bytes(), f("etc/conf.d/hostname").as_bytes()), Ok(None));
        t.file("etc/conf.d/hostname", "# OpenRC\nhostname=\"gentoo-box\"\n");
        assert_eq!(configured_hostname(f("etc/hostname").as_bytes(), f("etc/conf.d/hostname").as_bytes()), Ok(Some(b"gentoo-box".to_vec())));
        t.file("etc/hostname", "# comment\n\n  void-box  \n");
        assert_eq!(configured_hostname(f("etc/hostname").as_bytes(), f("etc/conf.d/hostname").as_bytes()), Ok(Some(b"void-box".to_vec())));
        t.file("etc/hostname", "\n");
        assert_eq!(configured_hostname(f("etc/hostname").as_bytes(), f("etc/conf.d/hostname").as_bytes()), Err(Errno::INVAL));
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

    #[test]
    fn mount_opts_clear_negated_flags_and_pre_udev_fsck_skips_missing() {
        let (f, _, _) = parse_mount_opts("ro,rw");
        assert_eq!(f & sys::MS_RDONLY, 0);
        let (f2, _, _) = parse_mount_opts("rw,ro");
        assert_ne!(f2 & sys::MS_RDONLY, 0);
        let (f3, _, _) = parse_mount_opts("nosuid,nodev,noexec,sync,suid,dev,exec,async");
        assert_eq!(
            f3 & (sys::MS_NOSUID | sys::MS_NODEV | sys::MS_NOEXEC | sys::MS_SYNCHRONOUS),
            0
        );

        assert!(should_skip_pre_udev_fsck(Scope::RootOnly, "/dev/disk/by-uuid/nonexistent-graninit-test", true));
        assert!(!should_skip_pre_udev_fsck(Scope::All, "/dev/disk/by-uuid/nonexistent-graninit-test", true));
        assert!(!should_skip_pre_udev_fsck(Scope::RootOnly, "/", true));
    }
}

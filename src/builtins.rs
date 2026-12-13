//! Work PID 1 does itself instead of spawning a process.

use alloc::string::{String, ToString};
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU32, Ordering};

use crate::sys::{self, Errno, RawFd, Res};

/// `(uid, gid, supplementary groups)` from `/etc/passwd` and `/etc/group` (no NSS).
pub fn resolve_user(name: &str, group: Option<&str>) -> Result<(u32, u32, Vec<u32>), String> {
    if name.is_empty() || name.len() > 64 || name.bytes().any(|b| b == b':' || b.is_ascii_whitespace()) {
        return Err(format!("invalid user name '{name}'"));
    }
    let passwd = sys::read_file(b"/etc/passwd", 4 << 20).map_err(|e| format!("cannot read /etc/passwd: {e}"))?;
    let line = passwd
        .split(|&b| b == b'\n')
        .find(|l| l.split(|&b| b == b':').next() == Some(name.as_bytes()))
        .ok_or_else(|| format!("user '{name}' not found in /etc/passwd"))?;
    let parse = |s: &[u8]| core::str::from_utf8(s).ok().and_then(|s| s.trim().parse::<u32>().ok());
    let mut fields = line.split(|&b| b == b':');
    let uid = fields.nth(2).and_then(parse).ok_or_else(|| format!("user '{name}' has no uid"))?;
    let default_gid = fields.next().and_then(parse).unwrap_or(0);

    let group_file = sys::read_file(b"/etc/group", 4 << 20);
    let gid = match group {
        None => default_gid,
        Some(g) => {
            let text = group_file.as_ref().map_err(|e| format!("cannot read /etc/group: {e}"))?;
            text.split(|&b| b == b'\n')
                .find(|l| l.split(|&b| b == b':').next() == Some(g.as_bytes()))
                .and_then(|l| l.split(|&b| b == b':').nth(2))
                .and_then(parse)
                .ok_or_else(|| format!("group '{g}' not found in /etc/group"))?
        }
    };

    let mut groups = Vec::new();
    if let Ok(text) = &group_file {
        for line in text.split(|&b| b == b'\n') {
            let mut f = line.split(|&b| b == b':');
            let (Some(g), Some(members)) = (f.nth(2).and_then(parse), f.next()) else { continue };
            if members.split(|&b| b == b',').any(|m| m == name.as_bytes()) && g != gid && !groups.contains(&g) {
                groups.push(g);
            }
        }
    }
    Ok((uid, gid, groups))
}

/// Parses one `/etc/default/*`-style environment file into `out`.
pub fn parse_env_bytes(data: &[u8], out: &mut Vec<(String, String)>) {
    for raw_line in data.split(|&b| b == b'\n') {
        let mut line = raw_line.trim_ascii();
        if line.is_empty() || line[0] == b'#' {
            continue;
        }
        if let Some(rest) = line.strip_prefix(b"export ") {
            line = rest.trim_ascii();
        }
        let Some(eq) = line.iter().position(|&b| b == b'=') else { continue };
        let key_b = line[..eq].trim_ascii();
        if key_b.is_empty() || key_b.iter().any(|&b| b == b'\0' || b.is_ascii_whitespace()) {
            continue;
        }
        let mut val_b = line[eq + 1..].trim_ascii();
        if val_b.len() >= 2 && matches!((val_b[0], val_b[val_b.len() - 1]), (b'"', b'"') | (b'\'', b'\'')) {
            val_b = &val_b[1..val_b.len() - 1];
        }
        let (Ok(key), Ok(val)) = (core::str::from_utf8(key_b), core::str::from_utf8(val_b)) else { continue };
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
        let (optional, path) = spec.strip_prefix('-').map_or((false, spec.as_str()), |p| (true, p));
        match sys::read_file(path.as_bytes(), 1 << 20) {
            Ok(data) => parse_env_bytes(&data, out),
            Err(sys::Errno::NOENT) if optional => {}
            Err(e) => return Err(format!("cannot read env_file '{path}': {e}")),
        }
    }
    Ok(())
}

/// Hostname from `file` (first non-comment line), or OpenRC's `conf_d` (`hostname="..."`).
pub fn configured_hostname(file: &[u8], conf_d: &[u8]) -> Res<Option<Vec<u8>>> {
    match sys::read_file(file, 4096) {
        Ok(data) => {
            let line = data.split(|&b| b == b'\n').map(<[u8]>::trim_ascii).find(|l| !l.is_empty() && l[0] != b'#').unwrap_or(b"");
            if line.is_empty() { Err(Errno::INVAL) } else { Ok(Some(line.to_vec())) }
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

/// Sets the kernel hostname from `file`, keeping the kernel default if unconfigured.
pub fn hostname(file: &[u8]) -> Res<()> {
    match configured_hostname(file, b"/etc/conf.d/hostname")? {
        Some(name) => sys::sethostname(&name),
        None => Ok(()),
    }
}

/// Brings a network interface up via rtnetlink, falling back to `SIOCSIFFLAGS`.
pub fn link_up(dev: &[u8]) -> Res<()> {
    if dev.is_empty() || dev.len() >= sys::IFNAMSIZ || dev.contains(&0) {
        return Err(Errno::INVAL);
    }
    match link_up_netlink(dev) {
        Err(Errno(97)) | Err(Errno(93)) => link_up_ioctl(dev),
        r => r,
    }
}

/// Builds an `RTM_SETLINK` message setting `IFF_UP` on `dev`. Returns message length.
pub fn link_up_message(dev: &[u8], msg: &mut [u8; 64]) -> usize {
    let attr_len = 4 + dev.len() + 1;
    let (ifi, rta) = (sys::SIZEOF_NLMSGHDR, sys::SIZEOF_NLMSGHDR + sys::SIZEOF_IFINFOMSG);
    let total = rta + ((attr_len + 3) & !3);
    *msg = [0; 64];
    msg[0..4].copy_from_slice(&(total as u32).to_ne_bytes());
    msg[4..6].copy_from_slice(&sys::RTM_SETLINK.to_ne_bytes());
    msg[6..8].copy_from_slice(&(sys::NLM_F_REQUEST | sys::NLM_F_ACK).to_ne_bytes());
    msg[8..12].copy_from_slice(&1u32.to_ne_bytes());
    msg[ifi] = sys::AF_UNSPEC as u8;
    msg[ifi + 8..ifi + 12].copy_from_slice(&(sys::IFF_UP as u32).to_ne_bytes());
    msg[ifi + 12..ifi + 16].copy_from_slice(&(sys::IFF_UP as u32).to_ne_bytes());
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
        sys::set_recv_timeout(fd, 1000)?;
        sys::send(fd, &msg[..len])?;
        let mut reply = [0u8; 256];
        let n = sys::recv(fd, &mut reply)?;
        if n < sys::SIZEOF_NLMSGHDR + 4 || u16::from_ne_bytes([reply[4], reply[5]]) != sys::NLMSG_ERROR {
            return Err(Errno::IO);
        }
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
    let p = &ifr as *const sys::IfReq as usize;
    let r = sys::ioctl_us(fd, sys::SIOCGIFFLAGS, p).and_then(|_| {
        ifr.flags |= sys::IFF_UP;
        sys::ioctl_us(fd, sys::SIOCSIFFLAGS, p)
    }).map(|_| ());
    sys::close_quiet(fd);
    r
}

/// Strips a trailing `#`/`;` comment outside quotes.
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

/// One sysctl.d(5) setting (`value: None` excludes a `-key` from globs).
struct SysctlOpt {
    key: String,
    value: Option<String>,
    ignore_failure: bool,
}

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
        let (ignore_failure, key) = key.strip_prefix('-').map_or((false, key), |k| (true, k.trim()));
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

fn expand_sysctl_glob(root: &str, key: &str) -> Vec<String> {
    let mut found = vec![String::new()];
    for comp in key.split('/') {
        let mut next = Vec::new();
        for prefix in &found {
            let join = |n: &str| if prefix.is_empty() { n.to_string() } else { format!("{prefix}/{n}") };
            if !is_glob(comp) {
                next.push(join(comp));
                continue;
            }
            let _ = sys::read_dir_each(format!("{root}/proc/sys/{prefix}").as_bytes(), |name, _| {
                if name != b"." && name != b".." && glob_match(comp.as_bytes(), name) {
                    if let Ok(n) = core::str::from_utf8(name) {
                        next.push(join(n));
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
        sys::write_attr(path.as_bytes(), &buf)
    } else {
        let _ = sys::mkdirs(path[..path.rfind('/').unwrap()].as_bytes(), 0o755);
        sys::write_file(path.as_bytes(), &buf, 0o644)
    }
}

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

/// Applies `key = value` lines of a sysctl file under `root`. Returns `(applied, failed)`.
pub fn apply_sysctl_into(text: &[u8], root: &str, errors: &mut Vec<String>) -> (usize, usize) {
    let mut opts = Vec::new();
    parse_sysctl(text, &mut opts, errors);
    apply_sysctl_opts(&opts, root, errors)
}

pub fn apply_sysctl(text: &[u8], errors: &mut Vec<String>) -> (usize, usize) {
    apply_sysctl_into(text, "", errors)
}

/// `*.conf` files across `dirs` (earlier dirs override by filename), sorted by name.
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

/// Insertion sort for small config-file lists (keeps PID 1 binary small).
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

pub const SYSCTL_DIRS: [&str; 5] = ["/etc/sysctl.d", "/run/sysctl.d", "/usr/local/lib/sysctl.d", "/usr/lib/sysctl.d", "/lib/sysctl.d"];

pub fn sysctl_all_in(root: &str) -> (usize, Vec<String>) {
    let mut files = conf_d_files(root, &SYSCTL_DIRS);
    files.push(format!("{root}/etc/sysctl.conf"));
    let (mut errors, mut opts) = (Vec::new(), Vec::new());
    for file in files {
        match sys::read_file(file.as_bytes(), 4 << 20) {
            Ok(text) => parse_sysctl(&text, &mut opts, &mut errors),
            Err(sys::Errno::NOENT) => {}
            Err(e) => errors.push(format!("{file}: {e}")),
        }
    }
    (apply_sysctl_opts(&opts, root, &mut errors).0, errors)
}

pub fn sysctl_all() -> Res<(usize, Vec<String>)> {
    Ok(sysctl_all_in(""))
}

const NET_FS: [&str; 10] = ["nfs", "nfs4", "cifs", "smb3", "smbfs", "ncpfs", "glusterfs", "ceph", "sshfs", "9p"];

#[derive(Debug, PartialEq, Eq)]
pub struct FstabEntry {
    pub spec: String,
    pub target: String,
    pub fstype: String,
    pub opts: String,
    pub passno: u32,
}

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

/// Encodes a label like udev (`blkid_encode_string`) for `/dev/disk/by-*label`.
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

/// Resolves `UUID=`, `LABEL=`, `PARTUUID=`, `PARTLABEL=` to `/dev/disk/by-*`.
pub fn resolve_mount_spec(spec: &str) -> String {
    const PREFIXES: [(&str, &str, bool); 4] = [
        ("UUID=", "uuid", false),
        ("LABEL=", "label", true),
        ("PARTUUID=", "partuuid", false),
        ("PARTLABEL=", "partlabel", true),
    ];
    for (prefix, dir, escape) in PREFIXES {
        if let Some(v) = spec.strip_prefix(prefix) {
            let v = v.trim_matches('"');
            return format!("/dev/disk/by-{dir}/{}", if escape { udev_escape(v) } else { v.to_string() });
        }
    }
    spec.to_string()
}

/// Splits fstab options into `(mount_flags, fs_data, skip_at_boot)`.
pub fn parse_mount_opts(opts: &str) -> (usize, String, bool) {
    const FLAGS: [(&str, usize); 12] = [
        ("ro", sys::MS_RDONLY), ("nosuid", sys::MS_NOSUID), ("nodev", sys::MS_NODEV),
        ("noexec", sys::MS_NOEXEC), ("sync", sys::MS_SYNCHRONOUS), ("remount", sys::MS_REMOUNT),
        ("noatime", sys::MS_NOATIME), ("nodiratime", sys::MS_NODIRATIME), ("relatime", sys::MS_RELATIME),
        ("strictatime", sys::MS_STRICTATIME), ("bind", sys::MS_BIND), ("rbind", sys::MS_BIND),
    ];
    const IGNORE: [&str; 11] = ["defaults", "auto", "nofail", "user", "nouser", "users", "async", "suid", "dev", "exec", "rw"];
    let (mut flags, mut data, mut skip) = (0usize, String::new(), false);
    for opt in opts.split(',').map(str::trim).filter(|s| !s.is_empty()) {
        if matches!(opt, "noauto" | "_netdev") {
            skip = true;
        } else if let Some(&(_, f)) = FLAGS.iter().find(|&&(k, _)| k == opt) {
            flags |= f;
        } else if IGNORE.contains(&opt) || opt.starts_with("x-") || opt.starts_with("comment=") || opt.starts_with("X-mount.") {
            // Userspace-only options rejected by mount(2).
        } else {
            if !data.is_empty() {
                data.push(',');
            }
            data.push_str(opt);
        }
    }
    (flags, data, skip)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MountJob {
    pub spec: String,
    pub target: String,
    pub fstype: String,
    pub flags: usize,
    pub data: String,
    pub nofail: bool,
    pub passno: u32,
    pub level: u32,
}

impl MountJob {
    pub fn wants_fsck(&self) -> bool {
        self.passno > 0 && self.spec.starts_with('/') && self.flags & sys::MS_BIND == 0
    }
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct FstabPlan {
    pub root: Option<MountJob>,
    pub mounts: Vec<MountJob>,
    pub swaps: Vec<(String, bool)>,
}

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
        let job = MountJob { spec, target, fstype: entry.fstype, flags, data, nofail, passno: entry.passno, level: 0 };
        if job.target == "/" {
            plan.root = Some(job);
        } else if job.target.starts_with('/') {
            plan.mounts.push(job);
        }
    }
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
    sys::stat(parent).map_or(false, |pst| st.dev != pst.dev)
}

pub fn remount_rw() -> Res<()> {
    sys::mount(None, b"/", None, sys::MS_REMOUNT, None)
}

// ------------------------------------------------- parallel mount workers

/// `CLONE_VM` child work: shares PID 1's memory, so it must not allocate.
pub type ParallelOp<T> = fn(&T) -> Res<()>;

struct WorkerSlot<T: 'static> {
    ctid: AtomicU32,
    result: AtomicU32,
    job: *const T,
    op: ParallelOp<T>,
}

unsafe extern "C" fn worker_entry<T: 'static>(ctx: *mut core::ffi::c_void) -> ! {
    let slot = unsafe { &*(ctx as *const WorkerSlot<T>) };
    let code = (slot.op)(unsafe { &*slot.job }).err().map_or(0, |e| e.0.max(1) as u32);
    slot.result.store(code, Ordering::Release);
    sys::exit_group(0)
}

const WORKERS: usize = 16;
const WORKER_STACK: usize = 32 << 10;
pub const WORKER_TIMEOUT_NS: u64 = 90_000_000_000;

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
            // Leak stuck worker's slots and stacks: the kernel may still touch them.
            core::mem::forget(slots);
            let Ok(fresh) = crate::heap::MmapBuf::new(WORKERS * WORKER_STACK) else {
                core::mem::forget(stacks);
                results.extend(jobs[results.len()..].iter().map(op));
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

#[derive(Clone, Copy)]
pub struct FsckIo {
    pub stdin: RawFd,
    pub out: RawFd,
}

#[derive(Debug, PartialEq, Eq)]
pub enum FsckOutcome {
    Clean,
    Fixed { reboot: bool },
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

pub(crate) fn run_fsck(fsck: &str, devices: &[&str], io: FsckIo) -> Vec<FsckOutcome> {
    let env = [("PATH".to_string(), crate::manager::DEFAULT_PATH.to_string())];
    let fds = [(io.stdin, 0), (io.out, 1), (io.out, 2)];
    let pids: Vec<_> = devices
        .iter()
        .map(|dev| {
            let argv = [fsck.to_string(), "-a".to_string(), (*dev).to_string()];
            crate::exec::ExecSetup::new(&argv, &env).ok().and_then(|s| s.spawn(&fds, None, true).ok())
        })
        .collect();
    pids.into_iter()
        .map(|pid| match pid.map(sys::wait_pid) {
            Some(Ok((_, status))) => fsck_outcome(status),
            _ => FsckOutcome::Failed(8),
        })
        .collect()
}

fn record_fsck(outcome: FsckOutcome, spec: &str, on_fail: Option<&str>, errors: &mut Vec<String>) -> bool {
    match outcome {
        FsckOutcome::Failed(code) => {
            if let Some(msg) = on_fail {
                errors.push(format!("fstab: fsck {spec} failed (exit {code}); {msg}"));
            }
            false
        }
        FsckOutcome::Fixed { reboot: true } => {
            errors.push(format!("fstab: fsck repaired {spec}; a reboot is recommended"));
            true
        }
        _ => true,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Scope {
    All,
    RootOnly,
}

pub type Resolver<'a> = &'a dyn Fn(&mut [MountJob], &mut [(String, bool)]);

pub fn mount_fstab_scoped(path: &[u8], io: FsckIo, scope: Scope, resolve: Option<Resolver>) -> Res<(usize, Vec<String>)> {
    let text = match sys::read_file(path, 1 << 20) {
        Ok(t) => t,
        Err(sys::Errno::NOENT) => {
            let _ = sys::mount(None, b"/", None, sys::MS_REMOUNT, None);
            return Ok((0, Vec::new()));
        }
        Err(e) => return Err(e),
    };
    let s = core::str::from_utf8(&text).map_err(|_| Errno::INVAL)?;
    let mut plan = plan_fstab(s);
    let resolve = core::hint::black_box(resolve);
    let (mut mounted, mut errors) = (0usize, Vec::new());
    let mut fsck_path: Option<Option<String>> = None;
    let mut find_fsck = |errors: &mut Vec<String>| -> Option<String> {
        fsck_path.get_or_insert_with(|| {
            crate::paths::find("", &["fsck"]).or_else(|| {
                errors.push("fstab: no fsck program found; mounting without checking".to_string());
                None
            })
        }).clone()
    };

    if let Some(root) = &plan.root {
        let mut root_ok = true;
        if root.wants_fsck() && sys::fs_flags(b"/").map_or(false, |f| f & sys::ST_RDONLY != 0) {
            if let Some(fsck) = find_fsck(&mut errors) {
                if let Some(outcome) = run_fsck(&fsck, &[root.spec.as_str()], io).pop() {
                    root_ok = record_fsck(outcome, &root.spec, Some("/ stays read-only"), &mut errors);
                }
            }
        }
        if root_ok {
            let opt_data = if root.data.is_empty() { None } else { Some(root.data.as_bytes()) };
            match sys::mount(Some(root.spec.as_bytes()), b"/", Some(root.fstype.as_bytes()), root.flags | sys::MS_REMOUNT, opt_data) {
                Ok(()) => mounted += 1,
                Err(e) => {
                    if sys::mount(None, b"/", None, root.flags | sys::MS_REMOUNT, None).is_ok() {
                        mounted += 1;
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

    let pending: Vec<&MountJob> = plan.mounts.iter().filter(|m| !is_mounted_dir(m.target.as_bytes())).collect();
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
                    let msg = (!job.nofail).then(|| format!("not mounting {}", job.target));
                    if !record_fsck(outcome, &job.spec, msg.as_deref(), &mut errors) {
                        skip.push(job.target.as_str());
                    }
                }
            }
        }
    }

    let levels = pending.iter().map(|m| m.level).max().map_or(0, |l| l + 1);
    for level in 0..levels {
        let jobs: Vec<MountJob> = pending.iter().filter(|m| m.level == level && !skip.contains(&m.target.as_str())).map(|m| (*m).clone()).collect();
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

pub const MODULES_LOAD_DIRS: [&str; 5] = [
    "/etc/modules-load.d", "/run/modules-load.d", "/usr/local/lib/modules-load.d", "/usr/lib/modules-load.d", "/lib/modules-load.d",
];

fn push_module_lines(text: &[u8], out: &mut Vec<String>) {
    for raw in text.split(|&b| b == b'\n') {
        let line = raw.trim_ascii();
        if line.is_empty() || matches!(line[0], b'#' | b';') {
            continue;
        }
        let name = line.split(|b| b.is_ascii_whitespace()).next().unwrap_or(b"");
        if let Ok(name) = core::str::from_utf8(name) {
            if !name.is_empty() && !out.iter().any(|m| m == name) {
                out.push(name.to_string());
            }
        }
    }
}

pub fn modules_to_load(root: &str) -> Vec<String> {
    let mut mods = Vec::new();
    let mut files = conf_d_files(root, &MODULES_LOAD_DIRS);
    files.push(format!("{root}/etc/modules"));
    for file in files {
        if let Ok(text) = sys::read_file(file.as_bytes(), 1 << 20) {
            push_module_lines(&text, &mut mods);
        }
    }
    mods
}

// ------------------------------------------------------- console settings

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
        for (slot, name) in [&mut self.keymap, &mut self.keymap_toggle, &mut self.font, &mut self.font_map, &mut self.font_unimap].into_iter().zip(names) {
            if slot.is_none() && !name.is_empty() {
                *slot = get(name);
            }
        }
    }
}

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
    if openrc_enabled(root, "keymaps") {
        v.fill(&read("/etc/conf.d/keymaps"), ["keymap", "", "", "", ""]);
    }
    if openrc_enabled(root, "consolefont") {
        v.fill(&read("/etc/conf.d/consolefont"), ["", "", "consolefont", "consoletranslation", "unicodemap"]);
    }
    v
}

fn openrc_enabled(root: &str, service: &str) -> bool {
    ["sysinit", "boot", "default"].iter().any(|level| sys::lstat(format!("{root}/etc/runlevels/{level}/{service}").as_bytes()).is_ok())
}

pub fn helper_argv(builtin: &crate::config::Builtin, program: &str, root: &str) -> Option<Vec<String>> {
    use crate::config::Builtin;
    let mut argv = vec![program.to_string()];
    match builtin {
        Builtin::Modules => {
            let mods = modules_to_load(root);
            if mods.is_empty() {
                return None;
            }
            argv.extend(["-a", "-b"].map(str::to_string));
            argv.extend(mods);
        }
        Builtin::VconsoleKeymap => {
            let v = read_vconsole(root);
            argv.extend(["-q".to_string(), "-u".to_string(), v.keymap?]);
            argv.extend(v.keymap_toggle);
        }
        Builtin::VconsoleFont => {
            let v = read_vconsole(root);
            let font = v.font?;
            argv.extend(["-C", "/dev/tty1"].map(str::to_string));
            if let Some(m) = v.font_map {
                argv.extend(["-m".to_string(), m]);
            }
            if let Some(u) = v.font_unimap {
                argv.extend(["-u".to_string(), u]);
            }
            argv.push(font);
        }
        _ => return None,
    }
    Some(argv)
}

#[cfg(test)]
mod tests {
    use super::*;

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

    #[test]
    fn sysctl_parsing() {
        let t = crate::paths::tests::Tree::new("sysctl");
        let mut errors = Vec::new();
        let (ok, failed) = apply_sysctl_into(
            b"# comment\n\nkernel.domainname = \"graninit\"   # trailing\nnet/ipv4/ip_forward=1\nbroken line\n",
            &t.root,
            &mut errors,
        );
        assert_eq!((ok, failed), (2, 0));
        assert_eq!(t.read("proc/sys/kernel/domainname"), "graninit\n");
        assert_eq!(t.read("proc/sys/net/ipv4/ip_forward"), "1\n");
        assert_eq!(errors, vec!["sysctl: not key = value: broken line"]);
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
        assert!(matches!(link_up(b"lo"), Ok(()) | Err(Errno::PERM)));
        assert!(matches!(link_up(b"does-not-exist0"), Err(Errno(19)) | Err(Errno::PERM)));
        assert_eq!(link_up(b"").unwrap_err(), Errno::INVAL);
        assert_eq!(link_up(b"0123456789abcdef").unwrap_err(), Errno::INVAL);
    }

    #[test]
    fn link_up_netlink_message_layout() {
        let mut msg = [0u8; 64];
        let len = link_up_message(b"lo", &mut msg);
        assert_eq!(len, 16 + 16 + 8);
        let u16_at = |o: usize| u16::from_ne_bytes([msg[o], msg[o + 1]]);
        let u32_at = |o: usize| u32::from_ne_bytes([msg[o], msg[o + 1], msg[o + 2], msg[o + 3]]);
        assert_eq!((u32_at(0), u16_at(4), u16_at(6)), (len as u32, sys::RTM_SETLINK, sys::NLM_F_REQUEST | sys::NLM_F_ACK));
        assert_eq!((u32_at(20), u32_at(24), u32_at(28)), (0, sys::IFF_UP as u32, sys::IFF_UP as u32));
        assert_eq!((u16_at(32), u16_at(34), &msg[36..39]), (7, sys::IFLA_IFNAME, b"lo\0".as_slice()));
    }

    #[test]
    fn fstab_parsing_and_options() {
        assert_eq!((parse_fstab_line("# comment"), parse_fstab_line("   ")), (None, None));
        let e = parse_fstab_line("UUID=abcd-1234 /home ext4 defaults,noatime,errors=remount-ro 0 2").unwrap();
        assert_eq!((e.spec.as_str(), e.target.as_str(), e.fstype.as_str()), ("UUID=abcd-1234", "/home", "ext4"));
        assert_eq!(resolve_mount_spec(&e.spec), "/dev/disk/by-uuid/abcd-1234");
        assert_eq!(parse_mount_opts(&e.opts), (sys::MS_NOATIME, "errors=remount-ro".to_string(), false));
        assert_eq!(
            parse_mount_opts("ro,nosuid,nodev,noauto,uid=1000"),
            (sys::MS_RDONLY | sys::MS_NOSUID | sys::MS_NODEV, "uid=1000".to_string(), true)
        );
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
        assert_eq!((root.spec.as_str(), root.passno, root.wants_fsck()), ("/dev/disk/by-uuid/r00t", 1, true));
        let by = |t: &str| plan.mounts.iter().find(|m| m.target == t).unwrap_or_else(|| panic!("{t} not planned"));
        assert!(by("/home").wants_fsck());
        assert!(!by("/srv/granfs").wants_fsck() && !by("/data").wants_fsck() && !by("/tmp").wants_fsck());
        assert_eq!(by("/data").spec, "/dev/disk/by-label/data");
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
        assert_eq!((level("/home"), level("/var"), level("/opt"), level("/homework")), (0, 0, 0, 0));
        assert_eq!((level("/home/user/data"), level("/var/lib/docker"), level("/var/tmp"), level("/srv/vol")), (1, 1, 1, 2));
        let odd = plan_fstab("/a/b /a none bind 0 0\n/x /a/b none bind 0 0\n");
        assert!(odd.mounts.iter().all(|m| m.level < 2));
    }

    #[test]
    fn fstab_escapes_and_short_lines() {
        let e = parse_fstab_line("/dev/sdc1 /mnt/My\\040Disk ext4").unwrap();
        assert_eq!((e.target.as_str(), e.opts.as_str(), e.passno), ("/mnt/My Disk", "defaults", 0));
        assert_eq!(parse_fstab_line("/dev/x /y ext4 ro 0 junk").unwrap().passno, 0);
        assert_eq!(parse_fstab_line("/dev/x /y\\999 ext4").unwrap().target, "/y\\999");
        assert_eq!(parse_fstab_line("/dev/x"), None);
        let (flags, data, _) = parse_mount_opts("defaults,x-systemd.automount,comment=x,X-mount.mkdir,compress=zstd");
        assert_eq!((flags, data.as_str()), (0, "compress=zstd"));
    }

    #[test]
    fn fsck_exit_codes() {
        assert_eq!(fsck_outcome(0), FsckOutcome::Clean);
        assert_eq!(fsck_outcome(1 << 8), FsckOutcome::Fixed { reboot: false });
        assert_eq!(fsck_outcome(3 << 8), FsckOutcome::Fixed { reboot: true });
        assert_eq!(fsck_outcome(4 << 8), FsckOutcome::Failed(4));
        assert_eq!(fsck_outcome(8 << 8), FsckOutcome::Failed(8));
        assert_eq!(fsck_outcome(9), FsckOutcome::Failed(137));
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
        assert!(t.exists("d19"));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn parallel_workers_report_each_result_in_order() {
        let t = crate::paths::tests::Tree::new("parallel");
        let jobs: Vec<String> = (0..40)
            .map(|i| if i % 5 == 3 { format!("{}/missing/{i}", t.root) } else { format!("{}/d{i}", t.root) })
            .collect();
        let results = run_parallel(&jobs, mkdir_op);
        assert_eq!(results.len(), 40);
        for (i, r) in results.iter().enumerate() {
            assert_eq!(*r, if i % 5 == 3 { Err(Errno::NOENT) } else { Ok(()) }, "job {i}");
            if i % 5 != 3 {
                assert!(t.exists(&format!("d{i}")));
            }
        }
        assert_eq!(run_parallel(&jobs[..2], mkdir_op), vec![Err(Errno::EXIST), Err(Errno::EXIST)]);
        assert!(run_parallel::<String>(&[], mkdir_op).is_empty());
    }

    #[test]
    fn modules_load_d_is_batched_into_one_modprobe() {
        let t = crate::paths::tests::Tree::new("modules");
        assert!(modules_to_load(&t.root).is_empty());
        assert_eq!(helper_argv(&crate::config::Builtin::Modules, "/sbin/modprobe", &t.root), None);
        t.file("usr/lib/modules-load.d/vendor.conf", "# vendor\nvhost_net\noverridden\n")
            .file("etc/modules-load.d/vendor.conf", "kvm-intel\n")
            .file("etc/modules-load.d/zz-local.conf", "; comment\n\nloop\nkvm-intel\n")
            .file("lib/modules-load.d/net.conf", "br_netfilter\n")
            .file("etc/modules", "# /etc/modules\nfuse\nlp io=0x378\n");
        assert_eq!(modules_to_load(&t.root), vec!["br_netfilter", "kvm-intel", "loop", "fuse", "lp"]);
        assert_eq!(
            helper_argv(&crate::config::Builtin::Modules, "/sbin/modprobe", &t.root).unwrap(),
            vec!["/sbin/modprobe", "-a", "-b", "br_netfilter", "kvm-intel", "loop", "fuse", "lp"]
        );
    }

    #[test]
    fn vconsole_settings_and_fallbacks() {
        use crate::config::Builtin;
        let t = crate::paths::tests::Tree::new("vconsole");
        assert_eq!(helper_argv(&Builtin::VconsoleKeymap, "/usr/bin/loadkeys", &t.root), None);
        assert_eq!(helper_argv(&Builtin::VconsoleFont, "/usr/bin/setfont", &t.root), None);

        t.file("etc/rc.conf", "# rc.conf\nKEYMAP=\"de-latin1\"\nFONT=lat9w-16\n#FONT_MAP=x\n");
        assert_eq!(helper_argv(&Builtin::VconsoleKeymap, "/usr/bin/loadkeys", &t.root).unwrap(), vec!["/usr/bin/loadkeys", "-q", "-u", "de-latin1"]);
        assert_eq!(helper_argv(&Builtin::VconsoleFont, "/usr/bin/setfont", &t.root).unwrap(), vec!["/usr/bin/setfont", "-C", "/dev/tty1", "lat9w-16"]);

        t.file("etc/vconsole.conf", "KEYMAP=us\nKEYMAP_TOGGLE=ru\nFONT=ter-v16n\nFONT_MAP=8859-2\nFONT_UNIMAP=\n");
        assert_eq!(helper_argv(&Builtin::VconsoleKeymap, "/k", &t.root).unwrap(), vec!["/k", "-q", "-u", "us", "ru"]);
        assert_eq!(helper_argv(&Builtin::VconsoleFont, "/f", &t.root).unwrap(), vec!["/f", "-C", "/dev/tty1", "-m", "8859-2", "ter-v16n"]);
        t.file("etc/vconsole.conf", "KEYMAP=fr\n");
        assert_eq!(helper_argv(&Builtin::VconsoleFont, "/f", &t.root), None);

        let g = crate::paths::tests::Tree::new("vconsole-openrc");
        g.file("etc/conf.d/keymaps", "keymap=\"dvorak\"\n").file("etc/conf.d/consolefont", "consolefont=\"default8x16\"\n");
        let v = read_vconsole(&g.root);
        assert_eq!((v.keymap.as_deref(), v.font.as_deref()), (None, None));
        g.link("etc/runlevels/boot/keymaps", "/etc/init.d/keymaps").link("etc/runlevels/default/consolefont", "/etc/init.d/consolefont");
        let v = read_vconsole(&g.root);
        assert_eq!((v.keymap.as_deref(), v.font.as_deref()), (Some("dvorak"), Some("default8x16")));
    }

    #[test]
    fn sysctl_d_precedence_and_optional_keys() {
        let t = crate::paths::tests::Tree::new("sysctl-d");
        t.file("usr/lib/sysctl.d/50-default.conf", "kernel.domainname = vendor\nnet.ipv4.ip_forward = 0\n")
            .file("etc/sysctl.d/50-default.conf", "kernel.domainname = admin\n")
            .file("lib/sysctl.d/10-split.conf", "vm.swappiness = 10\n")
            .file("etc/sysctl.conf", "-vm.no_such/../../escape = 1\nvm.overcommit_memory=1\n");
        let (ok, problems) = sysctl_all_in(&t.root);
        assert!(problems.is_empty(), "{problems:?}");
        assert_eq!(ok, 3);
        assert!(!t.exists("proc/escape") && !t.exists("proc/sys/net/ipv4/ip_forward"));
        assert_eq!((t.read("proc/sys/kernel/domainname"), t.read("proc/sys/vm/swappiness"), t.read("proc/sys/vm/overcommit_memory")), ("admin\n".into(), "10\n".into(), "1\n".into()));
        let mut errors = Vec::new();
        assert_eq!(apply_sysctl(b"-graninit.no.such.key = 1\n", &mut errors), (0, 0));
        assert!(errors.is_empty());
    }

    #[test]
    fn sysctl_d_globs_and_exclusions() {
        let t = crate::paths::tests::Tree::new("sysctl-glob");
        for dev in ["all", "default", "lo", "eth0"] {
            t.file(&format!("proc/sys/net/ipv4/conf/{dev}/rp_filter"), "0\n")
                .file(&format!("proc/sys/net/ipv4/conf/{dev}/accept_source_route"), "1\n");
        }
        t.file(
            "usr/lib/sysctl.d/50-default.conf",
            "net.ipv4.conf.default.rp_filter = 2\nnet.ipv4.conf.*.rp_filter = 2\n-net.ipv4.conf.all.rp_filter\n\
             net.ipv4.conf.*.accept_source_route = 0\n-net.ipv4.conf.all.accept_source_route\nnet.ipv4.conf.no?such*.x = 1\n",
        )
        .file("etc/sysctl.d/10-eth0.conf", "net.ipv4.conf.eth0.rp_filter = 1\n");
        let (ok, problems) = sysctl_all_in(&t.root);
        assert!(problems.is_empty(), "{problems:?}");
        assert_eq!(ok, 6);
        let r = |p: &str| t.read(&format!("proc/sys/net/ipv4/conf/{p}"));
        assert_eq!((r("all/rp_filter"), r("default/rp_filter"), r("lo/rp_filter"), r("eth0/rp_filter")), ("0\n".into(), "2\n".into(), "2\n".into(), "1\n".into()));
        assert_eq!((r("all/accept_source_route"), r("lo/accept_source_route")), ("1\n".into(), "0\n".into()));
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
        parse_env_bytes(b"# comment\nFOO=bar\nexport BAZ=\"hello world\"\nQUOTED='single'\nFOO=override\nbad line\n", &mut out);
        assert_eq!(
            out,
            vec![("FOO".into(), "override".into()), ("BAZ".into(), "hello world".into()), ("QUOTED".into(), "single".into())]
        );
    }
}

//! `sysusers.d(5)` processor (compiled into `.text.cold`).
//!
//! Creates missing system users, groups, and group memberships referenced by
//! Fedora and Arch `sysusers.d/*.conf` files without overwriting existing
//! accounts, using `/etc/.pwd.lock` (`flock`) and atomic rename.

use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;

use crate::builtins;
use crate::sys::{self, Errno, RawFd};

const SYSUSERS_DIRS: [&str; 4] = [
    "/etc/sysusers.d",
    "/run/sysusers.d",
    "/usr/local/lib/sysusers.d",
    "/usr/lib/sysusers.d",
];

const USAGE_BYTES: &[u8] = b"\
usage:
  graninit sysusers [--root DIR]
";

#[cold]
fn print(fd: RawFd, bytes: &[u8]) {
    let _ = sys::write_all(fd, bytes);
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Rule {
    User {
        name: String,
        id: Option<String>,
        gecos: String,
        home: String,
        shell: String,
    },
    Group {
        name: String,
        id: Option<String>,
    },
    Member {
        user: String,
        group: String,
    },
    Range {
        min: u32,
        max: u32,
    },
}

/// Splits one whitespace-separated `sysusers.d(5)` field (supporting quotes).
#[cold]
fn next_field(s: &str) -> Option<(String, &str)> {
    let s = s.trim_start();
    if s.is_empty() {
        return None;
    }
    let mut out = String::new();
    let mut chars = s.char_indices();
    let first = s.chars().next()?;
    if first == '"' || first == '\'' {
        chars.next();
        while let Some((i, c)) = chars.next() {
            if c == first {
                return Some((out, &s[i + 1..]));
            }
            if c == '\\' && first == '"' {
                if let Some((_, esc)) = chars.next() {
                    out.push(esc);
                }
            } else {
                out.push(c);
            }
        }
        return None;
    }
    for (i, c) in chars {
        if c.is_ascii_whitespace() {
            return Some((out, &s[i..]));
        }
        out.push(c);
    }
    Some((out, ""))
}

#[cold]
pub fn parse_sysusers(text: &str) -> Result<Vec<Rule>, String> {
    let mut rules = Vec::new();
    for (lineno, raw) in text.lines().enumerate() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
            continue;
        }
        let Some((ty, rest)) = next_field(line) else {
            continue;
        };
        let Some((name, rest)) = next_field(rest) else {
            return Err(format!("line {}: missing name", lineno + 1));
        };
        let (id_opt, rest) = match next_field(rest) {
            Some((id, r)) => (if id == "-" { None } else { Some(id) }, r),
            None => (None, ""),
        };
        match ty.as_str() {
            "u" | "u!" => {
                let (gecos, rest) = match next_field(rest) {
                    Some((g, r)) => (if g == "-" { String::new() } else { g }, r),
                    None => (String::new(), ""),
                };
                let (home, rest) = match next_field(rest) {
                    Some((h, r)) => (
                        if h == "-" || h.is_empty() {
                            "/".to_string()
                        } else {
                            h
                        },
                        r,
                    ),
                    None => ("/".to_string(), ""),
                };
                let shell = match next_field(rest) {
                    Some((sh, _)) if sh != "-" && !sh.is_empty() => sh,
                    _ => "/sbin/nologin".to_string(),
                };
                if !valid_acct_name(&name) {
                    return Err(format!("line {}: invalid user name '{name}'", lineno + 1));
                }
                if !valid_passwd_field(&gecos)
                    || !valid_passwd_field(&home)
                    || !valid_passwd_field(&shell)
                {
                    return Err(format!(
                        "line {}: invalid passwd field for '{name}'",
                        lineno + 1
                    ));
                }
                rules.push(Rule::User {
                    name,
                    id: id_opt,
                    gecos,
                    home,
                    shell,
                });
            }
            "g" => {
                if !valid_acct_name(&name) {
                    return Err(format!("line {}: invalid group name '{name}'", lineno + 1));
                }
                rules.push(Rule::Group { name, id: id_opt });
            }
            "m" => {
                let Some(group) = id_opt else {
                    return Err(format!("line {}: 'm' missing group name", lineno + 1));
                };
                if !valid_acct_name(&name) || !valid_acct_name(&group) {
                    return Err(format!(
                        "line {}: invalid membership '{name}' -> '{group}'",
                        lineno + 1
                    ));
                }
                rules.push(Rule::Member { user: name, group });
            }
            "r" => {
                let Some(range) = id_opt else { continue };
                if let Some((a, b)) = range.split_once('-') {
                    if let (Ok(min), Ok(max)) = (a.parse::<u32>(), b.parse::<u32>()) {
                        if min <= max {
                            rules.push(Rule::Range { min, max });
                        }
                    }
                }
            }
            _ => {}
        }
    }
    Ok(rules)
}

#[cold]
fn valid_acct_name(s: &str) -> bool {
    !s.is_empty()
        && !s
            .bytes()
            .any(|b| matches!(b, b':' | b'\n' | b'\r' | b'\0' | b',') || b.is_ascii_whitespace())
}

#[cold]
fn valid_passwd_field(s: &str) -> bool {
    !s.bytes().any(|b| matches!(b, b':' | b'\n' | b'\r' | b'\0'))
}

#[derive(Clone, Debug)]
struct PasswdLine {
    name: String,
    uid: u32,
    raw: String,
}

#[derive(Clone, Debug)]
struct GroupLine {
    name: String,
    passwd: String,
    gid: u32,
    members: Vec<String>,
    dirty: bool,
    raw: String,
}

struct AcctDb {
    passwd: Vec<PasswdLine>,
    passwd_changed: bool,
    group: Vec<GroupLine>,
    group_changed: bool,
    shadow_lines: Vec<String>,
    shadow_exists: bool,
    shadow_changed: bool,
    gshadow_lines: Vec<String>,
    gshadow_exists: bool,
    gshadow_changed: bool,
}

#[derive(Clone, Copy)]
struct IdRange {
    min: u32,
    max: u32,
}

impl AcctDb {
    #[cold]
    fn load(root: &str) -> Result<Self, String> {
        let read_opt = |rel: &str| -> Result<(Vec<String>, bool), String> {
            let full = format!("{root}{rel}");
            match sys::read_file(full.as_bytes(), 8 << 20) {
                Ok(b) => {
                    let s =
                        core::str::from_utf8(&b).map_err(|_| format!("{full}: invalid utf-8"))?;
                    Ok((s.lines().map(str::to_string).collect(), true))
                }
                Err(Errno::NOENT) => Ok((Vec::new(), false)),
                Err(e) => Err(format!("read {full}: {e}")),
            }
        };

        let (p_lines, _) = read_opt("/etc/passwd")?;
        let (g_lines, _) = read_opt("/etc/group")?;
        let (shadow_lines, shadow_exists) = read_opt("/etc/shadow")?;
        let (gshadow_lines, gshadow_exists) = read_opt("/etc/gshadow")?;

        let mut passwd = Vec::with_capacity(p_lines.len());
        for line in p_lines {
            let mut parts = line.split(':');
            let (Some(name), Some(_pw), Some(uid_s)) = (parts.next(), parts.next(), parts.next())
            else {
                passwd.push(PasswdLine {
                    name: String::new(),
                    uid: u32::MAX,
                    raw: line,
                });
                continue;
            };
            let uid = uid_s.parse::<u32>().unwrap_or(u32::MAX);
            passwd.push(PasswdLine {
                name: name.to_string(),
                uid,
                raw: line,
            });
        }

        let mut group = Vec::with_capacity(g_lines.len());
        for line in g_lines {
            let mut parts = line.split(':');
            let (Some(name), Some(pw), Some(gid_s)) = (parts.next(), parts.next(), parts.next())
            else {
                group.push(GroupLine {
                    name: String::new(),
                    passwd: String::new(),
                    gid: u32::MAX,
                    members: Vec::new(),
                    dirty: false,
                    raw: line,
                });
                continue;
            };
            let gid = gid_s.parse::<u32>().unwrap_or(u32::MAX);
            let members = parts
                .next()
                .unwrap_or("")
                .split(',')
                .filter(|m| !m.is_empty())
                .map(str::to_string)
                .collect();
            group.push(GroupLine {
                name: name.to_string(),
                passwd: pw.to_string(),
                gid,
                members,
                dirty: false,
                raw: line,
            });
        }

        Ok(Self {
            passwd,
            passwd_changed: false,
            group,
            group_changed: false,
            shadow_lines,
            shadow_exists,
            shadow_changed: false,
            gshadow_lines,
            gshadow_exists,
            gshadow_changed: false,
        })
    }

    #[cold]
    fn has_user(&self, name: &str) -> bool {
        self.passwd.iter().any(|p| p.name == name)
    }

    #[cold]
    fn find_group_gid(&self, name: &str) -> Option<u32> {
        self.group
            .iter()
            .find(|g| g.name == name && g.gid != u32::MAX)
            .map(|g| g.gid)
    }

    #[cold]
    fn uid_used(&self, uid: u32) -> bool {
        self.passwd.iter().any(|p| p.uid == uid)
    }

    #[cold]
    fn gid_used(&self, gid: u32) -> bool {
        self.group.iter().any(|g| g.gid == gid)
    }

    #[cold]
    fn alloc_id(&self, range: IdRange, need_uid: bool, need_gid: bool) -> Option<u32> {
        // Allocate downward from max (like systemd-sysusers) to stay above low static IDs.
        for id in (range.min..=range.max).rev() {
            if need_uid && self.uid_used(id) {
                continue;
            }
            if need_gid && self.gid_used(id) {
                continue;
            }
            return Some(id);
        }
        None
    }

    #[cold]
    fn ensure_shadow(&mut self, name: &str) {
        if !self.shadow_exists {
            return;
        }
        let prefix = format!("{name}:");
        if !self.shadow_lines.iter().any(|l| l.starts_with(&prefix)) {
            self.shadow_lines.push(format!("{name}:!*:19000::::::"));
            self.shadow_changed = true;
        }
    }

    #[cold]
    fn ensure_gshadow(&mut self, name: &str) {
        if !self.gshadow_exists {
            return;
        }
        let prefix = format!("{name}:");
        if !self.gshadow_lines.iter().any(|l| l.starts_with(&prefix)) {
            self.gshadow_lines.push(format!("{name}:!::"));
            self.gshadow_changed = true;
        }
    }

    #[cold]
    fn add_group(
        &mut self,
        name: &str,
        gid_spec: Option<&str>,
        range: IdRange,
    ) -> Result<u32, String> {
        if let Some(existing) = self.find_group_gid(name) {
            return Ok(existing);
        }
        let gid = match gid_spec.and_then(|s| s.parse::<u32>().ok()) {
            Some(g) => g,
            None => self.alloc_id(range, false, true).ok_or_else(|| {
                format!(
                    "no free GID in {}..={} for group '{name}'",
                    range.min, range.max
                )
            })?,
        };
        let raw = format!("{name}:x:{gid}:");
        self.group.push(GroupLine {
            name: name.to_string(),
            passwd: "x".to_string(),
            gid,
            members: Vec::new(),
            dirty: false,
            raw,
        });
        self.group_changed = true;
        self.ensure_gshadow(name);
        Ok(gid)
    }

    #[cold]
    fn add_user(
        &mut self,
        name: &str,
        id_spec: Option<&str>,
        gecos: &str,
        home: &str,
        shell: &str,
        range: IdRange,
    ) -> Result<(), String> {
        if self.has_user(name) {
            // Never overwrite existing accounts.
            return Ok(());
        }
        let (uid_spec, gid_spec) = match id_spec {
            Some(s) => match s.split_once(':') {
                Some((u, g)) => (Some(u), Some(g)),
                None => (Some(s), None),
            },
            None => (None, None),
        };
        let uid_req = uid_spec
            .filter(|s| *s != "-")
            .and_then(|s| s.parse::<u32>().ok());
        let gid_req = match gid_spec.filter(|s| *s != "-") {
            Some(g) => Some(match g.parse::<u32>() {
                Ok(n) => n,
                Err(_) => self
                    .find_group_gid(g)
                    .ok_or_else(|| format!("group '{g}' not found for user '{name}'"))?,
            }),
            None => None,
        };

        let existing_grp_gid = if gid_req.is_none() {
            self.find_group_gid(name)
        } else {
            None
        };
        let (uid, gid) = match (uid_req, gid_req, existing_grp_gid) {
            (Some(u), Some(g), _) => (u, g),
            (Some(u), None, Some(g)) => (u, g),
            (Some(u), None, None) => {
                let g = if self.gid_used(u) {
                    self.alloc_id(range, false, true).ok_or_else(|| {
                        format!("no free GID in {}..={} for '{name}'", range.min, range.max)
                    })?
                } else {
                    u
                };
                (u, g)
            }
            (None, Some(g), _) => {
                let u = self.alloc_id(range, true, false).ok_or_else(|| {
                    format!("no free UID in {}..={} for '{name}'", range.min, range.max)
                })?;
                (u, g)
            }
            (None, None, Some(g)) => {
                let u = self.alloc_id(range, true, false).ok_or_else(|| {
                    format!("no free UID in {}..={} for '{name}'", range.min, range.max)
                })?;
                (u, g)
            }
            (None, None, None) => {
                let id = self.alloc_id(range, true, true).ok_or_else(|| {
                    format!(
                        "no free UID/GID pair in {}..={} for '{name}'",
                        range.min, range.max
                    )
                })?;
                (id, id)
            }
        };

        if gid_req.is_none() && self.find_group_gid(name).is_none() {
            let gid_str = format!("{gid}");
            self.add_group(name, Some(&gid_str), range)?;
        }
        if !valid_passwd_field(gecos) || !valid_passwd_field(home) || !valid_passwd_field(shell) {
            return Err(format!("invalid passwd field for user '{name}'"));
        }
        let raw = format!("{name}:x:{uid}:{gid}:{gecos}:{home}:{shell}");
        self.passwd.push(PasswdLine {
            name: name.to_string(),
            uid,
            raw,
        });
        self.passwd_changed = true;
        self.ensure_shadow(name);
        Ok(())
    }

    #[cold]
    fn add_member(&mut self, user: &str, group: &str) {
        if !self.has_user(user) {
            return;
        }
        let Some(g) = self.group.iter_mut().find(|g| g.name == group) else {
            return;
        };
        if !g.members.iter().any(|m| m == user) {
            g.members.push(user.to_string());
            g.dirty = true;
            self.group_changed = true;
            if self.gshadow_exists {
                let prefix = format!("{group}:");
                if let Some(gs) = self
                    .gshadow_lines
                    .iter_mut()
                    .find(|l| l.starts_with(&prefix))
                {
                    if let Some(pos) = gs.rfind(':') {
                        if pos + 1 == gs.len() {
                            gs.push_str(user);
                        } else if !gs[pos + 1..].split(',').any(|m| m == user) {
                            gs.push(',');
                            gs.push_str(user);
                        }
                        self.gshadow_changed = true;
                    }
                }
            }
        }
    }

    #[cold]
    fn render_passwd(&self) -> String {
        let mut s = String::new();
        for p in &self.passwd {
            s.push_str(&p.raw);
            s.push('\n');
        }
        s
    }

    #[cold]
    fn render_group(&self) -> String {
        let mut s = String::new();
        for g in &self.group {
            if g.dirty {
                s.push_str(&format!(
                    "{}:{}:{}:{}",
                    g.name,
                    g.passwd,
                    g.gid,
                    g.members.join(",")
                ));
            } else {
                s.push_str(&g.raw);
            }
            s.push('\n');
        }
        s
    }

    #[cold]
    fn render_lines(lines: &[String]) -> String {
        let mut s = String::new();
        for l in lines {
            s.push_str(l);
            s.push('\n');
        }
        s
    }

    #[cold]
    fn apply_rules(&mut self, rules: &[Rule]) -> Result<(), String> {
        let mut range = IdRange { min: 100, max: 999 };
        for rule in rules {
            match rule {
                Rule::Range { min, max } => {
                    range = IdRange {
                        min: *min,
                        max: *max,
                    };
                }
                Rule::Group { name, id } => {
                    self.add_group(name, id.as_deref(), range)?;
                }
                Rule::User {
                    name,
                    id,
                    gecos,
                    home,
                    shell,
                } => {
                    self.add_user(name, id.as_deref(), gecos, home, shell, range)?;
                }
                Rule::Member { .. } => {}
            }
        }
        for rule in rules {
            if let Rule::Member { user, group } = rule {
                self.add_member(user, group);
            }
        }
        Ok(())
    }

    #[cold]
    fn write_all(&self, root: &str) -> Result<(), String> {
        let etc = format!("{root}/etc");
        let dfd = sys::open_dir_nofollow(sys::AT_FDCWD, etc.as_bytes(), sys::o::RDONLY)
            .map_err(|e| format!("open {etc}: {e}"))?;
        let r = (|| -> Result<(), String> {
            if self.passwd_changed {
                write_atomic(dfd, "passwd", self.render_passwd().as_bytes(), 0o644)?;
            }
            if self.group_changed {
                write_atomic(dfd, "group", self.render_group().as_bytes(), 0o644)?;
            }
            if self.shadow_changed {
                write_atomic(
                    dfd,
                    "shadow",
                    Self::render_lines(&self.shadow_lines).as_bytes(),
                    0o000,
                )?;
            }
            if self.gshadow_changed {
                write_atomic(
                    dfd,
                    "gshadow",
                    Self::render_lines(&self.gshadow_lines).as_bytes(),
                    0o000,
                )?;
            }
            Ok(())
        })();
        sys::close_quiet(dfd);
        r
    }
}

#[cold]
fn write_atomic(etc_dfd: RawFd, name: &str, data: &[u8], default_mode: u32) -> Result<(), String> {
    let mode = match sys::fstatat_in(etc_dfd, name.as_bytes(), sys::AT_SYMLINK_NOFOLLOW) {
        Ok(st) if st.is_regular() => st.mode & 0o777,
        Ok(_) => return Err(format!("/etc/{name} is not a regular file")),
        Err(Errno::NOENT) => default_mode,
        Err(e) => return Err(format!("stat /etc/{name}: {e}")),
    };
    let pid = sys::getpid();
    let mut tmp = String::new();
    let mut fd: Option<RawFd> = None;
    for attempt in 0..32u32 {
        tmp = if attempt == 0 {
            format!(".{name}.tmp.{pid}")
        } else {
            format!(".{name}.tmp.{pid}.{attempt}")
        };
        match sys::openat(
            etc_dfd,
            tmp.as_bytes(),
            sys::o::WRONLY | sys::o::CREAT | sys::o::EXCL | sys::o::NOFOLLOW | sys::o::CLOEXEC,
            mode,
        ) {
            Ok(f) => {
                fd = Some(f);
                break;
            }
            Err(Errno::EXIST) => continue,
            Err(e) => return Err(format!("create /etc/{tmp}: {e}")),
        }
    }
    let Some(fd) = fd else {
        return Err(format!("create /etc/{name} temp file: too many collisions"));
    };

    let wr = (|| -> sys::Res<()> {
        sys::write_all(fd, data)?;
        sys::chmod(fd, mode)?;
        sys::fsync(fd)
    })();
    sys::close_quiet(fd);
    match wr {
        Ok(()) => sys::renameat(etc_dfd, tmp.as_bytes(), etc_dfd, name.as_bytes())
            .map_err(|e| format!("rename /etc/{name}: {e}")),
        Err(e) => {
            let _ = sys::unlinkat(etc_dfd, tmp.as_bytes(), 0);
            Err(format!("write /etc/{name}: {e}"))
        }
    }
}

struct PwdLock {
    fd: RawFd,
}

impl Drop for PwdLock {
    #[cold]
    fn drop(&mut self) {
        if self.fd >= 0 {
            let _ = sys::flock(self.fd, sys::LOCK_UN);
            sys::close_quiet(self.fd);
            self.fd = -1;
        }
    }
}

#[cold]
fn acquire_pwd_lock(root: &str) -> Result<PwdLock, String> {
    let etc = format!("{root}/etc");
    let etc_dfd = sys::open_dir_nofollow(sys::AT_FDCWD, etc.as_bytes(), sys::o::RDONLY)
        .map_err(|e| format!("open {etc}: {e}"))?;
    let lock_res = sys::openat(
        etc_dfd,
        b".pwd.lock",
        sys::o::CREAT | sys::o::RDWR | sys::o::NOFOLLOW | sys::o::CLOEXEC,
        0o600,
    );
    sys::close_quiet(etc_dfd);
    let lfd = lock_res.map_err(|e| format!("open {etc}/.pwd.lock: {e}"))?;
    if let Err(e) = sys::flock(lfd, sys::LOCK_EX) {
        sys::close_quiet(lfd);
        return Err(format!("flock {etc}/.pwd.lock: {e}"));
    }
    Ok(PwdLock { fd: lfd })
}

#[cold]
#[inline(never)]
pub fn run(args: &[&str]) -> i32 {
    let mut root = String::new();
    let mut files: Vec<&str> = Vec::new();
    let mut i = 0;
    while i < args.len() {
        match args[i] {
            "--root" => {
                i += 1;
                let Some(v) = args.get(i) else {
                    print(2, b"graninit: sysusers: --root expects a directory\n");
                    return 2;
                };
                if *v != "/" {
                    root = v.trim_end_matches('/').to_string();
                }
            }
            "-h" | "--help" => {
                print(1, USAGE_BYTES);
                return 0;
            }
            other if other.starts_with('-') => {
                print(
                    2,
                    format!("graninit: sysusers: unknown option '{other}'\n").as_bytes(),
                );
                print(2, USAGE_BYTES);
                return 2;
            }
            file => files.push(file),
        }
        i += 1;
    }

    let paths: Vec<String> = if files.is_empty() {
        builtins::conf_d_files(&root, &SYSUSERS_DIRS)
    } else {
        files.into_iter().map(str::to_string).collect()
    };
    if paths.is_empty() {
        return 0;
    }

    let mut rules = Vec::new();
    for path in &paths {
        match sys::read_file(path.as_bytes(), 1 << 20) {
            Ok(bytes) => {
                let Ok(text) = core::str::from_utf8(&bytes) else {
                    print(
                        2,
                        format!("graninit: sysusers: {path}: invalid UTF-8\n").as_bytes(),
                    );
                    continue;
                };
                match parse_sysusers(text) {
                    Ok(r) => rules.extend(r),
                    Err(e) => print(2, format!("graninit: sysusers: {path}: {e}\n").as_bytes()),
                }
            }
            Err(Errno::NOENT) => {}
            Err(e) => print(2, format!("graninit: sysusers: {path}: {e}\n").as_bytes()),
        }
    }
    if rules.is_empty() {
        return 0;
    }

    let _lock = match acquire_pwd_lock(&root) {
        Ok(l) => l,
        Err(e) => {
            print(2, format!("graninit: sysusers: {e}\n").as_bytes());
            return 1;
        }
    };

    match AcctDb::load(&root) {
        Ok(mut db) => match db.apply_rules(&rules) {
            Ok(()) => match db.write_all(&root) {
                Ok(()) => 0,
                Err(e) => {
                    print(2, format!("graninit: sysusers: {e}\n").as_bytes());
                    1
                }
            },
            Err(e) => {
                print(2, format!("graninit: sysusers: {e}\n").as_bytes());
                1
            }
        },
        Err(e) => {
            print(2, format!("graninit: sysusers: {e}\n").as_bytes());
            1
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn creates_missing_without_overwriting_existing() {
        let t = crate::paths::tests::Tree::new("sysusers");
        t.file(
            "etc/passwd",
            "root:x:0:0:root:/root:/bin/bash\ndbus:x:81:81:Existing Dbus:/:/sbin/nologin\n",
        );
        t.file("etc/group", "root:x:0:\ndbus:x:81:\nwheel:x:10:root\n");
        t.file("etc/shadow", "root:*:19000::::::\ndbus:!*:19000::::::\n");
        t.file("etc/gshadow", "root:::\ndbus:!::\nwheel:::root\n");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let sh_mode = if sys::geteuid() == 0 { 0o000 } else { 0o400 };
            let _ = std::fs::set_permissions(
                format!("{}/etc/shadow", t.root),
                std::fs::Permissions::from_mode(sh_mode),
            );
            let _ = std::fs::set_permissions(
                format!("{}/etc/gshadow", t.root),
                std::fs::Permissions::from_mode(sh_mode),
            );
        }

        t.file(
            "usr/lib/sysusers.d/basic.conf",
            "# system accounts\n\
             g wheel 10\n\
             u dbus 999 \"Should Not Overwrite\" /tmp /bin/sh\n\
             g tss 59\n\
             u tss 59 \"Account used for TPM\" /dev/null /sbin/nologin\n\
             u polkitd - \"PolicyKit daemon\" / /sbin/nologin\n\
             m tss wheel\n",
        );

        assert_eq!(run(&["--root", &t.root]), 0);

        let pw = std::fs::read_to_string(format!("{}/etc/passwd", t.root)).unwrap();
        assert!(
            pw.contains("dbus:x:81:81:Existing Dbus:/:/sbin/nologin\n"),
            "existing user overwritten: {pw}"
        );
        assert!(
            pw.contains("tss:x:59:59:Account used for TPM:/dev/null:/sbin/nologin\n"),
            "{pw}"
        );
        assert!(
            pw.contains("polkitd:x:999:999:PolicyKit daemon:/:/sbin/nologin\n"),
            "{pw}"
        );

        let gr = std::fs::read_to_string(format!("{}/etc/group", t.root)).unwrap();
        assert!(gr.contains("wheel:x:10:root,tss\n"), "{gr}");
        assert!(gr.contains("polkitd:x:999:\n"), "{gr}");

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let expected = if sys::geteuid() == 0 { 0o000 } else { 0o400 };
            let md = std::fs::metadata(format!("{}/etc/shadow", t.root)).unwrap();
            assert_eq!(md.permissions().mode() & 0o777, expected);
            let _ = std::fs::set_permissions(
                format!("{}/etc/shadow", t.root),
                std::fs::Permissions::from_mode(0o600),
            );
            let _ = std::fs::set_permissions(
                format!("{}/etc/gshadow", t.root),
                std::fs::Permissions::from_mode(0o600),
            );
        }
    }

    #[test]
    fn pwd_lock_fails_closed_on_symlink_and_rejects_bad_passwd_fields() {
        let t = crate::paths::tests::Tree::new("sysusers-sec");
        t.file("etc/passwd", "root:x:0:0:root:/root:/bin/bash\n");
        t.file("etc/group", "root:x:0:\n");
        t.file("etc/shadow", "root:*:19000::::::\n");
        t.file("etc/gshadow", "root:::\n");
        std::os::unix::fs::symlink("/tmp/evil-lock", format!("{}/etc/.pwd.lock", t.root)).unwrap();
        t.file("usr/lib/sysusers.d/app.conf", "u app - \"App\" / /sbin/nologin\n");

        // H13: pre-existing symlink at /etc/.pwd.lock must fail closed without touching /etc/passwd.
        assert_eq!(run(&["--root", &t.root]), 1);
        let pw = std::fs::read_to_string(format!("{}/etc/passwd", t.root)).unwrap();
        assert!(!pw.contains("app:"), "wrote passwd unlocked: {pw}");

        // M8: invalid fields (colon / CR / whitespace) rejected cleanly.
        assert!(!valid_acct_name("bad\rname"));
        assert!(!valid_acct_name("bad name"));
        assert!(parse_sysusers("u foo - \"gecos:with:colon\" / /sbin/nologin\n").is_err());
        assert!(parse_sysusers("u foo - \"ok\" \"/home/bad:dir\" /sbin/nologin\n").is_err());
        assert!(parse_sysusers("u foo - \"ok\" / \"/bin/sh\r\"\n").is_err());

        // M8: write_atomic refuses non-regular target and avoids colliding temp file.
        let etc_dfd = sys::open_dir_nofollow(
            sys::AT_FDCWD,
            format!("{}/etc", t.root).as_bytes(),
            sys::o::RDONLY,
        )
        .unwrap();
        let pid = sys::getpid();
        std::os::unix::fs::symlink(
            "/tmp/clobber",
            format!("{}/etc/.passwd.tmp.{pid}", t.root),
        )
        .unwrap();
        assert!(write_atomic(etc_dfd, "passwd", b"root:x:0:0:root:/root:/bin/bash\n", 0o644).is_ok());

        std::os::unix::fs::symlink("/tmp/target", format!("{}/etc/symtarget", t.root)).unwrap();
        assert!(write_atomic(etc_dfd, "symtarget", b"x", 0o644).is_err());
        sys::close_quiet(etc_dfd);
    }
}

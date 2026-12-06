//! `graninit import`: writes graninit units for the system it runs on.
//!
//! It is offline and non-destructive: it only reads the filesystem (under
//! `--root`, `/` by default) and only *creates* files in the output
//! directory, never overwriting one that exists unless asked to. Every program
//! path it writes is absolute and was checked to exist, so a normal boot
//! never searches `$PATH`.
//!
//! What it writes:
//! - `00-early.gran`: fstab, hostname, sysctl, `lo`, kernel modules and the
//!   console keymap/font, with `modprobe`/`loadkeys`/`setfont` paths baked in.
//! - `10-devices.gran`: the device manager (systemd-udevd, eudev or mdev) and
//!   coldplug.
//! - `20-system.gran`: the system D-Bus and elogind, when installed.
//! - `50-<name>.gran`, one per service the current init enables: systemd
//!   `.service` units (Arch, Debian, Ubuntu, Fedora), runit services (Void,
//!   Artix), OpenRC (Alpine, Gentoo) or SysV rc links (Devuan).
//! - `graninit.conf`, if there is none, with the getty program filled in.

use alloc::string::{String, ToString};
use alloc::vec::Vec;

use crate::paths;
use crate::sys;

fn print(fd: sys::RawFd, s: &str) {
    let _ = sys::write_all(fd, s.as_bytes());
}

fn cold_str(b: &'static [u8]) -> &'static str {
    core::str::from_utf8(b).unwrap_or("")
}

/// Help text, kept with this module's code rather than in PID 1's `.rodata`.
#[link_section = ".graninit.cold"]
static USAGE_BYTES: [u8; USAGE.len()] = crate::fmt::const_bytes(USAGE);

const USAGE: &str = "\
usage: graninit import [--user] [--system-defaults] [--root DIR] [--out DIR] [--from SOURCE] [--dry-run] [--force]

Writes graninit units for this system: early boot (fstab, hostname, sysctl,
lo, modules, console), the device manager, D-Bus, and every service the
current init system enables. Existing files are left alone.

  --user             import systemd --user units & D-Bus session services
  --system-defaults  with --user, write to DIR/etc/graninit/user/services.d
  --root DIR         read the system installed under DIR (default /)
  --out DIR          unit directory (default DIR/etc/graninit/services.d)
  --from SOURCE      auto (default), systemd, runit, openrc, sysv, or none
                     (none: only early boot, devices and D-Bus)
  --dry-run          print what would be written instead of writing it
  --force            overwrite files that already exist
";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Source {
    Systemd,
    Runit,
    Openrc,
    Sysv,
}

impl Source {
    fn name(self) -> &'static str {
        match self {
            Source::Systemd => "systemd",
            Source::Runit => "runit",
            Source::Openrc => "OpenRC",
            Source::Sysv => "SysV init",
        }
    }
}

/// A unit being written: its settings are kept apart until rendering so that
/// dependencies on units that will not exist can be dropped.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Spec {
    pub name: String,
    pub comments: Vec<String>,
    pub exec: Vec<String>,
    pub exec_stop: Vec<String>,
    pub oneshot: bool,
    pub needs: Vec<String>,
    pub after: Vec<String>,
    pub before: Vec<String>,
    pub env: Vec<(String, String)>,
    pub env_file: Vec<String>,
    pub create_dirs: Vec<String>,
    /// Optional non-0755 octal mode per entry in `create_dirs`.
    pub create_dir_modes: Vec<String>,
    /// Native `exec_pre` commands.
    pub exec_pre: Vec<Vec<String>>,
    /// Native `exec_post` commands.
    pub exec_post: Vec<Vec<String>>,
    /// Native `exec_reload` command.
    pub exec_reload: Option<Vec<String>>,
    /// Further `key = value` lines, already in TOML.
    pub extras: Vec<String>,
    pub no_boot: bool,
    /// Dependencies that have no graninit counterpart (targets, sockets).
    pub skipped_deps: Vec<String>,
    /// Other services this one pulls in (`Requires=`, `Wants=`).
    pub pulls: Vec<String>,
    /// A milestone (`type = "target"`), not a process.
    pub target: bool,
    /// Pulled in without being needed (`wants = [...]`).
    pub wants: Vec<String>,
}

fn push_unique(v: &mut Vec<String>, s: &str) {
    if !s.is_empty() && !v.iter().any(|x| x == s) {
        v.push(s.to_string());
    }
}

fn set_extra(extras: &mut Vec<String>, key: &str, line: String) {
    extras.retain(|e| {
        let Some(rest) = e.strip_prefix(key) else {
            return true;
        };
        !rest.starts_with(" =")
    });
    extras.push(line);
}

// Byte-level stand-ins for `str::contains(&str)` and `[String]::join`: the
// generic versions would be compiled into PID 1's hot code (see link/cold.ld),
// these live with the rest of this module.

/// `hay` contains `needle`.
fn has(hay: &str, needle: &str) -> bool {
    let (h, n) = (hay.as_bytes(), needle.as_bytes());
    if n.len() > h.len() {
        return false;
    }
    let mut i = 0;
    while i + n.len() <= h.len() {
        if &h[i..i + n.len()] == n {
            return true;
        }
        i += 1;
    }
    false
}

fn join<S: AsRef<str>>(items: &[S], sep: &str) -> String {
    let mut out = String::new();
    for (i, s) in items.iter().enumerate() {
        if i > 0 {
            out.push_str(sep);
        }
        out.push_str(s.as_ref());
    }
    out
}

pub fn toml_quote(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            _ => out.push(c),
        }
    }
    out.push('"');
    out
}

pub fn toml_array(items: &[String]) -> String {
    let mut out = String::from("[");
    for (i, s) in items.iter().enumerate() {
        if i > 0 {
            out.push_str(", ");
        }
        out.push_str(&toml_quote(s));
    }
    out.push(']');
    out
}

/// A valid graninit unit name for `name`.
pub fn clean_name(name: &str) -> String {
    let mut s: String = name
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || matches!(c, '@' | '.' | '_' | '-' | '+') { c } else { '-' })
        .collect();
    while s.starts_with('.') {
        s.remove(0);
    }
    s.truncate(64);
    if s.is_empty() {
        s.push_str("unit");
    }
    s
}

/// Renders `spec` as a `.gran` section. Dependencies for which `known` is
/// false are left out (with a comment): the loader refuses to start a unit
/// that depends on a unit nobody defines.
pub fn render(spec: &Spec, known: &dyn Fn(&str) -> bool) -> String {
    let mut out = String::new();
    for c in &spec.comments {
        out.push_str("# ");
        out.push_str(c);
        out.push('\n');
    }
    let mut dropped: Vec<String> = Vec::new();
    let keep = |list: &[String], dropped: &mut Vec<String>| -> Vec<String> {
        let mut kept = Vec::new();
        for d in list {
            if d != &spec.name && known(d) {
                push_unique(&mut kept, d);
            } else if d != &spec.name && d != "tmpfiles" {
                // (`tmpfiles` is an implicit ordering, only there if the unit is.)
                push_unique(dropped, d);
            }
        }
        kept
    };
    let needs = keep(&spec.needs, &mut dropped);
    let mut after = keep(&spec.after, &mut dropped);
    after.retain(|a| !needs.contains(a));
    let before = keep(&spec.before, &mut dropped);
    // A wanted unit that does not exist is not worth a comment.
    let wants: Vec<String> = spec.wants.iter().filter(|w| *w != &spec.name && known(w)).cloned().collect();
    let mut skipped = spec.skipped_deps.clone();
    for d in dropped {
        push_unique(&mut skipped, &d);
    }
    if !skipped.is_empty() {
        out.push_str("# dependencies with no graninit unit here: ");
        out.push_str(&join(&skipped, ", "));
        out.push('\n');
    }
    out.push_str(&format!("[{}]\n", spec.name));
    if spec.oneshot {
        out.push_str("type = \"oneshot\"\n");
    }
    if spec.target {
        out.push_str("type = \"target\"\n");
    }
    let builtin = spec.extras.iter().any(|e| e.starts_with("builtin ="));
    let placeholder = spec.exec.is_empty() && !builtin && !spec.target;
    if placeholder {
        out.push_str("# TODO: no command could be determined; set exec = [\"/path/to/program\"]\n");
        out.push_str("exec = [\"/bin/false\"]\n");
    } else if !spec.exec.is_empty() {
        out.push_str(&format!("exec = {}\n", toml_array(&spec.exec)));
    }
    if !spec.exec_stop.is_empty() {
        out.push_str(&format!("exec_stop = {}\n", toml_array(&spec.exec_stop)));
    }
    if !spec.exec_pre.is_empty() {
        let cmds: Vec<String> = spec.exec_pre.iter().map(|c| toml_array(c)).collect();
        out.push_str(&format!("exec_pre = [{}]\n", join(&cmds, ", ")));
    }
    if !spec.exec_post.is_empty() {
        let cmds: Vec<String> = spec.exec_post.iter().map(|c| toml_array(c)).collect();
        out.push_str(&format!("exec_post = [{}]\n", join(&cmds, ", ")));
    }
    if let Some(ref rel) = spec.exec_reload {
        out.push_str(&format!("exec_reload = {}\n", toml_array(rel)));
    }
    if !needs.is_empty() {
        out.push_str(&format!("needs = {}\n", toml_array(&needs)));
    }
    if !wants.is_empty() {
        out.push_str(&format!("wants = {}\n", toml_array(&wants)));
    }
    if !after.is_empty() {
        out.push_str(&format!("after = {}\n", toml_array(&after)));
    }
    if !before.is_empty() {
        out.push_str(&format!("before = {}\n", toml_array(&before)));
    }
    match spec.env_file.len() {
        0 => {}
        1 => out.push_str(&format!("env_file = {}\n", toml_quote(&spec.env_file[0]))),
        _ => out.push_str(&format!("env_file = {}\n", toml_array(&spec.env_file))),
    }
    if !spec.env.is_empty() {
        out.push_str("env = { ");
        for (i, (k, v)) in spec.env.iter().enumerate() {
            if i > 0 {
                out.push_str(", ");
            }
            // Keys are bare TOML keys only when they are simple.
            if k.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-') {
                out.push_str(k);
            } else {
                out.push_str(&toml_quote(k));
            }
            out.push_str(" = ");
            out.push_str(&toml_quote(v));
        }
        out.push_str(" }\n");
    }
    if !spec.create_dirs.is_empty() {
        let any_custom = spec.create_dir_modes.iter().any(|m| !m.is_empty() && m != "0755");
        if any_custom {
            let mut items = Vec::with_capacity(spec.create_dirs.len());
            for (i, d) in spec.create_dirs.iter().enumerate() {
                match spec.create_dir_modes.get(i).map(String::as_str) {
                    Some(m) if !m.is_empty() && m != "0755" => {
                        items.push(format!("{{ path = {}, mode = {} }}", toml_quote(d), toml_quote(m)));
                    }
                    _ => items.push(toml_quote(d)),
                }
            }
            out.push_str(&format!("create_dirs = [{}]\n", join(&items, ", ")));
        } else {
            out.push_str(&format!("create_dirs = {}\n", toml_array(&spec.create_dirs)));
        }
    }
    for e in &spec.extras {
        out.push_str(e);
        out.push('\n');
    }
    if spec.no_boot || placeholder {
        out.push_str("boot = false\n");
    }
    out
}

/// The milestones: what `graninit start multi-user.target` brings up, and
/// what `default_target` or `graninit.unit=` on the kernel command line can
/// name. `services` are the imported units (`50-*.gran`).
pub fn target_specs(services: &[String]) -> Vec<Spec> {
    target_specs_with_dm(services, &[])
}

pub fn target_specs_with_dm(boot_services: &[String], dm_services: &[String]) -> Vec<Spec> {
    let t = |name: &str, comment: &str| {
        let mut s = Spec { name: name.into(), target: true, ..Spec::default() };
        s.comments.push(comment.into());
        s.extras.push("boot = false".into());
        s
    };
    let mut local = t("local-fs.target", "the file systems of /etc/fstab are mounted");
    local.after.push("fstab".into());
    let mut basic = t("basic.target", "early boot is over: tmpfiles.d applied");
    basic.wants.push("local-fs.target".into());
    basic.after.push("tmpfiles".into());
    let mut online = t("network-online.target", "the network is up (a default route), or 30 s have passed");
    online.wants.push(NETWORK_ONLINE.into());
    let mut multi = t("multi-user.target", "everything imported, started");
    multi.wants.extend(["basic.target", "udevd", "udev-trigger", "dbus", "elogind", "logind"].map(String::from));
    multi.wants.extend(boot_services.iter().cloned());
    multi.after.push("basic.target".into());
    let mut graphical = t("graphical.target", "multi-user plus a display manager");
    graphical.wants.push("multi-user.target".into());
    for n in boot_services.iter().chain(dm_services.iter()) {
        if ["plasmalogin", "sddm", "gdm", "lightdm", "greetd", "lxdm", "ly"].contains(&n.as_str()) {
            push_unique(&mut graphical.wants, n);
        }
    }
    graphical.after.push("multi-user.target".into());
    vec![local, basic, online, multi, graphical]
}

// ------------------------------------------------------------ shell words

fn sh_safe(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_alphanumeric() || b"/._-+=:,@%".contains(&b))
}

/// `s` as one shell word with no expansion.
pub fn sh_quote(s: &str) -> String {
    if sh_safe(s) {
        return s.to_string();
    }
    let mut out = String::from("'");
    for c in s.chars() {
        if c == '\'' {
            out.push_str("'\\''");
        } else {
            out.push(c);
        }
    }
    out.push('\'');
    out
}

/// A systemd command-line argument as shell text with systemd's variable
/// semantics: a lone `$VAR` splits into words, `${VAR}` (or `$VAR`) inside a
/// word is substituted in place, `$$` is a literal `$`.
fn sh_word(arg: &str) -> String {
    if !arg.contains('$') {
        return sh_quote(arg);
    }
    let lone = arg.strip_prefix('$').is_some_and(|v| !v.is_empty() && v.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_'));
    if lone {
        return arg.to_string();
    }
    let mut out = String::from("\"");
    let mut chars = arg.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '$' if chars.peek() == Some(&'$') => {
                chars.next();
                out.push_str("\\$");
            }
            '"' | '\\' | '`' => {
                out.push('\\');
                out.push(c);
            }
            _ => out.push(c),
        }
    }
    out.push('"');
    out
}

// ------------------------------------------------------------ systemd units

/// One `KEY=value` of a unit file (sections, comments and `\` continuation
/// lines handled).
fn ini_entries(text: &str) -> Vec<(String, String, String)> {
    let mut out = Vec::new();
    let mut section = String::new();
    let mut pending: Option<(String, String)> = None;
    for raw in text.lines() {
        let line = raw.trim();
        if let Some((key, mut value)) = pending.take() {
            if !(line.starts_with('#') || line.starts_with(';')) {
                let (part, more) = match line.strip_suffix('\\') {
                    Some(p) => (p, true),
                    None => (line, false),
                };
                value.push(' ');
                value.push_str(part.trim());
                if more {
                    pending = Some((key, value));
                } else {
                    out.push((section.clone(), key, value));
                }
                continue;
            }
            out.push((section.clone(), key, value));
        }
        if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            section = line[1..line.len() - 1].trim().to_string();
            continue;
        }
        if let Some((k, v)) = line.split_once('=') {
            let v = v.trim();
            match v.strip_suffix('\\') {
                Some(p) => pending = Some((k.trim().to_string(), p.trim().to_string())),
                None => out.push((section.clone(), k.trim().to_string(), v.to_string())),
            }
        }
    }
    if let Some((k, v)) = pending {
        out.push((section, k, v));
    }
    out
}

/// Prefix flags of an `Exec*=` line.
#[derive(Default, Debug, PartialEq, Eq)]
pub struct ExecLine {
    /// `-`: a failure is ignored.
    pub ignore_failure: bool,
    /// `+` / `!`: runs with full root privileges instead of unit's `user`/sandbox.
    pub as_root: bool,
    /// `:`: no variable expansion.
    pub literal: bool,
    pub argv: Vec<String>,
}

/// Splits an `Exec*=` value the way systemd does: prefix characters, then
/// words with `"`/`'` quoting and `\` escapes. `@` (separate argv[0]) drops
/// the second word, which only renamed the process.
pub fn split_exec(raw: &str) -> ExecLine {
    let mut s = raw.trim();
    let mut line = ExecLine::default();
    let mut argv0 = false;
    while let Some(c) = s.chars().next() {
        match c {
            '-' => line.ignore_failure = true,
            ':' => line.literal = true,
            '@' => argv0 = true,
            '+' | '!' | '|' => line.as_root = true,
            _ => break,
        }
        s = &s[1..];
    }
    let mut cur = String::new();
    let mut quote: Option<char> = None;
    let mut in_arg = false;
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        match (quote, c) {
            (_, '\\') => {
                if let Some(n) = chars.next() {
                    cur.push(match n {
                        'n' => '\n',
                        't' => '\t',
                        other => other,
                    });
                }
                in_arg = true;
            }
            (Some(q), c) if c == q => quote = None,
            (Some(_), c) => cur.push(c),
            (None, '"' | '\'') => {
                quote = Some(c);
                in_arg = true;
            }
            (None, c) if c.is_whitespace() => {
                if in_arg {
                    line.argv.push(core::mem::take(&mut cur));
                    in_arg = false;
                }
            }
            (None, c) => {
                cur.push(c);
                in_arg = true;
            }
        }
    }
    if in_arg {
        line.argv.push(cur);
    }
    if argv0 && line.argv.len() >= 2 {
        line.argv.remove(1);
    }
    line
}

/// systemd's own services and what graninit already does itself.
pub fn systemd_skipped(name: &str) -> bool {
    const PREFIXES: [&str; 13] = [
        "systemd-", "getty@", "serial-getty@", "autovt@", "container-getty@", "user@", "user-runtime-dir@", "initrd-", "plymouth", "dracut", "emergency", "rescue", "dbus",
    ];
    // NetworkManager-wait-online is what the generated `network-online` does.
    const NAMES: [&str; 9] = ["console-getty", "kmod-static-nodes", "ldconfig", "udev", "debug-shell", "sulogin", "NetworkManager-wait-online", "selinux-autorelabel", "selinux-autorelabel-mark"];
    PREFIXES.iter().any(|p| name.starts_with(p)) || NAMES.contains(&name)
}

/// The oneshot that stands in for `network-online.target`.
pub const NETWORK_ONLINE: &str = "network-online";

/// Maps a systemd dependency to the graninit unit name it corresponds to.
/// `Err` holds the name of a dependency with no counterpart.
pub fn map_systemd_dep(dep: &str) -> Result<String, String> {
    let core = |n: &str| Ok(n.to_string());
    match dep {
        "local-fs.target" | "local-fs-pre.target" | "swap.target" | "systemd-remount-fs.service" => core("fstab"),
        "sysinit.target" | "basic.target" | "systemd-tmpfiles-setup.service" | "systemd-tmpfiles-setup-dev.service" => core("tmpfiles"),
        "dbus.service" | "dbus.socket" | "dbus-broker.service" | "messagebus.service" => core("dbus"),
        "systemd-udevd.service" | "systemd-udevd-control.socket" | "systemd-udevd-kernel.socket" => core("udevd"),
        "systemd-udev-trigger.service" | "systemd-udev-settle.service" => core("udev-trigger"),
        "systemd-sysctl.service" => core("sysctl"),
        "systemd-modules-load.service" => core("modules"),
        "systemd-vconsole-setup.service" => core("vconsole-keymap"),
        "systemd-logind.service" => core("elogind"),
        "network-online.target" | "systemd-networkd-wait-online.service" | "NetworkManager-wait-online.service" => core(NETWORK_ONLINE),
        _ => match dep.strip_suffix(".service") {
            Some(n) if !n.ends_with('@') => Ok(clean_name(n)),
            _ => Err(dep.to_string()),
        },
    }
}

struct SpecCtx {
    hostname: String,
    machine_id: String,
    user: String,
    uid: String,
    group: String,
    gid: String,
    home: String,
    preserve_user_specs: bool,
}

impl Default for SpecCtx {
    fn default() -> Self {
        Self {
            hostname: "localhost".into(),
            machine_id: String::new(),
            user: "root".into(),
            uid: "0".into(),
            group: "root".into(),
            gid: "0".into(),
            home: "/root".into(),
            preserve_user_specs: false,
        }
    }
}

fn build_spec_ctx(root: &str, text: &str) -> SpecCtx {
    let mut ctx = SpecCtx::default();
    if let Ok(b) = sys::read_file(paths::under(root, "/etc/hostname").as_bytes(), 256) {
        let s = String::from_utf8_lossy(&b).trim().to_string();
        if !s.is_empty() {
            ctx.hostname = s;
        }
    }
    if let Ok(b) = sys::read_file(paths::under(root, "/etc/machine-id").as_bytes(), 256) {
        ctx.machine_id = String::from_utf8_lossy(&b).trim().to_string();
    }
    let mut want_user: Option<String> = None;
    let mut want_group: Option<String> = None;
    for (sec, k, v) in ini_entries(text) {
        if sec == "Service" && k == "User" && !v.is_empty() {
            want_user = Some(v);
        } else if sec == "Service" && k == "Group" && !v.is_empty() {
            want_group = Some(v);
        }
    }
    if let Some(ref u) = want_user {
        ctx.user = u.clone();
        if let Ok(pw) = sys::read_file(paths::under(root, "/etc/passwd").as_bytes(), 1 << 20) {
            let txt = String::from_utf8_lossy(&pw);
            if let Some(line) = txt.lines().find(|l| l.split(':').next() == Some(u.as_str())) {
                let cols: Vec<&str> = line.split(':').collect();
                if cols.len() >= 6 {
                    ctx.uid = cols[2].to_string();
                    ctx.gid = cols[3].to_string();
                    if !cols[5].is_empty() {
                        ctx.home = cols[5].to_string();
                    }
                }
            }
        }
    }
    if let Some(ref g) = want_group {
        ctx.group = g.clone();
        if let Ok(gr) = sys::read_file(paths::under(root, "/etc/group").as_bytes(), 1 << 20) {
            let txt = String::from_utf8_lossy(&gr);
            if let Some(line) = txt.lines().find(|l| l.split(':').next() == Some(g.as_str())) {
                if let Some(gid) = line.split(':').nth(2) {
                    ctx.gid = gid.to_string();
                }
            }
        }
    } else if want_user.is_some() {
        ctx.group = ctx.user.clone();
    }
    ctx
}

/// Replaces unit specifiers (`%i`, `%n`, `%S`, `%C`, `%L`, `%E`, `%T`, `%V`, `%H`, `%m`, `%u`, `%U`, `%g`, `%G`, `%h`, `%t`) in `value`.
fn specifiers_ctx(value: &str, unit: &str, instance: Option<&str>, ctx: &SpecCtx) -> String {
    if !value.contains('%') {
        return value.to_string();
    }
    let stem = unit.strip_suffix(".service").unwrap_or(unit);
    let prefix = stem.split('@').next().unwrap_or(stem);
    let inst = instance.unwrap_or("");
    let mut out = String::with_capacity(value.len());
    let mut chars = value.chars();
    while let Some(c) = chars.next() {
        if c != '%' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some('i') => out.push_str(inst),
            Some('I') => out.push_str(&inst.replace('-', "/")),
            Some('n') => out.push_str(unit),
            Some('N') => out.push_str(stem),
            Some('p') | Some('P') => out.push_str(prefix),
            Some('t') => out.push_str(if ctx.preserve_user_specs { "%t" } else { "/run" }),
            Some('S') => out.push_str(if ctx.preserve_user_specs { "%h/.local/state" } else { "/var/lib" }),
            Some('C') => out.push_str(if ctx.preserve_user_specs { "%h/.cache" } else { "/var/cache" }),
            Some('L') => out.push_str(if ctx.preserve_user_specs { "%h/.local/state" } else { "/var/log" }),
            Some('E') => out.push_str(if ctx.preserve_user_specs { "%h/.config" } else { "/etc" }),
            Some('T') => out.push_str("/tmp"),
            Some('V') => out.push_str("/var/tmp"),
            Some('H') => out.push_str(&ctx.hostname),
            Some('m') => out.push_str(&ctx.machine_id),
            Some('u') => out.push_str(if ctx.preserve_user_specs { "%u" } else { &ctx.user }),
            Some('U') => out.push_str(if ctx.preserve_user_specs { "%U" } else { &ctx.uid }),
            Some('g') => out.push_str(&ctx.group),
            Some('G') => out.push_str(&ctx.gid),
            Some('h') => out.push_str(if ctx.preserve_user_specs { "%h" } else { &ctx.home }),
            Some('%') => out.push_str(if ctx.preserve_user_specs { "%%" } else { "%" }),
            Some(other) => {
                out.push('%');
                out.push(other);
            }
            None => out.push('%'),
        }
    }
    out
}



fn signal_name(v: &str) -> Option<&'static str> {
    let v = v.trim().trim_start_matches("SIG");
    ["HUP", "INT", "QUIT", "USR1", "USR2", "TERM"].into_iter().find(|s| *s == v)
}

fn limit_line(key: &str, v: &str) -> Option<String> {
    if v.eq_ignore_ascii_case("infinity") || v.eq_ignore_ascii_case("unlimited") {
        Some(format!("{key} = \"unlimited\""))
    } else {
        // `soft:hard` → the hard limit (graninit sets both to one value).
        let v = v.rsplit(':').next().unwrap_or(v);
        v.parse::<u64>().ok().map(|n| format!("{key} = {n}"))
    }
}

pub fn map_on_calendar(v: &str) -> Option<String> {
    let s = v.trim();
    match s.to_ascii_lowercase().as_str() {
        "hourly" => return Some("@hourly".into()),
        "daily" => return Some("@daily".into()),
        "weekly" => return Some("@weekly".into()),
        "monthly" => return Some("@monthly".into()),
        "minutely" => return Some("* * * * *".into()),
        _ => {}
    }
    // systemd.time(7): [WEEKDAYS] [YYYY-MM-DD] [HH:MM[:SS]] [UTC], with
    // `,` lists, `..` ranges and `/` steps. Seconds must be 0 (cron has
    // minutes), the year `*`.
    let mut words: Vec<&str> = s.split_ascii_whitespace().collect();
    if words.last().is_some_and(|w| w.eq_ignore_ascii_case("utc")) {
        words.pop();
    }
    let mut dow = String::from("*");
    let (mut dom, mut month) = (String::from("*"), String::from("*"));
    let (mut hour, mut minute) = (String::from("0"), String::from("0"));
    let mut i = 0;
    if let Some(w) = words.first().filter(|w| w.as_bytes()[0].is_ascii_alphabetic()) {
        dow = calendar_weekdays(w)?;
        i = 1;
    }
    if let Some(w) = words.get(i).filter(|w| !w.contains(':')) {
        let parts: Vec<&str> = w.split('-').collect();
        let (y, m, d) = match parts.as_slice() {
            [y, m, d] => (*y, *m, *d),
            [m, d] => ("*", *m, *d),
            _ => return None,
        };
        if y != "*" {
            return None;
        }
        month = calendar_field(m, 1, 12)?;
        dom = calendar_field(d, 1, 31)?;
        i += 1;
    }
    if let Some(w) = words.get(i) {
        let parts: Vec<&str> = w.split(':').collect();
        let (h, m, sec) = match parts.as_slice() {
            [h, m] => (*h, *m, "0"),
            [h, m, sec] => (*h, *m, *sec),
            _ => return None,
        };
        if sec.parse::<u32>().ok()? != 0 {
            return None;
        }
        hour = calendar_field(h, 0, 23)?;
        minute = calendar_field(m, 0, 59)?;
        i += 1;
    }
    if i != words.len() || i == 0 {
        return None;
    }
    Some(format!("{minute} {hour} {dom} {month} {dow}"))
}

/// A numeric calendar component (`*`, `5`, `06,18`, `8..17`, `0/15`) as a
/// cron field.
fn calendar_field(v: &str, min: u32, max: u32) -> Option<String> {
    if v == "*" {
        return Some("*".into());
    }
    let num = |s: &str| s.parse::<u32>().ok().filter(|n| (min..=max).contains(n));
    let mut out = Vec::new();
    for item in v.split(',') {
        let (range, step) = match item.split_once('/') {
            Some((r, st)) => (r, Some(st.parse::<u32>().ok().filter(|&n| n > 0)?)),
            None => (item, None),
        };
        let mut c = match range.split_once("..") {
            _ if range == "*" => "*".to_string(),
            Some((a, b)) => format!("{}-{}", num(a)?, num(b)?),
            None => num(range)?.to_string(),
        };
        if let Some(st) = step {
            c = format!("{c}/{st}");
        }
        out.push(c);
    }
    Some(join(&out, ","))
}

/// `Mon..Fri,Sun` as a cron day-of-week list (Sunday 0, ranges spelled out).
fn calendar_weekdays(v: &str) -> Option<String> {
    const DAYS: [&str; 7] = ["sunday", "monday", "tuesday", "wednesday", "thursday", "friday", "saturday"];
    // `Mon` or `Monday`, any case.
    let day = |s: &str| {
        let s = s.to_ascii_lowercase();
        DAYS.iter().position(|d| s == *d || (s.len() == 3 && d.starts_with(s.as_str()))).map(|n| n as u32)
    };
    let mut days: Vec<u32> = Vec::new();
    for item in v.split(',') {
        match item.split_once("..") {
            Some((a, b)) => {
                // Monday-based, as systemd counts: Fri..Sun is Fri, Sat, Sun.
                let (a, b) = ((day(a)? + 6) % 7, (day(b)? + 6) % 7);
                if a > b {
                    return None;
                }
                days.extend((a..=b).map(|d| (d + 1) % 7));
            }
            None => days.push(day(item)?),
        }
    }
    let list: Vec<String> = days.iter().map(|d| d.to_string()).collect();
    Some(join(&list, ","))
}

/// Where a program in a unit file really is: absolute paths are kept (and
/// reported if missing), bare names are looked up under `root`.
fn resolve_program(root: &str, prog: &str, notes: &mut Vec<String>) -> String {
    if prog.starts_with('/') {
        if !paths::is_executable_in(root, prog) {
            notes.push(format!("{prog} is not installed"));
        }
        return prog.to_string();
    }
    match paths::find(root, &[prog]) {
        Some(p) => p,
        None => {
            notes.push(format!("{prog} not found in the standard directories"));
            prog.to_string()
        }
    }
}

fn user_exists(root: &str, user: &str) -> bool {
    match sys::read_file(paths::under(root, "/etc/passwd").as_bytes(), 4 << 20) {
        Ok(text) => text.split(|&b| b == b'\n').any(|l| l.split(|&b| b == b':').next() == Some(user.as_bytes())),
        Err(_) => true, // cannot tell: let `graninit check` judge
    }
}

/// An `Exec*=` line as one line of shell.
fn shell_line(l: &ExecLine) -> String {
    let words: Vec<String> = l.argv.iter().map(|a| if l.literal { sh_quote(a) } else { sh_word(a) }).collect();
    join(&words, " ")
}

/// Converts a systemd service (plus optional timer) into a [`Spec`].
///
/// `unit` is the full unit name (`foo.service`, or `foo@bar.service` for an
/// instance of a template), `text` its file with drop-ins appended. `root` is
/// used to resolve programs and check users (`""` skips nothing: paths are
/// resolved against the live system).
pub fn parse_systemd(unit: &str, text: &str, timer: Option<&str>, root: &str, sh: &str) -> Spec {
    parse_systemd_mode(unit, text, timer, root, sh, false)
}

fn parse_systemd_mode(unit: &str, text: &str, timer: Option<&str>, root: &str, sh: &str, user_mode: bool) -> Spec {
    let stem = unit.strip_suffix(".service").unwrap_or(unit);
    let instance = stem.split_once('@').map(|(_, i)| i).filter(|i| !i.is_empty());
    let mut sctx = build_spec_ctx(root, text);
    sctx.preserve_user_specs = user_mode;
    let mut spec = Spec { name: clean_name(stem), ..Spec::default() };
    let mut description: Option<String> = None;
    let mut ty = String::from("simple");
    let mut pre: Vec<ExecLine> = Vec::new();
    let mut main: Vec<ExecLine> = Vec::new();
    let mut post: Vec<ExecLine> = Vec::new();
    let mut reload: Vec<ExecLine> = Vec::new();
    let mut stop: Vec<ExecLine> = Vec::new();
    let mut restart: Option<String> = None;
    let mut user: Option<String> = None;
    let mut default_deps = true;
    let mut dynamic_user = false;
    let mut pid_file: Option<String> = None;
    let mut bus_name: Option<String> = None;
    let mut cond_paths: Vec<String> = Vec::new();
    let mut dir_entries: Vec<(usize, String)> = Vec::new();
    let mut dir_modes: [String; 5] = [
        "0755".into(),
        "0755".into(),
        "0755".into(),
        "0755".into(),
        "0755".into(),
    ];
    let mut ignored: Vec<String> = Vec::new();
    let mut notes: Vec<String> = Vec::new();
    let mut start_timeout: Option<u64> = None;
    let mut ro_paths: Vec<String> = Vec::new();
    let mut rw_paths: Vec<String> = Vec::new();
    let mut cap_bounding: Option<Vec<String>> = None;
    let mut cap_ambient: Option<Vec<String>> = None;

    let dep = |spec: &mut Spec, list: u8, v: &str| {
        for tok in v.split_ascii_whitespace() {
            let tok = specifiers_ctx(tok, unit, instance, &sctx);
            match map_systemd_dep(&tok) {
                Ok(name) => {
                    let dst = match list {
                        // Not reaching the network within the timeout must not
                        // fail the unit (in systemd the target is reached
                        // even when its wait-online service fails): order only.
                        0 if name == NETWORK_ONLINE => &mut spec.after,
                        0 => &mut spec.needs,
                        1 => &mut spec.after,
                        _ => &mut spec.before,
                    };
                    push_unique(dst, &name);
                }
                Err(other) => push_unique(&mut spec.skipped_deps, &other),
            }
        }
    };

    for (section, key, raw) in ini_entries(text) {
        let v = specifiers_ctx(&raw, unit, instance, &sctx);
        let v = v.as_str();
        match (section.as_str(), key.as_str()) {
            ("Unit", "Description") => description = Some(v.to_string()),
            ("Unit", "Requires") | ("Unit", "BindsTo") | ("Unit", "Requisite") => {
                dep(&mut spec, 0, v);
                for t in v.split_ascii_whitespace().filter(|t| t.ends_with(".service")) {
                    push_unique(&mut spec.pulls, t);
                }
            }
            ("Unit", "Wants") => {
                // Pulls the other service in, without ordering.
                for t in v.split_ascii_whitespace() {
                    if t.ends_with(".service") {
                        push_unique(&mut spec.pulls, t);
                    } else if map_systemd_dep(t).is_err() {
                        push_unique(&mut spec.skipped_deps, t);
                    }
                }
            }
            ("Unit", "After") => dep(&mut spec, 1, v),
            ("Unit", "Before") => dep(&mut spec, 2, v),
            ("Unit", "DefaultDependencies") => default_deps = !matches!(v, "no" | "false" | "0"),
            ("Unit", "ConditionPathExists") => {
                if v.is_empty() {
                    cond_paths.clear();
                } else {
                    let path_part = v.strip_prefix('!').unwrap_or(v);
                    if path_part.starts_with('/') {
                        push_unique(&mut cond_paths, v);
                    } else {
                        push_unique(&mut ignored, "ConditionPathExists");
                    }
                }
            }
            ("Unit", "ConditionPathIsDirectory") => {
                let (negate, path) = match v.strip_prefix('!') {
                    Some(p) => (true, p),
                    None => (false, v),
                };
                if path.starts_with('/') {
                    let p = paths::under(root, path);
                    let holds = matches!(sys::stat(p.as_bytes()), Ok(s) if s.is_dir());
                    if holds == negate {
                        spec.no_boot = true;
                        notes.push(format!("{key}={v} does not hold here, so it does not start at boot"));
                    }
                }
            }
            ("Unit", "ConditionVirtualization") => {
                let mapped = match v.trim().to_ascii_lowercase().as_str() {
                    "yes" | "true" | "1" => Some("condition_virtualization = true"),
                    "no" | "false" | "0" => Some("condition_virtualization = false"),
                    "vm" | "kvm" | "qemu" | "bochs" | "xen" | "vmware" | "microsoft" | "oracle" => {
                        Some("condition_virtualization = \"vm\"")
                    }
                    "container" | "systemd-nspawn" | "lxc" | "docker" | "podman" => {
                        Some("condition_virtualization = \"container\"")
                    }
                    _ => None,
                };
                if let Some(line) = mapped {
                    spec.extras.retain(|e| !e.starts_with("condition_virtualization ="));
                    spec.extras.push(line.into());
                } else {
                    push_unique(&mut ignored, "ConditionVirtualization");
                }
            }
            ("Unit", "ConditionSecurity") => {
                if v == "!selinux" {
                    push_unique(&mut cond_paths, "!/sys/fs/selinux/enforce");
                } else if v == "selinux" {
                    push_unique(&mut cond_paths, "/sys/fs/selinux/enforce");
                } else {
                    push_unique(&mut ignored, "ConditionSecurity");
                }
            }
            ("Unit", "ConditionKernelCommandLine") => {
                let (negate, tok) = match v.strip_prefix('!') {
                    Some(t) => (true, t),
                    None => (false, v),
                };
                let cmdline = sys::read_file(b"/proc/cmdline", 4096)
                    .map(|b| String::from_utf8_lossy(&b).into_owned())
                    .unwrap_or_default();
                let holds = cmdline.split_ascii_whitespace().any(|w| w == tok || w.split_once('=').is_some_and(|(k, _)| k == tok));
                if holds == negate {
                    spec.no_boot = true;
                    notes.push(format!("ConditionKernelCommandLine={v} does not hold here, so it does not start at boot"));
                }
            }
            ("Unit", k) if k.starts_with("Condition") || k.starts_with("Assert") => push_unique(&mut ignored, k),
            ("Service", "Type") => ty = v.to_string(),
            ("Service", "PIDFile") => {
                if v.starts_with('/') {
                    pid_file = Some(crate::config::legacy_run_alias(v).unwrap_or_else(|| v.to_string()));
                }
            }
            ("Service", "BusName") => {
                if !v.is_empty() {
                    bus_name = Some(v.to_string());
                }
            }
            ("Service", "ExecStartPre") => {
                if v.is_empty() {
                    pre.clear();
                } else {
                    pre.push(split_exec(v));
                }
            }
            ("Service", "ExecStart") => {
                if v.is_empty() {
                    main.clear();
                } else {
                    main.push(split_exec(v));
                }
            }
            ("Service", "ExecStartPost") => {
                if v.is_empty() {
                    post.clear();
                } else {
                    post.push(split_exec(v));
                }
            }
            ("Service", "ExecReload") => {
                if v.is_empty() {
                    reload.clear();
                } else {
                    reload.push(split_exec(v));
                }
            }
            ("Service", "ExecStop") => {
                if v.is_empty() {
                    stop.clear();
                } else {
                    stop.push(split_exec(v));
                }
            }
            ("Service", "ExecStopPost") => push_unique(&mut ignored, &key),
            ("Service", "WorkingDirectory") => {
                let d = v.trim_start_matches('-');
                if d.starts_with('/') {
                    set_extra(&mut spec.extras, "chdir", format!("chdir = {}", toml_quote(d)));
                }
            }
            ("Service", "User") => user = Some(v.to_string()),
            ("Service", "Group") => set_extra(&mut spec.extras, "group", format!("group = {}", toml_quote(v))),
            ("Service", "DynamicUser") => dynamic_user = matches!(v, "yes" | "true" | "1"),
            ("Service", "UMask") => set_extra(&mut spec.extras, "umask", format!("umask = {}", toml_quote(v))),
            ("Service", "Nice") => {
                if let Ok(n) = v.parse::<i32>() {
                    set_extra(&mut spec.extras, "nice", format!("nice = {n}"));
                }
            }
            ("Service", "OOMScoreAdjust") => {
                if let Ok(n) = v.parse::<i32>() {
                    set_extra(&mut spec.extras, "oom_score_adj", format!("oom_score_adj = {n}"));
                }
            }
            ("Service", "Environment") => {
                for tok in split_exec(v).argv {
                    if let Some((k, val)) = tok.split_once('=') {
                        spec.env.retain(|(ek, _)| ek != k);
                        spec.env.push((k.to_string(), val.to_string()));
                    }
                }
            }
            ("Service", "EnvironmentFile") => {
                if v.is_empty() {
                    spec.env_file.clear();
                } else {
                    for f in v.split_ascii_whitespace() {
                        push_unique(&mut spec.env_file, f);
                    }
                }
            }
            ("Service", "Restart") => restart = Some(v.to_string()),
            ("Service", "RestartSec") => {
                if let Some(ns) = crate::config::parse_duration_ns(v) {
                    set_extra(&mut spec.extras, "restart_delay_ms", format!("restart_delay_ms = {}", ns / 1_000_000));
                }
            }
            ("Service", "TimeoutStopSec") | ("Service", "TimeoutSec") => {
                if let Some(ns) = crate::config::parse_duration_ns(v) {
                    set_extra(&mut spec.extras, "stop_timeout_ms", format!("stop_timeout_ms = {}", ns / 1_000_000));
                }
                if key == "TimeoutSec" {
                    start_timeout = crate::config::parse_duration_ns(v);
                }
            }
            ("Service", "TimeoutStartSec") => start_timeout = crate::config::parse_duration_ns(v),
            ("Service", "KillSignal") => match signal_name(v) {
                Some(s) => set_extra(&mut spec.extras, "stop_signal", format!("stop_signal = \"{s}\"")),
                None => notes.push(format!("KillSignal={v} has no graninit equivalent")),
            },
            ("Service", "KillMode") => match v {
                "process" => set_extra(&mut spec.extras, "kill_mode", "kill_mode = \"process\"".into()),
                "control-group" | "cgroup" => set_extra(&mut spec.extras, "kill_mode", "kill_mode = \"cgroup\"".into()),
                "mixed" => set_extra(&mut spec.extras, "kill_mode", "kill_mode = \"mixed\"".into()),
                _ => {}
            },
            ("Service", "StandardOutput") => match v.split(':').next().unwrap_or("") {
                "null" => set_extra(&mut spec.extras, "output", "output = \"null\"".into()),
                "tty" | "journal+console" | "kmsg+console" | "syslog+console" => set_extra(&mut spec.extras, "output", "output = \"console\"".into()),
                _ => {}
            },
            ("Service", "MemoryMax") | ("Service", "MemoryLimit") => {
                set_extra(&mut spec.extras, "memory_max", format!("memory_max = {}", toml_quote(if v == "infinity" { "max" } else { v })))
            }
            ("Service", "MemoryHigh") => set_extra(&mut spec.extras, "memory_high", format!("memory_high = {}", toml_quote(if v == "infinity" { "max" } else { v }))),
            ("Service", "CPUQuota") => set_extra(&mut spec.extras, "cpu_quota", format!("cpu_quota = {}", toml_quote(v))),
            ("Service", "CPUWeight") => {
                if let Ok(n) = v.parse::<u32>() {
                    set_extra(&mut spec.extras, "cpu_weight", format!("cpu_weight = {n}"));
                }
            }
            ("Service", "TasksMax") => match v {
                "infinity" => set_extra(&mut spec.extras, "pids_max", "pids_max = \"max\"".into()),
                n if n.parse::<u64>().is_ok() => set_extra(&mut spec.extras, "pids_max", format!("pids_max = {n}")),
                _ => push_unique(&mut ignored, "TasksMax"),
            },
            ("Service", "Delegate") => {
                if matches!(v, "yes" | "true" | "1") {
                    set_extra(&mut spec.extras, "cgroup_delegate", "cgroup_delegate = true".into());
                }
            }
            ("Service", "LimitNOFILE") => {
                if let Some(l) = limit_line("limit_nofile", v) {
                    set_extra(&mut spec.extras, "limit_nofile", l);
                }
            }
            ("Service", "LimitNPROC") => {
                if let Some(l) = limit_line("limit_nproc", v) {
                    set_extra(&mut spec.extras, "limit_nproc", l);
                }
            }
            ("Service", "LimitMEMLOCK") => {
                if let Some(l) = limit_line("limit_memlock", v) {
                    set_extra(&mut spec.extras, "limit_memlock", l);
                }
            }
            ("Service", "LimitCORE") => {
                if let Some(l) = limit_line("limit_core", v) {
                    set_extra(&mut spec.extras, "limit_core", l);
                }
            }
            ("Service", "LimitAS") => {
                if let Some(l) = limit_line("limit_as", v) {
                    set_extra(&mut spec.extras, "limit_as", l);
                }
            }
            ("Service", k @ ("RuntimeDirectory" | "StateDirectory" | "CacheDirectory" | "LogsDirectory" | "ConfigurationDirectory")) => {
                let (cat, base) = if sctx.preserve_user_specs {
                    match k {
                        "RuntimeDirectory" => (0, "%t"),
                        "StateDirectory" => (1, "%h/.local/state"),
                        "CacheDirectory" => (2, "%h/.cache"),
                        "LogsDirectory" => (3, "%h/.local/state"),
                        _ => (4, "%h/.config"),
                    }
                } else {
                    match k {
                        "RuntimeDirectory" => (0, "/run"),
                        "StateDirectory" => (1, "/var/lib"),
                        "CacheDirectory" => (2, "/var/cache"),
                        "LogsDirectory" => (3, "/var/log"),
                        _ => (4, "/etc"),
                    }
                };
                if v.is_empty() {
                    dir_entries.retain(|(c, _)| *c != cat);
                } else {
                    for d in v.split_ascii_whitespace() {
                        let d = d.split(':').next().unwrap_or(d).trim_matches('/');
                        if !d.is_empty() && !d.split('/').any(|c| c == "..") {
                            let path = format!("{base}/{d}");
                            let norm = crate::config::legacy_run_alias(&path).unwrap_or(path);
                            if !dir_entries.iter().any(|(_, existing)| existing == &norm) {
                                dir_entries.push((cat, norm));
                            }
                        }
                    }
                }
            }
            ("Service", k @ ("RuntimeDirectoryMode" | "StateDirectoryMode" | "CacheDirectoryMode" | "LogsDirectoryMode" | "ConfigurationDirectoryMode")) => {
                let cat = match k {
                    "RuntimeDirectoryMode" => 0,
                    "StateDirectoryMode" => 1,
                    "CacheDirectoryMode" => 2,
                    "LogsDirectoryMode" => 3,
                    _ => 4,
                };
                let s = v.trim();
                if !s.is_empty() && s.len() <= 4 && s.bytes().all(|b| (b'0'..=b'7').contains(&b)) {
                    dir_modes[cat] = format!("{s:0>4}");
                }
            }
            ("Service", "NoNewPrivileges") => {
                if matches!(v, "yes" | "true" | "1" | "on") {
                    set_extra(&mut spec.extras, "no_new_privs", "no_new_privs = true".into());
                } else if matches!(v, "no" | "false" | "0" | "off") {
                    set_extra(&mut spec.extras, "no_new_privs", "no_new_privs = false".into());
                }
            }
            ("Service", "PrivateTmp") => {
                if matches!(v, "yes" | "true" | "1" | "on") {
                    set_extra(&mut spec.extras, "private_tmp", "private_tmp = true".into());
                }
            }
            ("Service", "ProtectSystem") => match v {
                "yes" | "true" | "1" | "on" => set_extra(&mut spec.extras, "protect_system", "protect_system = true".into()),
                "full" => set_extra(&mut spec.extras, "protect_system", "protect_system = \"full\"".into()),
                "strict" => set_extra(&mut spec.extras, "protect_system", "protect_system = \"strict\"".into()),
                _ => {}
            },
            ("Service", k @ ("ReadOnlyPaths" | "ReadWritePaths")) => {
                let dst = if k == "ReadOnlyPaths" { &mut ro_paths } else { &mut rw_paths };
                if v.trim().is_empty() {
                    dst.clear();
                } else {
                    for p in v.split_ascii_whitespace() {
                        let p = p.trim_start_matches(['-', '+']);
                        if p.starts_with('/') && !p.contains('%') && !p.contains('$') {
                            push_unique(dst, p);
                        } else {
                            push_unique(&mut ignored, k);
                        }
                    }
                }
            }
            ("Service", k @ ("CapabilityBoundingSet" | "AmbientCapabilities")) => {
                let slot = if k == "CapabilityBoundingSet" { &mut cap_bounding } else { &mut cap_ambient };
                if v.trim().is_empty() {
                    // Empty assignment resets the list (for CapabilityBoundingSet this means drop all).
                    *slot = if k == "CapabilityBoundingSet" { Some(Vec::new()) } else { None };
                } else {
                    let (invert, list) = match v.trim().strip_prefix('~') {
                        Some(rest) => (true, rest),
                        None => (false, v.trim()),
                    };
                    let mut named: Vec<String> = Vec::new();
                    for c in list.split_ascii_whitespace() {
                        if crate::config::capability_bit(c).is_some() {
                            push_unique(&mut named, &c.to_ascii_uppercase());
                        } else {
                            push_unique(&mut ignored, k);
                        }
                    }
                    let caps: Vec<String> = if invert {
                        crate::config::capability_names()
                            .into_iter()
                            .filter(|n| !named.iter().any(|x| x.trim_start_matches("CAP_") == n.trim_start_matches("CAP_")))
                            .collect()
                    } else {
                        named
                    };
                    let acc = slot.get_or_insert_with(Vec::new);
                    for c in caps {
                        push_unique(acc, &c);
                    }
                }
            }
            ("Service", "WatchdogSec") => match crate::config::parse_duration_ns(v) {
                Some(ns) if ns >= 100_000_000 => set_extra(&mut spec.extras, "watchdog_ms", format!("watchdog_ms = {}", ns / 1_000_000)),
                Some(0) => {}
                _ => push_unique(&mut ignored, "WatchdogSec"),
            },
            ("Service", k) => push_unique(&mut ignored, k),
            _ => {}
        }
    }

    // Timers become `cron`/`every` on the service itself.
    if let Some(timer) = timer {
        let mut scheduled = false;
        let mut persistent = false;
        for (section, k, v) in ini_entries(timer) {
            if section != "Timer" {
                continue;
            }
            match k.as_str() {
                "OnUnitActiveSec" | "OnActiveSec" | "OnUnitInactiveSec" if !scheduled => match crate::config::parse_duration_ns(&v) {
                    Some(_) => {
                        spec.extras.push(format!("every = {}", toml_quote(&v)));
                        scheduled = true;
                    }
                    None => notes.push(format!("timer {k}={v} cannot be mapped")),
                },
                "OnCalendar" if !scheduled => match map_on_calendar(&v) {
                    Some(c) => {
                        spec.extras.push(format!("cron = {}", toml_quote(&c)));
                        // Local time, as in systemd, unless the timer says UTC.
                        if v.trim().to_ascii_lowercase().ends_with("utc") {
                            spec.extras.push("timezone = \"utc\"".into());
                        }
                        scheduled = true;
                    }
                    None => notes.push(format!("timer OnCalendar={v} has no 5-field cron equivalent")),
                },
                "OnBootSec" | "OnStartupSec" => spec.extras.push("on_boot = true".into()),
                "Persistent" if matches!(v.as_str(), "yes" | "true" | "1" | "on") => persistent = true,
                "RandomizedDelaySec" => {
                    if let Some(ns) = crate::config::parse_duration_ns(&v) {
                        let ms = (ns / 1_000_000).min(86_400_000);
                        if ms > 0 {
                            spec.extras.push(format!("jitter_ms = {ms}"));
                        }
                    }
                }
                _ => {}
            }
        }
        if !scheduled {
            spec.extras.retain(|e| !e.starts_with("jitter_ms ="));
            spec.no_boot = true;
            notes.push("its timer could not be translated; start it by hand".into());
        } else if persistent && spec.extras.iter().any(|e| e.starts_with("cron =")) {
            spec.extras.push("persistent = true".into());
        }
        spec.extras.dedup();
    }

    if !ro_paths.is_empty() {
        spec.extras.push(format!("read_only_paths = {}", toml_array(&ro_paths)));
    }
    if !rw_paths.is_empty() {
        spec.extras.push(format!("read_write_paths = {}", toml_array(&rw_paths)));
    }
    if let Some(caps) = cap_bounding {
        spec.extras.push(format!("cap_bounding = {}", toml_array(&caps)));
    }
    if let Some(caps) = cap_ambient {
        if !caps.is_empty() {
            spec.extras.push(format!("cap_ambient = {}", toml_array(&caps)));
        }
    }
    if !cond_paths.is_empty() {
        if cond_paths.len() == 1 {
            spec.extras.push(format!("condition_path_exists = {}", toml_quote(&cond_paths[0])));
        } else {
            spec.extras.push(format!("condition_path_exists = {}", toml_array(&cond_paths)));
        }
    }

    const DIR_ENV_VARS: [&str; 5] = [
        "RUNTIME_DIRECTORY",
        "STATE_DIRECTORY",
        "CACHE_DIRECTORY",
        "LOGS_DIRECTORY",
        "CONFIGURATION_DIRECTORY",
    ];
    let mut cat_lists: [Vec<String>; 5] = Default::default();
    for (cat, path) in dir_entries {
        if !spec.create_dirs.iter().any(|d| d == &path) {
            spec.create_dirs.push(path.clone());
            spec.create_dir_modes.push(dir_modes[cat].clone());
        }
        cat_lists[cat].push(path);
    }
    for (cat, paths) in cat_lists.into_iter().enumerate() {
        if !paths.is_empty() {
            let key = DIR_ENV_VARS[cat];
            if !spec.env.iter().any(|(ek, _)| ek == key) {
                spec.env.push((key.into(), join(&paths, ":")));
            }
        }
    }

    match ty.as_str() {
        "oneshot" => spec.oneshot = true,
        "forking" => {
            spec.extras.push("ready = \"forking\"".into());
            if let Some(ref pf) = pid_file {
                spec.extras.push(format!("pid_file = {}", toml_quote(pf)));
            }
            if let Some(ns) = start_timeout.filter(|&n| n > 0) {
                spec.extras.push(format!("ready_timeout_ms = {}", ns / 1_000_000));
            }
        }
        "dbus" => {
            if let Some(ref bn) = bus_name {
                spec.extras.push("ready = \"dbus\"".into());
                spec.extras.push(format!("bus_name = {}", toml_quote(bn)));
            } else {
                notes.push("Type=dbus without BusName=; treating ready = \"spawn\"".into());
            }
            if let Some(ns) = start_timeout.filter(|&n| n > 0) {
                spec.extras.push(format!("ready_timeout_ms = {}", ns / 1_000_000));
            }
        }
        "notify" | "notify-reload" => {
            spec.extras.push("ready = \"notify\"".into());
            if let Some(ns) = start_timeout.filter(|&n| n > 0) {
                spec.extras.push(format!("ready_timeout_ms = {}", ns / 1_000_000));
            }
        }
        _ => {}
    }
    if timer.is_some() {
        spec.oneshot = true;
    }
    if !spec.oneshot {
        // systemd's default is Restart=no.
        let policy = match restart.as_deref().unwrap_or("no") {
            "always" => "always",
            "on-failure" | "on-abnormal" | "on-abort" | "on-watchdog" => "on-failure",
            "no" => "never",
            other => {
                notes.push(format!("Restart={other} mapped to \"never\""));
                "never"
            }
        };
        spec.extras.insert(0, format!("restart = \"{policy}\""));
    }

    if dynamic_user {
        spec.extras.insert(0, "dynamic_user = true".into());
    }
    if let Some(u) = user.filter(|u| u != "root") {
        if !dynamic_user && !user_exists(root, &u) {
            spec.no_boot = true;
            notes.push(format!("user {u} does not exist in /etc/passwd; not started at boot"));
        }
        spec.extras.insert(0, format!("user = {}", toml_quote(&u)));
    }

    if default_deps {
        push_unique(&mut spec.after, "fstab");
        push_unique(&mut spec.after, "tmpfiles");
    }

    // Resolve program paths cleanly for all commands.
    for line in pre
        .iter_mut()
        .chain(main.iter_mut())
        .chain(post.iter_mut())
        .chain(reload.iter_mut())
        .chain(stop.iter_mut())
    {
        if let Some(prog) = line.argv.first_mut() {
            *prog = resolve_program(root, prog, &mut notes);
        }
    }
    let expands = |l: &ExecLine| !l.literal && l.argv.iter().any(|a| a.contains('$'));
    let format_hook = |l: &ExecLine| -> Vec<String> {
        let mut pfx = String::new();
        if l.ignore_failure {
            pfx.push('-');
        }
        if l.as_root {
            pfx.push('+');
        }
        if expands(l) {
            vec![format!("{pfx}{sh}"), "-c".into(), shell_line(l)]
        } else {
            let mut argv = l.argv.clone();
            if !pfx.is_empty() {
                if let Some(first) = argv.first_mut() {
                    *first = format!("{pfx}{first}");
                }
            }
            argv
        }
    };
    for l in &pre {
        if !l.argv.is_empty() {
            spec.exec_pre.push(format_hook(l));
        }
    }
    for l in &post {
        if !l.argv.is_empty() {
            spec.exec_post.push(format_hook(l));
        }
    }
    for l in &reload {
        if !l.argv.is_empty() && !l.argv.iter().any(|a| has(a, "MAINPID")) {
            spec.exec_reload = Some(format_hook(l));
            break;
        }
    }

    if main.is_empty() {
        notes.push("no ExecStart".into());
    } else if main.len() == 1 && !expands(&main[0]) {
        spec.exec = core::mem::take(&mut main[0].argv);
    } else {
        let words = |l: &ExecLine| -> String { shell_line(l) };
        let mut parts = Vec::new();
        let last = main.len() - 1;
        for (i, l) in main.iter().enumerate() {
            let w = words(l);
            parts.push(match (i == last, l.ignore_failure) {
                (true, _) => format!("exec {w}"),
                (false, true) => format!("{{ {w} || :; }}"),
                (false, false) => w,
            });
        }
        spec.exec = vec![sh.to_string(), "-c".to_string(), join(&parts, " && ")];
    }
    let stops: Vec<&ExecLine> = stop.iter().filter(|l| !l.argv.iter().any(|a| has(a, "MAINPID"))).collect();
    if stops.len() == 1 && !expands(stops[0]) {
        spec.exec_stop = stops[0].argv.clone();
    } else if !stops.is_empty() {
        let lines: Vec<String> = stops.iter().map(|l| shell_line(l)).collect();
        let line = join(&lines, "; ");
        spec.exec_stop = vec![sh.to_string(), "-c".to_string(), line];
    }

    let mut comments = Vec::new();
    comments.push(match &description {
        Some(d) => format!("{unit}: {d}"),
        None => unit.to_string(),
    });
    for n in notes {
        comments.push(format!("NOTE: {n}"));
    }
    if !ignored.is_empty() {
        comments.push(format!("not applied: {}", join(&ignored, ", ")));
    }
    spec.comments = comments;
    spec
}

/// systemd's unit search path, highest precedence first.
const SYSTEMD_DIRS: [&str; 5] = ["/etc/systemd/system", "/run/systemd/system", "/usr/local/lib/systemd/system", "/usr/lib/systemd/system", "/lib/systemd/system"];

/// A unit file and its drop-ins, as one text. `None` if absent or masked.
fn read_systemd_unit(root: &str, name: &str) -> Option<String> {
    let dirs: Vec<String> = SYSTEMD_DIRS.iter().map(|s| (*s).to_string()).collect();
    read_systemd_unit_in(root, name, &dirs)
}

fn read_systemd_unit_in(root: &str, name: &str, dirs: &[String]) -> Option<String> {
    let template = name.split_once('@').map(|(p, rest)| format!("{p}@{}", &rest[rest.rfind('.').unwrap_or(rest.len())..]));
    let mut text: Option<String> = None;
    'found: for candidate in core::iter::once(name.to_string()).chain(template.clone()) {
        for d in dirs {
            let p = paths::under(root, &format!("{d}/{candidate}"));
            // Masked: a link to /dev/null.
            if let Ok(Some(t)) = sys::read_link(p.as_bytes()) {
                if t == b"/dev/null" {
                    return None;
                }
            }
            if let Ok(bytes) = sys::read_file(p.as_bytes(), 1 << 20) {
                if bytes.is_empty() {
                    return None;
                }
                text = Some(String::from_utf8_lossy(&bytes).into_owned());
                break 'found;
            }
        }
    }
    let mut text = text?;
    // Drop-ins: `<unit>.d/*.conf` (and the template's), applied in name order.
    let mut dropins: Vec<(String, String)> = Vec::new();
    for candidate in template.iter().map(String::as_str).chain(core::iter::once(name)) {
        for d in dirs {
            let dir = format!("{d}/{candidate}.d");
            for f in paths::list_dir(root, &dir) {
                if f.ends_with(".conf") && !dropins.iter().any(|(n, _)| n == &f) {
                    dropins.push((f.clone(), paths::under(root, &format!("{dir}/{f}"))));
                }
            }
        }
    }
    crate::builtins::sort_pairs(&mut dropins);
    for (_, p) in dropins {
        if let Ok(bytes) = sys::read_file(p.as_bytes(), 1 << 20) {
            text.push('\n');
            text.push_str(&String::from_utf8_lossy(&bytes));
        }
    }
    Some(text)
}

/// The `sockets = [...]` entries (TOML inline tables) of a systemd `.socket`
/// unit: `ListenStream=` (a path: a unix socket; `host:port` or a bare port:
/// TCP), `ListenDatagram=` (UDP, or a unix datagram socket),
/// `ListenSequentialPacket=`, `ListenFIFO=`, `SocketMode=` and
/// `FileDescriptorName=`. `Err` says why the unit cannot be turned into
/// sockets graninit hands over (a socket per connection: `Accept=yes`;
/// Socket entries (`sockets = [...]`) parsed from a systemd `.socket` unit.
pub fn socket_tables(text: &str) -> Result<Vec<String>, String> {
    socket_tables_mode(text, false)
}

fn socket_tables_mode(text: &str, user_mode: bool) -> Result<Vec<String>, String> {
    let mut listens: Vec<(String, String)> = Vec::new();
    let (mut mode, mut fdname, mut sock_user, mut sock_group) = (None::<String>, None::<String>, None::<String>, None::<String>);
    for (section, key, value) in ini_entries(text) {
        if section != "Socket" {
            continue;
        }
        match key.as_str() {
            "ListenStream" | "ListenDatagram" | "ListenSequentialPacket" | "ListenFIFO" | "ListenNetlink" => listens.push((key, value)),
            "SocketMode" => mode = Some(value),
            "SocketUser" => sock_user = Some(value),
            "SocketGroup" => sock_group = Some(value),
            "FileDescriptorName" => fdname = Some(value),
            "Accept" if matches!(value.as_str(), "yes" | "true" | "1" | "on") => return Err("Accept=yes (one process per connection) is not supported".into()),
            "ListenSpecial" | "ListenMessageQueue" | "ListenUSBFunction" => return Err(format!("{key}= is not supported")),
            _ => {}
        }
    }
    if listens.is_empty() {
        return Err("it listens on nothing graninit supports".into());
    }
    let mut out = Vec::new();
    for (kind, value) in listens {
        let address = if kind == "ListenNetlink" {
            let mut parts = value.split_ascii_whitespace();
            let Some(proto) = parts.next() else {
                return Err(format!("ListenNetlink={value}: missing protocol"));
            };
            let groups = parts.next().unwrap_or("0");
            let ok_proto = matches!(proto, "kobject-uevent" | "route") || proto.bytes().all(|b| b.is_ascii_digit());
            let ok_grp = groups.strip_prefix("0x").or_else(|| groups.strip_prefix("0X")).map_or_else(
                || groups.bytes().all(|b| b.is_ascii_digit()),
                |h| !h.is_empty() && h.bytes().all(|b| b.is_ascii_hexdigit()),
            );
            if !ok_proto || !ok_grp || parts.next().is_some() {
                return Err(format!("ListenNetlink={value}: invalid netlink spec"));
            }
            format!("netlink:{proto}:{groups}")
        } else if value.starts_with('/') || (user_mode && (value.starts_with("%t/") || value.starts_with("%h/"))) {
            let scheme = match kind.as_str() {
                "ListenStream" => "unix",
                "ListenDatagram" => "unixgram",
                "ListenSequentialPacket" => "unixseq",
                _ => "fifo",
            };
            format!("{scheme}:{value}")
        } else if value.starts_with('@') {
            if kind == "ListenFIFO" {
                return Err(format!("{kind}={value}: FIFOs cannot use abstract names"));
            }
            let scheme = match kind.as_str() {
                "ListenStream" => "unix",
                "ListenDatagram" => "unixgram",
                _ => "unixseq",
            };
            format!("{scheme}:{value}")
        } else if kind == "ListenFIFO" || kind == "ListenSequentialPacket" {
            return Err(format!("{kind}={value}: not a path"));
        } else {
            let tcp = kind == "ListenStream";
            let (host, port) = match value.rsplit_once(':') {
                Some((h, p)) => (h, p),
                None => ("", value.as_str()),
            };
            let literal = |h: &str, v6: bool| h.is_empty() || h.bytes().all(|b| if v6 { b.is_ascii_hexdigit() || b == b':' } else { b.is_ascii_digit() || b == b'.' });
            if port.is_empty() || !port.bytes().all(|b| b.is_ascii_digit()) || !literal(host.trim_start_matches('[').trim_end_matches(']'), host.starts_with('[')) {
                return Err(format!("{kind}={value}: cannot listen on a name or a service"));
            }
            let v6 = host.starts_with('[');
            let host_clean = host.trim_start_matches('[').trim_end_matches(']');
            let scheme = match (tcp, v6 || host.is_empty()) {
                (true, true) => "tcp6",
                (true, false) => "tcp",
                (false, true) => "udp6",
                (false, false) => "udp",
            };
            if scheme.ends_with('6') {
                format!("{scheme}:[{}]:{port}", if host_clean.is_empty() { "::" } else { host_clean })
            } else {
                format!("{scheme}:{host_clean}:{port}")
            }
        };
        let is_fs_path = address.starts_with("unix:/")
            || address.starts_with("unixgram:/")
            || address.starts_with("unixseq:/")
            || address.starts_with("fifo:/")
            || (user_mode
                && (address.contains(":%t/") || address.contains(":%h/")));
        let mut t = format!("{{ listen = {}", toml_quote(&address));
        if is_fs_path {
            if let Some(m) = mode.as_deref().filter(|m| !m.is_empty() && m.bytes().all(|b| (b'0'..=b'7').contains(&b))) {
                t.push_str(&format!(", mode = {}", toml_quote(m)));
            }
            if let Some(u) = &sock_user {
                t.push_str(&format!(", user = {}", toml_quote(u)));
            }
            if let Some(g) = &sock_group {
                t.push_str(&format!(", group = {}", toml_quote(g)));
            }
        }
        if let Some(n) = &fdname {
            t.push_str(&format!(", name = {}", toml_quote(n)));
        }
        t.push_str(" }");
        out.push(t);
    }
    Ok(out)
}

/// Enabled services of a systemd system, with closure over `Requires=` and
/// `Wants=`, plus `display-manager.service` and D-Bus activated system services (`boot = false`).
fn resolve_systemd_unit_alias_in(root: &str, name: &str, dirs: &[&str]) -> String {
    for d in dirs {
        let p = paths::under(root, &format!("{d}/{name}"));
        if let Ok(Some(target)) = sys::read_link(p.as_bytes()) {
            let t = String::from_utf8_lossy(&target);
            if t != "/dev/null" {
                if let Some(base) = t.rsplit('/').next() {
                    if !base.is_empty() && base.ends_with(".service") {
                        return base.to_string();
                    }
                }
            }
        }
    }
    name.to_string()
}

fn resolve_systemd_unit_alias(root: &str, name: &str) -> String {
    resolve_systemd_unit_alias_in(root, name, &["/etc/systemd/system", "/usr/lib/systemd/system", "/lib/systemd/system"])
}

fn import_systemd(root: &str, sh: &str, notes: &mut Vec<String>) -> Vec<Spec> {
    const NOT_AT_BOOT: [&str; 12] = [
        "shutdown", "halt", "poweroff", "reboot", "kexec", "sleep", "suspend", "hibernate", "hybrid-sleep", "suspend-then-hibernate", "getty", "rescue",
    ];
    let mut queue: Vec<(String, bool)> = Vec::new(); // (unit_name, on_demand_only)
    let mut queued_names: Vec<String> = Vec::new();
    let push_q = |q: &mut Vec<(String, bool)>, qnames: &mut Vec<String>, name: &str, on_demand: bool| {
        if !name.is_empty() && !qnames.iter().any(|x| x == name) {
            qnames.push(name.to_string());
            q.push((name.to_string(), on_demand));
        }
    };
    let mut timers: Vec<(String, String)> = Vec::new(); // (service, timer file text)
    let mut sockets: Vec<(String, Vec<String>)> = Vec::new();
    for wants in paths::list_dir(root, "/etc/systemd/system") {
        let Some(target) = wants.strip_suffix(".target.wants") else { continue };
        if NOT_AT_BOOT.contains(&target) || target == "emergency" {
            continue;
        }
        for entry in paths::list_dir(root, &format!("/etc/systemd/system/{wants}")) {
            if entry.ends_with(".service") {
                push_q(&mut queue, &mut queued_names, &entry, false);
            } else if let Some(stem) = entry.strip_suffix(".timer") {
                if let Some(text) = read_systemd_unit(root, &entry) {
                    let unit = ini_entries(&text)
                        .into_iter()
                        .find(|(s, k, _)| s == "Timer" && k == "Unit")
                        .map(|(_, _, v)| v)
                        .unwrap_or_else(|| format!("{stem}.service"));
                    push_q(&mut queue, &mut queued_names, &unit, false);
                    timers.push((unit, text));
                }
            } else if entry.ends_with(".socket") && !systemd_skipped(entry.trim_end_matches(".socket")) {
                let stem = entry.trim_end_matches(".socket");
                let Some(text) = read_systemd_unit(root, &entry) else {
                    notes.push(format!("systemd: {entry} is enabled but has no unit file (or is masked)"));
                    continue;
                };
                let service = ini_entries(&text)
                    .into_iter()
                    .find(|(s, k, _)| s == "Socket" && k == "Service")
                    .map(|(_, _, v)| v)
                    .unwrap_or_else(|| format!("{stem}.service"));
                match socket_tables(&text) {
                    Ok(tables) => {
                        push_q(&mut queue, &mut queued_names, &service, false);
                        sockets.push((service, tables));
                    }
                    Err(why) => notes.push(format!("systemd: {entry} skipped: {why}; enable its .service instead")),
                }
            }
        }
    }
    // display-manager.service symlink (e.g. -> plasmalogin.service / sddm.service / gdm.service).
    let dm_link = paths::under(root, "/etc/systemd/system/display-manager.service");
    if let Ok(Some(target)) = sys::read_link(dm_link.as_bytes()) {
        let t = String::from_utf8_lossy(&target);
        if t != "/dev/null" {
            if let Some(base) = t.rsplit('/').next() {
                if base.ends_with(".service") {
                    push_q(&mut queue, &mut queued_names, base, true);
                }
            }
        }
    }
    // Scan D-Bus activated system services (`boot = false` unless already enabled).
    for svc_file in paths::list_dir(root, "/usr/share/dbus-1/system-services") {
        if !svc_file.ends_with(".service") {
            continue;
        }
        let path = paths::under(root, &format!("/usr/share/dbus-1/system-services/{svc_file}"));
        if let Ok(bytes) = sys::read_file(path.as_bytes(), 256 * 1024) {
            let content = String::from_utf8_lossy(&bytes);
            if let Some((_, _, target_unit)) = ini_entries(&content)
                .into_iter()
                .find(|(s, k, _)| s == "D-BUS Service" && k == "SystemdService")
            {
                let resolved = resolve_systemd_unit_alias(root, &target_unit);
                push_q(&mut queue, &mut queued_names, &resolved, true);
            }
        }
    }

    // In order: enabled units by name, then what they pull in.
    let mut specs = Vec::new();
    let mut seen: Vec<String> = Vec::new();
    let mut next = 0;
    while next < queue.len() {
        let (unit, on_demand_only) = queue[next].clone();
        next += 1;
        if seen.contains(&unit) {
            continue;
        }
        seen.push(unit.clone());
        let stem = unit.strip_suffix(".service").unwrap_or(&unit);
        if systemd_skipped(stem) || stem.ends_with('@') {
            continue;
        }
        let Some(text) = read_systemd_unit(root, &unit) else {
            notes.push(format!("systemd: {unit} is enabled but has no unit file (or is masked)"));
            continue;
        };
        let timer = timers.iter().find(|(u, _)| u == &unit).map(|(_, t)| t.as_str());
        let mut spec = parse_systemd(&unit, &text, timer, root, sh);
        if on_demand_only {
            spec.no_boot = true;
        }
        if let Some((_, tables)) = sockets.iter().find(|(u, _)| u == &unit) {
            spec.comments.push("socket activation: PID 1 holds the sockets and starts it when something connects".into());
            spec.extras.push(format!("sockets = [{}]", join(tables, ", ")));
        }
        let has_elogind = paths::find_elogind(root).is_some();
        let seat_mgr = if has_elogind { "elogind" } else { "logind" };
        if !has_elogind {
            for dep in spec.needs.iter_mut().chain(spec.after.iter_mut()) {
                if dep == "elogind" {
                    *dep = "logind".to_string();
                }
            }
        }
        if matches!(spec.name.as_str(), "plasmalogin" | "gdm" | "sddm" | "lightdm" | "greetd" | "lxdm" | "ly") {
            for req in ["dbus", "dbus-bridge", "udev-trigger", "tmpfiles", seat_mgr] {
                push_unique(&mut spec.after, req);
            }
        }
        for p in &spec.pulls {
            if !seen.contains(p) {
                push_q(&mut queue, &mut queued_names, p, on_demand_only);
            }
        }
        specs.push(spec);
    }
    specs
}

// ----------------------------------------------------------------- runit

/// runit's own helpers and what graninit runs itself.
fn runit_skipped(name: &str) -> bool {
    has(name, "getty") || matches!(name, "udevd" | "dbus" | "sulogin" | "elogind")
}

/// Rewrites a runit `run` script for graninit: `sv check X` / `sv start X`
/// lines (which need runsv) become dependencies and are removed.
pub fn runit_script(script: &str) -> (Vec<String>, Option<String>) {
    let mut deps = Vec::new();
    let mut kept = Vec::new();
    let mut changed = false;
    for line in script.lines() {
        let t = line.trim_start();
        let mut words = t.split_ascii_whitespace();
        if words.next() == Some("sv") {
            let rest: Vec<&str> = words.collect();
            if let Some(pos) = rest.iter().position(|w| matches!(*w, "check" | "start" | "up" | "status")) {
                for w in &rest[pos + 1..] {
                    let w = w.trim_end_matches(';');
                    if matches!(w, "||" | "&&" | ">/dev/null" | "2>&1" | "|") || w.starts_with('>') {
                        break;
                    }
                    push_unique(&mut deps, w.rsplit('/').next().unwrap_or(w));
                }
                changed = true;
                continue;
            }
        }
        kept.push(line);
    }
    let script = changed.then(|| {
        let body: Vec<&str> = kept.into_iter().filter(|l| !l.starts_with("#!")).collect();
        join(&body, "\n")
    });
    (deps, script)
}

fn import_runit(root: &str, sh: &str, notes: &mut Vec<String>) -> Vec<Spec> {
    const DIRS: [&str; 4] = ["/var/service", "/etc/runit/runsvdir/default", "/run/runit/service", "/etc/service"];
    let Some(dir) = DIRS.iter().find(|d| !paths::list_dir(root, d).is_empty()) else { return Vec::new() };
    let mut specs = Vec::new();
    for name in paths::list_dir(root, dir) {
        if runit_skipped(&name) || name.starts_with('.') {
            continue;
        }
        // The enabled entry is a link to the service directory (/etc/sv/X).
        let link = format!("{dir}/{name}");
        let svdir = match sys::read_link(paths::under(root, &link).as_bytes()) {
            Ok(Some(t)) => {
                let t = String::from_utf8_lossy(&t).into_owned();
                if t.starts_with('/') { t } else { format!("{dir}/{t}") }
            }
            _ => link,
        };
        let run = format!("{svdir}/run");
        let Ok(script) = sys::read_file(paths::under(root, &run).as_bytes(), 1 << 20) else {
            notes.push(format!("runit: {name} has no run script"));
            continue;
        };
        let script = String::from_utf8_lossy(&script).into_owned();
        let mut spec = Spec { name: clean_name(&name), ..Spec::default() };
        spec.comments.push(format!("runit service {svdir}"));
        let (deps, rewritten) = runit_script(&script);
        for d in deps {
            push_unique(&mut spec.needs, &clean_name(&d));
        }
        let shell = script.lines().next().is_some_and(|l| l.starts_with("#!") && (has(l, "/sh") || has(l, "bash") || l.ends_with(" sh")));
        match rewritten.filter(|_| shell) {
            Some(body) => {
                spec.comments.push("NOTE: its 'sv check' lines became 'needs'; the rest of the run script is inlined".into());
                spec.exec = vec![sh.to_string(), "-c".to_string(), body];
            }
            None => spec.exec = vec![run.clone()],
        }
        spec.extras.push(format!("chdir = {}", toml_quote(&svdir)));
        if sys::exists(paths::under(root, &format!("{svdir}/down")).as_bytes()) {
            spec.no_boot = true;
            spec.comments.push("NOTE: marked 'down' in runit; not started at boot".into());
        }
        if sys::exists(paths::under(root, &format!("{svdir}/finish")).as_bytes()) {
            spec.comments.push("NOTE: its 'finish' script is not run by graninit".into());
        }
        if sys::exists(paths::under(root, &format!("{svdir}/log/run")).as_bytes()) {
            spec.comments.push("NOTE: its log service is not needed: graninit logs the output itself".into());
        }
        push_unique(&mut spec.after, "fstab");
        push_unique(&mut spec.after, "tmpfiles");
        push_unique(&mut spec.after, "hostname");
        push_unique(&mut spec.after, "udev-trigger");
        specs.push(spec);
    }
    specs
}

// ------------------------------------------------------ OpenRC and SysV

/// What graninit does itself (or must not run twice).
fn rc_skipped(name: &str) -> bool {
    const NAMES: [&str; 38] = [
        "hostname", "modules", "sysctl", "localmount", "fsck", "root", "swap", "procfs", "sysfs", "devfs", "dmesg", "mdev", "udev", "udev-trigger",
        "udev-settle", "udev-postmount", "hwdrivers", "loopback", "keymaps", "consolefont", "termencoding", "save-keymaps", "save-termencoding",
        "tmpfiles.setup", "tmpfiles.dev", "mtab", "killprocs", "savecache", "mount-ro", "dbus", "cgroups", "sendsigs", "umountfs", "umountroot", "halt", "reboot", "checkroot", "mountall",
    ];
    NAMES.contains(&name) || name.starts_with("agetty") || name.starts_with("getty") || name.starts_with("udev") || name.starts_with("mountall") || name.starts_with("checkfs")
        || matches!(name, "kmod" | "procps" | "hostname.sh" | "keyboard-setup" | "keyboard-setup.sh" | "console-setup" | "console-setup.sh" | "bootlogs" | "rmnologin" | "stop-bootlogd" | "single" | "umountnfs.sh" | "checkroot.sh" | "mountkernfs.sh" | "mountdevsubfs.sh" | "elogind")
}

/// Maps an OpenRC/LSB dependency name to a graninit unit name.
fn map_rc_dep(dep: &str) -> Option<String> {
    let d = dep.trim_start_matches('$');
    match d {
        "localmount" | "local_fs" | "remote_fs" | "root" | "fsck" | "all" => Some("fstab".into()),
        "net" | "network" => Some("networking".into()),
        "logger" | "syslog" => Some("syslog".into()),
        "dbus" | "messagebus" => Some("dbus".into()),
        "udev" | "dev" => Some("udev-trigger".into()),
        "hostname" => Some("hostname".into()),
        "time" | "named" | "portmap" | "x-display-manager" => None,
        n if n.is_empty() || n.contains('*') => None,
        n => Some(clean_name(n)),
    }
}

/// Dependencies from an OpenRC `depend()` function: (need, after).
pub fn openrc_depend(script: &str) -> (Vec<String>, Vec<String>) {
    let (mut need, mut after) = (Vec::new(), Vec::new());
    let mut inside = false;
    for line in script.lines() {
        let t = line.trim();
        if t.starts_with("depend()") || t.starts_with("depend ()") {
            inside = true;
            continue;
        }
        if !inside {
            continue;
        }
        if t.starts_with('}') {
            break;
        }
        let mut words = t.split_ascii_whitespace();
        let kind = words.next().unwrap_or("");
        let dst = match kind {
            "need" => &mut need,
            "use" | "after" | "want" => &mut after,
            _ => continue,
        };
        for w in words {
            if let Some(n) = map_rc_dep(w) {
                push_unique(dst, &n);
            }
        }
    }
    (need, after)
}

/// `# Required-Start:` / `# Should-Start:` of an LSB init script header.
pub fn lsb_depends(script: &str) -> Vec<String> {
    let mut out = Vec::new();
    for line in script.lines() {
        let t = line.trim_start_matches('#').trim();
        for key in ["Required-Start:", "Should-Start:"] {
            if let Some(rest) = t.strip_prefix(key) {
                for w in rest.split_ascii_whitespace() {
                    if let Some(n) = map_rc_dep(w) {
                        push_unique(&mut out, &n);
                    }
                }
            }
        }
    }
    out
}

fn init_script_spec(name: &str, script_path: &str, root: &str, kind: Source) -> Spec {
    let text = sys::read_file(paths::under(root, script_path).as_bytes(), 1 << 20).map(|b| String::from_utf8_lossy(&b).into_owned()).unwrap_or_default();
    let mut spec = Spec { name: clean_name(name), oneshot: true, ..Spec::default() };
    spec.comments.push(format!("{} script {script_path}: started and stopped through the script itself", kind.name()));
    if kind == Source::Openrc {
        // --nodeps: graninit orders the units itself. Without it openrc-run
        // starts the script's whole dependency tree on its own (localmount,
        // hwclock, devfs, a second mdev ...) behind graninit's back, as seen
        // booting Alpine in tests/vm.
        spec.exec = vec![script_path.to_string(), "--nodeps".to_string(), "start".to_string()];
        spec.exec_stop = vec![script_path.to_string(), "--nodeps".to_string(), "stop".to_string()];
    } else {
        spec.exec = vec![script_path.to_string(), "start".to_string()];
        spec.exec_stop = vec![script_path.to_string(), "stop".to_string()];
    }
    if kind == Source::Openrc {
        let (need, after) = openrc_depend(&text);
        spec.needs = need;
        spec.after = after;
        push_unique(&mut spec.needs, "openrc-compat");
    } else {
        spec.after = lsb_depends(&text);
    }
    push_unique(&mut spec.after, "fstab");
    push_unique(&mut spec.after, "tmpfiles");
    push_unique(&mut spec.after, "hostname");
    push_unique(&mut spec.after, "udev-trigger");
    spec
}

fn import_openrc(root: &str, sh: &str, _notes: &mut Vec<String>) -> Vec<Spec> {
    let mut specs = Vec::new();
    for level in ["boot", "default"] {
        for name in paths::list_dir(root, &format!("/etc/runlevels/{level}")) {
            if rc_skipped(&name) || specs.iter().any(|s: &Spec| s.name == name) {
                continue;
            }
            specs.push(init_script_spec(&name, &format!("/etc/init.d/{name}"), root, Source::Openrc));
        }
    }
    if !specs.is_empty() {
        // openrc-run refuses to run on "a system which openrc did not boot"
        // until this file exists.
        let mut compat = Spec { name: "openrc-compat".into(), oneshot: true, ..Spec::default() };
        compat.comments.push("lets OpenRC's openrc-run start services on a system it did not boot".into());
        compat.exec = vec![sh.to_string(), "-c".to_string(), "mkdir -p /run/openrc && : > /run/openrc/softlevel".to_string()];
        compat.after.push("fstab".into());
        specs.insert(0, compat);
    }
    specs
}

fn import_sysv(root: &str, _sh: &str, _notes: &mut Vec<String>) -> Vec<Spec> {
    let inittab = sys::read_file(paths::under(root, "/etc/inittab").as_bytes(), 1 << 20).unwrap_or_default();
    let runlevel = String::from_utf8_lossy(&inittab)
        .lines()
        .find_map(|l| {
            let f: Vec<&str> = l.split(':').collect();
            (f.len() >= 3 && f[2] == "initdefault" && !l.trim_start().starts_with('#')).then(|| f[1].to_string())
        })
        .filter(|r| r.len() == 1 && r.as_bytes()[0].is_ascii_digit())
        .unwrap_or_else(|| "2".to_string());
    let mut specs: Vec<Spec> = Vec::new();
    for entry in paths::list_dir(root, &format!("/etc/rc{runlevel}.d")) {
        let Some(rest) = entry.strip_prefix('S') else { continue };
        let name = rest.trim_start_matches(|c: char| c.is_ascii_digit());
        if name.is_empty() || rc_skipped(name) || specs.iter().any(|s| s.name == name) {
            continue;
        }
        specs.push(init_script_spec(name, &format!("/etc/init.d/{name}"), root, Source::Sysv));
    }
    specs
}

/// Which init system the system under `root` uses, judging by what it has
/// enabled (several can be installed side by side).
pub fn detect_source(root: &str) -> Option<Source> {
    let systemd_enabled = paths::list_dir(root, "/etc/systemd/system").iter().any(|d| d.ends_with(".target.wants"))
        || sys::lstat(paths::under(root, "/etc/systemd/system/display-manager.service").as_bytes()).is_ok();
    let systemd_init = paths::is_executable_in(root, "/usr/lib/systemd/systemd") || paths::is_executable_in(root, "/lib/systemd/systemd");
    let init_link = sys::read_link(paths::under(root, "/sbin/init").as_bytes()).ok().flatten().map(|t| String::from_utf8_lossy(&t).into_owned()).unwrap_or_default();
    let runit = ["/var/service", "/etc/runit/runsvdir/default"].iter().any(|d| !paths::list_dir(root, d).is_empty());
    let openrc = !paths::list_dir(root, "/etc/runlevels/default").is_empty();
    if has(&init_link, "runit") && runit {
        return Some(Source::Runit);
    }
    if has(&init_link, "openrc") && openrc {
        return Some(Source::Openrc);
    }
    if systemd_enabled && (systemd_init || has(&init_link, "systemd")) {
        return Some(Source::Systemd);
    }
    if runit {
        return Some(Source::Runit);
    }
    if openrc {
        return Some(Source::Openrc);
    }
    if (1..=5).any(|n| paths::list_dir(root, &format!("/etc/rc{n}.d")).iter().any(|e| e.starts_with('S'))) {
        return Some(Source::Sysv);
    }
    None
}

// ------------------------------------------------------------ base units

/// The units every system needs, written with the programs found under `root`.
pub fn base_files(root: &str, sh: &str) -> Vec<(&'static str, Vec<Spec>)> {
    let builtin = |name: &str, kind: &str| {
        let mut s = Spec { name: name.into(), ..Spec::default() };
        s.extras.push(format!("builtin = \"{kind}\""));
        s
    };
    let mut early = Vec::new();
    // `/` is done by PID 1 before the device manager; the other file systems
    // (whose `UUID=`/`LABEL=` devices need it) by `graninit mount-local`
    // afterwards, as the unit `fstab`, which everything else orders after.
    // Without a `graninit` to run, PID 1 does it all at once, as before.
    let graninit = paths::find(root, &["graninit"]);
    let root_fs = if graninit.is_some() { "fstab-root" } else { "fstab" };
    let mut fstab = builtin(root_fs, root_fs);
    fstab.comments.push(if graninit.is_some() { "early boot: / only, done by PID 1 itself, no processes" } else { "early boot: done by PID 1 itself, no processes" }.into());
    fstab.extras.push("rescue = true".into());
    early.push(fstab);
    for (name, kind) in [("hostname", "hostname"), ("sysctl", "sysctl")] {
        let mut s = builtin(name, kind);
        s.after.push(root_fs.into());
        s.extras.push("rescue = true".into());
        early.push(s);
    }
    let mut lo = builtin("lo", "linkup");
    lo.extras.push("device = \"lo\"".into());
    lo.extras.push("rescue = true".into());
    early.push(lo);
    // Helper builtins: nothing runs when there is nothing configured, and
    // what does run is never waited for.
    for (name, kind, helper, after_fstab) in [
        ("modules", "modules", "modprobe", false),
        ("vconsole-keymap", "vconsole-keymap", "loadkeys", true),
        ("vconsole-font", "vconsole-font", "setfont", true),
    ] {
        let mut s = builtin(name, kind);
        match paths::find(root, &[helper]) {
            Some(p) => s.extras.push(format!("program = {}", toml_quote(&p))),
            None => {
                s.comments.push(format!("{helper} is not installed here"));
                s.no_boot = true;
            }
        }
        if after_fstab {
            s.after.push(root_fs.into());
        }
        s.extras.push("rescue = true".into());
        early.push(s);
    }
    if let Some(g) = &graninit {
        let mut su = Spec { name: "sysusers".into(), oneshot: true, ..Spec::default() };
        su.comments.push("create missing system accounts from sysusers.d(5) before udevd and tmpfiles".into());
        su.exec = vec![g.clone(), "sysusers".into()];
        su.after.push(root_fs.into());
        su.extras.push("rescue = true".into());
        early.push(su);
    }
    let has_kmod_nodes = paths::find(root, &["kmod"]).map(|kmod| {
        let mut k = Spec { name: "kmod-static-nodes".into(), oneshot: true, ..Spec::default() };
        k.comments.push("export kernel static devnode rules for tmpfiles.d".into());
        k.exec = vec![kmod, "static-nodes".into(), "--format=tmpfiles".into(), "--output=/run/tmpfiles.d/static-nodes.conf".into()];
        k.create_dirs.push("/run/tmpfiles.d".into());
        k.after.push(root_fs.into());
        k.extras.push("rescue = true".into());
        early.push(k);
    }).is_some();

    let mut devices = Vec::new();
    match paths::find_device_manager(root) {
        Some(paths::DeviceManager::Udev { daemon, udevadm }) => {
            let mut d = Spec { name: "udevd".into(), ..Spec::default() };
            d.comments.push("device manager".into());
            let is_systemd_udevd = daemon.ends_with("systemd-udevd");
            d.exec = vec![daemon];
            d.after.push(root_fs.into());
            if graninit.is_some() {
                d.after.push("sysusers".into());
            }
            if is_systemd_udevd {
                d.extras.push("ready = \"notify\"".into());
                d.extras.push("on_demand = false".into());
                d.extras.push("sockets = [{ listen = \"unixseq:/run/udev/control\", mode = \"0600\", name = \"udev-control\" }, { listen = \"netlink:kobject-uevent:1\", name = \"udev-kernel\" }]".into());
            }
            d.extras.push("oom_score_adj = -1000".into());
            d.extras.push("rescue = true".into());
            devices.push(d);
            if let Some(adm) = udevadm {
                let mut t = Spec { name: "udev-trigger".into(), oneshot: true, ..Spec::default() };
                t.comments.push("coldplug: replay the events of devices present at boot".into());
                t.exec = vec![
                    sh.to_string(),
                    "-c".to_string(),
                    format!("{adm} trigger --action=add --type=subsystems && {adm} trigger --action=add --type=devices && {adm} settle"),
                ];
                t.needs.push("udevd".into());
                if has_kmod_nodes {
                    t.after.push("kmod-static-nodes".into());
                }
                t.extras.push("rescue = true".into());
                devices.push(t);
            }
        }
        Some(paths::DeviceManager::Mdev { path }) => {
            let mut c = Spec { name: "udev-trigger".into(), oneshot: true, ..Spec::default() };
            c.comments.push("BusyBox mdev: populate /dev (named udev-trigger so dependents need not care)".into());
            c.exec = vec![path.clone(), "-s".into()];
            c.after.push(root_fs.into());
            c.extras.push("rescue = true".into());
            devices.push(c);
            let mut d = Spec { name: "mdev".into(), ..Spec::default() };
            d.comments.push("hotplug events (BusyBox built with mdev daemon mode)".into());
            d.exec = vec![path, "-df".into()];
            d.after.push("udev-trigger".into());
            devices.push(d);
        }
        None => {}
    }

    let mut system = Vec::new();
    if let Some(g) = &graninit {
        let mut sl = Spec { name: "syslogd".into(), ..Spec::default() };
        sl.comments.push("socket-activated /dev/log + systemd journal datagram collector".into());
        sl.exec = vec![g.clone(), "syslogd".into()];
        sl.after.push("fstab".into());
        sl.after.push("tmpfiles".into());
        sl.extras.push("ready = \"notify\"".into());
        sl.extras.push("sockets = [{ listen = \"unixgram:/dev/log\", mode = \"0666\", name = \"syslog\" }, { listen = \"unixgram:/run/systemd/journal/syslog\", mode = \"0666\", name = \"journal-syslog\" }, { listen = \"unixgram:/run/systemd/journal/socket\", mode = \"0666\", name = \"systemd-journald\" }]".into());
        system.push(sl);
    }
    if let Some(bus) = paths::find_dbus(root) {
        let mut d = Spec { name: "dbus".into(), ..Spec::default() };
        d.comments.push("system message bus".into());
        // Dependents (elogind, NetworkManager, ...) start only once the bus
        // accepts connections, not as soon as the daemon has been spawned.
        if bus.ends_with("dbus-broker-launch") {
            d.comments.push("ready: dbus-broker-launch sends READY=1 to NOTIFY_SOCKET".into());
            d.exec = vec![bus, "--scope".into(), "system".into()];
            d.extras.push("on_demand = false".into());
            d.extras.push("sockets = [{ listen = \"unix:/run/dbus/system_bus_socket\", mode = \"0666\", name = \"dbus\" }]".into());
            if graninit.is_some() {
                d.after.push("syslogd".into());
            }
            if let Some(setup) = paths::find(root, &["systemd-machine-id-setup"]) {
                let mut m = Spec { name: "machine-id".into(), oneshot: true, ..Spec::default() };
                m.comments.push("ensure /etc/machine-id exists before dbus-broker-launch starts".into());
                m.exec = vec![setup];
                m.after.push("fstab".into());
                system.push(m);
                d.after.push("machine-id".into());
            } else if let Some(uuidgen) = paths::find(root, &["dbus-uuidgen"]) {
                let mut m = Spec { name: "machine-id".into(), oneshot: true, ..Spec::default() };
                m.comments.push("ensure /etc/machine-id exists before dbus starts".into());
                m.exec = vec![uuidgen, "--ensure".into()];
                m.after.push("fstab".into());
                system.push(m);
                d.after.push("machine-id".into());
            }
        } else {
            d.comments.push("ready: dbus-daemon writes its address to fd 3 once it listens".into());
            d.exec = vec![bus, "--system".into(), "--nofork".into(), "--nopidfile".into(), "--print-address=3".into()];
            if let Some(uuidgen) = paths::find(root, &["dbus-uuidgen"]) {
                let mut m = Spec { name: "machine-id".into(), oneshot: true, ..Spec::default() };
                m.comments.push("dbus-daemon refuses to start without a machine id".into());
                m.exec = vec![uuidgen, "--ensure".into()];
                m.after.push("fstab".into());
                system.push(m);
                d.after.push("machine-id".into());
            }
        }
        d.create_dirs.push("/run/dbus".into());
        for a in ["fstab", "tmpfiles", "hostname", "udev-trigger"] {
            d.after.push(a.into());
        }
        if sys::exists(paths::under(root, "/etc/selinux/config").as_bytes()) && paths::find(root, &["restorecon"]).is_some() {
            d.after.push("selinux-relabel".into());
        }
        d.extras.push("ready = \"notify\"".into());
        d.extras.push("limit_nofile = 65536".into());
        system.push(d);
        if let Some(g) = &graninit {
            let mut db = Spec { name: "dbus-bridge".into(), ..Spec::default() };
            db.comments.push("org.freedesktop.systemd1 activation and Type=dbus readiness bridge".into());
            db.exec = vec![g.clone(), "dbus-bridge".into()];
            db.needs.push("dbus".into());
            db.extras.push("ready = \"notify\"".into());
            db.extras.push("restart = \"always\"".into());
            system.push(db);
        }
        if let Some(elogind) = paths::find_elogind(root) {
            let mut e = Spec { name: "elogind".into(), ..Spec::default() };
            e.comments.push("seats and sessions for desktops".into());
            e.exec = vec![elogind];
            e.needs.push("dbus".into());
            e.after.push("udev-trigger".into());
            system.push(e);
        } else if let Some(g) = &graninit {
            let mut lg = Spec { name: "logind".into(), ..Spec::default() };
            lg.comments.push("org.freedesktop.login1 session, seat, and /run/user lifecycle".into());
            lg.exec = vec![g.clone(), "logind".into()];
            lg.needs.push("dbus".into());
            lg.after.push("dbus-bridge".into());
            lg.after.push("udev-trigger".into());
            lg.after.push("tmpfiles".into());
            lg.extras.push("ready = \"notify\"".into());
            lg.extras.push("restart = \"always\"".into());
            if paths::find_seatd(root).is_some() {
                lg.no_boot = true;
                lg.comments.push("seatd is installed too: started only on request so two seat managers do not compete".into());
            }
            system.push(lg);
        }
    }
    // Seats without logind: seatd gives a compositor its devices; turnstile
    // makes the user's runtime directory (and `graninit --user`, see
    // docs/DAILY_DRIVE.md); greetd is a login manager, not started unasked.
    if let Some(seatd) = paths::find_seatd(root) {
        let mut sd = Spec { name: "seatd".into(), ..Spec::default() };
        sd.comments.push("seat management for compositors without logind (use one seat manager: seatd or elogind)".into());
        sd.exec = vec![seatd];
        // The group users must be in to talk to it.
        let groups = sys::read_file(paths::under(root, "/etc/group").as_bytes(), 1 << 20).map(|b| String::from_utf8_lossy(&b).into_owned()).unwrap_or_default();
        let has_group = |g: &str| groups.lines().any(|l| l.split(':').next() == Some(g));
        if let Some(g) = ["seat", "_seatd", "video"].into_iter().find(|g| has_group(g)) {
            sd.exec.extend(["-g".to_string(), g.to_string()]);
        }
        sd.after.push("udev-trigger".into());
        sd.after.push("tmpfiles".into());
        sd.no_boot = paths::find_elogind(root).is_some();
        if sd.no_boot {
            sd.comments.push("elogind is installed too: started only on request, so that two seat managers do not compete".into());
        }
        system.push(sd);
    }
    if let Some(turnstile) = paths::find_turnstile(root) {
        let mut ts = Spec { name: "turnstile".into(), ..Spec::default() };
        ts.comments.push("per-user runtime directories and session services at login (PAM: pam_turnstile.so)".into());
        ts.exec = vec![turnstile];
        ts.after = vec!["tmpfiles".into(), "dbus".into()];
        ts.create_dirs.push("/run/turnstiled".into());
        system.push(ts);
    }
    if let Some(greetd) = paths::find_greetd(root) {
        let mut g = Spec { name: "greetd".into(), ..Spec::default() };
        g.comments.push("login manager; configure /etc/greetd/config.toml, then `graninit start greetd` (or drop boot = false)".into());
        g.exec = vec![greetd];
        g.after = vec!["tmpfiles".into(), "udev-trigger".into(), "seatd".into(), "elogind".into(), "turnstile".into()];
        g.no_boot = true;
        system.push(g);
    }
    // The rest of /etc/fstab, once devices exist, then tmpfiles.d(5), zram, random-seed, binfmt.
    let mut mounts = Vec::new();
    if let Some(g) = graninit {
        let udev_or_root = if devices.iter().any(|d| d.name == "udev-trigger") { "udev-trigger" } else { root_fs };
        let mut ct = Spec { name: "crypttab".into(), oneshot: true, ..Spec::default() };
        ct.comments.push("unlock non-root encrypted devices in /etc/crypttab".into());
        ct.exec = vec![g.clone(), "crypttab".into()];
        ct.after.push(udev_or_root.into());
        ct.extras.push("condition_path_exists = \"/etc/crypttab\"".into());
        ct.extras.push("rescue = true".into());
        mounts.push(ct);

        let has_lvm = paths::find(root, &["vgchange"]).map(|vgchange| {
            let mut lvm = Spec { name: "lvm-activate".into(), oneshot: true, ..Spec::default() };
            lvm.comments.push("activate LVM2 volume groups".into());
            lvm.exec = vec![vgchange, "-ay".into()];
            lvm.after.push("crypttab".into());
            lvm.extras.push("condition_path_exists = \"/etc/lvm\"".into());
            lvm.extras.push("rescue = true".into());
            mounts.push(lvm);
        }).is_some();

        let mut zr = Spec { name: "zram".into(), oneshot: true, ..Spec::default() };
        zr.comments.push("configure zram swap from zram-generator.conf".into());
        zr.exec = vec![g.clone(), "zram".into()];
        zr.after.push(root_fs.into());
        zr.extras.push("rescue = true".into());
        mounts.push(zr);

        let mut f = Spec { name: "fstab".into(), oneshot: true, ..Spec::default() };
        f.comments.push("the other local file systems and swap: UUID=/LABEL= devices exist now (udev links, or read from the disks)".into());
        f.exec = vec![g.clone(), "mount-local".into()];
        f.after.push(udev_or_root.into());
        f.after.push("crypttab".into());
        if has_lvm {
            f.after.push("lvm-activate".into());
        }
        f.extras.push("rescue = true".into());
        mounts.push(f);

        let mut t = Spec { name: "tmpfiles".into(), oneshot: true, ..Spec::default() };
        t.comments.push("tmpfiles.d(5): the directories, files and links packages expect".into());
        t.exec = vec![g.clone(), "tmpfiles".into(), "--create".into(), "--remove".into(), "--boot".into()];
        t.after.push("fstab".into());
        t.after.push("sysusers".into());
        if has_kmod_nodes {
            t.after.push("kmod-static-nodes".into());
        }
        t.extras.push("rescue = true".into());
        mounts.push(t);

        let mut rs = Spec { name: "random-seed".into(), oneshot: true, ..Spec::default() };
        rs.comments.push("restore kernel entropy seed at boot and save it cleanly at shutdown".into());
        rs.exec = vec![g.clone(), "random-seed".into(), "load".into()];
        rs.exec_stop = vec![g.clone(), "random-seed".into(), "save".into()];
        rs.after.push("fstab".into());
        mounts.push(rs);

        let mut bf = Spec { name: "binfmt".into(), oneshot: true, ..Spec::default() };
        bf.comments.push("register binfmt.d(5) binary format handlers".into());
        bf.exec = vec![g, "binfmt".into()];
        bf.after.push("fstab".into());
        bf.extras.push("condition_path_exists = \"/proc/sys/fs/binfmt_misc\"".into());
        mounts.push(bf);
    }
    if sys::exists(paths::under(root, "/etc/selinux/config").as_bytes()) {
        if let Some(rc) = paths::find(root, &["restorecon"]) {
            let mut rl = Spec { name: "selinux-relabel".into(), oneshot: true, ..Spec::default() };
            rl.comments.push("restore SELinux contexts on early /run and /dev/shm paths before system daemons start".into());
            rl.exec = vec![rc.clone(), "-R".into(), "/run".into(), "/dev/shm".into()];
            rl.after.push("tmpfiles".into());
            rl.extras.push("condition_path_exists = \"/sys/fs/selinux/policy\"".into());
            mounts.push(rl);

            let mut auto_rl = Spec { name: "selinux-autorelabel".into(), oneshot: true, ..Spec::default() };
            auto_rl.comments.push("full filesystem relabel on /.autorelabel".into());
            let cmd = if let Some(ff) = paths::find(root, &["fixfiles"]) {
                format!("{ff} -F onboot && rm -f /.autorelabel")
            } else {
                format!("{rc} -R -F / && rm -f /.autorelabel")
            };
            auto_rl.exec = vec![sh.to_string(), "-c".into(), cmd];
            auto_rl.after.push("tmpfiles".into());
            auto_rl.extras.push("condition_path_exists = \"/.autorelabel\"".into());
            mounts.push(auto_rl);
        }
    }
    if let Some(ply) = paths::find(root, &["plymouth"]) {
        let mut pq = Spec { name: "plymouth-quit".into(), oneshot: true, ..Spec::default() };
        pq.comments.push("quit boot splash cleanly before getty/display manager".into());
        pq.exec = vec![ply, "quit".into(), "--retain-splash".into()];
        pq.after.push("basic.target".into());
        system.push(pq);
    }
    vec![("00-early.gran", early), ("10-devices.gran", devices), ("15-mounts.gran", mounts), ("20-system.gran", system)]
}

/// `network-online`, written when an imported unit orders itself after
/// `network-online.target`: a oneshot that ends once the network is up, or
/// after 30 seconds without, so an offline machine still boots (units are
/// ordered `after` it, never made to `need` it). It uses `nm-online` when
/// NetworkManager is among the units, and otherwise `graninit wait-online`,
/// which waits for a default route (dhcpcd, systemd-networkd, ifupdown, ...).
/// `None` when neither program is installed under `root`.
pub fn network_online_spec(root: &str, units: &[String]) -> Option<Spec> {
    let mut s = Spec { name: NETWORK_ONLINE.into(), oneshot: true, ..Spec::default() };
    s.comments.push("network-online.target: ends once the network is up, or after 30 s".into());
    let nm = units.iter().find(|u| u.as_str() == "NetworkManager");
    match (nm, paths::find(root, &["nm-online"])) {
        (Some(nm), Some(prog)) => {
            s.exec = vec![prog, "-q".into(), "-t".into(), "30".into()];
            s.after.push(nm.clone());
        }
        _ => {
            s.comments.push("waits for a default route on an interface other than lo".into());
            s.exec = vec![paths::find(root, &["graninit"])?, "wait-online".into(), "--timeout".into(), "30".into()];
        }
    }
    Some(s)
}

/// Units that configure the network: what `network-online` can wait for.
pub fn is_network_daemon(name: &str) -> bool {
    matches!(
        name,
        "NetworkManager" | "dhcpcd" | "dhclient" | "udhcpc" | "wpa_supplicant" | "connman" | "iwd" | "networking" | "netifrc" | "network" | "dhcpcd-eth0" | "systemd-networkd"
    ) || name.starts_with("net.")
        || name.starts_with("dhcpcd@")
        || name.starts_with("wpa_supplicant@")
}

/// The graninit.conf written when there is none.
pub fn default_conf(getty: Option<&str>) -> String {
    let mut s = String::from(
        "# /etc/graninit/graninit.conf, written by `graninit import`\n\n\
         [graninit]\n\
         log_dir = \"/var/log/graninit\"\n\
         ctrl_alt_del = \"reboot\"\n\
         services_dir = [\"/etc/graninit/services.d\"]\n\n\
         [getty]\n\
         ttys = [\"tty1\", \"tty2\", \"tty3\", \"tty4\", \"tty5\", \"tty6\"]\n",
    );
    match getty {
        Some(p) => s.push_str(&format!("program = {}\n", toml_quote(p))),
        None => s.push_str("# No getty program was found; install agetty (util-linux) or BusyBox.\n"),
    }
    s.push_str("\n[env]\nPATH = \"/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin\"\n");
    s
}

// ------------------------------------------------------------------ driver

pub struct Options {
    pub root: String,
    pub out: Option<String>,
    /// `None` inside: `--from none`.
    pub from: Option<Option<Source>>,
    pub user: bool,
    pub system_defaults: bool,
    pub dry_run: bool,
    pub force: bool,
}

fn systemd_user_skipped(name: &str) -> bool {
    name.starts_with("systemd-")
        || matches!(
            name,
            "dbus" | "dbus-broker" | "dbus-daemon" | "pipewire-session-manager" | "grub-boot-success" | "xdg-user-dirs-update"
        )
}

fn resolve_user_out_dir(opts: &Options) -> String {
    let root = opts.root.as_str();
    if let Some(o) = &opts.out {
        return o.clone();
    }
    if opts.system_defaults {
        return paths::under(root, "/etc/graninit/user/services.d");
    }
    if root.is_empty() {
        if let Some(cfg) = crate::dbus_bridge::read_env_var("XDG_CONFIG_HOME").filter(|s| !s.is_empty()) {
            return format!("{}/graninit/services.d", cfg.trim_end_matches('/'));
        }
        if let Some(home) = crate::dbus_bridge::read_env_var("HOME").filter(|s| !s.is_empty()) {
            return format!("{}/.config/graninit/services.d", home.trim_end_matches('/'));
        }
    }
    paths::under(root, "/etc/graninit/user/services.d")
}

fn user_systemd_dirs(root: &str, system_defaults: bool) -> Vec<String> {
    let mut dirs = Vec::new();
    if !system_defaults && root.is_empty() {
        if let Some(cfg) = crate::dbus_bridge::read_env_var("XDG_CONFIG_HOME").filter(|s| !s.is_empty()) {
            dirs.push(format!("{}/systemd/user", cfg.trim_end_matches('/')));
        } else if let Some(home) = crate::dbus_bridge::read_env_var("HOME").filter(|s| !s.is_empty()) {
            dirs.push(format!("{}/.config/systemd/user", home.trim_end_matches('/')));
        }
    }
    for d in [
        "/etc/systemd/user",
        "/run/systemd/user",
        "/usr/local/lib/systemd/user",
        "/usr/lib/systemd/user",
        "/lib/systemd/user",
    ] {
        dirs.push(d.to_string());
    }
    dirs
}

fn import_systemd_user(root: &str, sh: &str, system_defaults: bool, notes: &mut Vec<String>) -> Vec<Spec> {
    const WANTS_DIRS: [&str; 8] = [
        "default.target.wants",
        "sockets.target.wants",
        "graphical-session-pre.target.wants",
        "graphical-session.target.wants",
        "plasma-workspace.target.wants",
        "plasma-core.target.wants",
        "gnome-session.target.wants",
        "pipewire.service.wants",
    ];
    let dirs = user_systemd_dirs(root, system_defaults);
    let alias_dirs: Vec<&str> = dirs.iter().map(String::as_str).collect();
    let mut queue: Vec<(String, bool)> = Vec::new();
    let mut queued_names: Vec<String> = Vec::new();
    let push_q = |q: &mut Vec<(String, bool)>, qnames: &mut Vec<String>, name: &str, on_demand: bool| {
        if name.is_empty() {
            return;
        }
        if let Some(pos) = q.iter().position(|(x, _)| x == name) {
            if !on_demand {
                q[pos].1 = false;
            }
            return;
        }
        qnames.push(name.to_string());
        q.push((name.to_string(), on_demand));
    };

    let mut timers: Vec<(String, String)> = Vec::new();
    let mut sockets: Vec<(String, Vec<String>)> = Vec::new();

    for d in &dirs {
        for wants in WANTS_DIRS {
            let rel = format!("{d}/{wants}");
            for entry in paths::list_dir(root, &rel) {
                if entry.ends_with(".service") {
                    let resolved = resolve_systemd_unit_alias_in(root, &entry, &alias_dirs);
                    push_q(&mut queue, &mut queued_names, &resolved, false);
                } else if let Some(stem) = entry.strip_suffix(".timer") {
                    if let Some(text) = read_systemd_unit_in(root, &entry, &dirs) {
                        let unit = ini_entries(&text)
                            .into_iter()
                            .find(|(s, k, _)| s == "Timer" && k == "Unit")
                            .map(|(_, _, v)| v)
                            .unwrap_or_else(|| format!("{stem}.service"));
                        let resolved = resolve_systemd_unit_alias_in(root, &unit, &alias_dirs);
                        push_q(&mut queue, &mut queued_names, &resolved, false);
                        timers.push((resolved, text));
                    }
                } else if entry.ends_with(".socket") {
                    let stem = entry.trim_end_matches(".socket");
                    if stem == "dbus" || systemd_user_skipped(stem) {
                        continue;
                    }
                    let Some(text) = read_systemd_unit_in(root, &entry, &dirs) else {
                        continue;
                    };
                    let service = ini_entries(&text)
                        .into_iter()
                        .find(|(s, k, _)| s == "Socket" && k == "Service")
                        .map(|(_, _, v)| v)
                        .unwrap_or_else(|| format!("{stem}.service"));
                    let resolved = resolve_systemd_unit_alias_in(root, &service, &alias_dirs);
                    match socket_tables_mode(&text, true) {
                        Ok(tables) => {
                            if let Some((_, existing)) = sockets.iter_mut().find(|(u, _)| u == &resolved) {
                                existing.extend(tables);
                            } else {
                                sockets.push((resolved.clone(), tables));
                            }
                            push_q(&mut queue, &mut queued_names, &resolved, false);
                        }
                        Err(why) => notes.push(format!("user systemd: {entry} skipped: {why}")),
                    }
                }
            }
        }
    }

    // D-Bus session-activated user services (`boot = false` unless already enabled).
    for svc_file in paths::list_dir(root, "/usr/share/dbus-1/services") {
        if !svc_file.ends_with(".service") {
            continue;
        }
        let path = paths::under(root, &format!("/usr/share/dbus-1/services/{svc_file}"));
        if let Ok(bytes) = sys::read_file(path.as_bytes(), 256 * 1024) {
            let content = String::from_utf8_lossy(&bytes);
            if let Some((_, _, target_unit)) = ini_entries(&content)
                .into_iter()
                .find(|(s, k, _)| s == "D-BUS Service" && k == "SystemdService")
            {
                let resolved = resolve_systemd_unit_alias_in(root, &target_unit, &alias_dirs);
                push_q(&mut queue, &mut queued_names, &resolved, true);
            }
        }
    }

    let mut specs = Vec::new();
    let mut seen: Vec<String> = Vec::new();
    let mut next = 0;
    while next < queue.len() {
        let (unit, on_demand_only) = queue[next].clone();
        next += 1;
        if seen.contains(&unit) {
            continue;
        }
        seen.push(unit.clone());
        let stem = unit.strip_suffix(".service").unwrap_or(&unit);
        if systemd_user_skipped(stem) || stem.ends_with('@') {
            continue;
        }
        let Some(text) = read_systemd_unit_in(root, &unit, &dirs) else {
            continue;
        };
        let timer = timers.iter().find(|(u, _)| u == &unit).map(|(_, t)| t.as_str());
        let mut spec = parse_systemd_mode(&unit, &text, timer, root, sh, true);
        if on_demand_only {
            spec.no_boot = true;
        }
        if let Some((_, tables)) = sockets.iter().find(|(u, _)| u == &unit) {
            spec.comments.push("socket activation: user supervisor holds the sockets".into());
            spec.extras.push(format!("sockets = [{}]", join(tables, ", ")));
        }
        for dep in spec.needs.iter_mut().chain(spec.after.iter_mut()) {
            let candidate = format!("{dep}.service");
            let resolved = resolve_systemd_unit_alias_in(root, &candidate, &alias_dirs);
            let mapped = clean_name(resolved.strip_suffix(".service").unwrap_or(&resolved));
            if mapped != *dep {
                *dep = mapped;
            }
        }
        for p in &spec.pulls {
            let resolved = resolve_systemd_unit_alias_in(root, p, &alias_dirs);
            if !seen.contains(&resolved) {
                push_q(&mut queue, &mut queued_names, &resolved, on_demand_only);
            }
        }
        specs.push(spec);
    }
    specs
}

pub fn plan_user(opts: &Options, notes: &mut Vec<String>) -> (Vec<Output>, Option<Source>) {
    let root = opts.root.as_str();
    let out_dir = resolve_user_out_dir(opts);
    let sh = if paths::is_executable_in(root, "/bin/sh") { "/bin/sh" } else { "/usr/bin/sh" };
    let exists = |p: &str| sys::lstat(p.as_bytes()).is_ok();
    let existing = existing_units(&out_dir);
    let mut newly: Vec<String> = Vec::new();
    let mut files: Vec<(String, Vec<Spec>)> = Vec::new();

    let take = |file: String, specs: Vec<Spec>, newly: &mut Vec<String>, files: &mut Vec<(String, Vec<Spec>)>, notes: &mut Vec<String>| {
        if exists(&format!("{out_dir}/{file}")) && !opts.force {
            files.push((file, Vec::new()));
            return;
        }
        let mut fresh = Vec::new();
        for s in specs {
            let elsewhere = existing.iter().find(|(n, f)| n == &s.name && f != &file);
            if let Some((_, f)) = elsewhere {
                notes.push(format!("{}: already defined in {f}, not written again", s.name));
            } else if newly.contains(&s.name) {
                notes.push(format!("{}: defined twice, the second one is left out", s.name));
            } else {
                newly.push(s.name.clone());
                fresh.push(s);
            }
        }
        files.push((file, fresh));
    };

    if let Some(bus) = paths::find_dbus(root) {
        let mut d = Spec { name: "dbus".into(), ..Spec::default() };
        d.comments.push("user session message bus".into());
        if bus.ends_with("dbus-broker-launch") {
            d.exec = vec![bus, "--scope".into(), "user".into()];
            d.extras.push("on_demand = false".into());
            d.extras.push("sockets = [{ listen = \"unix:%t/bus\", mode = \"0600\", name = \"dbus\" }]".into());
        } else {
            d.exec = vec![
                bus,
                "--session".into(),
                "--nofork".into(),
                "--nopidfile".into(),
                "--print-address=3".into(),
                "--address=unix:path=%t/bus".into(),
            ];
        }
        d.extras.push("ready = \"notify\"".into());
        d.extras.push("limit_nofile = 65536".into());
        take("10-dbus-session.gran".into(), vec![d], &mut newly, &mut files, notes);

        if let Some(g) = paths::find(root, &["graninit"]) {
            let mut db = Spec { name: "dbus-bridge".into(), ..Spec::default() };
            db.comments.push("user session org.freedesktop.systemd1 activation & Type=dbus readiness bridge".into());
            db.exec = vec![g, "dbus-bridge".into(), "--user".into()];
            db.needs.push("dbus".into());
            db.extras.push("ready = \"notify\"".into());
            db.extras.push("restart = \"always\"".into());
            take("15-dbus-bridge.gran".into(), vec![db], &mut newly, &mut files, notes);
        }
    }

    let user_specs = import_systemd_user(root, sh, opts.system_defaults, notes);
    let mut portals = Vec::new();
    let mut others = Vec::new();
    for s in user_specs {
        match s.name.as_str() {
            "pipewire" => take("20-pipewire.gran".into(), vec![s], &mut newly, &mut files, notes),
            "wireplumber" => take("21-wireplumber.gran".into(), vec![s], &mut newly, &mut files, notes),
            "pipewire-pulse" => take("22-pipewire-pulse.gran".into(), vec![s], &mut newly, &mut files, notes),
            n if n.starts_with("xdg-desktop-portal") || n.starts_with("plasma-xdg-desktop-portal") => portals.push(s),
            _ => others.push(s),
        }
    }
    if !portals.is_empty() {
        take("30-portals.gran".into(), portals, &mut newly, &mut files, notes);
    }
    for s in others {
        let file = format!("50-{}.gran", s.name);
        take(file, vec![s], &mut newly, &mut files, notes);
    }

    let defined: Vec<String> = existing.iter().map(|(n, _)| n.clone()).chain(newly).collect();
    let known = |n: &str| defined.iter().any(|d| d == n);
    let mut outputs = Vec::new();
    for (file, specs) in &files {
        let path = format!("{out_dir}/{file}");
        if specs.is_empty() {
            if exists(&path) {
                outputs.push(Output { path, text: String::new(), kept: true });
            }
            continue;
        }
        let mut text = String::from("# Written by `graninit import --user`; edit freely.\n");
        for s in specs {
            text.push('\n');
            text.push_str(&render(s, &known));
        }
        outputs.push(Output { path, text, kept: false });
    }
    (outputs, Some(Source::Systemd))
}

/// A file `import` would write.
pub struct Output {
    pub path: String,
    pub text: String,
    /// It exists and was left alone.
    pub kept: bool,
}

/// Unit names defined by the `.gran` files of `dir`.
fn existing_units(dir: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for f in paths::list_dir("", dir) {
        if !f.ends_with(".gran") {
            continue;
        }
        if let Ok(bytes) = sys::read_file(format!("{dir}/{f}").as_bytes(), 1 << 20) {
            if let Ok(table) = crate::config::parse(&bytes) {
                for (name, _) in table.entries {
                    out.push((name, f.clone()));
                }
            }
        }
    }
    out
}

/// Works out every file to write. Pure apart from reading under `root`.
pub fn plan(opts: &Options, notes: &mut Vec<String>) -> (Vec<Output>, Option<Source>) {
    let root = opts.root.as_str();
    let out_dir = opts.out.clone().unwrap_or_else(|| paths::under(root, "/etc/graninit/services.d"));
    let conf_path = paths::under(root, "/etc/graninit/graninit.conf");
    let sh = if paths::is_executable_in(root, "/bin/sh") { "/bin/sh" } else { "/usr/bin/sh" };
    let exists = |p: &str| sys::lstat(p.as_bytes()).is_ok();

    let existing = existing_units(&out_dir);
    let mut newly: Vec<String> = Vec::new();
    let mut files: Vec<(String, Vec<Spec>)> = Vec::new();
    // A file that is already there keeps its units. A unit already defined in
    // another file is not written a second time: the loader rejects duplicates.
    let take = |file: String, specs: Vec<Spec>, newly: &mut Vec<String>, files: &mut Vec<(String, Vec<Spec>)>, notes: &mut Vec<String>| {
        if exists(&format!("{out_dir}/{file}")) && !opts.force {
            files.push((file, Vec::new()));
            return;
        }
        let mut fresh = Vec::new();
        for s in specs {
            let elsewhere = existing.iter().find(|(n, f)| n == &s.name && f != &file);
            if let Some((_, f)) = elsewhere {
                notes.push(format!("{}: already defined in {f}, not written again", s.name));
            } else if newly.contains(&s.name) {
                notes.push(format!("{}: defined twice, the second one is left out", s.name));
            } else {
                newly.push(s.name.clone());
                fresh.push(s);
            }
        }
        files.push((file, fresh));
    };

    for (file, specs) in base_files(root, sh) {
        take(file.to_string(), specs, &mut newly, &mut files, notes);
    }
    let source = match opts.from {
        Some(s) => s,
        None => detect_source(root),
    };
    let services = match source {
        Some(Source::Systemd) => import_systemd(root, sh, notes),
        Some(Source::Runit) => import_runit(root, sh, notes),
        Some(Source::Openrc) => import_openrc(root, sh, notes),
        Some(Source::Sysv) => import_sysv(root, sh, notes),
        None => Vec::new(),
    };
    for spec in services {
        let file = format!("50-{}.gran", spec.name);
        take(file, vec![spec], &mut newly, &mut files, notes);
    }
    let service_names: Vec<String> = files
        .iter()
        .filter(|(f, _)| f.starts_with("50-"))
        .flat_map(|(_, specs)| specs.iter().filter(|s| !s.no_boot).map(|s| s.name.clone()))
        .collect();
    let dm_services: Vec<String> = files
        .iter()
        .filter(|(f, _)| f.starts_with("50-"))
        .flat_map(|(_, specs)| specs.iter().map(|s| s.name.clone()))
        .collect();
    take(
        "01-targets.gran".to_string(),
        target_specs_with_dm(&service_names, &dm_services),
        &mut newly,
        &mut files,
        notes,
    );
    let mut online_wanted = false;
    for (_, specs) in &files {
        for s in specs {
            online_wanted |= s.needs.contains(&NETWORK_ONLINE.to_string()) || s.after.contains(&NETWORK_ONLINE.to_string());
        }
    }
    let online_defined = newly.contains(&NETWORK_ONLINE.to_string()) || existing.iter().any(|(n, _)| n == NETWORK_ONLINE);
    // Waiting for a network that nothing imported brings up would only cost
    // 30 s at every boot (a VM without a NIC, a machine whose network is
    // configured elsewhere): no network daemon, no `network-online`.
    let net_daemon = newly.iter().chain(existing.iter().map(|(n, _)| n)).any(|n| is_network_daemon(n));
    if online_wanted && !online_defined && !net_daemon {
        notes.push(format!("{NETWORK_ONLINE}: no network daemon is imported (NetworkManager, dhcpcd, wpa_supplicant, connman, iwd, ifupdown...), so nothing would bring the network up; units ordered after network-online.target start without waiting"));
    } else if online_wanted && !online_defined {
        match network_online_spec(root, &newly) {
            Some(spec) => take("30-network-online.gran".to_string(), vec![spec], &mut newly, &mut files, notes),
            None => notes.push(format!("{NETWORK_ONLINE}: neither nm-online nor graninit is installed here; units ordered after network-online.target start without waiting")),
        }
    }

    let defined: Vec<String> = existing.iter().map(|(n, _)| n.clone()).chain(newly).collect();
    // Built-in units are always there.
    let known = |n: &str| defined.iter().any(|d| d == n) || n == "rescue-sh" || n.starts_with("getty@");
    let mut outputs = Vec::new();
    for (file, specs) in &files {
        let path = format!("{out_dir}/{file}");
        if specs.is_empty() {
            if exists(&path) {
                outputs.push(Output { path, text: String::new(), kept: true });
            }
            continue;
        }
        let mut text = String::from("# Written by `graninit import`; edit freely (it never overwrites existing files).\n");
        for s in specs {
            text.push('\n');
            text.push_str(&render(s, &known));
        }
        outputs.push(Output { path, text, kept: false });
    }
    if exists(&conf_path) && !opts.force {
        outputs.push(Output { path: conf_path, text: String::new(), kept: true });
    } else {
        outputs.push(Output { path: conf_path, text: default_conf(paths::find_getty(root).as_deref()), kept: false });
    }
    (outputs, source)
}

pub fn run(args: &[&str]) -> i32 {
    let mut opts = Options {
        root: String::new(),
        out: None,
        from: None,
        user: false,
        system_defaults: false,
        dry_run: false,
        force: false,
    };
    let mut it = args.iter();
    while let Some(&a) = it.next() {
        let mut value = |name: &str| match it.next() {
            Some(v) => Ok(v.to_string()),
            None => Err(format!("{name} needs a value")),
        };
        let r: Result<(), String> = match a {
            "-h" | "--help" => {
                print(1, cold_str(&USAGE_BYTES));
                return 0;
            }
            "--user" => {
                opts.user = true;
                Ok(())
            }
            "--system-defaults" => {
                opts.system_defaults = true;
                Ok(())
            }
            "--root" => value("--root").map(|v| opts.root = if v == "/" { String::new() } else { v.trim_end_matches('/').to_string() }),
            "--out" => value("--out").map(|v| opts.out = Some(v)),
            "--from" => value("--from").and_then(|v| {
                opts.from = Some(match v.as_str() {
                    "auto" => return Ok(()),
                    "systemd" => Some(Source::Systemd),
                    "runit" => Some(Source::Runit),
                    "openrc" => Some(Source::Openrc),
                    "sysv" => Some(Source::Sysv),
                    "none" => None,
                    other => return Err(format!("unknown source '{other}'")),
                });
                Ok(())
            }),
            "--dry-run" | "-n" => {
                opts.dry_run = true;
                Ok(())
            }
            "--force" => {
                opts.force = true;
                Ok(())
            }
            other => Err(format!("unknown option '{other}'")),
        };
        if let Err(e) = r {
            print(2, &format!("graninit: import: {e}\n{}", cold_str(&USAGE_BYTES)));
            return 2;
        }
    }

    let mut notes = Vec::new();
    let (outputs, source) = if opts.user {
        plan_user(&opts, &mut notes)
    } else {
        plan(&opts, &mut notes)
    };
    match source {
        Some(s) => print(1, &format!("importing {} services\n", s.name())),
        None if opts.from.is_none() => print(1, "no systemd, runit, OpenRC or SysV services found to import\n"),
        None => {}
    }
    let mut failed = false;
    for o in &outputs {
        if o.kept {
            print(1, &format!("kept     {}\n", o.path));
            continue;
        }
        if opts.dry_run {
            print(1, &format!("==> {} <==\n{}\n", o.path, o.text));
            continue;
        }
        if let Some(dir) = o.path.rfind('/').map(|i| &o.path[..i]) {
            let _ = sys::mkdirs(dir.as_bytes(), 0o755);
        }
        match sys::write_file(o.path.as_bytes(), o.text.as_bytes(), 0o644) {
            Ok(()) => print(1, &format!("wrote    {}\n", o.path)),
            Err(e) => {
                failed = true;
                print(2, &format!("graninit: import: cannot write {}: {e}\n", o.path));
            }
        }
    }
    for n in &notes {
        print(1, &format!("note: {n}\n"));
    }
    if !opts.dry_run && !failed {
        print(1, "Review the files, then run 'graninit check'.\n");
    }
    if failed { 1 } else { 0 }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::paths::tests::{alpine, arch, debian, fedora, void, Tree};

    fn units_of(text: &str) -> Vec<crate::config::UnitCfg> {
        let table = crate::config::parse(text.as_bytes()).unwrap_or_else(|e| panic!("{e}\n{text}"));
        table
            .entries
            .into_iter()
            .map(|(name, v)| {
                let crate::config::Value::Table(t) = v else { panic!("{name}") };
                crate::config::UnitCfg::from_table(&name, t, "test").unwrap_or_else(|e| panic!("{e}\n{text}"))
            })
            .collect()
    }

    /// Runs the import planner on `tree` and checks the result is a unit set
    /// graninit loads without a single error, with every program present in
    /// the tree. Returns the files by name.
    fn import_into(tree: &Tree) -> (Vec<(String, String)>, Option<Source>, Vec<String>) {
        let opts = Options {
            root: tree.root.clone(),
            out: None,
            from: None,
            user: false,
            system_defaults: false,
            dry_run: true,
            force: false,
        };
        let mut notes = Vec::new();
        let (outputs, source) = plan(&opts, &mut notes);
        let mut files = Vec::new();
        let mut all = Vec::new();
        for o in outputs {
            let name = o.path.rsplit('/').next().unwrap().to_string();
            if o.kept {
                if name.ends_with(".gran") {
                    all.extend(units_of(&String::from_utf8(sys::read_file(o.path.as_bytes(), 1 << 20).unwrap()).unwrap()));
                }
                files.push((name, String::new()));
                continue;
            }
            assert!(o.path.starts_with(&tree.root), "{} written outside --root", o.path);
            if name.ends_with(".gran") {
                all.extend(units_of(&o.text));
            } else {
                let table = crate::config::parse(o.text.as_bytes()).unwrap();
                crate::config::GlobalCfg::from_table(table, "graninit.conf").unwrap();
            }
            files.push((name, o.text));
        }
        // Files already in the unit directory that import did not touch.
        let out_dir = format!("{}/etc/graninit/services.d", tree.root);
        for f in paths::list_dir("", &out_dir) {
            if f.ends_with(".gran") && !files.iter().any(|(n, _)| n == &f) {
                all.extend(units_of(&String::from_utf8(sys::read_file(format!("{out_dir}/{f}").as_bytes(), 1 << 20).unwrap()).unwrap()));
            }
        }
        let mut errors = Vec::new();
        crate::loader::link_before(&mut all);
        let (_, broken) = crate::loader::order(&all, &mut errors);
        assert!(errors.is_empty() && broken.is_empty(), "{errors:?}");
        for u in &all {
            for prog in u.exec.first().map(String::as_str).into_iter().chain(u.program()) {
                assert!(prog.starts_with('/'), "{}: bare program {prog}", u.name);
                assert!(paths::is_executable_in(&tree.root, prog), "{}: {prog} is not in the tree", u.name);
            }
        }
        (files, source, notes)
    }

    fn file<'a>(files: &'a [(String, String)], name: &str) -> &'a str {
        files.iter().find(|(n, _)| n == name).map(|(_, t)| t.as_str()).unwrap_or_else(|| panic!("no {name}: {:?}", files.iter().map(|f| &f.0).collect::<Vec<_>>()))
    }

    /// The `[name]` section of a rendered file, up to the next one.
    fn section<'a>(text: &'a str, name: &str) -> &'a str {
        let head = format!("[{name}]\n");
        let start = text.find(&head).unwrap_or_else(|| panic!("no [{name}] in:\n{text}"));
        let rest = &text[start + head.len()..];
        &text[start..start + head.len() + rest.find("\n[").unwrap_or(rest.len())]
    }

    fn dbus_section(text: &str) -> &str {
        section(text, "dbus")
    }

    /// Arch with two services that want the network up: one the usual way
    /// (Wants= + After=), one with Requires=.
    fn wants_network(t: &Tree) {
        let lib = "usr/lib/systemd/system";
        t.exe("usr/bin/dhcpcd");
        t.file(&format!("{lib}/dhcpcd.service"), "[Service]\nExecStart=/usr/bin/dhcpcd -B\n");
        t.link("etc/systemd/system/multi-user.target.wants/dhcpcd.service", &format!("/{lib}/dhcpcd.service"));
        wants_network_without_daemon(t);
    }

    /// The same two services, with nothing that brings the network up.
    fn wants_network_without_daemon(t: &Tree) {
        let lib = "usr/lib/systemd/system";
        t.exe("usr/bin/nginx").exe("usr/bin/rsyncd");
        t.file(&format!("{lib}/nginx.service"), "[Unit]\nWants=network-online.target\nAfter=network-online.target network.target\n[Service]\nExecStart=/usr/bin/nginx\n");
        t.file(&format!("{lib}/rsyncd.service"), "[Unit]\nRequires=network-online.target\n[Service]\nExecStart=/usr/bin/rsyncd --no-detach\n");
        for s in ["nginx", "rsyncd"] {
            t.link(&format!("etc/systemd/system/multi-user.target.wants/{s}.service"), &format!("/{lib}/{s}.service"));
        }
    }

    #[test]
    fn targets_are_written_and_pull_the_imported_services() {
        let t = arch();
        t.exe("usr/local/sbin/graninit");
        wants_network(&t);
        let (files, _, _) = import_into(&t);
        let text = file(&files, "01-targets.gran");
        let units = units_of(text);
        let get = |n: &str| units.iter().find(|u| u.name == n).unwrap_or_else(|| panic!("no {n} in:\n{text}"));
        for n in ["local-fs.target", "basic.target", "network-online.target", "multi-user.target", "graphical.target"] {
            assert_eq!(get(n).kind, crate::config::Kind::Target, "{n}");
            assert!(!get(n).boot, "a target does not start by itself unless asked for: {n}");
        }
        assert_eq!(get("local-fs.target").after, vec!["fstab"]);
        let multi = get("multi-user.target");
        assert!(multi.wants().iter().any(|w| w == "nginx") && multi.wants().iter().any(|w| w == "dhcpcd"), "{text}");
        assert!(multi.wants().iter().any(|w| w == "basic.target"));
        // What is not installed is not listed (no udevd, dbus or elogind here).
        assert!(!multi.wants().iter().any(|w| w == "elogind"), "{text}");
        assert_eq!(get("network-online.target").wants(), ["network-online"], "{text}");
        // The generated files still load together.
        let mut errors = Vec::new();
        let dir = std::env::temp_dir().join(format!("graninit-import-targets-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        for (n, body) in &files {
            std::fs::write(dir.join(n), body).unwrap();
        }
        let loaded = crate::loader::load(&[dir.to_string_lossy().into_owned()], &mut errors);
        assert!(loaded.cyclic.is_empty(), "{errors:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn socket_units_become_sockets_of_their_service() {
        let t = |text: &str| socket_tables(text);
        assert_eq!(
            t("[Socket]\nListenStream=/run/cups/cups.sock\nListenStream=127.0.0.1:631\nListenStream=[::1]:631\nListenStream=8080\nListenDatagram=0.0.0.0:5353\nListenDatagram=/run/x/log\nListenSequentialPacket=/run/x/seq\nListenFIFO=/run/x/fifo\nSocketMode=0660\nFileDescriptorName=main\n").unwrap(),
            vec![
                "{ listen = \"unix:/run/cups/cups.sock\", mode = \"0660\", name = \"main\" }",
                "{ listen = \"tcp:127.0.0.1:631\", name = \"main\" }",
                "{ listen = \"tcp6:[::1]:631\", name = \"main\" }",
                "{ listen = \"tcp6:[::]:8080\", name = \"main\" }",
                "{ listen = \"udp:0.0.0.0:5353\", name = \"main\" }",
                "{ listen = \"unixgram:/run/x/log\", mode = \"0660\", name = \"main\" }",
                "{ listen = \"unixseq:/run/x/seq\", mode = \"0660\", name = \"main\" }",
                "{ listen = \"fifo:/run/x/fifo\", mode = \"0660\", name = \"main\" }",
            ]
        );
        assert_eq!(t("[Socket]\nListenStream=@abstract\n").unwrap(), vec!["{ listen = \"unix:@abstract\" }"]);
        assert_eq!(t("[Socket]\nListenNetlink=route 1\n").unwrap(), vec!["{ listen = \"netlink:route:1\" }"]);
        for (text, why) in [
            ("[Socket]\nListenStream=/run/x\nAccept=yes\n", "Accept=yes"),
            ("[Socket]\nListenFIFO=@badfifo\n", "abstract"),
            ("[Socket]\nListenSpecial=/dev/x\n", "ListenSpecial"),
            ("[Socket]\nListenStream=localhost:80\n", "name"),
            ("[Socket]\n", "nothing"),
        ] {
            assert!(t(text).unwrap_err().contains(why), "{text}");
        }
        // The generated tables are what the loader accepts.
        let tables = t("[Socket]\nListenStream=/run/a.sock\nListenStream=[::]:99\nListenFIFO=/run/f\nSocketMode=0600\nFileDescriptorName=n1\n").unwrap();
        let text = format!("[svc]\nexec = [\"/bin/x\"]\nsockets = [{}]\n", tables.join(", "));
        let doc = crate::config::parse(text.as_bytes()).unwrap();
        let crate::config::Value::Table(tbl) = doc.entries[0].1.clone() else { panic!() };
        let u = crate::config::UnitCfg::from_table("svc", tbl, "t").unwrap();
        assert_eq!(u.sockets().len(), 3);
        assert_eq!(u.sockets()[0].name, "n1");
    }

    #[test]
    fn socket_activated_services_are_imported_with_their_sockets() {
        let t = arch();
        let lib = "usr/lib/systemd/system";
        t.exe("usr/bin/cupsd").exe("usr/bin/other");
        t.file(&format!("{lib}/cups.service"), "[Service]\nExecStart=/usr/bin/cupsd -f\n");
        t.file(&format!("{lib}/cups.socket"), "[Socket]\nListenStream=/run/cups/cups.sock\nSocketMode=0666\n");
        t.link("etc/systemd/system/sockets.target.wants/cups.socket", &format!("/{lib}/cups.socket"));
        // One that cannot be handed over keeps its old treatment.
        t.file(&format!("{lib}/other.service"), "[Service]\nExecStart=/usr/bin/other\n");
        t.file(&format!("{lib}/other.socket"), "[Socket]\nListenStream=/run/o\nAccept=yes\n");
        t.link("etc/systemd/system/sockets.target.wants/other.socket", &format!("/{lib}/other.socket"));
        let (files, _, notes) = import_into(&t);
        let cups = file(&files, "50-cups.gran");
        let u = &units_of(cups)[0];
        assert_eq!(u.sockets().len(), 1, "{cups}");
        assert!(u.on_demand());
        assert!(!files.iter().any(|(n, _)| n == "50-other.gran"), "a service whose only way in is a per-connection socket is not imported");
        assert!(notes.iter().any(|n| n.contains("other.socket") && n.contains("Accept=yes")), "{notes:?}");
    }

    #[test]
    fn seat_and_login_daemons_are_imported_when_installed() {
        let t = arch();
        t.exe("usr/bin/seatd").exe("usr/bin/greetd").exe("usr/bin/turnstiled").exe("usr/bin/dbus-daemon");
        t.file("etc/group", "root:x:0:\nseat:x:975:\nvideo:x:985:\n");
        let (files, _, _) = import_into(&t);
        let sys = file(&files, "20-system.gran");
        let units = units_of(sys);
        let get = |n: &str| units.iter().find(|u| u.name == n).unwrap_or_else(|| panic!("no {n} in:\n{sys}"));
        assert!(get("seatd").exec[0].ends_with("/seatd") && get("seatd").exec[1..] == ["-g", "seat"], "the seat group is used: {:?}", get("seatd").exec);
        assert!(get("seatd").boot, "seatd starts at boot when it is the only seat manager");
        assert!(get("turnstile").exec[0].ends_with("/turnstiled"));
        assert!(!get("greetd").boot, "a login manager is not started unasked");
        // elogind and seatd must not both start.
        let t = arch();
        t.exe("usr/bin/seatd").exe("usr/bin/dbus-daemon").exe("usr/lib/elogind/elogind");
        let (files, _, _) = import_into(&t);
        let text = file(&files, "20-system.gran");
        let units = units_of(text);
        assert!(!units.iter().find(|u| u.name == "seatd").unwrap().boot, "{text}");
        assert!(units.iter().find(|u| u.name == "elogind").unwrap().boot);
    }

    #[test]
    fn sandboxing_watchdog_and_persistent_timers_are_imported() {
        let t = arch();
        t.exe("usr/bin/daemon");
        let svc = "[Service]\nExecStart=/usr/bin/daemon\nNoNewPrivileges=yes\nPrivateTmp=yes\nProtectSystem=full\n\
                   ReadWritePaths=/var/lib/d -/var/cache/d %t/x\nReadOnlyPaths=/srv\n\
                   CapabilityBoundingSet=CAP_NET_BIND_SERVICE CAP_CHOWN\nAmbientCapabilities=CAP_NET_BIND_SERVICE\nWatchdogSec=30\n";
        let timer = "[Timer]\nOnCalendar=*-*-* 03:00:00\nPersistent=true\n";
        let spec = parse_systemd("d.service", svc, Some(timer), &t.root, "/bin/sh");
        let text = render(&spec, &|_| true);
        let u = &units_of(&text)[0];
        let sb = u.sandbox().unwrap_or_else(|| panic!("no sandbox in:\n{text}"));
        assert!(sb.private_tmp && sb.no_new_privs() && sb.protect_system == crate::config::ProtectSystem::Full, "{text}");
        assert_eq!(sb.read_write, ["/var/lib/d", "/var/cache/d", "/run/x"], "{text}");
        assert_eq!(sb.read_only, ["/srv"]);
        assert_eq!(sb.cap_bounding, Some(1 << 10 | 1 << 0));
        assert_eq!(sb.cap_ambient, 1 << 10);
        assert_eq!(u.watchdog_ms(), 30_000);
        assert!(u.persistent() && !u.timezone_utc() && u.cron.is_some(), "{text}");
        // `~` is every capability but these; an explicit UTC stays UTC.
        let spec = parse_systemd(
            "e.service",
            "[Service]\nExecStart=/usr/bin/daemon\nCapabilityBoundingSet=~CAP_SYS_ADMIN CAP_SYS_MODULE\n",
            Some("[Timer]\nOnCalendar=*-*-* 04:00:00 UTC\n"),
            &t.root,
            "/bin/sh",
        );
        let u = &units_of(&render(&spec, &|_| true))[0];
        let bound = u.sandbox().unwrap().cap_bounding.unwrap();
        assert_eq!(bound & (1 << 21 | 1 << 16), 0, "SYS_ADMIN and SYS_MODULE are dropped");
        assert_eq!(bound & 1 << 10, 1 << 10, "the others stay");
        assert!(u.timezone_utc());
    }

    #[test]
    fn network_online_target_becomes_a_wait_online_oneshot() {
        let t = arch();
        t.exe("usr/local/sbin/graninit");
        wants_network(&t);
        let (files, _, _) = import_into(&t);
        let online = file(&files, "30-network-online.gran");
        let unit = &units_of(online)[0];
        assert_eq!(unit.name, "network-online");
        assert_eq!(unit.kind, crate::config::Kind::Oneshot, "{online}");
        assert_eq!(unit.exec, vec!["/usr/local/sbin/graninit", "wait-online", "--timeout", "30"], "{online}");
        // Ordered after it, never made to need it: offline, they still start.
        for s in ["nginx", "rsyncd"] {
            let text = file(&files, &format!("50-{s}.gran"));
            let u = &units_of(text)[0];
            assert!(u.after.iter().any(|a| a == "network-online"), "{text}");
            assert!(!u.needs.iter().any(|a| a == "network-online"), "{text}");
            assert!(!text.contains("network-online.target"), "{text}");
        }
        // network.target still has no counterpart.
        assert!(file(&files, "50-nginx.gran").contains("# dependencies with no graninit unit here: network.target\n"));
    }

    #[test]
    fn network_online_uses_nm_online_with_networkmanager() {
        let t = arch();
        t.exe("usr/local/sbin/graninit").exe("usr/bin/NetworkManager").exe("usr/bin/nm-online");
        wants_network(&t);
        let lib = "usr/lib/systemd/system";
        t.file(&format!("{lib}/NetworkManager.service"), "[Unit]\nWants=network.target\n[Service]\nType=dbus\nExecStart=/usr/bin/NetworkManager --no-daemon\n");
        t.file(&format!("{lib}/NetworkManager-wait-online.service"), "[Service]\nType=oneshot\nExecStart=/usr/bin/nm-online -s -q\n");
        t.link("etc/systemd/system/multi-user.target.wants/NetworkManager.service", &format!("/{lib}/NetworkManager.service"));
        t.link("etc/systemd/system/network-online.target.wants/NetworkManager-wait-online.service", &format!("/{lib}/NetworkManager-wait-online.service"));
        let (files, _, _) = import_into(&t);
        let online = file(&files, "30-network-online.gran");
        let unit = &units_of(online)[0];
        assert_eq!(unit.exec, vec!["/usr/sbin/nm-online", "-q", "-t", "30"], "{online}");
        assert_eq!(unit.after, vec!["NetworkManager"], "{online}");
        assert!(!files.iter().any(|(n, _)| n == "50-NetworkManager-wait-online.gran"), "the wait-online service was imported as well");

        // nm-online without NetworkManager running it would fail at once.
        let t = arch();
        t.exe("usr/local/sbin/graninit").exe("usr/bin/nm-online");
        wants_network(&t);
        let (files, _, _) = import_into(&t);
        assert!(file(&files, "30-network-online.gran").contains("\"wait-online\""));
    }

    #[test]
    fn network_online_is_only_written_when_wanted_and_possible() {
        // Nobody orders itself after the network: no unit.
        let t = arch();
        t.exe("usr/local/sbin/graninit");
        let (files, _, _) = import_into(&t);
        assert!(!files.iter().any(|(n, _)| n == "30-network-online.gran"));

        // Neither nm-online nor graninit under --root: the dependency is left
        // out (a comment), as before, and the units still load and start.
        let t = arch();
        wants_network(&t);
        let (files, _, notes) = import_into(&t);
        assert!(!files.iter().any(|(n, _)| n == "30-network-online.gran"));
        assert!(file(&files, "50-nginx.gran").contains("# dependencies with no graninit unit here: network.target, network-online\n"), "{}", file(&files, "50-nginx.gran"));
        assert!(notes.iter().any(|n| n.starts_with("network-online: neither nm-online nor graninit")), "{notes:?}");

        // No network daemon among the imported units: nothing would bring the
        // network up, so nobody waits for it (a VM without a NIC booted with a
        // 30 s timeout).
        let t = arch();
        t.exe("usr/local/sbin/graninit");
        wants_network_without_daemon(&t);
        let (files, _, notes) = import_into(&t);
        assert!(!files.iter().any(|(n, _)| n == "30-network-online.gran"));
        assert!(notes.iter().any(|n| n.starts_with("network-online: no network daemon is imported")), "{notes:?}");
        assert!(!units_of(file(&files, "50-nginx.gran"))[0].after.iter().any(|a| a == "network-online"));

        // A network-online the administrator wrote is used, not replaced.
        let t = arch();
        t.exe("usr/local/sbin/graninit");
        wants_network(&t);
        t.file("etc/graninit/services.d/99-mine.gran", "[network-online]\ntype = \"oneshot\"\nexec = [\"/usr/bin/sh\", \"-c\", \"true\"]\n");
        let (files, _, _) = import_into(&t);
        assert!(!files.iter().any(|(n, _)| n == "30-network-online.gran"));
        assert!(units_of(file(&files, "50-nginx.gran"))[0].after.iter().any(|a| a == "network-online"));
    }

    #[test]
    fn on_calendar_to_cron() {
        let c = |v: &str| map_on_calendar(v);
        // Debian trixie's apt-daily.timer and e2scrub_all.timer.
        assert_eq!(c("*-*-* 6,18:00").as_deref(), Some("0 6,18 * * *"));
        assert_eq!(c("Sun *-*-* 03:10:00").as_deref(), Some("10 3 * * 0"));
        assert_eq!(c("*-*-* 06:00").as_deref(), Some("0 6 * * *"));
        assert_eq!(c("daily").as_deref(), Some("@daily"));
        assert_eq!(c("Mon..Fri 08..17:0/15").as_deref(), Some("0/15 8-17 * * 1,2,3,4,5"));
        assert_eq!(c("Fri..Sun,Wed *-*-01 00:00:00 UTC").as_deref(), Some("0 0 1 * 5,6,0,3"));
        assert_eq!(c("*-12-25").as_deref(), Some("0 0 25 12 *"));
        assert_eq!(c("Saturday").as_deref(), Some("0 0 * * 6"));
        for v in ["*-*-* 00:00:30", "2027-*-* 00:00", "*-*~01", "Sun..Mon", "*-*-* 25:00", "Europe/Berlin", "", "Mo"] {
            assert_eq!(c(v), None, "{v}");
        }
        for v in ["0/15 8-17 * * 1,2,3,4,5", "0 0 1 * 5,6,0,3", "10 3 * * 0"] {
            assert!(crate::time::CronSpec::parse(v).is_ok(), "{v}");
        }
    }

    #[test]
    fn exec_lines_like_systemd() {
        let l = split_exec("-/usr/bin/foo --a=\"b c\" 'd e' f\\ g");
        assert!(l.ignore_failure);
        assert_eq!(l.argv, vec!["/usr/bin/foo", "--a=b c", "d e", "f g"]);
        assert_eq!(split_exec("@/usr/sbin/daemon my-name -f").argv, vec!["/usr/sbin/daemon", "-f"]);
        assert!(split_exec(":/bin/echo $HOME").literal);
        assert_eq!(split_exec("+!/bin/true").argv, vec!["/bin/true"]);
        assert_eq!(sh_word("$OPTS"), "$OPTS");
        assert_eq!(sh_word("--x=${A}"), "\"--x=${A}\"");
        assert_eq!(sh_word("cost $$5"), "\"cost \\$5\"");
        assert_eq!(sh_quote("it's"), "'it'\\''s'");
        assert_eq!(sh_quote("/usr/bin/x"), "/usr/bin/x");
    }

    #[test]
    fn systemd_service_conversion() {
        let t = debian();
        t.file("etc/passwd", "root:x:0:0::/root:/bin/sh\n").exe("usr/sbin/sshd");
        let svc = "[Unit]\n\
            Description=OpenBSD Secure Shell server\n\
            After=network.target auditd.service\n\
            ConditionPathExists=!/etc/ssh/sshd_not_to_be_run\n\
            [Service]\n\
            EnvironmentFile=-/etc/default/ssh\n\
            ExecStartPre=/usr/sbin/sshd -t\n\
            ExecStart=/usr/sbin/sshd -D $SSHD_OPTS\n\
            ExecReload=/bin/kill -HUP $MAINPID\n\
            KillMode=process\n\
            Restart=on-failure\n\
            RuntimeDirectory=sshd\n\
            RuntimeDirectoryMode=0755\n\
            ProtectSystem=strict\n";
        let spec = parse_systemd("ssh.service", svc, None, &t.root, "/bin/sh");
        assert_eq!(spec.exec, vec!["/bin/sh", "-c", "exec /usr/sbin/sshd -D $SSHD_OPTS"]);
        assert_eq!(spec.exec_pre, vec![vec!["/usr/sbin/sshd", "-t"]]);
        assert_eq!(spec.create_dirs, vec!["/run/sshd"]);
        assert_eq!(spec.env_file, vec!["-/etc/default/ssh"]);
        assert!(!spec.no_boot, "the negated condition holds");
        assert!(spec.after.contains(&"auditd".to_string()) && spec.after.contains(&"fstab".to_string()));
        assert!(spec.skipped_deps.contains(&"network.target".to_string()));
        let text = render(&spec, &|n| n == "fstab");
        assert!(text.contains("# dependencies with no graninit unit here: network.target, auditd"), "{text}");
        assert!(text.contains("exec_pre = [[\"/usr/sbin/sshd\", \"-t\"]]"), "{text}");
        assert!(text.contains("condition_path_exists = \"!/etc/ssh/sshd_not_to_be_run\""), "{text}");
        assert!(text.contains("RUNTIME_DIRECTORY = \"/run/sshd\""), "{text}");
        assert!(text.contains("protect_system = \"strict\""), "{text}");
        let u = &units_of(&text)[0];
        assert_eq!((u.name.as_str(), u.after.clone(), u.restart), ("ssh", vec!["fstab".to_string()], crate::config::Restart::OnFailure));
        assert_eq!(u.kill_mode, crate::config::KillMode::Process);

        // A template instance, a forking daemon, a missing Restart=.
        let tpl = "[Service]\nType=forking\nPIDFile=%t/openvpn-%i.pid\nExecStart=/usr/sbin/openvpn --config /etc/openvpn/%i.conf --writepid %t/openvpn-%i.pid\nExecStop=/bin/kill $MAINPID\n";
        let s = parse_systemd("openvpn@office.service", tpl, None, &t.root, "/bin/sh");
        assert_eq!(s.name, "openvpn@office");
        assert!(!s.oneshot && s.exec_stop.is_empty(), "$MAINPID kill unnecessary for forking");
        assert!(s.extras.contains(&"ready = \"forking\"".to_string()), "{:?}", s.extras);
        assert!(s.extras.contains(&"pid_file = \"/run/openvpn-office.pid\"".to_string()), "{:?}", s.extras);
        assert_eq!(s.exec[2], "/etc/openvpn/office.conf");
        assert_eq!(s.exec[4], "/run/openvpn-office.pid");
        let daemon = parse_systemd("d.service", "[Service]\nExecStart=/bin/true\n", None, &t.root, "/bin/sh");
        assert!(daemon.extras.contains(&"restart = \"never\"".to_string()), "systemd's default is Restart=no");

        // DynamicUser=yes produces dynamic_user = true and starts cleanly; missing regular user stays boot = false.
        let dyn_user = parse_systemd("x.service", "[Service]\nDynamicUser=yes\nExecStart=/bin/true\n", None, &t.root, "/bin/sh");
        assert!(!dyn_user.no_boot);
        assert!(dyn_user.extras.contains(&"dynamic_user = true".to_string()));
        let ghost = parse_systemd("y.service", "[Service]\nUser=ghost\nExecStart=/bin/true\n", None, &t.root, "/bin/sh");
        assert!(ghost.no_boot);
        assert!(units_of(&render(&ghost, &|_| true))[0].boot == false);

        // Specifiers, Type=dbus, StateDirectoryMode, + root hook, RandomizedDelaySec.
        t.file("etc/hostname", "f45box\n");
        let full = parse_systemd(
            "polkit.service",
            "[Unit]\nConditionVirtualization=vm\n[Service]\nType=dbus\nBusName=org.freedesktop.PolicyKit1\nUser=root\nStateDirectory=polkit\nStateDirectoryMode=0750\nExecStartPre=+/usr/sbin/sshd -t\nExecStart=/usr/sbin/sshd -H %H -S %S\nExecPost=/bin/true\nExecStartPost=/bin/true\n",
            Some("[Timer]\nOnCalendar=daily\nRandomizedDelaySec=120s\n"),
            &t.root,
            "/bin/sh",
        );
        assert!(full.extras.contains(&"ready = \"dbus\"".to_string()));
        assert!(full.extras.contains(&"bus_name = \"org.freedesktop.PolicyKit1\"".to_string()));
        assert!(full.extras.contains(&"condition_virtualization = \"vm\"".to_string()));
        assert!(full.extras.contains(&"jitter_ms = 120000".to_string()));
        assert_eq!(full.exec_pre, vec![vec!["+/usr/sbin/sshd", "-t"]]);
        assert_eq!(full.exec_post, vec![vec!["/bin/true"]]);
        assert_eq!(full.exec[2], "f45box");
        assert_eq!(full.exec[4], "/var/lib");
        let rendered = render(&full, &|_| true);
        assert!(rendered.contains("mode = \"0750\""), "{rendered}");

        // A bare ExecStart is resolved inside the tree; a timer becomes cron.
        let job = parse_systemd("backup.service", "[Service]\nType=oneshot\nExecStart=udevadm info\n", Some("[Timer]\nOnCalendar=daily\n"), &t.root, "/bin/sh");
        assert_eq!(job.exec[0], "/bin/udevadm");
        assert!(units_of(&render(&job, &|_| true))[0].cron.is_some());
        // Line continuations.
        let cont = parse_systemd("c.service", "[Service]\nExecStart=/bin/echo a \\\n   b\n", None, "", "/bin/sh");
        assert_eq!(cont.exec, vec!["/bin/echo", "a", "b"]);
    }

    #[test]
    fn imports_an_arch_systemd_system() {
        let t = arch();
        t.file("etc/passwd", "root:x:0:0::/root:/bin/sh\nhttp:x:33:33::/srv/http:/usr/bin/nologin\n");
        t.exe("usr/bin/sshd").exe("usr/bin/nginx").exe("usr/bin/redis-server").exe("usr/bin/certbot");
        t.file("usr/lib/systemd/system/sshd.service", "[Unit]\nDescription=OpenSSH Daemon\nWants=sshdgenkeys.service\nAfter=sshdgenkeys.service network.target\n[Service]\nExecStart=/usr/bin/sshd -D\nRestart=always\n");
        t.file("usr/lib/systemd/system/sshdgenkeys.service", "[Service]\nType=oneshot\nExecStart=/usr/bin/ssh-keygen -A\n");
        t.exe("usr/bin/ssh-keygen");
        t.file("usr/lib/systemd/system/nginx.service", "[Unit]\nRequires=redis.service\nAfter=redis.service\n[Service]\nType=forking\nUser=http\nExecStart=/usr/bin/nginx\n");
        t.file("usr/lib/systemd/system/redis.service", "[Service]\nType=notify\nExecStart=/usr/bin/redis-server\n");
        t.file("etc/systemd/system/nginx.service.d/override.conf", "[Service]\nLimitNOFILE=4096\n");
        t.file("usr/lib/systemd/system/certbot.service", "[Service]\nType=oneshot\nExecStart=/usr/bin/certbot renew\n");
        t.file("usr/lib/systemd/system/certbot.timer", "[Timer]\nOnCalendar=*-*-* 03:30:00\n");
        t.file("usr/lib/systemd/system/systemd-resolved.service", "[Service]\nExecStart=/usr/lib/systemd/systemd-resolved\n");
        t.file("usr/lib/systemd/system/getty@.service", "[Service]\nExecStart=-/sbin/agetty %I\n");
        t.file("usr/lib/systemd/system/cups.socket", "[Socket]\n");
        t.link("etc/systemd/system/multi-user.target.wants/sshd.service", "/usr/lib/systemd/system/sshd.service");
        t.link("etc/systemd/system/multi-user.target.wants/nginx.service", "/usr/lib/systemd/system/nginx.service");
        t.link("etc/systemd/system/multi-user.target.wants/systemd-resolved.service", "/usr/lib/systemd/system/systemd-resolved.service");
        t.link("etc/systemd/system/getty.target.wants/getty@tty1.service", "/usr/lib/systemd/system/getty@.service");
        t.link("etc/systemd/system/sockets.target.wants/cups.socket", "/usr/lib/systemd/system/cups.socket");
        t.link("etc/systemd/system/timers.target.wants/certbot.timer", "/usr/lib/systemd/system/certbot.timer");
        t.link("etc/systemd/system/multi-user.target.wants/masked.service", "/dev/null");
        t.link("etc/systemd/system/masked.service", "/dev/null");

        let (files, source, notes) = import_into(&t);
        assert_eq!(source, Some(Source::Systemd));
        let early = file(&files, "00-early.gran");
        assert!(early.contains("program = \"/usr/sbin/modprobe\""), "{early}");
        assert!(early.contains("program = \"/usr/sbin/loadkeys\""), "{early}");
        let dev = file(&files, "10-devices.gran");
        assert!(dev.contains("exec = [\"/usr/lib/systemd/systemd-udevd\"]"), "{dev}");
        assert!(dev.contains("/usr/sbin/udevadm trigger"), "{dev}");
        let system = file(&files, "20-system.gran");
        assert!(system.contains("exec = [\"/usr/sbin/dbus-daemon\", \"--system\", \"--nofork\", \"--nopidfile\", \"--print-address=3\"]"), "{system}");
        assert!(dbus_section(&system).contains("ready = \"notify\""), "{system}");
        assert!(file(&files, "graninit.conf").contains("program = \"/usr/sbin/agetty\""));
        // Enabled, pulled in by Wants/Requires, from a timer; with drop-ins.
        assert!(file(&files, "50-sshd.gran").contains("after = [\"sshdgenkeys\", \"fstab\"]"));
        assert!(file(&files, "50-sshdgenkeys.gran").contains("exec = [\"/usr/sbin/ssh-keygen\", \"-A\"]") || file(&files, "50-sshdgenkeys.gran").contains("/usr/bin/ssh-keygen"));
        let nginx = file(&files, "50-nginx.gran");
        assert!(nginx.contains("needs = [\"redis\"]") && nginx.contains("limit_nofile = 4096") && nginx.contains("user = \"http\""), "{nginx}");
        assert!(file(&files, "50-redis.gran").contains("ready = \"notify\""));
        assert!(file(&files, "50-certbot.gran").contains("cron = \"30 3 * * *\""));
        // systemd's own units, gettys, sockets and masked units are not imported.
        for absent in ["50-systemd-resolved.gran", "50-getty@tty1.gran", "50-masked.gran", "50-cups.gran"] {
            assert!(!files.iter().any(|(n, _)| n == absent), "{absent} was imported");
        }
        assert!(notes.iter().any(|n| n.contains("cups.socket")), "{notes:?}");
    }

    #[test]
    fn imports_on_debian_fedora_alpine_and_void() {
        // Debian (split-usr): /lib/systemd/systemd-udevd, /sbin/agetty.
        let d = debian();
        d.exe("usr/sbin/cron");
        d.file("lib/systemd/system/cron.service", "[Service]\nExecStart=/usr/sbin/cron -f $EXTRA_OPTS\nEnvironmentFile=-/etc/default/cron\n");
        d.link("etc/systemd/system/multi-user.target.wants/cron.service", "/lib/systemd/system/cron.service");
        let (files, source, _) = import_into(&d);
        assert_eq!(source, Some(Source::Systemd));
        assert!(file(&files, "10-devices.gran").contains("\"/lib/systemd/systemd-udevd\""));
        assert!(file(&files, "00-early.gran").contains("program = \"/sbin/modprobe\""));
        assert!(file(&files, "graninit.conf").contains("program = \"/sbin/agetty\""));
        assert!(file(&files, "50-cron.gran").contains("exec = [\"/bin/sh\", \"-c\", \"exec /usr/sbin/cron -f $EXTRA_OPTS\"]"));

        // Fedora: dbus-broker only, with activation socket.
        let f = fedora();
        let (files, _, _) = import_into(&f);
        let system = file(&files, "20-system.gran");
        assert!(system.contains("exec = [\"/usr/sbin/dbus-broker-launch\", \"--scope\", \"system\"]"), "{system}");
        assert!(dbus_section(&system).contains("ready = \"notify\""), "{system}");
        assert!(dbus_section(&system).contains("unix:/run/dbus/system_bus_socket"), "{system}");
        assert!(dbus_section(&system).contains("on_demand = false"), "{system}");
        assert!(!file(&files, "20-system.gran").contains("machine-id"));
        let dev = file(&files, "10-devices.gran");
        assert!(dev.contains("netlink:kobject-uevent:1"), "{dev}");
        assert!(dev.contains("unixseq:/run/udev/control"), "{dev}");
        let sock_abs = socket_tables("[Socket]\nListenStream=@/tmp/.X11-unix/X0\nListenNetlink=kobject-uevent 1\n").unwrap();
        assert_eq!(sock_abs.len(), 2);
        assert!(sock_abs[0].contains("unix:@/tmp/.X11-unix/X0"));
        assert!(sock_abs[1].contains("netlink:kobject-uevent:1"));

        // Alpine: OpenRC, mdev, BusyBox getty; no loadkeys/setfont.
        let a = alpine();
        a.link("sbin/init", "/bin/busybox").exe("sbin/openrc-run").exe("usr/sbin/crond");
        a.file("etc/init.d/crond", "#!/sbin/openrc-run\ndepend() {\n\tneed localmount\n\tuse logger net\n}\n").exe("etc/init.d/crond");
        a.file("etc/init.d/networking", "#!/sbin/openrc-run\ndepend() {\n\tneed localmount\n}\n").exe("etc/init.d/networking");
        a.file("etc/init.d/hostname", "#!/sbin/openrc-run\n").exe("etc/init.d/hostname");
        a.link("etc/runlevels/default/crond", "/etc/init.d/crond").link("etc/runlevels/boot/networking", "/etc/init.d/networking").link("etc/runlevels/boot/hostname", "/etc/init.d/hostname");
        let (files, source, _) = import_into(&a);
        assert_eq!(source, Some(Source::Openrc));
        assert!(file(&files, "10-devices.gran").contains("[\"/sbin/mdev\", \"-s\"]"));
        assert!(file(&files, "graninit.conf").contains("program = \"/sbin/getty\""));
        let crond = file(&files, "50-crond.gran");
        assert!(crond.contains("exec = [\"/etc/init.d/crond\", \"--nodeps\", \"start\"]") && crond.contains("exec_stop = [\"/etc/init.d/crond\", \"--nodeps\", \"stop\"]"), "{crond}");
        assert!(crond.contains("needs = [\"fstab\", \"openrc-compat\"]") && crond.contains("\"networking\""), "{crond}");
        assert!(!files.iter().any(|(n, _)| n == "50-hostname.gran"), "graninit sets the hostname itself");
        let early = file(&files, "00-early.gran");
        assert!(early.contains("loadkeys is not installed here"), "{early}");

        // Void: runit, eudev, elogind.
        let v = void();
        v.link("sbin/init", "runit-init").exe("usr/bin/runit-init").exe("usr/bin/sshd");
        v.file("etc/sv/sshd/run", "#!/bin/sh\nexec /usr/bin/sshd -D\n").exe("etc/sv/sshd/run");
        v.file("etc/sv/NetworkManager/run", "#!/bin/sh\nsv check dbus >/dev/null || exit 1\nexec NetworkManager -n\n").exe("etc/sv/NetworkManager/run");
        v.file("etc/sv/NetworkManager/down", "");
        v.file("etc/sv/agetty-tty1/run", "#!/bin/sh\n").exe("etc/sv/agetty-tty1/run");
        for s in ["sshd", "NetworkManager", "agetty-tty1", "udevd", "dbus"] {
            v.link(&format!("var/service/{s}"), &format!("/etc/sv/{s}"));
        }
        let (files, source, _) = import_into(&v);
        assert_eq!(source, Some(Source::Runit));
        assert!(file(&files, "10-devices.gran").contains("\"/usr/sbin/udevd\""));
        assert!(file(&files, "20-system.gran").contains("\"/usr/libexec/elogind/elogind\""));
        assert!(file(&files, "50-sshd.gran").contains("exec = [\"/etc/sv/sshd/run\"]"));
        let nm = file(&files, "50-NetworkManager.gran");
        let nm_exec = nm.lines().find(|l| l.starts_with("exec =")).unwrap();
        assert!(nm.contains("needs = [\"dbus\"]") && nm.contains("boot = false") && !nm_exec.contains("sv check"), "{nm}");
        assert!(!files.iter().any(|(n, _)| n.contains("agetty") || n == "50-udevd.gran" || n == "50-dbus.gran"));
    }

    #[test]
    fn import_never_overwrites_or_duplicates() {
        let t = void();
        t.file("etc/graninit/services.d/10-devices.gran", "[udevd]\nexec = [\"/usr/bin/udevd\", \"--debug\"]\n");
        t.file("etc/graninit/services.d/99-mine.gran", "[dbus]\nexec = [\"/usr/bin/dbus-daemon\", \"--system\", \"--nofork\"]\n");
        t.file("etc/graninit/graninit.conf", "[graninit]\nquiet = true\n");
        let (files, _, notes) = import_into(&t);
        assert_eq!(file(&files, "10-devices.gran"), "", "an existing file is kept");
        assert_eq!(file(&files, "graninit.conf"), "");
        assert!(!file(&files, "20-system.gran").contains("[dbus]"), "dbus is already defined in 99-mine.gran");
        assert!(file(&files, "20-system.gran").contains("[elogind]"), "elogind still depends on the existing dbus");
        assert!(notes.iter().any(|n| n.contains("dbus: already defined in 99-mine.gran")), "{notes:?}");

        // Writing for real, twice: the second run changes nothing.
        let opts = Options {
            root: t.root.clone(),
            out: None,
            from: None,
            user: false,
            system_defaults: false,
            dry_run: false,
            force: false,
        };
        let mut notes = Vec::new();
        for (o, _) in plan(&opts, &mut notes).0.iter().filter(|o| !o.kept).map(|o| (o, ())) {
            sys::write_file(o.path.as_bytes(), o.text.as_bytes(), 0o644).unwrap();
        }
        let before = t.read("etc/graninit/services.d/00-early.gran");
        assert!(plan(&opts, &mut notes).0.iter().all(|o| o.kept), "second run rewrote something");
        assert_eq!(t.read("etc/graninit/services.d/00-early.gran"), before);
        assert!(t.read("etc/graninit/services.d/10-devices.gran").contains("--debug"));
    }

    #[test]
    fn runit_and_rc_scripts() {
        let (deps, body) = runit_script("#!/bin/sh\n[ -r conf ] && . ./conf\nsv check dbus >/dev/null || exit 1\nsv -w 5 start udevd wpa_supplicant || exit 1\nexec foo\n");
        assert_eq!(deps, vec!["dbus", "udevd", "wpa_supplicant"]);
        assert_eq!(body.unwrap(), "[ -r conf ] && . ./conf\nexec foo");
        assert_eq!(runit_script("#!/bin/sh\nexec foo\n"), (vec![], None));
        let (need, after) = openrc_depend("#!/sbin/openrc-run\ndepend() {\n  need net localmount\n  use dns logger\n  after firewall\n}\nstart() { :; }\n");
        assert_eq!(need, vec!["networking", "fstab"]);
        assert_eq!(after, vec!["dns", "syslog", "firewall"]);
        assert_eq!(lsb_depends("### BEGIN INIT INFO\n# Required-Start:    $remote_fs $syslog\n# Should-Start: $time avahi\n### END INIT INFO\n"), vec!["fstab", "syslog", "avahi"]);
    }

    #[test]
    fn sysv_runlevel_links() {
        let t = debian();
        // Devuan: no systemd units enabled, sysvinit rc links.
        t.file("etc/inittab", "id:3:initdefault:\n").exe("etc/init.d/ssh").exe("etc/init.d/procps").exe("etc/init.d/rsyslog");
        t.file("etc/init.d/ssh", "#!/bin/sh\n### BEGIN INIT INFO\n# Required-Start: $remote_fs $syslog\n### END INIT INFO\n");
        t.link("etc/rc3.d/S01rsyslog", "../init.d/rsyslog").link("etc/rc3.d/S02ssh", "../init.d/ssh").link("etc/rc3.d/S01procps", "../init.d/procps").link("etc/rc2.d/S03other", "../init.d/other");
        let (files, source, _) = import_into(&t);
        assert_eq!(source, Some(Source::Sysv));
        let ssh = file(&files, "50-ssh.gran");
        assert!(ssh.contains("after = [\"fstab\", \"rsyslog\"") || ssh.contains("\"fstab\""), "{ssh}");
        assert!(!files.iter().any(|(n, _)| n == "50-procps.gran" || n == "50-other.gran"));
        assert!(files.iter().any(|(n, _)| n == "50-rsyslog.gran"));
    }

    #[test]
    fn imports_fedora_dbus_services_display_manager_and_syslogd() {
        let f = fedora();
        f.exe("usr/local/sbin/graninit");
        f.exe("usr/bin/plasmalogin");
        f.exe("usr/lib/polkit-1/polkitd");
        f.file(
            "usr/lib/systemd/system/plasmalogin.service",
            "[Unit]\nDescription=Plasma Login\n[Service]\nExecStart=/usr/bin/plasmalogin\n",
        );
        f.link("etc/systemd/system/display-manager.service", "/usr/lib/systemd/system/plasmalogin.service");
        f.file(
            "usr/lib/systemd/system/polkit.service",
            "[Service]\nType=dbus\nBusName=org.freedesktop.PolicyKit1\nEnvironmentFile=/etc/a\nEnvironmentFile=\nEnvironmentFile=-/etc/b /etc/c\nExecStart=/usr/lib/polkit-1/polkitd\n",
        );
        f.file(
            "usr/share/dbus-1/system-services/org.freedesktop.PolicyKit1.service",
            "[D-BUS Service]\nName=org.freedesktop.PolicyKit1\nExec=/usr/lib/polkit-1/polkitd --no-debug\nSystemdService=dbus-org.freedesktop.PolicyKit1.service\n",
        );
        f.link("etc/systemd/system/dbus-org.freedesktop.PolicyKit1.service", "/usr/lib/systemd/system/polkit.service");

        let (files, _, _) = import_into(&f);
        let sys = file(&files, "20-system.gran");
        assert!(sys.contains("[syslogd]"), "{sys}");
        assert!(sys.contains("unixgram:/dev/log"), "{sys}");
        assert!(sys.contains("[dbus-bridge]"), "{sys}");
        assert!(!sys.contains("[journal-sink]"), "{sys}");

        let polkit = file(&files, "50-polkit.gran");
        assert!(polkit.contains("ready = \"dbus\""), "{polkit}");
        assert!(polkit.contains("bus_name = \"org.freedesktop.PolicyKit1\""), "{polkit}");
        assert!(polkit.contains("env_file = [\"-/etc/b\", \"/etc/c\"]"), "{polkit}");
        assert!(polkit.contains("boot = false"), "{polkit}");

        let dm = file(&files, "50-plasmalogin.gran");
        assert!(dm.contains("boot = false"), "{dm}");
        assert!(dm.contains("\"logind\"") && dm.contains("\"dbus\"") && dm.contains("\"dbus-bridge\""), "{dm}");
        assert!(sys.contains("[logind]"), "{sys}");
        assert!(sys.contains("logind"), "{sys}");
        let targets = file(&files, "01-targets.gran");
        assert!(targets.contains("plasmalogin"), "{targets}");
    }

    #[test]
    fn imports_fedora_and_arch_user_session_units_preserving_percent_t() {
        let f = fedora();
        f.exe("usr/local/sbin/graninit");
        f.exe("usr/bin/pipewire");
        f.exe("usr/bin/wireplumber");
        f.exe("usr/bin/pipewire-pulse");
        f.exe("usr/libexec/xdg-desktop-portal");
        f.exe("usr/libexec/xdg-desktop-portal-kde");
        f.file(
            "usr/lib/systemd/user/pipewire.socket",
            "[Socket]\nListenStream=%t/pipewire-0\nSocketMode=0660\n",
        );
        f.file(
            "usr/lib/systemd/user/pipewire.service",
            "[Unit]\nRequires=pipewire.socket dbus.service\n[Service]\nExecStart=/usr/bin/pipewire\n",
        );
        f.file(
            "usr/lib/systemd/user/wireplumber.service",
            "[Unit]\nAfter=pipewire.service dbus.service\nBindsTo=pipewire.service\n[Service]\nExecStart=/usr/bin/wireplumber\nEnvironment=GIO_USE_VFS=local\n",
        );
        f.file(
            "usr/lib/systemd/user/pipewire-pulse.socket",
            "[Socket]\nListenStream=%t/pulse/native\n",
        );
        f.file(
            "usr/lib/systemd/user/pipewire-pulse.service",
            "[Unit]\nRequires=pipewire-pulse.socket\nAfter=pipewire.service pipewire-session-manager.service\n[Service]\nExecStart=/usr/bin/pipewire-pulse\n",
        );
        f.file(
            "usr/lib/systemd/user/xdg-desktop-portal.service",
            "[Service]\nType=dbus\nBusName=org.freedesktop.portal.Desktop\nExecStart=/usr/libexec/xdg-desktop-portal\n",
        );
        f.file(
            "usr/share/dbus-1/services/org.freedesktop.portal.Desktop.service",
            "[D-BUS Service]\nName=org.freedesktop.portal.Desktop\nSystemdService=xdg-desktop-portal.service\n",
        );
        f.link("etc/systemd/user/sockets.target.wants/pipewire.socket", "/usr/lib/systemd/user/pipewire.socket");
        f.link("etc/systemd/user/sockets.target.wants/pipewire-pulse.socket", "/usr/lib/systemd/user/pipewire-pulse.socket");
        f.link("etc/systemd/user/pipewire.service.wants/wireplumber.service", "/usr/lib/systemd/user/wireplumber.service");
        f.link("usr/lib/systemd/user/pipewire-session-manager.service", "/usr/lib/systemd/user/wireplumber.service");

        let opts = Options {
            root: f.root.clone(),
            out: None,
            from: None,
            user: true,
            system_defaults: true,
            dry_run: true,
            force: false,
        };
        let mut notes = Vec::new();
        let (outputs, _) = plan_user(&opts, &mut notes);
        let dbus_sess = outputs.iter().find(|o| o.path.ends_with("10-dbus-session.gran")).unwrap();
        assert!(dbus_sess.text.contains("dbus-broker-launch") && dbus_sess.text.contains("unix:%t/bus"), "{}", dbus_sess.text);
        let bridge = outputs.iter().find(|o| o.path.ends_with("15-dbus-bridge.gran")).unwrap();
        assert!(bridge.text.contains("dbus-bridge") && bridge.text.contains("--user"), "{}", bridge.text);
        let pw = outputs.iter().find(|o| o.path.ends_with("20-pipewire.gran")).unwrap();
        assert!(pw.text.contains("unix:%t/pipewire-0") && pw.text.contains("0660"), "{}", pw.text);
        let wp = outputs.iter().find(|o| o.path.ends_with("21-wireplumber.gran")).unwrap();
        assert!(wp.text.contains("GIO_USE_VFS"), "{}", wp.text);
        let pp = outputs.iter().find(|o| o.path.ends_with("22-pipewire-pulse.gran")).unwrap();
        assert!(pp.text.contains("unix:%t/pulse/native") && pp.text.contains("\"wireplumber\""), "{}", pp.text);
        let portals = outputs.iter().find(|o| o.path.ends_with("30-portals.gran")).unwrap();
        assert!(portals.text.contains("boot = false") && portals.text.contains("org.freedesktop.portal.Desktop"), "{}", portals.text);
    }
}

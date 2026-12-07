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
usage: graninit import [--root DIR] [--out DIR] [--from SOURCE] [--dry-run] [--force]

Writes graninit units for this system: early boot (fstab, hostname, sysctl,
lo, modules, console), the device manager, D-Bus, and every service the
current init system enables. Existing files are left alone.

  --root DIR     read the system installed under DIR (default /)
  --out DIR      unit directory (default DIR/etc/graninit/services.d)
  --from SOURCE  auto (default), systemd, runit, openrc, sysv, or none
                 (none: only early boot, devices and D-Bus)
  --dry-run      print what would be written instead of writing it
  --force        overwrite files that already exist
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
        out.push_str(&format!("create_dirs = {}\n", toml_array(&spec.create_dirs)));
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
    multi.wants.extend(["basic.target", "udevd", "udev-trigger", "dbus", "elogind"].map(String::from));
    multi.wants.extend(services.iter().cloned());
    multi.after.push("basic.target".into());
    let mut graphical = t("graphical.target", "multi-user plus a display manager");
    graphical.wants.push("multi-user.target".into());
    graphical.wants.extend(services.iter().filter(|n| ["sddm", "gdm", "lightdm", "greetd", "lxdm", "ly"].contains(&n.as_str())).cloned());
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
            '+' | '!' | '|' => {}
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
    const NAMES: [&str; 7] = ["console-getty", "kmod-static-nodes", "ldconfig", "udev", "debug-shell", "sulogin", "NetworkManager-wait-online"];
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

/// Replaces unit specifiers (`%i`, `%n`, ...) in `value`.
fn specifiers(value: &str, unit: &str, instance: Option<&str>) -> String {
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
            Some('t') => out.push_str("/run"),
            Some('%') => out.push('%'),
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
    let stem = unit.strip_suffix(".service").unwrap_or(unit);
    let instance = stem.split_once('@').map(|(_, i)| i).filter(|i| !i.is_empty());
    let mut spec = Spec { name: clean_name(stem), ..Spec::default() };
    let mut description: Option<String> = None;
    let mut ty = String::from("simple");
    let mut pre: Vec<ExecLine> = Vec::new();
    let mut main: Vec<ExecLine> = Vec::new();
    let mut stop: Vec<ExecLine> = Vec::new();
    let mut restart: Option<String> = None;
    let mut user: Option<String> = None;
    let mut default_deps = true;
    let mut dynamic_user = false;
    let mut ignored: Vec<String> = Vec::new();
    let mut notes: Vec<String> = Vec::new();
    let mut start_timeout: Option<u64> = None;

    let dep = |spec: &mut Spec, list: u8, v: &str| {
        for tok in v.split_ascii_whitespace() {
            let tok = specifiers(tok, unit, instance);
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
        let v = specifiers(&raw, unit, instance);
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
            ("Unit", "ConditionPathExists") | ("Unit", "ConditionPathIsDirectory") => {
                let (negate, path) = match v.strip_prefix('!') {
                    Some(p) => (true, p),
                    None => (false, v),
                };
                if path.starts_with('/') {
                    let p = paths::under(root, path);
                    let holds = if key == "ConditionPathIsDirectory" {
                        matches!(sys::stat(p.as_bytes()), Ok(s) if s.is_dir())
                    } else {
                        sys::exists(p.as_bytes())
                    };
                    if holds == negate {
                        spec.no_boot = true;
                        notes.push(format!("{key}={v} does not hold here, so it does not start at boot"));
                    }
                }
            }
            ("Unit", k) if k.starts_with("Condition") || k.starts_with("Assert") => push_unique(&mut ignored, k),
            ("Service", "Type") => ty = v.to_string(),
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
            ("Service", "ExecStop") => {
                if v.is_empty() {
                    stop.clear();
                } else {
                    stop.push(split_exec(v));
                }
            }
            ("Service", "ExecStartPost") | ("Service", "ExecReload") | ("Service", "ExecStopPost") => push_unique(&mut ignored, &key),
            ("Service", "WorkingDirectory") => {
                let d = v.trim_start_matches('-');
                if d.starts_with('/') {
                    spec.extras.push(format!("chdir = {}", toml_quote(d)));
                }
            }
            ("Service", "User") => user = Some(v.to_string()),
            ("Service", "Group") => spec.extras.push(format!("group = {}", toml_quote(v))),
            ("Service", "DynamicUser") => dynamic_user = matches!(v, "yes" | "true" | "1"),
            ("Service", "UMask") => spec.extras.push(format!("umask = {}", toml_quote(v))),
            ("Service", "Nice") => {
                if let Ok(n) = v.parse::<i32>() {
                    spec.extras.push(format!("nice = {n}"));
                }
            }
            ("Service", "OOMScoreAdjust") => {
                if let Ok(n) = v.parse::<i32>() {
                    spec.extras.push(format!("oom_score_adj = {n}"));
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
            ("Service", "EnvironmentFile") => push_unique(&mut spec.env_file, v),
            ("Service", "Restart") => restart = Some(v.to_string()),
            ("Service", "RestartSec") => {
                if let Some(ns) = crate::config::parse_duration_ns(v) {
                    spec.extras.push(format!("restart_delay_ms = {}", ns / 1_000_000));
                }
            }
            ("Service", "TimeoutStopSec") | ("Service", "TimeoutSec") => {
                if let Some(ns) = crate::config::parse_duration_ns(v) {
                    spec.extras.retain(|e| !e.starts_with("stop_timeout_ms"));
                    spec.extras.push(format!("stop_timeout_ms = {}", ns / 1_000_000));
                }
                if key == "TimeoutSec" {
                    start_timeout = crate::config::parse_duration_ns(v);
                }
            }
            ("Service", "TimeoutStartSec") => start_timeout = crate::config::parse_duration_ns(v),
            ("Service", "KillSignal") => match signal_name(v) {
                Some(s) => spec.extras.push(format!("stop_signal = \"{s}\"")),
                None => notes.push(format!("KillSignal={v} has no graninit equivalent")),
            },
            ("Service", "KillMode") => match v {
                "process" => spec.extras.push("kill_mode = \"process\"".into()),
                "control-group" | "cgroup" => spec.extras.push("kill_mode = \"cgroup\"".into()),
                "mixed" => spec.extras.push("kill_mode = \"mixed\"".into()),
                _ => {}
            },
            ("Service", "StandardOutput") => match v.split(':').next().unwrap_or("") {
                "null" => spec.extras.push("output = \"null\"".into()),
                "tty" | "journal+console" | "kmsg+console" | "syslog+console" => spec.extras.push("output = \"console\"".into()),
                _ => {}
            },
            ("Service", "MemoryMax") | ("Service", "MemoryLimit") => {
                spec.extras.push(format!("memory_max = {}", toml_quote(if v == "infinity" { "max" } else { v })))
            }
            ("Service", "MemoryHigh") => spec.extras.push(format!("memory_high = {}", toml_quote(if v == "infinity" { "max" } else { v }))),
            ("Service", "CPUQuota") => spec.extras.push(format!("cpu_quota = {}", toml_quote(v))),
            ("Service", "CPUWeight") => {
                if let Ok(n) = v.parse::<u32>() {
                    spec.extras.push(format!("cpu_weight = {n}"));
                }
            }
            ("Service", "TasksMax") => match v {
                "infinity" => spec.extras.push("pids_max = \"max\"".into()),
                n if n.parse::<u64>().is_ok() => spec.extras.push(format!("pids_max = {n}")),
                _ => push_unique(&mut ignored, "TasksMax"),
            },
            ("Service", "Delegate") => {
                if matches!(v, "yes" | "true" | "1") {
                    spec.extras.push("cgroup_delegate = true".into());
                }
            }
            ("Service", "LimitNOFILE") => spec.extras.extend(limit_line("limit_nofile", v)),
            ("Service", "LimitNPROC") => spec.extras.extend(limit_line("limit_nproc", v)),
            ("Service", "LimitMEMLOCK") => spec.extras.extend(limit_line("limit_memlock", v)),
            ("Service", "LimitCORE") => spec.extras.extend(limit_line("limit_core", v)),
            ("Service", "LimitAS") => spec.extras.extend(limit_line("limit_as", v)),
            ("Service", k @ ("RuntimeDirectory" | "StateDirectory" | "CacheDirectory" | "LogsDirectory" | "ConfigurationDirectory")) => {
                let base = match k {
                    "RuntimeDirectory" => "/run",
                    "StateDirectory" => "/var/lib",
                    "CacheDirectory" => "/var/cache",
                    "LogsDirectory" => "/var/log",
                    _ => "/etc",
                };
                for d in v.split_ascii_whitespace() {
                    let d = d.split(':').next().unwrap_or(d).trim_matches('/');
                    if !d.is_empty() && !d.split('/').any(|c| c == "..") {
                        // create_dirs never goes through a symlink: name
                        // /run, not its legacy alias /var/run.
                        let path = format!("{base}/{d}");
                        push_unique(&mut spec.create_dirs, &crate::config::legacy_run_alias(&path).unwrap_or(path));
                    }
                }
            }
            ("Service", "NoNewPrivileges") => {
                if matches!(v, "yes" | "true" | "1" | "on") {
                    spec.extras.push("no_new_privs = true".into());
                }
            }
            ("Service", "PrivateTmp") => {
                if matches!(v, "yes" | "true" | "1" | "on") {
                    spec.extras.push("private_tmp = true".into());
                }
            }
            ("Service", "ProtectSystem") => match v {
                "yes" | "true" | "1" | "on" => spec.extras.push("protect_system = true".into()),
                "full" => spec.extras.push("protect_system = \"full\"".into()),
                "strict" => spec.extras.push("protect_system = \"strict\"".into()),
                _ => {}
            },
            ("Service", k @ ("ReadOnlyPaths" | "ReadWritePaths")) => {
                let mut paths: Vec<String> = Vec::new();
                for p in v.split_ascii_whitespace() {
                    let p = p.trim_start_matches(['-', '+']);
                    if p.starts_with('/') && !p.contains('%') && !p.contains('$') {
                        push_unique(&mut paths, p);
                    } else {
                        push_unique(&mut ignored, k);
                    }
                }
                if !paths.is_empty() {
                    let key = if k == "ReadOnlyPaths" { "read_only_paths" } else { "read_write_paths" };
                    spec.extras.push(format!("{key} = {}", toml_array(&paths)));
                }
            }
            ("Service", k @ ("CapabilityBoundingSet" | "AmbientCapabilities")) => {
                // A leading `~` means every capability but these.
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
                    crate::config::capability_names().into_iter().filter(|n| !named.iter().any(|x| x.trim_start_matches("CAP_") == n.trim_start_matches("CAP_"))).collect()
                } else {
                    named
                };
                let key = if k == "CapabilityBoundingSet" { "cap_bounding" } else { "cap_ambient" };
                // An empty value (`CapabilityBoundingSet=`) resets the list in systemd:
                // here it is an empty list, which drops everything.
                if !v.trim().is_empty() || key == "cap_bounding" {
                    spec.extras.push(format!("{key} = {}", toml_array(&caps)));
                }
            }
            ("Service", "WatchdogSec") => match crate::config::parse_duration_ns(v) {
                Some(ns) if ns >= 100_000_000 => spec.extras.push(format!("watchdog_ms = {}", ns / 1_000_000)),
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
                _ => {}
            }
        }
        if !scheduled {
            spec.no_boot = true;
            notes.push("its timer could not be translated; start it by hand".into());
        } else if persistent && spec.extras.iter().any(|e| e.starts_with("cron =")) {
            spec.extras.push("persistent = true".into());
        }
        spec.extras.dedup();
    }

    match ty.as_str() {
        "oneshot" => spec.oneshot = true,
        "forking" => {
            spec.oneshot = true;
            notes.push("Type=forking: runs as a oneshot; graninit does not supervise the process it forks".into());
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
        spec.no_boot = true;
        notes.push("DynamicUser=yes: create a system user for it and set user = \"...\"; not started at boot until then".into());
    } else if let Some(u) = user.filter(|u| u != "root") {
        if !user_exists(root, &u) {
            spec.no_boot = true;
            notes.push(format!("user {u} does not exist in /etc/passwd; not started at boot"));
        }
        spec.extras.insert(0, format!("user = {}", toml_quote(&u)));
    }

    if default_deps {
        push_unique(&mut spec.after, "fstab");
        push_unique(&mut spec.after, "tmpfiles");
    }

    // The command: one program, or a shell line when systemd would have run
    // several commands or expanded variables.
    for line in pre.iter_mut().chain(main.iter_mut()).chain(stop.iter_mut()) {
        if let Some(prog) = line.argv.first_mut() {
            *prog = resolve_program(root, prog, &mut notes);
        }
    }
    let expands = |l: &ExecLine| !l.literal && l.argv.iter().any(|a| a.contains('$'));
    let needs_shell = !pre.is_empty() || main.len() > 1 || main.iter().any(expands);
    if main.is_empty() {
        notes.push("no ExecStart".into());
    } else if !needs_shell {
        spec.exec = core::mem::take(&mut main[0].argv);
    } else {
        let words = |l: &ExecLine| -> String { shell_line(l) };
        let mut parts: Vec<String> = pre.iter().map(|l| if l.ignore_failure { format!("{{ {} || :; }}", words(l)) } else { words(l) }).collect();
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
    if spec.oneshot {
        let stops: Vec<&ExecLine> = stop.iter().filter(|l| !l.argv.iter().any(|a| has(a, "MAINPID"))).collect();
        if stops.len() == 1 && !expands(stops[0]) {
            spec.exec_stop = stops[0].argv.clone();
        } else if !stops.is_empty() {
            let lines: Vec<String> = stops.iter().map(|l| shell_line(l)).collect();
            let line = join(&lines, "; ");
            spec.exec_stop = vec![sh.to_string(), "-c".to_string(), line];
        }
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
    let template = name.split_once('@').map(|(p, rest)| format!("{p}@{}", &rest[rest.rfind('.').unwrap_or(rest.len())..]));
    let mut text: Option<String> = None;
    'found: for candidate in core::iter::once(name.to_string()).chain(template.clone()) {
        for d in SYSTEMD_DIRS {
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
        for d in SYSTEMD_DIRS {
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
/// abstract or netlink sockets; listening on a name).
pub fn socket_tables(text: &str) -> Result<Vec<String>, String> {
    let mut listens: Vec<(String, String)> = Vec::new();
    let (mut mode, mut fdname) = (None::<String>, None::<String>);
    for (section, key, value) in ini_entries(text) {
        if section != "Socket" {
            continue;
        }
        match key.as_str() {
            "ListenStream" | "ListenDatagram" | "ListenSequentialPacket" | "ListenFIFO" => listens.push((key, value)),
            "SocketMode" => mode = Some(value),
            "FileDescriptorName" => fdname = Some(value),
            "Accept" if matches!(value.as_str(), "yes" | "true" | "1" | "on") => return Err("Accept=yes (one process per connection) is not supported".into()),
            "ListenNetlink" | "ListenSpecial" | "ListenMessageQueue" | "ListenUSBFunction" => return Err(format!("{key}= is not supported")),
            _ => {}
        }
    }
    if listens.is_empty() {
        return Err("it listens on nothing graninit supports".into());
    }
    let mut out = Vec::new();
    for (kind, value) in listens {
        let address = if value.starts_with('/') {
            let scheme = match kind.as_str() {
                "ListenStream" => "unix",
                "ListenDatagram" => "unixgram",
                "ListenSequentialPacket" => "unixseq",
                _ => "fifo",
            };
            format!("{scheme}:{value}")
        } else if value.starts_with('@') {
            return Err(format!("{value}: abstract sockets are not supported"));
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
        let mut t = format!("{{ listen = {}", toml_quote(&address));
        if let Some(m) = mode.as_deref().filter(|m| (address.starts_with("unix") || address.starts_with("fifo")) && !m.is_empty() && m.bytes().all(|b| (b'0'..=b'7').contains(&b))) {
            t.push_str(&format!(", mode = {}", toml_quote(m)));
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
/// `Wants=`.
fn import_systemd(root: &str, sh: &str, notes: &mut Vec<String>) -> Vec<Spec> {
    const NOT_AT_BOOT: [&str; 12] = [
        "shutdown", "halt", "poweroff", "reboot", "kexec", "sleep", "suspend", "hibernate", "hybrid-sleep", "suspend-then-hibernate", "getty", "rescue",
    ];
    let mut queue: Vec<String> = Vec::new();
    let mut timers: Vec<(String, String)> = Vec::new(); // (service, timer file text)
    // (service, `sockets` tables): what systemd's .socket units listen on.
    let mut sockets: Vec<(String, Vec<String>)> = Vec::new();
    for wants in paths::list_dir(root, "/etc/systemd/system") {
        let Some(target) = wants.strip_suffix(".target.wants") else { continue };
        if NOT_AT_BOOT.contains(&target) || target == "emergency" {
            continue;
        }
        for entry in paths::list_dir(root, &format!("/etc/systemd/system/{wants}")) {
            if entry.ends_with(".service") {
                push_unique(&mut queue, &entry);
            } else if let Some(stem) = entry.strip_suffix(".timer") {
                if let Some(text) = read_systemd_unit(root, &entry) {
                    let unit = ini_entries(&text)
                        .into_iter()
                        .find(|(s, k, _)| s == "Timer" && k == "Unit")
                        .map(|(_, _, v)| v)
                        .unwrap_or_else(|| format!("{stem}.service"));
                    push_unique(&mut queue, &unit);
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
                        push_unique(&mut queue, &service);
                        sockets.push((service, tables));
                    }
                    Err(why) => notes.push(format!("systemd: {entry} skipped: {why}; enable its .service instead")),
                }
            }
        }
    }
    // In order: enabled units by name, then what they pull in.
    let mut specs = Vec::new();
    let mut seen: Vec<String> = Vec::new();
    let mut next = 0;
    while next < queue.len() {
        let unit = queue[next].clone();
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
        if let Some((_, tables)) = sockets.iter().find(|(u, _)| u == &unit) {
            spec.comments.push("socket activation: PID 1 holds the sockets and starts it when something connects".into());
            spec.extras.push(format!("sockets = [{}]", join(tables, ", ")));
        }
        for p in &spec.pulls {
            if !seen.contains(p) {
                push_unique(&mut queue, p);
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
    let systemd_enabled = paths::list_dir(root, "/etc/systemd/system").iter().any(|d| d.ends_with(".target.wants"));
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

    let mut devices = Vec::new();
    match paths::find_device_manager(root) {
        Some(paths::DeviceManager::Udev { daemon, udevadm }) => {
            let mut d = Spec { name: "udevd".into(), ..Spec::default() };
            d.comments.push("device manager".into());
            d.exec = vec![daemon];
            d.after.push(root_fs.into());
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
    if let Some(bus) = paths::find_dbus(root) {
        let mut d = Spec { name: "dbus".into(), ..Spec::default() };
        d.comments.push("system message bus".into());
        // Dependents (elogind, NetworkManager, ...) start only once the bus
        // accepts connections, not as soon as the daemon has been spawned.
        if bus.ends_with("dbus-broker-launch") {
            d.comments.push("ready: dbus-broker-launch sends READY=1 to NOTIFY_SOCKET".into());
            d.exec = vec![bus, "--scope".into(), "system".into()];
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
        d.extras.push("ready = \"notify\"".into());
        d.extras.push("limit_nofile = 65536".into());
        system.push(d);
        if let Some(elogind) = paths::find_elogind(root) {
            let mut e = Spec { name: "elogind".into(), ..Spec::default() };
            e.comments.push("seats and sessions for desktops".into());
            e.exec = vec![elogind];
            e.needs.push("dbus".into());
            e.after.push("udev-trigger".into());
            system.push(e);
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
    // The rest of /etc/fstab, once devices exist, then tmpfiles.d(5).
    let mut mounts = Vec::new();
    if let Some(g) = graninit {
        let mut f = Spec { name: "fstab".into(), oneshot: true, ..Spec::default() };
        f.comments.push("the other local file systems and swap: UUID=/LABEL= devices exist now (udev links, or read from the disks)".into());
        f.exec = vec![g.clone(), "mount-local".into()];
        f.after.push(if devices.iter().any(|d| d.name == "udev-trigger") { "udev-trigger" } else { root_fs }.into());
        f.extras.push("rescue = true".into());
        mounts.push(f);
        let mut t = Spec { name: "tmpfiles".into(), oneshot: true, ..Spec::default() };
        t.comments.push("tmpfiles.d(5): the directories, files and links packages expect".into());
        t.exec = vec![g, "tmpfiles".into(), "--create".into(), "--remove".into(), "--boot".into()];
        t.after.push("fstab".into());
        t.extras.push("rescue = true".into());
        mounts.push(t);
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
    pub dry_run: bool,
    pub force: bool,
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
    let service_names: Vec<String> = files.iter().filter(|(f, _)| f.starts_with("50-")).flat_map(|(_, specs)| specs.iter().filter(|s| !s.no_boot).map(|s| s.name.clone())).collect();
    take("01-targets.gran".to_string(), target_specs(&service_names), &mut newly, &mut files, notes);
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
    let mut opts = Options { root: String::new(), out: None, from: None, dry_run: false, force: false };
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
    let (outputs, source) = plan(&opts, &mut notes);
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
        let opts = Options { root: tree.root.clone(), out: None, from: None, dry_run: true, force: false };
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
        for (text, why) in [
            ("[Socket]\nListenStream=/run/x\nAccept=yes\n", "Accept=yes"),
            ("[Socket]\nListenStream=@abstract\n", "abstract"),
            ("[Socket]\nListenNetlink=route 1\n", "ListenNetlink"),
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
        assert_eq!(spec.exec, vec!["/bin/sh", "-c", "/usr/sbin/sshd -t && exec /usr/sbin/sshd -D $SSHD_OPTS"]);
        assert_eq!(spec.create_dirs, vec!["/run/sshd"]);
        assert_eq!(spec.env_file, vec!["-/etc/default/ssh"]);
        assert!(!spec.no_boot, "the negated condition holds");
        assert!(spec.after.contains(&"auditd".to_string()) && spec.after.contains(&"fstab".to_string()));
        assert!(spec.skipped_deps.contains(&"network.target".to_string()));
        let text = render(&spec, &|n| n == "fstab");
        assert!(text.contains("# dependencies with no graninit unit here: network.target, auditd"), "{text}");
        assert!(text.contains("not applied: ExecReload, RuntimeDirectoryMode"), "{text}");
        assert!(text.contains("protect_system = \"strict\""), "{text}");
        let u = &units_of(&text)[0];
        assert_eq!((u.name.as_str(), u.after.clone(), u.restart), ("ssh", vec!["fstab".to_string()], crate::config::Restart::OnFailure));
        assert_eq!(u.kill_mode, crate::config::KillMode::Process);

        // A template instance, a forking daemon, a missing Restart=.
        let tpl = "[Service]\nType=forking\nExecStart=/usr/sbin/openvpn --config /etc/openvpn/%i.conf --writepid %t/openvpn-%i.pid\nExecStop=/bin/kill $MAINPID\n";
        let s = parse_systemd("openvpn@office.service", tpl, None, &t.root, "/bin/sh");
        assert_eq!(s.name, "openvpn@office");
        assert!(s.oneshot && s.exec_stop.is_empty(), "$MAINPID cannot be honoured");
        assert_eq!(s.exec[2], "/etc/openvpn/office.conf");
        assert_eq!(s.exec[4], "/run/openvpn-office.pid");
        let daemon = parse_systemd("d.service", "[Service]\nExecStart=/bin/true\n", None, &t.root, "/bin/sh");
        assert!(daemon.extras.contains(&"restart = \"never\"".to_string()), "systemd's default is Restart=no");

        // Users that do not exist, dynamic users: kept, but not started.
        let dyn_user = parse_systemd("x.service", "[Service]\nDynamicUser=yes\nExecStart=/bin/true\n", None, &t.root, "/bin/sh");
        assert!(dyn_user.no_boot);
        let ghost = parse_systemd("y.service", "[Service]\nUser=ghost\nExecStart=/bin/true\n", None, &t.root, "/bin/sh");
        assert!(ghost.no_boot);
        assert!(units_of(&render(&ghost, &|_| true))[0].boot == false);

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

        // Fedora: dbus-broker only.
        let f = fedora();
        let (files, _, _) = import_into(&f);
        let system = file(&files, "20-system.gran");
        assert!(system.contains("exec = [\"/usr/sbin/dbus-broker-launch\", \"--scope\", \"system\"]"), "{system}");
        assert!(dbus_section(&system).contains("ready = \"notify\""), "{system}");
        assert!(!file(&files, "20-system.gran").contains("machine-id"));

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
        let opts = Options { root: t.root.clone(), out: None, from: None, dry_run: false, force: false };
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
}

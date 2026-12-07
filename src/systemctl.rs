//! Transparent `systemctl` compatibility shim (compiled into `.text.cold`).
//!
//! When `graninit` is invoked via a `systemctl` symlink (`basename(argv[0]) == "systemctl"`):
//! - If `graninit`'s control socket is absent (`/run/graninit/control`, or
//!   `$XDG_RUNTIME_DIR/graninit/control` with `--user`), transparently chains
//!   to `/usr/bin/systemctl` (or `/bin/systemctl`) after verifying `(st_dev, st_ino)`
//!   differs from `/proc/self/exe` so self-exec loops are impossible.
//! - Otherwise, translates systemd verbs, flags, unit names, and exit codes to
//!   `graninit` control-socket and `admin` operations.

use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;

use crate::admin;
use crate::client;
use crate::config::{self, Kind};
use crate::loader::{self, LoadOpts};
use crate::sys;
use crate::user::Dirs;

#[link_section = ".graninit.cold"]
static HELP_BYTES: [u8; HELP.len()] = crate::fmt::const_bytes(HELP);

const HELP: &str = "\
systemctl [OPTIONS...] COMMAND [NAME...]

graninit compatibility shim. Talks to graninit when its control socket exists,
and transparently falls back to /usr/bin/systemctl otherwise.

Options:
  --user              Talk to the user session supervisor
  --system            Talk to the system supervisor (default)
  --now               Also start/stop when enabling/disabling/masking
  --no-pager          Ignored (no pager)
  --no-block          Ignored (commands return immediately)
  -q, --quiet         Suppress normal output
  -l, --full          Do not truncate output
  --plain             Omit bullets/tree markers
  --no-legend         Omit table headers and footers
  --runtime           Accepted for compatibility
  --failed            Filter units to failed state
  -a, --all           Show all units
  -t, --type=TYPE     Filter by unit type (service, target)
  --state=STATE       Filter by unit state
  -h, --help          Show this help
  -V, --version       Show version

Commands:
  start|stop|restart|try-restart|condrestart|reload|reload-or-restart|try-reload-or-restart NAME...
  status [NAME...] | is-active NAME... | is-enabled NAME... | is-failed [NAME...]
  is-system-running | list-units | list-unit-files
  enable|disable|mask|unmask|cat|edit NAME...
  daemon-reload | import-environment [VAR...] | unset-environment VAR... | show-environment
  poweroff | reboot | halt | suspend | kexec | exit
";

const FALLBACK_CANDIDATES: [&str; 2] = ["/usr/bin/systemctl", "/bin/systemctl"];
const SYSTEM_CTL_PATH: &[u8] = b"/run/graninit/control";
const DM_SYMLINK_PATH: &[u8] = b"/etc/systemd/system/display-manager.service";
const KNOWN_DMS: [&str; 7] = [
    "plasmalogin",
    "sddm",
    "gdm",
    "lightdm",
    "greetd",
    "lxdm",
    "ly",
];

fn write_fd(fd: sys::RawFd, bytes: &[u8]) {
    if sys::write_all(fd, bytes).is_err() {
        // Closed or broken pipe; nothing else to do.
    }
}

fn out(s: &str) {
    write_fd(1, s.as_bytes());
}

fn err(s: &str) {
    write_fd(2, s.as_bytes());
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ParsedCmd {
    pub user: bool,
    pub now: bool,
    pub quiet: bool,
    pub full: bool,
    pub plain: bool,
    pub no_legend: bool,
    pub runtime: bool,
    pub failed: bool,
    pub all: bool,
    pub help: bool,
    pub version: bool,
    pub unit_type: Option<String>,
    pub state_filter: Option<String>,
    pub verb: String,
    pub args: Vec<String>,
}

/// Parses `systemctl` flags and positional arguments (flags may appear before
/// or after the verb, as systemd allows).
pub fn parse_args(argv: &[&str]) -> Result<ParsedCmd, String> {
    let mut cmd = ParsedCmd::default();
    let mut positional: Vec<String> = Vec::new();
    let mut after_ddash = false;
    let mut i = 0usize;
    while i < argv.len() {
        let a = match argv.get(i) {
            Some(s) => *s,
            None => break,
        };
        if after_ddash || !a.starts_with('-') || a == "-" {
            positional.push(a.to_string());
            i += 1;
            continue;
        }
        if a == "--" {
            after_ddash = true;
            i += 1;
            continue;
        }
        if let Some(val) = a.strip_prefix("--type=") {
            cmd.unit_type = Some(val.to_string());
        } else if let Some(val) = a.strip_prefix("--state=") {
            cmd.state_filter = Some(val.to_string());
        } else if let Some(_val) = a.strip_prefix("--lines=") {
            // Accepted for `status --lines=N`.
        } else if a == "--type" || a == "-t" {
            i += 1;
            let Some(val) = argv.get(i) else {
                return Err(format!("option '{a}' requires an argument"));
            };
            cmd.unit_type = Some((*val).to_string());
        } else if a == "--state" {
            i += 1;
            let Some(val) = argv.get(i) else {
                return Err("option '--state' requires an argument".to_string());
            };
            cmd.state_filter = Some((*val).to_string());
        } else if a == "-n" || a == "--lines" {
            i += 1;
            if argv.get(i).is_none() {
                return Err(format!("option '{a}' requires an argument"));
            }
        } else if a.starts_with("--") {
            match a {
                "--user" => cmd.user = true,
                "--system" => cmd.user = false,
                "--now" => cmd.now = true,
                "--no-pager" | "--no-block" => {}
                "--quiet" => cmd.quiet = true,
                "--full" => cmd.full = true,
                "--plain" => cmd.plain = true,
                "--no-legend" => cmd.no_legend = true,
                "--runtime" => cmd.runtime = true,
                "--failed" => {
                    cmd.failed = true;
                    cmd.state_filter = Some("failed".to_string());
                }
                "--all" => cmd.all = true,
                "--help" => cmd.help = true,
                "--version" => cmd.version = true,
                _ => return Err(format!("unrecognized option '{a}'")),
            }
        } else {
            // Short option cluster like -q or -ql.
            for ch in a[1..].chars() {
                match ch {
                    'q' => cmd.quiet = true,
                    'l' => cmd.full = true,
                    'a' => cmd.all = true,
                    'h' => cmd.help = true,
                    'V' => cmd.version = true,
                    _ => return Err(format!("unrecognized option '-{ch}'")),
                }
            }
        }
        i += 1;
    }

    if let Some((first, rest)) = positional.split_first() {
        cmd.verb = first.clone();
        cmd.args = rest.to_vec();
    } else {
        cmd.verb = "list-units".to_string();
    }
    Ok(cmd)
}

/// Normalizes a systemd unit name to a `graninit` unit name.
///
/// - `.target` suffixes are preserved (`multi-user.target`, `graphical.target`).
/// - `.service`, `.socket`, and `.timer` suffixes are stripped.
/// - Common systemd unit aliases are mapped (`dbus-broker` -> `dbus`,
///   `systemd-logind` -> `logind`, `systemd-udevd` -> `udevd`,
///   `display-manager` -> resolved display manager if known).
pub fn normalize_unit(name: &str, dm_resolved: Option<&str>) -> String {
    if name.ends_with(".target") {
        return name.to_string();
    }
    let stem = name
        .strip_suffix(".service")
        .or_else(|| name.strip_suffix(".socket"))
        .or_else(|| name.strip_suffix(".timer"))
        .unwrap_or(name);

    match stem {
        "dbus" | "dbus-broker" | "dbus-daemon" => "dbus".to_string(),
        "systemd-logind" => "logind".to_string(),
        "systemd-udevd" => "udevd".to_string(),
        "display-manager" => dm_resolved.unwrap_or("display-manager").to_string(),
        _ => stem.to_string(),
    }
}

fn resolve_display_manager() -> Option<String> {
    if let Ok(Some(target)) = sys::read_link(DM_SYMLINK_PATH) {
        let s = String::from_utf8_lossy(&target);
        if s != "/dev/null" {
            if let Some(base) = s.rsplit('/').next() {
                let stem = base.strip_suffix(".service").unwrap_or(base);
                if !stem.is_empty() {
                    return Some(stem.to_string());
                }
            }
        }
    }
    // Fallback: check if one of the known display managers has a unit file.
    for dm in KNOWN_DMS {
        let p = format!("/etc/graninit/services.d/50-{dm}.gran");
        if sys::stat(p.as_bytes()).is_ok() {
            return Some(dm.to_string());
        }
    }
    None
}

/// Returns `true` if two `Stat` records identify the exact same inode on the
/// same device (used to prevent self-exec fallback loops).
pub fn is_same_binary(a: &sys::Stat, b: &sys::Stat) -> bool {
    a.dev == b.dev && a.ino == b.ino
}

/// Picks the first executable candidate whose `(st_dev, st_ino)` differs from
/// `self_stat`.
pub fn pick_fallback_binary<'a>(
    self_stat: Option<&sys::Stat>,
    candidates: &[&'a str],
) -> Option<&'a str> {
    for &cand in candidates {
        let Ok(st) = sys::stat(cand.as_bytes()) else {
            continue;
        };
        if !st.executable() {
            continue;
        }
        if let Some(me) = self_stat {
            if is_same_binary(me, &st) {
                continue;
            }
        }
        return Some(cand);
    }
    None
}

const FALLBACK_ENV_PREFIX: &[u8] = b"GRANINIT_SYSTEMCTL_FALLBACK=";
const FALLBACK_ENV_KV: &[u8] = b"GRANINIT_SYSTEMCTL_FALLBACK=1\0";
const FALLBACK_DEFAULT_ARGV0: &[u8] = b"systemctl\0";
const MAX_CTL_ARGS: usize = 63;
const MAX_CTL_WIRE_BYTES: usize = 16 << 10;

unsafe fn cstr_bytes<'a>(ptr: *const u8, max_len: usize) -> &'a [u8] {
    if ptr.is_null() {
        return &[];
    }
    let mut len = 0usize;
    while len < max_len {
        if unsafe { *ptr.add(len) } == 0 {
            break;
        }
        len += 1;
    }
    unsafe { core::slice::from_raw_parts(ptr, len) }
}

fn prepare_fallback_env(ep: &mut Vec<*const u8>, self_stat_present: bool) -> bool {
    if !self_stat_present {
        let already = ep
            .iter()
            .copied()
            .filter(|p| !p.is_null())
            .any(|p| unsafe { cstr_bytes(p, 4096) }.starts_with(FALLBACK_ENV_PREFIX));
        if already {
            return false;
        }
        ep.push(FALLBACK_ENV_KV.as_ptr());
    }
    true
}

fn fallback_exec(stack: *const usize, argv: &[String]) -> i32 {
    let self_stat = sys::stat(b"/proc/self/exe")
        .ok()
        .or_else(|| argv.first().and_then(|a| sys::stat(a.as_bytes()).ok()));

    let Some(target) = pick_fallback_binary(self_stat.as_ref(), &FALLBACK_CANDIDATES) else {
        err("systemctl: graninit is not running and no fallback systemctl found\n");
        return 1;
    };

    let mut path_c = target.as_bytes().to_vec();
    path_c.push(0);

    let (argv_ptrs, envp_ptrs, _arg_bufs): (Vec<*const u8>, Vec<*const u8>, Vec<Vec<u8>>) =
        if !stack.is_null() {
            let argc = unsafe { *stack };
            let mut ap: Vec<*const u8> = Vec::with_capacity(argc.min(4096).saturating_add(2));
            if argc == 0 {
                ap.push(FALLBACK_DEFAULT_ARGV0.as_ptr());
            } else {
                for i in 0..argc.min(4096) {
                    ap.push(unsafe { *stack.add(1 + i) } as *const u8);
                }
            }
            ap.push(core::ptr::null());
            let mut ep: Vec<*const u8> = Vec::new();
            let mut p = unsafe { stack.add(1 + argc + 1) };
            while ep.len() < 4096 {
                let ptr = unsafe { *p } as *const u8;
                if ptr.is_null() {
                    break;
                }
                ep.push(ptr);
                p = unsafe { p.add(1) };
            }
            if !prepare_fallback_env(&mut ep, self_stat.is_some()) {
                err("systemctl: refusing self-exec fallback loop without /proc\n");
                return 1;
            }
            ep.push(core::ptr::null());
            (ap, ep, Vec::new())
        } else {
            let mut ab: Vec<Vec<u8>> = Vec::with_capacity(argv.len().max(1));
            for a in argv {
                let mut b = a.as_bytes().to_vec();
                b.push(0);
                ab.push(b);
            }
            if ab.is_empty() {
                ab.push(FALLBACK_DEFAULT_ARGV0.to_vec());
            }
            let mut ap: Vec<*const u8> = ab.iter().map(|b| b.as_ptr()).collect();
            ap.push(core::ptr::null());
            let mut ep = Vec::new();
            if !prepare_fallback_env(&mut ep, self_stat.is_some()) {
                err("systemctl: refusing self-exec fallback loop without /proc\n");
                return 1;
            }
            ep.push(core::ptr::null());
            (ap, ep, ab)
        };

    let _res = unsafe {
        sys::ck(sys::sc3(
            sys::nr::EXECVE,
            path_c.as_ptr() as usize,
            argv_ptrs.as_ptr() as usize,
            envp_ptrs.as_ptr() as usize,
        ))
    };
    err(&format!("systemctl: failed to execute fallback {target}\n"));
    1
}

/// Entry point when invoked as `systemctl` (called from `client::run_entry`).
///
/// # Safety
/// `stack` must either be null or point to `argc` on the Linux initial stack.
#[cold]
#[inline(never)]
pub unsafe fn run(stack: *const usize, argv: &[String]) -> i32 {
    let env = if stack.is_null() {
        Vec::new()
    } else {
        unsafe { crate::user::env_from_stack(stack) }
    };
    let arg_refs: Vec<&str> = argv.iter().skip(1).map(String::as_str).collect();
    let cmd = match parse_args(&arg_refs) {
        Ok(c) => c,
        Err(e) => {
            // Even for unknown flags, if graninit is not running we should try
            // fallback to real systemd's systemctl (which may know that flag).
            let want_user = arg_refs.contains(&"--user");
            let ctl_path = resolve_control_path(want_user, &env);
            if sys::stat(&ctl_path).is_err() {
                return fallback_exec(stack, argv);
            }
            err(&format!("systemctl: {e}\n"));
            return 2;
        }
    };

    let ctl_path = resolve_control_path(cmd.user, &env);
    if sys::stat(&ctl_path).is_err() {
        return fallback_exec(stack, argv);
    }

    dispatch(&cmd, &ctl_path, &env)
}

fn resolve_control_path(user: bool, env: &[(String, String)]) -> Vec<u8> {
    if !user {
        return SYSTEM_CTL_PATH.to_vec();
    }
    match Dirs::from_env(env) {
        Ok(d) => d.control(),
        Err(_) => format!("/run/user/{}/graninit/control", sys::geteuid()).into_bytes(),
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct UnitRow {
    name: String,
    state: String,
    kind: String,
    pid: i64,
    restarts: u64,
    last: String,
    want: bool,
}

fn parse_reply(reply: &str) -> (bool, u32, &str) {
    let header_end = reply.find('\n').unwrap_or(reply.len());
    let payload = if reply.len() > header_end + 1 {
        &reply[header_end + 1..]
    } else {
        ""
    };
    let mut header = reply[..header_end].split(' ');
    let ok = header.next() == Some("ok");
    let code = header
        .next()
        .and_then(|c| c.parse::<u32>().ok())
        .unwrap_or(1);
    (ok, code, payload)
}

fn parse_unit_rows(payload: &str) -> Vec<UnitRow> {
    let mut rows = Vec::new();
    for line in payload.lines() {
        if line.is_empty() {
            continue;
        }
        let cols: Vec<&str> = line.split('\t').collect();
        if cols.len() < 7 {
            continue;
        }
        let name = cols.first().copied().unwrap_or("").to_string();
        let state = cols.get(1).copied().unwrap_or("").to_string();
        let kind = cols.get(2).copied().unwrap_or("d").to_string();
        let pid = cols.get(3).and_then(|s| s.parse::<i64>().ok()).unwrap_or(0);
        let restarts = cols.get(5).and_then(|s| s.parse::<u64>().ok()).unwrap_or(0);
        let last = cols.get(6).copied().unwrap_or("-").to_string();
        let want = cols.get(7).copied() == Some("1");
        rows.push(UnitRow {
            name,
            state,
            kind,
            pid,
            restarts,
            last,
            want,
        });
    }
    rows
}

fn is_graninit_active(state: &str) -> bool {
    matches!(
        state,
        "running" | "active" | "done" | "listening" | "scheduled"
    )
}

/// Maps a graninit runtime state string to `(systemd_active, systemd_sub)`.
pub fn map_systemd_state(state: &str, _kind: &str) -> (&'static str, &'static str) {
    match state {
        "running" => ("active", "running"),
        "active" => ("active", "active"),
        "done" => ("active", "exited"),
        "listening" => ("active", "listening"),
        "scheduled" => ("active", "waiting"),
        "starting" | "waiting" => ("activating", "start"),
        "stopping" => ("deactivating", "stop"),
        "failed" => ("failed", "failed"),
        _ => ("inactive", "dead"),
    }
}

/// Computes `is-active` exit code (`0` active, `3` inactive/failed, `4` unknown).
pub fn is_active_exit_code(state: Option<&str>) -> i32 {
    match state {
        None => 4,
        Some(s) if is_graninit_active(s) => 0,
        Some(_) => 3,
    }
}

/// Computes `status <unit>` exit code (`0` active, `3` inactive/dead/failed, `4` unknown).
pub fn status_exit_code(state: Option<&str>) -> i32 {
    match state {
        None => 4,
        Some(s) if is_graninit_active(s) => 0,
        Some(_) => 3,
    }
}

/// Computes `is-failed` exit code (`0` failed, `1` not failed).
pub fn is_failed_exit_code(any_failed: bool) -> i32 {
    if any_failed {
        0
    } else {
        1
    }
}

/// Computes `is-enabled` exit code (`0` enabled, `1` disabled/masked/not-found).
pub fn is_enabled_exit_code(enabled: bool) -> i32 {
    if enabled {
        0
    } else {
        1
    }
}

/// Computes `is-system-running` state string and exit code (`0` running, `1` degraded/starting).
pub fn classify_system_running(any_failed: bool, any_starting: bool) -> (&'static str, i32) {
    if any_failed {
        ("degraded", 1)
    } else if any_starting {
        ("starting", 1)
    } else {
        ("running", 0)
    }
}

fn display_unit_name(name: &str, kind: &str) -> String {
    if kind == "t" || name.ends_with(".target") {
        if name.ends_with(".target") {
            name.to_string()
        } else {
            format!("{name}.target")
        }
    } else {
        format!("{name}.service")
    }
}

fn kind_matches(kind: &str, filter: Option<&str>) -> bool {
    let Some(f) = filter else {
        return true;
    };
    let want = f.trim();
    if want.is_empty() {
        return true;
    }
    match want {
        "service" => kind == "d" || kind == "o",
        "target" => kind == "t",
        _ => false,
    }
}

fn state_matches(gran_state: &str, filter: Option<&str>) -> bool {
    let Some(f) = filter else {
        return true;
    };
    let (active, sub) = map_systemd_state(gran_state, "d");
    f.split(',').any(|w| {
        let w = w.trim();
        w == active || w == sub || w == gran_state
    })
}

fn make_admin_ctx(user: bool, env: &[(String, String)]) -> Result<admin::Ctx, String> {
    if !user {
        return Ok(admin::Ctx::system(env));
    }
    let dirs = Dirs::from_env(env)?;
    Ok(admin::Ctx::user(&dirs.config, &dirs.runtime, env))
}

pub fn is_valid_unit_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 512
        && !name
            .bytes()
            .any(|b| b <= 0x20 || b == 0x7f || b == b'/')
        && !name.contains("..")
}

fn validate_unit_names(units: &[String]) -> Result<(), i32> {
    for u in units {
        if !is_valid_unit_name(u) {
            err(&format!("systemctl: invalid unit name '{u}'\n"));
            return Err(1);
        }
    }
    Ok(())
}

fn query_unit(name: &str, ctl_path: &[u8]) -> Result<Option<UnitRow>, i32> {
    if !is_valid_unit_name(name) {
        return Ok(None);
    }
    let req = format!("status {name}");
    let reply = match client::ask(&req, ctl_path) {
        Ok(r) => r,
        Err(e) => {
            err(&format!("systemctl: cannot talk to graninit: {e}\n"));
            return Err(1);
        }
    };
    let (ok, _code, payload) = parse_reply(&reply);
    if !ok {
        if payload.contains("no such unit") {
            return Ok(None);
        }
        err(&format!("systemctl: {}\n", payload.trim()));
        return Err(1);
    }
    Ok(parse_unit_rows(payload).into_iter().next())
}

fn send_ctl_verb(verb: &str, args: &[String], ctl_path: &[u8], quiet: bool) -> i32 {
    let max_arg_len = if verb == "import-env" {
        crate::manager::MAX_IMPORTED_VALUE + 160
    } else {
        512
    };
    let mut req = String::from(verb);
    for a in args {
        if a.is_empty()
            || a.len() > max_arg_len
            || a.bytes().any(|b| b <= 0x20 || b == 0x7f)
        {
            err(&format!("systemctl: invalid argument '{a}'\n"));
            return 1;
        }
        req.push(' ');
        req.push_str(a);
    }
    if req.len() >= MAX_CTL_WIRE_BYTES {
        err("systemctl: request too long\n");
        return 1;
    }
    let reply = match client::ask(&req, ctl_path) {
        Ok(r) => r,
        Err(e) => {
            err(&format!("systemctl: {verb}: {e}\n"));
            return 1;
        }
    };
    let (ok, code, payload) = parse_reply(&reply);
    if ok {
        if !quiet && !payload.is_empty() && verb == "show-env" {
            out(payload);
        }
        0
    } else {
        for line in payload.lines() {
            if !line.is_empty() {
                err(&format!("systemctl: {line}\n"));
            }
        }
        if code == 0 {
            1
        } else {
            code as i32
        }
    }
}

fn dispatch(cmd: &ParsedCmd, ctl_path: &[u8], env: &[(String, String)]) -> i32 {
    if cmd.help {
        out(&String::from_utf8_lossy(&HELP_BYTES));
        return 0;
    }
    if cmd.version {
        out(&format!("graninit {} (systemctl shim)\n", crate::VERSION));
        return 0;
    }

    let dm = resolve_display_manager();
    let norm_args = |raw: &[String]| -> Vec<String> {
        raw.iter()
            .map(|s| normalize_unit(s, dm.as_deref()))
            .collect()
    };

    match cmd.verb.as_str() {
        "start" | "stop" | "restart" | "reload" => {
            if cmd.args.is_empty() {
                err(&format!("systemctl: {}: missing unit name\n", cmd.verb));
                return 2;
            }
            let units = norm_args(&cmd.args);
            if let Err(rc) = validate_unit_names(&units) {
                return rc;
            }
            send_ctl_verb(&cmd.verb, &units, ctl_path, cmd.quiet)
        }
        "try-restart" | "condrestart" => {
            if cmd.args.is_empty() {
                err(&format!("systemctl: {}: missing unit name\n", cmd.verb));
                return 2;
            }
            let units = norm_args(&cmd.args);
            if let Err(rc) = validate_unit_names(&units) {
                return rc;
            }
            let mut rc = 0;
            for u in units {
                match query_unit(&u, ctl_path) {
                    Ok(Some(row)) if is_graninit_active(&row.state) => {
                        let r = send_ctl_verb("restart", &[u], ctl_path, cmd.quiet);
                        if r != 0 {
                            rc = r;
                        }
                    }
                    Ok(_) => {}
                    Err(e) => rc = e,
                }
            }
            rc
        }
        "reload-or-restart" | "try-reload-or-restart" => {
            if cmd.args.is_empty() {
                err(&format!("systemctl: {}: missing unit name\n", cmd.verb));
                return 2;
            }
            let try_only = cmd.verb == "try-reload-or-restart";
            let units = norm_args(&cmd.args);
            if let Err(rc) = validate_unit_names(&units) {
                return rc;
            }
            let mut rc = 0;
            for u in units {
                match query_unit(&u, ctl_path) {
                    Ok(Some(row)) if is_graninit_active(&row.state) => {
                        let r =
                            send_ctl_verb("reload", core::slice::from_ref(&u), ctl_path, cmd.quiet);
                        if r != 0 {
                            let r2 = send_ctl_verb("restart", &[u], ctl_path, cmd.quiet);
                            if r2 != 0 {
                                rc = r2;
                            }
                        }
                    }
                    Ok(Some(_)) => {
                        if !try_only {
                            let r = send_ctl_verb("start", &[u], ctl_path, cmd.quiet);
                            if r != 0 {
                                rc = r;
                            }
                        }
                    }
                    Ok(None) => {
                        if !try_only {
                            err(&format!("systemctl: Unit {u} not found.\n"));
                            rc = 4;
                        }
                    }
                    Err(e) => rc = e,
                }
            }
            rc
        }
        "status" => cmd_status(cmd, &norm_args(&cmd.args), ctl_path),
        "is-active" => cmd_is_active(cmd, &norm_args(&cmd.args), ctl_path),
        "is-enabled" => cmd_is_enabled(cmd, &norm_args(&cmd.args), env),
        "is-failed" => cmd_is_failed(cmd, &norm_args(&cmd.args), ctl_path),
        "is-system-running" => cmd_is_system_running(cmd, ctl_path),
        "list-units" => cmd_list_units(cmd, ctl_path),
        "list-unit-files" => cmd_list_unit_files(cmd, env),
        "enable" | "disable" | "mask" | "unmask" | "cat" | "edit" => {
            let units = norm_args(&cmd.args);
            if let Err(rc) = validate_unit_names(&units) {
                return rc;
            }
            let ctx = match make_admin_ctx(cmd.user, env) {
                Ok(c) => c,
                Err(e) => {
                    err(&format!("systemctl: {e}\n"));
                    return 1;
                }
            };
            let mut admin_args: Vec<&str> = Vec::new();
            if cmd.now && matches!(cmd.verb.as_str(), "enable" | "disable" | "mask") {
                admin_args.push("--now");
            }
            for u in &units {
                admin_args.push(u.as_str());
            }
            admin::run(&cmd.verb, &admin_args, &ctx)
        }
        "daemon-reload" => send_ctl_verb("daemon-reload", &[], ctl_path, cmd.quiet),
        "import-environment" => cmd_import_environment(cmd, ctl_path, env),
        "unset-environment" => cmd_unset_environment(cmd, ctl_path),
        "show-environment" => cmd_show_environment(cmd, ctl_path),
        "poweroff" | "reboot" | "halt" | "kexec" => {
            send_ctl_verb(&cmd.verb, &[], ctl_path, cmd.quiet)
        }
        "suspend" => cmd_suspend(cmd),
        "exit" => {
            if !cmd.user {
                err("systemctl: 'exit' is only valid with --user\n");
                return 1;
            }
            send_ctl_verb("exit", &[], ctl_path, cmd.quiet)
        }
        other => {
            err(&format!("systemctl: unknown command '{other}'\n"));
            2
        }
    }
}

fn cmd_status(cmd: &ParsedCmd, units: &[String], ctl_path: &[u8]) -> i32 {
    if units.is_empty() {
        let reply = match client::ask("status", ctl_path) {
            Ok(r) => r,
            Err(e) => {
                err(&format!("systemctl: cannot talk to graninit: {e}\n"));
                return 1;
            }
        };
        let (_, _, payload) = parse_reply(&reply);
        if !cmd.quiet {
            let rows = parse_unit_rows(payload);
            let any_failed = rows.iter().any(|r| r.state == "failed");
            let any_starting = rows
                .iter()
                .any(|r| matches!(r.state.as_str(), "starting" | "waiting" | "stopping"));
            let (sys_state, _) = classify_system_running(any_failed, any_starting);
            if !cmd.no_legend {
                out(&format!(
                    "State: {sys_state}\nUnits: {} loaded\n\n",
                    rows.len()
                ));
            }
            for r in &rows {
                let (act, sub) = map_systemd_state(&r.state, &r.kind);
                let bullet = if cmd.plain { "" } else { "● " };
                let uname = display_unit_name(&r.name, &r.kind);
                if r.pid > 0 {
                    out(&format!("{bullet}{uname} ({act}/{sub}, pid {})\n", r.pid));
                } else {
                    out(&format!("{bullet}{uname} ({act}/{sub})\n"));
                }
            }
        }
        return 0;
    }

    let mut worst = 0i32;
    for (i, u) in units.iter().enumerate() {
        match query_unit(u, ctl_path) {
            Ok(Some(row)) => {
                let code = status_exit_code(Some(&row.state));
                if code != 0 && worst == 0 {
                    worst = code;
                }
                if !cmd.quiet {
                    if i > 0 {
                        out("\n");
                    }
                    let (act, sub) = map_systemd_state(&row.state, &row.kind);
                    let bullet = if cmd.plain { "" } else { "● " };
                    let uname = display_unit_name(&row.name, &row.kind);
                    out(&format!("{bullet}{uname}\n"));
                    out("     Loaded: loaded\n");
                    out(&format!("     Active: {act} ({sub})\n"));
                    if row.pid > 0 {
                        out(&format!("   Main PID: {}\n", row.pid));
                    }
                    if row.restarts > 0 || row.last != "-" {
                        out(&format!(
                            "     Status: last={}, restarts={}\n",
                            row.last, row.restarts
                        ));
                    }
                }
            }
            Ok(None) => {
                worst = 4;
                if !cmd.quiet {
                    err(&format!("Unit {u} could not be found.\n"));
                }
            }
            Err(e) => return e,
        }
    }
    worst
}

fn cmd_is_active(cmd: &ParsedCmd, units: &[String], ctl_path: &[u8]) -> i32 {
    if units.is_empty() {
        err("systemctl: is-active: missing unit name\n");
        return 2;
    }
    let mut has_inactive = false;
    let mut has_unknown = false;
    for u in units {
        match query_unit(u, ctl_path) {
            Ok(Some(row)) => {
                let code = is_active_exit_code(Some(&row.state));
                if code != 0 {
                    has_inactive = true;
                }
                if !cmd.quiet {
                    let (act, _) = map_systemd_state(&row.state, &row.kind);
                    out(&format!("{act}\n"));
                }
            }
            Ok(None) => {
                has_unknown = true;
                if !cmd.quiet {
                    out("unknown\n");
                }
            }
            Err(e) => return e,
        }
    }
    if has_inactive {
        3
    } else if has_unknown {
        4
    } else {
        0
    }
}

fn cmd_is_enabled(cmd: &ParsedCmd, units: &[String], env: &[(String, String)]) -> i32 {
    if units.is_empty() {
        err("systemctl: is-enabled: missing unit name\n");
        return 2;
    }
    let ctx = match make_admin_ctx(cmd.user, env) {
        Ok(c) => c,
        Err(e) => {
            err(&format!("systemctl: {e}\n"));
            return 1;
        }
    };
    let mut errors = Vec::new();
    let loaded = loader::load_with(
        &ctx.dirs,
        &LoadOpts {
            overrides: Some(&ctx.overrides),
            masks: &[],
        },
        &mut errors,
    );
    let default_target = if cmd.user {
        None
    } else {
        crate::init::load_config(&mut errors).and_then(|c| c.default_target)
    };
    let mut all_enabled = true;
    for u in units {
        if !is_valid_unit_name(u) {
            err(&format!("systemctl: invalid unit name '{u}'\n"));
            return 1;
        }
        match loaded.units.iter().find(|cfg| cfg.name == *u) {
            Some(cfg) if cfg.masked => {
                all_enabled = false;
                if !cmd.quiet {
                    out("masked\n");
                }
            }
            Some(cfg) if cfg.boot || default_target.as_deref() == Some(cfg.name.as_str()) => {
                if !cmd.quiet {
                    out("enabled\n");
                }
            }
            Some(_) => {
                all_enabled = false;
                if !cmd.quiet {
                    out("disabled\n");
                }
            }
            None => {
                all_enabled = false;
                if !cmd.quiet {
                    out("not-found\n");
                }
            }
        }
    }
    is_enabled_exit_code(all_enabled)
}

fn cmd_is_failed(cmd: &ParsedCmd, units: &[String], ctl_path: &[u8]) -> i32 {
    if units.is_empty() {
        let reply = match client::ask("status", ctl_path) {
            Ok(r) => r,
            Err(e) => {
                err(&format!("systemctl: cannot talk to graninit: {e}\n"));
                return 1;
            }
        };
        let (_, _, payload) = parse_reply(&reply);
        let rows = parse_unit_rows(payload);
        let any_failed = rows.iter().any(|r| r.state == "failed");
        if !cmd.quiet {
            out(if any_failed { "failed\n" } else { "active\n" });
        }
        return is_failed_exit_code(any_failed);
    }
    let mut any_failed = false;
    for u in units {
        match query_unit(u, ctl_path) {
            Ok(Some(row)) => {
                if row.state == "failed" {
                    any_failed = true;
                }
                if !cmd.quiet {
                    let (act, _) = map_systemd_state(&row.state, &row.kind);
                    out(&format!("{act}\n"));
                }
            }
            Ok(None) => {
                if !cmd.quiet {
                    out("inactive\n");
                }
            }
            Err(e) => return e,
        }
    }
    is_failed_exit_code(any_failed)
}

fn collect_ancestors() -> Vec<i64> {
    let mut anc = Vec::new();
    let mut cur = sys::getpid();
    for _ in 0..16 {
        if cur <= 1 {
            break;
        }
        anc.push(cur as i64);
        let p = crate::shutdown::parent_of(cur);
        if p <= 1 || p == cur {
            break;
        }
        cur = p;
    }
    anc
}

fn cmd_is_system_running(cmd: &ParsedCmd, ctl_path: &[u8]) -> i32 {
    let reply = match client::ask("status", ctl_path) {
        Ok(r) => r,
        Err(e) => {
            err(&format!("systemctl: cannot talk to graninit: {e}\n"));
            return 1;
        }
    };
    let (_, _, payload) = parse_reply(&reply);
    let rows = parse_unit_rows(payload);
    let any_failed = rows.iter().any(|r| r.state == "failed");
    let ancestors = collect_ancestors();
    let any_starting = rows.iter().any(|r| {
        matches!(r.state.as_str(), "starting" | "waiting" | "stopping")
            && !(r.pid > 1 && ancestors.contains(&r.pid))
    });
    let (label, code) = classify_system_running(any_failed, any_starting);
    if !cmd.quiet {
        out(&format!("{label}\n"));
    }
    code
}

fn cmd_list_units(cmd: &ParsedCmd, ctl_path: &[u8]) -> i32 {
    let reply = match client::ask("status", ctl_path) {
        Ok(r) => r,
        Err(e) => {
            err(&format!("systemctl: cannot talk to graninit: {e}\n"));
            return 1;
        }
    };
    let (_, _, payload) = parse_reply(&reply);
    if cmd.quiet {
        return 0;
    }
    let mut rows: Vec<UnitRow> = parse_unit_rows(payload)
        .into_iter()
        .filter(|r| kind_matches(&r.kind, cmd.unit_type.as_deref()))
        .filter(|r| state_matches(&r.state, cmd.state_filter.as_deref()))
        .collect();

    if !cmd.all && cmd.state_filter.is_none() {
        // `status` returns active/boot/want units already; keep them all.
    }
    let width = rows
        .iter()
        .map(|r| display_unit_name(&r.name, &r.kind).len())
        .max()
        .unwrap_or(4)
        .max(4);
    if !cmd.no_legend {
        out(&format!(
            "{:<width$}  {:<6} {:<12} {:<10} {}\n",
            "UNIT", "LOAD", "ACTIVE", "SUB", "DESCRIPTION"
        ));
    }
    for r in rows.drain(..) {
        let uname = display_unit_name(&r.name, &r.kind);
        let (act, sub) = map_systemd_state(&r.state, &r.kind);
        let desc = if r.last == "-" { "" } else { r.last.as_str() };
        out(&format!(
            "{:<width$}  {:<6} {:<12} {:<10} {}\n",
            uname, "loaded", act, sub, desc
        ));
    }
    0
}

fn cmd_list_unit_files(cmd: &ParsedCmd, env: &[(String, String)]) -> i32 {
    let ctx = match make_admin_ctx(cmd.user, env) {
        Ok(c) => c,
        Err(e) => {
            err(&format!("systemctl: {e}\n"));
            return 1;
        }
    };
    let mut errors = Vec::new();
    let loaded = loader::load_with(
        &ctx.dirs,
        &LoadOpts {
            overrides: Some(&ctx.overrides),
            masks: &[],
        },
        &mut errors,
    );
    if cmd.quiet {
        return 0;
    }
    let mut items: Vec<(String, &'static str)> = Vec::new();
    for u in &loaded.units {
        let kind_code = match u.kind {
            Kind::Target => "t",
            Kind::Oneshot => "o",
            Kind::Daemon => "d",
        };
        if !kind_matches(kind_code, cmd.unit_type.as_deref()) {
            continue;
        }
        let st = if u.masked {
            "masked"
        } else if u.boot {
            "enabled"
        } else {
            "disabled"
        };
        if let Some(f) = &cmd.state_filter {
            if !f.split(',').any(|w| w.trim() == st) {
                continue;
            }
        }
        items.push((display_unit_name(&u.name, kind_code), st));
    }
    let width = items.iter().map(|(n, _)| n.len()).max().unwrap_or(9).max(9);
    if !cmd.no_legend {
        out(&format!(
            "{:<width$}  {:<8} {}\n",
            "UNIT FILE", "STATE", "PRESET"
        ));
    }
    for (name, st) in items {
        out(&format!("{:<width$}  {:<8} {}\n", name, st, "-"));
    }
    0
}

fn is_valid_env_name(k: &str) -> bool {
    !k.is_empty()
        && k.len() <= 128
        && !k.as_bytes().first().is_none_or(u8::is_ascii_digit)
        && k.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

fn is_wire_safe_env_pair(k: &str, v: &str) -> bool {
    is_valid_env_name(k)
        && v.len() <= crate::manager::MAX_IMPORTED_VALUE
        && !v.bytes().any(|b| b <= 0x20 || b == 0x7f)
}

fn batch_import_env_packets(pairs: &[String]) -> Vec<Vec<String>> {
    const VERB_LEN: usize = "import-env".len();
    let mut packets: Vec<Vec<String>> = Vec::new();
    let mut cur: Vec<String> = Vec::new();
    let mut cur_bytes = VERB_LEN;
    for p in pairs {
        let add = 1 + p.len();
        if !cur.is_empty()
            && (cur.len() >= MAX_CTL_ARGS || cur_bytes + add >= MAX_CTL_WIRE_BYTES)
        {
            packets.push(cur);
            cur = Vec::new();
            cur_bytes = VERB_LEN;
        }
        cur_bytes += add;
        cur.push(p.clone());
    }
    if !cur.is_empty() {
        packets.push(cur);
    }
    packets
}

fn cmd_import_environment(cmd: &ParsedCmd, ctl_path: &[u8], env: &[(String, String)]) -> i32 {
    if !cmd.user {
        err("systemctl: import-environment is only supported with --user\n");
        return 1;
    }
    let mut pairs: Vec<String> = Vec::new();
    if cmd.args.is_empty() {
        for (k, v) in env {
            if pairs.len() >= crate::manager::MAX_IMPORTED {
                break;
            }
            if is_wire_safe_env_pair(k, v) {
                pairs.push(format!("{k}={v}"));
            }
        }
        if pairs.is_empty() {
            return 0;
        }
    } else {
        for a in &cmd.args {
            if let Some((k, v)) = a.split_once('=') {
                if !is_wire_safe_env_pair(k, v) {
                    err(&format!("systemctl: import-environment: invalid or whitespace-containing value for '{k}'\n"));
                    return 1;
                }
                pairs.push(a.clone());
            } else if is_valid_env_name(a) {
                if let Some((k, v)) = env.iter().find(|(ek, _)| ek == a) {
                    if !is_wire_safe_env_pair(k, v) {
                        err(&format!("systemctl: import-environment: invalid or whitespace-containing value for '{k}'\n"));
                        return 1;
                    }
                    pairs.push(format!("{k}={v}"));
                }
            } else {
                err(&format!(
                    "systemctl: import-environment: invalid variable name '{a}'\n"
                ));
                return 1;
            }
        }
        if pairs.is_empty() {
            return 0;
        }
    }
    for packet in batch_import_env_packets(&pairs) {
        let rc = send_ctl_verb("import-env", &packet, ctl_path, cmd.quiet);
        if rc != 0 {
            return rc;
        }
    }
    0
}

fn cmd_unset_environment(cmd: &ParsedCmd, ctl_path: &[u8]) -> i32 {
    if !cmd.user {
        err("systemctl: unset-environment is only supported with --user\n");
        return 1;
    }
    if cmd.args.is_empty() {
        err("systemctl: unset-environment: missing variable name\n");
        return 2;
    }
    let mut keys: Vec<String> = Vec::with_capacity(cmd.args.len());
    for a in &cmd.args {
        let k = a.split_once('=').map_or(a.as_str(), |(k, _)| k);
        if !config::is_valid_name(k) && !is_valid_env_name(k) {
            err(&format!(
                "systemctl: unset-environment: invalid variable name '{k}'\n"
            ));
            return 1;
        }
        keys.push(k.to_string());
    }
    send_ctl_verb("unset-env", &keys, ctl_path, cmd.quiet)
}

fn cmd_show_environment(cmd: &ParsedCmd, ctl_path: &[u8]) -> i32 {
    if !cmd.user {
        err("systemctl: show-environment is only supported with --user\n");
        return 1;
    }
    send_ctl_verb("show-env", &[], ctl_path, cmd.quiet)
}

fn cmd_suspend(cmd: &ParsedCmd) -> i32 {
    if cmd.user {
        err("systemctl: suspend is not available with --user\n");
        return 1;
    }
    match sys::open(b"/sys/power/state", sys::o::WRONLY | sys::o::CLOEXEC, 0) {
        Ok(fd) => {
            let r = sys::write_all(fd, b"mem");
            sys::close_quiet(fd);
            match r {
                Ok(()) => 0,
                Err(e) => {
                    err(&format!("systemctl: suspend failed: {e}\n"));
                    1
                }
            }
        }
        Err(e) => {
            err(&format!("systemctl: cannot open /sys/power/state: {e}\n"));
            1
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_flags_before_and_after_verb() {
        let c = parse_args(&[
            "--user",
            "--no-pager",
            "restart",
            "--quiet",
            "pipewire.service",
        ])
        .unwrap();
        assert!(c.user);
        assert!(c.quiet);
        assert_eq!(c.verb, "restart");
        assert_eq!(c.args, vec!["pipewire.service"]);

        let c2 = parse_args(&["enable", "--now", "--runtime", "dbus.service"]).unwrap();
        assert!(c2.now);
        assert!(c2.runtime);
        assert_eq!(c2.verb, "enable");
        assert_eq!(c2.args, vec!["dbus.service"]);

        let c3 = parse_args(&[
            "list-units",
            "--type=service",
            "--state=active",
            "--no-legend",
            "--plain",
            "--full",
        ])
        .unwrap();
        assert_eq!(c3.verb, "list-units");
        assert_eq!(c3.unit_type.as_deref(), Some("service"));
        assert_eq!(c3.state_filter.as_deref(), Some("active"));
        assert!(c3.no_legend && c3.plain && c3.full);

        let c4 = parse_args(&["--failed"]).unwrap();
        assert_eq!(c4.verb, "list-units");
        assert_eq!(c4.state_filter.as_deref(), Some("failed"));
        assert!(c4.failed);
    }

    #[test]
    fn normalizes_suffixes_targets_and_aliases() {
        assert_eq!(normalize_unit("sshd.service", None), "sshd");
        assert_eq!(normalize_unit("cups.socket", None), "cups");
        assert_eq!(normalize_unit("fstrim.timer", None), "fstrim");
        assert_eq!(normalize_unit("getty@tty1.service", None), "getty@tty1");
        assert_eq!(
            normalize_unit("multi-user.target", None),
            "multi-user.target"
        );
        assert_eq!(normalize_unit("graphical.target", None), "graphical.target");
        assert_eq!(normalize_unit("dbus.service", None), "dbus");
        assert_eq!(normalize_unit("dbus-broker.service", None), "dbus");
        assert_eq!(normalize_unit("systemd-logind.service", None), "logind");
        assert_eq!(
            normalize_unit("display-manager.service", Some("plasmalogin")),
            "plasmalogin"
        );
        assert_eq!(normalize_unit("display-manager", Some("sddm")), "sddm");
        assert_eq!(
            normalize_unit("display-manager.service", None),
            "display-manager"
        );
    }

    #[test]
    fn maps_exit_codes_to_systemd_conventions() {
        assert_eq!(is_active_exit_code(Some("running")), 0);
        assert_eq!(is_active_exit_code(Some("active")), 0);
        assert_eq!(is_active_exit_code(Some("done")), 0);
        assert_eq!(is_active_exit_code(Some("listening")), 0);
        assert_eq!(is_active_exit_code(Some("scheduled")), 0);
        assert_eq!(is_active_exit_code(Some("stopped")), 3);
        assert_eq!(is_active_exit_code(Some("failed")), 3);
        assert_eq!(is_active_exit_code(None), 4);

        assert_eq!(status_exit_code(Some("running")), 0);
        assert_eq!(status_exit_code(Some("stopped")), 3);
        assert_eq!(status_exit_code(Some("failed")), 3);
        assert_eq!(status_exit_code(None), 4);

        assert_eq!(is_enabled_exit_code(true), 0);
        assert_eq!(is_enabled_exit_code(false), 1);

        assert_eq!(is_failed_exit_code(true), 0);
        assert_eq!(is_failed_exit_code(false), 1);

        assert_eq!(classify_system_running(false, false), ("running", 0));
        assert_eq!(classify_system_running(true, false), ("degraded", 1));
        assert_eq!(classify_system_running(false, true), ("starting", 1));
        assert_eq!(classify_system_running(true, true), ("degraded", 1));
    }

    #[test]
    fn user_control_socket_path_routing() {
        let env = vec![
            ("XDG_RUNTIME_DIR".to_string(), "/run/user/1000".to_string()),
            ("HOME".to_string(), "/home/egg".to_string()),
        ];
        assert_eq!(resolve_control_path(false, &env), b"/run/graninit/control");
        assert_eq!(
            resolve_control_path(true, &env),
            b"/run/user/1000/graninit/control"
        );
    }

    #[test]
    fn self_exec_loop_guard_skips_matching_inode() {
        let dir =
            std::env::temp_dir().join(format!("graninit-systemctl-guard-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let self_bin = dir.join("graninit");
        let shim_link = dir.join("systemctl-shim");
        let real_bin = dir.join("systemctl-real");
        std::fs::write(&self_bin, b"#!/bin/sh\n").unwrap();
        std::fs::write(&real_bin, b"#!/bin/sh\n").unwrap();
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&self_bin, std::fs::Permissions::from_mode(0o755)).unwrap();
            std::fs::set_permissions(&real_bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        std::os::unix::fs::symlink(&self_bin, &shim_link).unwrap();

        let self_st = sys::stat(self_bin.to_string_lossy().as_bytes()).unwrap();
        let shim_s = shim_link.to_string_lossy().into_owned();
        let real_s = real_bin.to_string_lossy().into_owned();

        // Symlink to self_bin has identical (st_dev, st_ino) -> skipped!
        assert_eq!(pick_fallback_binary(Some(&self_st), &[&shim_s]), None);
        // Falls through to real_bin which has a different inode.
        assert_eq!(
            pick_fallback_binary(Some(&self_st), &[&shim_s, &real_s]),
            Some(real_s.as_str())
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn filters_type_state_and_wire_safe_env() {
        assert!(kind_matches("d", Some("service")));
        assert!(kind_matches("o", Some("service")));
        assert!(!kind_matches("t", Some("service")));
        assert!(kind_matches("t", Some("target")));

        assert!(state_matches("running", Some("active")));
        assert!(state_matches("running", Some("running")));
        assert!(state_matches("failed", Some("failed")));
        assert!(!state_matches("stopped", Some("active")));

        assert!(is_wire_safe_env_pair("WAYLAND_DISPLAY", "wayland-0"));
        assert!(!is_wire_safe_env_pair("1BAD", "x"));
        assert!(!is_wire_safe_env_pair("HAS_SPACE", "a b"));
    }

    #[test]
    fn unit_name_validation_blocks_dot_service_and_smuggling() {
        assert!(!is_valid_unit_name(&normalize_unit(".service", None)));
        assert!(!is_valid_unit_name("dbus logind"));
        assert!(!is_valid_unit_name("foo/bar"));
        assert!(!is_valid_unit_name("foo..bar"));
        assert!(!is_valid_unit_name("a\x7fb"));
        assert!(!is_valid_unit_name(&"x".repeat(513)));
        assert!(is_valid_unit_name("dbus"));
        assert!(is_valid_unit_name("multi-user.target"));

        assert_eq!(query_unit("", b"/nonexistent/graninit.ctl"), Ok(None));
        assert_eq!(
            query_unit("dbus logind", b"/nonexistent/graninit.ctl"),
            Ok(None)
        );
        assert_eq!(validate_unit_names(&["".to_string()]), Err(1));
        assert_eq!(validate_unit_names(&["dbus logind".to_string()]), Err(1));

        let bad_cmd = parse_args(&["is-active", ".service"]).unwrap();
        let bad_units: Vec<String> = bad_cmd
            .args
            .iter()
            .map(|s| normalize_unit(s, None))
            .collect();
        assert_eq!(
            cmd_is_active(&bad_cmd, &bad_units, b"/nonexistent/graninit.ctl"),
            4
        );
    }

    #[test]
    fn import_env_batches_respect_arg_and_wire_caps() {
        let mut pairs = Vec::new();
        for i in 0..64 {
            pairs.push(format!("V{i}=val"));
        }
        let packets = batch_import_env_packets(&pairs);
        assert_eq!(packets.len(), 2);
        assert_eq!(packets[0].len(), 63);
        assert_eq!(packets[1].len(), 1);

        let large_val = "x".repeat(4096);
        let large_pair = format!("LS_COLORS={large_val}");
        assert!(large_pair.len() > 512);
        assert!(large_pair.len() <= crate::manager::MAX_IMPORTED_VALUE + 160);
        let big_pairs = vec![large_pair; 5];
        let big_packets = batch_import_env_packets(&big_pairs);
        assert!(big_packets.len() >= 2);
        for pkt in &big_packets {
            assert!(pkt.len() <= MAX_CTL_ARGS);
            let wire_len = "import-env".len() + pkt.iter().map(|s| 1 + s.len()).sum::<usize>();
            assert!(wire_len < MAX_CTL_WIRE_BYTES);
        }

        assert_eq!(
            send_ctl_verb("start", &["a".repeat(513)], b"/nonexistent/graninit.ctl", true),
            1
        );
    }

    #[test]
    fn procless_fallback_guards_loop_and_empty_argv0() {
        let mut env_ptrs = vec![b"PATH=/usr/bin\0".as_ptr()];
        assert!(prepare_fallback_env(&mut env_ptrs, false));
        assert_eq!(env_ptrs.len(), 2);
        assert!(!prepare_fallback_env(&mut env_ptrs, false));
        assert!(prepare_fallback_env(&mut env_ptrs, true));

        let fake_stack: [usize; 3] = [0, 0, 0];
        let argc = fake_stack[0];
        let mut ap: Vec<*const u8> = Vec::new();
        if argc == 0 {
            ap.push(FALLBACK_DEFAULT_ARGV0.as_ptr());
        }
        assert_eq!(unsafe { cstr_bytes(ap[0], 32) }, b"systemctl");
    }
}

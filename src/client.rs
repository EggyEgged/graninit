//! The command-line client: `graninit <verb>` whenever it is not PID 1.
//!
//! Also answers to `poweroff`, `reboot`, `halt` and `shutdown` when installed
//! under those names. It is never installed as `kexec`: that name belongs to
//! kexec-tools, which loads the kernel that `reboot --kexec` then boots.
//! Everything here is short-lived, so it allocates freely.

use alloc::string::{String, ToString};
use alloc::vec::Vec;

use crate::fmt::Out;
use crate::manager::VERSION;
use crate::sys::{self, SockAddrUn};
use crate::time;

const PATH: &[u8] = b"/run/graninit/control";
const PACKET: usize = 60 << 10;

/// The help text lives with the client-only code (`.graninit.cold`, see
/// link/cold.ld), not in the `.rodata` PID 1 maps.
#[link_section = ".graninit.cold"]
static USAGE_BYTES: [u8; USAGE.len()] = crate::fmt::const_bytes(USAGE);

const USAGE: &str = "\
graninit - control the graninit service manager

usage: graninit COMMAND
  status [NAME...]      show units and their state (default command)
  start NAME...         start units (and stopped needs dependencies)
  stop NAME...          stop units
  restart NAME...       restart units
  reload NAME...        send SIGHUP to running units
  signal NAME SIG       send a signal
  daemon-reload         reload config and unit files without stopping services
  analyze               show boot timing breakdown per unit
  deps [NAME...]        show unit dependency edges
  logs NAME [-n N]      show recent log lines for a unit (or 'graninit')
  poweroff | reboot | halt
  kexec                 reboot into the kernel loaded with 'kexec -l'
                        (also: reboot --kexec)
  reopen-logs           close log files (for log rotation)
  stats                 internal counters
  check                 validate the configuration without contacting PID 1
  convert-systemd FILE  convert a systemd .service (and .timer) to .gran
  import [OPTIONS]      write units for this system's daemons and services
                        (systemd, runit, OpenRC or SysV); see 'import --help'
  selftest              exercise the kernel interfaces graninit relies on
  enable|disable [--now] NAME...  start (or not) at boot; mask|unmask NAME...
  edit NAME             edit a unit's override.conf, checked before it is used
  tree [NAME...]        what depends on what, with live states
  cat NAME...           a unit's file, drop-ins and effective settings
  wait-online [--timeout S]  wait for a default route (network-online)
  mount-local [--timeout S]  mount the local file systems of /etc/fstab but /
                        and enable swap (what the 'fstab' unit runs)
  tmpfiles OPTIONS      apply tmpfiles.d(5) configuration; see 'tmpfiles --help'
  sysusers [--root DIR] create missing sysusers.d(5) system accounts
  zram [--root DIR]     configure zram swap devices (zram-generator.conf)
  crypttab [--root DIR] unlock non-root encrypted volumes in /etc/crypttab
  random-seed load|save load or save kernel random-pool seed
  binfmt [--root DIR]   register binfmt.d(5) binary handlers
  version | help

Options:
  --tsv   print replies verbatim (tab separated values) instead of a table
";

fn print(fd: sys::RawFd, bytes: &[u8]) {
    let _ = sys::write_all(fd, bytes);
}

fn basename(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

fn complain(msg: &str) -> i32 {
    print(2, format!("graninit: {msg}\n").as_bytes());
    1
}

/// Maps symlinked power-command invocations (`poweroff`, `reboot`, `halt`,
/// `shutdown`) and their standard POSIX/SysV/elogind flags into a graninit
/// control verb; `--kexec` turns a reboot into a kexec. Returns `None` if
/// invoked as `graninit`/`graninitctl`.
fn power_verb(name: &str, args: &[&str]) -> Option<&'static str> {
    let verb = power_verb_plain(name, args)?;
    if verb == "reboot" && args.iter().any(|&a| a == "--kexec") {
        return Some("kexec");
    }
    Some(verb)
}

fn power_verb_plain(name: &str, args: &[&str]) -> Option<&'static str> {
    match name {
        "poweroff" => Some("poweroff"),
        "reboot" => Some("reboot"),
        "halt" => {
            if args.iter().any(|&a| a == "-p" || a == "--poweroff") {
                Some("poweroff")
            } else if args.iter().any(|&a| a == "--reboot") {
                Some("reboot")
            } else {
                Some("halt")
            }
        }
        "shutdown" => {
            if args.iter().any(|&a| a == "-r" || a == "--reboot") {
                Some("reboot")
            } else if args.iter().any(|&a| a == "-H" || a == "--halt") {
                Some("halt")
            } else {
                // `-h`, `-P`, `--poweroff`, `now`, or bare `shutdown`
                Some("poweroff")
            }
        }
        _ => None,
    }
}

/// The command `install.sh --replace-init` replaced, for a machine booted
/// with its previous init (no `/run/graninit/control`): `<name>.pre-graninit`
/// next to where graninit's link is, or runit's `halt.runit`. `argv[0]` stays
/// `poweroff`/`reboot`/..., which is what systemctl, BusyBox and runit's halt
/// all look at.
fn fallback_power_program(name: &str) -> Option<String> {
    const DIRS: [&str; 4] = ["/sbin", "/usr/sbin", "/usr/bin", "/bin"];
    let mut candidates: Vec<String> = DIRS.iter().map(|d| format!("{d}/{name}.pre-graninit")).collect();
    if matches!(name, "poweroff" | "reboot" | "halt") {
        candidates.extend(DIRS.iter().map(|d| format!("{d}/halt.runit")));
    }
    candidates.into_iter().find(|p| matches!(sys::stat(p.as_bytes()), Ok(s) if s.executable()))
}

/// If invoked as a power command while the machine runs its previous init,
/// hands the request to that init's own command (see
/// [`fallback_power_program`]). Returns only if that is impossible.
#[inline(never)]
fn fallback_power(name: &str, argv: &[String]) -> Option<i32> {
    let fallback = fallback_power_program(name)?;
    let mut path_c = fallback.into_bytes();
    path_c.push(0);
    let mut arg_bufs: Vec<Vec<u8>> = argv
        .iter()
        .map(|s| {
            let mut b = s.as_bytes().to_vec();
            b.push(0);
            b
        })
        .collect();
    if arg_bufs.is_empty() {
        arg_bufs.push(b"halt\0".to_vec());
    }
    let mut ptrs: Vec<*const u8> = arg_bufs.iter().map(|b| b.as_ptr()).collect();
    ptrs.push(core::ptr::null());
    let env_c = b"PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin\0";
    let envp = [env_c.as_ptr(), core::ptr::null()];
    let _ = unsafe {
        sys::ck(sys::sc3(
            sys::nr::EXECVE,
            path_c.as_ptr() as usize,
            ptrs.as_ptr() as usize,
            envp.as_ptr() as usize,
        ))
    };
    None
}

/// What `_start` runs when it is not PID 1: `graninit --user` (the supervisor
/// of a user's session, or its client) or the ordinary client.
pub fn run_entry(stack: *const usize, t0: u64, argv: &[String]) -> i32 {
    if argv.first().is_some_and(|s| basename(s) == "systemctl") {
        return unsafe { crate::systemctl::run(stack, argv) };
    }
    if argv.get(1).map(String::as_str) == Some("--user") {
        // The environment is only looked at for these.
        let env = unsafe { crate::user::env_from_stack(stack) };
        if argv.len() == 2 || (argv.len() == 3 && argv[2] == "--daemon") {
            crate::user::supervise(t0, env)
        } else {
            crate::user::client(argv, env)
        }
    } else if argv.get(1).is_some_and(|v| ADMIN_VERBS.contains(&v.as_str())) {
        // The editor, PATH and so on come from the caller's environment.
        let env = unsafe { crate::user::env_from_stack(stack) };
        run_in(argv, &Target { path: PATH.to_vec(), user: false, env, state_dir: String::new(), config_home: String::new(), runtime_dir: String::new() })
    } else {
        run(argv)
    }
}

/// Commands that change or show the configuration, not the running system.
pub const ADMIN_VERBS: [&str; 7] = ["enable", "disable", "mask", "unmask", "edit", "tree", "cat"];

/// What the command-line client talks to: PID 1, or a user's supervisor.
pub struct Target {
    pub path: Vec<u8>,
    pub user: bool,
    /// The client's own environment (for `import-env KEY`).
    pub env: Vec<(String, String)>,
    /// `$XDG_STATE_HOME/graninit`, where a user session logs.
    pub state_dir: String,
    /// `$XDG_CONFIG_HOME` and `$XDG_RUNTIME_DIR` of a user session.
    pub config_home: String,
    pub runtime_dir: String,
}

impl Target {
    pub fn system() -> Target {
        Target { path: PATH.to_vec(), user: false, env: Vec::new(), state_dir: String::new(), config_home: String::new(), runtime_dir: String::new() }
    }
}

pub fn run(argv: &[String]) -> i32 {
    run_in(argv, &Target::system())
}

pub fn run_in(argv: &[String], target: &Target) -> i32 {
    let name = argv.first().map(|s| basename(s)).unwrap_or("graninit");
    // `--tsv` anywhere prints replies verbatim (tab separated) instead of
    // as a table; it is for scripts and is not sent to PID 1.
    let tsv = argv.iter().skip(1).any(|s| s == "--tsv");
    let args: Vec<&str> = argv.iter().skip(1).filter(|s| s.as_str() != "--tsv").map(|s| s.as_str()).collect();

    if name == "kexec" {
        // Left behind by an older install.sh, which overwrote kexec-tools.
        return complain(
            "this 'kexec' is a link to graninit, not kexec-tools; reinstall your distribution's \
             kexec-tools package and use 'reboot --kexec' to boot a loaded kernel",
        );
    }
    let power = power_verb(name, &args);
    if power.is_none() {
        match args.first().copied() {
            Some("help") | Some("--help") | Some("-h") => {
                print(1, &USAGE_BYTES);
                return 0;
            }
            Some("version") | Some("--version") | Some("-V") => {
                print(1, format!("graninit {VERSION}\n").as_bytes());
                return 0;
            }
            Some("check") => return crate::tools::check(),
            Some("convert-systemd") => return crate::tools::convert_systemd(&args[1..]),
            Some("import") => return crate::import::run(&args[1..]),
            Some("selftest") => return crate::tools::selftest(),
            Some("logs") => return crate::tools::logs(&args[1..]),
            Some(v) if ADMIN_VERBS.contains(&v) => {
                let ctx = if target.user {
                    crate::admin::Ctx::user(&target.config_home, &target.runtime_dir, &target.env)
                } else {
                    crate::admin::Ctx::system(&target.env)
                };
                return crate::admin::run(v, &args[1..], &ctx);
            }
            Some("wait-online") => return crate::online::run(&args[1..]),
            Some("mount-local") => return crate::mountlocal::run(&args[1..]),
            Some("tmpfiles") => return crate::tmpfiles::run(&args[1..]),
            Some("sysusers") => return crate::sysusers::run(&args[1..]),
            Some("zram") => return crate::storage::run_zram(&args[1..]),
            Some("crypttab") => return crate::storage::run_crypttab(&args[1..]),
            Some("random-seed") => return crate::storage::run_random_seed(&args[1..]),
            Some("binfmt") => return crate::storage::run_binfmt(&args[1..]),
            Some("journal-sink") => return crate::storage::run_journal_sink(&args[1..]),
            Some("dbus-bridge") => {
                let ctl_opt = if target.user { Some(target.path.as_slice()) } else { None };
                return crate::dbus_bridge::run(&args[1..], target.user, ctl_opt);
            }
            Some("syslogd") => return crate::syslogd::run(&args[1..]),
            Some("logind") => return crate::logind::run(&args[1..]),
            Some("bench") => return crate::tools::bench(&args[1..]),
            _ => {}
        }
    } else if args.iter().any(|&a| a == "-h" && name != "shutdown" || a == "--help") {
        print(1, &USAGE_BYTES);
        return 0;
    }

    let (verb, extra_args): (String, &[&str]) = match power {
        Some(v) => (v.to_string(), &[]),
        // `graninit reboot --kexec`, like the `reboot --kexec` symlink.
        None if args.first() == Some(&"reboot") && args[1..].iter().any(|&a| a == "--kexec") => ("kexec".to_string(), &[]),
        None => match args.first() {
            Some(v) => (v.to_string(), &args[1..]),
            None => ("status".to_string(), &[]),
        },
    };
    // `import-env KEY` takes the value from this process's environment.
    let expanded: Vec<String>;
    let extra_args: &[&str] = if target.user && verb == "import-env" {
        let mut v = Vec::new();
        for a in extra_args {
            if a.contains('=') {
                v.push(a.to_string());
            } else {
                match target.env.iter().find(|(k, _)| k == a) {
                    Some((k, val)) => v.push(format!("{k}={val}")),
                    None => return complain(&format!("import-env: {a} is not set in this environment")),
                }
            }
        }
        expanded = v;
        &expanded.iter().map(|s| s.as_str()).collect::<Vec<&str>>()[..]
    } else {
        extra_args
    };

    // The protocol is whitespace-separated text; reject anything that would
    // smuggle in extra arguments.
    let mut request = String::from(&verb);
    for arg in extra_args {
        let limit = if target.user && verb == "import-env" { crate::manager::MAX_IMPORTED_VALUE + 160 } else { 512 };
        if arg.len() > limit || arg.bytes().any(|b| b <= 0x20 || b == 0x7f) {
            return complain("invalid argument");
        }
        request.push(' ');
        request.push_str(arg);
    }
    if request.len() >= 16 << 10 {
        return complain("request too long");
    }

    let reply = match ask(&request, &target.path) {
        Ok(reply) => reply,
        Err(sys::Errno::NOENT) => {
            if power.is_some() {
                if let Some(code) = fallback_power(name, argv) {
                    return code;
                }
            }
            return complain(&format!("graninit is not running (no {})", String::from_utf8_lossy(&target.path)));
        }
        Err(sys::Errno::CONNREFUSED) => return complain(&format!("graninit is not listening on {}", String::from_utf8_lossy(&target.path))),
        Err(sys::Errno::TIMEDOUT) => return complain("graninit did not answer within 10 seconds"),
        Err(e) => return complain(&format!("cannot talk to graninit: {e}")),
    };

    let header_end = reply.find('\n').unwrap_or(reply.len());
    let payload = if reply.len() > header_end + 1 { &reply[header_end + 1..] } else { "" };
    let mut header = reply[..header_end].split(' ');
    let ok = header.next() == Some("ok");
    let code: i32 = header.next().and_then(|c| c.parse().ok()).unwrap_or(1);
    let now: u64 = header.next().and_then(|c| c.parse().ok()).unwrap_or(0);

    if verb == "status" && ok && !tsv {
        print(1, status_table(payload, now).as_bytes());
    } else if verb == "analyze" && ok && !tsv {
        print(1, analyze_table(payload).as_bytes());
    } else if verb == "deps" && ok && !tsv {
        print(1, deps_table(payload).as_bytes());
    } else if ok {
        print(1, payload.as_bytes());
    } else {
        for line in payload.lines().filter(|l| !l.is_empty()) {
            print(2, format!("graninit: {line}\n").as_bytes());
        }
    }
    code
}

/// One round trip over the control socket.
pub fn ask(request: &str, path: &[u8]) -> Result<String, sys::Errno> {
    ask_inner(request, path, None)
}

#[cold]
pub fn ask_for_uid(request: &str, path: &[u8], expected_uid: u32) -> Result<String, sys::Errno> {
    ask_inner(request, path, Some(expected_uid))
}

fn ask_inner(request: &str, path: &[u8], expected_uid: Option<u32>) -> Result<String, sys::Errno> {
    // Blocking socket: the reply arrives when PID 1 gets around to it.
    let fd = sys::socket_raw(sys::AF_UNIX, sys::SOCK_SEQPACKET)?;
    sys::setsockopt_int(fd, sys::SOL_SOCKET, sys::SO_RCVBUF, 256 << 10)?;
    sys::set_recv_timeout(fd, 10_000)?;
    sys::connect(fd, &SockAddrUn::new(path)?)?;
    // A user's supervisor is that user's: whatever else answers is refused.
    if path != PATH {
        let peer = sys::peer_cred(fd).map(|c| c.uid)?;
        let allowed = match expected_uid {
            Some(uid) => peer == uid || (sys::geteuid() != 0 && peer == sys::geteuid()),
            None => peer == sys::geteuid(),
        };
        if !allowed {
            sys::close_quiet(fd);
            return Err(sys::Errno::PERM);
        }
    }
    sys::send(fd, request.as_bytes())?;
    let mut text = Vec::new();
    let mut buf = crate::heap::MmapBuf::new(PACKET)?;
    // Cap untrusted user-supervisor control replies to 64 KiB and a 10 s wall-clock deadline.
    const MAX_UID_CTL_REPLY: usize = 64 * 1024;
    let deadline_ns = expected_uid.map(|_| crate::time::now_ns().saturating_add(10_000_000_000));
    // An empty packet (or EOF) ends the reply. EAGAIN means the timeout hit.
    let mut timed_out = false;
    loop {
        if let Some(dl) = deadline_ns {
            if crate::time::now_ns() >= dl {
                timed_out = true;
                break;
            }
        }
        match sys::recv(fd, &mut buf) {
            Ok(0) => break,
            Ok(n) => {
                if expected_uid.is_some() && text.len().saturating_add(n) > MAX_UID_CTL_REPLY {
                    sys::close_quiet(fd);
                    return Err(sys::Errno::NOMEM);
                }
                text.extend_from_slice(&buf[..n]);
            }
            Err(sys::Errno::AGAIN) => {
                timed_out = true;
                break;
            }
            Err(_) => break,
        }
    }
    sys::close_quiet(fd);
    if timed_out && (expected_uid.is_some() || text.is_empty()) {
        return Err(sys::Errno::TIMEDOUT);
    }
    Ok(String::from_utf8_lossy(&text).into_owned())
}

fn duration(ns: u64) -> String {
    let mut buf = [0u8; 32];
    let mut out = Out::new(&mut buf);
    time::format_duration(ns, &mut out);
    out.as_str().to_string()
}

/// Renders the TSV rows of a status reply as an aligned table.
fn status_table(payload: &str, now: u64) -> String {
    let rows: Vec<Vec<&str>> = payload.lines().filter(|l| !l.is_empty()).map(|l| l.split('\t').collect()).collect();
    if rows.is_empty() {
        return "no units\n".to_string();
    }
    let width = rows.iter().map(|r| r[0].len()).max().unwrap_or(4).max(4);
    let mut out = format!("{:<width$}  {:<8} {:>6}  {:<8} {:>8}  {}\n", "UNIT", "STATE", "PID", "UPTIME", "RESTARTS", "LAST");
    for r in &rows {
        if r.len() < 7 {
            continue;
        }
        let pid: i64 = r[3].parse().unwrap_or(0);
        let started: u64 = r[4].parse().unwrap_or(0);
        let uptime = if pid > 0 && now > started { duration(now - started) } else { "-".to_string() };
        out.push_str(&format!("{:<width$}  {:<8} {:>6}  {:<8} {:>8}  {}\n", r[0], r[1], r[3], uptime, r[5], r[6]));
    }
    out
}

/// Renders the TSV rows of an `analyze` reply as a boot-timeline table.
fn analyze_table(payload: &str) -> String {
    let mut boot_ns = 0u64;
    let mut rows: Vec<(&str, &str, u64, u64, u64)> = Vec::new();
    for line in payload.lines().filter(|l| !l.is_empty()) {
        let cols: Vec<&str> = line.split('\t').collect();
        if cols.len() == 2 && cols[0] == "boot" {
            boot_ns = cols[1].parse().unwrap_or(0);
        } else if cols.len() >= 5 {
            rows.push((
                cols[0],
                cols[1],
                cols[2].parse().unwrap_or(0),
                cols[3].parse().unwrap_or(0),
                cols[4].parse().unwrap_or(0),
            ));
        }
    }
    rows.sort_by_key(|r| r.2);
    // 0: some boot unit has not settled yet (PID 1 has no completion time).
    let mut out = if boot_ns == 0 {
        format!("Boot still in progress ({} units)\n", rows.len())
    } else {
        format!("Boot completed in {} ({} units)\n", duration(boot_ns), rows.len())
    };
    if rows.is_empty() {
        return out;
    }
    let width = rows.iter().map(|r| r.0.len()).max().unwrap_or(4).max(4);
    out.push_str(&format!("{:<width$}  {:<8} {:>10} {:>10} {:>10}\n", "UNIT", "STATE", "START", "READY", "DURATION"));
    for (name, state, start, ready, dur) in rows {
        out.push_str(&format!(
            "{:<width$}  {:<8} {:>10} {:>10} {:>10}\n",
            name,
            state,
            duration(start),
            duration(ready),
            duration(dur)
        ));
    }
    out
}

fn deps_table(payload: &str) -> String {
    let rows: Vec<Vec<&str>> = payload.lines().filter(|l| !l.is_empty()).map(|l| l.split('\t').collect()).collect();
    if rows.is_empty() {
        return "no units\n".to_string();
    }
    let width = rows.iter().map(|r| r[0].len()).max().unwrap_or(4).max(4);
    let mut out = format!("{:<width$}  {:<24} {}\n", "UNIT", "NEEDS", "AFTER");
    for r in rows {
        let needs = r.get(1).copied().filter(|s| !s.is_empty()).unwrap_or("-");
        let after = r.get(2).copied().filter(|s| !s.is_empty()).unwrap_or("-");
        out.push_str(&format!("{:<width$}  {:<24} {}\n", r[0], needs, after));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn table_layout() {
        let payload = "sshd\trunning\td\t812\t1000\t0\t-\t1\nmountall\tdone\to\t0\t0\t0\texit 0\t1\nweb\tfailed\td\t0\t0\t2\tcannot execute /bin/web: ENOENT (2)\t1\n";
        let table = status_table(payload, 1000 + 3_655_000_000_000);
        let lines: Vec<&str> = table.lines().collect();
        assert_eq!(lines.len(), 4);
        assert!(lines[1].starts_with("sshd") && lines[1].contains("running"), "{}", lines[1]);
        assert!(lines[1].contains("  1h0m55s  "), "{}", lines[1]);
        assert!(lines[2].contains("done      ") && lines[2].contains(" exit 0"), "{}", lines[2]);
        assert!(lines[3].contains("cannot execute /bin/web: ENOENT (2)"), "{}", lines[3]);
    }

    #[test]
    fn names_and_escaping() {
        assert_eq!(basename("/usr/bin/poweroff"), "poweroff");
        assert_eq!(basename("graninit"), "graninit");
        assert_eq!(power_verb("poweroff", &["-f"]), Some("poweroff"));
        assert_eq!(power_verb("reboot", &["--force"]), Some("reboot"));
        assert_eq!(power_verb("halt", &[]), Some("halt"));
        assert_eq!(power_verb("halt", &["-p"]), Some("poweroff"));
        assert_eq!(power_verb("shutdown", &["-r", "now"]), Some("reboot"));
        assert_eq!(power_verb("shutdown", &["-h", "now"]), Some("poweroff"));
        assert_eq!(power_verb("shutdown", &["-H", "now"]), Some("halt"));
        // kexec is a reboot flag; the `kexec` name belongs to kexec-tools.
        assert_eq!(power_verb("reboot", &["--kexec"]), Some("kexec"));
        assert_eq!(power_verb("shutdown", &["-r", "--kexec", "now"]), Some("kexec"));
        assert_eq!(power_verb("halt", &["--reboot", "--kexec"]), Some("kexec"));
        assert_eq!(power_verb("poweroff", &["--kexec"]), Some("poweroff"));
        assert_eq!(power_verb("kexec", &["-l", "/boot/vmlinuz"]), None);
        assert_eq!(run(&["/sbin/kexec".to_string(), "-e".to_string()]), 1);
        assert_eq!(power_verb("graninit", &["status"]), None);
    }
}

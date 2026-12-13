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
    let has = |flags: &[&str]| args.iter().any(|a| flags.contains(a));
    let verb = match name {
        "poweroff" => "poweroff",
        "reboot" => "reboot",
        "halt" if has(&["-p", "--poweroff"]) => "poweroff",
        "halt" if has(&["--reboot"]) => "reboot",
        "halt" => "halt",
        "shutdown" if has(&["-r", "--reboot"]) => "reboot",
        "shutdown" if has(&["-H", "--halt"]) => "halt",
        "shutdown" => "poweroff", // `-h`, `-P`, `--poweroff`, `now`, or bare `shutdown`
        _ => return None,
    };
    Some(if verb == "reboot" && has(&["--kexec"]) { "kexec" } else { verb })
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
    let mut path_c = fallback_power_program(name)?.into_bytes();
    path_c.push(0);
    let mut arg_bufs: Vec<Vec<u8>> = argv.iter().map(|s| [s.as_bytes(), b"\0"].concat()).collect();
    if arg_bufs.is_empty() {
        arg_bufs.push(b"halt\0".to_vec());
    }
    let mut ptrs: Vec<*const u8> = arg_bufs.iter().map(|b| b.as_ptr()).collect();
    ptrs.push(core::ptr::null());
    let env_c = b"PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin\0";
    let envp = [env_c.as_ptr(), core::ptr::null()];
    let _ = unsafe { sys::ck(sys::sc3(sys::nr::EXECVE, path_c.as_ptr() as usize, ptrs.as_ptr() as usize, envp.as_ptr() as usize)) };
    None
}

#[inline(never)]
pub fn run_entry(argv: &[String]) -> i32 {
    run(argv)
}

pub fn run(argv: &[String]) -> i32 {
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
            Some("help" | "--help" | "-h") => { print(1, &USAGE_BYTES); return 0; }
            Some("version" | "--version" | "-V") => { print(1, format!("graninit {VERSION}\n").as_bytes()); return 0; }
            Some("check") => return crate::tools::check(&args[1..]),
            Some("logs") => return crate::tools::logs(&args[1..]),
            Some("bench") => return crate::tools::bench(&args[1..]),
            _ => {}
        }
    } else if args.iter().any(|&a| a == "-h" && name != "shutdown" || a == "--help") {
        print(1, &USAGE_BYTES);
        return 0;
    }

    let (verb, extra_args): (String, &[&str]) = match power {
        Some(v) => (v.to_string(), &[]),
        None if args.first() == Some(&"reboot") && args[1..].contains(&"--kexec") => ("kexec".to_string(), &[]),
        None => args.first().map_or(("status".to_string(), &[][..]), |v| (v.to_string(), &args[1..])),
    };
    let mut request = String::from(&verb);
    for arg in extra_args {
        if arg.len() > 512 || arg.bytes().any(|b| b <= 0x20 || b == 0x7f) { return complain("invalid argument"); }
        request.push(' ');
        request.push_str(arg);
    }
    if request.len() >= 16 << 10 { return complain("request too long"); }

    let reply = match ask(&request, PATH) {
        Ok(reply) => reply,
        Err(sys::Errno::NOENT) => {
            if power.is_some() { if let Some(code) = fallback_power(name, argv) { return code; } }
            return complain(&format!("graninit is not running (no {})", String::from_utf8_lossy(PATH)));
        }
        Err(sys::Errno::CONNREFUSED) => return complain(&format!("graninit is not listening on {}", String::from_utf8_lossy(PATH))),
        Err(sys::Errno::TIMEDOUT) => return complain("graninit did not answer within 10 seconds"),
        Err(e) => return complain(&format!("cannot talk to graninit: {e}")),
    };

    let header_end = reply.find('\n').unwrap_or(reply.len());
    let payload = if reply.len() > header_end + 1 { &reply[header_end + 1..] } else { "" };
    let mut header = reply[..header_end].split(' ');
    let ok = header.next() == Some("ok");
    let code: i32 = header.next().and_then(|c| c.parse().ok()).unwrap_or(1);
    let now: u64 = header.next().and_then(|c| c.parse().ok()).unwrap_or(0);

    match (verb.as_str(), ok, tsv) {
        ("status", true, false) => print(1, status_table(payload, now).as_bytes()),
        ("analyze", true, false) => print(1, analyze_table(payload).as_bytes()),
        ("deps", true, false) => print(1, deps_table(payload).as_bytes()),
        (_, true, _) => print(1, payload.as_bytes()),
        (_, false, _) => {
            for line in payload.lines().filter(|l| !l.is_empty()) {
                print(2, format!("graninit: {line}\n").as_bytes());
            }
        }
    }
    code
}

/// One round trip over the control socket.
pub fn ask(request: &str, path: &[u8]) -> Result<String, sys::Errno> {
    // Blocking socket: the reply arrives when PID 1 gets around to it.
    let fd = sys::socket_raw(sys::AF_UNIX, sys::SOCK_SEQPACKET)?;
    sys::setsockopt_int(fd, sys::SOL_SOCKET, sys::SO_RCVBUF, 256 << 10)?;
    sys::set_recv_timeout(fd, 10_000)?;
    sys::connect(fd, &SockAddrUn::new(path)?)?;
    // A user's supervisor is that user's: whatever else answers is refused.
    if path != PATH && sys::peer_cred(fd).map(|c| c.uid)? != sys::geteuid() {
        sys::close_quiet(fd);
        return Err(sys::Errno::PERM);
    }
    sys::send(fd, request.as_bytes())?;
    let mut text = Vec::new();
    // Use a stack buffer for typical replies (<= 8 KiB) to avoid mmap/munmap
    // per CLI round-trip, falling back to a 60 KiB MmapBuf only for huge replies.
    let mut stack_buf = [0u8; 8192];
    let mut big_buf: Option<crate::heap::MmapBuf> = None;
    // An empty packet (or EOF) ends the reply. EAGAIN means the timeout hit.
    let mut timed_out = false;
    loop {
        let buf: &mut [u8] = match big_buf.as_deref_mut() {
            Some(b) => b,
            None => &mut stack_buf,
        };
        match sys::recv(fd, buf) {
            Ok(0) => break,
            Ok(n) => {
                text.extend_from_slice(&buf[..n]);
                if big_buf.is_none() && n == stack_buf.len() {
                    big_buf = crate::heap::MmapBuf::new(PACKET).ok();
                }
            }
            Err(sys::Errno::AGAIN) => {
                timed_out = true;
                break;
            }
            Err(_) => break,
        }
    }
    sys::close_quiet(fd);
    if text.is_empty() && timed_out {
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

fn parse_tsv(payload: &str) -> Vec<Vec<&str>> {
    payload.lines().filter(|l| !l.is_empty()).map(|l| l.split('\t').collect()).collect()
}

fn col_width<'a>(names: impl Iterator<Item = &'a str>) -> usize {
    names.map(str::len).max().unwrap_or(4).max(4)
}

/// Renders the TSV rows of a status reply as an aligned table.
fn status_table(payload: &str, now: u64) -> String {
    let rows = parse_tsv(payload);
    if rows.is_empty() { return "no units\n".to_string(); }
    let width = col_width(rows.iter().map(|r| r[0]));
    let mut out = format!("{:<width$}  {:<8} {:>6}  {:<8} {:>8}  {}\n", "UNIT", "STATE", "PID", "UPTIME", "RESTARTS", "LAST");
    for r in rows.iter().filter(|r| r.len() >= 7) {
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
    let mut rows = Vec::new();
    for cols in parse_tsv(payload) {
        if cols.len() == 2 && cols[0] == "boot" {
            boot_ns = cols[1].parse().unwrap_or(0);
        } else if cols.len() >= 5 {
            let p = |i: usize| cols[i].parse::<u64>().unwrap_or(0);
            rows.push((cols[0], cols[1], p(2), p(3), p(4)));
        }
    }
    rows.sort_by_key(|r| r.2);
    let mut out = if boot_ns == 0 {
        format!("Boot still in progress ({} units)\n", rows.len())
    } else {
        format!("Boot completed in {} ({} units)\n", duration(boot_ns), rows.len())
    };
    if rows.is_empty() { return out; }
    let width = col_width(rows.iter().map(|r| r.0));
    out.push_str(&format!("{:<width$}  {:<8} {:>10} {:>10} {:>10}\n", "UNIT", "STATE", "START", "READY", "DURATION"));
    for (name, state, start, ready, dur) in rows {
        out.push_str(&format!("{:<width$}  {:<8} {:>10} {:>10} {:>10}\n", name, state, duration(start), duration(ready), duration(dur)));
    }
    out
}

fn deps_table(payload: &str) -> String {
    let rows = parse_tsv(payload);
    if rows.is_empty() { return "no units\n".to_string(); }
    let width = col_width(rows.iter().map(|r| r[0]));
    let mut out = format!("{:<width$}  {:<24} {}\n", "UNIT", "NEEDS", "AFTER");
    for r in rows {
        let cell = |i: usize| r.get(i).copied().filter(|s| !s.is_empty()).unwrap_or("-");
        out.push_str(&format!("{:<width$}  {:<24} {}\n", r[0], cell(1), cell(2)));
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

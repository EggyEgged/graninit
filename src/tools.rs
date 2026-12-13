//! Offline subcommands: `check`, `selftest`, and the `bench` workload helper.
//!
//! `bench` exists so that benchmarks can use one tiny, identical program as
//! the "service" for every init system: it records its start time and then
//! does what the scenario needs.

use alloc::format;
#[cfg(test)]
use alloc::string::String;
use alloc::vec::Vec;

use crate::manager::Manager;
use crate::sys::{self, RawFd};
use crate::time;
use crate::unit::State;

fn print(fd: RawFd, bytes: &[u8]) {
    let _ = sys::write_all(fd, bytes);
}

/// Validates the configuration exactly as boot would, without PID 1.
#[cold]
#[inline(never)]
pub fn check(args: &[&str]) -> i32 {
    let mut errors = Vec::new();
    let mut cfg = if let Some(&dir) = args.first() {
        let conf = format!("{}/graninit.conf", dir.trim_end_matches('/'));
        let mut c = crate::init::load_config_at(conf.as_bytes(), &mut errors).unwrap_or_default();
        c.services_dirs = alloc::vec![format!("{}/services.d", dir.trim_end_matches('/'))];
        c
    } else {
        crate::init::load_config(&mut errors).unwrap_or_default()
    };
    if args.first().is_some() {
        cfg.getty.ttys.clear();
        cfg.getty.serial.clear();
    }
    let mut mgr = match Manager::new(cfg, time::now_ns()) {
        Ok(m) => m,
        Err(e) => { print(2, format!("graninit: check: cannot initialise: {e}\n").as_bytes()); return 1; }
    };
    mgr.silent = true;
    let mut problems = mgr.load(false);
    problems.extend(errors);
    for u in mgr.units.iter().filter(|u| u.state != State::Failed) {
        for setup in u.setup.iter().chain(u.setup_stop.iter()) {
            let prog = setup.program();
            let reason = if !prog.contains('/') {
                Some("program not found in PATH")
            } else if !matches!(sys::stat(prog.as_bytes()), Ok(s) if s.executable()) {
                Some("program does not exist or is not executable")
            } else {
                None
            };
            if let Some(msg) = reason {
                problems.push(format!("{}: [{}]: {msg}: {prog}", u.cfg.file, u.cfg.name));
            }
        }
    }
    if problems.is_empty() {
        let boots = mgr.units.iter().filter(|u| u.cfg.boot && u.state != State::Failed).count();
        print(1, format!("OK: {} units, {} started at boot\n", mgr.units.len(), boots).as_bytes());
        return 0;
    }
    for p in &problems { print(2, format!("graninit: check: {p}\n").as_bytes()); }
    1
}

/// Prints the last `N` lines of a unit's log file (default 50; 0 = all).
#[cold]
#[inline(never)]
pub fn logs(args: &[&str]) -> i32 {
    let mut errors = Vec::new();
    let cfg = crate::init::load_config(&mut errors).unwrap_or_default();
    logs_in(args, &cfg.log_dir)
}

/// [`logs`] for the log directory `log_dir` (a user session's, say).
#[cold]
#[inline(never)]
pub fn logs_in(args: &[&str], log_dir: &str) -> i32 {
    let mut unit: Option<&str> = None;
    let (mut lines, mut follow, mut i) = (50usize, false, 0usize);
    while i < args.len() {
        match args[i] {
            "-n" | "--lines" => {
                i += 1;
                let Some(val) = args.get(i).and_then(|s| s.parse::<usize>().ok()) else {
                    print(2, b"graninit: logs: -n expects a non-negative integer\n");
                    return 2;
                };
                lines = val;
            }
            "-f" | "--follow" => follow = true,
            s if s.starts_with('-') => { print(2, format!("graninit: logs: unknown option '{s}'\n").as_bytes()); return 2; }
            s if unit.is_none() => unit = Some(s),
            _ => { print(2, b"usage: graninit logs UNIT [-n LINES] [-f]\n"); return 2; }
        }
        i += 1;
    }
    let Some(name) = unit else { print(2, b"usage: graninit logs UNIT [-n LINES] [-f]\n"); return 2; };
    if !crate::config::is_valid_name(name) {
        print(2, format!("graninit: logs: invalid unit name '{name}'\n").as_bytes());
        return 1;
    }
    let path = format!("{}/{name}.log", log_dir.trim_end_matches('/'));
    let fd = match sys::open(path.as_bytes(), sys::o::RDONLY | sys::o::CLOEXEC, 0) {
        Ok(fd) => fd,
        Err(sys::Errno::NOENT) => { print(2, format!("graninit: logs: no log file at {path}\n").as_bytes()); return 1; }
        Err(e) => { print(2, format!("graninit: logs: cannot read {path}: {e}\n").as_bytes()); return 1; }
    };
    let ino = sys::fstat(fd).map(|s| s.ino).unwrap_or(0);
    let data = match sys::read_fd_all(fd, 16 << 20) {
        Ok(d) => d,
        Err(e) => { print(2, format!("graninit: logs: cannot read {path}: {e}\n").as_bytes()); return 1; }
    };
    let read_len = data.len() as u64;
    if lines == 0 || data.is_empty() {
        print(1, &data);
        return if follow { follow_log(fd, ino, read_len, &path, 1, 0) } else { 0 };
    }
    // Right after a rotation the live log is short: the lines before it are
    // in `<name>.log.1`.
    let have = data.iter().filter(|&&b| b == b'\n').count();
    let mut data = data;
    if have < lines {
        if let Ok(older) = sys::read_file(format!("{path}.1").as_bytes(), 16 << 20) {
            let mut joined = older[tail_offset(&older, lines - have)..].to_vec();
            if joined.last().is_some_and(|&b| b != b'\n') {
                joined.push(b'\n');
            }
            joined.extend_from_slice(&data);
            data = joined;
        }
    }
    print(1, &data[tail_offset(&data, lines)..]);
    if follow {
        return follow_log(fd, ino, read_len, &path, 1, 0);
    }
    0
}

/// Byte offset in `data` where the last `lines` lines begin.
fn tail_offset(data: &[u8], lines: usize) -> usize {
    let mut pos = data.len();
    if pos > 0 && data[pos - 1] == b'\n' {
        pos -= 1;
    }
    let mut seen = 0usize;
    while pos > 0 {
        pos -= 1;
        if data[pos] == b'\n' {
            seen += 1;
            if seen == lines {
                return pos + 1;
            }
        }
    }
    0
}

/// Keeps printing what is appended to the log at `path`, which `fd` (inode
/// `ino`, read up to `pos`) is. Survives rotation: when `path` is another
/// file, what is left of the old one is printed first and the new one is
/// followed from its start; a truncated file is read again from the top.
/// Waits on inotify (the file and its directory), re-checking at least every
/// 500 ms. `deadline_ns` (boot clock, 0 for none) ends the loop, for tests.
#[cold]
#[inline(never)]
pub(crate) fn follow_log(mut fd: RawFd, mut ino: u64, mut pos: u64, path: &str, out: RawFd, deadline_ns: u64) -> i32 {
    let dir = match path.rfind('/') {
        Some(0) => "/",
        Some(i) => &path[..i],
        None => ".",
    };
    let (Ok(ify), Ok(ep)) = (sys::inotify_init(), sys::epoll_create()) else {
        print(2, b"graninit: logs: cannot watch the log (inotify)\n");
        return 1;
    };
    let _ = sys::epoll_ctl(ep, sys::EPOLL_CTL_ADD, ify, sys::EpollEvent { events: sys::EPOLIN, data: 0 });
    let _ = sys::inotify_add_watch(ify, dir.as_bytes(), sys::IN_CREATE | sys::IN_MOVED_TO);
    let file_events = sys::IN_MODIFY | sys::IN_MOVE_SELF | sys::IN_DELETE_SELF;
    let _ = sys::inotify_add_watch(ify, path.as_bytes(), file_events);
    let mut buf = [0u8; 16384];
    let mut events = [sys::EpollEvent { events: 0, data: 0 }; 4];
    loop {
        // Everything readable on `fd` now.
        if !drain_fd(fd, &mut pos, out, &mut buf) {
            return 0; // the reader went away
        }
        match sys::stat(path.as_bytes()) {
            // Rotated: the old file's last bytes first, then the new one.
            Ok(st) if st.ino != ino => {
                let _ = drain_fd(fd, &mut pos, out, &mut buf);
                sys::close_quiet(fd);
                match sys::open(path.as_bytes(), sys::o::RDONLY | sys::o::CLOEXEC, 0) {
                    Ok(nfd) => {
                        fd = nfd;
                        ino = sys::fstat(fd).map(|s| s.ino).unwrap_or(st.ino);
                        pos = 0;
                        let _ = sys::inotify_add_watch(ify, path.as_bytes(), file_events);
                        continue;
                    }
                    Err(_) => {
                        // Gone again already: wait for the next one.
                        fd = sys::open(b"/dev/null", sys::o::RDONLY | sys::o::CLOEXEC, 0).unwrap_or(-1);
                        ino = 0;
                    }
                }
            }
            // Emptied (copytruncate): from the start again.
            Ok(st) if st.size < pos => {
                let _ = sys::seek_to(fd, 0);
                pos = 0;
                continue;
            }
            // Rotated away and not there yet: the old file is drained above.
            Err(sys::Errno::NOENT) => {}
            _ => {}
        }
        if deadline_ns != 0 && crate::time::now_ns() >= deadline_ns {
            return 0;
        }
        if let Ok(n) = sys::epoll_wait(ep, &mut events, 500) {
            if n > 0 {
                // What happened does not matter; the checks above look.
                while sys::read(ify, &mut buf).map_or(false, |n| n > 0) {}
            }
        }
    }
}

/// Copies what `fd` has to `out`, counting it in `pos`. False if `out` is gone.
fn drain_fd(fd: RawFd, pos: &mut u64, out: RawFd, buf: &mut [u8]) -> bool {
    loop {
        match sys::read(fd, buf) {
            Ok(0) => return true,
            Ok(n) => { *pos += n as u64; if sys::write_all(out, &buf[..n]).is_err() { return false; } }
            Err(sys::Errno::INTR) => {}
            Err(_) => return true,
        }
    }
}

fn sleep_forever() -> ! {
    loop {
        sys::clock_nanosleep(sys::CLOCK_MONOTONIC, 3_600_000_000_000);
    }
}

/// Records the current boot clock in a file: "this process is running now".
fn mark_at_bytes(path: &[u8]) {
    let mut num = [0u8; 20];
    let _ = sys::write_file(path, crate::fmt::int_bytes(&mut num, time::now_ns() as i64), 0o644);
}

const BENCH_USAGE: &[u8] = b"usage: graninit bench daemon  NAME READY_DIR [EXIT_AFTER_MS [CODE]]\n       graninit bench oneshot NAME READY_DIR [CODE]\n       graninit bench mark    NAME READY_DIR\n       graninit bench notify  NAME READY_DIR   (writes READY=1 to fd 3)\n       graninit bench id      NAME READY_DIR   (records uid and group count)\n       graninit bench term    NAME READY_DIR   (records arrival of SIGTERM)\n       graninit bench print   LINES\n       graninit bench sdnotify SOCKET MESSAGE...   (one datagram each; \\n is a newline)\n";

/// Sends each message as one sd_notify(3) datagram to the socket at
/// `args[0]` (a test helper, like `systemd-notify`), `\n` standing for a
/// newline. Fails if any datagram cannot be sent.
#[cold]
#[inline(never)]
fn bench_sdnotify(args: &[&str]) -> i32 {
    let Some((socket, messages)) = args.split_first() else {
        print(2, BENCH_USAGE);
        return 2;
    };
    let sent = (|| {
        let fd = sys::socket(sys::SOCK_DGRAM)?;
        let r = sys::SockAddrUn::new(socket.as_bytes()).and_then(|sa| sys::connect(fd, &sa)).and_then(|_| {
            for m in messages {
                sys::send(fd, m.replace("\\n", "\n").as_bytes())?;
            }
            Ok(())
        });
        sys::close_quiet(fd);
        r
    })();
    match sent {
        Ok(()) => 0,
        Err(e) => {
            print(2, format!("graninit: bench sdnotify: {socket}: {e}\n").as_bytes());
            1
        }
    }
}

/// The benchmark workload; see the module documentation.
pub fn bench(args: &[&str]) -> i32 {
    let Some(mode) = args.first().copied() else { print(2, BENCH_USAGE); return 2; };
    if mode == "sdnotify" { return bench_sdnotify(&args[1..]); }
    if mode == "print" {
        let lines: u64 = args.get(1).and_then(|s| s.parse().ok()).unwrap_or(1000);
        let mut buf = [0u8; 32];
        for i in 0..lines {
            let mut out = crate::fmt::Out::new(&mut buf);
            out.push_str("line "); out.uint(i); out.byte(b'\n');
            print(1, out.as_bytes());
        }
        return 0;
    }
    let Some((name, dir)) = args.get(1).zip(args.get(2)) else { print(2, BENCH_USAGE); return 2; };
    let mut path_buf = [0u8; 512];
    let mut pout = crate::fmt::Out::new(&mut path_buf);
    pout.push_str(dir); pout.byte(b'/'); pout.push_str(name);
    let path_len = pout.len();
    let path = &path_buf[..path_len];
    let arg = |i: usize| args.get(i).copied().unwrap_or("");
    let code = |i: usize| arg(i).parse::<i32>().unwrap_or(0);
    if mode != "id" { mark_at_bytes(path); }
    match mode {
        "mark" => 0,
        "oneshot" => code(3),
        "id" => {
            let mut groups = [0u32; 32];
            let count = sys::getgroups(&mut groups).unwrap_or(0);
            let mut text = [0u8; 64];
            let mut out = crate::fmt::Out::new(&mut text);
            out.uint(sys::geteuid() as u64); out.byte(b' '); out.uint(count as u64); out.byte(b'\n');
            let _ = sys::write_file(path, out.as_bytes(), 0o644);
            0
        }
        "notify" => { let _ = sys::write(3, b"READY=1\n"); sleep_forever() }
        "term" => {
            let mask = sys::sigbit(sys::SIGTERM);
            if sys::sigprocmask(sys::SIG_BLOCK, mask).is_err() { return 1; }
            let (Ok(fd), Ok(ep)) = (sys::signalfd(mask), sys::epoll_create()) else { return 1 };
            if sys::epoll_ctl(ep, sys::EPOLL_CTL_ADD, fd, sys::EpollEvent { events: sys::EPOLIN, data: 0 }).is_err() {
                return 1;
            }
            let (mut events, mut info) = ([sys::EpollEvent { events: 0, data: 0 }; 1], [0u8; 128]);
            loop {
                let _ = sys::epoll_wait(ep, &mut events, -1);
                if matches!(sys::read(fd, &mut info), Ok(n) if n >= 4 && i32::from_ne_bytes([info[0], info[1], info[2], info[3]]) == sys::SIGTERM) {
                    break;
                }
            }
            let mut term_buf = [0u8; 520];
            let mut tout = crate::fmt::Out::new(&mut term_buf);
            tout.push_bytes(path); tout.push_str(".term");
            let _ = sys::write_file(tout.as_bytes(), b"terminated\n", 0o644);
            0
        }
        "daemon" => {
            let after_ms: u64 = arg(3).parse().unwrap_or(0);
            if after_ms == 0 { sleep_forever(); }
            sys::clock_nanosleep(sys::CLOCK_MONOTONIC, after_ms * 1_000_000);
            code(4)
        }
        _ => { print(2, BENCH_USAGE); 2 }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `logs -f` across a rotation and a truncation: no line is lost or repeated.
    #[test]
    fn following_a_log_survives_rotation_and_truncation() {
        use std::io::Write;
        let dir = std::env::temp_dir().join(format!("graninit-follow-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let log = dir.join("x.log");
        std::fs::write(&log, "a1\na2\n").unwrap();
        let path = log.to_string_lossy().into_owned();
        let fd = sys::open(path.as_bytes(), sys::o::RDONLY, 0).unwrap();
        let ino = sys::fstat(fd).unwrap().ino;
        let _ = sys::read_fd_all(fd, 1 << 20).unwrap(); // the tail was printed already
        let [r, w] = sys::pipe2().unwrap();
        let deadline = crate::time::now_ns() + 2_500_000_000;
        let p2 = path.clone();
        let t = std::thread::spawn(move || follow_log(fd, ino, 6, &p2, w, deadline));
        let append = |name: &std::path::Path, text: &str| {
            let mut f = std::fs::OpenOptions::new().create(true).append(true).open(name).unwrap();
            f.write_all(text.as_bytes()).unwrap();
        };
        let pause = || std::thread::sleep(std::time::Duration::from_millis(150));
        pause();
        append(&log, "b1\nb2\n");
        pause();
        // Rotation as graninit does it: the file is renamed, the next write makes a new one.
        std::fs::rename(&log, dir.join("x.log.1")).unwrap();
        pause();
        append(&log, "c1\nc2\n");
        pause();
        // Written to the old file just before the rename must not be lost either.
        append(&log, "c3\n");
        pause();
        // Emptied in place.
        std::fs::write(&log, "").unwrap();
        pause();
        append(&log, "d1\n");
        assert_eq!(t.join().unwrap(), 0);
        sys::close_quiet(w);
        let got = String::from_utf8(sys::read_fd_all(r, 1 << 20).unwrap()).unwrap();
        assert_eq!(got, "b1\nb2\nc1\nc2\nc3\nd1\n");
        let _ = std::fs::remove_dir_all(&dir);
    }
}

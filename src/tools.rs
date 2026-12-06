//! Offline subcommands: `check`, `selftest`, and the `bench` workload helper.
//!
//! `bench` exists so that benchmarks can use one tiny, identical program as
//! the "service" for every init system: it records its start time and then
//! does what the scenario needs.

use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec;
use alloc::vec::Vec;

use crate::exec::{ExecSetup, Stage};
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
pub fn check() -> i32 {
    let mut errors = Vec::new();
    let cfg = crate::init::load_config(&mut errors).unwrap_or_default();
    let mut mgr = match Manager::new(cfg, time::now_ns()) {
        Ok(m) => m,
        Err(e) => {
            print(2, format!("graninit: check: cannot initialise: {e}\n").as_bytes());
            return 1;
        }
    };
    mgr.silent = true;
    let mut problems = mgr.load(false);
    problems.extend(errors);
    for u in &mgr.units {
        if u.state == State::Failed {
            continue; // already reported
        }
        for setup in u.setup.iter().chain(u.setup_stop.iter()) {
            let program = setup.program();
            if !program.contains('/') {
                // Loading already searched $PATH for it.
                problems.push(format!("{}: [{}]: program not found in PATH: {program}", u.cfg.file, u.cfg.name));
            } else if !matches!(sys::stat(program.as_bytes()), Ok(s) if s.executable()) {
                problems.push(format!("{}: [{}]: program does not exist or is not executable: {program}", u.cfg.file, u.cfg.name));
            }
        }
    }
    if problems.is_empty() {
        let boots = mgr.units.iter().filter(|u| u.cfg.boot && u.state != State::Failed).count();
        print(1, format!("OK: {} units, {} started at boot\n", mgr.units.len(), boots).as_bytes());
        0
    } else {
        for p in &problems {
            print(2, format!("graninit: check: {p}\n").as_bytes());
        }
        1
    }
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
    let mut lines: usize = 50;
    let mut follow = false;
    let mut i = 0;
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
            s if s.starts_with('-') => {
                print(2, format!("graninit: logs: unknown option '{s}'\n").as_bytes());
                return 2;
            }
            s if unit.is_none() => unit = Some(s),
            _ => {
                print(2, b"usage: graninit logs UNIT [-n LINES] [-f]\n");
                return 2;
            }
        }
        i += 1;
    }
    let Some(name) = unit else {
        print(2, b"usage: graninit logs UNIT [-n LINES] [-f]\n");
        return 2;
    };
    if !crate::config::is_valid_name(name) {
        print(2, format!("graninit: logs: invalid unit name '{name}'\n").as_bytes());
        return 1;
    }
    let path = format!("{}/{name}.log", log_dir.trim_end_matches('/'));
    // The descriptor stays open: following continues from where it ends.
    let fd = match sys::open(path.as_bytes(), sys::o::RDONLY | sys::o::CLOEXEC, 0) {
        Ok(fd) => fd,
        Err(sys::Errno::NOENT) => {
            print(2, format!("graninit: logs: no log file at {path}\n").as_bytes());
            return 1;
        }
        Err(e) => {
            print(2, format!("graninit: logs: cannot read {path}: {e}\n").as_bytes());
            return 1;
        }
    };
    let ino = sys::fstat(fd).map(|s| s.ino).unwrap_or(0);
    let data = match sys::read_fd_all(fd, 16 << 20) {
        Ok(d) => d,
        Err(e) => {
            print(2, format!("graninit: logs: cannot read {path}: {e}\n").as_bytes());
            return 1;
        }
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
            let mut start = older.len();
            let mut need = lines - have;
            if start > 0 && older[start - 1] == b'\n' {
                need += 1;
            }
            while start > 0 && need > 0 {
                start -= 1;
                if older[start] == b'\n' {
                    need -= 1;
                    if need == 0 {
                        start += 1;
                        break;
                    }
                }
            }
            let mut joined = older[start..].to_vec();
            if joined.last().map_or(false, |&b| b != b'\n') {
                joined.push(b'\n');
            }
            joined.extend_from_slice(&data);
            data = joined;
        }
    }
    // Walk backwards from the end to find the last `lines` newlines.
    let mut pos = data.len();
    if pos > 0 && data[pos - 1] == b'\n' {
        pos -= 1;
    }
    let mut seen = 0usize;
    let mut start = 0usize;
    while pos > 0 {
        pos -= 1;
        if data[pos] == b'\n' {
            seen += 1;
            if seen == lines {
                start = pos + 1;
                break;
            }
        }
    }
    print(1, &data[start..]);
    if follow {
        return follow_log(fd, ino, read_len, &path, 1, 0);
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
            Ok(n) => {
                *pos += n as u64;
                if sys::write_all(out, &buf[..n]).is_err() {
                    return false;
                }
            }
            Err(sys::Errno::INTR) => {}
            Err(_) => return true,
        }
    }
}

type Check = Result<String, String>;

fn ok<T: ToString>(what: T) -> Check {
    Ok(what.to_string())
}

const NO_SCRATCH_TEXT: &str = "FAIL  scratch         cannot create a private directory in /run or /tmp\n";
/// Kept with the rest of the command-line tool's text, out of PID 1's pages.
#[link_section = ".graninit.cold"]
static NO_SCRATCH: [u8; NO_SCRATCH_TEXT.len()] = crate::fmt::const_bytes(NO_SCRATCH_TEXT);

/// Exercises every kernel interface graninit depends on. Exit status is the
/// number of failed checks, so `graninit selftest` doubles as a smoke test
/// on an unfamiliar kernel or container.
#[cold]
#[inline(never)]
pub fn selftest() -> i32 {
    let mut failed = 0;
    let mut check = |name: &str, f: &dyn Fn() -> Check| match f() {
        Ok(detail) => print(1, format!("ok    {name:<14} {detail}\n").as_bytes()),
        Err(e) => {
            failed += 1;
            print(2, format!("FAIL  {name:<14} {e}\n").as_bytes());
        }
    };
    // Every file below goes into a directory made fresh for this run: mode
    // 0700 under a random name (mkdir fails on anything already there,
    // symlinks included), in /run, or in /tmp when /run is not writable
    // (unprivileged). The old fixed /tmp/graninit-selftest-<pid>.* names let
    // a local user plant symlinks there and have root (install.sh runs this)
    // truncate whatever they pointed at.
    let private_dir = || -> Option<String> {
        for base in ["/run", "/tmp"] {
            for _ in 0..16 {
                let mut r = [0u8; 8];
                if sys::getrandom(&mut r) != Ok(8) {
                    return None;
                }
                let dir = format!("{base}/graninit-selftest.{:016x}", u64::from_ne_bytes(r));
                match sys::mkdir(dir.as_bytes(), 0o700) {
                    Ok(()) => return Some(dir),
                    Err(sys::Errno::EXIST) => continue,
                    Err(_) => break,
                }
            }
        }
        None
    };
    let Some(tmp) = private_dir() else {
        print(2, &NO_SCRATCH);
        return 1;
    };

    check("clock", &|| {
        let boot = time::now_ns();
        let real = time::realtime_ns();
        if boot > 0 && real > 1_600_000_000_000_000_000 {
            ok(format!("boottime {} ns", boot))
        } else {
            Err(format!("boottime {boot}, realtime {real}"))
        }
    });

    check("file-io", &|| {
        let path = format!("{tmp}/io");
        // A new file only: never through a symlink, never over anything.
        let flags = sys::o::WRONLY | sys::o::CREAT | sys::o::EXCL | sys::o::NOFOLLOW;
        let fd = sys::open(path.as_bytes(), flags, 0o600).map_err(|e| format!("create: {e}"))?;
        let written = sys::write_all(fd, b"hello\n");
        sys::close_quiet(fd);
        written.map_err(|e| format!("write: {e}"))?;
        let back = sys::read_file(path.as_bytes(), 1024).map_err(|e| format!("read: {e}"))?;
        let size = sys::stat(path.as_bytes()).map_err(|e| format!("stat: {e}"))?.size;
        let _ = sys::unlink(path.as_bytes());
        if back == b"hello\n" && size == 6 {
            ok("write, read, stat, unlink")
        } else {
            Err(format!("read back {back:?}, size {size}"))
        }
    });

    check("fstat", &|| {
        let fd = sys::open(b"/", sys::o::RDONLY | sys::o::DIRECTORY, 0).map_err(|e| format!("open /: {e}"))?;
        let st = sys::fstat(fd).map_err(|e| format!("fstat: {e}"))?;
        sys::close_quiet(fd);
        if st.is_dir() {
            ok("/")
        } else {
            Err(format!("/ is not a directory: mode {:o}", st.mode))
        }
    });

    check("dirs", &|| {
        let base = format!("{tmp}/d");
        let deep = format!("{base}/a/b");
        sys::mkdirs(deep.as_bytes(), 0o755).map_err(|e| format!("mkdirs: {e}"))?;
        let names: Vec<String> = sys::read_dir(format!("{base}/a").as_bytes()).map_err(|e| format!("read_dir: {e}"))?.into_iter().map(|e| e.name).collect();
        sys::rename(format!("{base}/a/b").as_bytes(), format!("{base}/a/c").as_bytes()).map_err(|e| format!("rename: {e}"))?;
        sys::symlink(b"c", format!("{base}/a/link").as_bytes()).map_err(|e| format!("symlink: {e}"))?;
        let target = sys::read_link(format!("{base}/a/link").as_bytes()).map_err(|e| format!("readlink: {e}"))?;
        for p in [format!("{base}/a/link"), format!("{base}/a/c"), format!("{base}/a"), base.clone()] {
            let _ = sys::unlink(p.as_bytes());
            let _ = sys::rmdir(p.as_bytes());
        }
        if names == vec!["b".to_string()] && target.as_deref() == Some(b"c") {
            ok("mkdirs, read_dir, rename, symlink, readlink, rmdir")
        } else {
            Err(format!("names {names:?}, link target {target:?}"))
        }
    });

    check("pipe", &|| {
        let [r, w] = sys::pipe2().map_err(|e| format!("pipe2: {e}"))?;
        let early = sys::read(r, &mut [0u8; 8]);
        sys::write(w, b"x").map_err(|e| format!("write: {e}"))?;
        let mut buf = [0u8; 8];
        let n = sys::read(r, &mut buf).map_err(|e| format!("read: {e}"))?;
        sys::close_quiet(r);
        sys::close_quiet(w);
        match (early, n) {
            (Err(sys::Errno::AGAIN), 1) if buf[0] == b'x' => ok("non-blocking, EAGAIN when empty"),
            _ => Err(format!("empty read gave {early:?}, then {n} bytes")),
        }
    });

    check("writev", &|| {
        let [r, w] = sys::pipe2().map_err(|e| format!("pipe2: {e}"))?;
        let mut iov = [sys::IoVec { base: b"ab".as_ptr() as usize, len: 2 }, sys::IoVec { base: b"cd".as_ptr() as usize, len: 2 }];
        sys::writev_all(w, &mut iov).map_err(|e| format!("writev: {e}"))?;
        let mut buf = [0u8; 8];
        let n = sys::read(r, &mut buf).map_err(|e| format!("read: {e}"))?;
        sys::close_quiet(r);
        sys::close_quiet(w);
        if n == 4 && &buf[..4] == b"abcd" {
            ok("two iovecs joined")
        } else {
            Err(format!("read {n} bytes"))
        }
    });

    check("socketpair", &|| {
        let [left, right] = sys::socketpair(sys::SOCK_SEQPACKET).map_err(|e| format!("socketpair: {e}"))?;
        sys::send(left, b"one").map_err(|e| format!("send: {e}"))?;
        sys::send(left, b"two").map_err(|e| format!("send: {e}"))?;
        let mut buf = [0u8; 16];
        let n1 = sys::recv(right, &mut buf).map_err(|e| format!("recv: {e}"))?;
        let n2 = sys::recv(right, &mut buf).map_err(|e| format!("recv: {e}"))?;
        sys::close_quiet(left);
        sys::close_quiet(right);
        if n1 == 3 && n2 == 3 {
            ok("SOCK_SEQPACKET keeps record boundaries")
        } else {
            Err(format!("records of {n1} and {n2} bytes"))
        }
    });

    check("unix-socket", &|| {
        let path = format!("{tmp}/sock");
        let listener = sys::socket(sys::SOCK_SEQPACKET).map_err(|e| format!("socket: {e}"))?;
        let sa = sys::SockAddrUn::new(path.as_bytes()).map_err(|e| format!("address: {e}"))?;
        sys::bind(listener, &sa).map_err(|e| format!("bind: {e}"))?;
        sys::listen(listener, 4).map_err(|e| format!("listen: {e}"))?;
        let client = sys::socket(sys::SOCK_SEQPACKET).map_err(|e| format!("socket: {e}"))?;
        sys::connect(client, &sa).map_err(|e| format!("connect: {e}"))?;
        let server_side = sys::accept4(listener).map_err(|e| format!("accept4: {e}"))?;
        let uid = sys::peer_cred(server_side).map_err(|e| format!("peer_cred: {e}"))?.uid;
        sys::send(client, b"ping").map_err(|e| format!("send: {e}"))?;
        let mut buf = [0u8; 16];
        let n = sys::recv(server_side, &mut buf).map_err(|e| format!("recv: {e}"))?;
        for fd in [listener, client, server_side] {
            sys::close_quiet(fd);
        }
        let _ = sys::unlink(path.as_bytes());
        if n == 4 && uid == sys::geteuid() {
            ok("bind, listen, connect, accept4, SO_PEERCRED")
        } else {
            Err(format!("got {n} bytes, peer uid {uid}"))
        }
    });

    check("netlink-uevent", &|| {
        let fd = sys::socket_proto(sys::AF_NETLINK, sys::SOCK_RAW, sys::NETLINK_KOBJECT_UEVENT).map_err(|e| format!("socket: {e}"))?;
        let r = sys::bind_nl(fd, 0, 1);
        sys::close_quiet(fd);
        r.map_err(|e| format!("bind: {e}"))?;
        ok("AF_NETLINK NETLINK_KOBJECT_UEVENT bind")
    });

    check("xattr", &|| {
        let path = format!("{tmp}/xa");
        let fd = sys::open(path.as_bytes(), sys::o::RDWR | sys::o::CREAT | sys::o::EXCL | sys::o::NOFOLLOW, 0o600).map_err(|e| format!("open: {e}"))?;
        let res = sys::fsetxattr(fd, b"user.graninit", b"1", 0);
        sys::close_quiet(fd);
        let _ = sys::unlink(path.as_bytes());
        match res {
            Ok(()) => ok("fsetxattr"),
            Err(sys::Errno::NOTSUP) => ok("fsetxattr skipped (fs reports EOPNOTSUPP)"),
            Err(e) => Err(format!("fsetxattr: {e}")),
        }
    });

    check("mknodat", &|| {
        let path = format!("{tmp}/fifo_mknod");
        let r = sys::mknodat_dev(sys::AT_FDCWD, path.as_bytes(), sys::S_IFIFO | 0o600, 0);
        let _ = sys::unlink(path.as_bytes());
        r.map_err(|e| format!("mknodat: {e}"))?;
        ok("mknodat")
    });

    check("scm-rights", &|| {
        let [left, right] = sys::socketpair(sys::SOCK_STREAM).map_err(|e| format!("socketpair: {e}"))?;
        let [pr, pw] = sys::pipe2().map_err(|e| format!("pipe2: {e}"))?;
        let send_r = sys::sendmsg_fds(left, b"fd", &[pw]);
        sys::close_quiet(pw);
        if let Err(e) = send_r {
            sys::close_quiet(pr);
            sys::close_quiet(left);
            sys::close_quiet(right);
            return Err(format!("sendmsg: {e}"));
        }
        let mut buf = [0u8; 8];
        let mut got = [-1i32; 4];
        let recv_r = sys::recvmsg_fds(right, &mut buf, &mut got);
        sys::close_quiet(left);
        sys::close_quiet(right);
        match recv_r {
            Ok((2, 1)) if &buf[..2] == b"fd" && got[0] >= 0 => {
                let wr = sys::write(got[0], b"k");
                let mut rb = [0u8; 4];
                let rd = sys::read(pr, &mut rb);
                sys::close_quiet(got[0]);
                sys::close_quiet(pr);
                if wr == Ok(1) && rd == Ok(1) && rb[0] == b'k' {
                    ok("sendmsg/recvmsg SCM_RIGHTS")
                } else {
                    Err(format!("passed fd io failed: wr={wr:?} rd={rd:?}"))
                }
            }
            other => {
                sys::close_quiet(pr);
                Err(format!("recvmsg unexpected: {other:?}"))
            }
        }
    });

    check("epoll", &|| {
        let ep = sys::epoll_create().map_err(|e| format!("epoll_create1: {e}"))?;
        let [r, w] = sys::pipe2().map_err(|e| format!("pipe2: {e}"))?;
        sys::epoll_ctl(ep, sys::EPOLL_CTL_ADD, r, sys::EpollEvent { events: sys::EPOLIN, data: 4242 }).map_err(|e| format!("epoll_ctl: {e}"))?;
        let mut events = [sys::EpollEvent { events: 0, data: 0 }; 4];
        let idle = sys::epoll_wait(ep, &mut events, 0).map_err(|e| format!("epoll_wait: {e}"))?;
        sys::write(w, b"go").map_err(|e| format!("write: {e}"))?;
        let ready = sys::epoll_wait(ep, &mut events, 10).map_err(|e| format!("epoll_wait: {e}"))?;
        let data = { events[0].data };
        for fd in [ep, r, w] {
            sys::close_quiet(fd);
        }
        if idle == 0 && ready == 1 && data == 4242 {
            ok("level-triggered wakeup carries the registered data")
        } else {
            Err(format!("idle {idle}, ready {ready}, data {data}"))
        }
    });

    check("signalfd", &|| {
        let mask = sys::sigbit(sys::SIGCHLD);
        sys::sigprocmask(sys::SIG_BLOCK, mask).map_err(|e| format!("sigprocmask: {e}"))?;
        let fd = sys::signalfd(mask).map_err(|e| format!("signalfd4: {e}"))?;
        sys::kill(sys::getpid(), sys::SIGCHLD).map_err(|e| format!("kill: {e}"))?;
        let mut info = [0u8; 128];
        let n = sys::read(fd, &mut info).map_err(|e| format!("read: {e}"))?;
        sys::close_quiet(fd);
        let signo = i32::from_ne_bytes([info[0], info[1], info[2], info[3]]);
        if n == 128 && signo == sys::SIGCHLD {
            ok("SIGCHLD read as a descriptor event")
        } else {
            Err(format!("read {n} bytes, signo {signo}"))
        }
    });

    check("spawn", &|| {
        let null = sys::open(b"/dev/null", sys::o::RDWR, 0).map_err(|e| format!("open /dev/null: {e}"))?;
        let fds = [(null, 0), (null, 1), (null, 2)];
        let setup = ExecSetup::new(&["/bin/true".to_string()], &[]).map_err(|e| format!("setup: {e}"))?;
        let missing = ExecSetup::new(&["/nonexistent/graninit".to_string()], &[]).map_err(|e| format!("setup: {e}"))?;
        let err = missing.spawn(&fds, None, true).err();
        let pid = setup.spawn(&fds, None, true).map_err(|e| format!("spawn /bin/true: {e:?}"))?;
        let (_, status) = sys::wait_pid(pid).map_err(|e| format!("wait: {e}"))?;
        sys::close_quiet(null);
        match err {
            Some(e) if e.stage == Stage::Exec && e.errno == sys::Errno::NOENT && status == 0 => ok("clone+exec, exec error reported, reaped"),
            _ => Err(format!("missing program gave {err:?}, /bin/true status {status}")),
        }
    });

    check("spawn-output", &|| {
        let [r, w] = sys::pipe2().map_err(|e| format!("pipe2: {e}"))?;
        let null = sys::open(b"/dev/null", sys::o::RDWR, 0).map_err(|e| format!("open /dev/null: {e}"))?;
        let fds = [(null, 0), (w, 1), (w, 2)];
        let setup = ExecSetup::new(&["/bin/sh".to_string(), "-c".to_string(), "echo hi".to_string()], &[("GRANINIT_TEST".to_string(), "1".to_string())]).map_err(|e| format!("setup: {e}"))?;
        let pid = setup.spawn(&fds, None, true).map_err(|e| format!("spawn: {e:?}"))?;
        sys::close_quiet(w);
        sys::close_quiet(null);
        // The child writes asynchronously: wait for it, then read what it left.
        let (_, status) = sys::wait_pid(pid).map_err(|e| format!("wait: {e}"))?;
        let out = sys::read_fd_all(r, 4096).map_err(|e| format!("read: {e}"))?;
        sys::close_quiet(r);
        if out == b"hi\n" && status == 0 {
            ok("child writes to the pipe, parent reaps exit 0")
        } else {
            Err(format!("output {out:?}, status {status}"))
        }
    });

    check("proc-dir", &|| {
        let entries = sys::read_dir(b"/proc").map_err(|e| format!("read_dir /proc: {e}"))?;
        let numeric = entries.iter().filter(|e| e.name.bytes().all(|b| b.is_ascii_digit())).count();
        if numeric > 0 {
            ok(format!("{numeric} processes listed"))
        } else {
            Err("no numeric entries".to_string())
        }
    });

    check("statfs", &|| {
        let t = sys::fs_type(b"/proc").map_err(|e| format!("statfs /proc: {e}"))?;
        if t == sys::PROC_SUPER_MAGIC {
            ok(format!("{t:#x} == PROC_SUPER_MAGIC"))
        } else {
            Err(format!("/proc is {t:#x}"))
        }
    });

    check("timer", &|| {
        let t0 = time::now_ns();
        sys::clock_nanosleep(sys::CLOCK_MONOTONIC, 2_000_000);
        let elapsed = time::now_ns() - t0;
        if (2_000_000..20_000_000).contains(&elapsed) {
            ok(format!("slept {} ns", elapsed))
        } else {
            Err(format!("slept {elapsed} ns"))
        }
    });

    check("heap", &|| {
        let mut v: Vec<u64> = Vec::with_capacity(200_000);
        for i in 0..200_000u64 {
            v.push(i.wrapping_mul(0x9E37_79B9_7F4A_7C15));
        }
        let sum: u64 = v.iter().fold(0u64, |a, x| a ^ x.wrapping_add(1));
        let expect: u64 = (0..200_000u64).map(|i| i.wrapping_mul(0x9E37_79B9_7F4A_7C15).wrapping_add(1)).fold(0, |a, x| a ^ x);
        drop(v);
        if sum == expect {
            ok("200k allocations' worth of data intact")
        } else {
            Err(format!("{sum:#x} != {expect:#x}"))
        }
    });

    check("config", &|| {
        let doc = crate::config::parse(b"[a]\nexec = [\"/bin/true\"]\n").map_err(|e| e.to_string())?;
        let t = match &doc.entries[0].1 {
            crate::config::Value::Table(t) => t,
            _ => return Err("not a table".to_string()),
        };
        let unit = crate::config::UnitCfg::from_table("a", t.clone(), "t").map_err(|e| e.to_string())?;
        if unit.exec == vec!["/bin/true".to_string()] {
            ok("parse and validate")
        } else {
            Err(format!("{:?}", unit.exec))
        }
    });

    let _ = sys::rmdir(tmp.as_bytes());
    print(1, format!("{} checks failed\n", failed).as_bytes());
    failed
}

fn sleep_forever() -> ! {
    loop {
        sys::clock_nanosleep(sys::CLOCK_MONOTONIC, 3_600_000_000_000);
    }
}

/// Records the current boot clock in a file: "this process is running now".
fn mark_at(path: &str) {
    let mut num = [0u8; 20];
    let _ = sys::write_file(path.as_bytes(), crate::fmt::int_bytes(&mut num, time::now_ns() as i64), 0o644);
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
                let mut msg = Vec::with_capacity(m.len());
                let mut rest = m.as_bytes();
                while let Some((&b, tail)) = rest.split_first() {
                    if b == b'\\' && tail.first() == Some(&b'n') {
                        msg.push(b'\n');
                        rest = &tail[1..];
                    } else {
                        msg.push(b);
                        rest = tail;
                    }
                }
                sys::send(fd, &msg)?;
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
    let Some(mode) = args.first().copied() else {
        print(2, BENCH_USAGE);
        return 2;
    };
    if mode == "sdnotify" {
        return bench_sdnotify(&args[1..]);
    }
    if mode == "print" {
        let lines: u64 = args.get(1).and_then(|s| s.parse().ok()).unwrap_or(1000);
        let mut line = String::with_capacity(64);
        let mut num = [0u8; 20];
        for i in 0..lines {
            line.clear();
            line.push_str("line ");
            line.push_str(core::str::from_utf8(crate::fmt::int_bytes(&mut num, i as i64)).unwrap_or(""));
            line.push('\n');
            print(1, line.as_bytes());
        }
        return 0;
    }
    let Some((name, dir)) = args.get(1).zip(args.get(2)) else {
        print(2, BENCH_USAGE);
        return 2;
    };
    let path = format!("{dir}/{name}");
    let arg = |i: usize| args.get(i).copied().unwrap_or("");
    let code = |i: usize| arg(i).parse::<i32>().unwrap_or(0);
    if mode != "id" {
        mark_at(&path);
    }
    match mode {
        "mark" => 0,
        "oneshot" => code(3),
        "id" => {
            // Records the credentials the service runs with: uid and number of groups.
            let mut groups = [0u32; 32];
            let count = sys::getgroups(&mut groups).unwrap_or(0);
            let mut text = [0u8; 64];
            let mut out = crate::fmt::Out::new(&mut text);
            out.uint(sys::geteuid() as u64);
            out.byte(b' ');
            out.uint(count as u64);
            out.byte(b'\n');
            let _ = sys::write_file(path.as_bytes(), out.as_bytes(), 0o644);
            0
        }
        "notify" => {
            let _ = sys::write(3, b"READY=1\n");
            sleep_forever()
        }
        "term" => {
            // Waits for SIGTERM, records that it arrived, exits 0.
            let mask = sys::sigbit(sys::SIGTERM);
            if sys::sigprocmask(sys::SIG_BLOCK, mask).is_err() {
                return 1;
            }
            let (Ok(fd), Ok(ep)) = (sys::signalfd(mask), sys::epoll_create()) else { return 1 };
            if sys::epoll_ctl(ep, sys::EPOLL_CTL_ADD, fd, sys::EpollEvent { events: sys::EPOLIN, data: 0 }).is_err() {
                return 1;
            }
            let mut events = [sys::EpollEvent { events: 0, data: 0 }; 1];
            let mut info = [0u8; 128];
            loop {
                let _ = sys::epoll_wait(ep, &mut events, -1);
                // Only a SIGTERM actually received counts: epoll_wait also
                // returns early (EINTR), e.g. when a cgroup freeze is undone.
                if matches!(sys::read(fd, &mut info), Ok(n) if n >= 4 && i32::from_ne_bytes([info[0], info[1], info[2], info[3]]) == sys::SIGTERM) {
                    break;
                }
            }
            let _ = sys::write_file(format!("{path}.term").as_bytes(), b"terminated\n", 0o644);
            0
        }
        "daemon" => {
            let after_ms: u64 = arg(3).parse().unwrap_or(0);
            if after_ms == 0 {
                sleep_forever();
            }
            sys::clock_nanosleep(sys::CLOCK_MONOTONIC, after_ms * 1_000_000);
            code(4)
        }
        _ => {
            print(2, BENCH_USAGE);
            2
        }
    }
}

/// Converts a systemd `.service` (and optional companion `.timer`) into `.gran`.
#[cold]
#[inline(never)]
pub fn convert_systemd(args: &[&str]) -> i32 {
    if args.is_empty() || args.iter().any(|&a| a == "-h" || a == "--help") {
        print(1, b"usage: graninit convert-systemd UNIT.service [UNIT.timer]\n");
        return if args.is_empty() { 2 } else { 0 };
    }
    let svc_path = args[0];
    let svc_bytes = match sys::read_file(svc_path.as_bytes(), 1 << 20) {
        Ok(b) => b,
        Err(e) => {
            print(2, format!("graninit: convert-systemd: cannot read {svc_path}: {e}\n").as_bytes());
            return 1;
        }
    };
    let stem = svc_path
        .rsplit('/')
        .next()
        .unwrap_or(svc_path)
        .strip_suffix(".service")
        .unwrap_or(svc_path);
    let timer_bytes = match args.get(1) {
        Some(tp) => match sys::read_file(tp.as_bytes(), 1 << 20) {
            Ok(b) => Some(b),
            Err(e) => {
                print(2, format!("graninit: convert-systemd: cannot read {tp}: {e}\n").as_bytes());
                return 1;
            }
        },
        None => {
            let sibling = svc_path
                .strip_suffix(".service")
                .map(|p| format!("{p}.timer"));
            sibling.and_then(|p| sys::read_file(p.as_bytes(), 1 << 20).ok())
        }
    };
    let out = render_systemd_gran(stem, &svc_bytes, timer_bytes.as_deref());
    print(1, out.as_bytes());
    0
}

/// Converts one systemd service (and timer) to `.gran` text, keeping every
/// service dependency: unlike `graninit import`, there is no unit directory
/// to check them against.
pub fn render_systemd_gran(unit_name: &str, service: &[u8], timer: Option<&[u8]>) -> String {
    let unit = format!("{unit_name}.service");
    let text = String::from_utf8_lossy(service);
    let timer = timer.map(|t| String::from_utf8_lossy(t).into_owned());
    let mut spec = crate::import::parse_systemd(&unit, &text, timer.as_deref(), "", "/bin/sh");
    // The implicit ordering after early boot only makes sense next to the
    // units `graninit import` writes.
    spec.after.retain(|a| a != "fstab" && a != "tmpfiles");
    // `network-online` only exists where `graninit import` wrote it: depending
    // on a unit nobody defines would keep this one from ever starting, so it
    // is listed in a comment instead.
    crate::import::render(&spec, &|d| d != crate::import::NETWORK_ONLINE)
}

#[cfg(test)]
mod tests {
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

    use super::*;

    #[test]
    fn selftest_never_writes_through_a_planted_symlink() {
        // What a local user could do before: guess the PID of a root
        // `graninit selftest` and plant symlinks at its fixed /tmp names.
        // In-process, the PID is ours, so plant them for ourselves.
        let pid = sys::getpid();
        let dir = std::env::temp_dir().join(format!("graninit-m3-{pid}"));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("victim-dir")).unwrap();
        std::fs::write(dir.join("victim"), "precious\n").unwrap();
        let planted = [
            (format!("/tmp/graninit-selftest-{pid}.io"), dir.join("victim")),
            (format!("/tmp/graninit-selftest-{pid}.d"), dir.join("victim-dir")),
            (format!("/tmp/graninit-selftest-{pid}.sock"), dir.join("victim-sock")),
        ];
        for (link, target) in &planted {
            let _ = std::fs::remove_file(link);
            std::os::unix::fs::symlink(target, link).unwrap();
        }
        let before: Vec<_> = std::fs::read_dir("/tmp").unwrap().filter_map(|e| e.ok()).map(|e| e.file_name()).collect();
        selftest();
        let victim = std::fs::read_to_string(dir.join("victim")).unwrap();
        let in_dir: Vec<_> = std::fs::read_dir(dir.join("victim-dir")).unwrap().collect();
        let leftovers: Vec<_> = std::fs::read_dir("/tmp")
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name())
            .filter(|n| n.to_string_lossy().starts_with("graninit-selftest.") && !before.contains(n))
            .collect();
        for (link, _) in &planted {
            let _ = std::fs::remove_file(link);
        }
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(victim, "precious\n", "selftest wrote through the planted symlink");
        assert!(in_dir.is_empty(), "selftest created directories through the planted symlink");
        assert!(!dir.join("victim-sock").exists());
        assert!(leftovers.is_empty(), "selftest left its scratch directory behind: {leftovers:?}");
    }

    #[test]
    fn converts_systemd_service_and_timer() {
        let svc = br#"
[Unit]
Description=Docker Application Container Engine
Requires=containerd.service
After=network-online.target containerd.service

[Service]
Type=notify
ExecStart=/usr/bin/dockerd -H unix:///var/run/docker.sock
KillMode=process
Delegate=yes
LimitNOFILE=infinity
LimitNPROC=infinity
OOMScoreAdjust=-500
MemoryMax=4G
CPUQuota=200%
TasksMax=512
EnvironmentFile=-/etc/default/docker
Environment="DOCKER_OPT=--iptables=true"
Restart=always
"#;
        let gran = render_systemd_gran("docker", svc, None);
        let parsed = crate::config::parse(gran.as_bytes()).unwrap();
        let crate::config::Value::Table(tbl) = parsed.entries[0].1.clone() else { panic!() };
        let cfg = crate::config::UnitCfg::from_table("docker", tbl, "docker.gran").unwrap();
        assert_eq!(cfg.needs, vec!["containerd"]);
        // No unit directory to find `network-online` in: a comment, not an
        // `after` the loader would reject the unit for.
        assert!(cfg.after.is_empty(), "{gran}");
        assert!(gran.contains("# dependencies with no graninit unit here: network-online\n"), "{gran}");
        assert_eq!(cfg.kill_mode, crate::config::KillMode::Process);
        assert!(cfg.cgroups.delegate);
        assert_eq!(cfg.cgroups.pids_max, Some(crate::config::LimitVal::Val(512)));
        assert_eq!(cfg.env_file, vec!["-/etc/default/docker"]);

        let tmr = b"[Timer]\nOnCalendar=*-*-* 03:30:00\n";
        let job_gran = render_systemd_gran("backup", b"[Service]\nType=oneshot\nExecStart=/usr/local/bin/backup.sh\n", Some(tmr));
        let p2 = crate::config::parse(job_gran.as_bytes()).unwrap();
        let crate::config::Value::Table(t2) = p2.entries[0].1.clone() else { panic!() };
        let jcfg = crate::config::UnitCfg::from_table("backup", t2, "backup.gran").unwrap();
        assert!(jcfg.cron.is_some());
    }
}

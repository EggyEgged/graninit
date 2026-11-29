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
        if let Some(setup) = &u.setup {
            let program = setup.program();
            if program.contains('/') && !sys::exists(program.as_bytes()) {
                problems.push(format!("{}: [{}]: program does not exist: {program}", u.cfg.file, u.cfg.name));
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
    let mut unit: Option<&str> = None;
    let mut lines: usize = 50;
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
            s if s.starts_with('-') => {
                print(2, format!("graninit: logs: unknown option '{s}'\n").as_bytes());
                return 2;
            }
            s if unit.is_none() => unit = Some(s),
            _ => {
                print(2, b"usage: graninit logs UNIT [-n LINES]\n");
                return 2;
            }
        }
        i += 1;
    }
    let Some(name) = unit else {
        print(2, b"usage: graninit logs UNIT [-n LINES]\n");
        return 2;
    };
    if !crate::config::is_valid_name(name) {
        print(2, format!("graninit: logs: invalid unit name '{name}'\n").as_bytes());
        return 1;
    }
    let mut errors = Vec::new();
    let cfg = crate::init::load_config(&mut errors).unwrap_or_default();
    let path = format!("{}/{name}.log", cfg.log_dir.trim_end_matches('/'));
    let data = match sys::read_file(path.as_bytes(), 16 << 20) {
        Ok(d) => d,
        Err(sys::Errno::NOENT) => {
            print(2, format!("graninit: logs: no log file at {path}\n").as_bytes());
            return 1;
        }
        Err(e) => {
            print(2, format!("graninit: logs: cannot read {path}: {e}\n").as_bytes());
            return 1;
        }
    };
    if lines == 0 || data.is_empty() {
        print(1, &data);
        return 0;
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
    0
}

type Check = Result<String, String>;

fn ok<T: ToString>(what: T) -> Check {
    Ok(what.to_string())
}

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
    let tag = format!("graninit-selftest-{}", sys::getpid());
    let tmp = format!("/tmp/{tag}");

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
        let path = format!("{tmp}.io");
        sys::write_file(path.as_bytes(), b"hello\n", 0o644).map_err(|e| format!("write: {e}"))?;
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
        let base = format!("{tmp}.d");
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
        let path = format!("{tmp}.sock");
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

const BENCH_USAGE: &[u8] = b"usage: graninit bench daemon  NAME READY_DIR [EXIT_AFTER_MS [CODE]]\n       graninit bench oneshot NAME READY_DIR [CODE]\n       graninit bench mark    NAME READY_DIR\n       graninit bench notify  NAME READY_DIR   (writes READY=1 to fd 3)\n       graninit bench id      NAME READY_DIR   (records uid and group count)\n       graninit bench term    NAME READY_DIR   (records arrival of SIGTERM)\n       graninit bench print   LINES\n";

/// The benchmark workload; see the module documentation.
pub fn bench(args: &[&str]) -> i32 {
    let Some(mode) = args.first().copied() else {
        print(2, BENCH_USAGE);
        return 2;
    };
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
            let _ = sys::epoll_wait(ep, &mut events, -1);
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

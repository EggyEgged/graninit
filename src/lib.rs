//! graninit: a single-process init system and service supervisor for Linux.
//!
//! One process is PID 1 and supervises every service. It is written in pure
//! Rust with neither `std`, libc nor any dependency: the kernel interface is
//! `sys`, what runs in which order is `manager`/`supervise`/`shutdown`, and
//! `client` is the command-line tool that talks to it.
#![cfg_attr(not(test), no_std)]

#[cfg(not(test))]
#[macro_use]
extern crate alloc;
#[cfg(test)]
extern crate alloc;

#[cfg(all(not(test), target_os = "none"))]
#[global_allocator]
static ALLOC: heap::Alloc = heap::Alloc;

pub mod boot;
pub mod builtins;
pub mod client;
pub mod config;
pub mod ctl;
pub mod exec;
pub mod fmt;
pub mod heap;
pub mod init;
pub mod loader;
pub mod manager;
pub mod paths;
pub mod selinux;
pub mod shutdown;
pub mod supervise;
pub mod sys;
pub mod time;
pub mod tools;
pub mod unit;

pub use manager::VERSION;

/// Called from `_start` with a pointer to `argc` on the initial stack.
pub fn entry(stack: *const usize) -> ! {
    // Initial stack: argc, argv[0..argc], NULL, envp..., NULL, auxv.
    let argc = unsafe { *stack };
    // PID 1 is the init system; skip allocating argv Strings on the boot path
    // and only scan raw argv[1..] for rescue/quiet kernel flags.
    let code = if sys::getpid() == 1 {
        let t0 = time::now_ns();
        let mut cli = boot::Cmdline::default();
        for i in 1..argc.min(64) {
            let p = unsafe { *stack.add(1 + i) } as *const u8;
            if let Ok(s) = core::str::from_utf8(unsafe { c_bytes(p) }) {
                cli.merge(&boot::parse_cmdline(s));
            }
        }
        init::run(t0, cli)
    } else {
        // Fast zero-allocation dispatch for `graninit bench ...` (used by
        // benchmark daemons and test workloads): avoids touching the 64 KiB
        // heap or calling clock_gettime unnecessarily.
        if argc >= 2 && argc <= 16 {
            let a1 = unsafe { c_bytes(*stack.add(2) as *const u8) };
            if a1 == b"bench" {
                let mut args = [""; 16];
                let mut ok = true;
                let n = argc - 2;
                for i in 0..n {
                    let p = unsafe { *stack.add(3 + i) } as *const u8;
                    match core::str::from_utf8(unsafe { c_bytes(p) }) {
                        Ok(s) => args[i] = s,
                        Err(_) => {
                            ok = false;
                            break;
                        }
                    }
                }
                if ok {
                    sys::exit_group(tools::bench(&args[..n]));
                }
            }
        }
        let mut argv: alloc::vec::Vec<alloc::string::String> = alloc::vec::Vec::with_capacity(argc.min(64));
        for i in 0..argc.min(4096) {
            let p = unsafe { *stack.add(1 + i) } as *const u8;
            argv.push(alloc::string::String::from_utf8_lossy(unsafe { c_bytes(p) }).into_owned());
        }
        if argv.get(1).map(alloc::string::String::as_str) == Some("--user") {
            let mut env = alloc::vec::Vec::new();
            let mut ep = unsafe { stack.add(1 + argc + 1) };
            while unsafe { *ep } != 0 {
                let raw = unsafe { c_bytes(*ep as *const u8) };
                if let Ok(s) = core::str::from_utf8(raw) {
                    if let Some((k, v)) = s.split_once('=') {
                        env.push((alloc::string::String::from(k), alloc::string::String::from(v)));
                    }
                }
                ep = unsafe { ep.add(1) };
            }
            init::run_user(time::now_ns(), env)
        } else {
            client::run_entry(&argv)
        }
    };
    sys::exit_group(code)
}

unsafe fn c_bytes<'a>(p: *const u8) -> &'a [u8] {
    if p.is_null() {
        return b"";
    }
    let mut len = 0usize;
    while unsafe { *p.add(len) } != 0 && len < 1 << 20 {
        len += 1;
    }
    unsafe { core::slice::from_raw_parts(p, len) }
}

/// A panic in PID 1 must not take the machine down: log it and keep the
/// system running unsupervised until it can be shut down.
#[cold]
#[inline(never)]
pub fn report_panic(info: &core::panic::PanicInfo) -> ! {
    let mut buf = [0u8; 768];
    let mut out = fmt::Out::new(&mut buf);
    out.push_str("graninit: panic in pid ");
    out.int(sys::getpid() as i64);
    out.push_str(": ");
    let _ = core::fmt::Write::write_fmt(&mut out, format_args!("{info}"));
    out.push_str("\n");
    let _ = sys::write_all(2, out.as_bytes());
    let _ = sys::write_all(1, out.as_bytes());
    // Also the kernel log, where it survives even without a usable console.
    if let Ok(kmsg) = sys::open(b"/dev/kmsg", sys::o::WRONLY, 0) {
        let _ = sys::write(kmsg, out.as_bytes());
        sys::close_quiet(kmsg);
    }
    if sys::getpid() == 1 {
        limp()
    } else {
        sys::exit_group(101)
    }
}

/// Unscheduled service after a panic: no supervision, but orphans are still
/// reaped so the system stays usable.
fn limp() -> ! {
    let mask = sys::sigbit(sys::SIGCHLD);
    let mut events = [sys::EpollEvent { events: 0, data: 0 }; 4];
    if sys::sigprocmask(sys::SIG_BLOCK, mask).is_ok() {
        if let (Ok(sigfd), Ok(epfd)) = (sys::signalfd(mask), sys::epoll_create()) {
            if sys::epoll_ctl(epfd, sys::EPOLL_CTL_ADD, sigfd, sys::EpollEvent { events: sys::EPOLIN, data: 0 }).is_ok() {
                loop {
                    if sys::epoll_wait(epfd, &mut events, -1).is_err() {
                        break;
                    }
                    let mut sink = [0u8; 128];
                    let _ = sys::read(sigfd, &mut sink);
                    while let Ok((pid, _)) = sys::wait_any_nohang() {
                        if pid == 0 {
                            break;
                        }
                    }
                }
            }
        }
    }
    loop {
        sys::clock_nanosleep(sys::CLOCK_MONOTONIC, 1_000_000_000);
        while let Ok((pid, _)) = sys::wait_any_nohang() {
            if pid == 0 {
                break;
            }
        }
    }
}

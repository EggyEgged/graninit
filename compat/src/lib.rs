//! `graninit-compat`: multi-call systemd compatibility companion for `graninit`.
//!
//! Dispatches by `argv[0]` (`systemctl`, `journalctl`, `loginctl`) or `argv[1]`
//! (`import`, `logind`, `dbus-bridge`, `syslogd`, `mount-local`, `boot-sync`).

#![cfg_attr(not(test), no_std)]

#[macro_use]
extern crate alloc;

pub mod bootsync;
pub mod dbus_bridge;
pub mod dbus_wire;
pub mod import;
pub mod logind;
pub mod mount_local;
pub mod shims;
pub mod syslogd;

use alloc::string::String;
use alloc::vec::Vec;
use graninit::sys;

pub const VERSION: &str = env!("CARGO_PKG_VERSION");

const USAGE: &[u8] = b"\
graninit-compat - systemd compatibility companion for graninit

usage: graninit-compat <subcommand> [args...]
  import [--root DIR] [--user] [--refresh]  import systemd/OpenRC/runit units
  logind                                    run org.freedesktop.login1 daemon
  dbus-bridge [--user]                      run org.freedesktop.systemd1 activation bridge
  syslogd                                   run /run/systemd/journal/socket & /dev/log sink
  mount-local                               wait for /dev/disk/by-*, zram/crypttab, mount fstab
  boot-sync [--root DIR] [--uninstall]      sync bootloader entries (BLS/GRUB/clr-boot-manager/Limine)
  systemctl | journalctl | loginctl         smart dual-boot CLI wrappers
  version | help
";

pub fn entry(stack: *const usize) -> ! {
    let argc = unsafe { *stack };
    let mut argv = Vec::with_capacity(argc.min(64));
    for i in 0..argc.min(4096) {
        let p = unsafe { *stack.add(1 + i) } as *const u8;
        argv.push(String::from_utf8_lossy(unsafe { c_bytes(p) }).into_owned());
    }
    let mut envp = Vec::new();
    let mut ep = unsafe { stack.add(1 + argc + 1) };
    while unsafe { *ep } != 0 {
        let raw = unsafe { c_bytes(*ep as *const u8) };
        if let Ok(s) = core::str::from_utf8(raw) {
            if let Some((k, v)) = s.split_once('=') {
                envp.push((String::from(k), String::from(v)));
            }
        }
        ep = unsafe { ep.add(1) };
    }
    sys::exit_group(dispatch(&argv, &envp))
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

pub fn dispatch(argv: &[String], envp: &[(String, String)]) -> i32 {
    let prog = argv.first().map(|s| s.rsplit('/').next().unwrap_or(s)).unwrap_or("graninit-compat");
    match prog {
        "systemctl" | "journalctl" | "loginctl" => return shims::run(prog, argv, envp),
        _ => {}
    }
    let args: Vec<&str> = argv.iter().skip(1).map(|s| s.as_str()).collect();
    match args.first().copied() {
        Some("import") => import::run(&args[1..]),
        Some("logind") => logind::run(&args[1..], envp),
        Some("dbus-bridge") => dbus_bridge::run(&args[1..], envp),
        Some("syslogd") => syslogd::run(&args[1..], envp),
        Some("mount-local") => mount_local::run(&args[1..]),
        Some("boot-sync") => bootsync::run(&args[1..]),
        Some("systemctl") => shims::run("systemctl", &argv[1..], envp),
        Some("journalctl") => shims::run("journalctl", &argv[1..], envp),
        Some("loginctl") => shims::run("loginctl", &argv[1..], envp),
        Some("version" | "--version" | "-V") => {
            let _ = sys::write_all(1, format!("graninit-compat {VERSION}\n").as_bytes());
            0
        }
        Some("help" | "--help" | "-h") | None => {
            let _ = sys::write_all(1, USAGE);
            0
        }
        Some(other) => {
            let _ = sys::write_all(2, format!("graninit-compat: unknown subcommand '{other}'\n").as_bytes());
            2
        }
    }
}

/// Sends `READY=1\n` to `$NOTIFY_SOCKET` and/or fd 3 (when graninit uses a readiness pipe).
pub fn sd_notify_ready(envp: &[(String, String)]) {
    if let Ok(st) = sys::fstat(3) {
        if st.mode & 0o170000 == 0o010000 {
            let _ = sys::write(3, b"READY=1\n");
            sys::close_quiet(3);
        }
    }
    let Some(sock) = envp.iter().rev().find(|(k, _)| k == "NOTIFY_SOCKET").map(|(_, v)| v.as_str()) else {
        return;
    };
    if let Ok(fd) = sys::socket(sys::SOCK_DGRAM) {
        if let Ok(sa) = sys::SockAddrUn::new(sock.as_bytes()) {
            if sys::connect(fd, &sa).is_ok() {
                let _ = sys::send(fd, b"READY=1\n");
            }
        }
        sys::close_quiet(fd);
    }
}

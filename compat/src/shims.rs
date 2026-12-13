//! Smart dual-boot CLI wrappers for `systemctl`, `journalctl`, and `loginctl`.
//!
//! When PID 1 is NOT `graninit` (`/run/graninit/control` is absent), immediately
//! `execve`s the real `/usr/bin/<tool>` so `systemd` boots stay 100% native.

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;
use graninit::client;
use graninit::sys;

const CTL_PATH: &[u8] = b"/run/graninit/control";

fn graninit_running() -> bool {
    sys::stat(CTL_PATH).is_ok()
}

fn exec_real(tool: &str, argv: &[String], envp: &[(String, String)]) -> i32 {
    for dir in ["/usr/bin", "/bin", "/usr/sbin", "/sbin"] {
        let candidate = format!("{dir}/{tool}");
        if !matches!(sys::stat(candidate.as_bytes()), Ok(s) if s.executable()) {
            continue;
        }
        let mut path_c = candidate.into_bytes();
        path_c.push(0);
        let arg_bufs: Vec<Vec<u8>> = argv.iter().map(|s| [s.as_bytes(), b"\0"].concat()).collect();
        let mut ptrs: Vec<*const u8> = arg_bufs.iter().map(|b| b.as_ptr()).collect();
        ptrs.push(core::ptr::null());
        let env_bufs: Vec<Vec<u8>> = envp.iter().map(|(k, v)| format!("{k}={v}\0").into_bytes()).collect();
        let mut eptrs: Vec<*const u8> = env_bufs.iter().map(|b| b.as_ptr()).collect();
        eptrs.push(core::ptr::null());
        let _ = unsafe {
            sys::ck(sys::sc3(sys::nr::EXECVE, path_c.as_ptr() as usize, ptrs.as_ptr() as usize, eptrs.as_ptr() as usize))
        };
    }
    let _ = sys::write_all(2, format!("{tool}: real binary not found in /usr/bin\n").as_bytes());
    127
}

fn run_systemctl(args: &[&str], envp: &[(String, String)]) -> i32 {
    let mut user_mode = false;
    let mut quiet = false;
    let mut pos: Vec<&str> = Vec::new();
    for &a in args {
        match a {
            "--user" => user_mode = true,
            "-q" | "--quiet" => quiet = true,
            "--no-block" | "--no-pager" | "--now" | "--system" | "-a" | "--all" => {}
            s if s.starts_with('-') => {}
            s => pos.push(s),
        }
    }
    let ctl = if user_mode {
        let rt = envp
            .iter()
            .rev()
            .find(|(k, _)| k == "XDG_RUNTIME_DIR")
            .map(|(_, v)| v.clone())
            .unwrap_or_else(|| format!("/run/user/{}", sys::geteuid()));
        format!("{rt}/graninit/control").into_bytes()
    } else {
        CTL_PATH.to_vec()
    };

    let verb = pos.first().copied().unwrap_or("list-units");
    let units: Vec<String> = pos[1..].iter().map(|u| crate::dbus_bridge::normalize_unit(u)).collect();

    let req = match verb {
        "is-system-running" => {
            if !quiet { let _ = sys::write_all(1, b"running\n"); }
            return 0;
        }
        "status" | "list-units" => {
            if units.is_empty() { "status".into() } else { format!("status {}", units.join(" ")) }
        }
        "is-active" => {
            let q = if units.is_empty() { "status".into() } else { format!("status {}", units.join(" ")) };
            return match client::ask(&q, &ctl) {
                Ok(r) if r.starts_with("ok 0") => {
                    if !quiet { let _ = sys::write_all(1, b"active\n"); }
                    0
                }
                _ => {
                    if !quiet { let _ = sys::write_all(1, b"inactive\n"); }
                    3
                }
            };
        }
        "start" | "stop" | "restart" | "reload" => format!("{verb} {}", units.join(" ")),
        "try-restart" | "reload-or-restart" => format!("restart {}", units.join(" ")),
        "daemon-reload" => "daemon-reload".into(),
        "set-environment" => format!("set-env {}", pos[1..].join(" ")),
        "unset-environment" => format!("unset-env {}", pos[1..].join(" ")),
        "poweroff" | "reboot" | "halt" | "kexec" => verb.into(),
        "suspend" => {
            let _ = sys::write_attr(b"/sys/power/state", b"mem");
            return 0;
        }
        _ => return 0,
    };

    match client::ask(&req, &ctl) {
        Ok(reply) => {
            let header_end = reply.find('\n').unwrap_or(reply.len());
            let code: i32 = reply[..header_end].split(' ').nth(1).and_then(|c| c.parse().ok()).unwrap_or(1);
            if !quiet && reply.len() > header_end + 1 {
                let _ = sys::write_all(1, reply[header_end + 1..].as_bytes());
            }
            code
        }
        Err(e) => {
            let _ = sys::write_all(2, format!("systemctl: {e}\n").as_bytes());
            1
        }
    }
}

fn run_journalctl(args: &[&str]) -> i32 {
    let mut unit: Option<String> = None;
    let mut lines: &str = "50";
    let mut follow = false;
    let mut i = 0;
    while i < args.len() {
        match args[i] {
            "-u" | "--unit" => { i += 1; if let Some(&u) = args.get(i) { unit = Some(crate::dbus_bridge::normalize_unit(u)); } }
            "-n" | "--lines" => { i += 1; if let Some(&n) = args.get(i) { lines = n; } }
            "-f" | "--follow" => follow = true,
            _ => {}
        }
        i += 1;
    }
    let target = unit.unwrap_or_else(|| "syslog".into());
    let mut log_args: Vec<&str> = alloc::vec![&target, "-n", lines];
    if follow {
        log_args.push("-f");
    }
    graninit::tools::logs(&log_args)
}

fn run_loginctl(args: &[&str]) -> i32 {
    match args.first().copied().unwrap_or("list-sessions") {
        "list-sessions" => {
            let _ = sys::write_all(1, b"SESSION  UID  STATE\n");
            let _ = sys::read_dir_each(b"/run/systemd/sessions", |name, _| {
                if let Ok(id) = core::str::from_utf8(name) {
                    if !id.starts_with('.') {
                        let _ = sys::write_all(1, format!("{id:<8} active\n").as_bytes());
                    }
                }
                true
            });
            0
        }
        "poweroff" | "reboot" | "halt" => {
            let verb = args[0];
            let _ = client::ask(verb, CTL_PATH);
            0
        }
        _ => 0,
    }
}

pub fn run(tool: &str, argv: &[String], envp: &[(String, String)]) -> i32 {
    if !graninit_running() {
        return exec_real(tool, argv, envp);
    }
    let args: Vec<&str> = argv.iter().skip(1).map(|s| s.as_str()).collect();
    match tool {
        "systemctl" => run_systemctl(&args, envp),
        "journalctl" => run_journalctl(&args),
        "loginctl" => run_loginctl(&args),
        _ => 2,
    }
}

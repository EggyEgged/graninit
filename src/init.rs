//! PID 1: from the first instruction to the supervisor loop.

use alloc::string::{String, ToString};
use alloc::vec::Vec;

use crate::boot;
use crate::config::GlobalCfg;
use crate::exec::ExecSetup;
use crate::fmt::Out;
use crate::manager::{say, Manager, VERSION};
use crate::sys::{self, RawFd};

/// Reads `/etc/graninit/graninit.conf`; `None` (with no error) if absent.
pub fn load_config(errors: &mut Vec<String>) -> Option<GlobalCfg> {
    load_config_at(boot::CONF_PATH, errors)
}

/// [`load_config`] for a configuration file elsewhere (`graninit --user`).
pub fn load_config_at(path: &[u8], errors: &mut Vec<String>) -> Option<GlobalCfg> {
    let file = String::from_utf8_lossy(path).into_owned();
    let bytes = match sys::read_file(path, 1 << 20) {
        Ok(b) => b,
        Err(sys::Errno::NOENT) => return None,
        Err(e) => { errors.push(format!("cannot read {file}: {e}")); return None; }
    };
    let table = crate::config::parse(&bytes).map_err(|e| errors.push(format!("{file}:{e}"))).ok()?;
    GlobalCfg::from_table(table, &file).map_err(|e| errors.push(e)).ok()
}

fn protect_pid1_error(e: sys::Errno) -> (bool, String) {
    // Refused without CAP_SYS_RESOURCE: normal inside containers.
    let suppressed = matches!(e, sys::Errno::ACCES | sys::Errno::PERM);
    (suppressed, format!("cannot set PID 1's oom_score_adj to {}: {e}", boot::PID1_OOM_SCORE_ADJ))
}

/// Boots the system. `t0` is the boot clock read when the process started.
pub fn run(t0: u64, cli: boot::Cmdline) -> ! {
    let mut opts = boot::read_cmdline_opts();
    opts.merge(&cli);

    let mut errors: Vec<String> = Vec::new();
    let mut cfg = load_config(&mut errors).unwrap_or_default();
    if opts.quiet {
        cfg.quiet = true;
    }
    cfg.debug |= opts.debug;

    let _ = boot::ensure_stdio();
    boot::name_pid1();
    let mut warnings = boot::mount_pseudo(cfg.mounts, cfg.cgroup2);
    // Defer setting PID 1's oom_score_adj to -1000 until right after the
    // parallel boot pool drains when PID 1 starts at 0: default boot services
    // then inherit 0 directly without 50-way kernel oom_adj_mutex contention.
    let defer_protect = crate::exec::own_oom_score_adj() == Some(crate::exec::DEFAULT_OOM_SCORE_ADJ);
    if !defer_protect {
        if let Err(e) = boot::protect_pid1() {
            let (suppressed, detail) = protect_pid1_error(e);
            if suppressed { warnings.suppressed.push(detail); } else { warnings.warnings.push(detail); }
        }
    }

    let mut mgr = match Manager::new(cfg, t0) {
        Ok(m) => m,
        Err(e) => emergency_shell(&format!("cannot start the service manager: {e}")),
    };
    mgr.cli = opts;
    // Open the log file eagerly unless running quiet without debug (errors
    // always open it lazily on first write).
    if !mgr.cfg.quiet || mgr.cfg.debug {
        mgr.open_selflog();
        say!(mgr, info, "version {VERSION}");
    }
    for w in warnings.warnings { mgr.error(w.as_bytes()); }
    for w in warnings.suppressed { say!(mgr, debug, "{w}"); }
    for e in errors { mgr.error(e.as_bytes()); }
    mgr.load(opts.rescue);
    if let Err(e) = mgr.ctl_open() { say!(mgr, error, "cannot create the control socket: {e}"); }
    mgr.watchdog_start();
    mgr.start_boot_set_with(defer_protect);
    if defer_protect {
        if let Err(e) = boot::protect_pid1() {
            let (suppressed, detail) = protect_pid1_error(e);
            if suppressed { say!(mgr, debug, "{detail}"); } else { mgr.error(detail.as_bytes()); }
        }
    }
    if !mgr.cfg.quiet {
        if let Some(done) = mgr.boot_done {
            say!(mgr, info, "started {} units in {} us", mgr.units.iter().filter(|u| u.want).count(), (done - t0) / 1000);
        }
    }
    // From here on PID 1 runs entirely on what it allocated during boot.
    crate::heap::seal_heap();
    mgr.run()
}

/// Last resort when the manager itself cannot come up: tell the operator and
/// hand over a shell on the console rather than leaving a dead system.
#[cold]
#[inline(never)]
fn emergency_shell(reason: &str) -> ! {
    let mut buf = [0u8; 512];
    let mut out = Out::new(&mut buf);
    let _ = core::fmt::Write::write_fmt(&mut out, format_args!("graninit: {reason}; starting an emergency shell\n"));
    let _ = sys::write_all(2, out.as_bytes());
    let _ = sys::write_all(1, out.as_bytes());

    let console: RawFd = sys::open(b"/dev/console", sys::o::RDWR | sys::o::NOCTTY, 0).unwrap_or(0);
    for target in 0..3 {
        if console > 2 {
            let _ = sys::dup3(console, target);
        }
    }
    let shell = ExecSetup::new(&["/bin/sh".to_string()], &[("PS1".to_string(), "graninit emergency# ".to_string())]);
    let fds = [(0, 0), (1, 1), (2, 2)];
    if let Ok(setup) = shell {
        let _ = setup.spawn(&fds, None, false);
        loop {
            let _ = sys::wait_any_nohang();
            sys::clock_nanosleep(sys::CLOCK_MONOTONIC, 200_000_000);
        }
    }
    loop {
        sys::clock_nanosleep(sys::CLOCK_MONOTONIC, 1_000_000_000);
    }
}

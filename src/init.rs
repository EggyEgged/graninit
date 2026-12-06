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
    match sys::read_file(path, 1 << 20) {
        Ok(bytes) => match crate::config::parse(&bytes) {
            Ok(table) => match GlobalCfg::from_table(table, &file) {
                Ok(cfg) => Some(cfg),
                Err(e) => {
                    errors.push(e);
                    None
                }
            },
            Err(e) => {
                errors.push(format!("{file}:{e}"));
                None
            }
        },
        Err(sys::Errno::NOENT) => None,
        Err(e) => {
            errors.push(format!("cannot read {file}: {e}"));
            None
        }
    }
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
    if let Err(e) = crate::selinux::init_early(&opts, &mut warnings.warnings) {
        emergency_shell(&format!("{e}"));
    }
    // After mount_pseudo: without an initramfs /proc is not mounted before.
    if let Err(e) = boot::protect_pid1() {
        let detail = format!("cannot set PID 1's oom_score_adj to {}: {e}", boot::PID1_OOM_SCORE_ADJ);
        // Refused without CAP_SYS_RESOURCE: normal inside containers.
        if matches!(e, sys::Errno::ACCES | sys::Errno::PERM) {
            warnings.suppressed.push(detail);
        } else {
            warnings.warnings.push(detail);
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
    for w in warnings.warnings {
        mgr.error(w.as_bytes());
    }
    for w in warnings.suppressed {
        say!(mgr, debug, "{}", w);
    }
    for e in errors {
        mgr.error(e.as_bytes());
    }
    mgr.load(opts.rescue);
    if let Err(e) = mgr.ctl_open() {
        say!(mgr, error, "cannot create the control socket: {e}");
    }
    mgr.watchdog_start();
    mgr.start_boot_set();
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

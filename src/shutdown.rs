//! Shutting down: stop services in reverse dependency order, then everything
//! else, run shutdown hooks, unmount, and finally call `reboot(2)`.
//!
//! Every step has a deadline. Nothing can hold the machine up for longer than
//! `shutdown_timeout_ms + final_timeout_ms`.

use alloc::string::String;
use alloc::vec::Vec;

use crate::exec::ExecSetup;
use crate::heap::MmapRegion;
use crate::manager::{dbg, ms, say, Manager};
use crate::sys::{self};
use crate::time;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Phase {
    /// Services are being stopped in dependency order.
    Services,
    /// `exec_stop` commands of finished oneshots, in reverse order.
    ExecStops,
    /// Executables in `/etc/graninit/shutdown.d`, sorted.
    Hooks,
    /// SIGKILL has been sent to everything; waiting for stragglers.
    Kill,
    Final,
}

impl Phase {
    pub fn name(self) -> &'static str {
        match self {
            Phase::Services => "services",
            Phase::ExecStops => "exec-stops",
            Phase::Hooks => "hooks",
            Phase::Kill => "kill",
            Phase::Final => "final",
        }
    }
}

pub struct Shutdown {
    /// `reboot(2)` command for the end.
    pub action: usize,
    pub at: u64,
    /// When to SIGKILL services that ignored their stop signal.
    pub kill_at: u64,
    /// When to stop waiting for stragglers and finish regardless.
    pub final_at: u64,
    pub phase: Phase,
    /// Units whose `exec_stop` still has to run, in reverse start order.
    pub exec_stops: Vec<u32>,
    pub hooks: Vec<Vec<u8>>,
    /// Services that ignored TERM have already been SIGKILLed.
    pub killed_services: bool,
    /// Shutdown helper currently running, if any.
    pub wait_pid: i32,
    pub wait_deadline: u64,
    pub killed_all: bool,
}

const HOOKS_DIR: &[u8] = b"/etc/graninit/shutdown.d";

/// Filesystem types provided by the kernel; they are never unmounted.
const VIRTUAL_FS: [&[u8]; 25] = [
    b"proc", b"sysfs", b"devtmpfs", b"devpts", b"tmpfs", b"cgroup", b"cgroup2", b"mqueue", b"hugetlbfs", b"debugfs", b"tracefs",
    b"securityfs", b"pstore", b"configfs", b"efivarfs", b"autofs", b"bpf", b"fusectl", b"nsfs", b"rpc_pipefs", b"binfmt_misc",
    b"selinuxfs", b"ramfs", b"rootfs", b"systemd-1",
];

/// `PF_KTHREAD` in field 9 of `/proc/<pid>/stat`.
const PF_KTHREAD: u64 = 0x0020_0000;

/// Whether `pid` is a kernel thread. Kernel threads are listed in the root
/// pid namespace but cannot be stopped, so they must not count as stragglers.
fn is_kernel_thread(pid: i32) -> bool {
    let mut path = [0u8; 32];
    let mut len = 0;
    path[..6].copy_from_slice(b"/proc/");
    len += 6;
    let mut num = [0u8; 20];
    let digits = crate::fmt::int_bytes(&mut num, pid as i64);
    path[len..len + digits.len()].copy_from_slice(digits);
    len += digits.len();
    path[len..len + 5].copy_from_slice(b"/stat");
    len += 5;

    let Ok(stat) = sys::read_file(&path[..len], 4096) else { return false };
    // `comm` may contain spaces; fields after the last ')' are positional:
    // state ppid pgrp session tty_nr tpgid flags ...
    let Some(close) = stat.iter().rposition(|&b| b == b')') else { return false };
    let flags = stat[close + 2..].split(|&b| b == b' ').nth(6);
    flags
        .and_then(|f| core::str::from_utf8(f).ok())
        .and_then(|f| f.parse::<u64>().ok())
        .is_some_and(|f| f & PF_KTHREAD != 0)
}

fn octal_byte(digits: &[u8]) -> Option<u8> {
    if digits.len() != 3 || !digits.iter().all(|d| (b'0'..=b'7').contains(d)) {
        return None;
    }
    Some(((digits[0] - b'0') << 6) | ((digits[1] - b'0') << 3) | (digits[2] - b'0'))
}

/// Undoes the octal escapes of `/proc/mounts` (`\040` for a space, ...).
fn unescape(src: &[u8], dst: &mut [u8]) -> usize {
    let mut n = 0;
    let mut i = 0;
    while i < src.len() && n < dst.len() {
        if src[i] == b'\\' && i + 3 < src.len() {
            if let Some(v) = octal_byte(&src[i + 1..i + 4]) {
                dst[n] = v;
                n += 1;
                i += 4;
                continue;
            }
        }
        dst[n] = src[i];
        n += 1;
        i += 1;
    }
    n
}

impl Manager {
    /// Begins an orderly shutdown. `Err` if one is already in progress.
    pub fn begin_shutdown(&mut self, action: usize) -> Result<(), &'static str> {
        if self.shutdown.is_some() {
            return Err("a shutdown is already in progress");
        }
        let now = time::now_ns();
        let timeout = ms(self.cfg.shutdown_timeout_ms);

        let mut hooks = Vec::new();
        if let Ok(entries) = sys::read_dir(HOOKS_DIR) {
            let mut names: Vec<String> = entries
                .into_iter()
                .filter(|e| !e.name.starts_with('.') && !matches!(e.dtype, sys::DT_DIR))
                .map(|e| e.name)
                .collect();
            names.sort();
            // Consumed from the back, so store them in reverse name order to
            // run them in ascending order.
            for name in names.into_iter().rev() {
                let path = format!("/etc/graninit/shutdown.d/{name}");
                if matches!(sys::stat(path.as_bytes()), Ok(s) if s.executable()) {
                    hooks.push(path.into_bytes());
                }
            }
        }

        self.shutdown = Some(Shutdown {
            action,
            at: now,
            kill_at: now + timeout,
            final_at: now + timeout + ms(self.cfg.final_timeout_ms),
            phase: Phase::Services,
            exec_stops: Vec::new(),
            hooks,
            killed_services: false,
            wait_pid: 0,
            wait_deadline: 0,
            killed_all: false,
        });
        say!(self, info, "stopping services");
        dbg!(self, "shutdown: {} processes live, kill at +{} ms", self.live, ms(self.cfg.shutdown_timeout_ms) / 1_000_000);

        // No new starts; everything comes down in reverse dependency order.
        self.pending.clear();
        let order = core::mem::take(&mut self.order);
        for &idx in order.iter().rev() {
            self.request_stop(idx, false);
        }
        self.order = order;
        self.pending.clear();
        // Processes that are not services (login sessions, stray children) are
        // told to leave right away rather than after the services.
        self.signal_strays(sys::SIGTERM);
        Ok(())
    }

    /// Takes the next shutdown step. Returns `true` if anything changed, in
    /// which case the caller calls again right away: the shutdown must never
    /// sit idle waiting for a timer when the next step is already due.
    pub(crate) fn advance_shutdown(&mut self, now: u64) -> bool {
        let (mut phase, kill_at, final_at, mut wait_pid, mut wait_deadline, mut killed_all, mut killed_services) = {
            let Some(s) = self.shutdown.as_ref() else { return false };
            (s.phase, s.kill_at, s.final_at, s.wait_pid, s.wait_deadline, s.killed_all, s.killed_services)
        };
        let mut progress = false;
        let mut transition: Option<(Phase, Phase)> = None;
        let next_phase = |p: Phase| if p == Phase::ExecStops { Phase::Hooks } else { Phase::Kill };

        match phase {
            Phase::Services => {
                if now >= kill_at && !killed_services {
                    self.kill_services();
                    killed_services = true;
                    progress = true;
                }
                if self.live == 0 {
                    self.collect_exec_stops();
                    transition = Some((phase, Phase::ExecStops));
                } else if now >= final_at {
                    transition = Some((phase, Phase::Kill));
                }
            }
            Phase::ExecStops | Phase::Hooks => {
                if wait_pid != 0 {
                    if now >= wait_deadline {
                        let _ = sys::kill(wait_pid, sys::SIGKILL);
                        wait_deadline = now + ms(1000);
                        progress = true;
                    }
                } else if now >= kill_at {
                    // Out of time for the ordered steps; skip what is left.
                    transition = Some((phase, next_phase(phase)));
                } else {
                    let limit = if phase == Phase::ExecStops { ms(self.cfg.shutdown_timeout_ms) } else { ms(self.cfg.hook_timeout_ms) };
                    let argv = if phase == Phase::ExecStops { self.spawn_exec_stop() } else { self.spawn_hook() };
                    match self.spawn_waiter(argv) {
                        Some(pid) => {
                            wait_pid = pid;
                            wait_deadline = now + limit;
                        }
                        None => transition = Some((phase, next_phase(phase))),
                    }
                    progress = true;
                }
            }
            Phase::Kill => {
                if !killed_all {
                    let _ = sys::kill(-1, sys::SIGKILL);
                    killed_all = true;
                    // Already exited but not reaped: take care of it now.
                    self.reap_now();
                    progress = true;
                }
                if killed_all && (now >= final_at || !self.processes_remain()) {
                    transition = Some((phase, Phase::Final));
                }
            }
            Phase::Final => self.finalize(),
        }

        if let Some((from, to)) = transition {
            phase = to;
            progress = true;
            dbg!(self, "shutdown: phase {} -> {}", from.name(), to.name());
        }
        if let Some(s) = self.shutdown.as_mut() {
            s.phase = phase;
            s.wait_pid = wait_pid;
            s.wait_deadline = wait_deadline;
            s.killed_all = killed_all;
            s.killed_services = killed_services;
        }
        progress
    }

    fn reap_now(&mut self) {
        self.reap();
    }

    fn kill_services(&mut self) {
        for idx in 0..self.units.len() as u32 {
            if self.units[idx as usize].has_process() {
                self.signal_unit(idx, sys::SIGKILL);
            }
        }
    }

    fn collect_exec_stops(&mut self) {
        let order = core::mem::take(&mut self.order);
        // Kept in start order and consumed from the back, so the last unit
        // to start is the first to have its exec_stop run.
        let stops: Vec<u32> = order
            .iter()
            .copied()
            .filter(|&idx| {
                let u = &self.units[idx as usize];
                u.completed && u.setup_stop.is_some()
            })
            .collect();
        self.order = order;
        if let Some(s) = self.shutdown.as_mut() {
            s.exec_stops = stops;
        }
    }

    fn spawn_exec_stop(&mut self) -> Option<Vec<String>> {
        let idx = self.shutdown.as_mut()?.exec_stops.pop()?;
        self.units[idx as usize].cfg.exec_stop.clone()
    }

    fn spawn_hook(&mut self) -> Option<Vec<String>> {
        let path = self.shutdown.as_mut()?.hooks.pop()?;
        let name = String::from_utf8(path).ok()?;
        Some(vec![name])
    }

    /// Starts a shutdown helper (its output goes to the console) and returns
    /// its pid, or `None` if it could not be started.
    fn spawn_waiter(&mut self, argv: Option<Vec<String>>) -> Option<i32> {
        let argv = argv?;
        let setup = ExecSetup::new(&argv, &self.cfg.env).ok()?;
        let fds = [(self.devnull, 0), (self.console, 1), (self.console, 2)];
        match setup.spawn(&fds, None, false) {
            Ok(pid) => Some(pid),
            Err(e) => {
                say!(self, error, "cannot run shutdown helper {}: {}", argv[0], e.errno);
                None
            }
        }
    }
}

fn parse_pid_bytes(b: &[u8]) -> Option<i32> {
    if b.is_empty() || !b.iter().all(|c| c.is_ascii_digit()) {
        return None;
    }
    let mut v: i32 = 0;
    for &c in b {
        v = v.checked_mul(10)?.checked_add((c - b'0') as i32)?;
    }
    Some(v)
}

/// Signals every process that is not a service (and not in a service's
/// process group, which is stopped with the service).
fn signal_strays_inner(pids: &crate::unit::PidMap, sig: i32) {
    let _ = sys::read_dir_each(b"/proc", |name, _| {
        let Some(pid) = parse_pid_bytes(name) else { return true };
        if pid <= 1 || pids.get(pid).is_some() {
            return true;
        }
        if let Ok(pgid) = sys::getpgid(pid) {
            if pgid != pid && pids.get(pgid).is_some() {
                return true;
            }
        }
        let _ = sys::kill(pid, sig);
        true
    });
}

impl Manager {
    fn signal_strays(&mut self, sig: i32) {
        signal_strays_inner(&self.pids, sig);
    }

    /// Whether any user process other than PID 1 is still alive.
    fn processes_remain(&self) -> bool {
        let mut found = false;
        let ok = sys::read_dir_each(b"/proc", |name, _| {
            let Some(pid) = parse_pid_bytes(name) else { return true };
            if pid <= 1 || is_kernel_thread(pid) {
                return true;
            }
            found = true;
            false
        });
        if ok.is_err() {
            return true;
        }
        found
    }

    /// Unmounts everything that is not a kernel filesystem, last mounted first.
    fn unmount_all(&mut self) {
        let mut buf = core::mem::replace(&mut self.inbuf, MmapRegion::empty());
        let mut total = 0usize;
        if let Ok(fd) = sys::open(b"/proc/self/mounts", sys::o::RDONLY, 0) {
            loop {
                if total >= buf.len() {
                    break;
                }
                match sys::read(fd, &mut buf[total..]) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => total += n,
                }
            }
            sys::close_quiet(fd);
        }
        let text = &buf[..total];
        let mut point = [0u8; 1024];
        let mut end = text.len();
        loop {
            if end > 0 && text[end - 1] == b'\n' {
                end -= 1;
            }
            if end == 0 {
                break;
            }
            let start = text[..end].iter().rposition(|&b| b == b'\n').map_or(0, |p| p + 1);
            // Fields: source mountpoint type options dump pass.
            let mut fields = text[start..end].split(|&b| b == b' ');
            let target = fields.nth(1);
            let kind = fields.next();
            if let (Some(target), Some(kind)) = (target, kind) {
                if target != b"/" && !VIRTUAL_FS.contains(&kind) {
                    let n = unescape(target, &mut point);
                    if n > 0 && sys::umount2(&point[..n], 0).is_err() {
                        let _ = sys::umount2(&point[..n], sys::MNT_DETACH);
                    }
                }
            }
            if start == 0 {
                break;
            }
            end = start - 1;
        }
        self.inbuf = buf;
    }

    /// sync, unmount, read-only root, reboot(2). Never returns.
    #[cold]
    #[inline(never)]
    fn finalize(&mut self) -> ! {
        say!(self, info, "syncing disks");
        sys::sync();
        self.unmount_all();
        let _ = sys::mount(None, b"/", None, sys::MS_REMOUNT | sys::MS_RDONLY, None);
        sys::sync();
        if let Some(fd) = self.selflog.take() {
            sys::close_quiet(fd);
        }
        let action = self.shutdown.as_ref().map_or(sys::RB_POWER_OFF, |s| s.action);
        if sys::reboot(action).is_err() {
            // Not permitted in a PID namespace or container: exiting as PID 1
            // makes the kernel tear the namespace down.
            sys::exit_group(0);
        }
        loop {
            sys::clock_nanosleep(sys::CLOCK_MONOTONIC, 1_000_000_000);
        }
    }
}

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
    /// When the processes left after the ordered steps were sent SIGTERM
    /// (0: not yet), and until when they may take to exit before SIGKILL.
    pub strays_termed_until: u64,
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
    stat_field(pid, 6).is_some_and(|f| f & PF_KTHREAD != 0)
}

/// The parent of `pid` (0 if it cannot be read).
fn parent_of(pid: i32) -> i32 {
    stat_field(pid, 1).map_or(0, |p| p as i32)
}

/// Field `n` (0 = state, 1 = ppid, 6 = flags) after the command name in
/// `/proc/<pid>/stat`, if numeric.
fn stat_field(pid: i32, n: usize) -> Option<u64> {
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

    let stat = sys::read_file(&path[..len], 4096).ok()?;
    parse_stat_field(&stat, n)
}

/// `comm` may contain spaces; fields after the last ')' are positional:
/// state ppid pgrp session tty_nr tpgid flags ...
fn parse_stat_field(stat: &[u8], n: usize) -> Option<u64> {
    let close = stat.iter().rposition(|&b| b == b')')?;
    let field = stat.get(close + 2..)?.split(|&b| b == b' ').nth(n)?;
    core::str::from_utf8(field).ok()?.trim_end().parse::<u64>().ok()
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
            strays_termed_until: 0,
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
        // told to leave right away rather than after the services. Orphans
        // re-parented to PID 1 are spared until the ordered steps are done:
        // they are mostly daemons a oneshot's script forked (OpenRC and SysV
        // scripts, systemd Type=forking), which that unit's exec_stop stops
        // in reverse dependency order.
        self.signal_strays(sys::SIGTERM, true);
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
                // What is left (orphans spared above, anything an exec_stop
                // missed) gets SIGTERM and final_timeout_ms to exit first.
                let mut termed_until = self.shutdown.as_ref().map_or(0, |s| s.strays_termed_until);
                if termed_until == 0 && !killed_all {
                    self.signal_strays(sys::SIGTERM, false);
                    termed_until = now + ms(self.cfg.final_timeout_ms).max(1);
                    if let Some(s) = self.shutdown.as_mut() {
                        s.strays_termed_until = termed_until;
                    }
                    progress = true;
                }
                if !killed_all && now < termed_until && self.processes_remain() {
                    // Woken by SIGCHLD as they exit, or by the deadline.
                } else if !killed_all {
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
        let res = setup.spawn(&fds, None, false);
        if let Some(e) = setup.take_oom_error().filter(|_| crate::boot::pid1_oom_protected()) {
            say!(self, error, "shutdown helper {}: cannot reset oom_score_adj to 0: {}", argv[0], e);
        }
        match res {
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
/// With `spare_orphans`, children of PID 1 itself are left alone.
fn signal_strays_inner(pids: &crate::unit::PidMap, sig: i32, spare_orphans: bool) {
    let _ = sys::read_dir_each(b"/proc", |name, _| {
        let Some(pid) = parse_pid_bytes(name) else { return true };
        if pid <= 1 || pids.get(pid).is_some() {
            return true;
        }
        if spare_orphans && parent_of(pid) == 1 {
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
    fn signal_strays(&mut self, sig: i32, spare_orphans: bool) {
        signal_strays_inner(&self.pids, sig, spare_orphans);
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

    /// sync, unmount, read-only root, reboot(2). Never returns, and never
    /// exits the global init: that would panic the kernel ("Attempted to kill
    /// init!"). See [`reboot_or_park`] for what happens if reboot(2) fails.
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
        let console = self.console;
        // From here on, report to the console and the kernel log only: the
        // root filesystem is read-only.
        let mut note = |msg: &[u8]| final_note(console, msg);
        match reboot_or_park(action, kexec_loaded(), in_root_pid_ns(), sys::reboot, &mut note) {
            // Only a PID namespace's init gets here: exiting it ends the
            // namespace, which is the only way out once reboot(2) is refused.
            AfterReboot::Exit => sys::exit_group(0),
            AfterReboot::Park => {
                note(b"system halted; it is now safe to turn off the power");
                park()
            }
        }
    }
}

/// What PID 1 does once every reboot(2) attempt has returned.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AfterReboot {
    /// PID 1 of a PID namespace: exit, which the kernel turns into tearing
    /// the namespace down.
    Exit,
    /// The global init: exiting would panic the kernel, so stay up forever.
    Park,
}

/// The reboot(2) commands to try, in order, for `requested`. Anything can
/// fall back to halting; a kexec without a loaded kernel turns into a plain
/// reboot, as does a failed kexec.
pub(crate) fn reboot_plan(requested: usize, kexec_ready: bool) -> ([usize; 3], usize) {
    match requested {
        sys::RB_KEXEC if kexec_ready => ([sys::RB_KEXEC, sys::RB_AUTOBOOT, sys::RB_HALT_SYSTEM], 3),
        sys::RB_KEXEC => ([sys::RB_AUTOBOOT, sys::RB_HALT_SYSTEM, 0], 2),
        sys::RB_HALT_SYSTEM => ([sys::RB_HALT_SYSTEM, 0, 0], 1),
        other => ([other, sys::RB_HALT_SYSTEM, 0], 2),
    }
}

pub(crate) fn reboot_cmd_name(cmd: usize) -> &'static str {
    match cmd {
        sys::RB_AUTOBOOT => "restart",
        sys::RB_HALT_SYSTEM => "halt",
        sys::RB_POWER_OFF => "power-off",
        sys::RB_KEXEC => "kexec",
        _ => "unknown",
    }
}

/// Calls `reboot` with each command of [`reboot_plan`] until one does not
/// return. reboot(2) does not return when it works, so every return is a
/// failure: it is reported through `note` and the next command is tried.
/// Never exits by itself; the caller acts on the result, which is
/// [`AfterReboot::Park`] whenever `global_init` is set.
pub(crate) fn reboot_or_park(
    requested: usize,
    kexec_ready: bool,
    global_init: bool,
    mut reboot: impl FnMut(usize) -> sys::Res<()>,
    note: &mut impl FnMut(&[u8]),
) -> AfterReboot {
    let mut buf = [0u8; 160];
    if requested == sys::RB_KEXEC && !kexec_ready {
        note(b"kexec requested but no kernel is loaded (/sys/kernel/kexec_loaded is not 1); rebooting normally");
    }
    let (plan, n) = reboot_plan(requested, kexec_ready);
    for &cmd in &plan[..n] {
        let res = reboot(cmd);
        let mut out = crate::fmt::Out::new(&mut buf);
        out.push_str("reboot(");
        out.push_str(reboot_cmd_name(cmd));
        match res {
            Ok(()) => out.push_str(") returned without effect"),
            Err(e) => {
                let _ = core::fmt::Write::write_fmt(&mut out, format_args!(") failed: {e}"));
            }
        }
        note(out.as_bytes());
    }
    if global_init {
        AfterReboot::Park
    } else {
        AfterReboot::Exit
    }
}

const KEXEC_LOADED: &[u8] = b"/sys/kernel/kexec_loaded";

/// Whether a kernel image has been loaded for kexec (`kexec -l`), so that
/// `reboot(LINUX_REBOOT_CMD_KEXEC)` can work. Without one it fails with
/// `EINVAL`.
pub fn kexec_loaded() -> bool {
    kexec_loaded_at(KEXEC_LOADED)
}

/// [`kexec_loaded`] reading `path`; a missing or unreadable file means no.
pub(crate) fn kexec_loaded_at(path: &[u8]) -> bool {
    let mut buf = [0u8; 8];
    match sys::read_into(path, &mut buf) {
        Ok(n) => buf[..n].trim_ascii() == b"1",
        Err(_) => false,
    }
}

/// Whether this process is in the root PID namespace, so that as PID 1 it is
/// the global init, whose exit the kernel answers with a panic. If that cannot
/// be determined (no `/proc`), assume it is: never exiting is the safe side.
pub fn in_root_pid_ns() -> bool {
    match sys::stat(b"/proc/self/ns/pid") {
        Ok(st) => st.ino == sys::PROC_PID_INIT_INO,
        Err(_) => true,
    }
}

/// A line for the console and `/dev/kmsg` (the only places left to report to
/// once the root filesystem is read-only).
fn final_note(console: sys::RawFd, msg: &[u8]) {
    let mut buf = [0u8; 256];
    let mut out = crate::fmt::Out::new(&mut buf);
    out.push_str("graninit: ");
    out.push_bytes(msg);
    out.push_str("\n");
    let _ = sys::write_all(console, out.as_bytes());
    if let Ok(kmsg) = sys::open(b"/dev/kmsg", sys::o::WRONLY, 0) {
        let _ = sys::write(kmsg, out.as_bytes());
        sys::close_quiet(kmsg);
    }
}

/// Where PID 1 ends up when the machine cannot be rebooted or powered off:
/// alive, reaping whatever is left, until the power is cut.
fn park() -> ! {
    loop {
        while let Ok((pid, _)) = sys::wait_any_nohang() {
            if pid == 0 {
                break;
            }
        }
        sys::clock_nanosleep(sys::CLOCK_MONOTONIC, 1_000_000_000);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::string::ToString;

    fn scratch(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("graninit-shutdown-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir.join(name)
    }

    #[test]
    fn stat_fields_after_the_command_name() {
        let stat = b"1353 (crond (busy) x) S 1 1353 1353 0 -1 4194624 97 0 0 0\n";
        assert_eq!(parse_stat_field(stat, 1), Some(1), "ppid");
        assert_eq!(parse_stat_field(stat, 6), Some(4194624), "flags");
        assert_eq!(parse_stat_field(stat, 0), None, "state is not a number");
        assert_eq!(parse_stat_field(b"7 (x) S", 1), None);
        assert_eq!(parse_stat_field(b"garbage", 1), None);
        // This test process has a real parent.
        assert_eq!(parent_of(std::process::id() as i32), unsafe { libc_getppid() });
    }

    extern "C" {
        #[link_name = "getppid"]
        fn libc_getppid() -> i32;
    }

    #[test]
    fn kexec_needs_a_loaded_kernel() {
        let check = |content: Option<&str>| {
            let path = scratch(&format!("kexec_loaded-{}", content.map_or("missing".to_string(), |c| c.trim().to_string() + "-" + &c.len().to_string())));
            let _ = std::fs::remove_file(&path);
            if let Some(c) = content {
                std::fs::write(&path, c).unwrap();
            }
            kexec_loaded_at(path.to_str().unwrap().as_bytes())
        };
        assert!(check(Some("1\n")));
        assert!(check(Some("1")));
        assert!(!check(Some("0\n")));
        assert!(!check(Some("")));
        assert!(!check(Some("10\n")));
        assert!(!check(None), "a missing kexec_loaded must mean no kernel is loaded");
        // Whatever the host says, reading the real file must not fail loudly.
        let _ = kexec_loaded();
    }

    /// Runs `reboot_or_park` against a reboot(2) that always fails and
    /// returns what it tried and what it decided.
    fn failing_reboot(requested: usize, kexec_ready: bool, global_init: bool) -> (Vec<usize>, AfterReboot, Vec<String>) {
        let mut tried = Vec::new();
        let mut notes = Vec::new();
        let after = reboot_or_park(
            requested,
            kexec_ready,
            global_init,
            |cmd| {
                tried.push(cmd);
                Err(if cmd == sys::RB_KEXEC { sys::Errno::INVAL } else { sys::Errno::PERM })
            },
            &mut |m: &[u8]| notes.push(String::from_utf8_lossy(m).into_owned()),
        );
        (tried, after, notes)
    }

    #[test]
    fn kexec_without_a_kernel_is_never_attempted() {
        let (tried, after, notes) = failing_reboot(sys::RB_KEXEC, false, true);
        assert_eq!(tried, vec![sys::RB_AUTOBOOT, sys::RB_HALT_SYSTEM]);
        assert_eq!(after, AfterReboot::Park);
        assert!(notes[0].contains("no kernel is loaded"), "{notes:?}");
    }

    #[test]
    fn failed_kexec_falls_back_to_restart_then_halt() {
        let (tried, _, notes) = failing_reboot(sys::RB_KEXEC, true, true);
        assert_eq!(tried, vec![sys::RB_KEXEC, sys::RB_AUTOBOOT, sys::RB_HALT_SYSTEM]);
        assert!(notes[0].contains("reboot(kexec) failed: EINVAL"), "{notes:?}");
    }

    #[test]
    fn global_init_never_exits_when_reboot_fails() {
        for cmd in [sys::RB_POWER_OFF, sys::RB_AUTOBOOT, sys::RB_HALT_SYSTEM, sys::RB_KEXEC] {
            for kexec_ready in [false, true] {
                let (tried, after, _) = failing_reboot(cmd, kexec_ready, true);
                assert_eq!(after, AfterReboot::Park, "cmd {cmd:#x} kexec_ready {kexec_ready}");
                assert_eq!(*tried.last().unwrap(), sys::RB_HALT_SYSTEM, "halting is always the last resort");
            }
        }
        // PID 1 of a PID namespace exits instead: the kernel ends the namespace.
        assert_eq!(failing_reboot(sys::RB_POWER_OFF, false, false).1, AfterReboot::Exit);
    }

    #[test]
    fn detects_the_root_pid_namespace() {
        let link = std::fs::read_link("/proc/self/ns/pid").unwrap();
        let expected = link.to_str().unwrap() == format!("pid:[{}]", sys::PROC_PID_INIT_INO);
        assert_eq!(in_root_pid_ns(), expected);
    }
}

//! Shutting down: stop services in reverse dependency order, then everything
//! else, run shutdown hooks, unmount, and finally call `reboot(2)`.
//!
//! Every step has a deadline. Nothing can hold the machine up for longer than
//! `shutdown_timeout_ms + final_timeout_ms`.

use alloc::string::String;
use alloc::vec::Vec;

use crate::exec::ExecSetup;
use crate::heap::MmapBuf;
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

/// The parent of `pid` (0 if it cannot be read).
pub(crate) fn parent_of(pid: i32) -> i32 {
    stat_field(pid, 1).map_or(0, |p| p as i32)
}

/// Field `n` (0 = state, 1 = ppid, 6 = flags) after the command name in
/// `/proc/<pid>/stat`, if numeric.
#[cold]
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

    let mut buf = [0u8; 512];
    let got = sys::read_into(&path[..len], &mut buf).ok()?;
    parse_stat_field(&buf[..got], n)
}

/// `comm` may contain spaces; fields after the last ')' are positional:
/// state ppid pgrp session tty_nr tpgid flags ...
fn stat_after_comm(stat: &[u8]) -> Option<&[u8]> {
    let close = stat.iter().rposition(|&b| b == b')')?;
    stat.get(close + 2..)
}

fn parse_stat_field(stat: &[u8], n: usize) -> Option<u64> {
    let field = stat_after_comm(stat)?.split(|&b| b == b' ').nth(n)?;
    core::str::from_utf8(field).ok()?.trim_end().parse::<u64>().ok()
}

struct StatSummary {
    ppid: i32,
    pgrp: i32,
    kthread: bool,
}

fn parse_stat_summary(stat: &[u8]) -> Option<StatSummary> {
    let mut fields = stat_after_comm(stat)?.split(|&b| b == b' ');
    let _state = fields.next()?;
    let ppid = core::str::from_utf8(fields.next()?)
        .ok()?
        .trim_end()
        .parse::<i64>()
        .ok()? as i32;
    let pgrp = core::str::from_utf8(fields.next()?)
        .ok()?
        .trim_end()
        .parse::<i64>()
        .ok()? as i32;
    let flags = core::str::from_utf8(fields.nth(3)?)
        .ok()?
        .trim_end()
        .parse::<u64>()
        .ok()?;
    Some(StatSummary {
        ppid,
        pgrp,
        kthread: flags & PF_KTHREAD != 0,
    })
}

#[cold]
fn read_stat_at(proc_fd: sys::RawFd, pid_name: &[u8], buf: &mut [u8; 512]) -> sys::Res<usize> {
    let mut rel = [0u8; 32];
    if pid_name.len() + 5 > rel.len() {
        return Err(sys::Errno::NAMETOOLONG);
    }
    rel[..pid_name.len()].copy_from_slice(pid_name);
    rel[pid_name.len()..pid_name.len() + 5].copy_from_slice(b"/stat");
    sys::read_into_at(proc_fd, &rel[..pid_name.len() + 5], buf)
}

fn octal_byte(digits: &[u8]) -> Option<u8> {
    if digits.len() != 3 || !digits.iter().all(|d| (b'0'..=b'7').contains(d)) {
        return None;
    }
    Some(((digits[0] - b'0') << 6) | ((digits[1] - b'0') << 3) | (digits[2] - b'0'))
}

/// Undoes the octal escapes of `/proc/mounts` and `/proc/swaps` (`\040` for
/// a space, ...). `None` if the result does not fit in `dst`: a truncated
/// path names some other file.
fn unescape(src: &[u8], dst: &mut [u8]) -> Option<usize> {
    let mut n = 0;
    let mut i = 0;
    while i < src.len() {
        if n == dst.len() {
            return None;
        }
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
    Some(n)
}

/// The complete lines of `text` (a partial last line is dropped).
fn whole_lines(text: &[u8]) -> &[u8] {
    match text.iter().rposition(|&b| b == b'\n') {
        Some(end) => &text[..=end],
        None => &[],
    }
}

/// Calls `f` with the (unescaped) mount point of every filesystem in a
/// `/proc/self/mounts` text that has to be unmounted at shutdown, last
/// mounted first: not `/`, not a kernel filesystem.
pub(crate) fn for_each_unmount_target(text: &[u8], mut f: impl FnMut(&[u8])) {
    let mut point = [0u8; sys::PATH_MAX];
    for line in whole_lines(text).split(|&b| b == b'\n').rev() {
        // Fields: source mountpoint type options dump pass.
        let mut fields = line.split(|&b| b == b' ');
        let (Some(target), Some(kind)) = (fields.nth(1), fields.next()) else { continue };
        if target == b"/" || VIRTUAL_FS.contains(&kind) {
            continue;
        }
        if let Some(n) = unescape(target, &mut point).filter(|&n| n > 0) {
            f(&point[..n]);
        }
    }
}

/// Calls `f` with every active swap area in a `/proc/swaps` text, last
/// activated first.
pub(crate) fn for_each_swap(text: &[u8], mut f: impl FnMut(&[u8])) {
    let mut path = [0u8; sys::PATH_MAX];
    // The first line is the column header ("Filename Type Size ...").
    let body = whole_lines(text);
    let body = body.iter().position(|&b| b == b'\n').map_or(&[][..], |h| &body[h + 1..]);
    for line in body.split(|&b| b == b'\n').rev() {
        let Some(name) = line.split(|b| b.is_ascii_whitespace()).find(|w| !w.is_empty()) else { continue };
        if let Some(n) = unescape(name, &mut path).filter(|&n| n > 0) {
            f(&path[..n]);
        }
    }
}

/// What the last step of a shutdown does to the machine. [`teardown`] runs
/// the steps; the trait lets tests check their order.
pub(crate) trait Teardown {
    /// Closes every descriptor PID 1 holds open for writing on a disk
    /// filesystem (log files, output pipes): any one of them makes the
    /// kernel refuse to remount its filesystem read-only (EBUSY).
    fn release_writers(&mut self);
    fn sync(&mut self);
    fn swapoff(&mut self, path: &[u8]) -> sys::Res<()>;
    fn umount(&mut self, target: &[u8], flags: i32) -> sys::Res<()>;
    fn remount_ro(&mut self, target: &[u8]) -> sys::Res<()>;
    fn note(&mut self, msg: &[u8]);
}

/// Leaves every filesystem clean: closes PID 1's own writers, turns swap
/// off (an active swap file is held open read-write), unmounts in reverse
/// mount order (a busy filesystem is at least remounted read-only before it
/// is detached) and finally remounts `/` read-only. Returns how that last
/// remount went.
#[cold]
pub(crate) fn teardown(ops: &mut impl Teardown, swaps: &[u8], mounts: &[u8]) -> sys::Res<()> {
    ops.release_writers();
    ops.sync();
    for_each_swap(swaps, |path| {
        if let Err(e) = ops.swapoff(path) {
            let mut buf = [0u8; 320];
            let mut out = crate::fmt::Out::new(&mut buf);
            let _ = core::fmt::Write::write_fmt(&mut out, format_args!("swapoff {}: {e}", crate::fmt::Bytes(path)));
            ops.note(out.as_bytes());
        }
    });
    for_each_unmount_target(mounts, |target| {
        if let Err(e) = ops.umount(target, 0) {
            // Still in use: at least nothing more gets written to it.
            if e == sys::Errno::BUSY {
                let _ = ops.remount_ro(target);
            }
            let _ = ops.umount(target, sys::MNT_DETACH);
        }
    });
    ops.sync();
    let root = ops.remount_ro(b"/");
    ops.sync();
    root
}

const PROC_STACK_CAP: usize = 4096;

enum ProcBuf {
    Stack([u8; PROC_STACK_CAP], usize),
    Mmap(MmapBuf, usize),
}

impl ProcBuf {
    fn as_bytes(&self) -> &[u8] {
        match self {
            ProcBuf::Stack(b, n) => &b[..*n],
            ProcBuf::Mmap(b, n) => &b[..*n],
        }
    }
}

/// The kernel files [`teardown`] works from, read in full however long they
/// are (hosts with containers have thousands of mounts). Uses a small stack
/// buffer for typical systems to avoid `mmap`/`munmap` on shutdown, falling
/// back to an anonymous mapping when larger.
#[cold]
fn read_proc_file(path: &[u8]) -> Option<ProcBuf> {
    let fd = sys::open(path, sys::o::RDONLY, 0).ok()?;
    let mut stack = [0u8; PROC_STACK_CAP];
    let got = match sys::read_into_fd(fd, &mut stack) {
        Ok(n) => n,
        Err(_) => {
            sys::close_quiet(fd);
            return None;
        }
    };
    if got < PROC_STACK_CAP {
        sys::close_quiet(fd);
        return Some(ProcBuf::Stack(stack, got));
    }
    let mut cap = 64 << 10;
    let mut buf = match MmapBuf::new(cap) {
        Ok(b) => b,
        Err(_) => {
            sys::close_quiet(fd);
            return None;
        }
    };
    buf[..got].copy_from_slice(&stack);
    let rest = match sys::read_into_fd(fd, &mut buf[got..]) {
        Ok(n) => n,
        Err(_) => {
            sys::close_quiet(fd);
            return None;
        }
    };
    sys::close_quiet(fd);
    let mut total = got + rest;
    if total < cap {
        return Some(ProcBuf::Mmap(buf, total));
    }
    drop(buf);
    loop {
        cap *= 4;
        let mut buf = MmapBuf::new(cap).ok()?;
        let fd = sys::open(path, sys::o::RDONLY, 0).ok()?;
        total = match sys::read_into_fd(fd, &mut buf) {
            Ok(n) => n,
            Err(_) => {
                sys::close_quiet(fd);
                return None;
            }
        };
        sys::close_quiet(fd);
        // Filled up: there may be more. Read it again into a bigger buffer.
        if total < cap || cap >= 64 << 20 {
            return Some(ProcBuf::Mmap(buf, total));
        }
    }
}

fn proc_text(file: &Option<ProcBuf>) -> &[u8] {
    file.as_ref().map_or(&[], ProcBuf::as_bytes)
}

struct LiveTeardown<'a> {
    mgr: &'a mut Manager,
}

impl Teardown for LiveTeardown<'_> {
    fn release_writers(&mut self) {
        self.mgr.release_writers();
    }
    fn sync(&mut self) {
        sys::sync();
    }
    fn swapoff(&mut self, path: &[u8]) -> sys::Res<()> {
        sys::swapoff(path)
    }
    fn umount(&mut self, target: &[u8], flags: i32) -> sys::Res<()> {
        sys::umount2(target, flags)
    }
    fn remount_ro(&mut self, target: &[u8]) -> sys::Res<()> {
        sys::mount(None, target, None, sys::MS_REMOUNT | sys::MS_RDONLY, None)
    }
    fn note(&mut self, msg: &[u8]) {
        final_note(self.mgr.console, msg);
    }
}

impl Manager {
    /// Begins an orderly shutdown. `Err` if one is already in progress.
    #[cold]
    #[inline(never)]
    pub fn begin_shutdown(&mut self, action: usize) -> Result<(), &'static str> {
        if self.shutdown.is_some() {
            return Err("a shutdown is already in progress");
        }
        let now = time::now_ns();
        let timeout = ms(self.cfg.shutdown_timeout_ms);

        let mut hooks = Vec::new();
        // (A user session has no system shutdown hooks.)
        let entries = if self.rt.user { Err(sys::Errno::NOENT) } else { sys::read_dir(HOOKS_DIR) };
        if let Ok(entries) = entries {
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
        if !self.rt.user {
            self.signal_strays(sys::SIGTERM, true);
        }
        Ok(())
    }

    /// Takes the next shutdown step. Returns `true` if anything changed, in
    /// which case the caller calls again right away: the shutdown must never
    /// sit idle waiting for a timer when the next step is already due.
    #[cold]
    #[inline(never)]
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
                if wait_pid != 0 && now >= final_at {
                    // A helper that SIGKILL does not end is stuck in the kernel
                    // (a hung NFS umount, a dying disk). It must not hold the
                    // machine up past the shutdown's hard deadline: leave it
                    // behind, as the kill step leaves any such process.
                    say!(self, error, "shutdown helper {wait_pid} stuck, skipped");
                    wait_pid = 0;
                    transition = Some((phase, Phase::Kill));
                    progress = true;
                } else if wait_pid != 0 {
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
            Phase::Kill if self.rt.user => {
                // A user session: only this supervisor's own children (what
                // it adopted as a subreaper) are told to go; nothing else of
                // the user's is ever signalled.
                let mut termed_until = self.shutdown.as_ref().map_or(0, |s| s.strays_termed_until);
                if termed_until == 0 && !killed_all {
                    self.signal_children(sys::SIGTERM);
                    termed_until = now + ms(self.cfg.final_timeout_ms).max(1);
                    if let Some(s) = self.shutdown.as_mut() {
                        s.strays_termed_until = termed_until;
                    }
                    progress = true;
                } else if !killed_all && now < termed_until {
                    if !self.children_remain() {
                        transition = Some((phase, Phase::Final));
                        progress = true;
                    }
                } else if !killed_all {
                    self.signal_children(sys::SIGKILL);
                    killed_all = true;
                    self.reap_now();
                    progress = true;
                    if now >= final_at || !self.children_remain() {
                        transition = Some((phase, Phase::Final));
                    }
                } else if now >= final_at || !self.children_remain() {
                    transition = Some((phase, Phase::Final));
                }
            }
            Phase::Kill => {
                // What is left (orphans spared above, anything an exec_stop
                // missed) gets SIGTERM and final_timeout_ms to exit first.
                let mut termed_until = self.shutdown.as_ref().map_or(0, |s| s.strays_termed_until);
                if termed_until == 0 && !killed_all {
                    if !self.signal_strays(sys::SIGTERM, false) {
                        transition = Some((phase, Phase::Final));
                        progress = true;
                    } else {
                        termed_until = now + ms(self.cfg.final_timeout_ms).max(1);
                        if let Some(s) = self.shutdown.as_mut() {
                            s.strays_termed_until = termed_until;
                        }
                        progress = true;
                    }
                } else if !killed_all && now < termed_until {
                    if !self.processes_remain() {
                        transition = Some((phase, Phase::Final));
                        progress = true;
                    }
                } else if !killed_all {
                    let _ = sys::kill(-1, sys::SIGKILL);
                    killed_all = true;
                    // Already exited but not reaped: take care of it now.
                    self.reap_now();
                    progress = true;
                    if now >= final_at || !self.processes_remain() {
                        transition = Some((phase, Phase::Final));
                    }
                } else if now >= final_at || !self.processes_remain() {
                    transition = Some((phase, Phase::Final));
                }
            }
            Phase::Final if self.rt.user => self.finalize_user(),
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

    #[cold]
    fn reap_now(&mut self) {
        self.reap();
    }

    #[cold]
    fn kill_services(&mut self) {
        for idx in 0..self.units.len() as u32 {
            if self.units[idx as usize].has_process() {
                self.signal_unit(idx, sys::SIGKILL);
            }
        }
    }

    #[cold]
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

    #[cold]
    fn spawn_exec_stop(&mut self) -> Option<Vec<String>> {
        let idx = self.shutdown.as_mut()?.exec_stops.pop()?;
        self.units[idx as usize].cfg.exec_stop.clone()
    }

    #[cold]
    fn spawn_hook(&mut self) -> Option<Vec<String>> {
        let path = self.shutdown.as_mut()?.hooks.pop()?;
        let name = String::from_utf8(path).ok()?;
        Some(vec![name])
    }

    /// Starts a shutdown helper (its output goes to the console) and returns
    /// its pid, or `None` if it could not be started.
    #[cold]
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

pub(crate) fn parse_pid_bytes(b: &[u8]) -> Option<i32> {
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
/// Returns `true` if any user process other than PID 1 was observed (or `/proc`
/// could not be opened, so the caller waits safely).
#[cold]
fn signal_strays_inner(pids: &crate::unit::PidMap, sig: i32, spare_orphans: bool) -> bool {
    let Ok(proc_fd) = sys::open(b"/proc", sys::o::RDONLY | sys::o::DIRECTORY, 0) else {
        return true;
    };
    let mut any_user = false;
    let mut stat_buf = [0u8; 512];
    let ok = sys::read_dir_each_fd(proc_fd, |name, _| {
        let Some(pid) = parse_pid_bytes(name) else { return true };
        if pid <= 1 {
            return true;
        }
        if pids.get(pid).is_some() {
            any_user = true;
            return true;
        }
        match read_stat_at(proc_fd, name, &mut stat_buf) {
            Ok(n) => {
                if let Some(st) = parse_stat_summary(&stat_buf[..n]) {
                    if st.kthread {
                        return true;
                    }
                    any_user = true;
                    if spare_orphans && st.ppid == 1 {
                        return true;
                    }
                    if st.pgrp != pid && pids.get(st.pgrp).is_some() {
                        return true;
                    }
                } else {
                    any_user = true;
                    if let Ok(pgid) = sys::getpgid(pid) {
                        if pgid != pid && pids.get(pgid).is_some() {
                            return true;
                        }
                    }
                }
            }
            Err(sys::Errno::NOENT) => return true,
            Err(_) => {
                any_user = true;
                if spare_orphans && parent_of(pid) == 1 {
                    return true;
                }
                if let Ok(pgid) = sys::getpgid(pid) {
                    if pgid != pid && pids.get(pgid).is_some() {
                        return true;
                    }
                }
            }
        }
        let _ = sys::kill(pid, sig);
        true
    });
    sys::close_quiet(proc_fd);
    any_user || ok.is_err()
}

impl Manager {
    #[cold]
    fn signal_strays(&mut self, sig: i32, spare_orphans: bool) -> bool {
        signal_strays_inner(&self.pids, sig, spare_orphans)
    }

    /// Whether any user process other than PID 1 is still alive.
    #[cold]
    fn processes_remain(&self) -> bool {
        let Ok(proc_fd) = sys::open(b"/proc", sys::o::RDONLY | sys::o::DIRECTORY, 0) else {
            return true;
        };
        let mut found = false;
        let mut stat_buf = [0u8; 512];
        let ok = sys::read_dir_each_fd(proc_fd, |name, _| {
            let Some(pid) = parse_pid_bytes(name) else { return true };
            if pid <= 1 {
                return true;
            }
            match read_stat_at(proc_fd, name, &mut stat_buf) {
                Ok(n) if parse_stat_summary(&stat_buf[..n]).is_some_and(|st| st.kthread) => true,
                Err(sys::Errno::NOENT) => true,
                _ => {
                    found = true;
                    false
                }
            }
        });
        sys::close_quiet(proc_fd);
        if ok.is_err() {
            return true;
        }
        found
    }

    /// Closes everything PID 1 has open for writing on a disk filesystem:
    /// every unit's log file and output pipe, and graninit.log. Nothing is
    /// reopened afterwards (see `open_selflog`).
    #[cold]
    pub(crate) fn release_writers(&mut self) {
        for idx in 0..self.units.len() as u32 {
            // A last line without its newline is written before the file goes.
            if self.units[idx as usize].partial_len > 0 {
                self.log_output(idx, b"\n");
            }
            if let Some(log) = self.units[idx as usize].log.take() {
                sys::close_quiet(log.fd);
            }
            // A FIFO held open for writing would keep the root file system busy.
            self.close_socks(idx);
            self.close_output(idx);
        }
        if let Some(fd) = self.selflog.take() {
            sys::close_quiet(fd);
        }
    }

    /// sync, swapoff, unmount, read-only root, reboot(2). Never returns, and
    /// never exits the global init: that would panic the kernel ("Attempted
    /// to kill init!"). See [`reboot_or_park`] for what happens if reboot(2)
    /// fails.
    #[cold]
    #[inline(never)]
    fn finalize(&mut self) -> ! {
        // The last line graninit.log gets: it is closed next.
        say!(self, info, "syncing disks");
        // The hardware watchdog stops counting: what follows can take a while.
        self.watchdog_disarm();
        let swaps = read_proc_file(b"/proc/swaps");
        let mounts = read_proc_file(b"/proc/self/mounts");
        let root = teardown(&mut LiveTeardown { mgr: self }, proc_text(&swaps), proc_text(&mounts));
        drop((swaps, mounts));
        let action = self.shutdown.as_ref().map_or(sys::RB_POWER_OFF, |s| s.action);
        let console = self.console;
        // From here on, report to the console and the kernel log only: the
        // root filesystem is read-only.
        let mut note = |msg: &[u8]| final_note(console, msg);
        match root {
            Ok(()) if !self.cfg.quiet => note(b"/ remounted read-only"),
            Ok(()) => {}
            // A container or a chroot: "/" is not this init's to remount.
            Err(sys::Errno::PERM | sys::Errno::INVAL | sys::Errno::ACCES) => {}
            Err(e) => {
                let mut buf = [0u8; 96];
                let mut out = crate::fmt::Out::new(&mut buf);
                let _ = core::fmt::Write::write_fmt(&mut out, format_args!("cannot remount / read-only: {e}"));
                note(out.as_bytes());
            }
        }
        match reboot_or_park(action, action == sys::RB_KEXEC && kexec_loaded(), in_root_pid_ns(), sys::reboot, &mut note) {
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
#[cold]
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
#[cold]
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
#[cold]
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

    /// Records what [`teardown`] does, and fails `umount` for chosen targets.
    #[derive(Default)]
    struct Recorder {
        log: Vec<String>,
        busy: Vec<&'static str>,
    }

    impl Teardown for Recorder {
        fn release_writers(&mut self) {
            self.log.push("release".into());
        }
        fn sync(&mut self) {
            self.log.push("sync".into());
        }
        fn swapoff(&mut self, path: &[u8]) -> sys::Res<()> {
            self.log.push(format!("swapoff {}", String::from_utf8_lossy(path)));
            Ok(())
        }
        fn umount(&mut self, target: &[u8], flags: i32) -> sys::Res<()> {
            let t = String::from_utf8_lossy(target).into_owned();
            self.log.push(format!("umount {t}{}", if flags == sys::MNT_DETACH { " detach" } else { "" }));
            if flags == 0 && self.busy.contains(&t.as_str()) { Err(sys::Errno::BUSY) } else { Ok(()) }
        }
        fn remount_ro(&mut self, target: &[u8]) -> sys::Res<()> {
            self.log.push(format!("ro {}", String::from_utf8_lossy(target)));
            Ok(())
        }
        fn note(&mut self, msg: &[u8]) {
            self.log.push(format!("note {}", String::from_utf8_lossy(msg)));
        }
    }

    const SWAPS: &str = "Filename\t\t\t\tType\t\tSize\t\tUsed\t\tPriority\n\
        /dev/vda2                               partition\t1048572\t\t0\t\t-2\n\
        /var/swap\\040file                       file\t\t524284\t\t0\t\t-3\n";

    #[test]
    fn teardown_releases_writers_and_swap_before_anything_goes_read_only() {
        let mounts = "/dev/vda1 / ext4 rw 0 0\nproc /proc proc rw 0 0\n/dev/vda3 /var ext4 rw 0 0\n\
                      tmpfs /run tmpfs rw 0 0\n/dev/vdb1 /var/lib/data xfs rw 0 0\n";
        let mut r = Recorder { busy: vec!["/var"], ..Default::default() };
        assert_eq!(teardown(&mut r, SWAPS.as_bytes(), mounts.as_bytes()), Ok(()));
        assert_eq!(
            r.log,
            [
                // PID 1's own log files and pipes first: while any is open
                // for writing, no remount read-only can succeed.
                "release",
                "sync",
                // An active swap file is held open read-write too.
                "swapoff /var/swap file",
                "swapoff /dev/vda2",
                // Last mounted first, kernel filesystems and / left alone.
                "umount /var/lib/data",
                "umount /var",
                // Busy: at least read-only before it is detached.
                "ro /var",
                "umount /var detach",
                "sync",
                "ro /",
                "sync",
            ]
        );
    }

    #[test]
    fn mount_tables_larger_than_64_kib_are_walked_in_full() {
        // ~150 KiB: the old fixed 64 KiB buffer dropped the newest (deepest)
        // mounts, which must be the first to go.
        let mut text = String::from("/dev/vda1 / ext4 rw 0 0\n");
        for i in 0..3000 {
            text.push_str(&format!("/dev/loop{i} /srv/vol{i}/deep\\040dir ext4 rw,relatime 0 0\n"));
            text.push_str(&format!("shm /srv/vol{i}/shm tmpfs rw 0 0\n"));
        }
        assert!(text.len() > 128 << 10);
        let mut seen = Vec::new();
        for_each_unmount_target(text.as_bytes(), |t| seen.push(String::from_utf8(t.to_vec()).unwrap()));
        assert_eq!(seen.len(), 3000);
        assert_eq!(seen[0], "/srv/vol2999/deep dir");
        assert_eq!(seen[2999], "/srv/vol0/deep dir");
        // A cut-off last line is never taken for a mount point.
        let mut cut = Vec::new();
        for_each_unmount_target(b"/dev/a /mnt/a ext4 rw 0 0\n/dev/b /mnt/bb ext4 r", |t| cut.push(t.to_vec()));
        assert_eq!(cut, [b"/mnt/a".to_vec()]);
        // Nor is a path too long to unescape whole.
        let long = format!("/dev/x /{} ext4 rw 0 0\n", "a".repeat(sys::PATH_MAX + 10));
        for_each_unmount_target(long.as_bytes(), |_| panic!("truncated mount point"));
    }

    #[test]
    fn swaps_are_read_from_proc_swaps() {
        let mut seen = Vec::new();
        for_each_swap(SWAPS.as_bytes(), |p| seen.push(String::from_utf8(p.to_vec()).unwrap()));
        assert_eq!(seen, ["/var/swap file", "/dev/vda2"]);
        for_each_swap(b"Filename Type Size Used Priority\n", |_| panic!("header taken for a swap area"));
        for_each_swap(b"", |_| panic!("nothing to turn off"));
    }

    #[test]
    fn proc_files_are_read_whole_however_long() {
        let path = scratch("big-mounts");
        let body: String = (0..12_000).map(|i| format!("/dev/x{i} /mnt/{i} ext4 rw 0 0\n")).collect();
        assert!(body.len() > 256 << 10);
        std::fs::write(&path, &body).unwrap();
        let file = read_proc_file(path.to_str().unwrap().as_bytes());
        assert_eq!(proc_text(&file), body.as_bytes());
        // Exact boundary and just-above-boundary sizes across the stack/mmap transition.
        for size in [
            0,
            17,
            PROC_STACK_CAP - 1,
            PROC_STACK_CAP,
            PROC_STACK_CAP + 1,
            64 << 10,
            (64 << 10) + 1,
        ] {
            let p = scratch(&format!("proc-{size}"));
            let data = vec![b'a'; size];
            std::fs::write(&p, &data).unwrap();
            let got = read_proc_file(p.to_str().unwrap().as_bytes());
            assert_eq!(proc_text(&got), data.as_slice(), "size {size}");
        }
        assert!(read_proc_file(b"/nonexistent/graninit").is_none());
        // The real thing (short, but read through the same loop).
        let mounts = read_proc_file(b"/proc/self/mounts");
        assert!(proc_text(&mounts).ends_with(b"\n"));
    }

    #[test]
    fn a_stuck_shutdown_helper_cannot_hold_the_machine_past_final_at() {
        // A helper in uninterruptible sleep survives every SIGKILL and is
        // never reaped: here a pid that does not exist plays it (kill() is
        // harmless, and nothing will ever reap it).
        let mut cfg = crate::config::GlobalCfg::default();
        cfg.quiet = true;
        let mut m = Manager::new(cfg, 0).unwrap();
        m.silent = true;
        let stuck = i32::MAX;
        m.shutdown = Some(Shutdown {
            action: sys::RB_POWER_OFF,
            at: 0,
            kill_at: 1_000,
            final_at: 2_000,
            phase: Phase::ExecStops,
            exec_stops: Vec::new(),
            hooks: Vec::new(),
            killed_services: true,
            wait_pid: stuck,
            wait_deadline: 100,
            killed_all: false,
            strays_termed_until: 0,
        });
        // Past its own deadline but before final_at: SIGKILL again, keep waiting.
        assert!(m.advance_shutdown(1_500));
        let s = m.shutdown.as_ref().unwrap();
        assert_eq!((s.phase, s.wait_pid), (Phase::ExecStops, stuck));
        // At final_at the helper is left behind and the shutdown moves on.
        // (Only one step: the kill step would signal every process we can see.)
        assert!(m.advance_shutdown(2_000));
        let s = m.shutdown.as_ref().unwrap();
        assert_eq!((s.phase, s.wait_pid), (Phase::Kill, 0), "shutdown still waiting for a helper that will never exit");
        for fd in [m.sigfd, m.epfd, m.devnull] {
            sys::close_quiet(fd);
        }
    }

    #[test]
    fn release_writers_closes_every_log_and_pipe_and_nothing_reopens_them() {
        let dir = scratch("release");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut cfg = crate::config::GlobalCfg::default();
        cfg.log_dir = dir.join("log").to_str().unwrap().to_string();
        cfg.quiet = true;
        let mut m = Manager::new(cfg, 0).unwrap();
        let mut fds = Vec::new();
        for i in 0..3 {
            let mut u = crate::unit::Unit::new(crate::config::UnitCfg::new(&format!("u{i}"), "t"));
            let fd = sys::open(dir.join(format!("u{i}.log")).to_str().unwrap().as_bytes(), sys::o::WRONLY | sys::o::CREAT, 0o600).unwrap();
            u.log = Some(crate::unit::LogSink { fd, written: 0 });
            fds.push(fd);
            m.units.push(u);
        }
        let [r, w] = sys::pipe_for_output().unwrap();
        m.fd_register(r, crate::manager::FD_OUTPUT, 1, sys::EPOLIN).unwrap();
        m.units[1].out_fd = Some(r);
        fds.push(r);
        m.open_selflog();
        let selflog = m.selflog.expect("graninit.log opened");
        fds.push(selflog);

        m.shutdown = Some(Shutdown {
            action: sys::RB_POWER_OFF,
            at: 0,
            kill_at: 0,
            final_at: 0,
            phase: Phase::Final,
            exec_stops: Vec::new(),
            hooks: Vec::new(),
            killed_services: true,
            wait_pid: 0,
            wait_deadline: 0,
            killed_all: true,
            strays_termed_until: 0,
        });
        let was: Vec<(i32, sys::Stat)> = fds.iter().map(|&fd| (fd, sys::fstat(fd).unwrap())).collect();
        m.release_writers();
        for (fd, st) in &was {
            assert!(!sys::still_open(*fd, st), "fd {fd} still open");
        }
        assert!(m.units.iter().all(|u| u.log.is_none() && u.out_fd.is_none()));
        assert!(m.selflog.is_none());
        // An error reported after this point (as reboot failures are) must
        // not quietly reopen graninit.log for writing.
        m.error(b"late message");
        assert!(m.selflog.is_none(), "graninit.log was reopened during the final step");
        sys::close_quiet(w);
        sys::close_quiet(m.sigfd);
        sys::close_quiet(m.epfd);
        sys::close_quiet(m.devnull);
    }

    #[test]
    fn stat_fields_after_the_command_name() {
        let stat = b"1353 (crond (busy) x) S 1 1353 1353 0 -1 4194624 97 0 0 0\n";
        assert_eq!(parse_stat_field(stat, 1), Some(1), "ppid");
        assert_eq!(parse_stat_field(stat, 6), Some(4194624), "flags");
        assert_eq!(parse_stat_field(stat, 0), None, "state is not a number");
        assert_eq!(parse_stat_field(b"7 (x) S", 1), None);
        assert_eq!(parse_stat_field(b"garbage", 1), None);
        let sum = parse_stat_summary(stat).unwrap();
        assert_eq!((sum.ppid, sum.pgrp, sum.kthread), (1, 1353, false));
        let kthread_stat = b"12 (kworker/0:1H) I 2 0 0 0 -1 69238880 0 0 0 0\n";
        let ksum = parse_stat_summary(kthread_stat).unwrap();
        assert_eq!((ksum.ppid, ksum.pgrp, ksum.kthread), (2, 0, true));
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

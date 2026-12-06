//! Per-service runtime state.

use alloc::boxed::Box;
use alloc::vec::Vec;

use crate::config::{Kind, UnitCfg};
use crate::exec::{ExecSetup, SpawnError};
use crate::fmt::Out;
use crate::sys::{self, RawFd};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum State {
    /// Not running and not wanted.
    Dead,
    /// Wanted, but waiting for `needs`/`after` dependencies or a backoff timer.
    Waiting,
    /// Process running, not yet considered up (oneshot in progress or
    /// `ready = "notify"` without notification yet).
    Starting,
    /// Up: daemon running, oneshot finished, or builtin applied.
    Active,
    /// Stop signal sent, waiting for the process to exit.
    Stopping,
    /// Waiting on a `cron` or `every` periodic schedule.
    Scheduled,
    /// Start failed (exec error, non-zero oneshot, failed dependency).
    Failed,
    /// Not running; PID 1 holds its sockets and starts it when something
    /// connects (`sockets` with `on_demand`).
    Listening,
}

impl State {
    /// Name shown by `graninitctl status`.
    pub fn name(self, kind: Kind) -> &'static str {
        match self {
            State::Dead => "stopped",
            State::Waiting => "waiting",
            State::Starting => "starting",
            State::Active if kind == Kind::Daemon => "running",
            State::Active if kind == Kind::Target => "active",
            State::Active => "done",
            State::Stopping => "stopping",
            State::Scheduled => "scheduled",
            State::Failed => "failed",
            State::Listening => "listening",
        }
    }

    /// Satisfies a dependent's `needs`.
    pub fn is_up(self) -> bool {
        self == State::Active
    }

    /// Its start job is over, as far as `after` ordering is concerned.
    pub fn is_settled(self) -> bool {
        matches!(self, State::Active | State::Dead | State::Stopping | State::Scheduled | State::Failed | State::Listening)
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Timer {
    /// Restart the service when its backoff delay has passed.
    Restart,
    /// The service ignored the stop signal: send SIGKILL.
    Kill,
    /// `ready = "notify"` service never reported: treat it as up anyway.
    Ready,
    /// `ready = "forking"` launcher exited cleanly; polling for `PIDFile`.
    ForkPoll,
    /// Periodic interval trigger (`CLOCK_BOOTTIME` deadline).
    Scheduled,
    /// Wall-clock cron trigger (`CLOCK_REALTIME` UTC deadline).
    Cron,
    /// The service has not sent `WATCHDOG=1` in time.
    Watchdog,
    /// A socket-activated unit that keeps ending at once: its sockets are
    /// watched again (the backoff is over).
    Relisten,
}

/// How a unit last ended or why it is not up. Structured rather than a
/// string so that reporting it never allocates after boot.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Last {
    None,
    Code(i32),
    Signal(i32),
    /// The unit's tty device could not be opened.
    Tty(sys::Errno),
    /// The process could not be started.
    Spawn(SpawnError),
    /// A `needs` dependency (index) is failed.
    Dependency(u32),
    /// The unit is part of a dependency cycle.
    Cycle,
    /// Its configuration could not be turned into a process (reported at boot).
    Invalid,
    /// The unit is masked and cannot be started.
    Masked,
    /// A `condition_*` did not hold: skipped, not failed.
    ConditionSkipped,
    /// Its sockets could not be bound.
    Socket(sys::Errno),
    /// It stopped sending `WATCHDOG=1` and was restarted.
    Watchdog,
    Builtin(sys::Errno),
}

impl Last {
    /// One line such as `exit 0`, `signal 15` or `dependency 'net' failed`.
    pub fn write(&self, unit: &Unit, units: &[Unit], out: &mut Out) {
        match self {
            Last::None => out.push_str("-"),
            Last::Code(c) => {
                out.push_str("exit ");
                out.int(*c as i64);
            }
            Last::Signal(s) => {
                out.push_str("signal ");
                out.int(*s as i64);
            }
            Last::Tty(e) => {
                out.push_str("cannot open ");
                out.push_bytes(unit.tty_path.as_deref().unwrap_or(b"?"));
                out.push_str(": ");
                out.push_str(e.name());
            }
            Last::Spawn(e) => write_spawn_error(e, unit, out),
            Last::Dependency(d) => {
                out.push_str("dependency '");
                if let Some(dep) = units.get(*d as usize) {
                    out.push_str(&dep.cfg.name);
                }
                out.push_str("' failed");
            }
            Last::Cycle => out.push_str("dependency cycle"),
            Last::Invalid => out.push_str("invalid configuration"),
            Last::Masked => out.push_str("masked"),
            Last::ConditionSkipped => out.push_str("skipped: condition not met"),
            Last::Watchdog => out.push_str("watchdog timeout"),
            Last::Socket(e) => {
                out.push_str("cannot listen: ");
                out.push_str(e.name());
            }
            Last::Builtin(e) => {
                out.push_str("builtin failed: ");
                out.push_str(e.name());
            }
        }
    }
}

/// Describes a failed spawn in terms of the unit it happened for.
pub fn write_spawn_error(e: &SpawnError, unit: &Unit, out: &mut Out) {
    use crate::exec::Stage;
    let mut setup = unit.setup.as_ref();
    if setup.is_none() {
        if let Some(s) = unit.setup_stop.as_ref() {
            setup = Some(s);
        }
    }
    match e.stage {
        Stage::Exec => {
            out.push_str("cannot execute ");
            if let Some(s) = setup {
                out.push_bytes(s.program_bytes());
            }
        }
        Stage::Chdir => {
            out.push_str("cannot change directory to ");
            if let Some(dir) = setup.and_then(|s| s.chdir.as_ref()) {
                out.push_bytes(dir);
            }
        }
        Stage::SetGroups | Stage::SetGid | Stage::SetUid => {
            out.push_str("cannot run as ");
            out.push_str(unit.cfg.user.as_deref().unwrap_or("?"));
        }
        Stage::Cgroup => out.push_str("cannot attach cgroup"),
        Stage::Sandbox => out.push_str("cannot set up its sandbox"),
        Stage::Clone => out.push_str("cannot fork"),
        Stage::Timeout => out.push_str("stuck before execve, killed"),
        Stage::Internal => out.push_str("internal spawn error"),
    }
    out.push_str(": ");
    out.push_str(e.errno.name());
}

/// Open per-service log file.
pub struct LogSink {
    pub fd: RawFd,
    pub written: u64,
}

/// Readiness channels of a `ready = "notify"` service: the read end of a pipe
/// handed to the service as fd 3 (s6-style: any byte means ready), and a
/// bound socket for `NOTIFY_SOCKET` (sd_notify: a `READY=1` line means ready).
pub struct Notify {
    /// Read end of the pipe the service has as fd 3, or -1 once the service
    /// closed it (end-of-file) and PID 1 did too.
    pub pair: RawFd,
    /// Socket bound to `NOTIFY_SOCKET`, or -1 if it could not be bound.
    pub bound: RawFd,
}

/// Which helper command of a unit is running, if any (`exec_pre`,
/// `exec_post`, `exec_reload`), by index.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Hook {
    None,
    Pre(u8),
    Post(u8),
    Reload,
}

/// The helper commands of a unit that has any (`Unit::hooks`): ready to
/// spawn, with whether a failure of each is ignored (`-` before the program).
#[derive(Default)]
pub struct Hooks {
    pub pre: Vec<(ExecSetup, bool)>,
    pub post: Vec<(ExecSetup, bool)>,
    pub reload: Option<ExecSetup>,
}

pub struct Unit {
    pub cfg: UnitCfg,
    pub needs: Vec<u32>,
    pub after: Vec<u32>,
    /// Pulled in when this unit starts (see `UnitExtra::wants`).
    pub wants: Vec<u32>,
    /// Units bound to this one: they stop when it stops or fails.
    pub bound_by: Vec<u32>,
    /// Units that cannot run together with this one (symmetric).
    pub conflicts: Vec<u32>,
    /// Units that `needs` this one or are ordered `after` it.
    pub dependents: Vec<u32>,
    pub setup: Option<ExecSetup>,
    pub setup_stop: Option<ExecSetup>,
    pub hooks: Option<Box<Hooks>>,
    /// Listening descriptors PID 1 holds for the unit (`sockets`), in the
    /// order they are passed (fd 3 first).
    pub socks: Vec<RawFd>,
    /// The helper command running now, and its pid (0: none).
    pub hook: Hook,
    pub hook_pid: i32,
    /// When the helper command in progress is killed (`CLOCK_BOOTTIME` ns; 0: no limit).
    pub hook_deadline: u64,
    /// Device path of `cfg.tty`, or `None`.
    pub tty_path: Option<Vec<u8>>,
    pub notify_path: Option<Vec<u8>>,
    pub log_path: Option<Vec<u8>>,
    pub state: State,
    pub want: bool,
    pub pid: i32,
    /// Validated `MAINPID=<n>` hint sent over `NOTIFY_SOCKET` before a `forking`
    /// launcher exits (0 if none).
    pub main_pid_hint: i32,
    /// Deadline (`CLOCK_BOOTTIME` ns) when polling for a `forking` daemon's
    /// `PIDFile` after its launcher exited cleanly.
    pub fork_deadline: u64,
    pub started_at: u64,
    /// CLOCK_BOOTTIME when the unit reached `Active` (for `graninit analyze`).
    pub ready_at: u64,
    pub restarts: u32,
    /// Consecutive quick exits; drives the restart backoff.
    pub burst: u32,
    pub timer: Option<(Timer, u64)>,
    pub out_fd: Option<RawFd>,
    pub notify: Option<Notify>,
    pub log: Option<LogSink>,
    /// The log file could not be opened (reported once).
    pub log_warned: bool,
    /// Slot index into `Manager::partial_slab` (`u32::MAX` if not logged).
    pub partial_slot: u32,
    /// Bytes currently held in this unit's partial-line slot.
    pub partial_len: u16,
    pub last: Last,
    pub restart_after_stop: bool,
    /// A oneshot or builtin ran to completion and its `exec_stop` is owed.
    pub completed: bool,
    /// Unit has its own cgroup directory `/sys/fs/cgroup/graninit.slice/<name>`.
    pub has_cgroup: bool,
    /// Stopping, `kill_mode = "group"`: the main process has exited but
    /// members of its process group (this pgid) have not. The stop is over
    /// when they are gone, or at the kill deadline, when they are SIGKILLed.
    pub stop_pgid: i32,
}

impl Unit {
    pub fn new(cfg: UnitCfg) -> Unit {
        Unit {
            cfg,
            needs: Vec::new(),
            after: Vec::new(),
            wants: Vec::new(),
            bound_by: Vec::new(),
            conflicts: Vec::new(),
            dependents: Vec::new(),
            setup: None,
            setup_stop: None,
            hooks: None,
            socks: Vec::new(),
            hook: Hook::None,
            hook_pid: 0,
            hook_deadline: 0,
            tty_path: None,
            notify_path: None,
            log_path: None,
            state: State::Dead,
            want: false,
            pid: 0,
            main_pid_hint: 0,
            fork_deadline: 0,
            started_at: 0,
            ready_at: 0,
            restarts: 0,
            burst: 0,
            timer: None,
            out_fd: None,
            notify: None,
            log: None,
            log_warned: false,
            partial_slot: u32::MAX,
            partial_len: 0,
            last: Last::None,
            restart_after_stop: false,
            completed: false,
            has_cgroup: false,
            stop_pgid: 0,
        }
    }

    pub fn has_process(&self) -> bool {
        self.pid != 0
    }

    #[inline]
    pub fn is_scheduled(&self) -> bool {
        self.cfg.cron.is_some() || self.cfg.every_ns.is_some()
    }
}

/// pid → unit index for live service processes, open addressing with linear
/// probing and backward-shift deletion (no tombstones).
#[derive(Debug)]
pub struct PidMap {
    keys: Vec<i32>,
    vals: Vec<u32>,
    mask: usize,
    used: usize,
}

impl PidMap {
    pub fn with_capacity(min: usize) -> PidMap {
        let cap = (min * 2).max(16).next_power_of_two();
        PidMap { keys: alloc::vec![0; cap], vals: alloc::vec![0; cap], mask: cap - 1, used: 0 }
    }

    fn home(&self, pid: i32) -> usize {
        // Multiplicative hashing spreads small consecutive pids well.
        (pid as u64).wrapping_mul(0x9E37_79B9).wrapping_shr(24) as usize & self.mask
    }

    pub fn get(&self, pid: i32) -> Option<u32> {
        let mut i = self.home(pid);
        loop {
            match self.keys[i] {
                0 => return None,
                k if k == pid => return Some(self.vals[i]),
                _ => i = (i + 1) & self.mask,
            }
        }
    }

    pub fn insert(&mut self, pid: i32, unit: u32) {
        if (self.used + 1) * 2 > self.keys.len() {
            self.grow();
        }
        let mut i = self.home(pid);
        while self.keys[i] != 0 && self.keys[i] != pid {
            i = (i + 1) & self.mask;
        }
        if self.keys[i] == 0 {
            self.used += 1;
        }
        self.keys[i] = pid;
        self.vals[i] = unit;
    }

    pub fn remove(&mut self, pid: i32) -> Option<u32> {
        let mut i = self.find(pid)?;
        let val = self.vals[i];
        // Move later entries of the probe cluster into the gap when their
        // home slot is not between the gap and their current slot.
        let mut j = i;
        loop {
            j = (j + 1) & self.mask;
            if self.keys[j] == 0 {
                break;
            }
            let home = self.home(self.keys[j]);
            let blocks = if j > i { home > i && home <= j } else { home > i || home <= j };
            if !blocks {
                self.keys[i] = self.keys[j];
                self.vals[i] = self.vals[j];
                i = j;
            }
        }
        self.keys[i] = 0;
        self.used -= 1;
        Some(val)
    }

    fn find(&self, pid: i32) -> Option<usize> {
        let mut i = self.home(pid);
        loop {
            match self.keys[i] {
                0 => return None,
                k if k == pid => return Some(i),
                _ => i = (i + 1) & self.mask,
            }
        }
    }

    fn grow(&mut self) {
        let cap = self.keys.len() * 2;
        let old = core::mem::replace(self, PidMap { keys: alloc::vec![0; cap], vals: alloc::vec![0; cap], mask: cap - 1, used: 0 });
        for (k, v) in old.keys.iter().zip(old.vals.iter()) {
            if *k != 0 {
                self.insert(*k, *v);
            }
        }
    }

    pub fn len(&self) -> usize {
        self.used
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    #[test]
    fn matches_hash_map_under_random_traffic() {
        let mut rng = 0x1234_5678_9abc_def0u64;
        let mut next = move || {
            rng ^= rng << 13;
            rng ^= rng >> 7;
            rng ^= rng << 17;
            rng
        };
        let mut m = PidMap::with_capacity(2);
        let mut reference: HashMap<i32, u32> = HashMap::new();
        for step in 0..60_000 {
            let pid = 1 + (next() % 300) as i32;
            match next() % 3 {
                0 | 1 => {
                    let v = (next() % 1000) as u32;
                    m.insert(pid, v);
                    reference.insert(pid, v);
                }
                _ => {
                    assert_eq!(m.remove(pid), reference.remove(&pid), "step {step}");
                }
            }
            if step % 500 == 0 {
                for p in 0..320 {
                    assert_eq!(m.get(p), reference.get(&p).copied(), "step {step} pid {p}");
                }
                assert_eq!(m.len(), reference.len());
            }
        }
    }
}

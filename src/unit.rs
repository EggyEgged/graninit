//! Per-service runtime state.

use alloc::boxed::Box;
use alloc::vec::Vec;

use crate::config::{Kind, UnitCfg};
use crate::exec::{ExecSetup, SpawnError};
use crate::fmt::Out;
use crate::sys::{self, RawFd};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum State {
    Dead,
    Waiting,
    Starting,
    Active,
    Stopping,
    Scheduled,
    Failed,
    Listening,
}

impl State {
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

    /// Its start job is over, as far as `after` ordering is concerned.
    pub fn is_settled(self) -> bool {
        matches!(self, State::Active | State::Dead | State::Stopping | State::Scheduled | State::Failed | State::Listening)
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Timer {
    Restart,
    Kill,
    Ready,
    Scheduled,
    Cron,
    Watchdog,
    Relisten,
}

/// How a unit last ended or why it is not up (Copy so reporting never allocates).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Last {
    None,
    Code(i32),
    Signal(i32),
    Tty(sys::Errno),
    Spawn(SpawnError),
    Dependency(u32),
    Cycle,
    Invalid,
    Masked,
    ConditionSkipped,
    Socket(sys::Errno),
    Watchdog,
    Builtin(sys::Errno),
}

impl Last {
    pub fn write(&self, unit: &Unit, units: &[Unit], out: &mut Out) {
        match self {
            Last::None => out.push_str("-"),
            Last::Code(c) => { out.push_str("exit "); out.int(*c as i64); }
            Last::Signal(s) => { out.push_str("signal "); out.int(*s as i64); }
            Last::Tty(e) => {
                out.push_str("cannot open ");
                out.push_bytes(unit.tty_path.as_deref().unwrap_or(b"?"));
                out.push_str(": ");
                out.push_str(e.name());
            }
            Last::Spawn(e) => write_spawn_error(e, unit, out),
            Last::Dependency(d) => {
                out.push_str("dependency '");
                if let Some(dep) = units.get(*d as usize) { out.push_str(&dep.cfg.name); }
                out.push_str("' failed");
            }
            Last::Cycle => out.push_str("dependency cycle"),
            Last::Invalid => out.push_str("invalid configuration"),
            Last::Masked => out.push_str("masked"),
            Last::ConditionSkipped => out.push_str("skipped: condition not met"),
            Last::Watchdog => out.push_str("watchdog timeout"),
            Last::Socket(e) => { out.push_str("cannot listen: "); out.push_str(e.name()); }
            Last::Builtin(e) => { out.push_str("builtin failed: "); out.push_str(e.name()); }
        }
    }
}

pub fn write_spawn_error(e: &SpawnError, unit: &Unit, out: &mut Out) {
    use crate::exec::Stage;
    let setup = unit.setup.as_ref().or(unit.setup_stop.as_ref());
    match e.stage {
        Stage::Exec => {
            out.push_str("cannot execute ");
            if let Some(s) = setup { out.push_bytes(s.program_bytes()); }
        }
        Stage::Chdir => {
            out.push_str("cannot change directory to ");
            if let Some(dir) = setup.and_then(|s| s.chdir.as_ref()) { out.push_bytes(dir); }
        }
        Stage::SetGroups | Stage::SetGid | Stage::SetUid => {
            out.push_str("cannot run as ");
            out.push_str(unit.cfg.user.as_deref().unwrap_or("?"));
        }
        Stage::Clone => out.push_str("cannot fork"),
        Stage::Timeout => out.push_str("stuck before execve, killed"),
        Stage::Internal => out.push_str("internal spawn error"),
    }
    out.push_str(": ");
    out.push_str(e.errno.name());
}

pub struct LogSink {
    pub fd: RawFd,
    pub written: u64,
}

/// Readiness channels of a `ready = "notify"` service (fd 3 pipe and `NOTIFY_SOCKET`).
pub struct Notify {
    pub pair: RawFd,
    pub bound: RawFd,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Hook {
    None,
    Pre(u8),
    Post(u8),
    Reload,
}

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
    pub wants: Vec<u32>,
    pub bound_by: Vec<u32>,
    pub conflicts: Vec<u32>,
    pub dependents: Vec<u32>,
    pub setup: Option<ExecSetup>,
    pub setup_stop: Option<ExecSetup>,
    pub hooks: Option<Box<Hooks>>,
    pub socks: Vec<RawFd>,
    pub hook: Hook,
    pub hook_pid: i32,
    pub hook_deadline: u64,
    pub tty_path: Option<Vec<u8>>,
    pub notify_path: Option<Vec<u8>>,
    pub state: State,
    pub want: bool,
    pub pid: i32,
    pub started_at: u64,
    pub ready_at: u64,
    pub restarts: u32,
    pub burst: u32,
    pub timer: Option<(Timer, u64)>,
    pub out_fd: Option<RawFd>,
    pub notify: Option<Notify>,
    pub log: Option<LogSink>,
    pub log_warned: bool,
    pub partial_slot: u32,
    pub partial_len: u16,
    pub last: Last,
    pub restart_after_stop: bool,
    pub completed: bool,
    pub stop_pgid: i32,
}

impl Unit {
    pub fn new(cfg: UnitCfg) -> Unit {
        Unit {
            cfg,
            needs: Vec::new(), after: Vec::new(), wants: Vec::new(),
            bound_by: Vec::new(), conflicts: Vec::new(), dependents: Vec::new(),
            setup: None, setup_stop: None, hooks: None, socks: Vec::new(),
            hook: Hook::None, hook_pid: 0, hook_deadline: 0,
            tty_path: None, notify_path: None,
            state: State::Dead, want: false, pid: 0,
            started_at: 0, ready_at: 0, restarts: 0, burst: 0,
            timer: None, out_fd: None, notify: None, log: None, log_warned: false,
            partial_slot: u32::MAX, partial_len: 0,
            last: Last::None, restart_after_stop: false, completed: false, stop_pgid: 0,
        }
    }

    pub fn has_process(&self) -> bool { self.pid != 0 }

    #[inline]
    pub fn is_scheduled(&self) -> bool {
        self.cfg.cron.is_some() || self.cfg.every_ns.is_some()
    }
}

/// pid -> unit index, open addressing with linear probing and backward-shift deletion.
#[derive(Debug)]
pub struct PidMap {
    entries: Vec<(i32, u32)>,
    mask: usize,
    used: usize,
}

impl PidMap {
    pub fn with_capacity(min: usize) -> PidMap {
        let cap = (min * 2).max(16).next_power_of_two();
        PidMap { entries: alloc::vec![(0, 0); cap], mask: cap - 1, used: 0 }
    }

    fn home(&self, pid: i32) -> usize {
        (pid as u64).wrapping_mul(0x9E37_79B9).wrapping_shr(24) as usize & self.mask
    }

    pub fn get(&self, pid: i32) -> Option<u32> {
        self.find(pid).map(|i| self.entries[i].1)
    }

    pub fn insert(&mut self, pid: i32, unit: u32) {
        if (self.used + 1) * 2 > self.entries.len() {
            self.grow();
        }
        let mut i = self.home(pid);
        while self.entries[i].0 != 0 && self.entries[i].0 != pid {
            i = (i + 1) & self.mask;
        }
        if self.entries[i].0 == 0 {
            self.used += 1;
        }
        self.entries[i] = (pid, unit);
    }

    pub fn remove(&mut self, pid: i32) -> Option<u32> {
        let mut i = self.find(pid)?;
        let val = self.entries[i].1;
        let mut j = i;
        loop {
            j = (j + 1) & self.mask;
            let k = self.entries[j].0;
            if k == 0 {
                break;
            }
            let home = self.home(k);
            let blocks = if j > i { home > i && home <= j } else { home > i || home <= j };
            if !blocks {
                self.entries[i] = self.entries[j];
                i = j;
            }
        }
        self.entries[i].0 = 0;
        self.used -= 1;
        Some(val)
    }

    fn find(&self, pid: i32) -> Option<usize> {
        let mut i = self.home(pid);
        loop {
            match self.entries[i].0 {
                0 => return None,
                k if k == pid => return Some(i),
                _ => i = (i + 1) & self.mask,
            }
        }
    }

    fn grow(&mut self) {
        let cap = self.entries.len() * 2;
        let old = core::mem::replace(
            self,
            PidMap { entries: alloc::vec![(0, 0); cap], mask: cap - 1, used: 0 },
        );
        for (k, v) in old.entries {
            if k != 0 {
                self.insert(k, v);
            }
        }
    }

    pub fn len(&self) -> usize { self.used }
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
                _ => assert_eq!(m.remove(pid), reference.remove(&pid), "step {step}"),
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

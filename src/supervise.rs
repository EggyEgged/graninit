//! The event loop: how exits, output, readiness notifications and timers
//! reach the state machine.

use crate::config::{CtrlAltDel, KillMode, Kind, Output, Ready, Restart};
use crate::fmt::Out;
use crate::heap::{MmapBuf, MmapRegion};
use crate::manager::{
    dbg,
    say,
    ms,
    Manager,
    PARTIAL_CAP,
    FD_CONN,
    FD_FREE,
    FD_LISTENER,
    FD_NOTIFY,
    FD_SOCKET_ACT,
    FD_OUTPUT,
    FD_SIGNAL,
};
use crate::sys::{self, RawFd};
use crate::time;
use crate::exec::SpawnError;
use crate::unit::{Hook, Last, LogSink, State, Timer};

/// Most work one readable descriptor gets per event-loop tick (see
/// `drain_output`): 4 x 64 KiB of service output, 16 notify datagrams.
const OUTPUT_READS_PER_TICK: u32 = 4;
const NOTIFY_READS_PER_TICK: u32 = 16;

/// Formats a raw wait status as `exit 0`, `signal 15` or `stopped`.
struct StatusText(i32);

impl core::fmt::Display for StatusText {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        let signal = self.0 & 0x7f;
        if signal == 0 {
            write!(f, "exit {}", self.0 >> 8)
        } else if self.0 & 0xff == 0x7f {
            f.write_str("stopped")
        } else {
            write!(f, "signal {signal}")
        }
    }
}

impl Manager {
    /// Runs until the machine goes down. Nothing here returns.
    pub fn run(&mut self) -> ! {
        loop {
            let timeout = self.timer_timeout_ms();
            let n = match sys::epoll_wait(self.epfd, &mut self.events, timeout) {
                Ok(n) => n,
                // Cannot normally happen (signals are blocked); never spin.
                Err(_) => {
                    sys::clock_nanosleep(sys::CLOCK_MONOTONIC, 20_000_000);
                    0
                }
            };
            self.stats.wakeups += 1;
            for i in 0..n {
                let Some(ev) = self.events.get(i).copied() else { break };
                let fd = ev.data as RawFd;
                let bits = ev.events;
                let kind = self.fd_kind(fd);
                if kind.kind == FD_FREE {
                    continue; // closed since this batch was fetched
                }
                self.stats.events[(kind.kind as usize).min(6)] += 1;
                self.handle_event(fd, kind, bits);
            }
            let has_ctl = self.ctl.as_ref().is_some_and(|c| !c.conns.is_empty());
            let need_wd = self.cfg.watchdog_sec != 0 && self.wd_next_ns != 0;
            if need_wd || has_ctl || self.active_timers > 0 || self.active_hooks > 0 || self.shutdown.is_some() {
                let mut now = time::now_ns();
                if need_wd {
                    self.watchdog_tick(now);
                }
                self.fire_timers(now);
                if self.shutdown.is_some() {
                    // Run the shutdown as far as it can go before blocking again.
                    while self.advance_shutdown(now) {
                        now = time::now_ns();
                    }
                }
            } else if !self.pending.is_empty() {
                self.flush_pending();
            }
        }
    }

    pub(crate) fn handle_event(&mut self, fd: RawFd, kind: crate::manager::FdKind, _bits: u32) {
        // A descriptor that names a unit that does not exist (any more) has
        // no owner: retire it rather than index past the end of `units` and
        // panic PID 1. Level-triggered epoll would report it forever if it
        // were merely skipped.
        if matches!(kind.kind, FD_OUTPUT | FD_NOTIFY) && kind.unit as usize >= self.units.len() {
            self.fd_close(fd);
            return;
        }
        match kind.kind {
            FD_SIGNAL => self.handle_signals(),
            FD_LISTENER => self.ctl_accept(),
            FD_CONN => self.ctl_readable(fd),
            FD_OUTPUT => self.drain_output(kind.unit, fd, OUTPUT_READS_PER_TICK),
            FD_NOTIFY => self.drain_notify(kind.unit, fd),
            FD_SOCKET_ACT => self.on_socket_activity(kind.unit),
            _ => {}
        }
    }

    // ---------------------------------------------------------------- signals

    fn handle_signals(&mut self) {
        let mut buf = [0u8; 512];
        loop {
            match sys::read(self.sigfd, &mut buf) {
                Ok(n) if n >= 128 => {
                    for rec in buf[..n].chunks_exact(128) {
                        // signalfd_siginfo starts with ssi_signo.
                        match i32::from_ne_bytes([rec[0], rec[1], rec[2], rec[3]]) {
                            sys::SIGCHLD => self.reap(),
                            // A user session ends on a termination request.
                            sys::SIGINT | sys::SIGTERM | sys::SIGHUP if self.rt.user => {
                                say!(self, info, "signal received: ending the session");
                                let _ = self.begin_shutdown(0);
                            }
                            sys::SIGINT => self.ctrl_alt_del(),
                            sys::SIGPWR => {
                                say!(self, info, "SIGPWR: powering off");
                                let _ = self.begin_shutdown(sys::RB_POWER_OFF);
                            }
                            _ => {}
                        }
                    }
                }
                _ => return,
            }
        }
    }

    /// The kernel sends PID 1 SIGINT for ctrl-alt-del.
    fn ctrl_alt_del(&mut self) {
        let action = match self.cfg.ctrl_alt_del {
            CtrlAltDel::Reboot => sys::RB_AUTOBOOT,
            CtrlAltDel::Poweroff => sys::RB_POWER_OFF,
            CtrlAltDel::Ignore => return,
        };
        say!(self, info, "ctrl-alt-del: going down");
        let _ = self.begin_shutdown(action);
    }

    pub(crate) fn reap(&mut self) {
        loop {
            match sys::wait_any_nohang() {
                Ok((0, _)) => break,
                Ok((pid, status)) => {
                    // A spawn that timed out kept its memory until now.
                    crate::exec::reaped(pid);
                    // Low byte 0x7f means stopped and 0xffff means continued;
                    // neither is an exit.
                    if status & 0xff == 0x7f || status as u32 == 0xffff {
                        continue;
                    }
                    match self.pids.remove(pid) {
                        Some(v) if v & crate::manager::HOOK_BIT != 0 => self.on_hook_exit(v & !crate::manager::HOOK_BIT, pid, status),
                        Some(idx) => self.on_exit(idx, status),
                        None => {
                            // An orphan reparented to PID 1, or a shutdown helper.
                            self.stats.orphans_reaped += 1;
                            if let Some(s) = self.shutdown.as_mut() {
                                if s.wait_pid == pid {
                                    s.wait_pid = 0;
                                }
                            }
                        }
                    }
                }
                Err(_) => break,
            }
        }
        self.check_stopping_groups();
    }

    fn on_exit(&mut self, idx: u32, status: i32) {
        let now = time::now_ns();
        let signal = status & 0x7f;
        let exited = signal == 0;
        let code = status >> 8;
        // An exec_post still running means nothing now.
        self.cancel_hook(idx);
        let (old_pid, kill_timer) = {
            let u = &mut self.units[idx as usize];
            let old = (u.pid, u.timer.filter(|(t, _)| *t == Timer::Kill));
            u.pid = 0;
            u.last = if exited { Last::Code(code) } else { Last::Signal(signal) };
            old
        };
        self.set_timer(idx, None);
        self.live = self.live.saturating_sub(1);
        dbg!(self, "exit {}: {} ({status:#x}), live -> {}", self.units[idx as usize].cfg.name, StatusText(status), self.live);
        // The writer is gone, so this normally drains the pipe to EOF and
        // closes it (a pipe holds at most 1 MiB); output still flowing from
        // processes it left behind is read on later ticks.
        if let Some(fd) = self.units[idx as usize].out_fd {
            self.drain_output(idx, fd, 16);
        }
        if self.units[idx as usize].cfg.ready == Ready::Forking && self.units[idx as usize].state == State::Starting {
            if let Some(nfd) = self.units[idx as usize].notify.as_ref().map(|n| n.bound).filter(|&f| f >= 0) {
                self.drain_notify(idx, nfd);
            }
        }
        self.close_notify(idx);

        match self.units[idx as usize].state {
            State::Stopping => {
                // The main process is gone, but the stop signal went to its
                // whole process group: members that ignore it must not just
                // carry on unsupervised. The stop goes on until they exit or
                // the kill deadline SIGKILLs them.
                let group = self.units[idx as usize].cfg.kill_mode == KillMode::Group;
                if group && old_pid > 0 && sys::kill_group(old_pid, 0).is_ok() {
                    let deadline = {
                        let u = &mut self.units[idx as usize];
                        u.stop_pgid = old_pid;
                        kill_timer.unwrap_or((Timer::Kill, now + ms(u.cfg.stop_timeout_ms)))
                    };
                    self.set_timer(idx, Some(deadline));
                    self.groups_stopping += 1;
                } else {
                    self.finish_stop(idx);
                }
            }
            // Stopped while the process was in fact already gone.
            State::Starting | State::Active if !self.units[idx as usize].want => self.set_state(idx, State::Dead),
            State::Starting | State::Active => match self.units[idx as usize].cfg.kind {
                Kind::Oneshot => {
                    self.units[idx as usize].completed = exited && code == 0;
                    if self.units[idx as usize].want && self.units[idx as usize].is_scheduled() {
                        self.arm_schedule(idx, now);
                    } else {
                        if exited && code == 0 {
                            self.become_ready(idx);
                        } else {
                            self.set_state(idx, State::Failed);
                            self.wake_dependents(idx);
                        }
                    }
                    if self.units[idx as usize].state != State::Starting {
                        self.wake_dependents(idx);
                    }
                }
                Kind::Daemon => {
                    if self.units[idx as usize].state == State::Starting && self.units[idx as usize].cfg.ready == Ready::Forking {
                        if exited && code == 0 {
                            match self.try_adopt_fork_pid(idx) {
                                AdoptResult::Adopted(main_pid) => {
                                    self.adopt_fork_pid(idx, main_pid, now);
                                }
                                AdoptResult::Pending => {
                                    let dl = now + ms(self.units[idx as usize].cfg.ready_timeout_ms);
                                    self.units[idx as usize].fork_deadline = dl;
                                    self.set_timer(idx, Some((Timer::ForkPoll, now + 25_000_000)));
                                }
                                AdoptResult::Rejected => {
                                    self.fail(idx, Last::Code(1));
                                }
                            }
                        } else {
                            self.plan_restart(idx, now, exited, code);
                        }
                    } else {
                        self.plan_restart(idx, now, exited, code);
                    }
                }
                // No process: nothing can exit.
                Kind::Target => {}
            },
            _ => {}
        }
    }

    /// The end of a stop: down for good, or up again for a restart.
    pub(crate) fn finish_stop(&mut self, idx: u32) {
        if self.units[idx as usize].stop_pgid != 0 {
            self.units[idx as usize].stop_pgid = 0;
            self.groups_stopping = self.groups_stopping.saturating_sub(1);
        }
        let again = self.units[idx as usize].restart_after_stop;
        self.units[idx as usize].restart_after_stop = false;
        if again {
            self.set_state(idx, State::Waiting);
            self.pending.push(idx);
        } else {
            self.units[idx as usize].want = false;
            self.set_state(idx, State::Dead);
            // What conflicts with it may have been waiting for this.
            self.wake_dependents(idx);
        }
    }

    /// Finishes the stops whose process group has emptied (called after
    /// reaping, which is when its last members disappear).
    fn check_stopping_groups(&mut self) {
        if self.groups_stopping == 0 {
            return;
        }
        for idx in 0..self.units.len() as u32 {
            let pgid = self.units[idx as usize].stop_pgid;
            if pgid != 0 && sys::kill_group(pgid, 0) == Err(sys::Errno::SRCH) {
                self.set_timer(idx, None);
                self.finish_stop(idx);
            }
        }
    }

    /// Applies the unit's restart policy to a daemon that exited on its own.
    fn plan_restart(&mut self, idx: u32, now: u64, exited: bool, code: i32) {
        let clean = exited && code == 0;
        let policy = self.units[idx as usize].cfg.restart;
        if clean && policy != Restart::Always {
            // A clean exit is the normal end of `on-failure` and `never` services.
            self.units[idx as usize].want = false;
            self.set_state(idx, State::Dead);
            return;
        }
        if policy == Restart::Never {
            self.set_state(idx, State::Failed);
            return;
        }

        // Crash-loop protection: a process that keeps dying right after it
        // starts is restarted with growing delays; one that ran for a while
        // (a genuine crash) is restarted immediately.
        let delay = {
            let u = &mut self.units[idx as usize];
            let ran = now.saturating_sub(u.started_at);
            if ran < ms(u.cfg.settle_ms) {
                u.burst = u.burst.saturating_add(1);
            } else {
                u.burst = 0;
            }
            let over = u.burst.saturating_sub(u.cfg.burst);
            let backoff = if over == 0 {
                0
            } else {
                (ms(u.cfg.backoff_ms) << (over - 1).min(20)).min(ms(u.cfg.max_backoff_ms))
            };
            u.restarts += 1;
            ms(u.cfg.restart_delay_ms) + backoff
        };
        self.set_state(idx, State::Waiting);
        if delay == 0 {
            self.pending.push(idx);
        } else {
            self.set_timer(idx, Some((Timer::Restart, now + delay)));
        }
    }

    // ----------------------------------------------------------------- timers

    /// Milliseconds until the next timer fires, or -1 to block indefinitely.
    fn timer_timeout_ms(&self) -> i32 {
        let has_ctl = self.ctl.as_ref().is_some_and(|c| !c.conns.is_empty());
        if self.active_timers == 0
            && self.active_hooks == 0
            && !has_ctl
            && self.wd_next_ns == 0
            && self.shutdown.is_none()
        {
            return -1;
        }
        let now = time::now_ns();
        let mut real_cache: Option<u64> = None;
        let mut earliest_ms: Option<u64> = None;
        if self.active_timers > 0 || self.active_hooks > 0 {
            for u in &self.units {
                match u.timer {
                    Some((Timer::Cron, at)) => {
                        let real = *real_cache.get_or_insert_with(|| time::realtime_ns().max(0) as u64);
                        if at <= real {
                            return 0;
                        }
                        // Cap sleep at 60 s only while a wall-clock cron timer is
                        // pending so NTP steps are noticed promptly.
                        let ms_left = ceil_ms(at - real).min(60_000);
                        earliest_ms = Some(earliest_ms.map_or(ms_left, |e| e.min(ms_left)));
                    }
                    Some((_, at)) => {
                        if at <= now {
                            return 0;
                        }
                        let ms_left = ceil_ms(at - now);
                        earliest_ms = Some(earliest_ms.map_or(ms_left, |e| e.min(ms_left)));
                    }
                    None => {}
                }
                if u.hook_deadline != 0 {
                    let ms_left = ceil_ms(u.hook_deadline.saturating_sub(now));
                    earliest_ms = Some(earliest_ms.map_or(ms_left, |e| e.min(ms_left)));
                }
            }
        }
        if has_ctl {
            if let Some(at) = self.ctl_deadline() {
                let ms_left = ceil_ms(at.saturating_sub(now));
                earliest_ms = Some(earliest_ms.map_or(ms_left, |e| e.min(ms_left)));
            }
        }
        if self.wd_next_ns != 0 {
            let ms_left = ceil_ms(self.wd_next_ns.saturating_sub(now));
            earliest_ms = Some(earliest_ms.map_or(ms_left, |e| e.min(ms_left)));
        }
        if let Some(s) = &self.shutdown {
            let mut consider = |at: u64| {
                let ms_left = ceil_ms(at.saturating_sub(now));
                earliest_ms = Some(earliest_ms.map_or(ms_left, |e| e.min(ms_left)));
            };
            consider(s.kill_at);
            consider(s.final_at);
            if s.wait_pid != 0 {
                consider(s.wait_deadline);
            }
            if s.strays_termed_until != 0 && !s.killed_all {
                consider(s.strays_termed_until);
            }
        }
        match earliest_ms {
            None => -1,
            Some(ms_left) => ms_left.min(i32::MAX as u64) as i32,
        }
    }

    fn fire_timers(&mut self, now: u64) {
        if self.ctl.as_ref().is_some_and(|c| !c.conns.is_empty()) {
            self.ctl_expire(now);
        }
        if self.active_timers > 0 || self.active_hooks > 0 {
            let mut real_cache: Option<u64> = None;
            for idx in 0..self.units.len() as u32 {
                if self.units[idx as usize].hook_deadline != 0 && self.units[idx as usize].hook_deadline <= now {
                    self.hook_expired(idx);
                }
                let due = match self.units[idx as usize].timer {
                    Some((Timer::Cron, at)) => {
                        let real = *real_cache.get_or_insert_with(|| time::realtime_ns().max(0) as u64);
                        at <= real
                    }
                    Some((_, at)) => at <= now,
                    None => false,
                };
                if !due {
                    continue;
                }
                let kind = match self.take_timer(idx) {
                    Some((kind, _)) => kind,
                    None => continue,
                };
                dbg!(self, "timer {kind:?} for {}", self.units[idx as usize].cfg.name);
                match kind {
                    Timer::Restart => self.pending.push(idx),
                    Timer::Relisten => {
                        // Still nobody's: listen again (a unit started meanwhile has them).
                        if self.units[idx as usize].state == State::Listening && self.shutdown.is_none() {
                            self.watch_socks(idx, true);
                        }
                    }
                    Timer::Watchdog => self.watchdog_expired(idx),
                    Timer::Scheduled | Timer::Cron => {
                        if self.units[idx as usize].pid == 0 && self.units[idx as usize].want {
                            if kind == Timer::Cron {
                                self.write_stamp(idx);
                            }
                            self.set_state(idx, State::Waiting);
                            self.pending.push(idx);
                        } else if self.units[idx as usize].want {
                            // Non-overlapping: skip this trigger while the previous
                            // run is live. Only the timer moves: the unit stays
                            // what it is (running), so `stop` still signals it.
                            self.rearm_schedule(idx, now);
                        }
                    }
                    Timer::Kill => {
                        let pgid = self.units[idx as usize].stop_pgid;
                        if pgid != 0 {
                            // The main process exited; its group outstayed the deadline.
                            let _ = sys::kill_group(pgid, sys::SIGKILL);
                            self.finish_stop(idx);
                        } else {
                            self.signal_unit(idx, sys::SIGKILL);
                        }
                    }
                    Timer::Ready => {
                        say!(
                            self,
                            error,
                            "{}: not ready after {} ms; treating it as up",
                            self.units[idx as usize].cfg.name,
                            self.units[idx as usize].cfg.ready_timeout_ms
                        );
                        self.units[idx as usize].last = Last::None;
                        if self.units[idx as usize].state == State::Starting {
                            self.become_ready(idx);
                        }
                    }
                    Timer::ForkPoll => {
                        if self.units[idx as usize].state != State::Starting {
                            continue;
                        }
                        match self.try_adopt_fork_pid(idx) {
                            AdoptResult::Adopted(main_pid) => self.adopt_fork_pid(idx, main_pid, now),
                            AdoptResult::Pending if now < self.units[idx as usize].fork_deadline => {
                                self.set_timer(idx, Some((Timer::ForkPoll, now + 25_000_000)));
                            }
                            AdoptResult::Pending | AdoptResult::Rejected => {
                                say!(
                                    self,
                                    error,
                                    "{}: forking daemon did not produce a valid main PID inside its cgroup",
                                    self.units[idx as usize].cfg.name
                                );
                                self.units[idx as usize].fork_deadline = 0;
                                self.fail(idx, Last::Code(1));
                            }
                        }
                    }
                }
            }
        }
        if !self.pending.is_empty() {
            self.flush_pending();
        }
    }

    // ------------------------------------------------------------ readiness

    fn drain_notify(&mut self, idx: u32, fd: RawFd) {
        // fd 3 (a pipe): any byte means ready. NOTIFY_SOCKET: only a datagram
        // with a `READY=1` line does (`STATUS=`, `MAINPID=`, ... do not).
        let from_pipe = self.units[idx as usize].notify.as_ref().map_or(false, |n| n.pair == fd);
        let mut buf = [0u8; 4096];
        let mut at_eof = false;
        let mut ready = false;
        let (mut pet, mut trigger) = (false, false);
        let mut main_pid: Option<i32> = None;
        // Level-triggered: whatever is left is reported again next tick.
        for _ in 0..NOTIFY_READS_PER_TICK {
            match sys::read(fd, &mut buf) {
                // End-of-file on the pipe. (On the socket, an empty datagram.)
                Ok(0) if from_pipe => {
                    at_eof = true;
                    break;
                }
                Ok(n) => {
                    ready |= from_pipe || sd_notify_ready(&buf[..n]);
                    if !from_pipe {
                        pet |= sd_notify_has(&buf[..n], b"WATCHDOG=1");
                        trigger |= sd_notify_has(&buf[..n], b"WATCHDOG=trigger");
                        if let Some(p) = sd_notify_main_pid(&buf[..n]) {
                            main_pid = Some(p);
                        }
                    }
                }
                // EAGAIN: the peer is still there, there is just nothing to
                // read right now. Everything else means the channel is gone.
                Err(sys::Errno::AGAIN) => break,
                Err(_) => {
                    at_eof = true;
                    break;
                }
            }
        }
        if let Some(mpid) = main_pid {
            if self.units[idx as usize].cfg.ready == Ready::Forking {
                if self.verify_fork_candidate(idx, mpid) {
                    self.units[idx as usize].main_pid_hint = mpid;
                } else {
                    say!(
                        self,
                        error,
                        "{}: rejected MAINPID={} outside unit cgroup",
                        self.units[idx as usize].cfg.name,
                        mpid
                    );
                }
            }
        }
        let waiting = self.units[idx as usize].state == State::Starting && self.units[idx as usize].cfg.ready == crate::config::Ready::Notify;
        // Every writer closed fd 3 (the service closed it, or exited): a pipe
        // left at end-of-file would wake PID 1 forever, so close our end now.
        // The bound socket only ever receives datagrams, so it never reaches
        // end-of-file and stays: NOTIFY_SOCKET may still say READY=1.
        if at_eof && from_pipe {
            if let Some(n) = self.units[idx as usize].notify.as_mut() {
                n.pair = -1;
            }
            self.fd_close(fd);
            if waiting && !ready {
                say!(self, error, "{}: closed fd 3 without notifying", self.units[idx as usize].cfg.name);
            }
        }
        if ready && waiting {
            self.set_timer(idx, None);
            self.become_ready(idx);
        }
        let wd = self.units[idx as usize].cfg.watchdog_ms();
        if wd > 0 && self.units[idx as usize].pid != 0 {
            if trigger {
                self.watchdog_expired(idx);
            } else if pet {
                // Only the watchdog's own timer is moved: not a stop's deadline.
                if matches!(self.units[idx as usize].timer, None | Some((Timer::Watchdog, _))) && self.units[idx as usize].state == State::Active {
                    self.set_timer(idx, Some((Timer::Watchdog, time::now_ns() + wd * 1_000_000)));
                }
            }
        }
    }

    /// The service did not say `WATCHDOG=1` in time (or said `WATCHDOG=trigger`):
    /// it is stopped and, unless it must stay down, started again.
    pub(crate) fn watchdog_expired(&mut self, idx: u32) {
        let u = &self.units[idx as usize];
        if u.pid == 0 || !matches!(u.state, State::Active | State::Starting) {
            return;
        }
        let again = u.cfg.restart != Restart::Never;
        let mut buf = [0u8; 160];
        let mut out = Out::new(&mut buf);
        out.push_str(&u.cfg.name);
        out.push_str(": watchdog timeout (");
        out.uint(u.cfg.watchdog_ms());
        out.push_str(" ms); ");
        out.push_str(if again { "restarting" } else { "stopping" });
        self.error(out.as_bytes());
        let u = &mut self.units[idx as usize];
        u.last = Last::Watchdog;
        u.restarts += 1;
        self.request_stop(idx, again);
    }

    // -------------------------------------------------------- hardware watchdog

    /// Opens `/dev/watchdog` and arms it (boot; a driver that loads later is
    /// waited for a minute).
    pub fn watchdog_start(&mut self) {
        if self.cfg.watchdog_sec == 0 || self.rt.user || self.silent {
            return;
        }
        let now = time::now_ns();
        self.wd_retry_until = now + 60_000_000_000;
        self.watchdog_try_open(now);
    }

    fn watchdog_try_open(&mut self, now: u64) {
        let mut dev_buf = [0u8; 64];
        let n = self.cfg.watchdog_device.len().min(dev_buf.len());
        dev_buf[..n].copy_from_slice(&self.cfg.watchdog_device.as_bytes()[..n]);
        let dev = core::str::from_utf8(&dev_buf[..n]).unwrap_or("/dev/watchdog");
        match sys::open(dev.as_bytes(), sys::o::WRONLY | sys::o::CLOEXEC, 0) {
            Ok(fd) => {
                let mut secs = self.cfg.watchdog_sec as i32;
                if sys::ioctl_us(fd, sys::WDIOC_SETTIMEOUT, &mut secs as *mut i32 as usize).is_err() {
                    say!(self, error, "watchdog {dev}: cannot set the timeout to {} s; the device's own is used", self.cfg.watchdog_sec);
                }
                self.wd_fd = fd;
                say!(self, info, "watchdog {dev} armed: {} s, petted every {} s", secs, (self.cfg.watchdog_sec / 2).max(1));
                self.watchdog_pet(now);
            }
            Err(sys::Errno::NOENT) | Err(sys::Errno::NXIO) if now < self.wd_retry_until => {
                self.wd_next_ns = now + 1_000_000_000;
            }
            Err(e) => {
                self.wd_retry_until = 0;
                say!(self, error, "watchdog {dev}: {e}; none is used");
            }
        }
    }

    pub(crate) fn watchdog_pet(&mut self, now: u64) {
        if sys::ioctl_us(self.wd_fd, sys::WDIOC_KEEPALIVE, 0).is_err() {
            // Not every driver has the ioctl; any byte but 'V' also pets.
            let _ = sys::write(self.wd_fd, &[0]);
        }
        self.wd_next_ns = now + (self.cfg.watchdog_sec as u64 / 2).max(1) * 1_000_000_000;
    }

    /// Called every time the loop wakes.
    pub(crate) fn watchdog_tick(&mut self, now: u64) {
        if self.cfg.watchdog_sec == 0 || self.wd_next_ns == 0 || now < self.wd_next_ns {
            return;
        }
        if self.wd_fd >= 0 {
            self.watchdog_pet(now);
        } else if now < self.wd_retry_until {
            self.watchdog_try_open(now);
        }
    }

    /// The magic close: the hardware stops counting, so that an orderly
    /// shutdown is not answered by a reset.
    pub(crate) fn watchdog_disarm(&mut self) {
        if self.wd_fd >= 0 {
            let _ = sys::write(self.wd_fd, b"V");
            sys::close_quiet(self.wd_fd);
            self.wd_fd = -1;
        }
        self.wd_next_ns = 0;
    }

    // ----------------------------------------------------------------- output

    fn console_write(&mut self, bytes: &[u8]) {
        let _ = sys::write_all(self.console, bytes);
    }

    /// Reads what is in the pipe, at most `reads` chunks of 64 KiB: a
    /// service writing as fast as it can must not keep PID 1 here (reaping,
    /// signals and the control socket wait meanwhile). The pipe stays
    /// readable, so level-triggered epoll brings PID 1 back next tick. At EOF
    /// the pipe is closed, which is also how a stopped service's last words
    /// get logged.
    fn drain_output(&mut self, idx: u32, fd: RawFd, reads: u32) {
        let mut buf = core::mem::replace(&mut self.inbuf, MmapRegion::empty());
        let mut eof = false;
        for _ in 0..reads {
            match sys::read(fd, &mut buf) {
                Ok(0) => {
                    eof = true;
                    break;
                }
                Ok(n) => self.write_output(idx, &buf[..n]),
                Err(sys::Errno::AGAIN) => break,
                Err(sys::Errno::INTR) => {}
                Err(_) => {
                    eof = true;
                    break;
                }
            }
        }
        self.inbuf = buf;
        if eof {
            // What the service wrote without a final newline is its last line:
            // it must not stay in the slot to be glued to the next run's first.
            if self.units[idx as usize].partial_len > 0 {
                self.log_output(idx, b"\n");
            }
            // The last writer is gone. Always retire the descriptor here: a
            // pipe left registered at end-of-file would wake PID 1 forever.
            if self.units[idx as usize].out_fd == Some(fd) {
                self.units[idx as usize].out_fd = None;
            }
            self.fd_close(fd);
        }
    }

    pub(crate) fn close_output(&mut self, idx: u32) {
        if let Some(fd) = self.units[idx as usize].out_fd.take() {
            self.fd_close(fd);
        }
    }

    fn write_output(&mut self, idx: u32, chunk: &[u8]) {
        match self.units[idx as usize].cfg.output {
            Output::Console => self.console_write(chunk),
            Output::Inherit => {
                let _ = sys::write_all(1, chunk);
            }
            Output::Null => {}
            Output::Log => self.log_output(idx, chunk),
        }
    }

    /// Opens the unit's log file on first use. `false` means output falls
    /// back to the console.
    fn ensure_log(&mut self, idx: u32) -> bool {
        if self.units[idx as usize].log.is_some() {
            return true;
        }
        let Some(path) = self.units[idx as usize].log_path.as_deref() else { return false };
        match sys::open(path, sys::o::WRONLY | sys::o::CREAT | sys::o::APPEND, 0o640) {
            Ok(fd) => {
                let written = sys::fstat(fd).map(|s| s.size).unwrap_or(0);
                self.units[idx as usize].log = Some(LogSink { fd, written });
                true
            }
            Err(e) => {
                if !self.units[idx as usize].log_warned {
                    let mut buf = [0u8; 640];
                    let mut out = Out::new(&mut buf);
                    {
                        let _ = core::fmt::Write::write_fmt(
                            &mut out,
                            format_args!(
                                "{}: cannot open log file {}: {}; output goes to the console",
                                self.units[idx as usize].cfg.name,
                                crate::fmt::Bytes(path),
                                e
                            ),
                        );
                    }
                    self.error(out.as_bytes());
                    self.units[idx as usize].log_warned = true;
                }
                false
            }
        }
    }

    fn flush_log(&mut self, out: &mut Out, fd: RawFd) {
        if out.is_empty() {
            return;
        }
        if sys::write_all(fd, out.as_bytes()).is_err() {
            self.stats.log_write_errors += 1;
        } else {
            self.log_flushed += out.len() as u64;
        }
        out.clear();
    }

    /// Appends `<timestamp> <line>\n`, flushing first if the buffer is full.
    fn emit_log(&mut self, out: &mut Out, ts_buf: &mut [u8; 32], ts_len: &mut usize, head: &[u8], line: &[u8], fd: RawFd) {
        if *ts_len == 0 {
            let mut t = Out::new(ts_buf);
            time::format_iso(time::realtime_ns(), &mut t);
            t.byte(b' ');
            *ts_len = t.len();
        }
        let ts = &ts_buf[..*ts_len];
        if out.capacity() - out.len() < ts.len() + head.len() + line.len() + 1 {
            self.flush_log(out, fd);
        }
        out.push_bytes(ts);
        out.push_bytes(head);
        out.push_bytes(line);
        out.byte(b'\n');
    }

    /// Turns a chunk of service output into timestamped lines. Lines are
    /// assembled in preallocated demand-paged buffers only.
    pub(crate) fn log_output(&mut self, idx: u32, chunk: &[u8]) {
        let logged = self.ensure_log(idx);
        let fd = if logged { self.units[idx as usize].log.as_ref().map_or(self.console, |l| l.fd) } else { self.console };
        if !logged {
            self.console_write(chunk);
            return;
        }
        let mut ts_buf = [0u8; 32];
        let mut ts_len = 0usize;
        let flushed_before = self.log_flushed;
        let slot = self.units[idx as usize].partial_slot as usize;
        let mut plen = self.units[idx as usize].partial_len as usize;
        let mut slab = core::mem::replace(&mut self.partial_slab, MmapBuf::empty());
        let has_slot = slot != u32::MAX as usize && (slot + 1) * PARTIAL_CAP <= slab.len();
        let mut outbuf = core::mem::replace(&mut self.outbuf, MmapRegion::empty());
        {
            let mut out = Out::new(&mut outbuf);
            let mut rest = chunk;
            while let Some(p) = rest.iter().position(|&b| b == b'\n') {
                let head = if has_slot && plen > 0 {
                    &slab[slot * PARTIAL_CAP..slot * PARTIAL_CAP + plen]
                } else {
                    b""
                };
                self.emit_log(&mut out, &mut ts_buf, &mut ts_len, head, &rest[..p], fd);
                plen = 0;
                rest = &rest[p + 1..];
            }
            if !rest.is_empty() {
                if !has_slot {
                    self.emit_log(&mut out, &mut ts_buf, &mut ts_len, b"", rest, fd);
                } else {
                    let base = slot * PARTIAL_CAP;
                    if plen + rest.len() > PARTIAL_CAP {
                        // Overlong line: emit what we have as its own record.
                        if plen > 0 {
                            self.emit_log(&mut out, &mut ts_buf, &mut ts_len, &slab[base..base + plen], b"", fd);
                            plen = 0;
                        }
                        if rest.len() > PARTIAL_CAP {
                            self.emit_log(&mut out, &mut ts_buf, &mut ts_len, b"", rest, fd);
                            rest = b"";
                        }
                    }
                    if !rest.is_empty() {
                        slab[base + plen..base + plen + rest.len()].copy_from_slice(rest);
                        plen += rest.len();
                    }
                }
            }
            self.flush_log(&mut out, fd);
        }
        self.outbuf = outbuf;
        self.partial_slab = slab;
        self.units[idx as usize].partial_len = plen as u16;

        // Rotate by size: keep `log_keep` previous logs (`.1` newest).
        let written = self.log_flushed - flushed_before;
        let (max, keep) = {
            let u = &self.units[idx as usize];
            (u.cfg.log_max_bytes(self.cfg.log_max_bytes), u.cfg.log_keep(self.cfg.log_keep))
        };
        let rotate = match self.units[idx as usize].log.as_mut() {
            Some(log) => {
                log.written += written;
                log.written > max
            }
            None => false,
        };
        if rotate {
            let mut path = [0u8; 1024];
            let n = {
                let p = self.units[idx as usize].log_path.as_deref().unwrap_or(b"");
                let n = p.len().min(path.len());
                path[..n].copy_from_slice(&p[..n]);
                n
            };
            // The file is closed first: every line already written is in it,
            // and the next one reopens a fresh `<name>.log`.
            if let Some(log) = self.units[idx as usize].log.take() {
                sys::close_quiet(log.fd);
                rotate_files(&path[..n], keep);
            }
        }
    }
}

// ------------------------------------------------------------------ hooks

impl Manager {
    /// Abandons the helper command in progress: it is killed and its exit,
    /// when it comes, means nothing.
    pub(crate) fn cancel_hook(&mut self, idx: u32) {
        self.set_hook_deadline(idx, 0);
        let u = &mut self.units[idx as usize];
        if u.hook_pid > 0 {
            // setsid() made it a group of its own.
            let _ = sys::kill_group(u.hook_pid, sys::SIGKILL);
        }
        u.hook_pid = 0;
        u.hook = Hook::None;
    }

    /// A helper command that outstayed `hook_timeout_ms`: its process group
    /// is killed and it counts as failed (or, for `-` commands, as done). Its
    /// exit, when it is reaped, means nothing.
    fn hook_expired(&mut self, idx: u32) {
        self.set_hook_deadline(idx, 0);
        let u = &mut self.units[idx as usize];
        let hook = u.hook;
        if u.hook_pid <= 0 || hook == Hook::None {
            return;
        }
        let _ = sys::kill_group(u.hook_pid, sys::SIGKILL);
        u.hook_pid = 0;
        u.hook = Hook::None;
        let mut buf = [0u8; 256];
        let mut out = Out::new(&mut buf);
        out.push_str(&self.units[idx as usize].cfg.name);
        out.push_str(": ");
        out.push_str(hook_name(hook));
        out.push_str(" timed out after ");
        out.uint(self.units[idx as usize].cfg.hook_timeout_ms as u64);
        out.push_str(" ms; killed");
        self.error(out.as_bytes());
        if self.hook_ignores(idx, hook) {
            self.hook_done(idx, hook);
        } else {
            self.hook_failed(idx, hook, Last::Signal(sys::SIGKILL));
        }
    }

    fn hook_count(&self, idx: u32, kind: Hook) -> usize {
        self.units[idx as usize].hooks.as_ref().map_or(0, |h| match kind {
            Hook::Pre(_) => h.pre.len(),
            Hook::Post(_) => h.post.len(),
            Hook::Reload => h.reload.is_some() as usize,
            Hook::None => 0,
        })
    }

    fn hook_ignores(&self, idx: u32, hook: Hook) -> bool {
        self.units[idx as usize].hooks.as_ref().map_or(false, |h| match hook {
            Hook::Pre(i) => h.pre.get(i as usize).map_or(false, |x| x.1),
            Hook::Post(i) => h.post.get(i as usize).map_or(false, |x| x.1),
            _ => false,
        })
    }

    /// Starts helper command `hook` of unit `idx`. A command that cannot be
    /// started is handled like one that failed. Returns whether a process runs.
    pub(crate) fn run_hook(&mut self, idx: u32, hook: Hook) -> bool {
        match self.spawn_unit_hook(idx, hook) {
            Ok(()) => true,
            Err(e) => {
                let mut buf = [0u8; 256];
                let mut out = Out::new(&mut buf);
                out.push_str(&self.units[idx as usize].cfg.name);
                out.push_str(": cannot start ");
                out.push_str(hook_name(hook));
                out.push_str(": ");
                out.push_str(e.errno.name());
                self.error(out.as_bytes());
                if self.hook_ignores(idx, hook) {
                    self.hook_done(idx, hook);
                } else {
                    self.hook_failed(idx, hook, Last::Spawn(e));
                }
                false
            }
        }
    }

    fn spawn_unit_hook(&mut self, idx: u32, hook: Hook) -> Result<(), SpawnError> {
        let out = match self.units[idx as usize].cfg.output {
            Output::Console => self.console,
            Output::Inherit => 1,
            Output::Null => self.devnull,
            // Raw lines: the hook writes straight into the unit's log file.
            Output::Log => {
                if self.ensure_log(idx) {
                    self.units[idx as usize].log.as_ref().map_or(self.console, |l| l.fd)
                } else {
                    self.console
                }
            }
        };
        let fds = [(self.devnull, 0), (out, 1), (out, 2)];
        let setup: Option<*const crate::exec::ExecSetup> = self.units[idx as usize].hooks.as_ref().and_then(|h| match hook {
            Hook::Pre(i) => h.pre.get(i as usize).map(|x| &x.0 as *const _),
            Hook::Post(i) => h.post.get(i as usize).map(|x| &x.0 as *const _),
            Hook::Reload => h.reload.as_ref().map(|x| x as *const _),
            Hook::None => None,
        });
        let Some(setup) = setup else {
            return Err(SpawnError { stage: crate::exec::Stage::Internal, errno: sys::Errno::INVAL });
        };
        // SAFETY: the setup lives in `self.units[idx].hooks`, which nothing
        // touches until `spawn` returns.
        let pid = unsafe { &*setup }.spawn(&fds, None, true)?;
        self.pids.insert(pid, idx | crate::manager::HOOK_BIT);
        self.live += 1;
        let limit = self.units[idx as usize].cfg.hook_timeout_ms as u64;
        let deadline = if limit == 0 { 0 } else { time::now_ns() + limit * 1_000_000 };
        {
            let u = &mut self.units[idx as usize];
            u.hook = hook;
            u.hook_pid = pid;
        }
        self.set_hook_deadline(idx, deadline);
        dbg!(self, "hook {} of {} as pid {pid}", hook_name(hook), self.units[idx as usize].cfg.name);
        Ok(())
    }

    pub(crate) fn on_hook_exit(&mut self, idx: u32, pid: i32, status: i32) {
        self.live = self.live.saturating_sub(1);
        let hook = {
            let u = &mut self.units[idx as usize];
            // An abandoned command (stopped meanwhile, or replaced): nothing follows.
            if u.hook_pid != pid || u.hook == Hook::None {
                return;
            }
            u.hook_pid = 0;
            let hook = u.hook;
            u.hook = Hook::None;
            hook
        };
        self.set_hook_deadline(idx, 0);
        let signal = status & 0x7f;
        let ok = signal == 0 && (status >> 8) == 0;
        if ok || self.hook_ignores(idx, hook) {
            self.hook_done(idx, hook);
        } else {
            let last = if signal == 0 { Last::Code(status >> 8) } else { Last::Signal(signal) };
            self.hook_failed(idx, hook, last);
        }
        self.flush_pending();
    }

    /// A helper command succeeded (or its failure is ignored): the next one,
    /// or what follows the last.
    fn hook_done(&mut self, idx: u32, hook: Hook) {
        self.units[idx as usize].hook = Hook::None;
        match hook {
            Hook::Pre(i) if (i as usize) + 1 < self.hook_count(idx, hook) => {
                self.run_hook(idx, Hook::Pre(i + 1));
            }
            // The last exec_pre: now the service itself.
            Hook::Pre(_) => {
                if self.units[idx as usize].state == State::Starting && self.units[idx as usize].want {
                    self.spawn_unit(idx, None, false);
                }
            }
            Hook::Post(i) if (i as usize) + 1 < self.hook_count(idx, hook) => {
                self.run_hook(idx, Hook::Post(i + 1));
            }
            // The last exec_post: ready at last.
            Hook::Post(_) => {
                if self.units[idx as usize].state == State::Starting {
                    self.set_state(idx, State::Active);
                    self.wake_dependents(idx);
                }
            }
            Hook::Reload | Hook::None => {}
        }
    }

    fn hook_failed(&mut self, idx: u32, hook: Hook, last: Last) {
        self.units[idx as usize].hook = Hook::None;
        let mut buf = [0u8; 320];
        let mut out = Out::new(&mut buf);
        out.push_str(&self.units[idx as usize].cfg.name);
        out.push_str(": ");
        out.push_str(hook_name(hook));
        out.push_str(" failed (");
        {
            let u = &self.units[idx as usize];
            last.write(u, &self.units, &mut out);
        }
        out.push_str(")");
        match hook {
            Hook::Pre(_) => {
                self.error(out.as_bytes());
                self.fail(idx, last);
            }
            Hook::Post(_) => {
                self.error(out.as_bytes());
                // Started but not properly: not left running half-way.
                self.request_stop(idx, false);
            }
            Hook::Reload => self.error(out.as_bytes()),
            Hook::None => {}
        }
    }

    /// The unit's process is up: run its `exec_post` commands, if it has
    /// any, before releasing what waits for it.
    pub(crate) fn become_ready(&mut self, idx: u32) {
        if self.units[idx as usize].hook != Hook::None {
            return; // exec_post already running
        }
        if self.hook_count(idx, Hook::Post(0)) > 0 && self.shutdown.is_none() {
            if self.units[idx as usize].state == State::Waiting {
                self.set_state(idx, State::Starting);
            }
            self.run_hook(idx, Hook::Post(0));
            return;
        }
        self.set_state(idx, State::Active);
        self.wake_dependents(idx);
    }

    /// Something connected to (or wrote to) a socket held for a unit that is
    /// not running: start it, with the sockets.
    fn on_socket_activity(&mut self, idx: u32) {
        if idx as usize >= self.units.len() {
            return;
        }
        if self.units[idx as usize].state == State::Listening && self.shutdown.is_none() {
            dbg!(self, "socket activity: starting {}", self.units[idx as usize].cfg.name);
            self.request_start(idx);
            self.flush_pending();
        } else {
            // Not ours to wake any more: stop watching or epoll reports it for ever.
            self.watch_socks(idx, false);
        }
    }

    /// `graninit reload` for a unit with `exec_reload`. False if one is running.
    pub(crate) fn reload_hook(&mut self, idx: u32) -> bool {
        if self.units[idx as usize].hook != Hook::None {
            return false;
        }
        self.run_hook(idx, Hook::Reload)
    }

    fn adopt_fork_pid(&mut self, idx: u32, main_pid: i32, now: u64) {
        self.pids.insert(main_pid, idx);
        self.live += 1;
        {
            let u = &mut self.units[idx as usize];
            u.pid = main_pid;
            u.main_pid_hint = 0;
            u.fork_deadline = 0;
            u.last = Last::None;
            if u.ready_at == 0 {
                u.ready_at = now;
            }
        }
        self.become_ready(idx);
    }

    /// Verifies that `pid` can safely be adopted by forking unit `idx`.
    fn verify_fork_candidate(&self, idx: u32, pid: i32) -> bool {
        if pid <= 1
            || self.pids.get(pid).is_some()
            || self.units.iter().any(|u| u.pid == pid || u.hook_pid == pid)
        {
            return false;
        }
        if self.units[idx as usize].has_cgroup {
            return crate::cgroups::contains_pid(&self.units[idx as usize].cfg.name, pid);
        }
        let Some(ppid) = pid_ppid_noalloc(pid) else {
            return false;
        };
        ppid == sys::getpid() || (ppid > 1 && self.pids.get(ppid) == Some(idx))
    }

    fn try_adopt_fork_pid(&mut self, idx: u32) -> AdoptResult {
        let hint = self.units[idx as usize].main_pid_hint;
        if hint > 1 {
            let valid = self.verify_fork_candidate(idx, hint);
            if valid && sys::kill(hint, 0).is_ok() {
                return AdoptResult::Adopted(hint);
            }
            if !valid {
                say!(
                    self,
                    error,
                    "{}: rejected MAINPID={} outside unit cgroup",
                    self.units[idx as usize].cfg.name,
                    hint
                );
                self.units[idx as usize].main_pid_hint = 0;
                return AdoptResult::Rejected;
            }
        }
        if let Some(pid_path) = self.units[idx as usize].cfg.pid_file() {
            match open_pidfile_nolinks(pid_path.as_bytes()) {
                Ok(fd) => {
                    let mut buf = [0u8; 32];
                    let n = sys::read(fd, &mut buf).unwrap_or(0);
                    sys::close_quiet(fd);
                    if let Some(p) = parse_pid_ascii(&buf[..n]) {
                        if !self.verify_fork_candidate(idx, p) {
                            say!(
                                self,
                                error,
                                "{}: rejected pid_file {} PID {} outside unit cgroup",
                                self.units[idx as usize].cfg.name,
                                pid_path,
                                p
                            );
                            return AdoptResult::Rejected;
                        }
                        if sys::kill(p, 0).is_ok() {
                            return AdoptResult::Adopted(p);
                        }
                    }
                    return AdoptResult::Pending;
                }
                Err(sys::Errno::LOOP | sys::Errno::INVAL | sys::Errno::NOTDIR | sys::Errno::XDEV) => {
                    say!(
                        self,
                        error,
                        "{}: rejected unsafe pid_file {}",
                        self.units[idx as usize].cfg.name,
                        pid_path
                    );
                    return AdoptResult::Rejected;
                }
                Err(_) => return AdoptResult::Pending,
            }
        }
        if self.units[idx as usize].has_cgroup {
            if let Some(p) = crate::cgroups::single_child_pid(&self.units[idx as usize].cfg.name) {
                if sys::kill(p, 0).is_ok() {
                    return AdoptResult::Adopted(p);
                }
            }
        }
        AdoptResult::Pending
    }
}

/// Opens `path` as a regular file without following any symlinks or magiclinks
/// and without blocking on FIFOs (`O_NONBLOCK` + `fstat().is_regular()`).
fn open_pidfile_nolinks(path: &[u8]) -> sys::Res<RawFd> {
    if path.first() != Some(&b'/') {
        return Err(sys::Errno::INVAL);
    }
    let flags = sys::o::RDONLY | sys::o::NOFOLLOW | sys::o::NONBLOCK | sys::o::CLOEXEC;
    let fd = match sys::openat2(
        sys::AT_FDCWD,
        path,
        flags,
        sys::RESOLVE_NO_SYMLINKS | sys::RESOLVE_NO_MAGICLINKS,
    ) {
        Some(res) => res?,
        None => {
            let mut dir = sys::open(b"/", sys::o::PATH | sys::o::DIRECTORY | sys::o::CLOEXEC, 0)?;
            let mut comps = path
                .split(|&b| b == b'/')
                .filter(|c| !c.is_empty() && *c != b".")
                .peekable();
            if comps.peek().is_none() {
                sys::close_quiet(dir);
                return Err(sys::Errno::INVAL);
            }
            let mut opened = None;
            while let Some(comp) = comps.next() {
                if comp == b".." {
                    sys::close_quiet(dir);
                    return Err(sys::Errno::INVAL);
                }
                if comps.peek().is_none() {
                    let r = sys::openat(dir, comp, flags, 0);
                    sys::close_quiet(dir);
                    opened = Some(r?);
                    break;
                }
                match sys::open_dir_nofollow(dir, comp, sys::o::PATH) {
                    Ok(next) => {
                        sys::close_quiet(dir);
                        dir = next;
                    }
                    Err(e) => {
                        sys::close_quiet(dir);
                        return Err(e);
                    }
                }
            }
            match opened {
                Some(fd) => fd,
                None => return Err(sys::Errno::INVAL),
            }
        }
    };
    match sys::fstat(fd) {
        Ok(st) if st.is_regular() => Ok(fd),
        Ok(_) => {
            sys::close_quiet(fd);
            Err(sys::Errno::INVAL)
        }
        Err(e) => {
            sys::close_quiet(fd);
            Err(e)
        }
    }
}

/// Reads `/proc/<pid>/stat` without heap allocation and extracts PPID.
fn pid_ppid_noalloc(pid: i32) -> Option<i32> {
    if pid <= 0 {
        return None;
    }
    let mut path = [0u8; 32];
    path[..6].copy_from_slice(b"/proc/");
    let mut num = [0u8; 20];
    let digits = crate::fmt::int_bytes(&mut num, pid as i64);
    let mut len = 6;
    path[len..len + digits.len()].copy_from_slice(digits);
    len += digits.len();
    path[len..len + 5].copy_from_slice(b"/stat");
    len += 5;

    let mut buf = [0u8; 512];
    let got = sys::read_into(&path[..len], &mut buf).ok()?;
    parse_stat_ppid(&buf[..got])
}

/// Parses PPID (field 2 after `comm`) from a `/proc/<pid>/stat` buffer.
fn parse_stat_ppid(stat: &[u8]) -> Option<i32> {
    let close = stat.iter().rposition(|&b| b == b')')?;
    let after = stat.get(close + 2..)?;
    let ppid_bytes = after.split(|&b| b == b' ').nth(1)?;
    let s = core::str::from_utf8(ppid_bytes).ok()?.trim_end();
    s.parse::<i32>().ok()
}

enum AdoptResult {
    Adopted(i32),
    Pending,
    Rejected,
}

fn parse_pid_ascii(raw: &[u8]) -> Option<i32> {
    let mut s = raw;
    while let Some(&b) = s.last() {
        if b.is_ascii_whitespace() || b == 0 {
            s = &s[..s.len() - 1];
        } else {
            break;
        }
    }
    while let Some(&b) = s.first() {
        if b.is_ascii_whitespace() {
            s = &s[1..];
        } else {
            break;
        }
    }
    if s.is_empty() || s.len() > 10 || !s.iter().all(u8::is_ascii_digit) {
        return None;
    }
    let p = s.iter().try_fold(0i32, |v, &b| v.checked_mul(10)?.checked_add((b - b'0') as i32))?;
    if p > 1 { Some(p) } else { None }
}

/// Parses `MAINPID=<n>` from an sd_notify(3) datagram if present and > 1.
pub(crate) fn sd_notify_main_pid(msg: &[u8]) -> Option<i32> {
    let mut start = 0;
    while start < msg.len() {
        let end = msg[start..].iter().position(|&b| b == b'\n').map_or(msg.len(), |p| start + p);
        let line = &msg[start..end];
        if let Some(rest) = line.strip_prefix(b"MAINPID=") {
            if let Some(p) = parse_pid_ascii(rest) {
                return Some(p);
            }
        }
        start = end + 1;
    }
    None
}

/// Nanoseconds as the milliseconds `epoll_wait` takes, rounded up: a timer
/// 300 us away is waited for 1 ms, not polled with a timeout of 0 until it is due.
fn ceil_ms(ns: u64) -> u64 {
    ns.div_ceil(1_000_000)
}

fn hook_name(h: Hook) -> &'static str {
    match h {
        Hook::Pre(_) => "exec_pre",
        Hook::Post(_) => "exec_post",
        Hook::Reload => "exec_reload",
        Hook::None => "hook",
    }
}

/// Shifts `base.N-1` to `base.N` ... `base` to `base.1`, dropping the oldest;
/// with `keep == 0` the log is simply removed. A missing file in the chain is
/// skipped. Allocation-free: the names are built on the stack.
pub(crate) fn rotate_files(base: &[u8], keep: u8) {
    let mut a = [0u8; 1100];
    let mut b = [0u8; 1100];
    if base.len() > 1024 {
        return;
    }
    if keep == 0 {
        let _ = sys::unlink(base);
        return;
    }
    let name = |buf: &mut [u8; 1100], n: u8| -> usize {
        let mut out = Out::new(buf);
        out.push_bytes(base);
        if n > 0 {
            out.byte(b'.');
            out.uint(n as u64);
        }
        out.len()
    };
    for n in (0..keep).rev() {
        let la = name(&mut a, n);
        let lb = name(&mut b, n + 1);
        let _ = sys::rename(&a[..la], &b[..lb]);
    }
}

/// Whether an sd_notify(3) datagram has `line` as one of its
/// newline-separated assignments, exactly.
pub(crate) fn sd_notify_has(msg: &[u8], line: &[u8]) -> bool {
    let mut start = 0;
    for i in 0..=msg.len() {
        if i == msg.len() || msg[i] == b'\n' {
            if &msg[start..i] == line {
                return true;
            }
            start = i + 1;
        }
    }
    false
}

/// Whether the datagram says the service is ready (`READY=1`).
pub(crate) fn sd_notify_ready(msg: &[u8]) -> bool {
    sd_notify_has(msg, b"READY=1")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_running_scheduled_job_is_signalled_on_stop_even_after_its_timer_fired() {
        // Today a schedule is re-armed only when its job exits, so its timer
        // cannot fire mid-run; if it ever does, the job must stay a running
        // job: `stop` used to mark it stopped without signalling it.
        let mut cfg = crate::config::GlobalCfg::default();
        cfg.quiet = true;
        let mut m = Manager::new(cfg, 0).unwrap();
        m.silent = true;
        let mut ucfg = crate::config::UnitCfg::new("job", "t");
        ucfg.kind = Kind::Oneshot;
        ucfg.every_ns = Some(200_000_000);
        ucfg.kill_mode = crate::config::KillMode::Process;
        let mut u = crate::unit::Unit::new(ucfg);
        let mut child = std::process::Command::new("/bin/sh").args(["-c", "sleep 30"]).spawn().unwrap();
        u.pid = child.id() as i32;
        u.want = true;
        m.units.push(u);
        m.set_state(0, State::Starting);
        m.set_timer(0, Some((Timer::Scheduled, 0)));
        m.fire_timers(1);
        assert_eq!(m.units[0].state, State::Starting, "a running job's state was overwritten by its timer");
        assert!(matches!(m.units[0].timer, Some((Timer::Scheduled, _))), "next trigger not armed");
        m.request_stop(0, false);
        assert_eq!(m.units[0].state, State::Stopping);
        let status = child.wait().unwrap();
        use std::os::unix::process::ExitStatusExt;
        assert_eq!(status.signal(), Some(sys::SIGTERM), "the running job was not signalled");
        for fd in [m.sigfd, m.epfd, m.devnull] {
            sys::close_quiet(fd);
        }
    }

    /// An on-demand unit holding `held`, as the manager has it once its
    /// sockets are bound: a manager, the unit's index (0) and the socket.
    fn socket_unit() -> (Manager, RawFd, RawFd) {
        let mut cfg = crate::config::GlobalCfg::default();
        cfg.quiet = true;
        let mut m = Manager::new(cfg, 0).unwrap();
        m.silent = true;
        let mut u = crate::unit::Unit::new(crate::config::UnitCfg::new("act", "t"));
        let [held, peer] = sys::socketpair(sys::SOCK_DGRAM).unwrap();
        u.socks = alloc::vec![held];
        m.units.push(u);
        m.set_state(0, State::Listening);
        (m, held, peer)
    }

    /// One activation: it starts, and ends again `ran_ms` later without
    /// having read what woke it.
    fn activation(m: &mut Manager, ran_ms: u64) {
        assert_eq!(m.units[0].state, State::Listening);
        m.set_state(0, State::Active);
        m.units[0].started_at = time::now_ns() - ran_ms * 1_000_000;
        m.set_state(0, State::Dead);
    }

    #[test]
    fn a_socket_unit_that_ends_at_once_is_listened_for_again_only_after_a_growing_delay() {
        let (mut m, held, peer) = socket_unit();
        let watched = |m: &Manager| m.fd_kind(held).kind == FD_SOCKET_ACT;
        assert!(watched(&m));
        // `burst` (2) ends are free: the sockets are watched again at once.
        for n in 1..=2 {
            activation(&mut m, 5);
            assert_eq!(m.units[0].state, State::Listening, "end {n}");
            assert!(watched(&m) && m.units[0].timer.is_none(), "end {n}: the first ones are not delayed");
        }
        // Then not: the data that woke it is still there, and would wake it
        // again and again. The delay doubles up to `max_backoff_ms`.
        let mut last = 0;
        for (n, expect_ms) in [(3, 50u64), (4, 100), (5, 200), (6, 400), (7, 800), (8, 1000), (9, 1000)] {
            activation(&mut m, 5);
            assert_eq!(m.units[0].state, State::Listening, "end {n}");
            assert!(!watched(&m), "end {n}: its sockets are watched at once, so the same data starts it again");
            let Some((Timer::Relisten, at)) = m.units[0].timer else { panic!("end {n}: no timer: {:?}", m.units[0].timer) };
            let delay_ms = at.saturating_sub(time::now_ns()) / 1_000_000;
            assert!(delay_ms <= expect_ms && delay_ms + 100 >= expect_ms, "end {n}: waits {delay_ms} ms, not {expect_ms}");
            last = at;
        }
        // The timer ends the wait.
        m.fire_timers(last + 1);
        assert!(watched(&m), "still unwatched after the delay");
        assert!(m.units[0].timer.is_none());
        // A unit that runs for a while starts over from nothing...
        activation(&mut m, 5_000);
        assert!(watched(&m) && m.units[0].burst == 0 && m.units[0].timer.is_none(), "a long run is no burst");
        // ... and one that is stopped on purpose meanwhile is not woken by a late timer.
        for _ in 0..4 {
            activation(&mut m, 5);
        }
        assert!(!watched(&m));
        m.set_state(0, State::Active);
        m.fire_timers(u64::MAX / 2);
        assert!(!watched(&m), "a timer that was left behind listens for a unit that runs");
        for fd in [held, peer, m.sigfd, m.epfd, m.devnull] {
            sys::close_quiet(fd);
        }
    }

    #[test]
    fn a_timer_less_than_a_millisecond_away_is_waited_for_not_polled() {
        assert_eq!([0, 1, 999_999, 1_000_000, 1_000_001, 2_500_000].map(ceil_ms), [0, 1, 1, 1, 2, 3]);
        let mut cfg = crate::config::GlobalCfg::default();
        cfg.quiet = true;
        let mut m = Manager::new(cfg, 0).unwrap();
        m.silent = true;
        m.units.push(crate::unit::Unit::new(crate::config::UnitCfg::new("t", "t")));
        // Nothing pending (and nothing else that wakes it): blocks for ever.
        assert_eq!(m.timer_timeout_ms(), -1);
        // 300 us ahead: 1 ms, not 0 (which would spin until it is due).
        m.set_timer(0, Some((Timer::Restart, time::now_ns() + 300_000)));
        assert_eq!(m.timer_timeout_ms(), 1);
        // 5.5 ms ahead: waited for 5 or 6 ms (the clock moves between the two
        // readings), never fewer than the truncated 5 followed by a spin.
        m.set_timer(0, Some((Timer::Restart, time::now_ns() + 5_500_000)));
        assert!((5..=6).contains(&m.timer_timeout_ms()));
        // Due already: 0.
        m.set_timer(0, Some((Timer::Restart, 1)));
        assert_eq!(m.timer_timeout_ms(), 0);
        // A hook deadline obeys the same rule.
        m.set_timer(0, None);
        m.set_hook_deadline(0, time::now_ns() + 200_000);
        assert_eq!(m.timer_timeout_ms(), 1);
        for fd in [m.sigfd, m.epfd, m.devnull] {
            sys::close_quiet(fd);
        }
    }

    #[test]
    fn events_for_units_that_no_longer_exist_are_retired_not_a_panic() {
        // What a `daemon-reload` that shrank the unit list used to leave
        // behind: a live output pipe (and notify socket) still mapped to the
        // old, now out-of-range, unit index.
        let mut cfg = crate::config::GlobalCfg::default();
        cfg.quiet = true;
        let mut m = Manager::new(cfg, 0).unwrap();
        m.silent = true;
        m.units.push(crate::unit::Unit::new(crate::config::UnitCfg::new("only", "t")));
        let [r, w] = sys::pipe_for_output().unwrap();
        let [n1, n2] = sys::socketpair(sys::SOCK_DGRAM).unwrap();
        m.fd_register(r, FD_OUTPUT, 7, sys::EPOLIN).unwrap();
        m.fd_register(n1, FD_NOTIFY, 7, sys::EPOLIN).unwrap();
        sys::write_all(w, b"output of a background process\n").unwrap();
        sys::send(n2, b"READY=1").unwrap();
        for fd in [r, n1] {
            let kind = m.fd_kind(fd);
            assert_eq!(kind.unit, 7);
            let was = sys::fstat(fd).unwrap();
            m.handle_event(fd, kind, sys::EPOLIN);
            assert_eq!(m.fd_kind(fd).kind, FD_FREE, "fd {fd} still registered");
            assert!(!sys::still_open(fd, &was), "fd {fd} still open");
        }
        for fd in [w, n2, m.sigfd, m.epfd, m.devnull] {
            sys::close_quiet(fd);
        }
    }

    /// `svc` (ready = "notify", starting) and `dep`, which `needs` it and is
    /// waiting. `svc` gets the read end of an fd-3 pipe; with `socket`, also
    /// a NOTIFY_SOCKET stand-in. Returns the manager, the pipe's write end
    /// and the socket's sending end (-1 without one).
    fn notify_fixture(socket: bool) -> (Manager, RawFd, RawFd) {
        let mut cfg = crate::config::GlobalCfg::default();
        cfg.quiet = true;
        let mut m = Manager::new(cfg, 0).unwrap();
        m.silent = true;
        let mut svc = crate::config::UnitCfg::new("svc", "t");
        svc.ready = crate::config::Ready::Notify;
        m.units.push(crate::unit::Unit::new(svc));
        m.units.push(crate::unit::Unit::new(crate::config::UnitCfg::new("dep", "t")));
        m.units[0].dependents = alloc::vec![1];
        m.units[1].needs = alloc::vec![0];
        let [r, w] = sys::pipe_for_output().unwrap();
        m.fd_register(r, FD_NOTIFY, 0, sys::EPOLIN).unwrap();
        let (bound, sender) = if socket {
            let [b, s] = sys::socketpair(sys::SOCK_DGRAM).unwrap();
            sys::set_nonblocking(b, true).unwrap();
            m.fd_register(b, FD_NOTIFY, 0, sys::EPOLIN).unwrap();
            (b, s)
        } else {
            (-1, -1)
        };
        m.units[0].notify = Some(crate::unit::Notify { pair: r, bound });
        m.units[0].pid = 1 << 22; // never a real child: nothing here signals it
        m.units[0].want = true;
        m.set_state(0, State::Starting);
        m.set_timer(0, Some((Timer::Ready, u64::MAX)));
        m.units[1].want = true;
        m.set_state(1, State::Waiting);
        (m, w, sender)
    }

    fn deliver(m: &mut Manager, fd: RawFd) {
        let kind = m.fd_kind(fd);
        assert_eq!(kind.kind, FD_NOTIFY, "fd {fd} is not a notify fd");
        m.handle_event(fd, kind, sys::EPOLIN);
    }

    fn teardown(mut m: Manager, fds: &[RawFd]) {
        m.units[0].pid = 0;
        m.close_notify(0);
        for &fd in fds.iter().chain([m.sigfd, m.epfd, m.devnull].iter()) {
            if fd >= 0 {
                sys::close_quiet(fd);
            }
        }
    }

    #[test]
    fn watchdog_messages_are_exact_lines() {
        assert!(sd_notify_has(b"WATCHDOG=1", b"WATCHDOG=1"));
        assert!(sd_notify_has(b"STATUS=ok\nWATCHDOG=1\n", b"WATCHDOG=1"));
        assert!(sd_notify_has(b"WATCHDOG=trigger", b"WATCHDOG=trigger"));
        for no in [&b""[..], b"WATCHDOG=10", b"XWATCHDOG=1", b"WATCHDOG_USEC=1", b"WATCHDOG=0", b" WATCHDOG=1", b"STATUS=WATCHDOG=1"] {
            assert!(!sd_notify_has(no, b"WATCHDOG=1"), "{:?}", core::str::from_utf8(no));
        }
        assert!(!sd_notify_has(b"WATCHDOG=trigger", b"WATCHDOG=1"));
    }

    #[test]
    fn sd_notify_ready_needs_an_exact_ready_line() {
        assert!(sd_notify_ready(b"READY=1"));
        assert!(sd_notify_ready(b"READY=1\n"));
        assert!(sd_notify_ready(b"STATUS=up\nREADY=1"));
        assert!(sd_notify_ready(b"READY=1\nSTATUS=serving\nMAINPID=42\n"));
        for no in [&b""[..], b"\n", b"STATUS=starting", b"MAINPID=42", b"WATCHDOG=1", b"RELOADING=1", b"READY=0", b"READY=10", b"XREADY=1", b"STATUS=READY=1", b" READY=1"] {
            assert!(!sd_notify_ready(no), "{:?} counted as READY=1", core::str::from_utf8(no));
        }
        assert_eq!(sd_notify_main_pid(b"MAINPID=4242\nSTATUS=loading"), Some(4242));
        assert_eq!(sd_notify_main_pid(b"MAINPID=1\n"), None);
        assert_eq!(sd_notify_main_pid(b"XMAINPID=99\n"), None);
    }

    #[test]
    fn notify_socket_status_is_not_readiness_but_ready_1_is() {
        let (mut m, w, s) = notify_fixture(true);
        let bound = m.units[0].notify.as_ref().unwrap().bound;
        for msg in [&b"STATUS=starting"[..], b"MAINPID=4242\nSTATUS=loading", b"", b"WATCHDOG=1"] {
            sys::send(s, msg).unwrap();
            deliver(&mut m, bound);
            assert_eq!(m.units[0].state, State::Starting, "{:?} made the unit ready", core::str::from_utf8(msg));
            assert!(m.pending.is_empty(), "a dependent was woken by {:?}", core::str::from_utf8(msg));
        }
        assert_eq!(m.fd_kind(bound).kind, FD_NOTIFY, "a status message closed NOTIFY_SOCKET");
        assert_eq!(m.fd_kind(m.units[0].notify.as_ref().unwrap().pair).kind, FD_NOTIFY, "a status message closed fd 3");
        sys::send(s, b"STATUS=up\nREADY=1").unwrap();
        deliver(&mut m, bound);
        assert_eq!(m.units[0].state, State::Active);
        assert!(m.units[0].timer.is_none(), "ready timeout still armed");
        assert_eq!(m.pending, alloc::vec![1], "the dependent was not woken");
        teardown(m, &[w, s]);
    }

    #[test]
    fn fd3_closed_without_a_byte_is_not_readiness() {
        let (mut m, w, s) = notify_fixture(true);
        let pair = m.units[0].notify.as_ref().unwrap().pair;
        // What a daemon that closes every inherited descriptor does.
        sys::close_quiet(w);
        deliver(&mut m, pair);
        assert_eq!(m.units[0].state, State::Starting, "fd 3 closed empty made the unit ready");
        assert!(m.pending.is_empty(), "the dependent was woken");
        assert_eq!(m.units[0].notify.as_ref().unwrap().pair, -1, "fd 3 left open at end-of-file");
        assert_eq!(m.fd_kind(pair).kind, FD_FREE, "fd 3 still registered at end-of-file");
        // NOTIFY_SOCKET stays usable, and the ready timeout stays armed.
        assert!(matches!(m.units[0].timer, Some((Timer::Ready, _))), "ready timeout disarmed");
        let bound = m.units[0].notify.as_ref().unwrap().bound;
        sys::send(s, b"READY=1\n").unwrap();
        deliver(&mut m, bound);
        assert_eq!(m.units[0].state, State::Active);
        assert_eq!(m.pending, alloc::vec![1]);
        teardown(m, &[s]);
    }

    #[test]
    fn fd3_address_line_is_readiness_and_wakes_dependents() {
        // `dbus-daemon --print-address=3`.
        let (mut m, w, _) = notify_fixture(false);
        let pair = m.units[0].notify.as_ref().unwrap().pair;
        assert_eq!(m.units[0].state, State::Starting);
        assert!(m.pending.is_empty());
        sys::write_all(w, b"unix:path=/run/dbus/system_bus_socket,guid=0123456789abcdef\n").unwrap();
        deliver(&mut m, pair);
        assert_eq!(m.units[0].state, State::Active, "an address on fd 3 did not make the unit ready");
        assert_eq!(m.pending, alloc::vec![1], "the dependent was not woken");
        // Still open: the daemon may write more and must not get SIGPIPE.
        assert_eq!(m.fd_kind(pair).kind, FD_NOTIFY, "fd 3 closed while the daemon still has it");
        sys::write_all(w, b"more\n").unwrap();
        deliver(&mut m, pair);
        sys::close_quiet(w);
        deliver(&mut m, pair);
        assert_eq!(m.units[0].notify.as_ref().unwrap().pair, -1, "fd 3 left open at end-of-file");
        assert_eq!(m.units[0].state, State::Active);
        assert_eq!(m.pending, alloc::vec![1], "woken twice");
        teardown(m, &[]);
    }

    #[test]
    fn active_timer_and_hook_counts_stay_exact() {
        let mut cfg = crate::config::GlobalCfg::default();
        cfg.quiet = true;
        let mut m = Manager::new(cfg, 0).unwrap();
        m.silent = true;
        m.units.push(crate::unit::Unit::new(crate::config::UnitCfg::new("a", "t")));
        m.units.push(crate::unit::Unit::new(crate::config::UnitCfg::new("b", "t")));
        assert_eq!(m.active_timers, 0);
        assert_eq!(m.active_hooks, 0);
        assert_eq!(m.timer_timeout_ms(), -1);

        // Overwriting an armed timer must not double-count.
        m.set_timer(0, Some((Timer::Restart, u64::MAX)));
        m.set_timer(0, Some((Timer::Restart, u64::MAX - 1)));
        assert_eq!(m.active_timers, 1);
        m.set_timer(1, Some((Timer::Ready, 1)));
        assert_eq!(m.active_timers, 2);
        assert_eq!(m.timer_timeout_ms(), 0);

        // Firing unit 1's due timer decrements active_timers to 1.
        m.fire_timers(10);
        assert_eq!(m.active_timers, 1);

        // Hook deadlines track independently and clear cleanly.
        m.set_hook_deadline(0, u64::MAX);
        m.set_hook_deadline(0, u64::MAX - 1);
        assert_eq!(m.active_hooks, 1);
        m.cancel_hook(0);
        assert_eq!(m.active_hooks, 0);

        assert_eq!(m.take_timer(0).map(|(k, _)| k), Some(Timer::Restart));
        assert_eq!(m.active_timers, 0);
        assert_eq!(m.timer_timeout_ms(), -1);

        for fd in [m.sigfd, m.epfd, m.devnull] {
            sys::close_quiet(fd);
        }
    }

    #[test]
    fn open_pidfile_nolinks_rejects_fifo_and_symlink_without_blocking() {
        static SEQ: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);
        let n = SEQ.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
        let base = alloc::format!("/tmp/graninit-pidfile-test-{}-{n}", sys::getpid());
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();

        let reg = alloc::format!("{base}/ok.pid");
        std::fs::write(&reg, "4242\n").unwrap();
        let fd = open_pidfile_nolinks(reg.as_bytes()).expect("regular pidfile opens");
        sys::close_quiet(fd);

        let fifo = alloc::format!("{base}/evil.fifo");
        sys::mknodat_dev(sys::AT_FDCWD, fifo.as_bytes(), sys::Stat::FIFO | 0o600, 0).unwrap();
        assert_eq!(open_pidfile_nolinks(fifo.as_bytes()), Err(sys::Errno::INVAL));

        let sym = alloc::format!("{base}/evil.link");
        std::os::unix::fs::symlink(&reg, &sym).unwrap();
        assert_eq!(open_pidfile_nolinks(sym.as_bytes()), Err(sys::Errno::LOOP));

        let mut cfg = crate::config::GlobalCfg::default();
        cfg.quiet = true;
        let mut m = Manager::new(cfg, 0).unwrap();
        m.silent = true;
        let mut ucfg = crate::config::UnitCfg::new("forksvc", "t");
        ucfg.ready = crate::config::Ready::Forking;
        ucfg.extra = Some(alloc::boxed::Box::new(crate::config::UnitExtra {
            pid_file: Some(fifo),
            ..Default::default()
        }));
        m.units.push(crate::unit::Unit::new(ucfg));
        assert!(matches!(m.try_adopt_fork_pid(0), AdoptResult::Rejected));

        for fd in [m.sigfd, m.epfd, m.devnull] {
            sys::close_quiet(fd);
        }
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn fork_candidate_without_cgroup_checks_ppid_and_ownership() {
        assert_eq!(
            parse_stat_ppid(b"1234 (kworker/0:1 (events)) S 42 1 1 0\n"),
            Some(42)
        );
        let mut cfg = crate::config::GlobalCfg::default();
        cfg.quiet = true;
        let mut m = Manager::new(cfg, 0).unwrap();
        m.silent = true;
        let mut u0 = crate::config::UnitCfg::new("u0", "t");
        u0.ready = crate::config::Ready::Forking;
        m.units.push(crate::unit::Unit::new(u0));
        m.units.push(crate::unit::Unit::new(crate::config::UnitCfg::new("u1", "t")));

        let mut child = std::process::Command::new("/bin/sleep").arg("10").spawn().unwrap();
        let cpid = child.id() as i32;
        assert!(m.verify_fork_candidate(0, cpid));
        assert!(!m.verify_fork_candidate(0, 1));
        assert!(!m.verify_fork_candidate(0, 2));

        // Reject PID already owned by another unit.
        m.pids.insert(cpid, 1);
        assert!(!m.verify_fork_candidate(0, cpid));

        let _ = child.kill();
        let _ = child.wait();
        for fd in [m.sigfd, m.epfd, m.devnull] {
            sys::close_quiet(fd);
        }
    }
}

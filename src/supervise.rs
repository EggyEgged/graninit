//! The event loop: how exits, output, readiness notifications and timers
//! reach the state machine.

use crate::config::{CtrlAltDel, Kind, Output, Restart};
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
    FD_OUTPUT,
    FD_SIGNAL,
};
use crate::sys::{self, RawFd};
use crate::time;
use crate::unit::{Last, LogSink, State, Timer};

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
                let data = { self.events[i].data };
                let bits = { self.events[i].events };
                let fd = data as RawFd;
                let kind = self.fd_kind(fd);
                if kind.kind == FD_FREE {
                    continue; // closed since this batch was fetched
                }
                self.stats.events[(kind.kind as usize).min(5)] += 1;
                self.handle_event(fd, kind, bits);
            }
            let mut now = time::now_ns();
            self.fire_timers(now);
            if self.shutdown.is_some() {
                // Run the shutdown as far as it can go before blocking again.
                while self.advance_shutdown(now) {
                    now = time::now_ns();
                }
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
            FD_OUTPUT => self.drain_output(kind.unit, fd),
            FD_NOTIFY => self.drain_notify(kind.unit, fd),
            _ => {}
        }
    }

    // ---------------------------------------------------------------- signals

    fn handle_signals(&mut self) {
        let mut buf = [0u8; 128];
        loop {
            match sys::read(self.sigfd, &mut buf) {
                // signalfd_siginfo starts with ssi_signo.
                Ok(n) if n >= 4 => match i32::from_ne_bytes([buf[0], buf[1], buf[2], buf[3]]) {
                    sys::SIGCHLD => self.reap(),
                    sys::SIGINT => self.ctrl_alt_del(),
                    sys::SIGPWR => {
                        say!(self, info, "SIGPWR: powering off");
                        let _ = self.begin_shutdown(sys::RB_POWER_OFF);
                    }
                    _ => {}
                },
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
                Ok((0, _)) => return,
                Ok((pid, status)) => {
                    // Low byte 0x7f means stopped and 0xffff means continued;
                    // neither is an exit.
                    if status & 0xff == 0x7f || status as u32 == 0xffff {
                        continue;
                    }
                    match self.pids.remove(pid) {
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
                Err(_) => return,
            }
        }
    }

    fn on_exit(&mut self, idx: u32, status: i32) {
        let now = time::now_ns();
        let signal = status & 0x7f;
        let exited = signal == 0;
        let code = status >> 8;
        {
            let u = &mut self.units[idx as usize];
            u.pid = 0;
            u.timer = None;
            u.last = if exited { Last::Code(code) } else { Last::Signal(signal) };
        }
        self.live = self.live.saturating_sub(1);
        dbg!(self, "exit {}: {} ({status:#x}), live -> {}", self.units[idx as usize].cfg.name, StatusText(status), self.live);
        // The writer is gone, so this drains the pipe to EOF and closes it.
        if let Some(fd) = self.units[idx as usize].out_fd {
            self.drain_output(idx, fd);
        }
        self.close_notify(idx);

        match self.units[idx as usize].state {
            State::Stopping => {
                let again = self.units[idx as usize].restart_after_stop;
                self.units[idx as usize].restart_after_stop = false;
                if again {
                    self.set_state(idx, State::Waiting);
                    self.pending.push(idx);
                } else {
                    self.units[idx as usize].want = false;
                    self.set_state(idx, State::Dead);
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
                        self.set_state(idx, if exited && code == 0 { State::Active } else { State::Failed });
                    }
                    self.wake_dependents(idx);
                }
                Kind::Daemon => self.plan_restart(idx, now, exited, code),
            },
            _ => {}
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
            self.units[idx as usize].timer = Some((Timer::Restart, now + delay));
        }
    }

    // ----------------------------------------------------------------- timers

    /// Milliseconds until the next timer fires, or -1 to block indefinitely.
    fn timer_timeout_ms(&self) -> i32 {
        let now = time::now_ns();
        let mut real_cache: Option<u64> = None;
        let mut earliest_ms: Option<u64> = None;
        for u in &self.units {
            match u.timer {
                Some((Timer::Cron, at)) => {
                    let real = *real_cache.get_or_insert_with(|| time::realtime_ns().max(0) as u64);
                    if at <= real {
                        return 0;
                    }
                    // Cap sleep at 60 s only while a wall-clock cron timer is
                    // pending so NTP steps are noticed promptly.
                    let ms_left = ((at - real) / 1_000_000).min(60_000);
                    earliest_ms = Some(earliest_ms.map_or(ms_left, |e| e.min(ms_left)));
                }
                Some((_, at)) => {
                    if at <= now {
                        return 0;
                    }
                    let ms_left = (at - now) / 1_000_000;
                    earliest_ms = Some(earliest_ms.map_or(ms_left, |e| e.min(ms_left)));
                }
                None => {}
            }
        }
        if let Some(s) = &self.shutdown {
            let mut consider = |at: u64| {
                let ms_left = at.saturating_sub(now) / 1_000_000;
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
        let mut real_cache: Option<u64> = None;
        for idx in 0..self.units.len() as u32 {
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
            let kind = match self.units[idx as usize].timer.take() {
                Some((kind, _)) => kind,
                None => continue,
            };
            dbg!(self, "timer {kind:?} for {}", self.units[idx as usize].cfg.name);
            match kind {
                Timer::Restart => self.pending.push(idx),
                Timer::Scheduled | Timer::Cron => {
                    if self.units[idx as usize].pid == 0 && self.units[idx as usize].want {
                        self.set_state(idx, State::Waiting);
                        self.pending.push(idx);
                    } else if self.units[idx as usize].want {
                        // Non-overlapping: skip this trigger if previous run is still live.
                        self.arm_schedule(idx, now);
                    }
                }
                Timer::Kill => self.signal_unit(idx, sys::SIGKILL),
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
                        self.set_state(idx, State::Active);
                        self.wake_dependents(idx);
                    }
                }
            }
        }
        self.flush_pending();
    }

    // ------------------------------------------------------------ readiness

    fn drain_notify(&mut self, idx: u32, fd: RawFd) {
        let mut buf = [0u8; 4096];
        let mut at_eof = false;
        loop {
            match sys::read(fd, &mut buf) {
                Ok(0) => {
                    at_eof = true;
                    break;
                }
                Ok(_) => {}
                // EAGAIN: the peer is still there, there is just nothing to
                // read right now. Everything else means the channel is gone.
                Err(sys::Errno::AGAIN) => break,
                Err(_) => {
                    at_eof = true;
                    break;
                }
            }
        }
        // The service closed its end without notifying (or exited): a
        // descriptor left at end-of-file would wake PID 1 forever, so retire
        // the pair now. The bound socket only ever receives datagrams, so it
        // never reaches EOF and must stay for restarted services.
        if at_eof && self.units[idx as usize].notify.as_ref().map_or(false, |n| n.pair == fd) {
            self.close_notify(idx);
        }
        if self.units[idx as usize].state == State::Starting && self.units[idx as usize].cfg.ready == crate::config::Ready::Notify {
            self.units[idx as usize].timer = None;
            self.set_state(idx, State::Active);
            self.wake_dependents(idx);
        }
    }

    // ----------------------------------------------------------------- output

    fn console_write(&mut self, bytes: &[u8]) {
        let _ = sys::write_all(self.console, bytes);
    }

    /// Reads everything currently in the pipe. At EOF the pipe is closed,
    /// which is also how a stopped service's last words get logged.
    fn drain_output(&mut self, idx: u32, fd: RawFd) {
        let mut buf = core::mem::replace(&mut self.inbuf, MmapRegion::empty());
        let mut eof = false;
        loop {
            match sys::read(fd, &mut buf) {
                Ok(0) => {
                    eof = true;
                    break;
                }
                Ok(n) => self.write_output(idx, &buf[..n]),
                Err(sys::Errno::AGAIN) => break,
                Err(sys::Errno::INTR) => continue,
                Err(_) => {
                    eof = true;
                    break;
                }
            }
        }
        self.inbuf = buf;
        if eof {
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
        }
        out.clear();
    }

    /// Appends `<timestamp> <line>\n`, flushing first if the buffer is full.
    fn emit_log(&mut self, out: &mut Out, now: i64, head: &[u8], line: &[u8], fd: RawFd) {
        if out.capacity() - out.len() < head.len() + line.len() + 40 {
            self.flush_log(out, fd);
        }
        time::format_iso(now, out);
        out.byte(b' ');
        out.push_bytes(head);
        out.push_bytes(line);
        out.byte(b'\n');
    }

    /// Turns a chunk of service output into timestamped lines. Lines are
    /// assembled in preallocated demand-paged buffers only.
    fn log_output(&mut self, idx: u32, chunk: &[u8]) {
        let logged = self.ensure_log(idx);
        let fd = if logged { self.units[idx as usize].log.as_ref().map_or(self.console, |l| l.fd) } else { self.console };
        if !logged {
            self.console_write(chunk);
            return;
        }
        let now = time::realtime_ns();
        let slot = self.units[idx as usize].partial_slot as usize;
        let mut plen = self.units[idx as usize].partial_len as usize;
        let mut slab = core::mem::replace(&mut self.partial_slab, MmapBuf::empty());
        let has_slot = slot != u32::MAX as usize && (slot + 1) * PARTIAL_CAP <= slab.len();
        let mut outbuf = core::mem::replace(&mut self.outbuf, MmapRegion::empty());
        let mut total = 0usize;
        {
            let mut out = Out::new(&mut outbuf);
            let mut rest = chunk;
            while let Some(p) = rest.iter().position(|&b| b == b'\n') {
                let head = if has_slot && plen > 0 {
                    &slab[slot * PARTIAL_CAP..slot * PARTIAL_CAP + plen]
                } else {
                    b""
                };
                self.emit_log(&mut out, now, head, &rest[..p], fd);
                total += 25 + head.len() + p + 1;
                plen = 0;
                rest = &rest[p + 1..];
            }
            if !rest.is_empty() {
                if !has_slot {
                    self.emit_log(&mut out, now, b"", rest, fd);
                    total += 25 + rest.len() + 1;
                } else {
                    let base = slot * PARTIAL_CAP;
                    if plen + rest.len() > PARTIAL_CAP {
                        // Overlong line: emit what we have as its own record.
                        if plen > 0 {
                            self.emit_log(&mut out, now, &slab[base..base + plen], b"", fd);
                            total += 25 + plen + 1;
                            plen = 0;
                        }
                        if rest.len() > PARTIAL_CAP {
                            self.emit_log(&mut out, now, b"", rest, fd);
                            total += 25 + rest.len() + 1;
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

        // Rotate by size: keep one previous log.
        let rotate = {
            let u = &mut self.units[idx as usize];
            match u.log.as_mut() {
                Some(log) => {
                    log.written += total as u64;
                    log.written > self.cfg.log_max_bytes && u.log_rotated.is_some()
                }
                None => false,
            }
        };
        if rotate {
            let mut a = [0u8; 1024];
            let mut b = [0u8; 1024];
            let (la, lb) = {
                let u = &self.units[idx as usize];
                let p = u.log_path.as_deref().unwrap_or(b"");
                let r = u.log_rotated.as_deref().unwrap_or(b"");
                let (la, lb) = (p.len().min(a.len()), r.len().min(b.len()));
                a[..la].copy_from_slice(&p[..la]);
                b[..lb].copy_from_slice(&r[..lb]);
                (la, lb)
            };
            if let Some(log) = self.units[idx as usize].log.take() {
                sys::close_quiet(log.fd);
                let _ = sys::rename(&a[..la], &b[..lb]);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
            m.handle_event(fd, kind, sys::EPOLIN);
            assert_eq!(m.fd_kind(fd).kind, FD_FREE, "fd {fd} still registered");
            assert_eq!(sys::fcntl(fd, sys::F_GETFD), Err(sys::Errno::BADF), "fd {fd} still open");
        }
        for fd in [w, n2, m.sigfd, m.epfd, m.devnull] {
            sys::close_quiet(fd);
        }
    }
}

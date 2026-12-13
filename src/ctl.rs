//! Control socket: the server side inside PID 1 and the request protocol.
//!
//! A `SOCK_SEQPACKET` socket at `/run/graninit/control`. A client sends one
//! packet (`verb args...`) and reads packets of text until an empty one. The
//! first packet is `ok <exit code> <server clock ns>` or `error <exit code>`;
//! whatever follows is the payload (TSV rows, or the error message).
//!
//! Anyone may read; changing anything requires root (or the uid PID 1 runs as).

use alloc::vec::Vec;

use crate::config::Kind;
use crate::fmt::Out;
use crate::heap::MmapRegion;
use crate::manager::{Manager, VERSION, FD_CONN, FD_LISTENER};
use crate::sys::{self, RawFd};
use crate::time;
use crate::unit::State;

const MAX_CONNS: usize = 128;
/// Of `MAX_CONNS`, the slots only root (or the uid PID 1 runs as) may use:
/// other users can never lock it out of its own init.
const RESERVED: usize = 8;
/// Connections one unprivileged uid may hold at once.
const PER_UID: usize = 4;
/// A client that has sent nothing for this long is disconnected (a request
/// is one packet, sent right after connecting).
pub const IDLE_NS: u64 = 2_000_000_000;
/// Connections accepted per event-loop tick (see `drain_output`).
const ACCEPTS_PER_TICK: usize = 16;
/// Maximum size of a request packet.
const REQUEST_MAX: usize = 16 << 10;
/// Largest payload sent in one packet.
const PACKET: usize = 60 << 10;

pub const EXIT_OK: u32 = 0;
pub const EXIT_ERROR: u32 = 1;
pub const EXIT_DOWN: u32 = 3;
pub const EXIT_FAILED: u32 = 4;

pub struct Ctl {
    pub fd: RawFd,
    /// Connected clients; preallocated for `MAX_CONNS`, never grows.
    pub conns: Vec<Conn>,
}

#[derive(Clone, Copy, Debug)]
pub struct Conn {
    pub fd: RawFd,
    /// The peer's uid (SO_PEERCRED, at connect time).
    pub uid: u32,
    pub privileged: bool,
    /// Boot clock when it was accepted.
    pub since: u64,
}

/// What to do with a new connection, given those already open.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Admit {
    Accept,
    Refuse,
    /// Accept after closing `conns[i]`, the oldest unprivileged client.
    Evict(usize),
}

pub(crate) fn admit(conns: &[Conn], uid: u32, privileged: bool) -> Admit {
    if privileged {
        if conns.len() < MAX_CONNS {
            return Admit::Accept;
        }
        return conns.iter().enumerate().filter(|(_, c)| !c.privileged).min_by_key(|(_, c)| c.since)
            .map_or(Admit::Refuse, |(i, _)| Admit::Evict(i));
    }
    let unpriv = conns.iter().filter(|c| !c.privileged).count();
    let mine = conns.iter().filter(|c| !c.privileged && c.uid == uid).count();
    if mine >= PER_UID || unpriv >= MAX_CONNS - RESERVED || conns.len() >= MAX_CONNS {
        Admit::Refuse
    } else {
        Admit::Accept
    }
}

#[link_section = ".graninit.rare.ro"]
static HELP_BYTES: [u8; HELP.len()] = crate::fmt::const_bytes(HELP);

const HELP: &str = "\
commands:
  status [NAME...]      show units (all boot units by default);
                        exit 0 if up, 3 if down, 4 if failed
  start NAME...         start units (and stopped needs dependencies)
  stop NAME...          stop units
  restart NAME...       restart units
  reload NAME...        send SIGHUP
  signal NAME SIG       send a signal (HUP INT QUIT USR1 USR2 TERM KILL)
  daemon-reload         reload graninit.conf and unit files without stopping services
  analyze               show boot timing breakdown per unit
  deps [NAME...]        show unit dependency edges
  logs NAME [-n N]      show recent log lines for a unit (or 'graninit')
  poweroff | reboot | halt
  kexec                 reboot into the kernel loaded with 'kexec -l'
  reopen-logs           close log files (for log rotation)
  stats                 internal counters
  version | help
";

pub(crate) fn refuse(out: &mut Out, code: u32, a: &str, b: &str, c: &str) -> (bool, u32) {
    out.push_str(a);
    out.push_str(b);
    out.push_str(c);
    (false, code)
}

pub(crate) fn kv(out: &mut Out, key: &str, value: u64) {
    out.push_str(key);
    out.byte(b'=');
    out.uint(value);
    out.byte(b'\n');
}

/// 0 if up (or an armed periodic schedule), 3 otherwise, 4 if failed.
fn unit_code(state: State) -> u32 {
    match state {
        State::Active | State::Scheduled | State::Listening => EXIT_OK,
        State::Failed => EXIT_FAILED,
        _ => EXIT_DOWN,
    }
}

impl Manager {
    pub fn find(&self, name: &str) -> Option<u32> {
        self.units.iter().position(|u| u.cfg.name == name).map(|i| i as u32)
    }

    pub fn ctl_open(&mut self) -> sys::Res<()> {
        let dir = self.rt.dir.clone();
        let path = self.rt.control.clone();
        if let Err(sys::Errno::NOENT) = sys::mkdir(dir.as_bytes(), 0o755) {
            let _ = sys::mkdirs(dir.as_bytes(), 0o755);
        }
        // Services that are not root reach their own NOTIFY_SOCKET (0600,
        // theirs) through here: traversable whatever PID 1's umask was.
        let _ = sys::chmod_path(dir.as_bytes(), 0o755);
        let fd = sys::socket(sys::SOCK_SEQPACKET)?;
        sys::setsockopt_int(fd, sys::SOL_SOCKET, sys::SO_SNDBUF, 256 << 10)?;
        let sa = sys::SockAddrUn::new(&path)?;
        if sys::bind(fd, &sa).is_err() {
            let _ = sys::unlink(&path);
            sys::bind(fd, &sa)?;
        }
        sys::listen(fd, MAX_CONNS as i32)?;
        // World-writable, anyone may ask; mutating commands require root (SO_PEERCRED).
        sys::chmod_path(&path, 0o666)?;
        self.fd_register(fd, FD_LISTENER, 0, sys::EPOLIN)?;
        self.ctl = Some(Ctl { fd, conns: Vec::with_capacity(MAX_CONNS) });
        Ok(())
    }

    pub(crate) fn ctl_accept(&mut self) {
        let Some(listener) = self.ctl.as_ref().map(|c| c.fd) else { return };
        for _ in 0..ACCEPTS_PER_TICK {
            let Ok(fd) = sys::accept4(listener) else { return };
            let uid = sys::peer_cred(fd).map(|c| c.uid).unwrap_or(u32::MAX);
            let privileged = uid == 0 || uid == self.owner;
            let Some(ctl) = self.ctl.as_ref() else { sys::close_quiet(fd); return };
            match admit(&ctl.conns, uid, privileged) {
                Admit::Refuse => { sys::close_quiet(fd); continue; }
                Admit::Evict(i) => { let old = ctl.conns[i].fd; self.ctl_disconnect(old); }
                Admit::Accept => {}
            }
            // Fast path: clients normally send their request right after connect.
            match self.ctl_recv_and_reply(fd, uid) {
                Ok(()) => {
                    self.stats.events[(FD_CONN as usize).min(6)] += 1;
                    sys::close_quiet(fd);
                    continue;
                }
                Err(sys::Errno::AGAIN) => {}
                Err(_) => { sys::close_quiet(fd); continue; }
            }
            if self.fd_register(fd, FD_CONN, 0, sys::EPOLIN).is_ok() {
                let since = time::now_ns();
                if let Some(c) = self.ctl.as_mut() { c.conns.push(Conn { fd, uid, privileged, since }); }
            }
        }
    }

    fn ctl_disconnect(&mut self, fd: RawFd) {
        self.fd_close(fd);
        if let Some(ctl) = self.ctl.as_mut() {
            if let Some(i) = ctl.conns.iter().position(|c| c.fd == fd) { ctl.conns.swap_remove(i); }
        }
    }

    /// Disconnects clients that have sent nothing for [`IDLE_NS`].
    pub(crate) fn ctl_expire(&mut self, now: u64) {
        let mut k = 0;
        while let Some(c) = self.ctl.as_ref().and_then(|ctl| ctl.conns.get(k).copied()) {
            if now.saturating_sub(c.since) >= IDLE_NS { self.ctl_disconnect(c.fd); } else { k += 1; }
        }
    }

    /// When the oldest client will have been idle too long, if any.
    pub(crate) fn ctl_deadline(&self) -> Option<u64> {
        self.ctl.as_ref()?.conns.iter().map(|c| c.since.saturating_add(IDLE_NS)).min()
    }

    /// One request per connection: read it, answer, close.
    pub(crate) fn ctl_readable(&mut self, fd: RawFd) {
        let uid = self.ctl.as_ref().and_then(|c| c.conns.iter().find(|c| c.fd == fd)).map_or(u32::MAX, |c| c.uid);
        match self.ctl_recv_and_reply(fd, uid) {
            Err(sys::Errno::AGAIN) => {} // spurious wakeup
            Ok(()) | Err(_) => self.ctl_disconnect(fd),
        }
    }

    fn ctl_recv_and_reply(&mut self, fd: RawFd, uid: u32) -> sys::Res<()> {
        let mut inbuf = core::mem::replace(&mut self.inbuf, MmapRegion::empty());
        let res = if inbuf.len() >= REQUEST_MAX {
            self.recv_into(fd, uid, &mut inbuf[..REQUEST_MAX])
        } else {
            self.ctl_recv_and_reply_stack(fd, uid)
        };
        self.inbuf = inbuf;
        res
    }

    #[cold]
    #[inline(never)]
    fn ctl_recv_and_reply_stack(&mut self, fd: RawFd, uid: u32) -> sys::Res<()> {
        let mut request = [0u8; REQUEST_MAX];
        self.recv_into(fd, uid, &mut request)
    }

    fn recv_into(&mut self, fd: RawFd, uid: u32, buf: &mut [u8]) -> sys::Res<()> {
        let n = sys::recv(fd, buf)?;
        if n == 0 {
            return Err(sys::Errno::PIPE);
        }
        self.ctl_reply_packet(fd, uid, &buf[..n]);
        Ok(())
    }

    fn ctl_reply_packet(&mut self, fd: RawFd, uid: u32, req: &[u8]) {
        let mut reply = core::mem::replace(&mut self.reply, MmapRegion::empty());
        let (ok, code, len) = {
            let mut out = Out::new(&mut reply);
            let (ok, code) = self.ctl_dispatch(req, uid, &mut out);
            (ok, code, out.len())
        };

        let mut head = [0u8; 96];
        let mut h = Out::new(&mut head);
        if ok {
            h.push_str("ok "); h.uint(code as u64); h.byte(b' '); h.uint(time::now_ns());
        } else {
            h.push_str("error "); h.uint(code as u64);
        }
        h.byte(b'\n');
        if sys::send(fd, h.as_bytes()).is_ok() {
            for chunk in reply[..len].chunks(PACKET) {
                if sys::send(fd, chunk).is_err() { break; }
            }
            let _ = sys::send(fd, b"");
        }
        self.reply = reply;
    }

    fn ctl_dispatch(&mut self, req: &[u8], uid: u32, out: &mut Out) -> (bool, u32) {
        self.stats.requests += 1;
        let text = core::str::from_utf8(req).unwrap_or("");
        let mut words = text.split_ascii_whitespace();
        let verb = words.next().unwrap_or("status");
        let mut args: [&str; 63] = [""; 63];
        let mut nargs = 0;
        for w in words {
            if nargs == args.len() {
                return refuse(out, EXIT_ERROR, "too many arguments", "", "");
            }
            args[nargs] = w;
            nargs += 1;
        }
        let names = &args[..nargs];
        let needs_root = matches!(
            verb,
            "start" | "stop" | "restart" | "reload" | "signal"
                | "poweroff" | "reboot" | "halt" | "kexec"
                | "reopen-logs" | "daemon-reload" | "reload-config"
                | "bus-ready" | "set-env" | "unset-env"
        );
        if needs_root && uid != 0 && uid != self.owner {
            return refuse(out, EXIT_ERROR, verb, ": permission denied (root required)", "");
        }

        match verb {
            "ping" | "version" => {
                out.push_str(if verb == "ping" { "pong " } else { "graninit " });
                out.push_str(VERSION);
                out.byte(b'\n');
                (true, EXIT_OK)
            }
            "help" => {
                out.push_bytes(&HELP_BYTES);
                (true, EXIT_OK)
            }
            "status" | "list" => self.ctl_status(names, out),
            "start" | "stop" | "restart" | "reload" | "signal" => self.ctl_change(verb, names, out),
            "poweroff" | "reboot" | "halt" | "kexec" => {
                let action = match verb {
                    "reboot" => sys::RB_AUTOBOOT,
                    "halt" => sys::RB_HALT_SYSTEM,
                    "kexec" => sys::RB_KEXEC,
                    _ => sys::RB_POWER_OFF,
                };
                // Checked before anything is stopped: reboot(KEXEC) fails with
                // EINVAL without a loaded kernel. (`finalize` checks again and
                // falls back to a normal reboot if it was unloaded meanwhile.)
                if action == sys::RB_KEXEC && !crate::shutdown::kexec_loaded() {
                    return refuse(out, EXIT_ERROR, verb, ": no kernel is loaded (load one with 'kexec -l' first)", "");
                }
                match self.begin_shutdown(action) {
                    Ok(()) => (true, EXIT_OK),
                    Err(msg) => refuse(out, EXIT_ERROR, verb, ": ", msg),
                }
            }
            "reopen-logs" => {
                let mut n = 0u64;
                for u in &mut self.units {
                    if let Some(log) = u.log.take() {
                        sys::close_quiet(log.fd);
                        n += 1;
                    }
                }
                // graninit.log too; it is reopened at once so that what
                // PID 1 says next lands in the file logrotate just made.
                if let Some(fd) = self.selflog.take() {
                    sys::close_quiet(fd);
                    n += 1;
                    self.open_selflog();
                }
                kv(out, "reopened", n);
                (true, EXIT_OK)
            }
            "daemon-reload" | "reload-config" => {
                // The shutdown works from unit indices that a reload reshuffles.
                if self.shutdown.is_some() {
                    return refuse(out, EXIT_ERROR, verb, ": a shutdown is in progress", "");
                }
                let (added, updated, removed, errors) = self.reload_config();
                for &(k, v) in &[
                    ("units", self.units.len() as u64),
                    ("added", added as u64),
                    ("updated", updated as u64),
                    ("removed", removed as u64),
                    ("errors", errors.len() as u64),
                ] {
                    kv(out, k, v);
                }
                for e in &errors {
                    out.push_str("error=");
                    out.push_str(e);
                    out.byte(b'\n');
                }
                (errors.is_empty(), if errors.is_empty() { EXIT_OK } else { EXIT_ERROR })
            }
            "bus-ready" => {
                let Some(&name) = names.first() else { return refuse(out, EXIT_ERROR, "bus-ready: missing unit name", "", ""); };
                let Some(idx) = self.find(name) else { return refuse(out, EXIT_ERROR, "bus-ready: unknown unit '", name, "'"); };
                let u = &mut self.units[idx as usize];
                if u.state == State::Starting && u.cfg.ready == crate::config::Ready::Dbus {
                    u.state = State::Active;
                    u.ready_at = time::now_ns();
                    self.wake_dependents(idx);
                }
                (true, EXIT_OK)
            }
            "set-env" => {
                for &kv_str in names {
                    if let Some((k, v)) = kv_str.split_once('=') {
                        if !k.is_empty() && v.len() <= crate::manager::MAX_IMPORTED_VALUE {
                            if let Some(slot) = self.rt.inherited_env.iter_mut().find(|(ek, _)| ek == k) {
                                slot.1 = alloc::string::String::from(v);
                            } else if self.rt.inherited_env.len() < crate::manager::MAX_IMPORTED {
                                self.rt.inherited_env.push((alloc::string::String::from(k), alloc::string::String::from(v)));
                            }
                        }
                    }
                }
                self.refresh_user_env();
                (true, EXIT_OK)
            }
            "unset-env" => {
                for &k in names {
                    self.rt.inherited_env.retain(|(ek, _)| ek != k);
                }
                self.refresh_user_env();
                (true, EXIT_OK)
            }
            "analyze" => {
                self.write_analyze(out);
                (true, EXIT_OK)
            }
            "deps" => self.ctl_deps(names, out),
            "stats" => {
                self.write_stats(out);
                (true, EXIT_OK)
            }
            _ => refuse(out, EXIT_ERROR, "unknown command '", verb, "' (try: graninit help)"),
        }
    }

    fn write_status(&self, u: &crate::unit::Unit, out: &mut Out) {
        let kind = match u.cfg.kind { Kind::Daemon => b'd', Kind::Oneshot => b'o', Kind::Target => b't' };
        out.push_str(&u.cfg.name); out.byte(b'\t');
        out.push_str(u.state.name(u.cfg.kind)); out.byte(b'\t');
        out.byte(kind); out.byte(b'\t');
        out.int(u.pid as i64); out.byte(b'\t');
        out.uint(if u.pid != 0 { u.started_at } else { 0 }); out.byte(b'\t');
        out.uint(u.restarts as u64); out.byte(b'\t');
        u.last.write(u, &self.units, out); out.byte(b'\t');
        out.byte(if u.want { b'1' } else { b'0' }); out.byte(b'\n');
    }

    fn for_each_selected(
        &self,
        names: &[&str],
        ordered: bool,
        out: &mut Out,
        mut f: impl FnMut(&crate::unit::Unit, &mut Out),
    ) -> Result<(), (bool, u32)> {
        if names.is_empty() {
            let mut visit = |u: &crate::unit::Unit| {
                if u.cfg.boot || u.want || u.state != State::Dead {
                    f(u, out);
                }
            };
            if ordered {
                for &idx in &self.order {
                    visit(&self.units[idx as usize]);
                }
            } else {
                for u in &self.units {
                    visit(u);
                }
            }
        } else {
            for name in names {
                match self.find(name).and_then(|i| self.units.get(i as usize)) {
                    Some(u) => f(u, out),
                    None => return Err(refuse(out, EXIT_ERROR, "no such unit: ", name, "")),
                }
            }
        }
        Ok(())
    }

    /// `status` without names lists everything that takes part in the boot.
    fn ctl_status(&self, names: &[&str], out: &mut Out) -> (bool, u32) {
        let mut worst = EXIT_OK;
        match self.for_each_selected(names, false, out, |u, out| {
            self.write_status(u, out);
            worst = worst.max(unit_code(u.state));
        }) {
            Ok(()) => (true, worst),
            Err(e) => e,
        }
    }

    fn ctl_change(&mut self, verb: &str, names: &[&str], out: &mut Out) -> (bool, u32) {
        if names.is_empty() { return refuse(out, EXIT_ERROR, verb, ": missing unit name", ""); }
        if verb == "signal" {
            if names.len() != 2 { return refuse(out, EXIT_ERROR, "usage: signal NAME SIGNAL", "", ""); }
            let Some(sig) = crate::config::signal_from_name(names[1]) else {
                return refuse(out, EXIT_ERROR, "unknown signal: ", names[1], "");
            };
            let Some(idx) = self.find(names[0]) else {
                return refuse(out, EXIT_ERROR, "no such unit: ", names[0], "");
            };
            if self.units[idx as usize].pid == 0 {
                return refuse(out, EXIT_DOWN, names[0], ": not running\n", "");
            }
            self.signal_unit(idx, sig);
            return (true, EXIT_OK);
        }

        let mut idxs = [0u32; 63];
        for (k, name) in names.iter().enumerate() {
            match self.find(name) {
                Some(i) => idxs[k] = i,
                None => return refuse(out, EXIT_ERROR, "no such unit: ", name, ""),
            }
        }
        let n = names.len();
        match verb {
            "start" => for k in 0..n { self.request_start(idxs[k]); },
            "stop" | "restart" => for k in (0..n).rev() { self.request_stop(idxs[k], verb == "restart"); },
            "reload" => for k in 0..n {
                let u = &self.units[idxs[k] as usize];
                if u.pid != 0 && u.hooks.as_ref().is_some_and(|h| h.reload.is_some()) {
                    self.reload_hook(idxs[k]);
                } else {
                    self.signal_unit(idxs[k], sys::SIGHUP);
                }
            },
            _ => unreachable!("caller filters verbs"),
        }
        if matches!(verb, "start" | "restart") { self.flush_pending(); }

        let mut bad = EXIT_OK;
        for &idx in &idxs[..n] {
            let u = &self.units[idx as usize];
            let missing = if verb == "reload" { u.pid == 0 } else { u.state == State::Failed };
            if missing {
                out.push_str(&u.cfg.name); out.push_str(": ");
                if verb == "reload" { out.push_str("not running"); } else { u.last.write(u, &self.units, out); }
                out.byte(b'\n');
                bad = bad.max(if verb == "reload" { EXIT_DOWN } else { unit_code(u.state) });
            }
        }
        (bad == EXIT_OK, bad)
    }

    fn write_stats(&self, out: &mut Out) {
        let h = crate::heap::heap_stats();
        let emit = |out: &mut Out, rows: &[(&str, u64)]| {
            for &(k, v) in rows {
                kv(out, k, v);
            }
        };
        emit(out, &[
            ("uptime_ns", time::now_ns().saturating_sub(self.t0)),
            ("boot_ns", self.boot_done.map_or(0, |d| d.saturating_sub(self.t0))),
            ("units", self.units.len() as u64),
            ("live", self.live as u64),
            ("starting", self.starting as u64),
            ("wakeups", self.stats.wakeups),
            ("orphans_reaped", self.stats.orphans_reaped),
            ("spawn_failures", self.stats.spawn_failures),
            ("signals", self.stats.signals),
            ("requests", self.stats.requests),
            ("log_write_errors", self.stats.log_write_errors),
        ]);
        // PID 1's own value, read now: -1000 unless something (a CLONE_VM
        // child's write) leaked into it. Signed, so not through `kv`.
        out.push_str("oom_score_adj=");
        out.int(crate::exec::own_oom_score_adj().map_or(i64::MIN, |v| v as i64));
        out.byte(b'\n');
        const EVENT_SOURCES: [&str; 6] = [
            "events_free", "events_signal", "events_listener",
            "events_conn", "events_output", "events_notify",
        ];
        for (name, count) in EVENT_SOURCES.iter().zip(self.stats.events) {
            kv(out, name, count);
        }
        emit(out, &[
            ("heap_allocs", h.allocs),
            ("heap_frees", h.frees),
            ("heap_bytes", h.live_bytes as u64),
            ("heap_peak", h.peak_bytes as u64),
            ("runtime_allocs", h.runtime_allocs),
            ("runtime_frees", h.runtime_frees),
            ("pid", sys::getpid() as u64),
            ("rescue", self.rescue as u64),
        ]);
        out.push_str("shutdown_phase=");
        out.push_str(self.shutdown.as_ref().map_or("-", |s| s.phase.name()));
        out.byte(b'\n');
    }

    fn write_analyze(&self, out: &mut Out) {
        out.push_str("boot\t");
        out.uint(self.boot_done.map_or(0, |d| d.saturating_sub(self.t0)));
        out.byte(b'\n');
        for &idx in &self.order {
            let u = &self.units[idx as usize];
            if u.started_at == 0 { continue; }
            let start_off = u.started_at.saturating_sub(self.t0);
            let ready_off = if u.ready_at >= self.t0 { u.ready_at - self.t0 } else { start_off };
            out.push_str(&u.cfg.name); out.byte(b'\t');
            out.push_str(u.state.name(u.cfg.kind)); out.byte(b'\t');
            out.uint(start_off); out.byte(b'\t');
            out.uint(ready_off); out.byte(b'\t');
            out.uint(ready_off.saturating_sub(start_off)); out.byte(b'\n');
        }
    }

    fn write_csv(&self, ids: &[u32], out: &mut Out) {
        for (k, &d) in ids.iter().enumerate() {
            if k > 0 {
                out.byte(b',');
            }
            out.push_str(&self.units[d as usize].cfg.name);
        }
    }

    fn ctl_deps(&self, names: &[&str], out: &mut Out) -> (bool, u32) {
        match self.for_each_selected(names, true, out, |u, out| {
            out.push_str(&u.cfg.name);
            out.byte(b'\t');
            self.write_csv(&u.needs, out);
            out.byte(b'\t');
            self.write_csv(&u.after, out);
            out.byte(b'\n');
        }) {
            Ok(()) => (true, EXIT_OK),
            Err(e) => e,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fill(conns: &mut Vec<Conn>, uid: u32, privileged: bool, n: usize) -> usize {
        let mut accepted = 0;
        for _ in 0..n {
            let since = conns.len() as u64;
            match admit(conns, uid, privileged) {
                Admit::Accept => {
                    conns.push(Conn { fd: conns.len() as i32, uid, privileged, since });
                    accepted += 1;
                }
                Admit::Evict(i) => {
                    conns.swap_remove(i);
                    conns.push(Conn { fd: 1000 + accepted as i32, uid, privileged, since: 10_000 });
                    accepted += 1;
                }
                Admit::Refuse => {}
            }
        }
        accepted
    }

    #[test]
    fn one_user_cannot_hold_more_than_four_connections() {
        let mut conns = Vec::new();
        assert_eq!(fill(&mut conns, 65534, false, 128), PER_UID);
        // Another user still gets in, and root certainly.
        assert_eq!(fill(&mut conns, 1000, false, 10), PER_UID);
        assert_eq!(fill(&mut conns, 0, true, 3), 3);
    }

    #[test]
    fn unprivileged_users_together_never_take_roots_slots() {
        let mut conns = Vec::new();
        // 40 users x 4: only MAX_CONNS - RESERVED fit.
        let total: usize = (0..40).map(|u| fill(&mut conns, 2000 + u, false, PER_UID)).sum();
        assert_eq!(total, MAX_CONNS - RESERVED);
        assert_eq!(fill(&mut conns, 0, true, RESERVED), RESERVED, "root must get its reserved slots");
        assert_eq!(conns.len(), MAX_CONNS);
        // Full: root then pushes out the oldest unprivileged client.
        let oldest = conns.iter().filter(|c| !c.privileged).min_by_key(|c| c.since).unwrap().fd;
        assert_eq!(admit(&conns, 0, true), Admit::Evict(conns.iter().position(|c| c.fd == oldest).unwrap()));
        assert_eq!(fill(&mut conns, 0, true, 20), 20, "root locked out of a full table");
        assert_eq!(admit(&conns, 3000, false), Admit::Refuse);
    }

    #[test]
    fn a_table_full_of_root_refuses_even_root() {
        let mut conns = Vec::new();
        assert_eq!(fill(&mut conns, 0, true, MAX_CONNS), MAX_CONNS);
        assert_eq!(admit(&conns, 0, true), Admit::Refuse);
    }

    #[test]
    fn ctl_accept_handles_immediate_and_deferred_requests() {
        let base = std::env::temp_dir().join(format!("graninit-ctl-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let dir = base.to_string_lossy().into_owned();
        let control = format!("{dir}/control");
        let notify = format!("{dir}/notify");
        let rt = crate::manager::RunPaths {
            user: true,
            dir: dir.clone(),
            control: control.clone().into_bytes(),
            notify,
            conf: Vec::new(),
            overrides: dir.clone(),
            conf_home: String::new(),
            state_dir: String::new(),
            inherited_env: Vec::new(),
        };
        let mut cfg = crate::config::GlobalCfg::default();
        cfg.quiet = true;
        let mut m = Manager::new_with(cfg, 0, rt).unwrap();
        m.silent = true;
        m.ctl_open().unwrap();
        let sa = sys::SockAddrUn::new(control.as_bytes()).unwrap();

        let assert_pong = |fd: RawFd| {
            let mut buf = [0u8; 256];
            let n1 = sys::recv(fd, &mut buf).unwrap();
            assert!(core::str::from_utf8(&buf[..n1]).unwrap().starts_with("ok 0 "));
            let n2 = sys::recv(fd, &mut buf).unwrap();
            assert!(core::str::from_utf8(&buf[..n2]).unwrap().starts_with("pong "));
            assert_eq!(sys::recv(fd, &mut buf).unwrap(), 0);
            sys::close_quiet(fd);
        };

        // Fast path: client sends right after connect; ctl_accept answers and closes without epoll registration.
        let fast = sys::socket_raw(sys::AF_UNIX, sys::SOCK_SEQPACKET).unwrap();
        sys::connect(fast, &sa).unwrap();
        sys::send(fast, b"ping").unwrap();
        m.ctl_accept();
        assert!(m.ctl.as_ref().unwrap().conns.is_empty(), "fast-path connection lingered in conns");
        assert_pong(fast);

        // Slow path: client connects without sending -> EAGAIN -> tracked in conns -> ctl_readable answers later.
        let slow = sys::socket_raw(sys::AF_UNIX, sys::SOCK_SEQPACKET).unwrap();
        sys::connect(slow, &sa).unwrap();
        m.ctl_accept();
        assert_eq!(m.ctl.as_ref().unwrap().conns.len(), 1);
        let server_fd = m.ctl.as_ref().unwrap().conns[0].fd;
        sys::send(slow, b"ping").unwrap();
        m.ctl_readable(server_fd);
        assert!(m.ctl.as_ref().unwrap().conns.is_empty());
        assert_pong(slow);

        if let Some(ctl) = m.ctl.take() {
            m.fd_close(ctl.fd);
        }
        for fd in [m.sigfd, m.epfd, m.devnull] {
            sys::close_quiet(fd);
        }
        let _ = std::fs::remove_dir_all(&base);
    }
}

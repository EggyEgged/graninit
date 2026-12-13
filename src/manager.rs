//! The service supervisor's state machine; the event loop lives in `supervise.rs`.

use alloc::rc::Rc;
use alloc::string::{String, ToString};
use alloc::vec::Vec;

use crate::config::{Builtin, GlobalCfg, KillMode, Kind, Output, Ready, UnitCfg};
use crate::ctl::Ctl;
use crate::exec::{EnvBlock, ExecSetup, SpawnError, SpawnPool, Stage};
use crate::fmt::Out;
use crate::heap::{MmapBuf, MmapRegion};
use crate::loader::{self, LoadOpts, NameIndex};
use crate::shutdown::Shutdown;
use crate::sys::{self, EpollEvent, RawFd};
use crate::time;
use crate::unit::{Hook, Hooks, Last, PidMap, State, Timer, Unit};

pub const VERSION: &str = env!("CARGO_PKG_VERSION");
pub const DEFAULT_PATH: &str = "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";

/// Runtime and config paths: `/run/graninit` for PID 1, XDG paths for `--user`.
pub struct RunPaths {
    pub user: bool,
    pub dir: String,
    pub control: Vec<u8>,
    pub notify: String,
    pub conf: Vec<u8>,
    pub overrides: String,
    pub conf_home: String,
    pub state_dir: String,
    pub inherited_env: Vec<(String, String)>,
}

impl RunPaths {
    pub fn system() -> RunPaths {
        RunPaths {
            user: false,
            dir: "/run/graninit".to_string(),
            control: b"/run/graninit/control".to_vec(),
            notify: "/run/graninit/notify".to_string(),
            conf: crate::boot::CONF_PATH.to_vec(),
            overrides: loader::OVERRIDES_DIR.to_string(),
            conf_home: String::new(),
            state_dir: String::new(),
            inherited_env: Vec::new(),
        }
    }
}

pub const MAX_IMPORTED: usize = 64;
pub const MAX_IMPORTED_VALUE: usize = 4096;

/// Set in a `PidMap` value for a helper command (`exec_pre`, `exec_post`, `exec_reload`).
pub const HOOK_BIT: u32 = 1 << 31;

/// Machine virtualization kind for `condition_virtualization`.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Virt {
    Unknown,
    Hardware,
    Vm,
    Container,
}

fn ensure_parent_dir(path: &[u8]) -> sys::Res<()> {
    if let Some(slash) = path.iter().rposition(|&b| b == b'/') {
        if slash > 0 {
            sys::mkdirs_nofollow(&path[..slash], 0o755, None)?;
        }
    }
    Ok(())
}

/// Binds (and listens on stream sockets) as `spec` says; boot/reload only.
fn bind_socket(spec: &crate::config::SocketSpec) -> sys::Res<RawFd> {
    use crate::config::{SockAddr, SockKind};
    let stream_like = matches!(spec.kind, SockKind::UnixStream | SockKind::UnixSeq | SockKind::Tcp);
    let fd = match (spec.kind, &spec.addr) {
        (SockKind::Fifo, SockAddr::Path(p)) => return open_fifo(p.as_bytes(), spec.mode),
        (SockKind::UnixStream | SockKind::UnixDgram | SockKind::UnixSeq, SockAddr::Path(p)) => {
            let ty = match spec.kind {
                SockKind::UnixStream => sys::SOCK_STREAM,
                SockKind::UnixDgram => sys::SOCK_DGRAM,
                _ => sys::SOCK_SEQPACKET,
            };
            prepare_path(p.as_bytes(), |st| st.mode & 0o170000 == 0o140000)?;
            let fd = sys::socket_raw(sys::AF_UNIX, ty)?;
            let old = sys::umask(0o777 & !spec.mode);
            let r = sys::SockAddrUn::new(p.as_bytes()).and_then(|sa| sys::bind(fd, &sa));
            sys::umask(old);
            if let Err(e) = r { sys::close_quiet(fd); return Err(e); }
            fd
        }
        (SockKind::Tcp | SockKind::Udp, addr) => {
            let ty = if spec.kind == SockKind::Tcp { sys::SOCK_STREAM } else { sys::SOCK_DGRAM };
            let family = if matches!(addr, SockAddr::V6(..)) { sys::AF_INET6 } else { sys::AF_INET };
            let fd = sys::socket_raw(family, ty)?;
            let _ = sys::setsockopt_int(fd, sys::SOL_SOCKET, sys::SO_REUSEADDR, 1);
            let r = match addr {
                SockAddr::V4(a, port) => sys::bind_in(fd, *a, *port),
                SockAddr::V6(a, port) => {
                    let _ = sys::setsockopt_int(fd, sys::SOL_IPV6, sys::IPV6_V6ONLY, spec.ipv6_only as i32);
                    sys::bind_in6(fd, *a, *port)
                }
                SockAddr::Path(_) => Err(sys::Errno::INVAL),
            };
            if let Err(e) = r { sys::close_quiet(fd); return Err(e); }
            fd
        }
        _ => return Err(sys::Errno::INVAL),
    };
    if stream_like {
        if let Err(e) = sys::listen(fd, 128) { sys::close_quiet(fd); return Err(e); }
    }
    Ok(fd)
}

fn prepare_path(path: &[u8], stale: impl Fn(&sys::Stat) -> bool) -> sys::Res<()> {
    ensure_parent_dir(path)?;
    match sys::lstat(path) {
        Ok(st) if stale(&st) => sys::unlink(path),
        Ok(_) => Err(sys::Errno::EXIST),
        Err(sys::Errno::NOENT) => Ok(()),
        Err(e) => Err(e),
    }
}

fn open_fifo(path: &[u8], mode: u32) -> sys::Res<RawFd> {
    ensure_parent_dir(path)?;
    match sys::lstat(path) {
        Ok(st) if st.mode & 0o170000 == sys::S_IFIFO => {}
        Ok(_) => return Err(sys::Errno::EXIST),
        Err(sys::Errno::NOENT) => {
            let old = sys::umask(0);
            let r = sys::mkfifoat(sys::AT_FDCWD, path, mode);
            sys::umask(old);
            r?;
        }
        Err(e) => return Err(e),
    }
    let fd = sys::open(path, sys::o::RDWR | sys::o::NOFOLLOW | sys::o::CLOEXEC, 0)?;
    let _ = sys::chmod(fd, mode);
    Ok(fd)
}

#[cold]
#[inline(never)]
fn detect_virt() -> Virt {
    let has = |path: &str, needle: &str| sys::read_file(path.as_bytes(), 1 << 16).map_or(false, |t| core::str::from_utf8(&t).map_or(false, |s| s.contains(needle)));
    if sys::exists(b"/.dockerenv") || sys::exists(b"/run/.containerenv") || has("/proc/1/environ", "container=") || !crate::shutdown::in_root_pid_ns() {
        return Virt::Container;
    }
    if sys::exists(b"/sys/hypervisor/type") || has("/proc/cpuinfo", " hypervisor") {
        return Virt::Vm;
    }
    let product = sys::read_file(b"/sys/class/dmi/id/product_name", 256).ok().and_then(|v| String::from_utf8(v).ok()).unwrap_or_default();
    if ["KVM", "QEMU", "VirtualBox", "VMware", "Virtual Machine", "Bochs", "HVM domU", "Google Compute Engine", "Amazon EC2"].iter().any(|n| product.contains(n)) {
        return Virt::Vm;
    }
    Virt::Hardware
}

pub const FD_FREE: u8 = 0;
pub const FD_SIGNAL: u8 = 1;
pub const FD_LISTENER: u8 = 2;
pub const FD_CONN: u8 = 3;
pub const FD_OUTPUT: u8 = 4;
pub const FD_NOTIFY: u8 = 5;
pub const FD_SOCKET_ACT: u8 = 6;

const MAX_FDS: usize = 8192;
pub const PARTIAL_CAP: usize = 4096;

/// Log a message built in a stack buffer without allocating.
macro_rules! say {
    ($m:expr, $level:ident, $($arg:tt)*) => {{
        let mut buf = [0u8; 640];
        let mut out = crate::fmt::Out::new(&mut buf);
        let _ = core::fmt::Write::write_fmt(&mut out, format_args!($($arg)*));
        $m.$level(out.as_bytes());
    }};
}
macro_rules! dbg {
    ($m:expr, $($arg:tt)*) => {
        if $m.cfg.debug { $crate::manager::say!($m, debug, $($arg)*); }
    };
}
pub(crate) use dbg;
pub(crate) use say;

#[inline]
pub(crate) fn ms(x: u32) -> u64 { x as u64 * 1_000_000 }

#[derive(Default, Clone, Copy, Debug)]
pub struct Stats {
    pub wakeups: u64,
    pub orphans_reaped: u64,
    pub spawn_failures: u64,
    pub signals: u64,
    pub requests: u64,
    pub log_write_errors: u64,
    pub events: [u64; 7],
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct FdKind {
    pub kind: u8,
    pub unit: u32,
}

impl FdKind {
    #[inline]
    fn pack(self) -> u32 { ((self.kind as u32) << 24) | (self.unit & 0x00ff_ffff) }
    #[inline]
    fn unpack(v: u32) -> Self { FdKind { kind: (v >> 24) as u8, unit: v & 0x00ff_ffff } }
}

/// Single combined arena layout (all regions page-aligned, demand-paged).
const ARENA_FDS_OFF: usize = 0;
const ARENA_FDS_LEN: usize = MAX_FDS * 4; // 32 KiB
const ARENA_INBUF_OFF: usize = ARENA_FDS_OFF + ARENA_FDS_LEN;
const ARENA_INBUF_LEN: usize = 64 << 10; // 64 KiB
const ARENA_OUTBUF_OFF: usize = ARENA_INBUF_OFF + ARENA_INBUF_LEN;
const ARENA_OUTBUF_LEN: usize = (160 << 10) + 4096; // 164 KiB
const ARENA_REPLY_OFF: usize = ARENA_OUTBUF_OFF + ARENA_OUTBUF_LEN;
const ARENA_REPLY_LEN: usize = 256 << 10; // 256 KiB
const ARENA_TOTAL: usize = ARENA_REPLY_OFF + ARENA_REPLY_LEN; // 516 KiB

pub struct Manager {
    pub(crate) cfg: GlobalCfg,
    pub(crate) rt: RunPaths,
    pub(crate) wd_fd: RawFd,
    pub(crate) wd_next_ns: u64,
    pub(crate) wd_retry_until: u64,
    pub(crate) virt: Virt,
    pub(crate) bind_depth: u8,
    pub units: Vec<Unit>,
    pub(crate) order: Vec<u32>,
    pub(crate) cyclic: Vec<u32>,
    pub pids: PidMap,
    #[allow(dead_code)]
    arena: MmapBuf,
    pub(crate) fds: MmapRegion,
    pub epfd: RawFd,
    pub sigfd: RawFd,
    pub devnull: RawFd,
    pub console: RawFd,
    pub selflog: Option<RawFd>,
    pub ctl: Option<Ctl>,
    pub inbuf: MmapRegion,
    pub outbuf: MmapRegion,
    pub reply: MmapRegion,
    pub partial_slab: MmapBuf,
    pub pending: Vec<u32>,
    pub live: u32,
    pub starting: u32,
    pub groups_stopping: u32,
    pub(crate) active_timers: u32,
    pub(crate) active_hooks: u32,
    pub t0: u64,
    pub boot_done: Option<u64>,
    pub shutdown: Option<Shutdown>,
    pub stats: Stats,
    pub rescue: bool,
    pub(crate) owner: u32,
    pub silent: bool,
    pub(crate) notify_dir_ready: bool,
    pub(crate) cli: crate::boot::Cmdline,
    pub(crate) log_flushed: u64,
    pub(crate) selflog_written: u64,
}

#[inline]
fn push_uniq(v: &mut Vec<u32>, x: u32) {
    if !v.contains(&x) {
        v.push(x);
    }
}

/// Resolves dependency names to indices and builds reverse edges (`dependents`).
pub(crate) fn link_units(units: &mut [Unit]) -> usize {
    for u in units.iter_mut() {
        u.needs.clear();
        u.after.clear();
        u.wants.clear();
        u.bound_by.clear();
        u.conflicts.clear();
        u.dependents.clear();
    }
    let any = units.iter().any(|u| {
        !u.cfg.needs.is_empty() || !u.cfg.after.is_empty() || !u.cfg.wants().is_empty()
            || !u.cfg.wanted_by().is_empty() || !u.cfg.binds_to().is_empty() || !u.cfg.conflicts().is_empty()
    });
    if !any {
        return 0;
    }
    let n = units.len();
    let name_idx = NameIndex::build(n, |i| units[i].cfg.name.as_str());
    let find = |units: &[Unit], name: &str| name_idx.get(name, |k| units[k].cfg.name.as_str()).map(|d| d as u32);
    for i in 0..n {
        let mut nd: Vec<u32> = units[i].cfg.needs.iter().filter_map(|nm| find(units, nm)).collect();
        for nm in units[i].cfg.binds_to() {
            if let Some(b) = find(units, nm) { push_uniq(&mut nd, b); }
        }
        let af: Vec<u32> = units[i].cfg.after.iter().filter_map(|nm| find(units, nm)).collect();
        let wa: Vec<u32> = units[i].cfg.wants().iter().filter_map(|nm| find(units, nm)).collect();
        units[i].needs = nd;
        units[i].after = af;
        units[i].wants = wa;
    }
    for i in 0..n {
        for k in 0..units[i].cfg.wanted_by().len() {
            if let Some(t) = find(units, &units[i].cfg.wanted_by()[k]) {
                if t as usize != i { push_uniq(&mut units[t as usize].wants, i as u32); }
            }
        }
        for k in 0..units[i].cfg.binds_to().len() {
            if let Some(t) = find(units, &units[i].cfg.binds_to()[k]) {
                if t as usize != i { push_uniq(&mut units[t as usize].bound_by, i as u32); }
            }
        }
        for k in 0..units[i].cfg.conflicts().len() {
            if let Some(t) = find(units, &units[i].cfg.conflicts()[k]) {
                if t as usize != i {
                    push_uniq(&mut units[i].conflicts, t);
                    push_uniq(&mut units[t as usize].conflicts, i as u32);
                }
            }
        }
    }
    for i in 0..n {
        if units[i].cfg.kind == Kind::Target {
            for k in 0..units[i].wants.len() {
                let w = units[i].wants[k];
                if w as usize != i { push_uniq(&mut units[i].after, w); }
            }
        }
        for k in 0..units[i].conflicts.len() {
            let c = units[i].conflicts[k];
            push_uniq(&mut units[c as usize].dependents, i as u32);
        }
        for k in 0..units[i].needs.len() {
            let d = units[i].needs[k];
            push_uniq(&mut units[d as usize].dependents, i as u32);
        }
        for k in 0..units[i].after.len() {
            let d = units[i].after[k];
            push_uniq(&mut units[d as usize].dependents, i as u32);
        }
    }
    units.iter().map(|u| u.dependents.len()).sum()
}

pub(crate) struct BootPool {
    pool: SpawnPool,
    fails: Vec<(u32, i32, SpawnError)>,
    deferred_pipes: [(RawFd, u32); 64],
    n_deferred_pipes: usize,
    boot_now: u64,
}

fn find_sulogin() -> Option<&'static str> {
    ["/usr/bin/sulogin", "/usr/sbin/sulogin", "/sbin/sulogin", "/bin/sulogin"]
        .into_iter()
        .find(|p| matches!(sys::stat(p.as_bytes()), Ok(s) if s.executable()))
}

#[inline]
fn bump_count(count: &mut u32, was: bool, now: bool) {
    match (was, now) {
        (false, true) => *count += 1,
        (true, false) => *count = count.saturating_sub(1),
        _ => {}
    }
}

fn apply_unit_exec_attrs(s: &mut ExecSetup, cfg: &UnitCfg, user: Option<&(u32, u32, Vec<u32>)>) -> Result<(), String> {
    if let Some(ids) = user { s.set_user(ids.clone()); }
    s.ambient_caps = cfg.ambient_caps();
    s.nice = cfg.nice;
    s.oom_score_adj = cfg.oom_score_adj.unwrap_or(crate::exec::DEFAULT_OOM_SCORE_ADJ);
    s.umask = cfg.umask;
    s.rlimits = cfg.rlimits.clone();
    if cfg.kind != Kind::Target {
        let cg_dir = format!("/sys/fs/cgroup/system.slice/{}.service", cfg.name);
        if sys::mkdir(cg_dir.as_bytes(), 0o755).is_ok() || sys::stat(cg_dir.as_bytes()).is_ok() {
            s.set_cgroup_procs(&format!("{cg_dir}/cgroup.procs"));
        }
    }
    s.set_chdir(cfg.chdir.as_deref())
}

impl Manager {
    pub fn new(cfg: GlobalCfg, t0: u64) -> sys::Res<Manager> {
        Self::new_with(cfg, t0, RunPaths::system())
    }

    pub fn new_with(cfg: GlobalCfg, t0: u64, rt: RunPaths) -> sys::Res<Manager> {
        let devnull = sys::open(b"/dev/null", sys::o::RDWR, 0)?;
        let console = if rt.user { 2 } else { sys::open(b"/dev/console", sys::o::WRONLY | sys::o::NOCTTY | sys::o::NONBLOCK, 0).unwrap_or(1) };
        let epfd = sys::epoll_create()?;
        let mut mask = sys::sigbit(sys::SIGCHLD) | sys::sigbit(sys::SIGINT) | sys::sigbit(sys::SIGPWR);
        if rt.user { mask |= sys::sigbit(sys::SIGTERM) | sys::sigbit(sys::SIGHUP); }
        sys::sigprocmask(sys::SIG_BLOCK, mask)?;
        let sigfd = sys::signalfd(mask)?;

        let arena = MmapBuf::new(ARENA_TOTAL)?;
        let (fds, inbuf, outbuf, reply) = (
            arena.region(ARENA_FDS_OFF, ARENA_FDS_LEN),
            arena.region(ARENA_INBUF_OFF, ARENA_INBUF_LEN),
            arena.region(ARENA_OUTBUF_OFF, ARENA_OUTBUF_LEN),
            arena.region(ARENA_REPLY_OFF, ARENA_REPLY_LEN),
        );
        let mut m = Manager {
            cfg, rt, wd_fd: -1, wd_next_ns: 0, wd_retry_until: 0, virt: Virt::Unknown, bind_depth: 0,
            units: Vec::new(), order: Vec::new(), cyclic: Vec::new(), pids: PidMap::with_capacity(16),
            arena, fds, epfd, sigfd, devnull, console, selflog: None, ctl: None,
            inbuf, outbuf, reply, partial_slab: MmapBuf::empty(), pending: Vec::new(),
            live: 0, starting: 0, groups_stopping: 0, active_timers: 0, active_hooks: 0,
            t0, boot_done: None, shutdown: None, stats: Stats::default(), rescue: false,
            owner: sys::geteuid(), silent: false, notify_dir_ready: false,
            cli: crate::boot::Cmdline::default(), log_flushed: 0, selflog_written: 0,
        };
        m.fd_register(sigfd, FD_SIGNAL, 0, sys::EPOLIN)?;
        Ok(m)
    }

    // ------------------------------------------------------------ descriptors

    #[inline]
    fn set_fd_slot(&mut self, fd: usize, val: FdKind) {
        if let Some(slot) = self.fds.get_mut(fd * 4..fd * 4 + 4) {
            slot.copy_from_slice(&val.pack().to_ne_bytes());
        }
    }

    pub(crate) fn fd_register(&mut self, fd: RawFd, kind: u8, unit: u32, events: u32) -> sys::Res<()> {
        if fd >= 0 && (fd as usize) < MAX_FDS && sys::epoll_ctl(self.epfd, sys::EPOLL_CTL_ADD, fd, EpollEvent { events, data: fd as u64 }).is_ok() {
            self.set_fd_slot(fd as usize, FdKind { kind, unit });
            Ok(())
        } else {
            sys::close_quiet(fd);
            Err(sys::Errno::NFILE)
        }
    }

    pub(crate) fn fd_close(&mut self, fd: RawFd) {
        if fd >= 0 && (fd as usize) < MAX_FDS {
            let _ = sys::epoll_ctl(self.epfd, sys::EPOLL_CTL_DEL, fd, EpollEvent { events: 0, data: 0 });
            self.set_fd_slot(fd as usize, FdKind { kind: FD_FREE, unit: 0 });
        }
        sys::close_quiet(fd);
    }

    #[inline]
    pub(crate) fn fd_kind(&self, fd: RawFd) -> FdKind {
        if fd >= 0 && (fd as usize) < MAX_FDS {
            if let Some(slot) = self.fds.get(fd as usize * 4..fd as usize * 4 + 4) {
                return FdKind::unpack(u32::from_ne_bytes([slot[0], slot[1], slot[2], slot[3]]));
            }
        }
        FdKind { kind: FD_FREE, unit: 0 }
    }

    pub(crate) fn set_timer(&mut self, idx: u32, val: Option<(Timer, u64)>) {
        let Some(u) = self.units.get_mut(idx as usize) else { return };
        bump_count(&mut self.active_timers, u.timer.is_some(), val.is_some());
        u.timer = val;
    }

    pub(crate) fn take_timer(&mut self, idx: u32) -> Option<(Timer, u64)> {
        let u = self.units.get_mut(idx as usize)?;
        let prev = u.timer.take();
        if prev.is_some() { self.active_timers = self.active_timers.saturating_sub(1); }
        prev
    }

    pub(crate) fn set_hook_deadline(&mut self, idx: u32, deadline: u64) {
        let Some(u) = self.units.get_mut(idx as usize) else { return };
        bump_count(&mut self.active_hooks, u.hook_deadline != 0, deadline != 0);
        u.hook_deadline = deadline;
    }

    // ---------------------------------------------------------------- logging

    fn log_line(&mut self, prefix: &str, bytes: &[u8], to_console: bool, ensure_selflog: bool) {
        let mut line = [0u8; 700];
        let mut out = Out::new(&mut line);
        out.push_str(prefix);
        out.push_bytes(bytes);
        out.push_str("\n");
        let text = out.as_bytes();
        if to_console { let _ = sys::write_all(self.console, text); }
        if ensure_selflog && self.selflog.is_none() { self.open_selflog(); }
        self.selflog_write(text);
    }

    pub(crate) fn debug(&mut self, bytes: &[u8]) {
        if self.cfg.debug { self.log_line("debug: ", bytes, false, false); }
    }

    pub(crate) fn info(&mut self, bytes: &[u8]) {
        if !self.silent { self.log_line("graninit: ", bytes, !self.cfg.quiet, false); }
    }

    pub(crate) fn error(&mut self, bytes: &[u8]) {
        if !self.silent { self.log_line("graninit: ", bytes, true, true); }
    }

    pub(crate) fn selflog_write(&mut self, text: &[u8]) {
        let Some(fd) = self.selflog else { return };
        if sys::write_all(fd, text).is_ok() {
            self.selflog_written += text.len() as u64;
            if self.cfg.debug && !self.rt.user {
                let _ = sys::fdatasync(fd);
            }
        }
        if self.selflog_written > self.cfg.log_max_bytes {
            let mut path = [0u8; 512];
            let n = self.log_path("graninit", &mut path);
            if let Some(fd) = self.selflog.take() { sys::close_quiet(fd); }
            crate::supervise::rotate_files(&path[..n], self.cfg.log_keep);
            self.selflog_written = 0;
            self.open_selflog();
        }
    }

    fn log_path(&self, stem: &str, buf: &mut [u8; 512]) -> usize {
        let mut out = Out::new(buf);
        out.push_str(self.cfg.log_dir.trim_end_matches('/'));
        out.byte(b'/');
        out.push_str(stem);
        out.push_str(".log");
        out.len()
    }

    pub(crate) fn unit_log_path(&self, idx: u32, buf: &mut [u8; 512]) -> usize {
        self.log_path(&self.units[idx as usize].cfg.name, buf)
    }

    pub(crate) fn open_selflog(&mut self) {
        if self.selflog.is_some() || self.silent || self.shutdown.as_ref().is_some_and(|s| s.phase == crate::shutdown::Phase::Final) {
            return;
        }
        let mut path_buf = [0u8; 512];
        let n = self.log_path("graninit", &mut path_buf);
        let path = &path_buf[..n];
        let flags = sys::o::WRONLY | sys::o::CREAT | sys::o::APPEND;
        match sys::open(path, flags, 0o640) {
            Ok(fd) => self.selflog = Some(fd),
            Err(sys::Errno::NOENT) => {
                let _ = sys::mkdirs(self.cfg.log_dir.as_bytes(), 0o755);
                self.selflog = sys::open(path, flags, 0o640).ok();
            }
            Err(_) => {}
        }
        if let Some(fd) = self.selflog {
            self.selflog_written = sys::fstat(fd).map(|s| s.size).unwrap_or(0);
        }
    }

    // ------------------------------------------------------------------ load

    fn load_units(&self, errors: &mut Vec<String>) -> loader::Loaded {
        let masks: Vec<String> = (0..self.cli.mask_count()).map(|i| self.cli.mask(i).to_string()).collect();
        let opts = LoadOpts { overrides: Some(&self.rt.overrides), masks: &masks };
        loader::load_with(&self.cfg.services_dirs, &opts, errors)
    }

    fn default_env_block(&self) -> Result<Rc<EnvBlock>, String> {
        let mut env = self.cfg.env.clone();
        if !env.iter().any(|(k, _)| k == "PATH") {
            env.insert(0, ("PATH".to_string(), DEFAULT_PATH.to_string()));
        }
        EnvBlock::new(&env)
    }

    fn load_and_build_units(&mut self, allow_sulogin: bool, errors: &mut Vec<String>) -> (Vec<Unit>, Vec<u32>, Vec<u32>) {
        let loaded = self.load_units(errors);
        let mut cfgs = loaded.units;
        let n_user = cfgs.len();
        if !self.rt.user {
            loader::add_gettys(&self.cfg.getty, &mut cfgs);
            if !cfgs.iter().any(|u| u.name == "rescue-sh") {
                let mut c = UnitCfg::new("rescue-sh", "built-in");
                c.tty = Some("/dev/console".to_string());
                let prog = if allow_sulogin && (self.rescue || n_user == 0) { find_sulogin().unwrap_or("/bin/sh") } else { "/bin/sh" };
                c.exec = vec![prog.to_string()];
                c.boot = false;
                c.rescue = true;
                c.env.push(("PS1".to_string(), "graninit rescue# ".to_string()));
                cfgs.push(c);
            }
        }
        let mut order = loaded.order;
        order.extend(n_user as u32..cfgs.len() as u32);
        let shared_env = self.default_env_block().unwrap_or_else(|e| {
            errors.push(e);
            EnvBlock::new(&[("PATH".to_string(), DEFAULT_PATH.to_string())]).unwrap()
        });
        let mut units = Vec::with_capacity(cfgs.len());
        for cfg in cfgs {
            let name = cfg.name.clone();
            match self.build_unit(cfg, &shared_env) {
                Ok(unit) => units.push(unit),
                Err(e) => {
                    errors.push(e);
                    let mut c = UnitCfg::new(&name, "built-in");
                    c.boot = false;
                    let mut unit = Unit::new(c);
                    unit.state = State::Failed;
                    unit.last = Last::Invalid;
                    units.push(unit);
                }
            }
        }
        (units, order, loaded.cyclic)
    }

    fn finalize_units(&mut self, units: &mut [Unit], cyclic: &[u32], skip_running: bool) -> usize {
        let edges = link_units(units);
        if !self.silent && !self.rt.user {
            for u in units.iter_mut() { u.cfg.shed_boot_only(); }
        }
        for &idx in cyclic {
            if let Some(unit) = units.get_mut(idx as usize) {
                if !skip_running || unit.pid == 0 {
                    unit.state = State::Failed;
                    unit.last = Last::Cycle;
                }
            }
        }
        edges
    }

    /// Reads the configuration and prepares every unit. Returns the problems.
    pub fn load(&mut self, rescue: bool) -> Vec<String> {
        self.rescue = rescue;
        if !self.silent && (!self.cfg.quiet || self.cfg.debug) { self.open_selflog(); }
        let mut errors = Vec::new();
        let (mut units, order, cyclic) = self.load_and_build_units(true, &mut errors);
        let mut logged_slots: u32 = 0;
        for u in &mut units {
            if u.last != Last::Invalid && u.cfg.logs_output() {
                u.partial_slot = logged_slots;
                logged_slots += 1;
            }
        }
        self.partial_slab = MmapBuf::new(logged_slots as usize * PARTIAL_CAP).unwrap_or_else(|_| MmapBuf::empty());
        let edges = self.finalize_units(&mut units, &cyclic, false);
        self.pending = Vec::with_capacity(edges + units.len().max(64));
        self.pids = PidMap::with_capacity(units.len() + 16);
        self.cyclic = cyclic;
        self.units = units;
        if !self.silent {
            self.prepare_sockets();
        }
        self.detect_virt_if_needed();
        self.order = order;
        for e in &errors { self.error(e.as_bytes()); }
        errors
    }

    /// Rebuilds `ExecSetup` for stopped user units after `set-env` / `unset-env`
    /// so dynamically activated portals/apps inherit `WAYLAND_DISPLAY`, etc.
    pub fn refresh_user_env(&mut self) {
        if !self.rt.user { return; }
        let shared = Rc::new(EnvBlock::new(&self.rt.inherited_env).unwrap_or_else(|_| EnvBlock::new(&[]).unwrap()));
        for i in 0..self.units.len() {
            if self.units[i].pid != 0 || self.units[i].cfg.kind == Kind::Target || self.units[i].cfg.exec.is_empty() {
                continue;
            }
            let cfg = self.units[i].cfg.clone();
            if let Ok(rebuilt) = self.build_unit(cfg, &shared) {
                self.units[i].setup = rebuilt.setup;
            }
        }
    }

    fn build_unit(&mut self, mut cfg: UnitCfg, shared_env: &Rc<EnvBlock>) -> Result<Unit, String> {
        let name = cfg.name.clone();
        if cfg.masked {
            let mut u = Unit::new(cfg);
            u.state = State::Failed;
            u.last = Last::Masked;
            return Ok(u);
        }
        if cfg.kind == Kind::Target { return Ok(Unit::new(cfg)); }
        // Expand `%t` to `/run` (system) or `$XDG_RUNTIME_DIR` (`--user`).
        let rt_base = if self.rt.user {
            self.rt.inherited_env.iter().rev().find(|(k, _)| k == "XDG_RUNTIME_DIR")
                .map(|(_, v)| v.as_str()).unwrap_or("/run")
        } else {
            "/run"
        };
        if let Some(ex) = cfg.extra.as_mut() {
            for d in &mut ex.create_dirs {
                if let Some(rest) = d.strip_prefix("%t/") { *d = format!("{rt_base}/{rest}"); }
            }
            for s in &mut ex.sockets {
                if let crate::config::SockAddr::Path(p) = &mut s.addr {
                    if let Some(rest) = p.strip_prefix("%t/") { *p = format!("{rt_base}/{rest}"); }
                }
            }
        }
        if !cfg.create_dirs().is_empty() { cfg.normalize_create_dirs(crate::config::run_alias_holds); }
        let mut u = Unit::new(cfg);
        if let Some(tty) = u.cfg.tty.clone() {
            u.tty_path = Some(if tty.starts_with('/') { tty.into_bytes() } else { format!("/dev/{tty}").into_bytes() });
        }

        let has_sockets = !u.cfg.sockets().is_empty();
        let wd_ms = u.cfg.watchdog_ms();
        let needs_custom_env = !self.rt.inherited_env.is_empty() || !u.cfg.env.is_empty() || !u.cfg.env_file.is_empty() || u.cfg.ready == Ready::Notify || has_sockets || wd_ms > 0;
        let mut hook_env: Option<Rc<EnvBlock>> = None;
        let env_block = if needs_custom_env {
            let mut env = self.rt.inherited_env.clone();
            for (k, v) in &self.cfg.env {
                if let Some(pos) = env.iter().position(|(ek, _)| ek == k) { env[pos].1 = v.clone(); } else { env.push((k.clone(), v.clone())); }
            }
            if !u.cfg.env_file.is_empty() {
                crate::builtins::load_env_files(&u.cfg.env_file, &mut env).map_err(|e| format!("{name}: {e}"))?;
            }
            for (k, v) in &u.cfg.env {
                if let Some(pos) = env.iter().position(|(ek, _)| ek == k) { env[pos].1 = v.clone(); } else { env.push((k.clone(), v.clone())); }
            }
            if !env.iter().any(|(k, _)| k == "PATH") { env.insert(0, ("PATH".to_string(), DEFAULT_PATH.to_string())); }
            if u.cfg.ready == Ready::Notify || wd_ms > 0 {
                let path = format!("{}/{name}", self.rt.notify);
                env.push(("NOTIFY_SOCKET".to_string(), path.clone()));
                u.notify_path = Some(path.into_bytes());
            }
            if has_sockets || wd_ms > 0 {
                hook_env = Some(EnvBlock::new(&env).map_err(|e| format!("{name}: {e}"))?);
                if has_sockets {
                    env.push(("LISTEN_FDS".to_string(), u.cfg.sockets().len().to_string()));
                    let names: Vec<&str> = u.cfg.sockets().iter().map(|s| s.name.as_str()).collect();
                    env.push(("LISTEN_FDNAMES".to_string(), names.join(":")));
                }
                if wd_ms > 0 { env.push(("WATCHDOG_USEC".to_string(), (wd_ms * 1000).to_string())); }
                EnvBlock::new_with_pids(&env, has_sockets, wd_ms > 0).map_err(|e| format!("{name}: {e}"))?
            } else {
                EnvBlock::new(&env).map_err(|e| format!("{name}: {e}"))?
            }
        } else {
            Rc::clone(shared_env)
        };

        let path_env = || -> String {
            u.cfg.env.iter().chain(self.cfg.env.iter()).find(|(k, _)| k == "PATH").map_or(DEFAULT_PATH.to_string(), |(_, v)| v.clone())
        };
        let resolve = |argv: &mut Vec<String>, path_env: &dyn Fn() -> String| {
            if let Some(prog) = argv.first_mut() {
                if !prog.contains('/') {
                    if let Some(found) = crate::paths::which(prog, &path_env()) { *prog = found; }
                }
            }
        };
        let mut owned: Option<Vec<String>> = None;
        if let Some(builtin) = u.cfg.builtin.as_ref().filter(|b| b.uses_helper()) {
            if let Some(mut argv) = crate::builtins::helper_argv(builtin, "", "") {
                let helper = builtin.helper_name().unwrap_or("?");
                argv[0] = match u.cfg.program() {
                    Some(p) => p.to_string(),
                    None => crate::paths::find("", &[helper])
                        .ok_or_else(|| format!("{name}: {helper} not found; install it or set program = \"/path/to/{helper}\""))?,
                };
                owned = Some(argv);
            }
        } else if u.cfg.exec.first().is_some_and(|p| !p.contains('/')) {
            let mut argv = u.cfg.exec.clone();
            resolve(&mut argv, &path_env);
            owned = Some(argv);
        }
        let exec: &[String] = owned.as_deref().unwrap_or(&u.cfg.exec);
        if !exec.is_empty() {
            u.setup = Some(ExecSetup::with_env(exec, Rc::clone(&env_block)).map_err(|e| format!("{name}: {e}"))?);
        }
        if let Some(mut stop) = u.cfg.exec_stop.clone() {
            resolve(&mut stop, &path_env);
            u.setup_stop = Some(ExecSetup::with_env(&stop, Rc::clone(&env_block)).map_err(|e| format!("{name}: exec_stop: {e}"))?);
        }
        let user_ids = match u.cfg.user.as_deref() {
            Some(user) => Some(crate::builtins::resolve_user(user, u.cfg.group.as_deref()).map_err(|e| format!("{name}: {e}"))?),
            None => None,
        };
        if let Some(setup) = u.setup.as_mut() {
            apply_unit_exec_attrs(setup, &u.cfg, user_ids.as_ref()).map_err(|e| format!("{name}: {e}"))?;
        }
        if !u.cfg.exec_pre().is_empty() || !u.cfg.exec_post().is_empty() || u.cfg.exec_reload().is_some() {
            let mk = |argv: &Vec<String>, what: &str| -> Result<(ExecSetup, bool), String> {
                let mut argv = argv.clone();
                let mut ignore = false;
                if let Some(p) = argv.first_mut() {
                    if let Some(rest) = p.strip_prefix('-') { *p = rest.to_string(); ignore = true; }
                }
                resolve(&mut argv, &path_env);
                let mut s = ExecSetup::with_env(&argv, hook_env.clone().unwrap_or_else(|| Rc::clone(&env_block))).map_err(|e| format!("{name}: {what}: {e}"))?;
                if u.setup.is_some() {
                    apply_unit_exec_attrs(&mut s, &u.cfg, user_ids.as_ref()).map_err(|e| format!("{name}: {what}: {e}"))?;
                }
                Ok((s, ignore))
            };
            let mut hooks = Hooks::default();
            for argv in u.cfg.exec_pre() { hooks.pre.push(mk(argv, "exec_pre")?); }
            for argv in u.cfg.exec_post() { hooks.post.push(mk(argv, "exec_post")?); }
            if let Some(argv) = u.cfg.exec_reload() { hooks.reload = Some(mk(argv, "exec_reload")?.0); }
            u.hooks = Some(alloc::boxed::Box::new(hooks));
        }
        Ok(u)
    }

    // ------------------------------------------------------------------ boot

    fn next_trigger(&self, idx: u32, now_boot: u64) -> Option<(Timer, u64)> {
        let u = &self.units[idx as usize];
        if let Some(spec) = u.cfg.cron {
            spec.next_after(time::realtime_ns()).map(|next_real| (Timer::Cron, next_real as u64))
        } else {
            u.cfg.every_ns.map(|interval| (Timer::Scheduled, now_boot.saturating_add(interval)))
        }
    }

    pub(crate) fn arm_schedule(&mut self, idx: u32, now_boot: u64) {
        match self.next_trigger(idx, now_boot) {
            Some(t) => {
                self.set_timer(idx, Some(t));
                self.set_state(idx, State::Scheduled);
            }
            None if self.units[idx as usize].cfg.cron.is_some() => {
                self.units[idx as usize].want = false;
                self.set_state(idx, State::Dead);
            }
            None => {}
        }
    }

    pub(crate) fn rearm_schedule(&mut self, idx: u32, now_boot: u64) {
        let t = self.next_trigger(idx, now_boot);
        self.set_timer(idx, t);
    }

    pub fn start_boot_set(&mut self) {
        self.start_boot_set_with(false);
    }

    pub fn start_boot_set_with(&mut self, defer_protect: bool) {
        let boot_now = time::now_ns();
        let order = core::mem::take(&mut self.order);
        let cyclic = core::mem::take(&mut self.cyclic);
        let has_cyclic = !cyclic.is_empty();
        let is_cyclic = if has_cyclic {
            let mut v = alloc::vec![false; self.units.len()];
            for &c in &cyclic {
                if let Some(slot) = v.get_mut(c as usize) { *slot = true; }
            }
            v
        } else {
            Vec::new()
        };
        let mut any = false;
        for &idx in order.iter().rev() {
            if has_cyclic && is_cyclic[idx as usize] { continue; }
            let u = &self.units[idx as usize];
            let wanted = if self.rescue { u.cfg.rescue } else { u.cfg.boot };
            let scheduled_deferred = u.is_scheduled() && !u.cfg.on_boot;
            if wanted {
                any = true;
                if scheduled_deferred {
                    self.units[idx as usize].want = true;
                    self.units[idx as usize].last = Last::None;
                    self.arm_schedule(idx, boot_now);
                } else if !self.units[idx as usize].socks.is_empty() && self.units[idx as usize].cfg.on_demand() && self.units[idx as usize].state == State::Dead {
                    self.set_state(idx, State::Listening);
                } else {
                    self.request_start(idx);
                }
            }
        }
        if !self.rescue {
            let asked = if self.cli.unit().is_empty() || matches!(self.cli.unit(), "rescue" | "rescue.target" | "single") {
                self.cfg.default_target.clone()
            } else {
                Some(self.cli.unit().to_string())
            };
            if let Some(name) = asked {
                match self.units.iter().position(|u| u.cfg.name == name) {
                    Some(i) if !self.units[i].cfg.masked => { any = true; self.request_start(i as u32); }
                    _ => say!(self, error, "target '{name}' (graninit.unit= or default_target) is not a unit that can be started"),
                }
            }
        }
        if !any {
            if let Some(i) = self.units.iter().position(|u| u.cfg.name == "rescue-sh") {
                self.request_start(i as u32);
            }
        }
        let mut bp = SpawnPool::new_boot(defer_protect).ok().map(|pool| BootPool {
            pool, fails: Vec::new(), deferred_pipes: [(0, 0); 64], n_deferred_pipes: 0, boot_now,
        });
        self.flush_pending_pool(bp.as_mut());
        if let Some(mut bp) = bp {
            for &(r, uidx) in &bp.deferred_pipes[..bp.n_deferred_pipes] {
                if sys::set_pipe_nonblocking(r).is_err() || self.fd_register(r, FD_OUTPUT, uidx, sys::EPOLIN).is_err() {
                    if self.units[uidx as usize].out_fd == Some(r) { self.units[uidx as usize].out_fd = None; }
                    sys::close_quiet(r);
                }
            }
            bp.pool.drain(&mut |u, pid, e| bp.fails.push((u, pid, e)));
            let fails = bp.fails;
            drop(bp.pool);
            for idx in 0..self.units.len() as u32 { self.check_oom_error(idx); }
            if !fails.is_empty() {
                for (u, pid, e) in fails { self.handle_async_spawn_fail(u, pid, e); }
                self.flush_pending();
            }
        }
        self.order = order;
        self.cyclic = cyclic;
    }

    fn relisten_delay(&mut self, idx: u32) -> u64 {
        let now = time::now_ns();
        let u = &mut self.units[idx as usize];
        if u.started_at != 0 && now.saturating_sub(u.started_at) < ms(u.cfg.settle_ms) {
            u.burst = u.burst.saturating_add(1);
        } else {
            u.burst = 0;
        }
        let over = u.burst.saturating_sub(u.cfg.burst);
        if over == 0 { return 0; }
        (ms(u.cfg.backoff_ms) << (over - 1).min(20)).min(ms(u.cfg.max_backoff_ms))
    }

    pub(crate) fn set_state(&mut self, idx: u32, state: State) {
        let unit = &mut self.units[idx as usize];
        let was = unit.state;
        let was_open = matches!(was, State::Waiting | State::Starting);
        let is_open = matches!(state, State::Waiting | State::Starting);
        unit.state = state;
        if state == State::Active && was != State::Active && unit.ready_at == 0 {
            unit.ready_at = time::now_ns();
        }
        bump_count(&mut self.starting, was_open, is_open);
        if self.starting == 0 && self.boot_done.is_none() {
            self.boot_done = Some(time::now_ns());
        }
        if !self.units[idx as usize].socks.is_empty() {
            if state == State::Listening { self.watch_socks(idx, true); } else if was == State::Listening { self.watch_socks(idx, false); }
            if state == State::Dead && self.units[idx as usize].cfg.on_demand() && self.units[idx as usize].last != Last::ConditionSkipped && self.shutdown.is_none() {
                let delay = self.relisten_delay(idx);
                self.set_state(idx, State::Listening);
                if delay > 0 {
                    self.watch_socks(idx, false);
                    self.set_timer(idx, Some((Timer::Relisten, time::now_ns() + delay)));
                }
                return;
            }
        }
        if state == State::Active && self.units[idx as usize].pid != 0 {
            let wd = self.units[idx as usize].cfg.watchdog_ms();
            if wd > 0 { self.set_timer(idx, Some((Timer::Watchdog, time::now_ns() + wd * 1_000_000))); }
        }
        if !self.units[idx as usize].bound_by.is_empty()
            && matches!(state, State::Dead | State::Stopping | State::Failed)
            && matches!(was, State::Active | State::Starting | State::Waiting)
            && self.shutdown.is_none()
            && self.bind_depth < 8
        {
            self.bind_depth += 1;
            let restarting = self.units[idx as usize].restart_after_stop;
            for k in 0..self.units[idx as usize].bound_by.len() {
                let b = self.units[idx as usize].bound_by[k];
                if matches!(self.units[b as usize].state, State::Active | State::Starting | State::Waiting) {
                    self.request_stop(b, restarting);
                }
            }
            self.bind_depth -= 1;
        }
    }

    pub(crate) fn request_start(&mut self, idx: u32) {
        let u = &self.units[idx as usize];
        if u.cfg.masked || (u.socks.is_empty() && !u.cfg.sockets().is_empty() && u.cfg.kind != Kind::Target) {
            return;
        }
        match u.state {
            State::Dead | State::Failed | State::Listening => {
                self.units[idx as usize].want = true;
                self.units[idx as usize].last = Last::None;
                self.set_state(idx, State::Waiting);
                self.pending.push(idx);
            }
            State::Waiting | State::Scheduled if u.pid == 0 => {
                self.units[idx as usize].want = true;
                self.set_timer(idx, None);
                self.set_state(idx, State::Waiting);
                self.pending.push(idx);
            }
            State::Waiting | State::Scheduled | State::Starting | State::Active => self.units[idx as usize].want = true,
            State::Stopping => {
                self.units[idx as usize].want = true;
                self.units[idx as usize].restart_after_stop = true;
            }
        }
        for k in 0..self.units[idx as usize].needs.len() {
            let d = self.units[idx as usize].needs[k];
            if self.units[d as usize].state == State::Dead { self.request_start(d); }
        }
        for k in 0..self.units[idx as usize].wants.len() {
            let d = self.units[idx as usize].wants[k];
            if self.units[d as usize].state == State::Dead && !self.units[d as usize].cfg.masked { self.request_start(d); }
        }
    }

    pub(crate) fn request_stop(&mut self, idx: u32, restart: bool) {
        self.cancel_hook(idx);
        if self.units[idx as usize].stop_pgid != 0 {
            let u = &mut self.units[idx as usize];
            u.want = restart;
            u.restart_after_stop = restart;
            return;
        }
        let now = time::now_ns();
        let (stop_signal, stop_timeout) = (self.units[idx as usize].cfg.stop_signal, self.units[idx as usize].cfg.stop_timeout_ms);
        self.set_timer(idx, None);
        let unit = &mut self.units[idx as usize];
        unit.want = restart;
        unit.restart_after_stop = false;
        match unit.state {
            State::Dead | State::Failed | State::Listening => {
                if restart { self.request_start(idx); }
            }
            State::Waiting | State::Scheduled if unit.pid == 0 => {
                self.close_notify(idx);
                if restart {
                    self.set_state(idx, State::Waiting);
                    self.pending.push(idx);
                } else {
                    self.set_state(idx, State::Dead);
                }
            }
            State::Starting | State::Active | State::Stopping if unit.pid == 0 => {
                if !restart && self.shutdown.is_none() {
                    unit.completed = false;
                    self.set_state(idx, State::Dead);
                } else if restart {
                    unit.completed = false;
                    self.set_state(idx, State::Waiting);
                    self.pending.push(idx);
                }
            }
            State::Waiting | State::Scheduled | State::Starting | State::Active | State::Stopping => {
                if restart { unit.restart_after_stop = true; }
                if unit.state != State::Stopping {
                    self.signal_unit(idx, stop_signal);
                    self.set_state(idx, State::Stopping);
                    self.set_timer(idx, Some((Timer::Kill, now + ms(stop_timeout))));
                }
            }
        }
    }

    pub(crate) fn signal_unit(&mut self, idx: u32, sig: i32) {
        let u = &self.units[idx as usize];
        if u.pid <= 0 { return; }
        let sent = match u.cfg.kill_mode {
            KillMode::Process => sys::kill(u.pid, sig).is_ok(),
            KillMode::Group => sys::kill_group(u.pid, sig).is_ok(),
            KillMode::Mixed => if sig == sys::SIGKILL { sys::kill_group(u.pid, sig).is_ok() } else { sys::kill(u.pid, sig).is_ok() },
        };
        if sent { self.stats.signals += 1; }
    }

    pub(crate) fn flush_pending(&mut self) {
        self.flush_pending_pool(None);
    }

    fn flush_pending_pool(&mut self, mut pool: Option<&mut BootPool>) {
        while let Some(idx) = self.pending.pop() {
            self.try_start(idx, pool.as_deref_mut());
        }
    }

    fn try_start(&mut self, idx: u32, pool: Option<&mut BootPool>) {
        if self.units[idx as usize].state != State::Waiting || !self.units[idx as usize].want {
            return;
        }
        for k in 0..self.units[idx as usize].needs.len() {
            let d = self.units[idx as usize].needs[k];
            match self.units[d as usize].state {
                State::Active | State::Listening => {}
                State::Dead if self.units[d as usize].last == Last::ConditionSkipped => {}
                State::Failed => { self.fail(idx, Last::Dependency(d)); return; }
                _ => return,
            }
        }
        for k in 0..self.units[idx as usize].after.len() {
            let d = self.units[idx as usize].after[k];
            if !self.units[d as usize].state.is_settled() { return; }
        }
        if self.units[idx as usize].cfg.has_conditions() && !self.conditions_hold(idx) {
            let u = &mut self.units[idx as usize];
            u.last = Last::ConditionSkipped;
            u.want = false;
            self.set_state(idx, State::Dead);
            say!(self, debug, "{}: condition not met, skipped", self.units[idx as usize].cfg.name);
            self.wake_dependents(idx);
            return;
        }
        if !self.units[idx as usize].conflicts.is_empty() {
            let mut blocked = false;
            for k in 0..self.units[idx as usize].conflicts.len() {
                let c = self.units[idx as usize].conflicts[k];
                if matches!(self.units[c as usize].state, State::Active | State::Starting | State::Waiting | State::Scheduled) {
                    say!(self, info, "{}: stopping {}, which conflicts with it", self.units[idx as usize].cfg.name, self.units[c as usize].cfg.name);
                    self.request_stop(c, false);
                }
                blocked |= !matches!(self.units[c as usize].state, State::Dead | State::Failed);
            }
            if blocked { return; }
        }
        if self.units[idx as usize].cfg.kind != Kind::Target && self.units[idx as usize].hooks.as_ref().is_some_and(|h| !h.pre.is_empty()) && self.units[idx as usize].hook == Hook::None {
            self.units[idx as usize].last = Last::None;
            self.set_state(idx, State::Starting);
            self.run_hook(idx, Hook::Pre(0));
            return;
        }
        if self.units[idx as usize].cfg.kind == Kind::Target {
            let u = &mut self.units[idx as usize];
            u.last = Last::None;
            u.started_at = time::now_ns();
            u.completed = true;
            self.set_state(idx, State::Active);
            self.wake_dependents(idx);
        } else if self.units[idx as usize].cfg.builtin.is_some() && self.units[idx as usize].setup.is_none() {
            self.run_builtin(idx);
        } else {
            let u = &self.units[idx as usize];
            let can_pool = u.dependents.is_empty() || u.cfg.kind == Kind::Oneshot || matches!(u.cfg.ready, Ready::Notify | Ready::Dbus);
            self.spawn_unit(idx, pool, can_pool);
        }
    }

    fn run_builtin(&mut self, idx: u32) {
        let result = match self.units[idx as usize].cfg.builtin.as_ref() {
            Some(Builtin::Hostname) => crate::builtins::hostname(b"/etc/hostname"),
            Some(Builtin::Sysctl) => crate::builtins::sysctl_all().map(|(applied, problems)| {
                for p in &problems { self.error(p.as_bytes()); }
                say!(self, info, "applied {applied} sysctl settings");
            }),
            Some(Builtin::LinkUp(dev)) => crate::builtins::link_up(dev.as_bytes()),
            Some(Builtin::RemountRw) => {
                let r = crate::builtins::remount_rw();
                if r.is_ok() { self.open_selflog(); }
                r
            }
            Some(b @ (Builtin::Fstab | Builtin::FstabRoot)) => crate::builtins::mount_fstab_scoped(
                b"/etc/fstab",
                crate::builtins::FsckIo { stdin: self.devnull, out: self.console },
                if *b == Builtin::Fstab { crate::builtins::Scope::All } else { crate::builtins::Scope::RootOnly },
                None,
            ).map(|(mounted, problems)| {
                self.open_selflog();
                for p in &problems { self.error(p.as_bytes()); }
                say!(self, info, "mounted {mounted} fstab entries");
            }),
            Some(Builtin::Modules | Builtin::VconsoleKeymap | Builtin::VconsoleFont) => Ok(()),
            None => Err(sys::Errno::INVAL),
        };
        match result {
            Ok(()) => {
                let u = &mut self.units[idx as usize];
                u.last = Last::None;
                u.started_at = time::now_ns();
                u.completed = true;
                self.set_state(idx, State::Active);
                self.wake_dependents(idx);
            }
            Err(e) => self.fail(idx, Last::Builtin(e)),
        }
    }

    pub(crate) fn prepare_sockets(&mut self) {
        for idx in 0..self.units.len() {
            let u = &self.units[idx];
            if u.cfg.sockets().is_empty() || !u.socks.is_empty() || u.cfg.masked || u.last == Last::Invalid || u.cfg.kind == Kind::Target {
                continue;
            }
            let specs = u.cfg.sockets().to_vec();
            let mut fds = Vec::with_capacity(specs.len());
            let mut failed = None;
            for spec in &specs {
                match bind_socket(spec) {
                    Ok(fd) => fds.push(fd),
                    Err(e) => { failed = Some((spec.clone(), e)); break; }
                }
            }
            match failed {
                None => {
                    for spec in &specs {
                        if let crate::config::SockAddr::Path(target) = &spec.addr {
                            for link in &spec.symlinks {
                                let _ = ensure_parent_dir(link.as_bytes());
                                let _ = sys::unlink(link.as_bytes());
                                let _ = sys::symlink(target.as_bytes(), link.as_bytes());
                            }
                        }
                    }
                    self.units[idx].socks = fds;
                    if matches!(self.units[idx].last, Last::Socket(_)) {
                        self.units[idx].state = State::Dead;
                        self.units[idx].last = Last::None;
                    }
                }
                Some((spec, e)) => {
                    for fd in fds { sys::close_quiet(fd); }
                    let what = match &spec.addr {
                        crate::config::SockAddr::Path(p) => p.clone(),
                        crate::config::SockAddr::V4(a, port) => format!("{}.{}.{}.{}:{port}", a[0], a[1], a[2], a[3]),
                        crate::config::SockAddr::V6(_, port) => format!("[IPv6]:{port}"),
                    };
                    let name = self.units[idx].cfg.name.clone();
                    self.error(format!("{name}: cannot listen on {what}: {e}").as_bytes());
                    self.units[idx].state = State::Failed;
                    self.units[idx].last = Last::Socket(e);
                    self.units[idx].cfg.boot = false;
                    self.units[idx].cfg.rescue = false;
                }
            }
        }
    }

    pub(crate) fn watch_socks(&mut self, idx: u32, on: bool) {
        for k in 0..self.units[idx as usize].socks.len() {
            let fd = self.units[idx as usize].socks[k];
            if fd < 0 || (fd as usize) >= MAX_FDS { continue; }
            if on {
                let _ = sys::epoll_ctl(self.epfd, sys::EPOLL_CTL_ADD, fd, EpollEvent { events: sys::EPOLIN, data: fd as u64 });
                self.set_fd_slot(fd as usize, FdKind { kind: FD_SOCKET_ACT, unit: idx });
            } else {
                let _ = sys::epoll_ctl(self.epfd, sys::EPOLL_CTL_DEL, fd, EpollEvent { events: 0, data: 0 });
                self.set_fd_slot(fd as usize, FdKind { kind: FD_FREE, unit: 0 });
            }
        }
    }

    pub(crate) fn close_socks(&mut self, idx: u32) {
        self.watch_socks(idx, false);
        for fd in core::mem::take(&mut self.units[idx as usize].socks) { sys::close_quiet(fd); }
    }

    fn conditions_hold(&self, idx: u32) -> bool {
        let cfg = &self.units[idx as usize].cfg;
        for p in cfg.condition_path_exists() {
            let (negate, path) = match p.strip_prefix('!') { Some(rest) => (true, rest), None => (false, p.as_str()) };
            if sys::stat(path.as_bytes()).is_ok() == negate { return false; }
        }
        match cfg.condition_virtualization() {
            None => true,
            Some(crate::config::VirtCond::Any) => matches!(self.virt, Virt::Vm | Virt::Container),
            Some(crate::config::VirtCond::No) => self.virt == Virt::Hardware,
            Some(crate::config::VirtCond::Vm) => self.virt == Virt::Vm,
            Some(crate::config::VirtCond::Container) => self.virt == Virt::Container,
        }
    }

    fn detect_virt_if_needed(&mut self) {
        if self.virt == Virt::Unknown && self.units.iter().any(|u| u.cfg.condition_virtualization().is_some()) {
            self.virt = detect_virt();
        }
    }

    pub(crate) fn check_oom_error(&mut self, idx: u32) {
        let Some(err) = self.units[idx as usize].setup.as_ref().and_then(ExecSetup::take_oom_error) else { return };
        let configured = self.units[idx as usize].cfg.oom_score_adj;
        self.report_oom_error(idx, configured, err);
    }

    fn report_oom_error(&mut self, idx: u32, configured: Option<i32>, err: sys::Errno) {
        let loud = configured.is_some() || crate::boot::pid1_oom_protected();
        if !loud && !self.cfg.debug { return; }
        let mut buf = [0u8; 320];
        let mut out = Out::new(&mut buf);
        let name = self.units[idx as usize].cfg.name.as_str();
        let _ = match configured {
            Some(v) => core::fmt::Write::write_fmt(&mut out, format_args!("{name}: cannot set oom_score_adj to {v}: {err}")),
            None if loud => core::fmt::Write::write_fmt(&mut out, format_args!("{name}: cannot reset oom_score_adj to 0 ({err}); it keeps PID 1's OOM immunity")),
            None => core::fmt::Write::write_fmt(&mut out, format_args!("{name}: cannot reset oom_score_adj to 0: {err}")),
        };
        if loud { self.error(out.as_bytes()); } else { self.debug(out.as_bytes()); }
    }

    fn handle_async_spawn_fail(&mut self, idx: u32, pid: i32, err: SpawnError) {
        if self.pids.remove(pid).is_some() { self.live = self.live.saturating_sub(1); }
        if self.units[idx as usize].pid == pid { self.units[idx as usize].pid = 0; }
        self.close_output(idx);
        self.close_notify(idx);
        self.fail(idx, Last::Spawn(err));
    }

    pub(crate) fn spawn_unit(&mut self, idx: u32, mut pool: Option<&mut BootPool>, use_pool: bool) {
        let now = match pool.as_deref() { Some(bp) if use_pool => bp.boot_now, _ => time::now_ns() };
        let pooled = pool.is_some() && use_pool;
        self.close_output(idx);
        self.close_notify(idx);
        let mut fds: [(RawFd, RawFd); crate::exec::MAX_SPAWN_FDS] = [(0, 0); crate::exec::MAX_SPAWN_FDS];
        let mut nfds = 0;
        let mut close_after: [RawFd; 3] = [0; 3];
        let mut nclose = 0;
        let (mut ctty, mut pipe_read, mut notify_pair, mut notify_bound, mut failure) = (None, None, None, None, None);

        if let Some(tty) = self.units[idx as usize].tty_path.as_deref() {
            match sys::open(tty, sys::o::RDWR | sys::o::NOCTTY | sys::o::NONBLOCK, 0) {
                Ok(fd) => {
                    let _ = sys::set_nonblocking(fd, false);
                    ctty = Some(fd);
                    close_after[nclose] = fd;
                    nclose += 1;
                    for target in 0..3 { fds[nfds] = (fd, target); nfds += 1; }
                }
                Err(e) => failure = Some(Last::Tty(e)),
            }
        } else {
            fds[nfds] = (self.devnull, 0);
            nfds += 1;
            let out = match self.units[idx as usize].cfg.output {
                Output::Console => self.console,
                Output::Inherit => 1,
                Output::Null => self.devnull,
                Output::Log => {
                    let defer = pooled && pool.as_deref().is_some_and(|bp| bp.n_deferred_pipes < bp.deferred_pipes.len());
                    let pipe_res = if defer {
                        sys::pipe_cloexec().and_then(|[r, w]| if r >= 0 && (r as usize) < MAX_FDS { Ok([r, w]) } else { sys::close_quiet(r); sys::close_quiet(w); Err(sys::Errno::NFILE) })
                    } else {
                        sys::pipe_for_output().and_then(|[r, w]| self.fd_register(r, FD_OUTPUT, idx, sys::EPOLIN).map(|()| [r, w]))
                    };
                    match pipe_res {
                        Ok([r, w]) => { pipe_read = Some(r); w }
                        Err(e) => { failure = Some(Last::Spawn(SpawnError { stage: Stage::Internal, errno: e })); self.devnull }
                    }
                }
            };
            for target in 1..3 { fds[nfds] = (out, target); nfds += 1; }
            if pipe_read.is_some() { close_after[nclose] = out; nclose += 1; }
        }

        let has_socks = !self.units[idx as usize].socks.is_empty();
        for k in 0..self.units[idx as usize].socks.len().min(crate::config::MAX_SOCKETS) {
            fds[nfds] = (self.units[idx as usize].socks[k], 3 + k as RawFd);
            nfds += 1;
        }

        let wants_socket = self.units[idx as usize].cfg.ready == Ready::Notify || self.units[idx as usize].cfg.watchdog_ms() > 0;
        if failure.is_none() && wants_socket && (has_socks || self.units[idx as usize].cfg.ready != Ready::Notify) {
            notify_bound = self.bind_notify_socket(idx);
        } else if failure.is_none() && self.units[idx as usize].cfg.ready == Ready::Notify {
            match sys::pipe_for_output() {
                Ok([parent, child]) => {
                    if self.fd_register(parent, FD_NOTIFY, idx, sys::EPOLIN).is_err() {
                        sys::close_quiet(parent);
                        sys::close_quiet(child);
                        failure = Some(Last::Spawn(SpawnError { stage: Stage::Internal, errno: sys::Errno::NFILE }));
                    } else {
                        notify_pair = Some(parent);
                        notify_bound = self.bind_notify_socket(idx);
                        fds[nfds] = (child, 3);
                        nfds += 1;
                        close_after[nclose] = child;
                        nclose += 1;
                    }
                }
                Err(e) => failure = Some(Last::Spawn(SpawnError { stage: Stage::Internal, errno: e })),
            }
        }

        if failure.is_none() && !self.units[idx as usize].cfg.create_dirs().is_empty() {
            self.make_unit_dirs(idx);
        }

        let spawned = if failure.is_none() {
            match self.units[idx as usize].setup.as_ref() {
                Some(setup) => {
                    let (pool_spawn, pool_for_drain) = if use_pool { (pool.as_deref_mut(), None) } else { (None, pool.as_deref_mut()) };
                    let r = if let Some(bp) = pool_spawn {
                        let setup_ptr = setup as *const ExecSetup;
                        // SAFETY: `self.units` is fixed until `bp.pool.drain()` completes.
                        unsafe { bp.pool.spawn(idx, setup_ptr, &fds[..nfds], ctty, true, &mut |u, pid, e| bp.fails.push((u, pid, e))) }
                    } else {
                        if let Some(bp) = pool_for_drain {
                            if setup.oom_score_adj != crate::exec::DEFAULT_OOM_SCORE_ADJ {
                                bp.pool.drain(&mut |u, pid, e| bp.fails.push((u, pid, e)));
                            }
                        }
                        setup.spawn(&fds[..nfds], ctty, true)
                    };
                    match r { Ok(pid) => Some(pid), Err(e) => { failure = Some(Last::Spawn(e)); None } }
                }
                None => { failure = Some(Last::Spawn(SpawnError { stage: Stage::Internal, errno: sys::Errno::INVAL })); None }
            }
        } else {
            None
        };

        for &fd in &close_after[..nclose] { sys::close_quiet(fd); }
        if !pooled { self.check_oom_error(idx); }
        match spawned {
            Some(pid) => {
                dbg!(self, "spawn {} as pid {pid}", self.units[idx as usize].cfg.name);
                self.pids.insert(pid, idx);
                self.live += 1;
                let u = &mut self.units[idx as usize];
                u.pid = pid;
                u.started_at = now;
                u.last = Last::None;
                u.completed = false;
                u.out_fd = pipe_read;
                u.notify = if notify_pair.is_some() || notify_bound.is_some() {
                    Some(crate::unit::Notify { pair: notify_pair.unwrap_or(-1), bound: notify_bound.unwrap_or(-1) })
                } else {
                    None
                };
                if pooled {
                    if let (Some(r), Some(bp)) = (pipe_read, pool.as_deref_mut()) {
                        if bp.n_deferred_pipes < bp.deferred_pipes.len() {
                            bp.deferred_pipes[bp.n_deferred_pipes] = (r, idx);
                            bp.n_deferred_pipes += 1;
                        }
                    }
                }
                let (kind, ready, ready_timeout) = { let u = &self.units[idx as usize]; (u.cfg.kind, u.cfg.ready, u.cfg.ready_timeout_ms) };
                if kind == Kind::Oneshot || matches!(ready, Ready::Notify | Ready::Dbus) {
                    self.set_state(idx, State::Starting);
                    if matches!(ready, Ready::Notify | Ready::Dbus) { self.set_timer(idx, Some((Timer::Ready, now + ms(ready_timeout)))); }
                } else {
                    if self.units[idx as usize].ready_at == 0 { self.units[idx as usize].ready_at = now; }
                    self.become_ready(idx);
                }
            }
            None => {
                for fd in [pipe_read, notify_pair, notify_bound].into_iter().flatten() { self.fd_close(fd); }
                if let Some(path) = self.units[idx as usize].notify_path.as_deref() { let _ = sys::unlink(path); }
                self.fail(idx, failure.unwrap_or(Last::Invalid));
            }
        }
    }

    fn bind_notify_socket(&mut self, idx: u32) -> Option<RawFd> {
        if !self.notify_dir_ready {
            let mode = if self.rt.user { 0o700 } else { 0o755 };
            let _ = sys::mkdir(self.rt.notify.as_bytes(), mode);
            if !self.rt.user { let _ = sys::chmod_path(self.rt.notify.as_bytes(), 0o755); }
            self.notify_dir_ready = true;
        }
        let owner = self.units[idx as usize].setup.as_ref().and_then(|s| s.user.as_ref()).map(|(uid, gid, _)| (*uid, *gid));
        let path = self.units[idx as usize].notify_path.as_deref()?;
        let _ = sys::unlink(path);
        let sa = sys::SockAddrUn::new(path).ok()?;
        let bound = sys::socket(sys::SOCK_DGRAM).ok()?;
        let old = sys::umask(0o177);
        let bind = sys::bind(bound, &sa);
        sys::umask(old);
        let owned = bind.is_ok() && owner.map_or(true, |(uid, gid)| sys::chown(path, uid, gid).is_ok());
        if owned && self.fd_register(bound, FD_NOTIFY, idx, sys::EPOLIN).is_ok() {
            return Some(bound);
        }
        sys::close_quiet(bound);
        if bind.is_ok() {
            if let Some(path) = self.units[idx as usize].notify_path.as_deref() { let _ = sys::unlink(path); }
        }
        None
    }

    fn make_unit_dirs(&mut self, idx: u32) {
        let owner = self.units[idx as usize].setup.as_ref().and_then(|s| s.user.as_ref()).map(|(uid, gid, _)| (*uid, *gid));
        let n = self.units[idx as usize].cfg.create_dirs().len();
        for k in 0..n {
            if let Err(e) = sys::mkdirs_nofollow(self.units[idx as usize].cfg.create_dirs()[k].as_bytes(), 0o755, owner) {
                let u = &self.units[idx as usize];
                let why = if e == sys::Errno::LOOP { " (a path component is a symlink; symlinks are not followed)" } else { "" };
                say!(self, error, "{}: cannot create {}: {e}{why}", u.cfg.name, u.cfg.create_dirs()[k]);
            }
        }
    }

    pub(crate) fn fail(&mut self, idx: u32, last: Last) {
        let mut buf = [0u8; 640];
        let mut out = Out::new(&mut buf);
        {
            let unit = &self.units[idx as usize];
            out.push_str(&unit.cfg.name);
            out.push_str(": ");
            last.write(unit, &self.units, &mut out);
        }
        self.error(out.as_bytes());
        self.set_timer(idx, None);
        self.units[idx as usize].last = last;
        if matches!(last, Last::Spawn(_) | Last::Tty(_)) { self.stats.spawn_failures += 1; }
        self.set_state(idx, State::Failed);
        self.wake_dependents(idx);
    }

    pub(crate) fn wake_dependents(&mut self, idx: u32) {
        for k in 0..self.units[idx as usize].dependents.len() {
            let d = self.units[idx as usize].dependents[k];
            if self.units[d as usize].state == State::Waiting && self.units[d as usize].want {
                self.pending.push(d);
            }
        }
    }

    pub(crate) fn close_notify(&mut self, idx: u32) {
        if let Some(path) = self.units[idx as usize].notify_path.as_deref() { let _ = sys::unlink(path); }
        if let Some(n) = self.units[idx as usize].notify.take() {
            if n.pair >= 0 { self.fd_close(n.pair); }
            if n.bound >= 0 { self.fd_close(n.bound); }
        }
    }

    /// Re-reads config and units without disturbing running services.
    #[cold]
    #[inline(never)]
    pub fn reload_config(&mut self) -> (usize, usize, usize, Vec<String>) {
        debug_assert!(self.shutdown.is_none());
        crate::heap::unseal_heap();
        let res = self.reload_config_inner();
        crate::heap::seal_heap();
        res
    }

    fn reload_config_inner(&mut self) -> (usize, usize, usize, Vec<String>) {
        let mut errors = Vec::new();
        if let Some(cfg) = crate::init::load_config_at(&self.rt.conf, &mut errors) {
            self.cfg = cfg;
            self.cfg.debug |= self.cli.debug;
            self.cfg.quiet |= self.cli.quiet;
        }
        let (mut new_units, mut order, cyclic) = self.load_and_build_units(false, &mut errors);

        let old_units = core::mem::take(&mut self.units);
        let old_slab = core::mem::replace(&mut self.partial_slab, MmapBuf::empty());
        let mut preserved_partials: Vec<(usize, Vec<u8>)> = Vec::new();
        let save_partial = |pos: usize, old: &Unit, out: &mut Vec<(usize, Vec<u8>)>| {
            let (slot, len) = (old.partial_slot as usize, old.partial_len as usize);
            if len > 0 && slot != u32::MAX as usize && (slot + 1) * PARTIAL_CAP <= old_slab.len() {
                let base = slot * PARTIAL_CAP;
                out.push((pos, old_slab[base..base + len].to_vec()));
            }
        };
        let mut matched = alloc::vec![false; new_units.len()];
        let (mut updated, mut removed) = (0usize, 0usize);

        for mut old in old_units {
            if let Some(pos) = new_units.iter().position(|u| u.cfg.name == old.cfg.name) {
                matched[pos] = true;
                updated += 1;
                let dst = &mut new_units[pos];
                save_partial(pos, &old, &mut preserved_partials);
                if !old.socks.is_empty() {
                    if old.cfg.sockets() == dst.cfg.sockets() {
                        dst.socks = core::mem::take(&mut old.socks);
                    } else {
                        for fd in core::mem::take(&mut old.socks) { self.fd_close(fd); }
                        if old.state == State::Listening { old.state = State::Dead; }
                    }
                }
                if (dst.last != Last::Invalid && dst.last != Last::Masked) || old.pid != 0 {
                    dst.state = old.state;
                    dst.want = old.want;
                    dst.pid = old.pid;
                    dst.hook = old.hook;
                    dst.hook_pid = old.hook_pid;
                    dst.started_at = old.started_at;
                    dst.ready_at = old.ready_at;
                    dst.restarts = old.restarts;
                    dst.burst = old.burst;
                    dst.timer = old.timer;
                    dst.last = old.last;
                    dst.restart_after_stop = old.restart_after_stop;
                    dst.completed = old.completed;
                    dst.stop_pgid = old.stop_pgid;
                } else {
                    dst.cfg.output = old.cfg.output;
                }
                dst.out_fd = old.out_fd.take();
                dst.notify = old.notify.take();
                dst.log = old.log.take();
                dst.log_warned = old.log_warned;
            } else if old.pid != 0 || old.out_fd.is_some() || old.notify.is_some() {
                let pos = new_units.len();
                save_partial(pos, &old, &mut preserved_partials);
                old.cfg.boot = false;
                old.partial_slot = u32::MAX;
                old.partial_len = 0;
                order.push(pos as u32);
                new_units.push(old);
                matched.push(true);
            } else {
                if let Some(log) = old.log.take() { sys::close_quiet(log.fd); }
                for fd in core::mem::take(&mut old.socks) { self.fd_close(fd); }
                removed += 1;
            }
        }
        let added = matched.iter().filter(|&&m| !m).count();

        let mut logged_slots: u32 = 0;
        for u in &mut new_units {
            u.partial_slot = if u.cfg.logs_output() { let s = logged_slots; logged_slots += 1; s } else { u32::MAX };
            u.partial_len = 0;
        }
        let mut new_slab = MmapBuf::new(logged_slots as usize * PARTIAL_CAP).unwrap_or_else(|_| MmapBuf::empty());
        for (pos, bytes) in preserved_partials {
            let slot = new_units[pos].partial_slot as usize;
            if slot != u32::MAX as usize && (slot + 1) * PARTIAL_CAP <= new_slab.len() {
                let n = bytes.len().min(PARTIAL_CAP);
                let base = slot * PARTIAL_CAP;
                new_slab[base..base + n].copy_from_slice(&bytes[..n]);
                new_units[pos].partial_len = n as u16;
            }
        }
        self.partial_slab = new_slab;

        let edges = self.finalize_units(&mut new_units, &cyclic, true);

        self.pids = PidMap::with_capacity(new_units.len() + 16);
        (self.live, self.starting, self.groups_stopping, self.active_timers, self.active_hooks) = (0, 0, 0, 0, 0);
        for (i, u) in new_units.iter().enumerate() {
            let idx = i as u32;
            if u.pid > 0 { self.pids.insert(u.pid, idx); self.live += 1; }
            if u.hook_pid > 0 { self.pids.insert(u.hook_pid, idx | HOOK_BIT); self.live += 1; }
            if matches!(u.state, State::Waiting | State::Starting) { self.starting += 1; }
            if u.stop_pgid != 0 { self.groups_stopping += 1; }
            if u.timer.is_some() { self.active_timers += 1; }
            if u.hook_deadline != 0 { self.active_hooks += 1; }
            if let Some(fd) = u.out_fd.filter(|&fd| fd >= 0 && (fd as usize) < MAX_FDS) {
                self.set_fd_slot(fd as usize, FdKind { kind: FD_OUTPUT, unit: idx });
            }
            if let Some(n) = &u.notify {
                for fd in [n.pair, n.bound] {
                    if fd >= 0 && (fd as usize) < MAX_FDS {
                        self.set_fd_slot(fd as usize, FdKind { kind: FD_NOTIFY, unit: idx });
                    }
                }
            }
        }

        self.pending = Vec::with_capacity(edges + 64);
        self.cyclic = cyclic;
        self.units = new_units;
        self.prepare_sockets();
        for idx in 0..self.units.len() as u32 {
            if self.units[idx as usize].state == State::Listening { self.watch_socks(idx, true); }
        }
        self.detect_virt_if_needed();
        self.order = order;
        for e in &errors { self.error(e.as_bytes()); }
        say!(self, info, "reloaded config: {} units (+{added} ~{updated} -{removed})", self.units.len());
        (added, updated, removed, errors)
    }
}

#[cfg(test)]
mod bind_tests {
    use super::*;
    use crate::config::{SockAddr, SockKind, SocketSpec};

    fn spec(kind: SockKind, addr: SockAddr, mode: u32) -> SocketSpec {
        SocketSpec { kind, addr, mode, name: "t".into(), ipv6_only: false, symlinks: Vec::new() }
    }

    fn dir(name: &str) -> String {
        let d = std::env::temp_dir().join(format!("graninit-bind-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        d.to_string_lossy().into_owned()
    }

    #[test]
    fn unix_sockets_and_fifos_are_bound_with_their_mode() {
        use std::os::unix::fs::{FileTypeExt, PermissionsExt};
        let d = dir("unix");
        for (kind, mode, name) in [(SockKind::UnixStream, 0o600, "s"), (SockKind::UnixSeq, 0o660, "q"), (SockKind::UnixDgram, 0o666, "d")] {
            let path = format!("{d}/sub/{name}.sock");
            let fd = bind_socket(&spec(kind, SockAddr::Path(path.clone()), mode)).unwrap();
            let meta = std::fs::metadata(&path).unwrap();
            assert!(meta.file_type().is_socket());
            assert_eq!(meta.permissions().mode() & 0o777, mode, "{name}");
            // Not inherited by what PID 1 execs.
            assert_ne!(sys::fcntl(fd, sys::F_GETFD).unwrap() & sys::FD_CLOEXEC as usize, 0);
            sys::close_quiet(fd);
            // A stale socket file from a previous run is replaced.
            let again = bind_socket(&spec(kind, SockAddr::Path(path), mode)).unwrap();
            sys::close_quiet(again);
        }
        // Something else in the way is never removed.
        std::fs::write(format!("{d}/file"), "x").unwrap();
        assert_eq!(bind_socket(&spec(SockKind::UnixStream, SockAddr::Path(format!("{d}/file")), 0o600)).unwrap_err(), sys::Errno::EXIST);
        assert!(std::path::Path::new(&format!("{d}/file")).exists());
        // FIFOs: created once, reused after.
        let fifo = format!("{d}/fifo");
        let a = bind_socket(&spec(SockKind::Fifo, SockAddr::Path(fifo.clone()), 0o620)).unwrap();
        assert!(std::fs::metadata(&fifo).unwrap().file_type().is_fifo());
        assert_eq!(std::fs::metadata(&fifo).unwrap().permissions().mode() & 0o777, 0o620);
        let b = bind_socket(&spec(SockKind::Fifo, SockAddr::Path(fifo), 0o620)).unwrap();
        sys::close_quiet(a);
        sys::close_quiet(b);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn ip_sockets_listen() {
        let probe = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = probe.local_addr().unwrap().port();
        drop(probe);
        let fd = bind_socket(&spec(SockKind::Tcp, SockAddr::V4([127, 0, 0, 1], port), 0)).unwrap();
        // Connecting works with nobody accepting: the kernel queues it.
        std::net::TcpStream::connect(("127.0.0.1", port)).expect("PID 1's listening socket takes the connection");
        sys::close_quiet(fd);
        let fd = bind_socket(&spec(SockKind::Udp, SockAddr::V4([127, 0, 0, 1], port), 0)).unwrap();
        std::net::UdpSocket::bind("127.0.0.1:0").unwrap().send_to(b"x", ("127.0.0.1", port)).unwrap();
        sys::close_quiet(fd);
        // IPv6 only where the machine has it.
        match bind_socket(&spec(SockKind::Tcp, SockAddr::V6(crate::config::parse_ipv6("::1").unwrap(), port), 0)) {
            Ok(fd) => sys::close_quiet(fd),
            Err(e) => assert!(matches!(e, sys::Errno(97) | sys::Errno(99)), "unexpected {e}"),
        }
        // In use: reported.
        let taken = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let tport = taken.local_addr().unwrap().port();
        assert!(bind_socket(&spec(SockKind::Tcp, SockAddr::V4([127, 0, 0, 1], tport), 0)).is_err());
    }
}

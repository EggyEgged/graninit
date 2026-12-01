//! The service supervisor's state machine: what runs, in which order, and
//! what happens on start/stop requests.
//!
//! The event loop that drives it (child exits, service output, readiness
//! notifications, timers, control requests) lives in `supervise.rs`.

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
use crate::unit::{Last, PidMap, State, Timer, Unit};

pub const VERSION: &str = env!("CARGO_PKG_VERSION");
pub const DEFAULT_PATH: &str = "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";

pub const FD_FREE: u8 = 0;
pub const FD_SIGNAL: u8 = 1;
pub const FD_LISTENER: u8 = 2;
pub const FD_CONN: u8 = 3;
pub const FD_OUTPUT: u8 = 4;
pub const FD_NOTIFY: u8 = 5;

/// Upper bound on descriptors PID 1 keeps open: two per logged or notifying
/// service, plus the control socket's connections.
const MAX_FDS: usize = 8192;
/// Per-unit partial-line buffer size in `partial_slab`.
pub const PARTIAL_CAP: usize = 4096;

/// Log a message built in a stack buffer; PID 1 must not allocate for it.
macro_rules! say {
    ($m:expr, $level:ident, $($arg:tt)*) => {{
        let mut buf = [0u8; 640];
        let mut out = crate::fmt::Out::new(&mut buf);
        let _ = core::fmt::Write::write_fmt(&mut out, format_args!($($arg)*));
        $m.$level(out.as_bytes());
    }};
}
/// Like `say!`, but only when `debug = true` (so nothing is even formatted
/// otherwise: logging must not cost allocations after boot).
macro_rules! dbg {
    ($m:expr, $($arg:tt)*) => {
        if $m.cfg.debug {
            $crate::manager::say!($m, debug, $($arg)*);
        }
    };
}
pub(crate) use dbg;
pub(crate) use say;

#[inline]
pub(crate) fn ms(x: u32) -> u64 {
    x as u64 * 1_000_000
}

#[derive(Default, Clone, Copy, Debug)]
pub struct Stats {
    pub wakeups: u64,
    pub orphans_reaped: u64,
    pub spawn_failures: u64,
    pub signals: u64,
    pub requests: u64,
    pub log_write_errors: u64,
    /// Events delivered per descriptor kind (signal, listener, connection,
    /// output, notify): a runaway entry means a spinning event loop.
    pub events: [u64; 6],
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct FdKind {
    pub kind: u8,
    pub unit: u32,
}

impl FdKind {
    #[inline]
    fn pack(self) -> u32 {
        ((self.kind as u32) << 24) | (self.unit & 0x00ff_ffff)
    }
    #[inline]
    fn unpack(v: u32) -> Self {
        FdKind { kind: (v >> 24) as u8, unit: v & 0x00ff_ffff }
    }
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
    pub units: Vec<Unit>,
    /// Start order: dependencies before dependents.
    pub(crate) order: Vec<u32>,
    pub(crate) cyclic: Vec<u32>,
    pub pids: PidMap,
    /// Single demand-paged arena backing `fds`, `inbuf`, `outbuf`, and `reply`
    /// (1 mmap syscall and 1 VMA instead of 4).
    #[allow(dead_code)]
    arena: MmapBuf,
    /// Packed `u32` per fd (demand-paged: only page 0 faults for <= 1024 fds).
    pub(crate) fds: MmapRegion,
    pub epfd: RawFd,
    pub sigfd: RawFd,
    pub devnull: RawFd,
    pub console: RawFd,
    pub selflog: Option<RawFd>,
    pub ctl: Option<Ctl>,
    pub events: Vec<EpollEvent>,
    /// Demand-paged scratch for reading service output (0 RSS until used).
    pub inbuf: MmapRegion,
    /// Demand-paged scratch for assembling timestamped log lines (0 RSS until used).
    pub outbuf: MmapRegion,
    /// Demand-paged scratch for control-socket replies (4 KiB RSS for small replies).
    pub reply: MmapRegion,
    /// Demand-paged slab of `PARTIAL_CAP` bytes per logged unit (0 RSS for quiet services).
    pub partial_slab: MmapBuf,
    /// Units whose start can proceed now.
    pub pending: Vec<u32>,
    /// Number of units with a live process.
    pub live: u32,
    /// Number of units whose start job is unfinished (waiting or starting).
    pub starting: u32,
    /// Units stopping until their process group empties (`Unit::stop_pgid`).
    pub groups_stopping: u32,
    /// CLOCK_BOOTTIME when PID 1 started.
    pub t0: u64,
    /// When the last boot-time start job finished.
    pub boot_done: Option<u64>,
    pub shutdown: Option<Shutdown>,
    pub stats: Stats,
    pub rescue: bool,
    /// uid PID 1 runs as; it may also issue control requests.
    pub(crate) owner: u32,
    /// `graninit check`: collect problems instead of printing them.
    pub silent: bool,
    /// What the kernel command line asked for: kept for `daemon-reload`.
    pub(crate) cli: crate::boot::Cmdline,
    /// Bytes `flush_log` has written so far (the caller takes differences).
    pub(crate) log_flushed: u64,
    /// Size of `graninit.log` (rotated at `log_max_bytes`).
    pub(crate) selflog_written: u64,
}

struct BootPool {
    pool: SpawnPool,
    fails: Vec<(u32, i32, SpawnError)>,
}

fn find_sulogin() -> Option<&'static str> {
    ["/usr/bin/sulogin", "/usr/sbin/sulogin", "/sbin/sulogin", "/bin/sulogin"]
        .into_iter()
        .find(|p| matches!(sys::stat(p.as_bytes()), Ok(s) if s.executable()))
}

impl Manager {
    pub fn new(cfg: GlobalCfg, t0: u64) -> sys::Res<Manager> {
        let devnull = sys::open(b"/dev/null", sys::o::RDWR, 0)?;
        // Non-blocking so a stalled console can never stall PID 1.
        let console = sys::open(b"/dev/console", sys::o::WRONLY | sys::o::NOCTTY | sys::o::NONBLOCK, 0).unwrap_or(1);
        let epfd = sys::epoll_create()?;
        let mask = sys::sigbit(sys::SIGCHLD) | sys::sigbit(sys::SIGINT) | sys::sigbit(sys::SIGPWR);
        sys::sigprocmask(sys::SIG_BLOCK, mask)?;
        let sigfd = sys::signalfd(mask)?;

        let arena = MmapBuf::new(ARENA_TOTAL)?;
        let fds = arena.region(ARENA_FDS_OFF, ARENA_FDS_LEN);
        let inbuf = arena.region(ARENA_INBUF_OFF, ARENA_INBUF_LEN);
        let outbuf = arena.region(ARENA_OUTBUF_OFF, ARENA_OUTBUF_LEN);
        let reply = arena.region(ARENA_REPLY_OFF, ARENA_REPLY_LEN);

        let mut m = Manager {
            cfg,
            units: Vec::new(),
            order: Vec::new(),
            cyclic: Vec::new(),
            pids: PidMap::with_capacity(16),
            arena,
            fds,
            epfd,
            sigfd,
            devnull,
            console,
            selflog: None,
            ctl: None,
            events: alloc::vec![EpollEvent { events: 0, data: 0 }; 64],
            inbuf,
            outbuf,
            reply,
            partial_slab: MmapBuf::empty(),
            pending: Vec::new(),
            live: 0,
            starting: 0,
            groups_stopping: 0,
            t0,
            boot_done: None,
            shutdown: None,
            stats: Stats::default(),
            rescue: false,
            owner: sys::geteuid(),
            silent: false,
            cli: crate::boot::Cmdline::default(),
            log_flushed: 0,
            selflog_written: 0,
        };
        m.fd_register(sigfd, FD_SIGNAL, 0, sys::EPOLIN)?;
        Ok(m)
    }

    // ------------------------------------------------------------ descriptors

    #[inline]
    fn set_fd_slot(&mut self, fd: usize, val: FdKind) {
        let bytes = val.pack().to_ne_bytes();
        self.fds[fd * 4..fd * 4 + 4].copy_from_slice(&bytes);
    }

    /// Adds `fd` to the epoll set; on failure the descriptor is closed.
    pub(crate) fn fd_register(&mut self, fd: RawFd, kind: u8, unit: u32, events: u32) -> sys::Res<()> {
        let registered = fd >= 0
            && (fd as usize) < MAX_FDS
            && sys::epoll_ctl(self.epfd, sys::EPOLL_CTL_ADD, fd, EpollEvent { events, data: fd as u64 }).is_ok();
        if registered {
            self.set_fd_slot(fd as usize, FdKind { kind, unit });
            Ok(())
        } else {
            sys::close_quiet(fd);
            Err(sys::Errno::NFILE)
        }
    }

    /// Removes `fd` from the epoll set and closes it.
    pub(crate) fn fd_close(&mut self, fd: RawFd) {
        if fd >= 0 && (fd as usize) < MAX_FDS {
            let _ = sys::epoll_ctl(self.epfd, sys::EPOLL_CTL_DEL, fd, EpollEvent { events: 0, data: 0 });
            self.set_fd_slot(fd as usize, FdKind { kind: FD_FREE, unit: 0 });
        }
        sys::close_quiet(fd);
    }

    #[inline]
    pub(crate) fn fd_kind(&self, fd: RawFd) -> FdKind {
        if fd < 0 || (fd as usize) >= MAX_FDS {
            return FdKind { kind: FD_FREE, unit: 0 };
        }
        let off = fd as usize * 4;
        let v = u32::from_ne_bytes([self.fds[off], self.fds[off + 1], self.fds[off + 2], self.fds[off + 3]]);
        FdKind::unpack(v)
    }

    // ---------------------------------------------------------------- logging

    /// A diagnostic line for `debug = true`: log file only.
    pub(crate) fn debug(&mut self, bytes: &[u8]) {
        if !self.cfg.debug {
            return;
        }
        let mut line = [0u8; 700];
        let mut out = Out::new(&mut line);
        out.push_str("debug: ");
        out.push_bytes(bytes);
        out.push_str("\n");
        self.selflog_write(out.as_bytes());
    }

    /// Writes to `graninit.log` and rotates it like a unit's log (`log_max_bytes`,
    /// `log_keep`). Paths are built on the stack: nothing here allocates.
    pub(crate) fn selflog_write(&mut self, text: &[u8]) {
        let Some(fd) = self.selflog else { return };
        if sys::write_all(fd, text).is_ok() {
            self.selflog_written += text.len() as u64;
        }
        if self.selflog_written > self.cfg.log_max_bytes {
            let mut path = [0u8; 512];
            let n = self.selflog_path(&mut path);
            if let Some(fd) = self.selflog.take() {
                sys::close_quiet(fd);
            }
            crate::supervise::rotate_files(&path[..n], self.cfg.log_keep);
            self.selflog_written = 0;
            self.open_selflog();
        }
    }

    fn selflog_path(&self, buf: &mut [u8; 512]) -> usize {
        let mut out = Out::new(buf);
        out.push_str(self.cfg.log_dir.trim_end_matches('/'));
        out.push_str("/graninit.log");
        out.len()
    }

    /// Routine progress; shown on the console unless `quiet = true`.
    pub(crate) fn info(&mut self, bytes: &[u8]) {
        if self.silent {
            return;
        }
        let mut line = [0u8; 700];
        let mut out = Out::new(&mut line);
        out.push_str("graninit: ");
        out.push_bytes(bytes);
        out.push_str("\n");
        let text = out.as_bytes();
        if !self.cfg.quiet {
            let _ = sys::write_all(self.console, text);
        }
        self.selflog_write(text);
    }

    /// Something the operator must see; always printed.
    pub(crate) fn error(&mut self, bytes: &[u8]) {
        if self.silent {
            return;
        }
        let mut line = [0u8; 700];
        let mut out = Out::new(&mut line);
        out.push_str("graninit: ");
        out.push_bytes(bytes);
        out.push_str("\n");
        let text = out.as_bytes();
        let _ = sys::write_all(self.console, text);
        if self.selflog.is_none() {
            self.open_selflog();
        }
        self.selflog_write(text);
    }

    pub(crate) fn open_selflog(&mut self) {
        if self.selflog.is_some() || self.silent {
            return;
        }
        // The final shutdown step has closed it so that the filesystem can go
        // read-only; reopening it (as `error` would) brings back the EBUSY.
        if self.shutdown.as_ref().is_some_and(|s| s.phase == crate::shutdown::Phase::Final) {
            return;
        }
        let mut path_buf = [0u8; 512];
        let n = self.selflog_path(&mut path_buf);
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

    /// Unit files, drop-ins and masks (`overrides.d`, `graninit.mask=`).
    fn load_units(&self, errors: &mut Vec<String>) -> loader::Loaded {
        let masks: Vec<String> = (0..self.cli.mask_count()).map(|i| self.cli.mask(i).to_string()).collect();
        let opts = LoadOpts { overrides: Some(loader::OVERRIDES_DIR), masks: &masks };
        loader::load_with(&self.cfg.services_dirs, &opts, errors)
    }

    // ------------------------------------------------------------------ load

    /// Builds the shared default `EnvBlock` (global `[env]` + default `PATH`).
    fn default_env_block(&self) -> Result<Rc<EnvBlock>, String> {
        let mut env = self.cfg.env.clone();
        if !env.iter().any(|(k, _)| k == "PATH") {
            env.insert(0, ("PATH".to_string(), DEFAULT_PATH.to_string()));
        }
        EnvBlock::new(&env)
    }

    /// Reads the configuration and prepares every unit. Broken units are
    /// reported and left failed; the rest still boots. Returns the problems.
    pub fn load(&mut self, rescue: bool) -> Vec<String> {
        self.rescue = rescue;
        if !self.silent && (!self.cfg.quiet || self.cfg.debug) {
            self.open_selflog();
        }

        let mut errors: Vec<String> = Vec::new();
        let loaded = self.load_units(&mut errors);
        let mut cfgs = loaded.units;
        let n_user = cfgs.len();

        // Built-in gettys, one per configured tty.
        loader::add_gettys(&self.cfg.getty, &mut cfgs);

        // The rescue shell keeps a misconfigured system reachable.
        if !cfgs.iter().any(|u| u.name == "rescue-sh") {
            let mut c = UnitCfg::new("rescue-sh", "built-in");
            c.tty = Some("/dev/console".to_string());
            let prog = if rescue || n_user == 0 {
                find_sulogin().unwrap_or("/bin/sh")
            } else {
                "/bin/sh"
            };
            c.exec = vec![prog.to_string()];
            c.boot = false;
            c.rescue = true;
            c.env.push(("PS1".to_string(), "graninit rescue# ".to_string()));
            cfgs.push(c);
        }

        let mut order = loaded.order;
        order.extend(n_user as u32..cfgs.len() as u32);

        let shared_env = match self.default_env_block() {
            Ok(e) => e,
            Err(e) => {
                errors.push(e);
                EnvBlock::new(&[("PATH".to_string(), DEFAULT_PATH.to_string())]).unwrap()
            }
        };

        let mut units = Vec::with_capacity(cfgs.len());
        let mut logged_slots: u32 = 0;
        for cfg in cfgs {
            let name = cfg.name.clone();
            match self.build_unit(cfg, &shared_env) {
                Ok(mut unit) => {
                    if unit.cfg.logs_output() {
                        unit.partial_slot = logged_slots;
                        logged_slots += 1;
                    }
                    units.push(unit);
                }
                Err(e) => {
                    errors.push(e);
                    // Keep the slot so indices stay stable; it can never start.
                    let mut c = UnitCfg::new(&name, "built-in");
                    c.boot = false;
                    let mut unit = Unit::new(c);
                    unit.state = State::Failed;
                    unit.last = Last::Invalid;
                    units.push(unit);
                }
            }
        }
        self.partial_slab = MmapBuf::new(logged_slots as usize * PARTIAL_CAP).unwrap_or_else(|_| MmapBuf::empty());

        // Dependency indices and reverse edges in O(N + E) via NameIndex.
        let any_edges = units.iter().any(|u| !u.cfg.needs.is_empty() || !u.cfg.after.is_empty());
        let mut edges = 0usize;
        if any_edges {
            let name_idx = NameIndex::build(units.len(), |i| units[i].cfg.name.as_str());
            let mut links: Vec<(Vec<u32>, Vec<u32>)> = Vec::with_capacity(units.len());
            let mut dependents: Vec<Vec<u32>> = vec![Vec::new(); units.len()];
            for i in 0..units.len() {
                let needs: Vec<u32> = units[i]
                    .cfg
                    .needs
                    .iter()
                    .filter_map(|n| name_idx.get(n, |k| units[k].cfg.name.as_str()).map(|d| d as u32))
                    .collect();
                let after: Vec<u32> = units[i]
                    .cfg
                    .after
                    .iter()
                    .filter_map(|n| name_idx.get(n, |k| units[k].cfg.name.as_str()).map(|d| d as u32))
                    .collect();
                for &d in needs.iter().chain(after.iter()) {
                    if !dependents[d as usize].contains(&(i as u32)) {
                        dependents[d as usize].push(i as u32);
                    }
                }
                links.push((needs, after));
            }
            edges = dependents.iter().map(Vec::len).sum();
            for ((unit, (needs, after)), deps) in units.iter_mut().zip(links).zip(dependents) {
                unit.needs = needs;
                unit.after = after;
                unit.dependents = deps;
            }
        }

        self.pending = Vec::with_capacity(edges + units.len().max(64));
        self.pids = PidMap::with_capacity(units.len() + 16);
        self.cyclic = loaded.cyclic;
        for &idx in &self.cyclic {
            if let Some(unit) = units.get_mut(idx as usize) {
                unit.state = State::Failed;
                unit.last = Last::Cycle;
            }
        }
        self.units = units;
        self.order = order;
        for e in &errors {
            self.error(e.as_bytes());
        }
        errors
    }

    fn build_unit(&mut self, cfg: UnitCfg, shared_env: &Rc<EnvBlock>) -> Result<Unit, String> {
        let name = cfg.name.clone();
        let mut cfg = cfg;
        if cfg.masked {
            let mut u = Unit::new(cfg);
            u.state = State::Failed;
            u.last = Last::Masked;
            return Ok(u);
        }
        if !cfg.create_dirs().is_empty() {
            cfg.normalize_create_dirs(crate::config::run_alias_holds);
        }
        let mut u = Unit::new(cfg);
        if let Some(tty) = u.cfg.tty.clone() {
            u.tty_path = Some(if tty.starts_with('/') { tty.into_bytes() } else { format!("/dev/{tty}").into_bytes() });
        }

        let needs_custom_env = !u.cfg.env.is_empty() || !u.cfg.env_file.is_empty() || u.cfg.ready == Ready::Notify;
        let env_block = if needs_custom_env {
            let mut env = self.cfg.env.clone();
            if !u.cfg.env_file.is_empty() {
                crate::builtins::load_env_files(&u.cfg.env_file, &mut env).map_err(|e| format!("{name}: {e}"))?;
            }
            for (k, v) in &u.cfg.env {
                if let Some(pos) = env.iter().position(|(ek, _)| ek == k) {
                    env[pos].1 = v.clone();
                } else {
                    env.push((k.clone(), v.clone()));
                }
            }
            if !env.iter().any(|(k, _)| k == "PATH") {
                env.insert(0, ("PATH".to_string(), DEFAULT_PATH.to_string()));
            }
            if u.cfg.ready == Ready::Notify {
                let path = format!("/run/graninit/notify/{name}");
                env.push(("NOTIFY_SOCKET".to_string(), path.clone()));
                u.notify_path = Some(path.into_bytes());
            }
            EnvBlock::new(&env).map_err(|e| format!("{name}: {e}"))?
        } else {
            Rc::clone(shared_env)
        };

        // A bare program name is looked up once, here; units written by
        // `graninit import` carry absolute paths and skip this entirely.
        let path_env = || -> String {
            u.cfg.env.iter().chain(self.cfg.env.iter()).find(|(k, _)| k == "PATH").map_or(DEFAULT_PATH.to_string(), |(_, v)| v.clone())
        };
        let resolve = |argv: &mut Vec<String>, path_env: &dyn Fn() -> String| {
            if let Some(prog) = argv.first_mut() {
                if !prog.contains('/') {
                    if let Some(found) = crate::paths::which(prog, &path_env()) {
                        *prog = found;
                    }
                }
            }
        };
        // The configured argv is used as is (no copy) unless a helper
        // builtin has work or the program is a bare name.
        let mut owned: Option<Vec<String>> = None;
        if let Some(builtin) = u.cfg.builtin.as_ref().filter(|b| b.uses_helper()) {
            // A helper builtin gets a process only when there is work for it.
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
            u.setup_stop = Some(ExecSetup::with_env(&stop, env_block).map_err(|e| format!("{name}: exec_stop: {e}"))?);
        }
        if let Some(user) = u.cfg.user.clone() {
            let ids = crate::builtins::resolve_user(&user, u.cfg.group.as_deref()).map_err(|e| format!("{name}: {e}"))?;
            if let Some(setup) = u.setup.as_mut() {
                setup.set_user(ids);
            }
        }
        if let Some(setup) = u.setup.as_mut() {
            setup.nice = u.cfg.nice;
            setup.oom_score_adj = u.cfg.oom_score_adj.unwrap_or(crate::exec::DEFAULT_OOM_SCORE_ADJ);
            setup.umask = u.cfg.umask;
            setup.rlimits = u.cfg.rlimits.clone();
            setup.set_chdir(u.cfg.chdir.as_deref()).map_err(|e| format!("{name}: {e}"))?;
        }
        if u.cfg.output == Output::Log {
            let dir = self.cfg.log_dir.trim_end_matches('/').as_bytes();
            let nb = name.as_bytes();
            let mut p = Vec::with_capacity(dir.len() + 1 + nb.len() + 4);
            p.extend_from_slice(dir);
            p.push(b'/');
            p.extend_from_slice(nb);
            p.extend_from_slice(b".log");
            u.log_path = Some(p);
        }
        Ok(u)
    }

    // ------------------------------------------------------------------ boot

    /// Sets up per-unit cgroup v2 directories and limits when any loaded unit
    /// enables cgroups. Leaves `/sys/fs/cgroup` untouched when unused or silent.
    pub(crate) fn prepare_cgroups(&mut self) {
        if self.silent || !self.units.iter().any(|u| u.cfg.cgroups.enabled) {
            return;
        }
        let controllers = match crate::cgroups::init_hierarchy() {
            Ok(c) => c,
            Err(e) => {
                say!(self, error, "cgroups disabled: {e}");
                return;
            }
        };
        let mut msgs: Vec<alloc::string::String> = Vec::new();
        for u in &mut self.units {
            if !u.cfg.cgroups.enabled {
                continue;
            }
            match crate::cgroups::setup_unit(&u.cfg.name, &u.cfg.cgroups, &controllers) {
                Ok(procs_nul) => {
                    u.has_cgroup = true;
                    if let Some(setup) = u.setup.as_mut() {
                        setup.cgroup_procs = Some(procs_nul.into_boxed_slice());
                    }
                }
                Err(e) => msgs.push(format!("{}: cgroup setup failed: {e}", u.cfg.name)),
            }
        }
        for m in msgs {
            self.error(m.as_bytes());
        }
    }

    /// The next trigger of unit `idx`'s `cron` or `every` schedule, if it
    /// has one that fires again.
    fn next_trigger(&self, idx: u32, now_boot: u64) -> Option<(Timer, u64)> {
        let u = &self.units[idx as usize];
        if let Some(spec) = u.cfg.cron {
            spec.next_after(time::realtime_ns()).map(|next_real| (Timer::Cron, next_real as u64))
        } else {
            u.cfg.every_ns.map(|interval| (Timer::Scheduled, now_boot.saturating_add(interval)))
        }
    }

    /// Arms the next scheduled trigger (`cron` or `every`) for unit `idx`,
    /// whose job is not running.
    pub(crate) fn arm_schedule(&mut self, idx: u32, now_boot: u64) {
        match self.next_trigger(idx, now_boot) {
            Some(t) => {
                self.units[idx as usize].timer = Some(t);
                self.set_state(idx, State::Scheduled);
            }
            // A cron expression that never matches again.
            None if self.units[idx as usize].cfg.cron.is_some() => {
                self.units[idx as usize].want = false;
                self.set_state(idx, State::Dead);
            }
            None => {}
        }
    }

    /// Re-arms the schedule of a unit whose previous job is still running:
    /// only the timer changes. Its state stays that of a running job, so that
    /// stopping it signals the process.
    pub(crate) fn rearm_schedule(&mut self, idx: u32, now_boot: u64) {
        self.units[idx as usize].timer = self.next_trigger(idx, now_boot);
    }

    /// Starts everything wanted at boot, in dependency order, in one pass.
    pub fn start_boot_set(&mut self) {
        self.prepare_cgroups();
        let boot_now = time::now_ns();
        let order = core::mem::take(&mut self.order);
        let cyclic = core::mem::take(&mut self.cyclic);
        let has_cyclic = !cyclic.is_empty();
        let mut is_cyclic = if has_cyclic {
            let mut v = alloc::vec![false; self.units.len()];
            for &c in &cyclic {
                if let Some(slot) = v.get_mut(c as usize) {
                    *slot = true;
                }
            }
            v
        } else {
            Vec::new()
        };
        let _ = &mut is_cyclic;
        let mut any = false;
        // Push in reverse topological order so `pending.pop()` starts roots first.
        for &idx in order.iter().rev() {
            if has_cyclic && is_cyclic[idx as usize] {
                continue;
            }
            let (wanted, scheduled_deferred) = {
                let u = &self.units[idx as usize];
                let w = if self.rescue { u.cfg.rescue } else { u.cfg.boot };
                (w, u.is_scheduled() && !u.cfg.on_boot)
            };
            if wanted {
                any = true;
                if scheduled_deferred {
                    self.units[idx as usize].want = true;
                    self.units[idx as usize].last = Last::None;
                    self.arm_schedule(idx, boot_now);
                } else {
                    self.request_start(idx);
                }
            }
        }
        if !any {
            // Nothing to run: give the operator a shell instead of idling.
            if let Some(i) = self.units.iter().position(|u| u.cfg.name == "rescue-sh") {
                self.request_start(i as u32);
            }
        }
        // Launch boot services in parallel across all CPU cores using a
        // temporary zero-COW CLONE_VM stack pool (munmapped immediately after
        // drain so it costs 0 KiB steady-state RSS).
        let mut bp = SpawnPool::new().ok().map(|pool| BootPool { pool, fails: Vec::new() });
        self.flush_pending_pool(bp.as_mut());
        if let Some(mut bp) = bp {
            bp.pool.drain(&mut |u, pid, e| bp.fails.push((u, pid, e)));
            let fails = bp.fails;
            drop(bp.pool);
            // Pool children report oom_score_adj failures through their
            // setup, which is only settled now that every one has exec'd.
            for idx in 0..self.units.len() as u32 {
                self.check_oom_error(idx);
            }
            if !fails.is_empty() {
                for (u, pid, e) in fails {
                    self.handle_async_spawn_fail(u, pid, e);
                }
                self.flush_pending();
            }
        }
        self.order = order;
        self.cyclic = cyclic;
    }

    /// Every state change goes through here so `starting` stays exact.
    pub(crate) fn set_state(&mut self, idx: u32, state: State) {
        let unit = &mut self.units[idx as usize];
        let was_open = matches!(unit.state, State::Waiting | State::Starting);
        let is_open = matches!(state, State::Waiting | State::Starting);
        let becoming_active = state == State::Active && unit.state != State::Active;
        unit.state = state;
        if becoming_active && unit.ready_at == 0 {
            unit.ready_at = time::now_ns();
        }
        if was_open && !is_open {
            self.starting = self.starting.saturating_sub(1);
        } else if !was_open && is_open {
            self.starting += 1;
        }
        if self.starting == 0 && self.boot_done.is_none() {
            self.boot_done = Some(time::now_ns());
        }
    }

    pub(crate) fn request_start(&mut self, idx: u32) {
        if self.units[idx as usize].cfg.masked {
            return;
        }
        let state = self.units[idx as usize].state;
        match state {
            State::Dead | State::Failed => {
                self.units[idx as usize].want = true;
                self.units[idx as usize].last = Last::None;
                self.set_state(idx, State::Waiting);
                self.pending.push(idx);
            }
            State::Waiting | State::Scheduled if self.units[idx as usize].pid == 0 => {
                // Cancel a pending backoff or schedule timer and run now.
                self.units[idx as usize].want = true;
                self.units[idx as usize].timer = None;
                self.set_state(idx, State::Waiting);
                self.pending.push(idx);
            }
            // Running (a scheduled job still running its last trigger may
            // show as Waiting or Scheduled): never start a second copy.
            State::Waiting | State::Scheduled | State::Starting | State::Active => self.units[idx as usize].want = true,
            State::Stopping => {
                self.units[idx as usize].want = true;
                self.units[idx as usize].restart_after_stop = true;
            }
        }
        // Pull in stopped `needs` dependencies automatically (failed ones stay
        // failed so the caller gets an explicit dependency error).
        let n_needs = self.units[idx as usize].needs.len();
        for k in 0..n_needs {
            let d = self.units[idx as usize].needs[k];
            if self.units[d as usize].state == State::Dead {
                self.request_start(d);
            }
        }
    }

    /// Stops a unit. With `restart`, it comes back up as soon as it has exited
    /// (or immediately if nothing is running).
    pub(crate) fn request_stop(&mut self, idx: u32, restart: bool) {
        // Already stopping, waiting for the rest of its process group: the
        // kill deadline stays as it is.
        if self.units[idx as usize].stop_pgid != 0 {
            let unit = &mut self.units[idx as usize];
            unit.want = restart;
            unit.restart_after_stop = restart;
            return;
        }
        let now = time::now_ns();
        let (stop_signal, stop_timeout) = {
            let u = &self.units[idx as usize];
            (u.cfg.stop_signal, u.cfg.stop_timeout_ms)
        };
        let unit = &mut self.units[idx as usize];
        unit.want = restart;
        unit.restart_after_stop = false;
        unit.timer = None;
        match unit.state {
            State::Dead | State::Failed => {
                if restart {
                    self.request_start(idx);
                }
            }
            State::Waiting | State::Scheduled if unit.pid == 0 => {
                // Nothing is running, so there is nothing to stop.
                self.close_notify(idx);
                if restart {
                    self.set_state(idx, State::Waiting);
                    self.pending.push(idx);
                } else {
                    self.set_state(idx, State::Dead);
                }
            }
            State::Starting | State::Active | State::Stopping if unit.pid == 0 => {
                // A finished oneshot or builtin: nothing to signal. During
                // shutdown it stays "done" so that its exec_stop still runs.
                if !restart && self.shutdown.is_none() {
                    unit.completed = false;
                    self.set_state(idx, State::Dead);
                } else if restart {
                    unit.completed = false;
                    self.set_state(idx, State::Waiting);
                    self.pending.push(idx);
                }
            }
            // Also a scheduled job still running when its next trigger came.
            State::Waiting | State::Scheduled | State::Starting | State::Active | State::Stopping => {
                if restart {
                    unit.restart_after_stop = true;
                }
                if unit.state != State::Stopping {
                    self.signal_unit(idx, stop_signal);
                    self.set_state(idx, State::Stopping);
                    self.units[idx as usize].timer = Some((Timer::Kill, now + ms(stop_timeout)));
                }
            }
        }
    }

    /// Sends `sig` according to the unit's `kill_mode` (`group`, `process`,
    /// `cgroup`, or `mixed`).
    pub(crate) fn signal_unit(&mut self, idx: u32, sig: i32) {
        let u = &self.units[idx as usize];
        let pid = u.pid;
        let mode = u.cfg.kill_mode;
        let has_cg = u.has_cgroup;
        if pid <= 0 {
            return;
        }
        let sent = match mode {
            KillMode::Process => sys::kill(pid, sig).is_ok(),
            KillMode::Group => sys::kill_group(pid, sig).is_ok(),
            KillMode::Cgroup => {
                (has_cg && crate::cgroups::kill_unit(&u.cfg.name, sig)) || sys::kill_group(pid, sig).is_ok()
            }
            KillMode::Mixed => {
                if sig == sys::SIGKILL && has_cg && crate::cgroups::kill_unit(&u.cfg.name, sig) {
                    true
                } else {
                    sys::kill(pid, sig).is_ok()
                }
            }
        };
        if sent {
            self.stats.signals += 1;
        }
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
        let (n_needs, n_after) = (self.units[idx as usize].needs.len(), self.units[idx as usize].after.len());
        for k in 0..n_needs {
            let d = self.units[idx as usize].needs[k];
            match self.units[d as usize].state {
                State::Active => {}
                State::Failed => {
                    self.fail(idx, Last::Dependency(d));
                    return;
                }
                _ => return, // not up yet
            }
        }
        for k in 0..n_after {
            let d = self.units[idx as usize].after[k];
            if !self.units[d as usize].state.is_settled() {
                return;
            }
        }
        if self.units[idx as usize].cfg.builtin.is_some() && self.units[idx as usize].setup.is_none() {
            self.run_builtin(idx);
        } else {
            let u = &self.units[idx as usize];
            let can_pool = u.dependents.is_empty() || u.cfg.kind == Kind::Oneshot || u.cfg.ready == Ready::Notify;
            self.spawn_unit(idx, pool, can_pool);
        }
    }

    fn run_builtin(&mut self, idx: u32) {
        let result = match self.units[idx as usize].cfg.builtin.as_ref() {
            Some(Builtin::Hostname) => crate::builtins::hostname(b"/etc/hostname"),
            Some(Builtin::Sysctl) => match crate::builtins::sysctl_all() {
                Ok((applied, problems)) => {
                    for p in &problems {
                        self.error(p.as_bytes());
                    }
                    say!(self, info, "applied {applied} sysctl settings");
                    Ok(())
                }
                Err(e) => Err(e),
            },
            Some(Builtin::LinkUp(dev)) => crate::builtins::link_up(dev.as_bytes()),
            Some(Builtin::RemountRw) => {
                let r = crate::builtins::remount_rw();
                if r.is_ok() {
                    self.open_selflog();
                }
                r
            }
            Some(b @ (Builtin::Fstab | Builtin::FstabRoot)) => match crate::builtins::mount_fstab_scoped(
                b"/etc/fstab",
                crate::builtins::FsckIo { stdin: self.devnull, out: self.console },
                if *b == Builtin::Fstab { crate::builtins::Scope::All } else { crate::builtins::Scope::RootOnly },
                None,
            ) {
                Ok((mounted, problems)) => {
                    self.open_selflog();
                    for p in &problems {
                        self.error(p.as_bytes());
                    }
                    say!(self, info, "mounted {mounted} fstab entries");
                    Ok(())
                }
                Err(e) => Err(e),
            },
            // Nothing configured: no helper process was prepared.
            Some(Builtin::Modules | Builtin::VconsoleKeymap | Builtin::VconsoleFont) => Ok(()),
            None => Err(sys::Errno::INVAL),
        };
        match result {
            Ok(()) => {
                self.units[idx as usize].last = Last::None;
                self.units[idx as usize].started_at = time::now_ns();
                self.units[idx as usize].completed = true;
                self.set_state(idx, State::Active);
                self.wake_dependents(idx);
            }
            Err(e) => self.fail(idx, Last::Builtin(e)),
        }
    }

    /// Logs it if the unit's last child could not set its `oom_score_adj`.
    /// The service keeps running: with the value it inherited.
    pub(crate) fn check_oom_error(&mut self, idx: u32) {
        let Some(err) = self.units[idx as usize].setup.as_ref().and_then(ExecSetup::take_oom_error) else { return };
        let configured = self.units[idx as usize].cfg.oom_score_adj;
        self.report_oom_error(idx, configured, err);
    }

    fn report_oom_error(&mut self, idx: u32, configured: Option<i32>, err: sys::Errno) {
        // A failed reset to the default only matters if it leaves the service
        // with PID 1's -1000 (and not, say, inside a container).
        let loud = configured.is_some() || crate::boot::pid1_oom_protected();
        if !loud && !self.cfg.debug {
            return;
        }
        let mut buf = [0u8; 320];
        let mut out = Out::new(&mut buf);
        let name = self.units[idx as usize].cfg.name.as_str();
        let _ = match configured {
            Some(v) => core::fmt::Write::write_fmt(&mut out, format_args!("{name}: cannot set oom_score_adj to {v}: {err}")),
            None if loud => core::fmt::Write::write_fmt(
                &mut out,
                format_args!("{name}: cannot reset oom_score_adj to 0 ({err}); it keeps PID 1's OOM immunity"),
            ),
            None => core::fmt::Write::write_fmt(&mut out, format_args!("{name}: cannot reset oom_score_adj to 0: {err}")),
        };
        if loud {
            self.error(out.as_bytes());
        } else {
            self.debug(out.as_bytes());
        }
    }

    /// Cleans up and marks failed a unit whose `SpawnPool` child failed before
    /// or at `execve` (already reaped by `SpawnPool::drain`).
    fn handle_async_spawn_fail(&mut self, idx: u32, pid: i32, err: SpawnError) {
        if self.pids.remove(pid).is_some() {
            self.live = self.live.saturating_sub(1);
        }
        if self.units[idx as usize].pid == pid {
            self.units[idx as usize].pid = 0;
        }
        self.close_output(idx);
        self.close_notify(idx);
        self.fail(idx, Last::Spawn(err));
    }

    /// Starts the unit's process. Everything it needs is set up first; the
    /// clone itself then only has to dup descriptors and exec.
    /// `pool`: the boot pool, if it is still running; `use_pool`: whether
    /// this unit may start in it (otherwise it is spawned synchronously).
    fn spawn_unit(&mut self, idx: u32, pool: Option<&mut BootPool>, use_pool: bool) {
        let now = time::now_ns();
        let pooled = pool.is_some() && use_pool;
        // A previous incarnation may have left its output pipe behind (a
        // grandchild still holding the write end); it must not accumulate.
        self.close_output(idx);
        self.close_notify(idx);
        let mut fds: [(RawFd, RawFd); 5] = [(0, 0); 5];
        let mut nfds = 0;
        let mut close_after: [RawFd; 3] = [0; 3];
        let mut nclose = 0;
        let mut ctty = None;
        let mut pipe_read = None;
        let mut notify_pair = None;
        let mut notify_bound = None;
        let mut failure = None;

        if let Some(tty) = self.units[idx as usize].tty_path.as_deref() {
            match sys::open(tty, sys::o::RDWR | sys::o::NOCTTY | sys::o::NONBLOCK, 0) {
                Ok(fd) => {
                    // Open non-blocking so a stalled serial port cannot hang PID 1,
                    // then restore blocking I/O for the child shell / getty.
                    let _ = sys::set_nonblocking(fd, false);
                    ctty = Some(fd);
                    close_after[nclose] = fd;
                    nclose += 1;
                    for target in 0..3 {
                        fds[nfds] = (fd, target);
                        nfds += 1;
                    }
                }
                Err(e) => failure = Some(Last::Tty(e)),
            }
        } else {
            let output = self.units[idx as usize].cfg.output;
            fds[nfds] = (self.devnull, 0);
            nfds += 1;
            let out = match output {
                Output::Console => self.console,
                Output::Inherit => 1,
                Output::Null => self.devnull,
                Output::Log => match sys::pipe_for_output() {
                    Ok([r, w]) => match self.fd_register(r, FD_OUTPUT, idx, sys::EPOLIN) {
                        Ok(()) => {
                            pipe_read = Some(r);
                            w
                        }
                        Err(_) => {
                            failure = Some(Last::Spawn(SpawnError { stage: Stage::Internal, errno: sys::Errno::NFILE }));
                            self.devnull
                        }
                    },
                    Err(e) => {
                        failure = Some(Last::Spawn(SpawnError { stage: Stage::Internal, errno: e }));
                        self.devnull
                    }
                },
            };
            for target in 1..3 {
                fds[nfds] = (out, target);
                nfds += 1;
            }
            if pipe_read.is_some() {
                close_after[nclose] = out;
                nclose += 1;
            }
        }

        // Readiness: a pipe as fd 3 in the service (a pipe, not a socket, so
        // that the service closing it shows up as end-of-file), plus a bound
        // socket for sd_notify-style clients.
        if failure.is_none() && self.units[idx as usize].cfg.ready == Ready::Notify {
            // PID 1 drains the read end until EAGAIN, so it does not block; the
            // service's end keeps ordinary blocking semantics.
            match sys::pipe_for_output() {
                Ok([parent, child]) => {
                    let parent_ready = self.fd_register(parent, FD_NOTIFY, idx, sys::EPOLIN).is_ok();
                    if !parent_ready {
                        sys::close_quiet(parent);
                        sys::close_quiet(child);
                        failure = Some(Last::Spawn(SpawnError { stage: Stage::Internal, errno: sys::Errno::NFILE }));
                    } else {
                        notify_pair = Some(parent);
                        if let Some(path) = self.units[idx as usize].notify_path.as_deref() {
                            let _ = sys::unlink(path);
                            if let Ok(bound) = sys::socket(sys::SOCK_DGRAM) {
                                let bound_ok = sys::SockAddrUn::new(path)
                                    .and_then(|sa| sys::bind(bound, &sa))
                                    .is_ok()
                                    && self.fd_register(bound, FD_NOTIFY, idx, sys::EPOLIN).is_ok();
                                if bound_ok {
                                    notify_bound = Some(bound);
                                }
                            }
                        }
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
                    let (pool_spawn, pool_for_drain) = if use_pool { (pool, None) } else { (None, pool) };
                    let r = if let Some(bp) = pool_spawn {
                        let setup_ptr = setup as *const ExecSetup;
                        // SAFETY: `self.units` is fixed for the duration of
                        // `start_boot_set` and `bp.pool.drain()` completes
                        // before returning or mutating any `ExecSetup`.
                        unsafe {
                            bp.pool.spawn(idx, setup_ptr, &fds[..nfds], ctty, true, &mut |u, pid, e| {
                                bp.fails.push((u, pid, e));
                            })
                        }
                    } else {
                        if let Some(bp) = pool_for_drain {
                            // Pool children are still in our memory: one with
                            // its own oom_score_adj would leak it into them.
                            if setup.oom_score_adj != crate::exec::DEFAULT_OOM_SCORE_ADJ {
                                bp.pool.drain(&mut |u, pid, e| bp.fails.push((u, pid, e)));
                            }
                        }
                        setup.spawn(&fds[..nfds], ctty, true)
                    };
                    match r {
                        Ok(pid) => Some(pid),
                        Err(e) => {
                            failure = Some(Last::Spawn(e));
                            None
                        }
                    }
                }
                None => {
                    failure = Some(Last::Spawn(SpawnError { stage: Stage::Internal, errno: sys::Errno::INVAL }));
                    None
                }
            }
        } else {
            None
        };

        for &fd in &close_after[..nclose] {
            sys::close_quiet(fd);
        }
        if !pooled {
            // A pooled child may not have got that far yet: checked after the drain.
            self.check_oom_error(idx);
        }
        match spawned {
            Some(pid) => {
                dbg!(self, "spawn {} as pid {pid}", self.units[idx as usize].cfg.name);
                self.pids.insert(pid, idx);
                self.live += 1;
                self.units[idx as usize].pid = pid;
                self.units[idx as usize].started_at = now;
                self.units[idx as usize].last = Last::None;
                self.units[idx as usize].completed = false;
                // PID 1 reads the service's output from this end and must
                // close it at end-of-file (see `drain_output`).
                self.units[idx as usize].out_fd = pipe_read;
                self.units[idx as usize].notify = notify_pair.map(|pair| crate::unit::Notify { pair, bound: notify_bound.unwrap_or(-1) });
                let (kind, ready, ready_timeout) = {
                    let u = &self.units[idx as usize];
                    (u.cfg.kind, u.cfg.ready, u.cfg.ready_timeout_ms)
                };
                if kind == Kind::Oneshot || ready == Ready::Notify {
                    self.set_state(idx, State::Starting);
                    if ready == Ready::Notify {
                        self.units[idx as usize].timer = Some((Timer::Ready, now + ms(ready_timeout)));
                    }
                } else {
                    if self.units[idx as usize].ready_at == 0 {
                        self.units[idx as usize].ready_at = now;
                    }
                    self.set_state(idx, State::Active);
                    self.wake_dependents(idx);
                }
            }
            None => {
                if let Some(fd) = pipe_read {
                    self.fd_close(fd);
                }
                if let Some(fd) = notify_pair {
                    self.fd_close(fd);
                }
                if let Some(fd) = notify_bound {
                    self.fd_close(fd);
                }
                if let Some(path) = self.units[idx as usize].notify_path.as_deref() {
                    let _ = sys::unlink(path);
                }
                self.fail(idx, failure.unwrap_or(Last::Invalid));
            }
        }
    }

    /// Creates the unit's `create_dirs` (owned by its user) before a start.
    /// Allocation-free: it runs on every restart, after the heap is sealed.
    ///
    /// The service user may own a parent of one of these directories (it
    /// owned the previous one on the list, say), so it could replace a
    /// component with a symlink: nothing here follows symlinks, and the
    /// owner is set through the directory's descriptor, never its path.
    fn make_unit_dirs(&mut self, idx: u32) {
        let owner = self.units[idx as usize].setup.as_ref().and_then(|s| s.user.as_ref()).map(|(uid, gid, _)| (*uid, *gid));
        let n = self.units[idx as usize].cfg.create_dirs().len();
        for k in 0..n {
            let r = sys::mkdirs_nofollow(self.units[idx as usize].cfg.create_dirs()[k].as_bytes(), 0o755, owner);
            if let Err(e) = r {
                let u = &self.units[idx as usize];
                let why = if e == sys::Errno::LOOP { " (a path component is a symlink; symlinks are not followed)" } else { "" };
                say!(self, error, "{}: cannot create {}: {e}{why}", u.cfg.name, u.cfg.create_dirs()[k]);
            }
        }
    }

    /// Marks the unit failed and lets dependents that needed it fail too.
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
        self.units[idx as usize].timer = None;
        self.units[idx as usize].last = last;
        if matches!(last, Last::Spawn(_) | Last::Tty(_)) {
            self.stats.spawn_failures += 1;
        }
        self.set_state(idx, State::Failed);
        self.wake_dependents(idx);
    }

    /// Schedules a fresh look at everything waiting on this unit.
    pub(crate) fn wake_dependents(&mut self, idx: u32) {
        let n = self.units[idx as usize].dependents.len();
        for k in 0..n {
            let d = self.units[idx as usize].dependents[k];
            if self.units[d as usize].state == State::Waiting && self.units[d as usize].want {
                self.pending.push(d);
            }
        }
    }

    pub(crate) fn close_notify(&mut self, idx: u32) {
        if let Some(path) = self.units[idx as usize].notify_path.as_deref() {
            let _ = sys::unlink(path);
        }
        if let Some(n) = self.units[idx as usize].notify.take() {
            if n.pair >= 0 {
                self.fd_close(n.pair);
            }
            if n.bound >= 0 {
                self.fd_close(n.bound);
            }
        }
    }

    /// Re-reads `graninit.conf` and `services.d/*.gran` on disk without
    /// disturbing running services. Temporarily unseals the heap for the
    /// reload and re-seals it immediately afterwards.
    #[cold]
    #[inline(never)]
    pub fn reload_config(&mut self) -> (usize, usize, usize, Vec<String>) {
        // Callers refuse it during a shutdown: the shutdown holds unit
        // indices (`exec_stops`) that a reload would reshuffle.
        debug_assert!(self.shutdown.is_none());
        crate::heap::unseal_heap();
        let res = self.reload_config_inner();
        crate::heap::seal_heap();
        res
    }

    fn reload_config_inner(&mut self) -> (usize, usize, usize, Vec<String>) {
        let mut errors: Vec<String> = Vec::new();
        if let Some(cfg) = crate::init::load_config(&mut errors) {
            self.cfg = cfg;
            self.cfg.debug |= self.cli.debug;
            self.cfg.quiet |= self.cli.quiet;
        }
        let loaded = self.load_units(&mut errors);
        let mut cfgs = loaded.units;
        let n_user = cfgs.len();

        loader::add_gettys(&self.cfg.getty, &mut cfgs);
        if !cfgs.iter().any(|u| u.name == "rescue-sh") {
            let mut c = UnitCfg::new("rescue-sh", "built-in");
            c.tty = Some("/dev/console".to_string());
            c.exec = vec!["/bin/sh".to_string()];
            c.boot = false;
            c.rescue = true;
            c.env.push(("PS1".to_string(), "graninit rescue# ".to_string()));
            cfgs.push(c);
        }

        let mut order = loaded.order;
        order.extend(n_user as u32..cfgs.len() as u32);

        let shared_env = match self.default_env_block() {
            Ok(e) => e,
            Err(e) => {
                errors.push(e);
                EnvBlock::new(&[("PATH".to_string(), DEFAULT_PATH.to_string())]).unwrap()
            }
        };

        let mut new_units = Vec::with_capacity(cfgs.len());
        for cfg in cfgs {
            let name = cfg.name.clone();
            match self.build_unit(cfg, &shared_env) {
                Ok(unit) => new_units.push(unit),
                Err(e) => {
                    errors.push(e);
                    let mut c = UnitCfg::new(&name, "built-in");
                    c.boot = false;
                    let mut unit = Unit::new(c);
                    unit.state = State::Failed;
                    unit.last = Last::Invalid;
                    new_units.push(unit);
                }
            }
        }

        let old_units = core::mem::take(&mut self.units);
        let old_slab = core::mem::replace(&mut self.partial_slab, MmapBuf::empty());
        let mut preserved_partials: Vec<(usize, Vec<u8>)> = Vec::new();
        let mut matched: Vec<bool> = alloc::vec![false; new_units.len()];
        let mut updated = 0usize;
        let mut removed = 0usize;

        for mut old in old_units {
            if let Some(pos) = new_units.iter().position(|u| u.cfg.name == old.cfg.name) {
                matched[pos] = true;
                updated += 1;
                let dst = &mut new_units[pos];
                let old_slot = old.partial_slot as usize;
                let old_len = old.partial_len as usize;
                if old_len > 0 && old_slot != u32::MAX as usize && (old_slot + 1) * PARTIAL_CAP <= old_slab.len() {
                    let base = old_slot * PARTIAL_CAP;
                    preserved_partials.push((pos, old_slab[base..base + old_len].to_vec()));
                }
                // Preserve live runtime state and open descriptors.
                if (dst.last != Last::Invalid && dst.last != Last::Masked) || old.pid != 0 {
                    dst.state = old.state;
                    dst.want = old.want;
                    dst.pid = old.pid;
                    dst.started_at = old.started_at;
                    dst.ready_at = old.ready_at;
                    dst.restarts = old.restarts;
                    dst.burst = old.burst;
                    dst.timer = old.timer;
                    dst.out_fd = old.out_fd.take();
                    dst.notify = old.notify.take();
                    dst.log = old.log.take();
                    dst.log_warned = old.log_warned;
                    dst.last = old.last;
                    dst.restart_after_stop = old.restart_after_stop;
                    dst.completed = old.completed;
                    dst.has_cgroup = old.has_cgroup;
                    dst.stop_pgid = old.stop_pgid;
                } else {
                    // The new configuration is broken and nothing runs. Yet a
                    // process the old one started in the background may still
                    // write to the unit's output pipe (or notify socket): the
                    // placeholder keeps them, and the log they go to. Dropped
                    // here, they would stay in epoll mapped to the unit's old
                    // index, which after the reload is some other unit's, or
                    // past the end of the list.
                    dst.out_fd = old.out_fd.take();
                    dst.notify = old.notify.take();
                    dst.log = old.log.take();
                    dst.log_path = old.log_path.take();
                    dst.log_warned = old.log_warned;
                    dst.cfg.output = old.cfg.output;
                }
            } else if old.pid != 0 || old.out_fd.is_some() || old.notify.is_some() {
                // Keep live deleted units supervised until stopped.
                let pos = new_units.len();
                let old_slot = old.partial_slot as usize;
                let old_len = old.partial_len as usize;
                if old_len > 0 && old_slot != u32::MAX as usize && (old_slot + 1) * PARTIAL_CAP <= old_slab.len() {
                    let base = old_slot * PARTIAL_CAP;
                    preserved_partials.push((pos, old_slab[base..base + old_len].to_vec()));
                }
                old.cfg.boot = false;
                old.partial_slot = u32::MAX;
                old.partial_len = 0;
                order.push(pos as u32);
                new_units.push(old);
                matched.push(true);
            } else {
                if old.has_cgroup {
                    crate::cgroups::remove_unit(&old.cfg.name);
                }
                if let Some(log) = old.log.take() {
                    sys::close_quiet(log.fd);
                }
                removed += 1;
            }
        }
        let added = matched.iter().filter(|&&m| !m).count();

        // Assign partial slots and copy any preserved partial lines.
        let mut logged_slots: u32 = 0;
        for u in &mut new_units {
            if u.cfg.logs_output() {
                u.partial_slot = logged_slots;
                logged_slots += 1;
            } else {
                u.partial_slot = u32::MAX;
            }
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

        // Rebuild dependency links and reverse edges.
        let mut links: Vec<(Vec<u32>, Vec<u32>)> = Vec::with_capacity(new_units.len());
        let mut dependents: Vec<Vec<u32>> = vec![Vec::new(); new_units.len()];
        for i in 0..new_units.len() {
            let find = |n: &str| new_units.iter().position(|u| u.cfg.name == n).map(|d| d as u32);
            let needs: Vec<u32> = new_units[i].cfg.needs.iter().filter_map(|n| find(n)).collect();
            let after: Vec<u32> = new_units[i].cfg.after.iter().filter_map(|n| find(n)).collect();
            for &d in needs.iter().chain(after.iter()) {
                if !dependents[d as usize].contains(&(i as u32)) {
                    dependents[d as usize].push(i as u32);
                }
            }
            links.push((needs, after));
        }
        let edges: usize = dependents.iter().map(Vec::len).sum();
        for ((unit, (needs, after)), deps) in new_units.iter_mut().zip(links).zip(dependents) {
            unit.needs = needs;
            unit.after = after;
            unit.dependents = deps;
        }

        // Rebuild pid map, fd->unit index table, and live/starting counts.
        self.pids = PidMap::with_capacity(new_units.len() + 16);
        self.live = 0;
        self.starting = 0;
        self.groups_stopping = 0;
        for (i, u) in new_units.iter().enumerate() {
            let idx = i as u32;
            if u.pid > 0 {
                self.pids.insert(u.pid, idx);
                self.live += 1;
            }
            if matches!(u.state, State::Waiting | State::Starting) {
                self.starting += 1;
            }
            if u.stop_pgid != 0 {
                self.groups_stopping += 1;
            }
            if let Some(fd) = u.out_fd {
                if fd >= 0 && (fd as usize) < MAX_FDS {
                    self.set_fd_slot(fd as usize, FdKind { kind: FD_OUTPUT, unit: idx });
                }
            }
            if let Some(n) = &u.notify {
                if n.pair >= 0 && (n.pair as usize) < MAX_FDS {
                    self.set_fd_slot(n.pair as usize, FdKind { kind: FD_NOTIFY, unit: idx });
                }
                if n.bound >= 0 && (n.bound as usize) < MAX_FDS {
                    self.set_fd_slot(n.bound as usize, FdKind { kind: FD_NOTIFY, unit: idx });
                }
            }
        }

        self.pending = Vec::with_capacity(edges + 64);
        self.cyclic = loaded.cyclic;
        for &idx in &self.cyclic {
            if let Some(unit) = new_units.get_mut(idx as usize) {
                if unit.pid == 0 {
                    unit.state = State::Failed;
                    unit.last = Last::Cycle;
                }
            }
        }
        self.units = new_units;
        self.order = order;
        self.prepare_cgroups();
        for e in &errors {
            self.error(e.as_bytes());
        }
        say!(self, info, "reloaded config: {} units (+{added} ~{updated} -{removed})", self.units.len());
        (added, updated, removed, errors)
    }
}

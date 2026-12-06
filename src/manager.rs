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
use crate::unit::{Hook, Hooks, Last, PidMap, State, Timer, Unit};

pub const VERSION: &str = env!("CARGO_PKG_VERSION");
pub const DEFAULT_PATH: &str = "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";

/// Where a supervisor keeps its files: `/run/graninit` for PID 1, the user's
/// own runtime and config directories for `graninit --user`.
pub struct RunPaths {
    /// A `graninit --user` supervisor, not PID 1: no kernel work, nothing
    /// outside its own children is ever signalled.
    pub user: bool,
    /// Directory of the control socket and the notify sockets.
    pub dir: String,
    pub control: Vec<u8>,
    pub notify: String,
    /// `graninit.conf`.
    pub conf: Vec<u8>,
    /// Drop-ins and masks (`graninit enable/disable/mask/edit` write here).
    pub overrides: String,
    /// `$XDG_CONFIG_HOME/graninit` and `$XDG_STATE_HOME/graninit` of a user
    /// session; empty for PID 1.
    pub conf_home: String,
    pub state_dir: String,
    /// Variables the supervisor was started with that its units inherit.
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

    pub(crate) fn inherited_val(&self, key: &str) -> Option<&str> {
        for (k, v) in &self.inherited_env {
            if k == key && !v.is_empty() {
                return Some(v.as_str());
            }
        }
        None
    }
}

/// Most variables `graninit --user import-env` can add, and how long they can be.
pub const MAX_IMPORTED: usize = 64;
pub const MAX_IMPORTED_VALUE: usize = 4096;

/// A clock before this (2020-09-13) has not been set: no catch-up, no stamps.
const SANE_CLOCK_S: i64 = 1_600_000_000;

/// Set in a `PidMap` value when the process is a unit's helper command
/// (`exec_pre`, `exec_post`, `exec_reload`), not the unit's own.
pub const HOOK_BIT: u32 = 1 << 31;

/// What the machine runs in, for `condition_virtualization`.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Virt {
    /// Not looked at: no unit has the condition.
    Unknown,
    Hardware,
    Vm,
    Container,
}

/// Binds and (for stream sockets) listens, as `spec` says. The descriptors are
/// blocking and close-on-exec: PID 1 only waits for them to become readable,
/// and the child gets its copies through `dup3`, which clears the flag.
/// Allocation-free apart from `mkdirs_nofollow`'s stack buffers; boot/reload only.
/// Opens the existing parent directory of `path` component-by-component with
/// `O_NOFOLLOW`, returning `(parent_dirfd, leaf_name)`.
fn open_parent_nofollow(path: &[u8]) -> sys::Res<(RawFd, &[u8])> {
    let Some(slash) = path.iter().rposition(|&b| b == b'/') else {
        return Err(sys::Errno::INVAL);
    };
    let leaf = &path[slash + 1..];
    if leaf.is_empty() || leaf == b"." || leaf == b".." {
        return Err(sys::Errno::INVAL);
    }
    if slash > 0 {
        sys::mkdirs_nofollow(&path[..slash], 0o755, None)?;
    }
    let mut dir = sys::open(b"/", sys::o::PATH | sys::o::DIRECTORY | sys::o::CLOEXEC, 0)?;
    if slash > 0 {
        for comp in path[..slash]
            .split(|&b| b == b'/')
            .filter(|c| !c.is_empty() && *c != b".")
        {
            if comp == b".." {
                sys::close_quiet(dir);
                return Err(sys::Errno::INVAL);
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
    }
    Ok((dir, leaf))
}

fn resolve_uid_gid(spec: &crate::config::SocketSpec) -> Option<(u32, u32)> {
    if spec.user.is_none() && spec.group.is_none() {
        return None;
    }
    let (uid, gid) = match &spec.user {
        Some(u) => match crate::builtins::resolve_user(u, spec.group.as_deref()) {
            Ok((u, g, _)) => (u, if spec.group.is_some() { g } else { u32::MAX }),
            Err(_) => return None,
        },
        None => {
            let g = spec.group.as_ref()?;
            let gid = match g.parse::<u32>() {
                Ok(id) => id,
                Err(_) => {
                    let text = sys::read_file(b"/etc/group", 4 << 20).ok()?;
                    text.split(|&b| b == b'\n').find_map(|line| {
                        let mut parts = line.split(|&b| b == b':');
                        let (Some(name), Some(_pw), Some(id_b)) = (parts.next(), parts.next(), parts.next()) else {
                            return None;
                        };
                        if name == g.as_bytes() {
                            core::str::from_utf8(id_b).ok()?.parse::<u32>().ok()
                        } else {
                            None
                        }
                    })?
                }
            };
            (u32::MAX, gid)
        }
    };
    Some((uid, gid))
}

fn resolve_sock_owner(spec: &crate::config::SocketSpec, dirfd: RawFd, leaf: &[u8], expected_ifmt: u32) {
    let Some((uid, gid)) = resolve_uid_gid(spec) else {
        return;
    };
    if let Ok(st) = sys::fstatat_in(dirfd, leaf, sys::AT_SYMLINK_NOFOLLOW) {
        if st.mode & 0o170000 == expected_ifmt {
            let _ = sys::fchownat(dirfd, leaf, uid, gid, sys::AT_SYMLINK_NOFOLLOW);
        }
    }
}

fn bind_socket(spec: &crate::config::SocketSpec) -> sys::Res<RawFd> {
    use crate::config::{SockAddr, SockKind};
    let stream_like = matches!(spec.kind, SockKind::UnixStream | SockKind::UnixSeq | SockKind::Tcp);
    let fd = match (spec.kind, &spec.addr) {
        (SockKind::Fifo, SockAddr::Path(p)) => {
            return open_fifo(p.as_bytes(), spec.mode, spec);
        }
        (SockKind::UnixStream | SockKind::UnixDgram | SockKind::UnixSeq, SockAddr::Path(p)) => {
            let ty = match spec.kind {
                SockKind::UnixStream => sys::SOCK_STREAM,
                SockKind::UnixDgram => sys::SOCK_DGRAM,
                _ => sys::SOCK_SEQPACKET,
            };
            let (dirfd, leaf) = prepare_path(p.as_bytes(), |df, lf, st| {
                (st.mode & 0o170000 == 0o140000) || (st.is_symlink() && sys::fstatat_in(df, lf, 0).is_err())
            })?;
            let fd = match sys::socket_raw(sys::AF_UNIX, ty) {
                Ok(fd) => fd,
                Err(e) => {
                    sys::close_quiet(dirfd);
                    return Err(e);
                }
            };
            // Created with exactly its mode: nobody connects through a wider one meanwhile.
            let old = sys::umask(0o777 & !spec.mode);
            let r = sys::SockAddrUn::new(p.as_bytes()).and_then(|sa| sys::bind(fd, &sa));
            sys::umask(old);
            if let Err(e) = r {
                sys::close_quiet(fd);
                sys::close_quiet(dirfd);
                return Err(e);
            }
            resolve_sock_owner(spec, dirfd, leaf, 0o140000);
            sys::close_quiet(dirfd);
            fd
        }
        (SockKind::UnixStream | SockKind::UnixDgram | SockKind::UnixSeq, SockAddr::Abstract(name)) => {
            let ty = match spec.kind {
                SockKind::UnixStream => sys::SOCK_STREAM,
                SockKind::UnixDgram => sys::SOCK_DGRAM,
                _ => sys::SOCK_SEQPACKET,
            };
            let fd = sys::socket_raw(sys::AF_UNIX, ty)?;
            let r = sys::SockAddrUn::abstract_addr(name.as_bytes()).and_then(|(sa, len)| sys::bind_len(fd, &sa, len));
            if let Err(e) = r {
                sys::close_quiet(fd);
                return Err(e);
            }
            fd
        }
        (SockKind::Netlink, SockAddr::Netlink { proto, groups }) => {
            let fd = sys::socket_proto(sys::AF_NETLINK, sys::SOCK_RAW, *proto)?;
            if let Err(e) = sys::bind_nl(fd, 0, *groups) {
                sys::close_quiet(fd);
                return Err(e);
            }
            return Ok(fd);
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
                SockAddr::Path(_) | SockAddr::Abstract(_) | SockAddr::Netlink { .. } => Err(sys::Errno::INVAL),
            };
            if let Err(e) = r {
                sys::close_quiet(fd);
                return Err(e);
            }
            fd
        }
        _ => return Err(sys::Errno::INVAL),
    };
    if stream_like {
        if let Err(e) = sys::listen(fd, 128) {
            sys::close_quiet(fd);
            return Err(e);
        }
    }
    Ok(fd)
}

/// Makes the directory of `path` and clears a stale entry of the kind `stale`
/// accepts relative to its `O_NOFOLLOW` parent descriptor, returning `(dirfd, leaf)`.
fn prepare_path(path: &[u8], stale: impl Fn(RawFd, &[u8], &sys::Stat) -> bool) -> sys::Res<(RawFd, &[u8])> {
    let (dirfd, leaf) = open_parent_nofollow(path)?;
    match sys::fstatat_in(dirfd, leaf, sys::AT_SYMLINK_NOFOLLOW) {
        Ok(st) if stale(dirfd, leaf, &st) => {
            if let Err(e) = sys::unlinkat(dirfd, leaf, 0) {
                sys::close_quiet(dirfd);
                return Err(e);
            }
            Ok((dirfd, leaf))
        }
        Ok(_) => {
            sys::close_quiet(dirfd);
            Err(sys::Errno::EXIST)
        }
        Err(sys::Errno::NOENT) => Ok((dirfd, leaf)),
        Err(e) => {
            sys::close_quiet(dirfd);
            Err(e)
        }
    }
}

fn open_fifo(path: &[u8], mode: u32, spec: &crate::config::SocketSpec) -> sys::Res<RawFd> {
    let (dirfd, leaf) = open_parent_nofollow(path)?;
    let me = sys::geteuid();
    let wanted_uid = resolve_uid_gid(spec).map(|(u, _)| u).filter(|&u| u != u32::MAX);
    match sys::fstatat_in(dirfd, leaf, sys::AT_SYMLINK_NOFOLLOW) {
        Ok(st) if st.mode & 0o170000 == sys::S_IFIFO => {
            if st.uid != me && st.uid != 0 && wanted_uid != Some(st.uid) {
                sys::close_quiet(dirfd);
                return Err(sys::Errno::PERM);
            }
        }
        Ok(_) => {
            sys::close_quiet(dirfd);
            return Err(sys::Errno::EXIST);
        }
        Err(sys::Errno::NOENT) => {
            let old = sys::umask(0);
            let r = sys::mkfifoat(dirfd, leaf, mode);
            sys::umask(old);
            if let Err(e) = r {
                sys::close_quiet(dirfd);
                return Err(e);
            }
        }
        Err(e) => {
            sys::close_quiet(dirfd);
            return Err(e);
        }
    }
    // Read-write via dirfd with O_NOFOLLOW: never follows symlinks or blocks on open.
    let fd = match sys::openat(dirfd, leaf, sys::o::RDWR | sys::o::NOFOLLOW | sys::o::CLOEXEC, 0) {
        Ok(fd) => fd,
        Err(e) => {
            sys::close_quiet(dirfd);
            return Err(e);
        }
    };
    if !matches!(sys::fstat(fd), Ok(st) if st.mode & 0o170000 == sys::S_IFIFO) {
        sys::close_quiet(fd);
        sys::close_quiet(dirfd);
        return Err(sys::Errno::INVAL);
    }
    let _ = sys::chmod(fd, mode);
    resolve_sock_owner(spec, dirfd, leaf, sys::S_IFIFO);
    sys::close_quiet(dirfd);
    Ok(fd)
}

/// Looks at the machine once. Allocates (reads files): boot or reload only.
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
/// A socket PID 1 holds for a unit that is not running (`State::Listening`).
pub const FD_SOCKET_ACT: u8 = 6;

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
    pub events: [u64; 7],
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
    pub(crate) rt: RunPaths,
    /// `/dev/watchdog` (or -1), how often it is petted, when next, and how
    /// long its absence is tolerated (a driver loaded after boot).
    /// `/etc/localtime`, read when a unit's `cron` needs it (UTC otherwise).
    pub(crate) tz: crate::tzif::TzRules,
    /// Where `persistent` timers keep the time of their last run.
    pub(crate) stamp_dir: String,
    pub(crate) wd_fd: RawFd,
    pub(crate) wd_next_ns: u64,
    pub(crate) wd_retry_until: u64,
    /// Variables added with `import-env`; they outlive a reload.
    pub(crate) imported_env: Vec<(String, String)>,
    /// Detected when a unit has `condition_virtualization`.
    pub(crate) virt: Virt,
    /// Depth of `binds_to` propagation (a cycle must not recurse for ever).
    pub(crate) bind_depth: u8,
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
    /// Number of units with an armed `Unit::timer`.
    pub(crate) active_timers: u32,
    /// Number of units with a non-zero `Unit::hook_deadline`.
    pub(crate) active_hooks: u32,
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

/// Resolves the dependency names of every unit to indices and builds the
/// reverse edges (`dependents`). Returns the number of edges.
///
/// A target is ordered after what it wants (so it is up once those have
/// settled); any other unit's `wants` only pull units in. A `wants` or
/// `wanted_by` naming a unit that does not exist is ignored.
pub(crate) fn link_units(units: &mut [Unit]) -> usize {
    let any = units.iter().any(|u| {
        !u.cfg.needs.is_empty() || !u.cfg.after.is_empty() || !u.cfg.wants().is_empty() || !u.cfg.wanted_by().is_empty() || !u.cfg.binds_to().is_empty() || !u.cfg.conflicts().is_empty()
    });
    if !any {
        return 0;
    }
    let n = units.len();
    let name_idx = NameIndex::build(n, |i| units[i].cfg.name.as_str());
    let find = |units: &[Unit], name: &str| name_idx.get(name, |k| units[k].cfg.name.as_str()).map(|d| d as u32);
    let mut needs: Vec<Vec<u32>> = Vec::with_capacity(n);
    let mut after: Vec<Vec<u32>> = Vec::with_capacity(n);
    let mut wants: Vec<Vec<u32>> = Vec::with_capacity(n);
    for i in 0..n {
        let resolve = |names: &[String]| -> Vec<u32> { names.iter().filter_map(|nm| find(units, nm)).collect() };
        let mut nd = resolve(&units[i].cfg.needs);
        // `binds_to` needs as well, and the other end remembers who is bound to it.
        for b in resolve(units[i].cfg.binds_to()) {
            if !nd.contains(&b) {
                nd.push(b);
            }
        }
        needs.push(nd);
        after.push(resolve(&units[i].cfg.after));
        wants.push(resolve(units[i].cfg.wants()));
    }
    for i in 0..n {
        for name in units[i].cfg.wanted_by() {
            if let Some(t) = find(units, name) {
                if t as usize != i && !wants[t as usize].contains(&(i as u32)) {
                    wants[t as usize].push(i as u32);
                }
            }
        }
    }
    let mut dependents: Vec<Vec<u32>> = vec![Vec::new(); n];
    let mut bound_by: Vec<Vec<u32>> = vec![Vec::new(); n];
    let mut conflicts: Vec<Vec<u32>> = vec![Vec::new(); n];
    for i in 0..n {
        for name in units[i].cfg.binds_to() {
            if let Some(t) = find(units, name) {
                if t as usize != i && !bound_by[t as usize].contains(&(i as u32)) {
                    bound_by[t as usize].push(i as u32);
                }
            }
        }
        // Conflicts go both ways; the other side is woken when this one stops.
        for name in units[i].cfg.conflicts() {
            if let Some(t) = find(units, name) {
                if t as usize != i {
                    if !conflicts[i].contains(&t) {
                        conflicts[i].push(t);
                    }
                    if !conflicts[t as usize].contains(&(i as u32)) {
                        conflicts[t as usize].push(i as u32);
                    }
                }
            }
        }
    }
    for i in 0..n {
        for &c in &conflicts[i] {
            if !dependents[c as usize].contains(&(i as u32)) {
                dependents[c as usize].push(i as u32);
            }
        }
        if units[i].cfg.kind == Kind::Target {
            for &w in &wants[i] {
                if w as usize != i && !after[i].contains(&w) {
                    after[i].push(w);
                }
            }
        }
        for &d in needs[i].iter().chain(after[i].iter()) {
            if !dependents[d as usize].contains(&(i as u32)) {
                dependents[d as usize].push(i as u32);
            }
        }
    }
    let edges = dependents.iter().map(Vec::len).sum();
    for (i, unit) in units.iter_mut().enumerate() {
        unit.needs = core::mem::take(&mut needs[i]);
        unit.after = core::mem::take(&mut after[i]);
        unit.wants = core::mem::take(&mut wants[i]);
        unit.bound_by = core::mem::take(&mut bound_by[i]);
        unit.conflicts = core::mem::take(&mut conflicts[i]);
        unit.dependents = core::mem::take(&mut dependents[i]);
    }
    edges
}

pub(crate) struct BootPool {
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
        Self::new_with(cfg, t0, RunPaths::system())
    }

    /// A supervisor with its own files: `rt.user` makes it a per-user one.
    pub fn new_with(cfg: GlobalCfg, t0: u64, rt: RunPaths) -> sys::Res<Manager> {
        let devnull = sys::open(b"/dev/null", sys::o::RDWR, 0)?;
        // Non-blocking so a stalled console can never stall PID 1.
        let console = if rt.user { 2 } else { sys::open(b"/dev/console", sys::o::WRONLY | sys::o::NOCTTY | sys::o::NONBLOCK, 0).unwrap_or(1) };
        let epfd = sys::epoll_create()?;
        let mut mask = sys::sigbit(sys::SIGCHLD) | sys::sigbit(sys::SIGINT) | sys::sigbit(sys::SIGPWR);
        if rt.user {
            // A user session ends when it is told to (logout, or its login\n            // manager going away).
            mask |= sys::sigbit(sys::SIGTERM) | sys::sigbit(sys::SIGHUP);
        }
        sys::sigprocmask(sys::SIG_BLOCK, mask)?;
        let sigfd = sys::signalfd(mask)?;

        let arena = MmapBuf::new(ARENA_TOTAL)?;
        let fds = arena.region(ARENA_FDS_OFF, ARENA_FDS_LEN);
        let inbuf = arena.region(ARENA_INBUF_OFF, ARENA_INBUF_LEN);
        let outbuf = arena.region(ARENA_OUTBUF_OFF, ARENA_OUTBUF_LEN);
        let reply = arena.region(ARENA_REPLY_OFF, ARENA_REPLY_LEN);

        let mut m = Manager {
            cfg,
            rt,
            tz: crate::tzif::TzRules::utc(),
            stamp_dir: String::new(),
            wd_fd: -1,
            wd_next_ns: 0,
            wd_retry_until: 0,
            imported_env: Vec::new(),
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
            active_timers: 0,
            active_hooks: 0,
            t0,
            boot_done: None,
            shutdown: None,
            stats: Stats::default(),
            rescue: false,
            owner: sys::geteuid(),
            virt: Virt::Unknown,
            bind_depth: 0,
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
        let off = fd * 4;
        if let Some(slot) = self.fds.get_mut(off..off + 4) {
            slot.copy_from_slice(&bytes);
        }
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
        if let Some(slot) = self.fds.get(off..off + 4) {
            let v = u32::from_ne_bytes([slot[0], slot[1], slot[2], slot[3]]);
            FdKind::unpack(v)
        } else {
            FdKind { kind: FD_FREE, unit: 0 }
        }
    }

    pub(crate) fn set_timer(&mut self, idx: u32, val: Option<(Timer, u64)>) {
        let Some(u) = self.units.get_mut(idx as usize) else { return };
        match (u.timer.is_some(), val.is_some()) {
            (false, true) => self.active_timers += 1,
            (true, false) => self.active_timers = self.active_timers.saturating_sub(1),
            _ => {}
        }
        u.timer = val;
    }

    pub(crate) fn take_timer(&mut self, idx: u32) -> Option<(Timer, u64)> {
        let u = self.units.get_mut(idx as usize)?;
        let prev = u.timer.take();
        if prev.is_some() {
            self.active_timers = self.active_timers.saturating_sub(1);
        }
        prev
    }

    pub(crate) fn set_hook_deadline(&mut self, idx: u32, deadline: u64) {
        let Some(u) = self.units.get_mut(idx as usize) else { return };
        match (u.hook_deadline != 0, deadline != 0) {
            (false, true) => self.active_hooks += 1,
            (true, false) => self.active_hooks = self.active_hooks.saturating_sub(1),
            _ => {}
        }
        u.hook_deadline = deadline;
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
        let opts = LoadOpts { overrides: Some(&self.rt.overrides), masks: &masks };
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

        // Built-in gettys, one per configured tty (a user session has none).
        if !self.rt.user {
            loader::add_gettys(&self.cfg.getty, &mut cfgs);
        }

        // The rescue shell keeps a misconfigured system reachable.
        if !self.rt.user && !cfgs.iter().any(|u| u.name == "rescue-sh") {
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
        let mut used_dyn_uids: Vec<u32> = Vec::new();
        for cfg in cfgs {
            let name = cfg.name.clone();
            match self.build_unit(cfg, &shared_env, &mut used_dyn_uids) {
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

        let edges = link_units(&mut units);

        self.pending = Vec::with_capacity(edges + units.len() + 64);
        self.pids = PidMap::with_capacity(units.len() * 2 + 16);
        self.cyclic = loaded.cyclic;
        for &idx in &self.cyclic {
            if let Some(unit) = units.get_mut(idx as usize) {
                unit.state = State::Failed;
                unit.last = Last::Cycle;
            }
        }
        self.units = units;
        self.prepare_sockets();
        self.prepare_timers();
        self.detect_virt_if_needed();
        self.order = order;
        for e in &errors {
            self.error(e.as_bytes());
        }
        errors
    }

    fn build_unit(&mut self, cfg: UnitCfg, shared_env: &Rc<EnvBlock>, used_dyn_uids: &mut Vec<u32>) -> Result<Unit, String> {
        self.build_unit_with_dyn(cfg, shared_env, used_dyn_uids, None)
    }

    fn build_unit_with_dyn(
        &mut self,
        cfg: UnitCfg,
        shared_env: &Rc<EnvBlock>,
        used_dyn_uids: &mut Vec<u32>,
        fixed_dyn_uid: Option<u32>,
    ) -> Result<Unit, String> {
        let name = cfg.name.clone();
        let mut cfg = cfg;
        if cfg.masked {
            let mut u = Unit::new(cfg);
            u.state = State::Failed;
            u.last = Last::Masked;
            return Ok(u);
        }
        if cfg.kind == Kind::Target {
            return Ok(Unit::new(cfg));
        }
        if self.rt.user {
            let uid = sys::geteuid();
            let raw_rt = self
                .rt
                .inherited_val("XDG_RUNTIME_DIR")
                .unwrap_or_else(|| self.rt.dir.strip_suffix("/graninit").unwrap_or(&self.rt.dir));
            let runtime = if raw_rt.starts_with('/') && !raw_rt.split('/').any(|c| c == "..") && !raw_rt.contains('\0') {
                raw_rt
            } else {
                self.rt.dir.strip_suffix("/graninit").unwrap_or(&self.rt.dir)
            };
            let raw_home = self.rt.inherited_val("HOME").unwrap_or("/");
            let home = if raw_home.starts_with('/') && !raw_home.split('/').any(|c| c == "..") && !raw_home.contains('\0') {
                raw_home
            } else {
                "/"
            };
            let uid_fallback;
            let user = match self.rt.inherited_val("USER").or_else(|| self.rt.inherited_val("LOGNAME")) {
                Some(u) if !u.is_empty() && !u.contains('/') && !u.contains("..") && !u.contains('\0') => u,
                _ => {
                    uid_fallback = alloc::format!("{uid}");
                    &uid_fallback
                }
            };
            cfg.expand_user_specifiers(runtime, home, user, uid);
        }
        if !cfg.create_dirs().is_empty() {
            cfg.normalize_create_dirs(crate::config::run_alias_holds);
        }
        let mut u = Unit::new(cfg);
        if let Some(tty) = u.cfg.tty.clone() {
            u.tty_path = Some(if tty.starts_with('/') { tty.into_bytes() } else { format!("/dev/{tty}").into_bytes() });
        }

        let has_sockets = !u.cfg.sockets().is_empty();
        let wd_ms = u.cfg.watchdog_ms();
        let needs_notify_env = matches!(u.cfg.ready, Ready::Notify | Ready::Forking) || wd_ms > 0;
        let needs_custom_env = !u.cfg.env.is_empty() || !u.cfg.env_file.is_empty() || needs_notify_env || has_sockets;
        let has_root_hook = u
            .cfg
            .exec_pre()
            .iter()
            .chain(u.cfg.exec_post().iter())
            .chain(u.cfg.exec_reload())
            .any(|argv| argv.first().is_some_and(|p| parse_hook_prefixes(p).1));
        // What the helper commands get: the same, minus LISTEN_*: they are not
        // handed the sockets, so they must not think they have them.
        // `+` root hooks additionally omit service-controlled `env_file`.
        let mut hook_env: Option<Rc<EnvBlock>> = None;
        let mut root_hook_env: Option<Rc<EnvBlock>> = None;
        let env_block = if needs_custom_env {
            let mut env = self.cfg.env.clone();
            if has_root_hook && !u.cfg.env_file.is_empty() {
                let mut r_env = self.cfg.env.clone();
                for (k, v) in &u.cfg.env {
                    if let Some(pos) = r_env.iter().position(|(ek, _)| ek == k) {
                        r_env[pos].1 = v.clone();
                    } else {
                        r_env.push((k.clone(), v.clone()));
                    }
                }
                if !r_env.iter().any(|(k, _)| k == "PATH") {
                    r_env.insert(0, ("PATH".to_string(), DEFAULT_PATH.to_string()));
                }
                if needs_notify_env {
                    let path = format!("{}/{name}", self.rt.notify);
                    r_env.push(("NOTIFY_SOCKET".to_string(), path));
                }
                root_hook_env = Some(EnvBlock::new(&r_env).map_err(|e| format!("{name}: {e}"))?);
            }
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
            if needs_notify_env {
                let path = format!("{}/{name}", self.rt.notify);
                env.push(("NOTIFY_SOCKET".to_string(), path.clone()));
                u.notify_path = Some(path.into_bytes());
            }
            if has_sockets || wd_ms > 0 {
                hook_env = Some(EnvBlock::new(&env).map_err(|e| format!("{name}: {e}"))?);
                // sd_listen_fds(3) and sd_watchdog_enabled(3): the pids are
                // filled in by each child.
                if has_sockets {
                    env.push(("LISTEN_FDS".to_string(), u.cfg.sockets().len().to_string()));
                    let names: Vec<&str> = u.cfg.sockets().iter().map(|s| s.name.as_str()).collect();
                    env.push(("LISTEN_FDNAMES".to_string(), names.join(":")));
                }
                if wd_ms > 0 {
                    env.push(("WATCHDOG_USEC".to_string(), (wd_ms * 1000).to_string()));
                }
                EnvBlock::new_with_pids(&env, has_sockets, wd_ms > 0).map_err(|e| format!("{name}: {e}"))?
            } else {
                EnvBlock::new(&env).map_err(|e| format!("{name}: {e}"))?
            }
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
            u.setup_stop = Some(ExecSetup::with_env(&stop, Rc::clone(&env_block)).map_err(|e| format!("{name}: exec_stop: {e}"))?);
        }
        let resolved_ids = if let Some(user) = u.cfg.user.clone() {
            match crate::builtins::resolve_user(&user, u.cfg.group.as_deref()) {
                Ok(ids) => Some(ids),
                Err(_) if u.cfg.dynamic_user() => {
                    let uid = match fixed_dyn_uid {
                        Some(p) => p,
                        None => allocate_dynamic_uid_system(&name, used_dyn_uids)
                            .ok_or_else(|| format!("{name}: cannot allocate dynamic UID in 61184..=65519"))?,
                    };
                    Some((uid, uid, Vec::new()))
                }
                Err(e) => return Err(format!("{name}: {e}")),
            }
        } else if u.cfg.dynamic_user() {
            let uid = match fixed_dyn_uid {
                Some(p) => p,
                None => allocate_dynamic_uid_system(&name, used_dyn_uids)
                    .ok_or_else(|| format!("{name}: cannot allocate dynamic UID in 61184..=65519"))?,
            };
            Some((uid, uid, Vec::new()))
        } else {
            None
        };
        if let Some(ids) = resolved_ids {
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
        let use_setattr = self.cfg.sandbox_mount_setattr;
        let use_openat2 = self.cfg.sandbox_openat2;
        let make_sandbox = |cfg: &UnitCfg| -> Result<Option<alloc::boxed::Box<crate::sandbox::SandboxSetup>>, String> {
            match cfg.sandbox() {
                Some(sb) => Ok(Some(alloc::boxed::Box::new(crate::sandbox::SandboxSetup::new(sb, cfg.create_dirs(), use_setattr, use_openat2).map_err(|e| format!("{}: {e}", cfg.name))?))),
                None => Ok(None),
            }
        };
        if let Some(setup) = u.setup.as_mut() {
            setup.sandbox = make_sandbox(&u.cfg)?;
        }
        // Helper commands run as the service does: same environment, user,
        // limits and directory.
        if !u.cfg.exec_pre().is_empty() || !u.cfg.exec_post().is_empty() || u.cfg.exec_reload().is_some() {
            let (user, nice, oom, umask, rlimits, chdir) = match u.setup.as_ref() {
                Some(s) => (s.user.clone(), s.nice, s.oom_score_adj, s.umask, s.rlimits.clone(), s.chdir.clone()),
                None => (None, None, crate::exec::DEFAULT_OOM_SCORE_ADJ, None, Vec::new(), None),
            };
            let non_root_env = hook_env.clone().unwrap_or_else(|| Rc::clone(&env_block));
            let plus_root_env = root_hook_env.unwrap_or_else(|| Rc::clone(&non_root_env));
            let mk = |argv: &Vec<String>, what: &str| -> Result<(ExecSetup, bool), String> {
                let mut argv = argv.clone();
                let mut ignore = false;
                let mut as_root = false;
                if let Some(p) = argv.first_mut() {
                    let (ign, root, stripped) = parse_hook_prefixes(p);
                    ignore = ign;
                    as_root = root;
                    *p = stripped.to_string();
                }
                resolve(&mut argv, &path_env);
                let chosen_env = if as_root {
                    Rc::clone(&plus_root_env)
                } else {
                    Rc::clone(&non_root_env)
                };
                let mut s = ExecSetup::with_env(&argv, chosen_env).map_err(|e| format!("{name}: {what}: {e}"))?;
                if !as_root {
                    s.user = user.clone();
                    s.sandbox = make_sandbox(&u.cfg)?;
                    s.chdir = chdir.clone();
                }
                s.nice = nice;
                s.oom_score_adj = oom;
                s.umask = umask;
                s.rlimits = rlimits.clone();
                Ok((s, ignore))
            };
            let mut hooks = Hooks::default();
            for argv in u.cfg.exec_pre() {
                hooks.pre.push(mk(argv, "exec_pre")?);
            }
            for argv in u.cfg.exec_post() {
                hooks.post.push(mk(argv, "exec_post")?);
            }
            if let Some(argv) = u.cfg.exec_reload() {
                hooks.reload = Some(mk(argv, "exec_reload")?.0);
            }
            u.hooks = Some(alloc::boxed::Box::new(hooks));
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
                    let boxed = procs_nul.into_boxed_slice();
                    if let Some(setup) = u.setup.as_mut() {
                        setup.cgroup_procs = Some(boxed.clone());
                    }
                    if let Some(hooks) = u.hooks.as_mut() {
                        for (s, _) in &mut hooks.pre {
                            s.cgroup_procs = Some(boxed.clone());
                        }
                        for (s, _) in &mut hooks.post {
                            s.cgroup_procs = Some(boxed.clone());
                        }
                        if let Some(s) = &mut hooks.reload {
                            s.cgroup_procs = Some(boxed);
                        }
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
        let mut trig = if u.cfg.cron.is_some() {
            self.cron_after(idx, time::realtime_ns()).map(|next_real| (Timer::Cron, next_real as u64))
        } else {
            u.cfg.every_ns.map(|interval| (Timer::Scheduled, now_boot.saturating_add(interval)))
        }?;
        let jitter_ms = u.cfg.jitter_ms();
        if jitter_ms > 0 {
            let mut rnd = [0u8; 8];
            if sys::getrandom(&mut rnd).is_err() {
                rnd = now_boot.wrapping_mul(6364136223846793005).to_le_bytes();
            }
            let span = (jitter_ms as u64).saturating_mul(1_000_000).max(1);
            let offset = u64::from_le_bytes(rnd) % span;
            trig.1 = trig.1.saturating_add(offset);
        }
        Some(trig)
    }

    /// The next moment after `after_ns` (UTC nanoseconds) that unit `idx`'s
    /// `cron` matches, in local time unless it says `timezone = "utc"`.
    fn cron_after(&self, idx: u32, after_ns: i64) -> Option<i64> {
        let u = &self.units[idx as usize];
        let spec = u.cfg.cron?;
        if u.cfg.timezone_utc() || self.tz.is_utc() {
            spec.next_after(after_ns)
        } else {
            spec.next_after_tz(after_ns, &self.tz)
        }
    }

    /// Time zone and `persistent` stamp directory, for the units that use
    /// them (boot and reload; allocates).
    pub(crate) fn prepare_timers(&mut self) {
        let any_local = self.units.iter().any(|u| u.cfg.cron.is_some() && !u.cfg.timezone_utc());
        self.tz = if any_local { crate::tzif::load_localtime() } else { crate::tzif::TzRules::utc() };
        let any_persistent = self.units.iter().any(|u| u.cfg.persistent());
        if any_persistent && !self.silent {
            self.stamp_dir = if self.rt.user { format!("{}/timers", self.rt.state_dir) } else { "/var/lib/graninit/timers".to_string() };
            if let Err(e) = sys::mkdirs_nofollow(self.stamp_dir.as_bytes(), 0o755, None) {
                let dir = self.stamp_dir.clone();
                self.error(format!("cannot make {dir} for persistent timers: {e}").as_bytes());
                self.stamp_dir.clear();
            }
        }
    }

    /// When the persistent job of `idx` last started, from its stamp.
    fn read_stamp(&self, idx: u32) -> Option<i64> {
        if self.stamp_dir.is_empty() {
            return None;
        }
        let path = format!("{}/{}", self.stamp_dir, self.units[idx as usize].cfg.name);
        let text = sys::read_file(path.as_bytes(), 64).ok()?;
        core::str::from_utf8(&text).ok()?.trim().parse::<i64>().ok()
    }

    /// A `persistent` job whose scheduled time has passed since it last ran
    /// (the machine was off): it runs now. Not on a clock that has not been
    /// set yet (an RTC-less board before NTP), and not on a stamp from the
    /// future.
    fn catch_up_due(&self, idx: u32) -> bool {
        if !self.units[idx as usize].cfg.persistent() {
            return false;
        }
        let now = time::realtime_ns();
        if now < SANE_CLOCK_S * 1_000_000_000 {
            return false;
        }
        match self.read_stamp(idx) {
            Some(last) if last * 1_000_000_000 <= now => self.cron_after(idx, last * 1_000_000_000).map_or(false, |next| next <= now),
            _ => false,
        }
    }

    /// Records that a `persistent` job starts now: written next to its place
    /// and renamed, through descriptors, never through a symlink; nothing
    /// is allocated (it runs after boot).
    pub(crate) fn write_stamp(&self, idx: u32) {
        let u = &self.units[idx as usize];
        let now = time::realtime_ns().div_euclid(1_000_000_000);
        if !u.cfg.persistent() || self.stamp_dir.is_empty() || now < SANE_CLOCK_S || u.cfg.name.len() > 64 {
            return;
        }
        let mut tmp = [0u8; 80];
        let mut t = Out::new(&mut tmp);
        t.byte(b'.');
        t.push_str(&u.cfg.name);
        t.push_str(".tmp");
        let tmp_len = t.len();
        let mut digits = [0u8; 24];
        let mut d = Out::new(&mut digits);
        d.uint(now as u64);
        d.byte(b'\n');
        let Ok(dfd) = sys::open(self.stamp_dir.as_bytes(), sys::o::RDONLY | sys::o::DIRECTORY | sys::o::NOFOLLOW | sys::o::CLOEXEC, 0) else { return };
        let tmp = &tmp[..tmp_len];
        if let Ok(fd) = sys::openat(dfd, tmp, sys::o::WRONLY | sys::o::CREAT | sys::o::TRUNC | sys::o::NOFOLLOW, 0o644) {
            let ok = sys::write_all(fd, d.as_bytes()).and_then(|_| sys::fsync(fd)).is_ok();
            sys::close_quiet(fd);
            if !ok || sys::renameat(dfd, tmp, dfd, u.cfg.name.as_bytes()).is_err() {
                let _ = sys::unlinkat(dfd, tmp, 0);
            }
        }
        sys::close_quiet(dfd);
    }

    /// Arms the next scheduled trigger (`cron` or `every`) for unit `idx`,
    /// whose job is not running.
    pub(crate) fn arm_schedule(&mut self, idx: u32, now_boot: u64) {
        match self.next_trigger(idx, now_boot) {
            Some(t) => {
                self.set_timer(idx, Some(t));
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
        let t = self.next_trigger(idx, now_boot);
        self.set_timer(idx, t);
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
                if scheduled_deferred && self.catch_up_due(idx) {
                    // Due while the machine was off: it runs now, and goes on from there.
                    say!(self, info, "{}: a scheduled run was missed; running it now", self.units[idx as usize].cfg.name);
                    self.write_stamp(idx);
                    self.request_start(idx);
                } else if scheduled_deferred {
                    self.units[idx as usize].want = true;
                    self.units[idx as usize].last = Last::None;
                    self.arm_schedule(idx, boot_now);
                } else if !self.units[idx as usize].socks.is_empty() && self.units[idx as usize].cfg.on_demand() && self.units[idx as usize].state == State::Dead {
                    // Not started until something connects.
                    self.set_state(idx, State::Listening);
                } else {
                    self.request_start(idx);
                }
            }
        }
        // The target asked for on the command line (`graninit.unit=`) or by
        // `default_target`, with everything it needs and wants, on top of the
        // units marked `boot`.
        if !self.rescue {
            let asked = if self.cli.unit().is_empty() || matches!(self.cli.unit(), "rescue" | "rescue.target" | "single") {
                self.cfg.default_target.clone()
            } else {
                Some(self.cli.unit().to_string())
            };
            if let Some(name) = asked {
                match self.units.iter().position(|u| u.cfg.name == name) {
                    Some(i) if !self.units[i].cfg.masked => {
                        any = true;
                        self.request_start(i as u32);
                    }
                    _ => say!(self, error, "target '{name}' (graninit.unit= or default_target) is not a unit that can be started"),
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
    /// How long a socket-activated unit that has just ended is not listened
    /// for (ns). Runs shorter than `settle_ms` count as a burst, as they do for
    /// a restarted service: the first `burst` are free, then the delay doubles
    /// from `backoff_ms` up to `max_backoff_ms`.
    fn relisten_delay(&mut self, idx: u32) -> u64 {
        let now = time::now_ns();
        let u = &mut self.units[idx as usize];
        if u.started_at != 0 && now.saturating_sub(u.started_at) < ms(u.cfg.settle_ms) {
            u.burst = u.burst.saturating_add(1);
        } else {
            u.burst = 0;
        }
        let over = u.burst.saturating_sub(u.cfg.burst);
        if over == 0 {
            return 0;
        }
        (ms(u.cfg.backoff_ms) << (over - 1).min(20)).min(ms(u.cfg.max_backoff_ms))
    }

    pub(crate) fn set_state(&mut self, idx: u32, state: State) {
        let unit = &mut self.units[idx as usize];
        let was_open = matches!(unit.state, State::Waiting | State::Starting);
        let is_open = matches!(state, State::Waiting | State::Starting);
        let becoming_active = state == State::Active && unit.state != State::Active;
        let was = unit.state;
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
        // Sockets held for a unit that is not running are watched for
        // connections; a socket-activated unit that ends goes back to listening.
        if !self.units[idx as usize].socks.is_empty() {
            if state == State::Listening {
                self.watch_socks(idx, true);
            } else if was == State::Listening {
                self.watch_socks(idx, false);
            }
            if state == State::Dead
                && self.units[idx as usize].cfg.on_demand()
                && self.units[idx as usize].last != Last::ConditionSkipped
                && self.shutdown.is_none()
            {
                // A unit that ends at once (without having taken what woke
                // it, say) would be woken by the same data again and again:
                // the sockets stay unwatched for a growing while.
                let delay = self.relisten_delay(idx);
                self.set_state(idx, State::Listening);
                if delay > 0 {
                    self.watch_socks(idx, false);
                    self.set_timer(idx, Some((Timer::Relisten, time::now_ns() + delay)));
                }
                return;
            }
        }
        // A service with a watchdog has to say so again before this runs out.
        if state == State::Active && self.units[idx as usize].pid != 0 {
            let wd = self.units[idx as usize].cfg.watchdog_ms();
            if wd > 0 {
                self.set_timer(idx, Some((Timer::Watchdog, time::now_ns() + wd * 1_000_000)));
            }
        }
        // `binds_to`: what is bound to a unit goes down with it.
        if !self.units[idx as usize].bound_by.is_empty()
            && matches!(state, State::Dead | State::Stopping | State::Failed)
            && matches!(was, State::Active | State::Starting | State::Waiting)
            && self.shutdown.is_none()
            && self.bind_depth < 8
        {
            self.bind_depth += 1;
            // An explicit restart restarts what is bound to it (they wait for
            // it to be up again, being needs); any other stop stops them.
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
        // Masked, or its sockets could not be bound: not startable (a reload
        // tries the sockets again).
        if u.cfg.masked || (u.socks.is_empty() && !u.cfg.sockets().is_empty() && u.cfg.kind != Kind::Target) {
            return;
        }
        let state = self.units[idx as usize].state;
        match state {
            State::Dead | State::Failed | State::Listening => {
                self.units[idx as usize].want = true;
                self.units[idx as usize].last = Last::None;
                self.set_state(idx, State::Waiting);
                self.pending.push(idx);
            }
            State::Waiting | State::Scheduled if self.units[idx as usize].pid == 0 => {
                // Cancel a pending backoff or schedule timer and run now.
                self.units[idx as usize].want = true;
                self.set_timer(idx, None);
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
        // `wants` are pulled in the same way, but a failed or masked one is
        // simply left out: it never fails this unit.
        let n_wants = self.units[idx as usize].wants.len();
        for k in 0..n_wants {
            let d = self.units[idx as usize].wants[k];
            if self.units[d as usize].state == State::Dead && !self.units[d as usize].cfg.masked {
                self.request_start(d);
            }
        }
    }

    /// Stops a unit. With `restart`, it comes back up as soon as it has exited
    /// (or immediately if nothing is running).
    pub(crate) fn request_stop(&mut self, idx: u32, restart: bool) {
        // A helper command in progress (exec_pre, exec_post) is abandoned.
        self.cancel_hook(idx);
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
        self.set_timer(idx, None);
        let unit = &mut self.units[idx as usize];
        unit.want = restart;
        unit.restart_after_stop = false;
        match unit.state {
            State::Dead | State::Failed | State::Listening => {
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
                    self.set_timer(idx, Some((Timer::Kill, now + ms(stop_timeout))));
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
            KillMode::Group => {
                sys::kill_group(pid, sig).is_ok()
                    || (has_cg && crate::cgroups::kill_unit(&u.cfg.name, sig))
                    || sys::kill(pid, sig).is_ok()
            }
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
                // Its sockets accept connections: that is all a client needs.
                State::Listening => {}
                // Skipped by a condition: as good as done for what needs it.
                State::Dead if self.units[d as usize].last == Last::ConditionSkipped => {}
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
        if self.units[idx as usize].cfg.has_conditions() && !self.conditions_hold(idx) {
            let u = &mut self.units[idx as usize];
            u.last = Last::ConditionSkipped;
            u.want = false;
            self.set_state(idx, State::Dead);
            say!(self, debug, "{}: condition not met, skipped", self.units[idx as usize].cfg.name);
            self.wake_dependents(idx);
            return;
        }
        // Units that cannot run together with this one go first.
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
            if blocked {
                return; // woken when the other one is down
            }
        }
        // `exec_pre` first; the main process follows the last one.
        if self.units[idx as usize].cfg.kind != Kind::Target && self.units[idx as usize].hooks.as_ref().map_or(false, |h| !h.pre.is_empty()) && self.units[idx as usize].hook == Hook::None {
            self.units[idx as usize].last = Last::None;
            self.set_state(idx, State::Starting);
            self.run_hook(idx, Hook::Pre(0));
            return;
        }
        if self.units[idx as usize].cfg.kind == Kind::Target {
            // Nothing to run: up as soon as what it needs is up and what it
            // wants has settled.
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
            // A process with a mount namespace of its own takes longer to set
            // up than a pool slot should be held: spawned on its own.
            let can_pool = (u.dependents.is_empty() || u.cfg.kind == Kind::Oneshot || matches!(u.cfg.ready, Ready::Notify | Ready::Dbus | Ready::Forking))
                && !u.setup.as_ref().map_or(false, |s| s.needs_private_mounts());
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

    /// Binds the sockets of every unit that has them and does not hold them
    /// yet (boot and reload). A unit whose sockets cannot be bound fails.
    pub(crate) fn prepare_sockets(&mut self) {
        for idx in 0..self.units.len() {
            let u = &self.units[idx];
            if u.cfg.sockets().is_empty() || !u.socks.is_empty() || u.cfg.masked || u.last == Last::Invalid || u.cfg.kind == Kind::Target {
                continue;
            }
            let specs = u.cfg.sockets().to_vec();
            let mut fds: Vec<RawFd> = Vec::with_capacity(specs.len());
            let mut failed = None;
            for spec in &specs {
                match bind_socket(spec) {
                    Ok(fd) => fds.push(fd),
                    Err(e) => {
                        failed = Some((spec.clone(), e));
                        break;
                    }
                }
            }
            match failed {
                None => {
                    self.units[idx].socks = fds;
                    // A retry after a reload that fixed what was in the way.
                    if matches!(self.units[idx].last, Last::Socket(_)) {
                        self.units[idx].state = State::Dead;
                        self.units[idx].last = Last::None;
                    }
                }
                Some((spec, e)) => {
                    for fd in fds {
                        sys::close_quiet(fd);
                    }
                    let what = match &spec.addr {
                        crate::config::SockAddr::Path(p) => p.clone(),
                        crate::config::SockAddr::Abstract(a) => format!("@{a}"),
                        crate::config::SockAddr::V4(a, port) => format!("{}.{}.{}.{}:{port}", a[0], a[1], a[2], a[3]),
                        crate::config::SockAddr::V6(_, port) => format!("[IPv6]:{port}"),
                        crate::config::SockAddr::Netlink { proto, groups } => format!("netlink:{proto}:{groups}"),
                    };
                    let name = self.units[idx].cfg.name.clone();
                    self.error(format!("{name}: cannot listen on {what}: {e}").as_bytes());
                    self.units[idx].state = State::Failed;
                    self.units[idx].last = Last::Socket(e);
                    // Never started at boot, even in rescue mode.
                    self.units[idx].cfg.boot = false;
                    self.units[idx].cfg.rescue = false;
                }
            }
        }
    }

    /// Starts or stops waiting for connections on the unit's sockets.
    pub(crate) fn watch_socks(&mut self, idx: u32, on: bool) {
        for k in 0..self.units[idx as usize].socks.len() {
            let fd = self.units[idx as usize].socks[k];
            if fd < 0 || (fd as usize) >= MAX_FDS {
                continue;
            }
            if on {
                let _ = sys::epoll_ctl(self.epfd, sys::EPOLL_CTL_ADD, fd, EpollEvent { events: sys::EPOLIN, data: fd as u64 });
                self.set_fd_slot(fd as usize, FdKind { kind: FD_SOCKET_ACT, unit: idx });
            } else {
                let _ = sys::epoll_ctl(self.epfd, sys::EPOLL_CTL_DEL, fd, EpollEvent { events: 0, data: 0 });
                self.set_fd_slot(fd as usize, FdKind { kind: FD_FREE, unit: 0 });
            }
        }
    }

    /// Closes the sockets PID 1 holds for a unit.
    pub(crate) fn close_socks(&mut self, idx: u32) {
        self.watch_socks(idx, false);
        for fd in core::mem::take(&mut self.units[idx as usize].socks) {
            sys::close_quiet(fd);
        }
    }

    /// `condition_path_exists` and `condition_virtualization`, without
    /// allocating (the paths are checked through stack buffers).
    fn conditions_hold(&self, idx: u32) -> bool {
        let cfg = &self.units[idx as usize].cfg;
        for p in cfg.condition_path_exists() {
            let (negate, path) = match p.strip_prefix('!') {
                Some(rest) => (true, rest),
                None => (false, p.as_str()),
            };
            if sys::stat(path.as_bytes()).is_ok() == negate {
                return false;
            }
        }
        match cfg.condition_virtualization() {
            None => true,
            Some(want) => {
                let v = self.virt;
                match want {
                    crate::config::VirtCond::Any => matches!(v, Virt::Vm | Virt::Container),
                    crate::config::VirtCond::No => v == Virt::Hardware,
                    crate::config::VirtCond::Vm => v == Virt::Vm,
                    crate::config::VirtCond::Container => v == Virt::Container,
                }
            }
        }
    }

    /// Looks at the machine if a unit asks about it (boot and reload only).
    fn detect_virt_if_needed(&mut self) {
        if self.virt == Virt::Unknown && self.units.iter().any(|u| u.cfg.condition_virtualization().is_some()) {
            self.virt = detect_virt();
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
    pub(crate) fn spawn_unit(&mut self, idx: u32, pool: Option<&mut BootPool>, use_pool: bool) {
        let now = time::now_ns();
        let pooled = pool.is_some() && use_pool;
        // A previous incarnation may have left its output pipe behind (a
        // grandchild still holding the write end); it must not accumulate.
        self.close_output(idx);
        self.close_notify(idx);
        let mut fds: [(RawFd, RawFd); crate::exec::MAX_SPAWN_FDS] = [(0, 0); crate::exec::MAX_SPAWN_FDS];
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

        // Sockets PID 1 holds go to fd 3 and up (sd_listen_fds(3)).
        let has_socks = !self.units[idx as usize].socks.is_empty();
        for k in 0..self.units[idx as usize].socks.len().min(crate::config::MAX_SOCKETS) {
            fds[nfds] = (self.units[idx as usize].socks[k], 3 + k as RawFd);
            nfds += 1;
        }

        // Readiness: a pipe as fd 3 in the service (a pipe, not a socket, so
        // that the service closing it shows up as end-of-file), plus a bound
        // socket for sd_notify-style clients.
        let wants_socket = matches!(self.units[idx as usize].cfg.ready, Ready::Notify | Ready::Forking) || self.units[idx as usize].cfg.watchdog_ms() > 0;
        if failure.is_none() && wants_socket && (has_socks || self.units[idx as usize].cfg.ready != Ready::Notify) {
            // NOTIFY_SOCKET only: fd 3 is the first socket (or the unit is not
            // ready-gated, and only the watchdog listens).
            notify_bound = self.bind_notify_socket(idx);
        } else if failure.is_none() && self.units[idx as usize].cfg.ready == Ready::Notify {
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
                            if setup.oom_score_adj != crate::exec::DEFAULT_OOM_SCORE_ADJ || setup.needs_private_mounts() {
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
                self.units[idx as usize].notify = if notify_pair.is_some() || notify_bound.is_some() {
                    Some(crate::unit::Notify { pair: notify_pair.unwrap_or(-1), bound: notify_bound.unwrap_or(-1) })
                } else {
                    None
                };
                let (kind, ready, ready_timeout) = {
                    let u = &self.units[idx as usize];
                    (u.cfg.kind, u.cfg.ready, u.cfg.ready_timeout_ms)
                };
                if kind == Kind::Oneshot || matches!(ready, Ready::Notify | Ready::Dbus | Ready::Forking) {
                    self.set_state(idx, State::Starting);
                    if matches!(ready, Ready::Notify | Ready::Dbus | Ready::Forking) {
                        self.set_timer(idx, Some((Timer::Ready, now + ms(ready_timeout))));
                    }
                } else {
                    if self.units[idx as usize].ready_at == 0 {
                        self.units[idx as usize].ready_at = now;
                    }
                    self.become_ready(idx);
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

    /// The datagram socket a unit's `NOTIFY_SOCKET` names: created closed
    /// (0600, whatever PID 1's umask), then handed to the user the service
    /// runs as, who is the only one besides root to reach it. Otherwise a
    /// service that is not root could not send `READY=1` or `WATCHDOG=1`, and
    /// anyone else on the machine could send them in its name.
    fn bind_notify_socket(&mut self, idx: u32) -> Option<RawFd> {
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
            if let Some(path) = self.units[idx as usize].notify_path.as_deref() {
                let _ = sys::unlink(path);
            }
        }
        None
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
            let mode = self.units[idx as usize].cfg.create_dir_mode(k);
            let r = sys::mkdirs_nofollow(self.units[idx as usize].cfg.create_dirs()[k].as_bytes(), mode, owner);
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
        self.set_timer(idx, None);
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
        if let Some(cfg) = crate::init::load_config_at(&self.rt.conf, &mut errors) {
            self.cfg = cfg;
            self.cfg.debug |= self.cli.debug;
            self.cfg.quiet |= self.cli.quiet;
        }
        // Also when there is no file: what import-env added must reach the units.
        self.user_defaults();
        let loaded = self.load_units(&mut errors);
        let mut cfgs = loaded.units;
        let n_user = cfgs.len();

        if !self.rt.user {
            loader::add_gettys(&self.cfg.getty, &mut cfgs);
        }
        if !self.rt.user && !cfgs.iter().any(|u| u.name == "rescue-sh") {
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
        let mut used_dyn_uids: Vec<u32> = Vec::new();
        let mut live_dyn_by_name: Vec<(String, u32)> = Vec::new();
        for old in &self.units {
            let live = old.pid != 0 || old.hook_pid != 0 || old.out_fd.is_some() || old.notify.is_some();
            if live && old.cfg.dynamic_user() {
                if let Some(uid) = old.setup.as_ref().and_then(|s| s.user.as_ref()).map(|u| u.0) {
                    if (DYNAMIC_UID_MIN..=DYNAMIC_UID_MAX).contains(&uid) {
                        if !used_dyn_uids.contains(&uid) {
                            used_dyn_uids.push(uid);
                        }
                        live_dyn_by_name.push((old.cfg.name.clone(), uid));
                    }
                }
            }
        }
        for cfg in cfgs {
            let name = cfg.name.clone();
            // If this unit is still running with an assigned DynamicUser UID, preserve it across reload
            // without letting new/other units collide with it.
            let preserved_uid = live_dyn_by_name.iter().find(|(n, _)| n == &name).map(|(_, u)| *u);
            if let (true, Some(puid)) = (cfg.dynamic_user(), preserved_uid) {
                match self.build_unit_with_dyn(cfg, &shared_env, &mut used_dyn_uids, Some(puid)) {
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
                continue;
            }
            match self.build_unit(cfg, &shared_env, &mut used_dyn_uids) {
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
                // The sockets stay (clients may be queued on them) unless the
                // unit now asks for others.
                if !old.socks.is_empty() {
                    if old.cfg.sockets() == dst.cfg.sockets() {
                        dst.socks = core::mem::take(&mut old.socks);
                    } else {
                        for fd in core::mem::take(&mut old.socks) {
                            self.fd_close(fd);
                        }
                        if old.state == State::Listening {
                            old.state = State::Dead;
                        }
                    }
                }
                // Preserve live runtime state and open descriptors.
                if (dst.last != Last::Invalid && dst.last != Last::Masked) || old.pid != 0 || old.hook_pid != 0 {
                    dst.state = old.state;
                    dst.want = old.want;
                    dst.pid = old.pid;
                    dst.hook = old.hook;
                    dst.hook_pid = old.hook_pid;
                    dst.hook_deadline = old.hook_deadline;
                    dst.fork_deadline = old.fork_deadline;
                    dst.main_pid_hint = old.main_pid_hint;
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
            } else if old.pid != 0 || old.hook_pid != 0 || old.out_fd.is_some() || old.notify.is_some() {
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
                for fd in core::mem::take(&mut old.socks) {
                    self.fd_close(fd);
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
        let edges = link_units(&mut new_units);

        // Rebuild pid map, fd->unit index table, and live/starting counts.
        self.pids = PidMap::with_capacity(new_units.len() * 2 + 16);
        self.live = 0;
        self.starting = 0;
        self.groups_stopping = 0;
        self.active_timers = 0;
        self.active_hooks = 0;
        for (i, u) in new_units.iter().enumerate() {
            let idx = i as u32;
            if u.pid > 0 {
                self.pids.insert(u.pid, idx);
                self.live += 1;
            }
            if u.hook_pid > 0 {
                self.pids.insert(u.hook_pid, idx | HOOK_BIT);
                self.live += 1;
            }
            if matches!(u.state, State::Waiting | State::Starting) {
                self.starting += 1;
            }
            if u.stop_pgid != 0 {
                self.groups_stopping += 1;
            }
            if u.timer.is_some() {
                self.active_timers += 1;
            }
            if u.hook_deadline != 0 {
                self.active_hooks += 1;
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

        self.pending = Vec::with_capacity(edges + new_units.len() + 64);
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
        self.prepare_sockets();
        self.prepare_timers();
        for idx in 0..self.units.len() as u32 {
            if self.units[idx as usize].state == State::Listening {
                self.watch_socks(idx, true);
            }
        }
        self.detect_virt_if_needed();
        self.order = order;
        self.prepare_cgroups();
        for e in &errors {
            self.error(e.as_bytes());
        }
        say!(self, info, "reloaded config: {} units (+{added} ~{updated} -{removed})", self.units.len());
        (added, updated, removed, errors)
    }
}

const DYNAMIC_UID_MIN: u32 = 61_184;
const DYNAMIC_UID_MAX: u32 = 65_519;

fn parse_hook_prefixes(raw: &str) -> (bool, bool, &str) {
    let mut s = raw;
    let mut ignore = false;
    let mut as_root = false;
    while let Some(&b) = s.as_bytes().first() {
        if b == b'-' && !ignore {
            ignore = true;
            s = &s[1..];
        } else if b == b'+' && !as_root {
            as_root = true;
            s = &s[1..];
        } else {
            break;
        }
    }
    (ignore, as_root, s)
}

/// Deterministic unused UID/GID in systemd's DynamicUser range `61184..=65519`.
pub fn allocate_dynamic_uid(name: &str, passwd: &[u8], group: &[u8], used: &mut Vec<u32>) -> Option<u32> {
    let mut occupied: Vec<u32> = Vec::new();
    let mut scan_col2 = |data: &[u8]| {
        for line in data.split(|&b| b == b'\n') {
            if let Some(col2) = line.split(|&b| b == b':').nth(2) {
                if let Ok(s) = core::str::from_utf8(col2) {
                    if let Ok(id) = s.trim().parse::<u32>() {
                        if (DYNAMIC_UID_MIN..=DYNAMIC_UID_MAX).contains(&id) {
                            occupied.push(id);
                        }
                    }
                }
            }
        }
    };
    scan_col2(passwd);
    scan_col2(group);

    let mut hash: u32 = 0x811c_9dc5;
    for &b in name.as_bytes() {
        hash ^= b as u32;
        hash = hash.wrapping_mul(0x0100_0193);
    }
    let span = DYNAMIC_UID_MAX - DYNAMIC_UID_MIN + 1;
    let start = hash % span;
    for step in 0..span {
        let cand = DYNAMIC_UID_MIN + ((start + step) % span);
        if !used.contains(&cand) && !occupied.contains(&cand) {
            used.push(cand);
            return Some(cand);
        }
    }
    None
}

fn read_account_file_or_empty(path: &[u8]) -> Option<Vec<u8>> {
    match sys::read_file(path, 4 << 20) {
        Ok(b) => Some(b),
        Err(sys::Errno::NOENT) => Some(Vec::new()),
        Err(_) => None,
    }
}

fn allocate_dynamic_uid_system(name: &str, used: &mut Vec<u32>) -> Option<u32> {
    let passwd = read_account_file_or_empty(b"/etc/passwd")?;
    let group = read_account_file_or_empty(b"/etc/group")?;
    allocate_dynamic_uid(name, &passwd, &group, used)
}

#[cfg(test)]
mod bind_tests {
    use super::*;
    use crate::config::{SockAddr, SockKind, SocketSpec};

    fn spec(kind: SockKind, addr: SockAddr, mode: u32) -> SocketSpec {
        SocketSpec { kind, addr, mode, name: "t".into(), ipv6_only: false, user: None, group: None }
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

    #[test]
    fn netlink_and_abstract_sockets_bind() {
        let nl = bind_socket(&spec(
            SockKind::Netlink,
            SockAddr::Netlink { proto: sys::NETLINK_KOBJECT_UEVENT, groups: 1 },
            0,
        ))
        .unwrap();
        assert_ne!(sys::fcntl(nl, sys::F_GETFD).unwrap() & sys::FD_CLOEXEC as usize, 0);
        sys::close_quiet(nl);

        let name = format!("graninit-abs-{}", std::process::id());
        let abs = bind_socket(&spec(SockKind::UnixStream, SockAddr::Abstract(name.clone()), 0)).unwrap();
        let client = sys::socket(sys::SOCK_STREAM).unwrap();
        let (sa, len) = sys::SockAddrUn::abstract_addr(name.as_bytes()).unwrap();
        sys::connect_len(client, &sa, len).unwrap();
        sys::close_quiet(client);
        sys::close_quiet(abs);
    }

    #[test]
    fn dynamic_uid_avoids_existing_and_collisions() {
        let mut used = Vec::new();
        let first = allocate_dynamic_uid("chronyd", b"", b"", &mut used).unwrap();
        assert!((DYNAMIC_UID_MIN..=DYNAMIC_UID_MAX).contains(&first));
        let passwd = format!("existing:x:{first}:{first}::/:/sbin/nologin\n");
        let mut used2 = Vec::new();
        let next = allocate_dynamic_uid("chronyd", passwd.as_bytes(), b"", &mut used2).unwrap();
        assert_ne!(next, first);
        assert!((DYNAMIC_UID_MIN..=DYNAMIC_UID_MAX).contains(&next));

        // Non-ENOENT errors (e.g. ENOTDIR) fail closed instead of returning empty bytes.
        assert!(read_account_file_or_empty(b"/dev/null/passwd").is_none());
        assert!(read_account_file_or_empty(b"/nonexistent_graninit_acct_path").is_some());
    }

    #[test]
    fn fifo_refuses_symlinks_and_reload_preserves_deadlines_dyn_uid_and_root_hook_isolation() {
        let d = dir("sec-b2");
        std::fs::create_dir_all(format!("{d}/real")).unwrap();
        let target_fifo = format!("{d}/real/target.fifo");
        let sym_fifo = format!("{d}/link.fifo");
        let a = open_fifo(target_fifo.as_bytes(), 0o600, &spec(SockKind::Fifo, SockAddr::Path(target_fifo.clone()), 0o600)).unwrap();
        sys::close_quiet(a);
        std::os::unix::fs::symlink(&target_fifo, &sym_fifo).unwrap();
        assert_eq!(
            open_fifo(sym_fifo.as_bytes(), 0o600, &spec(SockKind::Fifo, SockAddr::Path(sym_fifo.clone()), 0o600)).unwrap_err(),
            sys::Errno::EXIST
        );
        std::os::unix::fs::symlink(format!("{d}/real"), format!("{d}/linkdir")).unwrap();
        assert_eq!(
            open_fifo(format!("{d}/linkdir/f").as_bytes(), 0o600, &spec(SockKind::Fifo, SockAddr::Path(format!("{d}/linkdir/f")), 0o600)).unwrap_err(),
            sys::Errno::LOOP
        );

        // Reload preserves hook_deadline/fork_deadline/main_pid_hint, active_hooks, live dynamic UID, and isolates '+' root hooks.
        let rt_root = format!("{d}/rt");
        let conf_dir = format!("{d}/conf");
        let svc_dir = format!("{conf_dir}/services.d");
        std::fs::create_dir_all(&rt_root).unwrap();
        std::fs::create_dir_all(&svc_dir).unwrap();
        let env_file = format!("{d}/svc.env");
        std::fs::write(&env_file, "INJECTED_BY_ENV_FILE=pwned\n").unwrap();
        std::fs::write(
            format!("{conf_dir}/graninit.conf"),
            format!("services_dir = [\"{svc_dir}\"]\n"),
        )
        .unwrap();
        std::fs::write(
            format!("{svc_dir}/10-app.gran"),
            format!(
                "[alpha]\n\
                 exec = [\"/bin/true\"]\n\
                 ready = \"forking\"\n\
                 dynamic_user = true\n\
                 chdir = \"/tmp\"\n\
                 env_file = [\"{env_file}\"]\n\
                 exec_pre = [[\"+/bin/sh\", \"-c\", \"printf '%s|%s' \\\"$PWD\\\" \\\"${{INJECTED_BY_ENV_FILE:-none}}\\\"\"], [\"/bin/true\"]]\n"
            ),
        )
        .unwrap();

        let rt = RunPaths {
            user: false,
            dir: rt_root.clone(),
            control: format!("{rt_root}/ctl").into_bytes(),
            notify: format!("{rt_root}/notify"),
            conf: format!("{conf_dir}/graninit.conf").into_bytes(),
            overrides: format!("{conf_dir}/overrides.d"),
            conf_home: conf_dir.clone(),
            state_dir: format!("{d}/state"),
            inherited_env: Vec::new(),
        };
        let mut gcfg = crate::config::GlobalCfg::default();
        gcfg.services_dirs = vec![svc_dir.clone()];
        let mut mgr = Manager::new_with(gcfg, 0, rt).unwrap();
        mgr.silent = true;
        let errs = mgr.load(false);
        assert!(errs.is_empty(), "{errs:?}");
        assert!(mgr.pending.capacity() >= mgr.units.len() + 64);

        let aidx = mgr.units.iter().position(|u| u.cfg.name == "alpha").unwrap();
        // '+' hook omits chdir & env_file, normal hook keeps both.
        let hooks = mgr.units[aidx].hooks.as_ref().unwrap();
        assert!(hooks.pre[0].0.user.is_none());
        assert!(hooks.pre[0].0.chdir.is_none());
        assert!(hooks.pre[1].0.chdir.is_some());
        let [p_r, p_w] = sys::pipe_for_output().unwrap();
        let pid = hooks.pre[0].0.spawn(&[(mgr.devnull, 0), (p_w, 1), (p_w, 2)], None, false).unwrap();
        sys::close_quiet(p_w);
        let _ = sys::wait_pid(pid);
        let mut out_buf = [0u8; 64];
        let n = sys::read(p_r, &mut out_buf).unwrap_or(0);
        sys::close_quiet(p_r);
        let expect = alloc::format!("{}|none", std::env::current_dir().unwrap().display());
        assert_eq!(&out_buf[..n], expect.as_bytes());

        let live_uid = mgr.units[aidx].setup.as_ref().unwrap().user.as_ref().unwrap().0;
        mgr.units[aidx].state = crate::unit::State::Starting;
        mgr.units[aidx].pid = 0;
        mgr.units[aidx].hook = crate::unit::Hook::Pre(0);
        mgr.units[aidx].hook_pid = 12345;
        mgr.set_hook_deadline(aidx as u32, 999_999_999);
        mgr.units[aidx].fork_deadline = 888_888_888;
        mgr.units[aidx].main_pid_hint = 777;

        let _ = mgr.reload_config_inner();
        let aidx2 = mgr.units.iter().position(|u| u.cfg.name == "alpha").unwrap();
        assert_eq!(mgr.units[aidx2].hook_deadline, 999_999_999);
        assert_eq!(mgr.units[aidx2].fork_deadline, 888_888_888);
        assert_eq!(mgr.units[aidx2].main_pid_hint, 777);
        assert_eq!(mgr.active_hooks, 1);
        assert!(mgr.pending.capacity() >= mgr.units.len() + 64);
        assert_eq!(mgr.units[aidx2].setup.as_ref().unwrap().user.as_ref().unwrap().0, live_uid);

        // Deleted live dynamic_user unit reserves its UID across reload so a new unit won't collide.
        mgr.units[aidx2].pid = 23456;
        std::fs::remove_file(format!("{svc_dir}/10-app.gran")).unwrap();
        std::fs::write(
            format!("{svc_dir}/20-beta.gran"),
            "[beta]\nexec = [\"/bin/true\"]\ndynamic_user = true\n",
        )
        .unwrap();
        let _ = mgr.reload_config_inner();
        let alpha_u = mgr.units.iter().find(|u| u.cfg.name == "alpha").unwrap();
        let beta_u = mgr.units.iter().find(|u| u.cfg.name == "beta").unwrap();
        assert_ne!(
            alpha_u.setup.as_ref().unwrap().user.as_ref().unwrap().0,
            beta_u.setup.as_ref().unwrap().user.as_ref().unwrap().0
        );

        for fd in [mgr.sigfd, mgr.epfd, mgr.devnull] {
            sys::close_quiet(fd);
        }
        let _ = std::fs::remove_dir_all(&d);
    }
}

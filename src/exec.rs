//! Spawning service processes via zero-COW `clone(CLONE_VM | CLONE_CHILD_CLEARTID | SIGCHLD)`.
//!
//! - **Synchronous (`ExecSetup::spawn`)**: single spawn on a reusable 16 KiB mapping.
//! - **Parallel Pool (`SpawnPool`)**: 64 lazy 8 KiB stacks in one `MmapBuf` for boot.
//!
//! Everything the child needs is pre-packed into flat buffers, so spawning never allocates.
//!
//! # `oom_score_adj`
//! PID 1 runs at `-1000` (inherited across `clone`/`execve`), so children write their own
//! value before `execve`. Because `CLONE_VM` without `CLONE_VFORK` propagates `oom_score_adj`
//! writes across all processes sharing the `mm` (`MMF_MULTIPROCESS`, except global init),
//! pool children all write `DEFAULT_OOM_SCORE_ADJ`, custom-OOM units drain the pool first,
//! and the parent restores its own value after `wait_left_our_mm`.

use alloc::boxed::Box;
use alloc::rc::Rc;
use alloc::string::{String, ToString};
use alloc::vec::Vec;
use core::sync::atomic::{AtomicI32, AtomicU32, AtomicU8, AtomicUsize, Ordering};

use crate::heap::MmapBuf;
use crate::sys::{self, Errno, RawFd};

/// Default `oom_score_adj` for spawned services (undoing PID 1's `-1000`).
pub const DEFAULT_OOM_SCORE_ADJ: i32 = 0;

const OOM_SCORE_ADJ: &[u8] = b"/proc/self/oom_score_adj";
const OOM_SCORE_ADJ_C: &[u8] = b"/proc/self/oom_score_adj\0";

/// The calling process's `oom_score_adj`, or `None` if `/proc` is unavailable.
pub fn own_oom_score_adj() -> Option<i32> {
    let mut buf = [0u8; 16];
    let n = sys::read_into(OOM_SCORE_ADJ, &mut buf).ok()?;
    core::str::from_utf8(&buf[..n]).ok()?.trim().parse().ok()
}

/// Cached fd to `/proc/self/oom_score_adj` for parent save/restore without fd churn.
static PARENT_OOM_FD: AtomicI32 = AtomicI32::new(-1);

fn parent_oom_fd() -> Option<RawFd> {
    let fd = PARENT_OOM_FD.load(Ordering::Acquire);
    if fd >= 0 {
        return Some(fd);
    }
    let fd = sys::open(OOM_SCORE_ADJ, sys::o::RDWR, 0).ok()?;
    match PARENT_OOM_FD.compare_exchange(-1, fd, Ordering::AcqRel, Ordering::Acquire) {
        Ok(_) => Some(fd),
        Err(other) => {
            sys::close_quiet(fd);
            Some(other)
        }
    }
}

fn parent_oom_before_spawn() -> Option<i32> {
    if !oom_reaches_parent() {
        return None;
    }
    if crate::boot::pid1_oom_protected() {
        return Some(crate::boot::PID1_OOM_SCORE_ADJ);
    }
    let fd = parent_oom_fd()?;
    let mut buf = [0u8; 16];
    sys::seek_to(fd, 0).ok()?;
    let n = sys::read(fd, &mut buf).ok()?;
    core::str::from_utf8(&buf[..n]).ok()?.trim().parse().ok()
}

fn restore_parent_oom(want: i32, child: i32) {
    if want == child {
        return;
    }
    if let Some(fd) = parent_oom_fd() {
        let mut tmp = [0u8; 20];
        let _ = sys::seek_to(fd, 0).and_then(|_| sys::write_all(fd, crate::fmt::int_bytes(&mut tmp, want as i64)));
    }
}

/// Sets the calling process's `oom_score_adj` (allocation-free; safe in `CLONE_VM` children).
pub fn set_own_oom_score_adj(value: i32) -> sys::Res<()> {
    let mut tmp = [0u8; 20];
    let data = if value == 0 { b"0" } else { crate::fmt::int_bytes(&mut tmp, value as i64) };
    // SAFETY: `OOM_SCORE_ADJ_C` is a static NUL-terminated literal.
    let fd = unsafe { sys::openat_c(sys::AT_FDCWD, OOM_SCORE_ADJ_C.as_ptr(), sys::o::WRONLY | sys::o::CLOEXEC) }?;
    let res = sys::write_all(fd, data);
    sys::close_quiet(fd);
    res
}

/// Where a failed spawn failed.
#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stage {
    Internal = 0,
    SetGroups = 1,
    SetGid = 2,
    SetUid = 3,
    Chdir = 4,
    Exec = 5,
    Clone = 6,
    Timeout = 7,
}

impl Stage {
    pub fn from_byte(b: u8) -> Stage {
        match b {
            1 => Stage::SetGroups,
            2 => Stage::SetGid,
            3 => Stage::SetUid,
            4 => Stage::Chdir,
            5 => Stage::Exec,
            6 => Stage::Clone,
            7 => Stage::Timeout,
            _ => Stage::Internal,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SpawnError {
    pub stage: Stage,
    pub errno: Errno,
}

impl SpawnError {
    #[inline]
    pub fn pack(stage: Stage, errno: Errno) -> u32 {
        ((stage as u8 as u32) << 16) | ((errno.0 as u32) & 0xffff)
    }

    #[inline]
    pub fn unpack(code: u32) -> SpawnError {
        SpawnError { stage: Stage::from_byte((code >> 16) as u8), errno: Errno((code & 0xffff) as i32) }
    }
}

/// Stack-backed offset collector that avoids heap allocation for small counts.
struct Offs<const N: usize> {
    stack: [usize; N],
    heap: Vec<usize>,
    len: usize,
}

impl<const N: usize> Offs<N> {
    fn new(cap: usize) -> Self {
        Self { stack: [0; N], heap: if cap > N { Vec::with_capacity(cap) } else { Vec::new() }, len: 0 }
    }

    fn push(&mut self, off: usize) {
        if self.heap.capacity() > 0 {
            self.heap.push(off);
        } else {
            self.stack[self.len] = off;
        }
        self.len += 1;
    }

    unsafe fn to_ptrs(&self, base: *const u8) -> Box<[*const u8]> {
        let offs = if self.heap.is_empty() { &self.stack[..self.len] } else { &self.heap };
        let mut ptrs = Vec::with_capacity(offs.len() + 1);
        for &off in offs {
            ptrs.push(base.add(off));
        }
        ptrs.push(core::ptr::null());
        ptrs.into_boxed_slice()
    }
}

/// Pre-packed `envp` block shareable across units.
#[derive(Debug)]
pub struct EnvBlock {
    /// Atomic bytes so a `CLONE_VM` child can fill in `LISTEN_PID`/`WATCHDOG_PID` in-place.
    #[allow(dead_code)]
    buf: Box<[AtomicU8]>,
    ptrs: Box<[*const u8]>,
    listen_pid_off: Option<usize>,
    watchdog_pid_off: Option<usize>,
}

/// Room for pid digits + NUL.
const LISTEN_PID_SPACE: usize = 12;

impl EnvBlock {
    pub fn new(envp: &[(String, String)]) -> Result<Rc<EnvBlock>, String> {
        Self::build(envp, false, false)
    }

    pub fn new_with_listen_pid(envp: &[(String, String)]) -> Result<Rc<EnvBlock>, String> {
        Self::build(envp, true, false)
    }

    pub fn new_with_pids(envp: &[(String, String)], listen: bool, watchdog: bool) -> Result<Rc<EnvBlock>, String> {
        Self::build(envp, listen, watchdog)
    }

    fn build(envp: &[(String, String)], listen_pid: bool, watchdog_pid: bool) -> Result<Rc<EnvBlock>, String> {
        let mut total = usize::from(listen_pid) * (11 + LISTEN_PID_SPACE) + usize::from(watchdog_pid) * (13 + LISTEN_PID_SPACE);
        for (k, v) in envp {
            if k.contains('\0') || v.contains('\0') {
                return Err("env contains a NUL byte".to_string());
            }
            total += k.len() + 1 + v.len() + 1;
        }
        let mut buf = Vec::with_capacity(total);
        let mut offs = Offs::<32>::new(envp.len() + usize::from(listen_pid) + usize::from(watchdog_pid));
        for (k, v) in envp {
            offs.push(buf.len());
            buf.extend_from_slice(k.as_bytes());
            buf.push(b'=');
            buf.extend_from_slice(v.as_bytes());
            buf.push(0);
        }
        let mut push_pid = |prefix: &[u8]| {
            offs.push(buf.len());
            buf.extend_from_slice(prefix);
            let off = buf.len();
            buf.extend_from_slice(&[b'0'; LISTEN_PID_SPACE - 1]);
            buf.push(0);
            off
        };
        let listen_pid_off = listen_pid.then(|| push_pid(b"LISTEN_PID="));
        let watchdog_pid_off = watchdog_pid.then(|| push_pid(b"WATCHDOG_PID="));
        let raw = Box::into_raw(buf.into_boxed_slice()) as *mut [AtomicU8];
        // SAFETY: `AtomicU8` is `#[repr(transparent)]` over `u8`.
        let boxed: Box<[AtomicU8]> = unsafe { Box::from_raw(raw) };
        let ptrs = unsafe { offs.to_ptrs(boxed.as_ptr() as *const u8) };
        Ok(Rc::new(EnvBlock { buf: boxed, ptrs, listen_pid_off, watchdog_pid_off }))
    }

    /// Writes `getpid()` into `LISTEN_PID`/`WATCHDOG_PID` slots if present (allocation-free).
    fn set_pids(&self) {
        if self.listen_pid_off.is_none() && self.watchdog_pid_off.is_none() {
            return;
        }
        let pid = sys::getpid();
        for off in [self.listen_pid_off, self.watchdog_pid_off].into_iter().flatten() {
            self.write_pid(off, pid);
        }
    }

    fn write_pid(&self, off: usize, pid: i32) {
        let mut tmp = [0u8; 20];
        let bytes = crate::fmt::int_bytes(&mut tmp, pid.max(0) as i64);
        for (i, &b) in bytes.iter().enumerate() {
            if let Some(cell) = self.buf.get(off + i) {
                cell.store(b, Ordering::Relaxed);
            }
        }
        if let Some(cell) = self.buf.get(off + bytes.len()) {
            cell.store(0, Ordering::Relaxed);
        }
    }

    #[cfg(test)]
    pub fn listen_pid_text(&self) -> Option<String> {
        let off = self.listen_pid_off?;
        let bytes: Vec<u8> = self.buf[off..].iter().map(|b| b.load(Ordering::Relaxed)).take_while(|&b| b != 0).collect();
        Some(String::from_utf8(bytes).unwrap())
    }

    #[inline]
    pub fn as_ptr(&self) -> *const *const u8 {
        self.ptrs.as_ptr()
    }
}

/// Pre-packed, allocation-free execution setup for a service process.
#[derive(Debug)]
pub struct ExecSetup {
    argv_buf: Box<[u8]>,
    prog_len: usize,
    argvp: Box<[*const u8]>,
    env: Rc<EnvBlock>,
    pub chdir: Option<Vec<u8>>,
    /// `(uid, gid, supplementary groups)`
    pub user: Option<(u32, u32, Vec<u32>)>,
    pub nice: Option<i32>,
    pub oom_score_adj: i32,
    /// Errno of last failed child `oom_score_adj` write (0 on success).
    oom_error: AtomicU32,
    pub umask: Option<u32>,
    pub rlimits: Vec<(usize, u64)>,
    pub ambient_caps: u64,
    pub cgroup_procs: Option<Box<[u8]>>,
    #[cfg(test)]
    pub test_stall_fifo: Option<Box<[u8]>>,
}

fn pack_cstrings(items: &[String], what: &str) -> Result<(Box<[u8]>, Box<[*const u8]>, usize), String> {
    let mut total = 0usize;
    for s in items {
        if s.contains('\0') {
            return Err(format!("{what} contains a NUL byte"));
        }
        total += s.len() + 1;
    }
    let mut buf = Vec::with_capacity(total);
    let mut offs = Offs::<16>::new(items.len());
    for s in items {
        offs.push(buf.len());
        buf.extend_from_slice(s.as_bytes());
        buf.push(0);
    }
    let prog_len = items.first().map_or(0, String::len);
    let boxed = buf.into_boxed_slice();
    let ptrs = unsafe { offs.to_ptrs(boxed.as_ptr()) };
    Ok((boxed, ptrs, prog_len))
}

impl ExecSetup {
    pub fn new(argv: &[String], envp: &[(String, String)]) -> Result<ExecSetup, String> {
        Self::with_env(argv, EnvBlock::new(envp)?)
    }

    pub fn with_env(argv: &[String], env: Rc<EnvBlock>) -> Result<ExecSetup, String> {
        let (argv_buf, argvp, prog_len) = pack_cstrings(argv, "exec")?;
        Ok(ExecSetup {
            argv_buf, prog_len, argvp, env,
            chdir: None, user: None, nice: None,
            oom_score_adj: DEFAULT_OOM_SCORE_ADJ, oom_error: AtomicU32::new(0),
            umask: None, rlimits: Vec::new(),
            ambient_caps: 0, cgroup_procs: None,
            #[cfg(test)]
            test_stall_fifo: None,
        })
    }

    pub fn set_cgroup_procs(&mut self, path: &str) {
        let mut b = Vec::with_capacity(path.len() + 1);
        b.extend_from_slice(path.as_bytes());
        b.push(0);
        self.cgroup_procs = Some(b.into_boxed_slice());
    }

    /// `uid 0` keeps the parent's credentials.
    pub fn set_user(&mut self, ids: (u32, u32, Vec<u32>)) {
        self.user = if ids.0 == 0 { None } else { Some(ids) };
    }

    pub fn set_chdir(&mut self, dir: Option<&str>) -> Result<(), String> {
        match dir {
            None => self.chdir = None,
            Some(d) if d.contains('\0') => return Err("chdir contains a NUL byte".to_string()),
            Some(d) => self.chdir = Some(d.as_bytes().to_vec()),
        }
        Ok(())
    }

    pub fn take_oom_error(&self) -> Option<Errno> {
        match self.oom_error.swap(0, Ordering::Acquire) {
            0 => None,
            e => Some(Errno(e as i32)),
        }
    }

    pub fn program_bytes(&self) -> &[u8] {
        self.argv_buf.get(..self.prog_len).unwrap_or(&[])
    }

    pub fn program(&self) -> &str {
        // Validated as UTF-8 at configuration time.
        unsafe { core::str::from_utf8_unchecked(self.program_bytes()) }
    }

    pub fn spawn(&self, fds: &[(RawFd, RawFd)], ctty: Option<RawFd>, new_session: bool) -> Result<i32, SpawnError> {
        self.spawn_within(fds, ctty, new_session, SPAWN_TIMEOUT_NS)
    }

    /// `CLONE_VM` on a dedicated mapping, waiting up to `timeout_ns` for `execve`.
    /// Timed-out children are SIGKILLed and their mapping is quarantined until reaped.
    pub fn spawn_within(&self, fds: &[(RawFd, RawFd)], ctty: Option<RawFd>, new_session: bool, timeout_ns: u64) -> Result<i32, SpawnError> {
        #[cfg(test)]
        let _serial = oom_guard();
        let clone_err = |errno| SpawnError { stage: Stage::Clone, errno };
        let base = match REUSABLE_SPAWN_MAP.swap(0, Ordering::AcqRel) {
            0 => sys::mmap_anon(SPAWN_MAP).map_err(clone_err)?,
            cached => cached,
        };
        let slot = unsafe { &mut *(base as *mut PoolSlot) };
        *slot = PoolSlot::empty();
        slot.fill(self, fds, ctty, new_session, false);
        slot.ctid.store(1, Ordering::Release);
        let restore_oom = parent_oom_before_spawn();
        let stack_top = (base + SPAWN_MAP) as *mut u8;
        let slot_ptr = slot as *mut PoolSlot as *mut core::ffi::c_void;
        let pid = match unsafe { sys::clone_vm_async(stack_top, pool_child_entry, slot_ptr, slot.ctid.as_ptr()) } {
            Ok(pid) => pid,
            Err(errno) => {
                release_spawn_map(base);
                return Err(clone_err(errno));
            }
        };
        let res = if !wait_released(&slot.ctid, crate::time::now_ns().saturating_add(timeout_ns)) {
            let _ = sys::kill(pid, sys::SIGKILL);
            quarantine(pid, base);
            Err(SpawnError { stage: Stage::Timeout, errno: Errno::TIMEDOUT })
        } else {
            let code = slot.err_code.load(Ordering::Acquire);
            if matches!(restore_oom, Some(want) if want != self.oom_score_adj) {
                wait_left_our_mm(sys::getpid(), pid);
            }
            release_spawn_map(base);
            if code != 0 {
                let _ = sys::wait_pid(pid);
                Err(SpawnError::unpack(code))
            } else {
                Ok(pid)
            }
        };
        if let Some(want) = restore_oom {
            restore_parent_oom(want, self.oom_score_adj);
        }
        res
    }
}

/// How long PID 1 waits for a child to reach `execve` before giving up on it.
pub const SPAWN_TIMEOUT_NS: u64 = 5_000_000_000;

/// One spawn's own mapping: `PoolSlot` + child stack; pages dropped via `MADV_DONTNEED` on reuse.
const SPAWN_MAP: usize = 4 * 4096;

static REUSABLE_SPAWN_MAP: AtomicUsize = AtomicUsize::new(0);

fn release_spawn_map(base: usize) {
    if sys::madvise(base, SPAWN_MAP, sys::MADV_DONTNEED).is_ok()
        && REUSABLE_SPAWN_MAP.compare_exchange(0, base, Ordering::AcqRel, Ordering::Relaxed).is_ok()
    {
        return;
    }
    let _ = sys::munmap(base, SPAWN_MAP);
}

/// Waits until the kernel clears `ctid` (exec or exit) or `deadline` is reached.
pub(crate) fn wait_released(ctid: &AtomicU32, deadline: u64) -> bool {
    for _ in 0..32 {
        if ctid.load(Ordering::Acquire) == 0 {
            return true;
        }
        core::hint::spin_loop();
    }
    loop {
        if ctid.load(Ordering::Acquire) == 0 {
            return true;
        }
        let now = crate::time::now_ns();
        if now >= deadline {
            return false;
        }
        sys::futex_wait_timeout(ctid.as_ptr(), 1, deadline - now);
    }
}

/// Waits until `pid` stops sharing our `mm`. The kernel clears `ctid` just before
/// switching the execing child to its new `mm`; restoring our `oom_score_adj`
/// before that switch completes would propagate PID 1's value to the child.
fn wait_left_our_mm(me: i32, pid: i32) {
    for attempt in 0..200 {
        match sys::same_vm(me, pid) {
            Ok(true) if attempt < 16 => core::hint::spin_loop(),
            Ok(true) => sys::clock_nanosleep(sys::CLOCK_MONOTONIC, 20_000),
            Ok(false) => return,
            Err(_) => {
                sys::clock_nanosleep(sys::CLOCK_MONOTONIC, 2_000_000);
                return;
            }
        }
    }
}

/// Whether a `CLONE_VM` child's `oom_score_adj` write reaches us (always except global init).
fn oom_reaches_parent() -> bool {
    static KNOWN: AtomicU32 = AtomicU32::new(0); // 0 unknown, 1 yes, 2 no
    match KNOWN.load(Ordering::Relaxed) {
        1 => true,
        2 => false,
        _ => {
            let yes = sys::getpid() != 1 || !crate::shutdown::in_root_pid_ns();
            KNOWN.store(if yes { 1 } else { 2 }, Ordering::Relaxed);
            yes
        }
    }
}

/// Tests only: serializes spawns and `oom_score_adj` checks across test threads (re-entrant).
#[cfg(test)]
pub(crate) fn oom_guard() -> OomGuard {
    use std::cell::Cell;
    thread_local! { static HELD: Cell<u32> = const { Cell::new(0) }; }
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let depth = HELD.with(Cell::get);
    let guard = (depth == 0).then(|| LOCK.lock().unwrap_or_else(|e| e.into_inner()));
    HELD.with(|h| h.set(depth + 1));
    OomGuard { guard, held: &HELD }
}

#[cfg(test)]
pub(crate) struct OomGuard {
    guard: Option<std::sync::MutexGuard<'static, ()>>,
    held: &'static std::thread::LocalKey<std::cell::Cell<u32>>,
}

#[cfg(test)]
impl Drop for OomGuard {
    fn drop(&mut self) {
        self.held.with(|h| h.set(h.get() - 1));
        drop(self.guard.take());
    }
}

// ------------------------------------------- timed-out children's memory

/// Quarantined mappings of timed-out, unreaped children. A full table retires the mapping safely.
const QUARANTINE: usize = 8;
static QUARANTINE_PID: [AtomicI32; QUARANTINE] = [const { AtomicI32::new(0) }; QUARANTINE];
static QUARANTINE_BASE: [AtomicUsize; QUARANTINE] = [const { AtomicUsize::new(0) }; QUARANTINE];
static QUARANTINED: AtomicU32 = AtomicU32::new(0);

fn quarantine(pid: i32, base: usize) {
    for k in 0..QUARANTINE {
        if QUARANTINE_PID[k].compare_exchange(0, -1, Ordering::AcqRel, Ordering::Relaxed).is_ok() {
            QUARANTINE_BASE[k].store(base, Ordering::Release);
            QUARANTINE_PID[k].store(pid, Ordering::Release);
            QUARANTINED.fetch_add(1, Ordering::AcqRel);
            return;
        }
    }
}

/// Frees the quarantined mapping of a timed-out child once PID 1 reaps it.
pub fn reaped(pid: i32) {
    if pid <= 0 || QUARANTINED.load(Ordering::Acquire) == 0 {
        return;
    }
    for k in 0..QUARANTINE {
        if QUARANTINE_PID[k].load(Ordering::Acquire) == pid {
            let base = QUARANTINE_BASE[k].load(Ordering::Acquire);
            let _ = sys::munmap(base, SPAWN_MAP);
            QUARANTINE_PID[k].store(0, Ordering::Release);
            QUARANTINED.fetch_sub(1, Ordering::AcqRel);
        }
    }
}

pub fn quarantined(pid: i32) -> Option<usize> {
    (0..QUARANTINE).find(|&k| QUARANTINE_PID[k].load(Ordering::Acquire) == pid).map(|k| QUARANTINE_BASE[k].load(Ordering::Acquire))
}

// ------------------------------------------------ zero-COW parallel SpawnPool

const POOL_SLOTS: usize = 64;
const POOL_STACK: usize = 8192;
const POOL_SLOTS_PAGE: usize = 3 * 4096;
pub const MAX_SPAWN_FDS: usize = 16;

#[repr(C, align(64))]
struct PoolSlot {
    started: u64,
    setup: *const ExecSetup,
    argv: *const *const u8,
    envp: *const *const u8,
    fds: [(RawFd, RawFd); MAX_SPAWN_FDS],
    /// Set to `1` before `clone_vm_async`; cleared to `0` + `futex_wake` by kernel `mm_release`.
    ctid: AtomicU32,
    err_code: AtomicU32,
    pid: i32,
    unit_idx: u32,
    ctty: Option<RawFd>,
    nfds: u8,
    /// Timed-out child may still use this slot/stack: never reuse.
    poisoned: bool,
    new_session: bool,
    /// Parent is at `DEFAULT_OOM_SCORE_ADJ` (0), so default children inherit it directly.
    skip_default_oom: bool,
}

const _: () = assert!(POOL_SLOTS * core::mem::size_of::<PoolSlot>() <= POOL_SLOTS_PAGE);

impl PoolSlot {
    fn empty() -> Self {
        PoolSlot {
            started: 0, setup: core::ptr::null(), argv: core::ptr::null(), envp: core::ptr::null(),
            fds: [(0, 0); MAX_SPAWN_FDS], ctid: AtomicU32::new(0), err_code: AtomicU32::new(0),
            pid: 0, unit_idx: 0, ctty: None, nfds: 0,
            poisoned: false, new_session: true, skip_default_oom: false,
        }
    }

    fn fill(&mut self, setup: &ExecSetup, fds: &[(RawFd, RawFd)], ctty: Option<RawFd>, new_session: bool, skip_default_oom: bool) {
        self.setup = setup;
        self.argv = setup.argvp.as_ptr();
        self.envp = setup.env.as_ptr();
        self.nfds = fds.len().min(MAX_SPAWN_FDS) as u8;
        self.fds[..self.nfds as usize].copy_from_slice(&fds[..self.nfds as usize]);
        self.ctty = ctty;
        self.new_session = new_session;
        self.skip_default_oom = skip_default_oom;
        self.err_code.store(0, Ordering::Relaxed);
    }
}

/// Temporary pool of `CLONE_VM` child stacks + slots in one `MmapBuf` for parallel boot.
/// `munmap`ped on drop unless `tainted` by a timed-out child.
pub struct SpawnPool {
    mem: MmapBuf,
    cursor: usize,
    inited: usize,
    parent_oom: Option<i32>,
    timeout_ns: u64,
    /// A child timed out: `mem` must never be unmapped.
    tainted: bool,
    skip_default_oom: bool,
    #[cfg(test)]
    _serial: OomGuard,
}

impl SpawnPool {
    pub fn new_boot(skip_default_oom: bool) -> sys::Res<Self> {
        Self::with_options(SPAWN_TIMEOUT_NS, skip_default_oom)
    }

    fn with_options(timeout_ns: u64, skip_default_oom: bool) -> sys::Res<Self> {
        #[cfg(test)]
        let serial = oom_guard();
        let mem = MmapBuf::new(POOL_SLOTS_PAGE + POOL_SLOTS * POOL_STACK)?;
        Ok(SpawnPool {
            mem, cursor: 0, inited: 0, timeout_ns, tainted: false, skip_default_oom,
            parent_oom: if skip_default_oom { None } else { parent_oom_before_spawn() },
            #[cfg(test)]
            _serial: serial,
        })
    }

    #[inline]
    fn slot(&self, i: usize) -> &PoolSlot {
        unsafe { &*(self.mem.as_ptr() as *const PoolSlot).add(i) }
    }

    #[inline]
    fn slot_mut(&mut self, i: usize) -> &mut PoolSlot {
        unsafe { &mut *(self.mem.as_mut_ptr() as *mut PoolSlot).add(i) }
    }

    fn finish_slot(&mut self, i: usize, on_fail: &mut dyn FnMut(u32, i32, SpawnError)) {
        let s = self.slot_mut(i);
        if s.pid != 0 && !s.poisoned {
            let err = s.err_code.swap(0, Ordering::AcqRel);
            let (pid, unit_idx) = (s.pid, s.unit_idx);
            s.pid = 0;
            if err != 0 {
                let _ = sys::wait_pid(pid);
                on_fail(unit_idx, pid, SpawnError::unpack(err));
            }
        }
    }

    fn settle(&mut self, i: usize, on_fail: &mut dyn FnMut(u32, i32, SpawnError)) {
        let s = self.slot(i);
        let (busy, deadline) = (s.pid != 0 && !s.poisoned, s.started.saturating_add(self.timeout_ns));
        if busy && !wait_released(&self.slot(i).ctid, deadline) {
            let s = self.slot_mut(i);
            let (pid, unit_idx) = (s.pid, s.unit_idx);
            s.poisoned = true;
            self.tainted = true;
            let _ = sys::kill(pid, sys::SIGKILL);
            on_fail(unit_idx, pid, SpawnError { stage: Stage::Timeout, errno: Errno::TIMEDOUT });
        }
    }

    fn acquire(&mut self, on_fail: &mut dyn FnMut(u32, i32, SpawnError)) -> Option<usize> {
        let n = self.inited;
        if n > 0 {
            let start = self.cursor % n;
            for off in 0..n {
                let i = (start + off) % n;
                if !self.slot(i).poisoned && self.slot(i).ctid.load(Ordering::Acquire) == 0 {
                    self.finish_slot(i, on_fail);
                    self.cursor = i + 1;
                    return Some(i);
                }
            }
        }
        if n < POOL_SLOTS {
            unsafe { (self.mem.as_mut_ptr() as *mut PoolSlot).add(n).write(PoolSlot::empty()) };
            self.inited = n + 1;
            self.cursor = n + 1;
            return Some(n);
        }
        for off in 0..POOL_SLOTS {
            let i = (self.cursor + off) % POOL_SLOTS;
            if self.slot(i).poisoned {
                continue;
            }
            self.settle(i, on_fail);
            if !self.slot(i).poisoned {
                self.finish_slot(i, on_fail);
                self.cursor = (i + 1) % POOL_SLOTS;
                return Some(i);
            }
        }
        None
    }

    /// Spawns `setup` asynchronously in a free `CLONE_VM` stack slot.
    ///
    /// # Safety
    /// `setup` must remain valid and unmoved until [`SpawnPool::drain`] returns.
    pub unsafe fn spawn(
        &mut self,
        unit_idx: u32,
        setup: *const ExecSetup,
        fds: &[(RawFd, RawFd)],
        ctty: Option<RawFd>,
        new_session: bool,
        on_fail: &mut dyn FnMut(u32, i32, SpawnError),
    ) -> Result<i32, SpawnError> {
        let sref = &*setup;
        if sref.oom_score_adj != DEFAULT_OOM_SCORE_ADJ {
            // Drain pool before custom oom_score_adj so it cannot propagate to siblings sharing our mm.
            self.drain(on_fail);
            return sref.spawn_within(fds, ctty, new_session, self.timeout_ns);
        }
        let Some(i) = self.acquire(on_fail) else {
            return sref.spawn_within(fds, ctty, new_session, self.timeout_ns);
        };
        let stack_top = self.mem.as_mut_ptr().add(POOL_SLOTS_PAGE + (i + 1) * POOL_STACK);
        let skip_oom = self.skip_default_oom;
        let slot = self.slot_mut(i);
        slot.unit_idx = unit_idx;
        slot.fill(sref, fds, ctty, new_session, skip_oom);
        slot.started = crate::time::now_ns();
        slot.ctid.store(1, Ordering::Release);
        let slot_ptr = slot as *mut PoolSlot as *mut core::ffi::c_void;
        match sys::clone_vm_async(stack_top, pool_child_entry, slot_ptr, slot.ctid.as_ptr()) {
            Ok(pid) => {
                slot.pid = pid;
                Ok(pid)
            }
            Err(errno) => {
                slot.ctid.store(0, Ordering::Relaxed);
                Err(SpawnError { stage: Stage::Clone, errno })
            }
        }
    }

    /// Waits for all in-flight children to leave our `mm` and reports any spawn failures.
    pub fn drain(&mut self, on_fail: &mut dyn FnMut(u32, i32, SpawnError)) {
        let restore_want = self.parent_oom.filter(|&w| w != DEFAULT_OOM_SCORE_ADJ);
        let need_mm_check = restore_want.is_some() || self.skip_default_oom;
        let me = if need_mm_check { sys::getpid() } else { 0 };
        for i in 0..self.inited {
            self.settle(i, on_fail);
        }
        for i in 0..self.inited {
            let s = self.slot(i);
            if need_mm_check && s.pid != 0 && !s.poisoned {
                wait_left_our_mm(me, s.pid);
            }
            self.finish_slot(i, on_fail);
        }
        if let Some(want) = restore_want {
            restore_parent_oom(want, DEFAULT_OOM_SCORE_ADJ);
        }
    }
}

impl Drop for SpawnPool {
    fn drop(&mut self) {
        if self.tainted {
            // Timed-out child may still touch its slot/stack: never unmap.
            core::mem::forget(core::mem::replace(&mut self.mem, MmapBuf::empty()));
        }
    }
}

#[inline(never)]
unsafe extern "C" fn pool_child_entry(ctx: *mut core::ffi::c_void) -> ! {
    let slot = &*(ctx as *const PoolSlot);
    if let Err((stage, errno)) = child_exec(slot) {
        slot.err_code.store(SpawnError::pack(stage, errno), Ordering::Release);
    }
    sys::exit_group(127);
}

/// Runs in the `CLONE_VM` child on its 8 KiB stack: must never allocate, panic, or mutate parent state
/// other than its own slot and `setup.oom_error`.
unsafe fn child_exec(slot: &PoolSlot) -> Result<(), (Stage, Errno)> {
    let setup = &*slot.setup;
    let at = |stage: Stage| move |err: Errno| (stage, err);
    sys::sigprocmask(sys::SIG_SETMASK, 0).map_err(at(Stage::Internal))?;
    if slot.new_session {
        let _ = sys::setsid();
    }
    // Move any source fd that is also a target of another pair out of the way first.
    let mut pairs = [(0 as RawFd, 0 as RawFd); MAX_SPAWN_FDS];
    let n = (slot.nfds as usize).min(MAX_SPAWN_FDS);
    pairs[..n].copy_from_slice(&slot.fds[..n]);
    for i in 0..n {
        let src = pairs[i].0;
        if src != pairs[i].1 && pairs[..n].iter().any(|&(_, dst)| dst == src) {
            if let Ok(high) = sys::fcntl_arg(src, sys::F_DUPFD_CLOEXEC, 64) {
                pairs[i].0 = high as RawFd;
            }
        }
    }
    for &(src, dst) in &pairs[..n] {
        if src == dst {
            let _ = sys::fcntl_arg(dst, sys::F_SETFD, 0);
        } else {
            let _ = sys::dup3(src, dst);
        }
    }
    if let Some(tty) = slot.ctty {
        let _ = sys::ioctl_us(tty, sys::TIOCSCTTY, 1);
    }
    #[cfg(test)]
    if let Some(fifo) = setup.test_stall_fifo.as_deref() {
        let _ = sys::openat_c(sys::AT_FDCWD, fifo.as_ptr(), sys::o::WRONLY | sys::o::CLOEXEC);
    }
    // Write oom_score_adj before dropping privileges (lowering needs CAP_SYS_RESOURCE).
    if !(slot.skip_default_oom && setup.oom_score_adj == DEFAULT_OOM_SCORE_ADJ) {
        let oom = set_own_oom_score_adj(setup.oom_score_adj).err().map_or(0, |e| e.0 as u32);
        setup.oom_error.store(oom, Ordering::Release);
    }
    if let Some(mask) = setup.umask {
        sys::umask(mask);
    }
    for &(res, lim) in &setup.rlimits {
        let _ = sys::setrlimit(res, lim, lim);
    }
    if let Some(dir) = &setup.chdir {
        sys::chdir(dir).map_err(at(Stage::Chdir))?;
    }
    if let Some(cg) = setup.cgroup_procs.as_deref() {
        if let Ok(fd) = sys::openat_c(sys::AT_FDCWD, cg.as_ptr(), sys::o::WRONLY | sys::o::CLOEXEC) {
            let _ = sys::write(fd, b"0\n");
            sys::close_quiet(fd);
        }
    }
    if setup.ambient_caps != 0 && setup.user.is_some() {
        let _ = sys::prctl(sys::PR_SET_KEEPCAPS, 1);
    }
    if let Some((uid, gid, groups)) = &setup.user {
        sys::setgroups(groups).map_err(at(Stage::SetGroups))?;
        sys::setgid(*gid).map_err(at(Stage::SetGid))?;
        sys::setuid(*uid).map_err(at(Stage::SetUid))?;
    }
    if setup.ambient_caps != 0 {
        let _ = sys::apply_ambient_caps(setup.ambient_caps);
    }
    if let Some(nice) = setup.nice {
        let _ = sys::setpriority(nice);
    }
    setup.env.set_pids();
    sys::execve(slot.argv, slot.envp).map_err(at(Stage::Exec))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    fn strings(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    struct NullFds(RawFd);
    impl NullFds {
        fn new() -> Self { Self(sys::open(b"/dev/null", sys::o::RDWR, 0).unwrap()) }
        fn fds(&self) -> [(RawFd, RawFd); 3] { [(self.0, 0), (self.0, 1), (self.0, 2)] }
    }
    impl Drop for NullFds {
        fn drop(&mut self) { sys::close_quiet(self.0); }
    }

    fn print_oom() -> Vec<String> {
        strings(&["/bin/sh", "-c", "cat /proc/self/oom_score_adj"])
    }

    fn assert_oom(got: (i32, Option<Errno>), want: i32, inherited: i32) {
        match got {
            (v, None) => assert_eq!(v, want, "child did not get oom_score_adj {want}"),
            (v, Some(e)) => {
                assert!(want < inherited, "raising oom_score_adj never needs privileges, yet it failed: {e}");
                assert_eq!(v, inherited);
            }
        }
    }

    fn run_capture(setup: &ExecSetup, extra: &[(RawFd, RawFd)]) -> (i32, String) {
        let null = NullFds::new();
        let [r, w] = sys::pipe2().unwrap();
        let mut fds = vec![(null.0, 0), (w, 1), (null.0, 2)];
        fds.extend_from_slice(extra);
        let pid = setup.spawn(&fds, None, true).unwrap();
        sys::close_quiet(w);
        let (_, status) = sys::wait_pid(pid).unwrap();
        assert_eq!(status, 0);
        let out = sys::read_fd_all(r, 4096).unwrap();
        sys::close_quiet(r);
        (pid, String::from_utf8(out).unwrap())
    }

    fn child_oom(setup: &ExecSetup) -> (i32, Option<Errno>) {
        let (_, out) = run_capture(setup, &[]);
        (out.trim().parse().unwrap(), setup.take_oom_error())
    }

    #[test]
    fn a_source_that_is_another_pairs_target_is_not_overwritten() {
        let pipe_with = |text: &[u8]| {
            let [r, w] = sys::pipe2().unwrap();
            sys::write_all(w, text).unwrap();
            sys::close_quiet(w);
            r
        };
        let (a, b) = (pipe_with(b"AAA"), pipe_with(b"BBB"));
        let x = sys::fcntl_arg(b, sys::F_DUPFD_CLOEXEC, 10).unwrap() as RawFd;
        let y = sys::fcntl_arg(b, sys::F_DUPFD_CLOEXEC, x as usize + 1).unwrap() as RawFd;
        sys::close_quiet(y);
        let setup = ExecSetup::new(&strings(&["/bin/sh", "-c", &format!("cat /proc/self/fd/{x}; cat /proc/self/fd/{y}")]), &[]).unwrap();
        let (_, out) = run_capture(&setup, &[(a, x), (x, y)]);
        for fd in [a, b, x] {
            sys::close_quiet(fd);
        }
        assert_eq!(out, "AAABBB");
    }

    #[test]
    fn listen_pid_is_the_childs_own() {
        let env = EnvBlock::new_with_listen_pid(&[("LISTEN_FDS".to_string(), "1".to_string())]).unwrap();
        assert_eq!(env.listen_pid_text().as_deref(), Some("00000000000"));
        let setup = ExecSetup::with_env(&strings(&["/bin/sh", "-c", "echo $LISTEN_PID $LISTEN_FDS $$"]), env.clone()).unwrap();
        for _ in 0..2 {
            let (pid, out) = run_capture(&setup, &[]);
            assert_eq!(out.trim(), format!("{pid} 1 {pid}"));
        }
        let plain = ExecSetup::new(&strings(&["/bin/sh", "-c", "echo [$LISTEN_PID]"]), &[]).unwrap();
        assert_eq!(run_capture(&plain, &[]).1.trim(), "[]");
    }

    #[test]
    fn children_do_not_inherit_pid1_oom_score_adj() {
        let _g = oom_guard();
        let parent = own_oom_score_adj().expect("/proc/self/oom_score_adj");
        let default = ExecSetup::new(&print_oom(), &[]).unwrap();
        assert_eq!(default.oom_score_adj, DEFAULT_OOM_SCORE_ADJ);
        assert_oom(child_oom(&default), DEFAULT_OOM_SCORE_ADJ, parent);

        let mut custom = ExecSetup::new(&print_oom(), &[]).unwrap();
        custom.oom_score_adj = 500;
        assert_eq!(child_oom(&custom), (500, None));
        assert_eq!(own_oom_score_adj(), Some(parent));
    }

    #[test]
    fn oom_score_adj_failures_are_reported_not_fatal() {
        let _g = oom_guard();
        let parent = own_oom_score_adj().unwrap();
        let mut setup = ExecSetup::new(&print_oom(), &[]).unwrap();
        setup.oom_score_adj = -1000;
        let (value, err) = child_oom(&setup);
        match err {
            None => assert_eq!(value, -1000),
            Some(e) => {
                assert_eq!(e, Errno::ACCES);
                assert_eq!(value, parent);
            }
        }
        assert_eq!(setup.take_oom_error(), None);
    }

    #[test]
    fn pool_children_reset_oom_score_adj_without_touching_the_parent() {
        let _g = oom_guard();
        let parent = own_oom_score_adj().unwrap();
        let dir = std::env::temp_dir().join(format!("graninit-oom-pool-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let null = NullFds::new();
        let fds = null.fds();

        let setups: Vec<ExecSetup> = (0..40)
            .map(|i| {
                let cmd = format!("cat /proc/self/oom_score_adj > {}/{i}", dir.display());
                let mut s = ExecSetup::new(&strings(&["/bin/sh", "-c", &cmd]), &[]).unwrap();
                if i == 5 {
                    s.oom_score_adj = 700;
                }
                s
            })
            .collect();
        let mut pool = SpawnPool::new_boot(false).unwrap();
        let mut fails = Vec::new();
        let mut on_fail = |idx: u32, _pid: i32, e: SpawnError| fails.push((idx, e));
        let mut pids = Vec::new();
        for (i, s) in setups.iter().enumerate() {
            pids.push(unsafe { pool.spawn(i as u32, s, &fds, None, true, &mut on_fail) }.unwrap());
        }
        pool.drain(&mut on_fail);
        assert!(fails.is_empty(), "{fails:?}");
        assert_eq!(own_oom_score_adj(), Some(parent), "the pool changed its parent's oom_score_adj");
        for pid in pids {
            assert_eq!(sys::wait_pid(pid).unwrap().1, 0);
        }
        for (i, s) in setups.iter().enumerate() {
            let text = std::fs::read_to_string(dir.join(i.to_string())).unwrap();
            let want = if i == 5 { 700 } else { DEFAULT_OOM_SCORE_ADJ };
            assert_oom((text.trim().parse().unwrap(), s.take_oom_error()), want, parent);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn post_boot_respawns_never_change_the_parents_oom_score_adj() {
        let _g = oom_guard();
        let parent = own_oom_score_adj().unwrap();
        let null = NullFds::new();
        let fds = null.fds();
        let boot = ExecSetup::new(&strings(&["/bin/true"]), &[]).unwrap();
        let mut pool = SpawnPool::new_boot(false).unwrap();
        let mut on_fail = |_: u32, _: i32, e: SpawnError| panic!("{e:?}");
        let pid = unsafe { pool.spawn(0, &boot, &fds, None, true, &mut on_fail) }.unwrap();
        pool.drain(&mut on_fail);
        drop(pool);
        sys::wait_pid(pid).unwrap();
        assert_eq!(own_oom_score_adj(), Some(parent));

        let mut custom = ExecSetup::new(&strings(&["/bin/true"]), &[]).unwrap();
        custom.oom_score_adj = 900;
        let default = ExecSetup::new(&strings(&["/bin/true"]), &[]).unwrap();
        for round in 0..8 {
            for setup in [&custom, &default] {
                let pid = setup.spawn(&fds, None, true).unwrap();
                sys::wait_pid(pid).unwrap();
                assert_eq!(own_oom_score_adj(), Some(parent), "respawn {round} changed the parent's oom_score_adj");
            }
        }
    }

    #[test]
    fn spawns_and_reports_exec_failures() {
        let null = NullFds::new();
        let fds = null.fds();
        let env = [("GRANINIT_TEST".to_string(), "1".to_string())];

        let ok = ExecSetup::new(&strings(&["/bin/true"]), &env).unwrap();
        let pid = ok.spawn(&fds, None, true).unwrap();
        assert_eq!(sys::wait_pid(pid).unwrap(), (pid, 0));

        let missing = ExecSetup::new(&strings(&["/nonexistent/binary"]), &env).unwrap();
        let err = missing.spawn(&fds, None, true).unwrap_err();
        assert_eq!((err.stage, err.errno), (Stage::Exec, Errno::NOENT));

        let mut bad_dir = ExecSetup::new(&strings(&["/bin/true"]), &env).unwrap();
        bad_dir.set_chdir(Some("/nonexistent/dir")).unwrap();
        let err = bad_dir.spawn(&fds, None, true).unwrap_err();
        assert_eq!((err.stage, err.errno), (Stage::Chdir, Errno::NOENT));

        let dir = ExecSetup::new(&strings(&["/tmp"]), &env).unwrap();
        assert_eq!(dir.spawn(&fds, None, true).unwrap_err().stage, Stage::Exec);
    }

    #[test]
    fn spawn_pool_runs_parallel_and_reports_errors() {
        let _g = oom_guard();
        let null = NullFds::new();
        let fds = null.fds();
        let ok = ExecSetup::new(&strings(&["/bin/true"]), &[]).unwrap();
        let missing = ExecSetup::new(&strings(&["/nonexistent/binary"]), &[]).unwrap();

        let mut pool = SpawnPool::new_boot(false).unwrap();
        let mut fails: Vec<(u32, SpawnError)> = Vec::new();
        let mut pids: Vec<i32> = Vec::new();
        let mut on_fail = |idx: u32, _pid: i32, e: SpawnError| fails.push((idx, e));

        for i in 0..48u32 {
            let setup: *const ExecSetup = if i == 7 || i == 40 { &missing } else { &ok };
            let pid = unsafe { pool.spawn(i, setup, &fds, None, true, &mut on_fail) }.unwrap();
            if i != 7 && i != 40 {
                pids.push(pid);
            }
        }
        pool.drain(&mut on_fail);
        for pid in pids {
            assert_eq!(sys::wait_pid(pid).unwrap().1, 0);
        }
        fails.sort_by_key(|&(i, _)| i);
        assert_eq!(fails, [
            (7, SpawnError { stage: Stage::Exec, errno: Errno::NOENT }),
            (40, SpawnError { stage: Stage::Exec, errno: Errno::NOENT }),
        ]);
    }

    extern "C" {
        fn mkfifo(path: *const core::ffi::c_char, mode: u32) -> i32;
    }

    /// A FIFO nobody reads: opening it for writing blocks a child before `execve`.
    pub(crate) fn stall_fifo(name: &str) -> (std::path::PathBuf, Box<[u8]>) {
        let dir = std::env::temp_dir().join(format!("graninit-stall-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let fifo = dir.join("fifo");
        let c = std::ffi::CString::new(fifo.to_str().unwrap()).unwrap();
        assert_eq!(unsafe { mkfifo(c.as_ptr(), 0o600) }, 0);
        let mut nul = fifo.to_str().unwrap().as_bytes().to_vec();
        nul.push(0);
        (dir, nul.into_boxed_slice())
    }

    fn mapped(addr: usize) -> bool {
        std::fs::read_to_string("/proc/self/maps").unwrap().lines().any(|l| {
            let (a, b) = l.split_once(' ').unwrap().0.split_once('-').unwrap();
            (usize::from_str_radix(a, 16).unwrap()..usize::from_str_radix(b, 16).unwrap()).contains(&addr)
        })
    }

    #[test]
    fn a_child_that_never_execs_times_out_and_keeps_its_memory_until_reaped() {
        let _g = oom_guard();
        let (dir, fifo) = stall_fifo("spawn");
        let null = NullFds::new();
        let fds = null.fds();
        let mut stalled = ExecSetup::new(&strings(&["/bin/true"]), &[]).unwrap();
        stalled.test_stall_fifo = Some(fifo);
        let t0 = std::time::Instant::now();
        let err = stalled.spawn_within(&fds, None, true, 300_000_000).unwrap_err();
        let took = t0.elapsed();
        assert_eq!((err.stage, err.errno), (Stage::Timeout, Errno::TIMEDOUT));
        assert!(took >= std::time::Duration::from_millis(250) && took < std::time::Duration::from_secs(3), "took {took:?}");

        let pid = (0..QUARANTINE).map(|k| QUARANTINE_PID[k].load(Ordering::Acquire)).find(|&p| p > 0 && sys::kill(p, 0).is_ok()).expect("timed-out child not quarantined");
        let base = quarantined(pid).unwrap();
        assert!(mapped(base), "the stuck child's memory was unmapped before it was reaped");
        let ok = ExecSetup::new(&strings(&["/bin/true"]), &[]).unwrap();
        for _ in 0..5 {
            let p = ok.spawn(&fds, None, true).unwrap();
            assert_eq!(sys::wait_pid(p).unwrap().1, 0);
            assert!(mapped(base), "a later spawn released the quarantined memory");
        }
        assert_eq!(quarantined(pid), Some(base));
        let (_, status) = sys::wait_pid(pid).unwrap();
        assert_eq!(status & 0x7f, sys::SIGKILL, "status {status:#x}");
        reaped(pid);
        assert_eq!(quarantined(pid), None);
        assert!(!mapped(base), "quarantined memory leaked after the child was reaped");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_stuck_pool_child_times_out_without_holding_up_the_rest() {
        let _g = oom_guard();
        let (dir, fifo) = stall_fifo("pool");
        let null = NullFds::new();
        let fds = null.fds();
        let ok = ExecSetup::new(&strings(&["/bin/true"]), &[]).unwrap();
        let mut stalled = ExecSetup::new(&strings(&["/bin/true"]), &[]).unwrap();
        stalled.test_stall_fifo = Some(fifo);
        let mut pool = SpawnPool::with_options(300_000_000, false).unwrap();
        let mut fails = Vec::new();
        let mut on_fail = |idx: u32, pid: i32, e: SpawnError| fails.push((idx, pid, e));
        let mut pids = Vec::new();
        for i in 0..40u32 {
            let setup: *const ExecSetup = if i == 3 { &stalled } else { &ok };
            pids.push(unsafe { pool.spawn(i, setup, &fds, None, true, &mut on_fail) }.unwrap());
        }
        pool.drain(&mut on_fail);
        assert!(pool.tainted, "a pool whose child timed out must never be unmapped");
        drop(pool);
        assert_eq!(fails.len(), 1, "{fails:?}");
        let (idx, pid, e) = fails[0];
        assert_eq!((idx, e.stage), (3, Stage::Timeout));
        for (i, p) in pids.into_iter().enumerate() {
            let (_, status) = sys::wait_pid(p).unwrap();
            if i == 3 {
                assert_eq!((p, status & 0x7f), (pid, sys::SIGKILL));
            } else {
                assert_eq!(status, 0);
            }
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_descriptor_passed_in_place_survives_execve_even_if_close_on_exec() {
        let null = NullFds::new();
        let [r, w] = sys::pipe2().unwrap();
        sys::set_nonblocking(r, false).unwrap();
        let high = sys::fcntl_arg(w, sys::F_DUPFD_CLOEXEC, 57).unwrap() as RawFd;
        sys::close_quiet(w);
        assert_eq!(sys::fcntl(high, sys::F_GETFD), Ok(sys::FD_CLOEXEC));
        let cmd = format!("echo inherited > /proc/self/fd/{high}");
        let setup = ExecSetup::new(&strings(&["/bin/sh", "-c", &cmd]), &[]).unwrap();
        let pid = setup.spawn(&[(null.0, 0), (null.0, 1), (null.0, 2), (high, high)], None, true).unwrap();
        sys::close_quiet(high);
        let (_, status) = sys::wait_pid(pid).unwrap();
        let out = sys::read_fd_all(r, 64).unwrap();
        sys::close_quiet(r);
        assert_eq!((status, out.as_slice()), (0, &b"inherited\n"[..]), "the descriptor was closed by execve");
    }

    #[test]
    fn rejects_nul_bytes() {
        assert!(ExecSetup::new(&strings(&["/bin/sh\0-x"]), &[]).is_err());
    }
}

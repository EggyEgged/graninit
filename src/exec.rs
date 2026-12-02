//! Spawning service processes.
//!
//! Two fast zero-COW spawn paths share the exact same pre-packed `ExecSetup`:
//! - **Synchronous (`spawn`)**: `clone(CLONE_VM | CLONE_CHILD_CLEARTID |
//!   SIGCHLD)` on a mapping of its own, waiting at most [`SPAWN_TIMEOUT_NS`]
//!   for the child to exec. Used for single spawns (`start`, respawns) and
//!   units with dependents.
//! - **Zero-COW Parallel Pool (`SpawnPool`)**: `clone(CLONE_VM |
//!   CLONE_CHILD_CLEARTID | SIGCHLD)` across a temporary pool of 16 8 KiB
//!   stacks (demand-paged and `munmap`ped as soon as boot finishes). PID 1
//!   returns in ~5 µs with zero page-table duplication and zero COW faults
//!   while all CPU cores run `execve()` simultaneously; the kernel atomically
//!   clears each slot's `ctid` and wakes `futex` on `mm_release`.
//!
//! Everything the child needs is prepared once at boot into contiguous flat
//! buffers (and units without custom `env` share a single `Rc<EnvBlock>`), so
//! spawning performs zero heap allocations.
//!
//! # `oom_score_adj`
//!
//! PID 1 runs at `oom_score_adj = -1000` (see `boot::protect_pid1`) and the
//! kernel copies that value across `clone()` and `execve()`, so every child
//! explicitly writes its own value ([`DEFAULT_OOM_SCORE_ADJ`] unless the unit
//! sets one) before `execve`. Otherwise no service could ever be OOM-killed.
//!
//! The kernel also propagates an `oom_score_adj` write to every process that
//! shares the writer's `mm` (`MMF_MULTIPROCESS`) except a `vfork` child and the
//! global init. No spawn uses `CLONE_VFORK` (its wait cannot time out), so
//! pool children all write the same default value, a unit with any other
//! value starts only once the pool has drained (no sibling left to leak into),
//! and both the pool and a single spawn restore PID 1's own value afterwards
//! (PID 1 of a PID namespace is not the global init and is not exempt).

use alloc::boxed::Box;
use alloc::rc::Rc;
use alloc::string::{String, ToString};
use alloc::vec::Vec;
use core::sync::atomic::{AtomicI32, AtomicU32, AtomicU8, AtomicUsize, Ordering};

use crate::heap::MmapBuf;
use crate::sys::{self, Errno, RawFd};

/// `oom_score_adj` of every process PID 1 starts unless its unit sets
/// `oom_score_adj`: the kernel's default, undoing PID 1's own -1000.
pub const DEFAULT_OOM_SCORE_ADJ: i32 = 0;

const OOM_SCORE_ADJ: &[u8] = b"/proc/self/oom_score_adj";
const OOM_SCORE_ADJ_C: &[u8] = b"/proc/self/oom_score_adj\0";

/// The calling process's `oom_score_adj`, or `None` if `/proc` is unavailable.
pub fn own_oom_score_adj() -> Option<i32> {
    let mut buf = [0u8; 16];
    let n = sys::read_into(OOM_SCORE_ADJ, &mut buf).ok()?;
    core::str::from_utf8(&buf[..n]).ok()?.trim().parse().ok()
}

/// The parent's own `oom_score_adj`, read and put back around a spawn when a
/// child's write reaches it (see the module docs), through one descriptor
/// kept open for good: opening the file each time would make PID 1's
/// descriptor table churn on every spawn.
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

/// Our own value, if a child's write can change it (else `None`, and there
/// is nothing to put back).
fn parent_oom_before_spawn() -> Option<i32> {
    if !oom_reaches_parent() {
        return None;
    }
    let fd = parent_oom_fd()?;
    let mut buf = [0u8; 16];
    sys::seek_to(fd, 0).ok()?;
    let n = sys::read(fd, &mut buf).ok()?;
    core::str::from_utf8(&buf[..n]).ok()?.trim().parse().ok()
}

/// Puts our value back after children that wrote `child` (no-op if equal:
/// then nothing changed).
fn restore_parent_oom(want: i32, child: i32) {
    if want == child {
        return;
    }
    if let Some(fd) = parent_oom_fd() {
        let mut tmp = [0u8; 20];
        let _ = sys::seek_to(fd, 0).and_then(|_| sys::write_all(fd, crate::fmt::int_bytes(&mut tmp, want as i64)));
    }
}

/// Sets the calling process's `oom_score_adj`. Does not allocate, so it is
/// also used by `CLONE_VM` children.
pub fn set_own_oom_score_adj(value: i32) -> sys::Res<()> {
    let mut tmp = [0u8; 20];
    let data = if value == 0 {
        b"0"
    } else {
        crate::fmt::int_bytes(&mut tmp, value as i64)
    };
    // SAFETY: `OOM_SCORE_ADJ_C` is a static NUL-terminated literal.
    let fd = unsafe { sys::openat_c(sys::AT_FDCWD, OOM_SCORE_ADJ_C.as_ptr(), sys::o::WRONLY | sys::o::CLOEXEC) }?;
    let res = sys::write_all(fd, data);
    sys::close_quiet(fd);
    res
}

/// Where a failed spawn failed, for error messages.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stage {
    Clone,
    SetGroups,
    SetGid,
    SetUid,
    Chdir,
    Cgroup,
    /// Mount namespace, capabilities or `no_new_privs` could not be set up.
    Sandbox,
    Exec,
    /// The child never reached `execve` within [`SPAWN_TIMEOUT_NS`] (stopped,
    /// or stuck on a hung filesystem): it was killed.
    Timeout,
    /// A problem on PID 1's side (descriptor bookkeeping), not a config error.
    Internal,
}

impl Stage {
    pub fn from_byte(b: u8) -> Stage {
        match b {
            1 => Stage::SetGroups,
            2 => Stage::SetGid,
            3 => Stage::SetUid,
            4 => Stage::Chdir,
            5 => Stage::Exec,
            6 => Stage::Cgroup,
            7 => Stage::Timeout,
            8 => Stage::Sandbox,
            _ => Stage::Internal,
        }
    }
    fn byte(self) -> u8 {
        match self {
            Stage::SetGroups => 1,
            Stage::SetGid => 2,
            Stage::SetUid => 3,
            Stage::Chdir => 4,
            Stage::Exec => 5,
            Stage::Cgroup => 6,
            Stage::Timeout => 7,
            Stage::Sandbox => 8,
            _ => 0,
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
        ((stage.byte() as u32) << 16) | ((errno.0 as u32) & 0xffff)
    }

    #[inline]
    pub fn unpack(code: u32) -> SpawnError {
        SpawnError { stage: Stage::from_byte((code >> 16) as u8), errno: Errno((code & 0xffff) as i32) }
    }
}

/// Pre-packed, immutable `envp` block shareable across all units that use the
/// default global environment without per-unit overrides.
#[derive(Debug)]
pub struct EnvBlock {
    /// Atomic bytes only so that a child may fill in `LISTEN_PID` (see
    /// [`EnvBlock::new_with_listen_pid`]) in memory it shares with its parent.
    #[allow(dead_code)]
    buf: Box<[AtomicU8]>,
    ptrs: Box<[*const u8]>,
    /// Where the digits of `LISTEN_PID` go, if the block has that variable.
    listen_pid_off: Option<usize>,
    /// The same for `WATCHDOG_PID`.
    watchdog_pid_off: Option<usize>,
}

/// Room for the digits of a pid and the NUL after them.
const LISTEN_PID_SPACE: usize = 12;

impl EnvBlock {
    pub fn new(envp: &[(String, String)]) -> Result<Rc<EnvBlock>, String> {
        Self::build(envp, false, false)
    }

    /// Like [`EnvBlock::new`], plus a `LISTEN_PID` that each child sets to its
    /// own pid just before `execve` (sd_listen_fds(3) refuses descriptors
    /// meant for another process). The pid is not known when the block is
    /// made and the child must not allocate, so the variable is a fixed-size
    /// area the child writes into.
    pub fn new_with_listen_pid(envp: &[(String, String)]) -> Result<Rc<EnvBlock>, String> {
        Self::build(envp, true, false)
    }

    /// [`EnvBlock::new_with_listen_pid`] for either or both of `LISTEN_PID`
    /// and `WATCHDOG_PID` (sd_watchdog_enabled(3) wants its own pid too).
    pub fn new_with_pids(envp: &[(String, String)], listen: bool, watchdog: bool) -> Result<Rc<EnvBlock>, String> {
        Self::build(envp, listen, watchdog)
    }

    fn build(envp: &[(String, String)], listen_pid: bool, watchdog_pid: bool) -> Result<Rc<EnvBlock>, String> {
        let mut total = 0usize;
        for (k, v) in envp {
            if k.contains('\0') || v.contains('\0') {
                return Err("env contains a NUL byte".to_string());
            }
            total += k.len() + 1 + v.len() + 1;
        }
        if listen_pid {
            total += 11 + LISTEN_PID_SPACE;
        }
        if watchdog_pid {
            total += 13 + LISTEN_PID_SPACE;
        }
        let n_vars = envp.len() + usize::from(listen_pid) + usize::from(watchdog_pid);
        let mut buf: Vec<u8> = Vec::with_capacity(total);
        let mut stack_offs = [0usize; 32];
        let mut heap_offs = if n_vars > stack_offs.len() { Vec::with_capacity(n_vars) } else { Vec::new() };
        let mut n_offs = 0usize;
        for (k, v) in envp {
            if let Some(slot) = stack_offs.get_mut(n_offs) {
                *slot = buf.len();
            } else {
                heap_offs.push(buf.len());
            }
            n_offs += 1;
            buf.extend_from_slice(k.as_bytes());
            buf.push(b'=');
            buf.extend_from_slice(v.as_bytes());
            buf.push(0);
        }
        let mut listen_pid_off = None;
        if listen_pid {
            if let Some(slot) = stack_offs.get_mut(n_offs) {
                *slot = buf.len();
            } else {
                heap_offs.push(buf.len());
            }
            n_offs += 1;
            buf.extend_from_slice(b"LISTEN_PID=");
            listen_pid_off = Some(buf.len());
            buf.extend_from_slice(&[b'0'; LISTEN_PID_SPACE - 1]);
            buf.push(0);
        }
        let mut watchdog_pid_off = None;
        if watchdog_pid {
            if let Some(slot) = stack_offs.get_mut(n_offs) {
                *slot = buf.len();
            } else {
                heap_offs.push(buf.len());
            }
            n_offs += 1;
            buf.extend_from_slice(b"WATCHDOG_PID=");
            watchdog_pid_off = Some(buf.len());
            buf.extend_from_slice(&[b'0'; LISTEN_PID_SPACE - 1]);
            buf.push(0);
        }
        let raw = Box::into_raw(buf.into_boxed_slice()) as *mut [AtomicU8];
        // SAFETY: `AtomicU8` is `#[repr(transparent)]` over `u8` with identical
        // size, alignment, and initialization invariants; `raw` was just
        // allocated by the global allocator via `Box<[u8]>`.
        let boxed: Box<[AtomicU8]> = unsafe { Box::from_raw(raw) };
        let base = boxed.as_ptr() as *const u8;
        let mut ptrs = Vec::with_capacity(n_offs + 1);
        let offs: &[usize] = if n_offs <= stack_offs.len() { &stack_offs[..n_offs] } else { &heap_offs };
        for &off in offs {
            ptrs.push(unsafe { base.add(off) });
        }
        ptrs.push(core::ptr::null());
        Ok(Rc::new(EnvBlock { buf: boxed, ptrs: ptrs.into_boxed_slice(), listen_pid_off, watchdog_pid_off }))
    }

    #[inline]
    fn needs_pid(&self) -> bool {
        self.listen_pid_off.is_some() || self.watchdog_pid_off.is_some()
    }

    /// Writes `pid` into the `LISTEN_PID` variable, if there is one. Called
    /// by the child; allocation-free.
    fn set_listen_pid(&self, pid: i32) {
        for off in [self.listen_pid_off, self.watchdog_pid_off].into_iter().flatten() {
            self.write_pid(off, pid);
        }
    }

    fn write_pid(&self, off: usize, pid: i32) {
        let mut digits = [0u8; 10];
        let mut n = 0;
        let mut v = pid.max(0) as u32;
        loop {
            digits[n] = b'0' + (v % 10) as u8;
            n += 1;
            v /= 10;
            if v == 0 {
                break;
            }
        }
        for i in 0..n {
            if let Some(cell) = self.buf.get(off + i) {
                cell.store(digits[n - 1 - i], Ordering::Relaxed);
            }
        }
        if let Some(cell) = self.buf.get(off + n) {
            cell.store(0, Ordering::Relaxed);
        }
    }

    /// The text of `LISTEN_PID`, for tests.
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

/// Everything fixed about a service process. Strings are packed NUL-terminated
/// into contiguous heap buffers and pointer arrays are built once, so `spawn`
/// never allocates.
#[derive(Debug)]
pub struct ExecSetup {
    /// Flat NUL-terminated argv bytes; `argvp` points into this buffer.
    argv_buf: Box<[u8]>,
    /// Length of `argv[0]` excluding NUL.
    prog_len: usize,
    argvp: Box<[*const u8]>,
    env: Rc<EnvBlock>,
    pub chdir: Option<Vec<u8>>,
    /// (uid, gid, supplementary groups)
    pub user: Option<(u32, u32, Vec<u32>)>,
    pub nice: Option<i32>,
    /// Written to `/proc/self/oom_score_adj` in the child before it drops
    /// privileges. Always written: the child would otherwise inherit -1000.
    pub oom_score_adj: i32,
    /// errno of the last child's failed `oom_score_adj` write, 0 if it
    /// succeeded. Stored by the child (which shares this memory) because it
    /// cannot log; read with [`ExecSetup::take_oom_error`].
    oom_error: AtomicU32,
    pub umask: Option<u32>,
    /// `(RLIMIT_*, limit)` pairs applied in the child before `execve`.
    pub rlimits: Vec<(usize, u64)>,
    /// NUL-terminated path to the unit's `cgroup.procs` file, joined before `setuid`.
    pub cgroup_procs: Option<Box<[u8]>>,
    /// What the process is restricted to (`sandbox` keys), if anything.
    pub sandbox: Option<Box<crate::sandbox::SandboxSetup>>,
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
    let mut stack_offs = [0usize; 16];
    let mut heap_offs = if items.len() > stack_offs.len() { Vec::with_capacity(items.len()) } else { Vec::new() };
    for (idx, s) in items.iter().enumerate() {
        if let Some(slot) = stack_offs.get_mut(idx) {
            *slot = buf.len();
        } else {
            heap_offs.push(buf.len());
        }
        buf.extend_from_slice(s.as_bytes());
        buf.push(0);
    }
    let prog_len = items.first().map_or(0, String::len);
    let boxed = buf.into_boxed_slice();
    let base = boxed.as_ptr();
    let mut ptrs = Vec::with_capacity(items.len() + 1);
    let offs: &[usize] = if items.len() <= stack_offs.len() { &stack_offs[..items.len()] } else { &heap_offs };
    for &off in offs {
        ptrs.push(unsafe { base.add(off) });
    }
    ptrs.push(core::ptr::null());
    Ok((boxed, ptrs.into_boxed_slice(), prog_len))
}

impl ExecSetup {
    pub fn new(argv: &[String], envp: &[(String, String)]) -> Result<ExecSetup, String> {
        let env = EnvBlock::new(envp)?;
        Self::with_env(argv, env)
    }

    pub fn with_env(argv: &[String], env: Rc<EnvBlock>) -> Result<ExecSetup, String> {
        let (argv_buf, argvp, prog_len) = pack_cstrings(argv, "exec")?;
        Ok(ExecSetup {
            argv_buf,
            prog_len,
            argvp,
            env,
            chdir: None,
            user: None,
            nice: None,
            oom_score_adj: DEFAULT_OOM_SCORE_ADJ,
            oom_error: AtomicU32::new(0),
            umask: None,
            rlimits: Vec::new(),
            cgroup_procs: None,
            sandbox: None,
        })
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

    /// Why the most recently spawned child could not set its
    /// `oom_score_adj`, if it could not. The service still runs (with
    /// whatever value it inherited); the caller decides how loudly to log.
    ///
    /// For a [`SpawnPool`] spawn this is only meaningful after
    /// [`SpawnPool::drain`].
    pub fn take_oom_error(&self) -> Option<Errno> {
        match self.oom_error.swap(0, Ordering::Acquire) {
            0 => None,
            e => Some(Errno(e as i32)),
        }
    }

    /// Whether the process gets a mount namespace of its own: it is not
    /// started in the boot pool.
    pub fn needs_private_mounts(&self) -> bool {
        self.sandbox.as_ref().map_or(false, |s| s.needs_mount_ns())
    }

    /// The program path without NUL.
    pub fn program_bytes(&self) -> &[u8] {
        self.argv_buf.get(..self.prog_len).unwrap_or(&[])
    }

    pub fn program(&self) -> &str {
        // Validated as UTF-8 at configuration time.
        unsafe { core::str::from_utf8_unchecked(self.program_bytes()) }
    }

    /// Starts the process: `CLONE_VM` on a stack of its own, then waits (at
    /// most [`SPAWN_TIMEOUT_NS`]) for the child to reach `execve`.
    ///
    /// Returns the pid, or the errno if the child failed before or during
    /// `execve` (in which case the child has already been reaped), or a
    /// [`Stage::Timeout`] error if it never got there (see
    /// [`ExecSetup::spawn_within`]).
    pub fn spawn(&self, fds: &[(RawFd, RawFd)], ctty: Option<RawFd>, new_session: bool) -> Result<i32, SpawnError> {
        self.spawn_within(fds, ctty, new_session, SPAWN_TIMEOUT_NS)
    }

    /// [`ExecSetup::spawn`] with an explicit deadline.
    ///
    /// The parent shares its memory with the child until the child execs,
    /// and used to wait for that without a limit (`CLONE_VFORK`): a child
    /// stopped after dropping privileges (its own user may SIGSTOP it) or
    /// stuck on a hung filesystem froze PID 1 for good. Now the wait ends
    /// after `timeout_ns`: the child is SIGKILLed and reported as failed.
    ///
    /// Everything the child touches (its stack, its arguments, the `ctid`
    /// word the kernel clears when it leaves our memory) lives in a mapping
    /// of its own. A child that timed out may sit in uninterruptible sleep
    /// for a long time and still use that memory, so its mapping is only
    /// unmapped once that very pid has been reaped ([`reaped`]); see
    /// [`quarantine`].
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
        slot.fill(self, fds, ctty, new_session);
        slot.ctid.store(1, Ordering::Release);
        // Without CLONE_VFORK the kernel copies the child's oom_score_adj
        // write to us too, unless we are the global init (see module docs).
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
        let released = wait_released(&slot.ctid, crate::time::now_ns().saturating_add(timeout_ns));
        let res = if !released {
            let _ = sys::kill(pid, sys::SIGKILL);
            quarantine(pid, base);
            Err(SpawnError { stage: Stage::Timeout, errno: Errno::TIMEDOUT })
        } else {
            let code = slot.err_code.load(Ordering::Acquire);
            if matches!(restore_oom, Some(want) if want != self.oom_score_adj) {
                wait_left_our_mm(pid);
            }
            // The child has left our memory (exec'd or exiting): drop its
            // physical pages and recycle the mapping for the next spawn.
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

/// One spawn's own mapping: a [`PoolSlot`] plus the child's stack.
/// Demand-paged, and its pages are dropped via `MADV_DONTNEED` as soon as
/// the child has exec'd so steady-state RSS stays 0 KiB without VMA churn.
const SPAWN_MAP: usize = 4 * 4096;

static REUSABLE_SPAWN_MAP: AtomicUsize = AtomicUsize::new(0);

/// Drops physical pages of a completed `SPAWN_MAP` and keeps the VMA for the
/// next synchronous spawn (falling back to `munmap` if another slot exists).
fn release_spawn_map(base: usize) {
    if sys::madvise(base, SPAWN_MAP, sys::MADV_DONTNEED).is_ok()
        && REUSABLE_SPAWN_MAP.compare_exchange(0, base, Ordering::AcqRel, Ordering::Relaxed).is_ok()
    {
        return;
    }
    let _ = sys::munmap(base, SPAWN_MAP);
}

/// Waits until the kernel clears `ctid` (the child exec'd or exited) or the
/// boot clock reaches `deadline`. Returns whether it was cleared.
pub(crate) fn wait_released(ctid: &AtomicU32, deadline: u64) -> bool {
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

/// Waits (briefly) until `pid` has stopped sharing our memory. The kernel
/// clears a child's ctid just *before* it switches the execing child to its
/// new mm: a write to our own `oom_score_adj` in between would still be
/// copied to the child, which would then run with PID 1's value.
fn wait_left_our_mm(pid: i32) {
    wait_left_our_mm_pid(sys::getpid(), pid);
}

fn wait_left_our_mm_pid(me: i32, pid: i32) {
    for attempt in 0..200 {
        match sys::same_vm(me, pid) {
            Ok(true) => {
                // `mm_release()` -> `tsk->mm = mm` in `exec_mmap()` takes
                // ~100 ns; spin briefly before paying a 20 us+ timer sleep.
                if attempt < 16 {
                    core::hint::spin_loop();
                } else {
                    sys::clock_nanosleep(sys::CLOCK_MONOTONIC, 20_000);
                }
            }
            Ok(false) => return,
            // Cannot tell (no kcmp): the switch takes microseconds.
            Err(_) => {
                sys::clock_nanosleep(sys::CLOCK_MONOTONIC, 2_000_000);
                return;
            }
        }
    }
}

/// Whether a `CLONE_VM` child's `oom_score_adj` write reaches us: always,
/// except for the global init (the kernel skips it). Cached.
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

/// Tests only. A child's `oom_score_adj` write reaches the whole parent
/// process for a moment (see the module docs). PID 1 is single-threaded; the
/// test runner is not, so every spawn and every test that looks at the
/// process's own value take turns. Re-entrant per thread: a test holding it
/// may spawn.
#[cfg(test)]
pub(crate) fn oom_guard() -> OomGuard {
    use std::cell::Cell;
    thread_local! { static HELD: Cell<u32> = const { Cell::new(0) }; }
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let depth = HELD.with(|h| h.get());
    let guard = if depth == 0 { Some(LOCK.lock().unwrap_or_else(|e| e.into_inner())) } else { None };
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

/// Children that timed out and have not been reaped yet, with the base of
/// the mapping each may still be using. A full table does not lose track
/// of anything dangerous: a mapping that finds no slot is simply never
/// unmapped (retired), so it can never be handed out again.
const QUARANTINE: usize = 8;
static QUARANTINE_PID: [AtomicI32; QUARANTINE] = [const { AtomicI32::new(0) }; QUARANTINE];
static QUARANTINE_BASE: [AtomicUsize; QUARANTINE] = [const { AtomicUsize::new(0) }; QUARANTINE];
static QUARANTINED: AtomicU32 = AtomicU32::new(0);

/// Keeps the mapping at `base` alive until `pid` is reaped.
fn quarantine(pid: i32, base: usize) {
    for k in 0..QUARANTINE {
        // -1 reserves the slot while its base is stored.
        if QUARANTINE_PID[k].compare_exchange(0, -1, Ordering::AcqRel, Ordering::Relaxed).is_ok() {
            QUARANTINE_BASE[k].store(base, Ordering::Release);
            QUARANTINE_PID[k].store(pid, Ordering::Release);
            QUARANTINED.fetch_add(1, Ordering::AcqRel);
            return;
        }
    }
}

/// To be called for every pid PID 1 reaps: frees the mapping of a child that
/// had timed out, now that it is gone. A few atomic loads when there is none.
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

/// The mapping a timed-out, unreaped child still holds, if `pid` is one.
pub fn quarantined(pid: i32) -> Option<usize> {
    (0..QUARANTINE).find(|&k| QUARANTINE_PID[k].load(Ordering::Acquire) == pid).map(|k| QUARANTINE_BASE[k].load(Ordering::Acquire))
}

// ------------------------------------------------ zero-COW parallel SpawnPool

const POOL_SLOTS: usize = 64;
const POOL_STACK: usize = 8192;
const POOL_SLOTS_PAGE: usize = 3 * 4096;
/// Descriptor pairs a child sets up: stdin, stdout, stderr, and up to
/// `config::MAX_SOCKETS` passed sockets (fds 3 and up).
pub const MAX_SPAWN_FDS: usize = 16;

struct PoolSlot {
    /// Boot clock at clone time, for the spawn timeout.
    started: u64,
    setup: *const ExecSetup,
    argv: *const *const u8,
    envp: *const *const u8,
    fds: [(RawFd, RawFd); MAX_SPAWN_FDS],
    /// Set to `1` before `clone_vm_async`; atomically cleared to `0` by Linux
    /// `mm_release` (+ `futex_wake`) when the child enters `execve` or exits.
    ctid: AtomicU32,
    err_code: AtomicU32,
    pid: i32,
    unit_idx: u32,
    ctty: Option<RawFd>,
    nfds: u8,
    /// Its child timed out and may still be using this slot and its stack:
    /// never to be used again.
    poisoned: bool,
    new_session: bool,
}

const _: () = assert!(POOL_SLOTS * core::mem::size_of::<PoolSlot>() <= POOL_SLOTS_PAGE);

impl PoolSlot {
    fn empty() -> Self {
        PoolSlot {
            started: 0,
            setup: core::ptr::null(),
            argv: core::ptr::null(),
            envp: core::ptr::null(),
            fds: [(0, 0); MAX_SPAWN_FDS],
            ctid: AtomicU32::new(0),
            err_code: AtomicU32::new(0),
            pid: 0,
            unit_idx: 0,
            ctty: None,
            nfds: 0,
            poisoned: false,
            new_session: true,
        }
    }

    fn fill(&mut self, setup: &ExecSetup, fds: &[(RawFd, RawFd)], ctty: Option<RawFd>, new_session: bool) {
        self.setup = setup;
        self.argv = setup.argvp.as_ptr();
        self.envp = setup.env.as_ptr();
        self.nfds = fds.len().min(MAX_SPAWN_FDS) as u8;
        for (k, &pair) in fds.iter().take(MAX_SPAWN_FDS).enumerate() {
            self.fds[k] = pair;
        }
        self.ctty = ctty;
        self.new_session = new_session;
        self.err_code.store(0, Ordering::Relaxed);
    }
}

/// Temporary pool of `CLONE_VM` child stacks + slot metadata in a single
/// `MmapBuf` for parallel multi-core boot.
///
/// Slots and stacks are demand-paged lazily (`inited` tracks the high-water
/// slot index) and the entire mapping is dropped (`munmap`ped) immediately after
/// `start_boot_set()` completes so it consumes zero steady-state RSS, unless
/// a child timed out: then the whole mapping is kept for good (a stuck child
/// may still use its slot and stack).
pub struct SpawnPool {
    /// Layout: `[0..POOL_SLOTS_PAGE)` holds `[PoolSlot; POOL_SLOTS]`, followed
    /// by `POOL_SLOTS` × `POOL_STACK`-byte child stacks (demand-paged).
    mem: MmapBuf,
    cursor: usize,
    inited: usize,
    /// The parent's own `oom_score_adj` when the pool was made. A pool
    /// child's write also lands on its parent unless that is the global init
    /// (see the module docs), so `drain` puts it back.
    parent_oom: Option<i32>,
    timeout_ns: u64,
    /// A child timed out: `mem` must never be unmapped.
    tainted: bool,
    /// Tests only: pool children write `oom_score_adj` too (see `oom_guard`).
    #[cfg(test)]
    _serial: OomGuard,
}

impl SpawnPool {
    pub fn new() -> sys::Res<Self> {
        Self::with_timeout(SPAWN_TIMEOUT_NS)
    }

    pub fn with_timeout(timeout_ns: u64) -> sys::Res<Self> {
        #[cfg(test)]
        let serial = oom_guard();
        let mem = MmapBuf::new(POOL_SLOTS_PAGE + POOL_SLOTS * POOL_STACK)?;
        Ok(SpawnPool {
            mem,
            cursor: 0,
            inited: 0,
            parent_oom: parent_oom_before_spawn(),
            timeout_ns,
            tainted: false,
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
            let pid = s.pid;
            let unit_idx = s.unit_idx;
            s.pid = 0;
            if err != 0 {
                let _ = sys::wait_pid(pid);
                on_fail(unit_idx, pid, SpawnError::unpack(err));
            }
        }
    }

    /// Waits (up to its deadline) for the child in slot `i` to leave our
    /// memory. A child that does not is killed and its slot poisoned.
    fn settle(&mut self, i: usize, on_fail: &mut dyn FnMut(u32, i32, SpawnError)) {
        let (busy, deadline) = {
            let s = self.slot(i);
            (s.pid != 0 && !s.poisoned, s.started.saturating_add(self.timeout_ns))
        };
        if busy && !wait_released(&self.slot(i).ctid, deadline) {
            let s = self.slot_mut(i);
            let (pid, unit_idx) = (s.pid, s.unit_idx);
            s.poisoned = true;
            self.tainted = true;
            let _ = sys::kill(pid, sys::SIGKILL);
            on_fail(unit_idx, pid, SpawnError { stage: Stage::Timeout, errno: Errno::TIMEDOUT });
        }
    }

    /// Acquires an idle slot (preferring already-faulted slots in `0..inited`,
    /// then lazily opening a fresh slot up to `POOL_SLOTS`, waiting via `futex`
    /// only if all `POOL_SLOTS` are concurrently inside `execve`).
    /// `None` if every slot is poisoned.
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
            let i = n;
            unsafe { (self.mem.as_mut_ptr() as *mut PoolSlot).add(i).write(PoolSlot::empty()) };
            self.inited = n + 1;
            self.cursor = i + 1;
            return Some(i);
        }
        // Every usable slot is mid-execve: wait for the oldest.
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
            // Pool children share one `mm`, and the kernel copies an
            // `oom_score_adj` write to every process sharing it: this child's
            // value would leak into its siblings, theirs into it. Let them
            // all exec first, then start this one on its own.
            self.drain(on_fail);
            return sref.spawn_within(fds, ctty, new_session, self.timeout_ns);
        }
        let Some(i) = self.acquire(on_fail) else {
            return sref.spawn_within(fds, ctty, new_session, self.timeout_ns);
        };
        let stack_top = self.mem.as_mut_ptr().add(POOL_SLOTS_PAGE + (i + 1) * POOL_STACK);
        let slot = self.slot_mut(i);
        slot.unit_idx = unit_idx;
        slot.fill(sref, fds, ctty, new_session);
        slot.started = crate::time::now_ns();
        slot.ctid.store(1, Ordering::Release);

        let slot_ptr = slot as *mut PoolSlot as *mut core::ffi::c_void;
        let ctid_ptr = slot.ctid.as_ptr();
        match sys::clone_vm_async(stack_top, pool_child_entry, slot_ptr, ctid_ptr) {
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

    /// Waits for every in-flight child to finish `mm_release` (enter `execve`
    /// or exit), at most until its spawn deadline, and reports any failed
    /// spawns via `on_fail`.
    pub fn drain(&mut self, on_fail: &mut dyn FnMut(u32, i32, SpawnError)) {
        let restore_want = self.parent_oom.filter(|&w| w != DEFAULT_OOM_SCORE_ADJ);
        let me = if restore_want.is_some() { sys::getpid() } else { 0 };
        for i in 0..self.inited {
            self.settle(i, on_fail);
            let s = self.slot(i);
            if restore_want.is_some() && s.pid != 0 && !s.poisoned {
                wait_left_our_mm_pid(me, s.pid);
            }
            self.finish_slot(i, on_fail);
        }
        // Every child that is not stuck has left the shared `mm`, so this
        // write reaches only us.
        if let Some(want) = restore_want {
            // Pool children all write the default (others never go in).
            restore_parent_oom(want, DEFAULT_OOM_SCORE_ADJ);
        }
    }
}

impl Drop for SpawnPool {
    fn drop(&mut self) {

        if self.tainted {
            // A child that timed out may still write to its slot (the kernel
            // clears its ctid when it finally exits) and its stack: never let
            // this memory be mapped for anything else.
            core::mem::forget(core::mem::replace(&mut self.mem, MmapBuf::empty()));
        }
    }
}

#[inline(never)]
unsafe extern "C" fn pool_child_entry(ctx: *mut core::ffi::c_void) -> ! {
    let slot = &*(ctx as *const PoolSlot);
    let nfds = (slot.nfds as usize).min(MAX_SPAWN_FDS);
    let c = Child {
        setup: &*slot.setup,
        argv: slot.argv,
        envp: slot.envp,
        fds: &slot.fds[..nfds],
        ctty: slot.ctty,
        new_session: slot.new_session,
    };
    if let Err((stage, errno)) = child_exec(&c) {
        slot.err_code.store(SpawnError::pack(stage, errno), Ordering::Release);
    }
    sys::exit_group(127);
}

/// Runs in the child, sharing the parent's address space on a dedicated
/// stack. Must never allocate, return, or mutate parent state other than its
/// own slot and `oom_error`.
struct Child<'a> {
    setup: &'a ExecSetup,
    argv: *const *const u8,
    envp: *const *const u8,
    fds: &'a [(RawFd, RawFd)],
    ctty: Option<RawFd>,
    new_session: bool,
}

fn child_exec(c: &Child) -> Result<(), (Stage, Errno)> {
    let at = |stage: Stage| move |err: Errno| (stage, err);
    // PID 1 blocks its signals; a service starts with an empty mask.
    sys::sigprocmask(sys::SIG_SETMASK, 0).map_err(at(Stage::Internal))?;
    if c.new_session {
        // EPERM only if we are already a session leader, which is fine.
        let _ = sys::setsid();
    }
    // A descriptor that is the *target* of another pair would be overwritten
    // before it is copied (a socket that happens to be fd 4 when fd 4 is the
    // target of the previous one): such sources are first moved out of the
    // way, above anything a target can be. Only this child's table changes.
    let mut pairs = [(0 as RawFd, 0 as RawFd); MAX_SPAWN_FDS];
    let n = c.fds.len().min(MAX_SPAWN_FDS);
    pairs[..n].copy_from_slice(&c.fds[..n]);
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
            // Already in place, but it must also survive execve: PID 1's own
            // descriptor may be close-on-exec (dup3 refuses src == dst).
            let _ = sys::fcntl_arg(dst, sys::F_SETFD, 0);
        } else {
            let _ = sys::dup3(src, dst);
        }
    }
    if let Some(tty) = c.ctty {
        let _ = sys::ioctl_us(tty, sys::TIOCSCTTY, 1);
    }
    // Below this point nothing can fail because of PID 1's own state.
    if let Some(procs) = c.setup.cgroup_procs.as_deref() {
        crate::cgroups::join_self(procs.as_ptr()).map_err(at(Stage::Cgroup))?;
    }
    // Before dropping privileges: lowering the score needs CAP_SYS_RESOURCE,
    // and only a privileged write also raises `oom_score_adj_min`, the floor an
    // unprivileged service may later lower itself to (inherited as -1000 from
    // PID 1 otherwise). A failure is not fatal; the parent logs it.
    let oom = match set_own_oom_score_adj(c.setup.oom_score_adj) {
        Ok(()) => 0,
        Err(e) => e.0 as u32,
    };
    c.setup.oom_error.store(oom, Ordering::Release);
    if let Some(mask) = c.setup.umask {
        sys::umask(mask);
    }
    for &(res, lim) in &c.setup.rlimits {
        let _ = sys::setrlimit(res, lim, lim);
    }
    // The sandbox, while the child is still root: mounts first (they need
    // CAP_SYS_ADMIN), the bounding set, then the user switch with the
    // capabilities that must survive it.
    if let Some(sb) = c.setup.sandbox.as_deref() {
        sb.mounts().map_err(at(Stage::Sandbox))?;
        sb.caps_before_user_switch(c.setup.user.is_some()).map_err(at(Stage::Sandbox))?;
    }
    // After the mounts: a directory entered before them stays on the mount
    // it was on, below the read-only bind mounts laid over its path, and a
    // relative path from it would write straight through them. Still before
    // the user switch, as root.
    if let Some(dir) = &c.setup.chdir {
        sys::chdir(dir).map_err(at(Stage::Chdir))?;
    }
    if let Some((uid, gid, groups)) = &c.setup.user {
        sys::setgroups(groups).map_err(at(Stage::SetGroups))?;
        sys::setgid(*gid).map_err(at(Stage::SetGid))?;
        sys::setuid(*uid).map_err(at(Stage::SetUid))?;
    }
    if let Some(sb) = c.setup.sandbox.as_deref() {
        sb.caps_after_user_switch(c.setup.user.is_some()).map_err(at(Stage::Sandbox))?;
    }
    if let Some(nice) = c.setup.nice {
        let _ = sys::setpriority(nice);
    }
    if c.setup.env.needs_pid() {
        c.setup.env.set_listen_pid(sys::getpid());
    }
    if let Some(sb) = c.setup.sandbox.as_deref() {
        sb.finish().map_err(at(Stage::Sandbox))?;
    }
    // SAFETY: argv[0] is a NUL-terminated path and both arrays are
    // NUL-terminated vectors of NUL-terminated strings.
    unsafe { sys::execve(c.argv, c.envp) }.map_err(at(Stage::Exec))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    fn strings(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    /// `oom_score_adj` is per process and pool children write through to
    /// their parent (the test process), so tests that use the pool or check
    /// values take turns.
    fn oom_lock() -> OomGuard {
        oom_guard()
    }

    /// Runs `setup` (a shell printing its own `oom_score_adj`) synchronously
    /// and returns what it printed and whether it reported a failed write.
    fn child_oom(setup: &ExecSetup) -> (i32, Option<Errno>) {
        let null = sys::open(b"/dev/null", sys::o::RDWR, 0).unwrap();
        let [r, w] = sys::pipe2().unwrap();
        let pid = setup.spawn(&[(null, 0), (w, 1), (null, 2)], None, true).unwrap();
        let err = setup.take_oom_error();
        sys::close_quiet(w);
        let (_, status) = sys::wait_pid(pid).unwrap();
        assert_eq!(status, 0);
        let out = sys::read_fd_all(r, 64).unwrap();
        sys::close_quiet(r);
        sys::close_quiet(null);
        (String::from_utf8(out).unwrap().trim().parse().unwrap(), err)
    }

    fn print_oom() -> Vec<String> {
        strings(&["/bin/sh", "-c", "cat /proc/self/oom_score_adj"])
    }

    /// What a child asked for `want` must end up with: `want`, unless the
    /// write was refused (an unprivileged lowering below the inherited floor),
    /// which must then have been reported and left the inherited value.
    fn assert_oom(got: (i32, Option<Errno>), want: i32, inherited: i32) {
        match got {
            (v, None) => assert_eq!(v, want, "child did not get oom_score_adj {want}"),
            (v, Some(e)) => {
                assert!(want < inherited, "raising oom_score_adj never needs privileges, yet it failed: {e}");
                assert_eq!(v, inherited);
            }
        }
    }

    /// Runs `setup` with `fds` and returns the pid and what it printed.
    fn run_capture(setup: &ExecSetup, extra: &[(RawFd, RawFd)]) -> (i32, String) {
        let null = sys::open(b"/dev/null", sys::o::RDWR, 0).unwrap();
        let [r, w] = sys::pipe2().unwrap();
        let mut fds = vec![(null, 0), (w, 1), (null, 2)];
        fds.extend_from_slice(extra);
        let pid = setup.spawn(&fds, None, true).unwrap();
        sys::close_quiet(w);
        let (_, status) = sys::wait_pid(pid).unwrap();
        assert_eq!(status, 0);
        let out = sys::read_fd_all(r, 4096).unwrap();
        sys::close_quiet(r);
        sys::close_quiet(null);
        (pid, String::from_utf8(out).unwrap())
    }

    #[test]
    fn a_source_that_is_another_pairs_target_is_not_overwritten() {
        // Pair 1 puts A on fd x; pair 2 wants the *parent's* fd x (holding B)
        // on fd y. Done naively, y would get A.
        let pipe_with = |text: &[u8]| {
            let [r, w] = sys::pipe2().unwrap();
            sys::write_all(w, text).unwrap();
            sys::close_quiet(w);
            r
        };
        let a = pipe_with(b"AAA");
        let b = pipe_with(b"BBB");
        let x = sys::fcntl_arg(b, sys::F_DUPFD_CLOEXEC, 10).unwrap() as RawFd;
        let y_probe = sys::fcntl_arg(b, sys::F_DUPFD_CLOEXEC, x as usize + 1).unwrap() as RawFd;
        sys::close_quiet(y_probe);
        let y = y_probe;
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
        // A block without the variable never has one.
        let plain = ExecSetup::new(&strings(&["/bin/sh", "-c", "echo [$LISTEN_PID]"]), &[]).unwrap();
        assert_eq!(run_capture(&plain, &[]).1.trim(), "[]");
    }

    #[test]
    fn children_do_not_inherit_pid1_oom_score_adj() {
        let _g = oom_lock();
        let parent = own_oom_score_adj().expect("/proc/self/oom_score_adj");
        // This is the bug being guarded against when the test runs under a
        // graninit PID 1: the test process itself inherited -1000.
        let default = ExecSetup::new(&print_oom(), &[]).unwrap();
        assert_eq!(default.oom_score_adj, DEFAULT_OOM_SCORE_ADJ);
        assert_oom(child_oom(&default), DEFAULT_OOM_SCORE_ADJ, parent);

        // A per-unit value; raising never needs privileges.
        let mut custom = ExecSetup::new(&print_oom(), &[]).unwrap();
        custom.oom_score_adj = 500;
        assert_eq!(child_oom(&custom), (500, None));
        // The parent is untouched by a vfork child's write.
        assert_eq!(own_oom_score_adj(), Some(parent));
    }

    #[test]
    fn oom_score_adj_failures_are_reported_not_fatal() {
        let _g = oom_lock();
        let parent = own_oom_score_adj().unwrap();
        // Lowering below the floor needs CAP_SYS_RESOURCE. Whether or not we
        // have it, the service must start; without it the error comes back.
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
        // Taken once.
        assert_eq!(setup.take_oom_error(), None);
    }

    #[test]
    fn pool_children_reset_oom_score_adj_without_touching_the_parent() {
        let _g = oom_lock();
        let parent = own_oom_score_adj().unwrap();
        let dir = std::env::temp_dir().join(format!("graninit-oom-pool-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let null = sys::open(b"/dev/null", sys::o::RDWR, 0).unwrap();
        let fds = [(null, 0), (null, 1), (null, 2)];

        // Unit 5 asks for its own value: it must neither leak into its pool
        // siblings nor be overwritten by them.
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
        let mut pool = SpawnPool::new().unwrap();
        let mut fails = Vec::new();
        let mut on_fail = |idx: u32, _pid: i32, e: SpawnError| fails.push((idx, e));
        let mut pids = Vec::new();
        for (i, s) in setups.iter().enumerate() {
            pids.push(unsafe { pool.spawn(i as u32, s, &fds, None, true, &mut on_fail) }.unwrap());
        }
        pool.drain(&mut on_fail);
        assert!(fails.is_empty(), "{fails:?}");
        // A pool child's write lands on its parent unless that is the global
        // init; drain must have put the parent's own value back.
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
        sys::close_quiet(null);
    }

    /// After boot the pool is gone, but it has marked the parent's `mm` as
    /// shared (`MMF_MULTIPROCESS`, which is never cleared). Every later start
    /// (respawns, `graninit start`, timers) is a vfork child, which the kernel
    /// exempts from `oom_score_adj` propagation: however often a unit with its
    /// own value is respawned, the parent keeps its own.
    #[test]
    fn post_boot_respawns_never_change_the_parents_oom_score_adj() {
        let _g = oom_lock();
        let parent = own_oom_score_adj().unwrap();
        let null = sys::open(b"/dev/null", sys::o::RDWR, 0).unwrap();
        let fds = [(null, 0), (null, 1), (null, 2)];
        // "Boot": one pool round, so the mm is now flagged as shared.
        let boot = ExecSetup::new(&strings(&["/bin/true"]), &[]).unwrap();
        let mut pool = SpawnPool::new().unwrap();
        let mut on_fail = |_: u32, _: i32, e: SpawnError| panic!("{e:?}");
        let pid = unsafe { pool.spawn(0, &boot, &fds, None, true, &mut on_fail) }.unwrap();
        pool.drain(&mut on_fail);
        drop(pool);
        sys::wait_pid(pid).unwrap();
        assert_eq!(own_oom_score_adj(), Some(parent));

        // "Runtime": a crash-looping service with its own value, and one
        // with the default, each respawned a few times.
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
        sys::close_quiet(null);
    }

    #[test]
    fn spawns_and_reports_exec_failures() {
        let null = sys::open(b"/dev/null", sys::o::RDWR, 0).unwrap();
        let fds = [(null, 0), (null, 1), (null, 2)];
        let env = [("GRANINIT_TEST".to_string(), "1".to_string())];

        let ok = ExecSetup::new(&strings(&["/bin/true"]), &env).unwrap();
        let pid = ok.spawn(&fds, None, true).unwrap();
        let (p, status) = sys::wait_pid(pid).unwrap();
        assert_eq!(p, pid);
        assert_eq!(status, 0);

        let missing = ExecSetup::new(&strings(&["/nonexistent/binary"]), &env).unwrap();
        let err = missing.spawn(&fds, None, true).unwrap_err();
        assert_eq!((err.stage, err.errno), (Stage::Exec, Errno::NOENT));

        let mut bad_dir = ExecSetup::new(&strings(&["/bin/true"]), &env).unwrap();
        bad_dir.set_chdir(Some("/nonexistent/dir")).unwrap();
        let err = bad_dir.spawn(&fds, None, true).unwrap_err();
        assert_eq!((err.stage, err.errno), (Stage::Chdir, Errno::NOENT));

        // A directory is not executable.
        let dir = ExecSetup::new(&strings(&["/tmp"]), &env).unwrap();
        let err = dir.spawn(&fds, None, true).unwrap_err();
        assert_eq!(err.stage, Stage::Exec);
    }

    #[test]
    fn spawn_pool_runs_parallel_and_reports_errors() {
        let _g = oom_lock();
        let null = sys::open(b"/dev/null", sys::o::RDWR, 0).unwrap();
        let fds = [(null, 0), (null, 1), (null, 2)];
        let ok = ExecSetup::new(&strings(&["/bin/true"]), &[]).unwrap();
        let missing = ExecSetup::new(&strings(&["/nonexistent/binary"]), &[]).unwrap();

        let mut pool = SpawnPool::new().unwrap();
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
            let (_, st) = sys::wait_pid(pid).unwrap();
            assert_eq!(st, 0);
        }
        fails.sort_by_key(|&(i, _)| i);
        assert_eq!(fails.len(), 2);
        assert_eq!(fails[0], (7, SpawnError { stage: Stage::Exec, errno: Errno::NOENT }));
        assert_eq!(fails[1], (40, SpawnError { stage: Stage::Exec, errno: Errno::NOENT }));
    }

    extern "C" {
        fn mkfifo(path: *const core::ffi::c_char, mode: u32) -> i32;
    }

    /// A FIFO nobody reads: opening it for writing blocks (interruptibly)
    /// until a reader comes, so a child told to join it as its "cgroup"
    /// stalls before execve, like one SIGSTOPped or stuck on a hung mount.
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

    /// Whether `addr` lies in one of this process's mappings.
    fn mapped(addr: usize) -> bool {
        std::fs::read_to_string("/proc/self/maps").unwrap().lines().any(|l| {
            let (a, b) = l.split_once(' ').unwrap().0.split_once('-').unwrap();
            (usize::from_str_radix(a, 16).unwrap()..usize::from_str_radix(b, 16).unwrap()).contains(&addr)
        })
    }

    #[test]
    fn a_child_that_never_execs_times_out_and_keeps_its_memory_until_reaped() {
        let _g = oom_lock();
        let (dir, fifo) = stall_fifo("spawn");
        let null = sys::open(b"/dev/null", sys::o::RDWR, 0).unwrap();
        let fds = [(null, 0), (null, 1), (null, 2)];
        let mut stalled = ExecSetup::new(&strings(&["/bin/true"]), &[]).unwrap();
        stalled.cgroup_procs = Some(fifo);
        let t0 = std::time::Instant::now();
        let err = stalled.spawn_within(&fds, None, true, 300_000_000).unwrap_err();
        let took = t0.elapsed();
        assert_eq!((err.stage, err.errno), (Stage::Timeout, Errno::TIMEDOUT));
        assert!(took >= std::time::Duration::from_millis(250) && took < std::time::Duration::from_secs(3), "took {took:?}");

        // Which pid? The only quarantined child of ours that is not reaped.
        let pid = (0..QUARANTINE).map(|k| QUARANTINE_PID[k].load(Ordering::Acquire)).find(|&p| p > 0 && sys::kill(p, 0).is_ok()).expect("timed-out child not quarantined");
        let base = quarantined(pid).unwrap();
        assert!(mapped(base), "the stuck child's memory was unmapped before it was reaped");
        // Other spawns meanwhile get memory of their own, never that one.
        let ok = ExecSetup::new(&strings(&["/bin/true"]), &[]).unwrap();
        for _ in 0..5 {
            let p = ok.spawn(&fds, None, true).unwrap();
            assert_eq!(sys::wait_pid(p).unwrap().1, 0);
            assert!(mapped(base), "a later spawn released the quarantined memory");
        }
        assert_eq!(quarantined(pid), Some(base));
        // It was SIGKILLed; once reaped its memory goes.
        let (_, status) = sys::wait_pid(pid).unwrap();
        assert_eq!(status & 0x7f, sys::SIGKILL, "status {status:#x}");
        reaped(pid);
        assert_eq!(quarantined(pid), None);
        assert!(!mapped(base), "quarantined memory leaked after the child was reaped");
        sys::close_quiet(null);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_stuck_pool_child_times_out_without_holding_up_the_rest() {
        let _g = oom_lock();
        let (dir, fifo) = stall_fifo("pool");
        let null = sys::open(b"/dev/null", sys::o::RDWR, 0).unwrap();
        let fds = [(null, 0), (null, 1), (null, 2)];
        let ok = ExecSetup::new(&strings(&["/bin/true"]), &[]).unwrap();
        let mut stalled = ExecSetup::new(&strings(&["/bin/true"]), &[]).unwrap();
        stalled.cgroup_procs = Some(fifo);
        let mut pool = SpawnPool::with_timeout(300_000_000).unwrap();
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
        sys::close_quiet(null);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_descriptor_passed_in_place_survives_execve_even_if_close_on_exec() {
        // `output = "inherit"` hands PID 1's own fd 1 to the service as fd 1:
        // (1, 1). dup3 refuses src == dst, which left a close-on-exec fd 1
        // closed in the service. Same thing here with a high, private number.
        let null = sys::open(b"/dev/null", sys::o::RDWR, 0).unwrap();
        let [r, w] = sys::pipe2().unwrap();
        sys::set_nonblocking(r, false).unwrap();
        let high = sys::fcntl_arg(w, sys::F_DUPFD_CLOEXEC, 57).unwrap() as RawFd;
        sys::close_quiet(w);
        assert_eq!(sys::fcntl(high, sys::F_GETFD), Ok(sys::FD_CLOEXEC));
        let cmd = format!("echo inherited > /proc/self/fd/{high}");
        let setup = ExecSetup::new(&strings(&["/bin/sh", "-c", &cmd]), &[]).unwrap();
        let pid = setup.spawn(&[(null, 0), (null, 1), (null, 2), (high, high)], None, true).unwrap();
        sys::close_quiet(high);
        let (_, status) = sys::wait_pid(pid).unwrap();
        let out = sys::read_fd_all(r, 64).unwrap();
        sys::close_quiet(r);
        sys::close_quiet(null);
        assert_eq!((status, out.as_slice()), (0, &b"inherited\n"[..]), "the descriptor was closed by execve");
    }

    #[test]
    fn rejects_nul_bytes() {
        assert!(ExecSetup::new(&strings(&["/bin/sh\0-x"]), &[]).is_err());
    }
}

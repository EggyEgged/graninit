//! Spawning service processes.
//!
//! Two fast zero-COW spawn paths share the exact same pre-packed `ExecSetup`:
//! - **Synchronous (`spawn`)**: `clone(CLONE_VM | CLONE_VFORK | SIGCHLD)` on a
//!   dedicated 8 KiB stack. Used for single spawns (`start`, respawns) and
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
//! global init. `SpawnPool` children share PID 1's `mm` without `CLONE_VFORK`,
//! so they all write the same default value, units with any other value are
//! spawned synchronously, and the pool restores PID 1's own value when it
//! drains (PID 1 of a PID namespace is not the global init and is not exempt).

use alloc::boxed::Box;
use alloc::rc::Rc;
use alloc::string::{String, ToString};
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU32, Ordering};

use crate::heap::MmapBuf;
use crate::sys::{self, Errno, RawFd};

/// `oom_score_adj` of every process PID 1 starts unless its unit sets
/// `oom_score_adj`: the kernel's default, undoing PID 1's own -1000.
pub const DEFAULT_OOM_SCORE_ADJ: i32 = 0;

const OOM_SCORE_ADJ: &[u8] = b"/proc/self/oom_score_adj";

/// The calling process's `oom_score_adj`, or `None` if `/proc` is unavailable.
pub fn own_oom_score_adj() -> Option<i32> {
    let mut buf = [0u8; 16];
    let n = sys::read_into(OOM_SCORE_ADJ, &mut buf).ok()?;
    core::str::from_utf8(&buf[..n]).ok()?.trim().parse().ok()
}

/// Sets the calling process's `oom_score_adj`. Does not allocate, so it is
/// also used by `CLONE_VM` children.
pub fn set_own_oom_score_adj(value: i32) -> sys::Res<()> {
    let mut tmp = [0u8; 20];
    sys::write_attr(OOM_SCORE_ADJ, crate::fmt::int_bytes(&mut tmp, value as i64))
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
    Exec,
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
    #[allow(dead_code)]
    buf: Box<[u8]>,
    ptrs: Box<[*const u8]>,
}

impl EnvBlock {
    pub fn new(envp: &[(String, String)]) -> Result<Rc<EnvBlock>, String> {
        let mut total = 0usize;
        for (k, v) in envp {
            if k.contains('\0') || v.contains('\0') {
                return Err("env contains a NUL byte".to_string());
            }
            total += k.len() + 1 + v.len() + 1;
        }
        let mut buf = Vec::with_capacity(total);
        let mut offsets = Vec::with_capacity(envp.len());
        for (k, v) in envp {
            offsets.push(buf.len());
            buf.extend_from_slice(k.as_bytes());
            buf.push(b'=');
            buf.extend_from_slice(v.as_bytes());
            buf.push(0);
        }
        let boxed = buf.into_boxed_slice();
        let base = boxed.as_ptr();
        let mut ptrs = Vec::with_capacity(envp.len() + 1);
        for off in offsets {
            ptrs.push(unsafe { base.add(off) });
        }
        ptrs.push(core::ptr::null());
        Ok(Rc::new(EnvBlock { buf: boxed, ptrs: ptrs.into_boxed_slice() }))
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
    let mut offsets = Vec::with_capacity(items.len());
    for s in items {
        offsets.push(buf.len());
        buf.extend_from_slice(s.as_bytes());
        buf.push(0);
    }
    let prog_len = items.first().map_or(0, String::len);
    let boxed = buf.into_boxed_slice();
    let base = boxed.as_ptr();
    let mut ptrs = Vec::with_capacity(items.len() + 1);
    for off in offsets {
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

    /// The program path without NUL.
    pub fn program_bytes(&self) -> &[u8] {
        &self.argv_buf[..self.prog_len]
    }

    pub fn program(&self) -> &str {
        // Validated as UTF-8 at configuration time.
        unsafe { core::str::from_utf8_unchecked(self.program_bytes()) }
    }

    /// Starts the process synchronously via `CLONE_VM | CLONE_VFORK | SIGCHLD`.
    ///
    /// Returns the pid, or the errno if the child failed before or during
    /// `execve` (in which case the child has already been reaped).
    pub fn spawn(&self, fds: &[(RawFd, RawFd)], ctty: Option<RawFd>, new_session: bool) -> Result<i32, SpawnError> {
        #[repr(align(16))]
        #[allow(dead_code)]
        struct ChildStack([u8; 8192]);
        let mut stack = core::mem::MaybeUninit::<ChildStack>::uninit();
        let stack_top = unsafe { (stack.as_mut_ptr() as *mut u8).add(core::mem::size_of::<ChildStack>()) };

        let mut err_code: u32 = 0;
        let ctx = Child {
            setup: self,
            argv: self.argvp.as_ptr(),
            envp: self.env.as_ptr(),
            fds,
            ctty,
            new_session,
            err_out: &mut err_code as *mut u32,
        };
        let pid = match unsafe { sys::clone_vfork(stack_top, child_entry, &ctx as *const Child as *mut core::ffi::c_void) } {
            Ok(pid) => pid,
            Err(errno) => return Err(SpawnError { stage: Stage::Clone, errno }),
        };

        let code = unsafe { core::ptr::read_volatile(&err_code) };
        if code != 0 {
            let _ = sys::wait_pid(pid);
            return Err(SpawnError::unpack(code));
        }
        Ok(pid)
    }
}

// ------------------------------------------------ zero-COW parallel SpawnPool

const POOL_SLOTS: usize = 32;
const POOL_STACK: usize = 8192;
const POOL_SLOTS_PAGE: usize = 4096;

struct PoolSlot {
    /// Set to `1` before `clone_vm_async`; atomically cleared to `0` by Linux
    /// `mm_release` (+ `futex_wake`) when the child enters `execve` or exits.
    ctid: AtomicU32,
    err_code: AtomicU32,
    pid: i32,
    unit_idx: u32,
    setup: *const ExecSetup,
    argv: *const *const u8,
    envp: *const *const u8,
    fds: [(RawFd, RawFd); 5],
    nfds: u8,
    ctty: Option<RawFd>,
    new_session: bool,
}

const _: () = assert!(POOL_SLOTS * core::mem::size_of::<PoolSlot>() <= POOL_SLOTS_PAGE);

impl PoolSlot {
    fn empty() -> Self {
        PoolSlot {
            ctid: AtomicU32::new(0),
            err_code: AtomicU32::new(0),
            pid: 0,
            unit_idx: 0,
            setup: core::ptr::null(),
            argv: core::ptr::null(),
            envp: core::ptr::null(),
            fds: [(0, 0); 5],
            nfds: 0,
            ctty: None,
            new_session: true,
        }
    }
}

/// Temporary pool of 32 `CLONE_VM` child stacks + slot metadata in a single
/// `MmapBuf` for parallel multi-core boot.
///
/// Uses zero heap allocations and is dropped (`munmap`ped) immediately after
/// `start_boot_set()` completes so it consumes zero steady-state RSS.
pub struct SpawnPool {
    /// Layout: `[0..4096)` holds `[PoolSlot; POOL_SLOTS]`, followed by
    /// `POOL_SLOTS` × `POOL_STACK`-byte child stacks (demand-paged).
    mem: MmapBuf,
    cursor: usize,
    /// The parent's own `oom_score_adj` when the pool was made. A pool
    /// child's write also lands on its parent unless that is the global init
    /// (see the module docs), so `drain` puts it back.
    parent_oom: Option<i32>,
}

impl SpawnPool {
    pub fn new() -> sys::Res<Self> {
        let mut mem = MmapBuf::new(POOL_SLOTS_PAGE + POOL_SLOTS * POOL_STACK)?;
        let base = mem.as_mut_ptr() as *mut PoolSlot;
        for i in 0..POOL_SLOTS {
            unsafe { base.add(i).write(PoolSlot::empty()) };
        }
        Ok(SpawnPool { mem, cursor: 0, parent_oom: own_oom_score_adj() })
    }

    #[inline]
    fn slot(&self, i: usize) -> &PoolSlot {
        unsafe { &*(self.mem.as_ptr() as *const PoolSlot).add(i) }
    }

    #[inline]
    fn slot_mut(&mut self, i: usize) -> &mut PoolSlot {
        unsafe { &mut *(self.mem.as_mut_ptr() as *mut PoolSlot).add(i) }
    }

    fn finish_slot(&mut self, i: usize, on_fail: &mut impl FnMut(u32, i32, SpawnError)) {
        let s = self.slot_mut(i);
        if s.pid != 0 {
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

    /// Acquires an idle slot (waiting via `futex` only if all 32 slots are
    /// concurrently inside `execve`), recycling any completed slot's error.
    fn acquire(&mut self, on_fail: &mut impl FnMut(u32, i32, SpawnError)) -> usize {
        for off in 0..POOL_SLOTS {
            let i = (self.cursor + off) % POOL_SLOTS;
            if self.slot(i).ctid.load(Ordering::Acquire) == 0 {
                self.finish_slot(i, on_fail);
                self.cursor = (i + 1) % POOL_SLOTS;
                return i;
            }
        }
        // All 32 slots are currently mid-execve; sleep on the oldest slot until
        // the kernel clears its ctid on mm_release.
        let i = self.cursor;
        while self.slot(i).ctid.load(Ordering::Acquire) != 0 {
            sys::futex_wait(self.slot(i).ctid.as_ptr(), 1);
        }
        self.finish_slot(i, on_fail);
        self.cursor = (i + 1) % POOL_SLOTS;
        i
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
        on_fail: &mut impl FnMut(u32, i32, SpawnError),
    ) -> Result<i32, SpawnError> {
        let sref = &*setup;
        if sref.oom_score_adj != DEFAULT_OOM_SCORE_ADJ {
            // Pool children share one `mm`, and the kernel copies an
            // `oom_score_adj` write to every process sharing it: this child's
            // value would leak into its siblings. A vfork child is exempt from
            // that both ways, so it is spawned synchronously instead.
            return sref.spawn(fds, ctty, new_session);
        }
        let i = self.acquire(on_fail);
        let stack_top = self.mem.as_mut_ptr().add(POOL_SLOTS_PAGE + (i + 1) * POOL_STACK);
        let slot = self.slot_mut(i);
        slot.unit_idx = unit_idx;
        slot.setup = setup;
        slot.argv = sref.argvp.as_ptr();
        slot.envp = sref.env.as_ptr();
        slot.nfds = fds.len().min(5) as u8;
        for (k, &pair) in fds.iter().take(5).enumerate() {
            slot.fds[k] = pair;
        }
        slot.ctty = ctty;
        slot.new_session = new_session;
        slot.err_code.store(0, Ordering::Relaxed);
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
    /// or exit) and reports any failed spawns via `on_fail`.
    pub fn drain(&mut self, on_fail: &mut impl FnMut(u32, i32, SpawnError)) {
        for i in 0..POOL_SLOTS {
            while self.slot(i).ctid.load(Ordering::Acquire) != 0 {
                sys::futex_wait(self.slot(i).ctid.as_ptr(), 1);
            }
            self.finish_slot(i, on_fail);
        }
        // Every child has left the shared `mm`, so this write reaches only us.
        if let Some(want) = self.parent_oom {
            if own_oom_score_adj().is_some_and(|now| now != want) {
                let _ = set_own_oom_score_adj(want);
            }
        }
    }
}

#[inline(never)]
unsafe extern "C" fn pool_child_entry(ctx: *mut core::ffi::c_void) -> ! {
    let slot = &*(ctx as *const PoolSlot);
    let c = Child {
        setup: &*slot.setup,
        argv: slot.argv,
        envp: slot.envp,
        fds: &slot.fds[..slot.nfds as usize],
        ctty: slot.ctty,
        new_session: slot.new_session,
        err_out: core::ptr::null_mut(),
    };
    if let Err((stage, errno)) = child_exec(&c) {
        slot.err_code.store(SpawnError::pack(stage, errno), Ordering::Release);
    }
    sys::exit_group(127);
}

struct Child<'a> {
    setup: &'a ExecSetup,
    argv: *const *const u8,
    envp: *const *const u8,
    fds: &'a [(RawFd, RawFd)],
    ctty: Option<RawFd>,
    new_session: bool,
    err_out: *mut u32,
}

/// Runs in the child, sharing the parent's address space on a dedicated stack.
/// Must never allocate, return, or mutate parent state other than `err_out`.
#[inline(never)]
unsafe extern "C" fn child_entry(ctx: *mut core::ffi::c_void) -> ! {
    let c = &*(ctx as *const Child);
    if let Err((stage, errno)) = child_exec(c) {
        core::ptr::write_volatile(c.err_out, SpawnError::pack(stage, errno));
    }
    sys::exit_group(127);
}

fn child_exec(c: &Child) -> Result<(), (Stage, Errno)> {
    let at = |stage: Stage| move |err: Errno| (stage, err);
    // PID 1 blocks its signals; a service starts with an empty mask.
    sys::sigprocmask(sys::SIG_SETMASK, 0).map_err(at(Stage::Internal))?;
    if c.new_session {
        // EPERM only if we are already a session leader, which is fine.
        let _ = sys::setsid();
    }
    for &(src, dst) in c.fds {
        // dup3 reports EINVAL for src == dst, which is the desired result.
        let _ = sys::dup3(src, dst);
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
    if let Some(dir) = &c.setup.chdir {
        sys::chdir(dir).map_err(at(Stage::Chdir))?;
    }
    if let Some(mask) = c.setup.umask {
        sys::umask(mask);
    }
    for &(res, lim) in &c.setup.rlimits {
        let _ = sys::setrlimit(res, lim, lim);
    }
    if let Some((uid, gid, groups)) = &c.setup.user {
        sys::setgroups(groups).map_err(at(Stage::SetGroups))?;
        sys::setgid(*gid).map_err(at(Stage::SetGid))?;
        sys::setuid(*uid).map_err(at(Stage::SetUid))?;
    }
    if let Some(nice) = c.setup.nice {
        let _ = sys::setpriority(nice);
    }
    // SAFETY: argv[0] is a NUL-terminated path and both arrays are
    // NUL-terminated vectors of NUL-terminated strings.
    unsafe { sys::execve(c.argv, c.envp) }.map_err(at(Stage::Exec))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn strings(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    /// `oom_score_adj` is per process and pool children write through to
    /// their parent (the test process), so tests that use the pool or check
    /// values take turns.
    static OOM_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    fn oom_lock() -> std::sync::MutexGuard<'static, ()> {
        OOM_LOCK.lock().unwrap_or_else(|e| e.into_inner())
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

    #[test]
    fn rejects_nul_bytes() {
        assert!(ExecSetup::new(&strings(&["/bin/sh\0-x"]), &[]).is_err());
    }
}

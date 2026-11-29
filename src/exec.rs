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

use alloc::boxed::Box;
use alloc::rc::Rc;
use alloc::string::{String, ToString};
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU32, Ordering};

use crate::heap::MmapBuf;
use crate::sys::{self, Errno, RawFd};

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
    pub oom_score_adj: Option<i32>,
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
            oom_score_adj: None,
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
}

impl SpawnPool {
    pub fn new() -> sys::Res<Self> {
        let mut mem = MmapBuf::new(POOL_SLOTS_PAGE + POOL_SLOTS * POOL_STACK)?;
        let base = mem.as_mut_ptr() as *mut PoolSlot;
        for i in 0..POOL_SLOTS {
            unsafe { base.add(i).write(PoolSlot::empty()) };
        }
        Ok(SpawnPool { mem, cursor: 0 })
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
        let i = self.acquire(on_fail);
        let stack_top = self.mem.as_mut_ptr().add(POOL_SLOTS_PAGE + (i + 1) * POOL_STACK);
        let slot = self.slot_mut(i);
        let sref = &*setup;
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
    if let Some(adj) = c.setup.oom_score_adj {
        let mut tmp = [0u8; 20];
        let _ = sys::write_file(b"/proc/self/oom_score_adj", crate::fmt::int_bytes(&mut tmp, adj as i64), 0);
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

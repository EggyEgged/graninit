//! Spawning service processes.
//!
//! A service is started with `clone(CLONE_VM | CLONE_VFORK | SIGCHLD)` on a
//! dedicated child stack: the child shares PID 1's address space until it
//! execs, so no page tables are copied and no error-reporting pipe is needed
//! (if the child fails before or at `execve`, it writes the stage and errno
//! directly into shared memory before exiting).
//!
//! Everything the child needs is prepared once at boot into contiguous flat
//! buffers, so spawning performs zero heap allocations and minimal syscalls.

use alloc::boxed::Box;
use alloc::string::{String, ToString};
use alloc::vec::Vec;

use crate::sys::{self, Errno, RawFd};

/// Where a failed spawn failed, for error messages.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stage {
    Clone,
    SetGroups,
    SetGid,
    SetUid,
    Chdir,
    Exec,
    /// A problem on PID 1's side (descriptor bookkeeping), not a config error.
    Internal,
}

impl Stage {
    fn from_byte(b: u8) -> Stage {
        match b {
            1 => Stage::SetGroups,
            2 => Stage::SetGid,
            3 => Stage::SetUid,
            4 => Stage::Chdir,
            5 => Stage::Exec,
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
            _ => 0,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SpawnError {
    pub stage: Stage,
    pub errno: Errno,
}

/// Everything fixed about a service process. Strings are packed NUL-terminated
/// into one contiguous heap buffer per vector and pointer arrays are built
/// once, so `spawn` never allocates.
#[derive(Debug)]
pub struct ExecSetup {
    /// Flat NUL-terminated argv bytes; `argvp` points into this buffer.
    argv_buf: Box<[u8]>,
    /// Length of `argv[0]` excluding NUL.
    prog_len: usize,
    /// Flat NUL-terminated envp bytes; `envpp` points into this buffer.
    #[allow(dead_code)]
    envp_buf: Box<[u8]>,
    argvp: Box<[*const u8]>,
    envpp: Box<[*const u8]>,
    pub chdir: Option<Vec<u8>>,
    /// (uid, gid, supplementary groups)
    pub user: Option<(u32, u32, Vec<u32>)>,
    pub nice: Option<i32>,
    pub oom_score_adj: Option<i32>,
    pub umask: Option<u32>,
    /// `(RLIMIT_*, limit)` pairs applied in the child before `execve`.
    pub rlimits: Vec<(usize, u64)>,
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

fn pack_env(envp: &[(String, String)]) -> Result<(Box<[u8]>, Box<[*const u8]>), String> {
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
    Ok((boxed, ptrs.into_boxed_slice()))
}

impl ExecSetup {
    pub fn new(argv: &[String], envp: &[(String, String)]) -> Result<ExecSetup, String> {
        let (argv_buf, argvp, prog_len) = pack_cstrings(argv, "exec")?;
        let (envp_buf, envpp) = pack_env(envp)?;
        Ok(ExecSetup {
            argv_buf,
            prog_len,
            envp_buf,
            argvp,
            envpp,
            chdir: None,
            user: None,
            nice: None,
            oom_score_adj: None,
            umask: None,
            rlimits: Vec::new(),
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

    /// Starts the process.
    ///
    /// `fds` maps parent descriptors to the child's descriptors (0, 1, 2 and
    /// optionally 3); every source descriptor must be close-on-exec. `ctty`
    /// is acquired as the controlling terminal when the child starts a new
    /// session. Returns the pid, or the errno if the child failed before or
    /// during `execve` (in which case the child has already been reaped).
    pub fn spawn(&self, fds: &[(RawFd, RawFd)], ctty: Option<RawFd>, new_session: bool) -> Result<i32, SpawnError> {
        // Dedicated child stack (uninitialized, 16-byte aligned). `child_exec`
        // uses < 1 KiB of stack; 8 KiB leaves plenty of headroom even for
        // PATH_MAX fallback in `chdir`.
        #[repr(align(16))]
        #[allow(dead_code)]
        struct ChildStack([u8; 8192]);
        let mut stack = core::mem::MaybeUninit::<ChildStack>::uninit();
        let stack_top = unsafe { (stack.as_mut_ptr() as *mut u8).add(core::mem::size_of::<ChildStack>()) };

        let mut err_code: u32 = 0;
        let ctx = Child {
            setup: self,
            argv: self.argvp.as_ptr(),
            envp: self.envpp.as_ptr(),
            fds,
            ctty,
            new_session,
            err_out: &mut err_code as *mut u32,
        };
        let pid = match unsafe { sys::clone_vfork(stack_top, child_entry, &ctx as *const Child as *mut core::ffi::c_void) } {
            Ok(pid) => pid,
            Err(errno) => return Err(SpawnError { stage: Stage::Clone, errno }),
        };

        // Because of CLONE_VFORK, the kernel only resumed us after the child
        // either replaced its address space via execve (leaving err_code == 0)
        // or wrote err_code and called exit_group(127).
        let code = unsafe { core::ptr::read_volatile(&err_code) };
        if code != 0 {
            let _ = sys::wait_pid(pid);
            let stage = Stage::from_byte((code >> 16) as u8);
            let errno = Errno((code & 0xffff) as i32);
            return Err(SpawnError { stage, errno });
        }
        Ok(pid)
    }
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
        let packed = ((stage.byte() as u32) << 16) | ((errno.0 as u32) & 0xffff);
        core::ptr::write_volatile(c.err_out, packed);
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
    fn rejects_nul_bytes() {
        assert!(ExecSetup::new(&strings(&["/bin/sh\0-x"]), &[]).is_err());
    }
}

//! Early-boot SELinux initialization (compiled into `.text.cold`).
//!
//! Mounts `selinuxfs`, loads the compiled binary policy matching the kernel's
//! supported version in a single `mmap` + `write(2)` to `/sys/fs/selinux/load`,
//! applies the configured enforce mode, and re-execs PID 1 once so `execve`
//! transitions into `init_t` when the init binary carries `init_exec_t`.

use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;
use core::fmt;

use crate::boot::Cmdline;
use crate::sys::{self, RawFd};

const SELINUX_CONFIG: &[u8] = b"/etc/selinux/config";
const SELINUX_MNT: &[u8] = b"/sys/fs/selinux";
const SELINUX_LOAD: &[u8] = b"/sys/fs/selinux/load";
const SELINUX_POLICY: &[u8] = b"/sys/fs/selinux/policy";
const SELINUX_POLICYVERS: &[u8] = b"/sys/fs/selinux/policyvers";
const SELINUX_ENFORCE: &[u8] = b"/sys/fs/selinux/enforce";
const SELF_ATTR_CURRENT: &[u8] = b"/proc/self/attr/current";
const REEXEC_MARKER_KEY: &[u8] = b"GRANINIT_SELINUX_REEXEC=";
const REEXEC_MARKER: &[u8] = b"GRANINIT_SELINUX_REEXEC=1";
const PROC_REEXEC_CAP: usize = 64 * 1024;

/// Fatal early-boot SELinux error returned when enforcing mode cannot load or enforce policy.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SeError(pub String);

impl fmt::Display for SeError {
    #[cold]
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    Disabled,
    Permissive,
    Enforcing,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Config {
    pub mode: Mode,
    pub policy_type: String,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            mode: Mode::Disabled,
            policy_type: "targeted".to_string(),
        }
    }
}

/// Parses `/etc/selinux/config`. Unknown keys are ignored; invalid values
/// default safely without panicking.
#[cold]
pub fn parse_config(text: &str) -> Config {
    let mut cfg = Config::default();
    for raw in text.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((k, v)) = line.split_once('=') else {
            continue;
        };
        let key = k.trim();
        let val = v.trim();
        if key.eq_ignore_ascii_case("SELINUX") {
            cfg.mode = if val.eq_ignore_ascii_case("enforcing") {
                Mode::Enforcing
            } else if val.eq_ignore_ascii_case("permissive") {
                Mode::Permissive
            } else {
                Mode::Disabled
            };
        } else if key.eq_ignore_ascii_case("SELINUXTYPE") && !val.is_empty() {
            cfg.policy_type = val.to_string();
        }
    }
    cfg
}

/// Extracts `<N>` from `"policy.<N>"`.
#[cold]
pub fn parse_policy_filename(name: &str) -> Option<u32> {
    let rest = name.strip_prefix("policy.")?;
    if rest.is_empty() || !rest.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    rest.parse::<u32>().ok()
}

/// Chooses the highest policy version `<= max_vers`.
#[cold]
pub fn pick_policy_version(max_vers: u32, candidates: &[u32]) -> Option<u32> {
    candidates.iter().copied().filter(|&v| v <= max_vers).max()
}

/// Whether PID 1 should flip `/sys/fs/selinux/enforce` to `1` after load.
#[cold]
pub fn should_enforce(mode: Mode, cmdline_enforcing: Option<bool>) -> bool {
    match mode {
        Mode::Disabled => false,
        Mode::Enforcing => cmdline_enforcing != Some(false),
        Mode::Permissive => cmdline_enforcing == Some(true),
    }
}

/// Returns `true` if the current security context is already `init_t`.
#[cold]
pub fn is_init_context(attr: &[u8]) -> bool {
    let trimmed = match attr.iter().position(|&b| b == 0) {
        Some(n) => &attr[..n],
        None => attr,
    };
    let Ok(s) = core::str::from_utf8(trimmed) else {
        return false;
    };
    let s = s.trim();
    s == "init_t" || s.contains(":init_t:") || s.ends_with(":init_t")
}

#[cold]
fn policy_fd_or_err_indicates_loaded(res: sys::Res<RawFd>) -> bool {
    match res {
        Ok(fd) => {
            let mut head = [0u8; 4];
            let n = sys::read(fd, &mut head).unwrap_or(0);
            sys::close_quiet(fd);
            n >= 4
        }
        Err(sys::Errno::ACCES | sys::Errno::PERM) => true,
        Err(_) => false,
    }
}

#[cold]
fn is_already_loaded() -> bool {
    let mut attr = [0u8; 256];
    if let Ok(n) = sys::read_into_at(sys::AT_FDCWD, SELF_ATTR_CURRENT, &mut attr) {
        if is_init_context(&attr[..n]) {
            return true;
        }
    }
    policy_fd_or_err_indicates_loaded(sys::open(SELINUX_POLICY, sys::o::RDONLY, 0))
}

#[cold]
fn mount_selinuxfs(warnings: &mut Vec<String>) -> bool {
    if sys::fs_type(SELINUX_MNT) == Ok(sys::SELINUX_MAGIC) {
        return true;
    }
    if !matches!(sys::stat(SELINUX_MNT), Ok(s) if s.is_dir()) {
        if let Err(e) = sys::mkdirs(SELINUX_MNT, 0o755) {
            if e != sys::Errno::PERM && e != sys::Errno::ROFS && e != sys::Errno::NOENT {
                warnings.push(format!("selinux: mkdir /sys/fs/selinux: {e}"));
            }
            return false;
        }
    }
    let flags = sys::MS_NOSUID | sys::MS_NOEXEC;
    if let Err(e) = sys::mount(
        Some(b"selinuxfs"),
        SELINUX_MNT,
        Some(b"selinuxfs"),
        flags,
        None,
    ) {
        if sys::fs_type(SELINUX_MNT) == Ok(sys::SELINUX_MAGIC) {
            return true;
        }
        // ENODEV / ENOENT means the kernel lacks SELinux or booted with selinux=0.
        if !matches!(e, sys::Errno::NODEV | sys::Errno::NOENT | sys::Errno::PERM) {
            warnings.push(format!("selinux: mount selinuxfs: {e}"));
        }
        return false;
    }
    sys::fs_type(SELINUX_MNT) == Ok(sys::SELINUX_MAGIC)
}

#[cold]
fn read_policyvers() -> Result<u32, String> {
    let mut buf = [0u8; 32];
    let n = sys::read_into_at(sys::AT_FDCWD, SELINUX_POLICYVERS, &mut buf)
        .map_err(|e| format!("selinux: read policyvers: {e}"))?;
    let s = core::str::from_utf8(&buf[..n])
        .map_err(|_| "selinux: invalid utf-8 in policyvers".to_string())?
        .trim();
    s.parse::<u32>()
        .map_err(|_| format!("selinux: invalid policyvers '{s}'"))
}

#[cold]
fn find_policy_path(policy_type: &str, max_vers: u32) -> Result<String, String> {
    if policy_type.contains('/') || policy_type.contains("..") || policy_type.is_empty() {
        return Err(format!("selinux: invalid policy type '{policy_type}'"));
    }
    let dir = format!("/etc/selinux/{policy_type}/policy");
    let mut best: Option<u32> = None;
    sys::read_dir_each(dir.as_bytes(), |name, _dtype| {
        if let Ok(s) = core::str::from_utf8(name) {
            if let Some(v) = parse_policy_filename(s) {
                if v <= max_vers && best.is_none_or(|b| v > b) {
                    best = Some(v);
                }
            }
        }
        true
    })
    .map_err(|e| format!("selinux: scan {dir}: {e}"))?;
    match best {
        Some(v) => Ok(format!("{dir}/policy.{v}")),
        None => Err(format!("selinux: no policy.<N> <= {max_vers} in {dir}")),
    }
}

#[cold]
fn load_policy_file(path: &str) -> Result<(), String> {
    let fd: RawFd = sys::open(path.as_bytes(), sys::o::RDONLY, 0)
        .map_err(|e| format!("selinux: open {path}: {e}"))?;
    let st = match sys::fstat(fd) {
        Ok(s) => s,
        Err(e) => {
            sys::close_quiet(fd);
            return Err(format!("selinux: stat {path}: {e}"));
        }
    };
    let len = usize::try_from(st.size).unwrap_or(0);
    if len == 0 {
        sys::close_quiet(fd);
        return Err(format!("selinux: {path} is empty"));
    }
    let addr = match sys::mmap_file_ro(fd, len) {
        Ok(a) => a,
        Err(e) => {
            sys::close_quiet(fd);
            return Err(format!("selinux: mmap {path}: {e}"));
        }
    };
    sys::close_quiet(fd);

    let res = (|| -> Result<(), String> {
        let load_fd = sys::open(SELINUX_LOAD, sys::o::WRONLY, 0)
            .map_err(|e| format!("selinux: open load: {e}"))?;
        let slice = unsafe { core::slice::from_raw_parts(addr as *const u8, len) };
        let written = sys::write(load_fd, slice);
        sys::close_quiet(load_fd);
        match written {
            Ok(n) if n == len => Ok(()),
            Ok(n) => Err(format!("selinux: short policy write ({n}/{len})")),
            Err(e) => Err(format!("selinux: write policy: {e}")),
        }
    })();

    if let Err(e) = sys::munmap(addr, len) {
        if res.is_ok() {
            return Err(format!("selinux: munmap: {e}"));
        }
    }
    res
}

#[cold]
fn read_proc_nul_capped(path: &[u8], cap: usize) -> Vec<u8> {
    let Ok(fd) = sys::open(path, sys::o::RDONLY | sys::o::CLOEXEC, 0) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    let mut chunk = [0u8; 4096];
    while out.len() < cap {
        let want = chunk.len().min(cap - out.len());
        match sys::read(fd, &mut chunk[..want]) {
            Ok(0) => break,
            Ok(n) => out.extend_from_slice(&chunk[..n]),
            Err(sys::Errno::INTR) => continue,
            Err(_) => break,
        }
    }
    sys::close_quiet(fd);
    out
}

#[cold]
fn has_reexec_marker(env_raw: &[u8]) -> bool {
    env_raw
        .split(|&b| b == 0)
        .any(|entry| entry == REEXEC_MARKER || entry.starts_with(REEXEC_MARKER_KEY))
}

/// Builds explicitly NUL-terminated `argv` and `envp` byte arenas so every slice
/// passed to `execve(2)` has a guaranteed trailing NUL even on unterminated `/proc` reads.
#[cold]
fn build_reexec_arenas(
    exe: &[u8],
    cmd_raw: &[u8],
    env_raw: &[u8],
) -> (Vec<u8>, Vec<usize>, Vec<u8>, Vec<usize>) {
    let mut cmd_arena = Vec::with_capacity(exe.len() + 1 + cmd_raw.len().min(4096));
    let mut cmd_offs = Vec::new();
    cmd_offs.push(0);
    cmd_arena.extend_from_slice(exe);
    cmd_arena.push(0);

    let mut first = true;
    for part in cmd_raw.split(|&b| b == 0) {
        if first {
            first = false;
            continue;
        }
        if !part.is_empty() && cmd_offs.len() < 256 {
            cmd_offs.push(cmd_arena.len());
            cmd_arena.extend_from_slice(part);
            cmd_arena.push(0);
        }
    }

    let mut env_arena = Vec::with_capacity(env_raw.len() + REEXEC_MARKER.len() + 2);
    let mut env_offs = Vec::new();
    for part in env_raw.split(|&b| b == 0) {
        if !part.is_empty() && !part.starts_with(REEXEC_MARKER_KEY) && env_offs.len() < 1024 {
            env_offs.push(env_arena.len());
            env_arena.extend_from_slice(part);
            env_arena.push(0);
        }
    }
    env_offs.push(env_arena.len());
    env_arena.extend_from_slice(REEXEC_MARKER);
    env_arena.push(0);

    (cmd_arena, cmd_offs, env_arena, env_offs)
}

#[cold]
fn reexec_pid1() -> Result<(), sys::Errno> {
    let exe_vec = match sys::readlinkat(sys::AT_FDCWD, b"/proc/self/exe")? {
        Some(v) if !v.is_empty() && !v.ends_with(b" (deleted)") => v,
        _ => b"/proc/self/exe".to_vec(),
    };
    let cmd_raw = read_proc_nul_capped(b"/proc/self/cmdline", PROC_REEXEC_CAP);
    let env_raw = read_proc_nul_capped(b"/proc/self/environ", PROC_REEXEC_CAP);
    let (cmd_arena, cmd_offs, env_arena, env_offs) =
        build_reexec_arenas(&exe_vec, &cmd_raw, &env_raw);

    let mut argv: Vec<*const u8> = Vec::with_capacity(cmd_offs.len() + 1);
    for off in cmd_offs {
        argv.push(unsafe { cmd_arena.as_ptr().add(off) });
    }
    argv.push(core::ptr::null());

    let mut envp: Vec<*const u8> = Vec::with_capacity(env_offs.len() + 1);
    for off in env_offs {
        envp.push(unsafe { env_arena.as_ptr().add(off) });
    }
    envp.push(core::ptr::null());

    // Safety: all pointers point into NUL-terminated entries inside `cmd_arena`
    // and `env_arena` kept alive for the call, and both arrays end with NULL.
    unsafe { sys::execve(argv.as_ptr(), envp.as_ptr()) }
}

#[cold]
fn write_kmsg_error(msg: &str) {
    if let Ok(fd) = sys::open(b"/dev/kmsg", sys::o::WRONLY | sys::o::CLOEXEC, 0) {
        let line = format!("<3>{msg}\n");
        let _ = sys::write_all(fd, line.as_bytes());
        sys::close_quiet(fd);
    }
}

#[cold]
fn fail_or_warn(enforce: bool, msg: String, warnings: &mut Vec<String>) -> Result<(), SeError> {
    if enforce {
        write_kmsg_error(&msg);
        warnings.push(msg.clone());
        Err(SeError(msg))
    } else {
        warnings.push(msg);
        Ok(())
    }
}

/// Early-boot SELinux initialization for PID 1.
///
/// In permissive/disabled modes (`enforcing=0` or `SELINUX=permissive|disabled`),
/// issues are recorded in `warnings` and boot continues. When enforcing mode is
/// required, policy load or `enforce=1` failure logs to `/dev/kmsg` and returns
/// `Err(SeError)` so `init::run` drops to the emergency shell instead of booting
/// unconfined.
#[cold]
#[inline(never)]
pub fn init_early(opts: &Cmdline, warnings: &mut Vec<String>) -> Result<(), SeError> {
    if opts.selinux == Some(false) {
        return Ok(());
    }
    let cfg_text = match sys::read_file(SELINUX_CONFIG, 64 * 1024) {
        Ok(b) => match String::from_utf8(b) {
            Ok(s) => s,
            Err(_) => {
                return fail_or_warn(
                    opts.enforcing == Some(true),
                    "selinux: /etc/selinux/config is not valid UTF-8".to_string(),
                    warnings,
                );
            }
        },
        Err(sys::Errno::NOENT) => {
            return if opts.enforcing == Some(true) {
                fail_or_warn(true, "selinux: enforcing requested but /etc/selinux/config is missing".to_string(), warnings)
            } else {
                Ok(())
            };
        }
        Err(e) => {
            return fail_or_warn(
                opts.enforcing == Some(true),
                format!("selinux: read /etc/selinux/config: {e}"),
                warnings,
            );
        }
    };
    let cfg = parse_config(&cfg_text);
    if cfg.mode == Mode::Disabled {
        return Ok(());
    }
    let enforce = should_enforce(cfg.mode, opts.enforcing);

    if !mount_selinuxfs(warnings) {
        return fail_or_warn(enforce, "selinux: cannot mount selinuxfs".to_string(), warnings);
    }
    if is_already_loaded() {
        return Ok(());
    }

    let max_vers = match read_policyvers() {
        Ok(v) => v,
        Err(e) => return fail_or_warn(enforce, e, warnings),
    };
    let policy_path = match find_policy_path(&cfg.policy_type, max_vers) {
        Ok(p) => p,
        Err(e) => return fail_or_warn(enforce, e, warnings),
    };
    if let Err(e) = load_policy_file(&policy_path) {
        return fail_or_warn(enforce, e, warnings);
    }

    let val = if enforce { b"1" } else { b"0" };
    if let Err(e) = sys::write_attr(SELINUX_ENFORCE, val) {
        return fail_or_warn(
            enforce,
            format!("selinux: set enforce={}: {e}", if enforce { 1 } else { 0 }),
            warnings,
        );
    }

    let env_raw = read_proc_nul_capped(b"/proc/self/environ", PROC_REEXEC_CAP);
    if has_reexec_marker(&env_raw) {
        warnings.push("selinux: GRANINIT_SELINUX_REEXEC=1 already set; skipping re-exec (verify init_exec_t label)".to_string());
        return Ok(());
    }

    if let Err(e) = reexec_pid1() {
        warnings.push(format!("selinux: re-exec PID 1: {e}"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_parsing() {
        let cfg = parse_config(
            "# comment\n\
             SELINUX = enforcing\n\
             SELINUXTYPE = targeted\n",
        );
        assert_eq!(cfg.mode, Mode::Enforcing);
        assert_eq!(cfg.policy_type, "targeted");

        assert_eq!(parse_config("SELINUX=permissive\n").mode, Mode::Permissive);
        assert_eq!(parse_config("SELINUX=disabled\n").mode, Mode::Disabled);
        assert_eq!(parse_config("").mode, Mode::Disabled);
    }

    #[test]
    fn policy_version_selection() {
        assert_eq!(parse_policy_filename("policy.35"), Some(35));
        assert_eq!(parse_policy_filename("policy.0"), Some(0));
        assert_eq!(parse_policy_filename("policy."), None);
        assert_eq!(parse_policy_filename("policy.35.bak"), None);
        assert_eq!(parse_policy_filename("other.35"), None);

        assert_eq!(pick_policy_version(33, &[31, 33, 35]), Some(33));
        assert_eq!(pick_policy_version(35, &[31, 33, 35]), Some(35));
        assert_eq!(pick_policy_version(30, &[31, 33, 35]), None);
    }

    #[test]
    fn enforce_policy_matrix() {
        assert!(!should_enforce(Mode::Disabled, None));
        assert!(!should_enforce(Mode::Disabled, Some(true)));
        assert!(should_enforce(Mode::Enforcing, None));
        assert!(should_enforce(Mode::Enforcing, Some(true)));
        assert!(!should_enforce(Mode::Enforcing, Some(false)));
        assert!(!should_enforce(Mode::Permissive, None));
        assert!(!should_enforce(Mode::Permissive, Some(false)));
        assert!(should_enforce(Mode::Permissive, Some(true)));
    }

    #[test]
    fn init_context_detection() {
        assert!(is_init_context(b"system_u:system_r:init_t:s0\0"));
        assert!(is_init_context(b"system_u:system_r:init_t\n"));
        assert!(is_init_context(b"init_t"));
        assert!(!is_init_context(b"system_u:system_r:kernel_t:s0\0"));
        assert!(!is_init_context(b"kernel"));
        assert!(!is_init_context(b""));
    }

    #[test]
    fn reexec_arenas_terminate_unterminated_inputs_and_enforce_fails_closed() {
        // Unterminated cmdline and >4 KiB unterminated environ with stale marker
        let cmd_raw = b"/sbin/init\0--debug";
        let mut env_raw = alloc::vec![b'A'; 5000];
        env_raw[4..5].copy_from_slice(b"=");
        env_raw.extend_from_slice(b"\0GRANINIT_SELINUX_REEXEC=0\0LAST=val");
        let (ca, co, ea, eo) = build_reexec_arenas(b"/sbin/graninit", cmd_raw, &env_raw);
        assert_eq!(co.len(), 2);
        let c1 = unsafe { core::ffi::CStr::from_ptr(ca.as_ptr().add(co[1]) as *const i8) };
        assert_eq!(c1.to_bytes(), b"--debug");
        assert_eq!(eo.len(), 3);
        let e_last = unsafe { core::ffi::CStr::from_ptr(ea.as_ptr().add(eo[1]) as *const i8) };
        assert_eq!(e_last.to_bytes(), b"LAST=val");
        let e_mark = unsafe { core::ffi::CStr::from_ptr(ea.as_ptr().add(eo[2]) as *const i8) };
        assert_eq!(e_mark.to_bytes(), REEXEC_MARKER);
        assert!(has_reexec_marker(&ea));

        // EACCES / EPERM treated as already loaded.
        assert!(policy_fd_or_err_indicates_loaded(Err(sys::Errno::ACCES)));
        assert!(policy_fd_or_err_indicates_loaded(Err(sys::Errno::PERM)));
        assert!(!policy_fd_or_err_indicates_loaded(Err(sys::Errno::NOENT)));

        // Fail closed when enforcing=true, warn-and-continue when permissive.
        let mut w = Vec::new();
        assert!(fail_or_warn(true, "load failed".into(), &mut w).is_err());
        assert!(fail_or_warn(false, "load failed".into(), &mut w).is_ok());
        assert_eq!(w.len(), 2);
    }
}

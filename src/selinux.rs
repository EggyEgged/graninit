//! Early-boot SELinux initialization (compiled into `.text.cold`).
//!
//! Mounts `selinuxfs`, loads the compiled binary policy matching the kernel's
//! supported version in a single `mmap` + `write(2)` to `/sys/fs/selinux/load`,
//! applies the configured enforce mode, and re-execs PID 1 once so `execve`
//! transitions into `init_t` when the init binary carries `init_exec_t`.

use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;

use crate::boot::Cmdline;
use crate::sys::{self, RawFd};

const SELINUX_CONFIG: &[u8] = b"/etc/selinux/config";
const SELINUX_MNT: &[u8] = b"/sys/fs/selinux";
const SELINUX_LOAD: &[u8] = b"/sys/fs/selinux/load";
const SELINUX_POLICY: &[u8] = b"/sys/fs/selinux/policy";
const SELINUX_POLICYVERS: &[u8] = b"/sys/fs/selinux/policyvers";
const SELINUX_ENFORCE: &[u8] = b"/sys/fs/selinux/enforce";
const SELF_ATTR_CURRENT: &[u8] = b"/proc/self/attr/current";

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
fn is_already_loaded() -> bool {
    let mut attr = [0u8; 256];
    if let Ok(n) = sys::read_into_at(sys::AT_FDCWD, SELF_ATTR_CURRENT, &mut attr) {
        if is_init_context(&attr[..n]) {
            return true;
        }
    }
    if let Ok(fd) = sys::open(SELINUX_POLICY, sys::o::RDONLY, 0) {
        let mut head = [0u8; 4];
        let n = sys::read(fd, &mut head).unwrap_or(0);
        sys::close_quiet(fd);
        if n >= 4 {
            return true;
        }
    }
    false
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
fn reexec_pid1() -> Result<(), sys::Errno> {
    let exe_vec = match sys::readlinkat(sys::AT_FDCWD, b"/proc/self/exe")? {
        Some(v) if !v.is_empty() && !v.ends_with(b" (deleted)") => v,
        _ => b"/proc/self/exe".to_vec(),
    };
    let mut exe_c = Vec::with_capacity(exe_vec.len() + 1);
    exe_c.extend_from_slice(&exe_vec);
    exe_c.push(0);

    let mut cmd_raw = [0u8; 2048];
    let cmd_len =
        sys::read_into_at(sys::AT_FDCWD, b"/proc/self/cmdline", &mut cmd_raw).unwrap_or(0);
    let mut argv: Vec<*const u8> = Vec::with_capacity(66);
    argv.push(exe_c.as_ptr());
    // Skip argv[0] from /proc/self/cmdline and preserve flags passed to PID 1.
    let mut first = true;
    for part in cmd_raw[..cmd_len].split(|&b| b == 0) {
        if first {
            first = false;
            continue;
        }
        if !part.is_empty() && argv.len() < 64 {
            argv.push(part.as_ptr());
        }
    }
    argv.push(core::ptr::null());

    let mut env_raw = [0u8; 4096];
    let env_len =
        sys::read_into_at(sys::AT_FDCWD, b"/proc/self/environ", &mut env_raw).unwrap_or(0);
    let mut envp: Vec<*const u8> = Vec::with_capacity(66);
    for part in env_raw[..env_len].split(|&b| b == 0) {
        if !part.is_empty() && envp.len() < 64 {
            envp.push(part.as_ptr());
        }
    }
    envp.push(core::ptr::null());

    // Safety: all pointers point into NUL-terminated slices (`exe_c`, `cmd_raw`,
    // `env_raw`) kept alive for the call, and both arrays end with NULL.
    unsafe { sys::execve(argv.as_ptr(), envp.as_ptr()) }
}

/// Early-boot SELinux initialization for PID 1.
///
/// Never fails boot catastrophically: if SELinux is absent, disabled, or
/// already loaded it returns cleanly; any policy/enforce/re-exec issues are
/// appended to `warnings`.
#[cold]
#[inline(never)]
pub fn init_early(opts: &Cmdline, warnings: &mut Vec<String>) {
    if opts.selinux == Some(false) {
        return;
    }
    let cfg_text = match sys::read_file(SELINUX_CONFIG, 64 * 1024) {
        Ok(b) => match String::from_utf8(b) {
            Ok(s) => s,
            Err(_) => {
                warnings.push("selinux: /etc/selinux/config is not valid UTF-8".to_string());
                return;
            }
        },
        Err(sys::Errno::NOENT) => return,
        Err(e) => {
            warnings.push(format!("selinux: read /etc/selinux/config: {e}"));
            return;
        }
    };
    let cfg = parse_config(&cfg_text);
    if cfg.mode == Mode::Disabled {
        return;
    }

    if !mount_selinuxfs(warnings) {
        return;
    }
    if is_already_loaded() {
        return;
    }

    let max_vers = match read_policyvers() {
        Ok(v) => v,
        Err(e) => {
            warnings.push(e);
            return;
        }
    };
    let policy_path = match find_policy_path(&cfg.policy_type, max_vers) {
        Ok(p) => p,
        Err(e) => {
            warnings.push(e);
            return;
        }
    };
    if let Err(e) = load_policy_file(&policy_path) {
        warnings.push(e);
        return;
    }

    let enforce = should_enforce(cfg.mode, opts.enforcing);
    let val = if enforce { b"1" } else { b"0" };
    if let Err(e) = sys::write_attr(SELINUX_ENFORCE, val) {
        warnings.push(format!(
            "selinux: set enforce={}: {e}",
            if enforce { 1 } else { 0 }
        ));
    }

    if let Err(e) = reexec_pid1() {
        warnings.push(format!("selinux: re-exec PID 1: {e}"));
    }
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
}

//! Early-boot SELinux initialization (linked into `.text.rare`).
//!
//! On SELinux-enabled distributions (Fedora, RHEL), mounts `selinuxfs`,
//! loads `/etc/selinux/<type>/policy/policy.<ver>` into `/sys/fs/selinux/load`,
//! sets `/sys/fs/selinux/enforce`, and re-execs PID 1 once so `execve`
//! transitions PID 1 from `kernel_t` to `init_t`.
//! On non-SELinux distributions (Arch, Solus, Debian), returns immediately
//! after a single `ENOENT` on `/etc/selinux/config`.

use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;

use crate::sys;

const SELINUX_CONFIG: &[u8] = b"/etc/selinux/config";
const SELINUX_MNT: &[u8] = b"/sys/fs/selinux";
const SELINUX_LOAD: &[u8] = b"/sys/fs/selinux/load";
const SELINUX_POLICYVERS: &[u8] = b"/sys/fs/selinux/policyvers";
const SELINUX_ENFORCE: &[u8] = b"/sys/fs/selinux/enforce";
const REEXEC_ENV: &[u8] = b"GRANINIT_SELINUX_REEXEC=1";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    Disabled,
    Permissive,
    Enforcing,
}

#[cold]
pub fn parse_config(data: &[u8]) -> (Mode, String) {
    let mut mode = Mode::Disabled;
    let mut policy_type = String::from("targeted");
    for raw in data.split(|&b| b == b'\n') {
        let Ok(line) = core::str::from_utf8(raw) else { continue };
        let line = line.split('#').next().unwrap_or("").trim();
        let Some((k, v)) = line.split_once('=') else { continue };
        let (k, v) = (k.trim(), v.trim().trim_matches('"').trim_matches('\''));
        match k {
            "SELINUX" => {
                mode = match v {
                    "enforcing" => Mode::Enforcing,
                    "permissive" => Mode::Permissive,
                    _ => Mode::Disabled,
                };
            }
            "SELINUXTYPE" if !v.is_empty() && !v.contains('/') && v != ".." => {
                policy_type = v.to_string();
            }
            _ => {}
        }
    }
    (mode, policy_type)
}

#[cold]
fn already_reexeced() -> bool {
    let Ok(env) = sys::read_file(b"/proc/self/environ", 64 << 10) else { return false };
    env.split(|&b| b == 0).any(|entry| entry == REEXEC_ENV)
}

/// Runs once in early PID 1 boot after `/proc` and `/sys` are mounted.
/// Returns `Ok(None)` when SELinux is absent/disabled/already loaded,
/// or `Err(msg)` if loading failed in enforcing mode.
#[cold]
#[inline(never)]
pub fn early_init(force_permissive: bool) -> Result<(), String> {
    if already_reexeced() {
        return Ok(());
    }
    let data = match sys::read_file(SELINUX_CONFIG, 64 << 10) {
        Ok(d) => d,
        Err(sys::Errno::NOENT) => return Ok(()),
        Err(e) => return Err(format!("selinux: cannot read /etc/selinux/config: {e}")),
    };
    let (mut mode, policy_type) = parse_config(&data);
    if mode == Mode::Disabled {
        return Ok(());
    }
    if force_permissive {
        mode = Mode::Permissive;
    }

    let _ = sys::mkdirs(SELINUX_MNT, 0o755);
    if let Err(e) = sys::mount(Some(b"selinuxfs"), SELINUX_MNT, Some(b"selinuxfs"), sys::MS_NOSUID | sys::MS_NOEXEC, None) {
        if e != sys::Errno::BUSY {
            return Ok(()); // kernel built without SELinux
        }
    }

    let max_ver: u32 = sys::read_file(SELINUX_POLICYVERS, 32)
        .ok()
        .and_then(|b| core::str::from_utf8(&b).ok().and_then(|s| s.trim().parse().ok()))
        .unwrap_or(33);

    let mut loaded = false;
    for ver in (24..=max_ver).rev() {
        let path = format!("/etc/selinux/{policy_type}/policy/policy.{ver}");
        let Ok(fd) = sys::open(path.as_bytes(), sys::o::RDONLY | sys::o::CLOEXEC, 0) else { continue };
        let Ok(st) = sys::fstat(fd) else { sys::close_quiet(fd); continue };
        if st.size == 0 || st.size > 128 * 1024 * 1024 {
            sys::close_quiet(fd);
            continue;
        }
        let Ok(buf) = sys::read_fd_all(fd, 128 * 1024 * 1024) else {
            sys::close_quiet(fd);
            continue;
        };
        sys::close_quiet(fd);
        let Ok(lfd) = sys::open(SELINUX_LOAD, sys::o::WRONLY | sys::o::CLOEXEC, 0) else {
            return Err("selinux: cannot open /sys/fs/selinux/load".to_string());
        };
        let wr = sys::write(lfd, &buf);
        sys::close_quiet(lfd);
        if wr.is_ok() {
            loaded = true;
            break;
        }
    }

    if !loaded {
        return if mode == Mode::Enforcing {
            Err(format!("selinux: no loadable policy found for '{policy_type}'"))
        } else {
            Ok(())
        };
    }

    let enforce_val = if mode == Mode::Enforcing { b"1" } else { b"0" };
    let _ = sys::write_attr(SELINUX_ENFORCE, enforce_val);

    // Re-exec PID 1 so the kernel transitions from kernel_t to init_t.
    let exe = b"/proc/self/exe\0";
    let argv0 = b"/sbin/init\0";
    let argv = [argv0.as_ptr(), core::ptr::null()];
    let mut env_c = Vec::from(REEXEC_ENV);
    env_c.push(0);
    let envp = [env_c.as_ptr(), core::ptr::null()];
    let _ = unsafe {
        sys::ck(sys::sc3(sys::nr::EXECVE, exe.as_ptr() as usize, argv.as_ptr() as usize, envp.as_ptr() as usize))
    };
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_selinux_config() {
        let (m, t) = parse_config(b"# comment\nSELINUX=enforcing\nSELINUXTYPE=targeted\n");
        assert_eq!(m, Mode::Enforcing);
        assert_eq!(t, "targeted");
        let (m2, _) = parse_config(b"SELINUX=disabled\n");
        assert_eq!(m2, Mode::Disabled);
    }
}

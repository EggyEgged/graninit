//! `graninit --user`: a supervisor for one user's session services.
//!
//! The same manager as PID 1's, started by whatever starts a session (a
//! login manager, `turnstile`, a shell profile) and not as PID 1: it does
//! none of PID 1's kernel work (no mounts, no reboot, no gettys, no rescue
//! shell), keeps its control socket at `$XDG_RUNTIME_DIR/graninit/control`
//! (a 0700 directory of its owner, a 0600 socket), reads
//! `$XDG_CONFIG_HOME/graninit/{graninit.conf,services.d,overrides.d}` and
//! `/etc/graninit/user/services.d`, logs to `$XDG_STATE_HOME/graninit/logs`,
//! and ends with `graninit --user exit` or a termination signal, signalling
//! nothing but its own children. `graninit --user VERB` talks to it.
//!
//! Only the user's own supervisor and client run this: link/cold.ld keeps it
//! out of PID 1's code.

use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;

use crate::client::Target;
use crate::config::GlobalCfg;
use crate::manager::{Manager, RunPaths};
use crate::sys;

/// Variables a session's units inherit from what started the supervisor.
const INHERITED: [&str; 24] = [
    "HOME", "USER", "LOGNAME", "SHELL", "LANG", "LANGUAGE", "LC_ALL", "PATH", "XDG_RUNTIME_DIR", "XDG_CONFIG_HOME", "XDG_DATA_HOME", "XDG_STATE_HOME",
    "XDG_CACHE_HOME", "XDG_CONFIG_DIRS", "XDG_DATA_DIRS", "XDG_SESSION_ID", "XDG_SESSION_TYPE", "XDG_SESSION_CLASS", "XDG_SEAT", "XDG_VTNR",
    "XDG_CURRENT_DESKTOP", "WAYLAND_DISPLAY", "DISPLAY", "DBUS_SESSION_BUS_ADDRESS",
];

/// The environment at `envp` (right after argv's NULL on the initial stack).
///
/// # Safety
/// `stack` must point at the `argc` word of the process's initial stack.
pub unsafe fn env_from_stack(stack: *const usize) -> Vec<(String, String)> {
    let argc = unsafe { *stack };
    let mut p = unsafe { stack.add(1 + argc + 1) };
    let mut out = Vec::new();
    while out.len() < 4096 {
        let s = unsafe { *p } as *const u8;
        if s.is_null() {
            break;
        }
        let mut len = 0;
        while len < 1 << 16 && unsafe { *s.add(len) } != 0 {
            len += 1;
        }
        let bytes = unsafe { core::slice::from_raw_parts(s, len) };
        if let Some(eq) = bytes.iter().position(|&b| b == b'=') {
            if &bytes[..eq] != b"GRANINIT_SELINUX_REEXEC" {
                out.push((String::from_utf8_lossy(&bytes[..eq]).into_owned(), String::from_utf8_lossy(&bytes[eq + 1..]).into_owned()));
            }
        }
        p = unsafe { p.add(1) };
    }
    out
}

fn get<'a>(env: &'a [(String, String)], key: &str) -> Option<&'a str> {
    for (k, v) in env {
        if k == key && !v.is_empty() {
            return Some(v);
        }
    }
    None
}

/// Where a session keeps its files, from its environment.
#[derive(Debug)]
pub struct Dirs {
    pub runtime: String,
    pub config: String,
    pub state: String,
}

impl Dirs {
    pub fn from_env(env: &[(String, String)]) -> Result<Dirs, String> {
        let runtime = match get(env, "XDG_RUNTIME_DIR") {
            Some(d) => d.to_string(),
            None => format!("/run/user/{}", sys::geteuid()),
        };
        let home = get(env, "HOME");
        let under_home = |what: &str, rel: &str| -> Result<String, String> {
            match get(env, what) {
                Some(d) => Ok(d.to_string()),
                None => home.map(|h| format!("{}/{rel}", h.trim_end_matches('/'))).ok_or_else(|| format!("neither {what} nor HOME is set")),
            }
        };
        let config = under_home("XDG_CONFIG_HOME", ".config")?;
        let state = under_home("XDG_STATE_HOME", ".local/state")?;
        for (what, d) in [("XDG_RUNTIME_DIR", &runtime), ("XDG_CONFIG_HOME", &config), ("XDG_STATE_HOME", &state)] {
            if !d.starts_with('/') || d.contains('\0') || d.len() > 200 || d.split('/').any(|c| c == "..") {
                return Err(format!("{what} must be a safe absolute path without '..'"));
            }
        }
        Ok(Dirs { runtime: runtime.trim_end_matches('/').to_string(), config: config.trim_end_matches('/').to_string(), state: state.trim_end_matches('/').to_string() })
    }

    pub fn control(&self) -> Vec<u8> {
        format!("{}/graninit/control", self.runtime).into_bytes()
    }
}

fn print(fd: i32, s: &str) {
    let _ = sys::write_all(fd, s.as_bytes());
}

/// `graninit --user` with no verb: the supervisor. Never returns on success.
pub fn supervise(t0: u64, env: Vec<(String, String)>) -> i32 {
    let dirs = match Dirs::from_env(&env) {
        Ok(d) => d,
        Err(e) => {
            print(2, &format!("graninit --user: {e}\n"));
            return 1;
        }
    };
    if sys::geteuid() == 0 {
        print(2, "graninit --user: refusing to run as root (this is for a user's session; PID 1 is the system's supervisor)\n");
        return 1;
    }
    // One per user: a live supervisor must not have its socket taken over.
    if crate::client::ask("ping", &dirs.control()).is_ok() {
        print(2, "graninit --user: a supervisor is already running for this session\n");
        return 1;
    }
    // Plain loops: iterator adapters instantiated here would be placed with
    // PID 1's code (see link/cold.ld).
    let mut inherited: Vec<(String, String)> = Vec::new();
    for k in INHERITED {
        if let Some(v) = get(&env, k) {
            inherited.push((k.to_string(), v.to_string()));
        }
    }
    if !inherited.iter().any(|(k, _)| k == "XDG_RUNTIME_DIR") {
        inherited.push(("XDG_RUNTIME_DIR".to_string(), dirs.runtime.clone()));
    }
    let mut has_dbus = false;
    for (k, v) in &inherited {
        if k == "DBUS_SESSION_BUS_ADDRESS" && !v.is_empty() {
            has_dbus = true;
            break;
        }
    }
    if !has_dbus {
        inherited.retain(|(k, _)| k != "DBUS_SESSION_BUS_ADDRESS");
        inherited.push(("DBUS_SESSION_BUS_ADDRESS".to_string(), format!("unix:path={}/bus", dirs.runtime)));
    }
    let rt = RunPaths {
        user: true,
        dir: format!("{}/graninit", dirs.runtime),
        control: dirs.control(),
        notify: format!("{}/graninit/notify", dirs.runtime),
        conf: format!("{}/graninit/graninit.conf", dirs.config).into_bytes(),
        overrides: format!("{}/graninit/overrides.d", dirs.config),
        conf_home: format!("{}/graninit", dirs.config),
        state_dir: format!("{}/graninit", dirs.state),
        inherited_env: inherited,
    };
    let mut errors: Vec<String> = Vec::new();
    let cfg = crate::init::load_config_at(&rt.conf, &mut errors).unwrap_or_else(GlobalCfg::default);

    // Orphans of the session's services come to this supervisor, not to
    // whatever is PID 1.
    let mut name = *b"graninit-user\0\0\0";
    let _ = sys::prctl(sys::PR_SET_NAME, name.as_mut_ptr() as usize);
    let _ = sys::prctl(sys::PR_SET_CHILD_SUBREAPER, 1);

    let mut mgr = match Manager::new_with(cfg, t0, rt) {
        Ok(m) => m,
        Err(e) => {
            print(2, &format!("graninit --user: cannot start: {e}\n"));
            return 1;
        }
    };
    mgr.user_defaults();
    mgr.open_selflog();
    for e in errors {
        mgr.error(e.as_bytes());
    }
    mgr.load(false);
    if let Err(e) = mgr.ctl_open() {
        print(2, &format!("graninit --user: cannot create the control socket {}: {e}\n", String::from_utf8_lossy(&mgr.rt.control)));
        return 1;
    }
    mgr.start_boot_set();
    crate::heap::seal_heap();
    mgr.run()
}

/// `graninit --user VERB ...`: the client of a user's supervisor.
pub fn client(argv: &[String], env: Vec<(String, String)>) -> i32 {
    let dirs = match Dirs::from_env(&env) {
        Ok(d) => d,
        Err(e) => {
            print(2, &format!("graninit --user: {e}\n"));
            return 1;
        }
    };
    // Subcommands that read files do so in the session's directories.
    let mut args: Vec<&str> = Vec::new();
    for a in argv.iter().skip(1) {
        if a != "--user" {
            args.push(a);
        }
    }
    if args.first() == Some(&"logs") {
        return crate::tools::logs_in(&args[1..], &format!("{}/graninit/logs", dirs.state));
    }
    let target = Target { path: dirs.control(), user: true, env, state_dir: format!("{}/graninit", dirs.state), config_home: dirs.config.clone(), runtime_dir: dirs.runtime.clone() };
    let mut rest: Vec<String> = Vec::with_capacity(argv.len());
    for (i, a) in argv.iter().enumerate() {
        if i > 0 && a == "--user" {
            continue;
        }
        rest.push(a.clone());
    }
    crate::client::run_in(&rest, &target)
}

// ------------------------------------------------------- what only a user
// session's supervisor runs: kept here (cold) so PID 1's code does not carry it.

use crate::ctl::{kv, refuse, EXIT_ERROR, EXIT_OK};
use crate::fmt::Out;
use crate::shutdown::{parent_of, parse_pid_bytes};

impl Manager {
    /// `import-env KEY=VALUE...`: variables for the units started from now
    /// on (a unit already running keeps its environment). They are applied
    /// by reloading the configuration, which keeps what runs running.
    #[cold]
    #[inline(never)]
    pub(crate) fn ctl_import_env(&mut self, args: &[&str], out: &mut Out) -> (bool, u32) {
        if args.is_empty() {
            return refuse(out, EXIT_ERROR, "usage: import-env KEY=VALUE...", "", "");
        }
        if self.shutdown.is_some() {
            return refuse(out, EXIT_ERROR, "import-env: a shutdown is in progress", "", "");
        }
        let mut staged: Vec<(String, String)> = Vec::new();
        for a in args {
            let Some((k, v)) = a.split_once('=') else {
                return refuse(out, EXIT_ERROR, "import-env: '", a, "' is not KEY=VALUE");
            };
            let key_ok = !k.is_empty() && k.len() <= 128 && !k.as_bytes()[0].is_ascii_digit() && k.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_');
            if !key_ok {
                return refuse(out, EXIT_ERROR, "import-env: bad variable name '", k, "'");
            }
            if v.len() > crate::manager::MAX_IMPORTED_VALUE || v.contains('\0') {
                return refuse(out, EXIT_ERROR, "import-env: bad value for ", k, "");
            }
            staged.push((k.to_string(), v.to_string()));
        }
        let mut merged = self.imported_env.clone();
        for (k, v) in staged {
            match merged.iter_mut().find(|(ek, _)| *ek == k) {
                Some(slot) => slot.1 = v,
                None => merged.push((k, v)),
            }
        }
        if merged.len() > crate::manager::MAX_IMPORTED {
            return refuse(out, EXIT_ERROR, "import-env: too many variables imported", "", "");
        }
        let n = merged.len();
        self.imported_env = merged;
        let (_, _, _, errors) = self.reload_config();
        kv(out, "imported", n as u64);
        (errors.is_empty(), if errors.is_empty() { EXIT_OK } else { EXIT_ERROR })
    }

    /// `unset-env KEY...`: removes imported or inherited session variables.
    #[cold]
    #[inline(never)]
    pub(crate) fn ctl_unset_env(&mut self, args: &[&str], out: &mut Out) -> (bool, u32) {
        if args.is_empty() {
            return refuse(out, EXIT_ERROR, "usage: unset-env KEY...", "", "");
        }
        if self.shutdown.is_some() {
            return refuse(out, EXIT_ERROR, "unset-env: a shutdown is in progress", "", "");
        }
        let mut i = 0usize;
        while i < self.imported_env.len() {
            if args.contains(&self.imported_env[i].0.as_str()) {
                self.imported_env.remove(i);
            } else {
                i += 1;
            }
        }
        let mut j = 0usize;
        while j < self.rt.inherited_env.len() {
            if args.contains(&self.rt.inherited_env[j].0.as_str()) {
                self.rt.inherited_env.remove(j);
            } else {
                j += 1;
            }
        }
        let mut k = 0usize;
        while k < self.cfg.env.len() {
            if args.contains(&self.cfg.env[k].0.as_str()) {
                self.cfg.env.remove(k);
            } else {
                k += 1;
            }
        }
        let (_, _, _, errors) = self.reload_config();
        kv(out, "removed", args.len() as u64);
        (errors.is_empty(), if errors.is_empty() { EXIT_OK } else { EXIT_ERROR })
    }

    /// `show-env`: prints the user session's effective environment.
    #[cold]
    #[inline(never)]
    pub(crate) fn ctl_show_env(&self, out: &mut Out) -> (bool, u32) {
        for (k, v) in &self.cfg.env {
            out.push_str(k);
            out.byte(b'=');
            out.push_str(v);
            out.byte(b'\n');
        }
        (true, EXIT_OK)
    }


    /// What differs for a user session when `graninit.conf` leaves it unsaid:
    /// where units and logs are, quiet, and the variables the session has
    /// (`import-env` ones win over the file's).
    #[cold]
    #[inline(never)]
    pub(crate) fn user_defaults(&mut self) {
        if !self.rt.user {
            return;
        }
        let dflt = GlobalCfg::default();
        if self.cfg.services_dirs == dflt.services_dirs {
            self.cfg.services_dirs = vec![format!("{}/services.d", self.rt.conf_home), "/etc/graninit/user/services.d".to_string()];
        }
        if self.cfg.log_dir == dflt.log_dir {
            self.cfg.log_dir = format!("{}/logs", self.rt.state_dir);
        }
        if !self.cfg.debug {
            self.cfg.quiet = true;
        }
        let mut env = core::mem::take(&mut self.cfg.env);
        for (k, v) in self.rt.inherited_env.iter() {
            if !env.iter().any(|(ek, _)| ek == k) {
                env.push((k.clone(), v.clone()));
            }
        }
        for (k, v) in &self.imported_env {
            match env.iter_mut().find(|(ek, _)| ek == k) {
                Some(slot) => slot.1 = v.clone(),
                None => env.push((k.clone(), v.clone())),
            }
        }
        self.cfg.env = env;
    }


    /// Signals the direct children of this process.
    pub(crate) fn signal_children(&mut self, sig: i32) {
        let me = sys::getpid();
        let _ = sys::read_dir_each(b"/proc", |name, _| {
            if let Some(pid) = parse_pid_bytes(name) {
                if pid > 1 && pid != me && parent_of(pid) == me {
                    let _ = sys::kill(pid, sig);
                }
            }
            true
        });
    }

    pub(crate) fn children_remain(&self) -> bool {
        let me = sys::getpid();
        let mut found = false;
        let _ = sys::read_dir_each(b"/proc", |name, _| {
            if let Some(pid) = parse_pid_bytes(name) {
                if pid > 1 && pid != me && parent_of(pid) == me {
                    found = true;
                    return false;
                }
            }
            true
        });
        found
    }

    /// The end of a user session: nothing to unmount or reboot; the control
    /// socket goes, then the process.
    #[cold]
    #[inline(never)]
    pub(crate) fn finalize_user(&mut self) -> ! {
        self.release_writers();
        let _ = sys::unlink(&self.rt.control);
        let _ = sys::rmdir(self.rt.notify.as_bytes());
        sys::exit_group(0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
        pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
    }

    #[test]
    fn directories_come_from_the_xdg_variables_or_home() {
        let d = Dirs::from_env(&env(&[("HOME", "/home/u"), ("XDG_RUNTIME_DIR", "/run/user/7/")])).unwrap();
        assert_eq!((d.runtime.as_str(), d.config.as_str(), d.state.as_str()), ("/run/user/7", "/home/u/.config", "/home/u/.local/state"));
        assert_eq!(d.control(), b"/run/user/7/graninit/control");
        let d = Dirs::from_env(&env(&[("XDG_CONFIG_HOME", "/c"), ("XDG_STATE_HOME", "/s"), ("XDG_RUNTIME_DIR", "/r")])).unwrap();
        assert_eq!((d.config.as_str(), d.state.as_str()), ("/c", "/s"), "no HOME needed when both are set");
        // The runtime directory falls back to /run/user/<uid>.
        let d = Dirs::from_env(&env(&[("HOME", "/h")])).unwrap();
        assert_eq!(d.runtime, format!("/run/user/{}", sys::geteuid()));
        assert!(Dirs::from_env(&env(&[])).unwrap_err().contains("HOME"));
        assert!(Dirs::from_env(&env(&[("HOME", "/h"), ("XDG_RUNTIME_DIR", "relative")])).unwrap_err().contains("absolute"));
        assert!(Dirs::from_env(&env(&[("HOME", "/h"), ("XDG_RUNTIME_DIR", "/run/user/1000/../../tmp")])).is_err());
        assert!(Dirs::from_env(&env(&[("HOME", "/h"), ("XDG_CONFIG_HOME", "/home/u/../other")])).is_err());
        assert!(Dirs::from_env(&env(&[("HOME", "/h/../../etc")])).is_err());
        assert!(Dirs::from_env(&env(&[("HOME", "/h"), ("XDG_CONFIG_HOME", "")])).is_ok(), "an empty variable counts as unset");
    }

    #[test]
    fn the_environment_is_read_from_the_initial_stack() {
        // argc, argv[0], NULL, envp..., NULL
        let a = b"graninit\0";
        let e1 = b"HOME=/h\0";
        let e2 = b"EMPTY=\0";
        let e3 = b"NOEQUALS\0";
        let e4 = b"GRANINIT_SELINUX_REEXEC=1\0";
        let stack: [usize; 8] = [1, a.as_ptr() as usize, 0, e1.as_ptr() as usize, e2.as_ptr() as usize, e3.as_ptr() as usize, e4.as_ptr() as usize, 0];
        let env = unsafe { env_from_stack(stack.as_ptr()) };
        assert_eq!(env, vec![("HOME".to_string(), "/h".to_string()), ("EMPTY".to_string(), String::new())]);
    }

    #[test]
    fn user_defaults_propagates_dbus_session_bus_address() {
        let mut rt = RunPaths::system();
        rt.user = true;
        rt.dir = "/run/user/1000/graninit".to_string();
        rt.conf_home = "/home/u/.config/graninit".to_string();
        rt.state_dir = "/home/u/.local/state/graninit".to_string();
        rt.inherited_env = vec![
            ("XDG_RUNTIME_DIR".to_string(), "/run/user/1000".to_string()),
            ("DBUS_SESSION_BUS_ADDRESS".to_string(), "unix:path=/run/user/1000/bus".to_string()),
        ];
        let mut mgr = Manager::new_with(GlobalCfg::default(), 0, rt).unwrap();
        mgr.user_defaults();
        assert!(mgr
            .cfg
            .env
            .iter()
            .any(|(k, v)| k == "DBUS_SESSION_BUS_ADDRESS" && v == "unix:path=/run/user/1000/bus"));
    }
}

//! Pure-Rust cold `org.freedesktop.login1` daemon (`graninit logind`).
//!
//! Manages seats (`seat0`), user sessions (`CreateSession` / `CreateSessionWithPIDFD`),
//! `/run/systemd/{seats,sessions,users}` state files, `/run/user/<uid>` tmpfs
//! runtime directories, `graninit --user` supervisor lifecycle, DRM/evdev
//! `TakeControl`/`TakeDevice`/`PauseDevice`/`ResumeDevice` arbitration,
//! `Inhibit` locks, and power control (`PowerOff`, `Reboot`, `Halt`, `Suspend`).
//!
//! Strictly compiled into `.text.cold`: never executed by PID 1.

use alloc::collections::VecDeque;
use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec;
use alloc::vec::Vec;

use crate::dbus_bridge::{read_env_var, sd_notify_ready};
use crate::dbus_wire::{BusConn, Decoder, Encoder, Endian, Message, MsgType, WireErr};
use crate::sys::{self, Errno, RawFd};

const DEFAULT_SYSTEM_BUS: &str = "unix:path=/run/dbus/system_bus_socket";
const LOGIN_BUS_NAME: &str = "org.freedesktop.login1";
const MANAGER_PATH: &str = "/org/freedesktop/login1";

const IFACE_MANAGER: &str = "org.freedesktop.login1.Manager";
const IFACE_SEAT: &str = "org.freedesktop.login1.Seat";
const IFACE_SESSION: &str = "org.freedesktop.login1.Session";
const IFACE_USER: &str = "org.freedesktop.login1.User";
const IFACE_DBUS: &str = "org.freedesktop.DBus";
const IFACE_PROPS: &str = "org.freedesktop.DBus.Properties";
const IFACE_INTROSPECT: &str = "org.freedesktop.DBus.Introspectable";
const IFACE_PEER: &str = "org.freedesktop.DBus.Peer";

const DBUS_NAME_FLAG_REPLACE_EXISTING: u32 = 0x2;
const DBUS_NAME_FLAG_DO_NOT_QUEUE: u32 = 0x4;

const MAJOR_INPUT: u32 = 13;
const MAJOR_DRM: u32 = 226;

const EV_SIGNAL: u64 = 1;
const EV_DBUS: u64 = 2;
const TAG_INHIBIT: u64 = 1 << 56;
const TAG_SESSION_FIFO: u64 = 2 << 56;
const TAG_SESSION_PIDFD: u64 = 3 << 56;
const TAG_MASK: u64 = 0xff << 56;
const ID_MASK: u64 = !TAG_MASK;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum DeviceKind {
    Drm,
    Evdev,
}

#[derive(Clone, Debug)]
pub struct DeviceGrant {
    pub major: u32,
    pub minor: u32,
    pub kind: DeviceKind,
    pub fd: RawFd,
    pub active: bool,
}

#[derive(Clone, Debug)]
pub struct Session {
    pub num_id: u64,
    pub id: String,
    pub object_path: String,
    pub uid: u32,
    pub gid: u32,
    pub user_name: String,
    pub leader: u32,
    pub service: String,
    pub session_type: String,
    pub class: String,
    pub desktop: String,
    pub seat: String,
    pub vtnr: u32,
    pub tty: String,
    pub display: String,
    pub remote: bool,
    pub remote_user: String,
    pub remote_host: String,
    pub active: bool,
    pub locked: bool,
    pub idle_hint: bool,
    pub idle_since_us: u64,
    pub timestamp_us: u64,
    pub timestamp_mono_us: u64,
    pub controller: Option<String>,
    pub devices: Vec<DeviceGrant>,
    pub fifo_path: String,
    pub fifo_read_fd: RawFd,
    pub pidfd: RawFd,
}

#[derive(Clone, Debug)]
pub struct UserState {
    pub uid: u32,
    pub gid: u32,
    pub name: String,
    pub home: String,
    pub groups: Vec<u32>,
    pub runtime_path: String,
    pub object_path: String,
    pub sessions: Vec<String>,
    pub timestamp_us: u64,
    pub timestamp_mono_us: u64,
    pub user_manager_pid: Option<i32>,
    pub linger: bool,
}

#[derive(Clone, Debug)]
pub struct SeatState {
    pub id: String,
    pub object_path: String,
    pub can_tty: bool,
    pub can_graphical: bool,
    pub sessions: Vec<String>,
    pub active_session: Option<String>,
}

#[derive(Clone, Debug)]
pub struct InhibitLock {
    pub id: u64,
    pub what: String,
    pub who: String,
    pub why: String,
    pub mode: String,
    pub uid: u32,
    pub pid: u32,
    pub sender: String,
    pub read_fd: RawFd,
}

#[derive(Clone, Debug)]
pub struct LogindConfig {
    pub state_root: String,
    pub user_runtime_root: String,
    pub sysfs_root: String,
    pub dev_root: String,
    pub udev_root: String,
    pub ctl_path: Vec<u8>,
    pub passwd_path: String,
    pub group_path: String,
    pub user_mgr_bin: String,
    pub user_mgr_enabled: bool,
}

impl LogindConfig {
    #[cold]
    pub fn system() -> Self {
        let exe = sys::read_link(b"/proc/self/exe")
            .ok()
            .flatten()
            .and_then(|b| String::from_utf8(b).ok())
            .map(|s| s.strip_suffix(" (deleted)").unwrap_or(&s).to_string())
            .unwrap_or_else(|| "/sbin/graninit".to_string());
        Self {
            state_root: "/run/systemd".to_string(),
            user_runtime_root: "/run/user".to_string(),
            sysfs_root: "/sys".to_string(),
            dev_root: "/dev".to_string(),
            udev_root: "/run/udev".to_string(),
            ctl_path: b"/run/graninit/control".to_vec(),
            passwd_path: "/etc/passwd".to_string(),
            group_path: "/etc/group".to_string(),
            user_mgr_bin: exe,
            user_mgr_enabled: true,
        }
    }
}

pub struct LogindState {
    pub cfg: LogindConfig,
    pub seats: Vec<SeatState>,
    pub sessions: Vec<Session>,
    pub users: Vec<UserState>,
    pub inhibitors: Vec<InhibitLock>,
    pub sender_cache: Vec<(String, u32, u32)>,
    pub pending: VecDeque<(Message, Vec<RawFd>)>,
    pub next_session_num: u64,
    pub next_inhibit_num: u64,
    pub epfd: RawFd,
    pub preparing_shutdown: bool,
    pub preparing_sleep: bool,
    pub pending_power_action: Option<&'static str>,
}

impl LogindState {
    #[cold]
    pub fn new(cfg: LogindConfig, epfd: RawFd) -> Self {
        let seat0 = SeatState {
            id: "seat0".to_string(),
            object_path: "/org/freedesktop/login1/seat/seat0".to_string(),
            can_tty: true,
            can_graphical: true,
            sessions: Vec::new(),
            active_session: None,
        };
        Self {
            cfg,
            seats: vec![seat0],
            sessions: Vec::new(),
            users: Vec::new(),
            inhibitors: Vec::new(),
            sender_cache: Vec::new(),
            pending: VecDeque::new(),
            next_session_num: 1,
            next_inhibit_num: 1,
            epfd,
            preparing_shutdown: false,
            preparing_sleep: false,
            pending_power_action: None,
        }
    }

    #[cold]
    pub fn ensure_state_dirs(&self) {
        for sub in ["", "/seats", "/sessions", "/users"] {
            let p = format!("{}{}", self.cfg.state_root, sub);
            let _ = sys::mkdirs_nofollow(p.as_bytes(), 0o755, None);
        }
        let _ = sys::mkdirs_nofollow(self.cfg.user_runtime_root.as_bytes(), 0o755, None);
    }

    #[cold]
    fn resolve_uid_info(&self, uid: u32) -> (String, u32, String, Vec<u32>) {
        let mut user_name = format!("{uid}");
        let mut gid = uid;
        let mut home = "/".to_string();
        if let Ok(passwd) = sys::read_file(self.cfg.passwd_path.as_bytes(), 4 << 20) {
            for line in passwd.split(|&b| b == b'\n') {
                let mut fields = line.split(|&b| b == b':');
                let Some(name_b) = fields.next() else { continue };
                let _pw = fields.next();
                let Some(uid_b) = fields.next() else { continue };
                let Some(gid_b) = fields.next() else { continue };
                let _gecos = fields.next();
                let home_b = fields.next().unwrap_or(b"/");
                let parsed_uid = core::str::from_utf8(uid_b).ok().and_then(|s| s.trim().parse::<u32>().ok());
                if parsed_uid == Some(uid) {
                    if let Ok(n) = core::str::from_utf8(name_b) {
                        if !n.is_empty() {
                            user_name = n.to_string();
                        }
                    }
                    gid = core::str::from_utf8(gid_b).ok().and_then(|s| s.trim().parse::<u32>().ok()).unwrap_or(uid);
                    if let Ok(h) = core::str::from_utf8(home_b) {
                        if !h.is_empty() {
                            home = h.to_string();
                        }
                    }
                    break;
                }
            }
        }
        let mut groups = Vec::new();
        if let Ok(text) = sys::read_file(self.cfg.group_path.as_bytes(), 4 << 20) {
            for line in text.split(|&b| b == b'\n') {
                let mut f = line.split(|&b| b == b':');
                let _gname = f.next();
                let _pw = f.next();
                let Some(gid_b) = f.next() else { continue };
                let Some(members_b) = f.next() else { continue };
                let Some(g) = core::str::from_utf8(gid_b).ok().and_then(|s| s.trim().parse::<u32>().ok()) else {
                    continue;
                };
                if g != gid && members_b.split(|&b| b == b',').any(|m| m == user_name.as_bytes()) && !groups.contains(&g) {
                    groups.push(g);
                }
            }
        }
        (user_name, gid, home, groups)
    }

    #[cold]
    fn write_atomic(dir: &str, name: &str, content: &str) {
        let _ = sys::mkdirs_nofollow(dir.as_bytes(), 0o755, None);
        let tmp = format!("{dir}/.{name}.tmp.{}", sys::getpid());
        let dst = format!("{dir}/{name}");
        if let Ok(fd) = sys::open(tmp.as_bytes(), sys::o::WRONLY | sys::o::CREAT | sys::o::TRUNC | sys::o::CLOEXEC, 0o644) {
            let ok = sys::write_all(fd, content.as_bytes()).is_ok();
            sys::close_quiet(fd);
            if ok {
                let _ = sys::rename(tmp.as_bytes(), dst.as_bytes());
                return;
            }
            let _ = sys::unlink(tmp.as_bytes());
        }
    }

    #[cold]
    pub fn write_seat_state(&self, seat: &SeatState) {
        let mut s = String::new();
        if let Some(ref active) = seat.active_session {
            s.push_str(&format!("ACTIVE={active}\n"));
            if let Some(sess) = self.sessions.iter().find(|x| &x.id == active) {
                s.push_str(&format!("ACTIVE_UID={}\n", sess.uid));
            }
        }
        s.push_str(&format!("CAN_TTY={}\n", if seat.can_tty { 1 } else { 0 }));
        s.push_str(&format!("CAN_GRAPHICAL={}\n", if seat.can_graphical { 1 } else { 0 }));
        s.push_str("STATE=active\n");
        let sess_list: Vec<&str> = seat.sessions.iter().map(String::as_str).collect();
        s.push_str(&format!("SESSIONS={}\n", sess_list.join(" ")));
        let mut uids: Vec<String> = Vec::new();
        for sid in &seat.sessions {
            if let Some(sess) = self.sessions.iter().find(|x| &x.id == sid) {
                let u = format!("{}", sess.uid);
                if !uids.contains(&u) {
                    uids.push(u);
                }
            }
        }
        s.push_str(&format!("UIDS={}\n", uids.join(" ")));
        Self::write_atomic(&format!("{}/seats", self.cfg.state_root), &seat.id, &s);
    }

    #[cold]
    pub fn write_session_state(&self, sess: &Session) {
        let mut s = String::new();
        s.push_str(&format!("UID={}\n", sess.uid));
        s.push_str(&format!("USER={}\n", sess.user_name));
        s.push_str(&format!("STATE={}\n", if sess.active { "active" } else { "online" }));
        s.push_str(&format!("ACTIVE={}\n", if sess.active { 1 } else { 0 }));
        s.push_str(&format!("REMOTE={}\n", if sess.remote { 1 } else { 0 }));
        s.push_str(&format!("TYPE={}\n", sess.session_type));
        s.push_str(&format!("CLASS={}\n", sess.class));
        if !sess.service.is_empty() {
            s.push_str(&format!("SERVICE={}\n", sess.service));
        }
        if !sess.desktop.is_empty() {
            s.push_str(&format!("DESKTOP={}\n", sess.desktop));
        }
        if !sess.seat.is_empty() {
            s.push_str(&format!("SEAT={}\n", sess.seat));
        }
        if sess.vtnr > 0 {
            s.push_str(&format!("VTNR={}\n", sess.vtnr));
        }
        if !sess.tty.is_empty() {
            s.push_str(&format!("TTY={}\n", sess.tty));
        }
        if !sess.display.is_empty() {
            s.push_str(&format!("DISPLAY={}\n", sess.display));
        }
        if !sess.remote_user.is_empty() {
            s.push_str(&format!("REMOTE_USER={}\n", sess.remote_user));
        }
        if !sess.remote_host.is_empty() {
            s.push_str(&format!("REMOTE_HOST={}\n", sess.remote_host));
        }
        s.push_str(&format!("LEADER={}\n", sess.leader));
        if !sess.fifo_path.is_empty() {
            s.push_str(&format!("FIFO={}\n", sess.fifo_path));
        }
        Self::write_atomic(&format!("{}/sessions", self.cfg.state_root), &sess.id, &s);
    }

    #[cold]
    pub fn write_user_state(&self, user: &UserState) {
        let mut s = String::new();
        s.push_str(&format!("NAME={}\n", user.name));
        let any_active = user
            .sessions
            .iter()
            .any(|sid| self.sessions.iter().any(|ss| &ss.id == sid && ss.active));
        s.push_str(&format!("STATE={}\n", if any_active { "active" } else { "online" }));
        s.push_str(&format!("RUNTIME={}\n", user.runtime_path));
        if let Some(disp) = self.display_session_for(user) {
            s.push_str(&format!("DISPLAY={disp}\n"));
        }
        s.push_str(&format!("SESSIONS={}\n", user.sessions.join(" ")));
        let active_s: Vec<&str> = user
            .sessions
            .iter()
            .filter(|sid| self.sessions.iter().any(|ss| &ss.id == *sid && ss.active))
            .map(String::as_str)
            .collect();
        s.push_str(&format!("ACTIVE_SESSIONS={}\n", active_s.join(" ")));
        s.push_str(&format!("ONLINE_SESSIONS={}\n", user.sessions.join(" ")));
        let mut seats: Vec<String> = Vec::new();
        for sid in &user.sessions {
            if let Some(ss) = self.sessions.iter().find(|x| &x.id == sid) {
                if !ss.seat.is_empty() && !seats.contains(&ss.seat) {
                    seats.push(ss.seat.clone());
                }
            }
        }
        s.push_str(&format!("SEATS={}\n", seats.join(" ")));
        s.push_str(&format!("UIDS={}\n", user.uid));
        Self::write_atomic(&format!("{}/users", self.cfg.state_root), &format!("{}", user.uid), &s);
    }

    #[cold]
    fn display_session_for<'a>(&'a self, user: &'a UserState) -> Option<&'a str> {
        for sid in &user.sessions {
            if let Some(ss) = self.sessions.iter().find(|x| &x.id == sid && x.active && (x.session_type == "wayland" || x.session_type == "x11")) {
                return Some(ss.id.as_str());
            }
        }
        for sid in &user.sessions {
            if let Some(ss) = self.sessions.iter().find(|x| &x.id == sid && x.active) {
                return Some(ss.id.as_str());
            }
        }
        user.sessions.first().map(String::as_str)
    }

    #[cold]
    fn ensure_runtime_dir(&self, uid: u32, gid: u32, runtime_path: &str) -> Result<(), &'static str> {
        sys::mkdirs_nofollow(self.cfg.user_runtime_root.as_bytes(), 0o755, None)
            .map_err(|_| "cannot create user_runtime_root safely")?;
        sys::mkdirs_nofollow(runtime_path.as_bytes(), 0o700, None)
            .map_err(|_| "cannot create runtime_path safely")?;
        let parent_fd = sys::open(
            self.cfg.user_runtime_root.as_bytes(),
            sys::o::RDONLY | sys::o::DIRECTORY | sys::o::NOFOLLOW | sys::o::CLOEXEC,
            0,
        )
        .map_err(|_| "cannot open user_runtime_root")?;
        let child_fd = match sys::open(
            runtime_path.as_bytes(),
            sys::o::RDONLY | sys::o::DIRECTORY | sys::o::NOFOLLOW | sys::o::CLOEXEC,
            0,
        ) {
            Ok(fd) => fd,
            Err(_) => {
                sys::close_quiet(parent_fd);
                return Err("cannot open runtime_path");
            }
        };
        let parent_dev = sys::fstat(parent_fd).map(|s| s.dev).ok();
        let child_stat = sys::fstat(child_fd).ok();
        let already_mounted = matches!((parent_dev, child_stat), (Some(p), Some(c)) if p != c.dev);
        sys::close_quiet(parent_fd);
        sys::close_quiet(child_fd);
        if !already_mounted {
            let opts = format!("mode=0700,uid={uid},gid={gid},size=10%,nr_inodes=4096");
            if let Err(e) = sys::mount(
                Some(b"tmpfs"),
                runtime_path.as_bytes(),
                Some(b"tmpfs"),
                sys::MS_NOSUID | sys::MS_NODEV,
                Some(opts.as_bytes()),
            ) {
                if e != Errno::PERM || (sys::geteuid() == 0 && self.cfg.user_runtime_root == "/run/user") {
                    return Err("tmpfs mount failed");
                }
            }
        }
        let owned_fd = sys::open(
            runtime_path.as_bytes(),
            sys::o::RDONLY | sys::o::DIRECTORY | sys::o::NOFOLLOW | sys::o::CLOEXEC,
            0,
        )
        .map_err(|_| "cannot reopen runtime_path safely")?;
        let ok = sys::fstat(owned_fd).is_ok_and(|s| s.is_dir())
            && (sys::geteuid() != 0 || sys::fchown(owned_fd, uid, gid).is_ok())
            && sys::chmod(owned_fd, 0o700).is_ok();
        sys::close_quiet(owned_fd);
        if !ok {
            return Err("failed to secure runtime_path ownership/mode");
        }
        Ok(())
    }

    #[cold]
    fn remove_runtime_dir(&self, runtime_path: &str) {
        let parent_dev = sys::stat(self.cfg.user_runtime_root.as_bytes()).map(|s| s.dev).ok();
        let child_stat = sys::stat(runtime_path.as_bytes()).ok();
        if let (Some(p), Some(c)) = (parent_dev, child_stat) {
            if p != c.dev && sys::fs_type(runtime_path.as_bytes()).ok() == Some(sys::TMPFS_MAGIC) {
                let _ = sys::umount2(runtime_path.as_bytes(), sys::MNT_DETACH);
            }
        }
        let _ = sys::rmdir(runtime_path.as_bytes());
    }

    #[cold]
    fn spawn_user_manager(&self, user: &UserState) -> Option<i32> {
        if !self.cfg.user_mgr_enabled || self.cfg.user_mgr_bin.is_empty() {
            return None;
        }
        let ctl = format!("{}/graninit/control", user.runtime_path);
        if crate::client::ask_for_uid("ping", ctl.as_bytes(), user.uid).is_ok() {
            return None;
        }
        let bin_c = to_cstring(&self.cfg.user_mgr_bin)?;
        let arg1_c = to_cstring("--user")?;
        let argv_ptrs: [*const u8; 3] = [bin_c.as_ptr(), arg1_c.as_ptr(), core::ptr::null()];

        let env_strs = [
            format!("HOME={}", user.home),
            format!("USER={}", user.name),
            format!("LOGNAME={}", user.name),
            format!("XDG_RUNTIME_DIR={}", user.runtime_path),
            format!("DBUS_SESSION_BUS_ADDRESS=unix:path={}/bus", user.runtime_path),
            "PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin".to_string(),
        ];
        let mut env_c: Vec<Vec<u8>> = Vec::with_capacity(env_strs.len());
        for es in &env_strs {
            env_c.push(to_cstring(es)?);
        }
        let mut env_ptrs: Vec<*const u8> = env_c.iter().map(|v| v.as_ptr()).collect();
        env_ptrs.push(core::ptr::null());
        let home_c = to_cstring(&user.home)?;

        // SAFETY: child only runs async-signal-safe syscalls before execve/exit_group.
        match unsafe { sys::fork() } {
            Ok(0) => {
                let _ = sys::sigprocmask(sys::SIG_SETMASK, 0);
                let _ = sys::setsid();
                if let Ok(null_fd) = sys::open(b"/dev/null", sys::o::RDWR, 0) {
                    for target in [0, 1, 2] {
                        if null_fd != target {
                            let _ = sys::dup3(null_fd, target);
                        }
                    }
                    if null_fd > 2 {
                        sys::close_quiet(null_fd);
                    }
                }
                if sys::setgroups(&user.groups).is_err()
                    || sys::setgid(user.gid).is_err()
                    || sys::setuid(user.uid).is_err()
                {
                    sys::exit_group(126);
                }
                let _ = sys::chdir(&home_c[..home_c.len() - 1]);
                unsafe {
                    let _ = sys::execve(argv_ptrs.as_ptr(), env_ptrs.as_ptr());
                }
                sys::exit_group(127);
            }
            Ok(pid) => Some(pid),
            Err(_) => None,
        }
    }

    #[cold]
    fn stop_user_manager(&mut self, uid: u32) {
        let Some(idx) = self.users.iter().position(|u| u.uid == uid) else {
            return;
        };
        if !self.users[idx].sessions.is_empty() || self.users[idx].linger {
            return;
        }
        let ctl = format!("{}/graninit/control", self.users[idx].runtime_path);
        if crate::client::ask_for_uid("exit", ctl.as_bytes(), uid).is_err() {
            if let Some(pid) = self.users[idx].user_manager_pid {
                let _ = sys::kill(pid, sys::SIGTERM);
            }
        }
        if self.users[idx].user_manager_pid.is_none() {
            let rt = self.users[idx].runtime_path.clone();
            let _ = sys::unlink(format!("{}/users/{uid}", self.cfg.state_root).as_bytes());
            self.users.remove(idx);
            self.remove_runtime_dir(&rt);
        }
    }

    #[cold]
    fn register_epfd(&self, fd: RawFd, events: u32, tag_and_id: u64) -> bool {
        if self.epfd >= 0 && fd >= 0 {
            return sys::epoll_ctl(
                self.epfd,
                sys::EPOLL_CTL_ADD,
                fd,
                sys::EpollEvent { events, data: tag_and_id },
            )
            .is_ok();
        }
        fd >= 0
    }

    #[cold]
    fn unregister_epfd(&self, fd: RawFd) {
        if self.epfd >= 0 && fd >= 0 {
            let _ = sys::epoll_ctl(self.epfd, sys::EPOLL_CTL_DEL, fd, sys::EpollEvent { events: 0, data: 0 });
        }
    }

    #[cold]
    fn create_session_fifo(&self, id: &str) -> (String, RawFd, RawFd) {
        let fifo_path = format!("{}/sessions/{id}.ref", self.cfg.state_root);
        let _ = sys::mkdirs_nofollow(format!("{}/sessions", self.cfg.state_root).as_bytes(), 0o755, None);
        let _ = sys::unlink(fifo_path.as_bytes());
        if sys::mknodat_dev(sys::AT_FDCWD, fifo_path.as_bytes(), sys::Stat::FIFO | 0o600, 0).is_ok() {
            if let Ok(rfd) = sys::open(fifo_path.as_bytes(), sys::o::RDONLY | sys::o::NONBLOCK | sys::o::CLOEXEC, 0) {
                if let Ok(wfd) = sys::open(fifo_path.as_bytes(), sys::o::WRONLY | sys::o::NONBLOCK | sys::o::CLOEXEC, 0) {
                    return (fifo_path, rfd, wfd);
                }
                sys::close_quiet(rfd);
            }
            let _ = sys::unlink(fifo_path.as_bytes());
        }
        if let Ok([rfd, wfd]) = sys::pipe2() {
            return (String::new(), rfd, wfd);
        }
        (String::new(), -1, -1)
    }

    #[cold]
    pub fn close_session(&mut self, session_id: &str, outbound: &mut Vec<(Message, Vec<RawFd>)>) -> bool {
        let Some(pos) = self.sessions.iter().position(|s| s.id == session_id) else {
            return false;
        };
        let mut sess = self.sessions.remove(pos);
        for dev in &sess.devices {
            match dev.kind {
                DeviceKind::Drm => {
                    let _ = sys::ioctl_us(dev.fd, sys::DRM_IOCTL_DROP_MASTER, 0);
                }
                DeviceKind::Evdev => {
                    let _ = sys::ioctl_us(dev.fd, sys::EVIOCREVOKE, 0);
                }
            }
            sys::close_quiet(dev.fd);
        }
        sess.devices.clear();
        if sess.fifo_read_fd >= 0 {
            self.unregister_epfd(sess.fifo_read_fd);
            sys::close_quiet(sess.fifo_read_fd);
        }
        if sess.pidfd >= 0 {
            self.unregister_epfd(sess.pidfd);
            sys::close_quiet(sess.pidfd);
        }
        if !sess.fifo_path.is_empty() {
            let _ = sys::unlink(sess.fifo_path.as_bytes());
        }
        let _ = sys::unlink(format!("{}/sessions/{}", self.cfg.state_root, sess.id).as_bytes());

        // Signal SessionRemoved
        let mut sig = Message::signal(MANAGER_PATH, IFACE_MANAGER, "SessionRemoved");
        sig.signature = "so".to_string();
        let mut enc = Encoder::new(Endian::Little);
        enc.write_str(&sess.id);
        enc.write_object_path(&sess.object_path);
        sig.body = enc.into_vec();
        outbound.push((sig, Vec::new()));

        if !sess.seat.is_empty() {
            if let Some(seat_idx) = self.seats.iter().position(|st| st.id == sess.seat) {
                self.seats[seat_idx].sessions.retain(|x| x != &sess.id);
                if self.seats[seat_idx].active_session.as_deref() == Some(&sess.id) {
                    self.seats[seat_idx].active_session = self.seats[seat_idx].sessions.last().cloned();
                    if let Some(next_id) = self.seats[seat_idx].active_session.clone() {
                        self.activate_session_inner(&next_id, outbound);
                    } else {
                        let seat_snap = self.seats[seat_idx].clone();
                        self.write_seat_state(&seat_snap);
                    }
                } else {
                    let seat_snap = self.seats[seat_idx].clone();
                    self.write_seat_state(&seat_snap);
                }
            }
        }

        if let Some(uidx) = self.users.iter().position(|u| u.uid == sess.uid) {
            self.users[uidx].sessions.retain(|x| x != &sess.id);
            if !self.users[uidx].sessions.is_empty() {
                let usnap = self.users[uidx].clone();
                self.write_user_state(&usnap);
            } else {
                let obj = self.users[uidx].object_path.clone();
                let uid = self.users[uidx].uid;
                let linger = self.users[uidx].linger;
                if !linger {
                    let mut usig = Message::signal(MANAGER_PATH, IFACE_MANAGER, "UserRemoved");
                    usig.signature = "uo".to_string();
                    let mut enc = Encoder::new(Endian::Little);
                    enc.write_u32(uid);
                    enc.write_object_path(&obj);
                    usig.body = enc.into_vec();
                    outbound.push((usig, Vec::new()));
                    self.stop_user_manager(uid);
                } else {
                    let usnap = self.users[uidx].clone();
                    self.write_user_state(&usnap);
                }
            }
        }
        true
    }

    #[cold]
    fn activate_session_inner(&mut self, target_id: &str, outbound: &mut Vec<(Message, Vec<RawFd>)>) -> bool {
        let Some(target_idx) = self.sessions.iter().position(|s| s.id == target_id) else {
            return false;
        };
        let seat_id = self.sessions[target_idx].seat.clone();
        let target_vtnr = self.sessions[target_idx].vtnr;

        if !seat_id.is_empty() {
            if let Some(sidx) = self.seats.iter().position(|st| st.id == seat_id) {
                let old_active = self.seats[sidx].active_session.clone();
                if old_active.as_deref() == Some(target_id) && self.sessions[target_idx].active {
                    return true;
                }
                if let Some(old_id) = old_active {
                    if old_id != target_id {
                        if let Some(oidx) = self.sessions.iter().position(|s| s.id == old_id) {
                            self.deactivate_session_idx(oidx, outbound);
                        }
                    }
                }
                self.seats[sidx].active_session = Some(target_id.to_string());
                let seat_snap = self.seats[sidx].clone();
                self.write_seat_state(&seat_snap);
            }
        }

        if target_vtnr > 0 {
            if let Ok(vtfd) = sys::open(b"/dev/tty0", sys::o::RDWR | sys::o::NOCTTY | sys::o::CLOEXEC, 0) {
                let _ = sys::ioctl_us(vtfd, sys::VT_ACTIVATE, target_vtnr as usize);
                sys::close_quiet(vtfd);
            }
        }

        self.sessions[target_idx].active = true;
        let obj = self.sessions[target_idx].object_path.clone();
        let has_ctrl = self.sessions[target_idx].controller.is_some();
        for i in 0..self.sessions[target_idx].devices.len() {
            let dev = &mut self.sessions[target_idx].devices[i];
            match dev.kind {
                DeviceKind::Drm => {
                    let _ = sys::ioctl_us(dev.fd, sys::DRM_IOCTL_SET_MASTER, 0);
                }
                DeviceKind::Evdev => {
                    let p = format!("{}/char/{}:{}", self.cfg.dev_root, dev.major, dev.minor);
                    if let Ok(new_fd) = sys::open(p.as_bytes(), sys::o::RDWR | sys::o::NONBLOCK | sys::o::CLOEXEC, 0) {
                        sys::close_quiet(dev.fd);
                        dev.fd = new_fd;
                    }
                }
            }
            dev.active = true;
            if has_ctrl {
                if let Ok(dup) = sys::fcntl_dupfd_cloexec(dev.fd, 3) {
                    let mut rsig = Message::signal(&obj, IFACE_SESSION, "ResumeDevice");
                    rsig.signature = "uuh".to_string();
                    let mut enc = Encoder::new(Endian::Little);
                    enc.write_u32(dev.major);
                    enc.write_u32(dev.minor);
                    enc.write_fd(0);
                    rsig.body = enc.into_vec();
                    outbound.push((rsig, vec![dup]));
                }
            }
        }
        let sess_snap = self.sessions[target_idx].clone();
        self.write_session_state(&sess_snap);
        let uid = self.sessions[target_idx].uid;
        if let Some(u) = self.users.iter().find(|u| u.uid == uid).cloned() {
            self.write_user_state(&u);
        }
        emit_props_changed(&obj, IFACE_SESSION, |e| {
            e.write_dict_entry(|d| {
                d.write_str("Active");
                d.write_variant_bool(true);
            });
            e.write_dict_entry(|d| {
                d.write_str("State");
                d.write_variant_str("active");
            });
        }, outbound);
        true
    }

    #[cold]
    fn deactivate_session_idx(&mut self, idx: usize, outbound: &mut Vec<(Message, Vec<RawFd>)>) {
        self.sessions[idx].active = false;
        let obj = self.sessions[idx].object_path.clone();
        let has_ctrl = self.sessions[idx].controller.is_some();
        for dev in &mut self.sessions[idx].devices {
            dev.active = false;
            match dev.kind {
                DeviceKind::Drm => {
                    let _ = sys::ioctl_us(dev.fd, sys::DRM_IOCTL_DROP_MASTER, 0);
                }
                DeviceKind::Evdev => {
                    let _ = sys::ioctl_us(dev.fd, sys::EVIOCREVOKE, 0);
                }
            }
            if has_ctrl {
                let mut psig = Message::signal(&obj, IFACE_SESSION, "PauseDevice");
                psig.signature = "uus".to_string();
                let mut enc = Encoder::new(Endian::Little);
                enc.write_u32(dev.major);
                enc.write_u32(dev.minor);
                enc.write_str("pause");
                psig.body = enc.into_vec();
                outbound.push((psig, Vec::new()));
            }
        }
        let snap = self.sessions[idx].clone();
        self.write_session_state(&snap);
        let uid = self.sessions[idx].uid;
        if let Some(u) = self.users.iter().find(|u| u.uid == uid).cloned() {
            self.write_user_state(&u);
        }
        emit_props_changed(&obj, IFACE_SESSION, |e| {
            e.write_dict_entry(|d| {
                d.write_str("Active");
                d.write_variant_bool(false);
            });
            e.write_dict_entry(|d| {
                d.write_str("State");
                d.write_variant_str("online");
            });
        }, outbound);
    }

    #[cold]
    fn verify_device_on_seat(&self, major: u32, minor: u32, seat: &str) -> Result<DeviceKind, (&'static str, &'static str)> {
        if seat.is_empty() {
            return Err(("org.freedesktop.DBus.Error.AccessDenied", "session has no seat"));
        }
        let kind = match major {
            MAJOR_DRM => DeviceKind::Drm,
            MAJOR_INPUT => DeviceKind::Evdev,
            _ => return Err(("org.freedesktop.DBus.Error.AccessDenied", "device major not permitted for seat delegation")),
        };
        let sys_dev = format!("{}/dev/char/{major}:{minor}", self.cfg.sysfs_root);
        if sys::stat(sys_dev.as_bytes()).is_err() {
            return Err(("org.freedesktop.DBus.Error.InvalidArgs", "char device not present in sysfs"));
        }
        let uevent_path = format!("{sys_dev}/uevent");
        let uevent_raw = sys::read_file(uevent_path.as_bytes(), 8 * 1024).unwrap_or_default();
        let uevent_txt = core::str::from_utf8(&uevent_raw).unwrap_or("");
        let devname = uevent_txt
            .lines()
            .find_map(|l| l.strip_prefix("DEVNAME="))
            .map(str::trim)
            .unwrap_or("");
        let devname_ok = match kind {
            DeviceKind::Drm => devname
                .strip_prefix("dri/card")
                .is_some_and(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())),
            DeviceKind::Evdev => devname
                .strip_prefix("input/event")
                .is_some_and(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())),
        };
        if !devname_ok {
            return Err(("org.freedesktop.DBus.Error.AccessDenied", "device DEVNAME not permitted for seat delegation"));
        }

        let udev_file = format!("{}/data/c{major}:{minor}", self.cfg.udev_root);
        let Ok(buf) = sys::read_file(udev_file.as_bytes(), 64 * 1024) else {
            return Err(("org.freedesktop.DBus.Error.AccessDenied", "missing udev metadata for device"));
        };
        let Ok(txt) = core::str::from_utf8(&buf) else {
            return Err(("org.freedesktop.DBus.Error.AccessDenied", "invalid udev metadata"));
        };
        let mut has_seat_tag = false;
        let mut dev_seat = "seat0";
        for line in txt.lines() {
            if line == "G:seat"
                || line
                    .strip_prefix("E:TAGS=")
                    .is_some_and(|tags| tags.split(':').any(|t| t == "seat"))
            {
                has_seat_tag = true;
            }
            if let Some(v) = line.strip_prefix("E:ID_SEAT=") {
                if !v.trim().is_empty() {
                    dev_seat = v.trim();
                }
            }
        }
        if !has_seat_tag || dev_seat != seat {
            return Err(("org.freedesktop.DBus.Error.AccessDenied", "device not assigned to session seat"));
        }
        Ok(kind)
    }

    #[cold]
    fn find_session_idx_by_pid(&self, pid: u32) -> Option<usize> {
        if pid == 0 {
            return None;
        }
        let mut cur = pid;
        for _ in 0..32 {
            if let Some(idx) = self.sessions.iter().position(|s| s.leader == cur) {
                return Some(idx);
            }
            let Some(ppid) = read_ppid(cur) else { break };
            if ppid <= 1 || ppid == cur {
                break;
            }
            cur = ppid;
        }
        None
    }

    #[cold]
    fn find_user_idx_by_pid(&self, pid: u32) -> Option<usize> {
        if let Some(sidx) = self.find_session_idx_by_pid(pid) {
            let uid = self.sessions[sidx].uid;
            return self.users.iter().position(|u| u.uid == uid);
        }
        if let Some(uid) = read_proc_uid(pid) {
            return self.users.iter().position(|u| u.uid == uid);
        }
        None
    }

    #[cold]
    pub fn handle_message(
        &mut self,
        msg: &Message,
        in_fds: &[RawFd],
        caller_uid: u32,
        caller_pid: u32,
    ) -> Vec<(Message, Vec<RawFd>)> {
        let mut outbound = Vec::new();
        if msg.msg_type == MsgType::Signal {
            if msg.sender.as_deref() == Some(IFACE_DBUS)
                && msg.interface.as_deref() == Some(IFACE_DBUS)
                && msg.member.as_deref() == Some("NameOwnerChanged")
            {
                let mut dec = msg.decoder();
                if let (Ok(name), Ok(old_owner), Ok(new_owner)) = (dec.read_str(), dec.read_str(), dec.read_str()) {
                    if !old_owner.is_empty() && name == old_owner && new_owner.is_empty() {
                        self.sender_cache.retain(|(s, _, _)| s != old_owner);
                        self.release_controller_on_disconnect(old_owner);
                    }
                }
            }
            return outbound;
        }
        if msg.msg_type != MsgType::MethodCall {
            return outbound;
        }

        let path = msg.path.as_deref().unwrap_or("");
        let iface = msg.interface.as_deref().unwrap_or("");
        let member = msg.member.as_deref().unwrap_or("");

        if iface == IFACE_PEER {
            self.handle_peer(msg, member, &mut outbound);
            return outbound;
        }
        if iface == IFACE_INTROSPECT && member == "Introspect" {
            self.handle_introspect(msg, path, &mut outbound);
            return outbound;
        }

        if path == MANAGER_PATH {
            if iface == IFACE_PROPS {
                self.handle_manager_props(msg, member, &mut outbound);
            } else if iface.is_empty() || iface == IFACE_MANAGER {
                self.handle_manager_call(msg, member, in_fds, caller_uid, caller_pid, &mut outbound);
            } else {
                outbound.push((Message::error_reply(msg, "org.freedesktop.DBus.Error.UnknownInterface", iface), Vec::new()));
            }
            return outbound;
        }

        if let Some(seat_id) = path.strip_prefix("/org/freedesktop/login1/seat/") {
            if let Some(sidx) = self.seats.iter().position(|s| s.id == seat_id) {
                if iface == IFACE_PROPS {
                    self.handle_seat_props(msg, member, sidx, &mut outbound);
                } else if iface.is_empty() || iface == IFACE_SEAT {
                    self.handle_seat_call(msg, member, sidx, caller_uid, &mut outbound);
                } else {
                    outbound.push((Message::error_reply(msg, "org.freedesktop.DBus.Error.UnknownInterface", iface), Vec::new()));
                }
            } else {
                outbound.push((Message::error_reply(msg, "org.freedesktop.login1.NoSuchSeat", seat_id), Vec::new()));
            }
            return outbound;
        }

        if let Some(raw_sid) = path.strip_prefix("/org/freedesktop/login1/session/") {
            let idx = if raw_sid == "auto" || raw_sid == "self" {
                self.find_session_idx_by_pid(caller_pid)
            } else {
                self.sessions.iter().position(|s| s.id == raw_sid || s.object_path == path)
            };
            if let Some(sidx) = idx {
                if iface == IFACE_PROPS {
                    self.handle_session_props(msg, member, sidx, &mut outbound);
                } else if iface.is_empty() || iface == IFACE_SESSION {
                    self.handle_session_call(msg, member, sidx, caller_uid, &mut outbound);
                } else {
                    outbound.push((Message::error_reply(msg, "org.freedesktop.DBus.Error.UnknownInterface", iface), Vec::new()));
                }
            } else {
                outbound.push((Message::error_reply(msg, "org.freedesktop.login1.NoSuchSession", raw_sid), Vec::new()));
            }
            return outbound;
        }

        if let Some(raw_uid) = path.strip_prefix("/org/freedesktop/login1/user/") {
            let idx = if raw_uid == "self" {
                self.users.iter().position(|u| u.uid == caller_uid)
            } else if let Some(u_str) = raw_uid.strip_prefix('_') {
                u_str.parse::<u32>().ok().and_then(|u| self.users.iter().position(|x| x.uid == u))
            } else {
                None
            };
            if let Some(uidx) = idx {
                if iface == IFACE_PROPS {
                    self.handle_user_props(msg, member, uidx, &mut outbound);
                } else if iface.is_empty() || iface == IFACE_USER {
                    self.handle_user_call(msg, member, uidx, caller_uid, &mut outbound);
                } else {
                    outbound.push((Message::error_reply(msg, "org.freedesktop.DBus.Error.UnknownInterface", iface), Vec::new()));
                }
            } else {
                outbound.push((Message::error_reply(msg, "org.freedesktop.login1.NoSuchUser", raw_uid), Vec::new()));
            }
            return outbound;
        }

        outbound.push((Message::error_reply(msg, "org.freedesktop.DBus.Error.UnknownObject", path), Vec::new()));
        outbound
    }

    #[cold]
    fn release_controller_on_disconnect(&mut self, sender: &str) {
        for sess in &mut self.sessions {
            if sess.controller.as_deref() == Some(sender) {
                sess.controller = None;
                for dev in &sess.devices {
                    match dev.kind {
                        DeviceKind::Drm => {
                            let _ = sys::ioctl_us(dev.fd, sys::DRM_IOCTL_DROP_MASTER, 0);
                        }
                        DeviceKind::Evdev => {
                            let _ = sys::ioctl_us(dev.fd, sys::EVIOCREVOKE, 0);
                        }
                    }
                    sys::close_quiet(dev.fd);
                }
                sess.devices.clear();
            }
        }
    }

    #[cold]
    fn handle_peer(&self, msg: &Message, member: &str, outbound: &mut Vec<(Message, Vec<RawFd>)>) {
        match member {
            "Ping" => outbound.push((Message::method_return(msg), Vec::new())),
            "GetMachineId" => {
                let raw = sys::read_file(b"/etc/machine-id", 128).unwrap_or_default();
                let mid = core::str::from_utf8(&raw).unwrap_or("").trim();
                let mid = if mid.is_empty() { "00000000000000000000000000000000" } else { mid };
                let mut reply = Message::method_return(msg);
                reply.signature = "s".to_string();
                let mut enc = Encoder::new(Endian::Little);
                enc.write_str(mid);
                reply.body = enc.into_vec();
                outbound.push((reply, Vec::new()));
            }
            _ => outbound.push((Message::error_reply(msg, "org.freedesktop.DBus.Error.UnknownMethod", member), Vec::new())),
        }
    }

    #[cold]
    fn handle_introspect(&self, msg: &Message, path: &str, outbound: &mut Vec<(Message, Vec<RawFd>)>) {
        let xml = if path == MANAGER_PATH {
            INTROSPECT_MANAGER
        } else if path.starts_with("/org/freedesktop/login1/seat/") {
            INTROSPECT_SEAT
        } else if path.starts_with("/org/freedesktop/login1/session/") {
            INTROSPECT_SESSION
        } else {
            INTROSPECT_USER
        };
        let mut reply = Message::method_return(msg);
        reply.signature = "s".to_string();
        let mut enc = Encoder::new(Endian::Little);
        enc.write_str(xml);
        reply.body = enc.into_vec();
        outbound.push((reply, Vec::new()));
    }

    #[cold]
    fn handle_manager_call(
        &mut self,
        msg: &Message,
        member: &str,
        in_fds: &[RawFd],
        caller_uid: u32,
        caller_pid: u32,
        outbound: &mut Vec<(Message, Vec<RawFd>)>,
    ) {
        match member {
            "CreateSession" | "CreateSessionWithPIDFD" => {
                let with_pidfd = member == "CreateSessionWithPIDFD";
                if caller_uid != 0 {
                    outbound.push((Message::error_reply(msg, "org.freedesktop.DBus.Error.AccessDenied", "root required"), Vec::new()));
                    return;
                }
                let Ok(parsed) = parse_create_session(&mut msg.decoder(), with_pidfd, in_fds, caller_pid) else {
                    outbound.push((Message::error_reply(msg, "org.freedesktop.DBus.Error.InvalidArgs", "bad CreateSession args"), Vec::new()));
                    return;
                };
                self.exec_create_session(msg, parsed, outbound);
            }
            "ReleaseSession" => {
                let mut dec = msg.decoder();
                let Ok(sid) = dec.read_str() else {
                    outbound.push((Message::error_reply(msg, "org.freedesktop.DBus.Error.InvalidArgs", "bad id"), Vec::new()));
                    return;
                };
                let Some(sess_uid) = self.sessions.iter().find(|s| s.id == sid).map(|s| s.uid) else {
                    outbound.push((Message::error_reply(msg, "org.freedesktop.login1.NoSuchSession", sid), Vec::new()));
                    return;
                };
                if caller_uid != 0 && caller_uid != sess_uid {
                    outbound.push((Message::error_reply(msg, "org.freedesktop.DBus.Error.AccessDenied", "denied"), Vec::new()));
                    return;
                }
                self.close_session(sid, outbound);
                outbound.push((Message::method_return(msg), Vec::new()));
            }
            "TerminateSession" => {
                let mut dec = msg.decoder();
                let Ok(sid) = dec.read_str() else {
                    outbound.push((Message::error_reply(msg, "org.freedesktop.DBus.Error.InvalidArgs", "bad id"), Vec::new()));
                    return;
                };
                let owner_uid = self.sessions.iter().find(|s| s.id == sid).map(|s| s.uid);
                let Some(ouid) = owner_uid else {
                    outbound.push((Message::error_reply(msg, "org.freedesktop.login1.NoSuchSession", sid), Vec::new()));
                    return;
                };
                if caller_uid != 0 && caller_uid != ouid {
                    outbound.push((Message::error_reply(msg, "org.freedesktop.DBus.Error.AccessDenied", "denied"), Vec::new()));
                    return;
                }
                self.close_session(sid, outbound);
                outbound.push((Message::method_return(msg), Vec::new()));
            }
            "GetSession" => {
                let mut dec = msg.decoder();
                let Ok(sid) = dec.read_str() else {
                    outbound.push((Message::error_reply(msg, "org.freedesktop.DBus.Error.InvalidArgs", "bad id"), Vec::new()));
                    return;
                };
                let found = if sid == "auto" {
                    self.find_session_idx_by_pid(caller_pid).map(|i| self.sessions[i].object_path.clone())
                } else {
                    self.sessions.iter().find(|s| s.id == sid).map(|s| s.object_path.clone())
                };
                if let Some(op) = found {
                    outbound.push((reply_obj(msg, &op), Vec::new()));
                } else {
                    outbound.push((Message::error_reply(msg, "org.freedesktop.login1.NoSuchSession", sid), Vec::new()));
                }
            }
            "GetSessionByPID" => {
                let Ok(pid) = msg.decoder().read_u32() else {
                    outbound.push((Message::error_reply(msg, "org.freedesktop.DBus.Error.InvalidArgs", "bad pid"), Vec::new()));
                    return;
                };
                let target = if pid == 0 { caller_pid } else { pid };
                if let Some(idx) = self.find_session_idx_by_pid(target) {
                    outbound.push((reply_obj(msg, &self.sessions[idx].object_path), Vec::new()));
                } else {
                    outbound.push((Message::error_reply(msg, "org.freedesktop.login1.NoSuchSession", "no session for pid"), Vec::new()));
                }
            }
            "GetUser" => {
                let Ok(uid) = msg.decoder().read_u32() else {
                    outbound.push((Message::error_reply(msg, "org.freedesktop.DBus.Error.InvalidArgs", "bad uid"), Vec::new()));
                    return;
                };
                if let Some(u) = self.users.iter().find(|x| x.uid == uid) {
                    outbound.push((reply_obj(msg, &u.object_path), Vec::new()));
                } else {
                    outbound.push((Message::error_reply(msg, "org.freedesktop.login1.NoSuchUser", "no such user"), Vec::new()));
                }
            }
            "GetUserByPID" => {
                let Ok(pid) = msg.decoder().read_u32() else {
                    outbound.push((Message::error_reply(msg, "org.freedesktop.DBus.Error.InvalidArgs", "bad pid"), Vec::new()));
                    return;
                };
                let target = if pid == 0 { caller_pid } else { pid };
                if let Some(uidx) = self.find_user_idx_by_pid(target) {
                    outbound.push((reply_obj(msg, &self.users[uidx].object_path), Vec::new()));
                } else {
                    outbound.push((Message::error_reply(msg, "org.freedesktop.login1.NoSuchUser", "no user for pid"), Vec::new()));
                }
            }
            "GetSeat" => {
                let Ok(seat) = msg.decoder().read_str() else {
                    outbound.push((Message::error_reply(msg, "org.freedesktop.DBus.Error.InvalidArgs", "bad seat"), Vec::new()));
                    return;
                };
                let target = if seat == "auto" { "seat0" } else { seat };
                if let Some(s) = self.seats.iter().find(|x| x.id == target) {
                    outbound.push((reply_obj(msg, &s.object_path), Vec::new()));
                } else {
                    outbound.push((Message::error_reply(msg, "org.freedesktop.login1.NoSuchSeat", seat), Vec::new()));
                }
            }
            "ListSessions" => {
                let mut reply = Message::method_return(msg);
                reply.signature = "a(susso)".to_string();
                let mut enc = Encoder::new(Endian::Little);
                enc.write_array(8, |a| {
                    for s in &self.sessions {
                        a.write_struct(|st| {
                            st.write_str(&s.id);
                            st.write_u32(s.uid);
                            st.write_str(&s.user_name);
                            st.write_str(&s.seat);
                            st.write_object_path(&s.object_path);
                        });
                    }
                });
                reply.body = enc.into_vec();
                outbound.push((reply, Vec::new()));
            }
            "ListUsers" => {
                let mut reply = Message::method_return(msg);
                reply.signature = "a(uso)".to_string();
                let mut enc = Encoder::new(Endian::Little);
                enc.write_array(8, |a| {
                    for u in &self.users {
                        a.write_struct(|st| {
                            st.write_u32(u.uid);
                            st.write_str(&u.name);
                            st.write_object_path(&u.object_path);
                        });
                    }
                });
                reply.body = enc.into_vec();
                outbound.push((reply, Vec::new()));
            }
            "ListSeats" => {
                let mut reply = Message::method_return(msg);
                reply.signature = "a(so)".to_string();
                let mut enc = Encoder::new(Endian::Little);
                enc.write_array(8, |a| {
                    for s in &self.seats {
                        a.write_struct(|st| {
                            st.write_str(&s.id);
                            st.write_object_path(&s.object_path);
                        });
                    }
                });
                reply.body = enc.into_vec();
                outbound.push((reply, Vec::new()));
            }
            "ListInhibitors" => {
                let mut reply = Message::method_return(msg);
                reply.signature = "a(ssssuu)".to_string();
                let mut enc = Encoder::new(Endian::Little);
                enc.write_array(8, |a| {
                    for inh in &self.inhibitors {
                        a.write_struct(|st| {
                            st.write_str(&inh.what);
                            st.write_str(&inh.who);
                            st.write_str(&inh.why);
                            st.write_str(&inh.mode);
                            st.write_u32(inh.uid);
                            st.write_u32(inh.pid);
                        });
                    }
                });
                reply.body = enc.into_vec();
                outbound.push((reply, Vec::new()));
            }
            "ActivateSession" => {
                let Ok(sid) = msg.decoder().read_str() else {
                    outbound.push((Message::error_reply(msg, "org.freedesktop.DBus.Error.InvalidArgs", "bad id"), Vec::new()));
                    return;
                };
                let Some(sess_uid) = self.sessions.iter().find(|s| s.id == sid).map(|s| s.uid) else {
                    outbound.push((Message::error_reply(msg, "org.freedesktop.login1.NoSuchSession", sid), Vec::new()));
                    return;
                };
                if caller_uid != 0 && caller_uid != sess_uid {
                    outbound.push((Message::error_reply(msg, "org.freedesktop.DBus.Error.AccessDenied", "denied"), Vec::new()));
                    return;
                }
                self.activate_session_inner(sid, outbound);
                outbound.push((Message::method_return(msg), Vec::new()));
            }
            "ActivateSessionOnSeat" => {
                let mut dec = msg.decoder();
                let (Ok(sid), Ok(seat)) = (dec.read_str(), dec.read_str()) else {
                    outbound.push((Message::error_reply(msg, "org.freedesktop.DBus.Error.InvalidArgs", "bad args"), Vec::new()));
                    return;
                };
                let Some(sess_uid) = self.sessions.iter().find(|s| s.id == sid && s.seat == seat).map(|s| s.uid) else {
                    outbound.push((Message::error_reply(msg, "org.freedesktop.login1.NoSuchSession", sid), Vec::new()));
                    return;
                };
                if caller_uid != 0 && caller_uid != sess_uid {
                    outbound.push((Message::error_reply(msg, "org.freedesktop.DBus.Error.AccessDenied", "denied"), Vec::new()));
                    return;
                }
                self.activate_session_inner(sid, outbound);
                outbound.push((Message::method_return(msg), Vec::new()));
            }
            "LockSession" | "UnlockSession" => {
                let lock = member == "LockSession";
                let Ok(sid) = msg.decoder().read_str() else {
                    outbound.push((Message::error_reply(msg, "org.freedesktop.DBus.Error.InvalidArgs", "bad id"), Vec::new()));
                    return;
                };
                let Some(idx) = self.sessions.iter().position(|s| s.id == sid) else {
                    outbound.push((Message::error_reply(msg, "org.freedesktop.login1.NoSuchSession", sid), Vec::new()));
                    return;
                };
                if caller_uid != 0 && caller_uid != self.sessions[idx].uid {
                    outbound.push((Message::error_reply(msg, "org.freedesktop.DBus.Error.AccessDenied", "denied"), Vec::new()));
                    return;
                }
                self.sessions[idx].locked = lock;
                outbound.push((Message::signal(&self.sessions[idx].object_path, IFACE_SESSION, if lock { "Lock" } else { "Unlock" }), Vec::new()));
                outbound.push((Message::method_return(msg), Vec::new()));
            }
            "LockSessions" | "UnlockSessions" => {
                if caller_uid != 0 {
                    outbound.push((Message::error_reply(msg, "org.freedesktop.DBus.Error.AccessDenied", "root required"), Vec::new()));
                    return;
                }
                let lock = member == "LockSessions";
                for sess in &mut self.sessions {
                    sess.locked = lock;
                    outbound.push((Message::signal(&sess.object_path, IFACE_SESSION, if lock { "Lock" } else { "Unlock" }), Vec::new()));
                }
                outbound.push((Message::method_return(msg), Vec::new()));
            }
            "SetUserLinger" => {
                let mut dec = msg.decoder();
                let (Ok(uid), Ok(linger), Ok(_interactive)) = (dec.read_u32(), dec.read_bool(), dec.read_bool()) else {
                    outbound.push((Message::error_reply(msg, "org.freedesktop.DBus.Error.InvalidArgs", "bad args"), Vec::new()));
                    return;
                };
                if caller_uid != 0 && caller_uid != uid {
                    outbound.push((Message::error_reply(msg, "org.freedesktop.DBus.Error.AccessDenied", "denied"), Vec::new()));
                    return;
                }
                if let Some(u) = self.users.iter_mut().find(|u| u.uid == uid) {
                    u.linger = linger;
                }
                outbound.push((Message::method_return(msg), Vec::new()));
            }
            "KillSession" => {
                let mut dec = msg.decoder();
                let (Ok(sid), Ok(who), Ok(sig)) = (dec.read_str(), dec.read_str(), dec.read_i32()) else {
                    outbound.push((Message::error_reply(msg, "org.freedesktop.DBus.Error.InvalidArgs", "bad args"), Vec::new()));
                    return;
                };
                let Some(sess) = self.sessions.iter().find(|s| s.id == sid) else {
                    outbound.push((Message::error_reply(msg, "org.freedesktop.login1.NoSuchSession", sid), Vec::new()));
                    return;
                };
                if caller_uid != 0 && caller_uid != sess.uid {
                    outbound.push((Message::error_reply(msg, "org.freedesktop.DBus.Error.AccessDenied", "denied"), Vec::new()));
                    return;
                }
                if who != "all" && sess.leader > 1 {
                    let _ = sys::kill(sess.leader as i32, sig);
                } else if sess.leader > 1 {
                    let _ = sys::kill_group(sess.leader as i32, sig);
                }
                outbound.push((Message::method_return(msg), Vec::new()));
            }
            "CanPowerOff" | "CanReboot" | "CanHalt" | "CanSuspend" => {
                let blocked = self.has_block_inhibitor(if member == "CanSuspend" { "sleep" } else { "shutdown" });
                let ans = if blocked { "challenge" } else { "yes" };
                outbound.push((reply_str(msg, ans), Vec::new()));
            }
            "CanHibernate" | "CanHybridSleep" | "CanSuspendThenHibernate" => {
                outbound.push((reply_str(msg, "no"), Vec::new()));
            }
            "PowerOff" | "PowerOffWithFlags" | "Reboot" | "RebootWithFlags" | "Halt" | "HaltWithFlags" => {
                if !self.can_power_action(caller_uid) {
                    outbound.push((Message::error_reply(msg, "org.freedesktop.DBus.Error.AccessDenied", "denied"), Vec::new()));
                    return;
                }
                let action = if member.starts_with("PowerOff") {
                    "poweroff"
                } else if member.starts_with("Reboot") {
                    "reboot"
                } else {
                    "halt"
                };
                if caller_uid != 0 && self.has_block_inhibitor("shutdown") {
                    outbound.push((Message::error_reply(msg, "org.freedesktop.login1.OperationInProgress", "shutdown inhibited"), Vec::new()));
                    return;
                }
                self.preparing_shutdown = true;
                let mut sig = Message::signal(MANAGER_PATH, IFACE_MANAGER, "PrepareForShutdown");
                sig.signature = "b".to_string();
                let mut enc = Encoder::new(Endian::Little);
                enc.write_bool(true);
                sig.body = enc.into_vec();
                outbound.push((sig, Vec::new()));
                self.pending_power_action = Some(action);
                outbound.push((Message::method_return(msg), Vec::new()));
            }
            "Suspend" | "SuspendWithFlags" => {
                if !self.can_power_action(caller_uid) {
                    outbound.push((Message::error_reply(msg, "org.freedesktop.DBus.Error.AccessDenied", "denied"), Vec::new()));
                    return;
                }
                if caller_uid != 0 && self.has_block_inhibitor("sleep") {
                    outbound.push((Message::error_reply(msg, "org.freedesktop.login1.OperationInProgress", "sleep inhibited"), Vec::new()));
                    return;
                }
                let mut s1 = Message::signal(MANAGER_PATH, IFACE_MANAGER, "PrepareForSleep");
                s1.signature = "b".to_string();
                let mut enc = Encoder::new(Endian::Little);
                enc.write_bool(true);
                s1.body = enc.into_vec();
                outbound.push((s1, Vec::new()));
                if let Ok(fd) = sys::open(b"/sys/power/state", sys::o::WRONLY | sys::o::CLOEXEC, 0) {
                    let _ = sys::write_all(fd, b"mem");
                    sys::close_quiet(fd);
                }
                let mut s2 = Message::signal(MANAGER_PATH, IFACE_MANAGER, "PrepareForSleep");
                s2.signature = "b".to_string();
                let mut enc2 = Encoder::new(Endian::Little);
                enc2.write_bool(false);
                s2.body = enc2.into_vec();
                outbound.push((s2, Vec::new()));
                outbound.push((Message::method_return(msg), Vec::new()));
            }
            "Inhibit" => {
                let mut dec = msg.decoder();
                let (Ok(what), Ok(who), Ok(why), Ok(mode)) = (dec.read_str(), dec.read_str(), dec.read_str(), dec.read_str()) else {
                    outbound.push((Message::error_reply(msg, "org.freedesktop.DBus.Error.InvalidArgs", "bad Inhibit args"), Vec::new()));
                    return;
                };
                if what.is_empty()
                    || what.len() > 256
                    || who.len() > 256
                    || why.len() > 256
                    || (mode != "block" && mode != "delay")
                    || !is_valid_inhibit_what(what)
                {
                    outbound.push((Message::error_reply(msg, "org.freedesktop.DBus.Error.InvalidArgs", "invalid what/mode"), Vec::new()));
                    return;
                }
                if self.inhibitors.len() >= 256
                    || self.inhibitors.iter().filter(|i| i.uid == caller_uid).count() >= 16
                {
                    outbound.push((Message::error_reply(msg, "org.freedesktop.DBus.Error.LimitsExceeded", "inhibitor limit reached"), Vec::new()));
                    return;
                }
                let Ok([rfd, wfd]) = sys::pipe2() else {
                    outbound.push((Message::error_reply(msg, "org.freedesktop.DBus.Error.Failed", "pipe2 failed"), Vec::new()));
                    return;
                };
                let lock_id = self.next_inhibit_num;
                self.next_inhibit_num = self.next_inhibit_num.wrapping_add(1);
                if !self.register_epfd(rfd, sys::EPOLIN, TAG_INHIBIT | (lock_id & ID_MASK)) {
                    sys::close_quiet(rfd);
                    sys::close_quiet(wfd);
                    outbound.push((Message::error_reply(msg, "org.freedesktop.DBus.Error.Failed", "epoll add failed"), Vec::new()));
                    return;
                }
                self.inhibitors.push(InhibitLock {
                    id: lock_id,
                    what: what.to_string(),
                    who: who.to_string(),
                    why: why.to_string(),
                    mode: mode.to_string(),
                    uid: caller_uid,
                    pid: caller_pid,
                    sender: msg.sender.clone().unwrap_or_default(),
                    read_fd: rfd,
                });
                let mut reply = Message::method_return(msg);
                reply.signature = "h".to_string();
                let mut enc = Encoder::new(Endian::Little);
                enc.write_fd(0);
                reply.body = enc.into_vec();
                outbound.push((reply, vec![wfd]));
            }
            _ => {
                outbound.push((Message::error_reply(msg, "org.freedesktop.DBus.Error.UnknownMethod", member), Vec::new()));
            }
        }
    }

    #[cold]
    fn can_power_action(&self, caller_uid: u32) -> bool {
        if caller_uid == 0 {
            return true;
        }
        if caller_uid == u32::MAX {
            return false;
        }
        let has_active_local = self
            .sessions
            .iter()
            .any(|s| s.uid == caller_uid && !s.remote && s.active && s.seat == "seat0");
        let other_nonroot = self
            .sessions
            .iter()
            .any(|s| s.uid != 0 && s.uid != caller_uid);
        has_active_local && !other_nonroot
    }

    #[cold]
    fn has_block_inhibitor(&self, kind: &str) -> bool {
        self.inhibitors
            .iter()
            .any(|i| i.mode == "block" && i.what.split(':').any(|w| w == kind))
    }
}

#[cold]
fn is_valid_inhibit_what(what: &str) -> bool {
    const VALID: &[&str] = &[
        "shutdown",
        "sleep",
        "idle",
        "handle-power-key",
        "handle-suspend-key",
        "handle-hibernate-key",
        "handle-lid-switch",
        "handle-reboot-key",
    ];
    !what.is_empty() && what.split(':').all(|tok| VALID.contains(&tok))
}

impl LogindState {

    #[cold]
    fn exec_create_session(&mut self, msg: &Message, p: CreateSessionArgs, outbound: &mut Vec<(Message, Vec<RawFd>)>) {
        self.ensure_state_dirs();
        let (user_name, gid, home, groups) = self.resolve_uid_info(p.uid);
        let runtime_path = format!("{}/{}", self.cfg.user_runtime_root, p.uid);
        let existing_user = self.users.iter().any(|u| u.uid == p.uid);
        if !existing_user {
            if let Err(err_msg) = self.ensure_runtime_dir(p.uid, gid, &runtime_path) {
                outbound.push((Message::error_reply(msg, "org.freedesktop.DBus.Error.Failed", err_msg), Vec::new()));
                return;
            }
        }

        let num_id = self.next_session_num;
        self.next_session_num = self.next_session_num.wrapping_add(1);
        let sid = format!("s{num_id}");
        let obj = format!("/org/freedesktop/login1/session/{sid}");

        let user_obj = format!("/org/freedesktop/login1/user/_{}", p.uid);
        let now_real_us = (sys::clock_gettime_ns(sys::CLOCK_REALTIME).unwrap_or(0) / 1000) as u64;
        let now_mono_us = (sys::clock_gettime_ns(sys::CLOCK_MONOTONIC).unwrap_or(0) / 1000) as u64;

        let seat = if p.seat.is_empty() && !p.remote { "seat0" } else { p.seat.as_str() };
        let vtnr = if p.vtnr > 0 { p.vtnr } else { parse_tty_vtnr(&p.tty).unwrap_or(0) };

        let (fifo_path, rfd, wfd) = self.create_session_fifo(&sid);
        if wfd < 0 {
            if rfd >= 0 {
                sys::close_quiet(rfd);
            }
            outbound.push((Message::error_reply(msg, "org.freedesktop.DBus.Error.Failed", "cannot allocate session fifo"), Vec::new()));
            return;
        }
        let _ = self.register_epfd(rfd, sys::EPOLIN, TAG_SESSION_FIFO | (num_id & ID_MASK));

        let pidfd = if p.leader > 1 {
            sys::pidfd_open(p.leader as i32, 0).unwrap_or(-1)
        } else {
            -1
        };
        if pidfd >= 0 {
            let _ = self.register_epfd(pidfd, sys::EPOLIN, TAG_SESSION_PIDFD | (num_id & ID_MASK));
        }

        let is_first_for_user;
        if let Some(u) = self.users.iter_mut().find(|u| u.uid == p.uid) {
            is_first_for_user = false;
            u.sessions.push(sid.clone());
        } else {
            is_first_for_user = true;
            let mut u = UserState {
                uid: p.uid,
                gid,
                name: user_name.clone(),
                home: home.clone(),
                groups: groups.clone(),
                runtime_path: runtime_path.clone(),
                object_path: user_obj.clone(),
                sessions: vec![sid.clone()],
                timestamp_us: now_real_us,
                timestamp_mono_us: now_mono_us,
                user_manager_pid: None,
                linger: false,
            };
            u.user_manager_pid = self.spawn_user_manager(&u);
            self.users.push(u);

            let mut usig = Message::signal(MANAGER_PATH, IFACE_MANAGER, "UserNew");
            usig.signature = "uo".to_string();
            let mut enc = Encoder::new(Endian::Little);
            enc.write_u32(p.uid);
            enc.write_object_path(&user_obj);
            usig.body = enc.into_vec();
            outbound.push((usig, Vec::new()));
        }

        let sess = Session {
            num_id,
            id: sid.clone(),
            object_path: obj.clone(),
            uid: p.uid,
            gid,
            user_name,
            leader: p.leader,
            service: p.service,
            session_type: if p.session_type.is_empty() { "unspecified".to_string() } else { p.session_type },
            class: if p.class.is_empty() { "user".to_string() } else { p.class },
            desktop: p.desktop,
            seat: seat.to_string(),
            vtnr,
            tty: p.tty,
            display: p.display,
            remote: p.remote,
            remote_user: p.remote_user,
            remote_host: p.remote_host,
            active: seat.is_empty(),
            locked: false,
            idle_hint: false,
            idle_since_us: 0,
            timestamp_us: now_real_us,
            timestamp_mono_us: now_mono_us,
            controller: None,
            devices: Vec::new(),
            fifo_path,
            fifo_read_fd: rfd,
            pidfd,
        };
        let should_activate = !seat.is_empty();
        self.sessions.push(sess);

        if !seat.is_empty() {
            if let Some(sidx) = self.seats.iter().position(|st| st.id == seat) {
                self.seats[sidx].sessions.push(sid.clone());
                let st_snap = self.seats[sidx].clone();
                self.write_seat_state(&st_snap);
            }
        }
        if should_activate {
            self.activate_session_inner(&sid, outbound);
        } else if let Some(s) = self.sessions.iter().find(|s| s.id == sid).cloned() {
            self.write_session_state(&s);
        }
        if is_first_for_user || self.users.iter().any(|u| u.uid == p.uid) {
            if let Some(u) = self.users.iter().find(|u| u.uid == p.uid).cloned() {
                self.write_user_state(&u);
            }
        }

        let mut ssig = Message::signal(MANAGER_PATH, IFACE_MANAGER, "SessionNew");
        ssig.signature = "so".to_string();
        let mut senc = Encoder::new(Endian::Little);
        senc.write_str(&sid);
        senc.write_object_path(&obj);
        ssig.body = senc.into_vec();
        outbound.push((ssig, Vec::new()));

        let mut reply = Message::method_return(msg);
        reply.signature = "soshusub".to_string();
        let mut enc = Encoder::new(Endian::Little);
        enc.write_str(&sid);
        enc.write_object_path(&obj);
        enc.write_str(&runtime_path);
        enc.write_fd(0);
        enc.write_u32(p.uid);
        enc.write_str(seat);
        enc.write_u32(vtnr);
        enc.write_bool(false);
        reply.body = enc.into_vec();
        outbound.push((reply, vec![wfd]));
    }

    #[cold]
    fn handle_seat_call(&mut self, msg: &Message, member: &str, sidx: usize, caller_uid: u32, outbound: &mut Vec<(Message, Vec<RawFd>)>) {
        match member {
            "ActivateSession" => {
                let Ok(sid) = msg.decoder().read_str() else {
                    outbound.push((Message::error_reply(msg, "org.freedesktop.DBus.Error.InvalidArgs", "bad id"), Vec::new()));
                    return;
                };
                if !self.seats[sidx].sessions.iter().any(|s| s == sid) {
                    outbound.push((Message::error_reply(msg, "org.freedesktop.login1.NoSuchSession", sid), Vec::new()));
                    return;
                }
                let Some(sess_uid) = self.sessions.iter().find(|s| s.id == sid).map(|s| s.uid) else {
                    outbound.push((Message::error_reply(msg, "org.freedesktop.login1.NoSuchSession", sid), Vec::new()));
                    return;
                };
                if caller_uid != 0 && caller_uid != sess_uid {
                    outbound.push((Message::error_reply(msg, "org.freedesktop.DBus.Error.AccessDenied", "denied"), Vec::new()));
                    return;
                }
                self.activate_session_inner(sid, outbound);
                outbound.push((Message::method_return(msg), Vec::new()));
            }
            "SwitchTo" => {
                if caller_uid != 0 {
                    outbound.push((Message::error_reply(msg, "org.freedesktop.DBus.Error.AccessDenied", "root required"), Vec::new()));
                    return;
                }
                let Ok(vtnr) = msg.decoder().read_u32() else {
                    outbound.push((Message::error_reply(msg, "org.freedesktop.DBus.Error.InvalidArgs", "bad vtnr"), Vec::new()));
                    return;
                };
                let seat_id = self.seats[sidx].id.clone();
                if let Some(target_sid) = self.sessions.iter().find(|s| s.seat == seat_id && s.vtnr == vtnr).map(|s| s.id.clone()) {
                    self.activate_session_inner(&target_sid, outbound);
                } else if vtnr > 0 {
                    if let Ok(vtfd) = sys::open(b"/dev/tty0", sys::o::RDWR | sys::o::NOCTTY | sys::o::CLOEXEC, 0) {
                        let _ = sys::ioctl_us(vtfd, sys::VT_ACTIVATE, vtnr as usize);
                        sys::close_quiet(vtfd);
                    }
                }
                outbound.push((Message::method_return(msg), Vec::new()));
            }
            "Terminate" => {
                if caller_uid != 0 {
                    outbound.push((Message::error_reply(msg, "org.freedesktop.DBus.Error.AccessDenied", "root required"), Vec::new()));
                    return;
                }
                let sids = self.seats[sidx].sessions.clone();
                for sid in sids {
                    self.close_session(&sid, outbound);
                }
                outbound.push((Message::method_return(msg), Vec::new()));
            }
            _ => outbound.push((Message::error_reply(msg, "org.freedesktop.DBus.Error.UnknownMethod", member), Vec::new())),
        }
    }

    #[cold]
    fn handle_session_call(
        &mut self,
        msg: &Message,
        member: &str,
        sidx: usize,
        caller_uid: u32,
        outbound: &mut Vec<(Message, Vec<RawFd>)>,
    ) {
        let sender = msg.sender.as_deref().unwrap_or("");
        match member {
            "TakeControl" => {
                let Ok(force) = msg.decoder().read_bool() else {
                    outbound.push((Message::error_reply(msg, "org.freedesktop.DBus.Error.InvalidArgs", "bad bool"), Vec::new()));
                    return;
                };
                let sess_uid = self.sessions[sidx].uid;
                if caller_uid != 0 && caller_uid != sess_uid {
                    outbound.push((Message::error_reply(msg, "org.freedesktop.DBus.Error.AccessDenied", "denied"), Vec::new()));
                    return;
                }
                if force && caller_uid != 0 {
                    outbound.push((Message::error_reply(msg, "org.freedesktop.DBus.Error.AccessDenied", "force TakeControl requires root"), Vec::new()));
                    return;
                }
                if let Some(ref cur) = self.sessions[sidx].controller {
                    if cur != sender {
                        if !force {
                            outbound.push((Message::error_reply(msg, "org.freedesktop.login1.ControllerAlreadyPresent", "controller present"), Vec::new()));
                            return;
                        }
                        let obj = self.sessions[sidx].object_path.clone();
                        let old_devs = core::mem::take(&mut self.sessions[sidx].devices);
                        for dev in old_devs {
                            match dev.kind {
                                DeviceKind::Drm => {
                                    let _ = sys::ioctl_us(dev.fd, sys::DRM_IOCTL_DROP_MASTER, 0);
                                }
                                DeviceKind::Evdev => {
                                    let _ = sys::ioctl_us(dev.fd, sys::EVIOCREVOKE, 0);
                                }
                            }
                            sys::close_quiet(dev.fd);
                            let mut psig = Message::signal(&obj, IFACE_SESSION, "PauseDevice");
                            psig.signature = "uus".to_string();
                            let mut enc = Encoder::new(Endian::Little);
                            enc.write_u32(dev.major);
                            enc.write_u32(dev.minor);
                            enc.write_str("force");
                            psig.body = enc.into_vec();
                            outbound.push((psig, Vec::new()));
                        }
                    }
                }
                self.sessions[sidx].controller = Some(sender.to_string());
                outbound.push((Message::method_return(msg), Vec::new()));
            }
            "ReleaseControl" => {
                if self.sessions[sidx].controller.as_deref() != Some(sender) && caller_uid != 0 {
                    outbound.push((Message::error_reply(msg, "org.freedesktop.login1.NotController", "not controller"), Vec::new()));
                    return;
                }
                self.sessions[sidx].controller = None;
                for dev in &self.sessions[sidx].devices {
                    match dev.kind {
                        DeviceKind::Drm => {
                            let _ = sys::ioctl_us(dev.fd, sys::DRM_IOCTL_DROP_MASTER, 0);
                        }
                        DeviceKind::Evdev => {
                            let _ = sys::ioctl_us(dev.fd, sys::EVIOCREVOKE, 0);
                        }
                    }
                    sys::close_quiet(dev.fd);
                }
                self.sessions[sidx].devices.clear();
                outbound.push((Message::method_return(msg), Vec::new()));
            }
            "TakeDevice" => {
                let mut dec = msg.decoder();
                let (Ok(major), Ok(minor)) = (dec.read_u32(), dec.read_u32()) else {
                    outbound.push((Message::error_reply(msg, "org.freedesktop.DBus.Error.InvalidArgs", "bad major/minor"), Vec::new()));
                    return;
                };
                if self.sessions[sidx].controller.as_deref() != Some(sender) {
                    outbound.push((Message::error_reply(msg, "org.freedesktop.login1.NotController", "caller is not session controller"), Vec::new()));
                    return;
                }
                let seat = self.sessions[sidx].seat.clone();
                let kind = match self.verify_device_on_seat(major, minor, &seat) {
                    Ok(k) => k,
                    Err((ename, emsg)) => {
                        outbound.push((Message::error_reply(msg, ename, emsg), Vec::new()));
                        return;
                    }
                };
                let active = self.sessions[sidx].active;
                if let Some(pos) = self.sessions[sidx].devices.iter().position(|d| d.major == major && d.minor == minor) {
                    if self.sessions[sidx].devices[pos].active == active {
                        let Ok(dup) = sys::fcntl_dupfd_cloexec(self.sessions[sidx].devices[pos].fd, 3) else {
                            outbound.push((Message::error_reply(msg, "org.freedesktop.DBus.Error.Failed", "dup failed"), Vec::new()));
                            return;
                        };
                        let mut reply = Message::method_return(msg);
                        reply.signature = "hb".to_string();
                        let mut enc = Encoder::new(Endian::Little);
                        enc.write_fd(0);
                        enc.write_bool(!active);
                        reply.body = enc.into_vec();
                        outbound.push((reply, vec![dup]));
                        return;
                    }
                    let old = self.sessions[sidx].devices.remove(pos);
                    match old.kind {
                        DeviceKind::Drm => {
                            let _ = sys::ioctl_us(old.fd, sys::DRM_IOCTL_DROP_MASTER, 0);
                        }
                        DeviceKind::Evdev => {
                            let _ = sys::ioctl_us(old.fd, sys::EVIOCREVOKE, 0);
                        }
                    }
                    sys::close_quiet(old.fd);
                }
                let dev_path = format!("{}/char/{major}:{minor}", self.cfg.dev_root);
                let Ok(fd) = sys::open(dev_path.as_bytes(), sys::o::RDWR | sys::o::NONBLOCK | sys::o::CLOEXEC, 0) else {
                    outbound.push((Message::error_reply(msg, "org.freedesktop.DBus.Error.FileNotFound", "cannot open device"), Vec::new()));
                    return;
                };
                let Ok(st) = sys::fstat(fd) else {
                    sys::close_quiet(fd);
                    outbound.push((Message::error_reply(msg, "org.freedesktop.DBus.Error.Failed", "fstat failed"), Vec::new()));
                    return;
                };
                if !st.is_char() || sys::major(st.rdev) != major || sys::minor(st.rdev) != minor {
                    sys::close_quiet(fd);
                    outbound.push((Message::error_reply(msg, "org.freedesktop.DBus.Error.InvalidArgs", "device major/minor mismatch"), Vec::new()));
                    return;
                }
                match kind {
                    DeviceKind::Drm => {
                        let req = if active { sys::DRM_IOCTL_SET_MASTER } else { sys::DRM_IOCTL_DROP_MASTER };
                        if sys::ioctl_us(fd, req, 0).is_err() && active {
                            sys::close_quiet(fd);
                            outbound.push((Message::error_reply(msg, "org.freedesktop.DBus.Error.AccessDenied", "DRM_IOCTL_SET_MASTER failed"), Vec::new()));
                            return;
                        }
                    }
                    DeviceKind::Evdev => {
                        if !active && sys::ioctl_us(fd, sys::EVIOCREVOKE, 0).is_err() {
                            sys::close_quiet(fd);
                            outbound.push((Message::error_reply(msg, "org.freedesktop.DBus.Error.AccessDenied", "session inactive and EVIOCREVOKE failed"), Vec::new()));
                            return;
                        }
                    }
                }
                let Ok(dup) = sys::fcntl_dupfd_cloexec(fd, 3) else {
                    sys::close_quiet(fd);
                    outbound.push((Message::error_reply(msg, "org.freedesktop.DBus.Error.Failed", "dup failed"), Vec::new()));
                    return;
                };
                self.sessions[sidx].devices.push(DeviceGrant { major, minor, kind, fd, active });
                let mut reply = Message::method_return(msg);
                reply.signature = "hb".to_string();
                let mut enc = Encoder::new(Endian::Little);
                enc.write_fd(0);
                enc.write_bool(!active);
                reply.body = enc.into_vec();
                outbound.push((reply, vec![dup]));
            }
            "ReleaseDevice" => {
                let mut dec = msg.decoder();
                let (Ok(major), Ok(minor)) = (dec.read_u32(), dec.read_u32()) else {
                    outbound.push((Message::error_reply(msg, "org.freedesktop.DBus.Error.InvalidArgs", "bad major/minor"), Vec::new()));
                    return;
                };
                if self.sessions[sidx].controller.as_deref() != Some(sender) {
                    outbound.push((Message::error_reply(msg, "org.freedesktop.login1.NotController", "not controller"), Vec::new()));
                    return;
                }
                if let Some(pos) = self.sessions[sidx].devices.iter().position(|d| d.major == major && d.minor == minor) {
                    let dev = self.sessions[sidx].devices.remove(pos);
                    match dev.kind {
                        DeviceKind::Drm => {
                            let _ = sys::ioctl_us(dev.fd, sys::DRM_IOCTL_DROP_MASTER, 0);
                        }
                        DeviceKind::Evdev => {
                            let _ = sys::ioctl_us(dev.fd, sys::EVIOCREVOKE, 0);
                        }
                    }
                    sys::close_quiet(dev.fd);
                }
                outbound.push((Message::method_return(msg), Vec::new()));
            }
            "PauseDeviceComplete" => {
                if self.sessions[sidx].controller.as_deref() != Some(sender) {
                    outbound.push((Message::error_reply(msg, "org.freedesktop.login1.NotController", "not controller"), Vec::new()));
                    return;
                }
                let mut dec = msg.decoder();
                let _ = (dec.read_u32(), dec.read_u32());
                outbound.push((Message::method_return(msg), Vec::new()));
            }
            "Activate" => {
                if caller_uid != 0 && caller_uid != self.sessions[sidx].uid {
                    outbound.push((Message::error_reply(msg, "org.freedesktop.DBus.Error.AccessDenied", "denied"), Vec::new()));
                    return;
                }
                let sid = self.sessions[sidx].id.clone();
                self.activate_session_inner(&sid, outbound);
                outbound.push((Message::method_return(msg), Vec::new()));
            }
            "Lock" | "Unlock" => {
                if caller_uid != 0 && caller_uid != self.sessions[sidx].uid {
                    outbound.push((Message::error_reply(msg, "org.freedesktop.DBus.Error.AccessDenied", "denied"), Vec::new()));
                    return;
                }
                let lock = member == "Lock";
                self.sessions[sidx].locked = lock;
                outbound.push((Message::signal(&self.sessions[sidx].object_path, IFACE_SESSION, member), Vec::new()));
                outbound.push((Message::method_return(msg), Vec::new()));
            }
            "SetType" => {
                if caller_uid != 0 && caller_uid != self.sessions[sidx].uid {
                    outbound.push((Message::error_reply(msg, "org.freedesktop.DBus.Error.AccessDenied", "denied"), Vec::new()));
                    return;
                }
                let Ok(t) = msg.decoder().read_str() else {
                    outbound.push((Message::error_reply(msg, "org.freedesktop.DBus.Error.InvalidArgs", "bad type"), Vec::new()));
                    return;
                };
                if t.is_empty()
                    || t.len() > 64
                    || !t.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
                {
                    outbound.push((Message::error_reply(msg, "org.freedesktop.DBus.Error.InvalidArgs", "invalid session type"), Vec::new()));
                    return;
                }
                self.sessions[sidx].session_type = t.to_string();
                let snap = self.sessions[sidx].clone();
                self.write_session_state(&snap);
                outbound.push((Message::method_return(msg), Vec::new()));
            }
            "SetIdleHint" => {
                if caller_uid != 0 && caller_uid != self.sessions[sidx].uid {
                    outbound.push((Message::error_reply(msg, "org.freedesktop.DBus.Error.AccessDenied", "denied"), Vec::new()));
                    return;
                }
                let Ok(hint) = msg.decoder().read_bool() else {
                    outbound.push((Message::error_reply(msg, "org.freedesktop.DBus.Error.InvalidArgs", "bad bool"), Vec::new()));
                    return;
                };
                self.sessions[sidx].idle_hint = hint;
                self.sessions[sidx].idle_since_us = if hint {
                    (sys::clock_gettime_ns(sys::CLOCK_REALTIME).unwrap_or(0) / 1000) as u64
                } else {
                    0
                };
                outbound.push((Message::method_return(msg), Vec::new()));
            }
            "Terminate" => {
                if caller_uid != 0 && caller_uid != self.sessions[sidx].uid {
                    outbound.push((Message::error_reply(msg, "org.freedesktop.DBus.Error.AccessDenied", "denied"), Vec::new()));
                    return;
                }
                let sid = self.sessions[sidx].id.clone();
                self.close_session(&sid, outbound);
                outbound.push((Message::method_return(msg), Vec::new()));
            }
            _ => outbound.push((Message::error_reply(msg, "org.freedesktop.DBus.Error.UnknownMethod", member), Vec::new())),
        }
    }

    #[cold]
    fn handle_user_call(&mut self, msg: &Message, member: &str, uidx: usize, caller_uid: u32, outbound: &mut Vec<(Message, Vec<RawFd>)>) {
        if caller_uid != 0 && caller_uid != self.users[uidx].uid {
            outbound.push((Message::error_reply(msg, "org.freedesktop.DBus.Error.AccessDenied", "denied"), Vec::new()));
            return;
        }
        match member {
            "Terminate" => {
                let sids = self.users[uidx].sessions.clone();
                for sid in sids {
                    self.close_session(&sid, outbound);
                }
                outbound.push((Message::method_return(msg), Vec::new()));
            }
            "Kill" => {
                let Ok(sig) = msg.decoder().read_i32() else {
                    outbound.push((Message::error_reply(msg, "org.freedesktop.DBus.Error.InvalidArgs", "bad signal"), Vec::new()));
                    return;
                };
                let uid = self.users[uidx].uid;
                let leaders: Vec<u32> = self.sessions.iter().filter(|s| s.uid == uid).map(|s| s.leader).collect();
                for l in leaders {
                    if l > 1 {
                        let _ = sys::kill_group(l as i32, sig);
                    }
                }
                outbound.push((Message::method_return(msg), Vec::new()));
            }
            _ => outbound.push((Message::error_reply(msg, "org.freedesktop.DBus.Error.UnknownMethod", member), Vec::new())),
        }
    }

    #[cold]
    fn handle_manager_props(&self, msg: &Message, member: &str, outbound: &mut Vec<(Message, Vec<RawFd>)>) {
        let mut dec = msg.decoder();
        match member {
            "Get" => {
                let (Ok(_iface), Ok(prop)) = (dec.read_str(), dec.read_str()) else {
                    outbound.push((Message::error_reply(msg, "org.freedesktop.DBus.Error.InvalidArgs", "bad args"), Vec::new()));
                    return;
                };
                let mut enc = Encoder::new(Endian::Little);
                if self.encode_manager_prop(prop, &mut enc) {
                    let mut r = Message::method_return(msg);
                    r.signature = "v".to_string();
                    r.body = enc.into_vec();
                    outbound.push((r, Vec::new()));
                } else {
                    outbound.push((Message::error_reply(msg, "org.freedesktop.DBus.Error.UnknownProperty", prop), Vec::new()));
                }
            }
            "GetAll" => {
                let mut r = Message::method_return(msg);
                r.signature = "a{sv}".to_string();
                let mut enc = Encoder::new(Endian::Little);
                enc.write_array(8, |a| {
                    for p in [
                        "NCurrentSessions",
                        "NCurrentUsers",
                        "NCurrentInhibitors",
                        "BlockInhibited",
                        "DelayInhibited",
                        "Docked",
                        "LidClosed",
                        "OnExternalPower",
                        "PreparingForShutdown",
                        "PreparingForSleep",
                        "IdleHint",
                        "NAutoVTs",
                    ] {
                        a.write_dict_entry(|d| {
                            d.write_str(p);
                            let _ = self.encode_manager_prop(p, d);
                        });
                    }
                });
                r.body = enc.into_vec();
                outbound.push((r, Vec::new()));
            }
            _ => outbound.push((Message::error_reply(msg, "org.freedesktop.DBus.Error.UnknownMethod", member), Vec::new())),
        }
    }

    #[cold]
    fn encode_manager_prop(&self, prop: &str, enc: &mut Encoder) -> bool {
        match prop {
            "NCurrentSessions" => enc.write_variant_u32(self.sessions.len() as u32),
            "NCurrentUsers" => enc.write_variant_u32(self.users.len() as u32),
            "NCurrentInhibitors" => enc.write_variant_u64(self.inhibitors.len() as u64),
            "BlockInhibited" => {
                let joined = self.inhibited_str("block");
                enc.write_variant_str(&joined);
            }
            "DelayInhibited" => {
                let joined = self.inhibited_str("delay");
                enc.write_variant_str(&joined);
            }
            "Docked" | "LidClosed" | "IdleHint" => enc.write_variant_bool(false),
            "OnExternalPower" => enc.write_variant_bool(true),
            "PreparingForShutdown" => enc.write_variant_bool(self.preparing_shutdown),
            "PreparingForSleep" => enc.write_variant_bool(self.preparing_sleep),
            "NAutoVTs" => enc.write_variant_u32(6),
            "IdleAction" => enc.write_variant_str("ignore"),
            "IdleActionUSec" => enc.write_variant_u64(0),
            "HoldoffTimeoutUSec" => enc.write_variant_u64(30_000_000),
            _ => return false,
        }
        true
    }

    #[cold]
    fn inhibited_str(&self, mode: &str) -> String {
        let mut items: Vec<&str> = Vec::new();
        for i in &self.inhibitors {
            if i.mode == mode {
                for w in i.what.split(':') {
                    if !w.is_empty() && !items.contains(&w) {
                        items.push(w);
                    }
                }
            }
        }
        items.join(":")
    }

    #[cold]
    fn handle_seat_props(&self, msg: &Message, member: &str, sidx: usize, outbound: &mut Vec<(Message, Vec<RawFd>)>) {
        let seat = &self.seats[sidx];
        let encode_one = |prop: &str, e: &mut Encoder| -> bool {
            match prop {
                "Id" => e.write_variant_str(&seat.id),
                "CanTTY" => e.write_variant_bool(seat.can_tty),
                "CanGraphical" => e.write_variant_bool(seat.can_graphical),
                "CanMultiSession" => e.write_variant_bool(true),
                "IdleHint" => e.write_variant_bool(false),
                "IdleSinceHint" | "IdleSinceHintMonotonic" => e.write_variant_u64(0),
                "ActiveSession" => {
                    let (aid, aobj) = seat
                        .active_session
                        .as_deref()
                        .and_then(|id| self.sessions.iter().find(|s| s.id == id))
                        .map(|s| (s.id.as_str(), s.object_path.as_str()))
                        .unwrap_or(("", "/"));
                    e.write_variant("(so)", |v| {
                        v.write_struct(|st| {
                            st.write_str(aid);
                            st.write_object_path(aobj);
                        });
                    });
                }
                "Sessions" => {
                    e.write_variant("a(so)", |v| {
                        v.write_array(8, |a| {
                            for sid in &seat.sessions {
                                if let Some(s) = self.sessions.iter().find(|x| &x.id == sid) {
                                    a.write_struct(|st| {
                                        st.write_str(&s.id);
                                        st.write_object_path(&s.object_path);
                                    });
                                }
                            }
                        });
                    });
                }
                _ => return false,
            }
            true
        };
        reply_props(msg, member, &["Id", "CanTTY", "CanGraphical", "CanMultiSession", "ActiveSession", "Sessions", "IdleHint"], encode_one, outbound);
    }

    #[cold]
    fn handle_session_props(&self, msg: &Message, member: &str, sidx: usize, outbound: &mut Vec<(Message, Vec<RawFd>)>) {
        let sess = &self.sessions[sidx];
        let encode_one = |prop: &str, e: &mut Encoder| -> bool {
            match prop {
                "Id" => e.write_variant_str(&sess.id),
                "Name" => e.write_variant_str(&sess.user_name),
                "Service" => e.write_variant_str(&sess.service),
                "Desktop" => e.write_variant_str(&sess.desktop),
                "Type" => e.write_variant_str(&sess.session_type),
                "Class" => e.write_variant_str(&sess.class),
                "TTY" => e.write_variant_str(&sess.tty),
                "Display" => e.write_variant_str(&sess.display),
                "RemoteHost" => e.write_variant_str(&sess.remote_host),
                "RemoteUser" => e.write_variant_str(&sess.remote_user),
                "Scope" => e.write_variant_str(&format!("session-{}.scope", sess.id)),
                "State" => e.write_variant_str(if sess.active { "active" } else { "online" }),
                "Remote" => e.write_variant_bool(sess.remote),
                "Active" => e.write_variant_bool(sess.active),
                "IdleHint" => e.write_variant_bool(sess.idle_hint),
                "LockedHint" => e.write_variant_bool(sess.locked),
                "VTNr" => e.write_variant_u32(sess.vtnr),
                "Leader" => e.write_variant_u32(sess.leader),
                "Audit" => e.write_variant_u32(0),
                "Timestamp" => e.write_variant_u64(sess.timestamp_us),
                "TimestampMonotonic" => e.write_variant_u64(sess.timestamp_mono_us),
                "IdleSinceHint" | "IdleSinceHintMonotonic" => e.write_variant_u64(sess.idle_since_us),
                "User" => {
                    let uobj = format!("/org/freedesktop/login1/user/_{}", sess.uid);
                    e.write_variant("(uo)", |v| {
                        v.write_struct(|st| {
                            st.write_u32(sess.uid);
                            st.write_object_path(&uobj);
                        });
                    });
                }
                "Seat" => {
                    let sobj = if sess.seat.is_empty() {
                        "/".to_string()
                    } else {
                        format!("/org/freedesktop/login1/seat/{}", sess.seat)
                    };
                    e.write_variant("(so)", |v| {
                        v.write_struct(|st| {
                            st.write_str(&sess.seat);
                            st.write_object_path(&sobj);
                        });
                    });
                }
                _ => return false,
            }
            true
        };
        reply_props(
            msg,
            member,
            &[
                "Id", "Name", "User", "Seat", "Service", "Desktop", "Type", "Class", "TTY", "Display", "VTNr", "Leader", "Active", "State",
                "IdleHint", "LockedHint", "Remote", "Timestamp", "TimestampMonotonic",
            ],
            encode_one,
            outbound,
        );
    }

    #[cold]
    fn handle_user_props(&self, msg: &Message, member: &str, uidx: usize, outbound: &mut Vec<(Message, Vec<RawFd>)>) {
        let user = &self.users[uidx];
        let encode_one = |prop: &str, e: &mut Encoder| -> bool {
            match prop {
                "UID" => e.write_variant_u32(user.uid),
                "GID" => e.write_variant_u32(user.gid),
                "Name" => e.write_variant_str(&user.name),
                "RuntimePath" => e.write_variant_str(&user.runtime_path),
                "Service" => e.write_variant_str(&format!("user@{}.service", user.uid)),
                "Slice" => e.write_variant_str(&format!("user-{}.slice", user.uid)),
                "State" => e.write_variant_str("active"),
                "IdleHint" => e.write_variant_bool(false),
                "Linger" => e.write_variant_bool(user.linger),
                "Timestamp" => e.write_variant_u64(user.timestamp_us),
                "TimestampMonotonic" => e.write_variant_u64(user.timestamp_mono_us),
                "IdleSinceHint" | "IdleSinceHintMonotonic" => e.write_variant_u64(0),
                "Display" => {
                    let (did, dobj) = self
                        .display_session_for(user)
                        .and_then(|id| self.sessions.iter().find(|s| s.id == id))
                        .map(|s| (s.id.as_str(), s.object_path.as_str()))
                        .unwrap_or(("", "/"));
                    e.write_variant("(so)", |v| {
                        v.write_struct(|st| {
                            st.write_str(did);
                            st.write_object_path(dobj);
                        });
                    });
                }
                "Sessions" => {
                    e.write_variant("a(so)", |v| {
                        v.write_array(8, |a| {
                            for sid in &user.sessions {
                                if let Some(s) = self.sessions.iter().find(|x| &x.id == sid) {
                                    a.write_struct(|st| {
                                        st.write_str(&s.id);
                                        st.write_object_path(&s.object_path);
                                    });
                                }
                            }
                        });
                    });
                }
                _ => return false,
            }
            true
        };
        reply_props(msg, member, &["UID", "GID", "Name", "RuntimePath", "State", "Display", "Sessions", "Linger"], encode_one, outbound);
    }

    #[cold]
    fn resolve_caller(&mut self, conn: &mut BusConn, sender: &str) -> (u32, u32) {
        if sender.is_empty() {
            return (u32::MAX, 0);
        }
        if let Some(&(_, uid, pid)) = self.sender_cache.iter().find(|(s, _, _)| s == sender) {
            return (uid, pid);
        }
        let pending = &mut self.pending;
        let uid = conn
            .get_connection_unix_user_with(sender, |_, m, fds| pending.push_back((m, fds)))
            .unwrap_or(u32::MAX);
        let pid = conn
            .get_connection_unix_process_id_with(sender, |_, m, fds| pending.push_back((m, fds)))
            .unwrap_or(0);
        if self.sender_cache.len() > 256 {
            self.sender_cache.clear();
        }
        if uid != u32::MAX {
            self.sender_cache.push((sender.to_string(), uid, pid));
        }
        (uid, pid)
    }

    #[cold]
    fn handle_epfd_event(&mut self, data: u64, outbound: &mut Vec<(Message, Vec<RawFd>)>) {
        let tag = data & TAG_MASK;
        let id = data & ID_MASK;
        if tag == TAG_INHIBIT {
            if let Some(pos) = self.inhibitors.iter().position(|i| i.id == id) {
                let lock = self.inhibitors.remove(pos);
                self.unregister_epfd(lock.read_fd);
                sys::close_quiet(lock.read_fd);
            }
        } else if tag == TAG_SESSION_FIFO || tag == TAG_SESSION_PIDFD {
            if let Some(sid) = self.sessions.iter().find(|s| s.num_id == id).map(|s| s.id.clone()) {
                self.close_session(&sid, outbound);
            }
        }
    }

    #[cold]
    fn reap_children(&mut self) {
        while let Ok((pid, _status)) = sys::wait_any_nohang() {
            if pid <= 0 {
                break;
            }
            if let Some(uidx) = self.users.iter().position(|u| u.user_manager_pid == Some(pid)) {
                self.users[uidx].user_manager_pid = None;
                if self.users[uidx].sessions.is_empty() && !self.users[uidx].linger {
                    let u = self.users.remove(uidx);
                    let _ = sys::unlink(format!("{}/users/{}", self.cfg.state_root, u.uid).as_bytes());
                    self.remove_runtime_dir(&u.runtime_path);
                }
            }
        }
    }
}

struct CreateSessionArgs {
    uid: u32,
    leader: u32,
    service: String,
    session_type: String,
    class: String,
    desktop: String,
    seat: String,
    vtnr: u32,
    tty: String,
    display: String,
    remote: bool,
    remote_user: String,
    remote_host: String,
}

#[cold]
fn parse_create_session(dec: &mut Decoder<'_>, with_pidfd: bool, in_fds: &[RawFd], fallback_pid: u32) -> Result<CreateSessionArgs, WireErr> {
    let uid = dec.read_u32()?;
    let leader = if with_pidfd {
        let fd_idx = dec.read_fd()? as usize;
        let pfd = in_fds.get(fd_idx).copied().ok_or(WireErr::InvalidHeader)?;
        read_pidfd_pid(pfd).unwrap_or(fallback_pid)
    } else {
        dec.read_u32()?
    };
    let service = dec.read_str()?.to_string();
    let session_type = dec.read_str()?.to_string();
    let class = dec.read_str()?.to_string();
    let desktop = dec.read_str()?.to_string();
    let seat = dec.read_str()?.to_string();
    let vtnr = dec.read_u32()?;
    let tty = dec.read_str()?.to_string();
    let display = dec.read_str()?.to_string();
    let remote = dec.read_bool()?;
    let remote_user = dec.read_str()?.to_string();
    let remote_host = dec.read_str()?.to_string();
    let _ = dec.skip_type(b"a(sv)", 0);
    Ok(CreateSessionArgs {
        uid,
        leader,
        service,
        session_type,
        class,
        desktop,
        seat,
        vtnr,
        tty,
        display,
        remote,
        remote_user,
        remote_host,
    })
}

#[cold]
fn read_pidfd_pid(fd: RawFd) -> Option<u32> {
    if fd < 0 {
        return None;
    }
    let path = format!("/proc/self/fdinfo/{fd}");
    let bytes = sys::read_file(path.as_bytes(), 8192).ok()?;
    let text = core::str::from_utf8(&bytes).ok()?;
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("Pid:") {
            if let Ok(pid) = rest.trim().parse::<u32>() {
                return Some(pid);
            }
        }
    }
    None
}

#[cold]
fn read_ppid(pid: u32) -> Option<u32> {
    let path = format!("/proc/{pid}/status");
    let bytes = sys::read_file(path.as_bytes(), 16384).ok()?;
    let text = core::str::from_utf8(&bytes).ok()?;
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("PPid:") {
            return rest.trim().parse::<u32>().ok();
        }
    }
    None
}

#[cold]
fn read_proc_uid(pid: u32) -> Option<u32> {
    let path = format!("/proc/{pid}/status");
    let bytes = sys::read_file(path.as_bytes(), 16384).ok()?;
    let text = core::str::from_utf8(&bytes).ok()?;
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("Uid:") {
            return rest.split_whitespace().next()?.parse::<u32>().ok();
        }
    }
    None
}

#[cold]
fn parse_tty_vtnr(tty: &str) -> Option<u32> {
    let trimmed = tty.strip_prefix("/dev/").unwrap_or(tty);
    let num = trimmed.strip_prefix("tty")?;
    let v = num.parse::<u32>().ok()?;
    (1..=63).contains(&v).then_some(v)
}

#[cold]
fn to_cstring(s: &str) -> Option<Vec<u8>> {
    if s.contains('\0') {
        return None;
    }
    let mut v = Vec::with_capacity(s.len() + 1);
    v.extend_from_slice(s.as_bytes());
    v.push(0);
    Some(v)
}

#[cold]
fn reply_str(msg: &Message, val: &str) -> Message {
    let mut r = Message::method_return(msg);
    r.signature = "s".to_string();
    let mut enc = Encoder::new(Endian::Little);
    enc.write_str(val);
    r.body = enc.into_vec();
    r
}

#[cold]
fn reply_obj(msg: &Message, val: &str) -> Message {
    let mut r = Message::method_return(msg);
    r.signature = "o".to_string();
    let mut enc = Encoder::new(Endian::Little);
    enc.write_object_path(val);
    r.body = enc.into_vec();
    r
}

#[cold]
fn reply_props(
    msg: &Message,
    member: &str,
    all_names: &[&str],
    encode_one: impl Fn(&str, &mut Encoder) -> bool,
    outbound: &mut Vec<(Message, Vec<RawFd>)>,
) {
    let mut dec = msg.decoder();
    match member {
        "Get" => {
            let (Ok(_iface), Ok(prop)) = (dec.read_str(), dec.read_str()) else {
                outbound.push((Message::error_reply(msg, "org.freedesktop.DBus.Error.InvalidArgs", "bad args"), Vec::new()));
                return;
            };
            let mut enc = Encoder::new(Endian::Little);
            if encode_one(prop, &mut enc) {
                let mut r = Message::method_return(msg);
                r.signature = "v".to_string();
                r.body = enc.into_vec();
                outbound.push((r, Vec::new()));
            } else {
                outbound.push((Message::error_reply(msg, "org.freedesktop.DBus.Error.UnknownProperty", prop), Vec::new()));
            }
        }
        "GetAll" => {
            let mut r = Message::method_return(msg);
            r.signature = "a{sv}".to_string();
            let mut enc = Encoder::new(Endian::Little);
            enc.write_array(8, |a| {
                for &p in all_names {
                    a.write_dict_entry(|d| {
                        d.write_str(p);
                        let _ = encode_one(p, d);
                    });
                }
            });
            r.body = enc.into_vec();
            outbound.push((r, Vec::new()));
        }
        _ => outbound.push((Message::error_reply(msg, "org.freedesktop.DBus.Error.UnknownMethod", member), Vec::new())),
    }
}

#[cold]
fn emit_props_changed(
    path: &str,
    iface: &str,
    fill_changed: impl FnOnce(&mut Encoder),
    outbound: &mut Vec<(Message, Vec<RawFd>)>,
) {
    let mut sig = Message::signal(path, IFACE_PROPS, "PropertiesChanged");
    sig.signature = "sa{sv}as".to_string();
    let mut enc = Encoder::new(Endian::Little);
    enc.write_str(iface);
    enc.write_array(8, fill_changed);
    enc.write_array(4, |_| {});
    sig.body = enc.into_vec();
    outbound.push((sig, Vec::new()));
}

#[cold]
fn flush_outbound(conn: &mut BusConn, outbound: Vec<(Message, Vec<RawFd>)>) {
    for (mut out, fds) in outbound {
        let _ = conn.send_msg(&mut out, &fds);
        for fd in fds {
            sys::close_quiet(fd);
        }
    }
}

#[cold]
fn connect_system_bus(addr: &str) -> Option<BusConn> {
    for _ in 0..100 {
        match BusConn::connect_and_hello(addr) {
            Ok(c) => return Some(c),
            Err(WireErr::Sys(Errno::NOENT | Errno::CONNREFUSED | Errno::AGAIN)) => {
                sys::clock_nanosleep(sys::CLOCK_MONOTONIC, 50_000_000);
            }
            Err(_) => return None,
        }
    }
    None
}

#[cold]
pub fn run(args: &[&str]) -> i32 {
    let mut bus_addr = read_env_var("GRANINIT_LOGIND_BUS").unwrap_or_else(|| DEFAULT_SYSTEM_BUS.to_string());
    let mut cfg = LogindConfig::system();
    let mut probe_uid: Option<u32> = None;
    for &a in args {
        if let Some(b) = a.strip_prefix("--bus=") {
            bus_addr = b.to_string();
        } else if let Some(c) = a.strip_prefix("--ctl=") {
            cfg.ctl_path = c.as_bytes().to_vec();
        } else if let Some(sr) = a.strip_prefix("--state-root=") {
            cfg.state_root = sr.to_string();
        } else if let Some(rr) = a.strip_prefix("--runtime-root=") {
            cfg.user_runtime_root = rr.to_string();
        } else if a == "--no-user-mgr" {
            cfg.user_mgr_enabled = false;
        } else if let Some(u) = a.strip_prefix("--probe-session=") {
            probe_uid = u.parse::<u32>().ok();
        }
    }
    if let Some(uid) = probe_uid {
        return probe_session(&bus_addr, &cfg, uid);
    }

    let mask = sys::sigbit(sys::SIGTERM) | sys::sigbit(sys::SIGINT) | sys::sigbit(sys::SIGCHLD);
    let _ = sys::sigprocmask(sys::SIG_BLOCK, mask);
    let Ok(sigfd) = sys::signalfd(mask) else {
        return 1;
    };

    let Some(mut conn) = connect_system_bus(&bus_addr) else {
        sys::close_quiet(sigfd);
        return 1;
    };
    if conn
        .request_name(LOGIN_BUS_NAME, DBUS_NAME_FLAG_REPLACE_EXISTING | DBUS_NAME_FLAG_DO_NOT_QUEUE)
        .is_err()
    {
        sys::close_quiet(sigfd);
        return 1;
    }
    let _ = conn.add_match("type='signal',sender='org.freedesktop.DBus',interface='org.freedesktop.DBus',member='NameOwnerChanged'");

    let Ok(epfd) = sys::epoll_create() else {
        sys::close_quiet(sigfd);
        return 1;
    };
    let _ = sys::epoll_ctl(epfd, sys::EPOLL_CTL_ADD, sigfd, sys::EpollEvent { events: sys::EPOLIN, data: EV_SIGNAL });
    let _ = sys::epoll_ctl(epfd, sys::EPOLL_CTL_ADD, conn.raw_fd(), sys::EpollEvent { events: sys::EPOLIN, data: EV_DBUS });

    let mut state = LogindState::new(cfg, epfd);
    state.ensure_state_dirs();
    let seat_snap = state.seats[0].clone();
    state.write_seat_state(&seat_snap);

    let notify_sock = read_env_var("NOTIFY_SOCKET");
    sd_notify_ready(notify_sock.as_deref());

    let mut events = [sys::EpollEvent { events: 0, data: 0 }; 16];
    let mut sigbuf = [0u8; 128];
    while let Ok(n) = sys::epoll_wait(epfd, &mut events, -1) {
        let mut shutdown = false;
        for ev in &events[..n] {
            if ev.data == EV_SIGNAL {
                while let Ok(rlen) = sys::read(sigfd, &mut sigbuf) {
                    if rlen < 4 {
                        break;
                    }
                    let signo = u32::from_ne_bytes([sigbuf[0], sigbuf[1], sigbuf[2], sigbuf[3]]) as i32;
                    if signo == sys::SIGTERM || signo == sys::SIGINT {
                        shutdown = true;
                    } else if signo == sys::SIGCHLD {
                        state.reap_children();
                    }
                }
            } else if ev.data == EV_DBUS {
                match conn.recv_msg() {
                    Ok((m, fds)) => {
                        state.pending.push_back((m, fds));
                        loop {
                            match conn.try_pop_buffered() {
                                Ok(Some((more, mfds))) => state.pending.push_back((more, mfds)),
                                Ok(None) | Err(WireErr::OversizedDropped) => break,
                                Err(_) => {
                                    shutdown = true;
                                    break;
                                }
                            }
                        }
                    }
                    Err(WireErr::OversizedDropped) => {}
                    Err(WireErr::Sys(Errno::AGAIN | Errno::INTR)) => {}
                    Err(_) => {
                        shutdown = true;
                    }
                }
            } else {
                let mut outbound = Vec::new();
                state.handle_epfd_event(ev.data, &mut outbound);
                flush_outbound(&mut conn, outbound);
            }
        }

        while let Some((msg, in_fds)) = state.pending.pop_front() {
            let (caller_uid, caller_pid) = if msg.msg_type == MsgType::MethodCall {
                let sender = msg.sender.as_deref().unwrap_or("");
                state.resolve_caller(&mut conn, sender)
            } else {
                (0, 0)
            };
            let outbound = state.handle_message(&msg, &in_fds, caller_uid, caller_pid);
            for fd in in_fds {
                sys::close_quiet(fd);
            }
            flush_outbound(&mut conn, outbound);
            if let Some(action) = state.pending_power_action.take() {
                let _ = crate::client::ask(action, &state.cfg.ctl_path);
            }
        }

        if shutdown {
            break;
        }
    }

    sys::close_quiet(epfd);
    sys::close_quiet(sigfd);
    0
}

#[cold]
fn probe_session(bus_addr: &str, cfg: &LogindConfig, uid: u32) -> i32 {
    let Ok(mut conn) = BusConn::connect_and_hello(bus_addr) else {
        let _ = sys::write_all(2, b"probe_session: connect_and_hello failed\n");
        return 1;
    };
    let drain_none = |_: &mut BusConn, _: Message, rfds: Vec<RawFd>| {
        for fd in rfds {
            sys::close_quiet(fd);
        }
    };

    // 1. Inhibit lock roundtrip
    let mut inh = Message::method_call(LOGIN_BUS_NAME, MANAGER_PATH, IFACE_MANAGER, "Inhibit");
    inh.signature = "ssss".to_string();
    let mut enc = Encoder::new(Endian::Little);
    enc.write_str("shutdown");
    enc.write_str("vm-probe");
    enc.write_str("verify inhibit");
    enc.write_str("block");
    inh.body = enc.into_vec();
    let Ok((ir, ifds)) = conn.call_wait(&mut inh, &[], drain_none) else {
        let _ = sys::write_all(2, b"probe_session: Inhibit call failed\n");
        return 1;
    };
    if ir.msg_type == MsgType::Error || ifds.is_empty() {
        for fd in ifds {
            sys::close_quiet(fd);
        }
        let _ = sys::write_all(2, b"probe_session: Inhibit error or no fd\n");
        return 1;
    }
    for fd in ifds {
        sys::close_quiet(fd);
    }

    // 2. CreateSession
    let mut cs = Message::method_call(LOGIN_BUS_NAME, MANAGER_PATH, IFACE_MANAGER, "CreateSession");
    cs.signature = "uusssssussbssa(sv)".to_string();
    let mut cenc = Encoder::new(Endian::Little);
    cenc.write_u32(uid);
    cenc.write_u32(sys::getpid() as u32);
    cenc.write_str("vm-probe");
    cenc.write_str("wayland");
    cenc.write_str("user");
    cenc.write_str("KDE");
    cenc.write_str("seat0");
    cenc.write_u32(2);
    cenc.write_str("tty2");
    cenc.write_str("");
    cenc.write_bool(false);
    cenc.write_str("");
    cenc.write_str("");
    cenc.write_array(8, |_| {});
    cs.body = cenc.into_vec();
    let Ok((cr, cfds)) = conn.call_wait(&mut cs, &[], drain_none) else {
        let _ = sys::write_all(2, b"probe_session: CreateSession failed\n");
        return 1;
    };
    if cr.msg_type == MsgType::Error {
        for fd in cfds {
            sys::close_quiet(fd);
        }
        let _ = sys::write_all(2, b"probe_session: CreateSession returned error\n");
        return 1;
    }
    let Ok(sid) = cr.decoder().read_str().map(str::to_string) else {
        for fd in cfds {
            sys::close_quiet(fd);
        }
        return 1;
    };

    // Verify /run/systemd/sessions/<sid>, /run/systemd/seats/seat0, /run/systemd/users/<uid>, /run/user/<uid>.
    let sess_file = format!("{}/sessions/{sid}", cfg.state_root);
    let user_file = format!("{}/users/{uid}", cfg.state_root);
    let rt_dir = format!("{}/{uid}", cfg.user_runtime_root);
    if !sys::exists(sess_file.as_bytes()) || !sys::exists(user_file.as_bytes()) || !sys::exists(rt_dir.as_bytes()) {
        for fd in cfds {
            sys::close_quiet(fd);
        }
        let _ = sys::write_all(2, b"probe_session: missing systemd/runtime state files\n");
        return 1;
    }

    // Wait up to 3s for graninit --user control socket & user D-Bus socket when user units exist.
    let ctl = format!("{rt_dir}/graninit/control");
    let ubus = format!("{rt_dir}/bus");
    let need_ubus = sys::exists(b"/etc/graninit/user/services.d/10-dbus-session.gran");
    let mut ctl_up = false;
    let mut bus_up = false;
    let mut user_ok = false;
    for _ in 0..80 {
        ctl_up = crate::client::ask_for_uid("ping", ctl.as_bytes(), uid).is_ok();
        bus_up = !need_ubus || sys::exists(ubus.as_bytes());
        if ctl_up && bus_up {
            user_ok = true;
            break;
        }
        sys::clock_nanosleep(sys::CLOCK_MONOTONIC, 50_000_000);
    }

    // 3. ReleaseSession + close fd -> verify teardown
    let mut rel = Message::method_call(LOGIN_BUS_NAME, MANAGER_PATH, IFACE_MANAGER, "ReleaseSession");
    rel.signature = "s".to_string();
    let mut renc = Encoder::new(Endian::Little);
    renc.write_str(&sid);
    rel.body = renc.into_vec();
    if let Ok((_, rfds)) = conn.call_wait(&mut rel, &[], drain_none) {
        for fd in rfds {
            sys::close_quiet(fd);
        }
    }
    for fd in cfds {
        sys::close_quiet(fd);
    }

    let mut cleaned = false;
    for _ in 0..100 {
        if !sys::exists(sess_file.as_bytes()) && !sys::exists(user_file.as_bytes()) && !sys::exists(rt_dir.as_bytes()) {
            cleaned = true;
            break;
        }
        sys::clock_nanosleep(sys::CLOCK_MONOTONIC, 50_000_000);
    }

    let summary = format!(
        "session={sid} ctl={} bus={} user_ok={} cleaned={}\n",
        if ctl_up { 1 } else { 0 },
        if bus_up { 1 } else { 0 },
        if user_ok { 1 } else { 0 },
        if cleaned { 1 } else { 0 }
    );
    let _ = sys::write_all(1, summary.as_bytes());
    if user_ok && cleaned { 0 } else { 1 }
}

const INTROSPECT_MANAGER: &str = "\
<!DOCTYPE node PUBLIC \"-//freedesktop//DTD D-BUS Object Introspection 1.0//EN\"
 \"http://www.freedesktop.org/standards/dbus/1.0/introspect.dtd\">
<node>
  <interface name=\"org.freedesktop.DBus.Peer\">
    <method name=\"Ping\"/>
    <method name=\"GetMachineId\"><arg type=\"s\" direction=\"out\"/></method>
  </interface>
  <interface name=\"org.freedesktop.DBus.Introspectable\">
    <method name=\"Introspect\"><arg type=\"s\" direction=\"out\"/></method>
  </interface>
  <interface name=\"org.freedesktop.DBus.Properties\">
    <method name=\"Get\"><arg type=\"s\" direction=\"in\"/><arg type=\"s\" direction=\"in\"/><arg type=\"v\" direction=\"out\"/></method>
    <method name=\"GetAll\"><arg type=\"s\" direction=\"in\"/><arg type=\"a{sv}\" direction=\"out\"/></method>
  </interface>
  <interface name=\"org.freedesktop.login1.Manager\">
    <method name=\"CreateSession\"><arg type=\"u\" direction=\"in\"/><arg type=\"u\" direction=\"in\"/><arg type=\"s\" direction=\"in\"/><arg type=\"s\" direction=\"in\"/><arg type=\"s\" direction=\"in\"/><arg type=\"s\" direction=\"in\"/><arg type=\"s\" direction=\"in\"/><arg type=\"u\" direction=\"in\"/><arg type=\"s\" direction=\"in\"/><arg type=\"s\" direction=\"in\"/><arg type=\"b\" direction=\"in\"/><arg type=\"s\" direction=\"in\"/><arg type=\"s\" direction=\"in\"/><arg type=\"a(sv)\" direction=\"in\"/><arg type=\"s\" direction=\"out\"/><arg type=\"o\" direction=\"out\"/><arg type=\"s\" direction=\"out\"/><arg type=\"h\" direction=\"out\"/><arg type=\"u\" direction=\"out\"/><arg type=\"s\" direction=\"out\"/><arg type=\"u\" direction=\"out\"/><arg type=\"b\" direction=\"out\"/></method>
    <method name=\"CreateSessionWithPIDFD\"><arg type=\"u\" direction=\"in\"/><arg type=\"h\" direction=\"in\"/><arg type=\"s\" direction=\"in\"/><arg type=\"s\" direction=\"in\"/><arg type=\"s\" direction=\"in\"/><arg type=\"s\" direction=\"in\"/><arg type=\"s\" direction=\"in\"/><arg type=\"u\" direction=\"in\"/><arg type=\"s\" direction=\"in\"/><arg type=\"s\" direction=\"in\"/><arg type=\"b\" direction=\"in\"/><arg type=\"s\" direction=\"in\"/><arg type=\"s\" direction=\"in\"/><arg type=\"a(sv)\" direction=\"in\"/><arg type=\"s\" direction=\"out\"/><arg type=\"o\" direction=\"out\"/><arg type=\"s\" direction=\"out\"/><arg type=\"h\" direction=\"out\"/><arg type=\"u\" direction=\"out\"/><arg type=\"s\" direction=\"out\"/><arg type=\"u\" direction=\"out\"/><arg type=\"b\" direction=\"out\"/></method>
    <method name=\"ReleaseSession\"><arg type=\"s\" direction=\"in\"/></method>
    <method name=\"GetSession\"><arg type=\"s\" direction=\"in\"/><arg type=\"o\" direction=\"out\"/></method>
    <method name=\"GetSessionByPID\"><arg type=\"u\" direction=\"in\"/><arg type=\"o\" direction=\"out\"/></method>
    <method name=\"GetUser\"><arg type=\"u\" direction=\"in\"/><arg type=\"o\" direction=\"out\"/></method>
    <method name=\"GetUserByPID\"><arg type=\"u\" direction=\"in\"/><arg type=\"o\" direction=\"out\"/></method>
    <method name=\"GetSeat\"><arg type=\"s\" direction=\"in\"/><arg type=\"o\" direction=\"out\"/></method>
    <method name=\"ListSessions\"><arg type=\"a(susso)\" direction=\"out\"/></method>
    <method name=\"ListUsers\"><arg type=\"a(uso)\" direction=\"out\"/></method>
    <method name=\"ListSeats\"><arg type=\"a(so)\" direction=\"out\"/></method>
    <method name=\"ListInhibitors\"><arg type=\"a(ssssuu)\" direction=\"out\"/></method>
    <method name=\"ActivateSession\"><arg type=\"s\" direction=\"in\"/></method>
    <method name=\"ActivateSessionOnSeat\"><arg type=\"s\" direction=\"in\"/><arg type=\"s\" direction=\"in\"/></method>
    <method name=\"LockSession\"><arg type=\"s\" direction=\"in\"/></method>
    <method name=\"UnlockSession\"><arg type=\"s\" direction=\"in\"/></method>
    <method name=\"TerminateSession\"><arg type=\"s\" direction=\"in\"/></method>
    <method name=\"Inhibit\"><arg type=\"s\" direction=\"in\"/><arg type=\"s\" direction=\"in\"/><arg type=\"s\" direction=\"in\"/><arg type=\"s\" direction=\"in\"/><arg type=\"h\" direction=\"out\"/></method>
    <method name=\"CanPowerOff\"><arg type=\"s\" direction=\"out\"/></method>
    <method name=\"CanReboot\"><arg type=\"s\" direction=\"out\"/></method>
    <method name=\"CanSuspend\"><arg type=\"s\" direction=\"out\"/></method>
    <method name=\"PowerOff\"><arg type=\"b\" direction=\"in\"/></method>
    <method name=\"Reboot\"><arg type=\"b\" direction=\"in\"/></method>
    <method name=\"Suspend\"><arg type=\"b\" direction=\"in\"/></method>
  </interface>
</node>";

const INTROSPECT_SEAT: &str = "\
<!DOCTYPE node PUBLIC \"-//freedesktop//DTD D-BUS Object Introspection 1.0//EN\"
 \"http://www.freedesktop.org/standards/dbus/1.0/introspect.dtd\">
<node>
  <interface name=\"org.freedesktop.login1.Seat\">
    <method name=\"ActivateSession\"><arg type=\"s\" direction=\"in\"/></method>
    <method name=\"SwitchTo\"><arg type=\"u\" direction=\"in\"/></method>
    <method name=\"Terminate\"/>
  </interface>
</node>";

const INTROSPECT_SESSION: &str = "\
<!DOCTYPE node PUBLIC \"-//freedesktop//DTD D-BUS Object Introspection 1.0//EN\"
 \"http://www.freedesktop.org/standards/dbus/1.0/introspect.dtd\">
<node>
  <interface name=\"org.freedesktop.login1.Session\">
    <method name=\"TakeControl\"><arg type=\"b\" direction=\"in\"/></method>
    <method name=\"ReleaseControl\"/>
    <method name=\"TakeDevice\"><arg type=\"u\" direction=\"in\"/><arg type=\"u\" direction=\"in\"/><arg type=\"h\" direction=\"out\"/><arg type=\"b\" direction=\"out\"/></method>
    <method name=\"ReleaseDevice\"><arg type=\"u\" direction=\"in\"/><arg type=\"u\" direction=\"in\"/></method>
    <method name=\"PauseDeviceComplete\"><arg type=\"u\" direction=\"in\"/><arg type=\"u\" direction=\"in\"/></method>
    <method name=\"Activate\"/>
    <method name=\"Lock\"/>
    <method name=\"Unlock\"/>
    <method name=\"Terminate\"/>
  </interface>
</node>";

const INTROSPECT_USER: &str = "\
<!DOCTYPE node PUBLIC \"-//freedesktop//DTD D-BUS Object Introspection 1.0//EN\"
 \"http://www.freedesktop.org/standards/dbus/1.0/introspect.dtd\">
<node>
  <interface name=\"org.freedesktop.login1.User\">
    <method name=\"Terminate\"/>
    <method name=\"Kill\"><arg type=\"i\" direction=\"in\"/></method>
  </interface>
</node>";

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch_dir(tag: &str) -> String {
        static SEQ: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let n = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let p = format!("/tmp/graninit-logind-test-{tag}-{}-{n}", std::process::id());
        let _ = std::fs::remove_dir_all(&p);
        std::fs::create_dir_all(&p).unwrap();
        p
    }

    fn test_state(base: &str) -> LogindState {
        std::fs::write(
            format!("{base}/passwd"),
            "root:x:0:0:root:/root:/bin/bash\nalice:x:1000:1000:Alice:/home/alice:/bin/bash\n",
        )
        .unwrap();
        std::fs::write(format!("{base}/group"), "video:x:44:alice\nwheel:x:10:alice\n").unwrap();
        let cfg = LogindConfig {
            state_root: format!("{base}/run-systemd"),
            user_runtime_root: format!("{base}/run-user"),
            sysfs_root: format!("{base}/sys"),
            dev_root: format!("{base}/dev"),
            udev_root: format!("{base}/udev"),
            ctl_path: format!("{base}/ctl").into_bytes(),
            passwd_path: format!("{base}/passwd"),
            group_path: format!("{base}/group"),
            user_mgr_bin: String::new(),
            user_mgr_enabled: false,
        };
        LogindState::new(cfg, -1)
    }

    fn make_create_session_msg(uid: u32, leader: u32, seat: &str, vtnr: u32) -> Message {
        let mut msg = Message::method_call(LOGIN_BUS_NAME, MANAGER_PATH, IFACE_MANAGER, "CreateSession");
        msg.serial = 1;
        msg.sender = Some(":1.42".to_string());
        msg.signature = "uusssssussbssa(sv)".to_string();
        let mut enc = Encoder::new(Endian::Little);
        enc.write_u32(uid);
        enc.write_u32(leader);
        enc.write_str("plasmalogin");
        enc.write_str("wayland");
        enc.write_str("user");
        enc.write_str("KDE");
        enc.write_str(seat);
        enc.write_u32(vtnr);
        enc.write_str("tty2");
        enc.write_str("");
        enc.write_bool(false);
        enc.write_str("");
        enc.write_str("");
        enc.write_array(8, |_| {});
        msg.body = enc.into_vec();
        msg
    }

    #[test]
    fn create_and_release_session_writes_systemd_state_files() {
        let base = scratch_dir("session");
        let mut st = test_state(&base);
        let msg = make_create_session_msg(1000, std::process::id(), "seat0", 2);
        let out = st.handle_message(&msg, &[], 0, 123);
        let reply = out.iter().find(|(m, _)| m.msg_type == MsgType::MethodReturn).expect("MethodReturn");
        let mut dec = reply.0.decoder();
        assert_eq!(dec.read_str().unwrap(), "s1");
        assert_eq!(dec.read_object_path().unwrap(), "/org/freedesktop/login1/session/s1");
        let rt = dec.read_str().unwrap();
        assert_eq!(rt, format!("{base}/run-user/1000"));
        let _fd_idx = dec.read_fd().unwrap();
        assert_eq!(dec.read_u32().unwrap(), 1000);
        assert_eq!(dec.read_str().unwrap(), "seat0");
        assert_eq!(dec.read_u32().unwrap(), 2);
        assert!(!dec.read_bool().unwrap());
        for (_, fds) in out {
            for fd in fds {
                sys::close_quiet(fd);
            }
        }

        let s_txt = std::fs::read_to_string(format!("{base}/run-systemd/sessions/s1")).unwrap();
        assert!(s_txt.contains("UID=1000\n"));
        assert!(s_txt.contains("USER=alice\n"));
        assert!(s_txt.contains("ACTIVE=1\n"));
        assert!(s_txt.contains("SEAT=seat0\n"));
        assert!(s_txt.contains("VTNR=2\n"));
        let seat_txt = std::fs::read_to_string(format!("{base}/run-systemd/seats/seat0")).unwrap();
        assert!(seat_txt.contains("ACTIVE=s1\n"));
        assert!(seat_txt.contains("ACTIVE_UID=1000\n"));
        let user_txt = std::fs::read_to_string(format!("{base}/run-systemd/users/1000")).unwrap();
        assert!(user_txt.contains("NAME=alice\n"));
        assert!(user_txt.contains("DISPLAY=s1\n"));

        // ReleaseSession tears down session files and removes runtime dir when user_mgr disabled.
        let mut rel = Message::method_call(LOGIN_BUS_NAME, MANAGER_PATH, IFACE_MANAGER, "ReleaseSession");
        rel.serial = 2;
        rel.sender = Some(":1.42".to_string());
        let mut renc = Encoder::new(Endian::Little);
        renc.write_str("s1");
        rel.body = renc.into_vec();
        let out2 = st.handle_message(&rel, &[], 0, 123);
        assert!(out2.iter().any(|(m, _)| m.msg_type == MsgType::MethodReturn));
        assert!(!std::path::Path::new(&format!("{base}/run-systemd/sessions/s1")).exists());
        assert!(!std::path::Path::new(&format!("{base}/run-systemd/users/1000")).exists());
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn take_device_enforces_controller_and_seat_device_whitelist() {
        let base = scratch_dir("dev");
        let mut st = test_state(&base);
        let msg = make_create_session_msg(1000, std::process::id(), "seat0", 2);
        let out = st.handle_message(&msg, &[], 0, 123);
        for (_, fds) in out {
            for fd in fds {
                sys::close_quiet(fd);
            }
        }

        // Reject TakeDevice before TakeControl.
        let mut td = Message::method_call(LOGIN_BUS_NAME, "/org/freedesktop/login1/session/s1", IFACE_SESSION, "TakeDevice");
        td.serial = 10;
        td.sender = Some(":1.99".to_string());
        let mut enc = Encoder::new(Endian::Little);
        enc.write_u32(MAJOR_DRM);
        enc.write_u32(0);
        td.body = enc.into_vec();
        let out = st.handle_message(&td, &[], 1000, 999);
        assert_eq!(out[0].0.error_name.as_deref(), Some("org.freedesktop.login1.NotController"));

        // TakeControl succeeds for session UID.
        let mut tc = Message::method_call(LOGIN_BUS_NAME, "/org/freedesktop/login1/session/s1", IFACE_SESSION, "TakeControl");
        tc.serial = 11;
        tc.sender = Some(":1.99".to_string());
        let mut enc = Encoder::new(Endian::Little);
        enc.write_bool(false);
        tc.body = enc.into_vec();
        assert_eq!(st.handle_message(&tc, &[], 1000, 999)[0].0.msg_type, MsgType::MethodReturn);

        // Non-DRM/evdev major (e.g. mem major 1) rejected even when sysfs exists.
        std::fs::create_dir_all(format!("{base}/sys/dev/char/1:3")).unwrap();
        let mut td_bad = Message::method_call(LOGIN_BUS_NAME, "/org/freedesktop/login1/session/s1", IFACE_SESSION, "TakeDevice");
        td_bad.serial = 12;
        td_bad.sender = Some(":1.99".to_string());
        let mut enc = Encoder::new(Endian::Little);
        enc.write_u32(1);
        enc.write_u32(3);
        td_bad.body = enc.into_vec();
        assert_eq!(st.handle_message(&td_bad, &[], 1000, 999)[0].0.error_name.as_deref(), Some("org.freedesktop.DBus.Error.AccessDenied"));

        // DRM device belonging to seat1 in udev db rejected for seat0 session.
        std::fs::create_dir_all(format!("{base}/sys/dev/char/226:0")).unwrap();
        std::fs::create_dir_all(format!("{base}/udev/data")).unwrap();
        std::fs::write(format!("{base}/udev/data/c226:0"), "E:ID_SEAT=seat1\n").unwrap();
        assert_eq!(st.handle_message(&td, &[], 1000, 999)[0].0.error_name.as_deref(), Some("org.freedesktop.DBus.Error.AccessDenied"));
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn inhibit_tracks_lock_until_epfd_hangup() {
        let base = scratch_dir("inh");
        let mut st = test_state(&base);
        let mut inh = Message::method_call(LOGIN_BUS_NAME, MANAGER_PATH, IFACE_MANAGER, "Inhibit");
        inh.serial = 5;
        inh.sender = Some(":1.50".to_string());
        let mut enc = Encoder::new(Endian::Little);
        enc.write_str("shutdown:sleep");
        enc.write_str("plasmashell");
        enc.write_str("updating system");
        enc.write_str("block");
        inh.body = enc.into_vec();
        let out = st.handle_message(&inh, &[], 1000, 500);
        assert_eq!(st.inhibitors.len(), 1);
        assert!(st.has_block_inhibitor("shutdown"));
        assert!(st.has_block_inhibitor("sleep"));
        for (_, fds) in out {
            for fd in fds {
                sys::close_quiet(fd);
            }
        }
        let mut ev_out = Vec::new();
        st.handle_epfd_event(TAG_INHIBIT | 1, &mut ev_out);
        assert!(st.inhibitors.is_empty());
        assert!(!st.has_block_inhibitor("shutdown"));
        let _ = std::fs::remove_dir_all(&base);
    }

    fn close_out(out: Vec<(Message, Vec<RawFd>)>) {
        for (_, fds) in out {
            for fd in fds {
                sys::close_quiet(fd);
            }
        }
    }

    #[test]
    fn power_session_seat_lock_and_set_type_enforce_authz() {
        let base = scratch_dir("authz");
        std::fs::write(
            format!("{base}/passwd"),
            "root:x:0:0:root:/root:/bin/bash\nalice:x:1000:1000:Alice:/home/alice:/bin/bash\nbob:x:1001:1001:Bob:/home/bob:/bin/bash\n",
        )
        .unwrap();
        let cfg = LogindConfig {
            state_root: format!("{base}/run-systemd"),
            user_runtime_root: format!("{base}/run-user"),
            sysfs_root: format!("{base}/sys"),
            dev_root: format!("{base}/dev"),
            udev_root: format!("{base}/udev"),
            ctl_path: format!("{base}/ctl").into_bytes(),
            passwd_path: format!("{base}/passwd"),
            group_path: format!("{base}/group"),
            user_mgr_bin: String::new(),
            user_mgr_enabled: false,
        };
        let mut st = LogindState::new(cfg, -1);

        // No sessions -> non-root PowerOff denied.
        let mut po = Message::method_call(LOGIN_BUS_NAME, MANAGER_PATH, IFACE_MANAGER, "PowerOff");
        po.serial = 1;
        po.sender = Some(":1.10".to_string());
        let mut enc = Encoder::new(Endian::Little);
        enc.write_bool(false);
        po.body = enc.into_vec();
        assert_eq!(st.handle_message(&po, &[], 1000, 100)[0].0.error_name.as_deref(), Some("org.freedesktop.DBus.Error.AccessDenied"));

        // Create s1 for uid 1000 on seat0 (active local).
        let cs1 = make_create_session_msg(1000, std::process::id(), "seat0", 2);
        close_out(st.handle_message(&cs1, &[], 0, 1));

        // Other non-root uid 1001 cannot control s1, seat0, lock all sessions, or power off.
        for (path, iface, member, body) in [
            (MANAGER_PATH, IFACE_MANAGER, "ReleaseSession", { let mut e = Encoder::new(Endian::Little); e.write_str("s1"); e.into_vec() }),
            (MANAGER_PATH, IFACE_MANAGER, "ActivateSession", { let mut e = Encoder::new(Endian::Little); e.write_str("s1"); e.into_vec() }),
            (MANAGER_PATH, IFACE_MANAGER, "LockSession", { let mut e = Encoder::new(Endian::Little); e.write_str("s1"); e.into_vec() }),
            (MANAGER_PATH, IFACE_MANAGER, "LockSessions", Vec::new()),
            (MANAGER_PATH, IFACE_MANAGER, "UnlockSessions", Vec::new()),
            ("/org/freedesktop/login1/seat/seat0", IFACE_SEAT, "Terminate", Vec::new()),
            ("/org/freedesktop/login1/seat/seat0", IFACE_SEAT, "SwitchTo", { let mut e = Encoder::new(Endian::Little); e.write_u32(1); e.into_vec() }),
            ("/org/freedesktop/login1/seat/seat0", IFACE_SEAT, "ActivateSession", { let mut e = Encoder::new(Endian::Little); e.write_str("s1"); e.into_vec() }),
            ("/org/freedesktop/login1/session/s1", IFACE_SESSION, "Activate", Vec::new()),
            ("/org/freedesktop/login1/session/s1", IFACE_SESSION, "Lock", Vec::new()),
            ("/org/freedesktop/login1/session/s1", IFACE_SESSION, "SetType", { let mut e = Encoder::new(Endian::Little); e.write_str("x11"); e.into_vec() }),
            ("/org/freedesktop/login1/session/s1", IFACE_SESSION, "SetIdleHint", { let mut e = Encoder::new(Endian::Little); e.write_bool(true); e.into_vec() }),
        ] {
            let mut m = Message::method_call(LOGIN_BUS_NAME, path, iface, member);
            m.serial = 2;
            m.sender = Some(":1.20".to_string());
            m.body = body;
            assert_eq!(st.handle_message(&m, &[], 1001, 200)[0].0.error_name.as_deref(), Some("org.freedesktop.DBus.Error.AccessDenied"), "{iface}.{member}");
        }
        assert_eq!(st.handle_message(&po, &[], 1001, 200)[0].0.error_name.as_deref(), Some("org.freedesktop.DBus.Error.AccessDenied"));

        // Owner uid 1000 can PowerOff when sole non-root active local session, unless newline-injecting SetType.
        let mut bad_type = Message::method_call(LOGIN_BUS_NAME, "/org/freedesktop/login1/session/s1", IFACE_SESSION, "SetType");
        bad_type.serial = 3;
        bad_type.sender = Some(":1.10".to_string());
        let mut te = Encoder::new(Endian::Little);
        te.write_str("x11\nUID=0");
        bad_type.body = te.into_vec();
        assert_eq!(st.handle_message(&bad_type, &[], 1000, 100)[0].0.error_name.as_deref(), Some("org.freedesktop.DBus.Error.InvalidArgs"));

        assert_eq!(st.handle_message(&po, &[], 1000, 100).last().unwrap().0.msg_type, MsgType::MethodReturn);
        st.pending_power_action = None;

        // With second non-root session (uid 1001), uid 1000 is denied PowerOff, while root (uid 0) succeeds.
        let cs2 = make_create_session_msg(1001, std::process::id(), "", 0);
        close_out(st.handle_message(&cs2, &[], 0, 1));
        assert_eq!(st.handle_message(&po, &[], 1000, 100)[0].0.error_name.as_deref(), Some("org.freedesktop.DBus.Error.AccessDenied"));
        assert_eq!(st.handle_message(&po, &[], 0, 1).last().unwrap().0.msg_type, MsgType::MethodReturn);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn device_verification_take_control_inhibit_and_runtime_dir_hardening() {
        let base = scratch_dir("hardening");
        let mut st = test_state(&base);

        // Symlinked /run/user/1000 rejected cleanly on CreateSession.
        std::fs::create_dir_all(format!("{base}/run-user")).unwrap();
        std::fs::create_dir_all(format!("{base}/target")).unwrap();
        std::os::unix::fs::symlink(format!("{base}/target"), format!("{base}/run-user/1000")).unwrap();
        let cs_bad = make_create_session_msg(1000, std::process::id(), "seat0", 2);
        assert_eq!(st.handle_message(&cs_bad, &[], 0, 1)[0].0.msg_type, MsgType::Error);

        // Create clean session s1.
        let _ = std::fs::remove_file(format!("{base}/run-user/1000"));
        let cs_ok = make_create_session_msg(1000, std::process::id(), "seat0", 2);
        close_out(st.handle_message(&cs_ok, &[], 0, 1));

        // Device validation: reject mice, renderD, missing udev DB; accept Fedora G:seat & E:TAGS=:seat:.
        std::fs::create_dir_all(format!("{base}/sys/dev/char/13:63")).unwrap();
        std::fs::create_dir_all(format!("{base}/sys/dev/char/13:64")).unwrap();
        std::fs::create_dir_all(format!("{base}/sys/dev/char/226:0")).unwrap();
        std::fs::create_dir_all(format!("{base}/sys/dev/char/226:128")).unwrap();
        std::fs::create_dir_all(format!("{base}/udev/data")).unwrap();
        std::fs::write(format!("{base}/sys/dev/char/13:63/uevent"), "DEVNAME=input/mice\n").unwrap();
        std::fs::write(format!("{base}/udev/data/c13:63"), "G:seat\n").unwrap();
        assert!(st.verify_device_on_seat(13, 63, "seat0").is_err());

        std::fs::write(format!("{base}/sys/dev/char/226:128/uevent"), "DEVNAME=dri/renderD128\n").unwrap();
        std::fs::write(format!("{base}/udev/data/c226:128"), "G:seat\n").unwrap();
        assert!(st.verify_device_on_seat(226, 128, "seat0").is_err());

        std::fs::write(format!("{base}/sys/dev/char/226:0/uevent"), "DEVNAME=dri/card0\n").unwrap();
        assert!(st.verify_device_on_seat(226, 0, "seat0").is_err()); // missing udev db
        std::fs::write(format!("{base}/udev/data/c226:0"), "G:seat\n").unwrap();
        assert_eq!(st.verify_device_on_seat(226, 0, "seat0").unwrap(), DeviceKind::Drm);
        assert!(st.verify_device_on_seat(226, 0, "seat1").is_err());

        std::fs::write(format!("{base}/sys/dev/char/13:64/uevent"), "DEVNAME=input/event0\n").unwrap();
        std::fs::write(format!("{base}/udev/data/c13:64"), "E:TAGS=:uaccess:seat:\n").unwrap();
        assert_eq!(st.verify_device_on_seat(13, 64, "seat0").unwrap(), DeviceKind::Evdev);

        // TakeControl(force=true) denied for non-root, spoofed NameOwnerChanged ignored.
        let mut tc1 = Message::method_call(LOGIN_BUS_NAME, "/org/freedesktop/login1/session/s1", IFACE_SESSION, "TakeControl");
        tc1.serial = 20;
        tc1.sender = Some(":1.50".to_string());
        let mut e0 = Encoder::new(Endian::Little);
        e0.write_bool(false);
        tc1.body = e0.into_vec();
        assert_eq!(st.handle_message(&tc1, &[], 1000, 100)[0].0.msg_type, MsgType::MethodReturn);

        let mut tc_force = tc1.clone();
        tc_force.sender = Some(":1.51".to_string());
        let mut e1 = Encoder::new(Endian::Little);
        e1.write_bool(true);
        tc_force.body = e1.into_vec();
        assert_eq!(st.handle_message(&tc_force, &[], 1000, 101)[0].0.error_name.as_deref(), Some("org.freedesktop.DBus.Error.AccessDenied"));

        let mut spoof_noc = Message::signal("/org/freedesktop/DBus", IFACE_DBUS, "NameOwnerChanged");
        spoof_noc.sender = Some(":1.99".to_string());
        let mut se = Encoder::new(Endian::Little);
        se.write_str(":1.50");
        se.write_str(":1.50");
        se.write_str("");
        spoof_noc.body = se.into_vec();
        st.handle_message(&spoof_noc, &[], 0, 1);
        assert_eq!(st.sessions[0].controller.as_deref(), Some(":1.50"));

        // Root TakeControl(force=true) succeeds.
        assert_eq!(st.handle_message(&tc_force, &[], 0, 1)[0].0.msg_type, MsgType::MethodReturn);
        assert_eq!(st.sessions[0].controller.as_deref(), Some(":1.51"));

        // Inhibit validates tokens and caps per-UID count at 16.
        let mut bad_inh = Message::method_call(LOGIN_BUS_NAME, MANAGER_PATH, IFACE_MANAGER, "Inhibit");
        bad_inh.sender = Some(":1.51".to_string());
        let mut bie = Encoder::new(Endian::Little);
        bie.write_str("shutdown:not-valid");
        bie.write_str("app");
        bie.write_str("why");
        bie.write_str("block");
        bad_inh.body = bie.into_vec();
        assert_eq!(st.handle_message(&bad_inh, &[], 1000, 100)[0].0.error_name.as_deref(), Some("org.freedesktop.DBus.Error.InvalidArgs"));

        let mut good_inh = Message::method_call(LOGIN_BUS_NAME, MANAGER_PATH, IFACE_MANAGER, "Inhibit");
        good_inh.sender = Some(":1.51".to_string());
        let mut gie = Encoder::new(Endian::Little);
        gie.write_str("shutdown");
        gie.write_str("app");
        gie.write_str("why");
        gie.write_str("block");
        good_inh.body = gie.into_vec();
        for _ in 0..16 {
            let out = st.handle_message(&good_inh, &[], 1000, 100);
            assert_eq!(out[0].0.msg_type, MsgType::MethodReturn);
            close_out(out);
        }
        assert_eq!(st.handle_message(&good_inh, &[], 1000, 100)[0].0.error_name.as_deref(), Some("org.freedesktop.DBus.Error.LimitsExceeded"));

        // resolve_caller fails closed to u32::MAX on empty sender.
        let [s_a, s_b] = sys::socketpair(sys::SOCK_STREAM).unwrap();
        let mut dummy_conn = BusConn::from_fd(s_a);
        assert_eq!(st.resolve_caller(&mut dummy_conn, ""), (u32::MAX, 0));
        sys::close_quiet(s_b);

        let _ = std::fs::remove_dir_all(&base);
    }
}

//! Pure-Rust `org.freedesktop.login1` seat, session, VT, and power daemon
//! (`graninit-compat logind`), plus `locale1` / `hostname1` / `timedate1`.
//!
//! Supports SDDM (Wayland `kwin_wayland` greeter + user session handoff),
//! `pam_systemd.so` (`CreateSession` & `CreateSessionWithPIDFD`), KWin
//! (`GetSessionByPID` via `/proc/<pid>/cgroup`, `TakeControl`, `TakeDevice`,
//! `ReleaseDevice`, `PauseDeviceComplete`, `SwitchTo`), Polkit, UDisks2, and UPower.

use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;
use graninit::client;
use graninit::exec::ExecSetup;
use graninit::sys::{self, EpollEvent, RawFd};

use crate::dbus_wire::{
    BusConn, Decoder, Encoder, Message, MSG_ERROR, MSG_METHOD_CALL, MSG_METHOD_RETURN,
};

const LOGIN_BUS: &str = "org.freedesktop.login1";
const IFACE_MANAGER: &str = "org.freedesktop.login1.Manager";
const IFACE_SEAT: &str = "org.freedesktop.login1.Seat";
const IFACE_SESSION: &str = "org.freedesktop.login1.Session";
const IFACE_USER: &str = "org.freedesktop.login1.User";
const IFACE_LOCALE: &str = "org.freedesktop.locale1";
const IFACE_HOSTNAME: &str = "org.freedesktop.hostname1";
const IFACE_PROPS: &str = "org.freedesktop.DBus.Properties";
const IFACE_INTROSPECT: &str = "org.freedesktop.DBus.Introspectable";
const IFACE_PEER: &str = "org.freedesktop.DBus.Peer";

const MAJOR_INPUT: u32 = 13;
const MAJOR_DRM: u32 = 226;
const DRM_IOCTL_SET_MASTER: usize = 0x641e;
const DRM_IOCTL_DROP_MASTER: usize = 0x641f;
const EVIOCREVOKE: usize = 0x4004_4591;
const VT_ACTIVATE: usize = 0x5606;

const EV_DBUS: u64 = 1;
const EV_VT_ACTIVE: u64 = 2;
const EV_FIFO_BASE: u64 = 100;

#[derive(Clone, Debug)]
pub struct PasswdEntry {
    name: String,
    gid: u32,
    home: String,
    shell: String,
}

pub fn lookup_uid(uid: u32) -> PasswdEntry {
    if let Ok(raw) = sys::read_file(b"/etc/passwd", 4 << 20) {
        if let Ok(text) = core::str::from_utf8(&raw) {
            for line in text.lines() {
                let mut f = line.split(':');
                let (Some(name), Some(_), Some(u_s), Some(g_s), Some(_), Some(home), Some(shell)) =
                    (f.next(), f.next(), f.next(), f.next(), f.next(), f.next(), f.next())
                else { continue };
                if u_s.parse::<u32>().ok() == Some(uid) {
                    return PasswdEntry {
                        name: name.to_string(),
                        gid: g_s.parse().unwrap_or(uid),
                        home: if home.is_empty() { "/".into() } else { home.to_string() },
                        shell: if shell.is_empty() { "/bin/sh".into() } else { shell.to_string() },
                    };
                }
            }
        }
    }
    PasswdEntry { name: format!("uid{uid}"), gid: uid, home: "/".into(), shell: "/bin/sh".into() }
}

/// Parses supplementary GIDs for `username` from `/etc/group` text.
pub fn parse_user_groups(group_text: &str, username: &str, primary_gid: u32) -> Vec<u32> {
    let mut gids = Vec::new();
    gids.push(primary_gid);
    for line in group_text.lines() {
        let mut f = line.split(':');
        let (Some(_name), Some(_pw), Some(gid_s), Some(members)) =
            (f.next(), f.next(), f.next(), f.next())
        else { continue };
        if members.split(',').any(|m| m.trim() == username) {
            if let Ok(g) = gid_s.trim().parse::<u32>() {
                if !gids.contains(&g) {
                    gids.push(g);
                }
            }
        }
    }
    gids
}

fn lookup_user_groups(username: &str, primary_gid: u32) -> Vec<u32> {
    if let Ok(raw) = sys::read_file(b"/etc/group", 4 << 20) {
        if let Ok(text) = core::str::from_utf8(&raw) {
            return parse_user_groups(text, username, primary_gid);
        }
    }
    alloc::vec![primary_gid]
}

/// Parses `/sys/class/tty/tty0/active` (e.g. `"tty2\n"`) into a VT number.
pub fn parse_active_vt(text: &str) -> Option<u32> {
    text.trim().strip_prefix("tty")?.parse::<u32>().ok().filter(|&n| n > 0)
}

fn read_active_vt(fd: RawFd) -> Option<u32> {
    if fd < 0 {
        return None;
    }
    let _ = sys::seek_to(fd, 0);
    let mut buf = [0u8; 32];
    let n = sys::read(fd, &mut buf).ok()?;
    let text = core::str::from_utf8(&buf[..n]).ok()?;
    parse_active_vt(text)
}

fn current_active_vt() -> Option<u32> {
    let raw = sys::read_file(b"/sys/class/tty/tty0/active", 32).ok()?;
    parse_active_vt(core::str::from_utf8(&raw).ok()?)
}

fn switch_vt(vtnr: u32) {
    if vtnr == 0 {
        return;
    }
    if current_active_vt() == Some(vtnr) {
        return;
    }
    if let Ok(tty0) = sys::open(b"/dev/tty0", sys::o::RDWR | sys::o::CLOEXEC | sys::o::NOCTTY, 0) {
        let rc = sys::ioctl_us(tty0, VT_ACTIVATE, vtnr as usize);
        let _ = sys::write_all(2, format!("logind: switch_vt tty{vtnr} ok={}\n", rc.is_ok()).as_bytes());
        sys::close_quiet(tty0);
    }
}

/// Extracts `c1` from `/proc/<pid>/cgroup` containing `.../session-c1.scope`.
pub fn parse_session_from_cgroup(cgroup_text: &str) -> Option<String> {
    for line in cgroup_text.lines() {
        if let Some(pos) = line.find("session-") {
            let rest = &line[pos + 8..];
            if let Some(end) = rest.find(".scope") {
                let id = &rest[..end];
                if !id.is_empty() {
                    return Some(id.to_string());
                }
            }
        }
    }
    None
}

fn pid_from_pidfd(fd: RawFd) -> u32 {
    let path = format!("/proc/self/fdinfo/{fd}");
    if let Ok(raw) = sys::read_file(path.as_bytes(), 4096) {
        if let Ok(text) = core::str::from_utf8(&raw) {
            for line in text.lines() {
                if let Some(rest) = line.strip_prefix("Pid:") {
                    if let Ok(p) = rest.trim().parse::<u32>() {
                        return p;
                    }
                }
            }
        }
    }
    0
}

#[derive(Clone, Debug)]
struct TrackedDev {
    major: u32,
    minor: u32,
    fd: RawFd,
}

#[allow(dead_code)]
#[derive(Clone, Debug)]
struct Session {
    id: String,
    uid: u32,
    gid: u32,
    user: String,
    leader: u32,
    vtnr: u32,
    seat: String,
    class: String,
    session_type: String,
    service: String,
    desktop: String,
    tty: String,
    display: String,
    active: bool,
    fifo_read: RawFd,
    user_mgr_pid: i32,
    devices: Vec<TrackedDev>,
}

impl Session {
    fn obj_path(&self) -> String {
        format!("/org/freedesktop/login1/session/{}", self.id)
    }

    fn release_all_devices(&mut self) {
        for dev in self.devices.drain(..) {
            if dev.fd >= 0 {
                if dev.major == MAJOR_DRM {
                    let _ = sys::ioctl_us(dev.fd, DRM_IOCTL_DROP_MASTER, 0);
                } else if dev.major == MAJOR_INPUT {
                    let _ = sys::ioctl_us(dev.fd, EVIOCREVOKE, 0);
                }
                sys::close_quiet(dev.fd);
            }
        }
    }
}

fn ensure_runtime_tree() {
    for dir in [
        b"/run/systemd".as_slice(),
        b"/run/systemd/system",
        b"/run/systemd/seats",
        b"/run/systemd/sessions",
        b"/run/systemd/users",
        b"/run/systemd/inhibit",
        b"/run/user",
    ] {
        let _ = sys::mkdirs(dir, 0o755);
    }
    write_seat0_state(None, &[]);
}

fn write_seat0_state(active: Option<&str>, sessions: &[Session]) {
    let ids: Vec<&str> = sessions.iter().map(|s| s.id.as_str()).collect();
    let mut body = String::from("IS_SEAT0=1\nIS_VTCONSOLE=1\nCAN_MULTI_SESSION=1\nCAN_TTY=1\nCAN_GRAPHICAL=1\n");
    if let Some(a) = active {
        body.push_str(&format!("ACTIVE={a}\n"));
        if let Some(s) = sessions.iter().find(|s| s.id == a) {
            body.push_str(&format!("ACTIVE_UID={}\n", s.uid));
        }
    }
    if !ids.is_empty() {
        body.push_str(&format!("SESSIONS={}\n", ids.join(" ")));
        let uids: Vec<String> = sessions.iter().map(|s| s.uid.to_string()).collect();
        body.push_str(&format!("UIDS={}\n", uids.join(" ")));
    }
    let _ = sys::write_file(b"/run/systemd/seats/seat0", body.as_bytes(), 0o644);
}

fn write_session_state(s: &Session) {
    let body = format!(
        "UID={}\nUSER={}\nACTIVE={}\nSTATE={}\nREMOTE=0\nTYPE={}\nCLASS={}\nSEAT={}\nVTNR={}\nLEADER={}\nRUNTIME=/run/user/{}\n",
        s.uid, s.user, if s.active { 1 } else { 0 }, if s.active { "active" } else { "online" },
        s.session_type, s.class, s.seat, s.vtnr, s.leader, s.uid
    );
    let _ = sys::write_file(format!("/run/systemd/sessions/{}", s.id).as_bytes(), body.as_bytes(), 0o644);
    let ubody = format!(
        "NAME={}\nSTATE=active\nRUNTIME=/run/user/{}\nDISPLAY={}\nSESSIONS={}\nSEATS={}\nACTIVE_SESSIONS={}\n",
        s.user, s.uid, s.id, s.id, s.seat, s.id
    );
    let _ = sys::write_file(format!("/run/systemd/users/{}", s.uid).as_bytes(), ubody.as_bytes(), 0o644);
}

fn prepare_user_runtime_dir(uid: u32, gid: u32) -> String {
    let dir = format!("/run/user/{uid}");
    let _ = sys::mkdirs(dir.as_bytes(), 0o700);
    let already_mounted = sys::stat(dir.as_bytes())
        .ok()
        .zip(sys::stat(b"/run/user").ok())
        .map_or(false, |(a, b)| a.dev != b.dev);
    if !already_mounted {
        let opts = format!("mode=0700,uid={uid},gid={gid},size=10%");
        let _ = sys::mount(Some(b"tmpfs"), dir.as_bytes(), Some(b"tmpfs"), sys::MS_NOSUID | sys::MS_NODEV, Some(opts.as_bytes()));
    }
    let _ = sys::chown_path(dir.as_bytes(), uid, gid);
    let _ = sys::chmod_path(dir.as_bytes(), 0o700);
    dir
}

fn place_session_cgroup(uid: u32, session_id: &str, leader: u32) {
    let cg = format!("/sys/fs/cgroup/user.slice/user-{uid}.slice/session-{session_id}.scope");
    let _ = sys::mkdirs(cg.as_bytes(), 0o755);
    let procs = format!("{cg}/cgroup.procs");
    let _ = sys::write_attr(procs.as_bytes(), format!("{leader}\n").as_bytes());
}

fn spawn_user_manager(uid: u32, pw: &PasswdEntry, runtime_dir: &str) -> i32 {
    if uid == 0 {
        return 0;
    }
    let argv = [String::from("/usr/local/sbin/graninit"), String::from("--user")];
    let env = [
        (String::from("HOME"), pw.home.clone()),
        (String::from("USER"), pw.name.clone()),
        (String::from("LOGNAME"), pw.name.clone()),
        (String::from("SHELL"), pw.shell.clone()),
        (String::from("XDG_RUNTIME_DIR"), runtime_dir.to_string()),
        (String::from("DBUS_SESSION_BUS_ADDRESS"), format!("unix:path={runtime_dir}/bus")),
        (String::from("PATH"), graninit::manager::DEFAULT_PATH.to_string()),
    ];
    let Ok(mut setup) = ExecSetup::new(&argv, &env) else { return 0 };
    let groups = lookup_user_groups(&pw.name, pw.gid);
    setup.set_user((uid, pw.gid, groups));
    let null = sys::open(b"/dev/null", sys::o::RDWR | sys::o::CLOEXEC, 0).unwrap_or(0);
    let fds = [(null, 0), (null, 1), (null, 2)];
    let pid = match setup.spawn(&fds, None, true) {
        Ok(p) => p,
        Err(e) => {
            let _ = sys::write_all(2, format!("logind: spawn_user_manager uid={uid} FAILED: {e:?}\n").as_bytes());
            if null > 2 { sys::close_quiet(null); }
            return 0;
        }
    };
    if null > 2 { sys::close_quiet(null); }
    // Wait up to 500ms for $XDG_RUNTIME_DIR/bus so pam_systemd.so exports DBUS_SESSION_BUS_ADDRESS.
    let bus = format!("{runtime_dir}/bus");
    let mut bus_ready = false;
    for _ in 0..50 {
        if sys::stat(bus.as_bytes()).is_ok() {
            bus_ready = true;
            break;
        }
        sys::clock_nanosleep(sys::CLOCK_MONOTONIC, 10_000_000);
    }
    let _ = sys::write_all(2, format!("logind: spawn_user_manager uid={uid} pid={pid} bus_ready={bus_ready}\n").as_bytes());
    pid
}

const POSIX_ACL_ACCESS: &[u8] = b"system.posix_acl_access";

/// Encodes a Linux `system.posix_acl_access` xattr granting `rw-` to `uid`
/// while preserving owner/group/other permission bits from `mode`.
pub fn build_uaccess_acl(mode: u32, uid: u32) -> [u8; 44] {
    let mut buf = [0u8; 44];
    let u_perm = ((mode >> 6) & 7) as u16;
    let g_perm = ((mode >> 3) & 7) as u16;
    let o_perm = (mode & 7) as u16;
    let mask_perm = g_perm | 6;
    let put = |b: &mut [u8], off: usize, tag: u16, perm: u16, id: u32| {
        b[off..off + 2].copy_from_slice(&tag.to_le_bytes());
        b[off + 2..off + 4].copy_from_slice(&perm.to_le_bytes());
        b[off + 4..off + 8].copy_from_slice(&id.to_le_bytes());
    };
    buf[0..4].copy_from_slice(&2u32.to_le_bytes()); // POSIX_ACL_XATTR_VERSION
    put(&mut buf, 4, 0x01, u_perm, u32::MAX);       // ACL_USER_OBJ
    put(&mut buf, 12, 0x02, 6, uid);                // ACL_USER (rw-)
    put(&mut buf, 20, 0x04, g_perm, u32::MAX);      // ACL_GROUP_OBJ
    put(&mut buf, 28, 0x10, mask_perm, u32::MAX);   // ACL_MASK
    put(&mut buf, 36, 0x20, o_perm, u32::MAX);      // ACL_OTHER
    buf
}

fn set_dev_uaccess(path: &[u8], uid: Option<u32>) {
    let Ok(st) = sys::stat(path) else { return };
    if !st.is_char() {
        return;
    }
    match uid {
        Some(u) if u != 0 && u != st.uid => {
            let acl = build_uaccess_acl(st.mode, u);
            let _ = sys::setxattr(path, POSIX_ACL_ACCESS, &acl, 0);
        }
        _ => {
            let _ = sys::removexattr(path, POSIX_ACL_ACCESS);
        }
    }
}

/// Applies `systemd-logind` `uaccess` POSIX ACLs on seat0 DRM, audio, video,
/// HID, and KVM device nodes for the active foreground session's UID.
fn apply_seat_uaccess(active_uid: Option<u32>) {
    for (dir, prefix) in [
        ("/dev/dri", "card"),
        ("/dev/snd", ""),
        ("/dev", "video"),
        ("/dev", "hidraw"),
        ("/dev/input", "js"),
    ] {
        let _ = sys::read_dir_each(dir.as_bytes(), |name, _| {
            if let Ok(n) = core::str::from_utf8(name) {
                if n != "." && n != ".." && (prefix.is_empty() || n.starts_with(prefix)) {
                    let p = format!("{dir}/{n}");
                    set_dev_uaccess(p.as_bytes(), active_uid);
                }
            }
            true
        });
    }
    set_dev_uaccess(b"/dev/kvm", active_uid);
}

fn open_device_by_majmin(major: u32, minor: u32, set_master: bool) -> Option<(RawFd, i32)> {
    if major != MAJOR_DRM && major != MAJOR_INPUT {
        return None;
    }
    let dir = if major == MAJOR_DRM { "/dev/dri" } else { "/dev/input" };
    let mut found: Option<String> = None;
    let _ = sys::read_dir_each(dir.as_bytes(), |name, _| {
        if let Ok(n) = core::str::from_utf8(name) {
            let p = format!("{dir}/{n}");
            if let Ok(st) = sys::stat(p.as_bytes()) {
                let rdev = st.rdev;
                let maj = ((rdev >> 8) & 0xfff) as u32 | (((rdev >> 32) & !0xfff) as u32);
                let min = (rdev & 0xff) as u32 | (((rdev >> 12) & !0xff) as u32);
                if maj == major && min == minor {
                    found = Some(p);
                    return false;
                }
            }
        }
        true
    });
    let path = found?;
    let fd = sys::open(path.as_bytes(), sys::o::RDWR | sys::o::CLOEXEC | sys::o::NONBLOCK, 0).ok()?;
    let master_rc = if major == MAJOR_DRM && set_master {
        match sys::ioctl_us(fd, DRM_IOCTL_SET_MASTER, 0) {
            Ok(_) => 0,
            Err(e) => e.0,
        }
    } else {
        0
    };
    Some((fd, master_rc))
}

fn reply(conn: &mut BusConn, req: &Message, sig: &str, body: Vec<u8>, fds: Vec<RawFd>) {
    let mut r = Message {
        msg_type: MSG_METHOD_RETURN,
        reply_serial: Some(req.serial),
        destination: req.sender.clone(),
        signature: sig.into(),
        body,
        fds,
        ..Default::default()
    };
    let _ = conn.send(&mut r);
}

fn reply_err(conn: &mut BusConn, req: &Message, err_name: &str, detail: &str) {
    let mut enc = Encoder::new();
    enc.push_str(detail);
    let mut r = Message {
        msg_type: MSG_ERROR,
        error_name: Some(err_name.into()),
        reply_serial: Some(req.serial),
        destination: req.sender.clone(),
        signature: "s".into(),
        body: enc.buf,
        ..Default::default()
    };
    let _ = conn.send(&mut r);
}

fn read_keymap() -> String {
    if let Ok(raw) = sys::read_file(b"/etc/vconsole.conf", 4096) {
        if let Ok(text) = core::str::from_utf8(&raw) {
            for line in text.lines() {
                if let Some(v) = line.strip_prefix("KEYMAP=") {
                    return v.trim().trim_matches('"').to_string();
                }
            }
        }
    }
    "us".into()
}

fn introspect_xml(path: &str) -> &'static str {
    if path.starts_with("/org/freedesktop/login1/seat/") {
        r#"<!DOCTYPE node PUBLIC "-//freedesktop//DTD D-BUS Object Introspection 1.0//EN" "http://www.freedesktop.org/standards/dbus/1.0/introspect.dtd">
<node>
  <interface name="org.freedesktop.login1.Seat">
    <method name="SwitchTo"><arg name="vtnr" type="u" direction="in"/></method>
    <method name="ActivateSession"><arg name="session_id" type="s" direction="in"/></method>
    <method name="Terminate"/>
    <property name="Id" type="s" access="read"/>
    <property name="CanMultiSession" type="b" access="read"/>
    <property name="CanTTY" type="b" access="read"/>
    <property name="CanGraphical" type="b" access="read"/>
    <property name="ActiveSession" type="(so)" access="read"/>
    <property name="Sessions" type="a(so)" access="read"/>
  </interface>
  <interface name="org.freedesktop.DBus.Properties">
    <method name="Get"><arg type="s" direction="in"/><arg type="s" direction="in"/><arg type="v" direction="out"/></method>
    <method name="GetAll"><arg type="s" direction="in"/><arg type="a{sv}" direction="out"/></method>
    <signal name="PropertiesChanged"><arg type="s"/><arg type="a{sv}"/><arg type="as"/></signal>
  </interface>
</node>"#
    } else if path.starts_with("/org/freedesktop/login1/session/") {
        r#"<!DOCTYPE node PUBLIC "-//freedesktop//DTD D-BUS Object Introspection 1.0//EN" "http://www.freedesktop.org/standards/dbus/1.0/introspect.dtd">
<node>
  <interface name="org.freedesktop.login1.Session">
    <method name="TakeControl"><arg name="force" type="b" direction="in"/></method>
    <method name="ReleaseControl"/>
    <method name="TakeDevice"><arg name="major" type="u" direction="in"/><arg name="minor" type="u" direction="in"/><arg name="fd" type="h" direction="out"/><arg name="inactive" type="b" direction="out"/></method>
    <method name="ReleaseDevice"><arg name="major" type="u" direction="in"/><arg name="minor" type="u" direction="in"/></method>
    <method name="PauseDeviceComplete"><arg name="major" type="u" direction="in"/><arg name="minor" type="u" direction="in"/></method>
    <method name="Activate"/>
    <method name="Terminate"/>
    <method name="Lock"/>
    <method name="Unlock"/>
    <method name="SetIdleHint"><arg name="idle" type="b" direction="in"/></method>
    <signal name="PauseDevice"><arg type="u"/><arg type="u"/><arg type="s"/></signal>
    <signal name="ResumeDevice"><arg type="u"/><arg type="u"/><arg type="h"/></signal>
    <signal name="Lock"/>
    <signal name="Unlock"/>
    <property name="Id" type="s" access="read"/>
    <property name="Name" type="s" access="read"/>
    <property name="User" type="(uo)" access="read"/>
    <property name="Seat" type="(so)" access="read"/>
    <property name="VTNr" type="u" access="read"/>
    <property name="Active" type="b" access="read"/>
    <property name="State" type="s" access="read"/>
    <property name="Type" type="s" access="read"/>
    <property name="Class" type="s" access="read"/>
    <property name="Remote" type="b" access="read"/>
  </interface>
  <interface name="org.freedesktop.DBus.Properties">
    <method name="Get"><arg type="s" direction="in"/><arg type="s" direction="in"/><arg type="v" direction="out"/></method>
    <method name="GetAll"><arg type="s" direction="in"/><arg type="a{sv}" direction="out"/></method>
    <signal name="PropertiesChanged"><arg type="s"/><arg type="a{sv}"/><arg type="as"/></signal>
  </interface>
</node>"#
    } else if path == "/org/freedesktop/locale1" {
        r#"<!DOCTYPE node PUBLIC "-//freedesktop//DTD D-BUS Object Introspection 1.0//EN" "http://www.freedesktop.org/standards/dbus/1.0/introspect.dtd">
<node>
  <interface name="org.freedesktop.locale1">
    <property name="Locale" type="as" access="read"/>
    <property name="VConsoleKeymap" type="s" access="read"/>
    <property name="X11Layout" type="s" access="read"/>
    <property name="X11Model" type="s" access="read"/>
    <property name="X11Variant" type="s" access="read"/>
    <property name="X11Options" type="s" access="read"/>
  </interface>
  <interface name="org.freedesktop.DBus.Properties">
    <method name="Get"><arg type="s" direction="in"/><arg type="s" direction="in"/><arg type="v" direction="out"/></method>
    <method name="GetAll"><arg type="s" direction="in"/><arg type="a{sv}" direction="out"/></method>
  </interface>
</node>"#
    } else {
        r#"<!DOCTYPE node PUBLIC "-//freedesktop//DTD D-BUS Object Introspection 1.0//EN" "http://www.freedesktop.org/standards/dbus/1.0/introspect.dtd">
<node>
  <interface name="org.freedesktop.login1.Manager">
    <method name="GetSession"><arg type="s" direction="in"/><arg type="o" direction="out"/></method>
    <method name="GetSessionByPID"><arg type="u" direction="in"/><arg type="o" direction="out"/></method>
    <method name="GetSeat"><arg type="s" direction="in"/><arg type="o" direction="out"/></method>
    <method name="GetUser"><arg type="u" direction="in"/><arg type="o" direction="out"/></method>
    <method name="ListSessions"><arg type="a(susso)" direction="out"/></method>
    <method name="ListSeats"><arg type="a(so)" direction="out"/></method>
    <method name="ListUsers"><arg type="a(uso)" direction="out"/></method>
    <method name="ActivateSession"><arg type="s" direction="in"/></method>
    <method name="ActivateSessionOnSeat"><arg type="s" direction="in"/><arg type="s" direction="in"/></method>
    <method name="TerminateSession"><arg type="s" direction="in"/></method>
    <method name="ReleaseSession"><arg type="s" direction="in"/></method>
    <method name="CanPowerOff"><arg type="s" direction="out"/></method>
    <method name="CanReboot"><arg type="s" direction="out"/></method>
    <method name="CanHalt"><arg type="s" direction="out"/></method>
    <method name="CanSuspend"><arg type="s" direction="out"/></method>
    <method name="PowerOff"><arg type="b" direction="in"/></method>
    <method name="Reboot"><arg type="b" direction="in"/></method>
    <method name="Halt"><arg type="b" direction="in"/></method>
    <method name="Suspend"><arg type="b" direction="in"/></method>
    <method name="Inhibit"><arg type="s" direction="in"/><arg type="s" direction="in"/><arg type="s" direction="in"/><arg type="s" direction="in"/><arg type="h" direction="out"/></method>
    <signal name="SessionNew"><arg type="s"/><arg type="o"/></signal>
    <signal name="SessionRemoved"><arg type="s"/><arg type="o"/></signal>
    <signal name="SeatNew"><arg type="s"/><arg type="o"/></signal>
    <signal name="PrepareForSleep"><arg type="b"/></signal>
  </interface>
  <interface name="org.freedesktop.DBus.Properties">
    <method name="Get"><arg type="s" direction="in"/><arg type="s" direction="in"/><arg type="v" direction="out"/></method>
    <method name="GetAll"><arg type="s" direction="in"/><arg type="a{sv}" direction="out"/></method>
  </interface>
</node>"#
    }
}

fn find_session_by_pid<'a>(sessions: &'a [Session], pid: u32) -> Option<&'a Session> {
    if pid > 0 {
        if let Ok(raw) = sys::read_file(format!("/proc/{pid}/cgroup").as_bytes(), 4096) {
            if let Ok(text) = core::str::from_utf8(&raw) {
                if let Some(id) = parse_session_from_cgroup(text) {
                    if let Some(s) = sessions.iter().find(|s| s.id == id) {
                        return Some(s);
                    }
                }
            }
        }
        if let Some(s) = sessions.iter().find(|s| s.leader == pid) {
            return Some(s);
        }
    }
    sessions.iter().rev().find(|s| s.active).or_else(|| sessions.last())
}

fn emit_session_active_changed(conn: &mut BusConn, sess: &Session) {
    let mut enc = Encoder::new();
    enc.push_str(IFACE_SESSION);
    enc.push_array(8, |e| {
        e.push_dict_entry("Active", |e2| e2.push_variant_bool(sess.active));
        e.push_dict_entry("State", |e2| e2.push_variant_str(if sess.active { "active" } else { "online" }));
    });
    enc.push_str_array(&[]);
    let _ = conn.emit_signal(&sess.obj_path(), IFACE_PROPS, "PropertiesChanged", "sa{sv}as", enc.buf, Vec::new());
}

fn emit_seat_active_changed(conn: &mut BusConn, sessions: &[Session]) {
    let mut enc = Encoder::new();
    enc.push_str(IFACE_SEAT);
    enc.push_array(8, |e| {
        e.push_dict_entry("ActiveSession", |e2| {
            if let Some(s) = sessions.iter().rev().find(|s| s.active) {
                e2.push_variant_struct_so(&s.id, &s.obj_path());
            } else {
                e2.push_variant_struct_so("", "/");
            }
        });
    });
    enc.push_str_array(&[]);
    let _ = conn.emit_signal("/org/freedesktop/login1/seat/seat0", IFACE_PROPS, "PropertiesChanged", "sa{sv}as", enc.buf, Vec::new());
}

/// Drops DRM master, revokes input fds, and notifies the compositor via `PauseDevice`
/// and `PropertiesChanged(Active=false)` so another session or VT can take over cleanly.
fn pause_session(conn: &mut BusConn, sess: &mut Session) {
    sess.active = false;
    write_session_state(sess);
    let obj_path = sess.obj_path();
    let _ = sys::write_all(2, format!("logind: pause session {} ({} devices)\n", sess.id, sess.devices.len()).as_bytes());
    for dev in &mut sess.devices {
        if dev.major == MAJOR_DRM {
            if dev.fd >= 0 {
                let _ = sys::ioctl_us(dev.fd, DRM_IOCTL_DROP_MASTER, 0);
            }
        } else if dev.major == MAJOR_INPUT && dev.fd >= 0 {
            let _ = sys::ioctl_us(dev.fd, EVIOCREVOKE, 0);
            sys::close_quiet(dev.fd);
            dev.fd = -1;
        }
        let mut enc = Encoder::new();
        enc.push_u32(dev.major);
        enc.push_u32(dev.minor);
        enc.push_str("force");
        let _ = conn.emit_signal(&obj_path, IFACE_SESSION, "PauseDevice", "uus", enc.buf, Vec::new());
    }
    emit_session_active_changed(conn, sess);
}

/// Restores DRM master and fresh input fds for a previously paused session.
fn resume_session(conn: &mut BusConn, sess: &mut Session) {
    sess.active = true;
    write_session_state(sess);
    let obj_path = sess.obj_path();
    let _ = sys::write_all(2, format!("logind: resume session {} ({} devices)\n", sess.id, sess.devices.len()).as_bytes());
    for dev in &mut sess.devices {
        if dev.major == MAJOR_DRM {
            if dev.fd >= 0 {
                let _ = sys::ioctl_us(dev.fd, DRM_IOCTL_SET_MASTER, 0);
                let mut enc = Encoder::new();
                enc.push_u32(dev.major);
                enc.push_u32(dev.minor);
                enc.push_u32(0);
                let _ = conn.emit_signal(&obj_path, IFACE_SESSION, "ResumeDevice", "uuh", enc.buf, alloc::vec![dev.fd]);
            }
        } else if dev.major == MAJOR_INPUT {
            if let Some((new_fd, _)) = open_device_by_majmin(dev.major, dev.minor, false) {
                dev.fd = new_fd;
                let mut enc = Encoder::new();
                enc.push_u32(dev.major);
                enc.push_u32(dev.minor);
                enc.push_u32(0);
                let _ = conn.emit_signal(&obj_path, IFACE_SESSION, "ResumeDevice", "uuh", enc.buf, alloc::vec![new_fd]);
            }
        }
    }
    emit_session_active_changed(conn, sess);
}

fn activate_session_by_id(conn: &mut BusConn, sessions: &mut [Session], target_id: &str, do_vt_switch: bool) {
    for s in sessions.iter_mut() {
        if s.id != target_id && s.active {
            pause_session(conn, s);
        }
    }
    let mut target_vtnr = 0u32;
    let mut target_uid = None;
    if let Some(s) = sessions.iter_mut().find(|s| s.id == target_id) {
        target_vtnr = s.vtnr;
        target_uid = Some(s.uid);
        if !s.active {
            resume_session(conn, s);
        }
    }
    let active_id = sessions.iter().rev().find(|s| s.active).map(|s| s.id.as_str());
    write_seat0_state(active_id, sessions);
    apply_seat_uaccess(target_uid);
    emit_seat_active_changed(conn, sessions);
    if do_vt_switch && target_vtnr > 0 {
        switch_vt(target_vtnr);
    }
}

fn sync_active_vt(conn: &mut BusConn, sessions: &mut [Session], vtnr: u32) {
    let target_idx = sessions
        .iter()
        .rposition(|s| s.vtnr == vtnr && s.seat == "seat0" && s.class != "manager" && s.class != "background");
    let already_synced = match target_idx {
        Some(ti) => sessions.iter().enumerate().all(|(i, s)| s.active == (i == ti)),
        None => sessions.iter().all(|s| !s.active),
    };
    if already_synced {
        return;
    }
    let _ = sys::write_all(2, format!("logind: vt switch -> tty{vtnr}\n").as_bytes());
    for (i, s) in sessions.iter_mut().enumerate() {
        if s.active && Some(i) != target_idx {
            pause_session(conn, s);
        }
    }
    if let Some(ti) = target_idx {
        if !sessions[ti].active {
            resume_session(conn, &mut sessions[ti]);
        }
    }
    let active_id = sessions.iter().rev().find(|s| s.active).map(|s| s.id.as_str());
    let active_uid = sessions.iter().rev().find(|s| s.active).map(|s| s.uid);
    write_seat0_state(active_id, sessions);
    apply_seat_uaccess(active_uid);
    emit_seat_active_changed(conn, sessions);
}

fn teardown_session(conn: &mut BusConn, ep: RawFd, sessions: &mut Vec<Session>, idx: usize) {
    let mut sess = sessions.remove(idx);
    let _ = sys::write_all(2, format!("logind: teardown session {} (was_active={})\n", sess.id, sess.active).as_bytes());
    let was_active = sess.active;
    sess.release_all_devices();
    let _ = sys::epoll_ctl(ep, sys::EPOLL_CTL_DEL, sess.fifo_read, EpollEvent { events: 0, data: 0 });
    sys::close_quiet(sess.fifo_read);
    let _ = sys::unlink(format!("/run/systemd/sessions/{}", sess.id).as_bytes());
    if sess.user_mgr_pid > 0 && !sessions.iter().any(|s| s.uid == sess.uid) {
        let _ = sys::kill(sess.user_mgr_pid, sys::SIGTERM);
    }
    while matches!(sys::wait_any_nohang(), Ok((pid, _)) if pid > 0) {}
    if was_active {
        let mut next_vtnr = 0u32;
        if let Some(next) = sessions.iter_mut().rev().find(|s| s.seat == "seat0" && s.class != "manager") {
            next_vtnr = next.vtnr;
            if !next.active {
                resume_session(conn, next);
            }
        }
        let active_id = sessions.iter().rev().find(|s| s.active).map(|s| s.id.as_str());
        let active_uid = sessions.iter().rev().find(|s| s.active).map(|s| s.uid);
        write_seat0_state(active_id, sessions);
        apply_seat_uaccess(active_uid);
        emit_seat_active_changed(conn, sessions);
        if next_vtnr > 0 {
            switch_vt(next_vtnr);
        }
    } else {
        let active_id = sessions.iter().rev().find(|s| s.active).map(|s| s.id.as_str());
        write_seat0_state(active_id, sessions);
    }
    let mut enc = Encoder::new();
    enc.push_str(&sess.id);
    enc.push_str(&sess.obj_path());
    let _ = conn.emit_signal("/org/freedesktop/login1", IFACE_MANAGER, "SessionRemoved", "so", enc.buf, Vec::new());
}

pub fn run(_args: &[&str], envp: &[(String, String)]) -> i32 {
    ensure_runtime_tree();
    let bus_addr = envp
        .iter()
        .rev()
        .find(|(k, _)| k == "DBUS_SYSTEM_BUS_ADDRESS")
        .map(|(_, v)| v.as_str())
        .unwrap_or("unix:path=/run/dbus/system_bus_socket");
    let Ok(mut conn) = BusConn::connect(bus_addr) else { return 1 };
    if conn.request_name(LOGIN_BUS).is_err() {
        return 1;
    }
    let _ = conn.request_name("org.freedesktop.hostname1");
    let _ = conn.request_name("org.freedesktop.locale1");
    let _ = conn.request_name("org.freedesktop.timedate1");

    let Ok(ep) = sys::epoll_create() else { return 1 };
    let _ = sys::epoll_ctl(ep, sys::EPOLL_CTL_ADD, conn.fd, EpollEvent { events: sys::EPOLIN, data: EV_DBUS });
    let vt_fd = sys::open(b"/sys/class/tty/tty0/active", sys::o::RDONLY | sys::o::CLOEXEC, 0).unwrap_or(-1);
    if vt_fd >= 0 {
        let _ = read_active_vt(vt_fd);
        let _ = sys::epoll_ctl(ep, sys::EPOLL_CTL_ADD, vt_fd, EpollEvent { events: sys::EPOLLPRI, data: EV_VT_ACTIVE });
    }
    crate::sd_notify_ready(envp);
    let _ = sys::write_all(2, b"logind: ready\n");

    let mut sessions: Vec<Session> = Vec::new();
    let mut next_id = 1u32;
    let mut events = [EpollEvent { events: 0, data: 0 }; 16];

    loop {
        let Ok(n) = sys::epoll_wait(ep, &mut events, -1) else { continue };
        for ev in &events[..n] {
            if ev.data == EV_VT_ACTIVE {
                if let Some(vt) = read_active_vt(vt_fd) {
                    sync_active_vt(&mut conn, &mut sessions, vt);
                }
                continue;
            }
            if ev.data >= EV_FIFO_BASE {
                let fd = (ev.data - EV_FIFO_BASE) as RawFd;
                if let Some(pos) = sessions.iter().position(|s| s.fifo_read == fd) {
                    teardown_session(&mut conn, ep, &mut sessions, pos);
                }
                continue;
            }
            if ev.data != EV_DBUS {
                continue;
            }
            let msg = match conn.recv_one() {
                Ok(Some(m)) => m,
                Ok(None) => continue,
                Err(_) => return 1,
            };
            handle_message(&mut conn, ep, &mut sessions, &mut next_id, msg);
            while let Some(queued) = conn.pop_buffered() {
                handle_message(&mut conn, ep, &mut sessions, &mut next_id, queued);
            }
        }
    }
}

fn handle_message(conn: &mut BusConn, ep: RawFd, sessions: &mut Vec<Session>, next_id: &mut u32, msg: Message) {
    if msg.msg_type != MSG_METHOD_CALL {
        return;
    }
    let path = msg.path.as_deref().unwrap_or("");
    let iface = msg.interface.as_deref().unwrap_or("");
    let member = msg.member.as_deref().unwrap_or("");
    if iface != IFACE_PROPS && iface != IFACE_INTROSPECT && iface != IFACE_PEER {
        let _ = sys::write_all(2, format!("logind: {path} {iface}.{member}\n").as_bytes());
    }

    match (iface, member) {
        (IFACE_PEER, "Ping") => { reply(conn, &msg, "", Vec::new(), Vec::new()); return; }
        (IFACE_PEER, "GetMachineId") => {
            let mid = sys::read_file(b"/etc/machine-id", 64).ok()
                .and_then(|b| String::from_utf8(b).ok()).map(|s| s.trim().to_string())
                .unwrap_or_else(|| "00000000000000000000000000000000".into());
            let mut enc = Encoder::new();
            enc.push_str(&mid);
            reply(conn, &msg, "s", enc.buf, Vec::new());
            return;
        }
        (IFACE_INTROSPECT, "Introspect") => {
            let mut enc = Encoder::new();
            enc.push_str(introspect_xml(path));
            reply(conn, &msg, "s", enc.buf, Vec::new());
            return;
        }
        (IFACE_PROPS, "Get") => {
            let mut d = Decoder::new(&msg.body, true);
            let target_iface = d.str().unwrap_or_default();
            let prop = d.str().unwrap_or_default();
            let mut enc = Encoder::new();
            if encode_property(path, &target_iface, &prop, sessions, &mut enc) {
                reply(conn, &msg, "v", enc.buf, Vec::new());
            } else {
                reply_err(conn, &msg, "org.freedesktop.DBus.Error.UnknownProperty", &prop);
            }
            return;
        }
        (IFACE_PROPS, "GetAll") => {
            let mut d = Decoder::new(&msg.body, true);
            let target_iface = d.str().unwrap_or_default();
            let mut enc = Encoder::new();
            encode_all_properties(path, &target_iface, sessions, &mut enc);
            reply(conn, &msg, "a{sv}", enc.buf, Vec::new());
            return;
        }
        _ => {}
    }

    match (iface, member) {
        (IFACE_MANAGER, "CreateSession" | "CreateSessionWithPIDFD") => {
            let mut d = Decoder::new(&msg.body, true);
            let uid = d.u32().unwrap_or(0);
            let leader = if member == "CreateSessionWithPIDFD" {
                let fd_idx = d.u32().unwrap_or(0) as usize;
                let p = msg.fds.get(fd_idx).copied().map(pid_from_pidfd).unwrap_or(0);
                for &f in &msg.fds { sys::close_quiet(f); }
                p
            } else {
                d.u32().unwrap_or(0)
            };
            let service = d.str().unwrap_or_default();
            let session_type = d.str().unwrap_or_else(|| "wayland".into());
            let class = d.str().unwrap_or_else(|| "user".into());
            let desktop = d.str().unwrap_or_default();
            let seat = d.str().unwrap_or_else(|| "seat0".into());
            let vtnr = d.u32().unwrap_or(1);
            let tty = d.str().unwrap_or_default();
            let display = d.str().unwrap_or_default();

            let pw = lookup_uid(uid);
            let id = format!("c{}", *next_id);
            *next_id += 1;
            let _ = sys::write_all(2, format!("logind: CreateSession id={id} uid={uid}({}) leader={leader} type={session_type} class={class} seat={seat} vtnr={vtnr} tty={tty}\n", pw.name).as_bytes());
            let runtime_dir = prepare_user_runtime_dir(uid, pw.gid);
            if leader > 0 {
                place_session_cgroup(uid, &id, leader);
            }
            let user_mgr_pid = if class == "user" && !sessions.iter().any(|s| s.uid == uid) {
                spawn_user_manager(uid, &pw, &runtime_dir)
            } else {
                0
            };
            let Ok([r_fd, w_fd]) = sys::pipe2() else {
                reply_err(conn, &msg, "org.freedesktop.DBus.Error.Failed", "pipe2 failed");
                return;
            };
            let _ = sys::epoll_ctl(ep, sys::EPOLL_CTL_ADD, r_fd, EpollEvent { events: sys::EPOLIN, data: EV_FIFO_BASE + r_fd as u64 });
            let eff_seat = if seat.is_empty() { "seat0".to_string() } else { seat };
            let eff_class = if class.is_empty() { "user".to_string() } else { class };
            let eff_vtnr = if vtnr == 0 { 1 } else { vtnr };
            let is_fg_seat = eff_seat == "seat0" && eff_class != "manager" && eff_class != "background";
            if is_fg_seat {
                for s in sessions.iter_mut() {
                    if s.active {
                        pause_session(conn, s);
                    }
                }
            }
            let sess = Session {
                id: id.clone(),
                uid,
                gid: pw.gid,
                user: pw.name,
                leader,
                vtnr: eff_vtnr,
                seat: eff_seat,
                class: eff_class,
                session_type: if session_type.is_empty() { "wayland".into() } else { session_type },
                service,
                desktop,
                tty,
                display,
                active: is_fg_seat,
                fifo_read: r_fd,
                user_mgr_pid,
                devices: Vec::new(),
            };
            let obj_path = sess.obj_path();
            write_session_state(&sess);
            sessions.push(sess);
            if is_fg_seat {
                write_seat0_state(Some(&id), sessions);
                apply_seat_uaccess(Some(uid));
                emit_seat_active_changed(conn, sessions);
                switch_vt(eff_vtnr);
            } else {
                let active_id = sessions.iter().rev().find(|s| s.active).map(|s| s.id.as_str());
                write_seat0_state(active_id, sessions);
            }

            let mut enc = Encoder::new();
            enc.push_str(&id);
            enc.push_str(&obj_path);
            enc.push_str(&runtime_dir);
            enc.push_u32(0);
            enc.push_u32(uid);
            enc.push_str("seat0");
            enc.push_u32(eff_vtnr);
            enc.push_bool(false);
            reply(conn, &msg, "soshusub", enc.buf, alloc::vec![w_fd]);
            sys::close_quiet(w_fd);

            let mut sig = Encoder::new();
            sig.push_str(&id);
            sig.push_str(&obj_path);
            let _ = conn.emit_signal("/org/freedesktop/login1", IFACE_MANAGER, "SessionNew", "so", sig.buf, Vec::new());
        }
        (IFACE_MANAGER, "GetSeat") => {
            let mut enc = Encoder::new();
            enc.push_str("/org/freedesktop/login1/seat/seat0");
            reply(conn, &msg, "o", enc.buf, Vec::new());
        }
        (IFACE_MANAGER, "GetSession") => {
            let mut d = Decoder::new(&msg.body, true);
            let id = d.str().unwrap_or_default();
            let found = if id == "auto" { sessions.iter().rev().find(|s| s.active) } else { sessions.iter().find(|s| s.id == id) };
            if let Some(s) = found {
                let mut enc = Encoder::new();
                enc.push_str(&s.obj_path());
                reply(conn, &msg, "o", enc.buf, Vec::new());
            } else {
                reply_err(conn, &msg, "org.freedesktop.login1.NoSuchSession", "no such session");
            }
        }
        (IFACE_MANAGER, "GetSessionByPID") => {
            let mut d = Decoder::new(&msg.body, true);
            let pid = d.u32().unwrap_or(0);
            if let Some(s) = find_session_by_pid(sessions, pid) {
                let mut enc = Encoder::new();
                enc.push_str(&s.obj_path());
                reply(conn, &msg, "o", enc.buf, Vec::new());
            } else {
                reply_err(conn, &msg, "org.freedesktop.login1.NoSessionForPID", "no session for pid");
            }
        }
        (IFACE_MANAGER, "GetUser" | "GetUserByPID") => {
            let mut d = Decoder::new(&msg.body, true);
            let uid = d.u32().unwrap_or(1000);
            let mut enc = Encoder::new();
            enc.push_str(&format!("/org/freedesktop/login1/user/_{uid}"));
            reply(conn, &msg, "o", enc.buf, Vec::new());
        }
        (IFACE_MANAGER, "ListSessions") => {
            let mut enc = Encoder::new();
            enc.push_array(8, |e| {
                for s in sessions.iter() {
                    e.push_struct(|st| {
                        st.push_str(&s.id);
                        st.push_u32(s.uid);
                        st.push_str(&s.user);
                        st.push_str(&s.seat);
                        st.push_str(&s.obj_path());
                    });
                }
            });
            reply(conn, &msg, "a(susso)", enc.buf, Vec::new());
        }
        (IFACE_MANAGER, "ListSessionsEx") => {
            let mut enc = Encoder::new();
            enc.push_array(8, |e| {
                for s in sessions.iter() {
                    e.push_struct(|st| {
                        st.push_str(&s.id);
                        st.push_u32(s.uid);
                        st.push_str(&s.user);
                        st.push_str(&s.seat);
                        st.push_u32(s.leader);
                        st.push_str(&s.class);
                        st.push_str(&s.tty);
                        st.push_bool(false);
                        st.push_u64(0);
                        st.push_str(&s.obj_path());
                    });
                }
            });
            reply(conn, &msg, "a(sussussbto)", enc.buf, Vec::new());
        }
        (IFACE_MANAGER, "ListSeats") => {
            let mut enc = Encoder::new();
            enc.push_array(8, |e| {
                e.push_struct(|st| {
                    st.push_str("seat0");
                    st.push_str("/org/freedesktop/login1/seat/seat0");
                });
            });
            reply(conn, &msg, "a(so)", enc.buf, Vec::new());
        }
        (IFACE_MANAGER, "ListUsers") => {
            let mut enc = Encoder::new();
            enc.push_array(8, |e| {
                for s in sessions.iter() {
                    e.push_struct(|st| {
                        st.push_u32(s.uid);
                        st.push_str(&s.user);
                        st.push_str(&format!("/org/freedesktop/login1/user/_{}", s.uid));
                    });
                }
            });
            reply(conn, &msg, "a(uso)", enc.buf, Vec::new());
        }
        (IFACE_MANAGER, "ActivateSession" | "ActivateSessionOnSeat") => {
            let mut d = Decoder::new(&msg.body, true);
            let id = d.str().unwrap_or_default();
            activate_session_by_id(conn, sessions, &id, true);
            reply(conn, &msg, "", Vec::new(), Vec::new());
        }
        (IFACE_MANAGER, "TerminateSession" | "ReleaseSession") => {
            let mut d = Decoder::new(&msg.body, true);
            let id = d.str().unwrap_or_default();
            if let Some(pos) = sessions.iter().position(|s| s.id == id) {
                teardown_session(conn, ep, sessions, pos);
            }
            reply(conn, &msg, "", Vec::new(), Vec::new());
        }
        (IFACE_MANAGER, "LockSession" | "LockSessions" | "UnlockSessions") => {
            reply(conn, &msg, "", Vec::new(), Vec::new());
        }
        (IFACE_MANAGER, "CanPowerOff" | "CanReboot" | "CanHalt") => {
            let mut enc = Encoder::new();
            enc.push_str("yes");
            reply(conn, &msg, "s", enc.buf, Vec::new());
        }
        (IFACE_MANAGER, "CanSuspend") => {
            let can = sys::read_file(b"/sys/power/state", 128).map(|b| b.windows(3).any(|w| w == b"mem")).unwrap_or(false);
            let mut enc = Encoder::new();
            enc.push_str(if can { "yes" } else { "no" });
            reply(conn, &msg, "s", enc.buf, Vec::new());
        }
        (IFACE_MANAGER, "CanHibernate" | "CanHybridSleep" | "CanSuspendThenHibernate" | "CanRebootToFirmwareSetup" | "CanRebootToBootLoaderMenu") => {
            let mut enc = Encoder::new();
            enc.push_str("no");
            reply(conn, &msg, "s", enc.buf, Vec::new());
        }
        (IFACE_MANAGER, "PowerOff" | "Reboot" | "Halt") => {
            let verb = match member { "Reboot" => "reboot", "Halt" => "halt", _ => "poweroff" };
            let _ = client::ask(verb, b"/run/graninit/control");
            reply(conn, &msg, "", Vec::new(), Vec::new());
        }
        (IFACE_MANAGER, "Suspend") => {
            let mut b1 = Encoder::new(); b1.push_bool(true);
            let _ = conn.emit_signal("/org/freedesktop/login1", IFACE_MANAGER, "PrepareForSleep", "b", b1.buf, Vec::new());
            let _ = sys::write_attr(b"/sys/power/state", b"mem");
            let mut b2 = Encoder::new(); b2.push_bool(false);
            let _ = conn.emit_signal("/org/freedesktop/login1", IFACE_MANAGER, "PrepareForSleep", "b", b2.buf, Vec::new());
            reply(conn, &msg, "", Vec::new(), Vec::new());
        }
        (IFACE_MANAGER, "Inhibit") => {
            if let Ok([r_fd, w_fd]) = sys::pipe2() {
                let mut enc = Encoder::new();
                enc.push_u32(0);
                reply(conn, &msg, "h", enc.buf, alloc::vec![w_fd]);
                sys::close_quiet(w_fd);
                sys::close_quiet(r_fd);
            } else {
                reply_err(conn, &msg, "org.freedesktop.DBus.Error.Failed", "inhibit failed");
            }
        }
        (IFACE_SEAT, "SwitchTo") => {
            let mut d = Decoder::new(&msg.body, true);
            let vtnr = d.u32().unwrap_or(1);
            sync_active_vt(conn, sessions, vtnr);
            switch_vt(vtnr);
            reply(conn, &msg, "", Vec::new(), Vec::new());
        }
        (IFACE_SEAT, "ActivateSession") => {
            let mut d = Decoder::new(&msg.body, true);
            let id = d.str().unwrap_or_default();
            activate_session_by_id(conn, sessions, &id, true);
            reply(conn, &msg, "", Vec::new(), Vec::new());
        }
        (IFACE_SEAT, "Terminate" | "SwitchToNext" | "SwitchToPrevious") => {
            reply(conn, &msg, "", Vec::new(), Vec::new());
        }
        (IFACE_SESSION, "Activate") => {
            if let Some(id) = path.strip_prefix("/org/freedesktop/login1/session/") {
                activate_session_by_id(conn, sessions, id, true);
            }
            reply(conn, &msg, "", Vec::new(), Vec::new());
        }
        (IFACE_SESSION, "TakeControl" | "Lock" | "Unlock" | "SetIdleHint" | "SetLockedHint" | "SetClass" | "SetType" | "SetDisplay" | "SetTTY" | "Kill" | "PauseDeviceComplete") => {
            reply(conn, &msg, "", Vec::new(), Vec::new());
        }
        (IFACE_SESSION, "ReleaseControl") => {
            if let Some(id) = path.strip_prefix("/org/freedesktop/login1/session/") {
                if let Some(s) = sessions.iter_mut().find(|s| s.id == id) {
                    s.release_all_devices();
                }
            }
            reply(conn, &msg, "", Vec::new(), Vec::new());
        }
        (IFACE_SESSION, "Terminate") => {
            if let Some(id) = path.strip_prefix("/org/freedesktop/login1/session/") {
                if let Some(pos) = sessions.iter().position(|s| s.id == id) {
                    teardown_session(conn, ep, sessions, pos);
                }
            }
            reply(conn, &msg, "", Vec::new(), Vec::new());
        }
        (IFACE_SESSION, "TakeDevice") => {
            let mut d = Decoder::new(&msg.body, true);
            let maj = d.u32().unwrap_or(0);
            let min = d.u32().unwrap_or(0);
            let sess_id = path.strip_prefix("/org/freedesktop/login1/session/").unwrap_or("");
            let (sess_active, sess_uid) = sessions
                .iter()
                .find(|s| s.id == sess_id)
                .map_or((true, None), |s| (s.active, Some(s.uid)));
            // Ensure no existing tracked fd still holds DRM master before we claim it.
            if maj == MAJOR_DRM && sess_active {
                for other in sessions.iter_mut() {
                    for dev in &other.devices {
                        if dev.major == maj && dev.minor == min && dev.fd >= 0 {
                            let _ = sys::ioctl_us(dev.fd, DRM_IOCTL_DROP_MASTER, 0);
                        }
                    }
                }
            }
            if let Some(s) = sessions.iter_mut().find(|s| s.id == sess_id) {
                if let Some(pos) = s.devices.iter().position(|dev| dev.major == maj && dev.minor == min) {
                    let old = s.devices.remove(pos);
                    if old.fd >= 0 {
                        sys::close_quiet(old.fd);
                    }
                }
            }
            if let Some((fd, master_rc)) = open_device_by_majmin(maj, min, sess_active) {
                if let Some(s) = sessions.iter_mut().find(|s| s.id == sess_id) {
                    s.devices.push(TrackedDev { major: maj, minor: min, fd });
                }
                if maj == MAJOR_DRM {
                    let _ = sys::write_all(
                        2,
                        format!("logind: TakeDevice {sess_id} {maj}:{min} active={sess_active} master_rc={master_rc}\n").as_bytes(),
                    );
                    if sess_active {
                        if let Some(u) = sess_uid {
                            apply_seat_uaccess(Some(u));
                        }
                    }
                }
                let mut enc = Encoder::new();
                enc.push_u32(0);
                enc.push_bool(!sess_active);
                reply(conn, &msg, "hb", enc.buf, alloc::vec![fd]);
            } else {
                reply_err(conn, &msg, "org.freedesktop.DBus.Error.AccessDenied", "device unavailable");
            }
        }
        (IFACE_SESSION, "ReleaseDevice") => {
            let mut d = Decoder::new(&msg.body, true);
            let maj = d.u32().unwrap_or(0);
            let min = d.u32().unwrap_or(0);
            if let Some(id) = path.strip_prefix("/org/freedesktop/login1/session/") {
                if let Some(s) = sessions.iter_mut().find(|s| s.id == id) {
                    if let Some(pos) = s.devices.iter().position(|dev| dev.major == maj && dev.minor == min) {
                        let dev = s.devices.remove(pos);
                        if dev.fd >= 0 {
                            if dev.major == MAJOR_DRM { let _ = sys::ioctl_us(dev.fd, DRM_IOCTL_DROP_MASTER, 0); }
                            else if dev.major == MAJOR_INPUT { let _ = sys::ioctl_us(dev.fd, EVIOCREVOKE, 0); }
                            sys::close_quiet(dev.fd);
                        }
                    }
                }
            }
            reply(conn, &msg, "", Vec::new(), Vec::new());
        }
        _ => {}
    }
}

fn encode_property(path: &str, iface: &str, prop: &str, sessions: &[Session], enc: &mut Encoder) -> bool {
    if iface == IFACE_MANAGER || path == "/org/freedesktop/login1" {
        match prop {
            "NAutoVTs" => enc.push_variant_u32(6),
            "KillUserProcesses" | "PreparingForShutdown" | "PreparingForSleep" | "Docked" | "LidClosed" => {
                enc.push_variant_bool(false)
            }
            "OnExternalPower" => enc.push_variant_bool(true),
            _ => return false,
        }
        return true;
    }
    if iface == IFACE_SEAT || path.starts_with("/org/freedesktop/login1/seat/") {
        match prop {
            "Id" => enc.push_variant_str("seat0"),
            "CanMultiSession" | "CanTTY" | "CanGraphical" => enc.push_variant_bool(true),
            "ActiveSession" => {
                if let Some(s) = sessions.iter().rev().find(|s| s.active) {
                    enc.push_variant_struct_so(&s.id, &s.obj_path());
                } else {
                    enc.push_variant_struct_so("", "/");
                }
            }
            "Sessions" => {
                enc.push_sig("a(so)");
                enc.push_array(8, |e| {
                    for s in sessions {
                        e.push_struct(|st| {
                            st.push_str(&s.id);
                            st.push_str(&s.obj_path());
                        });
                    }
                });
            }
            _ => return false,
        }
        return true;
    }
    if iface == IFACE_SESSION || path.starts_with("/org/freedesktop/login1/session/") {
        let id = path.strip_prefix("/org/freedesktop/login1/session/").unwrap_or("");
        let s = sessions.iter().find(|s| s.id == id).or_else(|| sessions.last());
        let Some(s) = s else { return false };
        match prop {
            "Id" => enc.push_variant_str(&s.id),
            "Name" => enc.push_variant_str(&s.user),
            "User" => enc.push_variant_struct_uo(s.uid, &format!("/org/freedesktop/login1/user/_{}", s.uid)),
            "Seat" => enc.push_variant_struct_so(&s.seat, "/org/freedesktop/login1/seat/seat0"),
            "VTNr" => enc.push_variant_u32(s.vtnr),
            "Active" => enc.push_variant_bool(s.active),
            "State" => enc.push_variant_str(if s.active { "active" } else { "online" }),
            "Type" => enc.push_variant_str(&s.session_type),
            "Class" => enc.push_variant_str(&s.class),
            "Service" => enc.push_variant_str(&s.service),
            "Desktop" => enc.push_variant_str(&s.desktop),
            "Scope" => enc.push_variant_str(&format!("session-{}.scope", s.id)),
            "TTY" => enc.push_variant_str(&s.tty),
            "Display" => enc.push_variant_str(&s.display),
            "Remote" => enc.push_variant_bool(false),
            "Leader" => enc.push_variant_u32(s.leader),
            _ => return false,
        }
        return true;
    }
    if iface == IFACE_LOCALE || path == "/org/freedesktop/locale1" {
        let km = read_keymap();
        match prop {
            "VConsoleKeymap" | "X11Layout" => enc.push_variant_str(&km),
            "X11Model" | "X11Variant" | "X11Options" => enc.push_variant_str(""),
            "Locale" => {
                let owned: Vec<String> = sys::read_file(b"/etc/locale.conf", 4096)
                    .ok()
                    .and_then(|b| String::from_utf8(b).ok())
                    .map(|t| {
                        t.lines()
                            .map(str::trim)
                            .filter(|l| !l.is_empty() && !l.starts_with('#') && l.contains('='))
                            .map(String::from)
                            .collect()
                    })
                    .unwrap_or_default();
                if owned.is_empty() {
                    enc.push_variant_str_array(&["LANG=en_US.UTF-8"]);
                } else {
                    let refs: Vec<&str> = owned.iter().map(String::as_str).collect();
                    enc.push_variant_str_array(&refs);
                }
            }
            _ => return false,
        }
        return true;
    }
    if iface == IFACE_HOSTNAME || path == "/org/freedesktop/hostname1" {
        let h = sys::read_file(b"/etc/hostname", 256).ok()
            .and_then(|b| String::from_utf8(b).ok()).map(|s| s.trim().to_string())
            .unwrap_or_else(|| "localhost".into());
        match prop {
            "Hostname" | "StaticHostname" | "PrettyHostname" => enc.push_variant_str(&h),
            _ => return false,
        }
        return true;
    }
    if iface == IFACE_USER || path.starts_with("/org/freedesktop/login1/user/") {
        let uid: u32 = path
            .strip_prefix("/org/freedesktop/login1/user/_")
            .and_then(|s| s.parse().ok())
            .or_else(|| sessions.iter().rev().find(|s| s.active).map(|s| s.uid))
            .unwrap_or(1000);
        let pw = lookup_uid(uid);
        match prop {
            "UID" => enc.push_variant_u32(uid),
            "GID" => enc.push_variant_u32(pw.gid),
            "Name" => enc.push_variant_str(&pw.name),
            "RuntimePath" => enc.push_variant_str(&format!("/run/user/{uid}")),
            "State" => enc.push_variant_str("active"),
            "Display" => {
                if let Some(s) = sessions.iter().rev().find(|s| s.uid == uid) {
                    enc.push_variant_struct_so(&s.id, &s.obj_path());
                } else {
                    enc.push_variant_struct_so("", "/");
                }
            }
            _ => return false,
        }
        return true;
    }
    false
}

fn encode_all_properties(path: &str, iface: &str, sessions: &[Session], enc: &mut Encoder) {
    let keys: &[&str] = if iface == IFACE_MANAGER || path == "/org/freedesktop/login1" {
        &["NAutoVTs", "KillUserProcesses", "PreparingForShutdown", "PreparingForSleep", "Docked", "LidClosed", "OnExternalPower"]
    } else if iface == IFACE_SEAT || path.starts_with("/org/freedesktop/login1/seat/") {
        &["Id", "CanMultiSession", "CanTTY", "CanGraphical", "ActiveSession", "Sessions"]
    } else if iface == IFACE_SESSION || path.starts_with("/org/freedesktop/login1/session/") {
        &["Id", "Name", "User", "Seat", "VTNr", "Active", "State", "Type", "Class", "Service", "Desktop", "Scope", "TTY", "Display", "Remote", "Leader"]
    } else if iface == IFACE_LOCALE || path == "/org/freedesktop/locale1" {
        &["Locale", "VConsoleKeymap", "X11Layout", "X11Model", "X11Variant", "X11Options"]
    } else if iface == IFACE_HOSTNAME || path == "/org/freedesktop/hostname1" {
        &["Hostname", "StaticHostname"]
    } else {
        &[]
    };
    enc.push_array(8, |e| {
        for &k in keys {
            let mut tmp = Encoder::new();
            if encode_property(path, iface, k, sessions, &mut tmp) {
                e.push_dict_entry(k, |e2| {
                    let _ = encode_property(path, iface, k, sessions, e2);
                });
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_session_id_from_cgroup() {
        assert_eq!(
            parse_session_from_cgroup("0::/user.slice/user-1000.slice/session-c2.scope\n"),
            Some("c2".to_string())
        );
        assert_eq!(parse_session_from_cgroup("0::/system.slice/sddm.service\n"), None);
    }

    #[test]
    fn parses_active_vt_and_groups() {
        assert_eq!(parse_active_vt("tty2\n"), Some(2));
        assert_eq!(parse_active_vt("tty12"), Some(12));
        assert_eq!(parse_active_vt("tty0\n"), None);
        assert_eq!(parse_active_vt("pts/0\n"), None);
        let grp = "audio:x:11:egg,pipewire\nvideo:x:12:egg\nwheel:x:30:root,egg\nother:x:99:alice\n";
        assert_eq!(parse_user_groups(grp, "egg", 1000), alloc::vec![1000, 11, 12, 30]);
    }

    #[test]
    fn applies_posix_uaccess_acl_on_file() {
        let p = format!("/tmp/graninit-acl-test-{}", sys::getpid());
        std::fs::write(&p, b"").unwrap();
        let uid = sys::geteuid();
        let acl = build_uaccess_acl(0o660, uid.saturating_add(1));
        sys::setxattr(p.as_bytes(), POSIX_ACL_ACCESS, &acl, 0).unwrap();
        sys::removexattr(p.as_bytes(), POSIX_ACL_ACCESS).unwrap();
        let _ = std::fs::remove_file(&p);
    }
}

//! Pure-Rust `org.freedesktop.login1` seat, session, VT, and power daemon
//! (`graninit-compat logind`).
//!
//! - Creates `/run/systemd/system` (`sd_booted() > 0` so `pam_systemd.so` activates)
//!   and maintains `/run/systemd/{seats,sessions,users}` state files.
//! - Handles `CreateSession` / `CreateSessionWithPIDFD`, mounts `/run/user/<uid>`
//!   tmpfs, places sessions in `/sys/fs/cgroup/user.slice/user-<uid>.slice/session-<id>.scope`,
//!   and spawns per-user `graninit --user`.
//! - Arbitrates DRM (`major 226`) and evdev (`major 13`) `TakeControl` / `TakeDevice`
//!   over `SCM_RIGHTS` for Wayland/X11 compositors.
//! - Handles `PowerOff` / `Reboot` / `Halt` / `Suspend` / `Inhibit`.

use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;
use graninit::client;
use graninit::exec::ExecSetup;
use graninit::sys::{self, RawFd};

use crate::dbus_wire::{
    BusConn, Decoder, Encoder, Message, MSG_ERROR, MSG_METHOD_CALL, MSG_METHOD_RETURN,
};

const LOGIN_BUS: &str = "org.freedesktop.login1";
const IFACE_MANAGER: &str = "org.freedesktop.login1.Manager";
const IFACE_SESSION: &str = "org.freedesktop.login1.Session";
const IFACE_PROPS: &str = "org.freedesktop.DBus.Properties";

const MAJOR_INPUT: u32 = 13;
const MAJOR_DRM: u32 = 226;
const DRM_IOCTL_SET_MASTER: usize = 0x641e;
const DRM_IOCTL_DROP_MASTER: usize = 0x641f;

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
    fifo_read: RawFd,
    user_mgr_pid: i32,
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
    let _ = sys::write_file(
        b"/run/systemd/seats/seat0",
        b"IS_VTCONSOLE=1\nCAN_MULTI_SESSION=1\nCAN_TTY=1\nCAN_GRAPHICAL=1\nACTIVE=c1\n",
        0o644,
    );
}

fn write_session_state(s: &Session) {
    let body = format!(
        "UID={}\nUSER={}\nACTIVE=1\nSTATE=active\nREMOTE=0\nTYPE={}\nCLASS={}\nSEAT={}\nVTNR={}\nLEADER={}\nRUNTIME=/run/user/{}\n",
        s.uid, s.user, s.session_type, s.class, s.seat, s.vtnr, s.leader, s.uid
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
    let opts = format!("mode=0700,uid={uid},gid={gid},size=10%");
    let _ = sys::mount(Some(b"tmpfs"), dir.as_bytes(), Some(b"tmpfs"), sys::MS_NOSUID | sys::MS_NODEV, Some(opts.as_bytes()));
    let _ = sys::chown_path(dir.as_bytes(), uid, gid);
    dir
}

fn place_session_cgroup(uid: u32, session_id: &str, leader: u32) {
    let cg = format!("/sys/fs/cgroup/user.slice/user-{uid}.slice/session-{session_id}.scope");
    let _ = sys::mkdirs(cg.as_bytes(), 0o755);
    let procs = format!("{cg}/cgroup.procs");
    let _ = sys::write_attr(procs.as_bytes(), format!("{leader}\n").as_bytes());
}

fn spawn_user_manager(uid: u32, gid: u32, runtime_dir: &str) -> i32 {
    if uid == 0 {
        return 0;
    }
    let argv = [String::from("/usr/local/sbin/graninit"), String::from("--user")];
    let env = [
        (String::from("XDG_RUNTIME_DIR"), runtime_dir.to_string()),
        (String::from("DBUS_SESSION_BUS_ADDRESS"), format!("unix:path={runtime_dir}/bus")),
        (String::from("PATH"), graninit::manager::DEFAULT_PATH.to_string()),
    ];
    let Ok(mut setup) = ExecSetup::new(&argv, &env) else { return 0 };
    setup.set_user((uid, gid, Vec::new()));
    let null = sys::open(b"/dev/null", sys::o::RDWR | sys::o::CLOEXEC, 0).unwrap_or(0);
    let fds = [(null, 0), (null, 1), (null, 2)];
    let pid = setup.spawn(&fds, None, true).unwrap_or(0);
    if null > 2 { sys::close_quiet(null); }
    pid
}

fn open_device_by_majmin(major: u32, minor: u32) -> Option<RawFd> {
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
    if major == MAJOR_DRM {
        let _ = sys::ioctl_us(fd, DRM_IOCTL_SET_MASTER, 0);
    }
    Some(fd)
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

pub fn run(_args: &[&str], envp: &[(String, String)]) -> i32 {
    ensure_runtime_tree();
    let Ok(mut conn) = BusConn::connect("unix:path=/run/dbus/system_bus_socket") else { return 1 };
    if conn.request_name(LOGIN_BUS).is_err() {
        return 1;
    }
    // Claim lightweight desktop metadata names so KDE/GNOME Settings never hang 25s.
    let _ = conn.request_name("org.freedesktop.hostname1");
    let _ = conn.request_name("org.freedesktop.locale1");
    let _ = conn.request_name("org.freedesktop.timedate1");
    crate::sd_notify_ready(envp);

    let mut sessions: Vec<Session> = Vec::new();
    let mut next_id = 1u32;

    loop {
        let msg = match conn.recv_one() {
            Ok(Some(m)) => m,
            Ok(None) => continue,
            Err(_) => return 1,
        };
        match (msg.msg_type, msg.interface.as_deref(), msg.member.as_deref()) {
            (MSG_METHOD_CALL, Some(IFACE_MANAGER), Some("CreateSession" | "CreateSessionWithPIDFD")) => {
                let mut d = Decoder::new(&msg.body, true);
                let uid = d.u32().unwrap_or(0);
                let leader = d.u32().unwrap_or(0);
                let _service = d.str().unwrap_or_default();
                let session_type = d.str().unwrap_or_else(|| "wayland".into());
                let class = d.str().unwrap_or_else(|| "user".into());
                let _desktop = d.str().unwrap_or_default();
                let seat = d.str().unwrap_or_else(|| "seat0".into());
                let vtnr = d.u32().unwrap_or(1);

                let id = format!("c{next_id}");
                next_id += 1;
                let runtime_dir = prepare_user_runtime_dir(uid, uid);
                if leader > 0 {
                    place_session_cgroup(uid, &id, leader);
                }
                let user_mgr_pid = if !sessions.iter().any(|s| s.uid == uid) {
                    spawn_user_manager(uid, uid, &runtime_dir)
                } else {
                    0
                };
                let Ok([r_fd, w_fd]) = sys::pipe2() else {
                    reply_err(&mut conn, &msg, "org.freedesktop.DBus.Error.Failed", "pipe2 failed");
                    continue;
                };
                let sess = Session {
                    id: id.clone(),
                    uid,
                    gid: uid,
                    user: format!("uid{uid}"),
                    leader,
                    vtnr,
                    seat: if seat.is_empty() { "seat0".into() } else { seat },
                    class: if class.is_empty() { "user".into() } else { class },
                    session_type: if session_type.is_empty() { "tty".into() } else { session_type },
                    fifo_read: r_fd,
                    user_mgr_pid,
                };
                write_session_state(&sess);
                let obj_path = format!("/org/freedesktop/login1/session/{id}");
                sessions.push(sess);

                let mut enc = Encoder::new();
                enc.push_str(&id);
                enc.push_str(&obj_path);
                enc.push_str(&runtime_dir);
                enc.push_u32(0); // fd index 0 (w_fd)
                enc.push_u32(uid);
                enc.push_str("seat0");
                enc.push_u32(vtnr);
                enc.push_bool(false);
                reply(&mut conn, &msg, "soshusub", enc.buf, alloc::vec![w_fd]);
                sys::close_quiet(w_fd);
            }
            (MSG_METHOD_CALL, Some(IFACE_MANAGER), Some("CanPowerOff" | "CanReboot" | "CanHalt")) => {
                let mut enc = Encoder::new();
                enc.push_str("yes");
                reply(&mut conn, &msg, "s", enc.buf, Vec::new());
            }
            (MSG_METHOD_CALL, Some(IFACE_MANAGER), Some("CanSuspend")) => {
                let can = sys::read_file(b"/sys/power/state", 128)
                    .map(|b| b.windows(3).any(|w| w == b"mem"))
                    .unwrap_or(false);
                let mut enc = Encoder::new();
                enc.push_str(if can { "yes" } else { "no" });
                reply(&mut conn, &msg, "s", enc.buf, Vec::new());
            }
            (MSG_METHOD_CALL, Some(IFACE_MANAGER), Some("PowerOff" | "Reboot" | "Halt")) => {
                let verb = match msg.member.as_deref() {
                    Some("Reboot") => "reboot",
                    Some("Halt") => "halt",
                    _ => "poweroff",
                };
                let _ = client::ask(verb, b"/run/graninit/control");
                reply(&mut conn, &msg, "", Vec::new(), Vec::new());
            }
            (MSG_METHOD_CALL, Some(IFACE_MANAGER), Some("Suspend")) => {
                let _ = sys::write_attr(b"/sys/power/state", b"mem");
                reply(&mut conn, &msg, "", Vec::new(), Vec::new());
            }
            (MSG_METHOD_CALL, Some(IFACE_MANAGER), Some("Inhibit")) => {
                if let Ok([r_fd, w_fd]) = sys::pipe2() {
                    let mut enc = Encoder::new();
                    enc.push_u32(0);
                    reply(&mut conn, &msg, "h", enc.buf, alloc::vec![w_fd]);
                    sys::close_quiet(w_fd);
                    sys::close_quiet(r_fd);
                } else {
                    reply_err(&mut conn, &msg, "org.freedesktop.DBus.Error.Failed", "inhibit failed");
                }
            }
            (MSG_METHOD_CALL, Some(IFACE_SESSION), Some("TakeControl" | "ReleaseControl" | "Activate")) => {
                reply(&mut conn, &msg, "", Vec::new(), Vec::new());
            }
            (MSG_METHOD_CALL, Some(IFACE_SESSION), Some("TakeDevice")) => {
                let mut d = Decoder::new(&msg.body, true);
                let maj = d.u32().unwrap_or(0);
                let min = d.u32().unwrap_or(0);
                if let Some(fd) = open_device_by_majmin(maj, min) {
                    let mut enc = Encoder::new();
                    enc.push_u32(0); // fd index 0
                    enc.push_bool(false); // inactive = false
                    reply(&mut conn, &msg, "hb", enc.buf, alloc::vec![fd]);
                    sys::close_quiet(fd);
                } else {
                    reply_err(&mut conn, &msg, "org.freedesktop.DBus.Error.AccessDenied", "device unavailable");
                }
            }
            (MSG_METHOD_CALL, Some(IFACE_SESSION), Some("ReleaseDevice")) => {
                let mut d = Decoder::new(&msg.body, true);
                let maj = d.u32().unwrap_or(0);
                let min = d.u32().unwrap_or(0);
                if maj == MAJOR_DRM {
                    if let Some(fd) = open_device_by_majmin(maj, min) {
                        let _ = sys::ioctl_us(fd, DRM_IOCTL_DROP_MASTER, 0);
                        sys::close_quiet(fd);
                    }
                }
                reply(&mut conn, &msg, "", Vec::new(), Vec::new());
            }
            (MSG_METHOD_CALL, Some(IFACE_PROPS), Some("Get")) => {
                let mut d = Decoder::new(&msg.body, true);
                let _iface = d.str().unwrap_or_default();
                let prop = d.str().unwrap_or_default();
                let mut enc = Encoder::new();
                match prop.as_str() {
                    "Active" => enc.push_variant_bool(true),
                    "State" => enc.push_variant_str("active"),
                    "Type" => enc.push_variant_str("wayland"),
                    "Class" => enc.push_variant_str("user"),
                    "VTNr" => enc.push_variant_u32(1),
                    "Hostname" => {
                        let h = sys::read_file(b"/etc/hostname", 256)
                            .ok()
                            .and_then(|b| String::from_utf8(b).ok())
                            .map(|s| s.trim().to_string())
                            .unwrap_or_else(|| "localhost".into());
                        enc.push_variant_str(&h);
                    }
                    _ => {
                        reply_err(&mut conn, &msg, "org.freedesktop.DBus.Error.UnknownProperty", &prop);
                        continue;
                    }
                }
                reply(&mut conn, &msg, "v", enc.buf, Vec::new());
            }
            _ => {}
        }
    }
}

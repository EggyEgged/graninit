//! Cold D-Bus <-> `graninit` activation bridge (`graninit dbus-bridge [--user]`).
//!
//! Claims `org.freedesktop.systemd1` on the D-Bus system (or user session) bus,
//! translates `org.freedesktop.systemd1.Manager` activation/lifecycle calls into
//! `graninit` control requests, and watches `NameOwnerChanged` so `Type=dbus`
//! services notify PID 1 via `bus-ready <unit>`.
//!
//! Strictly compiled into `.text.cold`: never executed by PID 1.

use alloc::collections::VecDeque;
use alloc::string::{String, ToString};
use alloc::vec::Vec;

use crate::dbus_wire::{
    BusConn, Decoder, Encoder, Endian, Message, MsgType, WireErr, NAME_FLAG_REPLACE_EXISTING,
    REQUEST_NAME_REPLY_ALREADY_OWNER, REQUEST_NAME_REPLY_PRIMARY_OWNER,
};
use crate::sys::{self, Errno, RawFd};

const DEFAULT_SYSTEM_BUS: &str = "/run/dbus/system_bus_socket";
const DEFAULT_CTL_PATH: &str = "/run/graninit/control";

/// Normalizes a systemd unit name (`foo.service` -> `foo`) while keeping
/// non-service suffixes untouched if needed.
#[cold]
pub fn normalize_unit_name(raw: &str) -> &str {
    raw.strip_suffix(".service").unwrap_or(raw)
}

/// Returns `true` when a normalized unit name contains only safe unit characters
/// (rejecting `/`, `..`, control bytes, and whitespace that could inject into the control line protocol).
#[cold]
fn is_valid_unit_name(unit: &str) -> bool {
    !unit.is_empty()
        && unit.len() <= 255
        && !unit.contains('/')
        && !unit.contains("..")
        && unit
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'@' | b':'))
}

/// Decodes a unit object path suffix from `/org/freedesktop/systemd1/unit/...`.
#[cold]
fn unit_from_object_path(path: &str) -> Option<String> {
    let rest = path.strip_prefix("/org/freedesktop/systemd1/unit/")?;
    if rest.is_empty() {
        return None;
    }
    let bytes = rest.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0usize;
    let hex_val = |b: u8| -> Option<u8> {
        match b {
            b'0'..=b'9' => Some(b - b'0'),
            b'a'..=b'f' => Some(b - b'a' + 10),
            b'A'..=b'F' => Some(b - b'A' + 10),
            _ => None,
        }
    };
    while i < bytes.len() {
        if bytes[i] == b'_' && i + 2 < bytes.len() {
            if let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2])) {
                out.push((hi << 4) | lo);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8(out).ok()
}

/// Escapes a unit name into a valid D-Bus object path suffix under `/org/freedesktop/systemd1/unit/`.
#[cold]
pub fn unit_object_path(unit: &str) -> String {
    let mut out = String::from("/org/freedesktop/systemd1/unit/");
    const HEX: &[u8; 16] = b"0123456789abcdef";
    for &b in unit.as_bytes() {
        if b.is_ascii_alphanumeric() {
            out.push(b as char);
        } else {
            out.push('_');
            out.push(HEX[(b >> 4) as usize] as char);
            out.push(HEX[(b & 0xf) as usize] as char);
        }
    }
    out
}

/// Reads an environment variable from `/proc/self/environ` (no std::env in `#![no_std]`).
#[cold]
pub(crate) fn read_env_var(key: &str) -> Option<String> {
    let fd = sys::open(b"/proc/self/environ", sys::o::RDONLY, 0).ok()?;
    let mut raw = Vec::new();
    let mut buf = [0u8; 4096];
    loop {
        match sys::read(fd, &mut buf) {
            Ok(0) => break,
            Ok(n) => raw.extend_from_slice(&buf[..n]),
            Err(Errno::INTR) => continue,
            Err(_) => {
                sys::close_quiet(fd);
                return None;
            }
        }
        if raw.len() > 256 * 1024 {
            break;
        }
    }
    sys::close_quiet(fd);
    for entry in raw.split(|&b| b == 0) {
        if let Some(eq) = entry.iter().position(|&b| b == b'=') {
            if &entry[..eq] == key.as_bytes() {
                let val = core::str::from_utf8(&entry[eq + 1..]).ok()?;
                if !val.is_empty() {
                    return Some(val.to_string());
                }
            }
        }
    }
    None
}

/// Sends `READY=1\nMAINPID=<pid>\n` over `NOTIFY_SOCKET` when available.
#[cold]
pub(crate) fn sd_notify_ready(notify_sock: Option<&str>) {
    let Some(path) = notify_sock else {
        return;
    };
    if path.is_empty() {
        return;
    }
    let Ok(fd) = sys::socket_raw(sys::AF_UNIX, sys::SOCK_DGRAM) else {
        return;
    };
    let res = if let Some(abs) = path.strip_prefix('@') {
        sys::SockAddrUn::abstract_addr(abs.as_bytes())
            .and_then(|(sa, len)| sys::connect_len(fd, &sa, len))
    } else {
        sys::SockAddrUn::new(path.as_bytes()).and_then(|sa| sys::connect(fd, &sa))
    };
    if res.is_ok() {
        let msg = format!("READY=1\nMAINPID={}\n", sys::getpid());
        let _ = sys::send(fd, msg.as_bytes());
    }
    sys::close_quiet(fd);
}

#[cold]
fn read_machine_id() -> String {
    if let Ok(fd) = sys::open(b"/etc/machine-id", sys::o::RDONLY, 0) {
        let mut buf = [0u8; 64];
        let n = sys::read(fd, &mut buf).unwrap_or(0);
        sys::close_quiet(fd);
        if let Ok(s) = core::str::from_utf8(&buf[..n]) {
            let trimmed = s.trim();
            if !trimmed.is_empty() {
                return trimmed.to_string();
            }
        }
    }
    String::from("00000000000000000000000000000000")
}

/// Minimal control backend abstraction so `dbus_bridge` logic can be unit-tested
/// cleanly without needing a live PID 1 socket.
pub trait CtlBackend {
    fn ask(&mut self, request: &str) -> Result<(bool, String), Errno>;
}

struct SocketCtl {
    path: Vec<u8>,
}

impl CtlBackend for SocketCtl {
    #[cold]
    fn ask(&mut self, request: &str) -> Result<(bool, String), Errno> {
        let reply = crate::client::ask(request, &self.path)?;
        let header_end = reply.find('\n').unwrap_or(reply.len());
        let ok = reply[..header_end].starts_with("ok ");
        let payload = if reply.len() > header_end + 1 {
            reply[header_end + 1..].to_string()
        } else {
            String::new()
        };
        Ok((ok, payload))
    }
}

/// Scans `/etc/systemd/system` symlinks so alias names like
/// `dbus-org.freedesktop.Avahi.service` resolve cleanly to the underlying unit
/// name (`avahi-daemon`).
#[cold]
fn scan_systemd_aliases() -> Vec<(String, String)> {
    let mut out = Vec::new();
    let mut names = Vec::new();
    let _ = sys::read_dir_each(b"/etc/systemd/system", |n, _| {
        if let Ok(s) = core::str::from_utf8(n) {
            if s.ends_with(".service") {
                names.push(s.to_string());
            }
        }
        true
    });

    for name in names {
        let link = format!("/etc/systemd/system/{name}");
        if let Ok(Some(bytes)) = sys::read_link(link.as_bytes()) {
            if let Ok(target) = core::str::from_utf8(&bytes) {
                if target == "/dev/null" {
                    continue;
                }
                if let Some(base) = target.rsplit('/').next() {
                    if !base.ends_with(".service") {
                        continue;
                    }
                    let alias_norm = normalize_unit_name(&name).to_string();
                    let target_norm = normalize_unit_name(base).to_string();
                    if alias_norm != target_norm
                        && is_valid_unit_name(&alias_norm)
                        && is_valid_unit_name(&target_norm)
                    {
                        out.push((alias_norm, target_norm));
                    }
                }
            }
        }
    }
    out
}

/// Stateful dispatcher handling inbound D-Bus messages for `org.freedesktop.systemd1`.
pub struct BridgeState<C: CtlBackend> {
    pub user: bool,
    pub ctl: C,
    pub next_job_id: u32,
    pub bus_units: Vec<(String, String)>,
    pub aliases: Vec<(String, String)>,
    pub machine_id: String,
    pub sender_cache: Vec<(String, u32)>,
    pub pending: VecDeque<(Message, Vec<RawFd>)>,
}

impl<C: CtlBackend> BridgeState<C> {
    #[cold]
    pub fn new(user: bool, ctl: C) -> Self {
        Self {
            user,
            ctl,
            next_job_id: 1,
            bus_units: Vec::new(),
            aliases: if user {
                Vec::new()
            } else {
                scan_systemd_aliases()
            },
            machine_id: read_machine_id(),
            sender_cache: Vec::new(),
            pending: VecDeque::new(),
        }
    }

    #[cold]
    fn resolve_caller(&mut self, conn: &mut BusConn, sender: &str) -> u32 {
        if self.user {
            return sys::geteuid();
        }
        if sender.is_empty() {
            return u32::MAX;
        }
        if let Some(&(_, uid)) = self.sender_cache.iter().find(|(s, _)| s == sender) {
            return uid;
        }
        let pending = &mut self.pending;
        let uid = conn
            .get_connection_unix_user_with(sender, |_, m, fds| {
                for fd in fds {
                    sys::close_quiet(fd);
                }
                pending.push_back((m, Vec::new()));
            })
            .unwrap_or(u32::MAX);
        if self.sender_cache.len() > 256 {
            self.sender_cache.clear();
        }
        if uid != u32::MAX {
            self.sender_cache.push((sender.to_string(), uid));
        }
        uid
    }

    #[cold]
    pub fn refresh_bus_names(&mut self) {
        if let Ok((true, payload)) = self.ctl.ask("bus-names") {
            let mut pairs = Vec::new();
            for line in payload.lines() {
                let Some((unit, bus_name)) = line.split_once('\t') else {
                    continue;
                };
                if !unit.is_empty() && !bus_name.is_empty() {
                    pairs.push((unit.to_string(), bus_name.to_string()));
                }
            }
            self.bus_units = pairs;
        }
    }

    #[cold]
    fn resolve_unit<'a>(&'a self, requested: &'a str) -> &'a str {
        let norm = normalize_unit_name(requested);
        for (alias, target) in &self.aliases {
            if alias == norm {
                return target.as_str();
            }
        }
        norm
    }

    #[cold]
    fn alloc_job_path(&mut self) -> (u32, String) {
        let id = self.next_job_id;
        self.next_job_id = self.next_job_id.wrapping_add(1).max(1);
        (id, format!("/org/freedesktop/systemd1/job/{id}"))
    }

    #[cold]
    fn unit_ctl_job(&mut self, call: &Message, verb: &str, raw_unit: &str) -> Vec<Message> {
        let unit = self.resolve_unit(raw_unit).to_string();
        if !is_valid_unit_name(&unit) {
            return alloc::vec![Message::error_reply(
                call,
                "org.freedesktop.DBus.Error.InvalidArgs",
                "invalid unit name",
            )];
        }
        let req = format!("{verb} {unit}");
        match self.ctl.ask(&req) {
            Ok((true, _)) => {
                let (job_id, job_path) = self.alloc_job_path();
                let mut reply = Message::method_return(call);
                reply.signature = String::from("o");
                let mut enc = Encoder::new(Endian::Little);
                enc.write_object_path(&job_path);
                reply.body = enc.into_vec();

                let mut sig = Message::signal(
                    "/org/freedesktop/systemd1",
                    "org.freedesktop.systemd1.Manager",
                    "JobRemoved",
                );
                sig.signature = String::from("uoss");
                let mut senc = Encoder::new(Endian::Little);
                senc.write_u32(job_id);
                senc.write_object_path(&job_path);
                senc.write_str(raw_unit);
                senc.write_str("done");
                sig.body = senc.into_vec();
                alloc::vec![reply, sig]
            }
            Ok((false, err)) => {
                let dbus_err = if err.contains("masked") {
                    "org.freedesktop.systemd1.UnitMasked"
                } else if err.contains("no such")
                    || err.contains("unknown unit")
                    || err.contains("not found")
                {
                    "org.freedesktop.systemd1.NoSuchUnit"
                } else {
                    "org.freedesktop.systemd1.Failed"
                };
                alloc::vec![Message::error_reply(call, dbus_err, err.trim())]
            }
            Err(e) => alloc::vec![Message::error_reply(
                call,
                "org.freedesktop.systemd1.Failed",
                &format!("control socket error: {e}"),
            )],
        }
    }

    /// Processes a single inbound D-Bus message, returning zero or more messages
    /// (method returns, errors, or signals) to write back onto the bus.
    #[cold]
    pub fn handle_message(&mut self, msg: &Message, caller_uid: u32) -> Vec<Message> {
        if msg.msg_type == MsgType::Signal {
            self.handle_signal(msg);
            return Vec::new();
        }
        if msg.msg_type != MsgType::MethodCall {
            return Vec::new();
        }

        let iface = msg.interface.as_deref().unwrap_or("");
        let member = msg.member.as_deref().unwrap_or("");
        let path = msg.path.as_deref().unwrap_or("");

        if iface == "org.freedesktop.DBus.Peer" {
            return match member {
                "Ping" => alloc::vec![Message::method_return(msg)],
                "GetMachineId" => {
                    let mut rep = Message::method_return(msg);
                    rep.signature = String::from("s");
                    let mut enc = Encoder::new(Endian::Little);
                    enc.write_str(&self.machine_id);
                    rep.body = enc.into_vec();
                    alloc::vec![rep]
                }
                _ => alloc::vec![Message::error_reply(
                    msg,
                    "org.freedesktop.DBus.Error.UnknownMethod",
                    "unknown Peer method",
                )],
            };
        }

        if iface == "org.freedesktop.DBus.Introspectable" && member == "Introspect" {
            let xml = introspection_xml(path);
            let mut rep = Message::method_return(msg);
            rep.signature = String::from("s");
            let mut enc = Encoder::new(Endian::Little);
            enc.write_str(xml);
            rep.body = enc.into_vec();
            return alloc::vec![rep];
        }

        if iface == "org.freedesktop.DBus.Properties" {
            return self.handle_properties(msg, path, member, caller_uid);
        }

        if iface == "org.freedesktop.systemd1.Manager" && path == "/org/freedesktop/systemd1" {
            return self.handle_manager(msg, member, caller_uid);
        }

        alloc::vec![Message::error_reply(
            msg,
            "org.freedesktop.DBus.Error.UnknownMethod",
            &format!("unsupported {iface}.{member}"),
        )]
    }

    #[cold]
    fn handle_signal(&mut self, msg: &Message) {
        if msg.sender.as_deref() != Some("org.freedesktop.DBus") {
            return;
        }
        if msg.interface.as_deref() != Some("org.freedesktop.DBus")
            || msg.member.as_deref() != Some("NameOwnerChanged")
        {
            return;
        }
        let mut dec = msg.decoder();
        let Ok(name) = dec.read_str() else {
            return;
        };
        let Ok(old_owner) = dec.read_str() else {
            return;
        };
        let Ok(new_owner) = dec.read_str() else {
            return;
        };
        if !old_owner.is_empty() && name == old_owner && new_owner.is_empty() {
            self.sender_cache.retain(|(s, _)| s != old_owner);
            return;
        }
        if new_owner.is_empty() || name.starts_with(':') {
            return;
        }
        let matched = self
            .bus_units
            .iter()
            .find(|(_, bus)| bus == name)
            .map(|(u, _)| u.clone());
        if let Some(unit) = matched {
            let req = format!("bus-ready {unit}");
            let _ = self.ctl.ask(&req);
        }
    }

    #[cold]
    fn handle_properties(
        &mut self,
        msg: &Message,
        path: &str,
        member: &str,
        caller_uid: u32,
    ) -> Vec<Message> {
        let mut dec = msg.decoder();
        match member {
            "Get" => {
                let Ok(req_iface) = dec.read_str() else {
                    return alloc::vec![Message::error_reply(
                        msg,
                        "org.freedesktop.DBus.Error.InvalidArgs",
                        "expected interface name",
                    )];
                };
                let Ok(prop) = dec.read_str() else {
                    return alloc::vec![Message::error_reply(
                        msg,
                        "org.freedesktop.DBus.Error.InvalidArgs",
                        "expected property name",
                    )];
                };
                let mut rep = Message::method_return(msg);
                rep.signature = String::from("v");
                let mut enc = Encoder::new(Endian::Little);
                match (req_iface, prop) {
                    ("org.freedesktop.systemd1.Manager", "Version") => {
                        enc.write_variant_str(crate::VERSION)
                    }
                    ("org.freedesktop.systemd1.Manager", "Virtualization") => {
                        enc.write_variant_str("")
                    }
                    ("org.freedesktop.systemd1.Manager", "Architecture") => {
                        enc.write_variant_str("x86-64")
                    }
                    ("org.freedesktop.systemd1.Unit", "ActiveState") => {
                        let (active, _) = self.unit_active_sub_state(path);
                        enc.write_variant_str(active);
                    }
                    ("org.freedesktop.systemd1.Unit", "LoadState") => {
                        enc.write_variant_str("loaded")
                    }
                    ("org.freedesktop.systemd1.Unit", "SubState") => {
                        let (_, sub) = self.unit_active_sub_state(path);
                        enc.write_variant_str(sub);
                    }
                    ("org.freedesktop.systemd1.Unit", "ConditionResult") => {
                        enc.write_variant_bool(true)
                    }
                    _ => {
                        return alloc::vec![Message::error_reply(
                            msg,
                            "org.freedesktop.DBus.Error.UnknownProperty",
                            prop,
                        )];
                    }
                }
                rep.body = enc.into_vec();
                alloc::vec![rep]
            }
            "GetAll" => {
                let Ok(req_iface) = dec.read_str() else {
                    return alloc::vec![Message::error_reply(
                        msg,
                        "org.freedesktop.DBus.Error.InvalidArgs",
                        "expected interface name",
                    )];
                };
                let mut rep = Message::method_return(msg);
                rep.signature = String::from("a{sv}");
                let mut enc = Encoder::new(Endian::Little);
                enc.write_array(8, |a| {
                    if req_iface == "org.freedesktop.systemd1.Manager"
                        || (req_iface.is_empty() && path == "/org/freedesktop/systemd1")
                    {
                        write_dict_str(a, "Version", crate::VERSION);
                        write_dict_str(a, "Architecture", "x86-64");
                    } else if req_iface == "org.freedesktop.systemd1.Unit" {
                        let (active, sub) = self.unit_active_sub_state(path);
                        write_dict_str(a, "ActiveState", active);
                        write_dict_str(a, "LoadState", "loaded");
                        write_dict_str(a, "SubState", sub);
                        a.write_struct(|d| {
                            d.write_str("ConditionResult");
                            d.write_variant_bool(true);
                        });
                    }
                });
                rep.body = enc.into_vec();
                alloc::vec![rep]
            }
            "Set" => {
                if !self.user && caller_uid != 0 {
                    return alloc::vec![Message::error_reply(
                        msg,
                        "org.freedesktop.DBus.Error.AccessDenied",
                        "root required",
                    )];
                }
                alloc::vec![Message::method_return(msg)]
            }
            _ => alloc::vec![Message::error_reply(
                msg,
                "org.freedesktop.DBus.Error.UnknownMethod",
                member,
            )],
        }
    }

    #[cold]
    fn handle_manager(&mut self, msg: &Message, member: &str, caller_uid: u32) -> Vec<Message> {
        let mut dec = msg.decoder();
        match member {
            "StartUnit" | "StopUnit" | "RestartUnit" | "ReloadUnit" => {
                if !self.user && caller_uid != 0 {
                    return alloc::vec![Message::error_reply(
                        msg,
                        "org.freedesktop.DBus.Error.AccessDenied",
                        "root required",
                    )];
                }
                let Ok(raw_unit) = dec.read_str() else {
                    return alloc::vec![Message::error_reply(
                        msg,
                        "org.freedesktop.DBus.Error.InvalidArgs",
                        "expected unit name",
                    )];
                };
                let _mode = dec.read_str().unwrap_or("replace");
                let verb = match member {
                    "StartUnit" => "start",
                    "StopUnit" => "stop",
                    "RestartUnit" => "restart",
                    _ => "reload",
                };
                if member == "StartUnit" {
                    self.refresh_bus_names();
                }
                self.unit_ctl_job(msg, verb, raw_unit)
            }
            "StartTransientUnit" => {
                if !self.user && caller_uid != 0 {
                    return alloc::vec![Message::error_reply(
                        msg,
                        "org.freedesktop.DBus.Error.AccessDenied",
                        "root required",
                    )];
                }
                let Ok(raw_unit) = dec.read_str() else {
                    return alloc::vec![Message::error_reply(
                        msg,
                        "org.freedesktop.DBus.Error.InvalidArgs",
                        "expected unit name",
                    )];
                };
                let _mode = dec.read_str().unwrap_or("replace");
                let unit = self.resolve_unit(raw_unit).to_string();
                if !is_valid_unit_name(&unit) {
                    return alloc::vec![Message::error_reply(
                        msg,
                        "org.freedesktop.DBus.Error.InvalidArgs",
                        "invalid unit name",
                    )];
                }
                // Start an already-known imported unit if it exists; fail fast on unsupported dynamic transient blobs.
                if self.unit_exists(&unit) {
                    self.unit_ctl_job(msg, "start", raw_unit)
                } else {
                    alloc::vec![Message::error_reply(
                        msg,
                        "org.freedesktop.DBus.Error.NotSupported",
                        "transient dynamic units without pre-loaded unit files are unsupported",
                    )]
                }
            }
            "LoadUnit" | "GetUnit" => {
                let Ok(raw_unit) = dec.read_str() else {
                    return alloc::vec![Message::error_reply(
                        msg,
                        "org.freedesktop.DBus.Error.InvalidArgs",
                        "expected unit name",
                    )];
                };
                let unit = self.resolve_unit(raw_unit).to_string();
                if is_valid_unit_name(&unit) && self.unit_exists(&unit) {
                    let mut rep = Message::method_return(msg);
                    rep.signature = String::from("o");
                    let mut enc = Encoder::new(Endian::Little);
                    enc.write_object_path(&unit_object_path(&unit));
                    rep.body = enc.into_vec();
                    alloc::vec![rep]
                } else {
                    alloc::vec![Message::error_reply(
                        msg,
                        "org.freedesktop.systemd1.NoSuchUnit",
                        &format!("Unit {raw_unit} not found."),
                    )]
                }
            }
            "ListUnits" => self.handle_list_units(msg),
            "Reload" => {
                if !self.user && caller_uid != 0 {
                    return alloc::vec![Message::error_reply(
                        msg,
                        "org.freedesktop.DBus.Error.AccessDenied",
                        "root required",
                    )];
                }
                let _ = self.ctl.ask("daemon-reload");
                self.refresh_bus_names();
                alloc::vec![Message::method_return(msg)]
            }
            "SetEnvironment" => {
                if !self.user && caller_uid != 0 {
                    return alloc::vec![Message::error_reply(
                        msg,
                        "org.freedesktop.DBus.Error.AccessDenied",
                        "root required",
                    )];
                }
                self.handle_set_env(msg)
            }
            "UnsetEnvironment" => {
                if !self.user && caller_uid != 0 {
                    return alloc::vec![Message::error_reply(
                        msg,
                        "org.freedesktop.DBus.Error.AccessDenied",
                        "root required",
                    )];
                }
                let _ = dec.read_str_array();
                alloc::vec![Message::method_return(msg)]
            }
            "UnsetAndSetEnvironment" => {
                if !self.user && caller_uid != 0 {
                    return alloc::vec![Message::error_reply(
                        msg,
                        "org.freedesktop.DBus.Error.AccessDenied",
                        "root required",
                    )];
                }
                let _ = dec.read_str_array();
                self.handle_set_env_from_dec(msg, &mut dec)
            }
            _ => alloc::vec![Message::error_reply(
                msg,
                "org.freedesktop.DBus.Error.UnknownMethod",
                member,
            )],
        }
    }

    #[cold]
    fn unit_exists(&mut self, unit: &str) -> bool {
        if !is_valid_unit_name(unit) {
            return false;
        }
        let req = format!("status {unit}");
        matches!(self.ctl.ask(&req), Ok((true, payload)) if payload.lines().any(|l| l.split('\t').next() == Some(unit)))
    }

    #[cold]
    fn unit_active_sub_state(&mut self, obj_path: &str) -> (&'static str, &'static str) {
        let Some(unit) = unit_from_object_path(obj_path) else {
            return ("inactive", "dead");
        };
        if !is_valid_unit_name(&unit) {
            return ("inactive", "dead");
        }
        let req = format!("status {unit}");
        let Ok((true, payload)) = self.ctl.ask(&req) else {
            return ("inactive", "dead");
        };
        let Some(line) = payload
            .lines()
            .find(|l| l.split('\t').next() == Some(unit.as_str()))
        else {
            return ("inactive", "dead");
        };
        let state = line.split('\t').nth(1).unwrap_or("dead");
        match state {
            "running" => ("active", "running"),
            "done" => ("active", "exited"),
            "starting" => ("activating", "start"),
            "stopping" => ("deactivating", "stop"),
            "failed" => ("failed", "failed"),
            _ => ("inactive", "dead"),
        }
    }

    #[cold]
    fn handle_list_units(&mut self, msg: &Message) -> Vec<Message> {
        let Ok((true, payload)) = self.ctl.ask("status") else {
            return alloc::vec![Message::error_reply(
                msg,
                "org.freedesktop.systemd1.Failed",
                "status query failed",
            )];
        };
        let mut rep = Message::method_return(msg);
        rep.signature = String::from("a(ssssssouso)");
        let mut enc = Encoder::new(Endian::Little);
        enc.write_array(8, |a| {
            for line in payload.lines().filter(|l| !l.is_empty()) {
                let cols: Vec<&str> = line.split('\t').collect();
                if cols.len() < 2 {
                    continue;
                }
                let unit_short = cols[0];
                let state = cols[1];
                let systemd_name = format!("{unit_short}.service");
                let active = match state {
                    "running" | "done" => "active",
                    "starting" | "stopping" => "activating",
                    "failed" => "failed",
                    _ => "inactive",
                };
                let sub = match state {
                    "running" => "running",
                    "done" => "exited",
                    "starting" => "start",
                    "stopping" => "stop",
                    "failed" => "failed",
                    _ => "dead",
                };
                a.write_struct(|s| {
                    s.write_str(&systemd_name);
                    s.write_str(unit_short);
                    s.write_str("loaded");
                    s.write_str(active);
                    s.write_str(sub);
                    s.write_str("");
                    s.write_object_path(&unit_object_path(unit_short));
                    s.write_u32(0);
                    s.write_str("");
                    s.write_object_path("/");
                });
            }
        });
        rep.body = enc.into_vec();
        alloc::vec![rep]
    }

    #[cold]
    fn handle_set_env(&mut self, msg: &Message) -> Vec<Message> {
        let mut dec = msg.decoder();
        self.handle_set_env_from_dec(msg, &mut dec)
    }

    #[cold]
    fn handle_set_env_from_dec(&mut self, msg: &Message, dec: &mut Decoder<'_>) -> Vec<Message> {
        let Ok(vars) = dec.read_str_array() else {
            return alloc::vec![Message::error_reply(
                msg,
                "org.freedesktop.DBus.Error.InvalidArgs",
                "expected string array",
            )];
        };
        if !self.user || vars.is_empty() {
            return alloc::vec![Message::method_return(msg)];
        }
        let mut req = String::from("import-env");
        for kv in vars {
            if !kv.contains('=') || kv.bytes().any(|b| b <= 0x20 || b == 0x7f) {
                continue;
            }
            req.push(' ');
            req.push_str(&kv);
        }
        if req.len() > "import-env".len() {
            let _ = self.ctl.ask(&req);
        }
        alloc::vec![Message::method_return(msg)]
    }
}

#[cold]
fn write_dict_str(arr: &mut Encoder, key: &str, val: &str) {
    arr.write_struct(|d| {
        d.write_str(key);
        d.write_variant_str(val);
    });
}

#[cold]
fn introspection_xml(path: &str) -> &'static str {
    if path == "/org/freedesktop/systemd1" {
        "<node name=\"/org/freedesktop/systemd1\">\
         <interface name=\"org.freedesktop.DBus.Peer\">\
          <method name=\"Ping\"/>\
          <method name=\"GetMachineId\"><arg name=\"machine_uuid\" type=\"s\" direction=\"out\"/></method>\
         </interface>\
         <interface name=\"org.freedesktop.systemd1.Manager\">\
          <method name=\"StartUnit\"><arg name=\"name\" type=\"s\" direction=\"in\"/><arg name=\"mode\" type=\"s\" direction=\"in\"/><arg name=\"job\" type=\"o\" direction=\"out\"/></method>\
          <method name=\"StopUnit\"><arg name=\"name\" type=\"s\" direction=\"in\"/><arg name=\"mode\" type=\"s\" direction=\"in\"/><arg name=\"job\" type=\"o\" direction=\"out\"/></method>\
          <method name=\"RestartUnit\"><arg name=\"name\" type=\"s\" direction=\"in\"/><arg name=\"mode\" type=\"s\" direction=\"in\"/><arg name=\"job\" type=\"o\" direction=\"out\"/></method>\
          <method name=\"ReloadUnit\"><arg name=\"name\" type=\"s\" direction=\"in\"/><arg name=\"mode\" type=\"s\" direction=\"in\"/><arg name=\"job\" type=\"o\" direction=\"out\"/></method>\
          <method name=\"LoadUnit\"><arg name=\"name\" type=\"s\" direction=\"in\"/><arg name=\"unit\" type=\"o\" direction=\"out\"/></method>\
          <method name=\"GetUnit\"><arg name=\"name\" type=\"s\" direction=\"in\"/><arg name=\"unit\" type=\"o\" direction=\"out\"/></method>\
          <method name=\"ListUnits\"><arg name=\"units\" type=\"a(ssssssouso)\" direction=\"out\"/></method>\
          <method name=\"Reload\"/>\
          <method name=\"SetEnvironment\"><arg name=\"assignments\" type=\"as\" direction=\"in\"/></method>\
          <method name=\"UnsetEnvironment\"><arg name=\"names\" type=\"as\" direction=\"in\"/></method>\
          <signal name=\"JobRemoved\"><arg name=\"id\" type=\"u\"/><arg name=\"job\" type=\"o\"/><arg name=\"unit\" type=\"s\"/><arg name=\"result\" type=\"s\"/></signal>\
         </interface>\
        </node>"
    } else {
        "<node><interface name=\"org.freedesktop.DBus.Peer\"><method name=\"Ping\"/></interface><interface name=\"org.freedesktop.systemd1.Unit\"/></node>"
    }
}

#[cold]
fn connect_with_retry(bus_addr: &str, sigfd: RawFd) -> Result<BusConn, WireErr> {
    let mut sigbuf = [0u8; 128];
    let mut attempt = 0u32;
    loop {
        if let Ok(n) = sys::read(sigfd, &mut sigbuf) {
            if n > 0 {
                return Err(WireErr::Sys(Errno::INTR));
            }
        }
        match BusConn::connect_and_hello(bus_addr) {
            Ok(conn) => return Ok(conn),
            Err(e) => {
                attempt += 1;
                if attempt >= 100 {
                    return Err(e);
                }
                sys::clock_nanosleep(sys::CLOCK_MONOTONIC, 50_000_000);
            }
        }
    }
}

/// Entrypoint for `graninit dbus-bridge [--user] [--bus ADDR] [--ctl PATH]`.
#[cold]
#[inline(never)]
pub fn run(args: &[&str], user_default: bool, ctl_default: Option<&[u8]>) -> i32 {
    let mut user = user_default;
    let mut bus_override: Option<&str> = None;
    let mut ctl_override: Option<&str> = None;

    let mut i = 0usize;
    while i < args.len() {
        match args[i] {
            "--user" => user = true,
            "--bus" if i + 1 < args.len() => {
                i += 1;
                bus_override = Some(args[i]);
            }
            "--ctl" if i + 1 < args.len() => {
                i += 1;
                ctl_override = Some(args[i]);
            }
            _ => {}
        }
        i += 1;
    }

    let ctl_path: Vec<u8> = if let Some(p) = ctl_override {
        p.as_bytes().to_vec()
    } else if let Some(p) = ctl_default {
        p.to_vec()
    } else if user {
        match read_env_var("XDG_RUNTIME_DIR") {
            Some(rt) => format!("{}/graninit/control", rt.trim_end_matches('/')).into_bytes(),
            None => format!("/run/user/{}/graninit/control", sys::geteuid()).into_bytes(),
        }
    } else {
        DEFAULT_CTL_PATH.as_bytes().to_vec()
    };

    let bus_addr: String = if let Some(b) = bus_override {
        b.to_string()
    } else if user {
        read_env_var("DBUS_SESSION_BUS_ADDRESS").unwrap_or_else(|| {
            let rt = read_env_var("XDG_RUNTIME_DIR")
                .unwrap_or_else(|| format!("/run/user/{}", sys::geteuid()));
            format!("unix:path={}/bus", rt.trim_end_matches('/'))
        })
    } else {
        DEFAULT_SYSTEM_BUS.to_string()
    };

    let notify_sock = read_env_var("NOTIFY_SOCKET");

    let mask = sys::sigbit(sys::SIGTERM) | sys::sigbit(sys::SIGINT);
    let _ = sys::sigprocmask(sys::SIG_BLOCK, mask);
    let Ok(sigfd) = sys::signalfd(mask) else {
        return 1;
    };

    let Ok(mut conn) = connect_with_retry(&bus_addr, sigfd) else {
        sys::close_quiet(sigfd);
        return 1;
    };

    match conn.request_name("org.freedesktop.systemd1", NAME_FLAG_REPLACE_EXISTING) {
        Ok(r) if r == REQUEST_NAME_REPLY_PRIMARY_OWNER || r == REQUEST_NAME_REPLY_ALREADY_OWNER => {
        }
        _ => {
            sys::close_quiet(sigfd);
            return 1;
        }
    }

    let _ = conn.add_match(
        "type='signal',sender='org.freedesktop.DBus',interface='org.freedesktop.DBus',member='NameOwnerChanged'",
    );

    let mut state = BridgeState::new(user, SocketCtl { path: ctl_path });
    state.refresh_bus_names();

    sd_notify_ready(notify_sock.as_deref());

    let Ok(epfd) = sys::epoll_create() else {
        sys::close_quiet(sigfd);
        return 1;
    };
    let _ = sys::epoll_ctl(
        epfd,
        sys::EPOLL_CTL_ADD,
        sigfd,
        sys::EpollEvent {
            events: sys::EPOLIN,
            data: 1,
        },
    );
    let _ = sys::epoll_ctl(
        epfd,
        sys::EPOLL_CTL_ADD,
        conn.raw_fd(),
        sys::EpollEvent {
            events: sys::EPOLIN,
            data: 2,
        },
    );

    let mut events = [sys::EpollEvent { events: 0, data: 0 }; 8];
    let mut sigbuf = [0u8; 128];
    let mut shutdown = false;
    while let Ok(n) = sys::epoll_wait(epfd, &mut events, -1) {
        for ev in &events[..n] {
            if ev.data == 1 {
                let _ = sys::read(sigfd, &mut sigbuf);
                sys::close_quiet(epfd);
                sys::close_quiet(sigfd);
                return 0;
            }
            if ev.data == 2 {
                match conn.recv_msg() {
                    Ok((msg, fds)) => {
                        for fd in fds {
                            sys::close_quiet(fd);
                        }
                        state.pending.push_back((msg, Vec::new()));
                        loop {
                            match conn.try_pop_buffered() {
                                Ok(Some((more, mfds))) => {
                                    for fd in mfds {
                                        sys::close_quiet(fd);
                                    }
                                    state.pending.push_back((more, Vec::new()));
                                }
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
            }
        }
        while let Some((msg, in_fds)) = state.pending.pop_front() {
            for fd in in_fds {
                sys::close_quiet(fd);
            }
            let caller_uid = if msg.msg_type == MsgType::MethodCall && !state.user {
                let sender = msg.sender.as_deref().unwrap_or("");
                state.resolve_caller(&mut conn, sender)
            } else {
                0
            };
            let outbound = state.handle_message(&msg, caller_uid);
            for mut out in outbound {
                let _ = conn.send_msg(&mut out, &[]);
            }
        }
        if shutdown {
            sys::close_quiet(epfd);
            sys::close_quiet(sigfd);
            return 1;
        }
    }
    sys::close_quiet(epfd);
    sys::close_quiet(sigfd);
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    struct FakeCtl {
        calls: Vec<String>,
        bus_names_payload: String,
    }

    impl CtlBackend for FakeCtl {
        fn ask(&mut self, request: &str) -> Result<(bool, String), Errno> {
            self.calls.push(request.to_string());
            if request == "bus-names" {
                return Ok((true, self.bus_names_payload.clone()));
            }
            if request == "status" || request == "status polkit" {
                return Ok((
                    true,
                    String::from("polkit\trunning\td\t42\t1000\t0\t-\t1\n"),
                ));
            }
            if request == "start polkit"
                || request == "bus-ready polkit"
                || request.starts_with("import-env ")
            {
                return Ok((true, String::from("ok\n")));
            }
            Ok((false, String::from("unknown unit")))
        }
    }

    #[test]
    fn start_unit_job_removed_and_name_owner_changed_bus_ready() {
        let ctl = FakeCtl {
            calls: Vec::new(),
            bus_names_payload: String::from("polkit\torg.freedesktop.PolicyKit1\n"),
        };
        let mut bridge = BridgeState::new(false, ctl);

        let mut start_call = Message::method_call(
            "org.freedesktop.systemd1",
            "/org/freedesktop/systemd1",
            "org.freedesktop.systemd1.Manager",
            "StartUnit",
        );
        start_call.serial = 5;
        start_call.sender = Some(String::from(":1.9"));
        start_call.signature = String::from("ss");
        let mut enc = Encoder::new(Endian::Little);
        enc.write_str("polkit.service");
        enc.write_str("replace");
        start_call.body = enc.into_vec();

        let out = bridge.handle_message(&start_call, 0);
        assert_eq!(out.len(), 2);
        assert_eq!(out[0].msg_type, MsgType::MethodReturn);
        assert_eq!(out[0].reply_serial, Some(5));
        assert_eq!(
            out[0].decoder().read_object_path().unwrap(),
            "/org/freedesktop/systemd1/job/1"
        );
        assert_eq!(out[1].msg_type, MsgType::Signal);
        assert_eq!(out[1].member.as_deref(), Some("JobRemoved"));
        let mut sdec = out[1].decoder();
        assert_eq!(sdec.read_u32().unwrap(), 1);
        assert_eq!(
            sdec.read_object_path().unwrap(),
            "/org/freedesktop/systemd1/job/1"
        );
        assert_eq!(sdec.read_str().unwrap(), "polkit.service");
        assert_eq!(sdec.read_str().unwrap(), "done");

        // Unknown unit -> NoSuchUnit error
        let mut missing = start_call.clone();
        missing.serial = 6;
        let mut menc = Encoder::new(Endian::Little);
        menc.write_str("nope.service");
        menc.write_str("replace");
        missing.body = menc.into_vec();
        let err_out = bridge.handle_message(&missing, 0);
        assert_eq!(err_out.len(), 1);
        assert_eq!(err_out[0].msg_type, MsgType::Error);
        assert_eq!(
            err_out[0].error_name.as_deref(),
            Some("org.freedesktop.systemd1.NoSuchUnit")
        );

        // NameOwnerChanged from org.freedesktop.DBus -> bus-ready polkit
        let mut noc = Message::signal(
            "/org/freedesktop/DBus",
            "org.freedesktop.DBus",
            "NameOwnerChanged",
        );
        noc.serial = 7;
        noc.sender = Some(String::from("org.freedesktop.DBus"));
        noc.signature = String::from("sss");
        let mut nenc = Encoder::new(Endian::Little);
        nenc.write_str("org.freedesktop.PolicyKit1");
        nenc.write_str("");
        nenc.write_str(":1.44");
        noc.body = nenc.into_vec();
        assert!(bridge.handle_message(&noc, 0).is_empty());
        assert!(bridge.ctl.calls.iter().any(|c| c == "bus-ready polkit"));
    }

    #[test]
    fn peer_introspect_properties_and_user_set_env() {
        let ctl = FakeCtl {
            calls: Vec::new(),
            bus_names_payload: String::new(),
        };
        let mut bridge = BridgeState::new(true, ctl);

        let mut ping = Message::method_call(
            "org.freedesktop.systemd1",
            "/org/freedesktop/systemd1",
            "org.freedesktop.DBus.Peer",
            "Ping",
        );
        ping.serial = 1;
        let p_out = bridge.handle_message(&ping, 1000);
        assert_eq!(p_out.len(), 1);
        assert_eq!(p_out[0].msg_type, MsgType::MethodReturn);

        let mut set_env = Message::method_call(
            "org.freedesktop.systemd1",
            "/org/freedesktop/systemd1",
            "org.freedesktop.systemd1.Manager",
            "SetEnvironment",
        );
        set_env.serial = 2;
        set_env.signature = String::from("as");
        let mut enc = Encoder::new(Endian::Little);
        enc.write_array(4, |a| {
            a.write_str("WAYLAND_DISPLAY=wayland-0");
            a.write_str("DISPLAY=:0");
        });
        set_env.body = enc.into_vec();
        let e_out = bridge.handle_message(&set_env, 1000);
        assert_eq!(e_out[0].msg_type, MsgType::MethodReturn);
        assert!(bridge
            .ctl
            .calls
            .iter()
            .any(|c| c == "import-env WAYLAND_DISPLAY=wayland-0 DISPLAY=:0"));
    }

    #[test]
    fn system_bridge_denies_non_root_spoofed_signal_and_bad_unit_names() {
        let ctl = FakeCtl {
            calls: Vec::new(),
            bus_names_payload: String::from("polkit\torg.freedesktop.PolicyKit1\n"),
        };
        let mut bridge = BridgeState::new(false, ctl);
        bridge.refresh_bus_names();

        // Non-root (uid 1000) denied on every mutating Manager and Properties.Set call.
        for member in ["StartUnit", "StopUnit", "RestartUnit", "ReloadUnit", "StartTransientUnit"] {
            let mut m = Message::method_call("org.freedesktop.systemd1", "/org/freedesktop/systemd1", "org.freedesktop.systemd1.Manager", member);
            m.serial = 10;
            m.signature = String::from("ss");
            let mut enc = Encoder::new(Endian::Little);
            enc.write_str("polkit.service");
            enc.write_str("replace");
            m.body = enc.into_vec();
            let out = bridge.handle_message(&m, 1000);
            assert_eq!(out[0].error_name.as_deref(), Some("org.freedesktop.DBus.Error.AccessDenied"), "{member}");
        }
        let reload = Message::method_call("org.freedesktop.systemd1", "/org/freedesktop/systemd1", "org.freedesktop.systemd1.Manager", "Reload");
        assert_eq!(bridge.handle_message(&reload, 1000)[0].error_name.as_deref(), Some("org.freedesktop.DBus.Error.AccessDenied"));

        for member in ["SetEnvironment", "UnsetEnvironment", "UnsetAndSetEnvironment"] {
            let mut m = Message::method_call("org.freedesktop.systemd1", "/org/freedesktop/systemd1", "org.freedesktop.systemd1.Manager", member);
            m.serial = 11;
            let out = bridge.handle_message(&m, 1000);
            assert_eq!(out[0].error_name.as_deref(), Some("org.freedesktop.DBus.Error.AccessDenied"), "{member}");
        }
        let pset = Message::method_call("org.freedesktop.systemd1", "/org/freedesktop/systemd1", "org.freedesktop.DBus.Properties", "Set");
        assert_eq!(bridge.handle_message(&pset, 1000)[0].error_name.as_deref(), Some("org.freedesktop.DBus.Error.AccessDenied"));

        // Non-root read-only calls remain allowed.
        let mut gu = Message::method_call("org.freedesktop.systemd1", "/org/freedesktop/systemd1", "org.freedesktop.systemd1.Manager", "GetUnit");
        gu.serial = 12;
        let mut genc = Encoder::new(Endian::Little);
        genc.write_str("polkit.service");
        gu.body = genc.into_vec();
        assert_eq!(bridge.handle_message(&gu, 1000)[0].msg_type, MsgType::MethodReturn);

        // Control-line injection unit name is rejected before ctl.ask.
        let mut inj = Message::method_call("org.freedesktop.systemd1", "/org/freedesktop/systemd1", "org.freedesktop.systemd1.Manager", "StartUnit");
        inj.serial = 13;
        let mut ienc = Encoder::new(Endian::Little);
        ienc.write_str("polkit\npoweroff");
        ienc.write_str("replace");
        inj.body = ienc.into_vec();
        assert_eq!(bridge.handle_message(&inj, 0)[0].error_name.as_deref(), Some("org.freedesktop.DBus.Error.InvalidArgs"));
        assert!(!bridge.ctl.calls.iter().any(|c| c.contains("poweroff")));

        // Spoofed NameOwnerChanged (non-org.freedesktop.DBus sender or None) is ignored.
        for spoof_sender in [None, Some(":1.77")] {
            let mut noc = Message::signal("/org/freedesktop/DBus", "org.freedesktop.DBus", "NameOwnerChanged");
            noc.serial = 14;
            noc.sender = spoof_sender.map(String::from);
            noc.signature = String::from("sss");
            let mut nenc = Encoder::new(Endian::Little);
            nenc.write_str("org.freedesktop.PolicyKit1");
            nenc.write_str("");
            nenc.write_str(":1.44");
            noc.body = nenc.into_vec();
            assert!(bridge.handle_message(&noc, 0).is_empty());
        }
        assert!(!bridge.ctl.calls.iter().any(|c| c == "bus-ready polkit"));

        // resolve_caller in system mode fails closed on empty sender.
        let [s_a, s_b] = sys::socketpair(sys::SOCK_STREAM).unwrap();
        let mut dummy_conn = BusConn::from_fd(s_a);
        assert_eq!(bridge.resolve_caller(&mut dummy_conn, ""), u32::MAX);
        sys::close_quiet(s_b);
    }
}

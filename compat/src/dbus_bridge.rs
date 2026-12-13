//! D-Bus <-> `graninit` activation bridge (`graninit-compat dbus-bridge [--user]`).
//!
//! Claims `org.freedesktop.systemd1` on the system or user bus, loads exact
//! `bus_name -> unit` and `Alias=` mappings from `/etc/graninit`, translates
//! `ActivationRequest` and `StartUnit`/`StopUnit`/`RestartUnit`/`SetEnvironment`/
//! `UnsetAndSetEnvironment` into `graninit` control requests, emits `JobRemoved`,
//! and answers `ListUnitFilesByPatterns` (`[]` on user bus so `startplasma-wayland`
//! cleanly launches `plasma_session`).

use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;
use graninit::client;
use graninit::exec::ExecSetup;
use graninit::sys;

use crate::dbus_wire::{
    BusConn, Decoder, Encoder, Message, MSG_ERROR, MSG_METHOD_CALL, MSG_METHOD_RETURN, MSG_SIGNAL,
};

const BUS_NAME: &str = "org.freedesktop.systemd1";
const MANAGER_PATH: &str = "/org/freedesktop/systemd1";
const IFACE_MANAGER: &str = "org.freedesktop.systemd1.Manager";
const IFACE_ACTIVATOR: &str = "org.freedesktop.systemd1.Activator";
const IFACE_PROPS: &str = "org.freedesktop.DBus.Properties";
const IFACE_INTROSPECT: &str = "org.freedesktop.DBus.Introspectable";
const IFACE_PEER: &str = "org.freedesktop.DBus.Peer";

const INTROSPECT_XML: &str = r#"<!DOCTYPE node PUBLIC "-//freedesktop//DTD D-BUS Object Introspection 1.0//EN" "http://www.freedesktop.org/standards/dbus/1.0/introspect.dtd">
<node>
  <interface name="org.freedesktop.systemd1.Manager">
    <method name="StartUnit"><arg type="s" direction="in"/><arg type="s" direction="in"/><arg type="o" direction="out"/></method>
    <method name="StopUnit"><arg type="s" direction="in"/><arg type="s" direction="in"/><arg type="o" direction="out"/></method>
    <method name="RestartUnit"><arg type="s" direction="in"/><arg type="s" direction="in"/><arg type="o" direction="out"/></method>
    <method name="ReloadUnit"><arg type="s" direction="in"/><arg type="s" direction="in"/><arg type="o" direction="out"/></method>
    <method name="GetUnit"><arg type="s" direction="in"/><arg type="o" direction="out"/></method>
    <method name="LoadUnit"><arg type="s" direction="in"/><arg type="o" direction="out"/></method>
    <method name="ListUnitFilesByPatterns"><arg type="as" direction="in"/><arg type="as" direction="in"/><arg type="a(ss)" direction="out"/></method>
    <method name="SetEnvironment"><arg type="as" direction="in"/></method>
    <method name="UnsetEnvironment"><arg type="as" direction="in"/></method>
    <method name="UnsetAndSetEnvironment"><arg type="as" direction="in"/><arg type="as" direction="in"/></method>
    <method name="StartTransientUnit"><arg type="s" direction="in"/><arg type="s" direction="in"/><arg type="a(sv)" direction="in"/><arg type="a(sa(sv))" direction="in"/><arg type="o" direction="out"/></method>
    <method name="Subscribe"/>
    <method name="Unsubscribe"/>
    <method name="Reload"/>
    <signal name="JobRemoved"><arg type="u"/><arg type="o"/><arg type="s"/><arg type="s"/></signal>
    <property name="Version" type="s" access="read"/>
    <property name="SystemState" type="s" access="read"/>
    <property name="Architecture" type="s" access="read"/>
  </interface>
  <interface name="org.freedesktop.DBus.Properties">
    <method name="Get"><arg type="s" direction="in"/><arg type="s" direction="in"/><arg type="v" direction="out"/></method>
    <method name="GetAll"><arg type="s" direction="in"/><arg type="a{sv}" direction="out"/></method>
  </interface>
</node>"#;

/// Normalizes a systemd unit name (`foo.service` -> `foo`, `dbus-org.bluez.service` -> `bluetooth`).
pub fn normalize_unit(raw: &str) -> String {
    let base = raw.strip_suffix(".service").unwrap_or(raw);
    match base {
        "dbus-org.bluez" => "bluetooth".into(),
        "dbus-org.freedesktop.Avahi" => "avahi-daemon".into(),
        "dbus-org.freedesktop.nm-dispatcher" => "NetworkManager-dispatcher".into(),
        "dbus-org.freedesktop.ModemManager1" => "ModemManager".into(),
        "dbus-org.freedesktop.resolve1" => "systemd-resolved".into(),
        "dbus-org.freedesktop.login1" => "logind".into(),
        "dbus-fi.w1.wpa_supplicant1" => "wpa_supplicant".into(),
        other => other.to_string(),
    }
}

/// Scans `dir/*.gran` for `bus_name = "..."` declarations into `(bus_name, unit_name)`.
pub fn load_bus_map(dir: &str) -> Vec<(String, String)> {
    let mut map = Vec::new();
    let _ = sys::read_dir_each(dir.as_bytes(), |name, _| {
        if let Ok(f) = core::str::from_utf8(name) {
            if f.ends_with(".gran") {
                if let Ok(raw) = sys::read_file(format!("{dir}/{f}").as_bytes(), 128 << 10) {
                    if let Ok(text) = core::str::from_utf8(&raw) {
                        let mut cur_unit = String::new();
                        for line in text.lines().map(str::trim) {
                            if line.starts_with('[') && line.ends_with(']') {
                                cur_unit = line[1..line.len() - 1].to_string();
                            } else if let Some(rest) = line.strip_prefix("bus_name") {
                                if let Some((_, v)) = rest.split_once('=') {
                                    let bn = v.trim().trim_matches('"');
                                    if !cur_unit.is_empty() && !bn.is_empty() {
                                        map.push((bn.to_string(), cur_unit.clone()));
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
        true
    });
    map
}

fn load_aliases(path: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    if let Ok(raw) = sys::read_file(path.as_bytes(), 64 << 10) {
        if let Ok(text) = core::str::from_utf8(&raw) {
            for line in text.lines() {
                if let Some((a, b)) = line.split_once('\t') {
                    out.push((a.trim().to_string(), b.trim().to_string()));
                }
            }
        }
    }
    out
}

fn resolve_unit(raw: &str, aliases: &[(String, String)]) -> String {
    let stripped = raw.strip_suffix(".service").unwrap_or(raw);
    if let Some((_, target)) = aliases.iter().find(|(a, _)| a == raw || a == stripped) {
        return target.clone();
    }
    normalize_unit(raw)
}

fn is_safe_unit(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 128
        && !name.contains('/')
        && !name.contains("..")
        && name.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'@' | b'+'))
}

fn reply_ok(conn: &mut BusConn, req: &Message, sig: &str, body: Vec<u8>) {
    let mut r = Message {
        msg_type: MSG_METHOD_RETURN,
        reply_serial: Some(req.serial),
        destination: req.sender.clone(),
        signature: sig.into(),
        body,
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CtlRes {
    Ok,
    NoSuchUnit,
    Failed,
}

fn classify_ctl_reply(res: Result<String, sys::Errno>) -> CtlRes {
    match res {
        Ok(ref s) if s.starts_with("ok ") => CtlRes::Ok,
        Ok(ref s) if s.contains("no such unit") || s.contains("unknown unit") => CtlRes::NoSuchUnit,
        _ => CtlRes::Failed,
    }
}

fn unit_object_path(unit: &str) -> String {
    let mut out = String::from("/org/freedesktop/systemd1/unit/");
    for b in unit.bytes() {
        if b.is_ascii_alphanumeric() { out.push(b as char); } else { out.push_str(&format!("_{b:02x}")); }
    }
    out
}

/// Parses `StartTransientUnit(name: s, mode: s, properties: a(sv), aux: a(sa(sv)))`,
/// extracting `(unit_name, exec_argv, extra_env)`.
fn parse_transient_unit(body: &[u8]) -> Option<(String, Vec<String>, Vec<(String, String)>)> {
    let mut d = Decoder::new(body, true);
    let name = d.str()?;
    let _mode = d.str()?;
    let props_len = d.u32()? as usize;
    d.align(8)?;
    let props_end = d.pos().checked_add(props_len)?;
    let mut argv: Vec<String> = Vec::new();
    let mut extra_env: Vec<(String, String)> = Vec::new();
    while d.pos() < props_end {
        d.align(8)?;
        if d.pos() >= props_end {
            break;
        }
        let key = d.str()?;
        let vsig = d.sig()?;
        match (key.as_str(), vsig.as_str()) {
            ("ExecStart", "a(sasb)") => {
                let arr_len = d.u32()? as usize;
                d.align(8)?;
                let arr_end = d.pos().checked_add(arr_len)?;
                if d.pos() < arr_end {
                    d.align(8)?;
                    let path = d.str()?;
                    let args = d.str_array()?;
                    let _ignore = d.bool()?;
                    argv = if args.is_empty() { alloc::vec![path] } else { args };
                }
                d.set_pos(arr_end);
            }
            ("Environment", "as") => {
                if let Some(vars) = d.str_array() {
                    for kv in vars {
                        if let Some((k, v)) = kv.split_once('=') {
                            extra_env.push((k.to_string(), v.to_string()));
                        }
                    }
                }
            }
            _ => {
                d.skip_value(&vsig)?;
            }
        }
    }
    Some((name, argv, extra_env))
}

fn set_env_pair(env: &mut Vec<(String, String)>, k: String, v: String) {
    if let Some(slot) = env.iter_mut().find(|(ek, _)| ek == &k) {
        slot.1 = v;
    } else {
        env.push((k, v));
    }
}

fn spawn_transient(argv: &[String], base_env: &[(String, String)], extra_env: &[(String, String)]) -> bool {
    if argv.is_empty() {
        return false;
    }
    let mut env = base_env.to_vec();
    for (k, v) in extra_env {
        set_env_pair(&mut env, k.clone(), v.clone());
    }
    let Ok(setup) = ExecSetup::new(argv, &env) else { return false };
    let null = sys::open(b"/dev/null", sys::o::RDWR | sys::o::CLOEXEC, 0).unwrap_or(0);
    let fds = [(null, 0), (null, 1), (null, 2)];
    let ok = setup.spawn(&fds, None, true).is_ok();
    if null > 2 {
        sys::close_quiet(null);
    }
    ok
}

pub fn run(args: &[&str], envp: &[(String, String)]) -> i32 {
    let user_mode = args.contains(&"--user");
    let runtime = envp
        .iter()
        .rev()
        .find(|(k, _)| k == "XDG_RUNTIME_DIR")
        .map(|(_, v)| v.clone())
        .unwrap_or_else(|| format!("/run/user/{}", sys::geteuid()));
    let bus_addr = if user_mode {
        envp.iter().rev().find(|(k, _)| k == "DBUS_SESSION_BUS_ADDRESS")
            .map(|(_, v)| v.clone()).unwrap_or_else(|| format!("unix:path={runtime}/bus"))
    } else {
        envp.iter().rev().find(|(k, _)| k == "DBUS_SYSTEM_BUS_ADDRESS")
            .map(|(_, v)| v.clone()).unwrap_or_else(|| "unix:path=/run/dbus/system_bus_socket".into())
    };
    let ctl_path = if user_mode {
        format!("{runtime}/graninit/control").into_bytes()
    } else {
        b"/run/graninit/control".to_vec()
    };
    let svcs_dir = if user_mode { "/etc/graninit/user/services.d" } else { "/etc/graninit/services.d" };
    let mut bus_map = load_bus_map(svcs_dir);
    let mut aliases = load_aliases("/etc/graninit/bus-aliases.tsv");

    let Ok(mut conn) = BusConn::connect(&bus_addr) else { return 1 };
    if conn.request_name(BUS_NAME).is_err() {
        return 1;
    }
    let _ = conn.add_match("type='signal',interface='org.freedesktop.systemd1.Activator',member='ActivationRequest'");
    let _ = conn.add_match("type='signal',interface='org.freedesktop.DBus',member='NameOwnerChanged'");
    crate::sd_notify_ready(envp);

    let mut next_job = 1u32;
    let mut live_env: Vec<(String, String)> = envp.to_vec();
    loop {
        while matches!(sys::wait_any_nohang(), Ok((pid, _)) if pid > 0) {}
        let msg = match conn.recv_one() {
            Ok(Some(m)) => m,
            Ok(None) => continue,
            Err(_) => return 1,
        };
        match (msg.msg_type, msg.interface.as_deref(), msg.member.as_deref()) {
            (MSG_SIGNAL, Some(IFACE_ACTIVATOR), Some("ActivationRequest")) => {
                let mut d = Decoder::new(&msg.body, true);
                if let Some(raw_unit) = d.str() {
                    let unit = resolve_unit(&raw_unit, &aliases);
                    if is_safe_unit(&unit) {
                        let _ = client::ask(&format!("start {unit}"), &ctl_path);
                    }
                }
            }
            (MSG_SIGNAL, Some("org.freedesktop.DBus"), Some("NameOwnerChanged")) => {
                let mut d = Decoder::new(&msg.body, true);
                if let (Some(name), Some(_old), Some(new_owner)) = (d.str(), d.str(), d.str()) {
                    if !new_owner.is_empty() && !name.starts_with(':') {
                        if let Some((_, unit)) = bus_map.iter().find(|(b, _)| b == &name) {
                            let _ = client::ask(&format!("bus-ready {unit}"), &ctl_path);
                        }
                    }
                }
            }
            (MSG_METHOD_CALL, Some(IFACE_PEER), Some("Ping")) => {
                reply_ok(&mut conn, &msg, "", Vec::new());
            }
            (MSG_METHOD_CALL, Some(IFACE_INTROSPECT), Some("Introspect")) => {
                let mut enc = Encoder::new();
                enc.push_str(INTROSPECT_XML);
                reply_ok(&mut conn, &msg, "s", enc.buf);
            }
            (MSG_METHOD_CALL, Some(IFACE_MANAGER), Some(member)) => {
                match member {
                    "StartUnit" | "StopUnit" | "RestartUnit" | "TryRestartUnit" | "ReloadUnit" | "ReloadOrRestartUnit" => {
                        let mut d = Decoder::new(&msg.body, true);
                        let raw_unit = d.str().unwrap_or_default();
                        let unit = resolve_unit(&raw_unit, &aliases);
                        let verb = match member {
                            "StopUnit" => "stop",
                            "RestartUnit" | "TryRestartUnit" => "restart",
                            "ReloadUnit" | "ReloadOrRestartUnit" => "reload",
                            _ => "start",
                        };
                        if !is_safe_unit(&unit) {
                            reply_err(&mut conn, &msg, "org.freedesktop.systemd1.NoSuchUnit", "invalid unit");
                            continue;
                        }
                        let res = classify_ctl_reply(client::ask(&format!("{verb} {unit}"), &ctl_path));
                        if res == CtlRes::NoSuchUnit {
                            let _ = sys::write_all(2, format!("dbus-bridge: {member} {raw_unit} -> NoSuchUnit ({unit})\n").as_bytes());
                            reply_err(&mut conn, &msg, "org.freedesktop.systemd1.NoSuchUnit", &format!("Unit {raw_unit} not found."));
                            continue;
                        }
                        let ok = res == CtlRes::Ok;
                        let job_id = next_job;
                        let job_path = format!("/org/freedesktop/systemd1/job/{job_id}");
                        next_job = next_job.wrapping_add(1).max(1);
                        let mut enc = Encoder::new();
                        enc.push_str(&job_path);
                        reply_ok(&mut conn, &msg, "o", enc.buf);

                        // Emit JobRemoved so callers waiting on job completion continue immediately.
                        let mut sig = Encoder::new();
                        sig.push_u32(job_id);
                        sig.push_str(&job_path);
                        sig.push_str(&raw_unit);
                        sig.push_str(if ok { "done" } else { "failed" });
                        let _ = conn.emit_signal(MANAGER_PATH, IFACE_MANAGER, "JobRemoved", "uoss", sig.buf, Vec::new());
                    }
                    "GetUnit" | "LoadUnit" => {
                        let mut d = Decoder::new(&msg.body, true);
                        let raw_unit = d.str().unwrap_or_default();
                        if member == "LoadUnit" && raw_unit.starts_with("dbus-:") {
                            let mut enc = Encoder::new();
                            enc.push_str(&unit_object_path(&raw_unit));
                            reply_ok(&mut conn, &msg, "o", enc.buf);
                            continue;
                        }
                        let unit = resolve_unit(&raw_unit, &aliases);
                        if !is_safe_unit(&unit)
                            || classify_ctl_reply(client::ask(&format!("status {unit}"), &ctl_path)) == CtlRes::NoSuchUnit
                        {
                            reply_err(&mut conn, &msg, "org.freedesktop.systemd1.NoSuchUnit", &format!("Unit {raw_unit} not found."));
                            continue;
                        }
                        let mut enc = Encoder::new();
                        enc.push_str(&unit_object_path(&unit));
                        reply_ok(&mut conn, &msg, "o", enc.buf);
                    }
                    "ListUnitFilesByPatterns" => {
                        // Return empty a(ss) so startplasma-wayland cleanly uses plasma_session.
                        let mut enc = Encoder::new();
                        enc.push_array(8, |_| {});
                        reply_ok(&mut conn, &msg, "a(ss)", enc.buf);
                    }
                    "SetEnvironment" => {
                        let mut d = Decoder::new(&msg.body, true);
                        let mut pairs = Vec::new();
                        if let Some(vars) = d.str_array() {
                            for kv in vars {
                                if !kv.bytes().any(|b| b <= 0x20) {
                                    let _ = client::ask(&format!("set-env {kv}"), &ctl_path);
                                    if let Some((k, v)) = kv.split_once('=') {
                                        set_env_pair(&mut live_env, k.to_string(), v.to_string());
                                        pairs.push((k.to_string(), v.to_string()));
                                    }
                                }
                            }
                        }
                        if !pairs.is_empty() { let _ = conn.update_activation_env(&pairs); }
                        reply_ok(&mut conn, &msg, "", Vec::new());
                    }
                    "UnsetEnvironment" => {
                        let mut d = Decoder::new(&msg.body, true);
                        if let Some(keys) = d.str_array() {
                            for k in keys {
                                if !k.bytes().any(|b| b <= 0x20) {
                                    live_env.retain(|(ek, _)| ek != &k);
                                    let _ = client::ask(&format!("unset-env {k}"), &ctl_path);
                                }
                            }
                        }
                        reply_ok(&mut conn, &msg, "", Vec::new());
                    }
                    "UnsetAndSetEnvironment" => {
                        let mut d = Decoder::new(&msg.body, true);
                        if let Some(unset) = d.str_array() {
                            for k in unset {
                                if !k.bytes().any(|b| b <= 0x20) {
                                    live_env.retain(|(ek, _)| ek != &k);
                                    let _ = client::ask(&format!("unset-env {k}"), &ctl_path);
                                }
                            }
                        }
                        let mut pairs = Vec::new();
                        if let Some(set) = d.str_array() {
                            for kv in set {
                                if !kv.bytes().any(|b| b <= 0x20) {
                                    let _ = client::ask(&format!("set-env {kv}"), &ctl_path);
                                    if let Some((k, v)) = kv.split_once('=') {
                                        set_env_pair(&mut live_env, k.to_string(), v.to_string());
                                        pairs.push((k.to_string(), v.to_string()));
                                    }
                                }
                            }
                        }
                        if !pairs.is_empty() { let _ = conn.update_activation_env(&pairs); }
                        reply_ok(&mut conn, &msg, "", Vec::new());
                    }
                    "Subscribe" | "Unsubscribe" | "Reload" | "ResetFailed" | "ResetFailedUnit" => {
                        if member == "Reload" {
                            let _ = client::ask("daemon-reload", &ctl_path);
                            bus_map = load_bus_map(svcs_dir);
                            aliases = load_aliases("/etc/graninit/bus-aliases.tsv");
                        }
                        reply_ok(&mut conn, &msg, "", Vec::new());
                    }
                    "StartTransientUnit" => {
                        let (raw_unit, ok) = match parse_transient_unit(&msg.body) {
                            Some((name, argv, extra_env)) => {
                                let spawned = spawn_transient(&argv, &live_env, &extra_env);
                                (name, spawned)
                            }
                            None => (String::new(), false),
                        };
                        let job_id = next_job;
                        let job_path = format!("/org/freedesktop/systemd1/job/{job_id}");
                        next_job = next_job.wrapping_add(1).max(1);
                        let mut enc = Encoder::new();
                        enc.push_str(&job_path);
                        reply_ok(&mut conn, &msg, "o", enc.buf);

                        let mut sig = Encoder::new();
                        sig.push_u32(job_id);
                        sig.push_str(&job_path);
                        sig.push_str(&raw_unit);
                        sig.push_str(if ok { "done" } else { "failed" });
                        let _ = conn.emit_signal(MANAGER_PATH, IFACE_MANAGER, "JobRemoved", "uoss", sig.buf, Vec::new());
                    }
                    _ => reply_err(&mut conn, &msg, "org.freedesktop.DBus.Error.UnknownMethod", member),
                }
            }
            (MSG_METHOD_CALL, Some(IFACE_PROPS), Some("Get")) => {
                let mut d = Decoder::new(&msg.body, true);
                let _iface = d.str().unwrap_or_default();
                let prop = d.str().unwrap_or_default();
                let mut enc = Encoder::new();
                match prop.as_str() {
                    "Version" => enc.push_variant_str("256 (graninit-compat)"),
                    "SystemState" => enc.push_variant_str("running"),
                    "Architecture" => enc.push_variant_str("x86-64"),
                    "ActiveState" => enc.push_variant_str("active"),
                    "SubState" => enc.push_variant_str("running"),
                    "LoadState" => enc.push_variant_str("loaded"),
                    _ => {
                        reply_err(&mut conn, &msg, "org.freedesktop.DBus.Error.UnknownProperty", &prop);
                        continue;
                    }
                }
                reply_ok(&mut conn, &msg, "v", enc.buf);
            }
            (MSG_METHOD_CALL, Some(IFACE_PROPS), Some("GetAll")) => {
                let mut enc = Encoder::new();
                enc.push_array(8, |e| {
                    e.push_dict_entry("Version", |e2| e2.push_variant_str("256 (graninit-compat)"));
                    e.push_dict_entry("SystemState", |e2| e2.push_variant_str("running"));
                    e.push_dict_entry("Architecture", |e2| e2.push_variant_str("x86-64"));
                });
                reply_ok(&mut conn, &msg, "a{sv}", enc.buf);
            }
            (MSG_METHOD_CALL, _, _) if msg.path.as_deref() == Some(MANAGER_PATH) => {
                reply_err(&mut conn, &msg, "org.freedesktop.DBus.Error.UnknownMethod", "unsupported");
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_ctl_replies() {
        assert_eq!(classify_ctl_reply(Ok("ok 0 123\n".into())), CtlRes::Ok);
        assert_eq!(classify_ctl_reply(Ok("error 1\nno such unit: dbus-org.freedesktop.home1".into())), CtlRes::NoSuchUnit);
        assert_eq!(classify_ctl_reply(Err(sys::Errno::NOENT)), CtlRes::Failed);
    }

    #[test]
    fn normalizes_dbus_aliases() {
        assert_eq!(normalize_unit("dbus-org.bluez.service"), "bluetooth");
        assert_eq!(normalize_unit("polkit.service"), "polkit");
        assert_eq!(normalize_unit("dbus-org.freedesktop.resolve1.service"), "systemd-resolved");
        assert_eq!(normalize_unit("dbus-fi.w1.wpa_supplicant1.service"), "wpa_supplicant");
    }
}

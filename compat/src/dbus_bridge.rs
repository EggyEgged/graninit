//! D-Bus <-> `graninit` activation bridge (`graninit-compat dbus-bridge [--user]`).
//!
//! Claims `org.freedesktop.systemd1` on the system or user bus, handles
//! `dbus-broker` `ActivationRequest` signals and `org.freedesktop.systemd1.Manager`
//! lifecycle/environment calls (`StartUnit`, `StopUnit`, `RestartUnit`, `GetUnit`,
//! `SetEnvironment`, `UnsetAndSetEnvironment`), and watches `NameOwnerChanged`
//! so `Type=dbus` services notify PID 1 via `bus-ready <unit>`.

use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;
use graninit::client;
use graninit::sys;

use crate::dbus_wire::{
    BusConn, Decoder, Encoder, Message, MSG_ERROR, MSG_METHOD_CALL, MSG_METHOD_RETURN, MSG_SIGNAL,
};

const BUS_NAME: &str = "org.freedesktop.systemd1";
const MANAGER_PATH: &str = "/org/freedesktop/systemd1";
const IFACE_MANAGER: &str = "org.freedesktop.systemd1.Manager";
const IFACE_ACTIVATOR: &str = "org.freedesktop.systemd1.Activator";
const IFACE_PROPS: &str = "org.freedesktop.DBus.Properties";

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
        other => other.to_string(),
    }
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

fn unit_object_path(unit: &str) -> String {
    let mut out = String::from("/org/freedesktop/systemd1/unit/");
    for b in unit.bytes() {
        if b.is_ascii_alphanumeric() {
            out.push(b as char);
        } else {
            out.push_str(&format!("_{b:02x}"));
        }
    }
    out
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
        format!("unix:path={runtime}/bus")
    } else {
        "unix:path=/run/dbus/system_bus_socket".into()
    };
    let ctl_path = if user_mode {
        format!("{runtime}/graninit/control").into_bytes()
    } else {
        b"/run/graninit/control".to_vec()
    };

    let Ok(mut conn) = BusConn::connect(&bus_addr) else { return 1 };
    if conn.request_name(BUS_NAME).is_err() {
        return 1;
    }
    let _ = conn.add_match("type='signal',interface='org.freedesktop.systemd1.Activator',member='ActivationRequest'");
    let _ = conn.add_match("type='signal',interface='org.freedesktop.DBus',member='NameOwnerChanged'");
    crate::sd_notify_ready(envp);

    let mut next_job = 1u32;
    loop {
        let msg = match conn.recv_one() {
            Ok(Some(m)) => m,
            Ok(None) => continue,
            Err(_) => return 1,
        };
        match (msg.msg_type, msg.interface.as_deref(), msg.member.as_deref()) {
            (MSG_SIGNAL, Some(IFACE_ACTIVATOR), Some("ActivationRequest")) => {
                let mut d = Decoder::new(&msg.body, true);
                if let Some(raw_unit) = d.str() {
                    let unit = normalize_unit(&raw_unit);
                    if is_safe_unit(&unit) {
                        let _ = client::ask(&format!("start {unit}"), &ctl_path);
                    }
                }
            }
            (MSG_SIGNAL, Some("org.freedesktop.DBus"), Some("NameOwnerChanged")) => {
                let mut d = Decoder::new(&msg.body, true);
                if let (Some(name), Some(_old), Some(new_owner)) = (d.str(), d.str(), d.str()) {
                    if !new_owner.is_empty() && !name.starts_with(':') {
                        // Notify PID 1 if a unit is waiting on this bus name (best-effort).
                        let short = name.rsplit('.').next().unwrap_or(&name);
                        if is_safe_unit(short) {
                            let _ = client::ask(&format!("bus-ready {short}"), &ctl_path);
                        }
                    }
                }
            }
            (MSG_METHOD_CALL, Some(IFACE_MANAGER), Some(member)) => {
                match member {
                    "StartUnit" | "StopUnit" | "RestartUnit" | "TryRestartUnit" | "ReloadUnit" | "ReloadOrRestartUnit" => {
                        let mut d = Decoder::new(&msg.body, true);
                        let raw_unit = d.str().unwrap_or_default();
                        let unit = normalize_unit(&raw_unit);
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
                        let _ = client::ask(&format!("{verb} {unit}"), &ctl_path);
                        let job_path = format!("/org/freedesktop/systemd1/job/{next_job}");
                        next_job = next_job.wrapping_add(1).max(1);
                        let mut enc = Encoder::new();
                        enc.push_str(&job_path);
                        reply_ok(&mut conn, &msg, "o", enc.buf);
                    }
                    "GetUnit" | "LoadUnit" => {
                        let mut d = Decoder::new(&msg.body, true);
                        let unit = normalize_unit(&d.str().unwrap_or_default());
                        let mut enc = Encoder::new();
                        enc.push_str(&unit_object_path(&unit));
                        reply_ok(&mut conn, &msg, "o", enc.buf);
                    }
                    "SetEnvironment" => {
                        let mut d = Decoder::new(&msg.body, true);
                        if let Some(vars) = d.str_array() {
                            for kv in vars {
                                if !kv.bytes().any(|b| b <= 0x20) {
                                    let _ = client::ask(&format!("set-env {kv}"), &ctl_path);
                                }
                            }
                        }
                        reply_ok(&mut conn, &msg, "", Vec::new());
                    }
                    "UnsetEnvironment" => {
                        let mut d = Decoder::new(&msg.body, true);
                        if let Some(keys) = d.str_array() {
                            for k in keys {
                                if !k.bytes().any(|b| b <= 0x20) {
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
                                    let _ = client::ask(&format!("unset-env {k}"), &ctl_path);
                                }
                            }
                        }
                        if let Some(set) = d.str_array() {
                            for kv in set {
                                if !kv.bytes().any(|b| b <= 0x20) {
                                    let _ = client::ask(&format!("set-env {kv}"), &ctl_path);
                                }
                            }
                        }
                        reply_ok(&mut conn, &msg, "", Vec::new());
                    }
                    "Subscribe" | "Unsubscribe" | "Reload" => {
                        if member == "Reload" {
                            let _ = client::ask("daemon-reload", &ctl_path);
                        }
                        reply_ok(&mut conn, &msg, "", Vec::new());
                    }
                    "StartTransientUnit" => {
                        let job_path = format!("/org/freedesktop/systemd1/job/{next_job}");
                        next_job = next_job.wrapping_add(1).max(1);
                        let mut enc = Encoder::new();
                        enc.push_str(&job_path);
                        reply_ok(&mut conn, &msg, "o", enc.buf);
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
    fn normalizes_dbus_aliases() {
        assert_eq!(normalize_unit("dbus-org.bluez.service"), "bluetooth");
        assert_eq!(normalize_unit("polkit.service"), "polkit");
        assert_eq!(normalize_unit("dbus-org.freedesktop.resolve1.service"), "systemd-resolved");
    }
}

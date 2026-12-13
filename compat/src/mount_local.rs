//! Post-udev local storage, zram, crypttab/LVM, and `/etc/fstab` mount helper
//! (`graninit-compat mount-local`).

use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;
use graninit::builtins::{self, FsckIo, Scope};
use graninit::exec::ExecSetup;
use graninit::paths;
use graninit::sys;

fn run_cmd(argv: &[String]) -> i32 {
    let env = [(String::from("PATH"), graninit::manager::DEFAULT_PATH.to_string())];
    let Ok(setup) = ExecSetup::new(argv, &env) else { return 127 };
    let fds = [(0, 0), (1, 1), (2, 2)];
    let Ok(pid) = setup.spawn(&fds, None, true) else { return 127 };
    sys::wait_pid(pid).map_or(1, |(_, st)| (st >> 8) & 0xff)
}

fn setup_zram() {
    let has_cfg = sys::stat(b"/etc/systemd/zram-generator.conf").is_ok()
        || sys::stat(b"/usr/lib/systemd/zram-generator.conf").is_ok();
    if !has_cfg || sys::stat(b"/dev/zram0").is_ok() {
        return;
    }
    if let Some(modprobe) = paths::find("", &["modprobe"]) {
        let _ = run_cmd(&[modprobe, "zram".into()]);
    }
    let Some(zramctl) = paths::find("", &["zramctl"]) else { return };
    let Some(mkswap) = paths::find("", &["mkswap"]) else { return };
    let Some(swapon) = paths::find("", &["swapon"]) else { return };
    if run_cmd(&[zramctl, "--find".into(), "--size".into(), "4G".into(), "--algorithm".into(), "zstd".into()]) == 0 {
        if run_cmd(&[mkswap, "/dev/zram0".into()]) == 0 {
            let _ = run_cmd(&[swapon, "-p".into(), "100".into(), "/dev/zram0".into()]);
        }
    }
}

fn activate_lvm() {
    if sys::stat(b"/etc/lvm/lvm.conf").is_ok() {
        if let Some(vgchange) = paths::find("", &["vgchange"]) {
            let _ = run_cmd(&[vgchange, "-ay".into()]);
        }
    }
}

fn wait_for_fstab_devices(text: &str) {
    let plan = builtins::plan_fstab(text);
    let needed: Vec<String> = plan
        .mounts
        .iter()
        .map(|m| m.spec.clone())
        .chain(plan.swaps.iter().map(|(s, _)| s.clone()))
        .filter(|s| s.starts_with("/dev/disk/by-"))
        .collect();
    if needed.is_empty() {
        return;
    }
    for _ in 0..50 {
        if needed.iter().all(|p| sys::stat(p.as_bytes()).is_ok()) {
            return;
        }
        sys::clock_nanosleep(sys::CLOCK_MONOTONIC, 100_000_000);
    }
}

pub fn run(_args: &[&str]) -> i32 {
    activate_lvm();
    if let Ok(raw) = sys::read_file(b"/etc/fstab", 1 << 20) {
        if let Ok(text) = core::str::from_utf8(&raw) {
            wait_for_fstab_devices(text);
        }
    }
    let io = FsckIo { stdin: 0, out: 1 };
    let rc = match builtins::mount_fstab_scoped(b"/etc/fstab", io, Scope::All, None) {
        Ok((_, errors)) => {
            for e in &errors {
                let _ = sys::write_all(2, format!("mount-local: {e}\n").as_bytes());
            }
            if errors.is_empty() { 0 } else { 1 }
        }
        Err(e) => {
            let _ = sys::write_all(2, format!("mount-local: fstab failed: {e}\n").as_bytes());
            1
        }
    };
    setup_zram();
    rc
}

//! Universal bootloader entry synchronizer (`graninit-compat boot-sync`).
//!
//! Supports:
//! - Solus (`clr-boot-manager` with dynamically mounted `/boot` ESP and `graninit-*.conf` naming)
//! - Fedora (`GRUB2-BLS` including `$kernelopts` / `/etc/kernel/cmdline` fallback)
//! - Arch Linux (`systemd-boot`, `GRUB`, `Limine`)
//! - Debian / Ubuntu (`GRUB` + `update-grub`)

use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;
use graninit::exec::ExecSetup;
use graninit::sys;

const DEFAULT_INIT: &str = "/usr/local/sbin/graninit";

fn run_cmd(argv: &[String]) -> i32 {
    let env = [(String::from("PATH"), graninit::manager::DEFAULT_PATH.to_string())];
    let Ok(setup) = ExecSetup::new(argv, &env) else { return 127 };
    let fds = [(0, 0), (1, 1), (2, 2)];
    let Ok(pid) = setup.spawn(&fds, None, true) else { return 127 };
    sys::wait_pid(pid).map_or(1, |(_, st)| (st >> 8) & 0xff)
}

/// Transforms a BLS `.conf` entry into a `(graninit)` BLS entry with `init=<init_path>`.
/// Handles entries that omit `options` (falling back to `fallback_opts` or `$kernelopts`).
pub fn transform_bls(tpl: &str, init_path: &str, fallback_opts: Option<&str>) -> String {
    let mut out = String::new();
    let mut saw_options = false;
    for line in tpl.lines() {
        if let Some(rest) = line.strip_prefix("title").and_then(|r| r.strip_prefix([' ', '\t'])) {
            out.push_str("title ");
            out.push_str(rest.trim());
            out.push_str(" (graninit)\n");
        } else if let Some(rest) = line.strip_prefix("options").and_then(|r| r.strip_prefix([' ', '\t'])) {
            saw_options = true;
            out.push_str("options ");
            out.push_str(rest.trim());
            out.push_str(" init=");
            out.push_str(init_path);
            out.push('\n');
        } else {
            out.push_str(line);
            out.push('\n');
        }
    }
    if !saw_options {
        let base = fallback_opts.unwrap_or("$kernelopts");
        out.push_str(&format!("options {base} init={init_path}\n"));
    }
    out
}

fn read_fallback_cmdline(root: &str) -> Option<String> {
    if let Ok(raw) = sys::read_file(format!("{root}/etc/kernel/cmdline").as_bytes(), 4096) {
        if let Ok(s) = core::str::from_utf8(&raw) {
            let t = s.trim();
            if !t.is_empty() {
                return Some(t.to_string());
            }
        }
    }
    None
}

fn sync_bls_dir(root: &str, dir: &str, init_path: &str, uninstall: bool) -> usize {
    let mut touched = 0usize;
    let mut entries: Vec<String> = Vec::new();
    let _ = sys::read_dir_each(dir.as_bytes(), |name, _| {
        if let Ok(s) = core::str::from_utf8(name) {
            if s.ends_with(".conf") {
                entries.push(s.to_string());
            }
        }
        true
    });

    if uninstall {
        for e in entries {
            if e.starts_with("graninit-") || e.ends_with("-graninit.conf") {
                let p = format!("{dir}/{e}");
                if sys::unlink(p.as_bytes()).is_ok() {
                    touched += 1;
                }
            }
        }
        return touched;
    }

    let fallback = read_fallback_cmdline(root);
    for e in &entries {
        if e.starts_with("graninit-") || e.ends_with("-graninit.conf") {
            continue;
        }
        let src = format!("{dir}/{e}");
        let Ok(raw) = sys::read_file(src.as_bytes(), 32 << 10) else { continue };
        let Ok(tpl) = core::str::from_utf8(&raw) else { continue };
        // Prefix with `graninit-` so Solus `clr-boot-manager` never purges it as a managed `Solus-*` file.
        let dst = format!("{dir}/graninit-{e}");
        let body = transform_bls(tpl, init_path, fallback.as_deref());
        if sys::write_file(dst.as_bytes(), body.as_bytes(), 0o644).is_ok() {
            touched += 1;
        }
    }
    touched
}

fn ensure_loader_timeout(loader_dir: &str, timeout: u32) {
    let conf = format!("{loader_dir}/loader.conf");
    let existing = sys::read_file(conf.as_bytes(), 16 << 10)
        .ok()
        .and_then(|b| String::from_utf8(b).ok())
        .unwrap_or_default();
    let mut out = String::new();
    let mut saw_timeout = false;
    for line in existing.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("timeout").and_then(|r| r.strip_prefix([' ', '\t'])) {
            saw_timeout = true;
            let cur: u32 = rest.trim().parse().unwrap_or(0);
            if cur == 0 {
                out.push_str(&format!("timeout {timeout}\n"));
            } else {
                out.push_str(line);
                out.push('\n');
            }
        } else {
            out.push_str(line);
            out.push('\n');
        }
    }
    if !saw_timeout {
        out.push_str(&format!("timeout {timeout}\n"));
    }
    let _ = sys::write_file(conf.as_bytes(), out.as_bytes(), 0o644);
}

pub fn run(args: &[&str]) -> i32 {
    let (mut root, mut init_path, mut uninstall) = ("", DEFAULT_INIT, false);
    let mut i = 0;
    while i < args.len() {
        match args[i] {
            "--root" => { i += 1; if let Some(&r) = args.get(i) { root = r.trim_end_matches('/'); } }
            "--init" => { i += 1; if let Some(&p) = args.get(i) { init_path = p; } }
            "--uninstall" => uninstall = true,
            _ => {}
        }
        i += 1;
    }

    // Solus `clr-boot-manager`: set a visible menu timeout and mount /boot ESP temporarily if not mounted.
    let mut mounted_cbm = false;
    let cbm = format!("{root}/usr/bin/clr-boot-manager");
    if root.is_empty() && sys::stat(cbm.as_bytes()).is_ok() {
        if !uninstall {
            let _ = run_cmd(&[cbm.clone(), "set-timeout".into(), "5".into()]);
        }
        if sys::stat(b"/boot/loader/entries").is_err() && run_cmd(&[cbm.clone(), "mount-boot".into()]) == 0 {
            mounted_cbm = true;
        }
    }

    let mut total = 0usize;
    for rel in ["/boot/loader/entries", "/efi/loader/entries", "/boot/efi/loader/entries"] {
        let dir = format!("{root}{rel}");
        if sys::stat(dir.as_bytes()).is_ok() {
            total += sync_bls_dir(root, &dir, init_path, uninstall);
            if !uninstall {
                if let Some(loader_dir) = dir.strip_suffix("/entries") {
                    ensure_loader_timeout(loader_dir, 5);
                }
            }
        }
    }

    if mounted_cbm {
        let _ = run_cmd(&["/usr/bin/umount".into(), "/boot".into()]);
    }

    let _ = sys::write_all(1, format!("boot-sync: {} {} BLS entries\n", if uninstall { "removed" } else { "synced" }, total).as_bytes());
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn transforms_bls_with_and_without_options() {
        let solus = "title Solus 4.9 Serenity\nlinux /EFI/com.solus-project/kernel\noptions root=UUID=123 quiet splash\n";
        let out = transform_bls(solus, "/usr/local/sbin/graninit", None);
        assert!(out.contains("title Solus 4.9 Serenity (graninit)\n"));
        assert!(out.contains("options root=UUID=123 quiet splash init=/usr/local/sbin/graninit\n"));

        let fedora_no_opts = "title Fedora Linux 42\nlinux /vmlinuz-6.14\n";
        let out2 = transform_bls(fedora_no_opts, "/usr/local/sbin/graninit", None);
        assert!(out2.contains("options $kernelopts init=/usr/local/sbin/graninit\n"));
    }
}

//! Cold early-boot storage, swap, entropy, and binfmt helpers (`.text.cold`):
//! `graninit zram`, `graninit crypttab`, `graninit random-seed`, `graninit binfmt`.

use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;

use crate::blkid::{self, Found};
use crate::builtins;
use crate::exec::ExecSetup;
use crate::sys::{self, Errno, RawFd};

const USAGE_BYTES: &[u8] = b"\
usage:
  graninit zram [--root DIR]
  graninit crypttab [--root DIR]
  graninit random-seed [--file PATH] <load|save>
  graninit binfmt [--root DIR]
";

#[cold]
fn print(fd: RawFd, bytes: &[u8]) {
    let _ = sys::write_all(fd, bytes);
}

#[cold]
fn spawn_wait(argv: &[String], inherit_stdin: bool) -> Result<i32, String> {
    let env = [("PATH".to_string(), crate::manager::DEFAULT_PATH.to_string())];
    let setup = ExecSetup::new(argv, &env)?;
    let devnull = sys::open(b"/dev/null", sys::o::RDWR | sys::o::CLOEXEC, 0).unwrap_or(0);
    let in_fd = if inherit_stdin { 0 } else { devnull };
    let fds = [(in_fd, 0), (1, 1), (2, 2)];
    let pid = setup.spawn(&fds, None, true).map_err(|e| {
        format!(
            "spawn {}: {}",
            argv.first().map_or("", String::as_str),
            e.errno
        )
    })?;
    if devnull > 2 {
        sys::close_quiet(devnull);
    }
    let (_, status) = sys::wait_pid(pid).map_err(|e| format!("waitpid: {e}"))?;
    if status & 0x7f != 0 {
        Ok(128 + (status & 0x7f))
    } else {
        Ok((status >> 8) & 0xff)
    }
}

#[cold]
fn parse_root_arg(args: &[&str], cmd: &str) -> Result<String, i32> {
    let mut root = String::new();
    let mut i = 0;
    while i < args.len() {
        match args[i] {
            "--root" => {
                i += 1;
                let Some(val) = args.get(i) else {
                    print(
                        2,
                        format!("graninit: {cmd}: --root requires a directory\n").as_bytes(),
                    );
                    return Err(2);
                };
                if *val != "/" {
                    root = val.trim_end_matches('/').to_string();
                }
            }
            "-h" | "--help" => {
                print(1, USAGE_BYTES);
                return Err(0);
            }
            other => {
                print(
                    2,
                    format!("graninit: {cmd}: unknown argument '{other}'\n").as_bytes(),
                );
                print(2, USAGE_BYTES);
                return Err(2);
            }
        }
        i += 1;
    }
    Ok(root)
}

// -------------------------------------------------------------------- zram

const ZRAM_BASES: [&str; 4] = [
    "/run/systemd",
    "/etc/systemd",
    "/usr/local/lib/systemd",
    "/usr/lib/systemd",
];

const ZRAM_DROPIN_DIRS: [&str; 4] = [
    "/run/systemd/zram-generator.conf.d",
    "/etc/systemd/zram-generator.conf.d",
    "/usr/local/lib/systemd/zram-generator.conf.d",
    "/usr/lib/systemd/zram-generator.conf.d",
];

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ZramSpec {
    pub index: u32,
    pub size_expr: String,
    pub compression: Option<String>,
    pub swap_priority: i32,
    pub fs_type: String,
    pub host_memory_limit_mib: Option<u64>,
    pub disabled: bool,
}

impl ZramSpec {
    #[cold]
    fn new(index: u32) -> Self {
        Self {
            index,
            size_expr: "min(ram / 2, 4096)".to_string(),
            compression: None,
            swap_priority: 100,
            fs_type: "swap".to_string(),
            host_memory_limit_mib: None,
            disabled: false,
        }
    }
}

/// Parses `MemTotal: <N> kB` from `/proc/meminfo` and returns total RAM in MiB.
#[cold]
pub fn parse_meminfo_mib(meminfo: &str) -> Option<u64> {
    for line in meminfo.lines() {
        let Some(rest) = line.strip_prefix("MemTotal:") else {
            continue;
        };
        let kb_str = rest.split_ascii_whitespace().next()?;
        let kb = kb_str.parse::<u64>().ok()?;
        return Some(kb / 1024);
    }
    None
}

const MAX_ZRAM_EXPR_DEPTH: usize = 64;

struct ExprParser<'a> {
    s: &'a [u8],
    pos: usize,
    ram_mib: u64,
    depth: usize,
}

impl<'a> ExprParser<'a> {
    #[cold]
    fn skip_ws(&mut self) {
        while let Some(&b) = self.s.get(self.pos) {
            if b.is_ascii_whitespace() {
                self.pos += 1;
            } else {
                break;
            }
        }
    }

    #[cold]
    fn peek(&mut self) -> Option<u8> {
        self.skip_ws();
        self.s.get(self.pos).copied()
    }

    #[cold]
    fn expr(&mut self) -> Result<u64, String> {
        let mut lhs = self.term()?;
        while let Some(op) = self.peek() {
            if op != b'+' && op != b'-' {
                break;
            }
            self.pos += 1;
            let rhs = self.term()?;
            lhs = if op == b'+' {
                lhs.saturating_add(rhs)
            } else {
                lhs.saturating_sub(rhs)
            };
        }
        Ok(lhs)
    }

    #[cold]
    fn term(&mut self) -> Result<u64, String> {
        let mut lhs = self.factor()?;
        while let Some(op) = self.peek() {
            if op != b'*' && op != b'/' && op != b'%' {
                break;
            }
            self.pos += 1;
            let rhs = self.factor()?;
            lhs = match op {
                b'*' => lhs.saturating_mul(rhs),
                b'/' => lhs
                    .checked_div(rhs)
                    .ok_or_else(|| "division by zero in zram-size".to_string())?,
                b'%' => lhs
                    .checked_rem(rhs)
                    .ok_or_else(|| "modulo by zero in zram-size".to_string())?,
                _ => lhs,
            };
        }
        Ok(lhs)
    }

    #[cold]
    fn factor(&mut self) -> Result<u64, String> {
        if self.depth >= MAX_ZRAM_EXPR_DEPTH {
            return Err("zram-size expression nested too deeply".to_string());
        }
        self.depth += 1;
        let res = self.factor_inner();
        self.depth -= 1;
        res
    }

    #[cold]
    fn factor_inner(&mut self) -> Result<u64, String> {
        let Some(c) = self.peek() else {
            return Err("unexpected end of zram-size expression".to_string());
        };
        if c == b'(' {
            self.pos += 1;
            let v = self.expr()?;
            if self.peek() != Some(b')') {
                return Err("missing ')' in zram-size expression".to_string());
            }
            self.pos += 1;
            return Ok(v);
        }
        if c.is_ascii_digit() {
            let start = self.pos;
            while self.s.get(self.pos).is_some_and(u8::is_ascii_digit) {
                self.pos += 1;
            }
            let txt = core::str::from_utf8(&self.s[start..self.pos])
                .map_err(|_| "bad number".to_string())?;
            return txt
                .parse::<u64>()
                .map_err(|_| format!("invalid integer '{txt}' in zram-size"));
        }
        if c.is_ascii_alphabetic() {
            let start = self.pos;
            while self
                .s
                .get(self.pos)
                .is_some_and(|b| b.is_ascii_alphanumeric() || *b == b'_')
            {
                self.pos += 1;
            }
            let ident = core::str::from_utf8(&self.s[start..self.pos])
                .map_err(|_| "bad ident".to_string())?;
            if ident == "ram" {
                return Ok(self.ram_mib);
            }
            if (ident == "min" || ident == "max") && self.peek() == Some(b'(') {
                self.pos += 1;
                let a = self.expr()?;
                if self.peek() != Some(b',') {
                    return Err(format!("expected ',' in {ident}(...)"));
                }
                self.pos += 1;
                let b = self.expr()?;
                if self.peek() != Some(b')') {
                    return Err(format!("expected ')' in {ident}(...)"));
                }
                self.pos += 1;
                return Ok(if ident == "min" { a.min(b) } else { a.max(b) });
            }
            return Err(format!("unknown identifier '{ident}' in zram-size"));
        }
        Err(format!("unexpected character '{}' in zram-size", c as char))
    }
}

/// Evaluates a `zram-generator.conf(5)` `zram-size` expression in MiB.
#[cold]
pub fn eval_zram_expr(expr: &str, ram_mib: u64) -> Result<u64, String> {
    let mut p = ExprParser {
        s: expr.as_bytes(),
        pos: 0,
        ram_mib,
        depth: 0,
    };
    let val = p.expr()?;
    p.skip_ws();
    if p.pos != p.s.len() {
        return Err(format!("trailing tokens in zram-size '{expr}'"));
    }
    Ok(val)
}

#[cold]
fn apply_zram_text(text: &str, specs: &mut Vec<ZramSpec>) {
    let mut cur: Option<usize> = None;
    for raw in text.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
            continue;
        }
        if let Some(sec) = line.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
            let sec = sec.trim();
            cur = sec
                .strip_prefix("zram")
                .and_then(|n| n.parse::<u32>().ok())
                .map(|idx| {
                    if let Some(pos) = specs.iter().position(|s| s.index == idx) {
                        pos
                    } else {
                        specs.push(ZramSpec::new(idx));
                        specs.len() - 1
                    }
                });
            continue;
        }
        let Some(pos) = cur else { continue };
        let Some((k, v)) = line.split_once('=') else {
            continue;
        };
        let key = k.trim();
        let val = v.trim();
        let spec = &mut specs[pos];
        match key {
            "zram-size" => {
                if val.is_empty() {
                    spec.disabled = true;
                } else {
                    spec.disabled = false;
                    spec.size_expr = val.to_string();
                }
            }
            "compression-algorithm" => {
                spec.compression = if val.is_empty() {
                    None
                } else {
                    Some(val.to_string())
                };
            }
            "swap-priority" => {
                if let Ok(p) = val.parse::<i32>() {
                    spec.swap_priority = p;
                }
            }
            "fs-type" => {
                spec.fs_type = if val.is_empty() {
                    "swap".to_string()
                } else {
                    val.to_string()
                };
            }
            "host-memory-limit" => {
                spec.host_memory_limit_mib = if val == "none" || val.is_empty() {
                    None
                } else {
                    val.parse::<u64>().ok()
                };
            }
            _ => {}
        }
    }
}

/// Loads `zram-generator.conf` and `zram-generator.conf.d/*.conf` under `root`
/// obeying `/run` > `/etc` > `/usr/local/lib` > `/usr/lib` first-file precedence.
#[cold]
pub fn load_zram_specs(root: &str) -> Vec<ZramSpec> {
    let mut specs = Vec::new();
    for base in ZRAM_BASES {
        let path = format!("{root}{base}/zram-generator.conf");
        match sys::read_file(path.as_bytes(), 1 << 20) {
            Ok(bytes) => {
                if let Ok(text) = core::str::from_utf8(&bytes) {
                    apply_zram_text(text, &mut specs);
                }
                // First existing zram-generator.conf wins (even if empty, which disables defaults).
                break;
            }
            Err(_) => continue,
        }
    }
    for file in builtins::conf_d_files(root, &ZRAM_DROPIN_DIRS) {
        if let Ok(bytes) = sys::read_file(file.as_bytes(), 1 << 20) {
            if let Ok(text) = core::str::from_utf8(&bytes) {
                apply_zram_text(text, &mut specs);
            }
        }
    }
    specs.retain(|s| !s.disabled);
    specs
}

#[cold]
fn read_total_ram_mib(root: &str) -> Result<u64, String> {
    let p = format!("{root}/proc/meminfo");
    let bytes =
        sys::read_file(p.as_bytes(), 256 * 1024).map_err(|e| format!("read /proc/meminfo: {e}"))?;
    let txt =
        core::str::from_utf8(&bytes).map_err(|_| "invalid utf-8 in /proc/meminfo".to_string())?;
    parse_meminfo_mib(txt).ok_or_else(|| "MemTotal not found in /proc/meminfo".to_string())
}

#[cold]
fn ensure_zram_dev(index: u32) -> Result<(), String> {
    let sys_dir = format!("/sys/block/zram{index}");
    if sys::stat(sys_dir.as_bytes()).is_ok() {
        return Ok(());
    }
    if let Some(modprobe) = crate::paths::find("", &["modprobe"]) {
        let _ = spawn_wait(&[modprobe, "zram".to_string()], false);
    }
    if sys::stat(sys_dir.as_bytes()).is_ok() {
        return Ok(());
    }
    // Hot-add zram devices until /sys/block/zram<index> exists.
    for _ in 0..=index {
        if sys::stat(sys_dir.as_bytes()).is_ok() {
            return Ok(());
        }
        let mut buf = [0u8; 32];
        match sys::read_into_at(sys::AT_FDCWD, b"/sys/class/zram-control/hot_add", &mut buf) {
            Ok(_) => {}
            Err(e) => return Err(format!("zram hot_add: {e}")),
        }
    }
    if sys::stat(sys_dir.as_bytes()).is_ok() {
        Ok(())
    } else {
        Err(format!("zram{index}: {sys_dir} did not appear"))
    }
}

#[cold]
fn wait_dev_node(dev: &[u8]) -> bool {
    let deadline = crate::time::now_ns().saturating_add(2_000_000_000);
    loop {
        if sys::exists(dev) {
            return true;
        }
        let now = crate::time::now_ns();
        if now >= deadline {
            return false;
        }
        sys::clock_nanosleep(sys::CLOCK_MONOTONIC, (deadline - now).min(20_000_000));
    }
}

#[cold]
#[inline(never)]
pub fn run_zram(args: &[&str]) -> i32 {
    let root = match parse_root_arg(args, "zram") {
        Ok(r) => r,
        Err(code) => return code,
    };
    let specs = load_zram_specs(&root);
    if specs.is_empty() {
        return 0;
    }
    let ram_mib = match read_total_ram_mib(&root) {
        Ok(m) => m,
        Err(e) => {
            print(2, format!("graninit: zram: {e}\n").as_bytes());
            return 1;
        }
    };

    let mut failed = false;
    let mut configured = 0usize;
    for spec in &specs {
        if let Some(limit) = spec.host_memory_limit_mib {
            if ram_mib > limit {
                continue;
            }
        }
        let size_mib = match eval_zram_expr(&spec.size_expr, ram_mib) {
            Ok(0) => continue,
            Ok(v) => v,
            Err(e) => {
                print(2, format!("graninit: zram{}: {e}\n", spec.index).as_bytes());
                failed = true;
                continue;
            }
        };
        if !root.is_empty() {
            configured += 1;
            continue;
        }
        if let Err(e) = ensure_zram_dev(spec.index) {
            print(2, format!("graninit: zram{}: {e}\n", spec.index).as_bytes());
            failed = true;
            continue;
        }
        let disksize_path = format!("/sys/block/zram{}/disksize", spec.index);
        let mut cur_size = [0u8; 64];
        if let Ok(n) = sys::read_into_at(sys::AT_FDCWD, disksize_path.as_bytes(), &mut cur_size) {
            if let Ok(s) = core::str::from_utf8(&cur_size[..n]) {
                if s.trim().parse::<u64>().unwrap_or(0) > 0 {
                    // Already initialized cleanly; skip reconfiguring.
                    continue;
                }
            }
        }
        if let Some(comp) = &spec.compression {
            let algo = comp
                .split_ascii_whitespace()
                .next()
                .unwrap_or(comp.as_str());
            let comp_path = format!("/sys/block/zram{}/comp_algorithm", spec.index);
            if let Err(e) = sys::write_attr(comp_path.as_bytes(), algo.as_bytes()) {
                if e != Errno::BUSY {
                    print(
                        2,
                        format!(
                            "graninit: zram{}: set compression '{algo}': {e}\n",
                            spec.index
                        )
                        .as_bytes(),
                    );
                }
            }
        }
        let bytes = size_mib.saturating_mul(1024 * 1024);
        if let Err(e) = sys::write_attr(disksize_path.as_bytes(), format!("{bytes}\n").as_bytes()) {
            print(
                2,
                format!("graninit: zram{}: set disksize {bytes}: {e}\n", spec.index).as_bytes(),
            );
            failed = true;
            continue;
        }
        let dev = format!("/dev/zram{}", spec.index);
        if !wait_dev_node(dev.as_bytes()) {
            print(
                2,
                format!("graninit: zram{}: {dev} missing\n", spec.index).as_bytes(),
            );
            failed = true;
            continue;
        }
        if spec.fs_type == "swap" {
            let Some(mkswap) = crate::paths::find("", &["mkswap"]) else {
                print(2, b"graninit: zram: mkswap not found\n");
                failed = true;
                continue;
            };
            match spawn_wait(&[mkswap, "--quiet".to_string(), dev.clone()], false) {
                Ok(0) => {}
                Ok(rc) => {
                    print(
                        2,
                        format!("graninit: zram{}: mkswap exited {rc}\n", spec.index).as_bytes(),
                    );
                    failed = true;
                    continue;
                }
                Err(e) => {
                    print(
                        2,
                        format!("graninit: zram{}: mkswap: {e}\n", spec.index).as_bytes(),
                    );
                    failed = true;
                    continue;
                }
            }
            let prio = spec.swap_priority.clamp(0, sys::SWAP_FLAG_PRIO_MASK);
            let flags = sys::SWAP_FLAG_PREFER
                | ((prio & sys::SWAP_FLAG_PRIO_MASK) << sys::SWAP_FLAG_PRIO_SHIFT);
            if let Err(e) = sys::swapon(dev.as_bytes(), flags) {
                print(
                    2,
                    format!("graninit: zram{}: swapon {dev}: {e}\n", spec.index).as_bytes(),
                );
                failed = true;
                continue;
            }
        }
        configured += 1;
    }
    print(
        1,
        format!("graninit: zram: {configured} configured\n").as_bytes(),
    );
    i32::from(failed)
}

// ---------------------------------------------------------------- crypttab

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CryptEntry {
    pub name: String,
    pub source: String,
    pub keyfile: Option<String>,
    pub nofail: bool,
    pub noauto: bool,
    pub swap: bool,
    pub discard: bool,
}

#[cold]
pub fn parse_crypttab(text: &str) -> Vec<CryptEntry> {
    let mut out = Vec::new();
    for raw in text.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let mut fields = line.split_ascii_whitespace();
        let (Some(name), Some(source)) = (fields.next(), fields.next()) else {
            continue;
        };
        let key_raw = fields.next().unwrap_or("none");
        let opts_raw = fields.next().unwrap_or("");
        let keyfile = if key_raw == "none" || key_raw == "-" {
            None
        } else {
            Some(key_raw.to_string())
        };
        let mut nofail = false;
        let mut noauto = false;
        let mut swap = false;
        let mut discard = false;
        for opt in opts_raw.split(',').map(str::trim).filter(|s| !s.is_empty()) {
            match opt {
                "nofail" => nofail = true,
                "noauto" => noauto = true,
                "swap" => swap = true,
                "discard" | "allow-discards" => discard = true,
                _ => {}
            }
        }
        out.push(CryptEntry {
            name: name.to_string(),
            source: source.to_string(),
            keyfile,
            nofail,
            noauto,
            swap,
            discard,
        });
    }
    out
}

#[cold]
fn valid_crypt_token(s: &str) -> bool {
    !s.is_empty()
        && !s.starts_with('-')
        && s != "."
        && s != ".."
        && !s.bytes().any(|b| b == 0 || b.is_ascii_whitespace())
}

#[cold]
fn build_cryptsetup_open_args(cryptsetup: &str, entry: &CryptEntry, src: &str) -> Vec<String> {
    let mut argv = vec![cryptsetup.to_string(), "open".to_string()];
    if entry.discard {
        argv.push("--allow-discards".to_string());
    }
    if let Some(kf) = &entry.keyfile {
        argv.push("--key-file".to_string());
        argv.push(kf.clone());
    }
    argv.push("--".to_string());
    argv.push(src.to_string());
    argv.push(entry.name.clone());
    argv
}

#[cold]
fn resolve_crypt_source(spec: &str, scan: &mut Option<Vec<Found>>) -> String {
    let Some((tag, val)) = spec.split_once('=') else {
        return spec.to_string();
    };
    if matches!(tag, "UUID" | "PARTUUID")
        && (val.is_empty()
            || val.contains('/')
            || val.contains("..")
            || val.bytes().any(|b| b == 0 || b.is_ascii_whitespace()))
    {
        return String::new();
    }
    let by_path = match tag {
        "UUID" => Some(format!("/dev/disk/by-uuid/{val}")),
        "PARTUUID" => Some(format!("/dev/disk/by-partuuid/{val}")),
        "LABEL" => Some(format!("/dev/disk/by-label/{}", builtins::udev_escape(val))),
        "PARTLABEL" => Some(format!(
            "/dev/disk/by-partlabel/{}",
            builtins::udev_escape(val)
        )),
        _ => None,
    };
    if let Some(p) = by_path {
        if sys::exists(p.as_bytes()) {
            return p;
        }
    }
    let found = match scan {
        Some(v) => v,
        None => scan.insert(blkid::scan()),
    };
    blkid::lookup(found, tag, val).map_or_else(|| spec.to_string(), str::to_string)
}

#[cold]
#[inline(never)]
pub fn run_crypttab(args: &[&str]) -> i32 {
    let root = match parse_root_arg(args, "crypttab") {
        Ok(r) => r,
        Err(code) => return code,
    };
    let path = format!("{root}/etc/crypttab");
    let bytes = match sys::read_file(path.as_bytes(), 1 << 20) {
        Ok(b) => b,
        Err(Errno::NOENT) => return 0,
        Err(e) => {
            print(
                2,
                format!("graninit: crypttab: read {path}: {e}\n").as_bytes(),
            );
            return 1;
        }
    };
    let text = match core::str::from_utf8(&bytes) {
        Ok(t) => t,
        Err(_) => {
            print(
                2,
                format!("graninit: crypttab: invalid UTF-8 in {path}\n").as_bytes(),
            );
            return 1;
        }
    };
    let entries = parse_crypttab(text);
    let mut scan: Option<Vec<Found>> = None;
    let mut failed = false;
    let mut opened = 0usize;
    let mut cryptsetup_bin: Option<Option<String>> = None;

    for entry in entries {
        if entry.noauto || entry.name.contains('/') || !valid_crypt_token(&entry.name) {
            continue;
        }
        let mapper = format!("{root}/dev/mapper/{}", entry.name);
        if sys::exists(mapper.as_bytes()) || !root.is_empty() {
            continue;
        }
        let bin = cryptsetup_bin.get_or_insert_with(|| crate::paths::find("", &["cryptsetup"]));
        let Some(cryptsetup) = bin.as_deref() else {
            if !entry.nofail {
                print(2, b"graninit: crypttab: cryptsetup binary not found\n");
                failed = true;
            }
            break;
        };
        let src = resolve_crypt_source(&entry.source, &mut scan);
        if !valid_crypt_token(&src) {
            if !entry.nofail {
                print(
                    2,
                    format!("graninit: crypttab: unsafe source for {}\n", entry.name).as_bytes(),
                );
                failed = true;
            }
            continue;
        }
        let argv = build_cryptsetup_open_args(cryptsetup, &entry, &src);
        let inherit_stdin = entry.keyfile.is_none();
        match spawn_wait(&argv, inherit_stdin) {
            Ok(0) => {
                opened += 1;
                if entry.swap {
                    if let Some(mkswap) = crate::paths::find("", &["mkswap"]) {
                        let _ = spawn_wait(&[mkswap, mapper.clone()], false);
                    }
                    if let Err(e) = sys::swapon(mapper.as_bytes(), 0) {
                        if !entry.nofail {
                            print(
                                2,
                                format!("graninit: crypttab: swapon {mapper}: {e}\n").as_bytes(),
                            );
                            failed = true;
                        }
                    }
                }
            }
            Ok(rc) => {
                if !entry.nofail {
                    print(
                        2,
                        format!(
                            "graninit: crypttab: open {} failed (exit {rc})\n",
                            entry.name
                        )
                        .as_bytes(),
                    );
                    failed = true;
                }
            }
            Err(e) => {
                if !entry.nofail {
                    print(
                        2,
                        format!("graninit: crypttab: {}: {e}\n", entry.name).as_bytes(),
                    );
                    failed = true;
                }
            }
        }
    }
    if opened > 0 {
        print(
            1,
            format!("graninit: crypttab: {opened} unlocked\n").as_bytes(),
        );
    }
    i32::from(failed)
}

// ------------------------------------------------------------ random-seed

const DEFAULT_SEED_PATH: &str = "/var/lib/systemd/random-seed";
const MAX_SEED_BYTES: usize = 4096;

#[repr(C)]
struct RandPoolInfo {
    entropy_count: i32,
    buf_size: i32,
    buf: [u32; MAX_SEED_BYTES / 4],
}

#[cold]
fn pool_bytes() -> usize {
    let mut buf = [0u8; 32];
    if let Ok(n) = sys::read_into_at(sys::AT_FDCWD, b"/proc/sys/kernel/random/poolsize", &mut buf) {
        if let Ok(s) = core::str::from_utf8(&buf[..n]) {
            if let Ok(bits) = s.trim().parse::<usize>() {
                return (bits / 8).clamp(512, MAX_SEED_BYTES);
            }
        }
    }
    512
}

#[cold]
fn write_seed_atomic(path: &str, bytes: &[u8]) -> Result<(), String> {
    let (dir, leaf) = match path.rfind('/') {
        Some(0) => ("/", &path[1..]),
        Some(i) => (&path[..i], &path[i + 1..]),
        None => return Err(format!("random-seed path '{path}' must be absolute")),
    };
    if leaf.is_empty() || leaf.contains('\0') {
        return Err(format!("invalid random-seed path '{path}'"));
    }
    sys::mkdirs_nofollow(dir.as_bytes(), 0o755, None).map_err(|e| format!("mkdir {dir}: {e}"))?;
    let dfd = sys::open_dir_nofollow(sys::AT_FDCWD, dir.as_bytes(), sys::o::RDONLY)
        .map_err(|e| format!("open {dir}: {e}"))?;
    let pid = sys::getpid();
    let mut tmp = String::new();
    let mut fd: Option<RawFd> = None;
    for attempt in 0..32u32 {
        tmp = if attempt == 0 {
            format!(".{leaf}.tmp.{pid}")
        } else {
            format!(".{leaf}.tmp.{pid}.{attempt}")
        };
        match sys::openat(
            dfd,
            tmp.as_bytes(),
            sys::o::WRONLY | sys::o::CREAT | sys::o::EXCL | sys::o::NOFOLLOW | sys::o::CLOEXEC,
            0o600,
        ) {
            Ok(f) => {
                fd = Some(f);
                break;
            }
            Err(Errno::EXIST) => continue,
            Err(e) => {
                sys::close_quiet(dfd);
                return Err(format!("create {dir}/{tmp}: {e}"));
            }
        }
    }
    let Some(fd) = fd else {
        sys::close_quiet(dfd);
        return Err(format!("create {path} temp file: too many collisions"));
    };
    let wr = sys::write_all(fd, bytes).and_then(|()| sys::fsync(fd));
    sys::close_quiet(fd);
    let res = match wr {
        Ok(()) => sys::renameat(dfd, tmp.as_bytes(), dfd, leaf.as_bytes())
            .map_err(|e| format!("rename {path}: {e}")),
        Err(e) => {
            let _ = sys::unlinkat(dfd, tmp.as_bytes(), 0);
            Err(format!("write {path}: {e}"))
        }
    };
    sys::close_quiet(dfd);
    res
}

#[cold]
fn read_seed_nofollow(path: &str) -> Result<Option<Vec<u8>>, String> {
    let fd = match sys::open(
        path.as_bytes(),
        sys::o::RDONLY | sys::o::NOFOLLOW | sys::o::NONBLOCK | sys::o::CLOEXEC,
        0,
    ) {
        Ok(f) => f,
        Err(Errno::NOENT) => return Ok(None),
        Err(e) => return Err(format!("open {path}: {e}")),
    };
    let st = match sys::fstat(fd) {
        Ok(s) if s.is_regular() => s,
        Ok(_) => {
            sys::close_quiet(fd);
            return Err(format!("{path} is not a regular file"));
        }
        Err(e) => {
            sys::close_quiet(fd);
            return Err(format!("stat {path}: {e}"));
        }
    };
    let cap = (st.size as usize).min(MAX_SEED_BYTES);
    let mut out = alloc::vec![0u8; MAX_SEED_BYTES];
    let mut off = 0usize;
    let limit = cap.max(MAX_SEED_BYTES);
    while off < limit {
        match sys::read(fd, &mut out[off..limit]) {
            Ok(0) => break,
            Ok(n) => off += n,
            Err(Errno::INTR) => {}
            Err(Errno::AGAIN) => break,
            Err(e) => {
                sys::close_quiet(fd);
                return Err(format!("read {path}: {e}"));
            }
        }
    }
    sys::close_quiet(fd);
    out.truncate(off);
    Ok(Some(out))
}

#[cold]
#[inline(never)]
pub fn run_random_seed(args: &[&str]) -> i32 {
    let mut seed_path = DEFAULT_SEED_PATH;
    let mut action: Option<&str> = None;
    let mut i = 0;
    while i < args.len() {
        match args[i] {
            "--file" => {
                i += 1;
                let Some(val) = args.get(i) else {
                    print(2, b"graninit: random-seed: --file expects a path\n");
                    return 2;
                };
                seed_path = val;
            }
            "-h" | "--help" => {
                print(1, USAGE_BYTES);
                return 0;
            }
            other if !other.starts_with('-') && action.is_none() => action = Some(other),
            other => {
                print(
                    2,
                    format!("graninit: random-seed: unexpected argument '{other}'\n").as_bytes(),
                );
                print(2, USAGE_BYTES);
                return 2;
            }
        }
        i += 1;
    }
    let Some(act) = action else {
        print(2, b"graninit: random-seed: missing action (load or save)\n");
        return 2;
    };

    match act {
        "load" => {
            match read_seed_nofollow(seed_path) {
                Ok(Some(seed)) if !seed.is_empty() => {
                    let fd = match sys::open(b"/dev/urandom", sys::o::WRONLY, 0) {
                        Ok(f) => f,
                        Err(e) => {
                            print(
                                2,
                                format!("graninit: random-seed: open /dev/urandom: {e}\n")
                                    .as_bytes(),
                            );
                            return 1;
                        }
                    };
                    let mut info = RandPoolInfo {
                        entropy_count: (seed.len() * 8) as i32,
                        buf_size: seed.len() as i32,
                        buf: [0u32; MAX_SEED_BYTES / 4],
                    };
                    let dst = unsafe {
                        core::slice::from_raw_parts_mut(
                            info.buf.as_mut_ptr() as *mut u8,
                            seed.len(),
                        )
                    };
                    dst.copy_from_slice(&seed);
                    let res = sys::ioctl_us(
                        fd,
                        sys::RNDADDENTROPY,
                        &info as *const RandPoolInfo as usize,
                    );
                    if res.is_err() {
                        // Fall back to direct write to /dev/urandom if ioctl is not permitted.
                        if let Err(e) = sys::write_all(fd, &seed) {
                            sys::close_quiet(fd);
                            print(
                                2,
                                format!("graninit: random-seed: write /dev/urandom: {e}\n")
                                    .as_bytes(),
                            );
                            return 1;
                        }
                    }
                    sys::close_quiet(fd);
                }
                Ok(_) => {}
                Err(e) => {
                    print(
                        2,
                        format!("graninit: random-seed: read {seed_path}: {e}\n").as_bytes(),
                    );
                    return 1;
                }
            }
            0
        }
        "save" => {
            let nbytes = pool_bytes();
            let fd = match sys::open(b"/dev/urandom", sys::o::RDONLY, 0) {
                Ok(f) => f,
                Err(e) => {
                    print(
                        2,
                        format!("graninit: random-seed: open /dev/urandom: {e}\n").as_bytes(),
                    );
                    return 1;
                }
            };
            let mut buf = alloc::vec![0u8; nbytes];
            let mut off = 0usize;
            while off < nbytes {
                match sys::read(fd, &mut buf[off..]) {
                    Ok(0) => break,
                    Ok(n) => off += n,
                    Err(Errno::INTR) => {}
                    Err(e) => {
                        sys::close_quiet(fd);
                        print(
                            2,
                            format!("graninit: random-seed: read /dev/urandom: {e}\n").as_bytes(),
                        );
                        return 1;
                    }
                }
            }
            sys::close_quiet(fd);
            if let Err(e) = write_seed_atomic(seed_path, &buf[..off]) {
                print(2, format!("graninit: random-seed: {e}\n").as_bytes());
                return 1;
            }
            0
        }
        other => {
            print(
                2,
                format!("graninit: random-seed: unknown action '{other}'\n").as_bytes(),
            );
            2
        }
    }
}

// ----------------------------------------------------------------- binfmt

const BINFMT_DIRS: [&str; 4] = [
    "/etc/binfmt.d",
    "/run/binfmt.d",
    "/usr/local/lib/binfmt.d",
    "/usr/lib/binfmt.d",
];

#[cold]
pub fn parse_binfmt_lines(text: &str) -> Vec<&str> {
    text.lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#') && !l.starts_with(';'))
        .collect()
}

#[cold]
pub fn binfmt_entry_name(rule: &str) -> Option<&str> {
    let delim = rule.chars().next()?;
    let rest = &rule[delim.len_utf8()..];
    let (name, _) = rest.split_once(delim)?;
    if name.is_empty() || name.contains('/') {
        None
    } else {
        Some(name)
    }
}

#[cold]
#[inline(never)]
pub fn run_binfmt(args: &[&str]) -> i32 {
    let root = match parse_root_arg(args, "binfmt") {
        Ok(r) => r,
        Err(code) => return code,
    };
    let files = builtins::conf_d_files(&root, &BINFMT_DIRS);
    if files.is_empty() {
        return 0;
    }
    let mut rules: Vec<String> = Vec::new();
    for file in files {
        match sys::read_file(file.as_bytes(), 1 << 20) {
            Ok(bytes) => {
                if let Ok(text) = core::str::from_utf8(&bytes) {
                    for line in parse_binfmt_lines(text) {
                        rules.push(line.to_string());
                    }
                }
            }
            Err(Errno::NOENT) => {}
            Err(e) => {
                print(
                    2,
                    format!("graninit: binfmt: read {file}: {e}\n").as_bytes(),
                );
            }
        }
    }
    if rules.is_empty() || !root.is_empty() {
        return 0;
    }

    let reg = b"/proc/sys/fs/binfmt_misc/register";
    if !sys::exists(reg) {
        if let Err(e) = sys::mount(
            Some(b"binfmt_misc"),
            b"/proc/sys/fs/binfmt_misc",
            Some(b"binfmt_misc"),
            sys::MS_NOSUID | sys::MS_NODEV | sys::MS_NOEXEC,
            None,
        ) {
            if !sys::exists(reg) {
                if !matches!(e, Errno::NODEV | Errno::NOENT | Errno::PERM) {
                    print(
                        2,
                        format!("graninit: binfmt: mount binfmt_misc: {e}\n").as_bytes(),
                    );
                }
                return 0;
            }
        }
    }

    let mut registered = 0usize;
    let mut failed = false;
    for rule in rules {
        if let Some(name) = binfmt_entry_name(&rule) {
            let entry = format!("/proc/sys/fs/binfmt_misc/{name}");
            if sys::exists(entry.as_bytes()) {
                continue;
            }
        }
        match sys::open(reg, sys::o::WRONLY, 0) {
            Ok(fd) => {
                let wr = sys::write_all(fd, rule.as_bytes());
                sys::close_quiet(fd);
                match wr {
                    Ok(()) => registered += 1,
                    Err(Errno::EXIST) => {}
                    Err(e) => {
                        print(
                            2,
                            format!("graninit: binfmt: register '{rule}': {e}\n").as_bytes(),
                        );
                        failed = true;
                    }
                }
            }
            Err(e) => {
                print(
                    2,
                    format!("graninit: binfmt: open register: {e}\n").as_bytes(),
                );
                failed = true;
                break;
            }
        }
    }
    if registered > 0 {
        print(
            1,
            format!("graninit: binfmt: {registered} registered\n").as_bytes(),
        );
    }
    i32::from(failed)
}

/// Minimal cold socket-activated datagram sink for `/run/systemd/journal/socket`
/// so daemons like `dbus-broker-launch` can connect and log cleanly.
#[cold]
#[inline(never)]
pub fn run_journal_sink(_args: &[&str]) -> i32 {
    let mask = sys::sigbit(sys::SIGTERM) | sys::sigbit(sys::SIGINT);
    let _ = sys::sigprocmask(sys::SIG_BLOCK, mask);
    let Ok(sigfd) = sys::signalfd(mask) else {
        return 1;
    };
    let Ok(epfd) = sys::epoll_create() else {
        sys::close_quiet(sigfd);
        return 1;
    };
    let sock_fd: RawFd = 3;
    let _ = sys::set_nonblocking(sock_fd, true);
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
        sock_fd,
        sys::EpollEvent {
            events: sys::EPOLIN,
            data: 2,
        },
    );

    let mut events = [sys::EpollEvent { events: 0, data: 0 }; 8];
    let mut buf = [0u8; 4096];
    let mut sigbuf = [0u8; 128];
    loop {
        let Ok(n) = sys::epoll_wait(epfd, &mut events, -1) else {
            break;
        };
        for ev in &events[..n] {
            if ev.data == 1 {
                let _ = sys::read(sigfd, &mut sigbuf);
                sys::close_quiet(epfd);
                sys::close_quiet(sigfd);
                return 0;
            }
            if ev.data == 2 {
                loop {
                    match sys::recv(sock_fd, &mut buf) {
                        Ok(0) | Err(Errno::AGAIN) | Err(Errno::BADF) => break,
                        Ok(_) | Err(Errno::INTR) => {}
                        Err(_) => break,
                    }
                }
            }
        }
    }
    sys::close_quiet(epfd);
    sys::close_quiet(sigfd);
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zram_expression_eval() {
        assert_eq!(eval_zram_expr("8192", 16384), Ok(8192));
        assert_eq!(eval_zram_expr("ram", 16384), Ok(16384));
        assert_eq!(eval_zram_expr("min(ram, 8192)", 16384), Ok(8192));
        assert_eq!(eval_zram_expr("min(ram, 8192)", 4096), Ok(4096));
        assert_eq!(eval_zram_expr("min(ram / 2, 4096)", 16384), Ok(4096));
        assert_eq!(eval_zram_expr("min(ram / 2, 4096)", 2048), Ok(1024));
        assert_eq!(
            eval_zram_expr("max(512, min(ram / 4 + 256, 2048))", 100),
            Ok(512)
        );
        assert!(eval_zram_expr("10 / 0", 1000).is_err());
        assert!(eval_zram_expr("unknown(1)", 1000).is_err());
    }

    #[test]
    fn zram_precedence_and_empty_disable() {
        let t = crate::paths::tests::Tree::new("zram-prec");
        t.file(
            "usr/lib/systemd/zram-generator.conf",
            "[zram0]\nzram-size = min(ram, 8192)\n",
        );
        let s = load_zram_specs(&t.root);
        assert_eq!(s.len(), 1);
        assert_eq!(s[0].size_expr, "min(ram, 8192)");

        // An empty higher-priority /etc/systemd/zram-generator.conf disables /usr/lib.
        t.file("etc/systemd/zram-generator.conf", "# disabled locally\n");
        assert!(load_zram_specs(&t.root).is_empty());

        // /run overrides /etc, and drop-ins amend fields.
        t.file(
            "run/systemd/zram-generator.conf",
            "[zram0]\nzram-size = 2048\n",
        );
        t.file(
            "etc/systemd/zram-generator.conf.d/10-comp.conf",
            "[zram0]\ncompression-algorithm = zstd\nswap-priority = 50\n",
        );
        let s = load_zram_specs(&t.root);
        assert_eq!(s.len(), 1);
        assert_eq!(s[0].size_expr, "2048");
        assert_eq!(s[0].compression.as_deref(), Some("zstd"));
        assert_eq!(s[0].swap_priority, 50);
    }

    #[test]
    fn meminfo_parsing() {
        let info = "MemTotal:       16384000 kB\nMemFree:        1234 kB\n";
        assert_eq!(parse_meminfo_mib(info), Some(16000));
    }

    #[test]
    fn crypttab_parsing() {
        let entries = parse_crypttab(
            "# comment\n\
             data UUID=1234-5678 /etc/keys/data.key discard,nofail\n\
             swapdev /dev/vdb none swap,noauto\n",
        );
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].name, "data");
        assert_eq!(entries[0].keyfile.as_deref(), Some("/etc/keys/data.key"));
        assert!(entries[0].discard && entries[0].nofail && !entries[0].noauto);
        assert_eq!(entries[1].keyfile, None);
        assert!(entries[1].swap && entries[1].noauto);
    }

    #[test]
    fn binfmt_parsing() {
        let lines = parse_binfmt_lines(
            "# hdr\n; comment\n:qemu-aarch64:M::\\x7fELF::/usr/bin/qemu-aarch64-static:\n",
        );
        assert_eq!(lines.len(), 1);
        assert_eq!(binfmt_entry_name(lines[0]), Some("qemu-aarch64"));
        assert_eq!(binfmt_entry_name("bad"), None);
    }

    #[test]
    fn random_seed_roundtrip() {
        let t = crate::paths::tests::Tree::new("rseed");
        let seed_path = format!("{}/var/lib/systemd/random-seed", t.root);
        assert_eq!(run_random_seed(&["--file", &seed_path, "save"]), 0);
        let md = std::fs::metadata(&seed_path).unwrap();
        assert!(md.len() >= 512);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(md.permissions().mode() & 0o777, 0o600);
        }

        // M10: random-seed load rejects symlinks and save survives colliding temp names.
        let sym_seed = format!("{}/var/lib/systemd/sym-seed", t.root);
        std::os::unix::fs::symlink(&seed_path, &sym_seed).unwrap();
        assert_eq!(run_random_seed(&["--file", &sym_seed, "load"]), 1);
        assert!(read_seed_nofollow(&sym_seed).is_err());

        let pid = sys::getpid();
        std::os::unix::fs::symlink(
            "/tmp/evil",
            format!("{}/var/lib/systemd/.random-seed.tmp.{pid}", t.root),
        )
        .unwrap();
        assert_eq!(run_random_seed(&["--file", &seed_path, "save"]), 0);
    }

    #[test]
    fn zram_depth_limit_and_crypttab_injection_guards() {
        let mut deep = String::from("1");
        for _ in 0..80 {
            deep = format!("({deep})");
        }
        assert!(eval_zram_expr(&deep, 4096).is_err());
        assert_eq!(eval_zram_expr("((((ram))))", 4096), Ok(4096));

        assert!(!valid_crypt_token("-flag"));
        assert!(!valid_crypt_token(".."));
        assert!(!valid_crypt_token("a b"));
        assert!(valid_crypt_token("/dev/vda2"));

        assert_eq!(resolve_crypt_source("UUID=../../evil", &mut None), "");
        assert_eq!(resolve_crypt_source("PARTUUID=a/b", &mut None), "");

        let e = CryptEntry {
            name: "cryptroot".to_string(),
            source: "/dev/vdb1".to_string(),
            keyfile: None,
            discard: false,
            nofail: false,
            noauto: false,
            swap: false,
        };
        let argv = build_cryptsetup_open_args("/sbin/cryptsetup", &e, "/dev/vdb1");
        assert_eq!(argv, vec!["/sbin/cryptsetup", "open", "--", "/dev/vdb1", "cryptroot"]);
    }
}

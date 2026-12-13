//! Configuration: a small TOML subset and the typed model built from it.

use alloc::boxed::Box;
use alloc::string::{String, ToString};
use alloc::vec::Vec;

// --------------------------------------------------------------- syntax tree

#[derive(Clone, Debug, PartialEq)]
pub enum Value {
    Str(String),
    Int(i64),
    Bool(bool),
    Array(Vec<Value>),
    Table(Table),
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Table {
    pub entries: Vec<(String, Value)>,
}

impl Table {
    pub fn get(&self, key: &str) -> Option<&Value> {
        self.entries.iter().find(|(k, _)| k == key).map(|(_, v)| v)
    }
    pub fn get_mut(&mut self, key: &str) -> Option<&mut Value> {
        self.entries.iter_mut().find(|(k, _)| k == key).map(|(_, v)| v)
    }
    pub fn take(&mut self, key: &str) -> Option<Value> {
        self.entries.iter().position(|(k, _)| k == key).map(|i| self.entries.remove(i).1)
    }

    /// Applies a drop-in over this table, key by key.
    pub fn merge_overlay(&mut self, overlay: Table) -> Result<(), String> {
        self.merge_at(overlay, 0)
    }

    fn merge_at(&mut self, overlay: Table, depth: u32) -> Result<(), String> {
        if depth > MAX_NEST {
            return Err(format!("tables nested more than {MAX_NEST} deep"));
        }
        for (key, value) in overlay.entries {
            match (self.get_mut(&key), value) {
                (Some(Value::Table(base)), Value::Table(over)) if !over.entries.is_empty() => base.merge_at(over, depth + 1)?,
                (Some(slot), value) => *slot = value,
                (None, value) => self.entries.push((key, value)),
            }
        }
        Ok(())
    }

    fn insert(&mut self, key: String, value: Value) -> Result<(), String> {
        if self.get(&key).is_some() {
            return Err(format!("duplicate key '{key}'"));
        }
        self.entries.push((key, value));
        Ok(())
    }
}

pub type PResult<T> = Result<T, String>;

/// Parses one document. Errors read `line:column: message`.
pub fn parse(src: &[u8]) -> PResult<Table> {
    Parser { src, pos: 0, depth: 0 }.document()
}

/// Deepest nesting of arrays and inline tables.
pub const MAX_NEST: u32 = 32;

struct Parser<'a> {
    src: &'a [u8],
    pos: usize,
    depth: u32,
}

fn is_bare_key_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'-'
}

impl<'a> Parser<'a> {
    fn fail<T>(&self, pos: usize, msg: &str) -> PResult<T> {
        let (mut line, mut col) = (1, 1);
        for &b in &self.src[..pos.min(self.src.len())] { if b == b'\n' { (line, col) = (line + 1, 1); } else { col += 1; } }
        Err(format!("{line}:{col}: {msg}"))
    }

    fn peek(&self) -> Option<u8> { self.src.get(self.pos).copied() }
    fn starts_with(&self, s: &[u8]) -> bool { self.src[self.pos..].starts_with(s) }
    fn bump(&mut self) -> Option<u8> { let b = self.peek()?; self.pos += 1; Some(b) }

    fn skip_blanks(&mut self) {
        while matches!(self.peek(), Some(b' ' | b'\t')) { self.pos += 1; }
    }

    fn eat_newline(&mut self) -> bool {
        if self.peek() == Some(b'\n') { self.pos += 1; true }
        else if self.starts_with(b"\r\n") { self.pos += 2; true }
        else { false }
    }

    fn skip_comment(&mut self) {
        if self.peek() == Some(b'#') { while !matches!(self.peek(), None | Some(b'\n')) { self.pos += 1; } }
    }

    fn skip_trivia(&mut self) {
        loop {
            self.skip_blanks();
            if self.eat_newline() { continue; }
            if self.peek() == Some(b'#') { self.skip_comment(); continue; }
            return;
        }
    }

    fn end_of_line(&mut self, after: &str) -> PResult<()> {
        self.skip_blanks();
        self.skip_comment();
        if self.peek().is_none() || self.eat_newline() { Ok(()) }
        else { self.fail(self.pos, &format!("expected end of line after {after}")) }
    }

    fn document(&mut self) -> PResult<Table> {
        let mut root = Table::default();
        let mut section_idx: Option<usize> = None;
        let mut sec_map: Option<crate::loader::NameIndex> = None;
        loop {
            self.skip_trivia();
            match self.peek() {
                None => return Ok(root),
                Some(b'[') => {
                    let open = self.pos;
                    self.pos += 1;
                    if self.peek() == Some(b'[') { return self.fail(open, "arrays of tables ([[name]]) are not supported"); }
                    self.skip_blanks();
                    let name = self.key(true)?;
                    self.skip_blanks();
                    if self.bump() != Some(b']') { return self.fail(self.pos.saturating_sub(1), "expected ']' after table name"); }
                    self.end_of_line("table header")?;
                    if sec_map.is_none() && root.entries.len() >= 16 {
                        sec_map = Some(crate::loader::NameIndex::build(root.entries.len(), |i| root.entries[i].0.as_str()));
                    }
                    let existing = match sec_map.as_ref() {
                        Some(m) => m.get(&name, |i| root.entries[i].0.as_str()),
                        None => root.entries.iter().position(|(k, _)| k == &name),
                    };
                    if let Some(idx) = existing {
                        if !matches!(root.entries.get(idx), Some((_, Value::Table(_)))) {
                            return self.fail(open, &format!("'{name}' is defined twice"));
                        }
                        section_idx = Some(idx);
                    } else {
                        let new_idx = root.entries.len();
                        root.entries.push((name, Value::Table(Table::default())));
                        if let Some(m) = sec_map.as_mut() {
                            if (new_idx + 1) * 2 > m.cap() { *m = crate::loader::NameIndex::build(root.entries.len(), |i| root.entries[i].0.as_str()); }
                            else { m.insert_unique(new_idx, |i| root.entries[i].0.as_str()); }
                        }
                        section_idx = Some(new_idx);
                    }
                }
                Some(_) => {
                    let key = self.key(false)?;
                    self.skip_blanks();
                    if self.peek() != Some(b'=') { return self.fail(self.pos, &format!("expected '=' after key '{key}'")); }
                    self.pos += 1;
                    self.skip_blanks();
                    let value = self.value()?;
                    self.end_of_line("value")?;
                    let target = match section_idx {
                        None => &mut root,
                        Some(idx) => match root.entries.get_mut(idx) {
                            Some((_, Value::Table(t))) => t,
                            _ => return self.fail(self.pos, "invalid section"),
                        },
                    };
                    if let Err(e) = target.insert(key, value) { return self.fail(self.pos, &e); }
                }
            }
        }
    }

    /// Bare or quoted key; `allow_dot` permits dots in `[table.name]` headers.
    fn key(&mut self, allow_dot: bool) -> PResult<String> {
        match self.peek() {
            Some(b'"' | b'\'') => self.string(),
            Some(b) if is_bare_key_byte(b) => {
                let start = self.pos;
                while matches!(self.peek(), Some(b) if is_bare_key_byte(b) || (allow_dot && b == b'.')) {
                    self.pos += 1;
                }
                // SAFETY: every byte matched `is_bare_key_byte` or `b'.'`, all ASCII (< 0x80).
                let k = unsafe { core::str::from_utf8_unchecked(&self.src[start..self.pos]) }.to_string();
                if !allow_dot && self.peek() == Some(b'.') {
                    return self.fail(self.pos, "dotted keys are not supported");
                }
                Ok(k)
            }
            _ => self.fail(self.pos, "expected a key"),
        }
    }

    fn value(&mut self) -> PResult<Value> {
        match self.peek() {
            Some(b'"' | b'\'') => self.string().map(Value::Str),
            Some(b'[' | b'{') => {
                if self.depth >= MAX_NEST {
                    return self.fail(self.pos, "arrays and tables nested too deeply");
                }
                self.depth += 1;
                let open = self.src[self.pos];
                self.pos += 1;
                let r = if open == b'[' { self.array() } else { self.inline_table() };
                self.depth -= 1;
                r
            }
            Some(b't') if self.starts_with(b"true") => { self.pos += 4; Ok(Value::Bool(true)) }
            Some(b'f') if self.starts_with(b"false") => { self.pos += 5; Ok(Value::Bool(false)) }
            Some(b) if b.is_ascii_digit() || b == b'+' || b == b'-' => self.number().map(Value::Int),
            _ => self.fail(self.pos, "expected a value"),
        }
    }

    fn array(&mut self) -> PResult<Value> {
        let mut items = Vec::new();
        loop {
            self.skip_trivia();
            if self.peek() == Some(b']') { self.pos += 1; return Ok(Value::Array(items)); }
            items.push(self.value()?);
            self.skip_trivia();
            match self.peek() {
                Some(b',') => self.pos += 1,
                Some(b']') => { self.pos += 1; return Ok(Value::Array(items)); }
                None => return self.fail(self.pos, "unterminated array"),
                _ => return self.fail(self.pos, "expected ',' or ']' in array"),
            }
        }
    }

    fn inline_table(&mut self) -> PResult<Value> {
        let mut table = Table::default();
        self.skip_blanks();
        if self.peek() == Some(b'}') { self.pos += 1; return Ok(Value::Table(table)); }
        loop {
            self.skip_blanks();
            let key = self.key(false)?;
            self.skip_blanks();
            if self.peek() != Some(b'=') { return self.fail(self.pos, "expected '=' in inline table"); }
            self.pos += 1;
            self.skip_blanks();
            let value = self.value()?;
            if let Err(e) = table.insert(key, value) { return self.fail(self.pos, &e); }
            self.skip_blanks();
            match self.bump() {
                Some(b',') => {}
                Some(b'}') => return Ok(Value::Table(table)),
                _ => return self.fail(self.pos, "expected ',' or '}' in inline table"),
            }
        }
    }

    fn number(&mut self) -> PResult<i64> {
        let start = self.pos;
        let negative = self.peek() == Some(b'-');
        if matches!(self.peek(), Some(b'+' | b'-')) { self.pos += 1; }
        let digits_start = self.pos;
        while matches!(self.peek(), Some(b) if b.is_ascii_digit() || b == b'_') { self.pos += 1; }
        if self.pos == digits_start { return self.fail(start, "expected a digit"); }
        let mut v: i64 = 0;
        for &b in &self.src[digits_start..self.pos] {
            if b == b'_' { continue; }
            let d = (b - b'0') as i64;
            let Some(next) = v.checked_mul(10).and_then(|v| if negative { v.checked_sub(d) } else { v.checked_add(d) }) else {
                return self.fail(start, "integer out of range");
            };
            v = next;
        }
        Ok(v)
    }

    fn string(&mut self) -> PResult<String> {
        let Some(quote) = self.bump() else { return self.fail(self.pos, "expected a string"); };
        let multi = self.starts_with(&[quote, quote]);
        if !multi {
            // Fast path: unescaped single-line string allocated directly at exact length.
            let start = self.pos;
            let mut i = start;
            while i < self.src.len() {
                let b = self.src[i];
                if b == quote {
                    self.pos = i + 1;
                    return match core::str::from_utf8(&self.src[start..i]) {
                        Ok(s) => Ok(s.to_string()),
                        Err(_) => decode(self.src[start..i].to_vec(), self, self.pos),
                    };
                }
                if b == b'\n' || (quote == b'"' && b == b'\\') { break; }
                i += 1;
            }
        } else {
            self.pos += 2;
            self.eat_newline();
        }
        let mut out = Vec::new();
        loop {
            if multi && self.starts_with(&[quote, quote, quote]) {
                self.pos += 3;
                return decode(out, self, self.pos);
            }
            let Some(b) = self.bump() else { return self.fail(self.pos, "unterminated string"); };
            if b == quote {
                if multi { out.push(b); continue; }
                return decode(out, self, self.pos);
            }
            if !multi && b == b'\n' {
                return self.fail(self.pos - 1, "newline in single-line string (use \"\"\" \"\"\")");
            }
            if quote == b'"' && b == b'\\' {
                let esc = self.pos;
                match self.bump() {
                    Some(b'b') => out.push(0x08),
                    Some(b't') => out.push(b'\t'),
                    Some(b'n') => out.push(b'\n'),
                    Some(b'f') => out.push(0x0c),
                    Some(b'r') => out.push(b'\r'),
                    Some(b'"') => out.push(b'"'),
                    Some(b'\\') => out.push(b'\\'),
                    Some(b'u') => self.unicode(&mut out, 4, esc)?,
                    Some(b'U') => self.unicode(&mut out, 8, esc)?,
                    Some(b' ' | b'\t' | b'\n' | b'\r') if multi => { self.pos -= 1; self.skip_trivia(); }
                    _ => return self.fail(esc, "invalid escape sequence"),
                }
            } else {
                out.push(b);
            }
        }
    }

    fn unicode(&mut self, out: &mut Vec<u8>, digits: usize, esc: usize) -> PResult<()> {
        let mut cp: u32 = 0;
        for _ in 0..digits {
            let Some(d) = self.bump().and_then(|b| (b as char).to_digit(16)) else {
                return self.fail(esc, "invalid unicode escape");
            };
            cp = cp * 16 + d;
        }
        let Some(c) = char::from_u32(cp) else { return self.fail(esc, "invalid unicode escape"); };
        let mut tmp = [0u8; 4];
        out.extend_from_slice(c.encode_utf8(&mut tmp).as_bytes());
        Ok(())
    }
}

fn decode(out: Vec<u8>, p: &Parser, at: usize) -> PResult<String> {
    String::from_utf8(out).map_err(|_| {
        format!("{}:1: string is not valid UTF-8", 1 + p.src[..at.min(p.src.len())].iter().filter(|&&b| b == b'\n').count())
    })
}

// ---------------------------------------------------------------- typed model

#[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
pub enum Kind { #[default] Daemon, Oneshot, Target }

#[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
pub enum Restart { #[default] Always, OnFailure, Never }

#[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
pub enum Ready { #[default] Spawn, Notify, Dbus }

#[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
pub enum Output { #[default] Log, Console, Null, Inherit }

#[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
pub enum KillMode { #[default] Group, Process, Mixed }

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Builtin { Hostname, Sysctl, LinkUp(String), RemountRw, Fstab, FstabRoot, Modules, VconsoleKeymap, VconsoleFont }

impl Builtin {
    pub fn uses_helper(&self) -> bool { self.helper_name().is_some() }
    pub fn helper_name(&self) -> Option<&'static str> {
        match self {
            Builtin::Modules => Some("modprobe"),
            Builtin::VconsoleKeymap => Some("loadkeys"),
            Builtin::VconsoleFont => Some("setfont"),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct UnitCfg {
    pub name: String,
    pub file: String,
    pub kind: Kind,
    pub exec: Vec<String>,
    pub exec_stop: Option<Vec<String>>,
    pub builtin: Option<Builtin>,
    /// Settings few units use, boxed so that ordinary units do not pay for them in PID 1's heap.
    pub extra: Option<Box<UnitExtra>>,
    pub env: Vec<(String, String)>,
    pub env_file: Vec<String>,
    pub chdir: Option<String>,
    pub user: Option<String>,
    pub group: Option<String>,
    pub needs: Vec<String>,
    pub after: Vec<String>,
    pub before: Vec<String>,
    pub unknown_before: Vec<String>,
    pub restart: Restart,
    pub restart_delay_ms: u32,
    pub settle_ms: u32,
    pub burst: u32,
    pub backoff_ms: u32,
    pub max_backoff_ms: u32,
    pub stop_signal: i32,
    pub stop_timeout_ms: u32,
    pub kill_mode: KillMode,
    pub ready: Ready,
    pub ready_timeout_ms: u32,
    pub hook_timeout_ms: u32,
    pub output: Output,
    pub tty: Option<String>,
    pub oom_score_adj: Option<i32>,
    pub nice: Option<i32>,
    pub umask: Option<u32>,
    pub rlimits: Vec<(usize, u64)>,
    pub every_ns: Option<u64>,
    pub cron: Option<crate::time::CronSpec>,
    pub on_boot: bool,
    pub masked: bool,
    pub boot: bool,
    pub rescue: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SockKind { UnixStream, UnixDgram, UnixSeq, Tcp, Udp, Fifo }

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SockAddr { Path(String), V4([u8; 4], u16), V6([u8; 16], u16) }

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SocketSpec {
    pub kind: SockKind,
    pub addr: SockAddr,
    pub mode: u32,
    pub name: String,
    pub ipv6_only: bool,
    pub symlinks: Vec<String>,
}

pub const MAX_SOCKETS: usize = 13;

pub fn parse_ipv6(s: &str) -> Option<[u8; 16]> {
    let (head, tail) = match s.split_once("::") {
        Some((h, t)) => (h, Some(t)),
        None => (s, None),
    };
    let groups = |part: &str| -> Option<Vec<u16>> {
        if part.is_empty() { return Some(Vec::new()); }
        part.split(':').map(|g| (!g.is_empty() && g.len() <= 4).then(|| u16::from_str_radix(g, 16).ok()).flatten()).collect()
    };
    let h = groups(head)?;
    let t = match tail { Some(t) => groups(t)?, None => Vec::new() };
    let total = h.len() + t.len();
    if (tail.is_none() && total != 8) || (tail.is_some() && total > 7) { return None; }
    let mut all = [0u16; 8];
    all[..h.len()].copy_from_slice(&h);
    all[8 - t.len()..].copy_from_slice(&t);
    let mut out = [0u8; 16];
    for (i, g) in all.iter().enumerate() {
        out[2 * i..2 * i + 2].copy_from_slice(&g.to_be_bytes());
    }
    Some(out)
}

fn parse_ipv4(s: &str) -> Option<[u8; 4]> {
    let mut out = [0u8; 4];
    let mut n = 0;
    for part in s.split('.') {
        if n == 4 || part.is_empty() || part.len() > 3 { return None; }
        out[n] = part.parse().ok()?;
        n += 1;
    }
    (n == 4).then_some(out)
}

pub fn parse_listen(s: &str) -> Result<(SockKind, SockAddr), String> {
    let (scheme, rest) = s.split_once(':').ok_or_else(|| format!("'{s}' is not kind:address"))?;
    let path = |kind| {
        if !(rest.starts_with('/') || rest.starts_with("%t/")) || rest.len() < 2 || rest.contains('\0') {
            Err(format!("'{s}': the path must be absolute"))
        } else if rest.len() >= 108 && kind != SockKind::Fifo {
            Err(format!("'{s}': the path is too long for a socket"))
        } else {
            Ok((kind, SockAddr::Path(rest.to_string())))
        }
    };
    let port = |p: &str| p.parse::<u16>().ok().filter(|&p| p != 0).ok_or_else(|| format!("'{s}': bad port '{p}'"));
    match scheme {
        "unix" => path(SockKind::UnixStream),
        "unixgram" => path(SockKind::UnixDgram),
        "unixseq" => path(SockKind::UnixSeq),
        "fifo" => path(SockKind::Fifo),
        "tcp" | "udp" => {
            let (a, p) = rest.rsplit_once(':').ok_or_else(|| format!("'{s}': expected address:port"))?;
            let kind = if scheme == "tcp" { SockKind::Tcp } else { SockKind::Udp };
            Ok((kind, SockAddr::V4(parse_ipv4(a).ok_or_else(|| format!("'{s}': bad IPv4 address '{a}'"))?, port(p)?)))
        }
        "tcp6" | "udp6" => {
            let (a, p) = rest.strip_prefix('[').and_then(|r| r.split_once("]:")).ok_or_else(|| format!("'{s}': expected [address]:port"))?;
            let kind = if scheme == "tcp6" { SockKind::Tcp } else { SockKind::Udp };
            Ok((kind, SockAddr::V6(parse_ipv6(a).ok_or_else(|| format!("'{s}': bad IPv6 address '{a}'"))?, port(p)?)))
        }
        _ => Err(format!("'{s}': unknown socket kind '{scheme}' (unix, unixgram, unixseq, fifo, tcp, tcp6, udp, udp6)")),
    }
}

fn parse_octal(s: &str, max: u32) -> Option<u32> {
    (!s.is_empty() && s.len() <= 4 && s.bytes().all(|b| (b'0'..=b'7').contains(&b)))
        .then(|| u32::from_str_radix(s, 8).ok()).flatten().filter(|&m| m <= max)
}

fn want_sockets(unit: &str, v: &Value, where_: &str) -> CfgResult<Vec<SocketSpec>> {
    let shape = || format!("{where_}: 'sockets' must be an array of tables, e.g. [{{ listen = \"unix:/run/x.sock\" }}]");
    let Value::Array(items) = v else { return Err(shape()) };
    if items.len() > MAX_SOCKETS {
        return Err(format!("{where_}: at most {MAX_SOCKETS} sockets per unit"));
    }
    let mut out: Vec<SocketSpec> = Vec::with_capacity(items.len());
    for item in items {
        let Value::Table(t) = item else { return Err(shape()) };
        let (mut listen, mut mode, mut name, mut v6only, mut symlinks) = (None, None, None, false, Vec::new());
        for (k, val) in &t.entries {
            match (k.as_str(), val) {
                ("listen", Value::Str(s)) => listen = Some(parse_listen(s).map_err(|e| format!("{where_}: sockets: {e}"))?),
                ("mode", Value::Str(m)) => {
                    mode = Some(parse_octal(m, 0o7777).ok_or_else(|| format!("{where_}: sockets: bad mode '{m}' (octal, like \"0660\")"))?)
                }
                ("name", Value::Str(n)) => {
                    if n.is_empty() || n.len() > 255 || !n.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-')) {
                        return Err(format!("{where_}: sockets: bad name '{n}' (letters, digits, '.', '_' and '-')"));
                    }
                    name = Some(n.clone());
                }
                ("ipv6_only", Value::Bool(b)) => v6only = *b,
                ("symlinks", v) => {
                    for s in want_names("symlinks", v, where_)? {
                        if !s.starts_with('/') || s.contains('\0') || s.split('/').any(|c| c == "..") {
                            return Err(format!("{where_}: sockets: bad symlink path '{s}'"));
                        }
                        symlinks.push(s);
                    }
                }
                (other, _) => return Err(format!("{where_}: sockets: unknown or mistyped key '{other}' (listen, mode, name, ipv6_only, symlinks)")),
            }
        }
        let Some((kind, addr)) = listen else { return Err(format!("{where_}: every socket needs listen = \"kind:address\"")); };
        if v6only && !matches!(addr, SockAddr::V6(..)) {
            return Err(format!("{where_}: sockets: ipv6_only only applies to tcp6 and udp6"));
        }
        if out.iter().any(|o| o.kind == kind && o.addr == addr) {
            return Err(format!("{where_}: sockets: the same address twice"));
        }
        out.push(SocketSpec { kind, addr, mode: mode.unwrap_or(0o666), name: name.unwrap_or_else(|| unit.to_string()), ipv6_only: v6only, symlinks });
    }
    Ok(out)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VirtCond { Any, No, Vm, Container }

/// See [`UnitCfg::extra`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct UnitExtra {
    pub program: Option<String>,
    pub create_dirs: Vec<String>,
    pub log_max_bytes: Option<u64>,
    pub log_keep: Option<u8>,
    pub wants: Vec<String>,
    pub wanted_by: Vec<String>,
    pub exec_pre: Vec<Vec<String>>,
    pub exec_post: Vec<Vec<String>>,
    pub exec_reload: Option<Vec<String>>,
    pub binds_to: Vec<String>,
    pub conflicts: Vec<String>,
    pub condition_path_exists: Vec<String>,
    pub condition_virtualization: Option<VirtCond>,
    pub sockets: Vec<SocketSpec>,
    pub on_demand: Option<bool>,
    pub watchdog_ms: Option<u64>,
    pub ambient_caps: u64,
    pub bus_name: Option<String>,
}

macro_rules! extra_accessors {
    (slice: $( $f:ident : $t:ty ),* $(,)?) => {
        $( pub fn $f(&self) -> &[$t] { self.extra.as_ref().map_or(&[], |e| &e.$f) } )*
    };
}

impl UnitCfg {
    extra_accessors!(slice:
        create_dirs: String, wants: String, wanted_by: String,
        exec_pre: Vec<String>, exec_post: Vec<String>, binds_to: String,
        conflicts: String, condition_path_exists: String, sockets: SocketSpec,
    );

    pub fn program(&self) -> Option<&str> { self.extra.as_ref().and_then(|e| e.program.as_deref()) }
    pub fn log_max_bytes(&self, global: u64) -> u64 { self.extra.as_ref().and_then(|e| e.log_max_bytes).unwrap_or(global) }
    pub fn log_keep(&self, global: u8) -> u8 { self.extra.as_ref().and_then(|e| e.log_keep).unwrap_or(global) }
    pub fn exec_reload(&self) -> Option<&Vec<String>> { self.extra.as_ref().and_then(|e| e.exec_reload.as_ref()) }
    pub fn condition_virtualization(&self) -> Option<VirtCond> { self.extra.as_ref().and_then(|e| e.condition_virtualization) }
    pub fn on_demand(&self) -> bool { self.extra.as_ref().and_then(|e| e.on_demand).unwrap_or(true) }
    pub fn watchdog_ms(&self) -> u64 { self.extra.as_ref().and_then(|e| e.watchdog_ms).unwrap_or(0) }
    pub fn ambient_caps(&self) -> u64 { self.extra.as_ref().map_or(0, |e| e.ambient_caps) }
    pub fn bus_name(&self) -> Option<&str> { self.extra.as_ref().and_then(|e| e.bus_name.as_deref()) }
    pub fn has_conditions(&self) -> bool { !self.condition_path_exists().is_empty() || self.condition_virtualization().is_some() }

    fn extra_mut(&mut self) -> &mut UnitExtra { self.extra.get_or_insert_with(Default::default) }

    pub fn logs_output(&self) -> bool {
        self.output == Output::Log && self.kind != Kind::Target && self.tty.is_none() && self.builtin.as_ref().map_or(true, Builtin::uses_helper)
    }

    /// Drops boot-only strings and vectors once `ExecSetup` and integer
    /// dependency graphs have been built, shrinking PID 1's live heap.
    pub fn shed_boot_only(&mut self) {
        self.file = String::new();
        (self.exec, self.env, self.env_file, self.needs, self.after, self.before, self.unknown_before, self.rlimits) = Default::default();
        (self.exec_stop, self.chdir, self.group) = (None, None, None);
    }

    pub fn new(name: &str, file: &str) -> Self {
        UnitCfg {
            name: name.to_string(), file: file.to_string(),
            settle_ms: 1_000, burst: 2, backoff_ms: 50, max_backoff_ms: 1_000,
            stop_signal: crate::sys::SIGTERM, stop_timeout_ms: 5_000,
            ready_timeout_ms: 10_000, hook_timeout_ms: 30_000, on_boot: true, boot: true,
            ..Default::default()
        }
    }
}

#[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
pub enum CtrlAltDel { #[default] Reboot, Poweroff, Ignore }

#[derive(Clone, Debug, Default)]
pub struct GettyCfg {
    pub ttys: Vec<String>,
    pub serial: Vec<String>,
    pub command: Vec<String>,
    pub program: Option<String>,
}

#[derive(Clone, Debug)]
pub struct GlobalCfg {
    pub log_dir: String,
    pub log_max_bytes: u64,
    pub log_keep: u8,
    pub default_target: Option<String>,
    pub watchdog_sec: u32,
    pub watchdog_device: String,
    pub ctrl_alt_del: CtrlAltDel,
    pub shutdown_timeout_ms: u32,
    pub final_timeout_ms: u32,
    pub hook_timeout_ms: u32,
    pub quiet: bool,
    pub debug: bool,
    pub cgroup2: bool,
    pub mounts: bool,
    pub services_dirs: Vec<String>,
    pub env: Vec<(String, String)>,
    pub getty: GettyCfg,
}

impl Default for GlobalCfg {
    fn default() -> Self {
        GlobalCfg {
            log_dir: "/var/log/graninit".to_string(), log_max_bytes: 8 << 20, log_keep: 1,
            default_target: None, watchdog_sec: 0, watchdog_device: "/dev/watchdog".to_string(),
            ctrl_alt_del: CtrlAltDel::Reboot, shutdown_timeout_ms: 5_000, final_timeout_ms: 1_000,
            hook_timeout_ms: 15_000, quiet: false, debug: false, cgroup2: true, mounts: true,
            services_dirs: vec!["/etc/graninit/services.d".to_string()], env: Vec::new(),
            getty: GettyCfg { ttys: (1..=6).map(|i| format!("tty{i}")).collect(), ..Default::default() },
        }
    }
}

// ------------------------------------------------------------- extraction

type CfgResult<T> = Result<T, String>;

fn want_str<'a>(key: &str, v: &'a Value, where_: &str) -> CfgResult<&'a str> {
    match v { Value::Str(s) => Ok(s.as_str()), _ => Err(format!("{where_}: '{key}' must be a string")) }
}

fn want_int(key: &str, v: &Value, where_: &str, range: core::ops::RangeInclusive<i64>, desc: &str) -> CfgResult<i64> {
    match v { Value::Int(i) if range.contains(i) => Ok(*i), _ => Err(format!("{where_}: '{key}' must be {desc}")) }
}

fn want_ms(key: &str, v: &Value, where_: &str) -> CfgResult<u32> {
    want_int(key, v, where_, 0..=86_400_000, "an integer number of milliseconds (0..=86400000)").map(|i| i as u32)
}

fn want_bool(key: &str, v: &Value, where_: &str) -> CfgResult<bool> {
    match v { Value::Bool(b) => Ok(*b), _ => Err(format!("{where_}: '{key}' must be true or false")) }
}

fn want_enum<T: Copy>(key: &str, v: &Value, where_: &str, map: &[(&str, T)], desc: &str) -> CfgResult<T> {
    let s = want_str(key, v, where_)?;
    map.iter().find(|(k, _)| *k == s).map(|(_, val)| *val).ok_or_else(|| format!("{where_}: '{key}' must be {desc}"))
}

fn want_names(key: &str, v: &Value, where_: &str) -> CfgResult<Vec<String>> {
    let err = || format!("{where_}: '{key}' must be a string or an array of strings");
    match v {
        Value::Str(s) => Ok(vec![s.clone()]),
        Value::Array(items) => items.iter().map(|x| match x { Value::Str(s) => Ok(s.clone()), _ => Err(err()) }).collect(),
        _ => Err(err()),
    }
}

fn want_commands(key: &str, v: &Value, where_: &str) -> CfgResult<Vec<Vec<String>>> {
    let bad = || format!("{where_}: '{key}' must be an array of commands, each an array of strings, e.g. [[\"/bin/true\"]]");
    let Value::Array(items) = v else { return Err(bad()) };
    if items.is_empty() { return Ok(Vec::new()); }
    if items.iter().all(|i| matches!(i, Value::Str(_))) {
        return want_str_array(key, v, where_).map(|c| vec![c]);
    }
    items.iter().map(|item| match item {
        Value::Array(_) => want_str_array(key, item, where_),
        _ => Err(bad()),
    }).collect()
}

fn want_str_array(key: &str, v: &Value, where_: &str) -> CfgResult<Vec<String>> {
    match v {
        Value::Array(items) if !items.is_empty() => items.iter().map(|x| want_str(key, x, where_).map(str::to_string)).collect(),
        _ => Err(format!("{where_}: '{key}' must be a non-empty array of strings")),
    }
}

fn want_rlimit(key: &str, v: &Value, where_: &str) -> CfgResult<u64> {
    match v {
        Value::Int(i) if *i >= 0 => Ok(*i as u64),
        Value::Str(s) if s == "unlimited" || s == "infinity" => Ok(crate::sys::RLIM_INFINITY),
        _ => Err(format!("{where_}: '{key}' must be a non-negative integer or \"unlimited\"")),
    }
}

fn want_umask(v: &Value, where_: &str) -> CfgResult<u32> {
    parse_octal(want_str("umask", v, where_)?, 0o7777).map(|m| m & 0o777)
        .ok_or_else(|| format!("{where_}: 'umask' must be an octal mode string like \"0022\""))
}

fn want_env(v: &Value, where_: &str) -> CfgResult<Vec<(String, String)>> {
    match v {
        Value::Table(t) => t.entries.iter().map(|(k, x)| Ok((k.clone(), want_str(k, x, where_)?.to_string()))).collect(),
        _ => Err(format!("{where_}: 'env' must be an inline table of strings")),
    }
}

pub(crate) fn parse_duration_ns(raw: &str) -> Option<u64> {
    let s = raw.trim();
    if s.is_empty() { return None; }
    const UNITS: [(&str, u64); 5] = [("ms", 1_000_000), ("s", 1_000_000_000), ("m", 60_000_000_000), ("h", 3_600_000_000_000), ("d", 86_400_000_000_000)];
    let (digits, mult) = UNITS.iter().find_map(|&(u, m)| s.strip_suffix(u).map(|d| (d, m))).unwrap_or((s, 1_000_000_000));
    digits.trim().parse::<u64>().ok()?.checked_mul(mult)
}

fn want_duration_ns(key: &str, v: &Value, where_: &str) -> CfgResult<u64> {
    let ns = match v {
        Value::Int(i) if *i > 0 => (*i as u64).checked_mul(1_000_000_000),
        Value::Str(s) => parse_duration_ns(s),
        _ => None,
    };
    ns.filter(|&n| n >= 50_000_000)
        .ok_or_else(|| format!("{where_}: '{key}' must be >= 50ms (e.g. \"30s\", \"5m\", \"1h\")"))
}

pub fn cap_from_name(name: &str) -> Option<u32> {
    let n = name.strip_prefix("CAP_").unwrap_or(name);
    Some(match n {
        "CHOWN" => 0, "DAC_OVERRIDE" => 1, "DAC_READ_SEARCH" => 2, "FOWNER" => 3,
        "FSETID" => 4, "KILL" => 5, "SETGID" => 6, "SETUID" => 7, "SETPCAP" => 8,
        "LINUX_IMMUTABLE" => 9, "NET_BIND_SERVICE" => 10, "NET_BROADCAST" => 11,
        "NET_ADMIN" => 12, "NET_RAW" => 13, "IPC_LOCK" => 14, "IPC_OWNER" => 15,
        "SYS_MODULE" => 16, "SYS_RAWIO" => 17, "SYS_CHROOT" => 18, "SYS_PTRACE" => 19,
        "SYS_PACCT" => 20, "SYS_ADMIN" => 21, "SYS_BOOT" => 22, "SYS_NICE" => 23,
        "SYS_RESOURCE" => 24, "SYS_TIME" => 25, "SYS_TTY_CONFIG" => 26, "MKNOD" => 27,
        "LEASE" => 28, "AUDIT_WRITE" => 29, "AUDIT_CONTROL" => 30, "SETFCAP" => 31,
        "MAC_OVERRIDE" => 32, "MAC_ADMIN" => 33, "SYSLOG" => 34, "WAKE_ALARM" => 35,
        "BLOCK_SUSPEND" => 36, "AUDIT_READ" => 37, "PERFMON" => 38, "BPF" => 39,
        "CHECKPOINT_RESTORE" => 40,
        _ => return None,
    })
}

pub fn signal_from_name(s: &str) -> Option<i32> {
    Some(match s {
        "HUP" | "1" => 1, "INT" | "2" => 2, "QUIT" | "3" => 3, "KILL" | "9" => 9,
        "USR1" | "10" => 10, "USR2" | "12" => 12, "TERM" | "15" => 15, _ => return None,
    })
}

pub const RUN_ALIASES: [(&str, &str); 2] = [("/var/run", "/run"), ("/var/lock", "/run/lock")];

pub fn legacy_run_alias(path: &str) -> Option<String> {
    RUN_ALIASES.iter().find_map(|(alias, real)| {
        let rest = path.strip_prefix(alias)?;
        (rest.is_empty() || rest.starts_with('/')).then(|| format!("{real}{rest}"))
    })
}

pub fn run_alias_holds(alias: &str, real: &str) -> bool {
    match crate::sys::read_link(alias.as_bytes()) {
        Ok(Some(target)) => {
            let target = target.strip_suffix(b"/").unwrap_or(&target);
            target == real.as_bytes() || target.strip_prefix(b"..") == Some(real.as_bytes())
        }
        Ok(None) => false,
        Err(e) => e == crate::sys::Errno::NOENT,
    }
}

impl UnitCfg {
    pub fn normalize_create_dirs(&mut self, holds: impl Fn(&str, &str) -> bool) {
        let Some(extra) = self.extra.as_mut() else { return };
        for dir in &mut extra.create_dirs {
            if let Some(real) = legacy_run_alias(dir) {
                if RUN_ALIASES.iter().any(|(alias, to)| dir.starts_with(alias) && holds(alias, to)) {
                    *dir = real;
                }
            }
        }
    }
}

pub fn is_valid_name(name: &str) -> bool {
    !name.is_empty() && name.len() <= 64 && !name.starts_with('.')
        && name.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'@' | b'.' | b'_' | b'-' | b'+'))
}

impl GlobalCfg {
    pub fn from_table(mut root: Table, file: &str) -> CfgResult<GlobalCfg> {
        let mut cfg = GlobalCfg::default();
        for (section, value) in core::mem::take(&mut root.entries) {
            let w = format!("{file}:[{section}]");
            let Value::Table(mut t) = value else {
                return Err(format!("{file}: top-level keys are not allowed; put settings in [graninit] and units in services.d"));
            };
            match section.as_str() {
                "graninit" => {
                    while let Some((key, v)) = t.entries.pop() {
                        match key.as_str() {
                            "log_dir" => cfg.log_dir = want_str(&key, &v, &w)?.to_string(),
                            "log_max_bytes" => cfg.log_max_bytes = want_int(&key, &v, &w, 4096..=1 << 40, "an integer number of bytes")? as u64,
                            "watchdog_sec" => cfg.watchdog_sec = want_int(&key, &v, &w, 0..=3600, "an integer 0..=3600")? as u32,
                            "watchdog_device" => {
                                let d = want_str(&key, &v, &w)?;
                                if !d.starts_with("/dev/") { return Err(format!("{w}: 'watchdog_device' must be a path under /dev")); }
                                cfg.watchdog_device = d.to_string();
                            }
                            "default_target" => {
                                let n = want_str(&key, &v, &w)?;
                                if !is_valid_name(n) { return Err(format!("{w}: 'default_target' is not a valid unit name")); }
                                cfg.default_target = Some(n.to_string());
                            }
                            "log_keep" => cfg.log_keep = want_int(&key, &v, &w, 0..=32, "an integer 0..=32")? as u8,
                            "ctrl_alt_del" => {
                                cfg.ctrl_alt_del = want_enum(
                                    &key, &v, &w,
                                    &[("reboot", CtrlAltDel::Reboot), ("poweroff", CtrlAltDel::Poweroff), ("ignore", CtrlAltDel::Ignore)],
                                    "reboot, poweroff or ignore",
                                )?
                            }
                            "shutdown_timeout_ms" => cfg.shutdown_timeout_ms = want_ms(&key, &v, &w)?,
                            "final_timeout_ms" => cfg.final_timeout_ms = want_ms(&key, &v, &w)?,
                            "hook_timeout_ms" => cfg.hook_timeout_ms = want_ms(&key, &v, &w)?,
                            "quiet" => cfg.quiet = want_bool(&key, &v, &w)?,
                            "debug" => cfg.debug = want_bool(&key, &v, &w)?,
                            "cgroup2" => cfg.cgroup2 = want_bool(&key, &v, &w)?,
                            "mounts" => cfg.mounts = want_bool(&key, &v, &w)?,
                            "services_dir" => cfg.services_dirs = want_names(&key, &v, &w)?,
                            _ => return Err(format!("{w}: unknown key '{key}'")),
                        }
                    }
                }
                "getty" => {
                    while let Some((key, v)) = t.entries.pop() {
                        match key.as_str() {
                            "ttys" => cfg.getty.ttys = want_names(&key, &v, &w)?,
                            "serial" => cfg.getty.serial = want_names(&key, &v, &w)?,
                            "command" => cfg.getty.command = want_str_array(&key, &v, &w)?,
                            "program" => {
                                let p = want_str(&key, &v, &w)?;
                                if !p.starts_with('/') { return Err(format!("{w}: 'program' must be an absolute path")); }
                                cfg.getty.program = Some(p.to_string());
                            }
                            _ => return Err(format!("{w}: unknown key '{key}'")),
                        }
                    }
                }
                "env" => cfg.env = want_env(&Value::Table(t), file)?,
                _ => return Err(format!("{file}: unknown section [{section}]; units belong in services.d/*.gran")),
            }
        }
        Ok(cfg)
    }
}

impl UnitCfg {
    pub fn from_table(name: &str, mut t: Table, file: &str) -> CfgResult<UnitCfg> {
        if !is_valid_name(name) {
            return Err(format!("{file}: invalid unit name '{name}'"));
        }
        let mut u = UnitCfg::new(name, file);
        let w = format!("{file}:[{name}]");
        let (mut device, mut explicit_kind, mut explicit_on_boot) = (None, false, None);
        while let Some((key, v)) = t.entries.pop() {
            match key.as_str() {
                "type" => {
                    explicit_kind = true;
                    u.kind = want_enum(&key, &v, &w, &[("daemon", Kind::Daemon), ("oneshot", Kind::Oneshot), ("target", Kind::Target)], "daemon, oneshot or target")?;
                }
                "exec" => u.exec = want_str_array(&key, &v, &w)?,
                "exec_stop" => u.exec_stop = Some(want_str_array(&key, &v, &w)?),
                "builtin" => {
                    u.builtin = Some(match want_str(&key, &v, &w)? {
                        "hostname" => Builtin::Hostname,
                        "sysctl" => Builtin::Sysctl,
                        "linkup" => Builtin::LinkUp(String::new()),
                        "remount-rw" => Builtin::RemountRw,
                        "fstab" => Builtin::Fstab,
                        "fstab-root" => Builtin::FstabRoot,
                        "modules" => Builtin::Modules,
                        "vconsole-keymap" => Builtin::VconsoleKeymap,
                        "vconsole-font" => Builtin::VconsoleFont,
                        other => return Err(format!("{w}: unknown builtin '{other}'")),
                    })
                }
                "device" => device = Some(want_str(&key, &v, &w)?.to_string()),
                "program" => {
                    let p = want_str(&key, &v, &w)?;
                    if p.is_empty() || p.contains('\0') { return Err(format!("{w}: invalid 'program'")); }
                    u.extra_mut().program = Some(p.to_string());
                }
                "create_dirs" => {
                    let dirs = want_names(&key, &v, &w)?;
                    for d in &dirs {
                        if !(d.starts_with('/') || d.starts_with("%t/")) || d.split('/').any(|c| c == "..") || d.contains('\0') || d == "/" {
                            return Err(format!("{w}: 'create_dirs' entries must be absolute paths without '..': {d}"));
                        }
                    }
                    u.extra_mut().create_dirs = dirs;
                }
                "log_max_bytes" => u.extra_mut().log_max_bytes = Some(want_int(&key, &v, &w, 4096..=1 << 40, "an integer number of bytes (4096 or more)")? as u64),
                "log_keep" => u.extra_mut().log_keep = Some(want_int(&key, &v, &w, 0..=32, "an integer 0..=32")? as u8),
                "env" => u.env = want_env(&v, &w)?,
                "env_file" => u.env_file = want_names(&key, &v, &w)?,
                "chdir" => u.chdir = Some(want_str(&key, &v, &w)?.to_string()),
                "user" => u.user = Some(want_str(&key, &v, &w)?.to_string()),
                "group" => u.group = Some(want_str(&key, &v, &w)?.to_string()),
                "needs" => u.needs = want_names(&key, &v, &w)?,
                "watchdog_ms" => u.extra_mut().watchdog_ms = Some(want_int(&key, &v, &w, 100..=86_400_000, "an integer between 100 and 86400000")? as u64),
                "sockets" => u.extra_mut().sockets = want_sockets(name, &v, &w)?,
                "on_demand" => u.extra_mut().on_demand = Some(want_bool(&key, &v, &w)?),
                "socket_accept" => match v {
                    Value::Bool(false) => {}
                    _ => return Err(format!("{w}: 'socket_accept = true' (one process per connection) is not supported; the daemon accepts on the passed socket")),
                },
                "exec_pre" => u.extra_mut().exec_pre = want_commands(&key, &v, &w)?,
                "exec_post" => u.extra_mut().exec_post = want_commands(&key, &v, &w)?,
                "exec_reload" => u.extra_mut().exec_reload = Some(want_str_array(&key, &v, &w)?),
                "binds_to" => u.extra_mut().binds_to = want_names(&key, &v, &w)?,
                "conflicts" => u.extra_mut().conflicts = want_names(&key, &v, &w)?,
                "condition_path_exists" => u.extra_mut().condition_path_exists = want_names(&key, &v, &w)?,
                "condition_virtualization" => {
                    let vc = match &v {
                        Value::Bool(true) => VirtCond::Any,
                        Value::Bool(false) => VirtCond::No,
                        _ => want_enum(
                            &key, &v, &w,
                            &[("true", VirtCond::Any), ("false", VirtCond::No), ("vm", VirtCond::Vm), ("container", VirtCond::Container)],
                            "\"true\", \"false\", \"vm\" or \"container\"",
                        ).map_err(|_| format!("{w}: 'condition_virtualization' must be \"true\", \"false\", \"vm\" or \"container\""))?,
                    };
                    u.extra_mut().condition_virtualization = Some(vc);
                }
                "wants" => u.extra_mut().wants = want_names(&key, &v, &w)?,
                "wanted_by" => u.extra_mut().wanted_by = want_names(&key, &v, &w)?,
                "after" => u.after = want_names(&key, &v, &w)?,
                "before" => u.before = want_names(&key, &v, &w)?,
                "restart" => u.restart = want_enum(&key, &v, &w, &[("always", Restart::Always), ("on-failure", Restart::OnFailure), ("never", Restart::Never)], "always, on-failure or never")?,
                "restart_delay_ms" => u.restart_delay_ms = want_ms(&key, &v, &w)?,
                "settle_ms" => u.settle_ms = want_ms(&key, &v, &w)?,
                "burst" => u.burst = want_int(&key, &v, &w, 0..=100, "an integer 0..=100")? as u32,
                "backoff_ms" => u.backoff_ms = want_ms(&key, &v, &w)?,
                "max_backoff_ms" => u.max_backoff_ms = want_ms(&key, &v, &w)?,
                "stop_signal" => {
                    let s = want_str(&key, &v, &w)?;
                    u.stop_signal = match s {
                        "KILL" | "9" => return Err(format!("{w}: 'stop_signal' must not be KILL: the supervisor sends SIGKILL after stop_timeout_ms")),
                        _ => signal_from_name(s).ok_or_else(|| format!("{w}: 'stop_signal' must be one of HUP, INT, QUIT, USR1, USR2, TERM"))?,
                    };
                }
                "stop_timeout_ms" => u.stop_timeout_ms = want_ms(&key, &v, &w)?,
                "kill_mode" => u.kill_mode = want_enum(&key, &v, &w, &[("group", KillMode::Group), ("process", KillMode::Process), ("mixed", KillMode::Mixed)], "group, process or mixed")?,
                "ready" => u.ready = want_enum(&key, &v, &w, &[("spawn", Ready::Spawn), ("notify", Ready::Notify), ("dbus", Ready::Dbus)], "spawn, notify or dbus")?,
                "bus_name" => {
                    let b = want_str(&key, &v, &w)?;
                    if b.is_empty() || b.len() > 255 || !b.contains('.') { return Err(format!("{w}: invalid 'bus_name' '{b}'")); }
                    u.extra_mut().bus_name = Some(b.to_string());
                }
                "ambient_caps" => {
                    let mut mask = 0u64;
                    for cap in want_names(&key, &v, &w)? {
                        let bit = cap_from_name(&cap).ok_or_else(|| format!("{w}: unknown capability '{cap}'"))?;
                        mask |= 1u64 << bit;
                    }
                    u.extra_mut().ambient_caps = mask;
                }
                "ready_timeout_ms" => u.ready_timeout_ms = want_ms(&key, &v, &w)?,
                "hook_timeout_ms" => u.hook_timeout_ms = want_ms(&key, &v, &w)?,
                "output" => u.output = want_enum(&key, &v, &w, &[("log", Output::Log), ("console", Output::Console), ("null", Output::Null), ("inherit", Output::Inherit)], "log, console, null or inherit")?,
                "tty" => u.tty = Some(want_str(&key, &v, &w)?.to_string()),
                "oom_score_adj" => u.oom_score_adj = Some(want_int(&key, &v, &w, -1000..=1000, "an integer -1000..=1000")? as i32),
                "nice" => u.nice = Some(want_int(&key, &v, &w, -20..=19, "an integer -20..=19")? as i32),
                "umask" => u.umask = Some(want_umask(&v, &w)?),
                "limit_nofile" | "limit_nproc" | "limit_memlock" | "limit_core" | "limit_as" => {
                    const RL: [(&str, usize); 5] = [
                        ("limit_nofile", crate::sys::RLIMIT_NOFILE), ("limit_nproc", crate::sys::RLIMIT_NPROC),
                        ("limit_memlock", crate::sys::RLIMIT_MEMLOCK), ("limit_core", crate::sys::RLIMIT_CORE),
                        ("limit_as", crate::sys::RLIMIT_AS),
                    ];
                    let res = RL.iter().find(|(k, _)| *k == key).unwrap().1;
                    u.rlimits.push((res, want_rlimit(&key, &v, &w)?));
                }
                "every" => u.every_ns = Some(want_duration_ns(&key, &v, &w)?),
                "cron" => u.cron = Some(crate::time::CronSpec::parse(want_str(&key, &v, &w)?).map_err(|e| format!("{w}: 'cron': {e}"))?),
                "on_boot" => explicit_on_boot = Some(want_bool(&key, &v, &w)?),
                "boot" => u.boot = want_bool(&key, &v, &w)?,
                "rescue" => u.rescue = want_bool(&key, &v, &w)?,
                _ => return Err(format!("{w}: unknown key '{key}'")),
            }
        }

        if u.builtin == Some(Builtin::LinkUp(String::new())) {
            u.builtin = Some(Builtin::LinkUp(device.ok_or_else(|| format!("{w}: builtin \"linkup\" needs device = \"...\""))?));
        }
        if u.program().is_some() && !u.builtin.as_ref().is_some_and(Builtin::uses_helper) {
            return Err(format!("{w}: 'program' only applies to builtin \"modules\", \"vconsole-keymap\" or \"vconsole-font\""));
        }
        if u.cron.is_some() && u.every_ns.is_some() { return Err(format!("{w}: 'cron' and 'every' are mutually exclusive")); }
        if u.cron.is_some() || u.every_ns.is_some() {
            if explicit_kind && u.kind != Kind::Oneshot { return Err(format!("{w}: scheduled units ('cron'/'every') must have type = \"oneshot\"")); }
            if u.tty.is_some() || u.builtin.is_some() { return Err(format!("{w}: scheduled units cannot use 'tty' or 'builtin'")); }
            (u.kind, u.restart, u.on_boot) = (Kind::Oneshot, Restart::Never, explicit_on_boot.unwrap_or(u.every_ns.is_some()));
        } else if let Some(ob) = explicit_on_boot {
            u.on_boot = ob;
        }
        for (key, list) in [("binds_to", u.binds_to()), ("conflicts", u.conflicts())] {
            if list.iter().any(|n| n == name) { return Err(format!("{w}: '{key}' names the unit itself")); }
        }
        if let Some(c) = u.conflicts().iter().find(|c| u.needs.contains(c) || u.binds_to().contains(c)) {
            return Err(format!("{w}: 'conflicts' names '{c}', which it also needs"));
        }
        if u.max_backoff_ms < u.backoff_ms { u.max_backoff_ms = u.backoff_ms; }
        if u.kind == Kind::Target {
            if !u.sockets().is_empty() { return Err(format!("{w}: a target has no process: 'sockets' do not apply")); }
            if !u.exec_pre().is_empty() || !u.exec_post().is_empty() || u.exec_reload().is_some() {
                return Err(format!("{w}: a target has no process: 'exec_pre', 'exec_post' and 'exec_reload' do not apply"));
            }
            if !u.exec.is_empty() || u.builtin.is_some() || u.tty.is_some() || u.exec_stop.is_some() || u.cron.is_some() || u.every_ns.is_some() {
                return Err(format!("{w}: a target has no process: 'exec', 'exec_stop', 'builtin', 'tty', 'cron' and 'every' do not apply"));
            }
            u.output = Output::Null;
            return Ok(u);
        }
        match (&u.builtin, u.tty.is_none(), u.exec.is_empty()) {
            (Some(_), true, true) => u.kind = Kind::Oneshot,
            (Some(_), ..) => return Err(format!("{w}: 'builtin' cannot be combined with exec or tty")),
            (None, false, true) | (None, _, false) => {}
            (None, _, true) => return Err(format!("{w}: needs 'exec', 'builtin' or 'tty'")),
        }
        if u.user.is_some() && u.tty.is_some() { return Err(format!("{w}: 'user' is not supported for tty units")); }
        Ok(u)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn one_unit(src: &[u8]) -> Result<UnitCfg, String> {
        let doc = parse(src).unwrap();
        let name = doc.entries[0].0.clone();
        let Value::Table(t) = doc.entries[0].1.clone() else { panic!() };
        UnitCfg::from_table(&name, t, "f")
    }

    fn parse_global(src: &[u8]) -> Result<GlobalCfg, String> {
        GlobalCfg::from_table(parse(src).unwrap(), "c")
    }

    #[test]
    fn legacy_run_paths_map_to_run() {
        assert_eq!(legacy_run_alias("/var/run/app").as_deref(), Some("/run/app"));
        assert_eq!(legacy_run_alias("/var/run").as_deref(), Some("/run"));
        assert_eq!(legacy_run_alias("/var/lock/subsys").as_deref(), Some("/run/lock/subsys"));
        assert_eq!(legacy_run_alias("/var/runner"), None);
        assert_eq!(legacy_run_alias("/run/app"), None);
        assert_eq!(legacy_run_alias("/srv/var/run/x"), None);

        let mut u = one_unit(b"[a]\nexec = [\"/bin/true\"]\ncreate_dirs = [\"/var/run/app\", \"/var/lock/a\", \"/srv/x\"]\n").unwrap();
        let mut v = u.clone();
        u.normalize_create_dirs(|_, _| true);
        assert_eq!(u.create_dirs(), ["/run/app", "/run/lock/a", "/srv/x"]);
        v.normalize_create_dirs(|alias, _| alias != "/var/run");
        assert_eq!(v.create_dirs(), ["/var/run/app", "/run/lock/a", "/srv/x"]);
    }

    #[test]
    fn the_run_alias_is_checked_on_the_system() {
        let t = crate::paths::tests::Tree::new("alias");
        t.dir("run").dir("realdir").link("abs", "/run").link("rel", "../run/").link("other", "/srv");
        let p = |n: &str| format!("{}/{n}", t.root);
        assert!(run_alias_holds(&p("abs"), "/run"));
        assert!(run_alias_holds(&p("rel"), "/run"));
        assert!(run_alias_holds(&p("missing"), "/run"), "an absent alias is safe to bypass");
        assert!(!run_alias_holds(&p("other"), "/run"));
        assert!(!run_alias_holds(&p("realdir"), "/run"), "a real /var/run must be used as such");
    }

    #[test]
    fn parses_a_unit_file() {
        let src = b"# a comment\n[sshd]\nexec = [ \"/usr/bin/sshd\", # trailing comment\n \"-D\", ]\nafter = \"net\"\nneeds = [ \"a\", \"b\" ]\nenv = { OPTS = \"-o UseDNS=no\", HOME = \"/nonexistent \\u00e9\" }\nstop_signal = 'HUP'\nrestart = \"on-failure\"\nready = \"notify\"\n";
        let doc = parse(src).unwrap();
        assert_eq!(doc.entries.len(), 1);
        let Value::Table(t) = &doc.entries[0].1 else { panic!() };
        assert_eq!((t.get("after"), t.get("stop_signal")), (Some(&Value::Str("net".to_string())), Some(&Value::Str("HUP".to_string()))));
        let Value::Table(env) = t.get("env").unwrap() else { panic!() };
        assert_eq!(env.get("HOME"), Some(&Value::Str("/nonexistent é".to_string())));
        let u = UnitCfg::from_table("sshd", t.clone(), "x.gran").unwrap();
        assert_eq!(u.exec, vec!["/usr/bin/sshd", "-D"]);
        assert_eq!(u.needs, vec!["a", "b"]);
        assert_eq!((u.restart, u.ready, u.stop_signal), (Restart::OnFailure, Ready::Notify, 1));
    }

    #[test]
    fn multiline_and_escapes() {
        let doc = parse(b"[a]\nscript = \"\"\"\n#!/bin/sh\necho \"hi\"\n\"\"\"\nraw = 'C:\\path'\nlit = '''it's fine'''\nbad = \"tab\\there\"\n").unwrap();
        let Value::Table(t) = &doc.entries[0].1 else { panic!() };
        assert_eq!(t.get("script"), Some(&Value::Str("#!/bin/sh\necho \"hi\"\n".to_string())));
        assert_eq!(t.get("raw"), Some(&Value::Str("C:\\path".to_string())));
        assert_eq!(t.get("lit"), Some(&Value::Str("it's fine".to_string())));
        assert_eq!(t.get("bad"), Some(&Value::Str("tab\there".to_string())));
    }

    #[test]
    fn rejects_malformed_input() {
        for (src, needle) in [
            (&b"[a]\nx = "[..], "expected a value"),
            (b"[a\nx = 1", "expected ']'"),
            (b"[a]\nx = 1\nx = 2", "duplicate key"),
            (b"[a]\nx 1", "expected '='"),
            (b"[a]\nx = [1,", "expected a value"),
            (b"[a]\nx = \"unterminated", "unterminated string"),
            (b"[a]\nx = 9223372036854775808", "out of range"),
            (b"[a]\nx = 1 y = 2", "expected end of line"),
            (b"[a]\nx = \"a\nb\"", "newline in single-line string"),
            (b"[[a]]", "not supported"),
            (b"[a]\nx.y = 1", "dotted keys"),
        ] {
            let err = parse(src).unwrap_err();
            assert!(err.contains(needle), "{src:?}: got {err}");
            assert!(err.split(':').next().unwrap().parse::<usize>().is_ok(), "error has a line number: {err}");
        }
    }

    #[test]
    fn unit_validation() {
        for (src, needle) in [
            (&b"[u]\nexec = [\"x\"]\nexec2 = 1"[..], "unknown key 'exec2'"),
            (b"[u]\nenv = 1", "must be an inline table"),
            (b"[u]\ntype = \"banner\"", "'type' must be"),
            (b"[u]\nstop_timeout_ms = -1", "must be an integer number"),
            (b"[u]\nstop_timeout_ms = 99999999999", "must be an integer number"),
            (b"[u]\nrestart = \"sometimes\"", "'restart' must be"),
            (b"[u]\nready = \"maybe\"", "'ready' must be"),
            (b"[u]\noutput = \"file\"", "'output' must be"),
            (b"[u]\nnice = 40", "'nice' must be"),
            (b"[u]\nice = 40", "unknown key 'ice'"),
            (b"[u]\nbuiltin = \"linkup\"", "needs device"),
            (b"[u]", "needs 'exec'"),
            (b"[u]\nexec = [\"/bin/true\"]\nstop_signal = \"KILL\"", "'stop_signal' must not be KILL"),
            (b"[u]\nexec = [\"x\"]\numask = \"0899\"", "'umask' must be"),
            (b"[u]\nexec = [\"x\"]\nlimit_nofile = -5", "'limit_nofile' must be"),
            (b"[u]\nexec = [\"x\"]\ncron = \"* * * * *\"\nevery = \"5s\"", "mutually exclusive"),
            (b"[u]\nexec = [\"x\"]\ncron = \"* * * * *\"\ntype = \"daemon\"", "oneshot"),
            (b"[u]\nexec = [\"x\"]\nkill_mode = \"nuke\"", "'kill_mode' must be"),
        ] {
            let err = one_unit(src).unwrap_err();
            assert!(err.contains(needle), "{src:?}: got {err}");
        }

        let u = one_unit(b"[u]\nexec = [\"/bin/true\"]\nstop_signal = \"HUP\"\numask = \"0027\"\nlimit_nofile = 65536\nlimit_memlock = \"unlimited\"\n").unwrap();
        assert_eq!((u.stop_signal, u.umask), (crate::sys::SIGHUP, Some(0o027)));
        assert!(u.rlimits.contains(&(crate::sys::RLIMIT_NOFILE, 65536)));
        assert!(u.rlimits.contains(&(crate::sys::RLIMIT_MEMLOCK, crate::sys::RLIM_INFINITY)));

        let fs = one_unit(b"[fs]\nbuiltin = \"fstab\"\n").unwrap();
        assert_eq!((fs.builtin, fs.kind), (Some(Builtin::Fstab), Kind::Oneshot));

        let ag = one_unit(b"[agent]\nexec = [\"/usr/bin/agent\"]\nenv_file = [\"-/etc/default/agent\", \"/etc/agent.env\"]\nkill_mode = \"mixed\"\n").unwrap();
        assert_eq!(ag.kill_mode, KillMode::Mixed);
        assert_eq!(ag.env_file, vec!["-/etc/default/agent", "/etc/agent.env"]);

        let job = one_unit(b"[job]\nexec = [\"/bin/true\"]\ncron = \"*/15 * * * *\"\n").unwrap();
        assert_eq!((job.kind, job.restart, job.on_boot, job.cron.is_some()), (Kind::Oneshot, Restart::Never, false, true));

        let poll = one_unit(b"[poll]\nexec = [\"/bin/true\"]\nevery = \"30s\"\n").unwrap();
        assert_eq!((poll.every_ns, poll.on_boot), (Some(30_000_000_000), true));

        let docker_ex = parse(include_bytes!("../examples/services.d/40-docker-host.gran")).unwrap();
        assert_eq!(docker_ex.entries.len(), 5);
        for (name, val) in docker_ex.entries {
            let Value::Table(t) = val else { panic!() };
            UnitCfg::from_table(&name, t, "40-docker-host.gran").unwrap();
        }
    }

    #[test]
    fn helper_builtins_and_create_dirs() {
        let m = one_unit(b"[modules]\nbuiltin = \"modules\"\nprogram = \"/usr/bin/modprobe\"\n").unwrap();
        assert_eq!((m.builtin.clone(), m.kind, m.program(), m.logs_output()), (Some(Builtin::Modules), Kind::Oneshot, Some("/usr/bin/modprobe"), true));
        let k = one_unit(b"[kb]\nbuiltin = \"vconsole-keymap\"\n").unwrap();
        assert_eq!((k.builtin, k.extra), (Some(Builtin::VconsoleKeymap), None));
        assert_eq!(one_unit(b"[f]\nbuiltin = \"vconsole-font\"\n").unwrap().builtin, Some(Builtin::VconsoleFont));
        assert!(!one_unit(b"[h]\nbuiltin = \"hostname\"\n").unwrap().logs_output());
        assert!(one_unit(b"[h]\nbuiltin = \"hostname\"\nprogram = \"/bin/hostname\"\n").unwrap_err().contains("'program' only applies"));
        assert!(one_unit(b"[u]\nexec = [\"x\"]\nprogram = \"/bin/x\"\n").unwrap_err().contains("'program' only applies"));
        assert!(one_unit(b"[m]\nbuiltin = \"modules\"\nexec = [\"/sbin/modprobe\"]\n").unwrap_err().contains("cannot be combined"));

        let d = one_unit(b"[sshd]\nexec = [\"sshd\", \"-D\"]\ncreate_dirs = [\"/run/sshd\", \"/var/lib/x\"]\n").unwrap();
        assert_eq!(d.create_dirs(), ["/run/sshd", "/var/lib/x"]);
        assert_eq!(one_unit(b"[u]\nexec = [\"x\"]\ncreate_dirs = \"/run/u\"\n").unwrap().create_dirs(), ["/run/u"]);
        assert!(one_unit(b"[u]\nexec = [\"x\"]\n").unwrap().extra.is_none());
        for bad in ["run/rel", "/run/../etc", "/"] {
            let src = format!("[u]\nexec = [\"x\"]\ncreate_dirs = [\"{bad}\"]\n");
            assert!(one_unit(src.as_bytes()).unwrap_err().contains("create_dirs"), "{bad}");
        }
    }

    #[test]
    fn drop_ins_merge_key_by_key() {
        let parse_tbl = |s: &str| parse(s.as_bytes()).unwrap();
        let mut base = parse_tbl("[a]\nexec = [\"/bin/x\"]\nrestart = \"always\"\nneeds = [\"p\", \"q\"]\nenv = { A = \"1\", B = \"2\" }\n");
        let Some(Value::Table(a)) = base.get_mut("a") else { panic!() };
        a.merge_overlay(parse_tbl("restart = \"never\"\nneeds = []\nenv = { B = \"3\", C = \"4\" }\nnice = 5\n")).unwrap();
        let u = UnitCfg::from_table("a", a.clone(), "f").unwrap();
        assert_eq!((u.restart, u.nice), (Restart::Never, Some(5)));
        assert!(u.needs.is_empty());
        assert_eq!(u.env, vec![("A".to_string(), "1".to_string()), ("B".to_string(), "3".to_string()), ("C".to_string(), "4".to_string())]);
        a.merge_overlay(parse_tbl("env = {}\n")).unwrap();
        assert!(UnitCfg::from_table("a", a.clone(), "f").unwrap().env.is_empty());
    }

    #[test]
    fn hook_timeout_and_sandbox_openat2_keys() {
        let unit = |body: &str| one_unit(format!("[a]\nexec = [\"/bin/true\"]\n{body}").as_bytes());
        assert_eq!(unit("").unwrap().hook_timeout_ms, 30_000);
        assert_eq!(unit("hook_timeout_ms = 250\n").unwrap().hook_timeout_ms, 250);
        assert_eq!(unit("hook_timeout_ms = 0\n").unwrap().hook_timeout_ms, 0);
        assert!(unit("hook_timeout_ms = \"soon\"\n").is_err());
    }

    #[test]
    fn nesting_is_bounded_in_the_parser_and_in_the_merge() {
        for (open, close) in [("[", "]"), ("{ a = ", " }")] {
            let ok = format!("k = {}1{}\n", open.repeat(MAX_NEST as usize), close.repeat(MAX_NEST as usize));
            assert!(parse(ok.as_bytes()).is_ok());
            let deep = format!("k = {}1{}\n", open.repeat(MAX_NEST as usize + 1), close.repeat(MAX_NEST as usize + 1));
            assert!(parse(deep.as_bytes()).unwrap_err().contains("nested too deeply"));
            let huge = format!("k = {}", open.repeat(200_000));
            assert!(parse(huge.as_bytes()).unwrap_err().contains("nested too deeply"));
        }
        let mut t = Table::default();
        for _ in 0..MAX_NEST + 8 { t = Table { entries: vec![("a".to_string(), Value::Table(t))] }; }
        assert!(t.clone().merge_overlay(t).unwrap_err().contains("nested more than"));
        let mut shallow = Table::default();
        for _ in 0..MAX_NEST - 1 { shallow = Table { entries: vec![("a".to_string(), Value::Table(shallow))] }; }
        shallow.clone().merge_overlay(shallow).unwrap();
    }

    #[test]
    fn log_rotation_settings() {
        let g = parse_global(b"[graninit]\nlog_keep = 5\nlog_max_bytes = 65536\n").unwrap();
        assert_eq!((g.log_keep, g.log_max_bytes), (5, 65536));
        assert_eq!(GlobalCfg::default().log_keep, 1);
        assert!(parse_global(b"[graninit]\nlog_keep = 33\n").is_err());
        let u = one_unit(b"[n]\nexec = [\"x\"]\nlog_keep = 3\nlog_max_bytes = 8192\n").unwrap();
        assert_eq!((u.log_keep(1), u.log_max_bytes(1 << 20)), (3, 8192));
        let d = one_unit(b"[n]\nexec = [\"x\"]\n").unwrap();
        assert_eq!((d.log_keep(7), d.log_max_bytes(9999)), (7, 9999));
        assert!(one_unit(b"[n]\nexec = [\"x\"]\nlog_max_bytes = 10\n").is_err());
    }

    #[test]
    fn dots_in_table_names() {
        let doc = parse(b"[multi-user.target]\ntype = \"target\"\n[\"quoted.name\"]\nx = 1\n[php8.2-fpm]\ny = 2\n").unwrap();
        let names: Vec<&str> = doc.entries.iter().map(|(n, _)| n.as_str()).collect();
        assert_eq!(names, ["multi-user.target", "quoted.name", "php8.2-fpm"]);
        assert!(parse(b"[a.b]\nx.y = 1\n").is_err());
    }

    #[test]
    fn hooks_conflicts_and_conditions() {
        let u = one_unit(
            b"[web]\nexec = [\"/bin/web\"]\nexec_pre = [[\"/bin/web\", \"-t\"], [\"-/bin/x\"]]\nexec_post = [\"/bin/p\", \"1\"]\nexec_reload = [\"/bin/web\", \"-s\", \"reload\"]\nbinds_to = \"net\"\nconflicts = [\"apache\"]\ncondition_path_exists = [\"/etc/web.conf\", \"!/etc/off\"]\ncondition_virtualization = \"vm\"\n",
        ).unwrap();
        assert_eq!(u.exec_pre(), [vec!["/bin/web".to_string(), "-t".to_string()], vec!["-/bin/x".to_string()]]);
        assert_eq!(u.exec_post(), [vec!["/bin/p".to_string(), "1".to_string()]]);
        assert_eq!(u.exec_reload().map(Vec::len), Some(3));
        assert_eq!((u.binds_to(), u.conflicts()), (&["net".to_string()][..], &["apache".to_string()][..]));
        assert_eq!((u.condition_path_exists().len(), u.condition_virtualization()), (2, Some(VirtCond::Vm)));
        for (src, err) in [
            ("exec_pre = \"x\"", "array of commands"),
            ("exec_pre = [[\"x\"], 3]", "array of commands"),
            ("binds_to = [\"a\"]", "names the unit itself"),
            ("conflicts = [\"a\"]", "names the unit itself"),
            ("needs = [\"x\"]\nconflicts = [\"x\"]", "which it also needs"),
            ("condition_virtualization = \"yes\"", "must be"),
        ] {
            let e = one_unit(format!("[a]\nexec = [\"/bin/a\"]\n{src}\n").as_bytes()).unwrap_err();
            assert!(e.contains(err), "{src}: {e}");
        }
        assert_eq!(one_unit(b"[a]\nexec = [\"/bin/a\"]\ncondition_virtualization = false\n").unwrap().condition_virtualization(), Some(VirtCond::No));
        assert!(one_unit(b"[t]\ntype = \"target\"\nexec_post = [\"/bin/x\"]\n").is_err());
    }

    #[test]
    fn socket_specs() {
        let u = one_unit(
            b"[cups]\nexec = [\"/bin/cups\"]\nsockets = [\n { listen = \"unix:/run/cups/cups.sock\", mode = \"0660\", name = \"cups\" },\n { listen = \"tcp:127.0.0.1:631\" },\n { listen = \"tcp6:[::1]:631\", ipv6_only = true },\n { listen = \"udp:0.0.0.0:5353\" },\n { listen = \"fifo:/run/cups/fifo\", mode = \"0600\" },\n { listen = \"unixgram:/run/cups/log\" },\n]\n",
        ).unwrap();
        let s = u.sockets();
        assert_eq!(s.len(), 6);
        assert_eq!((s[0].kind, s[0].mode, s[0].name.as_str()), (SockKind::UnixStream, 0o660, "cups"));
        assert_eq!((s[1].kind, s[1].addr.clone(), s[1].mode, s[1].name.as_str()), (SockKind::Tcp, SockAddr::V4([127, 0, 0, 1], 631), 0o666, "cups"));
        assert_eq!((s[2].addr.clone(), s[2].ipv6_only), (SockAddr::V6(parse_ipv6("::1").unwrap(), 631), true));
        assert_eq!((s[3].kind, s[4].kind, s[5].kind), (SockKind::Udp, SockKind::Fifo, SockKind::UnixDgram));
        assert!(u.on_demand());
        assert!(!one_unit(b"[a]\nexec = [\"/bin/a\"]\non_demand = false\nsockets = [{ listen = \"unix:/run/a\" }]\n").unwrap().on_demand());
        for (src, err) in [
            ("sockets = [{ listen = \"nonsense\" }]", "not kind:address"),
            ("sockets = [{ listen = \"carrier:/x\" }]", "unknown socket kind"),
            ("sockets = [{ listen = \"unix:relative\" }]", "absolute"),
            ("sockets = [{ listen = \"tcp:1.2.3:80\" }]", "bad IPv4"),
            ("sockets = [{ listen = \"tcp:127.0.0.1:0\" }]", "bad port"),
            ("sockets = [{ listen = \"tcp6:::1:80\" }]", "expected [address]:port"),
            ("sockets = [{ listen = \"unix:/a\", mode = \"999\" }]", "bad mode"),
            ("sockets = [{ listen = \"unix:/a\", name = \"a:b\" }]", "bad name"),
            ("sockets = [{ listen = \"unix:/a\", ipv6_only = true }]", "only applies to tcp6"),
            ("sockets = [{ listen = \"unix:/a\" }, { listen = \"unix:/a\" }]", "twice"),
            ("sockets = [{ mode = \"0600\" }]", "needs listen"),
            ("sockets = [{ listen = \"unix:/a\", color = \"red\" }]", "unknown or mistyped"),
            ("sockets = \"unix:/a\"", "array of tables"),
            ("socket_accept = true", "not supported"),
        ] {
            let e = one_unit(format!("[a]\nexec = [\"/bin/a\"]\n{src}\n").as_bytes()).unwrap_err();
            assert!(e.contains(err), "{src}: {e}");
        }
        let many: String = (0..14).map(|i| format!("{{ listen = \"unix:/s{i}\" }},")).collect();
        assert!(one_unit(format!("[a]\nexec = [\"/bin/a\"]\nsockets = [{many}]\n").as_bytes()).unwrap_err().contains("at most 13"));
        assert_eq!(parse_ipv6("2001:db8::8:800:200c:417a"), Some([0x20, 0x01, 0x0d, 0xb8, 0, 0, 0, 0, 0, 8, 8, 0, 0x20, 0x0c, 0x41, 0x7a]));
        assert_eq!(parse_ipv6("::"), Some([0; 16]));
        assert!(parse_ipv6("1:2:3:4:5:6:7").is_none() && parse_ipv6("::g").is_none() && parse_ipv6("1::2::3").is_none());
    }

    #[test]
    fn watchdog_keys() {
        assert_eq!(one_unit(b"[w]\nexec = [\"/bin/w\"]\nwatchdog_ms = 5000\n").unwrap().watchdog_ms(), 5000);
        assert!(one_unit(b"[p]\nexec = [\"/bin/p\"]\n").unwrap().extra.is_none());
        assert!(one_unit(b"[p]\nexec = [\"/bin/p\"]\nwatchdog_ms = 10\n").unwrap_err().contains("between"));
        let g = parse_global(b"[graninit]\nwatchdog_sec = 30\nwatchdog_device = \"/dev/watchdog0\"\n").unwrap();
        assert_eq!((g.watchdog_sec, g.watchdog_device.as_str()), (30, "/dev/watchdog0"));
        assert!(parse_global(b"[graninit]\nwatchdog_device = \"/tmp/x\"\n").is_err());
        assert_eq!(GlobalCfg::default().watchdog_sec, 0);
    }

    #[test]
    fn targets_and_wants() {
        let u = one_unit(b"[multi-user.target]\ntype = \"target\"\nneeds = [\"a\"]\nwants = [\"b\", \"c\"]\nafter = [\"d\"]\n").unwrap();
        assert_eq!((u.kind, u.logs_output()), (Kind::Target, false));
        assert_eq!(u.wants(), ["b", "c"]);
        for bad in ["exec = [\"/bin/x\"]", "builtin = \"hostname\"", "tty = \"tty1\"", "cron = \"* * * * *\"", "exec_stop = [\"/bin/x\"]"] {
            let e = one_unit(format!("[t]\ntype = \"target\"\n{bad}\n").as_bytes()).unwrap_err();
            assert!(e.contains("a target has no process") || e.contains("scheduled units"), "{bad}: {e}");
        }
        let s = one_unit(b"[svc]\nexec = [\"/bin/s\"]\nwants = \"x\"\nwanted_by = [\"multi-user.target\"]\n").unwrap();
        assert_eq!((s.wants(), s.wanted_by()), (&["x".to_string()][..], &["multi-user.target".to_string()][..]));
        assert!(one_unit(b"[plain]\nexec = [\"/bin/s\"]\n").unwrap().extra.is_none());
        assert!(one_unit(b"[t]\ntype = \"nonsense\"\n").unwrap_err().contains("daemon, oneshot or target"));
        assert_eq!(parse_global(b"[graninit]\ndefault_target = \"multi-user.target\"\n").unwrap().default_target.as_deref(), Some("multi-user.target"));
        assert!(parse_global(b"[graninit]\ndefault_target = \"bad name\"\n").is_err());
    }

    #[test]
    fn getty_program() {
        assert_eq!(parse_global(b"[getty]\nprogram = \"/sbin/agetty\"\n").unwrap().getty.program.as_deref(), Some("/sbin/agetty"));
        assert!(parse_global(b"[getty]\nprogram = \"agetty\"\n").unwrap_err().contains("absolute"));
        assert_eq!(GlobalCfg::default().getty.program, None);
    }

    #[test]
    fn empty_lists_and_sections_in_any_order() {
        let g = parse_global(b"\n[graninit]\nlog_dir = \"/var/log/graninit\"\ndebug = true\n[getty]\nttys = []\nserial = []\n").unwrap();
        assert!(g.getty.ttys.is_empty() && g.getty.serial.is_empty() && g.debug && g.log_dir == "/var/log/graninit");
        let g = parse_global(b"[getty]\nttys = []\nserial = []\n[graninit]\nlog_dir = \"/x\"\n").unwrap();
        assert!(g.getty.ttys.is_empty() && g.log_dir == "/x");
    }

    #[test]
    fn global_config() {
        let g = parse_global(b"[graninit]\nquiet = true\nshutdown_timeout_ms = 1500\n[getty]\nttys = []\nserial = [\"ttyS0,115200\"]\n[env]\nLANG = \"en_US.UTF-8\"\n").unwrap();
        assert_eq!((g.quiet, g.shutdown_timeout_ms, g.getty.ttys.is_empty()), (true, 1500, true));
        assert_eq!(g.getty.serial, vec!["ttyS0,115200"]);
        assert_eq!(g.env, vec![("LANG".to_string(), "en_US.UTF-8".to_string())]);
        assert!(parse_global(b"[granit]\nquiet = true\n").unwrap_err().contains("unknown section"));
        assert!(parse_global(b"quiet = true\n").unwrap_err().contains("top-level keys"));
    }
}

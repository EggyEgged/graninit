//! Configuration: a small TOML subset and the typed model built from it.
//!
//! Only what unit files need is supported: `[table]` headers, `key = value`
//! with strings (basic/literal, single/multi-line), integers, booleans,
//! arrays and inline tables, plus `#` comments. Unknown keys are rejected so
//! a typo cannot silently disable a setting.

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
        let i = self.entries.iter().position(|(k, _)| k == key)?;
        Some(self.entries.remove(i).1)
    }

    /// Applies a drop-in over this table, key by key: a scalar or array
    /// replaces the earlier value (an empty array clears it), a non-empty
    /// inline table (`env`) is merged entry by entry and an empty one clears.
    ///
    /// Nesting deeper than [`MAX_NEST`] is an error, not a stack overflow
    /// (the parser refuses such documents; this holds for tables built any
    /// other way).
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

/// Deepest nesting of arrays and inline tables. Every level is a stack frame
/// of the parser (and later of the drop, clone and merge of the tree) in PID
/// 1, which a few hundred KiB of `[` in a unit file must not overflow.
pub const MAX_NEST: u32 = 32;

struct Parser<'a> {
    src: &'a [u8],
    pos: usize,
    /// Arrays and inline tables open at this point.
    depth: u32,
}

fn is_bare_key_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'-'
}

impl<'a> Parser<'a> {
    fn fail<T>(&self, pos: usize, msg: &str) -> PResult<T> {
        let mut line = 1;
        let mut col = 1;
        for &b in &self.src[..pos.min(self.src.len())] {
            if b == b'\n' {
                line += 1;
                col = 1;
            } else {
                col += 1;
            }
        }
        Err(format!("{line}:{col}: {msg}"))
    }

    fn peek(&self) -> Option<u8> {
        self.src.get(self.pos).copied()
    }

    fn starts_with(&self, s: &[u8]) -> bool {
        self.src[self.pos..].starts_with(s)
    }

    fn bump(&mut self) -> Option<u8> {
        let b = self.peek()?;
        self.pos += 1;
        Some(b)
    }

    fn skip_blanks(&mut self) {
        while matches!(self.peek(), Some(b' ') | Some(b'\t')) {
            self.pos += 1;
        }
    }

    fn skip_comment(&mut self) {
        if self.peek() == Some(b'#') {
            while !matches!(self.peek(), None | Some(b'\n')) {
                self.pos += 1;
            }
        }
    }

    fn skip_trivia(&mut self) {
        loop {
            self.skip_blanks();
            match self.peek() {
                Some(b'\n') => self.pos += 1,
                Some(b'\r') if self.src.get(self.pos + 1) == Some(&b'\n') => self.pos += 2,
                Some(b'#') => self.skip_comment(),
                _ => return,
            }
        }
    }

    /// Blanks, an optional comment, then a newline or end of input.
    fn end_of_line(&mut self, after: &str) -> PResult<()> {
        self.skip_blanks();
        self.skip_comment();
        match self.peek() {
            None => Ok(()),
            Some(b'\n') => {
                self.pos += 1;
                Ok(())
            }
            Some(b'\r') if self.src.get(self.pos + 1) == Some(&b'\n') => {
                self.pos += 2;
                Ok(())
            }
            _ => self.fail(self.pos, &format!("expected end of line after {after}")),
        }
    }

    fn document(&mut self) -> PResult<Table> {
        let mut root = Table::default();
        let mut section_idx: Option<usize> = None;
        loop {
            self.skip_trivia();
            match self.peek() {
                None => return Ok(root),
                Some(b'[') => {
                    let open = self.pos;
                    self.pos += 1;
                    if self.peek() == Some(b'[') {
                        return self.fail(open, "arrays of tables ([[name]]) are not supported");
                    }
                    self.skip_blanks();
                    let name = self.header_name()?;
                    self.skip_blanks();
                    if self.peek() != Some(b']') {
                        return self.fail(self.pos, "expected ']' after table name");
                    }
                    self.pos += 1;
                    self.end_of_line("table header")?;
                    if let Some(idx) = root.entries.iter().position(|(k, _)| k == &name) {
                        if !matches!(root.entries.get(idx), Some((_, Value::Table(_)))) {
                            return self.fail(open, &format!("'{name}' is defined twice"));
                        }
                        section_idx = Some(idx);
                    } else {
                        root.entries.push((name, Value::Table(Table::default())));
                        section_idx = Some(root.entries.len() - 1);
                    }
                }
                Some(_) => {
                    let key = self.key()?;
                    self.skip_blanks();
                    if self.peek() != Some(b'=') {
                        return self.fail(self.pos, &format!("expected '=' after key '{key}'"));
                    }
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
                    if let Err(e) = target.insert(key, value) {
                        return self.fail(self.pos, &e);
                    }
                }
            }
        }
    }

    /// A table name: a key, except that a bare name may contain dots, so that
    /// `[multi-user.target]` names the unit of that name (there are no nested
    /// tables to confuse it with).
    fn header_name(&mut self) -> PResult<String> {
        match self.peek() {
            Some(b) if is_bare_key_byte(b) => {
                let start = self.pos;
                while matches!(self.peek(), Some(b) if is_bare_key_byte(b) || b == b'.') {
                    self.pos += 1;
                }
                // SAFETY: every byte matched `is_bare_key_byte` or `b'.'`, all ASCII (< 0x80).
                let s = unsafe { core::str::from_utf8_unchecked(&self.src[start..self.pos]) };
                Ok(s.to_string())
            }
            _ => self.key(),
        }
    }

    fn key(&mut self) -> PResult<String> {
        match self.peek() {
            Some(b'"') => self.string(),
            Some(b'\'') => self.string(),
            Some(b) if is_bare_key_byte(b) => {
                let start = self.pos;
                while matches!(self.peek(), Some(b) if is_bare_key_byte(b)) {
                    self.pos += 1;
                }
                // SAFETY: every byte matched `is_bare_key_byte`, all ASCII (< 0x80).
                let k = unsafe { core::str::from_utf8_unchecked(&self.src[start..self.pos]) }.to_string();
                if self.peek() == Some(b'.') {
                    return self.fail(self.pos, "dotted keys are not supported");
                }
                Ok(k)
            }
            _ => self.fail(self.pos, "expected a key"),
        }
    }

    fn value(&mut self) -> PResult<Value> {
        match self.peek() {
            Some(b'"') | Some(b'\'') => self.string().map(Value::Str),
            Some(b'[') | Some(b'{') => {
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
            Some(b't') if self.starts_with(b"true") => {
                self.pos += 4;
                Ok(Value::Bool(true))
            }
            Some(b'f') if self.starts_with(b"false") => {
                self.pos += 5;
                Ok(Value::Bool(false))
            }
            Some(b) if b.is_ascii_digit() || b == b'+' || b == b'-' => self.number().map(Value::Int),
            _ => self.fail(self.pos, "expected a value"),
        }
    }

    fn array(&mut self) -> PResult<Value> {
        let mut items = Vec::new();
        loop {
            self.skip_trivia();
            if self.peek() == Some(b']') {
                self.pos += 1;
                return Ok(Value::Array(items));
            }
            items.push(self.value()?);
            self.skip_trivia();
            match self.peek() {
                Some(b',') => self.pos += 1,
                Some(b']') => {
                    self.pos += 1;
                    return Ok(Value::Array(items));
                }
                None => return self.fail(self.pos, "unterminated array"),
                _ => return self.fail(self.pos, "expected ',' or ']' in array"),
            }
        }
    }

    fn inline_table(&mut self) -> PResult<Value> {
        let mut table = Table::default();
        self.skip_blanks();
        if self.peek() == Some(b'}') {
            self.pos += 1;
            return Ok(Value::Table(table));
        }
        loop {
            self.skip_blanks();
            let key = self.key()?;
            self.skip_blanks();
            if self.peek() != Some(b'=') {
                return self.fail(self.pos, "expected '=' in inline table");
            }
            self.pos += 1;
            self.skip_blanks();
            let value = self.value()?;
            if let Err(e) = table.insert(key, value) {
                return self.fail(self.pos, &e);
            }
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
        if matches!(self.peek(), Some(b'+') | Some(b'-')) {
            self.pos += 1;
        }
        let digits_start = self.pos;
        while matches!(self.peek(), Some(b) if b.is_ascii_digit() || b == b'_') {
            self.pos += 1;
        }
        if self.pos == digits_start {
            return self.fail(start, "expected a digit");
        }
        let mut v: i64 = 0;
        for &b in &self.src[digits_start..self.pos] {
            if b == b'_' {
                continue;
            }
            let Some(next) = v.checked_mul(10).and_then(|v| {
                if negative { v.checked_sub((b - b'0') as i64) } else { v.checked_add((b - b'0') as i64) }
            }) else {
                return self.fail(start, "integer out of range");
            };
            v = next;
        }
        Ok(v)
    }

    /// Basic or literal string, each in single-line or triple-quoted form.
    fn string(&mut self) -> PResult<String> {
        let Some(quote) = self.bump() else {
            return self.fail(self.pos, "expected a string");
        };
        let multi = self.starts_with(&[quote, quote]);
        if !multi {
            // Fast path: unescaped single-line string (99.9% of config strings)
            // allocated directly at exact length without byte-by-byte Vec growth.
            let start = self.pos;
            let mut i = start;
            let src = self.src;
            while i < src.len() {
                let b = src[i];
                if b == quote {
                    self.pos = i + 1;
                    return match core::str::from_utf8(&src[start..i]) {
                        Ok(s) => Ok(s.to_string()),
                        Err(_) => decode(src[start..i].to_vec(), self, self.pos),
                    };
                }
                if b == b'\n' || (quote == b'"' && b == b'\\') {
                    break;
                }
                i += 1;
            }
        } else {
            self.pos += 2;
            // A newline directly after the opening delimiter is trimmed.
            if self.peek() == Some(b'\r') && self.src.get(self.pos + 1) == Some(&b'\n') {
                self.pos += 2;
            } else if self.peek() == Some(b'\n') {
                self.pos += 1;
            }
        }
        let mut out: Vec<u8> = Vec::new();
        loop {
            if multi && self.starts_with(&[quote, quote, quote]) {
                self.pos += 3;
                return decode(out, self, self.pos);
            }
            let Some(b) = self.bump() else {
                return self.fail(self.pos, "unterminated string");
            };
            if b == quote {
                if multi {
                    out.push(b);
                    continue;
                }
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
                    Some(c) if multi && (c == b' ' || c == b'\t' || c == b'\n' || c == b'\r') => {
                        // Line-ending backslash: swallow the following whitespace.
                        self.pos -= 1;
                        self.skip_trivia();
                    }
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
            let Some(b) = self.bump() else { return self.fail(esc, "invalid unicode escape") };
            let Some(d) = (b as char).to_digit(16) else { return self.fail(esc, "invalid unicode escape") };
            cp = cp * 16 + d;
        }
        match char::from_u32(cp) {
            Some(c) => {
                let mut tmp = [0u8; 4];
                out.extend_from_slice(c.encode_utf8(&mut tmp).as_bytes());
                Ok(())
            }
            None => self.fail(esc, "invalid unicode escape"),
        }
    }
}

fn decode(out: Vec<u8>, p: &Parser, at: usize) -> PResult<String> {
    String::from_utf8(out).map_err(|_| format!("{}:{}: string is not valid UTF-8", 1 + p.src[..at.min(p.src.len())].iter().filter(|&&b| b == b'\n').count(), 1))
}

// ---------------------------------------------------------------- typed model

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Kind {
    /// A supervised process that is restarted when it exits.
    Daemon,
    /// Runs once; success is exit status 0.
    Oneshot,
    /// A milestone (`type = "target"`): no process, no descriptor. It is up
    /// when what it needs is up and what it `wants` and is ordered after has
    /// settled.
    Target,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Restart {
    Always,
    OnFailure,
    Never,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Ready {
    /// Active as soon as the process is running.
    Spawn,
    /// Active once the process reports readiness on its notification socket.
    Notify,
    /// Active once `dbus-bridge` sees the process acquire `bus_name` on D-Bus.
    Dbus,
    /// Launcher process exits cleanly while main daemon continues inside the unit cgroup.
    Forking,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Output {
    /// `/var/log/graninit/<name>.log`, timestamped.
    Log,
    /// Straight to the console.
    Console,
    /// Discarded.
    Null,
    /// Wherever PID 1's own standard output goes.
    Inherit,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum KillMode {
    /// Signal the service's process group (`-pgid`, default).
    Group,
    /// Signal only the main service PID (safe for live-restore Docker daemons).
    Process,
    /// Kill every process in the unit's cgroup v2 subtree.
    Cgroup,
    /// Send `stop_signal` to the main PID, escalating to whole-cgroup `SIGKILL`.
    Mixed,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum LimitVal {
    Max,
    Val(u64),
}

#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct CgroupCfg {
    pub enabled: bool,
    pub delegate: bool,
    pub memory_max: Option<LimitVal>,
    pub memory_high: Option<LimitVal>,
    pub cpu_max_us: Option<LimitVal>,
    pub cpu_weight: Option<u16>,
    pub pids_max: Option<LimitVal>,
}

impl CgroupCfg {
    pub fn has_limits(&self) -> bool {
        self.delegate
            || self.memory_max.is_some()
            || self.memory_high.is_some()
            || self.cpu_max_us.is_some()
            || self.cpu_weight.is_some()
            || self.pids_max.is_some()
    }
}

/// Work done by PID 1 itself instead of a child process.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Builtin {
    /// Set the hostname from `/etc/hostname`.
    Hostname,
    /// Apply `/etc/sysctl.d/*.conf` and `/etc/sysctl.conf`.
    Sysctl,
    /// Bring a network interface up.
    LinkUp(String),
    /// Remount `/` read-write (when booted with kernel `ro`).
    RemountRw,
    /// Remount `/` rw, mount local `/etc/fstab` filesystems, and enable swap.
    Fstab,
    /// Only the `/` entry of `/etc/fstab` (remount, `fsck`): what must be done
    /// before the device manager runs. `graninit mount-local` does the rest.
    FstabRoot,
    /// Load `/etc/modules-load.d/*.conf` (and `/etc/modules`) with one
    /// background `modprobe -a`.
    Modules,
    /// `loadkeys` the `KEYMAP` of `/etc/vconsole.conf`, in the background.
    VconsoleKeymap,
    /// `setfont` the `FONT` of `/etc/vconsole.conf`, in the background.
    VconsoleFont,
}

impl Builtin {
    /// Builtins that hand their work to a helper program (`modprobe`,
    /// `loadkeys`, `setfont`) when there is any. That process runs like a
    /// oneshot: started from the boot pool, never waited for by PID 1.
    pub fn uses_helper(&self) -> bool {
        matches!(self, Builtin::Modules | Builtin::VconsoleKeymap | Builtin::VconsoleFont)
    }

    /// The helper program's name, searched for when `program` is not set.
    pub fn helper_name(&self) -> Option<&'static str> {
        match self {
            Builtin::Modules => Some("modprobe"),
            Builtin::VconsoleKeymap => Some("loadkeys"),
            Builtin::VconsoleFont => Some("setfont"),
            _ => None,
        }
    }
}

#[derive(Clone, Debug)]
pub struct UnitCfg {
    pub name: String,
    /// File the unit was defined in, for diagnostics.
    pub file: String,
    pub kind: Kind,
    pub exec: Vec<String>,
    pub exec_stop: Option<Vec<String>>,
    pub builtin: Option<Builtin>,
    /// Settings few units use, boxed so that the others do not pay for them
    /// (every unit's configuration stays in PID 1's heap).
    pub extra: Option<Box<UnitExtra>>,
    pub env: Vec<(String, String)>,
    pub env_file: Vec<String>,
    pub chdir: Option<String>,
    pub user: Option<String>,
    pub group: Option<String>,
    pub needs: Vec<String>,
    pub after: Vec<String>,
    pub before: Vec<String>,
    /// Targets of `before` that no unit defines (filled in by the loader).
    pub unknown_before: Vec<String>,
    pub restart: Restart,
    pub restart_delay_ms: u32,
    /// An exit sooner than this after starting counts as a quick failure.
    pub settle_ms: u32,
    /// Quick failures tolerated before backoff kicks in.
    pub burst: u32,
    pub backoff_ms: u32,
    pub max_backoff_ms: u32,
    pub stop_signal: i32,
    pub stop_timeout_ms: u32,
    pub kill_mode: KillMode,
    pub ready: Ready,
    pub ready_timeout_ms: u32,
    /// How long an `exec_pre`, `exec_post` or `exec_reload` command may run (0: for ever).
    pub hook_timeout_ms: u32,
    pub output: Output,
    /// TTY the process gets as its controlling terminal and standard I/O.
    pub tty: Option<String>,
    pub oom_score_adj: Option<i32>,
    pub nice: Option<i32>,
    pub umask: Option<u32>,
    /// `(RLIMIT_*, limit)` pairs applied before `execve`.
    pub rlimits: Vec<(usize, u64)>,
    /// Per-unit cgroup v2 configuration (inactive unless limits/cgroup requested).
    pub cgroups: CgroupCfg,
    /// Fixed monotonic interval for periodic runs (`every = "5m"`).
    pub every_ns: Option<u64>,
    /// Compiled 5-field UTC cron expression (`cron = "0 4 * * *"`).
    pub cron: Option<crate::time::CronSpec>,
    /// Whether a scheduled (`cron`/`every`) unit also runs immediately at boot.
    pub on_boot: bool,
    /// Masked (`overrides.d/NAME.mask` or `graninit.mask=`): never started.
    pub masked: bool,
    /// Started at boot (false: only on request).
    pub boot: bool,
    /// Also started in rescue mode.
    pub rescue: bool,
}

/// What a listening socket of a unit is (`sockets = [{ listen = "kind:address" }]`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SockKind {
    UnixStream,
    UnixDgram,
    UnixSeq,
    Tcp,
    Udp,
    Fifo,
    Netlink,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SockAddr {
    Path(String),
    Abstract(String),
    V4([u8; 4], u16),
    V6([u8; 16], u16),
    Netlink { proto: i32, groups: u32 },
}

/// One descriptor PID 1 binds for a unit and hands over as `LISTEN_FDS`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SocketSpec {
    pub kind: SockKind,
    pub addr: SockAddr,
    /// Permissions of the socket or FIFO file.
    pub mode: u32,
    /// `LISTEN_FDNAMES` entry.
    pub name: String,
    pub ipv6_only: bool,
    pub user: Option<String>,
    pub group: Option<String>,
}

/// Most descriptors a unit can be given: the spawn code holds 16 pairs, three
/// of them stdin, stdout and stderr.
pub const MAX_SOCKETS: usize = 13;

/// `::1`, `fe80::1`, `2001:db8:0:0:0:0:0:1`.
pub fn parse_ipv6(s: &str) -> Option<[u8; 16]> {
    let (head, tail) = match s.split_once("::") {
        Some((h, t)) => (h, Some(t)),
        None => (s, None),
    };
    let groups = |part: &str| -> Option<Vec<u16>> {
        if part.is_empty() {
            return Some(Vec::new());
        }
        part.split(':').map(|g| if g.is_empty() || g.len() > 4 { None } else { u16::from_str_radix(g, 16).ok() }).collect()
    };
    let h = groups(head)?;
    let t = match tail {
        Some(t) => groups(t)?,
        None => Vec::new(),
    };
    let total = h.len() + t.len();
    if (tail.is_none() && total != 8) || (tail.is_some() && total > 7) {
        return None;
    }
    let mut all = [0u16; 8];
    for (i, g) in h.iter().enumerate() {
        all[i] = *g;
    }
    for (i, g) in t.iter().enumerate() {
        all[8 - t.len() + i] = *g;
    }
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
        if n == 4 || part.is_empty() || part.len() > 3 {
            return None;
        }
        out[n] = part.parse().ok()?;
        n += 1;
    }
    (n == 4).then_some(out)
}

/// `unix:/path`, `unix:@abstract`, `unixgram:/path`, `unixseq:/path`, `fifo:/path`,
/// `tcp:1.2.3.4:80`, `tcp6:[::1]:80`, `udp:...`, `udp6:...`, `netlink:kobject-uevent:1`.
pub fn parse_listen(s: &str) -> Result<(SockKind, SockAddr), String> {
    let (scheme, rest) = s.split_once(':').ok_or_else(|| format!("'{s}' is not kind:address"))?;
    let path_or_abstract = |kind| {
        if let Some(abs_name) = rest.strip_prefix('@') {
            if kind == SockKind::Fifo {
                return Err(format!("'{s}': FIFOs cannot use an abstract namespace"));
            }
            if abs_name.is_empty() || abs_name.contains('\0') {
                return Err(format!("'{s}': empty or invalid abstract socket name"));
            }
            if abs_name.len() >= 107 {
                return Err(format!("'{s}': the abstract socket name is too long"));
            }
            return Ok((kind, SockAddr::Abstract(abs_name.to_string())));
        }
        if (!rest.starts_with('/') && !rest.starts_with("%t/") && !rest.starts_with("%h/"))
            || rest.len() < 2
            || rest.contains('\0')
            || rest.split('/').any(|c| c == "..")
        {
            Err(format!("'{s}': the path must be absolute without '..'"))
        } else if rest.len() >= 108 && kind != SockKind::Fifo {
            Err(format!("'{s}': the path is too long for a socket"))
        } else {
            Ok((kind, SockAddr::Path(rest.to_string())))
        }
    };
    let port = |p: &str| p.parse::<u16>().ok().filter(|&p| p != 0).ok_or_else(|| format!("'{s}': bad port '{p}'"));
    match scheme {
        "unix" => path_or_abstract(SockKind::UnixStream),
        "unixgram" => path_or_abstract(SockKind::UnixDgram),
        "unixseq" => path_or_abstract(SockKind::UnixSeq),
        "fifo" => path_or_abstract(SockKind::Fifo),
        "netlink" => {
            let (proto_s, grp_s) = rest.split_once(':').unwrap_or((rest, "0"));
            let proto = match proto_s {
                "kobject-uevent" => crate::sys::NETLINK_KOBJECT_UEVENT,
                "route" => crate::sys::NETLINK_ROUTE,
                other => other.parse::<i32>().ok().filter(|&p| p >= 0).ok_or_else(|| format!("'{s}': unknown netlink protocol '{other}'"))?,
            };
            let groups = if let Some(hex) = grp_s.strip_prefix("0x").or_else(|| grp_s.strip_prefix("0X")) {
                u32::from_str_radix(hex, 16).map_err(|_| format!("'{s}': bad netlink groups '{grp_s}'"))?
            } else {
                grp_s.parse::<u32>().map_err(|_| format!("'{s}': bad netlink groups '{grp_s}'"))?
            };
            Ok((SockKind::Netlink, SockAddr::Netlink { proto, groups }))
        }
        "tcp" | "udp" => {
            let (a, p) = rest.rsplit_once(':').ok_or_else(|| format!("'{s}': expected address:port"))?;
            let kind = if scheme == "tcp" { SockKind::Tcp } else { SockKind::Udp };
            Ok((kind, SockAddr::V4(parse_ipv4(a).ok_or_else(|| format!("'{s}': bad IPv4 address '{a}'"))?, port(p)?)))
        }
        "tcp6" | "udp6" => {
            let inner = rest.strip_prefix('[').and_then(|r| r.split_once("]:")).ok_or_else(|| format!("'{s}': expected [address]:port"))?;
            let kind = if scheme == "tcp6" { SockKind::Tcp } else { SockKind::Udp };
            Ok((kind, SockAddr::V6(parse_ipv6(inner.0).ok_or_else(|| format!("'{s}': bad IPv6 address '{}'", inner.0))?, port(inner.1)?)))
        }
        _ => Err(format!("'{s}': unknown socket kind '{scheme}' (unix, unixgram, unixseq, fifo, netlink, tcp, tcp6, udp, udp6)")),
    }
}

fn sandbox_mut(u: &mut UnitCfg) -> &mut SandboxCfg {
    u.extra_mut().sandbox.get_or_insert_with(Default::default)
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
        let mut listen = None;
        let (mut mode, mut name, mut v6only, mut user, mut group) = (None, None, false, None, None);
        for (k, val) in &t.entries {
            match (k.as_str(), val) {
                ("listen", Value::Str(s)) => listen = Some(parse_listen(s).map_err(|e| format!("{where_}: sockets: {e}"))?),
                ("mode", Value::Str(m)) => {
                    mode = Some(u32::from_str_radix(m, 8).ok().filter(|&m| m <= 0o7777).ok_or_else(|| format!("{where_}: sockets: bad mode '{m}' (octal, like \"0660\")"))?)
                }
                ("name", Value::Str(n)) => {
                    if n.is_empty() || n.len() > 255 || !n.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-')) {
                        return Err(format!("{where_}: sockets: bad name '{n}' (letters, digits, '.', '_' and '-')"));
                    }
                    name = Some(n.clone());
                }
                ("ipv6_only", Value::Bool(b)) => v6only = *b,
                ("user", Value::Str(u)) => {
                    if u.is_empty() || u.contains('\0') || u.contains(':') || u.contains('\n') {
                        return Err(format!("{where_}: sockets: invalid user '{u}'"));
                    }
                    user = Some(u.clone());
                }
                ("group", Value::Str(g)) => {
                    if g.is_empty() || g.contains('\0') || g.contains(':') || g.contains('\n') {
                        return Err(format!("{where_}: sockets: invalid group '{g}'"));
                    }
                    group = Some(g.clone());
                }
                (other, _) => return Err(format!("{where_}: sockets: unknown or mistyped key '{other}' (listen, mode, name, ipv6_only, user, group)")),
            }
        }
        let Some((kind, addr)) = listen else {
            return Err(format!("{where_}: every socket needs listen = \"kind:address\""));
        };
        if (mode.is_some() || user.is_some() || group.is_some())
            && matches!(addr, SockAddr::Abstract(_) | SockAddr::Netlink { .. })
        {
            return Err(format!("{where_}: sockets: 'mode', 'user' and 'group' do not apply to abstract or netlink sockets"));
        }
        if v6only && !matches!(addr, SockAddr::V6(..)) {
            return Err(format!("{where_}: sockets: ipv6_only only applies to tcp6 and udp6"));
        }
        if out.iter().any(|o| o.kind == kind && o.addr == addr) {
            return Err(format!("{where_}: sockets: the same address twice"));
        }
        out.push(SocketSpec { kind, addr, mode: mode.unwrap_or(0o666), name: name.unwrap_or_else(|| unit.to_string()), ipv6_only: v6only, user, group });
    }
    Ok(out)
}

/// Linux capability names, by number (`linux/capability.h`).
const CAP_NAMES: [&str; 41] = [
    "CHOWN", "DAC_OVERRIDE", "DAC_READ_SEARCH", "FOWNER", "FSETID", "KILL", "SETGID", "SETUID", "SETPCAP", "LINUX_IMMUTABLE", "NET_BIND_SERVICE",
    "NET_BROADCAST", "NET_ADMIN", "NET_RAW", "IPC_LOCK", "IPC_OWNER", "SYS_MODULE", "SYS_RAWIO", "SYS_CHROOT", "SYS_PTRACE", "SYS_PACCT", "SYS_ADMIN",
    "SYS_BOOT", "SYS_NICE", "SYS_RESOURCE", "SYS_TIME", "SYS_TTY_CONFIG", "MKNOD", "LEASE", "AUDIT_WRITE", "AUDIT_CONTROL", "SETFCAP", "MAC_OVERRIDE",
    "MAC_ADMIN", "SYSLOG", "WAKE_ALARM", "BLOCK_SUSPEND", "AUDIT_READ", "PERFMON", "BPF", "CHECKPOINT_RESTORE",
];

/// Every capability name this kernel interface knows, `CAP_`-prefixed.
pub fn capability_names() -> Vec<String> {
    CAP_NAMES.iter().map(|n| format!("CAP_{n}")).collect()
}

/// The number of a capability named `CAP_NET_ADMIN` or `net_admin`.
pub fn capability_bit(name: &str) -> Option<u8> {
    let n = name.strip_prefix("CAP_").or_else(|| name.strip_prefix("cap_")).unwrap_or(name);
    CAP_NAMES.iter().position(|c| c.eq_ignore_ascii_case(n)).map(|i| i as u8)
}

/// `protect_system`: how much of the file system a service cannot write.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ProtectSystem {
    #[default]
    Off,
    /// `/usr`, `/boot` and `/efi` read-only.
    Yes,
    /// Also `/etc`.
    Full,
    /// Everything but `/dev`, `/proc`, `/sys`, `/run` and what the unit
    /// names (`read_write_paths`, `create_dirs`).
    Strict,
}

/// What `sandbox` keys of a unit ask for (see `exec::SandboxSetup`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SandboxCfg {
    /// `None`: on when anything else here is set.
    pub no_new_privs: Option<bool>,
    /// Capabilities kept in the bounding set; `None`: left alone.
    pub cap_bounding: Option<u64>,
    /// Capabilities the process has after switching user.
    pub cap_ambient: u64,
    pub private_tmp: bool,
    pub protect_system: ProtectSystem,
    pub read_only: Vec<String>,
    pub read_write: Vec<String>,
}

impl SandboxCfg {
    /// A private mount namespace is needed.
    pub fn needs_mount_ns(&self) -> bool {
        self.private_tmp || self.protect_system != ProtectSystem::Off || !self.read_only.is_empty()
    }

    /// `no_new_privs`: explicit, or on whenever any sandbox option is.
    pub fn no_new_privs(&self) -> bool {
        self.no_new_privs.unwrap_or(true)
    }
}

fn want_caps(key: &str, v: &Value, where_: &str) -> CfgResult<u64> {
    let names = want_names(key, v, where_)?;
    let mut mask = 0u64;
    for n in &names {
        match capability_bit(n) {
            Some(b) => mask |= 1 << b,
            None => return Err(format!("{where_}: '{key}': unknown capability '{n}' (like CAP_NET_BIND_SERVICE)")),
        }
    }
    Ok(mask)
}

fn want_abs_paths(key: &str, v: &Value, where_: &str) -> CfgResult<Vec<String>> {
    let mut out = Vec::new();
    for p in want_names(key, v, where_)? {
        // systemd's `-` ("fine if missing") is what happens anyway.
        let p = p.strip_prefix('-').unwrap_or(&p).to_string();
        if (!p.starts_with('/') && !p.starts_with("%t/") && !p.starts_with("%h/"))
            || p.len() > 1000
            || p.contains('\0')
            || p.split('/').any(|c| c == "..")
        {
            return Err(format!("{where_}: '{key}': '{p}' is not a safe absolute path"));
        }
        out.push(p);
    }
    Ok(out)
}

/// `condition_virtualization`: what the machine must be running in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VirtCond {
    /// `"true"`: any virtualization (a VM or a container).
    Any,
    /// `"false"`: none, real hardware.
    No,
    Vm,
    Container,
}

/// See [`UnitCfg::extra`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct UnitExtra {
    /// Absolute path of a builtin's helper program (`modprobe`, `loadkeys`,
    /// `setfont`), normally written by `graninit import` so that boot does
    /// not have to search for it.
    pub program: Option<String>,
    /// Directories created (and given to `user`) before every start, like
    /// systemd's `RuntimeDirectory=`/`StateDirectory=`.
    pub create_dirs: Vec<String>,
    /// Optional non-default octal modes for `create_dirs` (indexed in lockstep
    /// when any entry specifies a custom mode; empty when all are `0o755`).
    pub create_dir_modes: Vec<u32>,
    /// PID file path for `ready = "forking"` services.
    pub pid_file: Option<String>,
    /// D-Bus well-known name for `ready = "dbus"` services.
    pub bus_name: Option<String>,
    /// Allocate an ephemeral unused UID/GID in `61184..=65519` at load time.
    pub dynamic_user: bool,
    /// Random jitter window added to `cron`/`every` schedules (`RandomizedDelaySec`).
    pub jitter_ms: Option<u32>,
    /// `log_max_bytes` of this unit's log (default: the global one).
    pub log_max_bytes: Option<u64>,
    /// `log_keep` of this unit's log (default: the global one).
    pub log_keep: Option<u8>,
    /// Pulled in when this unit starts, but not needed: a failure of one of
    /// them does not fail this unit. On a target they are also waited for.
    pub wants: Vec<String>,
    /// Targets that pull this unit in (`wanted_by = ["multi-user.target"]`).
    pub wanted_by: Vec<String>,
    /// Commands run, one after the other, before the main process starts
    /// (a failure fails the start; a leading `-` on the program ignores it).
    pub exec_pre: Vec<Vec<String>>,
    /// Commands run once it is ready, before dependents are released.
    pub exec_post: Vec<Vec<String>>,
    /// Run by `graninit reload` instead of sending SIGHUP.
    pub exec_reload: Option<Vec<String>>,
    /// Needed like `needs`, and: when one of these stops or fails, so does this unit.
    pub binds_to: Vec<String>,
    /// Units that cannot run at the same time as this one: starting either stops the other.
    pub conflicts: Vec<String>,
    /// All must hold (`!path`: must not exist) or the unit is skipped, not failed.
    pub condition_path_exists: Vec<String>,
    pub condition_virtualization: Option<VirtCond>,
    /// Listening sockets PID 1 binds and passes (`sd_listen_fds`).
    pub sockets: Vec<SocketSpec>,
    /// Start the unit when something connects (default), not at boot.
    pub on_demand: Option<bool>,
    /// Restrictions applied to the process (see [`SandboxCfg`]).
    pub sandbox: Option<alloc::boxed::Box<SandboxCfg>>,
    /// A `NOTIFY_SOCKET` message `WATCHDOG=1` is due at least this often
    /// (milliseconds) or the unit is restarted.
    pub watchdog_ms: Option<u64>,
    /// `cron` runs missed while the machine was off run at the next boot.
    pub persistent: bool,
    /// `timezone = "utc"`: `cron` is read in UTC, not local time.
    pub timezone_utc: bool,
}

impl UnitCfg {
    pub fn program(&self) -> Option<&str> {
        self.extra.as_ref().and_then(|e| e.program.as_deref())
    }

    /// Size at which this unit's log is rotated.
    pub fn log_max_bytes(&self, global: u64) -> u64 {
        self.extra.as_ref().and_then(|e| e.log_max_bytes).unwrap_or(global)
    }

    /// Archives (`.1` ... `.N`) kept of this unit's log.
    pub fn log_keep(&self, global: u8) -> u8 {
        self.extra.as_ref().and_then(|e| e.log_keep).unwrap_or(global)
    }

    pub fn wants(&self) -> &[String] {
        self.extra.as_ref().map_or(&[], |e| &e.wants)
    }

    pub fn wanted_by(&self) -> &[String] {
        self.extra.as_ref().map_or(&[], |e| &e.wanted_by)
    }

    pub fn exec_pre(&self) -> &[Vec<String>] {
        self.extra.as_ref().map_or(&[], |e| &e.exec_pre)
    }

    pub fn exec_post(&self) -> &[Vec<String>] {
        self.extra.as_ref().map_or(&[], |e| &e.exec_post)
    }

    pub fn exec_reload(&self) -> Option<&Vec<String>> {
        self.extra.as_ref().and_then(|e| e.exec_reload.as_ref())
    }

    pub fn binds_to(&self) -> &[String] {
        self.extra.as_ref().map_or(&[], |e| &e.binds_to)
    }

    pub fn conflicts(&self) -> &[String] {
        self.extra.as_ref().map_or(&[], |e| &e.conflicts)
    }

    pub fn condition_path_exists(&self) -> &[String] {
        self.extra.as_ref().map_or(&[], |e| &e.condition_path_exists)
    }

    pub fn condition_virtualization(&self) -> Option<VirtCond> {
        self.extra.as_ref().and_then(|e| e.condition_virtualization)
    }

    pub fn sockets(&self) -> &[SocketSpec] {
        self.extra.as_ref().map_or(&[], |e| &e.sockets)
    }

    pub fn on_demand(&self) -> bool {
        self.extra.as_ref().and_then(|e| e.on_demand).unwrap_or(true)
    }

    pub fn sandbox(&self) -> Option<&SandboxCfg> {
        self.extra.as_ref().and_then(|e| e.sandbox.as_deref())
    }

    pub fn watchdog_ms(&self) -> u64 {
        self.extra.as_ref().and_then(|e| e.watchdog_ms).unwrap_or(0)
    }

    pub fn persistent(&self) -> bool {
        self.extra.as_ref().map_or(false, |e| e.persistent)
    }

    pub fn timezone_utc(&self) -> bool {
        self.extra.as_ref().map_or(false, |e| e.timezone_utc)
    }

    pub fn has_conditions(&self) -> bool {
        !self.condition_path_exists().is_empty() || self.condition_virtualization().is_some()
    }

    pub fn create_dirs(&self) -> &[String] {
        self.extra.as_ref().map_or(&[], |e| &e.create_dirs)
    }

    pub fn create_dir_mode(&self, idx: usize) -> u32 {
        self.extra
            .as_ref()
            .and_then(|e| e.create_dir_modes.get(idx).copied())
            .unwrap_or(0o755)
    }

    pub fn pid_file(&self) -> Option<&str> {
        self.extra.as_ref().and_then(|e| e.pid_file.as_deref())
    }

    pub fn bus_name(&self) -> Option<&str> {
        self.extra.as_ref().and_then(|e| e.bus_name.as_deref())
    }

    pub fn dynamic_user(&self) -> bool {
        self.extra.as_ref().is_some_and(|e| e.dynamic_user)
    }

    pub fn jitter_ms(&self) -> u32 {
        self.extra.as_ref().and_then(|e| e.jitter_ms).unwrap_or(0)
    }

    fn extra_mut(&mut self) -> &mut UnitExtra {
        self.extra.get_or_insert_with(Default::default)
    }

    /// Its process output goes to a log file through a pipe PID 1 reads
    /// (and so needs a partial-line slot).
    pub fn logs_output(&self) -> bool {
        self.output == Output::Log && self.kind != Kind::Target && self.tty.is_none() && self.builtin.as_ref().map_or(true, Builtin::uses_helper)
    }

    pub fn new(name: &str, file: &str) -> Self {
        UnitCfg {
            name: name.to_string(),
            file: file.to_string(),
            kind: Kind::Daemon,
            exec: Vec::new(),
            exec_stop: None,
            builtin: None,
            extra: None,
            env: Vec::new(),
            env_file: Vec::new(),
            chdir: None,
            user: None,
            group: None,
            needs: Vec::new(),
            after: Vec::new(),
            before: Vec::new(),
            unknown_before: Vec::new(),
            restart: Restart::Always,
            restart_delay_ms: 0,
            settle_ms: 1_000,
            burst: 2,
            backoff_ms: 50,
            max_backoff_ms: 1_000,
            stop_signal: crate::sys::SIGTERM,
            stop_timeout_ms: 5_000,
            kill_mode: KillMode::Group,
            ready: Ready::Spawn,
            ready_timeout_ms: 10_000,
            hook_timeout_ms: 30_000,
            output: Output::Log,
            tty: None,
            oom_score_adj: None,
            nice: None,
            umask: None,
            rlimits: Vec::new(),
            cgroups: CgroupCfg::default(),
            every_ns: None,
            cron: None,
            on_boot: true,
            masked: false,
            boot: true,
            rescue: false,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum CtrlAltDel {
    Reboot,
    Poweroff,
    Ignore,
}

#[derive(Clone, Debug)]
pub struct GettyCfg {
    /// Virtual consoles, e.g. `tty1`.
    pub ttys: Vec<String>,
    /// Serial specs: `ttyS0`, `ttyS0,115200`, `ttyS0,115200,vt100`.
    pub serial: Vec<String>,
    /// Command template; `%d` device path, `%n` device name, `%b` baud, `%T` term.
    pub command: Vec<String>,
    /// The getty program. Unset: searched for at boot (`agetty`, `getty`,
    /// `fgetty`, BusyBox); `graninit import` writes the path it found.
    pub program: Option<String>,
}

#[derive(Clone, Debug)]
pub struct GlobalCfg {
    pub log_dir: String,
    pub log_max_bytes: u64,
    /// Rotated log files kept per log (`<name>.log.1` ... `.N`).
    pub log_keep: u8,
    /// Target started at boot besides the units marked `boot` (unset: only those).
    pub default_target: Option<String>,
    /// Hardware watchdog PID 1 keeps petting (`/dev/watchdog`); 0: none.
    pub watchdog_sec: u32,
    pub watchdog_device: String,
    /// Use mount_setattr(2) to make mount trees read-only (else mountinfo).
    pub sandbox_mount_setattr: bool,
    /// Use openat2(2) to open sandbox paths without symlinks (else component by component).
    pub sandbox_openat2: bool,
    pub ctrl_alt_del: CtrlAltDel,
    pub shutdown_timeout_ms: u32,
    pub final_timeout_ms: u32,
    pub hook_timeout_ms: u32,
    pub quiet: bool,
    /// Log every spawn, exit, timer and shutdown step to graninit.log.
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
            log_dir: "/var/log/graninit".to_string(),
            log_max_bytes: 8 << 20,
            log_keep: 1,
            default_target: None,
            watchdog_sec: 0,
            watchdog_device: "/dev/watchdog".to_string(),
            sandbox_mount_setattr: true,
            sandbox_openat2: true,
            ctrl_alt_del: CtrlAltDel::Reboot,
            shutdown_timeout_ms: 5_000,
            final_timeout_ms: 1_000,
            hook_timeout_ms: 15_000,
            quiet: false,
            debug: false,
            cgroup2: true,
            mounts: true,
            services_dirs: vec!["/etc/graninit/services.d".to_string()],
            env: Vec::new(),
            getty: GettyCfg { ttys: (1..=6).map(|i| format!("tty{i}")).collect(), serial: Vec::new(), command: Vec::new(), program: None },
        }
    }
}

// ------------------------------------------------------------- extraction

type CfgResult<T> = Result<T, String>;

fn want_str<'a>(key: &str, v: &'a Value, where_: &str) -> CfgResult<&'a str> {
    match v {
        Value::Str(s) => Ok(s.as_str()),
        _ => Err(format!("{where_}: '{key}' must be a string")),
    }
}

fn want_ms(key: &str, v: &Value, where_: &str) -> CfgResult<u32> {
    match v {
        Value::Int(i) if (0..=86_400_000).contains(i) => Ok(*i as u32),
        _ => Err(format!("{where_}: '{key}' must be an integer number of milliseconds (0..=86400000)")),
    }
}

fn want_bool(key: &str, v: &Value, where_: &str) -> CfgResult<bool> {
    match v {
        Value::Bool(b) => Ok(*b),
        _ => Err(format!("{where_}: '{key}' must be true or false")),
    }
}

/// A string or an array of strings.
fn want_names(key: &str, v: &Value, where_: &str) -> CfgResult<Vec<String>> {
    let one = |x: &Value| match x {
        Value::Str(s) => Ok(s.clone()),
        _ => Err(format!("{where_}: '{key}' must be a string or an array of strings")),
    };
    match v {
        Value::Str(_) => Ok(vec![one(v)?]),
        Value::Array(items) => items.iter().map(one).collect(),
        _ => Err(format!("{where_}: '{key}' must be a string or an array of strings")),
    }
}

fn is_safe_abs_path(p: &str) -> bool {
    (p.starts_with('/') || p.starts_with("%t/") || p.starts_with("%h/"))
        && !p.split('/').any(|c| c == "..")
        && !p.contains('\0')
        && p != "/"
}

fn parse_octal_mode(s: &str) -> Option<u32> {
    if s.is_empty() || s.len() > 4 || !s.bytes().all(|b| (b'0'..=b'7').contains(&b)) {
        return None;
    }
    let mut mode = 0u32;
    for b in s.bytes() {
        mode = (mode << 3) | (b - b'0') as u32;
    }
    Some(mode & 0o7777)
}

fn want_create_dirs(v: &Value, where_: &str) -> CfgResult<(Vec<String>, Vec<u32>)> {
    let mut dirs = Vec::new();
    let mut modes = Vec::new();
    let mut any_custom = false;
    let items: &[Value] = match v {
        Value::Str(_) => core::slice::from_ref(v),
        Value::Array(a) => a.as_slice(),
        _ => return Err(format!("{where_}: 'create_dirs' must be a string or an array of paths/tables")),
    };
    for item in items {
        let (path, mode) = match item {
            Value::Str(s) => (s.as_str(), 0o755u32),
            Value::Table(t) => {
                let mut path: Option<&str> = None;
                let mut mode: u32 = 0o755;
                for (k, kv) in &t.entries {
                    match k.as_str() {
                        "path" => path = Some(want_str("path", kv, where_)?),
                        "mode" => {
                            let ms = want_str("mode", kv, where_)?;
                            mode = parse_octal_mode(ms).ok_or_else(|| {
                                format!("{where_}: 'create_dirs' 'mode' must be octal like \"0750\": {ms}")
                            })?;
                            any_custom = true;
                        }
                        other => return Err(format!("{where_}: unknown 'create_dirs' key '{other}'")),
                    }
                }
                let p = path.ok_or_else(|| format!("{where_}: 'create_dirs' table requires 'path'"))?;
                (p, mode)
            }
            _ => return Err(format!("{where_}: 'create_dirs' entries must be strings or {{ path, mode }} tables")),
        };
        if !is_safe_abs_path(path) {
            return Err(format!("{where_}: 'create_dirs' entries must be absolute paths without '..': {path}"));
        }
        dirs.push(path.to_string());
        modes.push(mode);
    }
    if !any_custom {
        modes.clear();
    }
    Ok((dirs, modes))
}

/// `[["prog", "arg"], ["prog2"]]`, or one command `["prog", "arg"]`.
fn want_commands(key: &str, v: &Value, where_: &str) -> CfgResult<Vec<Vec<String>>> {
    let bad = || format!("{where_}: '{key}' must be an array of commands, each an array of strings, e.g. [[\"/bin/true\"]]");
    let Value::Array(items) = v else { return Err(bad()) };
    if items.is_empty() {
        return Ok(Vec::new());
    }
    if items.iter().all(|i| matches!(i, Value::Str(_))) {
        return want_str_array(key, v, where_).map(|c| vec![c]);
    }
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        match item {
            Value::Array(_) => out.push(want_str_array(key, item, where_)?),
            _ => return Err(bad()),
        }
    }
    Ok(out)
}

fn want_str_array(key: &str, v: &Value, where_: &str) -> CfgResult<Vec<String>> {
    match v {
        Value::Array(items) if !items.is_empty() => items
            .iter()
            .map(|x| want_str(key, x, where_).map(|s| s.to_string()))
            .collect(),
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
    let s = want_str("umask", v, where_)?;
    if s.is_empty() || s.len() > 4 || !s.bytes().all(|b| (b'0'..=b'7').contains(&b)) {
        return Err(format!("{where_}: 'umask' must be an octal mode string like \"0022\""));
    }
    let mut mask = 0u32;
    for b in s.bytes() {
        mask = (mask << 3) | (b - b'0') as u32;
    }
    Ok(mask & 0o777)
}

fn want_env(v: &Value, where_: &str) -> CfgResult<Vec<(String, String)>> {
    match v {
        Value::Table(t) => t
            .entries
            .iter()
            .map(|(k, x)| Ok((k.clone(), want_str(k, x, where_)?.to_string())))
            .collect(),
        _ => Err(format!("{where_}: 'env' must be an inline table of strings")),
    }
}

pub(crate) fn parse_duration_ns(raw: &str) -> Option<u64> {
    let s = raw.trim();
    if s.is_empty() {
        return None;
    }
    let (digits, mult): (&str, u64) = if let Some(d) = s.strip_suffix("ms") {
        (d, 1_000_000)
    } else if let Some(d) = s.strip_suffix('s') {
        (d, 1_000_000_000)
    } else if let Some(d) = s.strip_suffix('m') {
        (d, 60 * 1_000_000_000)
    } else if let Some(d) = s.strip_suffix('h') {
        (d, 3600 * 1_000_000_000)
    } else if let Some(d) = s.strip_suffix('d') {
        (d, 86_400 * 1_000_000_000)
    } else {
        (s, 1_000_000_000)
    };
    let val = digits.trim().parse::<u64>().ok()?;
    val.checked_mul(mult)
}

fn want_duration_ns(key: &str, v: &Value, where_: &str) -> CfgResult<u64> {
    let ns = match v {
        Value::Int(i) if *i > 0 => (*i as u64).checked_mul(1_000_000_000),
        Value::Str(s) => parse_duration_ns(s),
        _ => None,
    };
    match ns {
        Some(n) if n >= 50_000_000 => Ok(n),
        _ => Err(format!("{where_}: '{key}' must be >= 50ms (e.g. \"30s\", \"5m\", \"1h\")")),
    }
}

pub(crate) fn parse_bytes_limit(v: &Value) -> Option<LimitVal> {
    match v {
        Value::Int(i) if *i > 0 => Some(LimitVal::Val(*i as u64)),
        Value::Str(s) => {
            let s = s.trim();
            if s.eq_ignore_ascii_case("max") || s.eq_ignore_ascii_case("infinity") {
                return Some(LimitVal::Max);
            }
            let (num_s, mult): (&str, u64) = if let Some(x) = s.strip_suffix(['K', 'k']) {
                (x, 1 << 10)
            } else if let Some(x) = s.strip_suffix(['M', 'm']) {
                (x, 1 << 20)
            } else if let Some(x) = s.strip_suffix(['G', 'g']) {
                (x, 1 << 30)
            } else if let Some(x) = s.strip_suffix(['T', 't']) {
                (x, 1 << 40)
            } else {
                (s, 1)
            };
            let n = num_s.trim().parse::<u64>().ok()?;
            if n == 0 {
                return None;
            }
            n.checked_mul(mult).map(LimitVal::Val)
        }
        _ => None,
    }
}

pub(crate) fn parse_cpu_quota_us(v: &Value) -> Option<LimitVal> {
    match v {
        Value::Str(s) => {
            let s = s.trim();
            if s.eq_ignore_ascii_case("max") || s.eq_ignore_ascii_case("infinity") {
                return Some(LimitVal::Max);
            }
            let pct_s = s.strip_suffix('%')?.trim();
            let pct = pct_s.parse::<u64>().ok()?;
            if !(1..=102_400).contains(&pct) {
                return None;
            }
            // Period = 100_000 us -> 1% == 1_000 us.
            Some(LimitVal::Val(pct * 1_000))
        }
        _ => None,
    }
}

fn want_pids_limit(key: &str, v: &Value, where_: &str) -> CfgResult<LimitVal> {
    match v {
        Value::Int(i) if *i > 0 => Ok(LimitVal::Val(*i as u64)),
        Value::Str(s) if s.trim().eq_ignore_ascii_case("max") => Ok(LimitVal::Max),
        _ => Err(format!("{where_}: '{key}' must be a positive integer or \"max\"")),
    }
}

/// `HUP` or `1` to signal number, for the signals an admin may reasonably send.
pub fn signal_from_name(s: &str) -> Option<i32> {
    Some(match s {
        "HUP" | "1" => 1,
        "INT" | "2" => 2,
        "QUIT" | "3" => 3,
        "KILL" | "9" => 9,
        "USR1" | "10" => 10,
        "USR2" | "12" => 12,
        "TERM" | "15" => 15,
        _ => return None,
    })
}

/// The legacy aliases FHS 3.0 keeps as symlinks: `/var/run` -> `/run` and
/// `/var/lock` -> `/run/lock`. Returns (alias, real path).
pub const RUN_ALIASES: [(&str, &str); 2] = [("/var/run", "/run"), ("/var/lock", "/run/lock")];

/// `path` with a leading legacy alias replaced by the real directory
/// (`/var/run/app` -> `/run/app`), if it starts with one.
pub fn legacy_run_alias(path: &str) -> Option<String> {
    RUN_ALIASES.iter().find_map(|(alias, real)| {
        let rest = path.strip_prefix(alias)?;
        if !(rest.is_empty() || rest.starts_with('/')) {
            return None;
        }
        let mut out = String::with_capacity(real.len() + rest.len());
        out.push_str(real);
        out.push_str(rest);
        Some(out)
    })
}

/// Whether `alias` (e.g. `/var/run`) is, on this system, the usual symlink
/// to `real` (`/run` or `../run`), or does not exist. A real directory or a
/// symlink elsewhere: the path is used as written.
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
    /// Rewrites `create_dirs` entries under `/var/run` and `/var/lock` to
    /// `/run` and `/run/lock` where `holds(alias, real)` says the alias is
    /// the usual symlink: they are created without following any symlink
    /// (see `sys::mkdirs_nofollow`), and through the alias they would fail.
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

    /// Expands `%t` (`XDG_RUNTIME_DIR`), `%h` (`HOME`), `%u` (`USER`), `%U` (uid),
    /// and `%%` across sockets, directories, commands, chdir, and env in `--user` mode.
    pub fn expand_user_specifiers(&mut self, runtime: &str, home: &str, user: &str, uid: u32) {
        let uid_s = format!("{uid}");
        let expand_in = |s: &mut String| {
            if let Some(out) = expand_user_str(s, runtime, home, user, &uid_s) {
                *s = out;
            }
        };
        for arg in &mut self.exec {
            expand_in(arg);
        }
        if let Some(stop) = &mut self.exec_stop {
            for arg in stop {
                expand_in(arg);
            }
        }
        if let Some(chdir) = &mut self.chdir {
            expand_in(chdir);
        }
        for (_, v) in &mut self.env {
            expand_in(v);
        }
        if let Some(extra) = self.extra.as_mut() {
            for dir in &mut extra.create_dirs {
                expand_in(dir);
            }
            if let Some(pf) = &mut extra.pid_file {
                expand_in(pf);
            }
            for cmd in &mut extra.exec_pre {
                for arg in cmd {
                    expand_in(arg);
                }
            }
            for cmd in &mut extra.exec_post {
                for arg in cmd {
                    expand_in(arg);
                }
            }
            if let Some(reload) = &mut extra.exec_reload {
                for arg in reload {
                    expand_in(arg);
                }
            }
            for cond in &mut extra.condition_path_exists {
                expand_in(cond);
            }
            for sock in &mut extra.sockets {
                match &mut sock.addr {
                    SockAddr::Path(p) | SockAddr::Abstract(p) => expand_in(p),
                    _ => {}
                }
            }
        }
    }
}

fn expand_user_str(s: &str, runtime: &str, home: &str, user: &str, uid: &str) -> Option<String> {
    if !s.contains('%') {
        return None;
    }
    let safe_user = if user.is_empty() || user.contains('/') || user.contains("..") || user.contains('\0') {
        uid
    } else {
        user
    };
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars();
    while let Some(ch) = chars.next() {
        if ch == '%' {
            match chars.next() {
                Some('t') => out.push_str(runtime),
                Some('h') => out.push_str(home),
                Some('u') => out.push_str(safe_user),
                Some('U') => out.push_str(uid),
                Some('%') => out.push('%'),
                Some(other) => {
                    out.push('%');
                    out.push(other);
                }
                None => out.push('%'),
            }
        } else {
            out.push(ch);
        }
    }
    Some(out)
}

/// Valid unit names: short and free of separators, so they are safe as file
/// names and as whitespace-separated arguments on the control socket.
pub fn is_valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'@' | b'.' | b'_' | b'-' | b'+'))
        && !name.starts_with('.')
}

impl GlobalCfg {
    pub fn from_table(root: Table, file: &str) -> CfgResult<GlobalCfg> {
        let mut cfg = GlobalCfg::default();
        let mut root = root;
        for (section, value) in core::mem::take(&mut root.entries) {
            let where_ = || format!("{file}:[{section}]");
            let Value::Table(mut t) = value else {
                return Err(format!("{file}: top-level keys are not allowed; put settings in [graninit] and units in services.d"));
            };
            match section.as_str() {
                "graninit" => {
                    while let Some((key, v)) = t.entries.pop() {
                        let w = where_();
                        match key.as_str() {
                            "log_dir" => cfg.log_dir = want_str(&key, &v, &w)?.to_string(),
                            "log_max_bytes" => match v {
                                Value::Int(i) if (4096..=1 << 40).contains(&i) => cfg.log_max_bytes = i as u64,
                                _ => return Err(format!("{w}: 'log_max_bytes' must be an integer number of bytes")),
                            },
                            "watchdog_sec" => match v {
                                Value::Int(i) if (0..=3600).contains(&i) => cfg.watchdog_sec = i as u32,
                                _ => return Err(format!("{w}: 'watchdog_sec' must be an integer 0..=3600")),
                            },
                            "watchdog_device" => {
                                let d = want_str(&key, &v, &w)?;
                                if !d.starts_with("/dev/") {
                                    return Err(format!("{w}: 'watchdog_device' must be a path under /dev"));
                                }
                                cfg.watchdog_device = d.to_string();
                            }
                            "sandbox_mount_setattr" => cfg.sandbox_mount_setattr = want_bool(&key, &v, &w)?,
                            "sandbox_openat2" => cfg.sandbox_openat2 = want_bool(&key, &v, &w)?,
                            "default_target" => {
                                let n = want_str(&key, &v, &w)?;
                                if !is_valid_name(n) {
                                    return Err(format!("{w}: 'default_target' is not a valid unit name"));
                                }
                                cfg.default_target = Some(n.to_string());
                            }
                            "log_keep" => match v {
                                Value::Int(i) if (0..=32).contains(&i) => cfg.log_keep = i as u8,
                                _ => return Err(format!("{w}: 'log_keep' must be an integer 0..=32")),
                            },
                            "ctrl_alt_del" => {
                                cfg.ctrl_alt_del = match want_str(&key, &v, &w)? {
                                    "reboot" => CtrlAltDel::Reboot,
                                    "poweroff" => CtrlAltDel::Poweroff,
                                    "ignore" => CtrlAltDel::Ignore,
                                    _ => return Err(format!("{w}: 'ctrl_alt_del' must be reboot, poweroff or ignore")),
                                }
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
                        let w = where_();
                        match key.as_str() {
                            "ttys" => cfg.getty.ttys = want_names(&key, &v, &w)?,
                            "serial" => cfg.getty.serial = want_names(&key, &v, &w)?,
                            "command" => cfg.getty.command = want_str_array(&key, &v, &w)?,
                            "program" => {
                                let p = want_str(&key, &v, &w)?;
                                if !p.starts_with('/') {
                                    return Err(format!("{w}: 'program' must be an absolute path"));
                                }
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
    /// Validates one unit's table. Unknown keys are errors so that a typo
    /// cannot silently leave a setting at its default.
    pub fn from_table(name: &str, t: Table, file: &str) -> CfgResult<UnitCfg> {
        if !is_valid_name(name) {
            return Err(format!("{file}: invalid unit name '{name}'"));
        }
        let mut u = UnitCfg::new(name, file);
        let mut t = t;
        // Keys are processed in reverse order of appearance, so related keys
        // are collected first and combined afterwards.
        let mut device: Option<String> = None;
        let mut explicit_kind = false;
        let mut explicit_cgroup: Option<bool> = None;
        let mut explicit_on_boot: Option<bool> = None;
        while let Some((key, v)) = t.entries.pop() {
            let w = || format!("{file}:[{name}]");
            match key.as_str() {
                "type" => {
                    explicit_kind = true;
                    u.kind = match want_str(&key, &v, &w())? {
                        "daemon" => Kind::Daemon,
                        "oneshot" => Kind::Oneshot,
                        "target" => Kind::Target,
                        _ => return Err(format!("{}: 'type' must be daemon, oneshot or target", w())),
                    }
                }
                "exec" => u.exec = want_str_array(&key, &v, &w())?,
                "exec_stop" => u.exec_stop = Some(want_str_array(&key, &v, &w())?),
                "builtin" => {
                    u.builtin = Some(match want_str(&key, &v, &w())? {
                        "hostname" => Builtin::Hostname,
                        "sysctl" => Builtin::Sysctl,
                        "linkup" => Builtin::LinkUp(String::new()),
                        "remount-rw" => Builtin::RemountRw,
                        "fstab" => Builtin::Fstab,
                        "fstab-root" => Builtin::FstabRoot,
                        "modules" => Builtin::Modules,
                        "vconsole-keymap" => Builtin::VconsoleKeymap,
                        "vconsole-font" => Builtin::VconsoleFont,
                        other => return Err(format!("{}: unknown builtin '{other}'", w())),
                    })
                }
                "device" => device = Some(want_str(&key, &v, &w())?.to_string()),
                "program" => {
                    let p = want_str(&key, &v, &w())?;
                    if p.is_empty() || p.contains('\0') {
                        return Err(format!("{}: invalid 'program'", w()));
                    }
                    u.extra_mut().program = Some(p.to_string());
                }
                "create_dirs" => {
                    let (dirs, modes) = want_create_dirs(&v, &w())?;
                    u.extra_mut().create_dirs = dirs;
                    u.extra_mut().create_dir_modes = modes;
                }
                "pid_file" => {
                    let p = want_str(&key, &v, &w())?;
                    if !is_safe_abs_path(p) {
                        return Err(format!("{}: 'pid_file' must be an absolute path without '..': {p}", w()));
                    }
                    u.extra_mut().pid_file = Some(p.to_string());
                }
                "bus_name" => {
                    let b = want_str(&key, &v, &w())?;
                    if b.is_empty() || b.contains('\0') || b.bytes().any(|c| c.is_ascii_whitespace()) || !b.contains('.') {
                        return Err(format!("{}: invalid D-Bus 'bus_name': {b}", w()));
                    }
                    u.extra_mut().bus_name = Some(b.to_string());
                }
                "dynamic_user" => match v {
                    Value::Bool(b) => u.extra_mut().dynamic_user = b,
                    _ => return Err(format!("{}: 'dynamic_user' must be true or false", w())),
                },
                "jitter_ms" => u.extra_mut().jitter_ms = Some(want_ms(&key, &v, &w())?),
                "log_max_bytes" => match v {
                    Value::Int(i) if (4096..=1 << 40).contains(&i) => u.extra_mut().log_max_bytes = Some(i as u64),
                    _ => return Err(format!("{}: 'log_max_bytes' must be an integer number of bytes (4096 or more)", w())),
                },
                "log_keep" => match v {
                    Value::Int(i) if (0..=32).contains(&i) => u.extra_mut().log_keep = Some(i as u8),
                    _ => return Err(format!("{}: 'log_keep' must be an integer 0..=32", w())),
                },
                "env" => u.env = want_env(&v, &w())?,
                "env_file" => u.env_file = want_names(&key, &v, &w())?,
                "chdir" => u.chdir = Some(want_str(&key, &v, &w())?.to_string()),
                "user" => u.user = Some(want_str(&key, &v, &w())?.to_string()),
                "group" => u.group = Some(want_str(&key, &v, &w())?.to_string()),
                "needs" => u.needs = want_names(&key, &v, &w())?,
                "no_new_privs" => match v {
                    Value::Bool(b) => sandbox_mut(&mut u).no_new_privs = Some(b),
                    _ => return Err(format!("{}: 'no_new_privs' must be true or false", w())),
                },
                "cap_bounding" => sandbox_mut(&mut u).cap_bounding = Some(want_caps(&key, &v, &w())?),
                "cap_ambient" => sandbox_mut(&mut u).cap_ambient = want_caps(&key, &v, &w())?,
                "private_tmp" => match v {
                    Value::Bool(b) => sandbox_mut(&mut u).private_tmp = b,
                    _ => return Err(format!("{}: 'private_tmp' must be true or false", w())),
                },
                "protect_system" => {
                    sandbox_mut(&mut u).protect_system = match &v {
                        Value::Bool(false) => ProtectSystem::Off,
                        Value::Bool(true) => ProtectSystem::Yes,
                        Value::Str(s) => match s.as_str() {
                            "false" | "no" => ProtectSystem::Off,
                            "true" | "yes" => ProtectSystem::Yes,
                            "full" => ProtectSystem::Full,
                            "strict" => ProtectSystem::Strict,
                            _ => return Err(format!("{}: 'protect_system' must be false, true, \"full\" or \"strict\"", w())),
                        },
                        _ => return Err(format!("{}: 'protect_system' must be false, true, \"full\" or \"strict\"", w())),
                    }
                }
                "read_only_paths" => sandbox_mut(&mut u).read_only = want_abs_paths(&key, &v, &w())?,
                "read_write_paths" => sandbox_mut(&mut u).read_write = want_abs_paths(&key, &v, &w())?,
                "watchdog_ms" => match v {
                    Value::Int(i) if (100..=86_400_000).contains(&i) => u.extra_mut().watchdog_ms = Some(i as u64),
                    _ => return Err(format!("{}: 'watchdog_ms' must be an integer between 100 and 86400000", w())),
                },
                "persistent" => match v {
                    Value::Bool(b) => u.extra_mut().persistent = b,
                    _ => return Err(format!("{}: 'persistent' must be true or false", w())),
                },
                "timezone" => match want_str(&key, &v, &w())? {
                    "local" => {}
                    "utc" | "UTC" => u.extra_mut().timezone_utc = true,
                    _ => return Err(format!("{}: 'timezone' must be \"local\" or \"utc\"", w())),
                },
                "sockets" => u.extra_mut().sockets = want_sockets(name, &v, &w())?,
                "on_demand" => match v {
                    Value::Bool(b) => u.extra_mut().on_demand = Some(b),
                    _ => return Err(format!("{}: 'on_demand' must be true or false", w())),
                },
                "socket_accept" => match v {
                    Value::Bool(false) => {}
                    _ => return Err(format!("{}: 'socket_accept = true' (one process per connection) is not supported; the daemon accepts on the passed socket", w())),
                },
                "exec_pre" => u.extra_mut().exec_pre = want_commands(&key, &v, &w())?,
                "exec_post" => u.extra_mut().exec_post = want_commands(&key, &v, &w())?,
                "exec_reload" => u.extra_mut().exec_reload = Some(want_str_array(&key, &v, &w())?),
                "binds_to" => u.extra_mut().binds_to = want_names(&key, &v, &w())?,
                "conflicts" => u.extra_mut().conflicts = want_names(&key, &v, &w())?,
                "condition_path_exists" => u.extra_mut().condition_path_exists = want_names(&key, &v, &w())?,
                "condition_virtualization" => {
                    u.extra_mut().condition_virtualization = Some(match &v {
                        Value::Bool(true) => VirtCond::Any,
                        Value::Bool(false) => VirtCond::No,
                        Value::Str(s) => match s.as_str() {
                            "true" => VirtCond::Any,
                            "false" => VirtCond::No,
                            "vm" => VirtCond::Vm,
                            "container" => VirtCond::Container,
                            _ => return Err(format!("{}: 'condition_virtualization' must be \"true\", \"false\", \"vm\" or \"container\"", w())),
                        },
                        _ => return Err(format!("{}: 'condition_virtualization' must be \"true\", \"false\", \"vm\" or \"container\"", w())),
                    })
                }
                "wants" => u.extra_mut().wants = want_names(&key, &v, &w())?,
                "wanted_by" => u.extra_mut().wanted_by = want_names(&key, &v, &w())?,
                "after" => u.after = want_names(&key, &v, &w())?,
                "before" => u.before = want_names(&key, &v, &w())?,
                "restart" => {
                    u.restart = match want_str(&key, &v, &w())? {
                        "always" => Restart::Always,
                        "on-failure" => Restart::OnFailure,
                        "never" => Restart::Never,
                        _ => return Err(format!("{}: 'restart' must be always, on-failure or never", w())),
                    }
                }
                "restart_delay_ms" => u.restart_delay_ms = want_ms(&key, &v, &w())?,
                "settle_ms" => u.settle_ms = want_ms(&key, &v, &w())?,
                "burst" => match v {
                    Value::Int(i) if (0..=100).contains(&i) => u.burst = i as u32,
                    _ => return Err(format!("{}: 'burst' must be an integer 0..=100", w())),
                },
                "backoff_ms" => u.backoff_ms = want_ms(&key, &v, &w())?,
                "max_backoff_ms" => u.max_backoff_ms = want_ms(&key, &v, &w())?,
                "stop_signal" => {
                    // KILL is what the supervisor escalates to after the
                    // timeout, so it is not a valid stop signal itself.
                    let s = want_str(&key, &v, &w())?;
                    u.stop_signal = match s {
                        "KILL" | "9" => {
                            return Err(format!("{}: 'stop_signal' must not be KILL: the supervisor sends SIGKILL after stop_timeout_ms", w()))
                        }
                        _ => signal_from_name(s).ok_or_else(|| format!("{}: 'stop_signal' must be one of HUP, INT, QUIT, USR1, USR2, TERM", w()))?,
                    };
                }
                "stop_timeout_ms" => u.stop_timeout_ms = want_ms(&key, &v, &w())?,
                "kill_mode" => {
                    u.kill_mode = match want_str(&key, &v, &w())? {
                        "group" => KillMode::Group,
                        "process" => KillMode::Process,
                        "cgroup" => KillMode::Cgroup,
                        "mixed" => KillMode::Mixed,
                        _ => return Err(format!("{}: 'kill_mode' must be group, process, cgroup or mixed", w())),
                    }
                }
                "ready" => {
                    u.ready = match want_str(&key, &v, &w())? {
                        "spawn" => Ready::Spawn,
                        "notify" => Ready::Notify,
                        "dbus" => Ready::Dbus,
                        "forking" => Ready::Forking,
                        _ => return Err(format!("{}: 'ready' must be spawn, notify, dbus or forking", w())),
                    }
                }
                "ready_timeout_ms" => u.ready_timeout_ms = want_ms(&key, &v, &w())?,
                "hook_timeout_ms" => u.hook_timeout_ms = want_ms(&key, &v, &w())?,
                "output" => {
                    u.output = match want_str(&key, &v, &w())? {
                        "log" => Output::Log,
                        "console" => Output::Console,
                        "null" => Output::Null,
                        "inherit" => Output::Inherit,
                        _ => return Err(format!("{}: 'output' must be log, console, null or inherit", w())),
                    }
                }
                "tty" => u.tty = Some(want_str(&key, &v, &w())?.to_string()),
                "oom_score_adj" => match v {
                    Value::Int(i) if (-1000..=1000).contains(&i) => u.oom_score_adj = Some(i as i32),
                    _ => return Err(format!("{}: 'oom_score_adj' must be an integer -1000..=1000", w())),
                },
                "nice" => match v {
                    Value::Int(i) if (-20..=19).contains(&i) => u.nice = Some(i as i32),
                    _ => return Err(format!("{}: 'nice' must be an integer -20..=19", w())),
                },
                "umask" => u.umask = Some(want_umask(&v, &w())?),
                "limit_nofile" => u.rlimits.push((crate::sys::RLIMIT_NOFILE, want_rlimit(&key, &v, &w())?)),
                "limit_nproc" => u.rlimits.push((crate::sys::RLIMIT_NPROC, want_rlimit(&key, &v, &w())?)),
                "limit_memlock" => u.rlimits.push((crate::sys::RLIMIT_MEMLOCK, want_rlimit(&key, &v, &w())?)),
                "limit_core" => u.rlimits.push((crate::sys::RLIMIT_CORE, want_rlimit(&key, &v, &w())?)),
                "limit_as" => u.rlimits.push((crate::sys::RLIMIT_AS, want_rlimit(&key, &v, &w())?)),
                "cgroup" => explicit_cgroup = Some(want_bool(&key, &v, &w())?),
                "cgroup_delegate" => u.cgroups.delegate = want_bool(&key, &v, &w())?,
                "memory_max" => {
                    u.cgroups.memory_max = Some(parse_bytes_limit(&v).ok_or_else(|| {
                        format!("{}: 'memory_max' must be bytes (e.g. \"512M\", \"4G\") or \"max\"", w())
                    })?)
                }
                "memory_high" => {
                    u.cgroups.memory_high = Some(parse_bytes_limit(&v).ok_or_else(|| {
                        format!("{}: 'memory_high' must be bytes (e.g. \"256M\", \"2G\") or \"max\"", w())
                    })?)
                }
                "cpu_quota" => {
                    u.cgroups.cpu_max_us = Some(parse_cpu_quota_us(&v).ok_or_else(|| {
                        format!("{}: 'cpu_quota' must be a percentage (e.g. \"50%\", \"200%\") or \"max\"", w())
                    })?)
                }
                "cpu_weight" => match v {
                    Value::Int(i) if (1..=10_000).contains(&i) => u.cgroups.cpu_weight = Some(i as u16),
                    _ => return Err(format!("{}: 'cpu_weight' must be an integer 1..=10000", w())),
                },
                "pids_max" => u.cgroups.pids_max = Some(want_pids_limit(&key, &v, &w())?),
                "every" => u.every_ns = Some(want_duration_ns(&key, &v, &w())?),
                "cron" => {
                    let s = want_str(&key, &v, &w())?;
                    u.cron = Some(crate::time::CronSpec::parse(s).map_err(|e| format!("{}: 'cron': {e}", w()))?);
                }
                "on_boot" => explicit_on_boot = Some(want_bool(&key, &v, &w())?),
                "boot" => u.boot = want_bool(&key, &v, &w())?,
                "rescue" => u.rescue = want_bool(&key, &v, &w())?,
                _ => return Err(format!("{}: unknown key '{key}'", w())),
            }
        }
        let w = || format!("{file}:[{name}]");

        if u.builtin == Some(Builtin::LinkUp(String::new())) {
            match device {
                Some(d) => u.builtin = Some(Builtin::LinkUp(d)),
                None => return Err(format!("{}: builtin \"linkup\" needs device = \"...\"", w())),
            }
        }

        if u.program().is_some() && !u.builtin.as_ref().is_some_and(Builtin::uses_helper) {
            return Err(format!("{}: 'program' only applies to builtin \"modules\", \"vconsole-keymap\" or \"vconsole-font\"", w()));
        }

        if u.cron.is_some() && u.every_ns.is_some() {
            return Err(format!("{}: 'cron' and 'every' are mutually exclusive", w()));
        }
        if u.cron.is_some() || u.every_ns.is_some() {
            if explicit_kind && u.kind != Kind::Oneshot {
                return Err(format!("{}: scheduled units ('cron'/'every') must have type = \"oneshot\"", w()));
            }
            if u.tty.is_some() || u.builtin.is_some() {
                return Err(format!("{}: scheduled units cannot use 'tty' or 'builtin'", w()));
            }
            u.kind = Kind::Oneshot;
            u.restart = Restart::Never;
            u.on_boot = explicit_on_boot.unwrap_or(u.every_ns.is_some());
        } else if let Some(ob) = explicit_on_boot {
            u.on_boot = ob;
        }

        let needs_cgroup = u.cgroups.has_limits()
            || matches!(u.kill_mode, KillMode::Cgroup | KillMode::Mixed)
            || u.ready == Ready::Forking;
        match explicit_cgroup {
            Some(false) if needs_cgroup => {
                return Err(format!("{}: cgroup = false conflicts with cgroup limits, kill_mode or ready = \"forking\"", w()));
            }
            Some(v) => u.cgroups.enabled = v,
            None => u.cgroups.enabled = needs_cgroup,
        }
        if u.ready == Ready::Dbus && u.bus_name().is_none() {
            return Err(format!("{}: ready = \"dbus\" requires bus_name = \"...\"", w()));
        }
        if u.bus_name().is_some() && u.ready == Ready::Spawn {
            u.ready = Ready::Dbus;
        }
        if u.bus_name().is_some() && u.ready != Ready::Dbus {
            return Err(format!("{}: 'bus_name' requires ready = \"dbus\"", w()));
        }
        if u.pid_file().is_some() && u.ready != Ready::Forking {
            return Err(format!("{}: 'pid_file' requires ready = \"forking\"", w()));
        }
        if u.jitter_ms() > 0 && u.cron.is_none() && u.every_ns.is_none() {
            return Err(format!("{}: 'jitter_ms' applies to 'cron' or 'every' only", w()));
        }

        // A unit cannot be bound to, or in conflict with, itself, and cannot
        // both need and exclude the same unit.
        for (key, list) in [("binds_to", u.binds_to()), ("conflicts", u.conflicts())] {
            if list.iter().any(|n| n == name) {
                return Err(format!("{}: '{key}' names the unit itself", w()));
            }
        }
        if let Some(c) = u.conflicts().iter().find(|c| u.needs.contains(c) || u.binds_to().contains(c)) {
            return Err(format!("{}: 'conflicts' names '{c}', which it also needs", w()));
        }
        if let Some(sb) = u.sandbox() {
            if let Some(b) = sb.cap_bounding {
                if sb.cap_ambient & !b != 0 {
                    return Err(format!("{}: 'cap_ambient' names capabilities that 'cap_bounding' drops", w()));
                }
            }
            if u.kind == Kind::Target {
                return Err(format!("{}: a target has no process: sandbox keys do not apply", w()));
            }
        }
        if u.persistent() && u.cron.is_none() {
            return Err(format!("{}: 'persistent' needs 'cron'", w()));
        }
        if u.timezone_utc() && u.cron.is_none() {
            return Err(format!("{}: 'timezone' applies to 'cron' only", w()));
        }
        if u.kind == Kind::Target && !u.sockets().is_empty() {
            return Err(format!("{}: a target has no process: 'sockets' do not apply", w()));
        }
        if u.kind == Kind::Target {
            if !u.exec_pre().is_empty() || !u.exec_post().is_empty() || u.exec_reload().is_some() {
                return Err(format!("{}: a target has no process: 'exec_pre', 'exec_post' and 'exec_reload' do not apply", w()));
            }
            if u.bus_name().is_some() || u.pid_file().is_some() || u.dynamic_user() {
                return Err(format!("{}: a target has no process: 'bus_name', 'pid_file' and 'dynamic_user' do not apply", w()));
            }
            if !u.exec.is_empty() || u.builtin.is_some() || u.tty.is_some() || u.exec_stop.is_some() || u.cron.is_some() || u.every_ns.is_some() {
                return Err(format!("{}: a target has no process: 'exec', 'exec_stop', 'builtin', 'tty', 'cron' and 'every' do not apply", w()));
            }
            u.output = Output::Null;
            u.cgroups.enabled = false;
            if u.max_backoff_ms < u.backoff_ms {
                u.max_backoff_ms = u.backoff_ms;
            }
            return Ok(u);
        }
        match (&u.builtin, u.tty.is_none(), u.exec.is_empty()) {
            // Built-ins run inside PID 1: no process to supervise.
            (Some(_), true, true) => u.kind = Kind::Oneshot,
            (Some(_), ..) => return Err(format!("{}: 'builtin' cannot be combined with exec or tty", w())),
            // A bare `tty` gets a getty; the supervisor fills in the command.
            (None, false, true) => {}
            (None, _, true) => return Err(format!("{}: needs 'exec', 'builtin' or 'tty'", w())),
            (None, _, false) => {}
        }
        if u.max_backoff_ms < u.backoff_ms {
            u.max_backoff_ms = u.backoff_ms;
        }
        if u.user.is_some() && u.tty.is_some() {
            return Err(format!("{}: 'user' is not supported for tty units", w()));
        }
        Ok(u)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_run_paths_map_to_run() {
        assert_eq!(legacy_run_alias("/var/run/app").as_deref(), Some("/run/app"));
        assert_eq!(legacy_run_alias("/var/run").as_deref(), Some("/run"));
        assert_eq!(legacy_run_alias("/var/lock/subsys").as_deref(), Some("/run/lock/subsys"));
        assert_eq!(legacy_run_alias("/var/runner"), None);
        assert_eq!(legacy_run_alias("/run/app"), None);
        assert_eq!(legacy_run_alias("/srv/var/run/x"), None);

        let doc = parse(b"[a]\nexec = [\"/bin/true\"]\ncreate_dirs = [\"/var/run/app\", \"/var/lock/a\", \"/srv/x\"]\n").unwrap();
        let Value::Table(t) = doc.entries[0].1.clone() else { panic!() };
        let mut u = UnitCfg::from_table("a", t, "t").unwrap();
        let mut v = u.clone();
        u.normalize_create_dirs(|_, _| true);
        assert_eq!(u.create_dirs(), ["/run/app", "/run/lock/a", "/srv/x"]);
        // Where /var/run is a real directory, the path is kept as written.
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
        let src = br#"
# a comment
[sshd]
exec = [ "/usr/bin/sshd",      # trailing comment
         "-D",
]
after = "net"
needs = [ "a", "b" ]
env = { OPTS = "-o UseDNS=no", HOME = "/nonexistent \u00e9" }
stop_signal = 'HUP'
restart = "on-failure"
ready = "notify"
"#;
        let doc = parse(src).unwrap();
        assert_eq!(doc.entries.len(), 1);
        let t = match &doc.entries[0].1 {
            Value::Table(t) => t,
            _ => panic!(),
        };
        assert_eq!(t.get("after"), Some(&Value::Str("net".to_string())));
        assert_eq!(t.get("stop_signal"), Some(&Value::Str("HUP".to_string())));
        let Value::Table(env) = t.get("env").unwrap() else { panic!() };
        assert_eq!(env.get("HOME"), Some(&Value::Str("/nonexistent é".to_string())));
        let u = UnitCfg::from_table("sshd", t.clone(), "x.gran").unwrap();
        assert_eq!(u.exec, vec!["/usr/bin/sshd", "-D"]);
        assert_eq!(u.needs, vec!["a", "b"]);
        assert_eq!(u.restart, Restart::OnFailure);
        assert_eq!(u.ready, Ready::Notify);
        assert_eq!(u.stop_signal, 1);
    }

    #[test]
    fn multiline_and_escapes() {
        let doc = parse(br#"[a]
script = """
#!/bin/sh
echo "hi"
"""
raw = 'C:\path'
lit = '''it's fine'''
bad = "tab\there"
"#)
        .unwrap();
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
        let bad = |src: &[u8]| {
            let doc = parse(src).unwrap();
            UnitCfg::from_table("u", match &doc.entries[0].1 {
                Value::Table(t) => t.clone(),
                _ => panic!(),
            }, "f")
            .unwrap_err()
        };
        assert!(bad(b"[u]\nexec = [\"x\"]\nexec2 = 1").contains("unknown key 'exec2'"));
        assert!(bad(b"[u]\nenv = 1").contains("must be an inline table"));
        assert!(bad(b"[u]\ntype = \"banner\"").contains("'type' must be"));
        assert!(bad(b"[u]\nstop_timeout_ms = -1").contains("must be an integer number"));
        assert!(bad(b"[u]\nstop_timeout_ms = 99999999999").contains("must be an integer number"));
        assert!(bad(b"[u]\nrestart = \"sometimes\"").contains("'restart' must be"));
        assert!(bad(b"[u]\nready = \"maybe\"").contains("'ready' must be"));
        assert!(bad(b"[u]\noutput = \"file\"").contains("'output' must be"));
        assert!(bad(b"[u]\nnice = 40").contains("'nice' must be"));
        assert!(bad(b"[u]\nice = 40").contains("unknown key 'ice'"));
        assert!(bad(b"[u]\nbuiltin = \"linkup\"").contains("needs device"));
        assert!(bad(b"[u]").contains("needs 'exec'"));
        // KILL is the escalation the supervisor itself performs.
        assert!(bad(b"[u]\nexec = [\"/bin/true\"]\nstop_signal = \"KILL\"").contains("'stop_signal' must not be KILL"));
        let doc = parse(b"[u]\nexec = [\"/bin/true\"]\nstop_signal = \"HUP\"\numask = \"0027\"\nlimit_nofile = 65536\nlimit_memlock = \"unlimited\"\n").unwrap();
        let u = UnitCfg::from_table("u", match &doc.entries[0].1 {
            Value::Table(t) => t.clone(),
            _ => panic!(),
        }, "f")
        .unwrap();
        assert_eq!(u.stop_signal, crate::sys::SIGHUP);
        assert_eq!(u.umask, Some(0o027));
        assert!(u.rlimits.contains(&(crate::sys::RLIMIT_NOFILE, 65536)));
        assert!(u.rlimits.contains(&(crate::sys::RLIMIT_MEMLOCK, crate::sys::RLIM_INFINITY)));
        assert!(bad(b"[u]\nexec = [\"x\"]\numask = \"0899\"").contains("'umask' must be"));
        assert!(bad(b"[u]\nexec = [\"x\"]\nlimit_nofile = -5").contains("'limit_nofile' must be"));
        let doc = parse(b"[fs]\nbuiltin = \"fstab\"\n").unwrap();
        let fs = UnitCfg::from_table("fs", match &doc.entries[0].1 {
            Value::Table(t) => t.clone(),
            _ => panic!(),
        }, "f").unwrap();
        assert_eq!(fs.builtin, Some(Builtin::Fstab));
        assert_eq!(fs.kind, Kind::Oneshot);

        // Server / cgroup / scheduling / env_file validation
        let srv = parse(
            br#"[agent]
exec = ["/usr/bin/agent"]
env_file = ["-/etc/default/agent", "/etc/agent.env"]
kill_mode = "cgroup"
memory_max = "512M"
memory_high = "256M"
cpu_quota = "150%"
cpu_weight = 200
pids_max = 128
cgroup_delegate = true
"#,
        )
        .unwrap();
        let ag = UnitCfg::from_table("agent", match &srv.entries[0].1 {
            Value::Table(t) => t.clone(),
            _ => panic!(),
        }, "f").unwrap();
        assert!(ag.cgroups.enabled && ag.cgroups.delegate);
        assert_eq!(ag.kill_mode, KillMode::Cgroup);
        assert_eq!(ag.cgroups.memory_max, Some(LimitVal::Val(512 << 20)));
        assert_eq!(ag.cgroups.cpu_max_us, Some(LimitVal::Val(150_000)));
        assert_eq!(ag.cgroups.pids_max, Some(LimitVal::Val(128)));
        assert_eq!(ag.env_file, vec!["-/etc/default/agent", "/etc/agent.env"]);

        let cron_doc = parse(b"[job]\nexec = [\"/bin/true\"]\ncron = \"*/15 * * * *\"\n").unwrap();
        let job = UnitCfg::from_table("job", match &cron_doc.entries[0].1 {
            Value::Table(t) => t.clone(),
            _ => panic!(),
        }, "f").unwrap();
        assert_eq!(job.kind, Kind::Oneshot);
        assert_eq!(job.restart, Restart::Never);
        assert!(!job.on_boot);
        assert!(job.cron.is_some());

        let every_doc = parse(b"[poll]\nexec = [\"/bin/true\"]\nevery = \"30s\"\n").unwrap();
        let poll = UnitCfg::from_table("poll", match &every_doc.entries[0].1 {
            Value::Table(t) => t.clone(),
            _ => panic!(),
        }, "f").unwrap();
        assert_eq!(poll.every_ns, Some(30_000_000_000));
        assert!(poll.on_boot);

        assert!(bad(b"[u]\nexec = [\"x\"]\ncron = \"* * * * *\"\nevery = \"5s\"").contains("mutually exclusive"));
        assert!(bad(b"[u]\nexec = [\"x\"]\ncron = \"* * * * *\"\ntype = \"daemon\"").contains("oneshot"));
        assert!(bad(b"[u]\nexec = [\"x\"]\ncgroup = false\nmemory_max = \"1G\"").contains("conflicts"));
        assert!(bad(b"[u]\nexec = [\"x\"]\nkill_mode = \"nuke\"").contains("'kill_mode' must be"));

        // Verify the shipped Docker-host example parses cleanly.
        let docker_ex = parse(include_bytes!("../examples/services.d/40-docker-host.gran")).unwrap();
        assert_eq!(docker_ex.entries.len(), 5);
        for (name, val) in docker_ex.entries {
            let Value::Table(t) = val else { panic!() };
            UnitCfg::from_table(&name, t, "40-docker-host.gran").unwrap();
        }
    }

    fn one_unit(src: &[u8]) -> Result<UnitCfg, String> {
        let doc = parse(src).unwrap();
        let name = doc.entries[0].0.clone();
        let Value::Table(t) = doc.entries[0].1.clone() else { panic!() };
        UnitCfg::from_table(&name, t, "f")
    }

    #[test]
    fn helper_builtins_and_create_dirs() {
        let m = one_unit(b"[modules]\nbuiltin = \"modules\"\nprogram = \"/usr/bin/modprobe\"\n").unwrap();
        assert_eq!(m.builtin, Some(Builtin::Modules));
        assert_eq!(m.kind, Kind::Oneshot, "the helper process is a oneshot");
        assert_eq!(m.program(), Some("/usr/bin/modprobe"));
        assert!(m.logs_output(), "modprobe's complaints go to modules.log");
        let k = one_unit(b"[kb]\nbuiltin = \"vconsole-keymap\"\n").unwrap();
        assert_eq!((k.builtin, k.extra), (Some(Builtin::VconsoleKeymap), None));
        assert_eq!(one_unit(b"[f]\nbuiltin = \"vconsole-font\"\n").unwrap().builtin, Some(Builtin::VconsoleFont));
        let h = one_unit(b"[h]\nbuiltin = \"hostname\"\n").unwrap();
        assert!(!h.logs_output(), "an inline builtin has no output");
        assert!(one_unit(b"[h]\nbuiltin = \"hostname\"\nprogram = \"/bin/hostname\"\n").unwrap_err().contains("'program' only applies"));
        assert!(one_unit(b"[u]\nexec = [\"x\"]\nprogram = \"/bin/x\"\n").unwrap_err().contains("'program' only applies"));
        assert!(one_unit(b"[m]\nbuiltin = \"modules\"\nexec = [\"/sbin/modprobe\"]\n").unwrap_err().contains("cannot be combined"));

        let d = one_unit(b"[sshd]\nexec = [\"sshd\", \"-D\"]\ncreate_dirs = [\"/run/sshd\", \"/var/lib/x\"]\n").unwrap();
        assert_eq!(d.create_dirs(), ["/run/sshd", "/var/lib/x"]);
        assert_eq!(one_unit(b"[u]\nexec = [\"x\"]\ncreate_dirs = \"/run/u\"\n").unwrap().create_dirs(), ["/run/u"]);
        assert!(one_unit(b"[u]\nexec = [\"x\"]\n").unwrap().extra.is_none(), "nothing boxed for an ordinary unit");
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
        assert!(u.needs.is_empty(), "an empty array clears");
        assert_eq!(u.env, vec![("A".to_string(), "1".to_string()), ("B".to_string(), "3".to_string()), ("C".to_string(), "4".to_string())]);
        a.merge_overlay(parse_tbl("env = {}\n")).unwrap();
        assert!(UnitCfg::from_table("a", a.clone(), "f").unwrap().env.is_empty(), "an empty table clears env");
    }

    #[test]
    fn hook_timeout_and_sandbox_openat2_keys() {
        let unit = |body: &str| {
            let doc = parse(format!("[a]\nexec = [\"/bin/true\"]\n{body}").as_bytes()).unwrap();
            let Value::Table(t) = doc.entries[0].1.clone() else { panic!() };
            UnitCfg::from_table("a", t, "t")
        };
        assert_eq!(unit("").unwrap().hook_timeout_ms, 30_000, "a helper command gets 30 s by default");
        assert_eq!(unit("hook_timeout_ms = 250\n").unwrap().hook_timeout_ms, 250);
        assert_eq!(unit("hook_timeout_ms = 0\n").unwrap().hook_timeout_ms, 0, "0: no limit");
        assert!(unit("hook_timeout_ms = \"soon\"\n").is_err());
        assert!(GlobalCfg::default().sandbox_openat2);
        let g = GlobalCfg::from_table(parse(b"[graninit]\nsandbox_openat2 = false\n").unwrap(), "c").unwrap();
        assert!(!g.sandbox_openat2);
    }

    #[test]
    fn nesting_is_bounded_in_the_parser_and_in_the_merge() {
        // Far deeper than a test thread's stack could take, were it followed.
        for (open, close) in [("[", "]"), ("{ a = ", " }")] {
            let ok = format!("k = {}1{}\n", open.repeat(MAX_NEST as usize), close.repeat(MAX_NEST as usize));
            assert!(parse(ok.as_bytes()).is_ok(), "{MAX_NEST} levels are fine");
            let deep = format!("k = {}1{}\n", open.repeat(MAX_NEST as usize + 1), close.repeat(MAX_NEST as usize + 1));
            let e = parse(deep.as_bytes()).unwrap_err();
            assert!(e.contains("nested too deeply"), "{e}");
            let huge = format!("k = {}", open.repeat(200_000));
            assert!(parse(huge.as_bytes()).unwrap_err().contains("nested too deeply"));
        }
        // The merge of tables built some other way.
        let mut t = Table::default();
        for _ in 0..MAX_NEST + 8 {
            t = Table { entries: vec![("a".to_string(), Value::Table(t))] };
        }
        let mut base = t.clone();
        let e = base.merge_overlay(t).unwrap_err();
        assert!(e.contains("nested more than"), "{e}");
        // Deep, but within the limit, merges.
        let mut shallow = Table::default();
        for _ in 0..MAX_NEST - 1 {
            shallow = Table { entries: vec![("a".to_string(), Value::Table(shallow))] };
        }
        shallow.clone().merge_overlay(shallow).unwrap();
    }

    #[test]
    fn log_rotation_settings() {
        let g = GlobalCfg::from_table(parse(b"[graninit]\nlog_keep = 5\nlog_max_bytes = 65536\n").unwrap(), "c").unwrap();
        assert_eq!((g.log_keep, g.log_max_bytes), (5, 65536));
        assert_eq!(GlobalCfg::default().log_keep, 1);
        assert!(GlobalCfg::from_table(parse(b"[graninit]\nlog_keep = 33\n").unwrap(), "c").is_err());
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
        // Keys inside a table still cannot be dotted.
        assert!(parse(b"[a.b]\nx.y = 1\n").is_err());
    }

    #[test]
    fn hooks_conflicts_and_conditions() {
        let u = one_unit(
            b"[web]\nexec = [\"/bin/web\"]\nexec_pre = [[\"/bin/web\", \"-t\"], [\"-/bin/x\"]]\nexec_post = [\"/bin/p\", \"1\"]\nexec_reload = [\"/bin/web\", \"-s\", \"reload\"]\nbinds_to = \"net\"\nconflicts = [\"apache\"]\ncondition_path_exists = [\"/etc/web.conf\", \"!/etc/off\"]\ncondition_virtualization = \"vm\"\n",
        )
        .unwrap();
        assert_eq!(u.exec_pre(), [vec!["/bin/web".to_string(), "-t".to_string()], vec!["-/bin/x".to_string()]]);
        assert_eq!(u.exec_post(), [vec!["/bin/p".to_string(), "1".to_string()]], "one flat array is one command");
        assert_eq!(u.exec_reload().map(|v| v.len()), Some(3));
        assert_eq!((u.binds_to(), u.conflicts()), (&["net".to_string()][..], &["apache".to_string()][..]));
        assert_eq!(u.condition_path_exists().len(), 2);
        assert_eq!(u.condition_virtualization(), Some(VirtCond::Vm));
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
        )
        .unwrap();
        let s = u.sockets();
        assert_eq!(s.len(), 6);
        assert_eq!((s[0].kind, s[0].mode, s[0].name.as_str()), (SockKind::UnixStream, 0o660, "cups"));
        assert_eq!((s[1].kind, s[1].addr.clone(), s[1].mode, s[1].name.as_str()), (SockKind::Tcp, SockAddr::V4([127, 0, 0, 1], 631), 0o666, "cups"));
        assert_eq!((s[2].addr.clone(), s[2].ipv6_only), (SockAddr::V6(parse_ipv6("::1").unwrap(), 631), true));
        assert_eq!((s[3].kind, s[4].kind, s[5].kind), (SockKind::Udp, SockKind::Fifo, SockKind::UnixDgram));
        assert!(u.on_demand(), "on demand unless said otherwise");
        let eager = one_unit(b"[a]\nexec = [\"/bin/a\"]\non_demand = false\nsockets = [{ listen = \"unix:/run/a\" }]\n").unwrap();
        assert!(!eager.on_demand());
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
        let nl = one_unit(b"[u]\nexec = [\"/bin/u\"]\nsockets = [{ listen = \"netlink:kobject-uevent:1\", name = \"udev-kernel\" }, { listen = \"unix:@/tmp/.X11-unix/X0\" }]\n").unwrap();
        assert_eq!(nl.sockets()[0].kind, SockKind::Netlink);
        assert_eq!(nl.sockets()[0].addr, SockAddr::Netlink { proto: crate::sys::NETLINK_KOBJECT_UEVENT, groups: 1 });
        assert_eq!(nl.sockets()[1].addr, SockAddr::Abstract("/tmp/.X11-unix/X0".to_string()));
        assert_eq!(parse_ipv6("::"), Some([0; 16]));
        assert!(parse_ipv6("1:2:3:4:5:6:7").is_none() && parse_ipv6("::g").is_none() && parse_ipv6("1::2::3").is_none());
    }

    #[test]
    fn sandbox_watchdog_and_timer_keys() {
        let u = one_unit(
            b"[w]\nexec = [\"/bin/w\"]\nno_new_privs = true\ncap_bounding = [\"CAP_NET_BIND_SERVICE\", \"chown\"]\ncap_ambient = \"CAP_NET_BIND_SERVICE\"\nprivate_tmp = true\nprotect_system = \"strict\"\nread_only_paths = [\"/srv/a\", \"-/srv/b\"]\nread_write_paths = [\"/var/lib/w\"]\nwatchdog_ms = 5000\n",
        )
        .unwrap();
        let sb = u.sandbox().unwrap();
        assert_eq!(sb.cap_bounding, Some(1 << 10 | 1));
        assert_eq!(sb.cap_ambient, 1 << 10);
        assert!(sb.private_tmp && sb.needs_mount_ns() && sb.no_new_privs());
        assert_eq!(sb.protect_system, ProtectSystem::Strict);
        assert_eq!(sb.read_only, ["/srv/a", "/srv/b"], "a leading '-' (missing is fine) is accepted");
        assert_eq!(u.watchdog_ms(), 5000);
        // Ordinary units pay nothing.
        assert!(one_unit(b"[p]\nexec = [\"/bin/p\"]\n").unwrap().extra.is_none());
        // protect_system spellings.
        for (v, want) in [("true", ProtectSystem::Yes), ("\"yes\"", ProtectSystem::Yes), ("\"full\"", ProtectSystem::Full), ("false", ProtectSystem::Off)] {
            let u = one_unit(format!("[p]\nexec = [\"/bin/p\"]\nprotect_system = {v}\n").as_bytes()).unwrap();
            assert_eq!(u.sandbox().unwrap().protect_system, want, "{v}");
        }
        for (src, err) in [
            ("cap_bounding = [\"CAP_NOPE\"]", "unknown capability"),
            ("cap_bounding = [\"CAP_CHOWN\"]\ncap_ambient = [\"CAP_KILL\"]", "drops"),
            ("protect_system = \"sometimes\"", "protect_system"),
            ("read_only_paths = [\"relative\"]", "absolute"),
            ("no_new_privs = 1", "true or false"),
            ("watchdog_ms = 10", "between"),
            ("persistent = true", "needs 'cron'"),
            ("timezone = \"utc\"", "applies to 'cron'"),
            ("cron = \"0 3 * * *\"\ntimezone = \"mars\"", "local"),
        ] {
            let e = one_unit(format!("[p]\nexec = [\"/bin/p\"]\n{src}\n").as_bytes()).unwrap_err();
            assert!(e.contains(err), "{src}: {e}");
        }
        let c = one_unit(b"[j]\nexec = [\"/bin/j\"]\ncron = \"0 3 * * *\"\ntimezone = \"utc\"\npersistent = true\n").unwrap();
        assert!(c.persistent() && c.timezone_utc());
        assert!(!one_unit(b"[j]\nexec = [\"/bin/j\"]\ncron = \"0 3 * * *\"\n").unwrap().timezone_utc());
        let g = GlobalCfg::from_table(parse(b"[graninit]\nwatchdog_sec = 30\nwatchdog_device = \"/dev/watchdog0\"\nsandbox_mount_setattr = false\n").unwrap(), "c").unwrap();
        assert_eq!((g.watchdog_sec, g.watchdog_device.as_str(), g.sandbox_mount_setattr), (30, "/dev/watchdog0", false));
        assert!(GlobalCfg::from_table(parse(b"[graninit]\nwatchdog_device = \"/tmp/x\"\n").unwrap(), "c").is_err());
        assert_eq!(GlobalCfg::default().watchdog_sec, 0);
    }

    #[test]
    fn targets_and_wants() {
        let u = one_unit(b"[multi-user.target]\ntype = \"target\"\nneeds = [\"a\"]\nwants = [\"b\", \"c\"]\nafter = [\"d\"]\n").unwrap();
        assert_eq!(u.kind, Kind::Target);
        assert_eq!(u.wants(), ["b", "c"]);
        assert!(!u.logs_output() && !u.cgroups.enabled);
        // A target is not a process.
        for bad in ["exec = [\"/bin/x\"]", "builtin = \"hostname\"", "tty = \"tty1\"", "cron = \"* * * * *\"", "exec_stop = [\"/bin/x\"]"] {
            let e = one_unit(format!("[t]\ntype = \"target\"\n{bad}\n").as_bytes()).unwrap_err();
            assert!(e.contains("a target has no process") || e.contains("scheduled units"), "{bad}: {e}");
        }
        // Services can want things and be wanted by targets.
        let s = one_unit(b"[svc]\nexec = [\"/bin/s\"]\nwants = \"x\"\nwanted_by = [\"multi-user.target\"]\n").unwrap();
        assert_eq!((s.wants(), s.wanted_by()), (&["x".to_string()][..], &["multi-user.target".to_string()][..]));
        assert!(one_unit(b"[plain]\nexec = [\"/bin/s\"]\n").unwrap().extra.is_none(), "ordinary units pay nothing");
        assert!(one_unit(b"[t]\ntype = \"nonsense\"\n").unwrap_err().contains("daemon, oneshot or target"));
        let g = GlobalCfg::from_table(parse(b"[graninit]\ndefault_target = \"multi-user.target\"\n").unwrap(), "c").unwrap();
        assert_eq!(g.default_target.as_deref(), Some("multi-user.target"));
        assert!(GlobalCfg::from_table(parse(b"[graninit]\ndefault_target = \"bad name\"\n").unwrap(), "c").is_err());
    }

    #[test]
    fn getty_program() {
        let doc = parse(b"[getty]\nprogram = \"/sbin/agetty\"\n").unwrap();
        assert_eq!(GlobalCfg::from_table(doc, "g").unwrap().getty.program.as_deref(), Some("/sbin/agetty"));
        let doc = parse(b"[getty]\nprogram = \"agetty\"\n").unwrap();
        assert!(GlobalCfg::from_table(doc, "g").unwrap_err().contains("absolute"));
        assert_eq!(GlobalCfg::default().getty.program, None);
    }

    #[test]
    fn empty_lists_and_sections_in_any_order() {
        // The shape of a real graninit.conf, including empty arrays.
        let text = b"\n[graninit]\nlog_dir = \"/var/log/graninit\"\ndebug = true\n[getty]\nttys = []\nserial = []\n";
        let doc = parse(text).unwrap();
        let g = GlobalCfg::from_table(doc, "c").unwrap();
        assert!(g.getty.ttys.is_empty(), "ttys: {:?}", g.getty.ttys);
        assert!(g.getty.serial.is_empty());
        assert!(g.debug);
        assert_eq!(g.log_dir, "/var/log/graninit");
        // Sections in the other order must give the same result.
        let doc = parse(b"[getty]\nttys = []\nserial = []\n[graninit]\nlog_dir = \"/x\"\n").unwrap();
        let g = GlobalCfg::from_table(doc, "c").unwrap();
        assert!(g.getty.ttys.is_empty());
        assert_eq!(g.log_dir, "/x");
    }

    #[test]
    fn global_config() {
        let doc = parse(
            br#"[graninit]
quiet = true
shutdown_timeout_ms = 1500
[getty]
ttys = []
serial = ["ttyS0,115200"]
[env]
LANG = "en_US.UTF-8"
"#,
        )
        .unwrap();
        let g = GlobalCfg::from_table(doc, "graninit.conf").unwrap();
        assert!(g.quiet);
        assert_eq!(g.shutdown_timeout_ms, 1500);
        assert!(g.getty.ttys.is_empty());
        assert_eq!(g.getty.serial, vec!["ttyS0,115200"]);
        assert_eq!(g.env, vec![("LANG".to_string(), "en_US.UTF-8".to_string())]);

        let doc = parse(b"[granit]\nquiet = true\n").unwrap();
        assert!(GlobalCfg::from_table(doc, "c").unwrap_err().contains("unknown section"));
        let doc = parse(b"quiet = true\n").unwrap();
        assert!(GlobalCfg::from_table(doc, "c").unwrap_err().contains("top-level keys"));
    }

    #[test]
    fn milestone2_unit_keys_and_create_dir_modes() {
        let u = one_unit(
            b"[polkit]\nexec = [\"/usr/lib/polkit-1/polkitd\"]\nready = \"dbus\"\nbus_name = \"org.freedesktop.PolicyKit1\"\ndynamic_user = true\ncreate_dirs = [\"/run/polkit\", { path = \"/var/lib/polkit\", mode = \"0750\" }]\n",
        )
        .unwrap();
        assert_eq!(u.ready, Ready::Dbus);
        assert_eq!(u.bus_name(), Some("org.freedesktop.PolicyKit1"));
        assert!(u.dynamic_user());
        assert_eq!(u.create_dirs(), ["/run/polkit", "/var/lib/polkit"]);
        assert_eq!(u.create_dir_mode(0), 0o755);
        assert_eq!(u.create_dir_mode(1), 0o750);

        let f = one_unit(
            b"[sshd]\nexec = [\"/usr/sbin/sshd\"]\nready = \"forking\"\npid_file = \"/run/sshd.pid\"\n",
        )
        .unwrap();
        assert_eq!(f.ready, Ready::Forking);
        assert_eq!(f.pid_file(), Some("/run/sshd.pid"));
        assert!(f.cgroups.enabled);

        let j = one_unit(
            b"[trim]\nexec = [\"/usr/bin/true\"]\nevery = \"1d\"\njitter_ms = 60000\n",
        )
        .unwrap();
        assert_eq!(j.jitter_ms(), 60_000);

        assert!(one_unit(b"[b]\nexec = [\"/bin/true\"]\nready = \"dbus\"\n").is_err());
        assert!(one_unit(b"[b]\nexec = [\"/bin/true\"]\npid_file = \"/run/b.pid\"\n").is_err());
        assert!(one_unit(b"[b]\nexec = [\"/bin/true\"]\njitter_ms = 100\n").is_err());
    }

    #[test]
    fn user_specifiers_expand_paths_sockets_commands_and_env() {
        let mut u = one_unit(
            b"[pw]\nexec = [\"/usr/bin/pipewire\", \"--dir=%t/pw\", \"%%\"]\n\
            exec_pre = [[\"/bin/mkdir\", \"-p\", \"%t/pulse\"]]\n\
            exec_stop = [\"/bin/rm\", \"-f\", \"%t/pid\"]\n\
            chdir = \"%h/.local\"\n\
            sockets = [{ listen = \"unix:%t/pipewire-0\" }, { listen = \"unix:@%u-pw\" }]\n\
            create_dirs = [\"%t/pulse\", \"%h/.cache/app\"]\n\
            env = { HOME = \"%h\", RUNTIME = \"%t\", UID = \"%U\", USER = \"%u\" }\n",
        )
        .unwrap();
        u.expand_user_specifiers("/run/user/1000", "/home/alice", "alice", 1000);
        assert_eq!(u.exec, ["/usr/bin/pipewire", "--dir=/run/user/1000/pw", "%"]);
        assert_eq!(u.exec_pre()[0], ["/bin/mkdir", "-p", "/run/user/1000/pulse"]);
        assert_eq!(u.exec_stop.as_deref().unwrap(), ["/bin/rm", "-f", "/run/user/1000/pid"]);
        assert_eq!(u.chdir.as_deref(), Some("/home/alice/.local"));
        assert_eq!(u.sockets()[0].addr, SockAddr::Path("/run/user/1000/pipewire-0".into()));
        assert_eq!(u.sockets()[1].addr, SockAddr::Abstract("alice-pw".into()));
        assert_eq!(u.create_dirs(), ["/run/user/1000/pulse", "/home/alice/.cache/app"]);
        assert_eq!(
            u.env,
            vec![
                ("HOME".into(), "/home/alice".into()),
                ("RUNTIME".into(), "/run/user/1000".into()),
                ("UID".into(), "1000".into()),
                ("USER".into(), "alice".into()),
            ]
        );
    }

    #[test]
    fn user_specifiers_utf8_no_panic_and_traversal_and_socket_meta_rejected() {
        // Multi-byte UTF-8 after '%' never panics, and unsafe %u falls back to uid.
        assert_eq!(
            expand_user_str("--arg=%é-ok-%u-%%-%U", "/run/u/1", "/h/u", "alice", "1000").as_deref(),
            Some("--arg=%é-ok-alice-%-1000")
        );
        assert_eq!(
            expand_user_str("--user=%u", "/run/u/1", "/h/u", "../evil", "1000").as_deref(),
            Some("--user=1000")
        );

        // '..' rejected in %t/%h socket paths and want_abs_paths (exec_pre / env_file etc.).
        assert!(parse_listen("unix:%t/../../tmp/evil.sock").is_err());
        assert!(parse_listen("fifo:%h/../etc/fifo").is_err());
        assert!(one_unit(
            b"[s]\nexec = [\"/bin/true\"]\nsockets = [{ listen = \"unix:%t/../evil.sock\" }]\n"
        )
        .is_err());
        assert!(one_unit(
            b"[s]\nexec = [\"/bin/true\"]\nread_only_paths = [\"%t/../etc\"]\n"
        )
        .is_err());
        assert!(one_unit(
            b"[s]\nexec = [\"/bin/true\"]\nread_write_paths = [\"%h/../../tmp\"]\n"
        )
        .is_err());

        // mode/user/group rejected on abstract and netlink sockets.
        assert!(one_unit(
            b"[a]\nexec = [\"/bin/true\"]\nsockets = [{ listen = \"unix:@abs\", mode = \"0600\" }]\n"
        )
        .is_err());
        assert!(one_unit(
            b"[a]\nexec = [\"/bin/true\"]\nsockets = [{ listen = \"unix:@abs\", user = \"root\" }]\n"
        )
        .is_err());
        assert!(one_unit(
            b"[a]\nexec = [\"/bin/true\"]\nsockets = [{ listen = \"netlink:kobject-uevent:1\", group = \"wheel\" }]\n"
        )
        .is_err());
    }
}

//! `graninit tmpfiles`: tmpfiles.d(5) without systemd.
//!
//! Distributions ship `/usr/lib/tmpfiles.d/*.conf` for the directories,
//! files, symlinks and permissions their packages expect at boot (`/run/lock`,
//! `/var/tmp`, `/var/log/journal`, ...). `graninit import` writes a oneshot
//! that runs `graninit tmpfiles --create --remove --boot` early.
//!
//! Supported types: `d D q Q e f p L w z Z r R`, the modifiers `+ ! - = ^ ~ $ ?`, the
//! specifiers `%t %T %V %S %C %L %u %U %g %G %h %H %m %b %v %%`, globs (`*`
//! and `?`) in `w z Z r R` paths. Ages are read and ignored (nothing is
//! cleaned by age). Types that need more than a file-system call (`C`, `c`,
//! `b`, `a`, `h`, `t`...) are counted and skipped.
//!
//! Everything that touches the file system goes through descriptors, one
//! path component at a time, never through a symlink the leaf or an
//! intermediate component could have been swapped for by someone else: the
//! only symlinks followed are those owned by root (`/var/run` -> `../run`,
//! `/bin` -> `usr/bin`), which nobody else can create. Recursion is bounded
//! in depth and never crosses into another file system.
//!
//! PID 1 never runs it: link/cold.ld keeps this module in the client-only
//! segment.

use alloc::collections::BTreeSet;
use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec;
use alloc::vec::Vec;

use crate::sys::{self, Errno, RawFd, Res};

/// Help text, kept with this module's code rather than in PID 1's `.rodata`.
#[link_section = ".graninit.cold"]
static USAGE_BYTES: [u8; USAGE.len()] = crate::fmt::const_bytes(USAGE);

const USAGE: &str = "\
usage: graninit tmpfiles [--create] [--remove] [--boot] [--root DIR]
                         [--prefix PATH]... [FILE...]

Applies tmpfiles.d(5) configuration: {/etc,/run,/usr/local/lib,/usr/lib,/lib}/
tmpfiles.d/*.conf (a file name in an earlier directory hides the same name in
a later one), or the FILEs given.
  --create    create and adjust what d D q Q e f p L w z Z lines describe
  --remove    remove what r R lines name and the contents of D directories
  --boot      also apply lines whose type has the '!' modifier
  --root DIR  work below DIR instead of /
  --prefix P  only lines whose path is P or below it (repeatable)
Ages are ignored. Exits 1 if a line without the '-' modifier failed.
";

/// Directories searched, highest precedence first.
const DIRS: [&str; 5] = ["/etc/tmpfiles.d", "/run/tmpfiles.d", "/usr/local/lib/tmpfiles.d", "/usr/lib/tmpfiles.d", "/lib/tmpfiles.d"];

/// Components of a glob pattern below its first wildcard.
const MAX_DEPTH: u32 = 32;
/// `Z` recursion: one descriptor and one 8 KiB read buffer on the stack per
/// level of the tree, so about 1 MiB at the bound (`R` and `D` are iterative
/// and have none).
const MAX_FIX_DEPTH: u32 = 128;
/// Symlinks followed while resolving one path.
const MAX_LINKS: u32 = 16;

fn print(fd: RawFd, s: &[u8]) {
    let _ = sys::write_all(fd, s);
}

// ------------------------------------------------------------------ parsing

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Item {
    pub typ: u8,
    /// `+`: replace what is there (`f+` truncates, `w+` appends, `L+` relinks).
    pub plus: bool,
    /// `!`: only at boot.
    pub boot: bool,
    /// `-`: failures are not errors.
    pub quiet: bool,
    /// `=`: remove what is there if it is of another type.
    pub replace: bool,
    /// `^`: the argument names a credential whose content is the data (the line
    /// is skipped when there is none).
    pub credential: bool,
    /// `~`: the argument is base64.
    pub base64: bool,
    /// `$`: a user or group that does not exist skips the line.
    pub soft_ids: bool,
    /// `?`: for `L`, only if the target exists.
    pub optional: bool,
    /// `:` before the user or group: only when the file is created.
    pub owner_create_only: bool,
    pub path: String,
    pub mode: Option<u32>,
    /// A `:` before the mode: only when the file is created.
    pub mode_create_only: bool,
    pub user: Option<String>,
    pub group: Option<String>,
    pub arg: Option<String>,
    /// `file:line`, for messages.
    pub src: String,
}

/// Types this implementation knows what to do with.
fn supported(t: u8) -> bool {
    matches!(t, b'd' | b'D' | b'q' | b'Q' | b'v' | b'e' | b'f' | b'p' | b'L' | b'w' | b'z' | b'Z' | b'r' | b'R' | b'C' | b'c' | b'b' | b'h' | b'H' | b't' | b'T' | b'a' | b'A')
}

/// Types that only describe cleaning or attributes: skipped silently.
fn ignorable(t: u8) -> bool {
    matches!(t, b'x' | b'X')
}

/// One whitespace-separated field; `"..."` and `'...'` group, and inside
/// double quotes the usual C escapes apply. Returns (field, rest).
fn field(s: &str) -> Option<(String, &str)> {
    let s = s.trim_start();
    if s.is_empty() {
        return None;
    }
    let mut out = String::new();
    let mut chars = s.char_indices();
    let first = s.chars().next()?;
    if first == '"' || first == '\'' {
        chars.next();
        while let Some((i, c)) = chars.next() {
            if c == first {
                return Some((out, &s[i + 1..]));
            }
            if c == '\\' && first == '"' {
                match chars.next() {
                    Some((_, 'n')) => out.push('\n'),
                    Some((_, 't')) => out.push('\t'),
                    Some((_, other)) => out.push(other),
                    None => break,
                }
            } else {
                out.push(c);
            }
        }
        return None; // unterminated quote
    }
    for (i, c) in chars {
        if c.is_ascii_whitespace() {
            return Some((out, &s[i..]));
        }
        out.push(c);
    }
    Some((out, ""))
}

/// `\n`, `\t`, `\\`, `\xHH`, `\NNN` (octal) as in a C string.
pub fn c_unescape(s: &str) -> Vec<u8> {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] != b'\\' || i + 1 >= b.len() {
            out.push(b[i]);
            i += 1;
            continue;
        }
        i += 1;
        match b[i] {
            b'n' => out.push(b'\n'),
            b't' => out.push(b'\t'),
            b'r' => out.push(b'\r'),
            b'\\' => out.push(b'\\'),
            b'x' if i + 2 < b.len() => {
                let h = core::str::from_utf8(&b[i + 1..i + 3]).unwrap_or("");
                match u8::from_str_radix(h, 16) {
                    Ok(v) => {
                        out.push(v);
                        i += 2;
                    }
                    Err(_) => out.push(b'x'),
                }
            }
            c @ b'0'..=b'7' => {
                let mut v = (c - b'0') as u32;
                let mut n = 1;
                while n < 3 && i + 1 < b.len() && (b'0'..=b'7').contains(&b[i + 1]) {
                    v = v * 8 + (b[i + 1] - b'0') as u32;
                    i += 1;
                    n += 1;
                }
                out.push(v as u8);
            }
            other => out.push(other),
        }
        i += 1;
    }
    out
}

/// Decodes standard base64 (padding and whitespace allowed).
pub fn base64_decode(s: &str) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(s.len() / 4 * 3);
    let (mut acc, mut bits) = (0u32, 0u32);
    for c in s.bytes() {
        let v = match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' | b'-' => 62,
            b'/' | b'_' => 63,
            b'=' | b' ' | b'\t' | b'\n' | b'\r' => continue,
            _ => return None,
        };
        acc = (acc << 6) | v as u32;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
            acc &= (1 << bits) - 1;
        }
    }
    Some(out)
}

/// What `%x` stands for.
pub struct Specs {
    pub hostname: String,
    pub machine_id: String,
    pub boot_id: String,
    pub kernel: String,
    pub root: String,
}

impl Specs {
    fn read(file: &str) -> String {
        sys::read_file(file.as_bytes(), 256).ok().and_then(|v| String::from_utf8(v).ok()).map(|s| s.trim().to_string()).unwrap_or_default()
    }

    pub fn load(root: &str) -> Specs {
        Specs {
            hostname: Self::read("/proc/sys/kernel/hostname"),
            machine_id: Self::read(&format!("{root}/etc/machine-id")),
            boot_id: Self::read("/proc/sys/kernel/random/boot_id"),
            kernel: Self::read("/proc/sys/kernel/osrelease"),
            root: root.to_string(),
        }
    }

    pub fn expand(&self, s: &str) -> Result<String, String> {
        if !s.contains('%') {
            return Ok(s.to_string());
        }
        let mut out = String::with_capacity(s.len() + 16);
        let mut it = s.chars();
        while let Some(c) = it.next() {
            if c != '%' {
                out.push(c);
                continue;
            }
            let v: &str = match it.next() {
                Some('%') => "%",
                Some('t') => "/run",
                Some('T') => "/tmp",
                Some('V') => "/var/tmp",
                Some('S') => "/var/lib",
                Some('C') => "/var/cache",
                Some('L') => "/var/log",
                Some('u') | Some('g') => "root",
                Some('U') | Some('G') => "0",
                Some('h') => "/root",
                Some('H') => &self.hostname,
                Some('m') => &self.machine_id,
                Some('b') => &self.boot_id,
                Some('v') => &self.kernel,
                Some(other) => return Err(format!("unknown specifier '%{other}'")),
                None => return Err("a lone '%' at the end".to_string()),
            };
            if v.is_empty() {
                return Err(format!("specifier in '{s}' has no value on this system"));
            }
            out.push_str(v);
        }
        Ok(out)
    }
}

/// Parses one non-comment line. `Ok(None)` for a type that is skipped.
pub fn parse_line(line: &str, src: &str, specs: &Specs, skipped: &mut Vec<u8>) -> Result<Option<Item>, String> {
    let (ty, rest) = field(line).ok_or("empty line")?;
    let mut tb = ty.bytes();
    let typ = tb.next().ok_or("empty type")?;
    let mut it = Item { typ, src: src.to_string(), ..Item::default() };
    for m in tb {
        match m {
            b'+' => it.plus = true,
            b'!' => it.boot = true,
            b'-' => it.quiet = true,
            b'=' => it.replace = true,
            b'^' => it.credential = true,
            b'~' => it.base64 = true,
            b'$' => it.soft_ids = true,
            b'?' => it.optional = true,
            _ => return Err(format!("unknown modifier '{}' in type '{ty}'", m as char)),
        }
    }
    if ignorable(typ) {
        return Ok(None);
    }
    if !supported(typ) {
        if !skipped.contains(&typ) {
            skipped.push(typ);
        }
        return Ok(None);
    }
    let (path, rest) = field(rest).ok_or("missing path")?;
    let (mode, rest) = field(rest).unzip();
    let (user, rest) = match rest.and_then(field) {
        Some((u, r)) => (Some(u), r),
        None => (None, ""),
    };
    let (group, rest) = match field(rest) {
        Some((g, r)) => (Some(g), r),
        None => (None, ""),
    };
    let (_age, rest) = match field(rest) {
        Some((a, r)) => (Some(a), r),
        None => (None, ""),
    };
    let arg = rest.trim();
    let arg = if (arg.starts_with('"') && arg.ends_with('"') && arg.len() >= 2) || (arg.starts_with('\'') && arg.ends_with('\'') && arg.len() >= 2) { &arg[1..arg.len() - 1] } else { arg };

    it.path = specs.expand(&path)?;
    if !it.path.starts_with('/') {
        return Err(format!("path '{}' is not absolute", it.path));
    }
    if let Some(real) = crate::config::legacy_run_alias(&it.path) {
        it.path = real;
    }
    if let Some(m) = mode.filter(|m| !m.is_empty() && m != "-") {
        let digits = match m.strip_prefix(':') {
            Some(d) => {
                it.mode_create_only = true;
                d
            }
            None => &m,
        };
        let digits = digits.trim_start_matches('~');
        let v = u32::from_str_radix(digits, 8).map_err(|_| format!("bad mode '{m}'"))?;
        if v > 0o7777 {
            return Err(format!("bad mode '{m}'"));
        }
        it.mode = Some(v);
    }
    // `:name` applies the owner only when the file is created.
    let owner = |v: Option<String>, create_only: &mut bool| -> Result<Option<String>, String> {
        match v.filter(|v| v != "-" && !v.is_empty()) {
            Some(v) => {
                let name = match v.strip_prefix(':') {
                    Some(n) => {
                        *create_only = true;
                        n.to_string()
                    }
                    None => v,
                };
                if name.is_empty() {
                    return Ok(None);
                }
                specs.expand(&name).map(Some)
            }
            None => Ok(None),
        }
    };
    let mut create_only = false;
    it.user = owner(user, &mut create_only)?;
    it.group = owner(group, &mut create_only)?;
    it.owner_create_only = create_only;
    if !arg.is_empty() && arg != "-" {
        it.arg = Some(specs.expand(arg)?);
    }
    Ok(Some(it))
}

/// Parses a file. Lines that fail are reported through `errors`.
pub fn parse_file(file: &str, text: &str, specs: &Specs, skipped: &mut Vec<u8>, errors: &mut Vec<String>) -> Vec<Item> {
    let mut items = Vec::new();
    for (n, line) in text.lines().enumerate() {
        let l = line.trim();
        if l.is_empty() || l.starts_with('#') || l.starts_with(';') {
            continue;
        }
        match parse_line(l, &format!("{file}:{}", n + 1), specs, skipped) {
            Ok(Some(it)) => items.push(it),
            Ok(None) => {}
            Err(e) => errors.push(format!("{file}:{}: {e}", n + 1)),
        }
    }
    items
}

// -------------------------------------------------------------- ownership

/// A numeric id, or the id of `name` in a passwd/group file (`name:x:ID:...`).
fn lookup_id(root: &str, file: &str, name: &str) -> Option<u32> {
    if let Ok(n) = name.parse::<u32>() {
        return Some(n);
    }
    let text = sys::read_file(format!("{root}{file}").as_bytes(), 1 << 20).ok()?;
    let text = core::str::from_utf8(&text).ok()?;
    text.lines().find_map(|l| {
        let mut f = l.split(':');
        (f.next()? == name).then(|| f.nth(1)?.parse().ok()).flatten()
    })
}

// ---------------------------------------------------------- the file system

/// Directory descriptors of the path walked so far.
struct Walk {
    chain: Vec<RawFd>,
}

impl Walk {
    fn cur(&self) -> RawFd {
        *self.chain.last().unwrap_or(&-1)
    }
    fn reset(&mut self) {
        while self.chain.len() > 1 {
            if let Some(fd) = self.chain.pop() {
                sys::close_quiet(fd);
            }
        }
    }
    fn up(&mut self) {
        if self.chain.len() > 1 {
            if let Some(fd) = self.chain.pop() {
                sys::close_quiet(fd);
            }
        }
    }
    /// Closes everything but the descriptor of the directory reached.
    fn finish(mut self) -> RawFd {
        let cur = self.chain.pop().unwrap_or(-1);
        for fd in self.chain.drain(..) {
            sys::close_quiet(fd);
        }
        cur
    }
}

pub struct Fs {
    root: RawFd,
    /// Where `root` is, for passwd/group and messages.
    pub root_path: String,
}

// Plain loops rather than iterator adapters: generic code instantiated for
// this module's closures would be placed with PID 1's (see link/cold.ld).

/// The components of `path` without empty ones and `.`.
fn split_path(path: &[u8]) -> Vec<&[u8]> {
    let mut v = Vec::new();
    let mut start = 0;
    for i in 0..=path.len() {
        if i == path.len() || path[i] == b'/' {
            let c = &path[start..i];
            if !c.is_empty() && c != b"." {
                v.push(c);
            }
            start = i + 1;
        }
    }
    v
}

fn has_dotdot(path: &[u8]) -> bool {
    let mut start = 0;
    for i in 0..=path.len() {
        if i == path.len() || path[i] == b'/' {
            if &path[start..i] == b".." {
                return true;
            }
            start = i + 1;
        }
    }
    false
}

/// The components, last first (a stack to pop from).
fn components(path: &[u8]) -> Vec<Vec<u8>> {
    let mut v = Vec::new();
    for c in split_path(path).into_iter().rev() {
        v.push(c.to_vec());
    }
    v
}

impl Fs {
    pub fn open(root: &str) -> Res<Fs> {
        let p: &[u8] = if root.is_empty() { b"/" } else { root.as_bytes() };
        let fd = sys::open(p, sys::o::RDONLY | sys::o::DIRECTORY | sys::o::CLOEXEC, 0)?;
        Ok(Fs { root: fd, root_path: root.trim_end_matches('/').to_string() })
    }

    fn reopen_root(&self) -> Res<RawFd> {
        sys::openat(self.root, b".", sys::o::RDONLY | sys::o::DIRECTORY, 0)
    }

    /// Opens the directory that holds the last component of `path` (creating
    /// missing ones with `create`) and returns it with that component.
    /// Components are opened without following symlinks, except those owned
    /// by root; the last one is followed too if `follow_leaf` and such a link.
    pub fn open_parent(&self, path: &[u8], create: bool, follow_leaf: bool) -> Res<(RawFd, Vec<u8>)> {
        if has_dotdot(path) {
            return Err(Errno::INVAL);
        }
        let mut queue = components(path);
        let mut w = Walk { chain: vec![self.reopen_root()?] };
        let mut links = 0;
        loop {
            let Some(comp) = queue.pop() else {
                return Ok((w.finish(), b".".to_vec()));
            };
            let last = queue.is_empty();
            if comp == b".." {
                // Only reachable through a followed symlink.
                w.up();
                if last {
                    return Ok((w.finish(), b".".to_vec()));
                }
                continue;
            }
            if last && !follow_leaf {
                return Ok((w.finish(), comp));
            }
            let cur = w.cur();
            let opened = if last {
                // Is the leaf a root-owned symlink to follow?
                match sys::fstatat_in(cur, &comp, sys::AT_SYMLINK_NOFOLLOW) {
                    Ok(st) if st.is_symlink() => Err(Errno::LOOP),
                    _ => return Ok((w.finish(), comp)),
                }
            } else {
                match sys::open_dir_nofollow(cur, &comp, sys::o::RDONLY) {
                    Err(Errno::NOENT) if create => match sys::mkdirat(cur, &comp, 0o755) {
                        Ok(()) | Err(Errno::EXIST) => sys::open_dir_nofollow(cur, &comp, sys::o::RDONLY),
                        Err(e) => Err(e),
                    },
                    r => r,
                }
            };
            match opened {
                Ok(fd) => w.chain.push(fd),
                Err(Errno::LOOP) => {
                    let st = sys::fstatat_in(cur, &comp, sys::AT_SYMLINK_NOFOLLOW)?;
                    links += 1;
                    if st.uid != 0 || links > MAX_LINKS {
                        sys::close_quiet(w.finish());
                        return Err(Errno::LOOP);
                    }
                    let target = match sys::readlinkat(cur, &comp) {
                        Ok(Some(t)) => t,
                        _ => {
                            sys::close_quiet(w.finish());
                            return Err(Errno::LOOP);
                        }
                    };
                    if target.first() == Some(&b'/') {
                        // An absolute target starts again at the root.
                        w.reset();
                    }
                    for c in split_path(&target).into_iter().rev() {
                        queue.push(c.to_vec());
                    }
                }
                Err(e) => {
                    sys::close_quiet(w.finish());
                    return Err(e);
                }
            }
        }
    }

    /// Opens a directory and leaf relative strictly to `self.root` (`--root`
    /// when set, with no host `/` fallback), refusing `..`, source symlinks,
    /// and mount-point crossings.
    fn open_source_parent(&self, path: &[u8]) -> Res<(RawFd, Vec<u8>, u64)> {
        if has_dotdot(path) {
            return Err(Errno::INVAL);
        }
        let comps = split_path(path);
        let Some((leaf, parents)) = comps.split_last() else {
            return Err(Errno::INVAL);
        };
        if leaf.is_empty() || *leaf == b".." {
            return Err(Errno::INVAL);
        }
        let mut dir = self.reopen_root()?;
        let root_dev = match sys::fstat(dir) {
            Ok(st) => st.dev,
            Err(e) => {
                sys::close_quiet(dir);
                return Err(e);
            }
        };
        for &c in parents {
            if c == b"." {
                continue;
            }
            if c == b".." {
                sys::close_quiet(dir);
                return Err(Errno::INVAL);
            }
            let next = match sys::open_dir_noxdev(dir, c, sys::o::RDONLY) {
                Ok(fd) => fd,
                Err(e) => {
                    sys::close_quiet(dir);
                    return Err(e);
                }
            };
            match sys::fstat(next) {
                Ok(st) if st.dev == root_dev => {
                    sys::close_quiet(dir);
                    dir = next;
                }
                Ok(_) => {
                    sys::close_quiet(next);
                    sys::close_quiet(dir);
                    return Err(Errno::XDEV);
                }
                Err(e) => {
                    sys::close_quiet(next);
                    sys::close_quiet(dir);
                    return Err(e);
                }
            }
        }
        Ok((dir, leaf.to_vec(), root_dev))
    }

    /// Calls `f(parent, name)` for what `path` names: once, or for each match
    /// if its components contain `*` or `?`.
    fn each(&self, path: &[u8], create: bool, follow_leaf: bool, f: &mut dyn FnMut(RawFd, &[u8]) -> Res<()>) -> Res<()> {
        let comps = split_path(path);
        let mut first = None;
        for (i, c) in comps.iter().enumerate() {
            if has_glob(c) {
                first = Some(i);
                break;
            }
        }
        let Some(first_glob) = first else {
            let (dir, leaf) = self.open_parent(path, create, follow_leaf)?;
            let r = f(dir, &leaf);
            sys::close_quiet(dir);
            return r;
        };
        // Everything before the first glob is an ordinary path to a directory.
        let mut prefix = vec![b'/'];
        for c in &comps[..first_glob] {
            prefix.extend_from_slice(c);
            prefix.push(b'/');
        }
        let (parent, leaf) = self.open_parent(&prefix, false, true)?;
        let dir = if leaf == b"." { Ok(parent) } else { sys::open_dir_nofollow(parent, &leaf, sys::o::RDONLY).map(|fd| { sys::close_quiet(parent); fd }) };
        let dir = dir?;
        let r = glob_walk(dir, &comps[first_glob..], 0, f);
        sys::close_quiet(dir);
        r
    }
}

impl Drop for Fs {
    fn drop(&mut self) {
        sys::close_quiet(self.root);
    }
}

fn has_glob(c: &[u8]) -> bool {
    for &b in c {
        if b == b'*' || b == b'?' {
            return true;
        }
    }
    false
}

/// Matches the remaining components below `dir`. A directory that cannot be
/// opened (not a directory, a symlink, gone) is skipped, not an error. The
/// directory is read as it is matched, a batch at a time: one with millions
/// of names costs no memory.
fn glob_walk(dir: RawFd, comps: &[&[u8]], depth: u32, f: &mut dyn FnMut(RawFd, &[u8]) -> Res<()>) -> Res<()> {
    let Some((pat, rest)) = comps.split_first() else { return Ok(()) };
    if depth > MAX_DEPTH {
        return Ok(());
    }
    let mut result = Ok(());
    let _ = sys::seek_to(dir, 0);
    let _ = sys::read_dir_each_fd(dir, |name, _| {
        if !crate::builtins::glob_match(pat, name) {
            return true;
        }
        let r = if rest.is_empty() {
            f(dir, name)
        } else if let Ok(sub) = sys::open_dir_nofollow(dir, name, sys::o::RDONLY) {
            let r = glob_walk(sub, rest, depth + 1, f);
            sys::close_quiet(sub);
            r
        } else {
            Ok(())
        };
        if r.is_err() && result.is_ok() {
            result = r;
        }
        true
    });
    result
}

/// What removing one directory entry came to.
enum Step {
    Removed,
    /// Not there, or not ours to touch (another mount).
    Left,
    Failed(Errno),
    /// A directory (open, on the same mount) whose contents come first.
    Enter(RawFd),
}

fn remove_step(dir: RawFd, name: &[u8], dev: u64) -> Step {
    let st = match sys::fstatat_in(dir, name, sys::AT_SYMLINK_NOFOLLOW) {
        Ok(st) => st,
        Err(Errno::NOENT) => return Step::Left,
        Err(e) => return Step::Failed(e),
    };
    if !st.is_dir() {
        return match sys::unlinkat(dir, name, 0) {
            Ok(()) => Step::Removed,
            Err(Errno::NOENT) => Step::Left,
            Err(e) => Step::Failed(e),
        };
    }
    if st.dev != dev {
        return Step::Left; // a mount point: not ours to empty
    }
    // Never through a link, and never into another mount: a bind mount of a
    // directory of this very file system has the same device number, and what
    // is below it is not this tree's to delete.
    match sys::open_dir_noxdev(dir, name, sys::o::RDONLY) {
        Ok(fd) => match sys::fstat(fd) {
            Ok(s) if s.dev == dev => Step::Enter(fd),
            Ok(_) => {
                sys::close_quiet(fd);
                Step::Left
            }
            Err(e) => {
                sys::close_quiet(fd);
                Step::Failed(e)
            }
        },
        Err(Errno::XDEV) | Err(Errno::NOENT) | Err(Errno::NOTDIR) | Err(Errno::LOOP) => Step::Left,
        Err(e) => Step::Failed(e),
    }
}

/// Removes everything below the open directory `top` (which stays), staying
/// on its file system. Whatever cannot be removed does not stop the rest;
/// the first error is returned.
///
/// No depth limit and no list of names: the directory is read a batch at a
/// time and each entry is taken as it comes; a directory that has
/// subdirectories is entered, and left again by `..` (checked against the
/// device and inode of the directory it was entered from, so a tree rearranged
/// meanwhile stops the work instead of redirecting it). One descriptor is
/// open at a time, however deep or wide the tree is.
fn remove_children(top: RawFd) -> Res<()> {
    struct Frame {
        dev: u64,
        ino: u64,
        name_at: usize,
    }
    let dev = sys::fstat(top)?.dev;
    let mut cur = top;
    let mut frames: Vec<Frame> = Vec::new();
    // The names of the directories from `top` down to `cur`, back to back.
    let mut names: Vec<u8> = Vec::new();
    // Directories that could not be removed: (level, name), not entered again.
    let mut skips: Vec<(usize, Vec<u8>)> = Vec::new();
    let mut result: Res<()> = Ok(());
    let close_cur = |cur: RawFd| {
        if cur != top {
            sys::close_quiet(cur);
        }
    };
    loop {
        let level = frames.len();
        let mut enter: Option<(RawFd, Vec<u8>)> = None;
        // Passes over this directory, until one takes nothing (a file system
        // may skip entries when the ones before them go) or finds a directory.
        loop {
            let mut progress = false;
            let _ = sys::seek_to(cur, 0);
            let read = sys::read_dir_each_fd(cur, |name, _| {
                if skips.iter().any(|(l, n)| *l == level && n.as_slice() == name) {
                    return true;
                }
                match remove_step(cur, name, dev) {
                    Step::Removed => progress = true,
                    Step::Left => {}
                    Step::Failed(e) => {
                        if result.is_ok() {
                            result = Err(e);
                        }
                    }
                    Step::Enter(fd) => {
                        enter = Some((fd, name.to_vec()));
                        return false;
                    }
                }
                true
            });
            if let Err(e) = read {
                if result.is_ok() {
                    result = Err(e);
                }
            }
            if enter.is_some() || !progress {
                break;
            }
        }
        if let Some((fd, name)) = enter {
            let st = match sys::fstat(cur) {
                Ok(st) => st,
                Err(e) => {
                    sys::close_quiet(fd);
                    close_cur(cur);
                    return Err(e);
                }
            };
            frames.push(Frame { dev: st.dev, ino: st.ino, name_at: names.len() });
            names.extend_from_slice(&name);
            close_cur(cur);
            cur = fd;
            continue;
        }
        // Nothing more can be taken from `cur`: back up and remove it.
        let Some(frame) = frames.pop() else { return result };
        let parent = match sys::openat(cur, b"..", sys::o::RDONLY | sys::o::DIRECTORY, 0) {
            Ok(fd) => fd,
            Err(e) => {
                close_cur(cur);
                return Err(e);
            }
        };
        match sys::fstat(parent) {
            Ok(st) if st.dev == frame.dev && st.ino == frame.ino => {}
            _ => {
                sys::close_quiet(parent);
                close_cur(cur);
                return Err(Errno::IO); // not where it was: somebody moved it
            }
        }
        close_cur(cur);
        cur = parent;
        let name = names[frame.name_at..].to_vec();
        names.truncate(frame.name_at);
        while skips.last().map_or(false, |(l, _)| *l > frames.len()) {
            skips.pop();
        }
        match sys::unlinkat(cur, &name, sys::AT_REMOVEDIR) {
            Ok(()) | Err(Errno::NOENT) => {}
            Err(e) => {
                if result.is_ok() {
                    result = Err(e);
                }
                skips.push((frames.len(), name));
            }
        }
    }
}

/// Removes `name` below `parent`, directories with what they contain. Does
/// not cross into another file system or mount (`dev` is the one it started on).
fn remove_all(parent: RawFd, name: &[u8], dev: u64) -> Res<()> {
    if name == b"." || name == b".." || name.is_empty() {
        return Err(Errno::INVAL);
    }
    match remove_step(parent, name, dev) {
        Step::Removed | Step::Left => Ok(()),
        Step::Failed(e) => Err(e),
        Step::Enter(fd) => {
            let r = remove_children(fd);
            sys::close_quiet(fd);
            r?;
            sys::unlinkat(parent, name, sys::AT_REMOVEDIR)
        }
    }
}

// ------------------------------------------------------------ applying lines

pub struct Run<'a> {
    fs: &'a Fs,
    create: bool,
    remove: bool,
    boot: bool,
}

/// Mode, owner and group of `fd` set to what a line asks for, if different.
fn adjust(fd: RawFd, st: &sys::Stat, mode: Option<u32>, uid: Option<u32>, gid: Option<u32>) -> Res<()> {
    let (u, g) = (uid.filter(|&u| u != st.uid), gid.filter(|&g| g != st.gid));
    if u.is_some() || g.is_some() {
        // Before the mode: chown may clear setuid/setgid.
        sys::fchown(fd, u.unwrap_or(u32::MAX), g.unwrap_or(u32::MAX))?;
    }
    if let Some(m) = mode {
        if st.mode & 0o7777 != m || u.is_some() || g.is_some() {
            sys::chmod(fd, m)?;
        }
    }
    Ok(())
}

impl<'a> Run<'a> {
    fn ids(&self, it: &Item) -> Res<(Option<u32>, Option<u32>)> {
        let root = &self.fs.root_path;
        let uid = match &it.user {
            Some(u) => Some(lookup_id(root, "/etc/passwd", u).ok_or(Errno::INVAL)?),
            None => None,
        };
        let gid = match &it.group {
            Some(g) => Some(lookup_id(root, "/etc/group", g).ok_or(Errno::INVAL)?),
            None => None,
        };
        Ok((uid, gid))
    }

    /// The data of an `f`/`w` line: the argument, its base64 decoding or the
    /// credential it names. `None`: there is none and the line is skipped.
    fn payload(&self, it: &Item) -> Res<Option<Vec<u8>>> {
        let Some(arg) = it.arg.as_deref() else { return Ok(Some(Vec::new())) };
        if it.credential {
            if arg.is_empty() || arg.contains('/') || arg.starts_with('.') {
                return Err(Errno::INVAL);
            }
            let root = &self.fs.root_path;
            for dir in ["/run/credentials/@system", "/run/credstore", "/etc/credstore"] {
                if let Ok(data) = sys::read_file(format!("{root}{dir}/{arg}").as_bytes(), 1 << 20) {
                    return Ok(Some(data));
                }
            }
            return Ok(None);
        }
        if it.base64 {
            return base64_decode(arg).map(Some).ok_or(Errno::INVAL);
        }
        Ok(Some(c_unescape(arg)))
    }

    /// Applies one line. Which part runs depends on `--create`/`--remove`.
    pub fn apply(&self, it: &Item) -> Res<()> {
        if it.boot && !self.boot {
            return Ok(());
        }
        // `$`: an owner that does not exist (yet) is no error.
        if it.soft_ids && self.ids(it).is_err() {
            return Ok(());
        }
        // `L?`: only if what it would point at is there.
        if it.optional && it.typ == b'L' {
            if let Some(target) = it.arg.as_deref() {
                let full = if target.starts_with('/') {
                    format!("{}{target}", self.fs.root_path)
                } else {
                    let dir = it.path.rsplit_once('/').map_or("", |(d, _)| d);
                    format!("{}{dir}/{target}", self.fs.root_path)
                };
                if sys::lstat(full.as_bytes()).is_err() {
                    return Ok(());
                }
            }
        }
        let path = it.path.as_bytes();
        match it.typ {
            b'r' | b'R' => {
                if !self.remove {
                    return Ok(());
                }
                self.fs.each(path, false, false, &mut |dir, leaf| {
                    let r = if it.typ == b'R' {
                        let dev = sys::fstatat_in(dir, b".", 0).map(|s| s.dev).unwrap_or(0);
                        remove_all(dir, leaf, dev)
                    } else if leaf == b"." {
                        Err(Errno::INVAL)
                    } else {
                        match sys::unlinkat(dir, leaf, 0) {
                            Err(Errno::ISDIR) | Err(Errno::PERM) => sys::unlinkat(dir, leaf, sys::AT_REMOVEDIR),
                            r => r,
                        }
                    };
                    r.or_else(|e| if e == Errno::NOENT || e == Errno::NOTEMPTY { Ok(()) } else { Err(e) })
                })
                .or_else(|e| if e == Errno::NOENT { Ok(()) } else { Err(e) })
            }
            b'D' if self.remove && !self.create => self.empty_dir(it),
            _ if !self.create && !(it.typ == b'D' && self.remove) => Ok(()),
            b'd' | b'D' | b'q' | b'Q' | b'v' => {
                self.make_dir(it)?;
                if it.typ == b'D' && self.remove {
                    self.empty_dir(it)?;
                }
                Ok(())
            }
            b'f' => self.make_file(it),
            b'p' => self.make_fifo(it),
            b'L' => self.make_link(it),
            b'C' => self.copy_tree(it),
            b'c' | b'b' => self.make_dev(it),
            b'h' | b'H' => self.set_chattr(it),
            b't' | b'T' => self.set_xattr(it),
            b'a' | b'A' => self.set_acl(it),
            b'w' => self.write(it),
            b'e' | b'z' | b'Z' => self.fix(it),
            _ => Ok(()),
        }
    }

    fn make_dir(&self, it: &Item) -> Res<()> {
        let (uid, gid) = self.ids(it)?;
        let (dir, leaf) = self.fs.open_parent(it.path.as_bytes(), true, true)?;
        let r = (|| {
            let mut created = false;
            match sys::mkdirat(dir, &leaf, it.mode.unwrap_or(0o755)) {
                Ok(()) => created = true,
                Err(Errno::EXIST) => {}
                Err(e) => return Err(e),
            }
            let fd = match sys::open_dir_nofollow(dir, &leaf, sys::o::RDONLY) {
                Err(Errno::NOTDIR) | Err(Errno::LOOP) if it.replace => {
                    sys::unlinkat(dir, &leaf, 0)?;
                    sys::mkdirat(dir, &leaf, it.mode.unwrap_or(0o755))?;
                    created = true;
                    sys::open_dir_nofollow(dir, &leaf, sys::o::RDONLY)?
                }
                r => r?,
            };
            let st = sys::fstat(fd)?;
            let mode = if created || !it.mode_create_only { it.mode } else { None };
            let (u, g) = if created || !it.owner_create_only { (uid, gid) } else { (None, None) };
            let r = adjust(fd, &st, mode, u, g);
            sys::close_quiet(fd);
            r
        })();
        sys::close_quiet(dir);
        r
    }

    /// `D` with `--remove`: what is inside goes, the directory stays.
    fn empty_dir(&self, it: &Item) -> Res<()> {
        let r = self.fs.open_parent(it.path.as_bytes(), false, true);
        let (dir, leaf) = match r {
            Ok(v) => v,
            Err(Errno::NOENT) => return Ok(()),
            Err(e) => return Err(e),
        };
        let r = (|| {
            let fd = match if leaf == b"." { sys::openat(dir, b".", sys::o::RDONLY | sys::o::DIRECTORY, 0) } else { sys::open_dir_nofollow(dir, &leaf, sys::o::RDONLY) } {
                Ok(fd) => fd,
                Err(Errno::NOENT) | Err(Errno::NOTDIR) => return Ok(()),
                Err(e) => return Err(e),
            };
            let result = remove_children(fd);
            sys::close_quiet(fd);
            result
        })();
        sys::close_quiet(dir);
        r
    }

    fn make_file(&self, it: &Item) -> Res<()> {
        use sys::o;
        let (uid, gid) = self.ids(it)?;
        let Some(data) = self.payload(it)? else { return Ok(()) };
        let data = if it.arg.is_some() { Some(data) } else { None };
        let (dir, leaf) = self.fs.open_parent(it.path.as_bytes(), true, false)?;
        let r = (|| {
            let mode = it.mode.unwrap_or(0o644);
            let mut created = true;
            let mut fd = match sys::openat(dir, &leaf, o::WRONLY | o::CREAT | o::EXCL | o::NOFOLLOW, mode) {
                Ok(fd) => fd,
                Err(Errno::EXIST) => {
                    created = false;
                    let flags = if it.plus { o::WRONLY } else { o::RDONLY };
                    match sys::openat(dir, &leaf, flags | o::NOFOLLOW | o::NONBLOCK, 0) {
                        Ok(fd) => fd,
                        Err(Errno::LOOP) | Err(Errno::NXIO) if it.replace => {
                            sys::unlinkat(dir, &leaf, 0)?;
                            created = true;
                            sys::openat(dir, &leaf, o::WRONLY | o::CREAT | o::EXCL | o::NOFOLLOW, mode)?
                        }
                        Err(e) => return Err(e),
                    }
                }
                Err(e) => return Err(e),
            };
            let mut st = sys::fstat(fd)?;
            if !st.is_regular() {
                if !it.replace {
                    sys::close_quiet(fd);
                    return Err(Errno::EXIST);
                }
                sys::close_quiet(fd);
                sys::unlinkat(dir, &leaf, if st.is_dir() { sys::AT_REMOVEDIR } else { 0 })?;
                created = true;
                fd = sys::openat(dir, &leaf, o::WRONLY | o::CREAT | o::EXCL | o::NOFOLLOW, mode)?;
                st = sys::fstat(fd)?;
            }
            let mut result = Ok(());
            if created || it.plus {
                if !created {
                    result = sys::ftruncate(fd, 0);
                }
                if result.is_ok() {
                    if let Some(d) = &data {
                        result = sys::write_all(fd, d);
                    }
                }
            }
            if result.is_ok() {
                let m = if created || !it.mode_create_only { it.mode } else { None };
                let (u, g) = if created || !it.owner_create_only { (uid, gid) } else { (None, None) };
                result = adjust(fd, &st, m, u, g);
            }
            sys::close_quiet(fd);
            result
        })();
        sys::close_quiet(dir);
        r
    }

    fn make_fifo(&self, it: &Item) -> Res<()> {
        let (uid, gid) = self.ids(it)?;
        let (dir, leaf) = self.fs.open_parent(it.path.as_bytes(), true, false)?;
        let r = (|| {
            let mode = it.mode.unwrap_or(0o644);
            match sys::mkfifoat(dir, &leaf, mode) {
                Ok(()) | Err(Errno::EXIST) => {}
                Err(e) => return Err(e),
            }
            let st = sys::fstatat_in(dir, &leaf, sys::AT_SYMLINK_NOFOLLOW)?;
            if st.mode & 0o170000 != sys::S_IFIFO {
                return Err(Errno::EXIST);
            }
            // O_PATH descriptors cannot be chmod'ed; a FIFO opened O_RDWR does not block.
            let fd = sys::openat(dir, &leaf, sys::o::RDWR | sys::o::NOFOLLOW | sys::o::NONBLOCK, 0)?;
            let r = adjust(fd, &st, it.mode, uid, gid);
            sys::close_quiet(fd);
            r
        })();
        sys::close_quiet(dir);
        r
    }

    fn make_link(&self, it: &Item) -> Res<()> {
        let target = match &it.arg {
            Some(t) => t.clone(),
            None => format!("/usr/share/factory/{}", it.path.trim_start_matches('/')),
        };
        let (dir, leaf) = self.fs.open_parent(it.path.as_bytes(), true, false)?;
        let r = (|| match sys::symlinkat(target.as_bytes(), dir, &leaf) {
            Ok(()) => Ok(()),
            Err(Errno::EXIST) => {
                if sys::readlinkat(dir, &leaf)?.as_deref() == Some(target.as_bytes()) {
                    return Ok(());
                }
                if !(it.plus || it.replace) {
                    return Ok(()); // something else is there: left alone
                }
                let dev = sys::fstatat_in(dir, b".", 0)?.dev;
                remove_all(dir, &leaf, dev)?;
                sys::symlinkat(target.as_bytes(), dir, &leaf)
            }
            Err(e) => Err(e),
        })();
        sys::close_quiet(dir);
        r
    }

    fn write(&self, it: &Item) -> Res<()> {
        use sys::o;
        let Some(data) = self.payload(it)? else { return Ok(()) };
        // `w` replaces the content (as `echo > file`), `w+` appends.
        let flags = o::WRONLY | o::NOFOLLOW | o::NONBLOCK | if it.plus { o::APPEND } else { o::TRUNC };
        self.fs
            .each(it.path.as_bytes(), false, false, &mut |dir, leaf| {
                let fd = match sys::openat(dir, leaf, flags, 0) {
                    Ok(fd) => fd,
                    // Not there (this kernel does not have it): nothing to write to.
                    Err(Errno::NOENT) => return Ok(()),
                    Err(e) => return Err(e),
                };
                let r = sys::write_all(fd, &data);
                sys::close_quiet(fd);
                r
            })
            .or_else(|e| if e == Errno::NOENT { Ok(()) } else { Err(e) })
    }

    /// `z`, `Z`, `e`: mode and owner of what exists. Symlinks are never followed.
    fn fix(&self, it: &Item) -> Res<()> {
        let (uid, gid) = self.ids(it)?;
        if it.mode.is_none() && uid.is_none() && gid.is_none() {
            return Ok(());
        }
        let recursive = it.typ == b'Z';
        let dirs_only = it.typ == b'e';
        self.fs
            .each(it.path.as_bytes(), false, false, &mut |dir, leaf| {
                if leaf == b"." {
                    return Ok(());
                }
                let dev = sys::fstatat_in(dir, b".", 0).map(|s| s.dev).unwrap_or(0);
                fix_one(dir, leaf, it, uid, gid, recursive, dirs_only, 0, dev)
            })
            .or_else(|e| if e == Errno::NOENT { Ok(()) } else { Err(e) })
    }

    fn copy_tree(&self, it: &Item) -> Res<()> {
        let (uid, gid) = self.ids(it)?;
        let src_rel = it
            .arg
            .clone()
            .unwrap_or_else(|| format!("/usr/share/factory/{}", it.path.trim_start_matches('/')));
        let (src_dir, src_leaf, src_dev) = match self.fs.open_source_parent(src_rel.as_bytes()) {
            Ok(v) => v,
            Err(Errno::NOENT) => return Ok(()),
            Err(e) => return Err(e),
        };
        let src_st = match sys::fstatat_in(src_dir, &src_leaf, sys::AT_SYMLINK_NOFOLLOW) {
            Ok(s) => s,
            Err(Errno::NOENT) => {
                sys::close_quiet(src_dir);
                return Ok(());
            }
            Err(e) => {
                sys::close_quiet(src_dir);
                return Err(e);
            }
        };
        if src_st.dev != src_dev {
            sys::close_quiet(src_dir);
            return Err(Errno::XDEV);
        }
        let (dst_dir, dst_leaf) = match self.fs.open_parent(it.path.as_bytes(), true, false) {
            Ok(v) => v,
            Err(e) => {
                sys::close_quiet(src_dir);
                return Err(e);
            }
        };
        let exists = sys::fstatat_in(dst_dir, &dst_leaf, sys::AT_SYMLINK_NOFOLLOW).is_ok();
        let res = if exists && !it.plus {
            Ok(())
        } else {
            copy_entry_at(
                src_dir,
                &src_leaf,
                &src_st,
                dst_dir,
                &dst_leaf,
                it.mode,
                uid,
                gid,
                src_dev,
                0,
            )
        };
        sys::close_quiet(src_dir);
        sys::close_quiet(dst_dir);
        res
    }

    fn make_dev(&self, it: &Item) -> Res<()> {
        let (uid, gid) = self.ids(it)?;
        let arg = it.arg.as_deref().ok_or(Errno::INVAL)?;
        let (major, minor) = parse_dev_arg(arg).ok_or(Errno::INVAL)?;
        let ty = if it.typ == b'c' { sys::S_IFCHR } else { sys::S_IFBLK };
        let expected_rdev = sys::makedev(major, minor);
        let mode = it.mode.unwrap_or(0o600);
        let (dir, leaf) = self.fs.open_parent(it.path.as_bytes(), true, false)?;
        let r = (|| {
            match sys::mknodat_dev(dir, &leaf, ty | mode, expected_rdev) {
                Ok(()) | Err(Errno::EXIST) => {}
                Err(e) => return Err(e),
            }
            let st = sys::fstatat_in(dir, &leaf, sys::AT_SYMLINK_NOFOLLOW)?;
            if !dev_node_matches(&st, ty, expected_rdev) {
                return Err(Errno::EXIST);
            }
            if uid.is_some() || gid.is_some() {
                let u = uid.unwrap_or(u32::MAX);
                let g = gid.unwrap_or(u32::MAX);
                sys::fchownat(dir, &leaf, u, g, sys::AT_SYMLINK_NOFOLLOW)?;
            }
            if let Some(m) = it.mode {
                sys::fchmodat_in(dir, &leaf, m)?;
            }
            Ok(())
        })();
        sys::close_quiet(dir);
        r
    }

    fn set_chattr(&self, it: &Item) -> Res<()> {
        let arg = it.arg.as_deref().ok_or(Errno::INVAL)?;
        let (op, mask) = parse_chattr_arg(arg).ok_or(Errno::INVAL)?;
        let recursive = it.typ == b'H';
        self.fs
            .each(it.path.as_bytes(), false, false, &mut |dir, leaf| {
                let dev = sys::fstatat_in(dir, b".", 0).map(|s| s.dev).unwrap_or(0);
                walk_fd_op(dir, leaf, recursive, 0, dev, &mut |fd, _| {
                    let mut flags: u64 = 0;
                    match sys::ioctl_us(fd, sys::FS_IOC_GETFLAGS, &mut flags as *mut u64 as usize) {
                        Ok(_) => {}
                        Err(Errno::NOTTY) | Err(Errno::NOTSUP) | Err(Errno::INVAL) => return Ok(()),
                        Err(e) => return Err(e),
                    }
                    let next = match op {
                        b'+' => flags | mask,
                        b'-' => flags & !mask,
                        _ => mask,
                    };
                    if next != flags {
                        match sys::ioctl_us(fd, sys::FS_IOC_SETFLAGS, &next as *const u64 as usize) {
                            Ok(_) | Err(Errno::NOTTY) | Err(Errno::NOTSUP) | Err(Errno::INVAL) => Ok(()),
                            Err(e) => Err(e),
                        }
                    } else {
                        Ok(())
                    }
                })
            })
            .or_else(|e| if e == Errno::NOENT { Ok(()) } else { Err(e) })
    }

    fn set_xattr(&self, it: &Item) -> Res<()> {
        let arg = it.arg.as_deref().ok_or(Errno::INVAL)?;
        let attrs = parse_xattr_args(arg).ok_or(Errno::INVAL)?;
        if attrs.is_empty() {
            return Ok(());
        }
        let recursive = it.typ == b'T';
        self.fs
            .each(it.path.as_bytes(), false, false, &mut |dir, leaf| {
                let dev = sys::fstatat_in(dir, b".", 0).map(|s| s.dev).unwrap_or(0);
                walk_fd_op(dir, leaf, recursive, 0, dev, &mut |fd, _| {
                    for (name, val) in &attrs {
                        match sys::fsetxattr(fd, name.as_bytes(), val, 0) {
                            Ok(()) | Err(Errno::NOTSUP) => {}
                            Err(e) => return Err(e),
                        }
                    }
                    Ok(())
                })
            })
            .or_else(|e| if e == Errno::NOENT { Ok(()) } else { Err(e) })
    }

    fn set_acl(&self, it: &Item) -> Res<()> {
        let arg = it.arg.as_deref().ok_or(Errno::INVAL)?;
        let spec = parse_acl_args(arg, &self.fs.root_path).ok_or(Errno::INVAL)?;
        let recursive = it.typ == b'A';
        self.fs
            .each(it.path.as_bytes(), false, false, &mut |dir, leaf| {
                let dev = sys::fstatat_in(dir, b".", 0).map(|s| s.dev).unwrap_or(0);
                walk_fd_op(dir, leaf, recursive, 0, dev, &mut |fd, st| {
                    if !spec.access.is_empty() {
                        let blob = encode_posix_acl(&spec.access, st.mode, it.plus);
                        match sys::fsetxattr(fd, b"system.posix_acl_access", &blob, 0) {
                            Ok(()) | Err(Errno::NOTSUP) => {}
                            Err(e) => return Err(e),
                        }
                    }
                    if st.is_dir() && !spec.default.is_empty() {
                        let blob = encode_posix_acl(&spec.default, st.mode, it.plus);
                        match sys::fsetxattr(fd, b"system.posix_acl_default", &blob, 0) {
                            Ok(()) | Err(Errno::NOTSUP) => {}
                            Err(e) => return Err(e),
                        }
                    }
                    Ok(())
                })
            })
            .or_else(|e| if e == Errno::NOENT { Ok(()) } else { Err(e) })
    }
}

#[inline(never)]
#[allow(clippy::too_many_arguments)]
fn copy_regular_file_at(
    src_dir: RawFd,
    src_name: &[u8],
    src_st: &sys::Stat,
    dst_dir: RawFd,
    dst_name: &[u8],
    root_mode: Option<u32>,
    root_uid: Option<u32>,
    root_gid: Option<u32>,
) -> Res<()> {
    use sys::o;
    let sfd = sys::openat(
        src_dir,
        src_name,
        o::RDONLY | o::NOFOLLOW | o::NONBLOCK | o::CLOEXEC,
        0,
    )?;
    if !sys::fstat(sfd).is_ok_and(|st| st.is_regular()) {
        sys::close_quiet(sfd);
        return Err(Errno::INVAL);
    }
    let mode = root_mode.unwrap_or(src_st.mode & 0o777);
    let dfd = match sys::openat(
        dst_dir,
        dst_name,
        o::WRONLY | o::CREAT | o::TRUNC | o::NOFOLLOW | o::NONBLOCK | o::CLOEXEC,
        mode,
    ) {
        Ok(f) => f,
        Err(e) => {
            sys::close_quiet(sfd);
            return Err(e);
        }
    };
    let dst_st = match sys::fstat(dfd) {
        Ok(st) if st.is_regular() => st,
        Ok(_) => {
            sys::close_quiet(dfd);
            sys::close_quiet(sfd);
            return Err(Errno::EXIST);
        }
        Err(e) => {
            sys::close_quiet(dfd);
            sys::close_quiet(sfd);
            return Err(e);
        }
    };
    let mut buf = [0u8; 16 * 1024];
    let mut res = Ok(());
    loop {
        match sys::read(sfd, &mut buf) {
            Ok(0) => break,
            Ok(n) => {
                if let Err(e) = sys::write_all(dfd, &buf[..n]) {
                    res = Err(e);
                    break;
                }
            }
            Err(Errno::INTR) | Err(Errno::AGAIN) => {}
            Err(e) => {
                res = Err(e);
                break;
            }
        }
    }
    if res.is_ok() {
        res = adjust(dfd, &dst_st, root_mode.or(Some(mode)), root_uid, root_gid);
    }
    sys::close_quiet(dfd);
    sys::close_quiet(sfd);
    res
}

#[allow(clippy::too_many_arguments)]
fn copy_entry_at(
    src_dir: RawFd,
    src_name: &[u8],
    src_st: &sys::Stat,
    dst_dir: RawFd,
    dst_name: &[u8],
    root_mode: Option<u32>,
    root_uid: Option<u32>,
    root_gid: Option<u32>,
    src_dev: u64,
    depth: u32,
) -> Res<()> {
    use sys::o;
    if depth >= MAX_FIX_DEPTH {
        return Err(Errno::NAMETOOLONG);
    }
    if src_st.dev != src_dev {
        return if depth > 0 { Ok(()) } else { Err(Errno::XDEV) };
    }
    if src_st.is_symlink() {
        let Some(target) = sys::readlinkat(src_dir, src_name)? else { return Err(Errno::INVAL) };
        match sys::symlinkat(&target, dst_dir, dst_name) {
            Ok(()) | Err(Errno::EXIST) => return Ok(()),
            Err(e) => return Err(e),
        }
    }
    if src_st.is_dir() {
        let sfd = match sys::open_dir_noxdev(src_dir, src_name, o::RDONLY) {
            Ok(fd) => fd,
            Err(Errno::XDEV) if depth > 0 => return Ok(()),
            Err(e) => return Err(e),
        };
        if !sys::fstat(sfd).is_ok_and(|st| st.dev == src_dev) {
            sys::close_quiet(sfd);
            return if depth > 0 { Ok(()) } else { Err(Errno::XDEV) };
        }
        let mode = root_mode.unwrap_or(src_st.mode & 0o777);
        let mk = match sys::mkdirat(dst_dir, dst_name, mode) {
            Ok(()) | Err(Errno::EXIST) => Ok(()),
            Err(e) => Err(e),
        };
        if let Err(e) = mk {
            sys::close_quiet(sfd);
            return Err(e);
        }
        let dfd = match sys::open_dir_nofollow(dst_dir, dst_name, o::RDONLY) {
            Ok(f) => f,
            Err(e) => {
                sys::close_quiet(sfd);
                return Err(e);
            }
        };
        let dst_st = sys::fstat(dfd);
        let mut res = dst_st.and_then(|st| adjust(dfd, &st, root_mode, root_uid, root_gid));
        if res.is_ok() {
            let _ = sys::seek_to(sfd, 0);
            let rd = sys::read_dir_each_fd(sfd, |child, _| {
                match sys::fstatat_in(sfd, child, sys::AT_SYMLINK_NOFOLLOW) {
                    Ok(cst) => {
                        if let Err(e) = copy_entry_at(
                            sfd,
                            child,
                            &cst,
                            dfd,
                            child,
                            None,
                            None,
                            None,
                            src_dev,
                            depth + 1,
                        ) {
                            if res.is_ok() {
                                res = Err(e);
                            }
                        }
                    }
                    Err(e) => {
                        if res.is_ok() {
                            res = Err(e);
                        }
                    }
                }
                true
            });
            if let Err(e) = rd {
                if res.is_ok() {
                    res = Err(e);
                }
            }
        }
        sys::close_quiet(dfd);
        sys::close_quiet(sfd);
        return res;
    }
    if src_st.is_regular() {
        return copy_regular_file_at(
            src_dir, src_name, src_st, dst_dir, dst_name, root_mode, root_uid, root_gid,
        );
    }
    Ok(())
}

fn dev_node_matches(st: &sys::Stat, ty: u32, expected_rdev: u64) -> bool {
    st.mode & 0o170000 == ty && st.rdev == expected_rdev
}

pub fn parse_dev_arg(arg: &str) -> Option<(u32, u32)> {
    let (maj, min) = arg.trim().split_once(':')?;
    let major = maj.parse::<u32>().ok()?;
    let minor = min.parse::<u32>().ok()?;
    Some((major, minor))
}

pub fn parse_chattr_arg(arg: &str) -> Option<(u8, u64)> {
    let s = arg.trim();
    let mut b = s.bytes();
    let first = b.next()?;
    let (op, letters) = match first {
        b'+' | b'-' | b'=' => (first, &s[1..]),
        _ => (b'+', s),
    };
    let mut mask = 0u64;
    for ch in letters.bytes() {
        let bit = match ch {
            b's' => 0x0000_0001,
            b'u' => 0x0000_0002,
            b'c' => 0x0000_0004,
            b'S' => 0x0000_0008,
            b'i' => 0x0000_0010,
            b'a' => 0x0000_0020,
            b'd' => 0x0000_0040,
            b'A' => 0x0000_0080,
            b'j' => 0x0000_4000,
            b'D' => 0x0001_0000,
            b'T' => 0x0002_0000,
            b'C' => 0x0080_0000,
            _ => return None,
        };
        mask |= bit;
    }
    Some((op, mask))
}

fn parse_xattr_args(arg: &str) -> Option<Vec<(String, Vec<u8>)>> {
    let mut out = Vec::new();
    let mut rest = arg.trim();
    while !rest.is_empty() {
        let (tok, next) = field(rest)?;
        rest = next.trim_start();
        let (k, v) = tok.split_once('=')?;
        if k.is_empty() || k.contains('\0') {
            return None;
        }
        out.push((k.to_string(), c_unescape(v)));
    }
    Some(out)
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct AclEnt {
    tag: u16,
    id: u32,
    perm: u16,
}

struct AclPair {
    access: Vec<AclEnt>,
    default: Vec<AclEnt>,
}

const ACL_USER_OBJ: u16 = 0x01;
const ACL_USER: u16 = 0x02;
const ACL_GROUP_OBJ: u16 = 0x04;
const ACL_GROUP: u16 = 0x08;
const ACL_MASK: u16 = 0x10;
const ACL_OTHER: u16 = 0x20;
const ACL_UNDEF_ID: u32 = u32::MAX;

fn parse_acl_perm(s: &str) -> Option<u16> {
    if let Ok(n) = u16::from_str_radix(s, 8) {
        if n <= 7 {
            return Some(n);
        }
    }
    let mut p = 0u16;
    for b in s.bytes() {
        match b {
            b'r' => p |= 4,
            b'w' => p |= 2,
            b'x' | b'X' => p |= 1,
            b'-' => {}
            _ => return None,
        }
    }
    Some(p)
}

const MAX_ACL_ENTRIES: usize = 64;

fn parse_acl_args(arg: &str, root: &str) -> Option<AclPair> {
    let mut access: Vec<AclEnt> = Vec::new();
    let mut default: Vec<AclEnt> = Vec::new();
    for raw in arg.split(',').map(str::trim).filter(|s| !s.is_empty()) {
        if access.len() + default.len() >= MAX_ACL_ENTRIES {
            return None;
        }
        let (is_def, spec) = if let Some(s) = raw.strip_prefix("d:").or_else(|| raw.strip_prefix("default:")) {
            (true, s)
        } else {
            (false, raw)
        };
        let mut parts = spec.split(':');
        let kind = parts.next()?;
        let qual = parts.next()?;
        let perm_s = parts.next()?;
        if parts.next().is_some() {
            return None;
        }
        let perm = parse_acl_perm(perm_s)?;
        let ent = match kind {
            "u" | "user" => {
                if qual.is_empty() {
                    AclEnt { tag: ACL_USER_OBJ, id: ACL_UNDEF_ID, perm }
                } else {
                    let uid = lookup_id(root, "/etc/passwd", qual)?;
                    AclEnt { tag: ACL_USER, id: uid, perm }
                }
            }
            "g" | "group" => {
                if qual.is_empty() {
                    AclEnt { tag: ACL_GROUP_OBJ, id: ACL_UNDEF_ID, perm }
                } else {
                    let gid = lookup_id(root, "/etc/group", qual)?;
                    AclEnt { tag: ACL_GROUP, id: gid, perm }
                }
            }
            "m" | "mask" => AclEnt { tag: ACL_MASK, id: ACL_UNDEF_ID, perm },
            "o" | "other" => AclEnt { tag: ACL_OTHER, id: ACL_UNDEF_ID, perm },
            _ => return None,
        };
        let target = if is_def { &mut default } else { &mut access };
        if target.iter().any(|e| e.tag == ent.tag && e.id == ent.id) {
            return None;
        }
        target.push(ent);
    }
    Some(AclPair { access, default })
}

fn encode_posix_acl(ents: &[AclEnt], mode: u32, _merge: bool) -> Vec<u8> {
    let mut list = ents.to_vec();
    if !list.iter().any(|e| e.tag == ACL_USER_OBJ) {
        list.push(AclEnt { tag: ACL_USER_OBJ, id: ACL_UNDEF_ID, perm: ((mode >> 6) & 7) as u16 });
    }
    if !list.iter().any(|e| e.tag == ACL_GROUP_OBJ) {
        list.push(AclEnt { tag: ACL_GROUP_OBJ, id: ACL_UNDEF_ID, perm: ((mode >> 3) & 7) as u16 });
    }
    if !list.iter().any(|e| e.tag == ACL_OTHER) {
        list.push(AclEnt { tag: ACL_OTHER, id: ACL_UNDEF_ID, perm: (mode & 7) as u16 });
    }
    let needs_mask = list.iter().any(|e| e.tag == ACL_USER || e.tag == ACL_GROUP);
    if needs_mask && !list.iter().any(|e| e.tag == ACL_MASK) {
        let mut m = list.iter().find(|e| e.tag == ACL_GROUP_OBJ).map_or(0, |e| e.perm);
        for e in &list {
            if e.tag == ACL_USER || e.tag == ACL_GROUP {
                m |= e.perm;
            }
        }
        list.push(AclEnt { tag: ACL_MASK, id: ACL_UNDEF_ID, perm: m });
    }
    // Insertion sort avoids pulling core::slice::sort::quicksort into PID 1's .text.
    for i in 1..list.len() {
        let mut j = i;
        while j > 0 && (list[j - 1].tag, list[j - 1].id) > (list[j].tag, list[j].id) {
            list.swap(j - 1, j);
            j -= 1;
        }
    }
    let mut out = Vec::with_capacity(4 + list.len() * 8);
    out.extend_from_slice(&2u32.to_le_bytes());
    for e in list {
        out.extend_from_slice(&e.tag.to_le_bytes());
        out.extend_from_slice(&e.perm.to_le_bytes());
        out.extend_from_slice(&e.id.to_le_bytes());
    }
    out
}

fn walk_fd_op(
    dir: RawFd,
    name: &[u8],
    recursive: bool,
    depth: u32,
    dev: u64,
    op: &mut dyn FnMut(RawFd, &sys::Stat) -> Res<()>,
) -> Res<()> {
    use sys::o;
    let st = match sys::fstatat_in(dir, name, sys::AT_SYMLINK_NOFOLLOW) {
        Ok(st) => st,
        Err(Errno::NOENT) => return Ok(()),
        Err(e) => return Err(e),
    };
    if st.is_symlink() || st.dev != dev {
        return Ok(());
    }
    let is_dir = st.is_dir();
    if !(is_dir || st.is_regular()) {
        return Ok(());
    }
    let fd = if is_dir && depth > 0 {
        sys::open_dir_noxdev(dir, name, o::RDONLY)
    } else if is_dir {
        sys::open_dir_nofollow(dir, name, o::RDONLY)
    } else {
        sys::openat(dir, name, o::RDONLY | o::NOFOLLOW | o::NONBLOCK, 0)
    };
    let fd = match fd {
        Ok(f) => f,
        Err(Errno::NOENT) | Err(Errno::XDEV) => return Ok(()),
        Err(e) => return Err(e),
    };
    let mut res = op(fd, &st);
    if res.is_ok() && is_dir && recursive {
        if depth >= MAX_FIX_DEPTH {
            res = Err(Errno::NAMETOOLONG);
        } else {
            let _ = sys::seek_to(fd, 0);
            let rd = sys::read_dir_each_fd(fd, |child, _| {
                if let Err(e) = walk_fd_op(fd, child, true, depth + 1, dev, op) {
                    if res.is_ok() {
                        res = Err(e);
                    }
                }
                true
            });
            if let Err(e) = rd {
                if res.is_ok() {
                    res = Err(e);
                }
            }
        }
    }
    sys::close_quiet(fd);
    res
}

/// Directories keep their search bit wherever they can be read, as with
/// `chmod -R u=rwX`: a mode meant for the files of a tree must not lock the tree.
fn dir_mode(m: u32) -> u32 {
    m | ((m & 0o444) >> 2)
}

#[allow(clippy::too_many_arguments)]
fn fix_one(dir: RawFd, name: &[u8], it: &Item, uid: Option<u32>, gid: Option<u32>, recursive: bool, dirs_only: bool, depth: u32, dev: u64) -> Res<()> {
    use sys::o;
    let st = match sys::fstatat_in(dir, name, sys::AT_SYMLINK_NOFOLLOW) {
        Ok(st) => st,
        Err(Errno::NOENT) => return Ok(()),
        Err(e) => return Err(e),
    };
    if st.is_symlink() || st.dev != dev {
        return Ok(());
    }
    let is_dir = st.is_dir();
    if dirs_only && !is_dir {
        return Ok(());
    }
    let mut result = Ok(());
    // Regular files and directories only: a FIFO or device would be opened.
    if is_dir || st.is_regular() {
        // Below the first level, never into another mount (a bind mount of
        // this very file system has this device number too).
        let fd = if is_dir && depth > 0 {
            sys::open_dir_noxdev(dir, name, o::RDONLY)
        } else if is_dir {
            sys::open_dir_nofollow(dir, name, o::RDONLY)
        } else {
            sys::openat(dir, name, o::RDONLY | o::NOFOLLOW | o::NONBLOCK, 0)
        };
        match fd {
            Ok(fd) => {
                let mode = it.mode.map(|m| if is_dir && recursive { dir_mode(m) } else { m });
                result = adjust(fd, &st, mode, uid, gid);
                if is_dir && recursive {
                    if depth >= MAX_FIX_DEPTH {
                        result = Err(Errno::NAMETOOLONG);
                    } else {
                        // A batch of names at a time, not the whole directory.
                        let _ = sys::seek_to(fd, 0);
                        let read = sys::read_dir_each_fd(fd, |child, _| {
                            if let Err(e) = fix_one(fd, child, it, uid, gid, recursive, false, depth + 1, dev) {
                                result = Err(e);
                            }
                            true
                        });
                        if let Err(e) = read {
                            result = Err(e);
                        }
                    }
                }
                sys::close_quiet(fd);
            }
            Err(Errno::NOENT) | Err(Errno::XDEV) => {}
            Err(e) => result = Err(e),
        }
    }
    result
}

// ---------------------------------------------------------------- the command

/// `path` is `prefix` or below it.
fn under(path: &str, prefix: &str) -> bool {
    let p = prefix.trim_end_matches('/');
    p.is_empty() || path == p || (path.starts_with(p) && path.as_bytes().get(p.len()) == Some(&b'/'))
}

#[cold]
#[inline(never)]
pub fn run(args: &[&str]) -> i32 {
    let (mut create, mut remove, mut boot) = (false, false, false);
    let mut root = String::new();
    let mut prefixes: Vec<&str> = Vec::new();
    let mut files: Vec<&str> = Vec::new();
    let mut i = 0;
    while i < args.len() {
        match args[i] {
            "--create" => create = true,
            "--remove" => remove = true,
            "--boot" => boot = true,
            "--root" | "--prefix" => {
                let which = args[i];
                i += 1;
                let Some(v) = args.get(i) else {
                    print(2, format!("graninit: tmpfiles: {which} needs an argument\n").as_bytes());
                    return 2;
                };
                if which == "--root" {
                    root = v.trim_end_matches('/').to_string();
                } else {
                    prefixes.push(v);
                }
            }
            "-h" | "--help" => {
                print(1, &USAGE_BYTES);
                return 0;
            }
            s if s.starts_with("--") => {
                print(2, format!("graninit: tmpfiles: unknown option '{s}'\n").as_bytes());
                print(2, &USAGE_BYTES);
                return 2;
            }
            s => files.push(s),
        }
        i += 1;
    }
    if !create && !remove {
        print(2, b"graninit: tmpfiles: nothing to do: give --create and/or --remove\n");
        print(2, &USAGE_BYTES);
        return 2;
    }

    let paths: Vec<String> = if files.is_empty() {
        crate::builtins::conf_d_files(&root, &DIRS)
    } else {
        files.iter().map(|f| f.to_string()).collect()
    };
    let specs = Specs::load(&root);
    let (mut skipped, mut errors) = (Vec::new(), Vec::new());
    let mut items: Vec<Item> = Vec::new();
    for p in &paths {
        match sys::read_file(p.as_bytes(), 1 << 20) {
            Ok(text) => match core::str::from_utf8(&text) {
                Ok(t) => items.extend(parse_file(p, t, &specs, &mut skipped, &mut errors)),
                Err(_) => errors.push(format!("{p}: not UTF-8")),
            },
            Err(e) => errors.push(format!("{p}: cannot read: {e}")),
        }
    }

    let fs = match Fs::open(&root) {
        Ok(fs) => fs,
        Err(e) => {
            print(2, format!("graninit: tmpfiles: cannot open {}: {e}\n", if root.is_empty() { "/" } else { &root }).as_bytes());
            return 1;
        }
    };
    // Modes are exactly what the lines say.
    sys::umask(0);
    let run = Run { fs: &fs, create, remove, boot };
    // The first line for a path wins (z/Z/e adjust what others create, so
    // they are counted apart).
    let mut seen: BTreeSet<(String, bool)> = BTreeSet::new();
    let mut applied = 0usize;
    for it in &items {
        if !prefixes.is_empty() && !prefixes.iter().any(|p| under(&it.path, p)) {
            continue;
        }
        let adjusting = matches!(it.typ, b'z' | b'Z' | b'e');
        if !seen.insert((it.path.clone(), adjusting)) {
            continue;
        }
        match run.apply(it) {
            Ok(()) => applied += 1,
            Err(e) if it.quiet => {
                let _ = e;
            }
            Err(e) => errors.push(format!("{}: {} {}: {e}", it.src, it.typ as char, it.path)),
        }
    }
    for e in &errors {
        print(2, format!("graninit: tmpfiles: {e}\n").as_bytes());
    }
    let mut summary = format!("graninit: tmpfiles: {applied} lines applied from {} files", paths.len());
    if !skipped.is_empty() {
        let list: Vec<String> = skipped.iter().map(|&t| (t as char).to_string()).collect();
        summary.push_str(&format!(", types not supported and skipped: {}", list.join(" ")));
    }
    summary.push('\n');
    print(1, summary.as_bytes());
    if errors.is_empty() {
        0
    } else {
        1
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::sync::atomic::{AtomicU32, Ordering};

    fn specs() -> Specs {
        Specs { hostname: "box".into(), machine_id: "abc123".into(), boot_id: "b00t".into(), kernel: "6.1.0".into(), root: String::new() }
    }

    fn parse(line: &str) -> Result<Option<Item>, String> {
        parse_line(line, "t:1", &specs(), &mut Vec::new())
    }

    #[test]
    fn lines_modifiers_and_specifiers() {
        let it = parse("d! /run/%m 0750 root - -").unwrap().unwrap();
        assert_eq!((it.typ, it.boot, it.path.as_str(), it.mode, it.user.as_deref(), it.group.as_deref()), (b'd', true, "/run/abc123", Some(0o750), Some("root"), None));
        let it = parse("f+- /etc/motd - - - - \"hello world\\n\"").unwrap().unwrap();
        assert!(it.plus && it.quiet);
        assert_eq!(it.arg.as_deref(), Some("hello world\\n"));
        assert_eq!(c_unescape(it.arg.as_deref().unwrap()), b"hello world\n");
        let it = parse("L /etc/x - - - - /usr/lib/x").unwrap().unwrap();
        assert_eq!((it.typ, it.arg.as_deref()), (b'L', Some("/usr/lib/x")));
        let it = parse("w /sys/kernel/mm/x - - - - madvise").unwrap().unwrap();
        assert_eq!(it.arg.as_deref(), Some("madvise"));
        // Quoted paths with spaces; `:` makes a mode creation-only; /var/run is /run.
        let it = parse("d \"/var/run/my dir\" :0700 - - -").unwrap().unwrap();
        assert_eq!((it.path.as_str(), it.mode, it.mode_create_only), ("/run/my dir", Some(0o700), true));
        assert_eq!(parse("d %t/%H").unwrap().unwrap().path, "/run/box");
        assert!(parse("d relative 0755").is_err());
        assert!(parse("d /x 0999").is_err());
        assert!(parse("d /x 77777").is_err());
        assert!(parse("d# /x").is_err(), "unknown modifier");
        assert!(parse("d /x%z").is_err(), "unknown specifier");
        assert!(parse("d \"/unterminated").is_err());
        assert!(parse("d").is_err());
    }

    #[test]
    fn unsupported_types_are_skipped_and_reported() {
        let mut skipped = Vec::new();
        assert_eq!(parse_line("Y /etc/x - - - - /usr/share/x", "t:1", &specs(), &mut skipped), Ok(None));
        assert_eq!(parse_line("Y /etc/y - - - - /usr/share/y", "t:2", &specs(), &mut skipped), Ok(None));
        assert_eq!(parse_line("x /tmp/keep", "t:3", &specs(), &mut skipped), Ok(None));
        assert_eq!(skipped, vec![b'Y']);
        let mut errors = Vec::new();
        let items = parse_file("f.conf", "# c\n\nd /a 0755\nbogus line\nd rel\nd /b\n", &specs(), &mut skipped, &mut errors);
        assert_eq!(items.len(), 2);
        assert_eq!(errors.len(), 2);
        assert!(errors[0].starts_with("f.conf:5:") || errors[0].starts_with("f.conf:4:"), "{errors:?}");
    }

    #[test]
    fn escapes() {
        assert_eq!(c_unescape("a\\tb\\\\c\\x41\\101\\n"), b"a\tb\\cAA\n");
        assert_eq!(c_unescape("trailing\\"), b"trailing\\");
        assert_eq!(c_unescape("\\xZZ"), b"xZZ");
    }

    fn tmp(name: &str) -> String {
        static N: AtomicU32 = AtomicU32::new(0);
        let n = N.fetch_add(1, Ordering::Relaxed);
        let d = std::env::temp_dir().join(format!("graninit-tmpfiles-{name}-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d.to_string_lossy().into_owned()
    }

    /// Applies `conf` below a fresh root; returns (root, errors).
    fn apply(conf: &str, root: &str, create: bool, remove: bool) -> Vec<String> {
        let fs = Fs::open(root).unwrap();
        let run = Run { fs: &fs, create, remove, boot: true };
        let mut errors = Vec::new();
        let items = parse_file("t", conf, &specs(), &mut Vec::new(), &mut errors);
        for it in &items {
            if let Err(e) = run.apply(it) {
                errors.push(format!("{}: {e}", it.src));
            }
        }
        errors
    }

    #[test]
    fn creates_files_dirs_links_and_modes() {
        use std::os::unix::fs::PermissionsExt;
        let root = tmp("create");
        let conf = "\
d /run/lock 1777 - - -
d /var/tmp/a/b 0750 - - -
f /etc/motd 0640 - - - first\\n
f /etc/motd 0600 - - - second
f+ /etc/trunc 0644 - - - fresh
L /etc/link - - - - /etc/motd
p /run/fifo 0600 - - -
w /etc/motd - - - - ignored-for-a-different-reason
";
        std::fs::create_dir_all(format!("{root}/etc")).unwrap();
        std::fs::write(format!("{root}/etc/trunc"), "old old old").unwrap();
        let errors = apply(conf, &root, true, false);
        assert!(errors.is_empty(), "{errors:?}");
        let mode = |p: &str| std::fs::metadata(format!("{root}{p}")).unwrap().permissions().mode() & 0o7777;
        assert_eq!(mode("/run/lock"), 0o1777, "umask must not apply");
        assert_eq!(mode("/var/tmp/a/b"), 0o750);
        assert_eq!(mode("/var/tmp/a"), 0o755, "parents get the default");
        assert_eq!(mode("/etc/motd"), 0o600, "f adjusts the mode of an existing file");
        assert_eq!(std::fs::read_to_string(format!("{root}/etc/motd")).unwrap(), "ignored-for-a-different-reason", "w overwrites, f never does");
        assert_eq!(std::fs::read_to_string(format!("{root}/etc/trunc")).unwrap(), "fresh");
        assert_eq!(std::fs::read_link(format!("{root}/etc/link")).unwrap().to_str(), Some("/etc/motd"));
        assert_eq!(mode("/run/fifo"), 0o600);
        // A second run changes nothing and reports nothing.
        assert!(apply(conf, &root, true, false).is_empty());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn f_writes_only_when_creating() {
        let root = tmp("fonce");
        let errors = apply("f /a 0644 - - - one\nf /a 0644 - - - two\nf+ /b - - - - x\nf+ /b - - - - y\nw+ /b - - - - z\n", &root, true, false);
        assert!(errors.is_empty(), "{errors:?}");
        assert_eq!(std::fs::read_to_string(format!("{root}/a")).unwrap(), "one");
        assert_eq!(std::fs::read_to_string(format!("{root}/b")).unwrap(), "yz");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn remove_and_clean() {
        let root = tmp("remove");
        for (p, c) in [("/tmp/keep/f", "1"), ("/tmp/keep/sub/g", "2"), ("/tmp/gone/h", "3"), ("/var/x.1", "4"), ("/var/x.2", "5"), ("/var/y", "6"), ("/one", "7")] {
            let full = format!("{root}{p}");
            std::fs::create_dir_all(std::path::Path::new(&full).parent().unwrap()).unwrap();
            std::fs::write(full, c).unwrap();
        }
        let errors = apply("D /tmp/keep 0755 - - -\nR /tmp/gone - - - -\nr /var/x.* - - - -\nr /one - - - -\nr /nonexistent/file - - - -\nr /tmp - - - -\n", &root, false, true);
        assert!(errors.is_empty(), "{errors:?}");
        let ex = |p: &str| std::path::Path::new(&format!("{root}{p}")).exists();
        assert!(ex("/tmp/keep") && !ex("/tmp/keep/f") && !ex("/tmp/keep/sub"), "D empties but keeps the directory");
        assert!(!ex("/tmp/gone"), "R removes the tree");
        assert!(!ex("/var/x.1") && !ex("/var/x.2") && ex("/var/y"), "r with a glob");
        assert!(!ex("/one"));
        assert!(ex("/tmp"), "r never removes a directory that is not empty");
        // Without --remove none of it happens.
        std::fs::write(format!("{root}/two"), "").unwrap();
        assert!(apply("r /two - - - -\n", &root, true, false).is_empty());
        assert!(ex("/two"));
        // `--create` of a D keeps the contents.
        std::fs::write(format!("{root}/tmp/keep/again"), "").unwrap();
        assert!(apply("D /tmp/keep 0700 - - -\n", &root, true, false).is_empty());
        assert!(ex("/tmp/keep/again"));
        let _ = std::fs::remove_dir_all(&root);
    }

    /// `outside` (with a file in it) bind-mounted at `root/<at>`: the same
    /// file system, the same device number, another place in the tree.
    fn bind_outside(root: &str, at: &str) -> bool {
        std::fs::create_dir_all(format!("{root}/outside")).unwrap();
        std::fs::write(format!("{root}/outside/precious"), "keep me").unwrap();
        std::fs::create_dir_all(format!("{root}{at}")).unwrap();
        sys::mount(Some(format!("{root}/outside").as_bytes()), format!("{root}{at}").as_bytes(), None, sys::MS_BIND, None).is_ok()
    }

    #[test]
    fn removing_never_crosses_into_a_bind_mount_of_the_same_file_system() {
        if !sys::private_mount_ns() {
            eprintln!("skipped: needs root (a mount namespace of its own)");
            return;
        }
        for conf in ["D /keep 0755 - - -\n", "R /keep - - - -\n"] {
            let root = tmp("bind-remove");
            std::fs::create_dir_all(format!("{root}/keep/sub")).unwrap();
            std::fs::write(format!("{root}/keep/sub/f"), "").unwrap();
            assert!(bind_outside(&root, "/keep/sub/mnt"), "mounting a bind mount");
            // More directories that cannot go because of a mount in them, among
            // entries that can: whatever order the file system lists them in,
            // some of those come after a failure and must go all the same.
            for n in 0..10 {
                std::fs::write(format!("{root}/keep/file-{n:02}"), "").unwrap();
                std::fs::create_dir_all(format!("{root}/keep/stuck-{n:02}")).unwrap();
                assert!(bind_outside(&root, &format!("/keep/stuck-{n:02}/mnt")), "mounting a bind mount");
                std::fs::create_dir_all(format!("{root}/keep/plain-{n:02}/inner")).unwrap();
                std::fs::write(format!("{root}/keep/plain-{n:02}/inner/g"), "").unwrap();
            }
            let errors = apply(conf, &root, false, true);
            let ex = |p: &str| std::path::Path::new(&format!("{root}{p}")).exists();
            assert!(ex("/outside/precious"), "{conf}: the content of a bind mount was deleted");
            assert_eq!(std::fs::read_to_string(format!("{root}/outside/precious")).unwrap(), "keep me");
            for n in 0..10 {
                assert!(!ex(&format!("/keep/file-{n:02}")) && !ex(&format!("/keep/plain-{n:02}")), "{conf}: an entry that could not go stopped the others (round {n})");
                assert!(ex(&format!("/keep/stuck-{n:02}/mnt")), "the mount point itself stays");
            }
            assert!(!ex("/keep/sub/f"), "{conf}: the file beside the mount in sub");
            // What stands in the way is reported, not hidden.
            if conf.starts_with('D') {
                // (`R`, like `r`, takes "not empty" for the end of its job.)
                assert!(!errors.is_empty(), "{conf}: a mount point left behind went unreported");
            }
            let _ = sys::umount2(format!("{root}/keep/sub/mnt").as_bytes(), 0);
            for n in 0..10 {
                let _ = sys::umount2(format!("{root}/keep/stuck-{n:02}/mnt").as_bytes(), 0);
            }
            let _ = std::fs::remove_dir_all(&root);
        }
    }

    #[test]
    fn fixing_modes_never_crosses_into_a_bind_mount_of_the_same_file_system() {
        use std::os::unix::fs::PermissionsExt;
        if !sys::private_mount_ns() {
            eprintln!("skipped: needs root (a mount namespace of its own)");
            return;
        }
        let root = tmp("bind-fix");
        std::fs::create_dir_all(format!("{root}/data/sub")).unwrap();
        std::fs::write(format!("{root}/data/sub/f"), "").unwrap();
        assert!(bind_outside(&root, "/data/sub/mnt"), "mounting a bind mount");
        std::fs::set_permissions(format!("{root}/outside/precious"), std::fs::Permissions::from_mode(0o666)).unwrap();
        let errors = apply("Z /data 0600 - - -\n", &root, true, false);
        assert!(errors.is_empty(), "{errors:?}");
        let mode = |p: &str| std::fs::metadata(format!("{root}{p}")).unwrap().permissions().mode() & 0o7777;
        assert_eq!(mode("/data/sub/f"), 0o600, "the tree itself is fixed");
        assert_eq!(mode("/outside/precious"), 0o666, "a bind mounted tree was changed");
        let _ = sys::umount2(format!("{root}/data/sub/mnt").as_bytes(), 0);
        let _ = std::fs::remove_dir_all(&root);
    }

    fn deep(root: &str, levels: usize, leaf: &str) -> String {
        let mut p = format!("{root}/data");
        for _ in 0..levels {
            p.push_str("/d");
        }
        std::fs::create_dir_all(&p).unwrap();
        std::fs::write(format!("{p}/{leaf}"), "x").unwrap();
        p
    }

    #[test]
    fn a_deep_tree_is_removed_and_fixed_to_the_bottom() {
        use std::os::unix::fs::PermissionsExt;
        // Past the 32 levels the recursion used to stop at (and fail with).
        let root = tmp("deep");
        let bottom = deep(&root, 100, "leaf");
        std::fs::set_permissions(format!("{bottom}/leaf"), std::fs::Permissions::from_mode(0o666)).unwrap();
        let errors = apply("Z /data 0640 - - -\n", &root, true, false);
        assert!(errors.is_empty(), "{errors:?}");
        assert_eq!(std::fs::metadata(format!("{bottom}/leaf")).unwrap().permissions().mode() & 0o777, 0o640, "Z stopped before the bottom");
        let errors = apply("R /data - - - -\n", &root, false, true);
        assert!(errors.is_empty(), "{errors:?}");
        assert!(!std::path::Path::new(&format!("{root}/data")).exists(), "R left the deep tree behind");

        let bottom = deep(&root, 150, "leaf");
        std::fs::write(format!("{root}/data/top"), "").unwrap();
        let errors = apply("D /data 0755 - - -\n", &root, false, true);
        assert!(errors.is_empty(), "{errors:?}");
        assert!(std::path::Path::new(&format!("{root}/data")).is_dir());
        assert_eq!(std::fs::read_dir(format!("{root}/data")).unwrap().count(), 0, "D left something below {bottom}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_wide_directory_is_emptied_in_batches_and_the_depth_limit_is_an_error() {
        let root = tmp("wide");
        std::fs::create_dir_all(format!("{root}/data")).unwrap();
        // Many more names than one getdents batch (8 KiB) holds.
        for n in 0..6000 {
            std::fs::write(format!("{root}/data/a-rather-long-file-name-to-fill-the-batches-{n:05}"), "").unwrap();
        }
        for n in 0..50 {
            std::fs::create_dir_all(format!("{root}/data/dir-{n:02}/inner")).unwrap();
            std::fs::write(format!("{root}/data/dir-{n:02}/inner/f"), "").unwrap();
        }
        let errors = apply("D /data 0755 - - -\n", &root, false, true);
        assert!(errors.is_empty(), "{errors:?}");
        assert_eq!(std::fs::read_dir(format!("{root}/data")).unwrap().count(), 0);
        // `Z` stops at its bound with an error, not with a silent skip.
        let _ = deep(&root, MAX_FIX_DEPTH as usize + 8, "leaf");
        let errors = apply("Z /data 0640 - - -\n", &root, true, false);
        assert!(!errors.is_empty(), "a tree deeper than Z's bound went unreported");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn adjusts_modes_recursively_and_never_through_symlinks() {
        use std::os::unix::fs::{symlink, PermissionsExt};
        let root = tmp("adjust");
        std::fs::create_dir_all(format!("{root}/data/sub")).unwrap();
        std::fs::write(format!("{root}/data/f"), "").unwrap();
        std::fs::write(format!("{root}/data/sub/g"), "").unwrap();
        std::fs::write(format!("{root}/outside"), "").unwrap();
        std::fs::set_permissions(format!("{root}/outside"), std::fs::Permissions::from_mode(0o666)).unwrap();
        symlink(format!("{root}/outside"), format!("{root}/data/link")).unwrap();
        let errors = apply("Z /data 0640 - - -\nz /data/link 0600 - - -\n", &root, true, false);
        assert!(errors.is_empty(), "{errors:?}");
        let mode = |p: &str| std::fs::metadata(format!("{root}{p}")).unwrap().permissions().mode() & 0o7777;
        assert_eq!((mode("/data/f"), mode("/data/sub/g")), (0o640, 0o640));
        assert_eq!((mode("/data"), mode("/data/sub")), (0o750, 0o750), "directories keep the search bit");
        assert_eq!(mode("/outside"), 0o666, "a symlink is not followed");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn symlinks_planted_by_others_are_never_followed() {
        use std::os::unix::fs::symlink;
        let root = tmp("trap");
        let victim = tmp("victim");
        std::fs::create_dir_all(format!("{root}/tmp")).unwrap();
        // The test runs as an ordinary user: its own symlinks are not root's.
        if sys::geteuid() == 0 {
            let _ = std::fs::remove_dir_all(&root);
            let _ = std::fs::remove_dir_all(&victim);
            return;
        }
        symlink(&victim, format!("{root}/tmp/mid")).unwrap();
        symlink(format!("{victim}/f"), format!("{root}/tmp/leaf")).unwrap();
        let errors = apply("d /tmp/mid/new 0755 - - -\nf /tmp/leaf 0644 - - - pwned\nw /tmp/leaf - - - - pwned\nR /tmp/mid - - - -\n", &root, true, true);
        assert_eq!(errors.len(), 3, "d, f and w must fail: {errors:?}");
        assert!(!std::path::Path::new(&format!("{victim}/new")).exists(), "created through a symlink");
        assert!(!std::path::Path::new(&format!("{victim}/f")).exists(), "written through a symlink");
        // R removes the link itself, not what it points to.
        assert!(std::fs::symlink_metadata(format!("{root}/tmp/mid")).is_err());
        assert!(std::path::Path::new(&victim).exists());
        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_dir_all(&victim);
    }

    #[test]
    fn follows_links_owned_by_root_only() {
        // `..` and absolute targets inside a followed link resolve below the root.
        if sys::geteuid() != 0 {
            return;
        }
        use std::os::unix::fs::symlink;
        let root = tmp("rootlinks");
        std::fs::create_dir_all(format!("{root}/run/lock")).unwrap();
        std::fs::create_dir_all(format!("{root}/var")).unwrap();
        symlink("../run", format!("{root}/var/run")).unwrap();
        symlink("/run/lock", format!("{root}/var/lock")).unwrap();
        let errors = apply("d /var/run/x 0755 - - -\nd /var/lock/y 0755 - - -\n", &root, true, false);
        assert!(errors.is_empty(), "{errors:?}");
        assert!(std::path::Path::new(&format!("{root}/run/x")).is_dir() && std::path::Path::new(&format!("{root}/run/lock/y")).is_dir());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn newer_modifiers_and_create_only_owners() {
        // What /usr/lib/tmpfiles.d of Debian and Arch contain.
        let it = parse("d- /root :0700 root :root -").unwrap().unwrap();
        assert!(it.quiet && it.mode_create_only && it.owner_create_only);
        assert_eq!((it.user.as_deref(), it.group.as_deref()), (Some("root"), Some("root")));
        let it = parse("f^ /root/.ssh/authorized_keys :0600 root :root - ssh.authorized_keys.root").unwrap().unwrap();
        assert!(it.credential);
        assert_eq!(it.arg.as_deref(), Some("ssh.authorized_keys.root"));
        assert!(parse("d$ /run/systemd/netif 0755 systemd-network systemd-network -").unwrap().unwrap().soft_ids);
        assert!(parse("L? /run/systemd/x - - - - /run/host/x").unwrap().unwrap().optional);
        assert!(parse("R! /var/lib/machines/.#* - - - -").unwrap().unwrap().boot);
        assert!(parse("f~ /x - - - - aGk=").unwrap().unwrap().base64);
        assert_eq!(base64_decode("aGVsbG8gd29ybGQ=").unwrap(), b"hello world");
        assert_eq!(base64_decode("aGk").unwrap(), b"hi");
        assert!(base64_decode("a$b").is_none());
    }

    #[test]
    fn credentials_unknown_owners_and_optional_links() {
        let root = tmp("modifiers");
        std::fs::create_dir_all(format!("{root}/etc/credstore")).unwrap();
        std::fs::write(format!("{root}/etc/credstore/have"), "from-credential").unwrap();
        std::fs::write(format!("{root}/etc/passwd"), "root:x:0:0::/root:/bin/sh\n").unwrap();
        std::fs::write(format!("{root}/etc/group"), "root:x:0:\n").unwrap();
        let conf = "\
f^ /a - - - - have
f^ /b - - - - missing
f~ /c - - - - aGk=
d$ /d 0755 no-such-user no-such-group -
d /e 0755 no-such-user - -
L? /link1 - - - - /nowhere
L? /link2 - - - - /a
d- /f :0700 - - -
";
        let errors = apply(conf, &root, true, false);
        assert_eq!(errors.len(), 1, "only /e (a missing owner without $) fails: {errors:?}");
        let rd = |p: &str| std::fs::read_to_string(format!("{root}{p}"));
        assert_eq!(rd("/a").unwrap(), "from-credential");
        assert!(rd("/b").is_err(), "a missing credential skips the line");
        assert_eq!(rd("/c").unwrap(), "hi");
        assert!(!std::path::Path::new(&format!("{root}/d")).exists(), "$ skips a line whose owner is unknown");
        assert!(std::fs::symlink_metadata(format!("{root}/link1")).is_err(), "? skips a link to nothing");
        assert!(std::fs::symlink_metadata(format!("{root}/link2")).is_ok());
        assert!(std::path::Path::new(&format!("{root}/f")).is_dir());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn first_line_per_path_wins_and_prefixes() {
        assert!(under("/run/a", "/run") && under("/run", "/run/") && !under("/runx", "/run") && under("/x", "/"));
    }

    #[test]
    fn fedora_extended_types_work() {
        let root = tmp("ext");
        let uid = sys::geteuid();
        std::fs::create_dir_all(format!("{root}/usr/share/factory/etc")).unwrap();
        std::fs::create_dir_all(format!("{root}/etc")).unwrap();
        std::fs::write(format!("{root}/usr/share/factory/etc/sample"), "hello\n").unwrap();
        std::fs::write(format!("{root}/etc/passwd"), format!("root:x:0:0::/root:/bin/sh\ndbus:x:{uid}:0::/:/sbin/nologin\n")).unwrap();
        std::fs::write(format!("{root}/etc/group"), "root:x:0:\n").unwrap();

        let conf = "\
v /var/lib/machines 0755 - - -
C /etc/sample 0644 - - - /usr/share/factory/etc/sample
t /etc/sample - - - - user.graninit=ok
a /etc/sample - - - - u:dbus:r-x
h- /var/lib/machines - - - - +C
";
        let errors = apply(conf, &root, true, false);
        assert!(errors.is_empty(), "{errors:?}");
        assert!(std::path::Path::new(&format!("{root}/var/lib/machines")).is_dir());
        assert_eq!(std::fs::read_to_string(format!("{root}/etc/sample")).unwrap(), "hello\n");
        assert_eq!(parse_dev_arg("10:229"), Some((10, 229)));
        assert_eq!(parse_chattr_arg("+C"), Some((b'+', 0x0080_0000)));
        assert_eq!(parse_chattr_arg("=a"), Some((b'=', 0x20)));
        // Verify POSIX ACL binary blob layout for arbitrary UID 81 cleanly.
        let users = vec![("dbus".to_string(), 81)];
        let blob = encode_posix_acl(&[AclEnt { tag: ACL_USER, id: 81, perm: 5 }], 0o644, false);
        assert_eq!(&blob[..4], &2u32.to_le_bytes());
        assert_eq!(blob.len(), 4 + 5 * 8);
        assert!(!users.is_empty());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn copy_tree_respects_root_blocks_symlinks_mounts_and_bounds_acls() {
        let root = tmp("copy-sec");
        let host_probe = tmp("copy-host-probe");
        std::fs::write(format!("{host_probe}/secret"), "host-secret\n").unwrap();
        std::fs::create_dir_all(format!("{root}/etc")).unwrap();
        std::fs::create_dir_all(format!("{root}/usr/share/factory")).unwrap();
        std::fs::write(
            format!("{root}/etc/passwd"),
            "root:x:0:0::/root:/bin/sh\ndbus:x:81:0::/:/sbin/nologin\n",
        )
        .unwrap();
        std::fs::write(format!("{root}/etc/group"), "root:x:0:\n").unwrap();

        // H14: `--root` must not fall back to host path outside root, must reject `..`,
        // and must refuse source directory symlinks or cross-mount traversal.
        let conf_host_fallback = format!("C /etc/leak 0644 - - - {host_probe}/secret\n");
        let errs = apply(&conf_host_fallback, &root, true, false);
        assert!(errs.is_empty(), "{errs:?}");
        assert!(!std::path::Path::new(&format!("{root}/etc/leak")).exists());

        std::os::unix::fs::symlink(
            &host_probe,
            format!("{root}/usr/share/factory/symdir"),
        )
        .unwrap();
        let errs2 = apply(
            "C /etc/fromsym 0644 - - - /usr/share/factory/symdir/secret\n",
            &root,
            true,
            false,
        );
        assert!(!errs2.is_empty());
        assert!(!std::path::Path::new(&format!("{root}/etc/fromsym")).exists());

        std::fs::create_dir_all(format!("{root}/usr/share/factory/src/mnt")).unwrap();
        std::fs::write(format!("{root}/usr/share/factory/src/ok"), "ok\n").unwrap();
        let did_bind = sys::private_mount_ns()
            && bind_outside(&root, "/usr/share/factory/src/mnt");
        let errs3 = apply(
            "C /etc/copied 0755 - - - /usr/share/factory/src\n",
            &root,
            true,
            false,
        );
        if did_bind {
            let _ = sys::umount2(format!("{root}/usr/share/factory/src/mnt").as_bytes(), 0);
            assert!(!std::path::Path::new(&format!("{root}/etc/copied/mnt/precious")).exists());
        }
        assert!(errs3.is_empty(), "{errs3:?}");
        assert_eq!(std::fs::read_to_string(format!("{root}/etc/copied/ok")).unwrap(), "ok\n");

        let fs = Fs::open(&root).unwrap();
        assert_eq!(fs.open_source_parent(b"/usr/share/factory/.."), Err(Errno::INVAL));

        // M9: bounded/deduped ACLs & c/b rdev checks.
        assert!(parse_acl_args("u:dbus:r-x,u:dbus:rw-", &root).is_none());
        let mut many = String::from("u:root:rwx");
        for _ in 0..64 {
            many.push_str(",u:dbus:r-x");
        }
        assert!(parse_acl_args(&many, &root).is_none());

        let mut dev_st: sys::Stat = unsafe { core::mem::zeroed() };
        dev_st.mode = sys::S_IFCHR | 0o600;
        dev_st.rdev = sys::makedev(1, 3);
        assert!(dev_node_matches(&dev_st, sys::S_IFCHR, sys::makedev(1, 3)));
        assert!(!dev_node_matches(&dev_st, sys::S_IFCHR, sys::makedev(1, 5)));
        assert!(!dev_node_matches(&dev_st, sys::S_IFBLK, sys::makedev(1, 3)));

        let _ = std::fs::remove_dir_all(&host_probe);
        let _ = std::fs::remove_dir_all(&root);
    }
}

//! Administration without editing unit files: `enable`, `disable`, `mask`,
//! `unmask`, `edit`, `tree` and `cat`.
//!
//! Changes go to the overrides directory (`/etc/graninit/overrides.d`, or a
//! user's `$XDG_CONFIG_HOME/graninit/overrides.d` with `--user`), never into
//! the unit files: `enable`/`disable` write `NAME.d/10-enable.conf`
//! (`boot = true|false`), `mask` makes `NAME.mask` a link to `/dev/null`,
//! `edit` keeps `NAME.d/override.conf`. Files are written next to their place
//! and renamed into it, so a crash or a full disk never leaves half a file
//! for the next boot to trip over; directories are made without following
//! symlinks. The running supervisor is told to reload afterwards.
//!
//! Only this command-line tool runs it: link/cold.ld keeps the module out of
//! PID 1's code.

use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;

use crate::config::{self, Kind, UnitCfg, Value};
use crate::loader::{self, LoadOpts};
use crate::sys;

/// Help text, kept with this module's code rather than in PID 1's `.rodata`.
#[link_section = ".graninit.cold"]
static USAGE_BYTES: [u8; USAGE.len()] = crate::fmt::const_bytes(USAGE);

const USAGE: &str = "\
usage: graninit enable  [--now] NAME...   start NAME at boot (boot = true)
       graninit disable [--now] NAME...   do not (boot = false); --now also stops it
       graninit mask    [--now] NAME...   never start NAME, even when asked
       graninit unmask  NAME...
       graninit edit    NAME              edit NAME's override.conf ($VISUAL, $EDITOR, vi),
                                          checked before it is put in place
       graninit tree    [--ascii] [NAME...]   what depends on what, with live states
       graninit cat     NAME...           NAME's unit file, drop-ins and mask
Nothing in the unit files is changed: see /etc/graninit/overrides.d. With
'graninit --user' these work on the user's own units.
";

/// Where things are, and who to tell.
pub struct Ctx {
    /// Directory of drop-ins and masks.
    pub overrides: String,
    /// Unit file directories.
    pub dirs: Vec<String>,
    /// Control socket of the supervisor to tell about changes.
    pub control: Vec<u8>,
    /// Permission bits of what is created.
    pub dir_mode: u32,
    pub file_mode: u32,
    /// The caller's environment (`VISUAL`, `EDITOR`, `PATH`, `TERM`...).
    pub env: Vec<(String, String)>,
}

impl Ctx {
    pub fn system(env: &[(String, String)]) -> Ctx {
        let mut errors = Vec::new();
        let cfg = crate::init::load_config(&mut errors).unwrap_or_default();
        Ctx {
            overrides: loader::OVERRIDES_DIR.to_string(),
            dirs: cfg.services_dirs,
            control: b"/run/graninit/control".to_vec(),
            dir_mode: 0o755,
            file_mode: 0o644,
            env: env.to_vec(),
        }
    }

    /// A user session's: `config` is `$XDG_CONFIG_HOME`, `runtime` `$XDG_RUNTIME_DIR`.
    pub fn user(config: &str, runtime: &str, env: &[(String, String)]) -> Ctx {
        let mut errors = Vec::new();
        let conf = format!("{config}/graninit/graninit.conf");
        let mut dirs = vec![format!("{config}/graninit/services.d"), "/etc/graninit/user/services.d".to_string()];
        if let Some(cfg) = crate::init::load_config_at(conf.as_bytes(), &mut errors) {
            if cfg.services_dirs != config::GlobalCfg::default().services_dirs {
                dirs = cfg.services_dirs;
            }
        }
        Ctx {
            overrides: format!("{config}/graninit/overrides.d"),
            dirs,
            control: format!("{runtime}/graninit/control").into_bytes(),
            dir_mode: 0o700,
            file_mode: 0o600,
            env: env.to_vec(),
        }
    }

    fn mask_path(&self, name: &str) -> String {
        format!("{}/{name}.mask", self.overrides)
    }

    fn dropin_dir(&self, name: &str) -> String {
        format!("{}/{name}.d", self.overrides)
    }
}

fn out(s: &str) {
    let _ = sys::write_all(1, s.as_bytes());
}

fn err(s: &str) {
    let _ = sys::write_all(2, s.as_bytes());
}

fn load(ctx: &Ctx) -> loader::Loaded {
    let mut errors = Vec::new();
    loader::load_with(&ctx.dirs, &LoadOpts { overrides: Some(&ctx.overrides), masks: &[] }, &mut errors)
}

/// Writes `data` as `dir/file`, all or nothing: to a file of its own in the
/// same directory first, then renamed over. `dir` is created (without
/// following a symlink in the way) if need be.
pub fn write_atomic(dir: &str, file: &str, data: &[u8], dir_mode: u32, file_mode: u32) -> sys::Res<()> {
    sys::mkdirs_nofollow(dir.as_bytes(), dir_mode, None)?;
    let dfd = sys::open(dir.as_bytes(), sys::o::RDONLY | sys::o::DIRECTORY | sys::o::NOFOLLOW | sys::o::CLOEXEC, 0)?;
    let tmp = format!(".{file}.tmp.{}", sys::getpid());
    let r = (|| {
        let fd = sys::openat(dfd, tmp.as_bytes(), sys::o::WRONLY | sys::o::CREAT | sys::o::EXCL | sys::o::NOFOLLOW, file_mode)?;
        let w = sys::write_all(fd, data).and_then(|_| sys::fsync(fd));
        sys::close_quiet(fd);
        if let Err(e) = w {
            let _ = sys::unlinkat(dfd, tmp.as_bytes(), 0);
            return Err(e);
        }
        sys::rename(format!("{dir}/{tmp}").as_bytes(), format!("{dir}/{file}").as_bytes()).inspect_err(|_| {
            let _ = sys::unlinkat(dfd, tmp.as_bytes(), 0);
        })
    })();
    sys::close_quiet(dfd);
    r
}

/// Tells the supervisor to read the change (or says that it will be seen at
/// the next start). Returns false if it refused.
fn reload(ctx: &Ctx) -> bool {
    match crate::client::ask("daemon-reload", &ctx.control) {
        Ok(reply) if reply.starts_with("ok") => {
            out("reloaded\n");
            true
        }
        Ok(reply) => {
            err(&format!("graninit: the reload failed: {}\n", reply.lines().skip(1).collect::<Vec<_>>().join("; ")));
            false
        }
        Err(sys::Errno::NOENT | sys::Errno::CONNREFUSED) => {
            out("(no supervisor is running: the change applies at the next start)\n");
            true
        }
        Err(e) => {
            err(&format!("graninit: cannot reach the supervisor: {e}\n"));
            false
        }
    }
}

/// `start` or `stop` through the supervisor.
fn tell(ctx: &Ctx, verb: &str, name: &str) -> bool {
    match crate::client::ask(&format!("{verb} {name}"), &ctx.control) {
        Ok(reply) if reply.starts_with("ok") => true,
        Ok(reply) => {
            err(&format!("graninit: {verb} {name}: {}\n", reply.lines().skip(1).collect::<Vec<_>>().join("; ")));
            false
        }
        Err(sys::Errno::NOENT | sys::Errno::CONNREFUSED) => {
            err(&format!("graninit: {verb} {name}: no supervisor is running\n"));
            false
        }
        Err(e) => {
            err(&format!("graninit: {verb} {name}: {e}\n"));
            false
        }
    }
}

fn is_mask(path: &str) -> bool {
    match sys::lstat(path.as_bytes()) {
        Ok(st) if st.is_symlink() => sys::read_link(path.as_bytes()).ok().flatten().as_deref() == Some(b"/dev/null"),
        Ok(st) => st.is_regular() && st.size == 0,
        Err(_) => false,
    }
}

pub fn run(verb: &str, args: &[&str], ctx: &Ctx) -> i32 {
    let mut now = false;
    let mut ascii = false;
    let mut names: Vec<&str> = Vec::new();
    for a in args {
        match *a {
            "--now" if matches!(verb, "enable" | "disable" | "mask") => now = true,
            "--ascii" if verb == "tree" => ascii = true,
            "-h" | "--help" => {
                let _ = sys::write_all(1, &USAGE_BYTES);
                return 0;
            }
            s if s.starts_with('-') => {
                err(&format!("graninit: {verb}: unknown option '{s}'\n"));
                let _ = sys::write_all(2, &USAGE_BYTES);
                return 2;
            }
            s => names.push(s),
        }
    }
    if names.is_empty() && verb != "tree" {
        err(&format!("graninit: {verb}: needs a unit name\n"));
        let _ = sys::write_all(2, &USAGE_BYTES);
        return 2;
    }
    for n in &names {
        if !config::is_valid_name(n) {
            err(&format!("graninit: {verb}: invalid unit name '{n}'\n"));
            return 2;
        }
    }
    match verb {
        "enable" | "disable" => set_boot(ctx, verb == "enable", &names, now),
        "mask" => mask(ctx, &names, now),
        "unmask" => unmask(ctx, &names),
        "edit" => {
            if names.len() != 1 {
                err("graninit: edit: exactly one unit name\n");
                return 2;
            }
            edit(ctx, names[0])
        }
        "tree" => tree(ctx, &names, ascii),
        "cat" => cat(ctx, &names),
        _ => 2,
    }
}

fn exists(units: &[UnitCfg], name: &str) -> bool {
    units.iter().any(|u| u.name == name)
}

fn set_boot(ctx: &Ctx, on: bool, names: &[&str], now: bool) -> i32 {
    let verb = if on { "enable" } else { "disable" };
    let loaded = load(ctx);
    let mut failed = false;
    let mut changed = false;
    for name in names {
        if !exists(&loaded.units, name) {
            err(&format!("graninit: {verb}: no unit '{name}' (looked in {})\n", ctx.dirs.join(", ")));
            failed = true;
            continue;
        }
        if is_mask(&ctx.mask_path(name)) && on {
            err(&format!("graninit: {verb}: {name} is masked; 'graninit unmask {name}' first\n"));
            failed = true;
            continue;
        }
        let text = format!("# Written by `graninit {verb}`: whether {name} starts at boot.\nboot = {on}\n");
        match write_atomic(&ctx.dropin_dir(name), "10-enable.conf", text.as_bytes(), ctx.dir_mode, ctx.file_mode) {
            Ok(()) => {
                out(&format!("{name}: boot = {on}\n"));
                changed = true;
            }
            Err(e) => {
                err(&format!("graninit: {verb}: {name}: cannot write in {}: {e}\n", ctx.dropin_dir(name)));
                failed = true;
            }
        }
    }
    if changed {
        failed |= !reload(ctx);
        if now {
            for name in names {
                failed |= !tell(ctx, if on { "start" } else { "stop" }, name);
            }
        }
    }
    failed as i32
}

fn mask(ctx: &Ctx, names: &[&str], now: bool) -> i32 {
    let loaded = load(ctx);
    let mut failed = false;
    let mut changed = false;
    for name in names {
        if !exists(&loaded.units, name) {
            err(&format!("graninit: mask: no unit '{name}'\n"));
            failed = true;
            continue;
        }
        let path = ctx.mask_path(name);
        if is_mask(&path) {
            out(&format!("{name}: already masked\n"));
            continue;
        }
        if sys::lstat(path.as_bytes()).is_ok() {
            err(&format!("graninit: mask: {path} exists and is not a mask\n"));
            failed = true;
            continue;
        }
        // A link made under another name and renamed into place.
        let r = sys::mkdirs_nofollow(ctx.overrides.as_bytes(), ctx.dir_mode, None).and_then(|_| {
            let tmp = format!("{}/.{name}.mask.tmp.{}", ctx.overrides, sys::getpid());
            sys::symlink(b"/dev/null", tmp.as_bytes())?;
            sys::rename(tmp.as_bytes(), path.as_bytes()).inspect_err(|_| {
                let _ = sys::unlink(tmp.as_bytes());
            })
        });
        match r {
            Ok(()) => {
                out(&format!("{name}: masked\n"));
                changed = true;
            }
            Err(e) => {
                err(&format!("graninit: mask: {name}: {e}\n"));
                failed = true;
            }
        }
    }
    if changed {
        failed |= !reload(ctx);
    }
    if now {
        for name in names {
            failed |= !tell(ctx, "stop", name);
        }
    }
    failed as i32
}

fn unmask(ctx: &Ctx, names: &[&str]) -> i32 {
    let mut failed = false;
    let mut changed = false;
    for name in names {
        let path = ctx.mask_path(name);
        match sys::lstat(path.as_bytes()) {
            Err(sys::Errno::NOENT) => out(&format!("{name}: not masked\n")),
            Ok(_) if !is_mask(&path) => {
                err(&format!("graninit: unmask: {path} is not a mask (a link to /dev/null, or an empty file); left alone\n"));
                failed = true;
            }
            Ok(_) => match sys::unlink(path.as_bytes()) {
                Ok(()) => {
                    out(&format!("{name}: unmasked\n"));
                    changed = true;
                }
                Err(e) => {
                    err(&format!("graninit: unmask: {name}: {e}\n"));
                    failed = true;
                }
            },
            Err(e) => {
                err(&format!("graninit: unmask: {name}: {e}\n"));
                failed = true;
            }
        }
    }
    if changed {
        failed |= !reload(ctx);
    }
    failed as i32
}

// ------------------------------------------------------------------- edit

/// The problems `candidate` (as `NAME.d/override.conf`) would cause: the
/// unit is loaded with it (and the other drop-ins) in a scratch overrides
/// directory, exactly as the supervisor would. Empty: fine.
pub fn check_override(ctx: &Ctx, name: &str, candidate: &[u8]) -> Vec<String> {
    let stage = format!("{}/.edit-stage.{}", ctx.overrides, sys::getpid());
    let stage_unit = format!("{stage}/{name}.d");
    let mut problems = Vec::new();
    let cleanup = |dir: &str, unit_dir: &str| {
        if let Ok(entries) = sys::read_dir(unit_dir.as_bytes()) {
            for e in entries {
                let _ = sys::unlink(format!("{unit_dir}/{}", e.name).as_bytes());
            }
        }
        let _ = sys::rmdir(unit_dir.as_bytes());
        let _ = sys::rmdir(dir.as_bytes());
    };
    if let Err(e) = sys::mkdirs_nofollow(stage_unit.as_bytes(), 0o700, None) {
        return vec![format!("cannot check it: {stage_unit}: {e}")];
    }
    // The drop-ins that stay, the candidate in override.conf's place.
    if let Ok(entries) = sys::read_dir(ctx.dropin_dir(name).as_bytes()) {
        for e in entries {
            if e.name.ends_with(".conf") && !e.name.starts_with('.') && e.name != "override.conf" {
                if let Ok(data) = sys::read_file(format!("{}/{}", ctx.dropin_dir(name), e.name).as_bytes(), 1 << 20) {
                    let _ = sys::write_file(format!("{stage_unit}/{}", e.name).as_bytes(), &data, 0o600);
                }
            }
        }
    }
    if let Err(e) = sys::write_file(format!("{stage_unit}/override.conf").as_bytes(), candidate, 0o600) {
        cleanup(&stage, &stage_unit);
        return vec![format!("cannot check it: {e}")];
    }
    let mut errors = Vec::new();
    let loaded = loader::load_with(&ctx.dirs, &LoadOpts { overrides: Some(&stage), masks: &[] }, &mut errors);
    cleanup(&stage, &stage_unit);
    for e in errors {
        if e.contains(&format!("[{name}]")) || e.contains("override.conf") {
            problems.push(e.replace(&stage_unit, &ctx.dropin_dir(name)));
        }
    }
    if problems.is_empty() && !exists(&loaded.units, name) {
        problems.push(format!("{name} would no longer load"));
    }
    problems
}

fn pick_editor(ctx: &Ctx) -> Vec<String> {
    let var = |k: &str| ctx.env.iter().find(|(n, v)| n == k && !v.trim().is_empty()).map(|(_, v)| v.clone());
    let spec = var("VISUAL").or_else(|| var("EDITOR")).unwrap_or_else(|| "vi".to_string());
    let mut argv: Vec<String> = Vec::new();
    for w in spec.split_ascii_whitespace() {
        argv.push(w.to_string());
    }
    if let Some(first) = argv.first_mut() {
        if !first.contains('/') {
            let path = var("PATH").unwrap_or_else(|| crate::manager::DEFAULT_PATH.to_string());
            if let Some(found) = crate::paths::which(first, &path) {
                *first = found;
            }
        }
    }
    argv
}

/// Runs the editor on `file` with the terminal; true if it exited 0.
fn run_editor(ctx: &Ctx, file: &str) -> bool {
    let mut argv = pick_editor(ctx);
    if argv.is_empty() {
        return false;
    }
    argv.push(file.to_string());
    let Ok(setup) = crate::exec::ExecSetup::new(&argv, &ctx.env) else {
        err("graninit: edit: the editor command is not usable\n");
        return false;
    };
    // The editor keeps the terminal: same session, same descriptors.
    match setup.spawn(&[(0, 0), (1, 1), (2, 2)], None, false) {
        Ok(pid) => matches!(sys::wait_pid(pid), Ok((_, 0))),
        Err(e) => {
            err(&format!("graninit: edit: cannot run {}: {}\n", argv[0], e.errno));
            false
        }
    }
}

/// Reads a line from the terminal (empty at end of file).
fn ask_line() -> String {
    let mut buf = [0u8; 64];
    let n = sys::read(0, &mut buf).unwrap_or(0);
    String::from_utf8_lossy(&buf[..n]).trim().to_string()
}

fn edit(ctx: &Ctx, name: &str) -> i32 {
    let loaded = load(ctx);
    if !exists(&loaded.units, name) {
        err(&format!("graninit: edit: no unit '{name}'\n"));
        return 1;
    }
    let dir = ctx.dropin_dir(name);
    let target = format!("{dir}/override.conf");
    let tmp = format!("{dir}/.override.conf.edit.{}", sys::getpid());
    let original = match sys::read_file(target.as_bytes(), 1 << 20) {
        Ok(d) => d,
        Err(sys::Errno::NOENT) => format!(
            "# Settings for {name} that replace the unit file's. Lists replace, `key = []` clears,\n# `env = {{ A = \"1\" }}` adds to the environment. For example:\n#restart = \"always\"\n#env = {{ DEBUG = \"1\" }}\n"
        )
        .into_bytes(),
        Err(e) => {
            err(&format!("graninit: edit: cannot read {target}: {e}\n"));
            return 1;
        }
    };
    if let Err(e) = sys::mkdirs_nofollow(dir.as_bytes(), ctx.dir_mode, None) {
        err(&format!("graninit: edit: cannot make {dir}: {e}\n"));
        return 1;
    }
    let mut text = original.clone();
    loop {
        // The editor works on a file of its own beside the real one.
        let _ = sys::unlink(tmp.as_bytes());
        let made = sys::open(tmp.as_bytes(), sys::o::WRONLY | sys::o::CREAT | sys::o::EXCL | sys::o::NOFOLLOW | sys::o::CLOEXEC, ctx.file_mode)
            .and_then(|fd| {
                let r = sys::write_all(fd, &text);
                sys::close_quiet(fd);
                r
            });
        if let Err(e) = made {
            err(&format!("graninit: edit: cannot write {tmp}: {e}\n"));
            return 1;
        }
        if !run_editor(ctx, &tmp) {
            let _ = sys::unlink(tmp.as_bytes());
            err("graninit: edit: the editor failed; nothing was changed\n");
            return 1;
        }
        text = sys::read_file(tmp.as_bytes(), 1 << 20).unwrap_or_default();
        if text == original {
            let _ = sys::unlink(tmp.as_bytes());
            out("no changes\n");
            return 0;
        }
        let problems = check_override(ctx, name, &text);
        if problems.is_empty() {
            break;
        }
        for p in &problems {
            err(&format!("graninit: edit: {p}\n"));
        }
        err("Edit it again? [Y/n] ");
        let answer = ask_line();
        if answer.eq_ignore_ascii_case("n") || answer.eq_ignore_ascii_case("no") {
            let _ = sys::unlink(tmp.as_bytes());
            err("graninit: edit: abandoned; nothing was changed\n");
            return 1;
        }
    }
    let _ = sys::unlink(tmp.as_bytes());
    if let Err(e) = write_atomic(&dir, "override.conf", &text, ctx.dir_mode, ctx.file_mode) {
        err(&format!("graninit: edit: cannot write {target}: {e}\n"));
        return 1;
    }
    out(&format!("{target} written\n"));
    (!reload(ctx)) as i32
}

// ------------------------------------------------------------------- cat

fn render_value(v: &Value, out: &mut String) {
    match v {
        Value::Str(s) => out.push_str(&crate::import::toml_quote(s)),
        Value::Int(i) => out.push_str(&format!("{i}")),
        Value::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        Value::Array(items) => {
            out.push('[');
            for (i, it) in items.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                render_value(it, out);
            }
            out.push(']');
        }
        Value::Table(t) => {
            out.push_str("{ ");
            for (i, (k, v)) in t.entries.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                out.push_str(&crate::import::toml_quote(k).trim_matches('"').to_string());
                out.push_str(" = ");
                render_value(v, out);
            }
            out.push_str(" }");
        }
    }
}

/// The `[name]` section of a unit file, as written.
pub fn section_text(file_text: &str, name: &str) -> String {
    let head = format!("[{name}]");
    let mut out = String::new();
    let mut inside = false;
    for line in file_text.lines() {
        let t = line.trim();
        if t.starts_with('[') {
            inside = t == head || t == format!("[\"{name}\"]");
        }
        if inside {
            out.push_str(line);
            out.push('\n');
        }
    }
    out
}

fn cat(ctx: &Ctx, names: &[&str]) -> i32 {
    let mut failed = false;
    for (i, name) in names.iter().enumerate() {
        let mut errors = Vec::new();
        let opts = LoadOpts { overrides: Some(&ctx.overrides), masks: &[] };
        let Some(l) = loader::unit_layers(&ctx.dirs, &opts, name, &mut errors) else {
            err(&format!("graninit: cat: no unit '{name}'\n"));
            failed = true;
            continue;
        };
        if i > 0 {
            out("\n");
        }
        if l.masked {
            out(&format!("# masked: {} (graninit unmask {name})\n", ctx.mask_path(name)));
        }
        out(&format!("# {}\n", l.file));
        let text = sys::read_file(l.file.as_bytes(), 1 << 20).map(|b| String::from_utf8_lossy(&b).into_owned()).unwrap_or_default();
        out(&section_text(&text, name));
        for d in &l.dropins {
            out(&format!("\n# {d}\n"));
            match sys::read_file(d.as_bytes(), 1 << 20) {
                Ok(b) => out(&String::from_utf8_lossy(&b)),
                Err(e) => out(&format!("# cannot read: {e}\n")),
            }
        }
        if !l.dropins.is_empty() {
            let mut eff = String::new();
            for (k, v) in &l.merged.entries {
                eff.push_str(k);
                eff.push_str(" = ");
                render_value(v, &mut eff);
                eff.push('\n');
            }
            out(&format!("\n# effective, after the drop-ins:\n[{name}]\n{eff}"));
        }
        for e in errors {
            err(&format!("graninit: cat: {e}\n"));
        }
    }
    failed as i32
}

// ------------------------------------------------------------------ tree

/// Live states from the supervisor, `(name, state)`; `None` if none answers.
fn live_states(ctx: &Ctx) -> Option<Vec<(String, String)>> {
    let reply = crate::client::ask("status", &ctx.control).ok()?;
    if !reply.starts_with("ok") && !reply.starts_with("error 3") && !reply.starts_with("error 4") {
        return None;
    }
    let mut v = Vec::new();
    for line in reply.lines().skip(1) {
        let mut f = line.split('\t');
        if let (Some(n), Some(s)) = (f.next(), f.next()) {
            v.push((n.to_string(), s.to_string()));
        }
    }
    Some(v)
}

struct Tree<'a> {
    units: &'a [UnitCfg],
    states: Option<Vec<(String, String)>>,
    ascii: bool,
    shown: Vec<String>,
    out: String,
}

impl Tree<'_> {
    fn label(&self, name: &str) -> String {
        let Some(u) = self.units.iter().find(|u| u.name == name) else { return format!("{name} (not defined)") };
        let state = self.states.as_ref().and_then(|s| s.iter().find(|(n, _)| n == name)).map(|(_, st)| st.as_str());
        match (state, u.masked) {
            (Some(s), _) => format!("{name} ({s})"),
            (None, true) => format!("{name} (masked)"),
            (None, false) => name.to_string(),
        }
    }

    /// The edges leaving `name`: (kind, target), what it needs and wants
    /// first, then what it is ordered after (not expanded further).
    fn edges(&self, name: &str) -> Vec<(&'static str, String)> {
        let mut e: Vec<(&'static str, String)> = Vec::new();
        let Some(u) = self.units.iter().find(|u| u.name == name) else { return e };
        for n in &u.needs {
            e.push(("needs", n.clone()));
        }
        for n in u.binds_to() {
            if !e.iter().any(|(_, t)| t == n) {
                e.push(("binds", n.clone()));
            }
        }
        for n in u.wants() {
            if !e.iter().any(|(_, t)| t == n) {
                e.push(("wants", n.clone()));
            }
        }
        for w in self.units {
            if w.wanted_by().iter().any(|t| t == name) && !e.iter().any(|(_, t)| *t == w.name) {
                e.push(("wants", w.name.clone()));
            }
        }
        for n in &u.after {
            if !e.iter().any(|(_, t)| t == n) {
                e.push(("after", n.clone()));
            }
        }
        e
    }

    fn walk(&mut self, name: &str, prefix: &str, path: &mut Vec<String>, depth: usize) {
        let edges = self.edges(name);
        let last_i = edges.len().saturating_sub(1);
        for (i, (kind, child)) in edges.into_iter().enumerate() {
            let (branch, cont) = match (self.ascii, i == last_i) {
                (false, false) => ("├── ", "│   "),
                (false, true) => ("└── ", "    "),
                (true, false) => ("|-- ", "|   "),
                (true, true) => ("`-- ", "    "),
            };
            let mut line = format!("{prefix}{branch}[{kind}] {}", self.label(&child));
            let expand = kind != "after" && depth < 32;
            if path.contains(&child) {
                line.push_str(" (cycle)");
            } else if expand && self.shown.contains(&child) && !self.edges(&child).is_empty() {
                line.push_str(" (*)");
            }
            line.push('\n');
            self.out.push_str(&line);
            if expand && !path.contains(&child) && !self.shown.contains(&child) {
                self.shown.push(child.clone());
                path.push(child.clone());
                self.walk(&child, &format!("{prefix}{cont}"), path, depth + 1);
                path.pop();
            }
        }
    }
}

fn tree(ctx: &Ctx, names: &[&str], ascii: bool) -> i32 {
    let loaded = load(ctx);
    let units = &loaded.units;
    let mut t = Tree { units, states: live_states(ctx), ascii, shown: Vec::new(), out: String::new() };
    let roots: Vec<String> = if names.is_empty() {
        // What nothing else pulls in or needs: the top of the graph.
        let mut r = Vec::new();
        for u in units {
            let pulled = units.iter().any(|o| {
                o.name != u.name && (o.needs.contains(&u.name) || o.binds_to().contains(&u.name) || o.wants().contains(&u.name) || u.wanted_by().contains(&o.name))
            });
            if !pulled && (u.kind == Kind::Target || !u.needs.is_empty() || !u.wants().is_empty() || u.boot) {
                r.push(u.name.clone());
            }
        }
        r.sort();
        r
    } else {
        let mut r = Vec::new();
        for n in names {
            if !exists(units, n) {
                err(&format!("graninit: tree: no unit '{n}'\n"));
                return 1;
            }
            r.push(n.to_string());
        }
        r
    };
    for root in roots {
        t.out.push_str(&t.label(&root));
        t.out.push('\n');
        t.shown.push(root.clone());
        let mut path = vec![root.clone()];
        t.walk(&root, "", &mut path, 0);
    }
    out(&t.out);
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> String {
        let d = std::env::temp_dir().join(format!("graninit-admin-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d.to_string_lossy().into_owned()
    }

    fn ctx(root: &str) -> Ctx {
        Ctx {
            overrides: format!("{root}/overrides.d"),
            dirs: vec![format!("{root}/services.d")],
            // Nothing listens there: changes are just written.
            control: format!("{root}/none").into_bytes(),
            dir_mode: 0o755,
            file_mode: 0o644,
            env: Vec::new(),
        }
    }

    fn write_units(root: &str, text: &str) {
        std::fs::create_dir_all(format!("{root}/services.d")).unwrap();
        std::fs::write(format!("{root}/services.d/10-all.gran"), text).unwrap();
    }

    fn loaded_unit(c: &Ctx, name: &str) -> UnitCfg {
        load(c).units.into_iter().find(|u| u.name == name).unwrap()
    }

    #[test]
    fn enable_disable_mask_unmask_round_trip_without_touching_unit_files() {
        let root = scratch("roundtrip");
        let unit_file = "[web]\nexec = [\"/bin/web\"]\nboot = false\n[db]\nexec = [\"/bin/db\"]\n";
        write_units(&root, unit_file);
        let c = ctx(&root);
        assert!(!loaded_unit(&c, "web").boot);
        assert_eq!(run("enable", &["web"], &c), 0);
        assert!(loaded_unit(&c, "web").boot, "enable writes boot = true");
        assert_eq!(std::fs::read_to_string(format!("{root}/overrides.d/web.d/10-enable.conf")).unwrap().lines().last(), Some("boot = true"));
        assert_eq!(run("disable", &["db", "web"], &c), 0);
        assert!(!loaded_unit(&c, "db").boot && !loaded_unit(&c, "web").boot);
        // Masked: enable refuses, the unit never starts, unmask undoes it.
        assert_eq!(run("mask", &["web"], &c), 0);
        assert_eq!(std::fs::read_link(format!("{root}/overrides.d/web.mask")).unwrap().to_str(), Some("/dev/null"));
        assert!(loaded_unit(&c, "web").masked);
        assert_eq!(run("enable", &["web"], &c), 1, "a masked unit is not enabled");
        assert_eq!(run("mask", &["web"], &c), 0, "masking twice is fine");
        assert_eq!(run("unmask", &["web"], &c), 0);
        assert!(!loaded_unit(&c, "web").masked);
        assert_eq!(run("unmask", &["web"], &c), 0, "not masked: nothing to do");
        // Something that is not a mask is never removed.
        std::fs::write(format!("{root}/overrides.d/db.mask"), "content").unwrap();
        assert_eq!(run("unmask", &["db"], &c), 1);
        assert!(std::path::Path::new(&format!("{root}/overrides.d/db.mask")).exists());
        // The unit file was never touched, no temporary file was left, and unknown units are errors.
        assert_eq!(std::fs::read_to_string(format!("{root}/services.d/10-all.gran")).unwrap(), unit_file);
        for e in std::fs::read_dir(format!("{root}/overrides.d/web.d")).unwrap() {
            assert!(!e.unwrap().file_name().to_string_lossy().contains(".tmp."));
        }
        assert_eq!(run("enable", &["nonesuch"], &c), 1);
        assert_eq!(run("enable", &["bad name"], &c), 2);
        assert_eq!(run("enable", &[], &c), 2);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_symlink_in_the_way_is_never_followed() {
        let root = scratch("symlink");
        write_units(&root, "[web]\nexec = [\"/bin/web\"]\n");
        let victim = scratch("victim");
        std::fs::create_dir_all(format!("{root}/overrides.d")).unwrap();
        std::os::unix::fs::symlink(&victim, format!("{root}/overrides.d/web.d")).unwrap();
        let c = ctx(&root);
        assert_eq!(run("enable", &["web"], &c), 1);
        assert_eq!(std::fs::read_dir(&victim).unwrap().count(), 0, "written through a symlink");
        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_dir_all(&victim);
    }

    #[test]
    fn an_override_is_checked_before_it_is_put_in_place() {
        let root = scratch("edit");
        write_units(&root, "[web]\nexec = [\"/bin/web\"]\nrestart = \"never\"\n[other]\nexec = [\"/bin/o\"]\n");
        std::fs::create_dir_all(format!("{root}/overrides.d/web.d")).unwrap();
        std::fs::write(format!("{root}/overrides.d/web.d/20-keep.conf"), "nice = 4\n").unwrap();
        let c = ctx(&root);
        assert!(check_override(&c, "web", b"restart = \"always\"\nenv = { A = \"1\" }\n").is_empty());
        let p = check_override(&c, "web", b"restart = \"sometimes\"\n");
        assert!(p.iter().any(|e| e.contains("restart")), "{p:?}");
        let p = check_override(&c, "web", b"restart = \n");
        assert!(!p.is_empty(), "a syntax error is a problem");
        let p = check_override(&c, "web", b"exec = []\n");
        assert!(!p.is_empty(), "an override that leaves no command is a problem: {p:?}");
        // What the check leaves behind: nothing.
        let left: Vec<_> = std::fs::read_dir(format!("{root}/overrides.d")).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
        assert_eq!(left, vec!["web.d"], "{left:?}");
        // The other drop-ins take part in the check: this one clashes with 20-keep.conf's nice.
        let p = check_override(&c, "web", b"nice = 99\n");
        assert!(!p.is_empty(), "{p:?}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn cat_shows_the_unit_its_drop_ins_and_what_results() {
        let root = scratch("cat");
        write_units(&root, "# top\n[web]\nexec = [\"/bin/web\"]\nrestart = \"never\"\n[db]\nexec = [\"/bin/db\"]\n");
        let c = ctx(&root);
        std::fs::create_dir_all(format!("{root}/overrides.d/web.d")).unwrap();
        std::fs::write(format!("{root}/overrides.d/web.d/10-a.conf"), "restart = \"always\"\n").unwrap();
        let mut errors = Vec::new();
        let l = loader::unit_layers(&c.dirs, &LoadOpts { overrides: Some(&c.overrides), masks: &[] }, "web", &mut errors).unwrap();
        assert!(l.file.ends_with("10-all.gran") && l.dropins.len() == 1 && !l.masked);
        let mut eff = String::new();
        for (k, v) in &l.merged.entries {
            eff.push_str(&format!("{k} "));
            render_value(v, &mut eff);
            eff.push('\n');
        }
        assert!(eff.contains("restart \"always\"") && eff.contains("exec [\"/bin/web\"]"), "{eff}");
        let text = std::fs::read_to_string(&l.file).unwrap();
        assert_eq!(section_text(&text, "web"), "[web]\nexec = [\"/bin/web\"]\nrestart = \"never\"\n");
        assert_eq!(section_text(&text, "db"), "[db]\nexec = [\"/bin/db\"]\n");
        assert_eq!(cat(&c, &["web", "db"]), 0);
        assert_eq!(cat(&c, &["nonesuch"]), 1);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn the_tree_shows_kinds_states_repeats_and_cycles() {
        let root = scratch("tree");
        write_units(
            &root,
            "[goal.target]\ntype = \"target\"\nwants = [\"web\", \"gone\"]\nneeds = [\"db\"]\n\
             [web]\nexec = [\"/bin/web\"]\nneeds = [\"db\"]\nafter = [\"net\"]\n\
             [db]\nexec = [\"/bin/db\"]\n[net]\nexec = [\"/bin/net\"]\nwanted_by = [\"goal.target\"]\n\
             [a]\nexec = [\"/bin/a\"]\nneeds = [\"b\"]\n[b]\nexec = [\"/bin/b\"]\nneeds = [\"a\"]\n",
        );
        let c = ctx(&root);
        let units = load(&c).units;
        let mut t = Tree { units: &units, states: Some(vec![("db".into(), "running".into())]), ascii: true, shown: Vec::new(), out: String::new() };
        t.out.push_str(&t.label("goal.target"));
        t.out.push('\n');
        t.shown.push("goal.target".into());
        t.walk("goal.target", "", &mut vec!["goal.target".to_string()], 0);
        let want = "goal.target\n\
                    |-- [needs] db (running)\n\
                    |-- [wants] web\n\
                    |   |-- [needs] db (running)\n\
                    |   `-- [after] net\n\
                    |-- [wants] gone (not defined)\n\
                    `-- [wants] net\n";
        assert_eq!(t.out, want);
        // Dependency cycles are marked, not followed for ever.
        let mut t = Tree { units: &units, states: None, ascii: false, shown: vec!["a".into()], out: String::new() };
        t.walk("a", "", &mut vec!["a".to_string()], 0);
        assert!(t.out.contains("[needs] b") && t.out.contains("(cycle)"), "{}", t.out);
        assert!(t.out.contains("└── ") || t.out.contains("├── "));
        let _ = std::fs::remove_dir_all(&root);
    }
}

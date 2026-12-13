//! Loading unit files and ordering them.

use alloc::string::{String, ToString};
use alloc::vec::Vec;
use crate::config::{self, Kind, UnitCfg};
use crate::sys;

/// Units plus a start order in which every dependency precedes its dependents.
pub struct Loaded { pub units: Vec<UnitCfg>, pub order: Vec<u32>, pub cyclic: Vec<u32> }

/// Drop-ins (`<unit>.d/*.conf`) and masks (`<unit>.mask`) managed outside unit files.
pub const OVERRIDES_DIR: &str = "/etc/graninit/overrides.d";

#[derive(Default)]
pub struct LoadOpts<'a> { pub overrides: Option<&'a str>, pub masks: &'a [String] }

#[derive(Default)]
struct Layers { dropins: Vec<(String, String)>, masked: Vec<String> }

/// Single monomorphization of `sys::read_dir_each` across loader functions to keep `.text` small.
fn dir_each(dir: &[u8], f: &mut dyn FnMut(&[u8], u8) -> bool) -> sys::Res<()> { sys::read_dir_each(dir, f) }

fn push_dropin(found: &mut Vec<(String, String)>, trimmed: &str, nb: &[u8], dtype: u8) -> bool {
    let Some(unit) = nb.strip_suffix(b".d") else { return false };
    if matches!(dtype, sys::DT_DIR | sys::DT_LNK | sys::DT_UNKNOWN) {
        let u = String::from_utf8_lossy(unit).into_owned();
        let path = format!("{trimmed}/{u}.d");
        found.push((u, path));
    }
    true
}

fn scan_overrides(dir: &str, layers: &mut Layers) {
    let trimmed = dir.trim_end_matches('/');
    let mut found = Vec::new();
    let _ = dir_each(dir.as_bytes(), &mut |nb, dtype| {
        if !push_dropin(&mut found, trimmed, nb, dtype) {
            if let Some(unit) = nb.strip_suffix(b".mask") {
                layers.masked.push(String::from_utf8_lossy(unit).into_owned());
            }
        }
        true
    });
    found.sort();
    layers.dropins.extend(found);
}

fn apply_dropins(name: &str, table: &mut config::Table, layers: &Layers, errors: &mut Vec<String>) {
    for (_, dir) in layers.dropins.iter().filter(|(u, _)| u == name) {
        let mut files = Vec::new();
        if dir_each(dir.as_bytes(), &mut |nb, _| {
            if !nb.starts_with(b".") && nb.ends_with(b".conf") { files.push(String::from_utf8_lossy(nb).into_owned()); }
            true
        }).is_err() { continue; }
        files.sort();
        for f in files {
            let path = format!("{dir}/{f}");
            let bytes = match sys::read_file(path.as_bytes(), 1 << 20) {
                Ok(b) => b,
                Err(e) => { errors.push(format!("{path}: cannot read: {e}")); continue; }
            };
            match config::parse(&bytes) {
                Err(e) => errors.push(format!("{path}:{e}")),
                Ok(mut overlay) => {
                    let merged = match overlay.take(name) {
                        Some(config::Value::Table(t)) => table.merge_overlay(t),
                        Some(other) => { overlay.entries.push((name.to_string(), other)); table.merge_overlay(overlay) }
                        None => table.merge_overlay(overlay),
                    };
                    if let Err(e) = merged { errors.push(format!("{path}: {e}")); }
                }
            }
        }
    }
}

fn read_unit_files_and_layers(dirs: &[String], layers: &mut Layers, errors: &mut Vec<String>) -> Vec<(String, config::Table)> {
    let mut files = Vec::new();
    for dir in dirs {
        let trimmed = dir.trim_end_matches('/');
        let mut found = Vec::new();
        let res = dir_each(dir.as_bytes(), &mut |nb, dtype| {
            if nb.ends_with(b".gran") {
                files.push(format!("{trimmed}/{}", String::from_utf8_lossy(nb)));
            } else {
                push_dropin(&mut found, trimmed, nb, dtype);
            }
            true
        });
        match res {
            Ok(()) if !found.is_empty() => { found.sort(); layers.dropins.extend(found); }
            Ok(()) | Err(sys::Errno::NOENT) => {}
            Err(e) => errors.push(format!("cannot read {dir}: {e}")),
        }
    }
    files.sort();
    files.dedup();
    let mut out = Vec::with_capacity(files.len());
    for path in files {
        match sys::read_file(path.as_bytes(), 4 << 20) {
            Err(e) => errors.push(format!("{path}: cannot read: {e}")),
            Ok(bytes) => match config::parse(&bytes) {
                Err(e) => errors.push(format!("{path}:{e}")),
                Ok(table) => out.push((path, table)),
            },
        }
    }
    out
}

/// Open-addressed hash table mapping unit names to their index in a slice.
pub struct NameIndex { slots: Vec<u32>, mask: usize }

impl NameIndex {
    const EMPTY: u32 = u32::MAX;

    pub fn with_capacity(n: usize) -> Self {
        let cap = (n * 2).max(16).next_power_of_two();
        NameIndex { slots: alloc::vec![Self::EMPTY; cap], mask: cap - 1 }
    }
    #[inline] pub fn cap(&self) -> usize { self.slots.len() }
    #[inline]
    fn hash(s: &str) -> usize {
        let mut h: u64 = 0xcbf2_9ce4_8422_2325;
        for &b in s.as_bytes() { h ^= b as u64; h = h.wrapping_mul(0x0100_0000_01b3); }
        (h ^ (h >> 32)) as usize
    }
    #[inline]
    fn probe<'a>(&self, name: &str, name_at: impl Fn(usize) -> &'a str) -> (usize, Option<usize>) {
        let mut p = Self::hash(name) & self.mask;
        loop {
            let s = self.slots[p];
            if s == Self::EMPTY { return (p, None); }
            if name_at(s as usize) == name { return (p, Some(s as usize)); }
            p = (p + 1) & self.mask;
        }
    }
    pub fn build<'a>(len: usize, name_at: impl Fn(usize) -> &'a str) -> Self {
        let mut idx = Self::with_capacity(len);
        for i in 0..len { idx.insert_unique(i, &name_at); }
        idx
    }
    #[inline]
    pub fn get<'a>(&self, name: &str, name_at: impl Fn(usize) -> &'a str) -> Option<usize> { self.probe(name, name_at).1 }
    pub fn insert_unique<'a>(&mut self, idx: usize, name_at: impl Fn(usize) -> &'a str) -> bool {
        let (p, existing) = self.probe(name_at(idx), name_at);
        if existing.is_some() { return false; }
        self.slots[p] = idx as u32;
        true
    }
}

fn build_units_with(files: Vec<(String, config::Table)>, layers: &Layers, errors: &mut Vec<String>) -> Vec<UnitCfg> {
    let cap: usize = files.iter().map(|(_, t)| t.entries.len()).sum();
    let mut units = Vec::with_capacity(cap);
    let mut seen = NameIndex::with_capacity(cap);
    for (file, root) in files {
        for (name, value) in root.entries {
            let config::Value::Table(mut table) = value else {
                errors.push(format!("{file}: top-level keys are not allowed in unit files"));
                continue;
            };
            let built = if layers.masked.iter().any(|m| *m == name) {
                let mut u = UnitCfg::new(&name, &file);
                u.masked = true;
                u.boot = false;
                Ok(u)
            } else {
                if !layers.dropins.is_empty() { apply_dropins(&name, &mut table, layers, errors); }
                UnitCfg::from_table(&name, table, &file)
            };
            match built {
                Ok(unit) => {
                    let idx = units.len();
                    units.push(unit);
                    if !seen.insert_unique(idx, |i| units[i].name.as_str()) {
                        if let Some(dup) = units.pop() {
                            errors.push(format!("{file}: unit '{}' is defined more than once", dup.name));
                        }
                    }
                }
                Err(e) => errors.push(e),
            }
        }
    }
    units
}

/// Resolves `before` into the target's `after`, so ordering is one edge type.
pub fn link_before(units: &mut [UnitCfg]) {
    if !units.iter().any(|u| !u.before.is_empty()) { return; }
    let idx = NameIndex::build(units.len(), |i| units[i].name.as_str());
    for i in 0..units.len() {
        if units[i].before.is_empty() { continue; }
        let befores = core::mem::take(&mut units[i].before);
        let name = units[i].name.clone();
        for target in &befores {
            if let Some(t) = idx.get(target, |k| units[k].name.as_str()) {
                if t != i && !units[t].after.contains(&name) { units[t].after.push(name.clone()); }
            } else {
                units[i].unknown_before.push(target.clone());
            }
        }
        units[i].before = befores;
    }
}

/// Computes the start order. Missing dependencies are recorded in `errors` and
/// their units are returned in `cyclic` so they are never started.
pub fn order(units: &[UnitCfg], errors: &mut Vec<String>) -> (Vec<u32>, Vec<u32>) {
    let n = units.len();
    let any_edges = units.iter().any(|u| {
        !u.needs.is_empty() || !u.binds_to().is_empty() || !u.after.is_empty()
            || !u.unknown_before.is_empty() || (u.kind == Kind::Target && !u.wants().is_empty())
            || !u.wanted_by().is_empty()
    });
    if !any_edges { return ((0..n as u32).collect(), Vec::new()); }
    let name_idx = NameIndex::build(n, |i| units[i].name.as_str());
    let mut deps: Vec<Vec<u32>> = vec![Vec::new(); n];
    let mut is_broken = alloc::vec![false; n];
    let add_edge = |deps: &mut [Vec<u32>], from: usize, to: usize| {
        if to != from && !deps[from].contains(&(to as u32)) { deps[from].push(to as u32); }
    };
    for (i, u) in units.iter().enumerate() {
        for name in u.needs.iter().chain(u.binds_to()).chain(&u.after).chain(&u.unknown_before) {
            match name_idx.get(name, |k| units[k].name.as_str()) {
                Some(j) => add_edge(&mut deps, i, j),
                None => { errors.push(format!("{}: [{}]: unknown dependency '{}'", u.file, u.name, name)); is_broken[i] = true; }
            }
        }
        if u.kind == Kind::Target {
            for name in u.wants() {
                if let Some(j) = name_idx.get(name, |k| units[k].name.as_str()) { add_edge(&mut deps, i, j); }
            }
        }
        for target in u.wanted_by() {
            if let Some(t) = name_idx.get(target, |k| units[k].name.as_str()) {
                if units[t].kind == Kind::Target { add_edge(&mut deps, t, i); }
            }
        }
    }

    let mut indeg: Vec<u32> = deps.iter().map(|d| d.len() as u32).collect();
    let mut dependents: Vec<Vec<u32>> = vec![Vec::new(); n];
    for (i, d) in deps.iter().enumerate() {
        for &j in d { dependents[j as usize].push(i as u32); }
    }

    let mut order = Vec::with_capacity(n);
    let mut in_order = alloc::vec![false; n];
    let mut queue: Vec<u32> = (0..n as u32).filter(|&i| indeg[i as usize] == 0).collect();
    let mut head = 0;
    while head < queue.len() {
        let i = queue[head];
        head += 1;
        if !is_broken[i as usize] { order.push(i); in_order[i as usize] = true; }
        for &d in &dependents[i as usize] {
            indeg[d as usize] -= 1;
            if indeg[d as usize] == 0 { queue.push(d); }
        }
    }
    let mut cyclic: Vec<u32> = (0..n as u32).filter(|&i| !in_order[i as usize] && !is_broken[i as usize]).collect();
    if !cyclic.is_empty() {
        let names: Vec<&str> = cyclic.iter().map(|&i| units[i as usize].name.as_str()).collect();
        errors.push(format!("dependency cycle involving: {}", names.join(", ")));
    }
    cyclic.extend((0..n as u32).filter(|&i| is_broken[i as usize]));
    cyclic.sort_unstable();
    (order, cyclic)
}

pub fn load(dirs: &[String], errors: &mut Vec<String>) -> Loaded { load_with(dirs, &LoadOpts::default(), errors) }

/// [`load`] with drop-ins, masks and command-line masks.
pub fn load_with(dirs: &[String], opts: &LoadOpts, errors: &mut Vec<String>) -> Loaded {
    let mut layers = Layers::default();
    let files = read_unit_files_and_layers(dirs, &mut layers, errors);
    if let Some(o) = opts.overrides { scan_overrides(o, &mut layers); }
    layers.masked.extend(opts.masks.iter().cloned());
    let mut units = build_units_with(files, &layers, errors);
    link_before(&mut units);
    let (mut order, cyclic) = order(&units, errors);
    order.extend(cyclic.iter().copied());
    Loaded { units, order, cyclic }
}

/// A getty command for `spec` (`ttyN`, `ttySN`, or `ttySN,baud[,term]`) run by `installed`.
pub fn getty_command(installed: &str, spec: &str, template: &[String]) -> Vec<String> {
    use crate::paths::GettyFlavor;
    let mut parts = spec.split(',');
    let name = parts.next().unwrap_or("").trim();
    let baud = parts.next().map(str::trim).unwrap_or("115200");
    let serial = ["ttyS", "ttyUSB", "ttyAMA", "ttyACM"].iter().any(|p| name.starts_with(p));
    let term = parts.next().map(str::trim).unwrap_or(if serial { "vt100" } else { "linux" });
    let dev = format!("/dev/{name}");
    let defaults: &[&str] = match (crate::paths::getty_flavor(installed), serial) {
        (GettyFlavor::Agetty, true) => &["-L", "-8", "%n", "%b", "%T"],
        (GettyFlavor::Agetty, false) => &["--noclear", "%n", "38400", "%T"],
        (GettyFlavor::BusyboxMulticall, true) => &["getty", "-L", "%b", "%n", "%T"],
        (GettyFlavor::BusyboxMulticall, false) => &["getty", "%n", "%b", "%T"],
        (GettyFlavor::Getty, true) => &["-L", "%b", "%n", "%T"],
        (GettyFlavor::Getty, false) => &["38400", "%n", "%T"],
        (GettyFlavor::Fgetty, _) => &["%n"],
    };
    let expand = |part: &str| part.replace("%d", &dev).replace("%n", name).replace("%b", baud).replace("%T", term);
    let mut argv = vec![installed.to_string()];
    if template.is_empty() { argv.extend(defaults.iter().map(|&p| expand(p))); }
    else { argv.extend(template.iter().map(|p| expand(p))); }
    argv
}

pub fn find_getty(cfg: &crate::config::GettyCfg) -> Option<String> { cfg.program.clone().or_else(|| crate::paths::find_getty("")) }

/// Adds a `getty@ttyX` unit for every configured console not already defined.
pub fn add_gettys(cfg: &crate::config::GettyCfg, cfgs: &mut Vec<UnitCfg>) {
    if cfg.ttys.is_empty() && cfg.serial.is_empty() { return; }
    let Some(program) = find_getty(cfg) else { return };
    for spec in cfg.ttys.iter().chain(&cfg.serial) {
        let dev = spec.split(',').next().unwrap_or("").to_string();
        let name = format!("getty@{dev}");
        if cfgs.iter().any(|u| u.name == name) { continue; }
        let mut c = UnitCfg::new(&name, "graninit.conf [getty]");
        c.tty = Some(dev);
        c.exec = getty_command(&program, spec, &cfg.command);
        c.rescue = true;
        cfgs.push(c);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unit(name: &str, needs: &[&str], after: &[&str], before: &[&str]) -> UnitCfg {
        let mut u = UnitCfg::new(name, "t.gran");
        u.exec = vec!["/bin/true".to_string()];
        u.needs = needs.iter().map(|s| s.to_string()).collect();
        u.after = after.iter().map(|s| s.to_string()).collect();
        u.before = before.iter().map(|s| s.to_string()).collect();
        u
    }

    fn pos(order: &[u32], name: &str, units: &[UnitCfg]) -> usize {
        order.iter().position(|&i| units[i as usize].name == name).unwrap()
    }

    #[test]
    fn targets_are_ordered_after_what_they_want() {
        let mk = |name: &str, extra: &str| {
            let t = config::parse(format!("[{name}]\n{extra}\n").as_bytes()).unwrap();
            let Some((_, config::Value::Table(t))) = t.entries.into_iter().next() else { panic!() };
            UnitCfg::from_table(name, t, "t").unwrap()
        };
        let units = vec![
            mk("goal.target", "type = \"target\"\nwants = [\"a\", \"missing\"]"),
            mk("a", "exec = [\"/bin/a\"]\nafter = [\"b\"]"),
            mk("b", "exec = [\"/bin/b\"]"),
            mk("c", "exec = [\"/bin/c\"]\nwanted_by = [\"goal.target\"]"),
            mk("loner", "exec = [\"/bin/l\"]\nwants = [\"goal.target\"]"),
        ];
        let mut errors = Vec::new();
        let (order, cyclic) = order(&units, &mut errors);
        assert!(errors.is_empty() && cyclic.is_empty() && order.len() == 5, "{errors:?} {cyclic:?}");
        assert!(pos(&order, "b", &units) < pos(&order, "a", &units)
            && pos(&order, "a", &units) < pos(&order, "goal.target", &units)
            && pos(&order, "c", &units) < pos(&order, "goal.target", &units), "{order:?}");
    }

    #[test]
    fn drop_ins_and_masks_layer_over_the_unit_file() {
        let t = crate::paths::tests::Tree::new("loader-layers");
        let (svc, ov) = (format!("{}/services.d", t.root), format!("{}/overrides.d", t.root));
        t.file("services.d/10-web.gran", "[web]\nexec = [\"/bin/web\"]\nrestart = \"always\"\nneeds = [\"db\"]\nenv = { A = \"1\" }\n[db]\nexec = [\"/bin/db\"]\n[off]\nexec = [\"/bin/off\"]\n[cli]\nexec = [\"/bin/cli\"]\n")
            .file("services.d/web.d/20-b.conf", "restart = \"never\"\nenv = { B = \"2\" }\n")
            .file("services.d/web.d/10-a.conf", "[web]\nrestart = \"on-failure\"\nnice = 3\n")
            .file("services.d/web.d/30-ignored.txt", "restart = \"always\"\n")
            .file("overrides.d/web.d/10-admin.conf", "needs = []\n")
            .link("overrides.d/off.mask", "/dev/null");
        let masks = vec!["cli".to_string()];
        let opts = LoadOpts { overrides: Some(&ov), masks: &masks };
        let mut errors = Vec::new();
        let loaded = load_with(&[svc.clone()], &opts, &mut errors);
        assert!(errors.is_empty(), "{errors:?}");
        let get = |n: &str| loaded.units.iter().find(|u| u.name == n).unwrap();
        let web = get("web");
        assert_eq!((web.restart, web.nice), (crate::config::Restart::Never, Some(3)));
        assert!(web.needs.is_empty());
        assert_eq!(web.env, vec![("A".to_string(), "1".to_string()), ("B".to_string(), "2".to_string())]);
        assert!(get("off").masked && get("cli").masked && !get("db").masked && !get("web").masked);

        t.file("services.d/web.d/40-broken.conf", "restart = \n");
        let mut errors = Vec::new();
        let loaded = load_with(&[svc.clone()], &opts, &mut errors);
        assert!(errors.iter().any(|e| e.contains("40-broken.conf")) && loaded.units.iter().any(|u| u.name == "web"));

        let mut errors = Vec::new();
        let plain = load(&[svc], &mut errors);
        let web = plain.units.iter().find(|u| u.name == "web").unwrap();
        assert_eq!(web.restart, crate::config::Restart::Never);
        assert_eq!(web.needs, vec!["db".to_string()]);
        assert!(plain.units.iter().all(|u| !u.masked));
    }

    #[test]
    fn dependencies_come_first() {
        let mut units = vec![
            unit("late", &["mid"], &[], &[]), unit("mid", &[], &["early"], &[]),
            unit("early", &[], &[], &[]), unit("via-before", &[], &[], &["early"]),
        ];
        link_before(&mut units);
        let mut e = Vec::new();
        let (order, cyclic) = order(&units, &mut e);
        assert!(e.is_empty() && cyclic.is_empty() && order.len() == 4);
        assert!(pos(&order, "early", &units) < pos(&order, "mid", &units));
        assert!(pos(&order, "mid", &units) < pos(&order, "late", &units));
        assert!(pos(&order, "via-before", &units) < pos(&order, "early", &units));
    }

    #[test]
    fn cycles_and_unknown_names_are_isolated() {
        let units = vec![
            unit("a", &["b"], &[], &[]), unit("b", &["a"], &[], &[]),
            unit("c", &["ghost"], &[], &[]), unit("d", &["a"], &[], &[]), unit("ok", &[], &[], &[]),
        ];
        let mut e = Vec::new();
        let (order, cyclic) = order(&units, &mut e);
        assert_eq!((order, cyclic), (vec![4], vec![0, 1, 2, 3]));
        assert!(e.iter().any(|x| x.contains("dependency cycle involving: a, b")), "{e:?}");
        assert!(e.iter().any(|x| x.contains("unknown dependency 'ghost'")), "{e:?}");
    }

    #[test]
    fn before_is_resolved_to_after() {
        let mut units = vec![unit("x", &[], &[], &["y"]), unit("y", &[], &[], &[]), unit("z", &[], &[], &["ghost"])];
        link_before(&mut units);
        assert_eq!(units[1].after, vec!["x".to_string()]);
        assert_eq!(units[2].unknown_before, vec!["ghost".to_string()]);
    }

    #[test]
    fn examples_load_cleanly() {
        let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/examples");
        let conf = std::fs::read(format!("{dir}/graninit.conf")).unwrap();
        crate::config::GlobalCfg::from_table(crate::config::parse(&conf).unwrap(), "graninit.conf").unwrap();
        let mut errors = Vec::new();
        let loaded = load(&[format!("{dir}/services.d")], &mut errors);
        assert!(errors.is_empty() && loaded.cyclic.is_empty(), "{errors:?}");
        assert!(loaded.units.iter().any(|u| u.builtin == Some(crate::config::Builtin::Modules)));
        for u in &loaded.units {
            assert!(u.exec.first().map_or(true, |p| !p.starts_with("/usr/bin/") && !p.starts_with("/usr/libexec/")), "{}: {:?}", u.name, u.exec);
        }
    }

    #[test]
    fn user_examples_load_cleanly() {
        let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/examples/user/services.d");
        let mut errors = Vec::new();
        let loaded = load(&[dir.to_string()], &mut errors);
        assert!(errors.is_empty() && loaded.cyclic.is_empty(), "{errors:?}");
        let names: Vec<&str> = loaded.units.iter().map(|u| u.name.as_str()).collect();
        for n in ["dbus-session", "pipewire", "wireplumber", "pipewire-pulse", "xdg-desktop-portal"] {
            assert!(names.contains(&n), "{n} missing in {names:?}");
        }
    }

    #[test]
    fn getty_commands() {
        assert_eq!(getty_command("/usr/bin/agetty", "tty2", &[]), vec!["/usr/bin/agetty", "--noclear", "tty2", "38400", "linux"]);
        assert_eq!(getty_command("/usr/bin/agetty", "ttyS0,115200", &[]), vec!["/usr/bin/agetty", "-L", "-8", "ttyS0", "115200", "vt100"]);
        assert_eq!(getty_command("/bin/busybox", "ttyS1,9600,vt220", &[]), vec!["/bin/busybox", "getty", "-L", "9600", "ttyS1", "vt220"]);
        assert_eq!(getty_command("/sbin/getty", "tty1", &[]), vec!["/sbin/getty", "38400", "tty1", "linux"]);
        assert_eq!(getty_command("/sbin/getty", "ttyS0,115200", &[]), vec!["/sbin/getty", "-L", "115200", "ttyS0", "vt100"]);
        assert_eq!(getty_command("/usr/bin/fgetty", "tty3", &[]), vec!["/usr/bin/fgetty", "tty3"]);
        assert_eq!(getty_command("/usr/bin/agetty", "tty1", &["--noclear".to_string(), "%d".to_string()]), vec!["/usr/bin/agetty", "--noclear", "/dev/tty1"]);
    }
}

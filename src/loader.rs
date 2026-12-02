//! Loading unit files and ordering them.

use alloc::string::{String, ToString};
use alloc::vec::Vec;

use crate::config::{self, Kind, UnitCfg};
use crate::sys;

/// Units plus a start order in which every dependency precedes its dependents.
pub struct Loaded {
    pub units: Vec<UnitCfg>,
    /// Indices into `units`.
    pub order: Vec<u32>,
    /// Indices of units that are part of a dependency cycle.
    pub cyclic: Vec<u32>,
}

/// Where `graninit enable/disable/mask/edit` keep their changes: drop-ins in
/// `<unit>.d/*.conf` and masks as `<unit>.mask`. Nothing in the unit files is
/// ever modified.
pub const OVERRIDES_DIR: &str = "/etc/graninit/overrides.d";

/// Settings of a load that do not live in the unit files.
#[derive(Default)]
pub struct LoadOpts<'a> {
    /// Directory of drop-ins and `.mask` files, if any.
    pub overrides: Option<&'a str>,
    /// Units masked from the kernel command line (`graninit.mask=`).
    pub masks: &'a [String],
}

/// Drop-in directories and masks found next to the unit files and in the
/// overrides directory, in precedence order (lowest first).
#[derive(Default)]
pub struct Layers {
    /// (unit, directory) for every `<unit>.d`.
    dropins: Vec<(String, String)>,
    masked: Vec<String>,
}

/// Single monomorphization of `sys::read_dir_each` across loader functions to keep `.text` small.
fn dir_each(dir: &[u8], f: &mut dyn FnMut(&[u8], u8) -> bool) -> sys::Res<()> {
    sys::read_dir_each(dir, f)
}

/// Looks for `*.d` directories (and `*.mask` entries) in `dir`, once per
/// directory: a boot without drop-ins costs no further system call per unit.
fn scan_layer(dir: &str, layers: &mut Layers, masks: bool) {
    let trimmed = dir.trim_end_matches('/');
    let mut found: Vec<(String, String)> = Vec::new();
    let _ = dir_each(dir.as_bytes(), &mut |name_bytes, dtype| {
        if let Some(unit) = name_bytes.strip_suffix(b".d") {
            if matches!(dtype, sys::DT_DIR | sys::DT_LNK | sys::DT_UNKNOWN) {
                let u = String::from_utf8_lossy(unit).into_owned();
                let path = format!("{trimmed}/{u}.d");
                found.push((u, path));
            }
        } else if masks {
            if let Some(unit) = name_bytes.strip_suffix(b".mask") {
                layers.masked.push(String::from_utf8_lossy(unit).into_owned());
            }
        }
        true
    });
    found.sort();
    layers.dropins.extend(found);
}

pub fn scan_layers(dirs: &[String], opts: &LoadOpts) -> Layers {
    let mut layers = Layers::default();
    for d in dirs {
        scan_layer(d, &mut layers, false);
    }
    if let Some(o) = opts.overrides {
        scan_layer(o, &mut layers, true);
    }
    for m in opts.masks {
        layers.masked.push(m.clone());
    }
    layers
}

/// The drop-in files of `name`, in the order they apply: the unit's own
/// directory's, by name, then the overrides directory's.
pub fn dropin_paths(name: &str, layers: &Layers) -> Vec<String> {
    let mut out = Vec::new();
    for (_, dir) in layers.dropins.iter().filter(|(u, _)| u == name) {
        let mut files: Vec<String> = Vec::new();
        if dir_each(dir.as_bytes(), &mut |name_bytes, _| {
            if !name_bytes.starts_with(b".") && name_bytes.ends_with(b".conf") {
                files.push(String::from_utf8_lossy(name_bytes).into_owned());
            }
            true
        })
        .is_err()
        {
            continue;
        }
        files.sort();
        for f in files {
            out.push(format!("{dir}/{f}"));
        }
    }
    out
}

/// What a unit is made of, for `graninit cat`.
pub struct UnitLayers {
    /// The unit file that defines it.
    pub file: String,
    /// Drop-ins, in the order they apply.
    pub dropins: Vec<String>,
    pub masked: bool,
    /// The unit's table after the drop-ins.
    pub merged: config::Table,
}

/// Reads `name` from the unit files of `dirs` and applies its drop-ins.
pub fn unit_layers(dirs: &[String], opts: &LoadOpts, name: &str, errors: &mut Vec<String>) -> Option<UnitLayers> {
    let layers = scan_layers(dirs, opts);
    for (file, root) in read_unit_files(dirs, errors) {
        for (n, value) in root.entries {
            if n != name {
                continue;
            }
            let config::Value::Table(mut table) = value else { continue };
            apply_dropins(name, &mut table, &layers, errors);
            return Some(UnitLayers { file, dropins: dropin_paths(name, &layers), masked: layers.masked.iter().any(|m| m == name), merged: table });
        }
    }
    None
}

/// Applies every drop-in of `name` to `table`, in precedence order, then
/// files by name within a directory.
fn apply_dropins(name: &str, table: &mut config::Table, layers: &Layers, errors: &mut Vec<String>) {
    {
        for path in dropin_paths(name, layers) {
            let bytes = match sys::read_file(path.as_bytes(), 1 << 20) {
                Ok(b) => b,
                Err(e) => {
                    errors.push(format!("{path}: cannot read: {e}"));
                    continue;
                }
            };
            match config::parse(&bytes) {
                Err(e) => errors.push(format!("{path}:{e}")),
                // `[name]` or bare `key = value` lines.
                Ok(mut overlay) => {
                    let merged = match overlay.take(name) {
                        Some(config::Value::Table(t)) => table.merge_overlay(t),
                        Some(other) => {
                            overlay.entries.push((name.to_string(), other));
                            table.merge_overlay(overlay)
                        }
                        None => table.merge_overlay(overlay),
                    };
                    if let Err(e) = merged {
                        errors.push(format!("{path}: {e}"));
                    }
                }
            }
        }
    }
}

/// Reads `*.gran` files from `dirs` (sorted by name) and returns their tables.
/// When `layers` is `Some`, also records `*.d` drop-in directories in the same
/// `getdents64` pass so each unit directory is opened only once.
fn read_unit_files_and_layers(dirs: &[String], mut layers: Option<&mut Layers>, errors: &mut Vec<String>) -> Vec<(String, config::Table)> {
    let mut files = Vec::new();
    for dir in dirs {
        let trimmed = dir.trim_end_matches('/');
        let mut found_dropins: Vec<(String, String)> = Vec::new();
        let res = dir_each(dir.as_bytes(), &mut |name_bytes, dtype| {
            if name_bytes.ends_with(b".gran") {
                files.push(format!("{trimmed}/{}", String::from_utf8_lossy(name_bytes)));
            } else if layers.is_some() {
                if let Some(unit) = name_bytes.strip_suffix(b".d") {
                    if matches!(dtype, sys::DT_DIR | sys::DT_LNK | sys::DT_UNKNOWN) {
                        let u = String::from_utf8_lossy(unit).into_owned();
                        let path = format!("{trimmed}/{u}.d");
                        found_dropins.push((u, path));
                    }
                }
            }
            true
        });
        match res {
            Ok(()) => {
                if let Some(l) = layers.as_deref_mut() {
                    if !found_dropins.is_empty() {
                        found_dropins.sort();
                        l.dropins.extend(found_dropins);
                    }
                }
            }
            Err(sys::Errno::NOENT) => continue,
            Err(e) => {
                errors.push(format!("cannot read {dir}: {e}"));
                continue;
            }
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

/// Reads `*.gran` files from `dirs` (sorted by name) and returns their tables.
pub fn read_unit_files(dirs: &[String], errors: &mut Vec<String>) -> Vec<(String, config::Table)> {
    read_unit_files_and_layers(dirs, None, errors)
}

/// Small open-addressed hash table mapping unit names to their index in a
/// slice, eliminating O(N^2) scans during unit loading and dependency wiring.
pub struct NameIndex {
    slots: Vec<u32>,
    mask: usize,
}

impl NameIndex {
    const EMPTY: u32 = u32::MAX;

    pub fn with_capacity(n: usize) -> Self {
        let cap = (n * 2).max(16).next_power_of_two();
        NameIndex { slots: alloc::vec![Self::EMPTY; cap], mask: cap - 1 }
    }

    #[inline]
    fn hash(s: &str) -> usize {
        let mut h: u64 = 0xcbf2_9ce4_8422_2325;
        for &b in s.as_bytes() {
            h ^= b as u64;
            h = h.wrapping_mul(0x0100_0000_01b3);
        }
        (h ^ (h >> 32)) as usize
    }

    pub fn build<'a>(len: usize, name_at: impl Fn(usize) -> &'a str) -> Self {
        let mut idx = Self::with_capacity(len);
        for i in 0..len {
            let name = name_at(i);
            let mut p = Self::hash(name) & idx.mask;
            while idx.slots[p] != Self::EMPTY {
                p = (p + 1) & idx.mask;
            }
            idx.slots[p] = i as u32;
        }
        idx
    }

    #[inline]
    pub fn get<'a>(&self, name: &str, name_at: impl Fn(usize) -> &'a str) -> Option<usize> {
        let mut p = Self::hash(name) & self.mask;
        loop {
            let s = self.slots[p];
            if s == Self::EMPTY {
                return None;
            }
            if name_at(s as usize) == name {
                return Some(s as usize);
            }
            p = (p + 1) & self.mask;
        }
    }

    pub fn insert_unique<'a>(&mut self, idx: usize, name_at: impl Fn(usize) -> &'a str) -> bool {
        let name = name_at(idx);
        let mut p = Self::hash(name) & self.mask;
        loop {
            let s = self.slots[p];
            if s == Self::EMPTY {
                self.slots[p] = idx as u32;
                return true;
            }
            if name_at(s as usize) == name {
                return false;
            }
            p = (p + 1) & self.mask;
        }
    }
}

/// Turns parsed tables into validated units. Invalid units are reported and
/// dropped; the rest of the configuration still boots.
pub fn build_units(files: Vec<(String, config::Table)>, errors: &mut Vec<String>) -> Vec<UnitCfg> {
    build_units_with(files, &Layers::default(), errors)
}

pub fn build_units_with(files: Vec<(String, config::Table)>, layers: &Layers, errors: &mut Vec<String>) -> Vec<UnitCfg> {
    let cap: usize = files.iter().map(|(_, t)| t.entries.len()).sum();
    let mut units: Vec<UnitCfg> = Vec::with_capacity(cap);
    let mut seen = NameIndex::with_capacity(cap);
    for (file, root) in files {
        for (name, value) in root.entries {
            let config::Value::Table(mut table) = value else {
                errors.push(format!("{file}: top-level keys are not allowed in unit files"));
                continue;
            };
            let built = if !layers.masked.is_empty() && layers.masked.iter().any(|m| *m == name) {
                // Kept, so that what needs it fails with a reason; never started.
                let mut u = UnitCfg::new_owned(name, file.clone());
                u.masked = true;
                u.boot = false;
                Ok(u)
            } else {
                if !layers.dropins.is_empty() {
                    apply_dropins(&name, &mut table, layers, errors);
                }
                UnitCfg::from_table_owned(name, table, &file)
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
    let any_before = units.iter().any(|u| !u.before.is_empty());
    if !any_before {
        return;
    }
    let idx = NameIndex::build(units.len(), |i| units[i].name.as_str());
    for i in 0..units.len() {
        if units[i].before.is_empty() {
            continue;
        }
        let befores = core::mem::take(&mut units[i].before);
        let name = units[i].name.clone();
        for target in &befores {
            if let Some(t) = idx.get(target, |k| units[k].name.as_str()) {
                if t != i && !units[t].after.contains(&name) {
                    units[t].after.push(name.clone());
                }
            } else {
                // Reported by `order` as an unknown dependency of `units[i]`.
                units[i].unknown_before.push(target.clone());
            }
        }
        units[i].before = befores;
    }
}

/// Computes the start order. Dependencies that do not exist are recorded in
/// `errors`; their units are returned in `cyclic` so they are never started.
pub fn order(units: &[UnitCfg], errors: &mut Vec<String>) -> (Vec<u32>, Vec<u32>) {
    let n = units.len();
    let any_edges = units.iter().any(|u| {
        !u.needs.is_empty()
            || !u.binds_to().is_empty()
            || !u.after.is_empty()
            || !u.unknown_before.is_empty()
            || (u.kind == Kind::Target && !u.wants().is_empty())
            || !u.wanted_by().is_empty()
    });
    if !any_edges {
        return ((0..n as u32).collect(), Vec::new());
    }
    let name_idx = NameIndex::build(n, |i| units[i].name.as_str());
    let mut deps: Vec<Vec<u32>> = Vec::with_capacity(n);
    let mut is_broken = alloc::vec![false; n];
    for (i, u) in units.iter().enumerate() {
        let mut d: Vec<u32> = Vec::new();
        for name in u.needs.iter().chain(u.binds_to().iter()).chain(u.after.iter()).chain(u.unknown_before.iter()) {
            match name_idx.get(name, |k| units[k].name.as_str()) {
                Some(j) => {
                    if j != i && !d.contains(&(j as u32)) {
                        d.push(j as u32);
                    }
                }
                None => {
                    errors.push(format!("{}: [{}]: unknown dependency '{}'", u.file, u.name, name));
                    is_broken[i] = true;
                }
            }
        }
        // A target is reached after what it wants has settled; a wanted unit
        // that does not exist is no error.
        if u.kind == crate::config::Kind::Target {
            for name in u.wants() {
                if let Some(j) = name_idx.get(name, |k| units[k].name.as_str()) {
                    if j != i && !d.contains(&(j as u32)) {
                        d.push(j as u32);
                    }
                }
            }
        }
        deps.push(d);
    }
    // `wanted_by` adds to the wants of the target it names.
    for (i, u) in units.iter().enumerate() {
        for target in u.wanted_by() {
            if let Some(t) = name_idx.get(target, |k| units[k].name.as_str()) {
                if units[t].kind == crate::config::Kind::Target && t != i && !deps[t].contains(&(i as u32)) {
                    deps[t].push(i as u32);
                }
            }
        }
    }

    let mut indeg: Vec<u32> = deps.iter().map(|d| d.len() as u32).collect();
    let mut dependents: Vec<Vec<u32>> = vec![Vec::new(); n];
    for (i, d) in deps.iter().enumerate() {
        for &j in d {
            dependents[j as usize].push(i as u32);
        }
    }

    // Kahn's algorithm; the queue keeps index order so the result is stable.
    let mut order = Vec::with_capacity(n);
    let mut in_order = alloc::vec![false; n];
    let mut queue: Vec<u32> = Vec::with_capacity(n);
    for i in 0..n {
        if indeg[i] == 0 {
            queue.push(i as u32);
        }
    }
    let mut head = 0;
    while head < queue.len() {
        let i = queue[head];
        head += 1;
        // Units with a dangling dependency never start; they are reported
        // through `cyclic` instead of appearing in the order twice.
        if !is_broken[i as usize] {
            order.push(i);
            in_order[i as usize] = true;
        }
        for &d in &dependents[i as usize] {
            indeg[d as usize] -= 1;
            if indeg[d as usize] == 0 {
                queue.push(d);
            }
        }
    }
    let mut cyclic: Vec<u32> = (0..n as u32).filter(|&i| !in_order[i as usize] && !is_broken[i as usize]).collect();
    if !cyclic.is_empty() {
        let names: Vec<&str> = cyclic.iter().map(|&i| units[i as usize].name.as_str()).collect();
        errors.push(format!("dependency cycle involving: {}", names.join(", ")));
    }
    for (i, &b) in is_broken.iter().enumerate() {
        if b {
            cyclic.push(i as u32);
        }
    }
    cyclic.sort_unstable();
    cyclic.dedup();
    (order, cyclic)
}

/// Everything a boot needs, read from disk. Never fails as a whole: problems
/// are reported through `errors` and the valid units are still returned.
pub fn load(dirs: &[String], errors: &mut Vec<String>) -> Loaded {
    load_with(dirs, &LoadOpts::default(), errors)
}

/// [`load`] with drop-ins, masks and command-line masks.
pub fn load_with(dirs: &[String], opts: &LoadOpts, errors: &mut Vec<String>) -> Loaded {
    let mut layers = Layers::default();
    let files = read_unit_files_and_layers(dirs, Some(&mut layers), errors);
    if let Some(o) = opts.overrides {
        scan_layer(o, &mut layers, true);
    }
    for m in opts.masks {
        layers.masked.push(m.clone());
    }
    let mut units = build_units_with(files, &layers, errors);
    link_before(&mut units);
    let (mut order, cyclic) = order(&units, errors);
    order.extend(cyclic.iter().copied());
    Loaded { units, order, cyclic }
}

/// A getty command for `spec` run by `installed`.
///
/// `spec` is `ttyN`, `ttySN` or `ttySN,baud[,term]`. The argument order
/// follows the program: util-linux `agetty` takes `port baud term`, BusyBox
/// (and anything else called `getty`) `baud port term`, `fgetty` only the port.
pub fn getty_command(installed: &str, spec: &str, template: &[String]) -> Vec<String> {
    use crate::paths::GettyFlavor;
    let mut parts = spec.split(',');
    let name = parts.next().unwrap_or("").trim().to_string();
    let baud = parts.next().map(|s| s.trim().to_string()).unwrap_or_else(|| "115200".to_string());
    let serial = name.starts_with("ttyS") || name.starts_with("ttyUSB") || name.starts_with("ttyAMA") || name.starts_with("ttyACM");
    let term = parts.next().map(|s| s.trim().to_string()).unwrap_or_else(|| if serial { "vt100".to_string() } else { "linux".to_string() });
    let strs = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<String>>();
    let base: Vec<String> = if !template.is_empty() {
        template.to_vec()
    } else {
        match (crate::paths::getty_flavor(installed), serial) {
            (GettyFlavor::Agetty, true) => strs(&["-L", "-8", "%n", "%b", "%T"]),
            (GettyFlavor::Agetty, false) => strs(&["--noclear", "%n", "38400", "%T"]),
            (GettyFlavor::BusyboxMulticall, true) => strs(&["getty", "-L", "%b", "%n", "%T"]),
            (GettyFlavor::BusyboxMulticall, false) => strs(&["getty", "%n", "%b", "%T"]),
            (GettyFlavor::Getty, true) => strs(&["-L", "%b", "%n", "%T"]),
            (GettyFlavor::Getty, false) => strs(&["38400", "%n", "%T"]),
            (GettyFlavor::Fgetty, _) => strs(&["%n"]),
        }
    };
    let mut argv = vec![installed.to_string()];
    for part in base {
        argv.push(
            part.replace("%d", &format!("/dev/{name}"))
                .replace("%n", &name)
                .replace("%b", &baud)
                .replace("%T", &term),
        );
    }
    argv
}

/// The getty program: `[getty] program` when set (no filesystem search at
/// all), otherwise the first of `agetty`, `getty`, `fgetty`, BusyBox.
pub fn find_getty(cfg: &crate::config::GettyCfg) -> Option<String> {
    cfg.program.clone().or_else(|| crate::paths::find_getty(""))
}

/// Adds a `getty@ttyX` unit for every configured console that the unit files
/// do not define themselves.
pub fn add_gettys(cfg: &crate::config::GettyCfg, cfgs: &mut Vec<UnitCfg>) {
    if cfg.ttys.is_empty() && cfg.serial.is_empty() {
        return;
    }
    let Some(program) = find_getty(cfg) else { return };
    for spec in cfg.ttys.iter().chain(cfg.serial.iter()) {
        let dev = spec.split(',').next().unwrap_or("").to_string();
        let name = format!("getty@{dev}");
        if cfgs.iter().any(|u| u.name == name) {
            continue;
        }
        let mut c = UnitCfg::new(&name, "graninit.conf [getty]");
        c.tty = Some(dev);
        c.exec = getty_command(&program, spec, &cfg.command);
        c.rescue = true;
        cfgs.push(c);
    }
}

pub fn kind_char(kind: Kind) -> char {
    match kind {
        Kind::Daemon => 'd',
        Kind::Oneshot => 'o',
        Kind::Target => 't',
    }
}

#[cfg(test)]
mod tests {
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
        assert!(errors.is_empty() && cyclic.is_empty(), "a wanted unit that does not exist is no error: {errors:?} {cyclic:?}");
        let pos = |n: &str| order.iter().position(|&i| units[i as usize].name == n).unwrap();
        assert!(pos("b") < pos("a") && pos("a") < pos("goal.target") && pos("c") < pos("goal.target"), "{order:?}");
        // A plain unit's wants are no ordering at all.
        assert_eq!(order.len(), 5);
    }


    fn scratch(name: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("graninit-loader-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn drop_ins_and_masks_layer_over_the_unit_file() {
        let root = scratch("layers");
        let svc = root.join("services.d");
        let ov = root.join("overrides.d");
        std::fs::create_dir_all(svc.join("web.d")).unwrap();
        std::fs::create_dir_all(ov.join("web.d")).unwrap();
        std::fs::write(svc.join("10-web.gran"), "[web]\nexec = [\"/bin/web\"]\nrestart = \"always\"\nneeds = [\"db\"]\nenv = { A = \"1\" }\n[db]\nexec = [\"/bin/db\"]\n[off]\nexec = [\"/bin/off\"]\n[cli]\nexec = [\"/bin/cli\"]\n").unwrap();
        // Next to the unit: bare keys; files apply by name; non-.conf files are ignored.
        std::fs::write(svc.join("web.d/20-b.conf"), "restart = \"never\"\nenv = { B = \"2\" }\n").unwrap();
        std::fs::write(svc.join("web.d/10-a.conf"), "[web]\nrestart = \"on-failure\"\nnice = 3\n").unwrap();
        std::fs::write(svc.join("web.d/30-ignored.txt"), "restart = \"always\"\n").unwrap();
        // The overrides directory wins over it and can clear lists.
        std::fs::write(ov.join("web.d/10-admin.conf"), "needs = []\n").unwrap();
        std::os::unix::fs::symlink("/dev/null", ov.join("off.mask")).unwrap();
        let masks = vec!["cli".to_string()];
        let opts = LoadOpts { overrides: Some(ov.to_str().unwrap()), masks: &masks };
        let mut errors = Vec::new();
        let loaded = load_with(&[svc.to_str().unwrap().to_string()], &opts, &mut errors);
        assert!(errors.is_empty(), "{errors:?}");
        let get = |n: &str| loaded.units.iter().find(|u| u.name == n).unwrap();
        let web = get("web");
        assert_eq!((web.restart, web.nice), (crate::config::Restart::Never, Some(3)), "the later file wins, the earlier one still applies");
        assert!(web.needs.is_empty(), "overrides.d cleared needs");
        assert_eq!(web.env, vec![("A".to_string(), "1".to_string()), ("B".to_string(), "2".to_string())]);
        assert!(get("off").masked && get("cli").masked, "a mask file and graninit.mask= both mask");
        assert!(!get("db").masked && !get("web").masked);

        // A broken drop-in is reported and the unit stays as it was.
        std::fs::write(svc.join("web.d/40-broken.conf"), "restart = \n").unwrap();
        let mut errors = Vec::new();
        let loaded = load_with(&[svc.to_str().unwrap().to_string()], &opts, &mut errors);
        assert!(errors.iter().any(|e| e.contains("40-broken.conf")), "{errors:?}");
        assert!(loaded.units.iter().any(|u| u.name == "web"));
        // Without the options the drop-ins next to the unit still apply, but
        // neither overrides.d nor the masks do.
        let mut errors = Vec::new();
        let plain = load(&[svc.to_str().unwrap().to_string()], &mut errors);
        let web = plain.units.iter().find(|u| u.name == "web").unwrap();
        assert_eq!(web.restart, crate::config::Restart::Never);
        assert_eq!(web.needs, vec!["db".to_string()]);
        assert!(plain.units.iter().all(|u| !u.masked));
        let _ = std::fs::remove_dir_all(&root);
    }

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
    fn dependencies_come_first() {
        let units = vec![
            unit("late", &["mid"], &[], &[]),
            unit("mid", &[], &["early"], &[]),
            unit("early", &[], &[], &[]),
            unit("via-before", &[], &[], &["early"]),
        ];
        let mut units = units;
        link_before(&mut units);
        let mut e = Vec::new();
        let (order, cyclic) = order(&units, &mut e);
        assert!(e.is_empty());
        assert!(cyclic.is_empty());
        assert_eq!(order.len(), 4);
        assert!(pos(&order, "early", &units) < pos(&order, "mid", &units));
        assert!(pos(&order, "mid", &units) < pos(&order, "late", &units));
        assert!(pos(&order, "via-before", &units) < pos(&order, "early", &units));
    }

    #[test]
    fn cycles_and_unknown_names_are_isolated() {
        let units = vec![
            unit("a", &["b"], &[], &[]),
            unit("b", &["a"], &[], &[]),
            unit("c", &["ghost"], &[], &[]),
            unit("d", &["a"], &[], &[]),
            unit("ok", &[], &[], &[]),
        ];
        let mut e = Vec::new();
        let (order, cyclic) = order(&units, &mut e);
        assert_eq!(order, vec![4]);
        assert_eq!(cyclic, vec![0, 1, 2, 3]);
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

    /// The shipped examples are valid and complete: they parse, every unit
    /// validates, and every dependency names a unit they define.
    #[test]
    fn examples_load_cleanly() {
        let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/examples");
        let conf = std::fs::read(format!("{dir}/graninit.conf")).unwrap();
        crate::config::GlobalCfg::from_table(crate::config::parse(&conf).unwrap(), "graninit.conf").unwrap();
        let mut errors = Vec::new();
        let loaded = load(&[format!("{dir}/services.d")], &mut errors);
        assert!(errors.is_empty(), "{errors:?}");
        assert!(loaded.cyclic.is_empty());
        assert!(loaded.units.iter().any(|u| u.builtin == Some(crate::config::Builtin::Modules)));
        for u in &loaded.units {
            assert!(u.exec.first().map_or(true, |p| !p.starts_with("/usr/bin/") && !p.starts_with("/usr/libexec/")), "{}: distribution-specific path {:?}", u.name, u.exec);
        }
    }

    /// The per-user examples (`graninit --user`) load too.
    #[test]
    fn user_examples_load_cleanly() {
        let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/examples/user/services.d");
        let mut errors = Vec::new();
        let loaded = load(&[dir.to_string()], &mut errors);
        assert!(errors.is_empty(), "{errors:?}");
        assert!(loaded.cyclic.is_empty());
        let names: Vec<&str> = loaded.units.iter().map(|u| u.name.as_str()).collect();
        for n in ["dbus-session", "pipewire", "wireplumber", "pipewire-pulse", "xdg-desktop-portal"] {
            assert!(names.contains(&n), "{n} missing in {names:?}");
        }
    }

    #[test]
    fn getty_commands() {
        let vc = getty_command("/usr/bin/agetty", "tty2", &[]);
        assert_eq!(vc, vec!["/usr/bin/agetty", "--noclear", "tty2", "38400", "linux"]);
        let ser = getty_command("/usr/bin/agetty", "ttyS0,115200", &[]);
        assert_eq!(ser, vec!["/usr/bin/agetty", "-L", "-8", "ttyS0", "115200", "vt100"]);
        let bb = getty_command("/bin/busybox", "ttyS1,9600,vt220", &[]);
        assert_eq!(bb, vec!["/bin/busybox", "getty", "-L", "9600", "ttyS1", "vt220"]);
        // Alpine's /sbin/getty is a BusyBox applet: baud before port.
        assert_eq!(getty_command("/sbin/getty", "tty1", &[]), vec!["/sbin/getty", "38400", "tty1", "linux"]);
        assert_eq!(getty_command("/sbin/getty", "ttyS0,115200", &[]), vec!["/sbin/getty", "-L", "115200", "ttyS0", "vt100"]);
        assert_eq!(getty_command("/usr/bin/fgetty", "tty3", &[]), vec!["/usr/bin/fgetty", "tty3"]);
        let custom = getty_command("/usr/bin/agetty", "tty1", &["--noclear".to_string(), "%d".to_string()]);
        assert_eq!(custom, vec!["/usr/bin/agetty", "--noclear", "/dev/tty1"]);
    }
}

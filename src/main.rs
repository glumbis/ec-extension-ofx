//! `effectcraft-helper-ofx`: EffectCraft's OpenFX effect helper.
//!
//! Started by EffectCraft with `--effectcraft-helper`, it loads the OpenFX plug-ins in the
//! standard OFX folders (and `OFX_PLUGIN_PATH`) with `effectcraft-ofx`, then serves them over
//! the external effect helper protocol (`docs/external-helpers.md`). The plug-ins run in this
//! process: if one crashes, EffectCraft reports it and starts the helper again. Plug-ins that
//! crash the helper while loading are remembered (in `EFFECTCRAFT_HELPER_STATE_DIR`) and skipped
//! on the next start.
//!
//! Run by hand: `effectcraft-helper-ofx --list [path]` prints what it would offer.

mod cache;
mod presets;
mod search;

use std::path::PathBuf;
use std::sync::Arc;

use cache::{Cache, Lazy, NO_CACHE};

use effectcraft_effects::plugin::{EffectPlugin, PluginManifest, plugin};
use effectcraft_helper_host::protocol::HELPER_ARG;
use effectcraft_helper_host::protocol::{PresetEffect, PresetTarget};
use effectcraft_helper_host::serve::{Provider, serve};

struct Ofx {
    /// Folders loaded at start-up (the standard OFX folders and `OFX_PLUGIN_PATH`).
    paths: Vec<PathBuf>,
    /// Started by EffectCraft (not `--list`).
    serving: bool,
}

/// Whether the EffectCraft at `parent_exe` has the full helper in its own `helpers/` folder. The
/// 0.26 build then offers nothing: that EffectCraft (the E1–E9 build) finds both, and the full one
/// already serves every effect.
fn has_full_helper(parent_exe: &std::path::Path) -> bool {
    let exe = if cfg!(windows) { "effectcraft-helper-ofx.exe" } else { "effectcraft-helper-ofx" };
    parent_exe.parent().is_some_and(|d| d.join("helpers").join(exe).is_file())
}

/// The program that started this one (Windows; elsewhere unknown).
fn parent_exe() -> Option<PathBuf> {
    if !cfg!(windows) {
        return None;
    }
    let me = std::process::id();
    let query = format!("(Get-Process -Id (Get-CimInstance Win32_Process -Filter 'ProcessId={me}').ParentProcessId).Path");
    let mut cmd = std::process::Command::new("powershell");
    cmd.args(["-NoProfile", "-NonInteractive", "-Command", &query]).stdin(std::process::Stdio::null()).stderr(std::process::Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    let out = cmd.output().ok()?;
    let path = String::from_utf8_lossy(&out.stdout).trim().to_string();
    (!path.is_empty()).then(|| PathBuf::from(path))
}

/// Load `path` and return the effects it registered (or had registered before).
fn load(path: &std::path::Path) -> (Vec<Arc<dyn EffectPlugin>>, Vec<String>) {
    let report = effectcraft_ofx::load_path(path);
    let effects = report.loaded.iter().filter_map(|e| plugin(&e.id)).collect();
    (effects, report.errors)
}

/// The helper's state folder, for the effect cache; none in the host-name test children.
fn state_dir() -> Option<PathBuf> {
    std::env::var_os("EFFECTCRAFT_HELPER_STATE_DIR").filter(|_| std::env::var_os(PROBE_CHILD).is_none()).map(PathBuf::from)
}

/// How [`collect`] opens a plug-in binary the cache doesn't know.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Open {
    /// Not now: counted as left for later.
    No,
    /// In this process (`--list`, `--describe`, the 0.26 build).
    Here,
    /// Described by child processes side by side: the helper never keeps it open, and a crash
    /// costs only the child. `low`: below-normal priority (the work after start-up).
    Children { low: bool },
}

/// The effects of every plug-in binary below `paths`: from the cache when `read` and the binary is
/// unchanged (same size and date), else opened as `open` says (and saved to the cache). Also says
/// how many were left for later.
fn collect(paths: &[PathBuf], read: bool, open: Open) -> (Vec<Arc<dyn EffectPlugin>>, Vec<String>, usize) {
    let mut cache = state_dir().map(|d| Cache::open(&d));
    let (mut all, mut errors, mut left) = (vec![], vec![], 0);
    let mut new = vec![];
    let mut seen = std::collections::HashSet::new();
    for p in paths {
        let (bins, errs) = effectcraft_ofx::binaries_under(p);
        errors.extend(errs);
        for bin in bins {
            if !seen.insert(bin.to_string_lossy().to_lowercase()) {
                continue;
            }
            if let Some(list) = cache.as_ref().filter(|_| read).and_then(|c| c.get(&bin)) {
                all.extend(list.into_iter().map(|m| Arc::new(Lazy::new(m, bin.clone())) as Arc<dyn EffectPlugin>));
                continue;
            }
            match open {
                Open::No => {
                    left += 1;
                    continue;
                }
                Open::Children { .. } => {
                    new.push(bin);
                    continue;
                }
                Open::Here => {}
            }
            let (effects, errs) = load(&bin);
            // A binary that failed outright is tried again next time.
            if let Some(c) = cache.as_mut().filter(|_| !effects.is_empty() || errs.is_empty()) {
                c.put(&bin, &effects);
            }
            all.extend(effects);
            errors.extend(errs);
        }
    }
    if let Open::Children { low } = open {
        for (bin, list, errs) in describe_all(&new, low) {
            // As above: a binary that failed outright (its child crashed) is tried again next time.
            if let Some(c) = cache.as_mut().filter(|_| !list.is_empty() || errs.is_empty()) {
                c.put_manifests(&bin, &list);
            }
            all.extend(list.into_iter().map(|m| Arc::new(Lazy::new(m, bin.clone())) as Arc<dyn EffectPlugin>));
            errors.extend(errs);
        }
    }
    if let Some(c) = &cache {
        c.save();
    }
    (all, errors, left)
}

/// [`describe_new`] for each of `bins`, side by side (half the CPU cores: each child is mostly
/// waiting on its plug-in's start-up), in their order. They use what memory is free; with little
/// left, no new one starts until one ends (one always runs), so the system doesn't swap.
fn describe_all(bins: &[PathBuf], low: bool) -> Vec<(PathBuf, Vec<PluginManifest>, Vec<String>)> {
    let workers = std::thread::available_parallelism().map_or(1, |n| (n.get() / 2).max(1)).min(bins.len());
    use std::sync::atomic::{AtomicUsize, Ordering};
    let (next, running) = (AtomicUsize::new(0), AtomicUsize::new(0));
    let done = std::sync::Mutex::new(Vec::new());
    std::thread::scope(|s| {
        for _ in 0..workers {
            s.spawn(|| {
                loop {
                    while running.load(Ordering::SeqCst) > 0 && effectcraft_ofx::memory_low() {
                        std::thread::sleep(std::time::Duration::from_millis(200));
                    }
                    let Some(bin) = bins.get(next.fetch_add(1, Ordering::SeqCst)) else { break };
                    running.fetch_add(1, Ordering::SeqCst);
                    let (list, errs) = describe_new(bin, low);
                    running.fetch_sub(1, Ordering::SeqCst);
                    done.lock().unwrap_or_else(std::sync::PoisonError::into_inner).push((bin.clone(), list, errs));
                }
            });
        }
    });
    let mut done = done.into_inner().unwrap_or_else(std::sync::PoisonError::into_inner);
    done.sort_by_key(|(b, _, _)| bins.iter().position(|x| x == b));
    done
}

/// The effects of a binary the cache doesn't know, described by a child process under the host
/// name it works with: the remembered one, else EffectCraft's, else the compatibility names (as
/// [`probe_host`] tries them); the one that worked is remembered.
fn describe_new(bin: &std::path::Path, low: bool) -> (Vec<PluginManifest>, Vec<String>) {
    let key = std::fs::canonicalize(bin).unwrap_or_else(|_| bin.to_path_buf());
    let stamp = host_stamp(&key);
    let memory = host_names_file();
    let known = memory.as_deref().and_then(|m| remembered(m, &stamp));
    // Plug-ins from one vendor folder want the same name: try what a neighbour took next.
    let near = memory.as_deref().and_then(|m| remembered_near(m, &key));
    let mut names: Vec<String> = known.iter().chain(near.iter()).cloned().collect();
    for n in std::iter::once(default_host_name()).chain(FALLBACK_NAMES.iter().map(|n| n.to_string())) {
        if !names.contains(&n) {
            names.push(n);
        }
    }
    let mut errors = vec![];
    for name in names {
        match run_child("--describe", bin, &name, low).as_deref().and_then(described) {
            Some((list, errs)) if !list.is_empty() => {
                if known.as_deref() != Some(name.as_str()) {
                    remember_host(memory.as_deref(), &stamp, &name);
                }
                return (list, errs);
            }
            Some((_, errs)) => errors = errs,
            None => errors = vec![format!("{}: its test process stopped or took too long", bin.display())],
        }
    }
    (vec![], errors)
}

/// The line a `--describe` child ends with: this, then `{"effects": [manifests], "errors": [..]}`
/// (plug-ins print their own lines too).
const DESCRIBED: &str = "effectcraft-describe ";

/// The effects and errors in a `--describe` child's output.
fn described(out: &str) -> Option<(Vec<PluginManifest>, Vec<String>)> {
    let v: serde_json::Value = serde_json::from_str(out.lines().rev().find_map(|l| l.strip_prefix(DESCRIBED))?).ok()?;
    Some((serde_json::from_value(v["effects"].clone()).ok()?, serde_json::from_value(v["errors"].clone()).unwrap_or_default()))
}

impl Provider for Ofx {
    fn name(&self) -> String {
        "OpenFX".into()
    }
    fn presets(&self) -> Vec<String> {
        presets::EXTENSIONS.iter().map(|e| e.to_string()).collect()
    }
    fn preset_targets(&mut self, paths: &[String], effects: &[&PluginManifest]) -> Vec<Vec<PresetTarget>> {
        presets::set_effects(effects);
        presets::targets_of(paths).into_iter().map(|t| t.into_iter().map(|(effect, name, pick)| PresetTarget { effect, name, pick }).collect()).collect()
    }
    fn read_preset(
        &mut self,
        path: &str,
        pick: Option<&str>,
        layer_size: [f64; 2],
        effects: &[&PluginManifest],
    ) -> Result<(Vec<PresetEffect>, Vec<String>), String> {
        presets::set_effects(effects);
        let found = presets::read_file(path, pick, layer_size)?;
        Ok((found.effects.into_iter().map(|(effect, values)| PresetEffect { effect, values }).collect(), found.skipped))
    }
    fn version(&self) -> String {
        env!("CARGO_PKG_VERSION").into()
    }
    fn loads(&self) -> Vec<String> {
        vec!["ofx".into(), "bundle".into()]
    }
    fn effects(&mut self) -> (Vec<Arc<dyn EffectPlugin>>, Vec<String>) {
        if self.serving && cfg!(feature = "compat-026") && parent_exe().is_some_and(|p| has_full_helper(&p)) {
            return (vec![], vec![]);
        }
        // EffectCraft gets the cached effects at once and asks for the rest after start (`load` of
        // ""), so it never waits for plug-ins to open. The 0.26 build doesn't ask: open them now.
        let open = if !self.serving || cfg!(feature = "compat-026") { Open::Here } else { Open::No };
        let (mut all, errors, left) = collect(&self.paths, std::env::var_os(NO_CACHE).is_none(), open);
        if left > 0 {
            log::info!("{left} plug-in(s) not in the cache yet: they open after start");
        }
        // Not in `--list`: the host-name test children count what it lists.
        if self.serving {
            all.push(Arc::new(search::Search::new()));
        }
        (all, errors)
    }
    fn load(&mut self, path: &str) -> Result<(Vec<Arc<dyn EffectPlugin>>, Vec<String>), String> {
        // Only new or changed binaries are opened (Search hands every folder on each time); ""
        // means this helper's own folders: what the start left for later.
        let own = path.is_empty();
        let paths = if own { self.paths.clone() } else { vec![PathBuf::from(path)] };
        // Plug-ins the cache doesn't know are described by child processes: the user's Search at
        // normal priority, what the start left for later below it.
        let how = if cfg!(feature = "compat-026") { Open::Here } else { Open::Children { low: own } };
        let (effects, mut errors, _) = collect(&paths, true, how);
        if own {
            return Ok((effects, errors));
        }
        if effects.is_empty() && errors.is_empty() {
            errors.push(format!("{path}: no OpenFX plug-ins found"));
        }
        if effects.is_empty() && !errors.is_empty() {
            return Err(errors.join("; "));
        }
        remember_picked(std::path::Path::new(path));
        Ok((effects, errors))
    }
}

/// Debug messages on stderr (the protocol uses stdout) when `EFFECTCRAFT_OFX_DEBUG=1`.
struct StderrLog;
impl log::Log for StderrLog {
    fn enabled(&self, _: &log::Metadata) -> bool {
        true
    }
    fn log(&self, r: &log::Record) {
        eprintln!("[{}] {}", r.level(), r.args());
    }
    fn flush(&self) {}
}

/// Where the files and folders picked in Effect ▸ Load Plug-ins Through Helper are kept, so they
/// load again on the next start (EffectCraft only replays them within one session).
fn picked_list() -> Option<PathBuf> {
    std::env::var_os("EFFECTCRAFT_HELPER_STATE_DIR").map(|d| PathBuf::from(d).join("ofx_picked_paths.txt"))
}

/// The remembered picks in `list` that still exist.
fn picked_paths(list: &std::path::Path) -> Vec<PathBuf> {
    std::fs::read_to_string(list).unwrap_or_default().lines().map(str::trim).filter(|l| !l.is_empty()).map(PathBuf::from).filter(|p| p.exists()).collect()
}

/// Add `path` to the remembered picks (once).
fn remember_picked(path: &std::path::Path) {
    let Some(list) = picked_list() else { return };
    let path = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let line = path.to_string_lossy().trim_start_matches(r"\\?\").to_string();
    let known = std::fs::read_to_string(&list).unwrap_or_default();
    if known.lines().any(|l| l.trim().eq_ignore_ascii_case(&line)) {
        return;
    }
    use std::io::Write;
    let _ = std::fs::OpenOptions::new().create(true).append(true).open(&list).and_then(|mut f| writeln!(f, "{line}"));
}

/// Set in the child processes that try a host name, so they don't probe in turn.
const PROBE_CHILD: &str = "EFFECTCRAFT_OFX_PROBE_CHILD";
/// Names tried in order for a binary that offers nothing under the first. Compatibility names only:
/// never a paid edition's name (that would be a way around a licence).
const FALLBACK_NAMES: [&str; 1] = ["DaVinciResolveLite"];
/// A child that takes longer than this to describe a binary counts as "no effects".
const PROBE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(180);

/// The host name `bin` works with: remembered from an earlier start, else the first name under
/// which a child process lists at least one effect (then remembered in the state folder).
fn probe_host(bin: &std::path::Path) -> Option<String> {
    if std::env::var_os(PROBE_CHILD).is_some() {
        return None;
    }
    let default = default_host_name();
    let stamp = host_stamp(bin);
    let memory = host_names_file();
    if let Some(name) = memory.as_deref().and_then(|m| remembered(m, &stamp)) {
        return Some(name);
    }
    let mut names = vec![default.clone()];
    names.extend(FALLBACK_NAMES.iter().map(|n| n.to_string()).filter(|n| *n != default));
    let found = names.into_iter().find(|n| run_child("--list", bin, n, false).is_some_and(|o| listed_count(&o) > 0)).unwrap_or(default);
    remember_host(memory.as_deref(), &stamp, &found);
    Some(found)
}

fn default_host_name() -> String {
    std::env::var("EFFECTCRAFT_OFX_HOST_NAME").ok().filter(|s| !s.trim().is_empty()).unwrap_or_else(|| "EffectCraft".into())
}

/// Where the host name each binary works with is remembered.
fn host_names_file() -> Option<PathBuf> {
    std::env::var_os("EFFECTCRAFT_HELPER_STATE_DIR").map(|d| PathBuf::from(d).join("ofx_host_names.txt"))
}

/// A binary's key in that file: its (canonical) path and date, so an update is tried again.
fn host_stamp(bin: &std::path::Path) -> String {
    format!("{}|{}", bin.display(), mtime_secs(bin))
}

fn remember_host(memory: Option<&std::path::Path>, stamp: &str, name: &str) {
    use std::io::Write;
    // One line per write, appended: children side by side add theirs without mixing.
    static WRITE: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let Some(m) = memory else { return };
    let _g = WRITE.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let line = format!("{stamp}\t{name}\n");
    let _ = std::fs::OpenOptions::new().create(true).append(true).open(m).and_then(|mut f| f.write_all(line.as_bytes()));
}

fn mtime_secs(p: &std::path::Path) -> u64 {
    std::fs::metadata(p).and_then(|m| m.modified()).ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map_or(0, |d| d.as_secs())
}

/// The name last remembered for `stamp` (path and modification time, so an update probes again).
fn remembered(memory: &std::path::Path, stamp: &str) -> Option<String> {
    let text = std::fs::read_to_string(memory).ok()?;
    text.lines().filter_map(|l| l.split_once('\t')).rfind(|(k, _)| *k == stamp).map(|(_, v)| v.trim().to_string())
}

/// The name last remembered for another binary in `bin`'s vendor folder (the one holding its
/// `.ofx.bundle`).
fn remembered_near(memory: &std::path::Path, bin: &std::path::Path) -> Option<String> {
    let vendor = |b: &std::path::Path| {
        let f = b.ancestors().find(|a| a.extension().is_some_and(|e| e.eq_ignore_ascii_case("bundle"))).and_then(|b| b.parent()).or(b.parent());
        f.map(|f| f.to_string_lossy().to_lowercase())
    };
    let folder = vendor(bin)?;
    let text = std::fs::read_to_string(memory).ok()?;
    text.lines()
        .filter_map(|l| l.split_once('\t'))
        .rfind(|(k, _)| k.rsplit_once('|').is_some_and(|(p, _)| vendor(std::path::Path::new(p)).as_ref() == Some(&folder)))
        .map(|(_, v)| v.trim().to_string())
}

/// This helper run as a child on `bin` (`mode`: `--list` or `--describe`) as the host `name`: its
/// output, or `None` when it could not start or took longer than [`PROBE_TIMEOUT`]. `low`: at
/// below-normal priority.
fn run_child(mode: &str, bin: &std::path::Path, name: &str, low: bool) -> Option<String> {
    let exe = std::env::current_exe().ok()?;
    let mut cmd = std::process::Command::new(exe);
    cmd.arg(mode)
        .arg(bin)
        .env(PROBE_CHILD, "1")
        .env("EFFECTCRAFT_OFX_HOST_NAME", name)
        .env_remove("EFFECTCRAFT_OFX_HOST_NAMES")
        .env_remove("EFFECTCRAFT_HELPER_STATE_DIR")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null());
    #[cfg(windows)]
    if low {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0000_4000); // BELOW_NORMAL_PRIORITY_CLASS
    }
    let mut child = cmd.spawn().ok()?;
    // Read as it comes: a full pipe would stop a child that lists many effects.
    let reader = child.stdout.take().map(|mut so| {
        std::thread::spawn(move || {
            use std::io::Read;
            let mut out = String::new();
            let _ = so.read_to_string(&mut out);
            out
        })
    });
    let started = std::time::Instant::now();
    let finished = loop {
        match child.try_wait() {
            Ok(Some(_)) => break true,
            Ok(None) if started.elapsed() < PROBE_TIMEOUT => std::thread::sleep(std::time::Duration::from_millis(50)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                break false;
            }
        }
    };
    let out = reader.and_then(|r| r.join().ok()).unwrap_or_default();
    finished.then_some(out)
}

/// The count in `--list`'s last line ("N effect(s), M error(s)").
fn listed_count(out: &str) -> usize {
    out.lines().rev().find_map(|l| l.split_once(" effect(s)")).and_then(|(n, _)| n.trim().parse().ok()).unwrap_or(0)
}

/// Map EffectCraft's frame exchange file: a 4K frame then costs one copy instead of a ~30 ms file
/// read or write.
#[allow(unsafe_code)]
fn map_frames(file: &std::fs::File) -> Option<effectcraft_helper_host::frames::Mapping> {
    // SAFETY: only EffectCraft and this helper open the file, and the protocol hands each image
    // region to one side at a time (EffectCraft before a request and after its reply, the helper
    // in between), so no other process changes bytes a borrowed slice covers. The file only ever
    // grows, so the mapping stays backed.
    let map = unsafe { memmap2::MmapMut::map_mut(file) }.ok()?;
    Some(Box::new(map))
}

fn main() {
    if std::env::var_os("EFFECTCRAFT_OFX_DEBUG").is_some_and(|v| v == "1") && log::set_logger(&StderrLog).is_ok() {
        log::set_max_level(log::LevelFilter::Debug);
    }
    effectcraft_ofx::stop_children_with_me();
    effectcraft_ofx::stop_with_parent();
    effectcraft_ofx::report_crashes();
    let args: Vec<String> = std::env::args().skip(1).collect();
    if let Some(dir) = std::env::var_os("EFFECTCRAFT_HELPER_STATE_DIR") {
        // Absolute: plug-ins may change the working folder while they load.
        let dir = PathBuf::from(dir);
        effectcraft_ofx::set_state_dir(std::path::absolute(&dir).unwrap_or(dir));
    }
    effectcraft_ofx::suites::set_host_prober(probe_host);
    effectcraft_helper_host::frames::set_mapper(map_frames);
    let mut paths = effectcraft_ofx::default_search_paths();
    paths.extend(picked_list().map(|l| picked_paths(&l)).unwrap_or_default());
    let mut ofx = Ofx { paths, serving: args.iter().any(|a| a == HELPER_ARG) };
    let code = if args.iter().any(|a| a == HELPER_ARG) {
        match serve(&mut ofx) {
            Ok(()) => 0,
            Err(e) => {
                eprintln!("effectcraft-helper-ofx: {e}");
                1
            }
        }
    } else if args.first().is_some_and(|a| a == "--list") {
        if let Some(p) = args.get(1) {
            ofx.paths = vec![PathBuf::from(p)];
        }
        let (effects, errors) = ofx.effects();
        for e in &effects {
            let m = e.manifest();
            println!("{}\t{}\t{}\t{} params", m.id, m.name, m.category, m.params.len());
        }
        for e in &errors {
            eprintln!("error: {e}");
        }
        println!("{} effect(s), {} error(s)", effects.len(), errors.len());
        0
    } else if args.first().is_some_and(|a| a == "--describe") {
        ofx.paths = args.get(1).map(PathBuf::from).into_iter().collect();
        let (effects, errors) = ofx.effects();
        let list: Vec<&PluginManifest> = effects.iter().map(|e| e.manifest()).collect();
        println!("{DESCRIBED}{}", serde_json::json!({"effects": list, "errors": errors}));
        0
    } else {
        eprintln!("effectcraft-helper-ofx {}: EffectCraft's OpenFX effect helper.", env!("CARGO_PKG_VERSION"));
        eprintln!("EffectCraft starts it with {HELPER_ARG}; put it in helpers/ next to EffectCraft.");
        eprintln!("`effectcraft-helper-ofx --list [path]` lists the plug-ins it finds.");
        2
    };
    // Stop the programs some plug-ins leave running (Sapphire's preset browser).
    effectcraft_ofx::shutdown();
    std::process::exit(code);
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_neighbour_in_the_vendor_folder_lends_its_host_name() {
        let dir = std::env::temp_dir().join(format!("ofx-near-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let m = dir.join("names.txt");
        let _ = std::fs::write(&m, "C:\\V\\A.ofx.bundle\\Contents\\Win64\\A.ofx|1\tDaVinciResolveLite\nC:\\W\\C.ofx|1\tEffectCraft\n");
        let near = |p: &str| super::remembered_near(&m, std::path::Path::new(p));
        assert_eq!(near("C:\\V\\B.ofx.bundle\\Contents\\Win64\\B.ofx").as_deref(), Some("DaVinciResolveLite"));
        assert_eq!(near("C:\\X\\B.ofx.bundle\\Contents\\Win64\\B.ofx"), None);
        // Only the same folder, not one above it.
        assert_eq!(near("C:\\D.ofx.bundle\\Contents\\Win64\\D.ofx"), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_described_list_is_read_from_its_marked_line() {
        let m = serde_json::json!({"api": 2, "id": "a.b", "name": "A", "category": "C", "version": "1", "author": "", "description": "", "params": []});
        let out = format!("plug-in noise\n{}{}\nmore noise\n", super::DESCRIBED, serde_json::json!({"effects": [m], "errors": ["e"]}));
        let (list, errors) = super::described(&out).unwrap_or_default();
        assert_eq!((list.len(), list.first().map(|m| m.id.as_str())), (1, Some("a.b")));
        assert_eq!(errors, ["e"]);
        assert!(super::described("crashed").is_none());
    }

    #[test]
    fn the_listed_count_is_read_from_the_last_summary_line() {
        assert_eq!(super::listed_count("a\tb\n106 effect(s), 0 error(s)\nnoise\n"), 106);
        assert_eq!(super::listed_count("0 effect(s), 2 error(s)\n"), 0);
        assert_eq!(super::listed_count("crashed"), 0);
    }

    #[test]
    fn a_start_leaves_plug_ins_it_would_have_to_open_for_later() {
        // Our test plug-in (no state folder here, so no cache: every binary would have to open).
        let Some(bundle) = std::env::var_os("EC_TEST_OFX_BUNDLE") else { return };
        let paths = [std::path::PathBuf::from(bundle)];
        let (effects, _, left) = super::collect(&paths, true, super::Open::No);
        assert!(effects.is_empty());
        assert_eq!(left, 1);
        let (effects, errors, left) = super::collect(&paths, true, super::Open::Here);
        assert!(!effects.is_empty(), "{errors:?}");
        assert_eq!(left, 0);
    }

    #[test]
    fn picked_paths_that_still_exist_are_kept() {
        let dir = std::env::temp_dir().join(format!("ofx-picked-{}", std::process::id()));
        let _ = std::fs::create_dir_all(dir.join("A.ofx.bundle"));
        let list = dir.join("ofx_picked_paths.txt");
        let a = dir.join("A.ofx.bundle");
        let _ = std::fs::write(&list, format!("{}\n\n{}\n", a.display(), dir.join("gone").display()));
        assert_eq!(super::picked_paths(&list), vec![a]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_full_helper_beside_the_app_is_found() {
        let dir = std::env::temp_dir().join(format!("ofx-full-{}", std::process::id()));
        let exe = if cfg!(windows) { "effectcraft-helper-ofx.exe" } else { "effectcraft-helper-ofx" };
        let app = dir.join("effectcraft.exe");
        assert!(!super::has_full_helper(&app));
        assert!(std::fs::create_dir_all(dir.join("helpers")).is_ok() && std::fs::write(dir.join("helpers").join(exe), b"").is_ok());
        assert!(super::has_full_helper(&app));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_latest_remembered_name_wins() {
        let dir = std::env::temp_dir().join(format!("ofx-host-names-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let m = dir.join("ofx_host_names.txt");
        let _ = std::fs::write(&m, "a.ofx|1\tEffectCraft\nb.ofx|2\tEffectCraft\na.ofx|1\tDaVinciResolveLite\n");
        assert_eq!(super::remembered(&m, "a.ofx|1").as_deref(), Some("DaVinciResolveLite"));
        assert_eq!(super::remembered(&m, "a.ofx|9"), None);
        let _ = std::fs::remove_dir_all(&dir);
    }
}

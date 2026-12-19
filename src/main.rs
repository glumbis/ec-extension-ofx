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

/// The effects of a binary the cache doesn't know, described by a child process (a plug-in that
/// crashes while it describes stops only that child).
fn describe_new(bin: &std::path::Path, low: bool) -> (Vec<PluginManifest>, Vec<String>) {
    match run_child("--describe", bin, low).as_deref().and_then(described) {
        Some(found) => found,
        None => (vec![], vec![format!("{}: its test process stopped or took too long", bin.display())]),
    }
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
        // EffectCraft gets the cached effects at once and asks for the rest after start (`load` of
        // ""), so it never waits for plug-ins to open.
        let open = if self.serving { Open::No } else { Open::Here };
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
        let how = Open::Children { low: own };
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

/// Set in the child processes that describe a binary, so they keep no state of their own.
const PROBE_CHILD: &str = "EFFECTCRAFT_OFX_PROBE_CHILD";
/// A child that takes longer than this to describe a binary counts as "no effects".
const PROBE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(180);

/// This helper run as a child on `bin` (`mode`: `--describe`) with the user's host names: its
/// output, or `None` when it could not start or took longer than [`PROBE_TIMEOUT`]. `low`: at
/// below-normal priority.
fn run_child(mode: &str, bin: &std::path::Path, low: bool) -> Option<String> {
    let exe = std::env::current_exe().ok()?;
    let mut cmd = std::process::Command::new(exe);
    cmd.arg(mode)
        .arg(bin)
        .env(PROBE_CHILD, "1")
        // The child has no state folder: give it the names from the user's file too.
        .env("EFFECTCRAFT_OFX_HOST_NAMES", effectcraft_ofx::suites::host_names_map())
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
    fn a_described_list_is_read_from_its_marked_line() {
        let m = serde_json::json!({"api": 2, "id": "a.b", "name": "A", "category": "C", "version": "1", "author": "", "description": "", "params": []});
        let out = format!("plug-in noise\n{}{}\nmore noise\n", super::DESCRIBED, serde_json::json!({"effects": [m], "errors": ["e"]}));
        let (list, errors) = super::described(&out).unwrap_or_default();
        assert_eq!((list.len(), list.first().map(|m| m.id.as_str())), (1, Some("a.b")));
        assert_eq!(errors, ["e"]);
        assert!(super::described("crashed").is_none());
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
}

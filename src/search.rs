//! "OpenFX ▸ Search for OFX Plug-ins": an effect whose button (a checkbox in the EffectCraft 0.26
//! build, which has no buttons) looks for folders of OFX plug-ins outside the standard folder and
//! remembers them like Effect ▸ Load Plug-ins Through Helper. The button's reply also hands them to
//! EffectCraft (`ec.loadPaths`), which loads them at once, with the vendors' preset folders
//! (`ec.presetPaths`) for its preset list. It never runs on its own: only when the user presses it.

use std::path::{Path, PathBuf};
use std::sync::Mutex;

use effectcraft_effects::plugin::{EffectPlugin, ParamChange, PluginFrame, PluginManifest, PluginParam, PluginParamKind, PluginParams};

pub const ID: &str = "ofxhelper.search.plugins";
/// The button. `ec_`: EffectCraft shows it as the effect's main action (blue).
const BUTTON: &str = "ec_search";
/// Folders deeper than this below a search root are not looked at.
const MAX_DEPTH: usize = 8;
const HINT: &str =
    "To find every OpenFX plug-in, inside or outside the standard folders, and load all OpenFX presets and new or updated plug-ins and presets, click Search.";
/// Preset files: Red Giant Universe, Boris FX Continuum (`.xml` holding `<bfx`, `.bsp`), Sapphire.
const PRESET_EXTS: [&str; 4] = ["rgx", "xml", "bsp", "gp"];
/// At most this many files are looked into to decide whether a `Presets` folder holds presets.
const PRESET_PROBE: usize = 2000;

pub struct Search {
    manifest: PluginManifest,
    /// The checkbox state seen by the last render (0.26 build): a search runs when it gets ticked.
    ticked: Mutex<bool>,
}

impl Search {
    pub fn new() -> Search {
        let param = |id: &str, name: &str, kind| PluginParam { id: id.into(), name: name.into(), group: String::new(), kind };
        let trigger = if cfg!(feature = "compat-026") {
            param("search", "Search now (tick it, then untick)", PluginParamKind::Checkbox { default: false })
        } else {
            param(BUTTON, "Search", PluginParamKind::Button)
        };
        let manifest = PluginManifest {
            api: 2,
            id: ID.into(),
            name: "Search for OFX Plug-ins".into(),
            category: "OpenFX".into(),
            version: env!("CARGO_PKG_VERSION").into(),
            author: String::new(),
            description: HINT.into(),
            params: vec![trigger, param("result", "Result", PluginParamKind::Text { default: HINT.into() })],
        };
        Search { manifest, ticked: Mutex::new(false) }
    }

    /// Search, remember what was found, and say so → (message, plug-in folders to load, preset
    /// folders). The standard folders are handed on too: a load opens only plug-ins that are new or
    /// changed since the cache (size and date), so a plug-in installed or updated since start shows.
    fn run(&self) -> (String, usize, Vec<PathBuf>, Vec<PathBuf>) {
        let std_paths = effectcraft_ofx::default_search_paths();
        let found = search(&roots(), &std_paths);
        for f in &found {
            crate::remember_picked(f);
        }
        let load = [std_paths.clone(), found.clone()].concat();
        let presets = preset_folders(&[roots(), std_paths].concat());
        let msg = if found.is_empty() {
            format!("No OFX plug-in folders found outside the standard folder; {} preset folder(s).", presets.len())
        } else {
            let list: Vec<String> = found.iter().map(|p| p.display().to_string()).collect();
            format!("Found {} folder(s): {}; {} preset folder(s).", found.len(), list.join("; "), presets.len())
        };
        log::info!("{msg}");
        (msg, found.len(), load, presets)
    }
}

impl EffectPlugin for Search {
    fn manifest(&self) -> &PluginManifest {
        &self.manifest
    }

    /// The picture is left as it is; in the 0.26 build a newly ticked box starts the search.
    fn render(&self, _frame: &mut PluginFrame, params: &PluginParams, _time: f64) -> Result<(), String> {
        let on = params.b("search");
        let mut was = self.ticked.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if on && !*was && cfg!(feature = "compat-026") {
            let _ = self.run();
        }
        *was = on;
        Ok(())
    }

    fn press(&self, id: &str, _params: &PluginParams, _time: f64, _layer_size: [f64; 2], _instance_key: u64) -> Result<Vec<ParamChange>, String> {
        if id != BUTTON {
            return Ok(vec![]);
        }
        let (_, folders, found, presets) = self.run();
        let lines = |v: &[PathBuf]| v.iter().map(|p| p.display().to_string()).collect::<Vec<_>>().join("\n");
        // EffectCraft takes the `ec.` replies (other ids are not settings of this effect, so a host that doesn't know them drops them).
        // EffectCraft loads in the background and sets `ec.doneParam` to `ec.doneText` when done.
        let text = |id: &str, t: String| ParamChange { id: id.into(), values: vec![], text: Some(t) };
        Ok(vec![
            text("result", "Searching…".into()),
            text("ec.doneParam", "result".into()),
            text("ec.doneText", format!("Search done: found {folders} folder(s), {{effects}} effect(s), {{presets}} preset(s).")),
            ParamChange { id: "ec.loadPaths".into(), values: vec![], text: Some(lines(&found)) },
            ParamChange { id: "ec.presetPaths".into(), values: vec![], text: Some(lines(&presets)) },
        ])
    }
}

/// Where vendors install outside the standard OFX folder. `Program Files (x86)` is left out: its
/// plug-ins are 32-bit and can't load in this 64-bit helper.
fn roots() -> Vec<PathBuf> {
    let env = |k: &str| std::env::var_os(k).map(PathBuf::from);
    if cfg!(windows) {
        [env("ProgramFiles"), env("ProgramData")].into_iter().flatten().collect()
    } else if cfg!(target_os = "macos") {
        vec![PathBuf::from("/Applications"), PathBuf::from("/Library/Application Support")]
    } else {
        vec![PathBuf::from("/opt"), PathBuf::from("/usr/local")]
    }
}

/// Folders directly holding an `.ofx.bundle` below `roots`, except inside `skip` (the standard
/// folders, which load anyway) and folders whose every bundle is also in `skip` (apps keep private
/// copies: Silhouette's BCC, Mocha and Sapphire, Topaz's own bundle).
fn search(roots: &[PathBuf], skip: &[PathBuf]) -> Vec<PathBuf> {
    let mut known = std::collections::HashSet::new();
    for s in skip {
        bundle_names(s, MAX_DEPTH, &mut known);
    }
    let skip: Vec<String> = skip.iter().map(|p| p.to_string_lossy().to_lowercase()).collect();
    let mut found = vec![];
    for r in roots {
        walk(r, MAX_DEPTH, &skip, &known, &mut found);
    }
    found.sort();
    found.dedup();
    found
}

fn is_bundle(p: &Path) -> bool {
    p.file_name().is_some_and(|n| n.to_string_lossy().to_lowercase().ends_with(".ofx.bundle"))
}

/// The (lower-case) names of the bundles below `dir`.
fn bundle_names(dir: &Path, depth: usize, out: &mut std::collections::HashSet<String>) {
    let Ok(rd) = std::fs::read_dir(dir) else { return };
    for p in rd.filter_map(|e| e.ok()).filter(|e| e.file_type().is_ok_and(|t| t.is_dir())).map(|e| e.path()) {
        if is_bundle(&p) {
            out.insert(p.file_name().map(|n| n.to_string_lossy().to_lowercase()).unwrap_or_default());
        } else if depth > 1 {
            bundle_names(&p, depth - 1, out);
        }
    }
}

fn walk(dir: &Path, depth: usize, skip: &[String], known: &std::collections::HashSet<String>, found: &mut Vec<PathBuf>) {
    let lower = dir.to_string_lossy().to_lowercase();
    if skip.iter().any(|s| lower.starts_with(s.as_str())) {
        return;
    }
    let Ok(rd) = std::fs::read_dir(dir) else { return };
    // `file_type` does not follow links, so link cycles cannot recurse forever.
    let subdirs: Vec<PathBuf> = rd.filter_map(|e| e.ok()).filter(|e| e.file_type().is_ok_and(|t| t.is_dir())).map(|e| e.path()).collect();
    let bundles: Vec<String> = subdirs.iter().filter(|p| is_bundle(p)).filter_map(|p| p.file_name()).map(|n| n.to_string_lossy().to_lowercase()).collect();
    if !bundles.is_empty() {
        if bundles.iter().any(|b| !known.contains(b)) {
            found.push(dir.to_path_buf());
        }
        return;
    }
    if depth > 1 {
        for d in subdirs.iter().filter(|d| !d.file_name().is_some_and(|n| n.eq_ignore_ascii_case("WindowsApps"))) {
            walk(d, depth - 1, skip, known, found);
        }
    }
}

/// Folders named `Presets` below `roots` that hold preset files. A found one is not looked into
/// further (EffectCraft lists every preset below it).
fn preset_folders(roots: &[PathBuf]) -> Vec<PathBuf> {
    let mut found = vec![];
    for r in roots {
        walk_presets(r, MAX_DEPTH, &mut found);
    }
    found.sort();
    found.dedup();
    found
}

fn walk_presets(dir: &Path, depth: usize, found: &mut Vec<PathBuf>) {
    let Ok(rd) = std::fs::read_dir(dir) else { return };
    let subdirs: Vec<PathBuf> = rd.filter_map(|e| e.ok()).filter(|e| e.file_type().is_ok_and(|t| t.is_dir())).map(|e| e.path()).collect();
    for d in subdirs {
        let name = d.file_name().map(|n| n.to_string_lossy().to_lowercase()).unwrap_or_default();
        let mut budget = PRESET_PROBE;
        if name == "presets" && holds_presets(&d, MAX_DEPTH, &mut budget) {
            found.push(d);
        } else if depth > 1 && name != "windowsapps" && !is_bundle(&d) {
            walk_presets(&d, depth - 1, found);
        }
    }
}

/// Whether a preset file is below `dir`, looking into at most `budget` files.
fn holds_presets(dir: &Path, depth: usize, budget: &mut usize) -> bool {
    let Ok(rd) = std::fs::read_dir(dir) else { return false };
    let mut subdirs = vec![];
    for e in rd.filter_map(|e| e.ok()) {
        let Ok(t) = e.file_type() else { continue };
        let p = e.path();
        if t.is_dir() {
            subdirs.push(p);
            continue;
        }
        if *budget == 0 {
            return false;
        }
        *budget -= 1;
        let ext = p.extension().map(|x| x.to_string_lossy().to_lowercase()).unwrap_or_default();
        if !PRESET_EXTS.contains(&ext.as_str()) {
            continue;
        }
        // Many apps keep `.xml` presets; only Continuum's (`<bfx`) are plug-in presets.
        if ext != "xml" || head(&p).contains("<bfx") {
            return true;
        }
    }
    depth > 1 && subdirs.iter().any(|d| holds_presets(d, depth - 1, budget))
}

/// The first 4 KB of a file, as text.
fn head(p: &Path) -> String {
    use std::io::Read;
    let mut buf = Vec::with_capacity(4096);
    let _ = std::fs::File::open(p).and_then(|f| f.take(4096).read_to_end(&mut buf));
    String::from_utf8_lossy(&buf).into_owned()
}

#[cfg(test)]
mod tests {
    #[test]
    fn folders_with_bundles_are_found_outside_the_standard_one() {
        let root = std::env::temp_dir().join(format!("ofx-search-{}", std::process::id()));
        let mk = |p: &str| std::fs::create_dir_all(root.join(p)).is_ok();
        assert!(
            mk("Vendor/Plugins/OFX/A.ofx.bundle/Contents")
                && mk("Std/OFX/Plugins/B.ofx.bundle")
                && mk("App/modules/B.ofx.bundle")
                && mk("Empty/OFX")
                && mk("Deep/1/2/3/4/5/6/7/8/C.ofx.bundle")
        );
        let found = super::search(std::slice::from_ref(&root), &[root.join("Std")]);
        let _ = std::fs::remove_dir_all(&root);
        // The standard folder, copies of its bundles, empty folders and folders below the depth limit are left out.
        assert_eq!(found, vec![root.join("Vendor").join("Plugins").join("OFX")]);
    }

    #[test]
    fn preset_folders_are_found_when_they_hold_plug_in_presets() {
        let root = std::env::temp_dir().join(format!("ofx-presets-{}", std::process::id()));
        let file =
            |p: &str, text: &str| std::fs::create_dir_all(root.join(p).parent().unwrap_or(&root)).and_then(|_| std::fs::write(root.join(p), text)).is_ok();
        assert!(
            file("Universe/Presets/Plugins/Blur/H Blur.rgx", "{}")
                && file("BorisFX/Continuum/presets/Glow.xml", "<?xml?><bfx>")
                && file("OtherApp/Presets/style.xml", "<?xml?><style/>")
                && file("Plain/Presets/readme.txt", "x")
        );
        let found = super::preset_folders(std::slice::from_ref(&root));
        let _ = std::fs::remove_dir_all(&root);
        // Another app's .xml presets and a folder without presets are left out.
        assert_eq!(found, vec![root.join("BorisFX").join("Continuum").join("presets"), root.join("Universe").join("Presets")]);
    }
}

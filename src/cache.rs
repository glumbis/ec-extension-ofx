//! Effect lists saved per plug-in binary (`ofx_effect_cache_<helper>.json` in the helper's state folder),
//! so a scan answers without opening every plug-in. A cached effect opens its plug-in the first
//! time it is used. A binary whose date or size changed is read again; after a scan that used the
//! cache, a background `--list` (low priority) opens everything and rewrites the cache, so changes
//! the file date does not show (a licence that unlocks effects) appear at the next scan.

use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::UNIX_EPOCH;

use effectcraft_effects::plugin::{EffectPlugin, ParamChange, PluginFrame, PluginHost, PluginManifest, PluginParams, plugin};
use serde_json::{Map, Value, json};

/// Set (to 1) in the background refresh: open every plug-in and rewrite the cache.
pub const NO_CACHE: &str = "EFFECTCRAFT_OFX_NO_CACHE";

/// `<prefix>_<helper exe name>.<ext>`: the full and the 0.26 helper share the settings folder, so
/// each keeps its own cache and refresh lock.
fn own(dir: &Path, prefix: &str, ext: &str) -> PathBuf {
    let exe = std::env::current_exe().ok().and_then(|e| e.file_stem().map(|s| s.to_string_lossy().into_owned())).unwrap_or_default();
    dir.join(format!("{prefix}_{exe}.{ext}"))
}

fn stamp(p: &Path) -> String {
    std::fs::metadata(p)
        .map(|m| format!("{}|{}", m.modified().ok().and_then(|t| t.duration_since(UNIX_EPOCH).ok()).map_or(0, |d| d.as_secs()), m.len()))
        .unwrap_or_default()
}

fn key(bin: &Path) -> String {
    bin.to_string_lossy().to_lowercase()
}

pub struct Cache {
    dir: PathBuf,
    helper: String,
    bins: Map<String, Value>,
    changed: bool,
}

impl Cache {
    pub fn open(dir: &Path) -> Cache {
        // A rebuilt helper may describe plug-ins differently, so its own file stamp is part of the key.
        let helper = std::env::current_exe().map(|e| stamp(&e)).unwrap_or_default();
        let v: Value = std::fs::read(own(dir, "ofx_effect_cache", "json")).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or(Value::Null);
        let bins = if v["helper"] == helper.as_str() { v["binaries"].as_object().cloned().unwrap_or_default() } else { Map::new() };
        Cache { dir: dir.to_path_buf(), helper, bins, changed: false }
    }

    /// The saved effects of `bin`, if its date and size are unchanged.
    pub fn get(&self, bin: &Path) -> Option<Vec<PluginManifest>> {
        let e = self.bins.get(&key(bin))?;
        if e["stamp"] != stamp(bin).as_str() {
            return None;
        }
        serde_json::from_value(e["effects"].clone()).ok()
    }

    pub fn put(&mut self, bin: &Path, effects: &[Arc<dyn EffectPlugin>]) {
        let list: Vec<PluginManifest> = effects.iter().map(|e| e.manifest().clone()).collect();
        self.put_manifests(bin, &list);
    }

    pub fn put_manifests(&mut self, bin: &Path, list: &[PluginManifest]) {
        self.bins.insert(key(bin), json!({"stamp": stamp(bin), "effects": list}));
        self.changed = true;
    }

    pub fn save(&self) {
        if !self.changed {
            return;
        }
        // Written aside and renamed, so a helper reading at the same time never sees half a file.
        let file = own(&self.dir, "ofx_effect_cache", "json");
        let tmp = file.with_extension(format!("{}.tmp", std::process::id()));
        // The GPU modes the render helper remembered (ofx-host `gpu::remember`) are kept as on disk.
        let gpu = std::fs::read(&file).ok().and_then(|b| serde_json::from_slice::<Value>(&b).ok()).map(|v| v["gpu"].clone()).unwrap_or(Value::Null);
        let mut v = json!({"helper": self.helper, "binaries": self.bins});
        if gpu.is_object() {
            v["gpu"] = gpu;
        }
        if serde_json::to_vec(&v).is_ok_and(|b| std::fs::write(&tmp, b).is_ok()) && std::fs::rename(&tmp, &file).is_err() {
            let _ = std::fs::remove_file(&tmp);
        }
    }
}

/// The same settings, read the same way: defaults may differ (spektrafilm draws a random grain seed
/// default on every load), EffectCraft keeps the cached ones.
fn same_layout(a: &PluginManifest, b: &PluginManifest) -> bool {
    let strip = |m: &PluginManifest| {
        let mut v = serde_json::to_value(m).unwrap_or(Value::Null);
        if let Some(ps) = v.get_mut("params").and_then(Value::as_array_mut) {
            for p in ps {
                if let Some(o) = p.as_object_mut() {
                    o.remove("default");
                }
            }
        }
        v
    };
    a == b || strip(a) == strip(b)
}

/// A cached effect: its plug-in is opened the first time the effect renders, pads or is pressed.
pub struct Lazy {
    manifest: PluginManifest,
    bin: PathBuf,
    real: OnceLock<Result<Arc<dyn EffectPlugin>, String>>,
}

impl Lazy {
    pub fn new(manifest: PluginManifest, bin: PathBuf) -> Lazy {
        Lazy { manifest, bin, real: OnceLock::new() }
    }

    fn real(&self) -> Result<&Arc<dyn EffectPlugin>, String> {
        self.real
            .get_or_init(|| {
                let report = effectcraft_ofx::load_path(&self.bin);
                let name = &self.manifest.name;
                let e = plugin(&self.manifest.id)
                    .ok_or_else(|| format!("{name}: no longer in {} ({}); scan for effect helpers again", self.bin.display(), report.errors.join("; ")))?;
                // EffectCraft lays the settings out by the cached manifest: a different one would mix them up.
                if !same_layout(e.manifest(), &self.manifest) {
                    return Err(format!("{name}: the plug-in changed since the last scan; scan for effect helpers again"));
                }
                Ok(e)
            })
            .as_ref()
            .map_err(Clone::clone)
    }

    /// The plug-in, only if it is already open (polls must not open it).
    fn opened(&self) -> Option<&Arc<dyn EffectPlugin>> {
        self.real.get().and_then(|r| r.as_ref().ok())
    }
}

impl EffectPlugin for Lazy {
    fn manifest(&self) -> &PluginManifest {
        &self.manifest
    }
    fn render(&self, frame: &mut PluginFrame, params: &PluginParams, time: f64) -> Result<(), String> {
        self.real()?.render(frame, params, time)
    }
    fn source(&self) -> String {
        self.bin.to_string_lossy().into_owned()
    }
    fn padding(&self, params: &PluginParams, time: f64, scale: f64, layer_size: [f64; 2], instance_key: u64) -> u32 {
        self.real().map_or(0, |e| e.padding(params, time, scale, layer_size, instance_key))
    }
    fn render_v2(&self, frame: &mut PluginFrame, params: &PluginParams, time: f64, host: &dyn PluginHost) -> Result<(), String> {
        self.real()?.render_v2(frame, params, time, host)
    }
    fn reads_other_times(&self) -> bool {
        self.opened().is_some_and(|e| e.reads_other_times())
    }
    fn press(&self, id: &str, params: &PluginParams, time: f64, layer_size: [f64; 2], instance_key: u64) -> Result<Vec<ParamChange>, String> {
        self.real()?.press(id, params, time, layer_size, instance_key)
    }
    fn changes(&self, instance_key: u64) -> Vec<ParamChange> {
        self.opened().map(|e| e.changes(instance_key)).unwrap_or_default()
    }
    fn changes_with(&self, instance_key: u64, host: &dyn PluginHost) -> Vec<ParamChange> {
        self.opened().map(|e| e.changes_with(instance_key, host)).unwrap_or_default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_saved_list_is_used_until_the_binary_changes() {
        let dir = std::env::temp_dir().join(format!("ofx-cache-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let bin = dir.join("A.ofx");
        assert!(std::fs::write(&bin, b"one").is_ok());
        let mut c = Cache::open(&dir);
        assert!(c.get(&bin).is_none());
        c.put(&bin, &[]);
        c.save();
        let c = Cache::open(&dir);
        assert_eq!(c.get(&bin).map(|l| l.len()), Some(0));
        // Remembered GPU modes survive a scan saving the list again.
        let file = own(&dir, "ofx_effect_cache", "json");
        let mut v: Value = std::fs::read(&file).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or(Value::Null);
        v["gpu"] = json!({"a.effect": "OpenCL"});
        assert!(std::fs::write(&file, v.to_string()).is_ok());
        let mut c2 = Cache::open(&dir);
        c2.put(&bin, &[]);
        c2.save();
        let v: Value = std::fs::read(&file).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or(Value::Null);
        assert_eq!(v["gpu"]["a.effect"], "OpenCL");
        // A different size is a different plug-in.
        assert!(std::fs::write(&bin, b"longer").is_ok());
        assert!(c.get(&bin).is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod layout_tests {
    use super::*;

    #[test]
    fn defaults_do_not_count_but_options_do() {
        let m = |default: f64, options: &[&str]| -> PluginManifest {
            serde_json::from_value(json!({"id": "x", "name": "x", "category": "", "api": 2, "params": [
                {"id": "seed", "name": "Seed", "type": "slider", "default": default},
                {"id": "mode", "name": "Mode", "type": "popup", "default": 0, "options": options}
            ]}))
            .unwrap()
        };
        assert!(same_layout(&m(1.0, &["a"]), &m(2.0, &["a"])));
        assert!(!same_layout(&m(1.0, &["a"]), &m(1.0, &["a", "b"])));
    }
}

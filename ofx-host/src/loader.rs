//! Finding, loading and describing OFX plug-in binaries, and registering them as effects.
//!
//! Bundle layout: `X.ofx.bundle/Contents/{Win64,MacOS,Linux-x86-64}/X.ofx`. A binary exports
//! `OfxGetNumberOfPlugins` and `OfxGetPlugin` (and optionally `OfxSetHost`). For each plug-in the
//! loader runs `Load`, `Describe` and `DescribeInContext` for the preferred context
//! (Filter, General, Transition, Generator), maps the parameters to a manifest and registers an
//! [`OfxEffect`]. Libraries stay loaded for the life of the process.

use std::collections::HashMap;
use std::ffi::c_int;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};

use effectcraft_effects::plugin::{PLUGIN_API_VERSION, PluginManifest, register_plugin};

use crate::clips::{Comps, Depth};
use crate::effect::OfxEffect;
use crate::ffi::*;
use crate::instance::{ClipCfg, ClipRole, EffectCfg, EffectObj, Instance, PluginEntry, Safety};
use crate::params::{PKind, ParamObj, map_params};
use crate::props::PropSet;
use crate::suites::{host_name_for_binary, host_ptr_for, host_ptr_named};
use crate::{LoadReport, LoadedEffect};

/// The directory inside a bundle's `Contents` that holds this platform's binary.
#[cfg(all(windows, target_arch = "x86_64"))]
const PLATFORM_DIR: &str = "Win64";
#[cfg(all(windows, not(target_arch = "x86_64")))]
const PLATFORM_DIR: &str = "Win32";
#[cfg(target_os = "macos")]
const PLATFORM_DIR: &str = "MacOS";
#[cfg(all(not(windows), not(target_os = "macos"), target_arch = "x86_64"))]
const PLATFORM_DIR: &str = "Linux-x86-64";
#[cfg(all(not(windows), not(target_os = "macos"), not(target_arch = "x86_64")))]
const PLATFORM_DIR: &str = "Linux-aarch64";

const MAX_DEPTH: usize = 8;

fn load_lock() -> &'static Mutex<()> {
    static L: OnceLock<Mutex<()>> = OnceLock::new();
    L.get_or_init(|| Mutex::new(()))
}

/// Effects already loaded, by canonical binary path (re-loading a path reports them again).
fn loaded_cache() -> &'static Mutex<HashMap<PathBuf, Vec<LoadedEffect>>> {
    static L: OnceLock<Mutex<HashMap<PathBuf, Vec<LoadedEffect>>>> = OnceLock::new();
    L.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Standard OFX locations for this OS plus every entry of `OFX_PLUGIN_PATH`.
pub fn default_search_paths() -> Vec<PathBuf> {
    let mut v: Vec<PathBuf> = Vec::new();
    // Opt-in: only the OFX_PLUGIN_PATH entries (a test or a host that names exactly what to load).
    let only_env = std::env::var_os("EFFECTCRAFT_OFX_ONLY_PLUGIN_PATH").is_some_and(|v| v == "1");
    #[cfg(windows)]
    if !only_env {
        let common = std::env::var_os("CommonProgramFiles").map(PathBuf::from).unwrap_or_else(|| PathBuf::from(r"C:\Program Files\Common Files"));
        v.push(common.join("OFX").join("Plugins"));
        v.push(PathBuf::from(r"C:\Program Files\Common Files\OFX\Plugins"));
    }
    #[cfg(target_os = "macos")]
    if !only_env {
        v.push(PathBuf::from("/Library/OFX/Plugins"));
    }
    #[cfg(all(not(windows), not(target_os = "macos")))]
    if !only_env {
        v.push(PathBuf::from("/usr/OFX/Plugins"));
    }
    if let Some(p) = std::env::var_os("OFX_PLUGIN_PATH") {
        v.extend(std::env::split_paths(&p).filter(|p| !p.as_os_str().is_empty()));
    }
    let mut seen = std::collections::HashSet::new();
    v.retain(|p| seen.insert(p.to_string_lossy().to_lowercase()));
    v
}

/// Load an `.ofx` binary, an `.ofx.bundle` folder, or every bundle below a folder.
pub fn load_path(path: &Path) -> LoadReport {
    let _guard = load_lock().lock().unwrap_or_else(PoisonError::into_inner);
    let mut report = LoadReport::default();
    let mut binaries: Vec<(PathBuf, String)> = Vec::new();
    if !path.exists() {
        report.errors.push(format!("{}: no such file or folder", path.display()));
        return report;
    }
    find_binaries(path, 0, &mut binaries, &mut report.errors);
    if binaries.is_empty() && report.errors.is_empty() {
        report.errors.push(format!("{}: no OpenFX plug-ins found", path.display()));
    }
    if binaries.iter().any(|(b, _)| is_sapphire(b)) && loaded_cache().lock().unwrap_or_else(PoisonError::into_inner).is_empty() {
        open_before_sapphire();
    }
    for (bin, bundle) in binaries {
        load_binary(&bin, &bundle, &mut report);
    }
    report
}

fn is_sapphire(bin: &Path) -> bool {
    bin.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.eq_ignore_ascii_case("Sapphire.ofx"))
}

/// Sapphire can crash in its start-up, on and off, when it is the first plug-in its process opens;
/// with Continuum opened before it in the process it never did in testing. So Continuum's main binary opens first when installed; its effects aren't reported.
fn open_before_sapphire() {
    let Some(dir) = std::env::var_os("CommonProgramFiles") else { return };
    let bundle = Path::new(&dir).join(r"OFX\Plugins\BorisFX\Continuum\BCC_OFX.ofx.bundle");
    let (mut bins, mut errors) = (Vec::new(), Vec::new());
    if bundle.exists() {
        find_binaries(&bundle, 0, &mut bins, &mut errors);
    }
    if let Some((bin, name)) = bins.into_iter().next() {
        log::info!("opening {} before Sapphire", bin.display());
        load_binary(&bin, &name, &mut LoadReport::default());
    }
}

/// The plug-in binaries below `path` (as [`load_path`] would load them), without loading any.
pub fn binaries_under(path: &Path) -> (Vec<PathBuf>, Vec<String>) {
    let (mut found, mut errors) = (Vec::new(), Vec::new());
    if path.exists() {
        find_binaries(path, 0, &mut found, &mut errors);
    }
    (found.into_iter().map(|(b, _)| b).collect(), errors)
}

fn is_bundle(p: &Path) -> bool {
    p.file_name().and_then(|n| n.to_str()).map(|n| n.to_lowercase().ends_with(".ofx.bundle")).unwrap_or(false)
}

fn is_ofx_file(p: &Path) -> bool {
    p.extension().and_then(|e| e.to_str()).map(|e| e.eq_ignore_ascii_case("ofx")).unwrap_or(false)
}

/// The binary inside a bundle.
fn bundle_binary(bundle: &Path) -> Option<PathBuf> {
    let name = bundle.file_name()?.to_str()?;
    let stem = name.get(..name.len().checked_sub(".ofx.bundle".len())?)?;
    let dir = bundle.join("Contents").join(PLATFORM_DIR);
    let exact = dir.join(format!("{stem}.ofx"));
    if exact.is_file() {
        return Some(exact);
    }
    std::fs::read_dir(&dir).ok()?.filter_map(|e| e.ok()).map(|e| e.path()).find(|p| p.is_file() && is_ofx_file(p))
}

/// The `.ofx.bundle` folder a bare binary belongs to: `X.ofx.bundle/Contents/<platform>/X.ofx`.
/// Pure path logic (the platform directory may have any name, nothing is read from disk).
fn bundle_of(bin: &Path) -> Option<PathBuf> {
    let platform = bin.parent()?;
    let contents = platform.parent()?;
    if !contents.file_name()?.to_str()?.eq_ignore_ascii_case("Contents") {
        return None;
    }
    let bundle = contents.parent()?;
    is_bundle(bundle).then(|| bundle.to_path_buf())
}

fn find_binaries(path: &Path, depth: usize, out: &mut Vec<(PathBuf, String)>, errors: &mut Vec<String>) {
    if path.is_file() {
        // A bare binary inside a bundle reports (and describes) its bundle folder; otherwise the binary itself.
        let bundle = bundle_of(path).unwrap_or_else(|| path.to_path_buf());
        out.push((path.to_path_buf(), bundle.to_string_lossy().into_owned()));
        return;
    }
    if is_bundle(path) {
        match bundle_binary(path) {
            Some(b) => out.push((b, path.to_string_lossy().into_owned())),
            None => errors.push(format!("{}: no {PLATFORM_DIR} binary in this bundle", path.display())),
        }
        return;
    }
    if depth >= MAX_DEPTH {
        return;
    }
    let Ok(rd) = std::fs::read_dir(path) else {
        errors.push(format!("{}: cannot read folder", path.display()));
        return;
    };
    let mut entries: Vec<PathBuf> = rd.filter_map(|e| e.ok()).map(|e| e.path()).collect();
    entries.sort();
    for p in entries {
        // `symlink_metadata` does not follow links, so link cycles cannot recurse forever.
        let Ok(meta) = std::fs::symlink_metadata(&p) else { continue };
        if meta.is_dir() {
            find_binaries(&p, depth + 1, out, errors);
        } else if meta.is_file() && is_ofx_file(&p) {
            let bundle = bundle_of(&p).unwrap_or_else(|| p.clone());
            out.push((p.clone(), bundle.to_string_lossy().into_owned()));
        }
    }
}

type CountFn = unsafe extern "C" fn() -> c_int;
type GetPluginFn = unsafe extern "C" fn(c_int) -> *mut OfxPlugin;
type SetHostFn = unsafe extern "C" fn(*mut OfxHost);

fn open_library(path: &Path) -> Result<libloading::Library, String> {
    // SAFETY: loading a native library runs its initialisers; that is what loading a plug-in is.
    #[cfg(windows)]
    {
        use libloading::os::windows::{LOAD_WITH_ALTERED_SEARCH_PATH, Library};
        // LOAD_WITH_ALTERED_SEARCH_PATH needs an absolute path with backslashes (forward slashes
        // make the loader fail).
        let native = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
        let native = PathBuf::from(native.to_string_lossy().replace('/', "\\"));
        unsafe { Library::load_with_flags(&native, LOAD_WITH_ALTERED_SEARCH_PATH) }.map(libloading::Library::from).map_err(|e| lib_error(&e))
    }
    #[cfg(not(windows))]
    {
        unsafe { libloading::Library::new(path) }.map_err(|e| lib_error(&e))
    }
}

/// A loader error with the OS reason it wraps (libloading's own message omits it on Windows).
fn lib_error(e: &libloading::Error) -> String {
    match std::error::Error::source(e) {
        Some(src) => format!("{e}: {src}"),
        None => e.to_string(),
    }
}

fn load_binary(bin: &Path, bundle: &str, report: &mut LoadReport) {
    let key = std::fs::canonicalize(bin).unwrap_or_else(|_| bin.to_path_buf());
    if let Some(done) = loaded_cache().lock().unwrap_or_else(PoisonError::into_inner).get(&key) {
        report.loaded.extend(done.iter().cloned());
        return;
    }
    let label = bin.display().to_string();
    // A binary that crashed the process last time is skipped; the crash marker stays on disk
    // until this binary has been loaded and described (the guard removes it when dropped).
    let _marker = match crate::blocklist::begin(&key, &label) {
        Ok(g) => g,
        Err(e) => {
            report.errors.push(e);
            return;
        }
    };
    let lib = match open_library(bin) {
        Ok(l) => l,
        Err(e) => {
            report.errors.push(format!("{label}: cannot load the library: {e}"));
            return;
        }
    };
    // The library stays loaded for the life of the process: plug-ins keep code and state alive.
    let lib: &'static libloading::Library = Box::leak(Box::new(lib));
    // SAFETY: these are the entry points the OFX specification requires of every binary.
    let (count, get): (CountFn, GetPluginFn) = unsafe {
        match (lib.get::<CountFn>(b"OfxGetNumberOfPlugins\0"), lib.get::<GetPluginFn>(b"OfxGetPlugin\0")) {
            (Ok(c), Ok(g)) => (*c, *g),
            _ => {
                report.errors.push(format!("{label}: not an OpenFX plug-in (OfxGetNumberOfPlugins / OfxGetPlugin not exported)"));
                return;
            }
        }
    };
    let host_name = host_name_for_binary(&key);
    // Some plug-ins export `OfxSetHost` as well.
    // SAFETY: optional entry point with the documented shape.
    if let Ok(sh) = unsafe { lib.get::<SetHostFn>(b"OfxSetHost\0") } {
        let sh: SetHostFn = *sh;
        let _ = std::panic::catch_unwind(|| unsafe { sh(host_ptr_named(&host_name)) });
    }
    // SAFETY: as above.
    let n = std::panic::catch_unwind(|| unsafe { count() }).unwrap_or(0).clamp(0, 4096);
    let lock = Arc::new(Mutex::new(()));
    let mut here: Vec<LoadedEffect> = Vec::new();
    let mut plugins: Vec<(*mut OfxPlugin, String, (u32, u32))> = Vec::new();
    for i in 0..n {
        // SAFETY: as above.
        let p = std::panic::catch_unwind(|| unsafe { get(i) }).unwrap_or(std::ptr::null_mut());
        if p.is_null() {
            report.errors.push(format!("{label}: OfxGetPlugin({i}) returned null"));
            continue;
        }
        // SAFETY: a non-null OfxPlugin* from the binary; the struct is static data in the plug-in.
        let pr = unsafe { &*p };
        let id = effect_id(unsafe { str_arg(pr.plugin_identifier) }.unwrap_or(""));
        plugins.push((p, id, (pr.plugin_version_major, pr.plugin_version_minor)));
    }
    for (p, id, version) in &plugins {
        // A binary may carry several versions of one plug-in (openfx-misc keeps old majors for old
        // projects). Hosts use the highest version, so the others aren't described or registered.
        if plugins.iter().any(|(_, other, v)| other == id && v > version) {
            continue;
        }
        match describe_plugin(*p, bin, bundle, &host_name, lock.clone()) {
            Ok(Some(e)) => here.push(e),
            Ok(None) => {}
            Err(e) => report.errors.push(format!("{label}: {e}")),
        }
    }
    report.loaded.extend(here.iter().cloned());
    if !here.is_empty() {
        loaded_cache().lock().unwrap_or_else(PoisonError::into_inner).insert(key, here);
    }
}

fn short_context(ctx: &str) -> &'static str {
    match ctx {
        CTX_FILTER => "filter",
        CTX_GENERAL => "general",
        CTX_TRANSITION => "transition",
        CTX_GENERATOR => "generator",
        _ => "other",
    }
}

/// The effect id: the OFX identifier lower-cased, invalid characters replaced by `_`.
fn effect_id(ofx_id: &str) -> String {
    let mut id: String = ofx_id.to_lowercase().chars().map(|c| if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') { c } else { '_' }).collect();
    if id.is_empty() {
        id = "unnamed".into();
    }
    if id.starts_with("ec.") {
        id = format!("ofx.{id}");
    }
    id
}

fn pick_comps(listed: &[String]) -> Comps {
    let has = |c: Comps| listed.iter().any(|s| s == c.name());
    if listed.is_empty() || has(Comps::Rgba) {
        Comps::Rgba
    } else if has(Comps::Rgb) {
        Comps::Rgb
    } else if has(Comps::Alpha) {
        Comps::Alpha
    } else {
        Comps::Rgba
    }
}

/// Load, describe and register one plug-in. `Ok(None)` = skipped (not an image effect).
fn describe_plugin(ptr: *mut OfxPlugin, bin: &Path, bundle: &str, host_name: &str, lock: Arc<Mutex<()>>) -> Result<Option<LoadedEffect>, String> {
    // SAFETY: a non-null OfxPlugin* from the binary; the struct is static data in the plug-in.
    let p = unsafe { &*ptr };
    let ofx_id = unsafe { str_arg(p.plugin_identifier) }.unwrap_or("").to_string();
    if ofx_id.is_empty() {
        return Err("a plug-in has no identifier".into());
    }
    if unsafe { str_arg(p.plugin_api) } != Some(IMAGE_EFFECT_API) {
        return Ok(None);
    }
    if p.api_version != 1 {
        return Err(format!("{ofx_id}: unsupported image-effect API version {}", p.api_version));
    }
    let (Some(set_host), Some(main)) = (p.set_host, p.main_entry) else { return Err(format!("{ofx_id}: missing setHost or mainEntry")) };
    // SAFETY: the plug-in's setHost with a process-lifetime host block (named for this plug-in).
    std::panic::catch_unwind(|| unsafe { set_host(host_ptr_for(&ofx_id, host_name)) }).map_err(|_| format!("{ofx_id}: setHost panicked"))?;
    let entry = Arc::new(PluginEntry { main, ofx_id: ofx_id.clone(), lock });

    let status =
        |what: &str, s: OfxStatus| -> Result<(), String> { if s == K_STAT_OK { Ok(()) } else { Err(format!("{ofx_id}: {what} failed (OFX status {s})")) } };
    status("Load", entry.call(ACT_LOAD, std::ptr::null(), None, None))?;

    let new_desc = || -> Result<Box<EffectObj>, String> {
        let desc = EffectObj::new_descriptor();
        desc.props.put_ptr(IE_PLUGIN_HANDLE, ptr as usize);
        // The bundle folder itself (plug-ins append `Contents/Resources/...`); unset when no bundle is known.
        if !bundle.is_empty() && bundle != bin.to_string_lossy() {
            desc.props.put_str(P_PLUGIN_FILE_PATH, bundle);
        }
        status("Describe", entry.call(ACT_DESCRIBE, desc.handle(), None, None))?;
        Ok(desc)
    };
    let mut desc = new_desc()?;

    let contexts = desc.props.strs(IE_SUPPORTED_CONTEXTS);
    // General before Filter: only General describes a plug-in's extra inputs (map, mask or insert layers).
    let mut context = [CTX_GENERAL, CTX_FILTER, CTX_TRANSITION, CTX_GENERATOR]
        .into_iter()
        .find(|c| contexts.iter().any(|s| s == c))
        .ok_or_else(|| format!("{ofx_id}: no supported context (needs filter, general, transition or generator; has {contexts:?})"))?;

    let depths = desc.props.strs(IE_SUPPORTED_PIXEL_DEPTHS);
    let depth = if depths.is_empty() {
        Depth::Float
    } else {
        [Depth::Float, Depth::Short, Depth::Byte]
            .into_iter()
            .find(|d| depths.iter().any(|s| s == d.name()))
            .ok_or_else(|| format!("{ofx_id}: needs an unsupported pixel depth {depths:?}"))?
    };
    let safety = match desc.props.str(IE_RENDER_THREAD_SAFETY).as_deref() {
        Some(IE_RENDER_UNSAFE) => Safety::Unsafe,
        Some(IE_RENDER_FULLY_SAFE) => Safety::FullySafe,
        _ => Safety::InstanceSafe,
    };

    let describe_in = |desc: &EffectObj, context: &str| {
        let inp = PropSet::new();
        inp.put_str(IE_CONTEXT, context);
        status("DescribeInContext", entry.call(ACT_DESCRIBE_IN_CONTEXT, desc.handle(), Some(&inp), None))
    };
    describe_in(&desc, context)?;
    // In General some plug-ins name their main input something else (Sapphire's "Background", or
    // "From"/"To"), which would leave the effect's own layer unconnected: use Filter for those.
    let mut has_source = false;
    desc.each_clip(|c| has_source |= c.name == CLIP_SOURCE);
    if context == CTX_GENERAL && !has_source && contexts.iter().any(|s| s == CTX_FILTER) {
        desc = new_desc()?;
        context = CTX_FILTER;
        describe_in(&desc, context)?;
    }

    // Clips: Output; the effect's own layer; everything else becomes a Layer parameter.
    let mut clip_infos: Vec<(String, Comps, bool)> = Vec::new();
    desc.each_clip(|c| clip_infos.push((c.name.clone(), pick_comps(&c.props.strs(IE_SUPPORTED_COMPONENTS)), c.props.flag(CLIP_OPTIONAL, false))));
    if !clip_infos.iter().any(|(n, ..)| n == CLIP_OUTPUT) {
        return Err(format!("{ofx_id}: describes no Output clip"));
    }
    let standard = if context == CTX_TRANSITION { CLIP_SOURCE_FROM } else { CLIP_SOURCE };
    // Silhouette names its main input "input" even in Filter: then the first required clip is the effect's layer.
    // Filter only: General-only plug-ins (Sapphire's S_Layer "Background") keep every clip as a layer picker.
    let input_name = if context != CTX_FILTER || clip_infos.iter().any(|(n, ..)| n == standard) {
        standard.to_string()
    } else {
        clip_infos.iter().find(|(n, _, optional)| n != CLIP_OUTPUT && !optional).map_or_else(|| standard.to_string(), |c| c.0.clone())
    };
    let input_name = input_name.as_str();
    log::debug!(
        "{ofx_id}: contexts {contexts:?}, using {context}, clips {:?}",
        clip_infos.iter().map(|c| format!("{}{}", c.0, if c.2 { "?" } else { "" })).collect::<Vec<_>>()
    );
    let layer_clips: Vec<String> = clip_infos.iter().filter(|(n, ..)| n != CLIP_OUTPUT && n != input_name).map(|(n, ..)| n.clone()).collect();
    let page_order = desc.props.strs(IE_PARAM_PAGE_ORDER);
    // Universe reads its normalised positions raw, centre-origin (checked against After Effects).
    let centred_points = ofx_id.to_ascii_lowercase().starts_with("com.redgiantsoftware.universe");
    let mut mapped = map_params(&desc.params, &page_order, &layer_clips, centred_points);

    let clips: Vec<ClipCfg> = clip_infos
        .into_iter()
        .map(|(name, comps, optional)| {
            let role = if name == CLIP_OUTPUT {
                ClipRole::Output
            } else if name == input_name {
                ClipRole::Input
            } else {
                let pid = mapped.bindings.layers.iter().find(|l| l.clip == name).map(|l| l.param_id.clone()).unwrap_or_else(|| name.clone());
                ClipRole::Layer(pid)
            };
            ClipCfg { name, role, comps, optional }
        })
        .collect();
    let supported = [Depth::Byte, Depth::Short, Depth::Float].into_iter().filter(|d| depths.is_empty() || depths.iter().any(|s| s == d.name())).collect();
    let cfg = Arc::new(EffectCfg { context: context.to_string(), clips, depth, supported, safety, slave_params: desc.props.strs(IE_CLIP_PREFS_SLAVE_PARAM) });

    if fill_runtime_menus(&entry, &cfg, &desc) {
        mapped = map_params(&desc.params, &page_order, &layer_clips, centred_points);
    }

    // A plug-in that renders only on a GPU is not offered without a GPU mode it can use here.
    if crate::gpu::gpu_only(&[&desc.props]) && crate::gpu::chain(&desc.props, &ofx_id, &[]).is_empty() {
        return Err(format!("{ofx_id}: it renders only on a GPU (CUDA, Metal, OpenCL or OpenGL), and none it supports is available here"));
    }
    let name = desc.props.str(P_LABEL).filter(|s| !s.trim().is_empty()).unwrap_or_else(|| ofx_id.clone());
    let category = desc
        .props
        .str(IE_GROUPING)
        .and_then(|g| g.split('/').map(str::trim).find(|s| !s.is_empty()).map(str::to_string))
        .unwrap_or_else(|| "OpenFX".to_string());
    let id = effect_id(&ofx_id);
    let manifest = PluginManifest {
        api: PLUGIN_API_VERSION,
        id: id.clone(),
        name: name.clone(),
        category: category.clone(),
        version: format!("{}.{}", p.plugin_version_major, p.plugin_version_minor),
        author: String::new(),
        description: desc.props.str(P_PLUGIN_DESCRIPTION).unwrap_or_default(),
        params: mapped.params,
    };
    let source = bin.to_string_lossy().into_owned();
    let effect = OfxEffect::new(manifest, entry, cfg, desc, mapped.bindings, source);
    register_plugin(Arc::new(effect)).map_err(|e| format!("{ofx_id}: {e}"))?;
    Ok(Some(LoadedEffect { id, name, category, ofx_id, context: short_context(context).to_string(), bundle: bundle.to_string() }))
}

/// Menus a plug-in leaves empty in its description and fills when an instance is made (Dehancer's
/// film profiles, cameras): make one instance now and copy its menus into the description, so the
/// effect list shows them. True when a menu was filled.
fn fill_runtime_menus(entry: &Arc<PluginEntry>, cfg: &Arc<EffectCfg>, desc: &EffectObj) -> bool {
    let is_menu = |k: PKind| matches!(k, PKind::Choice | PKind::StrChoice);
    // SAFETY: the parameter boxes live as long as `desc`, which outlives this function.
    let empty: Vec<&ParamObj> =
        desc.params.all().iter().filter_map(|p| unsafe { p.as_ref() }).filter(|p| is_menu(p.kind) && p.props.strs(PP_CHOICE_OPTION).is_empty()).collect();
    if empty.is_empty() {
        return false;
    }
    let started = std::time::Instant::now();
    let mut inst = Instance::build(entry.clone(), cfg.clone(), desc);
    if let Err(e) = inst.create() {
        log::debug!("{}: no instance for its menus ({e})", entry.ofx_id);
        return false;
    }
    let mut filled = 0;
    for p in empty {
        let Some(q) = inst.obj.param(&p.name) else { continue };
        let options = q.props.strs(PP_CHOICE_OPTION);
        if options.is_empty() {
            continue;
        }
        p.props.put_strs(PP_CHOICE_OPTION, &options.iter().map(String::as_str).collect::<Vec<_>>());
        let enums = q.props.strs(PP_CHOICE_ENUM);
        if !enums.is_empty() {
            p.props.put_strs(PP_CHOICE_ENUM, &enums.iter().map(String::as_str).collect::<Vec<_>>());
        }
        filled += 1;
    }
    drop(inst); // destroys the instance
    log::info!("{}: {filled} menu(s) filled by the plug-in at run time, read in {} ms", entry.ofx_id, started.elapsed().as_millis());
    filled > 0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bundle_of_finds_the_bundle_folder_of_a_bundled_binary() {
        // The platform directory can have any name, and the bundle name is matched case-insensitively.
        for (bin, bundle) in [
            ("C:/OFX/Plugins/Foo.ofx.bundle/Contents/Win64/Foo.ofx", "C:/OFX/Plugins/Foo.ofx.bundle"),
            ("/Library/OFX/Plugins/Foo.ofx.bundle/Contents/MacOS/Foo.ofx", "/Library/OFX/Plugins/Foo.ofx.bundle"),
            ("/usr/OFX/Plugins/Foo.ofx.bundle/Contents/Linux-x86-64/Foo.ofx", "/usr/OFX/Plugins/Foo.ofx.bundle"),
            ("/x/Foo.OFX.BUNDLE/contents/anything/Foo.ofx", "/x/Foo.OFX.BUNDLE"),
        ] {
            assert_eq!(bundle_of(Path::new(bin)), Some(PathBuf::from(bundle)), "{bin}");
        }
    }

    #[test]
    fn bundle_of_is_none_outside_a_bundle() {
        // A loose binary, a binary in a plain folder, and a binary whose parents are not the bundle layout.
        assert_eq!(bundle_of(Path::new("Foo.ofx")), None);
        assert_eq!(bundle_of(Path::new("/opt/plugins/Foo.ofx")), None);
        assert_eq!(bundle_of(Path::new("/opt/Foo/Contents/Win64/Foo.ofx")), None);
        assert_eq!(bundle_of(Path::new("/opt/Foo.ofx.bundle/Win64/Foo.ofx")), None);
        assert_eq!(bundle_of(Path::new("/opt/Foo.ofx.bundle/Contents/Foo.ofx")), None);
        assert_eq!(bundle_of(Path::new("/opt/Foo.ofx.bundle/Contents/Win64/Sub/Foo.ofx")), None);
        assert_eq!(bundle_of(Path::new("")), None);
    }

    #[test]
    fn effect_id_is_the_lower_cased_ofx_id() {
        assert_eq!(effect_id("org.effectcraft.test.Invert"), "org.effectcraft.test.invert");
        assert_eq!(effect_id("com.Boris-FX.Sapphire_Blur"), "com.boris-fx.sapphire_blur");
    }

    #[test]
    fn effect_id_replaces_invalid_characters() {
        assert_eq!(effect_id("a b/c:d"), "a_b_c_d");
        assert_eq!(effect_id("x\u{e9}y"), "x_y");
    }

    #[test]
    fn effect_id_prefixes_ec_namespace_and_names_empty_ids() {
        assert_eq!(effect_id("ec.blur"), "ofx.ec.blur");
        assert_eq!(effect_id("EC.Blur"), "ofx.ec.blur");
        assert_eq!(effect_id("ecx.blur"), "ecx.blur");
        assert_eq!(effect_id(""), "unnamed");
    }
}

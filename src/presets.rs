//! Presets plug-in vendors write for their own effects: Red Giant Universe `.rgx` (JSON), Boris FX
//! Continuum `.xml` and `.bsp`, Sapphire `.gp`. EffectCraft asks for them over the helper protocol
//! (`preset_targets`, `read_preset`): a preset becomes the effect it was saved from with the
//! preset's values, by parameter id; what has no matching parameter is reported, not guessed.

use effectcraft_effects::plugin::{PluginParam, PluginParamKind as K};
use effectcraft_keyframe::Value as V;
use std::sync::RwLock;

use serde_json::Value;

/// The effects a preset file holds, built, and the preset values no parameter took.
pub(crate) struct Found {
    pub effects: Vec<(String, Vec<(String, V)>)>,
    pub skipped: Vec<String>,
}

/// `Some` when `path` is a Universe `.rgx` or a Continuum `.xml` preset; `None` for any other file.
/// `pick` names one preset of a Continuum file that holds several (default: the first);
/// `size` is the layer size point values scale to.
pub(crate) fn read(bytes: &[u8], path: &str, pick: Option<&str>, size: [f64; 2]) -> Option<Result<Found, String>> {
    let ext = std::path::Path::new(path).extension()?.to_str()?.to_ascii_lowercase();
    let text = String::from_utf8_lossy(bytes);
    let text = text.trim_start_matches('\u{feff}');
    match ext.as_str() {
        "rgx" => Some(rgx(text, path, size)),
        "xml" if text.contains("<bfx") => Some(bcc(text, pick)),
        "bsp" => Some(bsp(text)),
        "gp" if text.starts_with("# ") && text.contains("genarts-preset") => Some(sapphire(text, size)),
        _ => None,
    }
}

/// The loaded effects a preset file is for, without building them: (effect id, preset name, which
/// preset of a file holding several). Empty for any other file and for presets whose effect is not
/// loaded (the plug-in preset list in Effects & Presets).
pub(crate) fn targets(bytes: &[u8], path: &str) -> Vec<(String, String, Option<String>)> {
    let p = std::path::Path::new(path);
    let Some(ext) = p.extension().and_then(|e| e.to_str()).map(str::to_ascii_lowercase) else { return vec![] };
    let text = String::from_utf8_lossy(bytes);
    let text = text.trim_start_matches('\u{feff}');
    let stem = p.file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or_default();
    let named = |n: Option<&str>| n.map(str::trim).filter(|n| !n.is_empty()).map_or_else(|| stem.clone(), str::to_string);
    let one = |id: Option<&str>, name: String| id.map(|id| vec![(id.to_string(), name, None)]).unwrap_or_default();
    match ext.as_str() {
        "rgx" => {
            let Ok(doc) = serde_json::from_str::<Value>(text) else { return vec![] };
            let ids = loaded();
            let blocks = doc["content"]["blocks"].as_array().map(Vec::as_slice).unwrap_or_default();
            let Some(m) = blocks.iter().find(|b| b["block_type_id"] == "param.stream").and_then(|b| b["values"]["matchname"].as_str()) else { return vec![] };
            // As in `rgx`: an old matchname finds its effect by Universe's preset folder name.
            let folder = || p.ancestors().filter_map(|a| a.file_name()?.to_str()).find(|f| f.starts_with("Universe_"));
            let id = rgx_effect(m, ids.iter().map(|(id, _)| id.as_str())).or_else(|| rgx_effect(folder()?, ids.iter().map(|(id, _)| id.as_str())));
            one(id, named(doc["naming"]["name"].as_str()))
        }
        "xml" if text.contains("<bfx") => bcc_presets(text)
            .unwrap_or_default()
            .into_iter()
            .filter_map(|(filter, name, _)| Some((bcc_effect(&filter)?, named(Some(&name)), Some(name))))
            .collect(),
        "bsp" => {
            let filter = text.split_once("<filtername>").and_then(|(_, r)| r.split_once("</filtername>")).map(|(f, _)| f.trim()).unwrap_or_default();
            one(bcc_effects(filter).first().map(String::as_str), stem.clone())
        }
        "gp" if text.starts_with("# ") && text.contains("genarts-preset") => {
            let head = text.split("# segment separator do not remove this line").next().unwrap_or_default();
            let Some(h) = head.find('{').and_then(|i| serde_json::from_str::<Value>(&head[i..]).ok()) else { return vec![] };
            let Some(name) = h["name"].as_str() else { return vec![] };
            let id = loaded().into_iter().find(|(id, n)| id.starts_with("com.genarts.sapphire") && n.eq_ignore_ascii_case(name)).map(|(id, _)| id);
            one(id.as_deref(), named(h["metadata"]["preset-name"].as_str()))
        }
        _ => vec![],
    }
}

/// Extensions of the preset files read here.
pub(crate) const EXTENSIONS: [&str; 4] = ["rgx", "xml", "bsp", "gp"];
/// Preset files larger than this are refused (the largest shipped ones are a few MB).
const MAX_FILE: u64 = 64 << 20;

/// Read preset file `path` → the effects it holds with their values ([`read`]).
pub(crate) fn read_file(path: &str, pick: Option<&str>, size: [f64; 2]) -> Result<Found, String> {
    let bytes = read_capped(std::path::Path::new(path), MAX_FILE).map_err(|e| format!("cannot read {path}: {e}"))?;
    read(&bytes, path, pick, size).unwrap_or_else(|| Err(format!("{path} is not a preset this helper reads")))
}

/// [`targets`] of each path, read on every core (thousands of small files, mostly waiting on the
/// disk).
pub(crate) fn targets_of(paths: &[String]) -> Vec<Vec<(String, String, Option<String>)>> {
    let next = std::sync::atomic::AtomicUsize::new(0);
    let out = std::sync::Mutex::new(vec![vec![]; paths.len()]);
    let workers = std::thread::available_parallelism().map_or(1, std::num::NonZero::get).min(paths.len());
    std::thread::scope(|s| {
        for _ in 0..workers {
            s.spawn(|| {
                loop {
                    let i = next.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    let Some(path) = paths.get(i) else { break };
                    let Ok(bytes) = head_of(std::path::Path::new(path)) else { continue };
                    let t = targets(&bytes, path);
                    out.lock().unwrap_or_else(std::sync::PoisonError::into_inner)[i] = t;
                }
            });
        }
    });
    out.into_inner().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// At most `max` bytes of `f`; a larger file is an error.
fn read_capped(f: &std::path::Path, max: u64) -> std::io::Result<Vec<u8>> {
    use std::io::Read;
    let mut out = vec![];
    std::fs::File::open(f)?.take(max + 1).read_to_end(&mut out)?;
    if out.len() as u64 > max {
        return Err(std::io::Error::other(format!("larger than {} MB", max >> 20)));
    }
    Ok(out)
}

/// What a preset file holds, as far as it names its effect: a Sapphire `.gp` is a short header and
/// then its pictures (up to megabytes), so only the header is read.
fn head_of(f: &std::path::Path) -> std::io::Result<Vec<u8>> {
    const GP_HEAD: u64 = 64 * 1024;
    const SEPARATOR: &[u8] = b"# segment separator";
    if f.extension().is_some_and(|e| e.eq_ignore_ascii_case("gp")) {
        use std::io::Read;
        let mut head = vec![];
        std::fs::File::open(f)?.take(GP_HEAD).read_to_end(&mut head)?;
        if head.windows(SEPARATOR.len()).any(|w| w == SEPARATOR) {
            return Ok(head);
        }
    }
    read_capped(f, MAX_FILE)
}

/// The helper's effects: (id, name, parameters), set before each request ([`set_effects`]).
static EFFECTS: RwLock<Vec<(String, String, Vec<PluginParam>)>> = RwLock::new(vec![]);

/// The effects presets are matched to (refreshed when their number changed).
pub(crate) fn set_effects(effects: &[&effectcraft_effects::plugin::PluginManifest]) {
    let mut e = EFFECTS.write().unwrap_or_else(std::sync::PoisonError::into_inner);
    if e.len() != effects.len() {
        *e = effects.iter().map(|m| (m.id.clone(), m.name.clone(), m.params.clone())).collect();
    }
}

/// The helper's effects: (id, name).
fn loaded() -> Vec<(String, String)> {
    EFFECTS.read().unwrap_or_else(std::sync::PoisonError::into_inner).iter().map(|(id, n, _)| (id.clone(), n.clone())).collect()
}

fn params_of(id: &str) -> Result<Vec<PluginParam>, String> {
    let e = EFFECTS.read().unwrap_or_else(std::sync::PoisonError::into_inner);
    e.iter().find(|(i, _, _)| i == id).map(|(_, _, p)| p.clone()).ok_or_else(|| format!("the effect `{id}` is not loaded"))
}

// ------------------------------------------------------------------ Red Giant Universe (.rgx)

const UNIVERSE: &str = "com.redgiantsoftware.";

fn rgx(text: &str, path: &str, size: [f64; 2]) -> Result<Found, String> {
    let doc: Value = serde_json::from_str(text).map_err(|e| format!("not a Universe preset: {e}"))?;
    let blocks = doc["content"]["blocks"].as_array().ok_or("not a Universe preset (no content blocks)")?;
    let ids = loaded();
    let mut found = Found { effects: vec![], skipped: vec![] };
    for b in blocks.iter().filter(|b| b["block_type_id"] == "param.stream") {
        let v = &b["values"];
        let m = v["matchname"].as_str().unwrap_or_default();
        // Some files keep an old name (TurNoise is Turbulence Noise); Universe's own preset folder is named after the effect.
        let folder = || std::path::Path::new(path).ancestors().filter_map(|a| a.file_name()?.to_str()).find(|f| f.starts_with("Universe_"));
        let hit = rgx_effect(m, ids.iter().map(|(id, _)| id.as_str())).or_else(|| rgx_effect(folder()?, ids.iter().map(|(id, _)| id.as_str())));
        let id = hit.ok_or_else(|| format!("no Universe effect `{m}` is loaded (OFX helper on?)"))?;
        let streams = v["param_streams"].as_array().map(Vec::as_slice).unwrap_or_default();
        let (vals, mut skipped) = rgx_values(streams, &params_of(id)?, size);
        found.effects.push((id.to_string(), vals));
        found.skipped.append(&mut skipped);
    }
    if found.effects.is_empty() {
        return Err("the preset holds no effect settings".into());
    }
    Ok(found)
}

/// The last `n` `_` words of `name`.
fn tail(name: &str, n: usize) -> String {
    let w: Vec<&str> = name.split('_').collect();
    w[w.len().saturating_sub(n)..].join("_")
}

/// The effect for an `.rgx` matchname: `Universe_Blur_Blur_Premium` is
/// `com.redgiantsoftware.universe_blur_blur_premium_ofx`. Universe renamed some categories
/// (`M_G` → `Motion_Graphics`), so the last words decide when the whole name finds none.
fn rgx_effect<'a>(matchname: &str, ids: impl Iterator<Item = &'a str>) -> Option<&'a str> {
    let m = matchname.to_ascii_lowercase();
    let stems: Vec<(&str, &str)> =
        ids.filter_map(|id| Some((id, id.strip_prefix(UNIVERSE)?.strip_suffix("_ofx")?))).filter(|(_, s)| s.starts_with("universe")).collect();
    if let Some((id, _)) = stems.iter().find(|(_, s)| *s == m) {
        return Some(id);
    }
    (1..=3).rev().find_map(|n| {
        let t = format!("_{}", tail(&m, n));
        let hits: Vec<&str> = stems.iter().filter(|(_, s)| s.ends_with(&t)).map(|(id, _)| *id).collect();
        (hits.len() == 1).then(|| hits[0])
    })
}

/// (parameter id, value) per preset setting, matched by name: the preset's own `idx` points at a
/// different setting in most presets (older ones count from 1; renamed or removed settings shift
/// the rest). Two settings of one name (two "Angle"s) pair up in order.
fn rgx_values(streams: &[Value], params: &[PluginParam], size: [f64; 2]) -> (Vec<(String, V)>, Vec<String>) {
    let mut taken = vec![false; params.len()];
    let (mut vals, mut skipped) = (vec![], vec![]);
    for s in streams {
        let name = s["name"].as_str().unwrap_or_default().trim();
        let hit = params.iter().enumerate().position(|(i, q)| !taken[i] && q.name.trim().eq_ignore_ascii_case(name));
        let v = hit.and_then(|i| {
            taken[i] = true;
            rgx_value(s, &params[i].kind, size)
        });
        match (hit, v) {
            (Some(i), Some(v)) => vals.push((params[i].id.clone(), v)),
            _ => skipped.push(name.to_string()),
        }
    }
    (vals, skipped)
}

fn rgx_value(s: &Value, kind: &K, size: [f64; 2]) -> Option<V> {
    let v = s.get("value")?;
    let nums = || v.as_array().map(|a| a.iter().filter_map(Value::as_f64).collect::<Vec<_>>());
    let num = || v.as_f64().or_else(|| v.as_bool().map(|b| f64::from(u8::from(b))));
    Some(match kind {
        K::Slider { .. } | K::Angle { .. } => V::Scalar(num()?),
        K::Checkbox { .. } => V::Bool(num()? != 0.0),
        K::Popup { options, .. } => {
            // The preset saves the menu index of its own version; the label finds it in this one.
            let i = v.as_u64()?;
            let label = s["choices"].as_array().and_then(|c| c.get(usize::try_from(i).ok()?)).and_then(Value::as_str);
            let at = label.and_then(|l| options.iter().position(|o| o.trim() == l.trim()));
            V::Enum(at.map_or(u32::try_from(i).ok()?, |n| n as u32))
        }
        // Universe saves points as fractions of the frame.
        K::Point { .. } => match nums()?.as_slice() {
            [x, y, ..] => V::Vec2([x * size[0], y * size[1]]),
            _ => return None,
        },
        K::Color { .. } => match nums()?.as_slice() {
            [r, g, b] => V::Color([*r, *g, *b, 1.0]),
            [r, g, b, a, ..] => V::Color([*r, *g, *b, *a]),
            _ => return None,
        },
        K::Text { .. } | K::Hidden { .. } => V::Str(v.as_str()?.to_string()),
        K::Point3 { .. } | K::Layer | K::Button => return None,
    })
}

// ------------------------------------------------------------------ Boris FX Continuum (.xml)

/// `BCC+ Grade`, `BCC Grade` and `bcc_grade` all read `grade`.
fn norm(s: &str) -> String {
    let s = s.trim().to_ascii_lowercase();
    let s = s.strip_prefix("bcc").map_or(s.as_str(), |r| r.strip_prefix('+').unwrap_or(r));
    s.chars().filter(char::is_ascii_alphanumeric).collect()
}

/// The loaded Continuum effect called `filter`.
fn bcc_effect(filter: &str) -> Option<String> {
    bcc_effects(filter).into_iter().next()
}

/// The loaded Continuum effects called `filter`, the exact name first. Effects Boris FX retired
/// keep their name in presets but are called "... OBSOLETE" / "... OBS" in the OFX bundle, and a
/// newer BCC+ effect may share the name ("BCC+ Blur Dissolve" and "BCC Blur Dissolve OBSOLETE").
fn bcc_effects(filter: &str) -> Vec<String> {
    // The compat helper also lists Sapphire's S_ChannelSwitcher: only Boris FX effects.
    let fx: Vec<_> = loaded().into_iter().filter(|(id, _)| id.starts_with("com.borisfx.")).collect();
    // Renamed in the OFX bundle.
    let want = match norm(filter).as_str() {
        "extrudedeps" => "extrudedepssvg".to_string(),
        n => n.to_string(),
    };
    let retired = |n: &str| {
        let n = norm(n);
        n.strip_suffix("obsolete").or_else(|| n.strip_suffix("obs")).map(str::to_string)
    };
    let exact = fx.iter().filter(|(_, n)| norm(n) == want);
    exact.chain(fx.iter().filter(|(_, n)| retired(n).as_deref() == Some(want.as_str()))).map(|(id, _)| id.clone()).collect()
}

/// One preset of a Continuum file: effect name, preset name, (id, type, text) per parameter.
type BccPreset = (String, String, Vec<(String, Option<String>, String)>);

fn bcc_presets(text: &str) -> Result<Vec<BccPreset>, String> {
    // Some files start with a DOCTYPE (Light Flicker.xml); roxmltree reads it without fetching anything.
    let opt = roxmltree::ParsingOptions { allow_dtd: true, ..Default::default() };
    let doc = roxmltree::Document::parse_with_options(text, opt).map_err(|e| format!("not a Continuum preset: {e}"))?;
    let child_text = |n: roxmltree::Node, path: &[&str]| {
        let mut n = Some(n);
        for p in path {
            n = n.and_then(|n| n.children().find(|c| c.has_tag_name(*p)));
        }
        n.and_then(|n| n.text()).unwrap_or_default().trim().to_string()
    };
    Ok(doc
        .descendants()
        .filter(|n| n.has_tag_name("preset"))
        .map(|pr| {
            let params: Vec<_> = pr
                .children()
                .filter(|c| c.has_tag_name("parameters"))
                .flat_map(|ps| ps.children().filter(|c| c.has_tag_name("parameter")))
                .map(|q| (q.attribute("id").unwrap_or_default().to_string(), q.attribute("type").map(str::to_string), q.text().unwrap_or_default().to_string()))
                .collect();
            // A preset with no parameters ("Default") is the effect at its defaults.
            (child_text(pr, &["metadata", "filter"]), child_text(pr, &["metadata", "name"]), params)
        })
        .collect())
}

fn bcc(text: &str, pick: Option<&str>) -> Result<Found, String> {
    let presets = bcc_presets(text)?;
    let (filter, name, params) = match pick {
        Some(want) => presets.into_iter().find(|p| p.1.eq_ignore_ascii_case(want)).ok_or_else(|| format!("no preset `{want}` in this file"))?,
        None => presets.into_iter().next().ok_or("the file holds no preset")?,
    };
    let id = bcc_effect(&filter).ok_or_else(|| format!("no Continuum effect `{filter}` is loaded for preset `{name}` (OFX helper on?)"))?;
    let (vals, skipped) = bcc_values(&params, &params_of(&id)?);
    Ok(Found { effects: vec![(id, vals)], skipped })
}

/// (parameter id, value) per preset parameter. The XML writes `blur.blurScale`, the OFX effect
/// `blur_blurScale` or, split per axis, `blur_blurScale_x` / `_y`. Untyped values (menu labels,
/// true / false, numbers, `$(IMAGES)/...` paths) take the type of the parameter they land on.
fn bcc_values(xml: &[(String, Option<String>, String)], params: &[PluginParam]) -> (Vec<(String, V)>, Vec<String>) {
    let by_id = |id: &str| params.iter().find(|p| p.id == id);
    let (mut vals, mut skipped) = (vec![], vec![]);
    for (k, t, text) in xml {
        if k.is_empty() || k.ends_with("-group") {
            continue;
        }
        let oid = k.replace('.', "_");
        let text = text.trim();
        let floats = || text.split(',').map(|x| x.trim().parse::<f64>().ok()).collect::<Option<Vec<f64>>>();
        let got: Option<Vec<(String, V)>> = match (t.as_deref(), by_id(&oid)) {
            (None | Some("data"), Some(q)) if matches!(q.kind, K::Text { .. } | K::Hidden { .. }) && !text.is_empty() => {
                Some(vec![(oid.clone(), V::Str(unpack_data(text)))])
            }
            (None, Some(q)) => untyped(&q.kind, text).map(|v| vec![(oid.clone(), v)]),
            // Some effects keep a number as a text setting (Film Stocks' per-channel grain).
            (Some("bool" | "float" | "int"), Some(q)) if matches!(q.kind, K::Text { .. } | K::Hidden { .. }) => {
                Some(vec![(oid.clone(), V::Str(text.to_string()))])
            }
            (Some("bool"), Some(_)) => Some(vec![(oid.clone(), V::Bool(text.eq_ignore_ascii_case("true")))]),
            (Some("float" | "int"), Some(q)) => text.parse::<f64>().ok().and_then(|f| number(&q.kind, f)).map(|v| vec![(oid.clone(), v)]),
            (Some("color"), Some(_)) => match hex(text).or_else(floats).as_deref() {
                Some([r, g, b]) => Some(vec![(oid.clone(), V::Color([*r, *g, *b, 1.0]))]),
                Some([r, g, b, a]) => Some(vec![(oid.clone(), V::Color([*r, *g, *b, *a]))]),
                _ => None,
            },
            (Some("point"), Some(_)) => match floats().as_deref() {
                Some([x, y, ..]) => Some(vec![(oid.clone(), V::Vec2([*x, *y]))]),
                _ => None,
            },
            // A point or colour the effect splits per axis.
            (Some("point" | "color"), None) => {
                floats().filter(|v| v.iter().zip("xyz".chars()).all(|(_, a)| by_id(&format!("{oid}_{a}")).is_some())).map(|mut v| {
                    // The XML keeps positions from the frame centre, y down; the effect's own (unbounded)
                    // position sliders run 0..1 from the bottom left. Sizes and anchors stay as written.
                    let unbounded =
                        |a: char| matches!(by_id(&format!("{oid}_{a}")).map(|q| &q.kind), Some(K::Slider { min, max, .. }) if *min <= -1e8 && *max >= 1e8);
                    if t.as_deref() == Some("point") && v.len() == 2 && unbounded('x') && unbounded('y') {
                        v = vec![v[0] + 0.5, 0.5 - v[1]];
                    }
                    v.iter().zip("xyz".chars()).map(|(x, a)| (format!("{oid}_{a}"), V::Scalar(*x))).collect()
                })
            }
            // `data` blobs no text setting takes.
            _ => None,
        };
        match got {
            Some(mut g) if !g.is_empty() => vals.append(&mut g),
            _ => skipped.push(k.clone()),
        }
    }
    (vals, skipped)
}

/// Continuum presets keep data settings (Lens Flare's `flare`) packed as Qt's qCompress does: base64
/// of a 4-byte big-endian length and zlib data. Its OFX effects take them unpacked (base64 of the raw
/// `FLR1…` bytes) and draw nothing from packed text. Any other text passes through unchanged.
fn unpack_data(text: &str) -> String {
    use base64::Engine;
    let b64 = base64::engine::general_purpose::STANDARD;
    let raw = b64.decode(text.trim()).ok().and_then(|b| {
        let (len, z) = b.split_first_chunk::<4>()?;
        let raw = miniz_oxide::inflate::decompress_to_vec_zlib(z).ok()?;
        (raw.len() == u32::from_be_bytes(*len) as usize).then_some(raw)
    });
    raw.map_or_else(|| text.to_string(), |r| b64.encode(r))
}

// ------------------------------------------------------------------ Boris FX Continuum (.bsp)

/// A Continuum native preset (`<preset version="6">`, saved by its After Effects, Avid or OFX
/// versions). Its settings carry After Effects' parameter types and numeric ids; the OFX effect
/// calls a setting `ParamID_<id>` (a point: `_x` and `_y`).
fn bsp(text: &str) -> Result<Found, String> {
    // Some files have a bare `&` in a name ("Channel for B&W"); Continuum's own reader accepts it.
    let text = escape_bare_amps(text);
    let opt = roxmltree::ParsingOptions { allow_dtd: true, ..Default::default() };
    let doc = roxmltree::Document::parse_with_options(&text, opt).map_err(|e| format!("not a Continuum preset: {e}"))?;
    let filter = doc.descendants().find(|n| n.has_tag_name("filtername")).and_then(|n| n.text()).unwrap_or_default().trim().to_string();
    let field = |n: roxmltree::Node, tag: &str| n.descendants().find(|c| c.has_tag_name(tag)).and_then(|c| c.text()).unwrap_or_default().trim().to_string();
    let pids: Vec<String> = doc.descendants().filter(|n| n.has_tag_name("param")).map(|q| format!("ParamID_{}", field(q, "ID"))).collect();
    // Of the effects with this name, the one that has the preset's settings.
    let fits = |id: &String| params_of(id).map_or(0, |ps| pids.iter().filter(|p| ps.iter().any(|q| q.id == **p || q.id == format!("{p}_x"))).count());
    let id = bcc_effects(&filter).into_iter().max_by_key(fits).ok_or_else(|| format!("no Continuum effect `{filter}` is loaded (OFX helper on?)"))?;
    let params = params_of(&id)?;
    let (mut vals, mut skipped) = (vec![], vec![]);
    for q in doc.descendants().filter(|n| n.has_tag_name("param")) {
        let pid = field(q, "ID");
        let got = bsp_value(&pid, &field(q, "type"), |tag| field(q, tag), &params);
        match got {
            Some(mut g) if !g.is_empty() => vals.append(&mut g),
            // Names repeat inside one effect ("Shape" twice): the id tells them apart.
            _ => skipped.push(format!("{} #{pid}", field(q, "name"))),
        }
    }
    // Textures are named by file in the header; the setting with that id is a menu of the installed ones.
    for t in doc.descendants().filter(|n| n.has_tag_name("texture")) {
        let file = field(t, "file");
        if file.is_empty() {
            continue;
        }
        match bsp_texture(&field(t, "ID"), &file, &params) {
            Some((pid, v)) => {
                vals.retain(|(k, _)| *k != pid);
                vals.push((pid, v));
            }
            None => skipped.push(format!("texture {file}")),
        }
    }
    Ok(Found { effects: vec![(id, vals)], skipped })
}

/// The menu entry of texture `file` (a `.bsp` header texture) in the effect's setting `ParamID_<pid>`.
fn bsp_texture(pid: &str, file: &str, params: &[PluginParam]) -> Option<(String, V)> {
    let oid = format!("ParamID_{pid}");
    let K::Popup { options, .. } = &params.iter().find(|p| p.id == oid)?.kind else { return None };
    // Reflection maps are listed without their extension ("Lost at Sea" for "Lost at Sea.dds").
    let stem = std::path::Path::new(file).file_stem().and_then(|s| s.to_str()).unwrap_or(file);
    let i = options.iter().position(|o| o.eq_ignore_ascii_case(file)).or_else(|| options.iter().position(|o| o.eq_ignore_ascii_case(stem)))?;
    Some((oid, V::Enum(u32::try_from(i).ok()?)))
}

/// `&` not starting an entity (`&amp;`, `&#38;`) written as `&amp;`.
fn escape_bare_amps(text: &str) -> std::borrow::Cow<'_, str> {
    let entity =
        |rest: &str| rest.split_once(';').is_some_and(|(e, _)| matches!(e, "amp" | "lt" | "gt" | "quot" | "apos") || (e.len() > 1 && e.starts_with('#')));
    if !text.split('&').skip(1).any(|rest| !entity(rest)) {
        return text.into();
    }
    let mut parts = text.split('&');
    let mut out = parts.next().unwrap_or_default().to_string();
    for rest in parts {
        out.push_str(if entity(rest) { "&" } else { "&amp;" });
        out.push_str(rest);
    }
    out.into()
}

/// (parameter id, value) for one `.bsp` setting: its id, After Effects type number, and a reader of
/// its fields (`val`, `x`, `r`, `data`, ...).
fn bsp_value(pid: &str, ty: &str, field: impl Fn(&str) -> String, params: &[PluginParam]) -> Option<Vec<(String, V)>> {
    let oid = format!("ParamID_{pid}");
    let kind = |id: &str| params.iter().find(|p| p.id == id).map(|p| &p.kind);
    let num = |tag: &str| field(tag).parse::<f64>().ok();
    let text_kind = |k: &K| matches!(k, K::Text { .. } | K::Hidden { .. });
    let one = |v: V| Some(vec![(oid.clone(), v)]);
    match ty {
        // Slider, angle, checkbox: a number (as text where the OFX effect keeps it as text).
        "2" | "3" | "4" => match kind(&oid)? {
            k if text_kind(k) => one(V::Str(field("val"))),
            k => one(number(k, num("val")?)?),
        },
        // Popup: After Effects counts from 1.
        "7" => match kind(&oid)? {
            K::Popup { options, .. } => {
                let i = num("val")? - 1.0;
                (i >= 0.0 && (i as usize) < options.len()).then(|| vec![(oid.clone(), V::Enum(i as u32))])
            }
            k if text_kind(k) => one(V::Str(field("val"))),
            _ => None,
        },
        // Colour, 0-255.
        "5" => match kind(&oid)? {
            K::Color { .. } => one(V::Color([num("r")? / 255.0, num("g")? / 255.0, num("b")? / 255.0, 1.0])),
            _ => None,
        },
        // Point as fractions of the layer, y down; the OFX effect splits it, y up.
        "6" => {
            let (x, y) = (num("x")?, num("y")?);
            let (ix, iy) = (format!("{oid}_x"), format!("{oid}_y"));
            (kind(&ix).is_some() && kind(&iy).is_some()).then(|| vec![(ix, V::Scalar(x)), (iy, V::Scalar(1.0 - y))])
        }
        // Custom data (Particle Illusion's emitters): base64 text the effect keeps in a text setting.
        "9" | "11" => {
            let data = field("data");
            (!data.is_empty() && kind(&oid).is_some_and(text_kind)).then(|| vec![(oid.clone(), V::Str(data))])
        }
        // Layers (0) are not portable between projects; anything else is unknown.
        _ => None,
    }
}

// ------------------------------------------------------------------ Boris FX Sapphire (.gp)

/// A Sapphire preset: a `# n genarts-preset` header, then JSON segments: metadata naming the effect
/// (`S_Glow`), then its settings by lower-case name (`brightness`, `width`), each a list of channel values.
fn sapphire(text: &str, size: [f64; 2]) -> Result<Found, String> {
    let segs: Vec<Value> = text
        .split("# segment separator do not remove this line")
        .map(|s| s.find('{').map_or(Ok(Value::Null), |i| serde_json::from_str(&s[i..])))
        .collect::<Result<_, _>>()
        .map_err(|e| format!("not a Sapphire preset: {e}"))?;
    let name = segs.first().and_then(|h| h["name"].as_str()).ok_or("not a Sapphire preset (no effect name)")?;
    let body = segs.get(1).ok_or("the preset holds no effect settings")?;
    let id = loaded()
        .into_iter()
        .find(|(id, n)| id.starts_with("com.genarts.sapphire") && n.eq_ignore_ascii_case(name))
        .map(|(id, _)| id)
        .ok_or_else(|| format!("no Sapphire effect `{name}` is loaded (OFX helper on?)"))?;
    let params = params_of(&id)?;
    let (mut vals, mut skipped) = (vec![], vec![]);
    let empty = serde_json::Map::new();
    for (k, s) in body["params"].as_object().unwrap_or(&empty) {
        let ch: Vec<f64> = s["channels"].as_array().map(|a| a.iter().filter_map(|c| c["value"].as_f64()).collect()).unwrap_or_default();
        match sapphire_value(k, &ch, &params, size) {
            Some(mut v) => vals.append(&mut v),
            None => skipped.push(k.clone()),
        }
    }
    // `mode` names an entry of the effect's style menu ("Van Gogh" in AutoPaint's Style).
    if let Some(mode) = body["mode"].as_str() {
        let hit = params.iter().find_map(|p| match &p.kind {
            K::Popup { options, .. } => options.iter().position(|o| o.eq_ignore_ascii_case(mode)).map(|i| (p.id.clone(), V::Enum(i as u32))),
            _ => None,
        });
        if let Some(v) = hit {
            vals.push(v);
        }
    }
    Ok(Found { effects: vec![(id, vals)], skipped })
}

/// (parameter id, value) for Sapphire setting `k` with channel values `ch`. The OFX id is the name
/// capitalised (`brightness` → `Brightness`), sometimes with a prefix (`width` → `Glow_Width`); a
/// point is split into `_x`/`_y`, from the centre (x -1..1, y ±height/width, up) to 0..1 of the layer.
fn sapphire_value(k: &str, ch: &[f64], params: &[PluginParam], size: [f64; 2]) -> Option<Vec<(String, V)>> {
    let find = |name: &str| {
        let suffix = format!("_{name}");
        params.iter().find(|p| p.id.eq_ignore_ascii_case(name)).or_else(|| {
            let hits: Vec<&PluginParam> = params.iter().filter(|p| p.id.to_ascii_lowercase().ends_with(&suffix)).collect();
            (hits.len() == 1).then(|| hits[0])
        })
    };
    match ch {
        [v] => {
            let p = find(k)?;
            Some(vec![(p.id.clone(), number(&p.kind, *v)?)])
        }
        [x, y] => {
            let (px, py) = (find(&format!("{k}_x"))?, find(&format!("{k}_y"))?);
            let aspect = if size[1] > 0.0 { size[0] / size[1] } else { 1.0 };
            Some(vec![(px.id.clone(), V::Scalar(0.5 + x / 2.0)), (py.id.clone(), V::Scalar(0.5 + y * aspect / 2.0))])
        }
        [r, g, b] | [r, g, b, _] => {
            let p = find(k).filter(|p| matches!(p.kind, K::Color { .. }))?;
            Some(vec![(p.id.clone(), V::Color([*r, *g, *b, ch.get(3).copied().unwrap_or(1.0)]))])
        }
        _ => None,
    }
}

/// `#ffcb79` (older presets) as 0..1 RGB.
fn hex(text: &str) -> Option<Vec<f64>> {
    let h = text.strip_prefix('#').filter(|h| h.len() == 6)?;
    (0..3).map(|i| Some(f64::from(u8::from_str_radix(h.get(i * 2..i * 2 + 2)?, 16).ok()?) / 255.0)).collect()
}

fn number(kind: &K, f: f64) -> Option<V> {
    match kind {
        K::Slider { .. } | K::Angle { .. } => Some(V::Scalar(f)),
        K::Checkbox { .. } => Some(V::Bool(f != 0.0)),
        K::Popup { .. } if f >= 0.0 => Some(V::Enum(f as u32)),
        _ => None,
    }
}

fn untyped(kind: &K, text: &str) -> Option<V> {
    match kind {
        K::Popup { options, .. } => options.iter().position(|o| o.trim() == text).map(|i| V::Enum(i as u32)),
        K::Checkbox { .. } if text.eq_ignore_ascii_case("true") || text.eq_ignore_ascii_case("false") => Some(V::Bool(text.eq_ignore_ascii_case("true"))),
        K::Slider { .. } | K::Angle { .. } => text.parse().ok().map(V::Scalar),
        // `$(IMAGES)/Gobos/...`: Continuum expands its own folder names.
        K::Text { .. } | K::Hidden { .. } if !text.is_empty() => Some(V::Str(text.to_string())),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn p(id: &str, name: &str, kind: K) -> PluginParam {
        PluginParam { id: id.into(), name: name.into(), group: String::new(), kind }
    }
    fn slider() -> K {
        K::Slider { default: 0.0, min: 0.0, max: 100.0, slider_min: None, slider_max: None, decimals: 2, integer: false }
    }
    fn popup(o: &[&str]) -> K {
        K::Popup { options: o.iter().map(|s| s.to_string()).collect(), default: 0 }
    }

    #[test]
    fn universe_names_find_their_effect() {
        let ids = ["com.redgiantsoftware.universe_blur_blur_premium_ofx", "com.redgiantsoftware.universe_motion_graphics_line_ofx", "com.borisfx.bcc.blur"];
        assert_eq!(rgx_effect("Universe_Blur_Blur_Premium", ids.into_iter()), Some(ids[0]));
        // Renamed category: the last word decides.
        assert_eq!(rgx_effect("Universe_M_G_Line", ids.into_iter()), Some(ids[1]));
        assert_eq!(rgx_effect("Universe_Nothing_Here", ids.into_iter()), None);
    }

    #[test]
    fn universe_values_match_by_name_in_order() {
        let params = [
            p("a1", "Angle", slider()),
            p("a2", "Angle", slider()),
            p("m", "Mode", popup(&["Soft", "Hard", "Wild"])),
            p("c", "Center", K::Point { default: [0.5, 0.5] }),
            p("t", "Tint", K::Color { default: [1.0; 4] }),
            p("on", "Enable", K::Checkbox { default: false }),
        ];
        let streams = json!([
            {"name": "Angle", "type": "angle", "value": 10.0},
            {"name": "Angle", "type": "angle", "value": 20.0},
            // The preset's menu order differs: the label decides.
            {"name": "Mode", "type": "choice", "value": 0, "choices": ["Wild", "Soft"]},
            {"name": "Center", "type": "point2d", "value": [0.25, 0.5]},
            {"name": "Tint", "type": "color", "value": [1.0, 0.5, 0.0]},
            {"name": "Enable", "type": "bool", "value": true},
            {"name": "Gone", "type": "float", "value": 1.0}
        ]);
        let (vals, skipped) = rgx_values(streams.as_array().unwrap(), &params, [200.0, 100.0]);
        assert_eq!(
            vals,
            vec![
                ("a1".into(), V::Scalar(10.0)),
                ("a2".into(), V::Scalar(20.0)),
                ("m".into(), V::Enum(2)),
                ("c".into(), V::Vec2([50.0, 50.0])),
                ("t".into(), V::Color([1.0, 0.5, 0.0, 1.0])),
                ("on".into(), V::Bool(true)),
            ]
        );
        assert_eq!(skipped, vec!["Gone".to_string()]);
    }

    #[test]
    fn continuum_packed_data_reaches_text_settings_unpacked() {
        use base64::Engine;
        let b64 = base64::engine::general_purpose::STANDARD;
        let raw = b"FLR1 flare_hotSpot".to_vec();
        let mut packed = (raw.len() as u32).to_be_bytes().to_vec();
        packed.extend(miniz_oxide::deflate::compress_to_vec_zlib(&raw, 6));
        let (packed, plain) = (b64.encode(&packed), b64.encode(&raw));
        assert_eq!(unpack_data(&packed), plain);
        assert_eq!(unpack_data(&plain), plain, "unpacked data passes through");
        assert_eq!(unpack_data("$(IMAGES)/x.png"), "$(IMAGES)/x.png");
        let params = [p("flare", "Flare", K::Hidden { default: String::new() })];
        for t in [None, Some("data".to_string())] {
            let xml = [("flare".to_string(), t, packed.clone())];
            assert_eq!(bcc_values(&xml, &params).0, vec![("flare".into(), V::Str(plain.clone()))]);
        }
    }

    #[test]
    fn continuum_xml_positions_move_from_the_centre_to_the_bottom_left() {
        let pos = || K::Slider { default: 0.5, min: -1e9, max: 1e9, slider_min: None, slider_max: None, decimals: 2, integer: false };
        let params = [p("center_x", "X", pos()), p("center_y", "Y", pos()), p("pin_x", "X", pos()), p("pin_y", "Y", pos())];
        let xml = [("center".into(), Some("point".into()), "0,0".into()), ("pin".into(), Some("point".into()), "-0.5,-0.5".into())];
        assert_eq!(
            bcc_values(&xml, &params).0,
            vec![("center_x".into(), V::Scalar(0.5)), ("center_y".into(), V::Scalar(0.5)), ("pin_x".into(), V::Scalar(0.0)), ("pin_y".into(), V::Scalar(1.0)),],
            "the frame centre, then the upper left (DVE's corner pin default)"
        );
    }

    #[test]
    fn continuum_presets_read_typed_untyped_and_split_values() {
        let xml = r#"<?xml version="1.0"?><!DOCTYPE bfx><bfx><presets>
            <preset><metadata><filter>BCC+ Grade</filter><name>Warm</name></metadata><parameters>
              <parameter id="gain" type="float">1.5</parameter>
              <parameter id="look.mode">Hard</parameter>
              <parameter id="flip">true</parameter>
              <parameter id="tint" type="color">1,0.5,0</parameter>
              <parameter id="fill" type="color">#ff0033</parameter>
              <parameter id="size" type="float">1.5</parameter>
              <parameter id="blur.center" type="point">10,20</parameter>
              <parameter id="look-group"></parameter>
              <parameter id="shape" type="data">AAAA</parameter>
            </parameters></preset>
            <preset><metadata><filter>BCC Blur</filter><name>Soft</name></metadata><parameters>
              <parameter id="x" type="float">2</parameter></parameters></preset>
        </presets></bfx>"#;
        let presets = bcc_presets(xml).unwrap();
        assert_eq!(presets.len(), 2);
        assert_eq!((presets[0].0.as_str(), presets[0].1.as_str()), ("BCC+ Grade", "Warm"));
        assert_eq!(norm(&presets[0].0), norm("BCC Grade"));
        let params = [
            p("gain", "Gain", slider()),
            p("look_mode", "Mode", popup(&["Soft", "Hard"])),
            p("flip", "Flip", K::Checkbox { default: false }),
            p("tint", "Tint", K::Color { default: [1.0; 4] }),
            p("fill", "Fill", K::Color { default: [1.0; 4] }),
            p("size", "Size", K::Hidden { default: String::new() }),
            p("blur_center_x", "X", slider()),
            p("blur_center_y", "Y", slider()),
        ];
        let (vals, skipped) = bcc_values(&presets[0].2, &params);
        assert_eq!(
            vals,
            vec![
                ("gain".into(), V::Scalar(1.5)),
                ("look_mode".into(), V::Enum(1)),
                ("flip".into(), V::Bool(true)),
                ("tint".into(), V::Color([1.0, 0.5, 0.0, 1.0])),
                ("fill".into(), V::Color([1.0, 0.0, 0.2, 1.0])),
                ("size".into(), V::Str("1.5".into())),
                ("blur_center_x".into(), V::Scalar(10.0)),
                ("blur_center_y".into(), V::Scalar(20.0)),
            ]
        );
        assert_eq!(skipped, vec!["shape".to_string()]);
    }

    #[test]
    fn bsp_settings_convert_from_after_effects_types() {
        let params = [
            p("ParamID_10", "Amount", slider()),
            p("ParamID_11", "Mode", popup(&["A", "B", "C"])),
            p("ParamID_12", "Tint", K::Color { default: [1.0; 4] }),
            p("ParamID_13_x", "Center X", slider()),
            p("ParamID_13_y", "Center Y", slider()),
            p("ParamID_14", "Data", K::Hidden { default: String::new() }),
            p("ParamID_15", "On", K::Checkbox { default: false }),
        ];
        let f = |m: &'static [(&'static str, &'static str)]| move |t: &str| m.iter().find(|(k, _)| *k == t).map(|(_, v)| v.to_string()).unwrap_or_default();
        assert_eq!(bsp_value("10", "2", f(&[("val", "25")]), &params), Some(vec![("ParamID_10".into(), V::Scalar(25.0))]));
        assert_eq!(bsp_value("11", "7", f(&[("val", "3")]), &params), Some(vec![("ParamID_11".into(), V::Enum(2))]), "menus count from 1");
        assert_eq!(bsp_value("11", "7", f(&[("val", "9")]), &params), None, "no such item");
        assert_eq!(
            bsp_value("12", "5", f(&[("r", "255"), ("g", "0"), ("b", "51")]), &params),
            Some(vec![("ParamID_12".into(), V::Color([1.0, 0.0, 0.2, 1.0]))])
        );
        assert_eq!(
            bsp_value("13", "6", f(&[("x", "0.25"), ("y", "0.75")]), &params),
            Some(vec![("ParamID_13_x".into(), V::Scalar(0.25)), ("ParamID_13_y".into(), V::Scalar(0.25))]),
            "y flips"
        );
        assert_eq!(bsp_value("14", "11", f(&[("data", "AAAB")]), &params), Some(vec![("ParamID_14".into(), V::Str("AAAB".into()))]));
        assert_eq!(bsp_value("15", "4", f(&[("val", "1")]), &params), Some(vec![("ParamID_15".into(), V::Bool(true))]));
        assert_eq!(bsp_value("99", "2", f(&[("val", "1")]), &params), None, "not in the effect");
        assert_eq!(bsp_value("10", "0", f(&[("val", "1")]), &params), None, "layers are skipped");
    }

    #[test]
    fn bsp_textures_pick_their_file_in_the_menu() {
        let params = [p("ParamID_67657", "Front Texture File", popup(&["None", "metallic-Chrome.jpg", "metallic-Born to Shine.jpg"]))];
        assert_eq!(bsp_texture("67657", "Metallic-Born to Shine.jpg", &params), Some(("ParamID_67657".into(), V::Enum(2))));
        assert_eq!(bsp_texture("67657", "not-installed.jpg", &params), None);
        let refl = [p("ParamID_67640", "Reflection", popup(&["None", "Lost at Sea", "Sunset"]))];
        assert_eq!(bsp_texture("67640", "Lost at Sea.dds", &refl), Some(("ParamID_67640".into(), V::Enum(1))));
        assert_eq!(bsp_texture("67640", "Images", &refl), None);
        assert_eq!(bsp_texture("1", "metallic-Chrome.jpg", &params), None);
    }

    #[test]
    fn sapphire_settings_find_their_ofx_ids() {
        let params = [
            p("Brightness", "Brightness", slider()),
            p("Glow_Width", "Glow Width", slider()),
            p("Center_x", "Center X", slider()),
            p("Center_y", "Center Y", slider()),
            p("Color", "Color", K::Color { default: [1.0; 4] }),
            p("Combine", "Combine", popup(&["Mult", "Add", "Screen"])),
            p("Subpixel", "Subpixel", K::Checkbox { default: false }),
        ];
        let one = |k: &str, ch: &[f64]| sapphire_value(k, ch, &params, [1920.0, 1080.0]);
        assert_eq!(one("brightness", &[2.0]), Some(vec![("Brightness".into(), V::Scalar(2.0))]));
        assert_eq!(one("width", &[0.8]), Some(vec![("Glow_Width".into(), V::Scalar(0.8))]));
        assert_eq!(one("combine", &[2.0]), Some(vec![("Combine".into(), V::Enum(2))]));
        assert_eq!(one("subpixel", &[1.0]), Some(vec![("Subpixel".into(), V::Bool(true))]));
        assert_eq!(one("color", &[0.5, 0.25, 1.0]), Some(vec![("Color".into(), V::Color([0.5, 0.25, 1.0, 1.0]))]));
        // The top edge of a 16:9 frame is y = 0.5625 from the centre.
        assert_eq!(one("center", &[1.0, 0.5625]), Some(vec![("Center_x".into(), V::Scalar(1.0)), ("Center_y".into(), V::Scalar(1.0))]));
        assert_eq!(one("missing", &[1.0]), None);
        assert!(read(b"# 1 genarts-preset\n{\"name\":\"S_X\"}", "a.gp", None, [1.0, 1.0]).is_some_and(|r| r.is_err()));
        assert!(read(b"GP data", "a.gp", None, [1.0, 1.0]).is_none());
    }

    #[test]
    fn bare_ampersands_are_escaped() {
        assert_eq!(escape_bare_amps("<n>B&W &amp; &#38; x&y;z</n>"), "<n>B&amp;W &amp; &#38; x&amp;y;z</n>");
        assert_eq!(escape_bare_amps("<n>Ok &amp;</n>"), "<n>Ok &amp;</n>");
    }

    #[test]
    fn broken_and_hostile_files_are_errors_not_crashes() {
        let deep_json = format!("{}{}", "[".repeat(100_000), "]".repeat(100_000));
        let deep_xml = format!("<bfx>{}{}</bfx>", "<a>".repeat(100_000), "</a>".repeat(100_000));
        let huge = r#"{"content":{"blocks":[{"block_type_id":"param.stream","values":{"matchname":"Universe_X","param_streams":[{"value":1e999}]}}]}}"#;
        let gp =
            "# 2 genarts-preset\n{\"name\":\"S_Glow\"}\n# segment separator do not remove this line\n{\"params\":{\"a\":{\"channels\":[{\"value\":\"x\"}]}}}";
        let inputs: [&[u8]; 9] = [
            b"",
            b"\0\xff\xfe",
            b"{",
            b"<bfx",
            deep_json.as_bytes(),
            deep_xml.as_bytes(),
            huge.as_bytes(),
            gp.as_bytes(),
            b"<bfx><preset><parameters><parameter id='x' type='float'>nan</parameter></parameters></preset></bfx>",
        ];
        set_effects(&[]);
        for ext in EXTENSIONS {
            for (n, bytes) in inputs.iter().enumerate() {
                let path = format!("x/{n}.{ext}");
                // Whatever the file holds: an answer, never a panic.
                let _ = read(bytes, &path, None, [100.0; 2]);
                let _ = read(bytes, &path, Some("nope"), [100.0; 2]);
                let _ = targets(bytes, &path);
            }
        }
    }

    #[test]
    fn oversized_files_are_refused() {
        let dir = std::env::temp_dir().join(format!("ofx-presets-big-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join("big.rgx");
        std::fs::write(&f, vec![b' '; 2048]).unwrap();
        assert!(read_capped(&f, 1024).is_err());
        assert_eq!(read_capped(&f, 4096).map(|b| b.len()).unwrap_or(0), 2048);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn of_a_sapphire_preset_only_the_header_is_read() {
        let dir = std::env::temp_dir().join(format!("ofx-gp-head-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (with, without) = (dir.join("a.gp"), dir.join("b.gp"));
        let head = "# 2 genarts-preset\n{}\n# segment separator do not remove this line\n";
        std::fs::write(&with, [head.as_bytes(), &vec![7u8; 200_000]].concat()).unwrap();
        std::fs::write(&without, vec![b'x'; 100_000]).unwrap();
        let a = head_of(&with).unwrap_or_default();
        assert!(a.len() <= 64 * 1024 && a.starts_with(head.as_bytes()), "{}", a.len());
        // No header end in reach: the whole file.
        assert_eq!(head_of(&without).map(|b| b.len()).unwrap_or(0), 100_000);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn other_files_are_not_plugin_presets() {
        assert!(read(b"{}", "a.ecpreset", None, [1.0, 1.0]).is_none());
        assert!(read(b"<svg/>", "a.xml", None, [1.0, 1.0]).is_none());
        assert!(read(b"not json", "a.rgx", None, [1.0, 1.0]).is_some_and(|r| r.is_err()));
    }
}

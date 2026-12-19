//! [`OfxEffect`]: one OFX plug-in exposed as an EffectCraft [`EffectPlugin`].
//!
//! Plug-in instances are pooled per applied effect instance ([`PluginHost::instance_key`]), so a
//! plug-in that caches state between frames (temporal ones such as motion blur) never sees two
//! layers mixed up; concurrent renders of one key take different instances. Per render the effect:
//!
//! 1. decodes the flattened EffectCraft parameters into OFX values and applies them to the
//!    instance (sending `InstanceChanged` for the ones that changed),
//! 2. converts the frame to the OFX source image (the buffer minus the padding the host added
//!    for this effect, so the plug-in sees the layer's real region of definition),
//! 3. asks the plug-in for its region of definition and `IsIdentity`,
//! 4. runs `BeginSequenceRender` / `Render` / `EndSequenceRender` into a transparent output
//!    image covering the whole padded buffer, and
//! 5. converts the output back into the frame.
//!
//! [`padding`](EffectPlugin::padding) runs the same `GetRegionOfDefinition` against a layer of
//! the real size (a nominal one when it is not known) and reports how far the plug-in grows it,
//! so glows and borders are not clipped.

use std::collections::HashMap;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use effectcraft_effects::plugin::{EffectPlugin, ParamChange, PluginFrame, PluginHost, PluginImage, PluginManifest, PluginParams};

use crate::clips::{ClipImage, Comps, Depth};
use crate::ffi::*;
use crate::instance::*;
use crate::params::Bindings;

/// The most idle instances kept per instance key.
const MAX_IDLE: usize = 8;
/// The most instance keys that keep idle instances (the least recently used are dropped).
const MAX_KEYS: usize = 64;
/// The largest buffer edge, in pixels, that padding is measured on (larger layers use the
/// nominal size).
const MAX_MEASURE_EDGE: f64 = 65536.0;
/// The most padding a plug-in may request per side; larger regions are treated as unbounded.
const MAX_PAD: i32 = 4096;

/// Idle plug-in instances, grouped by the applied effect instance that last used them.
#[derive(Default)]
struct Pool {
    /// Counts check-ins, for least-recently-used eviction.
    tick: u64,
    /// Instance key -> (tick of the last check-in, idle instances).
    idle: HashMap<u64, (u64, Vec<Instance>)>,
}

/// Return an instance to `pool` (idle for `key`), evicting the least recently used ones.
fn checkin(pool: &Mutex<Pool>, key: u64, inst: Instance) {
    let mut evicted: Vec<Instance> = Vec::new();
    {
        let mut guard = pool.lock().unwrap_or_else(PoisonError::into_inner);
        let pool = &mut *guard;
        pool.tick = pool.tick.wrapping_add(1);
        let tick = pool.tick;
        let slot = pool.idle.entry(key).or_insert_with(|| (tick, Vec::new()));
        slot.0 = tick;
        if slot.1.len() < MAX_IDLE {
            slot.1.push(inst);
        } else {
            evicted.push(inst);
        }
        while pool.idle.len() > MAX_KEYS {
            let oldest = pool.idle.iter().filter(|(k, _)| **k != key).min_by_key(|(_, (t, _))| *t).map(|(k, _)| *k);
            let Some(oldest) = oldest else { break };
            if let Some((_, list)) = pool.idle.remove(&oldest) {
                evicted.extend(list);
            }
        }
    }
    drop(evicted);
}

/// The geometry padding is measured on: a layer of `layer_size` at the origin with an unpadded
/// buffer, or the nominal layer when the size is unknown (or absurd).
fn measure_geometry(scale: f64, layer_size: [f64; 2]) -> Geometry {
    let [lw, lh] = layer_size;
    let (bw, bh) = (lw * scale, lh * scale);
    if lw.is_finite() && lh.is_finite() && bw >= 1.0 && bh >= 1.0 && bw <= MAX_MEASURE_EDGE && bh <= MAX_MEASURE_EDGE {
        Geometry { scale, layer: layer_size, origin: [0.0; 2], w: bw.round() as i32, h: bh.round() as i32, pad: 0 }
    } else {
        Geometry::nominal(scale)
    }
}

/// An OFX plug-in as an EffectCraft effect.
pub struct OfxEffect {
    pub(crate) manifest: PluginManifest,
    pub(crate) entry: Arc<PluginEntry>,
    pub(crate) cfg: Arc<EffectCfg>,
    /// The described effect; instances copy its parameters and clips.
    pub(crate) desc: Box<EffectObj>,
    pub(crate) bindings: Arc<Bindings>,
    pub(crate) source: String,
    pool: Arc<Mutex<Pool>>,
    /// Instance key -> (hash of the measured inputs, padding).
    pad_cache: Mutex<HashMap<u64, (u64, i32)>>,
    /// The frame rate of the last render (padding queries have no host).
    fps_bits: AtomicU64,
    /// Instance key -> the layer span (seconds) of its last render, for a button's window.
    spans: Mutex<HashMap<u64, (f64, f64)>>,
    /// GPU APIs whose render failed for this effect (not tried again this session).
    gpu_failed: Mutex<Vec<crate::gpu::Api>>,
    gpu_tried: std::sync::atomic::AtomicBool,
    /// An instance said its output changes over time on a still input (`FrameVarying`): the
    /// host must not reuse one frame for every time (Particle Illusion on a solid).
    varies: std::sync::atomic::AtomicBool,
    /// Instance key -> what the window a button opened asks of the host (served by `changes_with`).
    relays: Mutex<HashMap<u64, Receiver<Want>>>,
}

/// A host question from a button's window, with where to send the answer.
type Want = (Ask, Sender<Answer>);

enum Ask {
    Input(f64),
    Layer(String, f64),
    Params(f64),
}

enum Answer {
    Image(Option<PluginImage>),
    Params(Option<(Vec<f64>, Vec<String>)>),
}

/// The host a button's window sees: no render is running, so each question waits for
/// EffectCraft's next `changes` poll (about once a second while Effect Controls shows the button).
struct Relay {
    tx: Sender<Want>,
    fps: f64,
    time: f64,
    key: u64,
    span: Option<(f64, f64)>,
}

impl Relay {
    fn ask(&self, a: Ask) -> Option<Answer> {
        let (tx, rx) = channel();
        self.tx.send((a, tx)).ok()?;
        rx.recv_timeout(Duration::from_secs(10)).ok()
    }
    fn image(&self, a: Ask) -> Option<PluginImage> {
        match self.ask(a)? {
            Answer::Image(i) => i,
            Answer::Params(_) => None,
        }
    }
}

impl PluginHost for Relay {
    fn input_at(&self, layer_time: f64) -> Option<PluginImage> {
        self.image(Ask::Input(layer_time))
    }
    fn layer_input(&self, param_id: &str, layer_time: f64) -> Option<PluginImage> {
        self.image(Ask::Layer(param_id.to_string(), layer_time))
    }
    fn params_at(&self, layer_time: f64) -> Option<(Vec<f64>, Vec<String>)> {
        match self.ask(Ask::Params(layer_time))? {
            Answer::Params(p) => p,
            Answer::Image(_) => None,
        }
    }
    fn frame_rate(&self) -> f64 {
        self.fps
    }
    fn time(&self) -> f64 {
        self.time
    }
    fn instance_key(&self) -> u64 {
        self.key
    }
    fn frame_range(&self) -> Option<(f64, f64)> {
        self.span
    }
}

impl OfxEffect {
    pub fn new(manifest: PluginManifest, entry: Arc<PluginEntry>, cfg: Arc<EffectCfg>, desc: Box<EffectObj>, bindings: Bindings, source: String) -> OfxEffect {
        OfxEffect {
            manifest,
            entry,
            cfg,
            desc,
            bindings: Arc::new(bindings),
            source,
            pool: Arc::new(Mutex::new(Pool::default())),
            pad_cache: Mutex::new(HashMap::new()),
            fps_bits: AtomicU64::new(30.0f64.to_bits()),
            spans: Mutex::new(HashMap::new()),
            relays: Mutex::new(HashMap::new()),
            gpu_failed: Mutex::new(vec![]),
            gpu_tried: std::sync::atomic::AtomicBool::new(false),
            varies: std::sync::atomic::AtomicBool::new(false),
        }
    }

    fn fps(&self) -> f64 {
        f64::from_bits(self.fps_bits.load(Ordering::Relaxed))
    }

    /// An idle instance last used for `key`, or a new one; `depth`: one made for that pixel
    /// depth (a pooled one made for another is destroyed), `None`: any.
    fn checkout(&self, key: u64, depth: Option<Depth>) -> Result<Instance, String> {
        let pooled = {
            let mut pool = self.pool.lock().unwrap_or_else(PoisonError::into_inner);
            let popped = pool.idle.get_mut(&key).and_then(|(_, list)| list.pop());
            if pool.idle.get(&key).is_some_and(|(_, list)| list.is_empty()) {
                pool.idle.remove(&key);
            }
            popped
        };
        let want = depth.unwrap_or(self.cfg.depth);
        if let Some(i) = pooled.filter(|i| depth.is_none_or(|d| i.cfg.depth == d)) {
            return Ok(i);
        }
        let cfg = if want == self.cfg.depth { self.cfg.clone() } else { Arc::new(EffectCfg { depth: want, ..(*self.cfg).clone() }) };
        let mut inst = Instance::build(self.entry.clone(), cfg, &self.desc);
        inst.create()?;
        Ok(inst)
    }

    /// Return an instance to `key`'s idle list. Instances over the per-key or the key limit are
    /// dropped (DestroyInstance) after the pool lock is released.
    fn checkin(&self, key: u64, inst: Instance) {
        if inst.prefs.frame_varying {
            self.varies.store(true, Ordering::Relaxed);
        }
        checkin(&self.pool, key, inst);
    }

    /// Serialise plug-ins that declare themselves render-thread-unsafe.
    fn serialise(&self) -> Option<std::sync::MutexGuard<'_, ()>> {
        (self.cfg.safety == Safety::Unsafe).then(|| self.entry.lock.lock().unwrap_or_else(PoisonError::into_inner))
    }

    fn input_comps(&self, prefs: &Prefs) -> Comps {
        self.cfg.clips.iter().find(|c| c.role == ClipRole::Input).map(|c| prefs.comps.get(&c.name).copied().unwrap_or(c.comps)).unwrap_or(Comps::Rgba)
    }

    /// The padding the plug-in's region of definition needs around a layer of `layer_size`
    /// (layer pixels; 0 when unknown) for the applied effect instance `key`.
    fn compute_pad(&self, params: &PluginParams, time: f64, scale: f64, layer_size: [f64; 2], key: u64) -> i32 {
        let scale = if scale.is_finite() && scale > 0.0 { scale } else { 1.0 };
        let mut h = DefaultHasher::new();
        params.flat.iter().for_each(|v| v.to_bits().hash(&mut h));
        params.texts.hash(&mut h);
        time.to_bits().hash(&mut h);
        scale.to_bits().hash(&mut h);
        layer_size.iter().for_each(|v| v.to_bits().hash(&mut h));
        let hash = h.finish();
        let cached = self.pad_cache.lock().unwrap_or_else(PoisonError::into_inner).get(&key).copied();
        if let Some((k, p)) = cached
            && k == hash
        {
            return p;
        }
        let pad = self.measure_pad(params, time, scale, layer_size, key).unwrap_or(0);
        let mut cache = self.pad_cache.lock().unwrap_or_else(PoisonError::into_inner);
        if cache.len() >= MAX_KEYS && !cache.contains_key(&key) {
            cache.clear();
        }
        cache.insert(key, (hash, pad));
        pad
    }

    fn measure_pad(&self, params: &PluginParams, time: f64, scale: f64, layer_size: [f64; 2], key: u64) -> Option<i32> {
        let _serial = self.serialise();
        let inst = self.checkout(key, None).ok()?;
        let geom = measure_geometry(scale, layer_size);
        let values = self.bindings.decode(params.flat, params.texts, &geom.coord());
        inst.apply_values(&values);
        let fps = self.fps();
        let ctx = Arc::new(RenderCtx::new(
            self.cfg.clone(),
            geom,
            fps,
            time,
            None,
            self.bindings.clone(),
            self.bindings.layer_ids(params.flat),
            inst.prefs.depth,
            inst.prefs.comps.clone(),
            None,
        ));
        inst.begin(&ctx);
        let default = ctx.input_rod();
        let rod = inst.region_of_definition(time * fps, scale, default);
        inst.end();
        self.checkin(key, inst);
        let rod = geom.from_canon(rod?);
        let b = geom.bounds();
        let grow = (b.x1 - rod.x1).max(rod.x2 - b.x2).max(b.y1 - rod.y1).max(rod.y2 - b.y2).max(0);
        Some(if grow > MAX_PAD { 0 } else { grow })
    }

    /// A push button pressed: `InstanceChanged` for it on the instance `key` renders with (a new
    /// one if none is idle), with the current values applied first. Runs on its own thread: a
    /// plug-in that opens its own window (Mocha Pro) answers only when the window closes, and the
    /// helper must keep serving renders meanwhile. Returns what the plug-in set if it answered
    /// within a moment; later answers come through [`EffectPlugin::changes`].
    fn press_impl(&self, id: &str, params: &PluginParams, time: f64, layer_size: [f64; 2], key: u64) -> Result<Vec<ParamChange>, String> {
        let name = self
            .bindings
            .buttons
            .iter()
            .find(|(b, _)| b == id)
            .map(|(_, n)| n.clone())
            .ok_or_else(|| format!("{} has no button `{id}`", self.manifest.name))?;
        let inst = self.checkout(key, None)?;
        // EffectCraft sends points in layer pixels: an unpadded buffer at scale 1.
        let geom = measure_geometry(1.0, layer_size);
        let values = self.bindings.decode(params.flat, params.texts, &geom.coord());
        let fps = self.fps();
        let (tx, rx) = channel();
        let span = self.spans.lock().unwrap_or_else(PoisonError::into_inner).get(&key).copied();
        let relay = Arc::new(Relay { tx, fps, time, key, span });
        self.relays.lock().unwrap_or_else(PoisonError::into_inner).insert(key, rx);
        let mut ctx = RenderCtx::new(
            self.cfg.clone(),
            geom,
            fps,
            time,
            Some(HostPtr::new(&*relay)),
            self.bindings.clone(),
            self.bindings.layer_ids(params.flat),
            inst.prefs.depth,
            inst.prefs.comps.clone(),
            None,
        );
        ctx.retry_misses = true;
        let ctx = Arc::new(ctx);
        let (pool, lock) = (self.pool.clone(), (self.cfg.safety == Safety::Unsafe).then(|| self.entry.lock.clone()));
        let (done, answered) = std::sync::mpsc::channel();
        std::thread::Builder::new()
            .name("ofx-press".into())
            .spawn(move || {
                let _serial = lock.as_ref().map(|l| l.lock().unwrap_or_else(PoisonError::into_inner));
                inst.apply_values(&values);
                inst.begin(&ctx);
                // This thread is the plug-in's UI thread: a window it asks for opens here.
                crate::suites::misc::as_ui(inst.entry.main, inst.handle(), || inst.instance_changed(&name, time * fps));
                inst.end();
                // The relay outlives every use of the context's pointer to it.
                drop(ctx);
                drop(relay);
                checkin(&pool, key, inst);
                let _ = done.send(());
            })
            .map_err(|e| format!("can't start the button press: {e}"))?;
        Ok(match answered.recv_timeout(std::time::Duration::from_secs(2)) {
            Ok(()) => self.changes(key),
            Err(_) => vec![],
        })
    }

    fn render_impl(&self, frame: &mut PluginFrame, params: &PluginParams, time: f64, host: Option<&dyn PluginHost>) -> Result<(), String> {
        let fps = host.map(|h| h.frame_rate()).filter(|f| f.is_finite() && *f > 0.0).unwrap_or(30.0).clamp(1.0, 1000.0);
        self.fps_bits.store(fps.to_bits(), Ordering::Relaxed);
        let (w, h) = (frame.width as i32, frame.height as i32);
        if w <= 0 || h <= 0 || frame.pixels.len() != (w as usize) * (h as usize) {
            return Err("the frame buffer does not match its size".into());
        }
        let scale = if frame.scale.is_finite() && frame.scale > 0.0 { frame.scale } else { 1.0 };
        let layer = if frame.layer_size[0] > 0.0 && frame.layer_size[1] > 0.0 { frame.layer_size } else { [w as f64 / scale, h as f64 / scale] };
        let key = host.map_or(0, |h| h.instance_key());
        if let Some(span) = host.and_then(|h| h.frame_range()) {
            self.spans.lock().unwrap_or_else(PoisonError::into_inner).insert(key, span);
        }
        let pad = if host.is_some() { self.compute_pad(params, time, scale, frame.layer_size, key).min(w / 2).min(h / 2) } else { 0 };
        let geom = Geometry { scale, layer, origin: frame.origin, w, h, pad };

        let _serial = self.serialise();
        // The project's depth (After Effects hands an 8 bpc project's effects 8-bit images).
        let mut inst = self.checkout(key, host.map(|h| self.cfg.depth_for(h.bit_depth())))?;
        let result = self.run(&mut inst, frame, params, time, fps, geom, host);
        inst.end();
        let msg = inst.obj.message();
        self.checkin(key, inst);
        result.map_err(|e| if msg.is_empty() { e } else { format!("{e}: {msg}") })
    }

    #[allow(clippy::too_many_arguments)]
    fn run(
        &self,
        inst: &mut Instance,
        frame: &mut PluginFrame,
        params: &PluginParams,
        time: f64,
        fps: f64,
        geom: Geometry,
        host: Option<&dyn PluginHost>,
    ) -> Result<(), String> {
        let (w, h, pad) = (geom.w as usize, geom.h as usize, geom.pad as usize);
        let t = time * fps;
        let values = self.bindings.decode(params.flat, params.texts, &geom.coord());
        inst.apply_values(&values);
        let changed = inst.take_unannounced();

        // The plug-in's own layer at the current time: the buffer minus our padding.
        let src_rect = geom.src_rect();
        let in_comps = self.input_comps(&inst.prefs);
        let depth = inst.prefs.depth;
        let has_input = self.cfg.clips.iter().any(|c| c.role == ClipRole::Input);
        let src_now = has_input.then(|| {
            Arc::new(ClipImage::from_rows(frame.pixels, w, (pad, pad, w.saturating_sub(pad), h.saturating_sub(pad)), src_rect, src_rect, depth, in_comps))
        });
        let ctx = Arc::new(RenderCtx::new(
            self.cfg.clone(),
            geom,
            fps,
            time,
            host.map(HostPtr::new),
            self.bindings.clone(),
            self.bindings.layer_ids(params.flat),
            depth,
            inst.prefs.comps.clone(),
            src_now,
        ));
        inst.begin(&ctx);

        if inst.rendered {
            for name in &changed {
                inst.instance_changed(name, t);
            }
            if changed.iter().any(|n| self.cfg.slave_params.contains(n)) {
                inst.refresh_prefs();
            }
        }

        // Region of definition: where the output has pixels.
        let default_rod = ctx.input_rod();
        let rod = inst.region_of_definition(t, geom.scale, default_rod).unwrap_or(default_rod);
        *ctx.rod.lock().unwrap_or_else(PoisonError::into_inner) = rod;
        let bounds = geom.bounds();
        let rod_px = geom.from_canon(rod);
        let window = intersect(rod_px, bounds);
        if is_empty(window) {
            frame.pixels.fill([0.0; 4]);
            inst.rendered = true;
            return Ok(());
        }
        // Informational: every region is served from the full buffer.
        let _ = inst.regions_of_interest(t, geom.scale, geom.to_canon(window));

        // Identity: the plug-in may ask for a clip to be passed through.
        if let Some((clip, at)) = inst.is_identity(t, window, geom.scale)
            && let Some(cfg) = self.cfg.clip(&clip)
        {
            let same = (at - t).abs() < 1e-6;
            match (&cfg.role, same) {
                (ClipRole::Input, true) => {
                    inst.rendered = true;
                    return Ok(());
                }
                (ClipRole::Input | ClipRole::Layer(_), _) => {
                    if let Some(img) = ctx.image(&clip, at)
                        && img.bounds == bounds
                    {
                        img.write_rows(frame.pixels, false);
                        inst.rendered = true;
                        return Ok(());
                    }
                }
                _ => {}
            }
        }

        let out_comps = self
            .cfg
            .clips
            .iter()
            .find(|c| c.role == ClipRole::Output)
            .map(|c| inst.prefs.comps.get(&c.name).copied().unwrap_or(c.comps))
            .unwrap_or(Comps::Rgba);
        let out = Arc::new(ClipImage::blank(bounds, rod_px, depth, out_comps));
        if std::env::var_os("EFFECTCRAFT_OFX_TRACE").is_some_and(|v| v == "1") {
            out.fill([1.0, 0.0, 1.0, 1.0]); // magenta: stays if the plug-in never writes its output
        }
        *ctx.output.lock().unwrap_or_else(PoisonError::into_inner) = Some(out.clone());

        // GPU APIs best first, then the CPU (unless the plug-in renders only on a GPU). A GPU mode
        // that fails is not used again this session; one that runs out of memory is retried once.
        let failed = self.gpu_failed.lock().unwrap_or_else(PoisonError::into_inner).clone();
        let gpu_only = crate::gpu::gpu_only(&[&inst.obj.props, &self.desc.props]);
        let mut tries: Vec<Option<crate::gpu::Api>> = crate::gpu::chain(&self.desc.props, &self.entry.ofx_id, &failed).into_iter().map(Some).collect();
        if !gpu_only {
            tries.push(None);
        }
        let mut status = K_STAT_FAILED;
        let mut retried_oom = false;
        let mut i = 0;
        while let Some(&api) = tries.get(i) {
            i += 1;
            if api == Some(crate::gpu::Api::OpenGl) {
                if !crate::gpu::gl_start(&out) {
                    self.gpu_failed.lock().unwrap_or_else(PoisonError::into_inner).push(crate::gpu::Api::OpenGl);
                    continue;
                }
                if !inst.gl_attached {
                    inst.gl_attached = true;
                    inst.entry.call(ACT_OPENGL_CONTEXT_ATTACHED, inst.handle(), None, None);
                }
            }
            if let Some(a) = api {
                crate::gpu::make_current(a);
                if !self.gpu_tried.swap(true, Ordering::SeqCst) {
                    crate::gpu::trial_start(&self.entry.ofx_id);
                }
            }
            *ctx.gpu.lock().unwrap_or_else(PoisonError::into_inner) = api;
            // Some plug-ins read the GPU flags from the instance rather than the render's arguments.
            crate::gpu::put_render_args(&inst.obj.props, api);
            let started = Instant::now();
            inst.begin_sequence(t, geom.scale);
            status = inst.render(t, window, geom.scale, api);
            inst.end_sequence(t, geom.scale);
            log::debug!(
                "openfx: {} rendered on {} in {} ms (status {status})",
                self.entry.ofx_id,
                api.map_or("CPU images", |a| a.name()),
                started.elapsed().as_millis()
            );
            *ctx.gpu.lock().unwrap_or_else(PoisonError::into_inner) = None;
            let Some(a) = api else {
                // CPU images after a GPU mode failed: remember, so next session skips the GPU.
                if i > 1 && matches!(status, K_STAT_OK | K_STAT_REPLY_DEFAULT) {
                    crate::gpu::remember(&self.entry.ofx_id, None);
                }
                break;
            };
            let ok = matches!(status, K_STAT_OK | K_STAT_REPLY_DEFAULT);
            if a == crate::gpu::Api::OpenGl {
                crate::gpu::gl_end(ok);
            }
            // Ends the attempt: its GPU images are copied back, then freed with their handles.
            crate::clips::copy_back_outputs(Arc::as_ptr(&ctx) as usize);
            crate::gpu::trial_done();
            if ok {
                crate::gpu::remember(&self.entry.ofx_id, Some(a));
                break;
            }
            if status == K_STAT_GPU_OUT_OF_MEMORY && !retried_oom {
                // The attempt's GPU memory is freed by now: retry the same mode once.
                log::info!("openfx: {} ran out of GPU memory on {}; retrying", self.entry.ofx_id, a.name());
                retried_oom = true;
                i -= 1;
                continue;
            }
            if status == K_STAT_GPU_OUT_OF_MEMORY {
                // Memory may be free next frame: only this render moves on.
                log::info!("openfx: {} ran out of GPU memory on {} again; trying the next mode for this frame", self.entry.ofx_id, a.name());
                continue;
            }
            log::info!("openfx: {} failed on {} (OFX status {status}); trying the next", self.entry.ofx_id, a.name());
            self.gpu_failed.lock().unwrap_or_else(PoisonError::into_inner).push(a);
        }
        if gpu_only && !matches!(status, K_STAT_OK | K_STAT_REPLY_DEFAULT) && tries.is_empty() {
            return Err("the plug-in renders only on a GPU, and no GPU mode it supports works here".into());
        }
        inst.rendered = true;
        inst.last_frame = Some(t);
        match status {
            K_STAT_OK | K_STAT_REPLY_DEFAULT => {}
            K_STAT_UNLICENSED => return Err("the plug-in reports it is unlicensed".into()),
            K_STAT_GPU_OUT_OF_MEMORY => return Err("the plug-in ran out of GPU memory".into()),
            s => return Err(format!("the plug-in's render failed (OFX status {s})")),
        }
        out.write_rows(frame.pixels, inst.prefs.out_unpremult);
        Ok(())
    }
}

impl OfxEffect {
    /// Answers what a button's window asked of the host: whatever is waiting, then more as long
    /// as it keeps asking (a session reading frames in a row), for at most 3 s per poll.
    fn serve_relay(&self, key: u64, host: &dyn PluginHost) {
        let relays = self.relays.lock().unwrap_or_else(PoisonError::into_inner);
        let Some(rx) = relays.get(&key) else { return };
        let until = Instant::now() + Duration::from_secs(3);
        let mut next = rx.try_recv().ok();
        while let Some((ask, reply)) = next {
            let answer = match ask {
                Ask::Input(t) => Answer::Image(host.input_at(t)),
                Ask::Layer(id, t) => Answer::Image(host.layer_input(&id, t)),
                Ask::Params(t) => Answer::Params(host.params_at(t)),
            };
            let _ = reply.send(answer);
            if Instant::now() >= until {
                break;
            }
            next = rx.recv_timeout(Duration::from_millis(250)).ok();
        }
    }
}

impl EffectPlugin for OfxEffect {
    fn manifest(&self) -> &PluginManifest {
        &self.manifest
    }

    // shortcut: known only after the first render (GetClipPreferences), so that one frame may still be cached; upgrade: ask clip preferences at instance creation if a first frame ever shows stale.
    fn reads_other_times(&self) -> bool {
        self.varies.load(Ordering::Relaxed)
    }

    fn render(&self, frame: &mut PluginFrame, params: &PluginParams, time: f64) -> Result<(), String> {
        self.render_impl(frame, params, time, None)
    }

    fn source(&self) -> String {
        self.source.clone()
    }

    fn padding(&self, params: &PluginParams, time: f64, scale: f64, layer_size: [f64; 2], instance_key: u64) -> u32 {
        self.compute_pad(params, time, scale, layer_size, instance_key).max(0) as u32
    }

    fn render_v2(&self, frame: &mut PluginFrame, params: &PluginParams, time: f64, host: &dyn PluginHost) -> Result<(), String> {
        self.render_impl(frame, params, time, Some(host))
    }

    fn press(&self, id: &str, params: &PluginParams, time: f64, layer_size: [f64; 2], instance_key: u64) -> Result<Vec<ParamChange>, String> {
        self.press_impl(id, params, time, layer_size, instance_key)
    }

    fn changes_with(&self, instance_key: u64, host: &dyn PluginHost) -> Vec<ParamChange> {
        self.serve_relay(instance_key, host);
        self.changes(instance_key)
    }

    fn changes(&self, instance_key: u64) -> Vec<ParamChange> {
        // Idle instances only: one rendering now reports on a later ask.
        let pool = self.pool.lock().unwrap_or_else(PoisonError::into_inner);
        let mut out: Vec<ParamChange> = Vec::new();
        for inst in pool.idle.get(&instance_key).map(|(_, l)| l.as_slice()).unwrap_or_default() {
            for c in inst.plugin_changes(&self.bindings) {
                if !out.iter().any(|o| o.id == c.id) {
                    out.push(c);
                }
            }
        }
        out
    }
}

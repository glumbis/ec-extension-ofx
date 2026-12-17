//! Clips and images: the clip objects plug-ins define and query, the OFX image handles returned
//! by `clipGetImage`, and the conversion between EffectCraft's premultiplied RGBA `f32` rows
//! (row 0 = top) and OFX pixel buffers (any depth, RGBA / RGB / alpha, rows bottom-up).
//!
//! OFX images are y-up. Instead of handing out negative row bytes (some plug-ins mishandle
//! them), the conversion flips the rows: OFX row 0 is EffectCraft's bottom row and `rowBytes`
//! is positive.

use std::cell::UnsafeCell;
use std::collections::HashSet;
use std::ffi::c_void;
use std::sync::{Arc, Mutex, OnceLock, PoisonError};

use crate::ffi::*;
use crate::instance::EffectObj;
use crate::props::PropSet;

/// The marker at the start of every [`ClipObj`].
pub const CLIP_MAGIC: u32 = 0x4F46_5843; // "OFXC"

/// A clip of an effect descriptor or instance.
#[repr(C)]
pub struct ClipObj {
    magic: u32,
    pub name: String,
    pub props: PropSet,
    pub owner: *const EffectObj,
}

unsafe impl Send for ClipObj {}
unsafe impl Sync for ClipObj {}

impl ClipObj {
    pub fn new(name: &str, owner: *const EffectObj) -> ClipObj {
        let props = PropSet::new();
        props.put_str(P_TYPE, TYPE_CLIP);
        props.put_str(P_NAME, name);
        props.put_str(P_LABEL, name);
        props.put_str(P_SHORT_LABEL, name);
        props.put_str(P_LONG_LABEL, name);
        props.put_int(CLIP_OPTIONAL, 0);
        props.put_int(CLIP_IS_MASK, 0);
        props.put_int(IE_TEMPORAL_CLIP_ACCESS, 0);
        props.put_int(IE_SUPPORTS_TILES, 1);
        props.put(IE_SUPPORTED_COMPONENTS, vec![]);
        props.put_str(CLIP_FIELD_EXTRACTION, "OfxImageFieldDoubled");
        ClipObj { magic: CLIP_MAGIC, name: name.to_string(), props, owner }
    }

    /// An instance's copy of a descriptor clip.
    pub fn instantiate(&self, owner: *const EffectObj) -> ClipObj {
        ClipObj { magic: CLIP_MAGIC, name: self.name.clone(), props: self.props.clone(), owner }
    }

    /// Validate a raw handle.
    ///
    /// # Safety
    /// `h` must be null or point to readable memory; the reference is only used during a callback.
    pub unsafe fn from_handle<'a>(h: *mut c_void) -> Option<&'a ClipObj> {
        if h.is_null() || unsafe { std::ptr::read(h as *const u32) } != CLIP_MAGIC {
            return None;
        }
        Some(unsafe { &*(h as *const ClipObj) })
    }

    pub fn handle(&self) -> *mut c_void {
        self as *const ClipObj as *mut c_void
    }
}

/// OFX pixel depths this host can produce.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Depth {
    Byte,
    Short,
    Float,
}

impl Depth {
    pub fn name(self) -> &'static str {
        match self {
            Depth::Byte => DEPTH_BYTE,
            Depth::Short => DEPTH_SHORT,
            Depth::Float => DEPTH_FLOAT,
        }
    }
    pub fn from_name(s: &str) -> Option<Depth> {
        match s {
            DEPTH_BYTE => Some(Depth::Byte),
            DEPTH_SHORT => Some(Depth::Short),
            DEPTH_FLOAT => Some(Depth::Float),
            _ => None,
        }
    }
    pub fn bytes(self) -> usize {
        match self {
            Depth::Byte => 1,
            Depth::Short => 2,
            Depth::Float => 4,
        }
    }
}

/// OFX pixel components this host can produce.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Comps {
    Rgba,
    Rgb,
    Alpha,
}

impl Comps {
    pub fn name(self) -> &'static str {
        match self {
            Comps::Rgba => COMP_RGBA,
            Comps::Rgb => COMP_RGB,
            Comps::Alpha => COMP_ALPHA,
        }
    }
    pub fn from_name(s: &str) -> Option<Comps> {
        match s {
            COMP_RGBA => Some(Comps::Rgba),
            COMP_RGB => Some(Comps::Rgb),
            COMP_ALPHA => Some(Comps::Alpha),
            _ => None,
        }
    }
    pub fn channels(self) -> usize {
        match self {
            Comps::Rgba => 4,
            Comps::Rgb => 3,
            Comps::Alpha => 1,
        }
    }
}

/// A 4-byte-aligned pixel buffer the plug-in reads (and, for the output image, writes) through
/// a raw pointer while the host keeps it alive.
pub struct PixBuf {
    cell: UnsafeCell<Vec<f32>>,
    bytes: usize,
}

// The buffer is only written by the plug-in's render (one effect instance at a time owns the
// output image) or by the host before / after the plug-in runs.
unsafe impl Sync for PixBuf {}
unsafe impl Send for PixBuf {}

/// Large pixel buffers of dropped images, reused by the next images of the same size: a fresh
/// 4K float buffer costs ~17 ms of page faults on first touch, twice a frame (input and output).
/// Holds at most [`SPARE_MAX`] buffers, about what one frame used, and empties when the size
/// changes, so idle memory stays one frame's worth.
static SPARE: std::sync::Mutex<Vec<Vec<f32>>> = std::sync::Mutex::new(Vec::new());
const SPARE_MAX: usize = 2;
/// Smaller buffers aren't worth keeping (16 MB = a 1080p RGBA float image is 33 MB).
const SPARE_MIN_LEN: usize = 4 << 20;

/// A spare buffer of exactly `len` floats, contents unspecified.
fn spare(len: usize) -> Option<Vec<f32>> {
    if len < SPARE_MIN_LEN {
        return None;
    }
    let mut pool = SPARE.lock().ok()?;
    match pool.iter().position(|v| v.len() == len) {
        Some(i) => Some(pool.swap_remove(i)),
        None => {
            pool.clear();
            None
        }
    }
}

impl Drop for PixBuf {
    fn drop(&mut self) {
        let v = std::mem::take(self.cell.get_mut());
        if v.len() >= SPARE_MIN_LEN
            && let Ok(mut pool) = SPARE.lock()
            && pool.len() < SPARE_MAX
        {
            pool.push(v);
        }
    }
}

impl PixBuf {
    pub fn zeroed(bytes: usize) -> PixBuf {
        let len = bytes.div_ceil(4).max(1);
        let v = match spare(len) {
            Some(mut v) => {
                let row = len.div_ceil(std::thread::available_parallelism().map_or(1, |n| n.get())).max(1);
                par_fill(&mut v, row);
                v
            }
            None => vec![0.0; len],
        };
        PixBuf { cell: UnsafeCell::new(v), bytes }
    }
    /// A buffer the caller overwrites completely (contents unspecified, no zeroing).
    fn for_overwrite(bytes: usize) -> PixBuf {
        let len = bytes.div_ceil(4).max(1);
        PixBuf { cell: UnsafeCell::new(spare(len).unwrap_or_else(|| vec![0.0; len])), bytes }
    }
    pub fn ptr(&self) -> *mut u8 {
        unsafe { (*self.cell.get()).as_mut_ptr() as *mut u8 }
    }
    /// # Safety
    /// No plug-in may be running that holds this buffer.
    // The bytes live in an `UnsafeCell`; exclusivity is the caller's contract above.
    #[allow(clippy::mut_from_ref)]
    pub unsafe fn bytes_mut(&self) -> &mut [u8] {
        unsafe { std::slice::from_raw_parts_mut(self.ptr(), self.bytes) }
    }
    /// # Safety
    /// No plug-in may be writing this buffer.
    pub unsafe fn bytes_ref(&self) -> &[u8] {
        unsafe { std::slice::from_raw_parts(self.ptr(), self.bytes) }
    }
}

/// One image in the plug-in's pixel format, plus its geometry in OFX pixel coordinates.
pub struct ClipImage {
    pub buf: PixBuf,
    /// The addressable pixels (y up, x2/y2 exclusive).
    pub bounds: OfxRectI,
    /// The region of definition.
    pub rod: OfxRectI,
    pub row_bytes: i32,
    pub depth: Depth,
    pub comps: Comps,
    pub premult: &'static str,
}

impl ClipImage {
    pub fn width(&self) -> usize {
        (self.bounds.x2 - self.bounds.x1).max(0) as usize
    }
    pub fn height(&self) -> usize {
        (self.bounds.y2 - self.bounds.y1).max(0) as usize
    }
    pub fn pixel_bytes(&self) -> usize {
        self.depth.bytes() * self.comps.channels()
    }

    /// A transparent image covering `bounds`.
    pub fn blank(bounds: OfxRectI, rod: OfxRectI, depth: Depth, comps: Comps) -> ClipImage {
        let w = (bounds.x2 - bounds.x1).max(0) as usize;
        let h = (bounds.y2 - bounds.y1).max(0) as usize;
        let px = depth.bytes() * comps.channels();
        ClipImage { buf: PixBuf::zeroed(w * h * px), bounds, rod, row_bytes: (w * px) as i32, depth, comps, premult: IMAGE_PREMULTIPLIED }
    }

    /// Convert the sub-rectangle `[x0, x1) x [y0, y1)` of an EffectCraft buffer (`sw` pixels per
    /// row, row 0 = top) into an OFX image with the given geometry.
    pub fn from_rows(
        src: &[[f32; 4]],
        sw: usize,
        crop: (usize, usize, usize, usize),
        bounds: OfxRectI,
        rod: OfxRectI,
        depth: Depth,
        comps: Comps,
    ) -> ClipImage {
        let (x0, y0, x1, y1) = crop;
        let w = x1.saturating_sub(x0);
        let h = y1.saturating_sub(y0);
        let px = depth.bytes() * comps.channels();
        if (bounds.x2 - bounds.x1).max(0) as usize != w || (bounds.y2 - bounds.y1).max(0) as usize != h {
            return ClipImage::blank(bounds, rod, depth, comps);
        }
        // Every row is written below.
        let img = ClipImage { buf: PixBuf::for_overwrite(w * h * px), bounds, rod, row_bytes: (w * px) as i32, depth, comps, premult: IMAGE_PREMULTIPLIED };
        let px = img.pixel_bytes();
        let row_bytes = img.row_bytes as usize;
        // SAFETY: freshly created, not shared yet.
        let out = unsafe { img.buf.bytes_mut() };
        par_rows(out, row_bytes, |j, dst| {
            // OFX row j (from the bottom) is EffectCraft row y1 - 1 - j.
            let sy = y1 - 1 - j;
            let Some(row) = src.get(sy * sw + x0..sy * sw + x0 + w) else { return dst.fill(0) };
            for (p, d) in row.iter().zip(dst.chunks_exact_mut(px)) {
                encode_pixel(*p, depth, comps, d);
            }
        });
        img
    }

    /// Fill a fresh image with one colour (trace mode: shows whether a plug-in wrote its output).
    pub fn fill(&self, c: [f32; 4]) {
        let px = self.pixel_bytes();
        // SAFETY: called before the image is handed to a plug-in; nothing else holds it.
        let out = unsafe { self.buf.bytes_mut() };
        for d in out.chunks_exact_mut(px) {
            encode_pixel(c, self.depth, self.comps, d);
        }
    }

    /// Write the image back into an EffectCraft buffer of exactly the image's size. Non-finite
    /// values become 0; `premultiply` converts straight-alpha output to premultiplied.
    pub fn write_rows(&self, dst: &mut [[f32; 4]], premultiply: bool) {
        let (w, h) = (self.width(), self.height());
        if dst.len() != w * h || w == 0 {
            return;
        }
        let px = self.pixel_bytes();
        let row_bytes = self.row_bytes as usize;
        // SAFETY: the plug-in's render has returned.
        let src = unsafe { self.buf.bytes_ref() };
        par_rows(dst, w, |dy, out| {
            let j = h - 1 - dy;
            let Some(row) = src.get(j * row_bytes..j * row_bytes + w * px) else { return };
            for (s, d) in row.chunks_exact(px).zip(out.iter_mut()) {
                let mut p = decode_pixel(s, self.depth, self.comps);
                if premultiply {
                    p[0] *= p[3];
                    p[1] *= p[3];
                    p[2] *= p[3];
                }
                for c in &mut p {
                    if !c.is_finite() {
                        *c = 0.0;
                    }
                }
                *d = p;
            }
        });
    }
}

/// Zero `buf` across the machine's threads (`row` floats per piece).
fn par_fill(buf: &mut [f32], row: usize) {
    par_rows(buf, row, |_, r| r.fill(0.0));
    let tail = buf.len() - buf.len() % row;
    buf[tail..].fill(0.0);
}

/// Runs `f(row, pixels)` for every `row_len`-long row of `buf`, split across however many CPU
/// threads this machine has (one on a single-core PC).
fn par_rows<T: Send>(buf: &mut [T], row_len: usize, f: impl Fn(usize, &mut [T]) + Sync) {
    if row_len == 0 {
        return;
    }
    let rows = buf.len() / row_len;
    let threads = std::thread::available_parallelism().map_or(1, |n| n.get()).clamp(1, rows.max(1));
    let per = rows.div_ceil(threads).max(1);
    std::thread::scope(|s| {
        for (c, chunk) in buf.chunks_mut(per * row_len).enumerate() {
            let f = &f;
            s.spawn(move || {
                for (i, row) in chunk.chunks_exact_mut(row_len).enumerate() {
                    f(c * per + i, row);
                }
            });
        }
    });
}

fn encode_pixel(p: [f32; 4], depth: Depth, comps: Comps, out: &mut [u8]) {
    let vals: [f32; 4] = match comps {
        Comps::Rgba => p,
        Comps::Rgb => [p[0], p[1], p[2], 0.0],
        Comps::Alpha => [p[3], 0.0, 0.0, 0.0],
    };
    let n = comps.channels();
    for (i, v) in vals.iter().take(n).enumerate() {
        match depth {
            Depth::Float => {
                if let Some(o) = out.get_mut(i * 4..i * 4 + 4) {
                    o.copy_from_slice(&v.to_ne_bytes());
                }
            }
            Depth::Short => {
                let q = (v.clamp(0.0, 1.0) * 65535.0 + 0.5) as u16;
                if let Some(o) = out.get_mut(i * 2..i * 2 + 2) {
                    o.copy_from_slice(&q.to_ne_bytes());
                }
            }
            Depth::Byte => {
                if let Some(o) = out.get_mut(i) {
                    *o = (v.clamp(0.0, 1.0) * 255.0 + 0.5) as u8;
                }
            }
        }
    }
}

fn decode_pixel(s: &[u8], depth: Depth, comps: Comps) -> [f32; 4] {
    let n = comps.channels();
    let mut v = [0.0f32; 4];
    for (i, slot) in v.iter_mut().take(n).enumerate() {
        *slot = match depth {
            Depth::Float => s.get(i * 4..i * 4 + 4).map(|b| f32::from_ne_bytes([b[0], b[1], b[2], b[3]])).unwrap_or(0.0),
            Depth::Short => s.get(i * 2..i * 2 + 2).map(|b| u16::from_ne_bytes([b[0], b[1]]) as f32 / 65535.0).unwrap_or(0.0),
            Depth::Byte => s.get(i).map(|b| *b as f32 / 255.0).unwrap_or(0.0),
        };
    }
    match comps {
        Comps::Rgba => v,
        Comps::Rgb => [v[0], v[1], v[2], 1.0],
        Comps::Alpha => [0.0, 0.0, 0.0, v[0]],
    }
}

// ---------------------------------------------------------------------------------------------
// Image handles
// ---------------------------------------------------------------------------------------------

/// The object behind the property-set handle `clipGetImage` returns (props first, so the
/// handle is also a valid `PropSet` pointer).
#[repr(C)]
pub struct ImageObj {
    props: PropSet,
    img: Arc<ClipImage>,
    /// The GPU copy the plug-in works on, when it renders on the GPU.
    dev: Option<crate::gpu::DevBuf>,
    /// An output image: its GPU bytes are copied back when it is released.
    download: bool,
    /// The render it belongs to.
    owner: usize,
    /// The OpenGL texture of a texture handle (0: none).
    tex: u32,
}

/// How a GPU render's image is handed over.
pub struct GpuImage {
    pub api: crate::gpu::Api,
    pub download: bool,
    pub owner: usize,
}

impl ImageObj {
    fn copy_back(&self) {
        if let (true, Some(d)) = (self.download, &self.dev) {
            // SAFETY: the plug-in has finished with this output image (released, or its render returned).
            d.download(unsafe { self.img.buf.bytes_mut() });
        }
    }
}

fn live_images() -> &'static Mutex<HashSet<usize>> {
    static L: OnceLock<Mutex<HashSet<usize>>> = OnceLock::new();
    L.get_or_init(|| Mutex::new(HashSet::new()))
}

/// Hand an image to the plug-in; the handle stays valid until [`release_image`].
/// A handle for `img`; on the GPU (`gpu`), a GPU copy of it. Null when the copy can't be made.
pub fn new_image_handle(img: &Arc<ClipImage>, render_scale: f64, unique: u64, gpu: Option<GpuImage>) -> *mut c_void {
    let dev = match &gpu {
        // SAFETY: the host filled this image before the render; nothing writes it now.
        Some(g) => match crate::gpu::DevBuf::upload(g.api, unsafe { img.buf.bytes_ref() }) {
            Some(d) => Some(d),
            None => return std::ptr::null_mut(),
        },
        None => None,
    };
    let props = PropSet::new();
    props.put_str(P_TYPE, TYPE_IMAGE);
    props.put_ptr(IMG_DATA, dev.as_ref().map_or(img.buf.ptr() as usize, |d| d.handle));
    props.put_ints(IMG_BOUNDS, &[img.bounds.x1, img.bounds.y1, img.bounds.x2, img.bounds.y2]);
    props.put_ints(IMG_ROD, &[img.rod.x1, img.rod.y1, img.rod.x2, img.rod.y2]);
    props.put_int(IMG_ROW_BYTES, img.row_bytes);
    props.put_str(IMG_FIELD, FIELD_NONE);
    props.put_str(IMG_UNIQUE_ID, &format!("effectcraft-{unique}"));
    props.put_double(IMG_PIXEL_ASPECT_RATIO, 1.0);
    props.put_str(IE_PIXEL_DEPTH, img.depth.name());
    props.put_str(IE_COMPONENTS, img.comps.name());
    props.put_str(IE_PREMULTIPLICATION, img.premult);
    props.put_doubles(IE_RENDER_SCALE, &[render_scale, render_scale]);
    log::debug!(
        "openfx: image {:?} rod {:?} row bytes {} {} {} on {}",
        img.bounds,
        img.rod,
        img.row_bytes,
        img.depth.name(),
        img.comps.name(),
        gpu.as_ref().map_or("CPU", |g| g.api.name())
    );
    let (download, owner) = gpu.map_or((false, 0), |g| (g.download, g.owner));
    let obj = Box::new(ImageObj { props, img: img.clone(), dev, download, owner, tex: 0 });
    let ptr = Box::into_raw(obj) as usize;
    live_images().lock().unwrap_or_else(PoisonError::into_inner).insert(ptr);
    ptr as *mut c_void
}

/// Release a handle from [`new_image_handle`].
pub fn release_image(h: *mut c_void) -> OfxStatus {
    let ptr = h as usize;
    if ptr == 0 || !live_images().lock().unwrap_or_else(PoisonError::into_inner).remove(&ptr) {
        return K_STAT_ERR_BAD_HANDLE;
    }
    // SAFETY: the pointer was produced by Box::into_raw in `new_image_handle` and removed from
    // the live set exactly once.
    let obj = unsafe { Box::from_raw(ptr as *mut ImageObj) };
    obj.copy_back();
    if obj.tex != 0 {
        crate::gpu::gl_free(obj.tex);
    }
    K_STAT_OK
}

/// A texture handle (OpenGL render suite) for `img` held in texture `tex`; freed by [`release_image`].
pub fn new_texture_handle(img: &Arc<ClipImage>, render_scale: f64, unique: u64, tex: u32) -> *mut c_void {
    let h = new_image_handle(img, render_scale, unique, None);
    // SAFETY: just made by `new_image_handle` and not handed out yet.
    let obj = unsafe { &mut *(h as *mut ImageObj) };
    obj.props.remove(IMG_DATA);
    obj.props.put_int(IE_OPENGL_TEXTURE_INDEX, tex as i32);
    obj.props.put_int(IE_OPENGL_TEXTURE_TARGET, 0x0DE1); // GL_TEXTURE_2D
    obj.tex = tex;
    h
}

/// Copy back the GPU output images of render `owner` the plug-in has not released yet.
pub fn copy_back_outputs(owner: usize) {
    let live = live_images().lock().unwrap_or_else(PoisonError::into_inner);
    for &ptr in live.iter() {
        // SAFETY: pointers in the live set are boxed `ImageObj`s not yet released (the lock keeps
        // a release from freeing one meanwhile).
        let obj = unsafe { &*(ptr as *const ImageObj) };
        if obj.owner == owner {
            obj.copy_back();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_reused_buffer_comes_back_zeroed_or_fully_overwritten() {
        // 1100x1000 RGBA float = 4.4M floats: big enough to be kept for reuse.
        let (w, h) = (1100usize, 1000usize);
        let r = OfxRectI { x1: 0, y1: 0, x2: w as i32, y2: h as i32 };
        let img = ClipImage::blank(r, r, Depth::Float, Comps::Rgba);
        img.fill([0.7; 4]);
        drop(img);
        let img = ClipImage::blank(r, r, Depth::Float, Comps::Rgba);
        // SAFETY: not shared.
        assert!(unsafe { img.buf.bytes_ref() }.iter().all(|b| *b == 0), "a blank image is transparent");
        img.fill([0.7; 4]);
        drop(img);
        let src = vec![[0.25f32, 0.5, 0.75, 1.0]; w * h];
        let img = ClipImage::from_rows(&src, w, (0, 0, w, h), r, r, Depth::Float, Comps::Rgba);
        let mut back = vec![[0.0f32; 4]; w * h];
        img.write_rows(&mut back, false);
        assert!(back.iter().all(|p| *p == [0.25, 0.5, 0.75, 1.0]));
    }

    #[test]
    fn rows_flip_into_ofx_and_back_unchanged_across_threads() {
        let (w, h) = (7usize, 301usize);
        let src: Vec<[f32; 4]> = (0..w * h).map(|i| [i as f32, 0.5, -(i as f32), 1.0]).collect();
        let r = OfxRectI { x1: 0, y1: 0, x2: w as i32, y2: h as i32 };
        let img = ClipImage::from_rows(&src, w, (0, 0, w, h), r, r, Depth::Float, Comps::Rgba);
        // SAFETY: no plug-in holds this image.
        let bytes = unsafe { img.buf.bytes_ref() };
        // OFX row 0 is the bottom row: its first pixel is EffectCraft's last row's first pixel.
        assert_eq!(f32::from_ne_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]), ((h - 1) * w) as f32);
        let mut back = vec![[0.0f32; 4]; w * h];
        img.write_rows(&mut back, false);
        assert_eq!(back, src);
    }
}

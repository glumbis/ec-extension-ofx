//! GPU rendering for plug-ins that support it: CUDA (NVIDIA), then OpenCL (a discrete GPU first,
//! then an integrated one: AMD, Intel, NVIDIA), Metal on macOS, then OpenGL (Windows), else the CPU. Vulkan is not
//! an OFX render mode, so no plug-in can be given Vulkan images. The drivers are loaded at run time
//! (`nvcuda.dll`, `OpenCL.dll` / `libcuda.so`, `libOpenCL.so`), so the helper runs anywhere.
//!
//! Frames still arrive in CPU memory: each image a plug-in asks for is copied to the GPU, and the
//! output is copied back when the plug-in releases it (or when its render returns).
//!
//! `EFFECTCRAFT_OFX_GPU`: `auto` (default: the chain above, CPU images for an effect that declares
//! no GPU mode), `off` (plug-ins get CPU images and use the GPU on their own), `cuda`, `opencl`, `igpu` (OpenCL on an
//! integrated GPU only), `metal` or `opengl`. An effect whose GPU render fails falls back down the chain for the rest of the
//! session; one that crashed the helper during a GPU render is kept on the CPU from then on
//! (`ofx_gpu_off.txt` in the helper's state folder).

use std::ffi::c_void;
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock, PoisonError};

use crate::ffi::*;
use crate::props::PropSet;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Api {
    Cuda,
    OpenCl,
    OpenGl,
    Metal,
}

impl Api {
    pub fn name(self) -> &'static str {
        match self {
            Api::Cuda => "CUDA",
            Api::OpenCl => "OpenCL",
            Api::OpenGl => "OpenGL",
            Api::Metal => "Metal",
        }
    }
}

type CuResult = i32;
type ClInt = i32;

struct Cuda {
    _lib: libloading::Library,
    ctx: usize,
    /// A stream of the host's, given to plug-ins (Resolve does the same); renders end with a
    /// context-wide synchronise, which waits for it too.
    stream: usize,
    ctx_set_current: unsafe extern "system" fn(usize) -> CuResult,
    ctx_synchronize: unsafe extern "system" fn() -> CuResult,
    mem_alloc: unsafe extern "system" fn(*mut u64, usize) -> CuResult,
    mem_free: unsafe extern "system" fn(u64) -> CuResult,
    htod: unsafe extern "system" fn(u64, *const c_void, usize) -> CuResult,
    dtoh: unsafe extern "system" fn(*mut c_void, u64, usize) -> CuResult,
}

struct OpenCl {
    _lib: libloading::Library,
    queue: usize,
    context: usize,
    integrated: bool,
    name: String,
    create_buffer: unsafe extern "system" fn(usize, u64, usize, *mut c_void, *mut ClInt) -> usize,
    write: unsafe extern "system" fn(usize, usize, u32, usize, usize, *const c_void, u32, *const usize, *mut usize) -> ClInt,
    read: unsafe extern "system" fn(usize, usize, u32, usize, usize, *mut c_void, u32, *const usize, *mut usize) -> ClInt,
    release: unsafe extern "system" fn(usize) -> ClInt,
    finish: unsafe extern "system" fn(usize) -> ClInt,
}

// SAFETY: the handles are process-wide driver objects; CUDA's context is made current on each render
// thread before use, and an OpenCL queue may be used from any thread.
unsafe impl Send for Cuda {}
unsafe impl Sync for Cuda {}
unsafe impl Send for OpenCl {}
unsafe impl Sync for OpenCl {}

struct Gpu {
    cuda: Option<Cuda>,
    opencl: Option<OpenCl>,
    opengl: bool,
    metal: bool,
}

fn setting() -> String {
    let s = std::env::var("EFFECTCRAFT_OFX_GPU").map(|s| s.trim().to_ascii_lowercase()).unwrap_or_default();
    if s.is_empty() { "auto".into() } else { s }
}

/// GPU mode "off" (or an unknown one): each plug-in drives the GPU itself.
fn is_off() -> bool {
    !matches!(setting().as_str(), "auto" | "cuda" | "opencl" | "igpu" | "opengl" | "metal")
}

fn open(s: &str) -> Gpu {
    let cuda = if matches!(s, "auto" | "cuda") { open_cuda() } else { None };
    let opencl = if matches!(s, "auto" | "opencl" | "igpu") { open_opencl(s == "igpu") } else { None };
    if let Some(c) = &opencl {
        log::info!("openfx: OpenCL on {}{}", c.name, if c.integrated { " (integrated)" } else { "" });
    }
    let opengl = matches!(s, "auto" | "opengl") && gl::available();
    let metal = matches!(s, "auto" | "metal") && metal::available();
    log::debug!("openfx: GPU drivers for mode `{s}`: CUDA {}, OpenCL {}, OpenGL {opengl}, Metal {metal}", cuda.is_some(), opencl.is_some());
    Gpu { cuda, opencl, opengl, metal }
}

/// The drivers opened for the "auto" chain when GPU mode is off but a plug-in can render only on
/// the host's GPU images (see [`needs_host_gpu`]); opened the first time one asks.
static HOST_GPU: OnceLock<Gpu> = OnceLock::new();

fn gpu() -> &'static Gpu {
    static G: OnceLock<Gpu> = OnceLock::new();
    HOST_GPU.get().unwrap_or_else(|| G.get_or_init(|| open(&setting())))
}

/// The plug-in has no GPU path of its own: it marks a GPU mode "needed" or can't render with CPU
/// images. With GPU mode off it still gets the auto chain; every other plug-in chooses for itself.
pub fn needs_host_gpu(desc: &PropSet) -> bool {
    gpu_only(&[desc])
        // CUDA with host streams: built for host CUDA images (Dehancer's CUDA build runs its kernels
        // on CPU images' pointers, fails, and leaves the process's CUDA unusable).
        || (supports(desc, IE_CUDA_RENDER_SUPPORTED) && supports(desc, IE_CUDA_STREAM_SUPPORTED))
        || [IE_CUDA_RENDER_SUPPORTED, IE_METAL_RENDER_SUPPORTED, IE_OPENCL_RENDER_SUPPORTED, IE_OPENGL_RENDER_SUPPORTED]
            .iter()
            .any(|p| desc.str(p).as_deref() == Some("needed"))
}

/// A GPU driver this machine has, found without loading it (Windows system folder).
// shortcut: Windows only (CUDA, OpenCL); elsewhere "off" advertises nothing until a plug-in needs it.
fn driver_present(dll: &str) -> bool {
    cfg!(windows) && std::env::var_os("SystemRoot").is_some_and(|r| PathBuf::from(r).join("System32").join(dll).is_file())
}

/// Load `name`, and the function `sym` from it.
fn sym<T: Copy>(lib: &libloading::Library, name: &[u8]) -> Option<T> {
    // SAFETY: each caller names a driver function together with its documented signature.
    unsafe { lib.get::<T>(name).ok().map(|s| *s) }
}

fn open_cuda() -> Option<Cuda> {
    let path = if cfg!(windows) { "nvcuda.dll" } else { "libcuda.so.1" };
    // SAFETY: loading the NVIDIA driver library runs its initialisers, as any CUDA program does.
    let lib = unsafe { libloading::Library::new(path) }.ok()?;
    let init: unsafe extern "system" fn(u32) -> CuResult = sym(&lib, b"cuInit\0")?;
    let device_get: unsafe extern "system" fn(*mut i32, i32) -> CuResult = sym(&lib, b"cuDeviceGet\0")?;
    let retain: unsafe extern "system" fn(*mut usize, i32) -> CuResult = sym(&lib, b"cuDevicePrimaryCtxRetain\0")?;
    let (mut dev, mut ctx) = (0i32, 0usize);
    // SAFETY: CUDA driver API calls with valid out-pointers; the primary context is the one the
    // CUDA runtime (which plug-ins use) shares.
    let ok = unsafe { init(0) == 0 && device_get(&mut dev, 0) == 0 && retain(&mut ctx, dev) == 0 };
    if !ok || ctx == 0 {
        return None;
    }
    let ctx_set_current: unsafe extern "system" fn(usize) -> CuResult = sym(&lib, b"cuCtxSetCurrent\0")?;
    let stream_create: unsafe extern "system" fn(*mut usize, u32) -> CuResult = sym(&lib, b"cuStreamCreate\0")?;
    let mut stream = 0usize;
    // SAFETY: the retained context is made current on this thread, then a stream (flags 0) is made in it.
    let ok = unsafe { ctx_set_current(ctx) == 0 && stream_create(&mut stream, 0) == 0 };
    if !ok {
        stream = 0; // plug-ins then use the default stream
    }
    Some(Cuda {
        ctx,
        stream,
        ctx_set_current,
        ctx_synchronize: sym(&lib, b"cuCtxSynchronize\0")?,
        mem_alloc: sym(&lib, b"cuMemAlloc_v2\0")?,
        mem_free: sym(&lib, b"cuMemFree_v2\0")?,
        htod: sym(&lib, b"cuMemcpyHtoD_v2\0")?,
        dtoh: sym(&lib, b"cuMemcpyDtoH_v2\0")?,
        _lib: lib,
    })
}

const CL_DEVICE_TYPE_GPU: u64 = 1 << 2;
const CL_DEVICE_NAME: u32 = 0x102B;
const CL_DEVICE_HOST_UNIFIED_MEMORY: u32 = 0x1035;
const CL_MEM_READ_WRITE: u64 = 1;

/// The OpenCL GPU to use: a discrete one first (unless `integrated_only`), then an integrated one.
fn open_opencl(integrated_only: bool) -> Option<OpenCl> {
    let path = if cfg!(windows) { "OpenCL.dll" } else { "libOpenCL.so.1" };
    // SAFETY: loading the OpenCL loader library, as any OpenCL program does.
    let lib = unsafe { libloading::Library::new(path) }.ok()?;
    let platforms: unsafe extern "system" fn(u32, *mut usize, *mut u32) -> ClInt = sym(&lib, b"clGetPlatformIDs\0")?;
    let devices: unsafe extern "system" fn(usize, u64, u32, *mut usize, *mut u32) -> ClInt = sym(&lib, b"clGetDeviceIDs\0")?;
    let info: unsafe extern "system" fn(usize, u32, usize, *mut c_void, *mut usize) -> ClInt = sym(&lib, b"clGetDeviceInfo\0")?;
    let create_context: unsafe extern "system" fn(*const isize, u32, *const usize, *const c_void, *mut c_void, *mut ClInt) -> usize =
        sym(&lib, b"clCreateContext\0")?;
    let create_queue: unsafe extern "system" fn(usize, usize, u64, *mut ClInt) -> usize = sym(&lib, b"clCreateCommandQueue\0")?;

    let mut found: Vec<(bool, usize, String)> = vec![];
    // SAFETY: OpenCL queries with buffers of the sizes passed.
    unsafe {
        let mut n = 0u32;
        if platforms(0, std::ptr::null_mut(), &mut n) != 0 || n == 0 {
            return None;
        }
        let mut ps = vec![0usize; n as usize];
        if platforms(n, ps.as_mut_ptr(), std::ptr::null_mut()) != 0 {
            return None;
        }
        for p in ps {
            let mut m = 0u32;
            if devices(p, CL_DEVICE_TYPE_GPU, 0, std::ptr::null_mut(), &mut m) != 0 || m == 0 {
                continue;
            }
            let mut ds = vec![0usize; m as usize];
            if devices(p, CL_DEVICE_TYPE_GPU, m, ds.as_mut_ptr(), std::ptr::null_mut()) != 0 {
                continue;
            }
            for d in ds {
                let mut unified = 0u32;
                let _ = info(d, CL_DEVICE_HOST_UNIFIED_MEMORY, 4, (&mut unified as *mut u32).cast(), std::ptr::null_mut());
                let mut name = [0u8; 256];
                let _ = info(d, CL_DEVICE_NAME, name.len(), name.as_mut_ptr().cast(), std::ptr::null_mut());
                let name = String::from_utf8_lossy(name.split(|b| *b == 0).next().unwrap_or_default()).trim().to_string();
                found.push((unified != 0, d, name));
            }
        }
    }
    // Discrete GPUs (no unified memory) sort first.
    found.retain(|(integrated, _, _)| *integrated || !integrated_only);
    found.sort_by_key(|(integrated, _, _)| *integrated);
    let (integrated, device, name) = found.into_iter().next()?;
    let mut err = 0;
    // SAFETY: a context and in-order queue on one device found above.
    let context = unsafe { create_context(std::ptr::null(), 1, &device, std::ptr::null(), std::ptr::null_mut(), &mut err) };
    if err != 0 || context == 0 {
        return None;
    }
    let queue = unsafe { create_queue(context, device, 0, &mut err) };
    if err != 0 || queue == 0 {
        return None;
    }
    Some(OpenCl {
        queue,
        context,
        integrated,
        name,
        create_buffer: sym(&lib, b"clCreateBuffer\0")?,
        write: sym(&lib, b"clEnqueueWriteBuffer\0")?,
        read: sym(&lib, b"clEnqueueReadBuffer\0")?,
        release: sym(&lib, b"clReleaseMemObject\0")?,
        finish: sym(&lib, b"clFinish\0")?,
        _lib: lib,
    })
}

/// Host properties: which GPU APIs this machine offers plug-ins.
pub fn put_host_props(p: &PropSet) {
    let g = gpu();
    // Off: say what the machine has (unloaded), so a plug-in that needs the host's GPU still loads.
    let off = is_off();
    p.put_str(IE_CUDA_RENDER_SUPPORTED, if g.cuda.is_some() || (off && driver_present("nvcuda.dll")) { "true" } else { "false" });
    p.put_str(IE_OPENCL_RENDER_SUPPORTED, if g.opencl.is_some() || (off && driver_present("OpenCL.dll")) { "true" } else { "false" });
    // Plug-ins read this OFX 1.5 host property to decide on OpenCL (BCC does); same answer.
    p.put_str(IE_OPENCL_SUPPORTED, if g.opencl.is_some() || (off && driver_present("OpenCL.dll")) { "true" } else { "false" });
    p.put_str(IE_OPENGL_RENDER_SUPPORTED, if g.opengl { "true" } else { "false" });
    p.put_str(IE_METAL_RENDER_SUPPORTED, if g.metal { "true" } else { "false" });
    p.put_str(IE_CUDA_STREAM_SUPPORTED, if g.cuda.as_ref().is_some_and(|c| c.stream != 0) { "true" } else { "false" });
}

/// The plug-in (its instance first, else its descriptor) says it can't render with CPU images.
pub fn gpu_only(props: &[&PropSet]) -> bool {
    props.iter().find_map(|p| p.str(IE_CPU_RENDER_SUPPORTED)).as_deref() == Some("false")
}

fn supports(desc: &PropSet, prop: &str) -> bool {
    matches!(desc.str(prop).as_deref(), Some("true" | "needed"))
}

/// The GPU APIs to try for an effect described by `desc`, best first, skipping `failed` ones.
pub fn chain(desc: &PropSet, ofx_id: &str, failed: &[Api]) -> Vec<Api> {
    if off_list().lock().unwrap_or_else(PoisonError::into_inner).iter().any(|i| i == ofx_id) {
        log::debug!("openfx: {ofx_id} is kept on the CPU (a GPU render crashed the helper before)");
        return vec![];
    }
    let host_gpu_remembered = remembered(ofx_id).is_some_and(|m| m != "CPU");
    let g = if !is_off() {
        gpu()
    } else if needs_host_gpu(desc) || host_gpu_remembered {
        HOST_GPU.get_or_init(|| open("auto"))
    } else {
        log::debug!("openfx: {ofx_id}: GPU mode off and nothing remembered: CPU images");
        return vec![]; // off: the plug-in drives the GPU itself
    };
    let mut v = vec![];
    if g.cuda.is_some() && supports(desc, IE_CUDA_RENDER_SUPPORTED) {
        v.push(Api::Cuda);
    }
    if g.metal && supports(desc, IE_METAL_RENDER_SUPPORTED) {
        v.push(Api::Metal);
    }
    if g.opencl.is_some() && supports(desc, IE_OPENCL_RENDER_SUPPORTED) {
        v.push(Api::OpenCl);
    }
    if g.opengl && supports(desc, IE_OPENGL_RENDER_SUPPORTED) {
        v.push(Api::OpenGl);
    }
    v.retain(|a| !failed.contains(a));
    match remembered(ofx_id).as_deref() {
        // It worked only on CPU images last time: skip the GPU modes that failed then.
        Some("CPU") if !gpu_only(&[desc]) => v.clear(),
        Some(name) => {
            if let Some(i) = v.iter().position(|a| a.name() == name) {
                let a = v.remove(i);
                v.insert(0, a);
            }
        }
        None => {}
    }
    log::debug!(
        "openfx: {ofx_id} GPU chain {v:?} (declares CUDA {:?}, Metal {:?}, OpenCL {:?}, OpenCL images {:?}, OpenGL {:?})",
        desc.str(IE_CUDA_RENDER_SUPPORTED),
        desc.str(IE_METAL_RENDER_SUPPORTED),
        desc.str(IE_OPENCL_RENDER_SUPPORTED),
        desc.str(IE_OPENCL_SUPPORTED),
        desc.str(IE_OPENGL_RENDER_SUPPORTED)
    );
    v
}

/// Make CUDA usable on this thread (the plug-in renders here).
pub fn make_current(api: Api) {
    if let (Api::Cuda, Some(c)) = (api, &gpu().cuda) {
        // SAFETY: the retained primary context stays valid for the process.
        unsafe { (c.ctx_set_current)(c.ctx) };
    }
}

/// Wait for the GPU work a plug-in queued.
pub fn finish(api: Api) {
    let g = gpu();
    // SAFETY: plain synchronisation calls on live driver objects.
    match (api, &g.cuda, &g.opencl) {
        (Api::Cuda, Some(c), _) => unsafe {
            (c.ctx_synchronize)();
        },
        (Api::OpenCl, _, Some(c)) => unsafe {
            (c.finish)(c.queue);
        },
        (Api::Metal, _, _) => metal::wait(),
        _ => {}
    }
}

/// The values the render action gets for `api`.
pub fn put_render_args(p: &PropSet, api: Option<Api>) {
    p.put_int(IE_CUDA_ENABLED, i32::from(api == Some(Api::Cuda)));
    p.put_int(IE_OPENCL_ENABLED, i32::from(api == Some(Api::OpenCl)));
    p.put_int(IE_OPENGL_ENABLED, i32::from(api == Some(Api::OpenGl)));
    p.put_int(IE_METAL_ENABLED, i32::from(api == Some(Api::Metal)));
    if api == Some(Api::Metal) {
        p.put_ptr(IE_METAL_COMMAND_QUEUE, metal::queue());
    }
    if let (Some(Api::OpenCl), Some(c)) = (api, &gpu().opencl) {
        p.put_ptr(IE_OPENCL_COMMAND_QUEUE, c.queue);
    }
    if let (Some(Api::Cuda), Some(c)) = (api, &gpu().cuda) {
        p.put_ptr(IE_CUDA_STREAM, c.stream);
    }
}

/// A GPU copy of an image's bytes.
pub struct DevBuf {
    api: Api,
    /// A CUDA device pointer, an OpenCL `cl_mem` or a Metal `MTLBuffer`.
    pub handle: usize,
    bytes: usize,
}

impl DevBuf {
    /// Allocate and fill from `src`.
    pub fn upload(api: Api, src: &[u8]) -> Option<DevBuf> {
        let g = gpu();
        let bytes = src.len().max(1);
        // SAFETY: allocations of `bytes` and copies of `src.len()` bytes from a live slice; the
        // CUDA context is current on this thread (`make_current`).
        unsafe {
            match (api, &g.cuda, &g.opencl) {
                (Api::Cuda, Some(c), _) => {
                    let mut d = 0u64;
                    if (c.mem_alloc)(&mut d, bytes) != 0 {
                        return None;
                    }
                    let b = DevBuf { api, handle: d as usize, bytes };
                    ((c.htod)(d, src.as_ptr().cast(), src.len()) == 0).then_some(b)
                }
                (Api::OpenCl, _, Some(c)) => {
                    let mut err = 0;
                    let m = (c.create_buffer)(c.context, CL_MEM_READ_WRITE, bytes, std::ptr::null_mut(), &mut err);
                    if err != 0 || m == 0 {
                        return None;
                    }
                    let b = DevBuf { api, handle: m, bytes };
                    ((c.write)(c.queue, m, 1, 0, src.len(), src.as_ptr().cast(), 0, std::ptr::null(), std::ptr::null_mut()) == 0).then_some(b)
                }
                (Api::Metal, _, _) => metal::upload(src).map(|handle| DevBuf { api, handle, bytes }),
                _ => None,
            }
        }
    }

    /// Copy the GPU bytes back into `dst` (after the plug-in's work has finished).
    pub fn download(&self, dst: &mut [u8]) -> bool {
        let g = gpu();
        let n = dst.len().min(self.bytes);
        finish(self.api);
        // SAFETY: copies of `n` bytes into a live slice of at least `n` bytes.
        unsafe {
            match (self.api, &g.cuda, &g.opencl) {
                (Api::Cuda, Some(c), _) => (c.dtoh)(dst.as_mut_ptr().cast(), self.handle as u64, n) == 0,
                (Api::OpenCl, _, Some(c)) => (c.read)(c.queue, self.handle, 1, 0, n, dst.as_mut_ptr().cast(), 0, std::ptr::null(), std::ptr::null_mut()) == 0,
                (Api::Metal, _, _) => metal::download(self.handle, &mut dst[..n]),
                _ => false,
            }
        }
    }
}

impl Drop for DevBuf {
    fn drop(&mut self) {
        let g = gpu();
        // SAFETY: the handle came from this API's allocation and is freed once.
        unsafe {
            match (self.api, &g.cuda, &g.opencl) {
                (Api::Cuda, Some(c), _) => {
                    (c.ctx_set_current)(c.ctx);
                    (c.mem_free)(self.handle as u64);
                }
                (Api::OpenCl, _, Some(c)) => {
                    (c.release)(self.handle);
                }
                (Api::Metal, _, _) => metal::release(self.handle),
                _ => {}
            }
        }
    }
}

// ---- Metal (macOS): the system default device and one command queue ----

#[cfg(target_os = "macos")]
mod metal {
    use std::ffi::{c_char, c_void};
    use std::sync::OnceLock;

    /// Objective-C object pointers and selectors.
    type Id = usize;

    struct Metal {
        _libs: [libloading::Library; 2],
        device: Id,
        queue: Id,
        /// `objc_msgSend`, cast to each call's exact signature before use.
        send: usize,
        sel: unsafe extern "C" fn(*const c_char) -> Id,
        pool_push: unsafe extern "C" fn() -> *mut c_void,
        pool_pop: unsafe extern "C" fn(*mut c_void),
    }

    // SAFETY: the device and queue are thread-safe Metal objects, retained for the process.
    unsafe impl Send for Metal {}
    unsafe impl Sync for Metal {}

    fn open() -> Option<Metal> {
        // SAFETY: system frameworks every macOS program may load.
        let mtl = unsafe { libloading::Library::new("/System/Library/Frameworks/Metal.framework/Metal") }.ok()?;
        // SAFETY: as above.
        let objc = unsafe { libloading::Library::new("/usr/lib/libobjc.A.dylib") }.ok()?;
        let create: unsafe extern "C" fn() -> Id = super::sym(&mtl, b"MTLCreateSystemDefaultDevice\0")?;
        let m = Metal {
            device: 0,
            queue: 0,
            // SAFETY: the address of objc_msgSend, only called through exact casts below.
            send: unsafe { objc.get::<unsafe extern "C" fn()>(b"objc_msgSend\0").ok().map(|s| *s as usize)? },
            sel: super::sym(&objc, b"sel_registerName\0")?,
            pool_push: super::sym(&objc, b"objc_autoreleasePoolPush\0")?,
            pool_pop: super::sym(&objc, b"objc_autoreleasePoolPop\0")?,
            _libs: [mtl, objc],
        };
        // SAFETY: MTLCreateSystemDefaultDevice returns a retained device or nil.
        let device = unsafe { create() };
        if device == 0 {
            return None;
        }
        let queue = m.call0(device, b"newCommandQueue\0");
        (queue != 0).then_some(Metal { device, queue, ..m })
    }

    impl Metal {
        fn sel(&self, name: &[u8]) -> Id {
            // SAFETY: a NUL-terminated selector name.
            unsafe { (self.sel)(name.as_ptr().cast()) }
        }
        /// `[obj name]` returning an object (or nothing).
        fn call0(&self, obj: Id, name: &[u8]) -> Id {
            // SAFETY: every selector used with this takes no arguments and returns an object or void.
            let f: unsafe extern "C" fn(Id, Id) -> Id = unsafe { std::mem::transmute(self.send) };
            unsafe { f(obj, self.sel(name)) }
        }
    }

    fn metal() -> Option<&'static Metal> {
        static M: OnceLock<Option<Metal>> = OnceLock::new();
        M.get_or_init(open).as_ref()
    }

    pub fn available() -> bool {
        metal().is_some()
    }

    pub fn queue() -> usize {
        metal().map_or(0, |m| m.queue)
    }

    /// A shared-storage buffer holding `src`.
    pub fn upload(src: &[u8]) -> Option<usize> {
        let m = metal()?;
        // SAFETY: -[MTLDevice newBufferWithBytes:length:options:] copies `src.len()` bytes from a
        // live slice; options 0 = shared storage (CPU-visible), returns a retained buffer or nil.
        let f: unsafe extern "C" fn(Id, Id, *const c_void, usize, usize) -> Id = unsafe { std::mem::transmute(m.send) };
        let b = unsafe { f(m.device, m.sel(b"newBufferWithBytes:length:options:\0"), src.as_ptr().cast(), src.len().max(1), 0) };
        (b != 0).then_some(b)
    }

    /// Wait for the work queued so far: a command buffer committed after it, waited on.
    pub fn wait() {
        let Some(m) = metal() else { return };
        // SAFETY: the queue is serial, so this empty command buffer completes after the plug-in's;
        // it is autoreleased, hence the pool.
        unsafe {
            let pool = (m.pool_push)();
            let cb = m.call0(m.queue, b"commandBuffer\0");
            if cb != 0 {
                m.call0(cb, b"commit\0");
                m.call0(cb, b"waitUntilCompleted\0");
            }
            (m.pool_pop)(pool);
        }
    }

    /// Copy a buffer's bytes into `dst` (shared storage: its contents are CPU memory).
    pub fn download(buf: usize, dst: &mut [u8]) -> bool {
        let Some(m) = metal() else { return false };
        wait();
        let p = m.call0(buf, b"contents\0") as *const u8;
        if p.is_null() {
            return false;
        }
        // SAFETY: the buffer holds at least `dst.len()` bytes (the caller clamps to its size), and
        // the GPU work writing it has completed.
        unsafe { std::ptr::copy_nonoverlapping(p, dst.as_mut_ptr(), dst.len()) };
        true
    }

    pub fn release(buf: usize) {
        if let Some(m) = metal() {
            m.call0(buf, b"release\0");
        }
    }
}

#[cfg(not(target_os = "macos"))]
mod metal {
    pub fn available() -> bool {
        false
    }
    pub fn queue() -> usize {
        0
    }
    pub fn upload(_src: &[u8]) -> Option<usize> {
        None
    }
    pub fn wait() {}
    pub fn download(_buf: usize, _dst: &mut [u8]) -> bool {
        false
    }
    pub fn release(_buf: usize) {}
}

// ---- OpenGL: a hidden window's context, shared by every render (one at a time) ----

pub use gl::{gl_end, gl_free, gl_input, gl_out_tex, gl_start};

#[cfg(windows)]
mod gl {
    use std::cell::RefCell;
    use std::ffi::{c_char, c_void};
    use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};

    use crate::clips::{ClipImage, Comps, Depth};

    const TEXTURE_2D: u32 = 0x0DE1;
    const UNPACK_ALIGNMENT: u32 = 0x0CF5;
    const PACK_ALIGNMENT: u32 = 0x0D05;
    const MIN_FILTER: u32 = 0x2801;
    const MAG_FILTER: u32 = 0x2800;
    const NEAREST: i32 = 0x2600;
    const FRAMEBUFFER: u32 = 0x8D40;
    const COLOR_ATTACHMENT0: u32 = 0x8CE0;
    const FRAMEBUFFER_COMPLETE: u32 = 0x8CD5;
    const RENDERER: u32 = 0x1F01;

    /// `PIXELFORMATDESCRIPTOR` (40 bytes).
    #[repr(C)]
    #[derive(Default)]
    struct Pfd {
        size: u16,
        version: u16,
        flags: u32,
        pixel_type: u8,
        color_bits: u8,
        rest: [u8; 18],
        layer_mask: u32,
        visible_mask: u32,
        damage_mask: u32,
    }

    type GenFn = unsafe extern "system" fn(i32, *mut u32);
    type DelFn = unsafe extern "system" fn(i32, *const u32);

    struct Gl {
        _libs: [libloading::Library; 3],
        dc: usize,
        ctx: usize,
        make_current: unsafe extern "system" fn(usize, usize) -> i32,
        gen_textures: GenFn,
        delete_textures: DelFn,
        bind_texture: unsafe extern "system" fn(u32, u32),
        tex_image_2d: unsafe extern "system" fn(u32, i32, i32, i32, i32, i32, u32, u32, *const c_void),
        tex_parameteri: unsafe extern "system" fn(u32, u32, i32),
        pixel_storei: unsafe extern "system" fn(u32, i32),
        get_tex_image: unsafe extern "system" fn(u32, i32, u32, u32, *mut c_void),
        finish: unsafe extern "system" fn(),
        viewport: unsafe extern "system" fn(i32, i32, i32, i32),
        gen_framebuffers: GenFn,
        delete_framebuffers: DelFn,
        bind_framebuffer: unsafe extern "system" fn(u32, u32),
        framebuffer_texture_2d: unsafe extern "system" fn(u32, u32, u32, u32, i32),
        check_framebuffer_status: unsafe extern "system" fn(u32) -> u32,
    }

    // SAFETY: the context is only made current while `LOCK` is held (one render at a time).
    unsafe impl Send for Gl {}
    unsafe impl Sync for Gl {}

    static LOCK: Mutex<()> = Mutex::new(());

    fn lib(name: &str) -> Option<libloading::Library> {
        // SAFETY: system libraries every Windows program may load.
        unsafe { libloading::Library::new(name) }.ok()
    }

    fn open() -> Option<Gl> {
        let (user, gdi, ogl) = (lib("user32.dll")?, lib("gdi32.dll")?, lib("opengl32.dll")?);
        type CreateWindow = unsafe extern "system" fn(u32, *const u16, *const u16, u32, i32, i32, i32, i32, usize, usize, usize, *mut c_void) -> usize;
        let create_window: CreateWindow = super::sym(&user, b"CreateWindowExW\0")?;
        let get_dc: unsafe extern "system" fn(usize) -> usize = super::sym(&user, b"GetDC\0")?;
        let choose: unsafe extern "system" fn(usize, *const Pfd) -> i32 = super::sym(&gdi, b"ChoosePixelFormat\0")?;
        let set: unsafe extern "system" fn(usize, i32, *const Pfd) -> i32 = super::sym(&gdi, b"SetPixelFormat\0")?;
        let create_ctx: unsafe extern "system" fn(usize) -> usize = super::sym(&ogl, b"wglCreateContext\0")?;
        let make_current: unsafe extern "system" fn(usize, usize) -> i32 = super::sym(&ogl, b"wglMakeCurrent\0")?;
        let proc_addr: unsafe extern "system" fn(*const c_char) -> usize = super::sym(&ogl, b"wglGetProcAddress\0")?;
        let get_string: unsafe extern "system" fn(u32) -> *const c_char = super::sym(&ogl, b"glGetString\0")?;
        let class: Vec<u16> = "STATIC\0".encode_utf16().collect();
        // Draw to window | support OpenGL | double buffer; RGBA, 32-bit colour.
        let pfd = Pfd { size: std::mem::size_of::<Pfd>() as u16, version: 1, flags: 0x4 | 0x20 | 0x1, pixel_type: 0, color_bits: 32, ..Default::default() };
        // SAFETY: Win32 / WGL calls with valid arguments; the window is never shown.
        let (dc, ctx) = unsafe {
            let hwnd = create_window(0, class.as_ptr(), class.as_ptr(), 0, 0, 0, 16, 16, 0, 0, 0, std::ptr::null_mut());
            let dc = if hwnd == 0 { 0 } else { get_dc(hwnd) };
            let format = if dc == 0 { 0 } else { choose(dc, &pfd) };
            if format == 0 || set(dc, format, &pfd) == 0 {
                return None;
            }
            let ctx = create_ctx(dc);
            if ctx == 0 || make_current(dc, ctx) == 0 {
                return None;
            }
            (dc, ctx)
        };
        // Framebuffer functions resolve only with a context current.
        let ext = |name: &[u8]| -> Option<usize> {
            // SAFETY: a NUL-terminated name, with the context current.
            let p = unsafe { proc_addr(name.as_ptr().cast()) };
            (p > 3 && p != usize::MAX).then_some(p)
        };
        let fbo = (
            ext(b"glGenFramebuffers\0"),
            ext(b"glDeleteFramebuffers\0"),
            ext(b"glBindFramebuffer\0"),
            ext(b"glFramebufferTexture2D\0"),
            ext(b"glCheckFramebufferStatus\0"),
        );
        // SAFETY: as above; the name string is static driver data.
        let renderer = unsafe {
            let r = get_string(RENDERER);
            let name = if r.is_null() { String::new() } else { std::ffi::CStr::from_ptr(r).to_string_lossy().into_owned() };
            make_current(0, 0);
            name
        };
        let (Some(gen_fb), Some(del_fb), Some(bind_fb), Some(fb_tex), Some(fb_status)) = fbo else { return None };
        log::info!("openfx: OpenGL on {renderer}");
        // SAFETY: each address is the named GL function, whose signature the field type spells.
        let (gen_framebuffers, delete_framebuffers, bind_framebuffer, framebuffer_texture_2d, check_framebuffer_status) = unsafe {
            (
                std::mem::transmute::<usize, GenFn>(gen_fb),
                std::mem::transmute::<usize, DelFn>(del_fb),
                std::mem::transmute::<usize, unsafe extern "system" fn(u32, u32)>(bind_fb),
                std::mem::transmute::<usize, unsafe extern "system" fn(u32, u32, u32, u32, i32)>(fb_tex),
                std::mem::transmute::<usize, unsafe extern "system" fn(u32) -> u32>(fb_status),
            )
        };
        Some(Gl {
            dc,
            ctx,
            make_current,
            gen_textures: super::sym(&ogl, b"glGenTextures\0")?,
            delete_textures: super::sym(&ogl, b"glDeleteTextures\0")?,
            bind_texture: super::sym(&ogl, b"glBindTexture\0")?,
            tex_image_2d: super::sym(&ogl, b"glTexImage2D\0")?,
            tex_parameteri: super::sym(&ogl, b"glTexParameteri\0")?,
            pixel_storei: super::sym(&ogl, b"glPixelStorei\0")?,
            get_tex_image: super::sym(&ogl, b"glGetTexImage\0")?,
            finish: super::sym(&ogl, b"glFinish\0")?,
            viewport: super::sym(&ogl, b"glViewport\0")?,
            gen_framebuffers,
            delete_framebuffers,
            bind_framebuffer,
            framebuffer_texture_2d,
            check_framebuffer_status,
            _libs: [user, gdi, ogl],
        })
    }

    fn gl() -> Option<&'static Gl> {
        static G: OnceLock<Option<Gl>> = OnceLock::new();
        G.get_or_init(|| {
            let _l = LOCK.lock().unwrap_or_else(PoisonError::into_inner);
            open()
        })
        .as_ref()
    }

    pub fn available() -> bool {
        gl().is_some()
    }

    /// (internal format, format, type) of an image's pixels.
    fn formats(depth: Depth, comps: Comps) -> Option<(i32, u32, u32)> {
        let ty = match depth {
            Depth::Byte => 0x1401,
            Depth::Short => 0x1403,
            Depth::Float => 0x1406,
        };
        // shortcut: alpha-only images get no texture (that render falls back to the CPU); add GL_ALPHA if a plug-in needs it.
        let (format, internal) = match (comps, depth) {
            (Comps::Rgba, Depth::Byte) => (0x1908, 0x8058),
            (Comps::Rgba, Depth::Short) => (0x1908, 0x805B),
            (Comps::Rgba, Depth::Float) => (0x1908, 0x8814),
            (Comps::Rgb, Depth::Byte) => (0x1907, 0x8051),
            (Comps::Rgb, Depth::Short) => (0x1907, 0x8054),
            (Comps::Rgb, Depth::Float) => (0x1907, 0x8815),
            (Comps::Alpha, _) => return None,
        };
        Some((internal, format, ty))
    }

    /// An OpenGL render in progress: the context is current on this thread and the output texture
    /// is attached to the bound framebuffer. Dropping it releases everything.
    struct GlRender {
        g: &'static Gl,
        _lock: MutexGuard<'static, ()>,
        fbo: u32,
        out_tex: u32,
        out: Arc<ClipImage>,
        /// Input textures the plug-in has not freed yet.
        inputs: Vec<u32>,
    }

    thread_local! {
        /// The OpenGL render running on this thread (the context is current here only).
        static CURRENT: RefCell<Option<GlRender>> = const { RefCell::new(None) };
    }

    /// Start an OpenGL render into `out` on this thread; false when OpenGL can't be set up.
    pub fn gl_start(out: &Arc<ClipImage>) -> bool {
        let Some(r) = gl_begin(out) else { return false };
        CURRENT.with(|c| *c.borrow_mut() = Some(r));
        true
    }

    /// Upload an input image for the render running on this thread.
    pub fn gl_input(img: &ClipImage) -> Option<u32> {
        CURRENT.with(|c| c.borrow_mut().as_mut()?.input(img))
    }

    pub fn gl_free(tex: u32) {
        CURRENT.with(|c| {
            if let Some(r) = c.borrow_mut().as_mut() {
                r.free(tex);
            }
        });
    }

    /// The output texture of the render running on this thread.
    pub fn gl_out_tex() -> Option<u32> {
        CURRENT.with(|c| c.borrow().as_ref().map(|r| r.out_tex))
    }

    /// End this thread's OpenGL render, copying the output back when `ok`.
    pub fn gl_end(ok: bool) {
        CURRENT.with(|c| {
            if let Some(r) = c.borrow_mut().take()
                && ok
            {
                r.finish();
            }
        });
    }

    fn gl_begin(out: &Arc<ClipImage>) -> Option<GlRender> {
        let g = gl()?;
        let lock = LOCK.lock().unwrap_or_else(PoisonError::into_inner);
        // SAFETY: the context is made current on this thread while `LOCK` is held.
        if unsafe { (g.make_current)(g.dc, g.ctx) } == 0 {
            return None;
        }
        let mut r = GlRender { g, _lock: lock, fbo: 0, out_tex: 0, out: out.clone(), inputs: vec![] };
        r.out_tex = r.texture(out, false)?;
        // SAFETY: GL calls on the current context with handles made here.
        unsafe {
            (g.gen_framebuffers)(1, &mut r.fbo);
            (g.bind_framebuffer)(FRAMEBUFFER, r.fbo);
            (g.framebuffer_texture_2d)(FRAMEBUFFER, COLOR_ATTACHMENT0, TEXTURE_2D, r.out_tex, 0);
            if (g.check_framebuffer_status)(FRAMEBUFFER) != FRAMEBUFFER_COMPLETE {
                return None;
            }
            (g.viewport)(0, 0, out.width() as i32, out.height() as i32);
        }
        Some(r)
    }

    impl GlRender {
        /// A texture the size and format of `img`, holding its pixels when `fill`.
        fn texture(&mut self, img: &ClipImage, fill: bool) -> Option<u32> {
            let g = self.g;
            let (internal, format, ty) = formats(img.depth, img.comps)?;
            let mut tex = 0;
            // SAFETY: GL calls on the current context; the pixels are the image's whole buffer
            // (tightly packed rows), which nothing writes during the render.
            unsafe {
                (g.gen_textures)(1, &mut tex);
                (g.bind_texture)(TEXTURE_2D, tex);
                (g.tex_parameteri)(TEXTURE_2D, MIN_FILTER, NEAREST);
                (g.tex_parameteri)(TEXTURE_2D, MAG_FILTER, NEAREST);
                (g.pixel_storei)(UNPACK_ALIGNMENT, 1);
                let data = if fill { img.buf.ptr() as *const c_void } else { std::ptr::null() };
                (g.tex_image_2d)(TEXTURE_2D, 0, internal, img.width() as i32, img.height() as i32, 0, format, ty, data);
                (g.bind_texture)(TEXTURE_2D, 0);
            }
            Some(tex)
        }

        /// Upload an input image; the plug-in frees it with clipFreeTexture, or the render's end does.
        fn input(&mut self, img: &ClipImage) -> Option<u32> {
            let t = self.texture(img, true)?;
            self.inputs.push(t);
            Some(t)
        }

        fn free(&mut self, tex: u32) {
            if let Some(i) = self.inputs.iter().position(|t| *t == tex) {
                self.inputs.swap_remove(i);
                // SAFETY: a texture made by `input`, deleted once.
                unsafe { (self.g.delete_textures)(1, &tex) };
            }
        }

        /// The render succeeded: copy the output texture into the output image.
        fn finish(&self) {
            let g = self.g;
            let Some((_, format, ty)) = formats(self.out.depth, self.out.comps) else { return };
            // SAFETY: the plug-in's render returned; the read fills exactly the output buffer
            // (same size and format as the texture, 1-byte row alignment).
            unsafe {
                (g.finish)();
                (g.pixel_storei)(PACK_ALIGNMENT, 1);
                (g.bind_texture)(TEXTURE_2D, self.out_tex);
                (g.get_tex_image)(TEXTURE_2D, 0, format, ty, self.out.buf.ptr().cast());
                (g.bind_texture)(TEXTURE_2D, 0);
            }
        }
    }

    impl Drop for GlRender {
        fn drop(&mut self) {
            let g = self.g;
            // SAFETY: handles made during this render, deleted once; the context is released last.
            unsafe {
                (g.bind_framebuffer)(FRAMEBUFFER, 0);
                if self.fbo != 0 {
                    (g.delete_framebuffers)(1, &self.fbo);
                }
                for t in self.inputs.drain(..).chain([self.out_tex]).filter(|t| *t != 0) {
                    (g.delete_textures)(1, &t);
                }
                (g.make_current)(0, 0);
            }
        }
    }
}

// shortcut: OpenGL rendering is Windows only (WGL); add GLX / CGL contexts for Linux and macOS.
#[cfg(not(windows))]
mod gl {
    use std::sync::Arc;

    use crate::clips::ClipImage;

    pub fn available() -> bool {
        false
    }
    pub fn gl_start(_out: &Arc<ClipImage>) -> bool {
        false
    }
    pub fn gl_input(_img: &ClipImage) -> Option<u32> {
        None
    }
    pub fn gl_free(_tex: u32) {}
    pub fn gl_out_tex() -> Option<u32> {
        None
    }
    pub fn gl_end(_ok: bool) {}
}

// ---- The mode each effect last rendered on, in the effect cache file ----

/// `ofx_effect_cache_<helper>.json` (see the helper's `cache.rs`): its `gpu` map holds, per OFX id,
/// the GPU mode ("CUDA", "OpenCL", ...) or "CPU" the effect last rendered on after trying the GPU.
fn cache_file() -> Option<PathBuf> {
    state_file(&format!("ofx_effect_cache_{}.json", helper_name()))
}

fn read_cache() -> serde_json::Value {
    cache_file().and_then(|f| std::fs::read(f).ok()).and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_else(|| serde_json::json!({}))
}

fn modes() -> &'static Mutex<serde_json::Map<String, serde_json::Value>> {
    static M: OnceLock<Mutex<serde_json::Map<String, serde_json::Value>>> = OnceLock::new();
    M.get_or_init(|| {
        let m = read_cache()["gpu"].as_object().cloned().unwrap_or_default();
        log::debug!("openfx: remembered GPU modes from {:?}: {} effect(s)", cache_file(), m.len());
        Mutex::new(m)
    })
}

fn remembered(ofx_id: &str) -> Option<String> {
    modes().lock().unwrap_or_else(PoisonError::into_inner).get(ofx_id).and_then(|v| v.as_str()).map(String::from)
}

/// Save the mode `ofx_id` rendered on (`None` = CPU images), so the next session starts with it.
pub fn remember(ofx_id: &str, api: Option<Api>) {
    let name = api.map_or("CPU", Api::name);
    let mut m = modes().lock().unwrap_or_else(PoisonError::into_inner);
    if m.get(ofx_id).and_then(|v| v.as_str()) == Some(name) {
        return;
    }
    m.insert(ofx_id.to_string(), name.into());
    let Some(file) = cache_file() else { return };
    // shortcut: read-modify-write without a lock; a scan saving in the same instant may drop this
    // entry, which only costs one more try next session.
    let mut v = read_cache();
    if !v.is_object() {
        v = serde_json::json!({});
    }
    v["gpu"] = serde_json::Value::Object(m.clone());
    let tmp = file.with_extension(format!("{}.gpu.tmp", std::process::id()));
    if serde_json::to_vec(&v).is_ok_and(|b| std::fs::write(&tmp, b).is_ok()) && std::fs::rename(&tmp, &file).is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    log::info!("openfx: {ofx_id} renders on {name}; remembered for next time");
}

// ---- Effects kept on the CPU after a GPU render crashed the helper ----

fn state_file(name: &str) -> Option<PathBuf> {
    crate::blocklist::state_dir().map(|d| d.join(name))
}

fn off_list() -> &'static Mutex<Vec<String>> {
    static L: OnceLock<Mutex<Vec<String>>> = OnceLock::new();
    L.get_or_init(|| {
        let mut v: Vec<String> = state_file("ofx_gpu_off.txt")
            .and_then(|f| std::fs::read_to_string(f).ok())
            .unwrap_or_default()
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .map(String::from)
            .collect();
        // A trial marker left behind: that effect's GPU render ended the helper.
        if let Some(trial) = state_file(&format!("ofx_gpu_trial_{}.txt", helper_name()))
            && let Ok(id) = std::fs::read_to_string(&trial)
        {
            let id = id.trim().to_string();
            let _ = std::fs::remove_file(&trial);
            if !id.is_empty() && !v.contains(&id) {
                log::info!("openfx: {id} stopped the helper on the GPU; it renders on the CPU from now on");
                append_off(&id);
                v.push(id);
            }
        }
        Mutex::new(v)
    })
}

fn helper_name() -> String {
    std::env::current_exe().ok().and_then(|e| e.file_stem().map(|s| s.to_string_lossy().into_owned())).unwrap_or_default()
}

fn append_off(id: &str) {
    use std::io::Write;
    if let Some(f) = state_file("ofx_gpu_off.txt") {
        let _ = std::fs::OpenOptions::new().create(true).append(true).open(f).and_then(|mut f| writeln!(f, "{id}"));
    }
}

/// Mark the start of `ofx_id`'s first GPU render (cleared by [`trial_done`]): if the helper dies
/// in between, the next start keeps the effect on the CPU.
pub fn trial_start(ofx_id: &str) {
    let _ = off_list();
    if let Some(f) = state_file(&format!("ofx_gpu_trial_{}.txt", helper_name())) {
        let _ = std::fs::write(f, ofx_id);
    }
}

pub fn trial_done() {
    if let Some(f) = state_file(&format!("ofx_gpu_trial_{}.txt", helper_name())) {
        let _ = std::fs::remove_file(f);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_plugins_without_their_own_gpu_path_need_the_hosts_gpu() {
        let d = PropSet::new();
        assert!(!needs_host_gpu(&d)); // declares nothing: chooses itself
        d.put_str(IE_CUDA_RENDER_SUPPORTED, "true");
        assert!(!needs_host_gpu(&d)); // can also render on CPU images
        d.put_str(IE_OPENCL_RENDER_SUPPORTED, "needed");
        assert!(needs_host_gpu(&d));
        let c = PropSet::new();
        c.put_str(IE_CPU_RENDER_SUPPORTED, "false");
        assert!(needs_host_gpu(&c));
        let s = PropSet::new();
        s.put_str(IE_CUDA_RENDER_SUPPORTED, "true");
        s.put_str(IE_CUDA_STREAM_SUPPORTED, "true");
        assert!(needs_host_gpu(&s)); // CUDA with host streams: built for host CUDA images
    }

    #[test]
    fn the_instance_overrides_the_descriptor_on_cpu_rendering() {
        let (inst, desc) = (PropSet::new(), PropSet::new());
        assert!(!gpu_only(&[&inst, &desc]));
        desc.put_str(IE_CPU_RENDER_SUPPORTED, "false");
        assert!(gpu_only(&[&inst, &desc]));
        inst.put_str(IE_CPU_RENDER_SUPPORTED, "true");
        assert!(!gpu_only(&[&inst, &desc]));
    }

    #[test]
    fn effects_get_the_apis_they_support_in_order_without_failed_ones() {
        let desc = PropSet::new();
        desc.put_str(IE_CUDA_RENDER_SUPPORTED, "true");
        desc.put_str(IE_OPENCL_RENDER_SUPPORTED, "needed");
        // OpenCL "needed": the chain opens the drivers even with GPU mode off, so read them after.
        let got = chain(&desc, "test.effect", &[]);
        let g = gpu();
        let want: Vec<Api> = [(g.cuda.is_some(), Api::Cuda), (g.opencl.is_some(), Api::OpenCl)].into_iter().filter(|(on, _)| *on).map(|(_, a)| a).collect();
        assert_eq!(got, want);
        assert!(!chain(&desc, "test.effect", &[Api::Cuda, Api::OpenCl]).contains(&Api::Cuda));
        desc.put_str(IE_CUDA_RENDER_SUPPORTED, "false");
        assert!(!chain(&desc, "test.effect", &[]).contains(&Api::Cuda));
    }
}

//! An OpenFX (OFX 1.4) image-effect host for EffectCraft.
//!
//! This crate loads native OFX plug-in bundles (RE:Vision ReelSmart Motion Blur, Boris FX
//! Sapphire, the free OFX collections, ...) and registers every plug-in as an ordinary
//! EffectCraft effect through the plug-in API v2 (`effectcraft_effects::plugin`). It is a CPU
//! host: float premultiplied RGBA images (byte / short / RGB / alpha plug-ins are converted),
//! no GPU or OpenGL, no overlay interacts. See `docs/ofx.md` for usage and how it fits together.
//!
//! **This crate runs native plug-in code without a sandbox**, so it is only linked into the
//! OpenFX effect helper (`helpers/ofx`), a separate process EffectCraft talks to over the
//! external effect helper protocol: a crashing plug-in takes the helper down, not EffectCraft.
//! It needs `unsafe` to speak the C ABI, which is why it is outside the EffectCraft workspace; every host callback is wrapped in
//! `catch_unwind`, null-checks its pointers and validates handles by magic number. On wasm32 the
//! crate is empty.
//!
//! Modules: [`ffi`] (the C ABI), [`props`] (property sets), [`params`] (parameter storage and the
//! mapping to EffectCraft parameters), [`clips`] (clips, images and pixel conversion),
//! [`instance`] (effect handles, geometry, per-render context, actions), [`effect`] (the
//! `EffectPlugin` implementation), [`suites`] (the host suites), [`loader`] (bundle discovery
//! and registration) and [`blocklist`] (skips plug-ins that crashed the app while loading).

// Native code: nothing to host on the web build.
#![cfg(not(target_arch = "wasm32"))]
#![deny(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::unimplemented, clippy::todo, clippy::unreachable)]

pub mod blocklist;
pub mod clips;
pub mod effect;
pub mod ffi;
pub mod gpu;
pub mod instance;
pub mod loader;
pub mod params;
pub mod props;
pub mod suites;

use std::path::PathBuf;

pub use blocklist::set_state_dir;
pub use loader::{binaries_under, default_search_paths, load_path};

/// One OFX plug-in that was registered as an effect.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LoadedEffect {
    /// The EffectCraft effect id: the OFX identifier lower-cased (`ofx.` is prefixed if it
    /// would start with `ec.`).
    pub id: String,
    /// Display name (the plug-in's label).
    pub name: String,
    /// Effects & Presets category: the first component of the plug-in's grouping.
    pub category: String,
    /// The OFX plug-in identifier.
    pub ofx_id: String,
    /// The OFX context the effect runs in: `filter`, `general`, `transition` or `generator`.
    pub context: String,
    /// The bundle folder (or binary) it came from.
    pub bundle: String,
}

/// The outcome of [`load_path`].
#[derive(Clone, Debug, Default)]
pub struct LoadReport {
    pub loaded: Vec<LoadedEffect>,
    pub errors: Vec<String>,
}

/// Engine hook: [`load_path`] as `{"loaded": [{id, name, category, ofxId, context, bundle}], "errors": [...]}`.
/// `Err` only when nothing could be loaded and there were errors.
pub fn loader(path: &str) -> Result<serde_json::Value, String> {
    let report = load_path(&PathBuf::from(path));
    if report.loaded.is_empty() && !report.errors.is_empty() {
        return Err(report.errors.join("; "));
    }
    let loaded: Vec<serde_json::Value> = report
        .loaded
        .iter()
        .map(|e| serde_json::json!({"id": e.id, "name": e.name, "category": e.category, "ofxId": e.ofx_id, "context": e.context, "bundle": e.bundle}))
        .collect();
    Ok(serde_json::json!({"loaded": loaded, "errors": report.errors}))
}

/// Helper programs plug-ins start and leave running after the host quits (Boris FX Sapphire
/// pre-launches its preset browser on load).
#[cfg_attr(not(windows), allow(dead_code))]
const HELPERS: &[&str] = &["preset-browser.exe"];

/// Call when the app quits: stops the plug-in helper programs ([`HELPERS`]) this process started,
/// which would otherwise keep running (and keep a CLI's output pipe open). Only direct child
/// processes with those names are touched.
pub fn shutdown() {
    #[cfg(windows)]
    win::stop_children(HELPERS);
}

/// Call when the process starts: makes every program a plug-in starts here stop when this
/// process ends, even when it is killed or crashes ([`shutdown`] only runs on a clean exit).
pub fn stop_children_with_me() {
    #[cfg(windows)]
    win::kill_on_exit();
}

/// Call when the process starts: end this process when the one that started it ends, even while a
/// plug-in hangs it (a left-over helper running BCC makes new BCC helpers crash).
pub fn stop_with_parent() {
    #[cfg(windows)]
    win::stop_with_parent();
}

/// Whether physical memory is nearly used up (under a tenth of it free): work started now would
/// make the system swap to disk.
pub fn memory_low() -> bool {
    #[cfg(windows)]
    return win::memory_low();
    // shortcut: other systems never wait; read their free memory if the helper runs there at scale.
    #[cfg(not(windows))]
    false
}

/// Call when the process starts: a crash (an exception nothing handles) prints its code, where it
/// happened (module + offset) and the call stack to stderr, so a plug-in crash can be traced.
pub fn report_crashes() {
    #[cfg(windows)]
    win::report_crashes();
}

#[cfg(windows)]
mod win {

    /// See [`super::memory_low`].
    pub fn memory_low() -> bool {
        use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
        // SAFETY: a plain C struct; all zero is a valid value before the call fills it.
        let mut m: MEMORYSTATUSEX = unsafe { std::mem::zeroed() };
        m.dwLength = std::mem::size_of::<MEMORYSTATUSEX>() as u32;
        // SAFETY: fills the struct this function owns, its length set as the call requires.
        unsafe { GlobalMemoryStatusEx(&mut m) != 0 && m.ullAvailPhys < m.ullTotalPhys / 10 }
    }

    /// See [`super::report_crashes`].
    pub fn report_crashes() {
        use windows_sys::Win32::System::Diagnostics::Debug::AddVectoredExceptionHandler;
        use windows_sys::Win32::System::Diagnostics::Debug::SetUnhandledExceptionFilter;
        // SAFETY: installs a filter and a first-called handler that only read the exception they are given.
        unsafe {
            SetUnhandledExceptionFilter(Some(on_crash));
            // A plug-in may replace the filter with its own (BCC does), so access violations are also
            // reported as they happen: also ones a plug-in then handles itself, hence "first chance".
            AddVectoredExceptionHandler(1, Some(on_access_violation));
        }
        log_unloads();
    }

    #[repr(C)]
    struct UnicodeString {
        length: u16,
        maximum_length: u16,
        buffer: *const u16,
    }

    #[repr(C)]
    struct DllNotificationData {
        flags: u32,
        full_dll_name: *const UnicodeString,
        base_dll_name: *const UnicodeString,
        dll_base: usize,
        size_of_image: u32,
    }

    type DllNotification = unsafe extern "system" fn(u32, *const DllNotificationData, *mut core::ffi::c_void);
    type Register = unsafe extern "system" fn(u32, DllNotification, *mut core::ffi::c_void, *mut *mut core::ffi::c_void) -> i32;

    /// Print every DLL unload (name, base, size): a crash "executing" an address in no module is
    /// then matched to the DLL that was unloaded from there.
    fn log_unloads() {
        use windows_sys::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};
        let ntdll: Vec<u16> = "ntdll.dll\0".encode_utf16().collect();
        // SAFETY: ntdll is always loaded; LdrRegisterDllNotification has the signature `Register`
        // (documented on MSDN); the cookie is kept for the life of the process.
        unsafe {
            let Some(f) = GetProcAddress(GetModuleHandleW(ntdll.as_ptr()), c"LdrRegisterDllNotification".as_ptr().cast()) else {
                return;
            };
            let register: Register = std::mem::transmute(f);
            let mut cookie = std::ptr::null_mut();
            register(0, on_dll, std::ptr::null_mut(), &mut cookie);
        }
    }

    unsafe extern "system" fn on_dll(reason: u32, data: *const DllNotificationData, _: *mut core::ffi::c_void) {
        use std::io::Write;
        const UNLOADED: u32 = 2;
        if reason != UNLOADED {
            return;
        }
        // SAFETY: the loader passes valid data whose name buffer holds `length` bytes.
        unsafe {
            let Some(d) = data.as_ref() else { return };
            let name = d
                .full_dll_name
                .as_ref()
                .filter(|n| !n.buffer.is_null())
                .map_or(String::new(), |n| String::from_utf16_lossy(std::slice::from_raw_parts(n.buffer, usize::from(n.length / 2))));
            let _ = writeln!(std::io::stderr(), "dll unloaded: {name} at {:#x}..{:#x}", d.dll_base, d.dll_base + d.size_of_image as usize);
        }
    }

    unsafe extern "system" fn on_access_violation(info: *mut windows_sys::Win32::System::Diagnostics::Debug::EXCEPTION_POINTERS) -> i32 {
        use std::sync::atomic::{AtomicU32, Ordering};
        use windows_sys::Win32::Foundation::EXCEPTION_ACCESS_VIOLATION;
        static REPORTED: AtomicU32 = AtomicU32::new(0);
        // SAFETY: Windows passes valid exception pointers.
        let av = unsafe { info.as_ref().and_then(|i| i.ExceptionRecord.as_ref()) }.is_some_and(|r| r.ExceptionCode == EXCEPTION_ACCESS_VIOLATION);
        if av && REPORTED.fetch_add(1, Ordering::Relaxed) < 5 {
            // SAFETY: as above.
            unsafe { report(info, "access violation (first chance):") };
        }
        0 // EXCEPTION_CONTINUE_SEARCH: handled exactly as without this handler
    }

    unsafe extern "system" fn on_crash(info: *const windows_sys::Win32::System::Diagnostics::Debug::EXCEPTION_POINTERS) -> i32 {
        // SAFETY: Windows passes the filter valid exception pointers.
        unsafe { report(info, "crash:") };
        0 // EXCEPTION_CONTINUE_SEARCH: the process still ends as it did
    }

    /// Print the exception code, where it happened and the call stack to stderr.
    unsafe fn report(info: *const windows_sys::Win32::System::Diagnostics::Debug::EXCEPTION_POINTERS, label: &str) {
        use std::io::Write;
        use windows_sys::Win32::Foundation::EXCEPTION_ACCESS_VIOLATION;
        use windows_sys::Win32::System::Diagnostics::Debug::RtlCaptureStackBackTrace;
        let mut out = String::from(label);
        // SAFETY: Windows passes the filter valid exception pointers; the frame buffer is sized as given.
        unsafe {
            if let Some(rec) = info.as_ref().and_then(|i| i.ExceptionRecord.as_ref()) {
                out += &format!(" code {:#x} at {}", rec.ExceptionCode as u32, where_is(rec.ExceptionAddress as usize));
                if rec.ExceptionCode == EXCEPTION_ACCESS_VIOLATION && rec.NumberParameters >= 2 {
                    let kind = match rec.ExceptionInformation[0] {
                        0 => "reading",
                        1 => "writing",
                        _ => "executing",
                    };
                    out += &format!(", {kind} {:#x}", rec.ExceptionInformation[1]);
                }
            }
            // A jump into freed code leaves no usable frame chain: the caller's return address sits at the top of
            // the crashed thread's stack, so name every code address found there.
            #[cfg(target_arch = "x86_64")]
            if let Some(ctx) = info.as_ref().and_then(|i| i.ContextRecord.as_ref()) {
                let sp = ctx.Rsp as *const usize;
                for k in 0..16 {
                    let at = where_is(sp.add(k).read_unaligned());
                    if at.contains('+') {
                        out += &format!("\n  stack[{k}] {at}");
                    }
                }
            }
            let mut frames = [std::ptr::null_mut(); 48];
            let n = RtlCaptureStackBackTrace(0, frames.len() as u32, frames.as_mut_ptr(), std::ptr::null_mut());
            for f in frames.iter().take(n as usize) {
                out += &format!("\n  at {}", where_is(*f as usize));
            }
        }
        let _ = writeln!(std::io::stderr(), "{out}");
    }

    /// `module.dll+0x1234` for a code address.
    fn where_is(addr: usize) -> String {
        use windows_sys::Win32::Foundation::HMODULE;
        use windows_sys::Win32::System::LibraryLoader::{
            GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS, GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT, GetModuleFileNameW, GetModuleHandleExW,
        };
        let mut m: HMODULE = std::ptr::null_mut();
        let mut buf = [0u16; 260];
        // SAFETY: looks up the module holding `addr` without keeping a reference; the buffer is sized as given.
        let n = unsafe {
            if GetModuleHandleExW(GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS | GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT, addr as *const u16, &mut m) == 0 {
                return format!("{addr:#x}");
            }
            GetModuleFileNameW(m, buf.as_mut_ptr(), buf.len() as u32) as usize
        };
        let path = String::from_utf16_lossy(&buf[..n.min(buf.len())]);
        format!("{}+{:#x}", path.rsplit('\\').next().unwrap_or(""), addr.wrapping_sub(m as usize))
    }
    use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS};
    use windows_sys::Win32::System::Threading::{GetCurrentProcessId, OpenProcess, PROCESS_TERMINATE, TerminateProcess};

    /// Terminate this process's direct children whose executable is one of `names`, together with
    /// everything they started (packaged helpers relaunch themselves as a child).
    pub fn stop_children(names: &[&str]) {
        let procs = snapshot();
        // SAFETY: no arguments, no preconditions.
        let me = unsafe { GetCurrentProcessId() };
        let mut doomed: Vec<u32> = procs.iter().filter(|p| p.1 == me && names.iter().any(|n| p.2.eq_ignore_ascii_case(n))).map(|p| p.0).collect();
        let mut i = 0;
        while let Some(&pid) = doomed.get(i) {
            for p in procs.iter().filter(|p| p.1 == pid && p.0 != pid) {
                if !doomed.contains(&p.0) && doomed.len() < 256 {
                    doomed.push(p.0);
                }
            }
            i += 1;
        }
        for pid in doomed {
            // SAFETY: a handle opened for termination only, and closed.
            unsafe {
                let h = OpenProcess(PROCESS_TERMINATE, 0, pid);
                if !h.is_null() {
                    TerminateProcess(h, 0);
                    CloseHandle(h);
                }
            }
        }
    }

    /// Put this process in a job that ends its children with it. Programs that ask to break away
    /// (`CREATE_BREAKAWAY_FROM_JOB`) still may. The job handle is left open on purpose: it closes,
    /// and the job ends, when this process ends.
    pub fn kill_on_exit() {
        use windows_sys::Win32::System::JobObjects::{
            AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_BREAKAWAY_OK, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
            JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation, SetInformationJobObject,
        };
        use windows_sys::Win32::System::Threading::GetCurrentProcess;
        // SAFETY: plain Win32 calls; the limit struct is sized as the API requires.
        unsafe {
            let job = CreateJobObjectW(std::ptr::null(), std::ptr::null());
            if job.is_null() {
                return;
            }
            let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
            info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE | JOB_OBJECT_LIMIT_BREAKAWAY_OK;
            let ok = SetInformationJobObject(
                job,
                JobObjectExtendedLimitInformation,
                (&info as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast(),
                std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            ) != 0
                && AssignProcessToJobObject(job, GetCurrentProcess()) != 0;
            if !ok {
                log::debug!("openfx: no job object: children may outlive this process");
                CloseHandle(job);
            }
        }
    }

    /// (pid, parent pid, executable name) of every process.
    /// See [`super::stop_with_parent`].
    pub fn stop_with_parent() {
        use windows_sys::Win32::System::Threading::{GetCurrentProcess, INFINITE, OpenProcess, PROCESS_SYNCHRONIZE, WaitForSingleObject};
        // SAFETY: no arguments, no preconditions.
        let me = unsafe { GetCurrentProcessId() };
        let Some(parent) = snapshot().iter().find(|p| p.0 == me).map(|p| p.1) else { return };
        // SAFETY: waits on a handle this function opened and owns; ends only this process.
        let handle = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, 0, parent) };
        if handle.is_null() {
            return; // parent already gone or not ours to wait on
        }
        let handle = handle as usize; // raw handles are not Send
        // SAFETY: the handle stays open for the life of the process; TerminateProcess ends only this process.
        std::thread::spawn(move || unsafe {
            WaitForSingleObject(handle as _, INFINITE);
            TerminateProcess(GetCurrentProcess(), 0);
        });
    }

    fn snapshot() -> Vec<(u32, u32, String)> {
        let mut out = Vec::new();
        // SAFETY: plain Win32 calls on a process snapshot; the entry struct is sized as the API
        // requires and the snapshot handle is closed.
        unsafe {
            let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
            if snap == INVALID_HANDLE_VALUE {
                return out;
            }
            let mut e: PROCESSENTRY32W = std::mem::zeroed();
            e.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
            let mut more = Process32FirstW(snap, &mut e) != 0;
            while more {
                let len = e.szExeFile.iter().position(|&c| c == 0).unwrap_or(e.szExeFile.len());
                out.push((e.th32ProcessID, e.th32ParentProcessID, String::from_utf16_lossy(e.szExeFile.get(..len).unwrap_or_default())));
                more = Process32NextW(snap, &mut e) != 0;
            }
            CloseHandle(snap);
        }
        out
    }
}

//! The small suites: interact (overlays are unsupported), progress and timeline.

use std::ffi::c_char;

use crate::ffi::*;
use crate::instance::EffectObj;

extern "C" fn interact_swap_buffers(_h: Handle) -> OfxStatus {
    K_STAT_ERR_MISSING_HOST_FEATURE
}
extern "C" fn interact_redraw(_h: Handle) -> OfxStatus {
    K_STAT_ERR_MISSING_HOST_FEATURE
}
extern "C" fn interact_get_property_set(_h: Handle, props: *mut Handle) -> OfxStatus {
    if !props.is_null() {
        // SAFETY: valid out-pointer.
        unsafe { *props = std::ptr::null_mut() };
    }
    K_STAT_ERR_MISSING_HOST_FEATURE
}

/// Interact suite: every call reports a missing host feature (the host has no overlays).
pub static INTERACT: OfxInteractSuiteV1 = OfxInteractSuiteV1 { interact_swap_buffers, interact_redraw, interact_get_property_set };

extern "C" fn progress_start(_h: Handle, _message: *const c_char, _id: *const c_char) -> OfxStatus {
    K_STAT_OK
}
extern "C" fn progress_update(_h: Handle, _progress: f64) -> OfxStatus {
    // `kOfxStatReplyNo` would tell the plug-in to abort; renders are never cancelled this way.
    K_STAT_OK
}
extern "C" fn progress_end(_h: Handle) -> OfxStatus {
    K_STAT_OK
}

/// Progress suite (V1 and V2 share a layout): progress is accepted and ignored.
pub static PROGRESS: OfxProgressSuite = OfxProgressSuite { progress_start, progress_update, progress_end };

// OpenGL render suite: textures are given during OpenGL renders (see `gpu`).
use super::image_effect::{clip_free_texture, clip_load_texture};
extern "C" fn flush_resources() -> OfxStatus {
    K_STAT_OK
}
pub static OPENGL_RENDER: OfxOpenGLRenderSuiteV1 = OfxOpenGLRenderSuiteV1 { clip_load_texture, clip_free_texture, flush_resources };

extern "C" fn get_time(h: Handle, out: *mut f64) -> OfxStatus {
    guard(|| {
        if out.is_null() {
            return K_STAT_FAILED;
        }
        // SAFETY: effect handle from the plug-in.
        let t = unsafe { EffectObj::from_handle(h) }.and_then(EffectObj::current_render).map(|c| c.time_sec * c.fps).unwrap_or(0.0);
        unsafe { *out = t };
        K_STAT_OK
    })
}
extern "C" fn goto_time(_h: Handle, _t: f64) -> OfxStatus {
    K_STAT_OK
}
extern "C" fn get_time_bounds(h: Handle, first: *mut f64, last: *mut f64) -> OfxStatus {
    guard(|| {
        // The source's real frame range during a render, else a very long timeline.
        // SAFETY: effect handle from the plug-in.
        let (a, b) = unsafe { EffectObj::from_handle(h) }.and_then(EffectObj::current_render).and_then(|c| c.frame_range()).unwrap_or((0.0, 99999.0));
        // SAFETY: valid out-pointers when non-null.
        unsafe {
            if !first.is_null() {
                *first = a;
            }
            if !last.is_null() {
                *last = b;
            }
        }
        K_STAT_OK
    })
}

/// Timeline suite: the source's frame range during a render (else a fixed, very long timeline);
/// seeking is ignored.
pub static TIMELINE: OfxTimeLineSuiteV1 = OfxTimeLineSuiteV1 { get_time, goto_time, get_time_bounds };

thread_local! {
    /// On a thread handling a button press (the host's "UI thread"): the entry point and
    /// instance handle that a dialog request is answered with.
    static UI: std::cell::Cell<Option<(EntryPoint, usize)>> = const { std::cell::Cell::new(None) };
    /// While a dialog runs on this thread: its `user_data` and the instance that asked for it.
    static DIALOG_FOR: std::cell::Cell<Option<(usize, usize)>> = const { std::cell::Cell::new(None) };
}

/// Run `f` as the UI thread of the instance `handle` of `main`: dialogs it asks for open at once.
pub fn as_ui<R>(main: EntryPoint, handle: *const std::ffi::c_void, f: impl FnOnce() -> R) -> R {
    let prev = UI.with(|u| u.replace(Some((main, handle as usize))));
    let r = f();
    UI.with(|u| u.set(prev));
    r
}

/// The instance a dialog's `user_data` stands for, while that dialog runs on this thread.
pub fn dialog_instance(h: usize) -> Option<usize> {
    DIALOG_FOR.with(|d| d.get()).filter(|(ud, _)| *ud == h && h != 0).map(|(_, inst)| inst)
}

/// Sends `kOfxActionDialog` before returning, with `user_data` as the handle: Sapphire's Load
/// Preset hands over a pointer into its own stack frame (gone once the asking action returns),
/// reads it back as the action's handle and also asks the host for that handle's properties, so
/// during the dialog it stands for the instance. Outside a button press (mid-render) the request
/// is refused.
extern "C" fn request_dialog(user_data: *mut std::ffi::c_void) -> OfxStatus {
    let Some((main, handle)) = UI.with(|u| u.take()) else {
        log::debug!("openfx: dialog request outside a button press: refused");
        return K_STAT_FAILED;
    };
    log::debug!("openfx: dialog for {handle:#x} (user data {:p})", user_data);
    let a = std::ffi::CString::new(ACT_DIALOG).unwrap_or_default();
    let prev = DIALOG_FOR.with(|d| d.replace(Some((user_data as usize, handle))));
    // SAFETY: the plug-in's entry point, inside one of its own actions on this thread, with the
    // pointer it just gave passed back unread.
    let st = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| unsafe {
        main(a.as_ptr(), user_data as *const std::ffi::c_void, std::ptr::null_mut(), std::ptr::null_mut())
    }))
    .unwrap_or(K_STAT_ERR_FATAL);
    DIALOG_FOR.with(|d| d.set(prev));
    log::debug!("openfx: dialog returned status {st}");
    // The dialog is answered: a second request in the same action is answered again.
    UI.with(|u| u.set(Some((main, handle))));
    K_STAT_OK
}
extern "C" fn notify_redraw_pending() -> OfxStatus {
    K_STAT_REPLY_DEFAULT
}

/// Dialog suite: a request made during a button press is answered with `kOfxActionDialog` at
/// once, on the same thread (Sapphire's Load Preset opens its preset browser this way).
pub static DIALOG: OfxDialogSuiteV1 = OfxDialogSuiteV1 { request_dialog, notify_redraw_pending };

//! Installs the embedded Kestrel mark as the Windows window and taskbar icon.
//!
//! This module deliberately avoids `build.rs` and an `.rc` resource: GPUI embeds its own
//! Windows application manifest, so a second manifest resource collides with it at link time.
//! Release builds stamp `crates/app/assets/kestrel.ico` into the executable as icon resource
//! `#1` with `rcedit`, so the crisp multi-resolution frames are loaded straight from the
//! module first. Dev builds without that resource fall back to the PNG icons compiled in with
//! `include_bytes!` and decoded by Windows itself through `CreateIconFromResourceEx`.

use std::ffi::c_void;
use std::ptr;

use crate::icon_assets::{ICON_32_PNG, ICON_64_PNG};

/// `ICON_SMALL`: the icon shown in the window caption and taskbar preview header.
const ICON_SMALL: usize = 0;

/// `ICON_BIG`: the icon shown in the taskbar and Alt-Tab switcher.
const ICON_BIG: usize = 1;

/// `WM_SETICON`.
const WM_SETICON: u32 = 0x0080;

/// `GCLP_HICON` / `GCLP_HICONSM`: window-class icon slots read by DWM and shell previews.
const GCLP_HICON: i32 = -14;
const GCLP_HICONSM: i32 = -34;

/// System metric indices for small and large icon dimensions.
const SM_CXICON: i32 = 11;
const SM_CXSMICON: i32 = 49;

/// `IMAGE_ICON`: the resource type used by `LoadImageW` and `CopyImage`.
const IMAGE_ICON_TYPE: u32 = 1;

/// `LR_SHARED`: share the icon handle and do not destroy it.
const LR_SHARED: u32 = 0x8000;

/// `LR_COPYDELETEORG`: delete the original icon after `CopyImage` succeeds.
const LR_COPYDELETEORG: u32 = 0x8;

/// `IMAGE_ICON`, the `dwVer` value expected by `CreateIconFromResourceEx`.
const IMAGE_ICON_VER: u32 = 0x0003_0000;

/// An icon handle. Windows never hands these out as null on success.
type Hicon = *mut c_void;

/// A window handle.
type Hwnd = *mut c_void;

/// The native `LRESULT` type.
type LResult = isize;

#[link(name = "user32")]
unsafe extern "system" {
    fn CreateIconFromResourceEx(
        icon_bits: *const u8,
        icon_size: u32,
        is_icon: i32,
        version: u32,
        desired_width: i32,
        desired_height: i32,
        flags: u32,
    ) -> Hicon;
    fn LoadImageW(
        instance: *mut c_void,
        name: *const u16,
        image_type: u32,
        width: i32,
        height: i32,
        flags: u32,
    ) -> Hicon;
    fn CopyImage(image: *mut c_void, image_type: u32, width: i32, height: i32, flags: u32)
    -> Hicon;
    fn GetSystemMetrics(index: i32) -> i32;
    fn SendMessageW(window: Hwnd, message: u32, wparam: usize, lparam: LResult) -> LResult;
    fn SetClassLongPtrW(window: Hwnd, index: i32, new_long: isize) -> isize;
    fn EnumThreadWindows(
        thread_id: u32,
        callback: unsafe extern "system" fn(Hwnd, LResult) -> i32,
        lparam: LResult,
    ) -> i32;
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn GetCurrentThreadId() -> u32;
    fn GetModuleHandleW(module_name: *const u16) -> *mut c_void;
}

/// The decoded icons shared by every window on the thread.
struct Icons {
    small: Hicon,
    big: Hicon,
}

/// The state threaded through [`EnumThreadWindows`].
struct ApplyContext {
    icons: Icons,
    applied: usize,
}

/// Replaces the icon of every top-level window owned by the calling thread.
///
/// Call it on the UI thread right after the window is created. Windows copies neither the PNG
/// bytes nor the `HICON` handle, so the decoded icons stay alive for the process lifetime; the
/// application owns a single top-level window, which lives just as long.
pub fn apply_to_current_thread_windows() {
    let Some(icons) = create_icons() else {
        return;
    };

    let mut context = ApplyContext { icons, applied: 0 };
    // SAFETY: `GetCurrentThreadId` has no preconditions, `set_icon` matches the `WNDENUMPROC`
    // signature, and the context pointer outlives the synchronous enumeration that borrows it.
    unsafe {
        EnumThreadWindows(
            GetCurrentThreadId(),
            set_icon,
            ptr::addr_of_mut!(context) as LResult,
        );
    }

    if context.applied == 0 {
        tracing::debug!("no thread window was available for the Kestrel icon");
    }
}

/// Applies both icons to one window during the enumeration.
///
/// # Safety
///
/// `lparam` must be the live `*mut ApplyContext` passed to [`EnumThreadWindows`].
unsafe extern "system" fn set_icon(window: Hwnd, lparam: LResult) -> i32 {
    // SAFETY: the caller guarantees `lparam` points at the context for the duration of the call.
    let context = unsafe { &mut *(lparam as *mut ApplyContext) };
    // SAFETY: `window` is the handle Windows supplied for this enumeration and the icons belong
    // to this process. `WM_SETICON` neither takes ownership of nor frees them.
    unsafe {
        SendMessageW(
            window,
            WM_SETICON,
            ICON_SMALL,
            context.icons.small as LResult,
        );
        SendMessageW(window, WM_SETICON, ICON_BIG, context.icons.big as LResult);
        SetClassLongPtrW(window, GCLP_HICONSM, context.icons.small as isize);
        SetClassLongPtrW(window, GCLP_HICON, context.icons.big as isize);
    }
    context.applied += 1;
    1 // Keep enumerating.
}

fn create_icons() -> Option<Icons> {
    // SAFETY: `GetSystemMetrics` has no preconditions and returns 0 on error.
    let small_size = unsafe { GetSystemMetrics(SM_CXSMICON) }.max(16);
    let big_size = unsafe { GetSystemMetrics(SM_CXICON) }.max(32);
    let small =
        load_resource_icon(small_size).or_else(|| create_icon(ICON_32_PNG, 32, small_size))?;
    let big = load_resource_icon(big_size).or_else(|| create_icon(ICON_64_PNG, 64, big_size))?;
    Some(Icons { small, big })
}

/// Loads the executable's embedded `#1` icon resource at `size`.
///
/// Release builds embed `kestrel.ico` via `rcedit --set-icon`, so Windows can pick the best
/// matching frame itself. Dev builds have no icon resource and this returns `None`.
fn load_resource_icon(size: i32) -> Option<Hicon> {
    // SAFETY: `GetModuleHandleW(null)` returns the handle of the running executable and has no
    // preconditions. A null handle simply skips the resource path.
    let module = unsafe { GetModuleHandleW(ptr::null()) };
    if module.is_null() {
        return None;
    }
    // SAFETY: `module` is the live executable module, resource id 1 is passed as the
    // `MAKEINTRESOURCEW(1)` integer pointer, and `LR_SHARED` hands back a process-owned handle
    // that must not be freed.
    let icon = unsafe {
        LoadImageW(
            module,
            // MAKEINTRESOURCEW(1): resource IDs are integer-valued pointers.
            ptr::without_provenance::<u16>(1),
            IMAGE_ICON_TYPE,
            size,
            size,
            LR_SHARED,
        )
    };
    if icon.is_null() { None } else { Some(icon) }
}

/// Decodes an embedded PNG with Windows and scales it to `desired_size` when needed.
fn create_icon(png: &'static [u8], native_size: i32, desired_size: i32) -> Option<Hicon> {
    let length = u32::try_from(png.len()).ok()?;
    // SAFETY: the bytes live in the binary for the whole process and `length` describes them.
    // `CreateIconFromResourceEx` only reads the buffer; on Vista and later it decodes the PNG.
    // Zero desired dimensions tell Windows to keep the PNG's native size.
    let icon = unsafe {
        CreateIconFromResourceEx(
            png.as_ptr(),
            length,
            1, // fIcon: the resource is an icon rather than a cursor.
            IMAGE_ICON_VER,
            0,
            0,
            0, // LR_DEFAULTCOLOR
        )
    };
    if icon.is_null() {
        tracing::warn!(
            desired_size,
            "Windows could not decode the embedded Kestrel icon"
        );
        return None;
    }
    if desired_size == native_size {
        return Some(icon);
    }
    // SAFETY: `icon` is a valid icon handle and `LR_COPYDELETEORG` frees it only after a
    // successful copy. If the copy fails the original handle remains valid for the fallback.
    let resized = unsafe {
        CopyImage(
            icon,
            IMAGE_ICON_TYPE,
            desired_size,
            desired_size,
            LR_COPYDELETEORG,
        )
    };
    if resized.is_null() {
        Some(icon)
    } else {
        Some(resized)
    }
}

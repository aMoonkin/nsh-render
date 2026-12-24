//! PNG capture: the `NSH_RENDER_CAPTURE` window dump and the public
//! `capture` command.
//!
//! Two sources are used. A zero-copy frame's IOSurface is mapped and encoded
//! directly while the present call keeps it alive, so the captured pixels
//! are exactly the frame that was shown and no CPU copy of a normal frame
//! is ever made. AppKit's `bitmapImageRepForCachingDisplayInRect:` encodes
//! the view's own tree (the env-var dump and the fallback for a non-surface
//! frame).

use nsh_platform_macos::{
    objc2::runtime::AnyObject,
    objc2_app_kit::{NSBitmapImageFileType, NSBitmapImageRepPropertyKey, NSView},
    objc2_foundation::NSDictionary,
};

pub(crate) use nsh_render_apple::capture::{CapturedPng, capture_frame};

use crate::view::NativeRenderView;

/// The `NSH_RENDER_CAPTURE` dump: the window's content, written to `path`.
pub(crate) fn capture_window(view: &NativeRenderView, path: &std::path::Path) {
    let Some(window) = view.window() else {
        log::warn!("capture requested before the render view had a window");
        return;
    };
    let Some(root) = window.contentView() else {
        log::warn!("capture requested before the window had content");
        return;
    };
    match capture_nsview(&root) {
        Some(captured) => match std::fs::write(path, &captured.png) {
            Ok(()) => log::info!("wrote AppKit capture to {}", path.display()),
            Err(error) => log::warn!("cannot write {}: {error}", path.display()),
        },
        None => log::warn!("cannot encode the AppKit capture as PNG"),
    }
}

/// Encodes an AppKit view's displayed contents as PNG.
pub(crate) fn capture_nsview(target: &NSView) -> Option<CapturedPng> {
    let bounds = target.bounds();
    let rep = target.bitmapImageRepForCachingDisplayInRect(bounds)?;
    target.cacheDisplayInRect_toBitmapImageRep(bounds, &rep);
    let properties = NSDictionary::<NSBitmapImageRepPropertyKey, AnyObject>::new();
    // SAFETY: an empty property dictionary is valid for PNG encoding.
    let data =
        unsafe { rep.representationUsingType_properties(NSBitmapImageFileType::PNG, &properties) }?;
    Some(CapturedPng {
        width: rep.pixelsWide() as u32,
        height: rep.pixelsHigh() as u32,
        png: data.to_vec(),
    })
}

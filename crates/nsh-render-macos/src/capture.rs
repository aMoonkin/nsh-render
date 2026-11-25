//! The NSH_RENDER_CAPTURE window screenshot.

use nsh_platform_macos::{
    objc2::runtime::AnyObject,
    objc2_app_kit::{NSBitmapImageFileType, NSBitmapImageRepPropertyKey},
    objc2_foundation::NSDictionary,
};

use crate::view::NativeRenderView;

pub(crate) fn capture_window(view: &NativeRenderView, path: &std::path::Path) {
    let Some(window) = view.window() else {
        log::warn!("capture requested before the render view had a window");
        return;
    };
    let Some(root) = window.contentView() else {
        log::warn!("capture requested before the window had content");
        return;
    };
    let bounds = root.bounds();
    let Some(rep) = root.bitmapImageRepForCachingDisplayInRect(bounds) else {
        log::warn!("cannot allocate the AppKit capture bitmap");
        return;
    };
    root.cacheDisplayInRect_toBitmapImageRep(bounds, &rep);
    let properties = NSDictionary::<NSBitmapImageRepPropertyKey, AnyObject>::new();
    // SAFETY: an empty property dictionary is valid for PNG encoding.
    let data =
        unsafe { rep.representationUsingType_properties(NSBitmapImageFileType::PNG, &properties) };
    match data {
        Some(data) => match std::fs::write(path, data.to_vec()) {
            Ok(()) => log::info!("wrote AppKit capture to {}", path.display()),
            Err(error) => log::warn!("cannot write {}: {error}", path.display()),
        },
        None => log::warn!("cannot encode the AppKit capture as PNG"),
    }
}

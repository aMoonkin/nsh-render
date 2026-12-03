//! Creating the D3D11 shared resources a host target generation owns.
//!
//! A generation is a set of shared textures plus two shared fences. The
//! textures are created with the render-target and shader-resource bind flags
//! so the source's D3D12 device can render into them, and with the
//! `SHARED_NTHANDLE | SHARED` misc flags — the documented combination for
//! sharing a D3D11 resource with D3D12 through an NT handle.
//!
//! Every handle this module exports is owned by the caller (the generation
//! pool) and closed exactly once; [`close_handles`] and [`close_handle`] are
//! the only closers.

use nsh_platform_windows::windows::Win32::Foundation::{CloseHandle, GENERIC_ALL, HANDLE};
use nsh_platform_windows::windows::Win32::Graphics::{
    Direct3D11::{
        D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE, D3D11_FENCE_FLAG_SHARED,
        D3D11_RESOURCE_MISC_SHARED, D3D11_RESOURCE_MISC_SHARED_NTHANDLE, D3D11_TEXTURE2D_DESC,
        D3D11_USAGE_DEFAULT, ID3D11Fence, ID3D11Texture2D,
    },
    Dxgi::Common::DXGI_SAMPLE_DESC,
    Dxgi::{DXGI_SHARED_RESOURCE_READ, DXGI_SHARED_RESOURCE_WRITE, IDXGIResource1},
};
use nsh_platform_windows::windows::core::{Interface, PCWSTR};
use nsh_render_core::{FrameFormat, PhysicalSize};

use crate::presenter::shared::{HostDevices, dxgi_format};

/// The access rights a shared texture's NT handle is exported with: the
/// source reads it while the host writes it.
pub(super) const TEXTURE_ACCESS: u32 = DXGI_SHARED_RESOURCE_READ.0 | DXGI_SHARED_RESOURCE_WRITE.0;

/// Creates one shareable D3D11 texture and exports its NT handle.
pub(super) fn create_shared_texture(
    host: &HostDevices,
    size: PhysicalSize,
    format: FrameFormat,
) -> Option<(ID3D11Texture2D, HANDLE)> {
    let desc = D3D11_TEXTURE2D_DESC {
        Width: size.width.max(1),
        Height: size.height.max(1),
        MipLevels: 1,
        ArraySize: 1,
        Format: dxgi_format(format),
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: (D3D11_BIND_RENDER_TARGET | D3D11_BIND_SHADER_RESOURCE).0 as u32,
        CPUAccessFlags: 0,
        MiscFlags: (D3D11_RESOURCE_MISC_SHARED_NTHANDLE | D3D11_RESOURCE_MISC_SHARED).0 as u32,
    };
    let mut texture: Option<ID3D11Texture2D> = None;
    // SAFETY: a valid descriptor and an out pointer to a local.
    unsafe { host.device.CreateTexture2D(&desc, None, Some(&mut texture)) }.ok()?;
    let texture = texture?;
    let resource: IDXGIResource1 = texture.cast().ok()?;
    // SAFETY: a live shared texture this device created; read/write access
    // and no name.
    let handle =
        unsafe { resource.CreateSharedHandle(None, TEXTURE_ACCESS, PCWSTR::null()) }.ok()?;
    Some((texture, handle))
}

/// Creates one shareable fence starting at zero and exports its NT handle.
pub(super) fn create_shared_fence(host: &HostDevices) -> Option<(ID3D11Fence, HANDLE)> {
    let mut fence: Option<ID3D11Fence> = None;
    // SAFETY: a plain shared-fence creation on the live device.
    unsafe {
        host.d3d5
            .CreateFence(0, D3D11_FENCE_FLAG_SHARED, &mut fence)
    }
    .ok()?;
    let fence = fence?;
    // SAFETY: a live shared fence; every right and no name.
    let handle = unsafe { fence.CreateSharedHandle(None, GENERIC_ALL.0, PCWSTR::null()) }.ok()?;
    Some((fence, handle))
}

/// Closes every handle in `handles`, leaving the vector empty.
pub(super) fn close_handles(handles: &mut Vec<HANDLE>) {
    for handle in handles.drain(..) {
        // SAFETY: the caller exported these handles and no pool owns them
        // (a successful build moved them out).
        unsafe { close_handle(handle) };
    }
}

/// Closes one NT handle this component owns.
///
/// SAFETY: `handle` must be a live handle this component owns and nobody
/// else has closed yet.
pub(super) unsafe fn close_handle(handle: HANDLE) {
    if !handle.is_invalid() {
        // SAFETY: the caller guarantees a live owned handle.
        let _ = unsafe { CloseHandle(handle) };
    }
}

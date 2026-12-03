//! Opening the worker's shared texture pool on the window's device.

use std::sync::Arc;

use nsh_platform_windows::windows::Win32::Foundation::{CloseHandle, HANDLE};
use nsh_platform_windows::windows::Win32::Graphics::{
    Direct2D::{
        Common::{
            D2D1_ALPHA_MODE, D2D1_ALPHA_MODE_IGNORE, D2D1_ALPHA_MODE_PREMULTIPLIED,
            D2D1_PIXEL_FORMAT,
        },
        D2D1_BITMAP_OPTIONS_NONE, D2D1_BITMAP_PROPERTIES1, ID2D1Bitmap1, ID2D1Device2,
        ID2D1DeviceContext,
    },
    Direct3D11::{
        D3D11_BIND_SHADER_RESOURCE, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT, ID3D11Device,
        ID3D11Device1, ID3D11Device5, ID3D11DeviceContext, ID3D11DeviceContext4, ID3D11Fence,
        ID3D11Texture2D,
    },
    Dxgi::Common::{
        DXGI_FORMAT, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_R8G8B8A8_UNORM,
        DXGI_FORMAT_R16G16B16A16_FLOAT, DXGI_SAMPLE_DESC,
    },
    Dxgi::{IDXGIDevice, IDXGISurface},
};
use nsh_platform_windows::windows::core::{IUnknown, Interface};
use nsh_render_core::{
    AdapterLuid, AlphaMode, FrameFormat, PhysicalSize, SharedHandles, TexturePool,
};

pub(crate) struct HostDevices {
    /// The D3D11 device's `IUnknown` pointer: COM identity compares equal only
    /// for the same object, so a device NSH replaced reads as a different one
    /// (an address reused by a new object is theoretically possible, and would
    /// only defer one re-handshake).
    pub(crate) identity: *mut std::ffi::c_void,
    /// The interfaces the shared path uses, before the device they came from:
    /// they must not outlive it.
    pub(crate) d3d1: ID3D11Device1,
    pub(crate) d3d5: ID3D11Device5,
    pub(crate) ctx4: ID3D11DeviceContext4,
    pub(crate) imm: ID3D11DeviceContext,
    /// The adapter both devices must share.
    pub(crate) luid: AdapterLuid,
    /// The device itself, which makes the window's frame snapshots and keeps
    /// the interfaces above alive.
    pub(crate) device: ID3D11Device,
}

/// One shared pool opened on the window's device.
pub(crate) struct HostPool {
    pub(crate) pool: Arc<dyn TexturePool>,
    /// The opened textures, one per slot the pool carries. The depth is the
    /// producer's, not a constant: a pool built with more slots than
    /// [`nsh_render_core::TARGET_SLOTS`] opens every one of them.
    pub(crate) textures: Vec<ID3D11Texture2D>,
    /// The worker signals this fence once a frame's writes are submitted.
    pub(crate) produced: ID3D11Fence,
    /// The host signals this one once a drawn frame left the shared texture.
    pub(crate) consumed: ID3D11Fence,
    /// The window's own copy of the newest frame, which is what later paints
    /// redraw: the shared slot behind it is free again as soon as the copy is
    /// submitted.
    pub(crate) snapshot: Option<Snapshot>,
}

/// The window's own copy of one shared frame and its Direct2D wrapper.
pub(crate) struct Snapshot {
    pub(crate) texture: ID3D11Texture2D,
    pub(crate) bitmap: ID2D1Bitmap1,
    pub(crate) size: PhysicalSize,
    /// The scale the wrapper's DPI was made with.
    pub(crate) scale: f32,
}

/// The window's D3D11 device set, derived from the context it draws with:
/// `dc` → its `ID2D1Device` → the DXGI device (which is the D3D11 device) →
/// the adapter both devices must sit on.
pub(crate) fn host_devices(dc: &ID2D1DeviceContext) -> Option<HostDevices> {
    // SAFETY: COM calls on the live context the window is drawing with.
    let device = unsafe { dc.GetDevice() }.ok()?;
    let device2: ID2D1Device2 = device.cast().ok()?;
    // SAFETY: a COM call on the live device.
    let dxgi = unsafe { device2.GetDxgiDevice() }.ok()?;
    let d3d: ID3D11Device = dxgi.cast().ok()?;
    let identity = d3d.cast::<IUnknown>().ok()?.as_raw();
    // SAFETY: a COM call on the live DXGI device.
    let adapter = unsafe { dxgi.GetAdapter() }.ok()?;
    // SAFETY: a COM call on the live adapter.
    let desc = unsafe { adapter.GetDesc() }.ok()?;
    let luid = AdapterLuid::new(desc.AdapterLuid.HighPart as u32, desc.AdapterLuid.LowPart);
    // SAFETY: a COM call on the live device.
    let imm = unsafe { d3d.GetImmediateContext() }.ok()?;
    let ctx4: ID3D11DeviceContext4 = imm.cast().ok()?;
    let d3d1: ID3D11Device1 = d3d.cast().ok()?;
    let d3d5: ID3D11Device5 = d3d.cast().ok()?;
    Some(HostDevices {
        identity,
        d3d1,
        d3d5,
        ctx4,
        imm,
        luid,
        device: d3d,
    })
}

impl HostDevices {
    /// The set around a device the presenter made itself.
    pub(crate) fn of(device: ID3D11Device) -> Option<Self> {
        let identity = device.cast::<IUnknown>().ok()?.as_raw();
        let dxgi: IDXGIDevice = device.cast().ok()?;
        // SAFETY: COM calls on the live device.
        let adapter = unsafe { dxgi.GetAdapter() }.ok()?;
        let desc = unsafe { adapter.GetDesc() }.ok()?;
        let luid = AdapterLuid::new(desc.AdapterLuid.HighPart as u32, desc.AdapterLuid.LowPart);
        let imm = unsafe { device.GetImmediateContext() }.ok()?;
        let ctx4: ID3D11DeviceContext4 = imm.cast().ok()?;
        let d3d1: ID3D11Device1 = device.cast().ok()?;
        let d3d5: ID3D11Device5 = device.cast().ok()?;
        Some(Self {
            identity,
            d3d1,
            d3d5,
            ctx4,
            imm,
            luid,
            device,
        })
    }
}

/// Opens one texture per handle the record carries, in slot order, and
/// returns them.
///
/// The depth comes from the record: there is no assumed slot count, so a pool
/// of any depth the producer exported is adopted whole. Every handle is closed
/// exactly once — the one an open consumed (the D3D11 texture now keeps the
/// resource alive on its own) and one whose open failed (a failed open does
/// not consume the handle). Handles after a failure stay in the record, whose
/// [`Drop`] closes them; the textures already opened are released by dropping
/// the returned prefix. That division is why an abandoned open leaks nothing.
///
/// The opener is a parameter so the depth rule can be tested without a GPU;
/// production passes `ID3D11Device1::OpenSharedResource1`.
fn adopt_textures<T>(
    handles: &mut SharedHandles,
    mut open: impl FnMut(HANDLE) -> Result<T, nsh_platform_windows::windows::core::Error>,
) -> Result<Vec<T>, nsh_platform_windows::windows::core::Error> {
    let count = handles.texture_count();
    let mut textures = Vec::with_capacity(count);
    for index in 0..count {
        let handle = HANDLE(handles.take_texture(index));
        // SAFETY: `handle` is one the record just gave away — it left a null
        // behind, so this call closes it exactly once, whether or not the
        // open succeeds.
        let opened = open(handle);
        // SAFETY: a handle this call owns and nobody else closes.
        unsafe { close_handle(handle) };
        textures.push(opened?);
    }
    Ok(textures)
}

/// Opens a worker pool on the window's device: every texture the pool carries
/// and its two fences, through the pool's NT handles.
///
/// The depth is the producer's: the handles say how many textures the pool
/// has, so a pool the application deepened reaches the window with all of its
/// slots instead of the first [`nsh_render_core::TARGET_SLOTS`] only.
///
/// A pool the window cannot open is rejected — `retry` when its own device is
/// plausibly in flux, so the worker rebuilds once more, and `false` when the
/// devices can never meet (another adapter) — and `None` comes back; the
/// worker then presents through CPU readback.
pub(crate) fn open_shared_pool(
    host: &HostDevices,
    pool: &Arc<dyn TexturePool>,
) -> Option<HostPool> {
    if pool.adapter_luid() != host.luid {
        log::warn!(
            "nsh-render-windows: the worker renders on adapter {:?}, the window on {:?}; \
             presenting through CPU readback",
            pool.adapter_luid(),
            host.luid
        );
        pool.reject(false);
        return None;
    }
    let Some(mut handles) = pool.take_handles() else {
        // The handles were taken once already: an earlier attempt opened the
        // pool or refused it, and this frame is late.
        return None;
    };
    let produced = match open_fence(host, HANDLE(handles.take_produced())) {
        Some(fence) => fence,
        None => {
            pool.reject(true);
            return None;
        }
    };
    let consumed = match open_fence(host, HANDLE(handles.take_consumed())) {
        Some(fence) => fence,
        None => {
            pool.reject(true);
            return None;
        }
    };
    let textures = match adopt_textures(&mut handles, |handle| {
        // SAFETY: `handle` is one of the pool's live shared-texture handles and
        // the device sits on the adapter that created it; a failed open does
        // not consume the handle, which is closed either way.
        unsafe { host.d3d1.OpenSharedResource1::<ID3D11Texture2D>(handle) }
    }) {
        Ok(textures) => textures,
        Err(error) => {
            log::warn!(
                "nsh-render-windows: cannot open a shared texture on the window's device: \
                 {error}; presenting through CPU readback"
            );
            pool.reject(true);
            return None;
        }
    };
    if textures.is_empty() {
        // A pool with no slots can never present a frame, whatever device it
        // is opened on: ask the worker to rebuild it rather than accepting a
        // pool every frame would fall through.
        log::warn!(
            "nsh-render-windows: the worker's shared pool carries no textures; presenting \
             through CPU readback"
        );
        pool.reject(true);
        return None;
    }
    pool.mark_accepted();
    log::info!(
        "nsh-render-windows: presenting {}x{} through a shared D3D12 texture",
        pool.size().width,
        pool.size().height
    );
    Some(HostPool {
        pool: pool.clone(),
        textures,
        produced,
        consumed,
        snapshot: None,
    })
}

/// Opens one of the pool's shared fences on the window's device.
pub(crate) fn open_fence(host: &HostDevices, handle: HANDLE) -> Option<ID3D11Fence> {
    let mut fence: Option<ID3D11Fence> = None;
    // SAFETY: the handle is a live shared-fence handle of the pool and the
    // device sits on the adapter that created it; a failed open does not
    // consume the handle, which is closed either way.
    let opened = unsafe { host.d3d5.OpenSharedFence(handle, &mut fence) };
    // SAFETY: a handle this call owns, closed once.
    unsafe { close_handle(handle) };
    match opened {
        Ok(()) => fence,
        Err(error) => {
            log::warn!("nsh-render-windows: cannot open a shared frame fence: {error}");
            None
        }
    }
}

/// Closes one NT handle this component owns.
///
/// SAFETY: `handle` must be a live handle nobody closed yet — the pool's
/// export, or one taken from its handle record.
pub(crate) unsafe fn close_handle(handle: HANDLE) {
    if !handle.is_invalid() {
        let _ = unsafe { CloseHandle(handle) };
    }
}

/// The DXGI format a frame of `format` is stored in.
///
/// The byte order matters: a `Bgra8` pool's snapshot and Direct2D wrapper
/// must both be BGRA, or the window shows red and blue swapped.
pub(crate) fn dxgi_format(format: FrameFormat) -> DXGI_FORMAT {
    match format {
        FrameFormat::Rgba16Float => DXGI_FORMAT_R16G16B16A16_FLOAT,
        FrameFormat::Bgra8 => DXGI_FORMAT_B8G8R8A8_UNORM,
        FrameFormat::Rgba8 => DXGI_FORMAT_R8G8B8A8_UNORM,
        // A format this backend cannot produce falls back to the portable
        // RGBA8 layout rather than silently reinterpreting it.
        _ => DXGI_FORMAT_R8G8B8A8_UNORM,
    }
}

/// The Direct2D alpha mode a frame of `alpha` is drawn with: premultiplied
/// pixels composite over the window (or the composition behind it), while
/// an opaque target ignores alpha.
pub(crate) fn alpha_mode(alpha: AlphaMode) -> D2D1_ALPHA_MODE {
    match alpha {
        AlphaMode::Premultiplied => D2D1_ALPHA_MODE_PREMULTIPLIED,
        _ => D2D1_ALPHA_MODE_IGNORE,
    }
}

/// Creates the window's own copy of a shared frame and its Direct2D wrapper.
///
/// The copy is what lets the worker reuse a slot at its next tick: nothing in
/// this window reads the shared texture after it, and a later paint redraws
/// this copy instead. One per frame size and scale, kept until either changes.
pub(crate) fn make_snapshot(
    host: &HostDevices,
    dc: &ID2D1DeviceContext,
    size: PhysicalSize,
    scale: f32,
    format: FrameFormat,
    alpha: AlphaMode,
) -> Option<Snapshot> {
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
        // The Direct2D wrapper reads it.
        BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
        CPUAccessFlags: 0,
        MiscFlags: 0,
    };
    let mut texture = None;
    // SAFETY: a valid descriptor and an out pointer to a local.
    if let Err(error) = unsafe { host.device.CreateTexture2D(&desc, None, Some(&mut texture)) } {
        log::warn!("nsh-render-windows: cannot create the frame snapshot: {error}");
        return None;
    }
    let texture = texture?;
    let bitmap = bitmap_from_texture(dc, &texture, scale, format, alpha)?;
    Some(Snapshot {
        texture,
        bitmap,
        size,
        scale,
    })
}

/// Wraps one of the window's textures as a Direct2D draw source.
///
/// A bitmap made from a DXGI surface cannot be a Direct2D render target, and
/// the window only draws it, so `D2D1_BITMAP_OPTIONS_NONE` applies; its DPI is
/// the window's, so the physical-pixel texture covers `size` points.
pub(crate) fn bitmap_from_texture(
    dc: &ID2D1DeviceContext,
    texture: &ID3D11Texture2D,
    scale: f32,
    format: FrameFormat,
    alpha: AlphaMode,
) -> Option<ID2D1Bitmap1> {
    let surface: IDXGISurface = texture.cast().ok()?;
    let properties = D2D1_BITMAP_PROPERTIES1 {
        pixelFormat: D2D1_PIXEL_FORMAT {
            format: dxgi_format(format),
            alphaMode: alpha_mode(alpha),
        },
        dpiX: 96.0 * scale,
        dpiY: 96.0 * scale,
        bitmapOptions: D2D1_BITMAP_OPTIONS_NONE,
        colorContext: std::mem::ManuallyDrop::new(None),
    };
    // SAFETY: a COM call on the live context with a live surface and a
    // properties record it reads.
    match unsafe { dc.CreateBitmapFromDxgiSurface(&surface, Some(&properties)) } {
        Ok(bitmap) => Some(bitmap),
        Err(error) => {
            log::warn!("nsh-render-windows: cannot wrap a frame texture: {error}");
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use std::ffi::c_void;

    use nsh_platform_windows::windows::core::Error;

    use super::*;

    /// A handle value the fake opener reports: the real opener returns a
    /// D3D11 texture, so the token stands in for it and records the order.
    type Token = usize;

    /// The pool depth is the producer's, not [`nsh_render_core::TARGET_SLOTS`]:
    /// a six-slot pool adopts six textures and releases all six of its
    /// handles, even though the old fixed array had room for three.
    #[test]
    fn a_six_slot_pool_adopts_and_releases_all_six_textures() {
        let handles: Vec<*mut c_void> = (1..=6).map(|value| value as *mut c_void).collect();
        let mut record =
            SharedHandles::from_handles(handles, 0x100 as *mut c_void, 0x200 as *mut c_void);
        assert_eq!(record.texture_count(), 6);

        let mut opened = Vec::new();
        let adopted = adopt_textures(&mut record, |handle| {
            opened.push(handle.0 as Token);
            // The open consumes the handle; the token is the texture it
            // produced.
            Ok(handle.0 as Token)
        })
        .expect("every handle of the pool opens");

        assert_eq!(adopted, [1, 2, 3, 4, 5, 6], "all six textures are adopted");
        assert_eq!(opened, adopted, "each handle opened exactly once");
        for index in 0..6 {
            assert!(
                record.take_texture(index).is_null(),
                "handle {index} was taken and released by the adoption"
            );
        }
    }

    /// An open that fails releases the handle it was given and adopts nothing
    /// after it: the textures before it are released with the returned prefix
    /// and the handles after it stay in the record for its drop to close.
    #[test]
    fn a_failed_open_releases_its_handle_and_leaves_the_rest_to_the_record() {
        let handles: Vec<*mut c_void> = (1..=6).map(|value| value as *mut c_void).collect();
        let mut record =
            SharedHandles::from_handles(handles, std::ptr::null_mut(), std::ptr::null_mut());

        let mut opened = 0;
        let result = adopt_textures(&mut record, |_| {
            opened += 1;
            if opened == 3 {
                Err(Error::empty())
            } else {
                Ok(opened)
            }
        });

        assert!(result.is_err(), "the third open fails");
        assert_eq!(opened, 3, "no texture after the failure is opened");
        for index in 0..3 {
            assert!(
                record.take_texture(index).is_null(),
                "handle {index} up to the failure was released"
            );
        }
        for index in 3..6 {
            assert!(
                !record.take_texture(index).is_null(),
                "handle {index} after the failure is still the record's to close"
            );
        }
    }

    /// A BGRA pool's snapshot and Direct2D wrapper are BGRA too: reading it
    /// as RGBA would swap red and blue.
    #[test]
    fn the_bgra_format_is_preserved() {
        assert_eq!(dxgi_format(FrameFormat::Bgra8), DXGI_FORMAT_B8G8R8A8_UNORM);
        assert_eq!(dxgi_format(FrameFormat::Rgba8), DXGI_FORMAT_R8G8B8A8_UNORM);
        assert_eq!(
            dxgi_format(FrameFormat::Rgba16Float),
            DXGI_FORMAT_R16G16B16A16_FLOAT
        );
    }
}

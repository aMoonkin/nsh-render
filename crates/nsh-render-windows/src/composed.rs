//! The composed viewport: DirectComposition visuals and a swap chain.

use std::time::Instant;

use nsh_platform_windows::{
    Placement,
    windows::Win32::Foundation::{CloseHandle, HANDLE, HWND, LPARAM, WAIT_OBJECT_0},
    windows::Win32::Graphics::{
        Direct2D::{
            Common::{D2D1_ALPHA_MODE_PREMULTIPLIED, D2D1_PIXEL_FORMAT},
            D2D1_BITMAP_OPTIONS_CANNOT_DRAW, D2D1_BITMAP_OPTIONS_TARGET, D2D1_BITMAP_PROPERTIES1,
            D2D1_DEVICE_CONTEXT_OPTIONS_NONE, D2D1_FACTORY_OPTIONS,
            D2D1_FACTORY_TYPE_SINGLE_THREADED, D2D1CreateFactory, ID2D1Bitmap1, ID2D1Device,
            ID2D1DeviceContext, ID2D1Factory1,
        },
        Direct3D::D3D_DRIVER_TYPE_HARDWARE,
        Direct3D11::{
            D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_SDK_VERSION, D3D11CreateDevice, ID3D11Device,
        },
        DirectComposition::{
            IDCompositionDesktopDevice, IDCompositionRectangleClip, IDCompositionVisual2,
            IDCompositionVisual3,
        },
        Dxgi::Common::{
            DXGI_ALPHA_MODE_PREMULTIPLIED, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_UNKNOWN,
            DXGI_SAMPLE_DESC,
        },
        Dxgi::{
            DXGI_PRESENT, DXGI_SCALING_STRETCH, DXGI_SWAP_CHAIN_DESC1,
            DXGI_SWAP_CHAIN_FLAG_FRAME_LATENCY_WAITABLE_OBJECT, DXGI_SWAP_EFFECT_FLIP_SEQUENTIAL,
            DXGI_USAGE_RENDER_TARGET_OUTPUT, IDXGIDevice, IDXGIFactory2, IDXGISurface,
            IDXGISwapChain1, IDXGISwapChain2,
        },
    },
    windows::Win32::System::Threading::{GetCurrentProcessId, WaitForSingleObject},
    windows::Win32::UI::HiDpi::GetDpiForWindow,
    windows::Win32::UI::WindowsAndMessaging::{
        EnumWindows, GetWindowThreadProcessId, IsWindowVisible,
    },
    windows::core::{BOOL, Interface},
};
use nsh_render_component::CaptureRequest;
use nsh_render_core::{PhysicalSize, Renderer};

use crate::presenter::PresenterState;
use crate::presenter::shared::HostDevices;

pub(crate) fn window_scale() -> f32 {
    /// The first visible window of this process.
    unsafe extern "system" fn visible(hwnd: HWND, lparam: LPARAM) -> BOOL {
        // SAFETY: `lparam` is the out pointer `window_scale` passes.
        unsafe {
            let mut pid = 0;
            let _ = GetWindowThreadProcessId(hwnd, Some(&mut pid));
            if pid == GetCurrentProcessId() && IsWindowVisible(hwnd).as_bool() {
                *(lparam.0 as *mut Option<HWND>) = Some(hwnd);
                return BOOL(0);
            }
            BOOL(1)
        }
    }
    let mut found: Option<HWND> = None;
    // SAFETY: plain calls on this process's windows.
    let scale = unsafe {
        let out = &mut found as *mut Option<HWND>;
        let _ = EnumWindows(Some(visible), LPARAM(out as isize));
        found.map_or(0.0, |hwnd| GetDpiForWindow(hwnd) as f32 / 96.0)
    };
    if scale.is_finite() && scale > 0.0 {
        scale
    } else {
        1.0
    }
}

/// The LUID of the adapter the window's Direct2D context renders on: `dc`
/// → its `ID2D1Device` → the DXGI device → the adapter's descriptor.
/// `None` means the host's device is not discoverable as DXGI; the caller
/// then never pins and the shared-texture path stays off.
/// The viewport's own composition: the window stacks this visual where the
/// layout puts the view — its transform, its clip, its rounded corners and the
/// ancestors' opacity — and the frames go into a composition swap chain, so
/// moving, resizing or fading the viewport does not repaint the window.
///
/// The window's composition device has no rendering device (it composes what
/// other devices make), so the frames are drawn on a device of the viewport's
/// own: that device opens the worker's shared textures, and the swap chain it
/// makes is what the visual shows.
pub(crate) struct ComposedPresenter {
    /// The ancestors' clip and the view's opacity.
    pub(crate) outer: IDCompositionVisual2,
    /// The view's transform, its rounded corners and the frame's content.
    inner: IDCompositionVisual2,
    corners: IDCompositionRectangleClip,
    /// What was placed last: an unchanged placement costs nothing.
    applied: Option<Placement>,
    /// The viewport's own devices, made by its first placement.
    devices: Option<PresenterDevices>,
    /// The swap chain the frames go into, at its size in pixels.
    swap: Option<IDXGISwapChain1>,
    /// That swap chain's frame-latency token: one frame in flight, so a
    /// present only happens when the compositor already has room. Without
    /// it `Present` stalls the window thread — and with it the frame path,
    /// whose slots only come back when this thread takes the next frame.
    latency: Option<Latency>,
    /// Buffer 0 of that swap chain, as a Direct2D target.
    target: Option<SwapChainTarget>,
    /// The frames and the device they are opened on: the drawn path's state,
    /// kept apart from it because its bitmaps belong to this device.
    frame: PresenterState,
}

/// The viewport's own rendering devices.
pub(crate) struct PresenterDevices {
    /// The Direct3D device the shared textures and the swap chain live on.
    host: HostDevices,
    /// The Direct2D context the frames are drawn with.
    context: ID2D1DeviceContext,
    /// The factory the composition swap chain is made with.
    factory: IDXGIFactory2,
}

/// The swap chain buffer a composed viewport draws into.
pub(crate) struct SwapChainTarget {
    bitmap: ID2D1Bitmap1,
    size: PhysicalSize,
}

/// One composition swap chain's frame-latency waitable object: the token
/// that says the compositor has room for another frame.
///
/// The chain is made with [`DXGI_SWAP_CHAIN_FLAG_FRAME_LATENCY_WAITABLE_OBJECT`]
/// and told to keep one frame in flight, exactly as the platform's own
/// window swap chains are. `Present` then never waits for the queue to
/// drain; when the token is not available this presenter drops the frame
/// instead of blocking the window thread behind it.
struct Latency {
    handle: HANDLE,
}

impl Latency {
    /// Takes `chain`'s waitable object and sets it to one frame in flight.
    fn new(chain: &IDXGISwapChain1) -> Option<Self> {
        let chain: IDXGISwapChain2 = chain.cast().ok()?;
        // SAFETY: COM calls on the live swap chain this presenter made.
        let handle = unsafe {
            chain.SetMaximumFrameLatency(1).ok()?;
            chain.GetFrameLatencyWaitableObject()
        };
        (!handle.is_invalid()).then_some(Self { handle })
    }

    /// Takes the compositor's next frame slot if it is free; never waits.
    fn ready(&self) -> bool {
        // SAFETY: a zero-timeout poll of the live waitable object.
        unsafe { WaitForSingleObject(self.handle, 0) == WAIT_OBJECT_0 }
    }
}

impl Drop for Latency {
    fn drop(&mut self) {
        // SAFETY: the handle came from this swap chain's waitable object and
        // is closed once, when the chain goes with it.
        let _ = unsafe { CloseHandle(self.handle) };
    }
}

impl PresenterDevices {
    /// A hardware device of the default adapter, with its Direct2D context and
    /// the factory its swap chain is made from.
    fn make() -> Option<Self> {
        // SAFETY: plain calls making this viewport's own devices.
        unsafe {
            let mut d3d: Option<ID3D11Device> = None;
            D3D11CreateDevice(
                None,
                D3D_DRIVER_TYPE_HARDWARE,
                Default::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                None,
                D3D11_SDK_VERSION,
                Some(&mut d3d),
                None,
                None,
            )
            .ok()?;
            let host = HostDevices::of(d3d?)?;
            let dxgi: IDXGIDevice = host.device.cast().ok()?;
            let adapter = dxgi.GetAdapter().ok()?;
            let factory: IDXGIFactory2 = adapter.GetParent().ok()?;
            let options = D2D1_FACTORY_OPTIONS::default();
            let d2d: ID2D1Factory1 =
                D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, Some(&options)).ok()?;
            let device: ID2D1Device = d2d.CreateDevice(&dxgi).ok()?;
            let context = device
                .CreateDeviceContext(D2D1_DEVICE_CONTEXT_OPTIONS_NONE)
                .ok()?;
            Some(Self {
                host,
                context,
                factory,
            })
        }
    }
}

impl ComposedPresenter {
    /// The visuals of a viewport, with no content until its first placement.
    pub(crate) fn new(
        device: &IDCompositionDesktopDevice,
        capture: Option<CaptureRequest>,
    ) -> Option<Self> {
        // SAFETY: plain calls on the live composition device, on the window's
        // thread.
        unsafe {
            let outer = device.CreateVisual().ok()?;
            let inner = device.CreateVisual().ok()?;
            let corners = device.CreateRectangleClip().ok()?;
            inner.SetClip(&corners).ok()?;
            outer.AddVisual(&inner, true, None).ok()?;
            Some(Self {
                outer,
                inner,
                corners,
                applied: None,
                devices: None,
                swap: None,
                latency: None,
                target: None,
                frame: PresenterState {
                    capture,
                    ..PresenterState::default()
                },
            })
        }
    }

    /// Draws the newest frame into the swap chain the visual shows, at `at`.
    /// The window commits its composition after, so it appears as it is now.
    ///
    /// The call is timed as a whole and rolled into the diagnostic window in
    /// [`PresenterState::stages`]; its stages record themselves as they run.
    pub(crate) fn present<S: Renderer>(
        &mut self,
        owner: &crate::host::WindowsHost<S>,
        at: &Placement,
    ) {
        let started = Instant::now();
        self.present_frame(owner, at);
        let frame = &mut self.frame;
        frame.stages.frame.record(started.elapsed());
        frame.stages.roll((
            frame.present_skipped,
            frame.present_skipped_not_ready,
            frame.present_skipped_compositor,
        ));
    }

    /// The body of [`Self::present`], with its early returns free of the
    /// window bookkeeping.
    fn present_frame<S: Renderer>(&mut self, owner: &crate::host::WindowsHost<S>, at: &Placement) {
        self.place(at);
        let Self {
            devices,
            inner,
            swap,
            latency,
            target,
            frame,
            ..
        } = self;
        if devices.is_none() {
            *devices = PresenterDevices::make();
        }
        let Some(devices) = devices.as_mut() else {
            return;
        };
        let scale_at = Instant::now();
        let scale = window_scale();
        frame.stages.scale.record(scale_at.elapsed());
        let size = PhysicalSize::new(at.size.0.max(1) as u32, at.size.1.max(1) as u32);
        if target.as_ref().is_none_or(|target| target.size != size) {
            let resize_at = Instant::now();
            let resized = Self::resize(devices, inner, swap, latency, target, frame, size);
            frame.stages.resize.record(resize_at.elapsed());
            if !resized {
                return;
            }
        }
        if target.is_none() {
            return;
        }
        owner.ensure_worker(&devices.context);
        // Whether the compositor has room for another frame. The token is
        // taken before any drawing, so a slow compositor costs neither GPU
        // work nor a wait: the newest frame is taken off the source, counted
        // and dropped. `None` means the chain's waitable object could not be
        // made; present as before rather than never showing a frame.
        let ready = latency.as_ref().is_none_or(Latency::ready);
        // Take the frame in both cases: its slot must be released or the
        // source stalls behind a compositor it cannot see.
        let consume_at = Instant::now();
        owner.consume(&devices.context, frame, size, scale, !ready);
        frame.stages.consume.record(consume_at.elapsed());
        if !ready {
            // The slot's release (and any snapshot copy) is queued on the
            // immediate context; submit it so the source's fence can pass
            // even while nothing is presented.
            let flush_at = Instant::now();
            // SAFETY: a plain submission of queued commands.
            unsafe { devices.host.imm.Flush() };
            frame.stages.flush.record(flush_at.elapsed());
            return;
        }
        let Some(target) = target.as_mut() else {
            return;
        };
        let draw_at = Instant::now();
        // SAFETY: COM calls on the live context, its own target.
        unsafe {
            devices.context.SetTarget(&target.bitmap);
            // The frames' DPI is the window's, so the draw code that fills
            // `size` points covers the target's pixels exactly.
            devices.context.SetDpi(96.0 * scale, 96.0 * scale);
            devices.context.BeginDraw();
        }
        owner.paint(
            &devices.context,
            frame,
            (size.width as f32 / scale, size.height as f32 / scale),
        );
        // SAFETY: closes the drawing `BeginDraw` opened, and releases the
        // target before the swap chain presents it.
        let drawn = unsafe { devices.context.EndDraw(None, None) };
        // SAFETY: a COM call on the live context.
        unsafe { devices.context.SetTarget(None) };
        frame.stages.draw.record(draw_at.elapsed());
        if let Err(error) = drawn {
            log::warn!("nsh-render-windows: cannot draw a composed frame: {error}");
            // The compositor's token was taken for this frame: present the
            // buffer as it stands so the chain is usable again. A failed
            // draw usually means the device is going away, and the next
            // placement rebuilds it.
            if let Some(chain) = swap.as_ref() {
                let commit_at = Instant::now();
                // SAFETY: a plain call on the live swap chain.
                let _ = unsafe { chain.Present(0, DXGI_PRESENT(0)) };
                frame.stages.commit.record(commit_at.elapsed());
            }
            frame.present_skipped += 1;
            return;
        }
        // SAFETY: plain call on the live swap chain. With one frame in
        // flight and its token held, this does not wait for the queue.
        if let Some(chain) = swap.as_ref() {
            let commit_at = Instant::now();
            let presented = unsafe { chain.Present(0, DXGI_PRESENT(0)) };
            frame.stages.commit.record(commit_at.elapsed());
            if let Err(error) = presented.ok() {
                log::warn!("nsh-render-windows: cannot present a composed frame: {error}");
            }
        }
    }

    /// Puts the visual at `at`: transform, rounded corners, clip and opacity.
    fn place(&mut self, at: &Placement) {
        if self.applied.replace(*at) == Some(*at) {
            return;
        }
        let (w, h) = (at.size.0 as f32, at.size.1 as f32);
        let [tl, tr, br, bl] = at.radii;
        // SAFETY: plain calls on the live visuals, on the window's thread.
        unsafe {
            let _ = self.inner.SetTransform2(&at.matrix);
            let corners = &self.corners;
            let _ = corners.SetLeft2(0.0);
            let _ = corners.SetTop2(0.0);
            let _ = corners.SetRight2(w);
            let _ = corners.SetBottom2(h);
            let _ = corners.SetTopLeftRadiusX2(tl);
            let _ = corners.SetTopLeftRadiusY2(tl);
            let _ = corners.SetTopRightRadiusX2(tr);
            let _ = corners.SetTopRightRadiusY2(tr);
            let _ = corners.SetBottomRightRadiusX2(br);
            let _ = corners.SetBottomRightRadiusY2(br);
            let _ = corners.SetBottomLeftRadiusX2(bl);
            let _ = corners.SetBottomLeftRadiusY2(bl);
            let _ = self.outer.SetClip2(&at.clip);
            if let Ok(visual) = self.outer.cast::<IDCompositionVisual3>() {
                let _ = visual.SetOpacity2(at.alpha.clamp(0.0, 1.0));
            }
        }
    }

    /// The swap chain and target of `size` pixels, made or resized; false when
    /// neither.
    fn resize(
        devices: &PresenterDevices,
        inner: &IDCompositionVisual2,
        chains: &mut Option<IDXGISwapChain1>,
        latency: &mut Option<Latency>,
        target: &mut Option<SwapChainTarget>,
        frame: &mut PresenterState,
        size: PhysicalSize,
    ) -> bool {
        // The target bitmap holds its buffer: drop it before the buffers move.
        *target = None;
        match chains.as_ref() {
            None => {
                let desc = DXGI_SWAP_CHAIN_DESC1 {
                    Width: size.width,
                    Height: size.height,
                    Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                    Stereo: false.into(),
                    SampleDesc: DXGI_SAMPLE_DESC {
                        Count: 1,
                        Quality: 0,
                    },
                    BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
                    BufferCount: 2,
                    Scaling: DXGI_SCALING_STRETCH,
                    SwapEffect: DXGI_SWAP_EFFECT_FLIP_SEQUENTIAL,
                    AlphaMode: DXGI_ALPHA_MODE_PREMULTIPLIED,
                    // Like the platform's own window chains: present only
                    // when the compositor has room, never by waiting.
                    Flags: DXGI_SWAP_CHAIN_FLAG_FRAME_LATENCY_WAITABLE_OBJECT.0 as u32,
                };
                // SAFETY: plain call on the viewport's own device and factory.
                let made = unsafe {
                    devices
                        .factory
                        .CreateSwapChainForComposition(&devices.host.device, &desc, None)
                };
                match made {
                    Ok(chain) => {
                        // SAFETY: plain call on the live visual and swap chain.
                        if let Err(error) = unsafe { inner.SetContent(&chain) } {
                            log::warn!(
                                "nsh-render-windows: cannot show a composition swap chain: {error}"
                            );
                            return false;
                        }
                        *latency = Latency::new(&chain);
                        *chains = Some(chain);
                    }
                    Err(error) => {
                        log::warn!(
                            "nsh-render-windows: cannot make a {}x{} composition swap chain: {error}",
                            size.width,
                            size.height
                        );
                        return false;
                    }
                }
            }
            Some(chain) => {
                // SAFETY: no target bitmap holds a buffer anymore.
                let resized = unsafe {
                    chain.ResizeBuffers(
                        0,
                        size.width,
                        size.height,
                        DXGI_FORMAT_UNKNOWN,
                        // Must name the flags the chain was made with.
                        DXGI_SWAP_CHAIN_FLAG_FRAME_LATENCY_WAITABLE_OBJECT,
                    )
                };
                if let Err(error) = resized {
                    log::warn!(
                        "nsh-render-windows: cannot resize a composition swap chain: {error}"
                    );
                    *chains = None;
                    *latency = None;
                    return false;
                }
            }
        }
        let Some(chain) = chains.as_ref() else {
            return false;
        };
        // SAFETY: a COM call on the live swap chain.
        let buffer: IDXGISurface = match unsafe { chain.GetBuffer(0) } {
            Ok(buffer) => buffer,
            Err(error) => {
                log::warn!("nsh-render-windows: cannot reach a composition buffer: {error}");
                return false;
            }
        };
        let properties = D2D1_BITMAP_PROPERTIES1 {
            pixelFormat: D2D1_PIXEL_FORMAT {
                format: DXGI_FORMAT_B8G8R8A8_UNORM,
                alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED,
            },
            // Window pixels, not points: the frames fill the buffer exactly.
            dpiX: 96.0,
            dpiY: 96.0,
            bitmapOptions: D2D1_BITMAP_OPTIONS_TARGET | D2D1_BITMAP_OPTIONS_CANNOT_DRAW,
            colorContext: std::mem::ManuallyDrop::new(None),
        };
        // SAFETY: a COM call on the live context with a live buffer.
        let bitmap = match unsafe {
            devices
                .context
                .CreateBitmapFromDxgiSurface(&buffer, Some(&properties))
        } {
            Ok(bitmap) => bitmap,
            Err(error) => {
                log::warn!("nsh-render-windows: cannot target a composition buffer: {error}");
                return false;
            }
        };
        log::info!(
            "nsh-render-windows: composing {}x{} through a DirectComposition swap chain",
            size.width,
            size.height
        );
        *target = Some(SwapChainTarget { bitmap, size });
        // A new target drops the old device-bound content but keeps the
        // capture request and the cumulative skip counters.
        frame.reset_for_target();
        true
    }

    /// The viewport is not drawn: the window leaves its visual out of the tree,
    /// so nothing more is presented until it is placed again.
    pub(crate) fn hide(&self) {}
}

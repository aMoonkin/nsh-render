//! The composed viewport: DirectComposition visuals and a swap chain.

use std::time::{Duration, Instant};

use nsh_platform_windows::{
    Placement,
    windows::Win32::Foundation::{CloseHandle, HANDLE, HWND, LPARAM, WAIT_OBJECT_0},
    windows::Win32::Graphics::{
        Direct2D::{
            Common::{D2D1_ALPHA_MODE_PREMULTIPLIED, D2D1_COLOR_F, D2D1_PIXEL_FORMAT},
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
            DXGI_ALPHA_MODE_PREMULTIPLIED, DXGI_COLOR_SPACE_RGB_FULL_G10_NONE_P709,
            DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_R16G16B16A16_FLOAT, DXGI_FORMAT_UNKNOWN,
            DXGI_SAMPLE_DESC,
        },
        Dxgi::{
            DXGI_PRESENT, DXGI_SCALING_STRETCH, DXGI_SWAP_CHAIN_DESC1,
            DXGI_SWAP_CHAIN_FLAG_FRAME_LATENCY_WAITABLE_OBJECT, DXGI_SWAP_EFFECT_FLIP_SEQUENTIAL,
            DXGI_USAGE_RENDER_TARGET_OUTPUT, IDXGIDevice, IDXGIFactory2, IDXGISurface,
            IDXGISwapChain1, IDXGISwapChain2, IDXGISwapChain3,
        },
    },
    windows::Win32::System::Threading::{GetCurrentProcessId, WaitForSingleObject},
    windows::Win32::UI::HiDpi::GetDpiForWindow,
    windows::Win32::UI::WindowsAndMessaging::{
        EnumWindows, GetWindowThreadProcessId, IsWindowVisible,
    },
    windows::core::{BOOL, Error as WindowsError, IUnknown, Interface},
};
use nsh_render_component::CaptureRequest;
use nsh_render_core::{PhysicalSize, RenderError, Renderer, protocol::codes};

use crate::host::{ConsumeOutcome, WindowsHost};
use crate::presenter::PresenterState;
use crate::presenter::shared::HostDevices;

/// `DXGI_ERROR_DEVICE_REMOVED`: the adapter removed the device (a driver
/// update, a TDR, a physically removed GPU).
const DXGI_ERROR_DEVICE_REMOVED: i32 = 0x887A_0005u32 as i32;
/// `DXGI_ERROR_DEVICE_RESET`: the device reset because a command hung.
const DXGI_ERROR_DEVICE_RESET: i32 = 0x887A_0007u32 as i32;
/// `D2DERR_RECREATE_TARGET`: Direct2D lost the target and it must be
/// recreated, normally because the device went with it.
const D2DERR_RECREATE_TARGET: i32 = 0x8899_000Cu32 as i32;

/// Whether `code` is one of the HRESULTs that mean the window's device is
/// gone and the composed presenter must rebuild it.
pub(crate) fn is_device_loss_code(code: i32) -> bool {
    matches!(
        code,
        DXGI_ERROR_DEVICE_REMOVED | DXGI_ERROR_DEVICE_RESET | D2DERR_RECREATE_TARGET
    )
}

/// `error` as a [`RenderError::DEVICE_LOST`] cause, when its HRESULT says
/// the device was removed, reset, or its Direct2D target must be recreated.
pub(crate) fn device_loss(error: &WindowsError) -> Option<RenderError> {
    is_device_loss_code(error.code().0).then(|| {
        RenderError::new(
            codes::DEVICE_LOST,
            format!("the window's GPU device was lost: {error}"),
        )
    })
}

/// The device-loss cause `host` reports through
/// `ID3D11Device::GetDeviceRemovedReason`, or `None` while the device is
/// healthy.
///
/// The remove reason is the ground truth of a lost device: an operation can
/// succeed against a device the adapter already removed, but this query
/// never does.
pub(crate) fn device_removed(host: &HostDevices) -> Option<RenderError> {
    // SAFETY: a query on the live device.
    unsafe { host.device.GetDeviceRemovedReason() }
        .err()
        .map(|error| {
            RenderError::new(
                codes::DEVICE_LOST,
                format!("the window's GPU device was removed: {error}"),
            )
        })
}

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
    /// The bounded retry budget of a lost device.
    loss: LossRecovery,
    /// Whether the granted target is HDR: the swap chain, its Direct2D
    /// target and its color space are the half-float extended-linear ones.
    hdr: bool,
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

/// The bounded recovery budget around a lost composed device.
///
/// A device that is gone for good must not turn every window paint into
/// another `D3D11CreateDevice` and another log line. Each failure inside one
/// loss episode widens the wait before the next rebuild (exponential, capped)
/// and the episode ends with one `ERR_NSH_RENDER_RECOVERY_EXHAUSTED` error
/// instead of retrying forever.
struct LossRecovery {
    /// Failed rebuilds since the last healthy frame.
    attempts: u32,
    /// The earliest instant the next rebuild may be attempted.
    retry_at: Option<Instant>,
    /// Whether the budget is gone: further presents do not try to rebuild.
    exhausted: bool,
}

impl LossRecovery {
    /// The most rebuilds one loss episode attempts.
    const MAX_ATTEMPTS: u32 = 5;
    /// The wait before a second attempt; doubles each time, capped by
    /// [`Self::MAX_BACKOFF`].
    const INITIAL_BACKOFF: Duration = Duration::from_millis(50);
    /// The cap on the exponential backoff.
    const MAX_BACKOFF: Duration = Duration::from_millis(800);

    fn new() -> Self {
        Self {
            attempts: 0,
            retry_at: None,
            exhausted: false,
        }
    }

    /// A healthy device resets the budget: a loss an hour from now starts
    /// from zero again.
    fn recovered(&mut self) {
        self.attempts = 0;
        self.retry_at = None;
        self.exhausted = false;
    }

    /// Whether a rebuild may run now; clears an expired wait.
    fn may_attempt(&mut self, now: Instant) -> bool {
        if self.exhausted {
            return false;
        }
        match self.retry_at {
            Some(at) if now < at => false,
            _ => {
                self.retry_at = None;
                true
            }
        }
    }

    /// Allows the next rebuild at once. A detected loss is not a failed
    /// rebuild attempt: the first rebuild must not wait behind a backoff it
    /// never earned.
    fn retry_now(&mut self) {
        if !self.exhausted {
            self.retry_at = None;
        }
    }

    /// How long the current failure asks the caller to wait before the next
    /// attempt, if a wait was set.
    fn retry_wait(&self, now: Instant) -> Option<Duration> {
        self.retry_at
            .map(|at| at.saturating_duration_since(now))
            .filter(|wait| !wait.is_zero())
    }

    /// Records one failure. Returns false when the budget is spent, after
    /// widening the wait for the next attempt otherwise.
    fn failed(&mut self, now: Instant) -> bool {
        self.attempts += 1;
        if self.attempts >= Self::MAX_ATTEMPTS {
            self.exhausted = true;
            return false;
        }
        let shift = (self.attempts - 1).min(20);
        let backoff = Self::INITIAL_BACKOFF
            .saturating_mul(1 << shift)
            .min(Self::MAX_BACKOFF);
        self.retry_at = Some(now + backoff);
        true
    }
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
        hdr: bool,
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
                loss: LossRecovery::new(),
                hdr,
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
    fn present_frame<S: Renderer>(&mut self, owner: &WindowsHost<S>, at: &Placement) {
        self.place(at);
        // The viewport's own device is made lazily, and remade after a loss.
        // A rebuild waits out the recovery budget's backoff: a permanently
        // removed device fails once more per window paint, never in a tight
        // loop.
        let mut made_now = false;
        if self.devices.is_none() {
            if !self.loss.may_attempt(Instant::now()) {
                return;
            }
            match PresenterDevices::make() {
                Some(made) => {
                    self.devices = Some(made);
                    made_now = true;
                }
                None => {
                    self.note_recovery_failure(owner);
                    return;
                }
            }
        }
        // An operation can succeed against a device the adapter already
        // removed; this query is the ground truth and runs before any work
        // is queued on it.
        let removed = self
            .devices
            .as_ref()
            .and_then(|devices| device_removed(&devices.host));
        if let Some(cause) = removed {
            self.recover_device_loss(owner, cause, made_now);
            return;
        }
        let scale_at = Instant::now();
        // Upstream `nsh-platform-windows::Placement` carries physical pixels
        // without a scale field (`longbridge/nsh#7852`). Prefer the per-window
        // `displayScale` prop (`currentWindow().state()?.scaleFactor ??
        // pixelRatio()`) when supplied, falling back to `window_scale()` only
        // before the first prop or in bare Rust hosts that omit it.
        let display_scale = owner.display_scale().unwrap_or_else(window_scale);
        let render_scale = owner.render_scale();
        // The placement is already in window pixels, so the render scale
        // multiplies it directly; the effective scale the scene sees also
        // carries the display's factor.
        let scale =
            nsh_render_component::control::effective_scale(f64::from(display_scale), render_scale);
        self.frame.stages.scale.record(scale_at.elapsed());
        let render_scale = f64::from(render_scale);
        let size = PhysicalSize::new(
            (f64::from(at.size.0) * render_scale).round().max(1.0) as u32,
            (f64::from(at.size.1) * render_scale).round().max(1.0) as u32,
        );
        if self
            .target
            .as_ref()
            .is_none_or(|target| target.size != size)
        {
            let resize_at = Instant::now();
            let resized = {
                let devices = self.devices.as_ref().expect("made above");
                Self::resize(
                    devices,
                    &self.inner,
                    &mut self.swap,
                    &mut self.latency,
                    &mut self.target,
                    &mut self.frame,
                    size,
                    self.hdr,
                )
            };
            self.frame.stages.resize.record(resize_at.elapsed());
            match resized {
                Ok(true) => {}
                Ok(false) => return,
                Err(cause) => {
                    self.recover_device_loss(owner, cause, made_now);
                    return;
                }
            }
        }
        if self.target.is_none() {
            return;
        }
        {
            let devices = self.devices.as_ref().expect("made above");
            owner.ensure_worker(&devices.context, size);
        }
        // Whether the compositor has room for another frame. The token is
        // taken before any drawing, so a slow compositor costs neither GPU
        // work nor a wait: the newest frame is taken off the source, counted
        // and dropped. `None` means the chain's waitable object could not be
        // made; present as before rather than never showing a frame.
        let ready = self.latency.as_ref().is_none_or(Latency::ready);
        // Take the frame in both cases: its slot must be released or the
        // source stalls behind a compositor it cannot see.
        let consume_at = Instant::now();
        let outcome = {
            let devices = self.devices.as_ref().expect("made above");
            owner.consume(&devices.context, &mut self.frame, size, scale, !ready)
        };
        self.frame.stages.consume.record(consume_at.elapsed());
        if let ConsumeOutcome::DeviceLost(cause) = outcome {
            self.recover_device_loss(owner, cause, made_now);
            return;
        }
        if !ready {
            // The slot's release (and any snapshot copy) is queued on the
            // immediate context; submit it so the source's fence can pass
            // even while nothing is presented.
            let flush_at = Instant::now();
            let devices = self.devices.as_ref().expect("made above");
            // SAFETY: a plain submission of queued commands.
            unsafe { devices.host.imm.Flush() };
            self.frame.stages.flush.record(flush_at.elapsed());
            return;
        }
        match self.draw_present(owner, size, scale) {
            // A frame that used the device and presented proves it healthy:
            // the next loss starts a fresh budget. A frame that failed to
            // draw or present proves nothing and must not reset the budget.
            Ok(true) => self.loss.recovered(),
            Ok(false) => {}
            Err(cause) => self.recover_device_loss(owner, cause, made_now),
        }
    }

    /// Draws `self.frame` across the target and presents it.
    ///
    /// `Ok(true)` means a healthy frame reached the swap chain; `Ok(false)`
    /// means it did not (a non-loss draw or present failure), so the caller
    /// keeps the recovery budget as it is. `Err` is a device-loss cause: the
    /// caller drops the device and rebuilds it.
    fn draw_present<S: Renderer>(
        &mut self,
        owner: &WindowsHost<S>,
        size: PhysicalSize,
        scale: f32,
    ) -> Result<bool, RenderError> {
        let Some(devices) = self.devices.as_ref() else {
            return Ok(false);
        };
        let Some(target) = self.target.as_ref() else {
            return Ok(false);
        };
        let frame = &mut self.frame;
        let draw_at = Instant::now();
        // SAFETY: COM calls on the live context, its own target.
        unsafe {
            devices.context.SetTarget(&target.bitmap);
            // The frames' DPI is the window's, so the draw code that fills
            // `size` points covers the target's pixels exactly.
            devices.context.SetDpi(96.0 * scale, 96.0 * scale);
            devices.context.BeginDraw();
            // The swap chain is premultiplied-alpha: start from a fully
            // transparent frame so a viewport with transparent pixels
            // composites over what is behind it, and an opaque frame simply
            // covers the result.
            devices.context.Clear(Some(&D2D1_COLOR_F {
                r: 0.0,
                g: 0.0,
                b: 0.0,
                a: 0.0,
            }));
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
            if let Some(cause) = device_loss(&error) {
                return Err(cause);
            }
            log::warn!("nsh-render-windows: cannot draw a composed frame: {error}");
            // The compositor's token was taken for this frame: present the
            // buffer as it stands so the chain is usable again. A failed
            // draw usually means the device is going away, and the next
            // placement rebuilds it. The present's own HRESULT can report
            // that loss too, and a failed draw never proves the device
            // healthy.
            if let Some(chain) = self.swap.as_ref() {
                let commit_at = Instant::now();
                // SAFETY: a plain call on the live swap chain.
                let presented = unsafe { chain.Present(0, DXGI_PRESENT(0)) };
                frame.stages.commit.record(commit_at.elapsed());
                if let Err(error) = presented.ok()
                    && let Some(cause) = device_loss(&error)
                {
                    return Err(cause);
                }
            }
            frame.present_skipped += 1;
            return Ok(false);
        }
        // SAFETY: plain call on the live swap chain. With one frame in
        // flight and its token held, this does not wait for the queue.
        let Some(chain) = self.swap.as_ref() else {
            return Ok(false);
        };
        let commit_at = Instant::now();
        let presented = unsafe { chain.Present(0, DXGI_PRESENT(0)) };
        frame.stages.commit.record(commit_at.elapsed());
        if let Err(error) = presented.ok() {
            if let Some(cause) = device_loss(&error) {
                return Err(cause);
            }
            log::warn!("nsh-render-windows: cannot present a composed frame: {error}");
            return Ok(false);
        }
        Ok(true)
    }

    /// Drops everything tied to a lost device so the next placement rebuilds
    /// it: the worker's shared pool is rejected (asking it to re-handshake),
    /// the visual forgets its swap chain, and the target, latency token and
    /// devices go.
    ///
    /// `failed_rebuild` says the device that was just made is already lost;
    /// only a failed rebuild spends the recovery budget. Losing the device
    /// that was in use is detected first and rebuilt once immediately, so a
    /// transient loss does not burn attempt 1 before any rebuild ran.
    ///
    /// The capture request and the cumulative skip counters survive in the
    /// presenter state, as they do across a resize.
    fn recover_device_loss<S: Renderer>(
        &mut self,
        owner: &WindowsHost<S>,
        cause: RenderError,
        failed_rebuild: bool,
    ) {
        log::warn!("nsh-render-windows: rebuilding the composed device: {cause}");
        if let Some(open) = self.frame.shared.take() {
            open.pool.reject(true);
        }
        // SAFETY: a COM call on the live visual: it shows no content until
        // the rebuilt swap chain is set again.
        unsafe {
            let _ = self.inner.SetContent(None::<&IUnknown>);
        }
        self.target = None;
        self.latency = None;
        self.swap = None;
        self.devices = None;
        self.frame.reset_for_target();
        owner.report(nsh_render_core::RenderEvent::Error(cause));
        if failed_rebuild {
            self.note_recovery_failure(owner);
        } else {
            // The device already in use is lost: try once more as soon as
            // the window paints. This is not a failed rebuild attempt.
            self.loss.retry_now();
            owner.request_redraw();
        }
    }

    /// Forgets the loss episode: an explicit `recover` command gets a fresh
    /// budget, so a viewport whose device came back can rebuild again even
    /// after the previous episode was exhausted.
    pub(crate) fn recover(&mut self) {
        self.loss.recovered();
    }

    /// Counts one failed recovery attempt and reports the terminal error
    /// when the budget is spent. A retryable failure schedules the next
    /// paint after its backoff, so a pushing or paused source (which may
    /// never paint on its own) retries instead of staying blank.
    fn note_recovery_failure<S: Renderer>(&mut self, owner: &WindowsHost<S>) {
        let now = Instant::now();
        if self.loss.failed(now) {
            if let Some(wait) = self.loss.retry_wait(now) {
                owner.redraw_after(wait);
            }
            return;
        }
        let error = RenderError::new(
            codes::RECOVERY_EXHAUSTED,
            format!(
                "the composed presenter gave up rebuilding the window's GPU device after {} \
                 attempts",
                LossRecovery::MAX_ATTEMPTS
            ),
        );
        log::error!("nsh-render-windows: {error}");
        owner.report(nsh_render_core::RenderEvent::Error(error));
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

    /// The swap chain and target of `size` pixels, made or resized.
    ///
    /// `Ok(true)` means the target is ready, `Ok(false)` that it could not be
    /// made for a reason other than device loss, and `Err` that the device is
    /// lost and must be rebuilt.
    #[allow(clippy::too_many_arguments)]
    fn resize(
        devices: &PresenterDevices,
        inner: &IDCompositionVisual2,
        chains: &mut Option<IDXGISwapChain1>,
        latency: &mut Option<Latency>,
        target: &mut Option<SwapChainTarget>,
        frame: &mut PresenterState,
        size: PhysicalSize,
        hdr: bool,
    ) -> Result<bool, RenderError> {
        let format = if hdr {
            DXGI_FORMAT_R16G16B16A16_FLOAT
        } else {
            DXGI_FORMAT_B8G8R8A8_UNORM
        };
        // The target bitmap holds its buffer: drop it before the buffers move.
        *target = None;
        match chains.as_ref() {
            None => {
                let desc = DXGI_SWAP_CHAIN_DESC1 {
                    Width: size.width,
                    Height: size.height,
                    Format: format,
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
                            if let Some(cause) = device_loss(&error) {
                                return Err(cause);
                            }
                            log::warn!(
                                "nsh-render-windows: cannot show a composition swap chain: {error}"
                            );
                            return Ok(false);
                        }
                        *latency = Latency::new(&chain);
                        if hdr {
                            // The half-float buffer is extended-linear
                            // scRGB; tell the compositor so values above
                            // 1.0 reach an HDR display unchanged.
                            match chain.cast::<IDXGISwapChain3>() {
                                Ok(chain3) => {
                                    if let Err(error) = unsafe {
                                        chain3
                                            .SetColorSpace1(DXGI_COLOR_SPACE_RGB_FULL_G10_NONE_P709)
                                    } {
                                        log::warn!(
                                            "nsh-render-windows: cannot set the HDR swap \
                                             chain's color space: {error}"
                                        );
                                    }
                                }
                                Err(error) => log::warn!(
                                    "nsh-render-windows: the HDR swap chain has no \
                                     IDXGISwapChain3: {error}"
                                ),
                            }
                        }
                        *chains = Some(chain);
                    }
                    Err(error) => {
                        if let Some(cause) = device_loss(&error) {
                            return Err(cause);
                        }
                        log::warn!(
                            "nsh-render-windows: cannot make a {}x{} composition swap chain: {error}",
                            size.width,
                            size.height
                        );
                        return Ok(false);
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
                    if let Some(cause) = device_loss(&error) {
                        return Err(cause);
                    }
                    log::warn!(
                        "nsh-render-windows: cannot resize a composition swap chain: {error}"
                    );
                    *chains = None;
                    *latency = None;
                    return Ok(false);
                }
            }
        }
        let Some(chain) = chains.as_ref() else {
            return Ok(false);
        };
        // SAFETY: a COM call on the live swap chain.
        let buffer: IDXGISurface = match unsafe { chain.GetBuffer(0) } {
            Ok(buffer) => buffer,
            Err(error) => {
                if let Some(cause) = device_loss(&error) {
                    return Err(cause);
                }
                log::warn!("nsh-render-windows: cannot reach a composition buffer: {error}");
                return Ok(false);
            }
        };
        let properties = D2D1_BITMAP_PROPERTIES1 {
            pixelFormat: D2D1_PIXEL_FORMAT {
                format,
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
                if let Some(cause) = device_loss(&error) {
                    return Err(cause);
                }
                log::warn!("nsh-render-windows: cannot target a composition buffer: {error}");
                return Ok(false);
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
        Ok(true)
    }

    /// The viewport is not drawn: the window leaves its visual out of the tree,
    /// so nothing more is presented until it is placed again. Forgets the last
    /// applied placement so the first placement after restoring the window
    /// always re-applies transform, clip, corners and opacity.
    pub(crate) fn hide(&mut self) {
        self.applied = None;
    }
}

#[cfg(test)]
mod tests {
    use nsh_platform_windows::windows::core::{Error as WindowsError, HRESULT};

    use super::*;

    fn hresult(code: i32) -> WindowsError {
        WindowsError::from_hresult(HRESULT(code))
    }

    /// Exactly the three HRESULTs that mean the composed device must be
    /// rebuilt are classified as device loss; an ordinary failure is not.
    #[test]
    fn the_device_loss_hresults_are_classified() {
        for code in [
            DXGI_ERROR_DEVICE_REMOVED,
            DXGI_ERROR_DEVICE_RESET,
            D2DERR_RECREATE_TARGET,
        ] {
            assert!(is_device_loss_code(code), "0x{code:08X} is device loss");
            let error = device_loss(&hresult(code)).expect("a device-loss cause");
            assert_eq!(error.code, codes::DEVICE_LOST);
        }
        for code in [
            0x0000_0000,           // S_OK
            0x8000_4005u32 as i32, // E_FAIL
            0x887A_0006u32 as i32, // DXGI_ERROR_DEVICE_HUNG: not in the set
        ] {
            assert!(!is_device_loss_code(code), "0x{code:08X} is not loss");
            assert!(device_loss(&hresult(code)).is_none());
        }
    }

    /// A permanently lost device gets a bounded number of rebuild attempts,
    /// spaced by a widening backoff, and then stops for good.
    #[test]
    fn the_recovery_budget_backs_off_then_exhausts() {
        let mut loss = LossRecovery::new();
        let now = Instant::now();

        // Every attempt inside the budget is followed by a wait, so a
        // window paint loop cannot hammer `D3D11CreateDevice`.
        for attempt in 1..LossRecovery::MAX_ATTEMPTS {
            assert!(loss.may_attempt(now), "attempt {attempt} may run");
            assert!(
                loss.failed(now),
                "attempt {attempt} leaves budget for another"
            );
            assert!(
                !loss.may_attempt(now),
                "attempt {attempt} backs off before the next"
            );
            let retry_at = loss.retry_at.expect("a failure sets a retry time");
            assert!(retry_at > now, "the retry waits");
            assert_eq!(
                retry_at - now,
                LossRecovery::INITIAL_BACKOFF
                    .saturating_mul(1 << (attempt - 1))
                    .min(LossRecovery::MAX_BACKOFF),
                "the wait doubles up to the cap"
            );
            assert!(
                loss.may_attempt(retry_at),
                "the wait expires into the next attempt"
            );
        }

        // The last attempt spends the budget: `failed` reports that no
        // further rebuild may run.
        assert!(!loss.failed(now));
        assert!(!loss.may_attempt(now));
        assert!(
            !loss.may_attempt(now + Duration::from_secs(60)),
            "the exhausted budget never reopens on its own"
        );
    }

    /// A healthy frame starts a fresh budget, so a loss an hour later is not
    /// treated as part of the episode that exhausted it earlier.
    #[test]
    fn a_healthy_frame_resets_the_recovery_budget() {
        let mut loss = LossRecovery::new();
        let now = Instant::now();
        for _ in 0..LossRecovery::MAX_ATTEMPTS {
            loss.failed(now);
        }
        assert!(!loss.may_attempt(now + Duration::from_secs(60)));
        loss.recovered();
        assert!(loss.may_attempt(now));
        assert_eq!(loss.attempts, 0);
        assert!(!loss.exhausted);
    }

    /// Detecting the loss of the device in use is not a failed rebuild: the
    /// first rebuild runs at once and does not consume the budget. Only a
    /// rebuild that itself fails starts the backoff.
    #[test]
    fn detection_retries_at_once_and_only_a_failed_rebuild_backs_off() {
        let mut loss = LossRecovery::new();
        let now = Instant::now();
        loss.retry_now();
        assert!(loss.may_attempt(now));
        assert_eq!(loss.attempts, 0, "detection spends no attempt");
        assert_eq!(loss.retry_wait(now), None, "no wait after detection");

        assert!(loss.failed(now));
        assert_eq!(loss.attempts, 1, "the failed rebuild is attempt 1");
        assert_eq!(loss.retry_wait(now), Some(LossRecovery::INITIAL_BACKOFF));
        assert!(!loss.may_attempt(now), "the retry waits out the backoff");
    }
}

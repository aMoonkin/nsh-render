//! The main-thread presenter: turns a delivered frame into a GTK texture
//! and answers captures and statistics.

use std::cell::RefCell;
use std::collections::HashMap;
use std::os::fd::{AsRawFd, RawFd};
use std::rc::{Rc, Weak};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, AtomicU64, Ordering},
};

use nsh_platform_linux::gtk4::{gdk, glib, prelude::*};
use nsh_render_component::CaptureRequest;
use nsh_render_core::{
    AlphaMode, EventSink, Frame, FrameDelivery, FrameFormat, MAX_TARGET_SLOTS, PhysicalSize,
    PresentMode, RenderError, RenderEvent, RenderStats, SourceView,
    protocol::{CaptureCommand, capture_ready_json, events},
};

use crate::capabilities;
use crate::capture;
use crate::widget::RenderWidget;

/// Where one presented frame's capture pixels come from: the delivery's
/// frame (readback) or the alpha mode of a DMA-BUF whose delivery moved into
/// its texture's release callback.
#[derive(Clone, Copy)]
enum CaptureSource<'a> {
    Frame(&'a Frame),
    DmaBuf(AlphaMode),
}

/// The main-thread presentation state owned by one host.
pub(crate) struct PresenterCore {
    widget: RenderWidget,
    events: EventSink,
    reports_stats: bool,
    render_scale: f32,
    alpha: AlphaMode,
    /// The attached source view, told once when GTK rejects DMA-BUF frames
    /// so a wgpu source can fall back to CPU readback.
    source_view: Option<Arc<dyn SourceView>>,
    /// Frames the presenter took but could not put on screen.
    present_skipped: u64,
    /// Whether the source has been told this host cannot import DMA-BUF.
    dmabuf_rejected: bool,
    /// The DMA-BUF formats whose import has already failed.
    tried_rgba8: bool,
    tried_bgra8: bool,
    /// A format fallback the source accepted, awaiting frames in that format.
    fallback_requested: Option<FrameFormat>,
    /// Consecutive failures of the old format observed while a format
    /// fallback is pending, before DMA-BUF is rejected outright.
    fallback_failures: u32,
    /// Called once when DMA-BUF presentation is finally rejected, so the
    /// host can shut its DMA-BUF target pool down.
    dmabuf_rejection_listener: Option<Arc<dyn Fn() + Send + Sync>>,
    /// The one-shot `NSH_RENDER_CAPTURE` request, taken by its first frame.
    capture_env: Option<CaptureRequest>,
    /// `capture` commands waiting for the next presented frame.
    captures: Vec<CaptureCommand>,
}

impl PresenterCore {
    pub(crate) fn new(
        widget: RenderWidget,
        events: EventSink,
        reports_stats: bool,
        alpha: AlphaMode,
        capture_env: Option<CaptureRequest>,
    ) -> Self {
        Self {
            widget,
            events,
            reports_stats,
            render_scale: 1.0,
            alpha,
            source_view: None,
            present_skipped: 0,
            dmabuf_rejected: false,
            tried_rgba8: false,
            tried_bgra8: false,
            fallback_requested: None,
            fallback_failures: 0,
            dmabuf_rejection_listener: None,
            capture_env,
            captures: Vec::new(),
        }
    }

    /// Records the attached source view so a rejected DMA-BUF frame can
    /// ask the source to fall back to CPU readback.
    pub(crate) fn set_source_view(&mut self, view: Arc<dyn SourceView>) {
        self.source_view = Some(view);
    }

    /// Registers a callback fired once when DMA-BUF presentation is finally
    /// rejected, so the host can shut its DMA-BUF target pool down.
    pub(crate) fn set_dmabuf_rejection_listener(&mut self, listener: Arc<dyn Fn() + Send + Sync>) {
        self.dmabuf_rejection_listener = Some(listener);
    }

    pub(crate) fn request_capture(&mut self, command: CaptureCommand) {
        self.captures.push(command);
    }

    /// Records a host-side DMA-BUF pool failure (a resize allocation error)
    /// as a DMA-BUF rejection: any queued DMA-BUF frame is dropped, the
    /// error is reported once, the source is told to fall back, and the
    /// rejection listener shuts the pool down.
    pub(crate) fn reject_dmabuf_from_pool(&mut self, error: RenderError) {
        self.finalize_dmabuf_rejection(error);
    }

    pub(crate) fn report(&self, event: RenderEvent) {
        (self.events)(event);
    }

    pub(crate) fn set_render_scale(&mut self, scale: f32) {
        self.render_scale = scale;
    }

    pub(crate) fn clear(&mut self) -> Option<gdk::Texture> {
        self.captures.clear();
        self.widget.clear_texture()
    }

    /// Presents one delivered frame on the GTK main thread and returns any
    /// replaced texture so the caller drops it outside its `RefCell` borrow
    /// (a GTK texture finalizer may run the frame's release hook).
    pub(crate) fn present(&mut self, mut delivery: FrameDelivery) -> Option<gdk::Texture> {
        let serial = delivery.serial();
        let generation = delivery.generation();
        let frame_size = delivery.frame.size();
        let stats = self.reports_stats.then(|| {
            frame_stats(
                &delivery.frame,
                serial,
                generation,
                frame_size,
                self.render_scale,
            )
        });
        let mut presented = false;
        let mut previous = None;
        let mut capture_source = None;
        let is_dmabuf = matches!(delivery.frame, Frame::DmaBuf(_));
        if is_dmabuf {
            if self.dmabuf_rejected {
                // DMA-BUF is already rejected: drop the frame immediately
                // instead of letting a stale sync fd block presentation.
                self.present_skipped += 1;
                drop(delivery);
                return None;
            }
            match capabilities::renderer_dmabuf_support(&self.widget) {
                capabilities::RendererSupport::Unrealized => {
                    log::debug!(
                        "nsh-render-linux: frame {serial} arrived before the widget is \
                         realized; skipping"
                    );
                    self.present_skipped += 1;
                    drop(delivery);
                }
                capabilities::RendererSupport::Unsupported => {
                    let error = RenderError::unavailable(
                        "the active GTK renderer cannot composite DMA-BUF textures",
                    );
                    drop(delivery);
                    self.reject_dmabuf(serial, error);
                }
                capabilities::RendererSupport::Supported => {
                    let Some((alpha, format)) = (match &delivery.frame {
                        Frame::DmaBuf(frame) => Some((frame.alpha(), frame.format())),
                        _ => None,
                    }) else {
                        log::warn!("nsh-render-linux: unsupported frame variant");
                        self.present_skipped += 1;
                        return None;
                    };
                    match self.dmabuf_texture(delivery) {
                        Ok(texture) => {
                            self.fallback_requested = None;
                            self.fallback_failures = 0;
                            previous = self.widget.set_texture(texture);
                            presented = true;
                            capture_source = Some(CaptureSource::DmaBuf(alpha));
                        }
                        Err(error) => {
                            let alternate_supported =
                                alternate_dmabuf_format(format).is_some_and(|alternate| {
                                    capabilities::display_supports_dmabuf_format(
                                        &self.widget.display(),
                                        alternate,
                                        alpha,
                                    )
                                });
                            self.handle_dmabuf_format_failure(
                                serial,
                                error,
                                format,
                                alternate_supported,
                            );
                        }
                    }
                }
            }
        } else {
            match &mut delivery.frame {
                Frame::Readback(readback) => {
                    let expected = (readback.size.width as usize)
                        .checked_mul(readback.size.height as usize)
                        .and_then(|texels| texels.checked_mul(4));
                    let capture_needed = self
                        .capture_env
                        .as_ref()
                        .is_some_and(|capture| capture.wants(serial))
                        || !self.captures.is_empty();
                    if expected == Some(readback.pixels.len()) {
                        let owned = if capture_needed {
                            None
                        } else {
                            Some(std::mem::take(&mut readback.pixels))
                        };
                        match self.memory_texture(readback.size, readback.pixels.as_slice(), owned)
                        {
                            Some(texture) => {
                                previous = self.widget.set_texture(texture);
                                delivery.confirm_presented();
                                presented = true;
                            }
                            None => {
                                log::warn!(
                                    "nsh-render-linux: frame {serial} is not a valid {}x{} \
                                     RGBA8 image",
                                    frame_size.width,
                                    frame_size.height
                                );
                                self.present_skipped += 1;
                            }
                        }
                    } else {
                        log::warn!(
                            "nsh-render-linux: frame {serial} is not a valid {}x{} RGBA8 image",
                            frame_size.width,
                            frame_size.height
                        );
                        self.present_skipped += 1;
                    }
                }
                _ => {
                    log::warn!("nsh-render-linux: unsupported frame variant");
                    self.present_skipped += 1;
                }
            }
            if presented {
                capture_source = Some(CaptureSource::Frame(&delivery.frame));
            }
        }
        if presented {
            if let Some(mut stats) = stats {
                stats.present_skipped = self.present_skipped;
                (self.events)(RenderEvent::Stats(stats));
            }
            if let Some(source) = capture_source {
                self.answer_captures(source, serial);
            }
        }
        previous
    }

    fn reject_dmabuf(&mut self, serial: u64, error: RenderError) {
        log::warn!("nsh-render-linux: cannot present frame {serial}: {error}");
        self.present_skipped += 1;
        self.finalize_dmabuf_rejection(error);
    }

    /// Records a failed DMA-BUF frame and, when the alternate SDR format is
    /// advertised by the display and has not been tried, asks the source to
    /// switch to it before rejecting DMA-BUF entirely.
    fn handle_dmabuf_format_failure(
        &mut self,
        serial: u64,
        error: RenderError,
        format: FrameFormat,
        alternate_supported: bool,
    ) {
        log::warn!("nsh-render-linux: cannot present frame {serial}: {error}");
        self.present_skipped += 1;
        if self.dmabuf_rejected {
            return;
        }
        match format {
            FrameFormat::Rgba8 => self.tried_rgba8 = true,
            FrameFormat::Bgra8 => self.tried_bgra8 = true,
            _ => {}
        }
        if let Some(requested) = self.fallback_requested {
            if format == requested {
                // The requested alternate format also failed: both SDR
                // formats are exhausted, so reject DMA-BUF.
                self.fallback_requested = None;
                self.fallback_failures = 0;
                self.finalize_dmabuf_rejection(error);
                return;
            }
            // A frame of the old format failed while the source is switching
            // to the alternate. Bound those consecutive failures: a source
            // that never delivers the alternate must not wait forever.
            self.fallback_failures = self.fallback_failures.saturating_add(1);
            if self.fallback_failures > u32::try_from(MAX_TARGET_SLOTS).unwrap_or(u32::MAX) {
                self.fallback_requested = None;
                self.fallback_failures = 0;
                self.finalize_dmabuf_rejection(error);
            }
            return;
        }
        if let Some(alternate) = alternate_dmabuf_format(format) {
            let alternate_tried = match alternate {
                FrameFormat::Rgba8 => self.tried_rgba8,
                FrameFormat::Bgra8 => self.tried_bgra8,
                _ => true,
            };
            if !alternate_tried
                && alternate_supported
                && self
                    .source_view
                    .as_ref()
                    .is_some_and(|view| view.fallback_dmabuf_format(alternate))
            {
                self.fallback_requested = Some(alternate);
                self.fallback_failures = 0;
                return;
            }
        }
        self.finalize_dmabuf_rejection(error);
    }

    fn finalize_dmabuf_rejection(&mut self, error: RenderError) {
        if self.dmabuf_rejected {
            return;
        }
        self.dmabuf_rejected = true;
        self.fallback_requested = None;
        self.fallback_failures = 0;
        (self.events)(RenderEvent::Error(error));
        if let Some(view) = &self.source_view {
            view.dmabuf_unsupported();
        }
        if let Some(listener) = &self.dmabuf_rejection_listener {
            listener();
        }
    }

    fn memory_texture(
        &self,
        size: PhysicalSize,
        pixels: &[u8],
        owned: Option<Vec<u8>>,
    ) -> Option<gdk::Texture> {
        let width = i32::try_from(size.width).ok()?;
        let height = i32::try_from(size.height).ok()?;
        if width <= 0 || height <= 0 {
            return None;
        }
        let expected = (size.width as usize)
            .checked_mul(size.height as usize)?
            .checked_mul(4)?;
        let len = owned.as_ref().map_or(pixels.len(), Vec::len);
        if len != expected {
            return None;
        }
        let format = match self.alpha {
            AlphaMode::Opaque => gdk::MemoryFormat::R8g8b8x8,
            AlphaMode::Premultiplied => gdk::MemoryFormat::R8g8b8a8Premultiplied,
            _ => gdk::MemoryFormat::R8g8b8a8,
        };
        let bytes = match owned {
            Some(pixels) => glib::Bytes::from_owned(pixels),
            None => glib::Bytes::from(pixels),
        };
        let texture =
            gdk::MemoryTexture::new(width, height, format, &bytes, size.width as usize * 4);
        Some(texture.upcast())
    }

    /// Imports one DMA-BUF frame into a `GdkDmabufTexture`.
    ///
    /// The delivery itself is kept alive in the texture's release callback
    /// until GTK finalizes the texture, so its plane descriptors stay open
    /// while GSK reads them, the worker's slot hold lasts until the layer is
    /// done, and no duplicate descriptors are retained.
    fn dmabuf_texture(&self, mut delivery: FrameDelivery) -> Result<gdk::Texture, RenderError> {
        let display = self.widget.display();
        let builder = {
            let Frame::DmaBuf(frame) = &mut delivery.frame else {
                return Err(RenderError::invalid(
                    "dmabuf_texture requires a DMA-BUF frame",
                ));
            };
            let sync_fd = frame.take_sync_fd();
            let mut fourcc = capabilities::fourcc_for_format(frame.format()).ok_or_else(|| {
                RenderError::unavailable(format!(
                    "DMA-BUF presentation does not support {:?} frames",
                    frame.format()
                ))
            })?;
            if frame.alpha() == AlphaMode::Opaque
                && let Some(opaque) = capabilities::opaque_fourcc_for_format(frame.format())
                && capabilities::dmabuf_format_supported(&display, opaque, frame.modifier())
            {
                fourcc = opaque;
            }
            if !capabilities::dmabuf_format_supported(&display, fourcc, frame.modifier()) {
                return Err(RenderError::unavailable(format!(
                    "the display does not support DMA-BUF format {fourcc:#010x} with modifier \
                     {:#x}",
                    frame.modifier()
                )));
            }
            let planes = frame.planes();
            let mut builder = gdk::DmabufTextureBuilder::new()
                .set_display(&display)
                .set_width(frame.size().width)
                .set_height(frame.size().height)
                .set_fourcc(fourcc)
                .set_modifier(frame.modifier())
                .set_n_planes(planes.len() as u32)
                .set_premultiplied(frame.alpha() == AlphaMode::Premultiplied);
            for (index, plane) in planes.iter().enumerate() {
                let plane_index = index as u32;
                builder = builder
                    .set_offset(plane_index, plane.offset())
                    .set_stride(plane_index, plane.stride());
                // SAFETY: the delivery owns the plane descriptor and is moved
                // into the texture's release callback below, keeping it open
                // until GTK is done with the texture.
                builder = unsafe { builder.set_fd(plane_index, plane.fd().as_raw_fd()) };
            }
            if let Some(sync_fd) = sync_fd {
                let plane_fds: Vec<RawFd> =
                    planes.iter().map(|plane| plane.fd().as_raw_fd()).collect();
                if !attach_sync_file(&plane_fds, sync_fd.as_raw_fd()) {
                    match poll_sync_fd(sync_fd.as_raw_fd(), SYNC_FD_POLL_TIMEOUT_MS) {
                        Ok(true) => {}
                        Ok(false) => log::debug!(
                            "nsh-render-linux: explicit sync fd timed out after \
                             {SYNC_FD_POLL_TIMEOUT_MS} ms; importing the DMA-BUF anyway"
                        ),
                        Err(error) => log::debug!(
                            "nsh-render-linux: waiting for the explicit sync fd failed: {error}"
                        ),
                    }
                }
                // `sync_fd` closes here; the kernel keeps its own reference
                // from the successful import ioctl.
            }
            builder
        };
        let held = Arc::new(Mutex::new(Some(delivery)));
        let release_held = held.clone();
        // SAFETY: the builder references the descriptors owned by the
        // delivery held in `release_held`; GTK notifies the release callback
        // when it no longer uses them.
        let built = unsafe {
            builder.build_with_release_func(move || {
                let delivery = release_held
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .take();
                drop(delivery);
            })
        };
        match built {
            Ok(texture) => {
                if let Some(delivery) = held
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .as_mut()
                {
                    delivery.confirm_presented();
                }
                Ok(texture)
            }
            Err(error) => {
                let delivery = held
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .take();
                drop(delivery);
                Err(RenderError::unavailable(format!(
                    "GTK could not import the DMA-BUF frame: {error}"
                )))
            }
        }
    }

    fn capture_dmabuf(&self, alpha: AlphaMode) -> Result<capture::CapturedPng, RenderError> {
        let texture = self.widget.texture().ok_or_else(|| {
            RenderError::invalid("capture: the viewport has no presented texture")
        })?;
        capture::capture_texture(&texture, alpha)
    }

    fn capture_now(&self, source: CaptureSource<'_>) -> Result<capture::CapturedPng, RenderError> {
        match source {
            CaptureSource::DmaBuf(alpha) => self.capture_dmabuf(alpha),
            CaptureSource::Frame(frame) => match frame {
                Frame::Readback(_) => capture::capture_frame(frame, self.alpha),
                Frame::DmaBuf(dmabuf) => self.capture_dmabuf(dmabuf.alpha()),
                _ => Err(RenderError::unavailable(
                    "capture: this frame has no pixels to capture",
                )),
            },
        }
    }

    fn answer_captures(&mut self, source: CaptureSource<'_>, serial: u64) {
        if let Some(capture_env) = self.capture_env.take_if(|capture| capture.wants(serial)) {
            match self.capture_now(source) {
                Ok(captured) => match std::fs::write(capture_env.path(), &captured.png) {
                    Ok(()) => log::info!(
                        "nsh-render-linux: wrote the frame capture to {}",
                        capture_env.path().display()
                    ),
                    Err(error) => {
                        log::warn!("cannot write {}: {error}", capture_env.path().display())
                    }
                },
                Err(error) => log::warn!("{error}"),
            }
        }
        let commands: Vec<CaptureCommand> = std::mem::take(&mut self.captures);
        for command in commands {
            match self.capture_now(source) {
                Ok(captured) => {
                    let (path, png) = match &command.path {
                        Some(path) => match std::fs::write(path, &captured.png) {
                            Ok(()) => (Some(path.as_str()), None),
                            Err(error) => {
                                (self.events)(RenderEvent::Error(RenderError::invalid(format!(
                                    "capture: cannot write {path}: {error}"
                                ))));
                                continue;
                            }
                        },
                        None => (None, Some(captured.png.as_slice())),
                    };
                    (self.events)(RenderEvent::Business {
                        name: events::CAPTURE_READY.into(),
                        data: capture_ready_json(
                            command.request_id,
                            captured.width,
                            captured.height,
                            path,
                            png,
                        ),
                    });
                }
                Err(error) => (self.events)(RenderEvent::Error(error)),
            }
        }
    }
}

impl Drop for PresenterCore {
    fn drop(&mut self) {
        // Clearing the texture here makes the teardown explicit even when
        // another owner still holds a widget clone; the texture's release
        // callback later releases its descriptors and held delivery.
        let previous = self.widget.clear_texture();
        drop(previous);
    }
}

/// The alternate SDR DMA-BUF format to try after a format/build rejection.
fn alternate_dmabuf_format(format: FrameFormat) -> Option<FrameFormat> {
    match format {
        FrameFormat::Rgba8 => Some(FrameFormat::Bgra8),
        FrameFormat::Bgra8 => Some(FrameFormat::Rgba8),
        _ => None,
    }
}

#[repr(C)]
struct DmaBufImportSyncFile {
    flags: u32,
    fd: i32,
}

/// `DMA_BUF_SYNC_WRITE` from linux/dma-buf.h.
const DMA_BUF_SYNC_WRITE: u32 = 1 << 1;
/// `DMA_BUF_IOCTL_IMPORT_SYNC_FILE`
/// (`_IOW('b', 3, struct dma_buf_import_sync_file)`).
const DMA_BUF_IOCTL_IMPORT_SYNC_FILE: libc::Ioctl = 0x4008_6203 as libc::Ioctl;
/// How long the fallback poll waits for an unsupported DMA-BUF sync import.
const SYNC_FD_POLL_TIMEOUT_MS: i32 = 1000;

fn import_sync_file(plane_fd: RawFd, sync_fd: RawFd) -> std::io::Result<()> {
    let request = DmaBufImportSyncFile {
        flags: DMA_BUF_SYNC_WRITE,
        fd: sync_fd,
    };
    loop {
        // SAFETY: `plane_fd` is a live DMA-BUF descriptor and `request` is a
        // fully initialised `dma_buf_import_sync_file`.
        let result = unsafe { libc::ioctl(plane_fd, DMA_BUF_IOCTL_IMPORT_SYNC_FILE, &request) };
        if result == 0 {
            return Ok(());
        }
        let error = std::io::Error::last_os_error();
        if error.kind() == std::io::ErrorKind::Interrupted {
            continue;
        }
        return Err(error);
    }
}

/// Attaches `sync_fd` to each plane through `DMA_BUF_IOCTL_IMPORT_SYNC_FILE`.
/// Returns `false` when the kernel or buffer does not support the import and
/// the caller must fall back to polling `sync_fd`.
fn attach_sync_file(plane_fds: &[RawFd], sync_fd: RawFd) -> bool {
    for &plane_fd in plane_fds {
        match import_sync_file(plane_fd, sync_fd) {
            Ok(()) => {}
            Err(error) => {
                if !matches!(
                    error.raw_os_error(),
                    Some(libc::ENOTTY | libc::EINVAL | libc::EOPNOTSUPP | libc::ENOSYS)
                ) {
                    log::debug!("nsh-render-linux: DMA_BUF_IOCTL_IMPORT_SYNC_FILE failed: {error}");
                }
                return false;
            }
        }
    }
    true
}

/// Polls `sync_fd` for readability, retrying on `EINTR` against one overall
/// deadline. Returns `Ok(true)` when signalled and `Ok(false)` on timeout.
fn poll_sync_fd(sync_fd: RawFd, timeout_ms: i32) -> std::io::Result<bool> {
    let deadline = (timeout_ms >= 0).then(|| {
        std::time::Instant::now()
            + std::time::Duration::from_millis(u64::try_from(timeout_ms).unwrap_or(0))
    });
    let mut pollfd = libc::pollfd {
        fd: sync_fd,
        events: libc::POLLIN,
        revents: 0,
    };
    loop {
        let remaining = match deadline {
            Some(deadline) => {
                let now = std::time::Instant::now();
                if now >= deadline {
                    0
                } else {
                    let ms = deadline.saturating_duration_since(now).as_millis().max(1);
                    i32::try_from(ms).unwrap_or(i32::MAX)
                }
            }
            None => -1,
        };
        pollfd.revents = 0;
        // SAFETY: `pollfd` is a valid one-element poll array.
        let result = unsafe { libc::poll(&mut pollfd, 1, remaining) };
        if result > 0 {
            if pollfd.revents & libc::POLLNVAL != 0 {
                return Err(std::io::Error::from_raw_os_error(libc::EBADF));
            }
            if pollfd.revents & libc::POLLERR != 0 {
                return Err(std::io::Error::from_raw_os_error(libc::EIO));
            }
            if pollfd.revents & libc::POLLIN != 0 {
                return Ok(true);
            }
            if remaining == 0 {
                return Ok(false);
            }
            continue;
        }
        if result == 0 {
            return Ok(false);
        }
        let error = std::io::Error::last_os_error();
        if error.kind() == std::io::ErrorKind::Interrupted {
            if deadline.is_some_and(|deadline| std::time::Instant::now() >= deadline) {
                return Ok(false);
            }
            continue;
        }
        return Err(error);
    }
}

/// The statistics one presented frame reports: how it reached the screen
/// and the bytes copied for it.
pub(crate) fn frame_stats(
    frame: &Frame,
    serial: u64,
    generation: u64,
    size: PhysicalSize,
    render_scale: f32,
) -> RenderStats {
    let bytes_per_texel = match frame {
        Frame::Readback(_) => 4,
        Frame::DmaBuf(frame) => frame.format().bytes_per_texel(),
        _ => 4,
    };
    let mut stats = RenderStats {
        displayed: serial,
        generation,
        target: size,
        target_bytes: u64::from(size.width)
            .saturating_mul(u64::from(size.height))
            .saturating_mul(u64::from(bytes_per_texel.max(1))),
        render_scale,
        ..RenderStats::default()
    };
    match frame {
        Frame::Readback(frame) => {
            stats.present_mode = if frame.is_uploaded() {
                PresentMode::Upload
            } else {
                PresentMode::Readback
            };
            stats.readback_bytes = frame.pixels.len() as u64;
        }
        Frame::DmaBuf(_) => {
            stats.present_mode = PresentMode::DmaBuf;
            stats.readback_bytes = 0;
        }
        _ => {}
    }
    stats
}

thread_local! {
    /// The live main-thread presenters on this thread, by id. The mailbox
    /// schedules a flush on the GTK main context, which looks the core up
    /// here; no raw pointer or non-`Send` handle crosses threads.
    static PRESENTERS: RefCell<HashMap<u64, Weak<RefCell<PresenterCore>>>> =
        RefCell::new(HashMap::new());
}

static NEXT_PRESENTER_ID: AtomicU64 = AtomicU64::new(1);

/// A cloneable handle to the host's main-thread presenter.
#[derive(Clone)]
pub(crate) struct MainThreadPresenter {
    id: u64,
    alive: Arc<AtomicBool>,
}

impl MainThreadPresenter {
    /// Builds a presenter handle registered under a fresh id for `core`,
    /// which the host keeps alive while `alive` is set.
    pub(crate) fn new(core: &Rc<RefCell<PresenterCore>>, alive: Arc<AtomicBool>) -> Self {
        let id = NEXT_PRESENTER_ID.fetch_add(1, Ordering::Relaxed);
        PRESENTERS.with(|presenters| {
            presenters.borrow_mut().insert(id, Rc::downgrade(core));
        });
        Self { id, alive }
    }

    /// The registry key removed when the host tears down.
    pub(crate) fn id(&self) -> u64 {
        self.id
    }

    /// Presents one frame. Runs on the GTK main context, where the mailbox
    /// schedules every drain.
    pub(crate) fn present(&self, delivery: FrameDelivery) {
        if !self.alive.load(Ordering::Acquire) {
            return;
        }
        let core =
            PRESENTERS.with(|presenters| presenters.borrow().get(&self.id).and_then(Weak::upgrade));
        if let Some(core) = core {
            let previous = core.borrow_mut().present(delivery);
            drop(previous);
        }
    }
}

/// Removes the presenter registered under `id` when a host tears down.
pub(crate) fn unregister(id: u64) {
    PRESENTERS.with(|presenters| {
        presenters.borrow_mut().remove(&id);
    });
}

#[cfg(test)]
mod tests {
    use std::os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd};
    use std::sync::Mutex;
    use std::time::{Duration, Instant};

    use nsh_platform_linux::gtk4::{self as gtk, glib};
    use nsh_render_component::forward_event;
    use nsh_render_core::{
        ColorSpace, DmaBufFrame, DmaBufPlane, FrameFormat, FrameOutlet, PhysicalSize, RenderFrame,
    };
    use serde_json::Value as JsonValue;

    use super::*;

    fn test_fd() -> OwnedFd {
        let (stream, _peer) = std::os::unix::net::UnixStream::pair().unwrap();
        stream.as_fd().try_clone_to_owned().unwrap()
    }

    /// `_IOW('u', 0x42, struct udmabuf_create)` from linux/udmabuf.h.
    const UDMABUF_CREATE: libc::Ioctl = 0x4018_7542 as libc::Ioctl;
    /// `UDMABUF_FLAGS_CLOEXEC` from linux/udmabuf.h.
    const UDMABUF_FLAGS_CLOEXEC: u32 = 0x01;

    #[repr(C)]
    struct UdmabufCreate {
        memfd: u32,
        flags: u32,
        offset: u64,
        size: u64,
    }

    /// Builds a real DMA-BUF frame backed by udmabuf with `pixels` copied
    /// into its memfd. Returns `Ok(None)` when `/dev/udmabuf` is not
    /// available in this environment.
    fn udmabuf_frame(size: PhysicalSize, pixels: &[u8]) -> Result<Option<Frame>, String> {
        let stride = size.width.checked_mul(4).ok_or("too wide")?;
        let len = usize::try_from(stride)
            .map_err(|_| "stride does not fit usize".to_owned())?
            .checked_mul(usize::try_from(size.height).map_err(|_| "height does not fit")?)
            .ok_or("too tall")?;
        // SAFETY: a plain query of the process's page size.
        let page_size = match usize::try_from(unsafe { libc::sysconf(libc::_SC_PAGESIZE) }) {
            Ok(size) if size > 0 => size,
            _ => 4096,
        };
        if pixels.len() != len || len % page_size != 0 {
            return Err(format!("udmabuf needs page-sized storage for {len} bytes"));
        }
        let udmabuf = match std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open("/dev/udmabuf")
        {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => return Ok(None),
            Err(error) => return Err(format!("open /dev/udmabuf: {error}")),
        };
        // SAFETY: the C string is static and valid; memfd_create returns a
        // new descriptor or -1.
        let memfd = unsafe {
            libc::memfd_create(
                c"nsh-render-dmabuf-test".as_ptr(),
                libc::MFD_CLOEXEC | libc::MFD_ALLOW_SEALING,
            )
        };
        if memfd < 0 {
            return Err(format!("memfd_create: {}", std::io::Error::last_os_error()));
        }
        // SAFETY: `memfd` is a freshly created descriptor owned here.
        let memfd = unsafe { OwnedFd::from_raw_fd(memfd) };
        // SAFETY: `memfd` is live; ftruncate sizes the file.
        if unsafe { libc::ftruncate(memfd.as_raw_fd(), len as libc::off_t) } != 0 {
            return Err(format!(
                "ftruncate memfd: {}",
                std::io::Error::last_os_error()
            ));
        }
        let mut written = 0;
        while written < len {
            // SAFETY: `memfd` is live and the remaining slice is readable.
            let count = unsafe {
                libc::pwrite(
                    memfd.as_raw_fd(),
                    pixels[written..].as_ptr().cast(),
                    len - written,
                    written as libc::off_t,
                )
            };
            if count <= 0 {
                return Err(format!("pwrite memfd: {}", std::io::Error::last_os_error()));
            }
            written += count as usize;
        }
        // SAFETY: `memfd` is live; sealing shrink pins the file size for
        // udmabuf, which rejects an unsealed memfd with EINVAL.
        if unsafe { libc::fcntl(memfd.as_raw_fd(), libc::F_ADD_SEALS, libc::F_SEAL_SHRINK) } < 0 {
            return Err(format!("seal memfd: {}", std::io::Error::last_os_error()));
        }
        let create = UdmabufCreate {
            memfd: memfd.as_raw_fd() as u32,
            flags: UDMABUF_FLAGS_CLOEXEC,
            offset: 0,
            size: len as u64,
        };
        // SAFETY: the ioctl is UDMABUF_CREATE on the udmabuf device with a
        // valid create request; it returns a new DMA-BUF descriptor.
        let dmabuf = unsafe { libc::ioctl(udmabuf.as_raw_fd(), UDMABUF_CREATE, &create) };
        if dmabuf < 0 {
            let error = std::io::Error::last_os_error();
            if matches!(
                error.raw_os_error(),
                Some(libc::EPERM | libc::EACCES | libc::ENODEV | libc::ENOSYS)
            ) {
                return Ok(None);
            }
            return Err(format!("UDMABUF_CREATE: {error}"));
        }
        // SAFETY: the ioctl returned a new descriptor owned here.
        let dmabuf = unsafe { OwnedFd::from_raw_fd(dmabuf) };
        let frame = DmaBufFrame::new(
            size,
            FrameFormat::Rgba8,
            ColorSpace::Srgb,
            AlphaMode::Opaque,
            0,
            vec![DmaBufPlane::new(dmabuf, 0, stride)],
        )
        .map_err(|error| format!("DmaBufFrame::new: {error}"))?;
        Ok(Some(Frame::DmaBuf(frame)))
    }

    fn pixel_at(png: &[u8], x: usize, y: usize, width: usize) -> [u8; 4] {
        let decoder = png::Decoder::new(std::io::Cursor::new(png));
        let mut reader = decoder.read_info().expect("a readable PNG");
        let mut pixels = vec![0; reader.output_buffer_size().expect("a known size")];
        let info = reader.next_frame(&mut pixels).expect("one frame");
        assert_eq!(info.width as usize, width);
        let start = (y * width + x) * 4;
        pixels[start..start + 4].try_into().expect("one RGBA pixel")
    }

    #[test]
    fn a_presented_frame_becomes_a_memory_texture_and_reports_its_mode() {
        crate::test_support::run(|| {
            let widget = RenderWidget::new();
            let events = Arc::new(Mutex::new(Vec::new()));
            let event_sink = forward_event({
                let events = events.clone();
                move |name, data: JsonValue| {
                    events
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .push((name.to_owned(), data));
                }
            });
            let core = Rc::new(RefCell::new(PresenterCore::new(
                widget.clone(),
                event_sink,
                true,
                AlphaMode::Opaque,
                None,
            )));
            let delivery: Arc<Mutex<Option<FrameDelivery>>> = Arc::new(Mutex::new(None));
            let outlet = FrameOutlet::new({
                let delivery = delivery.clone();
                Arc::new(move |incoming: FrameDelivery| {
                    *delivery.lock().unwrap_or_else(|e| e.into_inner()) = Some(incoming);
                })
            });
            let size = PhysicalSize::new(2, 2);
            outlet.present(Frame::Readback(RenderFrame::new(vec![0x7F; 16], size)));
            let queued = delivery
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .take()
                .expect("the outlet delivered a frame");
            let previous = core.borrow_mut().present(queued);
            drop(previous);
            assert!(widget.has_texture(), "presenting sets the widget texture");
            let events = events.lock().unwrap_or_else(|e| e.into_inner());
            let (_, stats) = events
                .iter()
                .rev()
                .find(|(name, _)| name == events::FRAME_STATS)
                .expect("frameStats was emitted");
            assert_eq!(stats["presentMode"], "readback");
            assert_eq!(stats["readbackBytes"], 16);
        });
    }

    #[test]
    fn a_dma_buf_format_fallback_runs_once_before_dmabuf_unsupported() {
        crate::test_support::run(|| {
            struct NegotiatingView {
                fallbacks: Mutex<Vec<FrameFormat>>,
                unsupported: std::sync::atomic::AtomicUsize,
                accept: bool,
            }
            impl SourceView for NegotiatingView {
                fn set_visible(&self, _visible: bool) {}
                fn resize(&self, _size: PhysicalSize) {}
                fn shutdown(&self) {}
                fn dmabuf_unsupported(&self) {
                    self.unsupported
                        .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
                }
                fn fallback_dmabuf_format(&self, alternate: FrameFormat) -> bool {
                    self.fallbacks
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .push(alternate);
                    self.accept
                }
            }
            let widget = RenderWidget::new();
            let errors = Arc::new(Mutex::new(0_usize));
            let event_sink = forward_event({
                let errors = errors.clone();
                move |name, _data: JsonValue| {
                    if name == events::ERROR {
                        *errors.lock().unwrap_or_else(|e| e.into_inner()) += 1;
                    }
                }
            });
            let mut core = PresenterCore::new(widget, event_sink, true, AlphaMode::Opaque, None);
            let view = Arc::new(NegotiatingView {
                fallbacks: Mutex::new(Vec::new()),
                unsupported: std::sync::atomic::AtomicUsize::new(0),
                accept: true,
            });
            core.set_source_view(view.clone());
            let failure = || RenderError::unavailable("realized renderer rejected the format");

            core.handle_dmabuf_format_failure(1, failure(), FrameFormat::Rgba8, true);
            assert_eq!(
                *view.fallbacks.lock().unwrap_or_else(|e| e.into_inner()),
                vec![FrameFormat::Bgra8]
            );
            assert_eq!(
                view.unsupported.load(std::sync::atomic::Ordering::Acquire),
                0
            );
            assert!(!core.dmabuf_rejected);

            // Another frame of the same rejected format while the fallback
            // is pending neither re-asks nor rejects DMA-BUF.
            core.handle_dmabuf_format_failure(2, failure(), FrameFormat::Rgba8, true);
            assert_eq!(
                *view.fallbacks.lock().unwrap_or_else(|e| e.into_inner()),
                vec![FrameFormat::Bgra8]
            );
            assert_eq!(
                view.unsupported.load(std::sync::atomic::Ordering::Acquire),
                0
            );

            // The alternate format also fails: both formats are tried, so
            // the source is finally told DMA-BUF is unsupported.
            core.handle_dmabuf_format_failure(3, failure(), FrameFormat::Bgra8, true);
            assert_eq!(
                *view.fallbacks.lock().unwrap_or_else(|e| e.into_inner()),
                vec![FrameFormat::Bgra8]
            );
            assert_eq!(
                view.unsupported.load(std::sync::atomic::Ordering::Acquire),
                1
            );
            assert!(core.dmabuf_rejected);
            assert_eq!(*errors.lock().unwrap_or_else(|e| e.into_inner()), 1);
        });
    }

    #[test]
    fn a_refused_format_fallback_rejects_dmabuf_immediately() {
        crate::test_support::run(|| {
            struct RefusingView {
                fallbacks: Mutex<Vec<FrameFormat>>,
                unsupported: std::sync::atomic::AtomicUsize,
            }
            impl SourceView for RefusingView {
                fn set_visible(&self, _visible: bool) {}
                fn resize(&self, _size: PhysicalSize) {}
                fn shutdown(&self) {}
                fn dmabuf_unsupported(&self) {
                    self.unsupported
                        .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
                }
                fn fallback_dmabuf_format(&self, alternate: FrameFormat) -> bool {
                    self.fallbacks
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .push(alternate);
                    false
                }
            }
            let widget = RenderWidget::new();
            let event_sink = forward_event(|_, _: JsonValue| {});
            let mut core = PresenterCore::new(widget, event_sink, true, AlphaMode::Opaque, None);
            let view = Arc::new(RefusingView {
                fallbacks: Mutex::new(Vec::new()),
                unsupported: std::sync::atomic::AtomicUsize::new(0),
            });
            core.set_source_view(view.clone());
            core.handle_dmabuf_format_failure(
                1,
                RenderError::unavailable("rejected"),
                FrameFormat::Rgba8,
                true,
            );
            assert_eq!(
                *view.fallbacks.lock().unwrap_or_else(|e| e.into_inner()),
                vec![FrameFormat::Bgra8]
            );
            assert_eq!(
                view.unsupported.load(std::sync::atomic::Ordering::Acquire),
                1
            );
            assert!(core.dmabuf_rejected);
        });
    }

    #[test]
    fn sync_file_import_falls_back_to_polling() {
        use std::io::Write;
        // The ioctl encoding matches `_IOW('b', 3, struct dma_buf_import_sync_file)`.
        assert_eq!(DMA_BUF_IOCTL_IMPORT_SYNC_FILE as i64, 0x4008_6203_i64);
        let (stream, mut peer) = std::os::unix::net::UnixStream::pair().unwrap();
        stream.set_nonblocking(true).unwrap();
        // A socket is not a DMA-BUF: the import ioctl fails with unsupported
        // and the caller falls back to polling the sync fd.
        assert!(!attach_sync_file(&[stream.as_raw_fd()], peer.as_raw_fd()));
        // An empty socket times out quickly; writing makes it readable.
        assert!(!poll_sync_fd(stream.as_raw_fd(), 0).unwrap());
        peer.write_all(b"x").unwrap();
        assert!(poll_sync_fd(stream.as_raw_fd(), 100).unwrap());
    }

    #[test]
    fn a_dma_buf_frame_reports_dma_buf_without_readback_bytes() {
        let size = PhysicalSize::new(4, 2);
        let dmabuf = DmaBufFrame::new(
            size,
            FrameFormat::Rgba8,
            ColorSpace::Srgb,
            AlphaMode::Opaque,
            0,
            vec![DmaBufPlane::new(test_fd(), 0, 16)],
        )
        .expect("a valid DMA-BUF frame");
        let frame = Frame::DmaBuf(dmabuf);
        let stats = frame_stats(&frame, 3, 1, size, 1.0);
        assert_eq!(stats.present_mode, PresentMode::DmaBuf);
        assert_eq!(stats.readback_bytes, 0);
        assert_eq!(stats.target, size);
    }

    #[test]
    fn a_rejected_dma_buf_frame_keeps_the_previous_texture_and_reports_an_error() {
        crate::test_support::run(|| {
            let widget = RenderWidget::new();
            let window = gtk::Window::new();
            window.set_default_size(2, 2);
            window.set_child(Some(&widget));
            window.present();
            let context = glib::MainContext::default();
            let deadline = Instant::now() + Duration::from_secs(5);
            while Instant::now() < deadline {
                let _ = context.iteration(false);
                if widget.is_mapped()
                    && widget
                        .native()
                        .and_then(|native| native.renderer())
                        .is_some()
                {
                    break;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            if !widget.is_mapped()
                || widget
                    .native()
                    .and_then(|native| native.renderer())
                    .is_none()
            {
                eprintln!("skipping rejected DMA-BUF test: no realized GTK renderer");
                window.close();
                return;
            }
            let events = Arc::new(Mutex::new(Vec::new()));
            let event_sink = forward_event({
                let events = events.clone();
                move |name, data: JsonValue| {
                    events
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .push((name.to_owned(), data));
                }
            });
            struct TestView(std::sync::atomic::AtomicBool);
            impl SourceView for TestView {
                fn set_visible(&self, _visible: bool) {}
                fn resize(&self, _size: PhysicalSize) {}
                fn shutdown(&self) {}
                fn dmabuf_unsupported(&self) {
                    self.0.store(true, std::sync::atomic::Ordering::Release);
                }
            }
            let view = Arc::new(TestView(std::sync::atomic::AtomicBool::new(false)));
            let core = Rc::new(RefCell::new(PresenterCore::new(
                widget.clone(),
                event_sink,
                true,
                AlphaMode::Opaque,
                None,
            )));
            core.borrow_mut().set_source_view(view.clone());
            let delivery: Arc<Mutex<Option<FrameDelivery>>> = Arc::new(Mutex::new(None));
            let outlet = FrameOutlet::new({
                let delivery = delivery.clone();
                Arc::new(move |incoming: FrameDelivery| {
                    *delivery.lock().unwrap_or_else(|e| e.into_inner()) = Some(incoming);
                })
            });
            let size = PhysicalSize::new(2, 2);
            outlet.present(Frame::Readback(RenderFrame::new(vec![0x7F; 16], size)));
            let queued = delivery
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .take()
                .expect("a readback delivery");
            let previous = core.borrow_mut().present(queued);
            drop(previous);
            assert!(widget.has_texture());

            let before = events.lock().unwrap_or_else(|e| e.into_inner()).len();
            let dmabuf = DmaBufFrame::new(
                size,
                FrameFormat::Rgba8,
                ColorSpace::Srgb,
                AlphaMode::Opaque,
                u64::MAX,
                vec![DmaBufPlane::new(test_fd(), 0, 8)],
            )
            .expect("a valid DMA-BUF frame");
            outlet.present(Frame::DmaBuf(dmabuf));
            let queued = delivery
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .take()
                .expect("a DMA-BUF delivery");
            let previous = core.borrow_mut().present(queued);
            drop(previous);

            let guard = events.lock().unwrap_or_else(|e| e.into_inner());
            let new_events = &guard[before..];
            assert!(
                new_events.iter().any(|(name, data)| {
                    name == events::ERROR && data["code"] == "ERR_FEATURE_UNAVAILABLE_ON_PLATFORM"
                }),
                "the import failure is reported: {new_events:?}"
            );
            assert!(
                widget.has_texture(),
                "a rejected DMA-BUF frame leaves the previous texture on screen"
            );
            assert!(
                !new_events
                    .iter()
                    .any(|(name, _)| name == events::FRAME_STATS),
                "a rejected frame emits no frameStats: {new_events:?}"
            );
            assert!(
                view.0.load(std::sync::atomic::Ordering::Acquire),
                "the source is asked to fall back from DMA-BUF"
            );
            drop(guard);

            // The next presented frame reports the rejected frame as
            // skipped alongside its own statistics.
            outlet.present(Frame::Readback(RenderFrame::new(vec![0x7F; 16], size)));
            let queued = delivery
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .take()
                .expect("a readback delivery");
            let previous = core.borrow_mut().present(queued);
            drop(previous);
            let events = events.lock().unwrap_or_else(|e| e.into_inner());
            let (_, stats) = events
                .iter()
                .rev()
                .find(|(name, _)| name == events::FRAME_STATS)
                .expect("frameStats was emitted for the presented frame");
            assert_eq!(stats["presentMode"], "readback");
            assert_eq!(stats["presentSkipped"], 1);
            window.close();
        });
    }

    #[test]
    fn a_gpu_readback_reports_readback_bytes() {
        let size = PhysicalSize::new(4, 2);
        let frame = Frame::Readback(RenderFrame::new(vec![0; 32], size));
        let stats = frame_stats(&frame, 5, 2, size, 1.0);
        assert_eq!(stats.displayed, 5);
        assert_eq!(stats.generation, 2);
        assert_eq!(stats.present_mode, PresentMode::Readback);
        assert_eq!(stats.readback_bytes, 32);
        assert_eq!(stats.target_bytes, 32);
        assert_eq!(stats.target, size);
    }

    #[test]
    fn a_cpu_upload_reports_upload_mode() {
        let size = PhysicalSize::new(4, 2);
        let frame = Frame::Readback(RenderFrame::uploaded(vec![0; 32], size));
        let stats = frame_stats(&frame, 1, 0, size, 1.0);
        assert_eq!(stats.present_mode, PresentMode::Upload);
        assert_eq!(stats.readback_bytes, 32);
    }

    #[test]
    fn a_valid_dmabuf_frame_is_imported_and_captures_its_pixels() {
        crate::test_support::run(|| {
            let widget = RenderWidget::new();
            let window = gtk::Window::new();
            window.set_default_size(64, 64);
            window.set_child(Some(&widget));
            window.present();
            let context = glib::MainContext::default();
            let deadline = Instant::now() + Duration::from_secs(5);
            while Instant::now() < deadline {
                let _ = context.iteration(false);
                if widget.is_mapped()
                    && widget
                        .native()
                        .and_then(|native| native.renderer())
                        .is_some()
                {
                    break;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            if !widget.is_mapped()
                || widget
                    .native()
                    .and_then(|native| native.renderer())
                    .is_none()
            {
                eprintln!("skipping GTK DMA-BUF import test: no realized GTK renderer");
                window.close();
                return;
            }
            let fourcc = capabilities::fourcc_for_format(FrameFormat::Rgba8).expect("RGBA8 fourcc");
            if !matches!(
                capabilities::renderer_dmabuf_support(&widget),
                capabilities::RendererSupport::Supported
            ) || !capabilities::dmabuf_format_supported(&widget.display(), fourcc, 0)
            {
                eprintln!(
                    "skipping GTK DMA-BUF import test: the active renderer/display cannot \
                     import linear ABGR8888"
                );
                window.close();
                return;
            }
            let (width, height) = (64_usize, 64_usize);
            let mut pixels = vec![0_u8; width * height * 4];
            let colors = [
                [10_u8, 20, 30, 255],
                [40, 50, 60, 255],
                [70, 80, 90, 255],
                [200, 100, 50, 255],
            ];
            for y in 0..height {
                for x in 0..width {
                    let quadrant =
                        (usize::from(y >= height / 2) << 1) | usize::from(x >= width / 2);
                    let start = (y * width + x) * 4;
                    pixels[start..start + 4].copy_from_slice(&colors[quadrant]);
                }
            }
            let size = PhysicalSize::new(width as u32, height as u32);
            let Some(frame) = udmabuf_frame(size, &pixels).expect("udmabuf frame") else {
                eprintln!("skipping GTK DMA-BUF import test: /dev/udmabuf is unavailable");
                window.close();
                return;
            };

            let events = Arc::new(Mutex::new(Vec::new()));
            let event_sink = forward_event({
                let events = events.clone();
                move |name, data: JsonValue| {
                    events
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .push((name.to_owned(), data));
                }
            });
            let core = Rc::new(RefCell::new(PresenterCore::new(
                widget.clone(),
                event_sink,
                true,
                AlphaMode::Opaque,
                None,
            )));
            let delivery: Arc<Mutex<Option<FrameDelivery>>> = Arc::new(Mutex::new(None));
            let outlet = FrameOutlet::new({
                let delivery = delivery.clone();
                Arc::new(move |incoming: FrameDelivery| {
                    *delivery.lock().unwrap_or_else(|e| e.into_inner()) = Some(incoming);
                })
            });
            outlet.present(frame);
            let queued = delivery
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .take()
                .expect("a DMA-BUF delivery");
            let previous = core.borrow_mut().present(queued);
            drop(previous);

            let events = events.lock().unwrap_or_else(|e| e.into_inner());
            assert!(
                !events.iter().any(|(name, _)| name == events::ERROR),
                "the DMA-BUF import succeeded: {events:?}"
            );
            let (_, stats) = events
                .iter()
                .rev()
                .find(|(name, _)| name == events::FRAME_STATS)
                .expect("frameStats was emitted");
            assert_eq!(stats["presentMode"], "dmaBuf");
            assert_eq!(stats["readbackBytes"], 0);
            drop(events);
            assert!(widget.has_texture(), "the imported texture is shown");
            let texture = widget.texture().expect("the presented DMA-BUF texture");
            let captured = capture::capture_texture(&texture, AlphaMode::Opaque)
                .expect("download the imported DMA-BUF texture");
            assert_eq!((captured.width, captured.height), (64, 64));
            for (x, y, expected) in [
                (0, 0, colors[0]),
                (63, 0, colors[1]),
                (0, 63, colors[2]),
                (63, 63, colors[3]),
            ] {
                let actual = pixel_at(&captured.png, x, y, 64);
                for (actual, expected) in actual.into_iter().zip(expected) {
                    assert!(
                        actual.abs_diff(expected) <= 2,
                        "pixel ({x},{y}) is {actual} instead of {expected}"
                    );
                }
            }
            window.close();
        });
    }
}

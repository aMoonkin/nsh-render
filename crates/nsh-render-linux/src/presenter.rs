//! The main-thread presenter: turns a delivered frame into a GTK texture
//! and answers captures and statistics.

use std::cell::RefCell;
use std::os::fd::{AsRawFd, OwnedFd};
use std::rc::Rc;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

use nsh_platform_linux::gtk4::{gdk, glib, prelude::*};
use nsh_render_component::CaptureRequest;
use nsh_render_core::{
    AlphaMode, DmaBufFrame, EventSink, Frame, FrameDelivery, PhysicalSize, PresentMode,
    RenderError, RenderEvent, RenderStats,
    protocol::{CaptureCommand, capture_ready_json, events},
};

use crate::capabilities;
use crate::capture;
use crate::widget::RenderWidget;

/// The main-thread presentation state owned by one host.
pub(crate) struct PresenterCore {
    widget: RenderWidget,
    events: EventSink,
    reports_stats: bool,
    render_scale: f32,
    alpha: AlphaMode,
    bytes_per_texel: u32,
    /// Duplicated DMA-BUF descriptors kept alive while the widget shows the
    /// texture built from them. Cleared only after the texture is replaced.
    dmabuf_keepalive: Option<Vec<OwnedFd>>,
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
        bytes_per_texel: u32,
        capture_env: Option<CaptureRequest>,
    ) -> Self {
        Self {
            widget,
            events,
            reports_stats,
            render_scale: 1.0,
            alpha,
            bytes_per_texel,
            dmabuf_keepalive: None,
            capture_env,
            captures: Vec::new(),
        }
    }

    pub(crate) fn request_capture(&mut self, command: CaptureCommand) {
        self.captures.push(command);
    }

    pub(crate) fn report(&self, event: RenderEvent) {
        (self.events)(event);
    }

    pub(crate) fn set_render_scale(&mut self, scale: f32) {
        self.render_scale = scale;
    }

    pub(crate) fn clear(&mut self) {
        self.widget.clear_texture();
        self.dmabuf_keepalive = None;
        self.captures.clear();
    }

    /// Presents one delivered frame on the GTK main thread and drops the
    /// delivery when done, releasing its credit or slot.
    pub(crate) fn present(&mut self, mut delivery: FrameDelivery) {
        let serial = delivery.serial();
        let frame_size = delivery.frame.size();
        let mut presented = false;
        match &delivery.frame {
            Frame::Readback(readback) => match self.memory_texture(readback) {
                Some(texture) => {
                    self.widget.set_texture(texture);
                    self.dmabuf_keepalive = None;
                    delivery.confirm_presented();
                    presented = true;
                }
                None => log::warn!(
                    "nsh-render-linux: frame {serial} is not a valid {}x{} RGBA8 image",
                    frame_size.width,
                    frame_size.height
                ),
            },
            Frame::DmaBuf(dmabuf) => match self.dmabuf_texture(dmabuf) {
                Ok((texture, keepalive)) => {
                    // Install the new texture before swapping the descriptor
                    // keepalive: the widget drops the old texture first, so
                    // the old descriptors stay valid until it is gone.
                    self.widget.set_texture(texture);
                    self.dmabuf_keepalive = Some(keepalive);
                    delivery.confirm_presented();
                    presented = true;
                }
                Err(error) => {
                    log::warn!("nsh-render-linux: cannot present frame {serial}: {error}");
                    (self.events)(RenderEvent::Error(error));
                }
            },
            _ => log::warn!("nsh-render-linux: unsupported frame variant"),
        }
        if self.reports_stats {
            let stats = frame_stats(
                &delivery.frame,
                serial,
                delivery.generation(),
                frame_size,
                self.bytes_per_texel,
                self.render_scale,
            );
            (self.events)(RenderEvent::Stats(stats));
        }
        if presented {
            self.answer_captures(&delivery.frame, serial);
        }
    }

    fn memory_texture(&self, frame: &nsh_render_core::RenderFrame) -> Option<gdk::Texture> {
        let width = i32::try_from(frame.size.width).ok()?;
        let height = i32::try_from(frame.size.height).ok()?;
        if width <= 0 || height <= 0 {
            return None;
        }
        let expected = (frame.size.width as usize)
            .checked_mul(frame.size.height as usize)?
            .checked_mul(4)?;
        if frame.pixels.len() != expected {
            return None;
        }
        let bytes = glib::Bytes::from(&frame.pixels[..]);
        let format = match self.alpha {
            AlphaMode::Premultiplied => gdk::MemoryFormat::R8g8b8a8Premultiplied,
            _ => gdk::MemoryFormat::R8g8b8a8,
        };
        let texture =
            gdk::MemoryTexture::new(width, height, format, &bytes, frame.size.width as usize * 4);
        Some(texture.upcast())
    }

    /// Imports one DMA-BUF frame into a `GdkDmabufTexture`.
    ///
    /// Returns the texture and duplicated descriptors; the caller keeps the
    /// descriptors alive until the widget stops showing the texture.
    fn dmabuf_texture(
        &self,
        frame: &DmaBufFrame,
    ) -> Result<(gdk::Texture, Vec<OwnedFd>), RenderError> {
        let fourcc = capabilities::fourcc_for_format(frame.format()).ok_or_else(|| {
            RenderError::unavailable(format!(
                "DMA-BUF presentation does not support {:?} frames",
                frame.format()
            ))
        })?;
        if !capabilities::renderer_supports_dmabuf(&self.widget) {
            return Err(RenderError::unavailable(
                "the active GTK renderer cannot composite DMA-BUF textures",
            ));
        }
        let display = self.widget.display();
        if !capabilities::dmabuf_format_supported(&display, fourcc, frame.modifier()) {
            return Err(RenderError::unavailable(format!(
                "the display does not support DMA-BUF format {fourcc:#010x} with modifier {:#x}",
                frame.modifier()
            )));
        }
        let planes = frame.planes();
        let mut keepalive = Vec::with_capacity(planes.len());
        for plane in planes {
            let fd = plane.fd().try_clone().map_err(|error| {
                RenderError::invalid(format!("cannot duplicate DMA-BUF fd: {error}"))
            })?;
            keepalive.push(fd);
        }
        let mut builder = gdk::DmabufTextureBuilder::new()
            .set_display(&display)
            .set_width(frame.size().width)
            .set_height(frame.size().height)
            .set_fourcc(fourcc)
            .set_modifier(frame.modifier())
            .set_n_planes(planes.len() as u32)
            .set_premultiplied(frame.alpha() == AlphaMode::Premultiplied);
        for (index, (plane, fd)) in planes.iter().zip(&keepalive).enumerate() {
            let plane_index = index as u32;
            builder = builder
                .set_offset(plane_index, plane.offset())
                .set_stride(plane_index, plane.stride());
            // SAFETY: `keepalive` owns this duplicated descriptor and is
            // returned to the caller, which holds it until the widget drops
            // the texture; the builder borrows the descriptor for the
            // texture's lifetime.
            builder = unsafe { builder.set_fd(plane_index, fd.as_raw_fd()) };
        }
        // SAFETY: every descriptor passed to the builder is owned by
        // `keepalive`, which the caller keeps alongside the built texture, so
        // the descriptors remain valid for as long as the texture is used.
        let texture = unsafe { builder.build() }.map_err(|error| {
            RenderError::unavailable(format!("GTK could not import the DMA-BUF frame: {error}"))
        })?;
        Ok((texture.upcast(), keepalive))
    }

    fn capture_now(&self, frame: &Frame) -> Result<capture::CapturedPng, RenderError> {
        match frame {
            Frame::Readback(_) => capture::capture_frame(frame, self.alpha),
            Frame::DmaBuf(_) => {
                let texture = self.widget.texture().ok_or_else(|| {
                    RenderError::invalid("capture: the viewport has no presented texture")
                })?;
                capture::capture_texture(&texture, self.alpha)
            }
            _ => Err(RenderError::unavailable(
                "capture: this frame has no pixels to capture",
            )),
        }
    }

    fn answer_captures(&mut self, frame: &Frame, serial: u64) {
        if let Some(capture_env) = self.capture_env.take_if(|capture| capture.wants(serial)) {
            match self.capture_now(frame) {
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
            match self.capture_now(frame) {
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
        // The widget is dropped before the keepalive descriptors (field
        // order), and clearing the texture here makes that explicit even
        // when another owner still holds a widget clone.
        self.widget.clear_texture();
        self.dmabuf_keepalive = None;
    }
}

/// The statistics one presented frame reports: how it reached the screen
/// and the bytes copied for it.
pub(crate) fn frame_stats(
    frame: &Frame,
    serial: u64,
    generation: u64,
    size: PhysicalSize,
    bytes_per_texel: u32,
    render_scale: f32,
) -> RenderStats {
    let mut stats = RenderStats {
        displayed: serial,
        generation,
        target: size,
        target_bytes: u64::from(size.width)
            * u64::from(size.height)
            * u64::from(bytes_per_texel.max(1)),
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

/// A cloneable handle to the host's main-thread presenter.
#[derive(Clone)]
pub(crate) struct MainThreadPresenter {
    core: usize,
    alive: Arc<AtomicBool>,
}

impl MainThreadPresenter {
    /// Builds a presenter handle pointing at `core`, which the host keeps
    /// alive as long as it keeps `alive` set.
    pub(crate) fn new(core: &Rc<RefCell<PresenterCore>>, alive: Arc<AtomicBool>) -> Self {
        Self {
            core: Rc::as_ptr(core) as usize,
            alive,
        }
    }

    /// Presents one frame. Runs on the GTK main context, where the mailbox
    /// schedules every drain.
    pub(crate) fn present(&self, delivery: FrameDelivery) {
        if !self.alive.load(Ordering::Acquire) {
            return;
        }
        // SAFETY: the presenter is only called from the mailbox's drain on
        // the GTK main context. The host clears `alive` and shuts the
        // mailbox down on that same thread before dropping the
        // `Rc<RefCell<PresenterCore>>` this address points to, so no call
        // can reach a dropped core.
        let core = unsafe { &*(self.core as *const RefCell<PresenterCore>) };
        core.borrow_mut().present(delivery);
    }
}

// SAFETY: the address is only dereferenced on the GTK main context after
// the `alive` check; clones are shared with the worker's frame sink and the
// mailbox's scheduler, which hand deliveries to that context.
unsafe impl Send for MainThreadPresenter {}
// SAFETY: the same main-context-only access rule permits sharing the value.
unsafe impl Sync for MainThreadPresenter {}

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
    const UDMABUF_CREATE: libc::c_ulong = 0x4018_7542;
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
        let len = (stride as usize)
            .checked_mul(size.height as usize)
            .ok_or("too tall")?;
        if pixels.len() != len || len % 4096 != 0 {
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
            return Err(format!(
                "UDMABUF_CREATE: {}",
                std::io::Error::last_os_error()
            ));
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
                4,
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
            core.borrow_mut().present(queued);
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
        let stats = frame_stats(&frame, 3, 1, size, 4, 1.0);
        assert_eq!(stats.present_mode, PresentMode::DmaBuf);
        assert_eq!(stats.readback_bytes, 0);
        assert_eq!(stats.target, size);
    }

    #[test]
    fn a_rejected_dma_buf_frame_keeps_the_previous_texture_and_reports_an_error() {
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
                4,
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
                .expect("a readback delivery");
            core.borrow_mut().present(queued);
            assert!(widget.has_texture());

            let before = events.lock().unwrap_or_else(|e| e.into_inner()).len();
            let dmabuf = DmaBufFrame::new(
                size,
                FrameFormat::Rgba8,
                ColorSpace::Srgb,
                AlphaMode::Opaque,
                0,
                vec![DmaBufPlane::new(test_fd(), 0, 8)],
            )
            .expect("a valid DMA-BUF frame");
            outlet.present(Frame::DmaBuf(dmabuf));
            let queued = delivery
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .take()
                .expect("a DMA-BUF delivery");
            core.borrow_mut().present(queued);

            let events = events.lock().unwrap_or_else(|e| e.into_inner());
            let new_events = &events[before..];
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
            let (_, stats) = new_events
                .iter()
                .find(|(name, _)| name == events::FRAME_STATS)
                .expect("frameStats was emitted");
            assert_eq!(stats["presentMode"], "dmaBuf");
            assert_eq!(stats["readbackBytes"], 0);
        });
    }

    #[test]
    fn a_gpu_readback_reports_readback_bytes() {
        let size = PhysicalSize::new(4, 2);
        let frame = Frame::Readback(RenderFrame::new(vec![0; 32], size));
        let stats = frame_stats(&frame, 5, 2, size, 4, 1.0);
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
        let stats = frame_stats(&frame, 1, 0, size, 4, 1.0);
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
            if !capabilities::renderer_supports_dmabuf(&widget)
                || !capabilities::dmabuf_format_supported(&widget.display(), fourcc, 0)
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
                4,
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
            core.borrow_mut().present(queued);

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

//! The main-thread presenter: turns a delivered frame into a GTK texture
//! and answers captures and statistics.

use std::cell::RefCell;
use std::collections::HashMap;
use std::os::fd::AsRawFd;
use std::rc::{Rc, Weak};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, AtomicU64, Ordering},
};

use nsh_platform_linux::gtk4::{gdk, glib, prelude::*};
use nsh_render_component::CaptureRequest;
use nsh_render_core::{
    AlphaMode, EventSink, Frame, FrameDelivery, PhysicalSize, PresentMode, RenderError,
    RenderEvent, RenderStats, SourceView,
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
            capture_env,
            captures: Vec::new(),
        }
    }

    /// Records the attached source view so a rejected DMA-BUF frame can
    /// ask the source to fall back to CPU readback.
    pub(crate) fn set_source_view(&mut self, view: Arc<dyn SourceView>) {
        self.source_view = Some(view);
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

    pub(crate) fn clear(&mut self) -> Option<gdk::Texture> {
        self.captures.clear();
        self.widget.clear_texture()
    }

    /// Presents one delivered frame on the GTK main thread and returns any
    /// replaced texture so the caller drops it outside its `RefCell` borrow
    /// (a GTK texture finalizer may run the frame's release hook).
    pub(crate) fn present(&mut self, delivery: FrameDelivery) -> Option<gdk::Texture> {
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
        let mut delivery = Some(delivery);
        let is_dmabuf = matches!(delivery.as_ref(), Some(delivery) if matches!(delivery.frame, Frame::DmaBuf(_)));
        if is_dmabuf {
            let delivery = delivery.take().expect("the DMA-BUF delivery");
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
                    let alpha = match &delivery.frame {
                        Frame::DmaBuf(frame) => frame.alpha(),
                        _ => unreachable!("the delivery was matched as a DMA-BUF frame"),
                    };
                    match self.dmabuf_texture(delivery) {
                        Ok(texture) => {
                            previous = self.widget.set_texture(texture);
                            presented = true;
                            capture_source = Some(CaptureSource::DmaBuf(alpha));
                        }
                        Err(error) => self.reject_dmabuf(serial, error),
                    }
                }
            }
        } else {
            let delivery = delivery.as_mut().expect("a non-DMA-BUF delivery");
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
        }
        if presented {
            if let Some(mut stats) = stats {
                stats.present_skipped = self.present_skipped;
                (self.events)(RenderEvent::Stats(stats));
            }
            let source = capture_source.unwrap_or_else(|| {
                CaptureSource::Frame(
                    &delivery
                        .as_ref()
                        .expect("a non-DMA-BUF delivery stays present")
                        .frame,
                )
            });
            self.answer_captures(source, serial);
        }
        previous
    }

    fn reject_dmabuf(&mut self, serial: u64, error: RenderError) {
        log::warn!("nsh-render-linux: cannot present frame {serial}: {error}");
        self.present_skipped += 1;
        if !self.dmabuf_rejected {
            self.dmabuf_rejected = true;
            (self.events)(RenderEvent::Error(error));
            if let Some(view) = &self.source_view {
                view.dmabuf_unsupported();
            }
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
    fn dmabuf_texture(&self, delivery: FrameDelivery) -> Result<gdk::Texture, RenderError> {
        let display = self.widget.display();
        let builder = {
            let Frame::DmaBuf(frame) = &delivery.frame else {
                return Err(RenderError::invalid(
                    "dmabuf_texture requires a DMA-BUF frame",
                ));
            };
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

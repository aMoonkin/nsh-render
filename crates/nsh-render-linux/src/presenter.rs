//! The main-thread presenter: turns a delivered frame into a GTK texture
//! and answers captures and statistics.

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

use nsh_platform_linux::gtk4::{gdk, glib, prelude::*};
use nsh_render_component::CaptureRequest;
use nsh_render_core::{
    AlphaMode, EventSink, Frame, FrameDelivery, PhysicalSize, PresentMode, RenderError,
    RenderEvent, RenderStats,
    protocol::{CaptureCommand, capture_ready_json, events},
};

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
                    delivery.confirm_presented();
                    presented = true;
                }
                None => log::warn!(
                    "nsh-render-linux: frame {serial} is not a valid {}x{} RGBA8 image",
                    frame_size.width,
                    frame_size.height
                ),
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

    fn answer_captures(&mut self, frame: &Frame, serial: u64) {
        if let Some(capture_env) = self.capture_env.take_if(|capture| capture.wants(serial)) {
            match capture::capture_frame(frame, self.alpha) {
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
            match capture::capture_frame(frame, self.alpha) {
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
    if let Frame::Readback(frame) = frame {
        stats.present_mode = if frame.is_uploaded() {
            PresentMode::Upload
        } else {
            PresentMode::Readback
        };
        stats.readback_bytes = frame.pixels.len() as u64;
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
    use std::sync::Mutex;

    use nsh_render_component::forward_event;
    use nsh_render_core::{FrameOutlet, PhysicalSize, RenderFrame};
    use serde_json::Value as JsonValue;

    use super::*;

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
                .find(|(name, _)| name == events::FRAME_STATS)
                .expect("frameStats was emitted");
            assert_eq!(stats["presentMode"], "readback");
            assert_eq!(stats["readbackBytes"], 16);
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
}

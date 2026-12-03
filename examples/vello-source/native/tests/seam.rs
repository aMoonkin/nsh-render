//! The vello source through the host's presenter path: a real renderer, a
//! real frame, accepted by the same gated sink the platform hosts build.

#![cfg(any(target_os = "macos", target_os = "windows"))]

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use nsh_render::{
    EventSink, Frame, FrameDelivery, FrameOutlet, FrameSink, PhysicalSize, Renderer, ViewBinding,
};
use nsh_render_component::gated_frame_sink;
use nsh_vello_source_native::Vello;

/// The frame the sink accepted: its serial, extent and (on Apple) how many
/// bright pixels the presented surface holds.
type Seen = Arc<Mutex<Option<(u64, PhysicalSize, usize)>>>;

#[test]
fn the_vello_source_presents_through_the_host_path() {
    let size = PhysicalSize::new(160, 100);
    let live = Arc::new(AtomicBool::new(true));
    let seen: Seen = Arc::default();
    let sink: FrameSink = gated_frame_sink(live.clone(), {
        let seen = seen.clone();
        move |delivery: FrameDelivery| {
            #[cfg(target_vendor = "apple")]
            if let Frame::Surface(surface) = &delivery.frame {
                *seen.lock().unwrap() =
                    Some((delivery.serial(), surface.size(), painted_pixels(surface)));
            }
            #[cfg(target_os = "windows")]
            if let Frame::Shared(shared) = &delivery.frame {
                *seen.lock().unwrap() = Some((delivery.serial(), shared.size, 0));
            }
        }
    });
    let attached = Vello.attach(ViewBinding {
        outlet: FrameOutlet::new(sink),
        events: Arc::new(|_| {}) as EventSink,
        size,
        scale: 1.0,
        targets: None,
    });

    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline && seen.lock().unwrap().is_none() {
        std::thread::sleep(Duration::from_millis(20));
    }
    attached.view.shutdown();
    live.store(false, Ordering::Release);

    let (serial, seen_size, painted) = seen.lock().unwrap().take().expect("a frame within 5 s");
    assert!(serial >= 1, "the outlet stamped the first delivery");
    assert_eq!(seen_size, size, "the frame has the view's physical extent");
    #[cfg(target_vendor = "apple")]
    assert!(
        painted > 0,
        "the scene is visible in the IOSurface the framework uploaded"
    );
    #[cfg(target_os = "windows")]
    let _ = painted;
}

/// Counts the surface's bright pixels by reading the IOSurface back; a test
/// probe, not a presentation path.
#[cfg(target_vendor = "apple")]
fn painted_pixels(surface: &nsh_render::SharedSurface) -> usize {
    use objc2_io_surface::{IOSurfaceLockOptions, IOSurfaceRef};

    // SAFETY: the renderer keeps the surface alive across the synchronous
    // delivery this runs in.
    let surface = unsafe { surface.as_ptr().cast::<IOSurfaceRef>().as_ref() };
    let options = IOSurfaceLockOptions::ReadOnly;
    let mut seed = 0_u32;
    // SAFETY: a live surface, locked read-only for the copy.
    let locked = unsafe { surface.lock(options, &mut seed) };
    assert_eq!(locked, 0, "IOSurface lock failed with {locked}");
    let stride = surface.bytes_per_row();
    let width = surface.width();
    let height = surface.height();
    let base = surface.base_address().as_ptr().cast::<u8>();
    let mut painted = 0;
    // SAFETY: the lock guarantees `stride` readable bytes per row.
    unsafe {
        for row in 0..height {
            let pixels = std::slice::from_raw_parts(base.add(row * stride), width * 4);
            for pixel in pixels.as_chunks::<4>().0 {
                // BGRA8: any channel above the background counts.
                if pixel[0] > 120 || pixel[1] > 120 || pixel[2] > 120 {
                    painted += 1;
                }
            }
        }
        let unlocked = surface.unlock(options, &mut seed);
        assert_eq!(unlocked, 0, "IOSurface unlock failed with {unlocked}");
    }
    painted
}

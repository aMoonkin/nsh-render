//! The vello source through the host's presenter path: a real renderer, a
//! real frame, accepted by the same gated sink the platform hosts build.

#![cfg(any(target_os = "macos", target_os = "windows"))]

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use nsh_render::{
    EventSink, Frame, FrameDelivery, FrameOutlet, FrameSink, FrameSource, PhysicalSize, ViewBinding,
};
use nsh_render_component::gated_frame_sink;
use nsh_vello_source_native::Vello;

/// The frame the sink accepted: its serial and its pixels.
type Seen = Arc<Mutex<Option<(u64, Vec<u8>)>>>;

#[test]
fn the_vello_source_presents_through_the_host_path() {
    let size = PhysicalSize::new(160, 100);
    let live = Arc::new(AtomicBool::new(true));
    let seen: Seen = Arc::default();
    let sink: FrameSink = gated_frame_sink(live.clone(), {
        let seen = seen.clone();
        move |delivery: FrameDelivery| {
            if let Frame::Readback(frame) = &delivery.frame {
                *seen.lock().unwrap() = Some((delivery.serial(), frame.pixels.clone()));
            }
        }
    });
    let attached = Vello.attach(ViewBinding {
        outlet: FrameOutlet::new(sink),
        events: Arc::new(|_| {}) as EventSink,
        size,
        scale: 1.0,
    });

    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline && seen.lock().unwrap().is_none() {
        std::thread::sleep(Duration::from_millis(20));
    }
    attached.view.shutdown();
    live.store(false, Ordering::Release);

    let (serial, pixels) = seen.lock().unwrap().take().expect("a frame within 5 s");
    assert!(serial >= 1, "the outlet stamped the first delivery");
    assert_eq!(pixels.len(), 160 * 100 * 4, "physical extent RGBA8");
    assert!(
        pixels
            .chunks(4)
            .any(|p| p[0] > 120 || p[1] > 120 || p[2] > 120),
        "the scene is visible in the delivered frame"
    );
}

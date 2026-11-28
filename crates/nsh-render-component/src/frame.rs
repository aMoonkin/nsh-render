//! The presenter-side frame gate shared by both hosts.

use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};

use nsh_render_core::{FrameDelivery, FrameGate, FrameSink};

/// Wraps a presenter in the host's liveness check and the frame gate: a
/// delivery is dropped when the component is gone or when it belongs to a
/// superseded device generation (or goes backwards within one). Accepted
/// deliveries go to `present` on the worker's thread; a host that must
/// present elsewhere hops there itself.
pub fn gated_frame_sink(
    alive: Arc<AtomicBool>,
    present: impl Fn(FrameDelivery) + Send + Sync + 'static,
) -> FrameSink {
    let gate = Mutex::new(FrameGate::default());
    Arc::new(move |delivery: FrameDelivery| {
        if !alive.load(Ordering::Acquire) {
            return;
        }
        let current = gate
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .accept(delivery.serial(), delivery.generation());
        if current {
            present(delivery);
        }
    })
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use nsh_render_core::{Frame, FrameOutlet, PhysicalSize, RenderFrame};

    use super::*;

    fn frame() -> Frame {
        Frame::Readback(RenderFrame::new(vec![0; 4], PhysicalSize::new(1, 1)))
    }

    #[test]
    fn stale_generations_never_reach_the_presenter() {
        let alive = Arc::new(AtomicBool::new(true));
        let seen = Arc::new(Mutex::new(Vec::new()));
        let sink = gated_frame_sink(alive.clone(), {
            let seen = seen.clone();
            move |delivery| {
                seen.lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push((delivery.serial(), delivery.generation()));
            }
        });
        let outlet = FrameOutlet::new(sink);
        outlet.present(frame());
        outlet.present(frame());
        // The renderer rebuilt its device: the fresh generation's frames
        // win, with serials still climbing.
        outlet.set_generation(1);
        outlet.present(frame());
        // A late frame of the superseded generation — a producer that
        // never heard of the rebuild — never reaches the presenter.
        outlet.set_generation(0);
        outlet.present(frame());
        assert_eq!(
            *seen.lock().unwrap_or_else(|e| e.into_inner()),
            [(1, 0), (2, 0), (3, 1)]
        );
    }

    #[test]
    fn a_dead_host_drops_every_frame() {
        let alive = Arc::new(AtomicBool::new(false));
        let seen = Arc::new(Mutex::new(0));
        let sink = gated_frame_sink(alive, {
            let seen = seen.clone();
            move |_| *seen.lock().unwrap_or_else(|e| e.into_inner()) += 1
        });
        let outlet = FrameOutlet::new(sink);
        outlet.present(frame());
        assert_eq!(*seen.lock().unwrap_or_else(|e| e.into_inner()), 0);
    }
}

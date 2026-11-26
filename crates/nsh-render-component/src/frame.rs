//! The presenter-side frame gate shared by both hosts.

use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};

use nsh_render_core::FrameGate;
use nsh_render_wgpu::{FrameSink, WgpuFrame};

/// Wraps a presenter in the host's liveness check and the frame gate: a
/// frame is dropped when the component is gone or when it belongs to a
/// superseded device generation (or goes backwards within one). Accepted
/// frames go to `present` on the worker's thread; a host that must present
/// elsewhere hops there itself.
pub fn gated_frame_sink(
    alive: Arc<AtomicBool>,
    present: impl Fn(WgpuFrame) + Send + Sync + 'static,
) -> FrameSink {
    let gate = Mutex::new(FrameGate::default());
    Arc::new(move |frame: WgpuFrame| {
        if !alive.load(Ordering::Acquire) {
            return;
        }
        let current = gate
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .accept(frame.serial(), frame.generation());
        if current {
            present(frame);
        }
    })
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use nsh_render_core::{PhysicalSize, RenderFrame};
    use nsh_render_wgpu::WgpuFrame;

    use super::*;

    fn frame(serial: u64, generation: u64) -> WgpuFrame {
        WgpuFrame::Readback(RenderFrame {
            pixels: vec![0; 4],
            size: PhysicalSize::new(1, 1),
            serial,
            generation,
        })
    }

    #[test]
    fn stale_generations_and_serials_never_reach_the_presenter() {
        let alive = Arc::new(AtomicBool::new(true));
        let seen = Arc::new(Mutex::new(Vec::new()));
        let sink = gated_frame_sink(alive.clone(), {
            let seen = seen.clone();
            move |frame| {
                seen.lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push((frame.serial(), frame.generation()));
            }
        });
        sink(frame(1, 1));
        sink(frame(2, 1));
        sink(frame(1, 1));
        sink(frame(3, 2));
        sink(frame(99, 1));
        assert_eq!(
            *seen.lock().unwrap_or_else(|e| e.into_inner()),
            [(1, 1), (2, 1), (3, 2)]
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
        sink(frame(1, 1));
        assert_eq!(*seen.lock().unwrap_or_else(|e| e.into_inner()), 0);
    }
}

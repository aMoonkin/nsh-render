//! The stage 2 host-owned target worker tests.
//!
//! Each platform's mock pool hands the worker real host resources — an
//! IOSurface on Apple, a D3D11 shared texture opened as D3D12 on Windows —
//! so the import cache, the MSAA resolve and device recovery run against the
//! same zero-copy path the production host drives. The worker harness
//! (scene, observations, rig) is shared; only the pool and its assertions
//! differ.

use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::Duration,
};

use nsh_render_core::{
    EventSink, FrameOutlet, FrameSink, PhysicalSize, PresentMode, RenderError, RenderEvent,
    RenderStats, TargetSync, Targets,
};

use crate::worker::tests::support::wait_for;
use crate::*;

/// A cloneable summary of a submitted target's sync signal, since
/// [`nsh_render_core::TargetCompletion`] owns a possible sync fd and is not
/// cloneable or comparable.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum SubmittedSync {
    Ready,
    #[cfg(target_os = "windows")]
    Fence(u64),
    #[cfg(target_os = "linux")]
    SyncFd,
}

impl From<&TargetSync> for SubmittedSync {
    fn from(sync: &TargetSync) -> Self {
        match sync {
            TargetSync::Ready => Self::Ready,
            #[cfg(target_os = "windows")]
            TargetSync::FenceValue(value) => Self::Fence(*value),
            #[cfg(target_os = "linux")]
            TargetSync::SyncFd(_) => Self::SyncFd,
            // A future sync kind is not expected from this backend; keep
            // the summary total.
            _ => Self::Ready,
        }
    }
}

/// Locks a mutex, recovering a poisoned lock: a test assertion that
/// panicked while holding it must not cascade into a second panic.
fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|error| error.into_inner())
}

/// One frame's render arguments, as the scene observed them.
#[derive(Clone, Copy, Debug)]
#[cfg_attr(target_os = "linux", allow(dead_code))]
struct RenderObservation {
    size: PhysicalSize,
    sample_count: u32,
    multisampled: bool,
    #[cfg_attr(target_os = "windows", allow(dead_code))]
    generation: u64,
}

/// Everything the scene recorded, split by kind.
#[derive(Default, Clone)]
struct SceneHandles {
    renders: Arc<AtomicUsize>,
    setups: Arc<AtomicUsize>,
    teardowns: Arc<AtomicUsize>,
    dropped: Arc<AtomicBool>,
    observations: Arc<Mutex<Vec<RenderObservation>>>,
}

/// A scene that clears the host's target and records the frame's shape.
struct HostScene {
    handles: SceneHandles,
}

impl WgpuScene for HostScene {
    fn setup(&mut self, _cx: &WgpuContext) -> Result<(), RenderError> {
        self.handles.setups.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }

    fn render(
        &mut self,
        _cx: &WgpuContext,
        target: &mut WgpuTarget<'_>,
    ) -> Result<(), RenderError> {
        self.handles.renders.fetch_add(1, Ordering::SeqCst);
        lock(&self.handles.observations).push(RenderObservation {
            size: target.size,
            sample_count: target.sample_count,
            multisampled: target.resolve_target.is_some(),
            generation: target.generation,
        });
        // A real pass: at more than one sample this exercises the resolve
        // into the imported single-sample host surface.
        let _pass = target
            .encoder
            .begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("host target test pass"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: target.view,
                    resolve_target: target.resolve_target,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color {
                            r: 0.05,
                            g: 0.06,
                            b: 0.08,
                            a: 1.0,
                        }),
                        store: wgpu::StoreOp::Store,
                    },
                    depth_slice: None,
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            });
        Ok(())
    }

    fn teardown(&mut self) {
        self.handles.teardowns.fetch_add(1, Ordering::SeqCst);
    }
}

impl Drop for HostScene {
    fn drop(&mut self) {
        self.handles.dropped.store(true, Ordering::SeqCst);
    }
}

/// What one worker emitted, split by kind.
#[derive(Default)]
struct Observed {
    stats: Mutex<Vec<RenderStats>>,
    errors: Mutex<Vec<RenderError>>,
    /// Frames delivered through the worker's stage 1 outlet (stage 2 uses
    /// the host's pool instead, so this stays zero).
    frames: AtomicUsize,
}

/// One spawned stage 2 viewport and everything its test observes.
struct HostRig<T> {
    domain: WgpuDeviceDomain,
    handle: WgpuHandle,
    targets: Arc<T>,
    observed: Arc<Observed>,
    scene: SceneHandles,
}

impl<T: Targets + 'static> HostRig<T> {
    /// Sends one clock tick and, when the worker has demand, waits until it
    /// took it, so ticks are never folded into an unprocessed turn.
    fn tick(&self, now: f64) {
        let before = self.handle.progress();
        let needed = self.domain.needs_tick();
        self.domain.tick(now, 1.0 / 120.0);
        if needed {
            wait_for("the worker to take the tick", || {
                self.handle.progress() > before
            });
        }
    }

    /// The latest stats snapshot, if any.
    fn stats(&self) -> Option<RenderStats> {
        lock(&self.observed.stats).last().copied()
    }

    /// Waits for a stats snapshot matching `condition`.
    fn wait_stats(&self, what: &str, condition: impl Fn(&RenderStats) -> bool) -> RenderStats {
        wait_for(what, || self.stats().is_some_and(|stats| condition(&stats)));
        self.stats().expect("a stats snapshot after the wait")
    }

    /// The errors the worker reported.
    fn errors(&self) -> Vec<RenderError> {
        lock(&self.observed.errors).clone()
    }

    /// Shuts the worker down and waits for its scene to drop.
    fn shutdown(&self) {
        self.handle.shutdown();
        wait_for("worker shutdown", || {
            self.scene.dropped.load(Ordering::SeqCst)
        });
    }
}

/// Spawns one stage 2 viewport over `targets`, sized `size`.
fn spawn_rig_with_targets<T: Targets + 'static>(
    targets: Arc<T>,
    size: PhysicalSize,
    options: WgpuOptions,
) -> HostRig<T> {
    let domain = WgpuDeviceDomain::new(options);
    let observed = Arc::new(Observed::default());
    let frame_sink: FrameSink = {
        let observed = observed.clone();
        Arc::new(move |_| {
            observed.frames.fetch_add(1, Ordering::SeqCst);
        })
    };
    let event_sink: EventSink = {
        let observed = observed.clone();
        Arc::new(move |event| match event {
            RenderEvent::Error(error) => lock(&observed.errors).push(error),
            RenderEvent::Stats(stats) => lock(&observed.stats).push(stats),
            _ => {}
        })
    };
    let scene = HostScene {
        handles: SceneHandles::default(),
    };
    let scene_handles = scene.handles.clone();
    let handle = domain.spawn_with_targets(
        scene,
        FrameOutlet::new(frame_sink),
        event_sink,
        Some(targets.clone() as Arc<dyn Targets>),
    );
    handle.resize(size);
    HostRig {
        domain,
        handle,
        targets,
        observed,
        scene: scene_handles,
    }
}

/// The recovery bounds the stage 2 tests use: a couple of quick retries.
fn test_options(sample_count: u32) -> WgpuOptions {
    WgpuOptions {
        allow_software_adapter: true,
        target: TargetPreference {
            sample_count,
            ..Default::default()
        },
        recovery: RecoveryOptions {
            max_attempts: 3,
            initial_backoff: Duration::from_millis(20),
            max_backoff: Duration::from_millis(40),
        },
        ..Default::default()
    }
}

/// The wider bounds the resize/loss storm tests use: enough attempts that a
/// deliberately brutal storm cannot exhaust the budget, and a short stable
/// window (`max_backoff * 8`) so each generation that survives the storm
/// resets it.
#[cfg_attr(target_os = "linux", allow(dead_code))]
fn storm_options(sample_count: u32) -> WgpuOptions {
    WgpuOptions {
        recovery: RecoveryOptions {
            max_attempts: 16,
            initial_backoff: Duration::from_millis(5),
            max_backoff: Duration::from_millis(10),
        },
        ..test_options(sample_count)
    }
}

#[cfg(target_vendor = "apple")]
mod apple;

#[cfg(target_os = "linux")]
mod linux;

#[cfg(target_os = "windows")]
mod windows;

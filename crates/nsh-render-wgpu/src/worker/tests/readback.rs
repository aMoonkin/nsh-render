//! The readback worker tests.

use super::support::wait_for;

use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::Duration,
};

use nsh_render_core::protocol::codes;

use crate::*;

/// What the worker emitted, split by kind for assertions.
#[derive(Default)]
struct Observed {
    results: Mutex<Vec<ReadbackResult>>,
    errors: Mutex<Vec<RenderError>>,
    frames: Mutex<Vec<(u64, u64)>>,
    setup_calls: AtomicUsize,
    dropped: AtomicBool,
}

/// What the scene records on its first frame of each generation.
struct Plan {
    /// The R32Uint texture's extent; setup writes each texel's
    /// `y * width + x` id with `queue.write_texture`.
    texture_size: (u32, u32),
    /// Requests issued on the first frame of every generation.
    requests: Vec<(u64, [u32; 2], PhysicalSize)>,
    /// Destroy the device at this frame serial (a real restart).
    destroy_at_serial: Option<u64>,
}

/// A scene with a known id texture that issues its plan's readback
/// requests on the first frame of every generation and collects the
/// delivered results.
struct TestScene {
    plan: Plan,
    observed: Arc<Observed>,
    texture: Option<wgpu::Texture>,
    /// The generations whose first frame already issued its requests.
    requested: Vec<u64>,
}

impl WgpuScene for TestScene {
    fn setup(&mut self, cx: &WgpuContext) -> Result<(), RenderError> {
        self.observed.setup_calls.fetch_add(1, Ordering::SeqCst);
        let (width, height) = self.plan.texture_size;
        let texture = cx.device.create_texture(&wgpu::TextureDescriptor {
            label: Some("readback test ids"),
            size: wgpu::Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::R32Uint,
            usage: wgpu::TextureUsages::COPY_SRC | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
        });
        let texels: Vec<u32> = (0..width * height).collect();
        let bytes: Vec<u8> = texels
            .iter()
            .flat_map(|texel| texel.to_le_bytes())
            .collect();
        cx.queue.write_texture(
            wgpu::TexelCopyTextureInfo {
                texture: &texture,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            &bytes,
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(width * 4),
                rows_per_image: Some(height),
            },
            wgpu::Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
        );
        self.texture = Some(texture);
        Ok(())
    }

    fn render(&mut self, cx: &WgpuContext, target: &mut WgpuTarget<'_>) -> Result<(), RenderError> {
        if !self.requested.contains(&cx.generation) {
            self.requested.push(cx.generation);
            let texture = self.texture.as_ref().expect("setup created the texture");
            for &(request, origin, size) in &self.plan.requests {
                target.readback(
                    texture,
                    ReadbackRequest {
                        request,
                        origin,
                        size,
                    },
                );
            }
        }
        if self.plan.destroy_at_serial == Some(target.serial) {
            cx.device.destroy();
        }
        Ok(())
    }

    fn readback(&mut self, _cx: &WgpuContext, result: ReadbackResult) {
        self.observed
            .results
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(result);
    }

    fn teardown(&mut self) {
        self.texture = None;
    }
}

impl Drop for TestScene {
    fn drop(&mut self) {
        self.observed.dropped.store(true, Ordering::SeqCst);
    }
}

struct Rig {
    observed: Arc<Observed>,
    handle: WgpuHandle,
}

impl Rig {
    fn results(&self) -> Vec<ReadbackResult> {
        self.observed
            .results
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    fn errors(&self) -> Vec<RenderError> {
        self.observed
            .errors
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    fn frames(&self) -> Vec<(u64, u64)> {
        self.observed
            .frames
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    fn shutdown(&self) {
        self.handle.shutdown();
        wait_for("worker shutdown", || {
            self.observed.dropped.load(Ordering::SeqCst)
        });
    }
}

fn spawn_rig(plan: Plan) -> Rig {
    let observed = Arc::new(Observed::default());
    let domain = WgpuDeviceDomain::new(WgpuOptions {
        allow_software_adapter: true,
        recovery: RecoveryOptions {
            max_attempts: 3,
            initial_backoff: Duration::from_millis(20),
            max_backoff: Duration::from_millis(40),
        },
        ..Default::default()
    });
    let frame_sink: FrameSink = {
        let observed = observed.clone();
        Arc::new(move |frame| {
            observed
                .frames
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push((frame.serial(), frame.generation()));
        })
    };
    let event_sink: EventSink = {
        let observed = observed.clone();
        Arc::new(move |event| {
            if let RenderEvent::Error(error) = event {
                observed
                    .errors
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push(error);
            }
        })
    };
    let scene = TestScene {
        plan,
        observed: observed.clone(),
        texture: None,
        requested: Vec::new(),
    };
    let handle = domain.spawn(scene, FrameOutlet::new(frame_sink), event_sink);
    handle.resize(PhysicalSize::new(64, 64));
    handle.set_continuous(true);
    Rig { observed, handle }
}

/// The id pattern's texel value: `y * width + x` little-endian.
fn texel(x: u32, y: u32, width: u32) -> [u8; 4] {
    (y * width + x).to_le_bytes()
}

#[test]
fn readback_returns_exactly_the_requested_texel() {
    let rig = spawn_rig(Plan {
        texture_size: (4, 4),
        requests: vec![(42, [2, 1], PhysicalSize::new(1, 1))],
        destroy_at_serial: None,
    });
    wait_for("the readback result", || !rig.results().is_empty());
    let results = rig.results();
    assert_eq!(results.len(), 1, "{results:?}");
    let result = &results[0];
    assert_eq!(result.request, 42);
    assert_eq!(result.generation, 1);
    assert_eq!(result.serial, 1);
    assert_eq!(result.origin, [2, 1]);
    assert_eq!(result.size, PhysicalSize::new(1, 1));
    assert_eq!(result.bytes_per_texel, 4);
    // The 1×1 texel is exactly its four bytes: the 256-byte row
    // alignment of the staging buffer never leaks into the result.
    assert_eq!(result.bytes.len(), 4);
    assert_eq!(result.bytes, texel(2, 1, 4));
    rig.shutdown();
}

#[test]
fn readback_rows_are_tightly_packed() {
    let rig = spawn_rig(Plan {
        texture_size: (4, 4),
        requests: vec![(7, [1, 1], PhysicalSize::new(3, 2))],
        destroy_at_serial: None,
    });
    wait_for("the readback result", || !rig.results().is_empty());
    let results = rig.results();
    assert_eq!(results.len(), 1, "{results:?}");
    let result = &results[0];
    assert_eq!(result.request, 7);
    assert_eq!(result.bytes_per_texel, 4);
    // Two rows of three texels each, tightly packed top to bottom.
    assert_eq!(result.bytes.len(), 24);
    let (rows, rest) = result.bytes.as_chunks::<4>();
    assert!(rest.is_empty());
    assert_eq!(
        rows,
        [
            texel(1, 1, 4),
            texel(2, 1, 4),
            texel(3, 1, 4),
            texel(1, 2, 4),
            texel(2, 2, 4),
            texel(3, 2, 4),
        ]
    );
    rig.shutdown();
}

#[test]
fn invalid_readback_requests_are_errors_not_renders() {
    let rig = spawn_rig(Plan {
        texture_size: (256, 256),
        requests: vec![
            // 128×129×4 = 66 048 bytes, over the 64 KiB limit, in bounds.
            (1, [0, 0], PhysicalSize::new(128, 129)),
            // Reaches one texel past the 256×256 texture.
            (2, [255, 255], PhysicalSize::new(2, 2)),
            // An empty extent.
            (3, [0, 0], PhysicalSize::new(0, 1)),
        ],
        destroy_at_serial: None,
    });
    wait_for("the three readback errors", || rig.errors().len() >= 3);
    let codes: Vec<&str> = rig.errors().iter().map(|error| error.code).collect();
    for expected in [
        codes::READBACK_TOO_LARGE,
        codes::READBACK_OUT_OF_BOUNDS,
        "ERR_NSH_RENDER_INVALID_OPERATION",
    ] {
        assert!(codes.contains(&expected), "missing {expected}: {codes:?}");
    }
    // Rejected requests never reach the GPU: no result, no restart,
    // and the worker keeps rendering frames on the same generation.
    assert!(rig.results().is_empty(), "{:?}", rig.results());
    assert_eq!(rig.observed.setup_calls.load(Ordering::SeqCst), 1);
    let rendered = rig.frames().len();
    wait_for("frames after the rejected requests", || {
        rig.frames().len() >= rendered + 2
    });
    assert_eq!(rig.observed.setup_calls.load(Ordering::SeqCst), 1);
    assert!(
        !rig.errors()
            .iter()
            .any(|error| error.code == "ERR_NSH_RENDER_DEVICE_LOST"),
        "a rejected request must not restart the device: {:?}",
        rig.errors()
    );
    rig.shutdown();
}

#[test]
fn readbacks_do_not_survive_a_device_restart() {
    // Frame 1 of generation 1 records the request and then destroys
    // the device; the restart re-issues the request on generation 2.
    let rig = spawn_rig(Plan {
        texture_size: (4, 4),
        requests: vec![(1, [0, 0], PhysicalSize::new(1, 1))],
        destroy_at_serial: Some(1),
    });
    wait_for("the restart", || {
        rig.observed.setup_calls.load(Ordering::SeqCst) >= 2
    });
    wait_for("the generation-2 result", || {
        rig.results().iter().any(|result| result.generation == 2)
    });
    let delivered: Vec<(u64, u64, u64)> = rig
        .results()
        .iter()
        .map(|result| (result.request, result.generation, result.serial))
        .collect();
    assert!(
        delivered.iter().all(|&(_, generation, _)| generation >= 2),
        "no result of the dead generation is delivered: {delivered:?}"
    );
    assert!(
        rig.errors()
            .iter()
            .any(|error| error.code == "ERR_NSH_RENDER_DEVICE_LOST"),
        "the restart was exercised: {:?}",
        rig.errors()
    );
    rig.shutdown();
}

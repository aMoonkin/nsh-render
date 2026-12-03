//! Bounded soak test: sustained multi-viewport render + resize + pick +
//! shared-cache churn + periodic device loss.
//!
//! The run is deliberately short in wall-clock terms but long enough to
//! cross several diagnostic windows and two device losses. It asserts the
//! invariants a long-lived viewport must keep:
//!
//! - every observed frame stayed inside its target pool (no leaked
//!   in-flight slot),
//! - the shared revisioned cache never outgrew its configured memory
//!   budget,
//! - every viewport recovered from both device losses and kept rendering,
//! - picks kept being answered on the current generation,
//! - the readback pipeline drained once rendering stopped.
//!
//! Run it with `cargo test -p nsh-render-wgpu --test soak -- --ignored`.
//!
//! On Windows also pass `--features readback-frames`: an integration test
//! builds the crate without `cfg(test)`, so the test has no host to consume
//! shared textures and must take the CPU-readback target pool.

use std::{
    cell::Cell,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use nsh_render_core::{
    EventSink, FrameOutlet, FrameSink, PhysicalSize, RenderError, RenderEvent, RenderStats,
};
use nsh_render_runtime::{ReadbackRequest, ReadbackResult};
use nsh_render_scene::{Frame, Material, Mesh, Shading};
use nsh_render_scene_wgpu::SceneRenderer;
use nsh_render_wgpu::{
    ResourceKey, WgpuContext, WgpuDeviceDomain, WgpuOptions, WgpuScene, WgpuTarget,
};

/// The shared cache budget. Every frame churns one 1 KiB entry, so the
/// ceiling is reached quickly and eviction must keep the cache inside it.
const CACHE_BUDGET: u64 = 16 * 1024;
/// One churned cache entry's declared size.
const CACHE_ENTRY_BYTES: u64 = 1024;
/// The pool depth every viewport is configured with.
const SLOTS: usize = 3;
/// Viewports in the soak.
const VIEWPORTS: usize = 3;
/// Clock ticks driven in the main loop (at 120 Hz, 2.5 simulated seconds).
const TICKS: u64 = 300;

#[derive(Default)]
struct SoakState {
    renders: AtomicUsize,
    setups: AtomicUsize,
    teardowns: AtomicUsize,
    readbacks: AtomicUsize,
    /// Picks whose id texel was non-zero: the pick pipeline really answered
    /// against the scene, not merely copied bytes.
    visible_picks: AtomicUsize,
    last_readback_generation: AtomicU64,
    /// The last generation whose frame reached the presenter.
    last_frame_generation: AtomicU64,
    cache_high_water: AtomicU64,
    dropped: AtomicBool,
}

struct SoakScene {
    viewport: usize,
    state: Arc<SoakState>,
    renderer: Option<SceneRenderer>,
    mesh: Mesh,
    material: Material,
    models: Vec<[[f32; 4]; 4]>,
    frame: Frame,
    churn: u64,
    next_request: u64,
}

impl SoakScene {
    fn new(viewport: usize, state: Arc<SoakState>) -> Self {
        Self {
            viewport,
            state,
            renderer: None,
            mesh: quad(),
            material: Material {
                base_color: [0.2, 0.5, 0.8, 1.0],
                shading: Shading::Flat,
            },
            // Identical full-screen quads: every instance keeps its own draw
            // id, and the centre pick always lands on a surface.
            models: vec![IDENTITY; 32],
            frame: Frame::new(),
            churn: 0,
            next_request: 1,
        }
    }
}

impl WgpuScene for SoakScene {
    fn setup(&mut self, cx: &WgpuContext) -> Result<(), RenderError> {
        self.state.setups.fetch_add(1, Ordering::SeqCst);
        self.renderer = Some(SceneRenderer::new(
            &cx.device,
            cx.target_format(),
            cx.sample_count(),
        ));
        Ok(())
    }

    fn render(&mut self, cx: &WgpuContext, target: &mut WgpuTarget<'_>) -> Result<(), RenderError> {
        self.state.renders.fetch_add(1, Ordering::SeqCst);
        let size = target.size;
        let mut frame = std::mem::take(&mut self.frame);
        frame.clear_for_reuse();
        frame.clear([0.02, 0.03, 0.05, 1.0]);
        frame.draw_instanced(&self.mesh, &self.material, &self.models);
        // A pick in logical points at the centre of the viewport.
        frame.pick([size.width as f32 * 0.5, size.height as f32 * 0.5]);

        let renderer = self
            .renderer
            .as_mut()
            .ok_or_else(|| RenderError::invalid("soak scene rendered before setup"))?;
        renderer.render(
            &cx.device,
            &cx.queue,
            target.encoder,
            target.view,
            target.resolve_target,
            size,
            &frame,
        );
        // The id pass is the pick: copy its centre texel through the same
        // asynchronous readback service the neutral scene uses.
        if let Some(id_target) = renderer.id_target() {
            let request = self.next_request;
            self.next_request += 1;
            target.readback(
                id_target,
                ReadbackRequest {
                    request,
                    origin: [size.width / 2, size.height / 2],
                    size: PhysicalSize::new(1, 1),
                },
            );
        }
        self.frame = frame;

        // Churn the domain's revisioned cache with a fresh key every frame;
        // the budget must evict the oldest entries immediately.
        let key = ResourceKey::new(format!("soak-{}-{}", self.viewport, self.churn), 0);
        self.churn += 1;
        let _: Arc<Vec<u8>> = cx.shared_resource_revisioned(key, CACHE_ENTRY_BYTES, || {
            Ok::<_, RenderError>(vec![0_u8; CACHE_ENTRY_BYTES as usize])
        })?;
        self.state
            .cache_high_water
            .fetch_max(cx.cache_stats().bytes, Ordering::SeqCst);
        Ok(())
    }

    fn readback(&mut self, _cx: &WgpuContext, result: ReadbackResult) {
        self.state.readbacks.fetch_add(1, Ordering::SeqCst);
        self.state
            .last_readback_generation
            .store(result.generation, Ordering::SeqCst);
        if let Some(bytes) = result.bytes.get(0..4) {
            let id = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
            if id != 0 {
                self.state.visible_picks.fetch_add(1, Ordering::SeqCst);
            }
        }
    }

    fn teardown(&mut self) {
        self.state.teardowns.fetch_add(1, Ordering::SeqCst);
        self.renderer = None;
    }
}

impl Drop for SoakScene {
    fn drop(&mut self) {
        self.state.dropped.store(true, Ordering::SeqCst);
    }
}

#[derive(Default)]
struct Observed {
    stats: Mutex<Vec<RenderStats>>,
    errors: Mutex<Vec<RenderError>>,
}

impl Observed {
    fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
        mutex.lock().unwrap_or_else(|poison| poison.into_inner())
    }
}

struct SoakRig {
    handle: nsh_render_wgpu::WgpuHandle,
    state: Arc<SoakState>,
}

#[test]
#[ignore = "soak test; run with --ignored"]
fn sustained_multi_viewport_render_resize_pick_and_device_loss() {
    let domain = WgpuDeviceDomain::new(WgpuOptions {
        allow_software_adapter: true,
        memory_budget: Some(CACHE_BUDGET),
        slots: SLOTS,
        recovery: nsh_render_wgpu::RecoveryOptions {
            max_attempts: 50,
            initial_backoff: Duration::from_millis(1),
            max_backoff: Duration::from_millis(5),
        },
        ..Default::default()
    });
    let observed = Arc::new(Observed::default());
    let mut rigs = Vec::new();
    for viewport in 0..VIEWPORTS {
        let state = Arc::new(SoakState::default());
        let frame_sink: FrameSink = {
            let state = state.clone();
            Arc::new(move |frame| {
                state
                    .last_frame_generation
                    .store(frame.generation(), Ordering::SeqCst);
            })
        };
        let event_sink: EventSink = {
            let observed = observed.clone();
            Arc::new(move |event| match event {
                RenderEvent::Stats(stats) => Observed::lock(&observed.stats).push(stats),
                RenderEvent::Error(error) => Observed::lock(&observed.errors).push(error),
                _ => {}
            })
        };
        let handle = domain.spawn(
            SoakScene::new(viewport, state.clone()),
            FrameOutlet::new(frame_sink),
            event_sink,
        );
        handle.resize(PhysicalSize::new(128, 96));
        handle.set_continuous(true);
        rigs.push(SoakRig { handle, state });
    }

    let now = Cell::new(0.0_f64);
    let tick = |domain: &WgpuDeviceDomain| {
        now.set(now.get() + 1.0 / 120.0);
        domain.tick(now.get(), 1.0 / 120.0);
    };

    // Wait for the first frames of generation 1.
    let started = Instant::now();
    while !rigs
        .iter()
        .all(|rig| rig.state.last_frame_generation.load(Ordering::SeqCst) >= 1)
    {
        tick(&domain);
        thread::sleep(Duration::from_millis(2));
        assert!(
            started.elapsed() < Duration::from_secs(20),
            "the soak viewports never started"
        );
    }

    let sizes = [(128, 96), (96, 128), (160, 90)];
    let mut losses = 0_u64;
    for step in 0..TICKS {
        tick(&domain);
        if step % 5 == 0 {
            thread::sleep(Duration::from_millis(1));
        }
        // Periodic resizes on one viewport at a time.
        if step > 0 && step % 47 == 0 {
            let index = (step / 47) as usize % VIEWPORTS;
            let (width, height) = sizes[(step / 47) as usize % sizes.len()];
            rigs[index].handle.resize(PhysicalSize::new(width, height));
        }
        // Two periodic device losses: the domain-wide generation bumps and
        // every viewport must rebuild and keep going.
        if (step == 100 || step == 220) && domain.force_device_lost() {
            losses += 1;
            let generation = losses + 1;
            let deadline = Instant::now() + Duration::from_secs(20);
            while !rigs
                .iter()
                .all(|rig| rig.state.last_frame_generation.load(Ordering::SeqCst) >= generation)
            {
                tick(&domain);
                thread::sleep(Duration::from_millis(2));
                assert!(
                    Instant::now() < deadline,
                    "generation {generation} never reached every soak viewport"
                );
            }
        }
    }

    // Stop rendering so the readback pipeline can drain. The waits below
    // are driven by observed state, not by a fixed wall-clock budget, so a
    // busy or software host advances them exactly as far as it needs to.
    for rig in &rigs {
        rig.handle.set_continuous(false);
    }
    for _ in 0..5 {
        tick(&domain);
        thread::sleep(Duration::from_millis(2));
    }
    // Wait for the last generation's pick readbacks to arrive before the
    // pipeline is drained: a late completion of an earlier generation must
    // not be what the final assertions observe.
    let readback_deadline = Instant::now() + Duration::from_secs(20);
    while !rigs.iter().all(|rig| {
        rig.state.readbacks.load(Ordering::SeqCst) > 0
            && rig.state.last_readback_generation.load(Ordering::SeqCst) == 3
    }) {
        tick(&domain);
        thread::sleep(Duration::from_millis(2));
        assert!(
            Instant::now() < readback_deadline,
            "the soak never delivered a generation-3 readback"
        );
    }
    // The copies still in flight now drain through their map callbacks'
    // wakes; the count must stop growing before the final assertions.
    // Hiding the viewport breaks the feedback loop first: a delivered
    // readback marks the scene dirty and a visible scene would owe another
    // frame (and another readback) forever.
    for rig in &rigs {
        rig.handle.set_visible(false);
    }
    let mut last: Vec<usize> = rigs
        .iter()
        .map(|rig| rig.state.readbacks.load(Ordering::SeqCst))
        .collect();
    let mut stable_since = Instant::now();
    let drain_deadline = Instant::now() + Duration::from_secs(10);
    loop {
        thread::sleep(Duration::from_millis(20));
        let current: Vec<usize> = rigs
            .iter()
            .map(|rig| rig.state.readbacks.load(Ordering::SeqCst))
            .collect();
        if current == last {
            if stable_since.elapsed() >= Duration::from_millis(200) {
                break;
            }
        } else {
            last = current;
            stable_since = Instant::now();
        }
        assert!(
            Instant::now() < drain_deadline,
            "the readback pipeline never drained"
        );
    }

    let errors = Observed::lock(&observed.errors).clone();
    // A device loss is reported to the application by design; every error
    // the soak may see is that loss and nothing else.
    assert!(
        errors
            .iter()
            .all(|error| error.code == "ERR_NSH_RENDER_DEVICE_LOST"),
        "the soak reported an unexpected error: {errors:?}"
    );

    assert_eq!(losses, 2, "the soak must exercise two device losses");
    for (index, rig) in rigs.iter().enumerate() {
        let state = &rig.state;
        // The soak's ticks are a blast, not a clock the assertions may
        // count on: what matters is that every generation rendered (waited
        // for above) and the pick pipeline answered on the last one.
        assert!(
            state.renders.load(Ordering::SeqCst) > 0,
            "viewport {index} never rendered"
        );
        assert!(
            state.setups.load(Ordering::SeqCst) >= 3,
            "viewport {index} did not set up on all three generations"
        );
        assert!(
            state.teardowns.load(Ordering::SeqCst) >= 2,
            "viewport {index} did not tear down the lost generations"
        );
        assert!(
            state.readbacks.load(Ordering::SeqCst) > 0,
            "viewport {index} never completed a pick readback"
        );
        assert!(
            state.visible_picks.load(Ordering::SeqCst) > 0,
            "viewport {index} never picked a visible draw"
        );
        assert_eq!(
            state.last_readback_generation.load(Ordering::SeqCst),
            3,
            "viewport {index} delivered a readback from a superseded generation"
        );
        assert_eq!(
            state.last_frame_generation.load(Ordering::SeqCst),
            3,
            "viewport {index} did not render after the last loss"
        );
        assert!(
            !state.dropped.load(Ordering::SeqCst),
            "viewport {index}'s scene was dropped during the soak"
        );
        assert!(
            state.cache_high_water.load(Ordering::SeqCst) <= CACHE_BUDGET,
            "viewport {index} saw the cache outgrow its budget: {} > {CACHE_BUDGET}",
            state.cache_high_water.load(Ordering::SeqCst)
        );
    }

    let stats = Observed::lock(&observed.stats).clone();
    assert!(!stats.is_empty(), "the soak emitted no frame statistics");
    for snapshot in &stats {
        assert_eq!(snapshot.pool_slots, SLOTS as u32, "{snapshot:?}");
        assert!(
            snapshot.pool_in_flight <= snapshot.pool_slots,
            "an in-flight slot leaked past the pool: {snapshot:?}"
        );
        assert!(
            snapshot.cache_bytes <= CACHE_BUDGET,
            "a stats snapshot reports an unbounded cache: {snapshot:?}"
        );
        assert!(
            snapshot.generation >= 1 && snapshot.generation <= 3,
            "an unexpected generation appeared: {snapshot:?}"
        );
        assert!(!snapshot.target.is_empty(), "{snapshot:?}");
        let texels = u64::from(snapshot.target.width) * u64::from(snapshot.target.height);
        assert_eq!(
            snapshot.target_bytes,
            texels * 4,
            "the target bytes disagree with the extent: {snapshot:?}"
        );
    }
    assert!(
        stats.iter().any(|snapshot| snapshot.generation == 2)
            && stats.iter().any(|snapshot| snapshot.generation == 3),
        "the soak never observed both recovered generations"
    );

    for rig in &rigs {
        rig.handle.shutdown();
    }
}

const IDENTITY: [[f32; 4]; 4] = [
    [1.0, 0.0, 0.0, 0.0],
    [0.0, 1.0, 0.0, 0.0],
    [0.0, 0.0, 1.0, 0.0],
    [0.0, 0.0, 0.0, 1.0],
];

/// A unit quad on the clip-space `z = 0` plane.
fn quad() -> Mesh {
    let positions = [
        [-1.0, -1.0, 0.0],
        [1.0, -1.0, 0.0],
        [1.0, 1.0, 0.0],
        [-1.0, 1.0, 0.0],
    ];
    let normals = [[0.0, 0.0, 1.0]; 4];
    Mesh::new(&positions, &normals, &[0, 1, 2, 0, 2, 3])
}

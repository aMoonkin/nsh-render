//! Performance regression guards for the built-in [`SceneRenderer`].
//!
//! The six-stack benchmark that motivated Phase 1 measured `8–20 µs` of CPU
//! time per draw because every draw content-hashed and re-uploaded its mesh.
//! These tests render 1,000 and 10,000 draws through the real renderer and
//! require both the structural fixes — one instanced draw call per mesh and
//! shading, one cached mesh upload — and a per-draw CPU budget far below the
//! old regime. They are deterministic in what they assert (call counts and
//! cache occupancy), so a timing outlier can only come from an actual return
//! to per-draw work.
//!
//! The test needs a real wgpu adapter, like `neutral_parity` and
//! `wp1_throughput`.

use std::time::{Duration, Instant};

use nsh_render_core::PhysicalSize;
use nsh_render_scene::{Frame, Material, Mesh, Shading};
use nsh_render_scene_wgpu::SceneRenderer;

const SIZE: PhysicalSize = PhysicalSize {
    width: 256,
    height: 256,
};
const FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Rgba8Unorm;

/// The CPU cost allowed per draw: preparing the per-draw records and
/// recording the pass. The old per-draw content hash and upload cost
/// `8–20 µs`; this ceiling keeps a healthy run at a small fraction of the
/// old regime while leaving room for a busy CI machine. A debug build pays
/// for bounds checks and unoptimised arithmetic, so it gets a wider budget
/// than a release build without ever approaching the old regime.
fn per_draw_budget() -> Duration {
    if cfg!(debug_assertions) {
        Duration::from_micros(50)
    } else {
        Duration::from_micros(10)
    }
}

/// Frames measured after warm-up. The minimum is reported so an unrelated
/// scheduling hiccup cannot fail the regression guard.
const SAMPLES: usize = 6;

#[test]
fn one_thousand_draws_stay_fast_and_batched() {
    run(1_000);
}

#[test]
fn ten_thousand_draws_stay_fast_and_batched() {
    run(10_000);
}

fn run(count: usize) {
    let (device, queue) = device();
    let target = target(&device);
    let mesh = quad();
    let material = Material {
        base_color: [0.84, 0.36, 0.12, 1.0],
        shading: Shading::Flat,
    };
    let models = models(count);
    let mut renderer = SceneRenderer::new(&device, FORMAT, 1);
    let mut frame = Frame::new();
    frame.clear([0.0, 0.0, 0.0, 1.0]);
    frame.draw_instanced(&mesh, &material, &models);

    // Warm-up: first use compiles pipelines and uploads the one mesh.
    let mut best = Duration::MAX;
    for sample in 0..SAMPLES {
        let elapsed = render(&device, &queue, &mut renderer, &target, &frame);
        if sample > 0 {
            // The first measured frame may still pay a lazy allocation; a
            // steady-state CPU cost is what a draw loop actually pays.
            best = best.min(elapsed);
        }
    }

    let summary = renderer.last_summary();
    assert_eq!(
        summary.color_draw_calls, 1,
        "{count} draws of one mesh and shading must collapse into one instanced call"
    );
    assert_eq!(summary.color_instances, count as u32);
    assert_eq!(
        renderer.cached_meshes(),
        1,
        "geometry is cached by stable mesh id, never re-hashed per draw"
    );
    let per_draw = best / count as u32;
    let budget = per_draw_budget();
    assert!(
        per_draw <= budget,
        "{count} draws took {best:?} of CPU prepare/encode ({per_draw:?} per draw); \
         the budget is {budget:?} per draw"
    );
    eprintln!(
        "bench_regression: {count} draws prepared and recorded in {best:?} ({per_draw:?}/draw)"
    );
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

/// `count` copies of the same model: the per-draw preparation loop still
/// walks every one, which is exactly the cost the old renderer paid per
/// draw before it hashed the shared mesh.
fn models(count: usize) -> Vec<[[f32; 4]; 4]> {
    vec![IDENTITY; count]
}

fn device() -> (wgpu::Device, wgpu::Queue) {
    let instance = wgpu::Instance::new(wgpu::InstanceDescriptor {
        backends: wgpu::Backends::all(),
        ..wgpu::InstanceDescriptor::new_without_display_handle()
    });
    let adapter = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
        power_preference: wgpu::PowerPreference::HighPerformance,
        ..Default::default()
    }))
    .or_else(|_| {
        pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
            power_preference: wgpu::PowerPreference::HighPerformance,
            force_fallback_adapter: true,
            compatible_surface: None,
        }))
    })
    .expect("a wgpu adapter");
    pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor {
        label: Some("bench regression device"),
        required_features: wgpu::Features::empty(),
        required_limits: adapter.limits(),
        memory_hints: wgpu::MemoryHints::MemoryUsage,
        ..Default::default()
    }))
    .expect("a wgpu device")
}

fn target(device: &wgpu::Device) -> wgpu::TextureView {
    device
        .create_texture(&wgpu::TextureDescriptor {
            label: Some("bench regression target"),
            size: wgpu::Extent3d {
                width: SIZE.width,
                height: SIZE.height,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: FORMAT,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
            view_formats: &[],
        })
        .create_view(&wgpu::TextureViewDescriptor::default())
}

/// Records one frame and returns the CPU time `render` plus `encoder.finish`
/// spent on it.
fn render(
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    renderer: &mut SceneRenderer,
    target: &wgpu::TextureView,
    frame: &Frame,
) -> Duration {
    let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
        label: Some("bench regression frame"),
    });
    let start = Instant::now();
    renderer.render(device, queue, &mut encoder, target, None, SIZE, frame);
    let encoded = encoder.finish();
    let elapsed = start.elapsed();
    let index = queue.submit([encoded]);
    // Wait for the frame before submitting the next one: without this the
    // queue would grow by one submission per sample and the GPU would run
    // arbitrarily far behind, distorting both the memory use and the
    // timing of the measurement.
    let _ = device.poll(wgpu::PollType::Wait {
        submission_index: Some(index),
        timeout: Some(Duration::from_secs(5)),
    });
    elapsed
}

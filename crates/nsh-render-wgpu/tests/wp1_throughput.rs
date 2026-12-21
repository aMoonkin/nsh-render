//! WP1: built-in scene throughput and geometry handles.
//!
//! The proof renders 10,000 quads through the real [`SceneRenderer`] twice —
//! once with [`Frame::draw`] and once with [`Frame::draw_instanced`] — and
//! checks that
//!
//! - consecutive draws of one mesh and shading collapse into a single
//!   instanced draw call in both the colour and the reverse id pass,
//! - every instance keeps its own model matrix: the id target holds many
//!   distinct draw ids at the expected texels,
//! - the one mesh is uploaded once and reused by id (no content hashing),
//! - the CPU prepare/encode side stays comfortably cheap for 10,000 draws,
//! - a mesh no frame draws for the idle window is dropped from the cache.
//!
//! macOS is where the full workspace matrix runs here; the test needs a real
//! wgpu adapter, like `neutral_parity` and `pick_parity`.

use std::{
    collections::HashSet,
    sync::mpsc,
    time::{Duration, Instant},
};

use nsh_render_core::PhysicalSize;
use nsh_render_scene::{Frame, Material, Mesh, Shading};
use nsh_render_scene_wgpu::SceneRenderer;

const SIZE: PhysicalSize = PhysicalSize {
    width: 512,
    height: 512,
};
const FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Rgba8Unorm;

/// The quads are laid out on a 100×100 grid: 10,000 draws.
const GRID: usize = 100;
const COUNT: usize = GRID * GRID;
/// The colour pass batches all 10,000 instances into one draw call.
const BATCHED_CALLS: u32 = 1;
/// A single frame's CPU preparation and command recording must stay well
/// under this; the point is to catch a return to per-draw allocation or
/// per-draw hashing, not to benchmark the GPU.
const ENCODE_BUDGET: Duration = Duration::from_secs(1);
/// `MESH_IDLE_FRAMES` in `nsh-render-scene-wgpu`; an entry goes when a
/// frame is more than this many frames newer than its last use.
const MESH_IDLE_FRAMES: usize = 120;

#[test]
fn ten_thousand_instances_batch_pick_and_stay_cheap() {
    let (device, queue) = device();
    let (_, target) = target(&device);
    let mesh = quad();
    let material = material();
    let models = models();
    let mut renderer = SceneRenderer::new(&device, FORMAT, 1);

    let frame = frame(&mesh, &material, &models, true);
    let elapsed = render(&device, &queue, &mut renderer, &target, &frame);
    let summary = renderer.last_summary();
    assert_eq!(
        summary.color_draw_calls, BATCHED_CALLS,
        "10,000 draws of one mesh and shading are one instanced draw call"
    );
    assert_eq!(summary.color_instances, COUNT as u32);
    assert_eq!(summary.id_draw_calls, BATCHED_CALLS);
    assert_eq!(summary.id_instances, COUNT as u32);
    assert_eq!(
        renderer.cached_meshes(),
        1,
        "the mesh cache is keyed by id, not content"
    );
    assert!(
        elapsed < ENCODE_BUDGET,
        "preparing and recording 10,000 draws took {elapsed:?}"
    );

    let texture = renderer.id_target().expect("the frame owed picks");
    let ids = read_ids(&device, &queue, texture);
    for quad in [0, 1, 57, COUNT / 2, COUNT - 1] {
        let [x, y] = texel(quad);
        let raw = ids[y as usize * SIZE.width as usize + x as usize];
        assert_eq!(
            raw,
            quad as u32 + 1,
            "quad {quad} keeps its own draw id, so its instance model was used"
        );
    }
    let visible: HashSet<u32> = ids.iter().copied().filter(|id| *id != 0).collect();
    assert!(
        visible.len() >= 1_000,
        "only {} distinct draw ids are visible; instancing lost the models",
        visible.len()
    );
    assert!(
        ids.iter().all(|id| *id as usize <= COUNT),
        "the id pass encoded a draw the frame never recorded"
    );
}

#[test]
fn the_single_draw_api_produces_the_same_batched_ids() {
    let (device, queue) = device();
    let (_, target) = target(&device);
    let mesh = quad();
    let material = material();
    let models = models();
    let mut renderer = SceneRenderer::new(&device, FORMAT, 1);

    let instanced = frame(&mesh, &material, &models, true);
    render(&device, &queue, &mut renderer, &target, &instanced);
    assert_eq!(renderer.last_summary().color_draw_calls, BATCHED_CALLS);
    let instanced_ids = read_ids(
        &device,
        &queue,
        renderer.id_target().expect("the frame owed picks"),
    );

    // The same draws, recorded one call at a time, batch identically and
    // answer identically.
    let singles = frame(&mesh, &material, &models, false);
    render(&device, &queue, &mut renderer, &target, &singles);
    assert_eq!(renderer.last_summary().color_draw_calls, BATCHED_CALLS);
    let single_ids = read_ids(
        &device,
        &queue,
        renderer.id_target().expect("the frame owed picks"),
    );

    assert_eq!(
        instanced_ids, single_ids,
        "draw_instanced and repeated draw produce the same frame"
    );
}

#[test]
fn an_unused_mesh_upload_is_evicted_after_the_idle_window() {
    let (device, queue) = device();
    let (_, target) = target(&device);
    let material = material();
    let mut renderer = SceneRenderer::new(&device, FORMAT, 1);
    // One fresh mesh per frame: without eviction the cache would grow by
    // one upload every frame.
    let frames = MESH_IDLE_FRAMES + 40;
    for _ in 0..frames {
        let mesh = quad();
        let mut frame = Frame::new();
        frame.draw(&mesh, &material, IDENTITY);
        let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
            label: Some("wp1 eviction frame"),
        });
        renderer.render(&device, &queue, &mut encoder, &target, None, SIZE, &frame);
        queue.submit([encoder.finish()]);
    }
    assert!(
        renderer.cached_meshes() <= MESH_IDLE_FRAMES + 1,
        "{} mesh uploads are retained; the idle window did not evict",
        renderer.cached_meshes()
    );
}

const IDENTITY: [[f32; 4]; 4] = [
    [1.0, 0.0, 0.0, 0.0],
    [0.0, 1.0, 0.0, 0.0],
    [0.0, 0.0, 1.0, 0.0],
    [0.0, 0.0, 0.0, 1.0],
];

fn material() -> Material {
    Material {
        base_color: [0.84, 0.36, 0.12, 1.0],
        shading: Shading::Flat,
    }
}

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

/// `GRID × GRID` cells across clip space, `z = 0.5`, each a small quad.
fn models() -> Vec<[[f32; 4]; 4]> {
    let step = 2.0 / GRID as f32;
    let scale = step * 0.375;
    let start = -1.0 + step / 2.0;
    let mut models = Vec::with_capacity(COUNT);
    for row in 0..GRID {
        for column in 0..GRID {
            let x = start + column as f32 * step;
            let y = start + row as f32 * step;
            models.push([
                [scale, 0.0, 0.0, 0.0],
                [0.0, scale, 0.0, 0.0],
                [0.0, 0.0, 1.0, 0.0],
                [x, y, 0.5, 1.0],
            ]);
        }
    }
    models
}

/// The frame both APIs describe, with picks at a few instance centres.
fn frame(mesh: &Mesh, material: &Material, models: &[[[f32; 4]; 4]], instanced: bool) -> Frame {
    let mut frame = Frame::new();
    frame.clear([0.0, 0.0, 0.0, 1.0]);
    if instanced {
        frame.draw_instanced(mesh, material, models);
    } else {
        for model in models {
            frame.draw(mesh, material, *model);
        }
    }
    for quad in [0, COUNT / 2, COUNT - 1] {
        frame.pick(logical_center(quad));
    }
    frame
}

/// The texel at one quad's centre.
fn texel(quad: usize) -> [u32; 2] {
    let row = quad / GRID;
    let column = quad % GRID;
    let step = 2.0 / GRID as f32;
    let x = -1.0 + step / 2.0 + column as f32 * step;
    let y = -1.0 + step / 2.0 + row as f32 * step;
    let px = (x * 0.5 + 0.5) * SIZE.width as f32;
    let py = (0.5 - y * 0.5) * SIZE.height as f32;
    [px.floor() as u32, py.floor() as u32]
}

fn logical_center(quad: usize) -> [f32; 2] {
    let [x, y] = texel(quad);
    [x as f32 + 0.5, y as f32 + 0.5]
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
        label: Some("wp1 test device"),
        required_features: wgpu::Features::empty(),
        required_limits: adapter.limits(),
        memory_hints: wgpu::MemoryHints::MemoryUsage,
        ..Default::default()
    }))
    .expect("a wgpu device")
}

fn target(device: &wgpu::Device) -> (wgpu::Texture, wgpu::TextureView) {
    let texture = device.create_texture(&wgpu::TextureDescriptor {
        label: Some("wp1 target"),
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
    });
    let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
    (texture, view)
}

/// Records one frame and returns the CPU time `render` plus
/// `encoder.finish` spent on it.
fn render(
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    renderer: &mut SceneRenderer,
    target: &wgpu::TextureView,
    frame: &Frame,
) -> Duration {
    let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
        label: Some("wp1 frame"),
    });
    let start = Instant::now();
    renderer.render(device, queue, &mut encoder, target, None, SIZE, frame);
    let encoded = encoder.finish();
    let elapsed = start.elapsed();
    queue.submit([encoded]);
    elapsed
}

fn read_ids(device: &wgpu::Device, queue: &wgpu::Queue, texture: &wgpu::Texture) -> Vec<u32> {
    let bytes_per_row = SIZE.width * 4;
    // Both are 256-byte aligned for a 512-wide R32Uint target.
    let buffer = device.create_buffer(&wgpu::BufferDescriptor {
        label: Some("wp1 id readback"),
        size: u64::from(bytes_per_row) * u64::from(SIZE.height),
        usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
        mapped_at_creation: false,
    });
    let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
        label: Some("wp1 id copy"),
    });
    encoder.copy_texture_to_buffer(
        wgpu::TexelCopyTextureInfo {
            texture,
            mip_level: 0,
            origin: wgpu::Origin3d::ZERO,
            aspect: wgpu::TextureAspect::All,
        },
        wgpu::TexelCopyBufferInfo {
            buffer: &buffer,
            layout: wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(bytes_per_row),
                rows_per_image: Some(SIZE.height),
            },
        },
        wgpu::Extent3d {
            width: SIZE.width,
            height: SIZE.height,
            depth_or_array_layers: 1,
        },
    );
    queue.submit([encoder.finish()]);

    let slice = buffer.slice(..);
    let (tx, rx) = mpsc::channel();
    slice.map_async(wgpu::MapMode::Read, move |result| {
        let _ = tx.send(result);
    });
    device
        .poll(wgpu::PollType::wait_indefinitely())
        .expect("the device completes the id copy");
    rx.recv_timeout(Duration::from_secs(10))
        .expect("the id map callback fires")
        .expect("the id buffer maps");
    let mapped = slice.get_mapped_range();
    let mut ids = Vec::with_capacity((SIZE.width * SIZE.height) as usize);
    for row in mapped.chunks_exact(bytes_per_row as usize) {
        for word in row.as_chunks::<4>().0 {
            ids.push(u32::from_le_bytes([word[0], word[1], word[2], word[3]]));
        }
    }
    drop(mapped);
    buffer.unmap();
    ids
}

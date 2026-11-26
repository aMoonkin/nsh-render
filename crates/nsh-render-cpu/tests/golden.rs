//! The software backend's golden image: a lit cube on a grid at 320×200.
//!
//! The scene is written only against `nsh_render_core::scene`, driven
//! through the real host seam (`CpuRuntime` + `ViewHandle`), and compared
//! with a committed PNG per pixel within a tolerance — not by hash, so a
//! floating-point difference between architectures does not fail the build.
//!
//! Regenerate the committed image after an intentional rendering change:
//!
//! ```sh
//! NSH_RENDER_CPU_UPDATE_GOLDEN=1 cargo test -p nsh-render-cpu --test golden
//! ```

use std::{
    fs::File,
    io::BufWriter,
    path::{Path, PathBuf},
    sync::{Arc, mpsc},
    time::Duration,
};

use nsh_render_core::{
    EventSink, FrameSink, PhysicalSize, RenderError, RenderOptions, Runtime as _, ViewHandle,
    scene::{Frame, Lines, Material, Mesh, Scene, Shading, View},
};

use nsh_render_cpu::CpuRuntime;

const SIZE: PhysicalSize = PhysicalSize {
    width: 320,
    height: 200,
};

/// The per-channel tolerance for a committed pixel.
const TOLERANCE: u8 = 8;

/// The fraction of pixels that must be within tolerance.
const REQUIRED_COVERAGE: f64 = 0.995;

/// The clear color, premultiplied and quantised, for the coverage check.
const BACKGROUND: [u8; 4] = [5, 8, 13, 255];

const IDENTITY: [[f32; 4]; 4] = [
    [1.0, 0.0, 0.0, 0.0],
    [0.0, 1.0, 0.0, 0.0],
    [0.0, 0.0, 1.0, 0.0],
    [0.0, 0.0, 0.0, 1.0],
];

/// The phase-B proof scene: a lambert cube standing on a line grid.
struct CubeOnGrid {
    cube: Mesh,
    grid: Lines,
}

impl CubeOnGrid {
    fn new() -> Self {
        Self {
            cube: cube_mesh(),
            grid: grid_lines(),
        }
    }
}

impl Scene for CubeOnGrid {
    fn frame(&mut self, view: &View, frame: &mut Frame) -> Result<(), RenderError> {
        let aspect = view.size.width as f32 / view.size.height.max(1) as f32;
        let eye = [4.14, 3.11, -3.63];
        let target = [0.0, 0.25, 0.0];
        let view_projection = multiply(
            &perspective_rh(45.0_f32.to_radians(), aspect, 0.1, 100.0),
            &look_at_rh(eye, target, [0.0, 1.0, 0.0]),
        );
        frame.clear([0.02, 0.03, 0.05, 1.0]);
        frame.set_camera(view_projection);
        frame.set_light([0.55, 0.85, 0.45], [1.0, 0.96, 0.9, 1.0], 0.22);
        frame.draw(
            &self.cube,
            &Material {
                base_color: [0.84, 0.36, 0.12, 1.0],
                shading: Shading::Lambert,
            },
            IDENTITY,
        );
        frame.draw_lines(&self.grid, [0.22, 0.30, 0.38, 1.0], IDENTITY);
        Ok(())
    }
}

#[test]
fn a_cube_on_a_grid_matches_the_golden_image() {
    let pixels = render(CubeOnGrid::new());
    assert_eq!(pixels.len(), (SIZE.width * SIZE.height * 4) as usize);

    let path = golden_path();
    if std::env::var_os("NSH_RENDER_CPU_UPDATE_GOLDEN").is_some() {
        write_png(&path, &pixels).expect("write the golden image");
        eprintln!("wrote {}", path.display());
        return;
    }
    let (width, height, golden) = read_png(&path);
    assert_eq!((width, height), (SIZE.width, SIZE.height));
    assert_eq!(golden.len(), pixels.len());

    let total = (SIZE.width * SIZE.height) as usize;
    let mut within = 0_usize;
    let mut foreground = 0_usize;
    let mut difference_sum = 0_u64;
    let mut worst = 0_u8;
    for (actual, expected) in pixels
        .as_chunks::<4>()
        .0
        .iter()
        .zip(golden.as_chunks::<4>().0)
    {
        let difference = (0..4)
            .map(|channel| actual[channel].abs_diff(expected[channel]))
            .max()
            .unwrap_or(0);
        if difference <= TOLERANCE {
            within += 1;
        }
        let from_background = (0..4)
            .map(|channel| actual[channel].abs_diff(BACKGROUND[channel]))
            .max()
            .unwrap_or(0);
        if from_background > 12 {
            foreground += 1;
        }
        difference_sum += u64::from(difference);
        worst = worst.max(difference);
    }
    let coverage = within as f64 / total as f64;
    let mean = difference_sum as f64 / total as f64;
    assert!(
        coverage >= REQUIRED_COVERAGE,
        "only {:.4} of pixels are within {TOLERANCE} of the golden (worst {worst}, mean {mean:.3})",
        coverage,
    );
    // A coverage threshold alone would pass on a blank frame: the cube and
    // the grid must actually be in the image.
    assert!(
        foreground >= total / 20,
        "only {foreground} of {total} pixels differ from the background; the cube and grid are missing",
    );
    assert!(
        foreground <= total * 9 / 10,
        "the background vanished: {foreground} of {total} pixels are foreground",
    );
    assert!(
        mean <= 1.5,
        "the image differs from the golden by {mean:.3} on average"
    );
}

#[test]
fn the_same_scene_renders_the_same_pixels() {
    assert_eq!(render(CubeOnGrid::new()), render(CubeOnGrid::new()));
}

/// Renders one frame through the real runtime seam.
fn render(scene: CubeOnGrid) -> Vec<u8> {
    let runtime = CpuRuntime::new(RenderOptions::default());
    assert_eq!(runtime.granted_sample_count(), 1);
    let (tx, rx) = mpsc::channel();
    let frames: FrameSink = Arc::new(move |frame| {
        let _ = tx.send(frame);
    });
    let events: EventSink = Arc::new(|_| {});
    let handle = runtime.spawn(scene, frames, events);
    handle.resize(SIZE);
    handle.set_scale_factor(1.0);
    runtime.tick(0.0, 1.0 / 60.0);
    let frame = rx
        .recv_timeout(Duration::from_secs(5))
        .expect("the CPU worker delivers a frame");
    handle.shutdown();
    let frame = match frame {
        nsh_render_core::Frame::Readback(frame) => frame,
        _ => panic!("the software backend delivers readback frames"),
    };
    assert_eq!(frame.size, SIZE);
    assert_eq!(frame.generation, 1);
    frame.pixels
}

fn golden_path() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("golden")
        .join("cube_on_grid_320x200.png")
}

fn write_png(path: &Path, pixels: &[u8]) -> std::io::Result<()> {
    let file = BufWriter::new(File::create(path)?);
    let mut encoder = png::Encoder::new(file, SIZE.width, SIZE.height);
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    let mut writer = encoder.write_header()?;
    writer.write_image_data(pixels)?;
    Ok(())
}

fn read_png(path: &Path) -> (u32, u32, Vec<u8>) {
    let file = File::open(path).unwrap_or_else(|error| {
        panic!(
            "open {}: {error} (regenerate with NSH_RENDER_CPU_UPDATE_GOLDEN=1)",
            path.display()
        )
    });
    let decoder = png::Decoder::new(std::io::BufReader::new(file));
    let mut reader = decoder.read_info().expect("read the golden PNG header");
    let mut pixels = vec![
        0;
        reader
            .output_buffer_size()
            .expect("a known golden buffer size")
    ];
    let info = reader
        .next_frame(&mut pixels)
        .expect("decode the golden PNG");
    assert_eq!(info.color_type, png::ColorType::Rgba);
    assert_eq!(info.bit_depth, png::BitDepth::Eight);
    pixels.truncate(info.buffer_size());
    (info.width, info.height, pixels)
}

/// The six faces of a cube centred at `(0, 1, 0)` with half-extent 0.9,
/// one normal per position and two triangles per face.
fn cube_mesh() -> Mesh {
    let faces: [([f32; 3], [f32; 3], [f32; 3]); 6] = [
        ([0.0, 0.0, 1.0], [1.0, 0.0, 0.0], [0.0, 1.0, 0.0]),
        ([0.0, 0.0, -1.0], [-1.0, 0.0, 0.0], [0.0, 1.0, 0.0]),
        ([1.0, 0.0, 0.0], [0.0, 0.0, -1.0], [0.0, 1.0, 0.0]),
        ([-1.0, 0.0, 0.0], [0.0, 0.0, 1.0], [0.0, 1.0, 0.0]),
        ([0.0, 1.0, 0.0], [1.0, 0.0, 0.0], [0.0, 0.0, -1.0]),
        ([0.0, -1.0, 0.0], [1.0, 0.0, 0.0], [0.0, 0.0, 1.0]),
    ];
    let mut positions = Vec::new();
    let mut normals = Vec::new();
    let mut indices = Vec::new();
    for (normal, tangent, bitangent) in faces {
        let base = positions.len() as u32;
        for (u, v) in [(-1.0, -1.0), (1.0, -1.0), (1.0, 1.0), (-1.0, 1.0)] {
            positions.push([
                normal[0] * 0.9 + tangent[0] * (u * 0.9) + bitangent[0] * (v * 0.9),
                1.0 + normal[1] * 0.9 + tangent[1] * (u * 0.9) + bitangent[1] * (v * 0.9),
                normal[2] * 0.9 + tangent[2] * (u * 0.9) + bitangent[2] * (v * 0.9),
            ]);
            normals.push(normal);
        }
        indices.extend_from_slice(&[base, base + 1, base + 2, base, base + 2, base + 3]);
    }
    Mesh::new(&positions, &normals, &indices)
}

/// A `-10..=10` grid of unit lines on the ground plane, as one pair of
/// positions per line.
fn grid_lines() -> Lines {
    let mut positions = Vec::new();
    for i in -10_i32..=10 {
        let at = i as f32;
        positions.push([-10.0, 0.0, at]);
        positions.push([10.0, 0.0, at]);
        positions.push([at, 0.0, -10.0]);
        positions.push([at, 0.0, 10.0]);
    }
    Lines::new(&positions)
}

/// Column-major `a * b`.
fn multiply(a: &[[f32; 4]; 4], b: &[[f32; 4]; 4]) -> [[f32; 4]; 4] {
    let mut out = [[0.0; 4]; 4];
    for column in 0..4 {
        for row in 0..4 {
            out[column][row] = (0..4).map(|k| a[k][row] * b[column][k]).sum::<f32>();
        }
    }
    out
}

/// A right-handed perspective with clip-space `z` in `0..=1`, column-major.
fn perspective_rh(fov_y: f32, aspect: f32, near: f32, far: f32) -> [[f32; 4]; 4] {
    let f = 1.0 / (fov_y * 0.5).tan();
    [
        [f / aspect, 0.0, 0.0, 0.0],
        [0.0, f, 0.0, 0.0],
        [0.0, 0.0, far / (near - far), -1.0],
        [0.0, 0.0, (near * far) / (near - far), 0.0],
    ]
}

/// A right-handed look-at, column-major.
fn look_at_rh(eye: [f32; 3], target: [f32; 3], up: [f32; 3]) -> [[f32; 4]; 4] {
    let forward = normalize(sub(target, eye));
    let side = normalize(cross(forward, up));
    let up = cross(side, forward);
    [
        [side[0], up[0], -forward[0], 0.0],
        [side[1], up[1], -forward[1], 0.0],
        [side[2], up[2], -forward[2], 0.0],
        [-dot(side, eye), -dot(up, eye), dot(forward, eye), 1.0],
    ]
}

fn sub(a: [f32; 3], b: [f32; 3]) -> [f32; 3] {
    [a[0] - b[0], a[1] - b[1], a[2] - b[2]]
}

fn dot(a: [f32; 3], b: [f32; 3]) -> f32 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}

fn cross(a: [f32; 3], b: [f32; 3]) -> [f32; 3] {
    [
        a[1] * b[2] - a[2] * b[1],
        a[2] * b[0] - a[0] * b[2],
        a[0] * b[1] - a[1] * b[0],
    ]
}

fn normalize(v: [f32; 3]) -> [f32; 3] {
    let length = dot(v, v).sqrt();
    [v[0] / length, v[1] / length, v[2] / length]
}

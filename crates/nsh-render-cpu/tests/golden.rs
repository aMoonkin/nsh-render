//! The software backend's golden image: a lit cube on a grid at 320×200.
//!
//! The scene is written only against `nsh_render_scene`, driven
//! through the real host interface (`CpuRuntime` + `ViewHandle`), and compared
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

use nsh_render_core::{EventSink, FrameOutlet, FrameSink};
use nsh_render_runtime::{RenderOptions, Runtime as _, ViewHandle};

use nsh_render_cpu::CpuRuntime;

#[path = "support/scene.rs"]
mod fixture;

use fixture::{CubeOnGrid, SIZE};

/// The clear color, premultiplied and quantised, for coverage checks.
const BACKGROUND: [u8; 4] = [5, 8, 13, 255];

/// The per-channel tolerance for a committed pixel.
const TOLERANCE: u8 = 8;

/// The fraction of pixels that must be within tolerance.
const REQUIRED_COVERAGE: f64 = 0.995;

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
        "only {coverage:.4} of pixels are within {TOLERANCE} of the golden (worst {worst}, mean {mean:.3})",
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

/// Renders one frame through the real runtime interface.
fn render(scene: CubeOnGrid) -> Vec<u8> {
    let runtime = CpuRuntime::new(RenderOptions::default());
    assert_eq!(runtime.granted_sample_count(), 1);
    let (tx, rx) = mpsc::channel();
    let frames: FrameSink = Arc::new(move |delivery| {
        let _ = tx.send(delivery);
    });
    let events: EventSink = Arc::new(|_| {});
    let handle = runtime.spawn(scene, FrameOutlet::new(frames), events);
    handle.resize(SIZE);
    handle.set_scale_factor(1.0);
    runtime.tick(0.0, 1.0 / 60.0);
    let delivery = rx
        .recv_timeout(Duration::from_secs(5))
        .expect("the CPU worker delivers a frame");
    handle.shutdown();
    // The first frame of a fresh view: the outlet stamps the serial, and
    // the software backend rebuilds no device, so the generation stands at
    // its default.
    assert_eq!((delivery.serial(), delivery.generation()), (1, 0));
    let frame = match delivery.frame {
        nsh_render_core::Frame::Readback(frame) => frame,
        _ => panic!("the software backend delivers readback frames"),
    };
    assert_eq!(frame.size, SIZE);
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

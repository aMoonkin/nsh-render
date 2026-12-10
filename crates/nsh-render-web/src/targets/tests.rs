//! Portable tests for the web target policy: backing selection, extent and
//! generation transitions, and the statistics a frame reports.

use nsh_render_core::{PhysicalSize, PresentMode, SourceCapabilities};

use super::*;

#[test]
fn a_canvas_source_gets_the_webgpu_backing() {
    assert_eq!(
        WebTargetBacking::for_source(SourceCapabilities::webgpu_canvas()),
        WebTargetBacking::WebGpu
    );
}

#[test]
fn a_portable_source_gets_the_cpu_canvas_backing() {
    assert_eq!(
        WebTargetBacking::for_source(SourceCapabilities::default()),
        WebTargetBacking::Cpu2d
    );
    assert_eq!(
        WebTargetBacking::for_source(SourceCapabilities::readback()),
        WebTargetBacking::Cpu2d
    );
    // A native zero-copy declaration names no shape this host can carry, so
    // it falls back to the one copy a 2D canvas pays.
    assert_eq!(
        WebTargetBacking::for_source(SourceCapabilities::iosurface()),
        WebTargetBacking::Cpu2d
    );
}

#[test]
fn the_backing_names_the_presentation_mode() {
    assert_eq!(
        WebTargetBacking::WebGpu.present_mode(),
        PresentMode::WebGpuCanvas
    );
    assert_eq!(WebTargetBacking::Cpu2d.present_mode(), PresentMode::Upload);
}

#[test]
fn the_extent_bumps_its_generation_only_when_it_moves() {
    let mut extent = TargetExtent::new(PhysicalSize::new(320, 240));
    assert_eq!(extent.generation(), 1);
    assert_eq!(extent.size(), PhysicalSize::new(320, 240));
    assert!(
        !extent.resize(PhysicalSize::new(320, 240)),
        "the same extent is a no-op"
    );
    assert_eq!(extent.generation(), 1);
    assert!(extent.resize(PhysicalSize::new(640, 480)));
    assert_eq!(extent.generation(), 2);
    assert_eq!(extent.size(), PhysicalSize::new(640, 480));
}

#[test]
fn a_canvas_frame_is_zero_copy_and_a_cpu_frame_pays_one_upload() {
    let size = PhysicalSize::new(16, 8);
    let canvas = canvas_target_stats(size, 3, 7);
    assert_eq!(canvas.present_mode, PresentMode::WebGpuCanvas);
    assert_eq!(canvas.readback_bytes, 0, "a canvas presents in place");
    assert_eq!(canvas.target_bytes, 16 * 8 * 4);
    assert_eq!(canvas.displayed, 3);
    assert_eq!(canvas.generation, 7);

    let cpu = cpu_target_stats(size, 4, 1);
    assert_eq!(cpu.present_mode, PresentMode::Upload);
    assert_eq!(
        cpu.readback_bytes, cpu.target_bytes,
        "the framework's one copy is the whole hand-off"
    );
    assert_eq!(cpu.target_bytes, 16 * 8 * 4);
    assert_eq!(cpu.displayed, 4);
}

#[test]
fn an_empty_extent_still_reports_a_consistent_size() {
    let extent = TargetExtent::new(PhysicalSize::default());
    assert!(extent.size().is_empty());
    assert_eq!(extent.generation(), 1);
}

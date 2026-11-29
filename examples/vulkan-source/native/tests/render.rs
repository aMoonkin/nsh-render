//! The Vulkan source's renderer, headless: one frame through the same code
//! path the view loop uses, with no window and no presenter.
//!
//! The macOS CI runner has no MoltenVK, and a developer may have no loader
//! installed at all, so a missing loader or device skips the frame test
//! instead of failing it. The format conversion is pure CPU work and always
//! runs.

#![cfg(any(target_os = "macos", target_os = "windows"))]

use ash::vk;
use nsh_render::PhysicalSize;
use nsh_vulkan_source_native::renderer::{VulkanRenderer, rgba8_from, vulkan_available};

#[test]
fn one_frame_is_the_triangle_not_the_clear() {
    if !vulkan_available() {
        println!("skipped: no Vulkan loader");
        return;
    }

    let size = PhysicalSize::new(96, 64);
    let mut renderer = VulkanRenderer::new(size).expect("a device after vulkan_available");
    assert_eq!(renderer.size(), size);

    let pixels = renderer
        .render(std::f32::consts::FRAC_PI_6)
        .expect("one frame");
    assert_eq!(pixels.len(), 96 * 64 * 4, "tightly packed RGBA8");

    // The clear colour rules the corners; the triangle covers the centre,
    // whatever its rotation.
    let background: [u8; 4] = pixels[..4].try_into().expect("one RGBA pixel");
    let centre = (32 * 96 + 48) * 4;
    assert_ne!(
        pixels[centre..centre + 4],
        background,
        "the triangle is drawn over the clear colour"
    );
    let painted = pixels
        .as_chunks::<4>()
        .0
        .iter()
        .filter(|pixel| **pixel != background)
        .count();
    assert!(
        painted > (96 * 64) / 20,
        "the triangle covers a visible share of the frame ({painted} px)"
    );
}

#[test]
fn bgra_readback_is_reordered_to_rgba() {
    let mut bgra = [10u8, 20, 30, 255];
    rgba8_from(vk::Format::B8G8R8A8_UNORM, &mut bgra).expect("BGRA8 converts");
    assert_eq!(bgra, [30, 20, 10, 255], "red and blue swap");

    let mut rgba = [1u8, 2, 3, 4];
    rgba8_from(vk::Format::R8G8B8A8_UNORM, &mut rgba).expect("RGBA8 passes through");
    assert_eq!(rgba, [1, 2, 3, 4]);

    let mut other = [0u8; 4];
    assert!(
        rgba8_from(vk::Format::R16G16B16A16_SFLOAT, &mut other).is_err(),
        "an unknown format is an error, not a silent wrong colour"
    );
}

#[test]
fn a_zero_sized_target_is_rejected() {
    // No loader needed: the constructor rejects the size first.
    assert!(VulkanRenderer::new(PhysicalSize::default()).is_err());
}

/// The zero-copy path: the frame is rendered into an IOSurface-backed
/// MoltenVK image and read back here only as the test's own probe.
#[cfg(target_os = "macos")]
#[test]
fn a_surface_frame_is_metal_backed_and_holds_the_triangle() {
    if !vulkan_available() {
        println!("skipped: no Vulkan loader");
        return;
    }

    let size = PhysicalSize::new(96, 64);
    let mut renderer = VulkanRenderer::new_surface(size).expect("an IOSurface-backed device");
    assert_eq!(renderer.size(), size);
    let frame = renderer
        .render_surface(std::f32::consts::FRAC_PI_6)
        .expect("one surface frame")
        .expect("a free IOSurface slot");
    assert_eq!(frame.size, size);

    let pixels = renderer.surface_pixels().expect("the surface pixels");
    assert_eq!(pixels.len(), 96 * 64 * 4, "tightly packed RGBA8");
    let background: [u8; 4] = pixels[..4].try_into().expect("one RGBA pixel");
    let centre = (32 * 96 + 48) * 4;
    assert_ne!(
        pixels[centre..centre + 4],
        background,
        "the triangle is drawn over the clear colour"
    );
    let painted = pixels
        .as_chunks::<4>()
        .0
        .iter()
        .filter(|pixel| **pixel != background)
        .count();
    assert!(
        painted > (96 * 64) / 20,
        "the triangle covers a visible share of the frame ({painted} px)"
    );
}

/// The source promises the host a Metal surface on Apple, not a readback:
/// the host reads this declaration before paying for a handoff.
#[cfg(target_os = "macos")]
#[test]
fn the_source_declares_iosurface_frames() {
    use nsh_render::{FrameKinds, PresentMode, Renderer};

    let capabilities = nsh_vulkan_source_native::Vulkan.capabilities();
    assert!(
        capabilities.kinds.contains(FrameKinds::IOSURFACE),
        "the source offers IOSurface frames: {:?}",
        capabilities.kinds
    );
    assert_eq!(capabilities.preferred, PresentMode::IoSurface);
}

/// The Windows zero-copy path: the frame is a shared D3D12 texture the host
/// opens through the pool's NT handles. Runs on a Windows machine; the
/// cross-check at least compiles it.
#[cfg(target_os = "windows")]
#[test]
fn a_shared_frame_is_a_d3d12_texture_handle() {
    if !vulkan_available() {
        println!("skipped: no Vulkan loader");
        return;
    }

    let size = PhysicalSize::new(96, 64);
    let mut renderer = VulkanRenderer::new_shared(size).expect("a shared-texture device");
    assert_eq!(renderer.size(), size);
    let frame = renderer
        .render_shared(std::f32::consts::FRAC_PI_6)
        .expect("one shared frame")
        .expect("a free shared slot");
    assert_eq!(frame.size, size);
    assert!(frame.value > 0, "the produced fence carries a value");
    assert!(frame.slot < nsh_render::TARGET_SLOTS, "a pooled slot");
    assert!(
        !renderer.shared_unsupported(),
        "the host has not refused the pool"
    );
}

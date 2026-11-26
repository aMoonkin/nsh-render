//! Metal textures backed by retained, sRGB-tagged IOSurfaces.

use objc2_core_foundation::{CFDictionary, CFNumber, CFRetained, CFString, CFType};
use objc2_io_surface::{
    IOSurfaceRef, kIOSurfaceBytesPerElement, kIOSurfaceBytesPerRow, kIOSurfaceColorSpace,
    kIOSurfaceHeight, kIOSurfacePixelFormat, kIOSurfaceWidth,
};
use objc2_metal::{
    MTLDevice, MTLPixelFormat, MTLTextureDescriptor, MTLTextureType, MTLTextureUsage,
};

use nsh_render_core::PhysicalSize;

use super::{TargetBacking, TargetSlot};
use crate::TARGET_SLOTS;

const FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Bgra8Unorm;
const BGRA: i32 = 0x4247_5241;

/// Makes three IOSurface targets, or `None` if this is not a Metal device or
/// any surface/texture allocation fails. The caller then uses readback slots.
/// `sample_count` is the granted capability's; it is 1 today (multisampled
/// presentation is not implemented, and `resolve` grants no more).
pub(super) fn slots(
    device: &wgpu::Device,
    size: PhysicalSize,
    sample_count: u32,
) -> Option<Vec<TargetSlot>> {
    // SAFETY: this only checks the device's actual backend.
    unsafe { device.as_hal::<wgpu::hal::api::Metal>() }?;
    (0..TARGET_SLOTS)
        .map(|_| slot(device, size, sample_count))
        .collect::<Option<Vec<_>>>()
}

fn slot(device: &wgpu::Device, size: PhysicalSize, sample_count: u32) -> Option<TargetSlot> {
    let surface = surface(size.width, size.height)?;
    // SAFETY: the raw device is only read to create a texture on that device.
    let hal = unsafe { device.as_hal::<wgpu::hal::api::Metal>() }?;
    // SAFETY: the descriptor is a 2D BGRA texture matching the IOSurface and
    // permits exactly the rendering and sampling operations wgpu may perform.
    let raw = unsafe {
        let descriptor =
            MTLTextureDescriptor::texture2DDescriptorWithPixelFormat_width_height_mipmapped(
                MTLPixelFormat::BGRA8Unorm,
                size.width as usize,
                size.height as usize,
                false,
            );
        descriptor.setUsage(MTLTextureUsage::RenderTarget | MTLTextureUsage::ShaderRead);
        hal.raw_device()
            .newTextureWithDescriptor_iosurface_plane(&descriptor, &surface, 0)?
    };
    drop(hal);
    // SAFETY: `raw` is a single-level, single-layer 2D texture of `device`'s
    // Metal device, in `FORMAT`, with the stated physical extent and sample
    // count.
    let hal_texture = unsafe {
        wgpu::hal::metal::Device::texture_from_raw(
            raw,
            FORMAT,
            MTLTextureType::Type2D,
            1,
            sample_count,
            wgpu::hal::CopyExtent {
                width: size.width,
                height: size.height,
                depth: 1,
            },
        )
    };
    // SAFETY: the descriptor exactly describes `hal_texture` above.
    let texture = unsafe {
        device.create_texture_from_hal::<wgpu::hal::api::Metal>(
            hal_texture,
            &wgpu::TextureDescriptor {
                label: Some("nsh-render IOSurface"),
                size: wgpu::Extent3d {
                    width: size.width,
                    height: size.height,
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count,
                dimension: wgpu::TextureDimension::D2,
                format: FORMAT,
                // Core Animation shows the surface itself; nothing copies
                // this target, so it does not ask to be a copy source.
                usage: wgpu::TextureUsages::RENDER_ATTACHMENT
                    | wgpu::TextureUsages::TEXTURE_BINDING,
                view_formats: &[],
            },
        )
    };
    Some(TargetSlot {
        view: texture.create_view(&Default::default()),
        texture,
        size,
        in_flight: false,
        backing: TargetBacking::IoSurface { surface },
        submitted_at: None,
        presented_at: None,
    })
}

fn surface(width: u32, height: u32) -> Option<CFRetained<IOSurfaceRef>> {
    // SAFETY: these are IOSurface's property keys and alignment function.
    let (keys, row): ([&CFString; 5], usize) = unsafe {
        (
            [
                kIOSurfaceWidth,
                kIOSurfaceHeight,
                kIOSurfaceBytesPerElement,
                kIOSurfaceBytesPerRow,
                kIOSurfacePixelFormat,
            ],
            IOSurfaceRef::align_property(kIOSurfaceBytesPerRow, width as usize * 4),
        )
    };
    let numbers = [
        CFNumber::new_i64(i64::from(width)),
        CFNumber::new_i64(i64::from(height)),
        CFNumber::new_i32(4),
        CFNumber::new_i64(row as i64),
        CFNumber::new_i32(BGRA),
    ];
    let values: Vec<&CFType> = numbers.iter().map(|n| n.as_ref()).collect();
    let properties = CFDictionary::<CFString, CFType>::from_slices(&keys, &values);
    // SAFETY: the dictionary contains IOSurface properties with CFNumber values.
    let surface = unsafe { IOSurfaceRef::new(properties.as_opaque()) }?;
    // The window server converts these sRGB pixels to the display on the GPU.
    let srgb = CFString::from_static_str("kCGColorSpaceSRGB");
    // SAFETY: the sRGB name is a valid IOSurface color-space value.
    unsafe { surface.set_value(kIOSurfaceColorSpace, srgb.as_ref()) };
    Some(surface)
}

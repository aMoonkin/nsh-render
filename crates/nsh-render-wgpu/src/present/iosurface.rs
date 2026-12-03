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

/// The BGRA8 IOSurface pixel format.
const BGRA: i32 = 0x4247_5241;
/// `kCVPixelFormatType_64RGBAHalf`: half-float RGBA for the HDR path.
const RGHA: i32 = 0x5247_6841;

/// The Metal and IOSurface layout of one granted target format.
struct Layout {
    metal: MTLPixelFormat,
    wgpu: wgpu::TextureFormat,
    /// The IOSurface four-character pixel format.
    fourcc: i32,
    bytes_per_element: u32,
    color_space: &'static str,
}

fn layout(format: wgpu::TextureFormat) -> Option<Layout> {
    match format {
        wgpu::TextureFormat::Bgra8Unorm => Some(Layout {
            metal: MTLPixelFormat::BGRA8Unorm,
            wgpu: wgpu::TextureFormat::Bgra8Unorm,
            fourcc: BGRA,
            bytes_per_element: 4,
            color_space: "kCGColorSpaceSRGB",
        }),
        wgpu::TextureFormat::Rgba16Float => Some(Layout {
            metal: MTLPixelFormat::RGBA16Float,
            wgpu: wgpu::TextureFormat::Rgba16Float,
            fourcc: RGHA,
            bytes_per_element: 8,
            color_space: "kCGColorSpaceExtendedLinearSRGB",
        }),
        _ => None,
    }
}

/// Makes `slots` IOSurface targets for `format`, or `None` if this is not a
/// Metal device, the format has no IOSurface layout, or any surface/texture
/// allocation fails. The caller then uses readback slots.
///
/// The surface-backed texture is always single-sampled: a multisampled pass
/// resolves into it from the pool's separate colour attachment.
pub(super) fn slots(
    device: &wgpu::Device,
    size: PhysicalSize,
    format: wgpu::TextureFormat,
    slots: usize,
) -> Option<Vec<TargetSlot>> {
    let layout = layout(format)?;
    // SAFETY: this only checks the device's actual backend.
    unsafe { device.as_hal::<wgpu::hal::api::Metal>() }?;
    (0..slots)
        .map(|_| slot(device, size, &layout))
        .collect::<Option<Vec<_>>>()
}

fn slot(device: &wgpu::Device, size: PhysicalSize, layout: &Layout) -> Option<TargetSlot> {
    let surface = surface(size.width, size.height, layout)?;
    // SAFETY: the raw device is only read to create a texture on that device.
    let hal = unsafe { device.as_hal::<wgpu::hal::api::Metal>() }?;
    // SAFETY: the descriptor is a 2D texture matching the IOSurface and
    // permits exactly the rendering and sampling operations wgpu may perform.
    let raw = unsafe {
        let descriptor =
            MTLTextureDescriptor::texture2DDescriptorWithPixelFormat_width_height_mipmapped(
                layout.metal,
                size.width as usize,
                size.height as usize,
                false,
            );
        descriptor.setUsage(MTLTextureUsage::RenderTarget | MTLTextureUsage::ShaderRead);
        hal.raw_device()
            .newTextureWithDescriptor_iosurface_plane(&descriptor, &surface, 0)?
    };
    drop(hal);
    // SAFETY: `raw` is a single-level, single-layer, single-sample 2D
    // texture of `device`'s Metal device, in the layout's format, with the
    // stated physical extent.
    let hal_texture = unsafe {
        wgpu::hal::metal::Device::texture_from_raw(
            raw,
            layout.wgpu,
            MTLTextureType::Type2D,
            1,
            1,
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
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: layout.wgpu,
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
        msaa: None,
        size,
        in_flight: false,
        backing: TargetBacking::IoSurface { surface },
        submitted_at: None,
        presented_at: None,
        presenter_held: Default::default(),
    })
}

fn surface(width: u32, height: u32, layout: &Layout) -> Option<CFRetained<IOSurfaceRef>> {
    let bytes = usize::try_from(layout.bytes_per_element).unwrap_or(4);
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
            IOSurfaceRef::align_property(kIOSurfaceBytesPerRow, width as usize * bytes),
        )
    };
    let numbers = [
        CFNumber::new_i64(i64::from(width)),
        CFNumber::new_i64(i64::from(height)),
        CFNumber::new_i32(layout.bytes_per_element as i32),
        CFNumber::new_i64(row as i64),
        CFNumber::new_i32(layout.fourcc),
    ];
    let values: Vec<&CFType> = numbers.iter().map(|n| n.as_ref()).collect();
    let properties = CFDictionary::<CFString, CFType>::from_slices(&keys, &values);
    // SAFETY: the dictionary contains IOSurface properties with CFNumber values.
    let surface = unsafe { IOSurfaceRef::new(properties.as_opaque()) }?;
    // The window server converts these pixels to the display on the GPU.
    // HDR surfaces carry extended linear sRGB so their values pass through
    // unmapped; SDR surfaces carry sRGB.
    let space = CFString::from_static_str(layout.color_space);
    // SAFETY: the color-space name is a valid IOSurface value.
    unsafe { surface.set_value(kIOSurfaceColorSpace, space.as_ref()) };
    Some(surface)
}

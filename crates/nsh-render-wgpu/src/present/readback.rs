//! The portable CPU-copy target slots: a render texture and the staging
//! buffer every presented frame is copied into.

use nsh_render_core::PhysicalSize;

use super::{TargetBacking, TargetSlot};
use crate::capabilities::TargetCapabilities;

/// Builds the portable pool: `slots` render textures, each with the staging
/// buffer its presented frame is copied into.
pub(super) fn slots(
    device: &wgpu::Device,
    size: PhysicalSize,
    capabilities: &TargetCapabilities,
    slots: usize,
) -> Vec<TargetSlot> {
    (0..slots)
        .map(|_| {
            let texture = device.create_texture(&wgpu::TextureDescriptor {
                label: Some("nsh-render readback target"),
                size: wgpu::Extent3d {
                    width: size.width,
                    height: size.height,
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                // The presentable texture stays one sample; an MSAA pass
                // resolves into it through the slot's separate attachment.
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: capabilities.format,
                usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
                view_formats: &[],
            });
            let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
            let texel = capabilities
                .format
                .block_copy_size(None)
                .unwrap_or(4)
                .max(1);
            let padded_bytes_per_row =
                (size.width * texel).next_multiple_of(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT);
            let buffer = device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("nsh-render readback"),
                size: u64::from(padded_bytes_per_row) * u64::from(size.height),
                usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
                mapped_at_creation: false,
            });
            TargetSlot {
                texture,
                view,
                msaa: None,
                size,
                in_flight: false,
                direct_presented: false,
                backing: TargetBacking::Readback {
                    buffer,
                    padded_bytes_per_row,
                },
                submitted_at: None,
                presented_at: None,
                presenter_held: Default::default(),
            }
        })
        .collect()
}

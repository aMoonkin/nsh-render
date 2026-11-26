//! The portable CPU-copy target slots: a render texture and the staging
//! buffer every presented frame is copied into.

use nsh_render_core::PhysicalSize;

use super::{TargetBacking, TargetSlot};
use crate::TARGET_SLOTS;
use crate::capabilities::TargetCapabilities;

/// Builds the portable pool: `TARGET_SLOTS` render textures, each with the
/// staging buffer its presented frame is copied into.
pub(super) fn slots(
    device: &wgpu::Device,
    size: PhysicalSize,
    capabilities: &TargetCapabilities,
) -> Vec<TargetSlot> {
    (0..TARGET_SLOTS)
        .map(|_| {
            let texture = device.create_texture(&wgpu::TextureDescriptor {
                label: Some("nsh-render readback target"),
                size: wgpu::Extent3d {
                    width: size.width,
                    height: size.height,
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: capabilities.sample_count,
                dimension: wgpu::TextureDimension::D2,
                format: capabilities.format,
                usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
                view_formats: &[],
            });
            let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
            let padded_bytes_per_row =
                (size.width * 4).next_multiple_of(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT);
            let buffer = device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("nsh-render readback"),
                size: u64::from(padded_bytes_per_row) * u64::from(size.height),
                usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
                mapped_at_creation: false,
            });
            TargetSlot {
                texture,
                view,
                size,
                in_flight: false,
                backing: TargetBacking::Readback {
                    buffer,
                    padded_bytes_per_row,
                },
                submitted_at: None,
                presented_at: None,
            }
        })
        .collect()
}

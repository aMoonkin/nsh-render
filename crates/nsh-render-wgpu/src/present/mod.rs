//! The final render target pool and the presenter decision.
//!
//! A [`TargetPool`] owns the GPU-side slots one device generation renders
//! into — CPU-readback staging targets, Apple IOSurfaces or Windows shared
//! textures — and is the single source of the presenter facts a stats
//! snapshot reports (`present_mode`, `zero_copy`, `readback_bytes`, the
//! target's extent and bytes, and the pool's occupancy). A generation's
//! pool and readback service are declared before its context, so the
//! adopted Windows textures die before the device they were adopted on.

use std::{
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Instant,
};

#[cfg(not(any(target_os = "linux", feature = "readback-frames", test)))]
use nsh_render_core::protocol::codes;
use nsh_render_core::{MAX_TARGET_SLOTS, MIN_TARGET_SLOTS, PhysicalSize, PresentMode, RenderError};

use crate::capabilities::TargetCapabilities;
#[cfg(target_os = "windows")]
use crate::present::shared_texture::SharedTexturePool;

pub(crate) use shared_texture::Handshake;
#[cfg_attr(not(any(feature = "readback-frames", test)), allow(dead_code))]
pub(crate) mod readback;

#[cfg_attr(feature = "readback-frames", allow(dead_code))]
#[cfg(target_os = "linux")]
pub(crate) mod dmabuf;
pub(crate) mod host;
#[cfg(target_vendor = "apple")]
pub(crate) mod iosurface;
pub(crate) mod shared_texture;

/// One target's storage: the GPU texture rendered into, or the adapter
/// texture it is copied into on presentation.
pub(crate) enum TargetBacking {
    /// CPU pixels copied out of a staging buffer. Linux's portable GTK
    /// presenter uses it in production, as do every build under the test
    /// `readback-frames` feature; Apple and Windows production builds show
    /// zero-copy frames only.
    #[cfg_attr(not(any(feature = "readback-frames", test)), allow(dead_code))]
    Readback {
        buffer: wgpu::Buffer,
        padded_bytes_per_row: u32,
    },
    #[cfg(target_vendor = "apple")]
    IoSurface {
        surface: objc2_core_foundation::CFRetained<objc2_io_surface::IOSurfaceRef>,
    },
    #[cfg(target_os = "linux")]
    DmaBuf {
        export: dmabuf::DmaBufExport,
        /// Whether a previous frame's release barrier left the image in the
        /// external consumer's `GENERAL` layout, so the next use needs an
        /// acquire barrier.
        released: bool,
    },
    #[cfg(target_os = "windows")]
    SharedTexture {
        /// The pool this target belongs to.
        pool: Arc<SharedTexturePool>,
        /// The index of the target's texture in the pool.
        slot: usize,
        /// The shared texture a copy-mode frame is copied into; `None` when
        /// the frame renders into the shared texture directly.
        copy_target: Option<wgpu::Texture>,
    },
}

impl TargetBacking {
    /// The presenter path this backing implies.
    pub(crate) fn present_mode(&self) -> PresentMode {
        match self {
            Self::Readback { .. } => PresentMode::Readback,
            #[cfg(target_vendor = "apple")]
            Self::IoSurface { .. } => PresentMode::IoSurface,
            #[cfg(target_os = "linux")]
            Self::DmaBuf { .. } => PresentMode::DmaBuf,
            #[cfg(target_os = "windows")]
            Self::SharedTexture { .. } => PresentMode::SharedTexture,
        }
    }

    /// Whether frames on this backing reach the presenter without a CPU
    /// copy (an Apple IOSurface, a Linux DMA-BUF or a Windows shared D3D12
    /// texture).
    pub(crate) fn zero_copy(&self) -> bool {
        match self {
            Self::Readback { .. } => false,
            #[cfg(target_vendor = "apple")]
            Self::IoSurface { .. } => true,
            #[cfg(target_os = "linux")]
            Self::DmaBuf { .. } => true,
            #[cfg(target_os = "windows")]
            Self::SharedTexture { .. } => true,
        }
    }

    /// The bytes one presented frame copies from the GPU to the CPU: the
    /// whole padded target on the readback path, nothing on a zero-copy one.
    pub(crate) fn readback_bytes(&self, height: u32) -> u64 {
        match self {
            Self::Readback {
                padded_bytes_per_row,
                ..
            } => u64::from(*padded_bytes_per_row) * u64::from(height),
            #[cfg(target_vendor = "apple")]
            Self::IoSurface { .. } => 0,
            #[cfg(target_os = "linux")]
            Self::DmaBuf { .. } => 0,
            #[cfg(target_os = "windows")]
            Self::SharedTexture { .. } => 0,
        }
    }
}

/// The multisampled colour attachment a slot renders through when the
/// granted sample count is greater than one. The presentable
/// `texture`/`view` beside it stay single-sampled, so an IOSurface, a
/// shared texture and a readback copy all keep the layout their presenters
/// and copies expect.
pub(crate) struct MsaaTarget {
    /// Kept alive for the view; nothing reads the texture itself.
    pub(crate) _texture: wgpu::Texture,
    pub(crate) view: wgpu::TextureView,
    pub(crate) sample_count: u32,
}

pub(crate) struct TargetSlot {
    pub(crate) texture: wgpu::Texture,
    pub(crate) view: wgpu::TextureView,
    /// The multisampled colour attachment; `None` at one sample.
    pub(crate) msaa: Option<MsaaTarget>,
    pub(crate) size: PhysicalSize,
    pub(crate) in_flight: bool,
    /// Linux: the slot's frame was already handed to the presenter with an
    /// explicit sync fd, so the completion only clears `in_flight` and
    /// reports statistics instead of presenting again.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub(crate) direct_presented: bool,
    pub(crate) backing: TargetBacking,
    /// When the occupying frame was submitted (the pacing log's base).
    pub(crate) submitted_at: Option<Instant>,
    /// When the occupying frame was handed to the presenter; read at the
    /// slot's next reuse for the retention phase timing.
    pub(crate) presented_at: Option<Instant>,
    /// How many deliveries carrying this slot the presenter has not
    /// dropped yet. A non-zero count means the display side may still be
    /// about to present the slot, so it must not be rendered into again —
    /// the count reaches zero only when `FrameDelivery` drops, which is
    /// after the layer took the frame.
    presenter_held: Arc<AtomicUsize>,
}

/// One held delivery's claim on a target slot: dropping it lets the slot be
/// reused.
///
/// The worker moves one into the presenter's `FrameDelivery`, so the slot's
/// lifetime follows the delivery, not the hand-off call: a presenter that
/// coalesces frames on the main queue (macOS) keeps the slot held until it
/// actually presented or dropped the frame.
#[cfg_attr(
    not(any(target_vendor = "apple", target_os = "linux")),
    allow(dead_code)
)]
pub(crate) struct SlotHold {
    held: Arc<AtomicUsize>,
}

impl Drop for SlotHold {
    fn drop(&mut self) {
        self.held.fetch_sub(1, Ordering::AcqRel);
    }
}

impl TargetSlot {
    /// Claims the slot until the returned hold drops.
    #[cfg_attr(
        not(any(target_vendor = "apple", target_os = "linux")),
        allow(dead_code)
    )]
    pub(crate) fn hold(&self) -> SlotHold {
        self.presenter_held.fetch_add(1, Ordering::AcqRel);
        SlotHold {
            held: self.presenter_held.clone(),
        }
    }

    /// Whether the presenter still holds a delivery of this slot.
    fn presenter_holds(&self) -> bool {
        self.presenter_held.load(Ordering::Acquire) > 0
    }
}

/// The presenter and target-pool facts one stats snapshot reports: the
/// machine-readable answer to how frames reach the screen right now.
#[derive(Clone, Copy)]
pub(crate) struct PresenterFacts {
    pub(crate) present_mode: PresentMode,
    pub(crate) zero_copy: bool,
    pub(crate) readback_bytes: u64,
    pub(crate) target: PhysicalSize,
    pub(crate) target_bytes: u64,
    pub(crate) pool_slots: u32,
    pub(crate) pool_in_flight: u32,
}

/// The presentation path a pool was built for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PoolPlan {
    Readback,
    /// Apple's IOSurface path; never selected off Apple.
    #[cfg_attr(not(target_vendor = "apple"), allow(dead_code))]
    IoSurface,
    /// Linux's Vulkan-exported DMA-BUF path; never selected off Linux.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    DmaBuf,
    /// Windows' shared D3D12 texture path; never selected off Windows.
    #[cfg_attr(not(target_os = "windows"), allow(dead_code))]
    SharedTexture,
}

/// What the worker does with the current pool.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PoolDecision {
    /// Keep the current pool.
    Keep,
    /// Rebuild the pool on the same plan (the host's device was in flux).
    Rebuild(PoolPlan),
    /// Rebuild the pool on a portable plan (the zero-copy path is unusable).
    Fallback(PoolPlan),
}

/// The presenter fallback decision: keep the pool, rebuild the shared pool
/// once more after the host's device changed, or settle on CPU readback
/// (another adapter, no shared handles, or the retry budget spent).
///
/// `current` is only inspected to skip the decision when the generation is
/// not on the shared path; the handshake belongs to a shared pool.
pub(crate) fn decide(
    current: PoolPlan,
    handshake: Handshake,
    retries_left: u32,
    in_flight: bool,
) -> PoolDecision {
    if !matches!(current, PoolPlan::SharedTexture) {
        return PoolDecision::Keep;
    }
    if in_flight || matches!(handshake, Handshake::Pending | Handshake::Accepted) {
        return PoolDecision::Keep;
    }
    if matches!(handshake, Handshake::Retry) && retries_left > 0 {
        return PoolDecision::Rebuild(PoolPlan::SharedTexture);
    }
    PoolDecision::Fallback(PoolPlan::Readback)
}

/// The target pool of one device generation: `slots` targets built for one
/// plan, plus the facts they imply.
pub(crate) struct TargetPool {
    pub(crate) slots: Vec<TargetSlot>,
    size: PhysicalSize,
    target_bytes: u64,
    plan: PoolPlan,
    /// The slot confirmed as the one the layer currently shows, stored as
    /// `index + 1` (0: none). It advances only when a presenter confirms it
    /// actually took a newer frame, never when that frame is merely queued:
    /// a slot still on screen must stay out of the pool's reuse.
    committed: Arc<AtomicUsize>,
}

impl TargetPool {
    /// Builds a pool for `size`, preferring `allow_shared` on Windows,
    /// IOSurfaces on Apple and Vulkan-exported DMA-BUFs on Linux. On Linux
    /// the portable GTK presenter can consume CPU readback, so export
    /// failure or a host rejection falls back to that plan; on Apple and
    /// Windows a production native build has no fallback: a platform that
    /// cannot build its zero-copy target is an error, not a silent CPU
    /// readback.
    ///
    /// `slots` is the pool's depth; a value outside
    /// [`MIN_TARGET_SLOTS`]`..=`[`MAX_TARGET_SLOTS`] is an explicit error,
    /// never a clamped pool that would misreport its own depth in
    /// [`PresenterFacts::pool_slots`].
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn build(
        device: &wgpu::Device,
        size: PhysicalSize,
        capabilities: &TargetCapabilities,
        allow_shared: bool,
        slots: usize,
    ) -> Result<Self, RenderError> {
        Self::build_with_dmabuf(device, size, capabilities, allow_shared, slots, true, &[])
    }

    /// Builds a pool like [`Self::build`], with DMA-BUF export optionally
    /// disabled so the Linux worker can fall back to CPU readback when the
    /// host presenter rejects the exported frames. `display_modifiers` are
    /// the DRM format modifiers the Linux display advertises for the target
    /// format, in preference order.
    pub(crate) fn build_with_dmabuf(
        device: &wgpu::Device,
        size: PhysicalSize,
        capabilities: &TargetCapabilities,
        allow_shared: bool,
        slots: usize,
        allow_dmabuf: bool,
        display_modifiers: &[u64],
    ) -> Result<Self, RenderError> {
        if !(MIN_TARGET_SLOTS..=MAX_TARGET_SLOTS).contains(&slots) {
            return Err(RenderError::invalid(format!(
                "the frame-pool depth must be between {MIN_TARGET_SLOTS} and \
                 {MAX_TARGET_SLOTS} slots, not {slots}"
            )));
        }
        let (mut slots, plan) = Self::build_slots(
            device,
            size,
            capabilities,
            allow_shared,
            slots,
            allow_dmabuf,
            display_modifiers,
        )?;
        // The presentable backing stays single-sampled; a multisampled pass
        // resolves into it. The attachment matches the granted format and
        // sample count.
        if capabilities.sample_count > 1 {
            for slot in &mut slots {
                slot.msaa = Some(multisample_target(
                    device,
                    size,
                    capabilities.format,
                    capabilities.sample_count,
                ));
            }
        }
        Ok(Self {
            slots,
            size,
            target_bytes: target_bytes(size, capabilities.format),
            plan,
            committed: Arc::new(AtomicUsize::new(0)),
        })
    }

    /// The slot the presenter confirmed it actually put on screen, if any.
    /// This — not the slot whose delivery was merely handed over — is the
    /// one `free_slot` must keep out of reuse.
    pub(crate) fn committed_slot(&self) -> Option<usize> {
        match self.committed.load(Ordering::Acquire) {
            0 => None,
            slot => Some(slot - 1),
        }
    }

    /// A handle a presenter's present-confirm hook uses to commit its slot.
    /// It is independent of the pool borrow, so a frame in flight can carry
    /// it past the worker's turn; a pool rebuilt in the meantime has its own
    /// counter, so a stale confirmation can never mark a new pool's slot.
    #[cfg_attr(
        not(any(target_vendor = "apple", target_os = "linux")),
        allow(dead_code)
    )]
    pub(crate) fn commit_handle(&self) -> Arc<AtomicUsize> {
        self.committed.clone()
    }

    #[cfg_attr(
        not(any(target_vendor = "apple", target_os = "windows", target_os = "linux")),
        allow(unused_variables) // no zero-copy slot exists on this target
    )]
    fn build_slots(
        device: &wgpu::Device,
        size: PhysicalSize,
        capabilities: &TargetCapabilities,
        allow_shared: bool,
        slots: usize,
        allow_dmabuf: bool,
        #[cfg_attr(
            any(not(target_os = "linux"), feature = "readback-frames"),
            allow(unused_variables)
        )]
        display_modifiers: &[u64],
    ) -> Result<(Vec<TargetSlot>, PoolPlan), RenderError> {
        #[cfg(target_os = "windows")]
        if allow_shared
            && let Some(slots) = shared_texture::slots(device, size, capabilities, slots)
        {
            log::info!(
                "render target presentation: shared D3D12 texture ({:?})",
                capabilities.format
            );
            return Ok((slots, PoolPlan::SharedTexture));
        }
        #[cfg(not(target_os = "windows"))]
        let _ = allow_shared;
        #[cfg(any(not(target_os = "linux"), feature = "readback-frames"))]
        let _ = allow_dmabuf;
        #[cfg(target_vendor = "apple")]
        if matches!(
            capabilities.format,
            wgpu::TextureFormat::Bgra8Unorm | wgpu::TextureFormat::Rgba16Float
        ) && let Some(slots) = iosurface::slots(device, size, capabilities.format, slots)
        {
            log::info!(
                "render target presentation: IOSurface ({:?})",
                capabilities.format
            );
            return Ok((slots, PoolPlan::IoSurface));
        }
        // Linux prefers a Vulkan-exported DMA-BUF the GTK compositor can
        // import without a CPU copy. Without the Vulkan external-memory
        // extensions (or for a format without a DMA-BUF layout), the
        // portable GTK presenter falls back to CPU readback; tests and the
        // capture diagnostic opt into the same readback pool elsewhere.
        #[cfg(all(target_os = "linux", not(feature = "readback-frames")))]
        if allow_dmabuf
            && let Some(slots) =
                dmabuf::slots(device, size, capabilities.format, slots, display_modifiers)
        {
            log::info!(
                "render target presentation: Vulkan DMA-BUF (Linear, {:?})",
                capabilities.format
            );
            return Ok((slots, PoolPlan::DmaBuf));
        }
        #[cfg(any(target_os = "linux", feature = "readback-frames", test))]
        {
            log::info!(
                "render target presentation: asynchronous CPU readback ({:?})",
                capabilities.format
            );
            Ok((
                readback::slots(device, size, capabilities, slots),
                PoolPlan::Readback,
            ))
        }
        #[cfg(not(any(target_os = "linux", feature = "readback-frames", test)))]
        {
            let reason = if !matches!(
                capabilities.format,
                wgpu::TextureFormat::Bgra8Unorm | wgpu::TextureFormat::Rgba16Float
            ) && cfg!(target_vendor = "apple")
            {
                "the granted target format is neither BGRA8 nor RGBA16Float".to_owned()
            } else {
                format!(
                    "the device cannot build a {:?} zero-copy target",
                    capabilities.format
                )
            };
            Err(RenderError::new(
                codes::FEATURE_UNAVAILABLE,
                format!(
                    "{reason}; this presenter shows zero-copy frames only and does not read \
                     the frame back"
                ),
            ))
        }
    }

    /// The plan this pool was built for.
    #[cfg_attr(not(any(target_os = "windows", target_os = "linux")), allow(dead_code))]
    pub(crate) fn plan(&self) -> PoolPlan {
        self.plan
    }

    /// The size the pool was built for.
    pub(crate) fn size(&self) -> PhysicalSize {
        self.size
    }

    /// The facts a stats snapshot reports.
    pub(crate) fn facts(&self) -> PresenterFacts {
        let first = self.slots.first();
        PresenterFacts {
            present_mode: first.map_or(PresentMode::default(), |slot| slot.backing.present_mode()),
            zero_copy: first.is_some_and(|slot| slot.backing.zero_copy()),
            readback_bytes: first.map_or(0, |slot| slot.backing.readback_bytes(slot.size.height)),
            target: first.map_or(PhysicalSize::default(), |slot| slot.size),
            target_bytes: self.target_bytes,
            pool_slots: self.slots.len() as u32,
            pool_in_flight: self.in_flight(),
        }
    }

    /// How many slots are submitted and not yet collected.
    pub(crate) fn in_flight(&self) -> u32 {
        self.slots.iter().filter(|slot| slot.in_flight).count() as u32
    }

    /// Whether any slot is in flight.
    pub(crate) fn any_in_flight(&self) -> bool {
        self.slots.iter().any(|slot| slot.in_flight)
    }

    /// Whether slot `index` can carry a new frame right now: not in flight
    /// and not held by an unpresented delivery.
    pub(crate) fn slot_available(&self, index: usize, shown: Option<usize>) -> bool {
        self.slots.get(index).is_some_and(|slot| {
            !slot.in_flight
                && !slot.presenter_holds()
                && slot_available(&slot.backing, shown, index)
        })
    }

    /// The first slot that can carry a new frame: not in flight and not
    /// held by the presenter (a delivery the host has not dropped), nor the
    /// slot `shown` — the one a presenter last confirmed on screen. A newer
    /// slot's queued delivery does not release the confirmed one early.
    pub(crate) fn free_slot(&self, shown: Option<usize>) -> Option<usize> {
        (0..self.slots.len()).find(|&index| self.slot_available(index, shown))
    }

    /// The shared pool the slots belong to, on the Windows path.
    #[cfg(target_os = "windows")]
    pub(crate) fn shared_pool(&self) -> Option<Arc<SharedTexturePool>> {
        self.slots.iter().find_map(|slot| match &slot.backing {
            TargetBacking::SharedTexture { pool, .. } => Some(pool.clone()),
            _ => None,
        })
    }
}

/// A multisampled colour attachment of `size` for `format`.
///
/// Shared with the stage 2 host-target adapter: an imported host surface is
/// single-sampled, so a multisampled frame resolves into it from this
/// attachment exactly as the worker's own pool does.
pub(crate) fn multisample_target(
    device: &wgpu::Device,
    size: PhysicalSize,
    format: wgpu::TextureFormat,
    sample_count: u32,
) -> MsaaTarget {
    let texture = device.create_texture(&wgpu::TextureDescriptor {
        label: Some("nsh-render multisample target"),
        size: wgpu::Extent3d {
            width: size.width.max(1),
            height: size.height.max(1),
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count,
        dimension: wgpu::TextureDimension::D2,
        format,
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
        view_formats: &[],
    });
    let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
    MsaaTarget {
        _texture: texture,
        view,
        sample_count,
    }
}

/// The byte count of one render target: width × height × the format's
/// texel size (0 for a format without a fixed block size; none today).
pub(crate) fn target_bytes(size: PhysicalSize, format: wgpu::TextureFormat) -> u64 {
    let texel = u64::from(format.block_copy_size(None).unwrap_or(0));
    u64::from(size.width) * u64::from(size.height) * texel
}

/// Whether the presenter still holds the Apple surface in `index`, so the
/// worker may not render into it again: the slot on screen and a surface
/// Core Animation reports in use are both excluded.
#[cfg(target_vendor = "apple")]
fn surface_slot_free(shown: Option<usize>, index: usize, in_use: bool) -> bool {
    shown != Some(index) && !in_use
}

/// Whether one target slot can be picked for a new frame — a slot already in
/// flight is excluded by the caller. A readback slot is free again once its
/// completion was collected (the consumer has the CPU copy); an Apple surface
/// must have left the screen, and a Windows shared slot must have been
/// consumed by the host's fence.
fn slot_available(backing: &TargetBacking, shown: Option<usize>, index: usize) -> bool {
    #[cfg(not(any(target_vendor = "apple", target_os = "linux")))]
    let _ = shown;
    #[cfg(not(any(target_vendor = "apple", target_os = "windows", target_os = "linux")))]
    let _ = index;
    match backing {
        TargetBacking::Readback { .. } => true,
        #[cfg(target_vendor = "apple")]
        TargetBacking::IoSurface { surface } => {
            surface_slot_free(shown, index, surface.is_in_use())
        }
        #[cfg(target_os = "linux")]
        TargetBacking::DmaBuf { .. } => shown != Some(index),
        #[cfg(target_os = "windows")]
        TargetBacking::SharedTexture {
            pool, slot: shared, ..
        } => {
            debug_assert_eq!(index, *shared, "a pool slot sits at its own index");
            pool.slot_free(*shared)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_vendor = "apple")]
    #[test]
    fn an_apple_surface_is_held_by_the_slot_on_screen_or_the_display_side() {
        assert!(surface_slot_free(None, 0, false));
        assert!(!surface_slot_free(Some(0), 0, false));
        assert!(surface_slot_free(Some(1), 0, false));
        assert!(!surface_slot_free(None, 0, true));
        assert!(!surface_slot_free(Some(0), 0, true));
    }

    #[test]
    fn target_bytes_follow_the_target_format() {
        let size = PhysicalSize::new(4, 2);
        assert_eq!(
            target_bytes(size, wgpu::TextureFormat::Rgba8Unorm),
            4 * 2 * 4
        );
        assert_eq!(
            target_bytes(size, wgpu::TextureFormat::Bgra8Unorm),
            4 * 2 * 4
        );
        // HDR half-float texels are twice as wide as RGBA8.
        assert_eq!(
            target_bytes(size, wgpu::TextureFormat::Rgba16Float),
            4 * 2 * 8
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn dmabuf_slots_protect_the_shown_slot_across_wraparound() {
        use std::os::fd::AsFd;
        use std::os::unix::net::UnixStream;

        use nsh_render_core::FrameFormat;

        let slots: Vec<TargetBacking> = (0..4)
            .map(|index| {
                let (stream, _peer) = UnixStream::pair().expect("socket pair");
                let fd = stream.as_fd().try_clone_to_owned().expect("duplicate fd");
                TargetBacking::DmaBuf {
                    export: dmabuf::DmaBufExport {
                        format: FrameFormat::Rgba8,
                        modifier: dmabuf::DRM_FORMAT_MOD_LINEAR,
                        planes: vec![dmabuf::DmaBufExportPlane {
                            fd,
                            offset: index as u32,
                            stride: 16,
                        }],
                    },
                    released: false,
                }
            })
            .collect();
        let committed = AtomicUsize::new(0);
        let mut sequence = Vec::new();
        for index in [0_usize, 1, 2, 3, 0, 1] {
            committed.store(index + 1, Ordering::Release);
            let shown = match committed.load(Ordering::Acquire) {
                0 => None,
                slot => Some(slot - 1),
            };
            sequence.push((index, shown));
            assert_eq!(shown, Some(index));
            assert!(
                !slot_available(&slots[index], shown, index),
                "the committed slot is protected"
            );
            for (other, backing) in slots.iter().enumerate() {
                if other != index {
                    assert!(
                        slot_available(backing, shown, other),
                        "slot {other} is reusable while slot {index} is on screen"
                    );
                }
            }
        }
        assert_eq!(
            sequence,
            vec![
                (0, Some(0)),
                (1, Some(1)),
                (2, Some(2)),
                (3, Some(3)),
                (0, Some(0)),
                (1, Some(1)),
            ]
        );
    }

    #[test]
    fn the_presenter_decision_keeps_a_pool_that_is_not_shared() {
        for current in [PoolPlan::Readback, PoolPlan::IoSurface, PoolPlan::DmaBuf] {
            for handshake in [
                Handshake::Pending,
                Handshake::Accepted,
                Handshake::Retry,
                Handshake::Unsupported,
            ] {
                assert_eq!(
                    decide(current, handshake, 2, false),
                    PoolDecision::Keep,
                    "{current:?} with {handshake:?}"
                );
            }
        }
    }

    #[test]
    fn a_shared_pool_waits_while_open_or_in_flight() {
        for handshake in [Handshake::Pending, Handshake::Accepted] {
            assert_eq!(
                decide(PoolPlan::SharedTexture, handshake, 2, false),
                PoolDecision::Keep
            );
            assert_eq!(
                decide(PoolPlan::SharedTexture, handshake, 2, true),
                PoolDecision::Keep
            );
        }
        assert_eq!(
            decide(PoolPlan::SharedTexture, Handshake::Retry, 2, true),
            PoolDecision::Keep
        );
        assert_eq!(
            decide(PoolPlan::SharedTexture, Handshake::Unsupported, 2, true),
            PoolDecision::Keep
        );
    }

    #[test]
    fn a_refused_shared_pool_retries_then_falls_back_to_readback() {
        assert_eq!(
            decide(PoolPlan::SharedTexture, Handshake::Retry, 2, false),
            PoolDecision::Rebuild(PoolPlan::SharedTexture)
        );
        assert_eq!(
            decide(PoolPlan::SharedTexture, Handshake::Retry, 1, false),
            PoolDecision::Rebuild(PoolPlan::SharedTexture)
        );
        assert_eq!(
            decide(PoolPlan::SharedTexture, Handshake::Retry, 0, false),
            PoolDecision::Fallback(PoolPlan::Readback)
        );
        assert_eq!(
            decide(PoolPlan::SharedTexture, Handshake::Unsupported, 2, false),
            PoolDecision::Fallback(PoolPlan::Readback)
        );
    }
}

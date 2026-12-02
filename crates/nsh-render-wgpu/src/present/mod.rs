//! The final render target pool and the presenter decision.
//!
//! A [`TargetPool`] owns the GPU-side slots one device generation renders
//! into — CPU-readback staging targets, Apple IOSurfaces or Windows shared
//! textures — and is the single source of the presenter facts a stats
//! snapshot reports (`present_mode`, `zero_copy`, `readback_bytes`, the
//! target's extent and bytes, and the pool's occupancy). A generation's
//! pool and readback service are declared before its context, so the
//! adopted Windows textures die before the device they were adopted on.

#[cfg(target_os = "windows")]
use std::sync::Arc;
use std::time::Instant;

#[cfg(not(any(feature = "readback-frames", test)))]
use nsh_render_core::protocol::codes;
use nsh_render_core::{MAX_TARGET_SLOTS, MIN_TARGET_SLOTS, PhysicalSize, PresentMode, RenderError};

use crate::capabilities::TargetCapabilities;
#[cfg(target_os = "windows")]
use crate::present::shared_texture::SharedTexturePool;

pub(crate) use shared_texture::Handshake;
#[cfg_attr(not(any(feature = "readback-frames", test)), allow(dead_code))]
pub(crate) mod readback;

#[cfg(target_vendor = "apple")]
pub(crate) mod iosurface;
pub(crate) mod shared_texture;

/// One target's storage: the GPU texture rendered into, or the adapter
/// texture it is copied into on presentation.
pub(crate) enum TargetBacking {
    /// CPU pixels copied out of a staging buffer. Only a
    /// `readback-frames` build has this backing; a production native
    /// presenter shows zero-copy frames only.
    #[cfg_attr(not(any(feature = "readback-frames", test)), allow(dead_code))]
    Readback {
        buffer: wgpu::Buffer,
        padded_bytes_per_row: u32,
    },
    #[cfg(target_vendor = "apple")]
    IoSurface {
        surface: objc2_core_foundation::CFRetained<objc2_io_surface::IOSurfaceRef>,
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
            #[cfg(target_os = "windows")]
            Self::SharedTexture { .. } => PresentMode::SharedTexture,
        }
    }

    /// Whether frames on this backing reach the presenter without a CPU
    /// copy (an Apple IOSurface or a Windows shared D3D12 texture).
    pub(crate) fn zero_copy(&self) -> bool {
        match self {
            Self::Readback { .. } => false,
            #[cfg(target_vendor = "apple")]
            Self::IoSurface { .. } => true,
            #[cfg(target_os = "windows")]
            Self::SharedTexture { .. } => true,
        }
    }

    /// The bytes one presented frame copies from the GPU to the CPU: the
    /// whole padded target on the readback path, nothing on a shared one.
    pub(crate) fn readback_bytes(&self, height: u32) -> u64 {
        match self {
            Self::Readback {
                padded_bytes_per_row,
                ..
            } => u64::from(*padded_bytes_per_row) * u64::from(height),
            #[cfg(target_vendor = "apple")]
            Self::IoSurface { .. } => 0,
            #[cfg(target_os = "windows")]
            Self::SharedTexture { .. } => 0,
        }
    }
}

pub(crate) struct TargetSlot {
    pub(crate) texture: wgpu::Texture,
    pub(crate) view: wgpu::TextureView,
    pub(crate) size: PhysicalSize,
    pub(crate) in_flight: bool,
    pub(crate) backing: TargetBacking,
    /// When the occupying frame was submitted (the pacing log's base).
    pub(crate) submitted_at: Option<Instant>,
    /// When the occupying frame was handed to the presenter; read at the
    /// slot's next reuse for the retention phase timing.
    pub(crate) presented_at: Option<Instant>,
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
}

impl TargetPool {
    /// Builds a pool for `size`, preferring `allow_shared` on Windows and
    /// IOSurfaces on Apple. A production native build has no fallback: a
    /// platform that cannot build its zero-copy target is an error, not a
    /// silent CPU readback.
    ///
    /// `slots` is the pool's depth; a value outside
    /// [`MIN_TARGET_SLOTS`]`..=`[`MAX_TARGET_SLOTS`] is an explicit error,
    /// never a clamped pool that would misreport its own depth in
    /// [`PresenterFacts::pool_slots`].
    pub(crate) fn build(
        device: &wgpu::Device,
        size: PhysicalSize,
        capabilities: &TargetCapabilities,
        allow_shared: bool,
        slots: usize,
    ) -> Result<Self, RenderError> {
        if !(MIN_TARGET_SLOTS..=MAX_TARGET_SLOTS).contains(&slots) {
            return Err(RenderError::invalid(format!(
                "the frame-pool depth must be between {MIN_TARGET_SLOTS} and \
                 {MAX_TARGET_SLOTS} slots, not {slots}"
            )));
        }
        let (slots, plan) = Self::build_slots(device, size, capabilities, allow_shared, slots)?;
        Ok(Self {
            slots,
            size,
            target_bytes: target_bytes(size, capabilities.format),
            plan,
        })
    }

    #[cfg_attr(
        not(any(target_vendor = "apple", target_os = "windows")),
        allow(unused_variables) // no zero-copy slot exists on this target
    )]
    fn build_slots(
        device: &wgpu::Device,
        size: PhysicalSize,
        capabilities: &TargetCapabilities,
        allow_shared: bool,
        slots: usize,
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
        #[cfg(target_vendor = "apple")]
        if capabilities.format == wgpu::TextureFormat::Bgra8Unorm
            && let Some(slots) = iosurface::slots(device, size, capabilities.sample_count, slots)
        {
            log::info!("render target presentation: IOSurface (BGRA8Unorm)");
            return Ok((slots, PoolPlan::IoSurface));
        }
        // Tests and the capture diagnostic opt into the CPU-readback pool;
        // no application build does.
        #[cfg(any(feature = "readback-frames", test))]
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
        #[cfg(not(any(feature = "readback-frames", test)))]
        {
            let reason = if capabilities.format != wgpu::TextureFormat::Bgra8Unorm
                && cfg!(target_vendor = "apple")
            {
                "the granted target format is not BGRA8".to_owned()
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
    #[cfg_attr(not(target_os = "windows"), allow(dead_code))]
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

    /// Whether slot `index` can carry a new frame right now.
    pub(crate) fn slot_available(&self, index: usize, shown: Option<usize>) -> bool {
        self.slots
            .get(index)
            .is_some_and(|slot| !slot.in_flight && slot_available(&slot.backing, shown, index))
    }

    /// The first slot that can carry a new frame: not in flight and not
    /// held by the presenter (the slot `shown` on screen or a surface the
    /// display side still uses).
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
    #[cfg(not(target_vendor = "apple"))]
    let _ = shown;
    #[cfg(not(any(target_vendor = "apple", target_os = "windows")))]
    let _ = index;
    match backing {
        TargetBacking::Readback { .. } => true,
        #[cfg(target_vendor = "apple")]
        TargetBacking::IoSurface { surface } => {
            surface_slot_free(shown, index, surface.is_in_use())
        }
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
    fn the_presenter_decision_keeps_a_pool_that_is_not_shared() {
        for current in [PoolPlan::Readback, PoolPlan::IoSurface] {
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

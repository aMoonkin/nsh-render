//! One generation of host shared textures and fences.
//!
//! A generation owns every NT handle it exports — one per texture and one
//! per fence — and closes them exactly once in its `Drop`. Leases and the
//! pending submission keep the generation alive through an `Arc`, so a
//! rebuild never invalidates an in-flight target.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use nsh_platform_windows::windows::Win32::Foundation::HANDLE;
use nsh_platform_windows::windows::Win32::Graphics::Direct3D11::{
    ID3D11DeviceContext4, ID3D11Fence, ID3D11Texture2D,
};
use nsh_render_core::{FrameFormat, PhysicalSize};

use super::resources::{close_handle, close_handles, create_shared_fence, create_shared_texture};
use crate::presenter::shared::HostDevices;

/// One slot of a target generation.
struct Slot {
    /// Checked out by an acquired target or waiting for the host's paint.
    borrowed: AtomicBool,
    /// The `produced` value of the frame the host last consumed from this
    /// slot (`0`: never used). The slot is renderable again only once
    /// `consumed` reached it.
    last_submitted_value: AtomicU64,
}

/// One pool generation: the shared textures and fences built for one extent
/// and one device.
///
/// A lease or the pending submission keeps the generation it came from
/// alive. A rebuild swaps the pool's current generation but never mutates
/// the old one, so an in-flight target's bookkeeping stays exact.
pub(crate) struct WindowsGenerationPool {
    /// The pool generation these slots belong to.
    generation: u64,
    /// The physical extent every texture was allocated at.
    size: PhysicalSize,
    /// The granted texel format.
    format: FrameFormat,
    /// The window device (COM identity, as an address) the resources were
    /// created on; a target from another device cannot be copied here.
    device_identity: usize,
    /// The D3D11 shared textures the host presents.
    textures: Vec<ID3D11Texture2D>,
    /// The NT handles of those textures, owned by this generation.
    texture_handles: Vec<HANDLE>,
    /// Signalled by the source once a frame's writes are submitted.
    produced: ID3D11Fence,
    /// The NT handle of [`Self::produced`], owned by this generation.
    produced_handle: HANDLE,
    /// Signalled by the host once a frame leaves the texture.
    consumed: ID3D11Fence,
    /// The NT handle of [`Self::consumed`], owned by this generation.
    consumed_handle: HANDLE,
    /// One slot's bookkeeping per texture.
    slots: Vec<Slot>,
    /// The next value to signal on `produced`; monotonic per generation.
    next_fence_value: AtomicU64,
}

// SAFETY: a generation pool carries only process-wide NT handles (not bound
// to a thread), free-threaded D3D11 fences/textures, and atomics. Closing a
// handle from another thread is legal; it is closed once, in `Drop`, by
// whichever thread drops the last reference.
unsafe impl Send for WindowsGenerationPool {}
// SAFETY: as above. Shared access only reads the handles, queries the
// consumed fence's completed value and touches the slot atomics.
unsafe impl Sync for WindowsGenerationPool {}

impl WindowsGenerationPool {
    /// Builds `slot_count` shared textures and the two shared fences at
    /// `size`, or `None` if any allocation fails. Every handle exported
    /// before a failure is closed.
    pub(super) fn build(
        host: &HostDevices,
        generation: u64,
        size: PhysicalSize,
        format: FrameFormat,
        slot_count: usize,
    ) -> Option<Self> {
        let mut textures = Vec::with_capacity(slot_count);
        let mut texture_handles = Vec::with_capacity(slot_count);
        for _ in 0..slot_count {
            let Some((texture, handle)) = create_shared_texture(host, size, format) else {
                close_handles(&mut texture_handles);
                return None;
            };
            textures.push(texture);
            texture_handles.push(handle);
        }
        let Some((produced, produced_handle)) = create_shared_fence(host) else {
            close_handles(&mut texture_handles);
            return None;
        };
        let Some((consumed, consumed_handle)) = create_shared_fence(host) else {
            close_handles(&mut texture_handles);
            // SAFETY: exported above and no pool owns it.
            unsafe { close_handle(produced_handle) };
            return None;
        };
        Some(Self {
            generation,
            size,
            format,
            device_identity: host.identity as usize,
            textures,
            texture_handles,
            produced,
            produced_handle,
            consumed,
            consumed_handle,
            slots: (0..slot_count)
                .map(|_| Slot {
                    borrowed: AtomicBool::new(false),
                    last_submitted_value: AtomicU64::new(0),
                })
                .collect(),
            next_fence_value: AtomicU64::new(1),
        })
    }

    /// Checks out a free slot.
    ///
    /// The slot is claimed with a compare-and-swap *before* the consumed
    /// fence is consulted: while `borrowed` is true no pending submission
    /// for this slot is live, so the host (which only clears `borrowed` from
    /// a live submission) cannot race the check. A slot whose last frame the
    /// host has not finished reading returns unused.
    pub(super) fn claim_slot(&self) -> Option<usize> {
        for (index, slot) in self.slots.iter().enumerate() {
            if slot
                .borrowed
                .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                .is_err()
            {
                continue;
            }
            let last = slot.last_submitted_value.load(Ordering::Acquire);
            if last != 0 {
                // SAFETY: a completed-value query on the live shared fence;
                // it reads the GPU's progress without waiting.
                let consumed = unsafe { self.consumed.GetCompletedValue() };
                if consumed < last {
                    slot.borrowed.store(false, Ordering::Release);
                    continue;
                }
            }
            return Some(index);
        }
        None
    }

    /// Returns a slot to the pool: its lease is over.
    pub(super) fn release(&self, slot: usize) {
        if let Some(slot) = self.slots.get(slot) {
            slot.borrowed.store(false, Ordering::Release);
        }
    }

    /// Records that the host finished with `slot`'s frame at `value` and
    /// makes the slot reusable once the GPU passes the consumed signal.
    pub(crate) fn mark_consumed(&self, slot: usize, value: u64) {
        if let Some(slot) = self.slots.get(slot) {
            slot.last_submitted_value.store(value, Ordering::Release);
            slot.borrowed.store(false, Ordering::Release);
        }
    }

    /// The generation number handed out with acquired targets.
    pub(super) fn generation(&self) -> u64 {
        self.generation
    }

    /// The next value to signal on `produced`.
    pub(super) fn next_value(&self) -> u64 {
        self.next_fence_value.fetch_add(1, Ordering::Relaxed)
    }

    /// The window device the resources were created on.
    pub(crate) fn device_identity(&self) -> usize {
        self.device_identity
    }

    /// The granted texel format.
    pub(crate) fn format(&self) -> FrameFormat {
        self.format
    }

    /// The physical extent every texture was allocated at.
    pub(crate) fn size(&self) -> PhysicalSize {
        self.size
    }

    /// The texture a slot carries.
    pub(crate) fn texture(&self, slot: usize) -> Option<&ID3D11Texture2D> {
        self.textures.get(slot)
    }

    /// The NT handle of a slot's texture, borrowed by an acquired target.
    pub(super) fn texture_handle(&self, slot: usize) -> *mut std::ffi::c_void {
        self.texture_handles
            .get(slot)
            .map_or(std::ptr::null_mut(), |handle| handle.0)
    }

    /// The NT handle of the `produced` fence, borrowed by an acquired target.
    pub(super) fn produced_handle(&self) -> *mut std::ffi::c_void {
        self.produced_handle.0
    }

    /// The NT handle of the `consumed` fence, borrowed by an acquired target.
    pub(super) fn consumed_handle(&self) -> *mut std::ffi::c_void {
        self.consumed_handle.0
    }

    /// Enqueues a GPU wait for the frame's `produced` value on the window's
    /// immediate context: it never blocks the window thread.
    pub(crate) fn wait_produced(
        &self,
        ctx4: &ID3D11DeviceContext4,
        value: u64,
    ) -> nsh_platform_windows::windows::core::Result<()> {
        // SAFETY: a wait on the live shared fence through the live context.
        unsafe { ctx4.Wait(&self.produced, value) }
    }

    /// Enqueues the `consumed` signal after the frame's copy.
    pub(crate) fn signal_consumed(
        &self,
        ctx4: &ID3D11DeviceContext4,
        value: u64,
    ) -> nsh_platform_windows::windows::core::Result<()> {
        // SAFETY: a signal on the live shared fence through the live context.
        unsafe { ctx4.Signal(&self.consumed, value) }
    }

    /// Whether the GPU has passed the consumed signal at `value`. The live
    /// `claim_slot` path queries the fence directly; this probe exists for
    /// the slot-lifecycle tests.
    #[cfg(test)]
    pub(crate) fn consumed_reached(&self, value: u64) -> bool {
        // SAFETY: a completed-value query on the live shared fence.
        unsafe { self.consumed.GetCompletedValue() >= value }
    }

    /// Returns a slot the host could not present (a stale or unavailable
    /// device) without recording it as consumed.
    pub(crate) fn release_slot(&self, slot: usize) {
        self.release(slot);
    }
}

impl Drop for WindowsGenerationPool {
    fn drop(&mut self) {
        close_handles(&mut self.texture_handles);
        // SAFETY: this generation owns both fence handles; nothing else
        // closes them.
        unsafe {
            close_handle(self.produced_handle);
            close_handle(self.consumed_handle);
        }
    }
}

//! One generation of host-owned CPU pixel slots.
//!
//! A CPU source renders straight into memory the host owns: the host
//! pre-allocates one tightly packed `Rgba8` buffer per slot and hands the
//! source a mutable borrow for one frame. That borrow is the slot's buffer
//! itself, claimed out of the slot under a compare-and-swap, so a frame
//! costs no allocation and no mapping — unlike a D3D11 shared texture, no
//! `unsafe` is needed to expose it.
//!
//! # Slot lifecycle
//!
//! A slot is *borrowed* from [`CpuGenerationPool::claim_slot`] until the
//! host consumes the frame it carries (or the frame is superseded before a
//! paint). Claiming takes the buffer out of the slot while the slot stays
//! borrowed; submitting puts it back and keeps the slot borrowed until the
//! next paint uploads it; releasing an unused target puts it back and frees
//! the slot at once. The upload itself is a synchronous `UpdateSubresource`
//! into the window's snapshot, after which the slot is freed — the source
//! can render its next frame immediately.
//!
//! A resize or a replaced device builds a fresh generation and swaps it in;
//! the old generation stays alive through the leases and the pending
//! submission, so a target acquired before the rebuild is released safely.

use std::sync::{
    Mutex,
    atomic::{AtomicBool, Ordering},
};

use nsh_render_core::{FrameFormat, PhysicalSize};

use crate::presenter::shared::HostDevices;

/// One slot of a CPU generation.
struct Slot {
    /// Checked out by an acquired target or waiting for the host's paint.
    borrowed: AtomicBool,
    /// The slot's pre-allocated pixels; absent only while a lease holds
    /// them.
    pixels: Mutex<Option<Vec<u8>>>,
}

/// One CPU pool generation: the pixel buffers built for one extent and one
/// device.
///
/// A lease or the pending submission keeps the generation it came from
/// alive. A rebuild swaps the pool's current generation but never mutates
/// the old one, so an in-flight target's buffer stays its own.
pub(crate) struct CpuGenerationPool {
    /// The pool generation these slots belong to.
    generation: u64,
    /// The physical extent every buffer was allocated at.
    size: PhysicalSize,
    /// The stride between row starts in bytes: `width * 4`, tightly packed.
    padded_bytes_per_row: u32,
    /// The bytes one slot's buffer holds.
    bytes_per_slot: usize,
    /// The window device the pixels are uploaded on; a buffer from another
    /// device is still safe to copy, but the snapshot belongs to the
    /// current device.
    device_identity: usize,
    /// One slot's storage per configured slot.
    slots: Vec<Slot>,
}

impl CpuGenerationPool {
    /// Builds `slot_count` buffers at `size`, or `None` if the extent
    /// overflows the address space. Every buffer starts zeroed.
    pub(super) fn build(
        host: &HostDevices,
        generation: u64,
        size: PhysicalSize,
        slot_count: usize,
    ) -> Option<Self> {
        let padded_bytes_per_row = size.width.checked_mul(4)?;
        let bytes_per_slot = (padded_bytes_per_row as usize).checked_mul(size.height as usize)?;
        let slots = (0..slot_count)
            .map(|_| Slot {
                borrowed: AtomicBool::new(false),
                pixels: Mutex::new(Some(vec![0; bytes_per_slot])),
            })
            .collect();
        Some(Self {
            generation,
            size,
            padded_bytes_per_row,
            bytes_per_slot,
            device_identity: host.identity as usize,
            slots,
        })
    }

    /// Checks out a free slot and the buffer it owns.
    ///
    /// The slot is claimed with a compare-and-swap first, so two acquirers
    /// can never both observe it free; the buffer is then taken out of the
    /// slot, and re-allocated only if it is unexpectedly absent.
    pub(super) fn claim_slot(&self) -> Option<(usize, Vec<u8>)> {
        for (index, slot) in self.slots.iter().enumerate() {
            if slot
                .borrowed
                .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                .is_err()
            {
                continue;
            }
            let buffer = slot
                .pixels
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .take()
                .unwrap_or_else(|| vec![0; self.bytes_per_slot]);
            return Some((index, buffer));
        }
        None
    }

    /// Puts a submitted frame's pixels back into its slot, keeping the slot
    /// borrowed until the host uploads it.
    pub(super) fn store_and_keep_borrowed(&self, slot: usize, pixels: Vec<u8>) {
        if let Some(slot) = self.slots.get(slot) {
            *slot
                .pixels
                .lock()
                .unwrap_or_else(|error| error.into_inner()) = Some(pixels);
        }
    }

    /// Puts an abandoned frame's pixels back and frees the slot at once.
    ///
    /// Used when a lease is dropped unused, a submission is rejected, or
    /// the host is torn down before the frame is presented.
    pub(super) fn restore_and_release(&self, slot: usize, pixels: Vec<u8>) {
        if let Some(slot) = self.slots.get(slot) {
            *slot
                .pixels
                .lock()
                .unwrap_or_else(|error| error.into_inner()) = Some(pixels);
            slot.borrowed.store(false, Ordering::Release);
        }
    }

    /// Borrows a slot's pixels for one synchronous upload, then frees the
    /// slot so the source can render into it again.
    ///
    /// Returns `false` when the slot no longer holds a buffer, which only a
    /// bookkeeping error could cause; the slot is freed either way.
    pub(crate) fn with_slot_pixels(&self, slot: usize, upload: impl FnOnce(&[u8], u32)) -> bool {
        let Some(slot) = self.slots.get(slot) else {
            return false;
        };
        let uploaded = {
            let pixels = slot
                .pixels
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            match pixels.as_deref() {
                Some(pixels) => {
                    upload(pixels, self.padded_bytes_per_row);
                    true
                }
                None => false,
            }
        };
        slot.borrowed.store(false, Ordering::Release);
        uploaded
    }

    /// Frees a slot whose frame the host could not present, leaving its
    /// pixels where the submission put them.
    pub(crate) fn release_slot(&self, slot: usize) {
        if let Some(slot) = self.slots.get(slot) {
            slot.borrowed.store(false, Ordering::Release);
        }
    }

    /// The generation number handed out with acquired targets.
    pub(super) fn generation(&self) -> u64 {
        self.generation
    }

    /// The physical extent every buffer was allocated at.
    pub(crate) fn size(&self) -> PhysicalSize {
        self.size
    }

    /// The granted texel format: CPU direct writes are always `Rgba8`, the
    /// layout the host's D3D11 snapshot uses on Windows.
    pub(crate) fn format(&self) -> FrameFormat {
        FrameFormat::Rgba8
    }

    /// The window device the pixels are uploaded on.
    pub(crate) fn device_identity(&self) -> usize {
        self.device_identity
    }

    /// The stride between row starts, in bytes.
    pub(super) fn padded_bytes_per_row(&self) -> u32 {
        self.padded_bytes_per_row
    }
}

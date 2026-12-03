//! GPU timestamp queries for one device generation.
//!
//! When the adapter grants `TIMESTAMP_QUERY` and
//! `TIMESTAMP_QUERY_INSIDE_ENCODERS`, every rendered frame brackets its work
//! with two timestamps and may add named pass scopes through
//! [`WgpuTarget::timestamp_writes`](crate::WgpuTarget::timestamp_writes). The
//! query set is resolved into a staging buffer in the same submission and
//! mapped after it, exactly like the texel readback service; the mapped
//! ticks become milliseconds through [`wgpu::Queue::get_timestamp_period`].
//!
//! The profiler is opportunistic. An adapter without the features creates no
//! query resources at all, and every call is a no-op: profiling never fails
//! device creation and never forces a frame to be dropped. One ring entry
//! per target-pool slot matches the pool's own reuse rule, so a slot in
//! flight never overwrites results that have not been collected.

use std::sync::{
    Arc,
    atomic::{AtomicU8, Ordering},
};

use crossbeam_channel::Sender;

use crate::WorkerMessage;

/// A map has been registered and its callback has not run yet.
const MAP_PENDING: u8 = 0;
/// The map completed successfully; the bytes may be read.
const MAP_READY: u8 = 1;
/// The map failed (a lost device); the slot is released without a read and
/// without an `unmap`.
const MAP_FAILED: u8 = 2;

/// The most named pass scopes one frame records.
pub(crate) const MAX_NAMED_PASSES: usize = 8;
/// Two frame timestamps plus a start/end pair per named scope.
const QUERY_COUNT: u32 = 2 + (MAX_NAMED_PASSES as u32) * 2;
/// One timestamp is a `u64`.
const QUERY_BYTES: u64 = QUERY_COUNT as u64 * 8;
/// The longest pass label kept for the diagnostics line.
const LABEL_CAPACITY: usize = 32;
/// The timestamp features the profiler needs to record a frame.
const REQUIRED_FEATURES: wgpu::Features =
    wgpu::Features::TIMESTAMP_QUERY.union(wgpu::Features::TIMESTAMP_QUERY_INSIDE_ENCODERS);

/// Whether a timestamp period can turn ticks into a duration at all.
fn valid_period(period_ns: f32) -> bool {
    period_ns.is_finite() && period_ns > 0.0
}

#[derive(Clone, Copy)]
struct Label {
    bytes: [u8; LABEL_CAPACITY],
    len: u8,
}

impl Label {
    const EMPTY: Self = Self {
        bytes: [0; LABEL_CAPACITY],
        len: 0,
    };

    fn new(name: &str) -> Self {
        // `LABEL_CAPACITY` counts bytes, so a truncated name must end on a
        // character boundary; otherwise `as_str` would reject it and the
        // diagnostics line would lose the label entirely.
        let mut end = name.len().min(LABEL_CAPACITY);
        while end > 0 && !name.is_char_boundary(end) {
            end -= 1;
        }
        let mut bytes = [0; LABEL_CAPACITY];
        bytes[..end].copy_from_slice(&name.as_bytes()[..end]);
        Self {
            bytes,
            len: end as u8,
        }
    }

    fn as_str(&self) -> &str {
        std::str::from_utf8(&self.bytes[..self.len as usize]).unwrap_or("")
    }
}

/// One named pass scope's measured duration, from the last collected frame.
#[derive(Clone, Copy)]
pub(crate) struct NamedTiming {
    label: Label,
    pub(crate) ms: f64,
}

impl NamedTiming {
    const EMPTY: Self = Self {
        label: Label::EMPTY,
        ms: 0.0,
    };

    /// The scope's name.
    pub(crate) fn label(&self) -> &str {
        self.label.as_str()
    }
}

/// One target-slot's timestamp ring: the query set, the resolve and map
/// targets, and the frame state that keeps them from overlapping.
struct ProfileSlot {
    query_set: wgpu::QuerySet,
    resolve: wgpu::Buffer,
    staging: wgpu::Buffer,
    ready: Option<Arc<AtomicU8>>,
    /// The frame's timestamps were recorded and its map registered.
    in_flight: bool,
    /// The submission order of this slot's newest frame: the poll collects
    /// completed slots oldest-first, so `last_named` ends on the newest.
    submit_seq: u64,
    /// `begin_frame` opened this slot for the frame being recorded.
    active: bool,
    /// `end_frame` recorded a result the submission will map.
    awaiting_submit: bool,
    used: u32,
    named_count: usize,
    labels: [Label; MAX_NAMED_PASSES],
}

impl ProfileSlot {
    fn new(device: &wgpu::Device) -> Self {
        let query_set = device.create_query_set(&wgpu::QuerySetDescriptor {
            label: Some("nsh-render frame timestamps"),
            ty: wgpu::QueryType::Timestamp,
            count: QUERY_COUNT,
        });
        let resolve = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("nsh-render timestamp resolve"),
            size: QUERY_BYTES,
            usage: wgpu::BufferUsages::QUERY_RESOLVE | wgpu::BufferUsages::COPY_SRC,
            mapped_at_creation: false,
        });
        let staging = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("nsh-render timestamp staging"),
            size: QUERY_BYTES,
            usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        Self {
            query_set,
            resolve,
            staging,
            ready: None,
            in_flight: false,
            submit_seq: 0,
            active: false,
            awaiting_submit: false,
            used: 0,
            named_count: 0,
            labels: [Label::EMPTY; MAX_NAMED_PASSES],
        }
    }
}

/// One device generation's GPU timestamps.
pub(crate) struct GpuProfiler {
    enabled: bool,
    period_ns: f32,
    slots: Vec<ProfileSlot>,
    /// Reused per-poll result scratch, so a steady-state turn allocates
    /// nothing.
    samples: Vec<f64>,
    last_named: [NamedTiming; MAX_NAMED_PASSES],
    last_named_len: usize,
    /// Monotonic submission counter, handed to a slot on every `submit`.
    next_seq: u64,
}

impl GpuProfiler {
    /// Builds a profiler for `slots` target-pool slots. An adapter without
    /// timestamp support gets an inert profiler and no query resources.
    ///
    /// A unit-test build starts inert: the worker suite simulates dozens of
    /// devices in one process, and allocating a Metal counter-sample buffer
    /// for every one of them distorts the suite's timing without testing
    /// the profiler. The profiler's own test opts back in explicitly.
    pub(crate) fn new(device: &wgpu::Device, queue: &wgpu::Queue, slots: usize) -> Self {
        Self::build(device, queue, slots, !cfg!(test))
    }

    /// A profiler that really allocates, even in a unit-test build.
    #[cfg(test)]
    fn new_for_tests(device: &wgpu::Device, queue: &wgpu::Queue, slots: usize) -> Self {
        Self::build(device, queue, slots, true)
    }

    fn build(device: &wgpu::Device, queue: &wgpu::Queue, slots: usize, allow: bool) -> Self {
        // A zero, negative or non-finite period would make every duration
        // zero or NaN; an adapter that reports one cannot be profiled.
        let period_ns = queue.get_timestamp_period();
        let enabled =
            allow && device.features().contains(REQUIRED_FEATURES) && valid_period(period_ns);
        let slot_count = if enabled { slots } else { 0 };
        let slots = if enabled {
            (0..slots).map(|_| ProfileSlot::new(device)).collect()
        } else {
            Vec::new()
        };
        Self {
            enabled,
            period_ns: if enabled { period_ns } else { 0.0 },
            slots,
            samples: Vec::with_capacity(slot_count),
            last_named: [NamedTiming::EMPTY; MAX_NAMED_PASSES],
            last_named_len: 0,
            next_seq: 0,
        }
    }

    /// Whether this adapter records GPU timestamps.
    pub(crate) fn enabled(&self) -> bool {
        self.enabled
    }

    /// The ring entry for a target-pool slot.
    fn ring(&mut self, slot: usize) -> Option<&mut ProfileSlot> {
        let last = self.slots.len().checked_sub(1)?;
        self.slots.get_mut(slot.min(last))
    }

    /// Opens `slot` for one frame. Returns whether the frame is profiled; a
    /// slot whose previous results are still mapped is skipped rather than
    /// overwritten.
    pub(crate) fn begin_frame(&mut self, encoder: &mut wgpu::CommandEncoder, slot: usize) -> bool {
        if !self.enabled {
            return false;
        }
        let Some(profile) = self.ring(slot) else {
            return false;
        };
        if profile.in_flight || profile.awaiting_submit {
            return false;
        }
        profile.active = true;
        profile.named_count = 0;
        encoder.write_timestamp(&profile.query_set, 0);
        true
    }

    /// Brackets `f` — normally a render pass recording — with one named
    /// timestamp pair. A no-op when profiling is off or the frame's named
    /// scopes are exhausted; `f` always runs.
    pub(crate) fn named_scope<R>(
        &mut self,
        encoder: &mut wgpu::CommandEncoder,
        slot: usize,
        name: &str,
        f: impl FnOnce(&mut wgpu::CommandEncoder) -> R,
    ) -> R {
        if !self.enabled {
            return f(encoder);
        }
        let Some(profile) = self.ring(slot) else {
            return f(encoder);
        };
        if !profile.active || profile.named_count >= MAX_NAMED_PASSES {
            return f(encoder);
        }
        let index = 2 + (profile.named_count as u32) * 2;
        profile.labels[profile.named_count] = Label::new(name);
        encoder.write_timestamp(&profile.query_set, index);
        let output = f(encoder);
        encoder.write_timestamp(&profile.query_set, index + 1);
        profile.named_count += 1;
        output
    }

    /// Records the frame's end timestamp and its resolve/copy into the
    /// staging buffer. The buffer is mapped by [`Self::submit`], once the
    /// encoder that uses it is on the queue.
    pub(crate) fn end_frame(&mut self, encoder: &mut wgpu::CommandEncoder, slot: usize) {
        if !self.enabled {
            return;
        }
        let Some(profile) = self.ring(slot) else {
            return;
        };
        if !profile.active {
            return;
        }
        encoder.write_timestamp(&profile.query_set, 1);
        let used = 2 + (profile.named_count as u32) * 2;
        encoder.resolve_query_set(&profile.query_set, 0..used, &profile.resolve, 0);
        encoder.copy_buffer_to_buffer(
            &profile.resolve,
            0,
            &profile.staging,
            0,
            u64::from(used) * 8,
        );
        profile.used = used;
        profile.active = false;
        profile.awaiting_submit = true;
    }

    /// Maps the completed frame's staging buffer. Called right after the
    /// frame's submission, because wgpu refuses to submit an encoder that
    /// uses a buffer with a pending map.
    pub(crate) fn submit(&mut self, wake: &Sender<WorkerMessage>) {
        if !self.enabled {
            return;
        }
        for profile in &mut self.slots {
            if !profile.awaiting_submit {
                continue;
            }
            profile.awaiting_submit = false;
            let ready = Arc::new(AtomicU8::new(MAP_PENDING));
            let callback = ready.clone();
            let wake = wake.clone();
            // A device lost between recording and submission destroys the
            // staging buffer; registering its map would then panic. Skip
            // the sample instead of taking the worker down: the generation
            // and these buffers are dropped by the restart anyway.
            let registered = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                profile
                    .staging
                    .slice(0..u64::from(profile.used) * 8)
                    .map_async(wgpu::MapMode::Read, move |result| {
                        callback.store(
                            if result.is_ok() {
                                MAP_READY
                            } else {
                                MAP_FAILED
                            },
                            Ordering::Release,
                        );
                        let _ = wake.try_send(WorkerMessage::Wake);
                    });
            }));
            if registered.is_err() {
                log::warn!(
                    "dropping a GPU timestamp map recorded on a device lost before its map was registered"
                );
                profile.ready = None;
                profile.in_flight = false;
                continue;
            }
            profile.submit_seq = self.next_seq;
            self.next_seq = self.next_seq.wrapping_add(1);
            profile.ready = Some(ready);
            profile.in_flight = true;
        }
    }

    /// Collects every completed frame's duration in milliseconds, in
    /// submission order. The returned slice is reused between calls.
    pub(crate) fn poll(&mut self, device: &wgpu::Device, lost: impl Fn() -> bool) -> &[f64] {
        self.samples.clear();
        if !self.enabled {
            return &self.samples;
        }
        let _ = device.poll(wgpu::PollType::Poll);
        // The poll may report the loss: check after it, not only before.
        if lost() {
            // The timestamp buffers belong to a device that is going away;
            // reading them would panic. The generation drops with it.
            for profile in &mut self.slots {
                profile.ready = None;
                profile.in_flight = false;
                profile.awaiting_submit = false;
            }
            return &self.samples;
        }
        // Oldest submission first, so the newest completed frame is the one
        // `last_named` describes even when a ring wraparound has several
        // slots ready at once.
        let mut ready: Vec<usize> = (0..self.slots.len())
            .filter(|&index| {
                let profile = &self.slots[index];
                profile.in_flight
                    && profile
                        .ready
                        .as_ref()
                        .is_some_and(|ready| ready.load(Ordering::Acquire) != MAP_PENDING)
            })
            .collect();
        ready.sort_by_key(|&index| self.slots[index].submit_seq);
        let period_ns = self.period_ns;
        let mut last_named = [NamedTiming::EMPTY; MAX_NAMED_PASSES];
        let mut last_named_len = 0;
        let mut collected_any = false;
        for index in ready {
            let profile = &mut self.slots[index];
            // The callback says whether the map succeeded. A failed map is
            // released without a read and without `unmap` (unmapping a
            // buffer whose map failed is invalid); it is never retried.
            let status = profile
                .ready
                .as_ref()
                .map_or(MAP_FAILED, |ready| ready.load(Ordering::Acquire));
            if status == MAP_FAILED {
                log::debug!("dropping a GPU timestamp sample whose map failed");
                profile.ready = None;
                profile.in_flight = false;
                continue;
            }
            let used = profile.used as usize;
            let used_bytes = profile.used as u64 * 8;
            // The device can die after the map completed but before the
            // worker reads it, destroying the staging buffer; reading it
            // then panics inside wgpu. Drop the sample rather than the
            // worker — it belongs to a generation that is going away.
            let staging = &profile.staging;
            let read = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let mut ticks = [0_u64; QUERY_COUNT as usize];
                {
                    let mapped = staging.slice(0..used_bytes).get_mapped_range();
                    for (index, chunk) in mapped.as_chunks::<8>().0.iter().take(used).enumerate() {
                        ticks[index] = u64::from_le_bytes(*chunk);
                    }
                }
                staging.unmap();
                ticks
            }));
            profile.ready = None;
            profile.in_flight = false;
            let Ok(ticks) = read else {
                log::warn!(
                    "dropping a GPU timestamp sample whose device was lost before it was read"
                );
                continue;
            };
            collected_any = true;
            let to_ms = |start: u64, end: u64| {
                end.saturating_sub(start) as f64 * f64::from(period_ns) / 1_000_000.0
            };
            self.samples.push(to_ms(ticks[0], ticks[1]));
            for (index, timing) in last_named.iter_mut().enumerate().take(profile.named_count) {
                let start = 2 + index * 2;
                *timing = NamedTiming {
                    label: profile.labels[index],
                    ms: to_ms(ticks[start], ticks[start + 1]),
                };
            }
            last_named_len = profile.named_count;
        }
        // Keep the last collected frame's named scopes across polls that
        // collected nothing; a collected frame without scopes clears them.
        if collected_any {
            self.last_named = last_named;
            self.last_named_len = last_named_len;
        }
        &self.samples
    }

    /// The named pass scopes of the most recently collected frame.
    pub(crate) fn last_named(&self) -> &[NamedTiming] {
        &self.last_named[..self.last_named_len]
    }
}

#[cfg(test)]
mod tests {
    use std::{sync::Arc, time::Instant};

    use super::*;
    use crate::{EventSink, WgpuDeviceDomain, WgpuOptions};

    /// Waits for `condition`, panicking after a bounded time.
    fn wait_for(what: &str, mut condition: impl FnMut() -> bool) {
        let deadline = Instant::now() + std::time::Duration::from_secs(3);
        while Instant::now() < deadline {
            if condition() {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        assert!(condition(), "timed out waiting for {what}");
    }

    #[test]
    fn an_adapter_without_timestamps_gets_a_no_op_profiler() {
        let domain = WgpuDeviceDomain::new(WgpuOptions {
            allow_software_adapter: true,
            ..WgpuOptions::default()
        });
        let events: EventSink = Arc::new(|_| {});
        let Ok(cx) = domain.acquire(0, events) else {
            return;
        };
        let supported = cx.device.features().contains(REQUIRED_FEATURES)
            && valid_period(cx.queue.get_timestamp_period());
        let profiler = GpuProfiler::new_for_tests(&cx.device, &cx.queue, 2);
        assert_eq!(profiler.enabled(), supported);
        assert_eq!(
            profiler.slots.len(),
            if profiler.enabled() { 2 } else { 0 },
            "an enabled profiler owns one ring per slot; an inert one owns none"
        );
        // The worker's default constructor stays inert in a unit-test build.
        assert!(!GpuProfiler::new(&cx.device, &cx.queue, 2).enabled());
        // The disabled path is exercised on every host, timestamp-capable
        // or not: no ring, no query resources, and every call is a no-op.
        let inert = GpuProfiler::build(&cx.device, &cx.queue, 2, false);
        assert!(!inert.enabled());
        assert!(inert.slots.is_empty());
    }

    #[test]
    fn a_failed_timestamp_map_releases_its_slot_without_a_read() {
        let domain = WgpuDeviceDomain::new(WgpuOptions {
            allow_software_adapter: true,
            ..WgpuOptions::default()
        });
        let events: EventSink = Arc::new(|_| {});
        let Ok(cx) = domain.acquire(0, events) else {
            return;
        };
        let mut profiler = GpuProfiler::new_for_tests(&cx.device, &cx.queue, 1);
        if !profiler.enabled() {
            eprintln!("skipped: this adapter does not grant GPU timestamps");
            return;
        }
        // Simulate a map callback that reported failure: the slot must be
        // released (never retried) and contribute no sample.
        profiler.slots[0].ready = Some(Arc::new(AtomicU8::new(MAP_FAILED)));
        profiler.slots[0].in_flight = true;
        assert!(profiler.poll(&cx.device, || false).is_empty());
        assert!(!profiler.slots[0].in_flight);
        assert!(profiler.slots[0].ready.is_none());
    }

    #[test]
    fn a_label_is_truncated_on_a_character_boundary() {
        // 31 ASCII bytes fit; the 32nd is the first byte of a 2-byte
        // character, so the label ends before it rather than splitting it.
        let name = format!("{}é", "x".repeat(31));
        let label = Label::new(&name);
        assert_eq!(label.as_str(), "x".repeat(31));
        // A label that needs no truncation is kept whole.
        assert_eq!(Label::new("pass").as_str(), "pass");
    }

    #[test]
    fn a_profiled_frame_reports_a_duration_and_its_named_scope() {
        let domain = WgpuDeviceDomain::new(WgpuOptions {
            allow_software_adapter: true,
            ..WgpuOptions::default()
        });
        let events: EventSink = Arc::new(|_| {});
        let Ok(cx) = domain.acquire(0, events) else {
            return;
        };
        let mut profiler = GpuProfiler::new_for_tests(&cx.device, &cx.queue, 1);
        if !profiler.enabled() {
            eprintln!("skipped: this adapter does not grant GPU timestamps");
            return;
        }
        let (wake, _wake_rx) = crossbeam_channel::unbounded();
        let mut encoder = cx
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("profiler test"),
            });
        assert!(profiler.begin_frame(&mut encoder, 0));
        profiler.named_scope(&mut encoder, 0, "test pass", |_| ());
        profiler.end_frame(&mut encoder, 0);
        cx.queue.submit([encoder.finish()]);
        profiler.submit(&wake);
        wait_for("a timestamp result", || {
            !profiler.poll(&cx.device, || false).is_empty()
        });
        assert!(
            profiler.poll(&cx.device, || false).is_empty(),
            "collected once"
        );
        let named = profiler.last_named();
        assert_eq!(named.len(), 1);
        assert_eq!(named[0].label(), "test pass");
    }
}

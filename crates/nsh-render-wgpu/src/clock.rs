//! The device domain's logical frame clock: display-link callbacks are
//! de-duplicated per vsync and fanned out to every visible worker, and the
//! aggregate frame-rate cap is derived from the visible viewports.

use std::{
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::Instant,
};

use crossbeam_channel::{Sender, TrySendError};

use crate::WorkerMessage;
use crate::control::ViewportControl;
use crate::device::{WgpuDeviceDomain, lock};

/// Called after the highest frame-rate cap among visible viewports changes.
pub(crate) type FrameRateListener = Arc<dyn Fn() + Send + Sync>;

/// A worker subscribed to the domain's clock. The visibility and the
/// frame-rate cap are read from the subscriber's shared control state, not
/// copied here.
pub(crate) struct ClockSubscriber {
    pub(crate) token: u64,
    pub(crate) sender: Sender<WorkerMessage>,
    pub(crate) control: Arc<ViewportControl>,
}

/// The clock state shared by every worker of the domain.
#[derive(Default)]
pub(crate) struct DomainClock {
    pub(crate) subscribers: Vec<ClockSubscriber>,
    /// The last fanned-out tick's timestamp: a callback at or before it
    /// belongs to an already-seen vsync (several display links fire per
    /// display refresh, all with the same timestamp) and is dropped.
    pub(crate) last_tick: Option<f64>,
    /// The aggregate last pushed to the rate listeners.
    rate: Option<u32>,
    pub(crate) next_token: u64,
    /// Ticks the clock could not queue because a worker's channel was
    /// full. The frame is already owed by the queued work, so this is a
    /// diagnostic, not a loss of the last tick.
    pub(crate) dropped_ticks: u64,
}

impl DomainClock {
    /// The highest frame-rate cap among the visible viewports (`None`: at
    /// least one is uncapped, so the display link runs at the screen's
    /// rate). No visible viewport: no link runs, the value is moot.
    fn max_frame_rate(&self, fallback: Option<u32>) -> Option<u32> {
        let mut max = None;
        for subscriber in self.subscribers.iter().filter(|s| s.control.visible()) {
            let rate = subscriber.control.frame_rate().or(fallback)?;
            max = Some(max.map_or(rate, |m: u32| m.max(rate)));
        }
        max
    }

    /// Recomputes the aggregate cap; whether it changed.
    fn rate_changed(&mut self, fallback: Option<u32>) -> bool {
        let rate = self.max_frame_rate(fallback);
        std::mem::replace(&mut self.rate, rate) != rate
    }
}

impl WgpuDeviceDomain {
    /// One display callback from the platform's clock, in seconds on the
    /// platform's monotonic clock (on macOS, the `CADisplayLink`
    /// timestamp), with this vsync's period in seconds.
    ///
    /// The domain is the single logical clock: a callback at or before the
    /// last fanned-out timestamp belongs to an already-seen vsync (several
    /// display links fire per display refresh) and is dropped; every other
    /// is fanned out as one `Tick` — same timestamp, same interval — to
    /// every visible worker subscribed to the domain. An invisible
    /// viewport receives no ticks, so a hidden one costs no wakeups.
    pub fn tick(&self, now: f64, interval: f64) {
        let mut dead = Vec::new();
        let queued_at = Instant::now();
        let fallback = self.inner.options.frame_rate;
        let changed = {
            let mut clock = lock(&self.inner.clock);
            if clock.last_tick.is_some_and(|last| now <= last) {
                return;
            }
            clock.last_tick = Some(now);
            let mut dropped_ticks = 0;
            for subscriber in &clock.subscribers {
                if !subscriber.control.visible() {
                    continue;
                }
                match subscriber.sender.try_send(WorkerMessage::Tick {
                    now,
                    interval,
                    queued_at,
                }) {
                    // A full channel already holds a newer tick's work; the
                    // worker collapses queued ticks into one frame. The drop
                    // is counted so the pacing line can say so.
                    Ok(()) => {}
                    Err(TrySendError::Full(_)) => dropped_ticks += 1,
                    Err(TrySendError::Disconnected(_)) => dead.push(subscriber.token),
                }
            }
            clock.dropped_ticks += dropped_ticks;
            if dead.is_empty() {
                false
            } else {
                clock
                    .subscribers
                    .retain(|subscriber| !dead.contains(&subscriber.token));
                clock.rate_changed(fallback)
            }
        };
        if changed {
            self.notify_rate_changed();
        }
    }

    /// The highest frame-rate cap among the domain's visible viewports
    /// (`None`: one is uncapped, so the platform's clock runs at the
    /// display's rate). The platform asks for this rate on every display
    /// link it arms; workers still skip ticks sooner than their own cap.
    pub fn max_frame_rate(&self) -> Option<u32> {
        lock(&self.inner.clock).max_frame_rate(self.inner.options.frame_rate)
    }

    /// Registers `listener` for changes to [`Self::max_frame_rate`];
    /// returns its id for [`Self::remove_frame_rate_listener`]. The
    /// listener runs on the thread the change was made on, after the
    /// change, and must not call back into the domain synchronously.
    pub fn add_frame_rate_listener(&self, listener: Arc<dyn Fn() + Send + Sync>) -> u64 {
        static NEXT_LISTENER: AtomicU64 = AtomicU64::new(1);
        let id = NEXT_LISTENER.fetch_add(1, Ordering::Relaxed);
        lock(&self.inner.rate_listeners).push((id, listener));
        id
    }

    /// Removes the frame-rate listener with `id`.
    pub fn remove_frame_rate_listener(&self, id: u64) {
        lock(&self.inner.rate_listeners).retain(|(listener, _)| *listener != id);
    }

    /// Runs the registered frame-rate listeners.
    fn notify_rate_changed(&self) {
        let listeners = lock(&self.inner.rate_listeners).clone();
        for (_, listener) in listeners {
            listener();
        }
    }

    /// Subscribes a worker's channel to the clock; returns its token. The
    /// subscriber's visibility and cap are read from its shared control.
    pub(crate) fn clock_subscribe(
        &self,
        sender: Sender<WorkerMessage>,
        control: Arc<ViewportControl>,
    ) -> u64 {
        let fallback = self.inner.options.frame_rate;
        let (token, changed) = {
            let mut clock = lock(&self.inner.clock);
            clock.next_token += 1;
            let token = clock.next_token;
            clock.subscribers.push(ClockSubscriber {
                token,
                sender,
                control,
            });
            (token, clock.rate_changed(fallback))
        };
        if changed {
            self.notify_rate_changed();
        }
        token
    }

    /// The total ticks the clock could not queue because a worker channel
    /// was full (a diagnostic: the queued work already owes the frame).
    pub(crate) fn dropped_ticks(&self) -> u64 {
        lock(&self.inner.clock).dropped_ticks
    }

    /// Re-derives the aggregate frame-rate cap after a viewport's shared
    /// control changed, notifying the platform's listeners when it did.
    pub(crate) fn control_changed(&self) {
        let changed = lock(&self.inner.clock).rate_changed(self.inner.options.frame_rate);
        if changed {
            self.notify_rate_changed();
        }
    }

    /// Sends `Wake` to every worker, including invisible ones (which
    /// receive no ticks): a lost or replaced device is noticed by a blocked
    /// worker at once instead of on its next tick.
    pub(crate) fn wake_workers(&self) {
        let clock = lock(&self.inner.clock);
        for subscriber in &clock.subscribers {
            if let Err(error) = subscriber.sender.try_send(WorkerMessage::Wake) {
                log::debug!(
                    "render device domain {} cannot wake a worker: {error}",
                    self.inner.id
                );
            }
        }
    }
}

//! A coalescing mailbox between a renderer's worker and the main queue.
//!
//! A driven source renders on its own worker thread, while the layer must
//! take its contents on the main thread. A synchronous hop
//! (`DispatchQueue::main().exec_sync`) would block the worker for a whole
//! main-thread turn — and worse, abort when the caller already owns the
//! main queue. This mailbox replaces it: the worker posts the newest frame
//! and returns at once, one main-queue drain is scheduled, and a frame that
//! a newer one supersedes before the drain drops immediately — releasing
//! its [`FrameLease`](nsh_render_core::FrameLease) credit and its target
//! slot.
//!
//! Dropping the mailbox (or [`CoalescingMailbox::shutdown`]) drains any
//! queued delivery, so a host torn down with a frame still in the mailbox
//! never leaks a delivery or leaves a source waiting on a credit.

use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};

/// Consumes the newest item on the dispatch target.
type Present<T> = Box<dyn Fn(T) + Send + Sync>;
/// Schedules one call to [`CoalescingMailbox::flush`] on the dispatch target.
type Scheduler<T> = Box<dyn Fn(&Arc<CoalescingMailbox<T>>) + Send + Sync>;

/// The newest item posted, drained once on the dispatch target.
pub struct CoalescingMailbox<T: Send + 'static> {
    /// The newest item not yet presented; a post replaces it, dropping the
    /// superseded one at once.
    pending: Mutex<Option<T>>,
    /// Whether a drain is already scheduled: one dispatch covers any
    /// number of posts that arrive before it runs.
    scheduled: AtomicBool,
    /// Set false on shutdown: a posted item is dropped, never presented.
    alive: AtomicBool,
    /// Consumes the newest item on the dispatch target (the main queue).
    present: Present<T>,
    /// Schedules one call to [`Self::flush`] on the dispatch target.
    schedule: Scheduler<T>,
}

impl<T: Send + 'static> CoalescingMailbox<T> {
    /// Builds a mailbox that presents through `present` and schedules its
    /// drain through `schedule`.
    ///
    /// Production passes a scheduler that runs `flush` on the main queue;
    /// a test passes one it can drive itself.
    pub fn new(
        present: impl Fn(T) + Send + Sync + 'static,
        schedule: impl Fn(&Arc<Self>) + Send + Sync + 'static,
    ) -> Arc<Self> {
        Arc::new(Self {
            pending: Mutex::new(None),
            scheduled: AtomicBool::new(false),
            alive: AtomicBool::new(true),
            present: Box::new(present),
            schedule: Box::new(schedule),
        })
    }

    /// Posts `item`, replacing and dropping any undelivered one.
    ///
    /// The superseded delivery is dropped before this returns — its slot
    /// hold and its lease credit are released immediately, so the renderer
    /// can produce again without waiting for the main thread.
    pub fn post(self: &Arc<Self>, item: T) {
        let superseded = {
            let mut pending = self.pending.lock().unwrap_or_else(|e| e.into_inner());
            if !self.alive.load(Ordering::Acquire) {
                Some(item)
            } else {
                pending.replace(item)
            }
        };
        drop(superseded);
        // One scheduled drain covers every post that arrived before it ran;
        // a post that races the drain's `scheduled` reset schedules the
        // next one, so no item is left without a drain.
        if self.alive.load(Ordering::Acquire) && !self.scheduled.swap(true, Ordering::AcqRel) {
            (self.schedule)(self);
        }
    }

    /// Presents the newest pending item, if one is queued. Runs on the
    /// dispatch target.
    pub fn flush(&self) {
        self.scheduled.store(false, Ordering::Release);
        let item = {
            let mut pending = self.pending.lock().unwrap_or_else(|e| e.into_inner());
            pending.take()
        };
        if let Some(item) = item
            && self.alive.load(Ordering::Acquire)
        {
            (self.present)(item);
        }
    }

    /// Stops presenting and drains the queued item, releasing its lease and
    /// slot immediately.
    pub fn shutdown(&self) {
        self.alive.store(false, Ordering::Release);
        self.scheduled.store(false, Ordering::Release);
        let queued = {
            let mut pending = self.pending.lock().unwrap_or_else(|e| e.into_inner());
            pending.take()
        };
        drop(queued);
    }
}

#[cfg(test)]
mod tests {
    use std::{
        ffi::c_void,
        ptr::NonNull,
        sync::{
            Arc, Mutex,
            atomic::{AtomicU64, AtomicUsize, Ordering},
        },
    };

    use nsh_render_core::{
        Frame, FrameDelivery, FrameOutlet, FrameSink, PhysicalSize, SharedSurface,
    };

    use super::*;

    fn frame() -> Frame {
        let ptr = NonNull::new(0x1000 as *mut c_void).unwrap();
        // SAFETY: the test never dereferences the pointer; the frame only
        // travels through the mailbox and is dropped.
        Frame::Surface(unsafe { SharedSurface::from_raw(ptr, PhysicalSize::new(1, 1)) })
    }

    #[test]
    fn a_superseded_delivery_drops_at_once_and_shutdown_drains() {
        let presented = Arc::new(Mutex::new(Vec::new()));
        let scheduled = Arc::new(AtomicUsize::new(0));
        let mailbox: Arc<CoalescingMailbox<FrameDelivery>> = CoalescingMailbox::new(
            {
                let presented = presented.clone();
                move |delivery: FrameDelivery| {
                    presented
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .push(delivery.serial());
                }
            },
            {
                let scheduled = scheduled.clone();
                move |_mailbox: &Arc<CoalescingMailbox<FrameDelivery>>| {
                    scheduled.fetch_add(1, Ordering::AcqRel);
                }
            },
        );
        let sink: FrameSink = {
            let mailbox = mailbox.clone();
            Arc::new(move |delivery| mailbox.post(delivery))
        };
        let outlet = FrameOutlet::new(sink);

        outlet.present(frame());
        assert_eq!(outlet.in_flight(), 1, "the queued delivery holds its lease");
        assert_eq!(scheduled.load(Ordering::Acquire), 1, "one drain scheduled");

        // A newer frame replaces the queued one: the superseded delivery
        // drops immediately, returning its credit, and no second drain is
        // scheduled for the burst.
        outlet.present(frame());
        assert_eq!(
            outlet.in_flight(),
            1,
            "the superseded delivery released its credit"
        );
        assert_eq!(scheduled.load(Ordering::Acquire), 1, "one drain per burst");

        // The drain presents the newest one and releases it after the
        // layer took it.
        mailbox.flush();
        assert_eq!(
            *presented.lock().unwrap_or_else(|e| e.into_inner()),
            [2],
            "the surviving delivery is the newest frame"
        );
        assert_eq!(outlet.in_flight(), 0);

        // A frame queued when the host tears down is drained, never
        // presented, and its credit returns.
        outlet.present(frame());
        assert_eq!(outlet.in_flight(), 1);
        mailbox.shutdown();
        assert_eq!(outlet.in_flight(), 0, "shutdown drains the queued frame");
        assert_eq!(
            *presented.lock().unwrap_or_else(|e| e.into_inner()),
            [2],
            "a torn-down host presents nothing more"
        );

        // A post after shutdown is dropped at once.
        outlet.present(frame());
        assert_eq!(outlet.in_flight(), 0);
    }

    #[test]
    fn an_empty_flush_is_a_no_op() {
        let presented = Arc::new(AtomicUsize::new(0));
        let scheduled = Arc::new(AtomicUsize::new(0));
        let mailbox: Arc<CoalescingMailbox<u64>> = CoalescingMailbox::new(
            {
                let presented = presented.clone();
                move |_| {
                    presented.fetch_add(1, Ordering::AcqRel);
                }
            },
            {
                let scheduled = scheduled.clone();
                move |_| {
                    scheduled.fetch_add(1, Ordering::AcqRel);
                }
            },
        );
        mailbox.flush();
        mailbox.flush();
        assert_eq!(presented.load(Ordering::Acquire), 0);
        assert_eq!(scheduled.load(Ordering::Acquire), 0);
    }

    #[test]
    fn a_flush_can_reenter_with_a_new_post() {
        let presented = Arc::new(Mutex::new(Vec::new()));
        let scheduled = Arc::new(AtomicUsize::new(0));
        let slot: Arc<Mutex<Option<Arc<CoalescingMailbox<u64>>>>> = Arc::new(Mutex::new(None));
        let mailbox = CoalescingMailbox::new(
            {
                let presented = presented.clone();
                let slot = slot.clone();
                move |value: u64| {
                    presented
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .push(value);
                    if value == 1 {
                        let mailbox = slot
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .clone()
                            .expect("the mailbox exists while it flushes");
                        mailbox.post(2);
                    }
                }
            },
            {
                let scheduled = scheduled.clone();
                move |_| {
                    scheduled.fetch_add(1, Ordering::AcqRel);
                }
            },
        );
        *slot.lock().unwrap_or_else(|e| e.into_inner()) = Some(mailbox.clone());

        mailbox.post(1);
        assert_eq!(scheduled.load(Ordering::Acquire), 1);
        mailbox.flush();
        assert_eq!(
            *presented.lock().unwrap_or_else(|e| e.into_inner()),
            [1],
            "the re-entrant post is queued rather than presented re-entrantly"
        );
        assert_eq!(
            scheduled.load(Ordering::Acquire),
            2,
            "the re-entrant post schedules the next drain"
        );
        mailbox.flush();
        assert_eq!(
            *presented.lock().unwrap_or_else(|e| e.into_inner()),
            [1, 2],
            "the next drain presents the re-entrant post"
        );
    }

    #[test]
    fn posts_flushes_and_shutdown_are_thread_safe() {
        let presented = Arc::new(AtomicUsize::new(0));
        let last = Arc::new(AtomicU64::new(0));
        let scheduled = Arc::new(AtomicUsize::new(0));
        let mailbox: Arc<CoalescingMailbox<u64>> = CoalescingMailbox::new(
            {
                let presented = presented.clone();
                let last = last.clone();
                move |value: u64| {
                    presented.fetch_add(1, Ordering::AcqRel);
                    last.store(value, Ordering::Release);
                }
            },
            {
                let scheduled = scheduled.clone();
                move |_| {
                    scheduled.fetch_add(1, Ordering::AcqRel);
                }
            },
        );
        const THREADS: usize = 4;
        const POSTS: u64 = 200;
        std::thread::scope(|scope| {
            for thread in 0..THREADS {
                let mailbox = mailbox.clone();
                scope.spawn(move || {
                    for index in 0..POSTS {
                        mailbox.post(thread as u64 * POSTS + index + 1);
                    }
                });
            }
            for _ in 0..(THREADS as u64 * POSTS * 2) {
                mailbox.flush();
            }
        });
        mailbox.post(u64::MAX);
        mailbox.flush();
        assert_eq!(last.load(Ordering::Acquire), u64::MAX);
        assert!(presented.load(Ordering::Acquire) > 0);
        assert!(scheduled.load(Ordering::Acquire) > 0);

        mailbox.shutdown();
        let after_shutdown = presented.load(Ordering::Acquire);
        mailbox.post(1);
        mailbox.flush();
        assert_eq!(
            presented.load(Ordering::Acquire),
            after_shutdown,
            "nothing is presented after shutdown"
        );
    }
}

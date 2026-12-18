//! A coalescing mailbox between a renderer's worker and the GTK main loop.
//!
//! A worker renders on its own thread while the widget must be updated on
//! the GTK main context. The worker posts the newest delivery and returns at
//! once, one main-context drain is scheduled, and a delivery a newer one
//! supersedes before the drain drops immediately — releasing its
//! [`FrameLease`](nsh_render_core::FrameLease) credit. Dropping the mailbox
//! (or [`Mailbox::shutdown`]) drains any queued delivery, so a host torn
//! down with a frame in flight never leaks a delivery.

use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};

/// Consumes the newest item on the main context.
type Present<T> = Box<dyn Fn(T) + Send + Sync>;
/// Schedules one call to [`Mailbox::flush`] on the main context.
type Scheduler<T> = Box<dyn Fn(&Arc<Mailbox<T>>) + Send + Sync>;

/// The newest item posted, drained once on the main context.
pub(crate) struct Mailbox<T: Send + 'static> {
    pending: Mutex<Option<T>>,
    scheduled: AtomicBool,
    alive: AtomicBool,
    present: Present<T>,
    schedule: Scheduler<T>,
}

impl<T: Send + 'static> Mailbox<T> {
    /// Builds a mailbox that presents through `present` and schedules its
    /// drain through `schedule`.
    pub(crate) fn new(
        present: impl Fn(T) + Send + Sync + 'static,
        schedule: impl Fn(&Arc<Self>) + Send + Sync + 'static,
    ) -> Arc<Self> {
        Arc::new_cyclic(|_| Self {
            pending: Mutex::new(None),
            scheduled: AtomicBool::new(false),
            alive: AtomicBool::new(true),
            present: Box::new(present),
            schedule: Box::new(schedule),
        })
    }

    /// Posts `item`, replacing and dropping any undelivered one at once.
    pub(crate) fn post(self: &Arc<Self>, item: T) {
        let superseded = {
            let mut pending = self.pending.lock().unwrap_or_else(|e| e.into_inner());
            if !self.alive.load(Ordering::Acquire) {
                Some(item)
            } else {
                pending.replace(item)
            }
        };
        drop(superseded);
        if self.alive.load(Ordering::Acquire) && !self.scheduled.swap(true, Ordering::AcqRel) {
            (self.schedule)(self);
        }
    }

    /// Presents the newest pending item, if one is queued. Runs on the GTK
    /// main context.
    pub(crate) fn flush(&self) {
        self.scheduled.store(false, Ordering::Release);
        let item = self
            .pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        if let Some(item) = item
            && self.alive.load(Ordering::Acquire)
        {
            (self.present)(item);
        }
    }

    /// Stops presenting and drains the queued item.
    pub(crate) fn shutdown(&self) {
        self.alive.store(false, Ordering::Release);
        self.scheduled.store(false, Ordering::Release);
        let queued = self
            .pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        drop(queued);
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicUsize;

    use super::*;

    #[test]
    fn a_superseded_delivery_drops_at_once_and_shutdown_drains() {
        let presented = Arc::new(Mutex::new(Vec::new()));
        let scheduled = Arc::new(AtomicUsize::new(0));
        let mailbox: Arc<Mailbox<u32>> = Mailbox::new(
            {
                let presented = presented.clone();
                move |item: u32| {
                    presented
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .push(item);
                }
            },
            {
                let scheduled = scheduled.clone();
                move |_mailbox: &Arc<Mailbox<u32>>| {
                    scheduled.fetch_add(1, Ordering::AcqRel);
                }
            },
        );
        mailbox.post(1);
        assert_eq!(scheduled.load(Ordering::Acquire), 1);
        mailbox.post(2);
        assert_eq!(scheduled.load(Ordering::Acquire), 1);
        mailbox.flush();
        assert_eq!(*presented.lock().unwrap_or_else(|e| e.into_inner()), [2]);

        mailbox.post(3);
        mailbox.shutdown();
        mailbox.flush();
        assert_eq!(*presented.lock().unwrap_or_else(|e| e.into_inner()), [2]);
        let before = scheduled.load(Ordering::Acquire);
        mailbox.post(4);
        assert_eq!(scheduled.load(Ordering::Acquire), before);
    }
}

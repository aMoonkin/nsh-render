//! A coalescing mailbox between a renderer's worker and the GTK main loop.
//!
//! A worker renders on its own thread while the widget must be updated on
//! the GTK main context. The worker posts the newest delivery and returns at
//! once, one main-context drain is scheduled, and a delivery a newer one
//! supersedes before the drain drops immediately — releasing its
//! [`FrameLease`](nsh_render_core::FrameLease) credit. Dropping the mailbox
//! (or [`Mailbox::shutdown`]) drains any queued delivery, so a host torn
//! down with a frame in flight never leaks a delivery.

use std::sync::{Arc, Mutex};

/// Consumes the newest item on the main context.
type Present<T> = Box<dyn Fn(T) + Send + Sync>;
/// Schedules one call to [`Mailbox::flush`] on the main context.
type Scheduler<T> = Box<dyn Fn(&Arc<Mailbox<T>>) + Send + Sync>;

/// The queue state: the pending delivery, whether a drain is scheduled and
/// whether the mailbox still accepts work. One mutex keeps the scheduling
/// decision and the pending item's publication in one happens-before chain.
struct MailboxState<T> {
    pending: Option<T>,
    scheduled: bool,
    alive: bool,
}

/// The newest item posted, drained once on the main context.
pub(crate) struct Mailbox<T: Send + 'static> {
    state: Mutex<MailboxState<T>>,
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
        Arc::new(Self {
            state: Mutex::new(MailboxState {
                pending: None,
                scheduled: false,
                alive: true,
            }),
            present: Box::new(present),
            schedule: Box::new(schedule),
        })
    }

    /// Posts `item`, replacing and dropping any undelivered one at once.
    pub(crate) fn post(self: &Arc<Self>, item: T) {
        let (superseded, schedule) = {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if !state.alive {
                (Some(item), false)
            } else {
                let superseded = state.pending.replace(item);
                let schedule = !state.scheduled;
                if schedule {
                    state.scheduled = true;
                }
                (superseded, schedule)
            }
        };
        drop(superseded);
        if schedule {
            (self.schedule)(self);
        }
    }

    /// Presents the newest pending item, if one is queued. Runs on the GTK
    /// main context.
    pub(crate) fn flush(&self) {
        let (item, discarded) = {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            state.scheduled = false;
            let pending = state.pending.take();
            if state.alive {
                (pending, None)
            } else {
                (None, pending)
            }
        };
        drop(discarded);
        if let Some(item) = item {
            (self.present)(item);
        }
    }

    /// Stops presenting and drains the queued item.
    pub(crate) fn shutdown(&self) {
        let queued = {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            state.alive = false;
            state.scheduled = false;
            state.pending.take()
        };
        drop(queued);
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicUsize;
    use std::sync::atomic::Ordering;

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

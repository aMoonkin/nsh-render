//! The messages a Windows host receives before its first `draw` spawns the
//! worker: a bounded queue with an explicit capacity and an overflow count.

use std::collections::VecDeque;

use nsh_render_core::{RenderUpdate, protocol::CaptureCommand};

/// A worker-bound message received before the worker existed.
#[derive(Debug)]
pub enum PreSpawnMessage {
    /// A business update.
    Update(RenderUpdate),
    /// The continuous-rendering state.
    Continuous(bool),
    /// The viewport's frame-rate cap.
    FrameRate(Option<u32>),
    /// The viewport's render scale (`None`: native resolution).
    RenderScale(Option<f32>),
    /// Drop pending updates and ask the content to forget derived state.
    Reset,
    /// Ask the content to rebuild whatever it derives from its device.
    Recover,
    /// Capture the next presented frame.
    Capture(CaptureCommand),
}

/// A bounded queue replayed in order when the worker spawns. The capacity
/// comes from the domain's update capacity, so the queue and the worker
/// channel reject an unresponsive window at the same bound.
pub struct PreSpawnQueue {
    messages: VecDeque<PreSpawnMessage>,
    capacity: usize,
    dropped: u64,
}

impl PreSpawnQueue {
    /// A queue holding at most `capacity` messages.
    pub fn new(capacity: usize) -> Self {
        Self {
            messages: VecDeque::new(),
            capacity: capacity.max(1),
            dropped: 0,
        }
    }

    /// Queues one message; returns false when the queue was full and the
    /// message was dropped (and counted).
    pub fn push(&mut self, message: PreSpawnMessage) -> bool {
        if self.messages.len() == self.capacity {
            self.dropped += 1;
            return false;
        }
        self.messages.push_back(message);
        true
    }

    /// Takes every message in order, leaving the queue empty.
    pub fn drain(&mut self) -> Vec<PreSpawnMessage> {
        self.messages.drain(..).collect()
    }

    /// How many messages were dropped because the queue was full.
    pub fn dropped(&self) -> u64 {
        self.dropped
    }

    /// How many messages are queued.
    pub fn len(&self) -> usize {
        self.messages.len()
    }

    /// Whether no message is queued.
    pub fn is_empty(&self) -> bool {
        self.messages.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use nsh_render_core::RenderUpdate;
    use serde_json::Value as JsonValue;

    use super::*;

    fn update(name: &str) -> PreSpawnMessage {
        PreSpawnMessage::Update(RenderUpdate::Command {
            name: name.into(),
            args: JsonValue::Null,
        })
    }

    #[test]
    fn messages_replay_in_order_until_the_capacity_holds() {
        let mut queue = PreSpawnQueue::new(2);
        assert!(queue.push(update("a")));
        assert!(queue.push(update("b")));
        assert_eq!(queue.len(), 2);
        assert!(!queue.push(update("c")));
        assert!(!queue.push(update("d")));
        assert_eq!(queue.dropped(), 2);
        let replayed = queue.drain();
        assert_eq!(replayed.len(), 2);
        assert!(
            matches!(&replayed[0], PreSpawnMessage::Update(RenderUpdate::Command { name, .. }) if &**name == "a")
        );
        assert!(
            matches!(&replayed[1], PreSpawnMessage::Update(RenderUpdate::Command { name, .. }) if &**name == "b")
        );
        assert!(queue.is_empty());
    }

    #[test]
    fn a_zero_capacity_still_holds_one_message() {
        let mut queue = PreSpawnQueue::new(0);
        assert!(queue.push(PreSpawnMessage::Continuous(true)));
        assert!(!queue.push(PreSpawnMessage::Continuous(false)));
        assert_eq!(queue.dropped(), 1);
    }

    #[test]
    fn host_commands_replay_in_order_before_the_worker_exists() {
        // A reset, a recover and a capture sent before the first attach are
        // host messages, not view updates: they must survive the bounded
        // queue and reach the host in the order the application sent them.
        let capture = CaptureCommand {
            request_id: 42,
            path: Some("/tmp/frame.png".into()),
        };
        let mut queue = PreSpawnQueue::new(4);
        assert!(queue.push(update("props")));
        assert!(queue.push(PreSpawnMessage::Reset));
        assert!(queue.push(PreSpawnMessage::Recover));
        assert!(queue.push(PreSpawnMessage::Capture(capture.clone())));
        let replayed = queue.drain();
        assert!(matches!(replayed[1], PreSpawnMessage::Reset));
        assert!(matches!(replayed[2], PreSpawnMessage::Recover));
        assert!(
            matches!(&replayed[3], PreSpawnMessage::Capture(command) if command == &capture),
            "the capture request survives the queue unchanged"
        );
    }
}

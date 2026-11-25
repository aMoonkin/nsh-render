//! Shared test support.

use std::time::{Duration, Instant};

/// Waits for `condition`, panicking with `what` after five seconds.
pub(super) fn wait_for(what: &str, condition: impl Fn() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if condition() {
            return;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(condition(), "timed out waiting for {what}");
}

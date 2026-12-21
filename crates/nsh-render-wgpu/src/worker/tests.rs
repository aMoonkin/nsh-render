//! Worker tests, grouped by behavior.

mod support;

mod backpressure;
#[cfg(all(test, target_vendor = "apple"))]
mod characterization;
mod clock;
mod demand;
#[cfg(all(test, target_os = "windows"))]
mod destruction;
#[cfg(all(
    test,
    any(target_vendor = "apple", target_os = "windows", target_os = "linux")
))]
mod host_targets;
mod loss_storm;
mod multi_viewport;
#[cfg(all(test, target_vendor = "apple"))]
mod presenter;
mod readback;
mod recovery;
mod resize_storm;
mod target;

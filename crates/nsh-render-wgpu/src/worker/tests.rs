//! Worker tests, grouped by behavior.

mod support;

mod backpressure;
#[cfg(all(test, target_vendor = "apple"))]
mod characterization;
mod clock;
#[cfg(all(test, target_os = "windows"))]
mod destruction;
#[cfg(all(test, target_vendor = "apple"))]
mod presenter;
mod readback;
mod recovery;
mod target;

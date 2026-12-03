//! The shared device domain: adapter selection, device lifecycle, the
//! context a scene receives, the domain's options and its typed resource
//! cache. The clock that drives every worker lives in `crate::clock`.

mod adapter;
mod cache;
mod context;
mod domain;
mod loss;
mod options;

use std::sync::{Mutex, MutexGuard};

pub use adapter::AdapterLuid;
pub use cache::{AsyncResource, CacheStats, ResourceId, ResourceKey};
pub use context::WgpuContext;
pub use domain::WgpuDeviceDomain;
pub use options::{RecoveryOptions, WgpuOptions};

pub(crate) use domain::{DomainState, SharedDevice};

/// Locks a mutex, recovering the guard from a poisoned lock: nothing this
/// crate holds under these locks can leave a broken invariant.
pub(crate) fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

#[cfg(test)]
mod tests;

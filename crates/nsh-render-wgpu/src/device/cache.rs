//! The domain-wide revisioned resource cache.
//!
//! Entries are keyed by `(device generation, resource id, revision)`. The
//! generation scopes an entry to the device that built it, the id names the
//! resource and the revision lets a hot reload put a second, valid version
//! beside the one a live frame may still hold. A cache hit is never blocked
//! by a creation in progress: creation runs outside the cache mutex, and a
//! per-key in-flight value lets concurrent workers wait for exactly the
//! resource they asked for instead of serialising on the whole cache.
//!
//! An optional memory budget bounds the cache. Entries a caller still holds
//! are never evicted; the least recently used unreferenced entries go first,
//! so a budget can never pull a resource out from under a frame.

use std::{
    any::Any,
    collections::HashMap,
    sync::{Arc, Condvar, Mutex, atomic::Ordering},
};

use nsh_render_core::{RenderError, protocol::codes};

use crate::device::{WgpuContext, lock};

/// A stable resource identity: the name a scene (or the framework) gives a
/// cache entry.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ResourceId(Arc<str>);

impl ResourceId {
    /// A new id from anything that can become a shared string.
    pub fn new(id: impl Into<Arc<str>>) -> Self {
        Self(id.into())
    }

    /// The id as a string slice.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Display for ResourceId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl From<&'static str> for ResourceId {
    fn from(id: &'static str) -> Self {
        Self(Arc::from(id))
    }
}

impl From<String> for ResourceId {
    fn from(id: String) -> Self {
        Self(Arc::from(id))
    }
}

/// One revision of a resource: its id plus the revision a hot reload bumped.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct ResourceKey {
    /// The resource's stable identity.
    pub id: ResourceId,
    /// The revision that produced this version.
    pub revision: u64,
}

impl ResourceKey {
    /// A key for one revision of `id`.
    pub fn new(id: impl Into<ResourceId>, revision: u64) -> Self {
        Self {
            id: id.into(),
            revision,
        }
    }
}

/// The cache's occupancy and pressure counters.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CacheStats {
    /// Cached entries.
    pub entries: usize,
    /// Bytes the cached entries account for.
    pub bytes: u64,
    /// Of [`Self::bytes`], those a budget may reclaim: entries no caller
    /// holds a reference to.
    pub pool_bytes: u64,
    /// The configured budget, if any.
    pub budget_bytes: Option<u64>,
    /// Requests served from the cache.
    pub hits: u64,
    /// Requests that built a resource.
    pub misses: u64,
    /// Entries removed to stay inside the budget (or by an explicit evict).
    pub evictions: u64,
}

/// The state of a background creation.
#[derive(Debug)]
pub enum AsyncResource<T> {
    /// The resource is being built on the background loader; ask again later.
    Pending,
    /// The resource is ready and shared.
    Ready(Arc<T>),
    /// Creation failed; the error is the creator's.
    Failed(RenderError),
}

pub(crate) type SharedResource = Arc<dyn Any + Send + Sync>;

struct CacheEntry {
    generation: u64,
    resource: SharedResource,
    bytes: u64,
    last_used: u64,
}

/// One key's creation in progress: waiters block on the condvar, and a
/// failure is handed to every waiter rather than retried by each of them.
struct InFlight {
    state: Mutex<InFlightState>,
    ready: Condvar,
}

#[derive(Default)]
struct InFlightState {
    done: bool,
    error: Option<RenderError>,
}

impl InFlight {
    fn new() -> Self {
        Self {
            state: Mutex::new(InFlightState::default()),
            ready: Condvar::new(),
        }
    }

    fn finish(&self, error: Option<RenderError>) {
        let mut state = lock(&self.state);
        state.done = true;
        state.error = error;
        drop(state);
        self.ready.notify_all();
    }

    /// Waits for the creation this value names. `Ok` means the resource is
    /// (or was) cached; the caller re-reads the cache under its own lock.
    fn wait(&self) -> Result<(), RenderError> {
        let mut state = lock(&self.state);
        while !state.done {
            state = self
                .ready
                .wait(state)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
        }
        match &state.error {
            Some(error) => Err(error.clone()),
            None => Ok(()),
        }
    }
}

/// What a lookup found, with the cache lock still held only for the call.
enum Start {
    Hit(SharedResource),
    Loading(Arc<InFlight>),
    /// A newer device generation already owns this key: build uncached
    /// rather than evict the newer entry.
    Uncached,
    /// A previous creation of this `(generation, key)` failed terminally.
    /// The error is reported to every later request until an explicit
    /// invalidation or a revision bump asks for a new build — an async
    /// creation that failed must not be retried on every poll.
    Failed(RenderError),
    /// This caller claimed the key and must create the resource.
    Claim(Arc<InFlight>),
}

/// One domain's resource entries and creation bookkeeping.
pub(crate) struct ResourceCache {
    entries: HashMap<ResourceKey, CacheEntry>,
    /// A claim is scoped by generation too: a superseded generation's
    /// creation must never satisfy — or clear — the new generation's claim
    /// for the same resource.
    loading: HashMap<(u64, ResourceKey), Arc<InFlight>>,
    /// Creation failures that already reached every waiter, scoped like a
    /// claim. A later async request reports the stored error instead of
    /// queuing the same doomed creation again; an explicit eviction or a
    /// revision bump is what asks for another attempt.
    failed: HashMap<(u64, ResourceKey), RenderError>,
    seq: u64,
    bytes: u64,
    budget: Option<u64>,
    hits: u64,
    misses: u64,
    evictions: u64,
}

impl ResourceCache {
    pub(crate) fn new(budget: Option<u64>) -> Self {
        Self {
            entries: HashMap::new(),
            loading: HashMap::new(),
            failed: HashMap::new(),
            seq: 0,
            bytes: 0,
            budget,
            hits: 0,
            misses: 0,
            evictions: 0,
        }
    }

    /// The tracked byte count, without the occupancy walk `stats` does.
    pub(crate) fn bytes(&self) -> u64 {
        self.bytes
    }

    /// The occupancy and pressure counters.
    pub(crate) fn stats(&self) -> CacheStats {
        let pool_bytes = self
            .entries
            .values()
            .filter(|entry| Arc::strong_count(&entry.resource) == 1)
            .map(|entry| entry.bytes)
            .sum();
        CacheStats {
            entries: self.entries.len(),
            bytes: self.bytes,
            pool_bytes,
            budget_bytes: self.budget,
            hits: self.hits,
            misses: self.misses,
            evictions: self.evictions,
        }
    }

    /// Looks a key up and, on a miss, claims it for the caller in the same
    /// critical section, so two creators can never race for one key.
    fn start(&mut self, key: &ResourceKey, generation: u64) -> Start {
        let seq = self.bump_seq();
        match self.entries.get(key) {
            Some(entry) if entry.generation == generation => {
                let entry = self.entries.get_mut(key).expect("checked above");
                entry.last_used = seq;
                let resource = entry.resource.clone();
                self.hits += 1;
                return Start::Hit(resource);
            }
            Some(entry) if entry.generation > generation => return Start::Uncached,
            Some(_) => {
                // A stale entry from a superseded device: rebuild it.
                self.remove(key);
            }
            None => {}
        }
        if let Some(inflight) = self.loading.get(&(generation, key.clone())) {
            return Start::Loading(inflight.clone());
        }
        if let Some(error) = self.failed.get(&(generation, key.clone())) {
            return Start::Failed(error.clone());
        }
        let inflight = Arc::new(InFlight::new());
        self.loading
            .insert((generation, key.clone()), inflight.clone());
        self.misses += 1;
        Start::Claim(inflight)
    }

    fn bump_seq(&mut self) -> u64 {
        self.seq = self.seq.wrapping_add(1);
        self.seq
    }

    fn insert(&mut self, key: ResourceKey, generation: u64, bytes: u64, resource: SharedResource) {
        // A creation can finish after a newer device generation already
        // cached the same key. The newer entry is the only valid one: never
        // overwrite it with a dead device's resource.
        if self
            .entries
            .get(&key)
            .is_some_and(|entry| entry.generation > generation)
        {
            return;
        }
        self.failed.remove(&(generation, key.clone()));
        if let Some(old) = self.entries.remove(&key) {
            self.bytes = self.bytes.saturating_sub(old.bytes);
        }
        let last_used = self.bump_seq();
        self.bytes = self.bytes.saturating_add(bytes);
        self.entries.insert(
            key,
            CacheEntry {
                generation,
                resource,
                bytes,
                last_used,
            },
        );
    }

    /// Records a failed creation for `(generation, key)` and clears its
    /// claim, so every later request is answered with the same error
    /// instead of retrying the creation.
    fn fail(&mut self, generation: u64, key: ResourceKey, error: RenderError) {
        self.loading.remove(&(generation, key.clone()));
        self.failed.insert((generation, key), error);
    }

    fn remove(&mut self, key: &ResourceKey) -> Option<CacheEntry> {
        let entry = self.entries.remove(key)?;
        self.bytes = self.bytes.saturating_sub(entry.bytes);
        Some(entry)
    }

    /// Drops least-recently-used entries no caller holds until the cache is
    /// inside its budget. `protect` is the entry this call just inserted: it
    /// is not evicted even when it alone is over budget.
    fn trim_to_budget(&mut self, protect: Option<&ResourceKey>) {
        let Some(budget) = self.budget else {
            return;
        };
        while self.bytes > budget {
            let victim = self
                .entries
                .iter()
                .filter(|(key, entry)| {
                    // A zero-byte entry frees no budget: evicting it would
                    // only churn the cache without making progress.
                    entry.bytes > 0
                        && protect.is_none_or(|protect| protect != *key)
                        && Arc::strong_count(&entry.resource) == 1
                })
                .min_by_key(|(_, entry)| entry.last_used)
                .map(|(key, _)| key.clone());
            let Some(victim) = victim else {
                // Everything left is held by a caller: the budget cannot be
                // met without pulling a resource out of a frame.
                break;
            };
            self.remove(&victim);
            self.evictions += 1;
        }
    }

    /// Removes every entry no caller still holds.
    fn clear_unused(&mut self) {
        let unused: Vec<ResourceKey> = self
            .entries
            .iter()
            .filter(|(_, entry)| Arc::strong_count(&entry.resource) == 1)
            .map(|(key, _)| key.clone())
            .collect();
        for key in unused {
            self.remove(&key);
        }
        // An application asking the cache to forget what it can is also the
        // explicit invalidation that lets a failed creation be retried.
        self.failed.clear();
    }

    /// Forgets entries of every generation but `generation`.
    pub(crate) fn retain_generation(&mut self, generation: u64) {
        let stale: Vec<ResourceKey> = self
            .entries
            .iter()
            .filter(|(_, entry)| entry.generation != generation)
            .map(|(key, _)| key.clone())
            .collect();
        for key in stale {
            self.remove(&key);
        }
        self.failed
            .retain(|(failed_generation, _), _| *failed_generation == generation);
    }

    /// The next revision a hot reload of `id` would use.
    fn next_revision(&self, id: &ResourceId) -> u64 {
        self.entries
            .keys()
            .filter(|key| key.id == *id)
            .map(|key| key.revision.saturating_add(1))
            .max()
            .unwrap_or(0)
    }

    /// Removes one entry by id and revision. A forced eviction removes it
    /// even while a caller holds it; the caller's `Arc` stays valid.
    fn evict(&mut self, id: &ResourceId, revision: u64) -> bool {
        let key = ResourceKey::new(id.clone(), revision);
        // Explicit invalidation also clears a terminal creation failure, so
        // the next request tries the creation again.
        self.failed
            .retain(|(_, failed_key), _| failed_key.id != *id || failed_key.revision != revision);
        if self.remove(&key).is_some() {
            self.evictions += 1;
            true
        } else {
            false
        }
    }
}

/// The bounded background executor behind [`WgpuContext::shared_resource_async`].
///
/// A fixed number of threads run the creations; the queue itself is
/// unbounded but only ever holds one claim per resource key, and a claim is
/// only submitted while nothing is building that key. That makes the
/// executor's live working set a function of the resources a scene asks for,
/// not of its frame rate.
pub(crate) struct ResourceLoader {
    jobs: crossbeam_channel::Sender<Job>,
}

type Job = Box<dyn FnOnce() + Send + 'static>;

impl ResourceLoader {
    pub(crate) fn new() -> Self {
        let workers = std::thread::available_parallelism()
            .map_or(1, std::num::NonZeroUsize::get)
            .clamp(1, 2);
        let (jobs, receiver) = crossbeam_channel::unbounded::<Job>();
        for index in 0..workers {
            let receiver = receiver.clone();
            std::thread::Builder::new()
                .name(format!("nsh-render-resource-{index}"))
                .spawn(move || {
                    while let Ok(job) = receiver.recv() {
                        // A panicking creation must not kill the loader: the
                        // claim's own guard already failed its waiters, and
                        // this thread goes on to serve the next resource.
                        if std::panic::catch_unwind(std::panic::AssertUnwindSafe(job)).is_err() {
                            log::error!(
                                "a background resource creation panicked; the loader continues"
                            );
                        }
                    }
                })
                .expect("create the shared resource loader");
        }
        Self { jobs }
    }

    /// Queues a creation. A pool that has gone away (only during shutdown)
    /// runs the job on the caller rather than losing it.
    pub(crate) fn submit(&self, job: Job) {
        if let Err(error) = self.jobs.send(job) {
            (error.0)();
        }
    }
}

/// The typed downcast of a shared entry, with one error for a key reused
/// under a different Rust type.
fn downcast<T: Any + Send + Sync>(
    resource: SharedResource,
    key: &ResourceKey,
) -> Result<Arc<T>, RenderError> {
    resource.downcast::<T>().map_err(|_| {
        RenderError::invalid(format!(
            "shared resource `{}` revision {} changed type",
            key.id, key.revision
        ))
    })
}

/// The claim one caller owns while it creates a resource. Disarming it is
/// the success path; if the creation panics, the guard removes the claim
/// and fails its in-flight value, so waiters wake with an error instead of
/// blocking forever on a creator that unwound.
struct ClaimGuard<'a> {
    resources: &'a Mutex<ResourceCache>,
    generation: u64,
    key: ResourceKey,
    inflight: Arc<InFlight>,
    armed: bool,
}

impl<'a> ClaimGuard<'a> {
    fn new(
        resources: &'a Mutex<ResourceCache>,
        generation: u64,
        key: ResourceKey,
        inflight: Arc<InFlight>,
    ) -> Self {
        Self {
            resources,
            generation,
            key,
            inflight,
            armed: true,
        }
    }

    /// Keeps the guard's drop from touching the already-completed claim.
    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for ClaimGuard<'_> {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        {
            let mut cache = lock(self.resources);
            cache.loading.remove(&(self.generation, self.key.clone()));
        }
        self.inflight.finish(Some(RenderError::invalid(format!(
            "shared resource `{}` revision {} panicked while being created",
            self.key.id, self.key.revision
        ))));
    }
}

impl WgpuContext {
    /// Returns a domain-wide typed resource, creating it once on a scene
    /// worker.
    ///
    /// This is the revision-0 convenience over
    /// [`Self::shared_resource_revisioned`], with zero tracked bytes, for a
    /// resource that has no hot reload and no memory budget entry.
    pub fn shared_resource<T: Any + Send + Sync>(
        &self,
        key: &'static str,
        create: impl FnOnce() -> Result<T, RenderError>,
    ) -> Result<Arc<T>, RenderError> {
        self.shared_resource_revisioned(ResourceKey::new(key, 0), 0, create)
    }

    /// Returns one revision of a domain-wide typed resource.
    ///
    /// A key is the cache identity, valid for the context's device
    /// generation: after a device restart the next call rebuilds the
    /// resource on the new device instead of handing back one of the dead
    /// device. Reusing a key with a different Rust type is an error rather
    /// than a failed downcast or silent resource replacement.
    ///
    /// Creation runs with the cache mutex released. A concurrent request for
    /// the same key waits for the first creator and shares its result (or
    /// its error); a request for another key is never blocked by it.
    pub fn shared_resource_revisioned<T: Any + Send + Sync>(
        &self,
        key: ResourceKey,
        bytes: u64,
        create: impl FnOnce() -> Result<T, RenderError>,
    ) -> Result<Arc<T>, RenderError> {
        loop {
            let start = lock(&self.domain.inner.resources).start(&key, self.generation);
            match start {
                Start::Hit(resource) => return downcast(resource, &key),
                Start::Uncached => return Ok(Arc::new(create()?)),
                Start::Failed(error) => return Err(error),
                Start::Loading(inflight) => {
                    inflight.wait()?;
                    // The resource is cached now (or the creator failed,
                    // which the wait reported); look it up again.
                }
                Start::Claim(inflight) => {
                    let mut claim = ClaimGuard::new(
                        &self.domain.inner.resources,
                        self.generation,
                        key.clone(),
                        inflight.clone(),
                    );
                    let built = create();
                    let mut cache = lock(&self.domain.inner.resources);
                    cache.loading.remove(&(self.generation, key.clone()));
                    match built {
                        Ok(value) => {
                            let resource: SharedResource = Arc::new(value);
                            cache.insert(key.clone(), self.generation, bytes, resource.clone());
                            cache.trim_to_budget(Some(&key));
                            claim.disarm();
                            drop(cache);
                            inflight.finish(None);
                            return downcast(resource, &key);
                        }
                        Err(error) => {
                            cache.fail(self.generation, key.clone(), error.clone());
                            claim.disarm();
                            drop(cache);
                            inflight.finish(Some(error.clone()));
                            return Err(error);
                        }
                    }
                }
            }
        }
    }

    /// Starts building one revision of a resource on the background loader.
    ///
    /// The first call for a key returns [`AsyncResource::Pending`] after
    /// queueing the creation; later calls return the cached
    /// [`AsyncResource::Ready`] value. A cached entry of the current
    /// generation is returned at once. A creation whose device generation
    /// has been superseded, or whose context was cancelled by its scene's
    /// teardown, is discarded on completion rather than cached for a dead
    /// device, and every completion wakes the domain's workers so a poller
    /// notices without waiting out a tick.
    pub fn shared_resource_async<T: Any + Send + Sync>(
        &self,
        key: ResourceKey,
        bytes: u64,
        create: impl FnOnce() -> Result<T, RenderError> + Send + 'static,
    ) -> AsyncResource<T> {
        let start = lock(&self.domain.inner.resources).start(&key, self.generation);
        match start {
            Start::Hit(resource) => match downcast(resource, &key) {
                Ok(resource) => AsyncResource::Ready(resource),
                Err(error) => AsyncResource::Failed(error),
            },
            Start::Uncached => match create() {
                Ok(value) => AsyncResource::Ready(Arc::new(value)),
                Err(error) => AsyncResource::Failed(error),
            },
            Start::Failed(error) => AsyncResource::Failed(error),
            Start::Loading(_) => AsyncResource::Pending,
            Start::Claim(inflight) => {
                let cx = self.clone();
                let domain = self.domain.clone();
                let claimed = key.clone();
                let job = move || {
                    // The claim is released even if `create` panics here:
                    // the loader survives the unwind, and every waiter is
                    // failed instead of blocking on a claim that never
                    // completes.
                    let mut claim = ClaimGuard::new(
                        &cx.domain.inner.resources,
                        cx.generation,
                        claimed,
                        inflight.clone(),
                    );
                    let result = create();
                    cx.finish_async(key, bytes, inflight, result);
                    claim.disarm();
                    domain.notify_wake();
                };
                self.domain
                    .inner
                    .loader
                    .get_or_init(ResourceLoader::new)
                    .submit(Box::new(job));
                AsyncResource::Pending
            }
        }
    }

    /// Completes one background creation, caching it only while its device
    /// generation is still current and its context has not been cancelled.
    fn finish_async<T: Any + Send + Sync>(
        &self,
        key: ResourceKey,
        bytes: u64,
        inflight: Arc<InFlight>,
        result: Result<T, RenderError>,
    ) {
        let loading_key = (self.generation, key.clone());
        match result {
            Ok(value) => {
                let resource: SharedResource = Arc::new(value);
                let mut cache = lock(&self.domain.inner.resources);
                cache.loading.remove(&loading_key);
                // The generation is checked under the cache mutex: a device
                // that is replaced between the creation and this insert must
                // not race its successor's entry into the cache.
                let cancelled =
                    self.is_cancelled() || self.domain.current_generation() != self.generation;
                if !cancelled {
                    cache.insert(key.clone(), self.generation, bytes, resource);
                    cache.trim_to_budget(Some(&key));
                }
                drop(cache);
                inflight.finish(None);
            }
            Err(error) => {
                // The failure is retained with the claim's key: the next
                // poll returns `AsyncResource::Failed` instead of queueing
                // the same doomed creation again.
                lock(&self.domain.inner.resources).fail(
                    self.generation,
                    key.clone(),
                    error.clone(),
                );
                inflight.finish(Some(error));
            }
        }
    }

    /// Replaces one revision of a resource with a freshly created value.
    ///
    /// The creation closure is where shader compilation goes: call
    /// [`Self::create_shader_checked`] (or [`Self::create_checked`] around a
    /// pipeline) from it so invalid input is captured by the device's
    /// validation error scope, reported as one
    /// [`RenderEvent::Error`](crate::RenderEvent::Error) and returned as a
    /// `RenderError` — while the previous revision stays cached and every
    /// caller holding it keeps a valid resource. A valid reload stores the
    /// new revision, wakes every viewport in the domain so it can redraw, and
    /// never triggers device-loss recovery.
    pub fn reload_resource<T: Any + Send + Sync>(
        &self,
        id: impl Into<ResourceId>,
        revision: u64,
        bytes: u64,
        create: impl FnOnce() -> Result<T, RenderError>,
    ) -> Result<Arc<T>, RenderError> {
        let key = ResourceKey::new(id, revision);
        match create() {
            Ok(value) => {
                let resource: SharedResource = Arc::new(value);
                let mut cache = lock(&self.domain.inner.resources);
                cache.insert(key.clone(), self.generation, bytes, resource.clone());
                cache.trim_to_budget(Some(&key));
                drop(cache);
                self.domain.notify_wake();
                downcast(resource, &key)
            }
            Err(error) => {
                (self.event_sink)(crate::RenderEvent::Error(error.clone()));
                Err(error)
            }
        }
    }

    /// Runs `create` inside a validation error scope.
    ///
    /// A shader module or render pipeline created from invalid input is
    /// returned as a `RenderError` instead of becoming an uncaptured
    /// validation error (which can lose the device or trap later). A hot
    /// reload uses this so one bad revision cannot take the device down.
    pub fn create_checked<T>(
        &self,
        what: &str,
        create: impl FnOnce() -> T,
    ) -> Result<T, RenderError> {
        let scope = self.device.push_error_scope(wgpu::ErrorFilter::Validation);
        let value = create();
        match pollster::block_on(scope.pop()) {
            Some(error) => Err(RenderError::new(
                codes::INVALID_OPERATION,
                format!("{what} failed validation: {error}"),
            )),
            None => Ok(value),
        }
    }

    /// Creates a shader module through the device's validation error scope.
    ///
    /// Invalid WGSL is returned as a `RenderError` instead of becoming an
    /// uncaptured validation error (which loses the device or traps later).
    pub fn create_shader_checked(
        &self,
        label: &str,
        source: &str,
    ) -> Result<wgpu::ShaderModule, RenderError> {
        self.create_checked(&format!("shader `{label}`"), || {
            self.device
                .create_shader_module(wgpu::ShaderModuleDescriptor {
                    label: Some(label),
                    source: wgpu::ShaderSource::Wgsl(source.into()),
                })
        })
    }

    /// The cache's occupancy and pressure counters for this generation.
    pub fn cache_stats(&self) -> CacheStats {
        lock(&self.domain.inner.resources).stats()
    }

    /// The cache's tracked byte count: the cheap per-frame statistics value.
    pub(crate) fn cache_bytes(&self) -> u64 {
        lock(&self.domain.inner.resources).bytes()
    }

    /// The revision a hot reload of `id` would use: one past the highest
    /// revision cached for it.
    pub fn next_resource_revision(&self, id: &ResourceId) -> u64 {
        lock(&self.domain.inner.resources).next_revision(id)
    }

    /// Drops every cached entry no caller holds.
    pub fn clear_unused_resources(&self) {
        lock(&self.domain.inner.resources).clear_unused();
    }

    /// Forces one revision out of the cache. A caller still holding the
    /// resource keeps a valid `Arc`; only the cache forgets it.
    pub fn evict_resource(&self, id: &ResourceId, revision: u64) -> bool {
        lock(&self.domain.inner.resources).evict(id, revision)
    }

    /// Marks this context's background work cancelled. Called when the
    /// owning device generation is dropped, so a creation that lands after
    /// its scene was torn down is discarded instead of cached.
    pub fn cancel_async(&self) {
        self.cancelled.store(true, Ordering::Release);
    }

    fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Acquire)
    }
}

#[cfg(test)]
mod tests {
    use std::{
        sync::{
            Arc, Mutex,
            atomic::{AtomicBool, Ordering},
        },
        time::{Duration, Instant},
    };

    use super::*;

    fn key(id: &str, revision: u64) -> ResourceKey {
        ResourceKey::new(id.to_owned(), revision)
    }

    /// A creation that panicked leaves no claim behind: the guard removes it
    /// and fails the in-flight value, so a waiter wakes instead of blocking
    /// forever and the next request can try again.
    #[test]
    fn a_panicking_claim_is_released_and_its_waiters_failed() {
        let resources = Mutex::new(ResourceCache::new(None));
        let key = key("panicking", 0);
        let inflight = match lock(&resources).start(&key, 1) {
            Start::Claim(inflight) => inflight,
            _ => panic!("the first request claims the key"),
        };
        {
            // The simulated unwind: the guard drops without being disarmed.
            let _guard = ClaimGuard::new(&resources, 1, key.clone(), inflight.clone());
        }
        assert!(
            inflight.wait().is_err(),
            "a waiter is failed, never left blocked"
        );
        assert!(
            matches!(lock(&resources).start(&key, 1), Start::Claim(_)),
            "the claim was released for the next caller"
        );
    }

    /// A failed async creation is retained: the next lookup reports the
    /// same error instead of claiming the key for another doomed attempt.
    #[test]
    fn a_failed_creation_is_reported_until_invalidated_or_revised() {
        let mut cache = ResourceCache::new(None);
        let resource_key = key("failing", 0);
        assert!(matches!(cache.start(&resource_key, 1), Start::Claim(_)));
        cache.fail(
            1,
            resource_key.clone(),
            RenderError::invalid("creation failed"),
        );
        match cache.start(&resource_key, 1) {
            Start::Failed(error) => assert_eq!(error.message, "creation failed"),
            _ => panic!("the retained failure must be reported"),
        }
        // A revision bump is a different key: it builds afresh.
        assert!(matches!(
            cache.start(&key("failing", 1), 1),
            Start::Claim(_)
        ));
        // Explicit invalidation clears the failure for the same revision.
        cache.evict(&resource_key.id, resource_key.revision);
        assert!(matches!(cache.start(&resource_key, 1), Start::Claim(_)));
    }

    /// A creation of a superseded generation never overwrites a newer
    /// generation's entry for the same key.
    #[test]
    fn a_stale_generation_never_overwrites_a_newer_entry() {
        let mut cache = ResourceCache::new(None);
        let key = key("shared", 0);
        let newer: SharedResource = Arc::new("newer".to_owned());
        cache.insert(key.clone(), 2, 0, newer);
        let stale: SharedResource = Arc::new("stale".to_owned());
        cache.insert(key.clone(), 1, 0, stale);
        match cache.start(&key, 2) {
            Start::Hit(resource) => {
                let value = downcast::<String>(resource, &key).expect("the newer entry");
                assert_eq!(*value, "newer");
            }
            _ => panic!("the newer generation's entry must survive"),
        }
    }

    /// A zero-byte entry frees no budget; the eviction walk skips it rather
    /// than churning the cache without reducing its byte count.
    #[test]
    fn a_zero_byte_entry_is_not_evicted_to_meet_the_budget() {
        let mut cache = ResourceCache::new(Some(0));
        cache.insert(key("zero", 0), 1, 0, Arc::new(0_u8));
        cache.trim_to_budget(Some(&key("zero", 0)));
        assert_eq!(cache.stats().entries, 1, "the only entry is zero bytes");
        assert_eq!(cache.stats().evictions, 0);
    }

    /// A panicking job never kills a loader thread: the next job still runs.
    #[test]
    fn a_panicking_job_leaves_the_resource_loader_alive() {
        let loader = ResourceLoader::new();
        loader.submit(Box::new(|| panic!("a deliberately panicking creation")));
        let ran = Arc::new(AtomicBool::new(false));
        let flag = ran.clone();
        loader.submit(Box::new(move || flag.store(true, Ordering::Release)));
        let deadline = Instant::now() + Duration::from_secs(2);
        while !ran.load(Ordering::Acquire) {
            assert!(
                Instant::now() < deadline,
                "the resource loader died with its panicking job"
            );
            std::thread::sleep(Duration::from_millis(2));
        }
    }
}

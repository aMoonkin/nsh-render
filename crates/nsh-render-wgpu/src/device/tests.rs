use std::{
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use nsh_render_core::{RenderError, SourceCapabilities};

use super::*;
use crate::capabilities::TargetPreference;
use crate::{EventSink, RenderEvent};

fn sink() -> EventSink {
    Arc::new(|_| {})
}

fn software_domain() -> WgpuDeviceDomain {
    WgpuDeviceDomain::new(WgpuOptions {
        allow_software_adapter: true,
        ..Default::default()
    })
}

#[test]
fn concurrent_scenes_share_device_queue_and_typed_resources() {
    let domain = software_domain();
    let mut workers = Vec::new();
    for _ in 0..4 {
        let domain = domain.clone();
        workers.push(std::thread::spawn(move || {
            let cx = domain.acquire(0, sink()).expect("a real test adapter");
            let resource = cx
                .shared_resource("test-resource", || Ok::<_, RenderError>(42_u32))
                .unwrap();
            (cx, resource)
        }));
    }
    let contexts: Vec<_> = workers
        .into_iter()
        .map(|worker| worker.join().unwrap())
        .collect();
    let mismatch = contexts[0].0.shared_resource("test-resource", || {
        Ok::<_, RenderError>("wrong type".to_owned())
    });
    assert!(mismatch.is_err());
    for (cx, resource) in &contexts[1..] {
        assert!(Arc::ptr_eq(&contexts[0].0.device, &cx.device));
        assert!(Arc::ptr_eq(&contexts[0].0.queue, &cx.queue));
        assert!(Arc::ptr_eq(&contexts[0].1, resource));
        assert_eq!(contexts[0].0.domain_id(), cx.domain_id());
    }
}

#[test]
fn capabilities_track_the_domain_options() {
    let domain = WgpuDeviceDomain::new(WgpuOptions {
        max_side: 1024,
        target: TargetPreference {
            sample_count: 4,
            ..Default::default()
        },
        ..Default::default()
    });
    assert_eq!(domain.capabilities().max_size, 1024);
    assert_eq!(domain.capabilities().format, domain.target_format());
    // Before an adapter exists the domain grants the platform's declared
    // sample count; the adapter probe re-resolves it at device creation.
    assert_eq!(domain.capabilities().sample_count, 4);
    assert!(domain.target_downgrades().is_empty());
    let domain = WgpuDeviceDomain::new(WgpuOptions::default());
    assert_eq!(domain.capabilities().max_size, domain.options().max_side);
    assert!(domain.target_downgrades().is_empty());
}

/// The domain's renderer declaration is the platform's standard
/// capability constructor, on every platform: default options grant the
/// standard format and color space, so no `with_*` deviation applies.
#[test]
fn frame_capabilities_match_the_platforms_standard_constructor() {
    let domain = WgpuDeviceDomain::new(WgpuOptions::default());
    #[cfg(target_vendor = "apple")]
    let standard = SourceCapabilities::iosurface();
    #[cfg(target_os = "windows")]
    let standard = SourceCapabilities::shared_texture();
    #[cfg(target_os = "linux")]
    let standard = SourceCapabilities::dma_buf();
    #[cfg(not(any(target_vendor = "apple", target_os = "windows", target_os = "linux")))]
    let standard = SourceCapabilities::readback();
    assert_eq!(domain.frame_capabilities(), standard);
}

#[test]
fn pin_adapter_is_set_once_and_an_explicit_option_wins() {
    let host = AdapterLuid::new(1, 2);
    let other = AdapterLuid::new(3, 4);
    let domain = WgpuDeviceDomain::new(WgpuOptions::default());
    assert_eq!(domain.pin_adapter(host), host);
    // A later viewport on a different adapter does not move the pin.
    assert_eq!(domain.pin_adapter(other), host);
    // An explicit `WgpuOptions::adapter` wins over any runtime pin.
    let domain = WgpuDeviceDomain::new(WgpuOptions {
        adapter: Some(other),
        ..Default::default()
    });
    assert_eq!(domain.pin_adapter(host), other);
}

#[test]
fn cloned_domains_keep_identity_and_new_domains_do_not() {
    let first = WgpuDeviceDomain::new(WgpuOptions::default());
    let second = first.clone();
    assert_eq!(first.id(), second.id());
    assert_ne!(
        first.id(),
        WgpuDeviceDomain::new(WgpuOptions::default()).id()
    );
}

#[test]
fn restarts_bump_the_generation_monotonically() {
    let domain = software_domain();
    let first = domain.acquire(0, sink()).expect("a real test adapter");
    assert_eq!(first.generation, 1);
    // A fresh caller adopts the current device instead of recreating it.
    let adopted = domain.acquire(0, sink()).unwrap();
    assert_eq!(adopted.generation, 1);
    assert!(Arc::ptr_eq(&first.device, &adopted.device));
    // Restarting from the current generation replaces the device.
    let second = domain.acquire(first.generation, sink()).unwrap();
    assert_eq!(second.generation, 2);
    assert!(!Arc::ptr_eq(&first.device, &second.device));
    // A worker still on generation 1 adopts generation 2; the domain's
    // device is not created twice.
    let late = domain.acquire(first.generation, sink()).unwrap();
    assert_eq!(late.generation, 2);
    assert!(Arc::ptr_eq(&second.device, &late.device));
    let third = domain.acquire(second.generation, sink()).unwrap();
    assert_eq!(third.generation, 3);
    assert_eq!(domain.current_generation(), 3);
}

#[test]
fn resources_are_rebuilt_for_a_new_generation() {
    let domain = software_domain();
    let first = domain.acquire(0, sink()).expect("a real test adapter");
    let built = AtomicU64::new(0);
    let one = first
        .shared_resource("test-resource", || {
            Ok::<_, RenderError>(built.fetch_add(1, Ordering::Relaxed))
        })
        .unwrap();
    assert_eq!(*one, 0);
    // Same generation: the cached resource is shared.
    let again = first
        .shared_resource("test-resource", || {
            Ok::<_, RenderError>(built.fetch_add(1, Ordering::Relaxed))
        })
        .unwrap();
    assert!(Arc::ptr_eq(&one, &again));
    // A new device generation invalidates the cache: the resource is
    // rebuilt instead of handing back one of the superseded device.
    let second = domain.acquire(first.generation, sink()).unwrap();
    let two = second
        .shared_resource("test-resource", || {
            Ok::<_, RenderError>(built.fetch_add(1, Ordering::Relaxed))
        })
        .unwrap();
    assert_eq!(*two, 1);
    assert!(!Arc::ptr_eq(&one, &two));
    assert_eq!(built.load(Ordering::Relaxed), 2);
}

#[test]
fn destroying_the_device_posts_a_loss_notice() {
    let domain = software_domain();
    let cx = domain.acquire(0, sink()).expect("a real test adapter");
    assert!(!domain.device_lost_since(cx.generation));
    cx.device.destroy();
    // The lost callback fires from `Device::poll`.
    for _ in 0..500 {
        let _ = cx.device.poll(wgpu::PollType::Poll);
        if domain.device_lost_since(cx.generation) {
            break;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    assert!(domain.device_lost_since(cx.generation));
    let notice = domain.lost_details(cx.generation).expect("loss details");
    assert_eq!(notice.reason, wgpu::DeviceLostReason::Destroyed);
}

#[test]
fn revisions_are_distinct_cache_entries() {
    let domain = software_domain();
    let cx = domain.acquire(0, sink()).expect("a real test adapter");
    let built = AtomicU64::new(0);
    let build = || Ok::<_, RenderError>(built.fetch_add(1, Ordering::Relaxed));
    let revision0 = cx
        .shared_resource_revisioned(ResourceKey::new("shader", 0), 10, build)
        .unwrap();
    let again = cx
        .shared_resource_revisioned(ResourceKey::new("shader", 0), 10, build)
        .unwrap();
    assert!(Arc::ptr_eq(&revision0, &again));
    assert_eq!(*revision0, 0);
    let revision1 = cx
        .shared_resource_revisioned(ResourceKey::new("shader", 1), 10, build)
        .unwrap();
    assert_eq!(*revision1, 1);
    assert!(!Arc::ptr_eq(&revision0, &revision1));
    assert_eq!(
        cx.next_resource_revision(&ResourceId::new("shader")),
        2,
        "the next hot reload gets its own revision"
    );
    let stats = cx.cache_stats();
    assert_eq!(stats.entries, 2);
    assert_eq!(stats.bytes, 20);
    assert_eq!(stats.hits, 1);
    assert_eq!(stats.misses, 2);
}

#[test]
fn creation_releases_the_cache_lock_for_other_keys() {
    let domain = software_domain();
    let cx = domain.acquire(0, sink()).expect("a real test adapter");
    let (entered_tx, entered_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
    let slow_cx = cx.clone();
    let slow = std::thread::spawn(move || {
        slow_cx
            .shared_resource_revisioned(ResourceKey::new("slow", 0), 1, || {
                entered_tx.send(()).expect("the test is waiting");
                release_rx.recv().expect("the test releases the creation");
                Ok::<_, RenderError>(1_u32)
            })
            .unwrap()
    });
    entered_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("the slow creation started");
    // The slow key holds a per-key claim, not the cache mutex: another key
    // creates and returns while the slow creation is still blocked.
    let fast = cx
        .shared_resource_revisioned(ResourceKey::new("fast", 0), 1, || {
            Ok::<_, RenderError>(2_u32)
        })
        .unwrap();
    assert_eq!(*fast, 2);
    release_tx.send(()).expect("the slow creation is waiting");
    assert_eq!(*slow.join().expect("the slow creator"), 1);
}

#[test]
fn the_memory_budget_evicts_least_recently_used_unreferenced_entries() {
    let domain = WgpuDeviceDomain::new(WgpuOptions {
        allow_software_adapter: true,
        memory_budget: Some(100),
        ..Default::default()
    });
    let cx = domain.acquire(0, sink()).expect("a real test adapter");
    let build = |value| move || Ok::<_, RenderError>(value);
    let a = cx
        .shared_resource_revisioned(ResourceKey::new("a", 0), 60, build(1_u32))
        .unwrap();
    let _b = cx
        .shared_resource_revisioned(ResourceKey::new("b", 0), 60, build(2_u32))
        .unwrap();
    // Both are held by callers: the budget bends rather than pulling a
    // resource out from under a frame.
    let stats = cx.cache_stats();
    assert_eq!(stats.entries, 2);
    assert_eq!(stats.evictions, 0);
    assert_eq!(stats.budget_bytes, Some(100));
    assert_eq!(stats.pool_bytes, 0);
    drop(a);
    // "a" is now unreferenced and least recently used; a third entry has to
    // evict it to stay inside the budget.
    let _c = cx
        .shared_resource_revisioned(ResourceKey::new("c", 0), 60, build(3_u32))
        .unwrap();
    let stats = cx.cache_stats();
    assert_eq!(stats.evictions, 1);
    assert_eq!(stats.entries, 2);
    assert!(
        !cx.evict_resource(&ResourceId::new("a"), 0),
        "already evicted"
    );
    assert!(
        cx.evict_resource(&ResourceId::new("b"), 0),
        "a forced evict removes a held entry"
    );
}

#[test]
fn an_invalid_shader_reload_keeps_the_previous_revision() {
    const VALID: &str = "@compute @workgroup_size(1) fn main() {}";
    const INVALID: &str = "this is not valid wgsl";
    let domain = software_domain();
    let errors = Arc::new(AtomicU64::new(0));
    let counted = errors.clone();
    let sink: EventSink = Arc::new(move |event| {
        if matches!(event, RenderEvent::Error(_)) {
            counted.fetch_add(1, Ordering::Relaxed);
        }
    });
    let cx = domain.acquire(0, sink).expect("a real test adapter");
    let id = ResourceId::new("neutral-shader");
    let first = cx
        .shared_resource_revisioned(ResourceKey::new(id.clone(), 0), 1, || {
            cx.create_shader_checked("valid", VALID)
        })
        .unwrap();
    // Invalid WGSL is captured by the validation error scope: the reload is
    // an error and no device-loss recovery starts.
    let failed = cx.reload_resource(id.clone(), 1, 1, || {
        cx.create_shader_checked("invalid", INVALID)
    });
    assert!(failed.is_err());
    assert_eq!(errors.load(Ordering::Relaxed), 1);
    // The previous revision is still the one the cache serves.
    let again = cx
        .shared_resource_revisioned(ResourceKey::new(id.clone(), 0), 1, || {
            cx.create_shader_checked("replacement", INVALID)
        })
        .unwrap();
    assert!(Arc::ptr_eq(&first, &again));
    assert_eq!(cx.next_resource_revision(&id), 1);
    // A valid reload adds the next revision beside the first.
    let second = cx
        .reload_resource(id.clone(), 1, 1, || {
            cx.create_shader_checked("valid reload", VALID)
        })
        .unwrap();
    assert!(!Arc::ptr_eq(&first, &second));
    assert_eq!(cx.next_resource_revision(&id), 2);
}

#[test]
fn an_async_resource_is_built_once_and_becomes_ready() {
    let domain = software_domain();
    let cx = domain.acquire(0, sink()).expect("a real test adapter");
    let key = ResourceKey::new("async", 0);
    let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
    let creations = Arc::new(AtomicU64::new(0));
    let counted = creations.clone();
    let first = cx.shared_resource_async(key.clone(), 4, move || {
        counted.fetch_add(1, Ordering::Relaxed);
        release_rx.recv().expect("the test releases the creation");
        Ok::<_, RenderError>(7_u32)
    });
    assert!(matches!(first, AsyncResource::Pending));
    // A second request while the key is loading waits on the same claim
    // instead of starting a second creation.
    let second = cx.shared_resource_async(key.clone(), 4, || Ok::<_, RenderError>(0_u32));
    assert!(matches!(
        second,
        AsyncResource::Pending | AsyncResource::Ready(_)
    ));
    release_tx.send(()).expect("the creator is waiting");
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        match cx.shared_resource_async(key.clone(), 4, || Ok::<_, RenderError>(0_u32)) {
            AsyncResource::Ready(resource) => {
                assert_eq!(*resource, 7);
                break;
            }
            AsyncResource::Pending => {}
            AsyncResource::Failed(error) => panic!("async creation failed: {error}"),
        }
        assert!(
            std::time::Instant::now() < deadline,
            "async creation timed out"
        );
        std::thread::sleep(Duration::from_millis(2));
    }
    assert_eq!(creations.load(Ordering::Relaxed), 1);
}

#[test]
fn a_failed_async_creation_is_reported_and_not_retried() {
    let domain = software_domain();
    let cx = domain.acquire(0, sink()).expect("a real test adapter");
    let key = ResourceKey::new("async-failure", 0);
    let creations = Arc::new(AtomicU64::new(0));
    let counted = creations.clone();
    let counted_on_poll = creations.clone();
    let first = cx.shared_resource_async(key.clone(), 4, move || {
        counted.fetch_add(1, Ordering::Relaxed);
        Err::<u32, _>(RenderError::invalid("the test creation fails"))
    });
    assert!(matches!(first, AsyncResource::Pending));
    // Every later poll reports the retained failure instead of queueing the
    // same creation again (the async path must be terminal until an explicit
    // invalidation or a revision bump).
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        let poll_count = counted_on_poll.clone();
        match cx.shared_resource_async(key.clone(), 4, move || {
            poll_count.fetch_add(1, Ordering::Relaxed);
            Ok::<_, RenderError>(0_u32)
        }) {
            AsyncResource::Failed(error) => {
                assert_eq!(error.message, "the test creation fails");
                break;
            }
            AsyncResource::Pending => {}
            AsyncResource::Ready(_) => panic!("a failed creation became ready"),
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the async creation never failed"
        );
        std::thread::sleep(Duration::from_millis(2));
    }
    for _ in 0..4 {
        assert!(matches!(
            cx.shared_resource_async(key.clone(), 4, || Ok::<_, RenderError>(0_u32)),
            AsyncResource::Failed(_)
        ));
    }
    assert_eq!(
        creations.load(Ordering::Relaxed),
        1,
        "a retained failure is not retried on every poll"
    );
    // An explicit invalidation is what asks for another attempt.
    let id = key.id.clone();
    assert!(!cx.evict_resource(&id, key.revision), "no entry to evict");
    assert!(matches!(
        cx.shared_resource_async(key, 4, || Ok::<_, RenderError>(0_u32)),
        AsyncResource::Pending
    ));
}

#[test]
fn a_panicking_sync_creation_releases_its_claim() {
    let domain = software_domain();
    let cx = domain.acquire(0, sink()).expect("a real test adapter");
    let key = ResourceKey::new("sync-panic", 0);
    let caught = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        cx.shared_resource_revisioned(key.clone(), 4, || -> Result<u32, RenderError> {
            panic!("a deliberately panicking synchronous creation");
        })
    }));
    assert!(caught.is_err(), "the creation panicked as the test intends");
    // The claim's guard removed the claim while unwinding: the next request
    // builds the resource instead of waiting on a creator that is gone.
    let value = cx
        .shared_resource_revisioned(key, 4, || Ok::<_, RenderError>(5_u32))
        .expect("the next creation succeeds");
    assert_eq!(*value, 5);
}

#[test]
fn a_panicking_async_creation_releases_its_claim_for_the_next_request() {
    let domain = software_domain();
    let cx = domain.acquire(0, sink()).expect("a real test adapter");
    let key = ResourceKey::new("async-panic", 0);
    let (started_tx, started_rx) = std::sync::mpsc::channel();
    let first = cx.shared_resource_async(key.clone(), 4, move || -> Result<u32, RenderError> {
        started_tx.send(()).expect("the test is waiting");
        panic!("a deliberately panicking background creation");
    });
    assert!(matches!(first, AsyncResource::Pending));
    started_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("the creation started");
    // The loader survives the panic and the claim's guard releases it, so
    // a later request builds the resource instead of waiting forever.
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        match cx.shared_resource_async(key.clone(), 4, || Ok::<_, RenderError>(7_u32)) {
            AsyncResource::Ready(resource) => {
                assert_eq!(*resource, 7);
                break;
            }
            // The panicking claim may still be unwinding.
            AsyncResource::Pending => {}
            AsyncResource::Failed(error) => {
                panic!("the released claim was reported as a failure: {error}")
            }
        }
        assert!(
            std::time::Instant::now() < deadline,
            "a panicked creation left its claim blocking later requests"
        );
        std::thread::sleep(Duration::from_millis(2));
    }
}

#[test]
fn a_superseded_generation_discards_its_background_creation() {
    let domain = software_domain();
    let cx = domain.acquire(0, sink()).expect("a real test adapter");
    let (started_tx, started_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
    let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();
    let result = cx.shared_resource_async(ResourceKey::new("late", 0), 4, move || {
        started_tx.send(()).expect("the test is waiting");
        release_rx.recv().expect("the test releases the creation");
        done_tx.send(()).expect("the test is waiting");
        Ok::<_, RenderError>(9_u32)
    });
    assert!(matches!(result, AsyncResource::Pending));
    started_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("the creation started");
    // A new device generation supersedes the context that started it.
    let _next = domain
        .acquire(cx.generation, sink())
        .expect("the next device");
    assert_eq!(domain.current_generation(), 2);
    release_tx.send(()).expect("the creator is waiting");
    done_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("the creation returned");
    // The completion is discarded instead of cached on a dead device.
    std::thread::sleep(Duration::from_millis(20));
    assert_eq!(cx.cache_stats().entries, 0);
}

#[test]
fn cancelling_a_context_discards_its_background_creation() {
    let domain = software_domain();
    let cx = domain.acquire(0, sink()).expect("a real test adapter");
    let (started_tx, started_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
    let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();
    let result = cx.shared_resource_async(ResourceKey::new("cancelled", 0), 4, move || {
        started_tx.send(()).expect("the test is waiting");
        release_rx.recv().expect("the test releases the creation");
        done_tx.send(()).expect("the test is waiting");
        Ok::<_, RenderError>(9_u32)
    });
    assert!(matches!(result, AsyncResource::Pending));
    started_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("the creation started");
    cx.cancel_async();
    release_tx.send(()).expect("the creator is waiting");
    done_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("the creation returned");
    std::thread::sleep(Duration::from_millis(20));
    assert_eq!(cx.cache_stats().entries, 0);
}

#[test]
fn recovery_backoff_doubles_up_to_its_cap() {
    let recovery = RecoveryOptions {
        max_attempts: 6,
        initial_backoff: Duration::from_millis(80),
        max_backoff: Duration::from_millis(300),
    };
    let delays: Vec<_> = (1..=6).map(|attempt| recovery.backoff(attempt)).collect();
    assert_eq!(
        delays,
        [
            Duration::ZERO,
            Duration::from_millis(80),
            Duration::from_millis(160),
            Duration::from_millis(300),
            Duration::from_millis(300),
            Duration::from_millis(300),
        ]
    );
}

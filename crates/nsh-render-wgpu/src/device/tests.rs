use std::{
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use nsh_render_core::{RenderError, SourceCapabilities};

use super::*;
use crate::EventSink;
use crate::capabilities::TargetPreference;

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
    assert_eq!(domain.target_downgrades(), ["msaa-not-implemented"]);
    let domain = WgpuDeviceDomain::new(WgpuOptions::default());
    assert_eq!(domain.capabilities().max_size, domain.options().max_side);
    assert!(domain.target_downgrades().is_empty());
}

/// The domain's frame-source declaration is the platform's standard
/// capability constructor, on every platform: default options grant the
/// standard format and color space, so no `with_*` deviation applies.
#[test]
fn frame_capabilities_match_the_platforms_standard_constructor() {
    let domain = WgpuDeviceDomain::new(WgpuOptions::default());
    #[cfg(target_vendor = "apple")]
    let standard = SourceCapabilities::iosurface();
    #[cfg(target_os = "windows")]
    let standard = SourceCapabilities::shared_texture();
    #[cfg(not(any(target_vendor = "apple", target_os = "windows")))]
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

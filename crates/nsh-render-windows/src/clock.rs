//! One clock thread per device domain, paced on the compositor.

use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use nsh_platform_windows::windows::Win32::Graphics::Dwm::DwmFlush;
use nsh_render_wgpu::WgpuDeviceDomain;

/// How long after the last `draw` the clock keeps ticking.
const IDLE: Duration = Duration::from_millis(500);

/// One device domain's clock: the thread that ticks its workers and the
/// paint signal that gates it.
pub(crate) struct DomainClockDriver {
    /// Set false when the domain's last viewport dropped: the thread exits
    /// on its next turn.
    alive: AtomicBool,
    /// When any viewport of the domain last called `draw`: [`IDLE`] later
    /// the clock stops ticking.
    pub(crate) last_draw: Mutex<Option<Instant>>,
    /// Viewports sharing this clock.
    users: AtomicUsize,
}

/// The clocks of the process, by domain id.
static CLOCKS: OnceLock<Mutex<HashMap<u64, Arc<DomainClockDriver>>>> = OnceLock::new();

/// The clock of `domain`, started on the first viewport that asks.
pub(crate) fn clock_for(domain: &WgpuDeviceDomain) -> Arc<DomainClockDriver> {
    let clocks = CLOCKS.get_or_init(|| Mutex::new(HashMap::new()));
    let mut clocks = clocks.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(shared) = clocks.get(&domain.id()) {
        shared.users.fetch_add(1, Ordering::Relaxed);
        return shared.clone();
    }
    let shared = Arc::new(DomainClockDriver {
        alive: AtomicBool::new(true),
        last_draw: Mutex::new(None),
        users: AtomicUsize::new(1),
    });
    let thread_shared = shared.clone();
    let thread_domain = domain.clone();
    thread::Builder::new()
        .name(format!("nsh-render clock {}", domain.id()))
        .spawn(move || clock_loop(thread_domain, thread_shared))
        .expect("create the render clock thread");
    clocks.insert(domain.id(), shared.clone());
    shared
}

/// Gives back one viewport's share of the clock; the last one stops it.
pub(crate) fn release_clock(domain_id: u64, shared: &Arc<DomainClockDriver>) {
    if shared.users.fetch_sub(1, Ordering::AcqRel) != 1 {
        return;
    }
    let Some(clocks) = CLOCKS.get() else {
        return;
    };
    // Under the lock `clock_for` takes, and only while no viewport
    // took the clock again meanwhile: a viewport made now starts one
    // of its own rather than sharing the one that is stopping.
    let mut clocks = clocks.lock().unwrap_or_else(|e| e.into_inner());
    if shared.users.load(Ordering::Acquire) == 0 {
        clocks.remove(&domain_id);
        shared.alive.store(false, Ordering::Release);
    }
}

/// Drives the domain's clock: paces on the compositor and ticks every
/// worker while a viewport of the domain paints.
fn clock_loop(domain: WgpuDeviceDomain, shared: Arc<DomainClockDriver>) {
    let start = Instant::now();
    let mut previous = 0.0_f64;
    while shared.alive.load(Ordering::Acquire) {
        // SAFETY: `DwmFlush` takes no arguments and only waits for the
        // compositor's next frame; without a compositor (a locked or
        // session-0 desktop) it fails at once and the fallback paces a
        // frame at 60 Hz.
        if unsafe { DwmFlush() }.is_err() {
            thread::sleep(Duration::from_secs_f64(1.0 / 60.0));
        }
        let now = start.elapsed().as_secs_f64();
        let interval = now - previous;
        previous = now;
        let painting = shared
            .last_draw
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_some_and(|at| at.elapsed() < IDLE);
        if painting {
            domain.tick(now, interval);
        }
    }
}

//! A shared GTK thread for tests that need a display.
//!
//! GTK keeps the first thread that initializes it as its main thread, and
//! Rust's test harness runs tests on arbitrary worker threads. Every GTK
//! test therefore runs its work on one dedicated thread; without a display
//! (`DISPLAY`/`WAYLAND_DISPLAY` unset, or no server) the jobs return `None`
//! and the test skips itself rather than failing headlessly. A display
//! variable that is set but cannot initialize GTK is a test failure, never a
//! silent skip. CI runs the suite under `xvfb-run -a`.

use std::sync::{Mutex, OnceLock, mpsc};
use std::thread;

use nsh_platform_linux::gtk4::{self as gtk, glib};

type Job = Box<dyn FnOnce() + Send>;

enum Init {
    Ready,
    Skipped,
    Failed(String),
}

static JOBS: OnceLock<Option<Mutex<mpsc::Sender<Job>>>> = OnceLock::new();

/// Runs `f` on the tests' GTK thread and returns its result, or `None` when
/// GTK could not initialize because no display is configured.
pub(crate) fn run<R: Send + 'static>(f: impl FnOnce() -> R + Send + 'static) -> Option<R> {
    let sender = JOBS.get_or_init(|| {
        let (jobs_tx, jobs_rx) = mpsc::channel::<Job>();
        let (ready_tx, ready_rx) = mpsc::channel::<Init>();
        thread::Builder::new()
            .name("nsh-render-linux-gtk-test".into())
            .spawn(move || {
                gtk::gdk::set_allowed_backends("x11,wayland");
                if let Err(error) = gtk::init() {
                    let display_configured = std::env::var_os("DISPLAY")
                        .is_some_and(|display| !display.is_empty())
                        || std::env::var_os("WAYLAND_DISPLAY")
                            .is_some_and(|display| !display.is_empty());
                    let init = if display_configured {
                        Init::Failed(format!(
                            "GTK initialization failed while DISPLAY or WAYLAND_DISPLAY is set: \
                             {error}"
                        ))
                    } else {
                        Init::Skipped
                    };
                    let _ = ready_tx.send(init);
                    return;
                }
                let _ = ready_tx.send(Init::Ready);
                for job in jobs_rx {
                    job();
                    // Drain callbacks a test left queued on the main context
                    // before another test runs on this shared thread.
                    let context = glib::MainContext::default();
                    while context.pending() {
                        let _ = context.iteration(false);
                    }
                }
            })
            .ok()?;
        match ready_rx.recv().ok()? {
            Init::Ready => Some(Mutex::new(jobs_tx)),
            Init::Skipped => None,
            Init::Failed(message) => panic!("{message}"),
        }
    });
    let sender = sender.as_ref()?;
    let (result_tx, result_rx) = mpsc::channel();
    let job: Job = Box::new(move || {
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(f));
        let _ = result_tx.send(result);
    });
    sender
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .send(job)
        .ok()?;
    match result_rx.recv().ok()? {
        Ok(value) => Some(value),
        Err(payload) => {
            let message = payload
                .downcast_ref::<&str>()
                .map(|message| (*message).to_owned())
                .or_else(|| payload.downcast_ref::<String>().cloned())
                .unwrap_or_else(|| "GTK test panicked".into());
            panic!("GTK test thread panicked: {message}");
        }
    }
}

//! A shared GTK thread for tests that need an X11 display.
//!
//! GTK keeps the first thread that initializes it as its main thread, and
//! Rust's test harness runs tests on arbitrary worker threads. Every GTK
//! test therefore runs its work on one dedicated thread; without a display
//! (`DISPLAY` unset, or no X11 server) the jobs return `None` and the test
//! skips itself rather than failing headlessly. CI runs the suite under
//! `xvfb-run -a`.

use std::sync::{Mutex, OnceLock, mpsc};
use std::thread;

use nsh_platform_linux::gtk4 as gtk;

type Job = Box<dyn FnOnce() + Send>;

static JOBS: OnceLock<Option<Mutex<mpsc::Sender<Job>>>> = OnceLock::new();

/// Runs `f` on the tests' GTK thread and returns its result, or `None` when
/// GTK could not initialize (no display).
pub(crate) fn run<R: Send + 'static>(f: impl FnOnce() -> R + Send + 'static) -> Option<R> {
    let sender = JOBS.get_or_init(|| {
        gtk::gdk::set_allowed_backends("x11");
        let (jobs_tx, jobs_rx) = mpsc::channel::<Job>();
        let (ready_tx, ready_rx) = mpsc::channel::<bool>();
        thread::Builder::new()
            .name("nsh-render-linux-gtk-test".into())
            .spawn(move || {
                let initialized = gtk::init().is_ok();
                let _ = ready_tx.send(initialized);
                if initialized {
                    for job in jobs_rx {
                        job();
                    }
                }
            })
            .ok()?;
        ready_rx
            .recv()
            .unwrap_or(false)
            .then(|| Mutex::new(jobs_tx))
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

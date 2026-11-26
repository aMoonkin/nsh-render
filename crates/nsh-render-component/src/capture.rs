//! The capture environment variables, parsed once per component.

use std::path::{Path, PathBuf};

/// The PNG path the host writes a presented frame to.
pub const CAPTURE_ENV: &str = "NSH_RENDER_CAPTURE";
/// The frame serial the capture waits for (`NSH_RENDER_CAPTURE_AFTER`).
pub const CAPTURE_AFTER_ENV: &str = "NSH_RENDER_CAPTURE_AFTER";
/// The serial a capture waits for when `NSH_RENDER_CAPTURE_AFTER` is absent.
pub const DEFAULT_CAPTURE_AFTER: u64 = 8;

/// One capture request: where to write, and from which presented frame on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CaptureRequest {
    path: PathBuf,
    after_serial: u64,
}

impl CaptureRequest {
    /// Parses the capture configuration. `None` when no capture was asked
    /// for; a malformed `NSH_RENDER_CAPTURE_AFTER` falls back to the
    /// default.
    pub fn from_env() -> Option<Self> {
        Self::from_values(
            std::env::var_os(CAPTURE_ENV),
            std::env::var_os(CAPTURE_AFTER_ENV),
        )
    }

    /// The parsing behind [`Self::from_env`], separated so it is testable
    /// without touching the process environment.
    pub fn from_values(
        path: Option<std::ffi::OsString>,
        after: Option<std::ffi::OsString>,
    ) -> Option<Self> {
        let path = PathBuf::from(path?);
        let after_serial = after
            .and_then(|after| after.to_str().map(str::to_owned))
            .and_then(|after| after.parse::<u64>().ok())
            .filter(|after| *after >= 1)
            .unwrap_or(DEFAULT_CAPTURE_AFTER);
        Some(Self { path, after_serial })
    }

    /// The PNG path.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The frame serial the capture waits for.
    pub fn after_serial(&self) -> u64 {
        self.after_serial
    }

    /// Whether `serial` is the first frame the capture may use.
    pub fn wants(&self, serial: u64) -> bool {
        serial >= self.after_serial
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn os(value: &str) -> std::ffi::OsString {
        value.into()
    }

    #[test]
    fn no_capture_path_means_no_request() {
        assert_eq!(CaptureRequest::from_values(None, Some(os("4"))), None);
    }

    #[test]
    fn the_default_serial_is_eight_and_malformed_values_fall_back() {
        let request = CaptureRequest::from_values(Some(os("/tmp/frame.png")), None).unwrap();
        assert_eq!(request.path(), Path::new("/tmp/frame.png"));
        assert_eq!(request.after_serial(), DEFAULT_CAPTURE_AFTER);
        for after in [os("0"), os("later"), os("")] {
            let request =
                CaptureRequest::from_values(Some(os("/tmp/frame.png")), Some(after)).unwrap();
            assert_eq!(request.after_serial(), DEFAULT_CAPTURE_AFTER);
        }
    }

    #[test]
    fn an_explicit_serial_is_honored() {
        let request =
            CaptureRequest::from_values(Some(os("/tmp/frame.png")), Some(os("240"))).unwrap();
        assert_eq!(request.after_serial(), 240);
        assert!(!request.wants(239));
        assert!(request.wants(240));
        assert!(request.wants(241));
    }
}

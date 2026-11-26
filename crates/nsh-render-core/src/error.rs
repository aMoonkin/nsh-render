//! The render error type with stable, machine-readable codes.

use std::fmt;

use crate::protocol::codes;

/// A render error with a stable machine-readable code.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RenderError {
    /// A stable error code.
    pub code: &'static str,
    /// Human-readable diagnostic context.
    pub message: String,
}

impl RenderError {
    /// Creates an error.
    pub fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }

    /// Creates a capability error.
    pub fn unavailable(message: impl Into<String>) -> Self {
        Self::new(codes::FEATURE_UNAVAILABLE, message)
    }

    /// Creates an invalid-operation error.
    pub fn invalid(message: impl Into<String>) -> Self {
        Self::new(codes::INVALID_OPERATION, message)
    }
}

impl fmt::Display for RenderError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.code, self.message)
    }
}

impl std::error::Error for RenderError {}

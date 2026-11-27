//! Requests to read a rectangle of texels back from a rendered texture.

use nsh_render_core::PhysicalSize;

/// The largest payload one readback request may ask for, in bytes
/// (`size.width * size.height * bytes_per_texel`). Larger requests are
/// rejected with `ERR_NSH_RENDER_READBACK_TOO_LARGE`.
pub const MAX_READBACK_BYTES: u32 = 64 * 1024;

/// A request to read back a rectangle of texels from a render texture.
///
/// The framework only moves bytes: which object a texel belongs to is the
/// application's business. The copy is recorded into the same submission as
/// the frame that carries the request, so the delivered bytes are exactly
/// what that frame contained; delivery follows asynchronously, one to three
/// frames later, with no sub-frame promise.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReadbackRequest {
    /// A caller-chosen identifier, echoed back unchanged in the result.
    pub request: u64,
    /// The rectangle's top-left texel in the source texture.
    pub origin: [u32; 2],
    /// The rectangle's extent in texels. Must not be empty.
    pub size: PhysicalSize,
}

/// The delivered result of a [`ReadbackRequest`].
#[derive(Debug, Clone)]
pub struct ReadbackResult {
    /// The request identifier, echoed unchanged.
    pub request: u64,
    /// The device generation of the frame the request was recorded in.
    pub generation: u64,
    /// The serial of the frame the request was recorded in.
    pub serial: u64,
    /// The rectangle's top-left texel in the source texture.
    pub origin: [u32; 2],
    /// The rectangle's extent in texels.
    pub size: PhysicalSize,
    /// The byte count of one texel in `bytes`.
    pub bytes_per_texel: u32,
    /// The rectangle's texels, tightly packed with no row-alignment
    /// padding, rows ordered top to bottom.
    pub bytes: Vec<u8>,
}

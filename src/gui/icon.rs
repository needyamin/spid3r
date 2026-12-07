//! GUI icon bridge: re-exports the pure-Rust icon codec from [`crate::icon`]
//! and adds the `tao::window::Icon` adapter.

pub use crate::icon::*;

/// Decode `.png` or `.ico` bytes into a `tao::window::Icon`.
pub fn load_tao_icon(bytes: &[u8]) -> Result<tao::window::Icon, String> {
    let (rgba, w, h) = decode_icon_bytes(bytes)?;
    tao::window::Icon::from_rgba(rgba, w, h).map_err(|e| format!("invalid icon pixels: {e}"))
}

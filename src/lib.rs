//! SunnyStamp: stamp a signature watermark into the bottom-right corner of photos.
//!
//! JPEGs take a lossless fast path: only the 8x8 DCT blocks under the signature are
//! decoded, blended and re-encoded; every other block is copied bit-for-bit.

pub mod batch;
pub mod config;
pub mod dct;
pub mod exif;
pub mod generic;
pub mod gui;
pub mod jpeg;
pub mod maker;
pub mod maker_ui;
pub mod preview;
pub mod region;
pub mod splice;
pub mod settings;
pub mod wm;

pub use settings::{ColorMode, Settings};
pub use wm::{Ink, Watermarks};

/// Marker written into stamped JPEGs (COM segment) so re-runs skip them.
pub const STAMP_TAG: &[u8] = b"SunnyStamp";

/// True if a JPEG comment marks the file as already stamped (current or pre-rename tag).
pub fn is_stamp_comment(data: &[u8]) -> bool {
    [STAMP_TAG, b"SigStamp".as_slice()].iter().any(|t| data.windows(t.len()).any(|w| w == *t))
}
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

#![no_main]

//! Image decoding fuzz target.
//!
//! Invariants: never panic on arbitrary input. Inputs above the
//! 64 KiB byte cap are ignored. `ResourceLimits` caps decoded
//! output at 1M pixels (4 MiB RGBA), so a forged image header
//! cannot force an allocation proportional to attacker-chosen
//! dimensions. Unsupported formats and decode errors are expected
//! outcomes, not bugs.

use browser_core::ResourceLimits;
use browser_net::{ImageCrateDecoder, ImageDecoder};
use libfuzzer_sys::fuzz_target;

const MAX_INPUT_BYTES: usize = 65_536;
const MAX_IMAGE_PIXELS: u64 = 1_048_576;

fuzz_target!(|data: &[u8]| {
    if data.is_empty() || data.len() > MAX_INPUT_BYTES {
        return;
    }
    let limits = ResourceLimits {
        max_image_pixels: MAX_IMAGE_PIXELS,
        ..Default::default()
    };
    let _ = ImageCrateDecoder::new().decode(data, &limits);
});

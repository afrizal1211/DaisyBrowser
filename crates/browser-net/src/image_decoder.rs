//! Image decoding via the `image` crate with pre-allocation guards.
//!
//! Dimensions are read from the image header and checked against
//! [`ResourceLimits::max_image_pixels`] BEFORE any RGBA buffer is
//! allocated, so a forged "image bomb" header cannot force a huge
//! allocation.

use browser_core::{DecodedImage, ResourceLimits};

use super::{ImageDecoder, NetError};

/// Validates header dimensions against `limits` without decoding.
pub(crate) fn check_dimensions(
    width: u32,
    height: u32,
    limits: &ResourceLimits,
) -> Result<(), NetError> {
    if width == 0 || height == 0 {
        return Err(NetError::UnsupportedFormat("zero dimension".to_owned()));
    }
    let pixels = u64::from(width).saturating_mul(u64::from(height));
    if pixels > limits.max_image_pixels {
        return Err(NetError::UnsupportedFormat(format!(
            "image dimensions {width}x{height} exceed max_image_pixels"
        )));
    }
    Ok(())
}

/// [`ImageDecoder`] backed by the `image` crate (png/jpeg/webp/gif).
#[derive(Clone, Copy, Debug, Default)]
pub struct ImageCrateDecoder;

impl ImageCrateDecoder {
    /// Creates a decoder (stateless).
    #[must_use]
    pub const fn new() -> Self {
        Self
    }

    fn header_dimensions(bytes: &[u8]) -> Result<(u32, u32), NetError> {
        let reader = image::ImageReader::new(std::io::Cursor::new(bytes))
            .with_guessed_format()
            .map_err(|err| {
                NetError::UnsupportedFormat(format!("cannot detect image format: {err}"))
            })?;
        reader
            .into_dimensions()
            .map_err(|err| NetError::UnsupportedFormat(format!("invalid image header: {err}")))
    }

    fn decode_full(bytes: &[u8]) -> Result<image::DynamicImage, NetError> {
        let reader = image::ImageReader::new(std::io::Cursor::new(bytes))
            .with_guessed_format()
            .map_err(|err| {
                NetError::UnsupportedFormat(format!("cannot detect image format: {err}"))
            })?;
        reader
            .decode()
            .map_err(|err| NetError::UnsupportedFormat(format!("image decode failed: {err}")))
    }
}

impl ImageDecoder for ImageCrateDecoder {
    fn decode(&self, bytes: &[u8], limits: &ResourceLimits) -> Result<DecodedImage, NetError> {
        // Guard first: header dimensions vs. pixel cap, no allocation yet.
        let (width, height) = Self::header_dimensions(bytes)?;
        check_dimensions(width, height, limits)?;

        let decoded = Self::decode_full(bytes)?;
        let (actual_width, actual_height) = (decoded.width(), decoded.height());
        check_dimensions(actual_width, actual_height, limits)?;

        let image = DecodedImage {
            width: actual_width,
            height: actual_height,
            rgba: decoded.to_rgba8().into_raw(),
        };
        image.validate(limits).map_err(|err| {
            NetError::UnsupportedFormat(format!("decoded image failed validation: {err}"))
        })?;
        Ok(image)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dimension_guard_rejects_bombs() {
        let limits = ResourceLimits::default();
        assert!(check_dimensions(100_000, 100_000, &limits).is_err());
        assert!(check_dimensions(0, 10, &limits).is_err());
        assert!(check_dimensions(2, 2, &limits).is_ok());
        let tight = ResourceLimits {
            max_image_pixels: 4,
            ..ResourceLimits::default()
        };
        assert!(check_dimensions(3, 2, &tight).is_err());
    }

    fn encode_png(width: u32, height: u32) -> Option<Vec<u8>> {
        let image = image::DynamicImage::new_rgba8(width, height);
        let mut bytes: Vec<u8> = Vec::new();
        let mut cursor = std::io::Cursor::new(&mut bytes);
        image.write_to(&mut cursor, image::ImageFormat::Png).ok()?;
        Some(bytes)
    }

    #[test]
    fn decodes_small_png_roundtrip() {
        let Some(png) = encode_png(2, 1) else {
            return;
        };
        let decoder = ImageCrateDecoder::new();
        let result = decoder.decode(&png, &ResourceLimits::default());
        assert!(result.is_ok());
        if let Ok(decoded) = result {
            assert_eq!(decoded.width, 2);
            assert_eq!(decoded.height, 1);
            assert_eq!(decoded.rgba.len(), 8);
        }
    }

    #[test]
    fn forged_huge_dimensions_rejected() {
        let Some(mut png) = encode_png(2, 2) else {
            return;
        };
        // PNG IHDR: width at bytes 16..20, height at 20..24 (big-endian).
        if png.len() < 24 {
            return;
        }
        png[16..20].copy_from_slice(&100_000u32.to_be_bytes());
        png[20..24].copy_from_slice(&100_000u32.to_be_bytes());
        let decoder = ImageCrateDecoder::new();
        // Either the header-dimension guard or PNG CRC validation rejects
        // it; crucially no huge RGBA buffer is allocated either way.
        assert!(decoder.decode(&png, &ResourceLimits::default()).is_err());
    }
}

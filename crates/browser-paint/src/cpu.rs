//! `tiny-skia` CPU rasterizer (Fase 4).
//!
//! `RoundedRect` commands draw via `tiny-skia` paths. `TextRun`
//! commands draw with `fontdue` glyph coverage when a font has been
//! installed with [`CpuRenderer::set_font`] or
//! [`CpuRenderer::load_system_font`]; without a font they are a
//! documented no-op. `Image` commands draw a registered
//! [`browser_core::DecodedImage`] (see [`CpuRenderer::register_image`])
//! with nearest-neighbor sampling; unregistered or invalid resources
//! are skipped. Clips are applied with full-surface alpha masks (one
//! mask allocation per `PushClip`).
//!
//! Rendering draws on top of the caller's pixmap; the pixmap is not
//! cleared first.

use crate::{DisplayCommand, DisplayList, FrameStatus, PaintError};
use browser_core::{DecodedImage, ResourceId};
use std::collections::BTreeMap;

/// System font candidates tried by [`CpuRenderer::load_system_font`],
/// in order.
const FONT_CANDIDATES: &[&str] = &[
    "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf",
    "/usr/share/fonts/liberation-sans-fonts/LiberationSans-Regular.ttf",
    "/usr/share/fonts/liberation-sans-fonts/LiberationSans-Regular.otf",
    "/usr/share/fonts/google-noto-vf/NotoSans-Regular.ttf",
    "/usr/share/fonts/abattis-cantarell-fonts/Cantarell-Regular.otf",
    "/usr/share/fonts/adwaita-mono-fonts/AdwaitaMono-Regular.ttf",
    "/usr/share/fonts/dejavu/DejaVuSans.ttf",
    "/Library/Fonts/Arial.ttf",
    "C:\\Windows\\Fonts\\arial.ttf",
];

/// CPU renderer that rasterizes a [`DisplayList`] into a
/// `tiny_skia::Pixmap` of a fixed size.
///
/// The optional `fontdue` font lives inside this crate: callers install
/// it with [`CpuRenderer::set_font`] or
/// [`CpuRenderer::load_system_font`] and do not need a direct
/// `fontdue` dependency. Registered images are keyed by
/// [`ResourceId`].
/// Maximum total bytes held by the registered-image registry.
const MAX_REGISTERED_IMAGE_BYTES: usize = 256 * 1024 * 1024;

#[derive(Clone, Debug)]
pub struct CpuRenderer {
    width: u32,
    height: u32,
    font: Option<fontdue::Font>,
    images: BTreeMap<ResourceId, DecodedImage>,
    images_bytes: usize,
}

impl CpuRenderer {
    /// Creates a renderer for a `width` x `height` target.
    ///
    /// # Errors
    ///
    /// Returns [`PaintError::InvalidSize`] when either dimension is zero.
    pub fn new(width: u32, height: u32) -> Result<Self, PaintError> {
        if width == 0 || height == 0 {
            return Err(PaintError::InvalidSize { width, height });
        }
        Ok(Self {
            width,
            height,
            font: None,
            images: BTreeMap::new(),
            images_bytes: 0,
        })
    }

    /// Renderer target width in pixels.
    #[must_use]
    pub fn width(&self) -> u32 {
        self.width
    }

    /// Renderer target height in pixels.
    #[must_use]
    pub fn height(&self) -> u32 {
        self.height
    }

    /// Installs the font used for subsequent `TextRun` commands.
    pub fn set_font(&mut self, font: fontdue::Font) {
        self.font = Some(font);
    }

    /// Loads the first readable system font from a fixed candidate list.
    ///
    /// Tries each path in [`FONT_CANDIDATES`] order: the file must be
    /// readable and parseable by `fontdue`. On success the font is
    /// stored and `true` is returned. When no candidate works, any
    /// previously installed font is kept and `false` is returned;
    /// `TextRun` commands remain no-ops while no font is installed.
    #[must_use]
    pub fn load_system_font(&mut self) -> bool {
        for path in FONT_CANDIDATES {
            let Ok(bytes) = std::fs::read(path) else {
                continue;
            };
            if let Ok(font) = fontdue::Font::from_bytes(bytes, fontdue::FontSettings::default()) {
                self.font = Some(font);
                return true;
            }
        }
        false
    }

    /// Registers a decoded image for later `Image` commands.
    ///
    /// No validation happens here; rendering skips images whose
    /// dimensions do not match their RGBA buffer.
    pub fn register_image(&mut self, resource: ResourceId, image: DecodedImage) {
        // Validate dimensions/buffer and enforce a total registry byte
        // budget so crafted inputs cannot accumulate unbounded memory.
        if image.width == 0 || image.height == 0 {
            return;
        }
        let wanted = (image.width as usize)
            .checked_mul(image.height as usize)
            .and_then(|pixels| pixels.checked_mul(4));
        if wanted != Some(image.rgba.len()) {
            return;
        }
        let new_bytes = image.rgba.len();
        let old_bytes = self
            .images
            .get(&resource)
            .map(|old| old.rgba.len())
            .unwrap_or(0);
        let prospective = self
            .images_bytes
            .checked_sub(old_bytes)
            .and_then(|remaining| remaining.checked_add(new_bytes));
        if let Some(total) = prospective {
            if total <= MAX_REGISTERED_IMAGE_BYTES {
                self.images_bytes = total;
                self.images.insert(resource, image);
            }
        }
    }

    /// Number of registered images.
    #[must_use]
    pub fn image_count(&self) -> usize {
        self.images.len()
    }

    /// Rasterizes `list` into `pixmap`.
    ///
    /// # Errors
    ///
    /// Returns [`PaintError::InvalidSize`] when the pixmap size differs
    /// from this renderer's size, and [`PaintError::Resource`] when a
    /// clip mask cannot be allocated. Empty, zero-size, and non-finite
    /// rects are skipped command by command.
    // Wildcard arm kept deliberately: `DisplayCommand` is
    // `#[non_exhaustive]`, so future variants land in `_`.
    #[allow(unreachable_patterns)]
    pub fn render(
        &self,
        list: &DisplayList,
        pixmap: &mut tiny_skia::Pixmap,
    ) -> Result<FrameStatus, PaintError> {
        if pixmap.width() != self.width || pixmap.height() != self.height {
            return Err(PaintError::InvalidSize {
                width: pixmap.width(),
                height: pixmap.height(),
            });
        }

        let mut clip_stack: Vec<browser_core::Rect> = Vec::new();
        let mut clip_mask_cache: Option<tiny_skia::Mask> = None;

        for command in list.commands() {
            match command {
                DisplayCommand::RoundedRect {
                    rect,
                    radius,
                    color,
                } => {
                    if rect.is_empty() || !rect_is_finite(rect) || !radius.is_finite() {
                        continue;
                    }
                    let Some(path) = rounded_rect_path(rect, *radius) else {
                        continue;
                    };
                    let mut paint = tiny_skia::Paint::default();
                    paint.set_color(tiny_skia::Color::from_rgba8(
                        color.r, color.g, color.b, color.a,
                    ));
                    pixmap.fill_path(
                        &path,
                        &paint,
                        tiny_skia::FillRule::Winding,
                        tiny_skia::Transform::identity(),
                        clip_mask_cache.as_ref(),
                    );
                }
                DisplayCommand::PushClip { rect } => {
                    // Fold clips to a single intersection rect (like the
                    // GPU scissor stack): at most one mask allocation is
                    // retained regardless of nesting depth.
                    let folded = match clip_stack.last() {
                        Some(parent) => parent.intersect(rect),
                        None => *rect,
                    };
                    clip_stack.push(folded);
                    clip_mask_cache = match clip_stack.last() {
                        Some(current) => {
                            Some(clip_mask(current, self.width, self.height).ok_or_else(|| {
                                PaintError::Resource("clip mask allocation failed".to_string())
                            })?)
                        }
                        None => None,
                    };
                }
                DisplayCommand::PopClip => {
                    // An unbalanced pop is ignored.
                    clip_stack.pop();
                    clip_mask_cache = match clip_stack.last() {
                        Some(current) => {
                            Some(clip_mask(current, self.width, self.height).ok_or_else(|| {
                                PaintError::Resource("clip mask allocation failed".to_string())
                            })?)
                        }
                        None => None,
                    };
                }
                DisplayCommand::TextRun {
                    x,
                    y,
                    text,
                    color,
                    font_size,
                } => {
                    // Without a font, text is a documented no-op.
                    if let Some(font) = &self.font {
                        draw_text_run(
                            pixmap,
                            font,
                            *x,
                            *y,
                            text,
                            color,
                            *font_size,
                            clip_stack.last(),
                        );
                    }
                }
                DisplayCommand::Image {
                    dest,
                    resource,
                    opacity,
                } => {
                    if let Some(image) = self.images.get(resource) {
                        draw_image(pixmap, image, dest, *opacity, clip_stack.last());
                    }
                }
                _ => {}
            }
        }

        Ok(FrameStatus::Presented)
    }

    /// Renders `list` into a freshly allocated owned pixmap of this
    /// renderer's size (presenter convenience; avoids callers naming
    /// `tiny_skia` types).
    ///
    /// # Errors
    ///
    /// Returns [`PaintError::InvalidSize`] when allocation fails for
    /// this renderer's (already validated) size, or whatever
    /// [`Self::render`] returns.
    pub fn render_to_owned_pixmap(
        &self,
        list: &DisplayList,
    ) -> Result<tiny_skia::Pixmap, PaintError> {
        let mut pixmap =
            tiny_skia::Pixmap::new(self.width, self.height).ok_or(PaintError::InvalidSize {
                width: self.width,
                height: self.height,
            })?;
        self.render(list, &mut pixmap)?;
        Ok(pixmap)
    }

    /// Resizes the renderer, preserving the loaded font and the
    /// registered image registry.
    ///
    /// # Errors
    ///
    /// Returns [`PaintError::InvalidSize`] for a zero dimension.
    pub fn resize(&mut self, width: u32, height: u32) -> Result<(), PaintError> {
        if width == 0 || height == 0 {
            return Err(PaintError::InvalidSize { width, height });
        }
        self.width = width;
        self.height = height;
        Ok(())
    }
}

fn rect_is_finite(rect: &browser_core::Rect) -> bool {
    rect.x.is_finite() && rect.y.is_finite() && rect.width.is_finite() && rect.height.is_finite()
}

/// Returns true when `clip` allows the pixel at (`x`, `y`), tested at
/// the pixel center. A missing clip allows every pixel; a non-finite
/// clip rect rejects every pixel.
fn clip_allows(clip: Option<&browser_core::Rect>, x: u32, y: u32) -> bool {
    let Some(rect) = clip else {
        return true;
    };
    if !rect_is_finite(rect) {
        return false;
    }
    let cx = x as f32 + 0.5;
    let cy = y as f32 + 0.5;
    cx >= rect.x && cx < rect.right() && cy >= rect.y && cy < rect.bottom()
}

/// Widens a `usize` to `i64`, saturating at `i64::MAX`.
fn wide_usize(value: usize) -> i64 {
    i64::try_from(value).unwrap_or(i64::MAX)
}

/// Widens a non-negative `i64` difference to `u64`; negative reads as zero.
fn wide_diff(value: i64) -> u64 {
    u64::try_from(value).unwrap_or_default()
}

/// Blends a premultiplied source pixel over the premultiplied
/// destination pixel stored in `dst` (RGBA bytes, length at least 4).
///
/// `src_r`/`src_g`/`src_b` are already premultiplied by `src_a`.
fn blend_over(dst: &mut [u8], src_r: u32, src_g: u32, src_b: u32, src_a: u32) {
    let src_a = src_a.min(255);
    let inv = 255 - src_a;
    let (Some(&dst_r), Some(&dst_g), Some(&dst_b), Some(&dst_a)) =
        (dst.first(), dst.get(1), dst.get(2), dst.get(3))
    else {
        return;
    };
    let out = |src: u32, dst: u8| -> u8 {
        let value = src + u32::from(dst) * inv / 255;
        value.min(255) as u8
    };
    if let Some(slot) = dst.get_mut(0) {
        *slot = out(src_r, dst_r);
    }
    if let Some(slot) = dst.get_mut(1) {
        *slot = out(src_g, dst_g);
    }
    if let Some(slot) = dst.get_mut(2) {
        *slot = out(src_b, dst_b);
    }
    if let Some(slot) = dst.get_mut(3) {
        *slot = out(src_a, dst_a);
    }
}

/// Draws one `TextRun` with `fontdue` coverage blending.
///
/// `fontdue` metrics use y-up offsets from the glyph origin:
/// `xmin` is the offset of the bitmap left edge from the origin x,
/// and `ymin` is the offset of the bitmap bottom edge from the
/// baseline. The bitmap top edge in top-left-origin pixmap
/// coordinates is therefore `baseline_y - ymin - height`.
#[allow(clippy::too_many_arguments)]
fn draw_text_run(
    pixmap: &mut tiny_skia::Pixmap,
    font: &fontdue::Font,
    x: f32,
    y: f32,
    text: &str,
    color: &browser_core::Color,
    font_size: f32,
    clip: Option<&browser_core::Rect>,
) {
    if !x.is_finite() || !y.is_finite() || !font_size.is_finite() || font_size <= 0.0 {
        return;
    }
    // Cap rasterization size: fontdue allocates w*h per glyph, so an
    // unbounded CSS font-size could force a huge allocation.
    let font_size = font_size.min(512.0);
    let pixmap_width = i64::from(pixmap.width());
    let pixmap_height = i64::from(pixmap.height());
    let mut cursor_x = x;
    let mut baseline_y = y;
    for character in text.chars() {
        if character == '\n' {
            cursor_x = x;
            baseline_y += font_size * 1.25;
            continue;
        }
        if character == '\r' {
            continue;
        }
        let (metrics, coverage) = font.rasterize(character, font_size);
        let glyph_x = i64::from((cursor_x + metrics.xmin as f32).round() as i32);
        let glyph_top =
            i64::from((baseline_y - metrics.ymin as f32 - metrics.height as f32).round() as i32);
        for row in 0..metrics.height {
            let Some(pixel_y) = glyph_top.checked_add(wide_usize(row)) else {
                continue;
            };
            if pixel_y < 0 || pixel_y >= pixmap_height {
                continue;
            }
            for column in 0..metrics.width {
                let Some(pixel_x) = glyph_x.checked_add(wide_usize(column)) else {
                    continue;
                };
                if pixel_x < 0 || pixel_x >= pixmap_width {
                    continue;
                }
                let Some(coverage_index) = row
                    .checked_mul(metrics.width)
                    .and_then(|base| base.checked_add(column))
                else {
                    continue;
                };
                let Some(&coverage_value) = coverage.get(coverage_index) else {
                    continue;
                };
                if coverage_value == 0 {
                    continue;
                }
                let (Ok(px), Ok(py)) = (u32::try_from(pixel_x), u32::try_from(pixel_y)) else {
                    continue;
                };
                if !clip_allows(clip, px, py) {
                    continue;
                }
                let src_a = u32::from(coverage_value) * u32::from(color.a) / 255;
                if src_a == 0 {
                    continue;
                }
                let Some(index) = (py as usize)
                    .checked_mul(pixmap.width() as usize)
                    .and_then(|row_start| row_start.checked_add(px as usize))
                    .and_then(|pixel| pixel.checked_mul(4))
                else {
                    continue;
                };
                let Some(end) = index.checked_add(4) else {
                    continue;
                };
                let Some(dst) = pixmap.data_mut().get_mut(index..end) else {
                    continue;
                };
                blend_over(
                    dst,
                    u32::from(color.r) * src_a / 255,
                    u32::from(color.g) * src_a / 255,
                    u32::from(color.b) * src_a / 255,
                    src_a,
                );
            }
        }
        if metrics.advance_width.is_finite() {
            cursor_x += metrics.advance_width;
        }
    }
}

/// Draws one registered image into `dest` with nearest-neighbor
/// sampling and premultiplied blending.
///
/// Invalid images (zero size, RGBA length mismatch), non-finite or
/// empty destinations, and non-finite opacity silently skip the
/// command. Destination bounds are rounded and clamped to the
/// pixmap before sampling; sampling uses those clamped bounds.
fn draw_image(
    pixmap: &mut tiny_skia::Pixmap,
    image: &DecodedImage,
    dest: &browser_core::Rect,
    opacity: f32,
    clip: Option<&browser_core::Rect>,
) {
    if image.width == 0 || image.height == 0 || dest.is_empty() || !rect_is_finite(dest) {
        return;
    }
    if !opacity.is_finite() {
        return;
    }
    let wanted_len = (image.width as usize)
        .checked_mul(image.height as usize)
        .and_then(|pixels| pixels.checked_mul(4));
    if wanted_len != Some(image.rgba.len()) {
        return;
    }
    let pixmap_w = i64::from(pixmap.width());
    let pixmap_h = i64::from(pixmap.height());
    // Sample from the UNCLAMPED dest origin/span so partially
    // off-screen images are cropped, not resampled into the strip.
    let unclamped_x0 = dest.x.round() as i64;
    let unclamped_y0 = dest.y.round() as i64;
    let unclamped_x1 = dest.right().round() as i64;
    let unclamped_y1 = dest.bottom().round() as i64;
    let x0 = unclamped_x0.clamp(0, pixmap_w);
    let y0 = unclamped_y0.clamp(0, pixmap_h);
    let x1 = unclamped_x1.clamp(0, pixmap_w);
    let y1 = unclamped_y1.clamp(0, pixmap_h);
    if x1 <= x0 || y1 <= y0 {
        return;
    }
    let span_x = wide_diff(unclamped_x1 - unclamped_x0);
    let span_y = wide_diff(unclamped_y1 - unclamped_y0);
    if span_x == 0 || span_y == 0 {
        return;
    }
    let opacity255 = (opacity.clamp(0.0, 1.0) * 255.0).round() as u32;
    if opacity255 == 0 {
        return;
    }
    let src_w = u64::from(image.width);
    let src_h = u64::from(image.height);
    for dy in y0..y1 {
        let sy = ((wide_diff(dy - unclamped_y0) * src_h) / span_y) as u32;
        for dx in x0..x1 {
            let sx = ((wide_diff(dx - unclamped_x0) * src_w) / span_x) as u32;
            let (Ok(px), Ok(py)) = (u32::try_from(dx), u32::try_from(dy)) else {
                continue;
            };
            if !clip_allows(clip, px, py) {
                continue;
            }
            let Some(src_index) = (sy as usize)
                .checked_mul(image.width as usize)
                .and_then(|row| row.checked_add(sx as usize))
                .and_then(|pixel| pixel.checked_mul(4))
            else {
                continue;
            };
            let Some(src_end) = src_index.checked_add(4) else {
                continue;
            };
            let Some(src) = image.rgba.get(src_index..src_end) else {
                continue;
            };
            let (Some(&src_r), Some(&src_g), Some(&src_b), Some(&src_a8)) =
                (src.first(), src.get(1), src.get(2), src.get(3))
            else {
                continue;
            };
            let src_a = u32::from(src_a8) * opacity255 / 255;
            if src_a == 0 {
                continue;
            }
            let Some(index) = (py as usize)
                .checked_mul(pixmap.width() as usize)
                .and_then(|row| row.checked_add(px as usize))
                .and_then(|pixel| pixel.checked_mul(4))
            else {
                continue;
            };
            let Some(end) = index.checked_add(4) else {
                continue;
            };
            let Some(dst) = pixmap.data_mut().get_mut(index..end) else {
                continue;
            };
            blend_over(
                dst,
                u32::from(src_r) * src_a / 255,
                u32::from(src_g) * src_a / 255,
                u32::from(src_b) * src_a / 255,
                src_a,
            );
        }
    }
}

/// Builds a rounded-rect path with quadratic corner curves.
///
/// `tiny-skia` 0.12 exposes no rounded-rect constructor, so the path is
/// assembled from lines and `quad_to` corners. Returns `None` for
/// non-finite geometry or a degenerate path.
fn rounded_rect_path(rect: &browser_core::Rect, radius: f32) -> Option<tiny_skia::Path> {
    let tiny_rect = tiny_skia::Rect::from_xywh(rect.x, rect.y, rect.width, rect.height)?;
    let max_radius = rect.width.min(rect.height) * 0.5;
    let r = radius.max(0.0).min(max_radius);
    if r <= 0.0 {
        return Some(tiny_skia::PathBuilder::from_rect(tiny_rect));
    }

    let left = rect.x;
    let top = rect.y;
    let right = rect.x + rect.width;
    let bottom = rect.y + rect.height;

    let mut builder = tiny_skia::PathBuilder::new();
    builder.move_to(left + r, top);
    builder.line_to(right - r, top);
    builder.quad_to(right, top, right, top + r);
    builder.line_to(right, bottom - r);
    builder.quad_to(right, bottom, right - r, bottom);
    builder.line_to(left + r, bottom);
    builder.quad_to(left, bottom, left, bottom - r);
    builder.line_to(left, top + r);
    builder.quad_to(left, top, left + r, top);
    builder.close();
    builder.finish()
}

/// Creates a hard-edge (non-anti-aliased) mask covering `rect`.
///
/// An empty or non-finite rect yields an all-zero mask, which clips
/// every subsequent command away.
fn clip_mask(rect: &browser_core::Rect, width: u32, height: u32) -> Option<tiny_skia::Mask> {
    let mut mask = tiny_skia::Mask::new(width, height)?;
    if rect_is_finite(rect) {
        if let Some(tiny_rect) = tiny_skia::Rect::from_xywh(rect.x, rect.y, rect.width, rect.height)
        {
            let path = tiny_skia::PathBuilder::from_rect(tiny_rect);
            mask.fill_path(
                &path,
                tiny_skia::FillRule::Winding,
                false,
                tiny_skia::Transform::identity(),
            );
        }
    }
    Some(mask)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::DisplayCommand;
    use browser_core::{Color, Rect};

    #[test]
    fn new_rejects_zero_size() {
        assert!(matches!(
            CpuRenderer::new(0, 10),
            Err(PaintError::InvalidSize {
                width: 0,
                height: 10
            })
        ));
        assert!(matches!(
            CpuRenderer::new(10, 0),
            Err(PaintError::InvalidSize {
                width: 10,
                height: 0
            })
        ));
        assert!(CpuRenderer::new(4, 4).is_ok());
    }

    #[test]
    fn render_rounded_rect_fills_center_and_cuts_corner() {
        assert!(tiny_skia::Pixmap::new(16, 16).is_some());
        let Some(mut pixmap) = tiny_skia::Pixmap::new(16, 16) else {
            return;
        };
        assert!(CpuRenderer::new(16, 16).is_ok());
        let Ok(renderer) = CpuRenderer::new(16, 16) else {
            return;
        };

        let mut list = DisplayList::new();
        list.push(DisplayCommand::RoundedRect {
            rect: Rect::new(2.0, 2.0, 12.0, 12.0),
            radius: 3.0,
            color: Color::from_rgba(255, 0, 0, 255),
        });

        let status = renderer.render(&list, &mut pixmap);
        assert!(matches!(status, Ok(FrameStatus::Presented)));
        // Centre of the rect is opaque red.
        assert!(pixmap
            .pixel(8, 8)
            .is_some_and(|p| p.alpha() == 255 && p.red() == 255));
        // The rounded corner stays (mostly) transparent.
        assert!(pixmap.pixel(2, 2).is_some_and(|p| p.alpha() < 128));
        // Outside the rect nothing was drawn.
        assert!(pixmap.pixel(0, 0).is_some_and(|p| p.alpha() == 0));
    }

    #[test]
    fn render_applies_clip_mask() {
        let Some(mut pixmap) = tiny_skia::Pixmap::new(16, 16) else {
            return;
        };
        let Ok(renderer) = CpuRenderer::new(16, 16) else {
            return;
        };

        let mut list = DisplayList::new();
        list.push(DisplayCommand::PushClip {
            rect: Rect::new(0.0, 0.0, 8.0, 16.0),
        });
        list.push(DisplayCommand::RoundedRect {
            rect: Rect::new(0.0, 0.0, 16.0, 16.0),
            radius: 0.0,
            color: Color::from_rgba(0, 255, 0, 255),
        });
        list.push(DisplayCommand::PopClip);

        let status = renderer.render(&list, &mut pixmap);
        assert!(matches!(status, Ok(FrameStatus::Presented)));
        assert!(pixmap.pixel(4, 8).is_some_and(|p| p.alpha() == 255));
        assert!(pixmap.pixel(12, 8).is_some_and(|p| p.alpha() == 0));
    }

    #[test]
    fn render_rejects_pixmap_size_mismatch() {
        let Some(mut pixmap) = tiny_skia::Pixmap::new(8, 8) else {
            return;
        };
        let Ok(renderer) = CpuRenderer::new(16, 16) else {
            return;
        };
        assert!(matches!(
            renderer.render(&DisplayList::new(), &mut pixmap),
            Err(PaintError::InvalidSize {
                width: 8,
                height: 8
            })
        ));
    }

    #[test]
    fn text_renders_with_loaded_system_font() {
        let Some(mut pixmap) = tiny_skia::Pixmap::new(64, 24) else {
            return;
        };
        let Ok(mut renderer) = CpuRenderer::new(64, 24) else {
            return;
        };
        let loaded = renderer.load_system_font();

        let mut list = DisplayList::new();
        list.push(DisplayCommand::TextRun {
            x: 2.0,
            y: 18.0,
            text: "Hi".to_string(),
            color: Color::WHITE,
            font_size: 16.0,
        });

        let status = renderer.render(&list, &mut pixmap);
        assert!(matches!(status, Ok(FrameStatus::Presented)));
        if !loaded {
            // Documented fallback: no font installed, no-op.
            assert!(pixmap.data().iter().all(|&byte| byte == 0));
            return;
        }
        assert!(pixmap
            .data()
            .chunks(4)
            .any(|chunk| matches!(chunk.get(3), Some(&alpha) if alpha > 0)));
    }

    #[test]
    fn image_registered_renders_quadrants() {
        let Some(mut pixmap) = tiny_skia::Pixmap::new(4, 4) else {
            return;
        };
        let Ok(mut renderer) = CpuRenderer::new(4, 4) else {
            return;
        };
        let resource = ResourceId::new(1);
        renderer.register_image(
            resource,
            DecodedImage {
                width: 2,
                height: 2,
                rgba: vec![
                    255, 0, 0, 255, //
                    0, 255, 0, 255, //
                    0, 0, 255, 255, //
                    255, 255, 255, 255,
                ],
            },
        );
        assert_eq!(renderer.image_count(), 1);

        let mut list = DisplayList::new();
        list.push(DisplayCommand::Image {
            dest: Rect::new(0.0, 0.0, 4.0, 4.0),
            resource,
            opacity: 1.0,
        });

        let status = renderer.render(&list, &mut pixmap);
        assert!(matches!(status, Ok(FrameStatus::Presented)));
        assert!(pixmap.pixel(0, 0).is_some_and(|p| p.red() == 255
            && p.green() == 0
            && p.blue() == 0
            && p.alpha() == 255));
        assert!(pixmap.pixel(3, 0).is_some_and(|p| p.red() == 0
            && p.green() == 255
            && p.blue() == 0
            && p.alpha() == 255));
        assert!(pixmap.pixel(0, 3).is_some_and(|p| p.red() == 0
            && p.green() == 0
            && p.blue() == 255
            && p.alpha() == 255));
        assert!(pixmap.pixel(3, 3).is_some_and(|p| p.red() == 255
            && p.green() == 255
            && p.blue() == 255
            && p.alpha() == 255));
    }

    #[test]
    fn image_opacity_half_on_transparent() {
        let Some(mut pixmap) = tiny_skia::Pixmap::new(2, 2) else {
            return;
        };
        let Ok(mut renderer) = CpuRenderer::new(2, 2) else {
            return;
        };
        let resource = ResourceId::new(2);
        renderer.register_image(
            resource,
            DecodedImage {
                width: 2,
                height: 2,
                rgba: vec![
                    200, 100, 50, 255, //
                    200, 100, 50, 255, //
                    200, 100, 50, 255, //
                    200, 100, 50, 255,
                ],
            },
        );

        let mut list = DisplayList::new();
        list.push(DisplayCommand::Image {
            dest: Rect::new(0.0, 0.0, 2.0, 2.0),
            resource,
            opacity: 0.5,
        });

        let status = renderer.render(&list, &mut pixmap);
        assert!(matches!(status, Ok(FrameStatus::Presented)));
        assert!(pixmap
            .pixel(0, 0)
            .is_some_and(|p| (120..=135).contains(&p.alpha())));
        assert!(pixmap
            .pixel(1, 1)
            .is_some_and(|p| (120..=135).contains(&p.alpha())));
    }

    #[test]
    fn image_respects_clip() {
        let Some(mut pixmap) = tiny_skia::Pixmap::new(4, 4) else {
            return;
        };
        let Ok(mut renderer) = CpuRenderer::new(4, 4) else {
            return;
        };
        let resource = ResourceId::new(3);
        renderer.register_image(
            resource,
            DecodedImage {
                width: 2,
                height: 2,
                rgba: vec![
                    10, 20, 30, 255, //
                    10, 20, 30, 255, //
                    10, 20, 30, 255, //
                    10, 20, 30, 255,
                ],
            },
        );

        let mut list = DisplayList::new();
        list.push(DisplayCommand::PushClip {
            rect: Rect::new(0.0, 0.0, 2.0, 2.0),
        });
        list.push(DisplayCommand::Image {
            dest: Rect::new(0.0, 0.0, 4.0, 4.0),
            resource,
            opacity: 1.0,
        });
        list.push(DisplayCommand::PopClip);

        let status = renderer.render(&list, &mut pixmap);
        assert!(matches!(status, Ok(FrameStatus::Presented)));
        assert!(pixmap.pixel(1, 1).is_some_and(|p| p.alpha() == 255));
        assert!(pixmap.pixel(3, 3).is_some_and(|p| p.alpha() == 0));
    }
}

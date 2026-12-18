//! `tiny-skia` CPU rasterizer (Fase 4, extended in Fase 8).
//!
//! `RoundedRect` and `RoundedRectRadii` commands draw via `tiny-skia`
//! paths. `BorderSides` rasterizes the ring between the outer and the
//! inner rounded rectangle and colors it per side with the CSS miter
//! rule (the side whose inner edge is farthest outside wins).
//! `BoxShadow` blends a soft rounded-box SDF falloff matching the GPU
//! shader. `TextRun` commands draw with `fontdue` glyph coverage when a
//! font has been installed with [`CpuRenderer::set_font`] or
//! [`CpuRenderer::load_system_font`]; without a font they are a
//! documented no-op. `Image` commands draw a registered
//! [`browser_core::DecodedImage`] (see [`CpuRenderer::register_image`])
//! with nearest-neighbor sampling; unregistered or invalid resources
//! are skipped. Clips are applied with full-surface alpha masks (one
//! mask allocation per `PushClip`).
//!
//! Rendering draws on top of the caller's pixmap; the pixmap is not
//! cleared first. All geometry coming from the display list is treated
//! as untrusted: non-finite or degenerate values skip the command, and
//! no path unwraps page-derived input.

use crate::{
    DisplayCommand, DisplayList, FrameStatus, GlyphBitmap, GlyphHandle, ImageHandle, PaintError,
    TextureRegistry,
};
use browser_core::{Color, DecodedImage, Rect, ResourceId};
use std::collections::BTreeMap;

/// System font candidates tried by [`CpuRenderer::load_system_font`],
/// in order. Shared with the GPU backend's text staging.
pub(crate) const FONT_CANDIDATES: &[&str] = &[
    // Adwaita Sans first: broad symbol coverage (e.g. U+21BB reload
    // glyph in chrome) that DejaVu/Liberation lack.
    "/usr/share/fonts/adwaita-sans-fonts/AdwaitaSans-Regular.ttf",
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
/// Maximum total bytes held by the glyph registry.
const MAX_REGISTERED_GLYPH_BYTES: usize = 64 * 1024 * 1024;

#[derive(Clone, Debug)]
pub struct CpuRenderer {
    width: u32,
    height: u32,
    font: Option<fontdue::Font>,
    images: BTreeMap<ResourceId, DecodedImage>,
    images_bytes: usize,
    glyphs: BTreeMap<u64, GlyphBitmap>,
    glyphs_bytes: usize,
    image_handles: BTreeMap<u64, ResourceId>,
    next_image_handle: u64,
    next_glyph_handle: u64,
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
            glyphs: BTreeMap::new(),
            glyphs_bytes: 0,
            image_handles: BTreeMap::new(),
            next_image_handle: 0,
            next_glyph_handle: 0,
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
    /// Invalid images (zero size, RGBA length mismatch) and images that
    /// would exceed the registry byte budget are ignored; the previous
    /// image for the same resource stays registered.
    pub fn register_image(&mut self, resource: ResourceId, image: DecodedImage) {
        let _ = self.insert_image(resource, image);
    }

    /// Validates and stores one image, enforcing the registry budget.
    fn insert_image(
        &mut self,
        resource: ResourceId,
        image: DecodedImage,
    ) -> Result<(), PaintError> {
        // Validate dimensions/buffer and enforce a total registry byte
        // budget so crafted inputs cannot accumulate unbounded memory.
        if image.width == 0 || image.height == 0 {
            return Err(PaintError::Resource(
                "image has a zero dimension".to_string(),
            ));
        }
        let wanted = (image.width as usize)
            .checked_mul(image.height as usize)
            .and_then(|pixels| pixels.checked_mul(4))
            .ok_or_else(|| PaintError::Resource("image size overflow".to_string()))?;
        if wanted != image.rgba.len() {
            return Err(PaintError::Resource(format!(
                "image buffer is {} bytes, expected {wanted}",
                image.rgba.len()
            )));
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
            .and_then(|remaining| remaining.checked_add(new_bytes))
            .ok_or_else(|| PaintError::Resource("image registry size overflow".to_string()))?;
        if prospective > MAX_REGISTERED_IMAGE_BYTES {
            return Err(PaintError::Resource(format!(
                "image registry budget exceeded: {prospective} > {MAX_REGISTERED_IMAGE_BYTES}"
            )));
        }
        self.images_bytes = prospective;
        self.images.insert(resource, image);
        Ok(())
    }

    /// Number of registered images.
    #[must_use]
    pub fn image_count(&self) -> usize {
        self.images.len()
    }

    /// Number of registered glyph bitmaps.
    #[must_use]
    pub fn glyph_count(&self) -> usize {
        self.glyphs.len()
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
        let mut clip_mask_cache = ClipMaskCache::default();
        let mut border_mask: Option<tiny_skia::Mask> = None;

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
                    fill_path(pixmap, &path, color, clip_mask_cache.mask());
                }
                DisplayCommand::RoundedRectRadii { rect, radii, color } => {
                    if rect.is_empty() || !rect_is_finite(rect) {
                        continue;
                    }
                    let Some(path) = rounded_rect_radii_path(rect, *radii) else {
                        continue;
                    };
                    fill_path(pixmap, &path, color, clip_mask_cache.mask());
                }
                DisplayCommand::BorderSides {
                    rect,
                    widths,
                    colors,
                    radii,
                } => {
                    draw_border_sides(
                        pixmap,
                        rect,
                        widths,
                        colors,
                        radii,
                        clip_mask_cache.mask(),
                        &mut border_mask,
                    );
                }
                DisplayCommand::BoxShadow {
                    rect,
                    radius,
                    blur,
                    color,
                } => {
                    draw_box_shadow(pixmap, rect, *radius, *blur, color, clip_mask_cache.mask());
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
                    clip_mask_cache.update(clip_stack.last().copied(), self.width, self.height)?;
                }
                DisplayCommand::PopClip => {
                    // An unbalanced pop is ignored.
                    clip_stack.pop();
                    clip_mask_cache.update(clip_stack.last().copied(), self.width, self.height)?;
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
        // Canvas starts opaque white (browser default), so pages
        // without an explicit background never show through black.
        pixmap.fill(tiny_skia::Color::WHITE);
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
    if !radius.is_finite() {
        return None;
    }
    rounded_rect_radii_path(rect, [radius; 4])
}

/// Builds a rounded-rect path with independent per-corner radii.
///
/// Radii are clamped the way CSS does it: negative or non-finite values
/// read as zero, adjacent radii that together exceed one side are scaled
/// down by the same factor, and each radius is capped at half the
/// smaller side (matching the GPU SDF shader).
fn rounded_rect_radii_path(rect: &Rect, radii: [f32; 4]) -> Option<tiny_skia::Path> {
    if !rect_is_finite(rect) {
        return None;
    }
    let tiny_rect = tiny_skia::Rect::from_xywh(rect.x, rect.y, rect.width, rect.height)?;
    let mut r = [0.0_f32; 4];
    for (slot, value) in r.iter_mut().zip(radii) {
        if !value.is_finite() {
            return None;
        }
        *slot = value.max(0.0);
    }
    let pair_limit = |a: f32, b: f32, side: f32| -> f32 {
        let sum = a + b;
        if sum > side && sum > 0.0 {
            side / sum
        } else {
            1.0
        }
    };
    let factor = pair_limit(r[0], r[1], rect.width)
        .min(pair_limit(r[1], r[2], rect.height))
        .min(pair_limit(r[2], r[3], rect.width))
        .min(pair_limit(r[3], r[0], rect.height));
    if !factor.is_finite() {
        return None;
    }
    let max_radius = rect.width.min(rect.height) * 0.5;
    for value in &mut r {
        *value = (*value * factor).min(max_radius);
    }
    if r.iter().all(|value| *value <= 0.0) {
        return Some(tiny_skia::PathBuilder::from_rect(tiny_rect));
    }

    let left = rect.x;
    let top = rect.y;
    let right = rect.x + rect.width;
    let bottom = rect.y + rect.height;

    let mut builder = tiny_skia::PathBuilder::new();
    builder.move_to(left + r[0], top);
    builder.line_to(right - r[1], top);
    builder.quad_to(right, top, right, top + r[1]);
    builder.line_to(right, bottom - r[2]);
    builder.quad_to(right, bottom, right - r[2], bottom);
    builder.line_to(left + r[3], bottom);
    builder.quad_to(left, bottom, left, bottom - r[3]);
    builder.line_to(left, top + r[0]);
    builder.quad_to(left, top, left + r[0], top);
    builder.close();
    builder.finish()
}

/// Fills `path` with a solid color, honoring the optional clip mask.
fn fill_path(
    pixmap: &mut tiny_skia::Pixmap,
    path: &tiny_skia::Path,
    color: &Color,
    clip_mask: Option<&tiny_skia::Mask>,
) {
    let mut paint = tiny_skia::Paint::default();
    paint.set_color(tiny_skia::Color::from_rgba8(
        color.r, color.g, color.b, color.a,
    ));
    pixmap.fill_path(
        path,
        &paint,
        tiny_skia::FillRule::Winding,
        tiny_skia::Transform::identity(),
        clip_mask,
    );
}

/// Integer pixel bounds of `rect`, clamped to a `width` x `height`
/// surface. Returns `None` when nothing remains.
fn pixel_bounds(rect: &Rect, width: u32, height: u32) -> Option<(i64, i64, i64, i64)> {
    let surface_w = i64::from(width);
    let surface_h = i64::from(height);
    let x0 = (rect.x.floor() as i64).clamp(0, surface_w);
    let y0 = (rect.y.floor() as i64).clamp(0, surface_h);
    let x1 = (rect.right().ceil() as i64).clamp(0, surface_w);
    let y1 = (rect.bottom().ceil() as i64).clamp(0, surface_h);
    if x1 <= x0 || y1 <= y0 {
        None
    } else {
        Some((x0, y0, x1, y1))
    }
}

/// Picks the border side that owns a pixel: the side whose inner edge
/// is farthest outside the point. This is the CSS miter rule at corners
/// (ties go to the earlier side, in top/right/bottom/left order) and the
/// GPU shader uses the same ordering.
fn border_side(px: f32, py: f32, inner: &Rect) -> usize {
    let distances = [
        inner.y - py,
        px - inner.right(),
        py - inner.bottom(),
        inner.x - px,
    ];
    let mut side = 0;
    let mut best = distances[0];
    for (index, distance) in distances.iter().enumerate().skip(1) {
        if *distance > best {
            best = *distance;
            side = index;
        }
    }
    side
}

/// Draws a per-side border with optional corner radii.
///
/// The ring between the outer and inner rounded rectangles is rasterized
/// into one anti-aliased mask; each covered pixel is then colored by
/// [`border_side`]. Invalid geometry skips the command.
fn draw_border_sides(
    pixmap: &mut tiny_skia::Pixmap,
    rect: &Rect,
    widths: &[f32; 4],
    colors: &[Color; 4],
    radii: &[f32; 4],
    clip_mask: Option<&tiny_skia::Mask>,
    mask_scratch: &mut Option<tiny_skia::Mask>,
) {
    if rect.is_empty() || !rect_is_finite(rect) {
        return;
    }
    if widths.iter().any(|w| !w.is_finite() || *w < 0.0) || radii.iter().any(|r| !r.is_finite()) {
        return;
    }
    let widths = [
        widths[0].min(rect.height),
        widths[1].min(rect.width),
        widths[2].min(rect.height),
        widths[3].min(rect.width),
    ];
    if widths.iter().all(|w| *w <= 0.0) {
        return;
    }
    let Some(outer) = rounded_rect_radii_path(rect, *radii) else {
        return;
    };
    let inner_rect = Rect::new(
        rect.x + widths[3],
        rect.y + widths[0],
        (rect.width - widths[1] - widths[3]).max(0.0),
        (rect.height - widths[0] - widths[2]).max(0.0),
    );
    let inner_radii = [
        (radii[0] - widths[0].max(widths[3])).max(0.0),
        (radii[1] - widths[0].max(widths[1])).max(0.0),
        (radii[2] - widths[2].max(widths[1])).max(0.0),
        (radii[3] - widths[2].max(widths[3])).max(0.0),
    ];
    let Some(inner) = rounded_rect_radii_path(&inner_rect, inner_radii) else {
        return;
    };
    let mut ring = tiny_skia::PathBuilder::new();
    ring.push_path(&outer);
    ring.push_path(&inner);
    let Some(ring) = ring.finish() else {
        return;
    };
    let needs_alloc = match mask_scratch.as_ref() {
        Some(mask) => mask.width() != pixmap.width() || mask.height() != pixmap.height(),
        None => true,
    };
    if needs_alloc {
        *mask_scratch = tiny_skia::Mask::new(pixmap.width(), pixmap.height());
    }
    let Some(mask) = mask_scratch.as_mut() else {
        return;
    };
    mask.clear();
    mask.fill_path(
        &ring,
        tiny_skia::FillRule::EvenOdd,
        true,
        tiny_skia::Transform::identity(),
    );
    let Some((x0, y0, x1, y1)) = pixel_bounds(rect, pixmap.width(), pixmap.height()) else {
        return;
    };
    let stride = pixmap.width() as usize;
    let mask_data = mask.data();
    let clip_data = clip_mask.map(|mask| mask.data());
    for py in y0..y1 {
        for px in x0..x1 {
            let Some(index) = (py as usize)
                .checked_mul(stride)
                .and_then(|row| row.checked_add(px as usize))
            else {
                continue;
            };
            let Some(&coverage) = mask_data.get(index) else {
                continue;
            };
            if coverage == 0 {
                continue;
            }
            let mut coverage = u32::from(coverage);
            if let Some(clip) = clip_data {
                let Some(&clip_coverage) = clip.get(index) else {
                    continue;
                };
                coverage = coverage * u32::from(clip_coverage) / 255;
                if coverage == 0 {
                    continue;
                }
            }
            let Some(color) =
                colors.get(border_side(px as f32 + 0.5, py as f32 + 0.5, &inner_rect))
            else {
                continue;
            };
            let src_a = coverage * u32::from(color.a) / 255;
            if src_a == 0 {
                continue;
            }
            let Some(start) = index.checked_mul(4) else {
                continue;
            };
            let Some(end) = start.checked_add(4) else {
                continue;
            };
            let Some(dst) = pixmap.data_mut().get_mut(start..end) else {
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
}

/// Signed distance from a point to a rounded box (negative inside).
fn rounded_box_sdf(px: f32, py: f32, rect: &Rect, radius: f32) -> f32 {
    let half_w = rect.width * 0.5;
    let half_h = rect.height * 0.5;
    let center_x = rect.x + half_w;
    let center_y = rect.y + half_h;
    let r = radius.max(0.0).min(half_w.min(half_h));
    let qx = (px - center_x).abs() - half_w + r;
    let qy = (py - center_y).abs() - half_h + r;
    let outside_x = qx.max(0.0);
    let outside_y = qy.max(0.0);
    (outside_x * outside_x + outside_y * outside_y).sqrt() + qx.max(qy).min(0.0) - r
}

/// Hermite smoothstep, clamped.
fn smoothstep(edge0: f32, edge1: f32, value: f32) -> f32 {
    if edge1 <= edge0 {
        return if value < edge0 { 0.0 } else { 1.0 };
    }
    let t = ((value - edge0) / (edge1 - edge0)).clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

/// Draws a lightweight outer box shadow.
///
/// Pixels inside the shadow box are opaque; outside, the alpha falls off
/// with a smoothstep over the blur radius, mirroring the GPU shader.
/// Invalid geometry skips the command.
fn draw_box_shadow(
    pixmap: &mut tiny_skia::Pixmap,
    rect: &Rect,
    radius: f32,
    blur: f32,
    color: &Color,
    clip_mask: Option<&tiny_skia::Mask>,
) {
    if rect.is_empty()
        || !rect_is_finite(rect)
        || !radius.is_finite()
        || !blur.is_finite()
        || blur < 0.0
        || color.a == 0
    {
        return;
    }
    let blur = blur.min(512.0);
    let expand = blur.max(1.0);
    let bounds = Rect::new(
        rect.x - expand,
        rect.y - expand,
        rect.width + expand * 2.0,
        rect.height + expand * 2.0,
    );
    let Some((x0, y0, x1, y1)) = pixel_bounds(&bounds, pixmap.width(), pixmap.height()) else {
        return;
    };
    let stride = pixmap.width() as usize;
    let softness = blur.max(1.0);
    let clip_data = clip_mask.map(|mask| mask.data());
    for py in y0..y1 {
        for px in x0..x1 {
            let Some(index) = (py as usize)
                .checked_mul(stride)
                .and_then(|row| row.checked_add(px as usize))
            else {
                continue;
            };
            let sample_x = px as f32 + 0.5;
            let sample_y = py as f32 + 0.5;
            let distance = rounded_box_sdf(sample_x, sample_y, rect, radius);
            let coverage = if blur <= 0.0 {
                if distance <= 0.0 {
                    1.0
                } else {
                    0.0
                }
            } else {
                1.0 - smoothstep(-softness * 0.5, softness * 0.5, distance)
            };
            if coverage <= 0.0 {
                continue;
            }
            let mut alpha = coverage * f32::from(color.a) / 255.0;
            if let Some(clip) = clip_data {
                let Some(&clip_coverage) = clip.get(index) else {
                    continue;
                };
                alpha *= f32::from(clip_coverage) / 255.0;
            }
            let src_a = (alpha.clamp(0.0, 1.0) * 255.0).round() as u32;
            if src_a == 0 {
                continue;
            }
            let Some(start) = index.checked_mul(4) else {
                continue;
            };
            let Some(end) = start.checked_add(4) else {
                continue;
            };
            let Some(dst) = pixmap.data_mut().get_mut(start..end) else {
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
}

/// Reusable full-surface clip mask.
///
/// The folded clip stack has at most one active rectangle, so one mask
/// allocation serves every `PushClip`/`PopClip` pair in a frame: the
/// buffer is cleared and refilled instead of reallocated.
#[derive(Default)]
struct ClipMaskCache {
    mask: Option<tiny_skia::Mask>,
    rect: Option<Rect>,
    active: bool,
}

impl ClipMaskCache {
    /// Rebuilds the mask for `rect` (or deactivates it for `None`).
    ///
    /// Does nothing when the requested clip matches the cached one.
    fn update(&mut self, rect: Option<Rect>, width: u32, height: u32) -> Result<(), PaintError> {
        if self.active == rect.is_some() && self.rect == rect {
            let size_matches = match (rect, self.mask.as_ref()) {
                (None, _) => true,
                (Some(_), Some(mask)) => mask.width() == width && mask.height() == height,
                (Some(_), None) => false,
            };
            if size_matches {
                return Ok(());
            }
        }
        let Some(rect) = rect else {
            self.active = false;
            self.rect = None;
            return Ok(());
        };
        let needs_alloc = match self.mask.as_ref() {
            Some(mask) => mask.width() != width || mask.height() != height,
            None => true,
        };
        if needs_alloc {
            self.mask = tiny_skia::Mask::new(width, height);
        }
        let Some(mask) = self.mask.as_mut() else {
            return Err(PaintError::Resource(
                "clip mask allocation failed".to_string(),
            ));
        };
        mask.clear();
        fill_clip_mask(mask, &rect);
        self.active = true;
        self.rect = Some(rect);
        Ok(())
    }

    /// Active mask, if any clip is currently pushed.
    fn mask(&self) -> Option<&tiny_skia::Mask> {
        if self.active {
            self.mask.as_ref()
        } else {
            None
        }
    }
}

/// Fills `mask` with the hard-edge (non-anti-aliased) coverage of `rect`.
///
/// An empty or non-finite rect fills nothing, which clips every
/// subsequent command away.
fn fill_clip_mask(mask: &mut tiny_skia::Mask, rect: &Rect) {
    if !rect_is_finite(rect) {
        return;
    }
    if let Some(tiny_rect) = tiny_skia::Rect::from_xywh(rect.x, rect.y, rect.width, rect.height) {
        let path = tiny_skia::PathBuilder::from_rect(tiny_rect);
        mask.fill_path(
            &path,
            tiny_skia::FillRule::Winding,
            false,
            tiny_skia::Transform::identity(),
        );
    }
}

impl TextureRegistry for CpuRenderer {
    fn upload_image(&mut self, image: &DecodedImage) -> Result<ImageHandle, PaintError> {
        let handle = ImageHandle::new(self.next_image_handle);
        // The CPU display list addresses images by `ResourceId`; expose
        // the handle's numeric id as the resource id so callers can use
        // an uploaded image in `Image` commands.
        let resource = ResourceId::new(handle.get());
        self.insert_image(resource, image.clone())?;
        self.next_image_handle = self
            .next_image_handle
            .checked_add(1)
            .ok_or_else(|| PaintError::Resource("image handle space exhausted".to_string()))?;
        self.image_handles.insert(handle.get(), resource);
        Ok(handle)
    }

    fn release_image(&mut self, handle: ImageHandle) {
        if let Some(resource) = self.image_handles.remove(&handle.get()) {
            if let Some(old) = self.images.remove(&resource) {
                self.images_bytes = self.images_bytes.saturating_sub(old.rgba.len());
            }
        }
    }

    fn upload_glyph(&mut self, glyph: &GlyphBitmap) -> Result<GlyphHandle, PaintError> {
        if glyph.width == 0 || glyph.height == 0 {
            return Err(PaintError::Resource(
                "glyph has a zero dimension".to_string(),
            ));
        }
        let wanted = (glyph.width as usize)
            .checked_mul(glyph.height as usize)
            .and_then(|pixels| pixels.checked_mul(4))
            .ok_or_else(|| PaintError::Resource("glyph size overflow".to_string()))?;
        if wanted != glyph.rgba.len() {
            return Err(PaintError::Resource(format!(
                "glyph buffer is {} bytes, expected {wanted}",
                glyph.rgba.len()
            )));
        }
        let prospective = self
            .glyphs_bytes
            .checked_add(wanted)
            .ok_or_else(|| PaintError::Resource("glyph registry size overflow".to_string()))?;
        if prospective > MAX_REGISTERED_GLYPH_BYTES {
            return Err(PaintError::Resource(format!(
                "glyph registry budget exceeded: {prospective} > {MAX_REGISTERED_GLYPH_BYTES}"
            )));
        }
        let handle = GlyphHandle::new(self.next_glyph_handle);
        self.next_glyph_handle = self
            .next_glyph_handle
            .checked_add(1)
            .ok_or_else(|| PaintError::Resource("glyph handle space exhausted".to_string()))?;
        self.glyphs_bytes = prospective;
        self.glyphs.insert(handle.get(), glyph.clone());
        Ok(handle)
    }

    fn release_glyph(&mut self, handle: GlyphHandle) {
        if let Some(old) = self.glyphs.remove(&handle.get()) {
            self.glyphs_bytes = self.glyphs_bytes.saturating_sub(old.rgba.len());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{DisplayCommand, TextureRegistry};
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

    #[test]
    fn rounded_rect_radii_respects_asymmetric_corners() {
        let Some(mut pixmap) = tiny_skia::Pixmap::new(16, 16) else {
            return;
        };
        let Ok(renderer) = CpuRenderer::new(16, 16) else {
            return;
        };
        let mut list = DisplayList::new();
        list.push(DisplayCommand::RoundedRectRadii {
            rect: Rect::new(2.0, 2.0, 12.0, 12.0),
            radii: [6.0, 0.0, 0.0, 0.0],
            color: Color::from_rgba(0, 0, 255, 255),
        });
        let status = renderer.render(&list, &mut pixmap);
        assert!(matches!(status, Ok(FrameStatus::Presented)));
        // Only the top-left corner is rounded.
        assert!(pixmap.pixel(2, 2).is_some_and(|p| p.alpha() < 128));
        assert!(pixmap.pixel(13, 2).is_some_and(|p| p.alpha() == 255));
        assert!(pixmap
            .pixel(8, 8)
            .is_some_and(|p| p.alpha() == 255 && p.blue() == 255));
    }

    #[test]
    fn border_sides_colors_each_edge() {
        let Some(mut pixmap) = tiny_skia::Pixmap::new(16, 16) else {
            return;
        };
        let Ok(renderer) = CpuRenderer::new(16, 16) else {
            return;
        };
        let colors = [
            Color::from_rgba(255, 0, 0, 255),
            Color::from_rgba(0, 255, 0, 255),
            Color::from_rgba(0, 0, 255, 255),
            Color::from_rgba(255, 255, 255, 255),
        ];
        let mut list = DisplayList::new();
        list.push(DisplayCommand::BorderSides {
            rect: Rect::new(0.0, 0.0, 16.0, 16.0),
            widths: [4.0; 4],
            colors,
            radii: [0.0; 4],
        });
        let status = renderer.render(&list, &mut pixmap);
        assert!(matches!(status, Ok(FrameStatus::Presented)));
        assert!(pixmap
            .pixel(8, 1)
            .is_some_and(|p| p.red() == 255 && p.green() == 0 && p.blue() == 0));
        assert!(pixmap
            .pixel(14, 8)
            .is_some_and(|p| p.green() == 255 && p.red() == 0));
        assert!(pixmap
            .pixel(8, 14)
            .is_some_and(|p| p.blue() == 255 && p.red() == 0));
        assert!(pixmap
            .pixel(1, 8)
            .is_some_and(|p| p.red() == 255 && p.green() == 255 && p.blue() == 255));
        assert!(pixmap.pixel(8, 8).is_some_and(|p| p.alpha() == 0));
    }

    #[test]
    fn border_sides_rounds_outer_corners() {
        let Some(mut pixmap) = tiny_skia::Pixmap::new(16, 16) else {
            return;
        };
        let Ok(renderer) = CpuRenderer::new(16, 16) else {
            return;
        };
        let mut list = DisplayList::new();
        list.push(DisplayCommand::BorderSides {
            rect: Rect::new(0.0, 0.0, 16.0, 16.0),
            widths: [4.0; 4],
            colors: [Color::from_rgba(255, 0, 0, 255); 4],
            radii: [8.0; 4],
        });
        let status = renderer.render(&list, &mut pixmap);
        assert!(matches!(status, Ok(FrameStatus::Presented)));
        assert!(pixmap.pixel(0, 0).is_some_and(|p| p.alpha() < 128));
        assert!(pixmap.pixel(8, 1).is_some_and(|p| p.red() == 255));
    }

    #[test]
    fn box_shadow_fades_outward() {
        let Some(mut pixmap) = tiny_skia::Pixmap::new(24, 24) else {
            return;
        };
        let Ok(renderer) = CpuRenderer::new(24, 24) else {
            return;
        };
        let mut list = DisplayList::new();
        list.push(DisplayCommand::BoxShadow {
            rect: Rect::new(8.0, 8.0, 8.0, 8.0),
            radius: 2.0,
            blur: 4.0,
            color: Color::from_rgba(0, 0, 0, 255),
        });
        let status = renderer.render(&list, &mut pixmap);
        assert!(matches!(status, Ok(FrameStatus::Presented)));
        let center = pixmap.pixel(12, 12).map_or(0, |p| p.alpha());
        let edge = pixmap.pixel(12, 7).map_or(0, |p| p.alpha());
        let far = pixmap.pixel(12, 0).map_or(255, |p| p.alpha());
        assert_eq!(center, 255);
        assert!((40..=120).contains(&edge), "edge alpha was {edge}");
        assert_eq!(far, 0);
        assert!(center > edge && edge > far);
    }

    #[test]
    fn texture_registry_validates_and_releases() {
        let Ok(mut renderer) = CpuRenderer::new(4, 4) else {
            return;
        };
        let glyph = GlyphBitmap {
            width: 2,
            height: 2,
            rgba: vec![255; 16],
        };
        let Ok(handle) = renderer.upload_glyph(&glyph) else {
            return;
        };
        assert_eq!(renderer.glyphs_bytes, 16);
        renderer.release_glyph(handle);
        assert_eq!(renderer.glyphs_bytes, 0);

        let bad = GlyphBitmap {
            width: 2,
            height: 2,
            rgba: vec![0; 3],
        };
        assert!(matches!(
            renderer.upload_glyph(&bad),
            Err(PaintError::Resource(_))
        ));

        let image = DecodedImage {
            width: 2,
            height: 2,
            rgba: vec![0; 16],
        };
        let Ok(handle) = renderer.upload_image(&image) else {
            return;
        };
        assert_eq!(renderer.image_count(), 1);
        renderer.release_image(handle);
        assert_eq!(renderer.image_count(), 0);
    }

    #[test]
    fn clip_mask_cache_reuses_one_allocation() {
        let mut cache = ClipMaskCache::default();
        assert!(cache
            .update(Some(Rect::new(0.0, 0.0, 4.0, 4.0)), 8, 8)
            .is_ok());
        let Some(first) = cache.mask().map(|mask| mask.data().as_ptr()) else {
            return;
        };
        // Inside the clip is covered; outside is not.
        let Some(mask) = cache.mask() else {
            return;
        };
        assert_eq!(mask.data()[8 + 1], 255);
        assert_eq!(mask.data()[6 * 8 + 6], 0);

        assert!(cache
            .update(Some(Rect::new(2.0, 2.0, 4.0, 4.0)), 8, 8)
            .is_ok());
        assert_eq!(cache.mask().map(|mask| mask.data().as_ptr()), Some(first));

        assert!(cache.update(None, 8, 8).is_ok());
        assert!(cache.mask().is_none());

        assert!(cache
            .update(Some(Rect::new(1.0, 1.0, 2.0, 2.0)), 8, 8)
            .is_ok());
        assert_eq!(cache.mask().map(|mask| mask.data().as_ptr()), Some(first));
    }

    #[test]
    fn clip_mask_cache_rebuilds_on_size_change() {
        let mut cache = ClipMaskCache::default();
        assert!(cache
            .update(Some(Rect::new(0.0, 0.0, 4.0, 4.0)), 8, 8)
            .is_ok());
        let Some(first) = cache.mask().map(|mask| mask.data().as_ptr()) else {
            return;
        };
        assert!(cache
            .update(Some(Rect::new(0.0, 0.0, 4.0, 4.0)), 16, 16)
            .is_ok());
        let Some(resized) = cache.mask() else {
            return;
        };
        assert_eq!(resized.width(), 16);
        assert_eq!(resized.height(), 16);
        assert_ne!(resized.data().as_ptr(), first);
    }

    #[test]
    fn border_mask_scratch_reuses_one_allocation() {
        let Some(mut pixmap) = tiny_skia::Pixmap::new(8, 8) else {
            return;
        };
        let colors = [Color::from_rgba(255, 0, 0, 255); 4];
        let mut scratch = None;
        draw_border_sides(
            &mut pixmap,
            &Rect::new(0.0, 0.0, 8.0, 8.0),
            &[1.0; 4],
            &colors,
            &[0.0; 4],
            None,
            &mut scratch,
        );
        let Some(first) = scratch.as_ref().map(|mask| mask.data().as_ptr()) else {
            return;
        };
        draw_border_sides(
            &mut pixmap,
            &Rect::new(1.0, 1.0, 6.0, 6.0),
            &[1.0; 4],
            &colors,
            &[0.0; 4],
            None,
            &mut scratch,
        );
        assert_eq!(
            scratch.as_ref().map(|mask| mask.data().as_ptr()),
            Some(first)
        );
    }
}

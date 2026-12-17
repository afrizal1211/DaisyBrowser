//! `tiny-skia` CPU rasterizer (Fase 0).
//!
//! Only `RoundedRect` commands draw. `TextRun` and `Image` are no-ops in
//! Fase 0: `tiny-skia` has no text rasterization without fonts, and no
//! image resource registry exists yet. Clips are applied with
//! full-surface alpha masks (one mask allocation per `PushClip`), which
//! is acceptable for Fase 0 but not a production clip implementation.
//!
//! Rendering draws on top of the caller's pixmap; the pixmap is not
//! cleared first.

use crate::{DisplayCommand, DisplayList, FrameStatus, PaintError};

/// CPU renderer that rasterizes a [`DisplayList`] into a
/// `tiny_skia::Pixmap` of a fixed size.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CpuRenderer {
    width: u32,
    height: u32,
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
        Ok(Self { width, height })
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

        let mut clip_stack: Vec<tiny_skia::Mask> = Vec::new();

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
                        clip_stack.last(),
                    );
                }
                DisplayCommand::PushClip { rect } => {
                    let Some(mask) = clip_mask(rect, self.width, self.height) else {
                        return Err(PaintError::Resource(
                            "clip mask allocation failed".to_string(),
                        ));
                    };
                    clip_stack.push(intersect_with_parent(mask, clip_stack.last()));
                }
                DisplayCommand::PopClip => {
                    // An unbalanced pop is ignored.
                    clip_stack.pop();
                }
                // Fase 0 no-ops: tiny-skia has no text without fonts,
                // and images have no resource registry yet.
                DisplayCommand::TextRun { .. } => {}
                DisplayCommand::Image { .. } => {}
                _ => {}
            }
        }

        Ok(FrameStatus::Presented)
    }
}

fn rect_is_finite(rect: &browser_core::Rect) -> bool {
    rect.x.is_finite() && rect.y.is_finite() && rect.width.is_finite() && rect.height.is_finite()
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

/// Intersects `mask` with the parent clip mask, pixel by pixel.
///
/// Both masks are hard-edge (values 0 or 255), so per-pixel minimum is
/// exact set intersection.
fn intersect_with_parent(
    mut mask: tiny_skia::Mask,
    parent: Option<&tiny_skia::Mask>,
) -> tiny_skia::Mask {
    if let Some(parent) = parent {
        for (dst, src) in mask.data_mut().iter_mut().zip(parent.data().iter()) {
            *dst = (*dst).min(*src);
        }
    }
    mask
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
}

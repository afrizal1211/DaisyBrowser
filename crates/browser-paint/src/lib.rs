//! Display list and paint backends.
//!
//! Layout produces a [`DisplayList`] of [`DisplayCommand`]s. The CPU
//! backend ([`cpu`], feature `backend-cpu`) rasterizes with `tiny-skia`;
//! the GPU backend ([`gpu`], feature `backend-gpu`) renders rounded
//! rectangles with `wgpu`. This crate deliberately has no `winit`
//! dependency: windowing/surface ownership lives in the app/UI layer.

use browser_core::{Color, DecodedImage, Rect, ResourceId};
use thiserror::Error;

#[cfg(feature = "backend-cpu")]
pub mod cpu;
#[cfg(feature = "backend-gpu")]
pub mod gpu;

/// Errors reported by paint backends.
#[derive(Debug, Error)]
pub enum PaintError {
    #[error("invalid paint size: {width}x{height}")]
    InvalidSize {
        /// Requested width in pixels.
        width: u32,
        /// Requested height in pixels.
        height: u32,
    },
    #[error("paint backend initialization failed: {0}")]
    Initialization(String),
    #[error("paint rendering failed: {0}")]
    Rendering(String),
    #[error("paint resource error: {0}")]
    Resource(String),
}

/// Outcome of presenting one frame.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum FrameStatus {
    /// Frame was presented to the surface/target.
    Presented,
    /// Surface was reconfigured (e.g. size change) during this frame;
    /// the caller should repaint.
    Reconfigured,
    /// Frame was skipped (e.g. transient surface timeout, zero size).
    /// The caller should retry on the next frame.
    Skipped,
}

/// Opaque handle to an uploaded image texture.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct ImageHandle(u64);

impl ImageHandle {
    /// Creates a handle from a backend-owned identifier.
    #[must_use]
    pub const fn new(value: u64) -> Self {
        Self(value)
    }

    /// Raw backend identifier.
    #[must_use]
    pub const fn get(self) -> u64 {
        self.0
    }
}

/// Opaque handle to one rasterized glyph in the glyph atlas.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct GlyphHandle(u64);

impl GlyphHandle {
    /// Creates a handle from a backend-owned identifier.
    #[must_use]
    pub const fn new(value: u64) -> Self {
        Self(value)
    }

    /// Raw backend identifier.
    #[must_use]
    pub const fn get(self) -> u64 {
        self.0
    }
}

/// One rasterized glyph bitmap in RGBA8 order.
#[derive(Clone, Debug, Default)]
pub struct GlyphBitmap {
    /// Width in pixels.
    pub width: u32,
    /// Height in pixels.
    pub height: u32,
    /// Row-major RGBA pixels.
    pub rgba: Vec<u8>,
}

/// Optional backend contract for uploading image and glyph payloads.
///
/// This does not change [`DisplayCommand`]: a backend may use the handles
/// internally while the display list keeps its existing resource ids.
pub trait TextureRegistry {
    /// Uploads a decoded image and returns its handle.
    ///
    /// # Errors
    /// Returns [`PaintError`] when the image exceeds backend limits or
    /// allocation fails.
    fn upload_image(&mut self, image: &DecodedImage) -> Result<ImageHandle, PaintError>;

    /// Releases one image texture. Unknown handles are ignored.
    fn release_image(&mut self, handle: ImageHandle);

    /// Uploads a glyph bitmap and returns its atlas handle.
    ///
    /// # Errors
    /// Returns [`PaintError`] when the glyph exceeds atlas limits.
    fn upload_glyph(&mut self, glyph: &GlyphBitmap) -> Result<GlyphHandle, PaintError>;

    /// Releases one glyph. Unknown handles are ignored.
    fn release_glyph(&mut self, handle: GlyphHandle);
}

/// One drawing operation in a [`DisplayList`].
///
/// Marked `#[non_exhaustive]`: matches outside this crate must include a
/// wildcard arm so new commands can be added without breaking callers.
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub enum DisplayCommand {
    /// Filled rounded rectangle.
    RoundedRect {
        /// Bounds in CSS pixels.
        rect: Rect,
        /// Corner radius in CSS pixels (clamped to half the smaller side).
        radius: f32,
        /// Fill color.
        color: Color,
    },
    /// Filled rounded rectangle with per-corner radii.
    RoundedRectRadii {
        /// Bounds in CSS pixels.
        rect: Rect,
        /// Radii as [top-left, top-right, bottom-right, bottom-left].
        radii: [f32; 4],
        /// Fill color.
        color: Color,
    },
    /// Per-side border with optional corner radii.
    BorderSides {
        /// Border box in CSS pixels.
        rect: Rect,
        /// Widths as [top, right, bottom, left].
        widths: [f32; 4],
        /// Colors as [top, right, bottom, left].
        colors: [Color; 4],
        /// Radii as [top-left, top-right, bottom-right, bottom-left].
        radii: [f32; 4],
    },
    /// Lightweight outer box shadow.
    BoxShadow {
        /// Shadow bounds in CSS pixels.
        rect: Rect,
        /// Corner radius.
        radius: f32,
        /// Blur radius.
        blur: f32,
        /// Shadow color, already alpha-adjusted.
        color: Color,
    },
    /// A run of text at a baseline origin.
    TextRun {
        /// Origin x.
        x: f32,
        /// Origin y (baseline).
        y: f32,
        /// Text content.
        text: String,
        /// Text color.
        color: Color,
        /// Font size in CSS pixels.
        font_size: f32,
    },
    /// Draw a decoded image resource scaled into `dest`.
    Image {
        /// Destination rectangle.
        dest: Rect,
        /// Resource identifier (image payload owned by caller layers).
        resource: ResourceId,
        /// Opacity multiplier, expected range 0.0..=1.0.
        opacity: f32,
    },
    /// Push a clip rectangle; subsequent commands are clipped to it.
    PushClip {
        /// Clip bounds.
        rect: Rect,
    },
    /// Pop the most recent clip rectangle.
    PopClip,
}

/// Ordered list of display commands for one frame.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct DisplayList {
    commands: Vec<DisplayCommand>,
}

impl DisplayList {
    /// Creates an empty display list.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Creates a display list from existing commands.
    #[must_use]
    pub fn from_commands(commands: Vec<DisplayCommand>) -> Self {
        Self { commands }
    }

    /// Appends a command.
    pub fn push(&mut self, command: DisplayCommand) {
        self.commands.push(command);
    }

    /// All commands in paint order (back to front).
    #[must_use]
    pub fn commands(&self) -> &[DisplayCommand] {
        &self.commands
    }

    /// Number of commands.
    #[must_use]
    pub fn len(&self) -> usize {
        self.commands.len()
    }

    /// Returns true when there are no commands.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.commands.is_empty()
    }

    /// Removes all commands.
    pub fn clear(&mut self) {
        self.commands.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn display_list_roundtrip() {
        let mut list = DisplayList::new();
        assert!(list.is_empty());
        list.push(DisplayCommand::RoundedRect {
            rect: Rect::new(0.0, 0.0, 10.0, 10.0),
            radius: 2.0,
            color: Color::BLACK,
        });
        list.push(DisplayCommand::PopClip);
        assert_eq!(list.len(), 2);
        list.clear();
        assert!(list.is_empty());
    }
}

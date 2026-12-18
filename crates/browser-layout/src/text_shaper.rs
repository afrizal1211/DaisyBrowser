//! Text measurement and line breaking via `cosmic-text`.
//!
//! When no system fonts are available (headless tests, stripped
//! containers), measurement falls back to a deterministic estimator
//! (average glyph advance = 0.5 * font size, greedy word wrap) so
//! layout results stay stable and non-zero. `cosmic-text` and `taffy`
//! types never leak into the public layout API: this module is
//! crate-private.

use std::collections::HashMap;
use std::sync::Mutex;

use cosmic_text::{Attrs, Buffer, FontSystem, Metrics, Shaping, Wrap};

/// Bounded number of shaped runs kept for reuse across layout passes.
const SHAPE_CACHE_LIMIT: usize = 512;
/// Longest text (bytes) worth memoizing; longer runs are shaped directly.
const SHAPE_CACHE_MAX_TEXT: usize = 4096;

/// One shaped visual line of text.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ShapedLine {
    /// Line text (no trailing whitespace).
    pub text: String,
    /// Shaped width in pixels.
    pub width: f32,
}

/// Line-height multiplier used for both shaping metrics and estimates.
pub(crate) const LINE_HEIGHT_FACTOR: f32 = 1.25;

/// Key: source text plus exact font size and wrap width bits.
type ShapeKey = (String, u32, u32);

/// Font-system-backed text shaper (interior mutability for `&self` use
/// from the layout engine trait object).
///
/// Shaped runs are memoized in a bounded cache, so repeated layout
/// passes with unchanged text skip shaping work. The cache is cleared
/// wholesale once full: eviction never changes output, only speed.
pub(crate) struct TextShaper {
    system: Mutex<FontSystem>,
    shapes: Mutex<HashMap<ShapeKey, Vec<ShapedLine>>>,
}

impl TextShaper {
    /// Creates a shaper backed by a fresh system font database.
    pub(crate) fn new() -> Self {
        Self {
            system: Mutex::new(FontSystem::new()),
            shapes: Mutex::new(HashMap::new()),
        }
    }

    /// Returns true when at least one system font face is available.
    pub(crate) fn has_fonts(&self) -> bool {
        match self.system.lock() {
            Ok(system) => system.db().faces().count() > 0,
            Err(_) => false,
        }
    }

    /// Shapes `text` into visual lines of at most `max_width` pixels
    /// (word wrapping). Empty text yields no lines.
    pub(crate) fn shape(&self, text: &str, font_size_px: f32, max_width: f32) -> Vec<ShapedLine> {
        if text.is_empty() {
            return Vec::new();
        }
        let key = if text.len() <= SHAPE_CACHE_MAX_TEXT {
            Some((text.to_owned(), font_size_px.to_bits(), max_width.to_bits()))
        } else {
            None
        };
        if let Some(key) = &key {
            if let Some(cached) = self.cached_shape(key) {
                return cached;
            }
        }
        let width_cap = sanitize_width(max_width);
        let lines = if !font_size_px.is_finite()
            || font_size_px <= 0.0
            || !max_width.is_finite()
            || max_width <= 0.0
            || !self.has_fonts()
        {
            fallback_wrap(text, font_size_px, width_cap)
        } else {
            let font_size_px = font_size_px.min(1024.0);
            match self.shape_with_cosmic(text, font_size_px, width_cap) {
                Some(lines) if !lines.is_empty() => lines,
                _ => fallback_wrap(text, font_size_px, width_cap),
            }
        };
        if let Some(key) = key {
            self.remember_shape(key, &lines);
        }
        lines
    }

    fn cached_shape(&self, key: &ShapeKey) -> Option<Vec<ShapedLine>> {
        self.shapes.lock().ok()?.get(key).cloned()
    }

    fn remember_shape(&self, key: ShapeKey, lines: &[ShapedLine]) {
        let Ok(mut cache) = self.shapes.lock() else {
            return;
        };
        if cache.len() >= SHAPE_CACHE_LIMIT && !cache.contains_key(&key) {
            cache.clear();
        }
        cache.insert(key, lines.to_vec());
    }

    /// Min-content measure: width of the longest word, height of
    /// the text wrapped at that width. This is the intrinsic
    /// minimum taffy asks for with `AvailableSpace::MinContent`;
    /// measuring unwrapped here inflates every flex item's
    /// min size to its full single-line width.
    pub(crate) fn measure_min_content(&self, text: &str, font_size_px: f32) -> (f32, f32) {
        if text.is_empty() || !font_size_px.is_finite() || font_size_px <= 0.0 {
            return (0.0, 0.0);
        }
        let mut longest = 0.0f32;
        for word in text.split_whitespace() {
            let (w, _) = self.measure(word, font_size_px, None);
            longest = longest.max(w);
        }
        if longest <= 0.0 {
            return (0.0, 0.0);
        }
        let lines = self.shape(text, font_size_px, longest);
        let height = (lines.len() as f32 * font_size_px * LINE_HEIGHT_FACTOR).max(0.0);
        (longest, height)
    }

    /// Measures `text`: returns (width, height) in pixels. With
    /// `max_width = None` text is measured unwrapped (single line
    /// unless the text itself contains newlines, which callers
    /// collapse before shaping).
    pub(crate) fn measure(
        &self,
        text: &str,
        font_size_px: f32,
        max_width: Option<f32>,
    ) -> (f32, f32) {
        let cap = max_width.unwrap_or(10000.0);
        let font_size_px = if font_size_px.is_finite() {
            font_size_px.min(1024.0)
        } else {
            font_size_px
        };
        let lines = self.shape(text, font_size_px, cap);
        let width = lines.iter().map(|line| line.width).fold(0.0f32, f32::max);
        let height = if font_size_px.is_finite() {
            (lines.len() as f32 * font_size_px * LINE_HEIGHT_FACTOR).max(0.0)
        } else {
            0.0
        };
        (width, height)
    }

    fn shape_with_cosmic(
        &self,
        text: &str,
        font_size_px: f32,
        max_width: f32,
    ) -> Option<Vec<ShapedLine>> {
        let mut system = self.system.lock().ok()?;
        let mut buffer = Buffer::new(
            &mut system,
            Metrics::new(font_size_px, font_size_px * LINE_HEIGHT_FACTOR),
        );
        buffer.set_wrap(Wrap::Word);
        buffer.set_size(Some(max_width), None);
        buffer.set_text(text, &Attrs::new(), Shaping::Advanced, None);
        buffer.shape_until_scroll(&mut system, false);

        // `LayoutLine` (cosmic-text 0.19) carries no text: recover each
        // visual line's substring from its first/last glyph byte ranges
        // in the source `BufferLine`. `line_layout` forces layout of
        // every paragraph regardless of scroll state.
        let line_texts: Vec<String> = buffer
            .lines
            .iter()
            .map(|buffer_line| buffer_line.text().to_owned())
            .collect();
        let mut lines: Vec<ShapedLine> = Vec::new();
        for (index, line_text) in line_texts.iter().enumerate() {
            let Some(layouts) = buffer.line_layout(&mut system, index) else {
                continue;
            };
            for layout in layouts {
                let (first, last) = match (layout.glyphs.first(), layout.glyphs.last()) {
                    (Some(first), Some(last)) => (first, last),
                    (None, _) | (_, None) => continue,
                };
                let segment = match line_text.get(first.start..last.end) {
                    Some(segment) => segment.trim_end(),
                    None => continue,
                };
                if segment.is_empty() {
                    // Whitespace-only line (a space separator leaf):
                    // keep its measured advance so inline items do
                    // not butt against each other. The line text
                    // stays empty; only the width contributes.
                    if layout.w.is_finite() && layout.w > 0.0 {
                        lines.push(ShapedLine {
                            text: String::new(),
                            width: layout.w,
                        });
                    }
                    continue;
                }
                let width = if layout.w.is_finite() && layout.w > 0.0 {
                    layout.w
                } else {
                    0.0
                };
                lines.push(ShapedLine {
                    text: segment.to_owned(),
                    width,
                });
            }
        }
        Some(lines)
    }
}

impl Default for TextShaper {
    fn default() -> Self {
        Self::new()
    }
}

fn sanitize_width(max_width: f32) -> f32 {
    if max_width.is_finite() && max_width > 0.0 {
        max_width
    } else {
        10000.0
    }
}

/// Deterministic estimator used when no fonts are available (or the
/// font size is unusable): average advance 0.5em, greedy word wrap.
fn fallback_wrap(text: &str, font_size_px: f32, max_width: f32) -> Vec<ShapedLine> {
    let font_size = if font_size_px.is_finite() && font_size_px > 0.0 {
        font_size_px
    } else {
        16.0
    };
    let advance = font_size * 0.5;
    let mut lines: Vec<ShapedLine> = Vec::new();
    let mut current_words: Vec<&str> = Vec::new();
    let mut current_width: f32 = 0.0;

    let flush = |words: &[&str], width: f32, lines: &mut Vec<ShapedLine>| {
        if !words.is_empty() {
            lines.push(ShapedLine {
                text: words.join(" "),
                width,
            });
        }
    };

    for word in text.split_whitespace() {
        let word_width = word.chars().count() as f32 * advance;
        let candidate = if current_words.is_empty() {
            word_width
        } else {
            current_width + advance + word_width
        };
        if !current_words.is_empty() && candidate > max_width {
            flush(&current_words, current_width, &mut lines);
            current_words.clear();
            current_width = word_width;
        } else {
            current_width = candidate;
        }
        current_words.push(word);
    }
    flush(&current_words, current_width, &mut lines);
    if lines.is_empty() && !text.is_empty() {
        // Whitespace-only text (a space separator leaf): one empty
        // line carrying an advance per whitespace char, mirroring
        // the cosmic path so separators keep their width without
        // fonts too.
        lines.push(ShapedLine {
            text: String::new(),
            width: advance * text.chars().count() as f32,
        });
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_and_invalid_inputs_measure_zero() {
        let shaper = TextShaper::new();
        assert_eq!(shaper.measure("", 16.0, None), (0.0, 0.0));
        // Invalid font size: height is 0 (shape falls back to a 16px
        // estimate for width only).
        assert_eq!(shaper.measure("hi", 0.0, None).1, 0.0);
        assert_eq!(shaper.measure("hi", f32::NAN, None).1, 0.0);
        assert!(shaper.shape("", 16.0, 100.0).is_empty());
    }

    #[test]
    fn space_only_measures_one_advance_and_line() {
        // Whitespace-only separator leaves (inline-row space nodes,
        // trailing-space measurement) must keep a real advance.
        let shaper = TextShaper::new();
        let (width, height) = shaper.measure(" ", 16.0, None);
        assert!(width > 0.0, "space measured zero width");
        assert!((height - 20.0).abs() < 0.5);
    }

    #[test]
    fn measure_unwrapped_is_single_line() {
        let shaper = TextShaper::new();
        let (width, height) = shaper.measure("hello", 16.0, None);
        assert!(width > 0.0);
        assert!((height - 20.0).abs() < 0.5);
    }

    #[test]
    fn narrow_width_wraps_to_multiple_lines() {
        let shaper = TextShaper::new();
        let lines = shaper.shape("one two three four five six", 16.0, 40.0);
        assert!(lines.len() >= 2);
        for line in &lines {
            // Wrapped visual lines stay near the cap (a single word
            // wider than the cap may exceed it by its own width).
            assert!(line.width <= 40.0 + 80.0);
            assert!(!line.text.is_empty());
        }
    }

    #[test]
    fn shape_cache_reuses_identical_requests_and_stays_bounded() {
        let shaper = TextShaper::new();
        let first = shaper.shape("cache me", 16.0, 200.0);
        let second = shaper.shape("cache me", 16.0, 200.0);
        assert_eq!(first, second);
        assert_eq!(shaper.shapes.lock().expect("cache").len(), 1);
        // Different width is a different key.
        let _ = shaper.shape("cache me", 16.0, 100.0);
        assert_eq!(shaper.shapes.lock().expect("cache").len(), 2);

        for index in 0..SHAPE_CACHE_LIMIT + 8 {
            let _ = shaper.shape(&format!("line {index}"), 16.0, 120.0);
        }
        let len = shaper.shapes.lock().expect("cache").len();
        assert!(len <= SHAPE_CACHE_LIMIT);
        // Empty text never enters the cache.
        let _ = shaper.shape("", 16.0, 120.0);
        assert_eq!(shaper.shapes.lock().expect("cache").len(), len);
        // Oversized text is shaped without being memoized.
        let long = "x".repeat(SHAPE_CACHE_MAX_TEXT + 1);
        let _ = shaper.shape(&long, 16.0, 120.0);
        assert_eq!(shaper.shapes.lock().expect("cache").len(), len);
    }
}

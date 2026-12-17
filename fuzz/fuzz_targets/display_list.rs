#![no_main]

//! Display-list construction and CPU paint fuzz target.
//!
//! Invariants: never panic on arbitrary input. Inputs above the
//! 64 KiB byte cap, and inputs shorter than 8 bytes, are ignored.
//! The command count is capped at 100 and every field is
//! sanitized before use: non-finite floats become 0, positions
//! clamp to [-1000, 1000], sizes clamp to [0, 800]. All reads go
//! through `get`, so short chunks stop the loop instead of
//! panicking. Painting happens on a fixed 64x64 pixmap with one
//! pre-registered 1x1 image, so cost per input is bounded and
//! deterministic. Renderer construction failures disable the
//! target for the process instead of panicking.
//!
//! Input layout (little-endian):
//! - bytes 0..2: command count (`u16`, capped at 100)
//! - then `count` chunks of 24 bytes each:
//!   - byte 0: kind (`% 5`: 0 RoundedRect, 1 TextRun, 2 Image,
//!     3 PushClip, 4 PopClip)
//!   - bytes 1..5, 5..9, 9..13, 13..17: x, y, width, height (`f32`)
//!   - bytes 17..21: color channels r, g, b, a (for `TextRun`
//!     these bytes double as the text payload, at most 4 chars)
//!   - byte 21: aux (font size selector for TextRun, opacity
//!     numerator for Image)
//!   - byte 22: radius selector (RoundedRect) / resource
//!     selector (`ResourceId::new(byte as u64 + 1)` for Image)
//!   - byte 23: unused padding
//! - `TextRun` text is bytes 17..21 lossy-decoded and trimmed,
//!   capped at 32 chars; font size is `8 + (byte21 % 57)`,
//!   i.e. 8..=64.

use browser_core::{Color, DecodedImage, Rect, ResourceId};
use browser_paint::cpu::CpuRenderer;
use browser_paint::{DisplayCommand, DisplayList};
use libfuzzer_sys::fuzz_target;
use std::sync::OnceLock;

const MAX_INPUT_BYTES: usize = 65_536;
const MIN_INPUT_BYTES: usize = 8;
const HEADER_BYTES: usize = 2;
const CHUNK_BYTES: usize = 24;
const MAX_COMMANDS: usize = 100;
const PIXMAP_SIZE: u32 = 64;

static RENDERER: OnceLock<Option<CpuRenderer>> = OnceLock::new();

fn renderer() -> Option<&'static CpuRenderer> {
    RENDERER
        .get_or_init(|| -> Option<CpuRenderer> {
            let mut renderer = CpuRenderer::new(PIXMAP_SIZE, PIXMAP_SIZE).ok()?;
            let _ = renderer.load_system_font();
            renderer.register_image(
                ResourceId::new(1),
                DecodedImage {
                    width: 1,
                    height: 1,
                    rgba: vec![255, 0, 0, 255],
                },
            );
            Some(renderer)
        })
        .as_ref()
}

fn byte_at(chunk: &[u8], index: usize) -> u8 {
    chunk.get(index).copied().unwrap_or(0)
}

fn f32_at(chunk: &[u8], offset: usize) -> f32 {
    let mut bytes = [0u8; 4];
    if let Some(slice) = chunk.get(offset..offset.saturating_add(4)) {
        for (slot, byte) in bytes.iter_mut().zip(slice.iter()) {
            *slot = *byte;
        }
    }
    f32::from_le_bytes(bytes)
}

fn clean(value: f32) -> f32 {
    if value.is_finite() {
        value.clamp(-1000.0, 1000.0)
    } else {
        0.0
    }
}

fn clean_size(value: f32) -> f32 {
    if value.is_finite() {
        value.clamp(0.0, 800.0)
    } else {
        0.0
    }
}

fn rect_at(chunk: &[u8]) -> Rect {
    // Guarded offsets: chunk is exactly CHUNK_BYTES long, but
    // f32_at itself returns 0.0 for any out-of-range read.
    let x = clean(f32_at(chunk, 1));
    let y = clean(f32_at(chunk, 5));
    let width = clean_size(f32_at(chunk, 9));
    let height = clean_size(f32_at(chunk, 13));
    Rect::new(x, y, width, height)
}

fn color_at(chunk: &[u8]) -> Color {
    Color::from_rgba(
        byte_at(chunk, 17),
        byte_at(chunk, 18),
        byte_at(chunk, 19),
        byte_at(chunk, 20),
    )
}

fn build_list(data: &[u8]) -> DisplayList {
    let mut list = DisplayList::new();
    let low = data.first().copied().unwrap_or(0);
    let high = data.get(1).copied().unwrap_or(0);
    let requested = usize::from(u16::from_le_bytes([low, high]));
    let count = requested.min(MAX_COMMANDS);
    for i in 0..count {
        let start = HEADER_BYTES + i.saturating_mul(CHUNK_BYTES);
        let end = start.saturating_add(CHUNK_BYTES);
        let Some(chunk) = data.get(start..end) else {
            break;
        };
        let kind = byte_at(chunk, 0) % 5;
        let command = match kind {
            0 => DisplayCommand::RoundedRect {
                rect: rect_at(chunk),
                radius: f32::from(byte_at(chunk, 22) % 17),
                color: color_at(chunk),
            },
            1 => {
                let text_bytes = chunk.get(17..21).unwrap_or(&[]);
                let text: String = String::from_utf8_lossy(text_bytes)
                    .trim()
                    .chars()
                    .take(32)
                    .collect();
                DisplayCommand::TextRun {
                    x: clean(f32_at(chunk, 1)),
                    y: clean(f32_at(chunk, 5)),
                    text,
                    color: color_at(chunk),
                    font_size: 8.0 + f32::from(byte_at(chunk, 21) % 57),
                }
            }
            2 => DisplayCommand::Image {
                dest: rect_at(chunk),
                resource: ResourceId::new(u64::from(byte_at(chunk, 22)).saturating_add(1)),
                opacity: f32::from(byte_at(chunk, 21)) / 255.0,
            },
            3 => DisplayCommand::PushClip {
                rect: rect_at(chunk),
            },
            _ => DisplayCommand::PopClip,
        };
        list.push(command);
    }
    list
}

fuzz_target!(|data: &[u8]| {
    if data.len() > MAX_INPUT_BYTES || data.len() < MIN_INPUT_BYTES {
        return;
    }
    let list = build_list(data);
    let Some(renderer) = renderer() else {
        return;
    };
    let Some(mut pixmap) = tiny_skia::Pixmap::new(PIXMAP_SIZE, PIXMAP_SIZE) else {
        return;
    };
    let _ = renderer.render(&list, &mut pixmap);
    let _ = renderer.render_to_owned_pixmap(&list);
});

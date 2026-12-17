//! Deterministic `DisplayList` emission from a laid-out tree.
//!
//! Order per element (back to front): background, border strips,
//! `PushClip` (when `overflow: hidden`), own `<img>` image, children
//! (text runs and nested elements in DOM order), `PopClip`. Boxes are
//! stored in document coordinates; emitted rects are shifted into
//! viewport coordinates by `-scroll_y` here.

use browser_core::{DomTree, NodeId, Rect, ResourceId, Size};
use browser_css::{ComputedStyle, LengthValue};
use browser_paint::{DisplayCommand, DisplayList};

use super::text_shaper::{TextShaper, LINE_HEIGHT_FACTOR};
use super::LayoutInput;
use super::LayoutTree;

/// Resolves a computed font size to pixels. `em` is relative to the
/// parent font, `rem` uses a fixed 16px root (Fase 3 approximation).
pub(crate) fn resolve_font_px(style: &ComputedStyle, parent_font_px: f32, viewport: Size) -> f32 {
    // Em is parent-relative; Rem is fixed at the 16px root. (The shared
    // LengthValue::resolve treats them identically, so match here.)
    let resolved = match style.font_size {
        LengthValue::Auto => None,
        LengthValue::Px(value) => Some(value),
        LengthValue::Percent(percent) => Some(percent / 100.0 * parent_font_px),
        LengthValue::Em(value) => Some(value * parent_font_px),
        LengthValue::Rem(value) => Some(value * 16.0),
        LengthValue::Vw(value) => Some(value / 100.0 * viewport.width),
        LengthValue::Vh(value) => Some(value / 100.0 * viewport.height),
    };
    match resolved {
        Some(value) if value.is_finite() && value > 0.0 => value.min(1024.0),
        _ => 16.0,
    }
}

/// Resolves a length that must not be a percentage (border widths)
/// to pixels; percentages resolve against 0 (i.e. to 0).
pub(crate) fn resolve_fixed_px(
    value: browser_css::LengthValue,
    font_px: f32,
    viewport: Size,
) -> f32 {
    let resolved = match value {
        LengthValue::Auto | LengthValue::Percent(_) => None,
        LengthValue::Px(px) => Some(px),
        LengthValue::Em(em) => Some(em * font_px),
        LengthValue::Rem(rem) => Some(rem * 16.0),
        LengthValue::Vw(vw) => Some(vw / 100.0 * viewport.width),
        LengthValue::Vh(vh) => Some(vh / 100.0 * viewport.height),
    };
    match resolved {
        Some(value) if value.is_finite() && value > 0.0 => value.min(1024.0),
        _ => 0.0,
    }
}

fn shifted(rect: Rect, scroll_y: f32) -> Rect {
    Rect {
        x: rect.x,
        y: rect.y - scroll_y,
        width: rect.width,
        height: rect.height,
    }
}

/// Builds the display list for one laid-out frame.
pub(crate) fn build_display_list(
    dom: &dyn DomTree,
    input: &LayoutInput,
    tree: &LayoutTree,
    img_resource: Option<&(dyn Fn(NodeId) -> Option<ResourceId> + Send + Sync)>,
    shaper: &TextShaper,
) -> DisplayList {
    let mut out = DisplayList::new();
    emit(
        input.root,
        None,
        16.0,
        dom,
        input,
        tree,
        img_resource,
        shaper,
        &mut out,
    );
    out
}

#[allow(clippy::too_many_arguments)]
fn emit(
    node: NodeId,
    inherited: Option<&ComputedStyle>,
    parent_font_px: f32,
    dom: &dyn DomTree,
    input: &LayoutInput,
    tree: &LayoutTree,
    img_resource: Option<&(dyn Fn(NodeId) -> Option<ResourceId> + Send + Sync)>,
    shaper: &TextShaper,
    out: &mut DisplayList,
) {
    match dom.node_kind(node) {
        Some(browser_core::NodeKind::Document) => {
            for child in dom.child_ids(node) {
                emit(
                    child,
                    None,
                    16.0,
                    dom,
                    input,
                    tree,
                    img_resource,
                    shaper,
                    out,
                );
            }
        }
        Some(browser_core::NodeKind::Element) => {
            let Some(layout_box) = tree.get(node) else {
                return;
            };
            let Some(style) = input.styles.get(&node) else {
                return;
            };
            let font_px = resolve_font_px(style, parent_font_px, input.viewport);
            let rect = shifted(layout_box.rect, input.scroll_y);
            let content = shifted(layout_box.content_rect, input.scroll_y);

            if !style.background_color.is_transparent() {
                out.push(DisplayCommand::RoundedRect {
                    rect,
                    radius: 0.0,
                    color: style.background_color,
                });
            }

            let border_px = resolve_fixed_px(style.border_width, font_px, input.viewport);
            if border_px > 0.0 && !style.border_color.is_transparent() {
                let strips = [
                    Rect::new(rect.x, rect.y, rect.width, border_px),
                    Rect::new(
                        rect.x,
                        rect.y + rect.height - border_px,
                        rect.width,
                        border_px,
                    ),
                    Rect::new(rect.x, rect.y, border_px, rect.height),
                    Rect::new(
                        rect.x + rect.width - border_px,
                        rect.y,
                        border_px,
                        rect.height,
                    ),
                ];
                for strip in strips {
                    if strip.width > 0.0 && strip.height > 0.0 {
                        out.push(DisplayCommand::RoundedRect {
                            rect: strip,
                            radius: 0.0,
                            color: style.border_color,
                        });
                    }
                }
            }

            if style.overflow_hidden {
                out.push(DisplayCommand::PushClip { rect: content });
            }

            if let Some(callback) = img_resource {
                if let Some(resource) = callback(node) {
                    let opacity = if style.opacity.is_finite() {
                        style.opacity.clamp(0.0, 1.0)
                    } else {
                        1.0
                    };
                    out.push(DisplayCommand::Image {
                        dest: content,
                        resource,
                        opacity,
                    });
                }
            }

            for child in dom.child_ids(node) {
                emit(
                    child,
                    Some(style),
                    font_px,
                    dom,
                    input,
                    tree,
                    img_resource,
                    shaper,
                    out,
                );
            }

            if style.overflow_hidden {
                out.push(DisplayCommand::PopClip);
            }
        }
        Some(browser_core::NodeKind::Text) => {
            let Some(layout_box) = tree.get(node) else {
                return;
            };
            let fallback = ComputedStyle::default();
            let style = match inherited {
                Some(inherited_style) => inherited_style,
                None => &fallback,
            };
            // parent_font_px is already the parent element's RESOLVED
            // font size (measurement used the same value); resolving the
            // inherited declaration again would double-apply em/rem.
            let font_px = parent_font_px;
            let content = shifted(layout_box.content_rect, input.scroll_y);
            if content.width <= 0.0 {
                return;
            }
            let raw_text = dom.text_content(node).unwrap_or_default();
            let collapsed = raw_text.split_whitespace().collect::<Vec<_>>().join(" ");
            if collapsed.is_empty() {
                return;
            }
            let lines = shaper.shape(&collapsed, font_px, content.width);
            for (index, line) in lines.iter().enumerate() {
                out.push(DisplayCommand::TextRun {
                    x: content.x,
                    y: content.y + index as f32 * font_px * LINE_HEIGHT_FACTOR + font_px,
                    text: line.text.clone(),
                    color: style.color,
                    font_size: font_px,
                });
            }
        }
        _ => {}
    }
}

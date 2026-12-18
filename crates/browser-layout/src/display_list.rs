//! Deterministic `DisplayList` emission from a laid-out tree.
//!
//! Order per element (back to front): box shadow, background, per-side
//! border, `PushClip` (when overflow clips), own `<img>` image, children
//! (ordered by stacking z-index, document order for ties), `PopClip`.
//! Boxes are stored in document coordinates; emitted rects are shifted
//! into viewport coordinates by `-scroll_y` here.

use browser_core::{Color, DomTree, NodeId, Rect, ResourceId, Size};
use browser_css::{
    ComputedStyle, Display as CssDisplay, LengthValue, Overflow, Position, TextAlign, WhiteSpace,
};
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

/// Bounded overscan margin (CSS px) kept around the viewport so boxes
/// that are only slightly offscreen still paint (scroll inertia, shadows).
pub(crate) const VIEWPORT_OVERSCAN: f32 = 256.0;

/// Document-space region worth painting for `viewport` at `scroll_y`.
///
/// Returns `None` for an empty or non-finite viewport: with nothing
/// visible, even the overscan margin has no anchor and nothing paints.
pub(crate) fn cull_bounds(viewport: Size, scroll_y: f32) -> Option<Rect> {
    if !viewport.width.is_finite()
        || !viewport.height.is_finite()
        || viewport.width <= 0.0
        || viewport.height <= 0.0
    {
        return None;
    }
    let scroll = if scroll_y.is_finite() && scroll_y > 0.0 {
        scroll_y
    } else {
        0.0
    };
    Some(Rect::new(
        -VIEWPORT_OVERSCAN,
        scroll - VIEWPORT_OVERSCAN,
        viewport.width + 2.0 * VIEWPORT_OVERSCAN,
        viewport.height + 2.0 * VIEWPORT_OVERSCAN,
    ))
}

/// Returns true when both rectangles are finite, non-empty, and overlap.
fn intersects(a: Rect, b: Rect) -> bool {
    let finite = |rect: Rect| {
        rect.x.is_finite()
            && rect.y.is_finite()
            && rect.width.is_finite()
            && rect.height.is_finite()
    };
    finite(a)
        && finite(b)
        && !a.is_empty()
        && !b.is_empty()
        && a.x < b.right()
        && b.x < a.right()
        && a.y < b.bottom()
        && b.y < a.bottom()
}

/// Returns true when `rect` (document coordinates) is inside the paint region.
fn visible(bounds: Option<Rect>, rect: Rect) -> bool {
    bounds.is_some_and(|bounds| intersects(rect, bounds))
}

/// Vertical span check for one text line: the run has no measured width
/// here, so only its line box is tested against the paint region.
fn line_visible(bounds: Option<Rect>, top: f32, height: f32) -> bool {
    bounds.is_some_and(|bounds| {
        top.is_finite()
            && height.is_finite()
            && height > 0.0
            && top < bounds.bottom()
            && bounds.y < top + height
    })
}

/// Resolves a length to pixels preserving negative values (shadow and
/// inset offsets). Percentages resolve to 0.
fn resolve_signed_px(value: LengthValue, font_px: f32, viewport: Size) -> f32 {
    let resolved = match value {
        LengthValue::Auto | LengthValue::Percent(_) => None,
        LengthValue::Px(px) => Some(px),
        LengthValue::Em(em) => Some(em * font_px),
        LengthValue::Rem(rem) => Some(rem * 16.0),
        LengthValue::Vw(vw) => Some(vw / 100.0 * viewport.width),
        LengthValue::Vh(vh) => Some(vh / 100.0 * viewport.height),
    };
    match resolved {
        Some(value) if value.is_finite() => value.clamp(-1024.0, 1024.0),
        _ => 0.0,
    }
}

/// Effective per-side border widths and colors as
/// [top, right, bottom, left]. The Fase 8 side arrays win when any side
/// width is non-zero; otherwise the legacy uniform `border_width` /
/// `border_color` fields are used, so older styles keep working.
pub(crate) fn effective_border(
    style: &ComputedStyle,
    font_px: f32,
    viewport: Size,
) -> ([f32; 4], [Color; 4]) {
    let sides = style
        .border_width_sides
        .map(|value| resolve_fixed_px(value, font_px, viewport));
    if sides.iter().any(|width| *width > 0.0) {
        (sides, style.border_color_sides)
    } else {
        let uniform = resolve_fixed_px(style.border_width, font_px, viewport);
        ([uniform; 4], [style.border_color; 4])
    }
}

/// Resolves [top-left, top-right, bottom-right, bottom-left] corner
/// radii in pixels, clamped to half the box's smaller side.
fn resolved_radii(style: &ComputedStyle, font_px: f32, viewport: Size, rect: Rect) -> [f32; 4] {
    let reference = rect.width.min(rect.height).max(0.0);
    let max_radius = reference / 2.0;
    style.border_radius.map(|value| {
        let px = match value {
            LengthValue::Percent(percent) => reference * (percent / 100.0),
            _ => resolve_fixed_px(value, font_px, viewport),
        };
        if px.is_finite() {
            px.clamp(0.0, max_radius)
        } else {
            0.0
        }
    })
}

/// z-index used for sibling paint ordering. CSS applies z-index to
/// positioned boxes and to flex/grid items; other boxes sort as 0 so
/// document order stays stable for ties.
pub(crate) fn stacking_z(style: Option<&ComputedStyle>, parent_is_flex_or_grid: bool) -> i32 {
    match style {
        Some(style)
            if style.z_index != 0
                && (style.position != Position::Static || parent_is_flex_or_grid) =>
        {
            style.z_index
        }
        _ => 0,
    }
}

/// Display lines for a form control element (Fase 8): the live form
/// value wins over the `value` attribute (or, for `textarea`, its text
/// content). Password values are masked with one bullet per character
/// and never reach the display list in clear text. Non-text controls
/// and unknown tags yield no lines.
fn control_text_lines(
    tag: &str,
    input_type: Option<&str>,
    live_value: Option<&str>,
    value_attr: Option<&str>,
    placeholder: Option<&str>,
    text_content: Option<&str>,
) -> Vec<String> {
    if tag.eq_ignore_ascii_case("input") {
        let kind = input_type.unwrap_or("text");
        if matches!(
            kind.to_ascii_lowercase().as_str(),
            "checkbox" | "radio" | "button" | "submit" | "reset" | "image" | "file" | "hidden"
        ) {
            return Vec::new();
        }
        let value = live_value.or(value_attr).unwrap_or("");
        if value.is_empty() {
            if let Some(text) = placeholder.filter(|text| !text.is_empty()) {
                return vec![text.to_string()];
            }
        }
        if kind.eq_ignore_ascii_case("password") {
            return vec!["•".repeat(value.chars().count())];
        }
        return vec![value.to_string()];
    }
    if tag.eq_ignore_ascii_case("textarea") {
        let value = live_value.or(text_content).unwrap_or("");
        if value.is_empty() {
            if let Some(text) = placeholder.filter(|text| !text.is_empty()) {
                return vec![text.to_string()];
            }
        }
        return value.split('\n').map(ToOwned::to_owned).collect();
    }
    Vec::new()
}

/// True for form controls that need a visible fallback box: text-like
/// inputs (same type exclusions as [`control_text_lines`]), textarea,
/// select, and button elements.
fn is_control_box_tag(tag: &str, input_type: Option<&str>) -> bool {
    if tag.eq_ignore_ascii_case("textarea")
        || tag.eq_ignore_ascii_case("select")
        || tag.eq_ignore_ascii_case("button")
    {
        return true;
    }
    if tag.eq_ignore_ascii_case("input") {
        let kind = input_type.unwrap_or("text");
        return !matches!(
            kind.to_ascii_lowercase().as_str(),
            "checkbox" | "radio" | "button" | "submit" | "reset" | "image" | "file" | "hidden"
        );
    }
    false
}

/// Fallback box commands for a form control whose author styles left it
/// invisible (transparent background, no border). Emitted inside the
/// element's clip, before control text and before children, so text
/// stays on top. A fill is emitted only when the background is
/// transparent (a styled background was already emitted earlier), and
/// a fallback border only when every effective border width is zero
/// (a styled border was already emitted earlier).
/// Bakes the effective (ancestor-multiplied) `opacity` factor into
/// the alpha of every paint color (display commands carry no
/// alpha-multiplier). Group opacity: the factor is propagated to
/// descendants by [`emit`], so an `opacity: 0` ancestor hides nested
/// content, not just its direct text children.
fn apply_element_opacity(style: &mut ComputedStyle, factor: f32) {
    if !factor.is_finite() || factor >= 1.0 {
        return;
    }
    let factor = factor.clamp(0.0, 1.0);
    fn scale(color: &mut browser_core::Color, factor: f32) {
        color.a = (f32::from(color.a) * factor).round().clamp(0.0, 255.0) as u8;
    }
    scale(&mut style.color, factor);
    scale(&mut style.background_color, factor);
    scale(&mut style.border_color, factor);
    for side in &mut style.border_color_sides {
        scale(side, factor);
    }
    if let Some(shadow) = &mut style.box_shadow {
        scale(&mut shadow.color, factor);
    }
}

fn control_box_commands(
    tag: &str,
    input_type: Option<&str>,
    style: &ComputedStyle,
    rect: Rect,
    radii: [f32; 4],
    font_px: f32,
    viewport: Size,
) -> Vec<DisplayCommand> {
    if !is_control_box_tag(tag, input_type) {
        return Vec::new();
    }
    if !rect.width.is_finite()
        || !rect.height.is_finite()
        || rect.width <= 0.0
        || rect.height <= 0.0
    {
        return Vec::new();
    }
    let mut commands = Vec::new();
    // Author-styled boxes (explicit background/border) never get
    // the opaque fallback fill/border: `background: transparent`
    // inside a styled container must stay transparent.
    if style.background_color.is_transparent() && !style.box_declared {
        let color = if tag.eq_ignore_ascii_case("button") {
            Color::from_rgba(240, 240, 240, 255)
        } else {
            Color::WHITE
        };
        if radii.iter().any(|radius| *radius > 0.0) {
            commands.push(DisplayCommand::RoundedRectRadii { rect, radii, color });
        } else {
            commands.push(DisplayCommand::RoundedRect {
                rect,
                radius: 0.0,
                color,
            });
        }
    }
    if !tag.eq_ignore_ascii_case("button") && !style.box_declared {
        let (border_widths, _) = effective_border(style, font_px, viewport);
        if border_widths.iter().all(|width| *width <= 0.0) {
            let gray = Color::from_rgba(160, 160, 160, 255);
            commands.push(DisplayCommand::BorderSides {
                rect,
                widths: [1.0; 4],
                colors: [gray; 4],
                radii,
            });
        }
    }
    commands
}

/// Fits a background image into its positioning area per
/// `background-size`/`background-position` (contain/cover both fit
/// preserving aspect; cover crops in real engines but painters
/// here stretch, so both use contain semantics — documented).
fn background_dest(
    area: Rect,
    img_w: f32,
    img_h: f32,
    image: &browser_css::BackgroundImage,
) -> Rect {
    use browser_css::{BackgroundPosition, BackgroundSize};
    let (w, h) = match image.size {
        BackgroundSize::Auto => (img_w.min(area.width), img_h.min(area.height)),
        BackgroundSize::Contain | BackgroundSize::Cover => {
            let scale = (area.width / img_w).min(area.height / img_h);
            (img_w * scale, img_h * scale)
        }
    };
    let offset = |area_len: f32, img_len: f32, pos: BackgroundPosition| -> f32 {
        match pos {
            BackgroundPosition::Percent(p) => (area_len - img_len) * (p / 100.0).clamp(0.0, 1.0),
            BackgroundPosition::Length(px) => px,
        }
    };
    Rect::new(
        area.x + offset(area.width, w, image.pos_x),
        area.y + offset(area.height, h, image.pos_y),
        w.max(0.0),
        h.max(0.0),
    )
}

/// Opaque root/body background used as the canvas color, if any:
/// the root element wins, then its `body` child.
fn canvas_background(dom: &dyn DomTree, input: &LayoutInput) -> Option<browser_core::Color> {
    let opaque = |node: NodeId| {
        let color = input.styles.get(&node)?.background_color;
        if color.a > 0 {
            Some(color)
        } else {
            None
        }
    };
    if let Some(color) = opaque(input.root) {
        return Some(color);
    }
    // Real documents nest body inside html inside the document
    // node: document -> html -> body. Test DOMs often root at the
    // html element itself, so body may also be a direct child.
    for child in dom.child_ids(input.root) {
        let Some(tag) = dom.element_tag_name(child) else {
            continue;
        };
        if tag.eq_ignore_ascii_case("body") {
            if let Some(color) = opaque(child) {
                return Some(color);
            }
        } else if tag.eq_ignore_ascii_case("html") {
            if let Some(color) = opaque(child) {
                return Some(color);
            }
            for grandchild in dom.child_ids(child) {
                if dom
                    .element_tag_name(grandchild)
                    .is_some_and(|tag| tag.eq_ignore_ascii_case("body"))
                {
                    if let Some(color) = opaque(grandchild) {
                        return Some(color);
                    }
                }
            }
        }
    }
    None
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
    // Canvas background propagation: browsers paint the root/body
    // background over the whole viewport, so a short dark page does
    // not leave a white strip below the content.
    let viewport_usable = input.viewport.width.is_finite()
        && input.viewport.height.is_finite()
        && input.viewport.width > 0.0
        && input.viewport.height > 0.0;
    if viewport_usable {
        if let Some(color) = canvas_background(dom, input) {
            out.push(DisplayCommand::RoundedRect {
                rect: Rect::new(
                    0.0,
                    input.scroll_y,
                    input.viewport.width,
                    input.viewport.height,
                ),
                radius: 0.0,
                color,
            });
        }
    }
    let bounds = cull_bounds(input.viewport, input.scroll_y);
    emit(
        input.root,
        None,
        16.0,
        1.0,
        dom,
        input,
        tree,
        img_resource,
        shaper,
        bounds,
        &mut out,
    );
    out
}

#[allow(clippy::too_many_arguments)]
fn emit(
    node: NodeId,
    inherited: Option<&ComputedStyle>,
    parent_font_px: f32,
    opacity_factor: f32,
    dom: &dyn DomTree,
    input: &LayoutInput,
    tree: &LayoutTree,
    img_resource: Option<&(dyn Fn(NodeId) -> Option<ResourceId> + Send + Sync)>,
    shaper: &TextShaper,
    bounds: Option<Rect>,
    out: &mut DisplayList,
) {
    match dom.node_kind(node) {
        Some(browser_core::NodeKind::Document) => {
            let mut children: Vec<(usize, NodeId)> =
                dom.child_ids(node).into_iter().enumerate().collect();
            children
                .sort_by_key(|(index, child)| (stacking_z(input.styles.get(child), false), *index));
            for (_, child) in children {
                emit(
                    child,
                    None,
                    16.0,
                    opacity_factor,
                    dom,
                    input,
                    tree,
                    img_resource,
                    shaper,
                    bounds,
                    out,
                );
            }
        }
        Some(browser_core::NodeKind::Element) => {
            let Some(layout_box) = tree.get(node) else {
                return;
            };
            let Some(style_ref) = input.styles.get(&node) else {
                return;
            };
            let mut owned_style = style_ref.clone();
            let own_opacity = if owned_style.opacity.is_finite() {
                owned_style.opacity.clamp(0.0, 1.0)
            } else {
                1.0
            };
            let effective_opacity = (opacity_factor * own_opacity).clamp(0.0, 1.0);
            apply_element_opacity(&mut owned_style, effective_opacity);
            let style = &owned_style;
            if matches!(
                style.visibility,
                browser_css::Visibility::Hidden | browser_css::Visibility::Collapse
            ) {
                // Layout keeps the box; painting skips the subtree
                // (a visibility:visible descendant is not rescued
                // in v1 — documented simplification).
                return;
            }
            let font_px = resolve_font_px(style, parent_font_px, input.viewport);
            let doc_rect = layout_box.rect;
            let rect = shifted(layout_box.rect, input.scroll_y);
            let content = shifted(layout_box.content_rect, input.scroll_y);
            let radii = resolved_radii(style, font_px, input.viewport, rect);
            let box_visible = visible(bounds, doc_rect);

            if let Some(shadow) = style.box_shadow {
                if !shadow.inset && !shadow.color.is_transparent() {
                    let offset_x = resolve_signed_px(shadow.offset_x, font_px, input.viewport);
                    let offset_y = resolve_signed_px(shadow.offset_y, font_px, input.viewport);
                    let spread = resolve_signed_px(shadow.spread, font_px, input.viewport);
                    let blur = resolve_fixed_px(shadow.blur, font_px, input.viewport);
                    let shadow_doc = Rect::new(
                        doc_rect.x + offset_x - spread,
                        doc_rect.y + offset_y - spread,
                        (doc_rect.width + 2.0 * spread).max(0.0),
                        (doc_rect.height + 2.0 * spread).max(0.0),
                    );
                    if !shadow_doc.is_empty() && visible(bounds, shadow_doc) {
                        out.push(DisplayCommand::BoxShadow {
                            rect: shifted(shadow_doc, input.scroll_y),
                            radius: radii.iter().copied().fold(0.0, f32::max),
                            blur,
                            color: shadow.color,
                        });
                    }
                }
            }

            if box_visible && !style.background_color.is_transparent() {
                if radii.iter().any(|radius| *radius > 0.0) {
                    out.push(DisplayCommand::RoundedRectRadii {
                        rect,
                        radii,
                        color: style.background_color,
                    });
                } else {
                    out.push(DisplayCommand::RoundedRect {
                        rect,
                        radius: 0.0,
                        color: style.background_color,
                    });
                }
            }

            let (border_widths, border_colors) = effective_border(style, font_px, input.viewport);
            // CSS background image layer (single layer, no repeat):
            // first declared layer, fitted into the padding box.
            if box_visible {
                if let Some(image) = &style.background_image {
                    if let Some(resource) = input.background_resources.get(&node) {
                        if let Some(&(iw, ih)) = input.background_dims.get(resource) {
                            if iw > 0 && ih > 0 {
                                let area = Rect::new(
                                    rect.x + border_widths[3],
                                    rect.y + border_widths[0],
                                    (rect.width - border_widths[1] - border_widths[3]).max(0.0),
                                    (rect.height - border_widths[0] - border_widths[2]).max(0.0),
                                );
                                let dest = background_dest(area, iw as f32, ih as f32, image);
                                if !dest.is_empty() {
                                    out.push(DisplayCommand::Image {
                                        dest,
                                        resource: *resource,
                                        opacity: effective_opacity,
                                    });
                                }
                            }
                        }
                    }
                }
            }
            if box_visible
                && border_widths.iter().any(|width| *width > 0.0)
                && border_colors.iter().any(|color| !color.is_transparent())
            {
                out.push(DisplayCommand::BorderSides {
                    rect,
                    widths: border_widths,
                    colors: border_colors,
                    radii,
                });
            }

            let clips = style.overflow_hidden || !matches!(style.overflow, Overflow::Visible);
            let content_visible = visible(bounds, layout_box.content_rect);
            if clips {
                // Nothing paints with an empty viewport; skip the pair
                // and the subtree together.
                if bounds.is_none() {
                    return;
                }
                // Clip state is emitted even when the clipped content is
                // offscreen: positioned descendants can still paint, and
                // the pair must stay balanced.
                out.push(DisplayCommand::PushClip { rect: content });
            }

            if content_visible {
                if let Some(callback) = img_resource {
                    if let Some(resource) = callback(node) {
                        out.push(DisplayCommand::Image {
                            dest: content,
                            resource,
                            opacity: effective_opacity,
                        });
                    }
                }
            }

            // Fase 8: draw the current value of text controls inside
            // their box (password masked). Single-line inputs take the
            // first shaped line; textareas may take several. Controls
            // without author background/border get a fallback box first
            // (inside the clip, before text and children).
            if content_visible && content.width > 0.0 && content.height > 0.0 {
                if let Some(tag) = dom.element_tag_name(node) {
                    let type_attr = dom.element_attribute(node, "type");
                    for command in control_box_commands(
                        &tag,
                        type_attr.as_deref(),
                        style,
                        rect,
                        radii,
                        font_px,
                        input.viewport,
                    ) {
                        out.push(command);
                    }
                    if tag.eq_ignore_ascii_case("input") || tag.eq_ignore_ascii_case("textarea") {
                        let value_attr = dom.element_attribute(node, "value");
                        let placeholder_attr = dom.element_attribute(node, "placeholder");
                        let text_content = dom.text_content(node);
                        let live_value = dom
                            .form_state()
                            .and_then(|state| state.controls.get(&node))
                            .map(|control| control.input_value.clone());
                        let raw_lines = control_text_lines(
                            &tag,
                            type_attr.as_deref(),
                            live_value.as_deref(),
                            value_attr.as_deref(),
                            placeholder_attr.as_deref(),
                            text_content.as_deref(),
                        );
                        let single_line = tag.eq_ignore_ascii_case("input");
                        let mut line_index = 0usize;
                        'lines: for raw in &raw_lines {
                            if raw.is_empty() {
                                if !single_line {
                                    line_index += 1;
                                }
                                continue;
                            }
                            let shape_width = if matches!(
                                style.white_space,
                                WhiteSpace::Nowrap | WhiteSpace::Pre
                            ) {
                                f32::INFINITY
                            } else {
                                content.width
                            };
                            let shaped = shaper.shape(raw, font_px, shape_width);
                            for line in &shaped {
                                let y = content.y
                                    + line_index as f32 * font_px * LINE_HEIGHT_FACTOR
                                    + font_px;
                                if y > content.y + content.height {
                                    break 'lines;
                                }
                                let line_top_doc = layout_box.content_rect.y
                                    + line_index as f32 * font_px * LINE_HEIGHT_FACTOR;
                                if style.color.a > 0
                                    && line_visible(
                                        bounds,
                                        line_top_doc,
                                        font_px * LINE_HEIGHT_FACTOR,
                                    )
                                {
                                    out.push(DisplayCommand::TextRun {
                                        x: content.x,
                                        y,
                                        text: line.text.clone(),
                                        color: style.color,
                                        font_size: font_px,
                                    });
                                }
                                line_index += 1;
                                if single_line {
                                    break 'lines;
                                }
                            }
                        }
                    }
                }
            }

            // Text controls draw their value (or placeholder) above;
            // their child text nodes are that same value, so recursing
            // would paint it twice.
            let skip_children = matches!(
                dom.element_tag_name(node).as_deref(),
                Some(tag)
                    if tag.eq_ignore_ascii_case("input")
                        || tag.eq_ignore_ascii_case("textarea")
            );
            if skip_children {
                if clips {
                    out.push(DisplayCommand::PopClip);
                }
                return;
            }
            let parent_is_flex_or_grid =
                matches!(style.display, CssDisplay::Flex | CssDisplay::Grid);
            let mut children: Vec<(usize, NodeId)> =
                dom.child_ids(node).into_iter().enumerate().collect();
            children.sort_by_key(|(index, child)| {
                (
                    stacking_z(input.styles.get(child), parent_is_flex_or_grid),
                    *index,
                )
            });
            for (_, child) in children {
                emit(
                    child,
                    Some(style),
                    font_px,
                    effective_opacity,
                    dom,
                    input,
                    tree,
                    img_resource,
                    shaper,
                    bounds,
                    out,
                );
            }

            if clips {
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
            if content.width <= 0.0 || !visible(bounds, layout_box.content_rect) {
                return;
            }
            let raw_text = dom.text_content(node).unwrap_or_default();
            let collapsed = raw_text.split_whitespace().collect::<Vec<_>>().join(" ");
            if collapsed.is_empty() || style.color.a == 0 {
                return;
            }
            let shape_width = if matches!(style.white_space, WhiteSpace::Nowrap | WhiteSpace::Pre) {
                f32::INFINITY
            } else {
                content.width
            };
            let lines = shaper.shape(&collapsed, font_px, shape_width);
            for (index, line) in lines.iter().enumerate() {
                let line_top =
                    layout_box.content_rect.y + index as f32 * font_px * LINE_HEIGHT_FACTOR;
                if !line_visible(bounds, line_top, font_px * LINE_HEIGHT_FACTOR) {
                    continue;
                }
                let align_offset = match style.text_align {
                    TextAlign::Center => ((content.width - line.width) / 2.0).max(0.0),
                    TextAlign::End | TextAlign::Right => (content.width - line.width).max(0.0),
                    _ => 0.0,
                };
                if input.selection.contains(&node) {
                    out.push(DisplayCommand::RoundedRect {
                        rect: Rect::new(
                            content.x + align_offset,
                            content.y + index as f32 * font_px * LINE_HEIGHT_FACTOR,
                            line.width,
                            font_px * LINE_HEIGHT_FACTOR,
                        ),
                        radius: 0.0,
                        color: browser_core::Color::from_rgba(90, 140, 255, 110),
                    });
                }
                out.push(DisplayCommand::TextRun {
                    x: content.x + align_offset,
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

#[cfg(test)]
mod control_text_tests {
    use browser_core::{Color, Rect, Size};
    use browser_css::{ComputedStyle, LengthValue};
    use browser_paint::DisplayCommand;

    use super::{control_box_commands, control_text_lines};

    #[test]
    fn password_values_are_masked() {
        let lines = control_text_lines("input", Some("password"), Some("s3cret"), None, None, None);
        assert_eq!(lines, vec!["••••••"]);
        let from_attr =
            control_text_lines("input", Some("PASSWORD"), None, Some("abc"), None, None);
        assert_eq!(from_attr, vec!["•••"]);
    }

    #[test]
    fn text_input_prefers_live_value_then_attribute() {
        assert_eq!(
            control_text_lines(
                "input",
                Some("text"),
                Some("live"),
                Some("attr"),
                None,
                None
            ),
            vec!["live"]
        );
        assert_eq!(
            control_text_lines("input", None, None, Some("attr"), None, None),
            vec!["attr"]
        );
        assert_eq!(
            control_text_lines("input", Some("text"), Some(""), Some("attr"), None, None),
            vec![""]
        );
    }

    #[test]
    fn non_text_controls_and_other_tags_have_no_lines() {
        for kind in ["checkbox", "radio", "button", "submit", "hidden"] {
            assert!(
                control_text_lines("input", Some(kind), Some("x"), None, None, None).is_empty()
            );
        }
        assert!(control_text_lines("div", None, Some("x"), None, None, None).is_empty());
    }

    #[test]
    fn unstyled_text_input_gets_white_fill_then_gray_fallback_border() {
        let style = ComputedStyle::default();
        let rect = Rect::new(10.0, 20.0, 120.0, 24.0);
        let commands = control_box_commands(
            "input",
            Some("text"),
            &style,
            rect,
            [0.0; 4],
            16.0,
            Size::new(800.0, 600.0),
        );
        assert_eq!(
            commands,
            vec![
                DisplayCommand::RoundedRect {
                    rect,
                    radius: 0.0,
                    color: Color::WHITE,
                },
                DisplayCommand::BorderSides {
                    rect,
                    widths: [1.0; 4],
                    colors: [Color::from_rgba(160, 160, 160, 255); 4],
                    radii: [0.0; 4],
                },
            ]
        );
    }

    #[test]
    fn control_box_honors_styled_background_border_and_radii() {
        // Styled background + border were already emitted by the
        // element path: no fallback commands (no double-draw).
        let style = ComputedStyle {
            background_color: Color::from_rgba(10, 20, 30, 255),
            border_width: LengthValue::Px(2.0),
            ..ComputedStyle::default()
        };
        let rect = Rect::new(0.0, 0.0, 100.0, 20.0);
        assert!(control_box_commands(
            "textarea",
            None,
            &style,
            rect,
            [0.0; 4],
            16.0,
            Size::new(800.0, 600.0),
        )
        .is_empty());

        // Unstyled button: light-gray fill only, honoring radii.
        let commands = control_box_commands(
            "button",
            None,
            &ComputedStyle::default(),
            rect,
            [4.0; 4],
            16.0,
            Size::new(800.0, 600.0),
        );
        assert_eq!(
            commands,
            vec![DisplayCommand::RoundedRectRadii {
                rect,
                radii: [4.0; 4],
                color: Color::from_rgba(240, 240, 240, 255),
            }]
        );
    }

    #[test]
    fn control_box_skips_excluded_types_other_tags_and_degenerate_rects() {
        let style = ComputedStyle::default();
        let rect = Rect::new(0.0, 0.0, 100.0, 20.0);
        let viewport = Size::new(800.0, 600.0);
        for kind in ["checkbox", "radio", "button", "submit", "reset", "hidden"] {
            assert!(
                control_box_commands("input", Some(kind), &style, rect, [0.0; 4], 16.0, viewport)
                    .is_empty(),
                "input type {kind} must not get a text-control box"
            );
        }
        assert!(
            control_box_commands("div", None, &style, rect, [0.0; 4], 16.0, viewport).is_empty()
        );
        assert!(control_box_commands(
            "select",
            None,
            &style,
            Rect::new(0.0, 0.0, 0.0, 20.0),
            [0.0; 4],
            16.0,
            Size::new(800.0, 600.0),
        )
        .is_empty());
    }

    #[test]
    fn control_placeholder_shows_only_when_value_empty() {
        assert_eq!(
            control_text_lines("input", None, None, None, Some("Cari"), None),
            vec!["Cari"]
        );
        assert_eq!(
            control_text_lines("input", None, Some("typed"), None, Some("Cari"), None),
            vec!["typed"]
        );
        assert_eq!(
            control_text_lines("input", None, None, Some("attr"), Some("Cari"), None),
            vec!["attr"]
        );
        assert_eq!(
            control_text_lines("textarea", None, None, None, Some("Cari"), Some("isi")),
            vec!["isi"]
        );
        assert_eq!(
            control_text_lines("textarea", None, None, None, Some("Cari"), None),
            vec!["Cari"]
        );
        // Password with a value still masks; empty shows placeholder.
        assert_eq!(
            control_text_lines(
                "input",
                Some("password"),
                Some("rahasia"),
                None,
                Some("Cari"),
                None
            ),
            vec!["•".repeat(7)]
        );
        assert_eq!(
            control_text_lines("input", Some("password"), None, None, Some("Cari"), None),
            vec!["Cari"]
        );
    }

    #[test]
    fn textarea_splits_lines_and_falls_back_to_content() {
        assert_eq!(
            control_text_lines("textarea", None, None, None, None, Some("one\ntwo")),
            vec!["one", "two"]
        );
        assert_eq!(
            control_text_lines("textarea", None, Some("typed"), None, None, Some("initial")),
            vec!["typed"]
        );
    }
}

#[cfg(test)]
mod culling_tests {
    use browser_core::{Rect, Size};

    use super::{cull_bounds, intersects, line_visible, VIEWPORT_OVERSCAN};

    #[test]
    fn cull_bounds_tracks_scroll_and_rejects_empty_viewports() {
        let bounds = cull_bounds(Size::new(800.0, 600.0), 0.0).expect("non-empty viewport");
        assert_eq!(
            bounds,
            Rect::new(
                -VIEWPORT_OVERSCAN,
                -VIEWPORT_OVERSCAN,
                800.0 + 2.0 * VIEWPORT_OVERSCAN,
                600.0 + 2.0 * VIEWPORT_OVERSCAN,
            )
        );
        let scrolled = cull_bounds(Size::new(800.0, 600.0), 100.0).expect("non-empty viewport");
        assert_eq!(scrolled.y, 100.0 - VIEWPORT_OVERSCAN);
        assert_eq!(scrolled.height, bounds.height);

        assert!(cull_bounds(Size::new(0.0, 600.0), 0.0).is_none());
        assert!(cull_bounds(Size::new(800.0, 0.0), 0.0).is_none());
        assert!(cull_bounds(Size::new(800.0, f32::NAN), 0.0).is_none());
        // Negative scroll is clamped to the top rather than shifting up.
        assert_eq!(cull_bounds(Size::new(800.0, 600.0), -50.0), Some(bounds));
    }

    #[test]
    fn intersects_is_strict_on_edges_and_ignores_invalid_rects() {
        let view = Rect::new(0.0, 0.0, 100.0, 100.0);
        assert!(intersects(Rect::new(50.0, 50.0, 100.0, 100.0), view));
        assert!(intersects(Rect::new(-50.0, -50.0, 60.0, 60.0), view));
        // Touching exactly at the edge is not an overlap.
        assert!(!intersects(Rect::new(100.0, 0.0, 10.0, 10.0), view));
        assert!(!intersects(Rect::new(0.0, -10.0, 10.0, 10.0), view));
        assert!(!intersects(Rect::new(0.0, 0.0, 0.0, 10.0), view));
        assert!(!intersects(Rect::new(f32::NAN, 0.0, 10.0, 10.0), view));
    }

    #[test]
    fn line_visibility_uses_vertical_span() {
        let bounds = cull_bounds(Size::new(800.0, 600.0), 0.0);
        let bottom = bounds.expect("non-empty viewport").bottom();
        assert!(line_visible(bounds, 0.0, 20.0));
        assert!(line_visible(bounds, bottom - 1.0, 20.0));
        assert!(!line_visible(bounds, bottom, 20.0));
        assert!(!line_visible(None, 0.0, 20.0));
        assert!(!line_visible(bounds, 0.0, 0.0));
    }
}

//! `taffy`-backed layout engine.
//!
//! Mapping notes (Fase 3 approximations, by design):
//! - `inline`/`inline-block` elements participate as block-level boxes
//!   (taffy has no inline layout); real inline layout is a later phase.
//! - `rem` resolves against a fixed 16px root font size.
//! - `LayoutBox` rects are in DOCUMENT coordinates; the display list
//!   (see `display_list`) shifts them by `-scroll_y`.
//! - `<img>` resource identity cannot be seen through the frozen
//!   `DomTree` trait, so it arrives via an optional constructor
//!   callback owned by the caller (adapter layer).

use std::sync::Arc;

use browser_core::{DomTree, NodeId, NodeKind, Rect, ResourceId, ResourceLimits, Size};
use browser_css::{
    AlignItems as CssAlignItems, BoxSizing as CssBoxSizing, ComputedStyle, Display as CssDisplay,
    FlexDirection as CssFlexDirection, GridTrack, JustifyContent as CssJustifyContent,
    JustifyItems as CssJustifyItems, LengthValue, Overflow as CssOverflow, Position as CssPosition,
    StyleMap,
};
use taffy::style_helpers::{auto, fr, length as taffy_length, minmax, percent as taffy_percent};
use taffy::{
    AlignItems as TaffyAlignItems, AvailableSpace, BoxSizing as TaffyBoxSizing,
    Dimension as TaffyDimension, Display as TaffyDisplay, FlexDirection as TaffyFlexDirection,
    FlexWrap as TaffyFlexWrap, GridTemplateComponent, JustifyContent as TaffyJustifyContent,
    LengthPercentage as TaffyLengthPercentage, LengthPercentageAuto as TaffyLengthPercentageAuto,
    Overflow as TaffyOverflow, Point as TaffyPoint, Position as TaffyPosition, Rect as TaffyRect,
    Size as TaffySize, Style as TaffyStyle, TaffyTree,
};

use super::display_list::{build_display_list, effective_border, resolve_font_px, stacking_z};
use super::text_shaper::{TextShaper, LINE_HEIGHT_FACTOR};
use super::{LayoutBox, LayoutEngine, LayoutError, LayoutFrame, LayoutInput, LayoutTree};

/// Per-node measure context stored in the taffy tree. `Element`
/// contexts measure as zero content size (containers are never
/// measured; empty element leaves get their size from style via
/// `taffy::compute_leaf_layout`); `Text` contexts carry the collapsed
/// text and resolved font size for the text shaper.
#[derive(Clone, Debug)]
enum MeasureCtx {
    Element,
    Text {
        text: String,
        font_size_px: f32,
        nowrap: bool,
        trailing_space: bool,
    },
}

type Tree = TaffyTree<MeasureCtx>;

fn taffy_err(context: &str, err: taffy::TaffyError) -> LayoutError {
    LayoutError::InvalidInput(format!("{context}: {err}"))
}

/// Sanitizes a resolved length: non-finite becomes 0; negatives are
/// clamped to 0 unless `clamp_nonnegative` is false (margins/insets).
fn clean_length(value: f32, clamp_nonnegative: bool) -> f32 {
    if !value.is_finite() {
        0.0
    } else if clamp_nonnegative {
        value.max(0.0)
    } else {
        value
    }
}

/// Converts a CSS percentage number (0..=100 scale) to taffy's
/// 0..=1 fraction, sanitized like [`clean_length`].
fn clean_percent(percent: f32, clamp_nonnegative: bool) -> f32 {
    clean_length(percent / 100.0, clamp_nonnegative)
}

fn resolved_px(value: &LengthValue, font_px: f32, viewport: Size) -> f32 {
    // Em is element-font-relative; Rem is fixed at the 16px root.
    // (LengthValue::resolve conflates them, so match explicitly.
    // Percent/Auto are handled by callers before reaching here.)
    let resolved = match value {
        LengthValue::Auto | LengthValue::Percent(_) => None,
        LengthValue::Px(px) => Some(*px),
        LengthValue::Em(em) => Some(em * font_px),
        LengthValue::Rem(rem) => Some(rem * 16.0),
        LengthValue::Vw(vw) => Some(vw / 100.0 * viewport.width),
        LengthValue::Vh(vh) => Some(vh / 100.0 * viewport.height),
    };
    match resolved {
        Some(value) if value.is_finite() => value,
        _ => 0.0,
    }
}

fn dim_from_value(
    value: &LengthValue,
    font_px: f32,
    viewport: Size,
    clamp_nonnegative: bool,
) -> TaffyDimension {
    match value {
        LengthValue::Auto => TaffyDimension::auto(),
        LengthValue::Percent(percent) => {
            TaffyDimension::percent(clean_percent(*percent, clamp_nonnegative))
        }
        _ => TaffyDimension::length(clean_length(
            resolved_px(value, font_px, viewport),
            clamp_nonnegative,
        )),
    }
}

fn lpa_from_value(
    value: &LengthValue,
    font_px: f32,
    viewport: Size,
    clamp_nonnegative: bool,
) -> TaffyLengthPercentageAuto {
    match value {
        LengthValue::Auto => TaffyLengthPercentageAuto::auto(),
        LengthValue::Percent(percent) => {
            TaffyLengthPercentageAuto::percent(clean_percent(*percent, clamp_nonnegative))
        }
        _ => TaffyLengthPercentageAuto::length(clean_length(
            resolved_px(value, font_px, viewport),
            clamp_nonnegative,
        )),
    }
}

fn lp_from_value(value: &LengthValue, font_px: f32, viewport: Size) -> TaffyLengthPercentage {
    match value {
        LengthValue::Auto => TaffyLengthPercentage::length(0.0),
        LengthValue::Percent(percent) => {
            TaffyLengthPercentage::percent(clean_percent(*percent, true))
        }
        _ => {
            TaffyLengthPercentage::length(clean_length(resolved_px(value, font_px, viewport), true))
        }
    }
}

fn taffy_overflow(value: CssOverflow) -> TaffyOverflow {
    match value {
        CssOverflow::Visible => TaffyOverflow::Visible,
        CssOverflow::Hidden => TaffyOverflow::Hidden,
        CssOverflow::Scroll => TaffyOverflow::Scroll,
        // taffy has no `auto`; `hidden` is the closest scroll
        // container that does not reserve scrollbar space.
        CssOverflow::Auto => TaffyOverflow::Hidden,
    }
}

/// Maps CSS `grid-template-*` tracks to taffy components (Fase 8).
/// Lengths resolve to pixels (percentages stay relative); invalid
/// values clamp to zero through the shared cleaners.
fn grid_tracks_to_taffy<S: taffy::style::CheapCloneStr>(
    tracks: &[GridTrack],
    font_px: f32,
    viewport: Size,
) -> Vec<GridTemplateComponent<S>> {
    tracks
        .iter()
        .map(|track| {
            let sizing = match track {
                GridTrack::Auto => auto(),
                GridTrack::Fr(flex) => fr(f64::from(*flex)),
                GridTrack::Length(LengthValue::Percent(percent)) => {
                    taffy_percent(clean_percent(*percent / 100.0, true))
                }
                GridTrack::Length(value) => {
                    taffy_length(clean_length(resolved_px(value, font_px, viewport), true))
                }
            };
            GridTemplateComponent::Single(sizing)
        })
        .collect()
}

/// True when a block/inline-block parent contains only inline-level
/// element children (at least two): taffy has no inline formatting
/// context, so flowing those children in a wrapping flex row is
/// the closest approximation (e.g. a line of text + links).
fn inline_row_parent(
    dom: &dyn DomTree,
    node: NodeId,
    style: &ComputedStyle,
    styles: &StyleMap,
) -> bool {
    if !matches!(style.display, CssDisplay::Block | CssDisplay::InlineBlock) {
        return false;
    }
    // Never flexify form/table internals or containers without
    // direct text (control clusters keep block flow).
    if let Some(tag) = dom.element_tag_name(node) {
        let lowered = tag.to_ascii_lowercase();
        if matches!(
            lowered.as_str(),
            "form"
                | "fieldset"
                | "table"
                | "thead"
                | "tbody"
                | "tfoot"
                | "tr"
                | "td"
                | "th"
                | "select"
                | "ul"
                | "ol"
                | "dl"
        ) {
            return false;
        }
    }
    let has_direct_text = dom.child_ids(node).iter().any(|child| {
        matches!(dom.node_kind(*child), Some(NodeKind::Text))
            && dom
                .text_content(*child)
                .is_some_and(|text| !collapsed_text(&text).is_empty())
    });
    let mut inline_elements = 0usize;
    let mut pure_inline_elements = 0usize;
    let mut element_children = 0usize;
    for child in dom.child_ids(node) {
        if !matches!(dom.node_kind(child), Some(NodeKind::Element)) {
            continue;
        }
        let Some(child_style) = styles.get(&child) else {
            continue;
        };
        if matches!(child_style.display, CssDisplay::None) {
            continue;
        }
        element_children += 1;
        match child_style.display {
            CssDisplay::None => {}
            CssDisplay::Inline => {
                inline_elements += 1;
                pure_inline_elements += 1;
            }
            CssDisplay::InlineBlock | CssDisplay::InlineFlex => {
                inline_elements += 1;
            }
            _ => return false,
        }
    }
    // Inline flow needs either direct text beside inline elements,
    // or a single inline child (span wrappers sizing to content).
    inline_elements >= 1
        && (has_direct_text || (element_children == 1 && pure_inline_elements == 1))
}

fn build_taffy_style(style: &ComputedStyle, font_px: f32, viewport: Size) -> TaffyStyle {
    let mut taffy_style = TaffyStyle {
        display: match style.display {
            CssDisplay::Flex | CssDisplay::InlineFlex => TaffyDisplay::Flex,
            CssDisplay::Grid | CssDisplay::InlineGrid => TaffyDisplay::Grid,
            CssDisplay::None => TaffyDisplay::None,
            CssDisplay::Block | CssDisplay::Inline | CssDisplay::InlineBlock => TaffyDisplay::Block,
        },
        ..TaffyStyle::default()
    };
    if matches!(style.display, CssDisplay::Grid | CssDisplay::InlineGrid) {
        // Fase 8: honor grid-template-* tracks when declared; otherwise
        // fall back to one flexible column with implicit auto rows,
        // which also approximates a basic table.
        let column_count =
            (style.grid_template_column_count as usize).min(style.grid_template_columns.len());
        let columns = grid_tracks_to_taffy(
            &style.grid_template_columns[..column_count],
            font_px,
            viewport,
        );
        if columns.is_empty() {
            taffy_style.grid_template_columns =
                vec![GridTemplateComponent::Single(minmax(auto(), fr(1.0)))];
        } else {
            taffy_style.grid_template_columns = columns;
        }
        let row_count =
            (style.grid_template_row_count as usize).min(style.grid_template_rows.len());
        let rows = grid_tracks_to_taffy(&style.grid_template_rows[..row_count], font_px, viewport);
        if !rows.is_empty() {
            taffy_style.grid_template_rows = rows;
        }
    }
    taffy_style.position = match style.position {
        CssPosition::Static => TaffyPosition::Static,
        CssPosition::Relative => TaffyPosition::Relative,
        CssPosition::Absolute => TaffyPosition::Absolute,
        CssPosition::Fixed => TaffyPosition::Fixed,
        CssPosition::Sticky => TaffyPosition::Sticky,
    };
    if !matches!(style.position, CssPosition::Static) {
        taffy_style.inset = TaffyRect {
            top: lpa_from_value(&style.top, font_px, viewport, false),
            right: lpa_from_value(&style.right, font_px, viewport, false),
            bottom: lpa_from_value(&style.bottom, font_px, viewport, false),
            left: lpa_from_value(&style.left, font_px, viewport, false),
        };
    }
    taffy_style.size = TaffySize {
        width: dim_from_value(&style.width, font_px, viewport, true),
        height: dim_from_value(&style.height, font_px, viewport, true),
    };
    taffy_style.min_size = TaffySize {
        width: lpa_from_value(&style.min_width, font_px, viewport, true),
        height: lpa_from_value(&style.min_height, font_px, viewport, true),
    };
    if matches!(
        style.display,
        CssDisplay::InlineBlock | CssDisplay::InlineFlex
    ) && matches!(style.height, LengthValue::Auto)
        && matches!(style.min_height, LengthValue::Auto)
    {
        // Form controls (input/button/select) are inline-block leaves in
        // UA styles; without a UA stylesheet, give them one line of
        // height so empty controls stay visible and hit-testable.
        taffy_style.min_size.height =
            TaffyLengthPercentageAuto::length(clean_length(font_px * LINE_HEIGHT_FACTOR, true));
    }
    taffy_style.max_size = TaffySize {
        width: lpa_from_value(&style.max_width, font_px, viewport, true),
        height: lpa_from_value(&style.max_height, font_px, viewport, true),
    };
    taffy_style.margin = TaffyRect {
        top: lpa_from_value(&style.margin[0], font_px, viewport, false),
        right: lpa_from_value(&style.margin[1], font_px, viewport, false),
        bottom: lpa_from_value(&style.margin[2], font_px, viewport, false),
        left: lpa_from_value(&style.margin[3], font_px, viewport, false),
    };
    taffy_style.padding = TaffyRect {
        top: lp_from_value(&style.padding[0], font_px, viewport),
        right: lp_from_value(&style.padding[1], font_px, viewport),
        bottom: lp_from_value(&style.padding[2], font_px, viewport),
        left: lp_from_value(&style.padding[3], font_px, viewport),
    };
    let (border_widths, _) = effective_border(style, font_px, viewport);
    taffy_style.border = TaffyRect {
        top: TaffyLengthPercentage::length(border_widths[0]),
        right: TaffyLengthPercentage::length(border_widths[1]),
        bottom: TaffyLengthPercentage::length(border_widths[2]),
        left: TaffyLengthPercentage::length(border_widths[3]),
    };
    taffy_style.box_sizing = match style.box_sizing {
        CssBoxSizing::ContentBox => TaffyBoxSizing::ContentBox,
        CssBoxSizing::BorderBox => TaffyBoxSizing::BorderBox,
    };
    taffy_style.flex_direction = match style.flex_direction {
        CssFlexDirection::Row => TaffyFlexDirection::Row,
        CssFlexDirection::Column => TaffyFlexDirection::Column,
        CssFlexDirection::RowReverse => TaffyFlexDirection::RowReverse,
        CssFlexDirection::ColumnReverse => TaffyFlexDirection::ColumnReverse,
    };
    taffy_style.justify_content = match style.justify_content {
        CssJustifyContent::FlexStart => TaffyJustifyContent::FLEX_START,
        CssJustifyContent::Center => TaffyJustifyContent::CENTER,
        CssJustifyContent::FlexEnd => TaffyJustifyContent::FLEX_END,
        CssJustifyContent::SpaceBetween => TaffyJustifyContent::SPACE_BETWEEN,
        CssJustifyContent::SpaceAround => TaffyJustifyContent::SPACE_AROUND,
        CssJustifyContent::SpaceEvenly => TaffyJustifyContent::SPACE_EVENLY,
    };
    taffy_style.justify_items = match style.justify_items {
        CssJustifyItems::Stretch | CssJustifyItems::Normal => TaffyAlignItems::STRETCH,
        CssJustifyItems::Start | CssJustifyItems::FlexStart => TaffyAlignItems::FLEX_START,
        CssJustifyItems::Center => TaffyAlignItems::CENTER,
        CssJustifyItems::End | CssJustifyItems::FlexEnd => TaffyAlignItems::FLEX_END,
    };
    taffy_style.align_items = match style.align_items {
        CssAlignItems::Stretch => TaffyAlignItems::STRETCH,
        CssAlignItems::FlexStart => TaffyAlignItems::FLEX_START,
        CssAlignItems::Center => TaffyAlignItems::CENTER,
        CssAlignItems::FlexEnd => TaffyAlignItems::FLEX_END,
        CssAlignItems::Baseline => TaffyAlignItems::BASELINE,
    };
    taffy_style.flex_grow = if style.flex_grow.is_finite() && style.flex_grow >= 0.0 {
        style.flex_grow
    } else {
        0.0
    };
    taffy_style.flex_basis = dim_from_value(&style.flex_basis, font_px, viewport, true);
    taffy_style.flex_shrink = if style.flex_shrink.is_finite() && style.flex_shrink >= 0.0 {
        style.flex_shrink
    } else {
        1.0
    };
    let gap = lp_from_value(&style.gap, font_px, viewport);
    taffy_style.gap = TaffySize {
        width: gap,
        height: gap,
    };
    let mapped = taffy_overflow(style.overflow);
    let mut overflow = TaffyPoint {
        x: mapped,
        y: mapped,
    };
    if style.overflow_hidden && matches!(style.overflow, CssOverflow::Visible) {
        // Legacy flag: `overflow: hidden` on either axis.
        overflow = TaffyPoint {
            x: TaffyOverflow::Hidden,
            y: TaffyOverflow::Hidden,
        };
    }
    taffy_style.overflow = overflow;
    taffy_style
}

/// Tag-driven UA layout approximations. There is no UA stylesheet and
/// `browser-css` carries no table display keywords, so table and
/// form-control defaults live here. Author-declared display and size
/// values win over every default.
fn apply_ua_layout_defaults(
    dom: &dyn DomTree,
    node: NodeId,
    style: &ComputedStyle,
    font_px: f32,
    taffy_style: &mut TaffyStyle,
) {
    let Some(tag) = dom.element_tag_name(node) else {
        return;
    };
    let line_height = clean_length(font_px * LINE_HEIGHT_FACTOR, true);
    match tag.to_ascii_lowercase().as_str() {
        // No native table layout: approximate a table as a one-column
        // grid, rows as flex rows, and cells as equal-width items.
        "table" => {
            if matches!(taffy_style.display, TaffyDisplay::Block) {
                taffy_style.display = TaffyDisplay::Grid;
                if taffy_style.grid_template_columns.is_empty() {
                    taffy_style.grid_template_columns =
                        vec![GridTemplateComponent::Single(minmax(auto(), fr(1.0)))];
                }
            }
        }
        "tr" => {
            if matches!(taffy_style.display, TaffyDisplay::Block) {
                taffy_style.display = TaffyDisplay::Flex;
                taffy_style.flex_direction = TaffyFlexDirection::Row;
            }
        }
        "td" | "th" => {
            if taffy_style.display != TaffyDisplay::None {
                if taffy_style.flex_grow <= 0.0 {
                    taffy_style.flex_grow = 1.0;
                }
                if taffy_style.flex_basis.is_auto() {
                    taffy_style.flex_basis = TaffyDimension::length(0.0);
                }
            }
        }
        // Form controls: intrinsic defaults for an inline-block-ish box.
        // Widths shrink-wrap (fit-content) instead of filling the parent.
        "input" => {
            let kind = dom
                .element_attribute(node, "type")
                .unwrap_or_default()
                .to_ascii_lowercase();
            if kind == "checkbox" || kind == "radio" {
                if matches!(style.width, LengthValue::Auto) {
                    taffy_style.size.width = TaffyDimension::fit_content();
                    if matches!(style.min_width, LengthValue::Auto) {
                        taffy_style.min_size.width = TaffyLengthPercentageAuto::length(13.0);
                    }
                }
                if matches!(style.height, LengthValue::Auto) {
                    taffy_style.size.height = TaffyDimension::fit_content();
                    if matches!(style.min_height, LengthValue::Auto) {
                        taffy_style.min_size.height = TaffyLengthPercentageAuto::length(13.0);
                    }
                }
            } else {
                if matches!(style.width, LengthValue::Auto) {
                    taffy_style.size.width = TaffyDimension::fit_content();
                    if matches!(style.min_width, LengthValue::Auto) {
                        taffy_style.min_size.width =
                            TaffyLengthPercentageAuto::length(clean_length(font_px * 10.0, true));
                    }
                }
                if matches!(style.height, LengthValue::Auto)
                    && matches!(style.min_height, LengthValue::Auto)
                {
                    taffy_style.min_size.height = TaffyLengthPercentageAuto::length(line_height);
                }
            }
        }
        "textarea" => {
            if matches!(style.width, LengthValue::Auto) {
                taffy_style.size.width = TaffyDimension::fit_content();
                if matches!(style.min_width, LengthValue::Auto) {
                    taffy_style.min_size.width =
                        TaffyLengthPercentageAuto::length(clean_length(font_px * 10.0, true));
                }
            }
            if matches!(style.height, LengthValue::Auto)
                && matches!(style.min_height, LengthValue::Auto)
            {
                taffy_style.min_size.height =
                    TaffyLengthPercentageAuto::length(clean_length(line_height * 2.0, true));
            }
        }
        "button" => {
            if matches!(style.width, LengthValue::Auto) {
                taffy_style.size.width = TaffyDimension::fit_content();
            }
            if matches!(style.height, LengthValue::Auto)
                && matches!(style.min_height, LengthValue::Auto)
            {
                taffy_style.min_size.height = TaffyLengthPercentageAuto::length(line_height);
            }
        }
        "select" => {
            if matches!(style.width, LengthValue::Auto) {
                taffy_style.size.width = TaffyDimension::fit_content();
                if matches!(style.min_width, LengthValue::Auto) {
                    taffy_style.min_size.width =
                        TaffyLengthPercentageAuto::length(clean_length(font_px * 5.0, true));
                }
            }
            if matches!(style.height, LengthValue::Auto)
                && matches!(style.min_height, LengthValue::Auto)
            {
                taffy_style.min_size.height = TaffyLengthPercentageAuto::length(line_height);
            }
        }
        "img" | "svg" => {
            let parse_attr_dim = |name: &str| -> Option<f32> {
                dom.element_attribute(node, name)
                    .and_then(|value| {
                        value
                            .trim()
                            .trim_end_matches("px")
                            .trim()
                            .parse::<f32>()
                            .ok()
                    })
                    .filter(|value| value.is_finite() && *value > 0.0)
            };
            let width_attr = parse_attr_dim("width");
            let height_attr = parse_attr_dim("height");
            if matches!(style.width, LengthValue::Auto) {
                if let Some(width) = width_attr {
                    taffy_style.size.width = TaffyDimension::length(clean_length(width, true));
                }
            }
            if matches!(style.height, LengthValue::Auto) {
                if let Some(height) = height_attr {
                    taffy_style.size.height = TaffyDimension::length(clean_length(height, true));
                }
            }
            if tag.eq_ignore_ascii_case("svg") {
                let view_box = dom
                    .element_attribute(node, "viewBox")
                    .or_else(|| dom.element_attribute(node, "viewbox"));
                if let Some(view_box) = view_box {
                    let parts: Vec<f32> = view_box
                        .split([' ', ',', '\t'])
                        .filter_map(|part| part.parse().ok())
                        .collect();
                    if parts.len() == 4 && parts[2] > 0.0 && parts[3] > 0.0 {
                        let ratio_h = parts[3] / parts[2];
                        let have_w =
                            !matches!(style.width, LengthValue::Auto) || width_attr.is_some();
                        let have_h =
                            !matches!(style.height, LengthValue::Auto) || height_attr.is_some();
                        if have_w && !have_h {
                            if let Some(width) = width_attr {
                                taffy_style.size.height =
                                    TaffyDimension::length(clean_length(width * ratio_h, true));
                            }
                        } else if have_h && !have_w {
                            if let Some(height) = height_attr {
                                taffy_style.size.width =
                                    TaffyDimension::length(clean_length(height / ratio_h, true));
                            }
                        } else if !have_w && !have_h {
                            // No CSS size and no attributes: use the
                            // replaced-element default (300px longest
                            // side, ratio preserved) instead of the
                            // raw viewBox size — a 960-unit icon
                            // viewBox must not become a 960px box.
                            let scale = (300.0 / parts[2]).min(300.0 / parts[3]).min(1.0);
                            taffy_style.size.width =
                                TaffyDimension::length(clean_length(parts[2] * scale, true));
                            taffy_style.size.height =
                                TaffyDimension::length(clean_length(parts[3] * scale, true));
                        }
                    }
                }
            }
        }
        _ => {}
    }
}

fn collapsed_text(raw: &str) -> String {
    raw.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Layout engine backed by `taffy`. Taffy types stay internal.
pub struct TaffyLayoutEngine {
    limits: ResourceLimits,
    shaper: Arc<TextShaper>,
    img_resource: Option<Arc<dyn Fn(NodeId) -> Option<ResourceId> + Send + Sync>>,
}

impl TaffyLayoutEngine {
    /// Creates an engine with default limits and no image callback.
    #[must_use]
    pub fn new() -> Self {
        Self::with_limits(ResourceLimits::default())
    }

    /// Creates an engine with explicit resource limits.
    #[must_use]
    pub fn with_limits(limits: ResourceLimits) -> Self {
        Self {
            limits,
            shaper: Arc::new(TextShaper::new()),
            img_resource: None,
        }
    }

    /// Creates an engine whose `<img>` elements resolve to resources
    /// through `img_resource` (the callback decides which nodes are
    /// images; `DomTree` exposes no attributes).
    #[must_use]
    pub fn new_with_img_resource(
        limits: ResourceLimits,
        img_resource: Arc<dyn Fn(NodeId) -> Option<ResourceId> + Send + Sync>,
    ) -> Self {
        Self {
            limits,
            shaper: Arc::new(TextShaper::new()),
            img_resource: Some(img_resource),
        }
    }

    /// Crate-internal accessor for the shared text shaper.
    pub(crate) fn shaper(&self) -> &TextShaper {
        &self.shaper
    }

    /// Crate-internal accessor for the optional `<img>` callback.
    pub(crate) fn img_callback(
        &self,
    ) -> Option<&(dyn Fn(NodeId) -> Option<ResourceId> + Send + Sync)> {
        self.img_resource.as_deref()
    }

    #[allow(clippy::too_many_arguments)]
    fn build_node(
        &self,
        dom: &dyn DomTree,
        node: NodeId,
        parent_font_px: f32,
        depth: usize,
        count: &mut usize,
        tree: &mut Tree,
        styles: &StyleMap,
        viewport: Size,
    ) -> Result<Option<taffy::NodeId>, LayoutError> {
        *count = count.saturating_add(1);
        if *count > self.limits.max_dom_nodes {
            return Err(LayoutError::LimitExceeded {
                limit: "max_dom_nodes",
                max: self.limits.max_dom_nodes,
            });
        }
        if depth > self.limits.max_dom_depth {
            return Err(LayoutError::LimitExceeded {
                limit: "max_dom_depth",
                max: self.limits.max_dom_depth,
            });
        }

        match dom.node_kind(node) {
            Some(NodeKind::Document) => {
                let mut child_ids: Vec<taffy::NodeId> = Vec::new();
                for child in dom.child_ids(node) {
                    if let Some(child_taffy) = self.build_node(
                        dom,
                        child,
                        16.0,
                        depth.saturating_add(1),
                        count,
                        tree,
                        styles,
                        viewport,
                    )? {
                        child_ids.push(child_taffy);
                    }
                }
                let container_style = TaffyStyle {
                    display: TaffyDisplay::Block,
                    ..TaffyStyle::default()
                };
                // `new_with_children` has no context variant in taffy
                // 0.17; containers get their context afterwards via
                // `set_node_context` (containers are never measured).
                let created = if child_ids.is_empty() {
                    tree.new_leaf_with_context(container_style, MeasureCtx::Element)
                } else {
                    let container = tree
                        .new_with_children(container_style, &child_ids)
                        .map_err(|err| taffy_err("create container", err))?;
                    tree.set_node_context(container, Some(MeasureCtx::Element))
                        .map_err(|err| taffy_err("set container context", err))?;
                    Ok(container)
                };
                Ok(Some(
                    created.map_err(|err| taffy_err("create container", err))?,
                ))
            }
            Some(NodeKind::Element) => {
                let style = styles.get(&node).ok_or(LayoutError::MissingStyle(node))?;
                if matches!(style.display, CssDisplay::None) {
                    return Ok(None);
                }
                let font_px = resolve_font_px(style, parent_font_px, viewport);
                let mut child_ids: Vec<taffy::NodeId> = Vec::new();
                let mut dom_child_ids: Vec<NodeId> = Vec::new();
                for child in dom.child_ids(node) {
                    if let Some(child_taffy) = self.build_node(
                        dom,
                        child,
                        font_px,
                        depth.saturating_add(1),
                        count,
                        tree,
                        styles,
                        viewport,
                    )? {
                        child_ids.push(child_taffy);
                        dom_child_ids.push(child);
                    }
                }
                let mut taffy_style = build_taffy_style(style, font_px, viewport);
                apply_ua_layout_defaults(dom, node, style, font_px, &mut taffy_style);
                if inline_row_parent(dom, node, style, styles) {
                    taffy_style.display = TaffyDisplay::Flex;
                    taffy_style.flex_direction = TaffyFlexDirection::Row;
                    taffy_style.flex_wrap = TaffyFlexWrap::Wrap;
                    if matches!(style.text_align, browser_css::TextAlign::Center) {
                        taffy_style.justify_content = TaffyJustifyContent::CENTER;
                    }
                    // Element items keep max-content width (a
                    // shrinking anchor would wrap its label
                    // mid-line); text items may shrink and wrap
                    // internally like inline fragments do.
                    for (dom_child, child_id) in dom_child_ids.iter().zip(child_ids.iter()) {
                        if let Ok(existing) = tree.style(*child_id) {
                            let mut child_style = existing.clone();
                            child_style.flex_shrink =
                                if matches!(dom.node_kind(*dom_child), Some(NodeKind::Text)) {
                                    1.0
                                } else {
                                    0.0
                                };
                            let _ = tree.set_style(*child_id, child_style);
                        }
                    }
                }
                let created = if child_ids.is_empty() {
                    tree.new_leaf_with_context(taffy_style, MeasureCtx::Element)
                } else {
                    let container = tree
                        .new_with_children(taffy_style, &child_ids)
                        .map_err(|err| taffy_err("create element", err))?;
                    tree.set_node_context(container, Some(MeasureCtx::Element))
                        .map_err(|err| taffy_err("set element context", err))?;
                    Ok(container)
                };
                Ok(Some(
                    created.map_err(|err| taffy_err("create element", err))?,
                ))
            }
            Some(NodeKind::Text) => {
                let raw = dom.text_content(node).unwrap_or_default();
                let text = collapsed_text(&raw);
                let parent_style = dom.parent_id(node).and_then(|parent| styles.get(&parent));
                let flexified_parent = match (dom.parent_id(node), parent_style) {
                    (Some(parent), Some(parent_style)) => {
                        inline_row_parent(dom, parent, parent_style, styles)
                    }
                    _ => false,
                };
                if text.is_empty() {
                    // Whitespace-only separator between inline
                    // items in a flexified row: keep one space leaf
                    // so items don't collide (no uniform flex gap,
                    // which would also space before punctuation).
                    if flexified_parent && raw.chars().any(char::is_whitespace) {
                        let leaf_style = TaffyStyle {
                            display: TaffyDisplay::Block,
                            flex_shrink: 0.0,
                            ..TaffyStyle::default()
                        };
                        let created = tree.new_leaf_with_context(
                            leaf_style,
                            MeasureCtx::Text {
                                text: " ".to_owned(),
                                font_size_px: parent_font_px,
                                nowrap: false,
                                trailing_space: false,
                            },
                        );
                        return Ok(Some(
                            created.map_err(|err| taffy_err("create space leaf", err))?,
                        ));
                    }
                    return Ok(None);
                }
                let trailing_space = raw.ends_with(|c: char| c.is_whitespace());
                let nowrap = parent_style.is_some_and(|parent_style| {
                    matches!(
                        parent_style.white_space,
                        browser_css::WhiteSpace::Nowrap | browser_css::WhiteSpace::Pre
                    )
                });
                let leaf_style = TaffyStyle {
                    display: TaffyDisplay::Block,
                    flex_shrink: 0.0,
                    ..TaffyStyle::default()
                };
                let created = tree.new_leaf_with_context(
                    leaf_style,
                    MeasureCtx::Text {
                        text,
                        font_size_px: parent_font_px,
                        nowrap,
                        trailing_space,
                    },
                );
                Ok(Some(
                    created.map_err(|err| taffy_err("create text leaf", err))?,
                ))
            }
            _ => Ok(None),
        }
    }

    fn included(dom: &dyn DomTree, node: NodeId, styles: &StyleMap) -> bool {
        match dom.node_kind(node) {
            Some(NodeKind::Document) => true,
            Some(NodeKind::Element) => styles
                .get(&node)
                .is_some_and(|style| !matches!(style.display, CssDisplay::None)),
            Some(NodeKind::Text) => {
                let raw = dom.text_content(node).unwrap_or_default();
                if !collapsed_text(&raw).is_empty() {
                    return true;
                }
                // Whitespace-only nodes become space leaves inside
                // flexified inline rows (see build_node); keep the
                // collect walk in lockstep with the taffy tree.
                match dom.parent_id(node) {
                    Some(parent) => styles.get(&parent).is_some_and(|parent_style| {
                        inline_row_parent(dom, parent, parent_style, styles)
                    }),
                    None => false,
                }
            }
            _ => false,
        }
    }

    /// Parallel DOM/taffy walk collecting boxes in DOCUMENT
    /// coordinates. Taffy `Layout::location` is relative to the
    /// parent node's border box (in-flow), to the containing block
    /// (absolutely positioned), or to the root (fixed), so document
    /// origins are accumulated down the walk: `parent_x/y` is the
    /// parent border-box origin and `cb_x/y` the nearest positioned
    /// ancestor origin (initial containing block at `0,0`).
    #[allow(clippy::too_many_arguments)]
    fn collect(
        dom: &dyn DomTree,
        node: NodeId,
        taffy_node: taffy::NodeId,
        parent_font_px: f32,
        parent_x: f32,
        parent_y: f32,
        cb_x: f32,
        cb_y: f32,
        tree: &Tree,
        styles: &StyleMap,
        viewport: Size,
        scroll_y: f32,
        boxes: &mut std::collections::BTreeMap<NodeId, LayoutBox>,
        paint_order: &mut Vec<NodeId>,
    ) -> Result<(), LayoutError> {
        let layout = tree
            .layout(taffy_node)
            .map_err(|err| taffy_err("read layout", err))?;
        let (location, size) = (layout.location, layout.size);
        let width = clean_length(size.width, true);
        let height = clean_length(size.height, true);
        let location_x = clean_length(location.x, false);
        let location_y = clean_length(location.y, false);
        let css_position = match dom.node_kind(node) {
            Some(NodeKind::Element) => match styles.get(&node) {
                Some(style) => style.position,
                None => CssPosition::Static,
            },
            _ => CssPosition::Static,
        };
        let (doc_x, doc_y) = match css_position {
            CssPosition::Absolute => (cb_x + location_x, cb_y + location_y),
            CssPosition::Fixed => (location_x, location_y + scroll_y),
            _ => (parent_x + location_x, parent_y + location_y),
        };
        let rect = Rect::new(doc_x, doc_y, width, height);

        let mut font_px = parent_font_px;
        match dom.node_kind(node) {
            Some(NodeKind::Element) => {
                if let Some(style) = styles.get(&node) {
                    font_px = resolve_font_px(style, parent_font_px, viewport);
                    let (border_widths, _) = effective_border(style, font_px, viewport);
                    // Percent padding resolves against own width (taffy
                    // already applied real containing-block percentages
                    // to the box size; content inset is approximate).
                    let resolve_pad = |edge: &LengthValue| match edge {
                        LengthValue::Percent(percent) => {
                            clean_length(percent / 100.0 * width, true)
                        }
                        _ => clean_length(resolved_px(edge, font_px, viewport), true),
                    };
                    let pad_top = resolve_pad(&style.padding[0]);
                    let pad_right = resolve_pad(&style.padding[1]);
                    let pad_bottom = resolve_pad(&style.padding[2]);
                    let pad_left = resolve_pad(&style.padding[3]);
                    let content_rect = Rect::new(
                        rect.x + border_widths[3] + pad_left,
                        rect.y + border_widths[0] + pad_top,
                        (width - border_widths[1] - border_widths[3] - pad_left - pad_right)
                            .max(0.0),
                        (height - border_widths[0] - border_widths[2] - pad_top - pad_bottom)
                            .max(0.0),
                    );
                    boxes.insert(
                        node,
                        LayoutBox {
                            node,
                            rect,
                            content_rect,
                        },
                    );
                    paint_order.push(node);
                }
            }
            Some(NodeKind::Text) => {
                boxes.insert(
                    node,
                    LayoutBox {
                        node,
                        rect,
                        content_rect: rect,
                    },
                );
                paint_order.push(node);
            }
            _ => {}
        }

        let dom_children: Vec<NodeId> = dom
            .child_ids(node)
            .into_iter()
            .filter(|child| Self::included(dom, *child, styles))
            .collect();
        let taffy_children = tree
            .children(taffy_node)
            .map_err(|err| taffy_err("read children", err))?;
        if dom_children.len() != taffy_children.len() {
            return Err(LayoutError::InvalidInput(format!(
                "layout tree mismatch at node {}: {} dom children vs {} taffy children",
                node.get(),
                dom_children.len(),
                taffy_children.len()
            )));
        }
        let (child_cb_x, child_cb_y) = if matches!(css_position, CssPosition::Static) {
            (cb_x, cb_y)
        } else {
            (doc_x, doc_y)
        };
        // Pair DOM and taffy children before reordering: taffy children
        // are in document order, and paint order only changes the walk
        // order, not the pairing. `sort_by_key` is stable, so equal
        // z-index keeps document order.
        let mut pairs: Vec<(NodeId, taffy::NodeId)> = dom_children
            .iter()
            .copied()
            .zip(taffy_children.iter().copied())
            .collect();
        let parent_is_flex_or_grid = styles
            .get(&node)
            .is_some_and(|style| matches!(style.display, CssDisplay::Flex | CssDisplay::Grid));
        pairs.sort_by_key(|(dom_child, _)| {
            stacking_z(styles.get(dom_child), parent_is_flex_or_grid)
        });
        for (dom_child, taffy_child) in pairs {
            Self::collect(
                dom,
                dom_child,
                taffy_child,
                font_px,
                doc_x,
                doc_y,
                child_cb_x,
                child_cb_y,
                tree,
                styles,
                viewport,
                scroll_y,
                boxes,
                paint_order,
            )?;
        }
        Ok(())
    }
}

impl Default for TaffyLayoutEngine {
    fn default() -> Self {
        Self::new()
    }
}

impl LayoutEngine for TaffyLayoutEngine {
    fn layout(
        &self,
        document: &dyn DomTree,
        input: &LayoutInput,
    ) -> Result<LayoutFrame, LayoutError> {
        let viewport = input.viewport;
        if !viewport.width.is_finite() || viewport.width < 0.0 {
            return Err(LayoutError::InvalidInput(
                "viewport width must be finite and >= 0".to_owned(),
            ));
        }
        if !viewport.height.is_finite() || viewport.height < 0.0 {
            return Err(LayoutError::InvalidInput(
                "viewport height must be finite and >= 0".to_owned(),
            ));
        }
        if !input.scroll_y.is_finite() || input.scroll_y < 0.0 {
            return Err(LayoutError::InvalidInput(
                "scroll_y must be finite and >= 0".to_owned(),
            ));
        }

        let mut tree: Tree = TaffyTree::new();
        let mut count: usize = 0;
        let root_taffy = self.build_node(
            document,
            input.root,
            16.0,
            0,
            &mut count,
            &mut tree,
            &input.styles,
            viewport,
        )?;

        let Some(root_taffy) = root_taffy else {
            return Ok(LayoutFrame {
                tree: LayoutTree::from_boxes(
                    input.root,
                    std::collections::BTreeMap::new(),
                    Vec::new(),
                ),
                display_list: browser_paint::DisplayList::new(),
                viewport,
                scroll_y: input.scroll_y,
            });
        };

        let shaper = Arc::clone(&self.shaper);
        tree.compute_layout_with_measure(
            root_taffy,
            TaffySize {
                width: AvailableSpace::Definite(viewport.width),
                height: AvailableSpace::Definite(viewport.height),
            },
            // `compute_leaf_layout` applies style size/min/max and
            // padding+border around the measured content size;
            // returning a raw `LayoutOutput` here would drop styled
            // leaf sizes (empty elements would collapse to 0x0).
            |measure_input, _node, context, style| {
                taffy::compute_leaf_layout(
                    measure_input,
                    style,
                    |_, _| 0.0,
                    |known, available| {
                        let (measured_w, measured_h) = match context {
                            Some(MeasureCtx::Text {
                                text,
                                font_size_px,
                                nowrap,
                                trailing_space,
                            }) => {
                                // MinContent is intrinsic sizing: measure at
                                // the longest word, never unwrapped. An
                                // earlier into_option() mapping treated
                                // MinContent as unbounded, inflating every
                                // flex item's min size to its full
                                // single-line width (Servo features row).
                                if !*nowrap
                                    && known.width.is_none()
                                    && matches!(available.width, AvailableSpace::MinContent)
                                {
                                    let (w, h) =
                                        shaper.measure_min_content(text.as_str(), *font_size_px);
                                    (w.ceil(), h)
                                } else {
                                    let available_width = if *nowrap {
                                        None
                                    } else {
                                        match known.width {
                                            Some(width) => Some(width),
                                            None => match available.width {
                                                AvailableSpace::Definite(w) => Some(w),
                                                AvailableSpace::MinContent => Some(0.0),
                                                AvailableSpace::MaxContent => None,
                                            },
                                        }
                                    };
                                    let (w, h) = shaper.measure(
                                        text.as_str(),
                                        *font_size_px,
                                        available_width,
                                    );
                                    let extra = if *trailing_space {
                                        shaper.measure(" ", *font_size_px, None).0
                                    } else {
                                        0.0
                                    };
                                    // Round the intrinsic width up: taffy
                                    // rounds final boxes to integer pixels
                                    // (cumulative rounding can shave just
                                    // under 1px), and the display list
                                    // re-shapes text at the rounded box
                                    // width. A shrunk box would re-wrap a
                                    // line layout fit on one line (e.g.
                                    // the last word of a language link
                                    // dropping to its own line). An
                                    // integer measure survives rounding
                                    // unchanged.
                                    ((w + extra).ceil(), h)
                                }
                            }
                            _ => (0.0, 0.0),
                        };
                        TaffySize {
                            width: clean_length(measured_w, true),
                            height: clean_length(measured_h, true),
                        }
                    },
                )
            },
        )
        .map_err(|err| taffy_err("compute layout", err))?;

        let mut boxes: std::collections::BTreeMap<NodeId, LayoutBox> =
            std::collections::BTreeMap::new();
        let mut paint_order: Vec<NodeId> = Vec::new();
        Self::collect(
            document,
            input.root,
            root_taffy,
            16.0,
            0.0,
            0.0,
            0.0,
            0.0,
            &tree,
            &input.styles,
            viewport,
            input.scroll_y,
            &mut boxes,
            &mut paint_order,
        )?;

        let layout_tree = LayoutTree::from_boxes(input.root, boxes, paint_order);
        let display_list = build_display_list(
            document,
            input,
            &layout_tree,
            self.img_callback(),
            self.shaper(),
        );

        Ok(LayoutFrame {
            tree: layout_tree,
            display_list,
            viewport,
            scroll_y: input.scroll_y,
        })
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use browser_core::{NodeKind, Size};

    use super::*;

    struct MockNode {
        kind: NodeKind,
        parent: Option<NodeId>,
        children: Vec<NodeId>,
        text: String,
        tag: Option<String>,
        attrs: BTreeMap<String, String>,
    }

    struct MockDom {
        root: NodeId,
        nodes: BTreeMap<NodeId, MockNode>,
    }

    impl DomTree for MockDom {
        fn root_id(&self) -> NodeId {
            self.root
        }

        fn node_kind(&self, node: NodeId) -> Option<NodeKind> {
            self.nodes.get(&node).map(|found| found.kind)
        }

        fn parent_id(&self, node: NodeId) -> Option<NodeId> {
            self.nodes.get(&node).and_then(|found| found.parent)
        }

        fn child_ids(&self, node: NodeId) -> Vec<NodeId> {
            match self.nodes.get(&node) {
                Some(found) => found.children.clone(),
                None => Vec::new(),
            }
        }

        fn text_content(&self, node: NodeId) -> Option<String> {
            let found = self.nodes.get(&node)?;
            if matches!(found.kind, NodeKind::Text) {
                return Some(found.text.clone());
            }
            let mut out = String::new();
            let mut stack: Vec<NodeId> = found.children.clone();
            while let Some(id) = stack.pop() {
                if let Some(child) = self.nodes.get(&id) {
                    if matches!(child.kind, NodeKind::Text) {
                        out.push_str(&child.text);
                    }
                    stack.extend(child.children.iter().rev().copied());
                }
            }
            Some(out)
        }

        fn document_url(&self) -> Option<browser_core::Url> {
            None
        }

        fn element_tag_name(&self, node: NodeId) -> Option<String> {
            self.nodes.get(&node).and_then(|found| found.tag.clone())
        }

        fn element_attribute(&self, node: NodeId, name: &str) -> Option<String> {
            self.nodes
                .get(&node)
                .and_then(|found| found.attrs.get(name).cloned())
        }
    }

    fn nid(value: u64) -> NodeId {
        NodeId::new(value)
    }

    /// Builds a MockDom from (id, parent, kind, text) specs; the single
    /// parent-less node becomes the root.
    fn mock_dom(specs: &[(u64, Option<u64>, NodeKind, &str)]) -> MockDom {
        let mut nodes: BTreeMap<NodeId, MockNode> = BTreeMap::new();
        let mut root = NodeId::new(1);
        for (id, parent, kind, text) in specs {
            if parent.is_none() {
                root = nid(*id);
            }
            nodes.insert(
                nid(*id),
                MockNode {
                    kind: *kind,
                    parent: parent.map(nid),
                    children: Vec::new(),
                    text: (*text).to_owned(),
                    tag: None,
                    attrs: BTreeMap::new(),
                },
            );
        }
        for (id, parent, _, _) in specs {
            if let Some(parent_id) = parent {
                if let Some(parent_node) = nodes.get_mut(&nid(*parent_id)) {
                    parent_node.children.push(nid(*id));
                }
            }
        }
        MockDom { root, nodes }
    }

    fn tagged_dom(specs: &[(u64, Option<u64>, NodeKind, &str)], tags: &[(u64, &str)]) -> MockDom {
        let mut dom = mock_dom(specs);
        for (id, tag) in tags {
            if let Some(node) = dom.nodes.get_mut(&nid(*id)) {
                node.tag = Some((*tag).to_owned());
            }
        }
        dom
    }

    fn attr_node(mut dom: MockDom, id: u64, name: &str, value: &str) -> MockDom {
        if let Some(node) = dom.nodes.get_mut(&nid(id)) {
            node.attrs.insert(name.to_owned(), value.to_owned());
        }
        dom
    }

    fn style_block(width: Option<f32>, height: Option<f32>) -> ComputedStyle {
        ComputedStyle {
            display: CssDisplay::Block,
            width: width.map(LengthValue::Px).unwrap_or_default(),
            height: height.map(LengthValue::Px).unwrap_or_default(),
            ..ComputedStyle::default()
        }
    }

    fn approx(actual: f32, expected: f32) -> bool {
        (actual - expected).abs() < 1.0
    }

    fn rect_of(frame: &LayoutFrame, id: NodeId) -> Option<Rect> {
        frame.tree.get(id).map(|layout_box| layout_box.rect)
    }

    #[test]
    fn flex_row_and_column_positions() {
        // Row: root flex 300 wide, three 100x20 children side by side.
        let dom = mock_dom(&[
            (1, None, NodeKind::Element, ""),
            (2, Some(1), NodeKind::Element, ""),
            (3, Some(1), NodeKind::Element, ""),
            (4, Some(1), NodeKind::Element, ""),
        ]);
        let mut styles: StyleMap = BTreeMap::new();
        styles.insert(
            nid(1),
            ComputedStyle {
                display: CssDisplay::Flex,
                width: LengthValue::Px(300.0),
                ..ComputedStyle::default()
            },
        );
        for id in [2, 3, 4] {
            styles.insert(nid(id), style_block(Some(100.0), Some(20.0)));
        }
        let engine = TaffyLayoutEngine::new();
        let input = LayoutInput::new(nid(1), Size::new(800.0, 600.0), styles.clone());
        let result = engine.layout(&dom, &input);
        assert!(result.is_ok());
        if let Ok(frame) = result {
            assert!(approx(
                rect_of(&frame, nid(2)).map(|r| r.x).unwrap_or(-1.0),
                0.0
            ));
            assert!(approx(
                rect_of(&frame, nid(3)).map(|r| r.x).unwrap_or(-1.0),
                100.0
            ));
            assert!(approx(
                rect_of(&frame, nid(4)).map(|r| r.x).unwrap_or(-1.0),
                200.0
            ));
            assert_eq!(frame.tree.paint_order().first(), Some(&nid(1)));
        }

        // Column: children stack vertically.
        let mut column_styles = styles;
        if let Some(root_style) = column_styles.get_mut(&nid(1)) {
            root_style.flex_direction = browser_css::FlexDirection::Column;
        }
        let input = LayoutInput::new(nid(1), Size::new(800.0, 600.0), column_styles);
        let result = engine.layout(&dom, &input);
        assert!(result.is_ok());
        if let Ok(frame) = result {
            assert!(approx(
                rect_of(&frame, nid(3)).map(|r| r.y).unwrap_or(-1.0),
                20.0
            ));
            assert!(approx(
                rect_of(&frame, nid(4)).map(|r| r.y).unwrap_or(-1.0),
                40.0
            ));
        }
    }

    #[test]
    fn nested_padding_border_offsets_child() {
        let dom = mock_dom(&[
            (1, None, NodeKind::Element, ""),
            (2, Some(1), NodeKind::Element, ""),
        ]);
        let mut styles: StyleMap = BTreeMap::new();
        styles.insert(
            nid(1),
            ComputedStyle {
                display: CssDisplay::Block,
                width: LengthValue::Px(200.0),
                padding: [LengthValue::Px(10.0); 4],
                border_width: LengthValue::Px(2.0),
                box_sizing: CssBoxSizing::BorderBox,
                ..ComputedStyle::default()
            },
        );
        styles.insert(nid(2), style_block(Some(50.0), Some(10.0)));
        let engine = TaffyLayoutEngine::new();
        let input = LayoutInput::new(nid(1), Size::new(800.0, 600.0), styles);
        let result = engine.layout(&dom, &input);
        assert!(result.is_ok());
        if let Ok(frame) = result {
            assert!(approx(
                rect_of(&frame, nid(2)).map(|r| r.x).unwrap_or(-1.0),
                12.0
            ));
            assert!(frame.tree.get(nid(1)).is_some());
            if let Some(outer) = frame.tree.get(nid(1)) {
                assert!(approx(outer.content_rect.x, 12.0));
            }
        }
    }

    #[test]
    fn display_none_subtree_absent() {
        let dom = mock_dom(&[
            (1, None, NodeKind::Element, ""),
            (2, Some(1), NodeKind::Element, ""),
            (3, Some(1), NodeKind::Element, ""),
            (4, Some(1), NodeKind::Element, ""),
        ]);
        let mut styles: StyleMap = BTreeMap::new();
        styles.insert(
            nid(1),
            ComputedStyle {
                display: CssDisplay::Flex,
                width: LengthValue::Px(300.0),
                ..ComputedStyle::default()
            },
        );
        styles.insert(nid(2), style_block(Some(100.0), Some(20.0)));
        styles.insert(
            nid(3),
            ComputedStyle {
                display: CssDisplay::None,
                ..ComputedStyle::default()
            },
        );
        styles.insert(nid(4), style_block(Some(100.0), Some(20.0)));
        let engine = TaffyLayoutEngine::new();
        let input = LayoutInput::new(nid(1), Size::new(800.0, 600.0), styles);
        let result = engine.layout(&dom, &input);
        assert!(result.is_ok());
        if let Ok(frame) = result {
            assert!(frame.tree.get(nid(3)).is_none());
            assert!(approx(
                rect_of(&frame, nid(4)).map(|r| r.x).unwrap_or(-1.0),
                100.0
            ));
        }
    }

    #[test]
    fn overflow_hidden_emits_clip_pair() {
        let dom = mock_dom(&[
            (1, None, NodeKind::Element, ""),
            (2, Some(1), NodeKind::Text, "hello"),
        ]);
        let mut styles: StyleMap = BTreeMap::new();
        styles.insert(
            nid(1),
            ComputedStyle {
                display: CssDisplay::Block,
                width: LengthValue::Px(200.0),
                height: LengthValue::Px(60.0),
                overflow_hidden: true,
                ..ComputedStyle::default()
            },
        );
        let engine = TaffyLayoutEngine::new();
        let input = LayoutInput::new(nid(1), Size::new(800.0, 600.0), styles);
        let result = engine.layout(&dom, &input);
        assert!(result.is_ok());
        if let Ok(frame) = result {
            let commands = frame.display_list.commands();
            let push_index = commands
                .iter()
                .position(|cmd| matches!(cmd, browser_paint::DisplayCommand::PushClip { .. }));
            let pop_index = commands
                .iter()
                .position(|cmd| matches!(cmd, browser_paint::DisplayCommand::PopClip));
            let text_index = commands
                .iter()
                .position(|cmd| matches!(cmd, browser_paint::DisplayCommand::TextRun { .. }));
            assert!(push_index.is_some() && text_index.is_some() && pop_index.is_some());
            if let (Some(push), Some(text), Some(pop)) = (push_index, text_index, pop_index) {
                assert!(push < text && text < pop);
            }
        }
    }

    #[test]
    fn hit_test_prefers_topmost_absolute_child() {
        let dom = mock_dom(&[
            (1, None, NodeKind::Element, ""),
            (2, Some(1), NodeKind::Element, ""),
        ]);
        let mut styles: StyleMap = BTreeMap::new();
        styles.insert(
            nid(1),
            ComputedStyle {
                display: CssDisplay::Block,
                position: CssPosition::Relative,
                width: LengthValue::Px(100.0),
                height: LengthValue::Px(100.0),
                ..ComputedStyle::default()
            },
        );
        styles.insert(
            nid(2),
            ComputedStyle {
                position: CssPosition::Absolute,
                width: LengthValue::Px(100.0),
                height: LengthValue::Px(100.0),
                top: LengthValue::Px(0.0),
                left: LengthValue::Px(0.0),
                ..ComputedStyle::default()
            },
        );
        let engine = TaffyLayoutEngine::new();
        let input = LayoutInput::new(nid(1), Size::new(800.0, 600.0), styles);
        let result = engine.layout(&dom, &input);
        assert!(result.is_ok());
        if let Ok(frame) = result {
            assert_eq!(frame.tree.hit_test(50.0, 50.0), Some(nid(2)));
        }
    }

    #[test]
    fn invalid_viewport_rejected() {
        let dom = mock_dom(&[(1, None, NodeKind::Element, "")]);
        let mut styles: StyleMap = BTreeMap::new();
        styles.insert(nid(1), style_block(None, None));
        let engine = TaffyLayoutEngine::new();
        let bad_sizes = [
            Size::new(f32::NAN, 600.0),
            Size::new(800.0, -1.0),
            Size::new(f32::INFINITY, 600.0),
        ];
        for viewport in bad_sizes {
            let input = LayoutInput::new(nid(1), viewport, styles.clone());
            assert!(matches!(
                engine.layout(&dom, &input),
                Err(LayoutError::InvalidInput(_))
            ));
        }
        let mut bad_scroll = LayoutInput::new(nid(1), Size::new(800.0, 600.0), styles);
        bad_scroll.scroll_y = f32::INFINITY;
        assert!(matches!(
            engine.layout(&dom, &bad_scroll),
            Err(LayoutError::InvalidInput(_))
        ));
    }

    #[test]
    fn text_child_gets_box_with_positive_height() {
        let dom = mock_dom(&[
            (1, None, NodeKind::Element, ""),
            (2, Some(1), NodeKind::Text, "hello"),
        ]);
        let mut styles: StyleMap = BTreeMap::new();
        styles.insert(nid(1), style_block(Some(200.0), None));
        let engine = TaffyLayoutEngine::new();
        let input = LayoutInput::new(nid(1), Size::new(800.0, 600.0), styles);
        let result = engine.layout(&dom, &input);
        assert!(result.is_ok());
        if let Ok(frame) = result {
            assert!(rect_of(&frame, nid(2))
                .map(|rect| rect.height > 0.0)
                .unwrap_or(false));
            let has_text_run = frame
                .display_list
                .commands()
                .iter()
                .any(|cmd| matches!(cmd, browser_paint::DisplayCommand::TextRun { .. }));
            assert!(has_text_run);
        }
    }

    #[test]
    fn fixed_position_stays_at_viewport_top_when_scrolled() {
        use browser_core::Color;

        let dom = mock_dom(&[
            (1, None, NodeKind::Element, ""),
            (2, Some(1), NodeKind::Element, ""),
        ]);
        let mut styles: StyleMap = BTreeMap::new();
        styles.insert(nid(1), style_block(Some(200.0), Some(200.0)));
        styles.insert(
            nid(2),
            ComputedStyle {
                position: CssPosition::Fixed,
                width: LengthValue::Px(50.0),
                height: LengthValue::Px(50.0),
                top: LengthValue::Px(0.0),
                left: LengthValue::Px(0.0),
                background_color: Color::from_rgba(255, 0, 0, 255),
                ..ComputedStyle::default()
            },
        );
        let engine = TaffyLayoutEngine::new();
        let mut input = LayoutInput::new(nid(1), Size::new(800.0, 600.0), styles);
        input.scroll_y = 40.0;
        let result = engine.layout(&dom, &input);
        assert!(result.is_ok());
        if let Ok(frame) = result {
            // Stored box is document coords shifted by +scroll for fixed
            // elements, so the emitted (viewport) rect lands at y=0.
            assert!(approx(
                rect_of(&frame, nid(2)).map(|r| r.y).unwrap_or(-1.0),
                40.0
            ));
            let emitted_at_top = frame.display_list.commands().iter().any(|cmd| match cmd {
                browser_paint::DisplayCommand::RoundedRect { rect, .. } => {
                    approx(rect.width, 50.0) && approx(rect.y, 0.0)
                }
                _ => false,
            });
            assert!(emitted_at_top);
        }
    }

    #[test]
    fn rem_uses_root_size_and_em_text_is_not_double_resolved() {
        // rem width under a 32px parent: 2rem = 32px, not 64px.
        let dom = mock_dom(&[
            (1, None, NodeKind::Element, ""),
            (2, Some(1), NodeKind::Element, ""),
        ]);
        let mut styles: StyleMap = BTreeMap::new();
        styles.insert(
            nid(1),
            ComputedStyle {
                display: CssDisplay::Block,
                width: LengthValue::Px(400.0),
                font_size: LengthValue::Px(32.0),
                ..ComputedStyle::default()
            },
        );
        styles.insert(
            nid(2),
            ComputedStyle {
                width: LengthValue::Rem(2.0),
                height: LengthValue::Px(10.0),
                ..ComputedStyle::default()
            },
        );
        let engine = TaffyLayoutEngine::new();
        let input = LayoutInput::new(nid(1), Size::new(800.0, 600.0), styles);
        let result = engine.layout(&dom, &input);
        assert!(result.is_ok());
        if let Ok(frame) = result {
            assert!(approx(
                rect_of(&frame, nid(2)).map(|r| r.width).unwrap_or(-1.0),
                32.0
            ));
        }

        // em text: root font-size 2em under 16px parent => text runs at
        // 32px (measured size), not re-resolved to 64px at emission.
        let dom = mock_dom(&[
            (1, None, NodeKind::Element, ""),
            (2, Some(1), NodeKind::Text, "hello"),
        ]);
        let mut styles: StyleMap = BTreeMap::new();
        styles.insert(
            nid(1),
            ComputedStyle {
                display: CssDisplay::Block,
                width: LengthValue::Px(400.0),
                font_size: LengthValue::Em(2.0),
                ..ComputedStyle::default()
            },
        );
        let input = LayoutInput::new(nid(1), Size::new(800.0, 600.0), styles);
        let result = engine.layout(&dom, &input);
        assert!(result.is_ok());
        if let Ok(frame) = result {
            let run_font = frame
                .display_list
                .commands()
                .iter()
                .find_map(|cmd| match cmd {
                    browser_paint::DisplayCommand::TextRun { font_size, .. } => Some(*font_size),
                    _ => None,
                });
            assert!(approx(run_font.unwrap_or(-1.0), 32.0));
        }
    }

    #[test]
    fn grid_display_stacks_single_column() {
        let dom = mock_dom(&[
            (1, None, NodeKind::Element, ""),
            (2, Some(1), NodeKind::Element, ""),
            (3, Some(1), NodeKind::Element, ""),
            (4, Some(1), NodeKind::Element, ""),
        ]);
        let mut styles: StyleMap = BTreeMap::new();
        styles.insert(
            nid(1),
            ComputedStyle {
                display: CssDisplay::Grid,
                width: LengthValue::Px(200.0),
                ..ComputedStyle::default()
            },
        );
        for id in [2, 3, 4] {
            styles.insert(nid(id), style_block(None, Some(20.0)));
        }
        let engine = TaffyLayoutEngine::new();
        let input = LayoutInput::new(nid(1), Size::new(800.0, 600.0), styles);
        let result = engine.layout(&dom, &input);
        assert!(result.is_ok());
        if let Ok(frame) = result {
            for (id, expected_y) in [(2u64, 0.0f32), (3, 20.0), (4, 40.0)] {
                assert!(rect_of(&frame, nid(id)).is_some());
                if let Some(rect) = rect_of(&frame, nid(id)) {
                    assert!(approx(rect.x, 0.0));
                    assert!(approx(rect.y, expected_y));
                    assert!(approx(rect.width, 200.0));
                }
            }
        }
    }

    #[test]
    fn body_background_propagates_to_canvas() {
        let dom = tagged_dom(
            &[
                (1, None, NodeKind::Element, ""),
                (2, Some(1), NodeKind::Element, ""),
                (3, Some(2), NodeKind::Element, ""),
            ],
            &[(1, "html"), (2, "body"), (3, "div")],
        );
        let mut styles: StyleMap = BTreeMap::new();
        styles.insert(nid(1), ComputedStyle::default());
        styles.insert(
            nid(2),
            ComputedStyle {
                display: CssDisplay::Block,
                background_color: browser_core::Color::from_rgba(0x22, 0x24, 0x2a, 255),
                ..ComputedStyle::default()
            },
        );
        styles.insert(nid(3), style_block(None, Some(20.0)));
        let engine = TaffyLayoutEngine::new();
        let input = LayoutInput::new(nid(1), Size::new(800.0, 600.0), styles);
        let frame = engine.layout(&dom, &input).expect("layout should succeed");
        let first = frame.display_list.commands().first();
        assert!(
            matches!(
                first,
                Some(browser_paint::DisplayCommand::RoundedRect { color, rect, .. })
                    if *color == browser_core::Color::from_rgba(0x22, 0x24, 0x2a, 255)
                        && rect.width == 800.0
                        && rect.height == 600.0
            ),
            "first command was {first:?}"
        );
    }

    #[test]
    fn grid_justify_items_center_centers_child() {
        let dom = mock_dom(&[
            (1, None, NodeKind::Element, ""),
            (2, Some(1), NodeKind::Element, ""),
        ]);
        let mut styles: StyleMap = BTreeMap::new();
        styles.insert(
            nid(1),
            ComputedStyle {
                display: CssDisplay::Grid,
                width: LengthValue::Px(200.0),
                justify_items: CssJustifyItems::Center,
                ..ComputedStyle::default()
            },
        );
        styles.insert(
            nid(2),
            ComputedStyle {
                display: CssDisplay::Block,
                width: LengthValue::Px(50.0),
                height: LengthValue::Px(20.0),
                ..ComputedStyle::default()
            },
        );
        let engine = TaffyLayoutEngine::new();
        let input = LayoutInput::new(nid(1), Size::new(800.0, 600.0), styles);
        let result = engine.layout(&dom, &input).expect("layout should succeed");
        let rect = rect_of(&result, nid(2)).expect("child box should exist");
        assert!(approx(rect.x, 75.0), "child x was {}", rect.x);
        assert!(approx(rect.width, 50.0));
    }

    #[test]
    fn absolute_inset_resolves_against_positioned_parent() {
        let dom = mock_dom(&[
            (1, None, NodeKind::Element, ""),
            (2, Some(1), NodeKind::Element, ""),
        ]);
        let mut styles: StyleMap = BTreeMap::new();
        styles.insert(
            nid(1),
            ComputedStyle {
                display: CssDisplay::Block,
                position: CssPosition::Relative,
                width: LengthValue::Px(300.0),
                height: LengthValue::Px(200.0),
                ..ComputedStyle::default()
            },
        );
        styles.insert(
            nid(2),
            ComputedStyle {
                position: CssPosition::Absolute,
                top: LengthValue::Px(10.0),
                right: LengthValue::Px(30.0),
                bottom: LengthValue::Px(40.0),
                left: LengthValue::Px(20.0),
                ..ComputedStyle::default()
            },
        );
        let engine = TaffyLayoutEngine::new();
        let input = LayoutInput::new(nid(1), Size::new(800.0, 600.0), styles);
        let result = engine.layout(&dom, &input);
        assert!(result.is_ok());
        if let Ok(frame) = result {
            assert!(rect_of(&frame, nid(2)).is_some());
            if let Some(rect) = rect_of(&frame, nid(2)) {
                assert!(approx(rect.x, 20.0));
                assert!(approx(rect.y, 10.0));
                assert!(approx(rect.width, 250.0));
                assert!(approx(rect.height, 150.0));
            }
        }
    }

    #[test]
    fn relative_position_offsets_without_changing_flow() {
        let dom = mock_dom(&[
            (1, None, NodeKind::Element, ""),
            (2, Some(1), NodeKind::Element, ""),
            (3, Some(1), NodeKind::Element, ""),
        ]);
        let mut styles: StyleMap = BTreeMap::new();
        styles.insert(nid(1), style_block(Some(300.0), None));
        styles.insert(
            nid(2),
            ComputedStyle {
                position: CssPosition::Relative,
                top: LengthValue::Px(15.0),
                left: LengthValue::Px(5.0),
                width: LengthValue::Px(50.0),
                height: LengthValue::Px(20.0),
                ..ComputedStyle::default()
            },
        );
        styles.insert(nid(3), style_block(Some(50.0), Some(20.0)));
        let engine = TaffyLayoutEngine::new();
        let input = LayoutInput::new(nid(1), Size::new(800.0, 600.0), styles);
        let result = engine.layout(&dom, &input);
        assert!(result.is_ok());
        if let Ok(frame) = result {
            assert!(rect_of(&frame, nid(2)).is_some());
            if let Some(rect) = rect_of(&frame, nid(2)) {
                assert!(approx(rect.x, 5.0));
                assert!(approx(rect.y, 15.0));
            }
            // The relative offset does not move the following sibling.
            assert!(approx(
                rect_of(&frame, nid(3)).map(|r| r.y).unwrap_or(-1.0),
                20.0
            ));
        }
    }

    #[test]
    fn sticky_stays_in_normal_flow() {
        let dom = mock_dom(&[
            (1, None, NodeKind::Element, ""),
            (2, Some(1), NodeKind::Element, ""),
            (3, Some(1), NodeKind::Element, ""),
        ]);
        let mut styles: StyleMap = BTreeMap::new();
        styles.insert(nid(1), style_block(Some(200.0), None));
        styles.insert(
            nid(2),
            ComputedStyle {
                position: CssPosition::Sticky,
                top: LengthValue::Px(30.0),
                width: LengthValue::Px(50.0),
                height: LengthValue::Px(10.0),
                ..ComputedStyle::default()
            },
        );
        styles.insert(nid(3), style_block(Some(50.0), Some(10.0)));
        let engine = TaffyLayoutEngine::new();
        let input = LayoutInput::new(nid(1), Size::new(800.0, 600.0), styles);
        let result = engine.layout(&dom, &input);
        assert!(result.is_ok());
        if let Ok(frame) = result {
            // Taffy treats sticky as static for layout: no inset applied.
            assert!(approx(
                rect_of(&frame, nid(2)).map(|r| r.y).unwrap_or(-1.0),
                0.0
            ));
            assert!(approx(
                rect_of(&frame, nid(3)).map(|r| r.y).unwrap_or(-1.0),
                10.0
            ));
        }
    }

    #[test]
    fn overflow_values_clip_in_display_list() {
        for (overflow, legacy, expect_clip) in [
            (browser_css::Overflow::Visible, false, false),
            (browser_css::Overflow::Hidden, false, true),
            (browser_css::Overflow::Scroll, false, true),
            (browser_css::Overflow::Auto, false, true),
            (browser_css::Overflow::Visible, true, true),
        ] {
            let dom = mock_dom(&[(1, None, NodeKind::Element, "")]);
            let mut styles: StyleMap = BTreeMap::new();
            styles.insert(
                nid(1),
                ComputedStyle {
                    display: CssDisplay::Block,
                    width: LengthValue::Px(100.0),
                    height: LengthValue::Px(100.0),
                    overflow,
                    overflow_hidden: legacy,
                    ..ComputedStyle::default()
                },
            );
            let engine = TaffyLayoutEngine::new();
            let input = LayoutInput::new(nid(1), Size::new(800.0, 600.0), styles);
            let result = engine.layout(&dom, &input);
            assert!(result.is_ok());
            if let Ok(frame) = result {
                let has_clip = frame
                    .display_list
                    .commands()
                    .iter()
                    .any(|cmd| matches!(cmd, browser_paint::DisplayCommand::PushClip { .. }));
                assert_eq!(
                    has_clip, expect_clip,
                    "overflow {overflow:?} legacy {legacy}"
                );
            }
        }
    }

    #[test]
    fn z_index_orders_paint_without_breaking_ties() {
        use browser_core::Color;

        let dom = mock_dom(&[
            (1, None, NodeKind::Element, ""),
            (2, Some(1), NodeKind::Element, ""),
            (3, Some(1), NodeKind::Element, ""),
            (4, Some(1), NodeKind::Element, ""),
            (5, Some(1), NodeKind::Element, ""),
        ]);
        let red = Color::from_rgba(255, 0, 0, 255);
        let green = Color::from_rgba(0, 255, 0, 255);
        let blue = Color::from_rgba(0, 0, 255, 255);
        let yellow = Color::from_rgba(255, 255, 0, 255);
        let layer = |z: i32, color: Color| ComputedStyle {
            display: CssDisplay::Block,
            position: CssPosition::Relative,
            z_index: z,
            width: LengthValue::Px(10.0),
            height: LengthValue::Px(10.0),
            background_color: color,
            ..ComputedStyle::default()
        };
        let mut styles: StyleMap = BTreeMap::new();
        styles.insert(nid(1), style_block(Some(100.0), Some(100.0)));
        styles.insert(nid(2), layer(2, red));
        styles.insert(nid(3), layer(-1, green));
        styles.insert(nid(4), layer(0, blue));
        styles.insert(nid(5), layer(0, yellow));
        let engine = TaffyLayoutEngine::new();
        let input = LayoutInput::new(nid(1), Size::new(800.0, 600.0), styles);
        let result = engine.layout(&dom, &input);
        assert!(result.is_ok());
        if let Ok(frame) = result {
            assert_eq!(
                frame.tree.paint_order().to_vec(),
                vec![nid(1), nid(3), nid(4), nid(5), nid(2)]
            );
            let position_of = |color: Color| -> usize {
                frame
                    .display_list
                    .commands()
                    .iter()
                    .position(|cmd| {
                        matches!(
                            cmd,
                            browser_paint::DisplayCommand::RoundedRect { color: emitted, .. }
                                if *emitted == color
                        )
                    })
                    .unwrap_or(usize::MAX)
            };
            let (green_pos, blue_pos, yellow_pos, red_pos) = (
                position_of(green),
                position_of(blue),
                position_of(yellow),
                position_of(red),
            );
            assert!(red_pos < usize::MAX, "red layer missing");
            assert!(green_pos < blue_pos);
            assert!(blue_pos < yellow_pos);
            assert!(yellow_pos < red_pos);
        }
    }

    #[test]
    fn borders_radii_and_shadow_emit_new_commands_in_order() {
        use browser_core::Color;
        use browser_css::BoxShadow;

        let dom = mock_dom(&[(1, None, NodeKind::Element, "")]);
        let colors = [
            Color::from_rgba(10, 0, 0, 255),
            Color::from_rgba(0, 20, 0, 255),
            Color::from_rgba(0, 0, 30, 255),
            Color::from_rgba(40, 40, 40, 255),
        ];
        let mut styles: StyleMap = BTreeMap::new();
        styles.insert(
            nid(1),
            ComputedStyle {
                display: CssDisplay::Block,
                width: LengthValue::Px(100.0),
                height: LengthValue::Px(50.0),
                box_sizing: CssBoxSizing::BorderBox,
                background_color: Color::from_rgba(200, 200, 200, 255),
                border_width_sides: [
                    LengthValue::Px(1.0),
                    LengthValue::Px(2.0),
                    LengthValue::Px(3.0),
                    LengthValue::Px(4.0),
                ],
                border_color_sides: colors,
                border_radius: [LengthValue::Px(8.0); 4],
                box_shadow: Some(BoxShadow {
                    offset_x: LengthValue::Px(2.0),
                    offset_y: LengthValue::Px(3.0),
                    blur: LengthValue::Px(4.0),
                    spread: LengthValue::Px(1.0),
                    color: Color::from_rgba(0, 0, 0, 128),
                    inset: false,
                }),
                ..ComputedStyle::default()
            },
        );
        let engine = TaffyLayoutEngine::new();
        let input = LayoutInput::new(nid(1), Size::new(800.0, 600.0), styles);
        let result = engine.layout(&dom, &input);
        assert!(result.is_ok());
        if let Ok(frame) = result {
            let commands = frame.display_list.commands();
            let shadow_pos = commands
                .iter()
                .position(|cmd| matches!(cmd, browser_paint::DisplayCommand::BoxShadow { .. }));
            let background_pos = commands.iter().position(|cmd| {
                matches!(cmd, browser_paint::DisplayCommand::RoundedRectRadii { .. })
            });
            let border_pos = commands
                .iter()
                .position(|cmd| matches!(cmd, browser_paint::DisplayCommand::BorderSides { .. }));
            assert!(shadow_pos.is_some() && background_pos.is_some() && border_pos.is_some());
            if let (Some(shadow_pos), Some(background_pos), Some(border_pos)) =
                (shadow_pos, background_pos, border_pos)
            {
                assert!(shadow_pos < background_pos);
                assert!(background_pos < border_pos);
            }
            let shadow_rect = commands.iter().find_map(|cmd| match cmd {
                browser_paint::DisplayCommand::BoxShadow { rect, .. } => Some(*rect),
                _ => None,
            });
            if let Some(rect) = shadow_rect {
                // Border-box 100x50 at origin, offset (2,3), spread 1.
                assert!(approx(rect.x, 1.0));
                assert!(approx(rect.y, 2.0));
                assert!(approx(rect.width, 102.0));
                assert!(approx(rect.height, 52.0));
            }
            let border = commands.iter().find_map(|cmd| match cmd {
                browser_paint::DisplayCommand::BorderSides {
                    widths,
                    colors: emitted,
                    radii,
                    ..
                } => Some((*widths, *emitted, *radii)),
                _ => None,
            });
            if let Some((widths, emitted, radii)) = border {
                assert_eq!(widths, [1.0, 2.0, 3.0, 4.0]);
                assert_eq!(emitted, colors);
                assert_eq!(radii, [8.0; 4]);
            }
        }
    }

    #[test]
    fn legacy_uniform_border_maps_to_all_sides() {
        use browser_core::Color;

        let dom = mock_dom(&[(1, None, NodeKind::Element, "")]);
        let red = Color::from_rgba(255, 0, 0, 255);
        let mut styles: StyleMap = BTreeMap::new();
        styles.insert(
            nid(1),
            ComputedStyle {
                display: CssDisplay::Block,
                width: LengthValue::Px(80.0),
                height: LengthValue::Px(40.0),
                border_width: LengthValue::Px(2.0),
                border_color: red,
                ..ComputedStyle::default()
            },
        );
        let engine = TaffyLayoutEngine::new();
        let input = LayoutInput::new(nid(1), Size::new(800.0, 600.0), styles);
        let result = engine.layout(&dom, &input);
        assert!(result.is_ok());
        if let Ok(frame) = result {
            let border = frame
                .display_list
                .commands()
                .iter()
                .find_map(|cmd| match cmd {
                    browser_paint::DisplayCommand::BorderSides {
                        widths,
                        colors: emitted,
                        radii,
                        ..
                    } => Some((*widths, *emitted, *radii)),
                    _ => None,
                });
            assert!(border.is_some());
            if let Some((widths, emitted, radii)) = border {
                assert_eq!(widths, [2.0; 4]);
                assert_eq!(emitted, [red; 4]);
                assert_eq!(radii, [0.0; 4]);
            }
        }
    }

    #[test]
    fn table_like_grid_stacks_rows_and_splits_cells() {
        // browser-css has no table display keywords; a table is
        // approximated as a Grid column of Flex rows whose cells grow.
        let dom = mock_dom(&[
            (1, None, NodeKind::Element, ""),
            (2, Some(1), NodeKind::Element, ""),
            (3, Some(2), NodeKind::Element, ""),
            (4, Some(2), NodeKind::Element, ""),
            (5, Some(1), NodeKind::Element, ""),
            (6, Some(5), NodeKind::Element, ""),
            (7, Some(5), NodeKind::Element, ""),
        ]);
        let mut styles: StyleMap = BTreeMap::new();
        styles.insert(
            nid(1),
            ComputedStyle {
                display: CssDisplay::Grid,
                width: LengthValue::Px(300.0),
                ..ComputedStyle::default()
            },
        );
        for row in [2u64, 5] {
            styles.insert(
                nid(row),
                ComputedStyle {
                    display: CssDisplay::Flex,
                    ..ComputedStyle::default()
                },
            );
        }
        for cell in [3u64, 4, 6, 7] {
            styles.insert(
                nid(cell),
                ComputedStyle {
                    display: CssDisplay::Block,
                    height: LengthValue::Px(10.0),
                    flex_grow: 1.0,
                    ..ComputedStyle::default()
                },
            );
        }
        let engine = TaffyLayoutEngine::new();
        let input = LayoutInput::new(nid(1), Size::new(800.0, 600.0), styles);
        let result = engine.layout(&dom, &input);
        assert!(result.is_ok());
        if let Ok(frame) = result {
            assert!(rect_of(&frame, nid(3)).is_some());
            assert!(rect_of(&frame, nid(4)).is_some());
            if let (Some(first), Some(second)) = (rect_of(&frame, nid(3)), rect_of(&frame, nid(4)))
            {
                assert!(approx(first.width, 150.0));
                assert!(approx(second.width, 150.0));
                assert!(approx(second.x, 150.0));
            }
            assert!(rect_of(&frame, nid(6)).is_some());
            if let Some(cell) = rect_of(&frame, nid(6)) {
                assert!(approx(cell.y, 10.0));
            }
        }
    }

    #[test]
    fn inline_block_controls_get_one_line_min_height() {
        let dom = mock_dom(&[
            (1, None, NodeKind::Element, ""),
            (2, Some(1), NodeKind::Element, ""),
        ]);
        let mut styles: StyleMap = BTreeMap::new();
        styles.insert(nid(1), style_block(Some(100.0), Some(100.0)));
        styles.insert(
            nid(2),
            ComputedStyle {
                display: CssDisplay::InlineBlock,
                font_size: LengthValue::Px(16.0),
                ..ComputedStyle::default()
            },
        );
        let engine = TaffyLayoutEngine::new();
        let input = LayoutInput::new(nid(1), Size::new(800.0, 600.0), styles.clone());
        let result = engine.layout(&dom, &input);
        assert!(result.is_ok());
        if let Ok(frame) = result {
            assert!(approx(
                rect_of(&frame, nid(2)).map(|r| r.height).unwrap_or(-1.0),
                20.0
            ));
        }

        // An explicit height wins over the control minimum.
        if let Some(style) = styles.get_mut(&nid(2)) {
            style.height = LengthValue::Px(30.0);
        }
        let input = LayoutInput::new(nid(1), Size::new(800.0, 600.0), styles);
        let result = engine.layout(&dom, &input);
        assert!(result.is_ok());
        if let Ok(frame) = result {
            assert!(approx(
                rect_of(&frame, nid(2)).map(|r| r.height).unwrap_or(-1.0),
                30.0
            ));
        }
    }

    #[test]
    fn table_tags_get_grid_row_and_cell_layout() {
        let dom = tagged_dom(
            &[
                (1, None, NodeKind::Element, ""),
                (2, Some(1), NodeKind::Element, ""),
                (3, Some(2), NodeKind::Element, ""),
                (4, Some(2), NodeKind::Element, ""),
                (5, Some(1), NodeKind::Element, ""),
                (6, Some(5), NodeKind::Element, ""),
                (7, Some(5), NodeKind::Element, ""),
            ],
            &[
                (1, "table"),
                (2, "tr"),
                (3, "td"),
                (4, "td"),
                (5, "tr"),
                (6, "td"),
                (7, "td"),
            ],
        );
        let mut styles: StyleMap = BTreeMap::new();
        styles.insert(nid(1), style_block(Some(300.0), None));
        for row in [2u64, 5] {
            styles.insert(nid(row), ComputedStyle::default());
        }
        for cell in [3u64, 4, 6, 7] {
            styles.insert(
                nid(cell),
                ComputedStyle {
                    height: LengthValue::Px(10.0),
                    ..ComputedStyle::default()
                },
            );
        }
        let engine = TaffyLayoutEngine::new();
        let input = LayoutInput::new(nid(1), Size::new(800.0, 600.0), styles);
        let result = engine.layout(&dom, &input);
        assert!(result.is_ok());
        if let Ok(frame) = result {
            assert!(rect_of(&frame, nid(3)).is_some());
            assert!(rect_of(&frame, nid(4)).is_some());
            if let (Some(first), Some(second)) = (rect_of(&frame, nid(3)), rect_of(&frame, nid(4)))
            {
                assert!(approx(first.width, 150.0));
                assert!(approx(second.width, 150.0));
                assert!(approx(second.x, 150.0));
            }
            assert!(rect_of(&frame, nid(6)).is_some());
            if let Some(cell) = rect_of(&frame, nid(6)) {
                assert!(approx(cell.y, 10.0));
            }
        }
    }

    #[test]
    fn form_control_tags_get_intrinsic_sizes() {
        let dom = tagged_dom(
            &[
                (1, None, NodeKind::Element, ""),
                (2, Some(1), NodeKind::Element, ""),
                (3, Some(1), NodeKind::Element, ""),
                (4, Some(1), NodeKind::Element, ""),
                (5, Some(1), NodeKind::Element, ""),
                (6, Some(1), NodeKind::Element, ""),
                (7, Some(5), NodeKind::Text, "Go"),
            ],
            &[
                (2, "input"),
                (3, "input"),
                (4, "textarea"),
                (5, "button"),
                (6, "select"),
            ],
        );
        let dom = attr_node(attr_node(dom, 2, "type", "text"), 3, "type", "checkbox");
        let mut styles: StyleMap = BTreeMap::new();
        styles.insert(nid(1), style_block(Some(400.0), None));
        for id in [2u64, 3, 4, 5, 6] {
            styles.insert(nid(id), ComputedStyle::default());
        }
        let engine = TaffyLayoutEngine::new();
        let input = LayoutInput::new(nid(1), Size::new(800.0, 600.0), styles);
        let result = engine.layout(&dom, &input);
        assert!(result.is_ok());
        if let Ok(frame) = result {
            // Text input: default 10em width, one line high.
            if let Some(rect) = rect_of(&frame, nid(2)) {
                assert!(approx(rect.width, 160.0));
                assert!(approx(rect.height, 20.0));
            }
            // Checkbox: 13x13.
            if let Some(rect) = rect_of(&frame, nid(3)) {
                assert!(approx(rect.width, 13.0));
                assert!(approx(rect.height, 13.0));
            }
            // Textarea: 10em wide, two lines high.
            if let Some(rect) = rect_of(&frame, nid(4)) {
                assert!(approx(rect.width, 160.0));
                assert!(approx(rect.height, 40.0));
            }
            // Button: one line high, fits its text.
            if let Some(rect) = rect_of(&frame, nid(5)) {
                assert!(approx(rect.height, 20.0));
                assert!(rect.width > 0.0);
            }
            // Select: one line high with a minimum width.
            if let Some(rect) = rect_of(&frame, nid(6)) {
                assert!(approx(rect.height, 20.0));
                assert!(approx(rect.width, 80.0));
            }
        }
    }

    /// Root with twelve stacked 200x100 bands (document height 1200).
    fn tall_page() -> (MockDom, StyleMap) {
        let mut specs: Vec<(u64, Option<u64>, NodeKind, &str)> =
            vec![(1, None, NodeKind::Element, "")];
        for id in 2..=13u64 {
            specs.push((id, Some(1), NodeKind::Element, ""));
        }
        let dom = mock_dom(&specs);
        let mut styles: StyleMap = BTreeMap::new();
        styles.insert(
            nid(1),
            ComputedStyle {
                display: CssDisplay::Block,
                width: LengthValue::Px(200.0),
                ..ComputedStyle::default()
            },
        );
        for id in 2..=13u64 {
            styles.insert(
                nid(id),
                ComputedStyle {
                    background_color: browser_core::Color::from_rgba(10, 20, 30, 255),
                    ..style_block(Some(200.0), Some(100.0))
                },
            );
        }
        (dom, styles)
    }

    /// Document-space y of each painted 200x100 band background.
    fn painted_band_ys(frame: &LayoutFrame) -> Vec<f32> {
        frame
            .display_list
            .commands()
            .iter()
            .filter_map(|command| match command {
                browser_paint::DisplayCommand::RoundedRect { rect, color, .. }
                    if *color == browser_core::Color::from_rgba(10, 20, 30, 255) =>
                {
                    Some(rect.y + frame.scroll_y)
                }
                _ => None,
            })
            .collect()
    }

    fn assert_ys(actual: &[f32], expected: &[f32]) {
        assert_eq!(actual.len(), expected.len(), "actual {actual:?}");
        for (actual, expected) in actual.iter().zip(expected) {
            assert!(approx(*actual, *expected), "{actual} vs {expected}");
        }
    }

    fn clip_counts(frame: &LayoutFrame) -> (usize, usize) {
        let mut push = 0;
        let mut pop = 0;
        for command in frame.display_list.commands() {
            match command {
                browser_paint::DisplayCommand::PushClip { .. } => push += 1,
                browser_paint::DisplayCommand::PopClip => pop += 1,
                _ => {}
            }
        }
        (push, pop)
    }

    #[test]
    fn viewport_culling_follows_top_middle_and_bottom_scroll() {
        let (dom, styles) = tall_page();
        let engine = TaffyLayoutEngine::new();
        let mut input = LayoutInput::new(nid(1), Size::new(200.0, 100.0), styles);

        // Top: document window [-256, 356] keeps bands 0..=300.
        let frame = engine.layout(&dom, &input).expect("top layout");
        assert_ys(&painted_band_ys(&frame), &[0.0, 100.0, 200.0, 300.0]);

        // Middle: scroll 350 shifts the window to [94, 706].
        input.scroll_y = 350.0;
        let frame = engine.layout(&dom, &input).expect("middle layout");
        assert_ys(
            &painted_band_ys(&frame),
            &[0.0, 100.0, 200.0, 300.0, 400.0, 500.0, 600.0, 700.0],
        );

        // Bottom: scroll 1100 shifts the window to [844, 1456].
        input.scroll_y = 1100.0;
        let frame = engine.layout(&dom, &input).expect("bottom layout");
        assert_ys(&painted_band_ys(&frame), &[800.0, 900.0, 1000.0, 1100.0]);
    }

    #[test]
    fn overscan_margin_is_bounded() {
        let (dom, styles) = tall_page();
        let engine = TaffyLayoutEngine::new();
        let mut input = LayoutInput::new(nid(1), Size::new(200.0, 100.0), styles);

        // Band 3 (300..400) overlaps the 256px margin below the
        // 100px viewport; band 4 (400..500) is beyond it.
        let frame = engine.layout(&dom, &input).expect("top layout");
        let ys = painted_band_ys(&frame);
        assert!(ys.iter().any(|y| approx(*y, 300.0)));
        assert!(!ys.iter().any(|y| approx(*y, 400.0)));

        // Scrolling brings band 4 into the window, band 6 stays out.
        input.scroll_y = 200.0;
        let frame = engine.layout(&dom, &input).expect("scrolled layout");
        let ys = painted_band_ys(&frame);
        assert!(ys.iter().any(|y| approx(*y, 400.0)));
        assert!(ys.iter().any(|y| approx(*y, 500.0)));
        assert!(!ys.iter().any(|y| approx(*y, 600.0)));
    }

    #[test]
    fn zero_viewport_emits_no_display_commands() {
        let (dom, mut styles) = tall_page();
        let engine = TaffyLayoutEngine::new();
        let input = LayoutInput::new(nid(1), Size::new(0.0, 0.0), styles.clone());
        let frame = engine.layout(&dom, &input).expect("zero viewport layout");
        assert!(frame.display_list.commands().is_empty());

        // A clipping root must not leave an empty clip pair behind.
        if let Some(root) = styles.get_mut(&nid(1)) {
            root.overflow_hidden = true;
        }
        let input = LayoutInput::new(nid(1), Size::new(0.0, 0.0), styles);
        let frame = engine.layout(&dom, &input).expect("clipped zero viewport");
        assert!(frame.display_list.commands().is_empty());
    }

    #[test]
    fn fully_visible_frame_matches_across_larger_viewports() {
        // Everything fits at 200x100, so a bigger viewport must not
        // change a single command: culling is a pure filter.
        let dom = mock_dom(&[
            (1, None, NodeKind::Element, ""),
            (2, Some(1), NodeKind::Element, ""),
            (3, Some(2), NodeKind::Text, "hello"),
        ]);
        let mut styles: StyleMap = BTreeMap::new();
        styles.insert(nid(1), style_block(Some(200.0), Some(100.0)));
        styles.insert(
            nid(2),
            ComputedStyle {
                background_color: browser_core::Color::from_rgba(10, 20, 30, 255),
                ..style_block(Some(100.0), Some(50.0))
            },
        );
        let engine = TaffyLayoutEngine::new();
        let small = LayoutInput::new(nid(1), Size::new(800.0, 600.0), styles.clone());
        let large = LayoutInput::new(nid(1), Size::new(1600.0, 1200.0), styles);
        let small = engine.layout(&dom, &small).expect("small viewport");
        let large = engine.layout(&dom, &large).expect("large viewport");
        assert_eq!(small.display_list.commands(), large.display_list.commands());
        assert!(!small.display_list.commands().is_empty());
    }

    #[test]
    fn clipped_subtree_keeps_clip_commands_balanced_at_all_scrolls() {
        let dom = mock_dom(&[
            (1, None, NodeKind::Element, ""),
            (2, Some(1), NodeKind::Element, ""),
        ]);
        let mut styles: StyleMap = BTreeMap::new();
        styles.insert(
            nid(1),
            ComputedStyle {
                display: CssDisplay::Block,
                width: LengthValue::Px(200.0),
                height: LengthValue::Px(100.0),
                overflow_hidden: true,
                ..ComputedStyle::default()
            },
        );
        styles.insert(nid(2), style_block(Some(200.0), Some(800.0)));
        let engine = TaffyLayoutEngine::new();
        let mut input = LayoutInput::new(nid(1), Size::new(200.0, 100.0), styles);

        for scroll in [0.0_f32, 50.0, 900.0] {
            input.scroll_y = scroll;
            let frame = engine.layout(&dom, &input).expect("clip layout");
            let (push, pop) = clip_counts(&frame);
            assert_eq!(push, 1, "scroll {scroll}");
            assert_eq!(pop, 1, "scroll {scroll}");
        }

        // With the clipped content fully offscreen the pair is still
        // balanced: never a dangling PopClip.
        input.scroll_y = 900.0;
        let frame = engine.layout(&dom, &input).expect("offscreen clip");
        assert_eq!(clip_counts(&frame), (1, 1));
    }
}

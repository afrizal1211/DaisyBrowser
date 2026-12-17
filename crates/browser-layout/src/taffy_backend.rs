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
    FlexDirection as CssFlexDirection, JustifyContent as CssJustifyContent, LengthValue,
    Position as CssPosition, StyleMap,
};
use taffy::{
    AlignItems as TaffyAlignItems, AvailableSpace, BoxSizing as TaffyBoxSizing,
    Dimension as TaffyDimension, Display as TaffyDisplay, FlexDirection as TaffyFlexDirection,
    JustifyContent as TaffyJustifyContent, LengthPercentage as TaffyLengthPercentage,
    LengthPercentageAuto as TaffyLengthPercentageAuto, Overflow as TaffyOverflow,
    Point as TaffyPoint, Position as TaffyPosition, Rect as TaffyRect, Size as TaffySize,
    Style as TaffyStyle, TaffyTree,
};

use super::display_list::{build_display_list, resolve_fixed_px, resolve_font_px};
use super::text_shaper::TextShaper;
use super::{LayoutBox, LayoutEngine, LayoutError, LayoutFrame, LayoutInput, LayoutTree};

/// Per-node measure context stored in the taffy tree. `Element`
/// contexts measure as zero content size (containers are never
/// measured; empty element leaves get their size from style via
/// `taffy::compute_leaf_layout`); `Text` contexts carry the collapsed
/// text and resolved font size for the text shaper.
#[derive(Clone, Debug)]
enum MeasureCtx {
    Element,
    Text { text: String, font_size_px: f32 },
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

fn build_taffy_style(style: &ComputedStyle, font_px: f32, viewport: Size) -> TaffyStyle {
    let mut taffy_style = TaffyStyle {
        display: match style.display {
            CssDisplay::Flex => TaffyDisplay::Flex,
            CssDisplay::None => TaffyDisplay::None,
            CssDisplay::Block | CssDisplay::Inline | CssDisplay::InlineBlock => TaffyDisplay::Block,
        },
        ..TaffyStyle::default()
    };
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
    let border = lp_from_value(&style.border_width, font_px, viewport);
    taffy_style.border = TaffyRect {
        top: border,
        right: border,
        bottom: border,
        left: border,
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
    if style.overflow_hidden {
        taffy_style.overflow = TaffyPoint {
            x: TaffyOverflow::Hidden,
            y: TaffyOverflow::Hidden,
        };
    }
    taffy_style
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
                    }
                }
                let taffy_style = build_taffy_style(style, font_px, viewport);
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
                if text.is_empty() {
                    return Ok(None);
                }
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
                !collapsed_text(&raw).is_empty()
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
                    let border_px = resolve_fixed_px(style.border_width, font_px, viewport);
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
                        rect.x + border_px + pad_left,
                        rect.y + border_px + pad_top,
                        (width - 2.0 * border_px - pad_left - pad_right).max(0.0),
                        (height - 2.0 * border_px - pad_top - pad_bottom).max(0.0),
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
        for (dom_child, taffy_child) in dom_children.iter().zip(taffy_children.iter()) {
            Self::collect(
                dom,
                *dom_child,
                *taffy_child,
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
                            Some(MeasureCtx::Text { text, font_size_px }) => {
                                let available_width = match known.width {
                                    Some(width) => Some(width),
                                    None => available.width.into_option(),
                                };
                                shaper.measure(text.as_str(), *font_size_px, available_width)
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
}

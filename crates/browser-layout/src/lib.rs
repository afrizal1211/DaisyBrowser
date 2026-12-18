//! Layout engine contracts.
//!
//! The engine consumes a [`browser_core::DomTree`] plus a
//! [`browser_css::StyleMap`] and produces a [`LayoutFrame`]: a
//! [`LayoutTree`] of boxes in paint order plus the [`DisplayList`]
//! the paint layer rasterizes.

#![forbid(unsafe_code)]

use std::collections::BTreeMap;

use browser_core::{DomTree, NodeId, Rect, Size};
use browser_css::StyleMap;
use browser_paint::DisplayList;
use thiserror::Error;

/// Deterministic display-list emission (internal).
pub(crate) mod display_list;
/// `taffy`-backed [`LayoutEngine`] implementation.
pub mod taffy_backend;
/// `cosmic-text` measurement with a deterministic fallback (internal).
pub(crate) mod text_shaper;

pub use taffy_backend::TaffyLayoutEngine;

/// Errors reported by layout.
#[derive(Debug, Error)]
pub enum LayoutError {
    #[error("layout input invalid: {0}")]
    InvalidInput(String),
    #[error("missing computed style for node {0}")]
    MissingStyle(NodeId),
    #[error("layout limit exceeded: {limit} exceeds maximum {max}")]
    LimitExceeded {
        /// Name of the exceeded limit.
        limit: &'static str,
        /// Configured maximum.
        max: usize,
    },
}

/// Inputs for one layout pass.
#[derive(Clone, Debug)]
pub struct LayoutInput {
    /// Document root node.
    pub root: NodeId,
    /// Viewport size in CSS pixels (must be non-empty).
    pub viewport: Size,
    /// Computed styles keyed by node.
    pub styles: StyleMap,
    /// Vertical scroll offset in CSS pixels (>= 0).
    pub scroll_y: f32,
    /// Text nodes covered by the current selection (highlighted).
    pub selection: std::collections::BTreeSet<NodeId>,
    /// CSS background-image resources keyed by element node.
    pub background_resources: std::collections::BTreeMap<NodeId, browser_core::ResourceId>,
    /// Decoded pixel dimensions by resource id (for background fit).
    pub background_dims: std::collections::BTreeMap<browser_core::ResourceId, (u32, u32)>,
}

impl LayoutInput {
    /// Creates layout input for a viewport.
    #[must_use]
    pub fn new(root: NodeId, viewport: Size, styles: StyleMap) -> Self {
        Self {
            root,
            viewport,
            styles,
            scroll_y: 0.0,
            selection: std::collections::BTreeSet::new(),
            background_resources: std::collections::BTreeMap::new(),
            background_dims: std::collections::BTreeMap::new(),
        }
    }
}

/// One laid-out box.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct LayoutBox {
    /// DOM node this box belongs to.
    pub node: NodeId,
    /// Border-box rectangle in document coordinates.
    pub rect: Rect,
    /// Content-box rectangle (inside padding).
    pub content_rect: Rect,
}

impl LayoutBox {
    /// Creates a box.
    #[must_use]
    pub const fn new(node: NodeId, rect: Rect, content_rect: Rect) -> Self {
        Self {
            node,
            rect,
            content_rect,
        }
    }
}

/// Result of a layout pass: boxes keyed by node, plus paint order.
#[derive(Clone, Debug, Default)]
pub struct LayoutTree {
    boxes: BTreeMap<NodeId, LayoutBox>,
    root: Option<NodeId>,
    paint_order: Vec<NodeId>,
}

impl LayoutTree {
    /// Builds a tree from boxes and an explicit back-to-front paint order.
    /// Paint-order entries without a box are dropped.
    #[must_use]
    pub fn from_boxes(
        root: NodeId,
        boxes: BTreeMap<NodeId, LayoutBox>,
        paint_order: Vec<NodeId>,
    ) -> Self {
        let paint_order = paint_order
            .into_iter()
            .filter(|id| boxes.contains_key(id))
            .collect();
        Self {
            boxes,
            root: Some(root),
            paint_order,
        }
    }

    /// Root node, when the tree is non-empty.
    #[must_use]
    pub const fn root_node(&self) -> Option<NodeId> {
        self.root
    }

    /// Box for a node, if laid out.
    #[must_use]
    pub fn get(&self, node: NodeId) -> Option<&LayoutBox> {
        self.boxes.get(&node)
    }

    /// All boxes keyed by node.
    #[must_use]
    pub fn boxes(&self) -> &BTreeMap<NodeId, LayoutBox> {
        &self.boxes
    }

    /// Back-to-front paint order.
    #[must_use]
    pub fn paint_order(&self) -> &[NodeId] {
        &self.paint_order
    }

    /// Hit test: topmost (last in paint order) box containing the point.
    #[must_use]
    pub fn hit_test(&self, x: f32, y: f32) -> Option<NodeId> {
        self.paint_order
            .iter()
            .rev()
            .find(|id| {
                self.boxes
                    .get(id)
                    .is_some_and(|layout_box| layout_box.rect.contains(x, y))
            })
            .copied()
    }

    /// Indented text dump of the box tree for debugging/tests.
    ///
    /// Format: one line per box in paint order, `<node> x,y wxh`.
    #[must_use]
    pub fn dump_text(&self) -> String {
        let mut out = String::new();
        for id in &self.paint_order {
            if let Some(layout_box) = self.boxes.get(id) {
                out.push_str(&format!(
                    "node {} rect ({:.1}, {:.1}) {:.1}x{:.1}\n",
                    layout_box.node.get(),
                    layout_box.rect.x,
                    layout_box.rect.y,
                    layout_box.rect.width,
                    layout_box.rect.height
                ));
            }
        }
        out
    }
}

/// One laid-out frame ready to paint.
#[derive(Clone, Debug)]
pub struct LayoutFrame {
    /// Box tree for hit testing and paint ordering.
    pub tree: LayoutTree,
    /// Display list generated from the tree.
    pub display_list: DisplayList,
    /// Viewport the layout was computed against.
    pub viewport: Size,
    /// Scroll offset the layout was computed for.
    pub scroll_y: f32,
}

/// Object-safe layout engine contract.
pub trait LayoutEngine: Send + Sync {
    /// Lays out `document` per `input`.
    ///
    /// # Errors
    /// Returns [`LayoutError`] for invalid input, missing styles, or
    /// exceeded resource limits. Must not panic on malformed trees.
    fn layout(
        &self,
        document: &dyn DomTree,
        input: &LayoutInput,
    ) -> Result<LayoutFrame, LayoutError>;
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_tree() -> LayoutTree {
        let mut boxes = BTreeMap::new();
        boxes.insert(
            NodeId::new(1),
            LayoutBox::new(
                NodeId::new(1),
                Rect::new(0.0, 0.0, 100.0, 100.0),
                Rect::new(0.0, 0.0, 100.0, 100.0),
            ),
        );
        boxes.insert(
            NodeId::new(2),
            LayoutBox::new(
                NodeId::new(2),
                Rect::new(10.0, 10.0, 20.0, 20.0),
                Rect::new(10.0, 10.0, 20.0, 20.0),
            ),
        );
        LayoutTree::from_boxes(
            NodeId::new(1),
            boxes,
            vec![NodeId::new(1), NodeId::new(2), NodeId::new(99)],
        )
    }

    #[test]
    fn hit_test_prefers_topmost() {
        let tree = sample_tree();
        assert_eq!(tree.paint_order().len(), 2);
        assert_eq!(tree.hit_test(15.0, 15.0), Some(NodeId::new(2)));
        assert_eq!(tree.hit_test(50.0, 50.0), Some(NodeId::new(1)));
        assert_eq!(tree.hit_test(500.0, 500.0), None);
        assert!(tree.dump_text().contains("node 2"));
    }
}

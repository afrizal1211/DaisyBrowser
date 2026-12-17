//! DOM arena and HTML parsing contracts.
//!
//! [`Document`] is an arena-addressed tree implementing
//! [`browser_core::DomTree`]. [`Html5Parser`] (in [`parser`]) implements
//! the frozen [`HtmlParser`] contract with a tolerant custom parser.

#![forbid(unsafe_code)]

use std::collections::BTreeMap;

use browser_core::{DomTree, NodeId, NodeKind, ResourceLimits, Url};
use thiserror::Error;

/// Internal arena construction helpers.
pub(crate) mod builder;
/// Tolerant HTML parser producing [`Document`] trees.
pub mod parser;

pub use parser::Html5Parser;

/// Errors reported by DOM construction and parsing.
#[derive(Debug, Error)]
pub enum DomError {
    #[error("invalid DOM node: {0}")]
    InvalidNode(NodeId),
    #[error("DOM node limit exceeded: maximum {max}")]
    NodeLimitExceeded {
        /// Configured maximum node count.
        max: usize,
    },
    #[error("DOM depth limit exceeded: maximum {max}")]
    DepthLimitExceeded {
        /// Configured maximum depth.
        max: usize,
    },
    #[error("HTML parse failed: {0}")]
    Parse(String),
}

/// Data carried by an element node.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ElementData {
    /// Lower-cased tag name (e.g. `"div"`).
    pub tag: String,
    /// Element attributes by name (names lower-cased).
    pub attributes: BTreeMap<String, String>,
}

impl ElementData {
    /// Creates element data from a tag and attributes.
    #[must_use]
    pub fn new(tag: impl Into<String>, attributes: BTreeMap<String, String>) -> Self {
        Self {
            tag: tag.into(),
            attributes,
        }
    }

    /// Attribute value by (case-insensitive) name.
    #[must_use]
    pub fn get_attribute(&self, name: &str) -> Option<&str> {
        self.attributes
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }
}

/// Payload stored in an arena node.
#[derive(Clone, Debug, PartialEq)]
pub enum NodePayload {
    /// Document root.
    Document,
    /// Element with tag/attributes.
    Element(ElementData),
    /// Text content.
    Text(String),
    /// Comment content (without delimiters).
    Comment(String),
}

impl NodePayload {
    /// Core node kind for this payload.
    #[must_use]
    pub const fn kind(&self) -> NodeKind {
        match self {
            Self::Document => NodeKind::Document,
            Self::Element(_) => NodeKind::Element,
            Self::Text(_) => NodeKind::Text,
            Self::Comment(_) => NodeKind::Comment,
        }
    }
}

/// One node in the DOM arena.
#[derive(Clone, Debug, PartialEq)]
pub struct ArenaNode {
    /// Arena-unique identifier.
    pub id: NodeId,
    /// Node payload.
    pub payload: NodePayload,
    /// Parent node, `None` for the root.
    pub parent: Option<NodeId>,
    /// Direct children in document order.
    pub children: Vec<NodeId>,
}

/// An arena-backed document tree.
///
/// Node identifiers are allocated monotonically starting at 1 and are
/// never reused within one document. Depth is measured from the root
/// (root depth = 0); [`Document::append_child`] enforces
/// [`ResourceLimits::max_dom_depth`] and `max_dom_nodes`.
#[derive(Clone, Debug)]
pub struct Document {
    nodes: BTreeMap<NodeId, ArenaNode>,
    root: NodeId,
    url: Option<Url>,
    stylesheet_links: Vec<String>,
    style_blocks: Vec<String>,
    limits: ResourceLimits,
    next_id: u64,
}

impl Document {
    /// Creates a document containing only the root document node.
    #[must_use]
    pub fn new(url: Option<Url>, limits: ResourceLimits) -> Self {
        let root = NodeId::new(1);
        let mut nodes = BTreeMap::new();
        nodes.insert(
            root,
            ArenaNode {
                id: root,
                payload: NodePayload::Document,
                parent: None,
                children: Vec::new(),
            },
        );
        Self {
            nodes,
            root,
            url,
            stylesheet_links: Vec::new(),
            style_blocks: Vec::new(),
            limits,
            next_id: 2,
        }
    }

    /// Creates a document with default resource limits.
    #[must_use]
    pub fn with_default_limits(url: Option<Url>) -> Self {
        Self::new(url, ResourceLimits::default())
    }

    /// Resource limits enforced by this document.
    #[must_use]
    pub const fn limits(&self) -> ResourceLimits {
        self.limits
    }

    /// Looks up a node by identifier.
    #[must_use]
    pub fn node(&self, id: NodeId) -> Option<&ArenaNode> {
        self.nodes.get(&id)
    }

    /// Number of nodes currently in the arena.
    #[must_use]
    pub fn node_count(&self) -> usize {
        self.nodes.len()
    }

    /// Appends a new node under `parent`, enforcing node/depth limits.
    ///
    /// # Errors
    /// Returns [`DomError::InvalidNode`] for an unknown parent,
    /// [`DomError::NodeLimitExceeded`] at the node limit, and
    /// [`DomError::DepthLimitExceeded`] when the new node would exceed
    /// the depth limit.
    pub fn append_child(
        &mut self,
        parent: NodeId,
        payload: NodePayload,
    ) -> Result<NodeId, DomError> {
        if !self.nodes.contains_key(&parent) {
            return Err(DomError::InvalidNode(parent));
        }
        if self.nodes.len() >= self.limits.max_dom_nodes {
            return Err(DomError::NodeLimitExceeded {
                max: self.limits.max_dom_nodes,
            });
        }
        let parent_depth = self.depth(parent);
        match parent_depth {
            Some(depth) if depth + 1 > self.limits.max_dom_depth => {
                return Err(DomError::DepthLimitExceeded {
                    max: self.limits.max_dom_depth,
                });
            }
            Some(_) => {}
            None => return Err(DomError::InvalidNode(parent)),
        }
        let id = NodeId::new(self.next_id);
        self.next_id = self.next_id.saturating_add(1).max(2);
        self.nodes.insert(
            id,
            ArenaNode {
                id,
                payload,
                parent: Some(parent),
                children: Vec::new(),
            },
        );
        if let Some(parent_node) = self.nodes.get_mut(&parent) {
            parent_node.children.push(id);
        }
        Ok(id)
    }

    /// Direct children of a node, in document order.
    #[must_use]
    pub fn iter_children(&self, id: NodeId) -> Vec<NodeId> {
        match self.nodes.get(&id) {
            Some(node) => node.children.clone(),
            None => Vec::new(),
        }
    }

    /// Depth of a node (root = 0), `None` for unknown nodes.
    #[must_use]
    pub fn depth(&self, id: NodeId) -> Option<usize> {
        let mut current = self.nodes.get(&id)?;
        let mut depth = 0usize;
        while let Some(parent_id) = current.parent {
            depth += 1;
            if depth > self.nodes.len() {
                return None;
            }
            current = self.nodes.get(&parent_id)?;
        }
        Some(depth)
    }

    /// Hrefs of `<link rel="stylesheet">` elements, in document order.
    #[must_use]
    pub fn stylesheet_links(&self) -> &[String] {
        &self.stylesheet_links
    }

    /// Records a stylesheet link href (parser use).
    pub fn push_stylesheet_link(&mut self, href: String) {
        self.stylesheet_links.push(href);
    }

    /// Text contents of `<style>` elements, in document order.
    #[must_use]
    pub fn style_blocks(&self) -> &[String] {
        &self.style_blocks
    }

    /// Records a `<style>` block's text (parser use).
    pub fn push_style_block(&mut self, css: String) {
        self.style_blocks.push(css);
    }

    fn collect_text(&self, id: NodeId, depth: usize, out: &mut String) {
        if depth > self.nodes.len() {
            return;
        }
        let Some(node) = self.nodes.get(&id) else {
            return;
        };
        if let NodePayload::Text(text) = &node.payload {
            out.push_str(text);
        }
        let children = node.children.clone();
        for child in children {
            self.collect_text(child, depth + 1, out);
        }
    }
}

impl DomTree for Document {
    fn root_id(&self) -> NodeId {
        self.root
    }

    fn node_kind(&self, node: NodeId) -> Option<NodeKind> {
        self.nodes.get(&node).map(|found| found.payload.kind())
    }

    fn parent_id(&self, node: NodeId) -> Option<NodeId> {
        self.nodes.get(&node).and_then(|found| found.parent)
    }

    fn child_ids(&self, node: NodeId) -> Vec<NodeId> {
        self.iter_children(node)
    }

    fn text_content(&self, node: NodeId) -> Option<String> {
        self.nodes.get(&node)?;
        let mut out = String::new();
        self.collect_text(node, 0, &mut out);
        Some(out)
    }

    fn document_url(&self) -> Option<Url> {
        self.url.clone()
    }
}

/// Object-safe HTML parser contract. Implementations must enforce the
/// supplied [`ResourceLimits`] and never panic on malformed input.
pub trait HtmlParser: Send + Sync {
    /// Parses `html` into a [`Document`] rooted at `url`.
    ///
    /// # Errors
    /// Returns [`DomError`] on limit violations or unrecoverable input.
    fn parse(
        &self,
        html: &str,
        url: Option<Url>,
        limits: &ResourceLimits,
    ) -> Result<Document, DomError>;
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> (Document, NodeId, NodeId) {
        let mut doc = Document::with_default_limits(None);
        let root = doc.root_id();
        let div = doc
            .append_child(
                root,
                NodePayload::Element(ElementData::new("div", BTreeMap::new())),
            )
            .ok()
            .unwrap_or(NodeId::new(0));
        let text = doc
            .append_child(div, NodePayload::Text("hello".to_owned()))
            .ok()
            .unwrap_or(NodeId::new(0));
        (doc, div, text)
    }

    #[test]
    fn document_tree_queries() {
        let (doc, div, text) = sample();
        assert_eq!(doc.node_kind(div), Some(NodeKind::Element));
        assert_eq!(doc.parent_id(text), Some(div));
        assert_eq!(doc.child_ids(div), vec![text]);
        assert_eq!(doc.text_content(doc.root_id()), Some("hello".to_owned()));
        assert_eq!(doc.depth(text), Some(2));
        assert_eq!(doc.node_kind(NodeId::new(9999)), None);
    }

    #[test]
    fn depth_limit_is_enforced() {
        let limits = ResourceLimits {
            max_dom_depth: 1,
            ..ResourceLimits::default()
        };
        let mut doc = Document::new(None, limits);
        let root = doc.root_id();
        let child = doc
            .append_child(root, NodePayload::Text("x".to_owned()))
            .ok()
            .unwrap_or(NodeId::new(0));
        assert!(doc
            .append_child(child, NodePayload::Text("y".to_owned()))
            .is_err());
    }
}

//! DOM arena and HTML parsing contracts.
//!
//! [`Document`] is an arena-addressed tree implementing
//! [`browser_core::DomTree`]. [`Html5Parser`] (in [`parser`]) implements
//! the frozen [`HtmlParser`] contract with a tolerant custom parser.

#![forbid(unsafe_code)]

use std::collections::BTreeMap;

use browser_core::{DomTree, FormState, NodeId, NodeKind, ResourceLimits, Url};
use thiserror::Error;

/// Internal arena construction helpers.
pub(crate) mod builder;
/// Offline Markdown/single-file HTML export (Phase 12).
pub mod export;
/// Tolerant HTML parser producing [`Document`] trees.
pub mod parser;

pub use export::{export_document, ExportFormat};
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
    #[error("text node too large: {len} bytes (maximum {max})")]
    TextTooLarge {
        /// Text length in bytes.
        len: usize,
        /// Configured maximum.
        max: usize,
    },
    #[error("export limit exceeded: maximum {max} bytes")]
    ExportLimitExceeded {
        /// Configured maximum.
        max: usize,
    },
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
    form_state: FormState,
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
            form_state: FormState::default(),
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

    /// Shared form state for this document.
    #[must_use]
    pub const fn form_state(&self) -> &FormState {
        &self.form_state
    }

    /// Mutable form state for script/UI synchronization.
    pub fn form_state_mut(&mut self) -> &mut FormState {
        &mut self.form_state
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

    /// Replaces a node's text content (script host mutation API).
    ///
    /// Text nodes get their payload replaced. Element nodes lose all
    /// children (detached nodes remain in the arena, unreachable from
    /// the root) and gain a single text child unless `text` is empty.
    /// Document and comment nodes are rejected.
    ///
    /// # Errors
    /// Returns [`DomError::InvalidNode`] for unknown nodes and for
    /// Document/Comment targets.
    pub fn set_text(&mut self, node: NodeId, text: &str) -> Result<(), DomError> {
        let is_text_node = matches!(
            self.nodes.get(&node).map(|found| &found.payload),
            Some(NodePayload::Text(_))
        );
        if is_text_node {
            if let Some(target) = self.nodes.get_mut(&node) {
                target.payload = NodePayload::Text(text.to_owned());
            }
            return Ok(());
        }
        let is_element = matches!(
            self.nodes.get(&node).map(|found| &found.payload),
            Some(NodePayload::Element(_))
        );
        if !is_element {
            return Err(DomError::InvalidNode(node));
        }
        // Reuse any direct text child instead of appending a new one on every
        // `textContent` write. Detached nodes stay in the arena, so replacing
        // the payload keeps repeated writes bounded even when the element has
        // other children.
        let (children, reusable_text) = match self.nodes.get(&node) {
            Some(target) => {
                let children = target.children.clone();
                let reusable = children.iter().copied().find(|child| {
                    matches!(
                        self.nodes.get(child).map(|found| &found.payload),
                        Some(NodePayload::Text(_))
                    )
                });
                (children, reusable)
            }
            None => return Err(DomError::InvalidNode(node)),
        };
        let mut kept_text = None;
        for child in children {
            if Some(child) == reusable_text && !text.is_empty() {
                if let Some(child_node) = self.nodes.get_mut(&child) {
                    child_node.payload = NodePayload::Text(text.to_owned());
                }
                kept_text = Some(child);
            } else {
                if let Some(child_node) = self.nodes.get_mut(&child) {
                    child_node.parent = None;
                }
                let is_text = matches!(
                    self.nodes.get(&child).map(|found| &found.payload),
                    Some(NodePayload::Text(_))
                );
                if is_text {
                    self.nodes.remove(&child);
                }
            }
        }
        if let Some(target) = self.nodes.get_mut(&node) {
            target.children.clear();
            if let Some(child) = kept_text {
                target.children.push(child);
            }
        }
        if kept_text.is_none() && !text.is_empty() {
            self.append_child(node, NodePayload::Text(text.to_owned()))
                .map(|_| ())?;
        }
        Ok(())
    }

    /// Sets an attribute on an element node (name lowercased).
    ///
    /// # Errors
    /// Returns [`DomError::InvalidNode`] for unknown or non-element nodes.
    pub fn set_attribute(&mut self, node: NodeId, name: &str, value: &str) -> Result<(), DomError> {
        let Some(target) = self.nodes.get_mut(&node) else {
            return Err(DomError::InvalidNode(node));
        };
        match &mut target.payload {
            NodePayload::Element(data) => {
                data.attributes
                    .insert(name.to_ascii_lowercase(), value.to_owned());
                Ok(())
            }
            _ => Err(DomError::InvalidNode(node)),
        }
    }

    /// Removes an attribute from an element node.
    ///
    /// # Errors
    /// Returns [`DomError::InvalidNode`] for unknown or non-element nodes.
    pub fn remove_attribute(&mut self, node: NodeId, name: &str) -> Result<(), DomError> {
        let Some(target) = self.nodes.get_mut(&node) else {
            return Err(DomError::InvalidNode(node));
        };
        match &mut target.payload {
            NodePayload::Element(data) => {
                data.attributes.remove(&name.to_ascii_lowercase());
                Ok(())
            }
            _ => Err(DomError::InvalidNode(node)),
        }
    }

    /// Moves an existing node under a new parent (script host API).
    ///
    /// The root/document node cannot be moved, and cycles are rejected.
    /// Depth limits account for the moved subtree height.
    ///
    /// # Errors
    /// Returns [`DomError::InvalidNode`] for unknown nodes, the root,
    /// or moves that would create a cycle; [`DomError::DepthLimitExceeded`]
    /// when the moved subtree would exceed the depth cap.
    pub fn append_existing_child(&mut self, parent: NodeId, child: NodeId) -> Result<(), DomError> {
        if !self.nodes.contains_key(&parent) {
            return Err(DomError::InvalidNode(parent));
        }
        let Some(child_parent) = self.nodes.get(&child).map(|child_node| child_node.parent) else {
            return Err(DomError::InvalidNode(child));
        };
        // Cycle check: child must not be an ancestor of parent.
        let mut cursor = Some(parent);
        let mut hops = 0usize;
        while let Some(current) = cursor {
            if current == child {
                return Err(DomError::InvalidNode(child));
            }
            hops += 1;
            if hops > self.nodes.len() {
                return Err(DomError::InvalidNode(child));
            }
            cursor = self.nodes.get(&current).and_then(|n| n.parent);
        }
        let parent_depth = self.depth(parent).ok_or(DomError::InvalidNode(parent))?;
        if parent_depth + 1 + self.subtree_height(child) > self.limits.max_dom_depth {
            return Err(DomError::DepthLimitExceeded {
                max: self.limits.max_dom_depth,
            });
        }
        if let Some(old_parent) = child_parent.and_then(|id| self.nodes.get_mut(&id)) {
            old_parent.children.retain(|candidate| *candidate != child);
        }
        if let Some(child_node) = self.nodes.get_mut(&child) {
            child_node.parent = Some(parent);
        }
        if let Some(parent_node) = self.nodes.get_mut(&parent) {
            if !parent_node.children.contains(&child) {
                parent_node.children.push(child);
            }
        }
        Ok(())
    }

    /// Detaches `child` from `parent`.
    ///
    /// # Errors
    /// Returns [`DomError::InvalidNode`] when the relationship does not exist.
    pub fn remove_child(&mut self, parent: NodeId, child: NodeId) -> Result<(), DomError> {
        let Some(parent_node) = self.nodes.get_mut(&parent) else {
            return Err(DomError::InvalidNode(parent));
        };
        if !parent_node.children.contains(&child) {
            return Err(DomError::InvalidNode(child));
        }
        parent_node.children.retain(|candidate| *candidate != child);
        if let Some(child_node) = self.nodes.get_mut(&child) {
            child_node.parent = None;
        }
        Ok(())
    }

    /// Creates a detached element (script host `createElement` support;
    /// the host attaches it with [`Document::append_existing_child`]).
    ///
    /// # Errors
    /// Returns [`DomError::NodeLimitExceeded`] at the node limit.
    pub fn create_element(&mut self, tag: &str) -> Result<NodeId, DomError> {
        if self.nodes.len() >= self.limits.max_dom_nodes {
            return Err(DomError::NodeLimitExceeded {
                max: self.limits.max_dom_nodes,
            });
        }
        let id = NodeId::new(self.next_id);
        self.next_id = self.next_id.saturating_add(1).max(2);
        self.nodes.insert(
            id,
            ArenaNode {
                id,
                payload: NodePayload::Element(ElementData::new(
                    tag.to_ascii_lowercase(),
                    BTreeMap::new(),
                )),
                parent: None,
                children: Vec::new(),
            },
        );
        Ok(id)
    }

    /// Creates a detached text node (script host `createTextNode` support).
    ///
    /// # Errors
    /// Returns [`DomError::NodeLimitExceeded`] at the node limit or
    /// [`DomError::InvalidNode`] for oversized text.
    pub fn create_text_node(&mut self, text: &str) -> Result<NodeId, DomError> {
        if self.nodes.len() >= self.limits.max_dom_nodes {
            return Err(DomError::NodeLimitExceeded {
                max: self.limits.max_dom_nodes,
            });
        }
        if text.len() > 1024 * 1024 {
            return Err(DomError::TextTooLarge {
                len: text.len(),
                max: 1024 * 1024,
            });
        }
        let id = NodeId::new(self.next_id);
        self.next_id = self.next_id.saturating_add(1).max(2);
        self.nodes.insert(
            id,
            ArenaNode {
                id,
                payload: NodePayload::Text(text.to_owned()),
                parent: None,
                children: Vec::new(),
            },
        );
        Ok(id)
    }

    fn subtree_height(&self, node: NodeId) -> usize {
        let mut max_depth = 0usize;
        let mut stack: Vec<(NodeId, usize)> = vec![(node, 0)];
        let mut visited = 0usize;
        while let Some((current, depth)) = stack.pop() {
            visited += 1;
            if visited > self.nodes.len() {
                break;
            }
            max_depth = max_depth.max(depth);
            if let Some(found) = self.nodes.get(&current) {
                for child in &found.children {
                    stack.push((*child, depth + 1));
                }
            }
        }
        max_depth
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

    fn element_tag_name(&self, node: NodeId) -> Option<String> {
        match &self.nodes.get(&node)?.payload {
            NodePayload::Element(data) => Some(data.tag.clone()),
            _ => None,
        }
    }

    fn element_attribute(&self, node: NodeId, name: &str) -> Option<String> {
        match &self.nodes.get(&node)?.payload {
            NodePayload::Element(data) => data.get_attribute(name).map(ToOwned::to_owned),
            _ => None,
        }
    }

    fn form_state(&self) -> Option<&FormState> {
        Some(&self.form_state)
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

    #[test]
    fn mutation_apis_move_and_edit_nodes() {
        let mut doc = Document::with_default_limits(None);
        let root = doc.root_id();
        let Ok(div) = doc.append_child(
            root,
            NodePayload::Element(ElementData::new("div", BTreeMap::new())),
        ) else {
            return;
        };
        let Ok(paragraph) = doc.append_child(
            div,
            NodePayload::Element(ElementData::new("p", BTreeMap::new())),
        ) else {
            return;
        };
        let Ok(old_text) = doc.append_child(paragraph, NodePayload::Text("old".to_owned())) else {
            return;
        };
        assert!(doc.set_text(paragraph, "new").is_ok());
        assert_eq!(doc.text_content(paragraph), Some("new".to_owned()));
        // The single text child is reused so repeated writes do not leak
        // detached nodes into the arena.
        assert_eq!(doc.parent_id(old_text), Some(paragraph));
        assert!(doc.set_attribute(div, "ID", "Main").is_ok());
        let id_value = doc.node(div).and_then(|found| match &found.payload {
            NodePayload::Element(data) => data.get_attribute("id").map(ToOwned::to_owned),
            _ => None,
        });
        assert_eq!(id_value, Some("Main".to_owned()));
        assert!(doc.append_existing_child(root, paragraph).is_ok());
        assert_eq!(doc.parent_id(paragraph), Some(root));
        assert!(doc.child_ids(div).is_empty());
        // Cycles and root moves are rejected.
        assert!(doc.append_existing_child(paragraph, root).is_err());
        assert!(doc.remove_child(root, paragraph).is_ok());
        assert_eq!(doc.parent_id(paragraph), None);
        let Ok(span) = doc.create_element("SPAN") else {
            return;
        };
        let tag = doc.node(span).and_then(|found| match &found.payload {
            NodePayload::Element(data) => Some(data.tag.clone()),
            _ => None,
        });
        assert_eq!(tag, Some("span".to_owned()));
        assert_eq!(doc.parent_id(span), None);
    }

    #[test]
    fn detached_element_can_be_attached() {
        let mut doc = Document::with_default_limits(None);
        let root = doc.root_id();
        let Ok(element) = doc.create_element("div") else {
            return;
        };
        assert_eq!(doc.parent_id(element), None);
        assert!(doc
            .append_child(element, NodePayload::Text("x".to_owned()))
            .is_ok());
        assert!(doc.append_existing_child(root, element).is_ok());
        assert_eq!(doc.parent_id(element), Some(root));
        assert_eq!(doc.text_content(element), Some("x".to_owned()));
    }

    #[test]
    fn set_text_reuses_text_child_with_siblings() {
        let mut doc = Document::with_default_limits(None);
        let root = doc.root_id();
        let Ok(div) = doc.append_child(
            root,
            NodePayload::Element(ElementData::new("div", BTreeMap::new())),
        ) else {
            return;
        };
        let Ok(text) = doc.append_child(div, NodePayload::Text("old".to_owned())) else {
            return;
        };
        let Ok(span) = doc.append_child(
            div,
            NodePayload::Element(ElementData::new("span", BTreeMap::new())),
        ) else {
            return;
        };
        let before = doc.node_count();
        assert!(doc.set_text(div, "new").is_ok());
        assert_eq!(doc.text_content(div), Some("new".to_owned()));
        assert_eq!(doc.parent_id(text), Some(div));
        assert_eq!(doc.parent_id(span), None);
        assert_eq!(doc.node_count(), before);
    }
}

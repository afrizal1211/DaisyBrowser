//! Bounded shadow DOM used while a script runs.
//!
//! The host is only callable when JavaScript is not executing, so the engine
//! keeps a snapshot of the document plus a queue of mutations. Detached
//! elements get temporary handles; the engine resolves them to real
//! [`NodeId`]s while applying the queue in order.

use std::collections::{BTreeMap, BTreeSet};

use browser_core::{NodeId, NodeKind};

use crate::{JsError, JsHost};

/// Engine-local node handle. Existing nodes use their `NodeId`; detached
/// elements use descending temporary handles.
pub(crate) type Handle = u64;

pub(crate) const NO_HANDLE: Handle = 0;

pub(crate) const MAX_TAG_BYTES: usize = 128;
pub(crate) const MAX_ATTRIBUTE_NAME_BYTES: usize = 256;
pub(crate) const MAX_ATTRIBUTE_VALUE_BYTES: usize = 64 * 1024;
pub(crate) const MAX_TEXT_BYTES: usize = 1024 * 1024;
pub(crate) const MAX_DOCUMENT_TEXT_BYTES: usize = 16 * 1024 * 1024;
pub(crate) const MAX_DOCUMENT_ATTRIBUTE_BYTES: usize = 16 * 1024 * 1024;

#[derive(Clone, Debug)]
pub(crate) struct ShadowNode {
    pub(crate) parent: Option<Handle>,
    pub(crate) children: Vec<Handle>,
    pub(crate) kind: NodeKind,
    pub(crate) tag: String,
    pub(crate) text: String,
    pub(crate) attributes: BTreeMap<String, String>,
    pub(crate) existing: Option<NodeId>,
}

#[derive(Clone, Debug)]
pub(crate) enum DomMutation {
    CreateElement {
        handle: Handle,
        tag: String,
    },
    SetText {
        handle: Handle,
        text: String,
    },
    SetAttribute {
        handle: Handle,
        name: String,
        value: String,
    },
    RemoveAttribute {
        handle: Handle,
        name: String,
    },
    AppendChild {
        parent: Handle,
        child: Handle,
    },
    RemoveChild {
        parent: Handle,
        child: Handle,
    },
}

#[derive(Debug)]
pub(crate) struct ShadowDom {
    nodes: BTreeMap<Handle, ShadowNode>,
    root: Handle,
    next_temp: Handle,
    mutations: Vec<DomMutation>,
    mutation_cap: usize,
    mutation_limit_hit: bool,
    attribute_bytes: usize,
    text_bytes: usize,
}

impl ShadowDom {
    /// Snapshots a host document. Cycles and oversized trees are cut off.
    pub(crate) fn from_host(host: &dyn JsHost) -> Self {
        let root = host.root_node().get();
        let mut nodes: BTreeMap<Handle, ShadowNode> = BTreeMap::new();
        let mut seen: BTreeSet<Handle> = BTreeSet::new();
        let mut text_bytes = 0usize;
        let mut attribute_bytes = 0usize;
        let mut stack = vec![host.root_node()];
        while let Some(id) = stack.pop() {
            let handle = id.get();
            if handle == NO_HANDLE || !seen.insert(handle) {
                continue;
            }
            if seen.len() > browser_core::ResourceLimits::default().max_dom_nodes {
                break;
            }
            let kind = host.node_kind(id).unwrap_or(NodeKind::Element);
            let tag = host.node_tag(id).unwrap_or_default();
            // Only text nodes own text. Element text is derived from children
            // so a deep document costs O(nodes), not O(text * depth).
            let text = if kind == NodeKind::Text {
                host.node_text(id).unwrap_or_default()
            } else {
                String::new()
            };
            text_bytes = text_bytes.saturating_add(text.len());
            let attributes: BTreeMap<String, String> =
                host.node_attributes(id).into_iter().collect();
            for (name, value) in &attributes {
                attribute_bytes = attribute_bytes
                    .saturating_add(name.len())
                    .saturating_add(value.len());
            }
            let child_ids = host.node_children(id);
            let children: Vec<Handle> = child_ids.iter().map(|child| child.get()).collect();
            for child in child_ids.into_iter().rev() {
                stack.push(child);
            }
            nodes.insert(
                handle,
                ShadowNode {
                    parent: host.node_parent(id).map(NodeId::get),
                    children,
                    kind,
                    tag,
                    text,
                    attributes,
                    existing: Some(id),
                },
            );
        }
        Self {
            nodes,
            root,
            next_temp: Handle::MAX,
            mutations: Vec::new(),
            mutation_cap: usize::MAX,
            mutation_limit_hit: false,
            attribute_bytes,
            text_bytes,
        }
    }

    /// Builds a lone document root for tests and empty hosts.
    #[cfg(test)]
    pub(crate) fn new_empty(root: NodeId) -> Self {
        let handle = root.get();
        let mut nodes: BTreeMap<Handle, ShadowNode> = BTreeMap::new();
        nodes.insert(
            handle,
            ShadowNode {
                parent: None,
                children: Vec::new(),
                kind: NodeKind::Document,
                tag: String::new(),
                text: String::new(),
                attributes: BTreeMap::new(),
                existing: Some(root),
            },
        );
        Self {
            nodes,
            root: handle,
            next_temp: Handle::MAX,
            mutations: Vec::new(),
            mutation_cap: usize::MAX,
            mutation_limit_hit: false,
            attribute_bytes: 0,
            text_bytes: 0,
        }
    }

    pub(crate) fn set_mutation_cap(&mut self, cap: usize) {
        self.mutation_cap = cap;
    }

    pub(crate) fn mutation_limit_hit(&self) -> bool {
        self.mutation_limit_hit
    }

    fn record_mutation(&mut self, mutation: DomMutation) {
        if self.mutations.len() >= self.mutation_cap {
            self.mutation_limit_hit = true;
            return;
        }
        self.mutations.push(mutation);
    }

    pub(crate) fn mutations(&self) -> &[DomMutation] {
        &self.mutations
    }

    pub(crate) fn clear_mutations(&mut self) {
        self.mutations.clear();
    }

    /// Text content: own text for a text node, else descendant text nodes
    /// in document order. Falls back to the node's own stored text when
    /// there are no text descendants (the state after `set_text`).
    pub(crate) fn text_content(&self, handle: Handle) -> String {
        let Some(node) = self.nodes.get(&handle) else {
            return String::new();
        };
        if node.kind == NodeKind::Text {
            return node.text.clone();
        }
        let mut out = String::new();
        let mut stack: Vec<Handle> = node.children.iter().rev().copied().collect();
        let limit = self.nodes.len().saturating_add(1);
        let mut visited = 0usize;
        while let Some(current) = stack.pop() {
            visited = visited.saturating_add(1);
            if visited > limit {
                break;
            }
            let Some(child) = self.nodes.get(&current) else {
                continue;
            };
            if child.kind == NodeKind::Text {
                out.push_str(&child.text);
            }
            for grandchild in child.children.iter().rev() {
                stack.push(*grandchild);
            }
        }
        if out.is_empty() {
            node.text.clone()
        } else {
            out
        }
    }

    pub(crate) fn root(&self) -> Handle {
        self.root
    }

    pub(crate) fn node(&self, handle: Handle) -> Option<&ShadowNode> {
        self.nodes.get(&handle)
    }

    /// Document-order walk of the connected tree.
    pub(crate) fn document_order(&self) -> Vec<Handle> {
        let mut out = Vec::new();
        let mut stack = vec![self.root];
        let mut seen = BTreeSet::new();
        while let Some(handle) = stack.pop() {
            if !seen.insert(handle) {
                continue;
            }
            let Some(node) = self.nodes.get(&handle) else {
                continue;
            };
            out.push(handle);
            for child in node.children.iter().rev() {
                stack.push(*child);
            }
        }
        out
    }

    pub(crate) fn element_by_id(&self, id: &str) -> Option<Handle> {
        self.document_order()
            .into_iter()
            .find(|handle| self.attribute(*handle, "id").as_deref() == Some(id))
    }

    pub(crate) fn query_selector(&self, selector: &str) -> Option<Handle> {
        self.query_selector_all(selector).into_iter().next()
    }

    pub(crate) fn query_selector_all(&self, selector: &str) -> Vec<Handle> {
        // Native selector work is not interruptible by the QuickJS deadline,
        // so bound both the selector and the scan.
        const MAX_SELECTOR_BYTES: usize = 1024;
        const MAX_SCANNED_NODES: usize = 20_000;
        const MAX_RESULTS: usize = 1_000;
        if selector.is_empty() || selector.len() > MAX_SELECTOR_BYTES {
            return Vec::new();
        }
        let mut out = Vec::new();
        for (scanned, handle) in self.document_order().into_iter().enumerate() {
            if scanned >= MAX_SCANNED_NODES || out.len() >= MAX_RESULTS {
                break;
            }
            if self.matches(handle, selector) {
                out.push(handle);
            }
        }
        out
    }

    pub(crate) fn attribute(&self, handle: Handle, name: &str) -> Option<String> {
        self.nodes.get(&handle).and_then(|node| {
            node.attributes
                .iter()
                .find(|(key, _)| key.eq_ignore_ascii_case(name))
                .map(|(_, value)| value.clone())
        })
    }

    fn alloc_handle(&mut self) -> Handle {
        // Skip handles already present in the snapshot (temp handles
        // descend from MAX, so a fresh snapshot's next_temp=MAX would
        // otherwise collide with the first created element).
        let mut handle = self.next_temp;
        while handle > 1 && self.nodes.contains_key(&handle) {
            handle -= 1;
        }
        self.next_temp = handle.saturating_sub(1).max(1);
        handle
    }

    pub(crate) fn create_element(&mut self, tag: &str) -> Handle {
        if self.mutation_limit_hit || tag.is_empty() || tag.len() > MAX_TAG_BYTES {
            return NO_HANDLE;
        }
        let handle = self.alloc_handle();
        let stored_tag = tag.to_ascii_lowercase();
        self.nodes.insert(
            handle,
            ShadowNode {
                parent: None,
                children: Vec::new(),
                kind: NodeKind::Element,
                tag: stored_tag.clone(),
                text: String::new(),
                attributes: BTreeMap::new(),
                existing: None,
            },
        );
        self.record_mutation(DomMutation::CreateElement {
            handle,
            tag: stored_tag,
        });
        handle
    }

    /// Creates a detached text node handle (for `createTextNode` and
    /// fragment import). Returns NO_HANDLE when caps are hit.
    pub(crate) fn create_text_node(&mut self, text: &str) -> Handle {
        if self.mutation_limit_hit || text.len() > MAX_TEXT_BYTES {
            return NO_HANDLE;
        }
        let new_total = self.text_bytes.saturating_add(text.len());
        if new_total > MAX_DOCUMENT_TEXT_BYTES {
            return NO_HANDLE;
        }
        let handle = self.alloc_handle();
        self.nodes.insert(
            handle,
            ShadowNode {
                parent: None,
                children: Vec::new(),
                kind: NodeKind::Text,
                tag: String::new(),
                text: text.to_owned(),
                attributes: BTreeMap::new(),
                existing: None,
            },
        );
        self.text_bytes = new_total;
        self.record_mutation(DomMutation::SetText {
            handle,
            text: text.to_owned(),
        });
        handle
    }

    pub(crate) fn set_text(&mut self, handle: Handle, text: &str) -> bool {
        if self.mutation_limit_hit || text.len() > MAX_TEXT_BYTES {
            return false;
        }
        let kind = match self.nodes.get(&handle) {
            Some(node) => node.kind,
            None => return false,
        };
        if kind == NodeKind::Text {
            let old_len = match self.nodes.get(&handle) {
                Some(node) => node.text.len(),
                None => return false,
            };
            let new_total = self
                .text_bytes
                .saturating_sub(old_len)
                .saturating_add(text.len());
            if new_total > MAX_DOCUMENT_TEXT_BYTES {
                return false;
            }
            if let Some(node) = self.nodes.get_mut(&handle) {
                node.text = text.to_owned();
            }
            self.text_bytes = new_total;
            self.record_mutation(DomMutation::SetText {
                handle,
                text: text.to_owned(),
            });
            return true;
        }
        if kind != NodeKind::Element {
            return false;
        }
        let old_children = match self.nodes.get(&handle) {
            Some(node) => node.children.clone(),
            None => return false,
        };
        let old_text_bytes: usize = old_children
            .iter()
            .filter_map(|child| self.nodes.get(child))
            .filter(|node| node.kind == NodeKind::Text)
            .map(|node| node.text.len())
            .sum();
        let new_total = self
            .text_bytes
            .saturating_sub(old_text_bytes)
            .saturating_add(text.len());
        if new_total > MAX_DOCUMENT_TEXT_BYTES {
            return false;
        }
        let text_handle = if text.is_empty() {
            None
        } else {
            let text_handle = self.alloc_handle();
            self.nodes.insert(
                text_handle,
                ShadowNode {
                    parent: Some(handle),
                    children: Vec::new(),
                    kind: NodeKind::Text,
                    tag: String::new(),
                    text: text.to_owned(),
                    attributes: BTreeMap::new(),
                    existing: None,
                },
            );
            Some(text_handle)
        };
        {
            let Some(node) = self.nodes.get_mut(&handle) else {
                return false;
            };
            node.children.clear();
            node.text.clear();
            if let Some(text_handle) = text_handle {
                node.children.push(text_handle);
            }
        }
        for child in old_children {
            let is_text = self
                .nodes
                .get(&child)
                .is_some_and(|node| node.kind == NodeKind::Text);
            if is_text {
                self.nodes.remove(&child);
            } else if let Some(child_node) = self.nodes.get_mut(&child) {
                child_node.parent = None;
            }
        }
        self.text_bytes = new_total;
        self.record_mutation(DomMutation::SetText {
            handle,
            text: text.to_owned(),
        });
        true
    }

    pub(crate) fn set_attribute(&mut self, handle: Handle, name: &str, value: &str) -> bool {
        if self.mutation_limit_hit
            || name.is_empty()
            || name.len() > MAX_ATTRIBUTE_NAME_BYTES
            || value.len() > MAX_ATTRIBUTE_VALUE_BYTES
        {
            return false;
        }
        let key = name.to_ascii_lowercase();
        let old_len = self
            .nodes
            .get(&handle)
            .and_then(|node| node.attributes.get(&key))
            .map(String::len)
            .unwrap_or(0);
        let new_total = self
            .attribute_bytes
            .saturating_sub(old_len)
            .saturating_add(value.len());
        if new_total > MAX_DOCUMENT_ATTRIBUTE_BYTES {
            return false;
        }
        let ok = match self.nodes.get_mut(&handle) {
            Some(node) => {
                node.attributes.insert(key.clone(), value.to_owned());
                true
            }
            None => false,
        };
        if ok {
            self.attribute_bytes = new_total;
            self.record_mutation(DomMutation::SetAttribute {
                handle,
                name: key,
                value: value.to_owned(),
            });
        }
        ok
    }

    pub(crate) fn remove_attribute(&mut self, handle: Handle, name: &str) -> bool {
        if self.mutation_limit_hit || name.is_empty() || name.len() > MAX_ATTRIBUTE_NAME_BYTES {
            return false;
        }
        let key = name.to_ascii_lowercase();
        let old_len = self
            .nodes
            .get(&handle)
            .and_then(|node| node.attributes.get(&key))
            .map(String::len)
            .unwrap_or(0);
        let ok = match self.nodes.get_mut(&handle) {
            Some(node) => node.attributes.remove(&key).is_some(),
            None => false,
        };
        if ok {
            self.attribute_bytes = self.attribute_bytes.saturating_sub(old_len);
            self.record_mutation(DomMutation::RemoveAttribute { handle, name: key });
        }
        ok
    }

    pub(crate) fn append_child(&mut self, parent: Handle, child: Handle) -> bool {
        if self.mutation_limit_hit {
            return false;
        }
        if parent == child || !self.nodes.contains_key(&parent) || !self.nodes.contains_key(&child)
        {
            return false;
        }
        if self.is_ancestor(child, parent) {
            return false;
        }
        if let Some(old_parent) = self.nodes.get(&child).and_then(|node| node.parent) {
            if let Some(old) = self.nodes.get_mut(&old_parent) {
                old.children.retain(|candidate| *candidate != child);
            }
        }
        if let Some(node) = self.nodes.get_mut(&child) {
            node.parent = Some(parent);
        }
        if let Some(node) = self.nodes.get_mut(&parent) {
            if !node.children.contains(&child) {
                node.children.push(child);
            }
        }
        self.record_mutation(DomMutation::AppendChild { parent, child });
        true
    }

    pub(crate) fn remove_child(&mut self, parent: Handle, child: Handle) -> bool {
        if self.mutation_limit_hit {
            return false;
        }
        let has_child = self
            .nodes
            .get(&parent)
            .is_some_and(|node| node.children.contains(&child));
        if !has_child {
            return false;
        }
        if let Some(node) = self.nodes.get_mut(&parent) {
            node.children.retain(|candidate| *candidate != child);
        }
        if let Some(node) = self.nodes.get_mut(&child) {
            node.parent = None;
        }
        self.record_mutation(DomMutation::RemoveChild { parent, child });
        true
    }

    fn is_ancestor(&self, ancestor: Handle, node: Handle) -> bool {
        let mut current = Some(node);
        let mut hops = 0usize;
        while let Some(handle) = current {
            if handle == ancestor {
                return true;
            }
            hops = hops.saturating_add(1);
            if hops > self.nodes.len() {
                return false;
            }
            current = self.nodes.get(&handle).and_then(|entry| entry.parent);
        }
        false
    }

    fn matches(&self, handle: Handle, selector: &str) -> bool {
        let Some(node) = self.nodes.get(&handle) else {
            return false;
        };
        if node.kind != NodeKind::Element {
            return false;
        }
        selector
            .split(',')
            .any(|part| self.matches_compound(node, part.trim()))
    }

    fn matches_compound(&self, node: &ShadowNode, selector: &str) -> bool {
        if selector.is_empty() {
            return false;
        }
        if selector == "*" {
            return true;
        }
        let mut rest = selector;
        let tag_len = rest.find(['#', '.', '[']).unwrap_or(rest.len());
        if tag_len > 0 {
            let tag = &rest[..tag_len];
            if !node.tag.eq_ignore_ascii_case(tag) {
                return false;
            }
            rest = &rest[tag_len..];
        }
        while !rest.is_empty() {
            if let Some(after_hash) = rest.strip_prefix('#') {
                let len = after_hash.find(['#', '.', '[']).unwrap_or(after_hash.len());
                let id = &after_hash[..len];
                if node.attributes.get("id").map(String::as_str) != Some(id) {
                    return false;
                }
                rest = &after_hash[len..];
            } else if let Some(after_dot) = rest.strip_prefix('.') {
                let len = after_dot.find(['#', '.', '[']).unwrap_or(after_dot.len());
                let class = &after_dot[..len];
                let has_class = node
                    .attributes
                    .get("class")
                    .is_some_and(|value| value.split_whitespace().any(|item| item == class));
                if !has_class {
                    return false;
                }
                rest = &after_dot[len..];
            } else if let Some(after_open) = rest.strip_prefix('[') {
                let Some(end) = after_open.find(']') else {
                    return false;
                };
                let inner = &after_open[..end];
                let (name, expected) = match inner.split_once('=') {
                    Some((name, value)) => (
                        name.trim(),
                        Some(value.trim().trim_matches('"').trim_matches('\'')),
                    ),
                    None => (inner.trim(), None),
                };
                let actual = node
                    .attributes
                    .iter()
                    .find(|(key, _)| key.eq_ignore_ascii_case(name))
                    .map(|(_, value)| value.as_str());
                match (actual, expected) {
                    (Some(actual), Some(expected)) if actual != expected => return false,
                    (None, _) => return false,
                    _ => {}
                }
                rest = &after_open[end + 1..];
            } else {
                return false;
            }
        }
        true
    }
}

/// Resolves a shadow handle to a real node while applying a mutation queue.
pub(crate) fn resolve_handle(
    handle: Handle,
    resolved: &BTreeMap<Handle, NodeId>,
    shadow: &ShadowDom,
) -> Result<NodeId, JsError> {
    if let Some(id) = resolved.get(&handle) {
        return Ok(*id);
    }
    if let Some(node) = shadow.node(handle) {
        if let Some(id) = node.existing {
            return Ok(id);
        }
    }
    Err(JsError::Host(format!("unresolved DOM handle {handle}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn oversized_text_and_attributes_are_rejected() {
        let mut shadow = ShadowDom::new_empty(NodeId::new(1));
        let element = shadow.create_element("div");
        assert!(shadow.set_text(element, "ok"));
        let huge_text = "x".repeat(MAX_TEXT_BYTES + 1);
        assert!(!shadow.set_text(element, &huge_text));
        let huge_value = "y".repeat(MAX_ATTRIBUTE_VALUE_BYTES + 1);
        assert!(!shadow.set_attribute(element, "data-x", &huge_value));
    }

    #[test]
    fn repeated_set_text_does_not_grow_the_node_map() {
        let mut shadow = ShadowDom::new_empty(NodeId::new(1));
        let element = shadow.create_element("p");
        assert!(shadow.set_text(element, "one"));
        let after_first = shadow.nodes.len();
        assert!(shadow.set_text(element, "two"));
        assert!(shadow.set_text(element, "three"));
        assert_eq!(shadow.nodes.len(), after_first);
        assert_eq!(shadow.text_content(element), "three");
    }
}

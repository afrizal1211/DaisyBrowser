//! DOM construction helpers shared by HTML parsing code.
//!
//! These helpers are crate-internal. They normalize tag and attribute
//! names, delegate limit enforcement to [`Document::append_child`], and
//! keep tree construction arena-based.

use std::collections::BTreeMap;

use browser_core::{DomTree, NodeId, ResourceLimits, Url};

use crate::{Document, DomError, ElementData, NodePayload};

/// Creates a document with only a document root node.
pub(crate) fn new_document(url: Option<Url>, limits: &ResourceLimits) -> Document {
    Document::new(url, *limits)
}

/// Appends an element under `parent`.
///
/// The tag is trimmed and ASCII-lowercased. Attribute names are
/// ASCII-lowercased; attribute values are preserved as supplied.
pub(crate) fn append_element(
    doc: &mut Document,
    parent: NodeId,
    tag: &str,
    attributes: BTreeMap<String, String>,
) -> Result<NodeId, DomError> {
    let tag = tag.trim().to_ascii_lowercase();
    let mut lowered = BTreeMap::new();
    for (name, value) in attributes {
        lowered.insert(name.to_ascii_lowercase(), value);
    }
    doc.append_child(
        parent,
        NodePayload::Element(ElementData {
            tag,
            attributes: lowered,
        }),
    )
}

/// Appends a text node under `parent` unless `text` is empty.
pub(crate) fn append_text(
    doc: &mut Document,
    parent: NodeId,
    text: &str,
) -> Result<Option<NodeId>, DomError> {
    if text.is_empty() {
        return Ok(None);
    }
    match doc.append_child(parent, NodePayload::Text(text.to_owned())) {
        Ok(id) => Ok(Some(id)),
        Err(error) => Err(error),
    }
}

/// Appends a comment node under `parent`.
pub(crate) fn append_comment(
    doc: &mut Document,
    parent: NodeId,
    text: &str,
) -> Result<NodeId, DomError> {
    doc.append_child(parent, NodePayload::Comment(text.to_owned()))
}

/// Returns the text of the first `title` element in arena order.
///
/// The stored text is returned as-is when its trimmed form is
/// non-empty. Returns `None` when no title element exists, or when
/// the first title element has no non-whitespace text.
#[allow(dead_code)]
pub(crate) fn document_title(doc: &Document) -> Option<String> {
    for node in doc.nodes.values() {
        let is_title = match &node.payload {
            NodePayload::Element(data) => data.tag.eq_ignore_ascii_case("title"),
            _ => false,
        };
        if is_title {
            let text = doc.text_content(node.id)?;
            if text.trim().is_empty() {
                return None;
            }
            return Some(text);
        }
    }
    None
}

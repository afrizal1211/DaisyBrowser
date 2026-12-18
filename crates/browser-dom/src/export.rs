//! Offline export of a DOM subtree to Markdown or sanitized single-file HTML.
//!
//! The HTML export drops active content (`script`, `style`, `iframe`,
//! `object`, `embed`, `link`, `meta`, `base`) and only keeps a small
//! attribute allowlist with `http`/`https`/`mailto` or fragment URLs.

use browser_core::{DomTree, NodeId, ResourceLimits};

use crate::{Document, DomError, NodePayload};

/// Export target format.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ExportFormat {
    /// Markdown article text.
    Markdown,
    /// One self-contained HTML file with no active content.
    SingleFileHtml,
}

struct Budget {
    max: usize,
    out: String,
}

impl Budget {
    fn new(max: usize) -> Self {
        Self {
            max,
            out: String::new(),
        }
    }

    fn push(&mut self, text: &str) -> Result<(), DomError> {
        if self.out.len().saturating_add(text.len()) > self.max {
            return Err(DomError::ExportLimitExceeded { max: self.max });
        }
        self.out.push_str(text);
        Ok(())
    }
}

/// Exports `root`'s subtree from `document`.
///
/// # Errors
/// Returns [`DomError::InvalidNode`] for a missing root and
/// [`DomError::ExportLimitExceeded`] when `limits.max_export_bytes` is reached.
pub fn export_document(
    document: &Document,
    root: NodeId,
    format: ExportFormat,
    limits: &ResourceLimits,
) -> Result<String, DomError> {
    if document.node(root).is_none() {
        return Err(DomError::InvalidNode(root));
    }
    let mut budget = Budget::new(limits.max_export_bytes);
    let mut visited = 0usize;
    match format {
        ExportFormat::SingleFileHtml => {
            budget.push("<!doctype html>\n<html><head><meta charset=\"utf-8\">")?;
            budget.push("<title>Exported page</title></head><body>\n")?;
            write_html(document, root, 0, limits, &mut visited, &mut budget)?;
            budget.push("\n</body></html>\n")?;
        }
        ExportFormat::Markdown => {
            write_markdown(document, root, 0, limits, &mut visited, &mut budget)?;
        }
    }
    Ok(budget.out)
}

fn write_html(
    document: &Document,
    id: NodeId,
    depth: usize,
    limits: &ResourceLimits,
    visited: &mut usize,
    budget: &mut Budget,
) -> Result<(), DomError> {
    if depth > limits.max_dom_depth || *visited >= limits.max_dom_nodes {
        return Ok(());
    }
    *visited = visited.saturating_add(1);
    let Some(node) = document.node(id) else {
        return Ok(());
    };
    match &node.payload {
        NodePayload::Text(text) => budget.push(&escape_html(text))?,
        NodePayload::Comment(_) | NodePayload::Document => {}
        NodePayload::Element(data) => {
            let tag = data.tag.to_ascii_lowercase();
            if matches!(
                tag.as_str(),
                "script"
                    | "style"
                    | "iframe"
                    | "object"
                    | "embed"
                    | "link"
                    | "meta"
                    | "base"
                    | "template"
            ) {
                return Ok(());
            }
            let allowed = matches!(
                tag.as_str(),
                "a" | "article"
                    | "aside"
                    | "b"
                    | "blockquote"
                    | "br"
                    | "code"
                    | "div"
                    | "em"
                    | "figcaption"
                    | "figure"
                    | "h1"
                    | "h2"
                    | "h3"
                    | "h4"
                    | "h5"
                    | "h6"
                    | "hr"
                    | "i"
                    | "img"
                    | "li"
                    | "main"
                    | "ol"
                    | "p"
                    | "pre"
                    | "rp"
                    | "rt"
                    | "ruby"
                    | "section"
                    | "span"
                    | "strong"
                    | "table"
                    | "tbody"
                    | "td"
                    | "th"
                    | "thead"
                    | "tr"
                    | "u"
                    | "ul"
            );
            if !allowed {
                return write_children_html(document, id, depth, limits, visited, budget);
            }
            let mut open = format!("<{tag}");
            for (name, value) in &data.attributes {
                let name = name.to_ascii_lowercase();
                let keep = match name.as_str() {
                    "href" => {
                        sanitize_url(value).map(|url| format!(" href=\"{}\"", escape_html(&url)))
                    }
                    "src" => {
                        sanitize_url(value).map(|url| format!(" src=\"{}\"", escape_html(&url)))
                    }
                    "alt" | "title" => Some(format!(" {name}=\"{}\"", escape_html(value))),
                    "colspan" | "rowspan" => {
                        let digits: String =
                            value.chars().filter(char::is_ascii_digit).take(4).collect();
                        if digits.is_empty() {
                            None
                        } else {
                            Some(format!(" {name}=\"{digits}\""))
                        }
                    }
                    _ => None,
                };
                if let Some(keep) = keep {
                    open.push_str(&keep);
                }
            }
            let void = matches!(tag.as_str(), "br" | "hr" | "img");
            open.push('>');
            budget.push(&open)?;
            if !void {
                write_children_html(document, id, depth, limits, visited, budget)?;
                budget.push(&format!("</{tag}>"))?;
            }
        }
    }
    Ok(())
}

fn write_children_html(
    document: &Document,
    id: NodeId,
    depth: usize,
    limits: &ResourceLimits,
    visited: &mut usize,
    budget: &mut Budget,
) -> Result<(), DomError> {
    for child in document.child_ids(id) {
        write_html(document, child, depth + 1, limits, visited, budget)?;
    }
    Ok(())
}

fn write_markdown(
    document: &Document,
    id: NodeId,
    depth: usize,
    limits: &ResourceLimits,
    visited: &mut usize,
    budget: &mut Budget,
) -> Result<(), DomError> {
    if depth > limits.max_dom_depth || *visited >= limits.max_dom_nodes {
        return Ok(());
    }
    *visited = visited.saturating_add(1);
    let Some(node) = document.node(id) else {
        return Ok(());
    };
    match &node.payload {
        NodePayload::Text(text) => budget.push(text)?,
        NodePayload::Comment(_) | NodePayload::Document => {}
        NodePayload::Element(data) => {
            let tag = data.tag.to_ascii_lowercase();
            match tag.as_str() {
                "script" | "style" | "iframe" | "object" | "embed" | "template" => return Ok(()),
                "h1" | "h2" | "h3" | "h4" | "h5" | "h6" => {
                    let level = tag.as_bytes().get(1).copied().unwrap_or(b'1') - b'0';
                    budget.push(&format!("\n\n{} ", "#".repeat(usize::from(level))))?;
                    write_md_children(document, id, depth, limits, visited, budget)?;
                    budget.push("\n\n")?;
                }
                "p" | "div" | "section" | "article" | "main" | "blockquote" | "figure"
                | "figcaption" => {
                    budget.push("\n\n")?;
                    write_md_children(document, id, depth, limits, visited, budget)?;
                    budget.push("\n\n")?;
                }
                "br" => budget.push("\n")?,
                "hr" => budget.push("\n\n---\n\n")?,
                "strong" | "b" => {
                    budget.push("**")?;
                    write_md_children(document, id, depth, limits, visited, budget)?;
                    budget.push("**")?;
                }
                "em" | "i" => {
                    budget.push("*")?;
                    write_md_children(document, id, depth, limits, visited, budget)?;
                    budget.push("*")?;
                }
                "code" => {
                    budget.push("`")?;
                    write_md_children(document, id, depth, limits, visited, budget)?;
                    budget.push("`")?;
                }
                "pre" => {
                    budget.push("\n```\n")?;
                    write_md_children(document, id, depth, limits, visited, budget)?;
                    budget.push("\n```\n")?;
                }
                "ul" | "ol" => write_md_children(document, id, depth, limits, visited, budget)?,
                "li" => {
                    budget.push("\n- ")?;
                    write_md_children(document, id, depth, limits, visited, budget)?;
                }
                "a" => {
                    budget.push("[")?;
                    write_md_children(document, id, depth, limits, visited, budget)?;
                    let href = data
                        .get_attribute("href")
                        .and_then(sanitize_url)
                        .unwrap_or_default();
                    budget.push(&format!("]({href})"))?;
                }
                "img" => {
                    let alt = data.get_attribute("alt").unwrap_or("");
                    let src = data
                        .get_attribute("src")
                        .and_then(sanitize_url)
                        .unwrap_or_default();
                    budget.push(&format!("![{}]({src})", alt.replace(']', "\\]")))?;
                }
                _ => write_md_children(document, id, depth, limits, visited, budget)?,
            }
        }
    }
    Ok(())
}

fn write_md_children(
    document: &Document,
    id: NodeId,
    depth: usize,
    limits: &ResourceLimits,
    visited: &mut usize,
    budget: &mut Budget,
) -> Result<(), DomError> {
    for child in document.child_ids(id) {
        write_markdown(document, child, depth + 1, limits, visited, budget)?;
    }
    Ok(())
}

fn sanitize_url(value: &str) -> Option<String> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.starts_with('#') {
        return Some(trimmed.to_owned());
    }
    let url = browser_core::Url::parse(trimmed).ok()?;
    match url.scheme() {
        "http" | "https" | "mailto" => Some(url.to_string()),
        _ => None,
    }
}

fn escape_html(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(ch),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;
    use crate::{ElementData, NodePayload};

    fn sample() -> Option<(Document, NodeId)> {
        let mut document = Document::with_default_limits(None);
        let root = document.root_id();
        let article = document
            .append_child(
                root,
                NodePayload::Element(ElementData::new("article", BTreeMap::new())),
            )
            .ok()?;
        let heading = document
            .append_child(
                article,
                NodePayload::Element(ElementData::new("h1", BTreeMap::new())),
            )
            .ok()?;
        document
            .append_child(heading, NodePayload::Text("Hello".to_owned()))
            .ok()?;
        let link = document
            .append_child(
                article,
                NodePayload::Element(ElementData::new("a", BTreeMap::new())),
            )
            .ok()?;
        document
            .set_attribute(link, "href", "javascript:alert(1)")
            .ok()?;
        document
            .append_child(link, NodePayload::Text("bad link".to_owned()))
            .ok()?;
        let image = document
            .append_child(
                article,
                NodePayload::Element(ElementData::new("img", BTreeMap::new())),
            )
            .ok()?;
        document
            .set_attribute(image, "src", "file:///etc/passwd")
            .ok()?;
        document
            .append_child(
                article,
                NodePayload::Element(ElementData::new("script", BTreeMap::new())),
            )
            .ok()?;
        document
            .append_child(article, NodePayload::Text("<tag>".to_owned()))
            .ok()?;
        Some((document, article))
    }

    #[test]
    fn html_export_drops_active_content_and_unsafe_urls() {
        let Some((document, article)) = sample() else {
            return;
        };
        let Ok(exported) = export_document(
            &document,
            article,
            ExportFormat::SingleFileHtml,
            &ResourceLimits::default(),
        ) else {
            return;
        };
        assert!(exported.contains("<h1>Hello</h1>"));
        assert!(!exported.contains("<script"));
        assert!(!exported.contains("javascript:"));
        assert!(!exported.contains("file:"));
        assert!(exported.contains("&lt;tag&gt;"));
    }

    #[test]
    fn markdown_export_keeps_text_and_sanitizes_links() {
        let Some((document, article)) = sample() else {
            return;
        };
        let Ok(exported) = export_document(
            &document,
            article,
            ExportFormat::Markdown,
            &ResourceLimits::default(),
        ) else {
            return;
        };
        assert!(exported.contains("# Hello"));
        assert!(exported.contains("bad link"));
        assert!(!exported.contains("javascript:"));
    }

    #[test]
    fn export_limit_is_enforced() {
        let Some((document, article)) = sample() else {
            return;
        };
        let limits = ResourceLimits {
            max_export_bytes: 8,
            ..ResourceLimits::default()
        };
        assert!(matches!(
            export_document(&document, article, ExportFormat::SingleFileHtml, &limits),
            Err(DomError::ExportLimitExceeded { .. })
        ));
    }
}

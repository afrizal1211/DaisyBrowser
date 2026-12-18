//! Tolerant HTML tokenizer and tree builder.
//!
//! This module uses a small custom scanner rather than a complete
//! HTML5 tree-construction algorithm. Accepted deviations from the
//! full HTML5 algorithm include:
//!
//! - No adoption-agency algorithm and no reconstruction of active
//!   formatting elements. Misnested end tags close intervening open
//!   elements by truncating the open-element stack.
//! - No foster parenting, table fixups beyond the optional-close
//!   rules in this module, implied `html`/`head`/`body` insertion,
//!   frameset handling, template handling, or foreign-content rules.
//! - Optional-close handling covers only the element pairs listed in
//!   the tree-builder code.
//! - Self-closing syntax on non-void HTML elements is ignored; such
//!   elements stay open.
//! - Raw-text and RCDATA scanning uses a direct case-insensitive
//!   search for a matching end-tag prefix. Script escaped states are
//!   not implemented.
//! - Doctype, bogus markup, processing instructions, and CDATA-like
//!   `<!...>` or `<?...>` constructs are skipped to the first `>`.
//! - Named character references use a deliberately small table.
//!   References without a terminating semicolon are left literal.

use std::collections::BTreeMap;

use browser_core::{DomTree, NodeId, ResourceLimits, Url};

use crate::builder;
use crate::{Document, DomError, HtmlParser};

/// HTML parser producing arena-backed documents.
#[derive(Clone, Copy, Debug, Default)]
pub struct Html5Parser;

impl Html5Parser {
    /// Creates a parser.
    #[must_use]
    pub const fn new() -> Self {
        Self
    }

    /// Parses `html` with no document URL.
    ///
    /// # Errors
    ///
    /// Returns [`DomError`] when node or depth limits are exceeded.
    pub fn parse_str(&self, html: &str, limits: &ResourceLimits) -> Result<Document, DomError> {
        <Self as HtmlParser>::parse(self, html, None, limits)
    }
}

impl HtmlParser for Html5Parser {
    fn parse(
        &self,
        html: &str,
        url: Option<Url>,
        limits: &ResourceLimits,
    ) -> Result<Document, DomError> {
        parse_document(html, url, limits)
    }
}

/// Byte scanner over one input document.
struct Scanner<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> Scanner<'a> {
    fn new(input: &'a str) -> Self {
        Self {
            bytes: input.as_bytes(),
            pos: 0,
        }
    }

    fn is_eof(&self) -> bool {
        self.pos >= self.bytes.len()
    }

    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    fn peek_at(&self, offset: usize) -> Option<u8> {
        match self.pos.checked_add(offset) {
            Some(index) => self.bytes.get(index).copied(),
            None => None,
        }
    }

    fn starts_with(&self, needle: &[u8]) -> bool {
        match self.bytes.get(self.pos..) {
            Some(rest) => rest.starts_with(needle),
            None => false,
        }
    }

    fn slice(&self, start: usize, end: usize) -> &'a str {
        self.bytes
            .get(start..end)
            .and_then(|bytes| std::str::from_utf8(bytes).ok())
            .unwrap_or_default()
    }

    fn skip_whitespace(&mut self) {
        while matches!(self.peek(), Some(byte) if is_html_whitespace(byte)) {
            self.pos += 1;
        }
    }

    fn skip_until_gt(&mut self) {
        while let Some(byte) = self.peek() {
            self.pos += 1;
            if byte == b'>' {
                break;
            }
        }
    }

    fn find_byte(&self, from: usize, needle: u8) -> Option<usize> {
        let rest = self.bytes.get(from..)?;
        let offset = rest.iter().position(|byte| *byte == needle)?;
        from.checked_add(offset)
    }

    fn find_subslice(&self, from: usize, needle: &[u8]) -> Option<usize> {
        if needle.is_empty() {
            return Some(from);
        }
        let mut index = from;
        while index
            .checked_add(needle.len())
            .is_some_and(|end| end <= self.bytes.len())
        {
            match self.bytes.get(index..index + needle.len()) {
                Some(candidate) if candidate == needle => return Some(index),
                _ => {}
            }
            index += 1;
        }
        None
    }

    fn find_raw_close(&self, from: usize, tag: &str) -> Option<usize> {
        let mut index = from;
        while index < self.bytes.len() {
            let start = self.find_byte(index, b'<')?;
            let tag_start = start.checked_add(2)?;
            let tag_end = tag_start.checked_add(tag.len())?;
            let has_prefix = self.bytes.get(start + 1) == Some(&b'/')
                && match self.bytes.get(tag_start..tag_end) {
                    Some(candidate) => candidate.eq_ignore_ascii_case(tag.as_bytes()),
                    None => false,
                };
            let has_boundary = match self.bytes.get(tag_end) {
                None => true,
                Some(byte) => is_html_whitespace(*byte) || *byte == b'/' || *byte == b'>',
            };
            if has_prefix && has_boundary {
                return Some(start);
            }
            index = start + 1;
        }
        None
    }
}

fn is_html_whitespace(byte: u8) -> bool {
    matches!(byte, b' ' | b'\t' | b'\n' | 0x0C | b'\r')
}

fn is_void_element(tag: &str) -> bool {
    matches!(
        tag,
        "area"
            | "base"
            | "br"
            | "col"
            | "embed"
            | "hr"
            | "img"
            | "input"
            | "link"
            | "meta"
            | "param"
            | "source"
            | "track"
            | "wbr"
    )
}

fn is_raw_text_element(tag: &str) -> bool {
    matches!(
        tag,
        "script" | "style" | "xmp" | "iframe" | "noembed" | "noframes" | "noscript" | "plaintext"
    )
}

fn is_rcdata_element(tag: &str) -> bool {
    matches!(tag, "title" | "textarea")
}

fn is_p_closing_start_tag(tag: &str) -> bool {
    matches!(
        tag,
        "address"
            | "article"
            | "aside"
            | "blockquote"
            | "details"
            | "div"
            | "dl"
            | "fieldset"
            | "figcaption"
            | "figure"
            | "footer"
            | "form"
            | "h1"
            | "h2"
            | "h3"
            | "h4"
            | "h5"
            | "h6"
            | "header"
            | "hgroup"
            | "hr"
            | "main"
            | "menu"
            | "nav"
            | "ol"
            | "p"
            | "pre"
            | "section"
            | "table"
            | "ul"
    )
}

fn closes_open_element(open_tag: &str, new_tag: &str) -> bool {
    match open_tag {
        "p" => is_p_closing_start_tag(new_tag),
        "li" => new_tag == "li",
        "dt" | "dd" => matches!(new_tag, "dt" | "dd"),
        "td" | "th" => matches!(new_tag, "td" | "th" | "tr"),
        "tr" => new_tag == "tr",
        "option" => matches!(new_tag, "option" | "optgroup"),
        "optgroup" => new_tag == "optgroup",
        "head" => !matches!(
            new_tag,
            "title" | "meta" | "link" | "style" | "script" | "base"
        ),
        _ => false,
    }
}

fn apply_optional_close(stack: &mut Vec<(NodeId, String)>, new_tag: &str) {
    while stack.len() > 1 {
        let should_close = match stack.last() {
            Some((_, open_tag)) => closes_open_element(open_tag, new_tag),
            None => false,
        };
        if should_close {
            stack.pop();
        } else {
            break;
        }
    }
}

fn current_parent(stack: &[(NodeId, String)], root: NodeId) -> NodeId {
    match stack.last() {
        Some((id, _)) => *id,
        None => root,
    }
}

fn stylesheet_href(tag: &str, attributes: &BTreeMap<String, String>) -> Option<String> {
    if tag != "link" {
        return None;
    }
    let rel_matches = match attributes.get("rel") {
        Some(rel) => rel
            .split_whitespace()
            .any(|token| token.eq_ignore_ascii_case("stylesheet")),
        None => false,
    };
    if !rel_matches {
        return None;
    }
    match attributes.get("href") {
        Some(href) if !href.is_empty() => Some(href.clone()),
        _ => None,
    }
}

fn parse_document(
    html: &str,
    url: Option<Url>,
    limits: &ResourceLimits,
) -> Result<Document, DomError> {
    let mut doc = builder::new_document(url, limits);
    let root = doc.root_id();
    let mut scanner = Scanner::new(html);
    let mut stack: Vec<(NodeId, String)> = vec![(root, String::new())];

    while !scanner.is_eof() {
        let Some(byte) = scanner.peek() else {
            break;
        };

        if byte != b'<' {
            let start = scanner.pos;
            let end = match scanner.find_byte(start, b'<') {
                Some(index) => index,
                None => scanner.bytes.len(),
            };
            let raw_text = scanner.slice(start, end);
            scanner.pos = end;
            let text = decode_entities(raw_text);
            let parent = current_parent(&stack, root);
            builder::append_text(&mut doc, parent, &text)?;
            continue;
        }

        if scanner.starts_with(b"<!--") {
            scanner.pos += 4;
            let content_start = scanner.pos;
            let (content_end, after) = match scanner.find_subslice(content_start, b"-->") {
                Some(index) => (index, index + 3),
                None => (scanner.bytes.len(), scanner.bytes.len()),
            };
            let content = scanner.slice(content_start, content_end).to_owned();
            scanner.pos = after;
            let parent = current_parent(&stack, root);
            builder::append_comment(&mut doc, parent, &content)?;
            continue;
        }

        if scanner.starts_with(b"<!") || scanner.starts_with(b"<?") {
            scanner.skip_until_gt();
            continue;
        }

        if scanner.starts_with(b"</") {
            scanner.pos += 2;
            let tag = if matches!(scanner.peek(), Some(b) if b.is_ascii_alphabetic()) {
                let start = scanner.pos;
                while matches!(scanner.peek(), Some(b) if !is_html_whitespace(b) && b != b'/' && b != b'>')
                {
                    scanner.pos += 1;
                }
                scanner.slice(start, scanner.pos).to_ascii_lowercase()
            } else {
                String::new()
            };
            scanner.skip_until_gt();
            if !tag.is_empty() {
                let mut found = None;
                let mut index = stack.len();
                while index > 1 {
                    index -= 1;
                    let is_match = match stack.get(index) {
                        Some((_, open_tag)) => open_tag == &tag,
                        None => false,
                    };
                    if is_match {
                        found = Some(index);
                        break;
                    }
                }
                if let Some(index) = found {
                    stack.truncate(index);
                }
            }
            continue;
        }

        if matches!(scanner.peek_at(1), Some(b) if b.is_ascii_alphabetic()) {
            scanner.pos += 1;
            let name_start = scanner.pos;
            while matches!(scanner.peek(), Some(b) if !is_html_whitespace(b) && b != b'/' && b != b'>')
            {
                scanner.pos += 1;
            }
            let tag = scanner.slice(name_start, scanner.pos).to_ascii_lowercase();

            let mut attributes: BTreeMap<String, String> = BTreeMap::new();
            let mut complete = false;
            while !scanner.is_eof() {
                scanner.skip_whitespace();
                let Some(current) = scanner.peek() else {
                    break;
                };
                if current == b'>' {
                    scanner.pos += 1;
                    complete = true;
                    break;
                }
                if current == b'/' {
                    if scanner.peek_at(1) == Some(b'>') {
                        scanner.pos += 2;
                        complete = true;
                        break;
                    }
                    scanner.pos += 1;
                    continue;
                }

                let attr_start = scanner.pos;
                while matches!(scanner.peek(), Some(b) if !is_html_whitespace(b) && b != b'=' && b != b'/' && b != b'>')
                {
                    scanner.pos += 1;
                }
                if scanner.pos == attr_start {
                    scanner.pos += 1;
                    continue;
                }
                let attr_name = scanner.slice(attr_start, scanner.pos).to_ascii_lowercase();
                scanner.skip_whitespace();

                let mut value = String::new();
                if scanner.peek() == Some(b'=') {
                    scanner.pos += 1;
                    scanner.skip_whitespace();
                    match scanner.peek() {
                        Some(b'"') | Some(b'\'') => {
                            let quote = scanner.peek().unwrap_or(b'"');
                            scanner.pos += 1;
                            let value_start = scanner.pos;
                            while matches!(scanner.peek(), Some(b) if b != quote) {
                                scanner.pos += 1;
                            }
                            value = decode_entities(scanner.slice(value_start, scanner.pos));
                            if scanner.peek() == Some(quote) {
                                scanner.pos += 1;
                            }
                        }
                        Some(_) => {
                            let value_start = scanner.pos;
                            while matches!(scanner.peek(), Some(b) if !is_html_whitespace(b) && b != b'>')
                            {
                                scanner.pos += 1;
                            }
                            value = decode_entities(scanner.slice(value_start, scanner.pos));
                        }
                        None => {}
                    }
                }

                if !attr_name.is_empty() && !attributes.contains_key(&attr_name) {
                    attributes.insert(attr_name, value);
                }
            }

            if !complete {
                break;
            }

            apply_optional_close(&mut stack, &tag);
            let parent = current_parent(&stack, root);
            let inert = stack.iter().any(|(_, ancestor)| ancestor == "template");
            let link_href = stylesheet_href(&tag, &attributes);
            let element_id = builder::append_element(&mut doc, parent, &tag, attributes)?;
            if let Some(href) = link_href {
                if !inert {
                    doc.push_stylesheet_link(href);
                }
            }

            if is_raw_text_element(&tag) || is_rcdata_element(&tag) {
                let content_start = scanner.pos;
                let content_end = match scanner.find_raw_close(content_start, &tag) {
                    Some(index) => index,
                    None => scanner.bytes.len(),
                };
                let raw_content = scanner.slice(content_start, content_end).to_owned();
                if content_end < scanner.bytes.len() {
                    scanner.pos = content_end;
                    scanner.skip_until_gt();
                } else {
                    scanner.pos = content_end;
                }
                let content = if is_rcdata_element(&tag) {
                    decode_entities(&raw_content)
                } else {
                    raw_content
                };
                if tag == "style" && !inert {
                    doc.push_style_block(content.clone());
                }
                if !content.is_empty() {
                    builder::append_text(&mut doc, element_id, &content)?;
                }
                continue;
            }

            if is_void_element(&tag) {
                continue;
            }

            stack.push((element_id, tag));
            continue;
        }

        scanner.pos += 1;
        let parent = current_parent(&stack, root);
        builder::append_text(&mut doc, parent, "<")?;
    }

    Ok(doc)
}

/// Decodes supported named and numeric character references.
///
/// Unknown references and references without a terminating
/// semicolon are left literal. Invalid numeric references,
/// surrogate code points, and values above U+10FFFF decode to
/// U+FFFD.
pub(crate) fn decode_entities(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut index = 0usize;

    while index < bytes.len() {
        let is_ampersand = bytes.get(index).copied() == Some(b'&');
        if !is_ampersand {
            match input.get(index..) {
                Some(rest) => match rest.chars().next() {
                    Some(ch) => {
                        out.push(ch);
                        index += ch.len_utf8();
                    }
                    None => break,
                },
                None => break,
            }
            continue;
        }

        let mut end = index + 1;
        while end < bytes.len() {
            match bytes.get(end).copied() {
                Some(byte) if byte.is_ascii_alphanumeric() || byte == b'#' => {
                    end += 1;
                }
                _ => break,
            }
        }

        if end > index + 1 && bytes.get(end).copied() == Some(b';') {
            let body: &str = input.get(index + 1..end).unwrap_or_default();
            match resolve_entity(body) {
                Some(ch) => {
                    out.push(ch);
                    index = end + 1;
                    continue;
                }
                None => {
                    out.push('&');
                    index += 1;
                    continue;
                }
            }
        }

        out.push('&');
        index += 1;
    }

    out
}

fn resolve_entity(body: &str) -> Option<char> {
    match body.strip_prefix('#') {
        Some(rest) => {
            let (digits, radix) = match rest.strip_prefix('x').or_else(|| rest.strip_prefix('X')) {
                Some(hex) => (hex, 16),
                None => (rest, 10),
            };
            if digits.is_empty() {
                return Some('\u{FFFD}');
            }
            match u32::from_str_radix(digits, radix) {
                Ok(value)
                    if value != 0 && value <= 0x10FFFF && !(0xD800..=0xDFFF).contains(&value) =>
                {
                    match char::from_u32(value) {
                        Some(ch) => Some(ch),
                        None => Some('\u{FFFD}'),
                    }
                }
                _ => Some('\u{FFFD}'),
            }
        }
        None => named_entity(body),
    }
}

fn named_entity(name: &str) -> Option<char> {
    let ch = match name {
        "amp" => '&',
        "lt" => '<',
        "gt" => '>',
        "quot" => '"',
        "apos" => '\'',
        "nbsp" => '\u{00A0}',
        "copy" => '\u{00A9}',
        "reg" => '\u{00AE}',
        "trade" => '\u{2122}',
        "hellip" => '\u{2026}',
        "mdash" => '\u{2014}',
        "ndash" => '\u{2013}',
        "lsquo" => '\u{2018}',
        "rsquo" => '\u{2019}',
        "ldquo" => '\u{201C}',
        "rdquo" => '\u{201D}',
        "laquo" => '\u{00AB}',
        "raquo" => '\u{00BB}',
        "times" => '\u{00D7}',
        "divide" => '\u{00F7}',
        "deg" => '\u{00B0}',
        "middot" => '\u{00B7}',
        "bull" => '\u{2022}',
        "Agrave" => '\u{00C0}',
        "Aacute" => '\u{00C1}',
        "Acirc" => '\u{00C2}',
        "Atilde" => '\u{00C3}',
        "Auml" => '\u{00C4}',
        "Aring" => '\u{00C5}',
        "AElig" => '\u{00C6}',
        "Ccedil" => '\u{00C7}',
        "Egrave" => '\u{00C8}',
        "Eacute" => '\u{00C9}',
        "Ecirc" => '\u{00CA}',
        "Euml" => '\u{00CB}',
        "Igrave" => '\u{00CC}',
        "Iacute" => '\u{00CD}',
        "Icirc" => '\u{00CE}',
        "Iuml" => '\u{00CF}',
        "Ntilde" => '\u{00D1}',
        "Ograve" => '\u{00D2}',
        "Oacute" => '\u{00D3}',
        "Ocirc" => '\u{00D4}',
        "Otilde" => '\u{00D5}',
        "Ouml" => '\u{00D6}',
        "Oslash" => '\u{00D8}',
        "Ugrave" => '\u{00D9}',
        "Uacute" => '\u{00DA}',
        "Ucirc" => '\u{00DB}',
        "Uuml" => '\u{00DC}',
        "Yacute" => '\u{00DD}',
        "agrave" => '\u{00E0}',
        "aacute" => '\u{00E1}',
        "acirc" => '\u{00E2}',
        "atilde" => '\u{00E3}',
        "auml" => '\u{00E4}',
        "aring" => '\u{00E5}',
        "aelig" => '\u{00E6}',
        "ccedil" => '\u{00E7}',
        "egrave" => '\u{00E8}',
        "eacute" => '\u{00E9}',
        "ecirc" => '\u{00EA}',
        "euml" => '\u{00EB}',
        "igrave" => '\u{00EC}',
        "iacute" => '\u{00ED}',
        "icirc" => '\u{00EE}',
        "iuml" => '\u{00EF}',
        "ntilde" => '\u{00F1}',
        "ograve" => '\u{00F2}',
        "oacute" => '\u{00F3}',
        "ocirc" => '\u{00F4}',
        "otilde" => '\u{00F5}',
        "ouml" => '\u{00F6}',
        "oslash" => '\u{00F8}',
        "ugrave" => '\u{00F9}',
        "uacute" => '\u{00FA}',
        "ucirc" => '\u{00FB}',
        "uuml" => '\u{00FC}',
        "yacute" => '\u{00FD}',
        "yuml" => '\u{00FF}',
        "szlig" => '\u{00DF}',
        "cent" => '\u{00A2}',
        "pound" => '\u{00A3}',
        "sect" => '\u{00A7}',
        "para" => '\u{00B6}',
        "euro" => '\u{20AC}',
        "yen" => '\u{00A5}',
        "iexcl" => '\u{00A1}',
        "iquest" => '\u{00BF}',
        "plusmn" => '\u{00B1}',
        "micro" => '\u{00B5}',
        "sup2" => '\u{00B2}',
        "sup3" => '\u{00B3}',
        "frac14" => '\u{00BC}',
        "frac12" => '\u{00BD}',
        "frac34" => '\u{00BE}',
        _ => return None,
    };
    Some(ch)
}

#[cfg(test)]
mod tests {
    use browser_core::{DomTree, NodeId, ResourceLimits};

    use super::*;
    use crate::{NodeKind, NodePayload};

    const BASIC_HTML: &str = include_str!("../../../fixtures/basic.html");
    const STYLES_HTML: &str = include_str!("../../../fixtures/styles.html");
    const MALFORMED_HTML: &str = include_str!("../../../fixtures/malformed_nesting.html");
    const UNCLOSED_HTML: &str = include_str!("../../../fixtures/unclosed_tags.html");

    fn parse_default(html: &str) -> Option<Document> {
        let limits = ResourceLimits::default();
        Html5Parser::new().parse_str(html, &limits).ok()
    }

    fn find_first_element(doc: &Document, wanted_tag: &str) -> Option<NodeId> {
        let mut stack = vec![doc.root_id()];
        let mut visited = 0usize;
        while let Some(id) = stack.pop() {
            visited += 1;
            if visited > doc.node_count() {
                break;
            }
            let is_match = match doc.node(id) {
                Some(node) => match &node.payload {
                    NodePayload::Element(data) => data.tag.eq_ignore_ascii_case(wanted_tag),
                    _ => false,
                },
                None => false,
            };
            if is_match {
                return Some(id);
            }
            let mut children = doc.child_ids(id);
            children.reverse();
            stack.extend(children);
        }
        None
    }

    fn element_tag(doc: &Document, id: NodeId) -> Option<String> {
        match doc.node(id) {
            Some(node) => match &node.payload {
                NodePayload::Element(data) => Some(data.tag.clone()),
                _ => None,
            },
            None => None,
        }
    }

    #[test]
    fn basic_fixture_contains_heading() {
        let parsed = parse_default(BASIC_HTML);
        assert!(parsed.is_some());
        let Some(doc) = parsed else {
            return;
        };
        let heading = find_first_element(&doc, "h1");
        assert!(heading.is_some());
        let Some(heading_id) = heading else {
            return;
        };
        let heading_text = doc.text_content(heading_id);
        assert!(matches!(&heading_text, Some(text) if text.contains("Basic Heading")));
        let root_text = doc.text_content(doc.root_id());
        assert!(matches!(&root_text, Some(text) if text.contains("Basic Heading")));
    }

    #[test]
    fn styles_fixture_records_link_and_block() {
        let parsed = parse_default(STYLES_HTML);
        assert!(parsed.is_some());
        let Some(doc) = parsed else {
            return;
        };
        assert_eq!(doc.stylesheet_links(), ["style.css".to_owned()].as_slice());
        assert_eq!(doc.style_blocks().len(), 1);
        let first_block = doc.style_blocks().first();
        assert!(matches!(first_block, Some(block) if block.contains(".intro")));
    }

    #[test]
    fn malformed_nesting_fixture_recovers_text() {
        let parsed = parse_default(MALFORMED_HTML);
        assert!(parsed.is_some());
        let Some(doc) = parsed else {
            return;
        };
        let root_text = doc.text_content(doc.root_id());
        assert!(matches!(&root_text, Some(text) if text.contains("bold")));
        assert!(matches!(&root_text, Some(text) if text.contains("both")));
        assert!(matches!(&root_text, Some(text) if text.contains("italic")));
    }

    #[test]
    fn unclosed_tags_fixture_recovers_text() {
        let parsed = parse_default(UNCLOSED_HTML);
        assert!(parsed.is_some());
        let Some(doc) = parsed else {
            return;
        };
        let root_text = doc.text_content(doc.root_id());
        assert!(matches!(&root_text, Some(text) if text.contains("Item one")));
    }

    #[test]
    fn depth_limit_returns_error() {
        let limits = ResourceLimits {
            max_dom_depth: 2,
            ..ResourceLimits::default()
        };
        let result =
            Html5Parser::new().parse_str("<div><div><div><div>x</div></div></div></div>", &limits);
        assert!(matches!(
            &result,
            Err(DomError::DepthLimitExceeded { max: 2 })
        ));
    }

    #[test]
    fn node_limit_returns_error() {
        let limits = ResourceLimits {
            max_dom_nodes: 3,
            ..ResourceLimits::default()
        };
        let result = Html5Parser::new().parse_str("<p>a</p><p>b</p><p>c</p>", &limits);
        assert!(matches!(
            &result,
            Err(DomError::NodeLimitExceeded { max: 3 })
        ));
    }

    #[test]
    fn unknown_node_queries_are_empty() {
        let parsed = parse_default("<p>x</p>");
        assert!(parsed.is_some());
        let Some(doc) = parsed else {
            return;
        };
        let unknown = NodeId::new(999999);
        assert_eq!(doc.node_kind(unknown), Option::<NodeKind>::None);
        assert_eq!(doc.parent_id(unknown), None);
        assert_eq!(doc.text_content(unknown), None);
        assert!(doc.child_ids(unknown).is_empty());
    }

    #[test]
    fn void_elements_and_attributes_are_preserved() {
        let parsed =
            parse_default("<DIV ID=\"Main\" CLASS=\"Box  Big\">a<br>b<img src=\"x.png\">c</DIV>");
        assert!(parsed.is_some());
        let Some(doc) = parsed else {
            return;
        };
        let div_id = find_first_element(&doc, "div");
        assert!(div_id.is_some());
        let Some(div_id) = div_id else {
            return;
        };
        assert_eq!(element_tag(&doc, div_id), Some("div".to_owned()));
        let div_node = doc.node(div_id);
        assert!(div_node.is_some());
        let Some(div_node) = div_node else {
            return;
        };
        let attribute_ok = match &div_node.payload {
            NodePayload::Element(data) => {
                data.get_attribute("id") == Some("Main")
                    && data.get_attribute("class") == Some("Box  Big")
            }
            _ => false,
        };
        assert!(attribute_ok);
        assert_eq!(doc.text_content(div_id), Some("abc".to_owned()));

        let br_id = find_first_element(&doc, "br");
        assert!(br_id.is_some());
        let Some(br_id) = br_id else {
            return;
        };
        assert!(doc.child_ids(br_id).is_empty());

        let img_id = find_first_element(&doc, "img");
        assert!(img_id.is_some());
        let Some(img_id) = img_id else {
            return;
        };
        assert!(doc.child_ids(img_id).is_empty());
    }

    #[test]
    fn comments_and_entities_are_decoded() {
        let parsed = parse_default("<!-- hi --><p>&amp;&lt;&#65;&#x42;</p>");
        assert!(parsed.is_some());
        let Some(doc) = parsed else {
            return;
        };
        let root = doc.root_id();
        let has_comment = doc
            .child_ids(root)
            .iter()
            .any(|child_id| match doc.node(*child_id) {
                Some(node) => matches!(node.payload, NodePayload::Comment(_)),
                None => false,
            });
        assert!(has_comment);

        let paragraph_id = find_first_element(&doc, "p");
        assert!(paragraph_id.is_some());
        let Some(paragraph_id) = paragraph_id else {
            return;
        };
        assert_eq!(doc.text_content(paragraph_id), Some("&<AB".to_owned()));
    }

    #[test]
    fn paragraph_start_tag_closes_open_paragraph() {
        let parsed = parse_default("<p>one<p>two");
        assert!(parsed.is_some());
        let Some(doc) = parsed else {
            return;
        };
        let paragraphs: Vec<NodeId> = doc
            .child_ids(doc.root_id())
            .into_iter()
            .filter(|id| element_tag(&doc, *id) == Some("p".to_owned()))
            .collect();
        assert_eq!(paragraphs.len(), 2);
        let first = paragraphs.first().copied();
        let second = paragraphs.get(1).copied();
        assert!(first.is_some());
        assert!(second.is_some());
        let Some(first_id) = first else {
            return;
        };
        let Some(second_id) = second else {
            return;
        };
        assert_eq!(doc.text_content(first_id), Some("one".to_owned()));
        assert_eq!(doc.text_content(second_id), Some("two".to_owned()));
    }

    #[test]
    fn basic_fixture_title_is_available_through_builder() {
        let parsed = parse_default(BASIC_HTML);
        assert!(parsed.is_some());
        let Some(doc) = parsed else {
            return;
        };
        assert_eq!(
            builder::document_title(&doc),
            Some("Basic Fixture".to_owned())
        );
    }
}

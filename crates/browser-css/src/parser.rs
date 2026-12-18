//! Tolerant recursive-descent CSS stylesheet parser.

use browser_core::ResourceLimits;

use crate::{CssError, CssParser, Declaration, MediaCondition, StyleRule, Stylesheet};

/// Standard tolerant CSS parser enforcing [`ResourceLimits`].
#[derive(Clone, Copy, Debug, Default)]
pub struct StandardCssParser;

impl StandardCssParser {
    /// Creates a parser.
    #[must_use]
    pub const fn new() -> Self {
        Self
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum ChunkTerm {
    Semicolon,
    Brace,
    CloseBrace,
    Eof,
}

struct Parser<'a> {
    chars: Vec<char>,
    pos: usize,
    limits: &'a ResourceLimits,
    rules: Vec<StyleRule>,
    order: u32,
    cloned_decl_bytes: usize,
}

/// Removes `/* ... */` comments outside quoted strings. An unterminated
/// comment consumes the rest of the input.
fn strip_comments(css: &str) -> String {
    let chars: Vec<char> = css.chars().collect();
    let mut out = String::new();
    let mut quote: Option<char> = None;
    let mut escaped = false;
    let mut index: usize = 0;
    while let Some(&ch) = chars.get(index) {
        if let Some(q) = quote {
            out.push(ch);
            index += 1;
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == q {
                quote = None;
            }
            continue;
        }
        match ch {
            '"' | '\'' => {
                quote = Some(ch);
                out.push(ch);
                index += 1;
            }
            '/' if matches!(chars.get(index + 1), Some('*')) => {
                out.push(' ');
                index += 2;
                while let Some(&inner) = chars.get(index) {
                    if inner == '*' && matches!(chars.get(index + 1), Some('/')) {
                        index += 2;
                        break;
                    }
                    index += 1;
                }
            }
            _ => {
                out.push(ch);
                index += 1;
            }
        }
    }
    out
}

fn parse_declaration_chunk(chunk: &str) -> Option<Declaration> {
    let colon = chunk.find(':')?;
    let property_raw = &chunk[..colon];
    let value_raw = &chunk[colon + 1..];
    let property = property_raw.trim();
    let value = value_raw.trim();
    if property.is_empty() || value.is_empty() {
        return None;
    }
    let mut chars = property.chars();
    let first = chars.next()?;
    if !(first.is_ascii_alphabetic() || first == '-') {
        return None;
    }
    if !property
        .chars()
        .all(|c| c.is_alphanumeric() || c == '-' || c == '_')
    {
        return None;
    }
    // Custom property names are case-sensitive per spec; regular
    // property names are ASCII case-insensitive.
    let property = if property.starts_with("--") {
        property.to_owned()
    } else {
        property.to_lowercase()
    };
    Some(Declaration {
        property,
        value: value.to_owned(),
    })
}

fn parse_declaration_block(block: &str) -> Vec<Declaration> {
    let stripped = strip_comments(block);
    let chars: Vec<char> = stripped.chars().collect();
    let mut declarations: Vec<Declaration> = Vec::new();
    let mut current = String::new();
    let mut paren_depth: usize = 0;
    let mut bracket_depth: usize = 0;
    let mut quote: Option<char> = None;
    let mut escaped = false;
    let flush = |chunk: &str, out: &mut Vec<Declaration>| {
        if let Some(declaration) = parse_declaration_chunk(chunk) {
            out.push(declaration);
        }
    };
    for ch in chars {
        if let Some(q) = quote {
            current.push(ch);
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == q {
                quote = None;
            }
            continue;
        }
        match ch {
            '"' | '\'' => {
                quote = Some(ch);
                current.push(ch);
            }
            '(' => {
                paren_depth = paren_depth.saturating_add(1);
                current.push(ch);
            }
            ')' => {
                paren_depth = paren_depth.saturating_sub(1);
                current.push(ch);
            }
            '[' => {
                bracket_depth = bracket_depth.saturating_add(1);
                current.push(ch);
            }
            ']' => {
                bracket_depth = bracket_depth.saturating_sub(1);
                current.push(ch);
            }
            ';' if paren_depth == 0 && bracket_depth == 0 => {
                flush(&current, &mut declarations);
                current = String::new();
            }
            _ => current.push(ch),
        }
    }
    flush(&current, &mut declarations);
    declarations
}

impl<'a> Parser<'a> {
    fn new(css: &str, limits: &'a ResourceLimits) -> Self {
        Self {
            chars: css.chars().collect(),
            pos: 0,
            limits,
            rules: Vec::new(),
            order: 0,
            cloned_decl_bytes: 0,
        }
    }

    fn peek(&self) -> Option<char> {
        self.chars.get(self.pos).copied()
    }

    fn skip_ws(&mut self) {
        while let Some(ch) = self.peek() {
            if ch.is_whitespace() {
                self.pos += 1;
            } else {
                break;
            }
        }
    }

    /// Reads until a top-level terminator character. The terminator is
    /// not consumed. Parentheses, brackets, and quoted strings shield
    /// terminators.
    fn read_chunk(&mut self, stops: &[char]) -> (String, ChunkTerm) {
        let mut out = String::new();
        let mut paren_depth: usize = 0;
        let mut bracket_depth: usize = 0;
        let mut quote: Option<char> = None;
        let mut escaped = false;
        while let Some(ch) = self.peek() {
            if let Some(q) = quote {
                out.push(ch);
                self.pos += 1;
                if escaped {
                    escaped = false;
                } else if ch == '\\' {
                    escaped = true;
                } else if ch == q {
                    quote = None;
                }
                continue;
            }
            if paren_depth == 0 && bracket_depth == 0 && stops.contains(&ch) {
                let term = match ch {
                    ';' => ChunkTerm::Semicolon,
                    '{' => ChunkTerm::Brace,
                    '}' => ChunkTerm::CloseBrace,
                    _ => ChunkTerm::Eof,
                };
                return (out, term);
            }
            match ch {
                '"' | '\'' => quote = Some(ch),
                '(' => paren_depth = paren_depth.saturating_add(1),
                ')' => paren_depth = paren_depth.saturating_sub(1),
                '[' => bracket_depth = bracket_depth.saturating_add(1),
                ']' => bracket_depth = bracket_depth.saturating_sub(1),
                _ => {}
            }
            out.push(ch);
            self.pos += 1;
        }
        (out, ChunkTerm::Eof)
    }

    /// Skips a balanced `{ ... }` block; the opening brace is already
    /// consumed. String-aware.
    fn skip_balanced_block(&mut self) {
        let mut depth: usize = 1;
        let mut quote: Option<char> = None;
        let mut escaped = false;
        while let Some(ch) = self.peek() {
            self.pos += 1;
            if let Some(q) = quote {
                if escaped {
                    escaped = false;
                } else if ch == '\\' {
                    escaped = true;
                } else if ch == q {
                    quote = None;
                }
                continue;
            }
            match ch {
                '"' | '\'' => quote = Some(ch),
                '{' => depth = depth.saturating_add(1),
                '}' => {
                    depth = depth.saturating_sub(1);
                    if depth == 0 {
                        return;
                    }
                }
                _ => {}
            }
        }
    }

    fn push_rules(
        &mut self,
        selector_text: &str,
        declarations: &[Declaration],
        media: &MediaCondition,
    ) -> Result<(), CssError> {
        let selectors = match crate::selector::parse_selector_list(selector_text) {
            Ok(selectors) => selectors,
            Err(_) => return Ok(()),
        };
        // Bound total cloned declaration bytes: every selector in a list
        // clones the whole declaration block, which the byte/rule limits
        // alone do not bound (amplification attack).
        let decl_bytes: usize = declarations.iter().fold(0usize, |total, decl| {
            total
                .saturating_add(decl.property.len())
                .saturating_add(decl.value.len())
                .saturating_add(2)
        });
        let decl_budget = self.limits.max_css_bytes.saturating_mul(16);
        for selector in selectors {
            let new_total = self.cloned_decl_bytes.saturating_add(decl_bytes);
            if new_total > decl_budget {
                return Err(CssError::LimitExceeded {
                    limit: "max_css_declaration_bytes",
                    max: decl_budget,
                });
            }
            self.cloned_decl_bytes = new_total;
            if self.rules.len() >= self.limits.max_css_rules {
                return Err(CssError::LimitExceeded {
                    limit: "max_css_rules",
                    max: self.limits.max_css_rules,
                });
            }
            let specificity = crate::selector::specificity(&selector);
            self.rules.push(StyleRule {
                selector,
                specificity,
                declarations: declarations.to_vec(),
                media: media.clone(),
                order: self.order,
            });
            self.order = self.order.saturating_add(1);
        }
        Ok(())
    }

    fn check_depth(&self, depth: usize) -> Result<(), CssError> {
        if depth > self.limits.max_css_nesting_depth {
            Err(CssError::LimitExceeded {
                limit: "max_css_nesting_depth",
                max: self.limits.max_css_nesting_depth,
            })
        } else {
            Ok(())
        }
    }

    fn combine_media(parent: &MediaCondition, child: &MediaCondition) -> MediaCondition {
        match parent {
            MediaCondition::All => child.clone(),
            _ => MediaCondition::And(vec![parent.clone(), child.clone()]),
        }
    }

    /// Combines a parent selector list with a nested child selector list
    /// (Cartesian product). `&` in a child selector is substituted with
    /// each parent selector. Expanded length is checked against
    /// `max_css_bytes` BEFORE any replacement allocation, so `&`
    /// amplification cannot exhaust memory.
    fn combine_selectors(&self, parent: &str, child: &str) -> Result<String, CssError> {
        let parents = crate::selector::parse_selector_list(parent)
            .unwrap_or_else(|_| vec![parent.trim().to_owned()]);
        let children = crate::selector::parse_selector_list(child)
            .unwrap_or_else(|_| vec![child.trim().to_owned()]);
        let bound = self.limits.max_css_bytes;
        let mut combined_parts: Vec<String> = Vec::new();
        let mut total: usize = 0;
        for parent_selector in &parents {
            for child_selector in &children {
                let expanded = if child_selector.contains('&') {
                    let amps = child_selector.matches('&').count();
                    let repeated = amps.checked_mul(parent_selector.len());
                    let expanded_len = repeated.and_then(|rep| {
                        child_selector
                            .len()
                            .checked_sub(amps)
                            .and_then(|base| base.checked_add(rep))
                    });
                    match expanded_len {
                        Some(len) if len <= bound => {
                            child_selector.replace('&', parent_selector.as_str())
                        }
                        _ => {
                            return Err(CssError::LimitExceeded {
                                limit: "max_css_bytes",
                                max: bound,
                            });
                        }
                    }
                } else if child_selector.is_empty() {
                    parent_selector.clone()
                } else {
                    format!("{parent_selector} {child_selector}")
                };
                total = match total.checked_add(expanded.len()) {
                    Some(value) if value <= bound => value,
                    _ => {
                        return Err(CssError::LimitExceeded {
                            limit: "max_css_bytes",
                            max: bound,
                        });
                    }
                };
                combined_parts.push(expanded);
            }
        }
        Ok(combined_parts.join(", "))
    }

    /// Handles an at-rule inside a declaration body (e.g. nested
    /// `@media`). `prelude` is the text before `{`, including `@`.
    /// Returns Ok(true) when a block was consumed as nested body.
    fn handle_body_at_rule(
        &mut self,
        prelude: &str,
        parent_selector: &str,
        media: &MediaCondition,
        depth: usize,
    ) -> Result<bool, CssError> {
        let trimmed = prelude.trim();
        let Some(rest) = trimmed.strip_prefix('@') else {
            return Ok(false);
        };
        let name_end = rest
            .find(|c: char| !(c.is_alphanumeric() || c == '-' || c == '_'))
            .unwrap_or(rest.len());
        let name = rest[..name_end].to_ascii_lowercase();
        let argument = rest[name_end..].trim();
        if name == "media" {
            let child = crate::media::parse_media_condition(argument)?;
            let combined = Self::combine_media(media, &child);
            let next_depth = depth.saturating_add(1);
            self.check_depth(next_depth)?;
            self.parse_body(parent_selector.to_owned(), &combined, next_depth)?;
            Ok(true)
        } else {
            self.skip_balanced_block();
            Ok(true)
        }
    }

    fn parse_body(
        &mut self,
        selector_text: String,
        media: &MediaCondition,
        depth: usize,
    ) -> Result<(), CssError> {
        let mut declarations: Vec<Declaration> = Vec::new();
        loop {
            self.skip_ws();
            match self.peek() {
                None => break,
                Some('}') => {
                    self.pos += 1;
                    break;
                }
                Some(';') => {
                    self.pos += 1;
                    continue;
                }
                _ => {}
            }
            let (chunk, term) = self.read_chunk(&[';', '{', '}']);
            match term {
                ChunkTerm::Semicolon => {
                    self.pos += 1;
                    if let Some(declaration) = parse_declaration_chunk(&chunk) {
                        declarations.push(declaration);
                    }
                }
                ChunkTerm::Brace => {
                    self.pos += 1;
                    let child_selector = chunk.trim().to_owned();
                    // Flush accumulated parent declarations BEFORE the
                    // nested construct so source order is preserved:
                    // declarations after the construct form a second
                    // parent rule with later order.
                    if !declarations.is_empty() {
                        self.push_rules(&selector_text, &declarations, media)?;
                        declarations.clear();
                    }
                    if child_selector.starts_with('@') {
                        let _ = self.handle_body_at_rule(
                            &child_selector,
                            &selector_text,
                            media,
                            depth,
                        )?;
                    } else {
                        let combined = self.combine_selectors(&selector_text, &child_selector)?;
                        let next_depth = depth.saturating_add(1);
                        self.check_depth(next_depth)?;
                        self.parse_body(combined, media, next_depth)?;
                    }
                }
                ChunkTerm::CloseBrace => {
                    if let Some(declaration) = parse_declaration_chunk(&chunk) {
                        declarations.push(declaration);
                    }
                    self.pos += 1;
                    break;
                }
                ChunkTerm::Eof => {
                    if let Some(declaration) = parse_declaration_chunk(&chunk) {
                        declarations.push(declaration);
                    }
                    break;
                }
            }
        }
        // Rules with no declarations are not emitted: they would only
        // consume rule-limit slots and source-order positions.
        if !declarations.is_empty() {
            self.push_rules(&selector_text, &declarations, media)?;
        }
        Ok(())
    }

    fn handle_at_rule(&mut self, media: &MediaCondition, depth: usize) -> Result<(), CssError> {
        // Current char is '@'.
        self.pos += 1;
        let mut name = String::new();
        while let Some(ch) = self.peek() {
            if ch.is_alphanumeric() || ch == '-' || ch == '_' {
                name.push(ch);
                self.pos += 1;
            } else {
                break;
            }
        }
        let lowered = name.to_ascii_lowercase();
        match lowered.as_str() {
            "media" => {
                let (prelude, term) = self.read_chunk(&['{', ';', '}']);
                match term {
                    ChunkTerm::Brace => {
                        self.pos += 1;
                        let child = crate::media::parse_media_condition(&prelude)?;
                        let combined = Self::combine_media(media, &child);
                        let next_depth = depth.saturating_add(1);
                        self.check_depth(next_depth)?;
                        self.parse_stylesheet_content(&combined, next_depth, false)
                    }
                    ChunkTerm::Semicolon => {
                        self.pos += 1;
                        Ok(())
                    }
                    ChunkTerm::CloseBrace | ChunkTerm::Eof => Ok(()),
                }
            }
            "import" | "charset" | "namespace" => {
                let (_prelude, term) = self.read_chunk(&[';', '{', '}']);
                match term {
                    ChunkTerm::Semicolon => {
                        self.pos += 1;
                        Ok(())
                    }
                    ChunkTerm::Brace => {
                        self.pos += 1;
                        self.skip_balanced_block();
                        Ok(())
                    }
                    ChunkTerm::CloseBrace | ChunkTerm::Eof => Ok(()),
                }
            }
            _ => {
                let (_prelude, term) = self.read_chunk(&['{', ';', '}']);
                match term {
                    ChunkTerm::Brace => {
                        self.pos += 1;
                        self.skip_balanced_block();
                        Ok(())
                    }
                    ChunkTerm::Semicolon => {
                        self.pos += 1;
                        Ok(())
                    }
                    ChunkTerm::CloseBrace | ChunkTerm::Eof => Ok(()),
                }
            }
        }
    }

    fn parse_stylesheet_content(
        &mut self,
        media: &MediaCondition,
        depth: usize,
        top_level: bool,
    ) -> Result<(), CssError> {
        loop {
            self.skip_ws();
            match self.peek() {
                None => return Ok(()),
                Some(';') => {
                    self.pos += 1;
                    continue;
                }
                Some('}') => {
                    self.pos += 1;
                    if top_level {
                        continue;
                    }
                    return Ok(());
                }
                Some('@') => {
                    self.handle_at_rule(media, depth)?;
                    continue;
                }
                _ => {}
            }
            let (selector_text, term) = self.read_chunk(&['{', '}']);
            match term {
                ChunkTerm::Brace => {
                    self.pos += 1;
                    self.parse_body(selector_text, media, depth)?;
                }
                ChunkTerm::CloseBrace => {
                    self.pos += 1;
                    if top_level {
                        continue;
                    }
                    return Ok(());
                }
                ChunkTerm::Eof | ChunkTerm::Semicolon => return Ok(()),
            }
        }
    }
}

impl CssParser for StandardCssParser {
    fn parse(&self, css: &str, limits: &ResourceLimits) -> Result<Stylesheet, CssError> {
        if css.len() > limits.max_css_bytes {
            return Err(CssError::LimitExceeded {
                limit: "max_css_bytes",
                max: limits.max_css_bytes,
            });
        }
        let stripped = strip_comments(css);
        let mut parser = Parser::new(&stripped, limits);
        parser.parse_stylesheet_content(&MediaCondition::All, 0, true)?;
        Ok(Stylesheet::new(parser.rules, None))
    }

    fn parse_declarations(&self, block: &str) -> Result<Vec<Declaration>, CssError> {
        Ok(parse_declaration_block(block))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{MediaContext, Specificity};

    fn limits() -> ResourceLimits {
        ResourceLimits::default()
    }

    fn parse_ok(css: &str, limits: &ResourceLimits) -> Stylesheet {
        let result = StandardCssParser::new().parse(css, limits);
        assert!(result.is_ok());
        result.unwrap_or_default()
    }

    #[test]
    fn basic_ruleset_fields() {
        let sheet = parse_ok("p { color: red; font-weight: bold }", &limits());
        assert_eq!(sheet.rule_count(), 1);
        let rule = sheet.rules().first();
        assert_eq!(rule.map(|r| r.selector.as_str()), Some("p"));
        assert_eq!(rule.map(|r| r.specificity), Some(Specificity::new(0, 0, 1)));
        assert_eq!(rule.map(|r| r.order), Some(0));
        assert_eq!(rule.map(|r| r.media.clone()), Some(MediaCondition::All));
        let declarations = rule.map(|r| r.declarations.clone());
        assert_eq!(
            declarations,
            Some(vec![
                Declaration {
                    property: "color".to_owned(),
                    value: "red".to_owned(),
                },
                Declaration {
                    property: "font-weight".to_owned(),
                    value: "bold".to_owned(),
                },
            ])
        );
    }

    #[test]
    fn selector_list_creates_rules() {
        let sheet = parse_ok("h1, .x #y { color: blue }", &limits());
        assert_eq!(sheet.rule_count(), 2);
        let selectors: Vec<&str> = sheet
            .rules()
            .iter()
            .map(|rule| rule.selector.as_str())
            .collect();
        assert_eq!(selectors, vec!["h1", ".x #y"]);
        assert_eq!(sheet.rules().get(1).map(|r| r.order), Some(1));
        assert_eq!(
            sheet.rules().get(1).map(|r| r.specificity),
            Some(Specificity::new(1, 1, 0))
        );
    }

    #[test]
    fn media_rules_carry_condition() {
        let sheet = parse_ok("@media (min-width: 700px) { p { color: red } }", &limits());
        assert_eq!(sheet.rule_count(), 1);
        let rule = sheet.rules().first().map(|r| r.media.clone());
        assert_eq!(rule, Some(MediaCondition::MinWidth(700.0)));
        let media = rule.unwrap_or(MediaCondition::All);
        assert!(media.matches(&MediaContext::new(800.0, 600.0)));
        assert!(!media.matches(&MediaContext::new(400.0, 600.0)));
    }

    #[test]
    fn selector_list_rule_keeps_transparent_color() {
        let sheet = parse_ok(
            ".svBvU,.Lijvh{color:transparent;white-space:pre;position:absolute;pointer-events:none;scrollbar-width:none}",
            &limits(),
        );
        assert_eq!(sheet.rule_count(), 2);
        for rule in sheet.rules() {
            assert!(
                rule.declarations
                    .iter()
                    .any(|decl| decl.property == "color" && decl.value == "transparent"),
                "rule {} lost its transparent color",
                rule.selector
            );
        }
    }

    #[test]
    fn media_prefers_dark_condition() {
        let sheet = parse_ok(
            "@media (prefers-color-scheme: dark) { body { color: white } }",
            &limits(),
        );
        let media = sheet
            .rules()
            .first()
            .map(|r| r.media.clone())
            .unwrap_or(MediaCondition::All);
        let dark_ctx = MediaContext {
            prefers_dark: true,
            ..MediaContext::new(800.0, 600.0)
        };
        assert!(media.matches(&dark_ctx));
        assert!(!media.matches(&MediaContext::new(800.0, 600.0)));
    }

    #[test]
    fn byte_limit_error() {
        let tight = ResourceLimits {
            max_css_bytes: 4,
            ..ResourceLimits::default()
        };
        let result = StandardCssParser::new().parse("p { color: red }", &tight);
        assert!(matches!(
            result,
            Err(CssError::LimitExceeded {
                limit: "max_css_bytes",
                max: 4
            })
        ));
    }

    #[test]
    fn rule_limit_error() {
        let tight = ResourceLimits {
            max_css_rules: 1,
            ..ResourceLimits::default()
        };
        let result = StandardCssParser::new().parse("p { color: red } a { color: blue }", &tight);
        assert!(matches!(
            result,
            Err(CssError::LimitExceeded {
                limit: "max_css_rules",
                max: 1
            })
        ));
        let one = StandardCssParser::new().parse("p { color: red }", &tight);
        assert!(one.is_ok());
    }

    #[test]
    fn nesting_depth_error() {
        let tight = ResourceLimits {
            max_css_nesting_depth: 2,
            ..ResourceLimits::default()
        };
        let css = "@media (min-width: 1px) { @media (min-width: 2px) { @media (min-width: 3px) { p { color: red } } } }";
        let result = StandardCssParser::new().parse(css, &tight);
        assert!(matches!(
            result,
            Err(CssError::LimitExceeded {
                limit: "max_css_nesting_depth",
                max: 2
            })
        ));
        let shallow = "@media (min-width: 1px) { @media (min-width: 2px) { p { color: red } } }";
        assert!(StandardCssParser::new().parse(shallow, &tight).is_ok());
    }

    #[test]
    fn nested_rules_keep_source_order() {
        // Declarations before a nested @media must be emitted first,
        // so the nested (later) rule wins at equal specificity.
        let sheet = parse_ok(
            ".x { color: red; @media (min-width: 1px) { color: blue } }",
            &limits(),
        );
        let colors: Vec<Option<&str>> = sheet
            .rules()
            .iter()
            .map(|rule| {
                rule.declarations
                    .iter()
                    .find(|decl| decl.property == "color")
                    .map(|decl| decl.value.as_str())
            })
            .collect();
        assert_eq!(colors, vec![Some("red"), Some("blue")]);
        let orders: Vec<u32> = sheet.rules().iter().map(|rule| rule.order).collect();
        assert_eq!(orders, vec![0, 1]);
    }

    #[test]
    fn nested_selector_lists_distribute() {
        let sheet = parse_ok("article { p, span { color: red } }", &limits());
        let mut selectors: Vec<&str> = sheet
            .rules()
            .iter()
            .map(|rule| rule.selector.as_str())
            .collect();
        selectors.sort_unstable();
        assert_eq!(selectors, vec!["article p", "article span"]);
    }

    #[test]
    fn ampersand_expansion_is_bounded() {
        let parent = "a".repeat(400);
        let child = "&".repeat(400);
        let css = format!("{parent} {{ {child} {{ color: red }} }}");
        let tight = ResourceLimits {
            max_css_bytes: 1024,
            ..ResourceLimits::default()
        };
        assert!(css.len() < 1024);
        let result = StandardCssParser::new().parse(&css, &tight);
        assert!(matches!(
            result,
            Err(CssError::LimitExceeded {
                limit: "max_css_bytes",
                ..
            })
        ));
    }

    #[test]
    fn declaration_clone_budget_enforced() {
        let selectors = "a,".repeat(200) + "a";
        let css = format!(
            "{selectors} {{ color: red; background-color: blue; font-weight: bold; text-align: center }}"
        );
        let tight = ResourceLimits {
            max_css_bytes: 512,
            ..ResourceLimits::default()
        };
        assert!(css.len() < 512);
        let result = StandardCssParser::new().parse(&css, &tight);
        assert!(matches!(
            result,
            Err(CssError::LimitExceeded {
                limit: "max_css_declaration_bytes",
                ..
            })
        ));
    }

    #[test]
    fn malformed_input_is_tolerated() {
        let css = "}{{{ color: ; bogus; p { color: red; font-weight: bold";
        let sheet = parse_ok(css, &limits());
        let found = sheet.rules().iter().any(|rule| {
            rule.declarations.iter().any(|declaration| {
                declaration.property == "font-weight" && declaration.value == "bold"
            })
        });
        assert!(found);
    }

    #[test]
    fn comments_are_stripped() {
        let sheet = parse_ok(
            "/* before */ p { color: /* inside */ red; } /* after",
            &limits(),
        );
        assert_eq!(sheet.rule_count(), 1);
        assert_eq!(
            sheet
                .rules()
                .first()
                .and_then(|rule| rule.declarations.first())
                .map(|declaration| declaration.value.as_str()),
            Some("red")
        );
        let unterminated = parse_ok("p { color: red } /* never closed", &limits());
        assert_eq!(unterminated.rule_count(), 1);
    }

    #[test]
    fn declaration_block_parsing() {
        let declarations = StandardCssParser::new()
            .parse_declarations("color: red !important; bogus; margin: 1px 2px; : nope; empty:;")
            .ok();
        assert_eq!(
            declarations,
            Some(vec![
                Declaration {
                    property: "color".to_owned(),
                    value: "red !important".to_owned(),
                },
                Declaration {
                    property: "margin".to_owned(),
                    value: "1px 2px".to_owned(),
                },
            ])
        );
        let empty = StandardCssParser::new().parse_declarations("").ok();
        assert_eq!(empty, Some(Vec::new()));
    }

    #[test]
    fn nested_ruleset_combines_selector() {
        let sheet = parse_ok("div { color: black; p { color: red } }", &limits());
        let selectors: Vec<&str> = sheet
            .rules()
            .iter()
            .map(|rule| rule.selector.as_str())
            .collect();
        assert!(selectors.contains(&"div p"), "selectors={selectors:?}");
        assert!(selectors.contains(&"div"));
    }

    #[test]
    fn custom_properties_keep_case() {
        let declarations = StandardCssParser::new()
            .parse_declarations("--Main-Color: red; COLOR: blue; --x: calc(100% - 2px)")
            .ok();
        assert_eq!(
            declarations,
            Some(vec![
                Declaration {
                    property: "--Main-Color".to_owned(),
                    value: "red".to_owned(),
                },
                Declaration {
                    property: "color".to_owned(),
                    value: "blue".to_owned(),
                },
                Declaration {
                    property: "--x".to_owned(),
                    value: "calc(100% - 2px)".to_owned(),
                },
            ])
        );
    }

    #[test]
    fn unknown_at_rules_are_skipped() {
        let sheet = parse_ok(
            "@font-face { font-family: X; src: url(x) } @import \"a.css\"; p { color: red }",
            &limits(),
        );
        assert_eq!(sheet.rule_count(), 1);
        assert_eq!(
            sheet.rules().first().map(|rule| rule.selector.as_str()),
            Some("p")
        );
    }
}

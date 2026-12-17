//! Selector list splitting, specificity, and matching.
//!
//! Fase 2 limitation: pseudo-classes and pseudo-elements never match.
//! Invalid selector syntax never matches (and never panics).

use crate::{CssError, ElementSignature, Specificity};

/// Splits a selector list on top-level commas.
///
/// Commas inside `[]`, `()`, or quoted strings do not split. Parts are
/// trimmed and empty parts are dropped.
pub fn parse_selector_list(input: &str) -> Result<Vec<String>, CssError> {
    if input.trim().is_empty() {
        return Err(CssError::Parse("empty selector".to_owned()));
    }
    let chars: Vec<char> = input.chars().collect();
    let mut parts: Vec<String> = Vec::new();
    let mut current = String::new();
    let mut bracket_depth: usize = 0;
    let mut paren_depth: usize = 0;
    let mut quote: Option<char> = None;
    let mut escaped = false;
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
            '[' => {
                bracket_depth = bracket_depth.saturating_add(1);
                current.push(ch);
            }
            ']' => {
                bracket_depth = bracket_depth.saturating_sub(1);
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
            ',' if bracket_depth == 0 && paren_depth == 0 => {
                let part = current.trim().to_owned();
                if !part.is_empty() {
                    parts.push(part);
                }
                current = String::new();
            }
            _ => current.push(ch),
        }
    }
    let part = current.trim().to_owned();
    if !part.is_empty() {
        parts.push(part);
    }
    Ok(parts)
}

fn is_ident_start(ch: char) -> bool {
    ch.is_alphabetic() || ch == '-' || ch == '_' || (ch as u32) >= 128
}

fn is_ident_char(ch: char) -> bool {
    ch.is_alphanumeric() || ch == '-' || ch == '_' || (ch as u32) >= 128
}

/// Skips an identifier starting at `*pos`, handling backslash escapes.
/// Returns the unescaped identifier, or `None` when no identifier is present.
fn skip_ident(chars: &[char], pos: &mut usize) -> Option<String> {
    let mut out = String::new();
    while let Some(&ch) = chars.get(*pos) {
        if ch == '\\' {
            match chars.get(*pos + 1) {
                Some(&next) => {
                    out.push(next);
                    *pos += 2;
                }
                None => {
                    *pos += 1;
                    break;
                }
            }
        } else if is_ident_char(ch) {
            out.push(ch);
            *pos += 1;
        } else {
            break;
        }
    }
    if out.is_empty() {
        None
    } else {
        Some(out)
    }
}

fn skip_balanced_parens(chars: &[char], pos: &mut usize) {
    // Caller guarantees chars[*pos] == '('.
    let mut depth: usize = 0;
    let mut quote: Option<char> = None;
    let mut escaped = false;
    while let Some(&ch) = chars.get(*pos) {
        *pos += 1;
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
            '(' => depth = depth.saturating_add(1),
            ')' => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    break;
                }
            }
            _ => {}
        }
    }
}

fn specificity_one(selector: &str) -> Specificity {
    let chars: Vec<char> = selector.chars().collect();
    let mut a: u32 = 0;
    let mut b: u32 = 0;
    let mut c: u32 = 0;
    let mut pos: usize = 0;
    while let Some(&ch) = chars.get(pos) {
        match ch {
            '#' => {
                a = a.saturating_add(1);
                pos += 1;
                let _ = skip_ident(&chars, &mut pos);
            }
            '.' => {
                b = b.saturating_add(1);
                pos += 1;
                let _ = skip_ident(&chars, &mut pos);
            }
            '[' => {
                b = b.saturating_add(1);
                pos += 1;
                let mut quote: Option<char> = None;
                let mut escaped = false;
                while let Some(&inner) = chars.get(pos) {
                    pos += 1;
                    if let Some(q) = quote {
                        if escaped {
                            escaped = false;
                        } else if inner == '\\' {
                            escaped = true;
                        } else if inner == q {
                            quote = None;
                        }
                        continue;
                    }
                    match inner {
                        '"' | '\'' => quote = Some(inner),
                        ']' => break,
                        _ => {}
                    }
                }
            }
            ':' => {
                let is_element = matches!(chars.get(pos + 1), Some(':'));
                if is_element {
                    c = c.saturating_add(1);
                    pos += 2;
                } else {
                    b = b.saturating_add(1);
                    pos += 1;
                }
                let _ = skip_ident(&chars, &mut pos);
                if matches!(chars.get(pos), Some('(')) {
                    skip_balanced_parens(&chars, &mut pos);
                }
            }
            '*' => {
                pos += 1;
            }
            '\\' => {
                // Escaped identifier start (e.g. a type selector).
                c = c.saturating_add(1);
                let _ = skip_ident(&chars, &mut pos);
            }
            _ if is_ident_start(ch) => {
                c = c.saturating_add(1);
                let _ = skip_ident(&chars, &mut pos);
            }
            _ => {
                pos += 1;
            }
        }
    }
    Specificity::new(a, b, c)
}

/// Computes specificity for a single complex selector.
///
/// When a selector list is passed, the maximum specificity across its
/// parts is returned.
#[must_use]
pub fn specificity(selector: &str) -> Specificity {
    match parse_selector_list(selector) {
        Ok(parts) => {
            let mut best = Specificity::new(0, 0, 0);
            for part in &parts {
                let value = specificity_one(part);
                if value > best {
                    best = value;
                }
            }
            best
        }
        Err(_) => specificity_one(selector),
    }
}

#[derive(Clone, Debug, PartialEq)]
struct AttrCondition {
    name: String,
    value: Option<String>,
    case_insensitive: bool,
}

#[derive(Clone, Debug, Default, PartialEq)]
struct Compound {
    tag: Option<String>,
    universal: bool,
    id: Option<String>,
    classes: Vec<String>,
    attrs: Vec<AttrCondition>,
    never: bool,
    has_any: bool,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Combinator {
    Descendant,
    Child,
}

pub(crate) struct ComplexSelector {
    compounds: Vec<Compound>,
    combinators: Vec<Combinator>,
}

fn skip_ws(chars: &[char], pos: &mut usize) -> bool {
    let mut saw = false;
    while let Some(&ch) = chars.get(*pos) {
        if ch.is_whitespace() {
            saw = true;
            *pos += 1;
        } else {
            break;
        }
    }
    saw
}

fn parse_attr_condition(chars: &[char], pos: &mut usize) -> Option<AttrCondition> {
    // Caller guarantees chars[*pos] == '['.
    *pos += 1;
    skip_ws(chars, pos);
    // Attribute name: runs to whitespace, '=', ']', or an operator char.
    let mut name = String::new();
    while let Some(&ch) = chars.get(*pos) {
        if ch == '\\' {
            match chars.get(*pos + 1) {
                Some(&next) => {
                    name.push(next);
                    *pos += 2;
                }
                None => return None,
            }
        } else if ch.is_whitespace()
            || ch == '='
            || ch == ']'
            || ch == '~'
            || ch == '|'
            || ch == '^'
            || ch == '$'
            || ch == '*'
        {
            break;
        } else {
            name.push(ch);
            *pos += 1;
        }
    }
    let name = name.trim_end_matches('*').to_owned();
    if name.is_empty() {
        return None;
    }
    skip_ws(chars, pos);
    match chars.get(*pos) {
        Some(']') => {
            *pos += 1;
            Some(AttrCondition {
                name,
                value: None,
                case_insensitive: false,
            })
        }
        Some('=') => {
            *pos += 1;
            skip_ws(chars, pos);
            let value = match chars.get(*pos) {
                Some(q @ ('"' | '\'')) => {
                    let quote = *q;
                    *pos += 1;
                    let mut text = String::new();
                    loop {
                        match chars.get(*pos) {
                            Some(&ch) => {
                                *pos += 1;
                                if ch == '\\' {
                                    if let Some(&next) = chars.get(*pos) {
                                        text.push(next);
                                        *pos += 1;
                                    }
                                } else if ch == quote {
                                    break;
                                } else {
                                    text.push(ch);
                                }
                            }
                            None => return None,
                        }
                    }
                    text
                }
                Some(_) => {
                    let mut text = String::new();
                    while let Some(&ch) = chars.get(*pos) {
                        if ch.is_whitespace() || ch == ']' {
                            break;
                        }
                        if ch == '\\' {
                            match chars.get(*pos + 1) {
                                Some(&next) => {
                                    text.push(next);
                                    *pos += 2;
                                }
                                None => return None,
                            }
                        } else {
                            text.push(ch);
                            *pos += 1;
                        }
                    }
                    if text.is_empty() {
                        return None;
                    }
                    text
                }
                None => return None,
            };
            skip_ws(chars, pos);
            // Optional case-sensitivity modifier ("i" / "s").
            let mut case_insensitive = false;
            if let Some(&ch) = chars.get(*pos) {
                if ch == 'i' || ch == 'I' || ch == 's' || ch == 'S' {
                    case_insensitive = ch == 'i' || ch == 'I';
                    *pos += 1;
                    skip_ws(chars, pos);
                }
            }
            match chars.get(*pos) {
                Some(']') => {
                    *pos += 1;
                    Some(AttrCondition {
                        name,
                        value: Some(value),
                        case_insensitive,
                    })
                }
                _ => None,
            }
        }
        _ => None,
    }
}

fn parse_compound(chars: &[char], pos: &mut usize) -> Option<Compound> {
    let mut compound = Compound::default();
    let mut saw_any = false;
    while let Some(&ch) = chars.get(*pos) {
        match ch {
            '*' => {
                compound.universal = true;
                compound.has_any = true;
                saw_any = true;
                *pos += 1;
            }
            '#' => {
                *pos += 1;
                let ident = skip_ident(chars, pos)?;
                compound.id = Some(ident);
                compound.has_any = true;
                saw_any = true;
            }
            '.' => {
                *pos += 1;
                let ident = skip_ident(chars, pos)?;
                compound.classes.push(ident);
                compound.has_any = true;
                saw_any = true;
            }
            '[' => {
                let condition = parse_attr_condition(chars, pos)?;
                compound.attrs.push(condition);
                compound.has_any = true;
                saw_any = true;
            }
            ':' => {
                // Pseudo-class / pseudo-element: parsed, but never matches.
                *pos += 1;
                if matches!(chars.get(*pos), Some(':')) {
                    *pos += 1;
                }
                let _ = skip_ident(chars, pos);
                if matches!(chars.get(*pos), Some('(')) {
                    skip_balanced_parens(chars, pos);
                }
                compound.never = true;
                compound.has_any = true;
                saw_any = true;
            }
            _ if is_ident_start(ch) || ch == '\\' => {
                if compound.tag.is_some() {
                    return None;
                }
                let ident = skip_ident(chars, pos)?;
                compound.tag = Some(ident.to_ascii_lowercase());
                compound.has_any = true;
                saw_any = true;
            }
            _ => break,
        }
    }
    if saw_any {
        Some(compound)
    } else {
        None
    }
}

pub(crate) fn parse_complex(selector: &str) -> Option<ComplexSelector> {
    let chars: Vec<char> = selector.chars().collect();
    let mut pos: usize = 0;
    let mut compounds: Vec<Compound> = Vec::new();
    let mut combinators: Vec<Combinator> = Vec::new();
    skip_ws(&chars, &mut pos);
    let first = parse_compound(&chars, &mut pos)?;
    compounds.push(first);
    loop {
        let had_ws = skip_ws(&chars, &mut pos);
        match chars.get(pos) {
            None => break,
            Some('>') => {
                pos += 1;
                skip_ws(&chars, &mut pos);
                let next = parse_compound(&chars, &mut pos)?;
                combinators.push(Combinator::Child);
                compounds.push(next);
            }
            Some('+') | Some('~') | Some(',') => return None,
            Some(_) => {
                if !had_ws {
                    return None;
                }
                let next = parse_compound(&chars, &mut pos)?;
                combinators.push(Combinator::Descendant);
                compounds.push(next);
            }
        }
    }
    if compounds.len() != combinators.len().saturating_add(1) {
        return None;
    }
    Some(ComplexSelector {
        compounds,
        combinators,
    })
}

fn compound_matches(compound: &Compound, element: &ElementSignature) -> bool {
    if compound.never || !compound.has_any {
        return false;
    }
    if let Some(tag) = &compound.tag {
        if !element.tag.eq_ignore_ascii_case(tag) {
            return false;
        }
    }
    if let Some(id) = &compound.id {
        match &element.id {
            Some(actual) if actual == id => {}
            _ => return false,
        }
    }
    for class in &compound.classes {
        if !element.classes.iter().any(|c| c == class) {
            return false;
        }
    }
    for attr in &compound.attrs {
        let mut found: Option<&String> = None;
        for (key, value) in &element.attributes {
            if key.eq_ignore_ascii_case(&attr.name) {
                found = Some(value);
                break;
            }
        }
        match (&attr.value, found) {
            (_, None) => return false,
            (None, Some(_)) => {}
            (Some(expected), Some(actual)) => {
                let equal = if attr.case_insensitive {
                    actual.eq_ignore_ascii_case(expected)
                } else {
                    actual == expected
                };
                if !equal {
                    return false;
                }
            }
        }
    }
    true
}

fn node_at<'a>(
    position: usize,
    element: &'a ElementSignature,
    ancestors: &'a [ElementSignature],
) -> Option<&'a ElementSignature> {
    if position == ancestors.len() {
        Some(element)
    } else {
        ancestors.get(position)
    }
}

pub(crate) fn matches_complex(
    complex: &ComplexSelector,
    element: &ElementSignature,
    ancestors: &[ElementSignature],
) -> bool {
    // Iterative right-to-left reachability DP over (compound, position),
    // where position == ancestors.len() denotes the element itself.
    // Runs in O(compounds * ancestors); no exponential backtracking.
    let Some(last) = complex.compounds.len().checked_sub(1) else {
        return false;
    };
    let Some(last_compound) = complex.compounds.get(last) else {
        return false;
    };
    let element_position = ancestors.len();
    let mut current = vec![false; element_position + 1];
    if compound_matches(last_compound, element) {
        current[element_position] = true;
    }
    for idx in (0..last).rev() {
        let Some(compound) = complex.compounds.get(idx) else {
            return false;
        };
        let Some(&combinator) = complex.combinators.get(idx) else {
            return false;
        };
        let mut next = vec![false; element_position + 1];
        match combinator {
            Combinator::Child => {
                for position in 1..=element_position {
                    if current[position] {
                        if let Some(node) = node_at(position - 1, element, ancestors) {
                            if compound_matches(compound, node) {
                                next[position - 1] = true;
                            }
                        }
                    }
                }
            }
            Combinator::Descendant => {
                let Some(max_position) = current.iter().rposition(|hit| *hit) else {
                    return false;
                };
                for (position, node) in ancestors.iter().enumerate().take(max_position) {
                    if compound_matches(compound, node) {
                        next[position] = true;
                    }
                }
            }
        }
        if !next.iter().any(|hit| *hit) {
            return false;
        }
        current = next;
    }
    current.iter().any(|hit| *hit)
}

/// Returns true when `selector` matches `element` given its ancestors
/// (root..parent order).
///
/// Supported: `*`, tag (case-insensitive), `#id`, `.class`, attribute
/// presence/value, compounds, descendant and child (`>`) combinators.
/// A comma-separated list matches when any part matches. Pseudo-classes
/// and pseudo-elements never match. Invalid syntax never matches.
pub fn matches_selector(
    selector: &str,
    element: &ElementSignature,
    ancestors: &[ElementSignature],
) -> bool {
    let parts = match parse_selector_list(selector) {
        Ok(parts) => parts,
        Err(_) => return false,
    };
    for part in &parts {
        if let Some(complex) = parse_complex(part) {
            if matches_complex(&complex, element, ancestors) {
                return true;
            }
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    fn element(tag: &str, id: Option<&str>, classes: &[&str]) -> ElementSignature {
        ElementSignature {
            tag: tag.to_owned(),
            id: id.map(str::to_owned),
            classes: classes.iter().map(|c| (*c).to_owned()).collect(),
            attributes: BTreeMap::new(),
            inline_declarations: Vec::new(),
        }
    }

    #[test]
    fn specificity_ordering() {
        assert!(specificity("#id") > specificity(".class"));
        assert!(specificity(".class") > specificity("p"));
        assert_eq!(specificity("*"), Specificity::new(0, 0, 0));
        assert_eq!(specificity("[data-x]"), Specificity::new(0, 1, 0));
        assert_eq!(specificity("p.intro"), Specificity::new(0, 1, 1));
        assert_eq!(specificity("#a .b p"), Specificity::new(1, 1, 1));
        assert_eq!(specificity("p::before"), Specificity::new(0, 0, 2));
        assert_eq!(specificity(r".a\:b"), Specificity::new(0, 1, 0));
    }

    #[test]
    fn specificity_list_uses_max() {
        assert_eq!(specificity("p, #id"), Specificity::new(1, 0, 0));
        assert_eq!(specificity(".a, .b.c"), Specificity::new(0, 2, 0));
    }

    #[test]
    fn selector_list_splitting() {
        let parts = parse_selector_list("h1, .x #y , [a='b,c']").ok();
        assert_eq!(
            parts,
            Some(vec![
                "h1".to_owned(),
                ".x #y".to_owned(),
                "[a='b,c']".to_owned()
            ])
        );
        assert!(parse_selector_list("").is_err());
        assert!(parse_selector_list("   ").is_err());
        let dropped = parse_selector_list(", p,,").ok();
        assert_eq!(dropped, Some(vec!["p".to_owned()]));
    }

    #[test]
    fn matches_tag_id_class_compound() {
        let el = element("p", Some("main"), &["intro", "x"]);
        assert!(matches_selector("p", &el, &[]));
        assert!(matches_selector("P", &el, &[]));
        assert!(matches_selector("*", &el, &[]));
        assert!(matches_selector("#main", &el, &[]));
        assert!(matches_selector(".intro", &el, &[]));
        assert!(matches_selector("p.intro#main", &el, &[]));
        assert!(!matches_selector("div", &el, &[]));
        assert!(!matches_selector("#other", &el, &[]));
        assert!(!matches_selector(".missing", &el, &[]));
        assert!(!matches_selector("p.intro#other", &el, &[]));
    }

    #[test]
    fn matches_attributes() {
        let mut el = element("a", None, &[]);
        el.attributes
            .insert("href".to_owned(), "https://example.test".to_owned());
        el.attributes
            .insert("data-kind".to_owned(), "Nav".to_owned());
        assert!(matches_selector("[href]", &el, &[]));
        assert!(matches_selector("[HREF]", &el, &[]));
        assert!(matches_selector("[href='https://example.test']", &el, &[]));
        assert!(matches_selector("[href=https://example.test]", &el, &[]));
        assert!(matches_selector("[data-kind=Nav]", &el, &[]));
        assert!(!matches_selector("[data-kind=nav]", &el, &[]));
        assert!(matches_selector("[data-kind=nav i]", &el, &[]));
        assert!(!matches_selector("[missing]", &el, &[]));
    }

    #[test]
    fn matches_descendant_and_child() {
        let html = element("html", None, &[]);
        let body = element("body", None, &[]);
        let div = element("div", Some("main"), &["wrap"]);
        let p = element("p", None, &["intro"]);
        let ancestors = vec![html, body, div];
        assert!(matches_selector("div p", &p, &ancestors));
        assert!(matches_selector("html p", &p, &ancestors));
        assert!(matches_selector("body > div > p", &p, &ancestors));
        assert!(matches_selector("#main > p.intro", &p, &ancestors));
        assert!(matches_selector("div > p", &p, &ancestors));
        assert!(!matches_selector("body > p", &p, &ancestors));
        assert!(!matches_selector("span p", &p, &ancestors));
        assert!(!matches_selector("p > div", &p, &ancestors));
    }

    #[test]
    fn pseudo_selectors_never_match() {
        let el = element("a", None, &["btn"]);
        assert!(!matches_selector("a:hover", &el, &[]));
        assert!(!matches_selector("a::before", &el, &[]));
        assert!(!matches_selector(".btn:first-child", &el, &[]));
        let div = element("div", None, &[]);
        assert!(!matches_selector("div a:hover", &el, &[div]));
    }

    #[test]
    fn descendant_matching_is_polynomial() {
        // 60 nested div ancestors, no span: naive backtracking over the
        // eight `div` compounds would explore ~C(60,8) paths; the DP
        // matcher answers immediately.
        let ancestors: Vec<ElementSignature> = (0..60).map(|_| element("div", None, &[])).collect();
        let el = element("p", None, &[]);
        assert!(!matches_selector(
            "span div div div div div div div div p",
            &el,
            &ancestors
        ));
        // Positive descendant + child mix still matches.
        let chain = vec![
            element("span", None, &[]),
            element("div", None, &[]),
            element("div", None, &[]),
        ];
        assert!(matches_selector("span div p", &el, &chain));
        assert!(matches_selector("div > p", &el, &chain));
        assert!(!matches_selector("span > p", &el, &chain));
    }

    #[test]
    fn invalid_selectors_do_not_match() {
        let el = element("p", None, &[]);
        assert!(!matches_selector("", &el, &[]));
        assert!(!matches_selector("p >", &el, &[]));
        assert!(!matches_selector("[href", &el, &[]));
        assert!(!matches_selector("p + p", &el, &[]));
        assert!(!matches_selector("#", &el, &[]));
    }
}

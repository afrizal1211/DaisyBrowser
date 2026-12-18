//! Media query condition parsing (single query only).
//!
//! Fase 2 limitations, by contract:
//! - A comma-separated media list parses only its first query.
//! - `print`/`speech`, unknown media types, unsupported features, and
//!   unparseable feature syntax all encode as the never-matching
//!   condition `MediaCondition::MinWidth(f32::INFINITY)`.

use crate::{CssError, MediaCondition};

fn never() -> MediaCondition {
    MediaCondition::MinWidth(f32::INFINITY)
}

/// Returns the substring before the first top-level comma.
fn first_query(prelude: &str) -> &str {
    let mut paren_depth: usize = 0;
    let mut quote: Option<char> = None;
    let mut escaped = false;
    for (index, ch) in prelude.char_indices() {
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
            '(' => paren_depth = paren_depth.saturating_add(1),
            ')' => paren_depth = paren_depth.saturating_sub(1),
            ',' if paren_depth == 0 => {
                return &prelude[..index];
            }
            _ => {}
        }
    }
    prelude
}

fn parse_width_value(raw: &str) -> Option<f32> {
    let token = raw.trim().to_ascii_lowercase();
    if let Some(number) = token.strip_suffix("px") {
        let value: f32 = number.trim().parse().ok()?;
        if value.is_finite() {
            Some(value)
        } else {
            None
        }
    } else {
        let value: f32 = token.parse().ok()?;
        if value.is_finite() {
            Some(value)
        } else {
            None
        }
    }
}

fn parse_feature(content: &str) -> MediaCondition {
    let trimmed = content.trim();
    if trimmed.is_empty() {
        return never();
    }
    let Some(colon) = trimmed.find(':') else {
        return never();
    };
    let name = trimmed[..colon].trim().to_ascii_lowercase();
    let value = trimmed[colon + 1..].trim();
    match name.as_str() {
        "min-width" => match parse_width_value(value) {
            Some(width) => MediaCondition::MinWidth(width),
            None => never(),
        },
        "max-width" => match parse_width_value(value) {
            Some(width) => MediaCondition::MaxWidth(width),
            None => never(),
        },
        "prefers-color-scheme" => match value.to_ascii_lowercase().as_str() {
            "dark" => MediaCondition::PrefersDark(true),
            "light" => MediaCondition::PrefersDark(false),
            _ => never(),
        },
        _ => never(),
    }
}

/// Parses one media query into a [`MediaCondition`].
///
/// Optional media type: `all`/`screen` are accepted and ignored;
/// `print`/`speech` and unknown types never match. Parenthesized
/// features joined by `and` combine into [`MediaCondition::And`]; a
/// single feature is returned unwrapped. An empty prelude is `All`.
/// Comma-separated lists parse only the first query.
pub fn parse_media_condition(prelude: &str) -> Result<MediaCondition, CssError> {
    let query = first_query(prelude).trim();
    if query.is_empty() {
        return Ok(MediaCondition::All);
    }
    let chars: Vec<char> = query.chars().collect();
    let mut conditions: Vec<MediaCondition> = Vec::new();
    let mut pos: usize = 0;
    let mut word = String::new();

    // Processes accumulated outside-parentheses text as media-type words.
    // Returns never-match when a word is an unsupported media type.
    fn flush_word(word: &mut String) -> Option<MediaCondition> {
        let lowered = word.trim().to_ascii_lowercase();
        word.clear();
        if lowered.is_empty() {
            return None;
        }
        for token in lowered.split_whitespace() {
            match token {
                "all" | "screen" | "only" | "and" => {}
                _ => return Some(never()),
            }
        }
        None
    }

    while let Some(&ch) = chars.get(pos) {
        if ch == '(' {
            if let Some(bad) = flush_word(&mut word) {
                return Ok(bad);
            }
            pos += 1;
            let start = pos;
            let mut depth: usize = 1;
            let mut quote: Option<char> = None;
            let mut escaped = false;
            let mut closed = false;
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
                    '(' => depth = depth.saturating_add(1),
                    ')' => {
                        depth = depth.saturating_sub(1);
                        if depth == 0 {
                            closed = true;
                            break;
                        }
                    }
                    _ => {}
                }
            }
            if !closed {
                return Ok(never());
            }
            let end = pos - 1;
            let content: String = chars[start..end].iter().collect();
            conditions.push(parse_feature(&content));
        } else {
            word.push(ch);
            pos += 1;
        }
    }
    if let Some(bad) = flush_word(&mut word) {
        return Ok(bad);
    }
    match conditions.len() {
        0 => Ok(MediaCondition::All),
        1 => match conditions.into_iter().next() {
            Some(condition) => Ok(condition),
            None => Ok(MediaCondition::All),
        },
        _ => Ok(MediaCondition::And(conditions)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::MediaContext;

    fn parse(prelude: &str) -> MediaCondition {
        match parse_media_condition(prelude) {
            Ok(condition) => condition,
            Err(_) => MediaCondition::All,
        }
    }

    #[test]
    fn min_and_max_width() {
        let min = parse("(min-width: 700px)");
        assert_eq!(min, MediaCondition::MinWidth(700.0));
        assert!(min.matches(&MediaContext::new(800.0, 600.0)));
        assert!(!min.matches(&MediaContext::new(400.0, 600.0)));
        assert!(min.matches(&MediaContext::new(700.0, 600.0)));

        let max = parse("(max-width: 700px)");
        assert_eq!(max, MediaCondition::MaxWidth(700.0));
        assert!(max.matches(&MediaContext::new(400.0, 600.0)));
        assert!(!max.matches(&MediaContext::new(800.0, 600.0)));

        let unitless = parse("(min-width: 700)");
        assert_eq!(unitless, MediaCondition::MinWidth(700.0));
        let em_unit = parse("(min-width: 44em)");
        assert_eq!(em_unit, MediaCondition::MinWidth(f32::INFINITY));
        assert!(!em_unit.matches(&MediaContext::new(5000.0, 600.0)));
    }

    #[test]
    fn width_breakpoints_follow_non_default_viewport() {
        let ctx = MediaContext::new(1024.0, 768.0);
        assert!(parse("(min-width: 900px)").matches(&ctx));
        assert!(!parse("(max-width: 900px)").matches(&ctx));
        assert!(!parse("(min-width: 1100px)").matches(&ctx));
        assert!(parse("(max-width: 1100px)").matches(&ctx));
    }

    #[test]
    fn prefers_color_scheme_follows_context() {
        let dark = parse("(prefers-color-scheme: dark)");
        let light = parse("(prefers-color-scheme: light)");
        let dark_ctx = MediaContext {
            prefers_dark: true,
            ..MediaContext::new(1440.0, 900.0)
        };
        let light_ctx = MediaContext {
            prefers_dark: false,
            ..MediaContext::new(1440.0, 900.0)
        };
        assert!(dark.matches(&dark_ctx));
        assert!(!light.matches(&dark_ctx));
        assert!(!dark.matches(&light_ctx));
        assert!(light.matches(&light_ctx));
    }

    #[test]
    fn and_combination() {
        let both = parse("(min-width: 600px) and (max-width: 900px)");
        assert_eq!(
            both,
            MediaCondition::And(vec![
                MediaCondition::MinWidth(600.0),
                MediaCondition::MaxWidth(900.0)
            ])
        );
        assert!(both.matches(&MediaContext::new(800.0, 600.0)));
        assert!(!both.matches(&MediaContext::new(500.0, 600.0)));
        assert!(!both.matches(&MediaContext::new(1000.0, 600.0)));
    }

    #[test]
    fn prefers_color_scheme() {
        let dark = parse("(prefers-color-scheme: dark)");
        assert_eq!(dark, MediaCondition::PrefersDark(true));
        let dark_ctx = MediaContext {
            prefers_dark: true,
            ..MediaContext::new(800.0, 600.0)
        };
        assert!(dark.matches(&dark_ctx));
        assert!(!dark.matches(&MediaContext::new(800.0, 600.0)));

        let light = parse("(prefers-color-scheme: light)");
        assert_eq!(light, MediaCondition::PrefersDark(false));
        assert!(light.matches(&MediaContext::new(800.0, 600.0)));
        assert!(!light.matches(&dark_ctx));
    }

    #[test]
    fn media_types_and_never_match() {
        assert_eq!(parse(""), MediaCondition::All);
        assert_eq!(parse("all"), MediaCondition::All);
        assert_eq!(
            parse("screen and (min-width: 700px)"),
            MediaCondition::MinWidth(700.0)
        );
        assert_eq!(parse("screen"), MediaCondition::All);
        let ctx = MediaContext::new(5000.0, 600.0);
        assert!(!parse("print").matches(&ctx));
        assert!(!parse("speech and (min-width: 1px)").matches(&ctx));
        assert!(!parse("tv and (min-width: 1px)").matches(&ctx));
        assert!(!parse("(min-height: 100px)").matches(&ctx));
        assert!(!parse("(orientation: landscape)").matches(&ctx));
        assert!(!parse("(prefers-reduced-motion: reduce)").matches(&ctx));
        assert!(!parse("(min-width)").matches(&ctx));
        assert!(!parse("(min-width: banana)").matches(&ctx));
    }

    #[test]
    fn case_insensitive_and_comma_list_first_only() {
        assert_eq!(
            parse("SCREEN AND (MIN-WIDTH: 700PX)"),
            MediaCondition::MinWidth(700.0)
        );
        assert_eq!(
            parse("(min-width: 700px), (max-width: 100px)"),
            MediaCondition::MinWidth(700.0)
        );
    }
}

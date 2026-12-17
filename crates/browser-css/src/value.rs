//! CSS value parsing helpers: colors, `!important`, shorthand
//! expansion, the `border` shorthand, and opacity.

use browser_core::Color;

use crate::{CssError, Declaration, LengthValue};

fn invalid_color(input: &str) -> CssError {
    CssError::InvalidValue {
        property: "color",
        value: input.to_owned(),
    }
}

fn named_color(name: &str) -> Option<Color> {
    let (r, g, b): (u8, u8, u8) = match name {
        "black" => (0, 0, 0),
        "white" => (255, 255, 255),
        "red" => (255, 0, 0),
        "green" => (0, 128, 0),
        "blue" => (0, 0, 255),
        "yellow" => (255, 255, 0),
        "cyan" | "aqua" => (0, 255, 255),
        "magenta" | "fuchsia" => (255, 0, 255),
        "gray" | "grey" => (128, 128, 128),
        "silver" => (192, 192, 192),
        "maroon" => (128, 0, 0),
        "purple" => (128, 0, 128),
        "olive" => (128, 128, 0),
        "lime" => (0, 255, 0),
        "navy" => (0, 0, 128),
        "teal" => (0, 128, 128),
        "orange" => (255, 165, 0),
        "pink" => (255, 192, 203),
        "brown" => (165, 42, 42),
        "coral" => (255, 127, 80),
        "crimson" => (220, 20, 60),
        "gold" => (255, 215, 0),
        "indigo" => (75, 0, 130),
        "ivory" => (255, 255, 240),
        "khaki" => (240, 230, 140),
        "lavender" => (230, 230, 250),
        "salmon" => (250, 128, 114),
        "skyblue" | "sky-blue" => (135, 206, 235),
        "violet" => (238, 130, 238),
        "beige" => (245, 245, 220),
        _ => return None,
    };
    Some(Color::from_rgba(r, g, b, 255))
}

fn hex_digit(ch: char) -> Option<u32> {
    ch.to_digit(16)
}

fn parse_hex(input: &str) -> Option<Color> {
    let digits: Vec<char> = input[1..].chars().collect();
    let pair = |hi: char, lo: char| -> Option<u8> {
        let value = hex_digit(hi)? * 16 + hex_digit(lo)?;
        u8::try_from(value).ok()
    };
    let single = |ch: char| -> Option<u8> {
        let value = hex_digit(ch)?;
        u8::try_from(value * 17).ok()
    };
    match digits.len() {
        3 => Some(Color::from_rgba(
            single(*digits.first()?)?,
            single(*digits.get(1)?)?,
            single(*digits.get(2)?)?,
            255,
        )),
        4 => Some(Color::from_rgba(
            single(*digits.first()?)?,
            single(*digits.get(1)?)?,
            single(*digits.get(2)?)?,
            single(*digits.get(3)?)?,
        )),
        6 => Some(Color::from_rgba(
            pair(*digits.first()?, *digits.get(1)?)?,
            pair(*digits.get(2)?, *digits.get(3)?)?,
            pair(*digits.get(4)?, *digits.get(5)?)?,
            255,
        )),
        8 => Some(Color::from_rgba(
            pair(*digits.first()?, *digits.get(1)?)?,
            pair(*digits.get(2)?, *digits.get(3)?)?,
            pair(*digits.get(4)?, *digits.get(5)?)?,
            pair(*digits.get(6)?, *digits.get(7)?)?,
        )),
        _ => None,
    }
}

fn clamp_channel(value: f32) -> u8 {
    if !value.is_finite() {
        return 0;
    }
    let rounded = value.round();
    if rounded < 0.0 {
        0
    } else if rounded > 255.0 {
        255
    } else {
        // rounded is within 0..=255 here.
        u8::try_from(rounded as i64).unwrap_or(0)
    }
}

fn parse_channel(token: &str) -> Option<u8> {
    let token = token.trim();
    if let Some(percent) = token.strip_suffix('%') {
        let value: f32 = percent.trim().parse().ok()?;
        if !value.is_finite() {
            return None;
        }
        let clamped = value.clamp(0.0, 100.0);
        Some(clamp_channel(clamped / 100.0 * 255.0))
    } else {
        let value: f32 = token.parse().ok()?;
        if !value.is_finite() {
            return None;
        }
        Some(clamp_channel(value))
    }
}

fn parse_alpha(token: &str) -> Option<u8> {
    let token = token.trim();
    if let Some(percent) = token.strip_suffix('%') {
        let value: f32 = percent.trim().parse().ok()?;
        if !value.is_finite() {
            return None;
        }
        Some(clamp_channel(value.clamp(0.0, 100.0) / 100.0 * 255.0))
    } else {
        let value: f32 = token.parse().ok()?;
        if !value.is_finite() {
            return None;
        }
        Some(clamp_channel(value.clamp(0.0, 1.0) * 255.0))
    }
}

fn parse_rgb_function(lowered: &str) -> Option<Color> {
    let is_rgba = lowered.starts_with("rgba(");
    let prefix_len = if is_rgba { 5 } else { 4 };
    if !lowered.ends_with(')') || lowered.len() < prefix_len + 1 {
        return None;
    }
    let inner = &lowered[prefix_len..lowered.len() - 1];
    if inner.contains(',') {
        let parts: Vec<&str> = inner.split(',').collect();
        let expected = if is_rgba { 4 } else { 3 };
        if parts.len() != expected {
            return None;
        }
        let r = parse_channel(parts.first()?)?;
        let g = parse_channel(parts.get(1)?)?;
        let b = parse_channel(parts.get(2)?)?;
        let a = if is_rgba {
            parse_alpha(parts.get(3)?)?
        } else {
            255
        };
        Some(Color::from_rgba(r, g, b, a))
    } else {
        let (channels_part, alpha_part) = match inner.split_once('/') {
            Some((left, right)) => (left, Some(right)),
            None => (inner, None),
        };
        if channels_part.contains('/') {
            return None;
        }
        let tokens: Vec<&str> = channels_part.split_whitespace().collect();
        if tokens.len() != 3 {
            return None;
        }
        let r = parse_channel(tokens.first()?)?;
        let g = parse_channel(tokens.get(1)?)?;
        let b = parse_channel(tokens.get(2)?)?;
        let a = match alpha_part {
            Some(alpha) => {
                let alpha_tokens: Vec<&str> = alpha.split_whitespace().collect();
                if alpha_tokens.len() != 1 {
                    return None;
                }
                parse_alpha(alpha_tokens.first()?)?
            }
            None => 255,
        };
        Some(Color::from_rgba(r, g, b, a))
    }
}

/// Parses a CSS color.
///
/// Supports `#rgb`, `#rgba`, `#rrggbb`, `#rrggbbaa`, comma-syntax
/// `rgb()/rgba()`, space-syntax `rgb(r g b / a)`, and the named colors
/// listed in the Fase 2 contract. Channels and alpha are clamped.
pub fn parse_color(input: &str) -> Result<Color, CssError> {
    let trimmed = input.trim();
    let lowered = trimmed.to_ascii_lowercase();
    if lowered == "transparent" {
        return Ok(Color::TRANSPARENT);
    }
    if let Some(color) = named_color(&lowered) {
        return Ok(color);
    }
    if lowered.starts_with('#') {
        return match parse_hex(&lowered) {
            Some(color) => Ok(color),
            None => Err(invalid_color(input)),
        };
    }
    if lowered.starts_with("rgb(") || lowered.starts_with("rgba(") {
        return match parse_rgb_function(&lowered) {
            Some(color) => Ok(color),
            None => Err(invalid_color(input)),
        };
    }
    Err(invalid_color(input))
}

/// Splits a trailing `!important` marker from a declaration value.
///
/// Case-insensitive; whitespace is allowed before `!` and between
/// `!` and `important`. Returns the trimmed value without the marker.
pub fn split_important(value: &str) -> (&str, bool) {
    let trimmed = value.trim();
    let bytes = trimmed.as_bytes();
    if bytes.len() < 9 {
        return (trimmed, false);
    }
    let suffix_start = bytes.len() - 9;
    let suffix = match bytes.get(suffix_start..) {
        Some(slice) => slice,
        None => return (trimmed, false),
    };
    if !suffix.eq_ignore_ascii_case(b"important") {
        return (trimmed, false);
    }
    let mut idx = suffix_start;
    while idx > 0 {
        match bytes.get(idx - 1) {
            Some(byte) if byte.is_ascii_whitespace() => idx -= 1,
            _ => break,
        }
    }
    match bytes.get(idx.wrapping_sub(1)) {
        Some(b'!') => {}
        _ => return (trimmed, false),
    }
    idx -= 1;
    while idx > 0 {
        match bytes.get(idx - 1) {
            Some(byte) if byte.is_ascii_whitespace() => idx -= 1,
            _ => break,
        }
    }
    match trimmed.get(..idx) {
        Some(head) => (head.trim_end(), true),
        None => (trimmed, false),
    }
}

/// Splits a value on top-level whitespace, keeping parenthesized
/// groups (e.g. `var()`, `calc()`) and quoted strings intact.
fn split_value_tokens(value: &str) -> Vec<String> {
    let mut tokens: Vec<String> = Vec::new();
    let mut current = String::new();
    let mut paren_depth: usize = 0;
    let mut quote: Option<char> = None;
    let mut escaped = false;
    for ch in value.chars() {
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
            c if c.is_whitespace() && paren_depth == 0 => {
                if !current.is_empty() {
                    tokens.push(current);
                    current = String::new();
                }
            }
            _ => current.push(ch),
        }
    }
    if !current.is_empty() {
        tokens.push(current);
    }
    tokens
}

/// Expands the `margin`/`padding` shorthands into longhands.
///
/// Token counts 1..=4 map to [top, right, bottom, left] per CSS rules.
/// An `!important` marker is reattached to every expanded value.
/// Any other count, and all other properties, pass through unchanged.
pub fn expand_declaration(decl: &Declaration) -> Vec<Declaration> {
    let property = decl.property.trim().to_ascii_lowercase();
    if property != "margin" && property != "padding" {
        return vec![decl.clone()];
    }
    let (value, important) = split_important(&decl.value);
    let tokens = split_value_tokens(value);
    if !(1..=4).contains(&tokens.len()) {
        return vec![decl.clone()];
    }
    let token = |index: usize| -> String {
        match tokens.get(index) {
            Some(text) => text.clone(),
            None => String::new(),
        }
    };
    let edges: [String; 4] = match tokens.len() {
        1 => {
            let only = token(0);
            [only.clone(), only.clone(), only.clone(), only]
        }
        2 => [token(0), token(1), token(0), token(1)],
        3 => [token(0), token(1), token(2), token(1)],
        _ => [token(0), token(1), token(2), token(3)],
    };
    let suffixes = ["top", "right", "bottom", "left"];
    let mut expanded: Vec<Declaration> = Vec::new();
    for (index, suffix) in suffixes.iter().enumerate() {
        let base_value = match edges.get(index) {
            Some(text) => text.clone(),
            None => String::new(),
        };
        let final_value = if important {
            format!("{base_value} !important")
        } else {
            base_value
        };
        expanded.push(Declaration {
            property: format!("{property}-{suffix}"),
            value: final_value,
        });
    }
    expanded
}

/// Parsed `border` shorthand pieces.
#[derive(Clone, Debug, PartialEq)]
pub struct BorderShorthand {
    /// Border width.
    pub width: LengthValue,
    /// Border style keyword (lower-cased).
    pub style: String,
    /// Border color.
    pub color: Color,
}

const BORDER_STYLES: [&str; 9] = [
    "none", "hidden", "dotted", "dashed", "solid", "double", "groove", "ridge", "inset",
];

/// Parses a `border` shorthand value (width/style/color in any order).
pub fn parse_border(value: &str) -> Result<BorderShorthand, CssError> {
    let invalid = || CssError::InvalidValue {
        property: "border",
        value: value.to_owned(),
    };
    let mut shorthand = BorderShorthand {
        width: LengthValue::Px(3.0),
        style: "none".to_owned(),
        color: Color::BLACK,
    };
    let tokens = split_value_tokens(value);
    if tokens.is_empty() {
        return Err(invalid());
    }
    for token in &tokens {
        let lowered = token.to_ascii_lowercase();
        if BORDER_STYLES.contains(&lowered.as_str()) {
            shorthand.style = lowered;
            continue;
        }
        match lowered.as_str() {
            "thin" => {
                shorthand.width = LengthValue::Px(1.0);
                continue;
            }
            "medium" => {
                shorthand.width = LengthValue::Px(3.0);
                continue;
            }
            "thick" => {
                shorthand.width = LengthValue::Px(5.0);
                continue;
            }
            _ => {}
        }
        if let Ok(length) = LengthValue::parse_length(token) {
            if length != LengthValue::Auto {
                shorthand.width = length;
                continue;
            }
        }
        if let Ok(color) = parse_color(token) {
            shorthand.color = color;
            continue;
        }
        return Err(invalid());
    }
    Ok(shorthand)
}

/// Parses an `opacity` value (number or percent), clamped to 0..=1.
pub fn parse_opacity(value: &str) -> Option<f32> {
    let token = value.trim();
    if let Some(percent) = token.strip_suffix('%') {
        let parsed: f32 = percent.trim().parse().ok()?;
        if !parsed.is_finite() {
            return None;
        }
        Some((parsed / 100.0).clamp(0.0, 1.0))
    } else {
        let parsed: f32 = token.parse().ok()?;
        if !parsed.is_finite() {
            return None;
        }
        Some(parsed.clamp(0.0, 1.0))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn color(input: &str) -> Option<Color> {
        parse_color(input).ok()
    }

    #[test]
    fn hex_color_forms() {
        assert_eq!(color("#f00"), Some(Color::from_rgba(255, 0, 0, 255)));
        assert_eq!(color("#f008"), Some(Color::from_rgba(255, 0, 0, 136)));
        assert_eq!(color("#ff0000"), Some(Color::from_rgba(255, 0, 0, 255)));
        assert_eq!(color("#ff000080"), Some(Color::from_rgba(255, 0, 0, 128)));
        assert_eq!(color("#0f8"), Some(Color::from_rgba(0, 255, 136, 255)));
        assert!(parse_color("#ff").is_err());
        assert!(parse_color("#gggggg").is_err());
        assert!(parse_color("#12345").is_err());
    }

    #[test]
    fn rgb_comma_syntax_and_clamping() {
        assert_eq!(
            color("rgb(255, 0, 128)"),
            Some(Color::from_rgba(255, 0, 128, 255))
        );
        assert_eq!(
            color("rgba(255, 0, 128, 0.5)"),
            Some(Color::from_rgba(255, 0, 128, 128))
        );
        assert_eq!(
            color("rgb(300, -5, 12)"),
            Some(Color::from_rgba(255, 0, 12, 255))
        );
        assert_eq!(color("rgba(0,0,0,2)"), Some(Color::from_rgba(0, 0, 0, 255)));
        assert_eq!(
            color("rgb(100%, 0%, 50%)"),
            Some(Color::from_rgba(255, 0, 128, 255))
        );
        assert!(parse_color("rgb(1, 2)").is_err());
        assert!(parse_color("rgb(a, b, c)").is_err());
    }

    #[test]
    fn rgb_space_syntax() {
        assert_eq!(
            color("rgb(255 0 128)"),
            Some(Color::from_rgba(255, 0, 128, 255))
        );
        assert_eq!(
            color("rgb(255 0 128 / 50%)"),
            Some(Color::from_rgba(255, 0, 128, 128))
        );
        assert_eq!(
            color("rgb(255 0 128 / 0.25)"),
            Some(Color::from_rgba(255, 0, 128, 64))
        );
        assert!(parse_color("rgb(255 0)").is_err());
    }

    #[test]
    fn named_colors_and_invalid() {
        assert_eq!(color("red"), Some(Color::from_rgba(255, 0, 0, 255)));
        assert_eq!(color("RED"), Some(Color::from_rgba(255, 0, 0, 255)));
        assert_eq!(color("green"), Some(Color::from_rgba(0, 128, 0, 255)));
        assert_eq!(color("lime"), Some(Color::from_rgba(0, 255, 0, 255)));
        assert_eq!(color("gray"), color("grey"));
        assert_eq!(color("aqua"), color("cyan"));
        assert_eq!(color("fuchsia"), color("magenta"));
        assert_eq!(color("skyblue"), Some(Color::from_rgba(135, 206, 235, 255)));
        assert_eq!(color("transparent"), Some(Color::TRANSPARENT));
        assert!(matches!(
            parse_color("currentcolor"),
            Err(CssError::InvalidValue {
                property: "color",
                ..
            })
        ));
        assert!(parse_color("inherit").is_err());
        assert!(parse_color("banana").is_err());
        assert!(matches!(
            parse_color("banana"),
            Err(CssError::InvalidValue {
                property: "color",
                value
            }) if value == "banana"
        ));
    }

    #[test]
    fn split_important_variants() {
        assert_eq!(split_important("red !important"), ("red", true));
        assert_eq!(split_important("red!important"), ("red", true));
        assert_eq!(split_important("red ! IMPORTANT"), ("red", true));
        assert_eq!(split_important("red !ImPoRtAnT "), ("red", true));
        assert_eq!(split_important("  red  "), ("red", false));
        assert_eq!(split_important("red important"), ("red important", false));
        assert_eq!(split_important("important"), ("important", false));
        assert_eq!(split_important(""), ("", false));
    }

    fn decl(property: &str, value: &str) -> Declaration {
        Declaration {
            property: property.to_owned(),
            value: value.to_owned(),
        }
    }

    #[test]
    fn expand_margin_counts() {
        let one = expand_declaration(&decl("margin", "1px"));
        assert_eq!(one.len(), 4);
        assert_eq!(
            one.first().map(|d| (d.property.as_str(), d.value.as_str())),
            Some(("margin-top", "1px"))
        );
        assert_eq!(
            one.get(3).map(|d| (d.property.as_str(), d.value.as_str())),
            Some(("margin-left", "1px"))
        );

        let two = expand_declaration(&decl("margin", "1px 2px"));
        let values: Vec<&str> = two.iter().map(|d| d.value.as_str()).collect();
        assert_eq!(values, vec!["1px", "2px", "1px", "2px"]);

        let three = expand_declaration(&decl("padding", "1px 2px 3px"));
        let values: Vec<&str> = three.iter().map(|d| d.value.as_str()).collect();
        assert_eq!(values, vec!["1px", "2px", "3px", "2px"]);
        let props: Vec<&str> = three.iter().map(|d| d.property.as_str()).collect();
        assert_eq!(
            props,
            vec![
                "padding-top",
                "padding-right",
                "padding-bottom",
                "padding-left"
            ]
        );

        let four = expand_declaration(&decl("margin", "1px 2px 3px 4px"));
        let values: Vec<&str> = four.iter().map(|d| d.value.as_str()).collect();
        assert_eq!(values, vec!["1px", "2px", "3px", "4px"]);
    }

    #[test]
    fn expand_invalid_and_important() {
        let five = decl("margin", "1px 2px 3px 4px 5px");
        assert_eq!(expand_declaration(&five), vec![five]);

        let important = expand_declaration(&decl("margin", "1px 2px !important"));
        let values: Vec<&str> = important.iter().map(|d| d.value.as_str()).collect();
        assert_eq!(
            values,
            vec![
                "1px !important",
                "2px !important",
                "1px !important",
                "2px !important"
            ]
        );

        let other = decl("color", "red");
        assert_eq!(expand_declaration(&other), vec![other]);

        let calc = expand_declaration(&decl("margin", "calc(1px + 2px) 4px"));
        let values: Vec<&str> = calc.iter().map(|d| d.value.as_str()).collect();
        assert_eq!(
            values,
            vec!["calc(1px + 2px)", "4px", "calc(1px + 2px)", "4px"]
        );
    }

    #[test]
    fn border_parsing() {
        let full = parse_border("2px solid red").ok();
        assert_eq!(
            full,
            Some(BorderShorthand {
                width: LengthValue::Px(2.0),
                style: "solid".to_owned(),
                color: Color::from_rgba(255, 0, 0, 255),
            })
        );
        let reordered = parse_border("red dashed 1em").ok();
        assert_eq!(
            reordered,
            Some(BorderShorthand {
                width: LengthValue::Em(1.0),
                style: "dashed".to_owned(),
                color: Color::from_rgba(255, 0, 0, 255),
            })
        );
        let style_only = parse_border("solid").ok();
        assert_eq!(
            style_only,
            Some(BorderShorthand {
                width: LengthValue::Px(3.0),
                style: "solid".to_owned(),
                color: Color::BLACK,
            })
        );
        assert!(parse_border("banana").is_err());
        assert!(matches!(
            parse_border("2px banana"),
            Err(CssError::InvalidValue {
                property: "border",
                ..
            })
        ));
    }

    #[test]
    fn opacity_parsing() {
        assert_eq!(parse_opacity("0.5"), Some(0.5));
        assert_eq!(parse_opacity("50%"), Some(0.5));
        assert_eq!(parse_opacity("2"), Some(1.0));
        assert_eq!(parse_opacity("150%"), Some(1.0));
        assert_eq!(parse_opacity("-0.5"), Some(0.0));
        assert_eq!(parse_opacity("banana"), None);
        assert_eq!(parse_opacity("inf"), None);
        assert_eq!(parse_opacity("NaN"), None);
    }
}

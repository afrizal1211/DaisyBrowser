//! CSS value parsing helpers: colors, `!important`, shorthand
//! expansion, the `border` shorthand, and opacity.

use std::collections::BTreeMap;

use browser_core::Color;

use crate::{BoxShadow, CssError, Declaration, GridTrack, LengthValue};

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
        if let Ok(length) = parse_length_or_calc(token) {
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

/// Maximum nesting depth accepted when expanding `var()` references.
pub const MAX_VAR_DEPTH: usize = 32;
/// Maximum expanded size of one `var()` substitution, in bytes.
const MAX_VAR_OUTPUT: usize = 64 * 1024;

fn starts_var_function(chars: &[char], pos: usize) -> bool {
    let boundary = pos == 0
        || !matches!(
            chars.get(pos - 1),
            Some(ch) if ch.is_alphanumeric() || *ch == '-' || *ch == '_'
        );
    if !boundary {
        return false;
    }
    let Some(&v) = chars.get(pos) else {
        return false;
    };
    let Some(&a) = chars.get(pos + 1) else {
        return false;
    };
    let Some(&r) = chars.get(pos + 2) else {
        return false;
    };
    let Some(&open) = chars.get(pos + 3) else {
        return false;
    };
    v.eq_ignore_ascii_case(&'v')
        && a.eq_ignore_ascii_case(&'a')
        && r.eq_ignore_ascii_case(&'r')
        && open == '('
}

/// Splits `var()` arguments at the first top-level comma.
fn split_var_arguments(inner: &str) -> (&str, Option<&str>) {
    let mut paren_depth: usize = 0;
    let mut quote: Option<char> = None;
    let mut escaped = false;
    for (index, ch) in inner.char_indices() {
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
                return (&inner[..index], Some(inner[index + 1..].trim()));
            }
            _ => {}
        }
    }
    (inner.trim(), None)
}

fn substitute_variables_inner(
    value: &str,
    custom: &BTreeMap<String, String>,
    depth: usize,
    visited: &mut Vec<String>,
) -> Option<String> {
    if depth > MAX_VAR_DEPTH {
        return None;
    }
    let chars: Vec<char> = value.chars().collect();
    let mut out = String::new();
    let mut pos: usize = 0;
    while let Some(&ch) = chars.get(pos) {
        if !starts_var_function(&chars, pos) {
            out.push(ch);
            if out.len() > MAX_VAR_OUTPUT {
                return None;
            }
            pos += 1;
            continue;
        }
        pos += 4;
        let start = pos;
        let mut paren_depth: usize = 1;
        let mut quote: Option<char> = None;
        let mut escaped = false;
        let mut end: Option<usize> = None;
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
                '(' => paren_depth = paren_depth.saturating_add(1),
                ')' => {
                    paren_depth = paren_depth.saturating_sub(1);
                    if paren_depth == 0 {
                        end = Some(pos - 1);
                        break;
                    }
                }
                _ => {}
            }
        }
        let end = end?;
        let inner: String = chars.get(start..end)?.iter().collect();
        let (name, fallback) = split_var_arguments(&inner);
        let name = name.trim();
        if !name.starts_with("--") || name.len() < 3 {
            return None;
        }
        if visited.iter().any(|seen| seen.as_str() == name) {
            return None;
        }
        let replacement = match custom.get(name) {
            Some(raw) => {
                visited.push(name.to_owned());
                let resolved = substitute_variables_inner(raw, custom, depth + 1, visited);
                visited.pop();
                resolved?
            }
            None => substitute_variables_inner(fallback?, custom, depth + 1, visited)?,
        };
        if out.len().saturating_add(replacement.len()) > MAX_VAR_OUTPUT {
            return None;
        }
        out.push_str(&replacement);
    }
    Some(out)
}

/// Replaces `var(--name, fallback)` references using `custom`.
///
/// Returns `None` for unknown names without a fallback, reference
/// cycles, nesting deeper than [`MAX_VAR_DEPTH`], or output larger than
/// the internal bound. Custom property names are case-sensitive.
#[must_use]
pub fn substitute_variables(value: &str, custom: &BTreeMap<String, String>) -> Option<String> {
    substitute_variables_inner(value, custom, 0, &mut Vec::new())
}

/// Maximum characters accepted inside a `calc()` expression.
pub const MAX_CALC_LENGTH: usize = 1024;
/// Maximum parenthesis depth accepted in `calc()`.
pub const MAX_CALC_DEPTH: usize = 32;

#[derive(Clone, Copy, Debug, PartialEq)]
enum CalcUnit {
    None,
    Px,
    Percent,
    Em,
    Rem,
    Vw,
    Vh,
}

#[derive(Clone, Copy, Debug)]
struct CalcValue {
    magnitude: f32,
    unit: CalcUnit,
}

struct CalcParser {
    chars: Vec<char>,
    pos: usize,
    depth: usize,
}

impl CalcParser {
    fn new(input: &str) -> Self {
        Self {
            chars: input.chars().collect(),
            pos: 0,
            depth: 0,
        }
    }

    fn peek(&self) -> Option<char> {
        self.chars.get(self.pos).copied()
    }

    fn skip_ws(&mut self) {
        while matches!(self.peek(), Some(ch) if ch.is_whitespace()) {
            self.pos += 1;
        }
    }

    fn parse_expression(&mut self) -> Option<CalcValue> {
        self.parse_sum()
    }

    fn parse_sum(&mut self) -> Option<CalcValue> {
        let mut left = self.parse_product()?;
        loop {
            self.skip_ws();
            match self.peek() {
                Some('+') => {
                    self.pos += 1;
                    let right = self.parse_product()?;
                    left = combine_add(left, right, false)?;
                }
                Some('-') => {
                    self.pos += 1;
                    let right = self.parse_product()?;
                    left = combine_add(left, right, true)?;
                }
                _ => break,
            }
        }
        Some(left)
    }

    fn parse_product(&mut self) -> Option<CalcValue> {
        let mut left = self.parse_factor()?;
        loop {
            self.skip_ws();
            match self.peek() {
                Some('*') => {
                    self.pos += 1;
                    let right = self.parse_factor()?;
                    left = combine_mul(left, right)?;
                }
                Some('/') => {
                    self.pos += 1;
                    let right = self.parse_factor()?;
                    left = combine_div(left, right)?;
                }
                _ => break,
            }
        }
        Some(left)
    }

    fn parse_factor(&mut self) -> Option<CalcValue> {
        self.skip_ws();
        match self.peek() {
            Some('(') => {
                if self.depth >= MAX_CALC_DEPTH {
                    return None;
                }
                self.pos += 1;
                self.depth += 1;
                let inner = self.parse_sum()?;
                self.skip_ws();
                if self.peek() != Some(')') {
                    return None;
                }
                self.pos += 1;
                self.depth -= 1;
                Some(inner)
            }
            Some('-') => {
                self.pos += 1;
                let value = self.parse_factor()?;
                Some(CalcValue {
                    magnitude: -value.magnitude,
                    unit: value.unit,
                })
            }
            Some('+') => {
                self.pos += 1;
                self.parse_factor()
            }
            _ => self.parse_number_with_unit(),
        }
    }

    fn parse_number_with_unit(&mut self) -> Option<CalcValue> {
        let start = self.pos;
        while matches!(self.peek(), Some(ch) if ch.is_ascii_digit() || ch == '.') {
            self.pos += 1;
        }
        if self.pos == start {
            return None;
        }
        let number: String = self.chars.get(start..self.pos)?.iter().collect();
        let magnitude: f32 = number.parse().ok()?;
        if !magnitude.is_finite() {
            return None;
        }
        let unit_start = self.pos;
        while matches!(self.peek(), Some(ch) if ch.is_ascii_alphabetic() || ch == '%') {
            self.pos += 1;
        }
        let unit_text: String = self
            .chars
            .get(unit_start..self.pos)?
            .iter()
            .collect::<String>()
            .to_ascii_lowercase();
        let unit = match unit_text.as_str() {
            "" => CalcUnit::None,
            "px" => CalcUnit::Px,
            "%" => CalcUnit::Percent,
            "em" => CalcUnit::Em,
            "rem" => CalcUnit::Rem,
            "vw" => CalcUnit::Vw,
            "vh" => CalcUnit::Vh,
            _ => return None,
        };
        Some(CalcValue { magnitude, unit })
    }
}

fn combine_add(left: CalcValue, right: CalcValue, subtract: bool) -> Option<CalcValue> {
    if left.unit != right.unit {
        return None;
    }
    let right_magnitude = if subtract {
        -right.magnitude
    } else {
        right.magnitude
    };
    Some(CalcValue {
        magnitude: left.magnitude + right_magnitude,
        unit: left.unit,
    })
}

fn combine_mul(left: CalcValue, right: CalcValue) -> Option<CalcValue> {
    let unit = match (left.unit, right.unit) {
        (CalcUnit::None, unit) | (unit, CalcUnit::None) => unit,
        _ => return None,
    };
    Some(CalcValue {
        magnitude: left.magnitude * right.magnitude,
        unit,
    })
}

fn combine_div(left: CalcValue, right: CalcValue) -> Option<CalcValue> {
    if right.magnitude == 0.0 {
        return None;
    }
    match (left.unit, right.unit) {
        (unit, CalcUnit::None) => Some(CalcValue {
            magnitude: left.magnitude / right.magnitude,
            unit,
        }),
        (a, b) if a == b => Some(CalcValue {
            magnitude: left.magnitude / right.magnitude,
            unit: CalcUnit::None,
        }),
        _ => None,
    }
}

/// Evaluates a `calc()` expression over lengths.
///
/// Supports `+ - * /` with parentheses and `px`, `%`, `em`, `rem`,
/// `vw`, `vh`. Returns `None` for mixed units that cannot be represented
/// by one [`LengthValue`], a unitless result, invalid syntax, input
/// longer than [`MAX_CALC_LENGTH`], or nesting deeper than
/// [`MAX_CALC_DEPTH`].
#[must_use]
pub fn parse_calc(input: &str) -> Option<LengthValue> {
    let trimmed = input.trim();
    let expression = if trimmed
        .get(..5)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("calc("))
    {
        let tail = trimmed.get(5..)?;
        tail.strip_suffix(')')?
    } else {
        trimmed
    };
    if expression.len() > MAX_CALC_LENGTH {
        return None;
    }
    let mut parser = CalcParser::new(expression);
    let value = parser.parse_expression()?;
    parser.skip_ws();
    if parser.peek().is_some() {
        return None;
    }
    if !value.magnitude.is_finite() {
        return None;
    }
    match value.unit {
        CalcUnit::Px => Some(LengthValue::Px(value.magnitude)),
        CalcUnit::Percent => Some(LengthValue::Percent(value.magnitude)),
        CalcUnit::Em => Some(LengthValue::Em(value.magnitude)),
        CalcUnit::Rem => Some(LengthValue::Rem(value.magnitude)),
        CalcUnit::Vw => Some(LengthValue::Vw(value.magnitude)),
        CalcUnit::Vh => Some(LengthValue::Vh(value.magnitude)),
        CalcUnit::None => None,
    }
}

/// Parses a length declaration value, accepting `calc(...)`.
///
/// # Errors
/// Returns [`CssError::InvalidValue`] for malformed tokens or a
/// `calc()` expression that does not reduce to one length unit.
pub fn parse_length_or_calc(value: &str) -> Result<LengthValue, CssError> {
    let trimmed = value.trim();
    let is_calc = trimmed
        .get(..4)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("calc"))
        && trimmed
            .get(4..)
            .is_some_and(|rest| rest.trim_start().starts_with('('));
    if is_calc {
        return parse_calc(trimmed).ok_or_else(|| CssError::InvalidValue {
            property: "length",
            value: value.to_owned(),
        });
    }
    LengthValue::parse_length(trimmed)
}

/// Expands a 1..=4 token value into `[top, right, bottom, left]` text.
pub fn expand_four_sides(value: &str) -> Option<[String; 4]> {
    let tokens = split_value_tokens(value);
    if tokens.is_empty() || tokens.len() > 4 {
        return None;
    }
    let pick = |index: usize| tokens.get(index).cloned().unwrap_or_default();
    let sides = match tokens.len() {
        1 => {
            let only = pick(0);
            [only.clone(), only.clone(), only.clone(), only]
        }
        2 => [pick(0), pick(1), pick(0), pick(1)],
        3 => [pick(0), pick(1), pick(2), pick(1)],
        _ => [pick(0), pick(1), pick(2), pick(3)],
    };
    Some(sides)
}

/// Expands `border-radius` into `[top-left, top-right, bottom-right,
/// bottom-left]`. The elliptical `/ vertical` part is parsed but ignored.
#[must_use]
pub fn parse_border_radius(value: &str) -> Option<[LengthValue; 4]> {
    let horizontal = match value.split_once('/') {
        Some((left, _right)) => left,
        None => value,
    };
    let tokens = split_value_tokens(horizontal);
    if tokens.is_empty() || tokens.len() > 4 {
        return None;
    }
    let mut parsed: Vec<LengthValue> = Vec::new();
    for token in &tokens {
        let length = parse_length_or_calc(token).ok()?;
        if length == LengthValue::Auto {
            return None;
        }
        parsed.push(length);
    }
    let pick = |index: usize| parsed.get(index).copied().unwrap_or(LengthValue::ZERO);
    let corners = match parsed.len() {
        1 => [pick(0); 4],
        2 => [pick(0), pick(1), pick(0), pick(1)],
        3 => [pick(0), pick(1), pick(2), pick(1)],
        _ => [pick(0), pick(1), pick(2), pick(3)],
    };
    Some(corners)
}

/// Parses a `grid-template-columns`/`grid-template-rows` track list
/// (Fase 8): whitespace-separated lengths, percentages, `fr` fractions
/// and `auto`. Bounded to `MAX_GRID_TRACKS` tracks. `none`, `repeat(...)` and
/// `minmax(...)` are unsupported and yield `None` (the declaration is
/// then ignored, matching the tolerant-parser policy).
#[must_use]
pub fn parse_grid_template(value: &str) -> Option<Vec<GridTrack>> {
    let trimmed = value.trim();
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("none") {
        return Some(Vec::new());
    }
    let tokens = split_value_tokens(trimmed);
    if tokens.is_empty() || tokens.len() > crate::MAX_GRID_TRACKS {
        return None;
    }
    let mut tracks = Vec::with_capacity(tokens.len());
    for token in &tokens {
        let lower = token.to_ascii_lowercase();
        if lower == "auto" {
            tracks.push(GridTrack::Auto);
        } else if let Some(fraction) = lower.strip_suffix("fr") {
            let flex: f32 = fraction.parse().ok()?;
            if !flex.is_finite() || flex <= 0.0 {
                return None;
            }
            tracks.push(GridTrack::Fr(flex));
        } else {
            let length = parse_length_or_calc(token).ok()?;
            if length == LengthValue::Auto {
                return None;
            }
            tracks.push(GridTrack::Length(length));
        }
    }
    Some(tracks)
}

fn split_top_level_commas(value: &str) -> Vec<&str> {
    let mut parts: Vec<&str> = Vec::new();
    let mut start: usize = 0;
    let mut paren_depth: usize = 0;
    let mut quote: Option<char> = None;
    let mut escaped = false;
    for (index, ch) in value.char_indices() {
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
                parts.push(&value[start..index]);
                start = index + 1;
            }
            _ => {}
        }
    }
    parts.push(&value[start..]);
    parts
}

/// Parses the first layer of a `box-shadow` value. `none`, an empty
/// value, or invalid input yields `None`.
#[must_use]
pub fn parse_box_shadow(value: &str) -> Option<BoxShadow> {
    let trimmed = value.trim();
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("none") {
        return None;
    }
    let layer = split_top_level_commas(trimmed).into_iter().next()?;
    let mut shadow = BoxShadow::default();
    let mut lengths: Vec<LengthValue> = Vec::new();
    let mut color: Option<Color> = None;
    for token in split_value_tokens(layer) {
        if token.eq_ignore_ascii_case("inset") {
            shadow.inset = true;
            continue;
        }
        if let Ok(parsed) = parse_length_or_calc(&token) {
            if parsed != LengthValue::Auto {
                lengths.push(parsed);
                continue;
            }
        }
        if let Ok(parsed) = parse_color(&token) {
            color = Some(parsed);
            continue;
        }
        return None;
    }
    if lengths.len() < 2 || lengths.len() > 4 {
        return None;
    }
    shadow.offset_x = *lengths.first()?;
    shadow.offset_y = *lengths.get(1)?;
    if let Some(blur) = lengths.get(2) {
        shadow.blur = *blur;
    }
    if let Some(spread) = lengths.get(3) {
        shadow.spread = *spread;
    }
    shadow.color = color.unwrap_or(Color::TRANSPARENT);
    Some(shadow)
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

    #[test]
    fn length_units_and_calc() {
        assert_eq!(
            parse_length_or_calc("2rem").ok(),
            Some(LengthValue::Rem(2.0))
        );
        assert_eq!(parse_length_or_calc("2em").ok(), Some(LengthValue::Em(2.0)));
        assert_eq!(
            parse_length_or_calc("10vw").ok(),
            Some(LengthValue::Vw(10.0))
        );
        assert_eq!(
            parse_length_or_calc("10vh").ok(),
            Some(LengthValue::Vh(10.0))
        );
        assert_eq!(
            parse_length_or_calc("calc(2 * 5px)").ok(),
            Some(LengthValue::Px(10.0))
        );
        assert_eq!(
            parse_length_or_calc("calc((10px + 2px) / 3)").ok(),
            Some(LengthValue::Px(4.0))
        );
        assert_eq!(
            parse_length_or_calc("calc(50% + 25%)").ok(),
            Some(LengthValue::Percent(75.0))
        );
        assert_eq!(
            parse_length_or_calc("calc(1rem + 2rem)").ok(),
            Some(LengthValue::Rem(3.0))
        );
        assert_eq!(
            parse_length_or_calc("calc(2 * 3em)").ok(),
            Some(LengthValue::Em(6.0))
        );
        assert_eq!(
            parse_length_or_calc("calc(10vw / 2)").ok(),
            Some(LengthValue::Vw(5.0))
        );
        assert_eq!(
            parse_length_or_calc("calc(10vh - 2vh)").ok(),
            Some(LengthValue::Vh(8.0))
        );
        assert_eq!(parse_calc("10px"), Some(LengthValue::Px(10.0)));
        // Mixed units cannot collapse into one LengthValue.
        assert!(parse_length_or_calc("calc(100% - 20px)").is_err());
        assert!(parse_length_or_calc("calc(2em + 1rem)").is_err());
        assert!(parse_length_or_calc("calc(1px / 0)").is_err());
        assert!(parse_length_or_calc("calc(calc(1px))").is_err());
        assert!(parse_length_or_calc("calc(1px +)").is_err());
        assert!(parse_length_or_calc("banana").is_err());
    }

    #[test]
    fn calc_bounds() {
        let deep = format!(
            "calc({}1px{})",
            "(".repeat(MAX_CALC_DEPTH + 1),
            ")".repeat(MAX_CALC_DEPTH + 1)
        );
        assert_eq!(parse_calc(&deep), None);
        let shallow = format!("calc({}1px{})", "(".repeat(5), ")".repeat(5));
        assert_eq!(parse_calc(&shallow), Some(LengthValue::Px(1.0)));
        let long = format!("calc({}1px)", "1px + ".repeat(MAX_CALC_LENGTH));
        assert_eq!(parse_calc(&long), None);
    }

    fn custom(entries: &[(&str, &str)]) -> std::collections::BTreeMap<String, String> {
        entries
            .iter()
            .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
            .collect()
    }

    #[test]
    fn variable_substitution() {
        let vars = custom(&[
            ("--main", "red"),
            ("--pad", "4px"),
            ("--nested", "var(--pad)"),
        ]);
        assert_eq!(
            substitute_variables("var(--main)", &vars),
            Some("red".to_owned())
        );
        assert_eq!(
            substitute_variables("1px solid var(--main)", &vars),
            Some("1px solid red".to_owned())
        );
        assert_eq!(
            substitute_variables("var(--nested)", &vars),
            Some("4px".to_owned())
        );
        assert_eq!(
            substitute_variables("var(--missing, 2px)", &vars),
            Some("2px".to_owned())
        );
        assert_eq!(substitute_variables("var(--missing)", &vars), None);
        assert_eq!(
            substitute_variables("var(--missing, var(--pad))", &vars),
            Some("4px".to_owned())
        );
        // Custom property names are case-sensitive.
        assert_eq!(substitute_variables("var(--Main)", &vars), None);
        // Only the var() function is expanded.
        assert_eq!(
            substitute_variables("myvar(--main)", &vars),
            Some("myvar(--main)".to_owned())
        );
    }

    #[test]
    fn variable_cycles_and_depth_are_bounded() {
        let cycle = custom(&[("--a", "var(--b)"), ("--b", "var(--a)")]);
        assert_eq!(substitute_variables("var(--a)", &cycle), None);
        let mut chain = std::collections::BTreeMap::new();
        for index in 0..=(MAX_VAR_DEPTH + 5) {
            chain.insert(format!("--v{index}"), format!("var(--v{})", index + 1));
        }
        chain.insert(format!("--v{}", MAX_VAR_DEPTH + 6), "1px".to_owned());
        assert_eq!(substitute_variables("var(--v0)", &chain), None);
        let mut short = std::collections::BTreeMap::new();
        for index in 0..5 {
            short.insert(format!("--s{index}"), format!("var(--s{})", index + 1));
        }
        short.insert("--s5".to_owned(), "2px".to_owned());
        assert_eq!(
            substitute_variables("var(--s0)", &short),
            Some("2px".to_owned())
        );
    }

    #[test]
    fn border_radius_and_shadow_parsing() {
        assert_eq!(parse_border_radius("4px"), Some([LengthValue::Px(4.0); 4]));
        assert_eq!(
            parse_border_radius("4px 8px"),
            Some([
                LengthValue::Px(4.0),
                LengthValue::Px(8.0),
                LengthValue::Px(4.0),
                LengthValue::Px(8.0)
            ])
        );
        assert_eq!(
            parse_border_radius("1px 2px 3px"),
            Some([
                LengthValue::Px(1.0),
                LengthValue::Px(2.0),
                LengthValue::Px(3.0),
                LengthValue::Px(2.0)
            ])
        );
        assert_eq!(
            parse_border_radius("10% / 20%"),
            Some([LengthValue::Percent(10.0); 4])
        );
        assert_eq!(parse_border_radius("1px 2px 3px 4px 5px"), None);
        assert_eq!(parse_border_radius("auto"), None);

        assert_eq!(
            parse_box_shadow("1px 2px 3px 4px black inset"),
            Some(BoxShadow {
                offset_x: LengthValue::Px(1.0),
                offset_y: LengthValue::Px(2.0),
                blur: LengthValue::Px(3.0),
                spread: LengthValue::Px(4.0),
                color: Color::from_rgba(0, 0, 0, 255),
                inset: true,
            })
        );
        assert_eq!(
            parse_box_shadow("2px 3px red"),
            Some(BoxShadow {
                offset_x: LengthValue::Px(2.0),
                offset_y: LengthValue::Px(3.0),
                blur: LengthValue::ZERO,
                spread: LengthValue::ZERO,
                color: Color::from_rgba(255, 0, 0, 255),
                inset: false,
            })
        );
        assert_eq!(parse_box_shadow("none"), None);
        assert_eq!(parse_box_shadow("1px"), None);
        assert_eq!(parse_box_shadow("1px 2px banana"), None);
        assert_eq!(
            parse_box_shadow("1px 1px red, 5px 5px blue").map(|shadow| shadow.offset_x),
            Some(LengthValue::Px(1.0))
        );
    }
}

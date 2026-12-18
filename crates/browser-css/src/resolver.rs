//! Cascade style resolver.
//!
//! Rank order (low to high): user-agent normal, author normal, user
//! normal, inline author normal, author `!important`, user
//! `!important`, inline author `!important`, user-agent `!important`.
//! Within a rank, higher specificity wins, then later source order wins.
//!
//! Custom properties (`--name`) cascade per element, inherit down the
//! tree during `resolve_tree`, and are expanded in `var()` references
//! before a value is applied. `ComputedStyle` carries no
//! custom-property map, so single-element resolution sees only the
//! element's own custom properties.

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use browser_core::{Color, DomTree, NodeId, NodeKind};

use crate::{
    AlignItems, BoxSizing, ComputedStyle, Cursor, Display, ElementSignature, FlexDirection,
    FontWeight, JustifyContent, JustifyItems, LengthValue, MediaContext, Overflow, Position,
    Specificity, StyleMap, StyleOrigin, StyleResolver, Stylesheet, SvgPaint, TextAlign,
    TextDecoration, Visibility, WhiteSpace,
};

const MAX_CACHED_SELECTORS: usize = 4096;
/// Rough selector-matching work allowed for one `resolve_tree` call.
const MATCH_WORK_BUDGET: usize = 2_000_000_000;
/// Wall-clock ceiling for one `resolve_tree` cascade, a hard backstop.
const MATCH_TIME_BUDGET: Duration = Duration::from_millis(1000);

#[derive(Clone, Copy)]
struct MatchBudget<'a> {
    budget: &'a std::cell::Cell<usize>,
    started: Instant,
    /// Inherited custom properties for `var()` expansion.
    custom: &'a BTreeMap<String, String>,
}

/// Shared empty custom-property map for resolutions without a parent.
static EMPTY_CUSTOM: BTreeMap<String, String> = BTreeMap::new();

/// Parses an SVG `fill`/`stroke` paint value for rasterization.
fn parse_svg_paint(value: &str) -> Option<SvgPaint> {
    let trimmed = value.trim();
    if trimmed.eq_ignore_ascii_case("currentcolor") {
        return Some(SvgPaint::CurrentColor);
    }
    if trimmed.eq_ignore_ascii_case("none") {
        return Some(SvgPaint::None);
    }
    crate::value::parse_color(trimmed).ok().map(SvgPaint::Color)
}

/// Extracts the first `url(...)` contents (unquoted) from a value.
fn extract_url(value: &str) -> Option<String> {
    let lower = value.to_ascii_lowercase();
    let start = lower.find("url(")? + 4;
    let rest = &value[start..];
    let close = rest.find(')')?;
    let inner = rest[..close].trim();
    let inner = inner
        .strip_prefix('"')
        .and_then(|s| s.strip_suffix('"'))
        .or_else(|| inner.strip_prefix('\'').and_then(|s| s.strip_suffix('\'')))
        .unwrap_or(inner);
    let inner = inner.trim();
    if inner.is_empty() {
        None
    } else {
        Some(inner.to_owned())
    }
}

fn parse_background_size(value: &str) -> crate::BackgroundSize {
    match value.trim().to_ascii_lowercase().as_str() {
        "cover" => crate::BackgroundSize::Cover,
        "contain" => crate::BackgroundSize::Contain,
        _ => crate::BackgroundSize::Auto,
    }
}

fn parse_position_component(token: &str) -> Option<crate::BackgroundPosition> {
    let lower = token.trim().to_ascii_lowercase();
    Some(match lower.as_str() {
        "left" | "top" => crate::BackgroundPosition::Percent(0.0),
        "center" => crate::BackgroundPosition::Percent(50.0),
        "right" | "bottom" => crate::BackgroundPosition::Percent(100.0),
        _ => {
            if let Some(pct) = lower.strip_suffix('%') {
                crate::BackgroundPosition::Percent(pct.trim().parse().ok()?)
            } else if let Ok(parsed) = crate::value::parse_length_or_calc(token) {
                match parsed {
                    crate::LengthValue::Px(px) => crate::BackgroundPosition::Length(px),
                    crate::LengthValue::Percent(pct) => crate::BackgroundPosition::Percent(pct),
                    _ => return None,
                }
            } else {
                return None;
            }
        }
    })
}

fn parse_background_position(
    value: &str,
) -> (crate::BackgroundPosition, crate::BackgroundPosition) {
    use crate::BackgroundPosition::Percent;
    let tokens: Vec<&str> = value.split_whitespace().collect();
    let parsed: Vec<crate::BackgroundPosition> = tokens
        .iter()
        .filter_map(|t| parse_position_component(t))
        .collect();
    match parsed.as_slice() {
        [x] => (*x, Percent(50.0)),
        [x, y, ..] => (*x, *y),
        _ => (Percent(0.0), Percent(0.0)),
    }
}

fn parse_background_image_value(value: &str) -> Option<crate::BackgroundImage> {
    if value.trim().eq_ignore_ascii_case("none") {
        return None;
    }
    Some(crate::BackgroundImage {
        url: extract_url(value)?,
        size: crate::BackgroundSize::Auto,
        pos_x: crate::BackgroundPosition::Percent(0.0),
        pos_y: crate::BackgroundPosition::Percent(0.0),
    })
}

/// Parses a `background` shorthand into its (single) image layer:
/// finds `url(...)`, then reads position/size tokens around it
/// (`50%/contain`, bare `contain`, position keywords/percentages).
/// Repeat/color tokens are ignored here (color handled by caller).
fn parse_background_shorthand(value: &str) -> Option<crate::BackgroundImage> {
    let url = extract_url(value)?;
    let lower = value.to_ascii_lowercase();
    let url_start = lower.find("url(")?;
    let after = &value[url_start..];
    let rest = after.split_once(')')?.1;
    let mut image = crate::BackgroundImage {
        url,
        size: crate::BackgroundSize::Auto,
        pos_x: crate::BackgroundPosition::Percent(0.0),
        pos_y: crate::BackgroundPosition::Percent(0.0),
    };
    let mut position_tokens: Vec<String> = Vec::new();
    for token in rest.split_whitespace() {
        if let Some((pos, size)) = token.split_once('/') {
            if !pos.is_empty() {
                position_tokens.push(pos.to_owned());
            }
            image.size = parse_background_size(size);
        } else if token.eq_ignore_ascii_case("contain") || token.eq_ignore_ascii_case("cover") {
            image.size = parse_background_size(token);
        } else if parse_position_component(token).is_some() {
            position_tokens.push(token.to_owned());
        }
    }
    if !position_tokens.is_empty() {
        let (x, y) = parse_background_position(&position_tokens.join(" "));
        image.pos_x = x;
        image.pos_y = y;
    }
    Some(image)
}

fn contains_var_function(value: &str) -> bool {
    value
        .as_bytes()
        .windows(4)
        .any(|window| window.eq_ignore_ascii_case(b"var("))
}

/// Cascade rank for one declaration; higher wins.
///
/// Normal order: user agent (0), author (1), user (2), inline author (3).
/// Important order: author (4), user (5), inline author (6), user agent (7).
/// UserCSS therefore beats page rules while inline author declarations
/// stay on top, matching the Phase 12 contract.
fn cascade_rank(origin: StyleOrigin, important: bool, inline: bool) -> u8 {
    if inline {
        return if important { 6 } else { 3 };
    }
    match (origin, important) {
        (StyleOrigin::UserAgent, false) => 0,
        (StyleOrigin::Author, false) => 1,
        (StyleOrigin::User, false) => 2,
        (StyleOrigin::Author, true) => 4,
        (StyleOrigin::User, true) => 5,
        (StyleOrigin::UserAgent, true) => 7,
    }
}

/// Standard cascade resolver.
#[derive(Default)]
pub struct CascadeResolver {
    selector_cache: std::sync::Mutex<
        std::collections::BTreeMap<String, std::sync::Arc<crate::selector::ComplexSelector>>,
    >,
    rejected_selectors: std::sync::Mutex<std::collections::BTreeSet<String>>,
}

impl std::fmt::Debug for CascadeResolver {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CascadeResolver").finish_non_exhaustive()
    }
}

impl CascadeResolver {
    /// Creates a resolver.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            selector_cache: std::sync::Mutex::new(std::collections::BTreeMap::new()),
            rejected_selectors: std::sync::Mutex::new(std::collections::BTreeSet::new()),
        }
    }

    fn cached_complex(
        &self,
        selector: &str,
    ) -> Option<std::sync::Arc<crate::selector::ComplexSelector>> {
        let mut cache = match self.selector_cache.lock() {
            Ok(cache) => cache,
            Err(_) => return None,
        };
        if let Some(complex) = cache.get(selector) {
            return Some(std::sync::Arc::clone(complex));
        }
        if let Ok(rejected) = self.rejected_selectors.lock() {
            if rejected.contains(selector) {
                return None;
            }
        }
        let Some(parsed) = crate::selector::parse_complex(selector) else {
            if let Ok(mut rejected) = self.rejected_selectors.lock() {
                if rejected.len() >= MAX_CACHED_SELECTORS {
                    rejected.clear();
                }
                rejected.insert(selector.to_owned());
            }
            return None;
        };
        let complex = std::sync::Arc::new(parsed);
        if cache.len() >= MAX_CACHED_SELECTORS {
            cache.clear();
        }
        cache.insert(selector.to_owned(), std::sync::Arc::clone(&complex));
        Some(complex)
    }

    fn apply_ua_defaults(style: &mut ComputedStyle, element: &ElementSignature) {
        let tag = &element.tag;
        let lowered = tag.trim().to_ascii_lowercase();
        let tag = lowered.as_str();
        if matches!(
            tag,
            "html"
                | "body"
                | "div"
                | "p"
                | "section"
                | "article"
                | "aside"
                | "header"
                | "footer"
                | "nav"
                | "main"
                | "ul"
                | "ol"
                | "li"
                | "table"
                | "form"
                | "fieldset"
                | "blockquote"
                | "pre"
                | "figure"
                | "h1"
                | "h2"
                | "h3"
                | "h4"
                | "h5"
                | "h6"
        ) {
            style.display = Display::Block;
        }
        if matches!(
            tag,
            "head" | "title" | "meta" | "link" | "style" | "script" | "base" | "noscript"
        ) {
            style.display = Display::None;
        }
        match tag {
            "h1" => {
                style.font_size = LengthValue::Px(32.0);
                style.font_weight = FontWeight::Bold;
            }
            "h2" => {
                style.font_size = LengthValue::Px(24.0);
                style.font_weight = FontWeight::Bold;
            }
            "h3" => {
                style.font_size = LengthValue::Px(19.0);
                style.font_weight = FontWeight::Bold;
            }
            "h4" => {
                style.font_size = LengthValue::Px(16.0);
                style.font_weight = FontWeight::Bold;
            }
            "h5" => {
                style.font_size = LengthValue::Px(13.0);
                style.font_weight = FontWeight::Bold;
            }
            "h6" => {
                style.font_size = LengthValue::Px(11.0);
                style.font_weight = FontWeight::Bold;
            }
            "strong" | "b" => {
                style.font_weight = FontWeight::Bold;
            }
            "ruby" => {
                style.display = Display::Inline;
                style.text_align = TextAlign::Center;
            }
            "rt" => {
                style.display = Display::Inline;
                style.font_size = LengthValue::Em(0.5);
                style.text_align = TextAlign::Center;
                style.white_space = WhiteSpace::Nowrap;
            }
            "rp" => {
                // Fallback parentheses are hidden when ruby is supported.
                style.display = Display::None;
            }
            _ => {}
        }
        if tag == "body" {
            style.margin = [LengthValue::Px(8.0); 4];
        }
        if tag == "a" {
            style.color = Color::from_rgba(0, 0, 238, 255);
        }
        // UA rule: `[hidden]` is display:none (author display wins
        // because the cascade runs after these defaults).
        if element.attributes.contains_key("hidden") {
            style.display = Display::None;
        }
    }

    fn apply_property(style: &mut ComputedStyle, property: &str, value: &str) {
        let lowered = property.trim().to_ascii_lowercase();
        match lowered.as_str() {
            "display" => {
                if let Ok(parsed) = Display::parse_keyword(value) {
                    style.display = parsed;
                }
            }
            "position" => {
                if let Ok(parsed) = Position::parse_keyword(value) {
                    style.position = parsed;
                }
            }
            "flex-direction" => {
                if let Ok(parsed) = FlexDirection::parse_keyword(value) {
                    style.flex_direction = parsed;
                }
            }
            "justify-content" => {
                if let Ok(parsed) = JustifyContent::parse_keyword(value) {
                    style.justify_content = parsed;
                }
            }
            "align-items" => {
                if let Ok(parsed) = AlignItems::parse_keyword(value) {
                    style.align_items = parsed;
                }
            }
            "justify-items" => {
                if let Ok(parsed) = JustifyItems::parse_keyword(value) {
                    style.justify_items = parsed;
                }
            }
            "box-sizing" => {
                if let Ok(parsed) = BoxSizing::parse_keyword(value) {
                    style.box_sizing = parsed;
                }
            }
            "text-align" => {
                if let Ok(parsed) = TextAlign::parse_keyword(value) {
                    style.text_align = parsed;
                }
            }
            "visibility" => {
                if let Ok(parsed) = Visibility::parse_keyword(value) {
                    style.visibility = parsed;
                }
            }
            "font-weight" => {
                if let Ok(parsed) = FontWeight::parse_weight(value) {
                    style.font_weight = parsed;
                }
            }
            "width" => {
                if let Ok(parsed) = crate::value::parse_length_or_calc(value) {
                    style.width = parsed;
                }
            }
            "height" => {
                if let Ok(parsed) = crate::value::parse_length_or_calc(value) {
                    style.height = parsed;
                }
            }
            "top" => {
                if let Ok(parsed) = crate::value::parse_length_or_calc(value) {
                    style.top = parsed;
                }
            }
            "right" => {
                if let Ok(parsed) = crate::value::parse_length_or_calc(value) {
                    style.right = parsed;
                }
            }
            "bottom" => {
                if let Ok(parsed) = crate::value::parse_length_or_calc(value) {
                    style.bottom = parsed;
                }
            }
            "left" => {
                if let Ok(parsed) = crate::value::parse_length_or_calc(value) {
                    style.left = parsed;
                }
            }
            // Logical properties map to physical edges assuming LTR
            // direction (the engine has no direction/writing-mode
            // support yet): inline-start is left, inline-end is right.
            "inset-inline-start" => {
                if let Ok(parsed) = crate::value::parse_length_or_calc(value) {
                    style.left = parsed;
                }
            }
            "inset-inline-end" => {
                if let Ok(parsed) = crate::value::parse_length_or_calc(value) {
                    style.right = parsed;
                }
            }
            "font-size" => {
                if let Ok(parsed) = crate::value::parse_length_or_calc(value) {
                    style.font_size = parsed;
                }
            }
            "margin-top" => {
                if let Ok(parsed) = crate::value::parse_length_or_calc(value) {
                    style.margin[0] = parsed;
                }
            }
            "margin-right" => {
                if let Ok(parsed) = crate::value::parse_length_or_calc(value) {
                    style.margin[1] = parsed;
                }
            }
            "margin-bottom" => {
                if let Ok(parsed) = crate::value::parse_length_or_calc(value) {
                    style.margin[2] = parsed;
                }
            }
            "margin-left" => {
                if let Ok(parsed) = crate::value::parse_length_or_calc(value) {
                    style.margin[3] = parsed;
                }
            }
            "margin-inline-start" => {
                if let Ok(parsed) = crate::value::parse_length_or_calc(value) {
                    style.margin[3] = parsed;
                }
            }
            "margin-inline-end" => {
                if let Ok(parsed) = crate::value::parse_length_or_calc(value) {
                    style.margin[1] = parsed;
                }
            }
            "padding-top" => {
                if let Ok(parsed) = crate::value::parse_length_or_calc(value) {
                    style.padding[0] = parsed;
                }
            }
            "padding-right" => {
                if let Ok(parsed) = crate::value::parse_length_or_calc(value) {
                    style.padding[1] = parsed;
                }
            }
            "padding-bottom" => {
                if let Ok(parsed) = crate::value::parse_length_or_calc(value) {
                    style.padding[2] = parsed;
                }
            }
            "padding-left" => {
                if let Ok(parsed) = crate::value::parse_length_or_calc(value) {
                    style.padding[3] = parsed;
                }
            }
            "padding-inline-start" => {
                if let Ok(parsed) = crate::value::parse_length_or_calc(value) {
                    style.padding[3] = parsed;
                }
            }
            "padding-inline-end" => {
                if let Ok(parsed) = crate::value::parse_length_or_calc(value) {
                    style.padding[1] = parsed;
                }
            }
            "color" => {
                if let Ok(parsed) = crate::value::parse_color(value) {
                    style.color = parsed;
                }
            }
            "background-image" => {
                style.box_declared = true;
                style.background_image = parse_background_image_value(value);
            }
            "background-size" => {
                if let Some(image) = &mut style.background_image {
                    image.size = parse_background_size(value);
                }
            }
            "background-position" => {
                if let Some(image) = &mut style.background_image {
                    let (x, y) = parse_background_position(value);
                    image.pos_x = x;
                    image.pos_y = y;
                }
            }
            "background" => {
                style.box_declared = true;
                // Shorthand: take the first token that parses as a
                // color (whole-value `rgb()` forms included).
                let parsed = crate::value::parse_color(value).ok().or_else(|| {
                    value
                        .split_whitespace()
                        .find_map(|token| crate::value::parse_color(token).ok())
                });
                if let Some(color) = parsed {
                    style.background_color = color;
                }
                // Shorthand resets the image layer, then applies
                // any url()/position/size tokens it carries.
                style.background_image = parse_background_shorthand(value);
            }
            "background-color" => {
                style.box_declared = true;
                if let Ok(parsed) = crate::value::parse_color(value) {
                    style.background_color = parsed;
                }
            }
            "opacity" => {
                if let Some(parsed) = crate::value::parse_opacity(value) {
                    style.opacity = parsed;
                }
            }
            "fill" | "stroke" => {
                let paint = parse_svg_paint(value);
                if let Some(paint) = paint {
                    if lowered == "fill" {
                        style.svg_fill = Some(paint);
                    } else {
                        style.svg_stroke = Some(paint);
                    }
                }
            }
            "border" => {
                style.box_declared = true;
                if let Ok(parsed) = crate::value::parse_border(value) {
                    let width = if parsed.style == "none" || parsed.style == "hidden" {
                        LengthValue::ZERO
                    } else {
                        parsed.width
                    };
                    style.border_width = width;
                    style.border_color = parsed.color;
                    style.border_width_sides = [width; 4];
                    style.border_color_sides = [parsed.color; 4];
                }
            }
            "gap" | "row-gap" | "column-gap" => {
                if let Ok(parsed) = crate::value::parse_length_or_calc(value) {
                    style.gap = parsed;
                }
            }
            "flex-grow" => {
                if let Ok(parsed) = value.trim().parse::<f32>() {
                    if parsed.is_finite() && parsed >= 0.0 {
                        style.flex_grow = parsed;
                    }
                }
            }
            "flex-shrink" => {
                if let Ok(parsed) = value.trim().parse::<f32>() {
                    if parsed.is_finite() && parsed >= 0.0 {
                        style.flex_shrink = parsed;
                    }
                }
            }
            "flex-basis" => {
                if value.trim().eq_ignore_ascii_case("auto") {
                    style.flex_basis = LengthValue::Auto;
                } else if let Ok(parsed) = crate::value::parse_length_or_calc(value) {
                    style.flex_basis = parsed;
                }
            }
            "flex" => {
                fn flex_number(token: &str) -> Option<f32> {
                    token
                        .parse::<f32>()
                        .ok()
                        .filter(|parsed| parsed.is_finite() && *parsed >= 0.0)
                }
                fn flex_basis_of(token: &str) -> Option<LengthValue> {
                    if token.eq_ignore_ascii_case("auto") {
                        Some(LengthValue::Auto)
                    } else {
                        crate::value::parse_length_or_calc(token).ok()
                    }
                }
                let tokens: Vec<&str> = value.split_whitespace().collect();
                match tokens.as_slice() {
                    ["none"] => {
                        style.flex_grow = 0.0;
                        style.flex_shrink = 0.0;
                        style.flex_basis = LengthValue::Auto;
                    }
                    ["auto"] => {
                        style.flex_grow = 1.0;
                        style.flex_shrink = 1.0;
                        style.flex_basis = LengthValue::Auto;
                    }
                    ["initial"] => {
                        style.flex_grow = 0.0;
                        style.flex_shrink = 1.0;
                        style.flex_basis = LengthValue::Auto;
                    }
                    [one] => {
                        if let Some(grow) = flex_number(one) {
                            style.flex_grow = grow;
                            style.flex_shrink = 1.0;
                            style.flex_basis = LengthValue::Percent(0.0);
                        } else if let Some(basis) = flex_basis_of(one) {
                            style.flex_grow = 1.0;
                            style.flex_shrink = 1.0;
                            style.flex_basis = basis;
                        }
                    }
                    [grow, second] => {
                        if let Some(grow) = flex_number(grow) {
                            if let Some(shrink) = flex_number(second) {
                                style.flex_grow = grow;
                                style.flex_shrink = shrink;
                                style.flex_basis = LengthValue::Percent(0.0);
                            } else if let Some(basis) = flex_basis_of(second) {
                                style.flex_grow = grow;
                                style.flex_shrink = 1.0;
                                style.flex_basis = basis;
                            }
                        }
                    }
                    [grow, shrink, basis] => {
                        if let (Some(grow), Some(shrink), Some(basis)) =
                            (flex_number(grow), flex_number(shrink), flex_basis_of(basis))
                        {
                            style.flex_grow = grow;
                            style.flex_shrink = shrink;
                            style.flex_basis = basis;
                        }
                    }
                    _ => {}
                }
            }
            "min-width" => {
                if let Ok(parsed) = crate::value::parse_length_or_calc(value) {
                    style.min_width = parsed;
                }
            }
            "max-width" => {
                if let Ok(parsed) = crate::value::parse_length_or_calc(value) {
                    style.max_width = parsed;
                }
            }
            "min-height" => {
                if let Ok(parsed) = crate::value::parse_length_or_calc(value) {
                    style.min_height = parsed;
                }
            }
            "max-height" => {
                if let Ok(parsed) = crate::value::parse_length_or_calc(value) {
                    style.max_height = parsed;
                }
            }
            "overflow" => {
                // Two-value syntax keeps the first parseable keyword;
                // ComputedStyle stores one overflow value for both axes.
                for token in value.split_whitespace() {
                    if let Ok(parsed) = Overflow::parse_keyword(token) {
                        style.overflow = parsed;
                        style.overflow_hidden = parsed == Overflow::Hidden;
                        break;
                    }
                }
            }
            "overflow-x" | "overflow-y" => {
                for token in value.split_whitespace() {
                    if let Ok(parsed) = Overflow::parse_keyword(token) {
                        style.overflow_hidden = parsed == Overflow::Hidden;
                        if parsed == Overflow::Hidden {
                            style.overflow = Overflow::Hidden;
                        }
                        break;
                    }
                }
            }
            "z-index" => {
                let token = value.trim();
                if token.eq_ignore_ascii_case("auto") {
                    style.z_index = 0;
                } else if let Ok(parsed) = token.parse::<i32>() {
                    style.z_index = parsed;
                }
            }
            "border-width" => {
                if let Some(sides) = crate::value::expand_four_sides(value) {
                    for (slot, text) in style.border_width_sides.iter_mut().zip(sides.iter()) {
                        if let Ok(parsed) = crate::value::parse_length_or_calc(text) {
                            *slot = parsed;
                        }
                    }
                    style.border_width = style.border_width_sides[0];
                }
            }
            "border-color" => {
                if let Some(sides) = crate::value::expand_four_sides(value) {
                    for (slot, text) in style.border_color_sides.iter_mut().zip(sides.iter()) {
                        if let Ok(parsed) = crate::value::parse_color(text) {
                            *slot = parsed;
                        }
                    }
                    style.border_color = style.border_color_sides[0];
                }
            }
            "border-top-width" => {
                if let Ok(parsed) = crate::value::parse_length_or_calc(value) {
                    style.border_width_sides[0] = parsed;
                }
            }
            "border-right-width" => {
                if let Ok(parsed) = crate::value::parse_length_or_calc(value) {
                    style.border_width_sides[1] = parsed;
                }
            }
            "border-bottom-width" => {
                if let Ok(parsed) = crate::value::parse_length_or_calc(value) {
                    style.border_width_sides[2] = parsed;
                }
            }
            "border-left-width" => {
                if let Ok(parsed) = crate::value::parse_length_or_calc(value) {
                    style.border_width_sides[3] = parsed;
                }
            }
            "border-top-color" => {
                if let Ok(parsed) = crate::value::parse_color(value) {
                    style.border_color_sides[0] = parsed;
                }
            }
            "border-right-color" => {
                if let Ok(parsed) = crate::value::parse_color(value) {
                    style.border_color_sides[1] = parsed;
                }
            }
            "border-bottom-color" => {
                if let Ok(parsed) = crate::value::parse_color(value) {
                    style.border_color_sides[2] = parsed;
                }
            }
            "border-left-color" => {
                if let Ok(parsed) = crate::value::parse_color(value) {
                    style.border_color_sides[3] = parsed;
                }
            }
            "border-top" | "border-right" | "border-bottom" | "border-left" => {
                if let Ok(parsed) = crate::value::parse_border(value) {
                    let index = match lowered.as_str() {
                        "border-top" => 0,
                        "border-right" => 1,
                        "border-bottom" => 2,
                        _ => 3,
                    };
                    let width = if parsed.style == "none" || parsed.style == "hidden" {
                        LengthValue::ZERO
                    } else {
                        parsed.width
                    };
                    style.border_width_sides[index] = width;
                    style.border_color_sides[index] = parsed.color;
                }
            }
            "border-radius" => {
                if let Some(corners) = crate::value::parse_border_radius(value) {
                    style.border_radius = corners;
                }
            }
            "border-top-left-radius" => {
                if let Some(corners) = crate::value::parse_border_radius(value) {
                    style.border_radius[0] = corners[0];
                }
            }
            "border-top-right-radius" => {
                if let Some(corners) = crate::value::parse_border_radius(value) {
                    style.border_radius[1] = corners[0];
                }
            }
            "border-bottom-right-radius" => {
                if let Some(corners) = crate::value::parse_border_radius(value) {
                    style.border_radius[2] = corners[0];
                }
            }
            "border-bottom-left-radius" => {
                if let Some(corners) = crate::value::parse_border_radius(value) {
                    style.border_radius[3] = corners[0];
                }
            }
            "box-shadow" => {
                if value.trim().eq_ignore_ascii_case("none") {
                    style.box_shadow = None;
                } else if let Some(parsed) = crate::value::parse_box_shadow(value) {
                    style.box_shadow = Some(parsed);
                }
            }
            "grid-template-columns" => {
                if let Some(tracks) = crate::value::parse_grid_template(value) {
                    let count = tracks.len().min(crate::MAX_GRID_TRACKS);
                    let mut slots = [crate::GridTrack::Auto; crate::MAX_GRID_TRACKS];
                    for (slot, track) in slots.iter_mut().zip(tracks.iter().take(count)) {
                        *slot = *track;
                    }
                    style.grid_template_columns = slots;
                    style.grid_template_column_count = u8::try_from(count).unwrap_or(u8::MAX);
                }
            }
            "grid-template-rows" => {
                if let Some(tracks) = crate::value::parse_grid_template(value) {
                    let count = tracks.len().min(crate::MAX_GRID_TRACKS);
                    let mut slots = [crate::GridTrack::Auto; crate::MAX_GRID_TRACKS];
                    for (slot, track) in slots.iter_mut().zip(tracks.iter().take(count)) {
                        *slot = *track;
                    }
                    style.grid_template_rows = slots;
                    style.grid_template_row_count = u8::try_from(count).unwrap_or(u8::MAX);
                }
            }
            "text-decoration" | "text-decoration-line" => {
                for token in value.split_whitespace() {
                    if let Ok(parsed) = TextDecoration::parse_keyword(token) {
                        style.text_decoration = parsed;
                        break;
                    }
                }
            }
            "cursor" => {
                for token in value.split_whitespace() {
                    if let Ok(parsed) = Cursor::parse_keyword(token) {
                        style.cursor = parsed;
                    }
                }
            }
            "white-space" => {
                if let Ok(parsed) = WhiteSpace::parse_keyword(value) {
                    style.white_space = parsed;
                }
            }
            _ => {}
        }
    }

    fn apply_cascade(
        &self,
        style: &mut ComputedStyle,
        element: &ElementSignature,
        ancestors: &[ElementSignature],
        stylesheets: &[Stylesheet],
        ctx: &MediaContext,
        budget: MatchBudget<'_>,
    ) -> BTreeMap<String, String> {
        let MatchBudget {
            budget,
            started,
            custom: inherited_custom,
        } = budget;
        struct Candidate {
            rank: u8,
            specificity: Specificity,
            order: u32,
            sequence: u32,
            property: String,
            value: String,
        }

        let mut candidates: Vec<Candidate> = Vec::new();
        let mut sequence: u32 = 0;
        let mut counter: u32 = 0;
        let mut evaluations = 0usize;
        if started.elapsed() >= MATCH_TIME_BUDGET {
            return inherited_custom.clone();
        }
        for sheet in stylesheets {
            for rule in sheet.rules() {
                evaluations = evaluations.saturating_add(1);
                if evaluations.is_multiple_of(4096) && started.elapsed() >= MATCH_TIME_BUDGET {
                    return inherited_custom.clone();
                }
                if budget.get() == 0 {
                    break;
                }
                let rule_order = counter;
                counter = counter.saturating_add(1);
                if !rule.media.matches(ctx) {
                    continue;
                }
                let complex = if rule.selector.contains(',') {
                    None
                } else {
                    self.cached_complex(&rule.selector)
                };
                let simple_count = match &complex {
                    Some(complex) => complex.simple_count(),
                    None => (rule.selector.len() / 2).clamp(1, 512),
                };
                let signature_size = element
                    .classes
                    .len()
                    .min(256)
                    .saturating_add(element.attributes.len())
                    .saturating_add(1);
                let match_cost = simple_count
                    .max(1)
                    .saturating_mul(ancestors.len().saturating_add(1))
                    .saturating_mul(signature_size)
                    .max(1);
                if budget.get() < match_cost {
                    break;
                }
                budget.set(budget.get() - match_cost);
                let matched = match complex {
                    Some(complex) => crate::selector::matches_complex(&complex, element, ancestors),
                    None => crate::selector::matches_selector(&rule.selector, element, ancestors),
                };
                if !matched {
                    continue;
                }
                let declaration_cost = rule.declarations.iter().fold(0usize, |total, decl| {
                    let value_cost = if contains_var_function(&decl.value) {
                        32 * 64 * 1024
                    } else {
                        decl.value.len()
                    };
                    total
                        .saturating_add(decl.property.len())
                        .saturating_add(value_cost)
                        .saturating_add(8)
                });
                if budget.get() < declaration_cost {
                    break;
                }
                budget.set(budget.get() - declaration_cost);
                let mut expansions = 0usize;
                for declaration in &rule.declarations {
                    for expanded in crate::value::expand_declaration(declaration) {
                        expansions = expansions.saturating_add(1);
                        if expansions.is_multiple_of(256) && started.elapsed() >= MATCH_TIME_BUDGET
                        {
                            return inherited_custom.clone();
                        }
                        let (value, important) = crate::value::split_important(&expanded.value);
                        candidates.push(Candidate {
                            rank: cascade_rank(sheet.origin(), important, false),
                            specificity: rule.specificity,
                            order: rule_order,
                            sequence,
                            property: expanded.property.clone(),
                            value: value.to_owned(),
                        });
                        sequence = sequence.saturating_add(1);
                    }
                }
            }
        }
        for declaration in &element.inline_declarations {
            for expanded in crate::value::expand_declaration(declaration) {
                let (value, important) = crate::value::split_important(&expanded.value);
                candidates.push(Candidate {
                    rank: cascade_rank(StyleOrigin::Author, important, true),
                    specificity: Specificity::new(0, 0, 0),
                    order: counter,
                    sequence,
                    property: expanded.property.clone(),
                    value: value.to_owned(),
                });
                sequence = sequence.saturating_add(1);
            }
        }
        candidates.sort_by(|left, right| {
            left.rank
                .cmp(&right.rank)
                .then_with(|| left.specificity.cmp(&right.specificity))
                .then_with(|| left.order.cmp(&right.order))
                .then_with(|| left.sequence.cmp(&right.sequence))
        });
        // Custom properties cascade like normal declarations but are
        // kept out of ComputedStyle: they are expanded into var()
        // references below. BTreeMap keeps expansion deterministic.
        let mut custom: BTreeMap<String, String> = inherited_custom.clone();
        for candidate in &candidates {
            if candidate.property.starts_with("--") {
                custom.insert(candidate.property.clone(), candidate.value.clone());
            }
        }
        let mut substitutions = 0usize;
        for candidate in &candidates {
            substitutions = substitutions.saturating_add(1);
            if substitutions.is_multiple_of(64) && started.elapsed() >= MATCH_TIME_BUDGET {
                return custom;
            }
            if candidate.property.starts_with("--") {
                continue;
            }
            let value = match crate::value::substitute_variables(&candidate.value, &custom) {
                Some(value) => value,
                None => continue,
            };
            if candidate.property.starts_with("border-") {
                style.box_declared = true;
            }
            Self::apply_property(style, &candidate.property, &value);
        }
        custom
    }

    /// Resolves an element with explicit ancestors (root..parent).
    pub fn resolve_with_ancestors(
        &self,
        element: &ElementSignature,
        ancestors: &[ElementSignature],
        stylesheets: &[Stylesheet],
        ctx: &MediaContext,
    ) -> ComputedStyle {
        let mut style = ComputedStyle::default();
        Self::apply_ua_defaults(&mut style, element);
        let _custom = self.apply_cascade(
            &mut style,
            element,
            ancestors,
            stylesheets,
            ctx,
            MatchBudget {
                budget: &std::cell::Cell::new(usize::MAX),
                started: Instant::now(),
                custom: &EMPTY_CUSTOM,
            },
        );
        style
    }

    /// Resolves an element, first inheriting `color`, `font-size`,
    /// `font-weight`, and `text-align` from the parent's computed style.
    /// UA defaults are applied after inheritance, then the cascade.
    pub fn resolve_inheriting(
        &self,
        element: &ElementSignature,
        ancestors: &[ElementSignature],
        parent: Option<&ComputedStyle>,
        stylesheets: &[Stylesheet],
        ctx: &MediaContext,
    ) -> ComputedStyle {
        self.resolve_inheriting_budget(
            element,
            ancestors,
            parent,
            stylesheets,
            ctx,
            MatchBudget {
                budget: &std::cell::Cell::new(usize::MAX),
                started: Instant::now(),
                custom: &EMPTY_CUSTOM,
            },
        )
        .0
    }

    fn resolve_inheriting_budget(
        &self,
        element: &ElementSignature,
        ancestors: &[ElementSignature],
        parent: Option<&ComputedStyle>,
        stylesheets: &[Stylesheet],
        ctx: &MediaContext,
        budget: MatchBudget<'_>,
    ) -> (ComputedStyle, BTreeMap<String, String>) {
        let mut style = ComputedStyle::default();
        if let Some(parent_style) = parent {
            style.color = parent_style.color;
            style.font_size = parent_style.font_size;
            style.font_weight = parent_style.font_weight;
            style.text_align = parent_style.text_align;
            style.visibility = parent_style.visibility;
        }
        Self::apply_ua_defaults(&mut style, element);
        let custom = self.apply_cascade(&mut style, element, ancestors, stylesheets, ctx, budget);
        (style, custom)
    }

    /// Resolves computed styles for every element node in `dom`.
    ///
    /// `DomTree` exposes no tag/attribute access, so element data is
    /// supplied by the `signature_of` callback. Non-element nodes are
    /// traversed through with unchanged ancestors and parent style.
    /// Traversal stops silently beyond depth 1024.
    pub fn resolve_tree(
        &self,
        dom: &dyn DomTree,
        signature_of: &dyn Fn(NodeId) -> Option<ElementSignature>,
        stylesheets: &[Stylesheet],
        ctx: &MediaContext,
    ) -> StyleMap {
        struct Walk<'a> {
            resolver: &'a CascadeResolver,
            dom: &'a dyn DomTree,
            signature_of: &'a dyn Fn(NodeId) -> Option<ElementSignature>,
            stylesheets: &'a [Stylesheet],
            ctx: &'a MediaContext,
            budget: MatchBudget<'a>,
        }

        impl Walk<'_> {
            fn visit(
                &self,
                node: NodeId,
                path: &mut Vec<ElementSignature>,
                parent: Option<&ComputedStyle>,
                parent_custom: &BTreeMap<String, String>,
                map: &mut StyleMap,
                depth: usize,
            ) {
                if depth > 1024 {
                    return;
                }
                match self.dom.node_kind(node) {
                    Some(NodeKind::Element) => {
                        let signature = (self.signature_of)(node).unwrap_or_default();
                        let node_budget = MatchBudget {
                            custom: parent_custom,
                            ..self.budget
                        };
                        let (computed, custom) = self.resolver.resolve_inheriting_budget(
                            &signature,
                            path.as_slice(),
                            parent,
                            self.stylesheets,
                            self.ctx,
                            node_budget,
                        );
                        map.insert(node, computed.clone());
                        path.push(signature);
                        for child in self.dom.child_ids(node) {
                            self.visit(
                                child,
                                path,
                                Some(&computed),
                                &custom,
                                map,
                                depth.saturating_add(1),
                            );
                        }
                        path.pop();
                    }
                    _ => {
                        for child in self.dom.child_ids(node) {
                            self.visit(
                                child,
                                path,
                                parent,
                                parent_custom,
                                map,
                                depth.saturating_add(1),
                            );
                        }
                    }
                }
            }
        }

        let budget = std::cell::Cell::new(MATCH_WORK_BUDGET);
        let started = Instant::now();
        let walk = Walk {
            resolver: self,
            dom,
            signature_of,
            stylesheets,
            ctx,
            budget: MatchBudget {
                budget: &budget,
                started,
                custom: &EMPTY_CUSTOM,
            },
        };
        let mut map = StyleMap::new();
        let mut path = Vec::new();
        walk.visit(
            dom.root_id(),
            &mut path,
            None,
            &BTreeMap::new(),
            &mut map,
            0,
        );
        map
    }
}

impl StyleResolver for CascadeResolver {
    fn resolve(
        &self,
        element: &ElementSignature,
        stylesheets: &[Stylesheet],
        ctx: &MediaContext,
    ) -> ComputedStyle {
        self.resolve_with_ancestors(element, &[], stylesheets, ctx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        CssParser, Declaration, LengthValue, MediaCondition, StandardCssParser, StyleRule,
    };
    use browser_core::{NodeKind, ResourceLimits, Url};
    use std::collections::BTreeMap;

    struct MockNode {
        kind: NodeKind,
        parent: Option<NodeId>,
        children: Vec<NodeId>,
        tag: String,
        id: Option<String>,
        classes: Vec<String>,
        attributes: BTreeMap<String, String>,
        inline_style_text: String,
        text: String,
    }

    struct MockDom {
        root: NodeId,
        nodes: BTreeMap<NodeId, MockNode>,
    }

    impl MockDom {
        fn signature(&self, id: NodeId) -> Option<ElementSignature> {
            let node = self.nodes.get(&id)?;
            if node.kind != NodeKind::Element {
                return None;
            }
            let inline_declarations = match self.nodes.get(&id) {
                Some(found) if !found.inline_style_text.is_empty() => StandardCssParser::new()
                    .parse_declarations(&found.inline_style_text)
                    .unwrap_or_default(),
                _ => Vec::new(),
            };
            Some(ElementSignature {
                tag: node.tag.clone(),
                id: node.id.clone(),
                classes: node.classes.clone(),
                attributes: node.attributes.clone(),
                inline_declarations,
                ..ElementSignature::default()
            })
        }
    }

    impl DomTree for MockDom {
        fn root_id(&self) -> NodeId {
            self.root
        }

        fn node_kind(&self, node: NodeId) -> Option<NodeKind> {
            self.nodes.get(&node).map(|found| found.kind)
        }

        fn parent_id(&self, node: NodeId) -> Option<NodeId> {
            self.nodes.get(&node).and_then(|found| found.parent)
        }

        fn child_ids(&self, node: NodeId) -> Vec<NodeId> {
            match self.nodes.get(&node) {
                Some(found) => found.children.clone(),
                None => Vec::new(),
            }
        }

        fn text_content(&self, node: NodeId) -> Option<String> {
            self.nodes.get(&node).map(|found| found.text.clone())
        }

        fn document_url(&self) -> Option<Url> {
            None
        }
    }

    fn nid(value: u64) -> NodeId {
        NodeId::new(value)
    }

    fn element_node(
        dom: &mut BTreeMap<NodeId, MockNode>,
        id: u64,
        parent: Option<u64>,
        tag: &str,
        elem_id: Option<&str>,
        classes: &[&str],
        inline_style: &str,
    ) {
        let node_id = nid(id);
        if let Some(parent_id) = parent {
            let parent_node = nid(parent_id);
            if let Some(found) = dom.get_mut(&parent_node) {
                found.children.push(node_id);
            }
        }
        let mut attributes = BTreeMap::new();
        if !inline_style.is_empty() {
            attributes.insert("style".to_owned(), inline_style.to_owned());
        }
        dom.insert(
            node_id,
            MockNode {
                kind: NodeKind::Element,
                parent: parent.map(nid),
                children: Vec::new(),
                tag: tag.to_owned(),
                id: elem_id.map(str::to_owned),
                classes: classes.iter().map(|c| (*c).to_owned()).collect(),
                attributes,
                inline_style_text: inline_style.to_owned(),
                text: String::new(),
            },
        );
    }

    /// html(1) > body(2) > div#main.wrap(3) > p.intro(4, inline) + span(5 in div)
    fn sample_dom() -> MockDom {
        let mut nodes: BTreeMap<NodeId, MockNode> = BTreeMap::new();
        nodes.insert(
            nid(0),
            MockNode {
                kind: NodeKind::Document,
                parent: None,
                children: Vec::new(),
                tag: String::new(),
                id: None,
                classes: Vec::new(),
                attributes: BTreeMap::new(),
                inline_style_text: String::new(),
                text: String::new(),
            },
        );
        element_node(&mut nodes, 1, Some(0), "html", None, &[], "");
        element_node(&mut nodes, 2, Some(1), "body", None, &[], "");
        element_node(&mut nodes, 3, Some(2), "div", Some("main"), &["wrap"], "");
        element_node(
            &mut nodes,
            4,
            Some(3),
            "p",
            None,
            &["intro"],
            "color: rgb(1, 2, 3)",
        );
        element_node(&mut nodes, 5, Some(3), "span", None, &[], "");
        MockDom {
            root: nid(0),
            nodes,
        }
    }

    fn parse(css: &str) -> Stylesheet {
        StandardCssParser::new()
            .parse(css, &ResourceLimits::default())
            .unwrap_or_default()
    }

    fn resolve_sample(css: &str, ctx: &MediaContext) -> (MockDom, StyleMap) {
        let dom = sample_dom();
        let sheets = vec![parse(css)];
        let resolver = CascadeResolver::new();
        let map = resolver.resolve_tree(&dom, &|id: NodeId| dom.signature(id), &sheets, ctx);
        (dom, map)
    }

    fn color_of(map: &StyleMap, id: u64) -> Option<Color> {
        map.get(&nid(id)).map(|style| style.color)
    }

    #[test]
    fn specificity_beats_class_and_tag() {
        let ctx = MediaContext::new(800.0, 600.0);
        // Remove p's inline style so author rules decide the color.
        let mut dom = sample_dom();
        if let Some(node) = dom.nodes.get_mut(&nid(4)) {
            node.inline_style_text = String::new();
            node.attributes.remove("style");
        }
        let sheets = vec![parse(
            "p { color: red } .intro { color: green } #main p { color: blue }",
        )];
        let resolver = CascadeResolver::new();
        let map = resolver.resolve_tree(&dom, &|id: NodeId| dom.signature(id), &sheets, &ctx);
        assert_eq!(color_of(&map, 4), Some(Color::from_rgba(0, 0, 255, 255)));
    }

    #[test]
    fn source_order_tie_later_wins() {
        let ctx = MediaContext::new(800.0, 600.0);
        let mut dom = sample_dom();
        if let Some(node) = dom.nodes.get_mut(&nid(4)) {
            node.inline_style_text = String::new();
            node.attributes.remove("style");
        }
        let sheets = vec![parse(".intro { color: red } .intro { color: blue }")];
        let resolver = CascadeResolver::new();
        let map = resolver.resolve_tree(&dom, &|id: NodeId| dom.signature(id), &sheets, &ctx);
        assert_eq!(color_of(&map, 4), Some(Color::from_rgba(0, 0, 255, 255)));
    }

    #[test]
    fn author_important_beats_inline_normal() {
        let ctx = MediaContext::new(800.0, 600.0);
        let (_dom, map) = resolve_sample(".intro { color: purple !important }", &ctx);
        assert_eq!(color_of(&map, 4), Some(Color::from_rgba(128, 0, 128, 255)));
    }

    #[test]
    fn inline_normal_beats_author_id_rule() {
        let ctx = MediaContext::new(800.0, 600.0);
        let dom = sample_dom();
        // Inline rank (1) beats author normal rank (0), even for #id rules.
        let sheets = vec![parse("#main p { color: blue }")];
        let resolver = CascadeResolver::new();
        let map = resolver.resolve_tree(&dom, &|id: NodeId| dom.signature(id), &sheets, &ctx);
        assert_eq!(color_of(&map, 4), Some(Color::from_rgba(1, 2, 3, 255)));
    }

    #[test]
    fn justify_items_parses_and_is_not_inherited() {
        let ctx = MediaContext::new(800.0, 600.0);
        let (_dom, map) = resolve_sample("#main { display: grid; justify-items: center }", &ctx);
        assert_eq!(
            map.get(&nid(3)).map(|style| style.justify_items),
            Some(JustifyItems::Center)
        );
        // Children keep the initial value; justify-items never inherits.
        assert_eq!(
            map.get(&nid(5)).map(|style| style.justify_items),
            Some(JustifyItems::Stretch)
        );
    }

    #[test]
    fn flex_shorthand_sets_grow_shrink_basis() {
        let ctx = MediaContext::new(800.0, 600.0);
        let (_dom, map) = resolve_sample("#main { flex: 1 }", &ctx);
        let style = map.get(&nid(3)).expect("div style");
        assert_eq!((style.flex_grow, style.flex_shrink), (1.0, 1.0));
        assert_eq!(style.flex_basis, LengthValue::Percent(0.0));

        let (_dom, map) = resolve_sample("#main { flex: 0 0 auto }", &ctx);
        let style = map.get(&nid(3)).expect("div style");
        assert_eq!((style.flex_grow, style.flex_shrink), (0.0, 0.0));
        assert_eq!(style.flex_basis, LengthValue::Auto);

        let (_dom, map) = resolve_sample("#main { flex: 100% }", &ctx);
        let style = map.get(&nid(3)).expect("div style");
        assert_eq!((style.flex_grow, style.flex_shrink), (1.0, 1.0));
        assert_eq!(style.flex_basis, LengthValue::Percent(100.0));

        let (_dom, map) = resolve_sample("#main { flex: 2 30px }", &ctx);
        let style = map.get(&nid(3)).expect("div style");
        assert_eq!(style.flex_grow, 2.0);
        assert_eq!(style.flex_basis, LengthValue::Px(30.0));

        let (_dom, map) = resolve_sample("#main { flex-basis: 50% }", &ctx);
        let style = map.get(&nid(3)).expect("div style");
        assert_eq!(style.flex_basis, LengthValue::Percent(50.0));
    }

    #[test]
    fn inheritance_flows_to_span_but_not_display() {
        let ctx = MediaContext::new(800.0, 600.0);
        let (_dom, map) = resolve_sample(
            "#main { color: orange; font-size: 20px; text-align: center }",
            &ctx,
        );
        let span = map.get(&nid(5));
        assert_eq!(
            span.map(|style| style.color),
            Some(Color::from_rgba(255, 165, 0, 255))
        );
        assert_eq!(
            span.map(|style| style.font_size),
            Some(LengthValue::Px(20.0))
        );
        assert_eq!(span.map(|style| style.text_align), Some(TextAlign::Center));
        assert_eq!(span.map(|style| style.display), Some(Display::Inline));
        // div itself is block via UA defaults.
        assert_eq!(
            map.get(&nid(3)).map(|style| style.display),
            Some(Display::Block)
        );
    }

    #[test]
    fn media_conditions_gate_rules() {
        let css = "@media (min-width: 700px) { #main { color: red } } \
                   @media (prefers-color-scheme: dark) { #main { background-color: blue } }";
        let wide_dark = MediaContext {
            prefers_dark: true,
            ..MediaContext::new(800.0, 600.0)
        };
        let (_dom, map) = resolve_sample(css, &wide_dark);
        assert_eq!(color_of(&map, 3), Some(Color::from_rgba(255, 0, 0, 255)));
        assert_eq!(
            map.get(&nid(3)).map(|style| style.background_color),
            Some(Color::from_rgba(0, 0, 255, 255))
        );

        let narrow_light = MediaContext::new(500.0, 600.0);
        let (_dom2, map2) = resolve_sample(css, &narrow_light);
        assert_eq!(color_of(&map2, 3), Some(Color::BLACK));
        assert_eq!(
            map2.get(&nid(3)).map(|style| style.background_color),
            Some(Color::TRANSPARENT)
        );
    }

    #[test]
    fn malformed_css_yields_ua_defaults() {
        let ctx = MediaContext::new(800.0, 600.0);
        let (_dom, map) = resolve_sample("}{{{ color: ; bogus; p { color: red", &ctx);
        assert_eq!(
            map.get(&nid(3)).map(|style| style.display),
            Some(Display::Block)
        );
        assert_eq!(
            map.get(&nid(1)).map(|style| style.display),
            Some(Display::Block)
        );
        assert_eq!(
            map.get(&nid(2)).map(|style| style.margin),
            Some([LengthValue::Px(8.0); 4])
        );
    }

    #[test]
    fn margin_shorthand_expands() {
        let ctx = MediaContext::new(800.0, 600.0);
        let (_dom, map) = resolve_sample("p { margin: 1px 2px }", &ctx);
        assert_eq!(
            map.get(&nid(4)).map(|style| style.margin),
            Some([
                LengthValue::Px(1.0),
                LengthValue::Px(2.0),
                LengthValue::Px(1.0),
                LengthValue::Px(2.0)
            ])
        );
    }

    #[test]
    fn cached_selector_resolution_is_stable() {
        let ctx = MediaContext::new(800.0, 600.0);
        let mut dom = sample_dom();
        if let Some(node) = dom.nodes.get_mut(&nid(4)) {
            node.inline_style_text = String::new();
            node.attributes.remove("style");
        }
        let sheets = vec![parse(
            "p { color: red } .intro { color: green } #main p { color: blue }",
        )];
        let resolver = CascadeResolver::new();
        let first = resolver.resolve_tree(&dom, &|id: NodeId| dom.signature(id), &sheets, &ctx);
        let cached_len = match resolver.selector_cache.lock() {
            Ok(cache) => cache.len(),
            Err(_) => 0,
        };
        assert!(cached_len > 0);
        let second = resolver.resolve_tree(&dom, &|id: NodeId| dom.signature(id), &sheets, &ctx);
        assert_eq!(first, second);
        assert_eq!(color_of(&second, 4), Some(Color::from_rgba(0, 0, 255, 255)));
    }

    #[test]
    fn malformed_selector_rule_never_matches() {
        let ctx = MediaContext::new(800.0, 600.0);
        let mut dom = sample_dom();
        if let Some(node) = dom.nodes.get_mut(&nid(4)) {
            node.inline_style_text = String::new();
            node.attributes.remove("style");
        }
        let sheets = vec![Stylesheet::new(
            vec![StyleRule {
                selector: "p >".to_owned(),
                specificity: Specificity::new(0, 0, 1),
                declarations: vec![Declaration {
                    property: "color".to_owned(),
                    value: "red".to_owned(),
                }],
                media: MediaCondition::All,
                order: 0,
            }],
            None,
        )];
        let resolver = CascadeResolver::new();
        let first = resolver.resolve_tree(&dom, &|id: NodeId| dom.signature(id), &sheets, &ctx);
        assert_eq!(color_of(&first, 4), Some(Color::BLACK));
        let second = resolver.resolve_tree(&dom, &|id: NodeId| dom.signature(id), &sheets, &ctx);
        assert_eq!(color_of(&second, 4), Some(Color::BLACK));
        assert_eq!(first, second);
        let malformed_cached = match resolver.selector_cache.lock() {
            Ok(cache) => cache.contains_key("p >"),
            Err(_) => false,
        };
        assert!(!malformed_cached);
    }

    fn resolve_style(css: &str) -> ComputedStyle {
        let element = ElementSignature {
            tag: "div".to_owned(),
            ..ElementSignature::default()
        };
        let sheets = vec![parse(css)];
        CascadeResolver::new().resolve_with_ancestors(
            &element,
            &[],
            &sheets,
            &MediaContext::new(800.0, 600.0),
        )
    }

    #[test]
    fn fase8_properties_apply() {
        let style = resolve_style(
            "div { display: grid; overflow: hidden; z-index: 7; \
             text-decoration: underline; cursor: pointer; white-space: pre-wrap }",
        );
        assert_eq!(style.display, Display::Grid);
        assert_eq!(style.overflow, Overflow::Hidden);
        assert!(style.overflow_hidden);
        assert_eq!(style.z_index, 7);
        assert_eq!(style.text_decoration, TextDecoration::Underline);
        assert_eq!(style.cursor, Cursor::Pointer);
        assert_eq!(style.white_space, WhiteSpace::PreWrap);
    }

    #[test]
    fn border_sides_radius_and_shadow_apply() {
        let style = resolve_style(
            "div { border: 2px solid red; border-left-width: 5px; \
             border-top-color: blue; border-radius: 4px 8px; \
             box-shadow: 1px 2px 3px 4px black }",
        );
        assert_eq!(
            style.border_width_sides,
            [
                LengthValue::Px(2.0),
                LengthValue::Px(2.0),
                LengthValue::Px(2.0),
                LengthValue::Px(5.0)
            ]
        );
        assert_eq!(
            style.border_color_sides,
            [
                Color::from_rgba(0, 0, 255, 255),
                Color::from_rgba(255, 0, 0, 255),
                Color::from_rgba(255, 0, 0, 255),
                Color::from_rgba(255, 0, 0, 255)
            ]
        );
        assert_eq!(
            style.border_radius,
            [
                LengthValue::Px(4.0),
                LengthValue::Px(8.0),
                LengthValue::Px(4.0),
                LengthValue::Px(8.0)
            ]
        );
        assert_eq!(
            style.box_shadow,
            Some(crate::BoxShadow {
                offset_x: LengthValue::Px(1.0),
                offset_y: LengthValue::Px(2.0),
                blur: LengthValue::Px(3.0),
                spread: LengthValue::Px(4.0),
                color: Color::from_rgba(0, 0, 0, 255),
                inset: false,
            })
        );
    }

    #[test]
    fn background_shorthand_extracts_image_layer() {
        let ctx = MediaContext::new(800.0, 600.0);
        let (_dom, map) = resolve_sample(
            "#main { background: url(/img/icon.png) 50% / contain no-repeat #123456 }",
            &ctx,
        );
        let style = map.get(&nid(3)).expect("div style");
        let image = style.background_image.as_ref().expect("background image");
        assert_eq!(image.url, "/img/icon.png");
        assert_eq!(image.size, crate::BackgroundSize::Contain);
        assert_eq!(image.pos_x, crate::BackgroundPosition::Percent(50.0));
        assert_eq!(
            style.background_color,
            Color::from_rgba(0x12, 0x34, 0x56, 255)
        );
        assert!(style.box_declared);

        let (_dom, map) = resolve_sample(
            "#main { background-image: url(/a.png); background-position: right bottom }",
            &ctx,
        );
        let image = map
            .get(&nid(3))
            .and_then(|style| style.background_image.as_ref())
            .expect("longhand image");
        assert_eq!(image.url, "/a.png");
        assert_eq!(image.pos_x, crate::BackgroundPosition::Percent(100.0));
        assert_eq!(image.pos_y, crate::BackgroundPosition::Percent(100.0));
    }

    #[test]
    fn custom_properties_inherit_from_root_and_background_shorthand() {
        let ctx = MediaContext::new(800.0, 600.0);
        let (_dom, map) = resolve_sample(
            "html { --tone: rgb(7, 8, 9); --bg: #22242a } \
             span { color: var(--tone); background: var(--bg) }",
            &ctx,
        );
        let span = map.get(&nid(5)).expect("span style");
        assert_eq!(span.color, Color::from_rgba(7, 8, 9, 255));
        assert_eq!(
            span.background_color,
            Color::from_rgba(0x22, 0x24, 0x2a, 255)
        );

        // A nearer ancestor's custom property wins for its subtree.
        let (_dom, map) = resolve_sample(
            "html { --tone: rgb(7, 8, 9) } div { --tone: rgb(1, 1, 1) } \
             span { color: var(--tone) }",
            &ctx,
        );
        assert_eq!(
            map.get(&nid(5)).map(|style| style.color),
            Some(Color::from_rgba(1, 1, 1, 255))
        );
    }

    #[test]
    fn custom_properties_expand_in_values() {
        let style = resolve_style(
            "div { --base: 4px; --double: calc(var(--base) * 2); \
             width: var(--double); height: var(--missing, 12px); \
             --a: var(--b); --b: var(--a); margin-top: var(--a) }",
        );
        assert_eq!(style.width, LengthValue::Px(8.0));
        assert_eq!(style.height, LengthValue::Px(12.0));
        assert_eq!(style.margin[0], LengthValue::ZERO);
    }

    #[test]
    fn calc_and_relative_units_in_declarations() {
        let style = resolve_style(
            "div { width: calc(2 * 10px); height: calc(50% + 25%); \
             font-size: 2rem; top: 3em; left: 10vw; right: 5vh; \
             padding-left: calc((10px + 2px) / 3) }",
        );
        assert_eq!(style.width, LengthValue::Px(20.0));
        assert_eq!(style.height, LengthValue::Percent(75.0));
        assert_eq!(style.font_size, LengthValue::Rem(2.0));
        assert_eq!(style.top, LengthValue::Em(3.0));
        assert_eq!(style.left, LengthValue::Vw(10.0));
        assert_eq!(style.right, LengthValue::Vh(5.0));
        assert_eq!(style.padding[3], LengthValue::Px(4.0));
        let mixed = resolve_style("div { width: calc(100% - 20px) }");
        assert_eq!(mixed.width, LengthValue::Auto);
    }

    #[test]
    fn logical_inline_properties_map_to_physical_edges_ltr() {
        let style = resolve_style(
            "div { inset-inline-start: 3px; inset-inline-end: 5px; \
             margin-inline-start: 7px; margin-inline-end: 11px; \
             padding-inline-start: 13px; padding-inline-end: 17px }",
        );
        assert_eq!(style.left, LengthValue::Px(3.0));
        assert_eq!(style.right, LengthValue::Px(5.0));
        assert_eq!(style.margin[3], LengthValue::Px(7.0));
        assert_eq!(style.margin[1], LengthValue::Px(11.0));
        assert_eq!(style.padding[3], LengthValue::Px(13.0));
        assert_eq!(style.padding[1], LengthValue::Px(17.0));
    }

    #[test]
    fn pseudo_class_selectors_affect_cascade() {
        let ctx = MediaContext::new(800.0, 600.0);
        let mut element = ElementSignature {
            tag: "div".to_owned(),
            ..ElementSignature::default()
        };
        let sheets = vec![parse(
            "div { color: blue } div:hover { color: red } div:nth-child(2) { color: green }",
        )];
        let plain = CascadeResolver::new().resolve_with_ancestors(&element, &[], &sheets, &ctx);
        assert_eq!(plain.color, Color::from_rgba(0, 0, 255, 255));
        element.pseudo.hovered = true;
        element.sibling_index = 1;
        element.sibling_count = 3;
        let interactive =
            CascadeResolver::new().resolve_with_ancestors(&element, &[], &sheets, &ctx);
        // :nth-child is more specific than :hover? Both are (0,1,1);
        // later source order wins, so green.
        assert_eq!(interactive.color, Color::from_rgba(0, 128, 0, 255));
    }

    #[test]
    fn user_origin_beats_author_but_not_inline_author() {
        let ctx = MediaContext::new(800.0, 600.0);
        let element = ElementSignature {
            tag: "p".to_owned(),
            ..ElementSignature::default()
        };
        let author = parse("p { color: red }");
        let user = parse("p { color: green }").with_origin(StyleOrigin::User);
        let sheets = vec![author, user];
        let resolver = CascadeResolver::new();
        let style = resolver.resolve_with_ancestors(&element, &[], &sheets, &ctx);
        assert_eq!(style.color, Color::from_rgba(0, 128, 0, 255));

        let mut inline = element;
        inline.inline_declarations.push(Declaration {
            property: "color".to_owned(),
            value: "blue".to_owned(),
        });
        let style = resolver.resolve_with_ancestors(&inline, &[], &sheets, &ctx);
        assert_eq!(style.color, Color::from_rgba(0, 0, 255, 255));
    }

    #[test]
    fn ruby_ua_defaults_are_stable() {
        let ctx = MediaContext::new(800.0, 600.0);
        let resolve = |tag: &str| {
            let element = ElementSignature {
                tag: tag.to_owned(),
                ..ElementSignature::default()
            };
            CascadeResolver::new().resolve_with_ancestors(&element, &[], &[], &ctx)
        };
        let ruby = resolve("ruby");
        assert_eq!(ruby.display, Display::Inline);
        assert_eq!(ruby.text_align, TextAlign::Center);
        let rt = resolve("rt");
        assert_eq!(rt.display, Display::Inline);
        assert_eq!(rt.font_size, LengthValue::Em(0.5));
        assert_eq!(rt.white_space, WhiteSpace::Nowrap);
        let rp = resolve("rp");
        assert_eq!(rp.display, Display::None);

        // Malformed or nested tags only feed string matching.
        for tag in ["", "ruby<rt>", "rt rp", "ruby ruby rt rp", "ＲＵＢＹ"] {
            let _ = resolve(tag);
        }
        let parent = resolve("rt");
        let child = ElementSignature {
            tag: "rt".to_owned(),
            ..ElementSignature::default()
        };
        let _ = CascadeResolver::new().resolve_inheriting(&child, &[], Some(&parent), &[], &ctx);
    }
}

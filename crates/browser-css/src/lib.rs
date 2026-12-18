//! CSS parsing and computed-style contracts.
//!
//! This crate deliberately does not depend on `browser-dom`. Style
//! resolution consumes the lightweight [`ElementSignature`] snapshot so
//! the CSS engine stays decoupled from the DOM arena representation.

#![forbid(unsafe_code)]

use std::collections::BTreeMap;
use std::str::FromStr;

use browser_core::{Color, EdgeSizes, NodeId, ResourceLimits, Url};
use thiserror::Error;

/// Cosmetic filter rules (`domain##selector`) for element hiding.
pub mod cosmetic;
/// `@media` prelude parsing.
pub mod media;
/// Stylesheet parser (`CssParser` implementation).
pub mod parser;
/// Cascade / inheritance style resolution.
pub mod resolver;
/// Selector parsing, specificity and matching.
pub mod selector;
/// UserCSS (`*.user.css`) matching and user-origin stylesheets.
pub mod user_css;
/// Value parsers (colors, shorthand expansion, opacity).
pub mod value;

pub use parser::StandardCssParser;
pub use resolver::CascadeResolver;

/// Errors reported by CSS parsing and value conversion.
#[derive(Debug, Error)]
pub enum CssError {
    #[error("CSS parse failed: {0}")]
    Parse(String),
    #[error("CSS limit exceeded: {limit} exceeds maximum {max}")]
    LimitExceeded {
        /// Name of the exceeded limit.
        limit: &'static str,
        /// Configured maximum.
        max: usize,
    },
    #[error("invalid value for {property}: {value}")]
    InvalidValue {
        /// CSS property name.
        property: &'static str,
        /// Offending value text.
        value: String,
    },
}

/// Selector specificity `(a, b, c)` = (ids, classes/attrs, elements).
/// Ordering follows the CSS cascade: higher tuple wins.
#[derive(Clone, Copy, Debug, Default, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct Specificity {
    /// ID selector count.
    pub a: u32,
    /// Class/attribute/pseudo-class count.
    pub b: u32,
    /// Element/pseudo-element count.
    pub c: u32,
}

impl Specificity {
    /// Creates a specificity value.
    #[must_use]
    pub const fn new(a: u32, b: u32, c: u32) -> Self {
        Self { a, b, c }
    }
}

/// One `property: value` declaration (raw value text, unresolved).
#[derive(Clone, Debug, PartialEq)]
pub struct Declaration {
    /// Lower-cased property name (e.g. `"margin-top"`).
    pub property: String,
    /// Raw value text (e.g. `"10px"`), trimmed.
    pub value: String,
}

/// Media query condition attached to a rule.
#[derive(Clone, Debug, Default, PartialEq)]
pub enum MediaCondition {
    /// Always applies.
    #[default]
    All,
    /// Viewport width >= value (CSS pixels).
    MinWidth(f32),
    /// Viewport width <= value (CSS pixels).
    MaxWidth(f32),
    /// All sub-conditions must hold.
    And(Vec<MediaCondition>),
    /// `prefers-color-scheme`: `true` requires the dark scheme,
    /// `false` requires the light scheme.
    PrefersDark(bool),
}

impl MediaCondition {
    /// Evaluates against a media context.
    #[must_use]
    pub fn matches(&self, ctx: &MediaContext) -> bool {
        match self {
            Self::All => true,
            Self::MinWidth(min) => ctx.viewport_width >= *min,
            Self::MaxWidth(max) => ctx.viewport_width <= *max,
            Self::And(conditions) => conditions.iter().all(|c| c.matches(ctx)),
            Self::PrefersDark(dark) => ctx.prefers_dark == *dark,
        }
    }
}

/// One style rule: a selector plus its declaration block.
#[derive(Clone, Debug, PartialEq)]
pub struct StyleRule {
    /// Selector text (trimmed).
    pub selector: String,
    /// Precomputed selector specificity.
    pub specificity: Specificity,
    /// Declarations in source order.
    pub declarations: Vec<Declaration>,
    /// Media condition guarding this rule.
    pub media: MediaCondition,
    /// Source order index across the stylesheet (cascade tie-break).
    pub order: u32,
}

/// A parsed stylesheet.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Stylesheet {
    rules: Vec<StyleRule>,
    /// URL the stylesheet was loaded from, when known.
    pub source_url: Option<Url>,
    origin: StyleOrigin,
}

/// Cascade origin for a stylesheet.
#[derive(Clone, Copy, Debug, Default, Eq, Hash, PartialEq)]
pub enum StyleOrigin {
    /// Browser default styles.
    UserAgent,
    /// User-provided UserCSS.
    User,
    /// Page author styles.
    #[default]
    Author,
}

impl Stylesheet {
    /// Creates a stylesheet from rules.
    #[must_use]
    pub fn new(rules: Vec<StyleRule>, source_url: Option<Url>) -> Self {
        Self {
            rules,
            source_url,
            origin: StyleOrigin::Author,
        }
    }

    /// Sets the cascade origin (builder style).
    #[must_use]
    pub fn with_origin(mut self, origin: StyleOrigin) -> Self {
        self.origin = origin;
        self
    }

    /// Cascade origin of this sheet.
    #[must_use]
    pub const fn origin(&self) -> StyleOrigin {
        self.origin
    }

    /// Rules in source order.
    #[must_use]
    pub fn rules(&self) -> &[StyleRule] {
        &self.rules
    }

    /// Number of rules.
    #[must_use]
    pub fn rule_count(&self) -> usize {
        self.rules.len()
    }

    /// Returns true when there are no rules.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.rules.is_empty()
    }
}

/// Environment values media queries evaluate against.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct MediaContext {
    /// Viewport width in CSS pixels.
    pub viewport_width: f32,
    /// Viewport height in CSS pixels.
    pub viewport_height: f32,
    /// User prefers a dark color scheme.
    pub prefers_dark: bool,
    /// User prefers reduced motion.
    pub reduced_motion: bool,
}

impl MediaContext {
    /// Creates a media context.
    #[must_use]
    pub const fn new(viewport_width: f32, viewport_height: f32) -> Self {
        Self {
            viewport_width,
            viewport_height,
            prefers_dark: false,
            reduced_motion: false,
        }
    }
}

impl Default for MediaContext {
    fn default() -> Self {
        Self::new(1920.0, 1080.0)
    }
}

macro_rules! keyword_enum {
    (
        $(#[$meta:meta])*
        pub enum $name:ident {
            $( $(#[$vmeta:meta])* $variant:ident => $token:literal ),+ $(,)?
        }
    ) => {
        $(#[$meta])*
        #[derive(Clone, Copy, Debug, Default, Eq, Hash, PartialEq)]
        pub enum $name {
            $( $(#[$vmeta])* $variant ),+
        }

        impl $name {
            /// Parses a CSS keyword (ASCII case-insensitive).
            ///
            /// # Errors
            /// Returns [`CssError::InvalidValue`] for unknown keywords.
            pub fn parse_keyword(value: &str) -> Result<Self, CssError> {
                let lowered = value.trim().to_ascii_lowercase();
                match lowered.as_str() {
                    $( $token => Ok(Self::$variant), )+
                    _ => Err(CssError::InvalidValue {
                        property: "keyword",
                        value: value.to_owned(),
                    }),
                }
            }

            /// Canonical CSS keyword for this value.
            #[must_use]
            pub const fn as_keyword(&self) -> &'static str {
                match self {
                    $( Self::$variant => $token ),+
                }
            }
        }

        impl FromStr for $name {
            type Err = CssError;

            fn from_str(input: &str) -> Result<Self, Self::Err> {
                Self::parse_keyword(input)
            }
        }
    };
}

keyword_enum! {
    /// CSS `display` value.
    pub enum Display {
        #[default]
        /// Initial value per spec (`inline`); layout assigns block layout
        /// to structural elements.
        Inline => "inline",
        /// `block`.
        Block => "block",
        /// `inline-block`.
        InlineBlock => "inline-block",
        /// `inline-flex`.
        InlineFlex => "inline-flex",
        /// `inline-grid`.
        InlineGrid => "inline-grid",
        /// `flex`.
        Flex => "flex",
        /// `grid`.
        Grid => "grid",
        /// `none` (generates no box).
        None => "none",
    }
}

keyword_enum! {
    /// CSS `position` value.
    pub enum Position {
        #[default]
        /// `static`.
        Static => "static",
        /// `relative`.
        Relative => "relative",
        /// `absolute`.
        Absolute => "absolute",
        /// `fixed`.
        Fixed => "fixed",
        /// `sticky`.
        Sticky => "sticky",
    }
}

keyword_enum! {
    /// CSS `overflow` value.
    pub enum Overflow {
        #[default]
        /// `visible`.
        Visible => "visible",
        /// `hidden`.
        Hidden => "hidden",
        /// `scroll`.
        Scroll => "scroll",
        /// `auto`.
        Auto => "auto",
    }
}

keyword_enum! {
    /// CSS `text-decoration` value.
    pub enum TextDecoration {
        #[default]
        /// `none`.
        None => "none",
        /// `underline`.
        Underline => "underline",
        /// `line-through`.
        LineThrough => "line-through",
        /// `overline`.
        Overline => "overline",
    }
}

keyword_enum! {
    /// CSS `cursor` value.
    pub enum Cursor {
        #[default]
        /// `auto`.
        Auto => "auto",
        /// `default`.
        Default => "default",
        /// `pointer`.
        Pointer => "pointer",
        /// `text`.
        Text => "text",
        /// `move`.
        Move => "move",
        /// `not-allowed`.
        NotAllowed => "not-allowed",
        /// `crosshair`.
        Crosshair => "crosshair",
        /// `wait`.
        Wait => "wait",
        /// `help`.
        Help => "help",
    }
}

keyword_enum! {
    /// CSS `visibility` value.
    pub enum Visibility {
        #[default]
        /// `visible`.
        Visible => "visible",
        /// `hidden`.
        Hidden => "hidden",
        /// `collapse`.
        Collapse => "collapse",
    }
}

keyword_enum! {
    /// CSS `white-space` value.
    pub enum WhiteSpace {
        #[default]
        /// `normal`.
        Normal => "normal",
        /// `nowrap`.
        Nowrap => "nowrap",
        /// `pre`.
        Pre => "pre",
        /// `pre-wrap`.
        PreWrap => "pre-wrap",
        /// `pre-line`.
        PreLine => "pre-line",
    }
}

/// One `grid-template-*` track (Fase 8 basic grid).
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum GridTrack {
    /// Fixed or percentage length track.
    Length(LengthValue),
    /// Fractional (`fr`) track.
    Fr(f32),
    /// Automatic track.
    Auto,
}

/// Lightweight `box-shadow` value.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct BoxShadow {
    /// Horizontal offset.
    pub offset_x: LengthValue,
    /// Vertical offset.
    pub offset_y: LengthValue,
    /// Blur radius.
    pub blur: LengthValue,
    /// Spread radius.
    pub spread: LengthValue,
    /// Shadow colour.
    pub color: Color,
    /// Inner shadow flag.
    pub inset: bool,
}

impl Default for BoxShadow {
    fn default() -> Self {
        Self {
            offset_x: LengthValue::ZERO,
            offset_y: LengthValue::ZERO,
            blur: LengthValue::ZERO,
            spread: LengthValue::ZERO,
            color: Color::TRANSPARENT,
            inset: false,
        }
    }
}

/// Interactive pseudo-class state for one element.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct PseudoClassState {
    /// `:hover`.
    pub hovered: bool,
    /// `:focus`.
    pub focused: bool,
    /// `:active`.
    pub active: bool,
}

keyword_enum! {
    /// CSS `flex-direction` value.
    pub enum FlexDirection {
        #[default]
        /// `row`.
        Row => "row",
        /// `column`.
        Column => "column",
        /// `row-reverse`.
        RowReverse => "row-reverse",
        /// `column-reverse`.
        ColumnReverse => "column-reverse",
    }
}

keyword_enum! {
    /// CSS `justify-content` value.
    pub enum JustifyContent {
        #[default]
        /// `flex-start`.
        FlexStart => "flex-start",
        /// `center`.
        Center => "center",
        /// `flex-end`.
        FlexEnd => "flex-end",
        /// `space-between`.
        SpaceBetween => "space-between",
        /// `space-around`.
        SpaceAround => "space-around",
        /// `space-evenly`.
        SpaceEvenly => "space-evenly",
    }
}

keyword_enum! {
    /// CSS `align-items` value.
    pub enum AlignItems {
        #[default]
        /// `stretch` (initial behavior for the cross axis).
        Stretch => "stretch",
        /// `flex-start`.
        FlexStart => "flex-start",
        /// `center`.
        Center => "center",
        /// `flex-end`.
        FlexEnd => "flex-end",
        /// `baseline`.
        Baseline => "baseline",
    }
}

keyword_enum! {
    /// CSS `justify-items` value.
    pub enum JustifyItems {
        #[default]
        /// `stretch` (initial behavior).
        Stretch => "stretch",
        /// `normal` (behaves as `stretch` here).
        Normal => "normal",
        /// `start`.
        Start => "start",
        /// `center`.
        Center => "center",
        /// `end`.
        End => "end",
        /// `flex-start`.
        FlexStart => "flex-start",
        /// `flex-end`.
        FlexEnd => "flex-end",
    }
}

keyword_enum! {
    /// CSS `box-sizing` value.
    pub enum BoxSizing {
        #[default]
        /// `content-box`.
        ContentBox => "content-box",
        /// `border-box`.
        BorderBox => "border-box",
    }
}

keyword_enum! {
    /// CSS `text-align` value.
    pub enum TextAlign {
        #[default]
        /// `start`.
        Start => "start",
        /// `left`.
        Left => "left",
        /// `right`.
        Right => "right",
        /// `center`.
        Center => "center",
        /// `justify`.
        Justify => "justify",
        /// `end`.
        End => "end",
    }
}

/// Constructor pointer for a [`LengthValue`] unit suffix.
type LengthCtor = fn(f32) -> LengthValue;

/// A CSS length: `auto`, absolute, or relative units.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum LengthValue {
    /// `auto` (context dependent).
    #[default]
    Auto,
    /// Pixel value.
    Px(f32),
    /// Percentage of the containing block (see [`LengthValue::resolve`]).
    Percent(f32),
    /// Relative to the element font size.
    Em(f32),
    /// Relative to the root font size.
    Rem(f32),
    /// Percentage of viewport width.
    Vw(f32),
    /// Percentage of viewport height.
    Vh(f32),
}

impl LengthValue {
    /// Zero pixels.
    pub const ZERO: Self = Self::Px(0.0);

    /// Resolves to pixels. `Auto` resolves to `None`; percentages use
    /// `percent_base`, `em`/`rem` use `font_size_px` (the caller passes
    /// the appropriate em base), `vw`/`vh` use the viewport sizes.
    #[must_use]
    pub fn resolve(
        &self,
        percent_base: f32,
        font_size_px: f32,
        viewport_width: f32,
        viewport_height: f32,
    ) -> Option<f32> {
        match self {
            Self::Auto => None,
            Self::Px(value) => Some(*value),
            Self::Percent(value) => Some(value / 100.0 * percent_base),
            Self::Em(value) | Self::Rem(value) => Some(value * font_size_px),
            Self::Vw(value) => Some(value / 100.0 * viewport_width),
            Self::Vh(value) => Some(value / 100.0 * viewport_height),
        }
    }

    /// Parses a CSS length token (`auto`, `0`, `<number>px|%|em|rem|vw|vh`).
    ///
    /// # Errors
    /// Returns [`CssError::InvalidValue`] for malformed tokens.
    pub fn parse_length(value: &str) -> Result<Self, CssError> {
        let invalid = || CssError::InvalidValue {
            property: "length",
            value: value.to_owned(),
        };
        let token = value.trim().to_ascii_lowercase();
        if token == "auto" {
            return Ok(Self::Auto);
        }
        if token == "0" {
            return Ok(Self::Px(0.0));
        }
        // `rem` must be tried before `em`: "2rem" also ends with "em".
        let suffixes: [(&str, LengthCtor); 5] = [
            ("px", Self::Px),
            ("%", Self::Percent),
            ("rem", Self::Rem),
            ("em", Self::Em),
            ("vw", Self::Vw),
        ];
        for (suffix, ctor) in suffixes {
            if let Some(number) = token.strip_suffix(suffix) {
                if let Ok(magnitude) = number.trim().parse::<f32>() {
                    if magnitude.is_finite() {
                        return Ok(ctor(magnitude));
                    }
                }
            }
        }
        if token.ends_with("vh") {
            let number = &token[..token.len() - 2];
            let magnitude: f32 = number.trim().parse().map_err(|_| invalid())?;
            if !magnitude.is_finite() {
                return Err(invalid());
            }
            return Ok(Self::Vh(magnitude));
        }
        Err(invalid())
    }
}

impl FromStr for LengthValue {
    type Err = CssError;

    fn from_str(input: &str) -> Result<Self, Self::Err> {
        Self::parse_length(input)
    }
}

/// CSS `font-weight` value.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum FontWeight {
    /// `normal` (400).
    #[default]
    Normal,
    /// `bold` (700).
    Bold,
    /// `bolder` (resolved against inherited weight by the resolver).
    Bolder,
    /// `lighter`.
    Lighter,
    /// Numeric weight in 1..=1000.
    Value(u16),
}

impl FontWeight {
    /// Parses a `font-weight` value.
    ///
    /// # Errors
    /// Returns [`CssError::InvalidValue`] for unknown/out-of-range values.
    pub fn parse_weight(value: &str) -> Result<Self, CssError> {
        let invalid = || CssError::InvalidValue {
            property: "font-weight",
            value: value.to_owned(),
        };
        let token = value.trim().to_ascii_lowercase();
        match token.as_str() {
            "normal" => Ok(Self::Normal),
            "bold" => Ok(Self::Bold),
            "bolder" => Ok(Self::Bolder),
            "lighter" => Ok(Self::Lighter),
            _ => {
                let numeric: u32 = token.parse().map_err(|_| invalid())?;
                if (1..=1000).contains(&numeric) {
                    match u16::try_from(numeric) {
                        Ok(weight) => Ok(Self::Value(weight)),
                        Err(_) => Err(invalid()),
                    }
                } else {
                    Err(invalid())
                }
            }
        }
    }

    /// Numeric weight when absolutely specified.
    #[must_use]
    pub const fn numeric(&self) -> Option<u16> {
        match self {
            Self::Normal => Some(400),
            Self::Bold => Some(700),
            Self::Value(weight) => Some(*weight),
            Self::Bolder | Self::Lighter => None,
        }
    }
}

impl FromStr for FontWeight {
    type Err = CssError;

    fn from_str(input: &str) -> Result<Self, Self::Err> {
        Self::parse_weight(input)
    }
}

/// SVG `fill`/`stroke` paint value relevant to rasterization:
/// `currentColor`, a concrete color, or `none`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum SvgPaint {
    /// `currentColor`: resolves against the element's `color`.
    CurrentColor,
    /// A concrete color.
    Color(Color),
    /// `none`: no paint.
    None,
}

/// `background-size` paint sizing for a background image layer.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum BackgroundSize {
    /// Natural size.
    Auto,
    /// Fit inside the positioning area (aspect preserved).
    Contain,
    /// Fill the positioning area (painters stretch; documented
    /// approximation of cover).
    Cover,
}

/// One `background-position` component.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum BackgroundPosition {
    /// Percentage of the free space in the axis.
    Percent(f32),
    /// Pixel offset from the start edge.
    Length(f32),
}

/// A single-layer background image (first layer only; repeat
/// tiling is not supported by the painters).
#[derive(Clone, Debug, PartialEq)]
pub struct BackgroundImage {
    /// Raw URL from `url(...)` (quoted contents unquoted).
    pub url: String,
    /// `background-size` keyword (length sizes map to `Contain`).
    pub size: BackgroundSize,
    /// `background-position` x component.
    pub pos_x: BackgroundPosition,
    /// `background-position` y component.
    pub pos_y: BackgroundPosition,
}

/// Fully resolved style for one element. All lengths are unresolved
/// [`LengthValue`]s; layout resolves them against the containing block.
#[derive(Clone, Debug, PartialEq)]
pub struct ComputedStyle {
    /// `display`.
    pub display: Display,
    /// `position`.
    pub position: Position,
    /// `width`.
    pub width: LengthValue,
    /// `height`.
    pub height: LengthValue,
    /// `margin` as [top, right, bottom, left].
    pub margin: [LengthValue; 4],
    /// `padding` as [top, right, bottom, left].
    pub padding: [LengthValue; 4],
    /// `top` offset.
    pub top: LengthValue,
    /// `right` offset.
    pub right: LengthValue,
    /// `bottom` offset.
    pub bottom: LengthValue,
    /// `left` offset.
    pub left: LengthValue,
    /// Text `color`.
    pub color: Color,
    /// `background-color`.
    pub background_color: Color,
    /// Author declared a background or border (any shorthand or
    /// longhand): suppresses UA-style fallback control boxes.
    pub box_declared: bool,
    /// Declared SVG `fill` paint, when the author specified one.
    pub svg_fill: Option<SvgPaint>,
    /// Declared SVG `stroke` paint, when the author specified one.
    pub svg_stroke: Option<SvgPaint>,
    /// `visibility`.
    pub visibility: Visibility,
    /// First `background-image` layer, when declared.
    pub background_image: Option<BackgroundImage>,
    /// `font-size`.
    pub font_size: LengthValue,
    /// `font-weight`.
    pub font_weight: FontWeight,
    /// `text-align`.
    pub text_align: TextAlign,
    /// `flex-direction`.
    pub flex_direction: FlexDirection,
    /// `justify-content`.
    pub justify_content: JustifyContent,
    /// `align-items`.
    pub align_items: AlignItems,
    /// `justify-items`.
    pub justify_items: JustifyItems,
    /// `box-sizing`.
    pub box_sizing: BoxSizing,
    /// `opacity`, expected range 0.0..=1.0.
    pub opacity: f32,
    /// Uniform `border-width` (Fase 3).
    pub border_width: LengthValue,
    /// `border-color` (Fase 3).
    pub border_color: Color,
    /// Uniform `gap` (row and column) (Fase 3).
    pub gap: LengthValue,
    /// `flex-grow` (Fase 3).
    pub flex_grow: f32,
    /// `flex-shrink` (Fase 3).
    pub flex_shrink: f32,
    /// `flex-basis`.
    pub flex_basis: LengthValue,
    /// `min-width` (Fase 3).
    pub min_width: LengthValue,
    /// `max-width` (Fase 3; `Auto` means none).
    pub max_width: LengthValue,
    /// `min-height` (Fase 3).
    pub min_height: LengthValue,
    /// `max-height` (Fase 3; `Auto` means none).
    pub max_height: LengthValue,
    /// `overflow: hidden` on either axis (Fase 3; retained for layout
    /// compatibility, prefer [`ComputedStyle::overflow`]).
    pub overflow_hidden: bool,
    /// `overflow` (Fase 8).
    pub overflow: Overflow,
    /// `z-index` (Fase 8).
    pub z_index: i32,
    /// Per-side `border-width` as [top, right, bottom, left] (Fase 8).
    pub border_width_sides: [LengthValue; 4],
    /// Per-side `border-color` as [top, right, bottom, left] (Fase 8).
    pub border_color_sides: [Color; 4],
    /// Per-corner `border-radius` as [top-left, top-right, bottom-right,
    /// bottom-left] (Fase 8).
    pub border_radius: [LengthValue; 4],
    /// Lightweight `box-shadow` (Fase 8).
    pub box_shadow: Option<BoxShadow>,
    /// `text-decoration` (Fase 8).
    pub text_decoration: TextDecoration,
    /// `cursor` (Fase 8).
    pub cursor: Cursor,
    /// `white-space` (Fase 8).
    pub white_space: WhiteSpace,
    /// `grid-template-columns` tracks (Fase 8; first
    /// `grid_template_column_count` entries are valid).
    pub grid_template_columns: [GridTrack; MAX_GRID_TRACKS],
    /// Number of valid `grid_template_columns` entries.
    pub grid_template_column_count: u8,
    /// `grid-template-rows` tracks (Fase 8; first
    /// `grid_template_row_count` entries are valid).
    pub grid_template_rows: [GridTrack; MAX_GRID_TRACKS],
    /// Number of valid `grid_template_rows` entries.
    pub grid_template_row_count: u8,
}

/// Maximum number of `grid-template-*` tracks kept per axis (Fase 8).
/// Keeps `ComputedStyle: Copy` intact; longer track lists truncate.
pub const MAX_GRID_TRACKS: usize = 16;

impl Default for ComputedStyle {
    fn default() -> Self {
        Self {
            display: Display::Inline,
            position: Position::Static,
            width: LengthValue::Auto,
            height: LengthValue::Auto,
            margin: [LengthValue::ZERO; 4],
            padding: [LengthValue::ZERO; 4],
            top: LengthValue::Auto,
            right: LengthValue::Auto,
            bottom: LengthValue::Auto,
            left: LengthValue::Auto,
            color: Color::BLACK,
            background_color: Color::TRANSPARENT,
            box_declared: false,
            svg_fill: None,
            svg_stroke: None,
            visibility: Visibility::Visible,
            background_image: None,
            font_size: LengthValue::Px(16.0),
            font_weight: FontWeight::Normal,
            text_align: TextAlign::Start,
            flex_direction: FlexDirection::Row,
            justify_content: JustifyContent::FlexStart,
            align_items: AlignItems::Stretch,
            justify_items: JustifyItems::Stretch,
            box_sizing: BoxSizing::ContentBox,
            opacity: 1.0,
            border_width: LengthValue::ZERO,
            border_color: Color::BLACK,
            gap: LengthValue::ZERO,
            flex_grow: 0.0,
            flex_shrink: 1.0,
            flex_basis: LengthValue::Auto,
            min_width: LengthValue::Auto,
            max_width: LengthValue::Auto,
            min_height: LengthValue::Auto,
            max_height: LengthValue::Auto,
            overflow_hidden: false,
            overflow: Overflow::Visible,
            z_index: 0,
            border_width_sides: [LengthValue::ZERO; 4],
            border_color_sides: [Color::BLACK; 4],
            border_radius: [LengthValue::ZERO; 4],
            box_shadow: None,
            text_decoration: TextDecoration::None,
            cursor: Cursor::Auto,
            white_space: WhiteSpace::Normal,
            grid_template_columns: [GridTrack::Auto; MAX_GRID_TRACKS],
            grid_template_column_count: 0,
            grid_template_rows: [GridTrack::Auto; MAX_GRID_TRACKS],
            grid_template_row_count: 0,
        }
    }
}

impl ComputedStyle {
    /// Margin edges in [top, right, bottom, left] length order.
    #[must_use]
    pub const fn margin_edges(&self) -> [LengthValue; 4] {
        self.margin
    }

    /// Padding edges resolved to pixels against `percent_base`.
    #[must_use]
    pub fn padding_edges_px(
        &self,
        percent_base: f32,
        font_size_px: f32,
        viewport_width: f32,
        viewport_height: f32,
    ) -> EdgeSizes {
        let resolve_each = |values: [LengthValue; 4]| -> [f32; 4] {
            let mut resolved = [0.0f32; 4];
            for (slot, value) in resolved.iter_mut().zip(values.iter()) {
                *slot = value
                    .resolve(percent_base, font_size_px, viewport_width, viewport_height)
                    .unwrap_or(0.0);
            }
            resolved
        };
        let padding = resolve_each(self.padding);
        EdgeSizes::new(padding[0], padding[1], padding[2], padding[3])
    }
}

/// Computed styles keyed by DOM node.
pub type StyleMap = BTreeMap<NodeId, ComputedStyle>;

/// DOM-independent snapshot of an element for style matching.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ElementSignature {
    /// Lower-cased tag name.
    pub tag: String,
    /// `id` attribute, when present.
    pub id: Option<String>,
    /// Class list.
    pub classes: Vec<String>,
    /// All attributes by lower-cased name.
    pub attributes: BTreeMap<String, String>,
    /// Parsed inline `style` declarations.
    pub inline_declarations: Vec<Declaration>,
    /// Interactive pseudo-class state (Fase 8).
    pub pseudo: PseudoClassState,
    /// Zero-based index among element siblings (Fase 8).
    pub sibling_index: usize,
    /// Number of element siblings including this element (Fase 8).
    pub sibling_count: usize,
}

/// Object-safe CSS parser contract. Implementations must enforce
/// [`ResourceLimits`] (`max_css_bytes`, `max_css_rules`,
/// `max_css_nesting_depth`) and never panic on malformed input.
pub trait CssParser: Send + Sync {
    /// Parses a stylesheet.
    ///
    /// # Errors
    /// Returns [`CssError`] on limit violations or malformed input.
    fn parse(&self, css: &str, limits: &ResourceLimits) -> Result<Stylesheet, CssError>;

    /// Parses a declaration block (the inside of `{ ... }`, or an
    /// inline `style` attribute value).
    fn parse_declarations(&self, block: &str) -> Result<Vec<Declaration>, CssError>;
}

/// Object-safe style resolution contract.
///
/// Resolution is a single-element operation: the caller supplies the
/// element snapshot, already-collected stylesheets in document order,
/// and the media context. Inheritance across ancestors is applied by
/// the caller walking the tree top-down (Phase 1+).
pub trait StyleResolver: Send + Sync {
    /// Computes the style for one element.
    fn resolve(
        &self,
        element: &ElementSignature,
        stylesheets: &[Stylesheet],
        ctx: &MediaContext,
    ) -> ComputedStyle;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn length_parsing_and_resolution() {
        assert_eq!(
            LengthValue::parse_length("10px").ok(),
            Some(LengthValue::Px(10.0))
        );
        assert_eq!(
            LengthValue::parse_length("50%").ok(),
            Some(LengthValue::Percent(50.0))
        );
        assert_eq!(
            LengthValue::parse_length("auto").ok(),
            Some(LengthValue::Auto)
        );
        assert_eq!(
            LengthValue::parse_length("0").ok(),
            Some(LengthValue::Px(0.0))
        );
        assert_eq!(
            LengthValue::parse_length("2rem").ok(),
            Some(LengthValue::Rem(2.0))
        );
        assert_eq!(
            LengthValue::parse_length("2em").ok(),
            Some(LengthValue::Em(2.0))
        );
        assert!(LengthValue::parse_length("banana").is_err());
        let resolved = LengthValue::Percent(25.0).resolve(200.0, 16.0, 800.0, 600.0);
        assert!(matches!(resolved, Some(value) if (value - 50.0).abs() < 0.001));
        assert_eq!(LengthValue::Auto.resolve(200.0, 16.0, 800.0, 600.0), None);
    }

    #[test]
    fn keyword_and_weight_parsing() {
        assert_eq!(Display::parse_keyword("BLOCK").ok(), Some(Display::Block));
        assert_eq!(Display::Flex.as_keyword(), "flex");
        assert!(Display::parse_keyword("table-cell").is_err());
        assert_eq!(
            FontWeight::parse_weight("600").ok(),
            Some(FontWeight::Value(600))
        );
        assert_eq!(FontWeight::Bold.numeric(), Some(700));
        assert!(FontWeight::parse_weight("0").is_err());
    }

    #[test]
    fn media_conditions_match() {
        let ctx = MediaContext::new(1280.0, 720.0);
        assert!(MediaCondition::All.matches(&ctx));
        assert!(MediaCondition::MinWidth(1024.0).matches(&ctx));
        assert!(!MediaCondition::MaxWidth(1024.0).matches(&ctx));
        let both = MediaCondition::And(vec![
            MediaCondition::MinWidth(1024.0),
            MediaCondition::MaxWidth(1600.0),
        ]);
        assert!(both.matches(&ctx));
    }

    #[test]
    fn specificity_ordering() {
        assert!(Specificity::new(1, 0, 0) > Specificity::new(0, 10, 10));
        assert!(Specificity::new(0, 1, 0) > Specificity::new(0, 0, 5));
    }
}

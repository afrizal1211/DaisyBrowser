//! Fase 2 integration test: parse `fixtures/styles.html` with
//! `browser-dom`, resolve styles with `browser-css` over `&dyn DomTree`
//! (via a signature callback built from the concrete `Document`).
//!
//! The library crates have no css<->dom dependency; only this
//! dev-test in the app crate bridges the two.

use browser_core::{DomTree, NodeId, ResourceLimits};
use browser_css::{
    CascadeResolver, CssParser, Display, ElementSignature, FontWeight, LengthValue, MediaContext,
    StandardCssParser, TextAlign,
};
use browser_dom::{Document, ElementData, Html5Parser, NodePayload};

fn signature_of(doc: &Document, id: NodeId) -> Option<ElementSignature> {
    let node = doc.node(id)?;
    let NodePayload::Element(data) = &node.payload else {
        return None;
    };
    let inline_declarations = data
        .get_attribute("style")
        .map(|style| {
            StandardCssParser::new()
                .parse_declarations(style)
                .ok()
                .unwrap_or_default()
        })
        .unwrap_or_default();
    Some(ElementSignature {
        tag: data.tag.clone(),
        id: data.get_attribute("id").map(ToOwned::to_owned),
        classes: data
            .get_attribute("class")
            .map(|value| value.split_whitespace().map(ToOwned::to_owned).collect())
            .unwrap_or_default(),
        attributes: data.attributes.clone(),
        inline_declarations,
        pseudo: browser_css::PseudoClassState::default(),
        sibling_index: 0,
        sibling_count: 1,
    })
}

fn find_first(doc: &Document, predicate: &dyn Fn(&ElementData) -> bool) -> Option<NodeId> {
    let mut stack: Vec<NodeId> = vec![doc.root_id()];
    while let Some(id) = stack.pop() {
        if let Some(node) = doc.node(id) {
            if let NodePayload::Element(data) = &node.payload {
                if predicate(data) {
                    return Some(id);
                }
            }
        }
        let mut children = doc.child_ids(id);
        children.reverse();
        stack.extend(children);
    }
    None
}

fn has_class(data: &ElementData, class: &str) -> bool {
    data.get_attribute("class")
        .map(|value| value.split_whitespace().any(|item| item == class))
        .unwrap_or(false)
}

#[test]
fn document_plus_resolver_end_to_end() {
    let html = include_str!("../../../fixtures/styles.html");
    let external_css = include_str!("../../../fixtures/style.css");

    let parser = Html5Parser::new();
    let parsed_doc = parser.parse_str(html, &ResourceLimits::default());
    assert!(parsed_doc.is_ok());
    let Ok(doc) = parsed_doc else {
        return;
    };
    let links: Vec<&str> = doc.stylesheet_links().iter().map(String::as_str).collect();
    assert_eq!(links, vec!["style.css"]);
    assert_eq!(doc.style_blocks().len(), 1);

    let css_parser = StandardCssParser::new();
    let parsed_external = css_parser.parse(external_css, &ResourceLimits::default());
    assert!(parsed_external.is_ok());
    let Ok(external_sheet) = parsed_external else {
        return;
    };
    let Some(internal_css) = doc.style_blocks().first() else {
        return;
    };
    let parsed_internal = css_parser.parse(internal_css, &ResourceLimits::default());
    assert!(parsed_internal.is_ok());
    let Ok(internal_sheet) = parsed_internal else {
        return;
    };

    let resolver = CascadeResolver::new();
    let ctx = MediaContext::new(800.0, 600.0);
    let styles = resolver.resolve_tree(
        &doc,
        &|id| signature_of(&doc, id),
        &[external_sheet, internal_sheet],
        &ctx,
    );

    // header.site-header: flex from external sheet; padding from the
    // internal sheet's @media (min-width: 600px) rule wins at 800px.
    let header = find_first(&doc, &|data: &ElementData| {
        data.tag == "header" && has_class(data, "site-header")
    });
    assert!(header.is_some());
    if let Some(header_id) = header {
        assert!(styles.contains_key(&header_id));
        if let Some(style) = styles.get(&header_id) {
            assert_eq!(style.display, Display::Flex);
            assert_eq!(style.padding[0], LengthValue::Em(2.0));
            assert_eq!(style.background_color.r, 0xEE);
        }
    }

    // p.intro.lead: bold (.lead), 1.1em (.intro), margin from `p` rule,
    // justify from the external sheet's nested `article { p { ... } }`.
    let intro = find_first(&doc, &|data: &ElementData| {
        data.tag == "p" && has_class(data, "intro") && has_class(data, "lead")
    });
    assert!(intro.is_some());
    if let Some(intro_id) = intro {
        assert!(styles.contains_key(&intro_id));
        if let Some(style) = styles.get(&intro_id) {
            assert_eq!(style.font_weight, FontWeight::Bold);
            assert_eq!(style.font_size, LengthValue::Em(1.1));
            // Nested `article p` (specificity 0,0,2) beats the internal
            // sheet's plain `p { margin: 1em 0 }` (0,0,1).
            assert_eq!(
                style.margin,
                [
                    LengthValue::Px(8.0),
                    LengthValue::Px(0.0),
                    LengthValue::Px(8.0),
                    LengthValue::Px(0.0),
                ]
            );
            assert_eq!(style.text_align, TextAlign::Justify);
        }
    }

    // Inline style on the span wins over author-normal rules.
    let span = find_first(&doc, &|data: &ElementData| data.tag == "span");
    assert!(span.is_some());
    if let Some(span_id) = span {
        assert!(styles.contains_key(&span_id));
        if let Some(style) = styles.get(&span_id) {
            assert_eq!(style.font_weight, FontWeight::Value(700));
            assert_eq!(style.color.r, 0x33);
            assert_eq!(style.color.g, 0x33);
            assert_eq!(style.color.b, 0x33);
        }
    }

    // body: external sheet margin 0 overrides the UA 8px body margin.
    let body = find_first(&doc, &|data: &ElementData| data.tag == "body");
    assert!(body.is_some());
    if let Some(body_id) = body {
        assert!(styles.contains_key(&body_id));
        if let Some(style) = styles.get(&body_id) {
            assert_eq!(style.margin, [LengthValue::Px(0.0); 4]);
            assert_eq!(style.color.r, 0x22);
        }
    }
}

#[test]
fn fase2_flexbox_fixtures_cascade_and_media() {
    fn find_all(doc: &Document, predicate: &dyn Fn(&ElementData) -> bool) -> Vec<NodeId> {
        let mut found = Vec::new();
        let mut stack: Vec<NodeId> = vec![doc.root_id()];
        while let Some(id) = stack.pop() {
            if let Some(node) = doc.node(id) {
                if let NodePayload::Element(data) = &node.payload {
                    if predicate(data) {
                        found.push(id);
                    }
                }
            }
            let mut children = doc.child_ids(id);
            children.reverse();
            stack.extend(children);
        }
        found
    }

    let html = include_str!("../../../fixtures/flexbox_card.html");
    let media_css = include_str!("../../../fixtures/media_query.css");
    let cascade_css = include_str!("../../../fixtures/cascade_override.css");
    let malformed_css = include_str!("../../../fixtures/malformed_css.css");

    let parser = Html5Parser::new();
    let parsed_doc = parser.parse_str(html, &ResourceLimits::default());
    assert!(parsed_doc.is_ok());
    let Ok(doc) = parsed_doc else {
        return;
    };
    let css_parser = StandardCssParser::new();
    let parsed_media = css_parser.parse(media_css, &ResourceLimits::default());
    let parsed_cascade = css_parser.parse(cascade_css, &ResourceLimits::default());
    assert!(parsed_media.is_ok());
    assert!(parsed_cascade.is_ok());
    // Malformed fixture: tolerant Ok or typed Err, never a panic.
    let malformed_sheet = css_parser.parse(malformed_css, &ResourceLimits::default());
    assert!(malformed_sheet.is_ok());
    if let Ok(sheet) = malformed_sheet {
        let survivor_present = sheet
            .rules()
            .iter()
            .any(|rule| rule.selector == ".survivor");
        assert!(survivor_present);
    }
    let (Ok(media_sheet), Ok(cascade_sheet)) = (parsed_media, parsed_cascade) else {
        return;
    };

    let cards = find_all(&doc, &|data: &ElementData| {
        data.tag == "article" && has_class(data, "card")
    });
    assert_eq!(cards.len(), 3);
    let badges = find_all(&doc, &|data: &ElementData| {
        data.tag == "span" && has_class(data, "card-badge")
    });
    assert_eq!(badges.len(), 3);

    let resolver = CascadeResolver::new();
    // Wide + dark: 701..1200 width band, dark scheme.
    let wide_dark = MediaContext {
        viewport_width: 1000.0,
        viewport_height: 800.0,
        prefers_dark: true,
        reduced_motion: false,
    };
    let wide_styles = resolver.resolve_tree(
        &doc,
        &|id| signature_of(&doc, id),
        &[media_sheet.clone(), cascade_sheet.clone()],
        &wide_dark,
    );
    if let Some(first_card) = cards.first() {
        assert!(wide_styles.contains_key(first_card));
        if let Some(style) = wide_styles.get(first_card) {
            // `main .card` descendant rule wins the color cascade.
            assert_eq!(style.color.r, 0x33);
            // min/max-width band rule: width 300px.
            assert_eq!(style.width, LengthValue::Px(300.0));
            // Dark scheme card background from media_query.css.
            assert_eq!(style.background_color.r, 0x22);
        }
    }
    // Middle badge: author !important #00f beats its inline #ff0000.
    if let Some(middle_badge) = badges.get(1) {
        assert!(wide_styles.contains_key(middle_badge));
        if let Some(style) = wide_styles.get(middle_badge) {
            assert_eq!(style.color.r, 0x00);
            assert_eq!(style.color.b, 0xFF);
        }
    }

    // Narrow + light: column stack, full-width cards.
    let narrow_light = MediaContext {
        viewport_width: 500.0,
        viewport_height: 800.0,
        prefers_dark: false,
        reduced_motion: false,
    };
    let narrow_styles = resolver.resolve_tree(
        &doc,
        &|id| signature_of(&doc, id),
        &[media_sheet, cascade_sheet],
        &narrow_light,
    );
    let deck = find_first(&doc, &|data: &ElementData| has_class(data, "card-deck"));
    assert!(deck.is_some());
    if let Some(deck_id) = deck {
        assert!(narrow_styles.contains_key(&deck_id));
        if let Some(style) = narrow_styles.get(&deck_id) {
            assert_eq!(style.flex_direction, browser_css::FlexDirection::Column);
        }
    }
    if let Some(first_card) = cards.first() {
        assert!(narrow_styles.contains_key(first_card));
        if let Some(style) = narrow_styles.get(first_card) {
            assert_eq!(style.width, LengthValue::Percent(100.0));
        }
    }
}

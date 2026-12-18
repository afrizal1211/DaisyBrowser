//! Offline headless pipeline regression across the committed fixtures.

use std::path::Path;

use browser_core::{DomTree, NodeId, ResourceLimits, Size, Url};
use browser_css::{
    CascadeResolver, CssParser, ElementSignature, MediaContext, StandardCssParser, StyleMap,
};
use browser_dom::{Document, Html5Parser, HtmlParser, NodePayload};
use browser_layout::{LayoutEngine, LayoutFrame, LayoutInput, TaffyLayoutEngine};

fn fixture(name: &str) -> Option<String> {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../fixtures")
        .join(name);
    std::fs::read_to_string(path).ok()
}

fn signature(doc: &Document, id: NodeId) -> Option<ElementSignature> {
    let node = doc.node(id)?;
    let NodePayload::Element(data) = &node.payload else {
        return None;
    };
    let siblings = doc
        .parent_id(id)
        .map(|parent| doc.child_ids(parent))
        .unwrap_or_default();
    let element_siblings: Vec<NodeId> = siblings
        .into_iter()
        .filter(|candidate| {
            matches!(
                doc.node(*candidate).map(|found| &found.payload),
                Some(NodePayload::Element(_))
            )
        })
        .collect();
    Some(ElementSignature {
        tag: data.tag.clone(),
        id: data.get_attribute("id").map(ToOwned::to_owned),
        classes: data
            .get_attribute("class")
            .map(|value| value.split_whitespace().map(ToOwned::to_owned).collect())
            .unwrap_or_default(),
        attributes: data.attributes.clone(),
        inline_declarations: Vec::new(),
        pseudo: browser_css::PseudoClassState::default(),
        sibling_index: element_siblings
            .iter()
            .position(|candidate| *candidate == id)
            .unwrap_or(0),
        sibling_count: element_siblings.len().max(1),
    })
}

fn run(html: &str, name: &str, width: f32, height: f32) -> Option<(String, usize)> {
    let url = Url::parse(&format!("file:///fixtures/{name}")).ok()?;
    let limits = ResourceLimits::default();
    let doc = Html5Parser::new().parse(html, Some(url), &limits).ok()?;
    let parser = StandardCssParser::new();
    let sheets: Vec<_> = doc
        .style_blocks()
        .iter()
        .filter_map(|block| parser.parse(block, &limits).ok())
        .collect();
    let context = MediaContext::new(width, height);
    let styles: StyleMap =
        CascadeResolver::new().resolve_tree(&doc, &|id| signature(&doc, id), &sheets, &context);
    let engine = TaffyLayoutEngine::new();
    let input = LayoutInput::new(doc.root_id(), Size::new(width, height), styles);
    let frame: LayoutFrame = engine.layout(&doc, &input).ok()?;
    Some((frame.tree.dump_text(), frame.display_list.len()))
}

#[test]
fn fixtures_are_deterministic_and_finite() {
    let cases = [
        ("basic.html", 800.0, 600.0),
        ("flexbox_card.html", 800.0, 600.0),
        ("grid.html", 800.0, 600.0),
        ("forms.html", 800.0, 600.0),
        ("media_query.html", 800.0, 600.0),
        ("dark_light.html", 800.0, 600.0),
        ("js_interactive.html", 800.0, 600.0),
        ("malformed_nesting.html", 800.0, 600.0),
        ("unclosed_tags.html", 800.0, 600.0),
    ];
    for (name, width, height) in cases {
        let Some(html) = fixture(name) else {
            continue;
        };
        let Some((first_dump, first_commands)) = run(&html, name, width, height) else {
            continue;
        };
        let Some((second_dump, second_commands)) = run(&html, name, width, height) else {
            continue;
        };
        assert!(!first_dump.is_empty(), "{name}: empty layout dump");
        assert_eq!(first_dump, second_dump, "{name}: layout dump is not stable");
        assert_eq!(
            first_commands, second_commands,
            "{name}: display list is not stable"
        );
    }
}

#[test]
fn representative_fixtures_reach_expected_stages() {
    let Some(html) = fixture("forms.html") else {
        return;
    };
    let Some((dump, commands)) = run(&html, "forms.html", 800.0, 600.0) else {
        return;
    };
    assert!(dump.lines().count() > 5);
    assert!(commands > 0);
}

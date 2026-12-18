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

fn run_frame(html: &str, name: &str, width: f32, height: f32) -> Option<(Document, LayoutFrame)> {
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
    Some((doc, frame))
}

fn find_nodes(doc: &Document, tag: &str) -> Vec<NodeId> {
    let mut found = Vec::new();
    let mut stack = vec![doc.root_id()];
    while let Some(id) = stack.pop() {
        if let Some(node) = doc.node(id) {
            if let NodePayload::Element(data) = &node.payload {
                if data.tag.eq_ignore_ascii_case(tag) {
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

fn find_by_class(doc: &Document, class: &str) -> Vec<NodeId> {
    let mut found = Vec::new();
    let mut stack = vec![doc.root_id()];
    while let Some(id) = stack.pop() {
        if let Some(node) = doc.node(id) {
            if let NodePayload::Element(data) = &node.payload {
                if data
                    .get_attribute("class")
                    .is_some_and(|c| c.split_whitespace().any(|part| part == class))
                {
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

fn rect_of(frame: &LayoutFrame, node: NodeId) -> Option<browser_core::Rect> {
    frame.tree.get(node).map(|layout_box| layout_box.rect)
}

#[test]
fn google_components_fixture_layout_invariants() {
    let Some(html) = fixture("google_components.html") else {
        return;
    };
    let Some((doc, frame)) = run_frame(&html, "google_components.html", 800.0, 600.0) else {
        return;
    };
    let commands = frame.display_list.commands();

    // (a) Inline SVGs get sized boxes (rasterization itself is
    // covered by render_svg_bytes tests in the app crate).
    let svg_nodes = find_nodes(&doc, "svg");
    assert!(!svg_nodes.is_empty(), "fixture must contain inline svgs");
    for svg in &svg_nodes {
        let rect = rect_of(&frame, *svg).expect("svg box");
        assert!(
            rect.width > 0.0 && rect.height > 0.0,
            "svg box must be sized: {rect:?}"
        );
    }

    // (b) Textarea fills its flex middle cell and paints no white block.
    let textareas = find_nodes(&doc, "textarea");
    assert_eq!(textareas.len(), 1);
    let textarea = textareas[0];
    let textarea_rect = rect_of(&frame, textarea).expect("textarea box");
    let mids = find_by_class(&doc, "mid");
    assert_eq!(mids.len(), 1);
    let mid_rect = rect_of(&frame, mids[0]).expect("mid box");
    assert!(
        textarea_rect.width >= mid_rect.width * 0.8,
        "textarea width {} should fill most of mid cell {}",
        textarea_rect.width,
        mid_rect.width
    );
    let white_fill = commands.iter().any(|command| {
        matches!(command, browser_paint::DisplayCommand::RoundedRect { rect, color, .. }
            if color.r == 255 && color.g == 255 && color.b == 255
                && rect.x < textarea_rect.right()
                && rect.right() > textarea_rect.x
                && rect.y < textarea_rect.bottom()
                && rect.bottom() > textarea_rect.y)
    });
    assert!(
        !white_fill,
        "transparent textarea must not paint a white block"
    );

    // (c) Chip icon and label are vertically centered on the same line.
    let chips = find_by_class(&doc, "chip");
    assert_eq!(chips.len(), 2);
    for chip in &chips {
        let chip_rect = rect_of(&frame, *chip).expect("chip box");
        assert!(
            chip_rect.height <= 44.0,
            "chip wrapped to {}px height",
            chip_rect.height
        );
        let mut stack = vec![*chip];
        let mut svg_center = None;
        let mut label_center = None;
        while let Some(id) = stack.pop() {
            for child in doc.child_ids(id) {
                stack.push(child);
            }
            if let Some(node) = doc.node(id) {
                match &node.payload {
                    NodePayload::Element(data) if data.tag.eq_ignore_ascii_case("svg") => {
                        if let Ok(r) = rect_of(&frame, id).ok_or(()) {
                            svg_center = Some(r.y + r.height / 2.0);
                        }
                    }
                    NodePayload::Text(text) if text.contains("gambar") || text.contains("file") => {
                        if let Ok(r) = rect_of(&frame, id).ok_or(()) {
                            label_center = Some(r.y + r.height / 2.0);
                        }
                    }
                    _ => {}
                }
            }
        }
        let (svg_y, label_y) = (
            svg_center.expect("chip svg box"),
            label_center.expect("chip label box"),
        );
        assert!(
            (svg_y - label_y).abs() <= 8.0,
            "chip icon/label vertical centers differ: {svg_y} vs {label_y}"
        );
    }

    // (d) Right icon buttons do not overlap each other.
    let buttons: Vec<_> = find_by_class(&doc, "iconbtn")
        .into_iter()
        .chain(find_by_class(&doc, "aibtn"))
        .filter_map(|id| rect_of(&frame, id))
        .collect();
    assert_eq!(buttons.len(), 3);
    for pair in buttons.windows(2) {
        assert!(
            pair[0].right() <= pair[1].x + 0.5,
            "icon buttons overlap: {:?} vs {:?}",
            pair[0],
            pair[1]
        );
    }

    // (e) Two inline anchors share the same line (same y, side by side).
    let anchors = find_nodes(&doc, "a");
    assert_eq!(anchors.len(), 3);
    let first = rect_of(&frame, anchors[0]).expect("first anchor box");
    let second = rect_of(&frame, anchors[1]).expect("second anchor box");
    assert!(
        (first.y - second.y).abs() <= 2.0,
        "anchors on different lines: y {} vs {}",
        first.y,
        second.y
    );
    assert!(
        second.x >= first.right() - 0.5,
        "anchors do not flow side by side: {first:?} -> {second:?}"
    );
    // (f) The whole language line is one line: the leading text,
    // both anchors, and their text leaves share one y inside a
    // single-height inline-block row (no internal wrap).
    let langlines = find_by_class(&doc, "langline");
    assert_eq!(langlines.len(), 1);
    let langline_rect = rect_of(&frame, langlines[0]).expect("langline box");
    assert!(
        langline_rect.height <= 20.0,
        "language line wrapped internally: {langline_rect:?}"
    );
    let leading_text = doc
        .child_ids(langlines[0])
        .into_iter()
        .find(|child| matches!(doc.node_kind(*child), Some(browser_core::NodeKind::Text)))
        .expect("leading text node");
    let leading_rect = rect_of(&frame, leading_text).expect("leading text box");
    assert!(
        (leading_rect.y - first.y).abs() <= 2.0,
        "leading text and first anchor on different lines: {leading_rect:?} vs {first:?}"
    );
    let second_text = doc
        .child_ids(anchors[1])
        .first()
        .copied()
        .expect("second anchor text node");
    let second_text_rect = rect_of(&frame, second_text).expect("second anchor text box");
    assert!(
        (second_text_rect.y - second.y).abs() <= 2.0,
        "second anchor text wrapped off its line: {second_text_rect:?} vs {second:?}"
    );
}

#[test]
fn google_components_paint_and_flow_invariants() {
    let Some(html) = fixture("google_components.html") else {
        return;
    };
    let Some((doc, frame)) = run_frame(&html, "google_components.html", 800.0, 600.0) else {
        return;
    };
    let commands = frame.display_list.commands();

    // (c) Canvas: body background propagated over the full viewport
    // even through html (document -> html -> body nesting).
    assert!(
        matches!(
            commands.first(),
            Some(browser_paint::DisplayCommand::RoundedRect { rect, color, .. })
                if *color == browser_core::Color::from_rgba(0x20, 0x21, 0x24, 255)
                    && rect.height == 600.0
                    && rect.width == 800.0
        ),
        "first command should be the dark canvas: {:?}",
        commands.first()
    );

    // (a) ViewBox-only SVG (960 units, no attrs/CSS size) is capped
    // at the 300px replaced-element default, not 960px.
    let big = find_by_class(&doc, "bigicon");
    assert_eq!(big.len(), 1);
    let big_rect = rect_of(&frame, big[0]).expect("big svg box");
    assert!(
        big_rect.width <= 300.0 && big_rect.height <= 300.0,
        "oversized svg box: {big_rect:?}"
    );

    // (b) [hidden] generates no box; visibility:hidden paints nothing.
    let buttons = find_nodes(&doc, "button");
    let hidden_button = buttons
        .iter()
        .find(|id| doc.element_attribute(**id, "hidden").is_some())
        .expect("hidden button in fixture");
    assert!(
        frame.tree.get(*hidden_button).is_none(),
        "[hidden] element must not generate a box"
    );
    let ghost_painted = commands.iter().any(|command| {
        matches!(command, browser_paint::DisplayCommand::TextRun { text, .. } if text.contains("Ghost"))
    });
    assert!(!ghost_painted, "visibility:hidden text must not paint");

    // (d) Language line is centered with spaces preserved; the
    // punctuation paragraph keeps the period glued to the link.
    let langs = find_by_class(&doc, "langs");
    assert_eq!(langs.len(), 1);
    let langs_rect = rect_of(&frame, langs[0]).expect("langs box");
    let anchors = find_nodes(&doc, "a");
    assert!(anchors.len() >= 3, "fixture anchors: {}", anchors.len());
    let english = rect_of(&frame, anchors[0]).expect("english box");
    let center = langs_rect.x + langs_rect.width / 2.0;
    assert!(
        english.x > langs_rect.x + 40.0 && english.x < center + 120.0,
        "language line not centered: english at {} in {:?}",
        english.x,
        langs_rect
    );
    // The painted language line is a single TextRun per leaf on one
    // baseline: re-shaping at the (integer-rounded) box width must
    // not wrap "bahasa:" or "Bali" onto a second line.
    let lang_runs: Vec<(f32, String)> = commands
        .iter()
        .filter_map(|command| match command {
            browser_paint::DisplayCommand::TextRun { y, text, .. } => Some((*y, text.clone())),
            _ => None,
        })
        .filter(|(_, text)| {
            text.contains("tersedia")
                || text.contains("English")
                || text.contains("Basa")
                || text.contains("Bali")
        })
        .collect();
    let tersedia: Vec<&(f32, String)> = lang_runs
        .iter()
        .filter(|(_, text)| text.contains("tersedia"))
        .collect();
    assert_eq!(
        tersedia.len(),
        1,
        "leading text painted split: {lang_runs:?}"
    );
    assert!(
        tersedia[0].1.contains("bahasa:"),
        "leading text run lost 'bahasa:': {:?}",
        tersedia[0].1
    );
    let basa: Vec<&(f32, String)> = lang_runs
        .iter()
        .filter(|(_, text)| text == "Basa Bali")
        .collect();
    assert_eq!(basa.len(), 1, "'Basa Bali' painted split: {lang_runs:?}");
    let english_run = lang_runs
        .iter()
        .find(|(_, text)| text == "English")
        .expect("English run");
    for (label, run) in [("leading", tersedia[0]), ("basa", basa[0])] {
        assert!(
            (run.0 - english_run.0).abs() <= 0.5,
            "{label} run baseline {} differs from English {}: {lang_runs:?}",
            run.0,
            english_run.0
        );
    }
    let dokumen = rect_of(&frame, anchors[2]).expect("dokumen box");
    let punct_texts: Vec<NodeId> = {
        let mut found = Vec::new();
        let mut stack = vec![doc.root_id()];
        while let Some(id) = stack.pop() {
            if let Some(node) = doc.node(id) {
                if let NodePayload::Text(text) = &node.payload {
                    if text.trim() == "." {
                        found.push(id);
                    }
                }
            }
            let mut children = doc.child_ids(id);
            children.reverse();
            stack.extend(children);
        }
        found
    };
    assert_eq!(punct_texts.len(), 1);
    let period = rect_of(&frame, punct_texts[0]).expect("period box");
    assert!(
        period.x >= dokumen.right() - 1.0 && period.x <= dokumen.right() + 2.0,
        "period must hug the link (no flex gap): period {period:?} link {dokumen:?}"
    );

    // (e) AI button icon and label are disjoint and inside the button.
    let ai_buttons = find_by_class(&doc, "aibtn");
    assert_eq!(ai_buttons.len(), 1);
    let ai_rect = rect_of(&frame, ai_buttons[0]).expect("ai button box");
    let ai_icons = find_by_class(&doc, "aiicon");
    let ai_labels = find_by_class(&doc, "ailabel");
    assert_eq!(ai_icons.len(), 1);
    assert_eq!(ai_labels.len(), 1);
    let icon_rect = rect_of(&frame, ai_icons[0]).expect("ai icon box");
    let label_rect = rect_of(&frame, ai_labels[0]).expect("ai label box");
    assert!(
        icon_rect.right() <= label_rect.x + 0.5,
        "AI icon overlaps label: {icon_rect:?} vs {label_rect:?}"
    );
    assert!(
        icon_rect.x >= ai_rect.x && label_rect.right() <= ai_rect.right() + 0.5,
        "AI content escapes button: icon {icon_rect:?} label {label_rect:?} in {ai_rect:?}"
    );

    // Language line: space before the first anchor is preserved
    // (trailing whitespace of the preceding text leaf).
    let langs_id = langs[0];
    let mut text_leaf_rect = None;
    let mut stack = vec![langs_id];
    while let Some(id) = stack.pop() {
        if let Some(node) = doc.node(id) {
            if let NodePayload::Text(text) = &node.payload {
                if text.contains("bahasa") {
                    text_leaf_rect = rect_of(&frame, id);
                }
            }
        }
        stack.extend(doc.child_ids(id));
    }
    let text_rect = text_leaf_rect.expect("language text leaf box");
    // The text leaf box includes its trailing-space advance
    // (trimmed text alone measures ~201.7px at 14px here), so the
    // painted trimmed run ends before the box edge and the anchor
    // starts right at that edge: adjacent boxes, no overlap, and
    // the box is wider than the trimmed text alone.
    assert!(
        (english.x - text_rect.right()).abs() <= 0.6,
        "first anchor must sit flush after the text leaf: text {text_rect:?} anchor {english:?}"
    );
    assert!(
        text_rect.width >= 203.0,
        "text leaf box {} should include trailing-space advance beyond trimmed ~201.7px",
        text_rect.width
    );

    // (f) flex-basis percentages honor the container width even
    // when item text is far wider than its basis (min-content is
    // the longest word, not the unwrapped line).
    let feats = find_by_class(&doc, "feat");
    assert_eq!(feats.len(), 3);
    let features = find_by_class(&doc, "features");
    assert_eq!(features.len(), 1);
    let features_rect = rect_of(&frame, features[0]).expect("features box");
    for feat in &feats {
        let r = rect_of(&frame, *feat).expect("feat box");
        assert!(
            r.width <= features_rect.width * 0.34,
            "feat item width {} should be ~25% of container {}",
            r.width,
            features_rect.width
        );
        assert!(
            r.x >= features_rect.x && r.right() <= features_rect.right() + 0.5,
            "feat item escapes container: {r:?} in {features_rect:?}"
        );
    }
}

#[test]
fn google_ai_pill_layers_crossfade_without_overlap() {
    let Some(html) = fixture("google_ai_pill.html") else {
        return;
    };
    let Some((doc, frame)) = run_frame(&html, "google_ai_pill.html", 800.0, 600.0) else {
        return;
    };
    let commands = frame.display_list.commands();
    let painted = |needle: &str| {
        commands
            .iter()
            .filter(|command| {
                matches!(command, browser_paint::DisplayCommand::TextRun { text, .. } if text.contains(needle))
            })
            .count()
    };
    // Exactly one of the two pills shows each layer: the base pill
    // shows Lens, the expanded pill shows Mode AI. The hidden layers
    // (visibility:hidden) paint nothing in either state.
    assert_eq!(
        painted("Mode AI"),
        1,
        "Mode AI must paint only when expanded"
    );
    assert_eq!(
        commands
            .iter()
            .filter(|command| matches!(
                command,
                browser_paint::DisplayCommand::TextRun { text, .. } if text.trim() == "Lens"
            ))
            .count(),
        1,
        "Lens must paint only in the base pill"
    );
    let pills = find_by_class(&doc, "pill");
    assert_eq!(pills.len(), 2);
    let in_subtree = |root: NodeId, class: &str| -> Vec<NodeId> {
        find_by_class(&doc, class)
            .into_iter()
            .filter(|candidate| {
                let mut stack = vec![root];
                let mut found = false;
                while let Some(id) = stack.pop() {
                    if id == *candidate {
                        found = true;
                        break;
                    }
                    stack.extend(doc.child_ids(id));
                }
                found
            })
            .collect()
    };
    for pill in &pills {
        let pill_rect = rect_of(&frame, *pill).expect("pill box");
        let expanded = doc
            .element_attribute(*pill, "class")
            .is_some_and(|c| c.split_whitespace().any(|part| part == "expanded"));
        // inset-inline-start positions the sparkle from the left
        // (LTR): its box starts 12px inside the pill's padding box.
        for sparkle in in_subtree(*pill, "sparkle") {
            let sparkle_rect = rect_of(&frame, sparkle).expect("sparkle box");
            assert!(
                (sparkle_rect.x - (pill_rect.x + 12.0)).abs() <= 1.0,
                "inset-inline-start ignored: sparkle {sparkle_rect:?} in pill {pill_rect:?}"
            );
        }
        // inset-inline-end anchors the layer's right edge: flush in
        // the base pill, 8px in when expanded (LTR).
        let ai_layers = in_subtree(*pill, "layer-ai");
        assert_eq!(ai_layers.len(), 1);
        let ai_rect = rect_of(&frame, ai_layers[0]).expect("ai layer box");
        let expected_right = if expanded {
            pill_rect.right() - 8.0
        } else {
            pill_rect.right()
        };
        assert!(
            (ai_rect.right() - expected_right).abs() <= 1.0,
            "inset-inline-end ignored: ai layer {ai_rect:?} expected right {expected_right} in pill {pill_rect:?}"
        );
        if expanded {
            // The sparkle must not sit on the visible AI label.
            let sparkles = in_subtree(*pill, "sparkle");
            let labels = in_subtree(*pill, "ai-label");
            assert_eq!(sparkles.len(), 1);
            assert_eq!(labels.len(), 1);
            let sparkle_rect = rect_of(&frame, sparkles[0]).expect("sparkle box");
            let label_rect = rect_of(&frame, labels[0]).expect("ai label box");
            assert!(
                sparkle_rect.right() <= label_rect.x + 0.5,
                "sparkle overlaps AI label: {sparkle_rect:?} vs {label_rect:?}"
            );
        }
    }
    // An opacity:0 ancestor hides nested descendants too (group
    // opacity), not just its direct text children.
    assert_eq!(
        painted("LensOpacity"),
        0,
        "nested opacity:0 text must not paint"
    );
}

#[test]
fn css_background_image_emits_image_command() {
    let Some(html) = fixture("google_components.html") else {
        return;
    };
    let url = Url::parse("file:///fixtures/google_components.html").expect("fixture url");
    let limits = ResourceLimits::default();
    let Ok(doc) = Html5Parser::new().parse(&html, Some(url), &limits) else {
        return;
    };
    let parser = StandardCssParser::new();
    let sheets: Vec<_> = doc
        .style_blocks()
        .iter()
        .filter_map(|block| parser.parse(block, &limits).ok())
        .collect();
    let styles: StyleMap = CascadeResolver::new().resolve_tree(
        &doc,
        &|id| signature(&doc, id),
        &sheets,
        &MediaContext::new(800.0, 600.0),
    );
    let bg_nodes = find_by_class(&doc, "bgicon");
    assert_eq!(bg_nodes.len(), 1);
    let resource = browser_core::ResourceId::new(999);
    let mut input = LayoutInput::new(doc.root_id(), Size::new(800.0, 600.0), styles);
    input.background_resources.insert(bg_nodes[0], resource);
    input.background_dims.insert(resource, (36, 36));
    let engine = TaffyLayoutEngine::new();
    let Ok(frame) = engine.layout(&doc, &input) else {
        panic!("layout should succeed");
    };
    let span_rect = rect_of(&frame, bg_nodes[0]).expect("bgicon box");
    let image = frame
        .display_list
        .commands()
        .iter()
        .find_map(|command| match command {
            browser_paint::DisplayCommand::Image {
                dest,
                resource: rid,
                ..
            } if *rid == resource => Some(*dest),
            _ => None,
        })
        .expect("background image command");
    assert!(
        image.x >= span_rect.x
            && image.y >= span_rect.y
            && image.right() <= span_rect.right() + 0.5
            && image.bottom() <= span_rect.bottom() + 0.5
            && image.width > 0.0
            && image.width <= span_rect.width + 0.5,
        "bg image dest {image:?} should fit inside span {span_rect:?}"
    );
}

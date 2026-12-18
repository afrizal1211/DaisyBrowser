//! Lightweight pipeline benchmarks for the Phase 11 baseline.
//!
//! Run with `CARGO_BUILD_JOBS=4 cargo bench -p browser --bench pipeline`.
//! The numbers are a local baseline, not a release gate by themselves.

use std::collections::BTreeMap;
use std::hint::black_box;

use browser_core::{DomTree, NodeId, ResourceLimits, Size, Url};
use browser_css::{CascadeResolver, CssParser, ElementSignature, MediaContext, StandardCssParser};
use browser_dom::{Document, ElementData, Html5Parser, HtmlParser, NodePayload};
use browser_layout::{LayoutEngine, LayoutInput, TaffyLayoutEngine};
use browser_paint::DisplayCommand;
use criterion::{criterion_group, criterion_main, Criterion};

fn sample_html(elements: usize) -> String {
    let mut html = String::from("<!doctype html><html><body>");
    for index in 0..elements {
        html.push_str("<div class=\"card\" id=\"n");
        html.push_str(&index.to_string());
        html.push_str("\"><p>hello <b>world</b> ");
        html.push_str(&index.to_string());
        html.push_str("</p></div>");
    }
    html.push_str("</body></html>");
    html
}

fn sample_css(rules: usize) -> String {
    let mut css = String::new();
    for index in 0..rules {
        css.push_str(".card:nth-child(");
        css.push_str(&(index % 7 + 1).to_string());
        css.push_str(") { color: #123456; margin: 2px; padding: 1px 2px; }");
        css.push_str("#n");
        css.push_str(&index.to_string());
        css.push_str(" { font-size: 14px; }");
    }
    css
}

fn dense_document(
    elements: usize,
) -> Option<(Document, BTreeMap<NodeId, browser_css::ComputedStyle>)> {
    let url = Url::parse("https://bench.invalid/").ok()?;
    let mut document = Document::with_default_limits(Some(url));
    let root = document.root_id();
    let mut styles = BTreeMap::new();
    styles.insert(root, browser_css::ComputedStyle::default());
    for _ in 0..elements {
        let id = document
            .append_child(
                root,
                NodePayload::Element(ElementData::new("div", BTreeMap::new())),
            )
            .ok()?;
        styles.insert(id, browser_css::ComputedStyle::default());
    }
    Some((document, styles))
}

fn signature(tag: &str) -> ElementSignature {
    ElementSignature {
        tag: tag.to_owned(),
        ..ElementSignature::default()
    }
}

fn estimate_display_list(list: &browser_paint::DisplayList) -> usize {
    let mut bytes = 0usize;
    for command in list.commands() {
        bytes = bytes.saturating_add(std::mem::size_of_val(command));
        if let DisplayCommand::TextRun { text, .. } = command {
            bytes = bytes.saturating_add(text.len());
        }
    }
    bytes
}

fn bench_html(c: &mut Criterion) {
    let html = sample_html(5000);
    let parser = Html5Parser::new();
    let limits = ResourceLimits::default();
    c.bench_function("html_parse_5k", |b| {
        b.iter(|| {
            let _ = parser.parse(black_box(&html), None, &limits);
        });
    });
}

fn bench_css(c: &mut Criterion) {
    let css = sample_css(2000);
    let parser = StandardCssParser::new();
    let limits = ResourceLimits::default();
    c.bench_function("css_parse_4k_rules", |b| {
        b.iter(|| {
            let _ = parser.parse(black_box(&css), &limits);
        });
    });

    let Some((document, _)) = dense_document(500) else {
        return;
    };
    let Ok(sheet) = parser.parse(&css, &limits) else {
        return;
    };
    let sheets = vec![sheet];
    let context = MediaContext::new(1024.0, 768.0);
    let resolver = CascadeResolver::new();
    c.bench_function("css_cascade_500_nodes", |b| {
        b.iter(|| {
            let _ = resolver.resolve_tree(
                &document,
                &|id| {
                    let tag = match document.node_kind(id) {
                        Some(browser_core::NodeKind::Element) => "div",
                        _ => "p",
                    };
                    Some(signature(tag))
                },
                &sheets,
                &context,
            );
        });
    });
}

fn bench_layout(c: &mut Criterion) {
    let Some((document, styles)) = dense_document(1000) else {
        return;
    };
    let engine = TaffyLayoutEngine::new();
    let input = LayoutInput::new(document.root_id(), Size::new(1024.0, 768.0), styles);
    c.bench_function("layout_1000_nodes", |b| {
        b.iter(|| {
            let _ = engine.layout(black_box(&document), black_box(&input));
        });
    });
}

fn bench_display_list(c: &mut Criterion) {
    let Some((document, styles)) = dense_document(1000) else {
        return;
    };
    let engine = TaffyLayoutEngine::new();
    let input = LayoutInput::new(document.root_id(), Size::new(1024.0, 768.0), styles);
    let Ok(frame) = engine.layout(&document, &input) else {
        return;
    };
    c.bench_function("display_list_memory_estimate", |b| {
        b.iter(|| black_box(estimate_display_list(&frame.display_list)));
    });
}

criterion_group!(
    benches,
    bench_html,
    bench_css,
    bench_layout,
    bench_display_list
);
criterion_main!(benches);

#![no_main]

//! CSS parsing and cascade resolution fuzz target.
//!
//! Invariants: never panic on arbitrary input. Inputs above the
//! 64 KiB byte cap are ignored before parsing. Stylesheet size is
//! additionally capped by conservative `ResourceLimits` (64 KiB,
//! 2000 rules, nesting depth 16). Rule iteration and cascade
//! resolution are bounded to the rule cap and a single synthetic
//! element. Parse errors are expected outcomes and are ignored.

use browser_core::ResourceLimits;
use browser_css::{
    CascadeResolver, CssParser, ElementSignature, MediaContext, StandardCssParser, StyleResolver,
};
use libfuzzer_sys::fuzz_target;

const MAX_INPUT_BYTES: usize = 65_536;
const MAX_RULES_VISITED: usize = 2_000;

fuzz_target!(|data: &[u8]| {
    if data.len() > MAX_INPUT_BYTES {
        return;
    }
    let text = String::from_utf8_lossy(data);
    let limits = ResourceLimits {
        max_css_bytes: 65_536,
        max_css_rules: 2_000,
        max_css_nesting_depth: 16,
        ..Default::default()
    };
    let parser = StandardCssParser::new();
    let _ = parser.parse_declarations(&text);
    if let Ok(sheet) = parser.parse(&text, &limits) {
        for rule in sheet.rules().iter().take(MAX_RULES_VISITED) {
            let _ = rule.specificity;
            let _ = rule.selector.len();
            let _ = rule.declarations.len();
            let _ = rule.order;
        }
        let signature = ElementSignature {
            tag: "div".to_owned(),
            classes: vec!["a".to_owned()],
            ..Default::default()
        };
        let ctx = MediaContext::new(800.0, 600.0);
        let sheets = vec![sheet];
        let _ = CascadeResolver::new().resolve(&signature, &sheets, &ctx);
    }
});

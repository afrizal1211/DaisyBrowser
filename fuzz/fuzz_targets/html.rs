#![no_main]

//! HTML parsing fuzz target.
//!
//! Invariants: never panic on arbitrary input. Inputs above the
//! 64 KiB byte cap are ignored before parsing. DOM size is capped
//! by conservative `ResourceLimits` (2000 nodes, depth 64) on top
//! of the byte cap, and the post-parse walk visits at most the
//! node cap. Parse errors, including limit errors, are expected
//! outcomes and are ignored.

use browser_core::{DomTree, ResourceLimits};
use browser_dom::Html5Parser;
use libfuzzer_sys::fuzz_target;

const MAX_INPUT_BYTES: usize = 65_536;
const MAX_VISITED_NODES: usize = 2_000;

fuzz_target!(|data: &[u8]| {
    if data.len() > MAX_INPUT_BYTES {
        return;
    }
    let text = String::from_utf8_lossy(data);
    let limits = ResourceLimits {
        max_dom_nodes: 2_000,
        max_dom_depth: 64,
        ..Default::default()
    };
    if let Ok(doc) = Html5Parser::new().parse_str(&text, &limits) {
        let root = doc.root_id();
        // Bounded by the 64 KiB input cap: text content cannot grow
        // beyond the parsed text by more than concatenation overhead.
        let _ = doc.text_content(root);
        let _ = doc.node_count();
        let mut visited: usize = 0;
        let mut stack = vec![root];
        while let Some(id) = stack.pop() {
            if visited >= MAX_VISITED_NODES {
                break;
            }
            visited = visited.saturating_add(1);
            for child in doc.child_ids(id) {
                stack.push(child);
            }
        }
        let _ = visited;
    }
});

//! Fase 0 stub for HTML handling.
//!
//! Placeholder exercise only: no HTML parser is wired into this isolated
//! crate yet. This target counts tag brackets and reports byte length
//! against the documented DOM limits (100k nodes, 256 depth) as plain
//! numbers; it performs no real parsing. It must exit 0 and never panic
//! on arbitrary input bytes.

use std::io::{self, Read, Write};

// Documented limits from browser-core ResourceLimits (for reporting only).
const MAX_DOM_NODES: usize = 100_000;
const MAX_DOM_DEPTH: usize = 256;

fn main() {
    let mut buf: Vec<u8> = Vec::new();
    // Bounded read: never buffer unbounded stdin.
    if io::stdin().take(2 * 1024 * 1024 + 1).read_to_end(&mut buf).is_err() {
        return;
    }
    let text = String::from_utf8_lossy(&buf);

    let mut open_angle: usize = 0;
    let mut close_angle: usize = 0;
    for ch in text.chars() {
        match ch {
            '<' => open_angle = open_angle.saturating_add(1),
            '>' => close_angle = close_angle.saturating_add(1),
            _ => {}
        }
    }
    let lower = text.to_ascii_lowercase();
    let has_doctype = lower.contains("<!doctype");
    let has_html = lower.contains("<html");
    let has_body = lower.contains("<body");

    // Naive depth estimate: '<' count minus '>' count, floored at zero.
    let depth_est = open_angle.saturating_sub(close_angle);

    let line = format!(
        "html-stub bytes={} open={} close={} depth_est={} doctype={} html={} body={} node_cap={} depth_cap={}\n",
        buf.len(), open_angle, close_angle, depth_est, has_doctype, has_html, has_body,
        MAX_DOM_NODES, MAX_DOM_DEPTH
    );
    match io::stdout().write_all(line.as_bytes()) {
        Ok(()) => {}
        Err(_) => {}
    }
}

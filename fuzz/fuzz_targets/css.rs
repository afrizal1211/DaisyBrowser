//! Fase 0 stub for CSS handling.
//!
//! Placeholder exercise only: no CSS parser is wired into this isolated
//! crate yet. This target counts braces and reports byte length against
//! the documented CSS limits (4 MiB, 50k rules, nesting depth 64) as
//! plain numbers; it performs no real parsing. It must exit 0 and never
//! panic on arbitrary input bytes.

use std::io::{self, Read, Write};

// Documented limits from browser-core ResourceLimits (for reporting only).
const MAX_CSS_BYTES: usize = 4 * 1024 * 1024;
const MAX_CSS_RULES: usize = 50_000;
const MAX_CSS_NESTING: usize = 64;

fn main() {
    let mut buf: Vec<u8> = Vec::new();
    // Bounded read: at most the documented CSS byte cap + 1.
    if io::stdin()
        .take(u64::try_from(MAX_CSS_BYTES).unwrap_or(u64::MAX))
        .read_to_end(&mut buf)
        .is_err()
    {
        return;
    }
    let text = String::from_utf8_lossy(&buf);

    // Track brace balance and maximum nesting depth seen so far.
    let mut rules: usize = 0;
    let mut depth: usize = 0;
    let mut max_depth: usize = 0;
    for ch in text.chars() {
        match ch {
            '{' => {
                rules = rules.saturating_add(1);
                depth = depth.saturating_add(1);
                if depth > max_depth {
                    max_depth = depth;
                }
            }
            '}' => {
                depth = depth.saturating_sub(1);
            }
            _ => {}
        }
    }

    let line = format!(
        "css-stub bytes={} rules={} max_nesting={} byte_cap={} rule_cap={} nesting_cap={}\n",
        buf.len(), rules, max_depth, MAX_CSS_BYTES, MAX_CSS_RULES, MAX_CSS_NESTING
    );
    match io::stdout().write_all(line.as_bytes()) {
        Ok(()) => {}
        Err(_) => {}
    }
}

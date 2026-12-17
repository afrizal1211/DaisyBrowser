//! Fase 0 stub for URL handling.
//!
//! Placeholder exercise only: the real `url` crate is not wired into this
//! isolated crate yet. This target counts scheme-like prefixes manually so
//! the binary exists and runs today; it says nothing about real URL parsing.
//! It must exit 0 and never panic on arbitrary input bytes.

use std::io::{self, Read, Write};

fn main() {
    let mut buf: Vec<u8> = Vec::new();
    // Bounded read: never buffer unbounded stdin.
    if io::stdin().take(64 * 1024 + 1).read_to_end(&mut buf).is_err() {
        return;
    }
    let text = String::from_utf8_lossy(&buf);

    // Split on "://". Every piece except the last is followed by "://", so
    // its tail (after the last whitespace) is a scheme-like prefix: must be
    // non-empty, start with an ASCII letter, then letters/digits/+/-/. only.
    // Placeholder check; replace with url::Url::parse once wired in.
    let pieces: Vec<&str> = text.split("://").collect();
    let mut schemes: usize = 0;
    let mut valid: usize = 0;
    if pieces.len() > 1 {
        schemes = pieces.len() - 1;
        for piece in &pieces[..pieces.len() - 1] {
            let scheme = match piece
                .rsplit(|c: char| c.is_whitespace())
                .next()
            {
                Some(s) => s,
                None => "",
            };
            let first_ok = match scheme.bytes().next() {
                Some(b) => b.is_ascii_alphabetic(),
                None => false,
            };
            let rest_ok = scheme
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'+' || b == b'-' || b == b'.');
            if first_ok && rest_ok && !scheme.is_empty() {
                valid = valid.saturating_add(1);
            }
        }
    }

    let line = format!(
        "url-stub bytes={} schemes={} valid_schemes={}\n",
        buf.len(),
        schemes,
        valid
    );
    match io::stdout().write_all(line.as_bytes()) {
        Ok(()) => {}
        Err(_) => {}
    }
}

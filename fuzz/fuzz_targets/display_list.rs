//! Fase 0 stub for display-list handling.
//!
//! Placeholder exercise only: browser-paint is not wired into this
//! isolated crate yet. The first four input bytes are read as a
//! little-endian command count, capped at 10,000, and "drawn"
//! arithmetically (a saturating checksum). Shorter inputs fall back to
//! their byte length. It must exit 0 and never panic on arbitrary bytes.

use std::io::{self, Read, Write};

const MAX_COMMANDS: u32 = 10_000;

fn main() {
    let mut buf: Vec<u8> = Vec::new();
    // Bounded read: never buffer unbounded stdin.
    if io::stdin().take(1024 * 1024 + 1).read_to_end(&mut buf).is_err() {
        return;
    }
    // Lossy view kept for symmetry with the other stubs; the count below
    // intentionally works on raw bytes.
    let lossy_len = String::from_utf8_lossy(&buf).len();

    let requested: u32 = match buf.get(..4) {
        Some(head) => {
            let mut word = [0u8; 4];
            for (slot, byte) in word.iter_mut().zip(head.iter()) {
                *slot = *byte;
            }
            u32::from_le_bytes(word)
        }
        None => buf.len() as u32,
    };
    let count = requested.min(MAX_COMMANDS);

    // Arithmetic stand-in for painting `count` commands.
    let mut checksum: u64 = 0;
    let mut i: u32 = 0;
    while i < count {
        checksum = checksum.saturating_add(u64::from(i % 251));
        i = i.saturating_add(1);
    }

    let line = format!(
        "display-list-stub bytes={} lossy_len={} requested={} drawn={} checksum={} cap={}\n",
        buf.len(), lossy_len, requested, count, checksum, MAX_COMMANDS
    );
    match io::stdout().write_all(line.as_bytes()) {
        Ok(()) => {}
        Err(_) => {}
    }
}

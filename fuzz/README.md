# fuzz — isolated stub crate (Fase 0)

## What this is

Plain stdin-driven binaries that exercise only limit arithmetic and
byte counting. They exist so the harness shape (inputs in, exit 0, never
panic) is in place before any real parser is wired in. They are not
coverage-guided fuzzers yet and they parse nothing for real.

| Binary | Input | Stub exercise |
| --- | --- | --- |
| `url` | arbitrary bytes | Counts scheme-like prefixes before `://` manually (placeholder until the `url` crate is wired in). |
| `html` | arbitrary bytes | Counts `<` / `>` and reports size against the 100k-node / 256-depth DOM caps. |
| `css` | arbitrary bytes | Counts `{` rules and max brace nesting against the 4 MiB / 50k-rule / depth-64 CSS caps. |
| `display_list` | arbitrary bytes | Reads the first 4 bytes as a little-endian count capped at 10,000 and "draws" arithmetically. |

Every target must exit 0 and never panic on arbitrary input. That is the
whole Fase 0 contract; output text is diagnostic only.

## Isolation rationale

`fuzz/Cargo.toml` carries its own empty `[workspace]` table and is
excluded from the root workspace. Fuzz targets link heavy instrumentation
(`libfuzzer-sys`, sanitizer runtimes) once adopted; keeping them isolated
means a normal `cargo build` / `cargo test` of the browser workspace never
pays for, or breaks because of, fuzz-only dependencies. The stub crate
also has no external dependencies today, so it builds identically
everywhere with zero downloads.

## Building and running today

From the repository root:

    cargo run --manifest-path fuzz/Cargo.toml --bin url < some-input
    cargo run --manifest-path fuzz/Cargo.toml --bin html < some-input
    cargo run --manifest-path fuzz/Cargo.toml --bin css < some-input
    cargo run --manifest-path fuzz/Cargo.toml --bin display_list < some-input

Each binary reads all of stdin and prints one summary line to stdout.

## Future cargo-fuzz adoption

1. Add `libfuzzer-sys` as a dependency of this crate (still isolated).
2. Add `harness = false` to each `[[bin]]` entry and convert `fn main()`
   bodies to the `fuzz_target!` macro form:
   `fuzz_target!(|data: &[u8]| { /* exercise */ });`
3. Wire the real workspace crates (`browser-net` URL validation,
   `browser-dom`, `browser-css`, `browser-paint`) as path dependencies and
   feed inputs to the real entry points instead of the stubs.
4. Install `cargo-fuzz` and run, for example:
   `cargo fuzz run url` (from this `fuzz/` directory).
5. Keep the Fase 0 invariants: arbitrary bytes in, no panic, limits from
   `browser-core` `ResourceLimits` enforced by the library code under test.

## Corpus notes

Seed inputs come from `../fixtures/` (`index.html`, `style.css`): feed
them through the `html` and `css` binaries first, then minimize mutations
found by future fuzz runs back into seed files there. The fixtures use no
network references beyond each other and a placeholder image path, so
they are safe to commit and to replay offline.

# fuzz — coverage-guided fuzz targets (cargo-fuzz / libFuzzer)

## Purpose

Random and mutated inputs are fed to the real parsers and paint
backend to find panics, hangs, and unbounded allocations before
they reach users. Every target must **never panic** on arbitrary
bytes: a panic, abort, or timeout reported by libFuzzer is a bug
in the library code under test, not in the target. Targets are
written defensively to that end — all indexing goes through
checked `get` reads, conversions are lossy, and every allocation
is bounded before it happens (no `unwrap`/`expect`/`panic`).

This crate is converted from the Fase 0 stdin stubs and uses
[`libfuzzer-sys`](https://github.com/rust-fuzz/libfuzzer) 0.4 with
the `fuzz_target!` macro and `harness = false` bins.

## Isolation

`fuzz/Cargo.toml` carries its own empty `[workspace]` table and
is excluded from the root workspace. Fuzz targets link sanitizer
instrumentation and the libFuzzer runtime; isolation means a
normal stable `cargo build` / `cargo test` of the browser
workspace never pays for, or breaks because of, fuzz-only
dependencies. Fuzz builds require **nightly** (see below).

## Prerequisites

- Nightly Rust toolchain (libFuzzer needs sanitizer coverage
  passes that are stable-incompatible).
- `cargo-fuzz`: `cargo install cargo-fuzz`
- The `rust-src` component for the nightly toolchain
  (sanitizer runtime sources): `rustup component add rust-src --toolchain nightly`

## Targets and limits

Every target first rejects inputs above a **64 KiB byte cap**
(the same cap is passed as `-max_len=65536` to libFuzzer in CI).
Nothing allocates proportional to unbounded input. Limits are
deliberately conservative — well below production defaults — so
runs are fast, deterministic, and cannot false-OOM: the goal is
finding parser/paint bugs, not stress-testing the large-input
paths (those are covered by the production `ResourceLimits`
tests in the library crates).

| Target | Exercises | Conservative limits |
| --- | --- | --- |
| `url` | `browser_core::Url::parse` (plus `https://` fallback for inputs under 4 KiB with no scheme), `browser_net::validate_http_url`, `FetchRequest::get`/`header`, `is_sensitive_header` on static names | 64 KiB input cap |
| `html` | `browser_dom::Html5Parser::parse_str`, bounded tree walk via `child_ids`, `text_content` | 64 KiB input; DOM 2000 nodes / depth 64; walk visits ≤ 2000 nodes |
| `css` | `browser_css::StandardCssParser::parse` + `parse_declarations`, rule/specificity iteration, `CascadeResolver::resolve` on one synthetic element (`div.a`, 800x600 media) | 64 KiB input; CSS 2000 rules / nesting depth 16 |
| `display_list` | Deterministic bytes→`DisplayList` construction, `browser_paint::cpu::CpuRenderer::render` and `render_to_owned_pixmap` on a 64x64 pixmap, one pre-registered 1x1 red image | 64 KiB input, ≥ 8 bytes; ≤ 100 commands of 24 bytes; floats sanitized (non-finite → 0, position clamp ±1000, size clamp 0..800) |

The `display_list` input layout (little-endian) is documented in
the target's module doc comment: `u16` count header, then
24-byte chunks (kind byte `% 5`, four `f32`, color/text bytes,
aux and selector bytes). The CPU renderer is built once per
process (`OnceLock`); system font loading and the fixed image
registration happen in that one-time init, so rendering itself
allocates only the 64x64 pixmap and clip masks per command.

Deliberately **no** `browser-layout` / taffy / cosmic-text
dependencies: `display_list` exercises `browser-paint` directly,
keeping the fuzz build graph light and headless-friendly.

## Running locally

From this `fuzz/` directory:

    cargo fuzz list
    cargo fuzz run url corpus/url -- -max_total_time=60 -max_len=65536 -timeout=10
    cargo fuzz run html corpus/html -- -max_total_time=60 -max_len=65536 -timeout=10

CLI form: `cargo fuzz run <target> [<corpus_dir>] -- [<libFuzzer args>]`.
Without a corpus dir, cargo-fuzz uses/creates its own corpus
under `fuzz/corpus/<target>/` (the directory passed here is the
seed corpus committed in this repo).

### Triage

Crashes and timeouts land in `fuzz/artifacts/<target>/`:

    cargo fuzz run <target> fuzz/artifacts/<target>   # reproduce
    # or, with the raw artifact file:
    cargo fuzz run <target> -- fuzz/artifacts/<target>/<crash-file>

Keep the reproducing input as a regression seed (see below).

## Corpus layout and adding seeds

- `corpus/url/` — `seed-001`..`seed-005`: single URLs (valid,
  spaces, `javascript:`, `file:`, embedded credentials).
- `corpus/html/` — copies of `fixtures/` HTML files
  (`basic`, `styles`, `malformed_nesting`, `unclosed_tags`,
  `layout_basic`, `layout_flex`, `long_document`).
- `corpus/css/` — copies of `fixtures/` CSS files
  (`style`, `media_query`, `cascade_override`, `malformed_css`).
- `corpus/display_list/` — `seed-001.bin`..`seed-003.bin`:
  deterministic binary seeds (mixed kinds with Push/Pop pairs
  and a `TextRun "hi"`; extreme floats NaN/∞/out-of-range;
  empty list), each under 256 bytes. Generate variants with the
  24-byte chunk layout from the target doc comment.

To add seeds: copy new fixture-derived inputs into the matching
`corpus/<target>/` directory, and after a local run minimize
mutations back into seeds with:

    cargo fuzz cmin <target>

## CI

`.github/workflows/fuzz.yml` runs all four targets weekly
(Mondays 03:00 UTC) and on manual dispatch, 120 s per target
matrix leg with `-max_len=65536 -timeout=10 -rss_limit_mb=1024`.
Crash artifacts are uploaded only on failure.
Stable `cargo test` never builds these targets.

## Known limitations

- libFuzzer targets need **nightly** Rust; stable builds do not
  compile them (hence the isolated crate).
- `display_list` exercises the CPU paint backend only. The GPU
  backend needs a surface/device and is not fuzzable headless.
- `TextRun` rendering depends on a system font being found by
  `CpuRenderer::load_system_font`; without one, text commands
  are documented no-ops and that path gets less coverage.
  CI runners ship common system fonts, so this is normally fine.
- Fuzzing hunts panics/hangs/OOM on unauthorized input shape;
  it does not fuzz network or filesystem behavior.

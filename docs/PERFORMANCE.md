# Performance Baseline

Measured on the Phase 11 branch with
`CARGO_BUILD_JOBS=4 cargo bench -p browser --bench pipeline -- --quick`.
Values are criterion point estimates; they are a local baseline, not a
release gate.

## Environment

- Linux, Bazzite KDE Plasma 6 on Wayland (reference machine class)
- CPU-only benchmark path (`backend-cpu` default)
- Rust toolchain as pinned by the workspace lockfile

## Baseline (before Phase 11 optimizations)

| Benchmark | Time | Notes |
| --- | --- | --- |
| `html_parse_5k` | 13.28 ms | 5,000 nested `div`/`p`/`b` elements |
| `css_parse_4k_rules` | 5.11 ms | 2,000 generated rules, two selectors each |
| `css_cascade_500_nodes` | 226.03 ms | 500 nodes against the generated stylesheet; largest outlier |
| `layout_1000_nodes` | 1.25 ms | taffy on 1,000 flat block nodes |
| `display_list_memory_estimate` | ~0.36 ns | command-size walk; near timer resolution |

## After Phase 11 optimizations

Same command, same machine class. Quick mode has visible run-to-run noise;
treat these as directional.

| Benchmark | Before | After | Delta |
| --- | --- | --- | --- |
| `html_parse_5k` | 13.28 ms | 12.63 ms | -4.9% |
| `css_parse_4k_rules` | 5.11 ms | 4.93 ms | -3.6% |
| `css_cascade_500_nodes` | 226.03 ms | 205.98 ms | -8.9% |
| `layout_1000_nodes` | 1.25 ms | 1.21 ms | -3.2% |
| `display_list_memory_estimate` | ~0.36 ns | ~0.25 ns | below timer resolution |

The largest real gain is display-list culling on long pages: command count
now scales with the visible region instead of document height. The shaping
memo is per engine, so it helps repeated passes but not a fresh engine per
iteration.

## Follow-up targets

- The cascade benchmark dominates. Investigate selector matching and
  per-element allocation before touching layout or paint.
- Re-run the same command after each optimization and record the delta
  in this file.
- Frame-budget work (165 Hz, 6.06 ms) needs the window/GPU path on the
  reference machine; these headless numbers only measure parsing,
  cascade, layout, and display-list bookkeeping.

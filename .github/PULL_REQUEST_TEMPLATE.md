## Summary

<!-- What changed and why. Link the phase, queue, or issue. -->

## Phase / Queue

- Phase:
- Queue:
- Roadmap section:

## Verification

- [ ] `cargo fmt --all -- --check`
- [ ] `cargo clippy --workspace --all-targets -- -D warnings`
- [ ] `cargo test --workspace`
- [ ] Window path: `cargo clippy/test -p browser --features window`
- [ ] Fuzz smoke for changed parsers or JS bridge
- [ ] GPU / Windows CI where applicable

## Architecture invariants

- [ ] `browser-css` does not depend on `browser-dom`
- [ ] `browser-layout` imports `browser-paint` with `default-features = false`
- [ ] `browser-ui` does not import `wgpu` or `browser-layout`
- [ ] `browser-paint` does not depend on `winit`
- [ ] `StyleMap`/`LayoutTree` stay deterministic (`BTreeMap`)
- [ ] `DisplayCommand` stays `#[non_exhaustive]`
- [ ] `LowPower` default, `HighPerformance` explicit override
- [ ] Chrome stays transparent glass
- [ ] `CARGO_BUILD_JOBS=4` and committed `Cargo.lock`
- [ ] No `unwrap()`/`expect()`/`panic!()` on untrusted input

## Risk and rollback

<!-- Security impact, resource impact, and how to revert. -->

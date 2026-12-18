# Changelog

All notable changes to this project are documented here. The format is
based on Keep a Changelog, and the project follows Semantic Versioning.

## [Unreleased]

### Added

- Phase 7 sandboxed JavaScript: `rquickjs` backend in `browser-js` with a
  deadline interrupt handler, heap/stack caps, bounded timers, fetches,
  console output, listeners, and DOM mutations.
- Explicit `JsHost` capability bridge, `JsLimits`, `JsEngine`, and
  `QuickJsEngine` contracts.
- DOM script-host mutation APIs in `browser-dom`.
- Window worker script execution for inline and external classic scripts,
  with page-initiated fetches, same-origin checks, and sensitive response
  header filtering.
- `js_eval` fuzz target and an interactive HTML/JS fixture.
- Architecture notes for the JavaScript sandbox and event loop.

### Security

- QuickJS `std`/`os` modules, filesystem loader, process, environment, and
  socket access are not registered.
- Script fetches are same-origin checked and routed through the SSRF guard
  as page-initiated requests.
- Interrupt handling cannot deadlock on the shared sandbox state.

## [0.1.0]

Initial tagged baseline (Phases 0-5): workspace contracts, network and
storage, HTML/CSS parsing, Taffy layout, CPU/GPU paint backends, glass chrome
UI, window worker, cookies, SSRF guard, and cargo-fuzz targets.

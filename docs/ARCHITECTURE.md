# Architecture

## Overview

This workspace is a Rust desktop browser developed in phases. Phase 0 freezes
crate boundaries, value types, object-safe traits, limits, and build hygiene
before real parsers, layout, networking, and rendering engines are filled in.

The rendering pipeline is intentionally separated:

1. `browser-dom` parses and owns the DOM tree.
2. `browser-css` parses stylesheets and resolves computed styles without
   depending on the DOM crate.
3. `browser-layout` joins DOM and CSS concepts: it takes a DOM tree, a
   computed-style map, and a viewport, and produces layout boxes plus a
   display list.
4. `browser-paint` consumes the display list and presents frames with either
   a CPU (`tiny-skia`) or GPU (`wgpu`) backend.
5. `browser-ui` owns browser chrome (tabs, navigation affordances, theme,
   focus, scroll state) and talks to the page through backend-neutral
   traits. It does not depend on `wgpu` or on `browser-layout`.
6. `browser-net` fetches resources over HTTP(S), with cookie, cache, and
   image-decoding support.
7. `browser-storage` persists preferences, bookmarks, history, and session
   state behind a `StorageBackend` trait.
8. `browser-js` is a stub script-engine trait in Phase 0; a null engine is
   provided and a real engine arrives in a later phase.
9. `apps/browser` is the binary crate (Phase 0: CLI stub only; the
   windowing layer arrives in a later phase). Target environment:
   Bazzite KDE Plasma 6 on Wayland, 1920x1080 up to 165 Hz, Intel UHD
   via ANV and RTX 3050 Ti via the NVIDIA open driver; Windows x86_64 is
   a portability target.

## Crate DAG

Dependencies, bottom to top. `browser-core` is the shared vocabulary crate:
identifiers (`TabId`, `NodeId`, `ResourceId`), geometry and colour types
(`Color`, `Size`, `Rect`, `EdgeSizes`), `ResourceLimits`, `CoreError`, the
fetch request/response and decoded-image types, bookmarks, history entries,
UI preferences, the `StorageStore` trait, navigation commands/events, DOM
node kinds, and the object-safe `DomTree` trait. It has no workspace
dependencies; `tokio` is an optional dependency behind the `async-rt`
feature.

| Crate | Workspace dependencies | Notes |
| --- | --- | --- |
| `browser-core` | none (`thiserror`, `url`; optional `tokio` under `async-rt`) | Shared types, limits, error enum, `DomTree` trait. |
| `browser-net` | `browser-core` (`async-rt`), `reqwest` (rustls, stream), `http`, `image` (png/jpeg/webp/gif), `futures-util`, `tracing`, `bytes` | `BoxFuture`, `NetError`, `validate_http_url`, `RawHttpResponse`, `CacheEntry`, `HttpTransport`, `CookieJar`, `ResponseCache`, `ImageDecoder`, `NetClient`; Fase 1: `ReqwestTransport`, `TabbedNetClient`, `TabCookieJars`, `ByteLruCache`, `ImageCrateDecoder`, manual redirect loop; test doubles under `cfg(test)` / feature `test-support`. |
| `browser-storage` | `browser-core` (default features off), `serde` (derive), `serde_json` | Schema envelope v1, sanitized DTOs, `StorageBackend`, `InMemoryStorage`; Fase 1: `JsonStore` (typed JSON + retention) and `FsStorageBackend` (atomic disk writes). |
| `browser-dom` | `browser-core` | `DomError`, arena-backed `Document` implementing `DomTree`; Fase 2: `Html5Parser` (custom tolerant tokenizer/tree-builder) + internal `builder` helpers. |
| `browser-css` | `browser-core` only | `CssError`, `Specificity`, typed property enums, `ComputedStyle`, `StyleMap`; Fase 2: `StandardCssParser`, selector/media/value modules, `CascadeResolver` (cascade + inheritance over `&dyn DomTree` via signature callback). Must not depend on `browser-dom`. |
| `browser-layout` | `browser-core`, `browser-css`, `browser-paint` (default features off), `taffy` 0.17 (std/taffy_tree/flexbox/block_layout), `cosmic-text` 0.19 (std/monospace_fallback, no C fontconfig) | `LayoutInput`, `LayoutBox`, `LayoutTree`, `LayoutFrame`, `LayoutEngine` trait over `&dyn DomTree`; Fase 3: `TaffyLayoutEngine` (taffy backend + cosmic-text shaping, deterministic fallback) emitting a back-to-front `DisplayList`. No taffy/cosmic types in the public API. |
| `browser-paint` | `browser-core`, `thiserror`, `tiny-skia` + `fontdue` (`backend-cpu`), `wgpu`/`bytemuck`/`raw-window-handle` (`backend-gpu`) | `DisplayList`, `DisplayCommand`, `FrameStatus`, `PaintError`; `cpu` (tiny-skia rasterizer with fontdue text + image registry) and `gpu` (wgpu SDF rounded rects, scissor clips, `GpuConfig`) modules behind features. No `winit` dependency. |
| `browser-js` | (stub) | `ScriptEngine` trait, `JsValue`, `JsError`, `NullScriptEngine`. |
| `browser-ui` | `browser-core`, `browser-paint` (default features off), `winit` (optional, feature `window`) | `UiError`, `ChromeTheme`, `ChromeLayout`, `UiState`, `UiAction`, transport/presenter/clock traits; Fase 4: glass `chrome`, smooth `scroll`, address-bar `input`, and the `winit` event loop (`window`, feature-gated). No `wgpu`, no `browser-layout` dependency. |
| `browser` (app bin) | `browser-core`, `browser-css`, `browser-dom`, `browser-layout`, `browser-net`, `browser-paint`, `browser-storage`, `browser-ui` (+ optional `winit`/`softbuffer`/`tokio` behind `window`, `wgpu` behind `backend-gpu`) | Application entry point: headless-dump pipeline and, behind `--features window`, the interactive window with worker thread and CPU/GPU presenters. |

Forbidden edges, enforced by the manifests:

- `browser-css` must not depend on `browser-dom`. CSS works on element
  signatures (snapshots) and a `StyleMap` keyed by `NodeId`, so the DOM types
  stay in `browser-core`'s vocabulary.
- `browser-ui` must not depend on `wgpu` or `browser-layout`. The UI sends
  and receives backend-neutral commands (`FramePresenter`, `PageSurfaceData`)
  and never touches GPU handles or layout internals.
- `browser-paint` must not depend on `winit`. Windowing lives in the app
  crate; paint receives surfaces and frames as plain values.

`browser-layout` is the only library crate that joins DOM, CSS, and paint
concepts: it reads a `&dyn DomTree` plus a `StyleMap<NodeId, ComputedStyle>`,
and emits a `DisplayList` from `browser-paint`. (The app crate's dev-test
bridges `Document` + `CascadeResolver` for integration testing only; that
edge exists solely under `[dev-dependencies]`.)

Locked versions include `wgpu 31.0.1`, `tiny-skia 0.12.0`, `tokio 1.54.2`,
`url 2.5.9`, `thiserror 2.0.21`, `serde 1.0.230`, `bytemuck 1.25.2`,
`raw-window-handle 0.6.2`, `taffy 0.17.0`, `cosmic-text 0.19.0`,
`winit 0.30.13`, `softbuffer 0.4.8`, and `fontdue 0.9.5`.

## DisplayList contract

`browser-paint` exposes a `#[non_exhaustive]` `DisplayCommand` enum and a
`DisplayList` built from it. The variants in Phase 0 are:

- `RoundedRect { radius: f32, .. }` — a filled rounded rectangle.
- `TextRun` — a run of text.
- `Image { resource: ResourceId, .. }` — an image drawn from a core resource.
- `PushClip` — begin a clip region.
- `PopClip` — end the most recent clip region.

Contract rules:

- Commands are stored and painted back-to-front: the first command is the
  furthest back, and later commands draw over earlier ones.
- `PushClip` and `PopClip` are expected to be correctly paired in stack
  order by the layout emitter. Backends are lenient: the CPU path
  ignores an unbalanced `PopClip`; the GPU path applies clips as
  clamped scissor rects per segment.
- Because the enum is `#[non_exhaustive]`, consumers outside `browser-paint`
  must include a wildcard arm; new variants may be added without a breaking
  change for downstream matches.
- `FrameStatus` reports the outcome of presenting one frame:
  - `Presented` — the frame was submitted and presented.
  - `Reconfigured` — the surface was lost or outdated and has been
    reconfigured; the caller should repaint.
  - `Skipped` — no frame was presented this cycle (for example a 0x0 resize
    or a surface timeout); this is normal backpressure, not an error.

## Threading and async model

- Networking runs on a `tokio` runtime (`browser-core` feature `async-rt`,
  enabled by `browser-net`). `browser-net` exposes a boxed-future alias
  (`BoxFuture`) so transport traits stay object-safe.
- The UI thread owns `UiState` (tabs, focus, scroll). Chrome state is not
  shared across threads; the UI communicates with the rest of the system
  through commands and events, not shared mutable chrome state.
- `NetClient` holds its cookie jar and response cache behind interior
  `Mutex`es. Locks are held only for short, non-awaiting critical sections;
  no lock is held across an `.await` point.
- CPU painting is synchronous on the frame thread: a frame is rasterized
  with `tiny-skia` and presented before the frame call returns.
- GPU submission is a non-blocking queue: frames are handed to `wgpu` and
  the caller does not block waiting for completion.
- Object-safe traits used across crate boundaries include `DomTree`,
  `StorageStore`, `HttpTransport`, `HtmlParser`, `CssParser`,
  `StyleResolver`, `LayoutEngine`, `ScriptEngine`, and the UI traits
  `NavTransport`, `FramePresenter`, and `UiClock`. Crossing a crate boundary
  through `dyn Trait` keeps implementations swappable in tests
  (`browser-net`, `browser-storage`, and `browser-ui` also provide `mock`
  modules behind `cfg(test)` / `test-support`).

## GPU and alpha policy

The GPU backend (`browser-paint`, feature `backend-gpu`) follows a fixed
fallback chain:

- Adapter selection uses `Backends::PRIMARY`. The default power preference
  is `LowPower`, matching the efficiency GPU expected on the target machine;
  `HighPerformance` is an explicit opt-in exposed through `browser-ui`'s
  `GpuPreference` (forwarded to paint; the UI itself never depends on
  `wgpu`).
- Surface alpha: with `GpuConfig::transparent_surface` (the glass UI
  default) try `CompositeAlphaMode::PreMultiplied`, then
  `PostMultiplied`, then `Auto`; opaque configs try `Auto` first.
- Present mode: try `AutoVsync`, then fall back to `Fifo`.
- `desired_maximum_frame_latency` is 2, so at most two frames may be in
  flight, which bounds input-to-photon latency on a 165 Hz display.
- A 0x0 surface (for example a minimized window) skips the frame and reports
  `FrameStatus::Skipped` instead of attempting to configure a zero-sized
  surface.
- With the locked `wgpu` 31 API, `get_current_texture` returns a
  `CurrentSurfaceTexture` enum (there is no `OutOfMemory` variant).
  `Lost` and `Outdated` reconfigure the surface and report
  `FrameStatus::Reconfigured` without drawing that frame; `Timeout` and
  `Occluded` report `FrameStatus::Skipped`; `Suboptimal` frames are drawn
  and reported `Presented` (reconfiguring a live texture is not allowed);
  `Validation` is a hard `PaintError` and is not retried.

Output blending is premultiplied: colours delivered to the surface are
premultiplied by alpha, consistent with `PreMultiplied` surfaces. Known
Phase 0 mismatch: if the fallback chain ever selects `PostMultiplied`,
the compositor expects straight alpha and would multiply again,
darkening edges; the mandated fallback order is kept for now and must be
revisited when real surface integration lands. The glass
chrome theme in `browser-ui` (`ChromeTheme::effective_opacity`) honours the
user's reduce-transparency preference before any paint is requested.

The `Globals` uniform block is a fixed 16 bytes. Only the quad instance
buffer grows, in whole powers of two (`next_power_of_two`, never
shrinking); a `QuadInstance` vertex record is 48 bytes.

## Resource limits

`browser-core` defines `ResourceLimits` with these defaults. Limits are
contract caps, not hints: each row names its enforcing crate. All rows
have concrete enforcers as of Fase 2.

| Limit | Default | Enforced by |
| --- | --- | --- |
| Response body size | 16 MiB | `browser-net` streaming read in `ReqwestTransport` (aborts mid-body past the cap); `NetClient::fetch` also post-checks mock/other transports. |
| Redirects | 8 | `browser-net` manual loop in `client.rs` (`fetch_with_redirects`, `TabbedNetClient`); reqwest auto-redirect is off. `PageInitiated` fetches re-validate resolved IPs at every redirect hop (Fase 6 SSRF guard; the redirect limit itself is unchanged). |
| Fetch timeout | 15 s | `browser-net` per-hop deadline (reqwest timeout + tokio wrapper per hop; a full redirect chain can take up to (redirects+1) x timeout). |
| Decoded image pixels | 64,000,000 | `browser-core` `DecodedImage::validate` before any image is handed to layout/paint. |
| DOM nodes | 100,000 | `browser-dom` `Document::append_child`; `Html5Parser::parse` aborts with `DomError` when exceeded. |
| DOM depth | 256 | `browser-dom` `Document::append_child`; `Html5Parser::parse` aborts with `DomError` when exceeded. |
| CSS stylesheet size | 4 MiB | `browser-css` `StandardCssParser` byte-length gate before parsing; nested-selector `&` expansion and total combined-selector length are also bounded by this cap, and cloned declaration bytes by 16x this cap. |
| CSS rules | 50,000 | `browser-css` `StandardCssParser` rule-count cap (empty-declaration rules are not emitted). |
| CSS nesting depth | 64 | `browser-css` `StandardCssParser` (`@media` nesting, nested rulesets, nested `@media` in rule bodies). |

Exceeding a limit fails with the owning crate's error type (`NetError`,
`CoreError`, `DomError`, or `CssError`) rather than allocating past the cap.

## Persistence

`browser-storage` defines versioned payloads wrapped in a schema
envelope: `SchemaEnvelope` carries `CURRENT_SCHEMA_VERSION = 1`, the
record kind, and the payload bytes, so a future migration can recognize
and upgrade older data. Fase 1 adds `JsonStore<B: StorageBackend>`
(prefs/bookmarks/history/session typed load/save, retention caps applied
on save: bookmarks first N, history most-recent tail; bookmark ids are
reassigned positionally on load since DTOs carry none) and
`FsStorageBackend` (atomic write: temp file in the same directory,
`sync_all`, rename; size checked against `max_file_bytes` before parse;
parent directory is not fsynced yet). Well-known keys are
`KEY_SCHEMA`, `KEY_PREFERENCES`, `KEY_BOOKMARKS`, `KEY_HISTORY`, and
`KEY_SESSION`.

Stored shapes are DTOs (`StoredBookmark`, `StoredHistoryEntry`,
`StoredPreferences`, `StoredSession`) kept separate from the in-memory types
in `browser-core`. DTO conversion alone does not sanitize;
`JsonStore` applies `StorageConfig::sanitize_preferences` on BOTH save
and load, so the boundary is enforced on the typed path:

- Preferences: glass opacity is clamped to `0..=1`; font size is clamped to
  `50..=300`.
- Floats: any non-finite stored float (NaN or infinite) is replaced by a
  finite fallback (`sanitize_f32`); out-of-range finite values are clamped.

Sanitization at that boundary keeps a corrupt or hand-edited store from
pushing invalid values into the UI or layout layers. Retention caps
(`max_history_entries`, `max_bookmarks`) are applied by `JsonStore` on
save. `InMemoryStorage` implements the `StorageBackend` trait for tests
and ephemeral profiles.

## Build and CI hygiene

- `CARGO_BUILD_JOBS=4` bounds parallel codegen so a full workspace build
  does not exhaust memory on the target machine.
- Root profiles: `dev` uses line-tables-only debug info, incremental
  compilation, and `opt-level = 1` for dependencies; `release` uses
  `opt-level = 3`, thin LTO, `codegen-units = 1`, and stripped symbols.
- `Cargo.lock` is committed from day 0 and release builds use `--locked`, so
  CI and local builds resolve identical dependency versions.
- Locally, only the CPU backend is enabled by default (`backend-cpu` in
  `browser-paint`; `browser-ui` forwards paint's features and defaults to
  CPU). The GPU backend is opt-in.
- GitHub Actions is responsible for the full GPU build and for the Windows
  x86_64 portability build; neither is part of the everyday local loop.
- The `fuzz/` crate is deliberately excluded from the root workspace (it
  carries its own empty `[workspace]` table) so fuzz targets never slow
  down or destabilize normal builds.

## Phase 0 status and honest limitations

Phase 0 is contracts and stubs, not a working browser:

- HTML/CSS parsing landed in Fase 2; layout has not. `browser-dom`'s
  `Html5Parser` is a custom tolerant tokenizer/tree-builder (void
  elements, optional-close subset, raw-text/RCDATA handling, entity
  decoding, misnesting recovery by stack truncation — not the full
  HTML5 adoption-agency algorithm). `browser-css`'s `StandardCssParser`
  handles selector lists, nested rulesets with Cartesian selector
  combination, `@media`, and tolerant declaration recovery;
  `CascadeResolver` applies UA defaults, cascade ranks
  (author < inline < author `!important` < inline `!important`), and
  inheritance of color/font-size/font-weight/text-align over a
  `&dyn DomTree` walk (element signatures supplied by a caller callback,
  since frozen `DomTree` exposes no attribute access). Selector matching
  uses a polynomial DP (no exponential backtracking); pseudo-classes
  never match in Fase 2. `browser-layout` still provides only
  `LayoutTree` queries over the trait surface.
- Paint backends (Fase 4): the CPU path rasterizes rounded rects,
  fontdue text, registered images, and clip masks; it does not clear
  the caller's pixmap. The GPU path draws SDF rounded rects with
  scissor clips and clears to transparent black each frame; GPU
  `TextRun`/`Image` remain a documented staged fallback (no glyph
  atlas/texture pipeline yet), so text is invisible on the GPU path.
- `browser-js` ships `NullScriptEngine` only. Scripts do not execute; the
  real engine is planned for Phase 5.
- The fuzz crate is a set of plain stdin-driven binaries that exercise
  limit arithmetic only. See `fuzz/README.md`.
- Fixtures in `fixtures/` are smoke-test seeds consumed by the Fase 1/2
  parser, resolver, and app integration tests. See `fixtures/README.md`.
- Fase 1 implemented core/net/storage in depth: `browser-core` gained
  atomic `TabId`/`ResourceId` generators and a bounded-channel helper
  (`async_rt`, feature `async-rt`); `browser-net` gained the reqwest
  (rustls, streaming-capped) transport, manual bounded redirect loop
  with cross-origin sensitive-header stripping, per-tab cookie jars,
  a byte-bounded LRU cache, and an `image`-crate decoder that checks
  header dimensions against `max_image_pixels` before allocating;
  `browser-storage` gained `JsonStore` (sanitize on save AND load,
  retention on save) and `FsStorageBackend` (atomic temp-file +
  `sync_all` + rename writes, `max_file_bytes` check before parse).
- Fase 3 implemented the layout engine: `TaffyLayoutEngine` maps
  `ComputedStyle` (incl. Fase 3 additive border/gap/flex-grow/shrink/
  min-max/overflow fields) onto taffy block/flex layout, measures text
  leaves through `cosmic-text` (deterministic 0.5em fallback estimator
  when no system fonts exist), and emits a deterministic back-to-front
  `DisplayList` (background, border strips, clip pairs for
  `overflow:hidden`, image runs via a caller callback, text runs).
  Boxes are document coordinates; the display list is scroll-shifted
  into viewport coordinates (no viewport culling yet). Known
  approximations: inline/inline-block participate as block boxes,
  `rem` uses a fixed 16px root, percent padding/border in
  `content_rect` resolves against the node's own width, and `<img>`
  resource identity comes from an app-supplied callback because the
  frozen `DomTree` trait exposes no attributes. The app's
  `--headless-dump` pipeline (local path/`file://` -> DOM -> CSS ->
  layout) prints the tree dump and display-list summary.
- Fase 4 completed both paint backends and added the interactive
  window (feature `window`, off by default so the headless build
  links anywhere): CPU rasterizes text via fontdue (system-font
  loading inside paint, no font files needed by callers) and images
  via a `DecodedImage` registry with nearest-neighbor premultiplied
  blending; GPU draws SDF rounded rects in clip-segmented passes with
  clamped fixed-function scissor rects (`PushClip`/`PopClip`) and a
  `GpuConfig` (power preference + transparent-surface alpha chain).
  GPU `TextRun`/`Image` remain a documented staged fallback (no glyph
  atlas/texture pipeline yet). The UI gained a transparent-glass
  chrome generator, clock-driven smooth scrolling, an address-bar
  editor, and a winit event loop behind the `FramePresenter` trait
  (no wgpu in the UI crate). The app wires a worker thread (tokio,
  bounded `NavCommand`/`NavEvent` channels plus a loaded-page
  channel), `ContentClick` -> `LayoutTree::hit_test` -> ancestor
  `href` resolution -> `Navigate`, softbuffer CPU and wgpu GPU
  presenters behind `--features window`, and XDG persistence
  (preferences/bookmarks/history via `JsonStore` on
  `FsStorageBackend`). Requesting an uncompiled backend fails with
  `UiError::BackendUnavailable` and a non-zero exit.
- Fase 5 hardened the MVP and added fuzzing (JS integration deferred:
  the full security audit returned NO-GO with three blockers, all
  fixed and regression-tested before this commit — a delta re-audit
  is the gate for the JS iteration). Fixes: bounded regular-file
  reads for all local HTML/CSS inputs (no FIFO/device hangs),
  RFC 6265 cookie domain-match with host-only isolation, and the
  windowed worker now fetches through the per-tab client whose cache
  is byte-budgeted and never stores credentialed/`Set-Cookie`/
  redirect responses. `cargo audit` reports zero vulnerabilities
  (one allowed unmaintained warning for transitive `ttf-parser`).
  `fuzz/` now contains real `cargo-fuzz` targets (url/html/css/
  display_list) with conservative limits and corpus seeds from
  `fixtures/`; `.github/workflows/fuzz.yml` runs them weekly on
  nightly. The chosen future JS engine is `rquickjs` (probe:
  `cargo check` 5.4s / 277 MB RSS vs boa 15s / 823 MB; it exposes
  `set_memory_limit`, `set_max_stack_size`, and an interrupt handler
  for quotas) behind the existing sandboxed `ScriptEngine` trait —
  integration is deferred until a clean re-audit.
- Fase 6 hardening-before-JS: SSRF guard + `Vary` cache + selector
  cache + real `Stop` cancellation. In `browser-net`, fetch contexts
  split `UserInitiated` vs `PageInitiated`; `PageInitiated` fetches
  validate resolved IPs (loopback/private/link-local/metadata/
  multicast/unspecified/IPv4-mapped rejected) at every redirect hop,
  while `UserInitiated` (address-bar/link-click top-level) is
  unchanged. `TabbedNetClient`'s `ByteLruCache` stores variants keyed
  by `Vary`-request-header snapshots (max 8 variants/URL, `Vary: *`
  never stored); the root `NetClient` `ResponseCache` remains
  URL-keyed (documented limitation). `CascadeResolver` caches parsed
  selectors (bounded 4096) instead of re-parsing per element. `Stop`
  is real cooperative cancellation in the app worker: fetch runs as
  a cancellable task with a `CancellationToken` (`browser-core`) plus
  abort on `Stop`, and stale responses must not overwrite active tab
  state. The `rquickjs` decision stands (probe: `cargo check` 5.4s /
  277 MB vs boa 15s / 823 MB; `set_memory_limit`/`set_max_stack_size`
  and an interrupt handler), but `rquickjs` is NOT integrated pending
  a delta re-audit GO plus explicit user confirmation.
  Still open: directory fsync after rename and the root-cache URL-keyed
  limitation above. Page-initiated DNS answers are validated and then
  pinned by the production transport (see Security notes).

## JavaScript sandbox (Fase 7)

`browser-js` owns the `rquickjs` sandbox. The QuickJS `std`/`os` modules,
the filesystem loader, dynamic loading, process spawning, environment
access, and raw sockets are never registered. The only host capabilities
are the explicit methods on `JsHost`.

- One `QuickJsEngine` runs on a dedicated worker thread; the public
  contract passes the host as `Box<dyn JsHost>` for one turn.
- `Runtime::set_memory_limit`, `set_max_stack_size`, and an interrupt
  handler enforce `JsLimits`: heap, stack, wall-clock deadline, timers,
  pending fetches, console bytes, and DOM mutations per turn. The
  interrupt handler is the backstop for infinite loops, runaway promise
  jobs, and deep recursion.
- `fetch` is same-origin checked in the engine before it reaches the host.
  The host must send it through `browser-net` as `PageInitiated`, where the
  SSRF guard applies on every redirect hop and the tab cancellation token is
  honoured. Sensitive response headers are not exposed to scripts.
- The DOM bridge works on a bounded shadow tree. Script mutations are
  queued and applied by the host after the JS turn, in order, with detached
  elements resolved from temporary handles to real `NodeId`s.
- Timers, listeners, pending fetches, and console output are capped and
  cleared by `cancel_all`; `reset` reuses the engine after cancellation.

## Advanced layout, modern CSS, and interactive forms (Fase 8)

- CSS (`browser-css`): interactive pseudo-classes (`:hover`, `:focus`,
  `:active`) match against a host-supplied `PseudoClassState`; structural
  pseudo-classes (`:first-child`, `:last-child`, `:nth-child(an+b)`) use
  element-sibling position from `ElementSignature`. Custom properties
  expand `var()` with cycle detection plus depth and output-size caps;
  `calc()` supports a bounded `+ - * /` subset with unit checks.
  `ComputedStyle` gained per-side border widths/colors, per-corner radii,
  a single `box_shadow`, `overflow`, `z_index`, `text_decoration`,
  `cursor`, `white_space`, and `grid_template_columns/rows` (fixed
  16-track arrays so `ComputedStyle` stays `Copy`).
- Layout (`browser-layout`): taffy Grid honors declared
  `grid-template-*` tracks (length, percentage, `fr`, `auto`); positioned
  boxes, stacking/`z-index` paint order, and overflow clipping are
  emitted into the display list. Basic tables are approximated through
  UA layout defaults (table as grid, rows as flex, cells grow) since
  there is no native table algorithm yet. Text controls render their
  current `FormState` value inside their box; password values are
  masked with bullets and never enter the display list in clear text.
- Paint (`browser-paint`): new display commands `RoundedRectRadii`,
  `BorderSides`, and `BoxShadow` keep `DisplayCommand`
  `#[non_exhaustive]`. The CPU backend rasterizes them with
  `tiny-skia` paths and an SDF shadow falloff; the GPU backend draws
  per-corner radii in the SDF shader, decomposes borders/shadows into
  instanced geometry, and uploads glyph/image payloads into
  fixed-size atlases (1024² glyph + 2048² image, 32 MiB total budget;
  instance buffers capped at 64 MiB). A `TextureRegistry` trait lets
  backends upload/release images and glyphs without changing the
  display-list resource ids. Scissor clips remain clamped to the
  surface on GPU and mask-clipped on CPU.
- Forms (`browser-core` `FormState`, `browser-dom`, `browser-ui`, app):
  per-document control state (text value, checked, selected index,
  focused node) is shared by the JS bridge and layout. The window app
  supports click-to-focus, Tab/Shift+Tab traversal, text editing,
  checkbox/radio toggling, textarea, select, and buttons, dispatching
  `input`/`change`/`submit` events to script listeners. Clipboard
  copy/cut out of password fields is blocked; password values are not
  written to history, logs, or the console.
- SVG rendering is deferred: no SVG rasterizer is linked in this
  phase, so `<svg>` content does not paint yet. Adding one later must
  keep strict XML/entity-expansion and output-size caps.

## Tab isolation, same-origin policy, web storage, and private mode (Fase 9)

- Contracts (`browser-core`): `Origin` (scheme, normalized host, effective
  port) is the isolation key for cookies, CORS, CSP, and web storage;
  opaque URLs yield no origin. `TabMode` (`Normal`/`Private`),
  `CspPolicy` (subset directives), and `PermissionKind` (clipboard read,
  external scheme, download) are the shared vocabulary.
- Fault containment: the worker loop wraps each command in
  `catch_unwind`, and script event/timer dispatch on the UI thread is
  wrapped the same way, so one tab's panic becomes a contained failure
  ("Tab crashed — Reload" in the UI) instead of killing the window.
- Network (`browser-net`): page-initiated fetch enforces CORS
  (simple-request rules, preflight, wildcard rejected with credentials,
  `Access-Control-Allow-Credentials` required for credentialed reads,
  `Vary: Origin` for explicit origins). CSP responses are captured per
  tab; `connect-src` gates script fetch and `script-src` gates inline
  and external scripts in the app (other directives parse and check via
  the `CspChecker` API but are not yet enforced at load points).
  HSTS policies are kept in memory (1000-entry cap, IP literals ignored)
  and upgrade later http fetches. The tracker blocker is a compiled-in
  domain trie (suffix match on label boundaries, top-level navigation
  exempt, global and per-tab toggles) applied to page-initiated
  subresources before DNS resolution.
- Private tabs: cookie jars are cleared whenever a tab's mode changes
  (cookies never cross the normal/private boundary), private caches are
  per-tab RAM-only byte LRU caches, and web storage uses an in-memory
  backend. Closing a tab (or switching its mode) drops jars, caches,
  CSP state, blocker overrides, and session storage.
- Web storage (`browser-storage`): `localStorage` is one versioned JSON
  document per origin behind the `StorageBackend` abstraction, stored
  under a sanitized label plus SHA-256 key (never a raw origin path)
  and written atomically (temp file + rename). Quotas: 5 MiB per
  origin, 64 MiB global. `sessionStorage` is RAM-only per tab with its
  own quota; the app host namespaces keys by origin and rejects any
  call whose origin is not the active document's origin. Site-data
  clearing (`clear_origin`/`clear_all`, participant registry) covers
  cookies/cache/storage uniformly.
- Permissions: the UI renders glass permission prompts and security
  indicators (private badge, blocker state, TLS status), but no
  operation requests `PermissionKind` decisions yet, so prompts are
  presentational in this phase.

## Process-sandbox stretch (Fase 9)

Thread-level isolation plus per-origin state is the current fault boundary.
A stronger Linux-only option is a helper process restricted with
`landlock` (filesystem/network path rules), `seccomp-bpf` (syscall allowlist),
and namespaces. That would improve crash and compromise containment, but it
adds IPC, Windows fallback, startup cost, and a large test matrix. It is not
part of Fase 9; the phase keeps `catch_unwind`/worker-thread containment and
documents process isolation as a separate stretch.

## Security notes

- `browser-net::validate_http_url` accepts only `http` and `https` URLs with
  a host, and rejects URLs with embedded credentials (userinfo), so saved
  or navigated URLs cannot smuggle credentials into request headers or logs.
- Sensitive headers (for example `Authorization` and `Cookie`) are classified
  by `is_sensitive_header`. Since Fase 1 the manual redirect loop strips
  them on cross-origin hops (and always recomputes `Cookie` from the jar),
  and `ReqwestTransport` never logs sensitive header values. Cookie
  domain handling follows RFC 6265 since Fase 5: `Domain` attributes
  not matching the request host (or a parent of it) are rejected,
  host-only cookies never leak to subdomains, path matching requires a
  `/` boundary, `Max-Age<=0` deletes, `Expires` is parsed, and jars are
  capped (3000 cookies, 4 KiB name/value each). The windowed worker
  fetches through the per-tab client whose cache never stores
  credentialed, `Set-Cookie`, or redirect responses. Fase 6 adds an
  initiator-aware SSRF/private-address guard at the client layer in
  `browser-net`: fetch contexts split `UserInitiated` vs
  `PageInitiated`. `PageInitiated` fetches validate resolved IPs —
  loopback, private, link-local, metadata, multicast, unspecified,
  and IPv4-mapped addresses are rejected — at every redirect hop.
  `UserInitiated` (address-bar/link-click top-level navigation) is
  unchanged, so user-intended loopback/private hosts stay allowed.
  DNS answers are validated and then passed to the transport as pinned
  addresses (`fetch_pinned`/`fetch_stream_pinned`); the production
  `ReqwestTransport` uses `resolve_to_addrs`, so a rebind between
  validation and connect is closed for it. Custom transports that ignore
  the pinned methods retain the old TOCTOU window. The tabbed cache
  (`TabbedNetClient` `ByteLruCache`) stores variants keyed by
  snapshots of the request headers named by `Vary` (max 8 variants
  per URL; `Vary: *` is never stored); the root `NetClient`
  `ResponseCache` remains URL-keyed (documented limitation, not
  `Vary`-aware). Mid-load `Stop` is cooperative cancellation in the
  app worker: fetch runs as a cancellable task (`browser-core`
  `CancellationToken` + abort on `Stop`), and stale responses must
  not overwrite active tab state.
- TLS verification is ON for the reqwest transport (rustls, platform
  roots; no `danger_accept_invalid_*` anywhere), automatic redirects are
  OFF (`Policy::none()`), and reqwest has no cookie store compiled in
  (manual jars are authoritative).
- Unsafe code is forbidden (`#![forbid(unsafe_code)]`) in every crate except
  the single surface-creation helper in `browser-paint`'s GPU module, where
  `wgpu` requires it to build a surface from a raw window handle. That
  helper is the only place `unsafe` is permitted, and its inputs come from
  the app's windowing layer, never from page content.
- All untrusted input (HTML, CSS, images, stored JSON) passes through the
  `ResourceLimits` caps and storage sanitizers described above before it can
  influence allocation or rendering.

## Inline-to-flex shim (temporary)

Taffy has no inline formatting context, so Daisy approximates one:
when a block/inline-block parent's element children are all
inline-level (`inline`/`inline-block`/`inline-flex`), it has at
least two of them (or one pure-`inline` child) plus direct text,
and the parent is not form/table/list internals, the parent is
laid out as a wrapping flex row instead. Spaces are preserved by
measuring trailing whitespace on text leaves and by keeping
whitespace-only leaves between items — there is intentionally
no uniform flex `gap`, so punctuation after a link stays glued
(`<a>dokumen</a>.`). `text-align: center` on the parent maps to
`justify-content: center` on the shimmed row.

Known approximations: mixed block+inline parents keep block flow
(inline children stack); `white-space: pre` collapses runs of
spaces like `normal` (only the no-wrap behavior is honored);
selection highlighting is node-granular (whole text nodes).
Remove this shim when layout gains a real inline formatting
context.

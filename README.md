# Daisy

![Daisy logo](assets/daisy-logo.png)

Daisy is a desktop web browser written in Rust: custom HTML/CSS parsers,
taffy-based layout, CPU (tiny-skia) and GPU (wgpu) paint, a sandboxed
QuickJS engine, per-tab isolation with same-origin/CORS/CSP enforcement,
per-origin web storage, and RAM-only private tabs.

## Build & run

```sh
CARGO_BUILD_JOBS=4 cargo build --release -p browser --features backend-cpu,backend-gpu,window
./target/release/daisy --url https://example.com
```

Headless layout/display-list dump (no window):

```sh
daisy --url path/to/page.html --headless-dump --viewport 800x600
```

See `docs/ARCHITECTURE.md` for the crate map and security model, and
`docs/OVERNIGHT_PROGRESS.md` for the phase history.

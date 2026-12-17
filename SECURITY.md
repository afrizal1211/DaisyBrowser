# Security Policy

## Supported versions

Before `v1.0.0`, security fixes land on `main` and on the latest tagged
release only. Older pre-1.0 tags are not maintained.

## Reporting a vulnerability

Use GitHub private vulnerability reporting (Security Advisories) for this
repository. Do not open a public issue for an unfixed vulnerability.

Include:

- affected version or commit,
- platform and backend (`cpu` or `gpu`),
- a minimal reproduction, and
- the impact you observed.

Do not include real credentials, cookies, tokens, or personal data in the
report. Redact them or use synthetic values.

## Threat model and sandbox boundaries

The browser treats HTML, CSS, JavaScript, images, network responses, and
stored JSON as untrusted.

- JavaScript runs in `rquickjs` without QuickJS `std`/`os` modules, a
  filesystem loader, dynamic loading, process spawning, environment access,
  or raw sockets.
- Script `fetch` is same-origin checked and must reach `browser-net` as a
  page-initiated request, where the SSRF guard applies on every hop.
- Sensitive response headers (`Authorization`, `Cookie`, `Set-Cookie`) are
  not exposed to scripts.
- Heap, stack, wall-clock deadline, timers, pending fetches, console bytes,
  listener count, and DOM mutations per turn are capped.
- Parsers and storage paths enforce `ResourceLimits` and sanitizers.

Known pre-1.0 limitations are documented in `docs/ARCHITECTURE.md`. In
particular, tabs are isolated by threads and per-tab state, not by OS
processes, and CORS/CSP enforcement is a later phase.

## Fuzzing

The `fuzz/` crate is intentionally outside the workspace. Targets include
`url`, `html`, `css`, `display_list`, and `js_eval`. Run one target with:

```sh
cargo fuzz run js_eval
```

Keep crashes and minimised corpus entries out of public commits until the
issue is fixed.

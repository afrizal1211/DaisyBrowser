# Overnight Progress — checkpoint persisten

Terakhir diperbarui: 2026-12-18 02:56 WIB (sesi lanjutan)
Branch aktif: `phase-7/rquickjs-sandbox` (stacked di atas `main` @ merge `43ed261`)

## Status Queue

| Queue | Status | Bukti |
| --- | --- | --- |
| Q1 Dry-run release & fuzz di `main` | **DONE** | Release dispatch run 50128318674 success (linux+windows, publish skipped sesuai desain dispatch); CI 50125812921 + 50130232868 success. Fuzz run pertama 50128326420 gagal (`taiki-e/install-action` no-op) → fix `cargo install cargo-fuzz --locked` (`0ad7cda`) → run ulang 50130246294 **success keempat target**. Artefak diverifikasi: sha256 OK, isi tar.gz/zip benar, binary Linux jalan headless. Dispatch ulang sesi ini: release 50137824221, fuzz 50137824276; polling GitHub API sempat `Bad Gateway`, ulang nanti. |
| Q2 Full audit baseline | **DONE** | `docs/AUDIT_REPORT.md` sudah ada (75 baris): matriks fitur, Blocker yang diperbaiki, Major tersisa, status invarian/`unsafe`/`Cargo.lock`. |
| Q3 Fase 6 hardening pra-rquickjs | **DONE (sudah merge)** | Commit `49b183f` + `c63ef2c` merged via PR #1 (`43ed261`). Delta re-audit final: **GO (0 Blocker, 0 Major keamanan)**. Branch `phase-6/hardening-before-js` terhapus saat merge. |
| Q4 Fase 7 rquickjs sandbox | **IN_PROGRESS (implementasi selesai, audit berjalan)** | Branch `phase-7/rquickjs-sandbox` dari `main` @ `43ed261`. Kontrak: `JsHost: Send`, host dimiliki per panggilan (`Box<dyn JsHost>`), `is_sandboxed` wajib eksplisit. `browser-js`: 13 test lulus (infinite loop, memory bomb, no process, DOM text/mutation, createElement, console, timer, fetch via host, cancel/reset). `apps/browser` wiring `--features window`: clippy + 9 test lulus. Draft PR: https://github.com/afrizal1211/browser/pull/2 (branch `phase-7/rquickjs-sandbox`, commit `73ed0fb`). Audit keamanan `sa-auditor` (subagent read-only) sedang berjalan; CI PR pending. |
| Q5 Fase 8 layout/CSS/GPU | **BELUM DIMULAI** | Syarat masuk: Q4 gate GO + CI hijau. Belum disentuh. |
| Q6 Fallback independen | **SEBAGIAN** | Target fuzz `js_eval` ditambahkan di `fuzz/`. Verifikasi lokal terblokir karena toolchain C++ (header `cassert`/`cstdint`) tidak tersedia; CI fuzz yang akan memvalidasi. Sisa: `CHANGELOG.md`, `SECURITY.md`, PR template, `deny.toml`/`security.yml`. |

## Gate & hasil terakhir

- Lokal (branch phase-6 saat merge): fmt 0, clippy 0 (default + window + paint-gpu), test workspace 169 passed.
- Lokal sesi ini (branch phase-7): `fmt --check` 0; `clippy --workspace --all-targets -D warnings` 0; `clippy -p browser --features window` 0; `test --workspace` 0 gagal; `test -p browser --features window` 9 lulus; `test -p browser-js` 13 lulus. Fuzz `js_eval` belum bisa dicek lokal karena header C++ standar tidak ada di environment ini.
- Draft PR #2: https://github.com/afrizal1211/browser/pull/2. CI run PR: https://github.com/afrizal1211/browser/actions/runs/50147224959 (`check-linux` + `check-windows`, pending saat checkpoint).
- CI PR #1: run 50135076279 + 50135938878 **check-linux & check-windows pass**.
- Release tag `v0.1.0` (dari sesi sebelumnya, sebelum mode semalaman): run 50137226125 **success termasuk publish** — https://github.com/afrizal1211/browser/releases/tag/v0.1.0 (4 aset). Tag tidak disentuh selama mode semalaman.
- `cargo audit`: 0 vulnerabilities, 1 allowed warning (`ttf-parser` unmaintained via fontdue).

## Keputusan penting yang sudah diambil

- Engine JS: **rquickjs** (probe lokal: `cargo check` 5,4 dtk/RSS 277 MB vs boa 15 dtk/823 MB; kuota via `set_memory_limit`/`set_max_stack_size`/`set_interrupt_handler`). Integrasi hanya di branch fase-7 sebagai Draft PR — tidak merge tanpa konfirmasi pagi.
- SSRF: guard hanya untuk `PageInitiated`; navigasi address-bar (`UserInitiated`) ke loopback privat tetap diizinkan atas niat pengguna (keputusan di `ARCHITECTURE.md`).
- `Stop`: token kooperatif + abort task; respons basi tidak menimpa state.

## Instruksi next step bila sesi terputus

1. `git status` — ada pekerjaan JS belum ter-commit di `crates/browser-js/` (lib.rs trait edits + shadow.rs + engine.rs/prelude.rs dari `sa-js`). Jangan reset; lanjutkan dari sana.
2. Tunggu `sa-js` selesai, lalu verifikasi Q4: `CARGO_BUILD_JOBS=4 cargo test -p browser-js` (infinite loop, memory bomb, no fs/env, DOM text, timer, fetch via host, cancel/reset). Setelah API stabil: wiring `apps/browser` (host impl + `<script>` sinkron `Stop`), target fuzz `js_eval`, gate penuh, audit delta `sa-auditor`, commit + push branch, buka **Draft PR**.
3. Q5 hanya bila Q4 gate + CI hijau; jika tidak, isi waktu dengan Q6 (fuzz target tambahan + dokumen rilis).
4. Sebelum berhenti: perbarui file ini + tulis `docs/MORNING_REPORT.md` di branch terakhir yang dikerjakan.

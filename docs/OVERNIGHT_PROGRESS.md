# Overnight Progress — checkpoint persisten

Terakhir diperbarui: 2026-12-18 14:15 WIB (sesi lanjutan)
Branch aktif (Fase 10): `phase-10/desktop-ux-daily` (stacked di atas `phase-9/isolation-privacy-security`; PR #2, #3, #4 masih Draft, belum merge ke `main`)

## Status Queue

| Queue | Status | Bukti |
| --- | --- | --- |
| Q1 Dry-run release & fuzz di `main` | **DONE** | Release dispatch run 50128318674 success (linux+windows, publish skipped sesuai desain dispatch); CI 50125812921 + 50130232868 success. Fuzz run pertama 50128326420 gagal (`taiki-e/install-action` no-op) → fix `cargo install cargo-fuzz --locked` (`0ad7cda`) → run ulang 50130246294 **success keempat target**. Artefak diverifikasi: sha256 OK, isi tar.gz/zip benar, binary Linux jalan headless. Dispatch ulang sesi ini: release 50137824221 **success**, fuzz 50137824276 **success**. |
| Q2 Full audit baseline | **DONE** | `docs/AUDIT_REPORT.md` sudah ada (75 baris): matriks fitur, Blocker yang diperbaiki, Major tersisa, status invarian/`unsafe`/`Cargo.lock`. |
| Q3 Fase 6 hardening pra-rquickjs | **DONE (sudah merge)** | Commit `49b183f` + `c63ef2c` merged via PR #1 (`43ed261`). Delta re-audit final: **GO (0 Blocker, 0 Major keamanan)**. Branch `phase-6/hardening-before-js` terhapus saat merge. |
| Q4 Fase 7 rquickjs sandbox | **DONE (gate lulus)** | Branch `phase-7/rquickjs-sandbox` dari `main` @ `43ed261`. Kontrak: `JsHost: Send`, host dimiliki per panggilan (`Box<dyn JsHost>`), `is_sandboxed` wajib eksplisit. `browser-js`: 15 test lulus (infinite loop, memory bomb, no process, DOM text/mutation, createElement, console, timer/interval, fetch via host, cross-origin reject, cancel/reset). `apps/browser` wiring `--features window`: clippy + 9 test lulus. Draft PR: https://github.com/afrizal1211/browser/pull/2 (branch `phase-7/rquickjs-sandbox`, HEAD `454fa1d`). Audit ronde 1: **NO-GO** (1 Blocker redirect cross-origin + 3 Major resource/queue); diperbaiki di `454fa1d`. Ronde 2: keempat temuan fixed, tetapi satu Major baru (textContent tanpa batas) → diperbaiki di `a581e77` (cap per node + budget dokumen, reuse/hapus text node, budget atribut). Ronde 3: Major tersisa karena `Document::set_text` menahan text node detached di arena → diperbaiki di `f6990ad` (reuse text child apa pun, hapus text node detached, test regresi). Verifikasi final: **GO (0 Blocker, 0 Major)**; sisa Minor tidak memblokir. |
| Q5 Fase 8 layout/CSS/GPU | **DONE (gate lokal lulus, menunggu PR + CI)** | Branch `phase-8/web-compat-forms-gpu`. CSS: pseudo `:hover/:focus/:active/:first-child/:last-child/:nth-child`, custom properties `var()` (anti-cycle + depth/output caps), `calc()` dasar berbatas, per-side border, per-corner radius, `box-shadow`, `text-decoration`, `cursor`, `white-space`, grid-template dasar. Layout: taffy grid dari `grid-template-*`, positioning, stacking/`z-index`, overflow clip, tabel dasar via UA defaults, nilai kontrol form dirender (password dimask `•`, tidak pernah teks jelas di display list). Paint: CPU `RoundedRectRadii`/`BorderSides`/`BoxShadow` SDF + registry glyph/image berbudget; GPU atlas glyph 1024² + image 2048² (total ≤32 MiB, upload gagal lewat budget) dan instance ≤64 MiB. Form interaktif di window app: fokus Tab/Shift+Tab, edit teks, checkbox/radio, events `input`/`change`/`submit` ke JS, clipboard (copy/cut keluar dari field password diblokir). SVG **ditunda** (belum ada renderer; risiko XML/entity-expansion tidak diambil di fase ini). Gate lokal: fmt 0, clippy workspace + `--features window` + `--features backend-gpu` 0, `cargo test --workspace` 224 lulus, window 9 lulus, GPU paint 19 lulus; smoke headless membuktikan grid 2 kolom, mask password, `nth-child`, shadow/border commands. |
| Q6 Fallback independen | **SEBAGIAN** | Target fuzz `js_eval` ditambahkan dan divalidasi CI Fuzz 50148552357 (success, 5 target). `SECURITY.md`, `CHANGELOG.md`, PR template sudah ditambahkan. Sisa: `deny.toml`/`security.yml`. |
| Q7 Fase 9 isolasi/privacy | **DONE (gate GO, CI pending)** | Kontrak `Origin`/`TabMode`/`CspPolicy`/`PermissionKind`/`SecurityState`. `browser-net`: CORS (preflight/credentials/wildcard rules), CSP parser+checker (connect-src di client, script-src gate di app; directive lain parse+API checker, enforcement load-point menyusul), HSTS in-memory 1000 entri, blocker trie domain embedded (per-tab/global, sebelum DNS), private cookie jar+cache RAM per tab dan cookie dibersihkan saat mode tab berganti. `browser-storage`: `OriginStorage` per-origin (label sanitasi + SHA-256, atomic write, quota 5 MiB/origin + 64 MiB global), sessionStorage RAM per tab+origin, private no-disk, site-data clear. `browser-ui`: badge private, toggle blocker, status TLS, permission prompt glass, fallback Tab crashed. Audit keamanan read-only ronde 1-3: **4 Major ditutup** (`file://` dari konten web, private mode tidak bisa dimasuki, cookie `Domain` public suffix, badge private basi). Verifikasi final: **GO (0 Blocker, 0 Major)**; sisa Minor tidak memblokir. Draft PR #4: https://github.com/afrizal1211/browser/pull/4 (branch `phase-9/isolation-privacy-security`, HEAD kode `42d1cb7`). Gate lokal: fmt/clippy semua mode 0, workspace test hijau, window 10, GPU paint 19; CI PR #4 pending. |

## Fase 10 checkpoint (branch `phase-10/desktop-ux-daily`)

- Kontrak: `UiPreferences`/`StoredPreferences` diperluas (GPU pref, font, search template, download dir, blocker, keybindings) + sanitasi; API download dan `DailyState`/`FindState` di `browser-ui`; aksi zoom/find/history/bookmark/reader/screenshot.
- `browser-net`: streaming download manager selesai, 12 test download lulus; `set_streaming_transport` sudah dipasang di app.
- `browser-ui`: daily-driver UI selesai (omnibox URL/search, autocomplete, TLS popover, find bar, bookmark/history overlay, reader toggle, zoom, Ctrl+1..9, middle-click tab, drag fallback, screenshot dispatch, Wayland app-id/WM_CLASS).
- Packaging: `.desktop`, ikon SVG glass, `docs/CONFIGURATION.md` selesai; `StartupWMClass` diselaraskan ke `com.afrizal1211.Browser`.
- `apps/browser`: prefs, session restore (tab normal saja), find-in-page, screenshot PNG CPU, zoom/reader/history/bookmark actions, XDG/Windows path, streaming transport terpasang.
- Gate lokal: fmt 0, clippy workspace + window 0, test workspace hijau, window 10 test.
- Draft PR #5: https://github.com/afrizal1211/browser/pull/5 (HEAD `a406975`; CI 50248689919 pending). Audit keamanan read-only sedang berjalan.
- Belum ada merge atau tag `v0.5.0`.

## Gate & hasil terakhir

- Lokal (branch phase-6 saat merge): fmt 0, clippy 0 (default + window + paint-gpu), test workspace 169 passed.
- Lokal sesi ini (branch phase-7): `fmt --check` 0; `clippy --workspace --all-targets -D warnings` 0; `clippy -p browser --features window` 0; `test --workspace` 0 gagal; `test -p browser --features window` 9 lulus; `test -p browser-js` 13 lulus. Fuzz `js_eval` belum bisa dicek lokal karena header C++ standar tidak ada di environment ini.
- Draft PR #2: https://github.com/afrizal1211/browser/pull/2. CI **success** untuk HEAD kode `f6990ad` (run 50156004915) dan commit sebelumnya: 50148428909, 50148601713, 50148759364, 50149451046, 50149641615, 50149906881, 50152924129, 50153118426, 50153231020, 50153365591, 50154912694, 50155172501 (`check-linux` + `check-windows`). Run untuk HEAD dokumen `1afb862` masih pending (50156125231).
- Audit keamanan final Fase 7: **GO (0 Blocker, 0 Major)**. Sisa Minor tercatat di `docs/MORNING_REPORT.md`. Fuzz dispatch 50148552357 (matriks termasuk `js_eval`) **success**: https://github.com/afrizal1211/browser/actions/runs/50148552357
- CI PR #1: run 50135076279 + 50135938878 **check-linux & check-windows pass**.
- Lokal Fase 9 (branch `phase-9`): `cargo fmt --check` 0; `cargo clippy --workspace --all-targets -D warnings` 0; `cargo test --workspace` 0 gagal; `cargo clippy/test -p browser --features window` 0 / 9 lulus; `browser-net` 81, `browser-storage` 32, `browser-ui` 26, `browser-js` 18 test lulus.
- Release tag `v0.1.0` (dari sesi sebelumnya, sebelum mode semalaman): run 50137226125 **success termasuk publish** — https://github.com/afrizal1211/browser/releases/tag/v0.1.0 (4 aset). Tag tidak disentuh selama mode semalaman.
- `cargo audit`: 0 vulnerabilities, 1 allowed warning (`ttf-parser` unmaintained via fontdue).

## Keputusan penting yang sudah diambil

- Engine JS: **rquickjs** (probe lokal: `cargo check` 5,4 dtk/RSS 277 MB vs boa 15 dtk/823 MB; kuota via `set_memory_limit`/`set_max_stack_size`/`set_interrupt_handler`). Integrasi hanya di branch fase-7 sebagai Draft PR — tidak merge tanpa konfirmasi pagi.
- SSRF: guard hanya untuk `PageInitiated`; navigasi address-bar (`UserInitiated`) ke loopback privat tetap diizinkan atas niat pengguna (keputusan di `ARCHITECTURE.md`).
- `Stop`: token kooperatif + abort task; respons basi tidak menimpa state.

## Instruksi next step bila sesi terputus

1. Branch aktif `phase-9/isolation-privacy-security`; audit final GO dan Draft PR #4 sudah dibuat.
2. Tunggu CI PR #4 hijau. Jika gagal: perbaiki di branch yang sama, jangan push ke `main`.
3. Tinjau PR #4. **Jangan merge atau tag `v0.4.0` tanpa konfirmasi pagi.**
4. PR #2 (`v0.2.0`) dan PR #3 (`v0.3.0`) tetap Draft dan belum di-merge.
5. Q6 sisa: `deny.toml`/`security.yml`.
6. Sebelum berhenti: perbarui file ini + `docs/MORNING_REPORT.md` di branch terakhir yang dikerjakan.

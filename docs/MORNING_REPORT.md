# Morning Report

## Fase 12 / release/v1.0.0 (terbaru)

Status: release candidate di Draft PR #7. Audit final A/B/C: **GO**.
CI PR #7 (run 50286498252) pending. **Tag `v1.0.0` sudah ada dari sesi
lain** dan tidak diubah; tidak ada tag baru yang dibuat.

- Branch: `release/v1.0.0`, HEAD `8a5b132`.
- Base: commit tag `v1.0.0` lama (`f4fc329`) plus fix Phase 11, karena
  `main` belum memuat Fase 7–11.
- PR: https://github.com/afrizal1211/browser/pull/7

### (a) Fitur selesai per wave

- **Wave A:** `Origin`, `ContainerId`, `SitePrefs`, `TabLifecycleState`,
  `HandoffPolicy`, `ProxyConfig`, `DohConfig`, `SecretString`, limit
  ResourceLimits baru, dan konfigurasi UI baru.
- **Wave B:** container-partitioned cookie/cache, DoH berbatas dengan
  SSRF validation + address pinning, HTTP proxy rules (credential
  redacted), rule-list matcher linear, container/session storage,
  UserCSS/userscript registry, encrypted sync bundle Argon2id +
  ChaCha20-Poly1305, UserCSS engine, cosmetic filter, ruby defaults.
- **Wave C:** sanitized Markdown/single-file HTML export dengan
  `max_export_bytes`; ruby UA styling. Belum: auto-contrast scrim,
  layout CJK/ruby khusus.
- **Wave D:** tab hibernation/restore dengan skip form dirty, external
  media handoff argv tanpa shell, site-prefs JS switch untuk event,
  DevTools selection fix. Belum: Command Palette, Vim hints, IME,
  Split View, Vertical Tabs, permission state machine, container/sync UI.

### (b) Soak dan benchmark

- Soak 200 tab + churn JS: lulus.
- Snapshot headless lintas fixture (basic, grid, forms, media query,
  dark/light, js_interactive, malformed nesting, dll): deterministik.
- Baseline benchmark: `docs/PERFORMANCE.md`.

### (c) Audit final

- Auditor A (`browser-net`, storage, CI, fuzz, lockfile): **GO**.
- Auditor B (`browser-dom`, CSS, layout, JS): **GO**.
- Auditor C (`browser-paint`, UI, app, docs): **GO**.
- Sisa temuan adalah Minor terdokumentasi; tidak ada Blocker/Major terbuka.

### (d) Verifikasi lokal

`cargo fmt --check`, clippy workspace/window/GPU, dan
`cargo test --workspace` hijau. Jumlah test crate terakhir: net 100,
storage 54, CSS 91, DOM 18, JS 18, UI 69, window app 11 + 2 + 2.

### (e) Konfirmasi yang dibutuhkan

1. Putuskan tag `v1.0.0` yang sudah ada: jangan dipindah tanpa keputusan
   eksplisit, atau rilis memakai nama tag baru.
2. Setujui merge PR #7 ke `main`.
3. Setujui dry-run `gh workflow run release.yml --ref main` dan smoke test
   Linux di Bazzite Wayland 165 Hz.
4. Setujui perintah tag final setelah konflik di atas diselesaikan.

---

Tanggal: 2026-12-18 (sesi lanjutan). Branch terakhir:
`phase-9/isolation-privacy-security`. Fase 7+8 sudah merged ke `main`
(`1132cb7`); tag `v0.3.0` belum dibuat. Fase 9: audit final **GO** dan CI
PR #4 hijau. Merge dan tag `v0.4.0` menunggu konfirmasi eksplisit.

## 1. Status Queue

| Queue | Status | Alasan |
| --- | --- | --- |
| Q1 dry-run release & fuzz | **DONE** | `release.yml` 50137824221 dan `fuzz.yml` 50137824276 sukses di `main`. |
| Q2 full audit baseline | **DONE** | `docs/AUDIT_REPORT.md` berisi matriks fitur, Blocker yang sudah diperbaiki, Major tersisa, dan status invarian. |
| Q3 Fase 6 hardening | **DONE** | Sudah di-merge ke `main` (`43ed261`); delta re-audit GO. |
| Q4 Fase 7 rquickjs sandbox | **DONE (gate GO)** | Implementasi dan gate lokal lulus. Tiga ronde audit menutup 1 Blocker dan 4 Major; verifikasi final **GO (0 Blocker, 0 Major)**. CI hijau untuk HEAD kode `f6990ad`. |
| Q5 Fase 8 | **DONE (merged)** | PR #3 merged ke `main` (`1132cb7`), CI hijau. |
| Q6 fallback | **SEBAGIAN** | `js_eval` fuzz target, `SECURITY.md`, `CHANGELOG.md` draft, dan PR template ditambahkan. |
| Q7 Fase 9 | **DONE (gate GO)** | Isolasi tab, CORS/CSP/HSTS/blocker, web storage per-origin, private mode RAM. Audit read-only ronde 1-3 menutup 4 Major; verifikasi final **GO (0 Blocker, 0 Major)**. Draft PR #4, CI 50208676724 hijau. |

## 2. Branch, Commit, dan URL

- Fase 9: branch `phase-9/isolation-privacy-security`, HEAD kode `42d1cb7`
- Draft PR #4: https://github.com/afrizal1211/browser/pull/4
- CI PR #4 **hijau**: https://github.com/afrizal1211/browser/actions/runs/50208676724 (`check-linux` + `check-windows`)
- Audit Fase 9 final: **GO (0 Blocker, 0 Major)**

Riwayat Fase 7:

- Branch: `phase-7/rquickjs-sandbox`
- HEAD kode: `f6990ad`; dokumen checkpoint: commit terakhir di branch
- Draft PR: https://github.com/afrizal1211/browser/pull/2
- CI sukses untuk commit sampai `6b0dc68` (HEAD terbaru masih pending):
  - https://github.com/afrizal1211/browser/actions/runs/50148428909
  - https://github.com/afrizal1211/browser/actions/runs/50148601713
  - https://github.com/afrizal1211/browser/actions/runs/50148759364
  - https://github.com/afrizal1211/browser/actions/runs/50149451046
  - https://github.com/afrizal1211/browser/actions/runs/50149641615
  - https://github.com/afrizal1211/browser/actions/runs/50149906881
  - https://github.com/afrizal1211/browser/actions/runs/50152924129
  - https://github.com/afrizal1211/browser/actions/runs/50153118426
  - https://github.com/afrizal1211/browser/actions/runs/50153231020
  - https://github.com/afrizal1211/browser/actions/runs/50153365591
- Fuzz dispatch (matriks termasuk `js_eval`) **success**:
  https://github.com/afrizal1211/browser/actions/runs/50148552357
- Release dry-run `main`: https://github.com/afrizal1211/browser/actions/runs/50137824221
- Fuzz `main`: https://github.com/afrizal1211/browser/actions/runs/50137824276

## 3. Artefak Dry-Run v0.1.0

Artefak release dispatch diunggah oleh run 50137824221. Perintah unduh:

```sh
gh run download 50137824221
```

Sebelum smoke test, cek isi dan checksum:

```sh
sha256sum -c *.sha256
tar -tzf browser-*linux-x86_64*.tar.gz | head
```

Smoke test di Bazzite Wayland 165 Hz:

```sh
./browser --backend gpu --gpu low --url https://example.com
./browser --backend gpu --gpu high-perf --url https://example.com
```

## 4. Temuan Keamanan

Sudah diperbaiki di branch Q4:

- Interrupt handler memakai `try_lock`, jadi tidak bisa deadlock saat lock shared state dipegang callback native.
- Redirect fetch dari JS dibatasi same-origin sebelum hop berikutnya dikirim; cookie/credential origin tujuan tidak pernah terpakai. Host juga menolak fetch lintas origin (defense in depth).
- `fetch` mendaftarkan promise sebelum memanggil host, dan satu antrean hasil fetch dipakai bersama oleh semua turn halaman.
- Header sensitif tidak diteruskan ke JavaScript.
- Snapshot DOM hanya menyimpan teks pada node teks; teks elemen diturunkan dari children.
- Nama tag, nama atribut, nilai atribut, listener, dan antrean mutasi DOM dibatasi saat ditulis; atribut punya budget per dokumen.
- `textContent` tidak lagi terpotong di 256 karakter; teks dibatasi per node dan per dokumen, dan text node lama dipakai ulang/dihapus agar tidak menumpuk.
- Tab yang ditutup membuang engine, heap JS, dan dokumen.
- `<script>` non-JS tidak dieksekusi; `setInterval`/`clearInterval` tersedia.
- Layout ditandai dirty hanya jika JS benar-benar memutasi DOM.

Masih terbuka:

- Audit final `sa-auditor`: **GO (0 Blocker, 0 Major)**. Sisa Minor tidak memblokir.
- Minor audit yang belum ditutup: isolasi handle `__handle` bisa dipalsukan, belum ada `removeEventListener`/bubbling, Stop belum memutus fetch script yang sedang blocking, dan guard SSRF memblokir halaman lokal same-origin.
- Isolasi tab masih thread-level, bukan process-level.
- CORS/CSP/blocker adalah lingkup Fase 9.
- CI hijau untuk HEAD kode `f6990ad` (run 50156004915). Run untuk commit dokumen terakhir tidak memengaruhi kode.

## 5. Perintah Pagi

PR #2 dan #3 sudah merged ke `main`; Fase 9 tinggal ditinjau.

```sh
gh pr checks 4
gh pr view 4 --web
# tinjau diff, lalu setelah disetujui:
gh pr merge 4 --squash --delete-branch
git switch main
git pull --ff-only
git tag -a v0.4.0 -m "Release v0.4.0"
git push origin v0.4.0
gh workflow run release.yml --ref v0.4.0
gh run list --workflow release.yml --limit 1
```

Tag `v0.3.0` belum dibuat; putuskan apakah perlu tag retroaktif untuk Fase 8 atau langsung `v0.4.0`.

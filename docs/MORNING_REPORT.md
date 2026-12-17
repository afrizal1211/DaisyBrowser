# Morning Report

Tanggal: 2026-12-18 (sesi lanjutan). Branch terakhir:
`phase-7/rquickjs-sandbox`, HEAD `859cb91`, Draft PR #2.

## 1. Status Queue

| Queue | Status | Alasan |
| --- | --- | --- |
| Q1 dry-run release & fuzz | **DONE** | `release.yml` 50137824221 dan `fuzz.yml` 50137824276 sukses di `main`. |
| Q2 full audit baseline | **DONE** | `docs/AUDIT_REPORT.md` berisi matriks fitur, Blocker yang sudah diperbaiki, Major tersisa, dan status invarian. |
| Q3 Fase 6 hardening | **DONE** | Sudah di-merge ke `main` (`43ed261`); delta re-audit GO. |
| Q4 Fase 7 rquickjs sandbox | **IN_PROGRESS** | Implementasi dan gate lokal lulus. Audit `sa-auditor` dan CI/Fuzz untuk HEAD terakhir belum selesai. |
| Q5 Fase 8 | **SKIPPED** | Syarat masuk Q5 belum terpenuhi: audit Q4 belum GO dan CI HEAD belum hijau. |
| Q6 fallback | **SEBAGIAN** | `js_eval` fuzz target, `SECURITY.md`, `CHANGELOG.md` draft, dan PR template ditambahkan. |

## 2. Branch, Commit, dan URL

- Branch: `phase-7/rquickjs-sandbox`
- HEAD: `859cb91` (`test: reject cross-origin fetch before the host bridge`)
- Draft PR: https://github.com/afrizal1211/browser/pull/2
- CI sukses terakhir untuk commit sampai `f0f2a3a`:
  - https://github.com/afrizal1211/browser/actions/runs/50148428909
  - https://github.com/afrizal1211/browser/actions/runs/50148601713
  - https://github.com/afrizal1211/browser/actions/runs/50148759364
- Fuzz dispatch (matriks kini termasuk `js_eval`, in progress):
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

- Interrupt handler tidak lagi bisa deadlock saat mengambil lock shared state.
- `fetch` mendaftarkan promise sebelum memanggil host, dan menolak URL lintas origin di engine.
- Host juga menolak fetch lintas origin (defense in depth).
- Header sensitif tidak diteruskan ke JavaScript.
- Antrean mutasi DOM dibatasi, bukan hanya diperiksa setelah tumbuh.
- Layout ditandai dirty hanya jika JS benar-benar memutasi DOM.

Masih terbuka:

- Hasil audit keamanan independen `sa-auditor` belum diterima.
- `js_eval` belum bisa dibangun lokal karena environment tidak punya header C++ standar; CI Fuzz yang memvalidasi.
- Isolasi tab masih thread-level, bukan process-level.
- CORS/CSP/blocker adalah lingkup Fase 9.
- CI dan Fuzz untuk HEAD `859cb91` belum selesai saat laporan ditulis.

## 5. Perintah Pagi

```sh
gh pr checks 2
gh pr view 2 --web
# tinjau diff, lalu setelah disetujui:
gh pr merge 2 --squash --delete-branch
git switch main
git pull --ff-only
git tag -a v0.2.0 -m "Release v0.2.0"
git push origin v0.2.0
gh workflow run release.yml --ref v0.2.0
gh run list --workflow release.yml --limit 1
```

Q5 baru boleh dimulai setelah `v0.2.0` (atau PR #2) dianggap stabil, sebagai branch stacked dari `phase-7/rquickjs-sandbox`.

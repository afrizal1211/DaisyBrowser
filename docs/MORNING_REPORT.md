# Morning Report

Tanggal: 2026-12-18 (sesi lanjutan). Branch terakhir:
`phase-8/web-compat-forms-gpu` (stacked di atas `phase-7/rquickjs-sandbox`
@ `cae416d`, Draft PR #2). Fase 8 selesai di gate lokal; menunggu PR Fase 8
+ CI. Merge dan tag `v0.3.0` menunggu konfirmasi eksplisit.

## 1. Status Queue

| Queue | Status | Alasan |
| --- | --- | --- |
| Q1 dry-run release & fuzz | **DONE** | `release.yml` 50137824221 dan `fuzz.yml` 50137824276 sukses di `main`. |
| Q2 full audit baseline | **DONE** | `docs/AUDIT_REPORT.md` berisi matriks fitur, Blocker yang sudah diperbaiki, Major tersisa, dan status invarian. |
| Q3 Fase 6 hardening | **DONE** | Sudah di-merge ke `main` (`43ed261`); delta re-audit GO. |
| Q4 Fase 7 rquickjs sandbox | **DONE (gate GO)** | Implementasi dan gate lokal lulus. Tiga ronde audit menutup 1 Blocker dan 4 Major; verifikasi final **GO (0 Blocker, 0 Major)**. CI hijau untuk HEAD kode `f6990ad`. |
| Q5 Fase 8 | **DONE (gate lokal)** | Branch `phase-8/web-compat-forms-gpu`: CSS pseudo/`var()`/`calc()`/grid-template, layout grid+stacking+overflow+tabel dasar, paint CPU/GPU parity + atlas berbudget, form interaktif + mask password. SVG ditunda. Gate: clippy semua mode 0, test workspace 224 + window 9 + GPU paint 19 lulus. |
| Q6 fallback | **SEBAGIAN** | `js_eval` fuzz target, `SECURITY.md`, `CHANGELOG.md` draft, dan PR template ditambahkan. |

## 2. Branch, Commit, dan URL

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

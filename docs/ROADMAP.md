# Roadmap dan Aturan Kerja

Dokumen ini adalah kontrak kerja proyek `afrizal1211/browser` dari baseline
`v0.1.0` sampai rilis `v1.0.0`. Isinya menetapkan urutan fase, syarat keluar
setiap fase, invarian arsitektur yang tidak boleh dilanggar, dan aturan
perubahan sehari-hari.

- **Baseline:** `v0.1.0` (Fase 0–5 sudah ada di `main`)
- **Target:** `v1.0.0`
- **Platform utama:** Linux Wayland (Bazzite KDE Plasma 6); portabilitas build
  Windows x86_64
- **Hardware acuan:** 1920x1080 sampai 165 Hz, Intel UHD melalui ANV, dan
  RTX 3050 Ti melalui driver NVIDIA open
- **Prinsip:** keamanan default, determinisme, tanpa panic pada input tidak
  tepercaya, dan satu gate kualitas per fase

## 1. Peta Fase dan Rilis

| Fase | Rilis | Fokus | Status |
| --- | --- | --- | --- |
| 6 | pra-`v0.2.0` (patch `v0.1.x` bila perlu) | Hardening pra-JS | Berikutnya |
| 7 | `v0.2.0` | `rquickjs` sandbox | Direncanakan |
| 8 | `v0.3.0` | Web compat, form, GPU atlas | Direncanakan |
| 9 | `v0.4.0` | Isolasi, privacy, CORS, CSP, blocker | Direncanakan |
| 10 | `v0.5.0` | Desktop UX daily driver | Direncanakan |
| 11 | `v0.6.0`–`v0.9.0-rc` | Performa 165 Hz, DevTools, fuzz, deny | Direncanakan |
| 12 | `v1.0.0` | Soak test, security review, rilis | Direncanakan |

Fase 6 adalah gate sebelum JavaScript masuk. Fase ini tidak wajib menghasilkan
tag minor baru; bila ada perbaikan yang perlu dirilis, gunakan patch `v0.1.x`.

## 2. Detail Fase

### Fase 6: Hardening pra-JS

**Tujuan:** menutup utang keamanan dan stabilitas sebelum engine skrip
diaktifkan.

**Lingkup:**

- Tutup dua temuan yang sudah tercatat di `ARCHITECTURE.md`: pemisahan cache
  berdasarkan `Vary`, dan penjagaan alamat privat untuk request yang dimulai
  halaman (subresource/JS), termasuk pertahanan DNS rebinding. Navigasi
  top-level dari address bar ke host loopback/privat tetap diizinkan karena
  niat pengguna.
- Audit seluruh jalur input tidak tepercaya: HTML, CSS, gambar, JSON
  penyimpanan, URL, cookie, dan header HTTP.
- Pastikan `ResourceLimits` dan sanitizer penyimpanan berlaku sebelum
  alokasi atau render.
- Perluas target fuzz yang relevan dan simpan corpus regresi.
- Tinjau kembali temuan Phase 0 yang masih terbuka dan tandai mana yang
  menjadi blocker Fase 8.

**Gate keluar:**

- Tidak ada temuan P0/P1 terbuka.
- Test regresi untuk `Vary` dan alamat privat lulus.
- Tidak ada `unwrap()`, `expect()`, atau `panic!()` pada jalur input tidak
  tepercaya.
- Fuzz smoke bersih untuk target yang berubah.
- `cargo fmt`, `cargo clippy -D warnings`, `cargo test`, dan `cargo deny`
  lulus.
- `ARCHITECTURE.md` diperbarui bila ada perubahan perilaku.

### Fase 7: `rquickjs` sandbox (`v0.2.0`)

**Tujuan:** menjalankan JavaScript melalui `browser-js` dengan sandbox yang
tidak memberi akses ambient ke host.

**Lingkup:**

- Integrasikan `rquickjs` di balik trait `ScriptEngine`; tipe `rquickjs`
  tidak bocor ke API publik `browser-js`.
- Tidak ada akses filesystem, network, process, environment, atau host clock
  secara default. Semua kemampuan diberikan eksplisit sebagai capability.
- Batas memori, stack, waktu eksekusi, dan interrupt handler wajib ada.
- Realm terpisah per origin/tab; tidak ada global object bersama antar tab.
- DOM bridge minimal dan eksplisit; setiap operasi bridge divalidasi.
- Uji percobaan escape: `eval`, `Function`, import dinamis, akses
  `fetch`/`require`/`process`, prototype pollution, dan akses lintas realm.
- Uji timeout infinite loop, OOM, dan stack overflow harus menghasilkan error
  yang terkendali, bukan crash.

**Gate keluar:**

- Semua uji sandbox dan isolasi lintas tab lulus.
- Tidak ada jalur network/filesystem/process dari skrip.
- Batas resource terbukti lewat test.
- Fuzz input skrip/HTML tidak menemukan panic.
- Threat model sandbox ditulis dan ditinjau.
- Rilis `v0.2.0` dengan catatan rilis.

### Fase 8: Web compat, form, dan GPU atlas (`v0.3.0`)

**Tujuan:** membuat halaman web umum dan form dasar dapat dipakai, serta
mematangkan jalur GPU untuk konten nyata.

**Lingkup:**

- Perluas kompatibilitas HTML/CSS berbasis fixture nyata; prioritas pada
  layout umum, media queries, dan perilaku error yang toleran.
- Form: kontrol input, validasi, fokus, seleksi, submit GET/POST, encoding
  form, dan event dasar.
- GPU: glyph atlas, image atlas, batching, batas ukuran tekstur, dan upload
  yang aman. Fallback CPU tetap berfungsi.
- Selesaikan kebijakan alpha surface dan fallback present mode; jangan
  menambah ketergantungan `winit` ke `browser-paint`.
- Pertahankan `PowerPreference::LowPower` sebagai default; `HighPerformance`
  hanya lewat override eksplisit.

**Gate keluar:**

- Matriks fixture form dan halaman umum lulus.
- Golden image test untuk CPU dan GPU lulus; tidak ada regresi visual yang
  tidak disetujui.
- Penggunaan memori atlas dibatasi dan diuji.
- Semua invarian arsitektur tetap hijau.
- Rilis `v0.3.0` dengan catatan rilis.

### Fase 9: Isolasi, privacy, CORS, CSP, dan blocker (`v0.4.0`)

**Tujuan:** menegakkan batas origin dan kebijakan privasi sebelum browser
dipakai untuk situs nyata.

**Lingkup:**

- Isolasi penyimpanan, cookie, cache, dan realm skrip per origin; tidak ada
  kebocoran DOM/data antar origin.
- Penegakan CORS: preflight, kredensial, header respons, dan error yang aman.
- Parser dan penegak CSP untuk directive utama; uji bypass umum.
- Blocker tracker/iklan berbasis daftar lokal dengan mekanisme pembaruan yang
  terkontrol. Navigasi top-level tidak boleh rusak.
- Referrer policy, mixed content, permissions, dan pemisahan cookie/cache.
- Penjagaan alamat privat juga berlaku untuk subresource dan request dari
  skrip.

**Gate keluar:**

- Suite CORS dan CSP lulus, termasuk corpus bypass.
- Test kebocoran lintas origin lulus.
- Blocker tidak memblokir navigasi top-level yang diminta pengguna.
- Dokumentasi privasi dan threat model diperbarui.
- Rilis `v0.4.0` dengan catatan rilis.

### Fase 10: Desktop UX daily driver (`v0.5.0`)

**Tujuan:** menjadikan browser nyaman dipakai sehari-hari di desktop.

**Lingkup:**

- Tab strip, siklus hidup tab, session restore, dan pemulihan setelah crash.
- Riwayat, bookmark, download, halaman pengaturan, find-in-page, zoom, dan
  shortcut keyboard.
- Menu konteks, drag/drop, notifikasi, aksesibilitas, dan HiDPI.
- Chrome tetap memakai *transparent glass*; preferensi reduce-transparency
  dihormati.
- Navigasi keyboard penuh dan fokus yang terlihat.

**Gate keluar:**

- Checklist daily driver lulus: buka/tutup tab, restore, download, history,
  bookmark, find, zoom, dan keyboard-only.
- Tidak ada P0/P1 UX terbuka.
- Tidak ada kebocoran sumber daya pada sesi panjang.
- Rilis `v0.5.0` dengan catatan rilis.

### Fase 11: Performa 165 Hz, DevTools, fuzz, dan deny (`v0.6.0`–`v0.9.0-rc`)

**Tujuan:** mematangkan performa dan alat diagnostik, lalu membekukan fitur
menuju release candidate.

**Lingkup:**

- Frame pacing untuk 165 Hz. Anggaran frame adalah sekitar 6,06 ms; target
  adalah headroom, bukan pemakaian anggaran 100%.
- Ukur input-to-photon latency, waktu layout/paint, alokasi per frame, dan
  penggunaan memori. Setiap optimasi harus punya angka sebelum/sesudah.
- DevTools minimal: console, elements, network, dan performance.
- Fuzz seluruh parser dan bridge JS; jalankan juga di CI terjadwal.
- `cargo deny` untuk license, advisory, ban, dan source; tambahkan
  `cargo-audit` pada jalur supply chain.
- Tag antara `v0.6.0` sampai `v0.8.0` boleh dipakai untuk iterasi. `v0.9.0-rc`
  adalah feature freeze: hanya perbaikan blocker.

**Gate keluar untuk `v0.9.0-rc`:**

- Target performa referensi tercapai pada hardware acuan; regresi di luar
  anggaran harus disetujui secara eksplisit.
- DevTools minimal berfungsi.
- Fuzz dan `cargo deny` bersih.
- Tidak ada P0/P1 terbuka.
- Semua invarian arsitektur diverifikasi ulang.
- Hanya perbaikan blocker yang masuk setelah RC.

### Fase 12: Soak test, security review, dan `v1.0.0`

**Tujuan:** membuktikan stabilitas dan keamanan sebelum rilis 1.0.

**Lingkup:**

- Soak test multi-jam: buka/tutup tab, navigasi, form, skrip, ganti backend
  CPU/GPU, suspend/resume, dan sesi panjang. Pantau RSS, file descriptor,
  memori GPU, surface, thread, dan crash log.
- Security review menyeluruh: threat model, sandbox escape, CORS/CSP, alamat
  privat, audit dependensi, corpus fuzz, manajemen secret, dan supply chain.
- Audit akhir semua invarian arsitektur.
- Siapkan catatan rilis, dokumentasi pengguna, dan changelog.

**Gate keluar:**

- Tidak ada P0/P1 terbuka.
- Temuan keamanan ditutup atau diterima secara eksplisit dengan owner.
- Soak test tidak menunjukkan kebocoran atau crash yang belum dijelaskan.
- Semua invarian arsitektur lulus.
- Build rilis memakai `--locked`.
- Tag `v1.0.0` dan catatan rilis diterbitkan.

## 3. Invarian Arsitektur

Invarian berikut wajib dijaga di semua fase. Pelanggaran adalah blocker, bukan
diskusi gaya.

| ID | Invarian | Penegakan |
| --- | --- | --- |
| A1 | `browser-css` tidak bergantung pada `browser-dom` | Review manifest dan `cargo tree -p browser-css`; CSS hanya memakai signature dan tipe dari `browser-core`. |
| A2 | `browser-layout` mengimpor `browser-paint` dengan `default-features = false` | Manifest dan `cargo tree -e features`; backend GPU tidak boleh ikut terbangun karena layout. |
| A3 | `browser-ui` bebas impor langsung `wgpu` dan `browser-layout` | Review manifest dan kode; UI hanya memakai perintah backend-neutral. |
| A4 | `browser-paint` bebas `winit` | Review manifest; windowing hanya di app crate. |
| A5 | `StyleMap` dan `LayoutTree` memakai `BTreeMap` deterministik | Review tipe dan field; golden display-list test harus stabil. |
| A6 | `DisplayCommand` tetap `#[non_exhaustive]` | Review source; match eksternal wajib punya wildcard. |
| A7 | Default `PowerPreference::LowPower` (Intel UHD), dengan override eksplisit `HighPerformance` (RTX 3050 Ti) | Test default `GpuPreference` dan konfigurasi GPU; override hanya dari pilihan pengguna. |
| A8 | Chrome memakai *transparent glass*; reduce-transparency dihormati | Golden chrome test dan test opacity. |
| A9 | `CARGO_BUILD_JOBS=4` untuk build lokal/CI | Konfigurasi environment dan dokumentasi build. |
| A10 | `Cargo.lock` wajib di-commit; rilis memakai `--locked` | Pemeriksaan git dan workflow rilis. |
| A11 | Nol `unwrap()`, `expect()`, atau `panic!()` pada input tidak tepercaya | Review, lint terarah, dan fuzz panic-free. |

Aturan tambahan dari `ARCHITECTURE.md`: `unsafe` hanya diizinkan pada helper
pembuatan surface GPU yang terdokumentasi; semua crate lain memakai
`#![forbid(unsafe_code)]`.

## 4. Aturan Kerja

### 4.1 Branch, PR, dan fase

- `main` selalu hijau. Tidak ada push langsung ke `main`.
- Satu fase dikerjakan pada satu rangkaian branch/PR. Jangan campur fase.
- Fase berikutnya dimulai hanya setelah gate fase sebelumnya lulus.
- Nama branch disarankan: `phase/<nomor>-<ringkas>`.
- Commit memakai Conventional Commits (`feat:`, `fix:`, `docs:`, `test:`,
  `build:`, `ci:`, `refactor:`).
- Setiap PR mencantumkan fase terkait, bukti test, dan checklist invarian.
- Perubahan dokumen boleh menjadi PR terpisah dan tidak menaikkan versi.

### 4.2 Gate kualitas wajib

Sebelum merge, jalankan minimal:

```sh
cargo fmt --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
cargo deny check
```

Tambahan sesuai perubahan:

- Fuzz smoke untuk parser yang berubah.
- Build GPU dan build portabilitas Windows x86_64 di CI.
- Benchmark sebelum/sesudah untuk perubahan performa.
- Golden image test untuk perubahan paint/layout.

PR tidak digabung selama gate merah.

### 4.3 Dependensi dan build

- Utamakan yang sudah ada: stdlib, fitur platform, atau dependensi yang sudah
  terpasang. Dependensi baru harus punya alasan dan ditinjau.
- Setiap perubahan dependensi memperbarui `Cargo.lock`; lockfile wajib
  di-commit.
- `CARGO_BUILD_JOBS=4` dipakai untuk membatasi penggunaan memori.
- Crate `fuzz/` tetap di luar workspace utama.
- Jangan menambah fitur default yang menarik backend GPU atau windowing ke
  crate yang tidak membutuhkannya.

### 4.4 Input tidak tepercaya dan keamanan

- Semua input dari halaman, jaringan, dan penyimpanan melewati batas resource
  dan sanitizer.
- Jangan memakai `unwrap()`, `expect()`, atau `panic!()` pada jalur input
  tidak tepercaya; kembalikan error yang terklasifikasi.
- Jangan mencatat header sensitif, cookie, token, atau isi halaman ke log.
- URL divalidasi sebelum dipakai; kredensial tertanam ditolak.
- Request dari halaman ke alamat privat harus diblokir, termasuk setelah
  resolusi DNS.
- Sandbox skrip tidak mendapat kemampuan host tanpa capability eksplisit.

### 4.5 Determinisme dan performa

- Urutan iterasi yang memengaruhi output render harus deterministik;
  `BTreeMap` dipakai di `StyleMap` dan `LayoutTree`.
- Perubahan layout/paint harus punya golden test.
- Perubahan performa harus punya pengukuran. Target akhir Fase 11 adalah
  165 Hz pada hardware acuan dengan headroom.
- Jangan mengorbankan keamanan atau determinisme demi angka benchmark.

### 4.6 Dokumentasi dan rilis

- `ARCHITECTURE.md` diperbarui saat kontrak crate, keamanan, atau kebijakan GPU
  berubah.
- `ROADMAP.md` diperbarui saat fase dimulai, gate berubah, atau temuan baru
  memengaruhi urutan.
- `CHANGELOG.md` dan catatan rilis wajib untuk setiap tag.
- Versi mengikuti SemVer. Tag rilis dibuat hanya setelah gate fase lulus.
- Build rilis memakai `--locked`.

## 5. Definition of Done per Fase

Sebuah fase boleh ditutup hanya jika:

- [ ] Lingkup fase selesai atau sisa pekerjaan dipindahkan ke fase lain dengan
      persetujuan tertulis.
- [ ] Semua invarian arsitektur diperiksa.
- [ ] Test unit, integrasi, golden, dan fuzz yang relevan lulus.
- [ ] Performa diukur bila fase menyentuh render, layout, atau I/O.
- [ ] Audit keamanan dan threat model diperbarui.
- [ ] Dokumentasi dan changelog diperbarui.
- [ ] Tidak ada P0/P1 terbuka.
- [ ] CI hijau, termasuk GPU dan Windows bila relevan.
- [ ] Tag dan catatan rilis dibuat untuk fase yang memang merilis versi.

## 6. Aturan untuk Perubahan Dokumen Ini

- Perubahan roadmap harus lewat PR dan menjelaskan fase atau gate yang
  terpengaruh.
- Jangan menandai fase selesai sebelum gate keluar terpenuhi.
- Jangan mengubah invarian arsitektur tanpa keputusan eksplisit dan
  pembaruan `ARCHITECTURE.md`.
- Task yang hanya menambah dokumen tidak boleh mengubah kode engine, fitur
  Cargo, atau versi workspace.

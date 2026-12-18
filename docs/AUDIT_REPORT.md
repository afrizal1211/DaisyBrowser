# Audit Report — Baseline v0.1.0 (Fase 5 + Fase 6 delta)

Tanggal audit: 2026-12-17/18. Auditor: `sa-auditor` (read-only) per fase,
delta re-audit Fase 6, dan verifikasi coordinator. Commit yang diaudit:
`f02b285` (Fase 4) → `4b3f02d` (Fase 5) → `49b183f` + `c63ef2c` (Fase 6, PR #1).

Verdict akhir pra-rilis: **0 Blocker, 0 Major keamanan terbuka.** Sisa
item di bawah adalah Minor / utang terdokumentasi, bukan blocker rilis.

## Matriks fitur terverifikasi

| Area | Status | Bukti |
| --- | --- | --- |
| Parser HTML toleran + limit node/depth | ✅ | `browser-dom` tests + fixtures Fase 2 |
| CSS parser/selector/cascade/inheritance | ✅ | `browser-css` 53 tests, selector cache Fase 6 |
| Layout taffy + display list deterministik | ✅ | `browser-layout` 13 tests, golden geometry fixtures |
| Paint CPU (tiny-skia + fontdue + image registry) | ✅ | pixel tests headless (`browser-paint`) |
| Paint GPU (wgpu SDF + scissor) | ✅ compile+smoke | clippy `backend-gpu` lokal & CI; smoke window GPU 6 dtk. Text/Image = fallback terdokumentasi |
| UI glass chrome + scroll + input + window | ✅ | `browser-ui` 26 tests (feature window) |
| Network (rustls, redirect manual, cookie RFC 6265, SSRF guard) | ✅ | `browser-net` 34 tests offline |
| Storage (JSON envelope + atomic FS write) | ✅ | `browser-storage` tests incl. fault injection |
| App worker + presenters + `Stop` nyata | ✅ | regresi `stop_cancels_inflight_fetch`, `stop_after_other_command`, navigasi sukses |
| Fuzzing (4 target cargo-fuzz) | ✅ | smoke lokal 20 dtk/target + CI mingguan hijau |
| Dependensi (`cargo audit`) | ✅ | 0 vulnerabilities; 1 allowed warning (ttf-parser unmaintained) |

## Blocker — semua sudah diperbaiki & diregresi

| # | Temuan | Fix (commit) |
| --- | --- | --- |
| Fase 5 B1 | Baca file lokal tak terbatas (FIFO/`/dev/zero` hang/OOM) | `read_bounded_bytes/text`: cek regular-file + `take(cap+1)` di semua titik baca aplikasi |
| Fase 5 B2 | Cookie `Domain` tak terverifikasi (cookie tossing, `Domain=com`) | RFC 6265 domain-match + host-only + path boundary + hapus `Max-Age<=0` + parse `Expires` + cap jar; test `cookie_domain_and_path_rules`, `cookie_ipv6_and_trailing_dot_rules` |
| Fase 5 B3 | Worker memakai cache lama tak berbatas (credentialed tersimpan) | Worker beralih ke `TabbedNetClient` (budget byte + skip redirect/Set-Cookie/credentialed) |
| Fase 6 B1 | Navigasi http sukses deadlock (runtime current-thread + spawn) | Runtime worker multi-thread + test `successful_http_navigation_completes` |
| Fase 6 M1 | CGNAT `100.64/10` tidak terblokir SSRF | Rentang ditambahkan ke `ipv4_is_blocked` + test |
| Fase 6 M2 | Overflow tanggal cookie (hari raksasa) | Validasi range hari/jam + checked arithmetic + test `cookie_expires_huge_day_does_not_panic` |
| Fase 6 B1b | `Stop` kelaparan di belakang perintah pending lain | `poll_stop` men-drain channel+pending sekaligus + test `stop_after_other_command_still_cancels` |

## Major yang tersisa (keputusan sadar, bukan blocker)

- **SSRF TOCTOU residual:** guard memvalidasi IP hasil resolusi DNS per hop,
  tetapi transport me-resolve ulang saat connect (pinning konektor belum
  ada). *Page-initiated* fetching diblokir untuk rentang privat; navigasi
  address-bar ke alamat privat tetap diizinkan atas niat pengguna.
- **Cache root `NetClient`** masih URL-keyed tanpa `Vary` (jalur tabbed
  sudah Vary-aware). Integrasi JS/SSRF wajib lewat jalur tabbed.
- **Kinerja resolusi style**: selector kini di-cache ter-parse (Fase 6),
  tetapi signature inline-style tetap di-parse ulang per relayout pada
  jalur app (batas ukuran inline kini ditegakkan).

## Minor terbuka (dicatat, ditunda)

- GPU: `TextRun`/`Image` belum digambar (fallback terdokumentasi);
  `PostMultiplied` mismatch premultiplied diketahui sejak Fase 0.
- Layout: inline/inline-block diperlakukan block-level; urutan paint =
  DOM preorder (tanpa promosi stacking positioned); `position: sticky`
  berperilaku seperti konten normal terhadap scroll.
- CSS: pseudo-class berat (selain yang didukung) tidak pernah match;
  `var()`/`calc()`/grid belum ada (Fase 8); `flex-grow` dst. sudah terpetakan.
- Storage: direktori induk belum di-`sync_all` setelah rename; file temp
  basi tidak di-GC.
- App: `Stop` kooperatif antar-hop (request yang sedang berjalan di
  dalam satu hop hanya berakhir lewat timeout per-hop); jendela busy-pump
  `about_to_wait` untuk skeleton (produksi perlu `ControlFlow::Wait`).

## Invarian arsitektur (terverifikasi tiap fase)

- `browser-css` 0 dependensi ke `browser-dom` (hanya doc comment).
- `browser-layout` → `browser-paint` dengan `default-features = false`.
- `browser-paint` bebas `winit`; `browser-ui` bebas impor `wgpu`/`browser-layout` langsung.
- `DisplayCommand` tetap `#[non_exhaustive]`; `StyleMap`/`LayoutTree` `BTreeMap` deterministik.
- `PowerPreference::LowPower` default; `HighPerformance` opt-in eksplisit.
- `Cargo.lock` ter-commit sejak Fase 0; build rilis `--locked`.
- Nol `unwrap()`/`expect()`/`panic!()`/`todo!()` di jalur input tak tepercaya;
  satu-satunya `unsafe` produksi adalah helper permukaan GPU (`create_surface_from_raw`)
  dengan kontrak SAFETY terdokumentasi dan disiplin kepemilikan `Arc<Window>`.

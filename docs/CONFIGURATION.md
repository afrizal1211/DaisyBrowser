# Configuration

This page covers building, installing, and configuring the `browser` desktop
application. The primary target is Linux with a Wayland session (Bazzite,
KDE Plasma 6); Windows x86_64 is a portability target.

Paths in this document use placeholders such as `$HOME`, `$XDG_CONFIG_HOME`,
and `%USERPROFILE%`. Replace them with the values of your own environment.

## Build

The project is a Rust workspace. The desktop binary is the `browser` package
in `apps/browser`.

### Linux (Bazzite / KDE Plasma 6, Wayland)

Required packages:

- Rust stable toolchain (edition 2021).
- A C toolchain (`gcc`/`g++` or `clang`) for the QuickJS build in
  `browser-js`.
- `pkg-config`.
- Wayland and keyboard support: `wayland-devel`, `libxkbcommon-devel`.
- X11 fallback support: `libX11-devel`.
- GPU support: `vulkan-loader-devel`.
- Font discovery: `fontconfig-devel`.

On Fedora-family systems the package names are, for example:

```sh
sudo dnf install pkgconf-pkg-config wayland-devel libxkbcommon-devel \
  libX11-devel vulkan-loader-devel fontconfig-devel gcc gcc-c++ make
```

Bazzite is an image-based system. If the packages are not already present,
install them into a container (toolbox/distrobox) and build there, or layer
them with `rpm-ostree` instead of writing into `/usr` directly.

Build the interactive browser with the default CPU backend:

```sh
cargo build --release --locked -p browser --features window
```

Build with both paint backends (the combination used by the release
workflow):

```sh
cargo build --release --locked -p browser --features backend-cpu,backend-gpu,window
```

Build a GPU-only binary:

```sh
cargo build --release --locked -p browser --no-default-features \
  --features backend-gpu,window
```

A GPU-only build has no CPU backend, so start it with `--backend gpu`.

Build the headless binary (no windowing code):

```sh
cargo build --release --locked -p browser
```

The binary is written to `target/release/browser`.

### Windows

Requirements:

- Rust stable with the MSVC toolchain.
- Visual Studio Build Tools with the "Desktop development with C++" workload
  and the Windows SDK.

No extra system libraries are needed. The same `cargo build` commands apply;
the binary is `target\release\browser.exe`.

### Feature flags

| Feature | Default | Effect |
| --- | --- | --- |
| `backend-cpu` | yes | `tiny-skia` CPU rasterizer and `softbuffer` presentation. |
| `backend-gpu` | no | `wgpu` GPU rasterizer and presentation. |
| `window` | no | `winit` event loop and the interactive window application. |

Without `window` the binary only runs the headless pipeline or prints the
stub message. Without any paint backend the corresponding `--backend` choice
fails at startup.

## Install

### Linux (user-level)

Install the binary, desktop entry, and icon under `$HOME` so an immutable
Bazzite image does not need to be changed:

```sh
install -Dm755 target/release/browser "$HOME/.local/bin/browser"
install -Dm644 packaging/com.afrizal1211.Browser.desktop \
  "${XDG_DATA_HOME:-$HOME/.local/share}/applications/com.afrizal1211.Browser.desktop"
install -Dm644 packaging/com.afrizal1211.Browser.svg \
  "${XDG_DATA_HOME:-$HOME/.local/share}/icons/hicolor/scalable/apps/com.afrizal1211.Browser.svg"
```

Make sure `$HOME/.local/bin` is on `PATH`. KDE usually picks up the entry on
its own; if it does not, refresh the caches:

```sh
update-desktop-database "${XDG_DATA_HOME:-$HOME/.local/share}/applications" 2>/dev/null || true
kbuildsycoca6 2>/dev/null || true
```

For a system-wide install, use `/usr/local/bin` and
`/usr/local/share/applications` instead. On Bazzite, prefer the user-level
paths above.

### Windows

There is no installer. Copy `target\release\browser.exe` to a directory of your
choice and run it from there, or add that directory to `PATH`. Configuration
is described below.

## Command line

```text
Usage: browser [--url URL] [--backend cpu|gpu] [--gpu low|high-perf] [--headless-dump] [--scroll PX] [--viewport WxH]

Options:
  --url URL          Initial page URL or local file path (headless-dump pipeline)
  --backend KIND     cpu (default, tiny-skia) or gpu (wgpu, requires backend-gpu feature)
  --gpu PREF         low (default, LowPower) or high-perf (HighPerformance); gpu backend only
  --headless-dump    Run local-file pipeline and print layout/display-list dump (no window)
  --scroll PX        Vertical scroll offset in px for headless-dump (default 0)
  --viewport WxH     Viewport size for headless-dump (default 800x600)
  --help             Show this help
```

The value forms `--url=URL`, `--backend=KIND`, `--gpu=PREF`, `--scroll=PX`, and
`--viewport=WxH` are also accepted.

### Options

| Option | Values | Notes |
| --- | --- | --- |
| `--url` | URL or path | Opens the page in window mode. In headless mode only local paths and `file://` URLs are accepted. Relative paths resolve against the current directory. |
| `--backend` | `cpu`, `gpu` | Default `cpu`. `gpu` requires a build with `backend-gpu`. |
| `--gpu` | `low`, `high-perf` | Default `low` (integrated/low-power adapter). `high-perf` requests the discrete GPU. Only meaningful with `--backend gpu`. |
| `--headless-dump` | flag | Parses a local HTML file, resolves CSS, lays it out, and prints the layout tree plus the display list. No window is opened. |
| `--scroll` | finite number ≥ 0 | Vertical scroll offset for the headless dump. Default `0`. |
| `--viewport` | `WIDTHxHEIGHT` | Positive finite numbers, for example `1024x768`. Used by the headless dump and as the initial window size in window mode. Default `800x600`. |
| `-h`, `--help` | flag | Prints the usage text. |

### Examples

```sh
# Interactive window, CPU backend.
browser

# Open a page.
browser --url https://example.com

# Prefer the discrete GPU.
browser --backend gpu --gpu high-perf

# Headless layout dump of a local file.
browser --headless-dump --url fixtures/basic.html --viewport 1024x768

# Headless dump scrolled down by 120 px.
browser --headless-dump --url fixtures/long_document.html --scroll 120
```

### Backend availability

Backends are compile-time features. Requesting one that was not compiled in
fails with a non-zero exit status and an explanatory message, for example:

```text
gpu backend was not compiled in; rebuild with --features backend-gpu
```

Use `--backend cpu` as the fallback when GPU initialization fails.

## Files and paths

### Linux (XDG)

All persistent application data lives under one root:

- `$XDG_CONFIG_HOME/browser` when `XDG_CONFIG_HOME` is set to an absolute path.
- `$HOME/.config/browser` otherwise.

A relative `XDG_CONFIG_HOME` is ignored, as required by the XDG Base Directory
specification.

| File or directory | Contents |
| --- | --- |
| `preferences` | Theme, blocker, session restore, GPU preference, download directory, keybinding overrides. |
| `bookmarks` | Saved bookmarks. |
| `history` | Browsing history. At most 10,000 entries are retained. |
| `session` | Open normal-tab URLs and the active tab index. Written only while session restore is enabled. |
| `web-storage/` | Per-origin site storage (`localStorage`, persisted state) used by pages. |

The directory is created lazily. Individual files appear when the browser
writes that kind of data. A crashed write can leave a `*.tmp-*` file behind;
it is ignored when reading and can be deleted manually.

There is currently no separate `XDG_DATA_HOME` or `XDG_CACHE_HOME` location:
site storage sits under the configuration root and the HTTP cache is kept in
memory. If `HOME` is unset or empty, the browser prints a warning and runs
without persistence.

### Windows

The same resolution applies with Windows paths:

- `XDG_CONFIG_HOME` if set and absolute, for example `%APPDATA%`.
- Otherwise `HOME` is used, yielding `%HOME%\.config\browser`.
- If neither is set, persistence is disabled.

`HOME` is normally not set in PowerShell or `cmd.exe`, while `USERPROFILE` is.
To keep bookmarks, history, and preferences, set one of them before launching:

```powershell
$env:HOME = $env:USERPROFILE
```

or:

```powershell
$env:XDG_CONFIG_HOME = "$env:APPDATA"
```

### Web storage quotas

Page storage is bounded:

- 5 MiB per origin.
- 64 MiB across all origins.
- Session storage is per tab and is discarded when the tab closes.

Private tabs keep their storage in memory only and never write it to disk.

### Downloads

Files the browser saves use the first available directory from this list:

1. The `download_dir` preference, when it is non-empty.
2. `$XDG_DOWNLOAD_DIR`, when it is set to an absolute path.
3. `$HOME/Downloads`.
4. The current working directory.

On Windows the same order applies, with `HOME` standing in for the user
profile. `XDG_DOWNLOAD_DIR` is usually defined by the desktop's
`user-dirs.dirs` file on Linux. The directory is created when a file is saved.

## Preferences

Preferences are stored in the `preferences` file described above. The file is
a versioned envelope:

```json
{"schema_version":1,"kind":"preferences","payload":[123,34,...]}
```

`payload` is a UTF-8 JSON object encoded as an array of byte values. The
browser writes and reads this format; it is not intended for casual manual
editing.

### Preference keys

| Key | Default | Meaning |
| --- | --- | --- |
| `dark_theme` | `true` | Prefer the dark chrome theme. |
| `glass_opacity` | `0.85` | Glass chrome opacity, clamped to `0.0..=1.0`. |
| `reduce_transparency` | `false` | Disable transparency effects (accessibility). |
| `font_scale_percent` | `100` | UI font scale, clamped to `50..=300`. |
| `restore_session` | `false` | Reopen the previous session at startup. |
| `high_perf_gpu` | `false` | Prefer the discrete/high-performance GPU adapter. |
| `default_font_family` | `sans-serif` | Default UI and page font family, at most 256 characters. |
| `search_engine_template` | `https://duckduckgo.com/?q={query}` | Omnibox search URL. Must contain `{query}` and be a valid URL after substitution. |
| `download_dir` | empty | Directory for saved files. Empty uses the fallback chain above. NUL bytes are stripped and the value is capped at 4096 characters. |
| `blocker_enabled` | `true` | Tracker blocker state. |
| `keybindings` | `{}` | Custom keyboard overrides, action name to key chord. Entries are capped at 128 characters per side and 256 entries. |

### Advanced: editing stored preferences

There is no separate settings file and no command-line flag for most
preferences. If you need to change a value that the in-app UI does not expose,
edit the stored record while the browser is closed. Back it up first.

The following standard-library Python snippet creates the record from the
defaults when it does not exist and updates selected keys:

```python
import json, os, pathlib

root = pathlib.Path(os.environ.get("XDG_CONFIG_HOME") or
                    pathlib.Path.home() / ".config") / "browser"
path = root / "preferences"

defaults = {
    "dark_theme": True, "glass_opacity": 0.85, "reduce_transparency": False,
    "font_scale_percent": 100, "restore_session": False, "high_perf_gpu": False,
    "default_font_family": "sans-serif",
    "search_engine_template": "https://duckduckgo.com/?q={query}",
    "download_dir": "", "blocker_enabled": True, "keybindings": {},
}
if path.exists():
    envelope = json.loads(path.read_text(encoding="utf-8"))
    prefs = {**defaults, **json.loads(bytes(envelope["payload"]))}
else:
    envelope = {"schema_version": 1, "kind": "preferences", "payload": []}
    prefs = dict(defaults)

prefs.update({
    "restore_session": True,
    # "download_dir": str(pathlib.Path.home() / "Downloads"),
})

envelope["payload"] = list(json.dumps(prefs, separators=(",", ":")).encode())
path.parent.mkdir(parents=True, exist_ok=True)
path.write_text(json.dumps(envelope, separators=(",", ":")), encoding="utf-8")
```

Changes take effect on the next launch. Invalid values are sanitized on load:
the browser falls back to a default rather than using an out-of-range value.

## Session restore

Session restore is off by default. When `restore_session` is `true`:

- Normal tabs with a committed URL are saved to the `session` file.
- Private tabs are never saved.
- At startup, if `--url` was not given, the saved tabs are reopened and the
  saved active tab is navigated.
- Passing `--url` skips restore and opens only that page.

If restore does not happen, check that the preference is `true`, that the
previous run used normal tabs, and that `HOME`/`XDG_CONFIG_HOME` resolved to the
same configuration root both times.

## Private mode

Press `Ctrl+Shift+P` or click the private badge in the toolbar to switch the
active tab between normal and private mode. The next new tab inherits the last
mode.

Private tabs:

- Keep cookies, cache, and site storage in memory for that tab.
- Write no site data to disk.
- Drop their storage when the tab closes or switches back to normal mode.
- Are excluded from session restore.

Private mode does not disable the tracker blocker and does not hide network
traffic from the operating system or network provider.

## Tracker blocker

The blocker is enabled by default and can be toggled per tab from the toolbar
(the shield next to the status area). Blocked hosts come from a list compiled
into the binary; matching is by domain suffix, so blocking `doubleclick.net`
also blocks `ads.doubleclick.net` but not `notdoubleclick.net`.

Top-level navigation is never blocked. Only subresources are filtered, so a
page you asked for always loads. The list holds at most 4096 domains, and no
network request is made to update it.

## GPU preference

The GPU backend selects a `wgpu` adapter:

- `--gpu low` (default) requests `PowerPreference::LowPower`, normally the
  integrated GPU.
- `--gpu high-perf` requests `PowerPreference::HighPerformance`, normally the
  discrete GPU.

The stored `high_perf_gpu` preference requests the same high-performance
adapter when `--gpu` is left at its default `low` setting. The CPU backend
ignores both settings.

On hybrid systems (for example Intel UHD plus an NVIDIA RTX GPU), the actual
adapter still depends on the Vulkan drivers installed and on the compositor.
If the GPU backend fails to start, retry with `--backend cpu`.

## Keyboard shortcuts

Modifiers: `Ctrl` means `Cmd` on macOS-style keyboards. `Alt` is the usual
`Alt`/`Option` key.

| Shortcut | Action |
| --- | --- |
| `Ctrl+T` | New tab |
| `Ctrl+W` | Close tab |
| `Ctrl+R`, `F5` | Reload |
| `Alt+Left` | Back |
| `Alt+Right` | Forward |
| `Ctrl+L` | Focus the address bar |
| `Ctrl+Tab` | Next tab |
| `Ctrl+Shift+Tab` | Previous tab |
| `Ctrl+Shift+P` | Toggle private mode |
| `Ctrl+F` | Open find-in-page |
| `Ctrl++`, `Ctrl+=` | Zoom in |
| `Ctrl+-` | Zoom out |
| `Ctrl+0` | Reset zoom to 100% |
| `Ctrl+H` | Toggle the history panel |
| `Ctrl+Shift+B` | Toggle the bookmarks panel |
| `Ctrl+Alt+R` | Toggle reader mode |
| `Ctrl+Shift+S` | Export the page as a PNG screenshot (CPU backend only) |
| `Ctrl+1` … `Ctrl+8` | Activate the nth tab |
| `Ctrl+9` | Activate the last tab |

In the find bar, `Enter` goes to the next match, `Shift+Enter` to the previous
match, and `Escape` closes the bar.

### Address bar

`Enter` navigates or searches, `Backspace`/`Delete` edit, `Home`/`End` and the
arrow keys move the cursor, `Ctrl+A` selects all. Typed text without `Ctrl` or
`Alt` is inserted at the cursor.

### Page

`Tab` and `Shift+Tab` move focus between form controls. Mouse clicks, wheel
scrolling, and form input are handled by the page surface.

## Troubleshooting

| Symptom | Likely cause | Fix |
| --- | --- | --- |
| `browser stub: windowing requires --features window` | Built without the `window` feature. | Rebuild with `--features window`, or use `--headless-dump`. |
| `gpu backend was not compiled in` | `--backend gpu` on a CPU-only build. | Rebuild with `backend-gpu`, or use `--backend cpu`. |
| `cpu backend was not compiled in` | GPU-only build without `--backend gpu`. | Pass `--backend gpu`, or build with `backend-cpu`. |
| Window does not open | No graphical session, or a compositor/driver problem. | Run inside the Plasma Wayland session, not over SSH or a TTY. Retry with `--backend cpu`. |
| Black or flickering window on GPU | GPU adapter or driver issue. | Try `--backend cpu`, then `--gpu low`, then update the Vulkan driver. |
| `storage unavailable (...); running without persistence` | `HOME` is unset or empty. | Set `HOME` (Windows: `$env:HOME = $env:USERPROFILE`) or an absolute `XDG_CONFIG_HOME`. |
| Bookmarks/history/session missing after restart | Different environment or config root between runs. | Launch with the same `HOME`/`XDG_CONFIG_HOME`. |
| Session not restored | `restore_session` is false, the tabs were private, or `--url` was passed. | Enable the preference and start without `--url`. |
| Icon or desktop entry missing | Data files were not installed under an XDG path. | Install both files under `$XDG_DATA_HOME` and refresh the KDE cache with `kbuildsycoca6`. |
| Taskbar groups the window under a generic name | No explicit Wayland `app_id`/X11 `WM_CLASS` is set by the application; `StartupWMClass` in the desktop entry may not match. | Check the window class reported by the compositor; a source-level app id change may be needed. |
| Saved file not where expected | `download_dir` is empty and no XDG download directory is configured. | Set `download_dir`, or `$XDG_DOWNLOAD_DIR`, or ensure `$HOME/Downloads` exists. |
| `headless-dump supports local files only` | Passed an `http://` or `https://` URL with `--headless-dump`. | Download the file first or open the URL in window mode. |
| `invalid --viewport value` | Not in `WxH` form, or a dimension is zero/negative/non-finite. | Use a value such as `1024x768`. |
| `invalid --scroll value` | Negative or non-finite number. | Use a finite number ≥ 0. |
| Build fails on missing `wayland`, `xkbcommon`, `fontconfig`, or `X11` | Development packages are absent. | Install the packages listed in the build section. |
| Build fails in the QuickJS C build | No C compiler. | Install `gcc`/`clang` (Linux) or the MSVC C++ workload (Windows). |

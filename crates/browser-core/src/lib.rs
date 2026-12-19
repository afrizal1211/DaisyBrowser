//! Shared contracts for the browser workspace.
//!
//! This crate owns identifiers, limits, transfer types, navigation commands
//! and events, and the object-safe DOM read interface. It must not depend on
//! any other workspace crate.

#![forbid(unsafe_code)]

use std::time::Duration;

use thiserror::Error;

pub use url::Url;

/// Tokio runtime re-export, available with the `async-rt` feature so
/// downstream async crates share one runtime version.
#[cfg(feature = "async-rt")]
pub use tokio as runtime;

/// Result alias used across the workspace.
pub type CoreResult<T> = Result<T, CoreError>;

/// Errors reported by core value types and the storage abstraction.
#[derive(Debug, Error)]
pub enum CoreError {
    #[error("invalid URL: {0}")]
    InvalidUrl(String),
    #[error("resource limit exceeded: {limit} exceeds maximum {max}")]
    ResourceLimitExceeded {
        /// Name of the exceeded limit.
        limit: &'static str,
        /// Configured maximum.
        max: usize,
    },
    #[error("invalid resource: {0}")]
    InvalidResource(String),
    #[error("navigation failed: {0}")]
    Navigation(String),
    #[error("network failed: {0}")]
    Network(String),
    #[error("storage failed: {0}")]
    Storage(String),
}

macro_rules! id_type {
    ($name:ident, $doc:literal) => {
        #[doc = $doc]
        #[derive(Clone, Copy, Debug, Default, Eq, Hash, Ord, PartialEq, PartialOrd)]
        pub struct $name(pub u64);

        impl $name {
            /// Creates an identifier from a raw value. Zero is reserved for
            /// "no identifier" in callers that need a sentinel.
            #[must_use]
            pub const fn new(value: u64) -> Self {
                Self(value)
            }

            /// Returns the raw identifier value.
            #[must_use]
            pub const fn get(self) -> u64 {
                self.0
            }
        }

        impl std::fmt::Display for $name {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                write!(f, "{}", self.0)
            }
        }
    };
}

id_type!(TabId, "Identifier of a browser tab.");
id_type!(TabGroupId, "Identifier of a tab group.");

/// Color token for a tab group (closed set; serialized by name).
#[derive(Clone, Copy, Debug, Default, Eq, Hash, PartialEq)]
pub enum GroupColor {
    /// Neutral gray.
    #[default]
    Gray,
    /// Blue.
    Blue,
    /// Red.
    Red,
    /// Yellow.
    Yellow,
    /// Green.
    Green,
    /// Pink.
    Pink,
    /// Purple.
    Purple,
    /// Cyan.
    Cyan,
}

impl GroupColor {
    /// All color tokens in declaration order.
    pub const ALL: [Self; 8] = [
        Self::Gray,
        Self::Blue,
        Self::Red,
        Self::Yellow,
        Self::Green,
        Self::Pink,
        Self::Purple,
        Self::Cyan,
    ];

    /// Stable serialized name.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Gray => "gray",
            Self::Blue => "blue",
            Self::Red => "red",
            Self::Yellow => "yellow",
            Self::Green => "green",
            Self::Pink => "pink",
            Self::Purple => "purple",
            Self::Cyan => "cyan",
        }
    }

    /// Parses a serialized name; unknown names fall back to gray.
    #[must_use]
    pub fn from_name(name: &str) -> Self {
        Self::ALL
            .into_iter()
            .find(|color| color.as_str() == name)
            .unwrap_or_default()
    }
}
id_type!(NodeId, "Identifier of a DOM node within one document.");
id_type!(
    ResourceId,
    "Identifier of a decoded/external resource (image, favicon)."
);
id_type!(
    ContainerId,
    "Multi-account container identifier (0 is the default profile)."
);

impl ContainerId {
    /// Default container/profile.
    pub const DEFAULT: Self = Self(0);
    /// Example development profile.
    pub const DEV: Self = Self(1);
    /// Example work profile.
    pub const WORK: Self = Self(2);
}

/// Detects a dark system color scheme without new dependencies:
/// `DAISY_PREFERS_DARK` override, `COLOR_SCHEME`, `GTK_THEME`, then
/// the gtk-3.0/gtk-4.0 `settings.ini` most Linux desktops write
/// (KDE Plasma sets `gtk-application-prefer-dark-theme=true`).
#[must_use]
pub fn system_prefers_dark() -> bool {
    use std::io::Read as _;
    if let Ok(value) = std::env::var("DAISY_PREFERS_DARK") {
        match value.trim().to_ascii_lowercase().as_str() {
            "1" | "true" | "dark" => return true,
            "0" | "false" | "light" => return false,
            _ => {}
        }
    }
    if let Ok(value) = std::env::var("COLOR_SCHEME") {
        if value.trim().eq_ignore_ascii_case("dark") {
            return true;
        }
        if value.trim().eq_ignore_ascii_case("light") {
            return false;
        }
    }
    if let Ok(value) = std::env::var("GTK_THEME") {
        if value.to_ascii_lowercase().contains("dark") {
            return true;
        }
    }
    let Some(home) = std::env::var_os("HOME") else {
        return false;
    };
    for version in ["gtk-3.0", "gtk-4.0"] {
        let path = std::path::Path::new(&home)
            .join(".config")
            .join(version)
            .join("settings.ini");
        let Ok(file) = std::fs::File::open(path) else {
            continue;
        };
        let mut bytes = Vec::new();
        let _ = file.take(65_536).read_to_end(&mut bytes);
        let text = String::from_utf8_lossy(&bytes);
        for line in text.lines().take(128) {
            let Some((key, value)) = line.split_once('=') else {
                continue;
            };
            let key = key.trim().to_ascii_lowercase();
            let value = value.trim().to_ascii_lowercase();
            if key == "gtk-application-prefer-dark-theme" {
                return value == "true";
            }
            if key == "gtk-theme-name" && value.contains("dark") {
                return true;
            }
        }
    }
    false
}

/// 8-bit-per-channel RGBA color, non-premultiplied.
#[derive(Clone, Copy, Debug, Default, Eq, Hash, PartialEq)]
pub struct Color {
    /// Red channel.
    pub r: u8,
    /// Green channel.
    pub g: u8,
    /// Blue channel.
    pub b: u8,
    /// Alpha channel; 255 is fully opaque.
    pub a: u8,
}

impl Color {
    /// Fully transparent black.
    pub const TRANSPARENT: Self = Self {
        r: 0,
        g: 0,
        b: 0,
        a: 0,
    };
    /// Opaque black.
    pub const BLACK: Self = Self {
        r: 0,
        g: 0,
        b: 0,
        a: 255,
    };
    /// Opaque white.
    pub const WHITE: Self = Self {
        r: 255,
        g: 255,
        b: 255,
        a: 255,
    };

    /// Creates a color from channels.
    #[must_use]
    pub const fn from_rgba(r: u8, g: u8, b: u8, a: u8) -> Self {
        Self { r, g, b, a }
    }

    /// Returns true when the color is fully transparent.
    #[must_use]
    pub const fn is_transparent(self) -> bool {
        self.a == 0
    }
}

/// Two-dimensional size in CSS pixels.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Size {
    /// Width in pixels.
    pub width: f32,
    /// Height in pixels.
    pub height: f32,
}

impl Size {
    /// Creates a size.
    #[must_use]
    pub const fn new(width: f32, height: f32) -> Self {
        Self { width, height }
    }

    /// Returns true when either dimension is zero or negative.
    #[must_use]
    pub const fn is_empty(self) -> bool {
        self.width <= 0.0 || self.height <= 0.0
    }
}

/// Axis-aligned rectangle in CSS pixels.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Rect {
    /// Left edge.
    pub x: f32,
    /// Top edge.
    pub y: f32,
    /// Width.
    pub width: f32,
    /// Height.
    pub height: f32,
}

impl Rect {
    /// Creates a rectangle.
    #[must_use]
    pub const fn new(x: f32, y: f32, width: f32, height: f32) -> Self {
        Self {
            x,
            y,
            width,
            height,
        }
    }

    /// Right edge coordinate.
    #[must_use]
    pub const fn right(self) -> f32 {
        self.x + self.width
    }

    /// Bottom edge coordinate.
    #[must_use]
    pub const fn bottom(self) -> f32 {
        self.y + self.height
    }

    /// Returns true when width or height is zero or negative.
    #[must_use]
    pub const fn is_empty(self) -> bool {
        self.width <= 0.0 || self.height <= 0.0
    }

    /// Returns true when the point lies inside the rectangle (edges inclusive).
    #[must_use]
    pub fn contains(&self, px: f32, py: f32) -> bool {
        px >= self.x && px <= self.right() && py >= self.y && py <= self.bottom()
    }

    /// Intersection with another rectangle; empty when disjoint.
    #[must_use]
    pub fn intersect(&self, other: &Self) -> Self {
        let x = self.x.max(other.x);
        let y = self.y.max(other.y);
        let right = self.right().min(other.right());
        let bottom = self.bottom().min(other.bottom());
        Self {
            x,
            y,
            width: (right - x).max(0.0),
            height: (bottom - y).max(0.0),
        }
    }
}

/// Edge thicknesses in CSS pixels (CSS order: top, right, bottom, left).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct EdgeSizes {
    /// Top edge.
    pub top: f32,
    /// Right edge.
    pub right: f32,
    /// Bottom edge.
    pub bottom: f32,
    /// Left edge.
    pub left: f32,
}

impl EdgeSizes {
    /// All edges zero.
    pub const ZERO: Self = Self {
        top: 0.0,
        right: 0.0,
        bottom: 0.0,
        left: 0.0,
    };

    /// Creates edge sizes in top/right/bottom/left order.
    #[must_use]
    pub const fn new(top: f32, right: f32, bottom: f32, left: f32) -> Self {
        Self {
            top,
            right,
            bottom,
            left,
        }
    }

    /// Sets every edge to the same value.
    #[must_use]
    pub const fn uniform(value: f32) -> Self {
        Self {
            top: value,
            right: value,
            bottom: value,
            left: value,
        }
    }

    /// Horizontal total (left + right).
    #[must_use]
    pub const fn horizontal_total(self) -> f32 {
        self.left + self.right
    }

    /// Vertical total (top + bottom).
    #[must_use]
    pub const fn vertical_total(self) -> f32 {
        self.top + self.bottom
    }
}

/// Hard limits protecting the process from unbounded allocations.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ResourceLimits {
    /// Maximum response body size in bytes (16 MiB).
    pub max_response_bytes: usize,
    /// Maximum redirects followed for one request.
    pub max_redirects: u32,
    /// Per-request network timeout.
    pub request_timeout: Duration,
    /// Maximum decoded image pixels (width * height).
    pub max_image_pixels: u64,
    /// Maximum number of DOM nodes in one document.
    pub max_dom_nodes: usize,
    /// Maximum DOM tree depth.
    pub max_dom_depth: usize,
    /// Maximum stylesheet size in bytes (4 MiB).
    pub max_css_bytes: usize,
    /// Maximum number of CSS rules.
    pub max_css_rules: usize,
    /// Maximum CSS nesting depth.
    pub max_css_nesting_depth: usize,
    /// Maximum UserCSS source bytes.
    pub max_usercss_bytes: usize,
    /// Maximum userscript source bytes.
    pub max_userscript_bytes: usize,
    /// Maximum tracker/filter rules loaded.
    pub max_filter_rules: usize,
    /// Maximum encrypted sync bundle bytes.
    pub max_sync_bundle_bytes: usize,
    /// Maximum page export bytes.
    pub max_export_bytes: usize,
    /// Maximum DoH response bytes.
    pub max_doh_response_bytes: usize,
}

impl Default for ResourceLimits {
    fn default() -> Self {
        Self {
            max_response_bytes: 16 * 1024 * 1024,
            max_redirects: 8,
            request_timeout: Duration::from_secs(15),
            max_image_pixels: 64_000_000,
            max_dom_nodes: 100_000,
            max_dom_depth: 256,
            max_css_bytes: 4 * 1024 * 1024,
            max_css_rules: 50_000,
            max_css_nesting_depth: 64,
            max_usercss_bytes: 1024 * 1024,
            max_userscript_bytes: 1024 * 1024,
            max_filter_rules: 50_000,
            max_sync_bundle_bytes: 32 * 1024 * 1024,
            max_export_bytes: 16 * 1024 * 1024,
            max_doh_response_bytes: 1024 * 1024,
        }
    }
}

/// HTTP method for a fetch request.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub enum HttpMethod {
    /// GET.
    #[default]
    Get,
    /// HEAD.
    Head,
    /// POST.
    Post,
    /// PUT.
    Put,
    /// DELETE.
    Delete,
    /// Extension method, sent as-is (must be a valid token).
    Other(String),
}

impl HttpMethod {
    /// Wire name of the method.
    #[must_use]
    pub fn as_str(&self) -> &str {
        match self {
            Self::Get => "GET",
            Self::Head => "HEAD",
            Self::Post => "POST",
            Self::Put => "PUT",
            Self::Delete => "DELETE",
            Self::Other(name) => name,
        }
    }
}

/// A single HTTP request handed to the network layer.
#[derive(Clone, Debug)]
pub struct FetchRequest {
    /// Target URL.
    pub url: Url,
    /// HTTP method.
    pub method: HttpMethod,
    /// Header name/value pairs in wire order.
    pub headers: Vec<(String, String)>,
    /// Optional request body.
    pub body: Option<Vec<u8>>,
}

impl FetchRequest {
    /// Creates a GET request with no headers and no body.
    #[must_use]
    pub fn get(url: Url) -> Self {
        Self {
            url,
            method: HttpMethod::Get,
            headers: Vec::new(),
            body: None,
        }
    }

    /// First value of a header, matched case-insensitively.
    #[must_use]
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }
}

/// A completed HTTP response.
#[derive(Clone, Debug)]
pub struct FetchResponse {
    /// HTTP status code.
    pub status: u16,
    /// Header name/value pairs in wire order.
    pub headers: Vec<(String, String)>,
    /// Response body bytes.
    pub body: Vec<u8>,
    /// URL after any redirects.
    pub final_url: Url,
}

impl FetchResponse {
    /// First value of a header, matched case-insensitively.
    #[must_use]
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }
}

/// A decoded raster image in RGBA8 order.
#[derive(Clone, Debug, Default)]
pub struct DecodedImage {
    /// Width in pixels.
    pub width: u32,
    /// Height in pixels.
    pub height: u32,
    /// Pixel bytes, row-major RGBA, length `width * height * 4`.
    pub rgba: Vec<u8>,
}

impl DecodedImage {
    /// Expected RGBA byte length, or `None` on overflow.
    #[must_use]
    pub fn expected_byte_len(&self) -> Option<usize> {
        (self.width as usize)
            .checked_mul(self.height as usize)?
            .checked_mul(4)
    }

    /// Pixel count, capped at `usize::MAX` on overflow.
    #[must_use]
    pub fn pixel_count(&self) -> u64 {
        u64::from(self.width).saturating_mul(u64::from(self.height))
    }

    /// Validates dimensions against limits and the RGBA buffer length.
    pub fn validate(&self, limits: &ResourceLimits) -> CoreResult<()> {
        if self.pixel_count() > limits.max_image_pixels {
            let max = match usize::try_from(limits.max_image_pixels) {
                Ok(value) => value,
                Err(_) => usize::MAX,
            };
            return Err(CoreError::ResourceLimitExceeded {
                limit: "max_image_pixels",
                max,
            });
        }
        match self.expected_byte_len() {
            Some(expected) if expected == self.rgba.len() => Ok(()),
            _ => Err(CoreError::InvalidResource(
                "decoded image buffer length does not match dimensions".to_owned(),
            )),
        }
    }
}

/// A stored bookmark. Timestamps are Unix epoch milliseconds.
#[derive(Clone, Debug)]
pub struct Bookmark {
    /// Stable bookmark identifier.
    pub id: ResourceId,
    /// User-visible title.
    pub title: String,
    /// Bookmarked URL.
    pub url: Url,
    /// Creation time, Unix epoch milliseconds.
    pub created_at_unix_ms: i64,
    /// Free-form tags (order preserved, duplicates not prevented here).
    pub tags: Vec<String>,
}

/// One visited-page record. Timestamps are Unix epoch milliseconds.
#[derive(Clone, Debug)]
pub struct HistoryEntry {
    /// Visited URL.
    pub url: Url,
    /// Page title at visit time.
    pub title: String,
    /// Visit time, Unix epoch milliseconds.
    pub visited_at_unix_ms: i64,
    /// Tab that performed the visit, when known.
    pub tab: Option<TabId>,
}

/// User preferences persisted by the storage layer.
///
/// Callers must sanitize untrusted values (see `browser-storage`)
/// before relying on ranges such as `glass_opacity`.
#[derive(Clone, Debug, PartialEq)]
pub struct UiPreferences {
    /// Prefer the dark chrome theme.
    pub dark_theme: bool,
    /// Glass/transparent chrome opacity (the `glass_alpha` knob),
    /// expected range 0.0..=1.0.
    pub glass_opacity: f32,
    /// Disable transparency effects (accessibility).
    pub reduce_transparency: bool,
    /// UI font scale in percent (the `font_scale` knob; 100 = default,
    /// expected range 50..=300).
    pub font_scale_percent: u16,
    /// Restore the previous session at startup.
    pub restore_session: bool,
    /// Prefer the discrete GPU adapter.
    pub high_perf_gpu: bool,
    /// Default UI/page font family.
    pub default_font_family: String,
    /// Search URL template; `{query}` is replaced by the encoded query.
    pub search_engine_template: String,
    /// Download directory; empty means the platform default.
    pub download_dir: String,
    /// Tracker blocker enabled.
    pub blocker_enabled: bool,
    /// Custom keybinding overrides (action name to key chord).
    pub keybindings: std::collections::BTreeMap<String, String>,
    /// Show the vertical tab rail.
    pub vertical_tabs: bool,
    /// Enable split view.
    pub split_view_enabled: bool,
    /// Adapt glass text scrim to the background.
    pub auto_contrast_scrim: bool,
    /// Idle seconds before a background tab is hibernated.
    pub hibernation_idle_secs: u64,
}

impl Default for UiPreferences {
    fn default() -> Self {
        Self {
            dark_theme: true,
            glass_opacity: 0.85,
            reduce_transparency: false,
            font_scale_percent: 100,
            restore_session: false,
            high_perf_gpu: false,
            default_font_family: "sans-serif".to_owned(),
            search_engine_template: "https://duckduckgo.com/?q={query}".to_owned(),
            download_dir: String::new(),
            blocker_enabled: true,
            keybindings: std::collections::BTreeMap::new(),
            vertical_tabs: false,
            split_view_enabled: false,
            auto_contrast_scrim: true,
            hibernation_idle_secs: 900,
        }
    }
}

/// Identifier for one download.
pub type DownloadId = u64;

/// Request for a streaming download.
#[derive(Clone, Debug, PartialEq)]
pub struct DownloadRequest {
    /// Source URL.
    pub url: Url,
    /// Server or caller suggested file name.
    pub suggested_name: String,
    /// Destination directory (already resolved by the caller).
    pub directory: String,
}

/// Throttled progress snapshot.
#[derive(Clone, Debug, PartialEq)]
pub struct DownloadProgress {
    /// Download identifier.
    pub id: DownloadId,
    /// Bytes written.
    pub downloaded: u64,
    /// Total bytes when the server declared a length.
    pub total: Option<u64>,
    /// Final path being written.
    pub path: String,
}

/// Download lifecycle events delivered to the UI.
#[derive(Clone, Debug, PartialEq)]
pub enum DownloadEvent {
    /// Temporary file created.
    Started {
        /// Download identifier.
        id: DownloadId,
        /// Final destination path.
        path: String,
    },
    /// Throttled progress.
    Progress(DownloadProgress),
    /// Atomic rename to the final path succeeded.
    Completed {
        /// Download identifier.
        id: DownloadId,
        /// Final path.
        path: String,
    },
    /// Cancelled by the user or tab close.
    Cancelled {
        /// Download identifier.
        id: DownloadId,
    },
    /// Download failed.
    Failed {
        /// Download identifier.
        id: DownloadId,
        /// Sanitized reason.
        message: String,
    },
}

/// Sink for download events. Implementations must be cheap and non-blocking.
pub trait DownloadObserver: Send {
    /// Receives one event.
    fn on_event(&mut self, event: &DownloadEvent);
}

/// Makes an untrusted suggested name safe on Linux and Windows.
///
/// Keeps only the final path component, replaces control and Windows
/// reserved characters, rejects `.`/`..`, prefixes reserved device names
/// (`CON`, `NUL`, `PRN`, `COM1`, ...), and caps the result at 200 chars.
#[must_use]
pub fn sanitize_download_filename(input: &str) -> String {
    let last = input.rsplit(['/', '\\']).next().unwrap_or(input);
    let mut name: String = last
        .chars()
        .map(|c| {
            if c.is_control()
                || is_bidi_control(c)
                || matches!(c, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*')
            {
                '_'
            } else {
                c
            }
        })
        .collect();
    name = name.trim_end_matches([' ', '.']).to_owned();
    if name.is_empty() || name == "." || name == ".." {
        return "download".to_owned();
    }
    let stem = name
        .split('.')
        .next()
        .unwrap_or(&name)
        .trim_end_matches([' ', '.'])
        .replace('¹', "1")
        .replace('²', "2")
        .replace('³', "3")
        .to_ascii_uppercase();
    let reserved = matches!(
        stem.as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "CLOCK$" | "CONIN$" | "CONOUT$"
    ) || (stem.len() == 4
        && (stem.starts_with("COM") || stem.starts_with("LPT"))
        && stem.as_bytes()[3].is_ascii_digit());
    if reserved {
        name.insert(0, '_');
    }
    let capped: String = name.chars().take(200).collect();
    let capped = capped.trim_end_matches([' ', '.']);
    if capped.is_empty() {
        "download".to_owned()
    } else {
        capped.to_owned()
    }
}

fn is_bidi_control(c: char) -> bool {
    matches!(
        c,
        '\u{061C}'
            | '\u{200E}'
            | '\u{200F}'
            | '\u{202A}'..='\u{202E}'
            | '\u{2066}'..='\u{2069}'
    )
}

/// Minimal key/value byte store abstraction. Object-safe.
pub trait StorageStore: Send + Sync {
    /// Reads a value.
    fn get(&self, key: &str) -> CoreResult<Option<Vec<u8>>>;

    /// Writes a value, replacing any existing entry.
    fn put(&self, key: &str, value: &[u8]) -> CoreResult<()>;

    /// Removes a value; removing a missing key is not an error.
    fn delete(&self, key: &str) -> CoreResult<()>;

    /// Lists all keys in the store.
    fn keys(&self) -> CoreResult<Vec<String>>;
}

/// Commands sent from chrome UI to navigation/network layers.
#[derive(Clone, Debug, PartialEq)]
pub enum NavCommand {
    /// Navigate the active tab to a URL.
    Navigate {
        /// Destination URL.
        url: Url,
    },
    /// Navigate a specific tab.
    NavigateTab {
        /// Target tab.
        tab: TabId,
        /// Destination URL.
        url: Url,
    },
    /// Go back in tab history.
    GoBack {
        /// Target tab.
        tab: TabId,
    },
    /// Go forward in tab history.
    GoForward {
        /// Target tab.
        tab: TabId,
    },
    /// Reload the tab.
    Reload {
        /// Target tab.
        tab: TabId,
    },
    /// Stop the in-flight load.
    Stop {
        /// Target tab.
        tab: TabId,
    },
    /// Open a new tab, optionally pre-navigated.
    NewTab {
        /// Optional initial URL.
        url: Option<Url>,
    },
    /// Close a tab.
    CloseTab {
        /// Tab to close.
        tab: TabId,
    },
    /// Make a tab active.
    ActivateTab {
        /// Tab to activate.
        tab: TabId,
    },
}

/// Events emitted by navigation/network layers toward the UI.
#[derive(Clone, Debug, PartialEq)]
pub enum NavEvent {
    /// A load has started.
    Started {
        /// Tab loading.
        tab: TabId,
        /// URL being loaded.
        url: Url,
    },
    /// A redirect is being followed.
    Redirected {
        /// Tab loading.
        tab: TabId,
        /// Redirect source.
        from: Url,
        /// Redirect target.
        to: Url,
    },
    /// Response committed; document available.
    Committed {
        /// Tab loading.
        tab: TabId,
        /// Final URL after redirects.
        url: Url,
        /// HTTP status code.
        status: u16,
    },
    /// Load progress, fraction in 0.0..=1.0 when known.
    Progress {
        /// Tab loading.
        tab: TabId,
        /// Completion fraction; `-1.0` means unknown.
        fraction: f32,
    },
    /// Document title changed.
    TitleChanged {
        /// Tab whose title changed.
        tab: TabId,
        /// New title.
        title: String,
    },
    /// Load finished successfully.
    Finished {
        /// Tab that finished.
        tab: TabId,
        /// Final URL.
        url: Url,
    },
    /// Load failed.
    Failed {
        /// Tab that failed.
        tab: TabId,
        /// URL that failed.
        url: Url,
        /// Human-readable failure description.
        message: String,
    },
    /// A navigation resolved to a downloadable response; the UI
    /// asks permission before the worker saves it.
    DownloadRequested {
        /// Tab that triggered the download.
        tab: TabId,
        /// Final URL after redirects.
        url: Url,
        /// Suggested file name (bounded; the net engine sanitizes
        /// it again before touching disk).
        filename: String,
    },
    /// Download progress line for the status bar.
    DownloadProgress {
        /// Tab performing the download.
        tab: TabId,
        /// Human-readable progress text.
        message: String,
    },
    /// Download finished (completed, failed, or cancelled).
    DownloadFinished {
        /// Tab that performed the download.
        tab: TabId,
        /// Human-readable outcome text for the status bar.
        message: String,
    },
}

/// Kind of a DOM node, as exposed through [`DomTree`].
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum NodeKind {
    /// Document root.
    Document,
    /// Element node.
    Element,
    /// Text node.
    Text,
    /// Comment node.
    Comment,
}

/// Object-safe read-only DOM view shared by layout, CSS and UI.
///
/// Implementations must return `None`/empty collections for unknown
/// node identifiers instead of panicking.
pub trait DomTree: Send + Sync {
    /// Root (document) node identifier.
    fn root_id(&self) -> NodeId;

    /// Kind of a node, if it exists.
    fn node_kind(&self, node: NodeId) -> Option<NodeKind>;

    /// Parent of a node; `None` for the root and unknown nodes.
    fn parent_id(&self, node: NodeId) -> Option<NodeId>;

    /// Direct children, in document order.
    fn child_ids(&self, node: NodeId) -> Vec<NodeId>;

    /// Concatenated text content of the subtree rooted at `node`.
    fn text_content(&self, node: NodeId) -> Option<String>;

    /// URL of the document, if it was loaded from one.
    fn document_url(&self) -> Option<Url>;

    /// Lower-cased tag name for element nodes; `None` for other kinds
    /// or when the implementation does not expose tags (Fase 8).
    fn element_tag_name(&self, _node: NodeId) -> Option<String> {
        None
    }

    /// Attribute value by (case-insensitive) name, when exposed
    /// (Fase 8).
    fn element_attribute(&self, _node: NodeId, _name: &str) -> Option<String> {
        None
    }

    /// Interactive form state, when the implementation tracks it
    /// (Fase 8).
    fn form_state(&self) -> Option<&FormState> {
        None
    }
}

/// Normalized web origin used as an isolation key.
#[derive(Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct Origin {
    /// Lower-case scheme.
    pub scheme: String,
    /// Normalized (punycode) lower-case host.
    pub host: String,
    /// Effective port.
    pub port: u16,
}

impl Origin {
    /// Builds an origin from a URL. Returns `None` for opaque origins.
    #[must_use]
    pub fn from_url(url: &Url) -> Option<Self> {
        // Trailing-dot hosts are the same origin as without the dot.
        let host = url.host_str()?.trim_end_matches('.').to_ascii_lowercase();
        if host.is_empty() {
            return None;
        }
        let port = url.port_or_known_default()?;
        Some(Self {
            scheme: url.scheme().to_ascii_lowercase(),
            host,
            port,
        })
    }

    /// Stable, filesystem-safe key for storage directories.
    #[must_use]
    pub fn key(&self) -> String {
        format!("{}://{}:{}", self.scheme, self.host, self.port)
    }
}

impl std::fmt::Display for Origin {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}://{}:{}", self.scheme, self.host, self.port)
    }
}

/// Tab privacy mode.
#[derive(Clone, Copy, Debug, Default, Eq, Hash, PartialEq)]
pub enum TabMode {
    /// Persistent cookies/cache/storage.
    #[default]
    Normal,
    /// RAM-only state, discarded when the tab closes.
    Private,
}

/// CSP directive subset enforced by the browser.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub enum CspDirective {
    /// `default-src`.
    DefaultSrc,
    /// `script-src`.
    ScriptSrc,
    /// `style-src`.
    StyleSrc,
    /// `img-src`.
    ImgSrc,
    /// `connect-src`.
    ConnectSrc,
    /// `base-uri`.
    BaseUri,
    /// `frame-ancestors`.
    FrameAncestors,
}

/// Minimal parsed Content-Security-Policy.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct CspPolicy {
    /// Source lists per directive, in deterministic order.
    pub directives: std::collections::BTreeMap<CspDirective, Vec<String>>,
}

impl CspPolicy {
    /// Source list for a directive, falling back to `default-src` where
    /// the CSP specification allows it.
    #[must_use]
    pub fn source_list(&self, directive: CspDirective) -> Option<&[String]> {
        if matches!(
            directive,
            CspDirective::BaseUri | CspDirective::FrameAncestors
        ) {
            return self.directives.get(&directive).map(Vec::as_slice);
        }
        self.directives
            .get(&directive)
            .or_else(|| self.directives.get(&CspDirective::DefaultSrc))
            .map(Vec::as_slice)
    }
}

/// Permission classes that need an explicit user decision.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum PermissionKind {
    /// Read the system clipboard from page script.
    ClipboardRead,
    /// Hand a non-http(s) URL to an external application.
    ExternalScheme,
    /// Confirm a download.
    Download,
}

/// String whose `Debug` output is always redacted.
#[derive(Clone, Default, Eq, PartialEq)]
pub struct SecretString(String);

impl SecretString {
    /// Wraps a secret.
    #[must_use]
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    /// Exposes the secret to the code that needs it.
    #[must_use]
    pub fn expose(&self) -> &str {
        &self.0
    }

    /// Returns true when no secret is stored.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl std::fmt::Debug for SecretString {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("[redacted]")
    }
}

/// Per-origin user preferences.
#[derive(Clone, Debug, PartialEq)]
pub struct SitePrefs {
    /// Allow page scripts on this origin.
    pub js_enabled: bool,
    /// Tracker blocker on this origin.
    pub blocker_enabled: bool,
    /// Per-site zoom override (percent).
    pub zoom_override: Option<f32>,
    /// Per-site theme override (dark flag).
    pub theme_override: Option<bool>,
    /// Apply registered UserCSS.
    pub usercss_enabled: bool,
    /// Run registered userscripts.
    pub userscript_enabled: bool,
}

impl Default for SitePrefs {
    fn default() -> Self {
        Self {
            js_enabled: true,
            blocker_enabled: true,
            zoom_override: None,
            theme_override: None,
            usercss_enabled: true,
            userscript_enabled: true,
        }
    }
}

/// Lightweight tab lifecycle metadata.
#[derive(Clone, Debug, Default, PartialEq)]
pub enum TabLifecycleState {
    /// Visible and active.
    #[default]
    Active,
    /// Alive but not visible.
    Background,
    /// Resources released; only restore metadata kept.
    Hibernated {
        /// Last URL.
        url: Url,
        /// Last title.
        title: String,
        /// Last scroll offset.
        scroll_y: f32,
        /// Container profile.
        container_id: ContainerId,
    },
}

/// One configured external viewer command. Never interpreted by a shell.
#[derive(Clone, Debug, PartialEq)]
pub struct HandoffCommand {
    /// Executable path or name.
    pub executable: std::path::PathBuf,
    /// Fixed argument prefix.
    pub args: Vec<String>,
}

/// External-scheme handoff policy.
#[derive(Clone, Debug, PartialEq)]
pub struct HandoffPolicy {
    /// Schemes that may be handed off.
    pub allowed_schemes: Vec<String>,
    /// User-configured viewer commands.
    pub commands: Vec<HandoffCommand>,
}

impl Default for HandoffPolicy {
    fn default() -> Self {
        Self {
            allowed_schemes: vec!["http".to_owned(), "https".to_owned()],
            commands: Vec::new(),
        }
    }
}

/// Proxy protocol.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum ProxyScheme {
    /// HTTP CONNECT proxy.
    Http,
    /// SOCKS5 proxy.
    Socks5,
}

/// Optional proxy rule for a container/domain.
#[derive(Clone, Debug, PartialEq)]
pub struct ProxyConfig {
    /// Proxy protocol.
    pub scheme: ProxyScheme,
    /// Proxy host.
    pub host: String,
    /// Proxy port.
    pub port: u16,
    /// Optional user name.
    pub username: Option<String>,
    /// Optional password, redacted from `Debug`.
    pub password: Option<SecretString>,
    /// Domains this rule applies to; empty means the whole container.
    pub domains: Vec<String>,
}

/// DNS-over-HTTPS configuration.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct DohConfig {
    /// HTTPS resolver endpoint; `None` disables DoH.
    pub endpoint: Option<Url>,
    /// Per-query timeout in milliseconds.
    pub timeout_ms: u64,
    /// Maximum response body bytes.
    pub max_response_bytes: usize,
}

/// Minimal mutable state for one form control.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct FormControlState {
    /// Current text/value.
    pub input_value: String,
    /// Checkbox/radio state.
    pub checked: bool,
    /// Selected option index for a `select`.
    pub selected_index: Option<usize>,
}

/// Per-document form state shared by the JS bridge, layout, and UI.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct FormState {
    /// Control state keyed by DOM node.
    pub controls: std::collections::BTreeMap<NodeId, FormControlState>,
    /// Currently focused control, if any.
    pub focused_node: Option<NodeId>,
}

impl FormState {
    /// Returns the state for `node`, or the default when absent.
    #[must_use]
    pub fn control(&self, node: NodeId) -> FormControlState {
        self.controls.get(&node).cloned().unwrap_or_default()
    }

    /// Inserts or replaces one control's state.
    pub fn set_control(&mut self, node: NodeId, state: FormControlState) {
        self.controls.insert(node, state);
    }

    /// Sets the focused node, clearing it when `None`.
    pub fn set_focused(&mut self, node: Option<NodeId>) {
        self.focused_node = node;
    }
}

/// Monotonic atomic [`TabId`] generator. Ids start at 1; 0 is never
/// issued (the counter wraps past `u64::MAX` back to 1).
#[derive(Debug)]
pub struct TabIdGenerator {
    next: std::sync::atomic::AtomicU64,
}

impl TabIdGenerator {
    /// Creates a generator whose next id is 1.
    #[must_use]
    pub fn new() -> Self {
        Self {
            next: std::sync::atomic::AtomicU64::new(1),
        }
    }

    /// Advances the counter past an externally allocated id, so ids
    /// issued here never collide with ids allocated elsewhere (the
    /// UI state allocates tab ids for the worker).
    pub fn observe(&self, tab: TabId) {
        let next_value = tab.get().saturating_add(1);
        if next_value > 1 {
            self.next
                .fetch_max(next_value, std::sync::atomic::Ordering::SeqCst);
        }
    }

    /// Allocates the next identifier.
    #[must_use]
    pub fn next_id(&self) -> TabId {
        loop {
            let value = self.next.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if value != 0 {
                return TabId::new(value);
            }
        }
    }
}

impl Default for TabIdGenerator {
    fn default() -> Self {
        Self::new()
    }
}

/// Cooperative cancellation token shared between a navigation starter
/// (UI thread) and the worker performing the fetch. Clones share one
/// flag; cancelling is idempotent and never blocks.
#[derive(Clone, Debug, Default)]
pub struct CancellationToken {
    cancelled: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

impl CancellationToken {
    /// Creates a fresh (not cancelled) token.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Requests cancellation. Safe to call multiple times.
    pub fn cancel(&self) {
        self.cancelled
            .store(true, std::sync::atomic::Ordering::SeqCst);
    }

    /// Returns true once [`CancellationToken::cancel`] was called on
    /// this token or any clone.
    #[must_use]
    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(std::sync::atomic::Ordering::SeqCst)
    }
}

/// Monotonic atomic [`ResourceId`] generator. Same allocation rules as
/// [`TabIdGenerator`].
#[derive(Debug)]
pub struct ResourceIdGenerator {
    next: std::sync::atomic::AtomicU64,
}

impl ResourceIdGenerator {
    /// Creates a generator whose next id is 1.
    #[must_use]
    pub fn new() -> Self {
        Self {
            next: std::sync::atomic::AtomicU64::new(1),
        }
    }

    /// Allocates the next identifier.
    #[must_use]
    pub fn next_id(&self) -> ResourceId {
        loop {
            let value = self.next.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if value != 0 {
                return ResourceId::new(value);
            }
        }
    }
}

impl Default for ResourceIdGenerator {
    fn default() -> Self {
        Self::new()
    }
}

/// Bounded async channel helpers, available with the `async-rt` feature.
#[cfg(feature = "async-rt")]
pub mod async_rt {
    /// Bounded sender half.
    pub type BoundedSender<T> = tokio::sync::mpsc::Sender<T>;
    /// Bounded receiver half.
    pub type BoundedReceiver<T> = tokio::sync::mpsc::Receiver<T>;

    /// Creates a bounded channel. `capacity` is clamped to at least 1
    /// (`tokio::sync::mpsc::channel(0)` would panic).
    #[must_use]
    pub fn bounded_channel<T>(capacity: usize) -> (BoundedSender<T>, BoundedReceiver<T>) {
        tokio::sync::mpsc::channel(capacity.max(1))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn id_generators_are_monotonic_and_skip_zero() {
        let tabs = TabIdGenerator::new();
        assert_eq!(tabs.next_id(), TabId::new(1));
        assert_eq!(tabs.next_id(), TabId::new(2));
        let resources = ResourceIdGenerator::default();
        assert_eq!(resources.next_id(), ResourceId::new(1));
    }

    #[test]
    fn origin_normalizes_host_and_default_port() {
        let Ok(url) = Url::parse("HTTPS://Example.COM/a") else {
            return;
        };
        let Some(origin) = Origin::from_url(&url) else {
            return;
        };
        assert_eq!(origin.scheme, "https");
        assert_eq!(origin.host, "example.com");
        assert_eq!(origin.port, 443);
        assert_eq!(origin.key(), "https://example.com:443");
    }

    #[test]
    fn download_filename_is_sanitized() {
        assert_eq!(sanitize_download_filename("../../etc/passwd"), "passwd");
        assert_eq!(sanitize_download_filename("C:\\tmp\\file.txt"), "file.txt");
        assert_eq!(sanitize_download_filename("CON.txt"), "_CON.txt");
        assert_eq!(sanitize_download_filename("NUL"), "_NUL");
        assert_eq!(sanitize_download_filename(".."), "download");
        assert_eq!(
            sanitize_download_filename("a<b>c:d\"e|f?g*h"),
            "a_b_c_d_e_f_g_h"
        );
        assert_eq!(
            sanitize_download_filename(&"x".repeat(300)).chars().count(),
            200
        );
        assert!(!sanitize_download_filename("bad\0name").contains('\0'));
        assert!(!sanitize_download_filename("invoice\u{202E}fdp.exe").contains('\u{202E}'));
    }

    #[test]
    fn csp_base_uri_and_frame_ancestors_do_not_fall_back() {
        let mut policy = CspPolicy::default();
        policy
            .directives
            .insert(CspDirective::DefaultSrc, vec!["*".to_owned()]);
        assert!(policy.source_list(CspDirective::ScriptSrc).is_some());
        assert!(policy.source_list(CspDirective::BaseUri).is_none());
        assert!(policy.source_list(CspDirective::FrameAncestors).is_none());
    }

    #[cfg(feature = "async-rt")]
    #[test]
    fn bounded_channel_clamps_zero_capacity() {
        let (tx, mut rx) = async_rt::bounded_channel(0);
        assert!(tx.blocking_send(42).is_ok());
        assert_eq!(rx.blocking_recv(), Some(42));
    }

    #[test]
    fn default_limits_match_spec() {
        let limits = ResourceLimits::default();
        assert_eq!(limits.max_response_bytes, 16 * 1024 * 1024);
        assert_eq!(limits.max_redirects, 8);
        assert_eq!(limits.request_timeout, Duration::from_secs(15));
        assert_eq!(limits.max_image_pixels, 64_000_000);
        assert_eq!(limits.max_dom_nodes, 100_000);
        assert_eq!(limits.max_dom_depth, 256);
        assert_eq!(limits.max_css_bytes, 4 * 1024 * 1024);
        assert_eq!(limits.max_css_rules, 50_000);
        assert_eq!(limits.max_css_nesting_depth, 64);
    }

    #[test]
    fn rect_intersect_and_contains() {
        let a = Rect::new(0.0, 0.0, 10.0, 10.0);
        let b = Rect::new(5.0, 5.0, 10.0, 10.0);
        let hit = a.intersect(&b);
        assert_eq!(hit, Rect::new(5.0, 5.0, 5.0, 5.0));
        assert!(a.contains(10.0, 10.0));
        assert!(!a.contains(10.5, 5.0));
    }

    #[test]
    fn decoded_image_validation() {
        let limits = ResourceLimits::default();
        let good = DecodedImage {
            width: 2,
            height: 1,
            rgba: vec![0; 8],
        };
        assert!(good.validate(&limits).is_ok());
        let bad = DecodedImage {
            width: 2,
            height: 1,
            rgba: vec![0; 4],
        };
        assert!(bad.validate(&limits).is_err());
    }
}

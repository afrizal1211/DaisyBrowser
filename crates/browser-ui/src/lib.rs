//! Browser chrome: tab state, theme/layout, actions and presenter
//! contracts.
//!
//! This crate depends on `browser-core` and `browser-paint` only. It
//! must not depend on `wgpu` or `browser-layout`: GPU specifics stay
//! behind the paint backend, and layout stays behind the
//! [`FramePresenter`] boundary.

#![forbid(unsafe_code)]

use std::collections::BTreeMap;

use browser_core::{Color, DecodedImage, NodeId, PermissionKind, ResourceId, TabId, Url};
use browser_paint::{DisplayList, FrameStatus};
use thiserror::Error;

/// Transparent-glass chrome display-list generation and hit testing.
pub mod chrome;
/// Address-bar text editing and shortcut mapping.
pub mod input;
/// Clock-driven smooth scrolling.
pub mod scroll;
/// `winit` event loop hosting (feature `window`).
#[cfg(feature = "window")]
pub mod window;

pub use chrome::{
    build_chrome_display_list, chrome_geometry, hit_test_chrome, ChromeGeometry, ChromeHit,
    STATUS_BAR_HEIGHT,
};
pub use input::{cycle_tab, shortcut_action, AddressBarEditor, AddressBarKeyOutcome};
pub use scroll::SmoothScroller;
#[cfg(feature = "window")]
pub use window::{run_window_loop, BasicDelegate, WindowConfig, WindowDelegate};

/// Errors reported by the UI layer.
#[derive(Debug, Error)]
pub enum UiError {
    #[error("tab not found: {0}")]
    TabNotFound(TabId),
    #[error("no active tab")]
    NoActiveTab,
    #[error("navigation dispatch failed: {0}")]
    Dispatch(String),
    #[error("frame present failed: {0}")]
    Present(String),
    #[error("paint failed: {0}")]
    Paint(String),
    #[error("backend unavailable: {0}")]
    BackendUnavailable(String),
}

/// Which paint backend the chrome asks the app to use.
#[derive(Clone, Copy, Debug, Default, Eq, Hash, PartialEq)]
pub enum BackendKind {
    /// CPU rasterizer (`tiny-skia`). Default for local builds.
    #[default]
    Cpu,
    /// GPU renderer (`wgpu`).
    Gpu,
}

/// GPU adapter power preference (maps to `wgpu::PowerPreference`).
#[derive(Clone, Copy, Debug, Default, Eq, Hash, PartialEq)]
pub enum GpuPreference {
    /// Integrated/low-power adapter first.
    #[default]
    LowPower,
    /// Discrete/high-performance adapter first.
    HighPerformance,
}

/// Transparent-glass chrome theme.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ChromeTheme {
    /// Dark chrome variant.
    pub dark: bool,
    /// Accent color for active elements.
    pub accent: Color,
    /// Glass opacity, expected range 0.0..=1.0.
    pub glass_opacity: f32,
    /// Disable transparency effects (accessibility).
    pub reduce_transparency: bool,
}

impl Default for ChromeTheme {
    fn default() -> Self {
        Self {
            dark: true,
            accent: Color::from_rgba(96, 165, 250, 255),
            glass_opacity: 0.85,
            reduce_transparency: false,
        }
    }
}

impl ChromeTheme {
    /// Light glass variant.
    #[must_use]
    pub fn light() -> Self {
        Self {
            dark: false,
            accent: Color::from_rgba(37, 99, 235, 255),
            glass_opacity: 0.82,
            reduce_transparency: false,
        }
    }

    /// Dark glass variant.
    #[must_use]
    pub fn dark() -> Self {
        Self::default()
    }

    /// Effective glass opacity honoring the accessibility flag.
    #[must_use]
    pub const fn effective_opacity(&self) -> f32 {
        if self.reduce_transparency {
            1.0
        } else {
            self.glass_opacity
        }
    }
}

/// Chrome geometry in CSS pixels.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ChromeLayout {
    /// Tab bar height.
    pub tab_bar_height: f32,
    /// Toolbar/address bar height.
    pub toolbar_height: f32,
    /// Corner radius for chrome surfaces.
    pub corner_radius: f32,
    /// Inner padding.
    pub padding: f32,
}

impl Default for ChromeLayout {
    fn default() -> Self {
        Self {
            tab_bar_height: 40.0,
            toolbar_height: 52.0,
            corner_radius: 12.0,
            padding: 8.0,
        }
    }
}

impl ChromeLayout {
    /// Total vertical chrome height (tab bar + toolbar).
    #[must_use]
    pub const fn total_height(&self) -> f32 {
        self.tab_bar_height + self.toolbar_height
    }
}

/// Keyboard shortcuts recognized by the chrome.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum UiShortcut {
    /// Ctrl+T
    NewTab,
    /// Ctrl+W
    CloseTab,
    /// Ctrl+R or F5
    Reload,
    /// Alt+Left
    GoBack,
    /// Alt+Right
    GoForward,
    /// Ctrl+L
    FocusAddressBar,
    /// Ctrl+Tab
    NextTab,
    /// Ctrl+Shift+Tab
    PreviousTab,
    /// Ctrl+Shift+P
    TogglePrivate,
}

impl UiShortcut {
    /// Maps a key event to a shortcut. `ctrl` is Ctrl on Windows/Linux
    /// and Cmd on macOS (callers fold Meta into `ctrl`).
    #[must_use]
    pub fn from_key(ctrl: bool, alt: bool, shift: bool, key: &str) -> Option<Self> {
        let lowered = key.to_ascii_lowercase();
        match (ctrl, alt, shift, lowered.as_str()) {
            (true, false, false, "t") => Some(Self::NewTab),
            (true, false, false, "w") => Some(Self::CloseTab),
            (true, false, false, "r") => Some(Self::Reload),
            (false, false, false, "f5") => Some(Self::Reload),
            (false, true, false, "arrowleft") | (false, true, false, "left") => Some(Self::GoBack),
            (false, true, false, "arrowright") | (false, true, false, "right") => {
                Some(Self::GoForward)
            }
            (true, false, false, "l") => Some(Self::FocusAddressBar),
            (true, false, false, "tab") => Some(Self::NextTab),
            (true, false, true, "tab") => Some(Self::PreviousTab),
            (true, false, true, "p") => Some(Self::TogglePrivate),
            _ => None,
        }
    }
}

/// Keyboard focus owner inside the chrome.
#[derive(Clone, Copy, Debug, Default, Eq, Hash, PartialEq)]
pub enum ChromeFocus {
    /// No chrome focus (page owns input).
    #[default]
    None,
    /// Address/omnibox field.
    AddressBar,
    /// Tab strip.
    TabBar,
    /// Web page surface.
    Page,
}

/// Summary of one tab for chrome rendering.
#[derive(Clone, Debug)]
pub struct TabSummary {
    /// Tab identifier.
    pub id: TabId,
    /// Page title (may be empty while loading).
    pub title: String,
    /// Current URL, when committed.
    pub url: Option<Url>,
    /// Load in progress.
    pub loading: bool,
    /// Favicon resource, when decoded.
    pub favicon: Option<ResourceId>,
    /// Last load failed for this tab (error panel state follows
    /// the active tab; background failures never paint globally).
    pub crashed: bool,
    /// Last load error message for this tab, when crashed.
    pub load_error: Option<String>,
}

/// Security and privacy indicators for the active tab.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct SecurityState {
    /// Private/incognito tab.
    pub private: bool,
    /// Tracker blocker enabled.
    pub blocker_enabled: bool,
    /// TLS is valid for the committed page.
    pub tls_secure: bool,
    /// Pending permission prompt.
    pub permission: Option<PermissionKind>,
    /// The tab crashed and needs a reload.
    pub tab_crashed: bool,
    /// A load is in progress for the active tab. The app syncs this
    /// from navigation start/finish events; chrome shows a progress
    /// accent bar and a status-bar "Loading…" while it is set.
    pub loading: bool,
    /// Error message of the last failed load of the active tab, when
    /// any. The app sets this on navigation failure and clears it on
    /// the next start; chrome shows it in a centered error panel.
    pub load_error: Option<String>,
}

/// Find-in-page state.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct FindState {
    /// Find bar is visible.
    pub visible: bool,
    /// Current query.
    pub query: String,
    /// Number of matches reported by the app.
    pub matches: usize,
    /// Zero-based active match.
    pub active: usize,
}

impl FindState {
    /// Opens the find bar and selects the current query.
    pub fn open(&mut self) {
        self.visible = true;
    }

    /// Closes the find bar and clears match state.
    pub fn close(&mut self) {
        self.visible = false;
        self.query.clear();
        self.matches = 0;
        self.active = 0;
    }

    /// Advances to the next match, wrapping.
    pub fn next(&mut self) {
        if self.matches > 0 {
            self.active = (self.active + 1) % self.matches;
        }
    }

    /// Moves to the previous match, wrapping.
    pub fn previous(&mut self) {
        if self.matches > 0 {
            self.active = (self.active + self.matches - 1) % self.matches;
        }
    }
}

/// Selected Mini DevTools panel.
#[derive(Clone, Copy, Debug, Default, Eq, Hash, PartialEq)]
pub enum DevToolsTab {
    /// DOM tree and computed style.
    #[default]
    Elements,
    /// JavaScript console output.
    Console,
    /// Sanitized network log.
    Network,
}

/// Daily-driver UI state shared by chrome rendering and the app delegate.
#[derive(Clone, Debug, PartialEq)]
pub struct DailyState {
    /// Page zoom percentage.
    pub zoom_percent: u16,
    /// Find bar state.
    pub find: FindState,
    /// History drawer is open.
    pub history_open: bool,
    /// Bookmark bar/overlay is open.
    pub bookmarks_open: bool,
    /// History rows (`(title-or-url, url)`), newest first.
    pub history_rows: Vec<(String, String)>,
    /// Bookmark rows (`(title-or-url, url)`), in stored order.
    pub bookmark_rows: Vec<(String, String)>,
    /// Reader mode is active.
    pub reader_mode: bool,
    /// Short download status line.
    pub download_status: Option<String>,
    /// Omnibox autocomplete suggestions.
    pub omnibox_suggestions: Vec<String>,
    /// Search URL template with `{query}`.
    pub search_engine_template: String,
    /// Short TLS/certificate info for the popover.
    pub tls_info: Option<String>,
    /// Mini DevTools drawer visible.
    pub devtools_open: bool,
    /// Active DevTools panel.
    pub devtools_tab: DevToolsTab,
    /// Bounded DOM tree lines.
    pub devtools_dom: Vec<String>,
    /// Bounded console lines.
    pub devtools_console: Vec<String>,
    /// Bounded, header-sanitized network lines.
    pub devtools_network: Vec<String>,
    /// Selected DOM node.
    pub devtools_node: Option<NodeId>,
    /// Computed style summary for the selected node.
    pub devtools_style: Option<String>,
}

impl Default for DailyState {
    fn default() -> Self {
        Self {
            zoom_percent: 100,
            find: FindState::default(),
            history_open: false,
            bookmarks_open: false,
            history_rows: Vec::new(),
            bookmark_rows: Vec::new(),
            reader_mode: false,
            download_status: None,
            omnibox_suggestions: Vec::new(),
            search_engine_template: "https://duckduckgo.com/?q={query}".to_owned(),
            tls_info: None,
            devtools_open: false,
            devtools_tab: DevToolsTab::Elements,
            devtools_dom: Vec::new(),
            devtools_console: Vec::new(),
            devtools_network: Vec::new(),
            devtools_node: None,
            devtools_style: None,
        }
    }
}

/// Scroll position of one page surface.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct ScrollState {
    /// Vertical offset in CSS pixels.
    pub offset_y: f32,
    /// Visible height in CSS pixels.
    pub viewport_height: f32,
    /// Full content height in CSS pixels.
    pub content_height: f32,
}

impl ScrollState {
    /// Creates a scroll state.
    #[must_use]
    pub const fn new(offset_y: f32, viewport_height: f32, content_height: f32) -> Self {
        Self {
            offset_y,
            viewport_height,
            content_height,
        }
    }

    /// Largest legal offset (never negative).
    #[must_use]
    pub fn max_offset(&self) -> f32 {
        (self.content_height - self.viewport_height).max(0.0)
    }

    /// Clamps the offset into the legal range.
    pub fn clamp(&mut self) {
        self.offset_y = self.offset_y.clamp(0.0, self.max_offset());
    }

    /// Returns true when more content sits below the viewport.
    #[must_use]
    pub fn can_scroll_down(&self) -> bool {
        self.offset_y < self.max_offset()
    }
}

/// Page surface handed to the presenter for one frame.
#[derive(Clone, Debug)]
pub struct PageSurfaceData {
    /// Tab the surface belongs to.
    pub tab: TabId,
    /// Display list to present.
    pub display_list: DisplayList,
    /// Scroll state of the surface.
    pub scroll: ScrollState,
    /// Decoded image payloads referenced by the display list
    /// (resource id -> pixels) for presenter registration.
    pub images: BTreeMap<ResourceId, DecodedImage>,
}

/// Actions the chrome can emit toward navigation/app layers.
#[derive(Clone, Debug, PartialEq)]
pub enum UiAction {
    /// Navigate the active tab.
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
    /// History back.
    GoBack,
    /// History forward.
    GoForward,
    /// Reload active tab.
    Reload,
    /// Stop loading active tab.
    Stop,
    /// Open a new tab. The UI state allocates `tab` first so the
    /// worker registers the exact same id (single allocator).
    NewTab {
        /// New tab identifier, allocated by the caller.
        tab: TabId,
        /// Optional initial URL.
        url: Option<Url>,
    },
    /// Close a tab.
    CloseTab {
        /// Tab to close.
        tab: TabId,
    },
    /// Activate a tab.
    ActivateTab {
        /// Tab to activate.
        tab: TabId,
    },
    /// Switch backend kind.
    SetBackend {
        /// Backend to use from the next frame.
        backend: BackendKind,
    },
    /// Toggle dark/light chrome theme.
    ToggleTheme,
    /// A click on the page surface at viewport coordinates.
    ContentClick {
        /// Viewport x in pixels.
        x: f32,
        /// Viewport y in pixels.
        y: f32,
    },
    /// Toggle the tracker blocker for the active tab.
    ToggleBlocker,
    /// Toggle private mode for a new tab.
    TogglePrivate,
    /// Answer a permission prompt.
    PermissionDecision {
        /// Permission being answered.
        kind: PermissionKind,
        /// User decision.
        allow: bool,
    },
    /// Reload a crashed tab.
    ReloadCrashedTab,
    /// Increase page zoom.
    ZoomIn,
    /// Decrease page zoom.
    ZoomOut,
    /// Reset page zoom to 100%.
    ZoomReset,
    /// Toggle the history drawer.
    ToggleHistory,
    /// Toggle the bookmark bar/overlay.
    ToggleBookmarks,
    /// Bookmark the active page (toggle: adds or removes).
    BookmarkActivePage,
    /// Download a URL (`<a download>` click or script-driven).
    Download {
        /// URL to download.
        url: Url,
        /// Optional suggested file name from the `download` attribute.
        filename: Option<String>,
    },
    /// User approved a download prompt; run it now.
    DownloadConfirmed {
        /// Tab that requested the download.
        tab: TabId,
        /// URL to download.
        url: Url,
        /// Suggested file name.
        filename: String,
    },
    /// Toggle reader mode.
    ToggleReader,
    /// Advance to the next find match.
    FindNext,
    /// Move to the previous find match.
    FindPrevious,
    /// Close the find bar.
    FindClose,
    /// Export the active page as a PNG screenshot.
    ExportScreenshot,
    /// Toggle the Mini DevTools drawer.
    ToggleDevTools,
    /// Select a DOM node in DevTools.
    DevToolsSelectNode {
        /// Selected node.
        node: NodeId,
    },
    /// Switch the DevTools panel.
    DevToolsTab {
        /// Panel to show.
        tab: DevToolsTab,
    },
}

/// Whole chrome state (no rendering performed here).
#[derive(Clone, Debug)]
pub struct UiState {
    tabs: BTreeMap<TabId, TabSummary>,
    /// Visual tab order: every open tab exactly once. Identity
    /// stays `TabId`; position lives only here.
    tab_order: Vec<TabId>,
    /// Preferred tab-strip scroll offset (logical px, >= 0);
    /// geometry clamps it and reveals the active tab.
    tab_scroll: f32,
    /// Drag insertion index while reordering (paint indicator).
    drag_insert: Option<usize>,
    active_tab: Option<TabId>,
    address_bar_text: String,
    focus: ChromeFocus,
    theme: ChromeTheme,
    layout: ChromeLayout,
    backend: BackendKind,
    gpu_preference: GpuPreference,
    security: SecurityState,
    daily: DailyState,
    next_tab_id: u64,
    hover: Option<ChromeHit>,
}

impl Default for UiState {
    fn default() -> Self {
        Self::new()
    }
}

impl UiState {
    /// Creates an empty chrome state (CPU backend, low-power GPU pref).
    #[must_use]
    pub fn new() -> Self {
        Self {
            tabs: BTreeMap::new(),
            tab_order: Vec::new(),
            tab_scroll: 0.0,
            drag_insert: None,
            active_tab: None,
            address_bar_text: String::new(),
            focus: ChromeFocus::None,
            theme: ChromeTheme::default(),
            layout: ChromeLayout::default(),
            backend: BackendKind::Cpu,
            gpu_preference: GpuPreference::LowPower,
            security: SecurityState::default(),
            daily: DailyState::default(),
            next_tab_id: 1,
            hover: None,
        }
    }

    /// Current security/privacy indicators.
    #[must_use]
    pub const fn security(&self) -> &SecurityState {
        &self.security
    }

    /// Mutable security/privacy indicators.
    pub fn security_mut(&mut self) -> &mut SecurityState {
        &mut self.security
    }

    /// Daily-driver UI state.
    #[must_use]
    pub const fn daily(&self) -> &DailyState {
        &self.daily
    }

    /// Mutable daily-driver UI state.
    pub fn daily_mut(&mut self) -> &mut DailyState {
        &mut self.daily
    }

    /// Allocates a fresh tab id (monotonic, skips user-assigned ids).
    #[must_use]
    pub fn allocate_tab_id(&mut self) -> TabId {
        loop {
            let candidate = TabId::new(self.next_tab_id);
            self.next_tab_id = self.next_tab_id.saturating_add(1).max(1);
            if !self.tabs.contains_key(&candidate) {
                return candidate;
            }
        }
    }

    /// Inserts a tab summary; becomes active when no tab is active.
    pub fn add_tab(&mut self, summary: TabSummary) {
        let id = summary.id;
        self.tabs.insert(id, summary);
        if !self.tab_order.contains(&id) {
            self.tab_order.push(id);
        }
        if self.active_tab.is_none() {
            self.active_tab = Some(id);
        }
    }

    /// Opens a new tab (allocating an id) and makes it active.
    pub fn open_tab(&mut self, url: Option<Url>) -> TabId {
        let id = self.allocate_tab_id();
        self.add_tab(TabSummary {
            id,
            title: String::new(),
            url,
            loading: false,
            favicon: None,
            crashed: false,
            load_error: None,
        });
        self.active_tab = Some(id);
        id
    }

    /// Removes a tab. Returns the newly active tab when the closed tab
    /// was active (next tab in visual order, else previous).
    ///
    /// # Errors
    /// Returns [`UiError::TabNotFound`] for unknown tabs.
    pub fn close_tab(&mut self, id: TabId) -> Result<Option<TabId>, UiError> {
        if self.tabs.remove(&id).is_none() {
            return Err(UiError::TabNotFound(id));
        }
        let position = self.tab_order.iter().position(|entry| *entry == id);
        if let Some(position) = position {
            self.tab_order.remove(position);
        }
        if self.active_tab == Some(id) {
            let replacement = match position {
                // Successor now sits at the same index.
                Some(index) => self
                    .tab_order
                    .get(index)
                    .copied()
                    .or_else(|| self.tab_order.last().copied()),
                None => self.tab_order.last().copied(),
            };
            self.active_tab = replacement;
        }
        Ok(self.active_tab)
    }

    /// Makes a tab active.
    ///
    /// # Errors
    /// Returns [`UiError::TabNotFound`] for unknown tabs.
    pub fn activate_tab(&mut self, id: TabId) -> Result<(), UiError> {
        if self.tabs.contains_key(&id) {
            self.active_tab = Some(id);
            Ok(())
        } else {
            Err(UiError::TabNotFound(id))
        }
    }

    /// Records a tab's committed URL; the active tab's address-bar
    /// text follows unless the user is editing it.
    pub fn set_tab_url(&mut self, id: TabId, url: Url) {
        if let Some(tab) = self.tabs.get_mut(&id) {
            tab.url = Some(url.clone());
        }
        if self.active_tab == Some(id) && self.focus != ChromeFocus::AddressBar {
            self.address_bar_text = url.to_string();
        }
    }

    /// Syncs the address-bar text to the active tab's committed URL
    /// (empty when the tab has none).
    pub fn sync_address_bar_to_active(&mut self) {
        self.address_bar_text = self
            .active_tab()
            .and_then(|tab| tab.url.as_ref())
            .map(ToString::to_string)
            .unwrap_or_default();
    }

    /// Updates one tab's title.
    pub fn set_tab_title(&mut self, id: TabId, title: String) {
        if let Some(tab) = self.tabs.get_mut(&id) {
            tab.title = title;
        }
    }

    /// Active tab summary.
    #[must_use]
    pub fn active_tab(&self) -> Option<&TabSummary> {
        self.active_tab.and_then(|id| self.tabs.get(&id))
    }

    /// Active tab id.
    #[must_use]
    pub const fn active_tab_id(&self) -> Option<TabId> {
        self.active_tab
    }

    /// All tab summaries in visual order.
    pub fn tabs(&self) -> impl Iterator<Item = &TabSummary> {
        self.tab_order.iter().filter_map(|id| self.tabs.get(id))
    }

    /// One tab summary by id.
    #[must_use]
    pub fn tab(&self, id: TabId) -> Option<&TabSummary> {
        self.tabs.get(&id)
    }

    /// Visual index of a tab, when open.
    #[must_use]
    pub fn tab_index(&self, id: TabId) -> Option<usize> {
        self.tab_order.iter().position(|entry| *entry == id)
    }

    /// Tab id at a visual index, when in range.
    #[must_use]
    pub fn tab_at(&self, index: usize) -> Option<TabId> {
        self.tab_order.get(index).copied()
    }

    /// Moves a tab to a new visual index (clamped to the end).
    /// Identity and all per-tab state are preserved.
    ///
    /// # Errors
    /// Returns [`UiError::TabNotFound`] for unknown tabs.
    pub fn move_tab(&mut self, id: TabId, index: usize) -> Result<(), UiError> {
        let Some(from) = self.tab_order.iter().position(|entry| *entry == id) else {
            return Err(UiError::TabNotFound(id));
        };
        if from == index {
            return Ok(());
        }
        self.tab_order.remove(from);
        let target = index.min(self.tab_order.len());
        self.tab_order.insert(target, id);
        Ok(())
    }

    /// Preferred tab-strip scroll offset in logical pixels.
    #[must_use]
    pub fn tab_scroll(&self) -> f32 {
        self.tab_scroll
    }

    /// Sets the preferred tab-strip scroll offset (geometry clamps
    /// it to the scrollable range and reveals the active tab).
    pub fn set_tab_scroll(&mut self, offset: f32) {
        self.tab_scroll = if offset.is_finite() && offset > 0.0 {
            offset
        } else {
            0.0
        };
    }

    /// Current drag insertion index for the reorder indicator.
    #[must_use]
    pub const fn drag_insert(&self) -> Option<usize> {
        self.drag_insert
    }

    /// Sets or clears the drag insertion index.
    pub fn set_drag_insert(&mut self, index: Option<usize>) {
        self.drag_insert = index;
    }

    /// Records a tab's crash/error state (per-tab; the displayed
    /// tab's security indicators mirror it on activation).
    pub fn set_tab_crash(&mut self, id: TabId, crashed: bool, error: Option<String>) {
        if let Some(tab) = self.tabs.get_mut(&id) {
            tab.crashed = crashed;
            tab.load_error = if crashed { error } else { None };
        }
    }

    /// Records a tab's loading flag (per-tab, mirrors the active
    /// tab's security loading state onto activation).
    pub fn set_tab_loading(&mut self, id: TabId, loading: bool) {
        if let Some(tab) = self.tabs.get_mut(&id) {
            tab.loading = loading;
        }
    }

    /// Number of open tabs.
    #[must_use]
    pub fn tab_count(&self) -> usize {
        self.tabs.len()
    }

    /// Returns true when no tabs are open.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.tabs.is_empty()
    }

    /// Address bar text.
    #[must_use]
    pub fn address_bar_text(&self) -> &str {
        &self.address_bar_text
    }

    /// Sets address bar text (user typing or committed URL sync).
    pub fn set_address_bar_text(&mut self, text: impl Into<String>) {
        self.address_bar_text = text.into();
    }

    /// Current focus owner.
    #[must_use]
    pub const fn focus(&self) -> ChromeFocus {
        self.focus
    }

    /// Currently hovered chrome hit, when the pointer is over chrome.
    #[must_use]
    pub const fn hover(&self) -> Option<ChromeHit> {
        self.hover
    }

    /// Records the hovered chrome hit (paint feedback only; never
    /// affects actions).
    pub fn set_hover(&mut self, hover: Option<ChromeHit>) {
        self.hover = hover;
    }

    /// Moves focus.
    pub fn set_focus(&mut self, focus: ChromeFocus) {
        self.focus = focus;
    }

    /// Chrome theme.
    #[must_use]
    pub const fn theme(&self) -> ChromeTheme {
        self.theme
    }

    /// Replaces the theme.
    pub fn set_theme(&mut self, theme: ChromeTheme) {
        self.theme = theme;
    }

    /// Toggles dark/light while preserving other theme fields.
    pub fn toggle_theme(&mut self) {
        self.theme.dark = !self.theme.dark;
    }

    /// Chrome geometry.
    #[must_use]
    pub const fn layout(&self) -> ChromeLayout {
        self.layout
    }

    /// Selected backend kind.
    #[must_use]
    pub const fn backend(&self) -> BackendKind {
        self.backend
    }

    /// Selects the backend for subsequent frames.
    pub fn set_backend(&mut self, backend: BackendKind) {
        self.backend = backend;
    }

    /// Selected GPU power preference.
    #[must_use]
    pub const fn gpu_preference(&self) -> GpuPreference {
        self.gpu_preference
    }

    /// Selects the GPU power preference.
    pub fn set_gpu_preference(&mut self, preference: GpuPreference) {
        self.gpu_preference = preference;
    }
}

/// Object-safe bridge from UI actions to navigation/network layers.
pub trait NavTransport: Send + Sync {
    /// Dispatches one action.
    ///
    /// # Errors
    /// Returns [`UiError`] when the action cannot be performed.
    fn dispatch(&self, action: &UiAction) -> Result<(), UiError>;
}

/// Object-safe frame presenter (CPU blit or GPU surface).
pub trait FramePresenter: Send + Sync {
    /// Presents one page surface.
    fn present(&self, surface: &PageSurfaceData) -> Result<FrameStatus, UiError>;

    /// Handles a surface resize; returns `Skipped` for zero sizes.
    fn resize(&self, width: u32, height: u32) -> Result<FrameStatus, UiError>;
}

/// Object-safe clock (milliseconds since epoch).
pub trait UiClock: Send + Sync {
    /// Current time, Unix epoch milliseconds.
    fn now_unix_ms(&self) -> i64;
}

/// Wall-clock [`UiClock`] backed by `std::time::SystemTime`.
#[derive(Clone, Copy, Debug, Default)]
pub struct SystemClock;

impl UiClock for SystemClock {
    fn now_unix_ms(&self) -> i64 {
        match std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH) {
            Ok(elapsed) => i64::try_from(elapsed.as_millis()).unwrap_or(i64::MAX),
            Err(_) => 0,
        }
    }
}

/// Test doubles.
///
/// Available under `cfg(test)` or the `test-support` feature.
#[cfg(any(test, feature = "test-support"))]
pub mod mock {
    use std::sync::Mutex;

    use super::*;

    /// Records every dispatched action.
    #[derive(Debug, Default)]
    pub struct MockNavTransport {
        actions: Mutex<Vec<UiAction>>,
    }

    impl MockNavTransport {
        /// Creates an empty mock transport.
        #[must_use]
        pub fn new() -> Self {
            Self::default()
        }

        /// Recorded actions in dispatch order.
        #[must_use]
        pub fn actions(&self) -> Vec<UiAction> {
            match self.actions.lock() {
                Ok(actions) => actions.clone(),
                Err(_) => Vec::new(),
            }
        }
    }

    impl NavTransport for MockNavTransport {
        fn dispatch(&self, action: &UiAction) -> Result<(), UiError> {
            let mut actions = self
                .actions
                .lock()
                .map_err(|_| UiError::Dispatch("mock lock poisoned".to_owned()))?;
            actions.push(action.clone());
            Ok(())
        }
    }

    /// Alias using the Fase 4 naming for the counting presenter.
    pub type RecordingPresenter = MockFramePresenter;

    /// Counts presented frames; resizes report `Reconfigured`.
    #[derive(Debug, Default)]
    pub struct MockFramePresenter {
        frames: Mutex<usize>,
    }

    impl MockFramePresenter {
        /// Creates a mock presenter.
        #[must_use]
        pub fn new() -> Self {
            Self::default()
        }

        /// Number of presented frames.
        #[must_use]
        pub fn presented_count(&self) -> usize {
            match self.frames.lock() {
                Ok(frames) => *frames,
                Err(_) => 0,
            }
        }
    }

    impl FramePresenter for MockFramePresenter {
        fn present(&self, _surface: &PageSurfaceData) -> Result<FrameStatus, UiError> {
            let mut frames = self
                .frames
                .lock()
                .map_err(|_| UiError::Present("mock lock poisoned".to_owned()))?;
            *frames = frames.saturating_add(1);
            Ok(FrameStatus::Presented)
        }

        fn resize(&self, width: u32, height: u32) -> Result<FrameStatus, UiError> {
            if width == 0 || height == 0 {
                return Ok(FrameStatus::Skipped);
            }
            Ok(FrameStatus::Reconfigured)
        }
    }

    /// Fixed-time [`UiClock`].
    #[derive(Clone, Copy, Debug, Default)]
    pub struct MockClock {
        now_ms: i64,
    }

    impl MockClock {
        /// Creates a clock fixed at `now_ms`.
        #[must_use]
        pub const fn new(now_ms: i64) -> Self {
            Self { now_ms }
        }
    }

    impl UiClock for MockClock {
        fn now_unix_ms(&self) -> i64 {
            self.now_ms
        }
    }

    /// Alias using the Fase 4 naming for the fixed-time clock.
    pub type FakeClock = MockClock;

    /// One 165 Hz frame interval in seconds (scroll physics tests).
    pub const FRAME_165HZ_SECS: f32 = 1.0 / 165.0;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tab_lifecycle_and_activation() {
        let mut state = UiState::new();
        assert!(state.is_empty());
        let first = state.open_tab(None);
        let second = state.open_tab(None);
        assert_ne!(first, second);
        assert_eq!(state.active_tab_id(), Some(second));
        assert_eq!(state.tab_count(), 2);
        assert!(state.activate_tab(first).is_ok());
        assert_eq!(state.close_tab(first).ok().flatten(), Some(second));
        assert_eq!(state.active_tab_id(), Some(second));
        assert!(state.close_tab(TabId::new(999)).is_err());
    }

    #[test]
    fn tab_order_is_explicit_visual_order() {
        let mut state = UiState::new();
        let a = state.open_tab(None);
        let b = state.open_tab(None);
        let c = state.open_tab(None);
        let ids = |s: &UiState| s.tabs().map(|t| t.id).collect::<Vec<_>>();
        assert_eq!(ids(&state), vec![a, b, c]);

        // Reorder: c to front, then full reverse via moves.
        assert!(state.move_tab(c, 0).is_ok());
        assert_eq!(ids(&state), vec![c, a, b]);
        assert_eq!(state.tab_index(a), Some(1));
        assert_eq!(state.tab_at(0), Some(c));
        assert!(state.move_tab(TabId::new(999), 0).is_err());
        // Clamped index lands at the end; same-index is a no-op.
        assert!(state.move_tab(c, 999).is_ok());
        assert_eq!(ids(&state), vec![a, b, c]);
        assert!(state.move_tab(c, 2).is_ok());
        assert_eq!(ids(&state), vec![a, b, c]);

        // Close replacement follows VISUAL order, not id order:
        // order [c, b, a] after two moves; closing visual-first c
        // must activate visual successor b (id rule would pick a).
        assert!(state.move_tab(c, 0).is_ok());
        assert!(state.move_tab(a, 2).is_ok());
        assert_eq!(ids(&state), vec![c, b, a]);
        assert!(state.activate_tab(c).is_ok());
        assert_eq!(state.close_tab(c).ok().flatten(), Some(b));
        // Closing the visual last tab activates its predecessor.
        assert!(state.activate_tab(a).is_ok());
        assert_eq!(state.close_tab(a).ok().flatten(), Some(b));
        assert_eq!(state.tab_count(), 1);

        // Duplicate add does not duplicate the order entry.
        let solo = state.open_tab(None);
        let before = ids(&state);
        state.add_tab(TabSummary {
            id: solo,
            title: "again".to_owned(),
            url: None,
            loading: false,
            favicon: None,
            crashed: false,
            load_error: None,
        });
        assert_eq!(ids(&state), before);

        // Per-tab loading flag round-trips.
        state.set_tab_loading(solo, true);
        assert!(state.tab(solo).is_some_and(|t| t.loading));
        state.set_tab_loading(solo, false);
        assert!(state.tab(solo).is_some_and(|t| !t.loading));
    }

    #[test]
    fn committed_url_syncs_tab_and_address_bar() {
        let mut state = UiState::new();
        let tab = state.open_tab(None);
        let url = Url::parse("https://example.com/page").expect("valid url");
        state.set_tab_url(tab, url.clone());
        assert_eq!(state.active_tab().and_then(|t| t.url.as_ref()), Some(&url));
        assert_eq!(state.address_bar_text(), "https://example.com/page");
        // While editing the address bar, commits do not clobber typing.
        state.set_focus(ChromeFocus::AddressBar);
        state.set_address_bar_text("typed text");
        let other = Url::parse("https://example.com/other").expect("valid url");
        state.set_tab_url(tab, other.clone());
        assert_eq!(state.address_bar_text(), "typed text");
        assert_eq!(
            state.active_tab().and_then(|t| t.url.as_ref()),
            Some(&other)
        );
        state.set_focus(ChromeFocus::Page);
        state.sync_address_bar_to_active();
        assert_eq!(state.address_bar_text(), "https://example.com/other");
    }

    #[test]
    fn shortcuts_map_expected_keys() {
        assert_eq!(
            UiShortcut::from_key(true, false, false, "t"),
            Some(UiShortcut::NewTab)
        );
        assert_eq!(
            UiShortcut::from_key(false, false, false, "F5"),
            Some(UiShortcut::Reload)
        );
        assert_eq!(
            UiShortcut::from_key(true, false, true, "Tab"),
            Some(UiShortcut::PreviousTab)
        );
        assert_eq!(
            UiShortcut::from_key(true, false, true, "P"),
            Some(UiShortcut::TogglePrivate)
        );
        assert_eq!(UiShortcut::from_key(false, false, false, "x"), None);
    }

    #[test]
    fn scroll_state_clamps() {
        let mut scroll = ScrollState::new(500.0, 100.0, 300.0);
        scroll.clamp();
        assert!((scroll.offset_y - 200.0).abs() < 0.001);
        assert!(!scroll.can_scroll_down());
    }

    #[test]
    fn theme_opacity_respects_reduced_transparency() {
        let theme = ChromeTheme {
            reduce_transparency: true,
            ..ChromeTheme::default()
        };
        assert!((theme.effective_opacity() - 1.0).abs() < 0.001);
        assert!((ChromeLayout::default().tab_bar_height - 40.0).abs() < 0.001);
        assert!((ChromeLayout::default().toolbar_height - 52.0).abs() < 0.001);
        assert!((ChromeLayout::default().total_height() - 92.0).abs() < 0.001);
    }
}

//! Chrome geometry, hit testing, and glass display-list construction.
//!
//! All rectangles are in CSS pixels with the origin at the viewport
//! top-left. Sizing inputs are sanitized: non-finite or non-positive
//! dimensions become zero, and bar heights are clamped to the viewport
//! so every produced rectangle stays finite.

use browser_core::{Color, NodeId, PermissionKind, Rect, Size, TabGroupId, TabId};
use browser_paint::{DisplayCommand, DisplayList};

use crate::{ChromeFocus, DevToolsTab, UiState};

/// Height of the status bar strip at the viewport bottom.
pub const STATUS_BAR_HEIGHT: f32 = 20.0;

/// Height of the bookmark bar overlay.
pub(crate) const BOOKMARK_BAR_HEIGHT: f32 = 28.0;
/// Height of one bookmark row under the bookmark bar header.
pub(crate) const BOOKMARK_ROW_HEIGHT: f32 = 24.0;
/// Maximum bookmark rows rendered in the bar.
pub(crate) const MAX_BOOKMARK_ROWS: usize = 8;
/// Offset from the history drawer top to its first row.
pub(crate) const HISTORY_ROWS_TOP: f32 = 52.0;
/// Height of one history row.
pub(crate) const HISTORY_ROW_HEIGHT: f32 = 24.0;
/// Height of the find bar overlay.
const FIND_BAR_HEIGHT: f32 = 32.0;
/// Height of one omnibox suggestion row.
const SUGGESTION_ROW_HEIGHT: f32 = 26.0;
/// Maximum suggestion rows drawn at once.
const MAX_SUGGESTION_ROWS: usize = 6;
/// Maximum height of the Mini DevTools drawer.
const DEVTOOLS_MAX_HEIGHT: f32 = 260.0;
/// Header strip (tabs + close control) inside the DevTools drawer.
const DEVTOOLS_HEADER_HEIGHT: f32 = 30.0;
/// One DevTools content row.
const DEVTOOLS_LINE_HEIGHT: f32 = 14.0;
/// Width of one DevTools panel tab.
const DEVTOOLS_TAB_WIDTH: f32 = 72.0;
/// Gap between DevTools panel tabs.
const DEVTOOLS_TAB_GAP: f32 = 4.0;

/// Concrete chrome rectangles for one viewport size.
///
/// Not `Copy`: `tab_close_rects` owns a `Vec`. Clone when a snapshot
/// must outlive the call.
#[derive(Clone, Debug, PartialEq)]
pub struct ChromeGeometry {
    /// Tab strip across the top.
    pub tab_bar: Rect,
    /// Toolbar row below the tab strip.
    pub toolbar: Rect,
    /// Address (omnibox) field inside the toolbar.
    pub address_bar: Rect,
    /// Back navigation button.
    pub back_button: Rect,
    /// Forward navigation button.
    pub forward_button: Rect,
    /// Reload button.
    pub reload_button: Rect,
    /// TLS/security status chip at the toolbar right edge.
    pub security_status: Rect,
    /// Tracker-blocker toggle next to the status chip.
    pub blocker_toggle: Rect,
    /// Private-mode badge (empty unless private mode is active).
    pub private_badge: Rect,
    /// Permission prompt panel (empty without a pending prompt).
    pub permission_panel: Rect,
    /// Allow button inside the permission prompt.
    pub permission_allow: Rect,
    /// Deny button inside the permission prompt.
    pub permission_deny: Rect,
    /// Tab-crashed fallback panel (empty while the tab is healthy).
    pub crash_panel: Rect,
    /// Reload control inside the tab-crashed fallback.
    pub crash_reload: Rect,
    /// Status text strip at the bottom.
    pub status_bar: Rect,
    /// Bookmark bar overlay (empty when closed).
    pub bookmark_bar: Rect,
    /// Close control inside the bookmark bar.
    pub bookmark_close: Rect,
    /// History drawer overlay (empty when closed).
    pub history_drawer: Rect,
    /// Close control inside the history drawer.
    pub history_close: Rect,
    /// Find bar (empty while closed).
    pub find_bar: Rect,
    /// Previous-match control.
    pub find_previous: Rect,
    /// Next-match control.
    pub find_next: Rect,
    /// Close control.
    pub find_close: Rect,
    /// Reader-mode toggle in the toolbar.
    pub reader_toggle: Rect,
    /// Omnibox autocomplete dropdown (empty when hidden).
    pub omnibox_suggestions: Rect,
    /// TLS details popover (empty without info).
    pub tls_popover: Rect,
    /// Mini DevTools drawer (empty when closed).
    pub devtools_drawer: Rect,
    /// Close control inside the DevTools drawer.
    pub devtools_close: Rect,
    /// Elements panel tab.
    pub devtools_elements_tab: Rect,
    /// Console panel tab.
    pub devtools_console_tab: Rect,
    /// Network panel tab.
    pub devtools_network_tab: Rect,
    /// Progress accent bar under the toolbar (empty unless loading).
    pub loading_bar: Rect,
    /// Load-error panel (empty without a load error).
    pub error_panel: Rect,
    /// Reload control inside the load-error panel.
    pub error_reload: Rect,
    /// Web-content rectangle (toolbar bottom to status bar, right
    /// of the vertical rail). App frame building must honor this.
    pub page_rect: Rect,
    /// True when tabs render as a left rail.
    pub vertical: bool,
    /// Per-tab close rects, right-aligned inside each tab rect wide
    /// enough to hold one. Empty entries are omitted.
    pub tab_close_rects: Vec<(TabId, Rect)>,
}

/// Returns `value` when it is finite and positive, else zero.
fn clean_dim(value: f32) -> f32 {
    if value.is_finite() && value > 0.0 {
        value
    } else {
        0.0
    }
}

/// Sanitized `(viewport_w, viewport_h, tab_h, toolbar_h, padding)`.
///
/// Bar heights are clamped cumulatively to the viewport height, so the
/// toolbar never extends past the bottom edge.
fn layout_metrics(state: &UiState, viewport: Size) -> (f32, f32, f32, f32, f32) {
    let vw = clean_dim(viewport.width);
    let vh = clean_dim(viewport.height);
    let layout = state.layout();
    let tab_h = clean_dim(layout.tab_bar_height).min(vh);
    let toolbar_h = clean_dim(layout.toolbar_height).min((vh - tab_h).max(0.0));
    let pad = clean_dim(layout.padding);
    (vw, vh, tab_h, toolbar_h, pad)
}

/// Breakpoint (logical px) below which the vertical rail
/// collapses to icon width.
pub(crate) const VERTICAL_COLLAPSED_BREAKPOINT: f32 = 720.0;
/// Collapsed vertical rail width (logical px).
pub(crate) const VERTICAL_COLLAPSED_WIDTH: f32 = 56.0;

/// Resolved vertical rail width: collapsed/icon width on narrow
/// windows, else the preferred width clamped to `160.0..=320.0`
/// (and never wider than the viewport minus a 200px page floor).
fn resolved_tab_bar_width(state: &UiState, vw: f32) -> f32 {
    if vw <= 0.0 {
        return 0.0;
    }
    if vertical_collapsed(state, Size::new(vw, 0.0)) {
        return VERTICAL_COLLAPSED_WIDTH.min(vw);
    }
    let preferred = clean_dim(state.tab_bar_width());
    let preferred = if preferred > 0.0 { preferred } else { 232.0 };
    preferred.clamp(160.0, 320.0).min((vw - 200.0).max(0.0))
}

/// True when the vertical rail is in collapsed/icon mode.
#[must_use]
pub(crate) fn vertical_collapsed(state: &UiState, viewport: Size) -> bool {
    state.vertical_tabs() && clean_dim(viewport.width) < VERTICAL_COLLAPSED_BREAKPOINT
}

/// Computes chrome rectangles for `viewport`.
///
/// Layout, top to bottom: tab bar, toolbar, page area, status bar.
/// Inside the toolbar the back/forward/reload buttons sit left in a
/// row with `step = side + padding` spacing, followed by the address
/// bar filling the remaining width.
#[must_use]
pub fn chrome_geometry(state: &UiState, viewport: Size) -> ChromeGeometry {
    let vertical = state.vertical_tabs();
    let (vw, vh, tab_h, toolbar_h, pad) = layout_metrics(state, viewport);
    let rail_w = if vertical {
        resolved_tab_bar_width(state, vw)
    } else {
        0.0
    };
    let toolbar_h = if vertical {
        clean_dim(state.layout().toolbar_height).min(vh)
    } else {
        toolbar_h
    };
    let tab_bar = if vertical {
        let rail_h = (vh - STATUS_BAR_HEIGHT).max(0.0);
        Rect::new(0.0, 0.0, rail_w, rail_h)
    } else {
        Rect::new(0.0, 0.0, vw, tab_h)
    };
    let toolbar_y = if vertical { 0.0 } else { tab_h };
    let toolbar_w = (vw - rail_w).max(0.0);
    let toolbar = Rect::new(rail_w, toolbar_y, toolbar_w, toolbar_h);

    let side = (toolbar_h - 2.0 * pad).max(0.0);
    let step = side + pad;
    let button_y = toolbar_y + pad;
    let back_button = Rect::new(rail_w + pad, button_y, side, side);
    let forward_button = Rect::new(rail_w + pad + step, button_y, side, side);
    let reload_button = Rect::new(rail_w + pad + 2.0 * step, button_y, side, side);

    let address_x = reload_button.x + side + pad;

    // Right-aligned security cluster: private badge, blocker toggle,
    // then the TLS status chip. Each control takes the space it needs
    // and collapses to zero width on a viewport too narrow to hold it.
    let security = state.security();
    let mut right = (rail_w + toolbar_w - pad).max(rail_w);
    let private_badge = if security.private {
        let width = (side * 2.0).clamp(0.0, 72.0);
        let badge = Rect::new((right - width).max(0.0), button_y, width, side);
        right = (badge.x - pad).max(0.0);
        badge
    } else {
        Rect::default()
    };

    let reader_toggle = Rect::new((right - side).max(0.0), button_y, side, side);
    right = (reader_toggle.x - pad).max(0.0);

    let blocker_width = (side * 1.5).max(0.0);
    let blocker_toggle = Rect::new(
        (right - blocker_width).max(0.0),
        button_y,
        blocker_width,
        side,
    );
    right = (blocker_toggle.x - pad).max(0.0);

    // Split the leftover width between the status chip and the
    // address bar so the omnibox never collapses for an indicator.
    let status_width = ((right - address_x).max(0.0) * 0.5).min(96.0);
    let security_status = Rect::new(
        (right - status_width).max(0.0),
        button_y,
        status_width,
        side,
    );

    let address_w = (security_status.x - pad - address_x).max(0.0);
    let address_bar = Rect::new(address_x, button_y, address_w, side);

    let status_bar = if vh < STATUS_BAR_HEIGHT {
        Rect::new(rail_w, vh, toolbar_w, 0.0)
    } else {
        Rect::new(rail_w, vh - STATUS_BAR_HEIGHT, toolbar_w, STATUS_BAR_HEIGHT)
    };

    let page_top = (toolbar_y + toolbar_h).min(vh);
    let page_bottom = status_bar.y.max(page_top);
    let page_height = (page_bottom - page_top).max(0.0);
    let page_left = rail_w;
    let page_width = (vw - page_left).max(0.0);
    let page_rect = Rect::new(page_left, page_top, page_width, page_height);

    // Daily-driver overlays float over the page area without changing
    // the chrome heights. Each one collapses to an empty rect when its
    // state is off or the viewport is too small.
    let daily = state.daily();

    let bookmark_bar = if daily.bookmarks_open && page_height > 0.0 {
        let rows = daily.bookmark_rows.len().min(MAX_BOOKMARK_ROWS) as f32;
        let height = (BOOKMARK_BAR_HEIGHT + rows * BOOKMARK_ROW_HEIGHT).min(page_height);
        Rect::new(page_left, page_top, page_width, height)
    } else {
        Rect::default()
    };
    let bookmark_close = if bookmark_bar.width >= 28.0 && bookmark_bar.height >= 20.0 {
        Rect::new(
            bookmark_bar.right() - 24.0,
            bookmark_bar.y + 4.0,
            20.0,
            20.0,
        )
    } else {
        Rect::default()
    };

    let panel_top = if bookmark_bar.height > 0.0 {
        bookmark_bar.bottom()
    } else {
        page_top
    };

    let find_top = (panel_top + pad).min(page_bottom);
    let find_bar = if daily.find.visible && page_height > 0.0 {
        let width = (page_width - 2.0 * pad).clamp(0.0, 380.0);
        let height = FIND_BAR_HEIGHT.min((page_bottom - find_top).max(0.0));
        Rect::new(page_left + pad, find_top, width, height)
    } else {
        Rect::default()
    };
    let find_button = 20.0_f32.min((find_bar.height - 8.0).max(0.0));
    let find_button_y = find_bar.y + ((find_bar.height - find_button) / 2.0).max(0.0);
    let find_close = if find_bar.width >= 72.0 && find_button > 0.0 {
        Rect::new(
            find_bar.right() - 4.0 - find_button,
            find_button_y,
            find_button,
            find_button,
        )
    } else {
        Rect::default()
    };
    let find_next = if find_close.width > 0.0 {
        Rect::new(
            (find_close.x - 4.0 - find_button).max(find_bar.x),
            find_button_y,
            find_button,
            find_button,
        )
    } else {
        Rect::default()
    };
    let find_previous = if find_next.width > 0.0 {
        Rect::new(
            (find_next.x - 4.0 - find_button).max(find_bar.x),
            find_button_y,
            find_button,
            find_button,
        )
    } else {
        Rect::default()
    };

    let drawer_top = if find_bar.height > 0.0 {
        (find_bar.bottom() + pad).min(page_bottom)
    } else {
        panel_top
    };
    let history_drawer = if daily.history_open && page_height > 0.0 {
        let width = (page_width * 0.6).clamp(0.0, 320.0).min(page_width);
        Rect::new(
            page_left + page_width - width,
            drawer_top,
            width,
            (page_bottom - drawer_top).max(0.0),
        )
    } else {
        Rect::default()
    };
    let history_close = if history_drawer.width >= 28.0 && history_drawer.height >= 20.0 {
        Rect::new(
            history_drawer.right() - 24.0,
            history_drawer.y + 4.0,
            20.0,
            20.0,
        )
    } else {
        Rect::default()
    };

    let suggestion_rows = daily.omnibox_suggestions.len().min(MAX_SUGGESTION_ROWS);
    let omnibox_suggestions = if state.focus() == ChromeFocus::AddressBar
        && suggestion_rows > 0
        && address_bar.width > 0.0
    {
        let available = (page_bottom - address_bar.bottom() - 2.0).max(0.0);
        let height = (suggestion_rows as f32 * SUGGESTION_ROW_HEIGHT + 4.0).min(available);
        Rect::new(
            address_bar.x,
            address_bar.bottom() + 2.0,
            address_bar.width,
            height,
        )
    } else {
        Rect::default()
    };

    let tls_popover = if daily.tls_info.is_some() && security_status.width > 0.0 {
        let width = (page_width - 2.0 * pad).clamp(0.0, 240.0);
        let max_x = (page_left + page_width - pad - width).max(page_left + pad);
        let height = 36.0_f32.min((page_bottom - security_status.bottom() - 2.0).max(0.0));
        Rect::new(
            (security_status.right() - width).clamp(page_left + pad, max_x),
            security_status.bottom() + 2.0,
            width,
            height,
        )
    } else {
        Rect::default()
    };

    // Mini DevTools: a bottom drawer inside the page area. Tabs and the
    // close control collapse to empty rects when the drawer is too small.
    let devtools_drawer = if daily.devtools_open && page_height > 0.0 {
        let height = (page_height * 0.4).min(DEVTOOLS_MAX_HEIGHT);
        if height >= 24.0 {
            Rect::new(page_left, page_bottom - height, page_width, height)
        } else {
            Rect::default()
        }
    } else {
        Rect::default()
    };
    let devtools_close = if devtools_drawer.width >= 32.0 && devtools_drawer.height >= 24.0 {
        Rect::new(
            devtools_drawer.right() - 24.0,
            devtools_drawer.y + 4.0,
            20.0,
            20.0,
        )
    } else {
        Rect::default()
    };
    let devtools_tab_height = (devtools_drawer.height - 8.0).clamp(0.0, 20.0);
    let devtools_tab_limit = if devtools_close.width > 0.0 {
        devtools_close.x - 4.0
    } else {
        devtools_drawer.right() - 4.0
    };
    let devtools_tab = |index: usize| -> Rect {
        if devtools_drawer.width <= 0.0 || devtools_tab_height <= 0.0 {
            return Rect::default();
        }
        let x = devtools_drawer.x + 8.0 + index as f32 * (DEVTOOLS_TAB_WIDTH + DEVTOOLS_TAB_GAP);
        let width = DEVTOOLS_TAB_WIDTH.min((devtools_tab_limit - x).max(0.0));
        if width < 20.0 {
            Rect::default()
        } else {
            Rect::new(x, devtools_drawer.y + 4.0, width, devtools_tab_height)
        }
    };
    let devtools_elements_tab = devtools_tab(0);
    let devtools_console_tab = devtools_tab(1);
    let devtools_network_tab = devtools_tab(2);

    let (permission_panel, permission_allow, permission_deny) = if security.permission.is_some() {
        let panel_w = (page_width - 2.0 * pad).clamp(0.0, 320.0);
        let panel_h = page_height.min(112.0);
        let panel_x = page_left + ((page_width - panel_w) / 2.0).max(0.0);
        let panel_y = page_top + ((page_height - panel_h) / 2.0).max(0.0);
        let panel = Rect::new(panel_x, panel_y, panel_w, panel_h);

        let inset = pad.min(panel_h / 2.0);
        let gap = 8.0_f32.min(panel_w / 4.0);
        let button_w = ((panel_w - 2.0 * inset - gap) / 2.0).max(0.0);
        let button_h = 28.0_f32.min((panel_h - 2.0 * inset).max(0.0));
        let button_y = (panel.bottom() - inset - button_h).max(panel.y);
        let allow = Rect::new(panel.x + inset, button_y, button_w, button_h);
        let deny = Rect::new(allow.right() + gap, button_y, button_w, button_h);
        (panel, allow, deny)
    } else {
        (Rect::default(), Rect::default(), Rect::default())
    };

    let (crash_panel, crash_reload) = if security.tab_crashed {
        let panel_w = (page_width - 2.0 * pad).clamp(0.0, 360.0);
        let panel_h = page_height.min(104.0);
        let panel_x = page_left + ((page_width - panel_w) / 2.0).max(0.0);
        let panel_y = page_top + ((page_height - panel_h) / 2.0).max(0.0);
        let panel = Rect::new(panel_x, panel_y, panel_w, panel_h);

        let inset = pad.min(panel_h / 2.0);
        let reload_w = (panel_w - 2.0 * inset).clamp(0.0, 140.0);
        let reload_h = 28.0_f32.min((panel_h - 2.0 * inset).max(0.0));
        let reload = Rect::new(
            panel.x + (panel_w - reload_w) / 2.0,
            (panel.bottom() - inset - reload_h).max(panel.y),
            reload_w,
            reload_h,
        );
        (panel, reload)
    } else {
        (Rect::default(), Rect::default())
    };

    // Load-error panel: same centered geometry as the crash panel,
    // taller to fit title, message, and the reload control.
    let (error_panel, error_reload) = if security.load_error.is_some() {
        let panel_w = (page_width - 2.0 * pad).clamp(0.0, 360.0);
        let panel_h = page_height.min(132.0);
        let panel_x = page_left + ((page_width - panel_w) / 2.0).max(0.0);
        let panel_y = page_top + ((page_height - panel_h) / 2.0).max(0.0);
        let panel = Rect::new(panel_x, panel_y, panel_w, panel_h);

        let inset = pad.min(panel_h / 2.0);
        let reload_w = (panel_w - 2.0 * inset).clamp(0.0, 140.0);
        let reload_h = 28.0_f32.min((panel_h - 2.0 * inset).max(0.0));
        let reload = Rect::new(
            panel.x + (panel_w - reload_w) / 2.0,
            (panel.bottom() - inset - reload_h).max(panel.y),
            reload_w,
            reload_h,
        );
        (panel, reload)
    } else {
        (Rect::default(), Rect::default())
    };

    // Progress accent: fixed share of the width directly under the
    // toolbar. No animation state; the app only toggles `loading`.
    let loading = security.loading || state.active_tab().is_some_and(|tab| tab.loading);
    let loading_bar = if loading {
        let y = toolbar_y + toolbar_h;
        let height = 3.0_f32.min((vh - y).max(0.0));
        Rect::new(page_left, y, page_width * 0.35, height)
    } else {
        Rect::default()
    };

    // Per-tab close rects: 20x20-ish, right-aligned and vertically
    // centered inside each tab rect wide enough to hold one.
    let tab_close_rects: Vec<(TabId, Rect)> = tab_rects(state, viewport)
        .into_iter()
        .filter_map(|(id, rect)| {
            if rect.width < 48.0 || rect.height <= 0.0 {
                return None;
            }
            let size = 20.0_f32.min(rect.height);
            let x = rect.right() - size - 4.0;
            let y = rect.y + ((rect.height - size) / 2.0).max(0.0);
            Some((id, Rect::new(x, y, size, size)))
        })
        .collect();

    ChromeGeometry {
        tab_bar,
        toolbar,
        address_bar,
        back_button,
        forward_button,
        reload_button,
        security_status,
        blocker_toggle,
        private_badge,
        permission_panel,
        permission_allow,
        permission_deny,
        crash_panel,
        crash_reload,
        status_bar,
        bookmark_bar,
        bookmark_close,
        history_drawer,
        history_close,
        find_bar,
        find_previous,
        find_next,
        find_close,
        reader_toggle,
        omnibox_suggestions,
        tls_popover,
        devtools_drawer,
        devtools_close,
        devtools_elements_tab,
        devtools_console_tab,
        devtools_network_tab,
        loading_bar,
        error_panel,
        error_reload,
        page_rect,
        vertical,
        tab_close_rects,
    }
}

/// One slot in the tab strip: a tab, or the chip standing in for
/// a collapsed group's hidden members.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum StripEntry {
    /// A visible tab.
    Tab(TabId),
    /// Collapsed-group chip (click expands the group).
    Group(TabGroupId),
}

/// Strip slots in visual order: every visible tab, with each
/// collapsed group represented once by its chip at the block's
/// first position. Paint, hit-testing, and drag share this.
#[must_use]
pub(crate) fn strip_entries(state: &UiState) -> Vec<StripEntry> {
    let mut entries = Vec::new();
    let mut chipped: std::collections::BTreeSet<TabGroupId> = std::collections::BTreeSet::new();
    for summary in state.tabs() {
        match state.tab_group_of(summary.id) {
            Some(group) if state.tab_group(group).is_some_and(|g| g.collapsed) => {
                if chipped.insert(group) {
                    entries.push(StripEntry::Group(group));
                }
            }
            _ => entries.push(StripEntry::Tab(summary.id)),
        }
    }
    entries
}

/// `(vertical, cross_size, track_span, slot_len)`: horizontal
/// slots stretch to fill (`48..=200` px, track = viewport width,
/// cross = tab-bar height); vertical slots are fixed-height rows
/// (`36..=48` px, track = rail height, cross = rail width).
fn strip_slot(state: &UiState, viewport: Size, count: usize) -> (bool, f32, f32, f32) {
    let (vw, vh, tab_h, _toolbar_h, _pad) = layout_metrics(state, viewport);
    if state.vertical_tabs() {
        let rail_w = resolved_tab_bar_width(state, vw);
        let track = (vh - STATUS_BAR_HEIGHT).max(0.0);
        let slot = if count == 0 {
            48.0
        } else {
            (track / count as f32).clamp(36.0, 48.0)
        };
        (true, rail_w, track, slot)
    } else {
        let slot = if count == 0 {
            48.0
        } else {
            (vw / count as f32).clamp(48.0, 200.0)
        };
        (false, tab_h, vw, slot)
    }
}

/// Strip slot rects (tabs and group chips), shifted by the strip
/// scroll offset clamped to the scrollable range.
#[must_use]
pub(crate) fn tab_strip_rects(state: &UiState, viewport: Size) -> Vec<(StripEntry, Rect)> {
    let entries = strip_entries(state);
    if entries.is_empty() {
        return Vec::new();
    }
    let (vertical, cross, track, slot) = strip_slot(state, viewport, entries.len());
    let total = slot * entries.len() as f32;
    let max_scroll = (total - track).max(0.0);
    let preferred = state.tab_scroll();
    let scroll = if preferred.is_finite() {
        preferred.clamp(0.0, max_scroll)
    } else {
        0.0
    };
    let mut rects = Vec::with_capacity(entries.len());
    for (index, entry) in entries.into_iter().enumerate() {
        let along = index as f32 * slot - scroll;
        let rect = if vertical {
            Rect::new(0.0, along, cross, slot)
        } else {
            Rect::new(along, 0.0, slot, cross)
        };
        rects.push((entry, rect));
    }
    rects
}

/// Per-tab rectangles in visual order (visible tabs only;
/// collapsed-group members are hidden behind their chip).
#[must_use]
pub(crate) fn tab_rects(state: &UiState, viewport: Size) -> Vec<(TabId, Rect)> {
    tab_strip_rects(state, viewport)
        .into_iter()
        .filter_map(|(entry, rect)| match entry {
            StripEntry::Tab(id) => Some((id, rect)),
            StripEntry::Group(_) => None,
        })
        .collect()
}

/// Collapsed-group chip rectangles in strip order.
#[must_use]
pub(crate) fn group_chip_rects(state: &UiState, viewport: Size) -> Vec<(TabGroupId, Rect)> {
    tab_strip_rects(state, viewport)
        .into_iter()
        .filter_map(|(entry, rect)| match entry {
            StripEntry::Group(id) => Some((id, rect)),
            StripEntry::Tab(_) => None,
        })
        .collect()
}

/// Adjusts the preferred strip scroll so the active tab (or its
/// collapsed-group chip) is visible (minimal adjustment,
/// clamped). Called by the window handler before each frame;
/// paint/hit geometry then matches.
#[cfg(any(feature = "window", test))]
pub(crate) fn reveal_active_tab(state: &mut UiState, viewport: Size) {
    let entries = strip_entries(state);
    if entries.is_empty() {
        return;
    }
    let (_vertical, _cross, track, slot) = strip_slot(state, viewport, entries.len());
    if track <= 0.0 {
        return;
    }
    let total = slot * entries.len() as f32;
    let max_scroll = (total - track).max(0.0);
    let mut scroll = state.tab_scroll().clamp(0.0, max_scroll);
    if let Some(active) = state.active_tab_id() {
        let active_group = state.tab_group_of(active);
        if let Some(index) = entries.iter().position(|entry| match entry {
            StripEntry::Tab(id) => *id == active,
            StripEntry::Group(g) => active_group == Some(*g),
        }) {
            let left = index as f32 * slot;
            let right = left + slot;
            if left < scroll {
                scroll = left;
            } else if right > scroll + track {
                scroll = right - track;
            }
        }
    }
    state.set_tab_scroll(scroll.clamp(0.0, max_scroll));
}

/// What a point in the viewport hits.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ChromeHit {
    /// A specific tab (carries the tab id).
    Tab(TabId),
    /// Close control of a specific tab (carries the tab id).
    TabClose(TabId),
    /// Collapsed tab-group chip (carries the group id).
    TabGroup(TabGroupId),
    /// Tab strip area not covered by any tab.
    TabBarEmpty,
    /// Address bar field.
    AddressBar,
    /// Back button.
    Back,
    /// Forward button.
    Forward,
    /// Reload button.
    Reload,
    /// TLS/security status chip.
    SecurityStatus,
    /// Tracker-blocker toggle.
    BlockerToggle,
    /// Private-mode badge.
    PrivateBadge,
    /// Allow button of the permission prompt.
    PermissionAllow,
    /// Deny button of the permission prompt.
    PermissionDeny,
    /// Body of the permission prompt (not a button).
    PermissionPanel,
    /// Reload control in the tab-crashed fallback.
    CrashReload,
    /// Reload control in the load-error panel.
    ErrorReload,
    /// Status bar strip.
    StatusBar,
    /// Toolbar area outside any control (not page content).
    ToolbarEmpty,
    /// Page surface below the chrome.
    Page,
    /// Omnibox autocomplete row (zero-based).
    OmniboxSuggestion(usize),
    /// TLS details popover body.
    TlsPopover,
    /// Find bar body.
    FindBar,
    /// Previous find match.
    FindPrevious,
    /// Next find match.
    FindNext,
    /// Close find bar.
    FindClose,
    /// Bookmark bar body.
    BookmarkBar,
    /// Close bookmark bar.
    BookmarkClose,
    /// History drawer body.
    HistoryDrawer,
    /// Close history drawer.
    HistoryClose,
    /// Reader-mode toggle.
    ReaderToggle,
    /// Mini DevTools drawer body.
    DevToolsDrawer,
    /// Close the Mini DevTools drawer.
    DevToolsClose,
    /// Switch the Mini DevTools panel.
    DevToolsTab(DevToolsTab),
    /// Select a DOM node row in the Elements panel.
    DevToolsNode(NodeId),
}

/// Returns true for a rectangle usable for hit testing.
fn hittable(rect: Rect) -> bool {
    rect.width > 0.0 && rect.height > 0.0
}

/// Node id encoded at the start of a DevTools DOM line (`"12 div"`,
/// `"#12 div"`, `"[12] div"`). Lines without a leading numeric token are
/// decorative.
fn devtools_node_id(line: &str) -> Option<NodeId> {
    fn parse(token: &str) -> Option<NodeId> {
        let digits = token.trim_matches(|ch: char| matches!(ch, '#' | ':' | '[' | ']'));
        if digits.is_empty() || !digits.chars().all(|ch| ch.is_ascii_digit()) {
            return None;
        }
        digits.parse::<u64>().ok().map(NodeId::new)
    }
    line.split_whitespace()
        .next()
        .and_then(parse)
        .or_else(|| line.rsplit_once('[').and_then(|(_, rest)| parse(rest)))
}

/// Returns true for headers whose values must never be rendered.
///
/// Any hyphenated prefix counts (`Set-Cookie`, `Proxy-Authorization`).
const SENSITIVE_NAMES: &[&str] = &[
    "authorization",
    "proxy-authorization",
    "cookie",
    "set-cookie",
    "x-api-key",
    "api-key",
    "api_key",
    "access_token",
    "token",
    "password",
    "pass",
    "secret",
    "key",
];

/// Finds `name` as a whole token followed by `:` or `=`.
///
/// Returns the byte index of the separator in the lower-cased line.
fn sensitive_separator(lowered: &str, name: &str) -> Option<usize> {
    let bytes = lowered.as_bytes();
    let mut start = 0usize;
    while let Some(offset) = lowered[start..].find(name) {
        let index = start.saturating_add(offset);
        let before_ok = index == 0
            || !(bytes[index - 1].is_ascii_alphanumeric()
                || matches!(bytes[index - 1], b'-' | b'_'));
        let mut after = index.saturating_add(name.len());
        while bytes.get(after).is_some_and(u8::is_ascii_whitespace) {
            after = after.saturating_add(1);
        }
        if before_ok && matches!(bytes.get(after), Some(b':') | Some(b'=')) {
            return Some(after);
        }
        start = index.saturating_add(name.len());
    }
    None
}

/// Redacts credential-bearing header/parameter values from one line.
///
/// Returns the display text and whether redaction happened. The prefix
/// through the separator stays readable; everything after it is hidden.
fn sanitize_network_line(line: &str) -> (String, bool) {
    let lowered = line.to_ascii_lowercase();
    // URL userinfo password (`scheme://user:pass@host`). Over-redacting the
    // remainder is intentional: the host is not a secret but the line is.
    if let Some(scheme_end) = lowered.find("://") {
        let authority_start = scheme_end.saturating_add(3);
        if let Some(at) = lowered[authority_start..].find('@') {
            let authority = &lowered[authority_start..authority_start.saturating_add(at)];
            if let Some(colon) = authority.find(':') {
                let separator = authority_start.saturating_add(colon);
                let keep = line.get(..=separator).unwrap_or("");
                return (format!("{keep} [redacted]"), true);
            }
        }
    }
    for name in SENSITIVE_NAMES {
        if let Some(separator) = sensitive_separator(&lowered, name) {
            let keep = line.get(..=separator).unwrap_or("");
            return (format!("{keep} [redacted]"), true);
        }
    }
    let trimmed = line.trim_start();
    let lowered_trimmed = trimmed.to_ascii_lowercase();
    for name in SENSITIVE_NAMES {
        if lowered_trimmed.starts_with(name) {
            let prefix = line.len().saturating_sub(trimmed.len());
            let keep = line.get(..prefix.saturating_add(name.len())).unwrap_or("");
            return (format!("{keep} [redacted]"), true);
        }
    }
    (line.to_owned(), false)
}

/// Hit-tests a viewport point against the chrome.
///
/// Returns `None` for non-finite points, for points outside the
/// viewport, and for every point when the viewport is empty.
/// Check order: tab close controls (before tab activation),
/// permission prompt controls, crashed-tab and load-error reload,
/// toolbar security controls, navigation buttons, address bar,
/// status bar, tabs, empty tab strip, then the page.
#[must_use]
pub fn hit_test_chrome(state: &UiState, viewport: Size, x: f32, y: f32) -> Option<ChromeHit> {
    if !x.is_finite() || !y.is_finite() {
        return None;
    }
    let (vw, vh, _tab_h, _toolbar_h, _pad) = layout_metrics(state, viewport);
    if vw <= 0.0 || vh <= 0.0 {
        return None;
    }
    if !(x >= 0.0 && x <= vw && y >= 0.0 && y <= vh) {
        return None;
    }

    let geometry = chrome_geometry(state, viewport);

    // Tab close controls hit before the tab itself below, so the
    // close corner never also activates the tab.
    for (id, rect) in &geometry.tab_close_rects {
        if hittable(*rect) && rect.contains(x, y) {
            return Some(ChromeHit::TabClose(*id));
        }
    }

    // The permission prompt sits above everything else.
    if hittable(geometry.permission_allow) && geometry.permission_allow.contains(x, y) {
        return Some(ChromeHit::PermissionAllow);
    }
    if hittable(geometry.permission_deny) && geometry.permission_deny.contains(x, y) {
        return Some(ChromeHit::PermissionDeny);
    }
    if hittable(geometry.permission_panel) && geometry.permission_panel.contains(x, y) {
        return Some(ChromeHit::PermissionPanel);
    }
    if hittable(geometry.crash_reload) && geometry.crash_reload.contains(x, y) {
        return Some(ChromeHit::CrashReload);
    }
    if hittable(geometry.error_reload) && geometry.error_reload.contains(x, y) {
        return Some(ChromeHit::ErrorReload);
    }

    // DevTools paints above the other daily overlays, so it hits first.
    if hittable(geometry.devtools_close) && geometry.devtools_close.contains(x, y) {
        return Some(ChromeHit::DevToolsClose);
    }
    for (rect, tab) in [
        (geometry.devtools_elements_tab, DevToolsTab::Elements),
        (geometry.devtools_console_tab, DevToolsTab::Console),
        (geometry.devtools_network_tab, DevToolsTab::Network),
    ] {
        if hittable(rect) && rect.contains(x, y) {
            return Some(ChromeHit::DevToolsTab(tab));
        }
    }
    if hittable(geometry.devtools_drawer) && geometry.devtools_drawer.contains(x, y) {
        if state.daily().devtools_tab == DevToolsTab::Elements {
            let content_top = geometry.devtools_drawer.y + DEVTOOLS_HEADER_HEIGHT;
            if y >= content_top {
                let row = ((y - content_top) / DEVTOOLS_LINE_HEIGHT).floor() as usize;
                if let Some(node) = state
                    .daily()
                    .devtools_dom
                    .get(row)
                    .and_then(|line| devtools_node_id(line))
                {
                    return Some(ChromeHit::DevToolsNode(node));
                }
            }
        }
        return Some(ChromeHit::DevToolsDrawer);
    }

    // Daily overlays sit above the page but below the permission and
    // crash prompts handled above. The TLS popover paints above the
    // suggestion dropdown, so it is hit first.
    if hittable(geometry.tls_popover) && geometry.tls_popover.contains(x, y) {
        return Some(ChromeHit::TlsPopover);
    }
    if hittable(geometry.omnibox_suggestions) && geometry.omnibox_suggestions.contains(x, y) {
        let row = ((y - geometry.omnibox_suggestions.y - 2.0) / SUGGESTION_ROW_HEIGHT).floor();
        if row >= 0.0 {
            let index = row as usize;
            if index
                < state
                    .daily()
                    .omnibox_suggestions
                    .len()
                    .min(MAX_SUGGESTION_ROWS)
            {
                return Some(ChromeHit::OmniboxSuggestion(index));
            }
        }
        return Some(ChromeHit::ToolbarEmpty);
    }
    if hittable(geometry.find_close) && geometry.find_close.contains(x, y) {
        return Some(ChromeHit::FindClose);
    }
    if hittable(geometry.find_next) && geometry.find_next.contains(x, y) {
        return Some(ChromeHit::FindNext);
    }
    if hittable(geometry.find_previous) && geometry.find_previous.contains(x, y) {
        return Some(ChromeHit::FindPrevious);
    }
    if hittable(geometry.find_bar) && geometry.find_bar.contains(x, y) {
        return Some(ChromeHit::FindBar);
    }
    if hittable(geometry.bookmark_close) && geometry.bookmark_close.contains(x, y) {
        return Some(ChromeHit::BookmarkClose);
    }
    if hittable(geometry.bookmark_bar) && geometry.bookmark_bar.contains(x, y) {
        return Some(ChromeHit::BookmarkBar);
    }
    if hittable(geometry.history_close) && geometry.history_close.contains(x, y) {
        return Some(ChromeHit::HistoryClose);
    }
    if hittable(geometry.history_drawer) && geometry.history_drawer.contains(x, y) {
        return Some(ChromeHit::HistoryDrawer);
    }
    if hittable(geometry.reader_toggle) && geometry.reader_toggle.contains(x, y) {
        return Some(ChromeHit::ReaderToggle);
    }

    if hittable(geometry.security_status) && geometry.security_status.contains(x, y) {
        return Some(ChromeHit::SecurityStatus);
    }
    if hittable(geometry.blocker_toggle) && geometry.blocker_toggle.contains(x, y) {
        return Some(ChromeHit::BlockerToggle);
    }
    if hittable(geometry.private_badge) && geometry.private_badge.contains(x, y) {
        return Some(ChromeHit::PrivateBadge);
    }
    if hittable(geometry.back_button) && geometry.back_button.contains(x, y) {
        return Some(ChromeHit::Back);
    }
    if hittable(geometry.forward_button) && geometry.forward_button.contains(x, y) {
        return Some(ChromeHit::Forward);
    }
    if hittable(geometry.reload_button) && geometry.reload_button.contains(x, y) {
        return Some(ChromeHit::Reload);
    }
    if hittable(geometry.address_bar) && geometry.address_bar.contains(x, y) {
        return Some(ChromeHit::AddressBar);
    }
    if hittable(geometry.status_bar) && geometry.status_bar.contains(x, y) {
        return Some(ChromeHit::StatusBar);
    }
    for (entry, rect) in tab_strip_rects(state, viewport) {
        if hittable(rect) && rect.contains(x, y) {
            return Some(match entry {
                StripEntry::Tab(id) => ChromeHit::Tab(id),
                StripEntry::Group(id) => ChromeHit::TabGroup(id),
            });
        }
    }
    if geometry.vertical {
        if x < geometry.tab_bar.right() {
            return Some(ChromeHit::TabBarEmpty);
        }
        if geometry.toolbar.contains(x, y) {
            return Some(ChromeHit::ToolbarEmpty);
        }
    } else {
        if y < geometry.tab_bar.bottom() {
            return Some(ChromeHit::TabBarEmpty);
        }
        if y < geometry.toolbar.bottom() {
            return Some(ChromeHit::ToolbarEmpty);
        }
    }
    Some(ChromeHit::Page)
}

/// Maps a tab-order drag boundary index to a strip coordinate:
/// leading edge of the tab now at that order index, else the end
/// of the last strip slot.
fn boundary_pos(
    state: &UiState,
    rects: &[(TabId, Rect)],
    strip_rects: &[(StripEntry, Rect)],
    last_slot: Option<&(StripEntry, Rect)>,
    index: usize,
    vertical: bool,
) -> f32 {
    if let Some(tab) = state.tab_at(index) {
        if let Some((_, rect)) = rects.iter().find(|(id, _)| *id == tab) {
            return if vertical { rect.y } else { rect.x };
        }
        // Boundary tab hidden in a collapsed group: paint at its
        // chip's leading edge instead of the strip end.
        if let Some(group) = state.tab_group_of(tab) {
            if let Some((_, rect)) = strip_rects
                .iter()
                .find(|(entry, _)| *entry == StripEntry::Group(group))
            {
                return if vertical { rect.y } else { rect.x };
            }
        }
    }
    match last_slot {
        Some((_, rect)) => {
            if vertical {
                rect.bottom()
            } else {
                rect.right()
            }
        }
        None => 0.0,
    }
}

/// Truncates `text` to at most `max_chars` characters.
///
/// When truncation happens and `max_chars` is positive, an ellipsis
/// is appended after the kept characters.
fn truncate_chars(text: &str, max_chars: usize) -> String {
    if max_chars == 0 {
        return String::new();
    }
    let total = text.chars().count();
    if total <= max_chars {
        return text.to_owned();
    }
    let mut out: String = text.chars().take(max_chars).collect();
    out.push('\u{2026}');
    out
}

/// Character budget for a text run inside `width` pixels of chrome
/// with `inset` pixels reserved in total. Roughly 7 px per glyph.
fn char_budget(width: f32, inset: f32) -> usize {
    if width <= inset {
        0
    } else {
        ((width - inset) / 7.0) as usize
    }
}

/// Prompt text for one permission class.
const fn permission_label(kind: PermissionKind) -> &'static str {
    match kind {
        PermissionKind::ClipboardRead => "Allow clipboard read?",
        PermissionKind::ExternalScheme => "Open external app?",
        PermissionKind::Download => "Allow download?",
    }
}

/// Pushes a rounded-rectangle command unless the rect is empty.
fn push_rect(list: &mut DisplayList, rect: Rect, radius: f32, color: Color) {
    if rect.width > 0.0
        && rect.height > 0.0
        && rect.x.is_finite()
        && rect.y.is_finite()
        && rect.width.is_finite()
        && rect.height.is_finite()
    {
        list.push(DisplayCommand::RoundedRect {
            rect,
            radius,
            color,
        });
    }
}

/// Pushes a one-pixel hairline outline around `rect`.
fn push_outline(list: &mut DisplayList, rect: Rect, color: Color) {
    if rect.width <= 0.0 || rect.height <= 0.0 {
        return;
    }
    push_rect(list, Rect::new(rect.x, rect.y, rect.width, 1.0), 0.0, color);
    if rect.height > 1.0 {
        push_rect(
            list,
            Rect::new(rect.x, rect.bottom() - 1.0, rect.width, 1.0),
            0.0,
            color,
        );
    }
    if rect.height > 2.0 {
        push_rect(
            list,
            Rect::new(rect.x, rect.y + 1.0, 1.0, rect.height - 2.0),
            0.0,
            color,
        );
        if rect.width > 1.0 {
            push_rect(
                list,
                Rect::new(rect.right() - 1.0, rect.y + 1.0, 1.0, rect.height - 2.0),
                0.0,
                color,
            );
        }
    }
}

/// Pushes a text run unless the text is empty.
fn push_text(list: &mut DisplayList, x: f32, y: f32, text: String, color: Color, font_size: f32) {
    if !text.is_empty() && x.is_finite() && y.is_finite() {
        list.push(DisplayCommand::TextRun {
            x,
            y,
            text,
            color,
            font_size,
        });
    }
}

/// Builds the chrome display list (transparent glass, no opaque blocks).
///
/// Bar surfaces use the theme tint at the effective glass opacity;
/// the active tab and controls use a slightly raised alpha on the
/// same RGB. All commands come from [`chrome_geometry`] and
/// [`tab_rects`], so they stay finite for any viewport input.
#[must_use]
pub fn build_chrome_display_list(state: &UiState, viewport: Size) -> DisplayList {
    let mut list = DisplayList::new();
    let geometry = chrome_geometry(state, viewport);
    let theme = state.theme();

    let opacity_raw = theme.effective_opacity();
    let opacity = if opacity_raw.is_finite() {
        opacity_raw.clamp(0.0, 1.0)
    } else {
        0.85
    };
    let glass_alpha = (opacity * 255.0).round() as u8;

    let (tint_r, tint_g, tint_b) = if theme.dark {
        (18, 20, 28)
    } else {
        (245, 246, 250)
    };
    let tint = Color::from_rgba(tint_r, tint_g, tint_b, glass_alpha);
    let hairline = Color::from_rgba(tint_r, tint_g, tint_b, glass_alpha / 2);
    let raised = Color::from_rgba(tint_r, tint_g, tint_b, glass_alpha.saturating_add(45));
    let hover_fill = Color::from_rgba(
        tint_r,
        tint_g,
        tint_b,
        glass_alpha.saturating_add(90).min(235),
    );
    let hover = state.hover();
    let hovered = |hit: ChromeHit| hover == Some(hit);
    let (text_r, text_g, text_b) = if theme.dark {
        (232, 234, 242)
    } else {
        (24, 26, 32)
    };
    let text_color = Color::from_rgba(text_r, text_g, text_b, 255);
    let muted = Color::from_rgba(text_r, text_g, text_b, 170);

    // Tab bar background and bottom hairline.
    push_rect(&mut list, geometry.tab_bar, 0.0, tint);
    if geometry.vertical {
        // Fill the status-height strip below the rail so no
        // unpainted presenter background shows through.
        let below_h = geometry.status_bar.height;
        if below_h > 0.0 && geometry.tab_bar.width > 0.0 {
            push_rect(
                &mut list,
                Rect::new(
                    geometry.tab_bar.x,
                    geometry.tab_bar.bottom(),
                    geometry.tab_bar.width,
                    below_h,
                ),
                0.0,
                tint,
            );
        }
    }
    if geometry.vertical {
        if geometry.tab_bar.width >= 1.0 && geometry.tab_bar.height > 0.0 {
            let strip = Rect::new(
                geometry.tab_bar.x + geometry.tab_bar.width - 1.0,
                geometry.tab_bar.y,
                1.0,
                geometry.tab_bar.height,
            );
            push_rect(&mut list, strip, 0.0, hairline);
        }
    } else if geometry.tab_bar.height >= 1.0 && geometry.tab_bar.width > 0.0 {
        let strip = Rect::new(
            geometry.tab_bar.x,
            geometry.tab_bar.y + geometry.tab_bar.height - 1.0,
            geometry.tab_bar.width,
            1.0,
        );
        push_rect(&mut list, strip, 0.0, hairline);
    }
    let off_strip = |rect: Rect| {
        if geometry.vertical {
            rect.bottom() <= 0.0 || rect.y >= geometry.tab_bar.bottom()
        } else {
            rect.right() <= 0.0 || rect.x >= geometry.tab_bar.right()
        }
    };

    // Tabs: active fill, then title text. Rects and summaries are
    // paired by id (never positionally): offscreen tabs are
    // skipped entirely instead of painting past the strip.
    let active_id = state.active_tab_id();
    let rects = tab_rects(state, viewport);
    let strip_rects = tab_strip_rects(state, viewport);
    let next_tab_pos = strip_rects.last().map_or(0.0, |(_, rect)| {
        if geometry.vertical {
            rect.bottom()
        } else {
            rect.right()
        }
    });
    for (tab_id, rect) in &rects {
        let tab_id = *tab_id;
        let rect = *rect;
        if off_strip(rect) {
            continue;
        }
        let Some(summary) = state.tab(tab_id) else {
            continue;
        };
        if Some(tab_id) == active_id {
            list.push(browser_paint::DisplayCommand::RoundedRectRadii {
                rect,
                radii: if geometry.vertical {
                    [8.0, 0.0, 0.0, 8.0]
                } else {
                    [8.0, 8.0, 0.0, 0.0]
                },
                color: raised,
            });
        } else if hovered(ChromeHit::Tab(tab_id)) {
            push_rect(&mut list, rect, 0.0, hover_fill);
        }
        if let Some(group) = state
            .tab_group_of(tab_id)
            .and_then(|group| state.tab_group(group))
        {
            let bar = if geometry.vertical {
                Rect::new(rect.x, rect.y, 3.0, rect.height)
            } else {
                Rect::new(rect.x, rect.bottom() - 3.0, rect.width, 3.0)
            };
            push_rect(&mut list, bar, 0.0, group.paint_color());
        }
        if rect.width >= 16.0 {
            let display = if !summary.title.is_empty() && !summary.title.starts_with("http") {
                summary.title.clone()
            } else if let Some(url) = &summary.url {
                // No page title yet: show the host, not the full URL.
                url.host_str()
                    .map_or_else(|| "New Tab".to_owned(), |host| host.to_owned())
            } else {
                "New Tab".to_owned()
            };
            // Reserve the right corner for the close control when the
            // tab is wide enough to have one.
            let inset = if rect.width >= 48.0 { 32.0 } else { 16.0 };
            let text = truncate_chars(&display, char_budget(rect.width, inset));
            push_text(
                &mut list,
                rect.x + 8.0,
                rect.y + rect.height / 2.0 + 5.0,
                text,
                if Some(tab_id) == active_id {
                    text_color
                } else {
                    muted
                },
                13.0,
            );
        }
    }

    // Collapsed-group chips: group color fill + name/count.
    for (group_id, rect) in group_chip_rects(state, viewport) {
        if off_strip(rect) || rect.width < 16.0 || rect.height < 16.0 {
            continue;
        }
        let Some(group) = state.tab_group(group_id) else {
            continue;
        };
        let color = if hovered(ChromeHit::TabGroup(group_id)) {
            hover_fill
        } else {
            group.paint_color()
        };
        let label = if group.name.is_empty() {
            format!("Group ({})", state.group_len(group_id))
        } else {
            format!("{} ({})", group.name, state.group_len(group_id))
        };
        list.push(browser_paint::DisplayCommand::RoundedRectRadii {
            rect,
            radii: [6.0, 6.0, 6.0, 6.0],
            color,
        });
        let inset = if geometry.vertical { 20.0 } else { 12.0 };
        let text = truncate_chars(
            &label,
            char_budget(rect.width.min(rect.height * 4.0), inset),
        );
        push_text(
            &mut list,
            rect.x + 8.0,
            rect.y + rect.height / 2.0 + 5.0,
            text,
            text_color,
            12.0,
        );
    }

    // Drag insertion indicator: 2px accent bar at the drop index
    // (index into the full tab order; mapped through strip slots).
    if let Some(index) = state.drag_insert() {
        let accent = Color::from_rgba(theme.accent.r, theme.accent.g, theme.accent.b, 255);
        if geometry.vertical {
            let y = boundary_pos(state, &rects, &strip_rects, strip_rects.last(), index, true);
            if y >= 0.0 && y <= geometry.tab_bar.bottom() && geometry.tab_bar.width > 0.0 {
                push_rect(
                    &mut list,
                    Rect::new(geometry.tab_bar.x, y - 1.0, geometry.tab_bar.width, 2.0),
                    0.0,
                    accent,
                );
            }
        } else {
            let x = boundary_pos(
                state,
                &rects,
                &strip_rects,
                strip_rects.last(),
                index,
                false,
            );
            if x >= 0.0 && x <= geometry.tab_bar.right() && geometry.tab_bar.height > 0.0 {
                push_rect(
                    &mut list,
                    Rect::new(x - 1.0, geometry.tab_bar.y, 2.0, geometry.tab_bar.height),
                    0.0,
                    accent,
                );
            }
        }
    }

    // Per-tab close glyphs, centered in their close rects.
    for (id, rect) in &geometry.tab_close_rects {
        if off_strip(*rect) {
            continue;
        }
        let color = if Some(*id) == active_id || hovered(ChromeHit::TabClose(*id)) {
            text_color
        } else {
            muted
        };
        push_text(
            &mut list,
            rect.x + rect.width / 2.0 - 4.0,
            rect.y + rect.height / 2.0 + 5.0,
            "\u{00d7}".to_owned(),
            color,
            13.0,
        );
    }

    // New-tab "+" after the last tab, when it fits in the strip.
    let plus_fits = if geometry.vertical {
        next_tab_pos + 28.0 <= geometry.tab_bar.bottom() && geometry.tab_bar.width >= 1.0
    } else {
        geometry.tab_bar.height >= 1.0 && next_tab_pos + 28.0 <= geometry.tab_bar.right()
    };
    if plus_fits {
        push_text(
            &mut list,
            if geometry.vertical {
                geometry.tab_bar.x + geometry.tab_bar.width / 2.0 - 5.0
            } else {
                next_tab_pos + 10.0
            },
            if geometry.vertical {
                next_tab_pos + 18.0
            } else {
                geometry.tab_bar.y + geometry.tab_bar.height / 2.0 + 5.0
            },
            "+".to_owned(),
            if hovered(ChromeHit::TabBarEmpty) {
                Color::from_rgba(theme.accent.r, theme.accent.g, theme.accent.b, 255)
            } else {
                text_color
            },
            15.0,
        );
    }

    // Toolbar background and bottom hairline.
    push_rect(&mut list, geometry.toolbar, 0.0, tint);
    if geometry.toolbar.height >= 1.0 && geometry.toolbar.width > 0.0 {
        let strip = Rect::new(
            geometry.toolbar.x,
            geometry.toolbar.y + geometry.toolbar.height - 1.0,
            geometry.toolbar.width,
            1.0,
        );
        push_rect(&mut list, strip, 0.0, hairline);
    }

    // Loading progress accent directly under the toolbar.
    push_rect(
        &mut list,
        geometry.loading_bar,
        0.0,
        Color::from_rgba(theme.accent.r, theme.accent.g, theme.accent.b, 255),
    );

    // Navigation buttons.
    let buttons = [
        (geometry.back_button, "<", ChromeHit::Back),
        (geometry.forward_button, ">", ChromeHit::Forward),
        (
            geometry.reload_button,
            if state.security().loading {
                "\u{00d7}"
            } else {
                "\u{21bb}"
            },
            ChromeHit::Reload,
        ),
    ];
    for (rect, label, hit) in buttons {
        let fill = if hovered(hit) { hover_fill } else { raised };
        push_rect(&mut list, rect, rect.height / 2.0, fill);
        if rect.width >= 8.0 && rect.height >= 8.0 {
            push_text(
                &mut list,
                rect.x + rect.width / 2.0 - 4.0,
                rect.y + rect.height / 2.0 + 6.0,
                label.to_owned(),
                text_color,
                16.0,
            );
        }
    }

    // Address bar.
    let address = geometry.address_bar;
    let address_fill = if hovered(ChromeHit::AddressBar) {
        hover_fill
    } else {
        raised
    };
    push_rect(&mut list, address, address.height / 2.0, address_fill);
    if state.focus() == ChromeFocus::AddressBar && address.width > 0.0 && address.height > 0.0 {
        list.push(browser_paint::DisplayCommand::BorderSides {
            rect: address,
            widths: [1.5; 4],
            colors: [Color::from_rgba(theme.accent.r, theme.accent.g, theme.accent.b, 220); 4],
            radii: [address.height / 2.0; 4],
        });
    }
    if address.width > 0.0 && address.height > 0.0 {
        let (display, color) = if !state.address_bar_text().is_empty() {
            (state.address_bar_text().to_owned(), text_color)
        } else if let Some(url) = state.active_tab().and_then(|tab| tab.url.as_ref()) {
            (url.to_string(), text_color)
        } else {
            ("Search or enter address".to_owned(), muted)
        };
        let text = truncate_chars(&display, char_budget(address.width, 24.0));
        push_text(
            &mut list,
            address.x + 12.0,
            address.y + address.height / 2.0 + 5.0,
            text,
            color,
            14.0,
        );
    }

    // Security/privacy cluster: TLS status, blocker toggle, private badge.
    let security = state.security();
    let daily = state.daily();
    let secure_text_color = if theme.dark {
        Color::from_rgba(134, 239, 172, 255)
    } else {
        Color::from_rgba(21, 128, 61, 255)
    };
    let insecure_text_color = if theme.dark {
        Color::from_rgba(252, 165, 165, 255)
    } else {
        Color::from_rgba(185, 28, 28, 255)
    };
    let private_text_color = if theme.dark {
        Color::from_rgba(221, 214, 254, 255)
    } else {
        Color::from_rgba(76, 29, 149, 255)
    };
    let accent_fill = Color::from_rgba(theme.accent.r, theme.accent.g, theme.accent.b, 190);
    let accent_text = if theme.dark {
        Color::from_rgba(10, 14, 22, 255)
    } else {
        Color::from_rgba(255, 255, 255, 255)
    };
    // Translucent fills only: the glass stays see-through and no blur
    // or opaque panel is drawn.
    let overlay_fill = Color::from_rgba(tint_r, tint_g, tint_b, glass_alpha.min(200));
    let control_fill = Color::from_rgba(
        tint_r,
        tint_g,
        tint_b,
        glass_alpha.saturating_add(24).min(210),
    );

    let status_chip = geometry.security_status;
    if status_chip.width > 0.0 && status_chip.height > 0.0 {
        push_rect(
            &mut list,
            status_chip,
            status_chip.height / 2.0,
            control_fill,
        );
        let (label, color) = if security.tls_secure {
            ("Secure", secure_text_color)
        } else {
            ("Not secure", insecure_text_color)
        };
        let center_y = status_chip.y + status_chip.height / 2.0;
        // Minimal padlock: filled shackle over a rounded body.
        let lock_width = if status_chip.width >= 24.0 { 14.0 } else { 0.0 };
        if lock_width > 0.0 {
            push_rect(
                &mut list,
                Rect::new(status_chip.x + 9.0, center_y - 5.0, 4.0, 5.0),
                2.0,
                color,
            );
            push_rect(
                &mut list,
                Rect::new(status_chip.x + 7.0, center_y - 1.0, 8.0, 6.0),
                2.0,
                color,
            );
        }
        let text_x = status_chip.x + 7.0 + lock_width;
        let budget = char_budget(status_chip.width, text_x - status_chip.x + 4.0);
        push_text(
            &mut list,
            text_x,
            center_y + 4.0,
            truncate_chars(label, budget),
            color,
            11.0,
        );
    }

    let blocker = geometry.blocker_toggle;
    if blocker.width > 0.0 && blocker.height > 0.0 {
        let fill = if security.blocker_enabled {
            accent_fill
        } else {
            control_fill
        };
        let color = if security.blocker_enabled {
            accent_text
        } else {
            text_color
        };
        push_rect(&mut list, blocker, blocker.height / 2.0, fill);
        push_text(
            &mut list,
            blocker.x + 7.0,
            blocker.y + blocker.height / 2.0 + 4.0,
            "Block".to_owned(),
            color,
            11.0,
        );
    }

    let badge = geometry.private_badge;
    if security.private && badge.width > 0.0 && badge.height > 0.0 {
        let fill = Color::from_rgba(theme.accent.r, theme.accent.g, theme.accent.b, 110);
        push_rect(&mut list, badge, badge.height / 2.0, fill);
        push_text(
            &mut list,
            badge.x + 8.0,
            badge.y + badge.height / 2.0 + 4.0,
            "Private".to_owned(),
            private_text_color,
            11.0,
        );
    }

    // Daily-driver overlays: bookmark bar, history drawer, find bar,
    // omnibox suggestions, TLS popover, reader toggle. Fills stay
    // translucent with hairline outlines; no blur or opaque panels.
    let bookmark = geometry.bookmark_bar;
    if bookmark.width > 0.0 && bookmark.height > 0.0 {
        push_rect(&mut list, bookmark, 0.0, overlay_fill);
        push_outline(&mut list, bookmark, hairline);
        push_text(
            &mut list,
            bookmark.x + 12.0,
            bookmark.y + 18.0,
            "Bookmarks".to_owned(),
            text_color,
            12.0,
        );
        for (index, (title, url)) in state
            .daily()
            .bookmark_rows
            .iter()
            .take(MAX_BOOKMARK_ROWS)
            .enumerate()
        {
            let row_y = bookmark.y + BOOKMARK_BAR_HEIGHT + index as f32 * BOOKMARK_ROW_HEIGHT;
            if row_y + BOOKMARK_ROW_HEIGHT > bookmark.bottom() {
                break;
            }
            let label = if title.is_empty() {
                url.clone()
            } else {
                format!("{title} - {url}")
            };
            push_text(
                &mut list,
                bookmark.x + 12.0,
                row_y + 17.0,
                truncate_chars(&label, char_budget(bookmark.width, 40.0)),
                text_color,
                12.0,
            );
        }
        let close = geometry.bookmark_close;
        if close.width > 0.0 && close.height > 0.0 {
            push_rect(&mut list, close, close.height / 2.0, control_fill);
            push_text(
                &mut list,
                close.x + 7.0,
                close.y + 14.0,
                "x".to_owned(),
                text_color,
                11.0,
            );
        }
    }

    let drawer = geometry.history_drawer;
    if drawer.width > 0.0 && drawer.height > 0.0 {
        push_rect(&mut list, drawer, 0.0, overlay_fill);
        push_outline(&mut list, drawer, hairline);
        push_text(
            &mut list,
            drawer.x + 12.0,
            drawer.y + 22.0,
            "History".to_owned(),
            text_color,
            13.0,
        );
        push_text(
            &mut list,
            drawer.x + 12.0,
            drawer.y + 40.0,
            "Ctrl+H to close".to_owned(),
            muted,
            11.0,
        );
        for (index, (title, url)) in state.daily().history_rows.iter().enumerate() {
            let row_y = drawer.y + HISTORY_ROWS_TOP + index as f32 * HISTORY_ROW_HEIGHT;
            if row_y + HISTORY_ROW_HEIGHT > drawer.bottom() {
                break;
            }
            let label = if title.is_empty() {
                url.clone()
            } else {
                format!("{title} - {url}")
            };
            push_text(
                &mut list,
                drawer.x + 12.0,
                row_y + 17.0,
                truncate_chars(&label, char_budget(drawer.width, 24.0)),
                text_color,
                12.0,
            );
        }
        let close = geometry.history_close;
        if close.width > 0.0 && close.height > 0.0 {
            push_rect(&mut list, close, close.height / 2.0, control_fill);
            push_text(
                &mut list,
                close.x + 7.0,
                close.y + 14.0,
                "x".to_owned(),
                text_color,
                11.0,
            );
        }
    }

    let find = geometry.find_bar;
    if find.width > 0.0 && find.height > 0.0 {
        push_rect(&mut list, find, 8.0, overlay_fill);
        push_outline(&mut list, find, hairline);
        let find_state = &daily.find;
        let query_display = if find_state.query.is_empty() {
            "Find in page".to_owned()
        } else {
            find_state.query.clone()
        };
        let query_color = if find_state.query.is_empty() {
            muted
        } else {
            text_color
        };
        let counter = if find_state.matches == 0 {
            "0/0".to_owned()
        } else {
            format!(
                "{}/{}",
                find_state.active.saturating_add(1),
                find_state.matches
            )
        };
        let buttons_left = if geometry.find_previous.width > 0.0 {
            geometry.find_previous.x
        } else {
            find.right() - 8.0
        };
        let counter_width = counter.chars().count() as f32 * 6.0;
        let counter_x = (buttons_left - 8.0 - counter_width).max(find.x + 8.0);
        let query_budget = char_budget(counter_x - (find.x + 10.0), 0.0);
        push_text(
            &mut list,
            find.x + 10.0,
            find.y + find.height / 2.0 + 4.0,
            truncate_chars(&query_display, query_budget),
            query_color,
            12.0,
        );
        push_text(
            &mut list,
            counter_x,
            find.y + find.height / 2.0 + 4.0,
            counter,
            muted,
            11.0,
        );
        for (rect, label) in [
            (geometry.find_previous, "<"),
            (geometry.find_next, ">"),
            (geometry.find_close, "x"),
        ] {
            if rect.width > 0.0 && rect.height > 0.0 {
                push_rect(&mut list, rect, rect.height / 2.0, control_fill);
                push_text(
                    &mut list,
                    rect.x + 7.0,
                    rect.y + rect.height / 2.0 + 4.0,
                    label.to_owned(),
                    text_color,
                    12.0,
                );
            }
        }
    }

    let suggestions = geometry.omnibox_suggestions;
    if suggestions.width > 0.0 && suggestions.height > 0.0 {
        push_rect(&mut list, suggestions, 8.0, overlay_fill);
        push_outline(&mut list, suggestions, hairline);
        let rows = (((suggestions.height - 4.0).max(0.0) / SUGGESTION_ROW_HEIGHT) as usize)
            .min(daily.omnibox_suggestions.len())
            .min(MAX_SUGGESTION_ROWS);
        for (index, suggestion) in daily.omnibox_suggestions.iter().take(rows).enumerate() {
            let row_y = suggestions.y + 2.0 + index as f32 * SUGGESTION_ROW_HEIGHT;
            push_text(
                &mut list,
                suggestions.x + 10.0,
                row_y + 17.0,
                truncate_chars(suggestion, char_budget(suggestions.width, 20.0)),
                text_color,
                12.0,
            );
            if index + 1 < rows {
                let separator = Rect::new(
                    suggestions.x + 8.0,
                    row_y + SUGGESTION_ROW_HEIGHT,
                    (suggestions.width - 16.0).max(0.0),
                    1.0,
                );
                push_rect(&mut list, separator, 0.0, hairline);
            }
        }
    }

    if let Some(info) = &daily.tls_info {
        let popover = geometry.tls_popover;
        if popover.width > 0.0 && popover.height > 0.0 {
            push_rect(&mut list, popover, 8.0, overlay_fill);
            push_outline(&mut list, popover, hairline);
            push_text(
                &mut list,
                popover.x + 10.0,
                popover.y + 16.0,
                truncate_chars(info, char_budget(popover.width, 20.0)),
                text_color,
                11.0,
            );
        }
    }

    let reader = geometry.reader_toggle;
    if reader.width > 0.0 && reader.height > 0.0 {
        let fill = if daily.reader_mode {
            accent_fill
        } else {
            control_fill
        };
        let color = if daily.reader_mode {
            accent_text
        } else {
            text_color
        };
        push_rect(&mut list, reader, reader.height / 2.0, fill);
        push_text(
            &mut list,
            reader.x + 8.0,
            reader.y + reader.height / 2.0 + 4.0,
            "Aa".to_owned(),
            color,
            12.0,
        );
    }

    // Mini DevTools drawer: hairline glass, tab row, then the active
    // panel's bounded lines. Network rows are sanitized before they
    // reach the display list.
    let devtools = geometry.devtools_drawer;
    if devtools.width > 0.0 && devtools.height > 0.0 {
        push_rect(&mut list, devtools, 0.0, overlay_fill);
        push_outline(&mut list, devtools, hairline);
        let tab_colors = |tab: DevToolsTab| {
            if daily.devtools_tab == tab {
                (accent_fill, accent_text)
            } else {
                (control_fill, text_color)
            }
        };
        for (rect, tab, label) in [
            (
                geometry.devtools_elements_tab,
                DevToolsTab::Elements,
                "Elements",
            ),
            (
                geometry.devtools_console_tab,
                DevToolsTab::Console,
                "Console",
            ),
            (
                geometry.devtools_network_tab,
                DevToolsTab::Network,
                "Network",
            ),
        ] {
            if rect.width > 0.0 && rect.height > 0.0 {
                let (fill, color) = tab_colors(tab);
                push_rect(&mut list, rect, 4.0, fill);
                push_text(
                    &mut list,
                    rect.x + 6.0,
                    rect.y + rect.height / 2.0 + 4.0,
                    truncate_chars(label, char_budget(rect.width, 12.0)),
                    color,
                    11.0,
                );
            }
        }
        let close = geometry.devtools_close;
        if close.width > 0.0 && close.height > 0.0 {
            push_rect(&mut list, close, close.height / 2.0, control_fill);
            push_text(
                &mut list,
                close.x + 7.0,
                close.y + close.height / 2.0 + 4.0,
                "x".to_owned(),
                text_color,
                11.0,
            );
        }

        let content_top = devtools.y + DEVTOOLS_HEADER_HEIGHT;
        let capacity =
            (((devtools.bottom() - content_top - 4.0).max(0.0)) / DEVTOOLS_LINE_HEIGHT) as usize;
        let text_x = devtools.x + 10.0;
        let budget = char_budget(devtools.width, 20.0);
        let mut row = 0usize;
        match daily.devtools_tab {
            DevToolsTab::Elements => {
                let reserve = if daily.devtools_node.is_some() { 1 } else { 0 }
                    + if daily.devtools_style.is_some() { 1 } else { 0 };
                let rows = capacity.saturating_sub(reserve);
                for line in daily.devtools_dom.iter().take(rows) {
                    let selected = daily
                        .devtools_node
                        .is_some_and(|node| devtools_node_id(line) == Some(node));
                    if selected {
                        push_rect(
                            &mut list,
                            Rect::new(
                                devtools.x + 4.0,
                                content_top + row as f32 * DEVTOOLS_LINE_HEIGHT,
                                (devtools.width - 8.0).max(0.0),
                                DEVTOOLS_LINE_HEIGHT,
                            ),
                            2.0,
                            accent_fill,
                        );
                    }
                    push_text(
                        &mut list,
                        text_x,
                        content_top + row as f32 * DEVTOOLS_LINE_HEIGHT + 10.0,
                        truncate_chars(line, budget),
                        if selected { accent_text } else { muted },
                        10.0,
                    );
                    row += 1;
                }
                if let Some(node) = daily.devtools_node {
                    if row < capacity {
                        push_text(
                            &mut list,
                            text_x,
                            content_top + row as f32 * DEVTOOLS_LINE_HEIGHT + 10.0,
                            truncate_chars(&format!("selected node #{}", node.get()), budget),
                            text_color,
                            10.0,
                        );
                        row += 1;
                    }
                }
                if let Some(style) = &daily.devtools_style {
                    if row < capacity {
                        push_text(
                            &mut list,
                            text_x,
                            content_top + row as f32 * DEVTOOLS_LINE_HEIGHT + 10.0,
                            truncate_chars(style, budget),
                            muted,
                            10.0,
                        );
                    }
                }
            }
            DevToolsTab::Console => {
                for line in daily.devtools_console.iter().take(capacity) {
                    push_text(
                        &mut list,
                        text_x,
                        content_top + row as f32 * DEVTOOLS_LINE_HEIGHT + 10.0,
                        truncate_chars(line, budget),
                        text_color,
                        10.0,
                    );
                    row += 1;
                }
            }
            DevToolsTab::Network => {
                for line in daily.devtools_network.iter().take(capacity) {
                    let (display, redacted) = sanitize_network_line(line);
                    push_text(
                        &mut list,
                        text_x,
                        content_top + row as f32 * DEVTOOLS_LINE_HEIGHT + 10.0,
                        truncate_chars(&display, budget),
                        if redacted { insecure_text_color } else { muted },
                        10.0,
                    );
                    row += 1;
                }
            }
        }
    }

    // Tab-crashed fallback: message plus a reload control.
    if security.tab_crashed && geometry.crash_panel.width > 0.0 {
        let panel = geometry.crash_panel;
        push_rect(&mut list, panel, 12.0, overlay_fill);
        push_text(
            &mut list,
            panel.x + 16.0,
            panel.y + 28.0,
            "Tab crashed - Reload".to_owned(),
            text_color,
            14.0,
        );
        let reload = geometry.crash_reload;
        if reload.width > 0.0 && reload.height > 0.0 {
            push_rect(&mut list, reload, reload.height / 2.0, accent_fill);
            push_text(
                &mut list,
                reload.x + 12.0,
                reload.y + reload.height / 2.0 + 4.0,
                "Reload".to_owned(),
                accent_text,
                12.0,
            );
        }
    }

    // Load-error fallback: title, truncated message, reload control.
    if let Some(message) = &security.load_error {
        if geometry.error_panel.width > 0.0 && geometry.error_panel.height > 0.0 {
            let panel = geometry.error_panel;
            push_rect(&mut list, panel, 12.0, overlay_fill);
            push_text(
                &mut list,
                panel.x + 16.0,
                panel.y + 28.0,
                "Page failed to load".to_owned(),
                text_color,
                14.0,
            );
            let budget = char_budget(panel.width, 32.0);
            push_text(
                &mut list,
                panel.x + 16.0,
                panel.y + 48.0,
                truncate_chars(message, budget),
                muted,
                12.0,
            );
            let reload = geometry.error_reload;
            if reload.width > 0.0 && reload.height > 0.0 {
                push_rect(&mut list, reload, reload.height / 2.0, accent_fill);
                push_text(
                    &mut list,
                    reload.x + 12.0,
                    reload.y + reload.height / 2.0 + 4.0,
                    "Reload".to_owned(),
                    accent_text,
                    12.0,
                );
            }
        }
    }

    // Permission prompt: minimal glass panel with Allow/Deny.
    if let Some(kind) = security.permission {
        if geometry.permission_panel.width > 0.0 {
            let panel = geometry.permission_panel;
            push_rect(&mut list, panel, 12.0, overlay_fill);
            push_text(
                &mut list,
                panel.x + 16.0,
                panel.y + 26.0,
                permission_label(kind).to_owned(),
                text_color,
                13.0,
            );

            let allow = geometry.permission_allow;
            if allow.width > 0.0 && allow.height > 0.0 {
                push_rect(&mut list, allow, allow.height / 2.0, accent_fill);
                push_text(
                    &mut list,
                    allow.x + 10.0,
                    allow.y + allow.height / 2.0 + 4.0,
                    "Allow".to_owned(),
                    accent_text,
                    12.0,
                );
            }

            let deny = geometry.permission_deny;
            if deny.width > 0.0 && deny.height > 0.0 {
                push_rect(&mut list, deny, deny.height / 2.0, control_fill);
                push_text(
                    &mut list,
                    deny.x + 10.0,
                    deny.y + deny.height / 2.0 + 4.0,
                    "Deny".to_owned(),
                    text_color,
                    12.0,
                );
            }
        }
    }

    // Status bar: background fill, top hairline, and status text.
    let status = geometry.status_bar;
    if status.height > 0.0 && status.width > 0.0 {
        push_rect(&mut list, status, 0.0, tint);
    }
    if status.height >= 1.0 && status.width > 0.0 {
        let strip = Rect::new(status.x, status.y, status.width, 1.0);
        push_rect(&mut list, strip, 0.0, hairline);
    }
    if status.height > 0.0 && status.width > 0.0 {
        let mut right = status.right() - 8.0;
        if daily.zoom_percent != 100 {
            let zoom = daily.zoom_percent;
            let label = format!("{zoom}%");
            let width = label.chars().count() as f32 * 6.0;
            right -= width;
            push_text(&mut list, right, status.y + 15.0, label, muted, 11.0);
            right -= 10.0;
        }
        if let Some(download) = &daily.download_status {
            let budget = ((right - 8.0).max(0.0) / 6.0) as usize;
            let text = truncate_chars(download, budget);
            if !text.is_empty() {
                let width = text.chars().count() as f32 * 6.0;
                right -= width;
                push_text(&mut list, right, status.y + 15.0, text, muted, 11.0);
                right -= 10.0;
            }
        }
        let text = if let Some(tab) = state.active_tab() {
            if tab.loading || security.loading {
                "Loading\u{2026}".to_owned()
            } else if let Some(url) = &tab.url {
                url.to_string()
            } else {
                String::new()
            }
        } else {
            String::new()
        };
        let budget = char_budget((right - 8.0).max(0.0), 0.0);
        push_text(
            &mut list,
            8.0,
            status.y + 15.0,
            truncate_chars(&text, budget),
            muted,
            11.0,
        );
    }

    list
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ChromeTheme, TabSummary};

    fn state_with_one_tab(theme: ChromeTheme) -> (UiState, TabId) {
        let mut state = UiState::new();
        state.set_theme(theme);
        let id = state.open_tab(None);
        (state, id)
    }

    fn first_rect_color(list: &DisplayList) -> Option<Color> {
        for command in list.commands() {
            if let DisplayCommand::RoundedRect { color, .. } = command {
                return Some(*color);
            }
        }
        None
    }

    fn has_text_color(list: &DisplayList, wanted: Color) -> bool {
        list.commands().iter().any(|command| match command {
            DisplayCommand::TextRun { color, .. } => *color == wanted,
            _ => false,
        })
    }

    fn rect_center(rect: Rect) -> (f32, f32) {
        (rect.x + rect.width / 2.0, rect.y + rect.height / 2.0)
    }

    fn has_text(list: &DisplayList, wanted: &str) -> bool {
        list.commands().iter().any(|command| match command {
            DisplayCommand::TextRun { text, .. } => text.as_str() == wanted,
            _ => false,
        })
    }

    fn rect_color(list: &DisplayList, wanted: Rect) -> Option<Color> {
        list.commands().iter().find_map(|command| match command {
            DisplayCommand::RoundedRect { rect, color, .. } if *rect == wanted => Some(*color),
            _ => None,
        })
    }

    #[test]
    fn glass_alpha_matches_custom_theme() {
        let theme = ChromeTheme {
            glass_opacity: 0.5,
            ..ChromeTheme::default()
        };
        let (state, _id) = state_with_one_tab(theme);
        let list = build_chrome_display_list(&state, Size::new(800.0, 600.0));
        // 0.5 * 255 rounded is 128; dark tint RGB is (18, 20, 28).
        assert_eq!(
            first_rect_color(&list),
            Some(Color::from_rgba(18, 20, 28, 128))
        );
    }

    #[test]
    fn vertical_rail_geometry_hit_and_page_rect() {
        let mut state = UiState::new();
        let a = state.open_tab(None);
        let b = state.open_tab(None);
        state.activate_tab(a).expect("activate a");
        state.set_tab_title(a, "Alpha".to_owned());
        state.set_tab_title(b, "Beta".to_owned());
        state.set_vertical_tabs(true);
        let viewport = Size::new(800.0, 600.0);
        let geometry = chrome_geometry(&state, viewport);
        // Rail at left (preferred 232 within clamp), toolbar/page right.
        assert_eq!(geometry.tab_bar.x, 0.0);
        assert_eq!(geometry.tab_bar.width, 232.0);
        assert_eq!(geometry.tab_bar.bottom(), 580.0);
        assert_eq!(geometry.toolbar.x, 232.0);
        assert_eq!(geometry.toolbar.y, 0.0);
        assert_eq!(geometry.page_rect.x, 232.0);
        assert_eq!(geometry.page_rect.y, 52.0);
        assert_eq!(geometry.page_rect.width, 568.0);
        assert_eq!(geometry.page_rect.height, 600.0 - 52.0 - 20.0);
        assert!(geometry.address_bar.x >= 232.0);

        let rects = tab_rects(&state, viewport);
        assert_eq!(rects.len(), 2);
        assert_eq!(rects[0].1.x, 0.0);
        assert_eq!(rects[0].1.width, 232.0);
        assert!(rects[1].1.y > rects[0].1.y, "vertical order runs down");

        // Hit parity: centers hit their tab; close rect inside tab.
        for (id, rect) in &rects {
            let (cx, _cy) = rect_center(*rect);
            assert_eq!(
                hit_test_chrome(&state, viewport, cx, 20.0),
                Some(ChromeHit::Tab(a))
            );
            let (cx, cy) = rect_center(*rect);
            assert_eq!(
                hit_test_chrome(&state, viewport, cx, cy),
                Some(ChromeHit::Tab(*id))
            );
        }
        for (id, rect) in &geometry.tab_close_rects {
            let tab = rects.iter().find(|(tid, _)| tid == id).map(|(_, r)| *r);
            assert!(tab.is_some_and(|t| {
                rect.x >= t.x
                    && rect.right() <= t.right()
                    && rect.y >= t.y
                    && rect.bottom() <= t.bottom()
            }));
        }
        // Rail empty area is TabBarEmpty; page area is Page.
        let last_bottom = rects.last().map_or(0.0, |(_, r)| r.bottom());
        assert_eq!(
            hit_test_chrome(&state, viewport, 100.0, last_bottom + 40.0),
            Some(ChromeHit::TabBarEmpty)
        );
        assert_eq!(
            hit_test_chrome(&state, viewport, 400.0, 300.0),
            Some(ChromeHit::Page)
        );
        // Paint includes titles in vertical mode.
        let list = build_chrome_display_list(&state, viewport);
        assert!(has_text(&list, "Alpha"));
        assert!(has_text(&list, "Beta"));
    }

    #[test]
    fn vertical_overflow_reveals_active_and_collapses_narrow() {
        let mut state = UiState::new();
        let mut ids = Vec::new();
        for _ in 0..20 {
            ids.push(state.open_tab(None));
        }
        state.set_vertical_tabs(true);
        let viewport = Size::new(800.0, 600.0);
        reveal_active_tab(&mut state, viewport);
        let rects = tab_rects(&state, viewport);
        let active = *ids.last().expect("last");
        let active_rect = rects
            .iter()
            .find(|(id, _)| *id == active)
            .map(|(_, rect)| *rect)
            .expect("active rect");
        assert!(
            active_rect.y >= 0.0 && active_rect.bottom() <= 580.5,
            "active row visible: {active_rect:?}"
        );
        let (cx, cy) = rect_center(active_rect);
        assert_eq!(
            hit_test_chrome(&state, viewport, cx, cy),
            Some(ChromeHit::Tab(active))
        );

        // Narrow window: icon rail.
        assert!(vertical_collapsed(&state, Size::new(600.0, 600.0)));
        assert!(!vertical_collapsed(&state, viewport));
        let narrow = Size::new(600.0, 600.0);
        let geometry = chrome_geometry(&state, narrow);
        assert_eq!(geometry.tab_bar.width, VERTICAL_COLLAPSED_WIDTH);
        assert_eq!(geometry.page_rect.x, VERTICAL_COLLAPSED_WIDTH);
    }

    #[test]
    fn collapsed_group_shows_chip_and_hides_members() {
        let mut state = UiState::new();
        let a = state.open_tab(None);
        let b = state.open_tab(None);
        let c = state.open_tab(None);
        state.set_tab_title(b, "HiddenTitle".to_owned());
        let group = state.create_tab_group("Work".to_owned(), browser_core::GroupColor::Blue);
        assert!(state.assign_tab_to_group(b, Some(group)).is_ok());
        assert!(state.assign_tab_to_group(c, Some(group)).is_ok());
        assert!(state.set_tab_group_collapsed(group, true).is_ok());
        let viewport = Size::new(800.0, 600.0);

        let rects = tab_rects(&state, viewport);
        assert_eq!(rects.len(), 1, "only the ungrouped tab renders");
        assert_eq!(rects[0].0, a);
        let chips = group_chip_rects(&state, viewport);
        assert_eq!(chips.len(), 1);
        assert_eq!(chips[0].0, group);
        let (cx, cy) = rect_center(chips[0].1);
        assert_eq!(
            hit_test_chrome(&state, viewport, cx, cy),
            Some(ChromeHit::TabGroup(group))
        );
        let list = build_chrome_display_list(&state, viewport);
        assert!(!has_text(&list, "HiddenTitle"));
        assert!(list.commands().iter().any(|command| match command {
            DisplayCommand::TextRun { text, .. } => text.contains("Work"),
            _ => false,
        }));

        // Vertical mode: same hiding, chip in the rail.
        state.set_vertical_tabs(true);
        assert_eq!(tab_rects(&state, viewport).len(), 1);
        assert_eq!(group_chip_rects(&state, viewport).len(), 1);
    }

    #[test]
    fn tab_strip_overflow_reveals_active_and_stays_hittable() {
        let mut state = UiState::new();
        let mut ids = Vec::new();
        for _ in 0..20 {
            ids.push(state.open_tab(None));
        }
        let viewport = Size::new(480.0, 600.0);

        // Active (last) tab reveals into the viewport.
        reveal_active_tab(&mut state, viewport);
        let rects = tab_rects(&state, viewport);
        assert_eq!(rects.len(), 20);
        for (_, rect) in &rects {
            assert!(rect.width.is_finite() && rect.height.is_finite());
            assert!(rect.width >= 48.0 && rect.height > 0.0);
        }
        let active = *ids.last().expect("last tab");
        let active_rect = rects
            .iter()
            .find(|(id, _)| *id == active)
            .map(|(_, rect)| *rect)
            .expect("active rect");
        assert!(
            active_rect.x >= 0.0 && active_rect.right() <= viewport.width + 0.5,
            "active tab must be visible: {active_rect:?}"
        );
        // Left-of-center hits the tab body (center may land on the
        // close rect, which correctly wins there).
        let cx = active_rect.x + active_rect.width / 4.0;
        let cy = active_rect.y + active_rect.height / 2.0;
        assert_eq!(
            hit_test_chrome(&state, viewport, cx, cy),
            Some(ChromeHit::Tab(active))
        );

        // Extreme preferred scroll clamps; revealing the first tab
        // brings it back to the left edge.
        state.set_tab_scroll(1.0e9);
        assert!(state.activate_tab(ids[0]).is_ok());
        reveal_active_tab(&mut state, viewport);
        let first_rect = tab_rects(&state, viewport)[0].1;
        assert!(
            first_rect.x <= 0.5 && first_rect.x >= -first_rect.width,
            "first tab revealed at left: {first_rect:?}"
        );
        assert_eq!(state.tab_scroll(), 0.0);
    }

    #[test]
    fn hit_tests_at_800x600() {
        let (state, tab_id) = state_with_one_tab(ChromeTheme::default());
        let viewport = Size::new(800.0, 600.0);
        let geometry = chrome_geometry(&state, viewport);

        let center = |rect: Rect| (rect.x + rect.width / 2.0, rect.y + rect.height / 2.0);
        let (ax, ay) = center(geometry.address_bar);
        assert_eq!(
            hit_test_chrome(&state, viewport, ax, ay),
            Some(ChromeHit::AddressBar)
        );

        let (bx, by) = center(geometry.back_button);
        assert_eq!(
            hit_test_chrome(&state, viewport, bx, by),
            Some(ChromeHit::Back)
        );

        let tabs = tab_rects(&state, viewport);
        assert_eq!(tabs.len(), 1);
        if let Some((found_id, rect)) = tabs.first() {
            let (tx, ty) = center(*rect);
            assert_eq!(*found_id, tab_id);
            assert_eq!(
                hit_test_chrome(&state, viewport, tx, ty),
                Some(ChromeHit::Tab(tab_id))
            );
        }

        assert_eq!(
            hit_test_chrome(&state, viewport, 400.0, 300.0),
            Some(ChromeHit::Page)
        );
        assert_eq!(hit_test_chrome(&state, viewport, 900.0, 10.0), None);
        assert_eq!(hit_test_chrome(&state, viewport, f32::NAN, 10.0), None);
    }

    #[test]
    fn light_theme_text_color_differs() {
        let (dark_state, _dark_id) = state_with_one_tab(ChromeTheme::default());
        let (light_state, _light_id) = state_with_one_tab(ChromeTheme::light());
        let viewport = Size::new(800.0, 600.0);
        let dark_list = build_chrome_display_list(&dark_state, viewport);
        let light_list = build_chrome_display_list(&light_state, viewport);
        let dark_text = Color::from_rgba(232, 234, 242, 255);
        let light_text = Color::from_rgba(24, 26, 32, 255);
        assert!(has_text_color(&dark_list, dark_text));
        assert!(has_text_color(&light_list, light_text));
        assert!(!has_text_color(&light_list, dark_text));
    }

    #[test]
    fn zero_viewport_stays_finite_and_misses() {
        let (state, _id) = state_with_one_tab(ChromeTheme::default());
        let viewport = Size::new(0.0, 0.0);
        let list = build_chrome_display_list(&state, viewport);
        for command in list.commands() {
            if let DisplayCommand::RoundedRect { rect, .. } = command {
                assert!(rect.x.is_finite());
                assert!(rect.y.is_finite());
                assert!(rect.width.is_finite());
                assert!(rect.height.is_finite());
            }
        }
        assert_eq!(hit_test_chrome(&state, viewport, 0.0, 0.0), None);
        assert_eq!(hit_test_chrome(&state, viewport, 10.0, 10.0), None);
    }

    #[test]
    fn long_tab_title_is_truncated() {
        let mut state = UiState::new();
        let id = TabId::new(7);
        state.add_tab(TabSummary {
            id,
            title: "a very long tab title that will not fit".to_owned(),
            url: None,
            loading: false,
            favicon: None,
            crashed: false,
            load_error: None,
        });
        let list = build_chrome_display_list(&state, Size::new(120.0, 600.0));
        let has_ellipsis = list.commands().iter().any(|command| match command {
            DisplayCommand::TextRun { text, .. } => text.ends_with('\u{2026}'),
            _ => false,
        });
        assert!(has_ellipsis);
    }

    #[test]
    fn privacy_indicators_render_and_hit() {
        let (mut state, _id) = state_with_one_tab(ChromeTheme::default());
        {
            let security = state.security_mut();
            security.private = true;
            security.blocker_enabled = true;
            security.tls_secure = true;
        }
        let viewport = Size::new(800.0, 600.0);
        let geometry = chrome_geometry(&state, viewport);
        assert!(geometry.private_badge.width > 0.0);
        assert!(geometry.blocker_toggle.width > 0.0);
        assert!(geometry.security_status.width > 0.0);

        let (px, py) = rect_center(geometry.private_badge);
        assert_eq!(
            hit_test_chrome(&state, viewport, px, py),
            Some(ChromeHit::PrivateBadge)
        );
        let (bx, by) = rect_center(geometry.blocker_toggle);
        assert_eq!(
            hit_test_chrome(&state, viewport, bx, by),
            Some(ChromeHit::BlockerToggle)
        );
        let (sx, sy) = rect_center(geometry.security_status);
        assert_eq!(
            hit_test_chrome(&state, viewport, sx, sy),
            Some(ChromeHit::SecurityStatus)
        );

        let list = build_chrome_display_list(&state, viewport);
        assert!(has_text(&list, "Private"));
        assert!(has_text(&list, "Block"));
        assert!(has_text(&list, "Secure"));
    }

    #[test]
    fn tls_status_text_switches_when_insecure() {
        let (mut state, _id) = state_with_one_tab(ChromeTheme::default());
        let viewport = Size::new(800.0, 600.0);
        state.security_mut().tls_secure = false;
        let list = build_chrome_display_list(&state, viewport);
        assert!(has_text(&list, "Not secure"));
        assert!(!has_text(&list, "Secure"));
    }

    #[test]
    fn blocker_indicator_reflects_enabled_state() {
        let (mut state, _id) = state_with_one_tab(ChromeTheme::default());
        let viewport = Size::new(800.0, 600.0);
        let geometry = chrome_geometry(&state, viewport);
        let disabled = rect_color(
            &build_chrome_display_list(&state, viewport),
            geometry.blocker_toggle,
        );
        state.security_mut().blocker_enabled = true;
        let enabled = rect_color(
            &build_chrome_display_list(&state, viewport),
            geometry.blocker_toggle,
        );
        assert!(disabled.is_some());
        assert!(enabled.is_some());
        assert_ne!(disabled, enabled);
    }

    #[test]
    fn permission_prompt_renders_and_hits() {
        let (mut state, _id) = state_with_one_tab(ChromeTheme::default());
        state.security_mut().permission = Some(PermissionKind::Download);
        let viewport = Size::new(800.0, 600.0);
        let geometry = chrome_geometry(&state, viewport);
        assert!(geometry.permission_panel.width > 0.0);
        assert!(geometry.permission_allow.width > 0.0);
        assert!(geometry.permission_deny.width > 0.0);

        let (ax, ay) = rect_center(geometry.permission_allow);
        assert_eq!(
            hit_test_chrome(&state, viewport, ax, ay),
            Some(ChromeHit::PermissionAllow)
        );
        let (dx, dy) = rect_center(geometry.permission_deny);
        assert_eq!(
            hit_test_chrome(&state, viewport, dx, dy),
            Some(ChromeHit::PermissionDeny)
        );
        assert_eq!(
            hit_test_chrome(
                &state,
                viewport,
                geometry.permission_panel.x + geometry.permission_panel.width / 2.0,
                geometry.permission_panel.y + 8.0
            ),
            Some(ChromeHit::PermissionPanel)
        );

        let list = build_chrome_display_list(&state, viewport);
        assert!(has_text(&list, "Allow download?"));
        assert!(has_text(&list, "Allow"));
        assert!(has_text(&list, "Deny"));
    }

    #[test]
    fn crashed_tab_fallback_renders_and_hits() {
        let (mut state, _id) = state_with_one_tab(ChromeTheme::default());
        state.security_mut().tab_crashed = true;
        let viewport = Size::new(800.0, 600.0);
        let geometry = chrome_geometry(&state, viewport);
        assert!(geometry.crash_panel.width > 0.0);
        assert!(geometry.crash_reload.width > 0.0);

        let (rx, ry) = rect_center(geometry.crash_reload);
        assert_eq!(
            hit_test_chrome(&state, viewport, rx, ry),
            Some(ChromeHit::CrashReload)
        );

        let list = build_chrome_display_list(&state, viewport);
        assert!(has_text(&list, "Tab crashed - Reload"));
        assert!(has_text(&list, "Reload"));
    }

    #[test]
    fn hover_and_focus_states_paint_differently() {
        let (mut state, _id) = state_with_one_tab(ChromeTheme::default());
        let viewport = Size::new(800.0, 600.0);
        let geometry = chrome_geometry(&state, viewport);

        let fill_of = |list: &browser_paint::DisplayList, target: browser_core::Rect| {
            list.commands().iter().find_map(|c| match c {
                browser_paint::DisplayCommand::RoundedRect { rect, color, .. }
                    if *rect == target =>
                {
                    Some(*color)
                }
                _ => None,
            })
        };

        let base_fill = fill_of(
            &build_chrome_display_list(&state, viewport),
            geometry.back_button,
        );
        state.set_hover(Some(ChromeHit::Back));
        let hover_fill = fill_of(
            &build_chrome_display_list(&state, viewport),
            geometry.back_button,
        );
        assert!(base_fill.is_some() && hover_fill.is_some() && base_fill != hover_fill);

        state.set_hover(None);
        state.set_focus(ChromeFocus::AddressBar);
        let focused = build_chrome_display_list(&state, viewport);
        let has_ring = focused.commands().iter().any(|c| {
            matches!(c, browser_paint::DisplayCommand::BorderSides { rect, colors, .. }
                if *rect == geometry.address_bar && colors[0].a > 0)
        });
        assert!(has_ring, "focused omnibox should paint an accent ring");
        let ring = focused.commands().iter().find_map(|c| match c {
            browser_paint::DisplayCommand::BorderSides { rect, colors, .. }
                if *rect == geometry.address_bar =>
            {
                Some(colors[0])
            }
            _ => None,
        });
        assert_eq!(
            ring,
            Some(Color::from_rgba(96, 165, 250, 220)),
            "focus ring should be the theme accent"
        );

        // Active tab paints rounded top corners.
        let tab_rect = geometry.tab_bar;
        let has_tab_radii = focused.commands().iter().any(|c| {
            matches!(c, browser_paint::DisplayCommand::RoundedRectRadii { rect, radii, .. }
                if rect.y == tab_rect.y && *radii == [8.0, 8.0, 0.0, 0.0])
        });
        assert!(has_tab_radii, "active tab should paint rounded top corners");

        state.set_focus(ChromeFocus::Page);
        state.security_mut().loading = true;
        let loading = build_chrome_display_list(&state, viewport);
        assert!(has_text(&loading, "\u{00d7}"));
    }

    #[test]
    fn loading_bar_present_only_when_loading() {
        let (mut state, _id) = state_with_one_tab(ChromeTheme::default());
        let viewport = Size::new(800.0, 600.0);
        assert_eq!(
            chrome_geometry(&state, viewport).loading_bar,
            Rect::default()
        );

        state.security_mut().loading = true;
        let geometry = chrome_geometry(&state, viewport);
        assert!(geometry.loading_bar.width > 0.0);
        assert!((geometry.loading_bar.width - 280.0).abs() < 0.001);
        assert!((geometry.loading_bar.height - 3.0).abs() < 0.001);
        assert!((geometry.loading_bar.y - geometry.toolbar.bottom()).abs() < 0.001);

        let list = build_chrome_display_list(&state, viewport);
        assert_eq!(
            rect_color(&list, geometry.loading_bar),
            Some(Color::from_rgba(96, 165, 250, 255))
        );
        assert!(has_text(&list, "Loading\u{2026}"));
    }

    #[test]
    fn load_error_panel_renders_and_hits() {
        let (mut state, _id) = state_with_one_tab(ChromeTheme::default());
        state.security_mut().load_error = Some(
            "a very long failure message that will not fit inside this panel at all".to_owned(),
        );
        let viewport = Size::new(800.0, 600.0);
        let geometry = chrome_geometry(&state, viewport);
        assert!(geometry.error_panel.width > 0.0);
        assert!(geometry.error_panel.height > 0.0);
        assert!(geometry.error_reload.width > 0.0);
        assert!(geometry.error_reload.height > 0.0);

        let (rx, ry) = rect_center(geometry.error_reload);
        assert_eq!(
            hit_test_chrome(&state, viewport, rx, ry),
            Some(ChromeHit::ErrorReload)
        );

        let list = build_chrome_display_list(&state, viewport);
        assert!(has_text(&list, "Page failed to load"));
        assert!(has_text(&list, "Reload"));
        let has_truncated_message = list.commands().iter().any(|command| match command {
            DisplayCommand::TextRun { text, .. } => {
                text.starts_with("a very long") && text.ends_with('\u{2026}')
            }
            _ => false,
        });
        assert!(has_truncated_message);
    }

    #[test]
    fn load_error_tiny_viewport_stays_finite() {
        let (mut state, _id) = state_with_one_tab(ChromeTheme::default());
        {
            let security = state.security_mut();
            security.loading = true;
            security.load_error = Some("failed".to_owned());
        }
        let geometry = chrome_geometry(&state, Size::new(40.0, 40.0));
        for rect in [
            geometry.loading_bar,
            geometry.error_panel,
            geometry.error_reload,
        ] {
            assert!(rect.x.is_finite() && rect.y.is_finite());
            assert!(rect.width.is_finite() && rect.height.is_finite());
            assert!(rect.width >= 0.0 && rect.height >= 0.0);
        }
        for (_, rect) in &geometry.tab_close_rects {
            assert!(rect.x.is_finite() && rect.y.is_finite());
            assert!(rect.width >= 0.0 && rect.height >= 0.0);
        }
    }

    #[test]
    fn tab_close_rect_inside_tab_and_hits_close() {
        let (state, id) = state_with_one_tab(ChromeTheme::default());
        let viewport = Size::new(800.0, 600.0);
        let geometry = chrome_geometry(&state, viewport);
        let rects = tab_rects(&state, viewport);
        let tab_rect = rects
            .iter()
            .find_map(|(tab_id, rect)| (*tab_id == id).then_some(*rect))
            .unwrap_or_default();
        let close = geometry
            .tab_close_rects
            .iter()
            .find_map(|(tab_id, rect)| (*tab_id == id).then_some(*rect))
            .unwrap_or_default();
        assert!(close.width > 0.0 && close.height > 0.0);
        assert!(close.x >= tab_rect.x);
        assert!(close.right() <= tab_rect.right());
        assert!(close.y >= tab_rect.y && close.bottom() <= tab_rect.bottom());

        let (cx, cy) = rect_center(close);
        assert_eq!(
            hit_test_chrome(&state, viewport, cx, cy),
            Some(ChromeHit::TabClose(id))
        );
        // The rest of the tab still activates it.
        assert_eq!(
            hit_test_chrome(&state, viewport, tab_rect.x + 8.0, cy),
            Some(ChromeHit::Tab(id))
        );

        let list = build_chrome_display_list(&state, viewport);
        assert!(has_text(&list, "\u{00d7}"));
    }

    #[test]
    fn security_status_contrast_tracks_theme() {
        let (mut dark_state, _dark_id) = state_with_one_tab(ChromeTheme::default());
        let (mut light_state, _light_id) = state_with_one_tab(ChromeTheme::light());
        dark_state.security_mut().tls_secure = true;
        light_state.security_mut().tls_secure = true;
        let viewport = Size::new(800.0, 600.0);
        let dark_list = build_chrome_display_list(&dark_state, viewport);
        let light_list = build_chrome_display_list(&light_state, viewport);
        assert!(has_text_color(
            &dark_list,
            Color::from_rgba(134, 239, 172, 255)
        ));
        assert!(has_text_color(
            &light_list,
            Color::from_rgba(21, 128, 61, 255)
        ));
    }

    #[test]
    fn overlays_stay_translucent_without_blur() {
        let (mut state, _id) = state_with_one_tab(ChromeTheme::default());
        {
            let security = state.security_mut();
            security.private = true;
            security.blocker_enabled = true;
            security.permission = Some(PermissionKind::ClipboardRead);
            security.tab_crashed = true;
        }
        let viewport = Size::new(800.0, 600.0);
        let geometry = chrome_geometry(&state, viewport);
        let list = build_chrome_display_list(&state, viewport);
        for rect in [
            geometry.permission_panel,
            geometry.permission_allow,
            geometry.crash_panel,
            geometry.crash_reload,
            geometry.blocker_toggle,
            geometry.private_badge,
        ] {
            if let Some(color) = rect_color(&list, rect) {
                assert!(color.a < 255);
            }
        }
        let has_blur = list
            .commands()
            .iter()
            .any(|command| matches!(command, DisplayCommand::BoxShadow { .. }));
        assert!(!has_blur);
    }

    #[test]
    fn overlay_geometry_empty_without_prompt_or_crash() {
        let (state, _id) = state_with_one_tab(ChromeTheme::default());
        let geometry = chrome_geometry(&state, Size::new(800.0, 600.0));
        assert_eq!(geometry.private_badge, Rect::default());
        assert_eq!(geometry.permission_panel, Rect::default());
        assert_eq!(geometry.permission_allow, Rect::default());
        assert_eq!(geometry.permission_deny, Rect::default());
        assert_eq!(geometry.crash_panel, Rect::default());
        assert_eq!(geometry.crash_reload, Rect::default());
        assert_eq!(geometry.loading_bar, Rect::default());
        assert_eq!(geometry.error_panel, Rect::default());
        assert_eq!(geometry.error_reload, Rect::default());
    }

    #[test]
    fn tiny_viewport_with_all_overlays_stays_finite() {
        let (mut state, _id) = state_with_one_tab(ChromeTheme::default());
        {
            let security = state.security_mut();
            security.private = true;
            security.permission = Some(PermissionKind::ExternalScheme);
            security.tab_crashed = true;
            security.loading = true;
            security.load_error = Some("failed".to_owned());
        }
        {
            let daily = state.daily_mut();
            daily.bookmarks_open = true;
            daily.history_open = true;
            daily.find.open();
            daily.omnibox_suggestions = vec!["x".to_owned()];
            daily.tls_info = Some("TLS".to_owned());
            daily.reader_mode = true;
        }
        state.set_focus(ChromeFocus::AddressBar);
        let viewport = Size::new(4.0, 4.0);
        let geometry = chrome_geometry(&state, viewport);
        for rect in [
            geometry.tab_bar,
            geometry.toolbar,
            geometry.address_bar,
            geometry.back_button,
            geometry.forward_button,
            geometry.reload_button,
            geometry.security_status,
            geometry.blocker_toggle,
            geometry.private_badge,
            geometry.permission_panel,
            geometry.permission_allow,
            geometry.permission_deny,
            geometry.crash_panel,
            geometry.crash_reload,
            geometry.loading_bar,
            geometry.error_panel,
            geometry.error_reload,
            geometry.status_bar,
            geometry.bookmark_bar,
            geometry.bookmark_close,
            geometry.history_drawer,
            geometry.history_close,
            geometry.find_bar,
            geometry.find_previous,
            geometry.find_next,
            geometry.find_close,
            geometry.reader_toggle,
            geometry.omnibox_suggestions,
            geometry.tls_popover,
        ] {
            assert!(rect.x.is_finite());
            assert!(rect.y.is_finite());
            assert!(rect.width.is_finite());
            assert!(rect.height.is_finite());
            assert!(rect.width >= 0.0);
            assert!(rect.height >= 0.0);
        }
        for (_, rect) in &geometry.tab_close_rects {
            assert!(rect.x.is_finite() && rect.y.is_finite());
            assert!(rect.width.is_finite() && rect.height.is_finite());
            assert!(rect.width >= 0.0 && rect.height >= 0.0);
        }
        let list = build_chrome_display_list(&state, viewport);
        for command in list.commands() {
            match command {
                DisplayCommand::RoundedRect { rect, .. } => {
                    assert!(rect.x.is_finite());
                    assert!(rect.y.is_finite());
                }
                DisplayCommand::TextRun { x, y, .. } => {
                    assert!(x.is_finite());
                    assert!(y.is_finite());
                }
                _ => {}
            }
        }
        assert!(hit_test_chrome(&state, viewport, 1.0, 1.0).is_some());
        assert_eq!(hit_test_chrome(&state, viewport, f32::INFINITY, 1.0), None);
    }

    #[test]
    fn omnibox_suggestions_render_and_hit() {
        let (mut state, _id) = state_with_one_tab(ChromeTheme::default());
        state.set_focus(ChromeFocus::AddressBar);
        state.daily_mut().omnibox_suggestions =
            vec!["example.com".to_owned(), "rust language".to_owned()];
        let viewport = Size::new(800.0, 600.0);
        let geometry = chrome_geometry(&state, viewport);
        assert!(geometry.omnibox_suggestions.width > 0.0);
        assert!(geometry.omnibox_suggestions.height >= SUGGESTION_ROW_HEIGHT);

        let x = geometry.omnibox_suggestions.x + 4.0;
        let first_y = geometry.omnibox_suggestions.y + 2.0 + SUGGESTION_ROW_HEIGHT / 2.0;
        assert_eq!(
            hit_test_chrome(&state, viewport, x, first_y),
            Some(ChromeHit::OmniboxSuggestion(0))
        );
        let second_y = first_y + SUGGESTION_ROW_HEIGHT;
        assert_eq!(
            hit_test_chrome(&state, viewport, x, second_y),
            Some(ChromeHit::OmniboxSuggestion(1))
        );

        let list = build_chrome_display_list(&state, viewport);
        assert!(has_text(&list, "example.com"));
        assert!(has_text(&list, "rust language"));

        state.set_focus(ChromeFocus::Page);
        assert_eq!(
            chrome_geometry(&state, viewport).omnibox_suggestions,
            Rect::default()
        );
    }

    #[test]
    fn find_bar_renders_and_hits() {
        let (mut state, _id) = state_with_one_tab(ChromeTheme::default());
        {
            let find = &mut state.daily_mut().find;
            find.open();
            find.query = "rust".to_owned();
            find.matches = 3;
            find.active = 1;
        }
        let viewport = Size::new(800.0, 600.0);
        let geometry = chrome_geometry(&state, viewport);
        assert!(geometry.find_bar.width > 0.0);
        for (rect, expected) in [
            (geometry.find_previous, ChromeHit::FindPrevious),
            (geometry.find_next, ChromeHit::FindNext),
            (geometry.find_close, ChromeHit::FindClose),
        ] {
            let (x, y) = rect_center(rect);
            assert_eq!(hit_test_chrome(&state, viewport, x, y), Some(expected));
        }
        assert_eq!(
            hit_test_chrome(
                &state,
                viewport,
                geometry.find_bar.x + 8.0,
                geometry.find_bar.y + geometry.find_bar.height / 2.0
            ),
            Some(ChromeHit::FindBar)
        );

        let list = build_chrome_display_list(&state, viewport);
        assert!(has_text(&list, "rust"));
        assert!(has_text(&list, "2/3"));
    }

    #[test]
    fn bookmark_and_history_overlays_render_and_hit() {
        let (mut state, _id) = state_with_one_tab(ChromeTheme::default());
        state.daily_mut().bookmarks_open = true;
        state.daily_mut().history_open = true;
        let viewport = Size::new(800.0, 600.0);
        let geometry = chrome_geometry(&state, viewport);
        assert!(geometry.bookmark_bar.width > 0.0);
        assert!(geometry.history_drawer.width > 0.0);

        let (bx, by) = rect_center(geometry.bookmark_close);
        assert_eq!(
            hit_test_chrome(&state, viewport, bx, by),
            Some(ChromeHit::BookmarkClose)
        );
        let (hx, hy) = rect_center(geometry.history_close);
        assert_eq!(
            hit_test_chrome(&state, viewport, hx, hy),
            Some(ChromeHit::HistoryClose)
        );

        assert_eq!(
            hit_test_chrome(
                &state,
                viewport,
                geometry.bookmark_bar.x + 10.0,
                geometry.bookmark_bar.y + geometry.bookmark_bar.height / 2.0
            ),
            Some(ChromeHit::BookmarkBar)
        );
        assert_eq!(
            hit_test_chrome(
                &state,
                viewport,
                geometry.history_drawer.x + 10.0,
                geometry.history_drawer.y + geometry.history_drawer.height / 2.0
            ),
            Some(ChromeHit::HistoryDrawer)
        );

        let list = build_chrome_display_list(&state, viewport);
        assert!(has_text(&list, "Bookmarks"));
        assert!(has_text(&list, "History"));
        assert!(has_text(&list, "Ctrl+H to close"));
    }

    #[test]
    fn tls_popover_renders_and_hits() {
        let (mut state, _id) = state_with_one_tab(ChromeTheme::default());
        state.security_mut().tls_secure = true;
        state.daily_mut().tls_info = Some("TLS 1.3 valid".to_owned());
        let viewport = Size::new(800.0, 600.0);
        let geometry = chrome_geometry(&state, viewport);
        assert!(geometry.tls_popover.width > 0.0);
        assert!(geometry.tls_popover.height > 0.0);
        let (x, y) = rect_center(geometry.tls_popover);
        assert_eq!(
            hit_test_chrome(&state, viewport, x, y),
            Some(ChromeHit::TlsPopover)
        );
        let list = build_chrome_display_list(&state, viewport);
        assert!(has_text(&list, "TLS 1.3 valid"));
        assert!(has_text(&list, "Secure"));
    }

    #[test]
    fn reader_toggle_renders_and_hits() {
        let (mut state, _id) = state_with_one_tab(ChromeTheme::default());
        let viewport = Size::new(800.0, 600.0);
        let geometry = chrome_geometry(&state, viewport);
        assert!(geometry.reader_toggle.width > 0.0);
        let (x, y) = rect_center(geometry.reader_toggle);
        assert_eq!(
            hit_test_chrome(&state, viewport, x, y),
            Some(ChromeHit::ReaderToggle)
        );

        state.daily_mut().reader_mode = true;
        let list = build_chrome_display_list(&state, viewport);
        assert!(has_text(&list, "Aa"));
    }

    #[test]
    fn status_bar_shows_download_and_zoom() {
        let (mut state, _id) = state_with_one_tab(ChromeTheme::default());
        state.daily_mut().download_status = Some("file.zip 42%".to_owned());
        state.daily_mut().zoom_percent = 125;
        let list = build_chrome_display_list(&state, Size::new(800.0, 600.0));
        assert!(has_text(&list, "file.zip 42%"));
        assert!(has_text(&list, "125%"));
    }

    #[test]
    fn daily_overlays_stay_translucent_without_blur() {
        let (mut state, _id) = state_with_one_tab(ChromeTheme::default());
        state.set_focus(ChromeFocus::AddressBar);
        {
            let daily = state.daily_mut();
            daily.bookmarks_open = true;
            daily.history_open = true;
            daily.find.open();
            daily.omnibox_suggestions = vec!["example.com".to_owned()];
            daily.tls_info = Some("TLS".to_owned());
            daily.reader_mode = true;
        }
        let viewport = Size::new(800.0, 600.0);
        let geometry = chrome_geometry(&state, viewport);
        let list = build_chrome_display_list(&state, viewport);
        for rect in [
            geometry.bookmark_bar,
            geometry.history_drawer,
            geometry.find_bar,
            geometry.omnibox_suggestions,
            geometry.tls_popover,
            geometry.reader_toggle,
        ] {
            if let Some(color) = rect_color(&list, rect) {
                assert!(color.a < 255);
            }
        }
        let has_blur = list
            .commands()
            .iter()
            .any(|command| matches!(command, DisplayCommand::BoxShadow { .. }));
        assert!(!has_blur);
    }

    fn all_text(list: &DisplayList) -> Vec<String> {
        list.commands()
            .iter()
            .filter_map(|command| match command {
                DisplayCommand::TextRun { text, .. } => Some(text.clone()),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn devtools_drawer_renders_glass_and_panel_tabs() {
        let (mut state, _id) = state_with_one_tab(ChromeTheme::default());
        let viewport = Size::new(800.0, 600.0);
        let closed = build_chrome_display_list(&state, viewport);
        assert!(!has_text(&closed, "Elements"));
        assert!(chrome_geometry(&state, viewport).devtools_drawer.is_empty());

        {
            let daily = state.daily_mut();
            daily.devtools_open = true;
            daily.devtools_dom = vec!["1 html".to_owned(), "2 body".to_owned()];
            daily.devtools_console = vec!["log: hi".to_owned()];
            daily.devtools_network = vec!["GET / 200".to_owned()];
        }
        let geometry = chrome_geometry(&state, viewport);
        assert!(geometry.devtools_drawer.width > 0.0);
        assert!(geometry.devtools_drawer.height > 0.0);
        let list = build_chrome_display_list(&state, viewport);
        for label in ["Elements", "Console", "Network"] {
            assert!(has_text(&list, label), "{label}");
        }
        // Transparent glass: the drawer fill is never opaque.
        let fill = rect_color(&list, geometry.devtools_drawer).expect("drawer fill");
        assert!(fill.a < 255);
    }

    #[test]
    fn devtools_panels_switch_and_show_selection_style() {
        let (mut state, _id) = state_with_one_tab(ChromeTheme::default());
        {
            let daily = state.daily_mut();
            daily.devtools_open = true;
            daily.devtools_dom = vec!["1 html".to_owned(), "2 body".to_owned()];
            daily.devtools_console = vec!["console line".to_owned()];
            daily.devtools_network = vec!["GET / 200".to_owned()];
            daily.devtools_node = Some(NodeId::new(2));
            daily.devtools_style = Some("display: block".to_owned());
        }
        let viewport = Size::new(800.0, 600.0);

        let list = build_chrome_display_list(&state, viewport);
        assert!(has_text(&list, "1 html"));
        assert!(has_text(&list, "selected node #2"));
        assert!(has_text(&list, "display: block"));
        assert!(!has_text(&list, "console line"));

        state.daily_mut().devtools_tab = DevToolsTab::Console;
        let list = build_chrome_display_list(&state, viewport);
        assert!(has_text(&list, "console line"));
        assert!(!has_text(&list, "1 html"));

        state.daily_mut().devtools_tab = DevToolsTab::Network;
        let list = build_chrome_display_list(&state, viewport);
        assert!(has_text(&list, "GET / 200"));
    }

    #[test]
    fn devtools_tabs_close_and_dom_rows_hit() {
        let (mut state, _id) = state_with_one_tab(ChromeTheme::default());
        {
            let daily = state.daily_mut();
            daily.devtools_open = true;
            daily.devtools_dom = vec!["7 div".to_owned()];
        }
        let viewport = Size::new(800.0, 600.0);
        let geometry = chrome_geometry(&state, viewport);
        for (rect, expected) in [
            (
                geometry.devtools_elements_tab,
                ChromeHit::DevToolsTab(DevToolsTab::Elements),
            ),
            (
                geometry.devtools_console_tab,
                ChromeHit::DevToolsTab(DevToolsTab::Console),
            ),
            (
                geometry.devtools_network_tab,
                ChromeHit::DevToolsTab(DevToolsTab::Network),
            ),
            (geometry.devtools_close, ChromeHit::DevToolsClose),
        ] {
            let (x, y) = rect_center(rect);
            assert_eq!(hit_test_chrome(&state, viewport, x, y), Some(expected));
        }

        // First DOM row maps to the node id at the start of its line.
        let x = geometry.devtools_drawer.x + 20.0;
        let y = geometry.devtools_drawer.y + DEVTOOLS_HEADER_HEIGHT + 4.0;
        assert_eq!(
            hit_test_chrome(&state, viewport, x, y),
            Some(ChromeHit::DevToolsNode(NodeId::new(7)))
        );

        // Below the content rows is plain drawer body.
        let y = geometry.devtools_drawer.bottom() - 2.0;
        assert_eq!(
            hit_test_chrome(&state, viewport, x, y),
            Some(ChromeHit::DevToolsDrawer)
        );
    }

    #[test]
    fn devtools_dom_lines_parse_node_ids() {
        assert_eq!(devtools_node_id("12 div"), Some(NodeId::new(12)));
        assert_eq!(devtools_node_id("#3 span"), Some(NodeId::new(3)));
        assert_eq!(devtools_node_id("[4] p"), Some(NodeId::new(4)));
        assert_eq!(devtools_node_id("7: body"), Some(NodeId::new(7)));
        assert_eq!(devtools_node_id("div 12"), None);
        assert_eq!(devtools_node_id("plain text"), None);
        assert_eq!(devtools_node_id(""), None);
    }

    #[test]
    fn devtools_network_never_renders_sensitive_header_values() {
        let (mut state, _id) = state_with_one_tab(ChromeTheme::default());
        {
            let daily = state.daily_mut();
            daily.devtools_open = true;
            daily.devtools_tab = DevToolsTab::Network;
            daily.devtools_network = vec![
                "Authorization: Bearer super-secret".to_owned(),
                "Cookie: session=abc123".to_owned(),
                "Set-Cookie: id=xyz789; HttpOnly".to_owned(),
                "GET /api 200".to_owned(),
            ];
        }
        let list = build_chrome_display_list(&state, Size::new(800.0, 600.0));
        let texts = all_text(&list);
        for secret in ["super-secret", "abc123", "xyz789", "Bearer"] {
            assert!(
                !texts.iter().any(|text| text.contains(secret)),
                "{secret} leaked: {texts:?}"
            );
        }
        assert!(
            texts
                .iter()
                .filter(|text| text.contains("[redacted]"))
                .count()
                >= 3
        );
        assert!(texts.iter().any(|text| text == "GET /api 200"));
    }

    #[test]
    fn network_sanitizer_marks_only_sensitive_headers() {
        for (line, expected) in [
            (
                "Authorization: Bearer x",
                ("Authorization: [redacted]".to_owned(), true),
            ),
            ("Cookie: a=b", ("Cookie: [redacted]".to_owned(), true)),
            (
                "Set-Cookie: id=1; Secure",
                ("Set-Cookie: [redacted]".to_owned(), true),
            ),
            (
                "Proxy-Authorization: Basic zzz",
                ("Proxy-Authorization: [redacted]".to_owned(), true),
            ),
            (
                "Content-Type: text/html",
                ("Content-Type: text/html".to_owned(), false),
            ),
            ("GET / 200", ("GET / 200".to_owned(), false)),
        ] {
            assert_eq!(sanitize_network_line(line), expected, "{line}");
        }
        // Header without a colon still redacts everything after the name.
        let (text, redacted) = sanitize_network_line("Cookie abc123");
        assert!(redacted);
        assert!(!text.contains("abc123"));

        // Assignment form is redacted even inside a URL.
        let (text, redacted) = sanitize_network_line("GET https://x/?authorization=Bearer%20tok");
        assert!(redacted);
        assert!(!text.contains("Bearer"));
        assert!(!text.contains("tok"));

        // Header after a URL, alternate header names, and parameter forms.
        for line in [
            "GET https://x/ Authorization: Bearer s",
            "X-Api-Key: abc",
            "Api-Key: abc",
            "GET https://x/?api_key=abc",
            "GET https://x/?token=abc",
            "GET https://x/?access_token=abc",
            "GET https://x/?password=abc",
            "GET https://user:pass@example.com/ 200",
        ] {
            let (text, redacted) = sanitize_network_line(line);
            assert!(redacted, "{line}");
            assert!(!text.contains("Bearer"), "{line}");
            assert!(!text.contains("abc"), "{line}");
            assert!(!text.contains("pass@"), "{line}");
        }

        // A host that merely contains the word stays readable.
        let line = "GET https://cookie.example/ 200";
        assert_eq!(sanitize_network_line(line), (line.to_owned(), false));
    }
}

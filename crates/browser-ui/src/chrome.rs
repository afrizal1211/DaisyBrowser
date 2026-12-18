//! Chrome geometry, hit testing, and glass display-list construction.
//!
//! All rectangles are in CSS pixels with the origin at the viewport
//! top-left. Sizing inputs are sanitized: non-finite or non-positive
//! dimensions become zero, and bar heights are clamped to the viewport
//! so every produced rectangle stays finite.

use browser_core::{Color, PermissionKind, Rect, Size, TabId};
use browser_paint::{DisplayCommand, DisplayList};

use crate::UiState;

/// Height of the status bar strip at the viewport bottom.
pub const STATUS_BAR_HEIGHT: f32 = 20.0;

/// Concrete chrome rectangles for one viewport size.
#[derive(Clone, Copy, Debug, PartialEq)]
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

/// Computes chrome rectangles for `viewport`.
///
/// Layout, top to bottom: tab bar, toolbar, page area, status bar.
/// Inside the toolbar the back/forward/reload buttons sit left in a
/// row with `step = side + padding` spacing, followed by the address
/// bar filling the remaining width.
#[must_use]
pub fn chrome_geometry(state: &UiState, viewport: Size) -> ChromeGeometry {
    let (vw, vh, tab_h, toolbar_h, pad) = layout_metrics(state, viewport);
    let tab_bar = Rect::new(0.0, 0.0, vw, tab_h);
    let toolbar_y = tab_h;
    let toolbar = Rect::new(0.0, toolbar_y, vw, toolbar_h);

    let side = (toolbar_h - 2.0 * pad).max(0.0);
    let step = side + pad;
    let button_y = toolbar_y + pad;
    let back_button = Rect::new(pad, button_y, side, side);
    let forward_button = Rect::new(pad + step, button_y, side, side);
    let reload_button = Rect::new(pad + 2.0 * step, button_y, side, side);

    let address_x = reload_button.x + side + pad;

    // Right-aligned security cluster: private badge, blocker toggle,
    // then the TLS status chip. Each control takes the space it needs
    // and collapses to zero width on a viewport too narrow to hold it.
    let security = state.security();
    let mut right = (vw - pad).max(0.0);
    let private_badge = if security.private {
        let width = (side * 2.0).clamp(0.0, 72.0);
        let badge = Rect::new((right - width).max(0.0), button_y, width, side);
        right = (badge.x - pad).max(0.0);
        badge
    } else {
        Rect::default()
    };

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
        Rect::new(0.0, vh, vw, 0.0)
    } else {
        Rect::new(0.0, vh - STATUS_BAR_HEIGHT, vw, STATUS_BAR_HEIGHT)
    };

    let page_top = (toolbar_y + toolbar_h).min(vh);
    let page_bottom = status_bar.y.max(page_top);
    let page_height = (page_bottom - page_top).max(0.0);

    let (permission_panel, permission_allow, permission_deny) = if security.permission.is_some() {
        let panel_w = (vw - 2.0 * pad).clamp(0.0, 320.0);
        let panel_h = page_height.min(112.0);
        let panel_x = ((vw - panel_w) / 2.0).max(0.0);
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
        let panel_w = (vw - 2.0 * pad).clamp(0.0, 360.0);
        let panel_h = page_height.min(104.0);
        let panel_x = ((vw - panel_w) / 2.0).max(0.0);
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
    }
}

/// Per-tab rectangles in tab order.
///
/// Tab width is the viewport width divided by the tab count, clamped
/// to `72.0..=200.0`. With a narrow viewport the clamped width can
/// exceed the viewport in total; callers must bounds-check points
/// before hit testing (hit tests in this module do).
#[must_use]
pub(crate) fn tab_rects(state: &UiState, viewport: Size) -> Vec<(TabId, Rect)> {
    let count = state.tab_count();
    if count == 0 {
        return Vec::new();
    }
    let (vw, _vh, tab_h, _toolbar_h, _pad) = layout_metrics(state, viewport);
    let tab_w = (vw / count as f32).clamp(72.0, 200.0);
    let mut rects = Vec::with_capacity(count);
    for (index, tab) in state.tabs().enumerate() {
        let x = index as f32 * tab_w;
        rects.push((tab.id, Rect::new(x, 0.0, tab_w, tab_h)));
    }
    rects
}

/// What a point in the viewport hits.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ChromeHit {
    /// A specific tab (carries the tab id).
    Tab(TabId),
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
    /// Status bar strip.
    StatusBar,
    /// Toolbar area outside any control (not page content).
    ToolbarEmpty,
    /// Page surface below the chrome.
    Page,
}

/// Returns true for a rectangle usable for hit testing.
fn hittable(rect: Rect) -> bool {
    rect.width > 0.0 && rect.height > 0.0
}

/// Hit-tests a viewport point against the chrome.
///
/// Returns `None` for non-finite points, for points outside the
/// viewport, and for every point when the viewport is empty.
/// Check order: permission prompt controls, crashed-tab reload,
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
    for (id, rect) in tab_rects(state, viewport) {
        if hittable(rect) && rect.contains(x, y) {
            return Some(ChromeHit::Tab(id));
        }
    }
    if y < geometry.tab_bar.bottom() {
        return Some(ChromeHit::TabBarEmpty);
    }
    if y < geometry.toolbar.bottom() {
        return Some(ChromeHit::ToolbarEmpty);
    }
    Some(ChromeHit::Page)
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
    let (text_r, text_g, text_b) = if theme.dark {
        (232, 234, 242)
    } else {
        (24, 26, 32)
    };
    let text_color = Color::from_rgba(text_r, text_g, text_b, 255);
    let muted = Color::from_rgba(text_r, text_g, text_b, 170);

    // Tab bar background and bottom hairline.
    push_rect(&mut list, geometry.tab_bar, 0.0, tint);
    if geometry.tab_bar.height >= 1.0 && geometry.tab_bar.width > 0.0 {
        let strip = Rect::new(
            geometry.tab_bar.x,
            geometry.tab_bar.y + geometry.tab_bar.height - 1.0,
            geometry.tab_bar.width,
            1.0,
        );
        push_rect(&mut list, strip, 0.0, hairline);
    }

    // Tabs: active fill, then title text.
    let active_id = state.active_tab_id();
    let summaries: Vec<&crate::TabSummary> = state.tabs().collect();
    for ((tab_id, rect), summary) in tab_rects(state, viewport).into_iter().zip(summaries.iter()) {
        if Some(tab_id) == active_id {
            push_rect(&mut list, rect, 0.0, raised);
        }
        if rect.width >= 16.0 {
            let display = if !summary.title.is_empty() {
                summary.title.clone()
            } else if let Some(url) = &summary.url {
                url.to_string()
            } else {
                "New Tab".to_owned()
            };
            let text = truncate_chars(&display, char_budget(rect.width, 16.0));
            push_text(
                &mut list,
                rect.x + 8.0,
                rect.y + rect.height / 2.0 + 5.0,
                text,
                text_color,
                13.0,
            );
        }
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

    // Navigation buttons.
    let buttons = [
        (geometry.back_button, "<"),
        (geometry.forward_button, ">"),
        (geometry.reload_button, "\u{21bb}"),
    ];
    for (rect, label) in buttons {
        push_rect(&mut list, rect, rect.height / 2.0, raised);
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
    push_rect(&mut list, address, address.height / 2.0, raised);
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
        push_text(
            &mut list,
            status_chip.x + 8.0,
            status_chip.y + status_chip.height / 2.0 + 4.0,
            label.to_owned(),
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
            10.0,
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

    // Status bar: top hairline and status text.
    let status = geometry.status_bar;
    if status.height >= 1.0 && status.width > 0.0 {
        let strip = Rect::new(status.x, status.y, status.width, 1.0);
        push_rect(&mut list, strip, 0.0, hairline);
    }
    if status.height > 0.0 {
        let text = if let Some(tab) = state.active_tab() {
            if tab.loading {
                "Loading\u{2026}".to_owned()
            } else if let Some(url) = &tab.url {
                url.to_string()
            } else {
                String::new()
            }
        } else {
            String::new()
        };
        push_text(&mut list, 8.0, status.y + 15.0, text, muted, 11.0);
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
    }

    #[test]
    fn tiny_viewport_with_all_overlays_stays_finite() {
        let (mut state, _id) = state_with_one_tab(ChromeTheme::default());
        {
            let security = state.security_mut();
            security.private = true;
            security.permission = Some(PermissionKind::ExternalScheme);
            security.tab_crashed = true;
        }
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
            geometry.status_bar,
        ] {
            assert!(rect.x.is_finite());
            assert!(rect.y.is_finite());
            assert!(rect.width.is_finite());
            assert!(rect.height.is_finite());
            assert!(rect.width >= 0.0);
            assert!(rect.height >= 0.0);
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
}

//! winit event-loop integration (feature `window`).
//!
//! Owns the platform window, routes keyboard/mouse/wheel events into
//! address-bar editing, shortcuts, and chrome hit tests, and pumps
//! frames from the delegate through a [`FramePresenter`].
//!
//! Verified against winit 0.30.13: `ApplicationHandler::resumed` /
//! `window_event` / `about_to_wait`, `EventLoop::run_app(self,
//! app: &mut A)`, `ActiveEventLoop::create_window(WindowAttributes)`,
//! `Window::default_attributes()` with `with_title` /
//! `with_inner_size` / `with_transparent`, and
//! `ModifiersState::{control_key, alt_key, shift_key, super_key}`.
//!
//! Deviation from the initial spec: winit 0.30.13 `Window` has no
//! `Clone` impl in the registry sources, so the handler keeps the
//! window in an `Arc` and the presenter factory receives an `Arc`
//! clone instead of an owned `Window` value.

use std::sync::Arc;
use std::time::{Duration, Instant};

use browser_core::{PermissionKind, Size, TabId};
use winit::application::ApplicationHandler;
use winit::dpi::LogicalSize;
use winit::event::{ElementState, MouseButton, MouseScrollDelta, WindowEvent};
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop};
use winit::keyboard::{Key, ModifiersState, NamedKey};
use winit::window::{Window, WindowId};

use crate::chrome::{build_chrome_display_list, chrome_geometry, hit_test_chrome, ChromeHit};
use crate::input::{
    ctrl_digit_tab_action, cycle_tab, daily_shortcut, devtools_shortcut, find_key_action,
    omnibox_target, shortcut_action, AddressBarEditor, AddressBarKeyOutcome, DailyShortcut,
};
use crate::{
    ChromeFocus, FramePresenter, NavTransport, PageSurfaceData, ScrollState, UiAction, UiError,
    UiShortcut, UiState,
};

/// Initial window configuration.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WindowConfig {
    /// Window title shown by the platform.
    pub title: String,
    /// Initial inner width in physical pixels.
    pub width: u32,
    /// Initial inner height in physical pixels.
    pub height: u32,
    /// Request a transparent window background (glass chrome).
    pub transparent: bool,
}

impl Default for WindowConfig {
    fn default() -> Self {
        Self {
            title: "Daisy".to_owned(),
            width: 1280,
            height: 800,
            transparent: true,
        }
    }
}

/// Stable desktop application id for Wayland (`app_id`) and X11
/// (`WM_CLASS`).
pub const DESKTOP_APP_ID: &str = "com.afrizal1211.Daisy";

/// Applies the desktop application id to Linux window attributes.
#[cfg(target_os = "linux")]
fn with_desktop_app_id(
    attributes: winit::window::WindowAttributes,
) -> winit::window::WindowAttributes {
    use winit::platform::wayland::WindowAttributesExtWayland;
    use winit::platform::x11::WindowAttributesExtX11;
    let attributes =
        WindowAttributesExtWayland::with_name(attributes, DESKTOP_APP_ID, DESKTOP_APP_ID);
    WindowAttributesExtX11::with_name(attributes, DESKTOP_APP_ID, DESKTOP_APP_ID)
}

/// No desktop application id concept outside Linux.
#[cfg(not(target_os = "linux"))]
fn with_desktop_app_id(
    attributes: winit::window::WindowAttributes,
) -> winit::window::WindowAttributes {
    attributes
}

/// App-side frame and input hooks driven by the window loop.
pub trait WindowDelegate: Send {
    /// Builds the surface to present for one frame.
    fn build_frame(&mut self, state: &UiState, viewport: Size) -> PageSurfaceData;

    /// Handles a click on the page surface at viewport coordinates.
    fn content_click(&mut self, state: &UiState, x: f32, y: f32);

    /// Primary button pressed on the page. Default preserves the
    /// legacy press-to-click behavior; apps with text selection
    /// override to defer the click until release.
    fn page_press(&mut self, state: &UiState, x: f32, y: f32) {
        self.content_click(state, x, y);
    }

    /// Pointer dragged over the page while the primary button is held.
    fn page_drag(&mut self, _state: &UiState, _x: f32, _y: f32) {}

    /// Primary button released on the page after `page_press`.
    fn page_release(&mut self, _state: &UiState, _x: f32, _y: f32) {}

    /// Handles a wheel scroll delta in pixels (positive scrolls down).
    fn scroll(&mut self, state: &UiState, delta: f32);

    /// Observes (and may augment) every dispatched action.
    fn action(&mut self, state: &mut UiState, action: &UiAction);

    /// Handles a key aimed at page content. Returns true when consumed.
    fn content_key(
        &mut self,
        _state: &UiState,
        _key: &str,
        _ctrl: bool,
        _alt: bool,
        _shift: bool,
    ) -> bool {
        false
    }

    /// Reads the host system clipboard, when the app provides one.
    fn clipboard_get(&mut self) -> Option<String> {
        None
    }

    /// Writes the host system clipboard, when the app provides one.
    fn clipboard_set(&mut self, _text: &str) {}

    /// True when another frame is needed for an animation or pending work.
    fn wants_redraw(&self) -> bool {
        false
    }

    /// Per-pump hook: poll worker channels, advance animations.
    fn tick(&mut self, _state: &mut UiState) {}
}

/// Minimal delegate: presents chrome, applies daily-driver state,
/// ignores page input.
#[derive(Clone, Copy, Debug, Default)]
pub struct BasicDelegate;

impl WindowDelegate for BasicDelegate {
    fn build_frame(&mut self, state: &UiState, viewport: Size) -> PageSurfaceData {
        let vh = if viewport.height.is_finite() && viewport.height > 0.0 {
            viewport.height
        } else {
            0.0
        };
        let tab = match state.active_tab_id() {
            Some(id) => id,
            None => TabId::new(0),
        };
        PageSurfaceData {
            images: std::collections::BTreeMap::new(),
            tab,
            display_list: build_chrome_display_list(state, viewport),
            scroll: ScrollState::new(0.0, vh, vh),
        }
    }

    fn content_click(&mut self, _state: &UiState, _x: f32, _y: f32) {
        // No page content in the basic delegate.
    }

    fn scroll(&mut self, _state: &UiState, _delta: f32) {
        // No page content in the basic delegate.
    }

    fn action(&mut self, state: &mut UiState, action: &UiAction) {
        // Navigation transitions live in the window loop; the basic
        // delegate keeps daily-driver state in sync like the app does.
        match action {
            UiAction::ZoomIn => {
                let daily = state.daily_mut();
                daily.zoom_percent = zoomed(daily.zoom_percent, true);
            }
            UiAction::ZoomOut => {
                let daily = state.daily_mut();
                daily.zoom_percent = zoomed(daily.zoom_percent, false);
            }
            UiAction::ZoomReset => state.daily_mut().zoom_percent = 100,
            UiAction::ToggleHistory => {
                let daily = state.daily_mut();
                daily.history_open = !daily.history_open;
            }
            UiAction::ToggleBookmarks => {
                let daily = state.daily_mut();
                daily.bookmarks_open = !daily.bookmarks_open;
            }
            UiAction::ToggleReader => {
                let daily = state.daily_mut();
                daily.reader_mode = !daily.reader_mode;
            }
            UiAction::FindNext => state.daily_mut().find.next(),
            UiAction::FindPrevious => state.daily_mut().find.previous(),
            UiAction::FindClose => state.daily_mut().find.close(),
            UiAction::ToggleDevTools => {
                let daily = state.daily_mut();
                daily.devtools_open = !daily.devtools_open;
            }
            UiAction::DevToolsTab { tab } => state.daily_mut().devtools_tab = *tab,
            UiAction::DevToolsSelectNode { node } => {
                state.daily_mut().devtools_node = Some(*node);
            }
            _ => {}
        }
    }
}

/// Converts a logical key into the string form used by the chrome
/// input layer. Unknown named keys map to an empty string.
fn logical_key_to_str(key: &Key) -> String {
    match key {
        Key::Character(text) => text.as_str().to_owned(),
        Key::Named(NamedKey::ArrowLeft) => "ArrowLeft".to_owned(),
        Key::Named(NamedKey::ArrowRight) => "ArrowRight".to_owned(),
        Key::Named(NamedKey::Backspace) => "Backspace".to_owned(),
        Key::Named(NamedKey::Delete) => "Delete".to_owned(),
        Key::Named(NamedKey::Home) => "Home".to_owned(),
        Key::Named(NamedKey::End) => "End".to_owned(),
        Key::Named(NamedKey::Enter) => "Enter".to_owned(),
        Key::Named(NamedKey::Tab) => "Tab".to_owned(),
        Key::Named(NamedKey::F5) => "F5".to_owned(),
        Key::Named(NamedKey::F12) => "F12".to_owned(),
        Key::Named(NamedKey::Escape) => "Escape".to_owned(),
        _ => String::new(),
    }
}

/// Zoom bounds and step for the daily chrome (matches the app delegate).
const ZOOM_MIN_PERCENT: u16 = 50;
const ZOOM_MAX_PERCENT: u16 = 300;
const ZOOM_STEP_PERCENT: u16 = 10;

/// Applies one zoom step, clamped to the supported range.
fn zoomed(percent: u16, increase: bool) -> u16 {
    if increase {
        percent
            .saturating_add(ZOOM_STEP_PERCENT)
            .min(ZOOM_MAX_PERCENT)
    } else {
        percent
            .saturating_sub(ZOOM_STEP_PERCENT)
            .max(ZOOM_MIN_PERCENT)
    }
}

/// Maps a chrome hit to the action it emits, when the hit is a control.
///
/// Address-bar and page hits are handled by the caller because they
/// change focus or forward coordinates instead of dispatching.
fn chrome_control_action(
    hit: ChromeHit,
    permission: Option<PermissionKind>,
    loading: bool,
) -> Option<UiAction> {
    match hit {
        ChromeHit::Back => Some(UiAction::GoBack),
        ChromeHit::Forward => Some(UiAction::GoForward),
        ChromeHit::Reload => Some(if loading {
            UiAction::Stop
        } else {
            UiAction::Reload
        }),
        ChromeHit::Tab(tab) => Some(UiAction::ActivateTab { tab }),
        ChromeHit::TabClose(tab) => Some(UiAction::CloseTab { tab }),
        ChromeHit::BlockerToggle => Some(UiAction::ToggleBlocker),
        ChromeHit::PrivateBadge => Some(UiAction::TogglePrivate),
        ChromeHit::PermissionAllow => {
            permission.map(|kind| UiAction::PermissionDecision { kind, allow: true })
        }
        ChromeHit::PermissionDeny => {
            permission.map(|kind| UiAction::PermissionDecision { kind, allow: false })
        }
        ChromeHit::CrashReload => Some(UiAction::ReloadCrashedTab),
        ChromeHit::ErrorReload => Some(UiAction::ReloadCrashedTab),
        ChromeHit::ReaderToggle => Some(UiAction::ToggleReader),
        ChromeHit::FindNext => Some(UiAction::FindNext),
        ChromeHit::FindPrevious => Some(UiAction::FindPrevious),
        ChromeHit::FindClose => Some(UiAction::FindClose),
        ChromeHit::BookmarkClose => Some(UiAction::ToggleBookmarks),
        ChromeHit::HistoryClose => Some(UiAction::ToggleHistory),
        ChromeHit::DevToolsClose => Some(UiAction::ToggleDevTools),
        ChromeHit::DevToolsTab(tab) => Some(UiAction::DevToolsTab { tab }),
        ChromeHit::DevToolsNode(node) => Some(UiAction::DevToolsSelectNode { node }),
        ChromeHit::TabBarEmpty
        | ChromeHit::AddressBar
        | ChromeHit::SecurityStatus
        | ChromeHit::PermissionPanel
        | ChromeHit::StatusBar
        | ChromeHit::ToolbarEmpty
        | ChromeHit::Page
        | ChromeHit::OmniboxSuggestion(_)
        | ChromeHit::TlsPopover
        | ChromeHit::FindBar
        | ChromeHit::BookmarkBar
        | ChromeHit::HistoryDrawer
        | ChromeHit::DevToolsDrawer => None,
    }
}

/// Runs the winit event loop until the window closes or an error is
/// stored by the handler.
///
/// `make_presenter` is called once, from `resumed`, with the created
/// window (shared via `Arc`; see module docs) and the configured
/// size. It must return the presenter that owns the surface/buffer
/// for the lifetime of the loop.
///
/// # Errors
/// Returns the first stored [`UiError`] (window creation, presenter
/// factory, dispatch, or present failures), or a `Present` error
/// when the platform event loop itself fails.
pub fn run_window_loop<P>(
    config: WindowConfig,
    state: UiState,
    transport: Arc<dyn NavTransport>,
    delegate: Box<dyn WindowDelegate>,
    make_presenter: P,
) -> Result<(), UiError>
where
    P: FnOnce(Arc<Window>, u32, u32) -> Result<Box<dyn FramePresenter>, UiError> + Send + 'static,
{
    let mut handler = WindowHandler {
        config,
        error: None,
        state,
        transport,
        delegate,
        make_presenter: Some(make_presenter),
        presenter: None,
        window: None,
        editor: AddressBarEditor::new(),
        modifiers: ModifiersState::default(),
        last_cursor: None,
        page_dragging: false,
        drag_tab: None,
        window_title: "Daisy".to_owned(),
        last_presented: None,
    };
    let event_loop = match EventLoop::<()>::new() {
        Ok(event_loop) => event_loop,
        Err(err) => {
            return Err(UiError::Present(format!(
                "event loop creation failed: {err}"
            )));
        }
    };
    match event_loop.run_app(&mut handler) {
        Ok(()) => {}
        Err(err) => {
            if handler.error.is_none() {
                handler.error = Some(UiError::Present(format!("event loop failed: {err}")));
            }
        }
    }
    match handler.error.take() {
        Some(err) => Err(err),
        None => Ok(()),
    }
}

/// Event-loop state machine behind [`run_window_loop`].
struct WindowHandler<P> {
    /// Initial window configuration.
    config: WindowConfig,
    /// First fatal error; the loop exits when set.
    error: Option<UiError>,
    /// Chrome state.
    state: UiState,
    /// Navigation transport for dispatched actions.
    transport: Arc<dyn NavTransport>,
    /// App-side hooks.
    delegate: Box<dyn WindowDelegate>,
    /// Presenter factory, taken on the first `resumed`.
    make_presenter: Option<P>,
    /// Presenter created from the factory.
    presenter: Option<Box<dyn FramePresenter>>,
    /// Platform window, shared with the presenter factory.
    window: Option<Arc<Window>>,
    /// Address-bar editor used while the field has focus.
    editor: AddressBarEditor,
    /// Latest modifier state from `ModifiersChanged`.
    modifiers: ModifiersState,
    /// Last known cursor position in physical pixels.
    last_cursor: Option<(f64, f64)>,
    /// A page press is being tracked for drag selection.
    page_dragging: bool,
    /// Last OS window title pushed (avoids resetting it every frame).
    window_title: String,
    /// Last presented display list; identical frames skip repaint.
    last_presented: Option<browser_paint::DisplayList>,
    /// Tab where the current left-button drag started.
    drag_tab: Option<TabId>,
}

impl<P> WindowHandler<P> {
    /// Current viewport size in CSS pixels (physical pixels here).
    fn viewport_size(&self) -> Size {
        match &self.window {
            Some(window) => {
                let size = window.inner_size();
                Size::new(size.width as f32, size.height as f32)
            }
            None => Size::new(self.config.width as f32, self.config.height as f32),
        }
    }

    /// Requests a redraw when the window exists.
    fn request_redraw(&self) {
        if let Some(window) = &self.window {
            window.request_redraw();
        }
    }

    /// Applies local state transitions, notifies the delegate, then
    /// dispatches the action. Content clicks never reach dispatch:
    /// they go straight to the delegate's page-click hook.
    fn apply_action(&mut self, action: UiAction) {
        if let UiAction::ContentClick { x, y } = action {
            self.delegate.content_click(&self.state, x, y);
            return;
        }
        match &action {
            UiAction::NewTab { tab, url } => {
                // Caller already allocated + activated the tab via
                // `open_tab`; just sync the address bar to it.
                let _ = tab;
                self.state.set_focus(ChromeFocus::AddressBar);
                self.state.sync_address_bar_to_active();
                let text = self.state.address_bar_text().to_owned();
                self.editor.set_text(&text);
                let _ = url;
            }
            UiAction::CloseTab { tab } => {
                let _ = self.state.close_tab(*tab);
                self.state.sync_address_bar_to_active();
            }
            UiAction::ActivateTab { tab } => {
                let _ = self.state.activate_tab(*tab);
                self.state.sync_address_bar_to_active();
            }
            UiAction::SetBackend { backend } => self.state.set_backend(*backend),
            UiAction::ToggleTheme => self.state.toggle_theme(),
            _ => {}
        }
        self.delegate.action(&mut self.state, &action);
        match self.transport.dispatch(&action) {
            Ok(()) => {}
            Err(err) => {
                if self.error.is_none() {
                    self.error = Some(err);
                }
            }
        }
    }

    /// Handles a global shortcut that needs no dispatch mapping.
    fn handle_shortcut(&mut self, shortcut: UiShortcut) {
        match shortcut {
            UiShortcut::FocusAddressBar => {
                self.state.set_focus(ChromeFocus::AddressBar);
                let text = self.state.address_bar_text().to_owned();
                self.editor.set_text(&text);
                self.editor.select_all();
            }
            UiShortcut::NewTab => {
                let tab = self.state.open_tab(None);
                self.apply_action(UiAction::NewTab { tab, url: None });
            }
            UiShortcut::NextTab => {
                if let Ok(tab) = cycle_tab(&mut self.state, true) {
                    self.apply_action(UiAction::ActivateTab { tab });
                }
            }
            UiShortcut::PreviousTab => {
                if let Ok(tab) = cycle_tab(&mut self.state, false) {
                    self.apply_action(UiAction::ActivateTab { tab });
                }
            }
            other => {
                if let Some(action) = shortcut_action(other, self.state.active_tab_id()) {
                    self.apply_action(action);
                }
            }
        }
    }

    /// Applies a daily-driver shortcut from the input layer.
    fn handle_daily_shortcut(&mut self, shortcut: DailyShortcut) {
        match shortcut {
            DailyShortcut::OpenFind => {
                self.state.daily_mut().find.open();
                self.state.set_focus(ChromeFocus::Page);
            }
            DailyShortcut::Action(action) => self.apply_action(action),
        }
    }

    /// Dispatches the bare DevTools key (F12) when unmodified.
    ///
    /// Returns true when the key was consumed.
    fn handle_devtools_key(&mut self, key: &str, ctrl: bool, alt: bool, shift: bool) -> bool {
        if ctrl || alt || shift {
            return false;
        }
        match devtools_shortcut(key) {
            Some(action) => {
                self.apply_action(action);
                true
            }
            None => false,
        }
    }

    /// Edits the find query or dispatches find navigation keys.
    ///
    /// Returns true when the key was consumed.
    fn handle_find_key(&mut self, key: &str, ctrl: bool, alt: bool, shift: bool) -> bool {
        if ctrl || alt {
            return false;
        }
        if let Some(action) = find_key_action(key, shift) {
            self.apply_action(action);
            return true;
        }
        if key == "Backspace" {
            self.state.daily_mut().find.query.pop();
            return true;
        }
        let mut chars = key.chars();
        match (chars.next(), chars.next()) {
            (Some(ch), None) => {
                self.state.daily_mut().find.query.push(ch);
                true
            }
            _ => false,
        }
    }

    /// Resolves omnibox text (suggestion or typed) into a navigation.
    fn navigate_omnibox(&mut self, text: &str) {
        let template = self.state.daily().search_engine_template.clone();
        if let Some(target) = omnibox_target(text, &template) {
            self.apply_action(UiAction::Navigate {
                url: target.into_url(),
            });
        }
    }

    /// Finishes a tab drag: with no reorder action available, the
    /// closest existing action is activating the tab under the cursor.
    fn finish_tab_drag(&mut self) {
        let Some(source) = self.drag_tab.take() else {
            return;
        };
        let Some((x, y)) = self.last_cursor else {
            return;
        };
        let viewport = self.viewport_size();
        let target = match hit_test_chrome(&self.state, viewport, x as f32, y as f32) {
            Some(ChromeHit::Tab(target)) => target,
            _ => return,
        };
        if target != source {
            self.apply_action(UiAction::ActivateTab { tab: target });
        }
    }

    /// Toggles the short TLS popover using current security state.
    ///
    /// The app can replace `tls_info` with certificate details; this
    /// keeps the chip useful when it does not.
    fn toggle_tls_info(&mut self) {
        let secure = self.state.security().tls_secure;
        let daily = self.state.daily_mut();
        daily.tls_info = if daily.tls_info.is_some() {
            None
        } else if secure {
            Some("TLS: secure connection".to_owned())
        } else {
            Some("TLS: not secure".to_owned())
        };
    }

    /// Middle-click closes a tab or opens a suggestion in a new tab.
    fn handle_middle_click(&mut self) {
        let (x, y) = match self.last_cursor {
            Some(position) => position,
            None => return,
        };
        let viewport = self.viewport_size();
        match hit_test_chrome(&self.state, viewport, x as f32, y as f32) {
            Some(ChromeHit::Tab(tab)) | Some(ChromeHit::TabClose(tab)) => {
                self.apply_action(UiAction::CloseTab { tab })
            }
            Some(ChromeHit::OmniboxSuggestion(index)) => {
                let suggestion = self.state.daily().omnibox_suggestions.get(index).cloned();
                let template = self.state.daily().search_engine_template.clone();
                if let Some(url) = suggestion
                    .as_deref()
                    .and_then(|text| omnibox_target(text, &template))
                    .map(|target| target.into_url())
                {
                    let tab = self.state.open_tab(Some(url.clone()));
                    self.apply_action(UiAction::NewTab {
                        tab,
                        url: Some(url),
                    });
                }
            }
            _ => {}
        }
        self.request_redraw();
    }

    /// Routes one pressed key through the editor or shortcut table.
    fn handle_key_event(&mut self, key_event: winit::event::KeyEvent) {
        let key_str = logical_key_to_str(&key_event.logical_key);
        if key_str.is_empty() {
            return;
        }
        // Fold Super (Cmd) into ctrl, per the UiShortcut contract.
        let ctrl = self.modifiers.control_key() || self.modifiers.super_key();
        let alt = self.modifiers.alt_key();
        let shift = self.modifiers.shift_key();

        if self.handle_devtools_key(&key_str, ctrl, alt, shift) {
            self.request_redraw();
            return;
        }
        if let Some(shortcut) = daily_shortcut(ctrl, alt, shift, &key_str) {
            self.handle_daily_shortcut(shortcut);
            self.request_redraw();
            return;
        }
        let digit_action = if ctrl && !alt && !shift {
            key_str
                .chars()
                .next()
                .filter(|ch| ch.is_ascii_digit())
                .and_then(|digit| ctrl_digit_tab_action(&self.state, digit))
        } else {
            None
        };
        if let Some(action) = digit_action {
            self.apply_action(action);
            self.request_redraw();
            return;
        }
        let find_visible = self.state.daily().find.visible;
        let address_focused = self.state.focus() == ChromeFocus::AddressBar;
        if find_visible && !address_focused && self.handle_find_key(&key_str, ctrl, alt, shift) {
            self.request_redraw();
            return;
        }

        if key_str == "Escape" && !ctrl && !alt {
            if self.state.security().loading {
                self.apply_action(UiAction::Stop);
            }
            if address_focused {
                self.state.sync_address_bar_to_active();
                let text = self.state.address_bar_text().to_owned();
                self.editor.set_text(&text);
                self.state.set_focus(ChromeFocus::Page);
            }
            self.request_redraw();
            return;
        }

        if self.state.focus() == ChromeFocus::AddressBar {
            match self.editor.handle_key(&key_str, ctrl, alt, shift) {
                AddressBarKeyOutcome::Edited => {
                    let text = self.editor.text().to_owned();
                    self.state.set_address_bar_text(text);
                }
                AddressBarKeyOutcome::Copy => {
                    if let Some(text) = self.editor.selected_text() {
                        self.delegate.clipboard_set(&text);
                    }
                }
                AddressBarKeyOutcome::Cut => {
                    if let Some(text) = self.editor.selected_text() {
                        self.delegate.clipboard_set(&text);
                        if self.editor.cut_selection() {
                            let text = self.editor.text().to_owned();
                            self.state.set_address_bar_text(text);
                        }
                    }
                }
                AddressBarKeyOutcome::PasteRequest => {
                    if let Some(text) = self.delegate.clipboard_get() {
                        if self.editor.insert_pasted(&text) {
                            let text = self.editor.text().to_owned();
                            self.state.set_address_bar_text(text);
                        }
                    }
                }
                AddressBarKeyOutcome::Submit(text) => {
                    self.state.set_focus(ChromeFocus::Page);
                    self.navigate_omnibox(&text);
                }
                AddressBarKeyOutcome::Shortcut(shortcut) => self.handle_shortcut(shortcut),
                AddressBarKeyOutcome::Ignored => {}
            }
        } else if let Some(shortcut) = UiShortcut::from_key(ctrl, alt, shift, &key_str) {
            self.handle_shortcut(shortcut);
        } else {
            let _ = self
                .delegate
                .content_key(&self.state, &key_str, ctrl, alt, shift);
        }
        self.request_redraw();
    }

    /// Routes the last cursor position through chrome hit testing.
    fn handle_left_click(&mut self) {
        let (x, y) = match self.last_cursor {
            Some(position) => position,
            None => return,
        };
        let viewport = self.viewport_size();
        self.drag_tab = None;
        match hit_test_chrome(&self.state, viewport, x as f32, y as f32) {
            Some(ChromeHit::AddressBar) => {
                self.state.set_focus(ChromeFocus::AddressBar);
                let text = self.state.address_bar_text().to_owned();
                self.editor.set_text(&text);
                self.editor.select_all();
            }
            Some(ChromeHit::OmniboxSuggestion(index)) => {
                let suggestion = self.state.daily().omnibox_suggestions.get(index).cloned();
                if let Some(text) = suggestion {
                    self.state.set_focus(ChromeFocus::Page);
                    self.navigate_omnibox(&text);
                }
            }
            Some(ChromeHit::Tab(tab)) => {
                self.drag_tab = Some(tab);
                self.apply_action(UiAction::ActivateTab { tab });
            }
            Some(ChromeHit::Page) => {
                self.state.set_focus(ChromeFocus::Page);
                self.page_dragging = true;
                self.delegate.page_press(&self.state, x as f32, y as f32);
            }
            Some(ChromeHit::SecurityStatus) => self.toggle_tls_info(),
            Some(ChromeHit::TabBarEmpty) => {
                let tab = self.state.open_tab(None);
                self.apply_action(UiAction::NewTab { tab, url: None });
            }
            Some(ChromeHit::HistoryDrawer) => {
                let geometry = chrome_geometry(&self.state, viewport);
                let drawer = geometry.history_drawer;
                let index = ((y as f32 - drawer.y - crate::chrome::HISTORY_ROWS_TOP)
                    / crate::chrome::HISTORY_ROW_HEIGHT) as i32;
                if index >= 0 {
                    if let Some((_, url)) =
                        self.state.daily().history_rows.get(index as usize).cloned()
                    {
                        self.state.daily_mut().history_open = false;
                        self.navigate_omnibox(&url);
                    }
                }
            }
            Some(ChromeHit::BookmarkBar) => {
                let geometry = chrome_geometry(&self.state, viewport);
                let bar = geometry.bookmark_bar;
                let index = ((y as f32 - bar.y - crate::chrome::BOOKMARK_BAR_HEIGHT)
                    / crate::chrome::BOOKMARK_ROW_HEIGHT) as i32;
                if index >= 0 {
                    if let Some((_, url)) = self
                        .state
                        .daily()
                        .bookmark_rows
                        .get(index as usize)
                        .cloned()
                    {
                        self.state.daily_mut().bookmarks_open = false;
                        self.navigate_omnibox(&url);
                    }
                }
            }
            Some(hit) => {
                let permission = self.state.security().permission;
                let loading = self.state.security().loading;
                if let Some(action) = chrome_control_action(hit, permission, loading) {
                    self.apply_action(action);
                }
            }
            None => {}
        }
        self.request_redraw();
    }
}

impl<P> ApplicationHandler for WindowHandler<P>
where
    P: FnOnce(Arc<Window>, u32, u32) -> Result<Box<dyn FramePresenter>, UiError> + Send + 'static,
{
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.window.is_some() {
            return;
        }
        let attributes = with_desktop_app_id(Window::default_attributes())
            .with_title(self.config.title.clone())
            .with_inner_size(LogicalSize::new(self.config.width, self.config.height))
            .with_transparent(self.config.transparent);
        let window = match event_loop.create_window(attributes) {
            Ok(window) => window,
            Err(err) => {
                self.error = Some(UiError::Present(format!("window creation failed: {err}")));
                event_loop.exit();
                return;
            }
        };
        let window = Arc::new(window);
        self.window = Some(Arc::clone(&window));

        let factory = match self.make_presenter.take() {
            Some(factory) => factory,
            None => {
                self.error = Some(UiError::Present(
                    "presenter factory already consumed".to_owned(),
                ));
                event_loop.exit();
                return;
            }
        };
        match factory(window, self.config.width, self.config.height) {
            Ok(presenter) => {
                self.presenter = Some(presenter);
            }
            Err(err) => {
                self.error = Some(err);
                event_loop.exit();
                return;
            }
        }
        self.request_redraw();
    }

    fn window_event(
        &mut self,
        event_loop: &ActiveEventLoop,
        _window_id: WindowId,
        event: WindowEvent,
    ) {
        match event {
            WindowEvent::CloseRequested => event_loop.exit(),
            WindowEvent::Resized(size) => {
                let mut failed = false;
                if let Some(presenter) = &self.presenter {
                    match presenter.resize(size.width, size.height) {
                        Ok(_) => {}
                        Err(err) => {
                            self.error = Some(err);
                            failed = true;
                        }
                    }
                }
                if failed {
                    event_loop.exit();
                } else {
                    self.request_redraw();
                }
            }
            WindowEvent::RedrawRequested => {
                self.delegate.tick(&mut self.state);
                let title = match self
                    .state
                    .active_tab()
                    .map(|tab| tab.title.trim())
                    .filter(|title| !title.is_empty())
                {
                    Some(title) => format!("{title} - Daisy"),
                    None => "Daisy".to_owned(),
                };
                if title != self.window_title {
                    self.window_title = title.clone();
                    if let Some(window) = &self.window {
                        window.set_title(&title);
                    }
                }
                let viewport = self.viewport_size();
                let frame = self.delegate.build_frame(&self.state, viewport);
                let unchanged = self.last_presented.as_ref() == Some(&frame.display_list);
                if !unchanged {
                    self.last_presented = Some(frame.display_list.clone());
                }
                if !unchanged {
                    if let Some(presenter) = &self.presenter {
                        if let Err(err) = presenter.present(&frame) {
                            self.error = Some(err);
                            event_loop.exit();
                        }
                    }
                }
            }
            WindowEvent::KeyboardInput {
                event: key_event, ..
            } if key_event.state == ElementState::Pressed => {
                self.handle_key_event(key_event);
                if self.error.is_some() {
                    event_loop.exit();
                }
            }
            WindowEvent::ModifiersChanged(modifiers) => {
                self.modifiers = modifiers.state();
            }
            WindowEvent::CursorMoved { position, .. } => {
                self.last_cursor = Some((position.x, position.y));
                if self.page_dragging {
                    self.delegate
                        .page_drag(&self.state, position.x as f32, position.y as f32);
                    self.request_redraw();
                }
            }
            WindowEvent::MouseInput {
                state: ElementState::Pressed,
                button: MouseButton::Left,
                ..
            } => {
                self.handle_left_click();
                if self.error.is_some() {
                    event_loop.exit();
                }
            }
            WindowEvent::MouseInput {
                state: ElementState::Released,
                button: MouseButton::Left,
                ..
            } => {
                if self.page_dragging {
                    self.page_dragging = false;
                    let (x, y) = self.last_cursor.unwrap_or((0.0, 0.0));
                    self.delegate.page_release(&self.state, x as f32, y as f32);
                }
                self.finish_tab_drag();
                self.request_redraw();
            }
            WindowEvent::MouseInput {
                state: ElementState::Pressed,
                button: MouseButton::Middle,
                ..
            } => {
                self.handle_middle_click();
                if self.error.is_some() {
                    event_loop.exit();
                }
            }
            WindowEvent::MouseWheel { delta, .. } => {
                // Positive LineDelta y means wheel-up: content scrolls
                // up, so the offset delta passed on is negated.
                let dy = match delta {
                    MouseScrollDelta::LineDelta(_, y) => y * 40.0,
                    MouseScrollDelta::PixelDelta(position) => position.y as f32,
                };
                self.delegate.scroll(&self.state, -dy);
                self.request_redraw();
            }
            WindowEvent::ScaleFactorChanged { .. } => {
                // A Resized event with the new inner size follows.
                self.request_redraw();
            }
            _ => {}
        }
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        self.delegate.tick(&mut self.state);
        if self.delegate.wants_redraw() {
            self.request_redraw();
            event_loop.set_control_flow(ControlFlow::WaitUntil(
                Instant::now() + Duration::from_millis(6),
            ));
        } else {
            event_loop.set_control_flow(ControlFlow::Wait);
        }
        if self.error.is_some() {
            event_loop.exit();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chrome::chrome_geometry;
    use crate::mock::MockNavTransport;
    use browser_core::Url;

    fn test_handler(
        state: UiState,
        width: u32,
        height: u32,
    ) -> (WindowHandler<()>, Arc<MockNavTransport>) {
        let transport = Arc::new(MockNavTransport::new());
        let nav_transport: Arc<dyn NavTransport> = transport.clone();
        let handler = WindowHandler {
            config: WindowConfig {
                width,
                height,
                ..WindowConfig::default()
            },
            error: None,
            state,
            transport: nav_transport,
            delegate: Box::new(BasicDelegate),
            make_presenter: None::<()>,
            presenter: None,
            window: None,
            editor: AddressBarEditor::new(),
            modifiers: ModifiersState::default(),
            last_cursor: None,
            page_dragging: false,
            drag_tab: None,
            window_title: "Daisy".to_owned(),
            last_presented: None,
        };
        (handler, transport)
    }

    fn click_center(handler: &mut WindowHandler<()>, rect: browser_core::Rect) {
        let x = rect.x + rect.width / 2.0;
        let y = rect.y + rect.height / 2.0;
        handler.last_cursor = Some((x as f64, y as f64));
        handler.handle_left_click();
    }

    #[test]
    fn config_defaults_to_transparent_glass() {
        let config = WindowConfig::default();
        assert_eq!(config.title, "Daisy");
        assert_eq!(config.width, 1280);
        assert_eq!(config.height, 800);
        assert!(config.transparent);
    }

    #[test]
    fn basic_delegate_builds_chrome_frame() {
        let url = Url::parse("https://example.com/").ok();
        let mut state = UiState::new();
        let id = state.open_tab(url);
        let mut delegate = BasicDelegate;
        let frame = delegate.build_frame(&state, Size::new(800.0, 600.0));
        assert!(!frame.display_list.is_empty());
        assert_eq!(frame.tab, id);
        assert_eq!(frame.scroll.viewport_height, 600.0);
        assert_eq!(frame.scroll.content_height, 600.0);
    }

    #[test]
    fn basic_delegate_without_tab_uses_zero_id() {
        let mut delegate = BasicDelegate;
        let state = UiState::new();
        let frame = delegate.build_frame(&state, Size::new(800.0, 600.0));
        assert_eq!(frame.tab, TabId::new(0));
        assert!(!frame.display_list.is_empty());
    }

    #[test]
    fn logical_key_conversion_covers_shortcuts_and_text() {
        assert_eq!(
            logical_key_to_str(&Key::Named(NamedKey::F5)),
            "F5".to_owned()
        );
        assert_eq!(
            logical_key_to_str(&Key::Named(NamedKey::F12)),
            "F12".to_owned()
        );
        assert_eq!(
            logical_key_to_str(&Key::Named(NamedKey::ArrowLeft)),
            "ArrowLeft".to_owned()
        );
        assert_eq!(
            logical_key_to_str(&Key::Named(NamedKey::Enter)),
            "Enter".to_owned()
        );
        assert_eq!(
            logical_key_to_str(&Key::Character("a".into())),
            "a".to_owned()
        );
        assert_eq!(
            logical_key_to_str(&Key::Named(NamedKey::Escape)),
            "Escape".to_owned()
        );
    }

    #[test]
    fn chrome_control_hits_map_to_phase9_actions() {
        let tab = TabId::new(5);
        assert_eq!(
            chrome_control_action(ChromeHit::BlockerToggle, None, false),
            Some(UiAction::ToggleBlocker)
        );
        assert_eq!(
            chrome_control_action(ChromeHit::PrivateBadge, None, false),
            Some(UiAction::TogglePrivate)
        );
        assert_eq!(
            chrome_control_action(ChromeHit::CrashReload, None, false),
            Some(UiAction::ReloadCrashedTab)
        );
        assert_eq!(
            chrome_control_action(ChromeHit::Tab(tab), None, false),
            Some(UiAction::ActivateTab { tab })
        );
        assert_eq!(
            chrome_control_action(ChromeHit::TabClose(tab), None, false),
            Some(UiAction::CloseTab { tab })
        );
        assert_eq!(
            chrome_control_action(ChromeHit::ErrorReload, None, false),
            Some(UiAction::ReloadCrashedTab)
        );

        let kind = PermissionKind::ClipboardRead;
        assert_eq!(
            chrome_control_action(ChromeHit::PermissionAllow, Some(kind), false),
            Some(UiAction::PermissionDecision { kind, allow: true })
        );
        assert_eq!(
            chrome_control_action(ChromeHit::PermissionDeny, Some(kind), false),
            Some(UiAction::PermissionDecision { kind, allow: false })
        );
        assert_eq!(
            chrome_control_action(ChromeHit::PermissionAllow, None, false),
            None
        );
        assert_eq!(
            chrome_control_action(ChromeHit::PermissionPanel, Some(kind), false),
            None
        );
        assert_eq!(
            chrome_control_action(ChromeHit::SecurityStatus, None, false),
            None
        );
        assert_eq!(
            chrome_control_action(ChromeHit::ReaderToggle, None, false),
            Some(UiAction::ToggleReader)
        );
        assert_eq!(
            chrome_control_action(ChromeHit::FindNext, None, false),
            Some(UiAction::FindNext)
        );
        assert_eq!(
            chrome_control_action(ChromeHit::FindPrevious, None, false),
            Some(UiAction::FindPrevious)
        );
        assert_eq!(
            chrome_control_action(ChromeHit::FindClose, None, false),
            Some(UiAction::FindClose)
        );
        assert_eq!(
            chrome_control_action(ChromeHit::BookmarkClose, None, false),
            Some(UiAction::ToggleBookmarks)
        );
        assert_eq!(
            chrome_control_action(ChromeHit::HistoryClose, None, false),
            Some(UiAction::ToggleHistory)
        );
    }

    #[test]
    fn clicks_route_phase9_controls_to_actions() {
        let mut state = UiState::new();
        state.open_tab(None);
        let viewport = Size::new(800.0, 600.0);
        let (mut handler, transport) = test_handler(state, 800, 600);

        let geometry = chrome_geometry(&handler.state, viewport);
        click_center(&mut handler, geometry.blocker_toggle);

        handler.state.security_mut().permission = Some(PermissionKind::Download);
        let geometry = chrome_geometry(&handler.state, viewport);
        click_center(&mut handler, geometry.permission_allow);

        handler.state.security_mut().permission = None;
        handler.state.security_mut().tab_crashed = true;
        let geometry = chrome_geometry(&handler.state, viewport);
        click_center(&mut handler, geometry.crash_reload);

        assert_eq!(
            transport.actions(),
            vec![
                UiAction::ToggleBlocker,
                UiAction::PermissionDecision {
                    kind: PermissionKind::Download,
                    allow: true,
                },
                UiAction::ReloadCrashedTab,
            ]
        );
    }

    #[test]
    fn tab_close_and_error_reload_clicks_route_to_actions() {
        let mut state = UiState::new();
        let first = state.open_tab(None);
        let second = state.open_tab(None);
        let viewport = Size::new(800.0, 600.0);
        let (mut handler, transport) = test_handler(state, 800, 600);

        let geometry = chrome_geometry(&handler.state, viewport);
        let first_close = geometry
            .tab_close_rects
            .iter()
            .find_map(|(tab_id, rect)| (*tab_id == first).then_some(*rect))
            .unwrap_or_default();
        assert!(first_close.width > 0.0);
        click_center(&mut handler, first_close);
        // Closing the inactive tab must not activate it first.
        assert_eq!(handler.state.active_tab_id(), Some(second));
        assert_eq!(handler.state.tab_count(), 1);

        handler.state.security_mut().load_error = Some("failed".to_owned());
        let geometry = chrome_geometry(&handler.state, viewport);
        click_center(&mut handler, geometry.error_reload);

        assert_eq!(
            transport.actions(),
            vec![
                UiAction::CloseTab { tab: first },
                UiAction::ReloadCrashedTab,
            ]
        );
    }

    #[test]
    fn desktop_app_id_is_stable() {
        assert_eq!(DESKTOP_APP_ID, "com.afrizal1211.Browser");
    }

    #[test]
    fn zoom_actions_update_daily_state() {
        let mut state = UiState::new();
        state.open_tab(None);
        let (mut handler, transport) = test_handler(state, 800, 600);
        handler.apply_action(UiAction::ZoomIn);
        assert_eq!(handler.state.daily().zoom_percent, 110);
        handler.apply_action(UiAction::ZoomIn);
        assert_eq!(handler.state.daily().zoom_percent, 120);
        handler.apply_action(UiAction::ZoomOut);
        assert_eq!(handler.state.daily().zoom_percent, 110);
        handler.apply_action(UiAction::ZoomReset);
        assert_eq!(handler.state.daily().zoom_percent, 100);
        handler.state.daily_mut().zoom_percent = ZOOM_MAX_PERCENT;
        handler.apply_action(UiAction::ZoomIn);
        assert_eq!(handler.state.daily().zoom_percent, ZOOM_MAX_PERCENT);
        handler.state.daily_mut().zoom_percent = 0;
        handler.apply_action(UiAction::ZoomOut);
        assert_eq!(handler.state.daily().zoom_percent, ZOOM_MIN_PERCENT);
        assert_eq!(
            transport.actions(),
            vec![
                UiAction::ZoomIn,
                UiAction::ZoomIn,
                UiAction::ZoomOut,
                UiAction::ZoomReset,
                UiAction::ZoomIn,
                UiAction::ZoomOut,
            ]
        );
    }

    #[test]
    fn daily_toggles_flip_state() {
        let mut state = UiState::new();
        state.open_tab(None);
        let (mut handler, _transport) = test_handler(state, 800, 600);
        handler.apply_action(UiAction::ToggleHistory);
        assert!(handler.state.daily().history_open);
        handler.apply_action(UiAction::ToggleHistory);
        assert!(!handler.state.daily().history_open);
        handler.apply_action(UiAction::ToggleBookmarks);
        assert!(handler.state.daily().bookmarks_open);
        handler.apply_action(UiAction::ToggleReader);
        assert!(handler.state.daily().reader_mode);
    }

    #[test]
    fn find_bar_keys_edit_and_navigate() {
        let mut state = UiState::new();
        state.open_tab(None);
        {
            let find = &mut state.daily_mut().find;
            find.open();
            find.matches = 3;
        }
        let (mut handler, transport) = test_handler(state, 800, 600);
        assert!(handler.handle_find_key("r", false, false, false));
        assert!(handler.handle_find_key("u", false, false, false));
        assert_eq!(handler.state.daily().find.query, "ru");
        assert!(handler.handle_find_key("Backspace", false, false, false));
        assert_eq!(handler.state.daily().find.query, "r");
        assert!(handler.handle_find_key("Enter", false, false, false));
        assert_eq!(handler.state.daily().find.active, 1);
        assert!(handler.handle_find_key("Enter", false, false, true));
        assert_eq!(handler.state.daily().find.active, 0);
        assert!(handler.handle_find_key("Escape", false, false, false));
        assert!(!handler.state.daily().find.visible);
        assert_eq!(
            transport.actions(),
            vec![
                UiAction::FindNext,
                UiAction::FindPrevious,
                UiAction::FindClose,
            ]
        );
    }

    #[test]
    fn middle_click_closes_tab() {
        let mut state = UiState::new();
        let first = state.open_tab(None);
        let second = state.open_tab(None);
        let (mut handler, transport) = test_handler(state, 800, 600);
        // Two tabs are 200 px wide each, so x = 300 hits the second.
        handler.last_cursor = Some((300.0, 10.0));
        handler.handle_middle_click();
        assert_eq!(handler.state.tab_count(), 1);
        assert_eq!(handler.state.active_tab_id(), Some(first));
        assert_eq!(
            transport.actions(),
            vec![UiAction::CloseTab { tab: second }]
        );
    }

    #[test]
    fn middle_click_suggestion_opens_new_tab() {
        let mut state = UiState::new();
        state.open_tab(None);
        state.set_focus(ChromeFocus::AddressBar);
        state.daily_mut().omnibox_suggestions = vec!["rust language".to_owned()];
        let (mut handler, transport) = test_handler(state, 800, 600);
        let geometry = chrome_geometry(&handler.state, Size::new(800.0, 600.0));
        handler.last_cursor = Some((
            (geometry.omnibox_suggestions.x + 4.0) as f64,
            (geometry.omnibox_suggestions.y + 15.0) as f64,
        ));
        handler.handle_middle_click();
        assert_eq!(handler.state.tab_count(), 2);
        assert!(matches!(
            transport.actions().as_slice(),
            [UiAction::NewTab { url: Some(_), .. }]
        ));
    }

    #[test]
    fn tab_drag_release_activates_target() {
        let mut state = UiState::new();
        let first = state.open_tab(None);
        let second = state.open_tab(None);
        assert!(state.activate_tab(first).is_ok());
        let (mut handler, transport) = test_handler(state, 800, 600);
        handler.drag_tab = Some(first);
        handler.last_cursor = Some((300.0, 10.0));
        handler.finish_tab_drag();
        assert_eq!(handler.state.active_tab_id(), Some(second));
        assert_eq!(
            transport.actions(),
            vec![UiAction::ActivateTab { tab: second }]
        );
        assert_eq!(handler.drag_tab, None);
    }

    #[test]
    fn security_status_click_toggles_tls_info() {
        let mut state = UiState::new();
        state.open_tab(None);
        state.security_mut().tls_secure = true;
        let (mut handler, _transport) = test_handler(state, 800, 600);
        let viewport = Size::new(800.0, 600.0);
        let geometry = chrome_geometry(&handler.state, viewport);
        click_center(&mut handler, geometry.security_status);
        assert!(handler.state.daily().tls_info.is_some());
        let geometry = chrome_geometry(&handler.state, viewport);
        click_center(&mut handler, geometry.security_status);
        assert!(handler.state.daily().tls_info.is_none());
    }

    #[test]
    fn omnibox_suggestion_click_navigates() {
        let mut state = UiState::new();
        state.open_tab(None);
        state.set_focus(ChromeFocus::AddressBar);
        state.daily_mut().omnibox_suggestions = vec!["rust language".to_owned()];
        let (mut handler, transport) = test_handler(state, 800, 600);
        let geometry = chrome_geometry(&handler.state, Size::new(800.0, 600.0));
        handler.last_cursor = Some((
            (geometry.omnibox_suggestions.x + 4.0) as f64,
            (geometry.omnibox_suggestions.y + 15.0) as f64,
        ));
        handler.handle_left_click();
        assert_eq!(handler.state.focus(), ChromeFocus::Page);
        assert!(matches!(
            transport.actions().as_slice(),
            [UiAction::Navigate { .. }]
        ));
    }

    #[test]
    fn screenshot_action_dispatches() {
        let mut state = UiState::new();
        state.open_tab(None);
        let (mut handler, transport) = test_handler(state, 800, 600);
        handler.apply_action(UiAction::ExportScreenshot);
        assert_eq!(transport.actions(), vec![UiAction::ExportScreenshot]);
    }

    #[test]
    fn basic_delegate_applies_devtools_actions() {
        let mut state = UiState::new();
        let mut delegate = BasicDelegate;
        delegate.action(&mut state, &UiAction::ToggleDevTools);
        assert!(state.daily().devtools_open);
        delegate.action(
            &mut state,
            &UiAction::DevToolsTab {
                tab: crate::DevToolsTab::Console,
            },
        );
        assert_eq!(state.daily().devtools_tab, crate::DevToolsTab::Console);
        delegate.action(
            &mut state,
            &UiAction::DevToolsSelectNode {
                node: browser_core::NodeId::new(3),
            },
        );
        assert_eq!(
            state.daily().devtools_node,
            Some(browser_core::NodeId::new(3))
        );
        delegate.action(&mut state, &UiAction::ToggleDevTools);
        assert!(!state.daily().devtools_open);
    }

    #[test]
    fn chrome_control_hits_map_to_devtools_actions() {
        assert_eq!(
            chrome_control_action(ChromeHit::DevToolsClose, None, false),
            Some(UiAction::ToggleDevTools)
        );
        for tab in [
            crate::DevToolsTab::Elements,
            crate::DevToolsTab::Console,
            crate::DevToolsTab::Network,
        ] {
            assert_eq!(
                chrome_control_action(ChromeHit::DevToolsTab(tab), None, false),
                Some(UiAction::DevToolsTab { tab })
            );
        }
        let node = browser_core::NodeId::new(7);
        assert_eq!(
            chrome_control_action(ChromeHit::DevToolsNode(node), None, false),
            Some(UiAction::DevToolsSelectNode { node })
        );
        assert_eq!(
            chrome_control_action(ChromeHit::DevToolsDrawer, None, false),
            None
        );
    }

    #[test]
    fn f12_opens_and_closes_the_devtools_drawer() {
        let mut state = UiState::new();
        state.open_tab(None);
        let (mut handler, transport) = test_handler(state, 800, 600);

        assert!(handler.handle_devtools_key("F12", false, false, false));
        assert!(handler.state.daily().devtools_open);
        assert_eq!(transport.actions(), vec![UiAction::ToggleDevTools]);

        assert!(handler.handle_devtools_key("F12", false, false, false));
        assert!(!handler.state.daily().devtools_open);

        // Modified F12 is not a DevTools toggle.
        assert!(!handler.handle_devtools_key("F12", true, false, false));
        assert!(!handler.state.daily().devtools_open);
    }
}

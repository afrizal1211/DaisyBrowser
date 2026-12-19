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

use crate::chrome::{
    build_chrome_display_list, chrome_geometry, hit_test_chrome, reveal_active_tab,
    tab_strip_rects, ChromeHit, StripEntry,
};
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
    /// `viewport`, `x`, and `y` are logical pixels.
    fn content_click(&mut self, state: &UiState, viewport: Size, x: f32, y: f32);

    /// Primary button pressed on the page. Default preserves the
    /// legacy press-to-click behavior; apps with text selection
    /// override to defer the click until release.
    fn page_press(&mut self, state: &UiState, viewport: Size, x: f32, y: f32) {
        self.content_click(state, viewport, x, y);
    }

    /// Pointer dragged over the page while the primary button is held.
    fn page_drag(&mut self, _state: &UiState, _viewport: Size, _x: f32, _y: f32) {}

    /// Tab owning a page point, when pane routing differs from
    /// the active tab (split view). The handler activates it
    /// before `page_press` so focus routing stays unambiguous.
    fn page_focus_tab(&self, _state: &UiState, _viewport: Size, _x: f32, _y: f32) -> Option<TabId> {
        None
    }

    /// Primary button released on the page after `page_press`.
    fn page_release(&mut self, _state: &UiState, _viewport: Size, _x: f32, _y: f32) {}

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

    fn content_click(&mut self, _state: &UiState, _viewport: Size, _x: f32, _y: f32) {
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
        ChromeHit::TabGroup(_) => None,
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
/// window (shared via `Arc`; see module docs) and its physical
/// inner size (logical geometry is scaled at present time). It
/// must return the presenter that owns the surface/buffer for the
/// lifetime of the loop.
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
        scale_factor: 1.0,
        drag_tab: None,
        revealed_active: None,
        drag_start: None,
        dragging: false,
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
    /// Last known cursor position in physical pixels (converted
    /// to logical on use via `cursor_logical`).
    last_cursor: Option<(f64, f64)>,
    /// A page press is being tracked for drag selection.
    page_dragging: bool,
    /// Window scale factor (DPI): geometry/input are logical,
    /// presenter buffers stay physical.
    scale_factor: f64,
    /// Last OS window title pushed (avoids resetting it every frame).
    window_title: String,
    /// Last presented display list; identical frames skip repaint.
    last_presented: Option<browser_paint::DisplayList>,
    /// Tab where the current left-button drag started.
    drag_tab: Option<TabId>,
    /// Last active tab the strip was auto-revealed for.
    revealed_active: Option<TabId>,
    /// Logical cursor position where the tab drag started.
    drag_start: Option<(f32, f32)>,
    /// True once the drag passed the reorder threshold.
    dragging: bool,
}

/// Sanitizes a DPI scale factor (non-finite/non-positive -> 1.0).
fn sanitize_scale(scale: f64) -> f64 {
    if scale.is_finite() && scale > 0.0 {
        scale
    } else {
        1.0
    }
}

/// Scales every command by `scale` (logical -> physical pixels
/// for presentation; geometry/hit-testing stay logical).
fn scale_display_list(list: &browser_paint::DisplayList, scale: f32) -> browser_paint::DisplayList {
    use browser_paint::DisplayCommand;
    fn scaled_rect(rect: browser_core::Rect, scale: f32) -> browser_core::Rect {
        browser_core::Rect::new(
            rect.x * scale,
            rect.y * scale,
            rect.width * scale,
            rect.height * scale,
        )
    }
    let commands = list
        .commands()
        .iter()
        .map(|command| match command {
            DisplayCommand::RoundedRect {
                rect,
                radius,
                color,
            } => DisplayCommand::RoundedRect {
                rect: scaled_rect(*rect, scale),
                radius: radius * scale,
                color: *color,
            },
            DisplayCommand::RoundedRectRadii { rect, radii, color } => {
                DisplayCommand::RoundedRectRadii {
                    rect: scaled_rect(*rect, scale),
                    radii: radii.map(|r| r * scale),
                    color: *color,
                }
            }
            DisplayCommand::BorderSides {
                rect,
                widths,
                colors,
                radii,
            } => DisplayCommand::BorderSides {
                rect: scaled_rect(*rect, scale),
                widths: widths.map(|w| w * scale),
                colors: *colors,
                radii: radii.map(|r| r * scale),
            },
            DisplayCommand::BoxShadow {
                rect,
                radius,
                blur,
                color,
            } => DisplayCommand::BoxShadow {
                rect: scaled_rect(*rect, scale),
                radius: radius * scale,
                blur: blur * scale,
                color: *color,
            },
            DisplayCommand::TextRun {
                x,
                y,
                text,
                color,
                font_size,
            } => DisplayCommand::TextRun {
                x: x * scale,
                y: y * scale,
                text: text.clone(),
                color: *color,
                font_size: font_size * scale,
            },
            DisplayCommand::Image {
                dest,
                resource,
                opacity,
            } => DisplayCommand::Image {
                dest: scaled_rect(*dest, scale),
                resource: *resource,
                opacity: *opacity,
            },
            DisplayCommand::PushClip { rect } => DisplayCommand::PushClip {
                rect: scaled_rect(*rect, scale),
            },
            DisplayCommand::PopClip => DisplayCommand::PopClip,
            #[allow(unreachable_patterns)]
            other => other.clone(),
        })
        .collect();
    browser_paint::DisplayList::from_commands(commands)
}

impl<P> WindowHandler<P> {
    /// Sanitized DPI scale (falls back to 1.0).
    fn dpi_scale(&self) -> f32 {
        sanitize_scale(self.scale_factor) as f32
    }

    /// Current viewport size in logical (CSS) pixels: physical
    /// inner size divided by the DPI scale factor.
    fn viewport_size(&self) -> Size {
        match &self.window {
            Some(window) => {
                let size = window.inner_size();
                let scale = self.dpi_scale();
                Size::new(size.width as f32 / scale, size.height as f32 / scale)
            }
            None => Size::new(self.config.width as f32, self.config.height as f32),
        }
    }

    /// Last cursor position converted to logical pixels.
    fn cursor_logical(&self) -> Option<(f32, f32)> {
        let scale = self.dpi_scale() as f64;
        self.last_cursor
            .map(|(x, y)| ((x / scale) as f32, (y / scale) as f32))
    }

    /// Recomputes hover from the current cursor position, keeping
    /// only hits the chrome actually paints a hover state for.
    fn refresh_hover(&mut self) {
        let hit = match self.cursor_logical() {
            Some((x, y)) => match hit_test_chrome(&self.state, self.viewport_size(), x, y) {
                Some(
                    h @ (ChromeHit::Back
                    | ChromeHit::Forward
                    | ChromeHit::Reload
                    | ChromeHit::AddressBar
                    | ChromeHit::Tab(_)
                    | ChromeHit::TabClose(_)
                    | ChromeHit::TabGroup(_)
                    | ChromeHit::TabBarEmpty),
                ) => Some(h),
                _ => None,
            },
            None => None,
        };
        if hit != self.state.hover() {
            self.state.set_hover(hit);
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
            let viewport = self.viewport_size();
            self.delegate.content_click(&self.state, viewport, x, y);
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
                if self.state.focus() == ChromeFocus::AddressBar {
                    let text = self.state.address_bar_text().to_owned();
                    self.editor.set_text(&text);
                }
                if self.drag_tab == Some(*tab) {
                    self.cancel_tab_drag();
                }
            }
            UiAction::ActivateTab { tab } => {
                let _ = self.state.activate_tab(*tab);
                self.state.sync_address_bar_to_active();
                // Keep the editor buffer in step with the newly
                // active tab (Ctrl+Tab/Ctrl+digit while editing
                // must not write the old tab's text back).
                if self.state.focus() == ChromeFocus::AddressBar {
                    let text = self.state.address_bar_text().to_owned();
                    self.editor.set_text(&text);
                }
            }
            UiAction::SetBackend { backend } => self.state.set_backend(*backend),
            UiAction::ToggleTheme => self.state.toggle_theme(),
            UiAction::ToggleVerticalTabs => {
                let next = !self.state.vertical_tabs();
                self.state.set_vertical_tabs(next);
            }
            _ => {}
        }
        self.refresh_hover();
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

    /// Advances an in-progress tab drag: beyond the threshold the
    /// dragged tab reorders live under the cursor (insertion
    /// indicator painted from state); near the strip edges the
    /// strip auto-scrolls one step per move event.
    fn update_tab_drag(&mut self, x: f32, y: f32) {
        let Some(source) = self.drag_tab else {
            return;
        };
        let Some((start_x, start_y)) = self.drag_start else {
            return;
        };
        let vertical = self.state.vertical_tabs();
        if !self.dragging {
            let along = if vertical {
                (y - start_y).abs()
            } else {
                (x - start_x).abs()
            };
            if along <= 6.0 {
                return;
            }
            self.dragging = true;
        }
        let viewport = self.viewport_size();
        let geometry = chrome_geometry(&self.state, viewport);
        // Reorder only while the pointer is over the tab strip;
        // leaving it pauses (state kept for return).
        if vertical {
            if x > geometry.tab_bar.width {
                return;
            }
        } else if y > geometry.tab_bar.height {
            return;
        }
        if vertical {
            if y < 24.0 {
                let next = self.state.tab_scroll() - 32.0;
                self.state.set_tab_scroll(next);
            } else if y > viewport.height - 24.0 {
                let next = self.state.tab_scroll() + 32.0;
                self.state.set_tab_scroll(next);
            }
        } else if x < 24.0 {
            let next = self.state.tab_scroll() - 32.0;
            self.state.set_tab_scroll(next);
        } else if x > viewport.width - 24.0 {
            let next = self.state.tab_scroll() + 32.0;
            self.state.set_tab_scroll(next);
        }
        let Some(from) = self.state.tab_index(source) else {
            self.drag_tab = None;
            self.dragging = false;
            self.drag_start = None;
            self.state.set_drag_insert(None);
            return;
        };
        let slots = tab_strip_rects(&self.state, viewport);
        let mut insert_slot = slots.len();
        for (index, (_, rect)) in slots.iter().enumerate() {
            let before_center = if vertical {
                y < rect.y + rect.height / 2.0
            } else {
                x < rect.x + rect.width / 2.0
            };
            if before_center {
                insert_slot = index;
                break;
            }
        }
        // Strip-slot index -> tab-order index. Chips map to their
        // block's first member; past-the-end maps after the last
        // slot's block. Collapsed members stay addressable.
        let entry_order = |entry: StripEntry| match entry {
            StripEntry::Tab(id) => self.state.tab_index(id),
            StripEntry::Group(group) => self
                .state
                .group_tabs(group)
                .next()
                .and_then(|first| self.state.tab_index(first.id)),
        };
        let insert = if insert_slot < slots.len() {
            entry_order(slots[insert_slot].0).unwrap_or(from)
        } else if let Some((entry, _)) = slots.last() {
            entry_order(*entry).map_or(from, |i| i + 1)
        } else {
            from
        };
        let target = if insert > from { insert - 1 } else { insert };
        if target != from {
            let _ = self.state.move_tab(source, target);
        }
        // Indicator boundary in post-move coordinates: left edge
        // of the target slot when moving left, right edge (next
        // slot) when moving right.
        let boundary = if target > from { target + 1 } else { target };
        self.state.set_drag_insert(Some(boundary));
        self.request_redraw();
    }

    /// Clears any in-progress tab drag (cancel paths: pointer left,
    /// resize, dragged tab closed). Order changes already applied
    /// live stay applied.
    fn cancel_tab_drag(&mut self) {
        self.drag_tab = None;
        self.drag_start = None;
        self.dragging = false;
        self.state.set_drag_insert(None);
    }

    /// Finishes a tab drag on release. Beyond the threshold the
    /// live reorder already applied; below it, activates the tab
    /// under the cursor (legacy click semantics).
    fn finish_tab_drag(&mut self) {
        let Some(source) = self.drag_tab.take() else {
            return;
        };
        let was_dragging = self.dragging;
        self.dragging = false;
        self.drag_start = None;
        self.state.set_drag_insert(None);
        if was_dragging {
            return;
        }
        let Some((x, y)) = self.cursor_logical() else {
            return;
        };
        let viewport = self.viewport_size();
        let target = match hit_test_chrome(&self.state, viewport, x, y) {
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
        let (x, y) = match self.cursor_logical() {
            Some(position) => position,
            None => return,
        };
        let viewport = self.viewport_size();
        match hit_test_chrome(&self.state, viewport, x, y) {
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
            if self.dragging {
                self.cancel_tab_drag();
                self.request_redraw();
                return;
            }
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
        let (x, y) = match self.cursor_logical() {
            Some(position) => position,
            None => return,
        };
        let viewport = self.viewport_size();
        self.drag_tab = None;
        match hit_test_chrome(&self.state, viewport, x, y) {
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
                self.drag_start = Some((x, y));
                self.dragging = false;
                self.apply_action(UiAction::ActivateTab { tab });
            }
            Some(ChromeHit::TabGroup(group)) => {
                // Chip click expands the collapsed group.
                let _ = self.state.set_tab_group_collapsed(group, false);
                self.request_redraw();
            }
            Some(ChromeHit::Page) => {
                self.state.set_focus(ChromeFocus::Page);
                self.page_dragging = true;
                if let Some(tab) = self.delegate.page_focus_tab(&self.state, viewport, x, y) {
                    if self.state.active_tab_id() != Some(tab) {
                        self.apply_action(UiAction::ActivateTab { tab });
                    }
                }
                self.delegate.page_press(&self.state, viewport, x, y);
            }
            Some(ChromeHit::SecurityStatus) => self.toggle_tls_info(),
            Some(ChromeHit::TabBarEmpty) => {
                let tab = self.state.open_tab(None);
                self.apply_action(UiAction::NewTab { tab, url: None });
            }
            Some(ChromeHit::HistoryDrawer) => {
                let geometry = chrome_geometry(&self.state, viewport);
                let drawer = geometry.history_drawer;
                let index = ((y - drawer.y - crate::chrome::HISTORY_ROWS_TOP)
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
                let index = ((y - bar.y - crate::chrome::BOOKMARK_BAR_HEIGHT)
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
            .with_min_inner_size(LogicalSize::new(480.0, 320.0))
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
        self.scale_factor = sanitize_scale(window.scale_factor());
        let physical = window.inner_size();
        match factory(window, physical.width, physical.height) {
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
                self.last_presented = None;
                self.cancel_tab_drag();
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
                    let viewport = self.viewport_size();
                    reveal_active_tab(&mut self.state, viewport);
                    self.revealed_active = self.state.active_tab_id();
                    self.refresh_hover();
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
                if self.state.active_tab_id() != self.revealed_active {
                    reveal_active_tab(&mut self.state, viewport);
                    self.revealed_active = self.state.active_tab_id();
                }
                let frame = self.delegate.build_frame(&self.state, viewport);
                let unchanged = self.last_presented.as_ref() == Some(&frame.display_list);
                if !unchanged {
                    self.last_presented = Some(frame.display_list.clone());
                }
                if !unchanged {
                    if let Some(presenter) = &self.presenter {
                        let scale = self.dpi_scale();
                        let scaled_owner;
                        let present_frame = if (scale - 1.0).abs() > f32::EPSILON {
                            scaled_owner = PageSurfaceData {
                                tab: frame.tab,
                                scroll: frame.scroll,
                                images: frame.images.clone(),
                                display_list: scale_display_list(&frame.display_list, scale),
                            };
                            &scaled_owner
                        } else {
                            &frame
                        };
                        if let Err(err) = presenter.present(present_frame) {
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
                let before = self.state.hover();
                self.refresh_hover();
                if self.drag_tab.is_some() {
                    if let Some((lx, ly)) = self.cursor_logical() {
                        self.update_tab_drag(lx, ly);
                    }
                }
                if self.page_dragging {
                    if let Some((lx, ly)) = self.cursor_logical() {
                        let viewport = self.viewport_size();
                        self.delegate.page_drag(&self.state, viewport, lx, ly);
                    }
                }
                if self.state.hover() != before {
                    self.request_redraw();
                }
            }
            WindowEvent::CursorLeft { .. } => {
                self.last_cursor = None;
                self.cancel_tab_drag();
                self.page_dragging = false;
                if self.state.hover().is_some() {
                    self.state.set_hover(None);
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
                    if let Some((lx, ly)) = self.cursor_logical() {
                        let viewport = self.viewport_size();
                        self.delegate.page_release(&self.state, viewport, lx, ly);
                    }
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
                    MouseScrollDelta::PixelDelta(position) => position.y as f32 / self.dpi_scale(),
                };
                let over_tabs = self.cursor_logical().is_some_and(|(x, y)| {
                    matches!(
                        hit_test_chrome(&self.state, self.viewport_size(), x, y),
                        Some(ChromeHit::Tab(_)) | Some(ChromeHit::TabBarEmpty)
                    )
                });
                if over_tabs {
                    let next = self.state.tab_scroll() - dy;
                    self.state.set_tab_scroll(next);
                } else {
                    self.delegate.scroll(&self.state, -dy);
                }
                self.request_redraw();
            }
            WindowEvent::ScaleFactorChanged {
                scale_factor,
                mut inner_size_writer,
            } => {
                let logical = self.viewport_size();
                let new_scale = sanitize_scale(scale_factor);
                self.scale_factor = new_scale;
                let width = (logical.width as f64 * new_scale).round().max(1.0) as u32;
                let height = (logical.height as f64 * new_scale).round().max(1.0) as u32;
                let _ = inner_size_writer
                    .request_inner_size(winit::dpi::PhysicalSize::new(width, height));
                if let Some(presenter) = &self.presenter {
                    if let Err(err) = presenter.resize(width, height) {
                        self.error = Some(err);
                        event_loop.exit();
                    }
                }
                // Logical frames stay identical across scale changes;
                // drop the present cache so the new physical buffer
                // is repainted at the new scale.
                self.last_presented = None;
                self.refresh_hover();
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
            scale_factor: 1.0,
            drag_tab: None,
            revealed_active: None,
            drag_start: None,
            dragging: false,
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
    fn dpi_scale_sanitizes_and_display_list_scales() {
        assert_eq!(sanitize_scale(1.5), 1.5);
        assert_eq!(sanitize_scale(0.0), 1.0);
        assert_eq!(sanitize_scale(f64::NAN), 1.0);
        assert_eq!(sanitize_scale(-2.0), 1.0);

        use browser_paint::DisplayCommand;
        let color = browser_core::Color::from_rgba(1, 2, 3, 255);
        let list = browser_paint::DisplayList::from_commands(vec![
            DisplayCommand::RoundedRect {
                rect: browser_core::Rect::new(10.0, 20.0, 30.0, 40.0),
                radius: 4.0,
                color,
            },
            DisplayCommand::RoundedRectRadii {
                rect: browser_core::Rect::new(0.0, 0.0, 10.0, 10.0),
                radii: [1.0, 2.0, 3.0, 4.0],
                color,
            },
            DisplayCommand::BorderSides {
                rect: browser_core::Rect::new(5.0, 5.0, 20.0, 20.0),
                widths: [1.0, 2.0, 1.0, 2.0],
                colors: [color; 4],
                radii: [2.0; 4],
            },
            DisplayCommand::BoxShadow {
                rect: browser_core::Rect::new(0.0, 0.0, 8.0, 8.0),
                radius: 2.0,
                blur: 6.0,
                color,
            },
            DisplayCommand::TextRun {
                x: 7.0,
                y: 9.0,
                text: "hi".to_owned(),
                color,
                font_size: 16.0,
            },
            DisplayCommand::Image {
                dest: browser_core::Rect::new(1.0, 2.0, 3.0, 4.0),
                resource: browser_core::ResourceId::new(7),
                opacity: 0.5,
            },
            DisplayCommand::PushClip {
                rect: browser_core::Rect::new(0.0, 0.0, 100.0, 50.0),
            },
            DisplayCommand::PopClip,
        ]);
        let scaled = scale_display_list(&list, 2.0);
        let cmds = scaled.commands();
        assert_eq!(
            cmds[0],
            DisplayCommand::RoundedRect {
                rect: browser_core::Rect::new(20.0, 40.0, 60.0, 80.0),
                radius: 8.0,
                color,
            }
        );
        assert_eq!(
            cmds[1],
            DisplayCommand::RoundedRectRadii {
                rect: browser_core::Rect::new(0.0, 0.0, 20.0, 20.0),
                radii: [2.0, 4.0, 6.0, 8.0],
                color,
            }
        );
        assert_eq!(
            cmds[2],
            DisplayCommand::BorderSides {
                rect: browser_core::Rect::new(10.0, 10.0, 40.0, 40.0),
                widths: [2.0, 4.0, 2.0, 4.0],
                colors: [color; 4],
                radii: [4.0; 4],
            }
        );
        assert_eq!(
            cmds[3],
            DisplayCommand::BoxShadow {
                rect: browser_core::Rect::new(0.0, 0.0, 16.0, 16.0),
                radius: 4.0,
                blur: 12.0,
                color,
            }
        );
        assert_eq!(
            cmds[4],
            DisplayCommand::TextRun {
                x: 14.0,
                y: 18.0,
                text: "hi".to_owned(),
                color,
                font_size: 32.0,
            }
        );
        assert_eq!(
            cmds[5],
            DisplayCommand::Image {
                dest: browser_core::Rect::new(2.0, 4.0, 6.0, 8.0),
                resource: browser_core::ResourceId::new(7),
                opacity: 0.5,
            }
        );
        assert_eq!(
            cmds[6],
            DisplayCommand::PushClip {
                rect: browser_core::Rect::new(0.0, 0.0, 200.0, 100.0),
            }
        );
        assert_eq!(cmds[7], DisplayCommand::PopClip);
    }

    #[test]
    fn desktop_app_id_is_stable() {
        assert_eq!(DESKTOP_APP_ID, "com.afrizal1211.Daisy");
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
    fn vertical_tab_drag_reorders_by_y() {
        let mut state = UiState::new();
        let first = state.open_tab(None);
        let second = state.open_tab(None);
        let third = state.open_tab(None);
        assert!(state.activate_tab(first).is_ok());
        state.set_vertical_tabs(true);
        let (mut handler, _transport) = test_handler(state, 800, 600);
        let viewport = Size::new(800.0, 600.0);
        let rects = crate::chrome::tab_rects(&handler.state, viewport);
        let center =
            |rect: browser_core::Rect| (rect.x + rect.width / 2.0, rect.y + rect.height / 2.0);
        let (fx, fy) = center(rects[0].1);
        handler.last_cursor = Some((fx as f64, fy as f64));
        handler.handle_left_click();
        assert_eq!(handler.state.active_tab_id(), Some(first));

        // Sub-threshold vertical move: no reorder.
        handler.update_tab_drag(fx, fy + 3.0);
        assert!(!handler.dragging);
        assert_eq!(
            handler.state.tabs().map(|t| t.id).collect::<Vec<_>>(),
            vec![first, second, third]
        );

        // Drag first tab down past the third tab's center: ends last.
        let (tx, ty) = center(rects[2].1);
        handler.last_cursor = Some((tx as f64, ty as f64));
        handler.update_tab_drag(tx, ty);
        assert!(handler.dragging);
        assert_eq!(
            handler.state.tabs().map(|t| t.id).collect::<Vec<_>>(),
            vec![second, third, first]
        );

        // Horizontal movement alone does not reorder in vertical mode.
        handler.update_tab_drag(tx + 100.0, ty);
        assert_eq!(
            handler.state.tabs().map(|t| t.id).collect::<Vec<_>>(),
            vec![second, third, first]
        );
    }

    #[test]
    fn tab_drag_past_threshold_reorders_without_activation() {
        let mut state = UiState::new();
        let first = state.open_tab(None);
        let second = state.open_tab(None);
        let third = state.open_tab(None);
        assert!(state.activate_tab(first).is_ok());
        let (mut handler, transport) = test_handler(state, 800, 600);
        let viewport = Size::new(800.0, 600.0);
        let rects = crate::chrome::tab_rects(&handler.state, viewport);
        let center =
            |rect: browser_core::Rect| (rect.x + rect.width / 2.0, rect.y + rect.height / 2.0);
        let (fx, fy) = center(rects[0].1);
        handler.last_cursor = Some((fx as f64, fy as f64));
        handler.handle_left_click();
        // Press activated the first tab (existing behavior).
        assert_eq!(handler.state.active_tab_id(), Some(first));
        let actions_after_press = transport.actions().len();

        // Sub-threshold move: no reorder yet.
        handler.update_tab_drag(fx + 3.0, fy);
        assert_eq!(
            handler.state.tabs().map(|t| t.id).collect::<Vec<_>>(),
            vec![first, second, third]
        );
        assert!(!handler.dragging);

        // Drag to the third tab's center: first tab moves to the end.
        let (tx, ty) = center(rects[2].1);
        handler.last_cursor = Some((tx as f64, ty as f64));
        handler.update_tab_drag(tx, ty);
        assert!(handler.dragging);
        assert_eq!(
            handler.state.tabs().map(|t| t.id).collect::<Vec<_>>(),
            vec![second, third, first]
        );
        assert_eq!(handler.state.active_tab_id(), Some(first));
        assert_eq!(handler.state.drag_insert(), Some(3));

        // Release after a real drag: no extra activation dispatch,
        // drag state cleared, identity/order preserved.
        handler.finish_tab_drag();
        assert_eq!(transport.actions().len(), actions_after_press);
        assert_eq!(handler.drag_tab, None);
        assert_eq!(handler.state.drag_insert(), None);
        assert_eq!(
            handler.state.tabs().map(|t| t.id).collect::<Vec<_>>(),
            vec![second, third, first]
        );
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

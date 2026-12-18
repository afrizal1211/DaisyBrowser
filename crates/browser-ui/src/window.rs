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

use browser_core::{PermissionKind, Size, TabId, Url};
use winit::application::ApplicationHandler;
use winit::dpi::LogicalSize;
use winit::event::{ElementState, MouseButton, MouseScrollDelta, WindowEvent};
use winit::event_loop::{ActiveEventLoop, EventLoop};
use winit::keyboard::{Key, ModifiersState, NamedKey};
use winit::window::{Window, WindowId};

use crate::chrome::{build_chrome_display_list, hit_test_chrome, ChromeHit};
use crate::input::{cycle_tab, shortcut_action, AddressBarEditor, AddressBarKeyOutcome};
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
            title: "Browser".to_owned(),
            width: 1280,
            height: 800,
            transparent: true,
        }
    }
}

/// App-side frame and input hooks driven by the window loop.
pub trait WindowDelegate: Send {
    /// Builds the surface to present for one frame.
    fn build_frame(&mut self, state: &UiState, viewport: Size) -> PageSurfaceData;

    /// Handles a click on the page surface at viewport coordinates.
    fn content_click(&mut self, state: &UiState, x: f32, y: f32);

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

    /// Per-pump hook: poll worker channels, advance animations.
    fn tick(&mut self, _state: &mut UiState) {}
}

/// Minimal delegate: presents chrome only, ignores page input.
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

    fn action(&mut self, _state: &mut UiState, _action: &UiAction) {
        // The window loop applies local state transitions itself.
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
        _ => String::new(),
    }
}

/// Maps a chrome hit to the action it emits, when the hit is a control.
///
/// Address-bar and page hits are handled by the caller because they
/// change focus or forward coordinates instead of dispatching.
fn chrome_control_action(hit: ChromeHit, permission: Option<PermissionKind>) -> Option<UiAction> {
    match hit {
        ChromeHit::Back => Some(UiAction::GoBack),
        ChromeHit::Forward => Some(UiAction::GoForward),
        ChromeHit::Reload => Some(UiAction::Reload),
        ChromeHit::Tab(tab) => Some(UiAction::ActivateTab { tab }),
        ChromeHit::BlockerToggle => Some(UiAction::ToggleBlocker),
        ChromeHit::PrivateBadge => Some(UiAction::TogglePrivate),
        ChromeHit::PermissionAllow => {
            permission.map(|kind| UiAction::PermissionDecision { kind, allow: true })
        }
        ChromeHit::PermissionDeny => {
            permission.map(|kind| UiAction::PermissionDecision { kind, allow: false })
        }
        ChromeHit::CrashReload => Some(UiAction::ReloadCrashedTab),
        ChromeHit::TabBarEmpty
        | ChromeHit::AddressBar
        | ChromeHit::SecurityStatus
        | ChromeHit::PermissionPanel
        | ChromeHit::StatusBar
        | ChromeHit::ToolbarEmpty
        | ChromeHit::Page => None,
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
            UiAction::NewTab { url } => {
                self.state.open_tab(url.clone());
            }
            UiAction::CloseTab { tab } => {
                let _ = self.state.close_tab(*tab);
            }
            UiAction::ActivateTab { tab } => {
                let _ = self.state.activate_tab(*tab);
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
            }
            UiShortcut::NextTab => {
                let _ = cycle_tab(&mut self.state, true);
            }
            UiShortcut::PreviousTab => {
                let _ = cycle_tab(&mut self.state, false);
            }
            other => {
                if let Some(action) = shortcut_action(other, self.state.active_tab_id()) {
                    self.apply_action(action);
                }
            }
        }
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

        if self.state.focus() == ChromeFocus::AddressBar {
            match self.editor.handle_key(&key_str, ctrl, alt, shift) {
                AddressBarKeyOutcome::Edited => {
                    let text = self.editor.text().to_owned();
                    self.state.set_address_bar_text(text);
                }
                AddressBarKeyOutcome::Submit(text) => {
                    self.state.set_focus(ChromeFocus::Page);
                    let parsed =
                        Url::parse(&text).or_else(|_| Url::parse(&format!("https://{text}")));
                    if let Ok(url) = parsed {
                        self.apply_action(UiAction::Navigate { url });
                    }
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
        match hit_test_chrome(&self.state, viewport, x as f32, y as f32) {
            Some(ChromeHit::AddressBar) => {
                self.state.set_focus(ChromeFocus::AddressBar);
                let text = self.state.address_bar_text().to_owned();
                self.editor.set_text(&text);
            }
            Some(ChromeHit::Page) => {
                self.delegate.content_click(&self.state, x as f32, y as f32);
            }
            Some(hit) => {
                let permission = self.state.security().permission;
                if let Some(action) = chrome_control_action(hit, permission) {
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
        let attributes = Window::default_attributes()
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
                let viewport = self.viewport_size();
                let frame = self.delegate.build_frame(&self.state, viewport);
                if let Some(presenter) = &self.presenter {
                    if let Err(err) = presenter.present(&frame) {
                        self.error = Some(err);
                        event_loop.exit();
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
        // Skeleton pump: tick the delegate and request a redraw every
        // pass. Production code should switch the control flow to
        // Wait/Poll with a deadline instead of redrawing continuously.
        self.delegate.tick(&mut self.state);
        self.request_redraw();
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
        assert_eq!(config.title, "Browser");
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
            String::new()
        );
    }

    #[test]
    fn chrome_control_hits_map_to_phase9_actions() {
        let tab = TabId::new(5);
        assert_eq!(
            chrome_control_action(ChromeHit::BlockerToggle, None),
            Some(UiAction::ToggleBlocker)
        );
        assert_eq!(
            chrome_control_action(ChromeHit::PrivateBadge, None),
            Some(UiAction::TogglePrivate)
        );
        assert_eq!(
            chrome_control_action(ChromeHit::CrashReload, None),
            Some(UiAction::ReloadCrashedTab)
        );
        assert_eq!(
            chrome_control_action(ChromeHit::Tab(tab), None),
            Some(UiAction::ActivateTab { tab })
        );

        let kind = PermissionKind::ClipboardRead;
        assert_eq!(
            chrome_control_action(ChromeHit::PermissionAllow, Some(kind)),
            Some(UiAction::PermissionDecision { kind, allow: true })
        );
        assert_eq!(
            chrome_control_action(ChromeHit::PermissionDeny, Some(kind)),
            Some(UiAction::PermissionDecision { kind, allow: false })
        );
        assert_eq!(
            chrome_control_action(ChromeHit::PermissionAllow, None),
            None
        );
        assert_eq!(
            chrome_control_action(ChromeHit::PermissionPanel, Some(kind)),
            None
        );
        assert_eq!(chrome_control_action(ChromeHit::SecurityStatus, None), None);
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
}

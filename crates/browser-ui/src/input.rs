//! Address-bar text editing and keyboard shortcut dispatch.
//!
//! The editor is a plain string plus a byte-index cursor and an
//! optional selection anchor. All cursor movements stay on UTF-8
//! character boundaries.

use browser_core::TabId;

use crate::{UiAction, UiError, UiShortcut, UiState};

/// Single-line address-bar editor state.
#[derive(Clone, Debug, Default)]
pub struct AddressBarEditor {
    /// Edited text.
    text: String,
    /// Cursor as a byte index into `text` (always a char boundary).
    cursor: usize,
    /// Selection anchor as a byte index, when a selection exists.
    anchor: Option<usize>,
}

/// Result of routing one key through [`AddressBarEditor::handle_key`].
#[derive(Clone, Debug, PartialEq)]
pub enum AddressBarKeyOutcome {
    /// Text or selection changed.
    Edited,
    /// Enter was pressed; carries the text to navigate to.
    Submit(String),
    /// A global shortcut matched; the caller handles it.
    Shortcut(UiShortcut),
    /// Key had no effect in the editor.
    Ignored,
}

/// Byte index of the character boundary before `cursor`.
fn prev_boundary(text: &str, cursor: usize) -> usize {
    match text[..cursor.min(text.len())].char_indices().next_back() {
        Some((index, _)) => index,
        None => 0,
    }
}

/// Byte index of the character boundary after `cursor`.
fn next_boundary(text: &str, cursor: usize) -> usize {
    let start = cursor.min(text.len());
    match text[start..].char_indices().nth(1) {
        Some((index, _)) => start + index,
        None => text.len(),
    }
}

impl AddressBarEditor {
    /// Creates an empty editor.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Current text.
    #[must_use]
    pub fn text(&self) -> &str {
        &self.text
    }

    /// Cursor byte index.
    #[must_use]
    pub const fn cursor(&self) -> usize {
        self.cursor
    }

    /// Replaces the text; the cursor moves to the end and any
    /// selection is cleared.
    pub fn set_text(&mut self, text: &str) {
        self.text = text.to_owned();
        self.cursor = self.text.len();
        self.anchor = None;
    }

    /// Clears text and selection; the cursor returns to zero.
    pub fn clear(&mut self) {
        self.text.clear();
        self.cursor = 0;
        self.anchor = None;
    }

    /// Selects the whole text (anchor at start, cursor at end).
    pub fn select_all(&mut self) {
        self.anchor = Some(0);
        self.cursor = self.text.len();
    }

    /// Ordered `(start, end)` selection range, when non-empty.
    fn selection_range(&self) -> Option<(usize, usize)> {
        match self.anchor {
            Some(anchor) if anchor != self.cursor => {
                Some((anchor.min(self.cursor), anchor.max(self.cursor)))
            }
            _ => None,
        }
    }

    /// Returns true when a non-empty selection exists.
    #[must_use]
    pub fn has_selection(&self) -> bool {
        self.selection_range().is_some()
    }

    /// Selected text, when a non-empty selection exists.
    #[must_use]
    pub fn selected_text(&self) -> Option<String> {
        match self.selection_range() {
            Some((start, end)) => self.text.get(start..end).map(str::to_owned),
            None => None,
        }
    }

    /// Deletes the current selection without inserting text.
    fn delete_selection(&mut self) -> bool {
        match self.selection_range() {
            Some((start, end)) => {
                self.text.replace_range(start..end, "");
                self.cursor = start;
                self.anchor = None;
                true
            }
            None => false,
        }
    }

    /// Inserts text, replacing the selection when one exists.
    ///
    /// The cursor lands after the inserted text and the selection
    /// anchor is cleared.
    pub fn insert_text(&mut self, inserted: &str) {
        match self.selection_range() {
            Some((start, end)) => {
                self.text.replace_range(start..end, inserted);
                self.cursor = start + inserted.len();
            }
            None => {
                let at = self.cursor.min(self.text.len());
                self.text.insert_str(at, inserted);
                self.cursor = at + inserted.len();
            }
        }
        self.anchor = None;
    }

    /// Inserts one character at the cursor.
    pub fn insert_char(&mut self, ch: char) {
        let mut buf = [0_u8; 4];
        let encoded = ch.encode_utf8(&mut buf);
        self.insert_text(encoded);
    }

    /// Deletes the selection, or the character before the cursor.
    ///
    /// Returns true when anything was deleted.
    pub fn backspace(&mut self) -> bool {
        if self.delete_selection() {
            return true;
        }
        if self.cursor == 0 {
            return false;
        }
        let start = prev_boundary(&self.text, self.cursor);
        self.text.replace_range(start..self.cursor, "");
        self.cursor = start;
        true
    }

    /// Deletes the selection, or the character after the cursor.
    ///
    /// Returns true when anything was deleted.
    pub fn delete_forward(&mut self) -> bool {
        if self.delete_selection() {
            return true;
        }
        if self.cursor >= self.text.len() {
            return false;
        }
        let end = next_boundary(&self.text, self.cursor);
        self.text.replace_range(self.cursor..end, "");
        true
    }

    /// Moves left one character, collapsing a selection to its start.
    ///
    /// Returns true when the cursor moved or a selection collapsed.
    pub fn move_left(&mut self) -> bool {
        match self.selection_range() {
            Some((start, _)) => {
                self.cursor = start;
                self.anchor = None;
                true
            }
            None => {
                if self.cursor == 0 {
                    false
                } else {
                    self.cursor = prev_boundary(&self.text, self.cursor);
                    true
                }
            }
        }
    }

    /// Moves right one character, collapsing a selection to its end.
    ///
    /// Returns true when the cursor moved or a selection collapsed.
    pub fn move_right(&mut self) -> bool {
        match self.selection_range() {
            Some((_, end)) => {
                self.cursor = end;
                self.anchor = None;
                true
            }
            None => {
                if self.cursor >= self.text.len() {
                    false
                } else {
                    self.cursor = next_boundary(&self.text, self.cursor);
                    true
                }
            }
        }
    }

    /// Moves the cursor to the start and clears any selection.
    pub fn move_home(&mut self) {
        self.cursor = 0;
        self.anchor = None;
    }

    /// Moves the cursor to the end and clears any selection.
    pub fn move_end(&mut self) {
        self.cursor = self.text.len();
        self.anchor = None;
    }

    /// Copies the editor text into the shared UI state.
    pub fn apply_to_state(&self, state: &mut UiState) {
        state.set_address_bar_text(self.text.clone());
    }

    /// Routes one key press through the editor.
    ///
    /// Priority: Ctrl+A selects all, then global shortcuts via
    /// [`UiShortcut::from_key`], then editing keys (`Backspace`,
    /// `Delete`, arrows, `Home`, `End`, `Enter`), then single
    /// characters typed without Ctrl or Alt.
    pub fn handle_key(
        &mut self,
        key: &str,
        ctrl: bool,
        alt: bool,
        shift: bool,
    ) -> AddressBarKeyOutcome {
        if ctrl && key.eq_ignore_ascii_case("a") {
            self.select_all();
            return AddressBarKeyOutcome::Edited;
        }
        if let Some(shortcut) = UiShortcut::from_key(ctrl, alt, shift, key) {
            return AddressBarKeyOutcome::Shortcut(shortcut);
        }
        match key {
            "Backspace" => {
                if self.backspace() {
                    AddressBarKeyOutcome::Edited
                } else {
                    AddressBarKeyOutcome::Ignored
                }
            }
            "Delete" => {
                if self.delete_forward() {
                    AddressBarKeyOutcome::Edited
                } else {
                    AddressBarKeyOutcome::Ignored
                }
            }
            "ArrowLeft" => {
                if self.move_left() {
                    AddressBarKeyOutcome::Edited
                } else {
                    AddressBarKeyOutcome::Ignored
                }
            }
            "ArrowRight" => {
                if self.move_right() {
                    AddressBarKeyOutcome::Edited
                } else {
                    AddressBarKeyOutcome::Ignored
                }
            }
            "Home" => {
                self.move_home();
                AddressBarKeyOutcome::Edited
            }
            "End" => {
                self.move_end();
                AddressBarKeyOutcome::Edited
            }
            "Enter" => {
                if self.text.is_empty() {
                    AddressBarKeyOutcome::Ignored
                } else {
                    AddressBarKeyOutcome::Submit(self.text.clone())
                }
            }
            _ if key.chars().count() == 1 && !ctrl && !alt => {
                let ch = match key.chars().next() {
                    Some(ch) => ch,
                    None => return AddressBarKeyOutcome::Ignored,
                };
                self.insert_char(ch);
                AddressBarKeyOutcome::Edited
            }
            _ => AddressBarKeyOutcome::Ignored,
        }
    }
}

/// Maps a shortcut to a dispatchable action, when one exists.
///
/// `FocusAddressBar` returns `None` because the caller sets focus
/// directly. `NextTab`/`PreviousTab` return `None` because the
/// caller uses [`cycle_tab`] instead. `CloseTab` needs an active tab.
#[must_use]
pub fn shortcut_action(shortcut: UiShortcut, active_tab: Option<TabId>) -> Option<UiAction> {
    match shortcut {
        UiShortcut::NewTab => Some(UiAction::NewTab { url: None }),
        UiShortcut::CloseTab => active_tab.map(|tab| UiAction::CloseTab { tab }),
        UiShortcut::Reload => Some(UiAction::Reload),
        UiShortcut::GoBack => Some(UiAction::GoBack),
        UiShortcut::GoForward => Some(UiAction::GoForward),
        UiShortcut::TogglePrivate => Some(UiAction::TogglePrivate),
        UiShortcut::FocusAddressBar | UiShortcut::NextTab | UiShortcut::PreviousTab => None,
    }
}

/// Activates the next (`forward`) or previous tab, wrapping around.
///
/// # Errors
/// Returns [`UiError::NoActiveTab`] when no tabs are open, and
/// [`UiError::TabNotFound`] when the chosen tab cannot be activated.
pub fn cycle_tab(state: &mut UiState, forward: bool) -> Result<TabId, UiError> {
    let ids: Vec<TabId> = state.tabs().map(|tab| tab.id).collect();
    if ids.is_empty() {
        return Err(UiError::NoActiveTab);
    }
    let current = match state.active_tab_id() {
        Some(active) => ids.iter().position(|id| *id == active).unwrap_or_default(),
        None => 0,
    };
    let next_index = if forward {
        (current + 1) % ids.len()
    } else {
        (current + ids.len() - 1) % ids.len()
    };
    let next_id = ids[next_index];
    state.activate_tab(next_id)?;
    Ok(next_id)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mock::MockNavTransport;
    use crate::NavTransport;

    #[test]
    fn typing_and_backspace() {
        let mut editor = AddressBarEditor::new();
        assert_eq!(
            editor.handle_key("a", false, false, false),
            AddressBarKeyOutcome::Edited
        );
        assert_eq!(
            editor.handle_key("b", false, false, false),
            AddressBarKeyOutcome::Edited
        );
        assert_eq!(editor.text(), "ab");
        assert_eq!(editor.cursor(), 2);

        assert_eq!(
            editor.handle_key("Backspace", false, false, false),
            AddressBarKeyOutcome::Edited
        );
        assert_eq!(editor.text(), "a");
        assert_eq!(editor.cursor(), 1);

        editor.handle_key("Backspace", false, false, false);
        assert_eq!(
            editor.handle_key("Backspace", false, false, false),
            AddressBarKeyOutcome::Ignored
        );
        assert_eq!(editor.text(), "");
    }

    #[test]
    fn selection_insert_replaces() {
        let mut editor = AddressBarEditor::new();
        editor.set_text("example.com");
        editor.select_all();
        assert!(editor.has_selection());
        assert_eq!(editor.selected_text(), Some("example.com".to_owned()));

        editor.insert_text("x");
        assert_eq!(editor.text(), "x");
        assert_eq!(editor.cursor(), 1);
        assert!(!editor.has_selection());

        // Ctrl+A through the key router selects all again.
        editor.set_text("abc");
        assert_eq!(
            editor.handle_key("a", true, false, false),
            AddressBarKeyOutcome::Edited
        );
        assert_eq!(editor.selected_text(), Some("abc".to_owned()));
        editor.insert_char('z');
        assert_eq!(editor.text(), "z");
    }

    #[test]
    fn submit_and_shortcut_outcomes() {
        let mut editor = AddressBarEditor::new();
        editor.set_text("example.com");
        assert_eq!(
            editor.handle_key("Enter", false, false, false),
            AddressBarKeyOutcome::Submit("example.com".to_owned())
        );

        let mut empty = AddressBarEditor::new();
        assert_eq!(
            empty.handle_key("Enter", false, false, false),
            AddressBarKeyOutcome::Ignored
        );

        assert_eq!(
            editor.handle_key("l", true, false, false),
            AddressBarKeyOutcome::Shortcut(UiShortcut::FocusAddressBar)
        );
        assert_eq!(
            editor.handle_key("t", true, false, false),
            AddressBarKeyOutcome::Shortcut(UiShortcut::NewTab)
        );
    }

    #[test]
    fn cursor_movement_collapses_selection() {
        let mut editor = AddressBarEditor::new();
        editor.set_text("abcd");
        editor.select_all();
        assert!(editor.move_left());
        assert_eq!(editor.cursor(), 0);
        assert!(!editor.has_selection());

        editor.select_all();
        assert!(editor.move_right());
        assert_eq!(editor.cursor(), 4);

        editor.move_home();
        assert_eq!(editor.cursor(), 0);
        assert!(editor.move_right());
        assert_eq!(editor.cursor(), 1);
        editor.move_end();
        assert_eq!(editor.cursor(), 4);
        assert!(!editor.move_right());
    }

    #[test]
    fn shortcut_action_mapping_and_dispatch() {
        let tab = TabId::new(3);
        assert_eq!(
            shortcut_action(UiShortcut::NewTab, None),
            Some(UiAction::NewTab { url: None })
        );
        assert_eq!(
            shortcut_action(UiShortcut::CloseTab, Some(tab)),
            Some(UiAction::CloseTab { tab })
        );
        assert_eq!(shortcut_action(UiShortcut::CloseTab, None), None);
        assert_eq!(
            shortcut_action(UiShortcut::FocusAddressBar, Some(tab)),
            None
        );
        assert_eq!(shortcut_action(UiShortcut::NextTab, Some(tab)), None);
        assert_eq!(shortcut_action(UiShortcut::PreviousTab, Some(tab)), None);

        let transport = MockNavTransport::new();
        let action = shortcut_action(UiShortcut::Reload, Some(tab));
        assert_eq!(action, Some(UiAction::Reload));
        if let Some(action) = action {
            assert!(transport.dispatch(&action).is_ok());
        }
        assert_eq!(transport.actions(), vec![UiAction::Reload]);
    }

    #[test]
    fn apply_to_state_syncs_text() {
        let mut editor = AddressBarEditor::new();
        editor.set_text("https://example.com/");
        let mut state = UiState::new();
        editor.apply_to_state(&mut state);
        assert_eq!(state.address_bar_text(), "https://example.com/");
    }

    #[test]
    fn cycle_tab_wraps_around() {
        let mut state = UiState::new();
        let first = state.open_tab(None);
        let second = state.open_tab(None);
        assert_ne!(first, second);
        assert!(state.activate_tab(first).is_ok());

        assert_eq!(cycle_tab(&mut state, true).ok(), Some(second));
        assert_eq!(state.active_tab_id(), Some(second));
        // Forward from the last tab wraps to the first.
        assert_eq!(cycle_tab(&mut state, true).ok(), Some(first));
        // Backward from the first tab wraps to the last.
        assert_eq!(cycle_tab(&mut state, false).ok(), Some(second));
    }

    #[test]
    fn cycle_tab_on_empty_state_errors() {
        let mut state = UiState::new();
        assert!(matches!(
            cycle_tab(&mut state, true),
            Err(UiError::NoActiveTab)
        ));
    }
}

//! Keyboard shortcut binding table, JSON customization, conflict detection, and prefix input.

use std::collections::BTreeMap;
use std::fmt;
use std::fs;
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::actions::Action;
use crate::error::ViewerError;

/// Logical key identifier independent of windowing backends.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum KeyCode {
    /// Printable character (case-sensitive for shifted single characters such as `'G'` vs `'g'`).
    Char(char),
    /// `F1` help key.
    F1,
    /// `F11` fullscreen key.
    F11,
    /// `F12` developer console key.
    F12,
    /// `Escape`.
    Escape,
    /// `Space`.
    Space,
    /// `Backspace`.
    Backspace,
    /// `Delete`.
    Delete,
    /// `Enter` / `Return`.
    Enter,
    /// `Tab`.
    Tab,
    /// `PageDown`.
    PageDown,
    /// `PageUp`.
    PageUp,
    /// `Home`.
    Home,
    /// `End`.
    End,
    /// `ArrowUp`.
    Up,
    /// `ArrowDown`.
    Down,
    /// `ArrowLeft`.
    Left,
    /// `ArrowRight`.
    Right,
}

impl fmt::Display for KeyCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Char(ch) => write!(f, "{ch}"),
            Self::F1 => f.write_str("F1"),
            Self::F11 => f.write_str("F11"),
            Self::F12 => f.write_str("F12"),
            Self::Escape => f.write_str("Esc"),
            Self::Space => f.write_str("Space"),
            Self::Backspace => f.write_str("Backspace"),
            Self::Delete => f.write_str("Delete"),
            Self::Enter => f.write_str("Enter"),
            Self::Tab => f.write_str("Tab"),
            Self::PageDown => f.write_str("PageDown"),
            Self::PageUp => f.write_str("PageUp"),
            Self::Home => f.write_str("Home"),
            Self::End => f.write_str("End"),
            Self::Up => f.write_str("Up"),
            Self::Down => f.write_str("Down"),
            Self::Left => f.write_str("Left"),
            Self::Right => f.write_str("Right"),
        }
    }
}

/// Keyboard modifier flags for a [`KeyChord`].
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Default, Serialize, Deserialize,
)]
pub struct Modifiers {
    /// Control (or Command on macOS for desktop shortcuts).
    #[serde(default)]
    pub ctrl: bool,
    /// Shift modifier (significant for named keys and Ctrl combos; character case already encodes
    /// shifted printable symbols when `ctrl`/`alt` are unset).
    #[serde(default)]
    pub shift: bool,
    /// Alt / Option modifier.
    #[serde(default)]
    pub alt: bool,
}

impl Modifiers {
    /// No modifiers pressed.
    pub const NONE: Self = Self {
        ctrl: false,
        shift: false,
        alt: false,
    };
    /// Control modifier only.
    pub const CTRL: Self = Self {
        ctrl: true,
        shift: false,
        alt: false,
    };
    /// Shift modifier only.
    pub const SHIFT: Self = Self {
        ctrl: false,
        shift: true,
        alt: false,
    };
    /// Control + Shift modifiers.
    pub const CTRL_SHIFT: Self = Self {
        ctrl: true,
        shift: true,
        alt: false,
    };

    /// Normalizes modifiers for lookup so that shifted printable symbols like `'G'` or `'+'`
    /// match regardless of whether the platform reported `shift: true`.
    #[must_use]
    pub const fn normalized_for(self, key: KeyCode) -> Self {
        match key {
            KeyCode::Char(_) if !self.ctrl && !self.alt => Self::NONE,
            _ => self,
        }
    }
}

/// One keystroke combination (modifiers + key).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct KeyChord {
    /// Logical key.
    pub key: KeyCode,
    /// Active modifier keys.
    #[serde(default)]
    pub modifiers: Modifiers,
}

impl KeyChord {
    /// Creates an unmodified key chord.
    #[must_use]
    pub const fn bare(key: KeyCode) -> Self {
        Self {
            key,
            modifiers: Modifiers::NONE,
        }
    }

    /// Creates an unmodified character key chord.
    #[must_use]
    pub const fn char(ch: char) -> Self {
        Self::bare(KeyCode::Char(ch))
    }

    /// Creates a `Ctrl+<key>` chord (ASCII letters are lowercased canonically).
    #[must_use]
    pub const fn ctrl(key: KeyCode) -> Self {
        Self {
            key: canonical_ctrl_key(key),
            modifiers: Modifiers::CTRL,
        }
    }

    /// Creates a `Ctrl+Shift+<key>` chord.
    #[must_use]
    pub const fn ctrl_shift(key: KeyCode) -> Self {
        Self {
            key: canonical_ctrl_key(key),
            modifiers: Modifiers::CTRL_SHIFT,
        }
    }

    /// Creates a `Shift+<key>` chord.
    #[must_use]
    pub const fn shift(key: KeyCode) -> Self {
        Self {
            key,
            modifiers: Modifiers::SHIFT,
        }
    }

    /// Canonicalizes this chord for lookup in a [`Keymap`].
    #[must_use]
    pub const fn canonical(self) -> Self {
        let modifiers = self.modifiers.normalized_for(self.key);
        let key = if modifiers.ctrl || modifiers.alt {
            canonical_ctrl_key(self.key)
        } else {
            self.key
        };
        Self { key, modifiers }
    }
}

const fn canonical_ctrl_key(key: KeyCode) -> KeyCode {
    match key {
        KeyCode::Char(ch) if ch.is_ascii_uppercase() => KeyCode::Char(ch.to_ascii_lowercase()),
        other => other,
    }
}

impl fmt::Display for KeyChord {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.modifiers.ctrl {
            f.write_str("Ctrl+")?;
        }
        if self.modifiers.alt {
            f.write_str("Alt+")?;
        }
        if self.modifiers.shift {
            f.write_str("Shift+")?;
        }
        write!(f, "{}", self.key)
    }
}

/// Duplicate binding conflict detected while loading or validating a custom [`Keymap`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeymapConflict {
    /// Conflicting key chord.
    pub chord: KeyChord,
    /// Action previously bound to `chord`.
    pub existing: Action,
    /// New action that collided with `existing`.
    pub incoming: Action,
}

/// One row displayed in the dynamic `F1` keyboard shortcut help overlay.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HelpEntry {
    /// Formatted shortcut label(s), e.g. `"Space / PageDown"`.
    pub keys: String,
    /// Action triggered by these keys.
    pub action: Action,
    /// Human-readable description.
    pub description: &'static str,
}

/// Serializable binding pair used in user keymap JSON files.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct BindingRecord {
    chord: KeyChord,
    action: Action,
}

/// Serializable keymap file format.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct KeymapFile {
    #[serde(default)]
    replace_defaults: bool,
    bindings: Vec<BindingRecord>,
}

/// Customizable keyboard binding map defaulting to full `mupdf-gl` `F1` parity.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Keymap {
    bindings: BTreeMap<KeyChord, Action>,
}

impl Default for Keymap {
    fn default() -> Self {
        Self::mupdf_defaults()
    }
}

impl Keymap {
    /// Builds the complete default keymap matching every shortcut in `parity/viewer.md`.
    #[must_use]
    pub fn mupdf_defaults() -> Self {
        let mut map = BTreeMap::new();
        let entries: &[(KeyChord, Action)] = &[
            // 2.1 General, File & Dialog Controls
            (KeyChord::bare(KeyCode::F1), Action::ToggleHelp),
            (KeyChord::char('i'), Action::ToggleInfo),
            (KeyChord::char('q'), Action::Quit),
            (KeyChord::char('r'), Action::Reload),
            (KeyChord::char('S'), Action::Save),
            (KeyChord::ctrl(KeyCode::Char('s')), Action::Save),
            (KeyChord::ctrl_shift(KeyCode::Char('s')), Action::SaveAs),
            (KeyChord::bare(KeyCode::Escape), Action::Cancel),
            // 2.2 Navigation, Scrolling, History & Bookmarks
            (KeyChord::bare(KeyCode::Space), Action::ScrollPageDown),
            (KeyChord::bare(KeyCode::PageDown), Action::ScrollPageDown),
            (KeyChord::char('b'), Action::ScrollPageUp),
            (KeyChord::bare(KeyCode::Backspace), Action::ScrollPageUp),
            (KeyChord::bare(KeyCode::PageUp), Action::ScrollPageUp),
            (KeyChord::char('j'), Action::PanDown),
            (KeyChord::bare(KeyCode::Down), Action::PanDown),
            (KeyChord::char('k'), Action::PanUp),
            (KeyChord::bare(KeyCode::Up), Action::PanUp),
            (KeyChord::char('h'), Action::PanLeft),
            (KeyChord::bare(KeyCode::Left), Action::PanLeft),
            (KeyChord::char('l'), Action::PanRight),
            (KeyChord::bare(KeyCode::Right), Action::PanRight),
            (KeyChord::char('.'), Action::NextPage),
            (KeyChord::char(','), Action::PrevPage),
            (KeyChord::char('g'), Action::GotoFirstOrPrefix),
            (KeyChord::bare(KeyCode::Home), Action::GotoFirstOrPrefix),
            (KeyChord::char('G'), Action::GotoLast),
            (KeyChord::bare(KeyCode::End), Action::GotoLast),
            (KeyChord::char('m'), Action::PushHistoryOrSetBookmark),
            (KeyChord::char('t'), Action::HistoryBackOrJumpBookmark),
            (KeyChord::char('T'), Action::HistoryForward),
            // 2.3 Zoom, Fit, Rotation & Presentation Mode
            (KeyChord::char('+'), Action::ZoomIn),
            (KeyChord::char('='), Action::ZoomIn),
            (KeyChord::char('-'), Action::ZoomOut),
            (KeyChord::char('*'), Action::ZoomToPrefixOrReset),
            (KeyChord::char('z'), Action::ZoomToPrefixOrReset),
            (KeyChord::char('w'), Action::ShrinkwrapWindow),
            (KeyChord::char('W'), Action::FitWidth),
            (KeyChord::char('H'), Action::FitHeight),
            (KeyChord::char('Z'), Action::FitPage),
            (KeyChord::char('['), Action::RotateCcw),
            (KeyChord::char(']'), Action::RotateCw),
            (KeyChord::char('f'), Action::ToggleFullscreen),
            (KeyChord::bare(KeyCode::F11), Action::ToggleFullscreen),
            (KeyChord::char('p'), Action::TogglePresentation),
            (KeyChord::char('v'), Action::CycleViewMode),
            // 2.4 Search
            (KeyChord::char('/'), Action::SearchForward),
            (KeyChord::char('?'), Action::SearchBackward),
            (KeyChord::char('n'), Action::SearchNext),
            (KeyChord::char('N'), Action::SearchPrev),
            (KeyChord::ctrl(KeyCode::Char('f')), Action::FocusSearch),
            // 2.5 Color, Rendering & E-Book Toggles
            (KeyChord::char('I'), Action::ToggleInvert),
            (KeyChord::char('Y'), Action::ToggleDarkMode),
            (KeyChord::char('C'), Action::ToggleTint),
            (KeyChord::char('E'), Action::ToggleIcc),
            (KeyChord::char('e'), Action::ToggleOverprint),
            (KeyChord::char('A'), Action::CycleAntiAliasing),
            (KeyChord::char('L'), Action::ToggleLinkHighlight),
            (KeyChord::char('F'), Action::ToggleFormHighlight),
            (KeyChord::char('<'), Action::DecreaseFontSize),
            (KeyChord::char('>'), Action::IncreaseFontSize),
            (KeyChord::ctrl(KeyCode::Char('r')), Action::TogglePdfReflow),
            // 2.6 Panels, Editing & Developer Controls
            (KeyChord::char('o'), Action::ToggleOutline),
            (KeyChord::char('a'), Action::ToggleAnnotations),
            (KeyChord::char('R'), Action::ToggleRedaction),
            (KeyChord::char('y'), Action::ToggleLayers),
            (KeyChord::char('u'), Action::Undo),
            (KeyChord::ctrl(KeyCode::Char('z')), Action::Undo),
            (KeyChord::char('U'), Action::Redo),
            (KeyChord::ctrl(KeyCode::Char('y')), Action::Redo),
            (KeyChord::char('`'), Action::ToggleJsConsole),
            (KeyChord::bare(KeyCode::F12), Action::ToggleJsConsole),
            (KeyChord::ctrl(KeyCode::Char('c')), Action::CopySelection),
            // Superset panels, multi-tab & form navigation
            (
                KeyChord::ctrl_shift(KeyCode::Char('t')),
                Action::ToggleThumbnails,
            ),
            (
                KeyChord::ctrl_shift(KeyCode::Char('f')),
                Action::ToggleForms,
            ),
            (
                KeyChord::ctrl_shift(KeyCode::Char('g')),
                Action::ToggleSignatures,
            ),
            (
                KeyChord::ctrl_shift(KeyCode::Char('h')),
                Action::ToggleHistory,
            ),
            (
                KeyChord::ctrl_shift(KeyCode::Char('c')),
                Action::ToggleColorPanel,
            ),
            (KeyChord::ctrl(KeyCode::Char('t')), Action::OpenFileDialog),
            (KeyChord::ctrl(KeyCode::Char('o')), Action::OpenFileDialog),
            (KeyChord::ctrl(KeyCode::Char('w')), Action::CloseTab),
            (KeyChord::ctrl(KeyCode::Tab), Action::NextTab),
            (KeyChord::ctrl_shift(KeyCode::Tab), Action::PrevTab),
            (KeyChord::bare(KeyCode::Tab), Action::FocusNextWidget),
            (KeyChord::shift(KeyCode::Tab), Action::FocusPrevWidget),
            // Phase 21 viewing, printing, canvas tools, and accessibility panels
            (KeyChord::ctrl(KeyCode::Char('p')), Action::Print),
            (
                KeyChord::ctrl_shift(KeyCode::Char('n')),
                Action::ToggleNightLight,
            ),
            (
                KeyChord::ctrl_shift(KeyCode::Char('m')),
                Action::ToggleMarginAutoCrop,
            ),
            (
                KeyChord::ctrl_shift(KeyCode::Char('a')),
                Action::ToggleAltText,
            ),
            (
                KeyChord::ctrl_shift(KeyCode::Char('e')),
                Action::ToggleMediaPanel,
            ),
            (
                KeyChord::ctrl_shift(KeyCode::Char('r')),
                Action::ReadAloudToggle,
            ),
            (
                KeyChord::ctrl_shift(KeyCode::Char('k')),
                Action::CycleCanvasTool,
            ),
        ];
        for &(chord, action) in entries {
            map.insert(chord.canonical(), action);
        }
        Self { bindings: map }
    }

    /// Resets all bindings back to [`Self::mupdf_defaults`].
    pub fn reset_defaults(&mut self) {
        *self = Self::mupdf_defaults();
    }

    /// Looks up the [`Action`] bound to `chord`.
    #[must_use]
    pub fn lookup(&self, chord: KeyChord) -> Option<Action> {
        self.bindings.get(&chord.canonical()).copied()
    }

    /// Binds `chord` to `action`, returning any previous binding that was replaced.
    pub fn bind(&mut self, chord: KeyChord, action: Action) -> Option<Action> {
        self.bindings.insert(chord.canonical(), action)
    }

    /// Removes any binding on `chord`, returning the previously bound action if present.
    pub fn unbind(&mut self, chord: KeyChord) -> Option<Action> {
        self.bindings.remove(&chord.canonical())
    }

    /// Returns all active `(KeyChord, Action)` pairs in deterministic order.
    pub fn iter(&self) -> impl Iterator<Item = (KeyChord, Action)> + '_ {
        self.bindings
            .iter()
            .map(|(&chord, &action)| (chord, action))
    }

    /// Loads a JSON keymap configuration string, returning the resulting [`Keymap`] alongside any
    /// duplicate-chord conflicts detected inside the file.
    ///
    /// # Errors
    ///
    /// Returns [`ViewerError::Keymap`] if `json` is malformed.
    pub fn from_json(json: &str) -> Result<(Self, Vec<KeymapConflict>), ViewerError> {
        let parsed: KeymapFile =
            serde_json::from_str(json).map_err(|err| ViewerError::Keymap(err.to_string()))?;
        let mut map = if parsed.replace_defaults {
            Self {
                bindings: BTreeMap::new(),
            }
        } else {
            Self::mupdf_defaults()
        };
        let mut seen_in_file: BTreeMap<KeyChord, Action> = BTreeMap::new();
        let mut conflicts = Vec::new();
        for record in parsed.bindings {
            let chord = record.chord.canonical();
            if let Some(&existing) = seen_in_file.get(&chord)
                && existing != record.action
            {
                conflicts.push(KeymapConflict {
                    chord,
                    existing,
                    incoming: record.action,
                });
            }
            seen_in_file.insert(chord, record.action);
            map.bindings.insert(chord, record.action);
        }
        Ok((map, conflicts))
    }

    /// Serializes the active keymap into pretty-printed JSON.
    ///
    /// # Errors
    ///
    /// Returns [`ViewerError::Keymap`] if serialization fails.
    pub fn to_json(&self) -> Result<String, ViewerError> {
        let file = KeymapFile {
            replace_defaults: true,
            bindings: self
                .bindings
                .iter()
                .map(|(&chord, &action)| BindingRecord { chord, action })
                .collect(),
        };
        serde_json::to_string_pretty(&file).map_err(|err| ViewerError::Keymap(err.to_string()))
    }

    /// Reads and parses a keymap file from disk.
    ///
    /// # Errors
    ///
    /// Returns [`ViewerError::Io`] or [`ViewerError::Keymap`] on failure.
    pub fn load_file(path: impl AsRef<Path>) -> Result<(Self, Vec<KeymapConflict>), ViewerError> {
        let text = fs::read_to_string(path)?;
        Self::from_json(&text)
    }

    /// Saves the active keymap to `path` as JSON.
    ///
    /// # Errors
    ///
    /// Returns [`ViewerError::Io`] or [`ViewerError::Keymap`] on failure.
    pub fn save_file(&self, path: impl AsRef<Path>) -> Result<(), ViewerError> {
        let json = self.to_json()?;
        fs::write(path, json)?;
        Ok(())
    }

    /// Generates the dynamic `F1` help overlay entries grouped by action, reflecting any custom
    /// user bindings currently loaded.
    #[must_use]
    pub fn help_entries(&self) -> Vec<HelpEntry> {
        let mut by_action: BTreeMap<Action, Vec<String>> = BTreeMap::new();
        for (&chord, &action) in &self.bindings {
            by_action.entry(action).or_default().push(chord.to_string());
        }
        by_action
            .into_iter()
            .map(|(action, keys)| HelpEntry {
                keys: keys.join(" / "),
                action,
                description: action.description(),
            })
            .collect()
    }
}

/// Pending multi-key command prefix state (numeric prefixes like `12g`, `150z`, `3m`, `3t`, plus
/// vi-style `'0`..`'9` bookmark jump chords).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PrefixState {
    digits: Option<u32>,
    pending_bookmark_jump: bool,
}

/// Result of feeding a [`KeyChord`] through [`PrefixState`] and [`Keymap`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyResolution {
    /// Key was consumed into a numeric prefix or multi-key chord; wait for the next key.
    Pending,
    /// Key resolved to a concrete [`Action`] with an optional numeric prefix value.
    Action {
        /// Action to execute.
        action: Action,
        /// Optional numeric prefix typed immediately prior (e.g. `12` in `12g`).
        prefix: Option<u32>,
    },
    /// Key was not bound in the active keymap.
    Unbound,
}

impl PrefixState {
    /// Creates an empty prefix accumulator.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            digits: None,
            pending_bookmark_jump: false,
        }
    }

    /// Returns the accumulated numeric prefix, if any.
    #[must_use]
    pub const fn numeric_prefix(&self) -> Option<u32> {
        self.digits
    }

    /// Clears any pending prefix or bookmark chord.
    pub const fn clear(&mut self) {
        self.digits = None;
        self.pending_bookmark_jump = false;
    }

    /// Processes `chord` against `keymap`, supporting `<N>g`, `<N>z`, `<0..9>m`, `<0..9>t`, and
    /// `'0`..`'9`.
    pub fn resolve(&mut self, chord: KeyChord, keymap: &Keymap) -> KeyResolution {
        let chord = chord.canonical();
        if self.pending_bookmark_jump {
            self.pending_bookmark_jump = false;
            if chord.modifiers == Modifiers::NONE
                && let KeyCode::Char(ch) = chord.key
                && let Some(slot) = ch.to_digit(10)
            {
                self.digits = None;
                return KeyResolution::Action {
                    action: Action::JumpBookmarkSlot(slot as u8),
                    prefix: None,
                };
            }
        }

        if chord.modifiers == Modifiers::NONE {
            match chord.key {
                KeyCode::Char('\'') => {
                    self.digits = None;
                    self.pending_bookmark_jump = true;
                    return KeyResolution::Pending;
                }
                KeyCode::Char(ch) if ch.is_ascii_digit() => {
                    if let Some(digit) = ch.to_digit(10) {
                        let next = self
                            .digits
                            .unwrap_or(0)
                            .saturating_mul(10)
                            .saturating_add(digit)
                            .min(999_999);
                        self.digits = Some(next);
                        return KeyResolution::Pending;
                    }
                }
                KeyCode::Escape => {
                    let had_prefix = self.digits.is_some();
                    self.clear();
                    if had_prefix {
                        return KeyResolution::Pending;
                    }
                }
                _ => {}
            }
        }

        let prefix = self.digits.take();
        if let Some(action) = keymap.lookup(chord) {
            let resolved = match (action, prefix) {
                (Action::PushHistoryOrSetBookmark, Some(slot)) if slot <= 9 => {
                    Action::SetBookmarkSlot(slot as u8)
                }
                (Action::HistoryBackOrJumpBookmark, Some(slot)) if slot <= 9 => {
                    Action::JumpBookmarkSlot(slot as u8)
                }
                (other, _) => other,
            };
            KeyResolution::Action {
                action: resolved,
                prefix,
            }
        } else {
            KeyResolution::Unbound
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_cover_mupdf_gl_shortcuts() {
        let map = Keymap::mupdf_defaults();
        assert_eq!(
            map.lookup(KeyChord::bare(KeyCode::F1)),
            Some(Action::ToggleHelp)
        );
        assert_eq!(map.lookup(KeyChord::char('i')), Some(Action::ToggleInfo));
        assert_eq!(map.lookup(KeyChord::char('q')), Some(Action::Quit));
        assert_eq!(map.lookup(KeyChord::char('S')), Some(Action::Save));
        assert_eq!(
            map.lookup(KeyChord::ctrl(KeyCode::Char('S'))),
            Some(Action::Save)
        );
        assert_eq!(
            map.lookup(KeyChord::ctrl_shift(KeyCode::Char('s'))),
            Some(Action::SaveAs)
        );
        assert_eq!(map.lookup(KeyChord::char('I')), Some(Action::ToggleInvert));
        assert_eq!(
            map.lookup(KeyChord::char('Y')),
            Some(Action::ToggleDarkMode)
        );
        assert_eq!(map.lookup(KeyChord::char('C')), Some(Action::ToggleTint));
        assert_eq!(map.lookup(KeyChord::char('E')), Some(Action::ToggleIcc));
        assert_eq!(
            map.lookup(KeyChord::char('e')),
            Some(Action::ToggleOverprint)
        );
        assert_eq!(
            map.lookup(KeyChord::char('`')),
            Some(Action::ToggleJsConsole)
        );
        assert_eq!(
            map.lookup(KeyChord::bare(KeyCode::F12)),
            Some(Action::ToggleJsConsole)
        );
    }

    #[test]
    fn prefix_and_bookmark_chords_work() {
        let map = Keymap::mupdf_defaults();
        let mut prefix = PrefixState::new();

        assert_eq!(
            prefix.resolve(KeyChord::char('1'), &map),
            KeyResolution::Pending
        );
        assert_eq!(
            prefix.resolve(KeyChord::char('2'), &map),
            KeyResolution::Pending
        );
        assert_eq!(
            prefix.resolve(KeyChord::char('g'), &map),
            KeyResolution::Action {
                action: Action::GotoFirstOrPrefix,
                prefix: Some(12)
            }
        );

        assert_eq!(
            prefix.resolve(KeyChord::char('4'), &map),
            KeyResolution::Pending
        );
        assert_eq!(
            prefix.resolve(KeyChord::char('m'), &map),
            KeyResolution::Action {
                action: Action::SetBookmarkSlot(4),
                prefix: Some(4)
            }
        );

        assert_eq!(
            prefix.resolve(KeyChord::char('\''), &map),
            KeyResolution::Pending
        );
        assert_eq!(
            prefix.resolve(KeyChord::char('4'), &map),
            KeyResolution::Action {
                action: Action::JumpBookmarkSlot(4),
                prefix: None
            }
        );
    }

    #[test]
    fn json_roundtrip_and_conflict_detection() {
        let mut map = Keymap::mupdf_defaults();
        map.bind(KeyChord::char('x'), Action::Quit);
        let json = map.to_json().expect("serializes");
        let (loaded, conflicts) = Keymap::from_json(&json).expect("deserializes");
        assert!(conflicts.is_empty());
        assert_eq!(loaded, map);

        let conflicting = r#"{
            "replace_defaults": false,
            "bindings": [
                { "chord": { "key": { "char": "q" } }, "action": "reload" },
                { "chord": { "key": { "char": "q" } }, "action": "quit" }
            ]
        }"#;
        let (merged, conflicts) = Keymap::from_json(conflicting).expect("parses");
        assert_eq!(conflicts.len(), 1);
        assert_eq!(conflicts[0].existing, Action::Reload);
        assert_eq!(conflicts[0].incoming, Action::Quit);
        assert_eq!(merged.lookup(KeyChord::char('q')), Some(Action::Quit));
        assert!(!merged.help_entries().is_empty());
    }
}

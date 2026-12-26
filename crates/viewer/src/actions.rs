//! Viewer actions, panels, pointer inputs, and platform side-effect requests.

use std::path::PathBuf;

use rupdf_core::Point;
use serde::{Deserialize, Serialize};

/// Interactive sidebar panel displayed beside the document viewport.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum PanelKind {
    /// Hierarchical document outline / table of contents (`o`).
    Outline,
    /// Lazy multi-threaded page thumbnail strip with reorder/delete support.
    Thumbnails,
    /// Optional content groups (OCG layers) and configurations (`y`).
    Layers,
    /// Live parallel full-document search and match list (`/` / `Ctrl+F`).
    Search,
    /// Annotation inspector and creation/edit/delete workbench (`a`).
    Annotations,
    /// `AcroForm` field list and interactive widget editor.
    Forms,
    /// Redaction area marking, policy selection, and permanent application (`R`).
    Redaction,
    /// Digital signature verification, PKCS#12 signing, and clearing.
    Signatures,
    /// Chronological undo/redo snapshot history.
    History,
    /// Sandboxed `JavaScript` evaluation console (`` ` `` / `F12`).
    JsConsole,
    /// Display color modes, ICC, overprint/proofing, and spot separations.
    Color,
    /// Accessibility alt-text inspector and suggestion editor (`E-52`).
    AltText,
    /// Opt-in `RichMedia`/sound/screen inspector and Read Aloud controls (`E-73`, `E-77`).
    Media,
}

impl PanelKind {
    /// Human-readable title displayed in the sidebar header and accessibility tree.
    #[must_use]
    pub const fn title(self) -> &'static str {
        match self {
            Self::Outline => "Outline",
            Self::Thumbnails => "Thumbnails",
            Self::Layers => "Layers",
            Self::Search => "Search",
            Self::Annotations => "Annotations",
            Self::Forms => "Forms",
            Self::Redaction => "Redaction",
            Self::Signatures => "Signatures",
            Self::History => "History",
            Self::JsConsole => "JS Console",
            Self::Color => "Color & Separations",
            Self::AltText => "Alt Text",
            Self::Media => "Media & Read Aloud",
        }
    }

    /// All panel kinds in sidebar display order.
    pub const ALL: &'static [Self] = &[
        Self::Outline,
        Self::Thumbnails,
        Self::Layers,
        Self::Search,
        Self::Annotations,
        Self::Forms,
        Self::Redaction,
        Self::Signatures,
        Self::History,
        Self::JsConsole,
        Self::Color,
        Self::AltText,
        Self::Media,
    ];
}

/// Complete set of bindable viewer commands covering all `mupdf-gl` `F1` shortcuts and `RuPDF`
/// superset capabilities.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Action {
    // --- General, File & Dialog Controls ---
    /// Toggle keyboard shortcut help overlay (`F1`).
    ToggleHelp,
    /// Toggle document information dialog (`i`).
    ToggleInfo,
    /// Quit viewer (`q`, prompting if unsaved edits exist).
    Quit,
    /// Reload active document from disk (`r`).
    Reload,
    /// Save modified PDF (`S` / `Ctrl+S`).
    Save,
    /// Save modified PDF to a new path (`Ctrl+Shift+S`).
    SaveAs,
    /// Cancel active modal, search, edit focus, or selection (`Escape`).
    Cancel,

    // --- Navigation, Scrolling, History & Bookmarks ---
    /// Scroll down / advance to next page (`Space` / `PageDown`).
    ScrollPageDown,
    /// Scroll up / move to previous page (`b` / `Backspace` / `PageUp`).
    ScrollPageUp,
    /// Pan / scroll down (`j` / `Down`).
    PanDown,
    /// Pan / scroll up (`k` / `Up`).
    PanUp,
    /// Pan left, or go to previous page when page fits width (`h` / `Left`).
    PanLeft,
    /// Pan right, or go to next page when page fits width (`l` / `Right`).
    PanRight,
    /// Jump directly to next page (`.`).
    NextPage,
    /// Jump directly to previous page (`,`).
    PrevPage,
    /// Go to first page, or to 1-based page `N` if a numeric prefix was typed (`g` / `Home`).
    GotoFirstOrPrefix,
    /// Go to last page (`G` / `End`).
    GotoLast,
    /// Push current page to history, or store in numbered bookmark `0..9` when prefixed (`m`).
    PushHistoryOrSetBookmark,
    /// Pop back in history, or jump to numbered bookmark `0..9` when prefixed (`t`).
    HistoryBackOrJumpBookmark,
    /// Step forward in navigation history (`T`).
    HistoryForward,
    /// Store current position in explicit numbered bookmark slot `0..=9`.
    SetBookmarkSlot(u8),
    /// Jump to explicit numbered bookmark slot `0..=9`.
    JumpBookmarkSlot(u8),

    // --- Zoom, Fit, Rotation & Presentation ---
    /// Zoom in (`+` / `=`).
    ZoomIn,
    /// Zoom out (`-`).
    ZoomOut,
    /// Set zoom to `<N>` DPI when prefixed, or reset zoom to default (`z` / `*`).
    ZoomToPrefixOrReset,
    /// Shrinkwrap desktop window tightly around current page (`w`).
    ShrinkwrapWindow,
    /// Fit page width to viewport (`W`).
    FitWidth,
    /// Fit page height to viewport (`H`).
    FitHeight,
    /// Fit entire page inside viewport (`Z`).
    FitPage,
    /// Rotate view counter-clockwise by 90 degrees (`[`).
    RotateCcw,
    /// Rotate view clockwise by 90 degrees (`]`).
    RotateCw,
    /// Toggle fullscreen window mode (`f` / `F11`).
    ToggleFullscreen,
    /// Toggle presentation mode with PDF page transitions (`p`).
    TogglePresentation,
    /// Cycle layout mode: Continuous, Single, Facing (2-up), Book spread.
    CycleViewMode,

    // --- Search ---
    /// Open forward search bar (`/`).
    SearchForward,
    /// Open backward search bar (`?`).
    SearchBackward,
    /// Jump to next search match (`n`).
    SearchNext,
    /// Jump to previous search match (`N`).
    SearchPrev,
    /// Focus search panel (`Ctrl+F`).
    FocusSearch,

    // --- Color, Rendering & E-Book ---
    /// Toggle inverted color mode (`I`).
    ToggleInvert,
    /// Toggle photo-preserving dark mode (`Y`).
    ToggleDarkMode,
    /// Toggle tinted color mode (`C`).
    ToggleTint,
    /// Toggle ICC color management (`E`).
    ToggleIcc,
    /// Toggle spot color & overprint emulation (`e`).
    ToggleOverprint,
    /// Cycle anti-aliasing mode (`A`).
    CycleAntiAliasing,
    /// Toggle hyperlink highlight overlay (`L`).
    ToggleLinkHighlight,
    /// Toggle form field highlight overlay (`F`).
    ToggleFormHighlight,
    /// Decrease e-book / reflowable font size (`<`).
    DecreaseFontSize,
    /// Increase e-book / reflowable font size (`>`).
    IncreaseFontSize,
    /// Toggle fixed-to-reflow mode for PDFs.
    TogglePdfReflow,

    // --- Panels, Editing & Clipboard ---
    /// Toggle Outline / Table of Contents panel (`o`).
    ToggleOutline,
    /// Toggle Thumbnails sidebar panel (`Ctrl+Shift+T`).
    ToggleThumbnails,
    /// Toggle Annotations panel (`a`).
    ToggleAnnotations,
    /// Toggle Redaction panel (`R`).
    ToggleRedaction,
    /// Toggle Optional Content / Layers panel (`y`).
    ToggleLayers,
    /// Toggle Forms panel.
    ToggleForms,
    /// Toggle Digital Signatures panel.
    ToggleSignatures,
    /// Toggle Undo/Redo History panel.
    ToggleHistory,
    /// Toggle Color & Separations panel.
    ToggleColorPanel,
    /// Toggle `JavaScript` Console panel (`` ` `` / `F12`).
    ToggleJsConsole,
    /// Undo last PDF edit (`u` / `Ctrl+Z`).
    Undo,
    /// Redo undone PDF edit (`U` / `Ctrl+Y`).
    Redo,
    /// Copy selected text to clipboard (`Ctrl+C`).
    CopySelection,

    // --- Multi-Tab & Forms ---
    /// Open file dialog to add a new tab (`Ctrl+T` / `Ctrl+O`).
    OpenFileDialog,
    /// Close active tab (`Ctrl+W`).
    CloseTab,
    /// Switch to next open tab (`Ctrl+Tab`).
    NextTab,
    /// Switch to previous open tab (`Ctrl+Shift+Tab`).
    PrevTab,
    /// Move keyboard focus to next interactive widget (`Tab`).
    FocusNextWidget,
    /// Move keyboard focus to previous interactive widget (`Shift+Tab`).
    FocusPrevWidget,

    // --- Phase 21 Viewing, Printing, Canvas Tools & Accessibility ---
    /// Toggle warm `NightLight` color-temperature filter (`Ctrl+Shift+N`).
    ToggleNightLight,
    /// Toggle automatic empty-margin cropping (`Ctrl+Shift+M`).
    ToggleMarginAutoCrop,
    /// Toggle Alt-Text inspector & suggestion panel (`Ctrl+Shift+A`).
    ToggleAltText,
    /// Toggle Opt-In Media & Read Aloud panel (`Ctrl+Shift+E`).
    ToggleMediaPanel,
    /// Print active document (`Ctrl+P`).
    Print,
    /// Toggle Read Aloud playback on the active page (`Ctrl+Shift+R`).
    ReadAloudToggle,
    /// Cycle the active interactive canvas drawing/annotation tool (`Ctrl+Shift+K`).
    CycleCanvasTool,
}

impl Action {
    /// Human-readable description shown in the dynamic `F1` help overlay.
    #[must_use]
    pub const fn description(self) -> &'static str {
        match self {
            Self::ToggleHelp => "Toggle keyboard shortcut help",
            Self::ToggleInfo => "Toggle document information dialog",
            Self::Quit => "Quit viewer",
            Self::Reload => "Reload document from disk",
            Self::Save => "Save modified PDF",
            Self::SaveAs => "Save modified PDF as...",
            Self::Cancel => "Cancel / close modal, search, or selection",
            Self::ScrollPageDown => "Scroll down / next page",
            Self::ScrollPageUp => "Scroll up / previous page",
            Self::PanDown => "Pan / scroll down",
            Self::PanUp => "Pan / scroll up",
            Self::PanLeft => "Pan left (or previous page if fits width)",
            Self::PanRight => "Pan right (or next page if fits width)",
            Self::NextPage => "Jump to next page",
            Self::PrevPage => "Jump to previous page",
            Self::GotoFirstOrPrefix => "Go to first page (or <N>g to page N)",
            Self::GotoLast => "Go to last page",
            Self::PushHistoryOrSetBookmark => "Push history (or <0..9>m to save bookmark)",
            Self::HistoryBackOrJumpBookmark => "History back (or <0..9>t to jump bookmark)",
            Self::HistoryForward => "History forward",
            Self::SetBookmarkSlot(_) => "Store numbered bookmark slot",
            Self::JumpBookmarkSlot(_) => "Jump to numbered bookmark slot",
            Self::ZoomIn => "Zoom in",
            Self::ZoomOut => "Zoom out",
            Self::ZoomToPrefixOrReset => "Set zoom to <N> DPI or reset default zoom",
            Self::ShrinkwrapWindow => "Shrinkwrap window to current page",
            Self::FitWidth => "Fit page width to window",
            Self::FitHeight => "Fit page height to window",
            Self::FitPage => "Fit whole page to window",
            Self::RotateCcw => "Rotate counter-clockwise 90 deg",
            Self::RotateCw => "Rotate clockwise 90 deg",
            Self::ToggleFullscreen => "Toggle fullscreen mode",
            Self::TogglePresentation => "Toggle presentation mode with transitions",
            Self::CycleViewMode => "Cycle view layout (Continuous/Single/Facing/Book)",
            Self::SearchForward => "Open forward search",
            Self::SearchBackward => "Open backward search",
            Self::SearchNext => "Jump to next search hit",
            Self::SearchPrev => "Jump to previous search hit",
            Self::FocusSearch => "Focus search panel",
            Self::ToggleInvert => "Toggle inverted color mode",
            Self::ToggleDarkMode => "Toggle photo-preserving dark mode",
            Self::ToggleTint => "Toggle tinted color mode",
            Self::ToggleIcc => "Toggle ICC color management",
            Self::ToggleOverprint => "Toggle spot color & overprint emulation",
            Self::CycleAntiAliasing => "Cycle anti-aliasing mode",
            Self::ToggleLinkHighlight => "Toggle hyperlink highlights",
            Self::ToggleFormHighlight => "Toggle form field highlights",
            Self::DecreaseFontSize => "Decrease reflow font size",
            Self::IncreaseFontSize => "Increase reflow font size",
            Self::TogglePdfReflow => "Toggle fixed-to-reflow view",
            Self::ToggleOutline => "Toggle Outline / TOC panel",
            Self::ToggleThumbnails => "Toggle Thumbnails panel",
            Self::ToggleAnnotations => "Toggle Annotations panel",
            Self::ToggleRedaction => "Toggle Redaction panel",
            Self::ToggleLayers => "Toggle Optional Content Layers panel",
            Self::ToggleForms => "Toggle AcroForm Fields panel",
            Self::ToggleSignatures => "Toggle Digital Signatures panel",
            Self::ToggleHistory => "Toggle Undo/Redo History panel",
            Self::ToggleColorPanel => "Toggle Color & Separations panel",
            Self::ToggleJsConsole => "Toggle JavaScript Console panel",
            Self::Undo => "Undo last PDF edit",
            Self::Redo => "Redo undone PDF edit",
            Self::CopySelection => "Copy selected text to clipboard",
            Self::OpenFileDialog => "Open document in new tab",
            Self::CloseTab => "Close current tab",
            Self::NextTab => "Switch to next tab",
            Self::PrevTab => "Switch to previous tab",
            Self::FocusNextWidget => "Focus next interactive form widget",
            Self::FocusPrevWidget => "Focus previous interactive form widget",
            Self::ToggleNightLight => "Toggle warm NightLight color temperature filter",
            Self::ToggleMarginAutoCrop => "Toggle automatic empty-margin cropping",
            Self::ToggleAltText => "Toggle Alt-Text inspector panel",
            Self::ToggleMediaPanel => "Toggle Media & Read Aloud panel",
            Self::Print => "Print active document",
            Self::ReadAloudToggle => "Toggle Read Aloud playback",
            Self::CycleCanvasTool => "Cycle interactive canvas annotation tool",
        }
    }
}

/// Mouse button identifiers independent of any windowing backend.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PointerButton {
    /// Primary (left) mouse button.
    Left,
    /// Middle mouse button (pan drag).
    Middle,
    /// Secondary (right) mouse button (quick-copy text selection drag).
    Right,
}

/// Mouse, wheel, and gesture events forwarded into the viewer state machine.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum PointerEvent {
    /// Pointer moved to physical pixel coordinates `(x, y)`.
    Move {
        /// Position in window pixels.
        pos: Point,
    },
    /// Mouse button pressed at `pos`.
    Down {
        /// Which button was pressed.
        button: PointerButton,
        /// Position in window pixels.
        pos: Point,
        /// Multi-click count (`1` single, `2` double-click word, `3` triple-click line/block).
        click_count: u8,
    },
    /// Mouse button released at `pos`.
    Up {
        /// Which button was released.
        button: PointerButton,
        /// Position in window pixels.
        pos: Point,
    },
    /// Scroll wheel or trackpad inertia delta (positive `dy` scrolls up, matching `winit`).
    Wheel {
        /// Horizontal scroll delta in logical lines/pixels.
        dx: f32,
        /// Vertical scroll delta in logical lines/pixels.
        dy: f32,
        /// Pointer position at time of wheel event.
        pos: Point,
        /// Modifier state: Shift pans horizontally, Ctrl zooms around `pos`.
        shift: bool,
        /// Whether Ctrl/Cmd is held.
        ctrl: bool,
    },
    /// Trackpad pinch magnification delta (`scale_delta > 0.0` zooms in).
    Pinch {
        /// Multiplicative delta from `winit::event::WindowEvent::PinchGesture`.
        delta: f32,
        /// Pointer position at time of gesture.
        pos: Point,
    },
}

/// Pointer cursor hint requested by the viewer for the platform window.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum CursorKind {
    /// Standard arrow pointer.
    #[default]
    Default,
    /// Clickable link or button hand cursor.
    Pointer,
    /// Text selection or editable form field I-beam cursor.
    Text,
    /// Viewport pan grabbing cursor.
    Grabbing,
    /// Annotation/redaction drawing crosshair.
    Crosshair,
}

/// Platform-side effect produced by processing a viewer event.
///
/// The headless library never opens OS dialogs, exits the process, or talks to the clipboard
/// directly; instead it returns typed [`PlatformCommand`] values for `platform.rs` to execute.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub enum PlatformCommand {
    /// Exit the desktop event loop cleanly.
    Exit,
    /// Copy UTF-8 text to the OS clipboard via `arboard`.
    CopyClipboard(String),
    /// Update the window title bar.
    SetWindowTitle(String),
    /// Enter or leave borderless fullscreen mode.
    SetFullscreen(FullscreenState),
    /// Resize the window's inner client area tightly around the current page (`w` shrinkwrap).
    ResizeWindow {
        /// Target logical width in pixels.
        width: u32,
        /// Target logical height in pixels.
        height: u32,
    },
    /// Update the OS pointer cursor shape.
    SetCursor(CursorKind),
    /// Request an OS "Open Document" file picker (`rfd`).
    PromptOpenFile,
    /// Request an OS "Save PDF As" file picker (`rfd`).
    PromptSaveAs {
        /// Suggested filename.
        suggested_name: String,
    },
    /// Request an OS file picker for a PKCS#12 certificate (`.p12` / `.pfx`) for signing (`rfd`).
    PromptPkcs12File,
    /// Request launching an external URI or application after the user explicitly confirmed.
    OpenExternalUri(String),
    /// Request opening a local file path (e.g. after confirming a `GoToR` remote file link).
    OpenLocalFile(PathBuf),
    /// Request opening the platform print workflow for the active document.
    PrintDocument,
    /// Request a screen-reader accessibility tree refresh.
    RefreshAccessibility,
    /// Schedule another frame redraw.
    RequestRedraw,
}

/// Desired window fullscreen state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FullscreenState {
    /// Normal windowed frame.
    Windowed,
    /// Borderless fullscreen covering the current monitor.
    Borderless,
}

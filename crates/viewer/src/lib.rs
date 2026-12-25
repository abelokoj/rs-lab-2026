//! Cross-platform pure-Rust desktop document viewer (`rupdf-viewer`).
//!
//! All viewer state, CLI parsing, customizable keymaps, viewport physics, photo-preserving dark
//! mode, ISO 32000-2 page transitions, progressive HTTP byte-range loading, bounded LRU tile
//! caching, interactive sidebar panels, `AccessKit` accessibility trees, and software UI
//! compositing live in testable library modules independent of the desktop window loop in
//! [`platform`].

#![forbid(unsafe_code)]

pub mod a11y;
pub mod actions;
pub mod cli;
pub mod color_mode;
pub mod error;
pub mod http;
pub mod keymap;
pub mod panels;
pub mod platform;
pub mod tabs;
pub mod tiles;
pub mod transitions;
pub mod ui;
pub mod viewport;

pub use a11y::{A11yTarget, AccessibilityTreeBuilder, ROOT_NODE_ID};
pub use actions::{
    Action, CursorKind, FullscreenState, PanelKind, PlatformCommand, PointerButton, PointerEvent,
};
pub use cli::{
    ColorFilterMode, DEFAULT_BLACK_TINT, DEFAULT_DPI, DEFAULT_WHITE_TINT, DocumentTarget,
    InitialZoomMode, MAX_DPI, MIN_DPI, OpenTarget, ViewerConfig, usage_text,
};
pub use color_mode::{
    DisplayColorSettings, apply_color_settings_rgba8, apply_photo_preserving_dark_mode,
    dark_mode_invert_luminance, detect_photo_regions, postprocess_pixmap_to_rgba8,
};
pub use error::ViewerError;
pub use http::{
    DEFAULT_CHUNK_SIZE, DEFAULT_MAX_DOWNLOAD_BYTES, HttpConfig, HttpProgress, HttpRangeSource,
    HttpTransport, ProbeInfo, RangeResponse, UreqTransport, parse_content_range,
};
pub use keymap::{
    HelpEntry, KeyChord, KeyCode, KeyResolution, Keymap, KeymapConflict, Modifiers, PrefixState,
};
pub use panels::{
    AnnotationSpec, AnnotationSummary, AnnotationsPanel, ColorPanel, FormFieldSummary, FormsPanel,
    HistoryEntry, JsConsentState, JsConsolePanel, JsLogEntry, JsLogKind, JsWorker, LayerRow,
    LayersPanel, OutlinePanel, OutlineRow, RedactionPanel, SearchPanel, SignatureFieldInfo,
    SignaturesPanel, SnapshotHistory, ThumbnailPanel,
};
pub use platform::run_desktop;
pub use tabs::{
    DocumentSource, DocumentTab, ModalDialog, PendingHttpLoad, TabId, TextSelectionState, ViewerApp,
};
pub use tiles::{
    AsyncTileWorker, DEFAULT_PREVIEW_CACHE_BYTES, DEFAULT_THUMBNAIL_CACHE_BYTES,
    DEFAULT_TILE_CACHE_BYTES, LOW_RES_PREVIEW_DPI, PreviewKey, RenderOutput, THUMBNAIL_MAX_SIDE_PX,
    TILE_SIZE, ThumbnailKey, TileBitmap, TileCache, TileKey, render_page_transition_frame,
    render_preview, render_thumbnail, render_visible_tiles_sync,
};
pub use transitions::{RgbaFrame, TransitionSpec, TransitionState, composite_transition};
pub use ui::{
    Framebuffer, UiCompositor, UiFontCache, UiHitRegion, UiHitTarget, UiLayout, UiTheme,
    dispatch_chrome_click,
};
pub use viewport::{BookmarkPos, FitMode, NavHistory, PagePlacement, Rotation, ViewMode, Viewport};

// Compile-time thread-safety contract assertions for every core library state type.
const _: () = {
    const fn assert_send_sync<T: Send + Sync + 'static>() {}

    assert_send_sync::<ViewerConfig>();
    assert_send_sync::<ViewerError>();
    assert_send_sync::<Action>();
    assert_send_sync::<PanelKind>();
    assert_send_sync::<PlatformCommand>();
    assert_send_sync::<PointerEvent>();
    assert_send_sync::<Keymap>();
    assert_send_sync::<PrefixState>();
    assert_send_sync::<Viewport>();
    assert_send_sync::<NavHistory>();
    assert_send_sync::<DisplayColorSettings>();
    assert_send_sync::<RgbaFrame>();
    assert_send_sync::<TransitionSpec>();
    assert_send_sync::<TransitionState>();
    assert_send_sync::<HttpConfig>();
    assert_send_sync::<HttpRangeSource>();
    assert_send_sync::<UreqTransport>();
    assert_send_sync::<TileKey>();
    assert_send_sync::<TileBitmap>();
    assert_send_sync::<TileCache>();
    assert_send_sync::<AsyncTileWorker>();
    assert_send_sync::<SnapshotHistory>();
    assert_send_sync::<OutlinePanel>();
    assert_send_sync::<ThumbnailPanel>();
    assert_send_sync::<LayersPanel>();
    assert_send_sync::<SearchPanel>();
    assert_send_sync::<AnnotationsPanel>();
    assert_send_sync::<FormsPanel>();
    assert_send_sync::<RedactionPanel>();
    assert_send_sync::<SignaturesPanel>();
    assert_send_sync::<JsWorker>();
    assert_send_sync::<JsConsolePanel>();
    assert_send_sync::<ColorPanel>();
    assert_send_sync::<PendingHttpLoad>();
    assert_send_sync::<DocumentTab>();
    assert_send_sync::<ViewerApp>();
    assert_send_sync::<AccessibilityTreeBuilder>();
    assert_send_sync::<Framebuffer>();
    assert_send_sync::<UiFontCache>();
    assert_send_sync::<UiCompositor>();
    assert_send_sync::<UiLayout>();
};

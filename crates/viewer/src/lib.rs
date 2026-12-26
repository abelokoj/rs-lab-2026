//! Cross-platform pure-Rust desktop document viewer (`rupdf-viewer`).
//!
//! All viewer state, CLI parsing, customizable keymaps, viewport physics, photo-preserving dark
//! mode, ISO 32000-2 page transitions, progressive HTTP byte-range loading, bounded LRU tile
//! caching, interactive sidebar panels, `AccessKit` accessibility trees, and software UI
//! compositing live in testable library modules independent of the desktop window loop in
//! [`platform`].

#![forbid(unsafe_code)]

pub mod a11y;
pub mod accessibility_media;
pub mod actions;
pub mod canvas_tools;
pub mod cli;
pub mod color_mode;
pub mod error;
pub mod gestures;
pub mod http;
pub mod keymap;
pub mod panels;
pub mod platform;
pub mod print_job;
pub mod synctex;
pub mod tabs;
pub mod tiles;
pub mod transitions;
pub mod ui;
pub mod viewport;

pub use a11y::{A11yTarget, AccessibilityTreeBuilder, ROOT_NODE_ID};
pub use accessibility_media::{
    DEFAULT_OCR_DPI, MAX_SPEECH_RATE, MIN_SPEECH_RATE, MediaAttachmentItem, MediaConsent,
    MediaKind, MediaPanel, MediaPayload, MockSpeechBackend, ReadAloudController, ReadAloudSentence,
    ReadAloudState, SpeechBackend, ViewerOcrBackend, ViewerOcrController, ViewerOcrRegion,
    ViewerOcrResult, ViewerOcrSpan,
};
pub use actions::{
    Action, CursorKind, FullscreenState, PanelKind, PlatformCommand, PointerButton, PointerEvent,
};
pub use canvas_tools::{
    AltTextItem, AltTextPanel, CanvasDraftCommit, CanvasTool, CanvasToolState, InkSample,
    MeasureTool, MeasureUnit, MeasurementResult, PageScale, PolygonClosure,
};
pub use cli::{
    ColorFilterMode, DEFAULT_BLACK_TINT, DEFAULT_DPI, DEFAULT_WHITE_TINT, DocumentTarget,
    InitialZoomMode, MAX_DPI, MIN_DPI, OpenTarget, ViewerConfig, usage_text,
};
pub use color_mode::{
    DEFAULT_MARGIN_CROP_THRESHOLD, DEFAULT_NIGHT_LIGHT_KELVIN, DisplayColorSettings,
    MAX_NIGHT_LIGHT_KELVIN, MIN_NIGHT_LIGHT_KELVIN, MarginAutoCrop, NightLight,
    apply_color_settings_rgba8, apply_night_light_rgba8, apply_photo_preserving_dark_mode,
    dark_mode_invert_luminance, detect_content_crop_box, detect_photo_regions,
    postprocess_pixmap_to_rgba8,
};
pub use error::ViewerError;
pub use gestures::{
    DEFAULT_SWIPE_THRESHOLD_PX, GestureEvent, GestureRecognizer, PenSample, StrokeVertex,
    SwipeDirection, TouchPhase, TouchPoint,
};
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
pub use print_job::{
    CollationMode, DEFAULT_PRINT_DPI, LETTER_HEIGHT_PT, LETTER_WIDTH_PT, MemorySpooler,
    PrintColorMode, PrintDuplex, PrintJobConfig, PrintJobSummary, PrintOrientation, PrintPageRange,
    PrintPageRaster, PrintScalingMode, PrintSpooler, RecordedPrintJob, SystemCommandSpooler,
    execute_print_job,
};
pub use synctex::{SyncTeXIndex, SyncTeXNodeKind, SyncTeXSourceLocation, SyncTeXTarget};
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
    // Phase 21 viewer state types
    assert_send_sync::<NightLight>();
    assert_send_sync::<MarginAutoCrop>();
    assert_send_sync::<SignatureFieldInfo>();
    assert_send_sync::<CanvasTool>();
    assert_send_sync::<InkSample>();
    assert_send_sync::<CanvasToolState>();
    assert_send_sync::<CanvasDraftCommit>();
    assert_send_sync::<AltTextItem>();
    assert_send_sync::<AltTextPanel>();
    assert_send_sync::<MeasureUnit>();
    assert_send_sync::<PolygonClosure>();
    assert_send_sync::<PageScale>();
    assert_send_sync::<MeasurementResult>();
    assert_send_sync::<MeasureTool>();
    assert_send_sync::<PrintPageRange>();
    assert_send_sync::<PrintScalingMode>();
    assert_send_sync::<PrintDuplex>();
    assert_send_sync::<PrintOrientation>();
    assert_send_sync::<PrintColorMode>();
    assert_send_sync::<CollationMode>();
    assert_send_sync::<PrintJobConfig>();
    assert_send_sync::<PrintPageRaster>();
    assert_send_sync::<PrintJobSummary>();
    assert_send_sync::<RecordedPrintJob>();
    assert_send_sync::<MemorySpooler>();
    assert_send_sync::<SystemCommandSpooler>();
    assert_send_sync::<SyncTeXTarget>();
    assert_send_sync::<SyncTeXSourceLocation>();
    assert_send_sync::<SyncTeXNodeKind>();
    assert_send_sync::<SyncTeXIndex>();
    assert_send_sync::<ReadAloudState>();
    assert_send_sync::<ReadAloudSentence>();
    assert_send_sync::<MockSpeechBackend>();
    assert_send_sync::<ReadAloudController>();
    assert_send_sync::<ViewerOcrRegion>();
    assert_send_sync::<ViewerOcrSpan>();
    assert_send_sync::<ViewerOcrResult>();
    assert_send_sync::<ViewerOcrController>();
    assert_send_sync::<MediaKind>();
    assert_send_sync::<MediaConsent>();
    assert_send_sync::<MediaAttachmentItem>();
    assert_send_sync::<MediaPayload>();
    assert_send_sync::<MediaPanel>();
    assert_send_sync::<TouchPhase>();
    assert_send_sync::<TouchPoint>();
    assert_send_sync::<PenSample>();
    assert_send_sync::<SwipeDirection>();
    assert_send_sync::<GestureEvent>();
    assert_send_sync::<StrokeVertex>();
    assert_send_sync::<GestureRecognizer>();
};

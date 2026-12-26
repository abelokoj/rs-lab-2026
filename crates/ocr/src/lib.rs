//! Pure-Rust optical character recognition (`OCR`), layout analysis, neural inference runtime,
//! selective OCR, and searchable PDF/text output for `RuPDF`.
//!
//! `rupdf-ocr` implements Phase 12 of `RuPDF` with `#![forbid(unsafe_code)]`, zero C/C++ FFI,
//! and zero automatic network downloads:
//!
//! - **Language & script registry ([`lang`]):** Parses `MuPDF`/Tesseract language strings
//!   (`eng`, `eng+deu`, `chi_sim`, `jpn_vert`, `ara`), ISO 639/BCP 47 codes, and ISO 15924
//!   script tags.
//! - **Local model store & `Safetensors` reader ([`model`]):** Verifies `SHA-256` checksums and
//!   reads `F32`/`F16`/`BF16` weights plus declarative JSON architecture manifests from local
//!   directories or memory.
//! - **Safe neural runtime & `CTC` decoding ([`nn`]):** Pure-Rust `Conv2d`, `BatchNorm2d`,
//!   `LayerNorm`, activations, pooling, bilinear resize, `Linear`, `BiLSTM`,
//!   `MultiHeadAttention`, and greedy / prefix beam-search `CTC` decoders with bounding-box
//!   projection.
//! - **Preprocessing & layout analysis ([`preprocess`], [`layout`]):** Grayscale extraction from
//!   [`rupdf_render::Pixmap`] and [`rupdf_codec::image::ImageData`], Otsu / Sauvola / Niblack
//!   binarization, skew detection & deskewing, morphology, two-pass union-find connected
//!   components, `RLSA`, recursive `XY-cut`, and `0°`/`90°`/`180°`/`270°` orientation detection.
//! - **Selective OCR ([`selective`]):** Skips already-searchable pages or targets only textless
//!   image regions on hybrid pages.
//! - **Pluggable engines ([`engine`], [`ocrs_engine`]):** [`OcrEngine`] trait with
//!   [`OcrsEngine`] (`ocrs` + `rten` `.rten` models), [`NeuralOcrEngine`], and an explicit-only
//!   [`TemplateOcrEngine`] (synthesizable from any [`rupdf_font::Font`]).
//! - **Display device & 7 output formats ([`device`], [`pipeline`]):** [`OcrDevice`], parallel
//!   multi-page [`ocr_document`], and `ocr.txt`, `ocr.html`, `ocr.xhtml`, `ocr.stext`,
//!   `ocr.stext.json`, `ocr.trace`, and `ocr.pdf`.

#![forbid(unsafe_code)]

pub mod device;
pub mod doc_intel;
pub mod engine;
mod error;
pub mod lang;
pub mod layout;
pub mod model;
pub mod nn;
pub mod ocrs_engine;
pub mod pipeline;
pub mod preprocess;
pub mod selective;

pub use device::{OcrDevice, emit_ocr_result};
pub use doc_intel::{
    ChartKind, ClassifiedBlock, DocBlockKind, ExtractedChartTable, KeyValuePair, LayoutClassifier,
    extract_charts_from_display_list, extract_key_value_pairs,
};
pub use engine::{
    DEFAULT_LATIN_CHARSET, DeskewMode, NeuralOcrEngine, OcrBlock, OcrChar, OcrEngine,
    OcrEngineKind, OcrLine, OcrOptions, OcrResult, OcrWord, OrientationMode, TemplateOcrEngine,
};
pub use error::OcrError;
pub use lang::{LanguageCode, LanguageSpec, Script, WritingDirection, char_script, detect_script};
pub use layout::{
    ConnectedComponent, Connectivity, LayoutBlock, LayoutLine, LayoutWord, Orientation, PageLayout,
    classify_region_script, detect_orientation, find_connected_components, rlsa_blocks,
    rlsa_horizontal, rlsa_vertical, segment_page, segment_page_with_direction,
    sort_line_boxes_reading_order, xy_cut_blocks, xy_cut_blocks_with_direction,
};
pub use model::{
    ActivationKind, ChecksumPolicy, DirectoryModelSource, LayerSpec, LoadedModelBundle,
    MemoryModelSource, ModelManifest, ModelPartManifest, ModelSource, ModelStore,
    SUPPORTED_MANIFEST_VERSION, SafetensorsEntry, SafetensorsFile, TensorDType, TensorInfo,
    bf16_to_f32, f16_to_f32, serialize_safetensors, sha256_hex, verify_sha256,
};
pub use nn::{
    BiLstmWeights, Conv2dParams, CtcDecodeMode, CtcDecodedLine, DecodedChar, DecodedWord,
    LstmDirectionWeights, MultiHeadAttentionWeights, Tensor, adaptive_avg_pool_2d,
    apply_activation_in_place, avg_pool_2d, batch_norm_2d, bi_lstm, bilinear_resize, conv2d,
    ctc_beam_search_decode, ctc_greedy_decode, flatten_to_sequence, layer_norm, linear,
    log_softmax_last_dim, max_pool_2d, multi_head_attention, run_manifest_graph, softmax_last_dim,
};
pub use ocrs_engine::{DEFAULT_DETECTION_MODEL_FILE, DEFAULT_RECOGNITION_MODEL_FILE, OcrsEngine};
pub use pipeline::{
    OcrDocumentPage, OcrDocumentResult, OcrOutputFormat, OcrWriteOptions, ocr_display_list,
    ocr_document, ocr_document_to_writer, write_ocr_output,
};
pub use preprocess::{
    BinarizeMethod, BinaryImage, GrayBuffer, binarize, deskew_pixmap, estimate_skew,
    otsu_threshold, otsu_threshold_with_separability,
};
pub use selective::{
    InvisibleTextPolicy, OcrScope, PageOcrDecision, SelectiveAnalysis, SelectiveOptions,
    analyze_display_list,
};

const _: () = {
    const fn assert_shared<T: Send + Sync + 'static>() {}
    assert_shared::<OcrError>();
    assert_shared::<DocBlockKind>();
    assert_shared::<ClassifiedBlock>();
    assert_shared::<LayoutClassifier>();
    assert_shared::<ChartKind>();
    assert_shared::<ExtractedChartTable>();
    assert_shared::<KeyValuePair>();
    assert_shared::<Script>();
    assert_shared::<WritingDirection>();
    assert_shared::<LanguageCode>();
    assert_shared::<LanguageSpec>();
    assert_shared::<TensorDType>();
    assert_shared::<TensorInfo>();
    assert_shared::<SafetensorsFile>();
    assert_shared::<ActivationKind>();
    assert_shared::<LayerSpec>();
    assert_shared::<ModelPartManifest>();
    assert_shared::<ModelManifest>();
    assert_shared::<DirectoryModelSource>();
    assert_shared::<MemoryModelSource>();
    assert_shared::<LoadedModelBundle>();
    assert_shared::<ChecksumPolicy>();
    assert_shared::<ModelStore>();
    assert_shared::<Tensor>();
    assert_shared::<Conv2dParams>();
    assert_shared::<LstmDirectionWeights>();
    assert_shared::<BiLstmWeights>();
    assert_shared::<MultiHeadAttentionWeights>();
    assert_shared::<CtcDecodeMode>();
    assert_shared::<DecodedChar>();
    assert_shared::<DecodedWord>();
    assert_shared::<CtcDecodedLine>();
    assert_shared::<GrayBuffer>();
    assert_shared::<BinaryImage>();
    assert_shared::<BinarizeMethod>();
    assert_shared::<Connectivity>();
    assert_shared::<Orientation>();
    assert_shared::<ConnectedComponent>();
    assert_shared::<LayoutWord>();
    assert_shared::<LayoutLine>();
    assert_shared::<LayoutBlock>();
    assert_shared::<PageLayout>();
    assert_shared::<OcrScope>();
    assert_shared::<InvisibleTextPolicy>();
    assert_shared::<SelectiveOptions>();
    assert_shared::<PageOcrDecision>();
    assert_shared::<SelectiveAnalysis>();
    assert_shared::<DeskewMode>();
    assert_shared::<OrientationMode>();
    assert_shared::<OcrEngineKind>();
    assert_shared::<OcrOptions>();
    assert_shared::<OcrChar>();
    assert_shared::<OcrWord>();
    assert_shared::<OcrLine>();
    assert_shared::<OcrBlock>();
    assert_shared::<OcrResult>();
    assert_shared::<NeuralOcrEngine>();
    assert_shared::<OcrsEngine>();
    assert_shared::<TemplateOcrEngine>();
    assert_shared::<OcrDevice<rupdf_display::DisplayListBuilder>>();
    assert_shared::<OcrOutputFormat>();
    assert_shared::<OcrWriteOptions>();
    assert_shared::<OcrDocumentPage>();
    assert_shared::<OcrDocumentResult>();
};

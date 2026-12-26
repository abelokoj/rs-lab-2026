//! WebAssembly (`wasm-bindgen`) bindings for `RuPDF`.
//!
//! Exports all 28+ WebAssembly classes (`Document`, `PDFDocument`, `Page`, `PDFPage`, `Link`,
//! `Pixmap`, `DisplayList`, `Device`, `DrawDevice`, `DisplayListDevice`, `BBoxDevice`,
//! `StructuredText`, `ColorSpace`, `ColorParams`, `Font`, `Image`, `Path`, `StrokeState`, `Shade`,
//! `Text`, `Buffer`, `Archive`, `Cookie`, `OutlineIterator`, `PDFObject`, `PDFAnnotation`,
//! `PDFWidget`, `PDFGraftMap`, `Story`, `DocumentWriter`) plus `ProgressiveDocument`, `Barcode`,
//! and `OcrEngine`.
//!
//! All core logic lives in pure-Rust helper methods returning [`error::WasmResult`] so native host
//! unit tests (`#[cfg(test)]`) exercise the bindings without requiring a browser runtime.
//! Zero manual `unsafe` blocks are used anywhere in this crate.

pub mod document;
pub mod error;
pub mod extras;
pub mod graphics;
pub mod history;
pub mod pdf;
pub mod stext;

#[cfg(all(target_arch = "wasm32", target_os = "unknown"))]
use getrandom_02 as _;
#[cfg(all(target_arch = "wasm32", target_os = "unknown"))]
use getrandom_04 as _;
use wasm_bindgen::prelude::*;

pub use document::{
    Archive, Buffer, Cookie, DisplayList, Document, DocumentWriter, OutlineIterator, Page,
    ProgressiveDocument,
};
pub use extras::{Barcode, OcrEngine};
pub use graphics::{
    BBoxDevice, ColorParams, ColorSpace, Device, DisplayListDevice, DrawDevice, Font, Image, Path,
    Pixmap, Shade, StrokeState, Text,
};
pub use pdf::{
    Link, PDFAnnotation, PDFDocument, PDFGraftMap, PDFObject, PDFPage, PDFWidget, Story,
};
pub use stext::StructuredText;

/// Installs `console_error_panic_hook` once when the WASM module initializes.
#[wasm_bindgen(start)]
pub fn start() {
    console_error_panic_hook::set_once();
}

/// Returns the `rupdf-wasm` crate version string.
#[wasm_bindgen]
#[must_use]
pub fn version() -> String {
    env!("CARGO_PKG_VERSION").to_owned()
}

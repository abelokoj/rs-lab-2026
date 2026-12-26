//! JNI native library for `RuPDF`, targeting desktop JVM (Java 17+) and Android.
//!
//! All Java handles are backed by [`handles::HandleTable`], storing thread-safe `Arc` values behind
//! monotonic `i64` identifiers so double-free and use-after-free bugs are impossible across the JNI
//! boundary. Every `#[unsafe(no_mangle)] pub extern "system" fn` entry point executes inside
//! `jni::EnvUnowned::with_env` (which catches panics with `std::panic::catch_unwind`) and translates
//! Rust errors and panics into `org.rupdf.TryLaterException` or `org.rupdf.RuPdfException` via
//! [`error::ThrowRuPdfException`].

pub mod convert;
pub mod doc;
pub mod dom_ext;
pub mod error;
pub mod graphics;
pub mod handles;
pub mod pdf;
pub mod pdf_annot;
pub mod stext;

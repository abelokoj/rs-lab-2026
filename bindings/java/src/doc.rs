//! JNI entry points for `Context`, `Cookie`/`CancelToken`, `Document`, `Page`, `DisplayList`,
//! `Outline`, `OutlineIterator`, `Buffer`, `Archive`, `TreeArchive`, and `DocumentWriter`.

use std::fs;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};

use jni::EnvUnowned;
use jni::objects::{JByteArray, JClass, JFloatArray, JIntArray, JObjectArray, JString};
use jni::sys::{jboolean, jfloat, jint, jlong};
use rupdf::{
    CompareOptions, DisplayOptions, Document, MetadataKey, OpenOptions, OutputFormat, PageExtras,
    Permissions, RenderConfig, SearchOptions, Sink, WriterOptions, compare_documents,
    create_writer,
};
use rupdf_core::archive::{FolderArchive, MemoryArchive, MultiArchive, open as open_archive};
use rupdf_core::{CancelToken, IntRect, Limits, Matrix};
use rupdf_display::{Destination, DestinationView, LinkTarget, OutlineItem, ReplayOptions};
use rupdf_pdf::protect::{read_metadata, set_metadata as set_pdf_metadata, set_outline};
use rupdf_pdf::syntax::Available;
use rupdf_render::{AlphaChannel, Background, Depth};
use serde::Serialize;

use crate::convert::{
    LinkDto, LinkTargetDto, OutlineDto, index_from_jint, matrix_from_coords, new_byte_array,
    new_float_array, new_int_array, new_jstring, quad_to_array, read_bytes, read_opt_string,
    read_string, rect_from_coords, rect_to_array, to_json_jstring, usize_to_jint,
};
use crate::error::{BindingResult, JniBindingError, ThrowRuPdfException};
use crate::handles::{
    ArcArchiveAdapter, CookieState, DocumentSession, HandleEntry, NativeDeviceKind, OutlineCursor,
    WriterSession, global_handles,
};

/// Releases any native handle allocated by `rupdf-java`. Idempotent for closed or zero handles.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_release<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    handle: jlong,
) -> jboolean {
    unowned_env
        .with_env(|_env| -> BindingResult<jboolean> { Ok(global_handles().release(handle)) })
        .resolve::<ThrowRuPdfException>()
}

/// Returns the crate version string of `rupdf-java`.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_version<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
) -> JString<'local> {
    unowned_env
        .with_env(|env| -> BindingResult<JString<'local>> {
            new_jstring(env, env!("CARGO_PKG_VERSION"))
        })
        .resolve::<ThrowRuPdfException>()
}

/// Returns the count of currently live native handles (for leak detection and diagnostics).
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_activeHandleCount<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
) -> jlong {
    unowned_env
        .with_env(|_env| -> BindingResult<jlong> {
            Ok(i64::try_from(global_handles().len()).unwrap_or(i64::MAX))
        })
        .resolve::<ThrowRuPdfException>()
}

// ---------------------------------------------------------------------------
// Cookie / CancelToken
// ---------------------------------------------------------------------------

/// Allocates a new cooperative [`CookieState`] backing `Cookie` and `CancelToken`.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_cancelTokenNew<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
) -> jlong {
    unowned_env
        .with_env(|_env| -> BindingResult<jlong> {
            Ok(global_handles().insert(HandleEntry::CancelToken(Arc::new(CookieState::new()))))
        })
        .resolve::<ThrowRuPdfException>()
}

/// Triggers cancellation on a [`CancelToken`].
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_cancelTokenAbort<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    handle: jlong,
) {
    unowned_env
        .with_env(|_env| -> BindingResult<()> {
            let token = global_handles().cancel_token(handle)?;
            token.cancel();
            Ok(())
        })
        .resolve::<ThrowRuPdfException>();
}

/// Returns whether a [`CancelToken`] has been cancelled.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_cancelTokenIsAborted<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    handle: jlong,
) -> jboolean {
    unowned_env
        .with_env(|_env| -> BindingResult<jboolean> {
            let token = global_handles().cancel_token(handle)?;
            Ok(token.is_cancelled())
        })
        .resolve::<ThrowRuPdfException>()
}

/// Returns `[aborted(0/1), incomplete(0/1), progress, progressMax, errors]` of a `Cookie`.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_cookieMetrics<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    handle: jlong,
) -> JIntArray<'local> {
    unowned_env
        .with_env(|env| -> BindingResult<JIntArray<'local>> {
            let cookie = global_handles().cookie(handle)?;
            let metrics = [
                i32::from(cookie.token.is_cancelled()),
                i32::from(cookie.incomplete.load(Ordering::Relaxed)),
                cookie.progress.load(Ordering::Relaxed),
                cookie.progress_max.load(Ordering::Relaxed),
                cookie.errors.load(Ordering::Relaxed),
            ];
            new_int_array(env, &metrics)
        })
        .resolve::<ThrowRuPdfException>()
}

/// Updates `Cookie` counters (`0`=setIncomplete, `1`=setProgress, `2`=setProgressMax,
/// `3`=setErrorCount, `4`=incrementErrorCount, `5`=reset).
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_cookieUpdate<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    handle: jlong,
    op: jint,
    value: jint,
) {
    unowned_env
        .with_env(|_env| -> BindingResult<()> {
            let cookie = global_handles().cookie(handle)?;
            match op {
                0 => cookie.incomplete.store(value != 0, Ordering::Relaxed),
                1 => cookie.progress.store(value, Ordering::Relaxed),
                2 => cookie.progress_max.store(value, Ordering::Relaxed),
                3 => cookie.errors.store(value, Ordering::Relaxed),
                4 => {
                    cookie.errors.fetch_add(1, Ordering::Relaxed);
                }
                5 => {
                    cookie.incomplete.store(false, Ordering::Relaxed);
                    cookie.progress.store(0, Ordering::Relaxed);
                    cookie.progress_max.store(0, Ordering::Relaxed);
                    cookie.errors.store(0, Ordering::Relaxed);
                }
                _ => {}
            }
            Ok(())
        })
        .resolve::<ThrowRuPdfException>();
}

// ---------------------------------------------------------------------------
// Document
// ---------------------------------------------------------------------------

/// Opens any supported document format from a filesystem path.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_docOpenPath<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    path: JString<'local>,
) -> jlong {
    unowned_env
        .with_env(|env| -> BindingResult<jlong> {
            let path_str = read_string(env, &path, "path")?;
            let doc = Document::open(path_str)?;
            let session = Arc::new(Mutex::new(DocumentSession::new(doc)));
            Ok(global_handles().insert(HandleEntry::Document(session)))
        })
        .resolve::<ThrowRuPdfException>()
}

/// Opens any supported document format from an in-memory byte array with an optional magic/hint.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_docOpenBytes<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    bytes: JByteArray<'local>,
    magic: JString<'local>,
) -> jlong {
    unowned_env
        .with_env(|env| -> BindingResult<jlong> {
            let data = read_bytes(env, &bytes, "bytes")?;
            let hint = read_opt_string(env, &magic)?;
            let doc =
                Document::from_bytes(Arc::from(data), hint.as_deref(), &OpenOptions::default())?;
            let session = Arc::new(Mutex::new(DocumentSession::new(doc)));
            Ok(global_handles().insert(HandleEntry::Document(session)))
        })
        .resolve::<ThrowRuPdfException>()
}

/// Opens a partially downloaded PDF using progressive available ranges (`[start0, end0, ...]`).
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_docOpenProgressive<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    bytes: JByteArray<'local>,
    total_len: jlong,
    ranges: JIntArray<'local>,
    magic: JString<'local>,
) -> jlong {
    unowned_env
        .with_env(|env| -> BindingResult<jlong> {
            let data = read_bytes(env, &bytes, "bytes")?;
            let hint = read_opt_string(env, &magic)?;
            let total = usize::try_from(total_len).map_err(|_| {
                JniBindingError::InvalidArgument("totalLen must be non-negative".into())
            })?;
            let mut open_opts = OpenOptions::default();
            if !ranges.is_null() {
                let raw = crate::convert::read_ints(env, &ranges, "ranges")?;
                let mut parsed = Vec::with_capacity(raw.len() / 2);
                for pair in raw.chunks_exact(2) {
                    let start = index_from_jint(pair[0], "range start")?;
                    let end = index_from_jint(pair[1], "range end")?;
                    if start < end {
                        parsed.push(start..end);
                    }
                }
                open_opts.available = Some(Available {
                    total_len: total,
                    ranges: parsed,
                });
            } else {
                open_opts.available = Some(Available::prefix(data.len(), total));
            }
            let doc = Document::from_bytes(Arc::from(data), hint.as_deref(), &open_opts)?;
            let session = Arc::new(Mutex::new(DocumentSession::new(doc)));
            Ok(global_handles().insert(HandleEntry::Document(session)))
        })
        .resolve::<ThrowRuPdfException>()
}

/// Returns whether the document is encrypted and requires a password.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_docNeedsPassword<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    handle: jlong,
) -> jboolean {
    unowned_env
        .with_env(|_env| -> BindingResult<jboolean> {
            let doc = global_handles().document(handle)?;
            let guard = doc.lock().expect("document session lock poisoned");
            Ok(guard.document.needs_password())
        })
        .resolve::<ThrowRuPdfException>()
}

/// Attempts to authenticate an encrypted document with `password`.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_docAuthenticatePassword<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    handle: jlong,
    password: JString<'local>,
) -> jboolean {
    unowned_env
        .with_env(|env| -> BindingResult<jboolean> {
            let pwd = read_string(env, &password, "password")?;
            let doc = global_handles().document(handle)?;
            let mut guard = doc.lock().expect("document session lock poisoned");
            let ok = guard.document.authenticate(&pwd)?;
            if ok
                && guard.history.is_none()
                && let Some(file) = guard.document.pdf_file().cloned()
            {
                guard.history = Some(crate::handles::PdfSnapshotHistory::new(file));
            }
            Ok(ok)
        })
        .resolve::<ThrowRuPdfException>()
}

/// Returns the page count of the document.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_docCountPages<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    handle: jlong,
) -> jint {
    unowned_env
        .with_env(|_env| -> BindingResult<jint> {
            let doc = global_handles().document(handle)?;
            let snapshot = doc
                .lock()
                .expect("document session lock poisoned")
                .document
                .clone();
            let count = snapshot.try_page_count(snapshot.cancel_token())?;
            Ok(usize_to_jint(count))
        })
        .resolve::<ThrowRuPdfException>()
}

/// Loads a 0-based page from the document and returns its native handle.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_docLoadPage<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    handle: jlong,
    page_index: jint,
) -> jlong {
    unowned_env
        .with_env(|_env| -> BindingResult<jlong> {
            let index = index_from_jint(page_index, "pageIndex")?;
            let doc = global_handles().document(handle)?;
            let snapshot = doc
                .lock()
                .expect("document session lock poisoned")
                .document
                .clone();
            let page = snapshot.page(index)?;
            Ok(global_handles().insert(HandleEntry::Page {
                page: Arc::new(page),
                doc_handle: handle,
            }))
        })
        .resolve::<ThrowRuPdfException>()
}

/// Returns whether this document supports reflowable pagination (`layout`).
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_docIsReflowable<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    handle: jlong,
) -> jboolean {
    unowned_env
        .with_env(|_env| -> BindingResult<jboolean> {
            let doc = global_handles().document(handle)?;
            let guard = doc.lock().expect("document session lock poisoned");
            Ok(guard.document.is_reflowable())
        })
        .resolve::<ThrowRuPdfException>()
}

/// Re-lays out a reflowable document to `(width, height, em)` in points.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_docLayout<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    handle: jlong,
    width: jfloat,
    height: jfloat,
    em: jfloat,
) {
    unowned_env
        .with_env(|_env| -> BindingResult<()> {
            let doc = global_handles().document(handle)?;
            let mut guard = doc.lock().expect("document session lock poisoned");
            let mut layout = guard.document.layout().clone();
            layout.width = width;
            layout.height = height;
            layout.font_size = em;
            if let Some(updated) = guard.document.with_layout(&layout) {
                guard.document = updated;
            }
            Ok(())
        })
        .resolve::<ThrowRuPdfException>();
}

/// Looks up a metadata key (`format`, `encryption`, `info:Title`, `info:Author`, etc.).
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_docGetMetaData<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    handle: jlong,
    key: JString<'local>,
) -> JString<'local> {
    unowned_env
        .with_env(|env| -> BindingResult<JString<'local>> {
            let key_str = read_string(env, &key, "key")?;
            let meta_key = parse_metadata_key(&key_str);
            let doc = global_handles().document(handle)?;
            let guard = doc.lock().expect("document session lock poisoned");
            match meta_key.and_then(|k| guard.document.metadata(k)) {
                Some(val) => new_jstring(env, &val),
                None => Ok(JString::default()),
            }
        })
        .resolve::<ThrowRuPdfException>()
}

/// Updates a metadata key on an editable PDF document (`info:Title`, `info:Author`, etc.).
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_docSetMetaData<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    handle: jlong,
    key: JString<'local>,
    value: JString<'local>,
) {
    unowned_env
        .with_env(|env| -> BindingResult<()> {
            let key_str = read_string(env, &key, "key")?;
            let val_opt = read_opt_string(env, &value)?;
            let doc = global_handles().document(handle)?;
            let mut guard = doc.lock().expect("document session lock poisoned");
            let file = guard
                .document
                .pdf_file()
                .cloned()
                .ok_or(rupdf::Error::NotPdf)?;
            let mut meta = read_metadata(&file);
            match parse_metadata_key(&key_str) {
                Some(MetadataKey::Title) => meta.title = val_opt,
                Some(MetadataKey::Author) => meta.author = val_opt,
                Some(MetadataKey::Subject) => meta.subject = val_opt,
                Some(MetadataKey::Keywords) => meta.keywords = val_opt,
                Some(MetadataKey::Creator) => meta.creator = val_opt,
                Some(MetadataKey::Producer) => meta.producer = val_opt,
                Some(MetadataKey::Language) => meta.language = val_opt,
                _ => {
                    return Err(JniBindingError::InvalidArgument(format!(
                        "unsupported writable metadata key: {key_str}"
                    )));
                }
            }
            let updated = set_pdf_metadata(&file, &meta);
            guard.push_pdf_file(updated, "set metadata")
        })
        .resolve::<ThrowRuPdfException>();
}

/// Resolves an internal URI (`#page=N`, `#N`, or named destination) into a [`LinkTargetDto`] JSON string.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_docResolveLinkJson<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    handle: jlong,
    uri: JString<'local>,
) -> JString<'local> {
    unowned_env
        .with_env(|env| -> BindingResult<JString<'local>> {
            let raw = read_string(env, &uri, "uri")?;
            let doc = global_handles().document(handle)?;
            let snapshot = doc
                .lock()
                .expect("document session lock poisoned")
                .document
                .clone();
            let trimmed = raw.strip_prefix('#').unwrap_or(&raw);
            if let Some(num_str) = trimmed.strip_prefix("page=")
                && let Ok(one_based) = num_str.parse::<usize>()
                && one_based >= 1
            {
                let dest = Destination {
                    page: one_based - 1,
                    view: DestinationView::Fit,
                };
                return to_json_jstring(env, &LinkTargetDto::from_destination(dest));
            }
            if let Some(dest) = snapshot.named_destination(trimmed) {
                return to_json_jstring(env, &LinkTargetDto::from_destination(dest));
            }
            if let Ok(one_based) = trimmed.parse::<usize>()
                && one_based >= 1
            {
                let dest = Destination {
                    page: one_based - 1,
                    view: DestinationView::Fit,
                };
                return to_json_jstring(env, &LinkTargetDto::from_destination(dest));
            }
            Ok(JString::default())
        })
        .resolve::<ThrowRuPdfException>()
}

/// Returns whether the document is an unencrypted or unlocked PDF.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_docIsPdf<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    handle: jlong,
) -> jboolean {
    unowned_env
        .with_env(|_env| -> BindingResult<jboolean> {
            let doc = global_handles().document(handle)?;
            let guard = doc.lock().expect("document session lock poisoned");
            Ok(guard.document.format() == rupdf_core::DocumentFormat::Pdf)
        })
        .resolve::<ThrowRuPdfException>()
}

/// Checks a permission bit (`p`=print, `m`=modify, `c`=copy, `a`=annotate, `f`=fill forms, `x`=accessibility, `s`=assemble, `h`=high-quality print).
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_docHasPermission<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    handle: jlong,
    permission: jint,
) -> jboolean {
    unowned_env
        .with_env(|_env| -> BindingResult<jboolean> {
            let doc = global_handles().document(handle)?;
            let guard = doc.lock().expect("document session lock poisoned");
            let perms = guard.document.permissions();
            let target = match u8::try_from(permission).unwrap_or(0) as char {
                'p' => Permissions::PRINT,
                'm' => Permissions::MODIFY,
                'c' => Permissions::COPY,
                'a' => Permissions::ANNOTATE,
                'f' => Permissions::FILL_FORMS,
                'x' => Permissions::ACCESSIBILITY,
                's' => Permissions::ASSEMBLE,
                'h' => Permissions::PRINT_HIGH_QUALITY,
                _ => return Ok(false),
            };
            Ok(perms.allows(target))
        })
        .resolve::<ThrowRuPdfException>()
}

/// Returns the document outline as a JSON array of [`OutlineDto`] trees.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_docLoadOutlineJson<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    handle: jlong,
) -> JString<'local> {
    unowned_env
        .with_env(|env| -> BindingResult<JString<'local>> {
            let doc = global_handles().document(handle)?;
            let snapshot = doc
                .lock()
                .expect("document session lock poisoned")
                .document
                .clone();
            let items: Vec<OutlineDto> = snapshot
                .outline()
                .iter()
                .map(OutlineDto::from_item)
                .collect();
            to_json_jstring(env, &items)
        })
        .resolve::<ThrowRuPdfException>()
}

/// Returns the display label of 0-based `page_index`, or null if none is set.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_docPageLabel<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    handle: jlong,
    page_index: jint,
) -> JString<'local> {
    unowned_env
        .with_env(|env| -> BindingResult<JString<'local>> {
            let index = index_from_jint(page_index, "pageIndex")?;
            let doc = global_handles().document(handle)?;
            let guard = doc.lock().expect("document session lock poisoned");
            match guard.document.page_label(index) {
                Some(label) => new_jstring(env, &label),
                None => Ok(JString::default()),
            }
        })
        .resolve::<ThrowRuPdfException>()
}

/// Searches all pages of the document in parallel and returns hits as JSON.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_docSearchAllJson<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    handle: jlong,
    needle: JString<'local>,
    ignore_case: jboolean,
    whole_words: jboolean,
    cookie_handle: jlong,
) -> JString<'local> {
    #[derive(Serialize)]
    struct HitDto {
        page: usize,
        quads: Vec<[f32; 8]>,
    }

    unowned_env
        .with_env(|env| -> BindingResult<JString<'local>> {
            let query = read_string(env, &needle, "needle")?;
            let cancel = global_handles().cancel_token_or_default(cookie_handle)?;
            let doc = global_handles().document(handle)?;
            let snapshot = doc
                .lock()
                .expect("document session lock poisoned")
                .document
                .clone();
            let mut opts = SearchOptions::default();
            opts.ignore_case = ignore_case;
            opts.whole_words = whole_words;
            let hits = snapshot.search_all_with(
                [query.as_str()],
                &opts,
                &rupdf::TextOptions::default(),
                &cancel,
            )?;
            let dtos: Vec<HitDto> = hits
                .into_iter()
                .map(|hit| HitDto {
                    page: hit.page,
                    quads: hit.quads.into_iter().map(quad_to_array).collect(),
                })
                .collect();
            to_json_jstring(env, &dtos)
        })
        .resolve::<ThrowRuPdfException>()
}

/// Drains and returns collected non-fatal document warnings as a JSON string array.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_docTakeWarningsJson<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    handle: jlong,
) -> JString<'local> {
    unowned_env
        .with_env(|env| -> BindingResult<JString<'local>> {
            let doc = global_handles().document(handle)?;
            let guard = doc.lock().expect("document session lock poisoned");
            let warnings = guard.document.take_warnings();
            to_json_jstring(env, &warnings)
        })
        .resolve::<ThrowRuPdfException>()
}

/// Compares two documents by text and rendered appearance and returns a JSON report.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_docCompareJson<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    left_handle: jlong,
    right_handle: jlong,
    dpi: jfloat,
) -> JString<'local> {
    #[derive(Serialize)]
    struct CompareReportDto {
        equal: bool,
        page_count_a: usize,
        page_count_b: usize,
        differing_pages: Vec<usize>,
    }

    unowned_env
        .with_env(|env| -> BindingResult<JString<'local>> {
            let left = global_handles()
                .document(left_handle)?
                .lock()
                .expect("left document lock poisoned")
                .document
                .clone();
            let right = global_handles()
                .document(right_handle)?
                .lock()
                .expect("right document lock poisoned")
                .document
                .clone();
            let mut opts = CompareOptions::default();
            if dpi.is_finite() && dpi > 0.0 {
                opts.dpi = dpi;
            }
            let report = compare_documents(&left, &right, &opts)?;
            let dto = CompareReportDto {
                equal: report.is_equal(),
                page_count_a: report.page_count_a,
                page_count_b: report.page_count_b,
                differing_pages: report.differing_pages(),
            };
            to_json_jstring(env, &dto)
        })
        .resolve::<ThrowRuPdfException>()
}

// ---------------------------------------------------------------------------
// OutlineIterator
// ---------------------------------------------------------------------------

/// Creates a mutable [`OutlineCursor`] for a document's table of contents.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_docOutlineIterator<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    doc_handle: jlong,
) -> jlong {
    unowned_env
        .with_env(|_env| -> BindingResult<jlong> {
            let doc = global_handles().document(doc_handle)?;
            let snapshot = doc
                .lock()
                .expect("document session lock poisoned")
                .document
                .clone();
            let cursor = OutlineCursor::new(snapshot.outline(), Some(doc_handle));
            Ok(global_handles().insert(HandleEntry::OutlineIterator(Arc::new(Mutex::new(cursor)))))
        })
        .resolve::<ThrowRuPdfException>()
}

/// Returns the current outline item at cursor as JSON, or null if empty.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_outlineIterItemJson<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    handle: jlong,
) -> JString<'local> {
    unowned_env
        .with_env(|env| -> BindingResult<JString<'local>> {
            let cursor = global_handles().outline_cursor(handle)?;
            let guard = cursor.lock().expect("outline cursor lock poisoned");
            match guard.current() {
                Some(item) => to_json_jstring(env, &OutlineDto::from_item(item)),
                None => Ok(JString::default()),
            }
        })
        .resolve::<ThrowRuPdfException>()
}

/// Moves the outline cursor (`0`=next, `1`=prev, `2`=up, `3`=down). Returns `-1` if out of bounds, `0` if valid.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_outlineIterMove<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    handle: jlong,
    direction: jint,
) -> jint {
    unowned_env
        .with_env(|_env| -> BindingResult<jint> {
            let cursor = global_handles().outline_cursor(handle)?;
            let mut guard = cursor.lock().expect("outline cursor lock poisoned");
            let moved = match direction {
                0 => {
                    let count = guard
                        .current_siblings_mut()
                        .map_or(0, |(siblings, _)| siblings.len());
                    if let Some(last) = guard.path.last_mut()
                        && *last + 1 < count
                    {
                        *last += 1;
                        true
                    } else {
                        false
                    }
                }
                1 => {
                    if let Some(last) = guard.path.last_mut()
                        && *last > 0
                    {
                        *last -= 1;
                        true
                    } else {
                        false
                    }
                }
                2 => {
                    if guard.path.len() > 1 {
                        guard.path.pop();
                        true
                    } else {
                        false
                    }
                }
                3 => {
                    let has_children = guard
                        .current()
                        .is_some_and(|item| !item.children.is_empty());
                    if has_children {
                        guard.path.push(0);
                        true
                    } else {
                        false
                    }
                }
                _ => false,
            };
            Ok(if moved { 0 } else { -1 })
        })
        .resolve::<ThrowRuPdfException>()
}

/// Inserts a new outline item at the cursor position and persists it if attached to a PDF document.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_outlineIterInsert<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    handle: jlong,
    title: JString<'local>,
    uri: JString<'local>,
    page: jint,
    is_open: jboolean,
) {
    unowned_env
        .with_env(|env| -> BindingResult<()> {
            let title_str = read_string(env, &title, "title")?;
            let uri_opt = read_opt_string(env, &uri)?;
            let target = if let Some(u) = uri_opt {
                if u.is_empty() {
                    None
                } else {
                    Some(LinkTarget::Uri(u))
                }
            } else if page >= 0 {
                Some(LinkTarget::Internal(Destination {
                    page: page as usize,
                    view: DestinationView::Fit,
                }))
            } else {
                None
            };
            let new_item = OutlineItem {
                title: title_str,
                target,
                open: is_open,
                bold: false,
                italic: false,
                color: None,
                children: Vec::new(),
            };
            let cursor = global_handles().outline_cursor(handle)?;
            let mut guard = cursor.lock().expect("outline cursor lock poisoned");
            if let Some((siblings, idx)) = guard.current_siblings_mut() {
                siblings.insert(idx, new_item);
            } else {
                guard.roots.push(new_item);
                guard.path = vec![0];
            }
            let doc_handle = guard.document_handle;
            let roots_copy = guard.roots.clone();
            drop(guard);
            if let Some(dh) = doc_handle {
                persist_outline(dh, &roots_copy)?;
            }
            Ok(())
        })
        .resolve::<ThrowRuPdfException>();
}

/// Deletes the outline item at the cursor position and persists changes to an attached PDF.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_outlineIterDelete<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    handle: jlong,
) {
    unowned_env
        .with_env(|_env| -> BindingResult<()> {
            let cursor = global_handles().outline_cursor(handle)?;
            let mut guard = cursor.lock().expect("outline cursor lock poisoned");
            let remaining = if let Some((siblings, idx)) = guard.current_siblings_mut()
                && idx < siblings.len()
            {
                siblings.remove(idx);
                Some((siblings.len(), idx))
            } else {
                None
            };
            if let Some((len, idx)) = remaining {
                if len == 0 {
                    guard.path.pop();
                } else if idx >= len
                    && let Some(last) = guard.path.last_mut()
                {
                    *last = len - 1;
                }
            }
            let doc_handle = guard.document_handle;
            let roots_copy = guard.roots.clone();
            drop(guard);
            if let Some(dh) = doc_handle {
                persist_outline(dh, &roots_copy)?;
            }
            Ok(())
        })
        .resolve::<ThrowRuPdfException>();
}

fn persist_outline(doc_handle: i64, items: &[OutlineItem]) -> BindingResult<()> {
    let doc = global_handles().document(doc_handle)?;
    let mut guard = doc.lock().expect("document session lock poisoned");
    if let Some(file) = guard.document.pdf_file().cloned() {
        let updated = set_outline(&file, items)?;
        guard.push_pdf_file(updated, "update outline")?;
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Page
// ---------------------------------------------------------------------------

/// Returns `[x0, y0, x1, y1]` bounds of a page in points.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_pageGetBounds<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    handle: jlong,
) -> JFloatArray<'local> {
    unowned_env
        .with_env(|env| -> BindingResult<JFloatArray<'local>> {
            let (page, _) = global_handles().page(handle)?;
            new_float_array(env, &rect_to_array(page.bounds()))
        })
        .resolve::<ThrowRuPdfException>()
}

/// Returns the 0-based index of a page.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_pageGetIndex<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    handle: jlong,
) -> jint {
    unowned_env
        .with_env(|_env| -> BindingResult<jint> {
            let (page, _) = global_handles().page(handle)?;
            Ok(usize_to_jint(page.index()))
        })
        .resolve::<ThrowRuPdfException>()
}

/// Renders a page with an affine transform, color space handle, and alpha flag, returning a `Pixmap` handle.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_pageToPixmap<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    page_handle: jlong,
    a: jfloat,
    b: jfloat,
    c: jfloat,
    d: jfloat,
    e: jfloat,
    f: jfloat,
    cs_handle: jlong,
    alpha: jboolean,
    annots: jboolean,
    cookie_handle: jlong,
) -> jlong {
    unowned_env
        .with_env(|_env| -> BindingResult<jlong> {
            let (page, _) = global_handles().page(page_handle)?;
            let space = if cs_handle > 0 {
                (*global_handles().color_space(cs_handle)?).clone()
            } else {
                rupdf_color::ColorSpace::device_rgb()
            };
            let cancel = global_handles().cancel_token_or_default(cookie_handle)?;
            let mut config = RenderConfig::new()
                .with_transform(matrix_from_coords(a, b, c, d, e, f))
                .with_color_space(space)
                .with_alpha(if alpha {
                    AlphaChannel::Premultiplied
                } else {
                    AlphaChannel::None
                })
                .with_background(if alpha {
                    Background::Transparent
                } else {
                    Background::Paper
                })
                .with_depth(Depth::Eight)
                .with_parts(if annots {
                    rupdf::PageParts::All
                } else {
                    rupdf::PageParts::Contents
                })
                .with_cancel(cancel);
            config.limits = Some(Limits::default());
            let pixmap = page.render(&config)?;
            Ok(global_handles().insert(HandleEntry::Pixmap(Arc::new(Mutex::new(pixmap)))))
        })
        .resolve::<ThrowRuPdfException>()
}

/// Records a page's drawing events into a shareable `DisplayList` and returns its handle.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_pageToDisplayList<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    page_handle: jlong,
    annots: jboolean,
    cookie_handle: jlong,
) -> jlong {
    unowned_env
        .with_env(|_env| -> BindingResult<jlong> {
            let (page, _) = global_handles().page(page_handle)?;
            let cancel = global_handles().cancel_token_or_default(cookie_handle)?;
            let mut opts = DisplayOptions::default();
            opts.parts = if annots {
                rupdf::PageParts::All
            } else {
                rupdf::PageParts::Contents
            };
            opts.cancel = cancel;
            let list = page.display_list_with(&opts)?;
            Ok(global_handles().insert(HandleEntry::DisplayList(list)))
        })
        .resolve::<ThrowRuPdfException>()
}

/// Runs a page's contents into a native `Device` with an affine matrix and optional `Cookie`.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_pageRun<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    page_handle: jlong,
    device_handle: jlong,
    a: jfloat,
    b: jfloat,
    c: jfloat,
    d: jfloat,
    e: jfloat,
    f: jfloat,
    annots: jboolean,
    cookie_handle: jlong,
) {
    unowned_env
        .with_env(|_env| -> BindingResult<()> {
            let (page, _) = global_handles().page(page_handle)?;
            let cancel = global_handles().cancel_token_or_default(cookie_handle)?;
            let mut opts = DisplayOptions::default();
            opts.parts = if annots {
                rupdf::PageParts::All
            } else {
                rupdf::PageParts::Contents
            };
            opts.cancel = cancel.clone();
            let list = page.display_list_with(&opts)?;
            replay_list_to_device(
                &list,
                device_handle,
                matrix_from_coords(a, b, c, d, e, f),
                cancel,
            )
        })
        .resolve::<ThrowRuPdfException>();
}

/// Returns all interactive links on a page as a JSON array of [`LinkDto`].
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_pageGetLinksJson<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    page_handle: jlong,
) -> JString<'local> {
    unowned_env
        .with_env(|env| -> BindingResult<JString<'local>> {
            let (page, _) = global_handles().page(page_handle)?;
            let links: Vec<LinkDto> = page.links()?.iter().map(LinkDto::from_link).collect();
            to_json_jstring(env, &links)
        })
        .resolve::<ThrowRuPdfException>()
}

/// Searches a single page for `needle` and returns hits as JSON (`[[ul_x, ..., lr_y], ...]`).
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_pageSearchJson<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    page_handle: jlong,
    needle: JString<'local>,
) -> JString<'local> {
    unowned_env
        .with_env(|env| -> BindingResult<JString<'local>> {
            let query = read_string(env, &needle, "needle")?;
            let (page, _) = global_handles().page(page_handle)?;
            let hits = page.search([query.as_str()], &SearchOptions::default())?;
            let quads: Vec<Vec<[f32; 8]>> = hits
                .into_iter()
                .map(|h| h.quads.into_iter().map(quad_to_array).collect())
                .collect();
            to_json_jstring(env, &quads)
        })
        .resolve::<ThrowRuPdfException>()
}

// ---------------------------------------------------------------------------
// DisplayList
// ---------------------------------------------------------------------------

/// Creates an empty [`DisplayList`] with bounding box `[x0, y0, x1, y1]`.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_displayListNew<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    x0: jfloat,
    y0: jfloat,
    x1: jfloat,
    y1: jfloat,
) -> jlong {
    unowned_env
        .with_env(|_env| -> BindingResult<jlong> {
            let list =
                rupdf_display::DisplayList::builder(rect_from_coords(x0, y0, x1, y1)).finish();
            Ok(global_handles().insert(HandleEntry::DisplayList(Arc::new(list))))
        })
        .resolve::<ThrowRuPdfException>()
}

/// Returns `[x0, y0, x1, y1]` bounds of a `DisplayList`.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_displayListBounds<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    handle: jlong,
) -> JFloatArray<'local> {
    unowned_env
        .with_env(|env| -> BindingResult<JFloatArray<'local>> {
            let list = global_handles().display_list(handle)?;
            new_float_array(env, &rect_to_array(list.bounds()))
        })
        .resolve::<ThrowRuPdfException>()
}

/// Returns the number of recorded drawing events in a `DisplayList`.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_displayListEventCount<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    handle: jlong,
) -> jint {
    unowned_env
        .with_env(|_env| -> BindingResult<jint> {
            let list = global_handles().display_list(handle)?;
            Ok(usize_to_jint(list.len()))
        })
        .resolve::<ThrowRuPdfException>()
}

/// Searches a `DisplayList` for `needle` and returns JSON quad groups.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_displayListSearchJson<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    handle: jlong,
    needle: JString<'local>,
) -> JString<'local> {
    unowned_env
        .with_env(|env| -> BindingResult<JString<'local>> {
            let query = read_string(env, &needle, "needle")?;
            let list = global_handles().display_list(handle)?;
            let text_page = rupdf_stext::TextPage::from_display_list(
                &list,
                &rupdf_stext::StextOptions::default(),
                &CancelToken::new(),
            )?;
            let searcher = rupdf_stext::Searcher::new([query.as_str()], &SearchOptions::default())?;
            let hits = searcher.search_page(&text_page, 0);
            let quads: Vec<Vec<[f32; 8]>> = hits
                .into_iter()
                .map(|h| h.quads.into_iter().map(quad_to_array).collect())
                .collect();
            to_json_jstring(env, &quads)
        })
        .resolve::<ThrowRuPdfException>()
}

/// Replays a `DisplayList` into a native `Device` with an affine matrix and optional `Cookie`.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_displayListRun<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    list_handle: jlong,
    device_handle: jlong,
    a: jfloat,
    b: jfloat,
    c: jfloat,
    d: jfloat,
    e: jfloat,
    f: jfloat,
    cookie_handle: jlong,
) {
    unowned_env
        .with_env(|_env| -> BindingResult<()> {
            let list = global_handles().display_list(list_handle)?;
            let cancel = global_handles().cancel_token_or_default(cookie_handle)?;
            replay_list_to_device(
                &list,
                device_handle,
                matrix_from_coords(a, b, c, d, e, f),
                cancel,
            )
        })
        .resolve::<ThrowRuPdfException>();
}

/// Renders a `DisplayList` directly into a new `Pixmap`.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_displayListToPixmap<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    list_handle: jlong,
    a: jfloat,
    b: jfloat,
    c: jfloat,
    d: jfloat,
    e: jfloat,
    f: jfloat,
    cs_handle: jlong,
    alpha: jboolean,
    cookie_handle: jlong,
) -> jlong {
    unowned_env
        .with_env(|_env| -> BindingResult<jlong> {
            let list = global_handles().display_list(list_handle)?;
            let space = if cs_handle > 0 {
                (*global_handles().color_space(cs_handle)?).clone()
            } else {
                rupdf_color::ColorSpace::device_rgb()
            };
            let cancel = global_handles().cancel_token_or_default(cookie_handle)?;
            let mut opts = rupdf::RenderOptions::default();
            opts.transform = matrix_from_coords(a, b, c, d, e, f);
            opts.space = space;
            opts.alpha = if alpha {
                AlphaChannel::Premultiplied
            } else {
                AlphaChannel::None
            };
            opts.background = if alpha {
                Background::Transparent
            } else {
                Background::Paper
            };
            opts.cancel = cancel;
            let pixmap = rupdf::Renderer::new(opts).render(&list)?;
            Ok(global_handles().insert(HandleEntry::Pixmap(Arc::new(Mutex::new(pixmap)))))
        })
        .resolve::<ThrowRuPdfException>()
}

/// Shared replay helper for `Page.run` and `DisplayList.run`.
pub fn replay_list_to_device(
    list: &rupdf_display::DisplayList,
    device_handle: i64,
    transform: Matrix,
    cancel: CancelToken,
) -> BindingResult<()> {
    let dev_arc = global_handles().device(device_handle)?;
    let mut guard = dev_arc.lock().expect("device lock poisoned");
    let replay_opts = ReplayOptions {
        transform,
        area: None,
        cancel,
    };
    match &mut *guard {
        NativeDeviceKind::Draw { device, .. } => {
            let raster = device.as_mut().ok_or_else(|| {
                JniBindingError::InvalidArgument("DrawDevice already closed".into())
            })?;
            list.replay(raster, &replay_opts)?;
            Ok(())
        }
        NativeDeviceKind::DisplayList { builder, .. }
        | NativeDeviceKind::WriterPage { builder, .. } => {
            let b = builder.as_mut().ok_or_else(|| {
                JniBindingError::InvalidArgument("recording device already closed".into())
            })?;
            let mut recorder = DisplayListRecorder(b);
            list.replay(&mut recorder, &replay_opts)?;
            Ok(())
        }
        NativeDeviceKind::Bounds(bounds) => {
            list.replay(bounds, &replay_opts)?;
            Ok(())
        }
    }
}

struct DisplayListRecorder<'a>(&'a mut rupdf_display::DisplayListBuilder);

impl rupdf_display::Device for DisplayListRecorder<'_> {
    fn event(&mut self, event: &rupdf_display::Event) -> Result<(), rupdf_display::DeviceError> {
        self.0.push(event.clone());
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Buffer
// ---------------------------------------------------------------------------

/// Allocates a new native byte [`Buffer`](HandleEntry::Buffer).
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_bufferNew<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    capacity: jint,
) -> jlong {
    unowned_env
        .with_env(|_env| -> BindingResult<jlong> {
            let cap = usize::try_from(capacity.max(0)).unwrap_or(0);
            Ok(
                global_handles().insert(HandleEntry::Buffer(Arc::new(Mutex::new(
                    Vec::with_capacity(cap),
                )))),
            )
        })
        .resolve::<ThrowRuPdfException>()
}

/// Appends bytes to a native `Buffer`.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_bufferAppend<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    handle: jlong,
    data: JByteArray<'local>,
) {
    unowned_env
        .with_env(|env| -> BindingResult<()> {
            let bytes = read_bytes(env, &data, "data")?;
            let buf = global_handles().buffer(handle)?;
            buf.lock()
                .expect("buffer lock poisoned")
                .extend_from_slice(&bytes);
            Ok(())
        })
        .resolve::<ThrowRuPdfException>();
}

/// Returns the byte length of a native `Buffer`.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_bufferLength<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    handle: jlong,
) -> jint {
    unowned_env
        .with_env(|_env| -> BindingResult<jint> {
            let buf = global_handles().buffer(handle)?;
            let len = buf.lock().expect("buffer lock poisoned").len();
            Ok(usize_to_jint(len))
        })
        .resolve::<ThrowRuPdfException>()
}

/// Copies the contents of a native `Buffer` into a Java `byte[]`.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_bufferGetBytes<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    handle: jlong,
) -> JByteArray<'local> {
    unowned_env
        .with_env(|env| -> BindingResult<JByteArray<'local>> {
            let buf = global_handles().buffer(handle)?;
            let data = buf.lock().expect("buffer lock poisoned").clone();
            new_byte_array(env, &data)
        })
        .resolve::<ThrowRuPdfException>()
}

/// Saves a native `Buffer` to a filesystem path.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_bufferSave<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    handle: jlong,
    path: JString<'local>,
) {
    unowned_env
        .with_env(|env| -> BindingResult<()> {
            let path_str = read_string(env, &path, "path")?;
            let buf = global_handles().buffer(handle)?;
            let data = buf.lock().expect("buffer lock poisoned").clone();
            fs::write(path_str, data)?;
            Ok(())
        })
        .resolve::<ThrowRuPdfException>();
}

/// Reads a single unsigned byte (`0..255`) at `offset` in a `Buffer`, or `-1` if out of range.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_bufferReadByte<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    handle: jlong,
    offset: jint,
) -> jint {
    unowned_env
        .with_env(|_env| -> BindingResult<jint> {
            if offset < 0 {
                return Ok(-1);
            }
            let buf = global_handles().buffer(handle)?;
            let guard = buf.lock().expect("buffer lock poisoned");
            Ok(guard.get(offset as usize).map_or(-1, |&b| i32::from(b)))
        })
        .resolve::<ThrowRuPdfException>()
}

/// Reads up to `length` bytes starting at `offset` from a `Buffer` into a new `byte[]`.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_bufferReadSlice<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    handle: jlong,
    offset: jint,
    length: jint,
) -> JByteArray<'local> {
    unowned_env
        .with_env(|env| -> BindingResult<JByteArray<'local>> {
            if offset < 0 || length <= 0 {
                return new_byte_array(env, &[]);
            }
            let buf = global_handles().buffer(handle)?;
            let guard = buf.lock().expect("buffer lock poisoned");
            let start = (offset as usize).min(guard.len());
            let end = start.saturating_add(length as usize).min(guard.len());
            new_byte_array(env, &guard[start..end])
        })
        .resolve::<ThrowRuPdfException>()
}

/// Truncates a `Buffer` to `new_length` bytes (`0` clears the buffer).
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_bufferTruncate<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    handle: jlong,
    new_length: jint,
) {
    unowned_env
        .with_env(|_env| -> BindingResult<()> {
            let len = usize::try_from(new_length.max(0)).unwrap_or(0);
            let buf = global_handles().buffer(handle)?;
            buf.lock().expect("buffer lock poisoned").truncate(len);
            Ok(())
        })
        .resolve::<ThrowRuPdfException>();
}

// ---------------------------------------------------------------------------
// Archive & TreeArchive
// ---------------------------------------------------------------------------

/// Opens a ZIP/TAR/CFB/RAR archive or directory from a filesystem path.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_archiveOpenPath<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    path: JString<'local>,
) -> jlong {
    unowned_env
        .with_env(|env| -> BindingResult<jlong> {
            let path_str = read_string(env, &path, "path")?;
            let p = std::path::Path::new(&path_str);
            let archive: Arc<dyn rupdf_core::archive::Archive> = if p.is_dir() {
                Arc::new(FolderArchive::open(p)?)
            } else {
                let bytes: Arc<[u8]> = fs::read(p)?.into();
                Arc::from(open_archive(bytes)?)
            };
            Ok(global_handles().insert(HandleEntry::Archive(archive)))
        })
        .resolve::<ThrowRuPdfException>()
}

/// Opens a ZIP/TAR/CFB/RAR archive from in-memory bytes.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_archiveOpenBytes<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    bytes: JByteArray<'local>,
) -> jlong {
    unowned_env
        .with_env(|env| -> BindingResult<jlong> {
            let data = read_bytes(env, &bytes, "bytes")?;
            let archive: Arc<dyn rupdf_core::archive::Archive> =
                Arc::from(open_archive(Arc::from(data))?);
            Ok(global_handles().insert(HandleEntry::Archive(archive)))
        })
        .resolve::<ThrowRuPdfException>()
}

/// Creates a new mutable in-memory [`TreeArchive`](MemoryArchive).
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_treeArchiveNew<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
) -> jlong {
    unowned_env
        .with_env(|_env| -> BindingResult<jlong> {
            Ok(
                global_handles().insert(HandleEntry::TreeArchive(Arc::new(Mutex::new(
                    MemoryArchive::new(),
                )))),
            )
        })
        .resolve::<ThrowRuPdfException>()
}

/// Adds or replaces a named entry inside a `TreeArchive`.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_treeArchiveAdd<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    handle: jlong,
    name: JString<'local>,
    data: JByteArray<'local>,
) {
    unowned_env
        .with_env(|env| -> BindingResult<()> {
            let entry_name = read_string(env, &name, "name")?;
            let bytes = read_bytes(env, &data, "data")?;
            let tree = global_handles().tree_archive(handle)?;
            tree.lock()
                .expect("tree archive lock poisoned")
                .insert(&entry_name, bytes);
            Ok(())
        })
        .resolve::<ThrowRuPdfException>();
}

/// Checks whether an `Archive` or `TreeArchive` contains `name`.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_archiveHasEntry<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    handle: jlong,
    name: JString<'local>,
) -> jboolean {
    unowned_env
        .with_env(|env| -> BindingResult<jboolean> {
            let entry_name = read_string(env, &name, "name")?;
            let arch = global_handles().archive(handle)?;
            Ok(arch.contains(&entry_name))
        })
        .resolve::<ThrowRuPdfException>()
}

/// Reads an entry from an `Archive` or `TreeArchive`.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_archiveReadEntry<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    handle: jlong,
    name: JString<'local>,
) -> JByteArray<'local> {
    unowned_env
        .with_env(|env| -> BindingResult<JByteArray<'local>> {
            let entry_name = read_string(env, &name, "name")?;
            let arch = global_handles().archive(handle)?;
            let data = arch.read(&entry_name, Limits::default().max_decoded_stream)?;
            new_byte_array(env, &data)
        })
        .resolve::<ThrowRuPdfException>()
}

/// Lists entry names in an `Archive` or `TreeArchive` as a Java `String[]`.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_archiveListEntries<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    handle: jlong,
) -> JObjectArray<'local, JString<'local>> {
    unowned_env
        .with_env(
            |env| -> BindingResult<JObjectArray<'local, JString<'local>>> {
                let arch = global_handles().archive(handle)?;
                let names = arch.names();
                let empty = JString::from_str(env, "")?;
                let arr = JObjectArray::<JString>::new(env, names.len(), &empty)?;
                for (idx, name) in names.iter().enumerate() {
                    let s = JString::from_str(env, name)?;
                    arr.set_element(env, idx, &s)?;
                }
                Ok(arr)
            },
        )
        .resolve::<ThrowRuPdfException>()
}

/// Returns the number of entries in an `Archive`, `TreeArchive`, or `MultiArchive`.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_archiveCountEntries<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    handle: jlong,
) -> jint {
    unowned_env
        .with_env(|_env| -> BindingResult<jint> {
            let arch = global_handles().archive(handle)?;
            Ok(usize_to_jint(arch.names().len()))
        })
        .resolve::<ThrowRuPdfException>()
}

/// Creates an empty [`MultiArchive`] handle.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_multiArchiveNew<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
) -> jlong {
    unowned_env
        .with_env(|_env| -> BindingResult<jlong> {
            Ok(
                global_handles().insert(HandleEntry::MultiArchive(Arc::new(Mutex::new(
                    MultiArchive::new(),
                )))),
            )
        })
        .resolve::<ThrowRuPdfException>()
}

/// Mounts `sub_archive_handle` under folder `prefix` (empty or null mounts at root) in a `MultiArchive`.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_multiArchiveMount<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    multi_handle: jlong,
    sub_archive_handle: jlong,
    prefix: JString<'local>,
) {
    unowned_env
        .with_env(|env| -> BindingResult<()> {
            if multi_handle == sub_archive_handle {
                return Err(JniBindingError::InvalidArgument(
                    "cannot mount a MultiArchive onto itself".into(),
                ));
            }
            let prefix_str = read_opt_string(env, &prefix)?.unwrap_or_default();
            let sub = global_handles().archive(sub_archive_handle)?;
            let multi = global_handles().multi_archive(multi_handle)?;
            multi
                .lock()
                .expect("multi archive lock poisoned")
                .mount(&prefix_str, Box::new(ArcArchiveAdapter(sub)));
            Ok(())
        })
        .resolve::<ThrowRuPdfException>();
}

// ---------------------------------------------------------------------------
// DocumentWriter
// ---------------------------------------------------------------------------

/// Creates a `DocumentWriter` targeting a filesystem path or in-memory buffer (`path == null`).
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_writerNew<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    path: JString<'local>,
    format: JString<'local>,
    options: JString<'local>,
) -> jlong {
    unowned_env
        .with_env(|env| -> BindingResult<jlong> {
            let path_opt = read_opt_string(env, &path)?;
            let fmt_str = read_string(env, &format, "format")?;
            let opts_str = read_opt_string(env, &options)?;
            let output_format = OutputFormat::from_name(&fmt_str)?;
            let writer_opts = match opts_str {
                Some(ref s) if !s.trim().is_empty() => WriterOptions::parse(s)?,
                _ => WriterOptions::default(),
            };
            let (sink, memory) = match path_opt {
                Some(p) if !p.is_empty() => (Sink::path(p), None),
                _ => {
                    let (s, buf) = Sink::memory();
                    (s, Some(buf))
                }
            };
            let writer = create_writer(output_format, writer_opts, sink)?;
            let session = WriterSession {
                writer: Some(writer),
                memory,
                open_page_device: None,
            };
            Ok(global_handles().insert(HandleEntry::DocumentWriter(Arc::new(Mutex::new(session)))))
        })
        .resolve::<ThrowRuPdfException>()
}

/// Begins a new page on a `DocumentWriter` and returns a `Device` handle for drawing to it.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_writerBeginPage<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    writer_handle: jlong,
    x0: jfloat,
    y0: jfloat,
    x1: jfloat,
    y1: jfloat,
) -> jlong {
    unowned_env
        .with_env(|_env| -> BindingResult<jlong> {
            flush_open_writer_page(writer_handle)?;
            let writer_arc = global_handles().writer(writer_handle)?;
            {
                let guard = writer_arc.lock().expect("writer session lock poisoned");
                if guard.writer.is_none() {
                    return Err(JniBindingError::InvalidArgument(
                        "DocumentWriter already closed".into(),
                    ));
                }
            }
            let dev = NativeDeviceKind::WriterPage {
                writer_handle,
                builder: Some(rupdf_display::DisplayList::builder(rect_from_coords(
                    x0, y0, x1, y1,
                ))),
            };
            let dev_handle =
                global_handles().insert(HandleEntry::Device(Arc::new(Mutex::new(dev))));
            writer_arc
                .lock()
                .expect("writer session lock poisoned")
                .open_page_device = Some(dev_handle);
            Ok(dev_handle)
        })
        .resolve::<ThrowRuPdfException>()
}

/// Ends the currently open page on a `DocumentWriter`.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_writerEndPage<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    writer_handle: jlong,
) {
    unowned_env
        .with_env(|_env| -> BindingResult<()> { flush_open_writer_page(writer_handle) })
        .resolve::<ThrowRuPdfException>();
}

/// Adds an entire `DisplayList` as one page to a `DocumentWriter`.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_writerAddPage<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    writer_handle: jlong,
    list_handle: jlong,
) {
    unowned_env
        .with_env(|_env| -> BindingResult<()> {
            flush_open_writer_page(writer_handle)?;
            let list = global_handles().display_list(list_handle)?;
            let writer_arc = global_handles().writer(writer_handle)?;
            let mut guard = writer_arc.lock().expect("writer session lock poisoned");
            let writer = guard.writer.as_mut().ok_or_else(|| {
                JniBindingError::InvalidArgument("DocumentWriter already closed".into())
            })?;
            writer.add_page_with(&list, &PageExtras::default())?;
            Ok(())
        })
        .resolve::<ThrowRuPdfException>();
}

/// Finishes writing a `DocumentWriter` and returns the in-memory bytes (or empty array for file sinks).
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_writerClose<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    writer_handle: jlong,
) -> JByteArray<'local> {
    unowned_env
        .with_env(|env| -> BindingResult<JByteArray<'local>> {
            flush_open_writer_page(writer_handle)?;
            let writer_arc = global_handles().writer(writer_handle)?;
            let mut guard = writer_arc.lock().expect("writer session lock poisoned");
            if let Some(writer) = guard.writer.take() {
                writer.finish()?;
            }
            let bytes = guard
                .memory
                .as_ref()
                .map(rupdf::SharedBuffer::take)
                .unwrap_or_default();
            new_byte_array(env, &bytes)
        })
        .resolve::<ThrowRuPdfException>()
}

/// Flushes any open `beginPage` recording device on `writer_handle` into `DocumentWriter::add_page`.
pub fn flush_open_writer_page(writer_handle: i64) -> BindingResult<()> {
    let writer_arc = global_handles().writer(writer_handle)?;
    let dev_handle = writer_arc
        .lock()
        .expect("writer session lock poisoned")
        .open_page_device
        .take();
    let Some(dev_h) = dev_handle else {
        return Ok(());
    };
    let list_opt = if let Ok(dev_arc) = global_handles().device(dev_h) {
        let mut dev_guard = dev_arc.lock().expect("device lock poisoned");
        match &mut *dev_guard {
            NativeDeviceKind::WriterPage { builder, .. } => builder.take().map(|b| b.finish()),
            _ => None,
        }
    } else {
        None
    };
    if let Some(list) = list_opt {
        let mut guard = writer_arc.lock().expect("writer session lock poisoned");
        if let Some(writer) = guard.writer.as_mut() {
            writer.add_page_with(&list, &PageExtras::default())?;
        }
    }
    Ok(())
}

/// Parses MuPDF/RuPDF metadata key strings into [`MetadataKey`].
#[must_use]
pub fn parse_metadata_key(key: &str) -> Option<MetadataKey> {
    match key.trim().to_ascii_lowercase().as_str() {
        "format" => Some(MetadataKey::Format),
        "encryption" => Some(MetadataKey::Encryption),
        "title" | "info:title" => Some(MetadataKey::Title),
        "author" | "info:author" => Some(MetadataKey::Author),
        "subject" | "info:subject" => Some(MetadataKey::Subject),
        "keywords" | "info:keywords" => Some(MetadataKey::Keywords),
        "creator" | "info:creator" => Some(MetadataKey::Creator),
        "producer" | "info:producer" => Some(MetadataKey::Producer),
        "creationdate" | "info:creationdate" => Some(MetadataKey::CreationDate),
        "moddate" | "modificationdate" | "info:moddate" => Some(MetadataKey::ModificationDate),
        "language" | "lang" => Some(MetadataKey::Language),
        _ => None,
    }
}

/// Helper to build an [`IntRect`] from four JNI coordinates.
#[must_use]
pub fn int_rect_from_jints(x0: jint, y0: jint, x1: jint, y1: jint) -> IntRect {
    IntRect::new(x0, y0, x1, y1)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn metadata_keys_parse_mupdf_and_plain_names() {
        assert_eq!(parse_metadata_key("info:Title"), Some(MetadataKey::Title));
        assert_eq!(parse_metadata_key("format"), Some(MetadataKey::Format));
        assert_eq!(
            parse_metadata_key("info:ModDate"),
            Some(MetadataKey::ModificationDate)
        );
        assert_eq!(parse_metadata_key("unknown:key"), None);
    }
}

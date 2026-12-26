//! JNI entry points for `StructuredText`, `StructuredTextWalker`, selection, search, tables, and
//! multi-format text export (plain text, flat text, HTML, XHTML, XML, JSON, Markdown, CSV).

use std::sync::Arc;

use jni::EnvUnowned;
use jni::objects::{JClass, JFloatArray, JIntArray, JString};
use jni::sys::{jfloat, jint, jlong};
use rupdf_core::{CancelToken, Point};
use rupdf_stext::{
    Block, BlockContent, OutputFormat as StextOutputFormat, OutputOptions, SearchOptions, Searcher,
    SelectionMode, StextOptions, TextPage,
};
use serde::Serialize;

use crate::convert::{
    new_float_array, new_int_array, new_jstring, quad_to_array, read_opt_string, read_string,
    rect_from_coords, rect_to_array, to_json_jstring, usize_to_jint,
};
use crate::error::{BindingResult, ThrowRuPdfException};
use crate::handles::{HandleEntry, global_handles};

/// Extracts a `StructuredText` (`TextPage`) handle from a `Page`.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_pageToStructuredText<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    page_handle: jlong,
    options: JString<'local>,
    cookie_handle: jlong,
) -> jlong {
    unowned_env
        .with_env(|env| -> BindingResult<jlong> {
            let (page, _) = global_handles().page(page_handle)?;
            let cancel = global_handles().cancel_token_or_default(cookie_handle)?;
            let opts = parse_stext_options(read_opt_string(env, &options)?.as_deref())?;
            let text_page = page.text_with(&opts, &cancel)?;
            Ok(global_handles().insert(HandleEntry::StructuredText(Arc::new(text_page))))
        })
        .resolve::<ThrowRuPdfException>()
}

/// Extracts a `StructuredText` (`TextPage`) handle from a `DisplayList`.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_displayListToStructuredText<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    list_handle: jlong,
    options: JString<'local>,
    cookie_handle: jlong,
) -> jlong {
    unowned_env
        .with_env(|env| -> BindingResult<jlong> {
            let list = global_handles().display_list(list_handle)?;
            let cancel = global_handles().cancel_token_or_default(cookie_handle)?;
            let opts = parse_stext_options(read_opt_string(env, &options)?.as_deref())?;
            let text_page = TextPage::from_display_list(&list, &opts, &cancel)?;
            Ok(global_handles().insert(HandleEntry::StructuredText(Arc::new(text_page))))
        })
        .resolve::<ThrowRuPdfException>()
}

/// Searches a `StructuredText` page for `needle` and returns JSON quad groups `Quad[][]`.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_stextSearchJson<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    handle: jlong,
    needle: JString<'local>,
) -> JString<'local> {
    unowned_env
        .with_env(|env| -> BindingResult<JString<'local>> {
            let query = read_string(env, &needle, "needle")?;
            let text_page = global_handles().stext(handle)?;
            let searcher = Searcher::new([query.as_str()], &SearchOptions::default())?;
            let hits = searcher.search_page(&text_page, 0);
            let quads: Vec<Vec<[f32; 8]>> = hits
                .into_iter()
                .map(|h| h.quads.into_iter().map(quad_to_array).collect())
                .collect();
            to_json_jstring(env, &quads)
        })
        .resolve::<ThrowRuPdfException>()
}

/// Computes highlight quads between `(ax, ay)` and `(bx, by)` as JSON `[[ul_x..lr_y], ...]`.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_stextHighlightJson<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    handle: jlong,
    ax: jfloat,
    ay: jfloat,
    bx: jfloat,
    by: jfloat,
) -> JString<'local> {
    unowned_env
        .with_env(|env| -> BindingResult<JString<'local>> {
            let text_page = global_handles().stext(handle)?;
            let quads: Vec<[f32; 8]> = text_page
                .highlight(Point::new(ax, ay), Point::new(bx, by))
                .into_iter()
                .map(quad_to_array)
                .collect();
            to_json_jstring(env, &quads)
        })
        .resolve::<ThrowRuPdfException>()
}

/// Copies selected text between `(ax, ay)` and `(bx, by)` (`mode`: `0`=char, `1`=word, `2`=line, `3`=block).
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_stextCopy<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    handle: jlong,
    ax: jfloat,
    ay: jfloat,
    bx: jfloat,
    by: jfloat,
    mode: jint,
) -> JString<'local> {
    unowned_env
        .with_env(|env| -> BindingResult<JString<'local>> {
            let text_page = global_handles().stext(handle)?;
            let sel_mode = match mode {
                1 => SelectionMode::Word,
                2 => SelectionMode::Line,
                3 => SelectionMode::Block,
                _ => SelectionMode::Character,
            };
            let sel = text_page.select(Point::new(ax, ay), Point::new(bx, by), sel_mode);
            let copied = text_page.copy(sel.chars);
            new_jstring(env, &copied)
        })
        .resolve::<ThrowRuPdfException>()
}

/// Copies all text whose character centers fall inside `[x0, y0, x1, y1]`.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_stextCopyArea<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    handle: jlong,
    x0: jfloat,
    y0: jfloat,
    x1: jfloat,
    y1: jfloat,
) -> JString<'local> {
    unowned_env
        .with_env(|env| -> BindingResult<JString<'local>> {
            let text_page = global_handles().stext(handle)?;
            let copied = text_page.copy_area(rect_from_coords(x0, y0, x1, y1));
            new_jstring(env, &copied)
        })
        .resolve::<ThrowRuPdfException>()
}

/// Exports `StructuredText` in format code (`0`=Text, `1`=FlatText, `2`=Html, `3`=Xhtml, `4`=Xml, `5`=Json, `6`=Markdown, `7`=Csv).
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_stextFormat<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    handle: jlong,
    format_code: jint,
    page_number: jint,
) -> JString<'local> {
    unowned_env
        .with_env(|env| -> BindingResult<JString<'local>> {
            let text_page = global_handles().stext(handle)?;
            let fmt = match format_code {
                1 => StextOutputFormat::FlatText,
                2 => StextOutputFormat::Html,
                3 => StextOutputFormat::Xhtml,
                4 => StextOutputFormat::Xml,
                5 => StextOutputFormat::Json,
                6 => StextOutputFormat::Markdown,
                7 => StextOutputFormat::Csv,
                _ => StextOutputFormat::Text,
            };
            let mut out = Vec::new();
            text_page.write_to(
                &mut out,
                fmt,
                usize::try_from(page_number.max(0)).unwrap_or(0),
                &OutputOptions::default(),
            )?;
            let text = String::from_utf8_lossy(&out);
            new_jstring(env, &text)
        })
        .resolve::<ThrowRuPdfException>()
}

/// Serializes full block/line/char hierarchy as JSON for `StructuredText.walk(StructuredTextWalker)`
/// and `StructuredText.getBlocks()`.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_stextWalkJson<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    handle: jlong,
) -> JString<'local> {
    unowned_env
        .with_env(|env| -> BindingResult<JString<'local>> {
            let text_page = global_handles().stext(handle)?;
            let blocks = serialize_blocks(&text_page, text_page.blocks());
            to_json_jstring(env, &blocks)
        })
        .resolve::<ThrowRuPdfException>()
}

/// Returns `[x0, y0, x1, y1]` bounds of a `StructuredText` page.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_stextBounds<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    handle: jlong,
) -> JFloatArray<'local> {
    unowned_env
        .with_env(|env| -> BindingResult<JFloatArray<'local>> {
            let text_page = global_handles().stext(handle)?;
            new_float_array(env, &rect_to_array(text_page.bounds()))
        })
        .resolve::<ThrowRuPdfException>()
}

/// Returns `[charCount, wordCount, lineCount, blockCount]` of a `StructuredText` page.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_stextStats<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    handle: jlong,
) -> JIntArray<'local> {
    unowned_env
        .with_env(|env| -> BindingResult<JIntArray<'local>> {
            let text_page = global_handles().stext(handle)?;
            let word_count: usize = text_page
                .lines()
                .iter()
                .map(|l| text_page.words(l).count())
                .sum();
            let stats = [
                usize_to_jint(text_page.chars().len()),
                usize_to_jint(word_count),
                usize_to_jint(text_page.lines().len()),
                usize_to_jint(text_page.blocks().len()),
            ];
            new_int_array(env, &stats)
        })
        .resolve::<ThrowRuPdfException>()
}

#[derive(Serialize)]
struct WalkCharDto {
    c: u32,
    origin: [f32; 2],
    quad: [f32; 8],
    size: f32,
    argb: u32,
    font_name: String,
    bidi: u8,
}

#[derive(Serialize)]
struct WalkLineDto {
    bbox: [f32; 4],
    wmode: i32,
    dir: [f32; 2],
    chars: Vec<WalkCharDto>,
}

#[derive(Serialize)]
struct WalkBlockDto {
    kind: &'static str,
    bbox: [f32; 4],
    lines: Vec<WalkLineDto>,
    structure_name: Option<String>,
    children: Vec<Self>,
}

fn serialize_blocks(page: &TextPage, blocks: &[Block]) -> Vec<WalkBlockDto> {
    blocks
        .iter()
        .map(|block| match &block.content {
            BlockContent::Text(tb) => {
                let lines = page
                    .block_lines(tb)
                    .iter()
                    .map(|line| {
                        let chars = page
                            .line_chars(line)
                            .iter()
                            .map(|ch| {
                                let font_name = page
                                    .font(ch.font)
                                    .map(|f| f.name.clone())
                                    .unwrap_or_default();
                                let argb = ((u32::from(ch.color.a)) << 24)
                                    | ((u32::from(ch.color.r)) << 16)
                                    | ((u32::from(ch.color.g)) << 8)
                                    | u32::from(ch.color.b);
                                WalkCharDto {
                                    c: u32::from(ch.c),
                                    origin: [ch.origin.x, ch.origin.y],
                                    quad: quad_to_array(ch.quad),
                                    size: ch.size,
                                    argb,
                                    font_name,
                                    bidi: ch.bidi_level,
                                }
                            })
                            .collect();
                        WalkLineDto {
                            bbox: rect_to_array(line.bbox),
                            wmode: i32::from(
                                line.writing_mode == rupdf_font::WritingMode::Vertical,
                            ),
                            dir: [line.direction.x, line.direction.y],
                            chars,
                        }
                    })
                    .collect();
                WalkBlockDto {
                    kind: "text",
                    bbox: rect_to_array(block.bbox),
                    lines,
                    structure_name: None,
                    children: Vec::new(),
                }
            }
            BlockContent::Image(_) => WalkBlockDto {
                kind: "image",
                bbox: rect_to_array(block.bbox),
                lines: Vec::new(),
                structure_name: None,
                children: Vec::new(),
            },
            BlockContent::Structure(sb) => WalkBlockDto {
                kind: "structure",
                bbox: rect_to_array(block.bbox),
                lines: Vec::new(),
                structure_name: Some(sb.name.to_string()),
                children: serialize_blocks(page, &sb.children),
            },
            BlockContent::Grid(table) => {
                let children = table
                    .cells
                    .iter()
                    .flat_map(|cell| serialize_blocks(page, &cell.blocks))
                    .collect();
                WalkBlockDto {
                    kind: "table",
                    bbox: rect_to_array(block.bbox),
                    lines: Vec::new(),
                    structure_name: None,
                    children,
                }
            }
            _ => WalkBlockDto {
                kind: "vector",
                bbox: rect_to_array(block.bbox),
                lines: Vec::new(),
                structure_name: None,
                children: Vec::new(),
            },
        })
        .collect()
}

fn parse_stext_options(raw: Option<&str>) -> BindingResult<StextOptions> {
    match raw {
        Some(text) if !text.trim().is_empty() => {
            let (opts, _warnings) = StextOptions::parse(text)?;
            Ok(opts)
        }
        _ => Ok(StextOptions::default()),
    }
}

/// Ensures cancellation works consistently in structured-text helpers.
#[allow(dead_code)]
fn _default_cancel() -> CancelToken {
    CancelToken::new()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stext_options_parse_defaults_and_flags() {
        let def = parse_stext_options(None).expect("default");
        assert!(!def.preserve_images);
        let parsed = parse_stext_options(Some("preserve-images,dehyphenate")).expect("parsed");
        assert!(parsed.preserve_images);
        assert!(parsed.dehyphenate);
    }
}

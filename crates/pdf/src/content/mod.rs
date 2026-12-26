//! Page content (ISO 32000-2, clauses 7.8, 8, 9, 11, 12, and 14.6 to 14.8): what operators mean,
//! what pages look like, and how to change their content.
//!
//! - [`OperationParser`] and [`write_operations`] turn content streams into [`Operation`]s and
//!   back.
//! - [`PdfDocument`](crate::PdfDocument) draws pages with an interpreter for these operations,
//!   and finds links, [`Action`]s, and the outline.
//! - [`LayerState`] says which layers are on.
//! - [`rewrite_pages`] passes the content of pages through a [`ContentFilter`]. Ready-made
//!   filters clean pages ([`Sanitizer`]), turn text into shapes ([`TextOutliner`]), and convert
//!   colors ([`Recolorer`]). [`page_usage`] lists the fonts, images, and inks of a page.
//! - [`PageChange`] tells what to draw again after an edit.

mod action;
mod annotation;
mod diff;
pub(crate) mod document;
mod edit;
mod error;
mod info;
mod interpret;
mod layers;
mod marked;
mod operation;
mod outline_text;
mod paint;
mod read;
mod recolor;
mod rewrite;
mod sanitize;
mod state;
mod text;
mod type3;
mod usage;

pub use action::Action;
pub use annotation::{AppearanceBuilder, AppearanceRequest};
pub use diff::PageChange;
pub use edit::{
    CaseSensitivity, InsertPathSpec, InsertTextSpec, PageEditor, PageObject, PageObjectColor,
    PageObjectId, PageObjectKind, PathPaintMode, TextReflowMode, TextReplaceOptions,
    TextReplaceReport,
};
pub use error::ContentError;
pub use info::{Presentation, Transition, TransitionAxis, TransitionMotion, TransitionStyle};
pub use layers::{
    Layer, LayerAudience, LayerConfiguration, LayerNode, LayerState, LayerSwitch, LayerVisibility,
    Layers, RadioGroups,
};
pub use operation::{
    GlyphPainting, Operation, OperationParser, PaintTarget, PathPainting, Properties, TextItem,
    TextMode, write_operations,
};
pub use outline_text::TextOutliner;
pub use recolor::{Recolorer, TargetColors};
pub(crate) use rewrite::inspect_page;
pub use rewrite::{ContentFilter, FilterContext, ResourceKind, Step, StreamKind, rewrite_pages};
pub use sanitize::Sanitizer;
pub use state::{
    CurrentColor, DeviceSettings, GraphicsState, PatternSource, SoftMask, SoftMaskKind, TextState,
};
pub use usage::{FontUsage, ImageUsage, PageUsage, page_usage};

const _: () = {
    const fn assert_shared<T: Send + Sync + 'static>() {}
    assert_shared::<Action>();
    assert_shared::<ContentError>();
    assert_shared::<CurrentColor>();
    assert_shared::<DeviceSettings>();
    assert_shared::<FontUsage>();
    assert_shared::<GlyphPainting>();
    assert_shared::<GraphicsState>();
    assert_shared::<ImageUsage>();
    assert_shared::<Layer>();
    assert_shared::<LayerAudience>();
    assert_shared::<LayerConfiguration>();
    assert_shared::<LayerNode>();
    assert_shared::<LayerState>();
    assert_shared::<LayerSwitch>();
    assert_shared::<LayerVisibility>();
    assert_shared::<Layers>();
    assert_shared::<Operation>();
    assert_shared::<PageChange>();
    assert_shared::<PageUsage>();
    assert_shared::<PaintTarget>();
    assert_shared::<PathPainting>();
    assert_shared::<PatternSource>();
    assert_shared::<Presentation>();
    assert_shared::<Properties>();
    assert_shared::<RadioGroups>();
    assert_shared::<Recolorer>();
    assert_shared::<ResourceKind>();
    assert_shared::<Sanitizer>();
    assert_shared::<SoftMask>();
    assert_shared::<SoftMaskKind>();
    assert_shared::<Step>();
    assert_shared::<StreamKind>();
    assert_shared::<TargetColors>();
    assert_shared::<TextItem>();
    assert_shared::<TextMode>();
    assert_shared::<TextOutliner>();
    assert_shared::<TextState>();
    assert_shared::<Transition>();
    assert_shared::<TransitionAxis>();
    assert_shared::<TransitionMotion>();
    assert_shared::<TransitionStyle>();
};

/// Small files for tests.
#[cfg(test)]
mod testing {
    use std::fmt::Write as _;
    use std::sync::Arc;

    use rupdf_display::{Device, Event, PageOptions, PagedDocument, ReplayOptions, TraceDevice};
    use rupdf_font::FontLibrary;
    use rupdf_font::cmap::NoCMaps;

    use crate::PdfDocument;
    use crate::resource::LoaderOptions;
    use crate::syntax::{File, ObjRef, OpenOptions};

    /// Builds a file with two pages of 100 by 200 points, objects 3 and 4. The second is turned
    /// by 90 degrees. Object 5 is the content of the first page.
    pub(super) fn build(catalog: &str, page: &str, content: &str, objects: &[(u32, &str)]) -> File {
        let mut text = format!(
            "%PDF-1.7\n1 0 obj << /Type /Catalog /Pages 2 0 R {catalog} >> endobj\n\
             2 0 obj << /Type /Pages /Kids [3 0 R 4 0 R] /Count 2 /MediaBox [0 0 100 200] >> endobj\n\
             3 0 obj << /Type /Page /Parent 2 0 R /Contents 5 0 R {page} >> endobj\n\
             4 0 obj << /Type /Page /Parent 2 0 R /Rotate 90 >> endobj\n\
             5 0 obj {} endobj\n",
            stream_object("", content)
        );
        for (number, object) in objects {
            writeln!(text, "{number} 0 obj {object} endobj").expect("writing to a string");
        }
        text.push_str("trailer << /Root 1 0 R /Size 100 >>\nstartxref\n0\n%%EOF\n");
        File::open(Arc::from(text.into_bytes()), &OpenOptions::default()).expect("a sound file")
    }

    pub(super) fn file_with(catalog: &str, objects: &[(u32, &str)]) -> File {
        build(catalog, "", "", objects)
    }

    pub(super) fn page_file(content: &str, page: &str, objects: &[(u32, &str)]) -> File {
        build("", page, content, objects)
    }

    pub(super) fn stream_object(entries: &str, data: &str) -> String {
        format!(
            "<< {entries} /Length {} >>\nstream\n{data}\nendstream",
            data.len()
        )
    }

    pub(super) const fn id(number: u32) -> ObjRef {
        ObjRef::new(number, 0)
    }

    /// Opens a file without looking for fonts on this computer.
    pub(super) fn document(file: File) -> PdfDocument {
        let options = LoaderOptions {
            fonts: Arc::new(FontLibrary::new()),
            cmaps: Arc::new(NoCMaps),
        };
        PdfDocument::new(file, options)
    }

    /// Returns the events of the first page.
    pub(super) fn events(file: &File) -> Vec<Event> {
        let list = document(file.clone())
            .display_list(0, &PageOptions::default())
            .expect("a display list");
        list.events().cloned().collect()
    }

    /// Returns the variant names of the events of the first page.
    pub(super) fn event_names(file: &File) -> Vec<String> {
        events(file).iter().map(name_of).collect()
    }

    pub(super) fn name_of(event: &Event) -> String {
        let text = format!("{event:?}");
        let end = text
            .find(|c: char| !c.is_ascii_alphanumeric())
            .unwrap_or(text.len());
        text[..end].to_owned()
    }

    /// Returns the first page as an XML trace.
    pub(super) fn trace(file: &File) -> String {
        let list = document(file.clone())
            .display_list(0, &PageOptions::default())
            .expect("a display list");
        let mut device = TraceDevice::new(Vec::new());
        list.replay(&mut device, &ReplayOptions::default())
            .expect("no device errors");
        device.finish().expect("no device errors");
        String::from_utf8(device.into_inner()).expect("UTF-8")
    }
}

#[cfg(test)]
mod tests;

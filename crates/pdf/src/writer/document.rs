//! Streaming [`PdfWriter`] and [`convert_document`] for turning any [`PagedDocument`] into a PDF.

use std::collections::{BTreeMap, HashMap};
use std::io::Write;

use rupdf_color::IccSpace;
use rupdf_core::{Matrix, Rect};
use rupdf_display::{
    Destination, Device, DisplayList, DisplayListBuilder, Link, LinkTarget, MetadataKey,
    OutlineItem, PageOptions, PagedDocument,
};

use super::conformance::ConformanceContext;
use super::error::WritePdfError;
use super::fonts::FontStore;
use super::navigation::{
    PageLocator, info_dict, viewer_preferences_dict, write_attachments, write_link_annotation,
    write_named_destinations, write_outlines, write_page_labels,
};
use super::objects::{FileTarget, Target, pack, rect_array};
use super::ocr::{OcrLayerOptions, OcrPage, build_ocr_content_stream};
use super::options::{
    ConformanceMode, DocumentMetadata, OutputIntentSpec, PdfWriteOptions, ViewerPreferences,
};
use super::page_device::PageDevice;
use super::resources::ResourceStore;
use super::structure::StructureBuilder;
use super::xmp::{XmpPacket, parse_xmp_date};
use crate::syntax::object::int;
use crate::syntax::{
    Dict, FileSpec, LabelRange, LabelStyle, ObjRef, Object, PdfDate, PdfString, PdfVersion,
};

/// Pages grouped under one intermediate `/Pages` branch node after the first 64 pages.
const BRANCH_FANOUT: usize = 64;

/// A link annotation whose target page has not been written yet (so its exact height is pending).
struct DeferredLink {
    annot_ref: ObjRef,
    link: Link,
    page_ref: ObjRef,
    to_pdf: Matrix,
    struct_parent: Option<i64>,
}

/// Streams a PDF document page by page to any [`Write`] sink without holding every page in memory.
///
/// Shares the same call shape as `rupdf_output::DocumentWriter` (`begin_page`, `end_page`,
/// `add_page`, `finish`) so the `rupdf` facade can wrap it directly.
pub struct PdfWriter<W: Write> {
    target: FileTarget<W>,
    version: PdfVersion,
    options: PdfWriteOptions,
    resources: ResourceStore,
    fonts: FontStore,
    structure: StructureBuilder,
    pages_root_ref: ObjRef,
    /// Immediate kids of `/Pages` root (direct pages 0..64, then branch `/Pages` nodes).
    root_kids: Vec<ObjRef>,
    /// Current open branch node (used once `page_count` >= 64).
    current_branch: Option<(ObjRef, Vec<ObjRef>)>,
    /// Pre-allocated or written page `ObjRef`s indexed by 0-based page number.
    page_refs: Vec<ObjRef>,
    /// Known height in points for each written page.
    page_heights: Vec<f32>,
    /// Number of pages written so far.
    written_pages: usize,
    /// Page currently open through [`Self::begin_page`].
    open: Option<DisplayListBuilder>,
    /// Links pointing to pages not yet written when their source page streamed out.
    deferred_links: Vec<DeferredLink>,
    outline: Vec<OutlineItem>,
    page_labels: Vec<LabelRange>,
    named_destinations: BTreeMap<String, Destination>,
    attachments: Vec<(FileSpec, Vec<u8>)>,
}

impl PdfWriter<Vec<u8>> {
    /// Creates a writer that writes into an in-memory `Vec<u8>`.
    ///
    /// # Errors
    ///
    /// Returns [`WritePdfError::InvalidOption`] if `options.conformance` combines incompatible
    /// standards.
    pub fn to_vec(options: PdfWriteOptions) -> Result<Self, WritePdfError> {
        Self::new(Vec::new(), options)
    }
}

impl<W: Write> PdfWriter<W> {
    /// Creates a streaming PDF writer writing into `sink`.
    ///
    /// # Errors
    ///
    /// Returns [`WritePdfError::InvalidOption`] if `options.conformance` combines incompatible
    /// standards, or [`WritePdfError::Io`] if writing the PDF header fails.
    pub fn new(sink: W, mut options: PdfWriteOptions) -> Result<Self, WritePdfError> {
        let version = options
            .effective_version()
            .ok_or(WritePdfError::InvalidOption(
                "conformance combines incompatible PDF versions",
            ))?;
        let use_obj_streams = options.effective_object_streams();
        if options.conformance.is_some_and(|c| c.pdf_ua.is_some()) {
            options.viewer_preferences.display_doc_title = true;
        }
        let mut target = FileTarget::new_with_object_streams(sink, version, use_obj_streams)?;
        let pages_root_ref = target.allocate()?;
        let resources = ResourceStore::new(&options, version);
        let fonts = FontStore::new(options.subset_fonts);
        Ok(Self {
            target,
            version,
            options,
            resources,
            fonts,
            structure: StructureBuilder::new(),
            pages_root_ref,
            root_kids: Vec::new(),
            current_branch: None,
            page_refs: Vec::new(),
            page_heights: Vec::new(),
            written_pages: 0,
            open: None,
            deferred_links: Vec::new(),
            outline: Vec::new(),
            page_labels: Vec::new(),
            named_destinations: BTreeMap::new(),
            attachments: Vec::new(),
        })
    }

    /// Starts a new page with `bounds` and returns a [`Device`] receiving its drawing events.
    ///
    /// If a previous page started with `begin_page` is still open, it is ended and flushed first.
    ///
    /// # Errors
    ///
    /// Returns [`WritePdfError`] if flushing the previous page fails.
    pub fn begin_page(&mut self, bounds: Rect) -> Result<&mut dyn Device, WritePdfError> {
        self.end_page()?;
        Ok(self.open.insert(DisplayList::builder(bounds)))
    }

    /// Finishes the page currently open from [`Self::begin_page`] and streams it to the output.
    ///
    /// # Errors
    ///
    /// Returns [`WritePdfError`] if writing the page fails.
    pub fn end_page(&mut self) -> Result<(), WritePdfError> {
        if let Some(builder) = self.open.take() {
            let list = builder.finish();
            self.write_page_inner(&list, &[], None)?;
        }
        Ok(())
    }

    /// Writes a completed [`DisplayList`] as the next page and immediately streams it out.
    ///
    /// # Errors
    ///
    /// Returns [`WritePdfError`] if writing the page fails.
    pub fn add_page(&mut self, page: &DisplayList) -> Result<(), WritePdfError> {
        self.add_page_with(page, &[])
    }

    /// Writes a completed [`DisplayList`] together with its page-space [`Link`] annotations.
    ///
    /// # Errors
    ///
    /// Returns [`WritePdfError`] if writing the page fails.
    pub fn add_page_with(
        &mut self,
        page: &DisplayList,
        links: &[Link],
    ) -> Result<(), WritePdfError> {
        self.end_page()?;
        self.write_page_inner(page, links, None)
    }

    /// Writes a page with an invisible OCR text layer (`3 Tr`) overlaid on top of its visual
    /// display list (for scanned PDFs).
    ///
    /// # Errors
    ///
    /// Returns [`WritePdfError`] if writing the page fails.
    pub fn add_ocr_page(
        &mut self,
        page: &DisplayList,
        ocr: &OcrPage,
        ocr_options: &OcrLayerOptions,
    ) -> Result<(), WritePdfError> {
        self.end_page()?;
        self.write_page_inner(page, &[], Some((ocr, ocr_options)))
    }

    /// Replaces the document metadata.
    pub fn set_metadata(&mut self, metadata: DocumentMetadata) {
        self.options.metadata = metadata;
    }

    /// Sets the document outline (table of contents / bookmarks).
    pub fn set_outline(&mut self, items: Vec<OutlineItem>) {
        self.outline = items;
    }

    /// Sets the page label ranges (`/PageLabels`).
    pub fn set_page_labels(&mut self, ranges: Vec<LabelRange>) {
        self.page_labels = ranges;
    }

    /// Adds a named destination stored in the catalog `/Names /Dests` tree.
    pub fn add_named_destination(&mut self, name: impl Into<String>, destination: Destination) {
        self.named_destinations.insert(name.into(), destination);
    }

    /// Attaches an embedded file to the document (`/Names /EmbeddedFiles` and `/AF`).
    pub fn add_attachment(&mut self, spec: FileSpec, data: Vec<u8>) {
        self.attachments.push((spec, data));
    }

    /// Sets the document viewer preferences (`/ViewerPreferences`, `/PageLayout`, `/PageMode`).
    pub fn set_viewer_preferences(&mut self, prefs: ViewerPreferences) {
        self.options.viewer_preferences = prefs;
    }

    /// Returns a mutable reference to the document structure builder for explicit tagged PDF
    /// elements (such as tables with `TH`/`Scope`, headings, and figures with `/Alt`).
    pub fn structure_mut(&mut self) -> &mut StructureBuilder {
        &mut self.structure
    }

    /// Returns the number of pages flushed so far (excluding an unclosed `begin_page`).
    #[must_use]
    pub const fn page_count(&self) -> usize {
        self.written_pages
    }

    fn alloc_page_ref(&mut self, page_index: usize) -> Result<ObjRef, WritePdfError> {
        while self.page_refs.len() <= page_index {
            self.page_refs.push(self.target.allocate()?);
        }
        Ok(self.page_refs[page_index])
    }

    fn write_page_inner(
        &mut self,
        list: &DisplayList,
        links: &[Link],
        ocr: Option<(&OcrPage, &OcrLayerOptions)>,
    ) -> Result<(), WritePdfError> {
        self.options.cancel.check()?;
        let page_index = self.written_pages;
        let page_ref = self.alloc_page_ref(page_index)?;
        let raw_bounds = list.bounds();
        let bounds = if raw_bounds.is_valid() && !raw_bounds.is_empty() && !raw_bounds.is_infinite()
        {
            raw_bounds
        } else {
            Rect::new(0.0, 0.0, 612.0, 792.0)
        };
        let media = Rect::new(0.0, 0.0, bounds.width(), bounds.height());
        let to_pdf = Matrix::new(1.0, 0.0, 0.0, -1.0, -bounds.x0, bounds.y1);

        let device = PageDevice::new(
            &mut self.target,
            &mut self.resources,
            &mut self.fonts,
            &mut self.structure,
            page_ref,
            bounds,
        );
        let mut finished = device.render_list(list)?;

        // Append optional invisible OCR text layer right into the same page content & resources.
        if let Some((ocr_page, ocr_opts)) = ocr {
            let (ocr_bytes, ocr_fonts) = build_ocr_content_stream(
                &mut self.target,
                &mut self.fonts,
                ocr_page,
                to_pdf,
                ocr_opts,
            )?;
            if !ocr_bytes.is_empty() {
                if !finished.content.is_empty() {
                    let mut wrapped =
                        Vec::with_capacity(finished.content.len() + ocr_bytes.len() + 8);
                    wrapped.extend_from_slice(b"q\n");
                    wrapped.extend_from_slice(&finished.content);
                    wrapped.extend_from_slice(b"\nQ\n");
                    wrapped.extend_from_slice(&ocr_bytes);
                    finished.content = wrapped;
                } else {
                    finished.content.extend_from_slice(&ocr_bytes);
                }
                let mut font_dict = finished
                    .resources
                    .get("Font")
                    .and_then(Object::as_dict)
                    .cloned()
                    .unwrap_or_default();
                for (name, fref) in ocr_fonts {
                    font_dict.set(&name, fref);
                }
                finished.resources.set("Font", font_dict);
                self.resources.conformance.has_text = true;
            }
        }

        self.page_heights.push(media.height());
        self.written_pages += 1;

        // Write page content stream immediately.
        let content_ref = self.target.add(pack(Dict::new(), finished.content))?;

        // Emit link annotations; defer any forward internal links until all page heights are known.
        let mut annot_refs: Vec<Object> = Vec::new();
        for link in links {
            let is_forward = matches!(
                &link.target,
                LinkTarget::Internal(dest) if dest.page >= self.written_pages
            );
            let is_tagged = !self.structure.is_empty();
            if is_forward {
                let annot_ref = self.target.allocate()?;
                let sp = is_tagged.then(|| {
                    self.structure.add_link_annotation(
                        page_ref,
                        annot_ref,
                        link.description.as_deref(),
                    )
                });
                self.deferred_links.push(DeferredLink {
                    annot_ref,
                    link: link.clone(),
                    page_ref,
                    to_pdf,
                    struct_parent: sp,
                });
                annot_refs.push(annot_ref.into());
            } else {
                let (preallocated, sp) = if is_tagged {
                    let aref = self.target.allocate()?;
                    let sp = self.structure.add_link_annotation(
                        page_ref,
                        aref,
                        link.description.as_deref(),
                    );
                    (Some(aref), Some(sp))
                } else {
                    (None, None)
                };
                let mut locator = WriterLocator {
                    target: &mut self.target,
                    page_refs: &mut self.page_refs,
                    page_heights: &self.page_heights,
                };
                if let Some(aref) = write_link_annotation(
                    &mut locator,
                    preallocated,
                    link,
                    page_ref,
                    to_pdf,
                    sp,
                    &mut self.resources.conformance,
                )? {
                    annot_refs.push(aref.into());
                }
            }
        }

        // Determine the page's /Parent node (direct root for first 64 pages, streaming branches
        // of 64 pages thereafter).
        let parent_ref = if page_index < BRANCH_FANOUT {
            self.root_kids.push(page_ref);
            self.pages_root_ref
        } else {
            let need_new = self
                .current_branch
                .as_ref()
                .is_none_or(|(_, kids)| kids.len() >= BRANCH_FANOUT);
            if need_new {
                self.flush_current_branch()?;
                let branch_ref = self.target.allocate()?;
                self.current_branch = Some((branch_ref, Vec::with_capacity(BRANCH_FANOUT)));
            }
            let (branch_ref, kids) = self
                .current_branch
                .as_mut()
                .expect("branch allocated above");
            kids.push(page_ref);
            *branch_ref
        };

        // Write the Page dictionary immediately to stream it out.
        let mut page_dict = Dict::new();
        page_dict.set("Type", Object::name("Page"));
        page_dict.set("Parent", parent_ref);
        page_dict.set("MediaBox", rect_array(media));
        page_dict.set("Resources", finished.resources);
        page_dict.set("Contents", content_ref);
        if !annot_refs.is_empty() {
            page_dict.set("Annots", annot_refs);
            if !self.structure.is_empty()
                || self
                    .options
                    .conformance
                    .is_some_and(|c| c.requires_structure())
            {
                page_dict.set("Tabs", Object::name("S"));
            }
        }
        if let Some(sp) = finished.struct_parents {
            page_dict.set("StructParents", sp);
        }
        if finished.used_transparency
            && self
                .options
                .conformance
                .is_none_or(|c| c.allows_transparency())
        {
            let mut grp = Dict::new();
            grp.set("Type", Object::name("Group"));
            grp.set("S", Object::name("Transparency"));
            grp.set("CS", Object::name("DeviceRGB"));
            self.resources.conformance.uses_device_rgb = true;
            page_dict.set("Group", grp);
        }
        self.target.put(page_ref, page_dict.into())
    }

    fn flush_current_branch(&mut self) -> Result<(), WritePdfError> {
        let Some((branch_ref, kids)) = self.current_branch.take() else {
            return Ok(());
        };
        if kids.is_empty() {
            return Ok(());
        }
        let mut dict = Dict::new();
        dict.set("Type", Object::name("Pages"));
        dict.set("Parent", self.pages_root_ref);
        dict.set("Count", int(kids.len()));
        dict.set(
            "Kids",
            kids.into_iter().map(Object::Reference).collect::<Vec<_>>(),
        );
        self.target.put(branch_ref, dict.into())?;
        self.root_kids.push(branch_ref);
        Ok(())
    }

    /// Finishes the last page, writes fonts, navigation, structure, XMP, and cross-reference
    /// data, validates conformance if requested, and returns the underlying sink.
    ///
    /// # Errors
    ///
    /// Returns [`WritePdfError::Conformance`] when [`ConformanceMode::Strict`] is set and any
    /// rule of the requested PDF/A or PDF/UA profile is broken, or [`WritePdfError::Io`] on I/O
    /// failure.
    pub fn finish(mut self) -> Result<W, WritePdfError> {
        self.end_page()?;
        self.flush_current_branch()?;

        // Flush deferred forward link annotations now that all page heights are known.
        let deferred = std::mem::take(&mut self.deferred_links);
        for item in deferred {
            let mut locator = WriterLocator {
                target: &mut self.target,
                page_refs: &mut self.page_refs,
                page_heights: &self.page_heights,
            };
            let _ = write_link_annotation(
                &mut locator,
                Some(item.annot_ref),
                &item.link,
                item.page_ref,
                item.to_pdf,
                item.struct_parent,
                &mut self.resources.conformance,
            )?;
        }

        // Write root /Pages dictionary.
        let mut pages_root = Dict::new();
        pages_root.set("Type", Object::name("Pages"));
        pages_root.set(
            "Kids",
            self.root_kids
                .iter()
                .copied()
                .map(Object::Reference)
                .collect::<Vec<_>>(),
        );
        pages_root.set("Count", int(self.written_pages));
        self.target.put(self.pages_root_ref, pages_root.into())?;

        // Subset and write all fonts.
        let pdf_a = self.options.conformance.and_then(|c| c.pdf_a);
        self.fonts
            .finish(&mut self.target, pdf_a, &mut self.resources.conformance)?;

        // Write outlines, page labels, named destinations, and attachments.
        let outlines_ref = {
            let mut locator = WriterLocator {
                target: &mut self.target,
                page_refs: &mut self.page_refs,
                page_heights: &self.page_heights,
            };
            write_outlines(&mut locator, &self.outline, &mut self.resources.conformance)?
        };
        let page_labels_obj = write_page_labels(&mut self.target, &self.page_labels)?;
        let dests_tree = {
            let mut locator = WriterLocator {
                target: &mut self.target,
                page_refs: &mut self.page_refs,
                page_heights: &self.page_heights,
            };
            write_named_destinations(&mut locator, &self.named_destinations)?
        };
        let (ef_tree, af_refs) = write_attachments(
            &mut self.target,
            &self.attachments,
            &mut self.resources.conformance,
        )?;

        // Write structure tree if any tags were emitted.
        self.structure.audit(&mut self.resources.conformance);
        let struct_root_ref = self.structure.write(&mut self.target)?;

        // Prepare OutputIntent: use caller's or synthesize sRGB automatically for PDF/A when
        // device RGB or device gray is used (never synthesize for CMYK unless caller supplies one).
        let effective_oi = self.options.output_intent.clone().or_else(|| {
            let needs_oi = pdf_a.is_some()
                && (self.resources.conformance.uses_device_rgb
                    || self.resources.conformance.uses_device_gray)
                && !self.resources.conformance.uses_device_cmyk;
            needs_oi.then(|| OutputIntentSpec::srgb(self.options.effective_icc_version()))
        });
        let (output_intent_ref, oi_space, oi_v4): (Option<ObjRef>, Option<IccSpace>, bool) =
            match &effective_oi {
                Some(spec) => {
                    let (id, space, v4) =
                        self.resources.write_output_intent(&mut self.target, spec)?;
                    (Some(id), Some(space), v4)
                }
                None => (None, None, false),
            };

        // Validate conformance BEFORE writing the XMP claim: refuse to claim what we cannot meet.
        let claimed_conformance = if let Some(target_conf) = self.options.conformance
            && !target_conf.is_none()
        {
            let report = self.resources.conformance.validate(ConformanceContext {
                target: target_conf,
                version: self.version,
                output_intent_space: oi_space,
                output_intent_v4: oi_v4,
                title: self.options.metadata.title.as_deref(),
                language: self.options.metadata.language.as_deref(),
                display_doc_title: self.options.viewer_preferences.display_doc_title,
            });
            if !report.is_conformant() {
                match self.options.conformance_mode {
                    ConformanceMode::Strict => {
                        return Err(WritePdfError::Conformance(report));
                    }
                    ConformanceMode::OmitClaimOnFailure => {
                        for v in &report.violations {
                            self.options.diagnostics.warn(v.to_string());
                        }
                        None
                    }
                }
            } else {
                Some(target_conf)
            }
        } else {
            None
        };

        // Write catalog.
        let mut catalog = Dict::new();
        catalog.set("Type", Object::name("Catalog"));
        catalog.set("Pages", self.pages_root_ref);
        if self.version >= PdfVersion::new(1, 4) {
            catalog.set("Version", Object::name(self.version.to_string()));
        }
        if let Some(lang) = &self.options.metadata.language
            && !lang.trim().is_empty()
        {
            catalog.set("Lang", PdfString::from_text(lang));
        }
        if let Some(outlines) = outlines_ref {
            catalog.set("Outlines", outlines);
        }
        if let Some(labels) = page_labels_obj {
            catalog.set("PageLabels", labels);
        }
        let mut names = Dict::new();
        if let Some(dests) = dests_tree {
            names.set("Dests", dests);
        }
        if let Some(ef) = ef_tree {
            names.set("EmbeddedFiles", ef);
        }
        if !names.is_empty() {
            catalog.set("Names", names);
        }
        if !af_refs.is_empty() {
            catalog.set(
                "AF",
                af_refs
                    .into_iter()
                    .map(Object::Reference)
                    .collect::<Vec<_>>(),
            );
        }
        if let Some(prefs) = viewer_preferences_dict(&self.options.viewer_preferences) {
            catalog.set("ViewerPreferences", prefs);
        }
        if let Some(layout) = self.options.viewer_preferences.page_layout {
            catalog.set("PageLayout", Object::name(layout.pdf_name()));
        }
        if let Some(mode) = self.options.viewer_preferences.page_mode {
            catalog.set("PageMode", Object::name(mode.pdf_name()));
        }
        if !self.resources.layers().is_empty() {
            let ocgs: Vec<Object> = self
                .resources
                .layers()
                .iter()
                .map(|(_, id)| Object::Reference(*id))
                .collect();
            let mut default_cfg = Dict::new();
            default_cfg.set("BaseState", Object::name("ON"));
            default_cfg.set("Order", ocgs.clone());
            let mut oc_props = Dict::new();
            oc_props.set("OCGs", ocgs);
            oc_props.set("D", default_cfg);
            catalog.set("OCProperties", oc_props);
        }
        if let Some(sr) = struct_root_ref {
            let mut mark_info = Dict::new();
            mark_info.set("Marked", true);
            catalog.set("MarkInfo", mark_info);
            catalog.set("StructTreeRoot", sr);
        }
        if let Some(oi) = output_intent_ref {
            catalog.set("OutputIntents", vec![Object::Reference(oi)]);
        }

        // Write uncompressed XMP metadata stream if requested or required by conformance.
        if self.options.write_xmp || claimed_conformance.is_some() {
            let seed = self.target.digest();
            let xmp = XmpPacket::from_metadata(
                &self.options.metadata,
                self.version,
                claimed_conformance,
                &seed,
            );
            let xmp_ref = self.target.add(xmp.to_stream())?;
            catalog.set("Metadata", xmp_ref);
        }

        let catalog_ref = self.target.add(catalog)?;

        let mut trailer = Dict::new();
        trailer.set("Root", catalog_ref);
        if let Some(info) = info_dict(
            &self.options.metadata,
            claimed_conformance.and_then(|c| c.pdf_a),
        ) {
            let info_ref = self.target.add(info)?;
            trailer.set("Info", info_ref);
        }

        self.target.finish(trailer)
    }
}

struct WriterLocator<'a, W: Write> {
    target: &'a mut FileTarget<W>,
    page_refs: &'a mut Vec<ObjRef>,
    page_heights: &'a [f32],
}

impl<W: Write> Target for WriterLocator<'_, W> {
    fn allocate(&mut self) -> Result<ObjRef, WritePdfError> {
        self.target.allocate()
    }

    fn put(&mut self, id: ObjRef, object: Object) -> Result<(), WritePdfError> {
        self.target.put(id, object)
    }
}

impl<W: Write> PageLocator for WriterLocator<'_, W> {
    fn page_ref(&mut self, page_index: usize) -> Result<ObjRef, WritePdfError> {
        while self.page_refs.len() <= page_index {
            self.page_refs.push(self.target.allocate()?);
        }
        Ok(self.page_refs[page_index])
    }

    fn page_height(&self, page_index: usize) -> f32 {
        self.page_heights.get(page_index).copied().unwrap_or(792.0)
    }
}

/// Converts every page of any [`PagedDocument`] (PDF, XPS, SVG, HTML, EPUB, Office, comics,
/// images) into a PDF written to `sink`, preserving metadata, outlines, page labels, and links.
///
/// # Errors
///
/// Returns [`WritePdfError`] if reading `document` or writing the PDF fails.
pub fn convert_document<W: Write>(
    document: &dyn PagedDocument,
    sink: W,
    options: PdfWriteOptions,
) -> Result<W, WritePdfError> {
    convert_document_pages(document, None, sink, options)
}

/// Converts selected 0-based `pages` (or all pages when `pages` is `None`) of `document` into a
/// PDF written to `sink`.
///
/// Internal links and outline entries are remapped to the new page numbering automatically.
///
/// # Errors
///
/// Returns [`WritePdfError`] if a page index is invalid or reading/writing fails.
pub fn convert_document_pages<W: Write>(
    document: &dyn PagedDocument,
    pages: Option<&[usize]>,
    sink: W,
    mut options: PdfWriteOptions,
) -> Result<W, WritePdfError> {
    let total = document.page_count(&options.cancel)?;
    let selected: Vec<usize> = match pages {
        Some(list) => list.to_vec(),
        None => (0..total).collect(),
    };
    let mut page_remap: HashMap<usize, usize> = HashMap::with_capacity(selected.len());
    for (new_idx, &old_idx) in selected.iter().enumerate() {
        page_remap.entry(old_idx).or_insert(new_idx);
    }

    // Fill unset metadata fields from the source document.
    populate_metadata(&mut options.metadata, document);

    let cancel = options.cancel.clone();
    let mut writer = PdfWriter::new(sink, options)?;

    // Copy outline remapped to selected pages and resolve any named destinations it references.
    let mut named_dests: BTreeMap<String, Destination> = BTreeMap::new();
    let mut outline = document.outline();
    remap_outline(&mut outline, &page_remap, document, &mut named_dests);
    writer.set_outline(outline);

    // Reconstruct page label runs if any page carries a custom label.
    let labels = collect_page_labels(document, &selected);
    if !labels.is_empty() {
        writer.set_page_labels(labels);
    }

    let mut page_opts = PageOptions::default();
    page_opts.cancel = cancel.clone();
    for &src_page in &selected {
        cancel.check()?;
        let list = document.display_list(src_page, &page_opts)?;
        let mut links = document.links(src_page).unwrap_or_default();
        links.retain_mut(|link| {
            remap_link_target(&mut link.target, &page_remap, document, &mut named_dests)
        });
        writer.add_page_with(&list, &links)?;
    }

    for (name, dest) in named_dests {
        writer.add_named_destination(name, dest);
    }

    writer.finish()
}

fn populate_metadata(meta: &mut DocumentMetadata, doc: &dyn PagedDocument) {
    if meta.title.is_none() {
        meta.title = doc.metadata(MetadataKey::Title);
    }
    if meta.author.is_none() {
        meta.author = doc.metadata(MetadataKey::Author);
    }
    if meta.subject.is_none() {
        meta.subject = doc.metadata(MetadataKey::Subject);
    }
    if meta.keywords.is_none() {
        meta.keywords = doc.metadata(MetadataKey::Keywords);
    }
    if meta.creator.is_none() {
        meta.creator = doc.metadata(MetadataKey::Creator);
    }
    if meta.producer.is_none() {
        meta.producer = Some("RuPDF".to_owned());
    }
    if meta.language.is_none() {
        meta.language = doc.metadata(MetadataKey::Language);
    }
    if meta.created.is_none() {
        meta.created = doc
            .metadata(MetadataKey::CreationDate)
            .and_then(|s| parse_xmp_date(&s).or_else(|| PdfDate::parse(&s)));
    }
    if meta.modified.is_none() {
        meta.modified = doc
            .metadata(MetadataKey::ModificationDate)
            .and_then(|s| parse_xmp_date(&s).or_else(|| PdfDate::parse(&s)));
    }
}

fn remap_outline(
    items: &mut [OutlineItem],
    remap: &HashMap<usize, usize>,
    doc: &dyn PagedDocument,
    named: &mut BTreeMap<String, Destination>,
) {
    for item in items {
        if let Some(target) = &mut item.target
            && !remap_link_target(target, remap, doc, named)
        {
            item.target = None;
        }
        remap_outline(&mut item.children, remap, doc, named);
    }
}

fn remap_link_target(
    target: &mut LinkTarget,
    remap: &HashMap<usize, usize>,
    doc: &dyn PagedDocument,
    named: &mut BTreeMap<String, Destination>,
) -> bool {
    match target {
        LinkTarget::Internal(dest) => match remap.get(&dest.page) {
            Some(&new_page) => {
                dest.page = new_page;
                true
            }
            None => false,
        },
        LinkTarget::Named(name) => {
            if let Some(mut dest) = doc.named_destination(name)
                && let Some(&new_page) = remap.get(&dest.page)
            {
                dest.page = new_page;
                named.insert(name.clone(), dest);
            }
            true
        }
        _ => true,
    }
}

fn collect_page_labels(doc: &dyn PagedDocument, selected: &[usize]) -> Vec<LabelRange> {
    let mut ranges: Vec<LabelRange> = Vec::new();
    let mut any_custom = false;
    for (out_idx, &src_idx) in selected.iter().enumerate() {
        let Some(label) = doc.page_label(src_idx) else {
            // Plain decimal numbering matching 1-based page number.
            let expected = (out_idx + 1).to_string();
            let continues = ranges.last().is_some_and(|r| {
                r.style == Some(LabelStyle::Decimal)
                    && r.prefix.is_empty()
                    && (r.start as usize + (out_idx - r.first_page)).to_string() == expected
            });
            if !continues && any_custom {
                ranges.push(LabelRange {
                    first_page: out_idx,
                    style: Some(LabelStyle::Decimal),
                    prefix: String::new(),
                    start: (out_idx + 1) as u32,
                });
            }
            continue;
        };
        any_custom = true;
        if let Ok(num) = label.parse::<u32>()
            && num > 0
        {
            let continues = ranges.last().is_some_and(|r| {
                r.style == Some(LabelStyle::Decimal)
                    && r.prefix.is_empty()
                    && r.start.saturating_add((out_idx - r.first_page) as u32) == num
            });
            if !continues {
                ranges.push(LabelRange {
                    first_page: out_idx,
                    style: Some(LabelStyle::Decimal),
                    prefix: String::new(),
                    start: num,
                });
            }
        } else {
            ranges.push(LabelRange {
                first_page: out_idx,
                style: None,
                prefix: label,
                start: 1,
            });
        }
    }
    if any_custom { ranges } else { Vec::new() }
}

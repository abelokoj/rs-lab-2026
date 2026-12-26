//! Hand-building PDF pages, fonts, and images -- either as a new document or edited into an
//! existing [`File`] through [`Edit`].

use std::sync::Arc;

use rupdf_codec::crypto::sha256;
use rupdf_codec::image::{
    AlphaMode, DecodeOptions, ImageFormat, SampleModel, decode_image, detect, info,
};
use rupdf_color::{ColorSpace, IccProfile, IccSpace};
use rupdf_core::{CancelToken, Matrix, Path, Point, Rect};
use rupdf_display::{
    Device, DisplayList, EncodedImage, EncodedKind, Event, FillRule, Image, ImageKind,
    ImageRequest, ImageSource, ImageSourceError, Link, OutlineItem, Paint, Raster, RasterSamples,
    StrokeStyle, StructureRole, Text, TextFont, TextSpan,
};
use rupdf_font::{Font, ShapeOptions, WritingMode, shape};

use super::conformance::ConformanceContext;
use super::error::WritePdfError;
use super::fonts::{FontStore, StandardFont};
use super::navigation::{
    PageLocator, info_dict, viewer_preferences_dict, write_link_annotation, write_outlines,
};
use super::objects::{Target, pack, rect_array};
use super::ocr::{OcrLayerOptions, OcrPage, build_ocr_content_stream};
use super::options::{
    ConformanceMode, DocumentMetadata, OutputIntentSpec, PdfWriteOptions, ViewerPreferences,
};
use super::page_device::PageDevice;
use super::resources::ResourceStore;
use super::structure::{StructureAttributes, StructureBuilder, TableScope};
use super::xmp::XmpPacket;
use crate::syntax::write::{WriteOptions, write as write_file};
use crate::syntax::{
    Dict, Edit, File, FileSpec, LabelRange, ObjRef, Object, PdfString, PdfVersion, read_number_tree,
};

/// Opaque handle to a font registered on a [`PdfBuilder`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct FontHandle(usize);

/// Opaque handle to an image registered on a [`PdfBuilder`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ImageHandle(usize);

enum RegisteredFont {
    Embedded(Font),
    Standard(StandardFont, ObjRef),
}

struct RegisteredImage {
    obj_ref: ObjRef,
    width: u32,
    height: u32,
}

/// One ordered drawing or structure step recorded by [`PageBuilder`].
enum PageStep {
    Event(Event),
    BeginTag {
        role: Option<StructureRole>,
        name: String,
        attrs: StructureAttributes,
    },
    EndTag,
    StandardText {
        font_ref: ObjRef,
        size: f32,
        origin: Point,
        encoded: Vec<u8>,
        paint: Paint,
    },
    PlacedImage {
        obj_ref: ObjRef,
        rect: Rect,
    },
    RawOps(Vec<u8>),
}

/// Programmatic builder for constructing new PDFs or inserting pages, fonts, and images into an
/// existing [`File`] through [`Edit`].
pub struct PdfBuilder {
    edit: Edit,
    version: PdfVersion,
    options: PdfWriteOptions,
    resources: ResourceStore,
    fonts: FontStore,
    structure: StructureBuilder,
    font_table: Vec<RegisteredFont>,
    image_table: Vec<RegisteredImage>,
    has_metadata_update: bool,
    explicit_xmp: Option<XmpPacket>,
}

impl PdfBuilder {
    /// Starts building a new empty PDF document.
    #[must_use]
    pub fn new() -> Self {
        Self::from_file(&File::empty())
    }

    /// Starts building a new empty PDF document with custom [`PdfWriteOptions`].
    ///
    /// # Errors
    ///
    /// Returns [`WritePdfError::InvalidOption`] if `options.conformance` is invalid.
    pub fn with_options(options: PdfWriteOptions) -> Result<Self, WritePdfError> {
        Self::from_edit(Edit::new(&File::empty()), options)
    }

    /// Starts modifying an existing [`File`] snapshot through a new [`Edit`].
    #[must_use]
    pub fn from_file(file: &File) -> Self {
        let options = PdfWriteOptions {
            version: file.version(),
            ..PdfWriteOptions::default()
        };
        let resources = ResourceStore::new(&options, options.version);
        let fonts = FontStore::new(options.subset_fonts);
        let start_key = next_parent_tree_key(file);
        Self {
            edit: Edit::new(file),
            version: options.version,
            options,
            resources,
            fonts,
            structure: StructureBuilder::with_start_key(start_key),
            font_table: Vec::new(),
            image_table: Vec::new(),
            has_metadata_update: false,
            explicit_xmp: None,
        }
    }

    /// Wraps an existing [`Edit`] with custom [`PdfWriteOptions`].
    ///
    /// # Errors
    ///
    /// Returns [`WritePdfError::InvalidOption`] if `options.conformance` is invalid.
    pub fn from_edit(edit: Edit, options: PdfWriteOptions) -> Result<Self, WritePdfError> {
        let version = options
            .effective_version()
            .ok_or(WritePdfError::InvalidOption(
                "conformance combines incompatible PDF versions",
            ))?;
        let resources = ResourceStore::new(&options, version);
        let fonts = FontStore::new(options.subset_fonts);
        let start_key = next_parent_tree_key(edit.file());
        Ok(Self {
            edit,
            version,
            options,
            resources,
            fonts,
            structure: StructureBuilder::with_start_key(start_key),
            font_table: Vec::new(),
            image_table: Vec::new(),
            has_metadata_update: false,
            explicit_xmp: None,
        })
    }

    /// Returns the underlying [`Edit`] for low-level object inspection.
    #[must_use]
    pub fn edit(&self) -> &Edit {
        &self.edit
    }

    /// Returns a mutable reference to the underlying [`Edit`].
    pub fn edit_mut(&mut self) -> &mut Edit {
        &mut self.edit
    }

    /// Registers an embedded [`Font`] (`TrueType`, `OpenType`, CFF, or Type 1) and returns its
    /// handle.
    pub fn add_font(&mut self, font: Font) -> FontHandle {
        let idx = self.font_table.len();
        self.font_table.push(RegisteredFont::Embedded(font));
        FontHandle(idx)
    }

    /// Registers one of the 14 standard unembedded PDF Type 1 fonts and returns its handle.
    ///
    /// # Errors
    ///
    /// Returns [`WritePdfError`] if allocating the font object fails.
    pub fn add_standard_font(&mut self, font: StandardFont) -> Result<FontHandle, WritePdfError> {
        let fref =
            self.fonts
                .standard_font(&mut self.edit, font, &mut self.resources.conformance)?;
        let idx = self.font_table.len();
        self.font_table.push(RegisteredFont::Standard(font, fref));
        Ok(FontHandle(idx))
    }

    /// Embeds an [`Image`] (with deduplication and pass-through when supported) and returns its
    /// handle.
    ///
    /// # Errors
    ///
    /// Returns [`WritePdfError`] if decoding or encoding the image fails.
    pub fn add_image(&mut self, image: &Image) -> Result<ImageHandle, WritePdfError> {
        let obj_ref = self.resources.image(&mut self.edit, image, false)?;
        let idx = self.image_table.len();
        self.image_table.push(RegisteredImage {
            obj_ref,
            width: image.width(),
            height: image.height(),
        });
        Ok(ImageHandle(idx))
    }

    /// Embeds raw image file bytes (JPEG, JPEG 2000, PNG, BMP, TIFF, WebP, etc.) and returns its
    /// handle.
    ///
    /// JPEG and JPEG 2000 images pass through without recompression when compatible.
    ///
    /// # Errors
    ///
    /// Returns [`WritePdfError::Codec`] if the bytes are not a supported image.
    pub fn add_image_bytes(&mut self, bytes: &[u8]) -> Result<ImageHandle, WritePdfError> {
        let format = detect(bytes);
        let meta = info(bytes)?;
        let space = match &meta.model {
            SampleModel::Gray => ColorSpace::device_gray(),
            SampleModel::Cmyk => ColorSpace::device_cmyk(),
            SampleModel::Indexed { palette } => {
                let entries = (palette.len() / 3).saturating_sub(1).min(255) as u8;
                ColorSpace::indexed(ColorSpace::device_rgb(), entries, Arc::clone(palette))
            }
            _ => ColorSpace::device_rgb(),
        };
        let source = Arc::new(RawImageSource {
            bytes: Arc::from(bytes),
            format,
            limit: self.options.limits.max_bitmap,
        });
        let image = Image::new(
            (meta.width, meta.height),
            meta.bits_per_component,
            ImageKind::Color(space),
            source,
        );
        self.add_image(&image)
    }

    /// Returns the pixel dimensions `(width, height)` of a registered image.
    #[must_use]
    pub fn image_size(&self, handle: ImageHandle) -> Option<(u32, u32)> {
        self.image_table
            .get(handle.0)
            .map(|img| (img.width, img.height))
    }

    /// Appends a new page of `bounds` at the end of the document, drawing it with `draw`.
    ///
    /// # Errors
    ///
    /// Returns [`WritePdfError`] if drawing or inserting the page fails.
    pub fn add_page(
        &mut self,
        bounds: Rect,
        draw: impl FnOnce(&mut PageBuilder<'_>) -> Result<(), WritePdfError>,
    ) -> Result<ObjRef, WritePdfError> {
        let at = self.edit.file().page_count();
        self.insert_page(at, bounds, draw)
    }

    /// Inserts a new page of `bounds` before page `at`, drawing it with `draw`.
    ///
    /// # Errors
    ///
    /// Returns [`WritePdfError`] if `at` is out of range or drawing fails.
    pub fn insert_page(
        &mut self,
        at: usize,
        bounds: Rect,
        draw: impl FnOnce(&mut PageBuilder<'_>) -> Result<(), WritePdfError>,
    ) -> Result<ObjRef, WritePdfError> {
        let page_ref = self.edit.allocate();
        let media = Rect::new(0.0, 0.0, bounds.width().max(1.0), bounds.height().max(1.0));
        let mut pb = PageBuilder {
            font_table: &self.font_table,
            image_table: &self.image_table,
            bounds,
            steps: Vec::new(),
            ocr_layers: Vec::new(),
            links: Vec::new(),
        };
        draw(&mut pb)?;
        let PageBuilder {
            steps,
            ocr_layers,
            links,
            ..
        } = pb;

        let mut device = PageDevice::new(
            &mut self.edit,
            &mut self.resources,
            &mut self.fonts,
            &mut self.structure,
            page_ref,
            bounds,
        );
        for step in steps {
            match step {
                PageStep::Event(ev) => device.event(&ev)?,
                PageStep::BeginTag { role, name, attrs } => {
                    device.begin_tagged_element(role, &name, attrs);
                }
                PageStep::EndTag => device.end_tagged_element(),
                PageStep::StandardText {
                    font_ref,
                    size,
                    origin,
                    encoded,
                    paint,
                } => device.draw_standard_text(font_ref, size, origin, &encoded, &paint)?,
                PageStep::PlacedImage { obj_ref, rect } => {
                    device.draw_existing_image(obj_ref, rect);
                }
                PageStep::RawOps(ops) => device.push_raw_ops(&ops),
            }
        }
        let mut finished = device.finish_page()?;

        // Append any OCR layers recorded on this page.
        let to_pdf = Matrix::new(1.0, 0.0, 0.0, -1.0, -bounds.x0, bounds.y1);
        for (ocr_page, ocr_opts) in &ocr_layers {
            let (ocr_bytes, ocr_fonts) = build_ocr_content_stream(
                &mut self.edit,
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
                let mut fdict = finished
                    .resources
                    .get("Font")
                    .and_then(Object::as_dict)
                    .cloned()
                    .unwrap_or_default();
                for (name, fref) in ocr_fonts {
                    fdict.set(&name, fref);
                }
                finished.resources.set("Font", fdict);
                self.resources.conformance.has_text = true;
            }
        }

        let content_ref = self.edit.add(pack(Dict::new(), finished.content));
        let mut page_dict = Dict::new();
        page_dict.set("Type", Object::name("Page"));
        page_dict.set("MediaBox", rect_array(media));
        page_dict.set("Resources", finished.resources);
        page_dict.set("Contents", content_ref);
        if let Some(sp) = finished.struct_parents {
            page_dict.set("StructParents", sp);
        }

        // Insert page into the page tree first so links can resolve all pages cleanly.
        self.edit.insert_page_as(at, page_ref, page_dict)?;

        if !links.is_empty() {
            let mut annots = Vec::new();
            let is_tagged = !self.structure.is_empty();
            for link in &links {
                let (prealloc, sp) = if is_tagged {
                    let aref = self.edit.allocate();
                    let sp = self.structure.add_link_annotation(
                        page_ref,
                        aref,
                        link.description.as_deref(),
                    );
                    (Some(aref), Some(sp))
                } else {
                    (None, None)
                };
                let mut locator = EditLocator {
                    edit: &mut self.edit,
                };
                if let Some(aref) = write_link_annotation(
                    &mut locator,
                    prealloc,
                    link,
                    page_ref,
                    to_pdf,
                    sp,
                    &mut self.resources.conformance,
                )? {
                    annots.push(Object::Reference(aref));
                }
            }
            if !annots.is_empty() {
                self.edit.update_dict(page_ref, |d| {
                    d.set("Annots", annots);
                    if is_tagged {
                        d.set("Tabs", Object::name("S"));
                    }
                })?;
            }
        }

        Ok(page_ref)
    }

    /// Inserts a page rendered from a [`DisplayList`] before page `at`.
    ///
    /// # Errors
    ///
    /// Returns [`WritePdfError`] if `at` is out of range or rendering fails.
    pub fn add_display_list_page(
        &mut self,
        at: usize,
        list: &DisplayList,
        links: &[Link],
    ) -> Result<ObjRef, WritePdfError> {
        let bounds = list.bounds();
        self.insert_page(at, bounds, |page| {
            for ev in list.events() {
                page.steps.push(PageStep::Event(ev.clone()));
            }
            for link in links {
                page.links.push(link.clone());
            }
            Ok(())
        })
    }

    /// Updates document metadata (`/Info`, `/Lang`, and XMP on commit).
    pub fn set_metadata(&mut self, metadata: DocumentMetadata) {
        self.options.metadata = metadata;
        self.has_metadata_update = true;
    }

    /// Sets an explicit [`XmpPacket`] to write to `/Metadata` on commit.
    pub fn set_xmp(&mut self, packet: XmpPacket) {
        self.explicit_xmp = Some(packet);
    }

    /// Replaces the document outline (`/Outlines`).
    ///
    /// # Errors
    ///
    /// Returns [`WritePdfError`] if writing the outline tree fails.
    pub fn set_outline(&mut self, items: &[OutlineItem]) -> Result<(), WritePdfError> {
        let mut locator = EditLocator {
            edit: &mut self.edit,
        };
        let root = write_outlines(&mut locator, items, &mut self.resources.conformance)?;
        self.edit.update_root(|catalog| match root {
            Some(id) => catalog.set("Outlines", id),
            None => {
                catalog.remove("Outlines");
            }
        });
        Ok(())
    }

    /// Replaces the document page labels (`/PageLabels`).
    pub fn set_page_labels(&mut self, ranges: &[LabelRange]) {
        self.edit.set_page_labels(ranges);
    }

    /// Embeds and attaches a file to the document (`/Names /EmbeddedFiles`).
    pub fn add_attachment(&mut self, spec: &FileSpec, data: &[u8]) -> ObjRef {
        self.edit.attach_file(spec, data)
    }

    /// Sets viewer preferences (`/ViewerPreferences`, `/PageLayout`, `/PageMode`).
    pub fn set_viewer_preferences(&mut self, prefs: &ViewerPreferences) {
        let dict = viewer_preferences_dict(prefs);
        self.edit.update_root(|catalog| {
            if let Some(d) = dict {
                catalog.set("ViewerPreferences", d);
            }
            if let Some(layout) = prefs.page_layout {
                catalog.set("PageLayout", Object::name(layout.pdf_name()));
            }
            if let Some(mode) = prefs.page_mode {
                catalog.set("PageMode", Object::name(mode.pdf_name()));
            }
        });
    }

    /// Flushes all subset fonts, optional content groups, structure tree, and metadata into the
    /// [`Edit`] and commits a new immutable [`File`] snapshot.
    ///
    /// # Errors
    ///
    /// Returns [`WritePdfError`] if finalizing fonts or structure fails.
    pub fn commit(mut self) -> Result<File, WritePdfError> {
        let pdf_a = self.options.conformance.and_then(|c| c.pdf_a);
        self.fonts
            .finish(&mut self.edit, pdf_a, &mut self.resources.conformance)?;

        // 1. Merge new layers into existing /OCProperties without clobbering existing layers.
        if !self.resources.layers().is_empty() {
            let new_ocgs: Vec<Object> = self
                .resources
                .layers()
                .iter()
                .map(|(_, id)| Object::Reference(*id))
                .collect();
            let snap = self.edit.file().clone();
            let root = snap.root();
            if let Some(mut existing_ocp) = snap.get(&root, "OCProperties").as_dict().cloned() {
                let mut ocgs: Vec<Object> = snap
                    .get(&existing_ocp, "OCGs")
                    .as_array()
                    .unwrap_or_default()
                    .to_vec();
                for item in &new_ocgs {
                    if !ocgs.contains(item) {
                        ocgs.push(item.clone());
                    }
                }
                existing_ocp.set("OCGs", ocgs);

                let mut d_cfg = snap
                    .get(&existing_ocp, "D")
                    .as_dict()
                    .cloned()
                    .unwrap_or_default();
                if !d_cfg.contains_key("BaseState") {
                    d_cfg.set("BaseState", Object::name("ON"));
                }
                let mut order: Vec<Object> = snap
                    .get(&d_cfg, "Order")
                    .as_array()
                    .unwrap_or_default()
                    .to_vec();
                for item in &new_ocgs {
                    if !order.contains(item) {
                        order.push(item.clone());
                    }
                }
                d_cfg.set("Order", order);
                if snap
                    .get(&d_cfg, "BaseState")
                    .as_name()
                    .is_some_and(|n| *n == "OFF")
                {
                    let mut on_list: Vec<Object> = snap
                        .get(&d_cfg, "ON")
                        .as_array()
                        .unwrap_or_default()
                        .to_vec();
                    for item in &new_ocgs {
                        if !on_list.contains(item) {
                            on_list.push(item.clone());
                        }
                    }
                    d_cfg.set("ON", on_list);
                }
                existing_ocp.set("D", d_cfg);
                match root.get("OCProperties").and_then(Object::as_reference) {
                    Some(ocp_ref) if snap.object(ocp_ref).as_dict().is_some() => {
                        self.edit.set(ocp_ref, existing_ocp);
                    }
                    _ => {
                        self.edit
                            .update_root(|catalog| catalog.set("OCProperties", existing_ocp));
                    }
                }
            } else {
                let mut default_cfg = Dict::new();
                default_cfg.set("BaseState", Object::name("ON"));
                default_cfg.set("Order", new_ocgs.clone());
                let mut oc_props = Dict::new();
                oc_props.set("OCGs", new_ocgs);
                oc_props.set("D", default_cfg);
                self.edit
                    .update_root(|catalog| catalog.set("OCProperties", oc_props));
            }
        }

        // 2. Merge new structure elements into existing /StructTreeRoot + /MarkInfo.
        self.structure.audit(&mut self.resources.conformance);
        if self.edit.file().root().contains_key("StructTreeRoot") {
            self.resources.conformance.has_structure = true;
        }
        if let Some(sr) = self.structure.write_or_merge(&mut self.edit)? {
            let mut mark_info = self
                .edit
                .file()
                .get(&self.edit.file().root(), "MarkInfo")
                .as_dict()
                .cloned()
                .unwrap_or_default();
            mark_info.set("Marked", true);
            self.edit.update_root(|catalog| {
                catalog.set("MarkInfo", mark_info);
                catalog.set("StructTreeRoot", sr);
            });
        }

        // 3. Inspect existing /OutputIntents and merge new ones without clobbering existing entries.
        let (existing_oi_space, existing_oi_v4) =
            inspect_existing_pdfa_output_intent(self.edit.file());
        let effective_oi = self.options.output_intent.clone().or_else(|| {
            let needs_oi = pdf_a.is_some()
                && existing_oi_space.is_none()
                && (self.resources.conformance.uses_device_rgb
                    || self.resources.conformance.uses_device_gray)
                && !self.resources.conformance.uses_device_cmyk;
            needs_oi.then(|| OutputIntentSpec::srgb(self.options.effective_icc_version()))
        });
        let (oi_ref, oi_space, oi_v4): (Option<ObjRef>, Option<IccSpace>, bool) =
            match &effective_oi {
                Some(spec) => {
                    let (id, space, v4) =
                        self.resources.write_output_intent(&mut self.edit, spec)?;
                    (Some(id), Some(space), v4 || existing_oi_v4)
                }
                None => (None, existing_oi_space, existing_oi_v4),
            };
        if let Some(oi) = oi_ref {
            let mut intents: Vec<Object> = self
                .edit
                .file()
                .get(&self.edit.file().root(), "OutputIntents")
                .as_array()
                .unwrap_or_default()
                .to_vec();
            intents.push(Object::Reference(oi));
            self.edit
                .update_root(|catalog| catalog.set("OutputIntents", intents));
        }

        if !self.has_metadata_update {
            hydrate_existing_metadata(self.edit.file(), &mut self.options.metadata);
        }

        let mut claimed_conformance = if let Some(target_conf) = self.options.conformance
            && !target_conf.is_none()
        {
            if target_conf.pdf_ua.is_some() {
                self.options.viewer_preferences.display_doc_title = true;
                if let Some(d) = viewer_preferences_dict(&self.options.viewer_preferences) {
                    self.edit
                        .update_root(|catalog| catalog.set("ViewerPreferences", d));
                }
            }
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
                    ConformanceMode::Strict => return Err(WritePdfError::Conformance(report)),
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

        if self.has_metadata_update || claimed_conformance.is_some() {
            if let Some(lang) = &self.options.metadata.language
                && !lang.trim().is_empty()
            {
                let lang_str = PdfString::from_text(lang);
                self.edit
                    .update_root(|catalog| catalog.set("Lang", lang_str));
            }
            match info_dict(
                &self.options.metadata,
                claimed_conformance.and_then(|c| c.pdf_a),
            ) {
                Some(info) => {
                    let info_ref = self.edit.add(info);
                    self.edit
                        .set_trailer_entry("Info", Some(Object::Reference(info_ref)));
                }
                None if claimed_conformance.is_some() => {
                    self.edit.set_trailer_entry("Info", None);
                }
                None => {}
            }
        }

        if let Some(conf) = claimed_conformance
            && conf.pdf_a.is_some()
        {
            let has_id = self
                .edit
                .file()
                .get(self.edit.file().trailer(), "ID")
                .as_array()
                .is_some_and(|arr| arr.len() == 2);
            if !has_id {
                let digest = sha256(
                    self.options
                        .metadata
                        .title
                        .as_deref()
                        .unwrap_or("RuPDF")
                        .as_bytes(),
                );
                let first = PdfString::new_hex(&digest[..16]);
                let second = PdfString::new_hex(&digest[16..]);
                self.edit
                    .set_trailer_entry("ID", Some(vec![first.into(), second.into()].into()));
            }
        }

        if self.options.conformance.is_some() && self.version >= PdfVersion::new(1, 4) {
            let ver = self.version.to_string();
            self.edit
                .update_root(|catalog| catalog.set("Version", Object::name(ver)));
        }

        if let Some(xmp) = self.explicit_xmp.clone() {
            xmp.write_to_edit(&mut self.edit);
        } else if self.has_metadata_update && self.options.write_xmp
            || claimed_conformance.is_some()
        {
            let seed = [0u8; 32];
            let xmp = XmpPacket::from_metadata(
                &self.options.metadata,
                self.version,
                claimed_conformance,
                &seed,
            );
            xmp.write_to_edit(&mut self.edit);
        }

        let mut committed = self.edit.commit();

        // 4. Full-document conformance verification across both newly added and pre-existing
        // objects when a target conformance profile is configured.
        if let Some(conf) = claimed_conformance {
            let full_report = super::conformance::check_conformance(&committed, conf);
            if !full_report.is_conformant() {
                match self.options.conformance_mode {
                    ConformanceMode::Strict => {
                        return Err(WritePdfError::Conformance(full_report));
                    }
                    ConformanceMode::OmitClaimOnFailure => {
                        for v in &full_report.violations {
                            self.options.diagnostics.warn(v.to_string());
                        }
                        claimed_conformance = None;
                        let mut fix_edit = Edit::new(&committed);
                        if let Some(mut xmp) = XmpPacket::from_file(&committed) {
                            xmp.clear_conformance();
                            xmp.write_to_edit(&mut fix_edit);
                        }
                        let _ = claimed_conformance;
                        committed = fix_edit.commit();
                    }
                }
            }
        }

        Ok(committed)
    }

    /// Commits the changes and serializes the resulting PDF to bytes.
    ///
    /// # Errors
    ///
    /// Returns [`WritePdfError`] if committing or serializing fails.
    pub fn finish_bytes(self) -> Result<Vec<u8>, WritePdfError> {
        let deterministic = self.options.deterministic;
        let object_streams = self.options.effective_object_streams();
        let file = self.commit()?;
        let write_opts = WriteOptions {
            deterministic,
            object_streams,
            ..WriteOptions::default()
        };
        Ok(write_file(&file, &write_opts)?)
    }
}

impl Default for PdfBuilder {
    fn default() -> Self {
        Self::new()
    }
}

/// High-level page drawing helper passed to [`PdfBuilder::add_page`] and
/// [`PdfBuilder::insert_page`]. All coordinates are in page space (origin top-left, y down).
pub struct PageBuilder<'a> {
    font_table: &'a [RegisteredFont],
    image_table: &'a [RegisteredImage],
    bounds: Rect,
    steps: Vec<PageStep>,
    ocr_layers: Vec<(OcrPage, OcrLayerOptions)>,
    links: Vec<Link>,
}

impl PageBuilder<'_> {
    /// Returns the page bounds in page space.
    #[must_use]
    pub const fn bounds(&self) -> Rect {
        self.bounds
    }

    /// Fills `path` with `paint`.
    pub fn fill_path(&mut self, path: &Path, rule: FillRule, paint: &Paint) -> &mut Self {
        self.steps.push(PageStep::Event(Event::FillPath {
            path: Arc::new(path.clone()),
            rule,
            transform: Matrix::IDENTITY,
            paint: paint.clone(),
        }));
        self
    }

    /// Strokes `path` with `style` and `paint`.
    pub fn stroke_path(&mut self, path: &Path, style: &StrokeStyle, paint: &Paint) -> &mut Self {
        self.steps.push(PageStep::Event(Event::StrokePath {
            path: Arc::new(path.clone()),
            style: Arc::new(style.clone()),
            transform: Matrix::IDENTITY,
            paint: paint.clone(),
        }));
        self
    }

    /// Fills an axis-aligned rectangle `rect` with `paint`.
    pub fn fill_rect(&mut self, rect: Rect, paint: &Paint) -> &mut Self {
        let mut path = Path::new();
        path.rect(rect);
        self.fill_path(&path, FillRule::NonZero, paint)
    }

    /// Strokes an axis-aligned rectangle `rect` with `style` and `paint`.
    pub fn stroke_rect(&mut self, rect: Rect, style: &StrokeStyle, paint: &Paint) -> &mut Self {
        let mut path = Path::new();
        path.rect(rect);
        self.stroke_path(&path, style, paint)
    }

    /// Draws a straight line segment from `from` to `to`.
    pub fn draw_line(
        &mut self,
        from: Point,
        to: Point,
        style: &StrokeStyle,
        paint: &Paint,
    ) -> &mut Self {
        let mut path = Path::new();
        path.move_to(from).line_to(to);
        self.stroke_path(&path, style, paint)
    }

    /// Draws a line of UTF-8 text at `origin` (baseline start in page space) using `font`.
    ///
    /// # Errors
    ///
    /// Returns [`WritePdfError::InvalidInput`] if `font` handle is unknown.
    pub fn draw_text(
        &mut self,
        font: FontHandle,
        size: f32,
        origin: Point,
        text: &str,
        paint: &Paint,
    ) -> Result<&mut Self, WritePdfError> {
        let registered = self
            .font_table
            .get(font.0)
            .ok_or(WritePdfError::InvalidInput("unknown FontHandle"))?;
        match registered {
            RegisteredFont::Embedded(f) => {
                let shaped = shape(f, text, &ShapeOptions::default());
                let mut span = TextSpan::new(
                    TextFont::Font(f.clone()),
                    Matrix::new(size, 0.0, 0.0, -size, 0.0, 0.0),
                    WritingMode::Horizontal,
                );
                let mut x = origin.x;
                for (i, sg) in shaped.iter().enumerate() {
                    let end = shaped
                        .get(i + 1)
                        .map_or(text.len(), |next| next.cluster.max(sg.cluster));
                    let slice = text.get(sg.cluster..end.min(text.len())).unwrap_or("");
                    let pos = Point::new(x + sg.x_offset * size, origin.y - sg.y_offset * size);
                    span.push(Some(sg.glyph), pos, sg.x_advance, sg.glyph.0, slice);
                    x += sg.x_advance * size;
                }
                self.steps.push(PageStep::Event(Event::FillText {
                    text: Arc::new(Text { spans: vec![span] }),
                    transform: Matrix::IDENTITY,
                    paint: paint.clone(),
                }));
            }
            RegisteredFont::Standard(_std_font, fref) => {
                self.steps.push(PageStep::StandardText {
                    font_ref: *fref,
                    size,
                    origin,
                    encoded: encode_win_ansi(text),
                    paint: paint.clone(),
                });
            }
        }
        Ok(self)
    }

    /// Places a registered image into `rect` (page space, y down).
    ///
    /// # Errors
    ///
    /// Returns [`WritePdfError::InvalidInput`] if `image` handle is unknown.
    pub fn draw_image(
        &mut self,
        image: ImageHandle,
        rect: Rect,
    ) -> Result<&mut Self, WritePdfError> {
        let reg = self
            .image_table
            .get(image.0)
            .ok_or(WritePdfError::InvalidInput("unknown ImageHandle"))?;
        self.steps.push(PageStep::PlacedImage {
            obj_ref: reg.obj_ref,
            rect,
        });
        Ok(self)
    }

    /// Adds a clickable link annotation to this page.
    pub fn add_link(&mut self, link: Link) -> &mut Self {
        self.links.push(link);
        self
    }

    /// Pushes a clipping path. Must be balanced with [`Self::pop_clip`].
    pub fn push_clip(&mut self, path: &Path, rule: FillRule) -> &mut Self {
        self.steps.push(PageStep::Event(Event::ClipPath {
            path: Arc::new(path.clone()),
            rule,
            transform: Matrix::IDENTITY,
        }));
        self
    }

    /// Ends the most recent clipping path.
    pub fn pop_clip(&mut self) -> &mut Self {
        self.steps.push(PageStep::Event(Event::PopClip));
        self
    }

    /// Begins an optional content layer (`OCG`).
    pub fn begin_layer(&mut self, name: &str) -> &mut Self {
        self.steps
            .push(PageStep::Event(Event::BeginLayer(Arc::from(name))));
        self
    }

    /// Ends the most recent layer.
    pub fn end_layer(&mut self) -> &mut Self {
        self.steps.push(PageStep::Event(Event::EndLayer));
        self
    }

    /// Begins a tagged structure element with full [`StructureAttributes`] (including `/Alt`,
    /// `/Lang`, `/ActualText`, and table `Scope`/`Headers`).
    pub fn begin_tag(
        &mut self,
        role: Option<StructureRole>,
        name: &str,
        attrs: StructureAttributes,
    ) -> &mut Self {
        self.steps.push(PageStep::BeginTag {
            role,
            name: name.to_owned(),
            attrs,
        });
        self
    }

    /// Ends the most recent structure element opened with [`Self::begin_tag`].
    pub fn end_tag(&mut self) -> &mut Self {
        self.steps.push(PageStep::EndTag);
        self
    }

    /// Marks subsequent drawing as a PDF `/Artifact` until [`Self::end_artifact`].
    pub fn begin_artifact(&mut self) -> &mut Self {
        self.steps.push(PageStep::Event(Event::BeginStructure {
            role: Some(StructureRole::Artifact),
            name: Arc::from("Artifact"),
            index: 0,
        }));
        self
    }

    /// Ends the most recent `/Artifact` scope.
    pub fn end_artifact(&mut self) -> &mut Self {
        self.steps.push(PageStep::Event(Event::EndStructure));
        self
    }

    /// Begins a tagged `Table` structure element with an optional accessible summary.
    pub fn begin_table(&mut self, summary: Option<&str>) -> &mut Self {
        let attrs = StructureAttributes {
            table_summary: summary.map(str::to_owned),
            ..StructureAttributes::default()
        };
        self.begin_tag(Some(StructureRole::Table), "Table", attrs)
    }

    /// Begins a tagged `THead` element inside a table.
    pub fn begin_table_head(&mut self) -> &mut Self {
        self.begin_tag(
            Some(StructureRole::TableHead),
            "THead",
            StructureAttributes::default(),
        )
    }

    /// Begins a tagged `TBody` element inside a table.
    pub fn begin_table_body(&mut self) -> &mut Self {
        self.begin_tag(
            Some(StructureRole::TableBody),
            "TBody",
            StructureAttributes::default(),
        )
    }

    /// Begins a tagged table row (`TR`).
    pub fn begin_table_row(&mut self) -> &mut Self {
        self.begin_tag(
            Some(StructureRole::TableRow),
            "TR",
            StructureAttributes::default(),
        )
    }

    /// Begins a tagged table header cell (`TH`) with an explicit [`TableScope`] and optional ID.
    pub fn begin_table_header(&mut self, scope: TableScope, id: Option<&str>) -> &mut Self {
        let attrs = StructureAttributes {
            table_scope: Some(scope),
            id: id.map(str::to_owned),
            ..StructureAttributes::default()
        };
        self.begin_tag(Some(StructureRole::TableHeader), "TH", attrs)
    }

    /// Begins a tagged table data cell (`TD`) optionally referencing header cell IDs.
    pub fn begin_table_cell(&mut self, headers: &[&str]) -> &mut Self {
        let attrs = StructureAttributes {
            headers: headers.iter().map(|&h| h.to_owned()).collect(),
            ..StructureAttributes::default()
        };
        self.begin_tag(Some(StructureRole::TableData), "TD", attrs)
    }

    /// Overlays an invisible searchable OCR text layer (`3 Tr`) on this page.
    pub fn add_ocr_layer(&mut self, ocr: OcrPage, options: OcrLayerOptions) -> &mut Self {
        self.ocr_layers.push((ocr, options));
        self
    }

    /// Appends raw PDF content stream operators directly to this page.
    pub fn raw_pdf_content(&mut self, ops: &[u8]) -> &mut Self {
        self.steps.push(PageStep::RawOps(ops.to_vec()));
        self
    }

    /// Sends any low-level [`Event`] directly to this page.
    pub fn push_event(&mut self, event: Event) -> &mut Self {
        self.steps.push(PageStep::Event(event));
        self
    }
}

struct EditLocator<'a> {
    edit: &'a mut Edit,
}

impl Target for EditLocator<'_> {
    fn allocate(&mut self) -> Result<ObjRef, WritePdfError> {
        Ok(self.edit.allocate())
    }

    fn put(&mut self, id: ObjRef, object: Object) -> Result<(), WritePdfError> {
        self.edit.set(id, object);
        Ok(())
    }
}

impl PageLocator for EditLocator<'_> {
    fn page_ref(&mut self, page_index: usize) -> Result<ObjRef, WritePdfError> {
        let page = self.edit.file().page(page_index)?;
        page.id().ok_or(WritePdfError::InvalidInput(
            "page is not an indirect object",
        ))
    }

    fn page_height(&self, page_index: usize) -> f32 {
        self.edit
            .file()
            .page(page_index)
            .map(|p| p.geometry(self.edit.file()).size().1)
            .unwrap_or(792.0)
    }
}

/// [`ImageSource`] wrapping raw encoded image file bytes (JPEG, JPEG 2000, PNG, etc.).
struct RawImageSource {
    bytes: Arc<[u8]>,
    format: Option<ImageFormat>,
    limit: usize,
}

impl ImageSource for RawImageSource {
    fn decode(
        &self,
        request: ImageRequest,
        cancel: &CancelToken,
    ) -> Result<Arc<Raster>, ImageSourceError> {
        cancel.check()?;
        let opts = DecodeOptions {
            frame: 0,
            reduce: request.reduce,
            limit: request.limit.min(self.limit),
            color_transform: None,
        };
        let img = decode_image(&self.bytes, &opts)?;
        let comps = img.model.components() as u8;
        let has_alpha = img.alpha != AlphaMode::None;
        let stride_samples = usize::from(comps) + usize::from(has_alpha);
        let pixels = (img.width as usize).saturating_mul(img.height as usize);
        let samples = match img.bits_per_component {
            16 => {
                let mut out = Vec::with_capacity(pixels * stride_samples);
                for y in 0..img.height {
                    if let Some(row) = img.row(y) {
                        for &pair in row.as_chunks::<2>().0 {
                            out.push(u16::from_be_bytes(pair));
                        }
                    }
                }
                RasterSamples::Sixteen(out)
            }
            1 => {
                let mut out = Vec::with_capacity(pixels);
                for y in 0..img.height {
                    if let Some(row) = img.row(y) {
                        for x in 0..img.width as usize {
                            let byte = row.get(x / 8).copied().unwrap_or(0);
                            let bit = (byte >> (7 - (x % 8))) & 1;
                            out.push(if bit == 0 { 0 } else { 255 });
                        }
                    }
                }
                RasterSamples::Eight(out)
            }
            _ => {
                let mut out = Vec::with_capacity(pixels * stride_samples);
                for y in 0..img.height {
                    if let Some(row) = img.row(y) {
                        out.extend_from_slice(row);
                    }
                }
                RasterSamples::Eight(out)
            }
        };
        Ok(Arc::new(Raster {
            width: img.width,
            height: img.height,
            components: comps,
            has_alpha,
            samples,
        }))
    }

    fn encoded(&self) -> Option<EncodedImage> {
        let kind = match self.format? {
            ImageFormat::Jpeg => EncodedKind::Jpeg,
            ImageFormat::Jpeg2000 => EncodedKind::Jpeg2000,
            ImageFormat::Png => EncodedKind::Png,
            _ => return None,
        };
        Some(EncodedImage {
            kind,
            data: Arc::clone(&self.bytes),
        })
    }
}

fn encode_win_ansi(text: &str) -> Vec<u8> {
    text.chars()
        .map(|c| match c {
            '\u{20AC}' => 0x80,
            '\u{2013}' => 0x96,
            '\u{2014}' => 0x97,
            '\u{2018}' => 0x91,
            '\u{2019}' => 0x92,
            '\u{201C}' => 0x93,
            '\u{201D}' => 0x94,
            '\u{2022}' => 0x95,
            '\u{2026}' => 0x85,
            '\u{0020}'..='\u{00FF}' => c as u8,
            _ => b'?',
        })
        .collect()
}

fn next_parent_tree_key(file: &File) -> i64 {
    let root = file.root();
    let Some(sr) = file.get(&root, "StructTreeRoot").as_dict().cloned() else {
        return 0;
    };
    let declared = file.get(&sr, "ParentTreeNextKey").as_int().unwrap_or(0);
    let max_used = sr
        .get("ParentTree")
        .map(|pt| {
            read_number_tree(file, pt)
                .into_iter()
                .map(|(k, _)| k.saturating_add(1))
                .max()
                .unwrap_or(0)
        })
        .unwrap_or(0);
    declared.max(max_used).max(0)
}

fn inspect_existing_pdfa_output_intent(file: &File) -> (Option<IccSpace>, bool) {
    let mut space = None;
    let mut is_v4 = false;
    let root = file.root();
    if let Object::Array(intents) = file.get(&root, "OutputIntents") {
        for item in intents.iter() {
            let resolved = file.resolve(item);
            let Some(dict) = resolved.as_dict() else {
                continue;
            };
            if !file
                .get(dict, "S")
                .as_name()
                .is_some_and(|n| *n == "GTS_PDFA1")
            {
                continue;
            }
            if let Object::Stream(ps) = file.get(dict, "DestOutputProfile")
                && let Ok(profile) = IccProfile::parse(&file.stream_bytes(&ps).data)
            {
                space = Some(profile.space());
                if profile.version().0 >= 4 {
                    is_v4 = true;
                }
            }
        }
    }
    (space, is_v4)
}

fn hydrate_existing_metadata(file: &File, meta: &mut DocumentMetadata) {
    let root = file.root();
    if meta.language.is_none()
        && let Some(lang) = file.get(&root, "Lang").as_string()
    {
        let text = lang.to_text();
        if !text.trim().is_empty() {
            meta.language = Some(text);
        }
    }
    if let Some(xmp) = XmpPacket::from_file(file) {
        if meta.title.is_none() {
            meta.title = xmp.title;
        }
        if meta.subject.is_none() {
            meta.subject = xmp.description;
        }
        if meta.creator.is_none() {
            meta.creator = xmp.creator_tool;
        }
        if meta.producer.is_none() {
            meta.producer = xmp.producer;
        }
    }
    if let Some(info) = file.get(file.trailer(), "Info").as_dict() {
        let str_field = |k: &str| file.get(info, k).as_string().map(PdfString::to_text);
        if meta.title.is_none() {
            meta.title = str_field("Title");
        }
        if meta.author.is_none() {
            meta.author = str_field("Author");
        }
        if meta.subject.is_none() {
            meta.subject = str_field("Subject");
        }
        if meta.keywords.is_none() {
            meta.keywords = str_field("Keywords");
        }
        if meta.creator.is_none() {
            meta.creator = str_field("Creator");
        }
        if meta.producer.is_none() {
            meta.producer = str_field("Producer");
        }
    }
}

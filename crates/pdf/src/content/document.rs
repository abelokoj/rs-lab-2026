//! A PDF document as every program sees it: pages to draw, links, and an outline.

use std::fmt;
use std::sync::{Arc, OnceLock};

use rupdf_color::DefaultColorSpaces;
use rupdf_core::{CancelToken, DocumentFormat, Matrix, Rect};
use rupdf_display::{
    BlendMode, Destination, DisplayList, Event, Group, Link, MetadataKey, OutlineItem, PageError,
    PageOptions, PageParts, PagedDocument,
};

use super::action::{Action, Navigator, find_named_text};
use super::annotation::AppearanceBuilder;
use super::diff::{self, PageChange};
use super::error::page_error;
use super::info::{self, Presentation};
use super::interpret::{Frame, Interpreter, Stop};
use super::layers::{LayerAudience, LayerState, Layers};
use super::read;
use super::state::GraphicsState;
use super::type3::Programs;
use crate::resource::{Loader, LoaderOptions};
use crate::syntax::{
    Dict, File, LabelRange, Object, OpenOptions, Page, PdfVersion, SyntaxError, label_from,
};

/// An opened PDF document. Cloning is cheap, and all methods may be called from many threads.
///
/// # Examples
///
/// ```no_run
/// use rupdf_display::{PageOptions, PagedDocument};
/// use rupdf_pdf::PdfDocument;
///
/// # fn main() -> Result<(), Box<dyn std::error::Error>> {
/// let document = PdfDocument::from_bytes(&std::fs::read("paper.pdf")?)?;
/// let page = document.display_list(0, &PageOptions::default())?;
/// println!("{} events", page.len());
/// # Ok(())
/// # }
/// ```
#[derive(Clone)]
pub struct PdfDocument {
    loader: Loader,
    layers: LayerState,
    appearances: Option<Arc<dyn AppearanceBuilder>>,
    programs: Programs,
    navigation: Arc<Navigation>,
}

/// What is read once, when it is first needed.
#[derive(Default)]
struct Navigation {
    navigator: OnceLock<Navigator>,
    labels: OnceLock<Vec<LabelRange>>,
}

impl fmt::Debug for PdfDocument {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PdfDocument")
            .field("loader", &self.loader)
            .field("layers", &self.layers)
            .finish_non_exhaustive()
    }
}

impl PdfDocument {
    /// Opens a document that needs no password, repairing it when it is damaged.
    ///
    /// # Errors
    ///
    /// Returns [`SyntaxError`] if no document can be found in `bytes`, or if it needs a password.
    /// Use [`File::open`] to give one, then [`PdfDocument::from`] or [`PdfDocument::new`].
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, SyntaxError> {
        File::open(Arc::from(bytes), &OpenOptions::default()).map(Self::from)
    }

    /// Creates a document that uses the fonts and character maps of `options`.
    #[must_use]
    pub fn new(file: File, options: LoaderOptions) -> Self {
        let layers = LayerState::new(Arc::new(Layers::read(&file)));
        Self {
            loader: Loader::new(file, options),
            layers,
            appearances: None,
            programs: Programs::default(),
            navigation: Arc::default(),
        }
    }

    /// Returns the document as it is in another snapshot of its file, after an edit or an undo.
    ///
    /// Fonts and images that did not change stay loaded, and layers stay as they were switched
    /// unless the edit changed the layers themselves.
    #[must_use]
    pub fn with_file(&self, file: File) -> Self {
        let layers = Layers::read(&file);
        let layers = if layers == *self.layers.layers() {
            self.layers.clone()
        } else {
            LayerState::new(Arc::new(layers))
        };
        Self {
            loader: self.loader.with_file(file),
            layers,
            appearances: self.appearances.clone(),
            programs: Programs::default(),
            navigation: Arc::default(),
        }
    }

    /// Returns the document with other layers on.
    #[must_use]
    pub fn with_layers(&self, layers: LayerState) -> Self {
        Self {
            layers,
            ..self.clone()
        }
    }

    /// Returns the document configured for magnification `zoom` (`1.0` = `100%`) when evaluating
    /// optional-content `/Usage` `/Zoom` rules.
    #[must_use]
    pub fn with_zoom(&self, zoom: f32) -> Self {
        let mut layers = self.layers.clone();
        layers.set_zoom(Some(zoom));
        self.with_layers(layers)
    }

    /// Returns the document configured with `audience` (zoom, reader BCP 47 languages, and user)
    /// when evaluating optional-content `/Usage` rules.
    #[must_use]
    pub fn with_audience(&self, audience: LayerAudience) -> Self {
        let mut layers = self.layers.clone();
        layers.set_audience(audience);
        self.with_layers(layers)
    }

    /// Returns the document with a maker of appearances for annotations that lack one.
    #[must_use]
    pub fn with_appearance_builder(&self, builder: Arc<dyn AppearanceBuilder>) -> Self {
        Self {
            appearances: Some(builder),
            ..self.clone()
        }
    }

    /// Returns the file behind the document.
    #[must_use]
    pub const fn file(&self) -> &File {
        self.loader.file()
    }

    /// Returns the loader of fonts, images, and other resources.
    #[must_use]
    pub const fn loader(&self) -> &Loader {
        &self.loader
    }

    /// Returns which layers are on.
    #[must_use]
    pub const fn layers(&self) -> &LayerState {
        &self.layers
    }

    /// Returns the PDF version, from the header or the catalog, whichever is newer.
    #[must_use]
    pub fn version(&self) -> PdfVersion {
        self.file().version()
    }

    /// Returns the number of pages.
    #[must_use]
    pub fn page_count(&self) -> usize {
        self.file().page_count()
    }

    /// Returns the display list of a page, counted from 0, or `None` if it cannot be drawn.
    ///
    /// [`PagedDocument::display_list`] offers more choices and tells what went wrong.
    #[must_use]
    pub fn build_display_list(&self, page_index: usize) -> Option<DisplayList> {
        self.draw(page_index, &PageOptions::default()).ok()
    }

    /// Returns how a page appears in a presentation.
    ///
    /// # Errors
    ///
    /// Returns [`PageError`] when there is no such page.
    pub fn presentation(&self, page: usize) -> Result<Presentation, PageError> {
        let page = self.file().page(page).map_err(page_error)?;
        Ok(Presentation::read(self.file(), &page))
    }

    /// Reads an action dictionary and the actions chained to it, in the order to run them.
    #[must_use]
    pub fn actions(&self, action: &Object) -> Vec<Action> {
        self.navigator().actions(self.file(), action)
    }

    /// Finds the place that a destination in the file means: an array, or a name for one.
    #[must_use]
    pub fn destination(&self, destination: &Object) -> Option<Destination> {
        self.navigator().destination(self.file(), destination)
    }

    /// Returns which parts of a page look different in `newer`, another snapshot of this file.
    ///
    /// Both documents should show the same layers.
    ///
    /// # Errors
    ///
    /// Returns [`PageError`] if either page cannot be drawn.
    pub fn page_change(
        &self,
        newer: &Self,
        page: usize,
        options: &PageOptions,
    ) -> Result<PageChange, PageError> {
        diff::page_change(self, newer, page, options)
    }

    fn navigator(&self) -> &Navigator {
        self.navigation
            .navigator
            .get_or_init(|| Navigator::new(self.file()))
    }

    fn draw(&self, index: usize, options: &PageOptions) -> Result<DisplayList, PageError> {
        let file = self.file();
        options.cancel.check()?;
        let page = file.page(index).map_err(page_error)?;
        let geometry = page.geometry(file);
        let to_page = geometry.to_page();
        let bounds = geometry.bounds();
        let resources = page_resources(file, &page).map_err(page_error)?;
        let content = if options.parts == PageParts::Annotations {
            Vec::new()
        } else {
            page_content(file, &page).map_err(page_error)?
        };

        let layers = self.layers.for_usage(file, options.usage);
        let mut interpreter = Interpreter::new(
            &self.loader,
            &self.programs,
            layers,
            &options.cancel,
            bounds,
        );
        let defaults = self.loader.page_color_spaces(page.dict(), &resources);
        if defaults != DefaultColorSpaces::default() {
            interpreter.set_defaults(defaults);
        }
        if options.parts != PageParts::Annotations {
            let start = interpreter.events.len();
            let mut frame = Frame::new(GraphicsState::new(to_page), Arc::clone(&resources));
            frame.struct_parents = file.get(page.dict(), "StructParents").as_int();
            interpreter.run_page(&content, frame);
            blend_page(&mut interpreter, start, &page, &resources, bounds);
        }
        if options.parts != PageParts::Contents {
            let builder = self.appearances.as_deref();
            interpreter.draw_annotations(&page, to_page, &resources, options.usage, builder);
        }
        if interpreter.stopped == Some(Stop::Cancelled) {
            return Err(PageError::Cancelled);
        }
        let mut list = DisplayList::builder(bounds);
        for event in interpreter.events {
            list.push(event);
        }
        Ok(list.finish())
    }
}

/// Puts the page content into its transparency group, if that has a color space to blend in.
fn blend_page(
    interpreter: &mut Interpreter<'_>,
    start: usize,
    page: &Page,
    resources: &Dict,
    bounds: Rect,
) {
    if !interpreter.uses_transparency {
        return;
    }
    let file = interpreter.file();
    let group = file.get(page.dict(), "Group");
    let Some(group) = group
        .as_dict()
        .filter(|group| read::name(file, group, "S").is_some_and(|kind| kind == "Transparency"))
    else {
        return;
    };
    let Some(space) = interpreter.group_space(group, resources) else {
        return;
    };
    let begin = Event::BeginGroup(Arc::new(Group {
        area: bounds,
        transform: Matrix::IDENTITY,
        space: Some(space),
        isolated: true,
        knockout: file.get(group, "K").as_bool() == Some(true),
        blend_mode: BlendMode::Normal,
        alpha: 1.0,
    }));
    interpreter.events.insert(start, begin);
    interpreter.emit(Event::EndGroup);
}

/// Returns the resources of a page, which may be inherited.
pub(super) fn page_resources(file: &File, page: &Page) -> Result<Arc<Dict>, SyntaxError> {
    let resources = page.attribute("Resources");
    let resources = resources.map(|resources| file.try_resolve(resources));
    Ok(match resources.transpose()? {
        Some(Object::Dict(resources)) => resources,
        _ => Arc::default(),
    })
}

/// Returns the decoded content of a page. Its streams are joined with a line break.
pub(super) fn page_content(file: &File, page: &Page) -> Result<Vec<u8>, SyntaxError> {
    let contents = match page.dict().get("Contents") {
        Some(contents) => file.try_resolve(contents)?,
        None => return Ok(Vec::new()),
    };
    let parts = match &contents {
        Object::Array(parts) => parts.as_slice(),
        single => std::slice::from_ref(single),
    };
    let limit = file.limits().max_decoded_stream;
    let mut content = Vec::new();
    for part in parts {
        let Object::Stream(stream) = file.try_resolve(part)? else {
            file.diagnostics()
                .warn("a part of the page content is not a stream");
            continue;
        };
        let decoded = file.stream_bytes(&stream);
        if let Some(error) = decoded.error {
            file.diagnostics().warn(format!("page content: {error}"));
        }
        if content.len().saturating_add(decoded.data.len()) > limit {
            return Err(SyntaxError::LimitExceeded("page content"));
        }
        if parts.len() == 1 {
            return Ok(decoded.data);
        }
        content.extend_from_slice(&decoded.data);
        content.push(b'\n');
    }
    Ok(content)
}

impl From<File> for PdfDocument {
    fn from(file: File) -> Self {
        Self::new(file, LoaderOptions::default())
    }
}

impl PagedDocument for PdfDocument {
    fn format(&self) -> DocumentFormat {
        DocumentFormat::Pdf
    }

    fn page_count(&self, cancel: &CancelToken) -> Result<usize, PageError> {
        cancel.check()?;
        match self.file().page_index() {
            Ok(index) => Ok(index.entries.len()),
            // A linearized file states the number before all pages have arrived.
            Err(error) => match self.file().page_count() {
                0 => Err(page_error(error)),
                count => Ok(count),
            },
        }
    }

    fn page_size(&self, page: usize) -> Result<(f32, f32), PageError> {
        let page = self.file().page(page).map_err(page_error)?;
        Ok(page.geometry(self.file()).size())
    }

    fn display_list(
        &self,
        page: usize,
        options: &PageOptions,
    ) -> Result<Arc<DisplayList>, PageError> {
        self.draw(page, options).map(Arc::new)
    }

    fn links(&self, page: usize) -> Result<Vec<Link>, PageError> {
        let page = self.file().page(page).map_err(page_error)?;
        Ok(self.navigator().links(self.file(), &page))
    }

    fn outline(&self) -> Vec<OutlineItem> {
        self.navigator().outline(self.file())
    }

    fn page_label(&self, page: usize) -> Option<String> {
        let labels = self
            .navigation
            .labels
            .get_or_init(|| self.file().page_labels());
        let label = label_from(labels, page);
        (label != (page.saturating_add(1)).to_string()).then_some(label)
    }

    fn named_destination(&self, name: &str) -> Option<Destination> {
        let found = find_named_text(self.file(), name)?;
        self.destination(&found)
    }

    fn metadata(&self, key: MetadataKey) -> Option<String> {
        info::metadata(self.file(), key)
    }

    fn take_warnings(&self) -> Vec<String> {
        self.file().diagnostics().take()
    }
}

const _: () = {
    const fn assert_shared<T: Send + Sync + 'static>() {}
    assert_shared::<PdfDocument>();
};

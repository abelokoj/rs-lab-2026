//! Rewriting page content: a filter sees every operation with its graphics state, and decides
//! what becomes of it.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;

use rupdf_codec::encode_flate;
use rupdf_color::DefaultColorSpaces;
use rupdf_core::{CancelToken, Matrix, Rect};

use super::annotation::{MAX_ANNOTATIONS, fit};
use super::document::{page_content, page_resources};
use super::error::ContentError;
use super::interpret::{MAX_NESTING, MAX_STEPS, StreamKey, stream_key, transparency_group};
use super::operation::{Operation, OperationParser, PaintTarget, Properties, write_operations};
use super::read::{self, lookup};
use super::state::{ColorAccess, CurrentColor, Env, GraphicsState, StateStack};
use crate::resource::Loader;
use crate::syntax::{Dict, Edit, File, Name, ObjRef, Object, Page, Stream};

/// How often a cancelled token is noticed, in operations.
const CANCEL_INTERVAL: usize = 64;

/// Results kept for one stream that is used in different ways.
const MAX_VARIANTS: usize = 16;

/// Arrays inside color space arrays that are searched for names.
const MAX_SPACE_DEPTH: usize = 4;

const FLATE_LEVEL: u8 = 6;

/// The kind of content stream that an operation is in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum StreamKind {
    /// The content of a page.
    Page,
    /// A form `XObject`.
    Form,
    /// The cell of a tiling pattern.
    Pattern,
    /// A glyph of a Type 3 font.
    Glyph,
    /// The group that draws a soft mask.
    SoftMask,
    /// An appearance of an annotation.
    Appearance,
}

/// A category of named resources.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ResourceKind {
    /// Graphics state parameter dictionaries.
    ExtGState,
    /// Color spaces.
    ColorSpace,
    /// Patterns.
    Pattern,
    /// Shadings.
    Shading,
    /// Images and forms.
    XObject,
    /// Fonts.
    Font,
    /// Property lists of marked content.
    Properties,
}

impl ResourceKind {
    const ALL: [Self; 7] = [
        Self::ExtGState,
        Self::ColorSpace,
        Self::Pattern,
        Self::Shading,
        Self::XObject,
        Self::Font,
        Self::Properties,
    ];

    /// Returns the key of the category in a resource dictionary.
    #[must_use]
    pub const fn key(self) -> &'static str {
        match self {
            Self::ExtGState => "ExtGState",
            Self::ColorSpace => "ColorSpace",
            Self::Pattern => "Pattern",
            Self::Shading => "Shading",
            Self::XObject => "XObject",
            Self::Font => "Font",
            Self::Properties => "Properties",
        }
    }
}

/// What becomes of an operation.
#[derive(Debug, Clone, PartialEq)]
pub enum Step {
    /// It stays.
    Keep,
    /// It goes away.
    Drop,
    /// These take its place.
    Replace(Vec<Operation>),
}

/// Decides what becomes of page content.
///
/// Everything a filter leaves alone looks as before. The graphics state it is shown is always that
/// of the original content, whatever the filter did to the operations before.
pub trait ContentFilter {
    /// Decides about one operation.
    ///
    /// # Errors
    ///
    /// An error ends the rewriting and leaves the file as it was.
    fn operation(
        &mut self,
        operation: &Operation,
        context: &mut FilterContext<'_>,
    ) -> Result<Step, ContentError>;

    /// Returns whether streams of this kind are rewritten too. All are, by default.
    fn enters(&self, kind: StreamKind) -> bool {
        let _ = kind;
        true
    }

    /// Returns whether decisions depend on where on the page something is.
    ///
    /// If not, forms that are used in several places are rewritten only once.
    fn needs_position(&self) -> bool {
        true
    }

    /// Changes the operations of a whole stream, after [`ContentFilter::operation`] has seen each.
    ///
    /// # Errors
    ///
    /// An error ends the rewriting and leaves the file as it was.
    fn finish(
        &mut self,
        operations: Vec<Operation>,
        context: &mut FilterContext<'_>,
    ) -> Result<Vec<Operation>, ContentError> {
        let _ = context;
        Ok(operations)
    }

    /// Changes the dictionary of a page, form, or other stream that was rewritten.
    ///
    /// # Errors
    ///
    /// An error ends the rewriting and leaves the file as it was.
    fn dictionary(
        &mut self,
        dict: &mut Dict,
        context: &mut FilterContext<'_>,
    ) -> Result<(), ContentError> {
        let _ = (dict, context);
        Ok(())
    }
}

/// Where an operation is, and what a filter may add to the file.
pub struct FilterContext<'a> {
    loader: &'a Loader,
    cancel: &'a CancelToken,
    edit: &'a mut Edit,
    converted: &'a mut HashMap<(ObjRef, u64), Object>,
    frame: &'a Frame,
    names: &'a mut Names,
}

impl<'a> FilterContext<'a> {
    /// Returns the kind of the current stream.
    #[must_use]
    pub const fn kind(&self) -> StreamKind {
        self.frame.kind
    }

    /// Returns how many streams this one is inside of: 0 for the content of a page.
    ///
    /// A nested stream is rewritten between two operations of the stream that draws it.
    #[must_use]
    pub const fn depth(&self) -> usize {
        self.frame.depth
    }

    /// Returns the graphics state before the operation.
    ///
    /// Its matrix leads to page space, except in glyphs, where it leads to em space.
    #[must_use]
    pub const fn state(&self) -> &'a GraphicsState {
        &self.frame.states.current
    }

    /// Returns the graphics state after an operation that only sets something or shows text.
    #[must_use]
    pub fn state_after(&self, operation: &Operation) -> GraphicsState {
        let env = Env {
            loader: self.loader,
            resources: &self.names.resources,
            colors: self.frame.colors,
            base: self.frame.base,
        };
        let mut state = self.state().clone();
        state.apply(operation, &env);
        state
    }

    /// Returns whether color operators have no effect here, as in uncolored patterns.
    #[must_use]
    pub fn is_uncolored(&self) -> bool {
        self.frame.colors == ColorAccess::Locked
    }

    /// Returns the loader for the file as it was before.
    #[must_use]
    pub const fn loader(&self) -> &'a Loader {
        self.loader
    }

    /// Returns the token that says when to give up.
    #[must_use]
    pub const fn cancel_token(&self) -> &'a CancelToken {
        self.cancel
    }

    /// Returns what stands for the device color spaces here.
    #[must_use]
    pub const fn default_color_spaces(&self) -> &'a DefaultColorSpaces {
        &self.frame.defaults
    }

    /// Returns the resources of the original stream.
    #[must_use]
    pub fn resources(&self) -> Arc<Dict> {
        Arc::clone(&self.names.resources)
    }

    /// Returns a named resource as the original stream lists it, which is usually a reference.
    #[must_use]
    pub fn resource(&self, kind: ResourceKind, name: &Name) -> Option<Object> {
        lookup(self.loader.file(), &self.names.resources, kind.key(), name)
    }

    /// Adds an object to the file.
    pub fn add_object(&mut self, object: impl Into<Object>) -> Object {
        self.edit.add(object).into()
    }

    /// Adds a resource to the stream and returns its new name. Streams have to be added to the
    /// file first. The filter does not see the content of what it adds; see
    /// [`FilterContext::add_form`].
    pub fn add_resource(&mut self, kind: ResourceKind, object: Object) -> Name {
        self.names.add(self.loader.file(), kind, object)
    }

    /// Adds a form and returns its name, which is the same each time for clones of one `Arc`.
    ///
    /// Unlike other resources, the form is rewritten like the forms of the original stream.
    pub fn add_form(&mut self, form: Arc<Stream>) -> Name {
        self.names.add_form(self.loader.file(), form)
    }

    /// Returns what `make` turns `source` into, as an object of the file. If `source` is a
    /// reference, `make` is only called for the first use in all pages.
    ///
    /// `variant` tells apart different results for the same object.
    ///
    /// # Errors
    ///
    /// Returns the error of `make`.
    pub fn replace_once(
        &mut self,
        source: &Object,
        variant: u64,
        make: impl FnOnce(&mut Self) -> Result<Object, ContentError>,
    ) -> Result<Object, ContentError> {
        let key = source.as_reference().map(|id| (id, variant));
        if let Some(known) = key.and_then(|key| self.converted.get(&key)) {
            return Ok(known.clone());
        }
        let made = match make(self)? {
            Object::Reference(id) => Object::Reference(id),
            object => self.add_object(object),
        };
        if let Some(key) = key {
            self.converted.insert(key, made.clone());
        }
        Ok(made)
    }
}

/// Passes the content of pages through a filter.
///
/// Forms, patterns, Type 3 fonts, soft masks, and annotation appearances are rewritten along with
/// the page that uses them, as far as the filter [enters](ContentFilter::enters) them. Objects
/// that change are written anew, so other pages that share them stay as they are. Resources that
/// the content does not use are dropped.
///
/// `loader` may belong to any snapshot of the file in `edit`; pages are counted from 0.
///
/// # Errors
///
/// Fails if a page does not exist, a limit is reached, the filter fails, or `cancel` is
/// cancelled. `edit` is then as it was before.
///
/// # Examples
///
/// ```no_run
/// use rupdf_core::CancelToken;
/// use rupdf_pdf::PdfDocument;
/// use rupdf_pdf::content::{Sanitizer, rewrite_pages};
/// use rupdf_pdf::syntax::Edit;
///
/// # fn clean(document: &PdfDocument) -> Result<PdfDocument, Box<dyn std::error::Error>> {
/// let mut edit = Edit::new(document.file());
/// let cancel = CancelToken::default();
/// rewrite_pages(&mut edit, document.loader(), &[0], &mut Sanitizer::new(), &cancel)?;
/// Ok(document.with_file(edit.commit()))
/// # }
/// ```
pub fn rewrite_pages(
    edit: &mut Edit,
    loader: &Loader,
    pages: &[usize],
    filter: &mut dyn ContentFilter,
    cancel: &CancelToken,
) -> Result<(), ContentError> {
    let loader = loader.with_file(edit.file().clone());
    let mut work = edit.clone();
    {
        let mut rewriter = Rewriter::new(&loader, &mut work, filter, cancel, Mode::Rewrite);
        for page in pages {
            rewriter.page(*page)?;
        }
    }
    *edit = work;
    Ok(())
}

/// Shows the content of a page to a filter without changing anything.
pub(crate) fn inspect_page(
    loader: &Loader,
    page: usize,
    filter: &mut dyn ContentFilter,
    cancel: &CancelToken,
) -> Result<(), ContentError> {
    let mut edit = Edit::new(loader.file());
    Rewriter::new(loader, &mut edit, filter, cancel, Mode::Inspect).page(page)
}

/// Whether the results are used.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    Rewrite,
    Inspect,
}

/// The state of one stream while it is rewritten.
struct Frame {
    kind: StreamKind,
    states: StateStack,
    colors: ColorAccess,
    /// Maps the initial space of the stream to page space.
    base: Matrix,
    defaults: DefaultColorSpaces,
    /// Streams around this one.
    depth: usize,
}

impl Frame {
    fn new(
        kind: StreamKind,
        state: GraphicsState,
        colors: ColorAccess,
        defaults: DefaultColorSpaces,
        depth: usize,
    ) -> Self {
        Self {
            kind,
            depth,
            base: state.ctm,
            states: StateStack::new(state),
            colors,
            defaults,
        }
    }

    const fn state(&self) -> &GraphicsState {
        &self.states.current
    }

    /// Carries out an operation of the original content.
    fn advance(&mut self, operation: &Operation, loader: &Loader, resources: &Arc<Dict>) {
        match operation {
            Operation::Save => self.states.save(),
            Operation::Restore => {
                self.states.restore();
            }
            Operation::GlyphShape { .. } => self.colors = ColorAccess::Locked,
            _ => {
                let env = Env {
                    loader,
                    resources,
                    colors: self.colors,
                    base: self.base,
                };
                self.states.current.apply(operation, &env);
            }
        }
    }
}

type ResourceId = (ResourceKind, Name);

/// The named resources of a stream, before and after.
#[derive(Default)]
struct Names {
    /// The original resources.
    resources: Arc<Dict>,
    /// Objects under names that are new, or that stood for something else before.
    objects: BTreeMap<ResourceId, Object>,
    /// Names given out by [`Names::add`].
    added: HashSet<ResourceId>,
    /// Forms of the filter that are still to be rewritten.
    forms: HashMap<Name, Arc<Stream>>,
    /// What each original name turned into, and under which name.
    variants: HashMap<ResourceId, Vec<(Object, Name)>>,
    used: HashSet<ResourceId>,
    /// Whether something else depends on the resources, so that all must stay.
    keeps_all: bool,
    count: usize,
}

impl Names {
    fn new(resources: Arc<Dict>) -> Self {
        Self {
            resources,
            ..Self::default()
        }
    }

    /// Returns a name that is not in use.
    fn fresh(&mut self, file: &File, kind: ResourceKind) -> Name {
        loop {
            self.count += 1;
            let name = Name::new(format!("Ru{}", self.count));
            let id = (kind, name.clone());
            let is_free = !self.objects.contains_key(&id)
                && !self.forms.contains_key(&name)
                && lookup(file, &self.resources, kind.key(), &name).is_none();
            if is_free {
                return name;
            }
        }
    }

    fn add(&mut self, file: &File, kind: ResourceKind, object: Object) -> Name {
        let known = self
            .objects
            .iter()
            .find(|(id, known)| id.0 == kind && **known == object && self.added.contains(*id));
        if let Some((id, _)) = known {
            return id.1.clone();
        }
        let name = self.fresh(file, kind);
        self.added.insert((kind, name.clone()));
        self.objects.insert((kind, name.clone()), object);
        name
    }

    fn add_form(&mut self, file: &File, form: Arc<Stream>) -> Name {
        let known = self
            .forms
            .iter()
            .find(|(_, known)| Arc::ptr_eq(known, &form));
        if let Some((name, _)) = known {
            return name.clone();
        }
        let name = self.fresh(file, ResourceKind::XObject);
        self.forms.insert(name.clone(), form);
        name
    }

    /// Returns the name for `object`, which `name` turned into. The first one takes over the
    /// original name.
    fn assign(&mut self, file: &File, kind: ResourceKind, name: &Name, object: Object) -> Name {
        let id = (kind, name.clone());
        let variants = self.variants.get(&id).map_or(&[][..], Vec::as_slice);
        if let Some((_, known)) = variants.iter().find(|(known, _)| *known == object) {
            return known.clone();
        }
        let chosen = if variants.is_empty() {
            name.clone()
        } else {
            self.fresh(file, kind)
        };
        self.objects.insert((kind, chosen.clone()), object.clone());
        let variants = self.variants.entry(id).or_default();
        variants.push((object, chosen.clone()));
        chosen
    }

    /// Notes the resources that an operation of the new content uses.
    fn note(&mut self, file: &File, operation: &Operation) {
        let (kind, name) = match operation {
            Operation::ExtGState(name) => (ResourceKind::ExtGState, name),
            Operation::ColorSpace(_, name) => (ResourceKind::ColorSpace, name),
            Operation::Color {
                pattern: Some(name),
                ..
            } => (ResourceKind::Pattern, name),
            Operation::Shading(name) => (ResourceKind::Shading, name),
            Operation::XObject(name) => (ResourceKind::XObject, name),
            Operation::Font { name, .. } => (ResourceKind::Font, name),
            Operation::MarkPoint {
                properties: Some(Properties::Named(name)),
                ..
            }
            | Operation::BeginMarked {
                properties: Some(Properties::Named(name)),
                ..
            } => (ResourceKind::Properties, name),
            Operation::InlineImage(image) => {
                self.note_spaces(file, &image.dict);
                return;
            }
            _ => return,
        };
        let id = (kind, name.clone());
        if self.used.contains(&id) {
            return;
        }
        if matches!(
            kind,
            ResourceKind::Pattern | ResourceKind::Shading | ResourceKind::XObject
        ) {
            let object = match self.objects.get(&id) {
                Some(object) => Some(object.clone()),
                None => lookup(file, &self.resources, kind.key(), name),
            };
            // Objects added by the filter are not in `file`, and use no names.
            let object = object.map(|object| file.resolve(&object));
            if let Some(dict) = object.as_ref().and_then(Object::as_dict) {
                self.note_spaces(file, dict);
                let shading = file.get(dict, "Shading");
                if let Some(shading) = shading.as_dict() {
                    self.note_spaces(file, shading);
                }
            }
        }
        self.used.insert(id);
    }

    /// Images, shadings, and transparency groups may use the color spaces of the stream by name.
    fn note_spaces(&mut self, file: &File, dict: &Dict) {
        for key in ["ColorSpace", "CS"] {
            self.note_space(file, &file.get(dict, key), 0);
        }
        let group = file.get(dict, "Group");
        if let Some(group) = group.as_dict() {
            self.note_space(file, &file.get(group, "CS"), 0);
        }
    }

    fn note_space(&mut self, file: &File, space: &Object, depth: usize) {
        match space {
            Object::Name(name) => {
                let id = (ResourceKind::ColorSpace, name.clone());
                if self.objects.contains_key(&id)
                    || lookup(file, &self.resources, ResourceKind::ColorSpace.key(), name).is_some()
                {
                    self.used.insert(id);
                }
            }
            Object::Array(items) if depth < MAX_SPACE_DEPTH => {
                // The family, the space below it, and more that never is a color space.
                for item in items.iter().take(3) {
                    self.note_space(file, &file.resolve(item), depth + 1);
                }
            }
            _ => {}
        }
    }

    /// Returns whether a listed resource has to stay.
    fn stays(&self, id: &ResourceId) -> bool {
        const DEFAULTS: [&str; 3] = ["DefaultGray", "DefaultRGB", "DefaultCMYK"];
        self.keeps_all
            || self.used.contains(id)
            || (id.0 == ResourceKind::ColorSpace && DEFAULTS.iter().any(|name| id.1 == *name))
    }

    /// Returns the resources of the new content.
    fn dict(&self, file: &File) -> Dict {
        let mut out = Dict::new();
        let mut listed_names = HashSet::new();
        for (key, value) in self.resources.iter() {
            let Some(kind) = ResourceKind::ALL
                .into_iter()
                .find(|kind| *key == kind.key())
            else {
                out.insert(key.clone(), value.clone());
                continue;
            };
            let listed = file.resolve(value);
            let Some(listed) = listed.as_dict() else {
                continue;
            };
            let mut kept = Dict::new();
            for (name, object) in listed.iter() {
                let id = (kind, name.clone());
                if self.stays(&id) {
                    let object = self.objects.get(&id).unwrap_or(object);
                    kept.insert(name.clone(), object.clone());
                }
                listed_names.insert(id);
            }
            if kept == *listed {
                // It may be shared with other pages.
                out.insert(key.clone(), value.clone());
            } else if !kept.is_empty() {
                out.set(kind.key(), kept);
            }
        }
        let mut new: BTreeMap<ResourceKind, Dict> = BTreeMap::new();
        for (id, object) in &self.objects {
            if self.used.contains(id) && !listed_names.contains(id) {
                let names = new.entry(id.0).or_default();
                names.insert(id.1.clone(), object.clone());
            }
        }
        for (kind, names) in new {
            let listed = out.get(kind.key()).map(|listed| file.resolve(listed));
            let mut merged = listed
                .as_ref()
                .and_then(Object::as_dict)
                .cloned()
                .unwrap_or_default();
            for (name, object) in names.iter() {
                merged.insert(name.clone(), object.clone());
            }
            out.set(kind.key(), merged);
        }
        out
    }
}

/// What the parts of the rewriting share.
struct Work<'a> {
    loader: &'a Loader,
    edit: &'a mut Edit,
    cancel: &'a CancelToken,
    converted: HashMap<(ObjRef, u64), Object>,
}

impl Work<'_> {
    fn context<'c>(&'c mut self, frame: &'c Frame, names: &'c mut Names) -> FilterContext<'c> {
        FilterContext {
            loader: self.loader,
            cancel: self.cancel,
            edit: self.edit,
            converted: &mut self.converted,
            frame,
            names,
        }
    }
}

/// A stream that is about to be rewritten, and how it is used.
struct Source<'s> {
    /// The stream as it is listed, usually a reference.
    listed: &'s Object,
    stream: &'s Arc<Stream>,
    kind: StreamKind,
    state: GraphicsState,
    colors: ColorAccess,
    /// Resources for a stream that has none.
    resources: &'s Arc<Dict>,
    defaults: &'s DefaultColorSpaces,
}

/// A stream that was rewritten.
struct Known {
    kind: StreamKind,
    state: GraphicsState,
    colors: ColorAccess,
    /// The resources it depends on, if it has none of its own.
    resources: Option<Arc<Dict>>,
    defaults: DefaultColorSpaces,
    object: Object,
    /// The new stream, if it differs from the old one.
    written: Option<Stream>,
    /// Keeps the address in the key from being used again.
    _source: Arc<Stream>,
}

/// Identifies a font and the resources it depends on. A font that is not an object of the file is
/// known by its address.
type FontKey = (Option<ObjRef>, usize, usize);

struct Rewriter<'a> {
    work: Work<'a>,
    filter: &'a mut dyn ContentFilter,
    mode: Mode,
    needs_position: bool,
    /// The streams being rewritten, outermost first.
    active: Vec<StreamKey>,
    known: HashMap<StreamKey, Vec<Known>>,
    /// New fonts, with the objects whose addresses are in the keys.
    fonts: HashMap<FontKey, (Object, Arc<Dict>, Arc<Dict>)>,
    steps: usize,
}

impl<'a> Rewriter<'a> {
    fn new(
        loader: &'a Loader,
        edit: &'a mut Edit,
        filter: &'a mut dyn ContentFilter,
        cancel: &'a CancelToken,
        mode: Mode,
    ) -> Self {
        Self {
            needs_position: filter.needs_position(),
            work: Work {
                loader,
                edit,
                cancel,
                converted: HashMap::new(),
            },
            filter,
            mode,
            active: Vec::new(),
            known: HashMap::new(),
            fonts: HashMap::new(),
            steps: 0,
        }
    }

    const fn file(&self) -> &'a File {
        self.work.loader.file()
    }

    fn warn(&self, message: impl Into<String>) {
        self.work.loader.diagnostics().warn(message);
    }

    fn page(&mut self, index: usize) -> Result<(), ContentError> {
        self.work.cancel.check()?;
        let file = self.file();
        let page = file.page(index)?;
        let to_page = page.geometry(file).to_page();
        let resources = page_resources(file, &page)?;
        let defaults = self.work.loader.page_color_spaces(page.dict(), &resources);
        let mut frame = Frame::new(
            StreamKind::Page,
            GraphicsState::new(to_page),
            ColorAccess::Free,
            defaults,
            0,
        );
        let mut names = Names::new(Arc::clone(&resources));
        let mut dict = page.dict().clone();
        self.appearances(&page, &mut dict, &frame, &mut names)?;

        let operations = self.parse(&page_content(file, &page)?);
        let written = self.content(&operations, &mut frame, &mut names)?;
        if self.mode == Mode::Inspect {
            return Ok(());
        }
        let mut context = self.work.context(&frame, &mut names);
        self.filter.dictionary(&mut dict, &mut context)?;
        names.note_spaces(file, &dict);
        if written != operations {
            let content = self.work.edit.add(encode(Dict::new(), &written));
            dict.set("Contents", content);
        }
        let kept = names.dict(file);
        if kept != *resources {
            dict.set("Resources", kept);
        }
        if dict != *page.dict() {
            let Some(id) = page.id() else {
                return Err(ContentError::Unsupported(
                    "changing a page that is stored inside the page tree",
                ));
            };
            self.work.edit.set(id, dict);
        }
        Ok(())
    }

    fn parse(&self, content: &[u8]) -> Vec<Operation> {
        let max_depth = self.work.loader.limits().max_depth;
        // One more than may be carried out, so that a longer stream ends in an error.
        let left = MAX_STEPS.saturating_sub(self.steps) + 1;
        OperationParser::new(content, max_depth)
            .take(left)
            .collect()
    }

    fn parse_stream(&self, stream: &Stream) -> Vec<Operation> {
        let decoded = self.file().stream_bytes(stream);
        if let Some(error) = decoded.error {
            self.warn(format!("content of a form: {error}"));
        }
        self.parse(&decoded.data)
    }

    /// Passes the operations of one stream through the filter.
    fn content(
        &mut self,
        operations: &[Operation],
        frame: &mut Frame,
        names: &mut Names,
    ) -> Result<Vec<Operation>, ContentError> {
        let loader = self.work.loader;
        let resources = Arc::clone(&names.resources);
        let mut out = Vec::new();
        for operation in operations {
            self.steps += 1;
            if self.steps > MAX_STEPS {
                return Err(ContentError::LimitExceeded("operations of the content"));
            }
            if self.steps.is_multiple_of(CANCEL_INTERVAL) {
                self.work.cancel.check()?;
            }
            let mut context = self.work.context(frame, names);
            match self.filter.operation(operation, &mut context)? {
                Step::Keep => self.place(operation.clone(), frame, names, &mut out)?,
                Step::Drop => {}
                Step::Replace(replacements) => {
                    for replacement in replacements {
                        self.place(replacement, frame, names, &mut out)?;
                    }
                }
            }
            frame.advance(operation, loader, &resources);
        }
        let mut context = self.work.context(frame, names);
        let out = self.filter.finish(out, &mut context)?;
        for operation in &out {
            names.note(loader.file(), operation);
        }
        Ok(out)
    }

    /// Adds an operation to the new content, after rewriting what it draws.
    fn place(
        &mut self,
        operation: Operation,
        frame: &Frame,
        names: &mut Names,
        out: &mut Vec<Operation>,
    ) -> Result<(), ContentError> {
        let name = match &operation {
            Operation::XObject(name) => self.place_object(name, frame, names)?,
            Operation::ExtGState(name) => Some(self.place_settings(name, frame, names)?),
            Operation::Font { name, .. } => Some(self.place_font(name, frame, names)?),
            Operation::Color {
                target,
                components,
                pattern: Some(name),
            } => self.place_pattern(name, *target, components, frame, names)?,
            _ => {
                out.push(operation);
                return Ok(());
            }
        };
        // Nothing is drawn by a stream inside itself, so nothing is lost without it.
        if let Some(name) = name {
            out.push(renamed(operation, name));
        }
        Ok(())
    }

    /// Returns the new name of a form, or `None` if it would contain itself.
    fn place_object(
        &mut self,
        name: &Name,
        frame: &Frame,
        names: &mut Names,
    ) -> Result<Option<Name>, ContentError> {
        const KIND: ResourceKind = ResourceKind::XObject;
        let file = self.file();
        let unchanged = Ok(Some(name.clone()));
        let (listed, stream) = if let Some(form) = names.forms.get(name) {
            (Object::Stream(Arc::clone(form)), Arc::clone(form))
        } else {
            let listed = if names.added.contains(&(KIND, name.clone())) {
                None
            } else {
                lookup(file, &names.resources, KIND.key(), name)
            };
            let Some(listed) = listed else {
                return unchanged;
            };
            match file.resolve(&listed) {
                Object::Stream(stream) => (listed, stream),
                _ => return unchanged,
            }
        };
        let subtype = read::name(file, &stream.dict, "Subtype");
        if subtype.is_some_and(|kind| kind == "Image" || kind == "PS") {
            return unchanged;
        }
        let object = if self.filter.enters(StreamKind::Form) {
            let mut state = frame.state().clone();
            if let Some(matrix) = read::matrix(file, &stream.dict, "Matrix") {
                state.ctm = matrix.concat(state.ctm);
            }
            if transparency_group(file, &stream).is_some() {
                state.reset_transparency();
            }
            let source = Source {
                listed: &listed,
                stream: &stream,
                kind: StreamKind::Form,
                state,
                colors: frame.colors,
                resources: &names.resources,
                defaults: &frame.defaults,
            };
            let Some(object) = self.stream(source)? else {
                return Ok(None);
            };
            object
        } else {
            names.keeps_all |= !has_resources(file, &stream.dict);
            match listed {
                Object::Stream(form) => self.work.edit.add(Object::Stream(form)).into(),
                listed => listed,
            }
        };
        Ok(Some(names.assign(file, KIND, name, object)))
    }

    /// Returns the new name of a tiling pattern, or `None` if it would contain itself.
    fn place_pattern(
        &mut self,
        name: &Name,
        target: PaintTarget,
        components: &Arc<[f32]>,
        frame: &Frame,
        names: &mut Names,
    ) -> Result<Option<Name>, ContentError> {
        const KIND: ResourceKind = ResourceKind::Pattern;
        let file = self.file();
        let unchanged = Ok(Some(name.clone()));
        if names.added.contains(&(KIND, name.clone())) {
            return unchanged;
        }
        let Some(listed) = lookup(file, &names.resources, KIND.key(), name) else {
            return unchanged;
        };
        let Object::Stream(cell) = file.resolve(&listed) else {
            return unchanged;
        };
        if !self.filter.enters(StreamKind::Pattern) {
            names.keeps_all |= !has_resources(file, &cell.dict);
            return unchanged;
        }
        let matrix = read::matrix(file, &cell.dict, "Matrix").unwrap_or_default();
        let mut state = GraphicsState::new(matrix.concat(frame.base));
        let mut colors = ColorAccess::Free;
        if matches!(file.get(&cell.dict, "PaintType"), Object::Int(2)) {
            colors = ColorAccess::Locked;
            if let Some(space) = frame.state().color(target).color_space() {
                let color = CurrentColor::new(space.clone(), Arc::clone(components));
                state.fill = color.clone();
                state.stroke = color;
            }
        }
        let source = Source {
            listed: &listed,
            stream: &cell,
            kind: StreamKind::Pattern,
            state,
            colors,
            resources: &names.resources,
            defaults: &frame.defaults,
        };
        let object = self.stream(source)?;
        Ok(object.map(|object| names.assign(file, KIND, name, object)))
    }

    /// Returns the new name of a graphics state dictionary, which may refer to a mask and a font.
    fn place_settings(
        &mut self,
        name: &Name,
        frame: &Frame,
        names: &mut Names,
    ) -> Result<Name, ContentError> {
        const KIND: ResourceKind = ResourceKind::ExtGState;
        let file = self.file();
        if names.added.contains(&(KIND, name.clone())) {
            return Ok(name.clone());
        }
        let Some(listed) = lookup(file, &names.resources, KIND.key(), name) else {
            return Ok(name.clone());
        };
        let Object::Dict(dict) = file.resolve(&listed) else {
            return Ok(name.clone());
        };
        let mut new = Dict::clone(&dict);
        if let Object::Dict(mask) = file.get(&dict, "SMask")
            && let Some(group) = mask.get("G")
            && let Object::Stream(stream) = file.resolve(group)
        {
            if self.filter.enters(StreamKind::SoftMask) {
                let matrix = read::matrix(file, &stream.dict, "Matrix").unwrap_or_default();
                let source = Source {
                    listed: group,
                    stream: &stream,
                    kind: StreamKind::SoftMask,
                    state: GraphicsState::new(matrix.concat(frame.state().ctm)),
                    colors: ColorAccess::Free,
                    resources: &names.resources,
                    defaults: &frame.defaults,
                };
                // A mask inside itself has no effect, and stays.
                let object = self.stream(source)?;
                if let Some(object) = object.filter(|object| object != group) {
                    let mut mask = Dict::clone(&mask);
                    mask.set("G", object);
                    new.set("SMask", mask);
                }
            } else {
                names.keeps_all |= !has_resources(file, &stream.dict);
            }
        }
        if let Object::Array(font) = file.get(&dict, "Font")
            && let [font, size] = &font[..]
        {
            let object = self.font(font, frame, names)?;
            if object != *font {
                new.set("Font", vec![object, size.clone()]);
            }
        }
        let object = if new == *dict { listed } else { new.into() };
        Ok(names.assign(file, KIND, name, object))
    }

    fn place_font(
        &mut self,
        name: &Name,
        frame: &Frame,
        names: &mut Names,
    ) -> Result<Name, ContentError> {
        const KIND: ResourceKind = ResourceKind::Font;
        let file = self.file();
        if names.added.contains(&(KIND, name.clone())) {
            return Ok(name.clone());
        }
        let Some(listed) = lookup(file, &names.resources, KIND.key(), name) else {
            return Ok(name.clone());
        };
        let object = self.font(&listed, frame, names)?;
        Ok(names.assign(file, KIND, name, object))
    }

    /// Rewrites the glyphs of a Type 3 font. Returns the font to use, which is `listed` if nothing
    /// changed.
    fn font(
        &mut self,
        listed: &Object,
        frame: &Frame,
        names: &mut Names,
    ) -> Result<Object, ContentError> {
        let file = self.file();
        let Object::Dict(font) = file.resolve(listed) else {
            return Ok(listed.clone());
        };
        if read::name(file, &font, "Subtype").is_none_or(|kind| kind != "Type3") {
            return Ok(listed.clone());
        }
        let has_own = has_resources(file, &font);
        if !self.filter.enters(StreamKind::Glyph) {
            names.keeps_all |= !has_own;
            return Ok(listed.clone());
        }
        let resources = match file.get(&font, "Resources") {
            Object::Dict(own) => own,
            _ => Arc::clone(&names.resources),
        };
        let id = listed.as_reference();
        let address = id.map_or(Arc::as_ptr(&font) as usize, |_| 0);
        let outside = if has_own {
            0
        } else {
            Arc::as_ptr(&resources) as usize
        };
        let key = (id, address, outside);
        if let Some((known, ..)) = self.fonts.get(&key) {
            return Ok(known.clone());
        }
        // A glyph that shows text in its own font finds the original.
        let entry = (listed.clone(), Arc::clone(&font), Arc::clone(&resources));
        self.fonts.insert(key, entry);

        let Object::Dict(procedures) = file.get(&font, "CharProcs") else {
            return Ok(listed.clone());
        };
        let matrix = read::matrix(file, &font, "FontMatrix");
        let mut state = GraphicsState::new(matrix.unwrap_or(Matrix::scale(0.001, 0.001)));
        state.fill.is_inherited = true;
        state.stroke.is_inherited = true;
        let mut glyph_names = Names::new(Arc::clone(&resources));
        let mut new_procedures = Dict::clone(&procedures);
        for value in new_procedures.values_mut() {
            let Object::Stream(stream) = file.resolve(value) else {
                continue;
            };
            let key = stream_key(&stream);
            if self.active.contains(&key) || self.active.len() >= self.max_nesting() {
                continue;
            }
            let operations = self.parse_stream(&stream);
            let mut frame = Frame::new(
                StreamKind::Glyph,
                state.clone(),
                ColorAccess::Free,
                frame.defaults.clone(),
                self.active.len() + 1,
            );
            self.active.push(key);
            let written = self.content(&operations, &mut frame, &mut glyph_names);
            self.active.pop();
            let written = written?;
            if self.mode == Mode::Rewrite && written != operations {
                *value = self
                    .work
                    .edit
                    .add(encode(stream.dict.clone(), &written))
                    .into();
            }
        }
        if self.mode == Mode::Inspect {
            return Ok(listed.clone());
        }

        let kept = glyph_names.dict(file);
        let mut new = Dict::clone(&font);
        if new_procedures != *procedures {
            new.set("CharProcs", new_procedures);
        }
        if (has_own && kept != *resources) || (!has_own && !glyph_names.used.is_empty()) {
            new.set("Resources", kept);
        }
        if new == *font {
            return Ok(listed.clone());
        }
        let object = Object::from(self.work.edit.add(new));
        self.fonts.insert(key, (object.clone(), font, resources));
        Ok(object)
    }

    fn max_nesting(&self) -> usize {
        MAX_NESTING.min(self.work.loader.limits().max_depth)
    }

    /// Rewrites a stream. Returns the object that takes its place, or `None` if the stream would
    /// contain itself.
    fn stream(&mut self, source: Source<'_>) -> Result<Option<Object>, ContentError> {
        let file = self.file();
        let stream = source.stream;
        let own = match file.get(&stream.dict, "Resources") {
            Object::Dict(own) => Some(own),
            _ => None,
        };
        let mut defaults = source.defaults.clone();
        if let (Some(own), StreamKind::Form | StreamKind::Appearance) = (&own, source.kind) {
            defaults = DefaultColorSpaces {
                output_intent: defaults.output_intent,
                ..self.work.loader.default_color_spaces(own)
            };
        }
        let outside = own.is_none().then(|| Arc::clone(source.resources));
        let key = stream_key(stream);
        let known = self.known.get(&key).map_or(&[][..], Vec::as_slice);
        let known = known.iter().find(|known| {
            let same_resources = match (&known.resources, &outside) {
                (None, None) => true,
                (Some(a), Some(b)) => Arc::ptr_eq(a, b),
                _ => false,
            };
            same_resources
                && known.kind == source.kind
                && known.colors == source.colors
                && known.defaults == defaults
                && known.state.is_alike(&source.state, self.needs_position)
        });
        if let Some(known) = known {
            return Ok(Some(known.object.clone()));
        }
        if self.active.contains(&key) || self.active.len() >= self.max_nesting() {
            self.warn("a form, pattern, or mask contains itself or is nested too deeply");
            return Ok(None);
        }

        let has_own = own.is_some();
        let resources = own.unwrap_or_else(|| Arc::clone(source.resources));
        let mut names = Names::new(Arc::clone(&resources));
        let operations = self.parse_stream(stream);
        let mut frame = Frame::new(
            source.kind,
            source.state.clone(),
            source.colors,
            defaults.clone(),
            self.active.len() + 1,
        );
        self.active.push(key);
        let written = self.content(&operations, &mut frame, &mut names);
        self.active.pop();
        let written = written?;

        let mut dict = stream.dict.clone();
        let mut new = None;
        if self.mode == Mode::Rewrite {
            let mut context = self.work.context(&frame, &mut names);
            self.filter.dictionary(&mut dict, &mut context)?;
            names.note_spaces(file, &dict);
            let kept = names.dict(file);
            if (has_own && kept != *resources) || (!has_own && !names.used.is_empty()) {
                dict.set("Resources", kept);
            }
            if written != operations || dict != stream.dict {
                new = Some(encode(dict, &written));
            }
        }
        let variants = self.known.entry(key).or_default();
        let object = match &new {
            None if source.listed.as_reference().is_some() => source.listed.clone(),
            None => self
                .work
                .edit
                .add(Object::Stream(Arc::clone(stream)))
                .into(),
            Some(new) => {
                let same = variants
                    .iter()
                    .find(|known| known.written.as_ref() == Some(new));
                match same {
                    Some(same) => same.object.clone(),
                    None => self.work.edit.add(new.clone()).into(),
                }
            }
        };
        if variants.len() >= MAX_VARIANTS {
            variants.remove(0);
        }
        variants.push(Known {
            kind: source.kind,
            state: source.state,
            colors: source.colors,
            resources: outside,
            defaults,
            object: object.clone(),
            written: new,
            _source: Arc::clone(stream),
        });
        Ok(Some(object))
    }

    /// Rewrites the appearances of all annotations of a page, whether they are shown or not.
    fn appearances(
        &mut self,
        page: &Page,
        page_dict: &mut Dict,
        frame: &Frame,
        names: &mut Names,
    ) -> Result<(), ContentError> {
        let file = self.file();
        let Object::Array(annotations) = file.get(page.dict(), "Annots") else {
            return Ok(());
        };
        let mut new_annotations = Vec::clone(&annotations);
        for item in new_annotations.iter_mut().take(MAX_ANNOTATIONS) {
            let Object::Dict(annotation) = file.resolve(item) else {
                continue;
            };
            let Object::Dict(appearances) = file.get(&annotation, "AP") else {
                continue;
            };
            let rect = read::rect(file, &annotation, "Rect");
            let mut new_appearances = Dict::clone(&appearances);
            for value in new_appearances.values_mut() {
                match file.resolve(value) {
                    Object::Stream(stream) => {
                        *value = self.appearance(value, &stream, rect, frame, names)?;
                    }
                    Object::Dict(states) => {
                        let mut new_states = Dict::clone(&states);
                        for state in new_states.values_mut() {
                            if let Object::Stream(stream) = file.resolve(state) {
                                *state = self.appearance(state, &stream, rect, frame, names)?;
                            }
                        }
                        if new_states != *states {
                            *value = new_states.into();
                        }
                    }
                    _ => {}
                }
            }
            if new_appearances == *appearances {
                continue;
            }
            let mut new_annotation = Dict::clone(&annotation);
            new_annotation.set("AP", new_appearances);
            match item.as_reference() {
                Some(id) => self.work.edit.set(id, new_annotation),
                None => *item = new_annotation.into(),
            }
        }
        if new_annotations != *annotations {
            page_dict.set("Annots", new_annotations);
        }
        Ok(())
    }

    fn appearance(
        &mut self,
        listed: &Object,
        stream: &Arc<Stream>,
        rect: Option<Rect>,
        frame: &Frame,
        names: &mut Names,
    ) -> Result<Object, ContentError> {
        let file = self.file();
        if !self.filter.enters(StreamKind::Appearance) {
            names.keeps_all |= !has_resources(file, &stream.dict);
            return Ok(listed.clone());
        }
        let matrix = read::matrix(file, &stream.dict, "Matrix").unwrap_or_default();
        let fitted = rect.and_then(|rect| fit(file, stream, rect));
        let ctm = matrix.concat(fitted.unwrap_or_default()).concat(frame.base);
        let object = self.stream(Source {
            listed,
            stream,
            kind: StreamKind::Appearance,
            state: GraphicsState::new(ctm),
            colors: ColorAccess::Free,
            resources: &names.resources,
            defaults: &frame.defaults,
        })?;
        Ok(object.unwrap_or_else(|| listed.clone()))
    }
}

fn has_resources(file: &File, dict: &Dict) -> bool {
    file.get(dict, "Resources").as_dict().is_some()
}

/// Returns an operation with another resource name.
fn renamed(operation: Operation, name: Name) -> Operation {
    match operation {
        Operation::XObject(_) => Operation::XObject(name),
        Operation::ExtGState(_) => Operation::ExtGState(name),
        Operation::Font { size, .. } => Operation::Font { name, size },
        Operation::Color {
            target, components, ..
        } => Operation::Color {
            target,
            components,
            pattern: Some(name),
        },
        other => other,
    }
}

/// Makes a stream with this content. Other entries of `dict` stay.
fn encode(mut dict: Dict, operations: &[Operation]) -> Stream {
    for key in [
        "Filter",
        "DecodeParms",
        "Length",
        "DL",
        "F",
        "FFilter",
        "FDecodeParms",
    ] {
        dict.remove(key);
    }
    dict.set("Filter", Object::name("FlateDecode"));
    Stream::new(
        dict,
        encode_flate(&write_operations(operations), FLATE_LEVEL),
    )
}

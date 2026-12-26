//! Loading resources once and sharing them.

use std::cell::{Cell, RefCell};
use std::collections::{BTreeSet, HashMap};
use std::fmt;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, OnceLock};

use rupdf_color::{ColorSpace, DefaultColorSpaces};
use rupdf_core::{Cache, Diagnostics, Limits, Matrix};
use rupdf_display::{Image, Shading};
use rupdf_font::FontLibrary;
use rupdf_font::cmap::{BundledCMaps, CMap, CMapSource};

use super::ResourceError;
use super::color::{self, PaintSpace};
use super::font::{self, PdfFont};
use super::function::{self, Function};
use super::image::{self, RasterCache};
use super::shading;
use crate::syntax::{Dict, File, Name, Object, Stream};

/// Levels of resources inside one another, such as functions inside functions.
const MAX_DEPTH: usize = 16;

/// Resources loaded to build one resource. Real ones need fewer than 100.
const MAX_PARTS: usize = 10_000;

/// References followed to reach one object.
const MAX_HOPS: usize = 32;

/// Levels of filter parameters searched for references.
const MAX_FILTER_DEPTH: usize = 4;

/// Items of filter arrays searched for references; one more than the filters a stream may have.
const MAX_FILTER_ITEMS: usize = 17;

/// What a [`Loader`] needs besides the file. The default uses the bundled standard PDF fonts and
/// predefined `CMap` files.
#[derive(Clone)]
#[non_exhaustive]
pub struct LoaderOptions {
    /// Fonts for text whose own font is not embedded.
    pub fonts: Arc<FontLibrary>,
    /// Predefined `CMap` files.
    pub cmaps: Arc<dyn CMapSource + Send + Sync>,
}

impl Default for LoaderOptions {
    fn default() -> Self {
        static BUNDLED: LazyLock<Arc<FontLibrary>> =
            LazyLock::new(|| Arc::new(FontLibrary::bundled()));
        static CMAPS: LazyLock<Arc<dyn CMapSource + Send + Sync>> =
            LazyLock::new(|| Arc::new(BundledCMaps));
        Self {
            fonts: Arc::clone(&BUNDLED),
            cmaps: Arc::clone(&CMAPS),
        }
    }
}

impl fmt::Debug for LoaderOptions {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LoaderOptions")
            .field("fonts", &self.fonts)
            .finish_non_exhaustive()
    }
}

/// Turns the objects of one file into resources for drawing.
///
/// Results are kept, up to [`Limits::max_cache`], and shared by every clone. All methods may be
/// called from many threads at once.
#[derive(Clone)]
pub struct Loader {
    file: File,
    shared: Arc<Shared>,
    /// When each object changed that is not as in the original file.
    revisions: Arc<HashMap<u32, u64>>,
    output_intent: Arc<OnceLock<Option<ColorSpace>>>,
}

/// What the loaders of all snapshots of a file have in common.
struct Shared {
    options: LoaderOptions,
    entries: Cache<Key, Entry>,
    rasters: Arc<RasterCache>,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct Key {
    kind: Kind,
    id: Id,
}

/// What an object was loaded as. A damaged file may use one object in several ways.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(super) enum Kind {
    Function,
    ColorSpace,
    Profile,
    Image,
    Shading,
    Font,
    CMap,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum Id {
    /// The number of an indirect object.
    Object(u32),
    /// The address of a direct object, which its entry keeps alive.
    Direct(usize),
    /// The name of a predefined `CMap`.
    Name(Name),
}

impl Id {
    fn of(kind: Kind, object: &Object) -> Option<Self> {
        Some(match object {
            // Other names mean different things in different resources.
            Object::Name(name) if kind == Kind::CMap => Self::Name(name.clone()),
            Object::Reference(id) => Self::Object(id.number),
            Object::Array(items) => Self::Direct(Arc::as_ptr(items) as usize),
            Object::Dict(dict) => Self::Direct(Arc::as_ptr(dict) as usize),
            Object::Stream(stream) => Self::Direct(Arc::as_ptr(stream) as usize),
            _ => return None,
        })
    }
}

struct Entry {
    value: Result<Cached, ResourceError>,
    /// The objects read, with the revision each had.
    reads: Box<[(u32, u64)]>,
    /// Keeps the address in the key from being used again.
    _owner: Object,
}

#[derive(Clone)]
pub(super) enum Cached {
    Function(Arc<Function>),
    Space(PaintSpace),
    Image(Image),
    Shading(Arc<Shading>),
    Font(Arc<PdfFont>),
    CMap(Arc<CMap>),
}

/// A resource and roughly how many bytes it takes.
pub(super) type Loaded = (Cached, usize);

/// Never seen, because an entry is only found under the kind it was stored with.
pub(super) const WRONG_KIND: ResourceError = ResourceError::Invalid("cached resource");

impl Loader {
    /// Creates a loader for `file` with empty caches.
    #[must_use]
    pub fn new(file: File, options: LoaderOptions) -> Self {
        // Decoded pictures take far more room than everything else.
        let max_cache = file.limits().max_cache;
        let resources = max_cache / 4;
        Self {
            file,
            shared: Arc::new(Shared {
                options,
                entries: Cache::new(resources),
                rasters: Arc::new(Cache::new(max_cache - resources)),
            }),
            revisions: Arc::default(),
            output_intent: Arc::default(),
        }
    }

    /// Returns the file resources are read from.
    #[must_use]
    pub const fn file(&self) -> &File {
        &self.file
    }

    /// Returns a loader for another snapshot of the same document, after an edit or an undo.
    ///
    /// Resources that use no changed object stay loaded. This loader goes on working with its own
    /// snapshot. For a file with another origin, the new loader starts empty.
    #[must_use]
    pub fn with_file(&self, file: File) -> Self {
        static NEXT_REVISION: AtomicU64 = AtomicU64::new(1);
        if !Arc::ptr_eq(self.file.source(), file.source()) {
            return Self::new(file, self.shared.options.clone());
        }
        let changed = self.file.changed_between(&file);
        let revisions = if changed.is_empty() {
            Arc::clone(&self.revisions)
        } else {
            let revision = NEXT_REVISION.fetch_add(1, Ordering::Relaxed);
            let mut revisions = HashMap::clone(&self.revisions);
            revisions.extend(changed.into_iter().map(|number| (number, revision)));
            Arc::new(revisions)
        };
        Self {
            file,
            shared: Arc::clone(&self.shared),
            revisions,
            output_intent: Arc::default(),
        }
    }

    /// Returns the list that receives warnings; it is the list of the file.
    #[must_use]
    pub fn diagnostics(&self) -> &Diagnostics {
        self.file.diagnostics()
    }

    /// Returns the limits the file was opened with.
    #[must_use]
    pub fn limits(&self) -> &Limits {
        self.file.limits()
    }

    /// Returns the fonts used where a document brings none.
    #[must_use]
    pub fn fonts(&self) -> &FontLibrary {
        &self.shared.options.fonts
    }

    pub(super) fn cmaps(&self) -> &dyn CMapSource {
        &*self.shared.options.cmaps
    }

    pub(super) fn rasters(&self) -> &Arc<RasterCache> {
        &self.shared.rasters
    }

    /// Loads a function, an array of functions, or the name `Identity`.
    ///
    /// # Errors
    ///
    /// Fails if a function lacks something it cannot do without, or is too large or too deep.
    pub fn function(&self, object: &Object) -> Result<Arc<Function>, ResourceError> {
        self.with_scope(|scope| function::load(scope, object))
    }

    /// Loads a color space. Names are looked up in `resources`, then as device spaces.
    ///
    /// A `Pattern` space gives its underlying space; use [`Loader::paint_space`] to tell the two
    /// apart.
    ///
    /// # Errors
    ///
    /// Returns [`ResourceError::PatternSpace`] for `Pattern` without an underlying space, and
    /// other errors if the space is unknown or cannot be read.
    pub fn color_space(
        &self,
        object: &Object,
        resources: &Dict,
    ) -> Result<ColorSpace, ResourceError> {
        self.paint_space(object, resources)?.into_color()
    }

    /// Loads a color space as [`Loader::color_space`] does, keeping `Pattern` apart from others.
    ///
    /// # Errors
    ///
    /// Fails if the space is unknown or cannot be read.
    pub fn paint_space(
        &self,
        object: &Object,
        resources: &Dict,
    ) -> Result<PaintSpace, ResourceError> {
        self.with_scope(|scope| color::load(scope, object, resources))
    }

    /// Returns what replaces the device color spaces for content with these resources: the
    /// `DefaultGray`, `DefaultRGB`, and `DefaultCMYK` spaces and the document's output intent.
    ///
    /// Pages may have an output intent of their own, which only their dictionary tells; see
    /// [`Loader::page_color_spaces`].
    #[must_use]
    pub fn default_color_spaces(&self, resources: &Dict) -> DefaultColorSpaces {
        self.with_scope(|scope| DefaultColorSpaces {
            output_intent: self.document_intent(scope),
            ..color::defaults(scope, resources)
        })
    }

    /// As [`Loader::default_color_spaces`], but the output intent of `page`, a page dictionary,
    /// comes before that of the document.
    #[must_use]
    pub fn page_color_spaces(&self, page: &Dict, resources: &Dict) -> DefaultColorSpaces {
        self.with_scope(|scope| DefaultColorSpaces {
            output_intent: color::output_intent(scope, page)
                .or_else(|| self.document_intent(scope)),
            ..color::defaults(scope, resources)
        })
    }

    fn document_intent(&self, scope: &Scope<'_>) -> Option<ColorSpace> {
        if let Some(known) = self.output_intent.get() {
            return known.clone();
        }
        // Loaded outside the lock, because a waiting thread pool could need the lock itself.
        let intent = color::output_intent(scope, &self.file.root());
        self.output_intent.get_or_init(|| intent).clone()
    }

    /// Loads an image with its masks. The samples are decoded later, when they are needed.
    ///
    /// `stream` is an image `XObject`, or an inline image as a stream whose abbreviated keys and
    /// filter names were expanded.
    ///
    /// # Errors
    ///
    /// Fails if the image has no size, or its data is of an unknown kind.
    pub fn image(&self, stream: &Arc<Stream>, resources: &Dict) -> Result<Image, ResourceError> {
        self.with_scope(|scope| image::load(scope, stream, resources))
    }

    /// Loads a shading from its dictionary or stream.
    ///
    /// The background only applies when the shading is used as a pattern, not to the `sh` operator.
    ///
    /// # Errors
    ///
    /// Fails if the type is unknown or a required entry is missing.
    pub fn shading(
        &self,
        object: &Object,
        resources: &Dict,
    ) -> Result<Arc<Shading>, ResourceError> {
        self.with_scope(|scope| shading::load(scope, object, resources))
    }

    /// Loads a font from its dictionary, or a reference to it.
    ///
    /// A font that is not embedded, or is damaged, gets a substitute.
    ///
    /// # Errors
    ///
    /// Fails if `object` is not a dictionary, or a composite font has no descendant.
    pub fn font(&self, object: &Object) -> Result<Arc<PdfFont>, ResourceError> {
        self.with_scope(|scope| font::load(scope, object))
    }

    fn with_scope<T>(&self, work: impl FnOnce(&Scope<'_>) -> T) -> T {
        let budget = Cell::new(MAX_PARTS);
        work(&Scope {
            loader: self,
            budget: &budget,
            depth: 0,
            reads: RefCell::default(),
            is_local: Cell::new(false),
        })
    }

    fn revision(&self, number: u32) -> u64 {
        self.revisions.get(&number).copied().unwrap_or(0)
    }

    fn is_current(&self, entry: &Entry) -> bool {
        entry
            .reads
            .iter()
            .all(|&(number, revision)| self.revision(number) == revision)
    }

    fn cached(&self, key: &Key) -> Option<Arc<Entry>> {
        let entry = self.shared.entries.get(key)?;
        if self.is_current(&entry) {
            return Some(entry);
        }
        // Makes room for the value of this snapshot.
        self.shared.entries.remove(key);
        None
    }
}

impl fmt::Debug for Loader {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Loader")
            .field("cached_bytes", &self.shared.entries.bytes())
            .field("raster_bytes", &self.shared.rasters.bytes())
            .field("options", &self.shared.options)
            .finish_non_exhaustive()
    }
}

/// The work of loading one resource: follows references, and notes which objects were read.
pub(super) struct Scope<'a> {
    loader: &'a Loader,
    /// Resources that may still be loaded.
    budget: &'a Cell<usize>,
    depth: usize,
    reads: RefCell<BTreeSet<u32>>,
    /// Whether the result depends on the resource dictionary that the caller passed.
    is_local: Cell<bool>,
}

impl<'a> Scope<'a> {
    pub(super) fn loader(&self) -> &'a Loader {
        self.loader
    }

    /// How many resources this one is inside of.
    pub(super) const fn depth(&self) -> usize {
        self.depth
    }

    pub(super) fn file(&self) -> &'a File {
        &self.loader.file
    }

    pub(super) fn limits(&self) -> &'a Limits {
        self.loader.file.limits()
    }

    pub(super) fn warn(&self, message: impl Into<String>) {
        self.loader.diagnostics().warn(message);
    }

    /// Notes that a name was found in the caller's resources, so the result must not be shared.
    pub(super) fn mark_local(&self) {
        self.is_local.set(true);
    }

    /// Follows references to an object.
    pub(super) fn resolve(&self, object: &Object) -> Object {
        let mut current = object.clone();
        for _ in 0..MAX_HOPS {
            let Object::Reference(id) = current else {
                return current;
            };
            self.reads.borrow_mut().insert(id.number);
            current = self.file().object(id);
        }
        Object::Null
    }

    /// Returns the resolved value of `key`, or null.
    pub(super) fn get(&self, dict: &Dict, key: &str) -> Object {
        dict.get(key)
            .map_or(Object::Null, |value| self.resolve(value))
    }

    /// Returns the numbers of an array. Items that are not numbers count as 0.
    pub(super) fn numbers(&self, dict: &Dict, key: &str) -> Option<Vec<f32>> {
        let array = self.get(dict, key);
        Some(self.numbers_of(array.as_array()?))
    }

    pub(super) fn numbers_of(&self, items: &[Object]) -> Vec<f32> {
        items
            .iter()
            .map(|item| number(&self.resolve(item)).unwrap_or(0.0))
            .collect()
    }

    /// Returns an array of `N` numbers; more in the file are ignored, and fewer give `None`.
    pub(super) fn array<const N: usize>(&self, dict: &Dict, key: &str) -> Option<[f32; N]> {
        self.numbers(dict, key)?.first_chunk::<N>().copied()
    }

    pub(super) fn matrix(&self, dict: &Dict, key: &str) -> Option<Matrix> {
        let [a, b, c, d, e, f] = self.array(dict, key)?;
        Some(Matrix::new(a, b, c, d, e, f))
    }

    pub(super) fn number(&self, dict: &Dict, key: &str) -> Option<f32> {
        number(&self.get(dict, key))
    }

    pub(super) fn int(&self, dict: &Dict, key: &str) -> Option<i64> {
        self.get(dict, key).as_int()
    }

    /// Returns a boolean. Some writers store 0 and 1.
    pub(super) fn flag(&self, dict: &Dict, key: &str) -> Option<bool> {
        match self.get(dict, key) {
            Object::Bool(value) => Some(value),
            Object::Int(value) => Some(value != 0),
            _ => None,
        }
    }

    /// Decodes a stream, warning about damage. The data before the damage is returned.
    pub(super) fn stream_bytes(&self, stream: &Stream) -> Vec<u8> {
        self.note_filters(stream);
        let decoded = self.file().stream_bytes(stream);
        if let Some(error) = decoded.error {
            self.warn(format!("stream of a resource: {error}"));
        }
        decoded.data
    }

    /// Notes the objects that the filters of a stream refer to.
    pub(super) fn note_filters(&self, stream: &Stream) {
        for key in ["Filter", "DecodeParms", "DP"] {
            if let Some(value) = stream.dict.get(key) {
                self.note_references(value, 0);
            }
        }
    }

    fn note_references(&self, object: &Object, depth: usize) {
        if depth > MAX_FILTER_DEPTH {
            return;
        }
        match self.resolve(object) {
            Object::Array(items) => {
                for item in items.iter().take(MAX_FILTER_ITEMS) {
                    self.note_references(item, depth + 1);
                }
            }
            Object::Dict(dict) => {
                for (_, value) in dict.iter().take(MAX_FILTER_ITEMS) {
                    self.note_references(value, depth + 1);
                }
            }
            _ => {}
        }
    }

    /// Returns the resource `object` was loaded as before, or loads it now.
    ///
    /// `build` gets the object that `object` refers to.
    pub(super) fn cached(
        &self,
        kind: Kind,
        object: &Object,
        build: impl FnOnce(&Scope<'_>, &Object) -> Result<Loaded, ResourceError>,
    ) -> Result<Cached, ResourceError> {
        let key = Id::of(kind, object).map(|id| Key { kind, id });
        if let Some(entry) = key.as_ref().and_then(|key| self.loader.cached(key)) {
            let numbers = entry.reads.iter().map(|(number, _)| *number);
            self.reads.borrow_mut().extend(numbers);
            return entry.value.clone();
        }
        if self.depth >= MAX_DEPTH {
            return Err(ResourceError::TooDeep);
        }
        let Some(left) = self.budget.get().checked_sub(1) else {
            return Err(ResourceError::LimitExceeded("parts of one resource"));
        };
        self.budget.set(left);
        let inner = Scope {
            loader: self.loader,
            budget: self.budget,
            depth: self.depth + 1,
            reads: RefCell::default(),
            is_local: Cell::new(false),
        };
        let resolved = inner.resolve(object);
        let (value, cost) = match build(&inner, &resolved) {
            Ok((value, cost)) => (Ok(value), cost),
            Err(error) => (Err(error), 0),
        };
        let is_local = inner.is_local.get();
        let reads = inner.reads.into_inner();
        self.reads.borrow_mut().extend(reads.iter().copied());
        if is_local {
            self.mark_local();
        }
        // Inside another resource, a failure may only be due to the depth or the budget.
        let is_final = !is_local && (value.is_ok() || self.depth == 0);
        let Some(key) = key.filter(|_| is_final) else {
            return value;
        };
        let reads: Box<[(u32, u64)]> = reads
            .into_iter()
            .map(|number| (number, self.loader.revision(number)))
            .collect();
        let cost = cost.saturating_add(size_of::<Entry>() + size_of_val(&*reads));
        let entry = Arc::new(Entry {
            value,
            reads,
            _owner: object.clone(),
        });
        let entries = &self.loader.shared.entries;
        let kept = entries.insert(key, Arc::clone(&entry), cost);
        // Another thread may have stored the value of another snapshot.
        if self.loader.is_current(&kept) {
            kept.value.clone()
        } else {
            entry.value.clone()
        }
    }
}

/// Returns a number that is finite.
pub(super) fn number(object: &Object) -> Option<f32> {
    let value = object.as_f64()?;
    Some(value.clamp(f64::from(f32::MIN), f64::from(f32::MAX)) as f32)
}

#[cfg(test)]
pub(super) mod testing {
    //! Objects for the tests of this module.

    use rupdf_font::cmap::NoCMaps;

    use super::*;
    use crate::syntax::{Edit, ObjRef, Parser};

    /// Parses one object.
    pub(crate) fn object(source: &str) -> Object {
        Parser::new(source.as_bytes(), 0, 64)
            .parse_object()
            .expect("a valid object")
    }

    pub(crate) fn dict(source: &str) -> Dict {
        object(source)
            .as_dict()
            .cloned()
            .expect("a valid dictionary")
    }

    pub(crate) fn stream(source: &str, data: &[u8]) -> Arc<Stream> {
        Arc::new(Stream::new(dict(source), data.to_vec()))
    }

    /// A loader without any fonts, so that results do not depend on the computer.
    pub(crate) fn loader_for(file: File) -> Loader {
        let options = LoaderOptions {
            fonts: Arc::new(FontLibrary::new()),
            cmaps: Arc::new(NoCMaps),
        };
        Loader::new(file, options)
    }

    pub(crate) fn loader() -> Loader {
        loader_for(File::empty())
    }

    /// A loader for a file with these objects, and their references.
    pub(crate) fn loader_with<const N: usize>(objects: [Object; N]) -> (Loader, [ObjRef; N]) {
        let mut edit = Edit::new(&File::empty());
        let references = objects.map(|object| edit.add(object));
        (loader_for(edit.commit()), references)
    }
}

#[cfg(test)]
mod tests {
    use super::testing::{loader_for, loader_with, object, stream};
    use super::*;
    use crate::syntax::Edit;

    fn exponential(end: i32) -> Object {
        object(&format!(
            "<< /FunctionType 2 /Domain [0 1] /C0 [0] /C1 [{end}] /N 1 >>"
        ))
    }

    fn eval(function: &Function) -> f32 {
        let mut out = [0.0];
        function.eval(&[1.0], &mut out);
        out[0]
    }

    #[test]
    fn resources_are_shared_and_follow_edits() {
        let (loader, [first, second]) = loader_with([exponential(1), exponential(2)]);
        let old = loader.function(&first.into()).expect("function");
        let again = loader.clone().function(&first.into()).expect("function");
        assert!(Arc::ptr_eq(&old, &again));
        let other = loader.function(&second.into()).expect("function");

        let mut edit = Edit::new(loader.file());
        edit.set(first, exponential(5));
        let newer = loader.with_file(edit.commit());
        let new = newer.function(&first.into()).expect("function");
        assert_eq!((eval(&old), eval(&new)), (1.0, 5.0));
        let kept = newer.function(&second.into()).expect("function");
        assert!(Arc::ptr_eq(&other, &kept));
        // The old snapshot still sees its own object.
        let old = loader.function(&first.into()).expect("function");
        assert_eq!(eval(&old), 1.0);
    }

    #[test]
    fn a_change_deep_inside_reaches_the_outer_resource() {
        let (loader, [inner]) = loader_with([exponential(1)]);
        let outer = object(&format!(
            "<< /FunctionType 3 /Domain [0 1] /Functions [{inner}] /Bounds [] /Encode [0 1] >>"
        ));
        assert_eq!(eval(&loader.function(&outer).expect("function")), 1.0);
        let mut edit = Edit::new(loader.file());
        edit.set(inner, exponential(3));
        let newer = loader.with_file(edit.commit());
        assert_eq!(eval(&newer.function(&outer).expect("function")), 3.0);
    }

    #[test]
    fn resources_that_contain_themselves_are_errors() {
        let mut edit = Edit::new(&File::empty());
        let id = edit.allocate();
        let stitching = format!(
            "<< /FunctionType 3 /Domain [0 1] /Functions [{id} {id}] /Bounds [0.5] \
             /Encode [0 1 0 1] >>"
        );
        edit.set(id, object(&stitching));
        let loader = loader_for(edit.commit());
        assert!(loader.function(&id.into()).is_err());
    }

    #[test]
    fn a_failure_is_remembered() {
        let broken = stream("<< /FunctionType 4 >>", b"");
        let (loader, [id]) = loader_with([Object::Stream(broken)]);
        let error = loader.function(&id.into()).err();
        assert!(error.is_some());
        let _ = loader.diagnostics().take();
        assert_eq!(loader.function(&id.into()).err(), error);
        assert!(loader.diagnostics().take().is_empty());
    }

    #[test]
    fn threads_share_one_loader() {
        let (loader, [id]) = loader_with([exponential(4)]);
        std::thread::scope(|threads| {
            for _ in 0..8 {
                threads.spawn(|| {
                    let function = loader.function(&id.into()).expect("function");
                    assert_eq!(eval(&function), 4.0);
                });
            }
        });
    }

    #[test]
    fn default_options_resolve_bundled_standard_fonts_and_predefined_cmaps() {
        let loader = Loader::new(File::empty(), LoaderOptions::default());
        assert!(loader.fonts().standard14("Helvetica").is_some());
        assert!(loader.fonts().standard14("ZapfDingbats").is_some());
        let cmap = CMap::predefined("90ms-RKSJ-H", loader.cmaps()).expect("bundled 90ms-RKSJ-H");
        assert!(cmap.warnings().is_empty());
        assert!(cmap.cid(0x82A0).is_some_and(|cid| cid > 0));
    }
}

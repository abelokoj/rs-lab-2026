//! PDF objects: names, dictionaries, numbers, streams, and references.

use std::borrow::{Borrow, Cow};
use std::collections::HashMap;
use std::fmt;
use std::mem;
use std::ops::Range;
use std::sync::Arc;

use super::crypt::StreamCrypt;
use super::string::PdfString;

/// The highest object number accepted.
pub const MAX_OBJECT_NUMBER: u32 = 8_388_607;

/// Dictionaries longer than this get a hash index beside their entries.
const INDEX_THRESHOLD: usize = 32;

/// A PDF version, such as 1.7.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PdfVersion {
    /// Major version, 1 or 2.
    pub major: u8,
    /// Minor version.
    pub minor: u8,
}

impl PdfVersion {
    /// Creates a version from its two digits.
    #[must_use]
    pub const fn new(major: u8, minor: u8) -> Self {
        Self { major, minor }
    }
}

impl fmt::Display for PdfVersion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{}", self.major, self.minor)
    }
}

/// The identity of an indirect object: its number and generation.
///
/// Lookups use the number alone, because damaged files often get the generation wrong.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ObjRef {
    /// Object number, from 1.
    pub number: u32,
    /// Generation number, 0 unless the number was reused.
    pub generation: u16,
}

impl ObjRef {
    /// Creates a reference from an object number and a generation.
    #[must_use]
    pub const fn new(number: u32, generation: u16) -> Self {
        Self { number, generation }
    }
}

impl fmt::Display for ObjRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} {} R", self.number, self.generation)
    }
}

/// A name, without its leading slash and with `#xx` escapes decoded.
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Name(Arc<[u8]>);

impl Name {
    /// Creates a name from its bytes.
    #[must_use]
    pub fn new(bytes: impl AsRef<[u8]>) -> Self {
        Self(Arc::from(bytes.as_ref()))
    }

    /// Returns the bytes of the name.
    #[must_use]
    pub fn as_bytes(&self) -> &[u8] {
        &self.0
    }

    /// Returns the name as text, replacing bytes that are not UTF-8.
    #[must_use]
    pub fn to_text(&self) -> Cow<'_, str> {
        String::from_utf8_lossy(&self.0)
    }
}

impl Borrow<[u8]> for Name {
    fn borrow(&self) -> &[u8] {
        &self.0
    }
}

impl PartialEq<str> for Name {
    fn eq(&self, other: &str) -> bool {
        self.as_bytes() == other.as_bytes()
    }
}

impl PartialEq<&str> for Name {
    fn eq(&self, other: &&str) -> bool {
        self.as_bytes() == other.as_bytes()
    }
}

impl From<&str> for Name {
    fn from(name: &str) -> Self {
        Self::new(name)
    }
}

impl fmt::Debug for Name {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "/{}", self.to_text())
    }
}

impl fmt::Display for Name {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.to_text())
    }
}

/// A dictionary that keeps its keys in the order they were added.
///
/// Two dictionaries are equal when they hold the same entries, in any order.
#[derive(Clone, Default)]
pub struct Dict {
    entries: Vec<(Name, Object)>,
    /// Present only above [`INDEX_THRESHOLD`] entries.
    index: Option<HashMap<Name, usize>>,
}

impl Dict {
    /// Creates an empty dictionary.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns the value of `key` as stored: a reference is not followed.
    #[must_use]
    pub fn get(&self, key: &str) -> Option<&Object> {
        self.get_bytes(key.as_bytes())
    }

    /// Returns the value of a key that may not be valid text.
    #[must_use]
    pub fn get_bytes(&self, key: &[u8]) -> Option<&Object> {
        let position = self.position(key)?;
        self.entries.get(position).map(|(_, value)| value)
    }

    /// Returns whether `key` is present, even with a null value.
    #[must_use]
    pub fn contains_key(&self, key: &str) -> bool {
        self.position(key.as_bytes()).is_some()
    }

    /// Sets `key`, keeping its place if it is already present, and returns the old value.
    pub fn insert(&mut self, key: Name, value: Object) -> Option<Object> {
        if let Some(position) = self.position(key.as_bytes()) {
            return Some(mem::replace(&mut self.entries[position].1, value));
        }
        if let Some(index) = &mut self.index {
            index.insert(key.clone(), self.entries.len());
        }
        self.entries.push((key, value));
        if self.index.is_none() && self.entries.len() > INDEX_THRESHOLD {
            self.rebuild_index();
        }
        None
    }

    /// Sets `key` to anything that converts to an object.
    pub fn set(&mut self, key: &str, value: impl Into<Object>) {
        self.insert(Name::new(key), value.into());
    }

    /// Removes `key` and returns its value.
    pub fn remove(&mut self, key: &str) -> Option<Object> {
        let position = self.position(key.as_bytes())?;
        let (_, value) = self.entries.remove(position);
        self.rebuild_index();
        Some(value)
    }

    /// Iterates over the entries in order.
    pub fn iter(&self) -> impl Iterator<Item = (&Name, &Object)> {
        self.entries.iter().map(|(name, value)| (name, value))
    }

    /// Iterates over the values in order, for changing them in place.
    pub fn values_mut(&mut self) -> impl Iterator<Item = &mut Object> {
        self.entries.iter_mut().map(|(_, value)| value)
    }

    /// Returns the number of entries.
    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Returns whether there are no entries.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Returns whether the direct value of `/Type` is `name`.
    #[must_use]
    pub fn is_type(&self, name: &str) -> bool {
        self.get("Type")
            .and_then(Object::as_name)
            .is_some_and(|found| *found == *name)
    }

    fn position(&self, key: &[u8]) -> Option<usize> {
        match &self.index {
            Some(index) => index.get(key).copied(),
            None => self
                .entries
                .iter()
                .position(|(name, _)| name.as_bytes() == key),
        }
    }

    fn rebuild_index(&mut self) {
        self.index = (self.entries.len() > INDEX_THRESHOLD).then(|| {
            self.entries
                .iter()
                .enumerate()
                .map(|(position, (name, _))| (name.clone(), position))
                .collect()
        });
    }
}

impl PartialEq for Dict {
    fn eq(&self, other: &Self) -> bool {
        self.len() == other.len()
            && self
                .entries
                .iter()
                .all(|(name, value)| other.get_bytes(name.as_bytes()) == Some(value))
    }
}

impl fmt::Debug for Dict {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_map().entries(self.iter()).finish()
    }
}

impl Extend<(Name, Object)> for Dict {
    fn extend<T: IntoIterator<Item = (Name, Object)>>(&mut self, iter: T) {
        for (name, value) in iter {
            self.insert(name, value);
        }
    }
}

impl FromIterator<(Name, Object)> for Dict {
    fn from_iter<T: IntoIterator<Item = (Name, Object)>>(iter: T) -> Self {
        let mut dict = Self::new();
        dict.extend(iter);
        dict
    }
}

impl IntoIterator for Dict {
    type Item = (Name, Object);
    type IntoIter = std::vec::IntoIter<(Name, Object)>;

    fn into_iter(self) -> Self::IntoIter {
        self.entries.into_iter()
    }
}

/// A real number that remembers how the file wrote it.
#[derive(Debug, Clone)]
pub struct Real {
    value: f64,
    text: Option<Box<str>>,
}

impl Real {
    /// Creates a number that will print in its shortest form.
    #[must_use]
    pub const fn new(value: f64) -> Self {
        Self { value, text: None }
    }

    pub(crate) fn with_text(value: f64, text: &str) -> Self {
        Self {
            value,
            text: Some(text.into()),
        }
    }

    /// Returns the value.
    #[must_use]
    pub const fn value(&self) -> f64 {
        self.value
    }

    /// Returns the text the number was read from, if it was read from a file.
    #[must_use]
    pub fn text(&self) -> Option<&str> {
        self.text.as_deref()
    }
}

impl PartialEq for Real {
    fn eq(&self, other: &Self) -> bool {
        self.value == other.value
    }
}

/// The bytes of a stream as stored: still encoded, and still encrypted if the file is.
#[derive(Clone)]
pub struct StreamData {
    source: Arc<[u8]>,
    range: Range<usize>,
    crypt: Option<Arc<StreamCrypt>>,
}

impl StreamData {
    /// Wraps bytes that are not encrypted.
    #[must_use]
    pub fn new(bytes: impl Into<Arc<[u8]>>) -> Self {
        let source: Arc<[u8]> = bytes.into();
        let range = 0..source.len();
        Self {
            source,
            range,
            crypt: None,
        }
    }

    pub(crate) fn in_file(
        source: Arc<[u8]>,
        range: Range<usize>,
        crypt: Option<Arc<StreamCrypt>>,
    ) -> Self {
        Self {
            source,
            range,
            crypt,
        }
    }

    /// Returns the number of bytes stored.
    #[must_use]
    pub fn len(&self) -> usize {
        self.stored().len()
    }

    /// Returns whether no bytes are stored.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.stored().is_empty()
    }

    pub(crate) fn stored(&self) -> &[u8] {
        self.source.get(self.range.clone()).unwrap_or_default()
    }

    pub(crate) fn crypt(&self) -> Option<&StreamCrypt> {
        self.crypt.as_deref()
    }
}

impl PartialEq for StreamData {
    fn eq(&self, other: &Self) -> bool {
        let same_key = match (&self.crypt, &other.crypt) {
            (None, None) => true,
            (Some(a), Some(b)) => Arc::ptr_eq(a, b) || a.same_key(b),
            _ => false,
        };
        let same_place = Arc::ptr_eq(&self.source, &other.source) && self.range == other.range;
        same_key && (same_place || self.stored() == other.stored())
    }
}

impl fmt::Debug for StreamData {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("StreamData")
            .field("len", &self.len())
            .field("encrypted", &self.crypt.is_some())
            .finish()
    }
}

/// A stream: a dictionary and its data.
#[derive(Debug, Clone, PartialEq)]
pub struct Stream {
    /// The stream dictionary. The writer ignores its `/Length` and writes the real one.
    pub dict: Dict,
    /// The data, still encoded.
    pub data: StreamData,
}

impl Stream {
    /// Creates a stream whose data is encoded the way `dict` says.
    #[must_use]
    pub fn new(dict: Dict, bytes: impl Into<Arc<[u8]>>) -> Self {
        Self {
            dict,
            data: StreamData::new(bytes),
        }
    }
}

/// Any PDF object. Cloning is cheap.
#[derive(Debug, Clone, PartialEq, Default)]
pub enum Object {
    /// The null object, which also stands for a missing one.
    #[default]
    Null,
    /// `true` or `false`.
    Bool(bool),
    /// An integer.
    Int(i64),
    /// A real number.
    Real(Real),
    /// A string of bytes.
    String(PdfString),
    /// A name.
    Name(Name),
    /// An array.
    Array(Arc<Vec<Self>>),
    /// A dictionary.
    Dict(Arc<Dict>),
    /// A stream, which is always an indirect object.
    Stream(Arc<Stream>),
    /// A reference to an indirect object.
    Reference(ObjRef),
}

impl Object {
    /// Creates a name object.
    #[must_use]
    pub fn name(name: impl AsRef<[u8]>) -> Self {
        Self::Name(Name::new(name))
    }

    /// Returns whether this is the null object.
    #[must_use]
    pub const fn is_null(&self) -> bool {
        matches!(self, Self::Null)
    }

    /// Returns the value of a boolean.
    #[must_use]
    pub const fn as_bool(&self) -> Option<bool> {
        match self {
            Self::Bool(value) => Some(*value),
            _ => None,
        }
    }

    /// Returns an integer, cutting off the fraction of a real number.
    #[must_use]
    pub const fn as_int(&self) -> Option<i64> {
        match self {
            Self::Int(value) => Some(*value),
            // The cast saturates, and turns NaN into 0.
            Self::Real(real) => Some(real.value as i64),
            _ => None,
        }
    }

    /// Returns the value of any number.
    #[must_use]
    pub const fn as_f64(&self) -> Option<f64> {
        match self {
            Self::Int(value) => Some(*value as f64),
            Self::Real(real) => Some(real.value),
            _ => None,
        }
    }

    /// Returns a string.
    #[must_use]
    pub const fn as_string(&self) -> Option<&PdfString> {
        match self {
            Self::String(string) => Some(string),
            _ => None,
        }
    }

    /// Returns a name.
    #[must_use]
    pub const fn as_name(&self) -> Option<&Name> {
        match self {
            Self::Name(name) => Some(name),
            _ => None,
        }
    }

    /// Returns the items of an array.
    #[must_use]
    pub fn as_array(&self) -> Option<&[Self]> {
        match self {
            Self::Array(items) => Some(items),
            _ => None,
        }
    }

    /// Returns a dictionary, or the dictionary of a stream.
    #[must_use]
    pub fn as_dict(&self) -> Option<&Dict> {
        match self {
            Self::Dict(dict) => Some(dict),
            Self::Stream(stream) => Some(&stream.dict),
            _ => None,
        }
    }

    /// Returns a stream.
    #[must_use]
    pub fn as_stream(&self) -> Option<&Stream> {
        match self {
            Self::Stream(stream) => Some(stream),
            _ => None,
        }
    }

    /// Returns a reference.
    #[must_use]
    pub const fn as_reference(&self) -> Option<ObjRef> {
        match self {
            Self::Reference(id) => Some(*id),
            _ => None,
        }
    }
}

impl From<bool> for Object {
    fn from(value: bool) -> Self {
        Self::Bool(value)
    }
}

impl From<i64> for Object {
    fn from(value: i64) -> Self {
        Self::Int(value)
    }
}

impl From<u32> for Object {
    fn from(value: u32) -> Self {
        Self::Int(i64::from(value))
    }
}

impl From<i32> for Object {
    fn from(value: i32) -> Self {
        Self::Int(i64::from(value))
    }
}

impl From<f64> for Object {
    fn from(value: f64) -> Self {
        Self::Real(Real::new(value))
    }
}

impl From<PdfString> for Object {
    fn from(value: PdfString) -> Self {
        Self::String(value)
    }
}

impl From<Name> for Object {
    fn from(value: Name) -> Self {
        Self::Name(value)
    }
}

impl From<Vec<Self>> for Object {
    fn from(items: Vec<Self>) -> Self {
        Self::Array(Arc::new(items))
    }
}

impl From<Dict> for Object {
    fn from(dict: Dict) -> Self {
        Self::Dict(Arc::new(dict))
    }
}

impl From<Stream> for Object {
    fn from(stream: Stream) -> Self {
        Self::Stream(Arc::new(stream))
    }
}

impl From<ObjRef> for Object {
    fn from(id: ObjRef) -> Self {
        Self::Reference(id)
    }
}

/// Converts a length or count to the integer PDF stores.
pub(crate) fn int(value: usize) -> Object {
    Object::Int(i64::try_from(value).unwrap_or(i64::MAX))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dictionary_keeps_order_through_replacement_and_growth() {
        let mut dict = Dict::new();
        for i in 0..100 {
            dict.set(&format!("K{i}"), i);
        }
        dict.set("K40", -1);
        assert_eq!(dict.remove("K0"), Some(Object::Int(0)));
        assert_eq!(dict.len(), 99);
        assert_eq!(dict.get("K40"), Some(&Object::Int(-1)));
        assert_eq!(dict.get("K99"), Some(&Object::Int(99)));
        let first = dict.iter().next().map(|(name, _)| name.clone());
        assert_eq!(first, Some(Name::new("K1")));
    }

    #[test]
    fn dictionaries_are_equal_in_any_order() {
        let a: Dict = [("A".into(), Object::Int(1)), ("B".into(), Object::Null)]
            .into_iter()
            .collect();
        let b: Dict = [("B".into(), Object::Null), ("A".into(), Object::Int(1))]
            .into_iter()
            .collect();
        assert_eq!(a, b);
    }

    #[test]
    fn name_compares_with_text() {
        assert!(Name::new("Page") == "Page");
        assert!(Name::new(b"P\xff") != "P");
    }
}

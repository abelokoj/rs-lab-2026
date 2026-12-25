//! Finished objects on their way into a file: a new one that is written as it grows, or an edit.

use std::io::Write;

use rupdf_codec::crypto::{md5, sha256};
use rupdf_codec::{Predictor, apply_png_predictor, encode_flate};
use rupdf_core::number::{format_real, format_real_f32};
use rupdf_core::{Matrix, Rect};

use super::error::WritePdfError;
use crate::syntax::object::int;
use crate::syntax::{
    Dict, Edit, MAX_OBJECT_NUMBER, Name, ObjRef, Object, PdfString, PdfVersion, Real, Stream,
    is_regular,
};

/// Compression level of streams, a balance of size and time.
pub(super) const FLATE_LEVEL: u8 = 6;

/// Objects nested deeper than this print as null.
const MAX_DEPTH: usize = 128;

/// Objects that share one object stream.
const PACK_COUNT: usize = 200;

/// Bytes after which an object stream is full.
const PACK_BYTES: usize = 1 << 18;

/// Entries in one leaf or branch of a name or number tree.
const TREE_FANOUT: usize = 64;

/// Takes finished objects.
pub(super) trait Target {
    /// Reserves a number.
    fn allocate(&mut self) -> Result<ObjRef, WritePdfError>;

    /// Stores the object a reserved number names. Each number is stored at most once.
    fn put(&mut self, id: ObjRef, object: Object) -> Result<(), WritePdfError>;

    /// Reserves a number, stores `object`, and returns its reference.
    fn add(&mut self, object: impl Into<Object>) -> Result<ObjRef, WritePdfError> {
        let id = self.allocate()?;
        self.put(id, object.into())?;
        Ok(id)
    }
}

impl Target for Edit {
    fn allocate(&mut self) -> Result<ObjRef, WritePdfError> {
        Ok(Self::allocate(self))
    }

    fn put(&mut self, id: ObjRef, object: Object) -> Result<(), WritePdfError> {
        self.set(id, object);
        Ok(())
    }
}

/// Where an object of a new file is.
#[derive(Debug, Clone, Copy)]
enum Place {
    /// Reserved but not written; references to it read as null.
    Free,
    /// At this offset.
    Offset(u64),
    /// In an object stream.
    Packed { stream: u32, index: usize },
}

/// Writes a new file from front to back, remembering only where each object is.
#[derive(Debug)]
pub(super) struct FileTarget<W> {
    sink: W,
    offset: u64,
    places: Vec<Place>,
    /// Small objects that wait for an object stream, or `None` if object streams are off.
    waiting: Option<Vec<(u32, Vec<u8>)>>,
    waiting_bytes: usize,
    /// Digest of everything written so far, from which the file identifier comes.
    digest: [u8; 32],
}

impl<W: Write> FileTarget<W> {
    #[cfg(test)]
    pub(super) fn new(sink: W, version: PdfVersion) -> Result<Self, WritePdfError> {
        Self::new_with_object_streams(sink, version, version >= PdfVersion::new(1, 5))
    }

    pub(super) fn new_with_object_streams(
        sink: W,
        version: PdfVersion,
        allow_object_streams: bool,
    ) -> Result<Self, WritePdfError> {
        let has_object_streams = allow_object_streams && version >= PdfVersion::new(1, 5);
        let mut target = Self {
            sink,
            offset: 0,
            places: vec![Place::Free],
            waiting: has_object_streams.then(Vec::new),
            waiting_bytes: 0,
            digest: [0; 32],
        };
        let mut header = format!("%PDF-{version}\n%").into_bytes();
        // Bytes above 127 tell transfer programs that the file is binary.
        header.extend_from_slice(b"\xE2\xE3\xCF\xD3\n");
        target.write(&header)?;
        Ok(target)
    }

    /// Returns the running content digest, useful for deterministic document identifiers.
    pub(super) const fn digest(&self) -> [u8; 32] {
        self.digest
    }

    fn write(&mut self, bytes: &[u8]) -> Result<(), WritePdfError> {
        self.sink.write_all(bytes)?;
        self.offset += bytes.len() as u64;
        let mut seed = Vec::with_capacity(32 + bytes.len());
        seed.extend_from_slice(&self.digest);
        seed.extend_from_slice(bytes);
        self.digest = sha256(&seed);
        Ok(())
    }

    fn place(&mut self, id: u32, place: Place) {
        if let Some(slot) = self.places.get_mut(id as usize) {
            *slot = place;
        }
    }

    fn write_plain(&mut self, id: u32, object: &Object) -> Result<(), WritePdfError> {
        self.place(id, Place::Offset(self.offset));
        let mut out = format!("{id} 0 obj\n").into_bytes();
        if let Object::Stream(stream) = object {
            let data = stream.data.stored();
            let mut dict = stream.dict.clone();
            dict.set("Length", int(data.len()));
            print_dict(&mut out, &dict);
            out.extend_from_slice(b"\nstream\n");
            out.extend_from_slice(data);
            out.extend_from_slice(b"\nendstream");
        } else {
            print(&mut out, object);
        }
        out.extend_from_slice(b"\nendobj\n");
        self.write(&out)
    }

    /// Writes the waiting objects as one object stream.
    fn flush(&mut self) -> Result<(), WritePdfError> {
        let waiting = match &mut self.waiting {
            Some(waiting) if !waiting.is_empty() => std::mem::take(waiting),
            _ => return Ok(()),
        };
        self.waiting_bytes = 0;
        let stream = Target::allocate(self)?;
        let mut head = String::new();
        let mut body = Vec::new();
        for (index, (id, object)) in waiting.iter().enumerate() {
            let stream = stream.number;
            self.place(*id, Place::Packed { stream, index });
            head.push_str(&format!("{id} {} ", body.len()));
            body.extend_from_slice(object);
            body.push(b'\n');
        }
        let mut dict = Dict::new();
        dict.set("Type", Object::name("ObjStm"));
        dict.set("N", int(waiting.len()));
        dict.set("First", int(head.len()));
        let mut data = head.into_bytes();
        data.append(&mut body);
        self.write_plain(stream.number, &pack(dict, data).into())
    }

    /// Writes the cross-reference data and returns the sink.
    pub(super) fn finish(mut self, mut trailer: Dict) -> Result<W, WritePdfError> {
        self.flush()?;
        if !trailer.contains_key("ID") {
            let id = PdfString::new_hex(md5(&self.digest));
            trailer.set("ID", vec![Object::from(id.clone()), id.into()]);
        }
        let start = self.offset;
        if self.waiting.is_some() {
            self.write_xref_stream(trailer)?;
        } else {
            self.write_xref_table(trailer)?;
        }
        self.write(format!("startxref\n{start}\n%%EOF\n").as_bytes())?;
        self.sink.flush()?;
        Ok(self.sink)
    }

    fn write_xref_table(&mut self, mut trailer: Dict) -> Result<(), WritePdfError> {
        let mut out = format!("xref\n0 {}\n", self.places.len());
        for (number, place) in self.places.iter().enumerate() {
            let line = match place {
                Place::Offset(offset) => format!("{offset:010} 00000 n \n"),
                _ if number == 0 => "0000000000 65535 f \n".to_owned(),
                _ => "0000000000 00001 f \n".to_owned(),
            };
            out.push_str(&line);
        }
        out.push_str("trailer\n");
        trailer.set("Size", int(self.places.len()));
        let mut out = out.into_bytes();
        print_dict(&mut out, &trailer);
        out.push(b'\n');
        self.write(&out)
    }

    fn write_xref_stream(&mut self, mut dict: Dict) -> Result<(), WritePdfError> {
        let id = Target::allocate(self)?;
        self.place(id.number, Place::Offset(self.offset));
        let width = (8 - self.offset.leading_zeros() as usize / 8).clamp(4, 8);
        let mut data = Vec::with_capacity(self.places.len() * (width + 3));
        for (number, place) in self.places.iter().enumerate() {
            let (kind, value, index) = match *place {
                Place::Free if number == 0 => (0, 0, usize::from(u16::MAX)),
                Place::Free => (0, 0, 1),
                Place::Offset(offset) => (1, offset, 0),
                Place::Packed { stream, index } => (2, u64::from(stream), index),
            };
            data.push(kind);
            data.extend_from_slice(&value.to_be_bytes()[8 - width..]);
            data.extend_from_slice(&u16::try_from(index).unwrap_or(u16::MAX).to_be_bytes());
        }
        dict.set("Type", Object::name("XRef"));
        dict.set("Size", int(self.places.len()));
        dict.set("W", vec![1.into(), int(width), 2.into()]);
        let object = pack_rows(dict, &data, 1, 8, width as u32 + 3).into();
        self.write_plain(id.number, &object)
    }
}

impl<W: Write> Target for FileTarget<W> {
    fn allocate(&mut self) -> Result<ObjRef, WritePdfError> {
        let number = u32::try_from(self.places.len()).unwrap_or(u32::MAX);
        if number > MAX_OBJECT_NUMBER {
            return Err(WritePdfError::LimitExceeded("number of objects"));
        }
        self.places.push(Place::Free);
        Ok(ObjRef::new(number, 0))
    }

    fn put(&mut self, id: ObjRef, object: Object) -> Result<(), WritePdfError> {
        let is_stream = matches!(object, Object::Stream(_));
        let Some(waiting) = self.waiting.as_mut().filter(|_| !is_stream) else {
            return self.write_plain(id.number, &object);
        };
        let mut bytes = Vec::new();
        print(&mut bytes, &object);
        self.waiting_bytes += bytes.len();
        waiting.push((id.number, bytes));
        if waiting.len() >= PACK_COUNT || self.waiting_bytes >= PACK_BYTES {
            self.flush()?;
        }
        Ok(())
    }
}

/// Makes a stream, compressed when that helps.
pub(super) fn pack(mut dict: Dict, data: Vec<u8>) -> Stream {
    let packed = encode_flate(&data, FLATE_LEVEL);
    if packed.len() + 20 < data.len() {
        dict.set("Filter", Object::name("FlateDecode"));
        Stream::new(dict, packed)
    } else {
        Stream::new(dict, data)
    }
}

/// Makes a stream of rows of samples, compressed with a predictor when that is smaller.
pub(super) fn pack_rows(
    mut dict: Dict,
    data: &[u8],
    colors: u32,
    bits_per_component: u32,
    columns: u32,
) -> Stream {
    let plain = encode_flate(data, FLATE_LEVEL);
    let predictor = Predictor {
        kind: 15,
        colors,
        bits_per_component,
        columns,
    };
    let predicted = encode_flate(&apply_png_predictor(data, predictor), FLATE_LEVEL);
    dict.set("Filter", Object::name("FlateDecode"));
    if predicted.len() + 60 >= plain.len() {
        return Stream::new(dict, plain);
    }
    let mut parameters = Dict::new();
    parameters.set("Predictor", 15);
    parameters.set("Colors", colors);
    parameters.set("BitsPerComponent", bits_per_component);
    parameters.set("Columns", columns);
    dict.set("DecodeParms", parameters);
    Stream::new(dict, predicted)
}

/// Converts an `f32` into a PDF number, avoiding `f32`-to-`f64` rounding noise.
pub(super) fn real32(value: f32) -> Object {
    if !value.is_finite() || value == 0.0 {
        return Object::Int(0);
    }
    if value.fract() == 0.0 && value.abs() <= 1e7 {
        Object::Int(value as i64)
    } else {
        // Parse shortest f32 decimal back to f64 so `format_real` prints exact f32 digits.
        let text = format_real_f32(value);
        let parsed = text.parse::<f64>().unwrap_or(f64::from(value));
        Object::Real(Real::new(parsed))
    }
}

/// Converts a rectangle into a PDF `[x0 y0 x1 y1]` array.
pub(super) fn rect_array(rect: Rect) -> Vec<Object> {
    vec![
        real32(rect.x0),
        real32(rect.y0),
        real32(rect.x1),
        real32(rect.y1),
    ]
}

/// Converts an affine matrix into a PDF `[a b c d e f]` array.
pub(super) fn matrix_array(matrix: Matrix) -> Vec<Object> {
    vec![
        real32(matrix.a),
        real32(matrix.b),
        real32(matrix.c),
        real32(matrix.d),
        real32(matrix.e),
        real32(matrix.f),
    ]
}

/// Converts a slice of `f32` values into a PDF number array.
pub(super) fn f32_array(values: &[f32]) -> Vec<Object> {
    values.iter().map(|&value| real32(value)).collect()
}

/// Writes a sorted PDF name tree into `target` and returns its root dictionary object.
pub(super) fn write_name_tree_target<T: Target + ?Sized>(
    target: &mut T,
    mut entries: Vec<(PdfString, Object)>,
) -> Result<Object, WritePdfError> {
    entries.sort_by(|(a, _), (b, _)| a.as_bytes().cmp(b.as_bytes()));
    entries.dedup_by(|(b, _), (a, _)| a.as_bytes() == b.as_bytes());
    let make_leaves = |slice: &[(PdfString, Object)]| -> Object {
        let items: Vec<Object> = slice
            .iter()
            .flat_map(|(k, v)| [Object::String(k.clone()), v.clone()])
            .collect();
        items.into()
    };
    let mut root = Dict::new();
    if entries.len() <= TREE_FANOUT {
        root.set("Names", make_leaves(&entries));
        return Ok(root.into());
    }
    let mut level: Vec<(Object, PdfString, PdfString)> = Vec::new();
    for group in entries.chunks(TREE_FANOUT) {
        if let ([(first, _), ..], [.., (last, _)]) = (group, group) {
            let mut leaf = Dict::new();
            leaf.set(
                "Limits",
                vec![Object::String(first.clone()), Object::String(last.clone())],
            );
            leaf.set("Names", make_leaves(group));
            let id = target.add(leaf)?;
            level.push((id.into(), first.clone(), last.clone()));
        }
    }
    while level.len() > TREE_FANOUT {
        let mut above: Vec<(Object, PdfString, PdfString)> = Vec::new();
        for group in level.chunks(TREE_FANOUT) {
            if let ([(_, first, _), ..], [.., (_, _, last)]) = (group, group) {
                let kids: Vec<Object> = group.iter().map(|(node, _, _)| node.clone()).collect();
                let mut node = Dict::new();
                node.set(
                    "Limits",
                    vec![Object::String(first.clone()), Object::String(last.clone())],
                );
                node.set("Kids", kids);
                let id = target.add(node)?;
                above.push((id.into(), first.clone(), last.clone()));
            }
        }
        level = above;
    }
    let kids: Vec<Object> = level.into_iter().map(|(node, _, _)| node).collect();
    root.set("Kids", kids);
    Ok(root.into())
}

/// Writes a sorted PDF number tree into `target` and returns its root dictionary object.
pub(super) fn write_number_tree_target<T: Target + ?Sized>(
    target: &mut T,
    mut entries: Vec<(i64, Object)>,
) -> Result<Object, WritePdfError> {
    entries.sort_by_key(|(k, _)| *k);
    entries.dedup_by_key(|(k, _)| *k);
    let make_leaves = |slice: &[(i64, Object)]| -> Object {
        let items: Vec<Object> = slice
            .iter()
            .flat_map(|(k, v)| [Object::Int(*k), v.clone()])
            .collect();
        items.into()
    };
    let mut root = Dict::new();
    if entries.len() <= TREE_FANOUT {
        root.set("Nums", make_leaves(&entries));
        return Ok(root.into());
    }
    let mut level: Vec<(Object, i64, i64)> = Vec::new();
    for group in entries.chunks(TREE_FANOUT) {
        if let ([(first, _), ..], [.., (last, _)]) = (group, group) {
            let mut leaf = Dict::new();
            leaf.set("Limits", vec![Object::Int(*first), Object::Int(*last)]);
            leaf.set("Nums", make_leaves(group));
            let id = target.add(leaf)?;
            level.push((id.into(), *first, *last));
        }
    }
    while level.len() > TREE_FANOUT {
        let mut above: Vec<(Object, i64, i64)> = Vec::new();
        for group in level.chunks(TREE_FANOUT) {
            if let ([(_, first, _), ..], [.., (_, _, last)]) = (group, group) {
                let kids: Vec<Object> = group.iter().map(|(node, _, _)| node.clone()).collect();
                let mut node = Dict::new();
                node.set("Limits", vec![Object::Int(*first), Object::Int(*last)]);
                node.set("Kids", kids);
                let id = target.add(node)?;
                above.push((id.into(), *first, *last));
            }
        }
        level = above;
    }
    let kids: Vec<Object> = level.into_iter().map(|(node, _, _)| node).collect();
    root.set("Kids", kids);
    Ok(root.into())
}

// shortcut: repeats the private printer of `syntax::serialize`; drop it when that is re-exported
// inside the crate.
/// Appends an object in PDF syntax. A stream prints as its dictionary.
pub(super) fn print(out: &mut Vec<u8>, object: &Object) {
    print_nested(out, object, 0);
}

/// Appends a dictionary in PDF syntax.
pub(super) fn print_dict(out: &mut Vec<u8>, dict: &Dict) {
    print_entries(out, dict, 0);
}

fn print_nested(out: &mut Vec<u8>, object: &Object, depth: usize) {
    match object {
        Object::Bool(value) => word(out, if *value { "true" } else { "false" }),
        Object::Int(value) => word(out, &value.to_string()),
        Object::Real(real) => match real.text() {
            Some(text) => word(out, text),
            None => word(out, &format_real(real.value())),
        },
        Object::String(string) => print_string(out, string),
        Object::Name(name) => print_name(out, name),
        Object::Array(items) if depth < MAX_DEPTH => {
            out.push(b'[');
            for item in items.iter() {
                print_nested(out, item, depth + 1);
            }
            out.push(b']');
        }
        Object::Dict(dict) if depth < MAX_DEPTH => print_entries(out, dict, depth),
        Object::Stream(stream) if depth < MAX_DEPTH => print_entries(out, &stream.dict, depth),
        Object::Reference(id) => word(out, &format!("{} {} R", id.number, id.generation)),
        Object::Null | Object::Array(_) | Object::Dict(_) | Object::Stream(_) => word(out, "null"),
    }
}

/// Writes a token of regular characters, apart from the one before it.
pub(super) fn word(out: &mut Vec<u8>, text: &str) {
    if out.last().copied().is_some_and(is_regular) {
        out.push(b' ');
    }
    out.extend_from_slice(text.as_bytes());
}

fn print_entries(out: &mut Vec<u8>, dict: &Dict, depth: usize) {
    out.extend_from_slice(b"<<");
    for (key, value) in dict.iter() {
        print_name(out, key);
        print_nested(out, value, depth + 1);
    }
    out.extend_from_slice(b">>");
}

pub(super) fn print_name(out: &mut Vec<u8>, name: &Name) {
    out.push(b'/');
    for &byte in name.as_bytes() {
        if byte.is_ascii_graphic() && is_regular(byte) && byte != b'#' {
            out.push(byte);
        } else {
            out.extend_from_slice(format!("#{byte:02X}").as_bytes());
        }
    }
    if name.as_bytes().is_empty() {
        out.push(b' ');
    }
}

pub(super) fn print_string(out: &mut Vec<u8>, string: &PdfString) {
    if string.is_hex() {
        out.push(b'<');
        for byte in string.as_bytes() {
            out.extend_from_slice(format!("{byte:02X}").as_bytes());
        }
        out.push(b'>');
        return;
    }
    out.push(b'(');
    for &byte in string.as_bytes() {
        match byte {
            b'(' | b')' | b'\\' => out.extend_from_slice(&[b'\\', byte]),
            // A bare carriage return would read back as a line feed.
            b'\r' => out.extend_from_slice(b"\\r"),
            _ => out.push(byte),
        }
    }
    out.push(b')');
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::syntax::{File, OpenOptions};

    fn write(version: PdfVersion) -> File {
        let mut target = FileTarget::new(Vec::new(), version).expect("starts");
        let root = Target::allocate(&mut target).expect("a number");
        let pages = Target::allocate(&mut target).expect("a number");
        let unused = Target::allocate(&mut target).expect("a number");
        let stream = Target::allocate(&mut target).expect("a number");
        let mut dict = Dict::new();
        dict.set("Type", Object::name("Pages"));
        dict.set("Kids", Vec::<Object>::new());
        dict.set("Count", 0);
        target.put(pages, dict.into()).expect("writes");
        target
            .put(stream, pack(Dict::new(), vec![b'x'; 500]).into())
            .expect("writes");
        let mut dict = Dict::new();
        dict.set("Type", Object::name("Catalog"));
        dict.set("Pages", pages);
        dict.set("Odd name/", PdfString::new(b"a(b\\\r"));
        dict.set("S", stream);
        dict.set("U", unused);
        target.put(root, dict.into()).expect("writes");
        let mut trailer = Dict::new();
        trailer.set("Root", root);
        let bytes = target.finish(trailer).expect("finishes");
        File::open(bytes.into(), &OpenOptions::default()).expect("opens")
    }

    #[test]
    fn both_kinds_of_cross_reference_data_read_back() {
        for version in [PdfVersion::new(1, 4), PdfVersion::new(1, 7)] {
            let file = write(version);
            assert_eq!(file.version(), version);
            assert!(file.diagnostics().take().is_empty(), "{version}");
            let root = file.root();
            let odd = root.get("Odd name/").and_then(Object::as_string);
            assert_eq!(odd.map(PdfString::as_bytes), Some(&b"a(b\\\r"[..]));
            let Object::Stream(stream) = file.get(&root, "S") else {
                panic!("a stream");
            };
            assert_eq!(file.stream_bytes(&stream).data, vec![b'x'; 500]);
            assert!(file.get(&root, "U").is_null());
        }
    }

    #[test]
    fn the_same_objects_give_the_same_identifier() {
        let version = PdfVersion::new(1, 7);
        assert_eq!(
            write(version).trailer().get("ID"),
            write(version).trailer().get("ID")
        );
    }
}

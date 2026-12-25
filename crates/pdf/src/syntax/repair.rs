//! Rebuilds the cross-reference table of a damaged file by scanning for objects.

use std::collections::HashMap;

use rayon::prelude::{IntoParallelIterator, ParallelIterator};

use super::object::{Dict, ObjRef, Object};
use super::parser::{Parser, header_before, parse_indirect};
use super::stream_end::end_follows;
use super::xref::{Entries, Entry, Location, SECTION_KEYS};

/// Bytes scanned by one task.
const CHUNK: usize = 1024 * 1024;

/// What a scan of the whole file found.
#[derive(Debug, Clone, Default)]
pub(crate) struct Scan {
    /// The best version of each object.
    pub(crate) objects: HashMap<u32, Found>,
    /// Trailer dictionaries, including those of cross-reference streams, in file order.
    pub(crate) trailers: Vec<Dict>,
}

/// One object found by the scan.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Found {
    pub(crate) generation: u16,
    pub(crate) offset: usize,
    /// Whether the end of the object is also there.
    complete: bool,
    pub(crate) is_object_stream: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MarkerKind {
    Header(ObjRef),
    EndObject,
    Stream,
    EndStream,
    Trailer,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Marker {
    at: usize,
    kind: MarkerKind,
}

/// Finds every object and trailer in `data`.
pub(crate) fn scan(data: &[u8], max_depth: usize) -> Scan {
    let chunks: Vec<usize> = (0..data.len()).step_by(CHUNK).collect();
    let markers: Vec<Marker> = chunks
        .into_par_iter()
        .flat_map_iter(|start| find_markers(data, start, (start + CHUNK).min(data.len())))
        .collect();
    assemble(data, &markers, max_depth)
}

/// Finds the keywords that begin in `start..end`.
fn find_markers(data: &[u8], start: usize, end: usize) -> Vec<Marker> {
    let mut markers = Vec::new();
    for at in start..end {
        let rest = &data[at..];
        let found = match rest[0] {
            b'o' if rest.starts_with(b"obj") => header_before(data, at).map(|(id, at)| Marker {
                at,
                kind: MarkerKind::Header(id),
            }),
            b'e' if rest.starts_with(b"endobj") => Some(Marker {
                at,
                kind: MarkerKind::EndObject,
            }),
            b'e' if rest.starts_with(b"endstream") => Some(Marker {
                at,
                kind: MarkerKind::EndStream,
            }),
            b's' if rest.starts_with(b"stream") => {
                let after_end = data[..at].ends_with(b"end");
                let line_ends = matches!(rest.get(6), Some(b'\r' | b'\n' | b' '));
                (!after_end && line_ends).then_some(Marker {
                    at,
                    kind: MarkerKind::Stream,
                })
            }
            b't' if rest.starts_with(b"trailer") => Some(Marker {
                at,
                kind: MarkerKind::Trailer,
            }),
            _ => None,
        };
        markers.extend(found);
    }
    markers
}

/// Turns markers into objects, ignoring markers inside stream data.
fn assemble(data: &[u8], markers: &[Marker], max_depth: usize) -> Scan {
    let mut scan = Scan::default();
    let mut at = 0;
    while let Some(marker) = markers.get(at) {
        at += 1;
        let next = markers.get(at);
        match marker.kind {
            MarkerKind::Trailer => {
                let bound = next.map_or(data.len(), |next| next.at);
                let object = Parser::new(&data[..bound], marker.at + 7, max_depth).parse_object();
                if let Some(dict) = object.as_ref().and_then(Object::as_dict) {
                    scan.trailers.push(dict.clone());
                }
            }
            MarkerKind::Header(id) => {
                let mut found = Found {
                    generation: id.generation,
                    offset: marker.at,
                    // An object may lack `endobj`, but one that runs into the end of the file
                    // was probably cut short.
                    complete: next.is_some(),
                    is_object_stream: false,
                };
                if let Some(stream) = next.filter(|next| next.kind == MarkerKind::Stream) {
                    let bound = (stream.at + 8).min(data.len());
                    let parsed = parse_indirect(&data[..bound], marker.at, max_depth);
                    let start = parsed.as_ref().and_then(|parsed| parsed.stream_start);
                    if let (Some(parsed), Some(start)) = (parsed, start) {
                        let dict = parsed.object.as_dict().cloned().unwrap_or_default();
                        found.is_object_stream = dict.is_type("ObjStm");
                        let (after, complete) = skip_stream(data, markers, at + 1, start, &dict);
                        at = after;
                        found.complete = complete;
                        if dict.is_type("XRef") {
                            scan.trailers.push(dict);
                            continue;
                        }
                    }
                }
                let keep_older = scan
                    .objects
                    .get(&id.number)
                    .is_some_and(|older| older.complete && !found.complete);
                if !keep_older {
                    scan.objects.insert(id.number, found);
                }
            }
            MarkerKind::EndObject | MarkerKind::Stream | MarkerKind::EndStream => {}
        }
    }
    scan
}

/// Returns the index of the first marker after the stream data that begins at `start`, and
/// whether the stream has an end.
fn skip_stream(
    data: &[u8],
    markers: &[Marker],
    first: usize,
    start: usize,
    dict: &Dict,
) -> (usize, bool) {
    let stated = dict
        .get("Length")
        .and_then(Object::as_int)
        .and_then(|length| usize::try_from(length).ok())
        .and_then(|length| start.checked_add(length))
        .filter(|end| end_follows(data, *end));
    if let Some(end) = stated {
        // Everything before `end` is data, even if it looks like objects.
        let skipped = markers[first..].partition_point(|marker| marker.at < end);
        return (first + skipped, true);
    }
    let ends = |marker: &Marker| {
        matches!(
            marker.kind,
            MarkerKind::EndStream | MarkerKind::EndObject | MarkerKind::Header(_)
        )
    };
    match markers[first..].iter().position(ends) {
        Some(position) => (first + position, true),
        // Only this stream is left.
        None => (markers.len(), false),
    }
}

impl Scan {
    /// Returns the cross-reference entries of the objects found, without object streams' contents.
    pub(crate) fn entries(&self) -> Entries {
        self.objects
            .iter()
            .map(|(number, found)| {
                let entry = Entry {
                    generation: found.generation,
                    location: Location::Offset(found.offset),
                };
                (*number, entry)
            })
            .collect()
    }

    /// Returns the object streams in file order: number and offset.
    pub(crate) fn object_streams(&self) -> Vec<(u32, usize)> {
        let mut streams: Vec<(u32, usize)> = self
            .objects
            .iter()
            .filter(|(_, found)| found.is_object_stream)
            .map(|(number, found)| (*number, found.offset))
            .collect();
        streams.sort_by_key(|(_, offset)| *offset);
        streams
    }

    /// Adds the objects inside one object stream, unless a newer version comes later in the file.
    pub(crate) fn add_compressed(
        &self,
        entries: &mut Entries,
        (container, offset): (u32, usize),
        numbers: &[u32],
    ) {
        for (index, number) in (0u32..).zip(numbers) {
            let newer = self
                .objects
                .get(number)
                .is_some_and(|found| found.complete && found.offset > offset);
            if !newer && *number != container {
                entries.insert(
                    *number,
                    Entry {
                        generation: 0,
                        location: Location::Compressed { container, index },
                    },
                );
            }
        }
    }

    /// Merges the trailers, newest first.
    pub(crate) fn trailer(&self) -> Dict {
        let mut merged = Dict::new();
        for trailer in self.trailers.iter().rev() {
            for (key, value) in trailer.iter() {
                if merged.get_bytes(key.as_bytes()).is_none() && !value.is_null() {
                    merged.insert(key.clone(), value.clone());
                }
            }
        }
        for key in SECTION_KEYS {
            merged.remove(key);
        }
        merged
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn offsets(data: &[u8]) -> Vec<(u32, usize)> {
        let mut found: Vec<(u32, usize)> = scan(data, 64)
            .objects
            .iter()
            .map(|(number, found)| (*number, found.offset))
            .collect();
        found.sort_unstable();
        found
    }

    #[test]
    fn newest_complete_object_wins() {
        let data = b"1 0 obj 1 endobj 1 0 obj 2 endobj 1 0 obj [3";
        assert_eq!(offsets(data), [(1, 17)]);
        // Nothing complete: take what there is.
        assert_eq!(offsets(b"4 0 obj [3"), [(4, 0)]);
    }

    #[test]
    fn objects_inside_stream_data_do_not_count() {
        let inner = b"7 0 obj 1 endobj endstream";
        let mut data = format!("1 0 obj<</Length {}>>stream\n", inner.len()).into_bytes();
        data.extend_from_slice(inner);
        data.extend_from_slice(b"\nendstream endobj\n2 0 obj 5 endobj");
        let numbers: Vec<u32> = offsets(&data).into_iter().map(|(n, _)| n).collect();
        assert_eq!(numbers, [1, 2]);
    }

    #[test]
    fn missing_end_markers_do_not_hide_the_next_object() {
        let data = b"1 0 obj<<>>stream\nabc\n2 0 obj 5 3 0 obj 6 endobj trailer<</Root 1 0 R>>";
        let numbers: Vec<u32> = offsets(data).into_iter().map(|(n, _)| n).collect();
        assert_eq!(numbers, [1, 2, 3]);
        assert!(scan(data, 64).trailer().contains_key("Root"));
    }

    #[test]
    fn markers_across_chunk_borders_are_found_once() {
        let mut data = vec![b' '; CHUNK - 3];
        data.extend_from_slice(b"12 0 obj 1 endobj");
        assert_eq!(offsets(&data), [(12, CHUNK - 3)]);
    }

    #[test]
    fn hostile_repetition_is_linear() {
        // Many streams without an end; a quadratic scan would not finish.
        let data = b"1 0 obj<<>>stream\n".repeat(200_000);
        assert_eq!(offsets(&data).len(), 1);
    }
}

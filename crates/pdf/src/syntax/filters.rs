//! Applies the filters a stream dictionary names (ISO 32000-2, 7.4).

use std::borrow::Cow;

use rupdf_codec::{CcittParams, CodecError, Decoded, Filter, Predictor, decode};

use super::content::full_filter_name;
use super::object::{Dict, Name, Object, Stream};

/// Filters applied to one stream. More than this is an attack, not a document.
const MAX_FILTERS: usize = 16;

/// Streams that may hang from one another through `/JBIG2Globals`.
const MAX_GLOBALS_DEPTH: usize = 2;

/// Follows references to objects.
pub(crate) trait Resolve {
    /// Returns the object `object` refers to, or a copy of it when it is direct.
    fn resolve(&self, object: &Object) -> Object;

    /// Returns the resolved value of `key`, or null.
    fn value(&self, dict: &Dict, key: &str) -> Object {
        dict.get(key)
            .map_or(Object::Null, |value| self.resolve(value))
    }
}

/// Resolves nothing, for use before the cross-reference table exists.
#[derive(Debug, Clone, Copy)]
pub(crate) struct NoReferences;

impl Resolve for NoReferences {
    fn resolve(&self, object: &Object) -> Object {
        match object {
            Object::Reference(_) => Object::Null,
            other => other.clone(),
        }
    }
}

/// One filter of a stream, by its full name, with its parameters.
#[derive(Debug, Clone, PartialEq)]
pub struct StreamFilter {
    /// The filter's full name, such as `FlateDecode`.
    pub name: Name,
    /// Its decode parameters. Values may be references.
    pub params: Dict,
}

impl StreamFilter {
    pub(crate) fn new(name: &str) -> Self {
        Self {
            name: Name::new(name),
            params: Dict::new(),
        }
    }

    /// Returns whether the filter holds a picture, which only an image decoder can open.
    #[must_use]
    pub fn is_image(&self) -> bool {
        self.name == "DCTDecode" || self.name == "JPXDecode"
    }
}

/// Stream data decoded as far as possible without an image decoder.
#[derive(Debug, Clone, PartialEq)]
pub struct PartlyDecoded {
    /// The data after every filter before `image`.
    pub decoded: Decoded,
    /// The image filter still to be undone, if there is one.
    pub image: Option<StreamFilter>,
}

/// Lists the filters of a stream in the order to undo them.
pub(crate) fn stream_filters(dict: &Dict, resolver: &dyn Resolve) -> Vec<StreamFilter> {
    let names = match resolver.value(dict, "Filter") {
        Object::Null => return Vec::new(),
        Object::Array(items) => items
            .iter()
            .take(MAX_FILTERS + 1)
            .map(|item| resolver.resolve(item))
            .collect(),
        other => vec![other],
    };
    let params = match resolver.value(dict, "DecodeParms") {
        Object::Null => resolver.value(dict, "DP"),
        found => found,
    };
    let params: Vec<Object> = match params {
        Object::Array(items) => items
            .iter()
            .take(MAX_FILTERS + 1)
            .map(|item| resolver.resolve(item))
            .collect(),
        other => vec![other],
    };
    names
        .iter()
        .enumerate()
        .filter_map(|(at, name)| {
            let name = name.as_name()?;
            let name = full_filter_name(name.as_bytes()).map_or_else(|| name.clone(), Name::new);
            let params = params.get(at).and_then(Object::as_dict).cloned();
            Some(StreamFilter {
                name,
                params: params.unwrap_or_default(),
            })
        })
        .collect()
}

/// Returns `dict` with its filter entries replaced by `filters`.
pub(crate) fn with_filters(mut dict: Dict, filters: &[StreamFilter]) -> Dict {
    dict.remove("DP");
    let names: Vec<Object> = filters
        .iter()
        .map(|filter| Object::Name(filter.name.clone()))
        .collect();
    let has_params = filters.iter().any(|filter| !filter.params.is_empty());
    let params: Vec<Object> = filters
        .iter()
        .map(|filter| {
            if filter.params.is_empty() {
                Object::Null
            } else {
                filter.params.clone().into()
            }
        })
        .collect();
    set_or_remove(&mut dict, "Filter", one_or_array(names));
    let params = if has_params {
        one_or_array(params)
    } else {
        Object::Null
    };
    set_or_remove(&mut dict, "DecodeParms", params);
    dict
}

fn one_or_array(mut items: Vec<Object>) -> Object {
    match items.len() {
        0 => Object::Null,
        1 => items.remove(0),
        _ => items.into(),
    }
}

fn set_or_remove(dict: &mut Dict, key: &str, value: Object) {
    if value.is_null() {
        dict.remove(key);
    } else {
        dict.set(key, value);
    }
}

/// Decrypts a stream. The filters stay applied.
///
/// Encrypted data that does not decrypt gives no bytes and an error.
pub(crate) fn decrypt<'s>(
    stream: &'s Stream,
    filters: &[StreamFilter],
    resolver: &dyn Resolve,
) -> (Cow<'s, [u8]>, Option<CodecError>) {
    let stored = stream.data.stored();
    let Some(crypt) = stream.data.crypt() else {
        return (Cow::Borrowed(stored), None);
    };
    match crypt.decrypt(&stream.dict, filters, resolver, stored) {
        Ok(data) => (data, None),
        Err(_) => (
            Cow::Owned(Vec::new()),
            Some(CodecError::Corrupt("encrypted data")),
        ),
    }
}

/// Undoes every filter up to the first image filter, producing at most `limit` bytes per filter.
pub(crate) fn decode_stream(
    stream: &Stream,
    resolver: &dyn Resolve,
    limit: usize,
) -> PartlyDecoded {
    decode_nested(stream, resolver, limit, 0)
}

fn decode_nested(
    stream: &Stream,
    resolver: &dyn Resolve,
    limit: usize,
    depth: usize,
) -> PartlyDecoded {
    let filters = stream_filters(&stream.dict, resolver);
    let (stored, mut error) = decrypt(stream, &filters, resolver);
    let mut data = stored.into_owned();
    if filters.len() > MAX_FILTERS {
        return PartlyDecoded {
            decoded: Decoded {
                data: Vec::new(),
                error: Some(CodecError::Unsupported("more than 16 filters")),
            },
            image: None,
        };
    }
    let mut image = None;
    for filter in filters {
        if filter.name == "Crypt" {
            // Decryption is already done.
            continue;
        }
        if filter.is_image() {
            image = Some(filter);
            break;
        }
        let Some(codec) = codec_filter(&filter, resolver, limit, depth) else {
            error = error.or(Some(CodecError::Unsupported("unknown stream filter")));
            data = Vec::new();
            break;
        };
        let step = decode(&data, &codec, limit);
        data = step.data;
        error = error.or(step.error);
    }
    PartlyDecoded {
        decoded: Decoded { data, error },
        image,
    }
}

fn codec_filter(
    filter: &StreamFilter,
    resolver: &dyn Resolve,
    limit: usize,
    depth: usize,
) -> Option<Filter> {
    let params = &filter.params;
    let number = |key: &str, default: u32| {
        resolver
            .value(params, key)
            .as_int()
            .and_then(|value| u32::try_from(value).ok())
            .unwrap_or(default)
    };
    let flag = |key: &str, default: bool| match resolver.value(params, key) {
        Object::Bool(value) => value,
        // Some writers store 0 and 1.
        Object::Int(value) => value != 0,
        _ => default,
    };
    let predictor = || {
        let standard = Predictor::default();
        Predictor {
            kind: u8::try_from(number("Predictor", 1)).unwrap_or(standard.kind),
            colors: number("Colors", standard.colors),
            bits_per_component: number("BitsPerComponent", standard.bits_per_component),
            columns: number("Columns", standard.columns),
        }
    };
    Some(match filter.name.as_bytes() {
        b"ASCIIHexDecode" => Filter::AsciiHex,
        b"ASCII85Decode" => Filter::Ascii85,
        b"RunLengthDecode" => Filter::RunLength,
        b"LZWDecode" => Filter::Lzw {
            early_change: number("EarlyChange", 1) != 0,
            predictor: predictor(),
        },
        b"FlateDecode" => Filter::Flate(predictor()),
        b"BrotliDecode" => Filter::Brotli(predictor()),
        b"CCITTFaxDecode" => {
            let standard = CcittParams::default();
            let k = resolver.value(params, "K").as_int().unwrap_or(0);
            Filter::CcittFax(CcittParams {
                // Only the sign matters to the decoder.
                k: k.signum() as i32,
                end_of_line: flag("EndOfLine", standard.end_of_line),
                encoded_byte_align: flag("EncodedByteAlign", standard.encoded_byte_align),
                columns: number("Columns", standard.columns),
                rows: number("Rows", standard.rows),
                end_of_block: flag("EndOfBlock", standard.end_of_block),
                black_is_1: flag("BlackIs1", standard.black_is_1),
                damaged_rows_before_error: number(
                    "DamagedRowsBeforeError",
                    standard.damaged_rows_before_error,
                ),
            })
        }
        b"JBIG2Decode" => Filter::Jbig2 {
            globals: match resolver.value(params, "JBIG2Globals") {
                Object::Stream(stream) if depth < MAX_GLOBALS_DEPTH => Some(
                    decode_nested(&stream, resolver, limit, depth + 1)
                        .decoded
                        .data,
                ),
                _ => None,
            },
        },
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stream(filter: Object, params: Object, data: Vec<u8>) -> Stream {
        let mut dict = Dict::new();
        dict.set("Filter", filter);
        dict.set("DecodeParms", params);
        Stream::new(dict, data)
    }

    #[test]
    fn filters_run_in_order_and_stop_at_an_image() {
        let inner = rupdf_codec::encode_flate(b"picture", 6);
        let data = rupdf_codec::encode_ascii_hex(&inner);
        let names = ["AHx", "FlateDecode", "DCTDecode"]
            .map(Object::name)
            .to_vec();
        let found = decode_stream(
            &stream(names.into(), Object::Null, data),
            &NoReferences,
            1000,
        );
        assert_eq!(found.decoded.data, b"picture");
        assert_eq!(found.decoded.error, None);
        assert_eq!(found.image, Some(StreamFilter::new("DCTDecode")));
    }

    #[test]
    fn unknown_filters_and_endless_chains_are_errors() {
        let found = decode_stream(
            &stream(Object::name("Magic"), Object::Null, vec![1]),
            &NoReferences,
            1000,
        );
        assert!(found.decoded.error.is_some());
        let names = vec![Object::name("AHx"); 100_000];
        let found = decode_stream(
            &stream(names.into(), Object::Null, vec![b'4']),
            &NoReferences,
            1000,
        );
        assert!(matches!(
            found.decoded.error,
            Some(CodecError::Unsupported(_))
        ));
    }

    #[test]
    fn filter_entries_round_trip() {
        let mut params = Dict::new();
        params.set("Predictor", 12);
        let filters = [
            StreamFilter::new("ASCII85Decode"),
            StreamFilter {
                name: Name::new("FlateDecode"),
                params,
            },
        ];
        let dict = with_filters(Dict::new(), &filters);
        assert_eq!(stream_filters(&dict, &NoReferences), filters);
        assert!(with_filters(dict, &[]).is_empty());
    }
}

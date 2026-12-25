//! Finds where stream data ends when `/Length` is missing or wrong.

use miniz_oxide::inflate::stream::{InflateState, inflate};
use miniz_oxide::{DataFormat, MZFlush, MZStatus};

use super::lexer::is_whitespace;
use super::parser::header_before;

/// Bytes of data that a filter may read while looking for its own end.
const FILTER_REACH: usize = 64 * 1024 * 1024;

/// How the end of a stream was found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Certainty {
    /// `/Length` was right.
    Stated,
    /// The end had to be searched for.
    Searched,
}

/// Returns the end of the stream data that starts at `start`.
///
/// `filter` is the full name of the first filter, or `None` when there is none or the data is
/// encrypted.
pub(crate) fn find_stream_end(
    data: &[u8],
    start: usize,
    length: Option<usize>,
    filter: Option<&[u8]>,
) -> (usize, Certainty) {
    if let Some(end) = length.and_then(|length| start.checked_add(length))
        && end_follows(data, end)
    {
        return (end, Certainty::Stated);
    }
    (search_stream_end(data, start, filter), Certainty::Searched)
}

/// Returns whether `endstream` or `endobj` comes next after `end`.
pub(crate) fn end_follows(data: &[u8], end: usize) -> bool {
    let Some(rest) = data.get(end..) else {
        return false;
    };
    let gap = rest
        .iter()
        .take(16)
        .take_while(|byte| is_whitespace(**byte))
        .count();
    rest[gap..].starts_with(b"endstream") || rest[gap..].starts_with(b"endobj")
}

fn search_stream_end(data: &[u8], start: usize, filter: Option<&[u8]>) -> usize {
    let (marker, sound) = next_marker(data, start);
    let by_marker = trim_line_end(data, start, marker);
    if sound {
        return by_marker;
    }
    // No clean `endstream`: the compressed data itself may say where it ends.
    let limit = data.len().min(start.saturating_add(FILTER_REACH));
    let body = data.get(start..limit).unwrap_or_default();
    match filter.and_then(|name| filter_end(name, body)) {
        Some(length) => start + length,
        None => by_marker,
    }
}

/// Finds the next `endstream`, `endobj`, or object header, and whether it is an `endstream`
/// followed by `endobj`.
fn next_marker(data: &[u8], start: usize) -> (usize, bool) {
    let mut at = start;
    while let Some(byte) = data.get(at) {
        let rest = &data[at..];
        match byte {
            b'e' if rest.starts_with(b"endstream") => {
                return (at, end_follows(data, at + b"endstream".len()));
            }
            b'e' if rest.starts_with(b"endobj") => return (at, false),
            b'o' if rest.starts_with(b"obj") => {
                if let Some((_, header)) = header_before(data, at)
                    && header >= start
                {
                    return (header, false);
                }
            }
            _ => {}
        }
        at += 1;
    }
    (data.len(), false)
}

/// Drops the one line end that belongs to `endstream`, not to the data.
fn trim_line_end(data: &[u8], start: usize, end: usize) -> usize {
    match data.get(start..end).unwrap_or_default() {
        [.., b'\r', b'\n'] => end - 2,
        [.., b'\r' | b'\n'] => end - 1,
        _ => end,
    }
}

/// Returns the length of the encoded data at the start of `data`, if `filter` marks its own end.
pub(crate) fn filter_end(filter: &[u8], data: &[u8]) -> Option<usize> {
    match filter {
        b"FlateDecode" => flate_end(data),
        b"ASCIIHexDecode" => data.iter().position(|byte| *byte == b'>').map(|at| at + 1),
        b"ASCII85Decode" => data
            .windows(2)
            .position(|pair| pair == b"~>")
            .map(|at| at + 2),
        b"RunLengthDecode" => run_length_end(data),
        b"DCTDecode" => jpeg_end(data),
        _ => None,
    }
}

fn flate_end(data: &[u8]) -> Option<usize> {
    let mut state = InflateState::new_boxed(DataFormat::ZLibIgnoreChecksum);
    let mut discard = vec![0; 32 * 1024];
    let mut consumed = 0;
    loop {
        let step = inflate(
            &mut state,
            data.get(consumed..)?,
            &mut discard,
            MZFlush::None,
        );
        consumed += step.bytes_consumed;
        match step.status {
            Ok(MZStatus::StreamEnd) => return Some(consumed.min(data.len())),
            Ok(_) if step.bytes_consumed > 0 || step.bytes_written > 0 => {}
            _ => return None,
        }
    }
}

fn run_length_end(data: &[u8]) -> Option<usize> {
    let mut at = 0;
    loop {
        match *data.get(at)? {
            128 => return Some(at + 1),
            literal @ 0..=127 => at += usize::from(literal) + 2,
            _ => at += 2,
        }
    }
}

/// Walks JPEG segments (ITU-T T.81, annex B) to the end-of-image marker.
fn jpeg_end(data: &[u8]) -> Option<usize> {
    let mut at = data.windows(2).take(1024).position(|w| w == [0xFF, 0xD8])? + 2;
    loop {
        // Entropy-coded data holds FF only before 00 or a restart marker; FF also pads markers.
        while !matches!(data.get(at..at + 2)?, [0xFF, code] if !matches!(code, 0 | 0xFF)) {
            at += 1;
        }
        match data[at + 1] {
            0xD9 => return Some(at + 2),
            0x01 | 0xD0..=0xD8 => at += 2,
            _ => {
                let length = data.get(at + 2..at + 4)?;
                let length = usize::from(u16::from_be_bytes([length[0], length[1]]));
                at += 2 + length.max(2);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn right_length_wins_over_a_keyword_in_the_data() {
        let data = b"an endstream endobj inside\nendstream";
        assert_eq!(
            find_stream_end(data, 0, Some(26), None),
            (26, Certainty::Stated)
        );
    }

    #[test]
    fn wrong_length_falls_back_to_the_next_keyword() {
        let data = b"abc\r\nendstream\nendobj";
        for length in [None, Some(0), Some(2), Some(900), Some(usize::MAX)] {
            let found = find_stream_end(data, 0, length, None);
            assert_eq!(found, (3, Certainty::Searched), "{length:?}");
        }
        assert_eq!(search_stream_end(b"abc\n5 0 obj 1", 0, None), 3);
        assert_eq!(search_stream_end(b"cut sho", 0, None), 7);
    }

    #[test]
    fn filters_find_their_own_end() {
        let mut data = rupdf_codec::encode_flate(b"some text, some text", 6);
        let length = data.len();
        data.extend_from_slice(b"\nleft over");
        assert_eq!(filter_end(b"FlateDecode", &data), Some(length));
        assert_eq!(filter_end(b"FlateDecode", &data[..length / 2]), None);
        assert_eq!(
            filter_end(b"RunLengthDecode", &[1, 9, 9, 200, 7, 128, 5]),
            Some(6)
        );
        assert_eq!(filter_end(b"ASCII85Decode", b"abc~>\n"), Some(5));
        let jpeg = [
            0xFF, 0xD8, 0xFF, 0xE0, 0, 4, 0xFF, 0xD9, 0xFF, 0xDA, 0, 2, 1, 0xFF, 0, 2, 0xFF, 0xD9,
            7,
        ];
        assert_eq!(filter_end(b"DCTDecode", &jpeg), Some(18));
    }
}

//! `RunLengthDecode` and TIFF `PackBits`, which share one byte code.

use crate::stream::{Engine, Status};
use crate::{CodecError, Decoded};

/// What byte 128 means.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum EndMarker {
    /// The end of the data, as in PDF.
    Expected,
    /// Nothing, as in `PackBits`.
    None,
}

pub(crate) struct RunLengthDecoder {
    end_marker: EndMarker,
    /// Literal bytes still to copy.
    literal: usize,
}

impl RunLengthDecoder {
    pub(crate) fn new(end_marker: EndMarker) -> Self {
        Self {
            end_marker,
            literal: 0,
        }
    }
}

impl Engine for RunLengthDecoder {
    fn step(
        &mut self,
        input: &[u8],
        eof: bool,
        out: &mut Vec<u8>,
        target: usize,
    ) -> Result<(usize, Status), CodecError> {
        let mut rest = input;
        let used = |rest: &[u8]| input.len() - rest.len();
        loop {
            if out.len() >= target {
                return Ok((used(rest), Status::More));
            }
            if self.literal > 0 {
                let (bytes, after) = rest.split_at(self.literal.min(rest.len()));
                out.extend_from_slice(bytes);
                self.literal -= bytes.len();
                rest = after;
                if self.literal == 0 {
                    continue;
                }
            } else {
                match *rest {
                    [128, ref after @ ..] => {
                        rest = after;
                        if self.end_marker == EndMarker::Expected {
                            return Ok((used(rest), Status::Done(None)));
                        }
                        continue;
                    }
                    [length @ 0..=127, ref after @ ..] => {
                        self.literal = usize::from(length) + 1;
                        rest = after;
                        continue;
                    }
                    [length, value, ref after @ ..] => {
                        out.resize(out.len() + 257 - usize::from(length), value);
                        rest = after;
                        continue;
                    }
                    [] if eof => {
                        let warning = (self.end_marker == EndMarker::Expected)
                            .then_some(CodecError::Corrupt("run-length data has no end marker"));
                        return Ok((used(rest), Status::Done(warning)));
                    }
                    [] | [_] => {}
                }
            }
            // The input ran out inside a run.
            if eof {
                return Err(CodecError::Corrupt("run-length data ends too soon"));
            }
            return Ok((used(rest), Status::NeedInput));
        }
    }
}

/// Decodes TIFF `PackBits` data, producing at most `limit` bytes.
///
/// The code has no end marker, so give the exact size of the strip or tile as `limit`; reaching it
/// is not an error.
#[must_use]
pub fn decode_packbits(data: &[u8], limit: usize) -> Decoded {
    let mut out = Vec::new();
    let error = match RunLengthDecoder::new(EndMarker::None).step(data, true, &mut out, limit) {
        Ok((_, Status::Done(warning))) => warning,
        Ok(_) => None,
        Err(error) => Some(error),
    };
    out.truncate(limit);
    Decoded { data: out, error }
}

/// Encodes `data` as TIFF `PackBits`.
#[must_use]
pub fn encode_packbits(data: &[u8]) -> Vec<u8> {
    /// The longest run one length byte can describe.
    const MAX_RUN: usize = 128;
    let mut out = Vec::with_capacity(data.len() + data.len() / MAX_RUN + 2);
    let mut rest = data;
    while let Some(&first) = rest.first() {
        let run = rest
            .iter()
            .take(MAX_RUN)
            .take_while(|&&b| b == first)
            .count();
        if run > 1 {
            // 129..=255 stand for 128..=2 copies.
            out.extend([(257 - run) as u8, first]);
            rest = &rest[run..];
        } else {
            // Copy up to the next three equal bytes; a shorter repeat costs more as a run.
            let literal = rest[..rest.len().min(MAX_RUN + 2)]
                .windows(3)
                .position(|w| w[0] == w[1] && w[1] == w[2])
                .unwrap_or(rest.len())
                .clamp(1, MAX_RUN);
            out.push((literal - 1) as u8);
            out.extend_from_slice(&rest[..literal]);
            rest = &rest[literal..];
        }
    }
    out
}

/// Encodes `data` for `RunLengthDecode`, with its end marker.
#[must_use]
pub fn encode_run_length(data: &[u8]) -> Vec<u8> {
    let mut out = encode_packbits(data);
    out.push(128);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Filter, decode};

    #[test]
    fn packbits_known_answer() {
        // The example from Apple Technical Note TN1023.
        let packed = [
            0xFE, 0xAA, 0x02, 0x80, 0x00, 0x2A, 0xFD, 0xAA, 0x03, 0x80, 0x00, 0x2A, 0x22, 0xF7,
            0xAA,
        ];
        let plain = [
            0xAA, 0xAA, 0xAA, 0x80, 0x00, 0x2A, 0xAA, 0xAA, 0xAA, 0xAA, 0x80, 0x00, 0x2A, 0x22,
            0xAA, 0xAA, 0xAA, 0xAA, 0xAA, 0xAA, 0xAA, 0xAA, 0xAA, 0xAA,
        ];
        let decoded = decode_packbits(&packed, plain.len());
        assert_eq!((&decoded.data[..], decoded.error), (&plain[..], None));
        assert_eq!(encode_packbits(&plain), packed);
        assert_eq!(decode_packbits(&packed, 4).data, plain[..4]);
        assert_eq!(decode_packbits(&[128, 0, 7], 10).data, [7]);
    }

    #[test]
    fn run_length_stops_at_its_end_marker() {
        let decoded = decode(&[1, 5, 6, 254, 9, 128, 0, 1], &Filter::RunLength, 100);
        assert_eq!((decoded.data, decoded.error), (vec![5, 6, 9, 9, 9], None));
    }

    #[test]
    fn run_length_keeps_what_it_can() {
        let decoded = decode(&[5, 1, 2], &Filter::RunLength, 100);
        assert_eq!(decoded.data, [1, 2]);
        assert!(decoded.error.is_some());
        assert!(decode(&[200], &Filter::RunLength, 9).error.is_some());
        let limited = decode(&[129, 7, 129, 7], &Filter::RunLength, 130);
        assert_eq!(limited.data.len(), 130);
        assert_eq!(limited.error, Some(CodecError::LimitExceeded));
    }

    #[test]
    fn round_trips() {
        let data: Vec<u8> = (0..3000_u32)
            .map(|i| if i % 700 < 300 { 9 } else { (i / 2) as u8 })
            .collect();
        for len in [0, 1, 2, 127, 128, 129, 130, 301, 3000] {
            let decoded = decode(&encode_run_length(&data[..len]), &Filter::RunLength, 3000);
            assert_eq!(decoded.error, None, "length {len}");
            assert_eq!(decoded.data, data[..len], "length {len}");
        }
    }
}

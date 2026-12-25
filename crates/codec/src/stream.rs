//! Decoding in small steps, so that a stream need not fit in memory.

use std::fmt;
use std::io::{self, Read};

use crate::ascii::{Ascii85Decoder, AsciiHexDecoder};
use crate::flate::{BrotliDecoder, FlateDecoder};
use crate::lzw::LzwDecoder;
use crate::predictor::RowPredictor;
use crate::run_length::{EndMarker, RunLengthDecoder};
use crate::{CodecError, Decoded, Filter, Predictor};

/// Decoded bytes to aim for in one step, and the size of the input buffer.
const STEP: usize = 64 * 1024;

/// The longest predicted row that [`FilterReader`] accepts, since it must hold one row.
const MAX_STREAMED_ROW: usize = 256 * 1024 * 1024;

/// What a decoder needs next.
#[derive(Debug)]
pub(crate) enum Status {
    /// More input. Bytes it did not use must be offered again.
    NeedInput,
    /// Another call; it stopped early or has produced enough.
    More,
    /// Nothing: the data ended. Holds a warning if the data was usable but not sound.
    Done(Option<CodecError>),
}

/// A decoder that can stop and resume at any point.
pub(crate) trait Engine: Send + Sync {
    /// Decodes `input` into `out`, stopping soon after `out` holds `target` bytes.
    ///
    /// Returns the number of input bytes used. `eof` says that nothing follows `input`; then the
    /// result is never [`Status::NeedInput`]. On an error, `out` holds what came before it.
    fn step(
        &mut self,
        input: &[u8],
        eof: bool,
        out: &mut Vec<u8>,
        target: usize,
    ) -> Result<(usize, Status), CodecError>;
}

/// A decoder followed by an optional predictor.
struct Pipeline {
    engine: Box<dyn Engine>,
    predictor: Option<RowPredictor>,
    /// Decoded bytes on their way to the predictor.
    unpredicted: Vec<u8>,
}

impl Pipeline {
    /// Returns `None` for filters that must see all their data at once.
    fn new(filter: &Filter, max_row: usize) -> Option<Result<Self, CodecError>> {
        let (engine, predictor): (Box<dyn Engine>, _) = match *filter {
            Filter::AsciiHex => (Box::new(AsciiHexDecoder::default()), None),
            Filter::Ascii85 => (Box::new(Ascii85Decoder::default()), None),
            Filter::RunLength => {
                let decoder = RunLengthDecoder::new(EndMarker::Expected);
                (Box::new(decoder), None)
            }
            Filter::Lzw {
                early_change,
                predictor,
            } => {
                let decoder = LzwDecoder::new(early_change);
                (Box::new(decoder), Some(predictor))
            }
            Filter::Flate(predictor) => (Box::new(FlateDecoder::new()), Some(predictor)),
            Filter::Brotli(predictor) => (Box::new(BrotliDecoder::new()), Some(predictor)),
            Filter::CcittFax(_) | Filter::Jbig2 { .. } => return None,
        };
        let predictor = predictor.filter(|predictor: &Predictor| predictor.kind != 1);
        let predictor = match predictor.map(|p| RowPredictor::new(p, max_row)).transpose() {
            Ok(predictor) => predictor,
            Err(error) => return Some(Err(error)),
        };
        Some(Ok(Self {
            engine,
            predictor,
            unpredicted: Vec::new(),
        }))
    }

    fn step(
        &mut self,
        input: &[u8],
        eof: bool,
        out: &mut Vec<u8>,
    ) -> Result<(usize, Status), CodecError> {
        let Some(predictor) = &mut self.predictor else {
            let target = out.len().saturating_add(STEP);
            return self.engine.step(input, eof, out, target);
        };
        self.unpredicted.clear();
        let result = self.engine.step(input, eof, &mut self.unpredicted, STEP);
        predictor.push(&self.unpredicted, out);
        match result {
            Ok((used, Status::Done(warning))) => {
                let row_warning = predictor.finish(out);
                Ok((used, Status::Done(warning.or(row_warning))))
            }
            Ok(progress) => Ok(progress),
            Err(error) => {
                predictor.finish(out);
                Err(error)
            }
        }
    }
}

/// Decodes a whole buffer with any filter that works in steps.
pub(crate) fn decode(data: &[u8], filter: &Filter, limit: usize) -> Decoded {
    let mut pipeline = match Pipeline::new(filter, limit) {
        Some(Ok(pipeline)) => pipeline,
        Some(Err(error)) => return Decoded::failed(error),
        None => return Decoded::failed(CodecError::Unsupported("filter")),
    };
    let mut rest = data;
    let mut out = Vec::new();
    let error = loop {
        let result = pipeline.step(rest, true, &mut out);
        if out.len() > limit {
            out.truncate(limit);
            break Some(CodecError::LimitExceeded);
        }
        match result {
            Ok((used, Status::More)) => rest = rest.get(used..).unwrap_or_default(),
            Ok((_, Status::Done(warning))) => break warning,
            Ok((_, Status::NeedInput)) => {
                break Some(CodecError::Corrupt("data ends too soon"));
            }
            Err(error) => break Some(error),
        }
    };
    Decoded { data: out, error }
}

/// Decodes a filter while reading, holding only a small part of the stream in memory.
///
/// Works with every [`Filter`] except [`Filter::CcittFax`] and [`Filter::Jbig2`], whose output is
/// a single bitmap. The source needs no buffering of its own.
///
/// Reading returns every byte that could be decoded. Damage that ends decoding is then reported
/// once as an [`io::Error`] of kind `InvalidData` that wraps a [`CodecError`]. Damage that does
/// not, such as a wrong checksum, is left in [`FilterReader::warning`].
///
/// # Examples
///
/// ```
/// use std::io::Read;
/// use rupdf_codec::{Filter, FilterReader};
///
/// let mut reader = FilterReader::new(&b"48656C6C6F>"[..], &Filter::AsciiHex)?;
/// let mut text = String::new();
/// reader.read_to_string(&mut text)?;
/// assert_eq!(text, "Hello");
/// # Ok::<(), Box<dyn std::error::Error>>(())
/// ```
pub struct FilterReader<R> {
    source: R,
    source_ended: bool,
    pipeline: Pipeline,
    read_buf: Box<[u8]>,
    input: Vec<u8>,
    decoded: Vec<u8>,
    /// Bytes of `decoded` already returned.
    returned: usize,
    done: bool,
    error: Option<CodecError>,
    warning: Option<CodecError>,
}

impl<R> fmt::Debug for FilterReader<R> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FilterReader")
            .field("done", &self.done)
            .field("warning", &self.warning)
            .finish_non_exhaustive()
    }
}

impl<R: Read> FilterReader<R> {
    /// Starts decoding `source`.
    ///
    /// # Errors
    ///
    /// Fails if the filter cannot be decoded in steps or its predictor options are invalid.
    pub fn new(source: R, filter: &Filter) -> Result<Self, CodecError> {
        let pipeline = Pipeline::new(filter, MAX_STREAMED_ROW)
            .unwrap_or(Err(CodecError::Unsupported("reading this filter in steps")))?;
        Ok(Self {
            source,
            source_ended: false,
            pipeline,
            read_buf: vec![0; STEP].into_boxed_slice(),
            input: Vec::new(),
            decoded: Vec::new(),
            returned: 0,
            done: false,
            error: None,
            warning: None,
        })
    }

    /// The problem found in data that could still be decoded to its end, if any.
    ///
    /// Complete only once reading has returned 0 bytes.
    pub fn warning(&self) -> Option<&CodecError> {
        self.warning.as_ref()
    }

    /// Returns the source, which may have been read past the end of the encoded data.
    pub fn into_inner(self) -> R {
        self.source
    }

    fn read_source(&mut self) -> io::Result<()> {
        let n = loop {
            match self.source.read(&mut self.read_buf) {
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                result => break result?,
            }
        };
        if n == 0 {
            self.source_ended = true;
        } else {
            self.input.extend_from_slice(&self.read_buf[..n]);
        }
        Ok(())
    }
}

impl<R: Read> Read for FilterReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        while self.returned == self.decoded.len() {
            if let Some(error) = self.error.take() {
                return Err(io::Error::new(io::ErrorKind::InvalidData, error));
            }
            if self.done {
                return Ok(0);
            }
            self.decoded.clear();
            self.returned = 0;
            if self.input.is_empty() && !self.source_ended {
                self.read_source()?;
            }
            match self
                .pipeline
                .step(&self.input, self.source_ended, &mut self.decoded)
            {
                Ok((used, status)) => {
                    self.input.drain(..used.min(self.input.len()));
                    match status {
                        Status::More => {}
                        Status::NeedInput if self.source_ended => {
                            self.done = true;
                            self.error = Some(CodecError::Corrupt("data ends too soon"));
                        }
                        Status::NeedInput => self.read_source()?,
                        Status::Done(warning) => {
                            self.done = true;
                            self.warning = warning;
                        }
                    }
                }
                Err(error) => {
                    self.done = true;
                    self.error = Some(error);
                }
            }
        }
        let ready = &self.decoded[self.returned..];
        let n = ready.len().min(buf.len());
        buf[..n].copy_from_slice(&ready[..n]);
        self.returned += n;
        Ok(n)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{encode_ascii85, encode_flate, encode_run_length};

    /// Returns one byte per call, the hardest case for a resumable decoder.
    struct Trickle<'a>(&'a [u8]);

    impl Read for Trickle<'_> {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let n = buf.len().min(1);
            self.0.read(&mut buf[..n])
        }
    }

    fn sample() -> Vec<u8> {
        (0..20_000_u32).map(|i| ((i * i) >> 9) as u8).collect()
    }

    #[test]
    fn reading_a_byte_at_a_time_matches_decoding_at_once() {
        let data = sample();
        let predictor = Predictor {
            kind: 12,
            colors: 3,
            bits_per_component: 8,
            columns: 11,
        };
        let cases = [
            (encode_ascii85(&data), Filter::Ascii85),
            (b"<~87cURDZ~>".to_vec(), Filter::Ascii85),
            (crate::encode_ascii_hex(&data), Filter::AsciiHex),
            (encode_run_length(&data), Filter::RunLength),
            (encode_flate(&data, 6), Filter::Flate(Predictor::default())),
            (encode_flate(&data, 6), Filter::Flate(predictor)),
            (
                crate::encode_brotli(&data, 5),
                Filter::Brotli(Predictor::default()),
            ),
            (
                vec![0x80, 0x0B, 0x60, 0x50, 0x22, 0x0C, 0x0C, 0x85, 0x01],
                Filter::Lzw {
                    early_change: true,
                    predictor: Predictor::default(),
                },
            ),
        ];
        for (encoded, filter) in cases {
            let whole = decode(&encoded, &filter, usize::MAX);
            let mut reader = FilterReader::new(Trickle(&encoded), &filter).unwrap();
            let mut read = Vec::new();
            reader.read_to_end(&mut read).unwrap();
            assert!(read == whole.data, "{filter:?} differs");
            assert_eq!(reader.warning(), whole.error.as_ref(), "{filter:?}");
        }
    }

    #[test]
    fn damage_is_reported_after_the_good_bytes() {
        let encoded = encode_flate(&sample(), 6);
        let half = &encoded[..encoded.len() / 2];
        let filter = Filter::Flate(Predictor::default());
        let mut reader = FilterReader::new(half, &filter).unwrap();
        let mut read = Vec::new();
        let error = reader.read_to_end(&mut read).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert!(!read.is_empty() && sample().starts_with(&read));
        assert_eq!(reader.read(&mut [0; 8]).unwrap(), 0);
    }

    #[test]
    fn bitmap_filters_cannot_be_read_in_steps() {
        let filter = Filter::Jbig2 { globals: None };
        assert!(FilterReader::new(io::empty(), &filter).is_err());
    }

    const _: () = {
        const fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<FilterReader<&[u8]>>();
    };
}

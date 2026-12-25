//! Compression of data that arrives in pieces.

use std::io::{self, Write};

use miniz_oxide::deflate::CompressionLevel;
use miniz_oxide::deflate::core::CompressorOxide;
use miniz_oxide::deflate::stream::deflate;
use miniz_oxide::{DataFormat, MZError, MZFlush, MZStatus};

/// Compresses everything written to it with Deflate.
pub(crate) struct Deflater<W> {
    out: W,
    state: Box<CompressorOxide>,
}

impl<W: Write> Deflater<W> {
    /// Writes a bare Deflate stream, as ZIP files hold.
    pub(crate) fn raw(out: W) -> Self {
        Self::new(out, DataFormat::Raw)
    }

    /// Writes a zlib stream, as PDF and PostScript hold.
    pub(crate) fn zlib(out: W) -> Self {
        Self::new(out, DataFormat::Zlib)
    }

    fn new(out: W, format: DataFormat) -> Self {
        Self {
            out,
            state: Box::new(CompressorOxide::with_format_and_level(
                format,
                CompressionLevel::DefaultLevel,
            )),
        }
    }

    pub(crate) fn finish(mut self) -> io::Result<W> {
        self.pump(&[], MZFlush::Finish)?;
        Ok(self.out)
    }

    fn pump(&mut self, mut input: &[u8], flush: MZFlush) -> io::Result<()> {
        let mut buffer = [0; 8192];
        loop {
            let result = deflate(&mut self.state, input, &mut buffer, flush);
            input = input.get(result.bytes_consumed..).unwrap_or_default();
            let written = buffer.get(..result.bytes_written).unwrap_or_default();
            self.out.write_all(written)?;
            match result.status {
                Ok(MZStatus::StreamEnd) => return Ok(()),
                // A full buffer means that more output may be waiting.
                Ok(_) if flush == MZFlush::Finish || result.bytes_written == buffer.len() => {}
                Ok(_) if input.is_empty() => return Ok(()),
                Ok(_) => {}
                // There was nothing left to do.
                Err(MZError::Buf) if flush == MZFlush::None && input.is_empty() => return Ok(()),
                Err(_) => return Err(io::Error::other("compression failed")),
            }
        }
    }
}

impl<W: Write> Write for Deflater<W> {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        self.pump(data, MZFlush::None)?;
        Ok(data.len())
    }

    /// Does nothing, because an early flush would make the result larger.
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use rupdf_codec::{Filter, Predictor, decode};

    use super::*;

    #[test]
    fn pieces_unpack_to_the_whole() {
        let data: Vec<u8> = (0..200_000_u32)
            .map(|i| (i.wrapping_mul(i) >> 7) as u8)
            .collect();
        let mut deflater = Deflater::zlib(Vec::new());
        for piece in data.chunks(777) {
            deflater.write_all(piece).expect("memory");
        }
        let packed = deflater.finish().expect("memory");
        let unpacked = decode(&packed, &Filter::Flate(Predictor::default()), data.len());
        assert_eq!(unpacked.error, None);
        assert!(unpacked.data == data);
    }

    #[test]
    fn nothing_is_a_valid_stream() {
        let packed = Deflater::raw(Vec::new()).finish().expect("memory");
        let unpacked = miniz_oxide::inflate::decompress_to_vec(&packed);
        assert_eq!(unpacked.ok(), Some(Vec::new()));
    }
}

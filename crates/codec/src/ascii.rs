//! `ASCIIHexDecode` and `ASCII85Decode`, both directions.

use crate::CodecError;
use crate::stream::{Engine, Status};

/// The white space PDF allows between encoded characters.
fn is_space(byte: u8) -> bool {
    matches!(byte, 0 | b'\t' | b'\n' | 0x0C | b'\r' | b' ')
}

/// Keeps the first warning and drops the rest.
fn warn(warning: &mut Option<CodecError>, what: &'static str) {
    warning.get_or_insert(CodecError::Corrupt(what));
}

#[derive(Default)]
pub(crate) struct AsciiHexDecoder {
    high: Option<u8>,
    warning: Option<CodecError>,
}

impl Engine for AsciiHexDecoder {
    fn step(
        &mut self,
        input: &[u8],
        eof: bool,
        out: &mut Vec<u8>,
        target: usize,
    ) -> Result<(usize, Status), CodecError> {
        for (i, &byte) in input.iter().enumerate() {
            if out.len() >= target {
                return Ok((i, Status::More));
            }
            if let Some(digit) = char::from(byte).to_digit(16) {
                let digit = digit as u8;
                match self.high.take() {
                    Some(high) => out.push((high << 4) | digit),
                    None => self.high = Some(digit),
                }
            } else if byte == b'>' {
                out.extend(self.high.take().map(|high| high << 4));
                return Ok((i + 1, Status::Done(self.warning.take())));
            } else if !is_space(byte) {
                warn(&mut self.warning, "invalid character in hexadecimal data");
            }
        }
        if !eof {
            return Ok((input.len(), Status::NeedInput));
        }
        out.extend(self.high.take().map(|high| high << 4));
        warn(&mut self.warning, "hexadecimal data has no end marker");
        Ok((input.len(), Status::Done(self.warning.take())))
    }
}

#[derive(Default)]
pub(crate) struct Ascii85Decoder {
    /// Digits of the current group, as one base 85 number.
    value: u64,
    count: u32,
    /// Set by the first character other than white space.
    started: bool,
    warning: Option<CodecError>,
}

impl Ascii85Decoder {
    /// Writes a full group, or the bytes a partial group stands for.
    fn flush(&mut self, out: &mut Vec<u8>) {
        if self.count == 1 {
            warn(&mut self.warning, "ASCII85 data ends in a lone character");
        }
        if self.count > 1 {
            // Missing digits count as the highest digit, 84.
            let value = (self.count..5).fold(self.value, |value, _| value * 85 + 84);
            if value > u64::from(u32::MAX) {
                warn(&mut self.warning, "ASCII85 group is out of range");
            }
            let bytes = (value as u32).to_be_bytes();
            out.extend(bytes.iter().take(self.count as usize - 1));
        }
        (self.value, self.count) = (0, 0);
    }
}

impl Engine for Ascii85Decoder {
    fn step(
        &mut self,
        input: &[u8],
        eof: bool,
        out: &mut Vec<u8>,
        target: usize,
    ) -> Result<(usize, Status), CodecError> {
        for (i, &byte) in input.iter().enumerate() {
            if out.len() >= target {
                return Ok((i, Status::More));
            }
            match byte {
                b'!'..=b'u' => {
                    // Until the next character arrives, `<` may be a digit or the start of `<~`.
                    let opening = byte == b'<' && !self.started;
                    self.value = self.value * 85 + u64::from(byte - b'!');
                    self.count += 1;
                    if self.count == 5 {
                        self.flush(out);
                    }
                    if opening {
                        self.started = true;
                        match input.get(i + 1) {
                            Some(b'~') => {
                                (self.value, self.count) = (0, 0);
                                return Ok((i + 2, Status::More));
                            }
                            None if !eof => {
                                (self.value, self.count, self.started) = (0, 0, false);
                                return Ok((i, Status::NeedInput));
                            }
                            _ => {}
                        }
                    }
                }
                b'z' if self.count == 0 => out.extend([0; 4]),
                b'~' => {
                    self.flush(out);
                    return Ok((i + 1, Status::Done(self.warning.take())));
                }
                _ if is_space(byte) => continue,
                _ => warn(&mut self.warning, "invalid character in ASCII85 data"),
            }
            self.started = true;
        }
        if !eof {
            return Ok((input.len(), Status::NeedInput));
        }
        self.flush(out);
        warn(&mut self.warning, "ASCII85 data has no end marker");
        Ok((input.len(), Status::Done(self.warning.take())))
    }
}

/// Bytes on each line of encoded text, so that lines stay under 80 characters.
const HEX_LINE: usize = 36;
const ASCII85_LINE: usize = 60;

/// Encodes `data` for `ASCIIHexDecode`, ending with `>`.
#[must_use]
pub fn encode_ascii_hex(data: &[u8]) -> Vec<u8> {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut out = Vec::with_capacity(data.len() * 2 + data.len() / HEX_LINE + 1);
    for (i, line) in data.chunks(HEX_LINE).enumerate() {
        if i > 0 {
            out.push(b'\n');
        }
        for byte in line {
            out.push(DIGITS[usize::from(byte >> 4)]);
            out.push(DIGITS[usize::from(byte & 15)]);
        }
    }
    out.push(b'>');
    out
}

/// Encodes `data` for `ASCII85Decode`, ending with `~>`.
#[must_use]
pub fn encode_ascii85(data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(data.len() / 4 * 5 + data.len() / ASCII85_LINE + 8);
    for (i, line) in data.chunks(ASCII85_LINE).enumerate() {
        if i > 0 {
            out.push(b'\n');
        }
        for group in line.chunks(4) {
            let mut padded = [0; 4];
            padded[..group.len()].copy_from_slice(group);
            let mut value = u32::from_be_bytes(padded);
            if value == 0 && group.len() == 4 {
                out.push(b'z');
                continue;
            }
            let mut digits = [0; 5];
            for digit in digits.iter_mut().rev() {
                *digit = b'!' + (value % 85) as u8;
                value /= 85;
            }
            out.extend(digits.iter().take(group.len() + 1));
        }
    }
    out.extend(b"~>");
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Decoded, Filter, decode};

    fn hex(data: &[u8]) -> Decoded {
        decode(data, &Filter::AsciiHex, 1000)
    }

    fn a85(data: &[u8]) -> Decoded {
        decode(data, &Filter::Ascii85, 1000)
    }

    #[test]
    fn hex_skips_space_and_pads_an_odd_digit() {
        assert_eq!(hex(b"4 8\n65 6C6c6F7>junk").data, b"Hellop");
        assert_eq!(hex(b"48>").error, None);
    }

    #[test]
    fn hex_reports_bad_characters_and_a_missing_end() {
        let decoded = hex(b"48xx65");
        assert_eq!(decoded.data, b"He");
        assert!(decoded.error.is_some());
        assert!(hex(b"4865").error.is_some());
    }

    #[test]
    fn ascii85_known_answers() {
        // "Man " is the classic example from the btoa documentation.
        assert_eq!(a85(b"9jqo^~>").data, b"Man ");
        assert_eq!(a85(b"<~9jqo^~>").data, b"Man ");
        assert_eq!(a85(b" <~z9jqo^\n9j~>").data, b"\0\0\0\0Man M");
        assert_eq!(a85(b"87cURDZ~>").data, b"Hello");
        assert_eq!(a85(b"<~>").data, b"");
        assert_eq!(a85(b"87cURDZ~>").error, None);
    }

    #[test]
    fn ascii85_keeps_a_leading_less_than_that_is_a_digit() {
        let encoded = encode_ascii85(&[0x55, 0, 0, 1]);
        assert_eq!(encoded.first(), Some(&b'<'), "test input must start with <");
        assert_eq!(a85(&encoded).data, [0x55, 0, 0, 1]);
    }

    #[test]
    fn ascii85_survives_damage() {
        assert!(a85(b"uuuuu~>").error.is_some());
        assert!(a85(b"9jqo^!~>").error.is_some());
        assert_eq!(a85(b"9jqo^{9jqo^").data, b"Man Man ");
    }

    #[test]
    fn encoders_round_trip() {
        for len in 0..200_u8 {
            let data: Vec<u8> = (0..len).map(|i| i.wrapping_mul(37) & 0xF8).collect();
            assert_eq!(hex(&encode_ascii_hex(&data)).data, data);
            let decoded = a85(&encode_ascii85(&data));
            assert_eq!((decoded.data, decoded.error), (data, None));
        }
    }
}

//! Reading ASN.1 in BER, and writing it in DER (ITU-T X.690).
//!
//! Signatures and key files in the wild use indefinite lengths and unsorted sets, which strict
//! DER readers refuse. This reader accepts them and keeps the original bytes, because digests are
//! computed over those.

use crate::syntax::PdfDate;

pub(super) const BOOLEAN: u8 = 0x01;
pub(super) const INTEGER: u8 = 0x02;
pub(super) const BIT_STRING: u8 = 0x03;
pub(super) const OCTET_STRING: u8 = 0x04;
pub(super) const NULL: u8 = 0x05;
pub(super) const OID: u8 = 0x06;
pub(super) const ENUMERATED: u8 = 0x0A;
pub(super) const UTC_TIME: u8 = 0x17;
pub(super) const GENERALIZED_TIME: u8 = 0x18;
pub(super) const SEQUENCE: u8 = 0x30;
pub(super) const SET: u8 = 0x31;

/// The bit that marks a value made of other values.
const CONSTRUCTED: u8 = 0x20;

/// Levels of values with indefinite length inside one another.
const MAX_DEPTH: usize = 32;

/// Returns the tag of a constructed value in the context of its parent.
pub(super) const fn context(number: u8) -> u8 {
    0xA0 | number
}

/// Returns the tag of a primitive value in the context of its parent.
pub(super) const fn context_primitive(number: u8) -> u8 {
    0x80 | number
}

/// One value.
#[derive(Debug, Clone, Copy)]
pub(super) struct Element<'a> {
    pub(super) tag: u8,
    /// The value without tag and length.
    pub(super) content: &'a [u8],
    /// The value with tag and length.
    pub(super) raw: &'a [u8],
}

/// Where the parts of a value are.
struct Measure {
    header: usize,
    content: usize,
    total: usize,
}

/// Measures the value at the start of `data`.
fn measure(data: &[u8], depth: usize) -> Option<Measure> {
    let tag = *data.first()?;
    // Tags above 30 take several bytes; no format read here has them.
    if tag & 0x1F == 0x1F {
        return None;
    }
    let first = *data.get(1)?;
    if first == 0x80 {
        if tag & CONSTRUCTED == 0 || depth >= MAX_DEPTH {
            return None;
        }
        let mut at = 2;
        loop {
            let rest = data.get(at..)?;
            if rest.starts_with(&[0, 0]) {
                return Some(Measure {
                    header: 2,
                    content: at - 2,
                    total: at + 2,
                });
            }
            at = at.checked_add(measure(rest, depth + 1)?.total)?;
        }
    }
    let (header, content) = if first < 0x80 {
        (2, usize::from(first))
    } else {
        let count = usize::from(first & 0x7F);
        let bytes = data.get(2..2 + count)?;
        let length = bytes.iter().try_fold(0_usize, |length, byte| {
            length.checked_mul(256)?.checked_add(usize::from(*byte))
        })?;
        (2 + count, length)
    };
    let total = header.checked_add(content)?;
    (total <= data.len()).then_some(Measure {
        header,
        content,
        total,
    })
}

/// Reads values one after another.
#[derive(Debug, Clone, Copy)]
pub(super) struct Reader<'a> {
    rest: &'a [u8],
}

impl<'a> Reader<'a> {
    pub(super) const fn new(data: &'a [u8]) -> Self {
        Self { rest: data }
    }

    /// Returns the next value if it has this tag.
    pub(super) fn read(&mut self, tag: u8) -> Option<Element<'a>> {
        if self.rest.first() == Some(&tag) {
            self.next()
        } else {
            None
        }
    }

    /// Returns a reader for the values inside the next one, if that has this tag.
    pub(super) fn enter(&mut self, tag: u8) -> Option<Self> {
        self.read(tag).map(|element| element.reader())
    }
}

impl<'a> Iterator for Reader<'a> {
    type Item = Element<'a>;

    fn next(&mut self) -> Option<Element<'a>> {
        let found = measure(self.rest, 0)?;
        let raw = self.rest.get(..found.total)?;
        let element = Element {
            tag: *raw.first()?,
            content: raw.get(found.header..found.header + found.content)?,
            raw,
        };
        self.rest = &self.rest[found.total..];
        Some(element)
    }
}

impl<'a> Element<'a> {
    /// Reads the only or first value of `data`.
    pub(super) fn parse(data: &'a [u8]) -> Option<Self> {
        Reader::new(data).next()
    }

    pub(super) const fn reader(&self) -> Reader<'a> {
        Reader::new(self.content)
    }

    /// Returns the bytes of an octet string, joining the parts it may be stored in.
    pub(super) fn octets(&self) -> Vec<u8> {
        let mut out = Vec::new();
        self.join_octets(&mut out, 0);
        out
    }

    fn join_octets(&self, out: &mut Vec<u8>, depth: usize) {
        if self.tag & CONSTRUCTED == 0 {
            out.extend_from_slice(self.content);
        } else if depth < MAX_DEPTH {
            for part in self.reader() {
                part.join_octets(out, depth + 1);
            }
        }
    }

    /// Returns the bytes of a bit string that fills whole bytes.
    pub(super) fn bits(&self) -> Option<&'a [u8]> {
        self.content.split_first().map(|(_, bits)| bits)
    }

    /// Returns the bytes of a number without leading zeros.
    pub(super) fn magnitude(&self) -> &'a [u8] {
        let zeros = self.content.iter().take_while(|byte| **byte == 0).count();
        &self.content[zeros..]
    }

    /// Returns a number that fits 64 bits and is not negative.
    pub(super) fn number(&self) -> Option<u64> {
        if self.content.first().is_none_or(|byte| byte & 0x80 != 0) {
            return None;
        }
        let bytes = self.magnitude();
        (bytes.len() <= 8).then(|| {
            bytes
                .iter()
                .fold(0_u64, |number, byte| number << 8 | u64::from(*byte))
        })
    }

    /// Returns a time as seconds since 1970.
    pub(super) fn time(&self) -> Option<i64> {
        let text = std::str::from_utf8(self.content).ok()?;
        let digits = text.bytes().take_while(u8::is_ascii_digit).count();
        let (moment, rest) = text.split_at(digits);
        let century = match (self.tag, digits) {
            (UTC_TIME, 10 | 12) if moment < "50" => "20",
            (UTC_TIME, 10 | 12) => "19",
            (GENERALIZED_TIME, 10 | 12 | 14) => "",
            _ => return None,
        };
        // Fractions of a second do not matter here.
        let zone = rest.trim_start_matches(|c: char| c == '.' || c == ',' || c.is_ascii_digit());
        let zone = match zone.as_bytes() {
            [] | [b'Z'] => "Z".to_owned(),
            [_, _, _, _, _] => format!("{}'{}", zone.get(..3)?, zone.get(3..)?),
            _ => return None,
        };
        PdfDate::parse(&format!("D:{century}{moment}{zone}")).map(|date| date.to_unix())
    }

    /// Returns the text of any of the string types.
    pub(super) fn text(&self) -> Option<String> {
        match self.tag {
            // UTF-8, numeric, printable, IA5, visible, and names in context.
            0x0C | 0x12 | 0x13 | 0x16 | 0x1A | 0x81 | 0x82 | 0x86 => {
                Some(String::from_utf8_lossy(self.content).into_owned())
            }
            // Teletex strings hold Latin-1 in practice.
            0x14 => Some(self.content.iter().map(|byte| char::from(*byte)).collect()),
            // BMP string
            0x1E => {
                let (units, _) = self.content.as_chunks::<2>();
                let units = units.iter().map(|unit| u16::from_be_bytes(*unit));
                Some(
                    char::decode_utf16(units)
                        .map(|unit| unit.unwrap_or(char::REPLACEMENT_CHARACTER))
                        .collect(),
                )
            }
            _ => None,
        }
    }
}

/// Writes an object identifier with dots.
pub(super) fn oid_text(content: &[u8]) -> String {
    let mut arcs: Vec<u64> = Vec::new();
    let mut arc = 0_u64;
    for byte in content {
        arc = arc.wrapping_shl(7) | u64::from(byte & 0x7F);
        if byte & 0x80 == 0 {
            if arcs.is_empty() {
                let first = (arc / 40).min(2);
                arcs.push(first);
                arc -= first * 40;
            }
            arcs.push(arc);
            arc = 0;
        }
    }
    let arcs: Vec<String> = arcs.iter().map(u64::to_string).collect();
    arcs.join(".")
}

/// Writes one value.
pub(super) fn encode(tag: u8, content: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(content.len() + 6);
    out.push(tag);
    if let Ok(short) = u8::try_from(content.len())
        && short < 0x80
    {
        out.push(short);
    } else {
        let bytes = content.len().to_be_bytes();
        let zeros = bytes.iter().take_while(|byte| **byte == 0).count();
        // At most 8 bytes, so the count fits.
        out.push(0x80 | (bytes.len() - zeros) as u8);
        out.extend_from_slice(&bytes[zeros..]);
    }
    out.extend_from_slice(content);
    out
}

/// Writes a value made of others.
pub(super) fn join<P: AsRef<[u8]>>(tag: u8, parts: impl IntoIterator<Item = P>) -> Vec<u8> {
    let mut content = Vec::new();
    for part in parts {
        content.extend_from_slice(part.as_ref());
    }
    encode(tag, &content)
}

/// Writes a sequence.
pub(super) fn sequence<const N: usize>(parts: [Vec<u8>; N]) -> Vec<u8> {
    join(SEQUENCE, parts)
}

/// Writes a set, sorted as DER asks.
pub(super) fn set_of(tag: u8, mut parts: Vec<Vec<u8>>) -> Vec<u8> {
    parts.sort();
    join(tag, parts)
}

/// Writes an object identifier from its encoded arcs.
pub(super) fn oid(arcs: &[u8]) -> Vec<u8> {
    encode(OID, arcs)
}

pub(super) fn octets(bytes: &[u8]) -> Vec<u8> {
    encode(OCTET_STRING, bytes)
}

/// Writes a number that is not negative, from its bytes.
pub(super) fn integer(magnitude: &[u8]) -> Vec<u8> {
    let zeros = magnitude.iter().take_while(|byte| **byte == 0).count();
    let digits = &magnitude[zeros..];
    let mut content = Vec::with_capacity(digits.len() + 1);
    if digits.first().is_none_or(|byte| byte & 0x80 != 0) {
        content.push(0);
    }
    content.extend_from_slice(digits);
    encode(INTEGER, &content)
}

/// Writes an algorithm identifier. `parameters` is a complete value, or empty for none.
pub(super) fn algorithm(arcs: &[u8], parameters: &[u8]) -> Vec<u8> {
    join(SEQUENCE, [oid(arcs).as_slice(), parameters])
}

/// Writes a time in UTC, as certificates and signatures do: two-digit years until 2049.
pub(super) fn time(seconds: i64) -> Option<Vec<u8>> {
    let date = PdfDate::from_unix(seconds)?;
    let rest = format!(
        "{:02}{:02}{:02}{:02}{:02}Z",
        date.month, date.day, date.hour, date.minute, date.second
    );
    Some(if (1950..2050).contains(&date.year) {
        let text = format!("{:02}{rest}", date.year % 100);
        encode(UTC_TIME, text.as_bytes())
    } else {
        encode(
            GENERALIZED_TIME,
            format!("{:04}{rest}", date.year).as_bytes(),
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lengths_round_trip() {
        for length in [0, 1, 127, 128, 255, 256, 70_000] {
            let bytes = octets(&vec![7; length]);
            let read = Element::parse(&bytes).expect("a value");
            assert_eq!((read.tag, read.content.len()), (OCTET_STRING, length));
            assert_eq!(read.raw.len(), bytes.len());
        }
    }

    #[test]
    fn indefinite_lengths_are_read() {
        let bytes = [0x30, 0x80, 0x24, 0x80, 4, 1, 9, 4, 1, 8, 0, 0, 0, 0, 0xFF];
        let outer = Element::parse(&bytes).expect("a sequence");
        assert_eq!(outer.raw.len(), 14);
        let inner = outer.reader().next().expect("a string");
        assert_eq!(inner.octets(), [9, 8]);
        assert!(Element::parse(&bytes[..12]).is_none());
        // Never ends, and nests without limit.
        let hostile = [0x30, 0x80].repeat(10_000);
        assert!(Element::parse(&hostile).is_none());
    }

    #[test]
    fn times_and_identifiers() {
        let element = encode(UTC_TIME, b"260102030405Z");
        let read = Element::parse(&element).and_then(|value| value.time());
        let date = PdfDate::parse("D:20260102030405Z").expect("a date");
        assert_eq!(read, Some(date.to_unix()));
        assert_eq!(time(date.to_unix()), Some(element));
        let zoned = encode(GENERALIZED_TIME, b"20260102040405.25+0100");
        let read = Element::parse(&zoned).and_then(|value| value.time());
        assert_eq!(read, Some(date.to_unix()));
        assert_eq!(
            oid_text(&[0x2A, 0x86, 0x48, 0x86, 0xF7, 0x0D, 1, 7, 2]),
            "1.2.840.113549.1.7.2"
        );
        assert_eq!(integer(&[0, 0x80]), [2, 2, 0, 0x80]);
        assert_eq!(integer(&[]), [2, 1, 0]);
    }
}

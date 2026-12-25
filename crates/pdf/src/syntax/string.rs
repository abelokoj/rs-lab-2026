//! String objects, text strings (ISO 32000-2, 7.9.2), and dates (7.9.4).

use std::fmt;
use std::sync::Arc;

/// The characters of `PDFDocEncoding` for codes 0x18 to 0x1F (ISO 32000-2, table D.2).
const PDF_DOC_LOW: [char; 8] = [
    '\u{02D8}', '\u{02C7}', '\u{02C6}', '\u{02D9}', '\u{02DD}', '\u{02DB}', '\u{02DA}', '\u{02DC}',
];

/// The characters of `PDFDocEncoding` for codes 0x80 to 0xA0 (ISO 32000-2, table D.2).
const PDF_DOC_HIGH: [char; 33] = [
    '\u{2022}', '\u{2020}', '\u{2021}', '\u{2026}', '\u{2014}', '\u{2013}', '\u{0192}', '\u{2044}',
    '\u{2039}', '\u{203A}', '\u{2212}', '\u{2030}', '\u{201E}', '\u{201C}', '\u{201D}', '\u{2018}',
    '\u{2019}', '\u{201A}', '\u{2122}', '\u{FB01}', '\u{FB02}', '\u{0141}', '\u{0152}', '\u{0160}',
    '\u{0178}', '\u{017D}', '\u{0131}', '\u{0142}', '\u{0153}', '\u{0161}', '\u{017E}', '\u{FFFD}',
    '\u{20AC}',
];

const UTF16_BE_MARK: &[u8] = &[0xFE, 0xFF];
const UTF16_LE_MARK: &[u8] = &[0xFF, 0xFE];
const UTF8_MARK: &[u8] = &[0xEF, 0xBB, 0xBF];

/// A string object: bytes, plus whether the file wrote them in hexadecimal.
///
/// Equality compares the bytes only.
#[derive(Debug, Clone)]
pub struct PdfString {
    bytes: Arc<[u8]>,
    hex: bool,
}

impl PdfString {
    /// Creates a string that prints in parentheses.
    #[must_use]
    pub fn new(bytes: impl AsRef<[u8]>) -> Self {
        Self {
            bytes: Arc::from(bytes.as_ref()),
            hex: false,
        }
    }

    /// Creates a string that prints in hexadecimal.
    #[must_use]
    pub fn new_hex(bytes: impl AsRef<[u8]>) -> Self {
        Self {
            bytes: Arc::from(bytes.as_ref()),
            hex: true,
        }
    }

    /// Encodes `text` as a text string: `PDFDocEncoding` when it fits, otherwise UTF-16.
    #[must_use]
    pub fn from_text(text: &str) -> Self {
        if let Some(bytes) = encode_pdf_doc(text) {
            let ambiguous = [UTF16_BE_MARK, UTF16_LE_MARK, UTF8_MARK]
                .iter()
                .any(|mark| bytes.starts_with(mark));
            if !ambiguous {
                return Self::new(bytes);
            }
        }
        let mut bytes = UTF16_BE_MARK.to_vec();
        bytes.extend(text.encode_utf16().flat_map(u16::to_be_bytes));
        Self::new(bytes)
    }

    /// Decodes a text string: UTF-16 or UTF-8 when marked as such, otherwise `PDFDocEncoding`.
    #[must_use]
    pub fn to_text(&self) -> String {
        let bytes = self.as_bytes();
        if let Some(rest) = bytes.strip_prefix(UTF16_BE_MARK) {
            strip_language(&decode_utf16(rest, u16::from_be_bytes))
        } else if let Some(rest) = bytes.strip_prefix(UTF16_LE_MARK) {
            strip_language(&decode_utf16(rest, u16::from_le_bytes))
        } else if let Some(rest) = bytes.strip_prefix(UTF8_MARK) {
            strip_language(&String::from_utf8_lossy(rest))
        } else {
            decode_pdf_doc(bytes)
        }
    }

    /// Returns the bytes of the string.
    #[must_use]
    pub fn as_bytes(&self) -> &[u8] {
        &self.bytes
    }

    /// Returns whether the string prints in hexadecimal.
    #[must_use]
    pub const fn is_hex(&self) -> bool {
        self.hex
    }

    /// Returns the same string form around other bytes.
    pub(crate) fn with_bytes(&self, bytes: Vec<u8>) -> Self {
        Self {
            bytes: bytes.into(),
            hex: self.hex,
        }
    }
}

impl PartialEq for PdfString {
    fn eq(&self, other: &Self) -> bool {
        self.bytes == other.bytes
    }
}

impl Eq for PdfString {}

impl From<Vec<u8>> for PdfString {
    fn from(bytes: Vec<u8>) -> Self {
        Self::new(bytes)
    }
}

fn decode_utf16(bytes: &[u8], unit: fn([u8; 2]) -> u16) -> String {
    let units = bytes.as_chunks::<2>().0.iter().copied().map(unit);
    char::decode_utf16(units)
        .map(|decoded| decoded.unwrap_or(char::REPLACEMENT_CHARACTER))
        .collect()
}

/// Removes language marks: a code between two escape characters (ISO 32000-2, 7.9.2.2.2).
fn strip_language(text: &str) -> String {
    const ESCAPE: char = '\u{1B}';
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some((before, after)) = rest.split_once(ESCAPE) {
        out.push_str(before);
        let code_end = after
            .char_indices()
            .take(8)
            .find(|(_, c)| *c == ESCAPE)
            .map(|(at, _)| at + ESCAPE.len_utf8());
        rest = code_end.and_then(|end| after.get(end..)).unwrap_or(after);
    }
    out.push_str(rest);
    out
}

/// Decodes `PDFDocEncoding`. Undefined codes become U+FFFD.
#[must_use]
pub fn decode_pdf_doc(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| pdf_doc_char(*byte)).collect()
}

/// Encodes text in `PDFDocEncoding`, or returns `None` if a character is not in it.
#[must_use]
pub fn encode_pdf_doc(text: &str) -> Option<Vec<u8>> {
    text.chars().map(pdf_doc_byte).collect()
}

fn pdf_doc_char(byte: u8) -> char {
    match byte {
        0x18..=0x1F => PDF_DOC_LOW[usize::from(byte - 0x18)],
        0x80..=0xA0 => PDF_DOC_HIGH[usize::from(byte - 0x80)],
        0x7F | 0xAD => char::REPLACEMENT_CHARACTER,
        _ => char::from(byte),
    }
}

fn pdf_doc_byte(c: char) -> Option<u8> {
    if c == char::REPLACEMENT_CHARACTER {
        return None;
    }
    if let Some(at) = PDF_DOC_LOW.iter().position(|low| *low == c) {
        return u8::try_from(at + 0x18).ok();
    }
    if let Some(at) = PDF_DOC_HIGH.iter().position(|high| *high == c) {
        return u8::try_from(at + 0x80).ok();
    }
    match c {
        '\t' | '\n' | '\r' | ' '..='~' | '\u{A1}'..='\u{AC}' | '\u{AE}'..='\u{FF}' => {
            u8::try_from(u32::from(c)).ok()
        }
        _ => None,
    }
}

/// A date and time as PDF stores it: `D:YYYYMMDDHHmmSSOHH'mm`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct PdfDate {
    /// Year, 0 to 9999.
    pub year: u16,
    /// Month, 1 to 12.
    pub month: u8,
    /// Day, 1 to 31.
    pub day: u8,
    /// Hour, 0 to 23.
    pub hour: u8,
    /// Minute, 0 to 59.
    pub minute: u8,
    /// Second, 0 to 59.
    pub second: u8,
    /// Minutes ahead of UTC, or `None` when the file does not say.
    pub utc_offset: Option<i16>,
}

impl PdfDate {
    /// Reads a date, allowing a missing `D:` and missing trailing fields.
    #[must_use]
    pub fn parse(text: &str) -> Option<Self> {
        let text = text.trim();
        let mut rest = text.strip_prefix("D:").unwrap_or(text).as_bytes();
        let year = u16::try_from(digits(&mut rest, 4)?).ok()?;
        let mut field = |default: u8, low: u8, high: u8| match digits(&mut rest, 2) {
            Some(value) => u8::try_from(value)
                .ok()
                .filter(|value| (low..=high).contains(value)),
            None => Some(default),
        };
        let month = field(1, 1, 12)?;
        let day = field(1, 1, 31)?;
        let hour = field(0, 0, 23)?;
        let minute = field(0, 0, 59)?;
        // 60 is a leap second.
        let second = field(0, 0, 60)?.min(59);
        let utc_offset = match rest.split_first() {
            Some((b'Z' | b'z', _)) => Some(0),
            Some((sign @ (b'+' | b'-'), after)) => {
                let mut after = after;
                let hours = digits(&mut after, 2).unwrap_or(0).min(23);
                after = after.strip_prefix(b"'").unwrap_or(after);
                let minutes = digits(&mut after, 2).unwrap_or(0).min(59);
                let total = i16::try_from(hours * 60 + minutes).ok()?;
                Some(if *sign == b'-' { -total } else { total })
            }
            _ => None,
        };
        Some(Self {
            year,
            month,
            day,
            hour,
            minute,
            second,
            utc_offset,
        })
    }

    /// Converts seconds since 1970-01-01 UTC, or `None` outside years 0 to 9999.
    #[must_use]
    pub fn from_unix(seconds: i64) -> Option<Self> {
        let days = seconds.div_euclid(86_400);
        let time = seconds.rem_euclid(86_400);
        // Days to a civil date, counting years from March so that leap days come last.
        let shifted = days.checked_add(719_468)?;
        let era = shifted.div_euclid(146_097);
        let day_of_era = shifted.rem_euclid(146_097);
        let year_of_era =
            (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
        let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
        let shifted_month = (5 * day_of_year + 2) / 153;
        let day = day_of_year - (153 * shifted_month + 2) / 5 + 1;
        let month = if shifted_month < 10 {
            shifted_month + 3
        } else {
            shifted_month - 9
        };
        let year = era * 400 + year_of_era + i64::from(month <= 2);
        Some(Self {
            year: u16::try_from(year).ok().filter(|year| *year <= 9_999)?,
            month: u8::try_from(month).ok()?,
            day: u8::try_from(day).ok()?,
            hour: u8::try_from(time / 3_600).ok()?,
            minute: u8::try_from(time / 60 % 60).ok()?,
            second: u8::try_from(time % 60).ok()?,
            utc_offset: Some(0),
        })
    }

    /// Returns seconds since 1970-01-01 UTC, taking a missing offset as UTC.
    #[must_use]
    pub fn to_unix(&self) -> i64 {
        let month = i64::from(self.month);
        let year = i64::from(self.year) - i64::from(month <= 2);
        let era = year.div_euclid(400);
        let year_of_era = year.rem_euclid(400);
        let day_of_year = (153 * ((month + 9) % 12) + 2) / 5 + i64::from(self.day) - 1;
        let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
        let days = era * 146_097 + day_of_era - 719_468;
        days * 86_400
            + i64::from(self.hour) * 3_600
            + i64::from(self.minute) * 60
            + i64::from(self.second)
            - i64::from(self.utc_offset.unwrap_or(0)) * 60
    }

    /// Returns the date as a string object.
    #[must_use]
    pub fn to_pdf_string(&self) -> PdfString {
        PdfString::new(self.to_string())
    }
}

impl fmt::Display for PdfDate {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "D:{:04}{:02}{:02}{:02}{:02}{:02}",
            self.year, self.month, self.day, self.hour, self.minute, self.second
        )?;
        match self.utc_offset {
            None => Ok(()),
            Some(0) => f.write_str("Z"),
            Some(offset) => {
                let sign = if offset < 0 { '-' } else { '+' };
                let minutes = offset.unsigned_abs();
                write!(f, "{sign}{:02}'{:02}'", minutes / 60, minutes % 60)
            }
        }
    }
}

/// Takes exactly `count` digits off the front of `bytes`, or none.
fn digits(bytes: &mut &[u8], count: usize) -> Option<u32> {
    let (head, tail) = bytes.split_at_checked(count)?;
    if !head.iter().all(u8::is_ascii_digit) {
        return None;
    }
    *bytes = tail;
    Some(
        head.iter()
            .fold(0, |total, digit| total * 10 + u32::from(digit - b'0')),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_strings_round_trip_in_the_smallest_encoding() {
        for text in [
            "",
            "plain",
            "caf\u{e9} \u{2022} \u{20ac}",
            "\u{4e2d}\u{1F600}",
            "\u{fe}\u{ff}x",
        ] {
            assert_eq!(PdfString::from_text(text).to_text(), text, "{text:?}");
        }
        assert_eq!(PdfString::from_text("\u{20ac}").as_bytes(), [0xA0]);
        assert!(
            PdfString::from_text("\u{4e2d}")
                .as_bytes()
                .starts_with(UTF16_BE_MARK)
        );
    }

    #[test]
    fn reads_every_text_encoding() {
        assert_eq!(PdfString::new(b"\xFF\xFEA\0").to_text(), "A");
        assert_eq!(PdfString::new(b"\xEF\xBB\xBF\xC3\xA9").to_text(), "\u{e9}");
        assert_eq!(
            PdfString::new(b"\xFE\xFF\0\x1B\0e\0n\0\x1B\0A").to_text(),
            "A"
        );
        // An odd last byte and a lone surrogate do not break the rest.
        assert_eq!(
            PdfString::new(b"\xFE\xFF\xD8\0\0A\0").to_text(),
            "\u{FFFD}A"
        );
    }

    #[test]
    fn dates_round_trip() {
        let date = PdfDate::parse("D:20260228235958-08'30'").expect("a full date");
        assert_eq!(date.utc_offset, Some(-510));
        assert_eq!(date.to_string(), "D:20260228235958-08'30'");
        assert_eq!(
            PdfDate::parse("2026").map(|d| (d.month, d.day)),
            Some((1, 1))
        );
        assert_eq!(PdfDate::parse("D:20261301"), None);
        for seconds in [0, 951_782_400, 1_790_000_123, -1] {
            let date = PdfDate::from_unix(seconds).expect("in range");
            assert_eq!(date.to_unix(), seconds, "{date}");
        }
    }
}

use chardetng::EncodingDetector;

/// How bytes stand for characters.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum Encoding {
    /// UTF-8.
    Utf8,
    /// UTF-16, low byte first.
    Utf16Le,
    /// UTF-16, high byte first.
    Utf16Be,
    /// ISO 8859-1, where every byte is the Unicode character with the same number.
    Latin1,
    /// Windows code page 1250, Central European.
    Windows1250,
    /// Windows code page 1251, Cyrillic.
    Windows1251,
    /// Windows code page 1252, Western European.
    Windows1252,
    /// Windows code page 1253, Greek.
    Windows1253,
    /// Windows code page 1254, Turkish.
    Windows1254,
    /// Windows code page 1255, Hebrew.
    Windows1255,
    /// Windows code page 1256, Arabic.
    Windows1256,
    /// Windows code page 1257, Baltic.
    Windows1257,
    /// Windows code page 1258, Vietnamese.
    Windows1258,
    /// Windows code page 874, Thai.
    Windows874,
    /// ISO 8859-2, Central European.
    Iso8859_2,
    /// ISO 8859-3, South European.
    Iso8859_3,
    /// ISO 8859-4, North European.
    Iso8859_4,
    /// ISO 8859-5, Cyrillic.
    Iso8859_5,
    /// ISO 8859-6, Arabic.
    Iso8859_6,
    /// ISO 8859-7, Greek.
    Iso8859_7,
    /// ISO 8859-8, Hebrew.
    Iso8859_8,
    /// ISO 8859-9, Turkish; read as its superset, Windows-1254.
    Iso8859_9,
    /// ISO 8859-10, Nordic.
    Iso8859_10,
    /// ISO 8859-11, Thai; read as its superset, Windows-874.
    Iso8859_11,
    /// ISO 8859-13, Baltic.
    Iso8859_13,
    /// ISO 8859-14, Celtic.
    Iso8859_14,
    /// ISO 8859-15, Western European with the euro sign.
    Iso8859_15,
    /// ISO 8859-16, South-Eastern European.
    Iso8859_16,
    /// KOI8-R, Russian.
    Koi8R,
    /// KOI8-U, Ukrainian.
    Koi8U,
    /// Classic Mac OS Roman.
    MacRoman,
    /// Classic Mac OS Cyrillic.
    MacCyrillic,
    /// Shift JIS, Japanese, with the Windows extensions.
    ShiftJis,
    /// EUC-JP, Japanese.
    EucJp,
    /// ISO 2022-JP, Japanese.
    Iso2022Jp,
    /// EUC-KR, Korean, with the Windows extensions.
    EucKr,
    /// GB 18030, Chinese; also reads GBK and GB 2312.
    Gb18030,
    /// Big5, Chinese, with the Hong Kong characters.
    Big5,
    /// DOS code page 437, used for names in old archives.
    Cp437,
    /// DOS code page 866, Cyrillic.
    Cp866,
}

/// Encodings that `encoding_rs` implements. Where two share a decoder, the preferred one is first.
const SHARED: [Encoding; 38] = [
    Encoding::Utf8,
    Encoding::Utf16Le,
    Encoding::Utf16Be,
    Encoding::Windows1250,
    Encoding::Windows1251,
    Encoding::Windows1252,
    Encoding::Windows1253,
    Encoding::Windows1254,
    Encoding::Windows1255,
    Encoding::Windows1256,
    Encoding::Windows1257,
    Encoding::Windows1258,
    Encoding::Windows874,
    Encoding::Iso8859_2,
    Encoding::Iso8859_3,
    Encoding::Iso8859_4,
    Encoding::Iso8859_5,
    Encoding::Iso8859_6,
    Encoding::Iso8859_7,
    Encoding::Iso8859_8,
    Encoding::Iso8859_9,
    Encoding::Iso8859_10,
    Encoding::Iso8859_11,
    Encoding::Iso8859_13,
    Encoding::Iso8859_14,
    Encoding::Iso8859_15,
    Encoding::Iso8859_16,
    Encoding::Koi8R,
    Encoding::Koi8U,
    Encoding::MacRoman,
    Encoding::MacCyrillic,
    Encoding::ShiftJis,
    Encoding::EucJp,
    Encoding::Iso2022Jp,
    Encoding::EucKr,
    Encoding::Gb18030,
    Encoding::Big5,
    Encoding::Cp866,
];

/// The upper half of code page 437. The lower half is ASCII.
const CP437_HIGH: [char; 128] = [
    'Ç', 'ü', 'é', 'â', 'ä', 'à', 'å', 'ç', 'ê', 'ë', 'è', 'ï', 'î', 'ì', 'Ä', 'Å', //
    'É', 'æ', 'Æ', 'ô', 'ö', 'ò', 'û', 'ù', 'ÿ', 'Ö', 'Ü', '¢', '£', '¥', '₧', 'ƒ', //
    'á', 'í', 'ó', 'ú', 'ñ', 'Ñ', 'ª', 'º', '¿', '⌐', '¬', '½', '¼', '¡', '«', '»', //
    '░', '▒', '▓', '│', '┤', '╡', '╢', '╖', '╕', '╣', '║', '╗', '╝', '╜', '╛', '┐', //
    '└', '┴', '┬', '├', '─', '┼', '╞', '╟', '╚', '╔', '╩', '╦', '╠', '═', '╬', '╧', //
    '╨', '╤', '╥', '╙', '╘', '╒', '╓', '╫', '╪', '┘', '┌', '█', '▄', '▌', '▐', '▀', //
    'α', 'ß', 'Γ', 'π', 'Σ', 'σ', 'µ', 'τ', 'Φ', 'Θ', 'Ω', 'δ', '∞', 'φ', 'ε', '∩', //
    '≡', '±', '≥', '≤', '⌠', '⌡', '÷', '≈', '°', '∙', '·', '√', 'ⁿ', '²', '■', '\u{A0}',
];

/// How much text [`detect_encoding`] studies when it has to guess from letter frequencies.
const DETECTION_SAMPLE: usize = 1 << 20;

impl Encoding {
    /// Finds an encoding by the name used in HTML and XML, such as `utf-8` or `windows-1252`.
    ///
    /// Follows the WHATWG Encoding Standard, so `iso-8859-1` gives [`Windows1252`], which is what
    /// files with that label contain. DOS code page 437 is also known.
    ///
    /// [`Windows1252`]: Self::Windows1252
    #[must_use]
    pub fn from_label(label: &str) -> Option<Self> {
        let label = label.trim();
        if ["cp437", "ibm437", "437", "cspc8codepage437"]
            .iter()
            .any(|known| known.eq_ignore_ascii_case(label))
        {
            return Some(Self::Cp437);
        }
        Self::from_shared(encoding_rs::Encoding::for_label(label.as_bytes())?)
    }

    fn from_shared(encoding: &'static encoding_rs::Encoding) -> Option<Self> {
        if encoding == encoding_rs::GBK {
            return Some(Self::Gb18030);
        }
        if encoding == encoding_rs::ISO_8859_8_I {
            return Some(Self::Iso8859_8);
        }
        SHARED
            .into_iter()
            .find(|candidate| candidate.shared() == Some(encoding))
    }

    /// Returns the `encoding_rs` decoder, or `None` for the encodings decoded here.
    fn shared(self) -> Option<&'static encoding_rs::Encoding> {
        Some(match self {
            Self::Latin1 | Self::Cp437 => return None,
            Self::Utf8 => encoding_rs::UTF_8,
            Self::Utf16Le => encoding_rs::UTF_16LE,
            Self::Utf16Be => encoding_rs::UTF_16BE,
            Self::Windows1250 => encoding_rs::WINDOWS_1250,
            Self::Windows1251 => encoding_rs::WINDOWS_1251,
            Self::Windows1252 => encoding_rs::WINDOWS_1252,
            Self::Windows1253 => encoding_rs::WINDOWS_1253,
            Self::Windows1254 | Self::Iso8859_9 => encoding_rs::WINDOWS_1254,
            Self::Windows1255 => encoding_rs::WINDOWS_1255,
            Self::Windows1256 => encoding_rs::WINDOWS_1256,
            Self::Windows1257 => encoding_rs::WINDOWS_1257,
            Self::Windows1258 => encoding_rs::WINDOWS_1258,
            Self::Windows874 | Self::Iso8859_11 => encoding_rs::WINDOWS_874,
            Self::Iso8859_2 => encoding_rs::ISO_8859_2,
            Self::Iso8859_3 => encoding_rs::ISO_8859_3,
            Self::Iso8859_4 => encoding_rs::ISO_8859_4,
            Self::Iso8859_5 => encoding_rs::ISO_8859_5,
            Self::Iso8859_6 => encoding_rs::ISO_8859_6,
            Self::Iso8859_7 => encoding_rs::ISO_8859_7,
            Self::Iso8859_8 => encoding_rs::ISO_8859_8,
            Self::Iso8859_10 => encoding_rs::ISO_8859_10,
            Self::Iso8859_13 => encoding_rs::ISO_8859_13,
            Self::Iso8859_14 => encoding_rs::ISO_8859_14,
            Self::Iso8859_15 => encoding_rs::ISO_8859_15,
            Self::Iso8859_16 => encoding_rs::ISO_8859_16,
            Self::Koi8R => encoding_rs::KOI8_R,
            Self::Koi8U => encoding_rs::KOI8_U,
            Self::MacRoman => encoding_rs::MACINTOSH,
            Self::MacCyrillic => encoding_rs::X_MAC_CYRILLIC,
            Self::ShiftJis => encoding_rs::SHIFT_JIS,
            Self::EucJp => encoding_rs::EUC_JP,
            Self::Iso2022Jp => encoding_rs::ISO_2022_JP,
            Self::EucKr => encoding_rs::EUC_KR,
            Self::Gb18030 => encoding_rs::GB18030,
            Self::Big5 => encoding_rs::BIG5,
            Self::Cp866 => encoding_rs::IBM866,
        })
    }
}

/// Decodes `bytes`, replacing invalid sequences with U+FFFD.
///
/// A byte order mark that belongs to `encoding` is removed.
#[must_use]
pub fn decode(bytes: &[u8], encoding: Encoding) -> String {
    match encoding.shared() {
        Some(shared) => shared.decode_with_bom_removal(bytes).0.into_owned(),
        None if encoding == Encoding::Cp437 => bytes
            .iter()
            .map(|&byte| match byte.checked_sub(128) {
                Some(high) => CP437_HIGH[usize::from(high)],
                None => char::from(byte),
            })
            .collect(),
        None => bytes.iter().copied().map(char::from).collect(),
    }
}

/// Guesses the encoding of `bytes`.
///
/// Looks for a byte order mark, then for the zero bytes of UTF-16, then for valid UTF-8, and
/// last at how often each character occurs. Plain ASCII is reported as UTF-8.
#[must_use]
pub fn detect_encoding(bytes: &[u8]) -> Encoding {
    if let Some((shared, _)) = encoding_rs::Encoding::for_bom(bytes) {
        return Encoding::from_shared(shared).unwrap_or(Encoding::Utf8);
    }
    if let Some(encoding) = detect_utf16(bytes) {
        return encoding;
    }
    // ISO 2022-JP is made of ASCII bytes, so it also passes for UTF-8.
    if !bytes.contains(&0x1B) && std::str::from_utf8(bytes).is_ok() {
        return Encoding::Utf8;
    }
    let sample = &bytes[..bytes.len().min(DETECTION_SAMPLE)];
    let mut detector = EncodingDetector::new();
    detector.feed(sample, true);
    match Encoding::from_shared(detector.guess(None, false)) {
        Some(Encoding::Windows1252) | None if std::str::from_utf8(bytes).is_ok() => Encoding::Utf8,
        found => found.unwrap_or(Encoding::Windows1252),
    }
}

/// Recognizes UTF-16 without a byte order mark by the zero half of its Latin letters and spaces.
fn detect_utf16(bytes: &[u8]) -> Option<Encoding> {
    let sample = &bytes[..bytes.len().min(4096)];
    let pairs = sample.len() / 2;
    let (mut first, mut second) = (0, 0);
    for pair in sample.as_chunks::<2>().0 {
        first += usize::from(pair[0] == 0);
        second += usize::from(pair[1] == 0);
    }
    if pairs == 0 {
        None
    } else if second * 5 >= pairs * 2 && first * 20 <= pairs {
        Some(Encoding::Utf16Le)
    } else if first * 5 >= pairs * 2 && second * 20 <= pairs {
        Some(Encoding::Utf16Be)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_each_family() {
        let cases: &[(&[u8], Encoding, &str)] = &[
            (b"\xEF\xBB\xBFhi", Encoding::Utf8, "hi"),
            (b"\xFF\xFEh\0i\0", Encoding::Utf16Le, "hi"),
            (b"\0h\0i", Encoding::Utf16Be, "hi"),
            (b"\xE9\x80", Encoding::Latin1, "\u{e9}\u{80}"),
            (b"\x80", Encoding::Windows1252, "€"),
            (b"\xCF", Encoding::Windows1251, "П"),
            (b"\xA4", Encoding::Iso8859_15, "€"),
            (b"\xF0", Encoding::Koi8R, "П"),
            (b"\x93\xFA\x96\x7B", Encoding::ShiftJis, "日本"),
            (b"\xC6\xFC\xCB\xDC", Encoding::EucJp, "日本"),
            (b"\xC7\xD1", Encoding::EucKr, "한"),
            (b"\xD6\xD0", Encoding::Gb18030, "中"),
            (b"\xA4\xA4", Encoding::Big5, "中"),
            (b"a\x81\xE1\xFF", Encoding::Cp437, "aüß\u{a0}"),
            (b"a\xFFb", Encoding::Utf8, "a\u{FFFD}b"),
        ];
        for (bytes, encoding, want) in cases {
            assert_eq!(decode(bytes, *encoding), *want, "{encoding:?}");
        }
    }

    #[test]
    fn labels_follow_the_web() {
        assert_eq!(Encoding::from_label("UTF-8"), Some(Encoding::Utf8));
        assert_eq!(
            Encoding::from_label(" ISO-8859-1 "),
            Some(Encoding::Windows1252)
        );
        assert_eq!(Encoding::from_label("gb2312"), Some(Encoding::Gb18030));
        assert_eq!(Encoding::from_label("IBM437"), Some(Encoding::Cp437));
        assert_eq!(Encoding::from_label("klingon"), None);
    }

    #[test]
    fn every_shared_encoding_has_a_decoder() {
        for encoding in SHARED {
            assert!(encoding.shared().is_some(), "{encoding:?}");
            assert_eq!(decode(b"", encoding), "");
        }
    }

    #[test]
    fn detects_marks_utf16_and_utf8() {
        assert_eq!(detect_encoding(b""), Encoding::Utf8);
        assert_eq!(detect_encoding(b"plain"), Encoding::Utf8);
        assert_eq!(detect_encoding("naïve".as_bytes()), Encoding::Utf8);
        assert_eq!(detect_encoding(b"\xFE\xFF\0a"), Encoding::Utf16Be);
        assert_eq!(detect_encoding(b"a\0b\0c\0"), Encoding::Utf16Le);
        assert_eq!(detect_encoding(b"\0a\0b\0c"), Encoding::Utf16Be);
        assert_eq!(detect_encoding(b"escape \x1b[0m"), Encoding::Utf8);
    }

    #[test]
    fn detects_legacy_text_by_its_letters() {
        let russian = "Съешь же ещё этих мягких французских булок, да выпей чаю.";
        let (bytes, _, _) = encoding_rs::WINDOWS_1251.encode(russian);
        assert_eq!(detect_encoding(&bytes), Encoding::Windows1251);
        let japanese = "これは日本語の文章です。文字コードを調べます。";
        let (bytes, _, _) = encoding_rs::SHIFT_JIS.encode(japanese);
        assert_eq!(detect_encoding(&bytes), Encoding::ShiftJis);
    }
}

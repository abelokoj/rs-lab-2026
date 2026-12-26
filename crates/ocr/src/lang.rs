//! Language specifications, ISO 639/15924 normalization, and script/direction classification.
//!
//! Accepts `MuPDF` / Tesseract-style specifications such as `"eng"`, `"eng+deu"`, `"chi_sim"`,
//! `"jpn_vert"`, or `"ara"`, as well as ISO 639-1 (`"en"`, `"zh"`), BCP 47 (`"zh-Hans"`,
//! `"en-US"`), and ISO 15924 script tags (`"Latn"`, `"Arab"`, `"Hans"`).

use std::fmt;
use std::str::FromStr;

use rupdf_font::WritingMode;

use crate::OcrError;

/// Broad writing script recognized or targeted by OCR.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[non_exhaustive]
pub enum Script {
    /// Script could not be determined or text contains only neutral punctuation/digits.
    #[default]
    Unknown,
    /// Latin script (Western/Central/Eastern European, Vietnamese, Turkish, etc.).
    Latin,
    /// Cyrillic script (Russian, Ukrainian, Bulgarian, Serbian, etc.).
    Cyrillic,
    /// Greek script.
    Greek,
    /// Arabic script (Arabic, Persian/Farsi, Urdu, Pashto).
    Arabic,
    /// Hebrew script.
    Hebrew,
    /// Devanagari script (Hindi, Marathi, Nepali, Sanskrit).
    Devanagari,
    /// Bengali / Assamese script.
    Bengali,
    /// Tamil script.
    Tamil,
    /// Telugu script.
    Telugu,
    /// Kannada script.
    Kannada,
    /// Malayalam script.
    Malayalam,
    /// Gujarati script.
    Gujarati,
    /// Gurmukhi script (Punjabi).
    Gurmukhi,
    /// Oriya / Odia script.
    Oriya,
    /// Sinhala script.
    Sinhala,
    /// Thai script.
    Thai,
    /// Lao script.
    Lao,
    /// Myanmar / Burmese script.
    Myanmar,
    /// Khmer script.
    Khmer,
    /// Tibetan script.
    Tibetan,
    /// Han ideographs (Simplified or Traditional Chinese, Japanese kanji).
    Han,
    /// Japanese kana (Hiragana and Katakana) mixed with Han.
    Japanese,
    /// Korean Hangul.
    Hangul,
    /// Armenian script.
    Armenian,
    /// Georgian script.
    Georgian,
    /// Ethiopic / Ge'ez script (Amharic, Tigrinya).
    Ethiopic,
}

impl Script {
    /// Returns the ISO 15924 four-letter script code.
    #[must_use]
    pub const fn iso15924(self) -> &'static str {
        match self {
            Self::Unknown => "Zyyy",
            Self::Latin => "Latn",
            Self::Cyrillic => "Cyrl",
            Self::Greek => "Grek",
            Self::Arabic => "Arab",
            Self::Hebrew => "Hebr",
            Self::Devanagari => "Deva",
            Self::Bengali => "Beng",
            Self::Tamil => "Taml",
            Self::Telugu => "Telu",
            Self::Kannada => "Knda",
            Self::Malayalam => "Mlym",
            Self::Gujarati => "Gujr",
            Self::Gurmukhi => "Guru",
            Self::Oriya => "Orya",
            Self::Sinhala => "Sinh",
            Self::Thai => "Thai",
            Self::Lao => "Laoo",
            Self::Myanmar => "Mymr",
            Self::Khmer => "Khmr",
            Self::Tibetan => "Tibt",
            Self::Han => "Hani",
            Self::Japanese => "Jpan",
            Self::Hangul => "Hang",
            Self::Armenian => "Armn",
            Self::Georgian => "Geor",
            Self::Ethiopic => "Ethi",
        }
    }

    /// Returns the conventional script-group model family name (for fallback model lookup).
    #[must_use]
    pub const fn model_family(self) -> &'static str {
        match self {
            Self::Unknown | Self::Latin => "latin",
            Self::Cyrillic => "cyrillic",
            Self::Greek => "greek",
            Self::Arabic => "arabic",
            Self::Hebrew => "hebrew",
            Self::Devanagari => "devanagari",
            Self::Bengali => "bengali",
            Self::Tamil => "tamil",
            Self::Telugu => "telugu",
            Self::Kannada => "kannada",
            Self::Malayalam => "malayalam",
            Self::Gujarati => "gujarati",
            Self::Gurmukhi => "gurmukhi",
            Self::Oriya => "oriya",
            Self::Sinhala => "sinhala",
            Self::Thai => "thai",
            Self::Lao => "lao",
            Self::Myanmar => "myanmar",
            Self::Khmer => "khmer",
            Self::Tibetan => "tibetan",
            Self::Han => "cjk",
            Self::Japanese => "japan",
            Self::Hangul => "korean",
            Self::Armenian => "armenian",
            Self::Georgian => "georgian",
            Self::Ethiopic => "ethiopic",
        }
    }

    /// Returns the default primary writing direction for this script.
    #[must_use]
    pub const fn default_direction(self) -> WritingDirection {
        match self {
            Self::Arabic | Self::Hebrew => WritingDirection::RightToLeft,
            _ => WritingDirection::LeftToRight,
        }
    }

    /// Alias for [`Self::default_direction`].
    #[must_use]
    pub const fn direction(self) -> WritingDirection {
        self.default_direction()
    }

    /// Returns `true` when words in this script are normally written without inter-word spaces.
    #[must_use]
    pub const fn is_spaceless(self) -> bool {
        matches!(
            self,
            Self::Han | Self::Japanese | Self::Thai | Self::Lao | Self::Khmer | Self::Myanmar
        )
    }
}

/// Primary writing direction of a language or detected text block.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum WritingDirection {
    /// Horizontal lines progressing left to right, top to bottom.
    #[default]
    LeftToRight,
    /// Horizontal lines progressing right to left, top to bottom (Arabic, Hebrew).
    RightToLeft,
    /// Vertical columns progressing top to bottom, right to left (vertical CJK/Mongolian).
    TopToBottomVertical,
}

impl WritingDirection {
    /// Converts this writing direction into [`WritingMode`].
    #[must_use]
    pub const fn writing_mode(self) -> WritingMode {
        match self {
            Self::LeftToRight | Self::RightToLeft => WritingMode::Horizontal,
            Self::TopToBottomVertical => WritingMode::Vertical,
        }
    }
}

/// Metadata for a single recognized language or script entry.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct LanguageCode {
    /// Canonical Tesseract / `MuPDF`-style code (e.g. `"eng"`, `"chi_sim"`, `"jpn_vert"`).
    canonical: String,
    /// Normalized BCP 47 tag (e.g. `"en"`, `"zh-Hans"`, `"ja"`).
    bcp47: String,
    /// Primary script.
    script: Script,
    /// Primary writing direction.
    direction: WritingDirection,
}

impl LanguageCode {
    /// Parses a single language token (without `+` separators).
    ///
    /// Accepts Tesseract codes (`eng`, `deu`, `chi_sim`, `chi_tra_vert`, `jpn_vert`, `ara`, `osd`),
    /// ISO 639-1 (`en`, `de`, `zh`, `ja`, `ar`), ISO 639-2/3 (`fra`, `fre`, `ger`, `zho`),
    /// BCP 47 (`en-US`, `zh-Hans`, `zh-Hant`), and ISO 15924 script tags (`Latn`, `Arab`, `Cyrl`).
    ///
    /// # Errors
    ///
    /// Returns [`OcrError::InvalidLanguage`] if the token is empty or contains invalid characters.
    pub fn parse(raw: &str) -> Result<Self, OcrError> {
        let trimmed = raw.trim();
        if trimmed.is_empty()
            || trimmed.len() > 32
            || !trimmed
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
        {
            return Err(OcrError::InvalidLanguage(raw.to_owned()));
        }

        let normalized = trimmed.to_ascii_lowercase().replace('-', "_");
        let is_vertical = normalized.ends_with("_vert");
        let base = normalized.strip_suffix("_vert").unwrap_or(&normalized);

        if let Some(entry) = lookup_known_language(base) {
            let canonical = if is_vertical {
                format!("{}_vert", entry.canonical)
            } else {
                entry.canonical.to_owned()
            };
            let direction = if is_vertical {
                WritingDirection::TopToBottomVertical
            } else {
                entry.direction
            };
            return Ok(Self {
                canonical,
                bcp47: entry.bcp47.to_owned(),
                script: entry.script,
                direction,
            });
        }

        // Handle BCP 47 tags with region/script subtags such as "en_us" or "pt_br" or "sr_cyrl".
        if let Some((lang_part, subtag)) = base.split_once('_') {
            if let Some(script) = script_from_subtag(subtag) {
                let canonical = format!("{lang_part}_{subtag}");
                let direction = if is_vertical {
                    WritingDirection::TopToBottomVertical
                } else {
                    script.default_direction()
                };
                let bcp47 = format!("{lang_part}-{}", script.iso15924());
                return Ok(Self {
                    canonical: if is_vertical {
                        format!("{canonical}_vert")
                    } else {
                        canonical
                    },
                    bcp47,
                    script,
                    direction,
                });
            }
            if let Some(entry) = lookup_known_language(lang_part) {
                let canonical = if is_vertical {
                    format!("{}_vert", entry.canonical)
                } else {
                    entry.canonical.to_owned()
                };
                let direction = if is_vertical {
                    WritingDirection::TopToBottomVertical
                } else {
                    entry.direction
                };
                return Ok(Self {
                    canonical,
                    bcp47: format!("{}-{}", entry.bcp47, subtag.to_ascii_uppercase()),
                    script: entry.script,
                    direction,
                });
            }
        }

        // Accept ISO 15924 script tag on its own (e.g. "Latn", "Arab", "Deva").
        if let Some(script) = script_from_subtag(base) {
            let direction = if is_vertical {
                WritingDirection::TopToBottomVertical
            } else {
                script.default_direction()
            };
            return Ok(Self {
                canonical: if is_vertical {
                    format!("{}_vert", script.model_family())
                } else {
                    script.model_family().to_owned()
                },
                bcp47: format!("und-{}", script.iso15924()),
                script,
                direction,
            });
        }

        // Accept unknown valid ISO 639-2/3 3-letter codes for custom user models.
        if base.len() == 3 && base.bytes().all(|b| b.is_ascii_lowercase()) {
            let direction = if is_vertical {
                WritingDirection::TopToBottomVertical
            } else {
                WritingDirection::LeftToRight
            };
            let bcp47 = base.to_owned();
            return Ok(Self {
                canonical: normalized,
                bcp47,
                script: Script::Unknown,
                direction,
            });
        }

        Err(OcrError::InvalidLanguage(raw.to_owned()))
    }

    /// Returns the canonical Tesseract / `MuPDF` code (such as `"eng"` or `"chi_sim"`).
    #[must_use]
    pub fn canonical(&self) -> &str {
        &self.canonical
    }

    /// Returns the normalized BCP 47 tag (such as `"en"`, `"de"`, or `"zh-Hans"`).
    #[must_use]
    pub fn bcp47(&self) -> &str {
        &self.bcp47
    }

    /// Returns the primary script associated with this language.
    #[must_use]
    pub const fn script(&self) -> Script {
        self.script
    }

    /// Returns the primary writing direction.
    #[must_use]
    pub const fn direction(&self) -> WritingDirection {
        self.direction
    }
}

impl fmt::Display for LanguageCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.canonical)
    }
}

impl FromStr for LanguageCode {
    type Err = OcrError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s)
    }
}

/// Ordered list of one or more OCR languages (such as `eng+deu` or `chi_sim+eng`).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct LanguageSpec {
    languages: Vec<LanguageCode>,
}

impl Default for LanguageSpec {
    fn default() -> Self {
        Self::english()
    }
}

impl LanguageSpec {
    /// Returns the default English (`"eng"`) language specification.
    #[must_use]
    pub fn english() -> Self {
        Self {
            languages: vec![LanguageCode {
                canonical: "eng".to_owned(),
                bcp47: "en".to_owned(),
                script: Script::Latin,
                direction: WritingDirection::LeftToRight,
            }],
        }
    }

    /// Parses a `MuPDF` / Tesseract language specification such as `"eng"`, `"eng+deu"`, or
    /// `"chi_sim+eng"`.
    ///
    /// Also accepts comma-separated lists (`"en,fr"`). Duplicate entries are removed while
    /// preserving the priority order of first appearance.
    ///
    /// # Errors
    ///
    /// Returns [`OcrError::InvalidLanguage`] if the string is empty or any entry is invalid.
    pub fn parse(spec: &str) -> Result<Self, OcrError> {
        let trimmed = spec.trim();
        if trimmed.is_empty() {
            return Err(OcrError::InvalidLanguage(spec.to_owned()));
        }
        let mut languages: Vec<LanguageCode> = Vec::new();
        for part in trimmed.split(['+', ',']) {
            let code = LanguageCode::parse(part)?;
            if !languages
                .iter()
                .any(|existing| existing.canonical == code.canonical)
            {
                languages.push(code);
            }
        }
        if languages.is_empty() {
            return Err(OcrError::InvalidLanguage(spec.to_owned()));
        }
        Ok(Self { languages })
    }

    /// Returns all languages in priority order.
    #[must_use]
    pub fn languages(&self) -> &[LanguageCode] {
        &self.languages
    }

    /// Returns the highest-priority (primary) language.
    #[must_use]
    pub fn primary(&self) -> &LanguageCode {
        &self.languages[0]
    }

    /// Returns the canonical `+`-joined specification string (for example `"eng+deu"`).
    #[must_use]
    pub fn canonical_string(&self) -> String {
        let parts: Vec<&str> = self.languages.iter().map(LanguageCode::canonical).collect();
        parts.join("+")
    }

    /// Returns `true` if any requested language uses vertical writing mode.
    #[must_use]
    pub fn has_vertical(&self) -> bool {
        self.languages
            .iter()
            .any(|lang| lang.direction == WritingDirection::TopToBottomVertical)
    }

    /// Returns `true` if any requested language is right-to-left.
    #[must_use]
    pub fn has_rtl(&self) -> bool {
        self.languages
            .iter()
            .any(|lang| lang.direction == WritingDirection::RightToLeft)
    }
}

impl fmt::Display for LanguageSpec {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.canonical_string())
    }
}

impl FromStr for LanguageSpec {
    type Err = OcrError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s)
    }
}

/// Detects the dominant [`Script`] of a Unicode string from its character code points.
#[must_use]
pub fn detect_script(text: &str) -> Script {
    let mut counts = [0_u32; 27];
    let mut has_kana = false;
    for ch in text.chars() {
        let script = char_script(ch);
        if script == Script::Japanese {
            has_kana = true;
        }
        if script != Script::Unknown {
            counts[script_slot(script)] = counts[script_slot(script)].saturating_add(1);
        }
    }
    if has_kana {
        let han_count = counts[script_slot(Script::Han)];
        let kana_slot = script_slot(Script::Japanese);
        counts[kana_slot] = counts[kana_slot].saturating_add(han_count);
    }
    let mut best = (0_u32, Script::Unknown);
    for (idx, &count) in counts.iter().enumerate() {
        if count > best.0 {
            best = (count, slot_script(idx));
        }
    }
    best.1
}

/// Returns the [`Script`] of a single Unicode scalar value.
#[must_use]
pub fn char_script(ch: char) -> Script {
    let cp = u32::from(ch);
    match cp {
        0x0041..=0x005A
        | 0x0061..=0x007A
        | 0x00C0..=0x00D6
        | 0x00D8..=0x00F6
        | 0x00F8..=0x024F
        | 0x1E00..=0x1EFF => Script::Latin,
        0x0370..=0x03FF | 0x1F00..=0x1FFF => Script::Greek,
        0x0400..=0x052F | 0x2DE0..=0x2DFF | 0xA640..=0xA69F => Script::Cyrillic,
        0x0530..=0x058F => Script::Armenian,
        0x0590..=0x05FF | 0xFB1D..=0xFB4F => Script::Hebrew,
        0x0600..=0x06FF | 0x0750..=0x077F | 0x08A0..=0x08FF | 0xFB50..=0xFDFF | 0xFE70..=0xFEFF => {
            Script::Arabic
        }
        0x0900..=0x097F | 0xA8E0..=0xA8FF => Script::Devanagari,
        0x0980..=0x09FF => Script::Bengali,
        0x0A00..=0x0A7F => Script::Gurmukhi,
        0x0A80..=0x0AFF => Script::Gujarati,
        0x0B00..=0x0B7F => Script::Oriya,
        0x0B80..=0x0BFF => Script::Tamil,
        0x0C00..=0x0C7F => Script::Telugu,
        0x0C80..=0x0CFF => Script::Kannada,
        0x0D00..=0x0D7F => Script::Malayalam,
        0x0D80..=0x0DFF => Script::Sinhala,
        0x0E00..=0x0E7F => Script::Thai,
        0x0E80..=0x0EFF => Script::Lao,
        0x0F00..=0x0FFF => Script::Tibetan,
        0x1000..=0x109F => Script::Myanmar,
        0x10A0..=0x10FF | 0x1C90..=0x1CBF | 0x2D00..=0x2D2F => Script::Georgian,
        0x1200..=0x139F => Script::Ethiopic,
        0x1780..=0x17FF => Script::Khmer,
        0x3040..=0x30FF | 0x31F0..=0x31FF | 0xFF66..=0xFF9F => Script::Japanese,
        0x1100..=0x11FF | 0x3130..=0x318F | 0xAC00..=0xD7AF => Script::Hangul,
        0x3400..=0x4DBF
        | 0x4E00..=0x9FFF
        | 0xF900..=0xFAFF
        | 0x20000..=0x2A6DF
        | 0x2A700..=0x2EBEF => Script::Han,
        _ => Script::Unknown,
    }
}

const fn script_slot(script: Script) -> usize {
    match script {
        Script::Unknown => 0,
        Script::Latin => 1,
        Script::Cyrillic => 2,
        Script::Greek => 3,
        Script::Arabic => 4,
        Script::Hebrew => 5,
        Script::Devanagari => 6,
        Script::Bengali => 7,
        Script::Tamil => 8,
        Script::Telugu => 9,
        Script::Kannada => 10,
        Script::Malayalam => 11,
        Script::Gujarati => 12,
        Script::Gurmukhi => 13,
        Script::Oriya => 14,
        Script::Sinhala => 15,
        Script::Thai => 16,
        Script::Lao => 17,
        Script::Myanmar => 18,
        Script::Khmer => 19,
        Script::Tibetan => 20,
        Script::Han => 21,
        Script::Japanese => 22,
        Script::Hangul => 23,
        Script::Armenian => 24,
        Script::Georgian => 25,
        Script::Ethiopic => 26,
    }
}

const fn slot_script(slot: usize) -> Script {
    match slot {
        1 => Script::Latin,
        2 => Script::Cyrillic,
        3 => Script::Greek,
        4 => Script::Arabic,
        5 => Script::Hebrew,
        6 => Script::Devanagari,
        7 => Script::Bengali,
        8 => Script::Tamil,
        9 => Script::Telugu,
        10 => Script::Kannada,
        11 => Script::Malayalam,
        12 => Script::Gujarati,
        13 => Script::Gurmukhi,
        14 => Script::Oriya,
        15 => Script::Sinhala,
        16 => Script::Thai,
        17 => Script::Lao,
        18 => Script::Myanmar,
        19 => Script::Khmer,
        20 => Script::Tibetan,
        21 => Script::Han,
        22 => Script::Japanese,
        23 => Script::Hangul,
        24 => Script::Armenian,
        25 => Script::Georgian,
        26 => Script::Ethiopic,
        _ => Script::Unknown,
    }
}

fn script_from_subtag(tag: &str) -> Option<Script> {
    match tag {
        "latn" | "latin" => Some(Script::Latin),
        "cyrl" | "cyrillic" => Some(Script::Cyrillic),
        "grek" | "greek" => Some(Script::Greek),
        "arab" | "arabic" => Some(Script::Arabic),
        "hebr" | "hebrew" => Some(Script::Hebrew),
        "deva" | "devanagari" => Some(Script::Devanagari),
        "beng" | "bengali" => Some(Script::Bengali),
        "taml" | "tamil" => Some(Script::Tamil),
        "telu" | "telugu" => Some(Script::Telugu),
        "knda" | "kannada" => Some(Script::Kannada),
        "mlym" | "malayalam" => Some(Script::Malayalam),
        "gujr" | "gujarati" => Some(Script::Gujarati),
        "guru" | "gurmukhi" => Some(Script::Gurmukhi),
        "orya" | "oriya" => Some(Script::Oriya),
        "sinh" | "sinhala" => Some(Script::Sinhala),
        "thai" => Some(Script::Thai),
        "laoo" | "lao" => Some(Script::Lao),
        "mymr" | "myanmar" => Some(Script::Myanmar),
        "khmr" | "khmer" => Some(Script::Khmer),
        "tibt" | "tibetan" => Some(Script::Tibetan),
        "hans" | "hant" | "hani" | "cjk" => Some(Script::Han),
        "jpan" | "kana" | "hira" | "japan" => Some(Script::Japanese),
        "hang" | "kore" | "korean" => Some(Script::Hangul),
        "armn" | "armenian" => Some(Script::Armenian),
        "geor" | "georgian" => Some(Script::Georgian),
        "ethi" | "ethiopic" => Some(Script::Ethiopic),
        _ => None,
    }
}

struct KnownLanguage {
    canonical: &'static str,
    bcp47: &'static str,
    script: Script,
    direction: WritingDirection,
    aliases: &'static [&'static str],
}

const KNOWN_LANGUAGES: &[KnownLanguage] = &[
    KnownLanguage {
        canonical: "eng",
        bcp47: "en",
        script: Script::Latin,
        direction: WritingDirection::LeftToRight,
        aliases: &["eng", "en", "english"],
    },
    KnownLanguage {
        canonical: "deu",
        bcp47: "de",
        script: Script::Latin,
        direction: WritingDirection::LeftToRight,
        aliases: &["deu", "ger", "de", "german", "frk", "deu_frak"],
    },
    KnownLanguage {
        canonical: "fra",
        bcp47: "fr",
        script: Script::Latin,
        direction: WritingDirection::LeftToRight,
        aliases: &["fra", "fre", "fr", "french"],
    },
    KnownLanguage {
        canonical: "spa",
        bcp47: "es",
        script: Script::Latin,
        direction: WritingDirection::LeftToRight,
        aliases: &["spa", "es", "spanish", "spa_old"],
    },
    KnownLanguage {
        canonical: "ita",
        bcp47: "it",
        script: Script::Latin,
        direction: WritingDirection::LeftToRight,
        aliases: &["ita", "it", "italian", "ita_old"],
    },
    KnownLanguage {
        canonical: "por",
        bcp47: "pt",
        script: Script::Latin,
        direction: WritingDirection::LeftToRight,
        aliases: &["por", "pt", "portuguese"],
    },
    KnownLanguage {
        canonical: "nld",
        bcp47: "nl",
        script: Script::Latin,
        direction: WritingDirection::LeftToRight,
        aliases: &["nld", "dut", "nl", "dutch"],
    },
    KnownLanguage {
        canonical: "pol",
        bcp47: "pl",
        script: Script::Latin,
        direction: WritingDirection::LeftToRight,
        aliases: &["pol", "pl", "polish"],
    },
    KnownLanguage {
        canonical: "ces",
        bcp47: "cs",
        script: Script::Latin,
        direction: WritingDirection::LeftToRight,
        aliases: &["ces", "cze", "cs", "czech"],
    },
    KnownLanguage {
        canonical: "slk",
        bcp47: "sk",
        script: Script::Latin,
        direction: WritingDirection::LeftToRight,
        aliases: &["slk", "slo", "sk", "slovak"],
    },
    KnownLanguage {
        canonical: "hun",
        bcp47: "hu",
        script: Script::Latin,
        direction: WritingDirection::LeftToRight,
        aliases: &["hun", "hu", "hungarian"],
    },
    KnownLanguage {
        canonical: "ron",
        bcp47: "ro",
        script: Script::Latin,
        direction: WritingDirection::LeftToRight,
        aliases: &["ron", "rum", "ro", "romanian"],
    },
    KnownLanguage {
        canonical: "swe",
        bcp47: "sv",
        script: Script::Latin,
        direction: WritingDirection::LeftToRight,
        aliases: &["swe", "sv", "swedish"],
    },
    KnownLanguage {
        canonical: "nor",
        bcp47: "no",
        script: Script::Latin,
        direction: WritingDirection::LeftToRight,
        aliases: &["nor", "nob", "nno", "no", "nb", "nn", "norwegian"],
    },
    KnownLanguage {
        canonical: "dan",
        bcp47: "da",
        script: Script::Latin,
        direction: WritingDirection::LeftToRight,
        aliases: &["dan", "da", "danish"],
    },
    KnownLanguage {
        canonical: "fin",
        bcp47: "fi",
        script: Script::Latin,
        direction: WritingDirection::LeftToRight,
        aliases: &["fin", "fi", "finnish"],
    },
    KnownLanguage {
        canonical: "tur",
        bcp47: "tr",
        script: Script::Latin,
        direction: WritingDirection::LeftToRight,
        aliases: &["tur", "tr", "turkish"],
    },
    KnownLanguage {
        canonical: "vie",
        bcp47: "vi",
        script: Script::Latin,
        direction: WritingDirection::LeftToRight,
        aliases: &["vie", "vi", "vietnamese"],
    },
    KnownLanguage {
        canonical: "ind",
        bcp47: "id",
        script: Script::Latin,
        direction: WritingDirection::LeftToRight,
        aliases: &["ind", "id", "indonesian", "msa", "ms", "malay"],
    },
    KnownLanguage {
        canonical: "cat",
        bcp47: "ca",
        script: Script::Latin,
        direction: WritingDirection::LeftToRight,
        aliases: &["cat", "ca", "catalan"],
    },
    KnownLanguage {
        canonical: "hrv",
        bcp47: "hr",
        script: Script::Latin,
        direction: WritingDirection::LeftToRight,
        aliases: &["hrv", "hr", "croatian", "srp_latn"],
    },
    KnownLanguage {
        canonical: "slv",
        bcp47: "sl",
        script: Script::Latin,
        direction: WritingDirection::LeftToRight,
        aliases: &["slv", "sl", "slovenian"],
    },
    KnownLanguage {
        canonical: "lit",
        bcp47: "lt",
        script: Script::Latin,
        direction: WritingDirection::LeftToRight,
        aliases: &["lit", "lt", "lithuanian"],
    },
    KnownLanguage {
        canonical: "lav",
        bcp47: "lv",
        script: Script::Latin,
        direction: WritingDirection::LeftToRight,
        aliases: &["lav", "lv", "latvian"],
    },
    KnownLanguage {
        canonical: "est",
        bcp47: "et",
        script: Script::Latin,
        direction: WritingDirection::LeftToRight,
        aliases: &["est", "et", "estonian"],
    },
    KnownLanguage {
        canonical: "lat",
        bcp47: "la",
        script: Script::Latin,
        direction: WritingDirection::LeftToRight,
        aliases: &["lat", "la"],
    },
    KnownLanguage {
        canonical: "rus",
        bcp47: "ru",
        script: Script::Cyrillic,
        direction: WritingDirection::LeftToRight,
        aliases: &["rus", "ru", "russian"],
    },
    KnownLanguage {
        canonical: "ukr",
        bcp47: "uk",
        script: Script::Cyrillic,
        direction: WritingDirection::LeftToRight,
        aliases: &["ukr", "uk", "ukrainian"],
    },
    KnownLanguage {
        canonical: "bul",
        bcp47: "bg",
        script: Script::Cyrillic,
        direction: WritingDirection::LeftToRight,
        aliases: &["bul", "bg", "bulgarian"],
    },
    KnownLanguage {
        canonical: "bel",
        bcp47: "be",
        script: Script::Cyrillic,
        direction: WritingDirection::LeftToRight,
        aliases: &["bel", "be", "belarusian"],
    },
    KnownLanguage {
        canonical: "srp",
        bcp47: "sr",
        script: Script::Cyrillic,
        direction: WritingDirection::LeftToRight,
        aliases: &["srp", "sr", "serbian"],
    },
    KnownLanguage {
        canonical: "mkd",
        bcp47: "mk",
        script: Script::Cyrillic,
        direction: WritingDirection::LeftToRight,
        aliases: &["mkd", "mac", "mk", "macedonian"],
    },
    KnownLanguage {
        canonical: "kaz",
        bcp47: "kk",
        script: Script::Cyrillic,
        direction: WritingDirection::LeftToRight,
        aliases: &["kaz", "kk", "kazakh"],
    },
    KnownLanguage {
        canonical: "ell",
        bcp47: "el",
        script: Script::Greek,
        direction: WritingDirection::LeftToRight,
        aliases: &["ell", "gre", "el", "grc"],
    },
    KnownLanguage {
        canonical: "ara",
        bcp47: "ar",
        script: Script::Arabic,
        direction: WritingDirection::RightToLeft,
        aliases: &["ara", "ar"],
    },
    KnownLanguage {
        canonical: "fas",
        bcp47: "fa",
        script: Script::Arabic,
        direction: WritingDirection::RightToLeft,
        aliases: &["fas", "per", "fa", "persian", "farsi"],
    },
    KnownLanguage {
        canonical: "urd",
        bcp47: "ur",
        script: Script::Arabic,
        direction: WritingDirection::RightToLeft,
        aliases: &["urd", "ur", "urdu"],
    },
    KnownLanguage {
        canonical: "heb",
        bcp47: "he",
        script: Script::Hebrew,
        direction: WritingDirection::RightToLeft,
        aliases: &["heb", "he", "iw"],
    },
    KnownLanguage {
        canonical: "hin",
        bcp47: "hi",
        script: Script::Devanagari,
        direction: WritingDirection::LeftToRight,
        aliases: &["hin", "hi", "hindi", "mar", "mr", "nep", "ne", "san", "sa"],
    },
    KnownLanguage {
        canonical: "ben",
        bcp47: "bn",
        script: Script::Bengali,
        direction: WritingDirection::LeftToRight,
        aliases: &["ben", "bn", "asm", "as"],
    },
    KnownLanguage {
        canonical: "tam",
        bcp47: "ta",
        script: Script::Tamil,
        direction: WritingDirection::LeftToRight,
        aliases: &["tam", "ta"],
    },
    KnownLanguage {
        canonical: "tel",
        bcp47: "te",
        script: Script::Telugu,
        direction: WritingDirection::LeftToRight,
        aliases: &["tel", "te"],
    },
    KnownLanguage {
        canonical: "kan",
        bcp47: "kn",
        script: Script::Kannada,
        direction: WritingDirection::LeftToRight,
        aliases: &["kan", "kn"],
    },
    KnownLanguage {
        canonical: "mal",
        bcp47: "ml",
        script: Script::Malayalam,
        direction: WritingDirection::LeftToRight,
        aliases: &["mal", "ml"],
    },
    KnownLanguage {
        canonical: "guj",
        bcp47: "gu",
        script: Script::Gujarati,
        direction: WritingDirection::LeftToRight,
        aliases: &["guj", "gu"],
    },
    KnownLanguage {
        canonical: "pan",
        bcp47: "pa",
        script: Script::Gurmukhi,
        direction: WritingDirection::LeftToRight,
        aliases: &["pan", "pa", "punjabi"],
    },
    KnownLanguage {
        canonical: "ori",
        bcp47: "or",
        script: Script::Oriya,
        direction: WritingDirection::LeftToRight,
        aliases: &["ori", "or", "odia"],
    },
    KnownLanguage {
        canonical: "sin",
        bcp47: "si",
        script: Script::Sinhala,
        direction: WritingDirection::LeftToRight,
        aliases: &["sin", "si"],
    },
    KnownLanguage {
        canonical: "tha",
        bcp47: "th",
        script: Script::Thai,
        direction: WritingDirection::LeftToRight,
        aliases: &["tha", "th"],
    },
    KnownLanguage {
        canonical: "lao",
        bcp47: "lo",
        script: Script::Lao,
        direction: WritingDirection::LeftToRight,
        aliases: &["lao", "lo"],
    },
    KnownLanguage {
        canonical: "mya",
        bcp47: "my",
        script: Script::Myanmar,
        direction: WritingDirection::LeftToRight,
        aliases: &["mya", "bur", "my"],
    },
    KnownLanguage {
        canonical: "khm",
        bcp47: "km",
        script: Script::Khmer,
        direction: WritingDirection::LeftToRight,
        aliases: &["khm", "km"],
    },
    KnownLanguage {
        canonical: "bod",
        bcp47: "bo",
        script: Script::Tibetan,
        direction: WritingDirection::LeftToRight,
        aliases: &["bod", "tib", "bo"],
    },
    KnownLanguage {
        canonical: "chi_sim",
        bcp47: "zh-Hans",
        script: Script::Han,
        direction: WritingDirection::LeftToRight,
        aliases: &[
            "chi_sim", "zh_hans", "zh_cn", "zh_sg", "zho", "chi", "zh", "ch",
        ],
    },
    KnownLanguage {
        canonical: "chi_tra",
        bcp47: "zh-Hant",
        script: Script::Han,
        direction: WritingDirection::LeftToRight,
        aliases: &["chi_tra", "zh_hant", "zh_tw", "zh_hk"],
    },
    KnownLanguage {
        canonical: "jpn",
        bcp47: "ja",
        script: Script::Japanese,
        direction: WritingDirection::LeftToRight,
        aliases: &["jpn", "ja", "japanese"],
    },
    KnownLanguage {
        canonical: "kor",
        bcp47: "ko",
        script: Script::Hangul,
        direction: WritingDirection::LeftToRight,
        aliases: &["kor", "ko"],
    },
    KnownLanguage {
        canonical: "hye",
        bcp47: "hy",
        script: Script::Armenian,
        direction: WritingDirection::LeftToRight,
        aliases: &["hye", "arm", "hy"],
    },
    KnownLanguage {
        canonical: "kat",
        bcp47: "ka",
        script: Script::Georgian,
        direction: WritingDirection::LeftToRight,
        aliases: &["kat", "geo", "ka", "kat_old"],
    },
    KnownLanguage {
        canonical: "amh",
        bcp47: "am",
        script: Script::Ethiopic,
        direction: WritingDirection::LeftToRight,
        aliases: &["amh", "am", "tir", "ti"],
    },
    KnownLanguage {
        canonical: "osd",
        bcp47: "und",
        script: Script::Unknown,
        direction: WritingDirection::LeftToRight,
        aliases: &["osd", "equ", "snum"],
    },
];

fn lookup_known_language(normalized: &str) -> Option<&'static KnownLanguage> {
    KNOWN_LANGUAGES
        .iter()
        .find(|entry| entry.aliases.contains(&normalized))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_mupdf_and_bcp47_language_specs() {
        let spec = LanguageSpec::parse("eng+deu+eng").expect("valid multi-lang");
        assert_eq!(spec.canonical_string(), "eng+deu");
        assert_eq!(spec.primary().bcp47(), "en");
        assert_eq!(spec.languages()[1].bcp47(), "de");

        let cjk = LanguageSpec::parse("zh-Hans+jpn_vert").expect("valid cjk");
        assert_eq!(cjk.canonical_string(), "chi_sim+jpn_vert");
        assert!(cjk.has_vertical());
        assert_eq!(
            cjk.languages()[1].direction(),
            WritingDirection::TopToBottomVertical
        );

        let rtl = LanguageSpec::parse("ara+Latn").expect("valid rtl+script");
        assert!(rtl.has_rtl());
        assert_eq!(rtl.primary().script(), Script::Arabic);
        assert_eq!(rtl.languages()[1].script(), Script::Latin);

        assert!(LanguageSpec::parse("").is_err());
        assert!(LanguageSpec::parse("eng+../etc").is_err());
    }

    #[test]
    fn detects_scripts_from_unicode_text() {
        assert_eq!(detect_script("Hello World 2026!"), Script::Latin);
        assert_eq!(detect_script("Привет мир"), Script::Cyrillic);
        assert_eq!(detect_script("مرحبا بالعالم"), Script::Arabic);
        assert_eq!(detect_script("שלום עולם"), Script::Hebrew);
        assert_eq!(detect_script("日本語のテキスト"), Script::Japanese);
        assert_eq!(detect_script("简体中文测试"), Script::Han);
        assert_eq!(detect_script("한국어 텍스트"), Script::Hangul);
        assert_eq!(detect_script("नमस्ते दुनिया"), Script::Devanagari);
        assert_eq!(detect_script("12345 -- ?!"), Script::Unknown);
    }
}

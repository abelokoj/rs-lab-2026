//! Counters, the numbering of lists, and quotation marks.

use std::collections::HashMap;
use std::sync::Arc;

use super::css::{Quotes, Style};

/// Deepest nesting of one counter that `counters()` writes out.
const MAX_LEVELS: usize = 100;

/// Most characters of a number made by repeating a symbol.
const MAX_SYMBOLS: usize = 60;

/// Largest absolute value written with additive CJK counter styles.
const MAX_CJK_ADDITIVE: i32 = 99_999_999;

/// How a counter is written.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum CounterStyle {
    None,
    Disc,
    Circle,
    Square,
    DisclosureOpen,
    DisclosureClosed,
    Decimal,
    DecimalLeadingZero,
    LowerRoman,
    UpperRoman,
    Armenian,
    LowerArmenian,
    Georgian,
    Hebrew,
    TradChineseInformal,
    SimpChineseInformal,
    TradChineseFormal,
    SimpChineseFormal,
    JapaneseInformal,
    JapaneseFormal,
    KoreanHangulFormal,
    KoreanHanjaInformal,
    KoreanHanjaFormal,
    /// Counts with these symbols as letters: a, b, ..., z, aa, ab.
    Alphabetic(&'static str),
    /// Counts with these symbols as digits from 0 on.
    Digits(&'static str),
}

const LOWER_LATIN: &str = "abcdefghijklmnopqrstuvwxyz";
const UPPER_LATIN: &str = "ABCDEFGHIJKLMNOPQRSTUVWXYZ";
const LOWER_GREEK: &str = "αβγδεζηθικλμνξοπρστυφχψω";
const HIRAGANA: &str = "あいうえおかきくけこさしすせそたちつてとなにぬねのはひふへほまみむめもやゆよらりるれろわゐゑをん";
const KATAKANA: &str = "アイウエオカキクケコサシスセソタチツテトナニヌネノハヒフヘホマミムメモヤユヨラリルレロワヰヱヲン";
const HIRAGANA_IROHA: &str = "いろはにほへとちりぬるをわかよたれそつねならむうゐのおくやまけふこえてあさきゆめみしゑひもせす";
const KATAKANA_IROHA: &str = "イロハニホヘトチリヌルヲワカヨタレソツネナラムウヰノオクヤマケフコエテアサキユメミシヱヒモセス";
const HEAVENLY_STEMS: &str = "甲乙丙丁戊己庚辛壬癸";
const EARTHLY_BRANCHES: &str = "子丑寅卯辰巳午未申酉戌亥";

const ROMAN: [(i32, &str); 13] = [
    (1000, "m"),
    (900, "cm"),
    (500, "d"),
    (400, "cd"),
    (100, "c"),
    (90, "xc"),
    (50, "l"),
    (40, "xl"),
    (10, "x"),
    (9, "ix"),
    (5, "v"),
    (4, "iv"),
    (1, "i"),
];

impl CounterStyle {
    /// Finds a style by its CSS name. Unknown names count as decimal, as CSS demands; `None` is
    /// returned for words that cannot name a style.
    pub(crate) fn from_name(name: &str) -> Option<Self> {
        Some(match name.to_ascii_lowercase().as_str() {
            "none" => Self::None,
            "disc" => Self::Disc,
            "circle" => Self::Circle,
            "square" => Self::Square,
            "disclosure-open" => Self::DisclosureOpen,
            "disclosure-closed" => Self::DisclosureClosed,
            "decimal-leading-zero" => Self::DecimalLeadingZero,
            "lower-roman" => Self::LowerRoman,
            "upper-roman" => Self::UpperRoman,
            "lower-alpha" | "lower-latin" => Self::Alphabetic(LOWER_LATIN),
            "upper-alpha" | "upper-latin" => Self::Alphabetic(UPPER_LATIN),
            "lower-greek" => Self::Alphabetic(LOWER_GREEK),
            "hiragana" => Self::Alphabetic(HIRAGANA),
            "katakana" => Self::Alphabetic(KATAKANA),
            "hiragana-iroha" => Self::Alphabetic(HIRAGANA_IROHA),
            "katakana-iroha" => Self::Alphabetic(KATAKANA_IROHA),
            "cjk-heavenly-stem" => Self::Alphabetic(HEAVENLY_STEMS),
            "cjk-earthly-branch" => Self::Alphabetic(EARTHLY_BRANCHES),
            "armenian" | "upper-armenian" => Self::Armenian,
            "lower-armenian" => Self::LowerArmenian,
            "georgian" => Self::Georgian,
            "hebrew" => Self::Hebrew,
            "arabic-indic" => Self::Digits("٠١٢٣٤٥٦٧٨٩"),
            "persian" | "urdu" => Self::Digits("۰۱۲۳۴۵۶۷۸۹"),
            "devanagari" => Self::Digits("०१२३४५६७८९"),
            "bengali" => Self::Digits("০১২৩৪৫৬৭৮৯"),
            "gujarati" => Self::Digits("૦૧૨૩૪૫૬૭૮૯"),
            "gurmukhi" => Self::Digits("੦੧੨੩੪੫੬੭੮੯"),
            "tamil" => Self::Digits("௦௧௨௩௪௫௬௭௮௯"),
            "telugu" => Self::Digits("౦౧౨౩౪౫౬౭౮౯"),
            "kannada" => Self::Digits("೦೧೨೩೪೫೬೭೮೯"),
            "malayalam" => Self::Digits("൦൧൨൩൪൫൬൭൮൯"),
            "thai" => Self::Digits("๐๑๒๓๔๕๖๗๘๙"),
            "lao" => Self::Digits("໐໑໒໓໔໕໖໗໘໙"),
            "khmer" | "cambodian" => Self::Digits("០១២៣៤៥៦៧៨៩"),
            "myanmar" => Self::Digits("၀၁၂၃၄၅၆၇၈၉"),
            "tibetan" => Self::Digits("༠༡༢༣༤༥༦༧༨༩"),
            "cjk-decimal" => Self::Digits("〇一二三四五六七八九"),
            "cjk-ideographic" | "trad-chinese-informal" => Self::TradChineseInformal,
            "simp-chinese-informal" => Self::SimpChineseInformal,
            "trad-chinese-formal" => Self::TradChineseFormal,
            "simp-chinese-formal" => Self::SimpChineseFormal,
            "japanese-informal" => Self::JapaneseInformal,
            "japanese-formal" => Self::JapaneseFormal,
            "korean-hangul-formal" => Self::KoreanHangulFormal,
            "korean-hanja-informal" => Self::KoreanHanjaInformal,
            "korean-hanja-formal" => Self::KoreanHanjaFormal,
            "inside" | "outside" | "inherit" | "initial" | "unset" => return None,
            _ => Self::Decimal,
        })
    }

    pub(crate) fn format(self, value: i32) -> String {
        let text = match self {
            Self::None => Some(String::new()),
            Self::Disc => Some("•".to_owned()),
            Self::Circle => Some("◦".to_owned()),
            Self::Square => Some("▪".to_owned()),
            Self::DisclosureOpen => Some("▾".to_owned()),
            Self::DisclosureClosed => Some("▸".to_owned()),
            Self::Decimal => None,
            Self::DecimalLeadingZero => Some(if value < 0 {
                format!("-{:02}", value.unsigned_abs())
            } else {
                format!("{value:02}")
            }),
            Self::LowerRoman => additive(value, 3999, &ROMAN),
            Self::UpperRoman => additive(value, 3999, &ROMAN).map(|text| text.to_uppercase()),
            // Each block of nine letters stands for units, tens, and so on.
            Self::Armenian => letters(value, 9999, "ԱԲԳԴԵԶԷԸԹԺԻԼԽԾԿՀՁՂՃՄՅՆՇՈՉՊՋՌՍՎՏՐՑՒՓՔ"),
            Self::LowerArmenian => letters(value, 9999, "աբգդեզէըթժիլխծկհձղճմյնշոչպջռսվտրցւփք"),
            Self::Georgian => letters(value, 9999, "აბგდევზჱთიკლმნჲოპჟრსტჳფქღყშჩცძწჭხჴჯჰ"),
            Self::Hebrew => hebrew(value),
            Self::TradChineseInformal => chinese(
                value,
                &['零', '一', '二', '三', '四', '五', '六', '七', '八', '九'],
                &['十', '百', '千'],
                '萬',
                "負",
                true,
            ),
            Self::SimpChineseInformal => chinese(
                value,
                &['零', '一', '二', '三', '四', '五', '六', '七', '八', '九'],
                &['十', '百', '千'],
                '万',
                "负",
                true,
            ),
            Self::TradChineseFormal => chinese(
                value,
                &['零', '壹', '貳', '參', '肆', '伍', '陸', '柒', '捌', '玖'],
                &['拾', '佰', '仟'],
                '萬',
                "負",
                false,
            ),
            Self::SimpChineseFormal => chinese(
                value,
                &['零', '壹', '贰', '叁', '肆', '伍', '陆', '柒', '捌', '玖'],
                &['拾', '佰', '仟'],
                '万',
                "负",
                false,
            ),
            Self::JapaneseInformal => japanese_or_korean(
                value,
                &['〇', '一', '二', '三', '四', '五', '六', '七', '八', '九'],
                &['十', '百', '千'],
                '万',
                "マイナス",
                true,
                false,
            ),
            Self::JapaneseFormal => japanese_or_korean(
                value,
                &['零', '壱', '弐', '参', '四', '伍', '六', '七', '八', '九'],
                &['拾', '百', '阡'],
                '万',
                "マイナス",
                false,
                false,
            ),
            Self::KoreanHangulFormal => japanese_or_korean(
                value,
                &['영', '일', '이', '삼', '사', '오', '육', '칠', '팔', '구'],
                &['십', '백', '천'],
                '만',
                "마이너스 ",
                false,
                false,
            ),
            Self::KoreanHanjaInformal => japanese_or_korean(
                value,
                &['零', '一', '二', '三', '四', '五', '六', '七', '八', '九'],
                &['十', '百', '千'],
                '萬',
                "마이너스 ",
                true,
                true,
            ),
            Self::KoreanHanjaFormal => japanese_or_korean(
                value,
                &['零', '壹', '貳', '參', '四', '五', '六', '七', '八', '九'],
                &['拾', '百', '仟'],
                '萬',
                "마이너스 ",
                false,
                false,
            ),
            Self::Alphabetic(symbols) => alphabetic(value, symbols),
            Self::Digits(symbols) => {
                let digits: Vec<char> = symbols.chars().collect();
                let raw = value.to_string();
                let text: String = raw
                    .chars()
                    .map(|c| {
                        let digit = c.to_digit(10).and_then(|d| digits.get(d as usize));
                        digit.copied().unwrap_or(c)
                    })
                    .collect();
                Some(text)
            }
        };
        text.unwrap_or_else(|| value.to_string())
    }

    /// Returns the marker of a list item, with the space that keeps it from the text.
    pub(crate) fn marker(self, value: i32) -> String {
        match self {
            Self::None => String::new(),
            Self::Disc
            | Self::Circle
            | Self::Square
            | Self::DisclosureOpen
            | Self::DisclosureClosed => format!("{}\u{a0}", self.format(value)),
            Self::TradChineseInformal
            | Self::SimpChineseInformal
            | Self::TradChineseFormal
            | Self::SimpChineseFormal
            | Self::JapaneseInformal
            | Self::JapaneseFormal
            | Self::Digits("〇一二三四五六七八九") => format!("{}、", self.format(value)),
            Self::KoreanHangulFormal | Self::KoreanHanjaInformal | Self::KoreanHanjaFormal => {
                format!("{},\u{a0}", self.format(value))
            }
            Self::Alphabetic(symbols) if !symbols.is_ascii() && symbols != LOWER_GREEK => {
                format!("{}、", self.format(value))
            }
            _ => format!("{}.\u{a0}", self.format(value)),
        }
    }
}

fn chinese(
    value: i32,
    digits: &[char; 10],
    units: &[char; 3],
    myriad: char,
    negative: &str,
    informal: bool,
) -> Option<String> {
    if !(-MAX_CJK_ADDITIVE..=MAX_CJK_ADDITIVE).contains(&value) {
        return None;
    }
    if value == 0 {
        return Some(digits[0].to_string());
    }
    let mut out = String::new();
    if value < 0 {
        out.push_str(negative);
    }
    let n = value.unsigned_abs();
    let (wan, rem) = (n / 10_000, n % 10_000);
    if wan > 0 {
        chinese_group(&mut out, wan, digits, units, informal);
        out.push(myriad);
        if rem > 0 {
            if rem < 1000 {
                out.push(digits[0]);
            }
            chinese_group(&mut out, rem, digits, units, false);
        }
    } else {
        chinese_group(&mut out, rem, digits, units, informal);
    }
    Some(out)
}

fn chinese_group(
    out: &mut String,
    group: u32,
    digits: &[char; 10],
    units: &[char; 3],
    drop_leading_ten_one: bool,
) {
    let places = [
        (group / 1000, Some(units[2])),
        ((group / 100) % 10, Some(units[1])),
        ((group / 10) % 10, Some(units[0])),
        (group % 10, None),
    ];
    let mut started = false;
    let mut pending_zero = false;
    for (digit, unit) in places {
        if digit == 0 {
            if started {
                pending_zero = true;
            }
            continue;
        }
        if pending_zero {
            out.push(digits[0]);
            pending_zero = false;
        }
        let omit_one = drop_leading_ten_one && (10..=19).contains(&group) && unit == Some(units[0]);
        if !omit_one {
            out.push(digits[digit as usize]);
        }
        if let Some(unit) = unit {
            out.push(unit);
        }
        started = true;
    }
}

fn japanese_or_korean(
    value: i32,
    digits: &[char; 10],
    units: &[char; 3],
    myriad: char,
    negative: &str,
    drop_unit_one: bool,
    drop_myriad_one: bool,
) -> Option<String> {
    if !(-MAX_CJK_ADDITIVE..=MAX_CJK_ADDITIVE).contains(&value) {
        return None;
    }
    if value == 0 {
        return Some(digits[0].to_string());
    }
    let mut out = String::new();
    if value < 0 {
        out.push_str(negative);
    }
    let n = value.unsigned_abs();
    let (wan, rem) = (n / 10_000, n % 10_000);
    if wan > 0 {
        if !(drop_myriad_one && wan == 1) {
            no_zero_group(&mut out, wan, digits, units, drop_unit_one);
        }
        out.push(myriad);
    }
    if rem > 0 {
        no_zero_group(&mut out, rem, digits, units, drop_unit_one);
    }
    Some(out)
}

fn no_zero_group(
    out: &mut String,
    group: u32,
    digits: &[char; 10],
    units: &[char; 3],
    drop_unit_one: bool,
) {
    let places = [
        (group / 1000, Some(units[2])),
        ((group / 100) % 10, Some(units[1])),
        ((group / 10) % 10, Some(units[0])),
        (group % 10, None),
    ];
    for (digit, unit) in places {
        if digit == 0 {
            continue;
        }
        if !(drop_unit_one && digit == 1 && unit.is_some()) {
            out.push(digits[digit as usize]);
        }
        if let Some(unit) = unit {
            out.push(unit);
        }
    }
}

fn additive(value: i32, most: i32, symbols: &[(i32, &str)]) -> Option<String> {
    if !(1..=most).contains(&value) {
        return None;
    }
    let mut rest = value;
    let mut text = String::new();
    for (weight, symbol) in symbols {
        while rest >= *weight {
            text.push_str(symbol);
            rest -= weight;
        }
    }
    Some(text)
}

/// Writes a number with one letter for each digit that is not 0.
fn letters(value: i32, most: i32, letters: &str) -> Option<String> {
    if !(1..=most).contains(&value) {
        return None;
    }
    let letters: Vec<char> = letters.chars().collect();
    let mut text = Vec::new();
    let mut rest = usize::try_from(value).ok()?;
    let mut block = 0;
    while rest > 0 {
        if rest % 10 > 0 {
            text.push(*letters.get(block * 9 + rest % 10 - 1)?);
        }
        rest /= 10;
        block += 1;
    }
    Some(text.into_iter().rev().collect())
}

fn hebrew(value: i32) -> Option<String> {
    const LETTERS: [(i32, &str); 24] = [
        (400, "ת"),
        (300, "ש"),
        (200, "ר"),
        (100, "ק"),
        (90, "צ"),
        (80, "פ"),
        (70, "ע"),
        (60, "ס"),
        (50, "נ"),
        (40, "מ"),
        (30, "ל"),
        (20, "כ"),
        // 15 and 16 are not written with letters that spell a holy name.
        (16, "טז"),
        (15, "טו"),
        (10, "י"),
        (9, "ט"),
        (8, "ח"),
        (7, "ז"),
        (6, "ו"),
        (5, "ה"),
        (4, "ד"),
        (3, "ג"),
        (2, "ב"),
        (1, "א"),
    ];
    let thousands = match value / 1000 {
        0 => String::new(),
        thousands => format!("{}׳", additive(thousands, 9, &LETTERS)?),
    };
    let rest = match value % 1000 {
        0 if value > 0 => String::new(),
        rest => additive(rest, 999, &LETTERS)?,
    };
    Some(thousands + &rest)
}

fn alphabetic(value: i32, symbols: &str) -> Option<String> {
    let symbols: Vec<char> = symbols.chars().collect();
    let mut rest = usize::try_from(value).ok().filter(|&value| value > 0)?;
    let mut text = Vec::new();
    while rest > 0 && text.len() < MAX_SYMBOLS {
        rest -= 1;
        text.push(symbols[rest % symbols.len()]);
        rest /= symbols.len();
    }
    Some(text.into_iter().rev().collect())
}

/// Counter changes that an element makes without a style sheet saying so.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct ListNumbering {
    /// A list starts, and the next item follows this number.
    pub(crate) reset: Option<i32>,
    /// An item starts, this far from the last.
    pub(crate) step: Option<i32>,
    /// An item has this number.
    pub(crate) value: Option<i32>,
}

/// The counters in scope while the document is walked through.
#[derive(Debug, Clone, Default)]
pub(crate) struct Counters {
    /// For each name the nested counters, with the depth of the element that made each.
    counters: HashMap<Arc<str>, Vec<(i32, usize)>>,
    quote_depth: usize,
}

pub(crate) const LIST_ITEM: &str = "list-item";

impl Counters {
    /// Applies the counter properties of an element or a generated box.
    pub(crate) fn enter(&mut self, style: &Style, numbering: ListNumbering, depth: usize) {
        let names_list =
            |list: &[(Arc<str>, i32)]| list.iter().any(|(name, _)| &**name == LIST_ITEM);
        if let Some(value) = numbering
            .reset
            .filter(|_| !names_list(&style.counter_reset))
        {
            self.reset(&Arc::from(LIST_ITEM), value, depth);
        }
        for (name, value) in style.counter_reset.iter() {
            self.reset(name, *value, depth);
        }
        if let Some(step) = numbering
            .step
            .filter(|_| !names_list(&style.counter_increment))
        {
            let value = self.current(&Arc::from(LIST_ITEM), depth);
            *value = value.saturating_add(step);
        }
        for (name, step) in style.counter_increment.iter() {
            let value = self.current(name, depth);
            *value = value.saturating_add(*step);
        }
        if let Some(value) = numbering.value {
            *self.current(&Arc::from(LIST_ITEM), depth) = value;
        }
        for (name, value) in style.counter_set.iter() {
            *self.current(name, depth) = *value;
        }
    }

    /// Forgets the counters that elements inside the one at this depth made.
    pub(crate) fn leave(&mut self, depth: usize) {
        self.counters.retain(|_, levels| {
            while levels.last().is_some_and(|(_, made_at)| *made_at > depth) {
                levels.pop();
            }
            !levels.is_empty()
        });
    }

    fn reset(&mut self, name: &Arc<str>, value: i32, depth: usize) {
        let levels = self.counters.entry(Arc::clone(name)).or_default();
        // A counter of an earlier sibling ends here.
        while levels.last().is_some_and(|(_, made_at)| *made_at >= depth) {
            levels.pop();
        }
        levels.push((value, depth));
    }

    fn current(&mut self, name: &Arc<str>, depth: usize) -> &mut i32 {
        let levels = self.counters.entry(Arc::clone(name)).or_default();
        if levels.is_empty() {
            levels.push((0, depth));
        }
        let last = levels.len() - 1;
        &mut levels[last].0
    }

    /// Returns the value of the innermost counter with this name, or 0.
    pub(crate) fn value(&self, name: &str) -> i32 {
        let levels = self.counters.get(name);
        levels
            .and_then(|levels| levels.last())
            .map_or(0, |level| level.0)
    }

    /// Returns all counters with this name, from the outside in.
    pub(crate) fn joined(&self, name: &str, separator: &str, style: CounterStyle) -> String {
        match self.counters.get(name) {
            Some(levels) => levels
                .iter()
                .take(MAX_LEVELS)
                .map(|(value, _)| style.format(*value))
                .collect::<Vec<_>>()
                .join(separator),
            None => style.format(0),
        }
    }

    pub(crate) fn open_quote(&mut self, style: &Style) -> Arc<str> {
        let mark = quote_marks(style, self.quote_depth).0;
        self.quote_depth += 1;
        mark
    }

    pub(crate) fn close_quote(&mut self, style: &Style) -> Arc<str> {
        // A closing mark without an opening one is left out.
        let Some(depth) = self.quote_depth.checked_sub(1) else {
            return Arc::from("");
        };
        self.quote_depth = depth;
        quote_marks(style, depth).1
    }
}

fn quote_marks(style: &Style, depth: usize) -> (Arc<str>, Arc<str>) {
    match &style.quotes {
        Quotes::None => (Arc::from(""), Arc::from("")),
        Quotes::Pairs(pairs) => {
            let index = depth.min(pairs.len().saturating_sub(1));
            pairs.get(index).cloned().unwrap_or_default()
        }
        Quotes::Auto => {
            let language = style
                .language
                .as_deref()
                .unwrap_or("en")
                .to_ascii_lowercase();
            let main = language.split(['-', '_']).next().unwrap_or_default();
            let marks = match (main, language.as_str()) {
                (_, "de-ch" | "fr-ch" | "it-ch") => ["«", "»", "‹", "›"],
                (_, "pt-br") => ["“", "”", "‘", "’"],
                ("de" | "cs" | "sk" | "sl" | "is" | "lt" | "et" | "bg" | "ka", _) => {
                    ["„", "“", "‚", "‘"]
                }
                ("pl" | "ro" | "hu" | "hr" | "sr" | "mk", _) => ["„", "”", "«", "»"],
                ("fr", _) => ["«\u{202f}", "\u{202f}»", "“", "”"],
                ("es" | "it" | "pt" | "ca" | "el" | "no" | "nb" | "nn", _) => ["«", "»", "“", "”"],
                ("ru" | "uk" | "be", _) => ["«", "»", "„", "“"],
                ("da", _) => ["»", "«", "›", "‹"],
                ("sv" | "fi", _) => ["”", "”", "’", "’"],
                ("nl", _) => ["‘", "’", "“", "”"],
                ("ja", _) | (_, "zh-tw" | "zh-hk" | "zh-hant") => ["「", "」", "『", "』"],
                _ => ["“", "”", "‘", "’"],
            };
            let [open, close, inner_open, inner_close] = marks;
            if depth % 2 == 0 {
                (Arc::from(open), Arc::from(close))
            } else {
                (Arc::from(inner_open), Arc::from(inner_close))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers_in_many_styles() {
        let written = |name, value| CounterStyle::from_name(name).map(|style| style.format(value));
        for (name, value, expected) in [
            ("decimal", -3, "-3"),
            ("decimal-leading-zero", 7, "07"),
            ("lower-roman", 1994, "mcmxciv"),
            ("upper-roman", 0, "0"),
            ("lower-alpha", 27, "aa"),
            ("upper-latin", 26, "Z"),
            ("lower-greek", 2, "β"),
            ("armenian", 1996, "ՌՋՂԶ"),
            ("hebrew", 15, "טו"),
            ("arabic-indic", 10, "١٠"),
            ("no-such-style", 4, "4"),
        ] {
            assert_eq!(written(name, value).as_deref(), Some(expected), "{name}");
        }
    }

    #[test]
    fn additive_cjk_counters_above_ten() {
        let written = |name, value| CounterStyle::from_name(name).map(|style| style.format(value));
        for (name, value, expected) in [
            ("cjk-decimal", 105, "一〇五"),
            ("cjk-ideographic", 0, "零"),
            ("cjk-ideographic", 10, "十"),
            ("cjk-ideographic", 11, "十一"),
            ("cjk-ideographic", 101, "一百零一"),
            ("cjk-ideographic", 1001, "一千零一"),
            ("cjk-ideographic", 10_005, "一萬零五"),
            (
                "trad-chinese-informal",
                99_999_999,
                "九千九百九十九萬九千九百九十九",
            ),
            ("simp-chinese-informal", 12, "十二"),
            ("simp-chinese-informal", 10_015, "一万零一十五"),
            ("simp-chinese-informal", -42, "负四十二"),
            ("simp-chinese-formal", 11, "壹拾壹"),
            ("japanese-informal", 0, "〇"),
            ("japanese-informal", 11, "十一"),
            ("japanese-informal", 1111, "千百十一"),
            ("japanese-informal", 10_000, "一万"),
            ("japanese-informal", 11_111, "一万千百十一"),
            (
                "japanese-informal",
                99_999_999,
                "九千九百九十九万九千九百九十九",
            ),
            ("japanese-formal", 11, "壱拾壱"),
            ("korean-hangul-formal", 0, "영"),
            ("korean-hangul-formal", 11, "일십일"),
            ("korean-hangul-formal", 1005, "일천오"),
            ("korean-hangul-formal", 12_345, "일만이천삼백사십오"),
            (
                "korean-hangul-formal",
                99_999_999,
                "구천구백구십구만구천구백구십구",
            ),
            ("korean-hangul-formal", -11, "마이너스 일십일"),
            ("korean-hanja-informal", 10_000, "萬"),
            ("cjk-ideographic", 100_000_000, "100000000"),
        ] {
            assert_eq!(
                written(name, value).as_deref(),
                Some(expected),
                "{name} {value}"
            );
        }
        assert_eq!(
            CounterStyle::from_name("cjk-ideographic").map(|s| s.marker(11)),
            Some("十一、".to_owned())
        );
        assert_eq!(
            CounterStyle::from_name("korean-hangul-formal").map(|s| s.marker(11)),
            Some("일십일,\u{a0}".to_owned())
        );
    }

    #[test]
    fn counters_nest_with_elements() {
        let mut counters = Counters::default();
        let mut section = Style::clone(Style::initial());
        section.counter_reset = Arc::from([(Arc::from("s"), 0)]);
        let mut item = Style::clone(Style::initial());
        item.counter_increment = Arc::from([(Arc::from("s"), 1)]);
        let plain = ListNumbering::default();
        counters.enter(&section, plain, 0);
        counters.enter(&item, plain, 1);
        counters.enter(&item, plain, 1);
        counters.enter(&section, plain, 2);
        counters.enter(&item, plain, 3);
        assert_eq!(counters.joined("s", ".", CounterStyle::Decimal), "2.1");
        counters.leave(1);
        assert_eq!(counters.value("s"), 2);
        counters.leave(0);
        counters.enter(&item, plain, 1);
        assert_eq!(counters.value("s"), 3);
    }

    #[test]
    fn quotes_alternate() {
        let mut counters = Counters::default();
        let style = Style::initial();
        assert_eq!(&*counters.open_quote(style), "“");
        assert_eq!(&*counters.open_quote(style), "‘");
        assert_eq!(&*counters.close_quote(style), "’");
        assert_eq!(&*counters.close_quote(style), "”");
        assert_eq!(&*counters.close_quote(style), "");
    }
}

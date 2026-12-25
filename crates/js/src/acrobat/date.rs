//! `util.printd`, `util.scand`, and the dates of the forms.

const SECONDS_PER_DAY: i64 = 86_400;
const MONTHS: [&str; 12] = [
    "January",
    "February",
    "March",
    "April",
    "May",
    "June",
    "July",
    "August",
    "September",
    "October",
    "November",
    "December",
];
const DAYS: [&str; 7] = [
    "Sunday",
    "Monday",
    "Tuesday",
    "Wednesday",
    "Thursday",
    "Friday",
    "Saturday",
];

/// The formats that `AFDate_Format` chooses by number.
const DATE_FORMATS: [&str; 14] = [
    "m/d",
    "m/d/yy",
    "mm/dd/yy",
    "mm/yy",
    "d-mmm",
    "d-mmm-yy",
    "dd-mmm-yy",
    "yy-mm-dd",
    "mmm-yy",
    "mmmm-yy",
    "mmm d, yyyy",
    "mmmm d, yyyy",
    "m/d/yy h:MM tt",
    "m/d/yy HH:MM",
];
/// The formats that `AFTime_Format` chooses by number.
const TIME_FORMATS: [&str; 4] = ["HH:MM", "h:MM tt", "HH:MM:ss", "h:MM:ss tt"];

pub(super) fn date_format(index: f64) -> Option<&'static str> {
    choose(&DATE_FORMATS, index)
}

pub(super) fn time_format(index: f64) -> Option<&'static str> {
    choose(&TIME_FORMATS, index)
}

fn choose(formats: &[&'static str], index: f64) -> Option<&'static str> {
    // Converting a float to an integer saturates; NaN and fractions choose nothing.
    formats
        .get(index as usize)
        .copied()
        .filter(|_| index >= 0.0 && index.fract() == 0.0)
}

/// A date and time without a zone.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct DateTime {
    pub(super) year: i64,
    /// From 1.
    pub(super) month: i64,
    /// From 1.
    pub(super) day: i64,
    pub(super) hour: i64,
    pub(super) minute: i64,
    pub(super) second: i64,
}

impl DateTime {
    /// From seconds since 1970. Scripts hold dates within 8.64e12 seconds of it.
    pub(super) fn from_seconds(seconds: i64) -> Self {
        // Days are counted from 1 March of year 0, so that a leap day ends its year.
        let days = seconds.div_euclid(SECONDS_PER_DAY) + 719_468;
        let time = seconds.rem_euclid(SECONDS_PER_DAY);
        let era = days.div_euclid(146_097);
        let day_of_era = days.rem_euclid(146_097);
        let year_of_era =
            (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
        let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
        let shifted = (5 * day_of_year + 2) / 153;
        let month = if shifted < 10 {
            shifted + 3
        } else {
            shifted - 9
        };
        Self {
            year: era * 400 + year_of_era + i64::from(month <= 2),
            month,
            day: day_of_year - (153 * shifted + 2) / 5 + 1,
            hour: time / 3600,
            minute: time / 60 % 60,
            second: time % 60,
        }
    }

    /// Seconds since 1970. All parts are small: [`DateTime::is_valid`] holds.
    pub(super) fn to_seconds(self) -> i64 {
        self.days() * SECONDS_PER_DAY + self.hour * 3600 + self.minute * 60 + self.second
    }

    /// Days since 1970.
    fn days(self) -> i64 {
        let year = self.year - i64::from(self.month <= 2);
        let year_of_era = year.rem_euclid(400);
        let shifted = (self.month + 9) % 12;
        let day_of_year = (153 * shifted + 2) / 5 + self.day - 1;
        let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
        year.div_euclid(400) * 146_097 + day_of_era - 719_468
    }

    /// From 0 for Sunday.
    fn weekday(self) -> usize {
        // The first day of 1970 was a Thursday. The result is below 7.
        (self.days() + 4).rem_euclid(7) as usize
    }

    fn day_of_year(self) -> i64 {
        self.days()
            - Self {
                month: 1,
                day: 1,
                ..self
            }
            .days()
            + 1
    }

    fn is_valid(self) -> bool {
        let is_leap = self.year % 4 == 0 && (self.year % 100 != 0 || self.year % 400 == 0);
        let last = match self.month {
            2 => 28 + i64::from(is_leap),
            4 | 6 | 9 | 11 => 30,
            _ => 31,
        };
        (0..=9999).contains(&self.year)
            && (1..=12).contains(&self.month)
            && (1..=last).contains(&self.day)
            && (0..24).contains(&self.hour)
            && (0..60).contains(&self.minute)
            && (0..60).contains(&self.second)
    }

    fn month_name(self) -> &'static str {
        usize::try_from(self.month - 1)
            .ok()
            .and_then(|at| MONTHS.get(at))
            .copied()
            .unwrap_or("")
    }

    fn day_name(self) -> &'static str {
        DAYS.get(self.weekday()).copied().unwrap_or("")
    }

    fn hour_of_twelve(self) -> i64 {
        (self.hour + 11) % 12 + 1
    }
}

/// The first three letters, which abbreviate the English names of days and months.
fn short(name: &str) -> &str {
    name.get(..3).unwrap_or(name)
}

/// Splits a format into runs of one letter and other characters.
fn runs(format: &str) -> impl Iterator<Item = &str> {
    let mut rest = format;
    std::iter::from_fn(move || {
        let first = rest.chars().next()?;
        let length = if first == '\\' {
            // With the character it escapes.
            rest.chars().take(2).map(char::len_utf8).sum()
        } else {
            let longest = if matches!(first, 'm' | 'd' | 'y') {
                4
            } else {
                2
            };
            let count = rest
                .chars()
                .take(longest)
                .take_while(|&c| c == first)
                .count();
            // Three letters `y`, and the like, are two and one.
            let is_known = !(first == 'y' && count == 3);
            if first.is_ascii_alphabetic() && is_known {
                count
            } else if first.is_ascii_alphabetic() {
                2
            } else {
                first.len_utf8()
            }
        };
        let (run, after) = rest.split_at(length);
        rest = after;
        Some(run)
    })
}

/// Writes a date in one of the patterns of `util.printd`.
pub(super) fn print(format: &str, date: DateTime) -> Result<String, &'static str> {
    let mut out = String::new();
    for run in runs(format) {
        let text = match run {
            "mmmm" => date.month_name().to_owned(),
            "mmm" => short(date.month_name()).to_owned(),
            "mm" => format!("{:02}", date.month),
            "m" => date.month.to_string(),
            "dddd" => date.day_name().to_owned(),
            "ddd" => short(date.day_name()).to_owned(),
            "dd" => format!("{:02}", date.day),
            "d" => date.day.to_string(),
            "yyyy" => format!("{:04}", date.year),
            "yy" => format!("{:02}", date.year.rem_euclid(100)),
            "HH" => format!("{:02}", date.hour),
            "H" => date.hour.to_string(),
            "hh" => format!("{:02}", date.hour_of_twelve()),
            "h" => date.hour_of_twelve().to_string(),
            "MM" => format!("{:02}", date.minute),
            "M" => date.minute.to_string(),
            "ss" => format!("{:02}", date.second),
            "s" => date.second.to_string(),
            "tt" => (if date.hour < 12 { "am" } else { "pm" }).to_owned(),
            "t" => (if date.hour < 12 { "a" } else { "p" }).to_owned(),
            "j" | "jj" => return Err("years of the Japanese era are not supported"),
            other => other.strip_prefix('\\').unwrap_or(other).to_owned(),
        };
        out.push_str(&text);
    }
    Ok(out)
}

/// Writes the date form of PDF, with an offset from UTC in seconds.
pub(super) fn print_pdf(date: DateTime, offset: i32) -> String {
    let sign = if offset < 0 { '-' } else { '+' };
    let minutes = offset.unsigned_abs() / 60;
    let DateTime {
        year,
        month,
        day,
        hour,
        minute,
        second,
    } = date;
    format!(
        "D:{year:04}{month:02}{day:02}{hour:02}{minute:02}{second:02}{sign}{:02}'{:02}'",
        minutes / 60,
        minutes % 60
    )
}

/// Writes a date in the picture language of XFA, in English.
pub(super) fn print_picture(format: &str, date: DateTime) -> Result<String, &'static str> {
    let mut out = String::new();
    let mut rest = format;
    // Several pictures may follow each other, as in `date{...} time{...}`.
    let mut has_category = false;
    while let Some((head, after)) = rest.split_once('{') {
        let between = head
            .trim_end_matches(|c: char| c.is_ascii_alphanumeric() || matches!(c, '(' | ')' | '_'));
        let category = head.get(between.len()..).unwrap_or_default();
        let (name, locale) = category.split_once('(').unwrap_or((category, "en)"));
        if !locale.starts_with("en") {
            return Err("only English date pictures are supported");
        }
        let is_time = match name {
            "date" => false,
            "time" => true,
            _ => return Err("unknown category in the date picture"),
        };
        let Some((picture, after)) = after.split_once('}') else {
            return Err("missing } in the date picture");
        };
        out.push_str(between);
        print_symbols(&mut out, picture, date, is_time)?;
        has_category = true;
        rest = after;
    }
    if has_category {
        out.push_str(rest);
    } else {
        print_symbols(&mut out, rest, date, false)?;
    }
    Ok(out)
}

fn print_symbols(
    out: &mut String,
    picture: &str,
    date: DateTime,
    is_time: bool,
) -> Result<(), &'static str> {
    let mut rest = picture;
    let mut is_quoted = false;
    while let Some(first) = rest.chars().next() {
        // Two quotes stand for one, inside quoted text and outside.
        if let Some(after) = rest.strip_prefix("''") {
            out.push('\'');
            rest = after;
            continue;
        }
        if first == '\'' || is_quoted || !first.is_ascii_alphabetic() {
            if first == '\'' {
                is_quoted = !is_quoted;
            } else {
                out.push(first);
            }
            rest = rest.get(first.len_utf8()..).unwrap_or_default();
            continue;
        }
        let length = rest.find(|c: char| c != first).unwrap_or(rest.len());
        let (symbol, after) = rest.split_at(length);
        rest = after;
        let text = match (symbol, is_time) {
            ("D", false) => date.day.to_string(),
            ("DD", false) => format!("{:02}", date.day),
            ("J", false) => date.day_of_year().to_string(),
            ("JJJ", false) => format!("{:03}", date.day_of_year()),
            ("M", false) => date.month.to_string(),
            ("MM", false) => format!("{:02}", date.month),
            ("MMM", false) => short(date.month_name()).to_owned(),
            ("MMMM", false) => date.month_name().to_owned(),
            ("E", false) => (date.weekday() + 1).to_string(),
            ("EEE", false) => short(date.day_name()).to_owned(),
            ("EEEE", false) => date.day_name().to_owned(),
            ("YY", false) => format!("{:02}", date.year.rem_euclid(100)),
            ("YYYY", false) => format!("{:04}", date.year),
            ("G", false) => (if date.year > 0 { "AD" } else { "BC" }).to_owned(),
            ("h", true) => date.hour_of_twelve().to_string(),
            ("hh", true) => format!("{:02}", date.hour_of_twelve()),
            ("k", true) => (date.hour % 12).to_string(),
            ("kk", true) => format!("{:02}", date.hour % 12),
            ("H", true) => date.hour.to_string(),
            ("HH", true) => format!("{:02}", date.hour),
            ("K", true) => ((date.hour + 23) % 24 + 1).to_string(),
            ("KK", true) => format!("{:02}", (date.hour + 23) % 24 + 1),
            ("M", true) => date.minute.to_string(),
            ("MM", true) => format!("{:02}", date.minute),
            ("S", true) => date.second.to_string(),
            ("SS", true) => format!("{:02}", date.second),
            ("A", true) => (if date.hour < 12 { "AM" } else { "PM" }).to_owned(),
            _ => return Err("this symbol of the date picture is not supported"),
        };
        out.push_str(&text);
    }
    if is_quoted {
        Err("missing ' in the date picture")
    } else {
        Ok(())
    }
}

/// The parts of a date that a text gave.
#[derive(Debug, Clone, Copy, Default)]
struct Parts {
    year: Option<i64>,
    month: Option<i64>,
    day: Option<i64>,
    hour: Option<i64>,
    minute: Option<i64>,
    second: Option<i64>,
    is_afternoon: Option<bool>,
}

impl Parts {
    /// Fills the gaps: a text without any date means today, and one without a year this year.
    fn complete(self, today: DateTime) -> Option<DateTime> {
        let has_date = self.year.or(self.month).or(self.day).is_some();
        let (month, day) = if has_date {
            (1, 1)
        } else {
            (today.month, today.day)
        };
        let mut hour = self.hour.unwrap_or(0);
        if let Some(is_afternoon) = self.is_afternoon
            && hour <= 12
        {
            hour = hour % 12 + if is_afternoon { 12 } else { 0 };
        }
        let date = DateTime {
            year: self.year.unwrap_or(today.year),
            month: self.month.unwrap_or(month),
            day: self.day.unwrap_or(day),
            hour,
            minute: self.minute.unwrap_or(0),
            second: self.second.unwrap_or(0),
        };
        date.is_valid().then_some(date)
    }
}

/// Adds the century to a year of two digits, as Adobe documents.
fn full_year(year: i64, digits: usize) -> i64 {
    match year {
        _ if digits > 2 => year,
        0..50 => year + 2000,
        _ => year + 1900,
    }
}

/// Takes a number of at most this many digits, and tells how many it had.
fn take_number(rest: &mut &str, most: usize) -> Option<(i64, usize)> {
    let text = *rest;
    let available = text.bytes().take_while(u8::is_ascii_digit).count();
    let count = available.min(most);
    let (digits, after) = text.split_at(count);
    *rest = after;
    Some((digits.parse().ok()?, count))
}

/// Reads a text in a pattern of `util.printd`. Other signs may stand between the parts.
pub(super) fn scan(format: &str, text: &str, today: DateTime) -> Option<DateTime> {
    let mut rest = text.trim();
    let mut parts = Parts::default();
    for run in runs(format.trim()) {
        match run {
            "mmmm" | "mmm" => {
                let (month, after) = month_at(rest)?;
                parts.month = Some(month);
                rest = after;
            }
            "dddd" | "ddd" => {
                let letters = rest
                    .find(|c: char| !c.is_alphabetic())
                    .unwrap_or(rest.len());
                rest = rest.get(letters..)?;
            }
            "mm" | "m" => parts.month = Some(take_number(&mut rest, 2)?.0),
            "dd" | "d" => parts.day = Some(take_number(&mut rest, 2)?.0),
            "yyyy" | "yy" => {
                // A year of four digits is welcome where two are asked for, unless more digits
                // follow, which belong to the next part.
                let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
                let most = if run == "yyyy" || digits == 4 { 4 } else { 2 };
                let (year, count) = take_number(&mut rest, most)?;
                parts.year = Some(full_year(year, count));
            }
            "HH" | "H" | "hh" | "h" => parts.hour = Some(take_number(&mut rest, 2)?.0),
            "MM" | "M" => parts.minute = Some(take_number(&mut rest, 2)?.0),
            "ss" | "s" => parts.second = Some(take_number(&mut rest, 2)?.0),
            "tt" | "t" => {
                let letter = rest.chars().next()?.to_ascii_lowercase();
                parts.is_afternoon = Some(match letter {
                    'a' => false,
                    'p' => true,
                    _ => return None,
                });
                let letters =
                    rest.find(|c: char| !matches!(c, 'a' | 'A' | 'p' | 'P' | 'm' | 'M' | '.'));
                rest = rest.get(letters.unwrap_or(rest.len())..)?;
            }
            literal => {
                let literal = literal.strip_prefix('\\').unwrap_or(literal);
                rest = match rest.strip_prefix(literal) {
                    Some(after) => after,
                    None if literal.contains(char::is_alphanumeric) => return None,
                    None => rest.trim_start_matches(|c: char| !c.is_alphanumeric()),
                };
            }
        }
    }
    if !rest.trim().is_empty() {
        return None;
    }
    parts.complete(today)
}

/// Reads a full or shortened month name and returns its number.
fn month_at(text: &str) -> Option<(i64, &str)> {
    let end = text
        .find(|c: char| !c.is_ascii_alphabetic())
        .unwrap_or(text.len());
    let (word, rest) = text.split_at(end);
    let is_name = |name: &str| {
        word.len() >= 3
            && name
                .get(..word.len())
                .is_some_and(|start| start.eq_ignore_ascii_case(word))
    };
    let index = MONTHS.iter().position(|name| is_name(name))?;
    Some((i64::try_from(index).ok()? + 1, rest))
}

/// Reads what a user typed into a date or time field, as well as it can.
///
/// If the text does not follow the format, its numbers are taken in the order of the format, and
/// further ones as a time.
pub(super) fn guess(format: &str, text: &str, today: DateTime) -> Option<DateTime> {
    if let Some(date) = scan(format, text, today) {
        return Some(date);
    }
    let named = text
        .split(|c: char| !c.is_ascii_alphabetic())
        .find_map(|word| month_at(word).map(|(month, _)| month));
    let mut order: Vec<char> = Vec::new();
    for run in runs(format) {
        if let Some(kind @ ('m' | 'd' | 'y')) = run.chars().next()
            && !matches!(run, "ddd" | "dddd")
            && !order.contains(&kind)
            && (kind != 'm' || named.is_none())
        {
            order.push(kind);
        }
    }
    let mut numbers: Vec<(i64, usize)> = Vec::new();
    for digits in text
        .split(|c: char| !c.is_ascii_digit())
        .filter(|digits| !digits.is_empty())
    {
        numbers.push((digits.parse().ok()?, digits.len()));
    }
    let mut parts = Parts {
        month: named,
        ..Parts::default()
    };
    let has_time = text.contains(':');
    let time_numbers = if has_time {
        text.matches(':').count() + 1
    } else {
        0
    };
    if numbers.len() + 1 == order.len() + time_numbers {
        // Without a year, this year is meant.
        order.retain(|&kind| kind != 'y');
    }
    // A year of four digits is one wherever it stands.
    if let Some(at) = order.iter().position(|&kind| kind == 'y')
        && let Some(year) = numbers
            .iter()
            .take(order.len())
            .position(|&(_, digits)| digits == 4)
        && year != at
    {
        order.remove(at);
        order.insert(year, 'y');
    }
    let mut numbers = numbers.into_iter();
    for kind in order {
        let (number, digits) = numbers.next()?;
        match kind {
            'm' => parts.month = Some(number),
            'd' => parts.day = Some(number),
            _ => parts.year = Some(full_year(number, digits)),
        }
    }
    let lower = text.trim_end().to_ascii_lowercase();
    let marks = [
        ("pm", true),
        ("p", true),
        ("p.m.", true),
        ("am", false),
        ("a", false),
        ("a.m.", false),
    ];
    parts.is_afternoon = marks
        .iter()
        .find(|(mark, _)| {
            lower
                .strip_suffix(*mark)
                .is_some_and(|before| before.trim_end().ends_with(|c: char| c.is_ascii_digit()))
        })
        .map(|&(_, is_afternoon)| is_afternoon);
    if has_time || parts.is_afternoon.is_some() {
        parts.hour = Some(numbers.next()?.0);
        parts.minute = numbers.next().map(|(number, _)| number);
        parts.second = numbers.next().map(|(number, _)| number);
    }
    let has_any = parts
        .year
        .or(parts.month)
        .or(parts.day)
        .or(parts.hour)
        .is_some();
    if !has_any || numbers.next().is_some() {
        return None;
    }
    parts.complete(today)
}

/// Reads the date form of PDF. The offset from UTC, in seconds, is missing for a local time.
pub(super) fn scan_pdf(text: &str, today: DateTime) -> Option<(DateTime, Option<i64>)> {
    let digits = text.trim().trim_start_matches("D:");
    let end = digits
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(digits.len());
    let (digits, zone) = digits.split_at(end);
    // All parts after the year may be missing.
    let format = "yyyymmddHHMMss".get(..digits.len())?;
    if digits.len() < 4 || digits.len() % 2 != 0 {
        return None;
    }
    let date = scan(format, digits, today)?;
    let sign = match zone.chars().next() {
        None => return Some((date, None)),
        Some('Z') => return Some((date, Some(0))),
        Some('+') => 1,
        Some('-') => -1,
        Some(_) => return None,
    };
    let mut numbers = zone
        .split(|c: char| !c.is_ascii_digit())
        .filter(|part| !part.is_empty());
    let hours: i64 = numbers.next()?.parse().ok().filter(|hours| *hours < 24)?;
    let minutes: i64 = match numbers.next() {
        Some(minutes) => minutes.parse().ok().filter(|minutes| *minutes < 60)?,
        None => 0,
    };
    Some((date, Some(sign * (hours * 3600 + minutes * 60))))
}

#[cfg(test)]
mod tests {
    use super::*;

    const AFTERNOON: DateTime = DateTime {
        year: 2000,
        month: 8,
        day: 1,
        hour: 14,
        minute: 56,
        second: 5,
    };
    const MORNING: DateTime = DateTime {
        year: 1997,
        month: 9,
        day: 3,
        hour: 9,
        minute: 8,
        second: 5,
    };

    fn day(year: i64, month: i64, day: i64) -> DateTime {
        DateTime {
            year,
            month,
            day,
            hour: 0,
            minute: 0,
            second: 0,
        }
    }

    #[test]
    fn counts_days() {
        assert_eq!(day(1970, 1, 1).to_seconds(), 0);
        assert_eq!(AFTERNOON.to_seconds(), 965_141_765);
        for seconds in [
            0,
            -1,
            951_782_400,
            965_141_765,
            -62_135_596_800,
            8_640_000_000_000,
        ] {
            assert_eq!(DateTime::from_seconds(seconds).to_seconds(), seconds);
        }
        assert_eq!(DateTime::from_seconds(951_782_400), day(2000, 2, 29));
        assert_eq!(AFTERNOON.weekday(), 2);
        assert_eq!(day(2000, 12, 31).day_of_year(), 366);
    }

    #[test]
    fn prints_each_documented_pattern() {
        for (format, wanted) in [
            ("mmmm", "September"),
            ("mmm", "Sep"),
            ("mm", "09"),
            ("m", "9"),
            ("dddd", "Wednesday"),
            ("ddd", "Wed"),
            ("dd", "03"),
            ("d", "3"),
            ("yyyy", "1997"),
            ("yy", "97"),
            ("HH", "09"),
            ("H", "9"),
            ("hh", "09"),
            ("h", "9"),
            ("MM", "08"),
            ("M", "8"),
            ("ss", "05"),
            ("s", "5"),
            ("tt", "am"),
            ("t", "a"),
            ("\\d\\\\ yyy", "d\\ 97y"),
            ("mmmm dd, yyyy", "September 03, 1997"),
        ] {
            assert_eq!(print(format, MORNING).as_deref(), Ok(wanted), "{format}");
        }
        assert_eq!(
            print("yyyy/mm/dd HH:MM:ss", AFTERNOON).as_deref(),
            Ok("2000/08/01 14:56:05")
        );
        assert_eq!(print("h:MM tt", AFTERNOON).as_deref(), Ok("2:56 pm"));
        assert!(print("jj", MORNING).is_err());
    }

    #[test]
    fn prints_pdf_dates() {
        assert_eq!(print_pdf(AFTERNOON, 7 * 3600), "D:20000801145605+07'00'");
        assert_eq!(print_pdf(AFTERNOON, -12_600), "D:20000801145605-03'30'");
    }

    #[test]
    fn prints_pictures() {
        let date = day(2004, 7, 13);
        let picture = "EEE, 'the' D 'of' MMMM, YYYY";
        assert_eq!(
            print_picture(picture, date).as_deref(),
            Ok("Tue, the 13 of July, 2004")
        );
        assert_eq!(
            print_picture("date{YYYY-MM-DD} at time{HH:MM:SS}", AFTERNOON).as_deref(),
            Ok("2000-08-01 at 14:56:05")
        );
        assert_eq!(print_picture("'o''clock'", date).as_deref(), Ok("o'clock"));
        assert!(print_picture("date(fr){DD MMMM, YYYY}", date).is_err());
        assert!(print_picture("'open", date).is_err());
    }

    #[test]
    fn scans_dates() {
        let today = day(2010, 5, 6);
        for (format, text, wanted) in [
            ("mm/dd/yyyy", "09/03/1997", Some(day(1997, 9, 3))),
            ("mm/dd/yyyy", "9-3-1997", Some(day(1997, 9, 3))),
            ("yyyy mmm dd", "1997 Sep 03", Some(day(1997, 9, 3))),
            ("mmmm d, yyyy", "september 3, 1997", Some(day(1997, 9, 3))),
            ("m/d/yy", "9/3/49", Some(day(2049, 9, 3))),
            ("m/d/yy", "9/3/50", Some(day(1950, 9, 3))),
            ("yymmdd", "970903", Some(day(1997, 9, 3))),
            ("m/d", "9/3", Some(day(2010, 9, 3))),
            ("mm/yy", "09/97", Some(day(1997, 9, 1))),
            (
                "yyyy/mm/dd h:MM:ss tt",
                "2000/08/01 2:56:05 PM",
                Some(AFTERNOON),
            ),
            ("mm/dd/yyyy", "02/30/2000", None),
            ("mm/dd/yyyy", "13/01/2000", None),
            ("mm/dd/yyyy", "09/03", None),
            ("mm/dd/yyyy", "09/03/1997 x", None),
            ("mm/dd/yyyy", "", None),
        ] {
            assert_eq!(scan(format, text, today), wanted, "{format} {text}");
        }
    }

    #[test]
    fn guesses_what_was_typed() {
        let today = day(2010, 5, 6);
        for (format, text, wanted) in [
            ("mm/dd/yyyy", "Sep 3, 1997", Some(day(1997, 9, 3))),
            ("mm/dd/yyyy", "1997-09-03", Some(day(1997, 9, 3))),
            ("mm/dd/yyyy", "9/3", Some(day(2010, 9, 3))),
            ("d-mmm-yy", "3/9/97", Some(day(1997, 9, 3))),
            (
                "HH:MM",
                "2:30 PM",
                Some(DateTime {
                    hour: 14,
                    minute: 30,
                    ..today
                }),
            ),
            (
                "h:MM tt",
                "14:30",
                Some(DateTime {
                    hour: 14,
                    minute: 30,
                    ..today
                }),
            ),
            (
                "HH:MM",
                "12:05 am",
                Some(DateTime {
                    hour: 0,
                    minute: 5,
                    ..today
                }),
            ),
            (
                "m/d/yy HH:MM",
                "9/3 14:30",
                Some(DateTime {
                    hour: 14,
                    minute: 30,
                    ..day(2010, 9, 3)
                }),
            ),
            ("HH:MM", "25:00", None),
            ("mm/dd/yyyy", "soon", None),
            ("HH:MM", "", None),
            ("mm/dd/yyyy", "99999999999999999999", None),
        ] {
            assert_eq!(guess(format, text, today), wanted, "{format} {text}");
        }
    }

    #[test]
    fn scans_pdf_dates() {
        let today = day(2010, 5, 6);
        let read = |text| scan_pdf(text, today);
        assert_eq!(
            read("D:20000801145605+07'00'"),
            Some((AFTERNOON, Some(25_200)))
        );
        assert_eq!(read("D:20000801145605Z"), Some((AFTERNOON, Some(0))));
        assert_eq!(read("D:2000"), Some((day(2000, 1, 1), None)));
        assert_eq!(read("D:200008011"), None);
        assert_eq!(read("D:"), None);
    }

    #[test]
    fn chooses_numbered_formats() {
        assert_eq!(date_format(0.0), Some("m/d"));
        assert_eq!(date_format(13.0), Some("m/d/yy HH:MM"));
        assert_eq!(date_format(14.0), None);
        assert_eq!(date_format(-1.0), None);
        assert_eq!(date_format(f64::NAN), None);
        assert_eq!(time_format(3.0), Some("h:MM:ss tt"));
    }
}

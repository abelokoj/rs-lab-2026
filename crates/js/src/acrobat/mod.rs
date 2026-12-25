//! Acrobat's objects and functions for form scripts, written from Adobe's public documentation.
//!
//! The `AF` functions read and change a global object named `event`. Whoever fires an event sets
//! it first.

mod color;
mod date;
mod mask;
mod number;
mod printf;

use crate::error::ScriptError;
use crate::host::{Alert, AlertAnswer, AlertButtons, AlertIcon, ConsoleAction, Question};
use crate::scope::Scope;
use crate::value::{Object, Value};

use color::Color;
use date::DateTime;
use mask::{Fill, Special};
use number::{Negative, Separators};
use printf::{Kind, Piece};

type Function = fn(&mut Scope<'_>, &[Value]) -> Result<Value, ScriptError>;

const GLOBALS: &[(&str, usize, Function)] = &[
    ("AFNumber_Format", 6, number_format),
    ("AFNumber_Keystroke", 6, number_keystroke),
    ("AFPercent_Format", 3, percent_format),
    ("AFPercent_Keystroke", 2, number_keystroke),
    ("AFDate_Format", 1, date_format),
    ("AFDate_FormatEx", 1, date_format_ex),
    ("AFDate_Keystroke", 1, date_keystroke),
    ("AFDate_KeystrokeEx", 1, date_keystroke_ex),
    ("AFTime_Format", 1, time_format),
    ("AFTime_FormatEx", 1, date_format_ex),
    ("AFTime_Keystroke", 1, time_keystroke),
    ("AFParseDateEx", 2, parse_date),
    ("AFSpecial_Format", 1, special_format),
    ("AFSpecial_Keystroke", 1, special_keystroke),
    ("AFSpecial_KeystrokeEx", 1, special_keystroke_ex),
    ("AFRange_Validate", 4, range_validate),
    ("AFSimple", 3, simple),
    ("AFSimple_Calculate", 2, simple_calculate),
    ("AFMakeNumber", 1, make_number),
    ("AFMakeArrayFromList", 1, make_array),
    ("AFMergeChange", 1, merge_change),
    ("AFExtractNums", 1, extract_nums),
];

const UTIL: &[(&str, usize, Function)] = &[
    ("printd", 3, printd),
    ("printf", 1, printf),
    ("printx", 2, printx),
    ("scand", 2, scand),
];

const COLOR: &[(&str, usize, Function)] =
    &[("convert", 2, color_convert), ("equal", 2, color_equal)];

const CONSOLE: &[(&str, usize, Function)] = &[
    ("println", 1, |scope, args| {
        let text = text_at(scope, args, 0)?;
        console(scope, ConsoleAction::Print(&text))
    }),
    ("show", 0, |scope, _| console(scope, ConsoleAction::Show)),
    ("hide", 0, |scope, _| console(scope, ConsoleAction::Hide)),
    ("clear", 0, |scope, _| console(scope, ConsoleAction::Clear)),
];

const APP: &[(&str, usize, Function)] = &[
    ("alert", 1, alert),
    ("beep", 0, beep),
    ("response", 1, response),
    ("launchURL", 1, launch_url),
    ("setTimeOut", 2, |_, _| {
        Err(ScriptError::not_allowed("app.setTimeOut"))
    }),
    ("setInterval", 2, |_, _| {
        Err(ScriptError::not_allowed("app.setInterval"))
    }),
    ("clearTimeOut", 1, |_, _| Ok(Value::Undefined)),
    ("clearInterval", 1, |_, _| Ok(Value::Undefined)),
];

/// Defines everything on the global object.
pub(crate) fn install(scope: &mut Scope<'_>) -> Result<(), ScriptError> {
    let global = scope.global();
    define(scope, &global, GLOBALS)?;
    let objects = [
        ("util", UTIL),
        ("color", COLOR),
        ("console", CONSOLE),
        ("app", APP),
    ];
    for (name, functions) in objects {
        let object = scope.object()?;
        define(scope, &object, functions)?;
        scope.set(&global, name, &Value::Object(object.clone()))?;
        match name {
            "color" => {
                for (name, color) in color::CONSTANTS {
                    scope.set(&object, name, &color_value(*color))?;
                }
            }
            // The same everywhere, so that results can be repeated.
            "app" => {
                for (name, value) in [
                    ("viewerType", Value::from("Reader")),
                    ("viewerVariation", Value::from("Reader")),
                    ("viewerVersion", Value::from(11)),
                    ("formsVersion", Value::from(11)),
                    ("platform", Value::from("UNIX")),
                    ("language", Value::from("ENU")),
                ] {
                    scope.set(&object, name, &value)?;
                }
            }
            _ => {}
        }
    }
    Ok(())
}

fn define(
    scope: &mut Scope<'_>,
    object: &Object,
    functions: &[(&str, usize, Function)],
) -> Result<(), ScriptError> {
    for &(name, arity, function) in functions {
        let function = scope.function(name, arity, function)?;
        scope.set(object, name, &Value::Object(function))?;
    }
    Ok(())
}

// ----- Arguments -----

fn arg(args: &[Value], index: usize) -> &Value {
    args.get(index).unwrap_or(&Value::Undefined)
}

/// A missing or null argument is an empty text.
fn text_at(scope: &mut Scope<'_>, args: &[Value], index: usize) -> Result<String, ScriptError> {
    text_of(scope, arg(args, index))
}

fn text_of(scope: &mut Scope<'_>, value: &Value) -> Result<String, ScriptError> {
    if value.is_nullish() {
        Ok(String::new())
    } else {
        scope.to_text(value)
    }
}

fn number_at(scope: &mut Scope<'_>, args: &[Value], index: usize) -> Result<f64, ScriptError> {
    scope.to_number(arg(args, index))
}

/// Reads an argument by position, or by name if the call passes one object literal.
fn named(
    scope: &mut Scope<'_>,
    args: &[Value],
    index: usize,
    name: &str,
) -> Result<Value, ScriptError> {
    match args {
        [Value::Object(options)] => scope.get(options, name),
        _ => Ok(arg(args, index).clone()),
    }
}

// ----- The event -----

/// The global `event`, with the properties that Acrobat gives it.
struct Event(Object);

impl Event {
    fn current(scope: &mut Scope<'_>) -> Result<Self, ScriptError> {
        let global = scope.global();
        match scope.get(&global, "event")? {
            Value::Object(event) => Ok(Self(event)),
            _ => Err(ScriptError::type_error("this function needs an event")),
        }
    }

    fn value(&self, scope: &mut Scope<'_>) -> Result<String, ScriptError> {
        let value = scope.get(&self.0, "value")?;
        text_of(scope, &value)
    }

    fn set_value(&self, scope: &mut Scope<'_>, value: &Value) -> Result<(), ScriptError> {
        scope.set(&self.0, "value", value)
    }

    fn will_commit(&self, scope: &mut Scope<'_>) -> Result<bool, ScriptError> {
        Ok(scope.get(&self.0, "willCommit")?.is_truthy())
    }

    /// The value before the change, the typed text, and the value after it.
    fn change(&self, scope: &mut Scope<'_>) -> Result<Change, ScriptError> {
        let value: Vec<u16> = self.value(scope)?.encode_utf16().collect();
        let typed = scope.get(&self.0, "change")?;
        let typed = text_of(scope, &typed)?;
        let mut place = |name: &str| -> Result<Option<usize>, ScriptError> {
            let place = scope.get(&self.0, name)?;
            let place = scope.to_number(&place)?;
            // Acrobat gives -1 where nothing is selected.
            Ok((place >= 0.0).then_some(place as usize))
        };
        let start = place("selStart")?.unwrap_or(0).min(value.len());
        let end = place("selEnd")?
            .unwrap_or(value.len())
            .clamp(start, value.len());
        let (before, _) = value.split_at(start);
        let (_, after) = value.split_at(end);
        Ok(Change {
            before: String::from_utf16_lossy(before),
            typed,
            after: String::from_utf16_lossy(after),
        })
    }

    /// Refuses the value or the change.
    fn refuse(&self, scope: &mut Scope<'_>) -> Result<Value, ScriptError> {
        scope.set(&self.0, "rc", &Value::Bool(false))?;
        Ok(Value::Undefined)
    }

    /// Refuses the value and tells the user why.
    fn refuse_loudly(&self, scope: &mut Scope<'_>, why: &str) -> Result<Value, ScriptError> {
        let mut alert = Alert {
            message: why.to_owned(),
            ..Alert::default()
        };
        if let Value::Object(target) = scope.get(&self.0, "target")?
            && let Value::String(name) = scope.get(&target, "name")?
        {
            alert.message = format!("{name}: {why}");
        }
        // The value is refused even where the host shows no messages.
        let _ = scope.host().alert(&alert);
        self.refuse(scope)
    }
}

struct Change {
    before: String,
    typed: String,
    after: String,
}

impl Change {
    fn merged(&self) -> String {
        format!("{}{}{}", self.before, self.typed, self.after)
    }
}

/// `AFMergeChange(event)`
fn merge_change(scope: &mut Scope<'_>, args: &[Value]) -> Result<Value, ScriptError> {
    let event = match arg(args, 0) {
        Value::Object(event) => Event(event.clone()),
        _ => Event::current(scope)?,
    };
    if event.will_commit(scope)? {
        return Ok(event.value(scope)?.into());
    }
    Ok(event.change(scope)?.merged().into())
}

// ----- Numbers -----

/// Reads `nDec` and `sepStyle`.
fn number_style(scope: &mut Scope<'_>, args: &[Value]) -> Result<(usize, Separators), ScriptError> {
    let decimals = number_at(scope, args, 0)?;
    if !(0.0..=100.0).contains(&decimals) {
        return Err(ScriptError::range_error(
            "the number of decimals must be from 0 to 100",
        ));
    }
    let style = number_at(scope, args, 1)?;
    let separators = Separators::from_style(style)
        .ok_or_else(|| ScriptError::range_error("the separator style must be from 0 to 4"))?;
    Ok((decimals as usize, separators))
}

/// `AFNumber_Format(nDec, sepStyle, negStyle, currStyle, strCurrency, bCurrencyPrepend)`
fn number_format(scope: &mut Scope<'_>, args: &[Value]) -> Result<Value, ScriptError> {
    let event = Event::current(scope)?;
    let (decimals, separators) = number_style(scope, args)?;
    let Some(value) = number::parse(&event.value(scope)?) else {
        event.set_value(scope, &"".into())?;
        return Ok(Value::Undefined);
    };
    let negative = Negative::from_style(number_at(scope, args, 2)?);
    let currency = text_at(scope, args, 4)?;
    let currency = if arg(args, 5).is_truthy() {
        (currency.as_str(), "")
    } else {
        ("", currency.as_str())
    };
    let text = number::amount(value, decimals, separators, negative, currency);
    event.set_value(scope, &text.into())?;
    if negative.in_red {
        color_target(scope, &event, value < 0.0)?;
    }
    Ok(Value::Undefined)
}

/// Shows a negative amount in red, and takes the red away from another.
fn color_target(
    scope: &mut Scope<'_>,
    event: &Event,
    is_negative: bool,
) -> Result<(), ScriptError> {
    const RED: Color = Color::Rgb([1.0, 0.0, 0.0]);
    let Value::Object(target) = scope.get(&event.0, "target")? else {
        return Ok(());
    };
    let current = scope.get(&target, "textColor")?;
    let is_red = matches!(current, Value::Array(_)) && read_color(scope, &current)?.is_same(RED);
    if is_negative && !is_red {
        scope.set(&target, "textColor", &color_value(RED))?;
    } else if !is_negative && is_red {
        scope.set(&target, "textColor", &color_value(Color::Gray(0.0)))?;
    }
    Ok(())
}

/// `AFNumber_Keystroke` and `AFPercent_Keystroke`, whose first two arguments are the same.
fn number_keystroke(scope: &mut Scope<'_>, args: &[Value]) -> Result<Value, ScriptError> {
    let event = Event::current(scope)?;
    let (_, separators) = number_style(scope, args)?;
    if event.will_commit(scope)? {
        let value = event.value(scope)?;
        let value = value.trim();
        if !value.is_empty() && !number::is_complete(value) {
            return event.refuse_loudly(scope, "This field needs a number.");
        }
    } else if !number::can_start(
        event.change(scope)?.merged().trim_start(),
        separators.decimal,
    ) {
        return event.refuse(scope);
    }
    Ok(Value::Undefined)
}

/// `AFPercent_Format(nDec, sepStyle, bPercentPrepend)`
fn percent_format(scope: &mut Scope<'_>, args: &[Value]) -> Result<Value, ScriptError> {
    let event = Event::current(scope)?;
    let (decimals, separators) = number_style(scope, args)?;
    let text = match number::parse(&event.value(scope)?) {
        Some(value) => {
            let sign = if arg(args, 2).is_truthy() {
                ("%", "")
            } else {
                ("", "%")
            };
            let negative = Negative::from_style(0.0);
            number::amount(value * 100.0, decimals, separators, negative, sign)
        }
        None => String::new(),
    };
    event.set_value(scope, &text.into())?;
    Ok(Value::Undefined)
}

/// `AFMakeNumber(string)`
fn make_number(scope: &mut Scope<'_>, args: &[Value]) -> Result<Value, ScriptError> {
    Ok(number_of(scope, arg(args, 0))?.into())
}

fn number_of(scope: &mut Scope<'_>, value: &Value) -> Result<Option<f64>, ScriptError> {
    Ok(match value {
        Value::Number(number) => Some(*number).filter(|number| number.is_finite()),
        _ => number::parse(&text_of(scope, value)?),
    })
}

/// `AFExtractNums(string)`
fn extract_nums(scope: &mut Scope<'_>, args: &[Value]) -> Result<Value, ScriptError> {
    let runs = number::digit_runs(&text_at(scope, args, 0)?);
    if runs.is_empty() {
        return Ok(Value::Null);
    }
    Ok(Value::Array(runs.into_iter().map(Value::String).collect()))
}

/// `AFRange_Validate(bGreaterThan, nGreaterThan, bLessThan, nLessThan)`
fn range_validate(scope: &mut Scope<'_>, args: &[Value]) -> Result<Value, ScriptError> {
    let event = Event::current(scope)?;
    let value = event.value(scope)?;
    if value.is_empty() {
        return Ok(Value::Undefined);
    }
    let least = if arg(args, 0).is_truthy() {
        Some(number_at(scope, args, 1)?)
    } else {
        None
    };
    let most = if arg(args, 2).is_truthy() {
        Some(number_at(scope, args, 3)?)
    } else {
        None
    };
    let fits = number::parse(&value).is_some_and(|value| {
        least.is_none_or(|least| value >= least) && most.is_none_or(|most| value <= most)
    });
    if fits {
        return Ok(Value::Undefined);
    }
    let why = match (least, most) {
        (Some(least), Some(most)) => format!("The value must be from {least} to {most}."),
        (Some(least), None) => format!("The value must be at least {least}."),
        (None, Some(most)) => format!("The value must be at most {most}."),
        // Without limits, any value is fine.
        (None, None) => return Ok(Value::Undefined),
    };
    event.refuse_loudly(scope, &why)
}

// ----- Calculations -----

/// Combines two values as `AFSimple` does. The average of a list is taken from its sum.
fn combine(function: &str, a: f64, b: f64) -> Result<f64, ScriptError> {
    match function {
        "SUM" | "AVG" => Ok(a + b),
        "PRD" => Ok(a * b),
        "MIN" => Ok(a.min(b)),
        "MAX" => Ok(a.max(b)),
        _ => Err(ScriptError::type_error(
            "the function must be AVG, SUM, PRD, MIN, or MAX",
        )),
    }
}

/// `AFSimple(cFunction, nValue1, nValue2)`
fn simple(scope: &mut Scope<'_>, args: &[Value]) -> Result<Value, ScriptError> {
    let function = text_at(scope, args, 0)?;
    let a = number_of(scope, arg(args, 1))?.unwrap_or(0.0);
    let b = number_of(scope, arg(args, 2))?.unwrap_or(0.0);
    let result = combine(&function, a, b)?;
    Ok(Value::Number(if function == "AVG" {
        result / 2.0
    } else {
        result
    }))
}

fn names(scope: &mut Scope<'_>, value: &Value) -> Result<Vec<String>, ScriptError> {
    if let Value::Array(names) = value {
        return names.iter().map(|name| text_of(scope, name)).collect();
    }
    let list = text_of(scope, value)?;
    Ok(list
        .split(',')
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map(str::to_owned)
        .collect())
}

/// `AFMakeArrayFromList(string)`
fn make_array(scope: &mut Scope<'_>, args: &[Value]) -> Result<Value, ScriptError> {
    let names = names(scope, arg(args, 0))?;
    Ok(Value::Array(names.into_iter().map(Value::String).collect()))
}

/// `AFSimple_Calculate(cFunction, cFields)`
///
/// An empty field counts as zero. A field with parts, for which `getArray` returns them, counts
/// each.
fn simple_calculate(scope: &mut Scope<'_>, args: &[Value]) -> Result<Value, ScriptError> {
    let event = Event::current(scope)?;
    let function = text_at(scope, args, 0)?;
    // Refuses an unknown function even if there is nothing to combine.
    combine(&function, 0.0, 0.0)?;
    let names = names(scope, arg(args, 1))?;
    let global = scope.global();
    let Value::Object(get_field) = scope.get(&global, "getField")? else {
        return Err(ScriptError::type_error("there is no document with fields"));
    };
    let mut total: Option<f64> = None;
    let mut count = 0.0;
    for name in names {
        let found = scope.call(&get_field, &Value::Undefined, &[name.as_str().into()])?;
        let Value::Object(field) = found else {
            return Err(ScriptError::type_error(format!(
                "there is no field named {name}"
            )));
        };
        let parts = match scope.get(&field, "getArray")? {
            Value::Object(get_array) => {
                scope.call(&get_array, &Value::Object(field.clone()), &[])?
            }
            _ => Value::Undefined,
        };
        let parts = match parts {
            Value::Array(parts) if !parts.is_empty() => parts,
            _ => vec![Value::Object(field)],
        };
        for part in parts {
            let Value::Object(part) = part else { continue };
            let value = scope.get(&part, "value")?;
            let value = number_of(scope, &value)?.unwrap_or(0.0);
            total = Some(match total {
                Some(total) => combine(&function, total, value)?,
                None => value,
            });
            count += 1.0;
        }
    }
    let mut total = total.unwrap_or(0.0);
    if function == "AVG" && count > 0.0 {
        total /= count;
    }
    // Sums such as 0.1 + 0.2 show no digits that nobody typed.
    if total.abs() < 1e9 {
        total = (total * 1e6).round() / 1e6;
    }
    event.set_value(scope, &Value::Number(total))?;
    Ok(Value::Undefined)
}

// ----- Dates -----

fn failure(message: &'static str) -> ScriptError {
    ScriptError::range_error(message)
}

/// The local date of milliseconds since 1970, and the offset from UTC.
fn local(scope: &Scope<'_>, milliseconds: f64) -> Result<(DateTime, i32), ScriptError> {
    if !milliseconds.is_finite() {
        return Err(failure("the date is not valid"));
    }
    // Scripts hold dates within 8.64e15 milliseconds.
    let seconds = (milliseconds / 1000.0).floor() as i64;
    let offset = scope.host().utc_offset(seconds);
    Ok((
        DateTime::from_seconds(seconds.saturating_add(offset.into())),
        offset,
    ))
}

fn today(scope: &Scope<'_>) -> Result<DateTime, ScriptError> {
    let now = scope
        .host()
        .now()
        .clamp(-8_640_000_000_000_000, 8_640_000_000_000_000);
    Ok(local(scope, now as f64)?.0)
}

/// Makes a `Date` from a local date, or null.
fn date_value(scope: &mut Scope<'_>, date: Option<DateTime>) -> Result<Value, ScriptError> {
    let Some(date) = date else {
        return Ok(Value::Null);
    };
    let seconds = date.to_seconds();
    // The offset depends on UTC, which is not known yet. The second look corrects the first
    // near a change of the clock.
    let guess = seconds - i64::from(scope.host().utc_offset(seconds));
    let offset = i64::from(scope.host().utc_offset(guess));
    utc_value(scope, seconds - offset)
}

fn utc_value(scope: &mut Scope<'_>, seconds: i64) -> Result<Value, ScriptError> {
    Ok(scope.date(seconds as f64 * 1000.0)?.into())
}

/// `util.printd(cFormat, oDate, bXFAPicture)`
fn printd(scope: &mut Scope<'_>, args: &[Value]) -> Result<Value, ScriptError> {
    let milliseconds = match arg(args, 1) {
        Value::Object(date) => scope.date_value(date),
        _ => None,
    };
    let Some(milliseconds) = milliseconds else {
        return Err(ScriptError::type_error("util.printd needs a Date"));
    };
    let (date, offset) = local(scope, milliseconds)?;
    if let Value::Number(style) = arg(args, 0) {
        return match *style {
            0.0 => Ok(date::print_pdf(date, offset).into()),
            1.0 => {
                let utc = date.to_seconds() - i64::from(offset);
                Ok(date::print_pdf(DateTime::from_seconds(utc), 0).into())
            }
            2.0 => Ok(date::print("yyyy/mm/dd HH:MM:ss", date)
                .map_err(failure)?
                .into()),
            _ => Err(failure("the date style must be from 0 to 2")),
        };
    }
    let format = text_at(scope, args, 0)?;
    let print = if arg(args, 2).is_truthy() {
        date::print_picture
    } else {
        date::print
    };
    Ok(print(&format, date).map_err(failure)?.into())
}

/// `util.scand(cFormat, cDate)`
fn scand(scope: &mut Scope<'_>, args: &[Value]) -> Result<Value, ScriptError> {
    let text = text_at(scope, args, 1)?;
    let today = today(scope)?;
    let date = match arg(args, 0) {
        Value::Number(0.0 | 1.0) => {
            return match date::scan_pdf(&text, today) {
                Some((date, Some(offset))) => utc_value(scope, date.to_seconds() - offset),
                Some((date, None)) => date_value(scope, Some(date)),
                None => Ok(Value::Null),
            };
        }
        Value::Number(2.0) => date::scan("yyyy/mm/dd HH:MM:ss", &text, today),
        _ => date::scan(&text_at(scope, args, 0)?, &text, today),
    };
    date_value(scope, date)
}

/// `AFParseDateEx(cString, cOrder)`
fn parse_date(scope: &mut Scope<'_>, args: &[Value]) -> Result<Value, ScriptError> {
    let text = text_at(scope, args, 0)?;
    let format = text_at(scope, args, 1)?;
    let date = date::guess(&format, &text, today(scope)?);
    date_value(scope, date)
}

/// `AFDate_Format(pdf)`
fn date_format(scope: &mut Scope<'_>, args: &[Value]) -> Result<Value, ScriptError> {
    let format = date::date_format(number_at(scope, args, 0)?);
    show_date(scope, format.ok_or_else(|| failure("unknown date format"))?)
}

/// `AFTime_Format(ptf)`
fn time_format(scope: &mut Scope<'_>, args: &[Value]) -> Result<Value, ScriptError> {
    let format = date::time_format(number_at(scope, args, 0)?);
    show_date(scope, format.ok_or_else(|| failure("unknown time format"))?)
}

/// `AFDate_FormatEx(cFormat)` and `AFTime_FormatEx(cFormat)`
fn date_format_ex(scope: &mut Scope<'_>, args: &[Value]) -> Result<Value, ScriptError> {
    let format = text_at(scope, args, 0)?;
    show_date(scope, &format)
}

fn show_date(scope: &mut Scope<'_>, format: &str) -> Result<Value, ScriptError> {
    let event = Event::current(scope)?;
    let value = event.value(scope)?;
    let text = match date::guess(format, &value, today(scope)?) {
        Some(date) => date::print(format, date).map_err(failure)?,
        None => String::new(),
    };
    event.set_value(scope, &text.into())?;
    Ok(Value::Undefined)
}

/// `AFDate_Keystroke(pdf)`
fn date_keystroke(scope: &mut Scope<'_>, args: &[Value]) -> Result<Value, ScriptError> {
    let format = date::date_format(number_at(scope, args, 0)?);
    check_date(scope, format.ok_or_else(|| failure("unknown date format"))?)
}

/// `AFTime_Keystroke(ptf)`
fn time_keystroke(scope: &mut Scope<'_>, args: &[Value]) -> Result<Value, ScriptError> {
    let format = date::time_format(number_at(scope, args, 0)?);
    check_date(scope, format.ok_or_else(|| failure("unknown time format"))?)
}

/// `AFDate_KeystrokeEx(cFormat)`
fn date_keystroke_ex(scope: &mut Scope<'_>, args: &[Value]) -> Result<Value, ScriptError> {
    let format = text_at(scope, args, 0)?;
    check_date(scope, &format)
}

/// Checks a date when the user leaves the field. While they type, anything goes.
fn check_date(scope: &mut Scope<'_>, format: &str) -> Result<Value, ScriptError> {
    let event = Event::current(scope)?;
    if event.will_commit(scope)? {
        let value = event.value(scope)?;
        if !value.trim().is_empty() && date::guess(format, &value, today(scope)?).is_none() {
            let why = format!("The date or time must have the form {format}.");
            return event.refuse_loudly(scope, &why);
        }
    }
    Ok(Value::Undefined)
}

// ----- Special formats -----

fn special(scope: &mut Scope<'_>, args: &[Value]) -> Result<Special, ScriptError> {
    Special::from_number(number_at(scope, args, 0)?)
        .ok_or_else(|| failure("the special format must be from 0 to 3"))
}

/// `AFSpecial_Format(psf)`
fn special_format(scope: &mut Scope<'_>, args: &[Value]) -> Result<Value, ScriptError> {
    let event = Event::current(scope)?;
    let special = special(scope, args)?;
    let value = event.value(scope)?;
    if !value.is_empty() {
        event.set_value(scope, &special.format(&value).into())?;
    }
    Ok(Value::Undefined)
}

/// `AFSpecial_Keystroke(psf)`
fn special_keystroke(scope: &mut Scope<'_>, args: &[Value]) -> Result<Value, ScriptError> {
    let event = Event::current(scope)?;
    let special = special(scope, args)?;
    if event.will_commit(scope)? {
        let value = event.value(scope)?;
        if !value.is_empty() && !special.accepts(&value, Fill::Whole) {
            return event.refuse_loudly(scope, "The value does not have the form of this field.");
        }
    } else if !special.accepts(&event.change(scope)?.merged(), Fill::Part) {
        return event.refuse(scope);
    }
    Ok(Value::Undefined)
}

/// `AFSpecial_KeystrokeEx(cMask)`, where `9` is a digit, `A` a letter, `O` either, and `X` any.
fn special_keystroke_ex(scope: &mut Scope<'_>, args: &[Value]) -> Result<Value, ScriptError> {
    let event = Event::current(scope)?;
    let mask = text_at(scope, args, 0)?;
    if mask.is_empty() {
        return Ok(Value::Undefined);
    }
    if event.will_commit(scope)? {
        let value = event.value(scope)?;
        if !value.is_empty() && !mask::fits(&value, &mask, Fill::Whole) {
            let why = format!("The value must have the form {mask}.");
            return event.refuse_loudly(scope, &why);
        }
        return Ok(Value::Undefined);
    }
    let mut change = event.change(scope)?;
    if change.after.is_empty() {
        let typed = mask::add_literals(&mask, change.before.chars().count(), &change.typed);
        if typed != change.typed {
            scope.set(&event.0, "change", &typed.as_str().into())?;
            change.typed = typed;
        }
    }
    if !mask::fits(&change.merged(), &mask, Fill::Part) {
        return event.refuse(scope);
    }
    Ok(Value::Undefined)
}

/// `util.printx(cFormat, cSource)`
fn printx(scope: &mut Scope<'_>, args: &[Value]) -> Result<Value, ScriptError> {
    let format = text_at(scope, args, 0)?;
    let source = text_at(scope, args, 1)?;
    Ok(mask::printx(&format, &source).into())
}

/// `util.printf(cFormat, arguments)`
fn printf(scope: &mut Scope<'_>, args: &[Value]) -> Result<Value, ScriptError> {
    let format = text_at(scope, args, 0)?;
    let mut values = args.iter().skip(1);
    let mut out = String::new();
    for piece in printf::parse(&format).map_err(failure)? {
        let field = match piece {
            Piece::Text(text) => {
                out.push_str(&text);
                continue;
            }
            Piece::Field(field) => field,
        };
        let Some(value) = values.next() else {
            return Err(ScriptError::type_error(
                "util.printf has fewer values than its format",
            ));
        };
        let text = match (field.kind, value) {
            // Adobe's example shows 15 digits: 314.159265358979.
            (Kind::Text, Value::Number(number)) if number.is_finite() => {
                let rounded = format!("{number:.14e}").parse().unwrap_or(*number);
                field.text(&scope.to_text(&Value::Number(rounded))?)
            }
            (Kind::Text, value) => field.text(&scope.to_text(value)?),
            (_, value) => field.number(scope.to_number(value)?),
        };
        // One small format can repeat a large value.
        scope.charge(text.len())?;
        out.push_str(&text);
    }
    Ok(out.into())
}

// ----- Colours -----

fn color_value(color: Color) -> Value {
    let (space, parts) = color.parts();
    let parts = parts.iter().map(|&part| Value::Number(part));
    Value::Array(std::iter::once(Value::from(space)).chain(parts).collect())
}

fn read_color(scope: &mut Scope<'_>, value: &Value) -> Result<Color, ScriptError> {
    let Value::Array(items) = value else {
        return Ok(Color::new("", &[]));
    };
    let space = text_at(scope, items, 0)?;
    let parts: Vec<f64> = items
        .iter()
        .skip(1)
        .take(4)
        .map(|item| {
            scope
                .to_number(item)
                .map(|part| if part.is_nan() { 0.0 } else { part })
        })
        .collect::<Result<_, _>>()?;
    Ok(Color::new(&space, &parts))
}

/// `color.convert(colorArray, cColorspace)`
fn color_convert(scope: &mut Scope<'_>, args: &[Value]) -> Result<Value, ScriptError> {
    let color = read_color(scope, arg(args, 0))?;
    let space = text_at(scope, args, 1)?;
    Ok(color_value(color.convert(&space)))
}

/// `color.equal(colorArray1, colorArray2)`
fn color_equal(scope: &mut Scope<'_>, args: &[Value]) -> Result<Value, ScriptError> {
    let first = read_color(scope, arg(args, 0))?;
    let second = read_color(scope, arg(args, 1))?;
    Ok(first.is_same(second).into())
}

// ----- Effects, which the host decides -----

fn console(scope: &Scope<'_>, action: ConsoleAction<'_>) -> Result<Value, ScriptError> {
    scope.host().console(action)?;
    Ok(Value::Undefined)
}

/// `app.alert(cMsg, nIcon, nType, cTitle)`
fn alert(scope: &mut Scope<'_>, args: &[Value]) -> Result<Value, ScriptError> {
    let message = named(scope, args, 0, "cMsg")?;
    let message = text_of(scope, &message)?;
    let icon = named(scope, args, 1, "nIcon")?;
    let icon = match scope.to_number(&icon)? {
        1.0 => AlertIcon::Warning,
        2.0 => AlertIcon::Question,
        3.0 => AlertIcon::Status,
        _ => AlertIcon::Error,
    };
    let buttons = named(scope, args, 2, "nType")?;
    let buttons = match scope.to_number(&buttons)? {
        1.0 => AlertButtons::OkCancel,
        2.0 => AlertButtons::YesNo,
        3.0 => AlertButtons::YesNoCancel,
        _ => AlertButtons::Ok,
    };
    let title = named(scope, args, 3, "cTitle")?;
    let title = optional_text(scope, &title)?;
    let answer = scope.host().alert(&Alert {
        message,
        title,
        icon,
        buttons,
    })?;
    Ok(Value::from(match answer {
        AlertAnswer::Ok => 1,
        AlertAnswer::Cancel => 2,
        AlertAnswer::No => 3,
        AlertAnswer::Yes => 4,
    }))
}

fn optional_text(scope: &mut Scope<'_>, value: &Value) -> Result<Option<String>, ScriptError> {
    if value.is_nullish() {
        Ok(None)
    } else {
        scope.to_text(value).map(Some)
    }
}

/// `app.beep(nType)`
fn beep(scope: &mut Scope<'_>, args: &[Value]) -> Result<Value, ScriptError> {
    let sound = named(scope, args, 0, "nType")?;
    // Converting a float to an integer saturates.
    let sound = if sound.is_nullish() {
        4
    } else {
        scope.to_number(&sound)? as i32
    };
    scope.host().beep(sound)?;
    Ok(Value::Undefined)
}

/// `app.response(cQuestion, cTitle, cDefault, bPassword, cLabel)`
fn response(scope: &mut Scope<'_>, args: &[Value]) -> Result<Value, ScriptError> {
    let text = named(scope, args, 0, "cQuestion")?;
    let title = named(scope, args, 1, "cTitle")?;
    let default = named(scope, args, 2, "cDefault")?;
    let label = named(scope, args, 4, "cLabel")?;
    let question = Question {
        text: text_of(scope, &text)?,
        title: optional_text(scope, &title)?,
        default: text_of(scope, &default)?,
        is_password: named(scope, args, 3, "bPassword")?.is_truthy(),
        label: text_of(scope, &label)?,
    };
    Ok(scope.host().ask(&question)?.into())
}

/// `app.launchURL(cURL, bNewFrame)`
fn launch_url(scope: &mut Scope<'_>, args: &[Value]) -> Result<Value, ScriptError> {
    let url = named(scope, args, 0, "cURL")?;
    let url = text_of(scope, &url)?;
    scope.host().launch_url(&url)?;
    Ok(Value::Undefined)
}

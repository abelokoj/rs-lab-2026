//! Acrobat's functions, called as the scripts of a form call them.

use std::cell::RefCell;
use std::rc::Rc;

use rupdf_core::Limits;
use rupdf_js::{
    Alert, AlertAnswer, AlertButtons, AlertIcon, ConsoleAction, Question, RefusingHost, Runtime,
    ScriptError, ScriptHost, Value,
};

/// Stands at 2010-05-06 07:08:09 UTC, two hours west of it, and writes down every effect.
struct Desk(Rc<RefCell<Vec<String>>>);

impl ScriptHost for Desk {
    fn now(&self) -> i64 {
        1_273_129_689_000
    }

    fn utc_offset(&self, _: i64) -> i32 {
        -7200
    }

    fn alert(&self, alert: &Alert) -> Result<AlertAnswer, ScriptError> {
        self.0.borrow_mut().push(alert.message.clone());
        let is_question = alert.icon == AlertIcon::Question && alert.buttons == AlertButtons::YesNo;
        Ok(if is_question {
            AlertAnswer::Yes
        } else {
            AlertAnswer::Ok
        })
    }

    fn ask(&self, question: &Question) -> Result<Option<String>, ScriptError> {
        Ok((!question.is_password).then(|| question.default.clone()))
    }

    fn console(&self, action: ConsoleAction<'_>) -> Result<(), ScriptError> {
        self.0.borrow_mut().push(format!("{action:?}"));
        Ok(())
    }
}

struct Form {
    runtime: Runtime,
    effects: Rc<RefCell<Vec<String>>>,
}

impl Form {
    fn new() -> Self {
        let effects = Rc::new(RefCell::new(Vec::new()));
        let mut runtime =
            Runtime::new(&Limits::default(), Desk(effects.clone())).expect("create test runtime");
        runtime.install_acrobat().expect("install acrobat runtime");
        Self { runtime, effects }
    }

    #[track_caller]
    fn check(&mut self, source: &str, wanted: impl Into<Value>) {
        assert_eq!(
            self.runtime.evaluate("test", source),
            Ok(wanted.into()),
            "{source}"
        );
    }

    /// Formats a value and returns what the field shows.
    #[track_caller]
    fn shows(&mut self, call: &str, value: &str, wanted: &str) {
        let source = format!("event = {{value: '{value}', rc: true}}; {call}; event.value");
        self.check(&source, wanted);
    }

    /// Whether a complete value is accepted.
    #[track_caller]
    fn commits(&mut self, call: &str, value: &str, wanted: bool) {
        let source =
            format!("event = {{value: '{value}', willCommit: true, rc: true}}; {call}; event.rc");
        self.check(&source, wanted);
    }

    /// Whether a text typed at the end of a value is accepted.
    #[track_caller]
    fn types(&mut self, call: &str, value: &str, typed: &str, wanted: bool) {
        let end = value.len();
        let source = format!(
            "event = {{value: '{value}', change: '{typed}', selStart: {end}, selEnd: {end}, \
             willCommit: false, rc: true}}; {call}; event.rc"
        );
        self.check(&source, wanted);
    }
}

#[test]
fn formats_numbers() {
    let mut form = Form::new();
    form.shows(
        "AFNumber_Format(2, 0, 0, 0, '$', true)",
        "1234.5",
        "$1,234.50",
    );
    form.shows(
        "AFNumber_Format(2, 2, 0, 0, ' \\u20ac', false)",
        "-1234.5",
        "-1.234,50 \u{20ac}",
    );
    form.shows("AFNumber_Format(0, 1, 2, 0, '', true)", "-1234.5", "(1235)");
    form.shows("AFNumber_Format(2, 0, 0, 0, '', true)", "", "");
    form.shows("AFNumber_Format(2, 0, 0, 0, '', true)", "abc", "");
    form.shows("AFPercent_Format(1, 0)", "0.256", "25.6%");
    form.shows("AFPercent_Format(0, 0, true)", "0.25", "%25");
    form.check(
        "event = {value: -5, target: {textColor: color.black}}; \
         AFNumber_Format(0, 0, 1, 0, '', true); event.value + event.target.textColor",
        "5RGB,1,0,0",
    );
    form.check(
        "event.value = 5; AFNumber_Format(0, 0, 1, 0, '', true); String(event.target.textColor)",
        "G,0",
    );
}

#[test]
fn checks_numbers() {
    let mut form = Form::new();
    let call = "AFNumber_Keystroke(2, 0, 0, 0, '', true)";
    form.types(call, "12", ".", true);
    form.types(call, "12.", ".", false);
    form.types(call, "", "a", false);
    form.types("AFNumber_Keystroke(2, 2, 0, 0, '', true)", "12", ",", true);
    form.types("AFPercent_Keystroke(2, 0)", "1", "x", false);
    form.commits(call, "12.5", true);
    form.commits(call, "", true);
    assert!(form.effects.borrow().is_empty());
    form.commits(call, "-", false);
    assert_eq!(form.effects.borrow().len(), 1);
}

#[test]
fn formats_and_checks_dates() {
    let mut form = Form::new();
    for (index, value, wanted) in [
        (0, "3/14", "3/14"),
        (1, "Mar 14, 2024", "3/14/24"),
        (2, "Mar 14, 2024", "03/14/24"),
        (3, "3/24", "03/24"),
        (4, "14 mar", "14-Mar"),
        (5, "Mar 14, 2024", "14-Mar-24"),
        (6, "Mar 4, 2024", "04-Mar-24"),
        (7, "Mar 14, 2024", "24-03-14"),
        (8, "Mar-24", "Mar-24"),
        (9, "Mar 2024", "March-24"),
        (10, "3/14/2024", "Mar 14, 2024"),
        (11, "3/14/2024", "March 14, 2024"),
        (12, "3/14/24 2:30 pm", "3/14/24 2:30 pm"),
        (13, "3/14/24 2:30 pm", "3/14/24 14:30"),
    ] {
        form.shows(&format!("AFDate_Format({index})"), value, wanted);
    }
    form.shows("AFDate_FormatEx('dd.mm.yyyy')", "3/14/2024", "");
    form.shows("AFDate_FormatEx('dd.mm.yyyy')", "14/3/2024", "14.03.2024");
    form.shows("AFDate_FormatEx('mmmm d')", "2/9", "February 9");
    form.shows("AFTime_Format(0)", "2:30 pm", "14:30");
    form.shows("AFTime_Format(1)", "14:30", "2:30 pm");
    form.shows("AFTime_Format(2)", "2:30:15 PM", "14:30:15");
    form.shows("AFTime_Format(3)", "14:30:15", "2:30:15 pm");
    form.shows("AFTime_FormatEx('HH.MM')", "9:05", "09.05");
    form.commits("AFDate_KeystrokeEx('mm/dd/yyyy')", "02/29/2024", true);
    form.commits("AFDate_KeystrokeEx('mm/dd/yyyy')", "02/30/2024", false);
    form.commits("AFDate_Keystroke(2)", "2/3/04", true);
    form.commits("AFTime_Keystroke(0)", "24:00", false);
    form.types("AFDate_Keystroke(2)", "2/", "x", true);
    form.check("AFParseDateEx('14 Mar 2024', 'dd/mm/yyyy').getDate()", 14);
    form.check("AFParseDateEx('soon', 'dd/mm/yyyy')", Value::Null);
}

#[test]
fn formats_and_checks_special_values() {
    let mut form = Form::new();
    form.shows("AFSpecial_Format(0)", "94110", "94110");
    form.shows("AFSpecial_Format(1)", "941101234", "94110-1234");
    form.shows("AFSpecial_Format(2)", "4155551234", "(415) 555-1234");
    form.shows("AFSpecial_Format(3)", "123456789", "123-45-6789");
    form.types("AFSpecial_Keystroke(0)", "9411", "0", true);
    form.types("AFSpecial_Keystroke(0)", "94110", "1", false);
    form.commits("AFSpecial_Keystroke(3)", "123-45-678", false);
    form.types("AFSpecial_KeystrokeEx('AA-999')", "ab-1", "2", true);
    form.types("AFSpecial_KeystrokeEx('AA-999')", "ab", "c", false);
    form.commits("AFSpecial_KeystrokeEx('AA-999')", "ab-123", true);
    form.check(
        "event = {value: 'ab', change: '1', selStart: 2, selEnd: 2, rc: true}; \
         AFSpecial_KeystrokeEx('AA-999'); event.change",
        "-1",
    );
}

#[test]
fn validates_ranges() {
    let mut form = Form::new();
    form.commits("AFRange_Validate(true, 1, true, 5)", "5", true);
    form.commits("AFRange_Validate(true, 1, true, 5)", "6", false);
    form.commits("AFRange_Validate(true, 1, false, 5)", "0", false);
    form.commits("AFRange_Validate(false, 1, true, 5)", "", true);
    assert_eq!(
        *form.effects.borrow(),
        [
            "The value must be from 1 to 5.",
            "The value must be at least 1."
        ]
    );
}

#[test]
fn calculates() {
    let mut form = Form::new();
    form.check(
        "var values = {a: '0.1', b: 0.2, c: '', p: null}; \
         function getField(name) { \
           if (!(name in values)) return null; \
           if (name === 'p') return {getArray: () => [getField('a'), getField('b')]}; \
           return {value: values[name]}; \
         } \
         function calculate(name, fields) { \
           event = {}; AFSimple_Calculate(name, fields); return event.value; \
         } \
         calculate('SUM', ['a', 'b', 'c'])",
        0.3,
    );
    form.check("calculate('AVG', 'a, b')", 0.15);
    form.check("calculate('PRD', 'a, b')", 0.02);
    form.check("calculate('MIN', 'a, b')", 0.1);
    form.check("calculate('MAX', 'a, b, c')", 0.2);
    form.check("calculate('SUM', 'p')", 0.3);
    form.check("calculate('SUM', '')", 0);
    form.check("AFSimple('AVG', 1, 2)", 1.5);
    form.check("AFMakeArrayFromList('a, b').length", 2);
    assert!(
        form.runtime
            .evaluate("test", "calculate('SUM', 'none')")
            .is_err()
    );
    assert!(
        form.runtime
            .evaluate("test", "calculate('MODE', '')")
            .is_err()
    );
}

#[test]
fn makes_numbers_and_merges_changes() {
    let mut form = Form::new();
    form.check("AFMakeNumber('1,234.5')", 1234.5);
    form.check("AFMakeNumber('12,5')", 12.5);
    form.check("AFMakeNumber('x')", Value::Null);
    form.check("AFExtractNums('(415) 555-12').join()", "415,555,12");
    form.check("AFExtractNums('x')", Value::Null);
    form.check(
        "AFMergeChange({value: 'abcd', change: 'X', selStart: 1, selEnd: 3, willCommit: false})",
        "aXd",
    );
    form.check(
        "AFMergeChange({value: 'abcd', change: 'X', willCommit: true})",
        "abcd",
    );
    assert!(
        form.runtime
            .evaluate("test", "AFNumber_Format(2, 0, 0, 0, '', true)")
            .is_err()
    );
}

#[test]
fn prints() {
    let mut form = Form::new();
    form.check(
        "util.printf('Decimal format: %d', Math.PI * 100)",
        "Decimal format: 314",
    );
    form.check(
        "util.printf('Hex format: %x', Math.PI * 100)",
        "Hex format: 13A",
    );
    form.check(
        "util.printf('Float format: %.2f', Math.PI * 100)",
        "Float format: 314.16",
    );
    form.check(
        "util.printf('String format: %s', Math.PI * 100)",
        "String format: 314.159265358979",
    );
    form.check("util.printf('%s and %,0.1f', 'a', 1234)", "a and 1,234.0");
    assert!(form.runtime.evaluate("test", "util.printf('%d')").is_err());
    form.check(
        "util.printx('9 (999) 999-9999', 'aaa14159697489zzz')",
        "1 (415) 969-7489",
    );
}

#[test]
fn prints_and_scans_dates() {
    let mut form = Form::new();
    form.check(
        "util.printd('mmmm dd, yyyy', new Date(2024, 2, 5))",
        "March 05, 2024",
    );
    form.check(
        "util.printd('yyyy-mm-dd HH:MM:ss', new Date())",
        "2010-05-06 05:08:09",
    );
    form.check("util.printd(0, new Date())", "D:20100506050809-02'00'");
    form.check("util.printd(1, new Date())", "D:20100506070809+00'00'");
    form.check("util.printd(2, new Date())", "2010/05/06 05:08:09");
    form.check(
        "util.printd(\"EEE, 'the' D 'of' MMMM, YYYY\", new Date(2004, 6, 13), true)",
        "Tue, the 13 of July, 2004",
    );
    form.check(
        "util.printd('yyyy mmm dd', util.scand('mm/dd/yyyy', '03/05/2024'))",
        "2024 Mar 05",
    );
    form.check("util.scand('mm/dd/yyyy', '13/45/2024')", Value::Null);
    form.check(
        "util.scand(0, util.printd(0, new Date(5000))).getTime()",
        5000,
    );
    form.check(
        "util.scand(2, util.printd(2, new Date(5000))).getTime()",
        5000,
    );
    assert!(
        form.runtime
            .evaluate("test", "util.printd('d', 'today')")
            .is_err()
    );
    assert!(
        form.runtime
            .evaluate("test", "util.printd('d', new Date(NaN))")
            .is_err()
    );
}

#[test]
fn converts_colors() {
    let mut form = Form::new();
    form.check(
        "color.convert(['RGB', 1, 0, 0], 'CMYK').join()",
        "CMYK,0,1,1,0",
    );
    form.check("color.equal(['RGB', 1, 1, 0], ['CMYK', 0, 0, 1, 0])", true);
    form.check("color.equal(color.red, color.blue)", false);
    form.check(
        "[color.transparent, color.ltGray, color.cyan].join(';')",
        "T;G,0.75;CMYK,1,0,0,0",
    );
}

#[test]
fn effects_go_through_the_host() {
    let mut form = Form::new();
    form.check("app.alert({cMsg: 'Close?', nIcon: 2, nType: 2})", 4);
    form.check("app.alert('Error!')", 1);
    form.check(
        "app.response({cQuestion: 'How?', cDefault: 'Fine'})",
        "Fine",
    );
    form.check("app.response('How?', 'Title', 'Fine', true)", Value::Null);
    form.check("console.show(); console.println('a' + 1)", Value::Undefined);
    assert_eq!(
        *form.effects.borrow(),
        ["Close?", "Error!", "Show", "Print(\"a1\")"]
    );
    assert!(
        form.runtime
            .evaluate("test", "app.launchURL('http://example.com/')")
            .is_err()
    );
}

#[test]
fn a_host_refuses_by_default() {
    let mut runtime = Runtime::new(&Limits::default(), RefusingHost).unwrap();
    runtime.install_acrobat().unwrap();
    for call in [
        "app.alert('x')",
        "app.response('x')",
        "app.beep()",
        "app.launchURL('x')",
        "app.setTimeOut('x', 1)",
        "console.println('x')",
    ] {
        let result = runtime.evaluate("test", call);
        assert!(
            matches!(&result, Err(ScriptError::Thrown { name, .. }) if name == "NotAllowedError"),
            "{call}: {result:?}"
        );
    }
    // A value is still refused where no message can be shown.
    assert_eq!(
        runtime.evaluate(
            "test",
            "event = {value: 'x', willCommit: true, rc: true}; \
             AFNumber_Keystroke(0, 0, 0, 0, '', true); event.rc"
        ),
        Ok(Value::Bool(false))
    );
}

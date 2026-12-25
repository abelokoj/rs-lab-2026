//! The language that scripts see, where `RuPDF` replaces parts of the engine's.

use rupdf_core::Limits;
use rupdf_js::{RefusingHost, Runtime, ScriptError, Value};

fn run(source: &str) -> Result<Value, ScriptError> {
    Runtime::new(&Limits::default(), RefusingHost)?.evaluate("test", source)
}

/// Runs several scripts in one runtime, and compares each result as text.
#[track_caller]
fn check(cases: &[(&str, &str)]) {
    let mut runtime = Runtime::new(&Limits::default(), RefusingHost).expect("create test runtime");
    for (source, wanted) in cases {
        let result = runtime.evaluate("test", &format!("String({source})"));
        assert_eq!(result, Ok(Value::from(*wanted)), "{source}");
    }
}

#[test]
fn returns_each_kind_of_value() {
    assert_eq!(run("undefined"), Ok(Value::Undefined));
    assert_eq!(run("null"), Ok(Value::Null));
    assert_eq!(run("1 < 2"), Ok(Value::Bool(true)));
    assert_eq!(run("1 / 4"), Ok(Value::Number(0.25)));
    assert_eq!(
        run("'\u{e9}' + '\u{1F600}'"),
        Ok(Value::from("\u{e9}\u{1F600}"))
    );
    assert_eq!(
        run("[1, ['a'], null]"),
        Ok(Value::Array(vec![
            1.into(),
            Value::Array(vec!["a".into()]),
            Value::Null
        ]))
    );
    assert!(matches!(run("({})"), Ok(Value::Object(_))));
    assert!(matches!(
        run("Symbol('a')"),
        Err(ScriptError::Thrown { .. })
    ));
}

#[test]
fn adds_as_the_language_does() {
    check(&[
        ("1 + 2 + 'a' + 1 + 2", "3a12"),
        ("'a' + null + undefined + true", "anullundefinedtrue"),
        ("[1, 2] + {}", "1,2[object Object]"),
        (
            "(() => { let s = 'a'; s += 1; s += 'b'; return s; })()",
            "a1b",
        ),
        (
            "(() => { let o = {a: {b: 1}}; o.a.b += 2; o['a']['b'] += '!'; return o.a.b; })()",
            "3!",
        ),
        (
            "(() => { let n = 0; let f = () => { n++; return [5]; }; f()[0] += 1; return n; })()",
            "1",
        ),
        ("`a${1 + 1}b${'c'}`", "a2bc"),
        ("String.raw`a\\n${1}`", "a\\n1"),
    ]);
}

#[test]
fn has_its_own_array_methods() {
    check(&[
        ("[3, 1, 2].sort()", "1,2,3"),
        ("[10, 9, 1].sort()", "1,10,9"),
        ("[10, 9, 1].sort((a, b) => a - b)", "1,9,10"),
        ("[3, undefined, 1].sort().length", "3"),
        ("[1, 2, 3].map(x => x * 2)", "2,4,6"),
        ("[1, 2, 3, 4].filter(x => x % 2)", "1,3"),
        ("[1, 2, 3].reduce((a, b) => a + b)", "6"),
        ("[1, 2, 3].reduceRight((a, b) => a + '-' + b)", "3-2-1"),
        ("[1, 2, 3].find(x => x > 1)", "2"),
        ("[1, 2, 3].findLastIndex(x => x < 3)", "1"),
        ("[1, [2, [3]]].flat().length", "3"),
        ("[1, 2].flatMap(x => [x, x])", "1,1,2,2"),
        ("[1].concat(2, [3, 4])", "1,2,3,4"),
        ("[1, 2, 3, 4].slice(-2)", "3,4"),
        ("[1, 2, 3].join('')", "123"),
        ("[1, 2, 3].indexOf(3)", "2"),
        ("[1, 2, 3].splice(1, 1)", "2"),
        ("[1, 2, 3].with(0, 9)", "9,2,3"),
        ("[2, 1].toSorted()", "1,2"),
        ("[1, 2].toReversed()", "2,1"),
        ("Array.from('abc', c => c + c)", "aa,bb,cc"),
        ("Array.from({length: 2, 0: 'x', 1: 'y'})", "x,y"),
        ("Array.of(7, 8)", "7,8"),
        (
            "[1, 2, 3].includes(2) && [1].some(x => x) && [1].every(x => x)",
            "true",
        ),
        ("Math.max(...[1, 5, 3], ...new Set([9]))", "9"),
        ("[...new Map([[1, 2]])][0]", "1,2"),
    ]);
}

#[test]
fn has_its_own_text_methods() {
    check(&[
        ("'a-b-c'.replace('-', '+')", "a+b-c"),
        ("'a-b-c'.replaceAll('-', '+')", "a+b+c"),
        ("'a1b22'.replace(/\\d+/g, m => '<' + m + '>')", "a<1>b<22>"),
        (
            "'John Smith'.replace(/(\\w+)\\s(\\w+)/, '$2, $1')",
            "Smith, John",
        ),
        ("'abc'.replace('b', \"[$`$&$'$$]\")", "a[abc$]c"),
        (
            "'2024-05'.replace(/(?<y>\\d+)-(?<m>\\d+)/, '$<m>/$<y>')",
            "05/2024",
        ),
        ("'a,b,,c'.split(',').length", "4"),
        ("'a1b2c'.split(/\\d/)", "a,b,c"),
        ("'abc'.split('').length", "3"),
        ("'a1b2'.match(/\\d/g)", "1,2"),
        ("'a1b2'.match(/([a-z])(\\d)/).index", "0"),
        ("[...'a1b2'.matchAll(/\\d/g)].length", "2"),
        ("'xay'.search(/a/)", "1"),
        (
            "(() => { let r = /a/g; r.test('aa'); return r.lastIndex; })()",
            "1",
        ),
        ("/a(b)?/.exec('ac')[1]", "undefined"),
        ("new RegExp('a+', 'g')", "/a+/g"),
        (
            "' x '.trim() + 'ab'.toUpperCase() + 'ab'.repeat(2)",
            "xABabab",
        ),
        (
            "'5'.padStart(3, '0') + 'abc'.slice(-2) + 'abc'.at(-1)",
            "005bcc",
        ),
        ("'a'.concat(1, 2)", "a12"),
        ("[...'a\u{1F600}'].length", "2"),
    ]);
}

#[test]
fn has_its_own_json() {
    check(&[
        (
            "JSON.stringify({a: [1, 'x', null, undefined], b: undefined, c: {d: true}})",
            r#"{"a":[1,"x",null,null],"c":{"d":true}}"#,
        ),
        ("JSON.stringify('a\"\\n\\u0001')", r#""a\"\n\u0001""#),
        ("JSON.stringify([1], null, 2)", "[\n  1\n]"),
        ("JSON.stringify({a: 1, b: 2}, ['b'])", r#"{"b":2}"#),
        (
            "JSON.stringify({a: 1}, (k, v) => k === 'a' ? v + 1 : v)",
            r#"{"a":2}"#,
        ),
        (
            "JSON.stringify(new Date(0))",
            r#""1970-01-01T00:00:00.000Z""#,
        ),
        (
            "JSON.stringify([]) + JSON.stringify({}) + JSON.stringify(NaN)",
            "[]{}null",
        ),
        ("JSON.parse('{\"a\": [1, 2]}').a[1]", "2"),
        (
            "JSON.parse('[1, 2]', (k, v) => k === '' ? v : v * 10)",
            "10,20",
        ),
    ]);
    assert!(run("let a = []; a.push(a); JSON.stringify(a)").is_err());
    assert!(run("JSON.parse('{')").is_err());
}

#[test]
fn keeps_classes_functions_and_errors() {
    check(&[
        (
            "(() => { class A { x = 1; get y() { return this.x + 1; } } return new A().y; })()",
            "2",
        ),
        (
            "(() => { class A extends Map {} return new A([[1, 2]]).get(1); })()",
            "2",
        ),
        ("(function () { return this.a; }).call({a: 1})", "1"),
        (
            "(function (a, b) { return a + b; }).apply(null, [1, 2])",
            "3",
        ),
        ("(function (a, b) { return a + b; }).bind(null, 1)(2)", "3"),
        (
            "(function f() {}).toString()",
            "function f() { [native code] }",
        ),
        ("new TypeError('x')", "TypeError: x"),
        ("eval('1 + 1')", "2"),
        ("(() => { let x = 5; return eval('x + 1'); })()", "6"),
        ("Object.entries({a: 1})", "a,1"),
        ("Object.fromEntries([['a', 1]]).a", "1"),
        ("new Date(2020, 0, 2).getTime()", "1577923200000"),
        (
            "Symbol('a').toString() + typeof Symbol.iterator",
            "Symbol(a)symbol",
        ),
    ]);
}

#[test]
fn removes_what_it_does_not_check() {
    check(&[
        (
            "typeof Promise + typeof Proxy + typeof ArrayBuffer",
            "undefinedundefinedundefined",
        ),
        (
            "typeof setTimeout + typeof require + typeof fetch",
            "undefinedundefinedundefined",
        ),
        ("Object.keys(globalThis)", ""),
    ]);
    for source in [
        "Function('return 1')()",
        "(0, eval)('1')",
        "new Function('a', 'return a')",
    ] {
        assert!(run(source).is_err(), "{source}");
    }
}

#[test]
fn tells_where_an_error_is() {
    assert_eq!(
        run("let a = 1;\n  let b = );"),
        Err(ScriptError::Syntax {
            script: "test".to_owned(),
            line: 2,
            column: 11,
            message: "unexpected ')'".to_owned(),
        })
    );
    let Err(ScriptError::Thrown { name, line, .. }) = run("\n\nmissing()") else {
        panic!("a missing name must fail");
    };
    assert_eq!((name.as_str(), line), ("ReferenceError", Some(3)));
    assert_eq!(
        run("throw new RangeError('big')"),
        Err(ScriptError::range_error("big"))
    );
    assert_eq!(run("throw 5"), Err(ScriptError::thrown("", "5")));
}

#[test]
fn repeats_its_results() {
    let source = "[Math.random(), Date.now(), new Date().getTimezoneOffset()].join()";
    assert_eq!(run(source), run(source));
}

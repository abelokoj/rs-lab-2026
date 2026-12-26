//! ECMAScript 5.1 conformance test suite for `rupdf-js`.

use rupdf_core::Limits;
use rupdf_js::{RefusingHost, Runtime, ScriptError, Value};

/// Runs test work on a thread with a 16 MiB stack so debug builds never hit native stack limits.
fn with_runtime<F>(f: F)
where
    F: FnOnce(&mut Runtime) + Send + 'static,
{
    std::thread::Builder::new()
        .stack_size(16 * 1024 * 1024)
        .spawn(move || {
            let mut runtime =
                Runtime::new(&Limits::default(), RefusingHost).expect("create JS runtime");
            f(&mut runtime);
        })
        .expect("spawn JS conformance thread")
        .join()
        .expect("JS conformance thread panicked");
}

#[track_caller]
fn check_str(rt: &mut Runtime, cases: &[(&str, &str)]) {
    for &(expr, expected) in cases {
        let script = format!("String({expr})");
        let got = rt.evaluate("es5", &script);
        assert_eq!(got, Ok(Value::from(expected)), "expr: {expr}");
    }
}

#[track_caller]
fn check_true(rt: &mut Runtime, exprs: &[&str]) {
    for &expr in exprs {
        let got = rt.evaluate("es5", expr);
        assert_eq!(got, Ok(Value::Bool(true)), "expected true for: {expr}");
    }
}

#[track_caller]
fn check_throws(rt: &mut Runtime, cases: &[(&str, &str)]) {
    for &(source, expected_name) in cases {
        let got = rt.evaluate("es5", source);
        match got {
            Err(ScriptError::Thrown { ref name, .. }) if name == expected_name => {}
            Err(ScriptError::Syntax { .. }) if expected_name == "SyntaxError" => {}
            other => panic!("expected {expected_name} for `{source}`, got {other:?}"),
        }
    }
}

#[test]
fn lexical_grammar_and_asi() {
    with_runtime(|rt| {
        check_str(
            rt,
            &[
                // Numeric literals: hex, decimal, exponent, leading dot.
                ("0xff", "255"),
                ("0X10", "16"),
                ("1e3", "1000"),
                ("2.5E-1", "0.25"),
                (".5 + .25", "0.75"),
                // String escapes and line continuations.
                ("'\\x41\\u0042\\n\\t'.length", "4"),
                ("'a\\\nb'", "ab"),
                ("'\\\"\\\\\\''", "\"\\'"),
                // Comments.
                ("1 /* block comment */ + 2 // line comment\n", "3"),
                // Direct Unicode, '$', and '_' in identifier names.
                (
                    "(function(){ var \u{03B1}_$1 = 7; return \u{03B1}_$1; })()",
                    "7",
                ),
                // ASI after return.
                ("(function(){ return\n 42 })()", "undefined"),
                // ASI with prefix ++ on new line.
                (
                    "(function(){ var a = 1, b = 2; a\n++b; return a + ',' + b; })()",
                    "1,3",
                ),
                // ASI before closing brace.
                ("(function(){ var x = 10\n return x })()", "10"),
                // ASI after break / continue with label or bare.
                (
                    "(function(){ var s = 0; for (var i = 0; i < 5; i++) { if (i === 3) break\n s += i } return s })()",
                    "3",
                ),
            ],
        );
        // Backslash escapes inside identifier names are rejected by the metering guard.
        check_throws(
            rt,
            &[(
                "(function(){ var \\u0061 = 7; return a; })()",
                "SyntaxError",
            )],
        );
    });
}

#[test]
fn typeof_and_type_conversions() {
    with_runtime(|rt| {
        check_str(
            rt,
            &[
                // typeof on every ES5 type and undeclared identifier.
                ("typeof undefined", "undefined"),
                ("typeof null", "object"),
                ("typeof true", "boolean"),
                ("typeof 42", "number"),
                ("typeof NaN", "number"),
                ("typeof 'hi'", "string"),
                ("typeof {}", "object"),
                ("typeof []", "object"),
                ("typeof function(){}", "function"),
                ("typeof undeclaredIdentifierXyz", "undefined"),
                // ToNumber / Number / parseInt / parseFloat.
                ("Number('')", "0"),
                ("Number('   \\t\\n  ')", "0"),
                ("Number(' 42 ')", "42"),
                ("Number('0x10')", "16"),
                (
                    "Number(true) + ',' + Number(false) + ',' + Number(null)",
                    "1,0,0",
                ),
                ("Number(undefined)", "NaN"),
                ("Number('12px')", "NaN"),
                ("parseInt('0x1f', 16)", "31"),
                ("parseInt('101', 2)", "5"),
                ("parseInt('  -42abc', 10)", "-42"),
                ("parseFloat('  3.14rem')", "3.14"),
                (
                    "isNaN(NaN) + ',' + isNaN('abc') + ',' + isNaN('12')",
                    "true,true,false",
                ),
                (
                    "isFinite(1) + ',' + isFinite(Infinity) + ',' + isFinite(NaN)",
                    "true,false,false",
                ),
                // Negative zero detection.
                ("1 / (-0)", "-Infinity"),
                ("1 / (+0)", "Infinity"),
                // ToPrimitive via valueOf / toString.
                ("+{ valueOf: function() { return 17; } }", "17"),
                (
                    "'' + { toString: function() { return 'ok'; }, valueOf: function() { return 9; } }",
                    "9",
                ),
                (
                    "String({ toString: function() { return 'ok'; }, valueOf: function() { return 9; } })",
                    "ok",
                ),
                (
                    "+{ valueOf: function() { return {}; }, toString: function() { return '23'; } }",
                    "23",
                ),
                (
                    "Boolean('') + ',' + Boolean('0') + ',' + Boolean(0) + ',' + Boolean({})",
                    "false,true,false,true",
                ),
            ],
        );
    });
}

#[test]
fn operators_arithmetic_bitwise_relational_and_equality() {
    with_runtime(|rt| {
        check_str(
            rt,
            &[
                // Arithmetic and string concatenation.
                ("7 % 4", "3"),
                ("-7 % 4", "-3"),
                ("1 / 0", "Infinity"),
                ("-1 / 0", "-Infinity"),
                ("0 / 0", "NaN"),
                ("'5' - 2", "3"),
                ("'5' + 2", "52"),
                // Bitwise 32-bit signed and unsigned shifts.
                ("(-1) >>> 0", "4294967295"),
                ("(-8) >> 2", "-2"),
                ("(-8) >>> 2", "1073741822"),
                ("1 << 31", "-2147483648"),
                ("~0", "-1"),
                ("0xF0 & 0x3C", "48"),
                ("0xF0 | 0x0F", "255"),
                ("0xFF ^ 0x0F", "240"),
                // Abstract equality (==) and strict equality (===).
                ("null == undefined", "true"),
                ("null === undefined", "false"),
                ("null == 0", "false"),
                ("'' == 0", "true"),
                ("'0' == false", "true"),
                ("[] == false", "true"),
                ("[] == ![]", "true"),
                ("[1] == 1", "true"),
                ("NaN == NaN", "false"),
                ("NaN === NaN", "false"),
                ("NaN !== NaN", "true"),
                ("-0 === +0", "true"),
                // Relational operators.
                ("'2' > '12'", "true"),
                ("'2' > 12", "false"),
                ("NaN < 1 || NaN >= 1", "false"),
                ("null >= 0 && !(null > 0) && !(null == 0)", "true"),
                // in, instanceof, void, delete.
                ("'a' in { a: undefined }", "true"),
                ("'toString' in {}", "true"),
                ("[] instanceof Array && [] instanceof Object", "true"),
                ("typeof void 0", "undefined"),
                (
                    "(function(){ var o = { a: 1 }; return delete o.a && !('a' in o); })()",
                    "true",
                ),
            ],
        );
    });
}

#[test]
fn closures_hoisting_and_arguments() {
    with_runtime(|rt| {
        check_str(
            rt,
            &[
                // var hoisting inside function scope.
                (
                    "(function(){ var before = typeof x; var x = 1; return before + ':' + x; })()",
                    "undefined:1",
                ),
                // Function declaration hoisting.
                (
                    "(function(){ return add(2, 3); function add(a, b) { return a + b; } })()",
                    "5",
                ),
                // Closure capturing loop index via IIFE.
                (
                    "(function(){ var fns = []; for (var i = 0; i < 4; i++) { fns.push((function(k){ return function(){ return k * k; }; })(i)); } return fns.map(function(f){ return f(); }).join(','); })()",
                    "0,1,4,9",
                ),
                // arguments object length and indexing.
                (
                    "(function(){ var s = 0; for (var i = 0; i < arguments.length; i++) s += arguments[i]; return s; })(1, 2, 3, 4)",
                    "10",
                ),
                // Sloppy mode parameter/arguments aliasing.
                ("(function(a){ arguments[0] = 99; return a; })(1)", "99"),
                // Strict mode decouples arguments from parameters.
                (
                    "(function(a){ 'use strict'; arguments[0] = 99; return a; })(1)",
                    "1",
                ),
                // Function expression name is scoped to function body only.
                (
                    "(function(){ var f = function fact(n){ return n <= 1 ? 1 : n * fact(n - 1); }; return f(5) + ':' + typeof fact; })()",
                    "120:undefined",
                ),
                // Method receiver binding vs constructor binding.
                (
                    "(function(){ function Box(v){ this.v = v; } Box.prototype.get = function(){ return this.v; }; return new Box(42).get(); })()",
                    "42",
                ),
            ],
        );
    });
}

#[test]
fn prototype_chains_and_object_es5_api() {
    with_runtime(|rt| {
        check_true(
            rt,
            &[
                // Object.create with null prototype.
                "Object.getPrototypeOf(Object.create(null)) === null",
                "typeof Object.create(null).toString === 'undefined'",
                // Prototype inheritance and shadowing.
                "(function(){ var p = { a: 1, b: 2 }; var c = Object.create(p); c.b = 20; return c.a === 1 && c.b === 20 && !c.hasOwnProperty('a') && c.hasOwnProperty('b') && p.isPrototypeOf(c) && Object.getPrototypeOf(c) === p; })()",
                // Object.create with property descriptors.
                "(function(){ var o = Object.create({}, { x: { value: 10, enumerable: true, writable: false, configurable: false } }); return o.x === 10 && Object.keys(o).join(',') === 'x'; })()",
                // Object.defineProperty data descriptor + getOwnPropertyDescriptor.
                "(function(){ var o = {}; Object.defineProperty(o, 'hidden', { value: 7, enumerable: false, writable: true, configurable: true }); var d = Object.getOwnPropertyDescriptor(o, 'hidden'); return o.hidden === 7 && d.value === 7 && d.enumerable === false && d.writable === true && d.configurable === true && !o.propertyIsEnumerable('hidden'); })()",
                // Object.defineProperty accessor getter/setter.
                "(function(){ var o = { _n: 1 }; Object.defineProperty(o, 'n', { get: function(){ return this._n * 2; }, set: function(v){ this._n = v; }, enumerable: true }); o.n = 5; return o.n === 10 && o._n === 5; })()",
                // Object.defineProperties, Object.keys vs Object.getOwnPropertyNames.
                "(function(){ var o = {}; Object.defineProperties(o, { a: { value: 1, enumerable: true }, b: { value: 2, enumerable: false } }); return Object.keys(o).join(',') === 'a' && Object.getOwnPropertyNames(o).sort().join(',') === 'a,b'; })()",
                // preventExtensions / isExtensible.
                "(function(){ var o = { a: 1 }; var before = Object.isExtensible(o); Object.preventExtensions(o); return before === true && Object.isExtensible(o) === false; })()",
                // seal / isSealed.
                "(function(){ var o = { a: 1 }; Object.seal(o); o.a = 2; return Object.isSealed(o) && !Object.isExtensible(o) && o.a === 2 && Object.getOwnPropertyDescriptor(o, 'a').configurable === false; })()",
                // freeze / isFrozen.
                "(function(){ var o = { a: 1 }; Object.freeze(o); return Object.isFrozen(o) && Object.isSealed(o) && !Object.isExtensible(o) && Object.getOwnPropertyDescriptor(o, 'a').writable === false; })()",
            ],
        );
    });
}

#[test]
fn array_es5_methods() {
    with_runtime(|rt| {
        check_str(
            rt,
            &[
                (
                    "Array.isArray([]) + ',' + Array.isArray({}) + ',' + Array.isArray('a')",
                    "true,false,false",
                ),
                (
                    "(function(){ return Array.isArray(arguments); })(1, 2)",
                    "false",
                ),
                ("[10, 20, 30, 20].indexOf(20)", "1"),
                ("[10, 20, 30, 20].indexOf(20, 2)", "3"),
                ("[10, 20, 30, 20].indexOf(20, -2)", "3"),
                ("[10, 20, 30, 20].indexOf('20')", "-1"),
                ("[10, 20, 30, 20].lastIndexOf(20)", "3"),
                ("[10, 20, 30, 20].lastIndexOf(20, 2)", "1"),
                (
                    "[2, 4, 6].every(function(x){ return x % 2 === 0; })",
                    "true",
                ),
                (
                    "[2, 3, 6].every(function(x){ return x % 2 === 0; })",
                    "false",
                ),
                ("[].every(function(){ return false; })", "true"),
                ("[1, 3, 4].some(function(x){ return x % 2 === 0; })", "true"),
                ("[].some(function(){ return true; })", "false"),
                (
                    "(function(){ var out = []; [1, 2, 3].forEach(function(v, i){ out.push(this.p + i + ':' + v); }, { p: 'k' }); return out.join('|'); })()",
                    "k0:1|k1:2|k2:3",
                ),
                (
                    "[1, 2, 3].map(function(x){ return x + this.d; }, { d: 10 }).join(',')",
                    "11,12,13",
                ),
                (
                    "[1, 2, 3, 4, 5].filter(function(x){ return x > 2; }).join(',')",
                    "3,4,5",
                ),
                ("[1, 2, 3, 4].reduce(function(a, b){ return a + b; })", "10"),
                (
                    "[1, 2, 3, 4].reduce(function(a, b){ return a + b; }, 100)",
                    "110",
                ),
                (
                    "['a', 'b', 'c'].reduceRight(function(a, b){ return a + b; })",
                    "cba",
                ),
                (
                    "['a', 'b', 'c'].reduceRight(function(a, b){ return a + b; }, '!')",
                    "!cba",
                ),
                ("[1, 2, 3, 4, 5].slice(1, 4).join(',')", "2,3,4"),
                ("[1, 2, 3, 4, 5].slice(-3, -1).join(',')", "3,4"),
                (
                    "(function(){ var a = [1, 2, 3, 4]; var r = a.splice(1, 2, 9, 8); return r.join(',') + ';' + a.join(','); })()",
                    "2,3;1,9,8,4",
                ),
                ("[10, 2, 1, 20].sort().join(',')", "1,10,2,20"),
                (
                    "[10, 2, 1, 20].sort(function(a, b){ return a - b; }).join(',')",
                    "1,2,10,20",
                ),
                ("[1, 2].concat([3, 4], 5).join(',')", "1,2,3,4,5"),
                ("[1, null, undefined, 2].join('-')", "1---2"),
                (
                    "(function(){ var a = [1, 2]; a.push(3); var p = a.pop(); a.unshift(0); var s = a.shift(); a.reverse(); return p + ':' + s + ':' + a.join(','); })()",
                    "3:0:2,1",
                ),
            ],
        );
        check_throws(
            rt,
            &[
                ("[].reduce(function(a, b){ return a + b; })", "TypeError"),
                (
                    "[].reduceRight(function(a, b){ return a + b; })",
                    "TypeError",
                ),
            ],
        );
    });
}

#[test]
fn string_es5_methods() {
    with_runtime(|rt| {
        check_str(
            rt,
            &[
                ("'  \\t\\n hello \\r\\n '.trim()", "hello"),
                ("'\\uFEFF\\u00A0abc\\u00A0'.trim()", "abc"),
                ("'abcdef'.slice(1, 4)", "bcd"),
                ("'abcdef'.slice(-3)", "def"),
                ("'abcdef'.slice(4, 1)", ""),
                ("'abcdef'.substring(1, 4)", "bcd"),
                ("'abcdef'.substring(4, 1)", "bcd"),
                ("'abcdef'.substring(-5, 2)", "ab"),
                ("'a,b,c,d'.split(',', 2).join('|')", "a|b"),
                ("'a,b,c'.split(',', 0).length", "0"),
                ("'a1b2c'.split(/(\\d)/).join('|')", "a|1|b|2|c"),
                ("'foo bar foo'.replace('foo', 'baz')", "baz bar foo"),
                ("'foo bar foo'.replace(/foo/g, 'baz')", "baz bar baz"),
                ("'abc'.replace(/b/, \"[$`|$&|$'|$$]\")", "a[a|b|c|$]c"),
                (
                    "'ab12cd34'.replace(/([a-z]+)(\\d+)/g, function(_, w, n){ return n + w; })",
                    "12ab34cd",
                ),
                ("'cat bat'.match(/[cb]at/g).join(',')", "cat,bat"),
                ("'xyz123'.match(/(\\d+)/).index", "3"),
                ("'abc'.match(/\\d+/)", "null"),
                ("'hello world'.search(/world/)", "6"),
                ("'hello world'.search(/xyz/)", "-1"),
                ("'abc'.charAt(1) + ':' + 'abc'.charAt(9)", "b:"),
                (
                    "'ABC'.charCodeAt(0) + ':' + isNaN('ABC'.charCodeAt(9))",
                    "65:true",
                ),
                ("String.fromCharCode(65, 66, 67)", "ABC"),
                (
                    "'banana'.indexOf('na') + ',' + 'banana'.lastIndexOf('na')",
                    "2,4",
                ),
                ("'AbC'.toLowerCase() + ':' + 'AbC'.toUpperCase()", "abc:ABC"),
            ],
        );
    });
}

#[test]
fn regexp_quantifiers_groups_flags_and_alternation() {
    with_runtime(|rt| {
        check_str(
            rt,
            &[
                // Quantifiers: *, +, ?, {n}, {n,m}, lazy *?, +?.
                ("/a*b+c?/.exec('aaabbc')[0]", "aaabbc"),
                ("/a{2,4}/.exec('aaaaa')[0]", "aaaa"),
                ("/a{2,4}?/.exec('aaaaa')[0]", "aa"),
                ("/<.*?>/.exec('<a><b>')[0]", "<a>"),
                ("/<.+?>/.exec('<a><b>')[0]", "<a>"),
                // Capturing & non-capturing groups, optional unmatched capture.
                (
                    "/(?:ab)(cd)(ef)?/.exec('abcd').slice(1).map(function(x){ return String(x); }).join(',')",
                    "cd,undefined",
                ),
                // Alternation and character classes.
                (
                    "/^(cat|dog)$/.test('dog') + ',' + /^(cat|dog)$/.test('bird')",
                    "true,false",
                ),
                ("/[^0-9]+/.exec('123abc456')[0]", "abc"),
                (
                    "/\\bword\\b/.test('a word here') + ',' + /\\bword\\b/.test('aword')",
                    "true,false",
                ),
                // Flags: i, m, g + lastIndex tracking.
                ("/hello/i.test('HeLLo')", "true"),
                ("/^bar/m.test('foo\\nbar')", "true"),
                (
                    "(function(){ var r = /\\d+/g; var a = r.exec('a1b22c')[0]; var i1 = r.lastIndex; var b = r.exec('a1b22c')[0]; var i2 = r.lastIndex; var c = r.exec('a1b22c'); return a + ':' + i1 + ':' + b + ':' + i2 + ':' + c + ':' + r.lastIndex; })()",
                    "1:2:22:5:null:0",
                ),
                (
                    "(function(){ var r = new RegExp('a+b', 'gi'); return r.global + ',' + r.ignoreCase + ',' + r.multiline + ',' + r.source; })()",
                    "true,true,false,a+b",
                ),
            ],
        );
    });
}

#[test]
fn json_date_math_errors_and_control_flow() {
    with_runtime(|rt| {
        check_str(
            rt,
            &[
                // JSON.stringify with replacer, indent, toJSON, omitted values.
                (
                    "JSON.stringify({ a: 1, b: undefined, c: function(){}, d: [1, undefined, NaN, Infinity] })",
                    r#"{"a":1,"d":[1,null,null,null]}"#,
                ),
                (
                    "JSON.stringify({ x: 1, y: 2, z: 3 }, ['z', 'x'])",
                    r#"{"z":3,"x":1}"#,
                ),
                (
                    "JSON.stringify({ a: 1, b: 2 }, function(k, v){ return k === 'a' ? undefined : v; })",
                    r#"{"b":2}"#,
                ),
                ("JSON.stringify({ a: 1 }, null, 2)", "{\n  \"a\": 1\n}"),
                ("JSON.stringify({ a: 1 }, null, '\\t')", "{\n\t\"a\": 1\n}"),
                (
                    "JSON.stringify({ toJSON: function(){ return 'custom'; } })",
                    "\"custom\"",
                ),
                // JSON.parse with reviver including key deletion.
                (
                    "JSON.stringify(JSON.parse('{\"a\":1,\"b\":2,\"c\":3}', function(k, v){ return k === 'b' ? undefined : (typeof v === 'number' ? v * 10 : v); }))",
                    r#"{"a":10,"c":30}"#,
                ),
                // Date UTC methods and ISO formatting.
                ("new Date(0).toISOString()", "1970-01-01T00:00:00.000Z"),
                ("Date.UTC(2020, 0, 15, 12, 30, 45, 500)", "1579091445500"),
                (
                    "(function(){ var d = new Date(Date.UTC(2024, 5, 10, 8, 15, 30, 250)); return [d.getUTCFullYear(), d.getUTCMonth(), d.getUTCDate(), d.getUTCDay(), d.getUTCHours(), d.getUTCMinutes(), d.getUTCSeconds(), d.getUTCMilliseconds()].join(','); })()",
                    "2024,5,10,1,8,15,30,250",
                ),
                ("Date.parse('2020-01-01T00:00:00.000Z')", "1577836800000"),
                ("JSON.stringify(new Date(NaN))", "null"),
                // Math methods and edge cases.
                (
                    "Math.abs(-5) + ',' + Math.ceil(1.2) + ',' + Math.floor(-1.2) + ',' + Math.round(2.5)",
                    "5,2,-2,3",
                ),
                ("1 / Math.round(-0.5)", "-Infinity"),
                ("Math.max() + ',' + Math.min()", "-Infinity,Infinity"),
                (
                    "Math.max(3, -1, 7, 2) + ',' + Math.min(3, -1, 7, 2)",
                    "7,-1",
                ),
                ("Math.pow(2, 10) + ',' + Math.sqrt(81)", "1024,9"),
                (
                    "Math.round(Math.sin(Math.PI / 2) * 1000) + ',' + Math.round(Math.cos(0) * 1000)",
                    "1000,1000",
                ),
                // Error constructors and try / catch / finally semantics.
                (
                    "[new Error('a'), new TypeError('b'), new RangeError('c'), new ReferenceError('d'), new SyntaxError('e'), new URIError('f'), new EvalError('g')].map(function(e){ return (e instanceof Error) + ':' + e.name + ':' + e.message; }).join('|')",
                    "true:Error:a|true:TypeError:b|true:RangeError:c|true:ReferenceError:d|true:SyntaxError:e|true:URIError:f|true:EvalError:g",
                ),
                (
                    "(function(){ var log = []; try { log.push('t'); throw new TypeError('boom'); } catch (e) { log.push(e.name + ':' + e.message); } finally { log.push('f'); } return log.join(','); })()",
                    "t,TypeError:boom,f",
                ),
                (
                    "(function(){ try { return 'try'; } finally { return 'finally'; } })()",
                    "finally",
                ),
                (
                    "(function(){ var x = 0; try { try { throw 'inner'; } finally { x = 1; } } catch (e) { return e + ':' + x; } })()",
                    "inner:1",
                ),
            ],
        );
        check_throws(
            rt,
            &[
                ("JSON.parse('{bad}')", "SyntaxError"),
                ("var a = {}; a.self = a; JSON.stringify(a)", "TypeError"),
            ],
        );
    });
}

#[test]
fn function_call_apply_bind_eval_and_strict_mode() {
    with_runtime(|rt| {
        check_str(
            rt,
            &[
                // call / apply / bind.
                (
                    "(function(a, b){ return this.x + a + b; }).call({ x: 10 }, 2, 3)",
                    "15",
                ),
                (
                    "(function(a, b){ return this.x + a + b; }).apply({ x: 10 }, [4, 5])",
                    "19",
                ),
                (
                    "(function(a, b, c){ return this.x + a + b + c; }).bind({ x: 100 }, 1, 2)(3)",
                    "106",
                ),
                // Bound function invoked with `new`.
                (
                    "(function(){ function Pair(a, b){ this.a = a; this.b = b; } var Bound = Pair.bind({ ignored: 1 }, 10); var p = new Bound(20); return (p instanceof Pair) + ':' + p.a + ':' + p.b; })()",
                    "true:10:20",
                ),
                // Direct eval & strict eval isolation.
                ("eval('6 * 7')", "42"),
                ("(function(){ var v = 9; return eval('v + 1'); })()", "10"),
                (
                    "(function(){ 'use strict'; eval('var secret = 123;'); return typeof secret; })()",
                    "undefined",
                ),
                // Strict mode bare `this` is undefined.
                (
                    "(function(){ 'use strict'; return typeof this; })()",
                    "undefined",
                ),
            ],
        );
        check_throws(
            rt,
            &[
                // Strict mode undeclared write throws ReferenceError.
                (
                    "(function(){ 'use strict'; undeclaredGlobalVar = 1; })()",
                    "ReferenceError",
                ),
                // Strict mode write to non-writable property throws TypeError.
                (
                    "(function(){ 'use strict'; var o = {}; Object.defineProperty(o, 'x', { value: 1, writable: false }); o.x = 2; })()",
                    "TypeError",
                ),
                // Strict mode delete of non-configurable property throws TypeError.
                (
                    "(function(){ 'use strict'; var o = {}; Object.defineProperty(o, 'x', { value: 1, configurable: false }); delete o.x; })()",
                    "TypeError",
                ),
                // Strict mode add property to frozen/non-extensible object throws TypeError.
                (
                    "(function(){ 'use strict'; var o = Object.freeze({ a: 1 }); o.b = 2; })()",
                    "TypeError",
                ),
                // Strict mode forbids legacy octal literals.
                ("'use strict'; var x = 010;", "SyntaxError"),
            ],
        );
        // Indirect eval is intentionally disallowed by the sandbox guard.
        assert!(rt.evaluate("es5", "(0, eval)('1 + 1')").is_err());
    });
}

#[test]
fn exhaustion_limits_stop_without_panicking() {
    std::thread::Builder::new()
        .stack_size(16 * 1024 * 1024)
        .spawn(|| {
            let mut limits = Limits::default();
            limits.max_script_steps = 50_000;
            limits.max_script_memory = 4 * 1024 * 1024;
            limits.max_depth = 32;

            let mut rt = Runtime::new(&limits, RefusingHost).expect("create bounded runtime");

            assert_eq!(
                rt.evaluate("step", "while (true) {}"),
                Err(ScriptError::StepLimit)
            );

            let mem_err = rt.evaluate("mem", "var s = 'abcdefgh'; while (true) { s = s + s; }");
            assert!(
                matches!(
                    mem_err,
                    Err(ScriptError::MemoryLimit | ScriptError::StepLimit)
                ),
                "expected memory or step limit, got {mem_err:?}"
            );

            let depth_err = rt.evaluate("depth", "(function f(){ return f(); })()");
            assert_eq!(depth_err, Err(ScriptError::DepthLimit));

            let deep_syntax = "(".repeat(10_000);
            assert!(matches!(
                rt.evaluate("syntax", &deep_syntax),
                Err(ScriptError::Syntax { .. })
            ));

            // Runtime stays usable after hitting limits.
            assert_eq!(rt.evaluate("recover", "2 + 2"), Ok(Value::from(4)));
        })
        .expect("spawn exhaustion test thread")
        .join()
        .expect("exhaustion test thread panicked");
}

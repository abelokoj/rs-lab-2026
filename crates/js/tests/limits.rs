//! Hostile scripts must stop, and must not take the process with them.

use std::time::Duration;

use rupdf_core::{CancelToken, Limits};
use rupdf_js::{RefusingHost, Runtime, ScriptError, Value};

fn small() -> Limits {
    let mut limits = Limits::default();
    limits.max_script_steps = 200_000;
    limits.max_script_memory = 8 * 1024 * 1024;
    limits
}

/// Runs a script on a thread with the stack that the documentation asks for, and more, since
/// builds without optimization use more.
fn run(limits: Limits, source: &'static str) -> Result<(), ScriptError> {
    let work = move || {
        Runtime::new(&limits, RefusingHost)?.evaluate("test", source)?;
        Ok(())
    };
    let thread = std::thread::Builder::new().stack_size(64 * 1024 * 1024);
    thread
        .spawn(work)
        .expect("spawn script thread")
        .join()
        .expect("script thread panicked")
}

#[test]
fn stops_endless_work() {
    for source in [
        "while (true);",
        "for (;;) {}",
        "do {} while (true)",
        "for (const x of (function f() { return [1, 2, 3]; })()) for (;;) x;",
        "[1].map(() => { for (;;); })",
        "while (true) { try { for (;;); } catch (e) {} finally { continue; } }",
        "eval('for (;;);')",
        "/(a+)+$/.test('a'.repeat(60) + '!')",
        "'a'.repeat(60).replace(/(a+)+b/, '')",
        "Array.from({length: 1e9})",
        "[].indexOf.call({length: 1e15}, 1)",
        "let a = 'ab'.repeat(500000), b = 'b'.repeat(400000); for (;;) a.indexOf(b)",
    ] {
        let result = run(small(), source);
        assert!(
            matches!(
                result,
                Err(ScriptError::StepLimit | ScriptError::MemoryLimit)
            ),
            "{source}: {result:?}"
        );
    }
}

#[test]
fn stops_growth() {
    for source in [
        "let s = 'aaaaaaaa'; for (;;) s += s;",
        "let s = 'aaaaaaaa'; for (;;) s = `${s}${s}`;",
        "let s = 'aaaaaaaa'; for (;;) s = s.concat(s);",
        "let s = 'aaaaaaaa'; for (;;) s = [s, s].join(s);",
        "let s = 'aaaaaaaa'; for (;;) s = s.replace(/a/g, 'aa');",
        "let s = 'aaaaaaaa'; for (;;) s = JSON.stringify([s, s]);",
        "let o = {s: 'aaaaaaaa'}; for (;;) (() => o)().s += o.s;",
        "'a'.repeat(1e9)",
        "'a'.padEnd(1e9)",
        "let a = [1]; for (;;) a = [...a, ...a];",
        "let a = [1]; for (;;) a = a.concat(a);",
        "let a = [1]; for (;;) a.push(...a);",
        "new Array(1e9).fill(0)",
        "let a = []; for (;;) a.push('x'.repeat(1000) + a.length);",
        "let s = 'a'.repeat(1000000); let a = []; for (;;) a.push(s.slice(1));",
        "let s = 'a'.repeat(1000000); let a = []; for (;;) a.push(s.toUpperCase());",
        "let s = 'a'.repeat(1000000); let a = []; for (;;) a.push(encodeURIComponent(s));",
    ] {
        let result = run(small(), source);
        assert!(
            matches!(
                result,
                Err(ScriptError::StepLimit | ScriptError::MemoryLimit)
            ),
            "{source}: {result:?}"
        );
    }
}

#[test]
fn reuses_memory_of_dropped_text() {
    // 200 MB of text in all, of which one part at a time is in use.
    let source = "let s = ''; for (let i = 0; i < 200; i++) s = 'a'.repeat(1000000) + i; s.length";
    let mut limits = small();
    limits.max_script_steps = 2_000_000;
    let mut runtime = Runtime::new(&limits, RefusingHost).unwrap();
    assert_eq!(runtime.evaluate("test", source), Ok(Value::from(1_000_003)));
}

#[test]
fn stops_deep_nesting() {
    for source in [
        "(function f() { f(); })()",
        "const f = () => [1].map(f); f()",
        "let f = () => '' + {toString: f}; f()",
        "let f = () => String.prototype.trim.call({toString: f}); f()",
        "let f = () => String.prototype[Symbol.iterator].call({toString: f}); f()",
        "let o = {}; Object.defineProperty(o, Symbol.toStringTag, \
         {get: Object.prototype.toString}); String(o)",
        "let f = () => [1].join({toString: f}); f()",
        "let f = () => {}; for (let i = 0; i < 1000; i++) f = f.bind(null); f()",
        "let a = []; for (let i = 0; i < 100000; i++) a = [a]; a.join()",
        "let a = []; for (let i = 0; i < 1000; i++) a = [a]; a",
    ] {
        let result = run(Limits::default(), source);
        assert_eq!(result, Err(ScriptError::DepthLimit), "{source}");
    }
    for source in [
        "let o = {}; for (let i = 0; i < 1000; i++) o = Object.create(o);",
        "let o = {}; for (let i = 0; i < 1000; i++) o = {__proto__: o};",
        "let o = class {}; for (let i = 0; i < 1000; i++) o = class extends o {};",
        "JSON.parse('['.repeat(100000))",
        "eval('('.repeat(100000))",
    ] {
        let result = run(Limits::default(), source);
        assert!(
            matches!(result, Err(ScriptError::Thrown { .. })),
            "{source}: {result:?}"
        );
    }
}

#[test]
fn refuses_deep_source() {
    let source = "(".repeat(100_000);
    let mut runtime = Runtime::new(&Limits::default(), RefusingHost).unwrap();
    let result = runtime.evaluate("test", &source);
    assert!(
        matches!(result, Err(ScriptError::Syntax { .. })),
        "{result:?}"
    );
}

#[test]
fn frees_long_chains_of_text() {
    let source = "let s = 'x'.repeat(100000); while (s.length > 90000) s = s.slice(1);";
    assert_eq!(run(Limits::default(), source), Ok(()));
}

#[test]
fn starts_again_after_a_limit() {
    let mut runtime = Runtime::new(&small(), RefusingHost).unwrap();
    assert_eq!(
        runtime.evaluate("test", "for (;;);"),
        Err(ScriptError::StepLimit)
    );
    assert_eq!(runtime.evaluate("test", "1"), Ok(Value::from(1)));
}

#[test]
fn stops_when_cancelled() {
    let token = CancelToken::new();
    let mut limits = Limits::default();
    limits.max_script_steps = u64::MAX;
    let mut runtime = Runtime::new(&limits, RefusingHost).unwrap();
    runtime.set_cancel_token(token.clone());
    let timer = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(50));
        token.cancel();
    });
    assert_eq!(
        runtime.evaluate("test", "for (;;);"),
        Err(ScriptError::Cancelled)
    );
    timer.join().unwrap();
}

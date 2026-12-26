#![no_main]

use libfuzzer_sys::fuzz_target;
use rupdf_core::Limits;
use rupdf_js::{RefusingHost, Runtime};

fuzz_target!(|data: &[u8]| {
    let capped = data.get(..32 * 1024).unwrap_or(data);
    let source = String::from_utf8_lossy(capped);

    let mut limits = Limits::default();
    limits.max_script_steps = 20_000;
    limits.max_script_memory = 2 * 1024 * 1024;
    limits.max_depth = 32;

    if let Ok(mut runtime) = Runtime::new(&limits, RefusingHost) {
        let _ = runtime.evaluate("fuzz", &source);
    }
});

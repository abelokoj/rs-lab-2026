#![no_main]

use std::sync::Arc;

use libfuzzer_sys::fuzz_target;
use rupdf_core::Limits;
use rupdf_pdf::syntax::{File, Lexer, OpenOptions, Parser, Token, check};

fn fuzz_limits() -> Limits {
    let mut limits = Limits::default();
    limits.max_decoded_stream = 2 * 1024 * 1024;
    limits.max_bitmap = 4 * 1024 * 1024;
    limits.max_cache = 4 * 1024 * 1024;
    limits.max_depth = 64;
    limits.max_function_samples = 256 * 1024;
    limits
}

fuzz_target!(|data: &[u8]| {
    let mut lexer = Lexer::new(data, 0);
    for _ in 0..1024 {
        if matches!(lexer.next_token(), Token::Eof) {
            break;
        }
    }

    let mut parser = Parser::new(data, 0, 64);
    for _ in 0..128 {
        if parser.parse_object().is_none() {
            break;
        }
    }

    let options = OpenOptions {
        limits: fuzz_limits(),
        ..OpenOptions::default()
    };
    let shared: Arc<[u8]> = Arc::from(data);
    if let Ok(file) = File::open(Arc::clone(&shared), &options) {
        let _ = check(&file);
        let _ = file.version();
        let _ = file.root();
        let _ = file.page_count();
        let _ = file.page(0);
        for id in file.object_ids().into_iter().take(16) {
            let obj = file.object(id);
            if let Some(stream) = obj.as_stream() {
                let _ = file.stream_bytes(stream);
            }
        }
    }
});

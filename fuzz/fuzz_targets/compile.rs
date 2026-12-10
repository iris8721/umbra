//! (a) Lexer, parser and compiler on arbitrary input: errors are fine,
//! panics, aborts and stack overflows are not.
#![no_main]
use libfuzzer_sys::fuzz_target;

fuzz_target!(init: umbra_fuzz::install_panic_hook(), |data: &[u8]| umbra_fuzz::guard(|| {
    let src = String::from_utf8_lossy(data);
    let _ = umbra::check(&src);
}));

//! (b) Arbitrary input run as a script under a step budget and an object
//! cap: script errors are fine, a Rust panic (even one the VM catches and
//! reports as an internal error) is a bug.
#![no_main]
use libfuzzer_sys::fuzz_target;

fuzz_target!(init: umbra_fuzz::install_panic_hook(), |data: &[u8]| umbra_fuzz::guard(|| {
    let src = String::from_utf8_lossy(data);
    umbra_fuzz::run_sandboxed(&src, 200_000, 50_000);
}));

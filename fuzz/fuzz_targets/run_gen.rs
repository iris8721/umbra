//! (b) Generated programs: the input bytes drive the program generator
//! (structure-aware fuzzing), so most inputs are valid programs that reach
//! deep into the VM, GC, coroutines, metatables and the stdlib.
#![no_main]
use libfuzzer_sys::fuzz_target;
use umbra_fuzz::{ByteRng, Config, Rng, generate, run_sandboxed};

fuzz_target!(init: umbra_fuzz::install_panic_hook(), |data: &[u8]| umbra_fuzz::guard(|| {
    let mut rng = ByteRng::new(data);
    let cfg = if rng.below(2) == 0 { Config::crash() } else { Config::differential() };
    let prog = generate(&mut rng, &cfg);
    run_sandboxed(&prog.umbra, 500_000, 50_000);
}));

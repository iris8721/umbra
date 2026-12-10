//! Minimal script runner: `cargo run --release --example run -- file.umbra [args...]`.
//!
//! Runs the script with Lua's `arg` convention (`arg[0]` the script path,
//! `arg[1..]` its arguments, `arg[-1]` the runner), prints errors to stderr
//! and exits with status 1 on failure.

use std::process::ExitCode;

use umbra::{Error, ScriptValue, Umbra};

// Each nested Rust-level re-entry (pcall, metamethods, tostring, ...) costs
// a few KiB of native stack, up to the VM's 200-level limit; the VM runs on
// a thread with room to spare regardless of the platform's main-thread
// default (1 MiB on Windows) or build profile.
const VM_THREAD_STACK: usize = 16 * 1024 * 1024;

fn main() -> ExitCode {
    std::thread::Builder::new()
        .stack_size(VM_THREAD_STACK)
        .spawn(run)
        .expect("cannot spawn the VM thread")
        .join()
        .unwrap_or(ExitCode::FAILURE)
}

fn run() -> ExitCode {
    let argv: Vec<String> = std::env::args().collect();
    let Some(script) = argv.get(1) else {
        eprintln!("usage: run <file.umbra> [args...]");
        return ExitCode::from(2);
    };
    let mut umbra = Umbra::new();
    let result = install_arg(&mut umbra, &argv[0], script, &argv[2..]).and_then(|()| umbra.exec_file(script));
    match result {
        Ok(_) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("{e}");
            ExitCode::FAILURE
        }
    }
}

fn install_arg(umbra: &mut Umbra, prog: &str, script: &str, args: &[String]) -> Result<(), Error> {
    let t = umbra.new_table();
    umbra.table_set(&t, -1, prog)?;
    umbra.table_set(&t, 0, script)?;
    for (i, a) in (1..).zip(args) {
        umbra.table_set(&t, ScriptValue::Int(i), a.as_str())?;
    }
    umbra.set_global("arg", ScriptValue::Table(t))
}

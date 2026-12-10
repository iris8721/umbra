//! Host-side behaviour of a `Vm` reused across chunks.

mod common;

use common::*;
use umbra::{run_with_vm, vm};

#[test]
fn failed_chunk_leaves_no_stale_frames() {
    let mut vm = vm::Vm::new();
    assert!(run_with_vm("fn f() { error(\"x\") }\nf()", &mut vm).is_err());
    let mut vm2 = vm;
    run_with_vm("assert(1 + 1 == 2)", &mut vm2).unwrap();
    run_with_vm("assert(1 + 2 == 3)", &mut vm2).unwrap();
}

#[test]
fn close_runs_before_error_reaches_host() {
    // No pcall at all: closes still run before the error surfaces.
    let (mut vm, log) = logging_vm();
    let err = run_with_vm(
        r#"let f <close> = { close = fn(self, e) { seen = tostring(e) } }
error("toplevel")"#,
        &mut vm,
    )
    .unwrap_err();
    assert!(err.contains("toplevel"), "{err}");
    run_with_vm("print(seen)", &mut vm).unwrap();
    assert_eq!(*log.lock().unwrap(), ["[string \"...\"]:2: toplevel"]);
}

//! Host-side behaviour of a `Vm` reused across chunks.

mod common;

use common::*;
use umbra::{Error, ScriptValue, Umbra};

#[test]
fn failed_chunk_leaves_no_stale_frames() {
    let mut vm = Umbra::new();
    assert!(vm.eval("fn f() { error(\"x\") }\nf()").is_err());
    let mut vm2 = vm;
    vm2.eval("assert(1 + 1 == 2)").unwrap();
    vm2.eval("assert(1 + 2 == 3)").unwrap();
}

#[test]
fn close_runs_before_error_reaches_host() {
    // No pcall at all: closes still run before the error surfaces.
    let (mut vm, log) = logging_vm();
    let err = vm.eval(r#"let f <close> = { close = fn(self, e) { seen = tostring(e) } }
error("toplevel")"#)
    .unwrap_err();
    assert!(err.to_string().contains("toplevel"), "{err}");
    vm.eval("print(seen)").unwrap();
    assert_eq!(*log.lock().unwrap(), ["[string \"...\"]:2: toplevel"]);
}

#[test]
fn registered_functions_get_arguments_and_call_back_into_scripts() {
    let mut vm = Umbra::new();
    vm.register("apply", |ctx, args| match args {
        [f, rest @ ..] => ctx.call(f, rest),
        [] => Err(Error::runtime("apply: function expected")),
    });
    let out = vm.eval("return apply(fn(x, s) { return x * 2, s .. \"!\" }, 21, \"hi\")").unwrap();
    assert_eq!(out, [ScriptValue::Int(42), ScriptValue::from("hi!")]);
}

#[test]
fn host_function_errors_are_catchable_script_errors() {
    let mut vm = Umbra::new();
    vm.register("fail", |_, _| Err(Error::runtime("nope")));
    let out = vm.eval("let ok, e = pcall(fail)\nreturn ok, e").unwrap();
    assert_eq!(out[0], ScriptValue::Bool(false));
    assert!(matches!(&out[1], ScriptValue::Str(s) if s.ends_with("nope")), "{out:?}");
    let Err(Error::Runtime { message, .. }) = vm.eval("fail()") else { panic!("runtime error expected") };
    assert!(message.ends_with("nope"), "{message}");
}

#[test]
fn handles_root_their_objects_and_belong_to_one_instance() {
    let mut vm = Umbra::new();
    let t = vm.new_table();
    vm.table_set(&t, "k", 7).unwrap();
    // Only the handle references the table.
    vm.eval("for i = 1, 5000 { let g = { i } }").unwrap();
    vm.gc_collect();
    assert_eq!(vm.table_get(&t, "k").unwrap(), ScriptValue::Int(7));
    assert!(matches!(vm.table_set(&t, ScriptValue::Nil, 1), Err(Error::Runtime { .. })));

    let mut other = Umbra::new();
    assert!(matches!(other.set_global("t", ScriptValue::Table(t.clone())), Err(Error::ForeignHandle)));
    vm.set_global("t", ScriptValue::Table(t)).unwrap();
    assert_eq!(vm.eval("return t.k").unwrap(), [ScriptValue::Int(7)]);
}

#[test]
fn errors_report_their_kind() {
    let mut vm = Umbra::new();
    assert!(matches!(vm.eval("let = 1"), Err(Error::Syntax(m)) if m.starts_with("line 1:")));
    let Err(Error::Runtime { message, traceback }) = vm.eval("fn f() { error(\"boom\") }\nf()") else {
        panic!("runtime error expected");
    };
    assert_eq!(message, "[string \"...\"]:1: boom");
    assert!(traceback.is_some_and(|t| t.contains("in main chunk")));
    let missing = std::env::temp_dir().join("umbra-no-such-script.umbra");
    assert!(matches!(vm.exec_file(&missing), Err(Error::Io { path, .. }) if path == missing));
}

#[test]
fn loaded_chunks_run_on_every_call() {
    let mut vm = Umbra::new();
    let f = ScriptValue::Function(vm.load("n = (n or 0) + 1\nreturn n", "counter").unwrap());
    assert_eq!(vm.call(&f, &[]).unwrap(), [ScriptValue::Int(1)]);
    assert_eq!(vm.call(&f, &[]).unwrap(), [ScriptValue::Int(2)]);
    assert!(matches!(vm.load("return )", "bad"), Err(Error::Syntax(_))));
}

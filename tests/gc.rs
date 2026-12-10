//! Garbage collector behaviour observable through the public Rust and C APIs.
#![allow(non_snake_case)]

mod common;

use common::*;
use umbra::{api, run_with_vm, vm};

#[test]
fn gc_auto_triggers_inside_a_call_free_tight_loop() {
    // The GC/step-limit checks live in run_inner's fast (inner) dispatch
    // loop, which handles simple instructions (arithmetic, table ops, Jmp)
    // without ever returning to the outer loop unless a threshold is hit —
    // a pure allocation loop with no function calls must still trigger
    // automatic collection, not just calls/coroutine-resume boundaries.
    use std::ffi::CString;
    let U = api::umbra_newstate();
    let src = CString::new(
        "var i = 0
            while i < 5000 {
                let junk = {i, i, i}
                i = i + 1
            }"
    ).unwrap();
    assert_eq!(unsafe { api::umbra_dostring(U, src.as_ptr()) }, 0);
    let live = unsafe { api::umbra_gc_livecount(U) };
    assert!(live < 5000, "expected auto-GC to keep live count well below total allocations, got {live}");
    unsafe { api::umbra_close(U) };
}

#[test]
fn gc_collect_frees_dead_strings() {
    use std::ffi::CString;

    let U = api::umbra_newstate();

    let src = CString::new(
        r#"let a = "gc_test_alpha" let b = "gc_test_beta" let c = a .. b"#
    ).unwrap();
    unsafe { api::umbra_dostring(U, src.as_ptr()) };

    let before = unsafe { api::umbra_gc_livecount(U) };
    assert!(before > 0, "should have live objects before collect");

    unsafe { api::umbra_gc_collect(U) };

    let after = unsafe { api::umbra_gc_livecount(U) };
    assert!(after < before, "GC should have freed dead objects (before={before} after={after})");

    unsafe { api::umbra_close(U) };
}

#[test]
fn gc_tracks_and_frees_stdlib_computed_strings() {
    // Computed strings (alloc_string_val) must be GC-tracked and freed.
    use std::ffi::CString;

    let U = api::umbra_newstate();
    let src = CString::new(r#"x = ("hello"):upper()"#).unwrap();

    // Warm-up: interns any string constants ("hello", method-name lookup key)
    // so the cache-hit path doesn't add to livecount on the next identical call —
    // isolating what's left is purely the upper() result's own allocation.
    assert_eq!(unsafe { api::umbra_dostring(U, src.as_ptr()) }, 0);
    let before = unsafe { api::umbra_gc_livecount(U) };
    assert_eq!(unsafe { api::umbra_dostring(U, src.as_ptr()) }, 0);
    let after_alloc = unsafe { api::umbra_gc_livecount(U) };
    assert!(after_alloc > before, "string.upper's result should be GC-tracked (before={before} after={after_alloc})");

    unsafe { api::umbra_gc_collect(U) };
    let after_collect = unsafe { api::umbra_gc_livecount(U) };
    assert!(after_collect < after_alloc, "unreachable computed string should be freed");

    unsafe { api::umbra_close(U) };
}

#[test]
fn gc_collect_keeps_live_globals() {
    use std::ffi::CString;

    let U = api::umbra_newstate();

    let src = CString::new(r#"persistent = "keep_me""#).unwrap();
    unsafe { api::umbra_dostring(U, src.as_ptr()) };

    unsafe { api::umbra_gc_collect(U) };

    let src2 = CString::new(r#"assert(persistent == "keep_me")"#).unwrap();
    let rc = unsafe { api::umbra_dostring(U, src2.as_ptr()) };
    assert_eq!(rc, 0, "global string must survive GC");

    unsafe { api::umbra_close(U) };
}

#[test]
fn mt_gc_finalizer() {
    let (mut vm, log) = logging_vm();

    run_with_vm(
        r#"gcfired = false
gcobj = setmetatable({}, { __gc = fn(self) { gcfired = true } })"#,
        &mut vm,
    ).unwrap();

    run_with_vm("gcobj = none", &mut vm).unwrap();

    vm.gc_collect();

    run_with_vm("print(gcfired)", &mut vm).unwrap();
    assert_eq!(*log.lock().unwrap(), vec!["true"]);
}

#[test]
fn gc_finalizer_closure_and_fields_survive_until_it_runs() {
    let (mut vm, log) = logging_vm();

    // __gc is a real closure (captures `tag`) and reads the dying table's
    // own fields: both must still be alive when the finalizer runs.
    run_with_vm(
        r#"seen = none
let tag = "tagged"
gcobj = setmetatable({ payload = {1, 2, 3} }, { __gc = fn(self) { seen = tag .. ":" .. #self.payload } })"#,
        &mut vm,
    ).unwrap();
    run_with_vm("gcobj = none", &mut vm).unwrap();
    vm.gc_collect();
    run_with_vm("print(seen)", &mut vm).unwrap();
    assert_eq!(*log.lock().unwrap(), vec!["tagged:3"]);
}

#[test]
fn gc_finalizer_runs_once_per_object_with_shared_metatable() {
    let (mut vm, log) = logging_vm();

    run_with_vm(
        r#"count = 0
let mt = { __gc = fn(self) { count = count + 1 } }
objs = {}
for i = 1, 5 { objs[i] = setmetatable({}, mt) }"#,
        &mut vm,
    ).unwrap();
    run_with_vm("objs = none", &mut vm).unwrap();
    vm.gc_collect();
    vm.gc_collect();
    run_with_vm("print(count)", &mut vm).unwrap();
    assert_eq!(*log.lock().unwrap(), vec!["5"]);
}

#[test]
fn gc_nested_collection_inside_a_finalizer_keeps_pending_finalizers_alive() {
    let (mut vm, log) = logging_vm();
    vm.gc.threshold = 8;

    // Each finalizer allocates well past the threshold, so a collection
    // runs while the other finalizable tables are still queued.
    run_with_vm(
        r#"count = 0
let mt = { __gc = fn(self) {
    var junk = {}
    for i = 1, 64 { junk[i] = { i } }
    count = count + #self
} }
objs = {}
for i = 1, 8 { objs[i] = setmetatable({ i }, mt) }"#,
        &mut vm,
    ).unwrap();
    run_with_vm("objs = none", &mut vm).unwrap();
    vm.gc_collect();
    run_with_vm("print(count)", &mut vm).unwrap();
    assert_eq!(*log.lock().unwrap(), vec!["8"]);
}

#[test]
fn gc_host_stack_values_are_roots() {
    use std::ffi::{CStr, CString};

    let U = api::umbra_newstate();
    let s = CString::new("umbra_host_stack_root_string_xyz").unwrap();
    unsafe { api::umbra_pushstring(U, s.as_ptr()) };
    unsafe { api::umbra_gc_collect(U) };

    let ptr = unsafe { api::umbra_tostring(U, -1) };
    assert_eq!(unsafe { CStr::from_ptr(ptr) }.to_str().unwrap(), "umbra_host_stack_root_string_xyz");

    // Still interned: pushing the same content again must not allocate.
    let before = unsafe { api::umbra_gc_livecount(U) };
    unsafe { api::umbra_pushstring(U, s.as_ptr()) };
    assert_eq!(unsafe { api::umbra_gc_livecount(U) }, before);

    unsafe { api::umbra_close(U) };
}

#[test]
fn gc_string_methods_survive_clearing_the_string_global() {
    let mut vm = vm::Vm::new();
    run_with_vm("string = none", &mut vm).unwrap();
    vm.gc_collect();
    run_with_vm(r#"assert(("abc"):len() == 3)"#, &mut vm).unwrap();
}

#[test]
fn gc_cached_modules_are_roots() {
    let module = TempModule::new("return { answer = 42 }");
    let name = module.name();

    let mut vm = vm::Vm::new();
    run_with_vm(&format!("require(\"{name}\")"), &mut vm).unwrap();
    vm.gc_collect();
    run_with_vm(&format!("assert(require(\"{name}\").answer == 42)"), &mut vm).unwrap();
}

#[test]
fn gc_dead_coroutines_release_their_registers() {
    use std::ffi::CString;

    let U = api::umbra_newstate();
    let src = CString::new(
        "var co = coroutine.create(fn() {
                let junk = {}
                for i = 1, 200 { junk[i] = {} }
            })
            coroutine.resume(co)
            co = none"
    ).unwrap();
    assert_eq!(unsafe { api::umbra_dostring(U, src.as_ptr()) }, 0);
    unsafe { api::umbra_gc_collect(U) };
    let live = unsafe { api::umbra_gc_livecount(U) };
    assert!(live < 200, "finished coroutine still roots its garbage: {live} live objects");
    unsafe { api::umbra_close(U) };
}

#[test]
fn gc_temporaries_in_call_arguments_are_roots() {
    // Argument registers beyond the last alloc_reg'd slot were not
    // counted in max_regs, so a collection between LoadK and Call could
    // free a string that was about to be passed.
    let mut vm = vm::Vm::new();
    vm.gc.threshold = 1;
    run_with_vm(
        r#"fn f(a, b, c, d, e) { return a .. b .. c .. d .. e }
for i = 1, 200 {
    assert(f("aa" .. i, "bb" .. i, "cc" .. i, "dd" .. i, "ee" .. i) == "aa" .. i .. "bb" .. i .. "cc" .. i .. "dd" .. i .. "ee" .. i)
}"#,
        &mut vm,
    ).unwrap();
}

#[test]
fn gc_varargs_are_roots() {
    let (mut vm, log) = logging_vm();
    run_with_vm(
        r#"finalized = 0
let mt = { __gc = fn(self) { finalized = finalized + 1 } }
fn f(...) {
    var junk = {}
    for i = 1, 3000 { junk[i] = {i} }
    junk = none
    let a, b = ...
    print(a.x)
}
f(setmetatable({x = 7}, mt), setmetatable({x = 8}, mt))
print(finalized)"#,
        &mut vm,
    ).unwrap();
    assert_eq!(*log.lock().unwrap(), vec!["7", "0"]);
}

#[test]
fn gc_frame_top_results_are_roots() {
    let (mut vm, log) = logging_vm();
    vm.gc.threshold = 1;
    run_with_vm(
        r#"finalized = 0
let mt = { __gc = fn(self) { finalized = finalized + 1 } }
fn many() {
    return setmetatable({}, mt), setmetatable({}, mt), setmetatable({}, mt),
           setmetatable({}, mt), setmetatable({}, mt), setmetatable({}, mt),
           setmetatable({}, mt), setmetatable({}, mt), setmetatable({}, mt),
           setmetatable({}, mt), setmetatable({}, mt), setmetatable({}, mt)
}
print(many())
print(finalized)"#,
        &mut vm,
    ).unwrap();
    let lines = log.lock().unwrap().clone();
    assert_eq!(lines.last().unwrap(), "0", "live call results were finalized early: {lines:?}");
}

#[test]
fn gc_weak_key_entry_whose_value_keeps_its_key_is_collected() {
    let (mut vm, log) = logging_vm();
    run_with_vm(
        r#"wt = setmetatable({}, { __mode = "k" })
var k = {}
wt[k] = { owner = k }
k = none"#,
        &mut vm,
    ).unwrap();
    vm.gc_collect();
    run_with_vm(
        "var n = 0
for k, v in pairs(wt) { n = n + 1 }
print(n)",
        &mut vm,
    ).unwrap();
    assert_eq!(*log.lock().unwrap(), vec!["0"]);
}

#[test]
fn gc_finalizers_queued_during_a_drain_run_on_later_collects() {
    let (mut vm, log) = logging_vm();
    vm.gc.threshold = 4;
    // Each finalizer drops four more finalizable tables into a weak-key
    // table and allocates past the threshold, forcing nested collections
    // mid-drain. Those collections must not recurse into the finalizer
    // drain; the queued finalizers run on subsequent collects instead.
    // (mt/wt are globals: a `let mt = {__gc = ...}` local is not in scope
    // inside its own initializer, so the closure would see global `mt`.)
    run_with_vm(
        r#"depth = 0
made = 0
wt = setmetatable({}, { __mode = "k" })
mt = { __gc = fn(self) {
    depth = depth + 1
    if made < 12 {
        for i = 1, 4 {
            wt[setmetatable({}, mt)] = 1
            made = made + 1
        }
        var junk = {}
        for i = 1, 3000 { junk[i] = {i} }
    }
} }
var t = setmetatable({}, mt)
t = none"#,
        &mut vm,
    ).unwrap();
    for _ in 0..8 { vm.gc_collect(); }
    run_with_vm("print(depth, made)", &mut vm).unwrap();
    assert_eq!(*log.lock().unwrap(), vec!["13\t12"]);
}

#[test]
fn gc_varargs_survive_collection_inside_pcall() {
    let (mut vm, log) = logging_vm();
    run_with_vm(
        r#"finalized = 0
let mt = { __gc = fn(self) { finalized = finalized + 1 } }
fn f(...) {
    pcall(fn() {
        var junk = {}
        for i = 1, 3000 { junk[i] = {i} }
    })
    let a = ...
    print(a.x)
}
f(setmetatable({x = 7}, mt))
print(finalized)"#,
        &mut vm,
    ).unwrap();
    assert_eq!(*log.lock().unwrap(), vec!["7", "0"]);
}

#[test]
fn gc_finalizer_can_resurrect_its_object() {
    let (mut vm, log) = logging_vm();
    run_with_vm(
        r#"saved = none
var t = setmetatable({ x = 42 }, { __gc = fn(self) { saved = self } })
t = none"#,
        &mut vm,
    ).unwrap();
    vm.gc_collect();
    vm.gc_collect();
    run_with_vm("print(saved.x)", &mut vm).unwrap();
    assert_eq!(*log.lock().unwrap(), vec!["42"]);
}

#[test]
fn gc_suspended_coroutine_varargs_are_roots() {
    let (mut vm, log) = logging_vm();
    run_with_vm(
        r#"finalized = 0
let mt = { __gc = fn(self) { finalized = finalized + 1 } }
co = coroutine.create(fn(...) {
    yield()
    let a = ...
    print(a.x)
})
coroutine.resume(co, setmetatable({x = 9}, mt))"#,
        &mut vm,
    ).unwrap();
    vm.gc_collect();
    run_with_vm("coroutine.resume(co)\nprint(finalized)", &mut vm).unwrap();
    assert_eq!(*log.lock().unwrap(), vec!["9", "0"]);
}

#[test]
fn gc_collects_cycles_through_metatables_and_upvalues() {
    use vm::Vm;
    let mut vm = Vm::new();
    run_with_vm(
        r#"var t = {}
var mt = { __index = t }
setmetatable(t, mt)
t.self = t
mt.back = t
var f = (fn() {
    let cell = {}
    let g = fn() { return cell }
    cell.owner = g
    return g
})()
t = none
mt = none
f = none"#,
        &mut vm,
    ).unwrap();
    vm.gc_collect();
    let after = vm.gc.live_count();
    vm.gc_collect();
    assert_eq!(vm.gc.live_count(), after);
    run_with_vm("x = 1", &mut vm).unwrap();
    vm.gc_collect();
    let baseline = vm.gc.live_count();
    assert!(after <= baseline + 4, "cycle leaked: after={after} baseline={baseline}");
}

#[test]
fn gc_byte_pacing_collects_large_dead_strings() {
    // A large live set pushes the object-count trigger past the number of
    // allocations a later phase makes, so only byte pacing can fire here:
    // 2000 discarded 4KB strings (~8MB) must be collected even though
    // 2000 < live_after_collect.
    use vm::Vm;
    let mut vm = Vm::new();
    run_with_vm(
        r#"keep = {}
for i = 1, 20000 { keep[i] = "k" .. i }
for i = 1, 2000 { let junk = string.rep("x", 4096) }"#,
        &mut vm,
    ).unwrap();
    let live = vm.gc.live_count();
    assert!(live < 21500, "dead large strings should have been collected, live={live}");
}

#[test]
fn gc_stress_leaves_no_live_garbage() {
    use vm::Vm;
    let mut vm = Vm::new();
    run_with_vm("x = 1", &mut vm).unwrap();
    vm.gc_collect();
    let baseline = vm.gc.live_count();
    run_with_vm(
        r#"for i = 1, 100000 {
    let t = { i, "s" .. i, { nested = i } }
}"#,
        &mut vm,
    ).unwrap();
    vm.gc_collect();
    vm.gc_collect();
    let after = vm.gc.live_count();
    assert!(after <= baseline + 8, "leak: baseline {baseline} after {after}");
}

#[test]
fn gc_unpack_spill_results_are_roots() {
    let (mut vm, log) = logging_vm();
    vm.gc.threshold = 1;
    run_with_vm(
        r#"finalized = 0
let mt = { __gc = fn(self) { finalized = finalized + 1 } }
fn mk() {
    let t = {}
    for i = 1, 60 { t[i] = setmetatable({}, mt) }
    return t
}
print(unpack(mk()))
print(finalized)"#,
        &mut vm,
    ).unwrap();
    let lines = log.lock().unwrap().clone();
    assert_eq!(lines.last().unwrap(), "0", "live call results were finalized early: {lines:?}");
}

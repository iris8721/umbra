// Regression tests for VM-core fixes: call protocol, recursion limits, table
// keys, NaN, bitwise metamethods, GC safety of natives/coroutines, <close>
// on return, string interpolation, coroutine status.

use std::ffi::{CStr, CString};

// Deep native re-entry needs native stack (a few KiB per level in release,
// much more in debug builds); run every script on a roomy thread.
fn on_big_stack<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> T {
    std::thread::Builder::new().stack_size(256 << 20).spawn(f).unwrap().join().unwrap()
}

fn run(src: &'static str) -> Vec<String> {
    on_big_stack(move || umbra::run_capture(src).unwrap_or_else(|e| panic!("script failed: {e}\n{src}")))
}

fn run_vm(src: &'static str, check: impl FnOnce(&mut umbra::vm::Vm) + Send + 'static) {
    on_big_stack(move || {
        let mut vm = umbra::vm::Vm::new_with_print(|_| {});
        umbra::run_with_vm(src, &mut vm).unwrap_or_else(|e| panic!("script failed: {e}\n{src}"));
        check(&mut vm);
    })
}

// ---- 1. missing arguments ------------------------------------------------

#[test]
fn missing_arguments_are_none_not_stale_registers() {
    let out = run(r#"
fn h(a, b) { return a, b }
print(h(1, 2))
print(h())
print(h("x"))
fn eq(a, b) { return a == b }
print(eq(5, 5), eq(5))
fn v(a, b, ...) { return a, b, select('#', ...) }
v(7, 8, 9)
print(v(1))
fn tail(x) { return h(x) }
h(10, 20)
print(tail(3))
print(pcall(h))
var co = coroutine.create(h)
h(5, 6)
print(coroutine.resume(co))
"#);
    assert_eq!(out, ["1\t2", "nil\tnil", "x\tnil", "true\tfalse", "1\tnil\t0", "3\tnil",
                     "true\tnil\tnil", "true\tnil\tnil"]);
}

// ---- 2. recursion limits -------------------------------------------------

#[test]
fn deep_recursion_and_reentry_are_catchable() {
    let out = run(r#"
@ __call recursion through a script handler
var c = setmetatable({}, {__call = fn(self, n) { if n == 0 { return 0 }; return self(n - 1) }})
print("call", pcall(c, 50000))
@ pcall nesting
fn pr(n) { if n == 0 { return 0 }; return pcall(pr, n - 1) }
print("pcall", pcall(pr, 500))
@ __index function recursion
var t = setmetatable({}, {__index = fn(t, k) { if k == 0 { return 0 }; return t[k - 1] }})
let ok_i, e_i = pcall(fn() { return t[400] })
print("index", ok_i, e_i)
@ recursive __tostring
var s = setmetatable({}, {__tostring = fn(self) { return tostring(self) }})
let ok_s, e_s = pcall(tostring, s)
print("tostring", ok_s, e_s)
@ deep non-tail recursion
fn deep(n) { if n == 0 { return 0 }; return 1 + deep(n - 1) }
print("deep", pcall(deep, 100000))
"#);
    assert_eq!(out[0], "call\ttrue\t0");
    assert!(out[1].starts_with("pcall\ttrue"), "{}", out[1]);
    assert!(out[2].starts_with("index\tfalse") && out[2].contains("stack overflow"), "{}", out[2]);
    assert!(out[3].starts_with("tostring\tfalse") && out[3].contains("stack overflow"), "{}", out[3]);
    assert_eq!(out[4], "deep\ttrue\t100000");
}

#[test]
fn unbounded_script_recursion_is_a_catchable_stack_overflow() {
    let out = run(r#"
fn inf(n) { return 1 + inf(n + 1) }
let ok, e = pcall(inf, 1)
print(ok, e)
print("alive", pcall(fn(n) { return n * 2 }, 21))
"#);
    assert!(out[0].starts_with("false\t") && out[0].ends_with("stack overflow"), "{}", out[0]);
    assert_eq!(out[1], "alive\ttrue\t42");
}

// ---- 3. __call tail calls --------------------------------------------------

#[test]
fn call_metamethod_tail_call_reuses_the_frame() {
    // Far deeper than the frame limit: only works as a real tail call.
    let out = run(r#"
var c = setmetatable({}, {__call = fn(self, n, acc) { if n == 0 { return acc }; return self(n - 1, acc + 1) }})
print(c(1000000, 0))
@ a __call handler that is itself callable: d(x) -> c(d, x) -> handler(c, d, x)
var d = setmetatable({}, {__call = setmetatable({}, {__call = fn(h, self, x) { return x + 1 }})})
print(d(5))
fn via(n) { return c(n, 0) }
print(via(300000))
"#);
    assert_eq!(out, ["1000000", "6", "300000"]);
}

// ---- 4. float keys ----------------------------------------------------------

#[test]
fn integral_float_keys_are_integer_keys() {
    let out = run(r#"
let t = { 10, 20, 30 }
print(t[1.0], t[2.0], t[1/1])
t[1.0] = 99
print(t[1], #t, rawget(t, 1.0))
var n = 0
for k, v in pairs(t) { n++; if n > 10 { break } }
print("pairs", n)
let u = {}
u[1] = "int"
u[1.0] = "float"
let v = {}
v[1.0] = "floatfirst"
v[1] = "intsecond"
print(u[1], v[1.0], #u, #v)
let w = {}
w[2^53] = "big"
print(w[2^53], w[1 << 53])
"#);
    assert_eq!(out, ["10\t20\t10", "99\t3\t99", "pairs\t3", "float\tintsecond\t1\t1", "big\tbig"]);
}

// ---- 5. many arguments --------------------------------------------------------

#[test]
fn calls_pass_more_than_255_arguments() {
    let out = run(r#"
fn count(...) { return select('#', ...) }
fn last(...) { let t = {...}; return t[#t] }
fn two(a, b) { return a, b }
fn tail() { return count(table.unpack(T, 1, 1000)) }
T = {}
for i = 1, 1000 { T[i] = i }
for _, n in ipairs({300, 1000}) {
    print(n, count(table.unpack(T, 1, n)), last(table.unpack(T, 1, n)),
          select(2, pcall(count, table.unpack(T, 1, n))),
          select(2, coroutine.resume(coroutine.create(count), table.unpack(T, 1, n))))
}
print(two(table.unpack(T, 1, 1000)))
print(tail(), select('#', table.unpack(T, 1, 1000)), #{table.unpack(T, 1, 1000)})
"#);
    assert_eq!(out, ["300\t300\t300\t300\t300", "1000\t1000\t1000\t1000\t1000", "1\t2", "1000\t1000\t1000"]);
}

// ---- 6. bitwise and other metamethods -------------------------------------

#[test]
fn bitwise_and_arith_metamethods_dispatch() {
    let out = run(r#"
var mt = {}
for _, name in ipairs({"__band", "__bor", "__bxor", "__shl", "__shr", "__idiv", "__mod", "__concat"}) {
    let n = name
    mt[n] = fn(a, b) { return n }
}
mt.__bnot = fn(a) { return "__bnot" }
mt.__unm = fn(a) { return "__unm" }
mt.__len = fn(a) { return 42 }
var o = setmetatable({}, mt)
print(o & 1, 1 | o, o ~ 2, o << 1, 1 >> o, ~o)
print(o // 2, 3 % o, -o, o .. "x", #o)
print(6 & 3, 6 | 3, 6 ~ 3, 1 << 4, 256 >> 4, ~0, 2.0 | 1)
print(pcall(fn() { return 1.5 | 1 }))
print(pcall(fn() { return {} & 1 }))
"#);
    assert_eq!(out[0], "__band\t__bor\t__bxor\t__shl\t__shr\t__bnot");
    assert_eq!(out[1], "__idiv\t__mod\t__unm\t__concat\t42");
    assert_eq!(out[2], "2\t7\t5\t16\t16\t-1\t3");
    assert!(out[3].starts_with("false") && out[3].contains("no integer representation"), "{}", out[3]);
    assert!(out[4].starts_with("false") && out[4].contains("bitwise operation on a table value"), "{}", out[4]);
}

// ---- 7. NaN -------------------------------------------------------------------

#[test]
fn nan_is_a_real_float() {
    let out = run(r#"
let nan = 0/0
print(nan != nan, nan == nan, rawequal(nan, nan), type(nan), math.type(nan))
print(tostring(nan), tostring(-nan), math.sqrt(-1) != math.sqrt(-1), "${nan}")
print(nan < 1, nan > 1, nan <= nan, 1 < nan, nan < 1.5, 1.5 >= nan)
let t = {}
print(t[nan], pcall(fn() { t[nan] = 1 }))
print(pcall(fn() { return {[0/0] = 1} }))
var n = 0
for i = 1, nan { n++ }
print(n, nan + 1 != nan + 1, math.max(1, 2))
"#);
    assert_eq!(out[0], "true\tfalse\tfalse\tnumber\tfloat");
    assert_eq!(out[1], "nan\tnan\ttrue\tnan");
    assert_eq!(out[2], "false\tfalse\tfalse\tfalse\tfalse\tfalse");
    assert!(out[3].starts_with("nil\tfalse") && out[3].ends_with("table index is NaN"), "{}", out[3]);
    assert!(out[4].starts_with("false") && out[4].ends_with("table index is NaN"), "{}", out[4]);
    assert_eq!(out[5], "0\ttrue\t2");
}

// ---- 8. GC memory safety ----------------------------------------------------

#[test]
fn host_pcall_roots_arguments_of_native_callee() {
    on_big_stack(|| unsafe {
        use umbra::api::*;
        let u = umbra_newstate();
        let src = CString::new(r#"
GSUB = string.gsub
MK = fn() { return ("subject-" .. "ABCDEFGHIJ"):rep(200) }
REPL = fn(c) {
    for i = 1, 400 { let x = { "junk" .. i .. c } }
    return c
}
"#).unwrap();
        assert_eq!(umbra_dostring(u, src.as_ptr()), 0);
        let g = |n: &str| { let c = CString::new(n).unwrap(); umbra_getglobal(u, c.as_ptr()) };
        g("GSUB");
        g("MK");
        assert_eq!(umbra_pcall(u, 0, 1), 0); // the subject's only reference is the host stack
        let pat = CString::new("%u").unwrap();
        umbra_pushstring(u, pat.as_ptr());
        g("REPL");
        assert_eq!(umbra_pcall(u, 3, 2), 0);
        let out = CStr::from_ptr(umbra_tostring(u, -2)).to_string_lossy().into_owned();
        assert_eq!(out, "subject-ABCDEFGHIJ".repeat(200));
        assert_eq!(umbra_tointeger(u, -1), 2000);
        umbra_close(u);
    });
}

#[test]
fn weak_mode_switched_mid_cycle_never_leaves_freed_entries() {
    let out = run(r#"
var mt = { __mode = "v" }
var t = setmetatable({}, mt)
var bad = 0
for round = 1, 800 {
    t[1] = { payload = "MAGIC" }
    mt.__mode = "v"
    for j = 1, 100 { let h = "a" .. j }
    mt.__mode = none
    for j = 1, 200 { let h = "b" .. j }
    let v = t[1]
    if v != none {
        let ok, p = pcall(fn() { return v.payload })
        if not ok or p != "MAGIC" { bad++ }
    }
}
print("bad", bad)
"#);
    assert_eq!(out, ["bad\t0"]);
}

#[test]
fn protos_shared_across_vms_and_borrowed_protos_stay_valid() {
    on_big_stack(|| {
        let src = r#"
let key = "a-constant-string-key-xyz"
let t = {}
t[key] = 42
print(t["a-constant-string-key-xyz"], type(print))
F = fn(x) { return x * 2 + 1 }
"#;
        let (block, errs) = umbra::parse(src);
        assert!(errs.is_empty());
        let proto = umbra::compile(block, None).unwrap();
        for _ in 0..4 {
            let lines = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
            let l2 = lines.clone();
            let mut vm = umbra::vm::Vm::new_with_print(move |s| l2.borrow_mut().push(s));
            vm.exec(&proto).unwrap();
            let junk: Vec<Vec<u8>> = (0..5000).map(|i| vec![0xAB; 32 + i % 200]).collect();
            std::hint::black_box(&junk);
            assert_eq!(*lines.borrow(), ["42\tfunction"]);
        }
        // The VM keeps what it ran: F outlives the borrowed Proto.
        let mut vm = umbra::vm::Vm::new_with_print(|_| {});
        {
            let (block, _) = umbra::parse("F = fn(x) { return x * 2 + 1 }");
            let p = umbra::compile(block, None).unwrap();
            vm.exec(&p).unwrap();
        }
        let junk: Vec<Vec<u8>> = (0..20000).map(|i| vec![(i % 251) as u8; 64 + i % 512]).collect();
        std::hint::black_box(&junk);
        umbra::run_with_vm("assert(F(20) == 41)", &mut vm).unwrap();
    });
}

// ---- 9. natives and coroutines are collectable -------------------------------

#[test]
fn unreachable_suspended_coroutines_are_freed() {
    run_vm(r#"
BASE = 0
fn spawn(n) {
    for i = 1, n {
        let co = coroutine.create(fn(a) { let big = {a, {}, {}}; yield(big); return a })
        coroutine.resume(co, i)
    }
}
"#, |vm| {
        vm.gc_collect();
        let before = vm.gc.live_count();
        umbra::run_with_vm("spawn(2000)", vm).unwrap();
        vm.gc_collect();
        let after = vm.gc.live_count();
        assert!(after < before + 100, "suspended coroutines leaked: {before} -> {after}");
    });
}

#[test]
fn native_closures_are_freed_and_keep_their_upvalues() {
    run_vm(r#"
W = coroutine.wrap(fn() { var i = 0; while true { i++; yield(i) } })
WEAK = setmetatable({}, {__mode = "k"})
fn spawn() {
    WEAK[string.gmatch("abc", "%a")] = true
    WEAK[coroutine.wrap(fn() { yield(1) })] = true
    WEAK[coroutine.create(fn() { yield(1) })] = true
}
"#, |vm| {
        // Unreachable natives and coroutines are collected: their weak-key
        // entries disappear.
        umbra::run_with_vm("spawn()", vm).unwrap();
        vm.gc_collect();
        umbra::run_with_vm("var n = 0 for k in pairs(WEAK) { n++ } assert(n == 0, n)", vm).unwrap();
        // The wrapper is the only reference to its coroutine.
        umbra::run_with_vm("assert(W() == 1)", vm).unwrap();
        vm.gc_collect();
        umbra::run_with_vm("for i = 1, 3000 { let t = {i} } assert(W() == 2) assert(W() == 3)", vm).unwrap();
    });
}

// ---- 10. <close> on return, interpolation ----------------------------------

#[test]
fn return_call_with_close_returns_every_value_then_closes() {
    let out = run(r#"
var log = {}
fn two() { log[#log + 1] = "two"; return 1, 2, 3 }
fn withclose() { let c <close> = {close = fn(self, e) { log[#log + 1] = "close:" .. tostring(e) }}; return two() }
print(withclose())
print(table.concat(log, ","))
fn m() { let c <close> = {close = fn() {}}; return "a", two() }
print(m())
fn bad() { let c <close> = {close = fn() { error("in close", 0) }}; return two() }
print(pcall(bad))
fn nested() {
    let a <close> = {close = fn() { log[#log + 1] = "a" }}
    let b <close> = {close = fn() { log[#log + 1] = "b" }}
    return two()
}
log = {}
print(nested())
print(table.concat(log, ","))
"#);
    assert_eq!(out, ["1\t2\t3", "two,close:nil", "a\t1\t2\t3", "false\tin close", "1\t2\t3", "two,b,a"]);
}

#[test]
fn unwinding_skips_none_and_false_close_values() {
    let out = run(r#"
fn f() { let x <close> = none; let y <close> = false; error("boom", 0) }
print(pcall(f))
"#);
    assert_eq!(out, ["false\tboom"]);
}

#[test]
fn interpolation_stringifies_any_value() {
    let out = run(r#"
var o = setmetatable({}, {__tostring = fn() { return "OBJ" }})
print("v=${true} ${false} ${none} ${o} ${1.5} ${2^63} ${7}")
print("${o}", "a${"x${1}y"}b")
print(pcall(fn() { return "${setmetatable({}, {__tostring = fn() { error("ts", 0) }})}" }))
"#);
    assert_eq!(out, ["v=true false nil OBJ 1.5 9.2233720368548e+18 7", "OBJ\tax1yb", "false\tts"]);
}

// ---- 12. coroutine status ----------------------------------------------------

#[test]
fn resumer_coroutine_status_is_normal() {
    let out = run(r#"
var outer
outer = coroutine.create(fn() {
    var inner = coroutine.create(fn() { print("inner sees", coroutine.status(outer)); yield() })
    coroutine.resume(inner)
    print("back", coroutine.status(outer))
    return coroutine.status(inner)
})
print(coroutine.resume(outer))
print(coroutine.status(outer))
"#);
    assert_eq!(out, ["inner sees\tnormal", "back\trunning", "true\tsuspended", "dead"]);
}

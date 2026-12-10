//! The C API, driven through its `extern "C"` functions as a C host would.
//!
//! Every `unsafe` block calls the API on a state from `umbra_newstate` that
//! is still open, passing strings as `CString`s that outlive the call.
#![allow(non_snake_case)]

use umbra::api;

#[test]
fn api_step_limit_bounds_a_runaway_script() {
    // A real infinite loop: if the budget check were broken, this test
    // would hang the whole test binary rather than fail cleanly.
    use std::ffi::CString;
    let U = api::umbra_newstate();
    // SAFETY: a live state from umbra_newstate; strings are CStrings (see module docs).
    unsafe { api::umbra_set_step_limit(U, 1000) };
    let src = CString::new("while true { }").unwrap();
    // SAFETY: a live state from umbra_newstate; strings are CStrings (see module docs).
    let rc = unsafe { api::umbra_dostring(U, src.as_ptr()) };
    assert_eq!(rc, 1);
    // SAFETY: a live state from umbra_newstate; strings are CStrings (see module docs).
    unsafe { api::umbra_close(U) };
}

#[test]
fn api_step_limit_zero_means_unlimited() {
    use std::ffi::CString;
    let U = api::umbra_newstate();
    // SAFETY: a live state from umbra_newstate; strings are CStrings (see module docs).
    unsafe { api::umbra_set_step_limit(U, 0) };
    let src = CString::new("var i = 0\nwhile i < 5000 { i = i + 1 }").unwrap();
    // SAFETY: a live state from umbra_newstate; strings are CStrings (see module docs).
    let rc = unsafe { api::umbra_dostring(U, src.as_ptr()) };
    assert_eq!(rc, 0);
    // SAFETY: a live state from umbra_newstate; strings are CStrings (see module docs).
    unsafe { api::umbra_close(U) };
}

#[test]
fn api_max_objects_bounds_unbounded_allocation() {
    // A real infinite allocation loop: if the ceiling check were broken,
    // this would hang/exhaust memory rather than fail cleanly.
    use std::ffi::CString;
    let U = api::umbra_newstate();
    // SAFETY: a live state from umbra_newstate; strings are CStrings (see module docs).
    unsafe { api::umbra_set_max_objects(U, 500) };
    // Each new table is kept reachable via `arr`, so these are genuinely
    // live, not garbage the collector could just reclaim each cycle.
    let src = CString::new(
        "let arr = {}
            var i = 0
            while true {
                arr[i] = {1, 2, 3}
                i = i + 1
            }"
    ).unwrap();
    // SAFETY: a live state from umbra_newstate; strings are CStrings (see module docs).
    let rc = unsafe { api::umbra_dostring(U, src.as_ptr()) };
    assert_eq!(rc, 1);
    // SAFETY: a live state from umbra_newstate; strings are CStrings (see module docs).
    unsafe { api::umbra_close(U) };
}

#[test]
fn api_max_objects_zero_means_unlimited() {
    use std::ffi::CString;
    let U = api::umbra_newstate();
    // SAFETY: a live state from umbra_newstate; strings are CStrings (see module docs).
    unsafe { api::umbra_set_max_objects(U, 0) };
    let src = CString::new("var i = 0\nwhile i < 3000 { let junk = {i}\ni = i + 1 }").unwrap();
    // SAFETY: a live state from umbra_newstate; strings are CStrings (see module docs).
    let rc = unsafe { api::umbra_dostring(U, src.as_ptr()) };
    assert_eq!(rc, 0);
    // SAFETY: a live state from umbra_newstate; strings are CStrings (see module docs).
    unsafe { api::umbra_close(U) };
}

#[test]
fn api_pushinteger_roundtrips_full_i64_range() {
    let U = api::umbra_newstate();
    // SAFETY: a live state from umbra_newstate; strings are CStrings (see module docs).
    unsafe { api::umbra_pushinteger(U, i64::MAX) };
    // SAFETY: a live state from umbra_newstate; strings are CStrings (see module docs).
    assert_eq!(unsafe { api::umbra_tointeger(U, -1) }, i64::MAX);
    // SAFETY: a live state from umbra_newstate; strings are CStrings (see module docs).
    unsafe { api::umbra_pushinteger(U, i64::MIN) };
    // SAFETY: a live state from umbra_newstate; strings are CStrings (see module docs).
    assert_eq!(unsafe { api::umbra_tointeger(U, -1) }, i64::MIN);
    // SAFETY: a live state from umbra_newstate; strings are CStrings (see module docs).
    unsafe { api::umbra_close(U) };
}

#[test]
fn api_dostring_and_pcall() {
    use std::ffi::CString;

    let U = api::umbra_newstate();

    let src = CString::new("fn add(a, b) { return a + b }").unwrap();
    // SAFETY: a live state from umbra_newstate; strings are CStrings (see module docs).
    let rc = unsafe { api::umbra_dostring(U, src.as_ptr()) };
    assert_eq!(rc, 0, "dostring failed");

    let name = CString::new("add").unwrap();
    // SAFETY: a live state from umbra_newstate; strings are CStrings (see module docs).
    unsafe { api::umbra_getglobal(U, name.as_ptr()) };
    // SAFETY: a live state from umbra_newstate; strings are CStrings (see module docs).
    unsafe { api::umbra_pushnumber(U, 10.0) };
    // SAFETY: a live state from umbra_newstate; strings are CStrings (see module docs).
    unsafe { api::umbra_pushnumber(U, 32.0) };

    // SAFETY: a live state from umbra_newstate; strings are CStrings (see module docs).
    let rc = unsafe { api::umbra_pcall(U, 2, 1) };
    assert_eq!(rc, 0, "pcall failed");

    // SAFETY: a live state from umbra_newstate; strings are CStrings (see module docs).
    let result = unsafe { api::umbra_tonumber(U, 1) };
    assert_eq!(result, 42.0);

    // SAFETY: a live state from umbra_newstate; strings are CStrings (see module docs).
    unsafe { api::umbra_close(U) };
}

#[test]
fn api_tostring_is_nul_terminated_for_c_hosts() {
    // Read via CStr::from_ptr, exactly how a real C host would, rather than
    // through any length umbra already knows internally.
    use std::ffi::{CStr, CString};

    let U = api::umbra_newstate();
    let src = CString::new(r#"fn greet() { return "hello, umbra!" }"#).unwrap();
    // SAFETY: a live state from umbra_newstate; strings are CStrings (see module docs).
    assert_eq!(unsafe { api::umbra_dostring(U, src.as_ptr()) }, 0);

    let name = CString::new("greet").unwrap();
    // SAFETY: a live state from umbra_newstate; strings are CStrings (see module docs).
    unsafe { api::umbra_getglobal(U, name.as_ptr()) };
    // SAFETY: a live state from umbra_newstate; strings are CStrings (see module docs).
    assert_eq!(unsafe { api::umbra_pcall(U, 0, 1) }, 0);

    // SAFETY: a live state from umbra_newstate; strings are CStrings (see module docs).
    let ptr = unsafe { api::umbra_tostring(U, -1) };
    // SAFETY: a live state from umbra_newstate; strings are CStrings (see module docs).
    let s = unsafe { CStr::from_ptr(ptr) }.to_str().unwrap();
    assert_eq!(s, "hello, umbra!");

    // SAFETY: a live state from umbra_newstate; strings are CStrings (see module docs).
    unsafe { api::umbra_close(U) };
}

#[test]
fn api_pop_and_settop_clamp_extreme_indices() {
    let U = api::umbra_newstate();
    // SAFETY: a live state from umbra_newstate; strings are CStrings (see module docs).
    unsafe { api::umbra_pushnumber(U, 1.0) };
    // SAFETY: a live state from umbra_newstate; strings are CStrings (see module docs).
    unsafe { api::umbra_pop(U, i32::MIN) }; // must not panic
    // SAFETY: a live state from umbra_newstate; strings are CStrings (see module docs).
    assert!(unsafe { api::umbra_gettop(U) } > 0);

    // SAFETY: a live state from umbra_newstate; strings are CStrings (see module docs).
    unsafe { api::umbra_settop(U, i32::MAX) }; // must not try to allocate ~17GB
    // SAFETY: a live state from umbra_newstate; strings are CStrings (see module docs).
    assert!(i64::from(unsafe { api::umbra_gettop(U) }) <= 64 * 1024 * 1024 + 1);

    // SAFETY: a live state from umbra_newstate; strings are CStrings (see module docs).
    unsafe { api::umbra_close(U) };
}

#[test]
fn api_register_cfn() {
    use std::ffi::CString;
    use std::cell::RefCell;

    thread_local! {
        static CALLED_WITH: RefCell<Vec<f64>> = const { RefCell::new(Vec::new()) };
    }

    unsafe extern "C" fn my_fn(U: *mut api::UmbraState) -> std::ffi::c_int {
        // SAFETY: a live state from umbra_newstate; strings are CStrings (see module docs).
        let x = unsafe { api::umbra_tonumber(U, 1) };
        CALLED_WITH.with_borrow_mut(|v| v.push(x));
        // SAFETY: a live state from umbra_newstate; strings are CStrings (see module docs).
        unsafe { api::umbra_pushnumber(U, x * 2.0) };
        1
    }

    let U = api::umbra_newstate();
    let name = CString::new("double_it").unwrap();
    // SAFETY: a live state from umbra_newstate; strings are CStrings (see module docs).
    unsafe { api::umbra_register(U, name.as_ptr(), Some(my_fn)) };

    let src = CString::new("double_it(21)").unwrap();
    // SAFETY: a live state from umbra_newstate; strings are CStrings (see module docs).
    let rc = unsafe { api::umbra_dostring(U, src.as_ptr()) };
    assert_eq!(rc, 0, "dostring failed");

    CALLED_WITH.with_borrow(|v| assert_eq!(*v, [21.0]));
    // SAFETY: a live state from umbra_newstate; strings are CStrings (see module docs).
    unsafe { api::umbra_close(U) };
}

#[test]
fn api_pcall_keeps_closure_upvalues() {
    use std::ffi::CString;

    let U = api::umbra_newstate();
    let src = CString::new("let base = 40\nfn add(n) { return base + n }").unwrap();
    // SAFETY: a live state from umbra_newstate; strings are CStrings (see module docs).
    assert_eq!(unsafe { api::umbra_dostring(U, src.as_ptr()) }, 0);

    let name = CString::new("add").unwrap();
    // SAFETY: a live state from umbra_newstate; strings are CStrings (see module docs).
    unsafe { api::umbra_getglobal(U, name.as_ptr()) };
    // SAFETY: a live state from umbra_newstate; strings are CStrings (see module docs).
    assert_eq!(unsafe { api::umbra_isfunction(U, -1) }, 1);
    // SAFETY: a live state from umbra_newstate; strings are CStrings (see module docs).
    unsafe { api::umbra_pushinteger(U, 2) };
    // SAFETY: a live state from umbra_newstate; strings are CStrings (see module docs).
    assert_eq!(unsafe { api::umbra_pcall(U, 1, 1) }, 0);
    // SAFETY: a live state from umbra_newstate; strings are CStrings (see module docs).
    assert_eq!(unsafe { api::umbra_tointeger(U, -1) }, 42);

    // SAFETY: a live state from umbra_newstate; strings are CStrings (see module docs).
    unsafe { api::umbra_close(U) };
}

#[test]
fn api_pcall_rejects_negative_nargs() {
    use std::ffi::CStr;

    let U = api::umbra_newstate();
    // SAFETY: a live state from umbra_newstate; strings are CStrings (see module docs).
    assert_ne!(unsafe { api::umbra_pcall(U, -1, 0) }, 0);
    // SAFETY: a live state from umbra_newstate; strings are CStrings (see module docs).
    let msg = unsafe { CStr::from_ptr(api::umbra_tostring(U, -1)) }.to_str().unwrap();
    assert!(msg.contains("negative"), "{msg}");
    // SAFETY: a live state from umbra_newstate; strings are CStrings (see module docs).
    unsafe { api::umbra_close(U) };
}

#[test]
fn api_pop_removes_exactly_n_values() {
    let U = api::umbra_newstate();
    // SAFETY: a live state from umbra_newstate; strings are CStrings (see module docs).
    for i in 0..5 { unsafe { api::umbra_pushinteger(U, i) }; }
    // SAFETY: a live state from umbra_newstate; strings are CStrings (see module docs).
    unsafe { api::umbra_pop(U, 2) };
    // SAFETY: a live state from umbra_newstate; strings are CStrings (see module docs).
    assert_eq!(unsafe { api::umbra_gettop(U) }, 3);
    // SAFETY: a live state from umbra_newstate; strings are CStrings (see module docs).
    assert_eq!(unsafe { api::umbra_tointeger(U, -1) }, 2);
    // SAFETY: a live state from umbra_newstate; strings are CStrings (see module docs).
    unsafe { api::umbra_pop(U, 0) };
    // SAFETY: a live state from umbra_newstate; strings are CStrings (see module docs).
    assert_eq!(unsafe { api::umbra_gettop(U) }, 3);
    // SAFETY: a live state from umbra_newstate; strings are CStrings (see module docs).
    unsafe { api::umbra_close(U) };
}

#[test]
fn api_null_strings_are_harmless() {
    let U = api::umbra_newstate();
    // SAFETY: a live state from umbra_newstate; strings are CStrings (see module docs).
    unsafe { api::umbra_pushstring(U, std::ptr::null()) };
    // SAFETY: a live state from umbra_newstate; strings are CStrings (see module docs).
    assert_eq!(unsafe { api::umbra_isnil(U, -1) }, 1);
    // SAFETY: a live state from umbra_newstate; strings are CStrings (see module docs).
    unsafe { api::umbra_getglobal(U, std::ptr::null()) };
    // SAFETY: a live state from umbra_newstate; strings are CStrings (see module docs).
    assert_eq!(unsafe { api::umbra_isnil(U, -1) }, 1);
    // SAFETY: a live state from umbra_newstate; strings are CStrings (see module docs).
    assert_ne!(unsafe { api::umbra_dostring(U, std::ptr::null()) }, 0);
    // SAFETY: a live state from umbra_newstate; strings are CStrings (see module docs).
    unsafe { api::umbra_close(U) };
}

#[test]
fn api_reentrant_dostring_from_a_registered_function() {
    use std::ffi::CString;

    unsafe extern "C" fn reenter(U: *mut api::UmbraState) -> std::ffi::c_int {
        let src = CString::new("inner = inner + 1").unwrap();
        // SAFETY: a live state from umbra_newstate; strings are CStrings (see module docs).
        unsafe { api::umbra_dostring(U, src.as_ptr()) };
        // SAFETY: a live state from umbra_newstate; strings are CStrings (see module docs).
        unsafe { api::umbra_pushinteger(U, 7) };
        1
    }

    let U = api::umbra_newstate();
    let name = CString::new("reenter").unwrap();
    // SAFETY: a live state from umbra_newstate; strings are CStrings (see module docs).
    unsafe { api::umbra_register(U, name.as_ptr(), Some(reenter)) };
    let src = CString::new(
        "inner = 0
            fn outer(x) { let y = x * 2; let r = reenter(); return y + r }
            assert(outer(5) == 17)
            assert(inner == 1)"
    ).unwrap();
    // SAFETY: a live state from umbra_newstate; strings are CStrings (see module docs).
    assert_eq!(unsafe { api::umbra_dostring(U, src.as_ptr()) }, 0);
    // SAFETY: a live state from umbra_newstate; strings are CStrings (see module docs).
    unsafe { api::umbra_close(U) };
}

#[test]
fn api_register_result_count_is_clamped_to_the_frame() {
    use std::ffi::CString;

    unsafe extern "C" fn greedy(U: *mut api::UmbraState) -> std::ffi::c_int {
        // SAFETY: a live state from umbra_newstate; strings are CStrings (see module docs).
        unsafe { api::umbra_pushinteger(U, 1) };
        10
    }

    let U = api::umbra_newstate();
    // SAFETY: a live state from umbra_newstate; strings are CStrings (see module docs).
    unsafe { api::umbra_pushinteger(U, 99) };
    let name = CString::new("greedy").unwrap();
    // SAFETY: a live state from umbra_newstate; strings are CStrings (see module docs).
    unsafe { api::umbra_register(U, name.as_ptr(), Some(greedy)) };
    let src = CString::new("let a, b, c, d = greedy(5, 6)\nassert(a == 5 and b == 6 and c == 1 and d == none)").unwrap();
    // SAFETY: a live state from umbra_newstate; strings are CStrings (see module docs).
    assert_eq!(unsafe { api::umbra_dostring(U, src.as_ptr()) }, 0);
    // SAFETY: a live state from umbra_newstate; strings are CStrings (see module docs).
    assert_eq!(unsafe { api::umbra_gettop(U) }, 1);
    // SAFETY: a live state from umbra_newstate; strings are CStrings (see module docs).
    assert_eq!(unsafe { api::umbra_tointeger(U, 1) }, 99);
    // SAFETY: a live state from umbra_newstate; strings are CStrings (see module docs).
    unsafe { api::umbra_close(U) };
}

#[test]
fn api_setglobal_in_c_fn_does_not_steal_caller_stack() {
    use std::ffi::CString;

    // setglobal pops the value to store; with an empty C frame that pop
    // must not reach below api_base into the host's own stack.
    unsafe extern "C" fn setg(U: *mut api::UmbraState) -> std::ffi::c_int {
        let name = CString::new("g_from_c").unwrap();
        // SAFETY: a live state from umbra_newstate; strings are CStrings (see module docs).
        unsafe { api::umbra_setglobal(U, name.as_ptr()) };
        0
    }

    let U = api::umbra_newstate();
    // SAFETY: a live state from umbra_newstate; strings are CStrings (see module docs).
    unsafe { api::umbra_pushinteger(U, 777) };
    let name = CString::new("setg").unwrap();
    // SAFETY: a live state from umbra_newstate; strings are CStrings (see module docs).
    unsafe { api::umbra_register(U, name.as_ptr(), Some(setg)) };
    let src = CString::new("setg()").unwrap();
    // SAFETY: a live state from umbra_newstate; strings are CStrings (see module docs).
    assert_eq!(unsafe { api::umbra_dostring(U, src.as_ptr()) }, 0);
    // SAFETY: a live state from umbra_newstate; strings are CStrings (see module docs).
    assert_eq!(unsafe { api::umbra_gettop(U) }, 1);
    // SAFETY: a live state from umbra_newstate; strings are CStrings (see module docs).
    assert_eq!(unsafe { api::umbra_tointeger(U, 1) }, 777);
    // SAFETY: a live state from umbra_newstate; strings are CStrings (see module docs).
    unsafe { api::umbra_close(U) };
}

#[test]
fn api_dostring_reports_syntax_errors_as_syntax() {
    use std::ffi::CString;

    let U = api::umbra_newstate();
    let bad = CString::new("this is not valid umbra !!!").unwrap();
    // SAFETY: a live state from umbra_newstate; strings are CStrings (see module docs).
    assert_eq!(unsafe { api::umbra_dostring(U, bad.as_ptr()) },
               api::UmbraStatus::SyntaxError as std::ffi::c_int);
    let good = CString::new("x = 1").unwrap();
    // SAFETY: a live state from umbra_newstate; strings are CStrings (see module docs).
    assert_eq!(unsafe { api::umbra_dostring(U, good.as_ptr()) }, 0);
    let boom = CString::new("error(\"boom\")").unwrap();
    // SAFETY: a live state from umbra_newstate; strings are CStrings (see module docs).
    assert_eq!(unsafe { api::umbra_dostring(U, boom.as_ptr()) },
               api::UmbraStatus::RuntimeError as std::ffi::c_int);
    // SAFETY: a live state from umbra_newstate; strings are CStrings (see module docs).
    unsafe { api::umbra_close(U) };
}

#[test]
fn api_pcall_invokes_callable_tables() {
    use std::ffi::CString;

    let U = api::umbra_newstate();
    let src = CString::new(
        "t = setmetatable({}, {__call = fn(self, x) { return x * 2 }})"
    ).unwrap();
    // SAFETY: a live state from umbra_newstate; strings are CStrings (see module docs).
    assert_eq!(unsafe { api::umbra_dostring(U, src.as_ptr()) }, 0);
    let name = CString::new("t").unwrap();
    // SAFETY: a live state from umbra_newstate; strings are CStrings (see module docs).
    unsafe { api::umbra_getglobal(U, name.as_ptr()) };
    // SAFETY: a live state from umbra_newstate; strings are CStrings (see module docs).
    unsafe { api::umbra_pushinteger(U, 21) };
    // SAFETY: a live state from umbra_newstate; strings are CStrings (see module docs).
    assert_eq!(unsafe { api::umbra_pcall(U, 1, 1) }, 0);
    // SAFETY: a live state from umbra_newstate; strings are CStrings (see module docs).
    assert_eq!(unsafe { api::umbra_tointeger(U, -1) }, 42);
    // SAFETY: a live state from umbra_newstate; strings are CStrings (see module docs).
    unsafe { api::umbra_close(U) };
}

#[test]
fn api_cross_state_reentry_keeps_allocations_on_their_own_vm() {
    use std::ffi::{CStr, CString};

    // A registered fn that runs a script on a *second* state: the outer
    // script's later allocations must stay on the outer VM's GC, not be
    // registered on the inner one and dangle after it collects.
    static mut INNER: *mut api::UmbraState = std::ptr::null_mut();
    unsafe extern "C" fn cross(U: *mut api::UmbraState) -> std::ffi::c_int {
        let src = CString::new("q = 1").unwrap();
        // SAFETY: a live state from umbra_newstate; strings are CStrings (see module docs).
        unsafe { api::umbra_dostring(INNER, src.as_ptr()) };
        // SAFETY: a live state from umbra_newstate; strings are CStrings (see module docs).
        unsafe { api::umbra_pushinteger(U, 1) };
        1
    }

    let outer = api::umbra_newstate();
    let inner = api::umbra_newstate();
    // SAFETY: single-threaded test: INNER is written before any reader runs.
    unsafe { INNER = inner };
    let name = CString::new("cross").unwrap();
    // SAFETY: a live state from umbra_newstate; strings are CStrings (see module docs).
    unsafe { api::umbra_register(outer, name.as_ptr(), Some(cross)) };
    let src = CString::new("v = cross()\ns = tostring(123)").unwrap();
    // SAFETY: a live state from umbra_newstate; strings are CStrings (see module docs).
    assert_eq!(unsafe { api::umbra_dostring(outer, src.as_ptr()) }, 0);
    // Inner state collects: it must not sweep the string the outer VM owns.
    // SAFETY: a live state from umbra_newstate; strings are CStrings (see module docs).
    unsafe { api::umbra_gc_collect(inner) };
    let gname = CString::new("s").unwrap();
    // SAFETY: a live state from umbra_newstate; strings are CStrings (see module docs).
    unsafe { api::umbra_getglobal(outer, gname.as_ptr()) };
    // SAFETY: a live state from umbra_newstate; strings are CStrings (see module docs).
    let s = unsafe { CStr::from_ptr(api::umbra_tostring(outer, -1)) };
    assert_eq!(s.to_str().unwrap(), "123");
    // SAFETY: a live state from umbra_newstate; strings are CStrings (see module docs).
    unsafe { api::umbra_close(inner) };
    // SAFETY: a live state from umbra_newstate; strings are CStrings (see module docs).
    unsafe { api::umbra_close(outer) };
}

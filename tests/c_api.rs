//! The C API, driven through its `extern "C"` functions as a C host would.
//!
//! C API calls go through `api!` (tests/common/capi.rs).
#![allow(non_snake_case)]

#[macro_use]
#[path = "common/capi.rs"]
mod capi;
use capi::tostring;

use umbra::api;

#[test]
fn api_step_limit_bounds_a_runaway_script() {
    // A real infinite loop: if the budget check were broken, this test
    // would hang the whole test binary rather than fail cleanly.
    use std::ffi::CString;
    let U = api::umbra_newstate();
    api!(umbra_set_step_limit(U, 1000));
    let src = CString::new("while true { }").unwrap();
    let rc = api!(umbra_dostring(U, src.as_ptr()));
    assert_eq!(rc, 1);
    api!(umbra_close(U));
}

#[test]
fn api_step_limit_zero_means_unlimited() {
    use std::ffi::CString;
    let U = api::umbra_newstate();
    api!(umbra_set_step_limit(U, 0));
    let src = CString::new("var i = 0\nwhile i < 5000 { i = i + 1 }").unwrap();
    let rc = api!(umbra_dostring(U, src.as_ptr()));
    assert_eq!(rc, 0);
    api!(umbra_close(U));
}

#[test]
fn api_max_objects_bounds_unbounded_allocation() {
    // A real infinite allocation loop: if the ceiling check were broken,
    // this would hang/exhaust memory rather than fail cleanly.
    use std::ffi::CString;
    let U = api::umbra_newstate();
    api!(umbra_set_max_objects(U, 500));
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
    let rc = api!(umbra_dostring(U, src.as_ptr()));
    assert_eq!(rc, 1);
    api!(umbra_close(U));
}

#[test]
fn api_max_objects_zero_means_unlimited() {
    use std::ffi::CString;
    let U = api::umbra_newstate();
    api!(umbra_set_max_objects(U, 0));
    let src = CString::new("var i = 0\nwhile i < 3000 { let junk = {i}\ni = i + 1 }").unwrap();
    let rc = api!(umbra_dostring(U, src.as_ptr()));
    assert_eq!(rc, 0);
    api!(umbra_close(U));
}

#[test]
fn api_pushinteger_roundtrips_full_i64_range() {
    let U = api::umbra_newstate();
    api!(umbra_pushinteger(U, i64::MAX));
    assert_eq!(api!(umbra_tointeger(U, -1)), i64::MAX);
    api!(umbra_pushinteger(U, i64::MIN));
    assert_eq!(api!(umbra_tointeger(U, -1)), i64::MIN);
    api!(umbra_close(U));
}

#[test]
fn api_dostring_and_pcall() {
    use std::ffi::CString;

    let U = api::umbra_newstate();

    let src = CString::new("fn add(a, b) { return a + b }").unwrap();
    let rc = api!(umbra_dostring(U, src.as_ptr()));
    assert_eq!(rc, 0, "dostring failed");

    let name = CString::new("add").unwrap();
    api!(umbra_getglobal(U, name.as_ptr()));
    api!(umbra_pushnumber(U, 10.0));
    api!(umbra_pushnumber(U, 32.0));

    let rc = api!(umbra_pcall(U, 2, 1));
    assert_eq!(rc, 0, "pcall failed");

    let result = api!(umbra_tonumber(U, 1));
    assert_eq!(result, 42.0);

    api!(umbra_close(U));
}

#[test]
fn api_tostring_is_nul_terminated_for_c_hosts() {
    // Read via CStr::from_ptr (tostring), exactly how a real C host would,
    // rather than through any length umbra already knows internally.
    use std::ffi::CString;

    let U = api::umbra_newstate();
    let src = CString::new(r#"fn greet() { return "hello, umbra!" }"#).unwrap();
    assert_eq!(api!(umbra_dostring(U, src.as_ptr())), 0);

    let name = CString::new("greet").unwrap();
    api!(umbra_getglobal(U, name.as_ptr()));
    assert_eq!(api!(umbra_pcall(U, 0, 1)), 0);

    assert_eq!(tostring(U, -1), "hello, umbra!");

    api!(umbra_close(U));
}

#[test]
fn api_pop_and_settop_clamp_extreme_indices() {
    let U = api::umbra_newstate();
    api!(umbra_pushnumber(U, 1.0));
    api!(umbra_pop(U, i32::MIN)); // must not panic
    assert!(api!(umbra_gettop(U)) > 0);

    api!(umbra_settop(U, i32::MAX)); // must not try to allocate ~17GB
    assert!(i64::from(api!(umbra_gettop(U))) <= 64 * 1024 * 1024 + 1);

    api!(umbra_close(U));
}

#[test]
fn api_register_cfn() {
    use std::ffi::CString;
    use std::cell::RefCell;

    thread_local! {
        static CALLED_WITH: RefCell<Vec<f64>> = const { RefCell::new(Vec::new()) };
    }

    unsafe extern "C" fn my_fn(U: *mut api::UmbraState) -> std::ffi::c_int {
        let x = api!(umbra_tonumber(U, 1));
        CALLED_WITH.with_borrow_mut(|v| v.push(x));
        api!(umbra_pushnumber(U, x * 2.0));
        1
    }

    let U = api::umbra_newstate();
    let name = CString::new("double_it").unwrap();
    api!(umbra_register(U, name.as_ptr(), Some(my_fn)));

    let src = CString::new("double_it(21)").unwrap();
    let rc = api!(umbra_dostring(U, src.as_ptr()));
    assert_eq!(rc, 0, "dostring failed");

    CALLED_WITH.with_borrow(|v| assert_eq!(*v, [21.0]));
    api!(umbra_close(U));
}

#[test]
fn api_pcall_keeps_closure_upvalues() {
    use std::ffi::CString;

    let U = api::umbra_newstate();
    let src = CString::new("let base = 40\nfn add(n) { return base + n }").unwrap();
    assert_eq!(api!(umbra_dostring(U, src.as_ptr())), 0);

    let name = CString::new("add").unwrap();
    api!(umbra_getglobal(U, name.as_ptr()));
    assert_eq!(api!(umbra_isfunction(U, -1)), 1);
    api!(umbra_pushinteger(U, 2));
    assert_eq!(api!(umbra_pcall(U, 1, 1)), 0);
    assert_eq!(api!(umbra_tointeger(U, -1)), 42);

    api!(umbra_close(U));
}

#[test]
fn api_pcall_rejects_negative_nargs() {
    let U = api::umbra_newstate();
    assert_ne!(api!(umbra_pcall(U, -1, 0)), 0);
    let msg = tostring(U, -1);
    assert!(msg.contains("negative"), "{msg}");
    api!(umbra_close(U));
}

#[test]
fn api_pop_removes_exactly_n_values() {
    let U = api::umbra_newstate();
    for i in 0..5 { api!(umbra_pushinteger(U, i)); }
    api!(umbra_pop(U, 2));
    assert_eq!(api!(umbra_gettop(U)), 3);
    assert_eq!(api!(umbra_tointeger(U, -1)), 2);
    api!(umbra_pop(U, 0));
    assert_eq!(api!(umbra_gettop(U)), 3);
    api!(umbra_close(U));
}

#[test]
fn api_null_strings_are_harmless() {
    let U = api::umbra_newstate();
    api!(umbra_pushstring(U, std::ptr::null()));
    assert_eq!(api!(umbra_isnil(U, -1)), 1);
    api!(umbra_getglobal(U, std::ptr::null()));
    assert_eq!(api!(umbra_isnil(U, -1)), 1);
    assert_ne!(api!(umbra_dostring(U, std::ptr::null())), 0);
    api!(umbra_close(U));
}

#[test]
fn api_reentrant_dostring_from_a_registered_function() {
    use std::ffi::CString;

    unsafe extern "C" fn reenter(U: *mut api::UmbraState) -> std::ffi::c_int {
        let src = CString::new("inner = inner + 1").unwrap();
        api!(umbra_dostring(U, src.as_ptr()));
        api!(umbra_pushinteger(U, 7));
        1
    }

    let U = api::umbra_newstate();
    let name = CString::new("reenter").unwrap();
    api!(umbra_register(U, name.as_ptr(), Some(reenter)));
    let src = CString::new(
        "inner = 0
            fn outer(x) { let y = x * 2; let r = reenter(); return y + r }
            assert(outer(5) == 17)
            assert(inner == 1)"
    ).unwrap();
    assert_eq!(api!(umbra_dostring(U, src.as_ptr())), 0);
    api!(umbra_close(U));
}

#[test]
fn api_register_result_count_is_clamped_to_the_frame() {
    use std::ffi::CString;

    unsafe extern "C" fn greedy(U: *mut api::UmbraState) -> std::ffi::c_int {
        api!(umbra_pushinteger(U, 1));
        10
    }

    let U = api::umbra_newstate();
    api!(umbra_pushinteger(U, 99));
    let name = CString::new("greedy").unwrap();
    api!(umbra_register(U, name.as_ptr(), Some(greedy)));
    let src = CString::new("let a, b, c, d = greedy(5, 6)\nassert(a == 5 and b == 6 and c == 1 and d == none)").unwrap();
    assert_eq!(api!(umbra_dostring(U, src.as_ptr())), 0);
    assert_eq!(api!(umbra_gettop(U)), 1);
    assert_eq!(api!(umbra_tointeger(U, 1)), 99);
    api!(umbra_close(U));
}

#[test]
fn api_setglobal_in_c_fn_does_not_steal_caller_stack() {
    use std::ffi::CString;

    // setglobal pops the value to store; with an empty C frame that pop
    // must not reach below api_base into the host's own stack.
    unsafe extern "C" fn setg(U: *mut api::UmbraState) -> std::ffi::c_int {
        let name = CString::new("g_from_c").unwrap();
        api!(umbra_setglobal(U, name.as_ptr()));
        0
    }

    let U = api::umbra_newstate();
    api!(umbra_pushinteger(U, 777));
    let name = CString::new("setg").unwrap();
    api!(umbra_register(U, name.as_ptr(), Some(setg)));
    let src = CString::new("setg()").unwrap();
    assert_eq!(api!(umbra_dostring(U, src.as_ptr())), 0);
    assert_eq!(api!(umbra_gettop(U)), 1);
    assert_eq!(api!(umbra_tointeger(U, 1)), 777);
    api!(umbra_close(U));
}

#[test]
fn api_dostring_reports_syntax_errors_as_syntax() {
    use std::ffi::CString;

    let U = api::umbra_newstate();
    let bad = CString::new("this is not valid umbra !!!").unwrap();
    assert_eq!(api!(umbra_dostring(U, bad.as_ptr())),
               api::UmbraStatus::SyntaxError as std::ffi::c_int);
    let good = CString::new("x = 1").unwrap();
    assert_eq!(api!(umbra_dostring(U, good.as_ptr())), 0);
    let boom = CString::new("error(\"boom\")").unwrap();
    assert_eq!(api!(umbra_dostring(U, boom.as_ptr())),
               api::UmbraStatus::RuntimeError as std::ffi::c_int);
    api!(umbra_close(U));
}

#[test]
fn api_pcall_invokes_callable_tables() {
    use std::ffi::CString;

    let U = api::umbra_newstate();
    let src = CString::new(
        "t = setmetatable({}, {__call = fn(self, x) { return x * 2 }})"
    ).unwrap();
    assert_eq!(api!(umbra_dostring(U, src.as_ptr())), 0);
    let name = CString::new("t").unwrap();
    api!(umbra_getglobal(U, name.as_ptr()));
    api!(umbra_pushinteger(U, 21));
    assert_eq!(api!(umbra_pcall(U, 1, 1)), 0);
    assert_eq!(api!(umbra_tointeger(U, -1)), 42);
    api!(umbra_close(U));
}

#[test]
fn api_cross_state_reentry_keeps_allocations_on_their_own_vm() {
    use std::cell::Cell;
    use std::ffi::CString;

    // A registered fn that runs a script on a *second* state: the outer
    // script's later allocations must stay on the outer VM's GC, not be
    // registered on the inner one and dangle after it collects.
    thread_local! {
        static INNER: Cell<*mut api::UmbraState> = const { Cell::new(std::ptr::null_mut()) };
    }
    unsafe extern "C" fn cross(U: *mut api::UmbraState) -> std::ffi::c_int {
        let src = CString::new("q = 1").unwrap();
        api!(umbra_dostring(INNER.get(), src.as_ptr()));
        api!(umbra_pushinteger(U, 1));
        1
    }

    let outer = api::umbra_newstate();
    let inner = api::umbra_newstate();
    INNER.set(inner);
    let name = CString::new("cross").unwrap();
    api!(umbra_register(outer, name.as_ptr(), Some(cross)));
    let src = CString::new("v = cross()\ns = tostring(123)").unwrap();
    assert_eq!(api!(umbra_dostring(outer, src.as_ptr())), 0);
    // Inner state collects: it must not sweep the string the outer VM owns.
    api!(umbra_gc_collect(inner));
    let gname = CString::new("s").unwrap();
    api!(umbra_getglobal(outer, gname.as_ptr()));
    assert_eq!(tostring(outer, -1), "123");
    api!(umbra_close(inner));
    api!(umbra_close(outer));
}

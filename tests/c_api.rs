//! The C API, driven through its `extern "C"` functions as a C host would.
#![allow(non_snake_case)]

use umbra::api;

#[test]
fn api_step_limit_bounds_a_runaway_script() {
    // A real infinite loop: if the budget check were broken, this test
    // would hang the whole test binary rather than fail cleanly.
    use std::ffi::CString;
    let U = api::umbra_newstate();
    unsafe { api::umbra_set_step_limit(U, 1000) };
    let src = CString::new("while true { }").unwrap();
    let rc = unsafe { api::umbra_dostring(U, src.as_ptr()) };
    assert_eq!(rc, 1);
    unsafe { api::umbra_close(U) };
}

#[test]
fn api_step_limit_zero_means_unlimited() {
    use std::ffi::CString;
    let U = api::umbra_newstate();
    unsafe { api::umbra_set_step_limit(U, 0) };
    let src = CString::new("var i = 0\nwhile i < 5000 { i = i + 1 }").unwrap();
    let rc = unsafe { api::umbra_dostring(U, src.as_ptr()) };
    assert_eq!(rc, 0);
    unsafe { api::umbra_close(U) };
}

#[test]
fn api_max_objects_bounds_unbounded_allocation() {
    // A real infinite allocation loop: if the ceiling check were broken,
    // this would hang/exhaust memory rather than fail cleanly.
    use std::ffi::CString;
    let U = api::umbra_newstate();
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
    let rc = unsafe { api::umbra_dostring(U, src.as_ptr()) };
    assert_eq!(rc, 1);
    unsafe { api::umbra_close(U) };
}

#[test]
fn api_max_objects_zero_means_unlimited() {
    use std::ffi::CString;
    let U = api::umbra_newstate();
    unsafe { api::umbra_set_max_objects(U, 0) };
    let src = CString::new("var i = 0\nwhile i < 3000 { let junk = {i}\ni = i + 1 }").unwrap();
    let rc = unsafe { api::umbra_dostring(U, src.as_ptr()) };
    assert_eq!(rc, 0);
    unsafe { api::umbra_close(U) };
}

#[test]
fn api_pushinteger_roundtrips_full_i64_range() {
    let U = api::umbra_newstate();
    unsafe { api::umbra_pushinteger(U, i64::MAX) };
    assert_eq!(unsafe { api::umbra_tointeger(U, -1) }, i64::MAX);
    unsafe { api::umbra_pushinteger(U, i64::MIN) };
    assert_eq!(unsafe { api::umbra_tointeger(U, -1) }, i64::MIN);
    unsafe { api::umbra_close(U) };
}

#[test]
fn api_dostring_and_pcall() {
    use std::ffi::CString;

    let U = api::umbra_newstate();

    let src = CString::new("fn add(a, b) { return a + b }").unwrap();
    let rc = unsafe { api::umbra_dostring(U, src.as_ptr()) };
    assert_eq!(rc, 0, "dostring failed");

    let name = CString::new("add").unwrap();
    unsafe { api::umbra_getglobal(U, name.as_ptr()) };
    unsafe { api::umbra_pushnumber(U, 10.0) };
    unsafe { api::umbra_pushnumber(U, 32.0) };

    let rc = unsafe { api::umbra_pcall(U, 2, 1) };
    assert_eq!(rc, 0, "pcall failed");

    let result = unsafe { api::umbra_tonumber(U, 1) };
    assert_eq!(result, 42.0);

    unsafe { api::umbra_close(U) };
}

#[test]
fn api_tostring_is_nul_terminated_for_c_hosts() {
    // Read via CStr::from_ptr, exactly how a real C host would, rather than
    // through any length umbra already knows internally.
    use std::ffi::{CStr, CString};

    let U = api::umbra_newstate();
    let src = CString::new(r#"fn greet() { return "hello, umbra!" }"#).unwrap();
    assert_eq!(unsafe { api::umbra_dostring(U, src.as_ptr()) }, 0);

    let name = CString::new("greet").unwrap();
    unsafe { api::umbra_getglobal(U, name.as_ptr()) };
    assert_eq!(unsafe { api::umbra_pcall(U, 0, 1) }, 0);

    let ptr = unsafe { api::umbra_tostring(U, -1) };
    let s = unsafe { CStr::from_ptr(ptr) }.to_str().unwrap();
    assert_eq!(s, "hello, umbra!");

    unsafe { api::umbra_close(U) };
}

#[test]
fn api_pop_and_settop_clamp_extreme_indices() {
    let U = api::umbra_newstate();
    unsafe { api::umbra_pushnumber(U, 1.0) };
    unsafe { api::umbra_pop(U, i32::MIN) }; // must not panic
    assert!(unsafe { api::umbra_gettop(U) } > 0);

    unsafe { api::umbra_settop(U, i32::MAX) }; // must not try to allocate ~17GB
    assert!(unsafe { api::umbra_gettop(U) } as i64 <= 64 * 1024 * 1024 + 1);

    unsafe { api::umbra_close(U) };
}

#[test]
fn api_register_cfn() {
    use std::ffi::CString;
    use std::sync::{Arc, Mutex};

    static CALLED_WITH: std::sync::OnceLock<Arc<Mutex<Vec<f64>>>> =
        std::sync::OnceLock::new();
    let log = Arc::new(Mutex::new(Vec::new()));
    CALLED_WITH.get_or_init(|| log.clone());

    unsafe extern "C" fn my_fn(U: *mut api::UmbraState) -> std::ffi::c_int {
        let x = unsafe { api::umbra_tonumber(U, 1) };
        CALLED_WITH.get().unwrap().lock().unwrap().push(x);
        unsafe { api::umbra_pushnumber(U, x * 2.0) };
        1
    }

    let U = api::umbra_newstate();
    let name = CString::new("double_it").unwrap();
    unsafe { api::umbra_register(U, name.as_ptr(), Some(my_fn)) };

    let src = CString::new("double_it(21)").unwrap();
    let rc = unsafe { api::umbra_dostring(U, src.as_ptr()) };
    assert_eq!(rc, 0, "dostring failed");

    assert_eq!(*CALLED_WITH.get().unwrap().lock().unwrap(), vec![21.0]);
    unsafe { api::umbra_close(U) };
}

#[test]
fn api_pcall_keeps_closure_upvalues() {
    use std::ffi::CString;

    let U = api::umbra_newstate();
    let src = CString::new("let base = 40\nfn add(n) { return base + n }").unwrap();
    assert_eq!(unsafe { api::umbra_dostring(U, src.as_ptr()) }, 0);

    let name = CString::new("add").unwrap();
    unsafe { api::umbra_getglobal(U, name.as_ptr()) };
    assert_eq!(unsafe { api::umbra_isfunction(U, -1) }, 1);
    unsafe { api::umbra_pushinteger(U, 2) };
    assert_eq!(unsafe { api::umbra_pcall(U, 1, 1) }, 0);
    assert_eq!(unsafe { api::umbra_tointeger(U, -1) }, 42);

    unsafe { api::umbra_close(U) };
}

#[test]
fn api_pcall_rejects_negative_nargs() {
    use std::ffi::CStr;

    let U = api::umbra_newstate();
    assert_ne!(unsafe { api::umbra_pcall(U, -1, 0) }, 0);
    let msg = unsafe { CStr::from_ptr(api::umbra_tostring(U, -1)) }.to_str().unwrap();
    assert!(msg.contains("negative"), "{msg}");
    unsafe { api::umbra_close(U) };
}

#[test]
fn api_pop_removes_exactly_n_values() {
    let U = api::umbra_newstate();
    for i in 0..5 { unsafe { api::umbra_pushinteger(U, i) }; }
    unsafe { api::umbra_pop(U, 2) };
    assert_eq!(unsafe { api::umbra_gettop(U) }, 3);
    assert_eq!(unsafe { api::umbra_tointeger(U, -1) }, 2);
    unsafe { api::umbra_pop(U, 0) };
    assert_eq!(unsafe { api::umbra_gettop(U) }, 3);
    unsafe { api::umbra_close(U) };
}

#[test]
fn api_null_strings_are_harmless() {
    let U = api::umbra_newstate();
    unsafe { api::umbra_pushstring(U, std::ptr::null()) };
    assert_eq!(unsafe { api::umbra_isnil(U, -1) }, 1);
    unsafe { api::umbra_getglobal(U, std::ptr::null()) };
    assert_eq!(unsafe { api::umbra_isnil(U, -1) }, 1);
    assert_ne!(unsafe { api::umbra_dostring(U, std::ptr::null()) }, 0);
    unsafe { api::umbra_close(U) };
}

#[test]
fn api_reentrant_dostring_from_a_registered_function() {
    use std::ffi::CString;

    unsafe extern "C" fn reenter(U: *mut api::UmbraState) -> std::ffi::c_int {
        let src = CString::new("inner = inner + 1").unwrap();
        unsafe { api::umbra_dostring(U, src.as_ptr()) };
        unsafe { api::umbra_pushinteger(U, 7) };
        1
    }

    let U = api::umbra_newstate();
    let name = CString::new("reenter").unwrap();
    unsafe { api::umbra_register(U, name.as_ptr(), Some(reenter)) };
    let src = CString::new(
        "inner = 0
            fn outer(x) { let y = x * 2; let r = reenter(); return y + r }
            assert(outer(5) == 17)
            assert(inner == 1)"
    ).unwrap();
    assert_eq!(unsafe { api::umbra_dostring(U, src.as_ptr()) }, 0);
    unsafe { api::umbra_close(U) };
}

#[test]
fn api_register_result_count_is_clamped_to_the_frame() {
    use std::ffi::CString;

    unsafe extern "C" fn greedy(U: *mut api::UmbraState) -> std::ffi::c_int {
        unsafe { api::umbra_pushinteger(U, 1) };
        10
    }

    let U = api::umbra_newstate();
    unsafe { api::umbra_pushinteger(U, 99) };
    let name = CString::new("greedy").unwrap();
    unsafe { api::umbra_register(U, name.as_ptr(), Some(greedy)) };
    let src = CString::new("let a, b, c, d = greedy(5, 6)\nassert(a == 5 and b == 6 and c == 1 and d == none)").unwrap();
    assert_eq!(unsafe { api::umbra_dostring(U, src.as_ptr()) }, 0);
    assert_eq!(unsafe { api::umbra_gettop(U) }, 1);
    assert_eq!(unsafe { api::umbra_tointeger(U, 1) }, 99);
    unsafe { api::umbra_close(U) };
}

#[test]
fn api_setglobal_in_c_fn_does_not_steal_caller_stack() {
    use std::ffi::CString;

    // setglobal pops the value to store; with an empty C frame that pop
    // must not reach below api_base into the host's own stack.
    unsafe extern "C" fn setg(U: *mut api::UmbraState) -> std::ffi::c_int {
        let name = CString::new("g_from_c").unwrap();
        unsafe { api::umbra_setglobal(U, name.as_ptr()) };
        0
    }

    let U = api::umbra_newstate();
    unsafe { api::umbra_pushinteger(U, 777) };
    let name = CString::new("setg").unwrap();
    unsafe { api::umbra_register(U, name.as_ptr(), Some(setg)) };
    let src = CString::new("setg()").unwrap();
    assert_eq!(unsafe { api::umbra_dostring(U, src.as_ptr()) }, 0);
    assert_eq!(unsafe { api::umbra_gettop(U) }, 1);
    assert_eq!(unsafe { api::umbra_tointeger(U, 1) }, 777);
    unsafe { api::umbra_close(U) };
}

#[test]
fn api_dostring_reports_syntax_errors_as_syntax() {
    use std::ffi::CString;

    let U = api::umbra_newstate();
    let bad = CString::new("this is not valid umbra !!!").unwrap();
    assert_eq!(unsafe { api::umbra_dostring(U, bad.as_ptr()) },
               api::UmbraStatus::SyntaxError as std::ffi::c_int);
    let good = CString::new("x = 1").unwrap();
    assert_eq!(unsafe { api::umbra_dostring(U, good.as_ptr()) }, 0);
    let boom = CString::new("error(\"boom\")").unwrap();
    assert_eq!(unsafe { api::umbra_dostring(U, boom.as_ptr()) },
               api::UmbraStatus::RuntimeError as std::ffi::c_int);
    unsafe { api::umbra_close(U) };
}

#[test]
fn api_pcall_invokes_callable_tables() {
    use std::ffi::CString;

    let U = api::umbra_newstate();
    let src = CString::new(
        "t = setmetatable({}, {__call = fn(self, x) { return x * 2 }})"
    ).unwrap();
    assert_eq!(unsafe { api::umbra_dostring(U, src.as_ptr()) }, 0);
    let name = CString::new("t").unwrap();
    unsafe { api::umbra_getglobal(U, name.as_ptr()) };
    unsafe { api::umbra_pushinteger(U, 21) };
    assert_eq!(unsafe { api::umbra_pcall(U, 1, 1) }, 0);
    assert_eq!(unsafe { api::umbra_tointeger(U, -1) }, 42);
    unsafe { api::umbra_close(U) };
}

#[test]
fn api_cross_state_reentry_keeps_allocations_on_their_own_vm() {
    use std::ffi::{CStr, CString};

    // A registered fn that runs a script on a *second* state: without
    // CURRENT_VM save/restore, the outer script's later allocations are
    // registered on the inner VM's GC and dangle after it collects.
    static mut INNER: *mut api::UmbraState = std::ptr::null_mut();
    unsafe extern "C" fn cross(U: *mut api::UmbraState) -> std::ffi::c_int {
        let src = CString::new("q = 1").unwrap();
        unsafe { api::umbra_dostring(INNER, src.as_ptr()) };
        unsafe { api::umbra_pushinteger(U, 1) };
        1
    }

    let outer = api::umbra_newstate();
    let inner = api::umbra_newstate();
    unsafe { INNER = inner };
    let name = CString::new("cross").unwrap();
    unsafe { api::umbra_register(outer, name.as_ptr(), Some(cross)) };
    let src = CString::new("v = cross()\ns = tostring(123)").unwrap();
    assert_eq!(unsafe { api::umbra_dostring(outer, src.as_ptr()) }, 0);
    // Inner state collects: it must not sweep the string the outer VM owns.
    unsafe { api::umbra_gc_collect(inner) };
    let gname = CString::new("s").unwrap();
    unsafe { api::umbra_getglobal(outer, gname.as_ptr()) };
    let s = unsafe { CStr::from_ptr(api::umbra_tostring(outer, -1)) };
    assert_eq!(s.to_str().unwrap(), "123");
    unsafe { api::umbra_close(inner) };
    unsafe { api::umbra_close(outer) };
}

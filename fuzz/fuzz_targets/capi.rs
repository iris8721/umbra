//! (c) The C API under random call sequences: stack manipulation, type
//! queries, globals, dostring/pcall (including re-entrant calls from
//! registered C functions), limits and collection. Checks the documented
//! stack effects and that no call panics or corrupts memory.
#![no_main]
use std::ffi::{CStr, CString, c_int};

use libfuzzer_sys::fuzz_target;
use umbra::api::*;

const SNIPPETS: &[&str] = &[
    "x = 1",
    "x = (x or 0) + 1",
    "function_value = fn(a, b) { return a, b, a }",
    "error(\"boom\")",
    "error({code = 1})",
    "t = {1, 2, 3, k = \"v\"}",
    "s = string.rep(\"ab\", 100)",
    "co = coroutine.wrap(fn() { yield(1) yield(2) })",
    "while true { }",
    "local x = ",
    "for i = 1, 100 { t = {i, t} }",
    "setmetatable(_G or {}, {})",
    "echo(1, 2, 3)",
    "reenter(\"x = 5\")",
    "print(pcall(fail))",
    "bad()",
    "g = fn() { return echo(reenter(\"return 1\")) }",
    "collectgarbage = none",
    "return 1, 2, 3",
];

const NAMES: &[&str] = &["x", "t", "s", "co", "function_value", "g", "echo", "fail", "nope", "print", ""];

struct In<'a> {
    d: &'a [u8],
    p: usize,
}

impl In<'_> {
    fn byte(&mut self) -> u8 {
        let b = self.d.get(self.p).copied().unwrap_or(0);
        self.p += 1;
        b
    }
    fn i64(&mut self) -> i64 {
        let mut b = [0u8; 8];
        for x in &mut b { *x = self.byte(); }
        i64::from_le_bytes(b)
    }
    fn idx(&mut self) -> c_int {
        self.byte() as i8 as c_int % 12
    }
    fn done(&self) -> bool {
        self.p >= self.d.len()
    }
}

unsafe extern "C" fn echo(u: *mut UmbraState) -> c_int {
    unsafe { umbra_gettop(u) }
}

unsafe extern "C" fn fail(_u: *mut UmbraState) -> c_int {
    -1
}

// Claims more results than it pushed.
unsafe extern "C" fn bad(u: *mut UmbraState) -> c_int {
    unsafe { umbra_pushinteger(u, 7) };
    100
}

// Re-enters the API from inside a C function.
unsafe extern "C" fn reenter(u: *mut UmbraState) -> c_int {
    unsafe {
        let s = umbra_tostring(u, 1);
        if s.is_null() {
            umbra_getglobal(u, c"echo".as_ptr());
            umbra_pushinteger(u, 1);
            umbra_pcall(u, 1, -1);
        } else {
            let owned = CStr::from_ptr(s).to_owned();
            umbra_dostring(u, owned.as_ptr());
        }
        umbra_settop(u, 2);
        umbra_gettop(u)
    }
}

fuzz_target!(init: umbra_fuzz::install_panic_hook(), |data: &[u8]| {
    let mut inp = In { d: data, p: 0 };
    let u = umbra_newstate();
    let names: Vec<CString> = NAMES.iter().map(|n| CString::new(*n).unwrap()).collect();
    let snippets: Vec<CString> = SNIPPETS.iter().map(|s| CString::new(*s).unwrap()).collect();
    unsafe {
        umbra_set_step_limit(u, 100_000);
        umbra_register(u, c"echo".as_ptr(), Some(echo));
        umbra_register(u, c"fail".as_ptr(), Some(fail));
        umbra_register(u, c"bad".as_ptr(), Some(bad));
        umbra_register(u, c"reenter".as_ptr(), Some(reenter));
        let mut ops = 0;
        while !inp.done() && ops < 400 {
            ops += 1;
            let top = umbra_gettop(u);
            assert!(top >= 0);
            match inp.byte() % 26 {
                0 => { umbra_pushnil(u); assert_eq!(umbra_gettop(u), top + 1); }
                1 => { umbra_pushnumber(u, f64::from_bits(inp.i64() as u64)); assert_eq!(umbra_gettop(u), top + 1); }
                2 => {
                    let n = inp.i64();
                    umbra_pushinteger(u, n);
                    assert_eq!(umbra_gettop(u), top + 1);
                    assert_eq!(umbra_tointeger(u, -1), n);
                    assert_eq!(umbra_type(u, -1), 2);
                }
                3 => { umbra_pushboolean(u, inp.byte() as c_int); assert_eq!(umbra_type(u, -1), 1); }
                4 => {
                    let len = inp.byte() as usize % 16;
                    let bytes: Vec<u8> = (0..len).map(|_| inp.byte().max(1)).collect();
                    let c = CString::new(bytes).unwrap();
                    umbra_pushstring(u, c.as_ptr());
                    let back = umbra_tostring(u, -1);
                    assert!(!back.is_null());
                    assert_eq!(CStr::from_ptr(back).to_string_lossy(), c.to_string_lossy());
                }
                5 => {
                    let n = inp.byte() as c_int % 5;
                    umbra_pop(u, n);
                    assert_eq!(umbra_gettop(u), (top - n).max(0));
                }
                6 => {
                    let i = inp.idx();
                    umbra_settop(u, i);
                    // umbra.h: a negative idx pops -idx values (unlike Lua's settop).
                    if i >= 0 { assert_eq!(umbra_gettop(u), i); } else { assert_eq!(umbra_gettop(u), (top + i).max(0)); }
                }
                7 => {
                    let i = inp.idx();
                    let ty = umbra_type(u, i);
                    assert!((0..=7).contains(&ty));
                    let _ = (umbra_isnumber(u, i), umbra_isstring(u, i), umbra_isnil(u, i), umbra_isfunction(u, i));
                    let _ = (umbra_tonumber(u, i), umbra_tointeger(u, i), umbra_toboolean(u, i));
                    let s = umbra_tostring(u, i);
                    assert_eq!(s.is_null(), ty != 4);
                    if !s.is_null() { let _ = CStr::from_ptr(s).to_bytes().len(); }
                }
                8 => {
                    let n = &names[inp.byte() as usize % names.len()];
                    umbra_getglobal(u, n.as_ptr());
                    assert_eq!(umbra_gettop(u), top + 1);
                }
                9 => {
                    let n = &names[inp.byte() as usize % names.len()];
                    umbra_setglobal(u, n.as_ptr());
                    assert_eq!(umbra_gettop(u), (top - 1).max(0));
                }
                10 | 11 => {
                    let s = &snippets[inp.byte() as usize % snippets.len()];
                    let rc = umbra_dostring(u, s.as_ptr());
                    assert!((0..=2).contains(&rc));
                    // Success leaves the stack alone; failure pushes the error.
                    assert_eq!(umbra_gettop(u), top + (rc != 0) as c_int, "dostring {s:?} rc {rc}");
                }
                12 => {
                    let len = inp.byte() as usize % 48;
                    let bytes: Vec<u8> = (0..len).map(|_| inp.byte().max(1)).collect();
                    let c = CString::new(bytes).unwrap();
                    let rc = umbra_dostring(u, c.as_ptr());
                    assert!((0..=2).contains(&rc));
                }
                13 | 14 => {
                    let nargs = inp.byte() as c_int % 4;
                    let nres = inp.byte() as c_int % 5 - 1;
                    let rc = umbra_pcall(u, nargs, nres);
                    assert!((0..=2).contains(&rc));
                    if rc == 0 && nres >= 0 {
                        assert_eq!(umbra_gettop(u), top - nargs - 1 + nres);
                    }
                }
                15 => umbra_gc_collect(u),
                16 => {
                    let n = &names[inp.byte() as usize % 4];
                    umbra_register(u, n.as_ptr(), Some(echo));
                }
                // Never 0 (unlimited): the snippets include `while true { }`.
                17 => umbra_set_step_limit(u, (inp.byte() as u64 + 1) * 1000),
                18 => umbra_set_max_objects(u, if inp.byte() % 2 == 0 { 0 } else { 2000 + inp.byte() as usize * 100 }),
                19 => umbra_gc_setstep(u, inp.byte() as usize * 10),
                20 => { let _ = umbra_gc_livecount(u); }
                21 => {
                    // Call a registered C function directly through pcall.
                    let n = [c"echo", c"fail", c"bad", c"reenter"][inp.byte() as usize % 4];
                    umbra_getglobal(u, n.as_ptr());
                    umbra_pushinteger(u, 1);
                    umbra_pushstring(u, c"x = 2".as_ptr());
                    let rc = umbra_pcall(u, 2, -1);
                    assert!((0..=2).contains(&rc));
                }
                22 => umbra_pushstring(u, std::ptr::null()),
                23 => umbra_getglobal(u, std::ptr::null()),
                24 => umbra_setglobal(u, std::ptr::null()),
                _ => {
                    let rc = umbra_dostring(u, std::ptr::null());
                    assert_eq!(rc, 1);
                }
            }
        }
        umbra_close(u);
    }
});

// Regression tests for standard-library bugs: each script used to crash,
// hang, corrupt memory or return a wrong result.

mod common;

fn run(src: &str) -> Vec<String> {
    common::run_capture(src).unwrap_or_else(|e| panic!("script failed: {e}\n{src}"))
}

#[test]
fn sort_comparator_clearing_table_keeps_elements_alive() {
    let out = run(r#"
let N = 200
var t = {}
for i = 1, N { t[i] = { id = i, tag = "element-" .. i } }
var calls = 0
table.sort(t, fn(a, b) {
    calls++
    if calls == 1 { for i = 1, N { t[i] = none } }
    var junk = {}
    for j = 1, 200 { junk[j] = "junk" .. j .. "-" .. calls }
    return (a.id or 0) < (b.id or 0)
})
for i = 1, 20000 { let g = { i } }
var ok = true
for i = 1, N { if t[i].id != i or t[i].tag != "element-" .. i { ok = false } }
print(ok)
"#);
    assert_eq!(out, ["true"]);
}

#[test]
fn sort_errors_are_script_errors() {
    let out = run(r#"
print(pcall(table.sort, {3, 1, 2}, fn(a, b) { error("boom") }))
var t = {}
for i = 1, 100 { t[i] = (i * 7919) % 101 }
@ an inconsistent comparator may or may not be detected, but never crashes
let ok, e = pcall(table.sort, t, fn(a, b) { return true })
print(ok == false or ok == true)
print(pcall(table.sort, {1, "x"}))
print(1 + 1)
"#);
    assert!(out[0].starts_with("false") && out[0].contains("boom"), "{out:?}");
    assert_eq!(out[1], "true");
    assert!(out[2].starts_with("false") && out[2].contains("compare"), "{out:?}");
    assert_eq!(out[3], "2");
}

#[test]
fn sort_native_paths() {
    let out = run(r#"
let a = {5, -3, 9, 0, 1 << 50, -(1 << 50)}
table.sort(a)
print(table.concat(a, ","))
let b = {2.5, -1.5, 0.25}
table.sort(b)
print(table.concat(b, ","))
let c = {3, 1.5, 2}
table.sort(c)
print(table.concat(c, ","))
let d = {"pear", "apple", "fig"}
table.sort(d)
print(table.concat(d, ","))
"#);
    assert_eq!(out, [
        "-1125899906842624,-3,0,5,9,1125899906842624",
        "-1.5,0.25,2.5",
        "1.5,2,3",
        "apple,fig,pear",
    ]);
}

#[test]
fn unpack_extreme_init_position() {
    let out = run(r#"
print(string.unpack("b", "\x05", math.mininteger))
print(pcall(string.unpack, "b", "\x05", math.maxinteger))
print(pcall(string.unpack, "c" .. "99999999999999999999", "abc"))
print(pcall(string.packsize, "c9223372036854775807c9223372036854775807"))
print(pcall(string.pack, "c60000000c60000000", "a", "b"))
print("alive")
"#);
    assert_eq!(out[0], "5\t2");
    assert!(out[1].starts_with("false"), "{out:?}");
    assert!(out[2].starts_with("false"), "{out:?}");
    assert!(out[3].starts_with("false"), "{out:?}");
    assert!(out[4].starts_with("false") && out[4].contains("too large"), "{out:?}");
    assert_eq!(out[5], "alive");
}

#[test]
fn file_read_huge_count() {
    let path = std::env::temp_dir().join(format!("umbra_stdlib_read_{}.txt", std::process::id()));
    std::fs::write(&path, "hello").unwrap();
    let p = path.to_string_lossy().replace('\\', "/");
    let out = run(&format!(r#"
let f = io.open("{p}", "r")
print(f:read(1 << 62))
print(f:read(1 << 62))
f:close()
"#));
    std::fs::remove_file(&path).ok();
    assert_eq!(out, ["hello", "nil"]);
}

#[test]
fn rep_empty_and_oversized() {
    let out = run(r#"
print(#string.rep("", math.maxinteger))
print(#string.rep("", 1 << 40, ""))
print(pcall(string.rep, "", math.maxinteger, "x"))
print(pcall(string.rep, "ab", 1 << 62))
print(string.rep("ab", 3, "-"))
"#);
    assert_eq!(out[0], "0");
    assert_eq!(out[1], "0");
    assert!(out[2].starts_with("false") && out[2].contains("too large"), "{out:?}");
    assert!(out[3].starts_with("false") && out[3].contains("too large"), "{out:?}");
    assert_eq!(out[4], "ab-ab-ab");
}

#[test]
fn ipairs_stops_at_maxinteger_and_uses_index() {
    let out = run(r#"
let t = {}
t[-(1 << 47)] = "wrapped"
let f = ipairs(t)
print(f(t, (1 << 47) - 1))
print(f(t, math.maxinteger))
let p = setmetatable({}, { __index = fn(_, k) { if k <= 3 { return k * 10 } } })
var s = ""
for i, v in ipairs(p) { s = s .. i .. "=" .. v .. " " }
print(s)
"#);
    assert_eq!(out, ["nil", "nil", "1=10 2=20 3=30 "]);
}

#[test]
fn pairs_honors_dunder_pairs() {
    let out = run(r#"
let t = setmetatable({}, { __pairs = fn(x) {
    return fn(_, k) { if k == none { return 1, "one" } }, x, none
} })
for k, v in pairs(t) { print(k, v) }
"#);
    assert_eq!(out, ["1\tone"]);
}

#[test]
fn getmetatable_of_string() {
    let out = run(r#"
let mt = getmetatable("abc")
print(mt.__index == string, getmetatable("x") == mt, ("abc"):upper())
"#);
    assert_eq!(out, ["true\ttrue\tABC"]);
}

#[test]
fn xpcall_failing_handler() {
    let out = run(r#"
print(xpcall(fn() { error("orig") }, fn(m) { error("handler-broke") }))
print(xpcall(fn() { error("orig") }, fn(m) { return "handled" }))
"#);
    assert!(out[0].starts_with("false") && out[0].contains("handler-broke") && !out[0].contains("orig"), "{out:?}");
    assert_eq!(out[1], "false\thandled");
}

#[test]
fn require_cycle_is_an_error() {
    // require resolves relative to the working directory (the package root
    // under cargo test); names are unique to this test.
    let a = "__stdlib_test_cyc_a";
    let b = "__stdlib_test_cyc_b";
    std::fs::write(format!("{a}.umbra"), format!("require(\"{b}\")\nreturn 1\n")).unwrap();
    std::fs::write(format!("{b}.umbra"), format!("require(\"{a}\")\nreturn 2\n")).unwrap();
    let out = common::run_capture(&format!(r#"
let ok, e = pcall(require, "{a}")
print(ok)
print(e)
"#));
    std::fs::remove_file(format!("{a}.umbra")).ok();
    std::fs::remove_file(format!("{b}.umbra")).ok();
    let out = out.unwrap();
    assert_eq!(out[0], "false");
    assert!(out[1].contains("loop or previous error loading module"), "{out:?}");
}

#[test]
fn os_time_rejects_out_of_bound_fields() {
    let out = run(r#"
print(pcall(os.time, { year = math.maxinteger, month = 1, day = 1 }))
print(pcall(os.time, { year = 2000, month = math.mininteger, day = 1 }))
print(os.time({ year = 1970, month = 1, day = 2, hour = 0 }))
"#);
    assert!(out[0].starts_with("false") && out[0].contains("out-of-bound"), "{out:?}");
    assert!(out[1].starts_with("false") && out[1].contains("out-of-bound"), "{out:?}");
    assert_eq!(out[2], "86400");
}

#[test]
fn next_accepts_integral_float_key() {
    let out = run(r#"
let t = {10, 20, 30}
print(next(t, 1.0))
print(next(t, 3.0))
"#);
    assert_eq!(out, ["2\t20", "nil"]);
}

#[test]
fn traceback_not_stale_after_pcall() {
    let out = run(r#"
let function_that_fails = fn() { error("x") }
pcall(function_that_fails)
xpcall(function_that_fails, fn(m) { return m })
print(string.find(debug.traceback(), "in main chunk", 1, true) != none)
"#);
    assert_eq!(out, ["true"]);
}

//! Regression tests for bugs found by the property tests, the fuzzers and
//! the Lua differential tester (see fuzz/README in the main README's Tests
//! section). Expected values are Lua 5.4's. Tests for bugs whose fix lives
//! in a file outside the fuzzing harness are `#[ignore]`d until fixed; run
//! them with `cargo test --test prop_regressions -- --include-ignored`.

mod common;

use common::*;

#[test]
#[ignore = "open bug: parser.rs parse_primary drops the parentheses, so (f()) keeps every result"]
fn parenthesized_call_truncates_to_one_value() {
    assert_output(
        "fn f() { return 1, 2 }
fn g() { return (f()) }
fn h(...) { return (...) }
print((f()))
print(g())
print(h(1, 2))
print(#{(f())})
print((string.gsub(\"a\", \"a\", \"b\")))",
        &["1", "1", "1", "1", "b"],
    );
}

#[test]
#[ignore = "open bug: interp.rs Op::Mod computes float % as x - floor(x/y)*y instead of Lua's fmod-based rule"]
fn float_modulo_follows_lua_fmod_rule() {
    assert_output(
        "print(5 % math.huge, -5 % math.huge, 5 % -math.huge, -5 % -math.huge)
print(1e17 % 3.0, -0.0 % 1, 1e308 % 1e-308)
print(5.5 % -2, -5.5 % 2, 0.3 % 0.1, math.huge % 2)",
        &[
            "5.0\tinf\t-inf\t-5.0",
            "1.0\t-0.0\t3.4984455462456e-309",
            "-0.5\t0.5\t0.1\tnan",
        ],
    );
}

#[test]
#[ignore = "open bug: value.rs canonical NaN (CANON_NAN) is a signaling NaN and as_float hands it to libm as-is; MSVC pow(sNaN, 0) is NaN"]
fn pow_with_nan_operand_follows_c_pow() {
    // C99 pow: pow(x, ±0) is 1 for any x, pow(1, y) is 1 for any y.
    assert_output("let n = 0/0\nprint(n ^ 0, 1 ^ n, n ^ 0.0)", &["1.0\t1.0\t1.0"]);
}

#[test]
#[ignore = "open bug: stdlib/format.rs '%f' prints NaN with Rust's Display (\"NaN\"); every other path prints \"nan\""]
fn format_f_prints_nan_like_tostring() {
    assert_output("let n = 0/0\nprint(string.format(\"%f|%.2f|%e|%g\", n, n, n, n), tostring(n))",
        &["nan|nan|nan|nan\tnan"]);
}

#[test]
#[ignore = "open bug: vm/ops.rs str_to_number trims with str::trim (Unicode White_Space); Lua skips only C isspace"]
fn tonumber_trims_only_c_whitespace() {
    assert_output(
        "print(tonumber(\"\\u{a0}0\"), tonumber(\"\\u{2003}5\"), tonumber(\"5\\u{85}\"), tonumber(\"\\v7\\f\"))",
        &["nil\tnil\tnil\t7"],
    );
}

#[test]
#[ignore = "open bug: lexer.rs rejects hex integer literals over 16 digits (BadNumber); Lua wraps them modulo 2^64"]
fn long_hex_literals_wrap() {
    assert_output(
        "print(0x10000000000000000, 0x1ffffffffffffffff, 0xAAAAAa0a0aa00aAa0)",
        &["0\t-1\t-6148925729313609056"],
    );
}

#[test]
#[ignore = "open bug: storing under a nil key is silently dropped (Op::SetTable / Table::raw_set), and rawset accepts nil and NaN keys (stdlib/base.rs)"]
fn nil_key_store_is_an_error() {
    let out = capture(
        "let t = {}
var k = none
print(pcall(fn() { t[k] = 1 }))
print(pcall(fn() { t[k] = none }))
print(pcall(rawset, t, none, 1))
print(pcall(rawset, t, 0/0, 1))
print(next(t))",
    );
    assert_eq!(out.len(), 5, "{out:?}");
    for line in &out[..2] {
        assert!(line.starts_with("false") && line.contains("index is nil"), "{line}");
    }
    assert!(out[2].starts_with("false") && out[2].contains("index is nil"), "{}", out[2]);
    assert!(out[3].starts_with("false") && out[3].contains("index is NaN"), "{}", out[3]);
    assert_eq!(out[4], "nil");
}

#[test]
#[ignore = "open bug: Op::SetTable raises 'table index is NaN' before consulting __newindex; Lua calls the metamethod for an absent key"]
fn newindex_sees_nan_key() {
    assert_output(
        "let t = setmetatable({}, {__newindex = fn(t, k, v) { print(k != k, v) }})
t[0/0] = 2",
        &["true\t2"],
    );
}

#[test]
fn next_after_clearing_the_current_key() {
    // Lua allows assigning nil to the current field during a traversal.
    let walk = |setup: &str| {
        format!(
            "let t = {{}}
{setup}
let out = {{}}
var i = 0
var k = next(t)
while k != none {{
    out[#out + 1] = tostring(k)
    if i % 2 == 0 {{ t[k] = none }}
    i = i + 1
    k = next(t, k)
    if i > 10 {{ break }}
}}
table.sort(out)
print(table.concat(out, \" \"))"
        )
    };
    assert_output(&walk("t[1] = 1\nt[2] = 2\nt[3] = 0"), &["1 2 3"]);
    assert_output(&walk("t[3] = 0\nt[1.5] = 0"), &["1.5 3"]);
}

#[test]
fn pairs_terminates_on_mixed_tables() {
    assert_output(
        "let t = {1, 2, x = 3}
t[10] = 4
var n = 0
for k, v in pairs(t) {
    n = n + 1
    if n > 10 { break }
}
print(n)",
        &["4"],
    );
}

#[test]
fn length_is_a_border_after_out_of_order_fill() {
    // Keys past the array's end used to stay in the hash part forever, so
    // #t stopped at the array and table.insert overwrote t[2].
    assert_output(
        "let t = {}
for i = 5, 1, -1 { t[i] = i }
print(#t)
table.insert(t, 6)
print(#t, t[2], t[6])
let u = {}
u[3] = 3
u[1] = 1
u[2] = 2
print(#u)",
        &["5", "6\t2\t6", "3"],
    );
}

#[test]
fn pairs_allows_assigning_and_clearing_existing_fields() {
    // Lua: during a traversal, existing fields may be assigned or cleared.
    assert_output(
        "let t = {1, 2, 3, x = 1, y = 2, z = 3}
t[10] = 10
t[2.5] = 4
var n = 0
var sum = 0
for k, v in pairs(t) {
    n = n + 1
    sum = sum + v
    if n % 2 == 0 { t[k] = none } else { t[k] = v * 100 }
}
var left = 0
for k, v in pairs(t) { left = left + 1 }
print(n, sum, left)",
        &["8\t26\t4"],
    );
}

#[test]
#[ignore = "open bug: stdlib/table.rs table.remove truncates the array part to n-1, dropping elements past the border"]
fn table_remove_keeps_elements_past_the_border() {
    // #t may be 1 or 3 here; either way exactly one of t[1], t[3] goes.
    assert_output(
        "let t = {1, 2, 3}
t[2] = none
table.remove(t)
var left = 0
if t[1] != none { left = left + 1 }
if t[3] != none { left = left + 1 }
print(left)",
        &["1"],
    );
}

#[test]
#[ignore = "open bug: parser.rs parse_table_constructor returns through `self.eat(..)?` without restoring ternary_depth, so parse_expr's `ternary_depth -= 1` underflows (debug builds panic)"]
fn lex_error_inside_table_in_ternary_branch_does_not_panic() {
    // Found by the `compile` fuzzer.
    for src in ["x = a ? {1, \"unterminated", "x = a ? {1; 0x} : 2", "x = a ? {[1] = 2, \"\\q\"} : b"] {
        let (_, errs) = umbra::parse(src);
        assert!(!errs.is_empty(), "{src}");
    }
}

#[test]
#[ignore = "open bug: vm/interp.rs numeric for: an integer start with a float step keeps the first value an integer (Lua converts all three to float)"]
fn float_step_makes_the_loop_float() {
    // Found by the differential tester.
    assert_output(
        "for i = 1, 2, 0.5 { print(i, math.type(i)) }",
        &["1.0\tfloat", "1.5\tfloat", "2.0\tfloat"],
    );
}

#[test]
#[ignore = "open bug: vm/interp.rs numeric for with integer start/step and an infinite float limit overflows the counter into inf and never stops (Lua clips the limit to maxinteger/mininteger)"]
fn integer_loop_with_infinite_limit_stops_at_the_integer_range() {
    // Found by the differential tester.
    assert_output(
        "var n = 0
for i = math.maxinteger - 1, math.huge { n = n + 1 if n > 5 { break } }
print(n)
n = 0
for i = math.mininteger, -math.huge, math.mininteger { n = n + 1 if n > 5 { break } }
print(n)
n = 0
for i = math.mininteger, math.huge, math.maxinteger { n = n + 1 if n > 5 { break } }
print(n)",
        &["2", "1", "3"],
    );
}

#[test]
#[ignore = "open bug: stdlib/string.rs string.sub treats a missing start index as 1 (Lua: 'number expected, got no value'), and string.find rejects an explicit nil init (Lua: optional)"]
fn string_sub_and_find_optional_arguments() {
    // Found by the differential tester.
    let out = capture(
        "print(pcall(string.sub, \"abc\"))
print(pcall(string.sub, \"abc\", none, 2))
print(pcall(string.find, \"abc\", \"b\", none))",
    );
    assert!(out[0].starts_with("false") && out[1].starts_with("false"), "{out:?}");
    assert_eq!(out[2], "true\t2\t2");
}

#[test]
#[ignore = "open bug: stdlib arity checks: type(), math.type(), rawequal(x) and setmetatable(t) succeed where Lua raises 'bad argument'"]
fn missing_required_arguments_are_errors() {
    // Found by the differential tester (math.type of a call returning nothing).
    for call in ["type()", "math.type()", "rawequal(1)", "setmetatable({})"] {
        let out = capture(&format!("print(pcall(fn() {{ return {call} }}))"));
        assert!(out[0].starts_with("false"), "{call}: {out:?}");
    }
}

#[test]
#[ignore = "open divergence: stdlib/math.rs math.max/math.min coerce numeric strings and reject other strings; Lua 5.4 compares the arguments with `<`"]
fn math_max_compares_like_less_than() {
    // Found by the differential tester.
    let out = capture(
        "print(pcall(math.max, 3, \"12\"))
print(math.max(\"a\", \"b\"), math.min(\"a\", \"b\"))",
    );
    assert!(out[0].starts_with("false"), "{out:?}");
    assert_eq!(out[1], "b\ta");
}

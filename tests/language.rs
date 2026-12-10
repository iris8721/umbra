//! Language behaviour that needs generated sources, timing, or richer
//! assertions than a golden script can express.

mod common;

use common::*;
use umbra::run;

#[test]
fn vm_type_errors_carry_line_numbers() {
    let e = run("let x = none\nprint(1)\nlet y = x + 1").unwrap_err();
    assert!(e.starts_with("[string \"...\"]:3:"), "expected source:line prefix, got: {e}");
}

#[test]
fn table_constructor_past_fifty_positional_fields() {
    let items: Vec<String> = (1..=120).map(|i| i.to_string()).collect();
    assert_output(
        &format!("let t = {{ {} }}\nprint(#t, t[50], t[51], t[100], t[101], t[120])", items.join(", ")),
        &["120\t50\t51\t100\t101\t120"],
    );
}

#[test]
fn many_constants_still_compile_correctly() {
    // More string constants than the 7-bit RK operand can address: the
    // extras must be loaded through a register rather than aliased.
    let mut src = String::from("let t = {}\n");
    for i in 1..=300 { src.push_str(&format!("t.k{i} = {i}\n")); }
    src.push_str("print(t.k1, t.k129, t.k200, t.k300)");
    assert_output(&src, &["1\t129\t200\t300"]);
}

#[test]
fn too_many_registers_is_a_compile_error() {
    let mut src = String::new();
    for i in 1..=140 { src.push_str(&format!("let v{i} = {i}\n")); }
    assert!(run(&src).unwrap_err().contains("registers"));
}

#[test]
fn too_many_locals_is_compile_error_not_panic() {
    // Regression: 256+ names in one declaration overflowed the u8
    // register field and panicked instead of erroring.
    let names: Vec<String> = (1..=256).map(|i| format!("v{i}")).collect();
    let src = format!("let {} = 1", names.join(","));
    assert!(run(&src).unwrap_err().contains("too many registers"));

    let targets: Vec<String> = (1..=256).map(|i| format!("v{i}")).collect();
    let src = format!("{} = 1", targets.join(","));
    assert!(run(&src).unwrap_err().contains("too many registers"));
}

#[test]
fn oversized_table_constructor_is_compile_error() {
    // Regression: SetList's batch operand is a u8; >255 batches of 50
    // wrapped it to 0 and the VM panicked on (c - 1) * 50.
    let items: Vec<String> = (1..=12800).map(|i| i.to_string()).collect();
    let src = format!("let t = {{{}}}", items.join(","));
    assert!(run(&src).unwrap_err().contains("table constructor too large"));
}

#[test]
fn jump_past_sbx_range_is_compile_error() {
    // Regression: an if-body longer than the signed 16-bit jump range
    // silently truncated the offset and executed the block anyway.
    let body = "  x = x + 1\n".repeat(33000);
    let src = format!("var x = 0\nif x == 1 {{\n{body}}}\nprint(x)");
    assert!(run(&src).unwrap_err().contains("jump out of range"));
}

#[test]
fn parse_deep_nesting_errors_instead_of_overflowing() {
    let parens = format!("print({}1{})", "(".repeat(5000), ")".repeat(5000));
    assert!(run(&parens).is_err());
    let chain = format!("let x = {}1", "1+".repeat(5000));
    assert!(run(&chain).is_err());
    let blocks = format!("if true {{ {} print(1) {}", "{ ".repeat(5000), "}".repeat(5000));
    assert!(run(&blocks).is_err());
    // Reasonable nesting still works.
    assert_output(
        &format!("print({}1{})", "(".repeat(50), ")".repeat(50)),
        &["1"],
    );
}

#[test]
fn do_block_is_a_scope() {
    assert_output(r#"
var a = "outer"
do { var a = "inner"; print(a) }
print(a)
do { let c <close> = {close = fn() { print("closed") }}; print("in") }
print("out")
"#, &["inner", "outer", "in", "closed", "out"]);
    let e = run_err("{ var a = 1 }\nprint(1)");
    assert!(e.contains("use 'do { ... }'"), "{e}");
    assert_eq!(e.lines().count(), 1, "recovery must not cascade: {e}");
}

#[test]
fn let_bindings_are_immutable_through_closures() {
    for src in [
        "let x = 1 fn f() { x = 2 }",
        "let x = 1 fn f() { fn g() { x = 2 } }",
        "let x = 1 fn f() { x += 1 }",
        "let x = 1 var f = fn() { x++ }",
        "let fn g() { return 1 } g = 5",
        "let fn g() { return 1 } fn h() { g = 5 }",
        "let {p} = {p = 1} fn m() { p = 2 }",
        "let {p} = {p = 1} p += 1",
    ] {
        let e = run_err(src);
        assert!(e.contains("cannot assign to immutable 'let' binding"), "{src}: {e}");
    }
    assert_output(r#"
var fn g() { return 1 }
g = 5
var {p} = {p = 1}
fn m() { p = 2 }
m()
let fn fact(n) { return n <= 1 ? 1 : n * fact(n - 1) }
let x = 7
fn rx() { return x }
print(g, p, fact(5), rx())
"#, &["5\t2\t120\t7"]);
}

#[test]
fn interpolation_errors_point_at_the_real_position() {
    let e = run_err("var n = 1\nprint(\"ok\",\n  \"bad ${n +}\")");
    assert!(e.starts_with("line 3:") && e.contains("column 10"), "{e}");
    let e = run_err("print(\"a${}b\")");
    assert!(e.contains("expression inside '${}'") && e.contains("column 11"), "{e}");
    let e = run_err("print(\"${1 2}\")");
    assert!(e.contains("unexpected '2'"), "{e}");
}

#[test]
fn table_sort_10k_is_not_quadratic() {
    // An already-sorted 10k array must not degenerate; Rust's sort is
    // O(n log n) worst case. This just checks it completes quickly.
    let start = std::time::Instant::now();
    run(r#"let t = {}
for i = 1, 10000 { t[i] = i }
table.sort(t)
table.sort(t, fn(a, b) { return a < b })
print(t[1], t[10000])"#).unwrap();
    assert!(start.elapsed().as_secs() < 10);
}

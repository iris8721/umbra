// Guard for the threaded interpreter (src/vm/threaded.rs): every handler
// must reach the next one through a sibling call (`jmp`). One that compiles
// to a `call` instead leaves a native frame behind for each instruction it
// runs, until the chain returns to run_inner, which only happens on a
// fallback to the match loop or a GC/budget checkpoint. HOT runs 200k
// iterations through the fast paths of every handler family (and the
// out-of-line bodies that resume by tail call) without allocating or
// falling back, so a lost tail call overflows the small stack. Its locals
// avoid names nested functions use: those get boxed, and every NewCell
// allocates. COLD covers the allocating and fallback paths, whose frequent
// returns would hide a lost tail call; tools/asm_check.py checks those
// handlers' machine code instead. Builds without threaded dispatch run both
// scripts through the match loop.

mod common;

const HOT: &str = r##"
let V = {}
V.__index = V
fn V:get() { return self.x }
let o = setmetatable({x = 1, y = 2}, V)
let plain = {x = 1, n = 0}
let arr = {}
for i = 1, 64 { arr[i] = i }
fn add3(a, b, c) { return a + b + c }
fn down(n) { if n == 0 { return 0 } return down(n - 1) }
fn iter(lim, n) { if n < lim { return n + 1 } }
fn counter() { var c = 0 return || { c += 1 return c } }
let tick = counter()
var up = 0
let bump = || { up = up + 1 }
let str = "abc"
G = 0
var s = 0
var f = 0.0
var flag = false
for i = 1, 200000 {
    let k = i % 64 + 1
    arr[k] = arr[k] + 1 - 1
    s += (i * 3 - i // 2 + (i & 7) - (i | 1) + (i ~ 3) + (i << 1 >> 1) - ~i - -i) % 1000
    s += k < 32 and 1 or 2
    if i <= 5 or i >= 199995 or i == 777 or i > 100 { s += 1 }
    if not flag and k != i { s += 1 }
    plain.n = plain.n + 1
    o.y = o.y + o:get()
    s += add3(i, k, 1) + down(3)
    for j in iter, 2, 0 { s += j }
    for x = 0.5, 1.0, 0.5 { f += x }
    s += #str + #arr + tick() + math.abs(-1)
    bump()
    G = G + 1
    f = f * 0.5 + i / 2
    if s > 1000000000 { s = s % 1000 }
}
print(s, G, up, math.floor(f), plain.n, o.y)
"##;

const COLD: &str = r##"
fn count(...) { return select("#", ...) }
fn pack(...) { let t = {...} return #t }
let V = {}
V.__index = V
V.__add = fn(a, b) { return setmetatable({x = a.x + b.x}, V) }
let D = setmetatable({}, {__index = fn(t, k) { return 7 }, __newindex = fn(t, k, v) { rawset(t, k, v * 2) }})
let o = setmetatable({x = 1}, V)
var s = 0
for i = 1, 2000 {
    let r = {x = i, y = "k" .. i, z = "${i}!", 1, 2}
    s += r.x + #r.y + #r.z + count(1, 2, i) + pack(i, i) + (o + o).x + D.missing
    D[i] = i
    s += D[i] + (select(2, pcall(fn() { error("x") })) == nil and 0 or 1)
    let co = coroutine.wrap(fn(a) { let b = yield(a + 1) return b * 2 })
    s += co(1) + co(5)
    let u = {3, 1, 2}
    table.sort(u, |a, b| a > b)
    s += u[1] + 2 ^ 2 // 1
    for k, v in pairs({1, 2, 3}) { s += k * v }
}
print(s)
"##;

fn run_on_small_stack(src: &'static str) -> Vec<String> {
    std::thread::Builder::new()
        .stack_size(256 << 10)
        .spawn(move || common::run_capture(src))
        .unwrap()
        .join()
        .unwrap()
        .unwrap()
}

#[test]
fn fast_paths_run_in_constant_native_stack() {
    assert_eq!(run_on_small_stack(HOT), ["116514030\t200000\t200000\t200000\t200000\t200002"]);
}

#[test]
fn fallback_paths_run_in_constant_native_stack() {
    assert_eq!(run_on_small_stack(COLD), ["6116786.0"]);
}

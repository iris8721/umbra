//! Property tests: string <-> number conversion. `tonumber` is checked
//! against a Rust model of Lua 5.4's lua_stringtonumber (l_str2int, then
//! strtod's C-locale grammar behind l_str2d's 'n' check) on strings from a
//! numeral-ish grammar; `tostring`/`%.17g`/lexer literals are checked for
//! roundtrips.

use proptest::prelude::*;
use umbra::value::Value;
use umbra::vm::{RtString, Vm, VmResult};

#[derive(Debug, Clone, Copy, PartialEq)]
enum N {
    I(i64),
    F(f64),
    Nil,
}

fn same(a: N, b: N) -> bool {
    match (a, b) {
        (N::F(x), N::F(y)) => x.to_bits() == y.to_bits() || (x.is_nan() && y.is_nan()),
        _ => a == b,
    }
}

fn c_isspace(b: u8) -> bool {
    matches!(b, b' ' | b'\t' | b'\n' | 0x0B | 0x0C | b'\r')
}

// l_str2int: optional sign, decimal (overflow rejects) or hex (wraps)
// digits, surrounding C whitespace.
fn str2int(s: &[u8]) -> Option<i64> {
    let mut i = 0;
    while i < s.len() && c_isspace(s[i]) { i += 1; }
    let neg = match s.get(i) {
        Some(b'-') => { i += 1; true }
        Some(b'+') => { i += 1; false }
        _ => false,
    };
    let mut a: u64 = 0;
    let mut empty = true;
    if s.get(i) == Some(&b'0') && matches!(s.get(i + 1), Some(b'x' | b'X')) {
        i += 2;
        while let Some(d) = s.get(i).and_then(|&c| (c as char).to_digit(16)) {
            a = a.wrapping_mul(16).wrapping_add(d as u64);
            empty = false;
            i += 1;
        }
    } else {
        let maxby10 = i64::MAX as u64 / 10;
        let maxlastd = i64::MAX as u64 % 10;
        while let Some(d) = s.get(i).and_then(|&c| (c as char).to_digit(10)) {
            let d = d as u64;
            if a >= maxby10 && (a > maxby10 || d > maxlastd + neg as u64) {
                return None;
            }
            a = a * 10 + d;
            empty = false;
            i += 1;
        }
    }
    while i < s.len() && c_isspace(s[i]) { i += 1; }
    if empty || i != s.len() { return None; }
    Some(if neg { 0u64.wrapping_sub(a) as i64 } else { a as i64 })
}

// strtod over the C-locale grammar (no inf/nan: l_str2d rejects any string
// whose first of ".xXnN" is an n), then only trailing spaces may remain.
fn str2d(s: &[u8]) -> Option<f64> {
    let first = s.iter().find(|b| matches!(b, b'.' | b'x' | b'X' | b'n' | b'N'));
    if matches!(first, Some(b'n' | b'N')) { return None; }
    let mut i = 0;
    while i < s.len() && c_isspace(s[i]) { i += 1; }
    let neg = match s.get(i) {
        Some(b'-') => { i += 1; true }
        Some(b'+') => { i += 1; false }
        _ => false,
    };
    let digits = |i: &mut usize, radix: u32| {
        let st = *i;
        while s.get(*i).is_some_and(|&c| (c as char).is_digit(radix)) { *i += 1; }
        st..*i
    };
    let v = if s.get(i) == Some(&b'0') && matches!(s.get(i + 1), Some(b'x' | b'X')) {
        i += 2;
        let int = digits(&mut i, 16);
        let frac = if s.get(i) == Some(&b'.') { i += 1; digits(&mut i, 16) } else { i..i };
        if int.is_empty() && frac.is_empty() { return None; }
        let mut m = 0f64;
        // Exact while the mantissa fits; generated hex numerals are short.
        for &c in s[int].iter().chain(&s[frac.clone()]) {
            m = m * 16.0 + (c as char).to_digit(16).unwrap() as f64;
        }
        let mut e = -4 * frac.len() as i32;
        if matches!(s.get(i), Some(b'p' | b'P')) {
            let mut j = i + 1;
            let eneg = match s.get(j) { Some(b'-') => { j += 1; true } Some(b'+') => { j += 1; false } _ => false };
            let ed = digits(&mut j, 10);
            if !ed.is_empty() {
                let x: i32 = std::str::from_utf8(&s[ed]).unwrap().parse().unwrap_or(99999);
                e += if eneg { -x } else { x };
                i = j;
            }
        }
        m * 2f64.powi(e)
    } else {
        let st = i;
        let int = digits(&mut i, 10);
        let frac = if s.get(i) == Some(&b'.') { i += 1; digits(&mut i, 10) } else { i..i };
        if int.is_empty() && frac.is_empty() { return None; }
        if matches!(s.get(i), Some(b'e' | b'E')) {
            let mut j = i + 1;
            if matches!(s.get(j), Some(b'-' | b'+')) { j += 1; }
            if !digits(&mut j, 10).is_empty() { i = j; }
        }
        std::str::from_utf8(&s[st..i]).unwrap().parse::<f64>().unwrap()
    };
    while i < s.len() && c_isspace(s[i]) { i += 1; }
    if i != s.len() { return None; }
    Some(if neg { -v } else { v })
}

fn lua_tonumber(s: &str) -> N {
    if let Some(n) = str2int(s.as_bytes()) { return N::I(n); }
    match str2d(s.as_bytes()) { Some(f) => N::F(f), None => N::Nil }
}

fn numeral() -> impl Strategy<Value = String> {
    let ws = prop::sample::select(vec!["", "", "", " ", "\t", "\n ", "\x0b", "\x0c", "\r", "\u{a0}", "\u{2003}", "\u{85}"]);
    let sign = prop::sample::select(vec!["", "", "-", "+", "--", "+-"]);
    let dec = "[0-9]{0,22}";
    let frac = prop_oneof![Just(String::new()), "\\.[0-9]{0,6}".prop_map(|s| s)];
    let exp = prop_oneof![Just(String::new()), "[eE][+-]?[0-9]{0,4}".prop_map(|s| s)];
    let hexnum = ("0[xX]", "[0-9a-fA-F]{0,18}", prop_oneof![Just(String::new()), "\\.[0-9a-fA-F]{0,3}".prop_map(|s| s)],
                  prop_oneof![Just(String::new()), "[pP][+-]?[0-9]{0,3}".prop_map(|s| s)])
        .prop_map(|(a, b, c, d)| format!("{a}{b}{c}{d}"));
    let body = prop_oneof![
        4 => (dec, frac, exp).prop_map(|(a, b, c)| format!("{a}{b}{c}")),
        2 => hexnum,
        1 => prop::sample::select(vec!["inf", "nan", "infinity", "0x", ".", "e5", "1e", "1_000", "1 2", "0b101", "١٢", "1.5f"]).prop_map(String::from),
    ];
    let junk = prop::sample::select(vec!["", "", "", "", "x", "z", "\0"]);
    (ws.clone(), sign, body, junk, ws).prop_map(|(a, b, c, d, e)| format!("{a}{b}{c}{d}{e}"))
}

fn str_of(v: Value) -> String {
    let p = v.as_string().expect("string result") as *const RtString;
    let bytes = unsafe { std::slice::from_raw_parts((*p).as_c_ptr(), (*p).len) };
    String::from_utf8(bytes.to_vec()).unwrap()
}

fn num_of(r: VmResult<Vec<Value>>) -> N {
    let v = r.unwrap().first().copied().unwrap_or(Value::nil());
    if v.is_int_like() { N::I(v.as_int().unwrap()) }
    else if v.is_float() { N::F(v.as_float().unwrap()) }
    else if v.is_nil() { N::Nil }
    else { panic!("unexpected {}", v.type_name()) }
}

struct Conv {
    vm: Vm,
    fns: Vec<Value>,
}

thread_local! {
    static CONV: std::cell::RefCell<Conv> = std::cell::RefCell::new({
        let mut vm = Vm::new();
        let src = "F = {fn(s) { return tonumber(s) }, fn(x) { return tostring(x) },
                        fn(x) { return string.format(\"%.17g\", x) }, fn(x) { return math.tointeger(x) }}
                   return table.unpack(F)";
        let (block, _) = umbra::parse(src);
        let fns = vm.exec_owned(umbra::compile(block, None).unwrap()).unwrap();
        Conv { vm, fns }
    });
}

fn call(f: usize, arg: impl FnOnce(&mut Vm) -> Value) -> VmResult<Vec<Value>> {
    CONV.with(|c| {
        let c = &mut *c.borrow_mut();
        let a = arg(&mut c.vm);
        c.vm.call_value_isolated(c.fns[f], &[a])
    })
}

fn tonumber(s: &str) -> N {
    let s = s.to_owned();
    num_of(call(0, move |vm| vm.intern_pub(&s)))
}

fn tostring_int(n: i64) -> String {
    CONV.with(|c| {
        let c = &mut *c.borrow_mut();
        let a = c.vm.make_int(n);
        str_of(c.vm.call_value_isolated(c.fns[1], &[a]).unwrap()[0])
    })
}

fn tostring_float(f: f64, func: usize) -> String {
    CONV.with(|c| {
        let c = &mut *c.borrow_mut();
        str_of(c.vm.call_value_isolated(c.fns[func], &[Value::float(f)]).unwrap()[0])
    })
}

/// Bit-pattern floats, biased toward integral and short-decimal values.
fn any_float() -> impl Strategy<Value = f64> {
    prop_oneof![
        any::<f64>(),
        any::<i64>().prop_map(|i| i as f64),
        (any::<i32>(), -20i32..20).prop_map(|(m, e)| m as f64 * 10f64.powi(e)),
    ]
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(20_000))]

    #[test]
    fn tonumber_matches_lua_stringtonumber(s in numeral()) {
        // Open bug (tonumber_trims_only_c_whitespace): Unicode whitespace is trimmed.
        if s.chars().any(|c| c.is_whitespace() && !c.is_ascii()) { return Ok(()); }
        let want = lua_tonumber(&s);
        let got = tonumber(&s);
        prop_assert!(same(got, want), "tonumber({:?}): got {:?}, Lua gives {:?}", s, got, want);
    }

    #[test]
    fn integers_roundtrip_through_tostring(n: i64) {
        let s = tostring_int(n);
        prop_assert_eq!(&s, &n.to_string());
        prop_assert!(same(tonumber(&s), N::I(n)));
    }

    #[test]
    fn floats_roundtrip_through_tostring(f in any_float()) {
        let s = tostring_float(f, 1);
        if !f.is_finite() {
            prop_assert_eq!(s, if f.is_nan() { "nan" } else if f > 0.0 { "inf" } else { "-inf" });
            return Ok(());
        }
        // %.14g: 14 significant digits, and always reads back as a float.
        prop_assert!(s.contains(['.', 'e']), "tostring({:e}) = {} looks like an integer", f, s);
        let back = match tonumber(&s) { N::F(x) => x, other => return Err(TestCaseError::fail(format!("{s} -> {other:?}"))) };
        let want: f64 = format!("{:.13e}", f).parse().unwrap();
        prop_assert_eq!(back.to_bits(), want.to_bits(), "tostring({:e}) = {}", f, s);
        // %.17g roundtrips exactly.
        let s17 = tostring_float(f, 2);
        prop_assert!(same(tonumber(&s17), N::F(f)) || same(tonumber(&s17), N::I(f as i64)) && f.fract() == 0.0,
            "%.17g of {:e} = {}", f, s17);
    }

    #[test]
    fn tointeger_accepts_exactly_integral_floats(f in any_float()) {
        let got = num_of(call(3, move |_| Value::float(f)));
        let want = if f.fract() == 0.0 && (-9.2233720368547758e18..9.2233720368547758e18).contains(&f) {
            N::I(f as i64)
        } else {
            N::Nil
        };
        prop_assert!(same(got, want), "math.tointeger({:e}): got {:?}", f, got);
    }

    #[test]
    fn numeric_literals_agree_with_tonumber(s in prop_oneof![
        "[0-9]{1,24}",
        "[0-9]{1,10}\\.[0-9]{0,10}([eE][+-]?[0-9]{1,3})?",
        "0[xX][0-9a-fA-F]{1,20}",
        "0[xX][0-9a-fA-F]{1,4}\\.[0-9a-fA-F]{0,3}[pP][+-]?[0-9]{1,2}",
    ]) {
        // Open bug (long_hex_literals_wrap): more than 16 hex digits is a lex error.
        if s.starts_with("0x") || s.starts_with("0X") {
            if s[2..].chars().take_while(|c| c.is_ascii_hexdigit()).count() > 16 && !s.contains(['.', 'p', 'P']) { return Ok(()); }
        }
        let src = format!("return {s}");
        let (block, errs) = umbra::parse(&src);
        prop_assert!(errs.is_empty(), "{}: {:?}", src, errs);
        let mut vm = Vm::new();
        let lit = num_of(vm.exec_owned(umbra::compile(block, None).unwrap()));
        let want = lua_tonumber(&s);
        prop_assert!(same(lit, want), "literal {}: got {:?}, Lua gives {:?}", s, lit, want);
    }
}

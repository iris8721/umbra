//! Arithmetic, comparison and concatenation semantics shared by both
//! dispatch loops.

use super::*;

pub(crate) fn coerce_to_concat_str(v: Value) -> String {
    // SAFETY: `v` is a string [live].
    if v.is_string() { unsafe { string_ref(v) }.to_owned() }
    else { coerce_num_str(v) }
}

// Number half of coerce_to_concat_str; concat_two borrows string operands
// instead of copying them, so only numbers need a scratch String.
pub(crate) fn coerce_num_str(v: Value) -> String {
    if v.is_int_like() { v.as_int().unwrap().to_string() }
    else { crate::value::lua_float_str(v.as_float().unwrap()) }
}

// Stringification without metamethods.
pub(crate) fn plain_tostring(v: Value) -> String {
    // SAFETY: `v` is a string [live].
    if v.is_string() { return unsafe { string_ref(v) }.to_owned(); }
    if v.is_bytes() {
        // SAFETY: `v` is a bytes value [live].
        let b = unsafe { &*(v.as_bytes_ptr().unwrap() as *const RtBytes) };
        return format!("bytes({})", b.len);
    }
    format!("{v}")
}

impl Vm {
    // __tostring-aware stringification shared by print/tostring/format
    // (Lua's luaL_tolstring): __tostring when the value has one (it must
    // return a string or a number), else the plain form.
    pub(crate) fn tostring(&mut self, v: Value) -> VmResult<String> {
        if v.is_table() {
            let mm = self.get_mm(v, "__tostring");
            if !mm.is_nil() {
                let sv = self.call_value1(mm, &[v])?;
                // SAFETY: `sv` is a string [live].
                if sv.is_string() { return Ok(unsafe { string_ref(sv) }.to_owned()); }
                if sv.is_number() { return Ok(format!("{sv}")); }
                return Err(VmError::RuntimeError("'__tostring' must return a string".into()));
            }
        }
        Ok(plain_tostring(v))
    }
}

// A number in i64 range or a value parsed from a numeral, before boxing
// (Vm::num_value): integer and float subtypes stay distinct, as in Lua.
#[derive(Clone, Copy)]
pub(crate) enum Num { Int(i64), Float(f64) }

#[expect(clippy::cast_possible_truncation, reason = "float-to-int conversions run only on values already checked to be in i64 range")]
pub(crate) fn float_to_int_or_float(f: f64) -> Num {
    if (-9223372036854775808.0..9223372036854775808.0).contains(&f) {
        Num::Int(f as i64)
    } else {
        Num::Float(f)
    }
}

#[expect(clippy::cast_possible_truncation, reason = "float-to-int conversions run only on values already checked to be in i64 range")]
pub(crate) fn int_val(v: Value) -> VmResult<i64> {
    if let Some(n) = v.as_int() { return Ok(n); }
    if let Some(f) = v.as_float() {
        if f.fract() == 0.0 && (-9223372036854775808.0..9223372036854775808.0).contains(&f) {
            return Ok(f as i64);
        }
        return Err(VmError::RuntimeError("number has no integer representation".into()));
    }
    Err(VmError::RuntimeError(format!("integer expected, got {}", v.type_name())))
}

// Lua's lua_stringtonumber: full-string parse of a decimal or hex numeral
// (leading/trailing whitespace allowed, hex ints wrap, 'inf'/'nan' rejected
// like l_str2d's 'n' check). Returns None on any trailing junk.
pub(crate) fn str_to_number(s: &str) -> Option<Num> {
    // C isspace only (Lua's lisspace), not Unicode White_Space.
    let s = s.trim_matches(|c| matches!(c, ' ' | '\t' | '\n' | '\x0b' | '\x0c' | '\r'));
    let (neg, body) = match s.strip_prefix('-') { Some(r) => (true, r), None => (false, s) };
    let body = body.strip_prefix('+').unwrap_or(body);
    if let Some(hex) = body.strip_prefix("0x").or_else(|| body.strip_prefix("0X")) {
        if !hex.is_empty() && hex.bytes().all(|b| (b as char).is_ascii_hexdigit()) {
            let mut n: u64 = 0;
            for c in hex.bytes() { n = n.wrapping_mul(16).wrapping_add(u64::from((c as char).to_digit(16).unwrap())); }
            let n = n.cast_signed();
            return Some(Num::Int(if neg { n.wrapping_neg() } else { n }));
        }
        if let Ok(f) = crate::lexer::parse_hex_float(body) {
            return Some(Num::Float(if neg { -f } else { f }));
        }
        return None;
    }
    // l_str2d rejects strings whose first '.', 'x'/'X', or 'n'/'N' is an
    // 'n'/'N' — that's how 'inf'/'nan' are excluded from strtod's grammar.
    if s.bytes().find(|b| matches!(b, b'.' | b'x' | b'X' | b'n' | b'N'))
        .is_some_and(|b| b == b'n' || b == b'N') {
        return None;
    }
    if let Ok(n) = s.parse::<i64>() { return Some(Num::Int(n)); }
    if let Ok(f) = s.parse::<f64>() { return Some(Num::Float(f)); }
    None
}

pub(crate) fn values_equal(a: Value, b: Value) -> bool {
    if a.is_string() && b.is_string() {
        // SAFETY: `a` is a string [live].
        return unsafe { string_ref(a) } == unsafe { string_ref(b) };
    }
    a == b
}

pub(crate) fn num_cmp(a: Value, b: Value) -> Option<std::cmp::Ordering> {
    use crate::value::cmp_int_float;
    match (a.as_int(), b.as_int()) {
        (Some(x), Some(y)) => Some(x.cmp(&y)),
        (Some(x), None) => cmp_int_float(x, b.as_float()?),
        (None, Some(y)) => cmp_int_float(y, a.as_float()?).map(std::cmp::Ordering::reverse),
        (None, None) => a.as_float()?.partial_cmp(&b.as_float()?),
    }
}

// Number pairs compare numerically (any comparison with NaN is false);
// string pairs lexically; anything else is an error.
pub(crate) fn value_lt(a: Value, b: Value) -> VmResult<bool> {
    if let Some(ord) = num_cmp(a, b) { return Ok(ord.is_lt()); }
    if a.is_number() && b.is_number() { return Ok(false); } // NaN
    if a.is_string() && b.is_string() {
        // SAFETY: `a` is a string [live].
        return Ok(unsafe { string_ref(a) } < unsafe { string_ref(b) });
    }
    Err(VmError::Compare(a, b))
}

pub(crate) fn value_le(a: Value, b: Value) -> VmResult<bool> {
    if let Some(ord) = num_cmp(a, b) { return Ok(ord.is_le()); }
    if a.is_number() && b.is_number() { return Ok(false); } // NaN
    if a.is_string() && b.is_string() {
        // SAFETY: `a` is a string [live].
        return Ok(unsafe { string_ref(a) } <= unsafe { string_ref(b) });
    }
    Err(VmError::Compare(a, b))
}

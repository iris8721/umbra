//! The standard library, one module per global table; each `open` registers
//! its functions on the VM.

use std::cell::Cell;
use crate::pack;
use crate::pattern;
use crate::value::Value;
use crate::vm::*;

pub(crate) mod base;
pub(crate) mod bytes;
pub(crate) mod coroutine;
pub(crate) mod debug;
mod format;
pub(crate) mod io;
pub(crate) mod math;
pub(crate) mod os;
pub(crate) mod string;
pub(crate) mod table;
pub(crate) mod utf8;

// Strict integer argument for stdlib calls, matching Lua's luaL_checkinteger:
// integral floats and numeric strings convert, anything else is an error
// (int_from_val silently truncated non-integral floats and defaulted
// non-numbers to 0).
fn int_arg(v: Value, who: &str) -> VmResult<i64> {
    let v = if v.is_string() {
        // SAFETY: `v` is a string [live].
        match str_to_number(unsafe { string_ref(v) }) {
            Some(Num::Int(i)) => return Ok(i),
            Some(Num::Float(f)) => Value::float(f),
            None => return Err(VmError::RuntimeError(format!("{who}: integer expected, got string"))),
        }
    } else { v };
    int_val(v).map_err(|e| match e {
        VmError::RuntimeError(m) => VmError::RuntimeError(format!("{who}: {m}")),
        other => other,
    })
}

// Optional integer argument: nil means "use the default", like luaL_optinteger.
fn opt_int_arg(args: &[Value], idx: usize, who: &'static str, default: i64) -> VmResult<i64> {
    match args.get(idx) {
        None => Ok(default),
        Some(&v) if v.is_nil() => Ok(default),
        Some(&v) => int_arg(v, who),
    }
}

// Float argument for stdlib calls, matching luaL_checknumber: numbers and
// numeric strings convert (as a float even for integral strings).
fn num_arg(v: Value, who: &str) -> VmResult<f64> {
    if let Some(f) = v.to_float() { return Ok(f); }
    if v.is_string() {
        // SAFETY: `v` is a string [live].
        match str_to_number(unsafe { string_ref(v) }) {
            Some(Num::Int(i)) => return Ok(i as f64),
            Some(Num::Float(f)) => return Ok(f),
            None => {}
        }
    }
    Err(VmError::RuntimeError(format!("{who}: number expected, got {}", v.type_name())))
}
fn str_arg<'a>(args: &'a [Value], idx: usize, fn_name: &'static str) -> VmResult<&'a str> {
    match args.get(idx) {
        // SAFETY: `*v` is a string [live].
        Some(v) if v.is_string() => Ok(unsafe { string_ref(*v) }),
        _ => Err(VmError::RuntimeError(format!("{fn_name}: string expected"))),
    }
}

// i64::MIN..=i64::MAX overflows i64 arithmetic directly, so the length is
// computed in i128; returns None if the (inclusive) range exceeds MAX_ALLOC_LEN.
#[expect(clippy::cast_sign_loss, reason = "len is checked against MAX_ALLOC_LEN and is non-negative")]
fn checked_range_len(lo: i64, hi: i64) -> Option<usize> {
    if hi < lo { return Some(0); }
    let len = i128::from(hi) - i128::from(lo) + 1;
    if len > MAX_ALLOC_LEN as i128 { None } else { Some(len as usize) }
}

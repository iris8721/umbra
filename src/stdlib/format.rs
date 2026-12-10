//! `string.format` and the number formatting it shares with `tostring`.

use super::*;

fn pad_str(s: String, width: usize, left_align: bool, zero_pad: bool) -> String {
    if s.len() >= width { return s; }
    let n = width - s.len();
    if left_align {
        let mut r = s;
        for _ in 0..n { r.push(' '); }
        r
    } else if zero_pad {
        // Put zeros after any leading sign character.
        let (sign, rest) = if s.starts_with(['-', '+', ' ']) { (&s[..1], &s[1..]) } else { ("", s.as_str()) };
        format!("{}{}{}", sign, "0".repeat(n), rest)
    } else {
        format!("{}{}", " ".repeat(n), s)
    }
}

// C-style %e: Rust's {:e} prints "1.23e4"; C wants "1.23e+04".
fn fmt_e(f: f64, prec: usize, upper: bool) -> String {
    if f.is_nan() { return if upper { "NAN".into() } else { "nan".into() }; }
    if f.is_infinite() { return if upper { "INF".into() } else { "inf".into() }; }
    let t = format!("{f:.prec$e}");
    let epos = t.rfind('e').unwrap();
    let ex: i32 = t[epos + 1..].parse().unwrap();
    let s = format!("{}e{}{:02}", &t[..epos], if ex < 0 { "-" } else { "+" }, ex.abs());
    if upper { s.to_uppercase() } else { s }
}

// C-style %g: shortest of %e/%f at the given significant-digit count, with
// trailing zeros stripped.
#[expect(clippy::cast_possible_truncation, clippy::cast_possible_wrap, clippy::cast_sign_loss, reason = "precision has at most two digits and exponents of finite f64s fit in i32")]
fn fmt_g(f: f64, prec: usize, upper: bool, alt: bool) -> String {
    if f.is_nan() { return if upper { "NAN".into() } else { "nan".into() }; }
    if f.is_infinite() { return if upper { "INF".into() } else { "inf".into() }; }
    let p = if prec == 0 { 1 } else { prec };
    let e = format!("{:.*e}", p - 1, f);
    let exp: i32 = e[e.rfind('e').unwrap() + 1..].parse().unwrap();
    let s = if exp < -4 || exp >= p as i32 {
        let t = format!("{:.*e}", p - 1, f);
        let epos = t.rfind('e').unwrap();
        let ex: i32 = t[epos + 1..].parse().unwrap();
        let mut m: String = t[..epos].into();
        // '#' keeps trailing zeros (and the point) instead of stripping.
        if !alt && m.contains('.') {
            while m.ends_with('0') { m.pop(); }
            if m.ends_with('.') { m.pop(); }
        }
        format!("{}e{}{:02}", m, if ex < 0 { "-" } else { "+" }, ex.abs())
    } else {
        let decimals = (p as i32 - 1 - exp).max(0) as usize;
        let mut t = format!("{f:.decimals$}");
        if !alt && t.contains('.') {
            while t.ends_with('0') { t.pop(); }
            if t.ends_with('.') { t.pop(); }
        }
        t
    };
    if upper { s.to_uppercase() } else { s }
}

// C-style %a hex float on |f| (caller handles the sign).
#[expect(clippy::cast_possible_truncation, reason = "hex digits and precision are below 16")]
fn fmt_a(f: f64, prec: Option<usize>, upper: bool) -> String {
    if f.is_nan() { return if upper { "NAN".into() } else { "nan".into() }; }
    if f.is_infinite() { return if upper { "INF".into() } else { "inf".into() }; }
    if f == 0.0 { return "0x0p+0".into(); }
    let bits = f.abs().to_bits();
    let raw_exp = ((bits >> 52) & 0x7ff).cast_signed();
    let mut frac = bits & ((1u64 << 52) - 1);
    let (mut lead, mut e2) = if raw_exp == 0 { (0u64, -1022i64) } else { (1u64, raw_exp - 1023) };
    let mut digits = String::new();
    match prec {
        None => {
            // Minimal form: emit all 13 nibbles, then drop trailing zeros.
            let mut ds = Vec::new();
            let mut m = frac;
            for _ in 0..13 { ds.push((m >> 48) & 0xf); m <<= 4; }
            while ds.last() == Some(&0) { ds.pop(); }
            for d in ds { digits.push(char::from_digit(d as u32, 16).unwrap()); }
        }
        Some(p) => {
            if p == 0 {
                // glibc rounds the whole significand (leading digit included)
                // without renormalizing: %.0a of 1.5 is 0x2p+0, not 0x1p+1.
                if frac >= 1u64 << 51 { lead += 1; }
            } else if p < 13 {
                // Round the 52-bit mantissa to p hex digits (half up).
                let drop = 52 - p as u32 * 4;
                frac += 1u64 << (drop - 1);
                if frac >= 1u64 << 52 {
                    frac = 0;
                    if lead == 0 { lead = 1; } else { e2 += 1; }
                }
                frac >>= drop;
                for k in (0..p).rev() {
                    digits.push(char::from_digit(((frac >> (k * 4)) & 0xf) as u32, 16).unwrap());
                }
            } else {
                let mut m = frac;
                for _ in 0..13 { digits.push(char::from_digit(((m >> 48) & 0xf) as u32, 16).unwrap()); m <<= 4; }
                for _ in 13..p { digits.push('0'); }
            }
        }
    }
    let s = if digits.is_empty() { format!("0x{lead}p{e2:+}") }
            else { format!("0x{lead}.{digits}p{e2:+}") };
    if upper { s.to_uppercase() } else { s }
}

#[expect(clippy::cast_possible_truncation, clippy::cast_sign_loss, reason = "C printf semantics: %c/%x/%o reinterpret the integer argument")]
pub(crate) fn string_format(vm: &mut Vm, fmt: &str, args: &[Value]) -> VmResult<Vec<Value>> {
    let mut out = String::new();
    let bytes = fmt.as_bytes();
    let mut pos = 0usize;
    let mut arg_idx = 0usize;

    while pos < bytes.len() {
        if bytes[pos] != b'%' {
            let run_end = bytes[pos..].iter().position(|&b| b == b'%').map(|p| pos + p).unwrap_or(bytes.len());
            out.push_str(&fmt[pos..run_end]);
            pos = run_end;
            continue;
        }
        pos += 1;
        if pos >= bytes.len() {
            return Err(VmError::RuntimeError("invalid option '%' to 'format'".into()));
        }
        if bytes[pos] == b'%' { out.push('%'); pos += 1; continue; }

        // Lua checks the argument exists before parsing the specifier.
        arg_idx += 1;
        let v = args.get(arg_idx - 1).copied().ok_or_else(|| VmError::RuntimeError(
            format!("bad argument #{arg_idx} to 'format' (value expected)")))?;

        let mut left = false;
        let mut plus = false;
        let mut zero = false;
        let mut space = false;
        let mut alt = false;
        loop {
            match bytes.get(pos) {
                Some(b'-') => { left = true;  pos += 1; }
                Some(b'+') => { plus = true;  pos += 1; }
                Some(b'0') if !left => { zero = true; pos += 1; }
                Some(b' ') => { space = true; pos += 1; }
                Some(b'#') => { alt = true; pos += 1; }
                _ => break,
            }
        }
        // Lua's get2digits: width and precision are at most two digits.
        let mut width = 0usize;
        for _ in 0..2 {
            if pos < bytes.len() && bytes[pos].is_ascii_digit() {
                width = width * 10 + (bytes[pos] - b'0') as usize;
                pos += 1;
            }
        }
        if pos < bytes.len() && bytes[pos].is_ascii_digit() {
            return Err(VmError::RuntimeError("invalid conversion specification to 'format'".into()));
        }
        let mut prec: Option<usize> = None;
        if pos < bytes.len() && bytes[pos] == b'.' {
            pos += 1;
            let mut p = 0usize;
            for _ in 0..2 {
                if pos < bytes.len() && bytes[pos].is_ascii_digit() {
                    p = p * 10 + (bytes[pos] - b'0') as usize;
                    pos += 1;
                }
            }
            if pos < bytes.len() && bytes[pos].is_ascii_digit() {
                return Err(VmError::RuntimeError("invalid conversion specification to 'format'".into()));
            }
            prec = Some(p);
        }
        if pos >= bytes.len() {
            return Err(VmError::RuntimeError("invalid option '%' to 'format'".into()));
        }
        let spec = bytes[pos] as char; pos += 1;

        let num_err = |m: &str| VmError::RuntimeError(format!("bad argument #{arg_idx} to 'format' ({m})"));
        let conv_err = || VmError::RuntimeError("invalid conversion specification to 'format'".into());
        // checkformat: each conversion allows a subset of the flags.
        let check_flags = |allowed: &str, allow_prec: bool| -> VmResult<()> {
            for (on, f) in [(left, '-'), (plus, '+'), (zero, '0'), (space, ' '), (alt, '#')] {
                if on && !allowed.contains(f) { return Err(conv_err()); }
            }
            if prec.is_some() && !allow_prec { return Err(conv_err()); }
            Ok(())
        };
        let fmt_int = |v: Value| -> VmResult<i64> {
            let v = if v.is_string() {
                // SAFETY: `v` is a string [live].
                match str_to_number(unsafe { string_ref(v) }).ok_or_else(|| num_err("number expected"))? {
                    Num::Int(n) => return Ok(n),
                    Num::Float(f) => Value::float(f),
                }
            } else { v };
            if let Some(n) = v.as_int() { return Ok(n); }
            if let Some(f) = v.as_float() {
                if f.fract() == 0.0 && (-9223372036854775808.0..9223372036854775808.0).contains(&f) {
                    return Ok(f as i64);
                }
                return Err(num_err("number has no integer representation"));
            }
            Err(num_err("number expected"))
        };
        let fmt_num = |v: Value| -> VmResult<f64> {
            if let Some(f) = v.to_float() { return Ok(f); }
            if v.is_string() {
                // SAFETY: `v` is a string [live].
                match str_to_number(unsafe { string_ref(v) }) {
                    Some(Num::Int(n)) => return Ok(n as f64),
                    Some(Num::Float(f)) => return Ok(f),
                    None => {}
                }
            }
            Err(num_err("number expected"))
        };
        // Sign + zero-padding shared by the float conversions.
        let float_body = |f: f64, body: String| -> String {
            let sign = if f.is_sign_negative() { "-" }
                       else if plus { "+" } else if space { " " } else { "" };
            format!("{sign}{body}")
        };

        let s = match spec {
            'd' | 'i' => {
                let n = fmt_int(v)?;
                check_flags("-+0 ", true)?;
                let mut raw = n.unsigned_abs().to_string();
                // Precision for integers means minimum digits (zero-filled),
                // disables the '0' flag, and %.0d of zero prints nothing.
                if let Some(p) = prec {
                    if p == 0 && n == 0 { raw.clear(); }
                    while raw.len() < p { raw.insert(0, '0'); }
                }
                let signed = if n < 0 { format!("-{raw}") }
                             else if plus { format!("+{raw}") }
                             else if space { format!(" {raw}") }
                             else { raw };
                pad_str(signed, width, left, zero && prec.is_none())
            }
            'u' => {
                let n = fmt_int(v)?.cast_unsigned();
                check_flags("-0", true)?;
                let mut raw = n.to_string();
                if let Some(p) = prec {
                    if p == 0 && n == 0 { raw.clear(); }
                    while raw.len() < p { raw.insert(0, '0'); }
                }
                pad_str(raw, width, left, zero && prec.is_none())
            }
            'x' | 'X' | 'o' => {
                let n = fmt_int(v)?.cast_unsigned();
                check_flags("-#0", true)?;
                let mut raw = match spec { 'x' => format!("{n:x}"), 'X' => format!("{n:X}"), _ => format!("{n:o}") };
                if let Some(p) = prec {
                    if p == 0 && n == 0 { raw.clear(); }
                    while raw.len() < p { raw.insert(0, '0'); }
                }
                // For octal, '#' forces a leading zero.
                if alt && spec == 'o' && !raw.starts_with('0') { raw = format!("0{raw}"); }
                let prefix = if alt && n != 0 {
                    match spec { 'x' => "0x", 'X' => "0X", _ => "" }
                } else { "" };
                // Zero-padding goes after the base prefix: %#08x → 0x0000ff.
                if zero && prec.is_none() && !left && raw.len() + prefix.len() < width {
                    let zeros = width - prefix.len() - raw.len();
                    raw = format!("{}{raw}", "0".repeat(zeros));
                }
                pad_str(format!("{prefix}{raw}"), width, left, zero && prec.is_none() && prefix.is_empty())
            }
            'c' => {
                let n = fmt_int(v)?;
                check_flags("-", false)?;
                // C's %c takes the int mod 256; bytes >= 0x80 become the
                // corresponding UTF-8 char (documented UTF-8 difference).
                pad_str((n as u8 as char).to_string(), width, left, false)
            }
            'f' => {
                let f = fmt_num(v)?;
                check_flags("-+#0 ", true)?;
                // Rust prints NaN as "NaN"; C (and every other path here) "nan".
                let mut body = if f.is_nan() { "nan".to_owned() }
                               else { format!("{:.*}", prec.unwrap_or(6), f.abs()) };
                if alt && f.is_finite() && !body.contains('.') { body.push('.'); }
                pad_str(float_body(f, body), width, left, zero && f.is_finite())
            }
            'e' | 'E' => {
                let f = fmt_num(v)?;
                check_flags("-+#0 ", true)?;
                let mut body = fmt_e(f.abs(), prec.unwrap_or(6), spec == 'E');
                if alt {
                    let epos = body.find(['e', 'E']).unwrap_or(body.len());
                    if !body[..epos].contains('.') { body.insert(epos, '.'); }
                }
                pad_str(float_body(f, body), width, left, zero && f.is_finite())
            }
            'g' | 'G' => {
                let f = fmt_num(v)?;
                check_flags("-+#0 ", true)?;
                let body = fmt_g(f.abs(), prec.unwrap_or(6), spec == 'G', alt);
                pad_str(float_body(f, body), width, left, zero && f.is_finite())
            }
            'a' | 'A' => {
                let f = fmt_num(v)?;
                check_flags("-+#0 ", true)?;
                let mut body = fmt_a(f.abs(), prec, spec == 'A');
                if alt && !body.contains('.') {
                    let ppos = body.find(['p', 'P']).unwrap_or(body.len());
                    body.insert(ppos, '.');
                }
                pad_str(float_body(f, body), width, left, zero && f.is_finite())
            }
            's' => {
                let raw = vm.tostring(v)?;
                let has_mods = left || plus || zero || space || alt || width > 0 || prec.is_some();
                if has_mods {
                    if raw.contains('\0') {
                        return Err(num_err("string contains zeros"));
                    }
                    check_flags("-", true)?;
                }
                // Precision counts bytes like C; cut at a char boundary so
                // the result stays valid UTF-8.
                let raw = if let Some(p) = prec {
                    let mut cut = p.min(raw.len());
                    while !raw.is_char_boundary(cut) { cut -= 1; }
                    raw[..cut].to_owned()
                } else { raw };
                pad_str(raw, width, left, false)
            }
            'q' => {
                if left || plus || zero || space || alt || width > 0 || prec.is_some() {
                    return Err(VmError::RuntimeError(
                        "specifier '%q' cannot have modifiers".into()));
                }
                if v.is_int_like() {
                    let n = v.as_int().unwrap();
                    // LUA_MININTEGER can't be negated for decimal printing;
                    // Lua emits it as hex.
                    if n == i64::MIN { "0x8000000000000000".into() } else { n.to_string() }
                } else if v.is_float() {
                    let f = v.as_float().unwrap();
                    // Lua quotes floats as %a hex so they re-read exactly.
                    if f.is_infinite() {
                        if f > 0.0 { "1e9999".into() } else { "-1e9999".into() }
                    } else if f.is_nan() {
                        "(0/0)".into()
                    } else {
                        let body = fmt_a(f.abs(), None, false);
                        if f.is_sign_negative() { format!("-{body}") } else { body }
                    }
                } else if v.is_string() {
                    // SAFETY: `v` is a string [live].
                    let sb = unsafe { string_ref(v) }.as_bytes();
                    let mut q: Vec<u8> = Vec::with_capacity(sb.len() + 2);
                    q.push(b'"');
                    for (i, &b) in sb.iter().enumerate() {
                        match b {
                            b'"' | b'\\' | b'\n' => { q.push(b'\\'); q.push(b); }
                            _ if b < 0x20 || b == 0x7f => {
                                // \ddd only when a digit follows (else \d).
                                if i + 1 < sb.len() && sb[i + 1].is_ascii_digit() {
                                    q.extend_from_slice(format!("\\{b:03}").as_bytes());
                                } else {
                                    q.extend_from_slice(format!("\\{b}").as_bytes());
                                }
                            }
                            _ => q.push(b),
                        }
                    }
                    q.push(b'"');
                    // Valid UTF-8 in, ASCII escapes out: still valid UTF-8.
                    String::from_utf8(q).unwrap()
                } else if v.is_nil() || v.is_bool() {
                    format!("{v}")
                } else {
                    return Err(num_err("value has no literal form"));
                }
            }
            'p' => {
                check_flags("-", false)?;
                let ptr = if v.is_table() { v.as_table() }
                    else if v.is_string() { v.as_string() }
                    else if v.is_closure() { v.as_closure() }
                    else if v.is_coroutine() { v.as_coroutine() }
                    else if v.is_userdata() { v.as_userdata() }
                    else if v.is_bytes() { v.as_bytes_ptr() }
                    else { None };
                match ptr {
                    Some(p) => pad_str(format!("0x{}", p as usize), width, left, false),
                    None => pad_str("(null)".into(), width, left, false),
                }
            }
            _ => return Err(VmError::RuntimeError(format!("invalid option '%{spec}' to 'format'"))),
        };
        out.push_str(&s);
    }
    Ok(vec![vm.alloc_str(&out)])
}

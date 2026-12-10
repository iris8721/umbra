//! The `utf8` library.

use super::*;

pub(crate) fn open(vm: &mut Vm) {
    let utf8_table_ptr = vm.gc.new_table();

    let v_utf8_char = vm.make_cfn_val(|vm, args| {
        let mut s = String::new();
        for &v in args {
            let n = int_arg(v, "utf8.char")?;
            let cp = u32::try_from(n).ok().and_then(char::from_u32)
                .ok_or_else(|| VmError::RuntimeError("utf8.char: value out of range".into()))?;
            s.push(cp);
        }
        Ok(vec![vm.alloc_str(&s)])
    });
    #[expect(clippy::cast_possible_truncation, clippy::cast_possible_wrap, clippy::cast_sign_loss, reason = "indices are range-checked (or clamped) before each conversion")]
    let v_utf8_len = vm.make_cfn_val(|vm, args| {
        let s = str_arg(args, 0, "utf8.len")?;
        let i = opt_int_arg(args, 1, "utf8.len", 1)?;
        let j = opt_int_arg(args, 2, "utf8.len", -1)?;
        // u_posrelat + bounds checks, like Lua: i in [1, len+1], j <= len.
        let posi = u_posrelat(i, s.len());
        let posj = u_posrelat(j, s.len());
        if !(1..=s.len() as i64 + 1).contains(&posi) {
            return Err(VmError::RuntimeError("utf8.len: initial position out of bounds".into()));
        }
        if posj > s.len() as i64 {
            return Err(VmError::RuntimeError("utf8.len: final position out of bounds".into()));
        }
        // Counts characters that START in [i, j]; a mid-character j is
        // fine, but a mid-character i is an invalid position.
        if posi > posj { return Ok(vec![Value::int(0)]); }
        let (start, end) = ((posi - 1) as usize, (posj - 1) as usize);
        if !s.is_char_boundary(start) {
            return Ok(vec![Value::nil(), Value::int(start as i64 + 1)]);
        }
        let n = s[start..].char_indices().take_while(|(off, _)| start + off <= end).count();
        Ok(vec![vm.make_int(n as i64)])
    });
    #[expect(clippy::cast_possible_truncation, clippy::cast_possible_wrap, clippy::cast_sign_loss, reason = "indices are range-checked (or clamped) before each conversion")]
    let v_utf8_codepoint = vm.make_cfn_val(|vm, args| {
        let s = str_arg(args, 0, "utf8.codepoint")?;
        let i = opt_int_arg(args, 1, "utf8.codepoint", 1)?;
        let j = match args.get(2) {
            None => i,
            Some(&v) if v.is_nil() => i,
            Some(&v) => int_arg(v, "utf8.codepoint")?,
        };
        let posi = u_posrelat(i, s.len());
        let pose = u_posrelat(j, s.len());
        if posi < 1 {
            return Err(VmError::RuntimeError("utf8.codepoint: initial position out of bounds".into()));
        }
        if pose > s.len() as i64 {
            return Err(VmError::RuntimeError("utf8.codepoint: final position out of bounds".into()));
        }
        if posi > pose { return Ok(vec![]); }
        let start = (posi - 1) as usize;
        // Characters that start in [posi, pose]; pose may sit mid-character.
        if !s.is_char_boundary(start) {
            return Err(VmError::RuntimeError("utf8.codepoint: invalid byte position".into()));
        }
        let mut result = Vec::new();
        for (off, ch) in s[start..].char_indices() {
            if start + off >= pose as usize { break; }
            result.push(vm.make_int(ch as i64));
        }
        Ok(result)
    });
    #[expect(clippy::cast_possible_truncation, clippy::cast_possible_wrap, clippy::cast_sign_loss, reason = "indices are range-checked (or clamped) before each conversion")]
    let v_utf8_offset = vm.make_cfn_val(|vm, args| {
        let s = str_arg(args, 0, "utf8.offset")?;
        let n = int_arg(args.get(1).copied().unwrap_or(Value::nil()), "utf8.offset")?;
        let default_i = if n >= 0 { 1 } else { s.len() as i64 + 1 };
        let i = opt_int_arg(args, 2, "utf8.offset", default_i)?;
        let posi = u_posrelat(i, s.len());
        if !(1..=s.len() as i64 + 1).contains(&posi) {
            return Err(VmError::RuntimeError("utf8.offset: position out of bounds".into()));
        }
        let mut posi = (posi - 1) as usize;
        let mut n = n;
        if n == 0 {
            // Beginning of the byte sequence containing position i.
            while posi > 0 && !s.is_char_boundary(posi) { posi -= 1; }
        } else {
            if posi < s.len() && !s.is_char_boundary(posi) {
                return Err(VmError::RuntimeError(
                    "utf8.offset: initial position is a continuation byte".into()));
            }
            if n < 0 {
                while n < 0 && posi > 0 {
                    posi -= 1;
                    while posi > 0 && !s.is_char_boundary(posi) { posi -= 1; }
                    n += 1;
                }
            } else {
                n -= 1;
                while n > 0 && posi < s.len() {
                    posi += 1;
                    while posi < s.len() && !s.is_char_boundary(posi) { posi += 1; }
                    n -= 1;
                }
            }
        }
        if n == 0 { Ok(vec![vm.make_int(posi as i64 + 1)]) }
        else { Ok(vec![Value::nil()]) }
    });
    let v_utf8_codes = vm.make_cfn_val(|vm, args| {
        let s = str_arg(args, 0, "utf8.codes")?.to_owned();
        #[expect(clippy::cast_possible_truncation, clippy::cast_possible_wrap, clippy::cast_sign_loss, reason = "indices are range-checked (or clamped) before each conversion")]
        let iter_val = vm.make_cfn_val(move |vm, cargs| {
            let prev = match cargs.get(1) { None => 0, Some(&v) => int_arg(v, "utf8.codes")? };
            // The control value is the 1-based start of the previous
            // character; skip its continuation bytes like iter_aux.
            let next_byte = if prev <= 0 { 0usize } else {
                let mut p = prev as usize;
                while p < s.len() && !s.is_char_boundary(p) { p += 1; }
                p
            };
            match s.get(next_byte..).and_then(|rest| rest.chars().next()) {
                Some(ch) => Ok(vec![
                    vm.make_int(next_byte as i64 + 1),
                    vm.make_int(ch as i64),
                ]),
                None => Ok(vec![Value::nil()]),
            }
        });
        Ok(vec![iter_val, args.first().copied().unwrap_or(Value::nil()), Value::int(0)])
    });
    {
        // SAFETY: `utf8_table_ptr` is the table allocated above [live]; nothing else refers to it yet.
        let ut = unsafe { &mut *utf8_table_ptr.cast::<Table>() };
        let k = vm.intern("char");      ut.raw_set(k, v_utf8_char, &mut vm.gc);
        let k = vm.intern("len");       ut.raw_set(k, v_utf8_len, &mut vm.gc);
        let k = vm.intern("codepoint"); ut.raw_set(k, v_utf8_codepoint, &mut vm.gc);
        let k = vm.intern("codes");     ut.raw_set(k, v_utf8_codes, &mut vm.gc);
        let k = vm.intern("offset");    ut.raw_set(k, v_utf8_offset, &mut vm.gc);
    }
    let k_utf8 = vm.intern("utf8");
    vm.globals.raw_set(k_utf8, Value::table(utf8_table_ptr), &mut vm.gc);
}

// u_posrelat from lutf8lib: 1-based position, negative counts back from the
// end; too-far-negative clamps to 0 (which callers then reject or treat as
// an empty range).
#[expect(clippy::cast_possible_wrap, reason = "lengths and positions are bounded by MAX_ALLOC_LEN, so they fit in i64")]
fn u_posrelat(pos: i64, len: usize) -> i64 {
    if pos >= 0 { pos }
    else if pos.wrapping_neg().cast_unsigned() > len as u64 { 0 }
    else { len as i64 + pos + 1 }
}

//! The `string` library, including pattern matching and `pack`/`unpack`.

use super::*;
use super::format::string_format;

pub(crate) fn open(vm: &mut Vm) {
    let str_table_ptr = vm.gc.new_table();

    #[expect(clippy::cast_possible_wrap, reason = "lengths and positions are bounded by MAX_ALLOC_LEN, so they fit in i64")]
    let v_str_len = vm.make_cfn_val(|_, args| {
        Ok(vec![Value::int(str_arg(args, 0, "string.len")?.len() as i64)])
    });
    let v_str_sub = vm.make_cfn_val(|vm, args| {
        let s = str_arg(args, 0, "string.sub")?;
        let len = s.len();
        // The start index is required (luaL_checkinteger), the end optional.
        let i = match args.get(1) {
            Some(&v) => int_arg(v, "string.sub")?,
            None => return Err(VmError::RuntimeError(
                "bad argument #2 to 'sub' (number expected, got no value)".into())),
        };
        let j = opt_int_arg(args, 2, "string.sub", -1)?;
        let start = lua_str_start(len, i);
        let end   = lua_str_end(len, j);
        if start >= end { return Ok(vec![vm.alloc_str("")]); }
        Ok(vec![vm.alloc_str(&String::from_utf8_lossy(&s.as_bytes()[start..end]))])
    });
    #[expect(clippy::cast_possible_truncation, clippy::cast_sign_loss, reason = "n is checked positive and the result length against MAX_ALLOC_LEN")]
    let v_str_rep = vm.make_cfn_val(|vm, args| {
        let s = str_arg(args, 0, "string.rep")?;
        let n = int_arg(args.get(1).copied().unwrap_or(Value::nil()), "string.rep")?;
        let sep = match args.get(2) {
            None => String::new(),
            Some(&v) if v.is_nil() => String::new(),
            // SAFETY: `v` is a string [live].
            Some(&v) if v.is_string() => unsafe { string_ref(v) }.to_owned(),
            Some(&v) if v.is_number() => coerce_to_concat_str(v),
            Some(_) => return Err(VmError::RuntimeError("string.rep: string expected".into())),
        };
        if n <= 0 || (s.is_empty() && sep.is_empty()) { return Ok(vec![vm.alloc_str("")]); }
        // The size is checked before any work, so the loop below is bounded
        // by MAX_ALLOC_LEN bytes of output (each iteration writes >= 1 byte).
        let total = usize::try_from(n).ok()
            .and_then(|n| n.checked_mul(s.len() + sep.len()))
            .filter(|&t| t - sep.len() <= MAX_ALLOC_LEN);
        let Some(total) = total else {
            return Err(VmError::RuntimeError("string.rep: result too large".into()));
        };
        let n = n as usize;
        // Write the result in place: a Vec of n &str parts would cost
        // 16 bytes per repeat on top of the join's own buffer.
        let mut buf = Vec::with_capacity(total + 1);
        for i in 0..n {
            if i > 0 { buf.extend_from_slice(sep.as_bytes()); }
            buf.extend_from_slice(s.as_bytes());
        }
        // SAFETY: `buf` concatenates whole UTF-8 strings.
        Ok(vec![vm.alloc_str(unsafe { std::str::from_utf8_unchecked(&buf) })])
    });
    let v_str_upper = vm.make_cfn_val(|vm, args| {
        // C-locale toupper: ASCII only, like Lua. Byte-wise mapping keeps
        // multibyte UTF-8 sequences untouched.
        let bytes: Vec<u8> = str_arg(args, 0, "string.upper")?.bytes()
            .map(|b| b.to_ascii_uppercase()).collect();
        Ok(vec![vm.alloc_str(&String::from_utf8_lossy(&bytes))])
    });
    let v_str_lower = vm.make_cfn_val(|vm, args| {
        let bytes: Vec<u8> = str_arg(args, 0, "string.lower")?.bytes()
            .map(|b| b.to_ascii_lowercase()).collect();
        Ok(vec![vm.alloc_str(&String::from_utf8_lossy(&bytes))])
    });
    let v_str_reverse = vm.make_cfn_val(|vm, args| {
        // Byte reversal like Lua; slicing mid-character re-validates.
        let mut bytes: Vec<u8> = str_arg(args, 0, "string.reverse")?.as_bytes().to_vec();
        bytes.reverse();
        Ok(vec![vm.alloc_str(&String::from_utf8_lossy(&bytes))])
    });
    let v_str_byte = vm.make_cfn_val(|_, args| {
        let s = str_arg(args, 0, "string.byte")?;
        let i = opt_int_arg(args, 1, "string.byte", 1)?;
        let j = opt_int_arg(args, 2, "string.byte", i)?;
        let start = lua_str_start(s.len(), i);
        let end   = lua_str_end(s.len(), j).min(s.len());
        if end.saturating_sub(start) > MAX_ALLOC_LEN / 8 {
            return Err(VmError::RuntimeError("string.byte: string slice too long".into()));
        }
        let bytes = s.as_bytes();
        Ok((start..end).map(|k| Value::int(i64::from(bytes[k]))).collect())
    });
    let v_str_char = vm.make_cfn_val(|vm, args| {
        let mut s = String::with_capacity(args.len());
        for &v in args {
            let n = int_arg(v, "string.char")?;
            let b = u8::try_from(n).map_err(|_| VmError::RuntimeError("string.char: value out of range".into()))?;
            s.push(b as char);
        }
        Ok(vec![vm.alloc_str(&s)])
    });
    #[expect(clippy::cast_possible_wrap, reason = "lengths and positions are bounded by MAX_ALLOC_LEN, so they fit in i64")]
    let v_str_find = vm.make_cfn_val(|vm, args| {
        let s = str_arg(args, 0, "string.find")?;
        let pat = str_arg(args, 1, "string.find")?;
        let init = opt_int_arg(args, 2, "string.find", 1)?;
        let plain = args.get(3).map(|&v| v.is_truthy()).unwrap_or(false);
        // Lua: init past len+1 finds nothing (even an empty pattern).
        if init > s.len() as i64 + 1 { return Ok(vec![Value::nil()]); }
        let start = lua_str_start(s.len(), init);
        if plain {
            let hay = &s.as_bytes()[start..];
            let found = if pat.is_empty() { Some(0) } else {
                hay.windows(pat.len()).position(|w| w == pat.as_bytes())
            };
            return match found {
                None => Ok(vec![Value::nil()]),
                Some(pos) => Ok(vec![
                    Value::int((start + pos + 1) as i64),
                    Value::int((start + pos + pat.len()) as i64),
                ]),
            };
        }
        match pattern::find_from(s.as_bytes(), pat.as_bytes(), start) {
            Ok(Some(m)) => {
                let mut ret = vec![Value::int(m.start as i64 + 1), Value::int(m.end as i64)];
                ret.extend(pattern_captures(vm, s.as_bytes(), &m));
                Ok(ret)
            }
            Ok(None) => Ok(vec![Value::nil()]),
            Err(e) => Err(VmError::RuntimeError(format!("string.find: {e}"))),
        }
    });
    #[expect(clippy::cast_possible_wrap, reason = "lengths and positions are bounded by MAX_ALLOC_LEN, so they fit in i64")]
    let v_str_match = vm.make_cfn_val(|vm, args| {
        let s = str_arg(args, 0, "string.match")?;
        let pat = str_arg(args, 1, "string.match")?;
        let init = opt_int_arg(args, 2, "string.match", 1)?;
        if init > s.len() as i64 + 1 { return Ok(vec![Value::nil()]); }
        let start = lua_str_start(s.len(), init);
        match pattern::find_from(s.as_bytes(), pat.as_bytes(), start) {
            Ok(Some(m)) => {
                if m.captures.is_empty() {
                    Ok(vec![vm.alloc_str(&String::from_utf8_lossy(&s.as_bytes()[m.start..m.end]))])
                } else {
                    Ok(pattern_captures(vm, s.as_bytes(), &m))
                }
            }
            Ok(None) => Ok(vec![Value::nil()]),
            Err(e) => Err(VmError::RuntimeError(format!("string.match: {e}"))),
        }
    });
    #[expect(clippy::cast_possible_wrap, reason = "lengths and positions are bounded by MAX_ALLOC_LEN, so they fit in i64")]
    let v_str_gmatch = vm.make_cfn_val(|vm, args| {
        let s = str_arg(args, 0, "string.gmatch")?.to_owned();
        let pat = str_arg(args, 1, "string.gmatch")?.to_owned();
        let init = opt_int_arg(args, 2, "string.gmatch", 1)?;
        let pos = Cell::new(if init > s.len() as i64 + 1 { usize::MAX }
                            else { lua_str_start(s.len(), init) });
        let iter_val = vm.make_cfn_val(move |vm, _| {
            let sb = s.as_bytes();
            if pos.get() > sb.len() { return Ok(vec![Value::nil()]); }
            match pattern::find_from(sb, pat.as_bytes(), pos.get()) {
                Ok(Some(m)) => {
                    // Empty match: step by one byte past it so the next
                    // call makes forward progress instead of looping forever.
                    // An anchored pattern only ever matches once.
                    pos.set(if pat.starts_with('^') { sb.len() + 1 }
                            else if m.end > m.start { m.end } else { m.end + 1 });
                    if m.captures.is_empty() {
                        Ok(vec![vm.alloc_str(&String::from_utf8_lossy(&sb[m.start..m.end]))])
                    } else {
                        Ok(pattern_captures(vm, sb, &m))
                    }
                }
                Ok(None) => { pos.set(sb.len() + 1); Ok(vec![Value::nil()]) }
                Err(e) => Err(VmError::RuntimeError(format!("string.gmatch: {e}"))),
            }
        });
        Ok(vec![iter_val])
    });
    let v_str_gsub = vm.make_cfn_val(|vm, args| {
        let s = str_arg(args, 0, "string.gsub")?;
        let pat = str_arg(args, 1, "string.gsub")?;
        let repl = args.get(2).copied().unwrap_or(Value::nil());
        let max_n = opt_int_arg(args, 3, "string.gsub", i64::MAX)?;
        let sb = s.as_bytes();
        let mut out: Vec<u8> = Vec::new();
        let mut pos = 0usize;
        let mut count: i64 = 0;
        while count < max_n && pos <= sb.len() {
            let m = match pattern::find_from(sb, pat.as_bytes(), pos) {
                Ok(Some(m)) => m,
                Ok(None) => break,
                Err(e) => return Err(VmError::RuntimeError(format!("string.gsub: {e}"))),
            };
            out.extend_from_slice(&sb[pos..m.start]);
            let whole = &sb[m.start..m.end];
            match apply_gsub_repl(vm, repl, sb, &m, whole)? {
                Some(bytes) => out.extend_from_slice(&bytes),
                None => out.extend_from_slice(whole),
            }
            count += 1;
            pos = if m.end > m.start {
                m.end
            } else {
                if m.end < sb.len() { out.push(sb[m.end]); }
                m.end + 1
            };
            if pat.starts_with('^') { break; }
        }
        if pos <= sb.len() { out.extend_from_slice(&sb[pos..]); }
        Ok(vec![vm.alloc_str(&String::from_utf8_lossy(&out)), Value::int(count)])
    });
    let v_str_format = vm.make_cfn_val(|vm, args| {
        let fmt = str_arg(args, 0, "string.format")?;
        string_format(vm, fmt, args.get(1..).unwrap_or_default())
    });
    // Packed output is arbitrary binary, so it comes back as a bytes
    // value — strings stay UTF-8 text. unpack accepts bytes or a string
    // and returns bytes for its string fields.
    let v_str_pack = vm.make_cfn_val(|vm, args| {
        let fmt = str_arg(args, 0, "string.pack")?;
        let mut pvals = Vec::new();
        for &v in args.get(1..).unwrap_or(&[]) {
            let pv = if v.is_string() {
                // SAFETY: `v` is a string [live].
                pack::PackValue::Str(unsafe { string_ref(v) }.as_bytes().to_vec())
            } else if v.is_bytes() {
                // SAFETY: `v` is a bytes value [live]; no other reference to it is held [excl].
                pack::PackValue::Str(unsafe { bytes_ref(v) }.data.to_vec())
            } else if v.is_int_like() {
                pack::PackValue::Int(v.as_int().unwrap())
            } else if v.is_float() {
                pack::PackValue::Float(v.as_float().unwrap())
            } else {
                return Err(VmError::RuntimeError("string.pack: unsupported argument type".into()));
            };
            pvals.push(pv);
        }
        let bytes = pack::pack(fmt, &pvals).map_err(VmError::RuntimeError)?;
        Ok(vec![vm.alloc_bytes(bytes.into_boxed_slice())])
    });
    #[expect(clippy::cast_possible_wrap, reason = "lengths and positions are bounded by MAX_ALLOC_LEN, so they fit in i64")]
    let v_str_unpack = vm.make_cfn_val(|vm, args| {
        let fmt = str_arg(args, 0, "string.unpack")?;
        let data: &[u8] = match args.get(1) {
            // SAFETY: `v` is a string [live].
            Some(&v) if v.is_string() => unsafe { string_ref(v) }.as_bytes(),
            // SAFETY: `v` is a bytes value [live]; no other reference to it is held [excl].
            Some(&v) if v.is_bytes() => &unsafe { bytes_ref(v) }.data,
            _ => return Err(VmError::RuntimeError("string.unpack: bytes or string expected".into())),
        };
        let init = opt_int_arg(args, 2, "string.unpack", 1)?;
        let (vals, end_pos) = pack::unpack(fmt, data, init).map_err(VmError::RuntimeError)?;
        let mut out: Vec<Value> = vals.into_iter().map(|pv| match pv {
            pack::PackValue::Int(n) => vm.make_int(n),
            pack::PackValue::Float(f) => Value::float(f),
            pack::PackValue::Str(s) => vm.alloc_bytes(s.into_boxed_slice()),
        }).collect();
        out.push(vm.make_int((end_pos + 1) as i64));
        Ok(out)
    });
    #[expect(clippy::cast_possible_wrap, reason = "lengths and positions are bounded by MAX_ALLOC_LEN, so they fit in i64")]
    let v_str_packsize = vm.make_cfn_val(|vm, args| {
        let fmt = str_arg(args, 0, "string.packsize")?;
        let n = pack::packsize(fmt).map_err(VmError::RuntimeError)?;
        Ok(vec![vm.make_int(n as i64)])
    });

    {
        // SAFETY: `str_table_ptr` is the table allocated above [live]; nothing else refers to it yet.
        let st = unsafe { &mut *str_table_ptr.cast::<Table>() };
        let k = vm.intern("len");     st.raw_set(k, v_str_len, &mut vm.gc);
        let k = vm.intern("sub");     st.raw_set(k, v_str_sub, &mut vm.gc);
        let k = vm.intern("rep");     st.raw_set(k, v_str_rep, &mut vm.gc);
        let k = vm.intern("upper");   st.raw_set(k, v_str_upper, &mut vm.gc);
        let k = vm.intern("lower");   st.raw_set(k, v_str_lower, &mut vm.gc);
        let k = vm.intern("reverse"); st.raw_set(k, v_str_reverse, &mut vm.gc);
        let k = vm.intern("byte");    st.raw_set(k, v_str_byte, &mut vm.gc);
        let k = vm.intern("char");    st.raw_set(k, v_str_char, &mut vm.gc);
        let k = vm.intern("find");    st.raw_set(k, v_str_find, &mut vm.gc);
        let k = vm.intern("match");   st.raw_set(k, v_str_match, &mut vm.gc);
        let k = vm.intern("gmatch");  st.raw_set(k, v_str_gmatch, &mut vm.gc);
        let k = vm.intern("gsub");    st.raw_set(k, v_str_gsub, &mut vm.gc);
        let k = vm.intern("format");  st.raw_set(k, v_str_format, &mut vm.gc);
        let k = vm.intern("pack");    st.raw_set(k, v_str_pack, &mut vm.gc);
        let k = vm.intern("unpack");  st.raw_set(k, v_str_unpack, &mut vm.gc);
        let k = vm.intern("packsize"); st.raw_set(k, v_str_packsize, &mut vm.gc);
    }
    let str_table_val = Value::table(str_table_ptr);
    vm.string_lib = str_table_val;
    let meta_ptr = vm.gc.new_table();
    let k_index = vm.intern("__index");
    // SAFETY: `meta_ptr` is the table allocated above [live]; nothing else refers to it yet.
    unsafe { &mut *meta_ptr.cast::<Table>() }.raw_set(k_index, str_table_val, &mut vm.gc);
    vm.string_meta = Value::table(meta_ptr);
    let k_string = vm.intern("string");
    vm.globals.raw_set(k_string, str_table_val, &mut vm.gc);
}

#[expect(clippy::cast_possible_wrap, reason = "lengths and positions are bounded by MAX_ALLOC_LEN, so they fit in i64")]
fn pattern_captures(vm: &mut Vm, subj: &[u8], m: &pattern::Match) -> Vec<Value> {
    m.captures.iter().map(|c| match c {
        pattern::Capture::Position(p) => vm.make_int(*p as i64),
        pattern::Capture::Str(a, b) => vm.alloc_str(&String::from_utf8_lossy(&subj[*a..*b])),
    }).collect()
}

#[expect(clippy::cast_possible_wrap, reason = "lengths and positions are bounded by MAX_ALLOC_LEN, so they fit in i64")]
fn apply_gsub_repl(vm: &mut Vm, repl: Value, subj: &[u8], m: &pattern::Match, whole: &[u8]) -> VmResult<Option<Vec<u8>>> {
    let cap_bytes = |i: usize| -> Vec<u8> {
        if m.captures.is_empty() { return whole.to_vec(); }
        match &m.captures[i] {
            pattern::Capture::Str(a, b) => subj[*a..*b].to_vec(),
            pattern::Capture::Position(p) => p.to_string().into_bytes(),
        }
    };
    if repl.is_string() {
        // SAFETY: `repl` is a string [live].
        let rb = unsafe { string_ref(repl) }.as_bytes().to_vec();
        let mut result = Vec::new();
        let mut i = 0;
        while i < rb.len() {
            if rb[i] == b'%' && i + 1 == rb.len() {
                return Err(VmError::RuntimeError("invalid use of '%' in replacement string".into()));
            }
            if rb[i] == b'%' && i + 1 < rb.len() {
                let c = rb[i + 1];
                if c == b'%' { result.push(b'%'); }
                else if c == b'0' { result.extend_from_slice(whole); }
                else if c.is_ascii_digit() {
                    let idx = (c - b'1') as usize;
                    if m.captures.is_empty() {
                        if idx != 0 {
                            return Err(VmError::RuntimeError("invalid capture index in replacement string".into()));
                        }
                        result.extend_from_slice(whole);
                    } else {
                        if idx >= m.captures.len() {
                            return Err(VmError::RuntimeError("invalid capture index in replacement string".into()));
                        }
                        result.extend_from_slice(&cap_bytes(idx));
                    }
                } else {
                    return Err(VmError::RuntimeError("invalid use of '%' in replacement string".into()));
                }
                i += 2;
            } else {
                result.push(rb[i]);
                i += 1;
            }
        }
        return Ok(Some(result));
    }
    if repl.is_table() {
        let key = if m.captures.is_empty() {
            vm.alloc_str(&String::from_utf8_lossy(whole))
        } else {
            match &m.captures[0] {
                pattern::Capture::Str(a, b) => vm.alloc_str(&String::from_utf8_lossy(&subj[*a..*b])),
                pattern::Capture::Position(p) => vm.make_int(*p as i64),
            }
        };
        // SAFETY: `repl` is a table [live]; no other reference to it is held [excl].
        let v = unsafe { table_ref(repl) }.raw_get(key);
        return gsub_result_value(v);
    }
    if get_cfn(repl).is_some() || get_proto_callable(repl).is_some() {
        let call_args: Vec<Value> = if m.captures.is_empty() {
            vec![vm.alloc_str(&String::from_utf8_lossy(whole))]
        } else {
            pattern_captures(vm, subj, m)
        };
        let result = vm.call_value_multi(repl, &call_args)?;
        let v = result.into_iter().next().unwrap_or(Value::nil());
        return gsub_result_value(v);
    }
    Err(VmError::RuntimeError("bad argument to 'gsub' (string/function/table expected)".into()))
}

fn gsub_result_value(v: Value) -> VmResult<Option<Vec<u8>>> {
    if !v.is_truthy() { return Ok(None); }
    // SAFETY: `v` is a string [live].
    if v.is_string() { return Ok(Some(unsafe { string_ref(v) }.as_bytes().to_vec())); }
    if v.is_number() { return Ok(Some(format!("{v}").into_bytes())); }
    Err(VmError::RuntimeError("invalid replacement value (a table/function must return a string/number/false/nil)".into()))
}

#[expect(clippy::cast_possible_truncation, clippy::cast_possible_wrap, clippy::cast_sign_loss, reason = "Lua string index normalization: the sign is checked and results are clamped to len")]
fn lua_str_start(len: usize, i: i64) -> usize {
    if i > 0 { ((i - 1) as usize).min(len) }
    else if i < 0 { (len as i64 + i).max(0) as usize }
    else { 0 }
}

#[expect(clippy::cast_possible_truncation, clippy::cast_possible_wrap, clippy::cast_sign_loss, reason = "Lua string index normalization: the sign is checked and results are clamped to len")]
fn lua_str_end(len: usize, j: i64) -> usize {
    if j >= 0 { (j as usize).min(len) }
    else { (len as i64 + j + 1).max(0) as usize }
}

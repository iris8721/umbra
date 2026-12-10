use super::*;
use super::format::string_format;

pub(crate) fn open(vm: &mut Vm) {
    let str_table_ptr = alloc_table_raw();
    vm.gc.register(str_table_ptr);

    let v_str_len = vm.make_cfn_val(|args| {
        Ok(vec![Value::int(str_arg(args, 0, "string.len")?.len() as i64)])
    });
    let v_str_sub = vm.make_cfn_val(|args| {
        let s = str_arg(args, 0, "string.sub")?;
        let len = s.len();
        let i = opt_int_arg(args, 1, "string.sub", 1)?;
        let j = opt_int_arg(args, 2, "string.sub", -1)?;
        let start = lua_str_start(len, i);
        let end   = lua_str_end(len, j);
        if start >= end { return Ok(vec![alloc_string_val("")]); }
        Ok(vec![alloc_string_val(&String::from_utf8_lossy(&s.as_bytes()[start..end]))])
    });
    let v_str_rep = vm.make_cfn_val(|args| {
        let s = str_arg(args, 0, "string.rep")?;
        let n = int_arg(args.get(1).copied().unwrap_or(Value::nil()), "string.rep")?;
        let sep = match args.get(2) {
            None => String::new(),
            Some(&v) if v.is_string() => unsafe { string_ref(v) }.to_owned(),
            Some(&v) if v.is_number() => coerce_to_concat_str(v),
            Some(_) => return Err(VmError::RuntimeError("string.rep: string expected".into())),
        };
        if n <= 0 || (s.is_empty() && sep.is_empty()) { return Ok(vec![alloc_string_val("")]); }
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
        let len = buf.len();
        let raw = alloc_string_owned(buf, len);
        CURRENT_VM.with(|c| {
            let ptr = c.get();
            if !ptr.is_null() { unsafe { &mut *ptr }.gc.register(raw); }
        });
        Ok(vec![Value::string(raw)])
    });
    let v_str_upper = vm.make_cfn_val(|args| {
        // C-locale toupper: ASCII only, like Lua. Byte-wise mapping keeps
        // multibyte UTF-8 sequences untouched.
        let bytes: Vec<u8> = str_arg(args, 0, "string.upper")?.bytes()
            .map(|b| b.to_ascii_uppercase()).collect();
        Ok(vec![alloc_string_val(&String::from_utf8_lossy(&bytes))])
    });
    let v_str_lower = vm.make_cfn_val(|args| {
        let bytes: Vec<u8> = str_arg(args, 0, "string.lower")?.bytes()
            .map(|b| b.to_ascii_lowercase()).collect();
        Ok(vec![alloc_string_val(&String::from_utf8_lossy(&bytes))])
    });
    let v_str_reverse = vm.make_cfn_val(|args| {
        // Byte reversal like Lua; slicing mid-character re-validates.
        let mut bytes: Vec<u8> = str_arg(args, 0, "string.reverse")?.as_bytes().to_vec();
        bytes.reverse();
        Ok(vec![alloc_string_val(&String::from_utf8_lossy(&bytes))])
    });
    let v_str_byte = vm.make_cfn_val(|args| {
        let s = str_arg(args, 0, "string.byte")?;
        let i = opt_int_arg(args, 1, "string.byte", 1)?;
        let j = opt_int_arg(args, 2, "string.byte", i)?;
        let start = lua_str_start(s.len(), i);
        let end   = lua_str_end(s.len(), j).min(s.len());
        if end.saturating_sub(start) > MAX_ALLOC_LEN / 8 {
            return Err(VmError::RuntimeError("string.byte: string slice too long".into()));
        }
        let bytes = s.as_bytes();
        Ok((start..end).map(|k| Value::int(bytes[k] as i64)).collect())
    });
    let v_str_char = vm.make_cfn_val(|args| {
        let mut s = String::with_capacity(args.len());
        for &v in args {
            let n = int_arg(v, "string.char")?;
            let b = u8::try_from(n).map_err(|_| VmError::RuntimeError("string.char: value out of range".into()))?;
            s.push(b as char);
        }
        Ok(vec![alloc_string_val(&s)])
    });
    let v_str_find = vm.make_cfn_val(|args| {
        let s = str_arg(args, 0, "string.find")?;
        let pat = str_arg(args, 1, "string.find")?;
        let init = match args.get(2) { None => 1, Some(&v) => int_arg(v, "string.find")? };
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
                ret.extend(pattern_captures(s.as_bytes(), &m));
                Ok(ret)
            }
            Ok(None) => Ok(vec![Value::nil()]),
            Err(e) => Err(VmError::RuntimeError(format!("string.find: {e}"))),
        }
    });
    let v_str_match = vm.make_cfn_val(|args| {
        let s = str_arg(args, 0, "string.match")?;
        let pat = str_arg(args, 1, "string.match")?;
        let init = match args.get(2) { None => 1, Some(&v) => int_arg(v, "string.match")? };
        if init > s.len() as i64 + 1 { return Ok(vec![Value::nil()]); }
        let start = lua_str_start(s.len(), init);
        match pattern::find_from(s.as_bytes(), pat.as_bytes(), start) {
            Ok(Some(m)) => {
                if m.captures.is_empty() {
                    Ok(vec![alloc_string_val(&String::from_utf8_lossy(&s.as_bytes()[m.start..m.end]))])
                } else {
                    Ok(pattern_captures(s.as_bytes(), &m))
                }
            }
            Ok(None) => Ok(vec![Value::nil()]),
            Err(e) => Err(VmError::RuntimeError(format!("string.match: {e}"))),
        }
    });
    let v_str_gmatch = vm.make_cfn_val(|args| {
        let s = str_arg(args, 0, "string.gmatch")?.to_owned();
        let pat = str_arg(args, 1, "string.gmatch")?.to_owned();
        let init = match args.get(2) { None => 1, Some(&v) => int_arg(v, "string.gmatch")? };
        let pos = Cell::new(if init > s.len() as i64 + 1 { usize::MAX }
                            else { lua_str_start(s.len(), init) });
        let iter_val = CURRENT_VM.with(|c| {
            let vm_ptr = c.get();
            if vm_ptr.is_null() { return Value::nil(); }
            unsafe { &mut *vm_ptr }.make_cfn_val(move |_args| {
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
                            Ok(vec![alloc_string_val(&String::from_utf8_lossy(&sb[m.start..m.end]))])
                        } else {
                            Ok(pattern_captures(sb, &m))
                        }
                    }
                    Ok(None) => { pos.set(sb.len() + 1); Ok(vec![Value::nil()]) }
                    Err(e) => Err(VmError::RuntimeError(format!("string.gmatch: {e}"))),
                }
            })
        });
        Ok(vec![iter_val])
    });
    let v_str_gsub = vm.make_cfn_val(|args| {
        let s = str_arg(args, 0, "string.gsub")?;
        let pat = str_arg(args, 1, "string.gsub")?;
        let repl = args.get(2).copied().unwrap_or(Value::nil());
        let max_n = match args.get(3) { None => i64::MAX, Some(&v) => int_arg(v, "string.gsub")? };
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
            match apply_gsub_repl(repl, sb, &m, whole)? {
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
        Ok(vec![alloc_string_val(&String::from_utf8_lossy(&out)), Value::int(count)])
    });
    let v_str_format = vm.make_cfn_val(|args| {
        let fmt = str_arg(args, 0, "string.format")?;
        string_format(fmt, if args.len() > 1 { &args[1..] } else { &[] })
    });
    // Packed output is arbitrary binary, so it comes back as a bytes
    // value — strings stay UTF-8 text. unpack accepts bytes or a string
    // and returns bytes for its string fields.
    let v_str_pack = vm.make_cfn_val(|args| {
        let fmt = str_arg(args, 0, "string.pack")?;
        let mut pvals = Vec::new();
        for &v in args.get(1..).unwrap_or(&[]) {
            let pv = if v.is_string() {
                pack::PackValue::Str(unsafe { string_ref(v) }.as_bytes().to_vec())
            } else if v.is_bytes() {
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
        Ok(vec![alloc_bytes_val(&bytes)])
    });
    let v_str_unpack = vm.make_cfn_val(|args| {
        let fmt = str_arg(args, 0, "string.unpack")?;
        let data: &[u8] = match args.get(1) {
            Some(&v) if v.is_string() => unsafe { string_ref(v) }.as_bytes(),
            Some(&v) if v.is_bytes() => &unsafe { bytes_ref(v) }.data,
            _ => return Err(VmError::RuntimeError("string.unpack: bytes or string expected".into())),
        };
        let init = match args.get(2) { None => 1, Some(&v) => int_arg(v, "string.unpack")? };
        let (vals, end_pos) = pack::unpack(fmt, data, init).map_err(VmError::RuntimeError)?;
        let mut out: Vec<Value> = vals.into_iter().map(|pv| match pv {
            pack::PackValue::Int(n) => make_int_via_current_vm(n),
            pack::PackValue::Float(f) => Value::float(f),
            pack::PackValue::Str(s) => alloc_bytes_val(&s),
        }).collect();
        out.push(make_int_via_current_vm((end_pos + 1) as i64));
        Ok(out)
    });
    let v_str_packsize = vm.make_cfn_val(|args| {
        let fmt = str_arg(args, 0, "string.packsize")?;
        let n = pack::packsize(fmt).map_err(VmError::RuntimeError)?;
        Ok(vec![make_int_via_current_vm(n as i64)])
    });

    {
        let st = unsafe { &mut *(str_table_ptr as *mut Table) };
        let k = vm.intern("len");     st.raw_set(k, v_str_len);
        let k = vm.intern("sub");     st.raw_set(k, v_str_sub);
        let k = vm.intern("rep");     st.raw_set(k, v_str_rep);
        let k = vm.intern("upper");   st.raw_set(k, v_str_upper);
        let k = vm.intern("lower");   st.raw_set(k, v_str_lower);
        let k = vm.intern("reverse"); st.raw_set(k, v_str_reverse);
        let k = vm.intern("byte");    st.raw_set(k, v_str_byte);
        let k = vm.intern("char");    st.raw_set(k, v_str_char);
        let k = vm.intern("find");    st.raw_set(k, v_str_find);
        let k = vm.intern("match");   st.raw_set(k, v_str_match);
        let k = vm.intern("gmatch");  st.raw_set(k, v_str_gmatch);
        let k = vm.intern("gsub");    st.raw_set(k, v_str_gsub);
        let k = vm.intern("format");  st.raw_set(k, v_str_format);
        let k = vm.intern("pack");    st.raw_set(k, v_str_pack);
        let k = vm.intern("unpack");  st.raw_set(k, v_str_unpack);
        let k = vm.intern("packsize"); st.raw_set(k, v_str_packsize);
    }
    let str_table_val = Value::table(str_table_ptr);
    vm.string_lib = str_table_val;
    let meta_ptr = alloc_table_raw();
    vm.gc.register(meta_ptr);
    let k_index = vm.intern("__index");
    unsafe { &mut *(meta_ptr as *mut Table) }.raw_set(k_index, str_table_val);
    let string_meta = Value::table(meta_ptr);
    // Immortal, like the interned constant strings it sits with.
    vm.const_strings.push(string_meta);
    super::base::register_getmetatable(vm, string_meta);
    let k_string = vm.intern("string");
    vm.globals.raw_set(k_string, str_table_val);
}

fn pattern_captures(subj: &[u8], m: &pattern::Match) -> Vec<Value> {
    m.captures.iter().map(|c| match c {
        pattern::Capture::Position(p) => make_int_via_current_vm(*p as i64),
        pattern::Capture::Str(a, b) => alloc_string_val(&String::from_utf8_lossy(&subj[*a..*b])),
    }).collect()
}

fn apply_gsub_repl(repl: Value, subj: &[u8], m: &pattern::Match, whole: &[u8]) -> VmResult<Option<Vec<u8>>> {
    let cap_bytes = |i: usize| -> Vec<u8> {
        if m.captures.is_empty() { return whole.to_vec(); }
        match &m.captures[i] {
            pattern::Capture::Str(a, b) => subj[*a..*b].to_vec(),
            pattern::Capture::Position(p) => p.to_string().into_bytes(),
        }
    };
    if repl.is_string() {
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
            alloc_string_val(&String::from_utf8_lossy(whole))
        } else {
            match &m.captures[0] {
                pattern::Capture::Str(a, b) => alloc_string_val(&String::from_utf8_lossy(&subj[*a..*b])),
                pattern::Capture::Position(p) => make_int_via_current_vm(*p as i64),
            }
        };
        let v = unsafe { table_ref(repl) }.raw_get(key);
        return gsub_result_value(v);
    }
    if get_cfn(repl).is_some() || get_proto_callable(repl).is_some() {
        let call_args: Vec<Value> = if m.captures.is_empty() {
            vec![alloc_string_val(&String::from_utf8_lossy(whole))]
        } else {
            pattern_captures(subj, m)
        };
        let result = CURRENT_VM.with(|c| {
            let vm_ptr = c.get();
            if vm_ptr.is_null() { return Err(VmError::RuntimeError("no VM context".into())); }
            unsafe { &mut *vm_ptr }.call_value_isolated(repl, &call_args)
        })?;
        let v = result.into_iter().next().unwrap_or(Value::nil());
        return gsub_result_value(v);
    }
    Err(VmError::RuntimeError("bad argument to 'gsub' (string/function/table expected)".into()))
}

fn gsub_result_value(v: Value) -> VmResult<Option<Vec<u8>>> {
    if !v.is_truthy() { return Ok(None); }
    if v.is_string() { return Ok(Some(unsafe { string_ref(v) }.as_bytes().to_vec())); }
    if v.is_number() { return Ok(Some(format!("{v}").into_bytes())); }
    Err(VmError::RuntimeError("invalid replacement value (a table/function must return a string/number/false/nil)".into()))
}

fn lua_str_start(len: usize, i: i64) -> usize {
    if i > 0 { ((i - 1) as usize).min(len) }
    else if i < 0 { (len as i64 + i).max(0) as usize }
    else { 0 }
}

fn lua_str_end(len: usize, j: i64) -> usize {
    if j >= 0 { (j as usize).min(len) }
    else { (len as i64 + j + 1).max(0) as usize }
}

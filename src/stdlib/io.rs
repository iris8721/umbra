use super::*;

pub(crate) fn open(vm: &mut Vm) {
    let io_table_ptr = alloc_table_raw();
    vm.gc.register(io_table_ptr);

    let v_io_write = vm.make_cfn_val(|args| {
        let mut out = String::new();
        for &v in args {
            if v.is_string() { out.push_str(unsafe { string_ref(v) }); }
            else if v.is_number() { out.push_str(&format!("{v}")); }
            else { return Err(VmError::RuntimeError("io.write: string or number expected".into())); }
        }
        emit_line(out, false);
        Ok(vec![])
    });
    let v_io_read = vm.make_cfn_val(|args| {
        let fmts: Vec<Value> = if args.is_empty() { vec![Value::nil()] } else { args.to_vec() };
        let mut out = Vec::new();
        for fv in fmts {
            let v = read_stdin_format(&fv)?;
            if v.is_nil() { return Ok(vec![Value::nil()]); }
            out.push(v);
        }
        Ok(out)
    });
    let v_io_open = vm.make_cfn_val(|args| {
        let path = str_arg(args, 0, "io.open")?.to_owned();
        let mode = match args.get(1) {
            None => "r".to_owned(),
            Some(&v) if v.is_string() => unsafe { string_ref(v) }.to_owned(),
            Some(_) => return Err(VmError::RuntimeError("io.open: string expected".into())),
        };
        let binary = mode.ends_with('b');
        let mode = mode.trim_end_matches('b');
        let mut opts = std::fs::OpenOptions::new();
        match mode {
            "r"  => { opts.read(true); }
            "w"  => { opts.write(true).create(true).truncate(true); }
            "a"  => { opts.append(true).create(true); }
            "r+" => { opts.read(true).write(true); }
            "w+" => { opts.read(true).write(true).create(true).truncate(true); }
            "a+" => { opts.read(true).append(true).create(true); }
            _ => return Err(VmError::RuntimeError(format!("io.open: invalid mode '{mode}'"))),
        }
        let file = match opts.open(&path) {
            Ok(f) => f,
            Err(e) => return Ok(vec![Value::nil(), alloc_string_val(&format!("{path}: {e}"))]),
        };
        let file = std::rc::Rc::new(std::cell::RefCell::new(Some(file)));

        let handle_val = CURRENT_VM.with(|c| -> Value {
            let vm_ptr = c.get();
            if vm_ptr.is_null() { return Value::nil(); }
            let vm = unsafe { &mut *vm_ptr };

            let f = file.clone();
            let v_read = vm.make_cfn_val(move |args| {
                let mut guard = f.borrow_mut();
                let file = guard.as_mut()
                    .ok_or_else(|| VmError::RuntimeError("attempt to use a closed file".into()))?;
                let fmts: Vec<Value> = if args.len() <= 1 { vec![Value::nil()] } else { args[1..].to_vec() };
                let mut out = Vec::new();
                for fv in fmts {
                    let v = read_file_format(file, &fv, binary)?;
                    if v.is_nil() { return Ok(vec![Value::nil()]); }
                    out.push(v);
                }
                Ok(out)
            });

            // The handle table exists before the method closures so
            // file:write can return it (Lua returns the file for chaining).
            let ft_ptr = alloc_table_raw();
            vm.gc.register(ft_ptr);
            let handle = Value::table(ft_ptr);

            let f = file.clone();
            // The handle is an upvalue (traced), not a Rust capture: the
            // handle table and this method reference each other.
            let v_write = vm.make_native_closure(vec![handle], move |up, args| {
                let mut guard = f.borrow_mut();
                let file = guard.as_mut()
                    .ok_or_else(|| VmError::RuntimeError("attempt to use a closed file".into()))?;
                use std::io::Write;
                let mut out: Vec<u8> = Vec::new();
                for &v in args.get(1..).unwrap_or(&[]) {
                    if v.is_string() { out.extend_from_slice(unsafe { string_ref(v) }.as_bytes()); }
                    else if v.is_bytes() { out.extend_from_slice(&unsafe { bytes_ref(v) }.data); }
                    else if v.is_number() { out.extend_from_slice(format!("{v}").as_bytes()); }
                    else { return Err(VmError::RuntimeError("file:write: string, bytes or number expected".into())); }
                }
                file.write_all(&out)
                    .map_err(|e| VmError::RuntimeError(format!("file:write: {e}")))?;
                Ok(vec![up[0]])
            });

            let f = file.clone();
            let v_close = vm.make_cfn_val(move |_args| {
                f.borrow_mut().take();
                Ok(vec![Value::bool(true)])
            });

            let f = file.clone();
            let v_lines = vm.make_cfn_val(move |_args| {
                let f = f.clone();
                let iter_val = CURRENT_VM.with(|c| {
                    let vm_ptr = c.get();
                    if vm_ptr.is_null() { return Value::nil(); }
                    unsafe { &mut *vm_ptr }.make_cfn_val(move |_args| {
                        let mut guard = f.borrow_mut();
                        let file = guard.as_mut()
                            .ok_or_else(|| VmError::RuntimeError("attempt to use a closed file".into()))?;
                        match read_line_from_file(file)? {
                            // Lua closes the file when its lines iterator
                            // reaches EOF.
                            None => { guard.take(); Ok(vec![Value::nil()]) }
                            Some(mut l) => {
                                while l.last().is_some_and(|&c| c == b'\n' || c == b'\r') { l.pop(); }
                                Ok(vec![alloc_string_val(&String::from_utf8_lossy(&l))])
                            }
                        }
                    })
                });
                Ok(vec![iter_val])
            });

            let ft = unsafe { &mut *(ft_ptr as *mut Table) };
            let k = vm.intern("read");  ft.raw_set(k, v_read);
            let k = vm.intern("write"); ft.raw_set(k, v_write);
            let k = vm.intern("close"); ft.raw_set(k, v_close);
            let k = vm.intern("lines"); ft.raw_set(k, v_lines);
            handle
        });
        Ok(vec![handle_val])
    });
    let v_io_lines = vm.make_cfn_val(|args| {
        let path = str_arg(args, 0, "io.lines")?.to_owned();
        let file = match std::fs::File::open(&path) {
            Ok(f) => f,
            Err(e) => return Err(VmError::RuntimeError(format!("io.lines: cannot open '{path}': {e}"))),
        };
        let file = std::rc::Rc::new(std::cell::RefCell::new(Some(file)));
        let iter_val = CURRENT_VM.with(|c| {
            let vm_ptr = c.get();
            if vm_ptr.is_null() { return Value::nil(); }
            unsafe { &mut *vm_ptr }.make_cfn_val(move |_args| {
                let mut guard = file.borrow_mut();
                let f = guard.as_mut()
                    .ok_or_else(|| VmError::RuntimeError("attempt to use a closed file".into()))?;
                match read_line_from_file(f)? {
                    None => { guard.take(); Ok(vec![Value::nil()]) }
                    Some(mut l) => {
                        while l.last().is_some_and(|&c| c == b'\n' || c == b'\r') { l.pop(); }
                        Ok(vec![alloc_string_val(&String::from_utf8_lossy(&l))])
                    }
                }
            })
        });
        Ok(vec![iter_val])
    });
    let v_io_close = vm.make_cfn_val(|args| {
        let h = args.first().copied().unwrap_or(Value::nil());
        if !h.is_table() { return Err(VmError::RuntimeError("io.close: file expected".into())); }
        let close = unsafe { table_ref(h) }.raw_get(alloc_string_val("close"));
        CURRENT_VM.with(|c| {
            let vm_ptr = c.get();
            if vm_ptr.is_null() { return Err(VmError::RuntimeError("no VM context".into())); }
            unsafe { &mut *vm_ptr }.call_value_isolated(close, &[h])
        })
    });
    {
        let iot = unsafe { &mut *(io_table_ptr as *mut Table) };
        let k = vm.intern("write"); iot.raw_set(k, v_io_write);
        let k = vm.intern("read");  iot.raw_set(k, v_io_read);
        let k = vm.intern("open");  iot.raw_set(k, v_io_open);
        let k = vm.intern("lines"); iot.raw_set(k, v_io_lines);
        let k = vm.intern("close"); iot.raw_set(k, v_io_close);
    }
    let k_io = vm.intern("io");
    vm.globals.raw_set(k_io, Value::table(io_table_ptr));
}

// No BufReader: the same File is shared (via Rc<RefCell<>>) between a file
// handle's read/write closures, and buffering reads would desync an
// interleaved read/write sequence on "r+"/"w+"/"a+" handles.
fn read_line_from_file(file: &mut std::fs::File) -> VmResult<Option<Vec<u8>>> {
    use std::io::Read;
    let mut bytes: Vec<u8> = Vec::new();
    let mut byte = [0u8; 1];
    loop {
        match file.read(&mut byte) {
            Ok(0) => break,
            Ok(_) => {
                bytes.push(byte[0]);
                if byte[0] == b'\n' { break; }
            }
            Err(e) => return Err(VmError::RuntimeError(format!("file:read: {e}"))),
        }
    }
    if bytes.is_empty() { return Ok(None); }
    Ok(Some(bytes))
}

// Lua's str_to_number on a maximal prefix: returns (value, bytes consumed
// from the start of `s`, leading whitespace included). Accepts decimal
// ints/floats, hex ints (wrapping) and hex floats, inf/nan.
fn str_to_number_prefix(s: &str) -> Option<(Value, usize)> {
    let ws = s.len() - s.trim_start().len();
    let t = s.trim_start();
    // Try every prefix length, longest first — cheap because numeric prefixes
    // are short; stops at the first parseable one.
    for end in (1..=t.len()).rev() {
        if !t.is_char_boundary(end) { continue; }
        let cand = &t[..end];
        let (neg, body) = match cand.strip_prefix('-') { Some(r) => (true, r), None => (false, cand) };
        let body = body.strip_prefix('+').unwrap_or(body);
        if let Some(hex) = body.strip_prefix("0x").or_else(|| body.strip_prefix("0X")) {
            if !hex.is_empty() && hex.bytes().all(|b| (b as char).is_ascii_hexdigit()) {
                let mut n: u64 = 0;
                for c in hex.bytes() { n = n.wrapping_mul(16).wrapping_add((c as char).to_digit(16).unwrap() as u64); }
                let n = n as i64;
                return Some((make_int_via_current_vm(if neg { n.wrapping_neg() } else { n }), ws + end));
            }
            if let Ok(f) = crate::lexer::parse_hex_float(body) {
                return Some((Value::float(if neg { -f } else { f }), ws + end));
            }
            continue;
        }
        if let Ok(n) = cand.parse::<i64>() {
            return Some((make_int_via_current_vm(n), ws + end));
        }
        if let Ok(f) = cand.parse::<f64>() {
            return Some((Value::float(f), ws + end));
        }
    }
    None
}

// Reads a Lua "n" format from a seekable file: skip whitespace, take the
// longest valid numeric prefix, then seek back the unread tail.
fn read_number_from_file(file: &mut std::fs::File) -> VmResult<Value> {
    use std::io::{Read, Seek};
    let mut buf: Vec<u8> = Vec::new();
    let mut byte = [0u8; 1];
    loop {
        match file.read(&mut byte) {
            Ok(0) => break,
            Ok(_) => {
                let b = byte[0];
                buf.push(b);
                let numeric = b.is_ascii_alphanumeric() || matches!(b, b'.' | b'+' | b'-' | b'_');
                let still_ws = buf.iter().all(|c| c.is_ascii_whitespace());
                if !numeric && !still_ws { break; }
            }
            Err(e) => return Err(VmError::RuntimeError(format!("file:read: {e}"))),
        }
    }
    let text = String::from_utf8_lossy(&buf);
    let (v, used) = match str_to_number_prefix(&text) {
        Some(r) => r,
        None => (Value::nil(), 0),
    };
    let unread = buf.len() - used;
    if unread > 0 {
        let _ = file.seek(std::io::SeekFrom::Current(-(unread as i64)));
    }
    Ok(v)
}

fn read_file_format(file: &mut std::fs::File, fv: &Value, binary: bool) -> VmResult<Value> {
    use std::io::{Read, Seek};
    if fv.is_number() {
        let n = int_arg(*fv, "file:read")?;
        if n < 0 { return Err(VmError::RuntimeError("file:read: invalid length".into())); }
        if n == 0 {
            // Probe for EOF: empty string if more data, nil at EOF.
            let mut b = [0u8; 1];
            return match file.read(&mut b) {
                Ok(0) => Ok(Value::nil()),
                Ok(_) => {
                    let _ = file.seek(std::io::SeekFrom::Current(-1));
                    Ok(if binary { alloc_bytes_new(0) } else { alloc_string_val("") })
                }
                Err(e) => Err(VmError::RuntimeError(format!("file:read: {e}"))),
            };
        }
        let buf = read_up_to(file, n, "file:read")?;
        if buf.is_empty() { return Ok(Value::nil()); }
        return Ok(if binary { alloc_bytes_val(&buf) } else { alloc_string_val(&String::from_utf8_lossy(&buf)) });
    }
    let fmt = if fv.is_string() {
        unsafe { string_ref(*fv) }.trim_start_matches('*').to_owned()
    } else if fv.is_nil() {
        "l".to_owned()
    } else {
        return Err(VmError::RuntimeError("file:read: invalid format".into()));
    };
    match fmt.as_str() {
        "a" => {
            let mut buf = Vec::new();
            file.read_to_end(&mut buf)
                .map_err(|e| VmError::RuntimeError(format!("file:read: {e}")))?;
            Ok(if binary { alloc_bytes_val(&buf) }
               else { alloc_string_val(&String::from_utf8_lossy(&buf)) })
        }
        "n" => read_number_from_file(file),
        "l" => match read_line_from_file(file)? {
            None => Ok(Value::nil()),
            Some(mut l) => {
                while l.last().is_some_and(|&c| c == b'\n' || c == b'\r') { l.pop(); }
                Ok(if binary { alloc_bytes_val(&l) } else { alloc_string_val(&String::from_utf8_lossy(&l)) })
            }
        },
        "L" => match read_line_from_file(file)? {
            None => Ok(Value::nil()),
            Some(l) => Ok(if binary { alloc_bytes_val(&l) } else { alloc_string_val(&String::from_utf8_lossy(&l)) }),
        },
        _ => Err(VmError::RuntimeError(format!("file:read: invalid format '{fmt}'"))),
    }
}

fn read_stdin_format(fv: &Value) -> VmResult<Value> {
    use std::io::Read;
    if fv.is_number() {
        let n = int_arg(*fv, "io.read")?;
        if n < 0 { return Err(VmError::RuntimeError("io.read: invalid length".into())); }
        let buf = read_up_to(std::io::stdin().lock(), n, "io.read")?;
        if buf.is_empty() && n > 0 { return Ok(Value::nil()); }
        return Ok(alloc_string_val(&String::from_utf8_lossy(&buf)));
    }
    let fmt = if fv.is_string() {
        unsafe { string_ref(*fv) }.trim_start_matches('*').to_owned()
    } else if fv.is_nil() {
        "l".to_owned()
    } else {
        return Err(VmError::RuntimeError("io.read: invalid format".into()));
    };
    match fmt.as_str() {
        "a" => {
            let mut buf = String::new();
            std::io::stdin().read_to_string(&mut buf)
                .map_err(|e| VmError::RuntimeError(format!("io.read: {e}")))?;
            Ok(alloc_string_val(&buf))
        }
        "n" => {
            // stdin isn't seekable, so the longest numeric prefix of the line
            // is taken and the rest of the line is consumed.
            let mut line = String::new();
            std::io::stdin().read_line(&mut line)
                .map_err(|e| VmError::RuntimeError(format!("io.read: {e}")))?;
            match str_to_number_prefix(&line) {
                Some((v, _)) => Ok(v),
                None => Ok(Value::nil()),
            }
        }
        "l" | "L" => {
            let mut line = String::new();
            let n = std::io::stdin().read_line(&mut line)
                .map_err(|e| VmError::RuntimeError(format!("io.read: {e}")))?;
            if n == 0 { return Ok(Value::nil()); }
            if fmt == "l" { while line.ends_with('\n') || line.ends_with('\r') { line.pop(); } }
            Ok(alloc_string_val(&line))
        }
        _ => Err(VmError::RuntimeError(format!("io.read: invalid format '{fmt}'"))),
    }
}

// Reads up to n bytes (fewer only at EOF), growing the buffer as data
// arrives instead of allocating n up front; results past MAX_ALLOC_LEN are
// an error rather than an allocation abort.
fn read_up_to(r: impl std::io::Read, n: i64, who: &str) -> VmResult<Vec<u8>> {
    use std::io::Read;
    let limit = (n as u64).min(MAX_ALLOC_LEN as u64 + 1);
    let mut buf = Vec::new();
    r.take(limit).read_to_end(&mut buf)
        .map_err(|e| VmError::RuntimeError(format!("{who}: {e}")))?;
    if buf.len() > MAX_ALLOC_LEN {
        return Err(VmError::RuntimeError(format!("{who}: result too large")));
    }
    Ok(buf)
}

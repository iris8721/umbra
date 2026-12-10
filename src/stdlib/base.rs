use super::*;
use std::cell::RefCell;

thread_local! {
    // Modules whose chunk is currently running, keyed by VM: a require that
    // finds its own name here is a cycle.
    static REQUIRE_LOADING: RefCell<Vec<(usize, String)>> = const { RefCell::new(Vec::new()) };
}

pub(crate) fn open(vm: &mut Vm) {
    vm.set_global_cfn("print", |args| {
        let mut parts = Vec::with_capacity(args.len());
        for &v in args { parts.push(tostring_value(v)?); }
        emit_line(parts.join("\t"), true);
        Ok(vec![])
    });

    vm.set_global_cfn("tostring", |args| {
        let v = args.first().copied().ok_or_else(||
            VmError::RuntimeError("tostring: value expected".into()))?;
        if v.is_string() { return Ok(vec![v]); }
        Ok(vec![alloc_string_val(&tostring_value(v)?)])
    });

    vm.set_global_cfn("tonumber", |args| {
        let v = args.first().copied().ok_or_else(||
            VmError::RuntimeError("tonumber: value expected".into()))?;
        // lua_isnoneornil: an absent or nil base means standard
        // conversion; the base itself is checked first either way.
        let base = match args.get(1) {
            None => None,
            Some(&b) if b.is_nil() => None,
            Some(&b) => Some(int_arg(b, "tonumber")?),
        };
        let Some(base) = base else {
            if v.is_number() { return Ok(vec![v]); }
            if !v.is_string() { return Ok(vec![Value::nil()]); }
            let s = unsafe { string_ref(v) };
            return Ok(vec![str_to_number(s).unwrap_or(Value::nil())]);
        };
        // With an explicit base the argument must be a string, like Lua.
        if !v.is_string() {
            return Err(VmError::RuntimeError("tonumber: string expected".into()));
        }
        if !(2..=36).contains(&base) {
            return Err(VmError::RuntimeError("tonumber: base out of range".into()));
        }
        // b_str2int: leading space skipped, optional sign, then digits
        // only — any trailing junk fails, and overflow wraps modulo 2^64.
        let s = unsafe { string_ref(v) };
        let mut t = s.trim();
        let neg = t.starts_with('-');
        if neg || t.starts_with('+') { t = &t[1..]; }
        if t.is_empty() { return Ok(vec![Value::nil()]); }
        let mut n: u64 = 0;
        for c in t.bytes() {
            let d = (c as char).to_digit(base as u32);
            match d { Some(d) => n = n.wrapping_mul(base as u64).wrapping_add(d as u64),
                      None => return Ok(vec![Value::nil()]) }
        }
        let n = n as i64;
        Ok(vec![make_int_via_current_vm(if neg { n.wrapping_neg() } else { n })])
    });

    vm.set_global_cfn("type", |args| {
        let v = args.first().copied().ok_or_else(||
            VmError::RuntimeError("bad argument #1 to 'type' (value expected)".into()))?;
        // Lua semantics: integers and floats are both "number";
        // math.type distinguishes them.
        let name = if v.is_number() { "number" } else { v.type_name() };
        Ok(vec![alloc_string_val(name)])
    });

    vm.set_global_cfn("assert", |args| {
        let v = args.first().copied().unwrap_or(Value::nil());
        if !v.is_truthy() {
            let msg = args.get(1).copied().unwrap_or(Value::nil());
            // Like Lua: a non-string message is thrown as-is so pcall
            // returns the original value; strings get the line prefix.
            if msg.is_nil() {
                return Err(VmError::RuntimeError("assertion failed!".into()));
            }
            if msg.is_string() {
                return Err(VmError::RuntimeError(unsafe { string_ref(msg) }.to_owned()));
            }
            return Err(VmError::Thrown(msg));
        }
        Ok(args.to_vec())
    });

    vm.set_global_cfn("error", |args| {
        let msg = args.first().copied().unwrap_or(Value::nil());
        let level = match args.get(1) {
            None => 1,
            Some(&v) => int_val(v).map_err(|_| {
                VmError::RuntimeError("bad argument #2 to 'error' (integer expected)".into())
            })?,
        };
        // Non-string messages are thrown as-is at any level (Lua semantics).
        if !msg.is_string() {
            return Err(VmError::Thrown(msg));
        }
        let s = unsafe { string_ref(msg) }.to_owned();
        // level 1 is prefixed by enrich_error_line from the innermost
        // frame; level 0 stays bare; level >= 2 attributes the error to an
        // outer frame here instead.
        if level <= 0 {
            return Err(VmError::Thrown(msg));
        }
        if level >= 2 {
            let prefixed = CURRENT_VM.with(|c| {
                let vm_ptr = c.get();
                if vm_ptr.is_null() { return s.clone(); }
                let vm = unsafe { &*vm_ptr };
                match vm.frames.len().checked_sub(level as usize).and_then(|i| vm.frames.get(i)) {
                    Some(frame) => {
                        let proto = unsafe { &*frame.proto };
                        let line = proto.lines.get(frame.pc.saturating_sub(1)).copied().unwrap_or(0);
                        format!("{}:{}: {}", chunk_name(proto), line, s)
                    }
                    None => s.clone(),
                }
            });
            return Err(VmError::Thrown(with_current_vm(|vm| vm.intern(&prefixed))
                .unwrap_or_else(|| alloc_string_val(&prefixed))));
        }
        Err(VmError::RuntimeError(s))
    });

    // Test-only hook to exercise the panic-catching path in call_value_isolated
    // without needing a real bug; never registered in a non-test build.
    #[cfg(test)]
    vm.set_global_cfn("__debug_panic", |_args| {
        panic!("__debug_panic: deliberate test panic");
    });

    vm.set_global_cfn("pcall", |args| {
        let fn_val = args.first().copied().unwrap_or(Value::nil());
        let call_args = if args.len() > 1 { args[1..].to_vec() } else { vec![] };
        CURRENT_VM.with(|c| {
            let vm_ptr = c.get();
            if vm_ptr.is_null() {
                return Ok(vec![Value::bool(false), alloc_string_val("no VM context")]);
            }
            let vm = unsafe { &mut *vm_ptr };
            let result = vm.call_value_multi(fn_val, &call_args);
            // The error is handled here: a later debug.traceback must not
            // report this call's stale stack.
            vm.last_traceback = None;
            match result {
                Ok(results) => {
                    let mut ret = vec![Value::bool(true)];
                    ret.extend(results);
                    Ok(ret)
                }
                Err(VmError::Thrown(v)) => Ok(vec![Value::bool(false), v]),
                Err(e) => {
                    let msg = vm.intern_pub(&e.to_string());
                    Ok(vec![Value::bool(false), msg])
                }
            }
        })
    });

    vm.set_global_cfn("xpcall", |args| {
        let fn_val = args.first().copied().unwrap_or(Value::nil());
        let handler = args.get(1).copied().unwrap_or(Value::nil());
        let call_args = if args.len() > 2 { args[2..].to_vec() } else { vec![] };
        CURRENT_VM.with(|c| {
            let vm_ptr = c.get();
            if vm_ptr.is_null() {
                return Ok(vec![Value::bool(false), alloc_string_val("no VM context")]);
            }
            let vm = unsafe { &mut *vm_ptr };
            let result = vm.call_value_multi(fn_val, &call_args);
            match result {
                Ok(results) => {
                    let mut ret = vec![Value::bool(true)];
                    ret.extend(results);
                    Ok(ret)
                }
                Err(e) => {
                    // Thrown values reach the handler as the original
                    // object; internal errors are stringified as before.
                    let msg = match e {
                        VmError::Thrown(v) => v,
                        other => vm.intern_pub(&other.to_string()),
                    };
                    // A failing handler is reported as such (its own error
                    // object, or a message naming the handler failure), never
                    // passed off as the original error.
                    let handled = match vm.call_value_multi(handler, &[msg]) {
                        Ok(h) => h,
                        Err(VmError::Thrown(v)) => vec![v],
                        Err(e) => vec![vm.intern_pub(&format!("error in error handling: {e}"))],
                    };
                    // Cleared only now: the handler itself may call
                    // debug.traceback to see the failing stack.
                    vm.last_traceback = None;
                    let mut ret = vec![Value::bool(false)];
                    ret.extend(handled);
                    Ok(ret)
                }
            }
        })
    });

    // Real filesystem access, like io/os; don't expose to untrusted scripts.
    vm.set_global_cfn("require", |args| {
        let name = str_arg(args, 0, "require")?.to_owned();
        CURRENT_VM.with(|c| {
            let vm_ptr = c.get();
            if vm_ptr.is_null() { return Err(VmError::RuntimeError("no VM context".into())); }
            let vm = unsafe { &mut *vm_ptr };
            if let Some(&cached) = vm.loaded_modules.get(&name) {
                return Ok(vec![cached]);
            }
            if name.split('.').any(|seg| seg.is_empty() || seg.contains(['/', '\\'])) {
                return Err(VmError::RuntimeError(format!("require: invalid module name '{name}'")));
            }
            let path = format!("{}.umbra", name.replace('.', "/"));
            let src = std::fs::read_to_string(&path)
                .map_err(|e| VmError::RuntimeError(format!("require: cannot open '{path}': {e}")))?;
            let (block, parse_errs) = crate::parse(&src);
            if let Some(e) = parse_errs.first() {
                return Err(VmError::RuntimeError(format!("require: {path}: {e}")));
            }
            let proto = crate::compile(block, Some(path.clone()))
                .map_err(|e| VmError::RuntimeError(format!("require: {path}: {e}")))?;
            // Marked while its chunk runs, so a cyclic require fails
            // instead of recursing until the stack gives out.
            let mark = (vm_ptr as usize, name.clone());
            let cyclic = REQUIRE_LOADING.with(|l| {
                let mut l = l.borrow_mut();
                if l.contains(&mark) { true } else { l.push(mark.clone()); false }
            });
            if cyclic {
                return Err(VmError::RuntimeError(format!("require: loop or previous error loading module '{name}'")));
            }
            let results = vm.exec_owned(proto);
            REQUIRE_LOADING.with(|l| l.borrow_mut().retain(|m| *m != mark));
            let result = results?.first().copied().unwrap_or(Value::bool(true));
            vm.loaded_modules.insert(name, result);
            Ok(vec![result])
        })
    });

    // Compiles a source string into a callable chunk; on a syntax error
    // returns none plus the message, Lua-style. The chunk's Proto is
    // owned by the VM (owned_protos) so the returned value stays valid.
    vm.set_global_cfn("load", |args| {
        let src = str_arg(args, 0, "load")?.to_owned();
        let chunkname = match args.get(1) {
            Some(v) if v.is_string() => Some(unsafe { string_ref(*v) }.to_owned()),
            _ => None,
        };
        CURRENT_VM.with(|c| {
            let vm_ptr = c.get();
            if vm_ptr.is_null() { return Err(VmError::RuntimeError("no VM context".into())); }
            let vm = unsafe { &mut *vm_ptr };
            let (block, parse_errs) = crate::parse(&src);
            if let Some(e) = parse_errs.first() {
                return Ok(vec![Value::nil(), vm.intern(&e.to_string())]);
            }
            match crate::compile(block, chunkname) {
                Err(e) => Ok(vec![Value::nil(), vm.intern(&e.to_string())]),
                Ok(proto) => {
                    let boxed = Box::new(proto);
                    let ptr: *const crate::chunk::Proto = &*boxed;
                    vm.owned_protos.push(boxed);
                    Ok(vec![Value::userdata(ptr as *mut u8)])
                }
            }
        })
    });

    {
        let iter_val = vm.make_cfn_val(|args| {
            let tbl = args.first().copied().unwrap_or(Value::nil());
            let idx = args.get(1).copied().unwrap_or(Value::nil());
            if !tbl.is_table() { return Ok(vec![Value::nil()]); }
            let i = idx.as_int()
                .or_else(|| idx.as_float().map(|f| f as i64))
                .unwrap_or(0);
            // Stops at maxinteger instead of wrapping around to mininteger.
            let Some(next_i) = i.checked_add(1) else { return Ok(vec![Value::nil()]) };
            let key = make_int_via_current_vm(next_i);
            let t = unsafe { &*(tbl.as_table().unwrap() as *const Table) };
            let mut v = t.raw_get(key);
            // Like Lua 5.4's lua_geti: a missing element goes through __index.
            // Plain tables never leave the raw path.
            if v.is_nil() && t.metatable.is_some() {
                v = with_current_vm(|vm| vm.index_miss(tbl, key))
                    .unwrap_or(Ok(Value::nil()))?;
            }
            if v.is_nil() { Ok(vec![Value::nil()]) }
            else { Ok(vec![key, v]) }
        });
        vm.set_global_cfn("ipairs", move |args| {
            let t = args.first().copied().unwrap_or(Value::nil());
            if !t.is_table() {
                return Err(VmError::RuntimeError("ipairs: expected table".into()));
            }
            Ok(vec![iter_val, t, Value::int(0)])
        });
    }

    {
        let next_val = vm.make_cfn_val(|args| {
            let tbl = args.first().copied().unwrap_or(Value::nil());
            let key = args.get(1).copied().unwrap_or(Value::nil());
            if !tbl.is_table() {
                return Err(VmError::RuntimeError("next: expected table".into()));
            }
            let t = unsafe { &*(tbl.as_table().unwrap() as *const Table) };
            // Keys are stored normalized: an integral float names the same
            // slot as the integer, so next(t, 1.0) resumes after key 1.
            let key = match key.as_float() {
                Some(f) if f.fract() == 0.0 && (-9223372036854775808.0..9223372036854775808.0).contains(&f) =>
                    make_int_via_current_vm(f as i64),
                _ => key,
            };
            // Resume by position instead of rescanning: an int key inside
            // the array part continues at that index (even if the slot was
            // cleared since: Lua allows clearing fields mid-traversal);
            // anything else is in the hash, so the array part is done and
            // the scan continues after the key's slot. A deleted hash key
            // is found through its tombstone; a never-present key resumes
            // where it would have sat, which is strictly more useful than
            // Lua's "invalid key" error.
            let mut ai = 0usize;
            let mut hi = 0usize;
            if !key.is_nil() {
                let in_array = key.as_int().filter(|&i| i >= 1 && (i as usize) <= t.array.len());
                if let Some(i) = in_array {
                    ai = i as usize;
                } else {
                    ai = t.array.len();
                    hi = TableKey::from_value(key)
                        .and_then(|tk| t.hash.probe_slot(&tk))
                        .map(|s| s + 1).unwrap_or(0);
                }
            }
            for i in ai..t.array.len() {
                let v = t.array[i];
                if !v.is_nil() { return Ok(vec![Value::int((i + 1) as i64), v]); }
            }
            for s in hi..t.hash.slots.len() {
                let (tag, tk, v) = &t.hash.slots[s];
                if *tag <= 1 { continue; }
                let k = match tk {
                    TableKey::Int(n)  => make_int_via_current_vm(*n),
                    TableKey::Bool(b) => Value::bool(*b),
                    TableKey::Str(p)  => Value::string(*p),
                    TableKey::Ptr(p)  => Value::from_raw(*p),
                };
                return Ok(vec![k, *v]);
            }
            Ok(vec![Value::nil()])
        });
        let k_next = vm.intern("next");
        vm.globals.raw_set(k_next, next_val);
        vm.set_global_cfn("pairs", move |args| {
            let t = args.first().copied().unwrap_or(Value::nil());
            if !t.is_table() {
                return Err(VmError::RuntimeError("pairs: expected table".into()));
            }
            if unsafe { table_ref(t) }.metatable.is_some() {
                let custom = with_current_vm(|vm| {
                    let mm = vm.get_mm(t, "__pairs");
                    if mm.is_nil() { return Ok(None); }
                    let mut res = vm.call_value_isolated(mm, &[t])?;
                    res.resize(3, Value::nil());
                    Ok(Some(res))
                }).unwrap_or(Ok(None))?;
                if let Some(res) = custom { return Ok(res); }
            }
            Ok(vec![next_val, t, Value::nil()])
        });
    }

    vm.set_global_cfn("unpack", |args| {
        let t = args.first().copied().unwrap_or(Value::nil());
        if !t.is_table() { return Err(VmError::RuntimeError("unpack: table expected".into())); }
        let table = unsafe { table_ref(t) };
        let n = table.length();
        let i = match args.get(1) { None => 1, Some(&v) => int_arg(v, "unpack")? };
        let j = match args.get(2) { None => n, Some(&v) => int_arg(v, "unpack")? };
        if checked_range_len(i, j).is_none() {
            return Err(VmError::RuntimeError("unpack: range too large".into()));
        }
        Ok((i..=j).map(|k| table.raw_get(make_int_via_current_vm(k))).collect())
    });

    vm.set_global_cfn("select", |args| {
        let sel = args.first().copied().unwrap_or(Value::nil());
        let n = args.len() as i64 - 1;
        if sel.is_string() && unsafe { string_ref(sel) } == "#" {
            return Ok(vec![Value::int(n)]);
        }
        let i = sel.as_int().ok_or_else(|| VmError::RuntimeError("select: index expected".into()))?;
        let start = if i < 0 { n + i } else { i - 1 };
        if i == 0 || start < 0 {
            return Err(VmError::RuntimeError("select: index out of range".into()));
        }
        Ok(args.get(start as usize + 1..).map(|s| s.to_vec()).unwrap_or_default())
    });


    vm.set_global_cfn("setmetatable", |args| {
        let tbl = args.first().copied().unwrap_or(Value::nil());
        let mt  = args.get(1).copied().ok_or_else(||
            VmError::RuntimeError("bad argument #2 to 'setmetatable' (nil or table expected)".into()))?;
        if !tbl.is_table() {
            return Err(VmError::RuntimeError("setmetatable: first arg must be a table".into()));
        }
        if !mt.is_table() && !mt.is_nil() {
            return Err(VmError::RuntimeError("setmetatable: second arg must be a table or nil".into()));
        }
        let t = unsafe { table_ref(tbl) };
        t.metatable = if mt.is_table() {
            Some(mt.as_table().unwrap() as *mut Table)
        } else {
            None
        };
        with_current_vm(|vm| {
            // Write barrier: a black table gaining a white metatable
            // mid-cycle would leave it for the sweep.
            vm.gc.barrier_val(mt);
            // __gc is noticed when the metatable is attached (like Lua):
            // record the table as a finalizer candidate for every cycle
            // until it's freed.
            if mt.is_table() && t.gc.fin_idx == u32::MAX {
                let mt_ref = unsafe { &*(mt.as_table().unwrap() as *const Table) };
                if mt_ref.get_str("__gc").is_some() {
                    vm.gc.add_fin_candidate(tbl.as_table().unwrap());
                }
            }
        });
        Ok(vec![tbl])
    });

    vm.set_global_cfn("rawget", |args| {
        let tbl = args.first().copied().unwrap_or(Value::nil());
        if !tbl.is_table() {
            return Err(VmError::RuntimeError("rawget: expected table".into()));
        }
        let Some(&key) = args.get(1) else {
            return Err(VmError::RuntimeError("bad argument #2 to 'rawget' (value expected)".into()));
        };
        Ok(vec![unsafe { table_ref(tbl) }.raw_get(key)])
    });

    vm.set_global_cfn("rawset", |args| {
        let tbl = args.first().copied().unwrap_or(Value::nil());
        if !tbl.is_table() {
            return Err(VmError::RuntimeError("rawset: expected table".into()));
        }
        let (Some(&key), Some(&val)) = (args.get(1), args.get(2)) else {
            return Err(VmError::RuntimeError(format!(
                "bad argument #{} to 'rawset' (value expected)", args.len().max(1) + 1)));
        };
        if key.is_nil() {
            return Err(VmError::RuntimeError("table index is nil".into()));
        }
        if key.as_float().is_some_and(f64::is_nan) {
            return Err(VmError::RuntimeError("table index is NaN".into()));
        }
        unsafe { table_ref(tbl) }.raw_set(key, val);
        Ok(vec![tbl])
    });

    vm.set_global_cfn("rawequal", |args| {
        let (Some(&a), Some(&b)) = (args.first(), args.get(1)) else {
            return Err(VmError::RuntimeError(format!(
                "bad argument #{} to 'rawequal' (value expected)", args.len() + 1)));
        };
        Ok(vec![Value::bool(values_equal(a, b))])
    });

    // Length without __len: tables use the border, strings their byte count.
    vm.set_global_cfn("rawlen", |args| {
        let v = args.first().copied().unwrap_or(Value::nil());
        if v.is_table() { return Ok(vec![make_int_via_current_vm(unsafe { table_ref(v) }.length())]); }
        if v.is_string() { return Ok(vec![make_int_via_current_vm(unsafe { string_ref(v) }.len() as i64)]); }
        Err(VmError::RuntimeError("bad argument #1 to 'rawlen' (table or string expected)".into()))
    });

    vm.set_global_cfn("yield", |args| {
        Err(VmError::Yield(args.to_vec()))
    });
}

// Registered by string::open once the string library exists: strings index
// the library directly (the VM special-cases their method lookup), and
// getmetatable reports that as the equivalent `{ __index = string }`.
// `string_meta` must be permanently rooted by the caller.
pub(crate) fn register_getmetatable(vm: &mut Vm, string_meta: Value) {
    vm.set_global_cfn("getmetatable", move |args| {
        let v = args.first().copied().unwrap_or(Value::nil());
        if v.is_string() {
            return Ok(vec![string_meta]);
        }
        if !v.is_table() { return Ok(vec![Value::nil()]); }
        let t = unsafe { table_ref(v) };
        let mt_ptr = match t.metatable { None => return Ok(vec![Value::nil()]), Some(p) => p };
        let mt = unsafe { &*mt_ptr };
        if let Some(guard) = mt.get_str("__metatable") {
            return Ok(vec![guard]);
        }
        Ok(vec![Value::table(mt_ptr as *mut u8)])
    });

}

#[cfg(test)]
mod tests {
    #![allow(non_snake_case)]

    use crate::{api, run_capture, run_with_vm, vm};

    // `__debug_panic` is registered only in this crate's test build, so the
    // panic-containment tests live here rather than in tests/.

    fn assert_output(src: &str, expected: &[&str]) {
        assert_eq!(run_capture(src).unwrap(), expected, "script: {src}");
    }

    #[test]
    fn pcall_catches_internal_panic_cleanly() {
        assert_output(
            "let ok, msg = pcall(__debug_panic)
            print(ok)
            print(msg:sub(1, 14))",
            &["false", "internal error"],
        );
    }

    #[test]
    fn top_level_panic_without_pcall_is_caught_not_crashed() {
        // A bare __debug_panic() unwinds out of Op::Call; Vm::run must catch it.
        let mut vm = vm::Vm::new();
        assert!(run_with_vm("__debug_panic()", &mut vm).is_err());
        assert!(vm.poisoned);
    }

    #[test]
    fn coroutine_resume_panic_is_caught_not_crashed() {
        // A panic inside a coroutine body must poison the VM, not escape.
        let mut vm = vm::Vm::new();
        let result = run_with_vm(
            "let co = coroutine.create(fn() { __debug_panic() })
            coroutine.resume(co)",
            &mut vm,
        );
        assert!(result.is_err());
        assert!(vm.poisoned);
    }

    #[test]
    fn vm_poisons_after_panic_and_refuses_further_top_level_runs() {
        let mut vm = vm::Vm::new();
        assert!(run_with_vm("pcall(__debug_panic)", &mut vm).is_ok());
        assert!(vm.poisoned);
        assert!(run_with_vm("print(1)", &mut vm).is_err());
    }

    #[test]
    fn api_pcall_catches_panic_in_native_function_directly() {
        // Exercises api.rs's own call_value()/umbra_pcall catch_unwind, independent
        // of vm.rs's — this path never goes through call_value_isolated at all.
        use std::ffi::CString;
        let U = api::umbra_newstate();
        let name = CString::new("__debug_panic").unwrap();
        unsafe { api::umbra_getglobal(U, name.as_ptr()) };
        let rc = unsafe { api::umbra_pcall(U, 0, 0) };
        assert_eq!(rc, 1);
        unsafe { api::umbra_close(U) };
    }
}

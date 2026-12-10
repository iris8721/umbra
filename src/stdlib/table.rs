use super::*;

pub(crate) fn open(vm: &mut Vm) {
    let tbl_table_ptr = alloc_table_raw();
    vm.gc.register(tbl_table_ptr);

    let v_tbl_insert = vm.make_cfn_val(|args| {
        let t = args.first().copied().unwrap_or(Value::nil());
        if !t.is_table() { return Err(VmError::RuntimeError("table.insert: table expected".into())); }
        let tbl = unsafe { table_ref(t) };
        match args.len() {
            2 => {
                let n = tbl.length() + 1;
                tbl.raw_set(Value::int(n), args[1]);
            }
            3 => {
                let pos = int_arg(args[1], "table.insert")?;
                let n   = tbl.length();
                if pos < 1 || pos > n + 1 {
                    return Err(VmError::RuntimeError("table.insert: position out of bounds".into()));
                }
                for i in (pos..=n).rev() {
                    let elem = tbl.raw_get(Value::int(i));
                    tbl.raw_set(Value::int(i + 1), elem);
                }
                tbl.raw_set(Value::int(pos), args[2]);
            }
            _ => return Err(VmError::RuntimeError("table.insert: wrong number of args".into())),
        }
        Ok(vec![])
    });
    let v_tbl_remove = vm.make_cfn_val(|args| {
        let t = args.first().copied().unwrap_or(Value::nil());
        if !t.is_table() { return Err(VmError::RuntimeError("table.remove: table expected".into())); }
        let tbl = unsafe { table_ref(t) };
        let n = tbl.length();
        let pos = opt_int_arg(args, 1, "table.remove", n)?;
        // Lua: pos == n removes the last element unconditionally; any
        // other position must satisfy 1 <= pos <= n+1.
        if pos != n && (pos < 1 || pos > n + 1) {
            return Err(VmError::RuntimeError("table.remove: position out of bounds".into()));
        }
        if pos < 1 || pos > n { return Ok(vec![Value::nil()]); }
        let removed = tbl.raw_get(Value::int(pos));
        for i in pos..n {
            let next = tbl.raw_get(Value::int(i + 1));
            tbl.raw_set(Value::int(i), next);
        }
        tbl.array.truncate((n - 1) as usize);
        Ok(vec![removed])
    });
    let v_tbl_concat = vm.make_cfn_val(|args| {
        let t = args.first().copied().unwrap_or(Value::nil());
        if !t.is_table() { return Err(VmError::RuntimeError("table.concat: table expected".into())); }
        let tbl = unsafe { &*(t.as_table().unwrap() as *const Table) };
        let sep = match args.get(1) {
            None => String::new(),
            Some(&v) if v.is_nil() => String::new(),
            Some(&v) if v.is_string() => unsafe { string_ref(v) }.to_owned(),
            Some(&v) if v.is_number() => coerce_to_concat_str(v),
            Some(_) => return Err(VmError::RuntimeError("table.concat: string expected".into())),
        };
        let n = tbl.length();
        let i = opt_int_arg(args, 2, "table.concat", 1)?;
        let j = opt_int_arg(args, 3, "table.concat", n)?;
        if checked_range_len(i, j).is_none() {
            return Err(VmError::RuntimeError("table.concat: range too large".into()));
        }
        let mut parts: Vec<String> = Vec::new();
        for k in i..=j {
            let v = tbl.raw_get(make_int_via_current_vm(k));
            let s = if v.is_string() { unsafe { string_ref(v) }.to_owned() }
                    else if v.is_number() { coerce_to_concat_str(v) }
                    else { return Err(VmError::RuntimeError("table.concat: invalid value (not string or number)".into())); };
            parts.push(s);
        }
        Ok(vec![alloc_string_val(&parts.join(&sep))])
    });
    // Sorts a copy: the comparator can error or trigger a collection, and
    // the table must keep both its contents and its roots either way.
    let v_tbl_sort = vm.make_cfn_val(|args| {
        let t = args.first().copied().unwrap_or(Value::nil());
        if !t.is_table() { return Err(VmError::RuntimeError("table.sort: table expected".into())); }
        let comp_val: Option<Value> = args.get(1).copied().filter(|v| !v.is_nil());
        let mut arr = unsafe { table_ref(t) }.array.clone();
        let mut sort_err: Option<VmError> = None;
        arr.sort_by(|a, b| {
            if sort_err.is_some() { return std::cmp::Ordering::Equal; }
            let lt = match comp_val {
                Some(cf) => CURRENT_VM.with(|c| {
                    let vm_ptr = c.get();
                    if vm_ptr.is_null() { return Ok(false); }
                    let vm = unsafe { &mut *vm_ptr };
                    match vm.call_value_isolated(cf, &[*a, *b]) {
                        Ok(res) => Ok(res.into_iter().next().unwrap_or(Value::nil()).is_truthy()),
                        Err(e)  => Err(e),
                    }
                }),
                None => value_lt(*a, *b),
            };
            match lt {
                Ok(true)  => std::cmp::Ordering::Less,
                Ok(false) => std::cmp::Ordering::Greater,
                Err(e)    => { sort_err = Some(e); std::cmp::Ordering::Equal }
            }
        });
        if let Some(e) = sort_err { return Err(e); }
        unsafe { table_ref(t) }.array = arr;
        Ok(vec![])
    });
    let v_tbl_pack = vm.make_cfn_val(|args| {
        let ptr = alloc_table_raw();
        CURRENT_VM.with(|c| {
            let vm_ptr = c.get();
            if !vm_ptr.is_null() { unsafe { &mut *vm_ptr }.gc.register(ptr); }
        });
        let tbl = unsafe { &mut *(ptr as *mut Table) };
        for (i, &v) in args.iter().enumerate() {
            tbl.raw_set(make_int_via_current_vm(i as i64 + 1), v);
        }
        let n_val = make_int_via_current_vm(args.len() as i64);
        tbl.raw_set(alloc_string_val("n"), n_val);
        Ok(vec![Value::table(ptr)])
    });
    let v_tbl_unpack = vm.make_cfn_val(|args| {
        let t = args.first().copied().unwrap_or(Value::nil());
        if !t.is_table() { return Err(VmError::RuntimeError("table.unpack: table expected".into())); }
        let tbl = unsafe { &*(t.as_table().unwrap() as *const Table) };
        let n = tbl.length();
        let i = opt_int_arg(args, 1, "table.unpack", 1)?;
        let j = opt_int_arg(args, 2, "table.unpack", n)?;
        if checked_range_len(i, j).is_none() {
            return Err(VmError::RuntimeError("table.unpack: range too large".into()));
        }
        Ok((i..=j).map(|k| tbl.raw_get(make_int_via_current_vm(k))).collect())
    });
    let v_tbl_move = vm.make_cfn_val(|args| {
        let a1 = args.first().copied().unwrap_or(Value::nil());
        if !a1.is_table() { return Err(VmError::RuntimeError("table.move: table expected".into())); }
        let f  = int_arg(args.get(1).copied().unwrap_or(Value::nil()), "table.move")?;
        let e  = int_arg(args.get(2).copied().unwrap_or(Value::nil()), "table.move")?;
        let t  = int_arg(args.get(3).copied().unwrap_or(Value::nil()), "table.move")?;
        let a2 = match args.get(4) {
            None => a1,
            Some(&v) if v.is_table() => v,
            Some(_) => return Err(VmError::RuntimeError("table.move: table expected".into())),
        };
        if e >= f {
            if checked_range_len(f, e).is_none()
                || t.checked_add(e - f).is_none() {
                return Err(VmError::RuntimeError("table.move: too many elements to move".into()));
            }
            let vals: Vec<Value> = (f..=e)
                .map(|k| unsafe { (*(a1.as_table().unwrap() as *const Table)).raw_get(make_int_via_current_vm(k)) })
                .collect();
            let dst = unsafe { table_ref(a2) };
            for (idx, v) in vals.into_iter().enumerate() {
                let key = make_int_via_current_vm(t + idx as i64);
                dst.raw_set(key, v);
            }
        }
        Ok(vec![a2])
    });

    {
        let tt = unsafe { &mut *(tbl_table_ptr as *mut Table) };
        let k = vm.intern("insert"); tt.raw_set(k, v_tbl_insert);
        let k = vm.intern("remove"); tt.raw_set(k, v_tbl_remove);
        let k = vm.intern("concat"); tt.raw_set(k, v_tbl_concat);
        let k = vm.intern("sort");   tt.raw_set(k, v_tbl_sort);
        let k = vm.intern("pack");   tt.raw_set(k, v_tbl_pack);
        let k = vm.intern("unpack"); tt.raw_set(k, v_tbl_unpack);
        let k = vm.intern("move");   tt.raw_set(k, v_tbl_move);
    }
    let k_table = vm.intern("table");
    vm.globals.raw_set(k_table, Value::table(tbl_table_ptr));
}

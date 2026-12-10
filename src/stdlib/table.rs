//! The `table` library.

use super::*;

pub(crate) fn open(vm: &mut Vm) {
    let tbl_table_ptr = vm.gc.new_table();

    let v_tbl_insert = vm.make_cfn_val(|vm, args| {
        let t = args.first().copied().unwrap_or(Value::nil());
        if !t.is_table() { return Err(VmError::RuntimeError("table.insert: table expected".into())); }
        // SAFETY: `t` is a table [live]; no other reference to it is held [excl].
        let tbl = unsafe { table_ref(t) };
        match args.len() {
            2 => {
                let n = tbl.length() + 1;
                tbl.raw_set(Value::int(n), args[1], &mut vm.gc);
            }
            3 => {
                let pos = int_arg(args[1], "table.insert")?;
                let n   = tbl.length();
                if pos < 1 || pos > n + 1 {
                    return Err(VmError::RuntimeError("table.insert: position out of bounds".into()));
                }
                for i in (pos..=n).rev() {
                    let elem = tbl.raw_get(Value::int(i));
                    tbl.raw_set(Value::int(i + 1), elem, &mut vm.gc);
                }
                tbl.raw_set(Value::int(pos), args[2], &mut vm.gc);
            }
            _ => return Err(VmError::RuntimeError("table.insert: wrong number of args".into())),
        }
        Ok(vec![])
    });
    let v_tbl_remove = vm.make_cfn_val(|vm, args| {
        let t = args.first().copied().unwrap_or(Value::nil());
        if !t.is_table() { return Err(VmError::RuntimeError("table.remove: table expected".into())); }
        // SAFETY: `t` is a table [live]; no other reference to it is held [excl].
        let tbl = unsafe { table_ref(t) };
        let n = tbl.length();
        let pos = opt_int_arg(args, 1, "table.remove", n)?;
        // Lua's tremove: pos == n is always allowed; otherwise
        // 1 <= pos <= n+1. Elements after pos shift down and t[last] is
        // cleared (only that slot: entries past the border stay).
        if pos != n && pos.cast_unsigned().wrapping_sub(1) > n.cast_unsigned() {
            return Err(VmError::RuntimeError("table.remove: position out of bounds".into()));
        }
        let removed = tbl.raw_get(vm.make_int(pos));
        let mut pos = pos;
        while pos < n {
            let next = tbl.raw_get(vm.make_int(pos + 1));
            tbl.raw_set(vm.make_int(pos), next, &mut vm.gc);
            pos += 1;
        }
        tbl.raw_set(vm.make_int(pos), Value::nil(), &mut vm.gc);
        Ok(vec![removed])
    });
    let v_tbl_concat = vm.make_cfn_val(|vm, args| {
        let t = args.first().copied().unwrap_or(Value::nil());
        if !t.is_table() { return Err(VmError::RuntimeError("table.concat: table expected".into())); }
        // SAFETY: `t` is a table [live].
        let tbl = unsafe { &*(t.as_table().unwrap() as *const Table) };
        let sep = match args.get(1) {
            None => String::new(),
            Some(&v) if v.is_nil() => String::new(),
            // SAFETY: `v` is a string [live].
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
            let v = tbl.raw_get(vm.make_int(k));
            // SAFETY: `v` is a string [live].
            let s = if v.is_string() { unsafe { string_ref(v) }.to_owned() }
                    else if v.is_number() { coerce_to_concat_str(v) }
                    else { return Err(VmError::RuntimeError("table.concat: invalid value (not string or number)".into())); };
            parts.push(s);
        }
        Ok(vec![vm.alloc_str(&parts.join(&sep))])
    });
    // Sorts a working copy of the array part. The copy is mirrored onto the
    // VM's host stack so every element stays rooted while the comparator runs
    // (it may clear the table and trigger collections), and the write-back
    // goes through the GC barrier. A comparator that breaks the ordering
    // contract makes the std sort panic; that is caught and reported as a
    // script error.
    let v_tbl_sort = vm.make_cfn_val(|vm, args| {
        let t = args.first().copied().unwrap_or(Value::nil());
        if !t.is_table() { return Err(VmError::RuntimeError("table.sort: table expected".into())); }
        let comp_val: Option<Value> = args.get(1).copied().filter(|v| !v.is_nil());
        sort_table(vm, t, comp_val)?;
        Ok(vec![])
    });
    #[expect(clippy::cast_possible_wrap, reason = "lengths and positions are bounded by MAX_ALLOC_LEN, so they fit in i64")]
    let v_tbl_pack = vm.make_cfn_val(|vm, args| {
        let tv = vm.new_table();
        // SAFETY: `tv` is a table [live]; no other reference to it is held [excl].
        let tbl = unsafe { table_ref(tv) };
        for (i, &v) in args.iter().enumerate() {
            tbl.raw_set(vm.make_int(i as i64 + 1), v, &mut vm.gc);
        }
        let n_val = vm.make_int(args.len() as i64);
        tbl.raw_set(vm.alloc_str("n"), n_val, &mut vm.gc);
        Ok(vec![tv])
    });
    let v_tbl_unpack = vm.make_cfn_val(|vm, args| {
        let t = args.first().copied().unwrap_or(Value::nil());
        if !t.is_table() { return Err(VmError::RuntimeError("table.unpack: table expected".into())); }
        // SAFETY: `t` is a table [live].
        let tbl = unsafe { &*(t.as_table().unwrap() as *const Table) };
        let n = tbl.length();
        let i = opt_int_arg(args, 1, "table.unpack", 1)?;
        let j = opt_int_arg(args, 2, "table.unpack", n)?;
        if checked_range_len(i, j).is_none() {
            return Err(VmError::RuntimeError("table.unpack: range too large".into()));
        }
        Ok((i..=j).map(|k| tbl.raw_get(vm.make_int(k))).collect())
    });
    #[expect(clippy::cast_possible_wrap, reason = "lengths and positions are bounded by MAX_ALLOC_LEN, so they fit in i64")]
    let v_tbl_move = vm.make_cfn_val(|vm, args| {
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
                // SAFETY: `a1` is a table argument (checked above) [live].
                .map(|k| unsafe { (*(a1.as_table().unwrap() as *const Table)).raw_get(vm.make_int(k)) })
                .collect();
            // SAFETY: `a2` is a table [live]; no other reference to it is held [excl].
            let dst = unsafe { table_ref(a2) };
            for (idx, v) in vals.into_iter().enumerate() {
                let key = vm.make_int(t + idx as i64);
                dst.raw_set(key, v, &mut vm.gc);
            }
        }
        Ok(vec![a2])
    });

    {
        // SAFETY: `tbl_table_ptr` is the table allocated above [live]; nothing else refers to it yet.
        let tt = unsafe { &mut *tbl_table_ptr.cast::<Table>() };
        let k = vm.intern("insert"); tt.raw_set(k, v_tbl_insert, &mut vm.gc);
        let k = vm.intern("remove"); tt.raw_set(k, v_tbl_remove, &mut vm.gc);
        let k = vm.intern("concat"); tt.raw_set(k, v_tbl_concat, &mut vm.gc);
        let k = vm.intern("sort");   tt.raw_set(k, v_tbl_sort, &mut vm.gc);
        let k = vm.intern("pack");   tt.raw_set(k, v_tbl_pack, &mut vm.gc);
        let k = vm.intern("unpack"); tt.raw_set(k, v_tbl_unpack, &mut vm.gc);
        let k = vm.intern("move");   tt.raw_set(k, v_tbl_move, &mut vm.gc);
    }
    let k_table = vm.intern("table");
    vm.globals.raw_set(k_table, Value::table(tbl_table_ptr), &mut vm.gc);
}

fn invalid_order() -> VmError {
    VmError::RuntimeError("table.sort: invalid order function for sorting".into())
}

fn sort_table(vm: &mut Vm, t: Value, comp: Option<Value>) -> VmResult<()> {
    // SAFETY: `t` is a table [live]; no other reference to it is held [excl].
    let mut arr = unsafe { table_ref(t) }.array.clone();
    let n = arr.len();
    if n < 2 { return Ok(()); }
    if comp.is_none() && native_sort(&mut arr) {
        // Same elements, only reordered: nothing to root or barrier.
        // SAFETY: `t` is a table [live]; no other reference to it is held [excl].
        unsafe { table_ref(t) }.array = arr;
        return Ok(());
    }
    let root_base = vm.host_stack.len();
    vm.host_stack.extend_from_slice(&arr);
    let mut sort_err: Option<VmError> = None;
    // A script comparator runs as a fresh frame on the live stack (no frame
    // swap or result Vec per comparison); natives and __call tables take the
    // isolated path.
    let fresh = comp.and_then(get_proto_callable).filter(|_| !vm.frames.is_empty());
    let depth = vm.frames.len();
    let sorted = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        arr.sort_by(|a, b| {
            if sort_err.is_some() { return std::cmp::Ordering::Equal; }
            let lt = match (&fresh, comp) {
                (Some(cp), _) => vm.call_fresh(cp, &[*a, *b])
                    .map(|slot| vm.fresh_nres > 0 && vm.regs[slot].is_truthy()),
                (None, Some(cf)) => vm.call_value_isolated(cf, &[*a, *b])
                    .map(|res| res.first().is_some_and(|v| v.is_truthy())),
                (None, None) => vm.value_lt_mm(*a, *b),
            };
            match lt {
                Ok(true)  => std::cmp::Ordering::Less,
                Ok(false) => std::cmp::Ordering::Greater,
                Err(e)    => { sort_err = Some(e); std::cmp::Ordering::Equal }
            }
        });
    }));
    if vm.frames.len() != depth {
        // A panic escaped the dispatch loop mid-comparator: the VM state
        // can't be trusted (same policy as run()).
        vm.frames.truncate(depth);
        vm.poisoned = true;
        vm.host_stack.truncate(root_base);
        return Err(VmError::RuntimeError("internal error (panic) in sort comparator".into()));
    }
    let result = match (sorted, sort_err) {
        (_, Some(e)) => Err(e),
        (Err(_), None) => Err(invalid_order()),
        (Ok(()), None) => {
            // SAFETY: `t` is a table [live]; no other reference to it is held [excl].
            let tbl = unsafe { table_ref(t) };
            if tbl.array.len() != n {
                Err(VmError::RuntimeError("table.sort: array modified during sort".into()))
            } else {
                if vm.gc.phase() != crate::gc::GcPhase::Pause {
                    for &v in &arr { vm.gc.barrier_val(v); }
                }
                tbl.array = arr;
                Ok(())
            }
        }
    };
    vm.host_stack.truncate(root_base);
    result
}

// Comparator-free sort for homogeneous arrays (all ints, all non-NaN
// numbers, or all strings), using the native order directly. Returns false
// when the array needs the general (possibly metamethod) path.
fn native_sort(arr: &mut [Value]) -> bool {
    if arr.iter().all(|v| v.is_int()) {
        arr.sort_unstable_by_key(|v| v.as_int().unwrap());
    } else if arr.iter().all(|v| v.is_float() && !v.as_float().unwrap().is_nan()) {
        arr.sort_unstable_by(|a, b| a.as_float().unwrap().total_cmp(&b.as_float().unwrap()));
    } else if arr.iter().all(|v| v.is_number() && !v.as_float().is_some_and(f64::is_nan)) {
        arr.sort_unstable_by(|a, b| num_cmp(*a, *b).unwrap());
    } else if arr.iter().all(|v| v.is_string()) {
        // SAFETY: `*a` is a string [live].
        arr.sort_unstable_by(|a, b| unsafe { string_ref(*a).cmp(string_ref(*b)) });
    } else {
        return false;
    }
    true
}

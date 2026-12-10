use super::*;

pub(crate) fn open(vm: &mut Vm) {
    let bytes_table_ptr = alloc_table_raw();
    vm.gc.register(bytes_table_ptr);

    let v_bytes_new = vm.make_cfn_val(|args| {
        let n = match args.first() { None => 0, Some(&v) => int_arg(v, "bytes.new")? };
        if !(0..=MAX_ALLOC_LEN as i64).contains(&n) {
            return Err(VmError::RuntimeError("bytes.new: invalid size".into()));
        }
        Ok(vec![alloc_bytes_new(n as usize)])
    });
    let v_bytes_from = vm.make_cfn_val(|args| {
        match args.first() {
            Some(&v) if v.is_string() => Ok(vec![alloc_bytes_val(unsafe { string_ref(v) }.as_bytes())]),
            Some(&v) if v.is_bytes() => Ok(vec![alloc_bytes_val(&unsafe { bytes_ref(v) }.data)]),
            _ => Err(VmError::RuntimeError("bytes.from: string expected".into())),
        }
    });
    let v_bytes_tostring = vm.make_cfn_val(|args| {
        match args.first() {
            Some(&v) if v.is_bytes() => {
                let b = unsafe { &*(v.as_bytes_ptr().unwrap() as *const RtBytes) };
                match std::str::from_utf8(&b.data[..b.len]) {
                    Ok(s) => Ok(vec![alloc_string_val(s)]),
                    Err(_) => Err(VmError::RuntimeError("bytes.tostring: not valid UTF-8".into())),
                }
            }
            _ => Err(VmError::RuntimeError("bytes.tostring: bytes expected".into())),
        }
    });
    let v_bytes_concat = vm.make_cfn_val(|args| {
        let mut out = Vec::new();
        for &v in args {
            if v.is_bytes() { out.extend_from_slice(&unsafe { bytes_ref(v) }.data); }
            else if v.is_string() { out.extend_from_slice(unsafe { string_ref(v) }.as_bytes()); }
            else { return Err(VmError::RuntimeError("bytes.concat: bytes or string expected".into())); }
        }
        Ok(vec![alloc_bytes_val(&out)])
    });
    let v_bytes_len = vm.make_cfn_val(|args| {
        match args.first() {
            Some(&v) if v.is_bytes() => {
                let n = unsafe { (*(v.as_bytes_ptr().unwrap() as *const RtBytes)).len };
                Ok(vec![Value::int(n as i64)])
            }
            _ => Err(VmError::RuntimeError("bytes.len: bytes expected".into())),
        }
    });

    {
        let bt = unsafe { &mut *(bytes_table_ptr as *mut Table) };
        let k = vm.intern("new");      bt.raw_set(k, v_bytes_new);
        let k = vm.intern("from");     bt.raw_set(k, v_bytes_from);
        let k = vm.intern("tostring"); bt.raw_set(k, v_bytes_tostring);
        let k = vm.intern("concat");   bt.raw_set(k, v_bytes_concat);
        let k = vm.intern("len");      bt.raw_set(k, v_bytes_len);
    }
    vm.bytes_lib = Value::table(bytes_table_ptr);
    let k_bytes = vm.intern("bytes");
    vm.globals.raw_set(k_bytes, vm.bytes_lib);
}

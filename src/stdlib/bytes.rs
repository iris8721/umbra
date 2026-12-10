//! The `bytes` library for mutable byte buffers.

use super::*;

pub(crate) fn open(vm: &mut Vm) {
    let bytes_table_ptr = vm.gc.new_table();

    #[expect(clippy::cast_possible_truncation, clippy::cast_possible_wrap, clippy::cast_sign_loss, reason = "n is checked to be in 0..=MAX_ALLOC_LEN")]
    let v_bytes_new = vm.make_cfn_val(|vm, args| {
        let n = match args.first() { None => 0, Some(&v) => int_arg(v, "bytes.new")? };
        if !(0..=MAX_ALLOC_LEN as i64).contains(&n) {
            return Err(VmError::RuntimeError("bytes.new: invalid size".into()));
        }
        Ok(vec![vm.alloc_bytes(vec![0; n as usize].into_boxed_slice())])
    });
    let v_bytes_from = vm.make_cfn_val(|vm, args| {
        match args.first() {
            Some(&v) if v.is_string() => Ok(vec![vm.alloc_bytes(v.as_str().unwrap().as_bytes().into())]),
            Some(&v) if v.is_bytes() => Ok(vec![vm.alloc_bytes(v.obj::<RtBytes>().unwrap().data.clone())]),
            _ => Err(VmError::RuntimeError("bytes.from: string expected".into())),
        }
    });
    let v_bytes_tostring = vm.make_cfn_val(|vm, args| {
        match args.first() {
            Some(&v) if v.is_bytes() => {
                let b = v.obj::<RtBytes>().unwrap();
                match std::str::from_utf8(&b.data[..b.len]) {
                    Ok(s) => Ok(vec![vm.alloc_str(s)]),
                    Err(_) => Err(VmError::RuntimeError("bytes.tostring: not valid UTF-8".into())),
                }
            }
            _ => Err(VmError::RuntimeError("bytes.tostring: bytes expected".into())),
        }
    });
    let v_bytes_concat = vm.make_cfn_val(|vm, args| {
        let mut out = Vec::new();
        for &v in args {
            if let Some(b) = v.obj::<RtBytes>() { out.extend_from_slice(&b.data); }
            else if let Some(s) = v.as_str() { out.extend_from_slice(s.as_bytes()); }
            else { return Err(VmError::RuntimeError("bytes.concat: bytes or string expected".into())); }
        }
        Ok(vec![vm.alloc_bytes(out.into_boxed_slice())])
    });
    #[expect(clippy::cast_possible_wrap, reason = "lengths and positions are bounded by MAX_ALLOC_LEN, so they fit in i64")]
    let v_bytes_len = vm.make_cfn_val(|_, args| {
        match args.first() {
            Some(&v) if v.is_bytes() => {
                let n = v.obj::<RtBytes>().unwrap().len;
                Ok(vec![Value::int(n as i64)])
            }
            _ => Err(VmError::RuntimeError("bytes.len: bytes expected".into())),
        }
    });

    {
        let bt = Value::table(bytes_table_ptr).table_mut().unwrap();
        let k = vm.intern("new");      bt.raw_set(k, v_bytes_new, &mut vm.gc);
        let k = vm.intern("from");     bt.raw_set(k, v_bytes_from, &mut vm.gc);
        let k = vm.intern("tostring"); bt.raw_set(k, v_bytes_tostring, &mut vm.gc);
        let k = vm.intern("concat");   bt.raw_set(k, v_bytes_concat, &mut vm.gc);
        let k = vm.intern("len");      bt.raw_set(k, v_bytes_len, &mut vm.gc);
    }
    vm.bytes_lib = Value::table(bytes_table_ptr);
    let k_bytes = vm.intern("bytes");
    vm.globals.raw_set(k_bytes, vm.bytes_lib, &mut vm.gc);
}

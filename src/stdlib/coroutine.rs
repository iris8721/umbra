use super::*;

pub(crate) fn open(vm: &mut Vm) {
    let co_table_ptr = alloc_table_raw();
    vm.gc.register(co_table_ptr);

    let create_val = vm.make_cfn_val(|args| {
        let fn_val = args.first().copied().unwrap_or(Value::nil());
        with_current_vm(|vm| vm.new_coroutine(fn_val, "coroutine.create"))
            .unwrap_or_else(|| Err(VmError::RuntimeError("no VM context".into())))
            .map(|co| vec![co])
    });

    let resume_val = vm.make_cfn_val(|args| {
        let co_val = args.first().copied().unwrap_or(Value::nil());
        if !co_val.is_coroutine() {
            return Err(VmError::RuntimeError("coroutine.resume: expected coroutine".into()));
        }
        with_current_vm(|vm| {
            match vm.resume_coroutine(co_val, &args[1..]) {
                Ok(vals) => {
                    let mut ret = vec![Value::bool(true)];
                    ret.extend(vals);
                    Ok(ret)
                }
                Err(e) if vm.poisoned => Err(e),
                Err(VmError::Thrown(v)) => Ok(vec![Value::bool(false), v]),
                Err(e) => {
                    let msg = vm.intern(&e.to_string());
                    Ok(vec![Value::bool(false), msg])
                }
            }
        }).unwrap_or_else(|| Err(VmError::RuntimeError("no VM context".into())))
    });

    let status_val = vm.make_cfn_val(|args| {
        let co_val = args.first().copied().unwrap_or(Value::nil());
        if !co_val.is_coroutine() {
            return Err(VmError::RuntimeError("coroutine.status: expected coroutine".into()));
        }
        let co = unsafe { &*(co_val.as_coroutine().unwrap() as *const Coroutine) };
        let s = match co.status {
            CoStatus::Suspended => "suspended",
            CoStatus::Running   => "running",
            CoStatus::Normal    => "normal",
            CoStatus::Dead      => "dead",
        };
        Ok(vec![alloc_string_val(s)])
    });

    let wrap_val = vm.make_cfn_val(|args| {
        let fn_val = args.first().copied().unwrap_or(Value::nil());
        with_current_vm(|vm| {
            let co_val = vm.new_coroutine(fn_val, "coroutine.wrap")?;
            // The coroutine is an upvalue: the wrapper keeps it reachable.
            let wrapper = vm.make_native_closure(vec![co_val], |up, wargs| {
                let co_val = up[0];
                with_current_vm(|vm| vm.resume_coroutine(co_val, wargs))
                    .unwrap_or_else(|| Err(VmError::RuntimeError("no VM context".into())))
            });
            Ok(vec![wrapper])
        }).unwrap_or_else(|| Err(VmError::RuntimeError("no VM context".into())))
    });

    let isyieldable_val = vm.make_cfn_val(|_args| {
        Ok(vec![Value::bool(with_current_vm(|vm| vm.coroutine_depth > 0).unwrap_or(false))])
    });

    let ct = unsafe { &mut *(co_table_ptr as *mut Table) };
    let k_create      = vm.intern("create");
    let k_resume      = vm.intern("resume");
    let k_status      = vm.intern("status");
    let k_wrap        = vm.intern("wrap");
    let k_isyieldable = vm.intern("isyieldable");
    ct.raw_set(k_create,      create_val);
    ct.raw_set(k_resume,      resume_val);
    ct.raw_set(k_status,      status_val);
    ct.raw_set(k_wrap,        wrap_val);
    ct.raw_set(k_isyieldable, isyieldable_val);

    let co_table_val = Value::table(co_table_ptr);
    let k_coroutine = vm.intern("coroutine");
    vm.globals.raw_set(k_coroutine, co_table_val);
}

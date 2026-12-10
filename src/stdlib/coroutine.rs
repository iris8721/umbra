//! The `coroutine` library.

use super::*;

pub(crate) fn open(vm: &mut Vm) {
    let co_table_ptr = vm.gc.new_table();

    let create_val = vm.make_cfn_val(|vm, args| {
        let fn_val = args.first().copied().unwrap_or(Value::nil());
        vm.new_coroutine(fn_val, "coroutine.create").map(|co| vec![co])
    });

    let resume_val = vm.make_cfn_val(|vm, args| {
        let co_val = args.first().copied().unwrap_or(Value::nil());
        if !co_val.is_coroutine() {
            return Err(VmError::RuntimeError("coroutine.resume: expected coroutine".into()));
        }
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
    });

    let status_val = vm.make_cfn_val(|vm, args| {
        let co_val = args.first().copied().unwrap_or(Value::nil());
        if !co_val.is_coroutine() {
            return Err(VmError::RuntimeError("coroutine.status: expected coroutine".into()));
        }
        // SAFETY: `co_val` is a coroutine [live].
        let co = unsafe { &*(co_val.as_coroutine().unwrap() as *const Coroutine) };
        let s = match co.status {
            CoStatus::Suspended => "suspended",
            CoStatus::Running   => "running",
            CoStatus::Normal    => "normal",
            CoStatus::Dead      => "dead",
        };
        Ok(vec![vm.alloc_str(s)])
    });

    let wrap_val = vm.make_cfn_val(|vm, args| {
        let fn_val = args.first().copied().unwrap_or(Value::nil());
        let co_val = vm.new_coroutine(fn_val, "coroutine.wrap")?;
        // The coroutine is an upvalue: the wrapper keeps it reachable.
        let wrapper = vm.make_native_closure(vec![co_val], |vm, up, wargs| vm.resume_coroutine(up[0], wargs));
        Ok(vec![wrapper])
    });

    let isyieldable_val = vm.make_cfn_val(|vm, _| {
        Ok(vec![Value::bool(vm.coroutine_depth > 0)])
    });

    // SAFETY: `co_table_ptr` is the table allocated above [live]; nothing else refers to it yet.
    let ct = unsafe { &mut *co_table_ptr.cast::<Table>() };
    let k_create      = vm.intern("create");
    let k_resume      = vm.intern("resume");
    let k_status      = vm.intern("status");
    let k_wrap        = vm.intern("wrap");
    let k_isyieldable = vm.intern("isyieldable");
    ct.raw_set(k_create,      create_val, &mut vm.gc);
    ct.raw_set(k_resume,      resume_val, &mut vm.gc);
    ct.raw_set(k_status,      status_val, &mut vm.gc);
    ct.raw_set(k_wrap,        wrap_val, &mut vm.gc);
    ct.raw_set(k_isyieldable, isyieldable_val, &mut vm.gc);

    let co_table_val = Value::table(co_table_ptr);
    let k_coroutine = vm.intern("coroutine");
    vm.globals.raw_set(k_coroutine, co_table_val, &mut vm.gc);
}

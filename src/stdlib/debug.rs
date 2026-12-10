use super::*;

pub(crate) fn open(vm: &mut Vm) {
    let debug_table_ptr = alloc_table_raw();
    vm.gc.register(debug_table_ptr);
    let v_debug_traceback = vm.make_cfn_val(|args| {
        let msg = args.first().filter(|v| v.is_string())
            .map(|&v| unsafe { string_ref(v) }.to_owned());
        let full = CURRENT_VM.with(|c| {
            let vm_ptr = c.get();
            let tb = if vm_ptr.is_null() {
                String::new()
            } else {
                let vm = unsafe { &mut *vm_ptr };
                vm.last_traceback.clone().unwrap_or_else(|| build_traceback(&vm.frames))
            };
            match &msg {
                Some(m) => format!("{m}\nstack traceback:\n{tb}"),
                None => format!("stack traceback:\n{tb}"),
            }
        });
        Ok(vec![alloc_string_val(&full)])
    });
    {
        let dt = unsafe { &mut *(debug_table_ptr as *mut Table) };
        let k = vm.intern("traceback"); dt.raw_set(k, v_debug_traceback);
    }
    let k_debug = vm.intern("debug");
    vm.globals.raw_set(k_debug, Value::table(debug_table_ptr));
}

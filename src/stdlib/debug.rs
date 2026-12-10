//! The `debug` library (tracebacks).

use super::*;

pub(crate) fn open(vm: &mut Vm) {
    let debug_table_ptr = vm.gc.new_table();
    let v_debug_traceback = vm.make_cfn_val(|vm, args| {
        let msg = args.first().filter(|v| v.is_string())
            .map(|&v| v.as_str().unwrap().to_owned());
        let tb = vm.last_traceback.clone().unwrap_or_else(|| build_traceback(&vm.frames));
        let full = match msg {
            Some(m) => format!("{m}\nstack traceback:\n{tb}"),
            None => format!("stack traceback:\n{tb}"),
        };
        Ok(vec![vm.alloc_str(&full)])
    });
    {
        let dt = Value::table(debug_table_ptr).table_mut().unwrap();
        let k = vm.intern("traceback"); dt.raw_set(k, v_debug_traceback, &mut vm.gc);
    }
    let k_debug = vm.intern("debug");
    vm.globals.raw_set(k_debug, Value::table(debug_table_ptr), &mut vm.gc);
}

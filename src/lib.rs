pub mod api;
pub mod ast;
pub mod gc;
pub mod chunk;
pub mod compiler;
pub mod lexer;
pub mod pack;
pub mod parser;
pub mod pattern;
mod pool;
pub mod value;
pub mod vm;
mod stdlib;

pub use parser::parse;
pub use compiler::compile;

pub fn run(src: &str) -> Result<(), String> {
    run_with_vm(src, &mut vm::Vm::new())
}

pub fn run_with_vm(src: &str, vm: &mut vm::Vm) -> Result<(), String> {
    let (block, parse_errs) = parse(src);
    if !parse_errs.is_empty() {
        return Err(parse_errs.iter().map(|e| e.to_string()).collect::<Vec<_>>().join("\n"));
    }
    let proto = compile(block, None).map_err(|e| e.to_string())?;
    vm.exec_owned(proto).map(|_| ()).map_err(|e| e.to_string())
}

pub fn run_capture(src: &str) -> Result<Vec<String>, String> {
    use std::sync::{Arc, Mutex};
    let captured: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let cap2 = captured.clone();

    let (block, parse_errs) = parse(src);
    if !parse_errs.is_empty() {
        return Err(parse_errs.iter().map(|e| e.to_string()).collect::<Vec<_>>().join("\n"));
    }
    let proto = compile(block, None).map_err(|e| e.to_string())?;
    let mut vm = vm::Vm::new_with_print(move |line| {
        cap2.lock().unwrap().push(line);
    });
    let result = vm.exec(&proto).map_err(|e| e.to_string());
    drop(vm);
    result?;
    Ok(Arc::try_unwrap(captured).unwrap().into_inner().unwrap())
}

// umbra — command-line driver: `umbra file.umbra [args...]`, `umbra -e 'code'`,
// or a stdin REPL with no arguments.

use std::io::{IsTerminal, Write};
use std::process::ExitCode;

use umbra::{Error, ScriptValue, Umbra};

// Each nested Rust-level re-entry (pcall, metamethods, tostring, ...) costs
// a few KiB of native stack, up to the VM's 200-level limit; the VM runs on
// a thread with room to spare regardless of the platform's main-thread
// default (1 MiB on Windows) or build profile.
const VM_THREAD_STACK: usize = 16 * 1024 * 1024;

fn main() -> ExitCode {
    std::thread::Builder::new()
        .stack_size(VM_THREAD_STACK)
        .spawn(run_main)
        .expect("umbra: cannot spawn the VM thread")
        .join()
        .unwrap_or(ExitCode::FAILURE)
}

fn run_main() -> ExitCode {
    let argv: Vec<String> = std::env::args().collect();
    let mut evals: Vec<String> = Vec::new();
    let mut script: Option<String> = None;
    let mut script_args: Vec<String> = Vec::new();

    let mut i = 1;
    while i < argv.len() {
        match argv[i].as_str() {
            "-e" => {
                i += 1;
                if i >= argv.len() {
                    eprintln!("umbra: -e needs an argument");
                    return ExitCode::from(2);
                }
                evals.push(argv[i].clone());
            }
            "--" => {
                i += 1;
                if i < argv.len() {
                    script = Some(argv[i].clone());
                    script_args = argv[i + 1..].to_vec();
                }
                break;
            }
            s if s.starts_with('-') && s.len() > 1 => {
                eprintln!("umbra: unknown option '{s}'");
                return ExitCode::from(2);
            }
            s => {
                script = Some(s.to_owned());
                script_args = argv[i + 1..].to_vec();
                break;
            }
        }
        i += 1;
    }

    if evals.is_empty() && script.is_none() {
        repl();
        return ExitCode::SUCCESS;
    }

    let mut umbra = Umbra::new();
    if let Err(e) = install_arg(&mut umbra, &argv[0], script.as_deref(), &script_args) {
        eprintln!("umbra: {e}");
        return ExitCode::FAILURE;
    }

    for src in &evals {
        if let Err(e) = umbra.eval(src) {
            eprintln!("umbra: {e}");
            return ExitCode::FAILURE;
        }
    }
    if let Some(path) = &script
        && let Err(e) = umbra.exec_file(path)
    {
        eprintln!("umbra: {e}");
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}

// Lua's convention: arg[0] is the script path, arg[1..] its arguments, and
// arg[-1] the interpreter itself.
fn install_arg(umbra: &mut Umbra, prog: &str, script: Option<&str>, args: &[String]) -> Result<(), Error> {
    let t = umbra.new_table();
    umbra.table_set(&t, -1, prog)?;
    if let Some(s) = script {
        umbra.table_set(&t, 0, s)?;
    }
    for (i, a) in (1..).zip(args) {
        umbra.table_set(&t, ScriptValue::Int(i), a.as_str())?;
    }
    umbra.set_global("arg", ScriptValue::Table(t))
}

fn repl() {
    let stdin = std::io::stdin();
    let interactive = stdin.is_terminal();
    let mut umbra = Umbra::new();
    let mut line = String::new();
    loop {
        if interactive {
            print!("> ");
            let _ = std::io::stdout().flush();
        }
        line.clear();
        match stdin.read_line(&mut line) {
            Ok(0) | Err(_) => break,
            Ok(_) => {}
        }
        let src = line.trim();
        if src.is_empty() { continue; }
        // A bare expression isn't a statement; retry it as `return <line>`
        // so `1+1` prints 2 instead of a parse error.
        let src = match umbra::check(src) {
            Err(Error::Syntax(_)) => format!("return {src}"),
            _ => src.to_owned(),
        };
        match umbra.eval(&src) {
            Ok(vals) if !vals.is_empty() => {
                let tostring = umbra.get_global("tostring");
                let out: Vec<String> = vals.iter().map(|v| stringify(&mut umbra, &tostring, v)).collect();
                println!("{}", out.join("\t"));
            }
            Ok(_) => {}
            Err(e) => eprintln!("{e}"),
        }
    }
}

// tostring() honors __tostring; a failing or replaced tostring falls back
// to the value's plain form.
fn stringify(umbra: &mut Umbra, tostring: &ScriptValue, v: &ScriptValue) -> String {
    if let Ok(mut r) = umbra.call(tostring, std::slice::from_ref(v))
        && let Some(ScriptValue::Str(s)) = r.drain(..).next()
    {
        return s;
    }
    match v {
        ScriptValue::Nil => "nil".to_owned(),
        ScriptValue::Bool(b) => b.to_string(),
        ScriptValue::Int(n) => n.to_string(),
        ScriptValue::Float(f) => f.to_string(),
        ScriptValue::Str(s) => s.clone(),
        ScriptValue::Table(_) => "table".to_owned(),
        ScriptValue::Function(_) => "function".to_owned(),
        ScriptValue::Coroutine(_) => "coroutine".to_owned(),
        ScriptValue::Bytes(_) => "bytes".to_owned(),
    }
}

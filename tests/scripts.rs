//! Golden script tests.
//!
//! Every `tests/scripts/**/*.umbra` runs through a fresh `umbra::Umbra` and is
//! checked against a sibling expectation file:
//! - `<name>.out`: the exact printed output, one `print` line per line;
//! - `<name>.err`: the script must fail; each non-empty line must be a
//!   substring of the error message (an empty file accepts any error).
//!
//! `UMBRA_BLESS=1 cargo test --test scripts` rewrites the expectations from
//! the actual results. Positional arguments filter cases by substring of their
//! path relative to `tests/scripts` (e.g. `cargo test --test scripts -- gc/`).

mod common;

use std::fs;
use std::panic::{self, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;

struct Case {
    name: String,
    script: PathBuf,
}

enum Outcome {
    Pass,
    Blessed,
    Fail(String),
}

fn main() -> ExitCode {
    let mut filters = Vec::new();
    let mut list = false;
    let mut exact = false;
    for arg in std::env::args().skip(1) {
        match arg.as_str() {
            "--list" => list = true,
            "--exact" => exact = true,
            a if a.starts_with('-') => {}
            a => filters.push(a.to_owned()),
        }
    }
    let bless = std::env::var_os("UMBRA_BLESS").is_some_and(|v| v != "0" && !v.is_empty());

    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests").join("scripts");
    let mut scripts = Vec::new();
    collect(&root, &mut scripts);
    scripts.sort();
    let total = scripts.len();
    let cases: Vec<Case> = scripts
        .into_iter()
        .map(|script| {
            let rel = script.strip_prefix(&root).unwrap().with_extension("");
            let name = rel.to_string_lossy().replace('\\', "/");
            Case { name, script }
        })
        .filter(|c| {
            filters.is_empty()
                || filters.iter().any(|f| if exact { c.name == *f } else { c.name.contains(f.as_str()) })
        })
        .collect();
    let filtered_out = total - cases.len();

    if list {
        for c in &cases {
            println!("{}: test", c.name);
        }
        return ExitCode::SUCCESS;
    }

    println!("\nrunning {} golden scripts", cases.len());
    // Cases are independent VMs: run them on a small worker pool. Each worker
    // is a plain std thread, so it gets the same default stack as libtest's.
    let next = AtomicUsize::new(0);
    let results: Mutex<Vec<(usize, Outcome)>> = Mutex::new(Vec::with_capacity(cases.len()));
    let workers = thread::available_parallelism().map_or(4, std::num::NonZero::get).min(cases.len().max(1));
    // Silence the default hook: a panicking case is reported as a failure below.
    let hook = panic::take_hook();
    panic::set_hook(Box::new(|_| {}));
    thread::scope(|s| {
        for _ in 0..workers {
            s.spawn(|| loop {
                let i = next.fetch_add(1, Ordering::Relaxed);
                let Some(case) = cases.get(i) else { break };
                let outcome = run_case(&case.script, bless);
                let status = match &outcome {
                    Outcome::Pass => "ok",
                    Outcome::Blessed => "blessed",
                    Outcome::Fail(_) => "FAILED",
                };
                println!("test {} ... {status}", case.name);
                results.lock().unwrap().push((i, outcome));
            });
        }
    });
    panic::set_hook(hook);

    let mut results = results.into_inner().unwrap();
    results.sort_by_key(|(i, _)| *i);
    let failures: Vec<(&Case, &str)> = results
        .iter()
        .filter_map(|(i, o)| match o {
            Outcome::Fail(msg) => Some((&cases[*i], msg.as_str())),
            _ => None,
        })
        .collect();
    let passed = results.len() - failures.len();

    if !failures.is_empty() {
        println!("\nfailures:\n");
        for (case, msg) in &failures {
            println!("---- {} ({}) ----\n{msg}\n", case.name, case.script.display());
        }
        println!("failures:");
        for (case, _) in &failures {
            println!("    {}", case.name);
        }
        println!("\nrerun with UMBRA_BLESS=1 to accept the actual results");
    }
    let verdict = if failures.is_empty() { "ok" } else { "FAILED" };
    println!(
        "\ntest result: {verdict}. {passed} passed; {} failed; 0 ignored; 0 measured; {filtered_out} filtered out\n",
        failures.len()
    );
    if failures.is_empty() { ExitCode::SUCCESS } else { ExitCode::from(101) }
}

fn collect(dir: &Path, out: &mut Vec<PathBuf>) {
    let entries = fs::read_dir(dir).unwrap_or_else(|e| panic!("cannot read {}: {e}", dir.display()));
    for entry in entries {
        let path = entry.unwrap().path();
        if path.is_dir() {
            collect(&path, out);
        } else if path.extension().is_some_and(|e| e == "umbra") {
            out.push(path);
        }
    }
}

fn run_case(script: &Path, bless: bool) -> Outcome {
    let src = match fs::read_to_string(script) {
        Ok(s) => s,
        Err(e) => return Outcome::Fail(format!("cannot read script: {e}")),
    };
    let out_path = script.with_extension("out");
    let err_path = script.with_extension("err");
    let expected_out = fs::read_to_string(&out_path).ok();
    let expected_err = fs::read_to_string(&err_path).ok();

    let actual = match panic::catch_unwind(AssertUnwindSafe(|| common::run_capture(&src).map_err(|e| e.to_string()))) {
        Ok(r) => r,
        Err(payload) => {
            let msg = payload
                .downcast_ref::<&str>()
                .map(std::string::ToString::to_string)
                .or_else(|| payload.downcast_ref::<String>().cloned())
                .unwrap_or_else(|| "<non-string panic payload>".into());
            return Outcome::Fail(format!("panicked: {msg}"));
        }
    };

    let verdict = match (&actual, &expected_out, &expected_err) {
        (_, Some(_), Some(_)) => Err("both .out and .err exist; keep exactly one".to_owned()),
        (_, None, None) => Err("missing expectation: add a .out or .err file".to_owned()),
        (Ok(lines), Some(want), None) => {
            let got = join_lines(lines);
            if got == *want { Ok(()) } else { Err(diff_output(want, &got)) }
        }
        (Err(e), None, Some(want)) => {
            let missing: Vec<&str> = want.lines().filter(|l| !l.is_empty() && !e.contains(l)).collect();
            if missing.is_empty() {
                Ok(())
            } else {
                Err(format!("error message:\n  {e}\nis missing expected substrings:\n{}", indent(&missing)))
            }
        }
        (Ok(lines), None, Some(want)) => Err(format!(
            "expected an error containing:\n{}\nbut the script succeeded with output:\n{}",
            indent(&want.lines().collect::<Vec<_>>()),
            indent(&lines.iter().map(String::as_str).collect::<Vec<_>>()),
        )),
        (Err(e), Some(want), None) => Err(format!(
            "script failed:\n  {e}\nexpected output:\n{}",
            indent(&want.lines().collect::<Vec<_>>())
        )),
    };
    let Err(msg) = verdict else { return Outcome::Pass };
    if !bless {
        return Outcome::Fail(msg);
    }
    let written = match &actual {
        Ok(lines) => fs::write(&out_path, join_lines(lines)).and_then(|_| remove_if_exists(&err_path)),
        Err(e) => fs::write(&err_path, format!("{e}\n")).and_then(|_| remove_if_exists(&out_path)),
    };
    match written {
        Ok(()) => Outcome::Blessed,
        Err(e) => Outcome::Fail(format!("{msg}\n(bless failed: {e})")),
    }
}

fn join_lines(lines: &[String]) -> String {
    let mut s = String::new();
    for l in lines {
        s.push_str(l);
        s.push('\n');
    }
    s
}

fn remove_if_exists(p: &Path) -> std::io::Result<()> {
    match fs::remove_file(p) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

fn indent(lines: &[&str]) -> String {
    lines.iter().map(|l| format!("  {l:?}")).collect::<Vec<_>>().join("\n")
}

fn diff_output(want: &str, got: &str) -> String {
    let w: Vec<&str> = want.lines().collect();
    let g: Vec<&str> = got.lines().collect();
    let first = w.iter().zip(&g).position(|(a, b)| a != b).unwrap_or(w.len().min(g.len()));
    format!(
        "output mismatch at line {}:\n  expected: {:?}\n  actual:   {:?}\nexpected output:\n{}\nactual output:\n{}",
        first + 1,
        w.get(first).copied().unwrap_or("<end of output>"),
        g.get(first).copied().unwrap_or("<end of output>"),
        indent(&w),
        indent(&g),
    )
}

//! Differential tester: generates programs in the umbra/Lua common subset
//! (see the crate docs for the filtered, intended differences), runs each in
//! umbra (in process, sandboxed) and in PUC Lua 5.4 (subprocess), and
//! compares printed output. A mismatch is reduced line by line and saved
//! under `diff-failures/`.
//!
//! cargo run --release --bin difftest -- [--seeds N] [--start S] [--lua PATH] [--jobs J] [--no-reduce] [--with-known]
//! cargo run --release --bin difftest -- --show SEED   (print both programs)

use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use umbra_fuzz::{Config, XorShift, generate, run_sandboxed};

const DEFAULT_LUA: &str = "C:/Users/admin/AppData/Local/Programs/Lua/bin/lua.exe";
const STEPS: u64 = 5_000_000;

#[derive(Debug, PartialEq)]
enum Outcome {
    /// Printed lines (then "TOPLEVEL-ERROR" if the chunk itself failed).
    Lines(Vec<String>),
    /// The program could not be run (parse error, Lua crash, timeout).
    Broken(String),
}

// Platform spellings of NaN (MSVC prints "-nan(ind)") all read as "nan";
// umbra has a single canonical NaN.
fn norm_nan(s: &str) -> String {
    s.replace("-nan(ind)", "nan").replace("nan(ind)", "nan").replace(")dni(nan-", "nan").replace("-nan", "nan")
}

fn run_umbra(src: &str) -> Outcome {
    let src = src.to_owned();
    // Own thread: a VM panic must not take the tester down, and deep
    // recursion wants more than the default stack.
    let h = std::thread::Builder::new()
        .stack_size(256 << 20)
        .spawn(move || {
            let r = run_sandboxed(&src, STEPS, 1_000_000);
            (r.output, r.error)
        })
        .unwrap();
    match h.join() {
        Err(p) => {
            let msg = p.downcast_ref::<String>().cloned().or_else(|| p.downcast_ref::<&str>().map(|s| s.to_string()));
            Outcome::Broken(format!("umbra PANIC: {}", msg.unwrap_or_default()))
        }
        Ok((out, err)) => {
            // A printed string may contain newlines; Lua's stdout splits them.
            let mut out: Vec<String> = out.iter().flat_map(|l| l.split('\n').map(norm_nan).collect::<Vec<_>>()).collect();
            match err {
            Some(e) if e.contains("line") && (e.contains("expected") || e.contains("unexpected")) && out.is_empty() => {
                Outcome::Broken(format!("umbra parse error: {e}"))
            }
            Some(_) => {
                out.push("TOPLEVEL-ERROR".into());
                Outcome::Lines(out)
            }
            None => Outcome::Lines(out),
            }
        }
    }
}

static TMP: AtomicU64 = AtomicU64::new(0);

fn run_lua(lua: &Path, src: &str) -> Outcome {
    let path = std::env::temp_dir().join(format!(
        "umbra_difftest_{}_{}.lua",
        std::process::id(),
        TMP.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::write(&path, src).unwrap();
    let mut child = Command::new(lua)
        .arg(&path)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("cannot start lua");
    let start = Instant::now();
    let status = loop {
        if let Some(s) = child.try_wait().unwrap() {
            break Some(s);
        }
        if start.elapsed() > Duration::from_secs(20) {
            let _ = child.kill();
            break None;
        }
        std::thread::sleep(Duration::from_millis(2));
    };
    let out = child.wait_with_output().unwrap();
    let _ = std::fs::remove_file(&path);
    let Some(status) = status else { return Outcome::Broken("lua timeout".into()) };
    let stdout = String::from_utf8_lossy(&out.stdout).replace('\r', "");
    let mut lines: Vec<String> = stdout.lines().map(norm_nan).collect();
    if !status.success() {
        let err = String::from_utf8_lossy(&out.stderr).into_owned();
        if err.contains("syntax error") || err.contains("near") && err.contains("expected") {
            return Outcome::Broken(format!("lua parse error: {err}"));
        }
        lines.push("TOPLEVEL-ERROR".into());
    }
    Outcome::Lines(lines)
}

/// Number of prelude lines before the line-aligned generated body.
fn body_start(src: &str, marker: &str) -> usize {
    src.lines().position(|l| l.starts_with(marker)).unwrap()
}

/// The first pair of differing output lines (None: same output or unrunnable).
fn first_diff(lua: &Path, u: &str, l: &str) -> Option<(String, String)> {
    match (run_umbra(u), run_lua(lua, l)) {
        (Outcome::Lines(a), Outcome::Lines(b)) if a != b => {
            let i = a.iter().zip(&b).position(|(x, y)| x != y).unwrap_or(a.len().min(b.len()));
            Some((a.get(i).cloned().unwrap_or_default(), b.get(i).cloned().unwrap_or_default()))
        }
        _ => None,
    }
}

/// Greedy line-pair deletion over the generated body (umbra and Lua bodies
/// are emitted line for line), keeping deletions that preserve a mismatch
/// and leave both programs runnable.
fn reduce(lua: &Path, u: &str, l: &str) -> (String, String) {
    // A deletion is kept only if the first differing line stays the same,
    // so the reduction cannot drift to a different (e.g. scoping) mismatch.
    let target = first_diff(lua, u, l);
    let ul: Vec<&str> = u.lines().collect();
    let ll: Vec<&str> = l.lines().collect();
    let (us, ls) = (body_start(u, "var v0"), body_start(l, "local v0"));
    let mut ub: Vec<String> = ul[us..].iter().map(|s| s.to_string()).collect();
    let mut lb: Vec<String> = ll[ls..].iter().map(|s| s.to_string()).collect();
    assert_eq!(ub.len(), lb.len());
    let join = |pre: &[&str], body: &[String]| {
        let mut s = pre.join("\n");
        s.push('\n');
        s.push_str(&body.join("\n"));
        s.push('\n');
        s
    };
    let mut chunk = ub.len().max(1);
    while chunk >= 1 {
        let mut i = 0;
        while i < ub.len() {
            let end = (i + chunk).min(ub.len());
            let mut ub2 = ub.clone();
            let mut lb2 = lb.clone();
            ub2.drain(i..end);
            lb2.drain(i..end);
            if target.is_some() && first_diff(lua, &join(&ul[..us], &ub2), &join(&ll[..ls], &lb2)) == target {
                ub = ub2;
                lb = lb2;
            } else {
                i += chunk;
            }
        }
        if chunk == 1 {
            break;
        }
        chunk /= 2;
    }
    (join(&ul[..us], &ub), join(&ll[..ls], &lb))
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let get = |flag: &str| args.iter().position(|a| a == flag).and_then(|i| args.get(i + 1)).cloned();
    let seeds: u64 = get("--seeds").map_or(500, |s| s.parse().unwrap());
    let start: u64 = get("--start").map_or(1, |s| s.parse().unwrap());
    let lua = PathBuf::from(get("--lua").or_else(|| std::env::var("LUA").ok()).unwrap_or(DEFAULT_LUA.into()));
    let jobs: usize = get("--jobs").map_or_else(|| std::thread::available_parallelism().map_or(4, |n| n.get()), |s| s.parse().unwrap());
    let do_reduce = !args.iter().any(|a| a == "--no-reduce");
    let mut cfg = Config::differential();
    // Also generate the constructs that hit open bugs (see Config::avoid_known).
    cfg.avoid_known = !args.iter().any(|a| a == "--with-known");
    let cfg = cfg;

    if let Some(seed) = get("--show") {
        let p = generate(&mut XorShift(seed.parse::<u64>().unwrap() * 0x9E3779B97F4A7C15 | 1), &cfg);
        println!("--- umbra ---\n{}\n--- lua ---\n{}", p.umbra, p.lua);
        println!("--- umbra out ---\n{:?}\n--- lua out ---\n{:?}", run_umbra(&p.umbra), run_lua(&lua, &p.lua));
        return;
    }

    let out_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("diff-failures");
    let next = AtomicU64::new(start);
    let (ok, broken) = (AtomicUsize::new(0), AtomicUsize::new(0));
    let failures: Mutex<Vec<u64>> = Mutex::new(Vec::new());
    let t0 = Instant::now();
    std::thread::scope(|s| {
        for _ in 0..jobs {
            s.spawn(|| loop {
                let seed = next.fetch_add(1, Ordering::Relaxed);
                if seed >= start + seeds {
                    break;
                }
                let p = generate(&mut XorShift(seed * 0x9E3779B97F4A7C15 | 1), &cfg);
                let (a, b) = (run_umbra(&p.umbra), run_lua(&lua, &p.lua));
                match (&a, &b) {
                    (Outcome::Lines(x), Outcome::Lines(y)) if x == y => {
                        ok.fetch_add(1, Ordering::Relaxed);
                    }
                    (Outcome::Lines(_), Outcome::Lines(_)) => {
                        let (u, l) = if do_reduce { reduce(&lua, &p.umbra, &p.lua) } else { (p.umbra.clone(), p.lua.clone()) };
                        std::fs::create_dir_all(&out_dir).unwrap();
                        let base = out_dir.join(format!("seed-{seed}"));
                        std::fs::write(base.with_extension("umbra"), &u).unwrap();
                        std::fs::write(base.with_extension("lua"), &l).unwrap();
                        let report = format!("umbra: {:#?}\nlua: {:#?}\n", run_umbra(&u), run_lua(&lua, &l));
                        std::fs::write(base.with_extension("txt"), &report).unwrap();
                        println!("MISMATCH seed {seed} -> {}", base.display());
                        failures.lock().unwrap().push(seed);
                    }
                    _ => {
                        broken.fetch_add(1, Ordering::Relaxed);
                        // A broken program is a generator bug or an umbra crash.
                        if let Outcome::Broken(m) = &a {
                            println!("BROKEN seed {seed} (umbra): {}", m.lines().next().unwrap_or(""));
                        }
                        if let Outcome::Broken(m) = &b {
                            println!("BROKEN seed {seed} (lua): {}", m.lines().next().unwrap_or(""));
                        }
                    }
                }
                std::io::stdout().flush().unwrap();
            });
        }
    });
    let f = failures.into_inner().unwrap();
    println!(
        "{} programs in {:.1?}: {} agree, {} mismatch, {} broken",
        seeds,
        t0.elapsed(),
        ok.into_inner(),
        f.len(),
        broken.into_inner()
    );
    if !f.is_empty() {
        std::process::exit(1);
    }
}

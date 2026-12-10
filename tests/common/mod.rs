//! Helpers shared by the Rust-level integration tests.
#![allow(dead_code, reason = "each test crate uses a different subset of these helpers")]

use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicUsize, Ordering};

use umbra::Umbra;

/// Runs `src` in a fresh VM and returns its printed lines, or the error.
pub fn run_capture(src: &str) -> Result<Vec<String>, umbra::Error> {
    let (mut vm, log) = logging_vm();
    vm.eval(src)?;
    drop(vm);
    Ok(log.take())
}

/// Runs `src` and returns its printed lines, panicking with the script on failure.
pub fn capture(src: &str) -> Vec<String> {
    run_capture(src).unwrap_or_else(|e| panic!("script failed: {e}\n{src}"))
}

pub fn assert_output(src: &str, expected: &[&str]) {
    assert_eq!(capture(src), expected, "script: {src}");
}

/// Runs `src` in a fresh VM, printing to stdout.
pub fn run(src: &str) -> Result<(), umbra::Error> {
    Umbra::new().eval(src).map(drop)
}

/// Runs `src`, which must fail to compile or run, and returns the error message.
pub fn run_err(src: &str) -> String {
    Umbra::new().eval(src).expect_err(src).to_string()
}

/// A VM whose `print` output is collected into the returned log.
pub fn logging_vm() -> (Umbra, Rc<RefCell<Vec<String>>>) {
    let log = Rc::new(RefCell::new(Vec::new()));
    let sink = Rc::clone(&log);
    (Umbra::with_print(move |l| sink.borrow_mut().push(l.to_owned())), log)
}

fn unique(tag: &str) -> String {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    format!("umbra_test_{}_{}_{tag}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed))
}

/// A unique file path under the system temp dir, removed on drop.
pub struct TempFile(PathBuf);

impl TempFile {
    pub fn new(tag: &str) -> Self {
        TempFile(std::env::temp_dir().join(unique(tag)))
    }

    pub fn path(&self) -> &Path {
        &self.0
    }

    /// The path as a quoted umbra string literal, for splicing into scripts.
    pub fn lit(&self) -> String {
        let s = self.0.to_str().expect("temp path is not UTF-8");
        format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\""))
    }
}

impl Drop for TempFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// A module loadable by `require`, removed on drop.
///
/// `require` resolves names relative to the working directory (the package
/// root under `cargo test`), so the file lives in a unique directory under
/// `target/` rather than the system temp dir.
pub struct TempModule {
    dir: PathBuf,
    name: String,
}

impl TempModule {
    pub fn new(source: &str) -> Self {
        let leaf = unique("mod");
        let dir = Path::new("target").join(&leaf);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("m.umbra"), source).unwrap();
        TempModule { dir, name: format!("target.{leaf}.m") }
    }

    /// The dotted name to pass to `require`.
    pub fn name(&self) -> &str {
        &self.name
    }
}

impl Drop for TempModule {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

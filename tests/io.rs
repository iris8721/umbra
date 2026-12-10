//! `io`, `require` and `<close>` against real files, each under a unique path.

mod common;

use common::*;
use umbra::{run, run_capture};

#[test]
fn require_loads_compiles_and_caches_a_module() {
    let module = TempModule::new("var calls = 0\nfn get() { calls = calls + 1; return calls }\nreturn { get = get }");
    let name = module.name();
    let result = run_capture(&format!(
        "let m = require(\"{name}\")
        print(m.get())
        print(m.get())
        let m2 = require(\"{name}\")
        print(m2.get())"
    ));
    // Cached: m2 is the SAME module table as m, so its internal `calls`
    // state carries over rather than require() re-running the file.
    assert_eq!(result.unwrap(), vec!["1", "2", "3"]);
}

#[test]
fn io_open_writes_then_reads_a_file() {
    let file = TempFile::new("rw.txt");
    let p = file.lit();
    assert_output(
        &format!(
            "let f = io.open({p}, \"w\")
            f:write(\"line one\\n\")
            f:write(\"line two\\n\")
            f:close()
            let g = io.open({p}, \"r\")
            print(g:read())
            print(g:read())
            print(g:read())
            g:close()"
        ),
        &["line one", "line two", "nil"],
    );
}

#[test]
fn io_open_lines_iterates_each_line() {
    let file = TempFile::new("lines.txt");
    std::fs::write(file.path(), "a\nb\nc\n").unwrap();
    let p = file.lit();
    assert_output(
        &format!(
            "let f = io.open({p}, \"r\")
            for line in f:lines() {{
                print(line)
            }}
            f:close()"
        ),
        &["a", "b", "c"],
    );
}

#[test]
fn io_open_read_after_close_is_an_error() {
    let file = TempFile::new("closed.txt");
    std::fs::write(file.path(), "x").unwrap();
    let p = file.lit();
    let result = run(&format!(
        "let f = io.open({p}, \"r\")
        f:close()
        f:read()"
    ));
    assert!(result.is_err());
}

#[test]
fn vm_close_attribute_closes_real_file_handle() {
    let file = TempFile::new("close_attr.txt");
    let p = file.lit();
    assert_output(
        &format!(
            "if true {{
                let f <close> = io.open({p}, \"w\")
                f:write(\"data\")
            }}
            let g = io.open({p}, \"r\")
            print(g:read())
            g:close()"
        ),
        &["data"],
    );
}

#[test]
fn io_file_write_returns_handle_and_read_formats() {
    let file = TempFile::new("handle.txt");
    let p = file.lit();
    assert_output(
        &format!(
            r#"let f = io.open({p}, "w")
            print(f:write("3.5 42 rest\nlast") == f)
            f:close()
            let r = io.open({p}, "r")
            print(r:read("n"))
            print(r:read("n"))
            print(r:read("l"))
            print(r:read("l"))
            print(r:read("l"))
            r:close()"#
        ),
        &["true", "3.5", "42", " rest", "last", "nil"],
    );
    assert_output(
        &format!(
            r#"let r = io.open({p}, "r")
            print(r:read("L"))
            r:close()
            let r2 = io.open({p}, "r")
            print(r2:read(3))
            r2:close()"#
        ),
        &["3.5 42 rest\n", "3.5"],
    );
    assert_output(&format!("for l in io.lines({p}) {{ print(l) }}"), &["3.5 42 rest", "last"]);
    let missing = TempFile::new("never_created");
    assert!(run(&format!("io.lines({})", missing.lit())).is_err());
}

#[test]
fn io_binary_mode_roundtrip() {
    let file = TempFile::new("bytes.bin");
    let p = file.lit();
    assert_output(
        &format!(
            "let f = io.open({p}, \"wb\")
            f:write(string.pack(\"<i4\", 0x01020304))
            f:write(string.pack(\"BB\", 0, 255))
            f:close()
            let g = io.open({p}, \"rb\")
            let d = g:read(6)
            print(type(d), #d, d[1], d[4], d[5], d[6])
            print(string.unpack(\"<i4\", d))
            g:close()"
        ),
        &["bytes\t6\t4\t1\t0\t255", "16909060\t5"],
    );
}

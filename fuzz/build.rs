// cargo-fuzz passes `/include:main` to every crate on MSVC, which breaks
// linking umbra's cdylib; it is run with `--no-include-main-msvc` and the
// flag is re-added here for the fuzz binaries only. The binaries also get a
// 256 MiB main-thread stack: libFuzzer calls the target on the main thread,
// and ASan's enlarged frames would otherwise overflow the default 1 MiB
// before the VM's own nesting limit (200 C levels) is reached.
fn main() {
    if std::env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc") {
        println!("cargo:rustc-link-arg-bins=/include:main");
        println!("cargo:rustc-link-arg-bins=/STACK:268435456");
    }
}

#!/usr/bin/env bash
# Build and run one cargo-fuzz target on Windows MSVC (also works elsewhere).
#   fuzz/run.sh <compile|run|run_gen|capi> [seconds] [extra libFuzzer args...]
# Needs cargo-fuzz and a nightly toolchain (NIGHTLY, default nightly-2025-01-15).
set -euo pipefail
cd "$(dirname "$0")"
target=${1:?target: compile, run, run_gen or capi}
secs=${2:-300}
shift $(( $# < 2 ? $# : 2 ))
nightly=${NIGHTLY:-nightly-2025-01-15}
export RUSTUP_TOOLCHAIN=$nightly
RUSTC="$(rustup which --toolchain "$nightly" rustc)"
export RUSTC
# umbra is also a cdylib, which cannot link with cargo-fuzz's MSVC
# `/include:main`; build.rs re-adds it for the fuzz binaries only.
cargo fuzz build --no-include-main-msvc "$target"
out=target/x86_64-pc-windows-msvc/release
if [[ -d $out ]]; then
    # The ASan runtime DLL must sit next to the binary on Windows.
    dll=$(find "/c/Program Files/Microsoft Visual Studio" -path '*HostX64/x64/clang_rt.asan_dynamic-x86_64.dll' 2>/dev/null | head -1 || true)
    [[ -n $dll && ! -f $out/clang_rt.asan_dynamic-x86_64.dll ]] && cp "$dll" "$out/"
else
    out=$(ls -d target/*/release | head -1)
fi
mkdir -p "corpus/$target" "artifacts/$target"
# Seed the script targets with every golden script, bench and example.
if [[ $target == compile || $target == run ]] && [[ -z $(ls -A "corpus/$target") ]]; then
    i=0
    while IFS= read -r f; do cp "$f" "corpus/$target/seed$((i++))"; done \
        < <(find ../tests/scripts ../bench ../example -name '*.umbra')
fi
exec "$out/$target" -artifact_prefix="artifacts/$target/" -max_total_time="$secs" \
    -rss_limit_mb=4096 -timeout=20 "$@" "corpus/$target"

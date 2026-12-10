#!/usr/bin/env bash
# Wall-clock benchmark: umbra vs PUC Lua 5.4, best of N runs per script.
# Usage: bench/run.sh [umbra-binary] [runs] [bench-name...]
#   UMBRA defaults to target/release/examples/run (cargo build --release --example run), LUA to `lua` on PATH.
set -euo pipefail
umbra=${1:-$(dirname "$0")/../target/release/examples/run}
umbra=$(realpath "$umbra")
[ -x "$umbra" ] || [ -x "$umbra.exe" ] || { echo "no umbra binary at $umbra (cargo build --release --example run)" >&2; exit 1; }
cd "$(dirname "$0")"
runs=${2:-5}
shift $(( $# < 2 ? $# : 2 ))
lua=${LUA:-lua}
names=("$@")
if [ ${#names[@]} -eq 0 ]; then
    for f in *.umbra; do names+=("${f%.umbra}"); done
fi

best_ms() { # best_ms <cmd...>: prints the fastest of $runs wall-clock runs in ms
    local best=
    for _ in $(seq "$runs"); do
        local t0=$EPOCHREALTIME
        "$@" > /dev/null
        local t1=$EPOCHREALTIME
        local ms=$(( (${t1/./} - ${t0/./}) / 1000 ))
        if [ -z "$best" ] || [ "$ms" -lt "$best" ]; then best=$ms; fi
    done
    echo "$best"
}

printf '| bench | umbra ms | lua ms | umbra/lua |\n|---|---|---|---|\n'
for n in "${names[@]}"; do
    u=$(best_ms "$umbra" "$n.umbra")
    l=$(best_ms "$lua" "$n.lua")
    printf '| %s | %d | %d | %d.%02d× |\n' "$n" "$u" "$l" $(( u / l )) $(( u * 100 / l % 100 ))
done

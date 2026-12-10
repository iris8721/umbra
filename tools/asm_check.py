"""Check that every threaded-dispatch handler hands off by tail call.

Usage: python tools/asm_check.py [run.exe]

Without an argument, builds the release `run` example with line tables into
target/asm-check (CARGO_PROFILE_RELEASE_DEBUG=line-tables-only: debug info
does not change code generation, it only names the handlers, which are
internal symbols a plain release PDB lacks) and checks that. With one, the
PDB must sit next to the executable.

Windows x64 only: disassembles with cdb from the Windows SDK debugging tools
(override the path with the CDB environment variable). For every handler
(src/vm/threaded.rs, `t_*`) it counts indirect jumps (dispatch to the next
handler), direct jumps to other handlers (cold continuations, th_reenter),
calls and pushes. It fails when a handler makes an indirect call or calls a
handler or th_reenter instead of jumping to it: such a handler leaves a
native frame behind for every instruction it runs.
"""
import os
import re
import subprocess
import sys
import tempfile

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
CDB = os.environ.get("CDB", r"C:\Program Files (x86)\Windows Kits\10\Debuggers\x64\cdb.exe")
# A jump or call target that is a handler or the re-entry trampoline itself
# (not a branch inside one: those print as name+0xNN).
# The module name is the executable's base name (cdb's `module!symbol`).
DISPATCH = None
INSN = re.compile(r"^[0-9a-f`]+ [0-9a-f]+\s+(\w+)\s*(.*)$")
# uf block label; it follows direct jumps into other functions, whose
# blocks must not count toward the handler.
BLOCK = None


def set_module(mod):
    global DISPATCH, BLOCK, MOD
    MOD = mod
    DISPATCH = re.compile(re.escape(mod) + r"!umbra::vm::(t_\w+|th_reenter) \(")
    BLOCK = re.compile("^" + re.escape(mod) + r"!(\S+?)(\+0x[0-9a-f]+)?:$")


def build():
    env = dict(os.environ, CARGO_PROFILE_RELEASE_DEBUG="line-tables-only")
    target = os.path.join(ROOT, "target", "asm-check")
    subprocess.run(["cargo", "build", "--release", "--example", "run", "--target-dir", target],
                   cwd=ROOT, env=env, check=True)
    return os.path.join(target, "release", "examples", "run.exe")


def cdb(exe, commands):
    # A command file: the handler list overflows a -c command line.
    with tempfile.NamedTemporaryFile("w", suffix=".txt", delete=False) as f:
        f.write(f"ld {MOD}\n" + "\n".join(commands) + "\nq\n")
        script = f.name
    try:
        out = subprocess.run([CDB, "-z", exe, "-y", os.path.dirname(exe), "-cf", script],
                             capture_output=True, text=True, check=True).stdout
    finally:
        os.unlink(script)
    return out


def main():
    exe = os.path.abspath(sys.argv[1]) if len(sys.argv) > 1 else build()
    set_module(os.path.splitext(os.path.basename(exe))[0])
    listing = cdb(exe, [f"x {MOD}!umbra::vm::t_*"])
    handlers = sorted(set(re.findall(re.escape(MOD) + r"!umbra::vm::(t_\w+)\b", listing)))
    if not handlers:
        sys.exit(f"no handlers found in {exe}: not a threaded build, or no PDB with line tables next to it")
    out = cdb(exe, [c for h in handlers for c in (f".echo HANDLER {h}", f"uf {MOD}!umbra::vm::{h}")])

    stats = {}
    cur = None
    inside = False
    for line in out.splitlines():
        if line.startswith("HANDLER "):
            cur = line.split()[1]
            stats[cur] = {"dispatch": 0, "chain": 0, "calls": 0, "pushes": 0, "bad": []}
            continue
        b = BLOCK.match(line)
        if b:
            inside = b.group(1) == f"umbra::vm::{cur}"
            continue
        m = INSN.match(line) if cur and inside else None
        if not m:
            continue
        op, arg = m.groups()
        s = stats[cur]
        indirect = "ptr [" in arg or re.fullmatch(r"r\w+", arg.strip()) is not None
        target = DISPATCH.search(arg)
        if op == "jmp" and indirect:
            s["dispatch"] += 1
        elif op == "jmp" and target:
            s["chain"] += 1
        elif op == "call" and (indirect or target):
            s["bad"].append(arg.strip())
        elif op == "call":
            s["calls"] += 1
        elif op == "push":
            s["pushes"] += 1

    print(f"{'handler':22} {'jmp *':>6} {'jmp h':>6} {'calls':>6} {'pushes':>6}")
    for h, s in sorted(stats.items()):
        print(f"{h:22} {s['dispatch']:6} {s['chain']:6} {s['calls']:6} {s['pushes']:6}"
              + ("   NON-TAIL: " + "; ".join(s["bad"]) if s["bad"] else ""))
    bad = [h for h, s in stats.items() if s["bad"]]
    print(f"{len(stats)} handlers; non-tail dispatch: {', '.join(bad) if bad else 'none'}")
    sys.exit(1 if bad else 0)


if __name__ == "__main__":
    main()

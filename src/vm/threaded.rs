// Tail-call threaded dispatch. Included into vm/mod.rs when build.rs sets
// cfg(umbra_threaded): optimized x86_64 builds.
//
// Every opcode has a handler with one signature, ending in
// `return THANDLERS[next op](..)`, which LLVM compiles to a sibling call —
// an indirect `jmp` — so each instruction dispatches straight to the next
// one's handler with the interpreter state (vm, ip, register window,
// instruction, proto) in argument registers. Handlers implement the match
// loop's fast paths only. Anything else stores the pc in the frame and
// returns a status to run_inner, which runs that one instruction through
// the match loop (run_loop::<true>) and re-enters the handlers; the op
// bodies the match loop itself keeps out of line (op_concat, op_call_other,
// ...) are called directly instead, followed by the same checkpoint work.
//
// What keeps the chain from growing the native stack (tests/dispatch_stack.rs
// catches a regression; tools/asm_check.py checks the machine code):
// - sysv64 rather than the Win64 Rust ABI: six integer argument registers,
//   so five arguments still allow a sibling call. "-unwind", because plain
//   sysv64 wraps every call that may unwind in an abort landing pad, which
//   forces a frame on the fast path; panics must reach the embedding API.
// - Handlers never pass the address of one of their own locals to a call
//   (a by-reference key, a Result returned through memory): an escaping
//   alloca stops LLVM from marking the dispatch call `tail`. Out-of-line
//   helpers take and return scalars; errors are parked in vm.th_err.
// - Any call in a handler costs it a prologue, so hot handlers make none:
//   work that must call out continues in a separate handler-shaped
//   function (mostly #[cold]) reached by a direct tail call.

macro_rules! th {
    ($(#[$m:meta])* fn $name:ident($vm:ident, $ip:ident, $base:ident, $i:ident, $proto:ident) $body:block) => {
        $(#[$m])*
        /// # Safety
        /// `proto` is the top frame's proto, `ip` points just past
        /// instruction `i` in its code and `base` at the top frame's register
        /// window in `vm.regs` (\[code\] and \[proto\] in `crate::vm`).
        #[allow(unused_mut, unused_variables, unused_unsafe, reason = "every handler has one signature; each uses a different subset of it")]
        unsafe extern "sysv64-unwind" fn $name($vm: &mut Vm, mut $ip: *const u32, mut $base: *mut Value, $i: u32, mut $proto: *const Proto) -> u32 {
            // SAFETY: the handler contract above; operand accesses rely on
            // \[code\], object accesses on \[live\].
            unsafe { $body }
        }
    };
}
type Th = unsafe extern "sysv64-unwind" fn(&mut Vm, *const u32, *mut Value, u32, *const Proto) -> u32;

// Handler chain status. TH_GO only passes between a handler and its
// out-of-line helpers ("carry on"); run_inner sees the other four.
const TH_GO: u32 = 0;
// Run the instruction at frame.pc through the match loop.
const TH_BAIL: u32 = 1;
// A checkpoint is due: GC/limit work first, then as TH_BAIL.
const TH_CHECK: u32 = 2;
// A Return (or native tail call) ended the run.
const TH_DONE: u32 = 3;
// Error parked in vm.th_err.
const TH_ERR: u32 = 4;

// Fetch the next instruction and tail-call its handler.
macro_rules! tnext {
    ($vm:ident, $ip:ident, $base:ident, $proto:ident) => {{
        let ni = *$ip;
        return (*THANDLERS.get_unchecked((ni & 0xFF) as usize))($vm, $ip.add(1), $base, ni, $proto);
    }};
}
// Hand the current instruction to the match loop.
macro_rules! tbail {
    ($vm:ident, $ip:ident, $proto:ident) => { return tstop($vm, $ip.sub(1), $proto, TH_BAIL) };
}
// GC/budget checkpoint (the match loop's ck!): when due, the match loop
// does the checkpoint work and runs the instruction at `ip`.
macro_rules! tck {
    ($vm:ident, $ip:ident, $proto:ident) => {
        $vm.step_count += 1;
        if $vm.step_count > $vm.gc.check_at { return tstop($vm, $ip, $proto, TH_CHECK); }
    };
}
macro_rules! treg {
    ($base:ident, $r:expr) => { *$base.add($r) };
}
// RK operand; a constant the caches can't produce yet bails.
macro_rules! trk {
    ($vm:ident, $ip:ident, $base:ident, $proto:ident, $x:expr) => {{
        let x = $x;
        if is_rk(x) {
            match tconst($vm, $proto, rk_idx(x)) { Some(v) => v, None => tbail!($vm, $ip, $proto) }
        } else { *$base.add(x) }
    }};
}
// Continue in a cold handler-shaped function.
macro_rules! tslow {
    ($f:ident, $vm:ident, $ip:ident, $base:ident, $i:ident, $proto:ident) => {
        return $f($vm, $ip, $base, $i, $proto)
    };
}
// Fused conditional jump: the compiler always emits a Jmp right after a
// conditional op; a backward target is a loop edge and checkpoints.
macro_rules! tcond {
    ($vm:ident, $ip:ident, $base:ident, $proto:ident, $taken:expr) => {{
        let j = *$ip;
        $ip = $ip.add(1);
        if $taken {
            let off = isbx(j);
            $ip = $ip.offset(off as isize);
            if off < 0 { tck!($vm, $ip, $proto); }
        }
        tnext!($vm, $ip, $base, $proto)
    }};
}
// The match loop's `continue 'outer`: checkpoint work, then resume
// wherever the top frame now is (frame.pc must be current).
macro_rules! touter {
    ($vm:ident) => {{
        if th_head($vm) != TH_GO { return TH_ERR; }
        return th_reenter($vm);
    }};
}
// An out-of-line op body (the closure returns Ok(true) when the run
// ended), then `continue 'outer`.
macro_rules! tcall_op {
    ($vm:ident, $ip:ident, $proto:ident, $f:expr) => {{
        tsave_pc($vm, $ip, $proto);
        let s = th_try($vm, $f);
        if s != TH_GO { return s; }
        touter!($vm)
    }};
}

/// # Safety
/// `vm` must have a frame; `proto` must be the top frame's proto and `ip` point into its code.
#[inline(always)]
unsafe fn tsave_pc(vm: &mut Vm, ip: *const u32, proto: *const Proto) {
    // SAFETY: this fn's contract: there is a frame and `ip` points into `proto`'s code.
    unsafe {
        let n = vm.frames.len();
        let f = &mut *vm.frames.as_mut_ptr().add(n - 1);
        f.pc = ip.offset_from((*proto).code.as_ptr()).cast_unsigned();
    }
}
/// # Safety
/// As for `tsave_pc`.
#[inline(always)]
unsafe fn tstop(vm: &mut Vm, ip: *const u32, proto: *const Proto, status: u32) -> u32 {
    // SAFETY: this fn's contract is tsave_pc's.
    unsafe { tsave_pc(vm, ip, proto); }
    status
}
/// # Safety
/// `vm` must have a frame; the reference is valid until `vm.frames`
/// is pushed or popped (\[frame\] in `crate::vm`).
#[inline(always)]
unsafe fn ttop_frame<'a>(vm: &mut Vm) -> &'a mut Frame {
    // SAFETY: the caller guarantees a frame (contract).
    unsafe { &mut *vm.frames.as_mut_ptr().add(vm.frames.len() - 1) }
}

// Resume at the top frame's saved pc, after anything that may have pushed,
// popped or swapped frames or moved the registers.
/// # Safety
/// `vm` must have a frame whose saved pc and base are valid for its
/// proto (\[code\] in `crate::vm`).
unsafe extern "sysv64-unwind" fn th_reenter(vm: &mut Vm) -> u32 {
    // SAFETY: this fn's contract; handler indices are masked to the table size.
    unsafe {
        let f = ttop_frame(vm);
        let proto = f.proto;
        let ip = (*proto).code.as_ptr().add(f.pc);
        let base = vm.regs.as_mut_ptr().add(f.base);
        let ni = *ip;
        (*THANDLERS.get_unchecked((ni & 0xFF) as usize))(vm, ip.add(1), base, ni, proto)
    }
}

#[inline(never)]
fn th_head(vm: &mut Vm) -> u32 {
    match vm.run_head() {
        Ok(()) => TH_GO,
        Err(e) => { vm.th_err = Some(e); TH_ERR }
    }
}

// Runs an out-of-line op body. Its Result stays in here: handlers only
// ever see a scalar status.
#[inline(never)]
fn th_try(vm: &mut Vm, f: impl FnOnce(&mut Vm) -> VmResult<bool>) -> u32 {
    match f(vm) {
        Ok(false) => TH_GO,
        Ok(true) => TH_DONE,
        Err(e) => { vm.th_err = Some(e); TH_ERR }
    }
}

#[inline(always)]
fn tint(v: Value) -> i64 { (v.raw_bits() << 16).cast_signed() >> 16 }

// Inline-int arithmetic on the 48-bit payload shifted to the top of an
// i64: the i64 operation overflows exactly when the result leaves the
// inline range, so the overflow flag is the range check.
#[inline(always)]
fn thi(v: Value) -> i64 { (v.raw_bits() << 16).cast_signed() }
#[inline(always)]
fn tfrom_hi(h: i64) -> Value { Value::from_raw((h.cast_unsigned() >> 16) | Value::int(0).raw_bits()) }

// Sign-extending from 48 bits is the identity exactly on the inline range.
#[inline(always)]
fn tfits(n: i64) -> bool { (n << 16) >> 16 == n }

#[inline(always)]
fn tflt(v: Value) -> f64 { f64::from_bits(v.raw_bits()) }

// A constant whose Value the caches already hold (resolve_const's fast
// half); None for a string not yet interned by this VM, a boxed-range
// integer, or a hand-built proto without kvals.
/// # Safety
/// `proto` must be a live proto (\[proto\]) and `idx` one of its
/// constant indices (\[code\]).
#[inline(always)]
unsafe fn tconst(vm: &Vm, proto: *const Proto, idx: usize) -> Option<Value> {
    // SAFETY: this fn's contract: a live proto and an in-range constant index.
    unsafe {
        let p = &*proto;
        let &bits = p.kvals.get(idx)?;
        if bits != crate::chunk::KVAL_UNRESOLVED { return Some(Value::from_raw(bits)); }
        // VM ids start at 1, so a matching owner means the bits are set.
        if let Const::Str(sc) = p.consts.get_unchecked(idx)
            && let (owner, bits) = sc.cached()
            && owner == vm.id
        {
            return Some(Value::from_raw(bits));
        }
        None
    }
}

// A field op's key — GetField/SetField/SelfOp keys are always constant
// strings — and the executing instruction's first field-cache slot
// (SelfOp's second is the next one). None until this VM has interned the
// key, or for a hand-built proto without caches.
/// # Safety
/// `proto` must be a live proto, `ip` point just past a field instruction
/// in its code and `k` be that instruction's constant index (\[code\]).
#[inline(always)]
unsafe fn tfield<'a>(vm: &Vm, proto: *const Proto, ip: *const u32, k: usize) -> Option<(*mut u8, &'a Cell<u32>)> {
    // SAFETY: this fn's contract; field constants are interned strings once cached.
    unsafe {
        let p = &*proto;
        let Const::Str(sc) = p.consts.get_unchecked(k) else { return None };
        let (owner, bits) = sc.cached();
        // VM ids start at 1, so a matching owner means the bits are set.
        if owner != vm.id { return None; }
        let pc = ip.offset_from(p.code.as_ptr()).cast_unsigned() - 1;
        Some((Value::from_raw(bits).as_string().unwrap_unchecked(), p.field_cache.get(2 * pc)?))
    }
}

th! { fn t_bail(vm, ip, base, i, proto) { tbail!(vm, ip, proto) } }

th! { fn t_loadnil(vm, ip, base, i, proto) {
    treg!(base, ia(i)) = Value::nil();
    tnext!(vm, ip, base, proto)
} }
th! { fn t_loadbool(vm, ip, base, i, proto) {
    treg!(base, ia(i)) = Value::bool(ib(i) != 0);
    if ic(i) != 0 { ip = ip.add(1); }
    tnext!(vm, ip, base, proto)
} }
th! { fn t_loadint(vm, ip, base, i, proto) {
    treg!(base, ia(i)) = Value::int(i64::from(isbx(i)));
    tnext!(vm, ip, base, proto)
} }
th! { fn t_loadk(vm, ip, base, i, proto) {
    let Some(v) = tconst(vm, proto, ibx(i)) else { tbail!(vm, ip, proto) };
    treg!(base, ia(i)) = v;
    tnext!(vm, ip, base, proto)
} }
th! { fn t_move(vm, ip, base, i, proto) {
    treg!(base, ia(i)) = treg!(base, ib(i));
    tnext!(vm, ip, base, proto)
} }
th! { fn t_not(vm, ip, base, i, proto) {
    treg!(base, ia(i)) = Value::bool(!treg!(base, ib(i)).is_truthy());
    tnext!(vm, ip, base, proto)
} }

// Inline ints whose result stays inline, or two floats; everything else
// (boxed ints, mixed operands, metamethods, errors) bails.
macro_rules! t_arith {
    ($name:ident, |$x:ident, $y:ident| $iop:expr, $fop:tt) => {
        th! { fn $name(vm, ip, base, i, proto) {
            let bv = trk!(vm, ip, base, proto, ib(i));
            let cv = trk!(vm, ip, base, proto, ic(i));
            if bv.is_int() && cv.is_int() {
                let ($x, $y) = (bv, cv);
                let Some(h) = $iop else { tbail!(vm, ip, proto) };
                treg!(base, ia(i)) = tfrom_hi(h);
            } else if bv.is_float() && cv.is_float() {
                treg!(base, ia(i)) = Value::float(tflt(bv) $fop tflt(cv));
            } else {
                tbail!(vm, ip, proto)
            }
            tnext!(vm, ip, base, proto)
        } }
    };
}
t_arith!(t_add, |x, y| thi(x).checked_add(thi(y)), +);
t_arith!(t_sub, |x, y| thi(x).checked_sub(thi(y)), -);
t_arith!(t_mul, |x, y| thi(x).checked_mul(tint(y)), *);

th! { fn t_div(vm, ip, base, i, proto) {
    let bv = trk!(vm, ip, base, proto, ib(i));
    let cv = trk!(vm, ip, base, proto, ic(i));
    let x = if bv.is_float() { tflt(bv) } else if bv.is_int() { tint(bv) as f64 } else { tbail!(vm, ip, proto) };
    let y = if cv.is_float() { tflt(cv) } else if cv.is_int() { tint(cv) as f64 } else { tbail!(vm, ip, proto) };
    treg!(base, ia(i)) = Value::float(x / y);
    tnext!(vm, ip, base, proto)
} }

macro_rules! t_arith_imm {
    ($name:ident, $iop:ident, $fop:tt) => {
        th! { fn $name(vm, ip, base, i, proto) {
            let bv = treg!(base, ib(i));
            let k = ici(i);
            if bv.is_int() {
                let Some(h) = thi(bv).$iop(k << 16) else { tbail!(vm, ip, proto) };
                treg!(base, ia(i)) = tfrom_hi(h);
            } else if bv.is_float() {
                treg!(base, ia(i)) = Value::float(tflt(bv) $fop k as f64);
            } else {
                tbail!(vm, ip, proto)
            }
            tnext!(vm, ip, base, proto)
        } }
    };
}
t_arith_imm!(t_addi, checked_add, +);
t_arith_imm!(t_subi, checked_sub, -);

th! { fn t_unm(vm, ip, base, i, proto) {
    let v = treg!(base, ib(i));
    if v.is_int() {
        let Some(h) = thi(v).checked_neg() else { tbail!(vm, ip, proto) };
        treg!(base, ia(i)) = tfrom_hi(h);
    } else if v.is_float() {
        treg!(base, ia(i)) = Value::float(-tflt(v));
    } else {
        tbail!(vm, ip, proto)
    }
    tnext!(vm, ip, base, proto)
} }

// Integer-only ops: inline operands, inline result, no division by zero.
macro_rules! t_intop {
    ($name:ident, |$x:ident, $y:ident| $e:expr, $guard:expr) => {
        th! { fn $name(vm, ip, base, i, proto) {
            let bv = trk!(vm, ip, base, proto, ib(i));
            let cv = trk!(vm, ip, base, proto, ic(i));
            if !(bv.is_int() && cv.is_int()) { tbail!(vm, ip, proto) }
            let ($x, $y) = (tint(bv), tint(cv));
            if !$guard { tbail!(vm, ip, proto) }
            let n: i64 = $e;
            if !tfits(n) { tbail!(vm, ip, proto) }
            treg!(base, ia(i)) = Value::int(n);
            tnext!(vm, ip, base, proto)
        } }
    };
}
t_intop!(t_idiv, |x, y| lua_idiv(x, y), y != 0);
t_intop!(t_mod, |x, y| lua_mod(x, y), y != 0);
t_intop!(t_band, |x, y| x & y, true);
t_intop!(t_bor, |x, y| x | y, true);
t_intop!(t_bxor, |x, y| x ^ y, true);
t_intop!(t_shl, |x, y| lua_shl(x, y), true);
t_intop!(t_shr, |x, y| lua_shl(x, y.wrapping_neg()), true);

th! { fn t_bnot(vm, ip, base, i, proto) {
    let v = treg!(base, ib(i));
    if !v.is_int() { tbail!(vm, ip, proto) }
    // The inline range is symmetric around -1/2, so !x stays inline.
    treg!(base, ia(i)) = Value::int(!tint(v));
    tnext!(vm, ip, base, proto)
} }

macro_rules! t_cmp {
    ($name:ident, $op:tt) => {
        th! { fn $name(vm, ip, base, i, proto) {
            let bv = trk!(vm, ip, base, proto, ib(i));
            let cv = trk!(vm, ip, base, proto, ic(i));
            let r = if bv.is_int() && cv.is_int() {
                tint(bv) $op tint(cv)
            } else if bv.is_float() && cv.is_float() {
                tflt(bv) $op tflt(cv)
            } else {
                tbail!(vm, ip, proto)
            };
            tcond!(vm, ip, base, proto, r == (ia(i) != 0))
        } }
    };
}
t_cmp!(t_lt, <);
t_cmp!(t_le, <=);

macro_rules! t_cmp_imm {
    ($name:ident, |$x:ident, $k:ident| $e:expr) => {
        th! { fn $name(vm, ip, base, i, proto) {
            let bv = treg!(base, ib(i));
            if !bv.is_int() { tbail!(vm, ip, proto) }
            let $x = tint(bv);
            let $k = ici(i);
            tcond!(vm, ip, base, proto, ($e) == (ia(i) != 0))
        } }
    };
}
t_cmp_imm!(t_lti, |x, k| x < k);
t_cmp_imm!(t_lei, |x, k| x <= k);
t_cmp_imm!(t_gti, |x, k| k < x);
t_cmp_imm!(t_gei, |x, k| k <= x);

th! { fn t_eqi(vm, ip, base, i, proto) {
    let bv = treg!(base, ib(i));
    let k = ici(i);
    // As in the match loop: never a metamethod, and only a float can equal
    // the literal with different bits.
    let eq = bv.raw_bits() == Value::int(k).raw_bits() || (bv.is_float() && tflt(bv) == k as f64);
    tcond!(vm, ip, base, proto, eq == (ia(i) != 0))
} }
th! { fn t_eq(vm, ip, base, i, proto) {
    let bv = trk!(vm, ip, base, proto, ib(i));
    let cv = trk!(vm, ip, base, proto, ic(i));
    let eq = if bv.raw_bits() == cv.raw_bits() {
        !bv.is_nan()
    } else if bv.is_int() && cv.is_int() {
        false
    } else {
        tbail!(vm, ip, proto)
    };
    tcond!(vm, ip, base, proto, eq == (ia(i) != 0))
} }
th! { fn t_test(vm, ip, base, i, proto) {
    tcond!(vm, ip, base, proto, treg!(base, ia(i)).is_truthy() == (ic(i) != 0))
} }
th! { fn t_testset(vm, ip, base, i, proto) {
    let bv = treg!(base, ib(i));
    let taken = bv.is_truthy() == (ic(i) != 0);
    if taken { treg!(base, ia(i)) = bv; }
    tcond!(vm, ip, base, proto, taken)
} }
th! { fn t_jmp(vm, ip, base, i, proto) {
    let off = isbx(i);
    ip = ip.offset(off as isize);
    if off < 0 { tck!(vm, ip, proto); }
    tnext!(vm, ip, base, proto)
} }

th! { #[expect(clippy::cast_possible_wrap, reason = "lengths are bounded by MAX_ALLOC_LEN, so they fit in i64")] fn t_len(vm, ip, base, i, proto) {
    let v = treg!(base, ib(i));
    if v.is_string() {
        treg!(base, ia(i)) = Value::int(string_ref(v).len() as i64);
        tnext!(vm, ip, base, proto)
    }
    if v.is_table() {
        let t = table_ref(v);
        // length()'s answer without its search: the array part full to
        // its end.
        let n = t.array.len();
        if t.metatable.is_none() && (n == 0 || !t.array.get_unchecked(n - 1).is_nil()) {
            treg!(base, ia(i)) = Value::int(n as i64);
            tnext!(vm, ip, base, proto)
        }
    }
    tslow!(t_len_slow, vm, ip, base, i, proto)
} }
#[inline(never)]
fn th_len(t: *const Table) -> i64 {
    // SAFETY: handlers pass a live table [live].
    unsafe { (*t).length() }
}
th! { #[cold] #[inline(never)] fn t_len_slow(vm, ip, base, i, proto) {
    let v = treg!(base, ib(i));
    if v.is_table() && table_ref(v).metatable.is_none() {
        treg!(base, ia(i)) = Value::int(th_len(v.as_table().unwrap_unchecked() as *const Table));
        tnext!(vm, ip, base, proto)
    }
    tcall_op!(vm, ip, proto, move |vm: &mut Vm| vm.op_len(i).map(|()| false))
} }

th! { fn t_concat(vm, ip, base, i, proto) {
    tcall_op!(vm, ip, proto, move |vm: &mut Vm| vm.op_concat(i).map(|()| false))
} }
th! { fn t_interp(vm, ip, base, i, proto) {
    tcall_op!(vm, ip, proto, move |vm: &mut Vm| {
        let base = vm.top_frame().base;
        let v = vm.interp_concat(base + ib(i), base + ic(i))?;
        vm.regs[base + ia(i)] = v;
        Ok(false)
    })
} }

#[inline(never)]
fn th_new_table(vm: &mut Vm, b: usize, c: usize) -> Value { Value::table(vm.gc.new_table_sized(b, c)) }
th! { fn t_newtable(vm, ip, base, i, proto) {
    treg!(base, ia(i)) = th_new_table(vm, ib(i), ic(i));
    tck!(vm, ip, proto);
    tnext!(vm, ip, base, proto)
} }

// Scalar-only out-of-line table helpers for the cold continuations.
#[inline(never)]
fn th_get(t: *const Table, k: Value) -> Value {
    // SAFETY: handlers pass a live table [live].
    unsafe { (*t).raw_get(k) }
}
#[inline(never)]
fn th_set(t: *mut Table, k: Value, v: Value, gc: *mut Gc) {
    // SAFETY: handlers pass a live table [live] and the VM's own Gc.
    unsafe { (*t).raw_set(k, v, &mut *gc) }
}
#[inline(never)]
fn th_get_str(t: *const Table, ks: *mut u8, h: *const Cell<u32>) -> Value {
    // SAFETY: handlers pass a live table [live] and its instruction's field-cache slot.
    unsafe { (*t).hash.get_str_hinted(ks, &*h).unwrap_or(Value::nil()) }
}
#[inline(never)]
fn th_set_str(t: *mut Table, ks: *mut u8, v: Value, h: *const Cell<u32>) {
    // SAFETY: handlers pass a live table [live] and its instruction's field-cache slot.
    unsafe { (*t).hash.set_str_hinted(ks, v, &*h) }
}
// Overwrite of an existing field only; false when the key is absent.
#[inline(never)]
fn th_replace_str(t: *mut Table, ks: *mut u8, v: Value, h: *const Cell<u32>) -> bool {
    // SAFETY: handlers pass a live table [live] and its instruction's field-cache slot.
    unsafe {
        match (*t).hash.get_str_hinted_mut(ks, &*h) {
            Some(slot) => { *slot = v; true }
            None => false,
        }
    }
}

th! { #[expect(clippy::cast_possible_truncation, clippy::cast_sign_loss, reason = "the key is checked to be a valid array index first")] fn t_gettable(vm, ip, base, i, proto) {
    let tv = treg!(base, ib(i));
    let kv = trk!(vm, ip, base, proto, ic(i));
    if tv.is_table() && kv.is_int() {
        let t = table_ref(tv);
        let k = tint(kv);
        if k >= 1 && (k as usize) <= t.array.len() {
            let v = *t.array.get_unchecked(k as usize - 1);
            if !v.is_nil() || t.metatable.is_none() {
                treg!(base, ia(i)) = v;
                tnext!(vm, ip, base, proto)
            }
        }
    }
    tslow!(t_gettable_slow, vm, ip, base, i, proto)
} }
th! { #[cold] #[inline(never)] fn t_gettable_slow(vm, ip, base, i, proto) {
    let tv = treg!(base, ib(i));
    if !tv.is_table() { tbail!(vm, ip, proto) }
    let kv = trk!(vm, ip, base, proto, ic(i));
    let t = tv.as_table().unwrap_unchecked() as *const Table;
    let v = th_get(t, kv);
    if v.is_nil() && (*t).metatable.is_some() { tbail!(vm, ip, proto) }
    treg!(base, ia(i)) = v;
    tnext!(vm, ip, base, proto)
} }
th! { #[expect(clippy::cast_possible_truncation, clippy::cast_sign_loss, reason = "the key is checked to be a valid array index first")] fn t_settable(vm, ip, base, i, proto) {
    let tv = treg!(base, ia(i));
    let kv = trk!(vm, ip, base, proto, ib(i));
    if tv.is_table() && kv.is_int() {
        let t = table_ref(tv);
        let vv = trk!(vm, ip, base, proto, ic(i));
        let k = tint(kv);
        // An array-part key never also lives in the hash part (set_array
        // keeps it so), so the slot store is the whole raw set.
        if k >= 1 && (k as usize) <= t.array.len() && t.metatable.is_none()
            && (t.gc.color != GcColor::Black || !vv.maybe_gc())
        {
            *t.array.get_unchecked_mut(k as usize - 1) = vv;
            tnext!(vm, ip, base, proto)
        }
    }
    tslow!(t_settable_slow, vm, ip, base, i, proto)
} }
th! { #[cold] #[inline(never)] fn t_settable_slow(vm, ip, base, i, proto) {
    let tv = treg!(base, ia(i));
    let kv = trk!(vm, ip, base, proto, ib(i));
    let vv = trk!(vm, ip, base, proto, ic(i));
    // Integer and string keys (never nil or NaN) into a plain table: one
    // raw set, barrier included. The rest goes to the match loop.
    if !tv.is_table() || !(kv.is_int() || kv.is_string()) { tbail!(vm, ip, proto) }
    let t = tv.as_table().unwrap_unchecked().cast::<Table>();
    if (*t).metatable.is_some() { tbail!(vm, ip, proto) }
    th_set(t, kv, vv, &raw mut vm.gc);
    tnext!(vm, ip, base, proto)
} }

th! { fn t_getfield(vm, ip, base, i, proto) {
    let tv = treg!(base, ib(i));
    if tv.is_table()
        && let Some((ks, h)) = tfield(vm, proto, ip, ic(i))
        && let Some(v) = table_ref(tv).hash.get_str_at_hint(ks, h)
    {
        treg!(base, ia(i)) = v;
        tnext!(vm, ip, base, proto)
    }
    tslow!(t_getfield_slow, vm, ip, base, i, proto)
} }
th! { #[cold] #[inline(never)] fn t_getfield_slow(vm, ip, base, i, proto) {
    let tv = treg!(base, ib(i));
    if !tv.is_table() { tbail!(vm, ip, proto) }
    let Some((ks, h)) = tfield(vm, proto, ip, ic(i)) else { tbail!(vm, ip, proto) };
    let t = tv.as_table().unwrap_unchecked() as *const Table;
    let v = th_get_str(t, ks, h);
    if v.is_nil() && (*t).metatable.is_some() { tbail!(vm, ip, proto) }
    treg!(base, ia(i)) = v;
    tnext!(vm, ip, base, proto)
} }
th! { fn t_setfield(vm, ip, base, i, proto) {
    let tv = treg!(base, ia(i));
    let vv = trk!(vm, ip, base, proto, ic(i));
    if tv.is_table() && !vv.is_nil() {
        let t = table_ref(tv);
        // Constant keys are rooted: only the value may need a barrier.
        // Overwrite of the field in the hinted slot (with or without a
        // metatable: __newindex never sees present keys).
        if (t.gc.color != GcColor::Black || !vv.maybe_gc())
            && let Some((ks, h)) = tfield(vm, proto, ip, ib(i))
            && let Some(slot) = t.hash.get_str_at_hint_mut(ks, h)
        {
            *slot = vv;
            tnext!(vm, ip, base, proto)
        }
    }
    tslow!(t_setfield_add, vm, ip, base, i, proto)
} }
// Past the hinted overwrite: a new key into a metatable-less table (a
// constructor filling a fresh table lands in the hinted slot), or one
// probe; with a metatable, only an existing field. Not cold: the
// constructor case is hot.
th! { #[inline(never)] fn t_setfield_add(vm, ip, base, i, proto) {
    let tv = treg!(base, ia(i));
    let vv = trk!(vm, ip, base, proto, ic(i));
    if !tv.is_table() || vv.is_nil() { tbail!(vm, ip, proto) }
    let t = tv.as_table().unwrap_unchecked().cast::<Table>();
    if (*t).gc.color == GcColor::Black && vv.maybe_gc() { tbail!(vm, ip, proto) }
    let Some((ks, h)) = tfield(vm, proto, ip, ib(i)) else { tbail!(vm, ip, proto) };
    if (*t).metatable.is_none() {
        if !(*t).hash.set_str_at_hint(ks, vv, h) { th_set_str(t, ks, vv, h); }
        tnext!(vm, ip, base, proto)
    }
    if th_replace_str(t, ks, vv, h) { tnext!(vm, ip, base, proto) }
    tbail!(vm, ip, proto)
} }

th! { fn t_self(vm, ip, base, i, proto) {
    let tv = treg!(base, ib(i));
    if tv.is_table()
        && let Some((ks, h)) = tfield(vm, proto, ip, ic(i))
        && let Some(v) = table_ref(tv).hash.get_str_at_hint(ks, h)
    {
        let a = ia(i);
        treg!(base, a + 1) = tv;
        treg!(base, a) = v;
        tnext!(vm, ip, base, proto)
    }
    tslow!(t_self_slow, vm, ip, base, i, proto)
} }
// The method cache past the receiver's hinted slot: the receiver's own
// field, else its metatable's __index table (hinted by the second slot).
// Nil when neither has it.
#[inline(never)]
fn th_method(k_index: Value, t: *const Table, ks: *mut u8, h: *const Cell<u32>) -> Value {
    // SAFETY: handlers pass a live table [live] and two field-cache slots; metatables are live.
    unsafe {
        let t = &*t;
        if let Some(v) = t.hash.get_str_hinted(ks, &*h) { return v; }
        let Some(mt) = t.metatable else { return Value::nil() };
        let idx = (*mt).raw_get(k_index);
        if !idx.is_table() { return Value::nil(); }
        let it = &*(idx.as_table().unwrap_unchecked() as *const Table);
        it.hash.get_str_hinted(ks, &*h.add(1)).unwrap_or(Value::nil())
    }
}
th! { #[cold] #[inline(never)] fn t_self_slow(vm, ip, base, i, proto) {
    let tv = treg!(base, ib(i));
    if !tv.is_table() { tbail!(vm, ip, proto) }
    let Some((ks, h)) = tfield(vm, proto, ip, ic(i)) else { tbail!(vm, ip, proto) };
    let t = tv.as_table().unwrap_unchecked() as *const Table;
    let v = th_method(vm.k_index, t, ks, h);
    if v.is_nil() { tbail!(vm, ip, proto) }
    let a = ia(i);
    treg!(base, a + 1) = tv;
    treg!(base, a) = v;
    tnext!(vm, ip, base, proto)
} }

th! { fn t_setlist(vm, ip, base, i, proto) {
    tcall_op!(vm, ip, proto, move |vm: &mut Vm| { vm.op_setlist(i); Ok(false) })
} }

th! { fn t_getglobal(vm, ip, base, i, proto) {
    let p = &*proto;
    if let Some(c) = p.global_cache.get(ibx(i))
        && let (owner, g, bits) = c.get()
        && bits != 0 && owner == vm.id && g == vm.globals_gen
    {
        treg!(base, ia(i)) = Value::from_raw(bits);
        tnext!(vm, ip, base, proto)
    }
    tslow!(t_getglobal_slow, vm, ip, base, i, proto)
} }
th! { #[cold] #[inline(never)] fn t_getglobal_slow(vm, ip, base, i, proto) {
    tcall_op!(vm, ip, proto, move |vm: &mut Vm| vm.op_getglobal(i).map(|()| false))
} }
th! { fn t_setglobal(vm, ip, base, i, proto) {
    tcall_op!(vm, ip, proto, move |vm: &mut Vm| vm.op_setglobal(i).map(|()| false))
} }

// Pushes a script frame for a call at absolute register `func` (callee
// window at func + 1); None when push_frame's slow cases apply (stack
// limit, register growth, varargs to collect, frame vector growth).
/// # Safety
/// `cp` must describe a live script callable and `func + 1 + nargs` lie
/// within `vm.regs`.
#[inline(always)]
unsafe fn tpush(vm: &mut Vm, cp: &CallableProto, func: usize, nargs: usize, nresults: u8) -> Option<*mut Value> {
    // SAFETY: this fn's contract; the register and frame capacity checks precede the writes.
    unsafe {
        let p = &*cp.proto;
        let params = p.params as usize;
        let nframes = vm.frames.len();
        let new_base = func + 1;
        if nframes >= MAX_FRAMES || new_base + p.max_regs as usize + 8 > vm.regs.len()
            || (p.is_vararg && nargs > params) || nframes == vm.frames.capacity()
        {
            return None;
        }
        let nb = vm.regs.as_mut_ptr().add(new_base);
        for r in nargs..params { *nb.add(r) = Value::nil(); }
        std::ptr::write(vm.frames.as_mut_ptr().add(nframes), Frame {
            proto: cp.proto, pc: 0, base: new_base, expected_results: nresults,
            upvals_ptr: cp.upvals_ptr, upvals_len: cp.upvals_len, varargs: Box::new([]),
            top: new_base, callable: Value::nil(), tail: false, fresh: false,
        });
        vm.frames.set_len(nframes + 1);
        Some(nb)
    }
}

th! { #[expect(clippy::cast_possible_truncation, reason = "operands decode from compiler-validated bytecode: counts fit in u8")] fn t_call(vm, ip, base, i, proto) {
    let a = ia(i);
    let Some(cp) = get_proto_callable(treg!(base, a)) else { tslow!(t_call_other, vm, ip, base, i, proto) };
    let b = ib(i);
    let func = base.offset_from(vm.regs.as_ptr()).cast_unsigned() + a;
    let nargs = if b != 0 { b - 1 } else { ttop_frame(vm).top.saturating_sub(func + 1) };
    let c = ic(i);
    let nresults = if c == 0 { 255 } else { (c - 1) as u8 };
    tsave_pc(vm, ip, proto);
    let Some(nb) = tpush(vm, &cp, func, nargs, nresults) else { tbail!(vm, ip, proto) };
    proto = cp.proto;
    ip = (*proto).code.as_ptr();
    base = nb;
    tck!(vm, ip, proto);
    tnext!(vm, ip, base, proto)
} }
th! { #[cold] #[inline(never)] fn t_call_other(vm, ip, base, i, proto) {
    tcall_op!(vm, ip, proto, move |vm: &mut Vm| vm.op_call_other(i).map(|()| false))
} }

// `return f(...)` into a script function when neither frame has varargs.
th! { fn t_tailcall(vm, ip, base, i, proto) {
    let a = ia(i);
    let fv = treg!(base, a);
    let Some(cp) = get_proto_callable(fv) else { tslow!(t_tailcall_other, vm, ip, base, i, proto) };
    let p = &*cp.proto;
    let b = ib(i);
    let bidx = base.offset_from(vm.regs.as_ptr()).cast_unsigned();
    let f = ttop_frame(vm);
    let nargs = if b != 0 { b - 1 } else { f.top.saturating_sub(bidx + a + 1) };
    if p.is_vararg || !f.varargs.is_empty() || bidx + (p.max_regs as usize).max(nargs) + 8 > vm.regs.len() {
        tslow!(t_tailcall_other, vm, ip, base, i, proto)
    }
    std::ptr::copy(base.add(a + 1), base, nargs);
    for r in nargs..p.params as usize { treg!(base, r) = Value::nil(); }
    f.proto = cp.proto;
    f.pc = 0;
    f.upvals_ptr = cp.upvals_ptr;
    f.upvals_len = cp.upvals_len;
    f.top = bidx;
    f.callable = fv;
    f.tail = true;
    proto = cp.proto;
    ip = p.code.as_ptr();
    tck!(vm, ip, proto);
    tnext!(vm, ip, base, proto)
} }
th! { #[cold] #[inline(never)] fn t_tailcall_other(vm, ip, base, i, proto) {
    tcall_op!(vm, ip, proto, move |vm: &mut Vm| vm.op_tailcall(i))
} }

// One frame back to a script caller with a fixed result count; anything
// else (multiple results to top, <close> marks, varargs to drop, the end
// of the run) goes to op_return_slow.
th! { fn t_return(vm, ip, base, i, proto) {
    let a = ia(i);
    let b = ib(i);
    let nframes = vm.frames.len();
    let f = ttop_frame(vm);
    let expected = f.expected_results;
    if b == 0 || ic(i) != 0 || nframes - 1 == vm.fresh_floor || expected == 255 || !f.varargs.is_empty()
        || f.base - 1 + expected as usize > vm.regs.len()
    {
        tslow!(t_return_slow, vm, ip, base, i, proto)
    }
    // Nothing in the frame needs dropping (no varargs, callable is a Value).
    vm.frames.set_len(nframes - 1);
    // Results move down to the callee slot (base - 1).
    let dst = base.sub(1);
    let fill = expected as usize;
    let n = (b - 1).min(fill);
    let src = base.add(a);
    for k in 0..n { *dst.add(k) = *src.add(k); }
    for k in n..fill { *dst.add(k) = Value::nil(); }
    let cf = ttop_frame(vm);
    proto = cf.proto;
    ip = (*proto).code.as_ptr().add(cf.pc);
    base = vm.regs.as_mut_ptr().add(cf.base);
    tck!(vm, ip, proto);
    tnext!(vm, ip, base, proto)
} }
th! { #[cold] #[inline(never)] fn t_return_slow(vm, ip, base, i, proto) {
    tcall_op!(vm, ip, proto, move |vm: &mut Vm| vm.op_return_slow(i))
} }

th! { fn t_forprep(vm, ip, base, i, proto) {
    let a = ia(i);
    let (iv, sv) = (treg!(base, a), treg!(base, a + 2));
    if iv.is_int() && sv.is_int() && tint(sv) != 0 && treg!(base, a + 1).is_number() {
        match for_prep_count(tint(iv), treg!(base, a + 1), tint(sv)) {
            ForPrep::Skip => {
                ip = ip.offset(isbx(i) as isize + 1);
                tnext!(vm, ip, base, proto)
            }
            ForPrep::Count(n) => {
                treg!(base, a + 1) = for_count_val(n);
                treg!(base, a + 3) = iv;
                tnext!(vm, ip, base, proto)
            }
            ForPrep::General => {}
        }
    }
    tslow!(t_forprep_slow, vm, ip, base, i, proto)
} }
th! { #[cold] #[inline(never)] fn t_forprep_slow(vm, ip, base, i, proto) {
    tcall_op!(vm, ip, proto, move |vm: &mut Vm| vm.op_forprep(i).map(|()| false))
} }
th! { fn t_forloop(vm, ip, base, i, proto) {
    let a = ia(i);
    let cv = treg!(base, a + 1);
    let left = cv.raw_bits().wrapping_sub(FOR_COUNT_BASE);
    if left <= FOR_COUNT_MAX {
        // Counted loop: ForPrep checked every index fits inline.
        if left != 0 {
            treg!(base, a + 1) = Value::from_raw(cv.raw_bits() - 1);
            let iv = Value::int_add_inline(treg!(base, a), treg!(base, a + 2));
            treg!(base, a) = iv;
            treg!(base, a + 3) = iv;
            ip = ip.offset(isbx(i) as isize);
            tck!(vm, ip, proto);
        }
        tnext!(vm, ip, base, proto)
    }
    tslow!(t_forloop_other, vm, ip, base, i, proto)
} }
th! { #[cold] #[inline(never)] fn t_forloop_other(vm, ip, base, i, proto) {
    let a = ia(i);
    let sv = treg!(base, a + 2);
    // The general integer loop (boxed counts or indices) bails.
    if !sv.is_float() { tbail!(vm, ip, proto) }
    // Float loop (ForPrep converted all three).
    let s = tflt(sv);
    let idx = tflt(treg!(base, a)) + s;
    let lim = tflt(treg!(base, a + 1));
    if if s > 0.0 { idx <= lim } else { lim <= idx } {
        let iv = Value::float(idx);
        treg!(base, a) = iv;
        treg!(base, a + 3) = iv;
        ip = ip.offset(isbx(i) as isize);
        tck!(vm, ip, proto);
    }
    tnext!(vm, ip, base, proto)
} }

// Generic for: a script iterator's frame goes at a + 5 so its results land
// on a + 4; natives and callable tables take op_tforcall.
th! { #[expect(clippy::cast_possible_truncation, reason = "operands decode from compiler-validated bytecode: counts fit in u8")] fn t_tforcall(vm, ip, base, i, proto) {
    let a = ia(i);
    let Some(cp) = get_proto_callable(treg!(base, a)) else { tslow!(t_tforcall_other, vm, ip, base, i, proto) };
    let func = base.offset_from(vm.regs.as_ptr()).cast_unsigned() + a;
    // tpush checks the callee window; a + 5 and a + 6 lie below it.
    tsave_pc(vm, ip, proto);
    let Some(nb) = tpush(vm, &cp, func + 4, 2, ic(i) as u8) else { tbail!(vm, ip, proto) };
    *nb = treg!(base, a + 1);
    *nb.add(1) = treg!(base, a + 2);
    proto = cp.proto;
    ip = (*proto).code.as_ptr();
    base = nb;
    tck!(vm, ip, proto);
    tnext!(vm, ip, base, proto)
} }
th! { #[cold] #[inline(never)] fn t_tforcall_other(vm, ip, base, i, proto) {
    tcall_op!(vm, ip, proto, move |vm: &mut Vm| vm.op_tforcall(i).map(|()| false))
} }
th! { fn t_tforloop(vm, ip, base, i, proto) {
    let a = ia(i);
    let v = treg!(base, a + 4);
    if !v.is_nil() {
        treg!(base, a + 2) = v;
        ip = ip.offset(isbx(i) as isize);
        tck!(vm, ip, proto);
    }
    tnext!(vm, ip, base, proto)
} }

#[inline(never)]
fn th_closure(vm: &mut Vm, i: u32) { vm.op_closure(i) }
th! { fn t_closure(vm, ip, base, i, proto) {
    // op_closure counts the checkpoint step itself.
    th_closure(vm, i);
    if vm.step_count > vm.gc.check_at { return tstop(vm, ip, proto, TH_CHECK); }
    tnext!(vm, ip, base, proto)
} }
th! { fn t_vararg(vm, ip, base, i, proto) {
    tcall_op!(vm, ip, proto, move |vm: &mut Vm| { vm.op_vararg(i); Ok(false) })
} }

/// # Safety
/// `vm` must have a frame (\[frame\], \[proto\]).
#[inline(always)]
unsafe fn tupval(vm: &mut Vm, b: usize) -> Value {
    // SAFETY: this fn's contract; `b` is checked against upvals_len.
    unsafe {
        let f = ttop_frame(vm);
        if b < f.upvals_len { *f.upvals_ptr.add(b) } else { Value::nil() }
    }
}
#[inline(never)]
fn th_barrier(vm: &mut Vm, v: Value) { vm.gc.barrier_val(v) }

th! { fn t_getupval(vm, ip, base, i, proto) {
    treg!(base, ia(i)) = tupval(vm, ib(i));
    tnext!(vm, ip, base, proto)
} }
th! { fn t_setupval(vm, ip, base, i, proto) {
    let f = ttop_frame(vm);
    let b = ib(i);
    if b < f.upvals_len {
        let v = treg!(base, ia(i));
        // The owning closure isn't reachable from here: any collectable
        // value takes the barrier (see the match loop).
        if v.maybe_gc() { tslow!(t_setupval_slow, vm, ip, base, i, proto) }
        *f.upvals_ptr.add(b) = v;
    }
    tnext!(vm, ip, base, proto)
} }
th! { #[cold] #[inline(never)] fn t_setupval_slow(vm, ip, base, i, proto) {
    let v = treg!(base, ia(i));
    th_barrier(vm, v);
    *ttop_frame(vm).upvals_ptr.add(ib(i)) = v;
    tnext!(vm, ip, base, proto)
} }

#[inline(never)]
fn th_new_cell(vm: &mut Vm, v: Value) -> Value {
    Value::cell(vm.gc.new_obj(UpCell { gc: crate::gc::GcHeader::new(crate::gc::GcKind::Cell), v }))
}
th! { fn t_newcell(vm, ip, base, i, proto) {
    let a = ia(i);
    treg!(base, a) = th_new_cell(vm, treg!(base, a));
    tck!(vm, ip, proto);
    tnext!(vm, ip, base, proto)
} }
th! { fn t_getcell(vm, ip, base, i, proto) {
    let c = treg!(base, ib(i));
    treg!(base, ia(i)) = match c.as_cell() { Some(p) => (*(p as *const UpCell)).v, None => c };
    tnext!(vm, ip, base, proto)
} }
th! { fn t_setcell(vm, ip, base, i, proto) {
    let v = treg!(base, ib(i));
    match treg!(base, ia(i)).as_cell() {
        Some(p) => {
            let c = &mut *p.cast::<UpCell>();
            if c.gc.color == GcColor::Black && v.maybe_gc() { tslow!(t_setcell_slow, vm, ip, base, i, proto) }
            c.v = v;
        }
        None => treg!(base, ia(i)) = v,
    }
    tnext!(vm, ip, base, proto)
} }
th! { #[cold] #[inline(never)] fn t_setcell_slow(vm, ip, base, i, proto) {
    let v = treg!(base, ib(i));
    th_barrier(vm, v);
    (*treg!(base, ia(i)).as_cell().unwrap_unchecked().cast::<UpCell>()).v = v;
    tnext!(vm, ip, base, proto)
} }
th! { fn t_getupvalcell(vm, ip, base, i, proto) {
    let c = tupval(vm, ib(i));
    treg!(base, ia(i)) = match c.as_cell() { Some(p) => (*(p as *const UpCell)).v, None => Value::nil() };
    tnext!(vm, ip, base, proto)
} }
th! { fn t_setupvalcell(vm, ip, base, i, proto) {
    if let Some(p) = tupval(vm, ib(i)).as_cell() {
        let c = &mut *p.cast::<UpCell>();
        let v = treg!(base, ia(i));
        if c.gc.color == GcColor::Black && v.maybe_gc() { tslow!(t_setupvalcell_slow, vm, ip, base, i, proto) }
        c.v = v;
    }
    tnext!(vm, ip, base, proto)
} }
th! { #[cold] #[inline(never)] fn t_setupvalcell_slow(vm, ip, base, i, proto) {
    let v = treg!(base, ia(i));
    th_barrier(vm, v);
    (*tupval(vm, ib(i)).as_cell().unwrap_unchecked().cast::<UpCell>()).v = v;
    tnext!(vm, ip, base, proto)
} }

#[inline(never)]
fn th_tbc(vm: &mut Vm, reg: usize, boxed: bool) { vm.tbc.push((reg, boxed)) }
th! { fn t_tbc(vm, ip, base, i, proto) {
    th_tbc(vm, base.offset_from(vm.regs.as_ptr()).cast_unsigned() + ia(i), ib(i) != 0);
    tnext!(vm, ip, base, proto)
} }
th! { fn t_tbcpop(vm, ip, base, i, proto) {
    vm.tbc.pop();
    tnext!(vm, ip, base, proto)
} }

// Indexed by opcode; bytes past Op::LAST never occur (the compiler emits
// valid opcodes only) and Pow always takes the match loop.
static THANDLERS: [Th; 256] = {
    let mut t = [t_bail as Th; 256];
    t[Op::LoadNil as usize] = t_loadnil;
    t[Op::LoadBool as usize] = t_loadbool;
    t[Op::LoadInt as usize] = t_loadint;
    t[Op::LoadK as usize] = t_loadk;
    t[Op::Move as usize] = t_move;
    t[Op::Add as usize] = t_add;
    t[Op::Sub as usize] = t_sub;
    t[Op::Mul as usize] = t_mul;
    t[Op::Div as usize] = t_div;
    t[Op::IDiv as usize] = t_idiv;
    t[Op::Mod as usize] = t_mod;
    t[Op::Unm as usize] = t_unm;
    t[Op::BAnd as usize] = t_band;
    t[Op::BOr as usize] = t_bor;
    t[Op::BXor as usize] = t_bxor;
    t[Op::Shl as usize] = t_shl;
    t[Op::Shr as usize] = t_shr;
    t[Op::BNot as usize] = t_bnot;
    t[Op::Concat as usize] = t_concat;
    t[Op::Len as usize] = t_len;
    t[Op::Not as usize] = t_not;
    t[Op::Eq as usize] = t_eq;
    t[Op::Lt as usize] = t_lt;
    t[Op::Le as usize] = t_le;
    t[Op::Test as usize] = t_test;
    t[Op::TestSet as usize] = t_testset;
    t[Op::Jmp as usize] = t_jmp;
    t[Op::NewTable as usize] = t_newtable;
    t[Op::GetTable as usize] = t_gettable;
    t[Op::SetTable as usize] = t_settable;
    t[Op::SetList as usize] = t_setlist;
    t[Op::GetGlobal as usize] = t_getglobal;
    t[Op::SetGlobal as usize] = t_setglobal;
    t[Op::Call as usize] = t_call;
    t[Op::Return as usize] = t_return;
    t[Op::ForPrep as usize] = t_forprep;
    t[Op::ForLoop as usize] = t_forloop;
    t[Op::TForCall as usize] = t_tforcall;
    t[Op::TForLoop as usize] = t_tforloop;
    t[Op::Closure as usize] = t_closure;
    t[Op::Vararg as usize] = t_vararg;
    t[Op::GetUpval as usize] = t_getupval;
    t[Op::SetUpval as usize] = t_setupval;
    t[Op::Tbc as usize] = t_tbc;
    t[Op::TbcPop as usize] = t_tbcpop;
    t[Op::AddI as usize] = t_addi;
    t[Op::SubI as usize] = t_subi;
    t[Op::LtI as usize] = t_lti;
    t[Op::LeI as usize] = t_lei;
    t[Op::GtI as usize] = t_gti;
    t[Op::GeI as usize] = t_gei;
    t[Op::EqI as usize] = t_eqi;
    t[Op::GetField as usize] = t_getfield;
    t[Op::SetField as usize] = t_setfield;
    t[Op::SelfOp as usize] = t_self;
    t[Op::Interp as usize] = t_interp;
    t[Op::TailCall as usize] = t_tailcall;
    t[Op::NewCell as usize] = t_newcell;
    t[Op::GetCell as usize] = t_getcell;
    t[Op::SetCell as usize] = t_setcell;
    t[Op::GetUpvalCell as usize] = t_getupvalcell;
    t[Op::SetUpvalCell as usize] = t_setupvalcell;
    t
};

impl Vm {
    // The handler chain runs until it bails, checkpoints, finishes or
    // errors; a bail or checkpoint runs one instruction through the match
    // loop and re-enters the chain.
    pub fn run_inner(&mut self) -> VmResult<()> {
        self.run_head()?;
        loop {
            // SAFETY: run_inner runs with a frame whose pc and base are current.
            let skip_head = match unsafe { th_reenter(self) } {
                TH_DONE => return Ok(()),
                TH_ERR => return Err(self.th_err.take().unwrap()),
                status => status == TH_BAIL,
            };
            if self.run_loop::<true>(skip_head)? { return Ok(()); }
        }
    }
}

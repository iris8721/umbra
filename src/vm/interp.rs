// The bytecode dispatch loop. Included into vm/mod.rs (see there), so this
// file shares that module's scope and imports.

impl Vm {
    #[inline(always)]
    pub(crate) fn resolve_const(&mut self, proto: &Proto, idx: usize) -> Value {
        // VM-independent constants (numbers, booleans, nil) were decoded by
        // the compiler; strings need this VM's interned pointer.
        if let Some(&bits) = proto.kvals.get(idx)
            && bits != crate::chunk::KVAL_UNRESOLVED { return Value::from_raw(bits); }
        // SAFETY: [code] constant operands index the proto's constant table.
        let c = unsafe { proto.consts.get_unchecked(idx) };
        if let Const::Str(sc) = c {
            let (owner, bits) = sc.cached();
            if bits != 0 && owner == self.id {
                return Value::from_raw(bits);
            }
            return self.intern_const_str(sc);
        }
        match c {
            Const::Nil       => Value::nil(),
            Const::Bool(b)   => Value::bool(*b),
            Const::Int(n)    => self.make_int(*n),
            Const::Float(f)  => Value::float(*f),
            Const::Str(_)    => unreachable!(),
        }
    }

    // First-touch path for a string constant; interned constants are rooted
    // for the VM's lifetime (const_strings): a borrowed Proto (exec) can
    // outlive a collection, and a collected-then-reused address would
    // resurrect the cache pointing at an unrelated string.
    #[cold]
    pub(crate) fn intern_const_str(&mut self, sc: &StrConst) -> Value {
        let v = self.intern(&sc.s);
        sc.set_cached(self.id, v.raw_bits());
        self.const_strings.push(v);
        v
    }

    #[cfg(not(umbra_threaded))]
    pub fn run_inner(&mut self) -> VmResult<()> {
        self.run_loop::<false>(false).map(|_| ())
    }

    // The checkpoint work at the top of the dispatch loop: GC step, memory
    // ceiling, instruction budget, pending finalizers.
    #[inline(always)]
    pub(crate) fn run_head(&mut self) -> VmResult<()> {
        // GC work runs here, before `frame` becomes a raw pointer into
        // self.frames: a step may finish a cycle and queue __gc
        // finalizers, which push frames of their own when drained.
        if self.gc.should_step() { self.gc_step(); }
        self.gc.check_at = if self.gc.should_step() { 0 }
            else if self.step_limit != 0 { self.step_limit }
            else { u64::MAX };

        // The hard ceiling can't wait for an incremental cycle to finish:
        // force a full collection, then error if it's still exceeded.
        // >= not >: at the ceiling the allocating instruction never gets
        // to run, so > would spin here instead of reporting.
        if self.gc.max_objects != 0 && self.gc.live_count() >= self.gc.max_objects {
            self.gc_collect();
            if self.gc.live_count() >= self.gc.max_objects {
                return Err(VmError::RuntimeError("memory limit exceeded".into()));
            }
        }

        if self.step_limit != 0 && self.step_count > self.step_limit {
            return Err(VmError::RuntimeError("instruction budget exceeded".into()));
        }

        self.run_pending_finalizers();
        Ok(())
    }

    // The match loop. ONE (threaded dispatch's fallback): run a single
    // instruction, plus the checkpoint work unless `skip_head`, then return
    // Ok(false) with frame.pc at the next one. Ok(true): a Return or a
    // native tail call ended the run.
    #[cfg_attr(umbra_threaded, inline(never))]
    #[expect(clippy::cast_possible_truncation, clippy::cast_possible_wrap, clippy::cast_sign_loss, reason = "operands decode from compiler-validated bytecode: counts fit in u8 and jumps stay in the code; string and table lengths fit in i64")]
    pub(crate) fn run_loop<const ONE: bool>(&mut self, skip_head: bool) -> VmResult<bool> {
        let mut stepped = false;
        'outer: loop {
            // Only the first entry may skip the checkpoint work: every
            // 'outer re-entry does it, exactly as in the plain loop.
            if !(ONE && skip_head && !stepped) { self.run_head()?; }
            if ONE && stepped { return Ok(false); }
            let frame = std::ptr::from_mut::<Frame>(self.frames.last_mut().unwrap());
            // SAFETY: [frame] re-derived by refresh! after anything that pushes or pops frames.
            let mut frame = unsafe { &mut *frame };
            // SAFETY: [proto] frames and callables point at live Protos.
            let mut proto = unsafe { &*frame.proto };
            // The pc lives in a local; it is stored to frame.pc at every
            // fetch (store-only, never reloaded) so error naming, tracebacks
            // and yields always see the current instruction, and before any
            // checkpoint re-enters 'outer.
            let mut pc = frame.pc;
            // Cached pointer to this frame's register window (regs + base):
            // self.regs only moves on resize, and every path that can resize
            // refreshes it before continuing. One pointer instead of a
            // base index plus the regs pointer keeps the dispatch loop's
            // live state small enough to stay in registers.
            // SAFETY: [code] push_frame sized regs to cover this frame's window.
            let mut rb = unsafe { self.regs.as_mut_ptr().add(frame.base) };

            // Register and constant indices come from the compiler's own
            // bytecode (register allocation is bounded by max_regs, which
            // push_frame sizes the window for), so indexing is unchecked —
            // the bounds checks were a measurable slice of dispatch cost.
            macro_rules! R {
                // SAFETY: [code] register operands are below max_regs, inside the frame's window.
                ($r:expr) => { *unsafe { &mut *rb.add($r) } }
            }
            macro_rules! RK {
                ($x:expr) => {
                    if is_rk($x) { self.resolve_const(proto, rk_idx($x)) }
                    // SAFETY: [code] register operands are below max_regs, inside the frame's window.
                    else { unsafe { *rb.add($x) } }
                }
            }
            // Re-derive the cached state from the (possibly new) top frame
            // after anything that can push/pop frames or move the registers.
            macro_rules! refresh {
                () => {
                    // SAFETY: [frame] freshly derived from the current top frame.
                    frame = unsafe { &mut *std::ptr::from_mut(self.frames.last_mut().unwrap()) };
                    pc = frame.pc;
                    // SAFETY: [proto] frames and callables point at live Protos.
                    proto = unsafe { &*frame.proto };
                    // SAFETY: [code] push_frame sized regs to cover this frame's window.
                    rb = unsafe { self.regs.as_mut_ptr().add(frame.base) };
                }
            }
            // Out-of-line result of a metamethod or other call that may
            // move the registers or swap frames: the destination index is
            // taken while `frame` is still valid, the store goes through
            // self.regs, and the loop re-enters 'outer to refresh.
            macro_rules! store_slow {
                ($dst:expr, $e:expr) => {{
                    let at = frame.base + $dst;
                    let res = $e;
                    self.regs[at] = res;
                    continue 'outer;
                }}
            }
            // GC/budget checkpoint. Only needed where a loop can spin
            // (backward jumps, calls, returns) or a GC object was just
            // created — checking every instruction was pure dispatch cost.
            // The host's step budget counts these checkpoints, not
            // individual instructions: every unbounded loop or recursion
            // passes through one, so a runaway script still stops.
            macro_rules! ck {
                () => {
                    self.step_count += 1;
                    if self.step_count > self.gc.check_at {
                        frame.pc = pc;
                        continue 'outer;
                    }
                }
            }
            macro_rules! arith_op {
                ($dst:expr, $b:expr, $c:expr, $int_op:expr, $float_op:expr, $mm_name:expr) => {{
                    let bv = RK!($b);
                    let cv = RK!($c);
                    if bv.is_int() && cv.is_int() {
                        let res = self.make_int($int_op(bv.as_int().unwrap(), cv.as_int().unwrap())?);
                        R!($dst) = res;
                    } else if bv.is_float() && cv.is_float() {
                        R!($dst) = Value::float($float_op(f64::from_bits(bv.raw_bits()), f64::from_bits(cv.raw_bits())));
                    } else {
                        // Mixed int/float, boxed ints, metamethods and
                        // errors: out of line, re-entering 'outer since a
                        // metamethod can move the registers.
                        store_slow!($dst, self.arith_slow(bv, cv, $int_op, $float_op, $mm_name, proto, pc - 1, $b, $c)?);
                    }
                }}
            }
            // Bitwise ops: integers (inline or boxed) take the fast path;
            // integral floats, metamethods and errors go out of line, and
            // since a metamethod can move the registers, that path stores
            // through self.regs and re-enters 'outer.
            macro_rules! bit_op {
                ($dst:expr, $bv:expr, $cv:expr, $rb:expr, $rc:expr, $op:expr, $mm_name:expr) => {{
                    let bv = $bv;
                    let cv = $cv;
                    if let (Some(x), Some(y)) = (bv.as_int(), cv.as_int()) {
                        let res = self.make_int($op(x, y));
                        R!($dst) = res;
                    } else {
                        store_slow!($dst, self.bitwise_slow(bv, cv, $op, $mm_name, proto, pc - 1, $rb, $rc)?);
                    }
                }}
            }
            // The compiler always emits a Jmp right after a conditional op;
            // consume it inline so a compare+branch costs one dispatch.
            // A backward target is a loop edge, so it checkpoints like a
            // real Jmp.
            macro_rules! fused_jmp {
                ($taken:expr) => {{
                    // SAFETY: [code] pc stays inside the code: every path ends in Return.
                    let j = unsafe { *proto.code.get_unchecked(pc) };
                    debug_assert!(iop(j) == Op::Jmp as u8);
                    pc += 1;
                    if $taken {
                        pc = (pc as i32 + isbx(j)) as usize;
                        if isbx(j) < 0 { ck!(); }
                    }
                }}
            }
            // Shared table-index body for GetTable/GetField/SelfOp: yields
            // the looked-up value. The metamethod path can swap frames, so
            // it refreshes the cached frame/proto/base/regs before yielding.
            macro_rules! get_table {
                ($dst:expr, $tv:expr, $kv:expr, $treg:expr) => {{
                    let tv = $tv;
                    let kv = $kv;
                    if tv.is_table() {
                        // SAFETY: `tv` is a table [live].
                        let t = unsafe { &*(tv.as_table().unwrap() as *const Table) };
                        let raw = t.raw_get(kv);
                        if !raw.is_nil() || t.metatable.is_none() {
                            R!($dst) = raw;
                        } else {
                            store_slow!($dst, self.index_miss(tv, kv)?);
                        }
                    } else {
                        store_slow!($dst, self.index_other(tv, kv, $treg)?);
                    }
                }}
            }
            macro_rules! set_table {
                ($tv:expr, $kv:expr, $vv:expr, $treg:expr) => {{
                    let tv = $tv;
                    let kv = $kv;
                    let vv = $vv;
                    if tv.is_table() {
                        // SAFETY: `tv` is a table [live]; no other reference to it is held [excl].
                        let t = unsafe { table_ref(tv) };
                        // Overwrite of an existing string-keyed field in a
                        // table with a metatable: one probe, no __newindex
                        // check (present keys skip it). Plain tables go
                        // straight to raw_set, itself a single probe.
                        let slot = if t.metatable.is_some() && kv.is_string() && !vv.is_nil() {
                            t.hash.get_mut(&TableKey::Str(kv.as_string().unwrap()))
                        } else { None };
                        if let Some(slot) = slot {
                            if t.gc.color == GcColor::Black && vv.maybe_gc() {
                                t.raw_set(kv, vv, &mut self.gc);
                            } else {
                                *slot = vv;
                            }
                        } else if t.metatable.is_none() || !t.raw_get(kv).is_nil() {
                            if !t.try_set(kv, vv, &mut self.gc) { return Err(bad_key_err(kv)); }
                        } else {
                            self.table_newindex_chain(tv, kv, vv)?;
                            self.step_count += 1;
                            continue 'outer;
                        }
                    } else {
                        self.newindex_other(tv, kv, vv, $treg)?;
                        continue 'outer;
                    }
                }}
            }

            // Every compiled Proto ends in Return, so the loop exits through
            // the Return arm — no per-instruction pc bounds check needed.
            loop {
                if ONE {
                    if stepped { frame.pc = pc; return Ok(false); }
                    stepped = true;
                }
                // SAFETY: [code] pc stays inside the code: every path ends in Return.
                let instr = unsafe { *proto.code.get_unchecked(pc) };
                pc += 1; frame.pc = pc;
                let a   = move || ia(instr);
                let b   = move || ib(instr);
                let c   = move || ic(instr);
                let bx  = move || ibx(instr);
                let sbx = move || isbx(instr);

                // Op is #[repr(u8)] with contiguous variants 0..=Op::LAST and the
                // compiler only emits valid opcodes, so decode unchecked.
                debug_assert!(iop(instr) <= Op::LAST as u8);
                // SAFETY: [code] Op is #[repr(u8)] with contiguous variants and the compiler emits only valid opcodes.
                match unsafe { std::mem::transmute::<u8, Op>(iop(instr)) } {
                    Op::LoadNil  => R!(a()) = Value::nil(),
                    Op::LoadBool => {
                        R!(a()) = Value::bool(b() != 0);
                        if c() != 0 { pc += 1; }
                    }
                    Op::LoadInt  => R!(a()) = Value::int(i64::from(sbx())),
                    Op::LoadK    => {
                        let v = self.resolve_const(proto, bx());
                        // SAFETY: [code] register operands are below max_regs, inside the frame's window.
                        unsafe { *rb.add(a()) = v; }
                    }
                    Op::Move     => R!(a()) = R!(b()),

                    Op::Add  => arith_op!(a(), b(), c(), |x: i64, y: i64| -> VmResult<i64> { Ok(x.wrapping_add(y)) }, |x: f64, y: f64| x + y, "__add"),
                    Op::Sub  => arith_op!(a(), b(), c(), |x: i64, y: i64| -> VmResult<i64> { Ok(x.wrapping_sub(y)) }, |x: f64, y: f64| x - y, "__sub"),
                    // Immediate arith: C is a signed literal, not an RK
                    // operand — the int fast path skips the const resolve.
                    // The metamethod/error path behaves exactly like the
                    // generic op with the literal as the second operand.
                    Op::AddI => {
                        let bv = R!(b());
                        let k = ici(instr);
                        if bv.is_int_like() {
                            let res = self.make_int(bv.as_int().unwrap().wrapping_add(k));
                            R!(a()) = res;
                        } else if bv.is_float() {
                            R!(a()) = Value::float(bv.as_float().unwrap() + k as f64);
                        } else {
                            store_slow!(a(), self.arith_mm(bv, Value::int(k), "__add", proto, pc - 1, b(), usize::MAX)?);
                        }
                    }
                    Op::SubI => {
                        let bv = R!(b());
                        let k = ici(instr);
                        if bv.is_int_like() {
                            let res = self.make_int(bv.as_int().unwrap().wrapping_sub(k));
                            R!(a()) = res;
                        } else if bv.is_float() {
                            R!(a()) = Value::float(bv.as_float().unwrap() - k as f64);
                        } else {
                            store_slow!(a(), self.arith_mm(bv, Value::int(k), "__sub", proto, pc - 1, b(), usize::MAX)?);
                        }
                    }
                    Op::Mul  => arith_op!(a(), b(), c(), |x: i64, y: i64| -> VmResult<i64> { Ok(x.wrapping_mul(y)) }, |x: f64, y: f64| x * y, "__mul"),
                    Op::Div  => {
                        let bv = RK!(b()); let cv = RK!(c());
                        if bv.is_number() && cv.is_number() {
                            R!(a()) = Value::float(bv.to_float().unwrap() / cv.to_float().unwrap());
                        } else {
                            store_slow!(a(), self.arith_mm(bv, cv, "__div", proto, pc - 1, b(), c())?);
                        }
                    }
                    Op::IDiv => arith_op!(a(), b(), c(),
                        |x: i64, y: i64| -> VmResult<i64> {
                            if y == 0 { Err(VmError::RuntimeError("attempt to perform 'n//0'".into())) } else { Ok(lua_idiv(x, y)) }
                        },
                        |x: f64, y: f64| (x / y).floor(), "__idiv"),
                    Op::Mod  => arith_op!(a(), b(), c(),
                        |x: i64, y: i64| -> VmResult<i64> {
                            if y == 0 { Err(VmError::RuntimeError("attempt to perform 'n%0'".into())) } else { Ok(lua_mod(x, y)) }
                        },
                        |x: f64, y: f64| lua_fmod(x, y), "__mod"),
                    Op::Pow  => {
                        let bv = RK!(b()); let cv = RK!(c());
                        if bv.is_number() && cv.is_number() {
                            R!(a()) = Value::float(bv.to_float().unwrap().powf(cv.to_float().unwrap()));
                        } else {
                            store_slow!(a(), self.arith_mm(bv, cv, "__pow", proto, pc - 1, b(), c())?);
                        }
                    }
                    Op::Unm => {
                        let v = R!(b());
                        if v.is_int_like() {
                            let n = self.make_int(v.as_int().unwrap().wrapping_neg());
                            R!(a()) = n;
                        } else if v.is_float() {
                            R!(a()) = Value::float(-v.as_float().unwrap());
                        } else {
                            store_slow!(a(), self.arith_mm(v, v, "__unm", proto, pc - 1, b(), b())?);
                        }
                    }
                    Op::BAnd => bit_op!(a(), RK!(b()), RK!(c()), b(), c(), |x: i64, y: i64| x & y, "__band"),
                    Op::BOr  => bit_op!(a(), RK!(b()), RK!(c()), b(), c(), |x: i64, y: i64| x | y, "__bor"),
                    Op::BXor => bit_op!(a(), RK!(b()), RK!(c()), b(), c(), |x: i64, y: i64| x ^ y, "__bxor"),
                    Op::Shl  => bit_op!(a(), RK!(b()), RK!(c()), b(), c(), |x: i64, y: i64| lua_shl(x, y), "__shl"),
                    Op::Shr  => bit_op!(a(), RK!(b()), RK!(c()), b(), c(), |x: i64, y: i64| lua_shl(x, y.wrapping_neg()), "__shr"),
                    // Unary: the metamethod gets the operand twice, like Lua.
                    Op::BNot => {
                        let v = R!(b());
                        bit_op!(a(), v, v, b(), usize::MAX, |x: i64, _y: i64| !x, "__bnot")
                    }
                    Op::Not  => R!(a()) = Value::bool(!R!(b()).is_truthy()),
                    Op::Len  => {
                        let v = R!(b());
                        if v.is_string() {
                            // SAFETY: `v` is a string [live].
                            let s = unsafe { string_ref(v) };
                            R!(a()) = Value::int(s.len() as i64);
                        // SAFETY: `v` is a table [live]; no other reference to it is held [excl].
                        } else if v.is_table() && unsafe { table_ref(v) }.metatable.is_none() {
                            // SAFETY: `v` is a table [live]; no other reference to it is held [excl].
                            R!(a()) = Value::int(unsafe { table_ref(v) }.length());
                        } else {
                            self.op_len(instr)?;
                            continue 'outer;
                        }
                    }
                    Op::Concat => {
                        self.op_concat(instr)?;
                        continue 'outer;
                    }
                    // String interpolation: R[A] = tostring(R[B]) .. ... ..
                    // tostring(R[C]), Lua tostring semantics per operand
                    // (strings as-is, numbers formatted, __tostring honored,
                    // none/booleans by name), built in one buffer.
                    Op::Interp => {
                        let base = frame.base;
                        store_slow!(a(), self.interp_concat(base + b(), base + c())?);
                    }

                    Op::Eq => {
                        let bv = RK!(b()); let cv = RK!(c());
                        // Equal bits mean equal values, except NaN (one
                        // canonical pattern, never equal to itself).
                        let eq = if bv.raw_bits() == cv.raw_bits() {
                            !bv.is_nan()
                        } else if bv.is_int() && cv.is_int() {
                            false
                        } else {
                            let eq = self.values_eq_mm(bv, cv)?;
                            refresh!();
                            eq
                        };
                        fused_jmp!(eq == (a() != 0));
                    }

                    Op::Lt => {
                        let bv = RK!(b()); let cv = RK!(c());
                        // Numbers compare inline (floats can never be NaN here —
                        // Value::float maps NaN to nil); only non-numbers take
                        // the metamethod path, which may swap frames.
                        let lt = if bv.is_int() && cv.is_int() {
                            bv.as_int().unwrap() < cv.as_int().unwrap()
                        } else if bv.is_float() && cv.is_float() {
                            f64::from_bits(bv.raw_bits()) < f64::from_bits(cv.raw_bits())
                        } else if bv.is_number() && cv.is_number() {
                            value_lt(bv, cv)?
                        } else {
                            let lt = self.value_lt_mm(bv, cv)
                                .map_err(|e| name_order_err(e, proto, pc - 1, bv, cv, b(), c()))?;
                            refresh!();
                            lt
                        };
                        fused_jmp!(lt == (a() != 0));
                    }
                    Op::Le => {
                        let bv = RK!(b()); let cv = RK!(c());
                        let le = if bv.is_int() && cv.is_int() {
                            bv.as_int().unwrap() <= cv.as_int().unwrap()
                        } else if bv.is_float() && cv.is_float() {
                            f64::from_bits(bv.raw_bits()) <= f64::from_bits(cv.raw_bits())
                        } else if bv.is_number() && cv.is_number() {
                            value_le(bv, cv)?
                        } else {
                            let le = self.value_le_mm(bv, cv)
                                .map_err(|e| name_order_err(e, proto, pc - 1, bv, cv, b(), c()))?;
                            refresh!();
                            le
                        };
                        fused_jmp!(le == (a() != 0));
                    }

                    // Immediate compares: R[B] against a signed literal (C).
                    // GtI/GeI evaluate `imm < R[B]` / `imm <= R[B]` — the
                    // compiler already swapped the source operands, so the
                    // metamethod path sees the same argument order the
                    // generic Lt/Le would.
                    Op::LtI => {
                        let bv = R!(b());
                        let k = ici(instr);
                        let lt = if bv.is_int() {
                            bv.as_int().unwrap() < k
                        } else if bv.is_number() {
                            value_lt(bv, Value::int(k))?
                        } else {
                            let lt = self.value_lt_mm(bv, Value::int(k))
                                .map_err(|e| name_order_err(e, proto, pc - 1, bv, Value::int(k), b(), usize::MAX))?;
                            refresh!();
                            lt
                        };
                        fused_jmp!(lt == (a() != 0));
                    }
                    Op::LeI => {
                        let bv = R!(b());
                        let k = ici(instr);
                        let le = if bv.is_int() {
                            bv.as_int().unwrap() <= k
                        } else if bv.is_number() {
                            value_le(bv, Value::int(k))?
                        } else {
                            let le = self.value_le_mm(bv, Value::int(k))
                                .map_err(|e| name_order_err(e, proto, pc - 1, bv, Value::int(k), b(), usize::MAX))?;
                            refresh!();
                            le
                        };
                        fused_jmp!(le == (a() != 0));
                    }
                    Op::GtI => {
                        let bv = R!(b());
                        let k = ici(instr);
                        let gt = if bv.is_int() {
                            k < bv.as_int().unwrap()
                        } else if bv.is_number() {
                            value_lt(Value::int(k), bv)?
                        } else {
                            let gt = self.value_lt_mm(Value::int(k), bv)
                                .map_err(|e| name_order_err(e, proto, pc - 1, Value::int(k), bv, usize::MAX, b()))?;
                            refresh!();
                            gt
                        };
                        fused_jmp!(gt == (a() != 0));
                    }
                    Op::GeI => {
                        let bv = R!(b());
                        let k = ici(instr);
                        let ge = if bv.is_int() {
                            k <= bv.as_int().unwrap()
                        } else if bv.is_number() {
                            value_le(Value::int(k), bv)?
                        } else {
                            let ge = self.value_le_mm(Value::int(k), bv)
                                .map_err(|e| name_order_err(e, proto, pc - 1, Value::int(k), bv, usize::MAX, b()))?;
                            refresh!();
                            ge
                        };
                        fused_jmp!(ge == (a() != 0));
                    }
                    Op::EqI => {
                        let bv = R!(b());
                        let k = ici(instr);
                        // An integer literal never takes __eq (both sides
                        // must be tables or userdata); inline ints are
                        // canonical, so only a float can equal it with
                        // different bits.
                        let eq = bv.raw_bits() == Value::int(k).raw_bits()
                            || (bv.is_float() && f64::from_bits(bv.raw_bits()) == k as f64);
                        fused_jmp!(eq == (a() != 0));
                    }

                    Op::Test => {
                        fused_jmp!(R!(a()).is_truthy() == (c() != 0));
                    }
                    Op::TestSet => {
                        let bv = R!(b());
                        let taken = bv.is_truthy() == (c() != 0);
                        if taken { R!(a()) = bv; }
                        fused_jmp!(taken);
                    }
                    Op::Jmp => {
                        pc = (pc as i32 + sbx()) as usize;
                        if sbx() < 0 { ck!(); }
                    }

                    Op::NewTable => {
                        let ptr = self.gc.new_table_sized(b(), c());
                        // SAFETY: [code] register operands are below max_regs, inside the frame's window.
                        unsafe { *rb.add(a()) = Value::table(ptr); }
                        ck!();
                    }
                    Op::GetTable => {
                        get_table!(a(), R!(b()), RK!(c()), b());
                    }
                    Op::SetTable => {
                        set_table!(R!(a()), RK!(b()), RK!(c()), a());
                    }
                    Op::GetField => {
                        let kv = self.resolve_const(proto, c());
                        let tv = R!(b());
                        if tv.is_table()
                            && let Some(h) = proto.field_cache.get(2 * (pc - 1)) {
                                // SAFETY: `tv` is a table [live].
                                let t = unsafe { &*(tv.as_table().unwrap() as *const Table) };
                                if let Some(v) = t.hash.get_str_hinted(kv.as_string().unwrap(), h) {
                                    R!(a()) = v;
                                    continue;
                                }
                            }
                        get_table!(a(), tv, kv, b());
                    }
                    Op::SetField => {
                        let kv = self.resolve_const(proto, b());
                        let tv = R!(a());
                        let vv = RK!(c());
                        if tv.is_table() && !vv.is_nil()
                            && let Some(h) = proto.field_cache.get(2 * (pc - 1)) {
                                // SAFETY: `tv` is a table [live]; no other reference to it is held [excl].
                                let t = unsafe { table_ref(tv) };
                                if t.gc.color != GcColor::Black || !vv.maybe_gc() {
                                    let ks = kv.as_string().unwrap();
                                    // No metatable: store or add the key with
                                    // one probe (constant keys are rooted, so
                                    // only the value ever needs a barrier).
                                    if t.metatable.is_none() {
                                        t.hash.set_str_hinted(ks, vv, h);
                                        continue;
                                    }
                                    if let Some(slot) = t.hash.get_str_hinted_mut(ks, h) {
                                        *slot = vv;
                                        continue;
                                    }
                                }
                            }
                        set_table!(tv, kv, vv, a());
                    }
                    Op::SelfOp => {
                        let tv = R!(b());
                        let kv = self.resolve_const(proto, c());
                        R!(a() + 1) = tv;
                        // Method cache: a hinted hit in the receiver, else a
                        // hinted hit in its metatable's __index table.
                        if tv.is_table()
                            && let Some(h) = proto.field_cache.get(2 * (pc - 1)) {
                                // SAFETY: `tv` is a table [live].
                                let t = unsafe { &*(tv.as_table().unwrap() as *const Table) };
                                let ks = kv.as_string().unwrap();
                                if let Some(v) = t.hash.get_str_hinted(ks, h) {
                                    R!(a()) = v;
                                    continue;
                                }
                                if let Some(mt) = t.metatable {
                                    // SAFETY: [live] a table's metatable is a live table.
                                    let idx = unsafe { (*mt).raw_get(self.k_index) };
                                    if idx.is_table() {
                                        // SAFETY: `idx` is a table [live].
                                        let it = unsafe { &*(idx.as_table().unwrap() as *const Table) };
                                        // SAFETY: [code] field instructions own two field-cache slots at 2*pc.
                                        let h2 = unsafe { proto.field_cache.get_unchecked(2 * (pc - 1) + 1) };
                                        if let Some(v) = it.hash.get_str_hinted(ks, h2) {
                                            R!(a()) = v;
                                            continue;
                                        }
                                    }
                                }
                            }
                        get_table!(a(), tv, kv, b());
                    }
                    Op::SetList => {
                        self.op_setlist(instr);
                        continue 'outer;
                    }

                    Op::GetGlobal => {
                        let bi = bx();
                        let cached = proto.global_cache.get(bi).map(Cell::get);
                        if let Some((owner, g, bits)) = cached
                            && bits != 0 && owner == self.id
                                && g == self.globals_gen
                            {
                                // SAFETY: [code] register operands are below max_regs, inside the frame's window.
                                unsafe { *rb.add(a()) = Value::from_raw(bits); }
                                continue;
                            }
                        self.op_getglobal(instr)?;
                        continue 'outer;
                    }
                    Op::SetGlobal => {
                        self.op_setglobal(instr)?;
                        continue 'outer;
                    }

                    Op::Call => {
                        let fn_val = R!(a());
                        let base = frame.base;
                        let nargs = if b() == 0 { frame.top.saturating_sub(base + a() + 1) } else { b() - 1 };
                        let nresults = if c() == 0 { 255 } else { (c() - 1) as u8 };

                        // Proto-callables (script functions/closures) are the
                        // common case; cfn and __call checks come after.
                        if let Some(cp) = get_proto_callable(fn_val) {
                            self.push_frame(cp.proto, cp.upvals_ptr, cp.upvals_len, base + a() + 1, nargs, nresults)?;
                            // Refresh in place instead of re-entering 'outer;
                            // the checkpoint below covers the GC/budget check.
                            refresh!();
                            ck!();
                            continue;
                        } else {
                            self.op_call_other(instr)?;
                            continue 'outer;
                        }
                    }

                    Op::TailCall => {
                        if self.op_tailcall(instr)? { return Ok(true); }
                        continue 'outer;
                    }

                    Op::Return => {
                        // <close> marks to run, or the end of this run:
                        // out of line.
                        if c() != 0 || self.frames.len() - 1 == self.fresh_floor {
                            if self.op_return_slow(instr)? { return Ok(true); }
                            continue 'outer;
                        }
                        let base = frame.base;
                        let nv = if b() == 0 { frame.top.saturating_sub(base + a()) } else { b() - 1 };
                        let expected = frame.expected_results;
                        self.frames.pop();
                        // The frame was pushed at (call site A) + 1, so results land
                        // back on the calling instruction's A register. Source and
                        // destination overlap (dst < src), so move in place.
                        self.place_results_from(base - 1, base + a(), nv, expected);
                        refresh!();
                        ck!();
                        continue;
                    }

                    Op::ForPrep => {
                        // Integer loop (inline-int start and step, numeric
                        // limit): precompute the iteration count like Lua
                        // 5.4's forprep. R[A+1] then holds the remaining
                        // count (for_count_val) and R[A] the current index;
                        // the body is entered directly with R[A+3] = start,
                        // or skipped past the ForLoop when the range is empty.
                        let (iv, sv) = (R!(a()), R!(a() + 2));
                        if iv.is_int() && sv.is_int() && sv.as_int() != Some(0) && R!(a() + 1).is_number() {
                            match for_prep_count(iv.as_int().unwrap(), R!(a() + 1), sv.as_int().unwrap()) {
                                ForPrep::Skip => { pc = (pc as i32 + sbx()) as usize + 1; continue; }
                                ForPrep::Count(n) => {
                                    R!(a() + 1) = for_count_val(n);
                                    R!(a() + 3) = iv;
                                    continue;
                                }
                                ForPrep::General => {}
                            }
                        }
                        self.op_forprep(instr)?;
                        continue 'outer;
                    }
                    Op::ForLoop => {
                        let cv = R!(a() + 1);
                        let left = cv.raw_bits().wrapping_sub(FOR_COUNT_BASE);
                        if left <= FOR_COUNT_MAX {
                            // Counted loop: one compare, one decrement.
                            if left != 0 {
                                R!(a() + 1) = Value::from_raw(cv.raw_bits() - 1);
                                // ForPrep only counts loops whose every index
                                // fits inline, so the 48-bit payload add
                                // can't overflow.
                                let iv = Value::int_add_inline(R!(a()), R!(a() + 2));
                                R!(a()) = iv;
                                R!(a() + 3) = iv;
                                pc = (pc as i32 + sbx()) as usize;
                                ck!();
                            }
                            continue;
                        }
                        let sv = R!(a() + 2);
                        if sv.is_int_like() {
                            // General integer loop: count down, wrapping
                            // index add (the count keeps it in range).
                            let n = R!(a() + 1).as_int().unwrap().cast_unsigned();
                            if n != 0 {
                                let cnt = self.make_int((n - 1).cast_signed());
                                let iv = self.make_int(R!(a()).as_int().unwrap().wrapping_add(sv.as_int().unwrap()));
                                R!(a() + 1) = cnt;
                                R!(a()) = iv;
                                R!(a() + 3) = iv;
                                pc = (pc as i32 + sbx()) as usize;
                                ck!();
                            }
                            continue;
                        }
                        // Float loop (ForPrep converted all three).
                        let idx = R!(a()).as_float().unwrap() + sv.as_float().unwrap();
                        let lim = R!(a() + 1).as_float().unwrap();
                        if if sv.as_float().unwrap() > 0.0 { idx <= lim } else { lim <= idx } {
                            let iv = Value::float(idx);
                            R!(a()) = iv;
                            R!(a() + 3) = iv;
                            pc = (pc as i32 + sbx()) as usize;
                            ck!();
                        }
                    }

                    Op::TForCall => {
                        self.op_tforcall(instr)?;
                        continue 'outer;
                    }
                    Op::TForLoop => {
                        if !R!(a() + 4).is_nil() {
                            R!(a() + 2) = R!(a() + 4);
                            pc = (pc as i32 + sbx()) as usize;
                            ck!();
                        }
                    }

                    Op::Closure => {
                        self.op_closure(instr);
                        continue 'outer;
                    }
                    Op::GetUpval => {
                        let v = if b() < frame.upvals_len {
                            // SAFETY: [proto] [code] upvalue operands are below the closure's upvals_len.
                            unsafe { *frame.upvals_ptr.add(b()) }
                        } else {
                            Value::nil()
                        };
                        R!(a()) = v;
                    }
                    Op::SetUpval => {
                        if b() < frame.upvals_len {
                            let v = R!(a());
                            // Write barrier: the owning closure may already be
                            // black this cycle. upvals_ptr borrows the closure's
                            // Vec, so the owner isn't reachable from here —
                            // mark the value unconditionally when a cycle is
                            // live (over-marking only costs retention).
                            if v.maybe_gc() { self.gc.barrier_val(v); }
                            // SAFETY: [proto] [code] upvalue operands are below the closure's upvals_len.
                            unsafe { *frame.upvals_ptr.add(b()) = v; }
                        }
                    }

                    Op::Vararg => {
                        self.op_vararg(instr);
                        continue 'outer;
                    }

                    // A captured local's register holds its cell from the
                    // declaration on (NewCell); a register that somehow
                    // doesn't is read and written as a plain value rather
                    // than dereferenced. Upvalue slots are bounds-checked
                    // like GetUpval's.
                    Op::NewCell => {
                        let v = R!(a());
                        let ptr = self.gc.new_obj(UpCell { gc: crate::gc::GcHeader::new(crate::gc::GcKind::Cell), v });
                        R!(a()) = Value::cell(ptr);
                        ck!();
                    }
                    Op::GetCell => {
                        let c = R!(b());
                        R!(a()) = match c.as_cell() {
                            // SAFETY: a cell value points at a live UpCell [live].
                            Some(p) => unsafe { (*(p as *const UpCell)).v },
                            None => c,
                        };
                    }
                    Op::SetCell => {
                        let v = R!(b());
                        match R!(a()).as_cell() {
                            Some(p) => {
                                // SAFETY: a cell value points at a live UpCell [live]; no other reference to it is held.
                                let c = unsafe { &mut *p.cast::<UpCell>() };
                                if c.gc.color == GcColor::Black && v.maybe_gc() { self.gc.barrier_val(v); }
                                c.v = v;
                            }
                            None => R!(a()) = v,
                        }
                    }
                    Op::GetUpvalCell => {
                        // SAFETY: [proto] [code] upvalue operands are below the closure's upvals_len.
                        let c = if b() < frame.upvals_len { unsafe { *frame.upvals_ptr.add(b()) } } else { Value::nil() };
                        R!(a()) = match c.as_cell() {
                            // SAFETY: a cell value points at a live UpCell [live].
                            Some(p) => unsafe { (*(p as *const UpCell)).v },
                            None => Value::nil(),
                        };
                    }
                    Op::SetUpvalCell => {
                        // SAFETY: [proto] [code] upvalue operands are below the closure's upvals_len.
                        let c = if b() < frame.upvals_len { unsafe { *frame.upvals_ptr.add(b()) } } else { Value::nil() };
                        if let Some(p) = c.as_cell() {
                            // SAFETY: a cell value points at a live UpCell [live]; no other reference to it is held.
                            let c = unsafe { &mut *p.cast::<UpCell>() };
                            let v = R!(a());
                            if c.gc.color == GcColor::Black && v.maybe_gc() { self.gc.barrier_val(v); }
                            c.v = v;
                        }
                    }
                    Op::Tbc    => self.tbc.push((frame.base + a(), b() != 0)),
                    Op::TbcPop => { self.tbc.pop(); }
                }
            }
        }
    }

    // Writes a call's results at `at`, nil-padding to `expected` (255 = keep
    // them all and record the new top for a following b=0 Call/Return).
    pub(crate) fn place_results(&mut self, at: usize, results: Vec<Value>, expected: u8) {
        let nr = results.len();
        let fill = if expected == 255 { nr } else { expected as usize };
        if at + fill > self.regs.len() { self.regs.resize(at + fill + 64, Value::nil()); }
        for (i, v) in results.into_iter().take(fill).enumerate() { self.regs[at + i] = v; }
        for i in nr..fill { self.regs[at + i] = Value::nil(); }
        if expected == 255
            && let Some(f) = self.frames.last_mut() { f.top = at + nr; }
    }

    // Same contract as place_results, but the results already sit in the
    // register window at `src..src+nr` (a returning frame's values), so they
    // move in place instead of round-tripping through a Vec.
    #[inline(always)]
    pub(crate) fn place_results_from(&mut self, at: usize, src: usize, nr: usize, expected: u8) {
        let fill = if expected == 255 { nr } else { expected as usize };
        if at + fill > self.regs.len() { self.regs.resize(at + fill + 64, Value::nil()); }
        let n = nr.min(fill);
        // dst < src always (results land one slot below the callee's base),
        // so a forward copy is safe; a plain loop beats memmove's call
        // overhead for the 0-2 results most returns carry.
        if src != at {
            for i in 0..n { self.regs[at + i] = self.regs[src + i]; }
        }
        for i in n..fill { self.regs[at + i] = Value::nil(); }
        if expected == 255
            && let Some(f) = self.frames.last_mut() { f.top = at + nr; }
    }
}

// Out-of-line instruction bodies: everything but the fast paths. The
// dispatch loop calls these and re-enters 'outer, which re-derives its
// cached frame state, so none of that state is live across the call —
// the smaller the loop's own code, the more of its state LLVM keeps in
// registers. Each reads the executing frame from self.frames (frame.pc is
// already past the instruction).
impl Vm {
    #[inline(always)]
    fn top_frame(&mut self) -> &'static mut Frame {
        // SAFETY: [frame] callers re-derive the frame after pushing or popping frames.
        unsafe { &mut *std::ptr::from_mut::<Frame>(self.frames.last_mut().unwrap()) }
    }

    // `#` on anything but a string or a metatable-less table.
    #[inline(never)]
    #[expect(clippy::cast_possible_wrap, reason = "lengths and positions are bounded by MAX_ALLOC_LEN, so they fit in i64")]
    fn op_len(&mut self, instr: u32) -> VmResult<()> {
        let frame = self.top_frame();
        // SAFETY: [proto] frames and callables point at live Protos.
        let (base, proto, pc) = (frame.base, unsafe { &*frame.proto }, frame.pc);
        let v = self.regs[base + ib(instr)];
        let res = if v.is_string() {
            // SAFETY: `v` is a string [live].
            Value::int(unsafe { string_ref(v) }.len() as i64)
        } else if v.is_bytes() {
            // SAFETY: `v` is a bytes value [live].
            Value::int(unsafe { (*(v.as_bytes_ptr().unwrap() as *const RtBytes)).len } as i64)
        } else if v.is_table() {
            // SAFETY: `v` is a table [live].
            let t = unsafe { &*(v.as_table().unwrap() as *const Table) };
            let mm = match t.metatable {
                Some(mt) => {
                    let key = self.intern("__len");
                    // SAFETY: [live] a table's metatable is a live table.
                    unsafe { (*mt).raw_get(key) }
                }
                None => Value::nil(),
            };
            if mm.is_nil() {
                Value::int(t.length())
            } else {
                self.call_value_isolated(mm, &[v])?.into_iter().next().unwrap_or(Value::nil())
            }
        } else {
            return Err(VmError::RuntimeError(format!("attempt to get length of a {} value{}",
                v.type_name(), varinfo(proto, pc - 1, ib(instr)))));
        };
        self.regs[base + ia(instr)] = res;
        Ok(())
    }

    #[inline(never)]
    fn op_concat(&mut self, instr: u32) -> VmResult<()> {
        let frame = self.top_frame();
        // SAFETY: [proto] frames and callables point at live Protos.
        let (base, proto, pc) = (frame.base, unsafe { &*frame.proto }, frame.pc);
        // Snapshot the operand registers: concat_two can run a __concat
        // metamethod that reallocates self.regs.
        let (lo, hi) = (ib(instr), ic(instr));
        let mut vals: Vec<Value> = self.regs[base + lo..=base + hi].to_vec();
        let mut acc = vals.pop().unwrap_or(Value::nil());
        // Rightmost operand's register, for error naming.
        let mut acc_reg = hi;
        for (k, &left) in vals.iter().enumerate().rev() {
            match self.concat_two(left, acc) {
                Ok(v) => { acc = v; acc_reg = lo + k; }
                Err(e) => {
                    let (bad, reg) = if !left.is_string() && !left.is_number() {
                        (left, lo + k)
                    } else {
                        (acc, acc_reg)
                    };
                    return Err(match e {
                        VmError::Concat(_) =>
                            VmError::RuntimeError(format!(
                                "attempt to concatenate a {} value{}",
                                bad.type_name(), varinfo(proto, pc - 1, reg))),
                        other => other,
                    });
                }
            }
        }
        self.regs[base + ia(instr)] = acc;
        Ok(())
    }

    #[inline(never)]
    #[expect(clippy::cast_possible_wrap, reason = "lengths and positions are bounded by MAX_ALLOC_LEN, so they fit in i64")]
    fn op_setlist(&mut self, instr: u32) {
        let frame = self.top_frame();
        let (base, top) = (frame.base, frame.top);
        let a = ia(instr);
        // SAFETY: `self.regs[base + a]` is a table [live]; no other reference to it is held [excl].
        let t = unsafe { table_ref(self.regs[base + a]) };
        let offset = (ic(instr) - 1) * 50;
        let n = if ib(instr) == 0 { top.saturating_sub(base + a + 1) } else { ib(instr) };
        for i in 1..=n {
            t.raw_set(Value::int((offset + i) as i64), self.regs[base + a + i], &mut self.gc);
        }
    }

    // GetGlobal past its callsite cache.
    #[inline(never)]
    fn op_getglobal(&mut self, instr: u32) -> VmResult<()> {
        let frame = self.top_frame();
        // SAFETY: [proto] frames and callables point at live Protos.
        let (base, proto) = (frame.base, unsafe { &*frame.proto });
        let bi = ibx(instr);
        let k = self.resolve_const(proto, bi);
        if !k.is_string() {
            return Err(VmError::RuntimeError("invalid global name".into()));
        }
        let v = self.globals.raw_get(k);
        if let Some(c) = proto.global_cache.get(bi) {
            c.set((self.id, self.globals_gen, v.raw_bits()));
        }
        self.regs[base + ia(instr)] = v;
        Ok(())
    }

    #[inline(never)]
    fn op_setglobal(&mut self, instr: u32) -> VmResult<()> {
        let frame = self.top_frame();
        // SAFETY: [proto] frames and callables point at live Protos.
        let (base, proto) = (frame.base, unsafe { &*frame.proto });
        let k = self.resolve_const(proto, ibx(instr));
        if !k.is_string() {
            return Err(VmError::RuntimeError("invalid global name".into()));
        }
        let v = self.regs[base + ia(instr)];
        self.globals.raw_set(k, v, &mut self.gc);
        self.globals_gen += 1;
        Ok(())
    }

    // Call of anything but a script function: natives and __call tables.
    #[inline(never)]
    #[expect(clippy::cast_possible_truncation, reason = "operands decode from compiler-validated bytecode: counts fit in u8 and jumps stay in the code")]
    fn op_call_other(&mut self, instr: u32) -> VmResult<()> {
        let frame = self.top_frame();
        // SAFETY: [proto] frames and callables point at live Protos.
        let (base, proto, pc, top) = (frame.base, unsafe { &*frame.proto }, frame.pc, frame.top);
        let (a, b, c) = (ia(instr), ib(instr), ic(instr));
        let func = base + a;
        let fn_val = self.regs[func];
        let nargs = if b == 0 { top.saturating_sub(func + 1) } else { b - 1 };
        let nresults = if c == 0 { 255 } else { (c - 1) as u8 };
        if let Some(cfn) = get_cfn(fn_val) {
            let args = self.regs[func + 1..func + 1 + nargs].to_vec();
            let results = cfn.call(self, &args)?;
            // A CFunction may have swapped frames (e.g. coroutine.resume);
            // the caller re-enters 'outer, which re-fetches them.
            self.place_results(func, results, nresults);
            return Ok(());
        }
        if fn_val.is_table() {
            // __call: the handler takes the function slot and the table
            // becomes its first argument, so the handler runs as an
            // ordinary frame (a script handler's own `return self(...)` is
            // a real tail call, no Rust recursion).
            let Some(n) = self.unwrap_call_mm(func, nargs)? else {
                return Err(VmError::RuntimeError(format!("attempt to call a table value{}",
                    varinfo(proto, pc - 1, a))));
            };
            let f = self.regs[func];
            if let Some(cp) = get_proto_callable(f) {
                self.push_frame(cp.proto, cp.upvals_ptr, cp.upvals_len, func + 1, n, nresults)?;
            } else if let Some(cfn) = get_cfn(f) {
                let args = self.regs[func + 1..func + 1 + n].to_vec();
                let results = cfn.call(self, &args)?;
                self.place_results(func, results, nresults);
            } else {
                return Err(VmError::RuntimeError(format!("attempt to call a {} value", f.type_name())));
            }
            return Ok(());
        }
        Err(VmError::RuntimeError(format!("attempt to call a {} value{}",
            fn_val.type_name(), varinfo(proto, pc - 1, a))))
    }

    // `return f(...)`: the callee takes over this frame — args move down to
    // base, pc/proto/upvals swap, and the original caller's expected_results
    // stays in force. The compiler only emits it when no <close> mark is
    // pending in this frame, so nothing here needs unwinding. Ok(true):
    // run_inner must return (a native tail call ended a call_fresh run).
    #[inline(never)]
    fn op_tailcall(&mut self, instr: u32) -> VmResult<bool> {
        let frame = self.top_frame();
        // SAFETY: [proto] frames and callables point at live Protos.
        let (base, proto, pc, top) = (frame.base, unsafe { &*frame.proto }, frame.pc, frame.top);
        let (a, b) = (ia(instr), ib(instr));
        let mut fn_val = self.regs[base + a];
        let mut nargs = if b == 0 { top.saturating_sub(base + a + 1) } else { b - 1 };
        if fn_val.is_table() {
            // __call: rewrite R[A..] into a call of the handler, then
            // tail-call it like any function.
            match self.unwrap_call_mm(base + a, nargs)? {
                Some(n) => nargs = n,
                None => return Err(VmError::RuntimeError(format!("attempt to call a table value{}",
                    varinfo(proto, pc - 1, a)))),
            }
            fn_val = self.regs[base + a];
        }
        if let Some(cp) = get_proto_callable(fn_val) {
            // SAFETY: [proto] frames and callables point at live Protos.
            let p = unsafe { &*cp.proto };
            let needed = base + (p.max_regs as usize).max(nargs) + 8;
            if needed > self.regs.len() { self.grow_regs(needed)?; }
            self.regs.copy_within(base + a + 1..base + a + 1 + nargs, base);
            let params = p.params as usize;
            if nargs < params {
                for r in &mut self.regs[base + nargs..base + params] { *r = Value::nil(); }
            }
            let varargs: Box<[Value]> = if p.is_vararg && nargs > params {
                self.regs[base + params..base + nargs].to_vec().into_boxed_slice()
            } else {
                Box::new([])
            };
            frame.proto = cp.proto;
            frame.pc = 0;
            frame.upvals_ptr = cp.upvals_ptr;
            frame.upvals_len = cp.upvals_len;
            frame.varargs = varargs;
            frame.top = base;
            frame.callable = fn_val;
            frame.tail = true;
            self.step_count += 1;
            return Ok(false);
        }
        if let Some(cfn) = get_cfn(fn_val) {
            let args = self.regs[base + a + 1..base + a + 1 + nargs].to_vec();
            let expected = frame.expected_results;
            let results = cfn.call(self, &args)?;
            // A yield propagates with the frame still live: resume() drops
            // the results at base+a() and the compiler-emitted Return after
            // this op sends them to the original caller.
            self.frames.pop();
            if self.frames.len() == self.fresh_floor {
                if self.fresh_floor == 0 {
                    self.top_level_results = results;
                } else {
                    self.set_fresh_results(base - 1, &results);
                }
                return Ok(true);
            }
            self.place_results(base - 1, results, expected);
            return Ok(false);
        }
        Err(VmError::RuntimeError(format!("attempt to call a {} value{}",
            fn_val.type_name(), varinfo(proto, pc - 1, a))))
    }

    // Return with <close> marks to run, or one that ends the run (top level
    // or a call_fresh boundary). Ok(true): run_inner must return.
    #[inline(never)]
    fn op_return_slow(&mut self, instr: u32) -> VmResult<bool> {
        let frame = self.top_frame();
        let (base, top) = (frame.base, frame.top);
        let (a, b, c) = (ia(instr), ib(instr), ic(instr));
        let nv = if b == 0 { top.saturating_sub(base + a) } else { b - 1 };
        // C > 0: `return f()` with <close> locals in scope; close them now
        // that the results are final.
        if c != 0 { self.return_closes(base + a, nv, c)?; }
        let expected = self.top_frame().expected_results;
        self.frames.pop();
        let src = base + a;
        if self.frames.len() == self.fresh_floor {
            if self.fresh_floor == 0 {
                self.top_level_results = self.regs[src..src + nv].to_vec();
            } else {
                // call_fresh: the results move down to the callee slot, base - 1.
                self.regs.copy_within(src..src + nv, base - 1);
                self.fresh_nres = nv;
            }
            return Ok(true);
        }
        self.place_results_from(base - 1, src, nv, expected);
        self.step_count += 1;
        Ok(false)
    }

    // ForPrep past the inline-int fast path, Lua 5.4 rules: integer start
    // and step make an integer loop whose remaining count (a wrapping u64,
    // possibly boxed) sits in R[A+1]; anything else is a float loop with
    // all three values converted. Like Lua, the float entry test is
    // `not (limit < init)`, so a NaN limit still runs the body once. Sets
    // frame.pc to the body or past the loop.
    #[inline(never)]
    #[expect(clippy::cast_possible_truncation, clippy::cast_possible_wrap, clippy::cast_sign_loss, reason = "operands decode from compiler-validated bytecode: counts fit in u8 and jumps stay in the code")]
    fn op_forprep(&mut self, instr: u32) -> VmResult<()> {
        let frame = self.top_frame();
        let ra = frame.base + ia(instr);
        let skip = (frame.pc as i32 + isbx(instr)) as usize + 1;
        let init = to_number(self.regs[ra], "initial value")?;
        let lim = to_number(self.regs[ra + 1], "limit")?;
        let step = to_number(self.regs[ra + 2], "step")?;
        if matches!(step, Num::Int(0)) || matches!(step, Num::Float(f) if f == 0.0) {
            return Err(VmError::RuntimeError("'for' step is zero".into()));
        }
        if let (Num::Int(i), Num::Int(s)) = (init, step) {
            match for_int_count(i, lim, s) {
                None => frame.pc = skip,
                Some(n) => {
                    self.regs[ra + 1] = self.make_int(n.cast_signed());
                    self.regs[ra + 3] = self.regs[ra];
                }
            }
            return Ok(());
        }
        let (fi, fl, fs) = (num_f64(init), num_f64(lim), num_f64(step));
        if if fs > 0.0 { fl < fi } else { fi < fl } {
            frame.pc = skip;
            return Ok(());
        }
        self.regs[ra] = Value::float(fi);
        self.regs[ra + 1] = Value::float(fl);
        self.regs[ra + 2] = Value::float(fs);
        self.regs[ra + 3] = self.regs[ra];
        Ok(())
    }

    // Frame layout is base=fn, +1 state, +2 control, +3 unused, +4.. loop
    // vars; a script iterator's frame is pushed at a+5 so its Return lands
    // the results on a+4 like the native path.
    #[inline(never)]
    #[expect(clippy::cast_possible_truncation, reason = "operands decode from compiler-validated bytecode: counts fit in u8 and jumps stay in the code")]
    fn op_tforcall(&mut self, instr: u32) -> VmResult<()> {
        let ra = self.top_frame().base + ia(instr);
        let (fn_val, state, ctrl) = (self.regs[ra], self.regs[ra + 1], self.regs[ra + 2]);
        let nresults = ic(instr) as u8;
        if let Some(cfn) = get_cfn(fn_val) {
            let results = cfn.call(self, &[state, ctrl])?;
            self.place_results(ra + 4, results, nresults);
        } else if fn_val.is_table() {
            // A callable table iterator (__call).
            let results = self.call_value_isolated(fn_val, &[state, ctrl])?;
            self.place_results(ra + 4, results, nresults);
        } else {
            let cp = get_proto_callable(fn_val)
                .ok_or_else(|| VmError::RuntimeError(format!(
                    "attempt to call a {} value (for iterator 'for iterator')",
                    fn_val.type_name())))?;
            let new_base = ra + 5;
            // SAFETY: [proto] frames and callables point at live Protos.
            let needed = new_base + unsafe { &*cp.proto }.max_regs as usize + 8;
            if needed > self.regs.len() { self.grow_regs(needed)?; }
            self.regs[new_base] = state;
            self.regs[new_base + 1] = ctrl;
            self.push_frame(cp.proto, cp.upvals_ptr, cp.upvals_len, new_base, 2, nresults)?;
            self.step_count += 1;
        }
        Ok(())
    }

    #[inline(never)]
    fn op_closure(&mut self, instr: u32) {
        let frame = self.top_frame();
        // SAFETY: [proto] frames and callables point at live Protos.
        let (base, proto) = (frame.base, unsafe { &*frame.proto });
        // SAFETY: [code] Closure's Bx indexes the proto's nested protos.
        let inner_proto = unsafe { proto.protos.get_unchecked(ibx(instr)) };
        let closure_val = if inner_proto.upvals.is_empty() {
            Value::userdata(std::ptr::from_ref::<Proto>(inner_proto) as *mut u8)
        } else {
            let lc = self.gc.new_closure(inner_proto, inner_proto.upvals.len());
            // SAFETY: `lc` is the closure just allocated with inner_proto.upvals.len() slots.
            let dst = unsafe { (*lc).upvals_ptr() };
            for (i, desc) in inner_proto.upvals.iter().enumerate() {
                let v = if desc.in_stack {
                    self.regs[base + desc.idx as usize]
                } else if (desc.idx as usize) < frame.upvals_len {
                    // SAFETY: [proto] desc.idx < upvals_len is checked.
                    unsafe { *frame.upvals_ptr.add(desc.idx as usize) }
                } else {
                    Value::nil()
                };
                // SAFETY: `i` < nupvals of the closure just allocated.
                unsafe { *dst.add(i) = v; }
            }
            Value::closure(lc.cast::<u8>())
        };
        self.regs[base + ia(instr)] = closure_val;
        self.step_count += 1;
    }

    #[inline(never)]
    fn op_vararg(&mut self, instr: u32) {
        let frame = self.top_frame();
        let (a, b) = (ia(instr), ib(instr));
        let n = if b == 0 { frame.varargs.len() } else { b - 1 };
        let at = frame.base + a;
        if at + n > self.regs.len() { self.regs.resize(at + n + 64, Value::nil()); }
        for i in 0..n {
            self.regs[at + i] = frame.varargs.get(i).copied().unwrap_or(Value::nil());
        }
        if b == 0 { frame.top = at + n; }
    }

    // Indexing a non-table: strings and bytes go to their method tables
    // (bytes also take integer indices), anything else is an error.
    #[inline(never)]
    #[expect(clippy::cast_possible_truncation, clippy::cast_possible_wrap, clippy::cast_sign_loss, reason = "indices are range-checked (or clamped) before each conversion")]
    fn index_other(&mut self, tv: Value, kv: Value, treg: usize) -> VmResult<Value> {
        if tv.is_string() {
            return Ok(if self.string_lib.is_table() {
                // SAFETY: the string/bytes library tables are rooted by the VM [live].
                unsafe { &*(self.string_lib.as_table().unwrap() as *const Table) }.raw_get(kv)
            } else {
                Value::nil()
            });
        }
        if tv.is_bytes() {
            if kv.is_int_like() {
                // SAFETY: `tv` is a bytes value [live].
                let b = unsafe { &*(tv.as_bytes_ptr().unwrap() as *const RtBytes) };
                let i = kv.as_int().unwrap();
                return Ok(if i >= 1 && i <= b.len as i64 {
                    Value::int(i64::from(b.data[(i - 1) as usize]))
                } else {
                    Value::nil()
                });
            }
            return Ok(if self.bytes_lib.is_table() {
                // SAFETY: the string/bytes library tables are rooted by the VM [live].
                unsafe { &*(self.bytes_lib.as_table().unwrap() as *const Table) }.raw_get(kv)
            } else {
                Value::nil()
            });
        }
        let frame = self.top_frame();
        Err(VmError::RuntimeError(format!("attempt to index a {} value{}",
            // SAFETY: [proto] frames and callables point at live Protos.
            tv.type_name(), varinfo(unsafe { &*frame.proto }, frame.pc - 1, treg))))
    }

    // Storing into a non-table: bytes take integer indices and byte
    // values, anything else is an error.
    #[inline(never)]
    #[expect(clippy::cast_possible_truncation, clippy::cast_possible_wrap, clippy::cast_sign_loss, reason = "indices are range-checked (or clamped) before each conversion")]
    fn newindex_other(&mut self, tv: Value, kv: Value, vv: Value, treg: usize) -> VmResult<()> {
        if tv.is_bytes() {
            // SAFETY: `tv` is a bytes value [live]; no other reference to it is held [excl].
            let b = unsafe { &mut *tv.as_bytes_ptr().unwrap().cast::<RtBytes>() };
            let i = match kv.as_int() {
                Some(i) if i >= 1 && i <= b.len as i64 => i,
                _ => return Err(VmError::RuntimeError("bytes index out of bounds".into())),
            };
            let n = match vv.as_int() {
                Some(n) if (0..=255).contains(&n) => n as u8,
                _ => return Err(VmError::RuntimeError("bytes value must be an integer 0-255".into())),
            };
            b.data[(i - 1) as usize] = n;
            return Ok(());
        }
        let frame = self.top_frame();
        Err(VmError::RuntimeError(format!("attempt to index a {} value{}",
            // SAFETY: [proto] frames and callables point at live Protos.
            tv.type_name(), varinfo(unsafe { &*frame.proto }, frame.pc - 1, treg))))
    }
}

// A store under a nil or NaN key that reached the raw set (no __newindex
// took it).
#[cold]
pub(crate) fn bad_key_err(key: Value) -> VmError {
    VmError::RuntimeError(if key.is_nil() { "table index is nil" } else { "table index is NaN" }.into())
}

// Lua floor division/modulo on integers: the result rounds toward -inf and
// the remainder takes the divisor's sign (unlike Rust's div_euclid, which
// keeps the remainder non-negative). wrapping_* keeps i64::MIN // -1 and
// i64::MIN % -1 panic-free (MIN and 0 respectively, like Lua's wrap).
fn lua_idiv(x: i64, y: i64) -> i64 {
    let q = x.wrapping_div(y);
    let r = x.wrapping_rem(y);
    if r != 0 && (r < 0) != (y < 0) { q - 1 } else { q }
}

fn lua_mod(x: i64, y: i64) -> i64 {
    let r = x.wrapping_rem(y);
    if r != 0 && (r < 0) != (y < 0) { r + y } else { r }
}

// Lua 5.4 luai_nummod: C fmod, then shifted onto the divisor's side when
// the signs differ. `x - floor(x/y)*y` loses precision for large quotients
// (1e17 % 3.0) and turns infinite divisors into nan.
fn lua_fmod(x: f64, y: f64) -> f64 {
    let m = x % y;
    if if m > 0.0 { y < 0.0 } else { m < 0.0 && y > 0.0 } { m + y } else { m }
}

// Lua shift semantics: negative counts shift the other way, |n| >= 64 gives 0.
fn lua_shl(x: i64, n: i64) -> i64 {
    if n <= -64 || n >= 64 { 0 }
    else if n >= 0 { (x.cast_unsigned() << n).cast_signed() }
    else { (x.cast_unsigned() >> -n).cast_signed() }
}

// A counted for-loop keeps its remaining iteration count in the limit
// register as a MISC-tagged value with payload count + 3 (MISC payloads
// 0..2 are nil/false/true), so it is never a pointer to the collector and
// never equals a numeric limit; ForLoop tells the modes apart with one
// subtract and compare.
const FOR_COUNT_BASE: u64 = 0xFFF9_0000_0000_0003;
const FOR_COUNT_MAX: u64 = 0x0000_FFFF_FFFF_FFFC;

#[inline(always)]
fn for_count_val(n: u64) -> Value { Value::from_raw(FOR_COUNT_BASE + n) }

enum ForPrep { Skip, Count(u64), General }

// Lua 5.4's forprep/forlimit for an integer loop: a float limit is floored
// (ceiled for a negative step) and clipped to the integer range; the
// count is the number of iterations after the first, None when the loop
// doesn't run at all.
#[expect(clippy::cast_possible_truncation, reason = "float-to-int conversions run only on values already checked to be in i64 range")]
fn for_int_count(i: i64, lim: Num, s: i64) -> Option<u64> {
    let l = match lim {
        Num::Int(l) => l,
        Num::Float(f) => {
            let f = if s > 0 { f.floor() } else { f.ceil() };
            if (-9223372036854775808.0..9223372036854775808.0).contains(&f) {
                f as i64
            } else if f > 0.0 {
                if s < 0 { return None; }
                i64::MAX
            } else {
                // Below the range, or NaN (Lua's forlimit sends NaN here
                // too: a negative step then runs down to mininteger).
                if s > 0 { return None; }
                i64::MIN
            }
        }
    };
    if s > 0 {
        if i > l { return None; }
        Some(l.cast_unsigned().wrapping_sub(i.cast_unsigned()) / s.cast_unsigned())
    } else {
        if i < l { return None; }
        Some(i.cast_unsigned().wrapping_sub(l.cast_unsigned()) / ((-(s + 1)).cast_unsigned() + 1))
    }
}

// The inline-int fast path's classification: counts too large for the
// encoding, or loops reaching past the inline range, take the general
// integer loop.
fn for_prep_count(i: i64, lim: Value, s: i64) -> ForPrep {
    let lim = if let Some(l) = lim.as_int() { Num::Int(l) } else { Num::Float(lim.as_float().unwrap()) };
    let Some(count) = for_int_count(i, lim, s) else { return ForPrep::Skip };
    // Every index the loop produces must be an inline int (ForLoop steps
    // them with a raw payload add).
    let last = i128::from(i) + i128::from(count) * i128::from(s);
    let inline = i128::from(crate::value::INLINE_INT_MIN)..=i128::from(crate::value::INLINE_INT_MAX);
    if count <= FOR_COUNT_MAX && inline.contains(&last) { ForPrep::Count(count) } else { ForPrep::General }
}

fn to_number(v: Value, what: &str) -> VmResult<Num> {
    if v.is_int_like() { return Ok(Num::Int(v.as_int().unwrap())); }
    if v.is_float() { return Ok(Num::Float(v.as_float().unwrap())); }
    Err(VmError::RuntimeError(format!("'for' {what} must be a number, got {}", v.type_name())))
}

fn num_f64(n: Num) -> f64 {
    match n { Num::Int(x) => x as f64, Num::Float(x) => x }
}

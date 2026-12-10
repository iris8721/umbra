// The bytecode dispatch loop. Included into vm/mod.rs (see there), so this
// file shares that module's scope and imports.

impl Vm {
    #[inline(always)]
    pub(crate) fn resolve_const(&mut self, proto: &Proto, idx: usize) -> Value {
        // VM-independent constants (numbers, booleans, nil) were decoded by
        // the compiler; strings need this VM's interned pointer.
        if let Some(&bits) = proto.kvals.get(idx) {
            if bits != crate::chunk::KVAL_UNRESOLVED { return Value::from_raw(bits); }
        }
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

    // R!/RK! expand to unchecked accesses; a few call sites already sit inside
    // unsafe blocks, which would warn without this.
    #[allow(unused_unsafe)]
    pub fn run_inner(&mut self) -> VmResult<()> {
        'outer: loop {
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
            let frame = self.frames.last_mut().unwrap() as *mut Frame;
            let mut frame = unsafe { &mut *frame };
            let mut proto = unsafe { &*frame.proto };
            let mut base = frame.base;
            // The pc lives in a local; it is stored to frame.pc at every
            // fetch (store-only, never reloaded) so error naming, tracebacks
            // and yields always see the current instruction, and before any
            // checkpoint re-enters 'outer.
            let mut pc = frame.pc;
            // Cached regs base pointer: self.regs only moves on resize, and
            // every path that can resize refreshes this before continuing.
            let mut regs = self.regs.as_mut_ptr();

            // Register and constant indices come from the compiler's own
            // bytecode (register allocation is bounded by max_regs, which
            // push_frame sizes the window for), so indexing is unchecked —
            // the bounds checks were a measurable slice of dispatch cost.
            macro_rules! R {
                ($r:expr) => { *unsafe { &mut *regs.add(base + $r) } }
            }
            macro_rules! RK {
                ($x:expr) => {
                    if is_rk($x) { self.resolve_const(proto, rk_idx($x)) }
                    else { unsafe { *regs.add(base + $x) } }
                }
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
                        let res = self.arith_slow(bv, cv, $int_op, $float_op, $mm_name, proto, pc - 1, $b, $c)?;
                        self.regs[base + $dst] = res;
                        continue 'outer;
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
                        let res = self.bitwise_slow(bv, cv, $op, $mm_name, proto, pc - 1, $rb, $rc)?;
                        self.regs[base + $dst] = res;
                        continue 'outer;
                    }
                }}
            }
            // The compiler always emits a Jmp right after a conditional op;
            // consume it inline so a compare+branch costs one dispatch.
            // A backward target is a loop edge, so it checkpoints like a
            // real Jmp.
            macro_rules! fused_jmp {
                ($taken:expr) => {{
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
                ($tv:expr, $kv:expr, $treg:expr) => {{
                    let tv = $tv;
                    let kv = $kv;
                    if tv.is_table() {
                        let t = unsafe { &*(tv.as_table().unwrap() as *const Table) };
                        let raw = t.raw_get(kv);
                        if !raw.is_nil() || t.metatable.is_none() {
                            raw
                        } else {
                            let result = self.index_miss(tv, kv)?;
                            frame = unsafe { &mut *(self.frames.last_mut().unwrap() as *mut Frame) };
                            pc = frame.pc;
                            proto = unsafe { &*frame.proto };
                            base = frame.base;
                            regs = self.regs.as_mut_ptr();
                            result
                        }
                    } else if tv.is_string() {
                        if self.string_lib.is_table() {
                            unsafe { &*(self.string_lib.as_table().unwrap() as *const Table) }.raw_get(kv)
                        } else {
                            Value::nil()
                        }
                    } else if tv.is_bytes() {
                        if kv.is_int_like() {
                            let b = unsafe { &*(tv.as_bytes_ptr().unwrap() as *const RtBytes) };
                            let i = kv.as_int().unwrap();
                            if i >= 1 && i <= b.len as i64 {
                                Value::int(b.data[(i - 1) as usize] as i64)
                            } else {
                                Value::nil()
                            }
                        } else if self.bytes_lib.is_table() {
                            unsafe { &*(self.bytes_lib.as_table().unwrap() as *const Table) }.raw_get(kv)
                        } else {
                            Value::nil()
                        }
                    } else {
                        return Err(VmError::RuntimeError(format!("attempt to index a {} value{}",
                            tv.type_name(), varinfo(proto, pc - 1, $treg))));
                    }
                }}
            }
            macro_rules! set_table {
                ($tv:expr, $kv:expr, $vv:expr, $treg:expr) => {{
                    let tv = $tv;
                    let kv = $kv;
                    let vv = $vv;
                    if tv.is_table() {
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
                                t.raw_set(kv, vv);
                            } else {
                                *slot = vv;
                            }
                        } else if t.metatable.is_none() || !t.raw_get(kv).is_nil() {
                            t.raw_set(kv, vv);
                        } else {
                            self.table_newindex_chain(tv, kv, vv)?;
                            frame = unsafe { &mut *(self.frames.last_mut().unwrap() as *mut Frame) };
                            pc = frame.pc;
                            proto = unsafe { &*frame.proto };
                            base = frame.base;
                            regs = self.regs.as_mut_ptr();
                            ck!();
                        }
                    } else if tv.is_bytes() {
                        let b = unsafe { &mut *(tv.as_bytes_ptr().unwrap() as *mut RtBytes) };
                        let i = match kv.as_int() {
                            Some(i) if i >= 1 && i <= b.len as i64 => i,
                            _ => return Err(VmError::RuntimeError("bytes index out of bounds".into())),
                        };
                        let n = match vv.as_int() {
                            Some(n) if (0..=255).contains(&n) => n as u8,
                            _ => return Err(VmError::RuntimeError("bytes value must be an integer 0-255".into())),
                        };
                        b.data[(i - 1) as usize] = n;
                    } else {
                        return Err(VmError::RuntimeError(format!("attempt to index a {} value{}",
                            tv.type_name(), varinfo(proto, pc - 1, $treg))));
                    }
                }}
            }

            // Every compiled Proto ends in Return, so the loop exits through
            // the Return arm — no per-instruction pc bounds check needed.
            loop {
                let instr = unsafe { *proto.code.get_unchecked(pc) };
                pc += 1; frame.pc = pc;
                let a   = || ia(instr);
                let b   = || ib(instr);
                let c   = || ic(instr);
                let bx  = || ibx(instr);
                let sbx = || isbx(instr);

                // Op is #[repr(u8)] with contiguous variants 0..=Op::LAST and the
                // compiler only emits valid opcodes, so decode unchecked.
                debug_assert!(iop(instr) <= Op::LAST as u8);
                match unsafe { std::mem::transmute::<u8, Op>(iop(instr)) } {
                    Op::LoadNil  => R!(a()) = Value::nil(),
                    Op::LoadBool => {
                        R!(a()) = Value::bool(b() != 0);
                        if c() != 0 { pc += 1; }
                    }
                    Op::LoadInt  => R!(a()) = Value::int(sbx() as i64),
                    Op::LoadK    => {
                        let v = self.resolve_const(proto, bx());
                        unsafe { *regs.add(base + a()) = v; }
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
                            let res = self.arith_mm(bv, Value::int(k), "__add", proto, pc - 1, b(), usize::MAX)?;
                            self.regs[base + a()] = res;
                            continue 'outer;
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
                            let res = self.arith_mm(bv, Value::int(k), "__sub", proto, pc - 1, b(), usize::MAX)?;
                            self.regs[base + a()] = res;
                            continue 'outer;
                        }
                    }
                    Op::Mul  => arith_op!(a(), b(), c(), |x: i64, y: i64| -> VmResult<i64> { Ok(x.wrapping_mul(y)) }, |x: f64, y: f64| x * y, "__mul"),
                    Op::Div  => {
                        let bv = RK!(b()); let cv = RK!(c());
                        if bv.is_number() && cv.is_number() {
                            R!(a()) = Value::float(bv.to_float().unwrap() / cv.to_float().unwrap());
                        } else {
                            let res = self.arith_mm(bv, cv, "__div", proto, pc - 1, b(), c())?;
                            self.regs[base + a()] = res;
                            continue 'outer;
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
                            let res = self.arith_mm(bv, cv, "__pow", proto, pc - 1, b(), c())?;
                            self.regs[base + a()] = res;
                            continue 'outer;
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
                            let res = self.arith_mm(v, v, "__unm", proto, pc - 1, b(), b())?;
                            self.regs[base + a()] = res;
                            continue 'outer;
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
                            let s = unsafe { string_ref(v) };
                            R!(a()) = Value::int(s.len() as i64);
                        } else if v.is_bytes() {
                            let n = unsafe { (*(v.as_bytes_ptr().unwrap() as *const RtBytes)).len };
                            R!(a()) = Value::int(n as i64);
                        } else if v.is_table() {
                            let (len, mt_ptr) = {
                                let t = unsafe { &*(v.as_table().unwrap() as *const Table) };
                                (t.length(), t.metatable)
                            };
                            if let Some(mt) = mt_ptr {
                                let key = self.intern("__len");
                                let mm = unsafe { (*mt).raw_get(key) };
                                if !mm.is_nil() {
                                    let res = self.call_value_isolated(mm, &[v])?;
                                    self.regs[base + a()] = res.into_iter().next().unwrap_or(Value::nil());
                                    continue 'outer;
                                }
                            }
                            unsafe { *regs.add(base + a()) = Value::int(len); }
                        } else {
                            return Err(VmError::RuntimeError(format!("attempt to get length of a {} value{}",
                                v.type_name(), varinfo(proto, pc - 1, b()))));
                        }
                    }
                    Op::Concat => {
                        // Snapshot the operand registers: concat_two can run
                        // a __concat metamethod that reallocates self.regs.
                        let lo = b();
                        let mut vals: Vec<Value> = (lo..=c()).map(|i| unsafe { *regs.add(base + i) }).collect();
                        let mut acc = vals.pop().unwrap_or(Value::nil());
                        // Rightmost operand's register, for error naming.
                        let mut acc_reg = c();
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
                                        VmError::RuntimeError(m) if m.starts_with("attempt to concatenate") =>
                                            VmError::RuntimeError(format!(
                                                "attempt to concatenate a {} value{}",
                                                bad.type_name(), varinfo(proto, pc - 1, reg))),
                                        other => other,
                                    });
                                }
                            }
                        }
                        self.regs[base + a()] = acc;
                        continue 'outer;
                    }
                    // String interpolation: R[A] = tostring(R[B]) .. ... ..
                    // tostring(R[C]), Lua tostring semantics per operand
                    // (strings as-is, numbers formatted, __tostring honored,
                    // none/booleans by name), built in one buffer.
                    Op::Interp => {
                        let v = self.interp_concat(base + b(), base + c())?;
                        self.regs[base + a()] = v;
                        continue 'outer;
                    }

                    Op::Eq => {
                        let bv = RK!(b()); let cv = RK!(c());
                        // Equal bits mean equal values, except NaN (one
                        // canonical pattern, never equal to itself).
                        let eq = if bv.raw_bits() == cv.raw_bits() {
                            !bv.is_nan()
                        } else {
                            let eq = self.values_eq_mm(bv, cv)?;
                            frame = unsafe { &mut *(self.frames.last_mut().unwrap() as *mut Frame) };
                            pc = frame.pc;
                            proto = unsafe { &*frame.proto };
                            base = frame.base;
                            regs = self.regs.as_mut_ptr();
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
                            frame = unsafe { &mut *(self.frames.last_mut().unwrap() as *mut Frame) };
                            pc = frame.pc;
                            proto = unsafe { &*frame.proto };
                            base = frame.base;
                            regs = self.regs.as_mut_ptr();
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
                            frame = unsafe { &mut *(self.frames.last_mut().unwrap() as *mut Frame) };
                            pc = frame.pc;
                            proto = unsafe { &*frame.proto };
                            base = frame.base;
                            regs = self.regs.as_mut_ptr();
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
                            frame = unsafe { &mut *(self.frames.last_mut().unwrap() as *mut Frame) };
                            pc = frame.pc;
                            proto = unsafe { &*frame.proto };
                            base = frame.base;
                            regs = self.regs.as_mut_ptr();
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
                            frame = unsafe { &mut *(self.frames.last_mut().unwrap() as *mut Frame) };
                            pc = frame.pc;
                            proto = unsafe { &*frame.proto };
                            base = frame.base;
                            regs = self.regs.as_mut_ptr();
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
                            frame = unsafe { &mut *(self.frames.last_mut().unwrap() as *mut Frame) };
                            pc = frame.pc;
                            proto = unsafe { &*frame.proto };
                            base = frame.base;
                            regs = self.regs.as_mut_ptr();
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
                            frame = unsafe { &mut *(self.frames.last_mut().unwrap() as *mut Frame) };
                            pc = frame.pc;
                            proto = unsafe { &*frame.proto };
                            base = frame.base;
                            regs = self.regs.as_mut_ptr();
                            ge
                        };
                        fused_jmp!(ge == (a() != 0));
                    }
                    Op::EqI => {
                        let bv = R!(b());
                        let cv = Value::int(ici(instr));
                        let eq = if bv.raw_bits() == cv.raw_bits() {
                            true
                        } else {
                            let eq = self.values_eq_mm(bv, cv)?;
                            frame = unsafe { &mut *(self.frames.last_mut().unwrap() as *mut Frame) };
                            pc = frame.pc;
                            proto = unsafe { &*frame.proto };
                            base = frame.base;
                            regs = self.regs.as_mut_ptr();
                            eq
                        };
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
                        unsafe { *regs.add(base + a()) = Value::table(ptr); }
                        ck!();
                    }
                    Op::GetTable => {
                        let v = get_table!(R!(b()), RK!(c()), b());
                        R!(a()) = v;
                    }
                    Op::SetTable => {
                        let kv = RK!(b());
                        if kv.is_nan() {
                            return Err(VmError::RuntimeError("table index is NaN".into()));
                        }
                        set_table!(R!(a()), kv, RK!(c()), a());
                    }
                    Op::GetField => {
                        let kv = self.resolve_const(proto, c());
                        let tv = R!(b());
                        if tv.is_table() {
                            if let Some(h) = proto.field_cache.get(2 * (pc - 1)) {
                                let t = unsafe { &*(tv.as_table().unwrap() as *const Table) };
                                if let Some(v) = t.hash.get_str_hinted(kv.as_string().unwrap(), h) {
                                    R!(a()) = v;
                                    continue;
                                }
                            }
                        }
                        let v = get_table!(tv, kv, b());
                        R!(a()) = v;
                    }
                    Op::SetField => {
                        let kv = self.resolve_const(proto, b());
                        let tv = R!(a());
                        let vv = RK!(c());
                        if tv.is_table() && !vv.is_nil() {
                            if let Some(h) = proto.field_cache.get(2 * (pc - 1)) {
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
                        }
                        set_table!(tv, kv, vv, a());
                    }
                    Op::SelfOp => {
                        let tv = R!(b());
                        let kv = self.resolve_const(proto, c());
                        R!(a() + 1) = tv;
                        // Method cache: a hinted hit in the receiver, else a
                        // hinted hit in its metatable's __index table.
                        if tv.is_table() {
                            if let Some(h) = proto.field_cache.get(2 * (pc - 1)) {
                                let t = unsafe { &*(tv.as_table().unwrap() as *const Table) };
                                let ks = kv.as_string().unwrap();
                                if let Some(v) = t.hash.get_str_hinted(ks, h) {
                                    R!(a()) = v;
                                    continue;
                                }
                                if let Some(mt) = t.metatable {
                                    let idx = unsafe { (*mt).raw_get(self.k_index) };
                                    if idx.is_table() {
                                        let it = unsafe { &*(idx.as_table().unwrap() as *const Table) };
                                        let h2 = unsafe { proto.field_cache.get_unchecked(2 * (pc - 1) + 1) };
                                        if let Some(v) = it.hash.get_str_hinted(ks, h2) {
                                            R!(a()) = v;
                                            continue;
                                        }
                                    }
                                }
                            }
                        }
                        let v = get_table!(tv, kv, b());
                        R!(a()) = v;
                    }
                    Op::SetList => {
                        let tv = R!(a());
                        let t = unsafe { table_ref(tv) };
                        let offset = (c() as usize - 1) * 50;
                        let n = if b() == 0 { frame.top.saturating_sub(base + a() + 1) } else { b() };
                        for i in 1..=n {
                            let v = R!(a() + i);
                            t.raw_set(Value::int((offset + i) as i64), v);
                        }
                    }

                    Op::GetGlobal => {
                        let bi = bx();
                        let cached = proto.global_cache.get(bi).map(|c| c.get());
                        if let Some((owner, g, bits)) = cached {
                            if bits != 0 && owner == self.id
                                && g == self.globals_gen
                            {
                                unsafe { *regs.add(base + a()) = Value::from_raw(bits); }
                                continue;
                            }
                        }
                        let k = self.resolve_const(proto, bi);
                        if !k.is_string() {
                            return Err(VmError::RuntimeError("invalid global name".into()));
                        }
                        let v = self.globals.raw_get(k);
                        if let Some(c) = proto.global_cache.get(bi) {
                            c.set((self.id, self.globals_gen, v.raw_bits()));
                        }
                        unsafe { *regs.add(base + a()) = v; }
                    }
                    Op::SetGlobal => {
                        let k = self.resolve_const(proto, bx());
                        if !k.is_string() {
                            return Err(VmError::RuntimeError("invalid global name".into()));
                        }
                        let v = unsafe { *regs.add(base + a()) };
                        self.globals.raw_set(k, v);
                        self.globals_gen += 1;
                    }

                    Op::Call => {
                        let fn_val = R!(a());
                        let nargs = if b() == 0 { frame.top.saturating_sub(base + a() + 1) } else { b() - 1 };
                        let nresults = if c() == 0 { 255 } else { (c() - 1) as u8 };

                        // Proto-callables (script functions/closures) are the
                        // common case; cfn and __call checks come after.
                        if let Some(cp) = get_proto_callable(fn_val) {
                            self.push_frame(cp.proto, cp.upvals_ptr, cp.upvals_len, base + a() + 1, nargs, nresults)?;
                            // Refresh in place instead of re-entering 'outer;
                            // the checkpoint below covers the GC/budget check.
                            frame = unsafe { &mut *(self.frames.last_mut().unwrap() as *mut Frame) };
                            pc = frame.pc;
                            proto = unsafe { &*frame.proto };
                            base = frame.base;
                            regs = self.regs.as_mut_ptr();
                            ck!();
                            continue;
                        } else if let Some(cfn) = get_cfn(fn_val) {
                            let args_base = base + a() + 1;
                            let args: Vec<Value> = (0..nargs)
                                .map(|i| unsafe { *regs.add(args_base + i) })
                                .collect();
                            let results = cfn.call(&args)?;
                            // `continue 'outer` re-fetches `frame`/`proto` from self.frames;
                            // a CFunction may have swapped frames (e.g. coroutine.resume),
                            // so the old references must not be touched past this point.
                            self.place_results(base + a(), results, nresults);
                            continue 'outer;
                        } else if fn_val.is_table() {
                            // __call: the handler takes the function slot and
                            // the table becomes its first argument, so the
                            // handler runs as an ordinary frame (a script
                            // handler's own `return self(...)` is a real tail
                            // call, no Rust recursion).
                            let func = base + a();
                            let Some(n) = self.unwrap_call_mm(func, nargs)? else {
                                return Err(VmError::RuntimeError(format!("attempt to call a table value{}",
                                    varinfo(proto, pc - 1, a()))));
                            };
                            let f = self.regs[func];
                            if let Some(cp) = get_proto_callable(f) {
                                self.push_frame(cp.proto, cp.upvals_ptr, cp.upvals_len, func + 1, n, nresults)?;
                            } else if let Some(cfn) = get_cfn(f) {
                                let args = self.regs[func + 1..func + 1 + n].to_vec();
                                let results = cfn.call(&args)?;
                                self.place_results(func, results, nresults);
                            } else {
                                return Err(VmError::RuntimeError(format!("attempt to call a {} value", f.type_name())));
                            }
                            continue 'outer;
                        } else {
                            return Err(VmError::RuntimeError(format!("attempt to call a {} value{}",
                                fn_val.type_name(), varinfo(proto, pc - 1, a()))));
                        }
                    }

                    // `return f(...)`: the callee takes over this frame —
                    // args move down to base, pc/proto/upvals swap, and the
                    // original caller's expected_results stays in force.
                    // The compiler only emits it when no <close> mark is
                    // pending in this frame, so nothing here needs unwinding.
                    Op::TailCall => {
                        let mut fn_val = R!(a());
                        let mut nargs = if b() == 0 { frame.top.saturating_sub(base + a() + 1) } else { b() - 1 };
                        if fn_val.is_table() {
                            // __call: rewrite R[A..] into a call of the
                            // handler, then tail-call it like any function.
                            match self.unwrap_call_mm(base + a(), nargs)? {
                                Some(n) => nargs = n,
                                None => return Err(VmError::RuntimeError(format!("attempt to call a table value{}",
                                    varinfo(proto, pc - 1, a())))),
                            }
                            regs = self.regs.as_mut_ptr();
                            fn_val = R!(a());
                        }

                        if let Some(cp) = get_proto_callable(fn_val) {
                            let p = unsafe { &*cp.proto };
                            let needed = base + (p.max_regs as usize).max(nargs) + 8;
                            if needed > self.regs.len() {
                                self.grow_regs(needed)?;
                                regs = self.regs.as_mut_ptr();
                            }
                            unsafe {
                                std::ptr::copy(
                                    regs.add(base + a() + 1),
                                    regs.add(base),
                                    nargs,
                                );
                            }
                            let params = p.params as usize;
                            if nargs < params {
                                for r in &mut self.regs[base + nargs..base + params] { *r = Value::nil(); }
                            }
                            let varargs: Box<[Value]> = if p.is_vararg && nargs > p.params as usize {
                                self.regs[base + p.params as usize..base + nargs].to_vec().into_boxed_slice()
                            } else {
                                Box::new([])
                            };
                            frame.proto = cp.proto;
                            pc = 0;
                            frame.upvals_ptr = cp.upvals_ptr;
                            frame.upvals_len = cp.upvals_len;
                            frame.varargs = varargs;
                            frame.top = base;
                            frame.callable = fn_val;
                            frame.tail = true;
                            proto = p;
                            ck!();
                            continue;
                        } else if let Some(cfn) = get_cfn(fn_val) {
                            let args_base = base + a() + 1;
                            let args: Vec<Value> = (0..nargs)
                                .map(|i| unsafe { *regs.add(args_base + i) })
                                .collect();
                            let expected = frame.expected_results;
                            let base_save = base;
                            let results = cfn.call(&args)?;
                            // A yield propagates with the frame still live:
                            // resume() drops the results at base+a() and the
                            // compiler-emitted Return after this op sends
                            // them to the original caller.
                            self.frames.pop();
                            if self.frames.len() == self.fresh_floor {
                                if self.fresh_floor == 0 {
                                    self.top_level_results = results;
                                } else {
                                    self.set_fresh_results(base_save - 1, &results);
                                }
                                return Ok(());
                            }
                            self.place_results(base_save - 1, results, expected);
                            continue 'outer;
                        } else {
                            return Err(VmError::RuntimeError(format!("attempt to call a {} value{}",
                                fn_val.type_name(), varinfo(proto, pc - 1, a()))));
                        }
                    }

                    Op::Return => {
                        let nv = if b() == 0 { frame.top.saturating_sub(base + a()) } else { b() - 1 };
                        // C > 0: `return f()` with <close> locals in scope;
                        // close them now that the results are final.
                        if c() != 0 {
                            self.return_closes(base + a(), nv, c())?;
                            frame = unsafe { &mut *(self.frames.last_mut().unwrap() as *mut Frame) };
                        }
                        let expected = frame.expected_results;
                        let base_save = base;
                        self.frames.pop();
                        if self.frames.len() == self.fresh_floor {
                            let src = base_save + a();
                            if self.fresh_floor == 0 {
                                self.top_level_results = self.regs[src..src + nv].to_vec();
                            } else {
                                // call_fresh: the results move down to the
                                // callee slot, base - 1.
                                self.regs.copy_within(src..src + nv, base_save - 1);
                                self.fresh_nres = nv;
                            }
                            return Ok(());
                        }
                        // The frame was pushed at (call site A) + 1, so results land
                        // back on the calling instruction's A register. Source and
                        // destination overlap (dst < src), so move in place.
                        self.place_results_from(base_save - 1, base_save + a(), nv, expected);
                        frame = unsafe { &mut *(self.frames.last_mut().unwrap() as *mut Frame) };
                        pc = frame.pc;
                        proto = unsafe { &*frame.proto };
                        base = frame.base;
                        regs = self.regs.as_mut_ptr();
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
                        // General loop: R!(a) keeps the initial value and
                        // ForLoop treats it as the next candidate index. No
                        // init-step subtraction: an i64 wrap there (e.g.
                        // init=mininteger, step=1) would corrupt the first
                        // iteration.
                        to_number(R!(a()), "initial value")?;
                        to_number(R!(a() + 1), "limit")?;
                        let step = to_number(R!(a() + 2), "step")?;
                        if matches!(step, Num::Int(0)) || matches!(step, Num::Float(f) if f == 0.0) {
                            return Err(VmError::RuntimeError("'for' step is zero".into()));
                        }
                        pc = (pc as i32 + sbx()) as usize;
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
                        let idx  = to_number(R!(a()), "initial value")?;
                        let lim  = to_number(R!(a() + 1), "limit")?;
                        let step = to_number(R!(a() + 2), "step")?;
                        let in_range = if num_is_positive(step) {
                            num_le(idx, lim)
                        } else {
                            num_le(lim, idx)
                        };
                        if in_range {
                            R!(a() + 3) = R!(a());
                            // Advance the candidate for the next check. Integer
                            // overflow must terminate the loop (Lua semantics),
                            // not wrap the counter back to the other end.
                            R!(a()) = num_add(idx, step);
                            pc = (pc as i32 + sbx()) as usize;
                            ck!();
                        }
                    }

                    // Frame layout is base=fn, +1 state, +2 control, +3 unused,
                    // +4.. loop vars; a script iterator's frame is pushed at a+5
                    // so its Return lands the results on a+4 like the cfn path.
                    Op::TForCall => {
                        let fn_val = R!(a());
                        let state  = R!(a() + 1);
                        let ctrl   = R!(a() + 2);
                        let nresults = c() as u8;
                        if let Some(cfn) = get_cfn(fn_val) {
                            let results = cfn.call(&[state, ctrl])?;
                            self.place_results(base + a() + 4, results, nresults);
                            continue 'outer;
                        } else if fn_val.is_table() {
                            // A callable table iterator (__call).
                            let results = self.call_value_isolated(fn_val, &[state, ctrl])?;
                            self.place_results(base + a() + 4, results, nresults);
                            continue 'outer;
                        } else {
                            let cp = get_proto_callable(fn_val)
                                .ok_or_else(|| VmError::RuntimeError(format!(
                                    "attempt to call a {} value (for iterator 'for iterator')",
                                    fn_val.type_name())))?;
                            let new_base = base + a() + 5;
                            let needed = new_base + unsafe { &*cp.proto }.max_regs as usize + 8;
                            if needed > self.regs.len() { self.grow_regs(needed)?; }
                            self.regs[new_base] = state;
                            self.regs[new_base + 1] = ctrl;
                            self.push_frame(cp.proto, cp.upvals_ptr, cp.upvals_len, new_base, 2, nresults)?;
                            frame = unsafe { &mut *(self.frames.last_mut().unwrap() as *mut Frame) };
                            pc = frame.pc;
                            proto = unsafe { &*frame.proto };
                            base = frame.base;
                            regs = self.regs.as_mut_ptr();
                            ck!();
                            continue;
                        }
                    }
                    Op::TForLoop => {
                        if !R!(a() + 4).is_nil() {
                            R!(a() + 2) = R!(a() + 4);
                            pc = (pc as i32 + sbx()) as usize;
                            ck!();
                        }
                    }

                    Op::Closure => {
                        let inner_proto = unsafe { proto.protos.get_unchecked(bx()) };
                        let closure_val = if inner_proto.upvals.is_empty() {
                            Value::userdata(inner_proto as *const Proto as *mut u8)
                        } else {
                            let lc = self.gc.new_closure(inner_proto, inner_proto.upvals.len());
                            let dst = unsafe { (*lc).upvals_ptr() };
                            for (i, desc) in inner_proto.upvals.iter().enumerate() {
                                let v = if desc.in_stack {
                                    unsafe { *regs.add(base + desc.idx as usize) }
                                } else if (desc.idx as usize) < frame.upvals_len {
                                    unsafe { *frame.upvals_ptr.add(desc.idx as usize) }
                                } else {
                                    Value::nil()
                                };
                                unsafe { *dst.add(i) = v; }
                            }
                            let ptr = lc as *mut u8;
                            Value::closure(ptr)
                        };
                        unsafe { *regs.add(base + a()) = closure_val; }
                        ck!();
                    }
                    Op::GetUpval => {
                        let v = if b() < frame.upvals_len {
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
                            unsafe { *frame.upvals_ptr.add(b()) = v; }
                        }
                    }

                    Op::Vararg => {
                        let n = if b() == 0 { frame.varargs.len() } else { b() - 1 };
                        if base + a() + n > self.regs.len() { self.regs.resize(base + a() + n + 64, Value::nil()); regs = self.regs.as_mut_ptr(); }
                        for i in 0..n {
                            R!(a() + i) = frame.varargs.get(i).copied().unwrap_or(Value::nil());
                        }
                        if b() == 0 { frame.top = base + a() + n; }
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
                            Some(p) => unsafe { (*(p as *const UpCell)).v },
                            None => c,
                        };
                    }
                    Op::SetCell => {
                        let v = R!(b());
                        match R!(a()).as_cell() {
                            Some(p) => {
                                let c = unsafe { &mut *(p as *mut UpCell) };
                                if c.gc.color == GcColor::Black && v.maybe_gc() { self.gc.barrier_val(v); }
                                c.v = v;
                            }
                            None => R!(a()) = v,
                        }
                    }
                    Op::GetUpvalCell => {
                        let c = if b() < frame.upvals_len { unsafe { *frame.upvals_ptr.add(b()) } } else { Value::nil() };
                        R!(a()) = match c.as_cell() {
                            Some(p) => unsafe { (*(p as *const UpCell)).v },
                            None => Value::nil(),
                        };
                    }
                    Op::SetUpvalCell => {
                        let c = if b() < frame.upvals_len { unsafe { *frame.upvals_ptr.add(b()) } } else { Value::nil() };
                        if let Some(p) = c.as_cell() {
                            let c = unsafe { &mut *(p as *mut UpCell) };
                            let v = R!(a());
                            if c.gc.color == GcColor::Black && v.maybe_gc() { self.gc.barrier_val(v); }
                            c.v = v;
                        }
                    }
                    Op::Tbc    => self.tbc.push((base + a(), b() != 0)),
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
        if expected == 255 {
            if let Some(f) = self.frames.last_mut() { f.top = at + nr; }
        }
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
        if expected == 255 {
            if let Some(f) = self.frames.last_mut() { f.top = at + nr; }
        }
    }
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
    else if n >= 0 { ((x as u64) << n) as i64 }
    else { ((x as u64) >> -n) as i64 }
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
// count is the number of iterations after the first. Counts too large for
// the encoding fall back to the general loop.
fn for_prep_count(i: i64, lim: Value, s: i64) -> ForPrep {
    let l = if let Some(l) = lim.as_int() {
        l
    } else {
        let f = lim.as_float().unwrap();
        if f.is_nan() { return ForPrep::Skip; }
        let f = if s > 0 { f.floor() } else { f.ceil() };
        if f >= 9223372036854775808.0 {
            if s < 0 { return ForPrep::Skip; }
            i64::MAX
        } else if f < -9223372036854775808.0 {
            if s > 0 { return ForPrep::Skip; }
            i64::MIN
        } else {
            f as i64
        }
    };
    let count = if s > 0 {
        if i > l { return ForPrep::Skip; }
        (l as u64).wrapping_sub(i as u64) / s as u64
    } else {
        if i < l { return ForPrep::Skip; }
        (i as u64).wrapping_sub(l as u64) / ((-(s + 1)) as u64 + 1)
    };
    // Every index the loop produces must be an inline int (ForLoop steps
    // them with a raw payload add).
    let last = i as i128 + count as i128 * s as i128;
    let inline = crate::value::INLINE_INT_MIN as i128..=crate::value::INLINE_INT_MAX as i128;
    if count <= FOR_COUNT_MAX && inline.contains(&last) { ForPrep::Count(count) } else { ForPrep::General }
}

#[derive(Clone, Copy)]
enum Num { Int(i64), Float(f64) }

fn to_number(v: Value, what: &str) -> VmResult<Num> {
    if v.is_int_like() { return Ok(Num::Int(v.as_int().unwrap())); }
    if v.is_float() { return Ok(Num::Float(v.as_float().unwrap())); }
    Err(VmError::RuntimeError(format!("'for' {what} must be a number, got {}", v.type_name())))
}

fn num_add(a: Num, b: Num) -> Value {
    match (a, b) {
        // Overflow pushes the candidate past every limit as +/-inf, so the
        // loop terminates instead of wrapping the counter (Lua semantics).
        (Num::Int(x), Num::Int(y)) => match x.checked_add(y) {
            Some(n) => make_int_via_current_vm(n),
            None => Value::float(if y >= 0 { f64::INFINITY } else { f64::NEG_INFINITY }),
        },
        (Num::Float(x), Num::Float(y)) => Value::float(x + y),
        (Num::Int(x), Num::Float(y)) => Value::float(x as f64 + y),
        (Num::Float(x), Num::Int(y)) => Value::float(x + y as f64),
    }
}

fn num_le(a: Num, b: Num) -> bool {
    use crate::value::cmp_int_float;
    match (a, b) {
        (Num::Int(x), Num::Int(y))     => x <= y,
        (Num::Float(x), Num::Float(y)) => x <= y,
        // Exact int/float compare: `x as f64` would round e.g. i64::MAX up to
        // 2^63 and wrongly include it in a `<= 2^63` range.
        (Num::Int(x), Num::Float(y))   => cmp_int_float(x, y).is_some_and(|o| o.is_le()),
        (Num::Float(x), Num::Int(y))   => cmp_int_float(y, x).is_some_and(|o| o.is_ge()),
    }
}

fn num_is_positive(n: Num) -> bool {
    match n { Num::Int(x) => x > 0, Num::Float(x) => x > 0.0 }
}

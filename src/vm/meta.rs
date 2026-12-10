//! Metamethod lookup and the metamethod fallbacks of arithmetic, comparison,
//! indexing and calls.

use super::*;

impl Vm {
    pub(crate) fn get_mm(&mut self, obj: Value, name: &str) -> Value {
        let Some(mt) = obj.table_ref().and_then(Table::meta) else { return Value::nil() };
        let key = self.intern(name);
        mt.raw_get(key)
    }

    pub(crate) fn get_mm2(&mut self, a: Value, b: Value, name: &str) -> Value {
        let key = self.intern(name);
        for v in [a, b] {
            if let Some(mt) = v.table_ref().and_then(Table::meta) {
                let mm = mt.raw_get(key);
                if !mm.is_nil() { return mm; }
            }
        }
        Value::nil()
    }

    // __index resolution for a table whose own raw lookup of `key` already
    // missed (the dispatch loop has done that probe; repeating it here was a
    // measurable share of method-call cost).
    #[cold]
    #[inline(never)]
    pub(crate) fn index_miss(&mut self, tbl: Value, key: Value) -> VmResult<Value> {
        let mut current = tbl;
        for _ in 0..100 {
            let Some(mt) = current.table_ref().unwrap().meta() else { return Ok(Value::nil()) };
            let mm = mt.raw_get(self.k_index);
            if mm.is_nil() { return Ok(Value::nil()); }
            if let Some(t) = mm.table_ref() {
                let raw = t.raw_get(key);
                if !raw.is_nil() { return Ok(raw); }
                current = mm;
            } else {
                return self.call_value1(mm, &[current, key]);
            }
        }
        Err(VmError::RuntimeError("'__index' chain too long; possible loop".into()))
    }

    #[cold]
    #[inline(never)]
    pub(crate) fn table_newindex_chain(&mut self, tbl: Value, key: Value, val: Value) -> VmResult<()> {
        let mut current = tbl;
        for _ in 0..100 {
            let Some(t) = current.table_ref() else { break };
            if !t.raw_get(key).is_nil() {
                current.table_mut().unwrap().raw_set(key, val, &mut self.gc);
                return Ok(());
            }
            let mm = t.meta().map_or(Value::nil(), |mt| mt.raw_get(self.k_newindex));
            if mm.is_nil() {
                if !current.table_mut().unwrap().try_set(key, val, &mut self.gc) { return Err(bad_key_err(key)); }
                return Ok(());
            }
            if mm.is_table() {
                current = mm;
            } else {
                let _ = self.call_value_multi(mm, &[current, key, val])?;
                return Ok(());
            }
        }
        Err(VmError::RuntimeError("'__newindex' chain too long; possible loop".into()))
    }

    #[inline(never)]
    pub(crate) fn concat_two(&mut self, left: Value, right: Value) -> VmResult<Value> {
        if (left.is_string() || left.is_number()) && (right.is_string() || right.is_number()) {
            // Build the RtString in place: one allocation, one memcpy per
            // operand, no interning — concat results are throwaway and
            // string identity is content-based everywhere else.
            let ltmp;
            let rtmp;
            let ls: &str = match left.as_str() { Some(s) => s, None => { ltmp = coerce_num_str(left); &ltmp } };
            let rs: &str = match right.as_str() { Some(s) => s, None => { rtmp = coerce_num_str(right); &rtmp } };
            let raw = self.gc.new_string_with(ls.len() + rs.len(), |d| {
                d[..ls.len()].copy_from_slice(ls.as_bytes());
                d[ls.len()..].copy_from_slice(rs.as_bytes());
            });
            return Ok(Value::string(raw));
        }
        let mm = self.get_mm2(left, right, "__concat");
        if mm.is_nil() {
            let bad = if !left.is_string() && !left.is_number() { left } else { right };
            return Err(VmError::Concat(bad));
        }
        let res = self.call_value_multi(mm, &[left, right])?;
        Ok(res.into_iter().next().unwrap_or(Value::nil()))
    }

    #[cold]
    #[inline(never)]
    pub(crate) fn values_eq_mm(&mut self, a: Value, b: Value) -> VmResult<bool> {
        if a.raw_bits() == b.raw_bits() { return Ok(!a.is_nan()); }
        if a.is_table() && b.is_table() {
            let mm = self.get_mm2(a, b, "__eq");
            if !mm.is_nil() {
                let res = self.call_value_multi(mm, &[a, b])?;
                return Ok(res.into_iter().next().unwrap_or(Value::nil()).is_truthy());
            }
        }
        Ok(values_equal(a, b))
    }

    #[cold]
    #[inline(never)]
    pub(crate) fn value_lt_mm(&mut self, a: Value, b: Value) -> VmResult<bool> {
        if (a.is_number() && b.is_number()) || (a.is_string() && b.is_string()) {
            return value_lt(a, b);
        }
        let mm = self.get_mm2(a, b, "__lt");
        if mm.is_nil() {
            return Err(VmError::Compare(a, b));
        }
        let res = self.call_value_multi(mm, &[a, b])?;
        Ok(res.into_iter().next().unwrap_or(Value::nil()).is_truthy())
    }

    #[cold]
    #[inline(never)]
    pub(crate) fn value_le_mm(&mut self, a: Value, b: Value) -> VmResult<bool> {
        if (a.is_number() && b.is_number()) || (a.is_string() && b.is_string()) {
            return value_le(a, b);
        }
        let mm_le = self.get_mm2(a, b, "__le");
        if !mm_le.is_nil() {
            let res = self.call_value_multi(mm_le, &[a, b])?;
            return Ok(res.into_iter().next().unwrap_or(Value::nil()).is_truthy());
        }
        let mm_lt = self.get_mm2(b, a, "__lt");
        if !mm_lt.is_nil() {
            let res = self.call_value_multi(mm_lt, &[b, a])?;
            return Ok(!res.into_iter().next().unwrap_or(Value::nil()).is_truthy());
        }
        Err(VmError::Compare(a, b))
    }

    // Op::Interp over the registers lo..=hi. Values are re-read from
    // self.regs each step: a __tostring call can move the register stack
    // (the operands stay rooted in their registers meanwhile).
    pub(crate) fn interp_concat(&mut self, lo: usize, hi: usize) -> VmResult<Value> {
        let cap: usize = self.regs[lo..=hi].iter()
            .map(|v| v.obj::<RtString>().map_or(8, |s| s.len))
            .sum();
        let mut buf: Vec<u8> = Vec::with_capacity(cap + 1);
        for i in lo..=hi {
            let v = self.regs[i];
            if let Some(s) = v.as_str() {
                buf.extend_from_slice(s.as_bytes());
            } else if v.is_number() {
                buf.extend_from_slice(coerce_num_str(v).as_bytes());
            } else {
                buf.extend_from_slice(self.tostring(v)?.as_bytes());
            }
        }
        let raw = self.gc.new_string(&buf);
        Ok(Value::string(raw))
    }

    // Bitwise op slow path: integral floats convert (others error, like
    // Lua), non-numbers go to the `mm_name` metamethod. `rb`/`rc` name the
    // operands in errors (usize::MAX: unnamed).
    #[cold]
    #[inline(never)]
    #[expect(clippy::too_many_arguments, reason = "the operands of the faulting instruction, passed unpacked")]
    pub(crate) fn bitwise_slow(&mut self, bv: Value, cv: Value, op: fn(i64, i64) -> i64, mm_name: &str,
                               proto: &Proto, pc: usize, rb: usize, rc: usize) -> VmResult<Value> {
        if bv.is_number() && cv.is_number() {
            let x = int_val(bv)?;
            let y = int_val(cv)?;
            return Ok(self.make_int(op(x, y)));
        }
        let mm = self.get_mm2(bv, cv, mm_name);
        if mm.is_nil() {
            let (bad, reg) = if !bv.is_number() { (bv, rb) } else { (cv, rc) };
            return Err(VmError::RuntimeError(format!(
                "attempt to perform bitwise operation on a {} value{}",
                bad.type_name(), rk_varinfo(proto, pc, reg))));
        }
        self.call_value1(mm, &[bv, cv])
    }

    // Arithmetic off the int/int and float/float fast paths: mixed or boxed
    // integers, then the `mm_name` metamethod, else the error naming the
    // offending operand (`rb`/`rc`; usize::MAX: an unnamed literal).
    #[cold]
    #[inline(never)]
    #[expect(clippy::too_many_arguments, reason = "the operands of the faulting instruction, passed unpacked")]
    pub(crate) fn arith_slow(&mut self, bv: Value, cv: Value, int_op: fn(i64, i64) -> VmResult<i64>,
                             float_op: fn(f64, f64) -> f64, mm_name: &str,
                             proto: &Proto, pc: usize, rb: usize, rc: usize) -> VmResult<Value> {
        if bv.is_number() && cv.is_number() {
            return Ok(if bv.is_int_like() && cv.is_int_like() {
                self.make_int(int_op(bv.as_int().unwrap(), cv.as_int().unwrap())?)
            } else {
                Value::float(float_op(bv.to_float().unwrap(), cv.to_float().unwrap()))
            });
        }
        self.arith_mm(bv, cv, mm_name, proto, pc, rb, rc)
    }

    // Metamethod-or-error tail shared by every arithmetic op.
    #[cold]
    #[inline(never)]
    #[expect(clippy::too_many_arguments, reason = "the operands of the faulting instruction, passed unpacked")]
    pub(crate) fn arith_mm(&mut self, bv: Value, cv: Value, mm_name: &str,
                           proto: &Proto, pc: usize, rb: usize, rc: usize) -> VmResult<Value> {
        let mm = self.get_mm2(bv, cv, mm_name);
        if mm.is_nil() {
            let (bad, reg) = if !bv.is_number() { (bv, rb) } else { (cv, rc) };
            return Err(VmError::RuntimeError(format!(
                "attempt to perform arithmetic on a {} value{}",
                bad.type_name(), rk_varinfo(proto, pc, reg))));
        }
        self.call_value1(mm, &[bv, cv])
    }
}

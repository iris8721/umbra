//! Calls and returns: frame setup, native calls, re-entry and unwinding.

use super::*;

// Script call depth limit per frame stack (LUAI_MAXSTACK-like: frames and
// registers live on the heap, so this bounds memory, not the Rust stack).
// Frames parked below an isolated call share the register stack, which is
// capped at MAX_STACK_SLOTS, so nesting can't multiply the total.
pub(crate) const MAX_FRAMES: usize = 200_000;
// Register-stack ceiling in slots (Lua's LUAI_MAXSTACK).
pub(crate) const MAX_STACK_SLOTS: usize = 1_000_000;
// Nested Rust-level re-entries (isolated calls: metamethods, pcall,
// tostring, require, sort comparators, __gc, coroutine resumes), like Lua's
// LUAI_MAXCCALLS. Each level costs real Rust stack (see README: embedding).
pub(crate) const MAX_C_DEPTH: u32 = 200;
// `__call` chains (a __call that is itself a table with __call) longer than
// this are treated as a loop.
const MAX_CALL_CHAIN: usize = 100;

impl Vm {
    // Runs close() on every to-be-closed register of the frames an error is
    // about to discard: innermost frame first, innermost local first, each
    // call receiving the pending error as its second argument (Lua 5.4's
    // __close(value, err)). A close that fails replaces the pending error and
    // unwinding continues with the new one. Marks below `floor` belong to
    // frames that survive the unwind (parked by run_isolated) and are left
    // alone. Call while self.frames/self.regs still hold the dying stack.
    pub(crate) fn unwind_closes(&mut self, err: VmError, floor: usize) -> VmError {
        if self.poisoned { self.tbc.truncate(floor); return err; }
        let mut err = err;
        // The error object is handed to each close call; a close that fails
        // replaces it (and the pending error) for the rest of the unwind.
        let mut err_val = match err {
            VmError::Thrown(v) => v,
            ref other => self.intern(&other.to_string()),
        };
        // The close calls can collect; the error object must stay reachable.
        self.host_stack.push(err_val);
        while self.tbc.len() > floor {
            let (reg, boxed) = self.tbc.pop().unwrap();
            if self.poisoned { break; }
            if let Err(e) = self.close_one(reg, boxed, err_val) {
                err = e;
                err_val = match err {
                    VmError::Thrown(v) => v,
                    ref other => self.intern(&other.to_string()),
                };
                *self.host_stack.last_mut().unwrap() = err_val;
            }
        }
        self.tbc.truncate(floor);
        self.host_stack.pop();
        err
    }

    // `close(v, err)` for the to-be-closed value in `reg` (behind its box
    // when `boxed`). none/false values have nothing to close and are
    // skipped, as in Lua; the `close` method is looked up like v.close.
    pub(crate) fn close_one(&mut self, reg: usize, boxed: bool, err_val: Value) -> VmResult<()> {
        let mut v = self.regs[reg];
        if boxed && let Some(p) = v.as_cell() {
            // SAFETY: a boxed register holds a live cell [live].
            v = unsafe { (*(p as *const UpCell)).v };
        }
        if !v.is_truthy() { return Ok(()); }
        let close_key = self.intern("close");
        let close = if v.is_table() {
            // SAFETY: `v` is a table [live].
            let t = unsafe { &*(v.as_table().unwrap() as *const Table) };
            let raw = t.raw_get(close_key);
            if !raw.is_nil() || t.metatable.is_none() { raw } else { self.index_miss(v, close_key)? }
        } else if v.is_string() {
            if self.string_lib.is_table() {
                // SAFETY: `string_lib` is the string library table, rooted by the VM [live].
                unsafe { &*(self.string_lib.as_table().unwrap() as *const Table) }.raw_get(close_key)
            } else {
                Value::nil()
            }
        } else {
            return Err(VmError::RuntimeError(format!("attempt to index a {} value", v.type_name())));
        };
        self.call_value_isolated(close, &[v, err_val]).map(|_| ())
    }

    // Return with C pending <close> marks: the results (R[start..start+nv])
    // are saved and rooted first — the close calls run in scratch space that
    // may overlap results sitting above max_regs — then the newest `n` marks
    // are closed with a none error (an error propagates normally and the
    // remaining marks unwind), and the saved values are written back.
    #[cold]
    #[inline(never)]
    pub(crate) fn return_closes(&mut self, start: usize, nv: usize, n: usize) -> VmResult<()> {
        let mark = self.host_stack.len();
        self.host_stack.extend_from_slice(&self.regs[start..start + nv]);
        let mut result = Ok(());
        for _ in 0..n {
            let Some((reg, boxed)) = self.tbc.pop() else { break };
            if let Err(e) = self.close_one(reg, boxed, Value::nil()) { result = Err(e); break; }
        }
        if result.is_ok() {
            self.regs[start..start + nv].copy_from_slice(&self.host_stack[mark..]);
        }
        self.host_stack.truncate(mark);
        result
    }

    // First register above every live frame; scratch space for calls that
    // must not clobber the running function's registers. Bases strictly
    // increase up the stack and no frame spans more than 255 registers, so
    // the scan stops once a base sits that far below the running maximum —
    // O(1) instead of O(depth) for deep stacks. The innermost frame's top
    // also counts: multiple results may sit above its max_regs until the
    // next instruction consumes them.
    pub(crate) fn scratch_base(&self) -> usize {
        let Some(last) = self.frames.last() else { return 0 };
        let mut top = last.top;
        for f in self.frames.iter().rev() {
            if f.base + 256 <= top { break; }
            // SAFETY: [proto] frames and callables point at live Protos.
            top = top.max(f.base + unsafe { &*f.proto }.max_regs as usize);
        }
        top + 8
    }

    #[inline]
    pub(crate) fn enter_c(&mut self) -> VmResult<()> {
        if self.c_depth >= MAX_C_DEPTH {
            return Err(VmError::RuntimeError("C stack overflow".into()));
        }
        self.c_depth += 1;
        Ok(())
    }

    // Grows the register stack to at least `needed` slots, or fails with a
    // stack overflow past MAX_STACK_SLOTS.
    #[cold]
    #[inline(never)]
    pub(crate) fn grow_regs(&mut self, needed: usize) -> VmResult<()> {
        if needed > MAX_STACK_SLOTS { return Err(VmError::StackOverflow); }
        self.regs.resize(needed + 64, Value::nil());
        Ok(())
    }

    // Runs `fn_val` in an isolated frame above the active call stack, so a
    // metamethod invocation mid-instruction can't clobber the caller's
    // registers.
    pub(crate) fn call_value_isolated(&mut self, fn_val: Value, args: &[Value]) -> VmResult<Vec<Value>> {
        if self.poisoned {
            return Err(VmError::RuntimeError("VM is poisoned by a previous internal error".into()));
        }
        self.enter_c()?;
        // The frame stores raw pointers into the closure's upvalue vector, not
        // the closure itself, and callers (e.g. umbra_pcall) may hold fn_val
        // nowhere the collector can see — root it for the duration of the call.
        self.host_stack.push(fn_val);
        let result = self.call_value_isolated_inner(fn_val, args);
        self.host_stack.pop();
        self.c_depth -= 1;
        result
    }

    pub(crate) fn call_value_isolated_inner(&mut self, fn_val: Value, args: &[Value]) -> VmResult<Vec<Value>> {
        if let Some(cfn) = get_cfn(fn_val) {
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| cfn.call(self, args)));
            return match result {
                Ok(r) => r,
                Err(payload) => {
                    self.poisoned = true;
                    Err(VmError::RuntimeError(format!("internal error (panic): {}", panic_message(&*payload))))
                }
            };
        }
        if fn_val.is_table() {
            // Op::Call honors __call on tables; pcall/metamethod dispatch must
            // too. The handler gets the table as an extra first argument; a
            // handler that is itself a table repeats the step.
            let mut f = fn_val;
            let mut call_args = Vec::with_capacity(args.len() + 1);
            call_args.extend_from_slice(args);
            let mark = self.host_stack.len();
            while f.is_table() {
                let mm = self.get_mm(f, "__call");
                if mm.is_nil() || call_args.len() - args.len() >= MAX_CALL_CHAIN {
                    self.host_stack.truncate(mark);
                    return Err(VmError::RuntimeError(if mm.is_nil() {
                        "attempt to call a table value".into()
                    } else {
                        "'__call' chain too long; possible loop".into()
                    }));
                }
                call_args.insert(0, f);
                // Rooted: the metatable could drop the handler mid-call.
                self.host_stack.push(mm);
                f = mm;
            }
            let r = self.call_value_isolated_inner(f, &call_args);
            self.host_stack.truncate(mark);
            return r;
        }
        if let Some(cp) = get_proto_callable(fn_val) {
            self.run_isolated(cp.proto, cp.upvals_ptr, cp.upvals_len, args)
        } else {
            Err(VmError::RuntimeError(format!("attempt to call a {} value", fn_val.type_name())))
        }
    }

    // The scratch base must be computed before frames are saved, since saving
    // swaps `self.frames` out to empty. A yield can't cross this boundary: the
    // isolated frames are discarded on return, so there'd be nothing to resume.
    // Callers account for the C-call depth (enter_c).
    pub(crate) fn run_isolated(&mut self, proto: *const Proto, upvals_ptr: *mut Value, upvals_len: usize, args: &[Value]) -> VmResult<Vec<Value>> {
        let base = self.scratch_base();
        // Marks below the floor belong to the parked frames; only the
        // isolated run's own <close> locals unwind here.
        let tbc_floor = self.tbc.len();
        let needed = base + args.len() + 8;
        if needed > self.regs.len() { self.grow_regs(needed)?; }
        self.regs[base..base + args.len()].copy_from_slice(args);
        self.saved_frames.push(std::mem::take(&mut self.frames));
        if let Err(e) = self.push_frame(proto, upvals_ptr, upvals_len, base, args.len(), 255) {
            self.frames = self.saved_frames.pop().unwrap();
            return Err(e);
        }
        let run_result = self.run();
        let results = std::mem::take(&mut self.top_level_results);
        let run_result = match run_result {
            Ok(()) => Ok(()),
            Err(e) => {
                // The isolated frames are about to be dropped: run their
                // pending <close> locals first, while self.frames/self.regs
                // still hold them.
                let e = if matches!(e, VmError::Yield(_)) && self.coroutine_depth > 0 {
                    VmError::RuntimeError("attempt to yield across a C-call boundary".into())
                } else { e };
                Err(self.unwind_closes(e, tbc_floor))
            }
        };
        self.frames = self.saved_frames.pop().unwrap();
        run_result.map(|_| results)
    }

    // run_inner with Return ending the run once the frame stack is back at
    // `floor` frames (0: run until it empties, the isolated/top-level case).
    pub(crate) fn run_inner_floor(&mut self, floor: usize) -> VmResult<()> {
        let saved = std::mem::replace(&mut self.fresh_floor, floor);
        let r = self.run_inner();
        self.fresh_floor = saved;
        r
    }

    // Calls a script function as a fresh frame on top of the live stack and
    // runs it to its Return (Lua's luaD_callnoyield): no frame-stack swap,
    // no result Vec. The results land at regs[slot..slot + fresh_nres],
    // where `slot` (the returned index) is the callee slot under the frame.
    // The caller must keep the function rooted and must have a frame on the
    // stack (callers fall back to call_value_isolated otherwise). Like an
    // isolated call, a yield can't cross it.
    #[inline(never)]
    pub(crate) fn call_fresh(&mut self, cp: &CallableProto, args: &[Value]) -> VmResult<usize> {
        if self.poisoned {
            return Err(VmError::RuntimeError("VM is poisoned by a previous internal error".into()));
        }
        self.enter_c()?;
        let base = self.scratch_base() + 1;
        let needed = base + args.len() + 8;
        if needed > self.regs.len()
            && let Err(e) = self.grow_regs(needed) { self.c_depth -= 1; return Err(e); }
        self.regs[base..base + args.len()].copy_from_slice(args);
        let depth = self.frames.len();
        let tbc_floor = self.tbc.len();
        let r = match self.push_frame(cp.proto, cp.upvals_ptr, cp.upvals_len, base, args.len(), 255) {
            Ok(()) => {
                // SAFETY: push_frame just succeeded, so there is a frame.
                unsafe { self.frames.last_mut().unwrap_unchecked() }.fresh = true;
                self.run_inner_floor(depth)
            }
            Err(e) => Err(e),
        };
        self.c_depth -= 1;
        match r {
            Ok(()) => Ok(base - 1),
            Err(e) => {
                let e = if matches!(e, VmError::Yield(_)) && self.coroutine_depth > 0 {
                    VmError::RuntimeError("attempt to yield across a C-call boundary".into())
                } else { self.enrich_error_line(e) };
                let e = self.unwind_closes(e, tbc_floor);
                self.frames.truncate(depth);
                Err(e)
            }
        }
    }

    // Metamethods, __index/__newindex functions, pcall targets and gsub
    // callbacks: a script function runs as a fresh frame on the live stack
    // (call_fresh) while it is rooted on the host stack; natives, __call
    // tables, or calls with no running frame take the isolated path.
    // call_value1 keeps only the first result.
    #[inline(never)]
    pub(crate) fn call_value1(&mut self, f: Value, args: &[Value]) -> VmResult<Value> {
        if !self.frames.is_empty() && let Some(cp) = get_proto_callable(f) {
            self.host_stack.push(f);
            let r = self.call_fresh(&cp, args);
            self.host_stack.pop();
            let slot = r?;
            return Ok(if self.fresh_nres > 0 { self.regs[slot] } else { Value::nil() });
        }
        Ok(self.call_value_isolated(f, args)?.into_iter().next().unwrap_or(Value::nil()))
    }

    #[inline(never)]
    pub(crate) fn call_value_multi(&mut self, f: Value, args: &[Value]) -> VmResult<Vec<Value>> {
        if !self.frames.is_empty() && let Some(cp) = get_proto_callable(f) {
            self.host_stack.push(f);
            let r = self.call_fresh(&cp, args);
            self.host_stack.pop();
            let slot = r?;
            return Ok(self.regs[slot..slot + self.fresh_nres].to_vec());
        }
        self.call_value_isolated(f, args)
    }

    // A native tail-called from a call_fresh frame: its results go to the
    // callee slot like a script Return's.
    #[cold]
    pub(crate) fn set_fresh_results(&mut self, slot: usize, results: &[Value]) {
        let needed = slot + results.len() + 1;
        if needed > self.regs.len() { self.regs.resize(needed + 64, Value::nil()); }
        self.regs[slot..slot + results.len()].copy_from_slice(results);
        self.fresh_nres = results.len();
    }

    #[inline(always)]
    pub(crate) fn push_frame(&mut self, proto: *const Proto, upvals_ptr: *mut Value, upvals_len: usize, base: usize, nargs: usize, expected: u8) -> VmResult<()> {
        if self.frames.len() >= MAX_FRAMES { return Err(VmError::StackOverflow); }
        // SAFETY: [proto] frames and callables point at live Protos.
        let p = unsafe { &*proto };
        let needed = base + p.max_regs as usize + 8;
        if needed > self.regs.len() { self.grow_regs(needed)?; }
        let params = p.params as usize;
        if nargs < params {
            // Parameters the caller didn't pass are none, not whatever an
            // earlier call left in those registers.
            for r in &mut self.regs[base + nargs..base + params] { *r = Value::nil(); }
        }
        let varargs: Box<[Value]> = if p.is_vararg && nargs > params {
            let lo = base + params;
            let hi = (base + nargs).min(self.regs.len());
            self.regs[lo..hi].to_vec().into_boxed_slice()
        } else {
            Box::new([])
        };
        // Manual push: Vec::push_mut's grow path never inlines and dominated
        let f = Frame { proto, pc: 0, base, expected_results: expected, upvals_ptr, upvals_len, varargs, top: base, callable: Value::nil(), tail: false, fresh: false };
        if self.frames.len() == self.frames.capacity() {
            self.frames.reserve(8);
        }
        // SAFETY: capacity was reserved above, so the slot past the end is allocated and unused.
        unsafe {
            let end = self.frames.as_mut_ptr().add(self.frames.len());
            std::ptr::write(end, f);
            self.frames.set_len(self.frames.len() + 1);
        }
        Ok(())
    }

    // `R[func](args...)` where R[func] is a table: Lua's __call protocol.
    // The table moves into the first argument slot (args shift up one) and
    // its __call handler takes the function slot, repeating while the
    // handler is itself a table. Returns the new argument count, or None
    // when a table in the chain has no __call.
    #[cold]
    #[inline(never)]
    pub(crate) fn unwrap_call_mm(&mut self, func: usize, nargs: usize) -> VmResult<Option<usize>> {
        let mut nargs = nargs;
        let mut f = self.regs[func];
        let mut chain = 0;
        while f.is_table() {
            let mm = self.get_mm(f, "__call");
            if mm.is_nil() { return Ok(None); }
            chain += 1;
            if chain > MAX_CALL_CHAIN {
                return Err(VmError::RuntimeError("'__call' chain too long; possible loop".into()));
            }
            let needed = func + nargs + 2 + 8;
            if needed > self.regs.len() { self.grow_regs(needed)?; }
            self.regs.copy_within(func + 1..func + 1 + nargs, func + 2);
            self.regs[func + 1] = f;
            self.regs[func] = mm;
            nargs += 1;
            f = mm;
        }
        Ok(Some(nargs))
    }
}

// A host/stdlib function as a GC object. `upvals` are values the function
// keeps (like Lua C-closure upvalues): traced by the collector and handed
// to `f` on every call, so a native closure never hides a Value from the
// GC inside its Rust captures. Rust-only state (files, cursors) may still be
// captured by `f`; it's dropped when the object is collected.
#[repr(C)] // gc must stay first: the GC reads the header through the object pointer.
pub struct NativeFn {
    pub gc: crate::gc::GcHeader,
    pub upvals: Box<[Value]>,
    pub(crate) f: Box<NativeFnImpl>,
}

// Natives receive the running VM explicitly: (vm, upvals, args).
pub(crate) type NativeFnImpl = dyn Fn(&mut Vm, &[Value], &[Value]) -> VmResult<Vec<Value>>;

impl NativeFn {
    // `self` lives in the GC heap, not in `vm`, so it may be borrowed across
    // the call; see get_cfn for why it stays allocated meanwhile.
    #[inline(always)]
    pub(crate) fn call(&self, vm: &mut Vm, args: &[Value]) -> VmResult<Vec<Value>> {
        (self.f)(vm, &self.upvals, args)
    }
}

// Native functions are userdata-tagged with payload bit 47 set (a bare
// script Proto pointer has it clear; see get_proto_callable).
pub(crate) const NATIVE_BIT: u64 = 1u64 << 47;

#[inline(always)]
pub(crate) fn native_ptr(v: Value) -> Option<*mut NativeFn> {
    if !v.is_userdata() { return None; }
    let raw = v.as_userdata().unwrap() as u64;
    if raw & NATIVE_BIT == 0 { return None; }
    Some((raw & !NATIVE_BIT) as *mut NativeFn)
}

// The reference is valid only while `v` is reachable from a GC root. Every
// dispatcher keeps the callee rooted for the whole call (the caller's
// register window, the host stack, or the running coroutine), so a native
// may run a full collection without freeing itself or its upvalues.
pub(crate) fn get_cfn(v: Value) -> Option<&'static NativeFn> {
    // SAFETY: [proto] frames and callables point at live Protos.
    native_ptr(v).map(|p| unsafe { &*p })
}

pub(crate) fn get_closure(v: Value) -> Option<*const Proto> {
    if v.is_userdata() {
        let raw = v.as_userdata().unwrap() as u64;
        if raw & NATIVE_BIT != 0 { return None; }
        return Some(raw as *const Proto);
    }
    if v.is_closure() {
        let lc = v.as_closure().unwrap() as *const LuaClosure;
        // SAFETY: `v` is a closure value [live].
        return Some(unsafe { (*lc).proto });
    }
    None
}

pub(crate) struct CallableProto {
    pub(crate) proto: *const Proto,
    pub(crate) upvals_ptr: *mut Value,
    pub(crate) upvals_len: usize,
}

pub(crate) fn get_proto_callable(v: Value) -> Option<CallableProto> {
    if v.is_userdata() {
        let raw = v.as_userdata().unwrap() as u64;
        if raw & NATIVE_BIT != 0 { return None; }
        return Some(CallableProto { proto: raw as *const Proto, upvals_ptr: std::ptr::null_mut(), upvals_len: 0 });
    }
    if v.is_closure() {
        let lc = v.as_closure().unwrap().cast::<LuaClosure>();
        // SAFETY: `v` is a closure value [live].
        let (ptr, len) = unsafe { ((*lc).upvals_ptr(), (*lc).nupvals) };
        // SAFETY: `v` is a closure value [live].
        return Some(CallableProto { proto: unsafe { (*lc).proto }, upvals_ptr: ptr, upvals_len: len });
    }
    None
}

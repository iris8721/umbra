use super::*;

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
        let close_key = self.intern("close");
        // The close calls can collect; the error object and key must stay
        // reachable across them.
        self.host_stack.push(err_val);
        self.host_stack.push(close_key);
        macro_rules! replace_err {
            ($e:expr) => {{
                err = $e;
                err_val = match err {
                    VmError::Thrown(v) => v,
                    ref other => self.intern(&other.to_string()),
                };
                let n = self.host_stack.len();
                self.host_stack[n - 2] = err_val;
            }};
        }
        while self.tbc.len() > floor {
            let (reg, boxed) = self.tbc.pop().unwrap();
            if self.poisoned { break; }
            let mut v = self.regs[reg];
            if boxed && v.is_table() {
                v = unsafe { &*(v.as_table().unwrap() as *const Table) }.raw_get(Value::int(1));
            }
            let close = if v.is_table() {
                let t = unsafe { &*(v.as_table().unwrap() as *const Table) };
                let raw = t.raw_get(close_key);
                if !raw.is_nil() || t.metatable.is_none() {
                    raw
                } else {
                    match self.table_index_chain(v, close_key) {
                        Ok(r) => r,
                        Err(e) => { replace_err!(e); continue; }
                    }
                }
            } else if v.is_string() {
                if self.string_lib.is_table() {
                    unsafe { &*(self.string_lib.as_table().unwrap() as *const Table) }.raw_get(close_key)
                } else {
                    Value::nil()
                }
            } else {
                replace_err!(VmError::RuntimeError(
                    format!("attempt to index a {} value", v.type_name())));
                continue;
            };
            if let Err(e) = self.call_value_isolated(close, &[v, err_val]) {
                replace_err!(e);
            }
        }
        self.tbc.truncate(floor);
        self.host_stack.pop();
        self.host_stack.pop();
        err
    }
    // First register above every live frame; scratch space for calls that
    // must not clobber the running function's registers.
    pub(crate) fn scratch_base(&self) -> usize {
        self.frames.iter().map(|f| f.base + unsafe { &*f.proto }.max_regs as usize)
            .max().map(|top| top + 8).unwrap_or(0)
    }

    // Runs `fn_val` in an isolated frame above the active call stack, so a
    // metamethod invocation mid-instruction can't clobber the caller's
    // registers.
    pub fn call_value_isolated(&mut self, fn_val: Value, args: &[Value]) -> VmResult<Vec<Value>> {
        if self.poisoned {
            return Err(VmError::RuntimeError("VM is poisoned by a previous internal error".into()));
        }
        // The frame stores raw pointers into the closure's upvalue vector, not
        // the closure itself, and callers (e.g. umbra_pcall) may hold fn_val
        // nowhere the collector can see — root it for the duration of the call.
        self.host_stack.push(fn_val);
        let result = self.call_value_isolated_inner(fn_val, args);
        self.host_stack.pop();
        result
    }

    pub(crate) fn call_value_isolated_inner(&mut self, fn_val: Value, args: &[Value]) -> VmResult<Vec<Value>> {
        if let Some(cfn) = get_cfn(fn_val) {
            // Same save/restore as run(): the cfn may reenter the API on a
            // different state and leave CURRENT_VM pointing at it.
            let prev_vm = CURRENT_VM.with(|c| c.replace(self as *mut Vm));
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| cfn(args)));
            CURRENT_VM.with(|c| c.set(prev_vm));
            return match result {
                Ok(r) => r,
                Err(payload) => {
                    self.poisoned = true;
                    Err(VmError::RuntimeError(format!("internal error (panic): {}", panic_message(&*payload))))
                }
            };
        }
        if fn_val.is_table() {
            // Op::Call honors __call on tables; pcall/metamethod dispatch must too.
            let mm = self.get_mm(fn_val, "__call");
            if mm.is_nil() {
                return Err(VmError::RuntimeError("attempt to call a table value".into()));
            }
            let mut mm_args = Vec::with_capacity(args.len() + 1);
            mm_args.push(fn_val);
            mm_args.extend_from_slice(args);
            return self.call_value_isolated_inner(mm, &mm_args);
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
    pub(crate) fn run_isolated(&mut self, proto: *const Proto, upvals_ptr: *mut Value, upvals_len: usize, args: &[Value]) -> VmResult<Vec<Value>> {
        let base = self.scratch_base();
        // Marks below the floor belong to the parked frames; only the
        // isolated run's own <close> locals unwind here.
        let tbc_floor = self.tbc.len();
        self.saved_frames.push(std::mem::take(&mut self.frames));
        let needed = base + unsafe { &*proto }.max_regs as usize + 8;
        if needed > self.regs.len() { self.regs.resize(needed + 64, Value::nil()); }
        for (i, &v) in args.iter().enumerate() { self.regs[base + i] = v; }
        if let Err(e) = self.push_frame(proto, upvals_ptr, upvals_len, base, args.len() as u8, 255) {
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

    #[inline(always)]
    pub fn push_frame(&mut self, proto: *const Proto, upvals_ptr: *mut Value, upvals_len: usize, base: usize, nargs: u8, expected: u8) -> VmResult<()> {
        if self.frames.len() >= 200 { return Err(VmError::StackOverflow); }
        let p = unsafe { &*proto };
        let needed = base + p.max_regs as usize + 8;
        if needed > self.regs.len() {
            self.regs.resize(needed + 64, Value::nil());
        }
        let varargs: Box<[Value]> = if p.is_vararg && nargs as usize > p.params as usize {
            let lo = base + p.params as usize;
            let hi = (base + nargs as usize).min(self.regs.len());
            self.regs[lo..hi].to_vec().into_boxed_slice()
        } else {
            Box::new([])
        };
        // Manual push: Vec::push_mut's grow path never inlines and dominated
        let f = Frame { proto, pc: 0, base, expected_results: expected, upvals_ptr, upvals_len, varargs, top: base, callable: Value::nil(), tail: false };
        if self.frames.len() == self.frames.capacity() {
            self.frames.reserve(8);
        }
        unsafe {
            let end = self.frames.as_mut_ptr().add(self.frames.len());
            std::ptr::write(end, f);
            self.frames.set_len(self.frames.len() + 1);
        }
        Ok(())
    }
}

pub type CFunction = Box<dyn Fn(&[Value]) -> VmResult<Vec<Value>>>;

pub(crate) fn get_cfn(v: Value) -> Option<&'static dyn Fn(&[Value]) -> VmResult<Vec<Value>>> {
    if !v.is_userdata() { return None; }
    let raw = v.as_userdata().unwrap() as u64;
    if raw & (1u64 << 47) == 0 { return None; }
    let ptr = (raw & !(1u64 << 47)) as *const CFunction;
    Some(unsafe { (*ptr).as_ref() })
}

pub fn get_closure(v: Value) -> Option<*const Proto> {
    if v.is_userdata() {
        let raw = v.as_userdata().unwrap() as u64;
        if raw & (1u64 << 47) != 0 { return None; }
        return Some(raw as *const Proto);
    }
    if v.is_closure() {
        let lc = v.as_closure().unwrap() as *const LuaClosure;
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
        if raw & (1u64 << 47) != 0 { return None; }
        return Some(CallableProto { proto: raw as *const Proto, upvals_ptr: std::ptr::null_mut(), upvals_len: 0 });
    }
    if v.is_closure() {
        let lc = v.as_closure().unwrap() as *mut LuaClosure;
        let (ptr, len) = unsafe { ((*lc).upvals.as_mut_ptr(), (*lc).upvals.len()) };
        return Some(CallableProto { proto: unsafe { (*lc).proto }, upvals_ptr: ptr, upvals_len: len });
    }
    None
}

pub fn get_cfn_pub(v: Value) -> Option<&'static dyn Fn(&[Value]) -> VmResult<Vec<Value>>> {
    get_cfn(v)
}

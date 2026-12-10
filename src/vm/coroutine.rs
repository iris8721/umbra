use super::*;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CoStatus { Suspended, Running, Dead }

pub struct Coroutine {
    pub regs: Vec<Value>,
    pub frames: Vec<Frame>,
    pub status: CoStatus,
    pub fn_val: Value,
    pub started: bool,
    pub yield_result_base: usize,
    pub yield_nresults: u8,
    // The coroutine's pending <close> marks; swapped in and out of Vm::tbc
    // with its regs/frames on resume.
    pub tbc: Vec<(usize, bool)>,
}

impl Vm {
    pub(crate) fn new_coroutine(&mut self, fn_val: Value, who: &str) -> VmResult<Value> {
        if get_closure(fn_val).is_none() && get_cfn(fn_val).is_none() {
            return Err(VmError::RuntimeError(format!("{who}: expected function")));
        }
        let co = Box::new(Coroutine {
            regs: Vec::new(),
            frames: Vec::with_capacity(8),
            status: CoStatus::Suspended,
            fn_val,
            started: false,
            yield_result_base: 0,
            yield_nresults: 0,
            tbc: Vec::new(),
        });
        let ptr = Box::into_raw(co);
        self.coroutines.push(ptr);
        Ok(Value::coroutine(ptr as *mut u8))
    }

    // Swaps the coroutine's regs/frames in, runs it until it yields, returns
    // or fails, and swaps them back out. Both a yield and a return report Ok.
    pub(crate) fn resume_coroutine(&mut self, co_val: Value, args: &[Value]) -> VmResult<Vec<Value>> {
        if self.poisoned {
            return Err(VmError::RuntimeError("VM is poisoned by a previous internal error".into()));
        }
        let co = unsafe { &mut *(co_val.as_coroutine().unwrap() as *mut Coroutine) };
        match co.status {
            CoStatus::Dead => return Err(VmError::RuntimeError("cannot resume dead coroutine".into())),
            CoStatus::Running => return Err(VmError::RuntimeError("cannot resume non-suspended coroutine".into())),
            CoStatus::Suspended => {}
        }
        co.status = CoStatus::Running;
        std::mem::swap(&mut self.regs, &mut co.regs);
        std::mem::swap(&mut self.frames, &mut co.frames);
        std::mem::swap(&mut self.tbc, &mut co.tbc);
        self.coroutine_depth += 1;

        // A host function can't yield (there's no frame to suspend), so it
        // runs to completion inside this one resume; its results become the
        // coroutine's return values and the coroutine ends dead.
        let setup: VmResult<()> = if !co.started {
            co.started = true;
            if let Some(cfn) = get_cfn(co.fn_val) {
                match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| cfn(args))) {
                    Ok(Ok(vals)) => { self.top_level_results = vals; Ok(()) }
                    Ok(Err(e)) => Err(e),
                    Err(payload) => {
                        self.poisoned = true;
                        Err(VmError::RuntimeError(format!("internal error (panic): {}", panic_message(&*payload))))
                    }
                }
            } else {
                let cp = get_proto_callable(co.fn_val).unwrap();
                let base = 1usize;
                let needed = base + unsafe { &*cp.proto }.max_regs as usize + 8;
                if self.regs.len() < needed { self.regs.resize(needed + 64, Value::nil()); }
                for (i, &v) in args.iter().enumerate() { self.regs[base + i] = v; }
                self.push_frame(cp.proto, cp.upvals_ptr, cp.upvals_len, base, args.len() as u8, 255)
            }
        } else {
            if co.yield_result_base > 0 {
                self.place_results(co.yield_result_base, args.to_vec(), co.yield_nresults);
                co.yield_result_base = 0;
            }
            Ok(())
        };
        let run_result = match setup {
            Ok(()) if !self.frames.is_empty() =>
                match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| self.run_inner())) {
                    Ok(r) => r.map_err(|e| self.enrich_error_line(e)),
                    Err(payload) => {
                        self.poisoned = true;
                        Err(VmError::RuntimeError(format!("internal error (panic): {}", panic_message(&*payload))))
                    }
                },
            Ok(()) => Ok(()),
            // A host-function coroutine that calls yield() can't suspend —
            // there's no frame to park — so report it like any other yield
            // across a C-call boundary.
            Err(VmError::Yield(_)) if self.frames.is_empty() =>
                Err(VmError::RuntimeError("attempt to yield across a C-call boundary".into())),
            Err(e) => Err(e),
        };
        let co_results = std::mem::take(&mut self.top_level_results);
        // A dead coroutine's frames are dropped below; run their pending
        // <close> locals while they're still swapped in.
        let run_result = match run_result {
            Err(e @ VmError::Yield(_)) => Err(e),
            Err(e) => Err(self.unwind_closes(e, 0)),
            ok => ok,
        };
        self.coroutine_depth -= 1;
        std::mem::swap(&mut self.regs, &mut co.regs);
        std::mem::swap(&mut self.frames, &mut co.frames);
        std::mem::swap(&mut self.tbc, &mut co.tbc);

        match run_result {
            Err(VmError::Yield(values)) => {
                co.status = CoStatus::Suspended;
                capture_yield_site(co);
                Ok(values)
            }
            other => {
                co.status = CoStatus::Dead;
                co.regs = Vec::new();
                co.frames = Vec::new();
                other.map(|_| co_results)
            }
        }
    }
}

pub(crate) fn capture_yield_site(co: &mut Coroutine) {
    if let Some(frame) = co.frames.last() {
        if frame.pc > 0 {
            let instr = unsafe { (&(*frame.proto).code)[frame.pc - 1] };
            co.yield_result_base = frame.base + ia(instr) as usize;
            let call_c = ic(instr);
            co.yield_nresults = if call_c == 0 { 255 } else { (call_c - 1) as u8 };
        }
    }
}

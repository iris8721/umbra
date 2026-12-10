//! Coroutine objects and resume/yield.

use super::*;

// Normal: the coroutine resumed another one and is waiting for it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CoStatus { Suspended, Running, Normal, Dead }

// A GC object: reachable only through references (a running or normal
// coroutine is rooted via Vm::co_stack), its stack traced while reachable,
// and freed once unreachable.
#[repr(C)] // gc must stay first: the GC reads the header through the object pointer.
pub struct Coroutine {
    pub gc: crate::gc::GcHeader,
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
        let ptr = self.gc.new_obj(Coroutine {
            gc: crate::gc::GcHeader::new(crate::gc::GcKind::Coroutine),
            regs: Vec::new(),
            frames: Vec::with_capacity(8),
            status: CoStatus::Suspended,
            fn_val,
            started: false,
            yield_result_base: 0,
            yield_nresults: 0,
            tbc: Vec::new(),
        });
        Ok(Value::coroutine(ptr))
    }

    // Swaps the coroutine's regs/frames in, runs it until it yields, returns
    // or fails, and swaps them back out. Both a yield and a return report Ok.
    pub(crate) fn resume_coroutine(&mut self, co_val: Value, args: &[Value]) -> VmResult<Vec<Value>> {
        if self.poisoned {
            return Err(VmError::RuntimeError("VM is poisoned by a previous internal error".into()));
        }
        let co_ptr = co_val.as_coroutine().unwrap().cast::<Coroutine>();
        // SAFETY: `co_val` is a live coroutine (the caller roots it). While it
        // runs, other code reaches it only through co_stack's raw pointer, to
        // set its status (set_status), never through a reference.
        let co = unsafe { &mut *co_ptr };
        match co.status {
            CoStatus::Dead => return Err(VmError::RuntimeError("cannot resume dead coroutine".into())),
            CoStatus::Running | CoStatus::Normal =>
                return Err(VmError::RuntimeError("cannot resume non-suspended coroutine".into())),
            CoStatus::Suspended => {}
        }
        self.enter_c()?;
        let resumer = self.co_stack.last().copied();
        set_status(resumer, CoStatus::Normal);
        co.status = CoStatus::Running;
        self.co_stack.push(co_ptr);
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
                match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| cfn.call(self, args))) {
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
                let needed = base + args.len() + 8;
                let placed = if self.regs.len() < needed { self.grow_regs(needed) } else { Ok(()) };
                placed.and_then(|()| {
                    self.regs[base..base + args.len()].copy_from_slice(args);
                    self.push_frame(cp.proto, cp.upvals_ptr, cp.upvals_len, base, args.len(), 255)
                })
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
                match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| self.run_inner_floor(0))) {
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
        self.co_stack.pop();
        set_status(resumer, CoStatus::Running);
        self.c_depth -= 1;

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
                co.fn_val = Value::nil();
                other.map(|_| co_results)
            }
        }
    }
}

// The status of a coroutine on co_stack, written through its raw pointer:
// its own resume_coroutine call holds a reference to it further up.
fn set_status(co: Option<*mut Coroutine>, status: CoStatus) {
    // SAFETY: co_stack entries are live coroutines (rooted while resumed).
    if let Some(co) = co { unsafe { (*co).status = status; } }
}

#[expect(clippy::cast_possible_truncation, reason = "operands decode from compiler-validated bytecode: counts fit in u8 and jumps stay in the code")]
pub(crate) fn capture_yield_site(co: &mut Coroutine) {
    if let Some(frame) = co.frames.last()
        && frame.pc > 0 {
            let instr = frame.proto().code[frame.pc - 1];
            co.yield_result_base = frame.base + ia(instr);
            let call_c = ic(instr);
            co.yield_nresults = if call_c == 0 { 255 } else { (call_c - 1) as u8 };
        }
}

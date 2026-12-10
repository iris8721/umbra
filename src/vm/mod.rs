//! The virtual machine: the `Vm` state, heap object access and the dispatch
//! loop (`interp.rs`, plus `threaded.rs` on optimized x86_64 builds).
//!
//! # Safety invariants
//!
//! The VM's raw pointers are dereferenced in a few accessors, which rely on
//! these invariants:
//!
//! - Heap values. A `Value` tagged as a heap kind (string, bytes, table,
//!   closure, cell, coroutine, big int, native function) points at an
//!   object of that kind allocated by this VM's `Gc` (`#[repr(C)]`,
//!   `GcHeader` first). The collector frees only objects unreachable from
//!   the roots (registers, frames, globals, the host stack, the registry,
//!   pinned values), so a value read from a root, an argument slice, a
//!   reachable table or a reachable closure is live while it is in use. A
//!   table's metatable and its `TableKey::Str` keys are traced the same way.
//! - Heap access. `Value::obj`/`obj_mut` (and `as_str`, `table_ref`,
//!   `table_mut`, `Table::meta`) turn such a value into a reference whose
//!   lifetime is not tied to anything, since a `Value` is a plain bit
//!   pattern. Callers use each reference for one expression or a short
//!   block: never across a collection that could free the object, and a
//!   `&mut` never alongside another reference to the same object. The VM
//!   is single-threaded and table operations do not re-enter it, so this
//!   holds as long as no reference is kept across a call into the VM.
//! - Protos. `Frame::proto` and every callable's proto point at Protos
//!   owned by `Vm::owned_protos` (boxed, kept for the VM's lifetime) or
//!   nested in one, so `Frame::proto()` hands out `&'a Proto` for any `'a`
//!   within the VM's life. `Frame::upvals_ptr` points at the running
//!   closure's `upvals_len` upvalue slots, live while its frame is.
//! - Bytecode. Only the compiler produces bytecode, and it keeps register
//!   operands below the proto's `max_regs`, constant, proto and upvalue
//!   indices within their tables, and jump targets inside the code.
//!   `push_frame` grows `regs` to cover `base + max_regs` before a frame
//!   runs, so the dispatch loops' unchecked register, constant and
//!   instruction accesses stay in bounds.
//! - Frames. A `&mut Frame` derived from `frames.last_mut()` stays valid
//!   until `frames` is pushed to or popped; code holding one re-derives it
//!   after any call that can do either.

use std::cell::Cell;
use std::collections::HashMap;
use crate::chunk::{Const, Op, Proto, StrConst, ia, ib, ic, ibx, isbx, iop, ici, is_rk, rk_idx};
use crate::gc::{Gc, GcColor};
use crate::value::Value;

mod call;
mod coroutine;
mod debuginfo;
mod error;
mod meta;
mod object;
mod ops;

pub(crate) use call::*;
pub(crate) use coroutine::*;
pub(crate) use debuginfo::*;
pub(crate) use error::*;
pub(crate) use object::*;
pub(crate) use ops::*;

// Process-wide VM identities: per-Proto caches are tagged with the id of
// the VM that filled them. An address would be reused by a later VM
// allocated in the same place and hand it the dead VM's heap pointers.
static NEXT_VM_ID: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(1);

// Caps any single allocation a script can request (string.rep/format, table
// range ops) — an allocator failure on an oversized request aborts the
// process unconditionally and can't be caught, unlike a normal panic.
pub(crate) const MAX_ALLOC_LEN: usize = 64 * 1024 * 1024;

// Receives each `print` line and `io.write` chunk instead of stdout.
pub(crate) type PrintHook = Box<dyn FnMut(&str)>;

pub struct Frame {
    pub proto: *const Proto,
    pub pc: usize,
    pub base: usize,
    pub expected_results: u8,
    pub upvals_ptr: *mut Value,
    pub upvals_len: usize,
    pub varargs: Box<[Value]>,
    pub top: usize,
    // The callee value, rooted for the GC. Normal calls leave it nil — the
    // caller's register window already roots the function — but a tail call
    // overwrites that window with the new arguments, so the reused frame
    // must hold the closure itself or its upvalues could be collected.
    pub callable: Value,
    // Set when a tail call reused this frame: the traceback prints
    // "(...tail calls...)" for the frames it replaced.
    pub tail: bool,
    // Pushed by call_fresh (entered from native code, not a call
    // instruction): tracebacks don't name it after the caller's call site.
    pub fresh: bool,
}

impl Frame {
    // The running function's proto (Protos outlive every frame, see the
    // module docs).
    #[inline(always)]
    pub(crate) fn proto<'a>(&self) -> &'a Proto {
        // SAFETY: frame protos are owned by the VM for its whole lifetime.
        unsafe { &*self.proto }
    }

    // Upvalue slot `i` of the running closure; None when out of range.
    #[inline(always)]
    pub(crate) fn upval<'a>(&self, i: usize) -> Option<&'a mut Value> {
        // SAFETY: `upvals_ptr` points at `upvals_len` slots of the running
        // closure, which its caller keeps reachable while this frame runs.
        (i < self.upvals_len).then(|| unsafe { &mut *self.upvals_ptr.add(i) })
    }
}

pub struct Vm {
    pub(crate) regs: Vec<Value>,
    pub(crate) frames: Vec<Frame>,
    pub globals: Table,
    // Bumped on every globals write; GetGlobal callsite caches key on it.
    pub(crate) globals_gen: u64,
    pub(crate) string_cache: FxMap<String, Value>,
    // Interned string constants resolved from live Protos; rooted for the
    // VM's lifetime so the per-constant cache in StrConst can never dangle.
    pub(crate) const_strings: Vec<Value>,
    pub top_level_results: Vec<Value>,
    pub gc: Gc,
    // Every Proto this VM runs is owned here for the VM's lifetime: script
    // functions are raw pointers into their Proto tree.
    #[expect(clippy::vec_box, reason = "closures hold raw pointers to these Protos; boxing keeps their addresses stable as the Vec grows")]
    pub owned_protos: Vec<Box<crate::chunk::Proto>>,
    pub string_lib: Value,
    pub bytes_lib: Value,
    // Unique id (never reused, unlike the VM's address) keying per-Proto caches.
    pub(crate) id: usize,
    // Natives created while the stdlib is being opened are pinned (rooted
    // for the VM's lifetime): stdlib functions may hold each other in Rust
    // captures, which the collector can't see.
    pub(crate) pin_natives: bool,
    pub(crate) pinned: Vec<Value>,
    // Coroutines currently resumed (innermost last): status running or
    // normal. Rooted; suspended coroutines are reachable only by reference.
    pub(crate) co_stack: Vec<*mut Coroutine>,
    // Nested Rust-level re-entries in progress (see MAX_C_DEPTH).
    pub(crate) c_depth: u32,
    // Values the embedding host holds on its API stack; rooted like registers.
    pub host_stack: Vec<Value>,
    pub(crate) print_hook: Option<PrintHook>,
    // Set after a caught panic; further execution is refused rather than risk
    // UB from continuing on possibly-inconsistent GC/register/frame state.
    pub poisoned: bool,
    // Captured when an error is first enriched (frames still intact), so
    // debug.traceback can report it later even after the stack has unwound.
    pub last_traceback: Option<String>,
    // Host-set instruction budget for bounding a runaway script; 0 = unlimited.
    // Not script-settable — only the embedder (via the C API) controls this.
    pub step_limit: u64,
    pub step_count: u64,
    pub loaded_modules: FxMap<String, Value>,
    // Frame stacks parked by run_isolated while a nested isolated call
    // (metamethod, pcall target, __gc) runs; their varargs must stay
    // reachable to the collector.
    pub(crate) saved_frames: Vec<Vec<Frame>>,
    // Registers marked to-be-closed by Op::Tbc, innermost last: (absolute
    // register index, boxed flag). Op::TbcPop drops the newest mark on a
    // normal scope exit; unwind_closes drains the rest when an error
    // discards frames. Kept off Frame so the hot call path stays small.
    pub(crate) tbc: Vec<(usize, bool)>,
    pub(crate) coroutine_depth: usize,
    // "__index"/"__newindex", interned once (rooted in const_strings) so the
    // metamethod fallbacks skip a string-cache hash per lookup.
    pub(crate) k_index: Value,
    pub(crate) k_newindex: Value,
    // Frame depth at which a Return ends run_inner (call_fresh); 0 = run
    // until the frame stack empties. fresh_nres is the returning call's
    // result count.
    pub(crate) fresh_floor: usize,
    pub(crate) fresh_nres: usize,
    // What getmetatable reports for strings: `{ __index = string }`. Strings
    // index the library directly (the VM special-cases their method lookup);
    // this table exists only to be returned, and is rooted here.
    pub(crate) string_meta: Value,
    // Index into host_stack where the running C function's arguments begin
    // (Lua-style frame base for the C API's stack indices).
    pub(crate) api_base: usize,
    // Values the Rust embedding API holds through handles; rooted.
    pub(crate) registry: std::rc::Rc<crate::embed::Registry>,
    // Modules whose chunk is currently running: a require that finds its
    // own name here is a cycle.
    pub(crate) require_loading: Vec<String>,
    // math.random's splitmix64 state; per VM so scripts in different VMs
    // (or a reseed in one) never affect each other's sequences.
    pub(crate) rng_state: u64,
    // An error raised inside the threaded handler chain, which returns
    // only a status code (see threaded.rs).
    #[cfg(umbra_threaded)]
    pub(crate) th_err: Option<VmError>,
}

impl Drop for Vm {
    fn drop(&mut self) {
        self.gc.free_all();
    }
}

impl Vm {
    pub(crate) fn new() -> Self {
        Self::new_inner(None)
    }

    pub(crate) fn new_inner(print_hook: Option<PrintHook>) -> Self {
        let mut vm = Vm {
            regs: vec![Value::nil(); 256],
            frames: Vec::with_capacity(200),
            globals: Table::new(),
            globals_gen: 0,
            string_cache: FxMap::default(),
            const_strings: Vec::new(),
            top_level_results: Vec::new(),
            gc: Gc::new(),
            owned_protos: Vec::new(),
            id: NEXT_VM_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
            pin_natives: false,
            pinned: Vec::new(),
            co_stack: Vec::new(),
            c_depth: 0,
            string_lib: Value::nil(),
            bytes_lib: Value::nil(),
            string_meta: Value::nil(),
            host_stack: Vec::with_capacity(32),
            api_base: 0,
            registry: Default::default(),
            print_hook,
            rng_state: 6_364_136_223_846_793_005,
            poisoned: false,
            last_traceback: None,
            step_limit: 0,
            step_count: 0,
            loaded_modules: FxMap::default(),
            require_loading: Vec::new(),
            saved_frames: Vec::new(),
            tbc: Vec::new(),
            coroutine_depth: 0,
            k_index: Value::nil(),
            k_newindex: Value::nil(),
            fresh_floor: 0,
            fresh_nres: 0,
            #[cfg(umbra_threaded)]
            th_err: None,
        };
        vm.k_index = vm.intern("__index");
        vm.const_strings.push(vm.k_index);
        vm.k_newindex = vm.intern("__newindex");
        vm.const_strings.push(vm.k_newindex);
        vm.register_stdlib();
        vm
    }

    pub(crate) fn intern(&mut self, s: &str) -> Value {
        if let Some(&v) = self.string_cache.get(s) { return v; }
        let ptr = self.gc.new_string(s.as_bytes());
        let v = Value::string(ptr);
        self.string_cache.insert(s.to_owned(), v);
        v
    }

    // GC-registered but not interned/deduplicated by content like intern():
    // computed/throwaway strings shouldn't pay a cache lookup+clone each.
    pub(crate) fn alloc_str(&mut self, s: &str) -> Value {
        Value::string(self.gc.new_string(s.as_bytes()))
    }

    pub(crate) fn alloc_bytes(&mut self, data: Box<[u8]>) -> Value {
        let len = data.len();
        Value::bytes(self.gc.new_obj(RtBytes { gc: crate::gc::GcHeader::new(crate::gc::GcKind::Bytes), len, data }))
    }

    // print/io.write go through the host's hook when one is set, else stdout.
    pub(crate) fn emit_line(&mut self, line: &str, newline: bool) {
        if let Some(hook) = &mut self.print_hook {
            hook(line);
        } else if newline {
            println!("{line}");
        } else {
            use std::io::Write;
            print!("{line}");
            let _ = std::io::stdout().flush();
        }
    }

    /// The only correct way to box an arbitrary i64: Value::int() alone
    /// truncates anything outside INLINE_INT_MIN..=INLINE_INT_MAX.
    #[inline(always)]
    pub(crate) fn make_int(&mut self, n: i64) -> Value {
        if (crate::value::INLINE_INT_MIN..=crate::value::INLINE_INT_MAX).contains(&n) {
            return Value::int(n);
        }
        self.make_bigint(n)
    }

    #[cold]
    #[inline(never)]
    pub(crate) fn make_bigint(&mut self, n: i64) -> Value {
        let ptr = self.gc.new_obj(GcBigInt { gc: crate::gc::GcHeader::new(crate::gc::GcKind::BigInt), n });
        Value::bigint(ptr)
    }

    pub(crate) fn num_value(&mut self, n: Num) -> Value {
        match n {
            Num::Int(i) => self.make_int(i),
            Num::Float(f) => Value::float(f),
        }
    }

    // resume() swaps a coroutine's regs into self.regs for its run, so the live
    // state at any moment is split between self.regs and every other coroutine's
    // parked regs — missing the latter frees values a suspended coroutine still holds.
    //
    // Registers are rooted up to the deepest frame's extent; frame.top can
    // reach past base + max_regs after a multi-value call or `...` spill,
    // and those results are still live until the next instruction consumes
    // them. Everything above that extent is dead and is cleared here (like
    // Lua clearing the unused part of a thread's stack): a stale register
    // that isn't scanned may point at an object this cycle frees, and a
    // later, deeper frame layout (an isolated call's scratch gap, a parked
    // coroutine stack, which is traced whole) would then hand the collector
    // a dangling pointer.
    pub(crate) fn gc_roots(&mut self) -> Vec<Value> {
        let reg_top = self.frames.iter().map(|f| {
            (f.base + f.proto().max_regs as usize).max(f.top)
        }).max().unwrap_or(0).min(self.regs.len());
        self.regs[reg_top..].fill(Value::nil());
        let mut roots: Vec<Value> = self.regs[..reg_top].to_vec();
        // Varargs are copied out of the register window into the frame, so
        // they need their own scan — nothing else references them. The
        // callable is rooted for tail calls, which overwrite the caller's
        // register window (and with it the only other reference).
        for f in self.frames.iter().chain(self.saved_frames.iter().flatten()) {
            roots.extend(f.varargs.iter().copied());
            roots.push(f.callable);
        }
        roots.extend(self.globals.array.iter().copied());
        // globals isn't a GC object, so propagate_table never sees it: root
        // its hash keys (strings keep the key's pointer alive) and values.
        for (k, v) in self.globals.hash.iter() {
            match k {
                TableKey::Str(p) => roots.push(Value::string(*p)),
                TableKey::Ptr(bits) => roots.push(Value::from_raw(*bits)),
                _ => {}
            }
            roots.push(*v);
        }
        if let Some(mt) = self.globals.metatable {
            roots.push(Value::table(mt.cast::<u8>()));
        }
        roots.extend(self.host_stack.iter().copied());
        roots.extend(self.const_strings.iter().copied());
        roots.extend(self.loaded_modules.values().copied());
        roots.push(self.string_lib);
        roots.push(self.bytes_lib);
        roots.push(self.string_meta);
        roots.extend(self.pinned.iter().copied());
        self.registry.extend_roots(&mut roots);
        // A running coroutine's struct holds its resumer's parked stack.
        for &ptr in &self.co_stack {
            roots.push(Value::coroutine(ptr.cast::<u8>()));
        }
        for &(ptr, gc_fn) in self.gc.pending_finalizers.iter().chain(&self.gc.running_finalizers) {
            roots.push(Value::table(ptr as *mut u8));
            roots.push(gc_fn);
        }
        roots
    }
    // One incremental step, called from 'outer's top when a checkpoint fires.
    // Roots are gathered only for the phases that need them (cycle start and
    // the atomic step) so ordinary propagate/sweep steps stay cheap.
    pub(crate) fn gc_step(&mut self) {
        let roots = if self.gc.needs_roots() { Some(self.gc_roots()) } else { None };
        self.gc.step(roots, &mut self.string_cache, false);
    }

    // Run the state machine to Pause with an unbounded budget — a
    // stop-the-world collection on demand. Steps taken here are forced, so
    // they don't count toward the max-pause accounting.
    pub(crate) fn gc_full_cycle(&mut self) {
        loop {
            let roots = if self.gc.needs_roots() { Some(self.gc_roots()) } else { None };
            self.gc.step(roots, &mut self.string_cache, true);
            if self.gc.phase() == crate::gc::GcPhase::Pause { break; }
        }
    }

    // Runs the __gc callbacks the last completed cycle queued. A collection
    // triggered from inside a finalizer (or any nested collect while
    // finalizers are draining) must not drain the queue itself: that would
    // recurse on the Rust stack without bound. The outermost caller drains
    // iteratively instead.
    pub(crate) fn run_pending_finalizers(&mut self) {
        if !self.gc.running_finalizers.is_empty() { return; }
        let batch = std::mem::take(&mut self.gc.pending_finalizers);
        if batch.is_empty() { return; }
        // Kept in running_finalizers (a root) while they run: a nested
        // collection from inside one finalizer must not sweep the others.
        self.gc.running_finalizers.extend(batch);
        let mut i = 0;
        while i < self.gc.running_finalizers.len() {
            let (ptr, gc_fn) = self.gc.running_finalizers[i];
            let _ = self.call_value_isolated(gc_fn, &[Value::table(ptr as *mut u8)]);
            i += 1;
        }
        self.gc.running_finalizers.clear();
    }

    // Full collection: finish any in-flight cycle, run a fresh one to
    // completion, drain the finalizers it queued, then collect once more so
    // objects the finalizers released are reclaimed too.
    pub(crate) fn gc_collect(&mut self) {
        self.gc_full_cycle();
        self.run_pending_finalizers();
        self.gc_full_cycle();
    }

    // Chunks run in an isolated frame, so a host calling back into the VM
    // from inside a registered function can't collide with the running
    // script. The Proto is owned here for the VM's lifetime so raw closure
    // pointers into it stay valid after the caller's source/AST is gone.
    pub(crate) fn exec_owned(&mut self, proto: Proto) -> VmResult<Vec<Value>> {
        let boxed = Box::new(proto);
        let ptr: *const Proto = &*boxed;
        self.owned_protos.push(boxed);
        self.enter_c().map_err(thrown_to_runtime)?;
        let r = self.run_isolated(ptr, std::ptr::null_mut(), 0, &[]);
        self.c_depth -= 1;
        r.map_err(thrown_to_runtime)
    }

    pub(crate) fn run(&mut self) -> VmResult<()> {
        if self.poisoned {
            return Err(VmError::RuntimeError("VM is poisoned by a previous internal error".into()));
        }
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| self.run_inner_floor(0)));
        match result {
            Ok(Ok(())) => Ok(()),
            Ok(Err(e)) => Err(self.enrich_error_line(e)),
            Err(payload) => {
                self.poisoned = true;
                Err(VmError::RuntimeError(format!("internal error (panic): {}", panic_message(&*payload))))
            }
        }
    }

    pub(crate) fn register_stdlib(&mut self) {
        self.pin_natives = true;
        crate::stdlib::base::open(self);
        crate::stdlib::coroutine::open(self);
        crate::stdlib::string::open(self);
        crate::stdlib::bytes::open(self);
        crate::stdlib::math::open(self);
        crate::stdlib::table::open(self);
        crate::stdlib::io::open(self);
        crate::stdlib::os::open(self);
        crate::stdlib::utf8::open(self);
        crate::stdlib::debug::open(self);
        self.pin_natives = false;
    }

    pub(crate) fn set_global_cfn(&mut self, name: &str, f: impl Fn(&mut Vm, &[Value]) -> VmResult<Vec<Value>> + 'static) {
        let v = self.make_cfn_val(f);
        self.set_global(name, v);
    }

    // A GC-managed native function (see NativeFn); bit 47 of the payload
    // marks it as native rather than a bare Proto pointer.
    pub(crate) fn make_cfn_val(&mut self, f: impl Fn(&mut Vm, &[Value]) -> VmResult<Vec<Value>> + 'static) -> Value {
        self.make_native_closure(Vec::new(), move |vm, _, args| f(vm, args))
    }

    // A native closure: `f(vm, upvals, args)`. Values the function needs to
    // keep belong in `upvals` (traced by the collector), never in `f`'s own
    // captures. The result is collectable like any other function, so it
    // must be stored somewhere reachable before the next collection.
    pub(crate) fn make_native_closure(&mut self, upvals: Vec<Value>, f: impl Fn(&mut Vm, &[Value], &[Value]) -> VmResult<Vec<Value>> + 'static) -> Value {
        let ptr = self.gc.new_obj(NativeFn {
            gc: crate::gc::GcHeader::new(crate::gc::GcKind::Native),
            upvals: upvals.into_boxed_slice(),
            f: Box::new(f),
        });
        let v = Value::userdata((ptr as u64 | NATIVE_BIT) as *mut u8);
        if self.pin_natives { self.pinned.push(v); }
        v
    }

    // A new empty table owned by this VM's collector. Like any fresh object
    // it must be stored somewhere reachable before the next collection.
    pub(crate) fn new_table(&mut self) -> Value {
        Value::table(self.gc.new_table())
    }

    // Host-only instruction budget (0 = unlimited); resets the count.
    pub(crate) fn set_step_limit(&mut self, limit: u64) {
        self.step_limit = limit;
        self.step_count = 0;
    }

    // Host-only hard ceiling on live GC-tracked objects (0 = unlimited);
    // still exceeding it after a collection is an error.
    pub(crate) fn set_max_objects(&mut self, limit: usize) {
        self.gc.max_objects = limit;
    }

    pub(crate) fn set_global(&mut self, name: &str, v: Value) {
        let k = self.intern(name);
        self.globals.raw_set(k, v, &mut self.gc);
        self.globals_gen += 1;
    }

    pub(crate) fn get_global(&mut self, name: &str) -> Value {
        let k = self.intern(name);
        self.globals.raw_get(k)
    }
}

// The dispatch loop is textually part of this module rather than a child
// module: rustc splits codegen units along module lines, and run_inner's
// machine code depends on sharing one with the Vm core it calls into (GC
// checkpoints, make_int). As a separate module
// the for-loop, call and table benchmarks ran 5-30% slower.
include!("interp.rs");
// Tail-call threaded dispatch over the same instruction set; the match
// loop stays as its fallback for everything off the fast paths.
#[cfg(umbra_threaded)]
include!("threaded.rs");

#[cfg(test)]
mod tests {
    use super::*;

    // Per-Proto caches are keyed by VM id: one Proto tree run by several VMs
    // (each owning its own copy) must never hand one VM another's pointers.
    #[test]
    fn protos_shared_across_vms_stay_valid() {
        let src = r#"
let key = "a-constant-string-key-xyz"
let t = {}
t[key] = 42
assert(t["a-constant-string-key-xyz"] == 42 and type(print) == "function")
"#;
        let (block, errs) = crate::parser::parse(src);
        assert!(errs.is_empty());
        let proto = crate::compiler::compile(block, None).unwrap();
        for _ in 0..4 {
            let mut vm = Vm::new();
            vm.exec_owned(proto.clone()).unwrap();
            let junk: Vec<Vec<u8>> = (0..5000).map(|i| vec![0xAB; 32 + i % 200]).collect();
            std::hint::black_box(&junk);
        }
    }
}

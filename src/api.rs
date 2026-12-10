//! The C API, declared in the generated `umbra.h`: a Lua-style value stack
//! per state. Every function taking a `*mut UmbraState` requires a live
//! pointer from [`umbra_newstate`] (or the one a registered C function
//! receives), used from one thread at a time.

#![expect(non_snake_case, reason = "`U` is the Lua-style state pointer name throughout the C API")]

use std::ffi::{c_char, c_double, c_int, CStr};
use crate::vm::{Vm, VmError, VmResult};
use crate::value::Value;

/// An interpreter state for the C API (`umbra_State` in umbra.h).
// The host's value stack and C-call frame base live on the Vm
// (vm.host_stack, vm.api_base) so the collector sees the stack as a root.
// Transparent over the Vm: a registered C function receives a state pointer
// derived from the `&mut Vm` its native wrapper was handed, so re-entering
// the API from it reborrows that borrow instead of aliasing it.
#[repr(transparent)]
pub struct UmbraState {
    vm: Vm,
}

/// Callback ABI: receives the state, reads args via umbra_to*, pushes results
/// via umbra_push*, returns the number of results (negative = error).
pub type UmbraCFunction = Option<unsafe extern "C" fn(*mut UmbraState) -> c_int>;

/// Status codes returned by umbra_dostring and umbra_pcall.
#[repr(C)]
pub enum UmbraStatus {
    /// Success.
    Ok = 0,
    /// A runtime error; the error value is on the stack.
    RuntimeError = 1,
    /// A syntax or compile error; the message is on the stack.
    SyntaxError = 2,
}

/// umbra_type: nil.
pub const UMBRA_TNIL: c_int = 0;
/// umbra_type: boolean.
pub const UMBRA_TBOOLEAN: c_int = 1;
/// umbra_type: integer.
pub const UMBRA_TINTEGER: c_int = 2;
/// umbra_type: float.
pub const UMBRA_TFLOAT: c_int = 3;
/// umbra_type: string.
pub const UMBRA_TSTRING: c_int = 4;
/// umbra_type: table.
pub const UMBRA_TTABLE: c_int = 5;
/// umbra_type: function, or any other value (bytes).
pub const UMBRA_TFUNCTION: c_int = 6;
/// umbra_type: coroutine.
pub const UMBRA_TCOROUTINE: c_int = 7;

impl UmbraState {
    fn new_inner() -> Self {
        UmbraState { vm: Vm::new() }
    }

    fn stack(&self) -> &Vec<Value> { &self.vm.host_stack }
    fn stack_mut(&mut self) -> &mut Vec<Value> { &mut self.vm.host_stack }

    #[expect(clippy::cast_sign_loss, reason = "idx is checked positive or negative before each conversion")]
    fn abs_idx(&self, idx: c_int) -> Option<usize> {
        let len = self.stack().len();
        if idx > 0 {
            let i = self.vm.api_base + (idx as usize - 1);
            if i < len { Some(i) } else { None }
        } else if idx < 0 {
            let i = len.cast_signed() + idx as isize;
            if i >= self.vm.api_base.cast_signed() { Some(i.cast_unsigned()) } else { None }
        } else {
            None
        }
    }

    fn get(&self, idx: c_int) -> Value {
        self.abs_idx(idx).map(|i| self.stack()[i]).unwrap_or(Value::nil())
    }

    fn push_error(&mut self, msg: &str) -> c_int {
        let v = self.vm.intern(msg);
        self.stack_mut().push(v);
        UmbraStatus::RuntimeError as c_int
    }

    fn push_status_error(&mut self, msg: &str, status: UmbraStatus) -> c_int {
        let v = self.vm.intern(msg);
        self.stack_mut().push(v);
        status as c_int
    }

    // A thrown error object keeps its identity for the host (like Lua's
    // lua_pcall leaving the error value on the stack); other errors are
    // pushed as message strings.
    fn push_vm_error(&mut self, e: VmError) -> c_int {
        match e {
            VmError::Thrown(v) => {
                self.stack_mut().push(v);
                UmbraStatus::RuntimeError as c_int
            }
            other => self.push_error(&other.to_string()),
        }
    }
}

/// The C string at `s`, lossily decoded; None for NULL.
///
/// # Safety
/// `s` must be NULL or point to a NUL-terminated string that outlives `'a`.
unsafe fn cstr<'a>(s: *const c_char) -> Option<std::borrow::Cow<'a, str>> {
    // SAFETY: `s` is non-null and NUL-terminated (this function's contract).
    if s.is_null() { None } else { Some(unsafe { CStr::from_ptr(s) }.to_string_lossy()) }
}

/// Create a new state with the standard library loaded.
/// Native stack: each nested re-entry (pcall, metamethod, tostring, require,
/// sort comparator, coroutine resume, umbra_pcall from a C function) uses a
/// few KiB of the calling thread's stack, and nesting is capped at 200 levels
/// (deeper is a catchable "C stack overflow" error): about 600 KiB in a
/// release build, several times that in a debug build. Run the VM on a thread
/// with at least 1 MiB of stack (more for debug builds or deep host frames).
#[unsafe(no_mangle)]
pub extern "C" fn umbra_newstate() -> *mut UmbraState {
    Box::into_raw(Box::new(UmbraState::new_inner()))
}

/// Destroy a state and free everything it owns.
///
/// # Safety
/// `U` must be a live state from umbra_newstate (or the one a registered C function receives), used from one thread at a time. The state must not be used afterwards.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn umbra_close(U: *mut UmbraState) {
    // SAFETY: `U` came from umbra_newstate's Box::into_raw and is not used again (contract).
    if !U.is_null() { unsafe { drop(Box::from_raw(U)); } }
}

/// Number of values on the stack in the current C-call frame.
///
/// # Safety
/// `U` must be a live state from umbra_newstate (or the one a registered C function receives), used from one thread at a time.
#[unsafe(no_mangle)]
#[expect(clippy::cast_possible_truncation, clippy::cast_possible_wrap, reason = "the host stack is capped at api_base + MAX_ALLOC_LEN slots, far below c_int::MAX")]
pub unsafe extern "C" fn umbra_gettop(U: *const UmbraState) -> c_int {
    // SAFETY: `U` is a live state (this function's contract).
    let s = unsafe { &*U };
    s.stack().len().saturating_sub(s.vm.api_base) as c_int
}

/// Set the stack top: idx >= 0 grows with nils (clamped), idx < 0 pops.
///
/// # Safety
/// `U` must be a live state from umbra_newstate (or the one a registered C function receives), used from one thread at a time.
#[unsafe(no_mangle)]
#[expect(clippy::cast_sign_loss, reason = "idx is checked positive before the conversion")]
pub unsafe extern "C" fn umbra_settop(U: *mut UmbraState, idx: c_int) {
    // SAFETY: `U` is a live state (this function's contract).
    let s = unsafe { &mut *U };
    let api_base = s.vm.api_base;
    if idx >= 0 {
        // Clamped: an extreme idx would otherwise force a multi-GB allocation abort.
        let new_len = (api_base + idx as usize).min(api_base + crate::vm::MAX_ALLOC_LEN);
        s.stack_mut().resize(new_len, Value::nil());
    } else {
        let new_len = (s.stack().len().cast_signed() + idx as isize).max(api_base.cast_signed()).cast_unsigned();
        s.stack_mut().truncate(new_len);
    }
}

/// Pop n values from the stack.
///
/// # Safety
/// `U` must be a live state from umbra_newstate (or the one a registered C function receives), used from one thread at a time.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn umbra_pop(U: *mut UmbraState, n: c_int) {
    if n <= 0 { return; }
    // SAFETY: `U` is a live state (this function's contract).
    unsafe { umbra_settop(U, -n); }
}

/// Push nil (the `none` value). Stack: +1.
///
/// # Safety
/// `U` must be a live state from umbra_newstate (or the one a registered C function receives), used from one thread at a time.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn umbra_pushnil(U: *mut UmbraState) {
    // SAFETY: `U` is a live state (this function's contract).
    unsafe { (*U).stack_mut().push(Value::nil()); }
}

/// Push a float. Stack: +1.
///
/// # Safety
/// `U` must be a live state from umbra_newstate (or the one a registered C function receives), used from one thread at a time.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn umbra_pushnumber(U: *mut UmbraState, n: c_double) {
    // SAFETY: `U` is a live state (this function's contract).
    unsafe { (*U).stack_mut().push(Value::float(n)); }
}

/// Push an integer (heap-boxed if outside the 48-bit inline range). Stack: +1.
///
/// # Safety
/// `U` must be a live state from umbra_newstate (or the one a registered C function receives), used from one thread at a time.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn umbra_pushinteger(U: *mut UmbraState, n: i64) {
    // SAFETY: `U` is a live state (this function's contract).
    let state = unsafe { &mut *U };
    let v = state.vm.make_int(n);
    state.stack_mut().push(v);
}

/// Push a boolean (b != 0). Stack: +1.
///
/// # Safety
/// `U` must be a live state from umbra_newstate (or the one a registered C function receives), used from one thread at a time.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn umbra_pushboolean(U: *mut UmbraState, b: c_int) {
    // SAFETY: `U` is a live state (this function's contract).
    unsafe { (*U).stack_mut().push(Value::bool(b != 0)); }
}

/// Push a NUL-terminated string (interned); NULL pushes nil. Stack: +1.
///
/// # Safety
/// `U` must be a live state from umbra_newstate (or the one a registered C function receives), used from one thread at a time.
/// `s` must be NULL or point to a NUL-terminated string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn umbra_pushstring(U: *mut UmbraState, s: *const c_char) {
    // SAFETY: `U` is a live state (this function's contract).
    let state = unsafe { &mut *U };
    // SAFETY: `s` is NULL or NUL-terminated (this function's contract).
    let v = match unsafe { cstr(s) } {
        Some(rs) => state.vm.intern(rs.as_ref()),
        None => Value::nil(),
    };
    state.stack_mut().push(v);
}

/// Type tag of the value at idx: one of the UMBRA_T* constants.
///
/// # Safety
/// `U` must be a live state from umbra_newstate (or the one a registered C function receives), used from one thread at a time.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn umbra_type(U: *const UmbraState, idx: c_int) -> c_int {
    // SAFETY: `U` is a live state (this function's contract).
    let v = unsafe { (*U).get(idx) };
    if v.is_nil()    { return UMBRA_TNIL; }
    if v.is_bool()   { return UMBRA_TBOOLEAN; }
    if v.is_int_like() { return UMBRA_TINTEGER; }
    if v.is_float()  { return UMBRA_TFLOAT; }
    if v.is_string() { return UMBRA_TSTRING; }
    if v.is_table()  { return UMBRA_TTABLE; }
    if v.is_coroutine() { return UMBRA_TCOROUTINE; }
    UMBRA_TFUNCTION
}

/// 1 if the value at idx is an integer or float, else 0.
///
/// # Safety
/// `U` must be a live state from umbra_newstate (or the one a registered C function receives), used from one thread at a time.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn umbra_isnumber(U: *const UmbraState, idx: c_int) -> c_int {
    // SAFETY: `U` is a live state (this function's contract).
    let v = unsafe { (*U).get(idx) };
    c_int::from(v.is_int_like() || v.is_float())
}

/// 1 if the value at idx is a string, else 0.
///
/// # Safety
/// `U` must be a live state from umbra_newstate (or the one a registered C function receives), used from one thread at a time.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn umbra_isstring(U: *const UmbraState, idx: c_int) -> c_int {
    // SAFETY: `U` is a live state (this function's contract).
    c_int::from(unsafe { (*U).get(idx) }.is_string())
}

/// 1 if the value at idx is nil, else 0.
///
/// # Safety
/// `U` must be a live state from umbra_newstate (or the one a registered C function receives), used from one thread at a time.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn umbra_isnil(U: *const UmbraState, idx: c_int) -> c_int {
    // SAFETY: `U` is a live state (this function's contract).
    c_int::from(unsafe { (*U).get(idx) }.is_nil())
}

/// 1 if the value at idx is callable (script function or C function), else 0.
///
/// # Safety
/// `U` must be a live state from umbra_newstate (or the one a registered C function receives), used from one thread at a time.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn umbra_isfunction(U: *const UmbraState, idx: c_int) -> c_int {
    // SAFETY: `U` is a live state (this function's contract).
    let v = unsafe { (*U).get(idx) };
    c_int::from(v.is_userdata() || v.is_closure())
}

/// Value at idx as a double (integers widen); 0 for non-numbers.
///
/// # Safety
/// `U` must be a live state from umbra_newstate (or the one a registered C function receives), used from one thread at a time.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn umbra_tonumber(U: *const UmbraState, idx: c_int) -> c_double {
    // SAFETY: `U` is a live state (this function's contract).
    let v = unsafe { (*U).get(idx) };
    if v.is_float() { v.as_float().unwrap() }
    else if v.is_int_like() { v.as_int().unwrap() as c_double }
    else { 0.0 }
}

/// Value at idx as an i64 (floats truncate); 0 for non-numbers.
///
/// # Safety
/// `U` must be a live state from umbra_newstate (or the one a registered C function receives), used from one thread at a time.
#[unsafe(no_mangle)]
#[expect(clippy::cast_possible_truncation, reason = "documented C API behavior: floats truncate (saturating at the i64 bounds)")]
pub unsafe extern "C" fn umbra_tointeger(U: *const UmbraState, idx: c_int) -> i64 {
    // SAFETY: `U` is a live state (this function's contract).
    let v = unsafe { (*U).get(idx) };
    if v.is_int_like() { v.as_int().unwrap() }
    else if v.is_float() { v.as_float().unwrap() as i64 }
    else { 0 }
}

/// Value at idx as a boolean under umbra truthiness (nil and false are false).
///
/// # Safety
/// `U` must be a live state from umbra_newstate (or the one a registered C function receives), used from one thread at a time.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn umbra_toboolean(U: *const UmbraState, idx: c_int) -> c_int {
    // SAFETY: `U` is a live state (this function's contract).
    c_int::from(unsafe { (*U).get(idx) }.is_truthy())
}

// Safety: the returned pointer aliases the interned string's heap allocation
// and stays valid while the value is on the API stack (or otherwise reachable).
// RtString's trailing NUL makes this safe as a C string, modulo the usual
// caveat that an embedded NUL in the Umbra string itself would truncate it.
/// Value at idx as a C string, or NULL if it isn't a string.
///
/// # Safety
/// `U` must be a live state from umbra_newstate (or the one a registered C function receives), used from one thread at a time.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn umbra_tostring(U: *const UmbraState, idx: c_int) -> *const c_char {
    // SAFETY: `U` is a live state (this function's contract).
    let v = unsafe { (*U).get(idx) };
    if v.is_string() {
        let ptr = v.as_string().unwrap() as *const crate::vm::RtString;
        // SAFETY: `v` is a live string [live]; its bytes are NUL-terminated.
        unsafe { (*ptr).as_c_ptr().cast::<c_char>() }
    } else {
        std::ptr::null()
    }
}

/// Push the global named `name` (nil if unset or name is NULL). Stack: +1.
///
/// # Safety
/// `U` must be a live state from umbra_newstate (or the one a registered C function receives), used from one thread at a time.
/// `name` must be NULL or point to a NUL-terminated string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn umbra_getglobal(U: *mut UmbraState, name: *const c_char) {
    // SAFETY: `U` is a live state (this function's contract).
    let state = unsafe { &mut *U };
    // SAFETY: `name` is NULL or NUL-terminated (this function's contract).
    let v = match unsafe { cstr(name) } {
        Some(rs) => state.vm.get_global(rs.as_ref()),
        None => Value::nil(),
    };
    state.stack_mut().push(v);
}

/// Pop the top value and store it as the global named `name`. Stack: -1.
///
/// # Safety
/// `U` must be a live state from umbra_newstate (or the one a registered C function receives), used from one thread at a time.
/// `name` must be NULL or point to a NUL-terminated string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn umbra_setglobal(U: *mut UmbraState, name: *const c_char) {
    // SAFETY: `U` is a live state (this function's contract).
    let state = unsafe { &mut *U };
    // Clamp to the current C frame like settop does: with an empty frame the
    // pop must not steal a slot belonging to the caller's stack.
    let v = if state.stack().len() > state.vm.api_base {
        state.stack_mut().pop().unwrap_or(Value::nil())
    } else {
        Value::nil()
    };
    // SAFETY: `name` is NULL or NUL-terminated (this function's contract).
    if let Some(rs) = unsafe { cstr(name) } {
        state.vm.set_global(rs.as_ref(), v);
    }
}

/// Compile and run a source string; on error pushes the error value and
/// returns UMBRA_ERR_SYNTAX (parse/compile) or UMBRA_ERR_RUNTIME.
///
/// # Safety
/// `U` must be a live state from umbra_newstate (or the one a registered C function receives), used from one thread at a time.
/// `src` must be NULL or point to a NUL-terminated string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn umbra_dostring(U: *mut UmbraState, src: *const c_char) -> c_int {
    // SAFETY: `U` is a live state (this function's contract).
    let state = unsafe { &mut *U };
    if state.vm.poisoned {
        return state.push_error("umbra_dostring: VM is poisoned by a previous internal error");
    }
    // SAFETY: `src` is NULL or NUL-terminated (this function's contract).
    let Some(rs) = (unsafe { cstr(src) }) else {
        return state.push_error("umbra_dostring: null source");
    };
    // An unwind must never reach this extern "C" boundary uncaught.
    // Parse and compile are separate steps so parse/compile failures can report
    // UMBRA_ERR_SYNTAX instead of collapsing into a runtime error.
    let outcome: Result<Result<(), (UmbraStatus, VmError)>, _> =
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let (block, parse_errs) = crate::parser::parse(rs.as_ref());
            if !parse_errs.is_empty() {
                let msg = parse_errs.iter().map(ToString::to_string).collect::<Vec<_>>().join("\n");
                return Err((UmbraStatus::SyntaxError, VmError::RuntimeError(msg)));
            }
            match crate::compiler::compile(block, None) {
                Err(e) => Err((UmbraStatus::SyntaxError, VmError::RuntimeError(e.to_string()))),
                Ok(proto) => state.vm.exec_owned(proto)
                    .map(|_| ())
                    .map_err(|e| (UmbraStatus::RuntimeError, e)),
            }
        }));
    match outcome {
        Ok(Ok(())) => UmbraStatus::Ok as c_int,
        Ok(Err((status, e))) => match e {
            VmError::Thrown(v) => {
                state.stack_mut().push(v);
                status as c_int
            }
            other => state.push_status_error(&other.to_string(), status),
        },
        Err(payload) => {
            state.vm.poisoned = true;
            state.push_error(&format!("internal error (panic): {}", crate::vm::panic_message(&*payload)))
        }
    }
}

/// Call the function at -(nargs+1), popping it and its args; pushes nres
/// results (-1 = all) on success, or the error value on failure.
///
/// # Safety
/// `U` must be a live state from umbra_newstate (or the one a registered C function receives), used from one thread at a time.
#[unsafe(no_mangle)]
#[expect(clippy::cast_sign_loss, reason = "nres is checked non-negative before the conversion")]
pub unsafe extern "C" fn umbra_pcall(U: *mut UmbraState, nargs: c_int, nres: c_int) -> c_int {
    // SAFETY: `U` is a live state (this function's contract).
    let state = unsafe { &mut *U };
    if state.vm.poisoned {
        return state.push_error("umbra_pcall: VM is poisoned by a previous internal error");
    }
    let Ok(nargs) = usize::try_from(nargs) else {
        return state.push_error("umbra_pcall: negative argument count");
    };
    let avail = state.stack().len() - state.vm.api_base;
    if avail < nargs + 1 {
        return state.push_error("umbra_pcall: stack underflow");
    }
    let fn_idx = state.stack().len() - nargs - 1;
    let fn_val = state.stack()[fn_idx];
    // The function and its arguments stay on the (rooted) host stack for the
    // whole call: a native callee only sees this copy, which the collector
    // can't reach.
    let args: Vec<Value> = state.stack()[fn_idx + 1..].to_vec();

    // An unwind must never reach this extern "C" boundary uncaught.
    let result: VmResult<Vec<Value>> = match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        state.vm.call_value_isolated(fn_val, &args)
    })) {
        Ok(r) => r,
        Err(payload) => {
            state.vm.poisoned = true;
            Err(VmError::RuntimeError(format!("internal error (panic): {}", crate::vm::panic_message(&*payload))))
        }
    };
    state.stack_mut().truncate(fn_idx);
    match result {
        Ok(results) => {
            let fill = if nres < 0 { results.len() } else { (nres as usize).min(crate::vm::MAX_ALLOC_LEN) };
            for i in 0..fill {
                state.stack_mut().push(if i < results.len() { results[i] } else { Value::nil() });
            }
            UmbraStatus::Ok as c_int
        }
        Err(e) => state.push_vm_error(e),
    }
}

/// Run a full GC collection cycle.
///
/// # Safety
/// `U` must be a live state from umbra_newstate (or the one a registered C function receives), used from one thread at a time.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn umbra_gc_collect(U: *mut UmbraState) {
    // SAFETY: `U` is a live state (this function's contract).
    unsafe { (*U).vm.gc_collect(); }
}

/// Set the object-count threshold that triggers automatic collection.
///
/// # Safety
/// `U` must be a live state from umbra_newstate (or the one a registered C function receives), used from one thread at a time.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn umbra_gc_setstep(U: *mut UmbraState, threshold: usize) {
    // SAFETY: `U` is a live state (this function's contract).
    unsafe { (*U).vm.gc.threshold = threshold; }
}

/// Bounds how many execution steps a script may take before erroring out
/// (0 = unlimited); host-only, resets the count. A step is a loop back-edge,
/// a call or return, or an allocating instruction — not every bytecode
/// instruction — so every unbounded loop or recursion is still caught, at
/// no per-instruction cost. Call before dostring/pcall-ing a script you
/// don't fully trust to terminate.
///
/// # Safety
/// `U` must be a live state from umbra_newstate (or the one a registered C function receives), used from one thread at a time.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn umbra_set_step_limit(U: *mut UmbraState, limit: u64) {
    // SAFETY: `U` is a live state (this function's contract).
    unsafe { (*U).vm.set_step_limit(limit); }
}

/// Host-only hard ceiling on live GC-tracked objects (0 = unlimited); exceeding
/// it after a collection attempt is a real error, unlike umbra_gc_setstep
/// which only tunes when collection is attempted.
///
/// # Safety
/// `U` must be a live state from umbra_newstate (or the one a registered C function receives), used from one thread at a time.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn umbra_set_max_objects(U: *mut UmbraState, limit: usize) {
    // SAFETY: `U` is a live state (this function's contract).
    unsafe { (*U).vm.set_max_objects(limit); }
}

/// Number of live GC-tracked objects.
///
/// # Safety
/// `U` must be a live state from umbra_newstate (or the one a registered C function receives), used from one thread at a time.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn umbra_gc_livecount(U: *const UmbraState) -> usize {
    // SAFETY: `U` is a live state (this function's contract).
    unsafe { (*U).vm.gc.live_count() }
}

/// Register f as a global callable; f gets a fresh frame with args at 1..n
/// and returns the number of results pushed (negative = error).
// The wrapper gives f its own frame: args are pushed above api_base, and
// whatever f leaves on the stack beyond its declared results is discarded.
// A returned count larger than what f actually pushed is clamped to the frame.
///
/// # Safety
/// `U` must be a live state from umbra_newstate (or the one a registered C function receives), used from one thread at a time.
/// `name` must be NULL or point to a NUL-terminated string.
/// `f` must be NULL or a function that follows the umbra_CFunction contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn umbra_register(
    U: *mut UmbraState,
    name: *const c_char,
    f: UmbraCFunction,
) {
    // SAFETY: `U` is a live state (this function's contract).
    let state = unsafe { &mut *U };
    // Option<fn> is ABI-identical to a raw pointer: a C host passing NULL
    // arrives as None and must not be registered (calling it would jump to 0).
    let Some(f) = f else { return };
    // SAFETY: `name` is NULL or NUL-terminated (this function's contract).
    let rs = match unsafe { cstr(name) } {
        Some(rs) => rs.into_owned(),
        None => return,
    };
    #[expect(clippy::cast_sign_loss, reason = "only a positive result count is converted")]
    state.vm.set_global_cfn(&rs, move |vm, args| {
        let old_base = vm.api_base;
        let base = vm.host_stack.len();
        vm.api_base = base;
        vm.host_stack.extend_from_slice(args);
        // Derived from `vm` (UmbraState is transparent over Vm): the C
        // function's API calls reborrow this borrow rather than alias the
        // caller's state, and `vm` isn't touched until it returns.
        // SAFETY: `f` follows the umbra_CFunction contract (umbra_register's); the state pointer is derived from the live `vm` borrow.
        let nret = unsafe { f(std::ptr::from_mut(vm).cast::<UmbraState>()) };
        let results = if nret > 0 {
            let start = vm.host_stack.len().saturating_sub(nret as usize).max(base);
            vm.host_stack.drain(start..).collect()
        } else {
            Vec::new()
        };
        vm.host_stack.truncate(base);
        vm.api_base = old_base;
        if nret < 0 {
            Err(VmError::RuntimeError("C function signalled error".into()))
        } else {
            Ok(results)
        }
    });
}

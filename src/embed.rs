//! The safe Rust embedding API: an owned VM (`Umbra`), the view of it a host
//! function gets (`Context`), and owned values crossing the boundary
//! (`ScriptValue`, with `Handle`s rooting GC objects).

use std::cell::RefCell;
use std::fmt;
use std::path::Path;
use std::rc::Rc;

use crate::chunk::Proto;
use crate::error::Error;
use crate::value::Value;
use crate::vm::{Vm, VmError, string_ref, table_ref, thrown_to_runtime};

/// A value passed between Rust and scripts.
///
/// Numbers, booleans and strings are copied out of the VM. Tables,
/// functions, coroutines and byte buffers are referenced through a
/// [`Handle`] that keeps the object alive.
#[derive(Debug, Clone, Default, PartialEq)]
pub enum ScriptValue {
    /// `none` (Lua's `nil`).
    #[default]
    Nil,
    /// A boolean.
    Bool(bool),
    /// An integer.
    Int(i64),
    /// A float.
    Float(f64),
    /// A string (scripts' strings are UTF-8).
    Str(String),
    /// A table.
    Table(Handle),
    /// A script function or a native (host or standard library) function.
    Function(Handle),
    /// A coroutine.
    Coroutine(Handle),
    /// A mutable byte buffer (`bytes.new`).
    Bytes(Handle),
}

impl From<bool> for ScriptValue {
    fn from(b: bool) -> Self { ScriptValue::Bool(b) }
}

impl From<i32> for ScriptValue {
    fn from(n: i32) -> Self { ScriptValue::Int(n.into()) }
}

impl From<i64> for ScriptValue {
    fn from(n: i64) -> Self { ScriptValue::Int(n) }
}

impl From<f64> for ScriptValue {
    fn from(f: f64) -> Self { ScriptValue::Float(f) }
}

impl From<&str> for ScriptValue {
    fn from(s: &str) -> Self { ScriptValue::Str(s.to_owned()) }
}

impl From<String> for ScriptValue {
    fn from(s: String) -> Self { ScriptValue::Str(s) }
}

// Values the host holds through handles, rooted for the collector. Slots of
// dropped handles are reused.
#[derive(Default)]
pub(crate) struct Registry(RefCell<Slots>);

#[derive(Default)]
struct Slots {
    values: Vec<Value>,
    free: Vec<usize>,
}

impl Registry {
    fn insert(&self, v: Value) -> usize {
        let mut s = self.0.borrow_mut();
        match s.free.pop() {
            Some(slot) => { s.values[slot] = v; slot }
            None => { s.values.push(v); s.values.len() - 1 }
        }
    }

    fn get(&self, slot: usize) -> Value {
        self.0.borrow().values[slot]
    }

    fn release(&self, slot: usize) {
        let mut s = self.0.borrow_mut();
        s.values[slot] = Value::nil();
        s.free.push(slot);
    }

    pub(crate) fn extend_roots(&self, roots: &mut Vec<Value>) {
        roots.extend_from_slice(&self.0.borrow().values);
    }
}

/// A reference to a table, function, coroutine or byte buffer inside an
/// [`Umbra`] instance.
///
/// The object stays alive while any handle to it exists. A handle only works
/// with the instance that created it; using it with another one fails with
/// [`Error::ForeignHandle`]. Handles compare equal when they refer to the
/// same object.
pub struct Handle {
    registry: Rc<Registry>,
    slot: usize,
}

impl Handle {
    fn new(vm: &Vm, v: Value) -> Self {
        Handle { slot: vm.registry.insert(v), registry: Rc::clone(&vm.registry) }
    }

    // The object, if this handle belongs to `vm`. A handle outliving its VM
    // never matches a live one: each VM owns a distinct registry.
    fn value_in(&self, vm: &Vm) -> Result<Value, Error> {
        if Rc::ptr_eq(&self.registry, &vm.registry) {
            Ok(self.registry.get(self.slot))
        } else {
            Err(Error::ForeignHandle)
        }
    }
}

impl Clone for Handle {
    fn clone(&self) -> Self {
        let v = self.registry.get(self.slot);
        Handle { slot: self.registry.insert(v), registry: Rc::clone(&self.registry) }
    }
}

impl Drop for Handle {
    fn drop(&mut self) {
        self.registry.release(self.slot);
    }
}

impl PartialEq for Handle {
    fn eq(&self, other: &Self) -> bool {
        Rc::ptr_eq(&self.registry, &other.registry)
            && self.registry.get(self.slot).raw_bits() == other.registry.get(other.slot).raw_bits()
    }
}

impl fmt::Debug for Handle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Handle({:#x})", self.registry.get(self.slot).raw_bits())
    }
}

fn to_script(vm: &Vm, v: Value) -> ScriptValue {
    if v.is_nil() { return ScriptValue::Nil; }
    if let Some(b) = v.as_bool() { return ScriptValue::Bool(b); }
    if let Some(n) = v.as_int() { return ScriptValue::Int(n); }
    if let Some(f) = v.as_float() { return ScriptValue::Float(f); }
    // SAFETY: `v` is a string [live].
    if v.is_string() { return ScriptValue::Str(unsafe { string_ref(v) }.to_owned()); }
    let h = Handle::new(vm, v);
    if v.is_table() { ScriptValue::Table(h) }
    else if v.is_coroutine() { ScriptValue::Coroutine(h) }
    else if v.is_bytes() { ScriptValue::Bytes(h) }
    else { ScriptValue::Function(h) }
}

fn to_scripts(vm: &Vm, vals: Vec<Value>) -> Vec<ScriptValue> {
    vals.into_iter().map(|v| to_script(vm, v)).collect()
}

// Strings are interned like the C API's umbra_pushstring, so equal host
// strings are one object: a key the host cleared mid-traversal is then found
// by next() through its tombstone, which compares by identity. A
// fresh string is unrooted: callers store or root the result before the VM
// can run a collection.
fn from_script(vm: &mut Vm, v: &ScriptValue) -> Result<Value, Error> {
    Ok(match v {
        ScriptValue::Nil => Value::nil(),
        ScriptValue::Bool(b) => Value::bool(*b),
        ScriptValue::Int(n) => vm.make_int(*n),
        ScriptValue::Float(f) => Value::float(*f),
        ScriptValue::Str(s) => vm.intern(s),
        ScriptValue::Table(h) | ScriptValue::Function(h) | ScriptValue::Coroutine(h) | ScriptValue::Bytes(h) =>
            h.value_in(vm)?,
    })
}

fn runtime_error(vm: &mut Vm, e: VmError) -> Error {
    let message = thrown_to_runtime(e).to_string();
    if vm.poisoned {
        Error::Internal(message)
    } else {
        Error::Runtime { message, traceback: vm.last_traceback.take() }
    }
}

fn compile_chunk(src: &str, chunk_name: Option<String>) -> Result<Proto, Error> {
    let (block, errs) = crate::parser::parse(src);
    if !errs.is_empty() {
        let lines: Vec<String> = errs.iter().map(ToString::to_string).collect();
        return Err(Error::Syntax(lines.join("\n")));
    }
    crate::compiler::compile(block, chunk_name).map_err(|e| Error::Compile(e.to_string()))
}

/// Checks that `src` lexes, parses and compiles, without running it.
pub fn check(src: &str) -> Result<(), Error> {
    compile_chunk(src, None).map(drop)
}

pub(crate) fn exec(vm: &mut Vm, src: &str, chunk_name: Option<String>) -> Result<Vec<ScriptValue>, Error> {
    let proto = compile_chunk(src, chunk_name)?;
    let results = vm.exec_owned(proto).map_err(|e| runtime_error(vm, e))?;
    Ok(to_scripts(vm, results))
}

fn load(vm: &mut Vm, src: &str, chunk_name: &str) -> Result<Handle, Error> {
    let proto = compile_chunk(src, Some(chunk_name.to_owned()))?;
    let boxed = Box::new(proto);
    // Owned by the VM for its lifetime: the function value points into it.
    let f = Value::userdata(std::ptr::from_ref::<Proto>(&*boxed) as *mut u8);
    vm.owned_protos.push(boxed);
    Ok(Handle::new(vm, f))
}

fn call(vm: &mut Vm, f: &ScriptValue, args: &[ScriptValue]) -> Result<Vec<ScriptValue>, Error> {
    let fv = from_script(vm, f)?;
    let vals = args.iter().map(|a| from_script(vm, a)).collect::<Result<Vec<_>, _>>()?;
    // A native callee only sees `vals`, which the collector can't reach:
    // the arguments stay on the host stack for the whole call.
    let mark = vm.host_stack.len();
    vm.host_stack.extend_from_slice(&vals);
    let r = vm.call_value_isolated(fv, &vals);
    vm.host_stack.truncate(mark);
    let results = r.map_err(|e| runtime_error(vm, e))?;
    Ok(to_scripts(vm, results))
}

fn table_of(vm: &Vm, table: &Handle) -> Result<Value, Error> {
    let t = table.value_in(vm)?;
    if t.is_table() { Ok(t) } else { Err(Error::runtime(format!("attempt to index a {} value", t.type_name()))) }
}

fn register(vm: &mut Vm, name: &str, f: impl Fn(&mut Context<'_>, &[ScriptValue]) -> Result<Vec<ScriptValue>, Error> + 'static) {
    let to_vm_error = |e: Error| VmError::RuntimeError(e.to_string());
    vm.set_global_cfn(name, move |vm, args| {
        let args: Vec<ScriptValue> = args.iter().map(|&v| to_script(vm, v)).collect();
        let results = f(&mut Context { vm }, &args).map_err(to_vm_error)?;
        results.iter().map(|r| from_script(vm, r)).collect::<Result<_, _>>().map_err(to_vm_error)
    });
}

// Methods shared by `Umbra` and `Context`; each type provides `vm()`.
macro_rules! vm_methods {
    () => {
        /// Compiles and runs `src` as a chunk and returns the values it
        /// `return`s. Syntax and compile errors are reported before anything
        /// runs.
        pub fn eval(&mut self, src: &str) -> Result<Vec<ScriptValue>, Error> {
            exec(self.vm(), src, None)
        }

        /// Reads and runs the script at `path`; error messages and
        /// tracebacks name the chunk after the path.
        pub fn exec_file(&mut self, path: impl AsRef<Path>) -> Result<Vec<ScriptValue>, Error> {
            let path = path.as_ref();
            let src = std::fs::read_to_string(path)
                .map_err(|source| Error::Io { path: path.to_owned(), source })?;
            exec(self.vm(), &src, Some(path.display().to_string()))
        }

        /// Compiles `src` into a function without running it; call it with
        /// [`call`](Self::call) as often as needed. `chunk_name` names it in
        /// error messages and tracebacks.
        pub fn load(&mut self, src: &str, chunk_name: &str) -> Result<Handle, Error> {
            load(self.vm(), src, chunk_name)
        }

        /// Calls `f` (a function, or a table with a `__call` metamethod)
        /// with `args` and returns all its results.
        pub fn call(&mut self, f: &ScriptValue, args: &[ScriptValue]) -> Result<Vec<ScriptValue>, Error> {
            call(self.vm(), f, args)
        }

        /// The global named `name` (`Nil` if unset).
        #[must_use]
        pub fn get_global(&mut self, name: &str) -> ScriptValue {
            let vm = self.vm();
            let v = vm.get_global(name);
            to_script(vm, v)
        }

        /// Sets the global named `name`.
        pub fn set_global(&mut self, name: &str, value: impl Into<ScriptValue>) -> Result<(), Error> {
            let vm = self.vm();
            let v = from_script(vm, &value.into())?;
            vm.set_global(name, v);
            Ok(())
        }

        /// A new empty table.
        #[must_use]
        pub fn new_table(&mut self) -> Handle {
            let vm = self.vm();
            let t = vm.new_table();
            Handle::new(vm, t)
        }

        /// `table[key]` without metamethods (`rawget`).
        pub fn table_get(&mut self, table: &Handle, key: impl Into<ScriptValue>) -> Result<ScriptValue, Error> {
            let vm = self.vm();
            let t = table_of(vm, table)?;
            let k = from_script(vm, &key.into())?;
            // SAFETY: `t` is a table [live]; no other reference to it is held [excl].
            let v = unsafe { table_ref(t) }.raw_get(k);
            Ok(to_script(vm, v))
        }

        /// `table[key] = value` without metamethods (`rawset`); a nil or NaN
        /// key is an error.
        pub fn table_set(&mut self, table: &Handle, key: impl Into<ScriptValue>, value: impl Into<ScriptValue>) -> Result<(), Error> {
            let vm = self.vm();
            let t = table_of(vm, table)?;
            let k = from_script(vm, &key.into())?;
            let v = from_script(vm, &value.into())?;
            // SAFETY: `t` is a table [live]; no other reference to it is held [excl].
            if unsafe { table_ref(t) }.try_set(k, v, &mut vm.gc) {
                Ok(())
            } else {
                Err(Error::runtime(if k.is_nil() { "table index is nil" } else { "table index is NaN" }))
            }
        }

        /// Registers a Rust function as the global `name`. It receives the
        /// script's arguments and a [`Context`] for calling back into the
        /// VM; returning `Err` raises a script error with the error's
        /// message, catchable by `pcall`.
        pub fn register(
            &mut self,
            name: &str,
            f: impl Fn(&mut Context<'_>, &[ScriptValue]) -> Result<Vec<ScriptValue>, Error> + 'static,
        ) {
            register(self.vm(), name, f);
        }

        /// Runs a full garbage collection, including pending `__gc`
        /// finalizers.
        pub fn gc_collect(&mut self) {
            self.vm().gc_collect();
        }

        /// Number of live garbage-collected objects.
        #[must_use]
        pub fn gc_count(&mut self) -> usize {
            self.vm().gc.live_count()
        }
    };
}

/// An Umbra interpreter: globals, the standard library and a garbage
/// collector, isolated from every other instance.
///
/// ```
/// use umbra::{ScriptValue, Umbra};
///
/// let mut umbra = Umbra::new();
/// umbra.register("double", |_, args| match args {
///     [ScriptValue::Int(n)] => Ok(vec![ScriptValue::Int(n * 2)]),
///     _ => Err(umbra::Error::runtime("double: integer expected")),
/// });
/// let results = umbra.eval("return double(21)").unwrap();
/// assert_eq!(results, [ScriptValue::Int(42)]);
/// ```
///
/// Scripts recurse on the native stack when they re-enter the VM (`pcall`,
/// metamethods, `require`, ...): give the thread running it at least 1 MiB.
pub struct Umbra {
    vm: Vm,
}

impl Umbra {
    /// A new instance with the standard library loaded; `print` and
    /// `io.write` go to stdout.
    #[must_use]
    pub fn new() -> Self {
        Umbra { vm: Vm::new() }
    }

    /// A new instance whose `print` and `io.write` output goes to `hook`,
    /// one call per `print` line or `io.write` call, without a trailing
    /// newline.
    #[must_use]
    pub fn with_print(hook: impl FnMut(&str) + 'static) -> Self {
        Umbra { vm: Vm::new_inner(Some(Box::new(hook))) }
    }

    fn vm(&mut self) -> &mut Vm {
        &mut self.vm
    }

    vm_methods!();

    /// Bounds how many execution steps the next script runs may take
    /// (0 = unlimited) and resets the count. A step is a loop back-edge, a
    /// call or return, or an allocating instruction, so every unbounded loop
    /// or recursion is caught.
    pub fn set_step_limit(&mut self, limit: u64) {
        self.vm.set_step_limit(limit);
    }

    /// Minimum number of allocations between automatic collection cycles
    /// (default 1024; a cycle also waits until the live set has doubled).
    /// Lower values collect more often.
    pub fn set_gc_threshold(&mut self, threshold: usize) {
        self.vm.gc.threshold = threshold;
    }

    /// Hard ceiling on live garbage-collected objects (0 = unlimited):
    /// still exceeding it after a collection is a script error.
    pub fn set_max_objects(&mut self, limit: usize) {
        self.vm.set_max_objects(limit);
    }

    /// True once an internal error ([`Error::Internal`]) has made the
    /// instance refuse further work.
    #[must_use]
    pub fn is_poisoned(&self) -> bool {
        self.vm.poisoned
    }
}

impl Default for Umbra {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Debug for Umbra {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Umbra").finish_non_exhaustive()
    }
}

/// The running instance, as seen by a function registered with
/// [`Umbra::register`]: calls back into scripts, globals and tables.
pub struct Context<'a> {
    vm: &'a mut Vm,
}

impl Context<'_> {
    fn vm(&mut self) -> &mut Vm {
        self.vm
    }

    vm_methods!();
}

impl fmt::Debug for Context<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Context").finish_non_exhaustive()
    }
}

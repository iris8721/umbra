//! `VmError`, how execution unwinds out of the interpreter.

use super::*;

// How execution unwinds out of the interpreter. Every variant but Yield is a
// real error; Yield is coroutine control flow riding the same channel (like
// Lua's longjmp), caught by resume_coroutine and turned into an error at
// every boundary a yield can't cross (isolated/fresh calls, the top level).
// Error messages stay strings; only cases the VM branches on get a kind.
#[derive(Debug)]
pub(crate) enum VmError {
    RuntimeError(String),
    StackOverflow,
    // Ordering of two values with no order: the interpreter rewrites the
    // message with operand names (name_order_err). The operands are kept
    // (only their type tags are read) so the error stays as small as a
    // String: every VmResult on the hot path carries this type.
    Compare(Value, Value),
    // Concatenation of a non-string/number operand: op_concat names it.
    Concat(Value),
    // A value thrown by error()/assert(): propagated to pcall/xpcall/resume
    // as-is (like Lua's error object), never line-prefixed by enrichment.
    Thrown(Value),
    Yield(Vec<Value>),
}

impl std::fmt::Display for VmError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            VmError::RuntimeError(s) => f.write_str(s),
            VmError::StackOverflow => f.write_str("stack overflow"),
            VmError::Compare(a, b) => write!(f, "attempt to compare {} with {}", a.type_name(), b.type_name()),
            VmError::Concat(v) => write!(f, "attempt to concatenate a {} value", v.type_name()),
            VmError::Thrown(v) => write!(f, "{v}"),
            VmError::Yield(_) => f.write_str("attempt to yield from outside a coroutine"),
        }
    }
}

impl std::error::Error for VmError {}

pub(crate) type VmResult<T> = Result<T, VmError>;

pub(crate) fn panic_message(payload: &(dyn std::any::Any + Send)) -> String {
    if let Some(s) = payload.downcast_ref::<&str>() { return (*s).to_owned(); }
    if let Some(s) = payload.downcast_ref::<String>() { return s.clone(); }
    "unknown panic".to_owned()
}

// At the top-level boundary (exec_owned) a thrown value that escaped every
// pcall becomes a plain runtime error carrying its display form — there is
// no script-side handler left to receive the object.
pub(crate) fn thrown_to_runtime(e: VmError) -> VmError {
    match e {
        VmError::Thrown(v) if v.is_string() =>
            // SAFETY: `v` is a string [live].
            VmError::RuntimeError(unsafe { string_ref(v) }.to_owned()),
        VmError::Thrown(v) => VmError::RuntimeError(format!("{v}")),
        other => other,
    }
}

use super::*;

#[derive(Debug)]
pub enum VmError {
    RuntimeError(String),
    StackOverflow,
    Yield(Vec<Value>),
    // A value thrown by error()/assert(): propagated to pcall/xpcall/resume
    // as-is (like Lua's error object), never line-prefixed by enrichment.
    Thrown(Value),
}

impl std::fmt::Display for VmError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            VmError::RuntimeError(s) => write!(f, "{s}"),
            VmError::StackOverflow => write!(f, "stack overflow"),
            VmError::Yield(_) => write!(f, "attempt to yield from outside a coroutine"),
            VmError::Thrown(v) => write!(f, "{v}"),
        }
    }
}

pub type VmResult<T> = Result<T, VmError>;

pub fn panic_message(payload: &(dyn std::any::Any + Send)) -> String {
    if let Some(s) = payload.downcast_ref::<&str>() { return (*s).to_owned(); }
    if let Some(s) = payload.downcast_ref::<String>() { return s.clone(); }
    "unknown panic".to_owned()
}

// At the top-level boundary (exec/exec_owned) a thrown value that escaped
// every pcall becomes a plain runtime error carrying its display form —
// there is no script-side handler left to receive the object.
pub(crate) fn thrown_to_runtime(e: VmError) -> VmError {
    match e {
        VmError::Thrown(v) if v.is_string() =>
            VmError::RuntimeError(unsafe { string_ref(v) }.to_owned()),
        VmError::Thrown(v) => VmError::RuntimeError(format!("{v}")),
        other => other,
    }
}

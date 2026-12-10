//! The public error type returned by the embedding API.

use std::fmt;
use std::path::PathBuf;

/// Everything that can go wrong loading or running a script through the
/// Rust API.
#[derive(Debug)]
#[non_exhaustive]
pub enum Error {
    /// The source failed to lex or parse. Every error found is listed, one
    /// per line, each starting with `line N:`.
    Syntax(String),
    /// The source parsed but could not be compiled (for example a function
    /// needing more than 128 registers).
    Compile(String),
    /// The script raised an error while running, or a host function
    /// returned one.
    Runtime {
        /// The error message, usually prefixed with `chunk:line:`. An error
        /// value that is not a string (`error({code = 1})`) is shown in its
        /// `tostring` form.
        message: String,
        /// The script call stack where the error was raised, one frame per
        /// line, innermost first; `None` when the error did not come from a
        /// running script.
        traceback: Option<String>,
    },
    /// A Rust panic inside the VM was caught. The VM state can no longer be
    /// trusted: every later call on it fails with this error.
    Internal(String),
    /// A [`Handle`](crate::Handle) created by a different [`Umbra`](crate::Umbra)
    /// instance was passed in.
    ForeignHandle,
    /// A script file could not be read.
    Io {
        /// The file that could not be read.
        path: PathBuf,
        /// The underlying I/O error.
        source: std::io::Error,
    },
}

impl Error {
    /// A runtime error with `message` and no traceback: what a host
    /// function returns to raise a script error.
    #[must_use]
    pub fn runtime(message: impl Into<String>) -> Self {
        Error::Runtime { message: message.into(), traceback: None }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Syntax(m) | Error::Compile(m) | Error::Internal(m) => f.write_str(m),
            Error::Runtime { message, .. } => f.write_str(message),
            Error::ForeignHandle => f.write_str("handle belongs to a different Umbra instance"),
            Error::Io { path, source } => write!(f, "cannot read {}: {source}", path.display()),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Error::Io { source, .. } => Some(source),
            _ => None,
        }
    }
}

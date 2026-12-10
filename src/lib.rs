//! Umbra, a Lua-shaped scripting language for embedding in games and other
//! hosts.
//!
//! Rust hosts use [`Umbra`]: it owns an interpreter, runs source with
//! [`Umbra::eval`] and [`Umbra::exec_file`], exchanges values as
//! [`ScriptValue`]s and exposes Rust functions to scripts with
//! [`Umbra::register`]. Failures come back as [`Error`].
//!
//! ```
//! let mut umbra = umbra::Umbra::new();
//! umbra.set_global("speed", 2.5).unwrap();
//! let out = umbra.eval("return speed * 4").unwrap();
//! assert_eq!(out, [umbra::ScriptValue::Float(10.0)]);
//! ```
//!
//! C and C++ hosts use the stack API in [`api`], declared in the generated
//! `umbra.h`.

#![warn(missing_docs)]

pub mod api;
mod ast;
mod chunk;
mod compiler;
mod embed;
mod error;
mod gc;
mod lexer;
mod pack;
mod parser;
mod pattern;
mod pool;
mod stdlib;
mod value;
mod vm;

pub use embed::{Context, Handle, ScriptValue, Umbra, check};
pub use error::Error;

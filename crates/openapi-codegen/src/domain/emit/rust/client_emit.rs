//! Emit a Rust client: one method per operation, returning the serde-deserialized
//! response. Both outputs send on an async `reqwest` client inside a current-thread
//! `tokio` runtime; the legacy NDJSON upload keeps the blocking body.

mod client;
mod literal;
mod method;

pub use client::{emit, emit_for_target, emit_with, HEADER};
pub(super) use method::{fn_name, is_ndjson, param_ann, response};

#[cfg(test)]
mod tests;

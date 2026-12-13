//! Buffers sized by the file, allocated so that failing is an error.
//!
//! The C++ `malloc`s these and returns `pxtnERR_memory` when that fails. An
//! infallible `vec!` aborts instead, which on wasm traps the instance, so a
//! file asking for more than the module can address takes the caller down
//! with it rather than being refused.

use crate::error::PxtoneError;
use alloc::vec::Vec;

/// `len` copies of `value`, or [`PxtoneError::OutOfMemory`].
pub(crate) fn filled<T: Clone>(value: T, len: usize) -> Result<Vec<T>, PxtoneError> {
  let mut buf = Vec::new();
  buf
    .try_reserve_exact(len)
    .map_err(|_| PxtoneError::OutOfMemory)?;
  buf.resize(len, value);
  Ok(buf)
}

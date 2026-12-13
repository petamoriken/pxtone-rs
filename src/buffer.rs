//! Buffers sized by the file, allocated so that failing is an error.
//!
//! The C++ `malloc`s these and returns `pxtnERR_memory` when that fails. An
//! infallible `vec!` aborts instead, which on wasm traps the instance, so a
//! file asking for more than the module can address takes the caller down
//! with it rather than being refused.

use crate::error::PxtoneError;
use alloc::alloc::{Layout, alloc_zeroed};
use alloc::vec::Vec;

/// Types whose all-zero bit pattern is the value zero.
///
/// # Safety
///
/// Implementors must be valid for any all-zero byte pattern.
pub(crate) unsafe trait Zeroable: Copy {}
// SAFETY: integers and arrays of them are valid all-zero.
unsafe impl Zeroable for u8 {}
// SAFETY: as above.
unsafe impl Zeroable for i32 {}
// SAFETY: as above.
unsafe impl Zeroable for [i16; 2] {}

/// `len` zeroes, or [`PxtoneError::OutOfMemory`].
///
/// Through `alloc_zeroed`, as `vec![0; len]` is, rather than filling a
/// reserved buffer: the allocator can hand out memory that is zero already.
pub(crate) fn zeroed<T: Zeroable>(len: usize) -> Result<Vec<T>, PxtoneError> {
  let layout = Layout::array::<T>(len).map_err(|_| PxtoneError::OutOfMemory)?;
  if layout.size() == 0 {
    return Ok(Vec::new());
  }
  // SAFETY: the layout is non-zero sized.
  let ptr = unsafe { alloc_zeroed(layout) }.cast::<T>();
  if ptr.is_null() {
    return Err(PxtoneError::OutOfMemory);
  }
  // SAFETY: `ptr` was allocated by the global allocator with the layout of
  // `len` `T`s, and every one of them is a valid zero (`Zeroable`).
  Ok(unsafe { Vec::from_raw_parts(ptr, len, len) })
}

/// `len` copies of `value`, or [`PxtoneError::OutOfMemory`].
pub(crate) fn filled<T: Clone>(value: T, len: usize) -> Result<Vec<T>, PxtoneError> {
  let mut buf = Vec::new();
  buf
    .try_reserve_exact(len)
    .map_err(|_| PxtoneError::OutOfMemory)?;
  buf.resize(len, value);
  Ok(buf)
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn allocates_zeroes_or_refuses() {
    assert_eq!(zeroed::<i32>(5).unwrap(), [0; 5]);
    assert!(zeroed::<[i16; 2]>(0).unwrap().is_empty());
    assert!(matches!(
      zeroed::<i32>(usize::MAX / 2),
      Err(PxtoneError::OutOfMemory)
    ));
    assert_eq!(filled(128u8, 3).unwrap(), [128; 3]);
    assert!(matches!(
      filled(0u8, usize::MAX),
      Err(PxtoneError::OutOfMemory)
    ));
  }
}

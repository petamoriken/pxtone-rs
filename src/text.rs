use crate::error::PxtoneError;
use crate::reader::Reader;
use alloc::vec::Vec;

/// Song title and comment text loaded from the file.
///
/// Both fields are stored as raw Shift-JIS bytes as written in the file.
/// Use an encoding library such as `encoding_rs` to convert them to UTF-8.
#[derive(Debug, Default)]
pub struct Text {
  name: Option<Vec<u8>>,
  comment: Option<Vec<u8>>,
}

impl Text {
  pub fn new() -> Self {
    Self::default()
  }

  pub(crate) fn read_name(&mut self, r: &mut Reader<'_>) -> Result<(), PxtoneError> {
    self.name = Some(read_raw(r)?);
    Ok(())
  }

  pub(crate) fn read_comment(&mut self, r: &mut Reader<'_>) -> Result<(), PxtoneError> {
    self.comment = Some(read_raw(r)?);
    Ok(())
  }

  pub(crate) fn set_name_raw(&mut self, raw: &[u8]) {
    self.name = Some(until_nul(raw).to_vec());
  }

  /// Returns the song title as raw Shift-JIS bytes, or `None` if not set.
  pub fn name(&self) -> Option<&[u8]> {
    self.name.as_deref()
  }

  /// Returns the song comment as raw Shift-JIS bytes, or `None` if not set.
  pub fn comment(&self) -> Option<&[u8]> {
    self.comment.as_deref()
  }
}

fn read_raw(r: &mut Reader<'_>) -> Result<Vec<u8>, PxtoneError> {
  let size = r.read_i32()?;
  if size < 0 {
    return Err(PxtoneError::BrokenFile);
  }
  // Borrowed from the file before copying, so that a size the file does not
  // have behind it fails as truncated instead of allocating it first.
  let raw = r.take(size as usize)?;
  Ok(until_nul(raw).to_vec())
}

/// A string the file pads with NULs, up to the first of them.
pub(crate) fn until_nul(raw: &[u8]) -> &[u8] {
  let end = raw.iter().position(|&b| b == 0).unwrap_or(raw.len());
  &raw[..end]
}

//! The mixer accumulator: one contiguous plane of samples per (channel, group).
//!
//! A unit, an effect and the output sum each walk a plane straight through
//! instead of striding over the groups they do not touch. Resolving a group
//! means slicing a plane once for the whole block, which is what lets the group
//! count stay a runtime value -- only the planes the song actually uses are
//! cleared, mixed and summed.

use crate::unit::{MAX_CHANNEL, MAX_GROUP_COUNT};

/// Samples rendered per pass of the block mixer. Bounded by the pan-delay ring
/// so the accumulator stays small enough to sit in L1.
pub(crate) const MOO_BLOCK: usize = 128;

/// Planes per channel: the groups, plus a bin for group numbers the song never
/// declared.
const MIX_PLANES: usize = MAX_GROUP_COUNT + 1;

/// One group's accumulator over the samples of a block: `[channel][sample]`.
pub(crate) type MixPlanes<'a> = [&'a mut [i32]; MAX_CHANNEL];

/// Backing store of a [`MixView`].
pub(crate) type MixBuffer = [[[i32; MOO_BLOCK]; MIX_PLANES]; MAX_CHANNEL];

/// A [`MixBuffer`] cut to the samples of the block being rendered.
pub(crate) struct MixView<'a> {
  data: &'a mut MixBuffer,
  /// Samples in the block. Never more than [`MOO_BLOCK`].
  count: usize,
}

impl<'a> MixView<'a> {
  pub(crate) fn new(data: &'a mut MixBuffer) -> Self {
    Self {
      data,
      count: MOO_BLOCK,
    }
  }

  /// Samples in the block.
  #[inline]
  pub(crate) fn count(&self) -> usize {
    self.count
  }

  /// Starts a block of `count` samples, clearing the planes the song uses.
  /// The bin is left as it is: nothing reads it.
  #[inline]
  pub(crate) fn begin(&mut self, count: usize, group_count: usize, channels: usize) {
    debug_assert!(count <= MOO_BLOCK);
    self.count = count;
    for channel in &mut self.data[..channels] {
      for plane in &mut channel[..group_count] {
        plane[..count].fill(0);
      }
    }
  }

  /// One group's channel planes, cut to the block.
  ///
  /// A group number past the last plane lands in the bin, which nothing reads:
  /// the C++ drops the output of a unit numbered past the groups it knows
  /// about, and writing it somewhere keeps the test out of the sample loop.
  #[inline]
  pub(crate) fn planes(&mut self, group: usize) -> MixPlanes<'_> {
    let group = group.min(MAX_GROUP_COUNT);
    let [left, right] = &mut *self.data;
    [
      &mut left[group][..self.count],
      &mut right[group][..self.count],
    ]
  }

  /// Sums the used groups of every channel into its first plane, group by group
  /// so that each pass runs straight down a plane, and returns that plane per
  /// channel.
  #[inline]
  pub(crate) fn fold(&mut self, group_count: usize, channels: usize) -> MixPlanes<'_> {
    let count = self.count;
    for channel in &mut self.data[..channels] {
      let (head, rest) = channel[..group_count].split_at_mut(1);
      let head = &mut head[0][..count];
      for plane in rest {
        for (work, &value) in head.iter_mut().zip(&plane[..count]) {
          *work += value;
        }
      }
    }
    self.planes(0)
  }
}

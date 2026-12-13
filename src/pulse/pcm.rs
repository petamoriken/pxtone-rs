// PCM buffer (pxtnPulse_PCM)
// Channel/bit-depth/sample-rate conversion of a material's samples.

use crate::buffer::{filled, zeroed};
use crate::error::PxtoneError;
use alloc::vec::Vec;

/// Interleaved little endian samples. 8 bit samples are unsigned.
///
/// The C++ splits the frames into head, body and tail, but only ever fills
/// the body, so this keeps the one count.
#[derive(Debug)]
pub(crate) struct Pcm {
  pub(crate) channels: u8,
  pub(crate) sample_rate: u32,
  pub(crate) bits_per_sample: u8,
  pub(crate) frames: u32,
  samples: Vec<u8>,
}

impl Pcm {
  /// `frames` frames of silence.
  pub(crate) fn create(
    channels: u8,
    sample_rate: u32,
    bits_per_sample: u8,
    frames: u32,
  ) -> Result<Self, PxtoneError> {
    if bits_per_sample != 8 && bits_per_sample != 16 {
      return Err(PxtoneError::UnknownFormat);
    }
    // In `u64`, where the `u32` product wrapped and sized the buffer short of
    // the frames it claims to hold.
    let size = frames as u64 * bits_per_sample as u64 * channels as u64 / 8;
    let size = usize::try_from(size).map_err(|_| PxtoneError::OutOfMemory)?;
    Ok(Self {
      channels,
      sample_rate,
      bits_per_sample,
      frames,
      // 8 bit samples are unsigned, silence at 128.
      samples: if bits_per_sample == 8 {
        filled(128u8, size)?
      } else {
        zeroed(size)?
      },
    })
  }

  /// Wraps decoded samples. Fails like [`Pcm::create`] on a bit depth it does
  /// not know, and on a channel count of 0.
  pub(crate) fn from_samples(
    channels: u8,
    sample_rate: u32,
    bits_per_sample: u8,
    samples: Vec<u8>,
  ) -> Result<Self, PxtoneError> {
    if bits_per_sample != 8 && bits_per_sample != 16 || channels == 0 {
      return Err(PxtoneError::UnknownFormat);
    }
    let frame_bytes = channels as usize * bits_per_sample as usize / 8;
    Ok(Self {
      channels,
      sample_rate,
      bits_per_sample,
      frames: (samples.len() / frame_bytes) as u32,
      samples,
    })
  }

  pub(crate) fn into_samples(self) -> Vec<u8> {
    self.samples
  }

  pub(crate) fn samples(&self) -> &[u8] {
    &self.samples
  }

  pub(crate) fn samples_mut(&mut self) -> &mut [u8] {
    &mut self.samples
  }

  // ---- Conversion ----

  pub(crate) fn convert(
    &mut self,
    new_ch: u8,
    new_sample_rate: u32,
    new_bits_per_sample: u8,
  ) -> Result<(), PxtoneError> {
    self.convert_channel(new_ch)?;
    self.convert_bps(new_bits_per_sample)?;
    self.convert_sps(new_sample_rate)?;
    Ok(())
  }

  fn convert_channel(&mut self, new_ch: u8) -> Result<(), PxtoneError> {
    if self.channels == new_ch {
      return Ok(());
    }
    let frames = self.frames as usize;
    let sample_bytes = self.bits_per_sample as usize / 8;
    let src = &self.samples;
    let work = match (self.channels, new_ch, self.bits_per_sample) {
      (1, 2, 8) => {
        let mut w = zeroed(frames * 2)?;
        for (pair, &b) in w.as_chunks_mut::<2>().0.iter_mut().zip(src) {
          *pair = [b; 2];
        }
        w
      }
      (1, 2, 16) => {
        let mut w = zeroed(frames * 4)?;
        convert::mono16_to_stereo(src, &mut w, frames);
        w
      }
      // `frames` counts frames, so the mono buffer is one sample a frame. It
      // was half that, and only the first half of the frames came over.
      (2, 1, 8) => {
        let mut w = zeroed(frames)?;
        for (item, pair) in w.iter_mut().zip(src.as_chunks::<2>().0) {
          *item = ((pair[0] as i32 + pair[1] as i32) / 2) as u8;
        }
        w
      }
      (2, 1, 16) => {
        let mut w = zeroed(frames * sample_bytes)?;
        convert::stereo16_to_mono(src, &mut w, frames);
        w
      }
      _ => return Err(PxtoneError::PcmConvert),
    };
    self.samples = work;
    self.channels = new_ch;
    Ok(())
  }

  fn convert_bps(&mut self, new_bits_per_sample: u8) -> Result<(), PxtoneError> {
    if self.bits_per_sample == new_bits_per_sample {
      return Ok(());
    }
    let total = self.frames as usize * self.channels as usize;
    let work = match (self.bits_per_sample, new_bits_per_sample) {
      // `total` counts samples, one byte each at 8 bits. It was half that.
      (16, 8) => {
        let mut w = zeroed(total)?;
        for (item, bytes) in w.iter_mut().zip(self.samples.as_chunks::<2>().0) {
          *item = ((i16::from_le_bytes(*bytes) as i32 / 0x100) + 128) as u8;
        }
        w
      }
      (8, 16) => {
        let mut w = zeroed(total * 2)?;
        convert::bits8_to_16(&self.samples, &mut w, total);
        w
      }
      _ => return Err(PxtoneError::PcmConvert),
    };
    self.samples = work;
    self.bits_per_sample = new_bits_per_sample;
    Ok(())
  }

  fn convert_sps(&mut self, new_sample_rate: u32) -> Result<(), PxtoneError> {
    if self.sample_rate == new_sample_rate {
      return Ok(());
    }
    let frame_bytes = self.channels as usize * self.bits_per_sample as usize / 8;
    let old_frames = self.frames as usize;

    // The C++ scales the byte count, rounding up, and only then divides down
    // into frames. Scaling the frame count instead rounds in a different
    // place and can leave the body a frame longer, which keeps a non-looping
    // voice sounding for a sample after the original has stopped.
    let bytes = old_frames * frame_bytes;
    let size = ((bytes as f64 * new_sample_rate as f64 + self.sample_rate as f64 - 1.0)
      / self.sample_rate as f64) as usize;
    let new_frames = size / frame_bytes;

    let mut work = zeroed(new_frames * frame_bytes)?;
    for (a, dst) in work.chunks_exact_mut(frame_bytes).enumerate() {
      let b = (a as f64 * self.sample_rate as f64 / new_sample_rate as f64) as usize;
      // The C++ reads past its source here rather than clamping.
      let b = b.min(old_frames - 1);
      dst.copy_from_slice(&self.samples[b * frame_bytes..][..frame_bytes]);
    }
    self.samples = work;
    self.frames = new_frames as u32;
    self.sample_rate = new_sample_rate;
    Ok(())
  }
}

// ---- 16 bit conversions ----
//
// Scalar everywhere, with a simd128 body on wasm that leaves the scalar
// version the tail.

mod scalar {
  /// mono 16 bit → stereo 16 bit: each sample into both channels.
  pub(super) fn mono16_to_stereo(src: &[u8], dst: &mut [u8]) {
    for (frame, &[lo, hi]) in dst
      .as_chunks_mut::<4>()
      .0
      .iter_mut()
      .zip(src.as_chunks::<2>().0)
    {
      *frame = [lo, hi, lo, hi];
    }
  }

  /// stereo 16 bit → mono 16 bit: the mean of each pair, truncated toward 0.
  pub(super) fn stereo16_to_mono(src: &[u8], dst: &mut [u8]) {
    for (out, &[l0, l1, r0, r1]) in dst
      .as_chunks_mut::<2>()
      .0
      .iter_mut()
      .zip(src.as_chunks::<4>().0)
    {
      let a = i16::from_le_bytes([l0, l1]) as i32;
      let b = i16::from_le_bytes([r0, r1]) as i32;
      *out = (((a + b) / 2) as i16).to_le_bytes();
    }
  }

  /// 8 bit → 16 bit: `(v - 128) * 256`.
  pub(super) fn bits8_to_16(src: &[u8], dst: &mut [u8]) {
    for (out, &v) in dst.as_chunks_mut::<2>().0.iter_mut().zip(src) {
      *out = (((v as i32 - 128) * 0x100) as i16).to_le_bytes();
    }
  }
}

#[cfg(not(target_feature = "simd128"))]
mod convert {
  /// `n` frames of mono into stereo.
  pub(super) fn mono16_to_stereo(src: &[u8], dst: &mut [u8], n: usize) {
    super::scalar::mono16_to_stereo(&src[..n * 2], &mut dst[..n * 4]);
  }

  /// `n` frames of stereo into mono.
  pub(super) fn stereo16_to_mono(src: &[u8], dst: &mut [u8], n: usize) {
    super::scalar::stereo16_to_mono(&src[..n * 4], &mut dst[..n * 2]);
  }

  /// `n` samples of 8 bits into 16.
  pub(super) fn bits8_to_16(src: &[u8], dst: &mut [u8], n: usize) {
    super::scalar::bits8_to_16(&src[..n], &mut dst[..n * 2]);
  }
}

#[cfg(target_feature = "simd128")]
mod convert {
  use core::arch::wasm32::*;

  /// `n` frames of mono into stereo, 4 a step: `i16x8_shuffle` doubles each lane.
  pub(super) fn mono16_to_stereo(src: &[u8], dst: &mut [u8], n: usize) {
    let (src, dst) = (&src[..n * 2], &mut dst[..n * 4]);
    let mut i = 0;
    while i + 4 <= n {
      // SAFETY: `i + 4 <= n` keeps the 8 bytes read and the 16 written inside
      // the buffers, which are cut to `n` frames, and wasm32 allows unaligned
      // vector access.
      unsafe {
        // Load 8 bytes (4 i16 mono samples), zero-extend upper 8 bytes
        let input = v128_load64_zero(src.as_ptr().add(i * 2) as *const u64);
        // [s0,s1,s2,s3,_,_,_,_] → [s0,s0,s1,s1,s2,s2,s3,s3]
        let result = i16x8_shuffle::<0, 0, 1, 1, 2, 2, 3, 3>(input, input);
        v128_store(dst.as_mut_ptr().add(i * 4) as *mut v128, result);
      }
      i += 4;
    }
    super::scalar::mono16_to_stereo(&src[i * 2..], &mut dst[i * 4..]);
  }

  /// `n` frames of stereo into mono, 4 a step. Matches the scalar `(a + b) / 2`
  /// (truncation toward zero) for all values.
  pub(super) fn stereo16_to_mono(src: &[u8], dst: &mut [u8], n: usize) {
    let (src, dst) = (&src[..n * 4], &mut dst[..n * 2]);
    let mut i = 0;
    while i + 4 <= n {
      // SAFETY: `i + 4 <= n` keeps the 16 bytes read and the 8 written inside
      // the buffers, which are cut to `n` frames, and wasm32 allows unaligned
      // vector access.
      unsafe {
        // Load 16 bytes = 4 stereo pairs as [L0,R0,L1,R1,L2,R2,L3,R3] in i16x8
        let input = v128_load(src.as_ptr().add(i * 4) as *const v128);
        // Pairwise signed add → i32x4: [(L0+R0),(L1+R1),(L2+R2),(L3+R3)]
        let sums = i32x4_extadd_pairwise_i16x8(input);
        // Truncation-toward-zero division by 2:
        //   For negative odd sums, arithmetic right shift rounds toward -∞
        //   but integer division rounds toward 0.  Correction: add 1 to negative sums.
        let sign = i32x4_shr(sums, 31); // 0xFFFFFFFF for negative, 0 for non-negative
        let correction = v128_and(sign, i32x4_splat(1));
        let avgs = i32x4_shr(i32x4_add(sums, correction), 1);
        // Narrow i32x4 → i16: lower 4 lanes from avgs, upper 4 discarded. The
        // mean of two i16 is an i16, so the narrowing never saturates.
        let result = i16x8_narrow_i32x4(avgs, avgs);
        // Write lower 8 bytes (4 i16 mono samples)
        (dst.as_mut_ptr().add(i * 2) as *mut i64).write_unaligned(i64x2_extract_lane::<0>(result));
      }
      i += 4;
    }
    super::scalar::stereo16_to_mono(&src[i * 4..], &mut dst[i * 2..]);
  }

  /// `n` samples of 8 bits into 16, 8 a step. Exact: the multiplication is
  /// lossless.
  pub(super) fn bits8_to_16(src: &[u8], dst: &mut [u8], n: usize) {
    let (src, dst) = (&src[..n], &mut dst[..n * 2]);
    let mut i = 0;
    while i + 8 <= n {
      // SAFETY: `i + 8 <= n` keeps the 8 bytes read and the 16 written inside
      // the buffers, which are cut to `n` samples, and wasm32 allows unaligned
      // vector access.
      unsafe {
        // Load 8 u8s into lower 8 lanes, upper 8 lanes = 0
        let input = v128_load64_zero(src.as_ptr().add(i) as *const u64);
        // Zero-extend u8×8 → i16×8, centre on 0, then × 256.
        let extended = i16x8_extend_low_u8x16(input);
        let centered = i16x8_sub(extended, i16x8_splat(128));
        let result = i16x8_shl(centered, 8);
        v128_store(dst.as_mut_ptr().add(i * 2) as *mut v128, result);
      }
      i += 8;
    }
    super::scalar::bits8_to_16(&src[i..], &mut dst[i * 2..]);
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  fn le16(values: &[i16]) -> Vec<u8> {
    values.iter().flat_map(|v| v.to_le_bytes()).collect()
  }

  /// Every frame comes over, as in the C++'s `_Convert_ChannelNum`; the
  /// buffer was half the size and only the first half of the frames did.
  #[test]
  fn folds_every_stereo_frame_to_mono() {
    let stereo: Vec<i16> = (0..9).flat_map(|i| [i * 100, -i * 100 + 1]).collect();
    let mut pcm = Pcm::from_samples(2, 44100, 16, le16(&stereo)).unwrap();
    pcm.convert(1, 44100, 16).unwrap();
    let mono: Vec<i16> = (0..9).map(|i| (i * 100 + (-i * 100 + 1)) / 2).collect();
    assert_eq!(pcm.samples(), le16(&mono));

    let mut pcm = Pcm::from_samples(2, 44100, 8, vec![10, 20, 30, 41, 200, 100]).unwrap();
    pcm.convert(1, 44100, 8).unwrap();
    assert_eq!(pcm.samples(), [15, 35, 150]);
  }

  /// Every sample comes over, one byte each, as in the C++'s
  /// `_Convert_BitPerSample`; the buffer was half the size.
  #[test]
  fn narrows_every_sample_to_8_bits() {
    let mut pcm = Pcm::from_samples(2, 44100, 16, le16(&[0, 0x100, -0x100, 0x7fff])).unwrap();
    pcm.convert(2, 44100, 8).unwrap();
    assert_eq!(pcm.samples(), [128, 129, 127, 255]);
  }
}

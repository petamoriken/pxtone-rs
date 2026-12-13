use crate::buffer::zeroed;
use crate::error::PxtoneError;
use crate::event::EVENT_DEFAULT_BASIC_KEY;
use crate::pulse::frequency::FrequencyTable;
use crate::pulse::noise::Noise;
use crate::pulse::noise_builder::build_noise;
use crate::pulse::oscillator::{Oscillator, Point};
use crate::pulse::pcm::Pcm;
use crate::reader::Reader;
use crate::unit::MAX_UNIT_CONTROL_VOICE;
use alloc::{string::String, vec, vec::Vec};
use tinyvec::TinyVec;

// ---- Constants ----
pub(crate) const BUFSIZE_TIMEPAN: usize = 0x40;

/// Channels, sample rate, and bit depth used when rendering voice buffers.
const RENDER_CHANNELS: u8 = 2;
const RENDER_SAMPLE_RATE: u32 = 44100;
const RENDER_BITS_PER_SAMPLE: u8 = 16;

/// Frame count for one cycle of a coordinate/overtone oscillator voice.
const PTV_BODY_FRAMES: u32 = 400;

pub(crate) const VOICE_FLAG_WAVELOOP: u32 = 0x00000001;
pub(crate) const VOICE_FLAG_SMOOTH: u32 = 0x00000002;
pub(crate) const VOICE_FLAG_BEATFIT: u32 = 0x00000004;
pub(crate) const VOICE_FLAG_UNCOVERED: u32 = 0xfffffff8;

const DATA_FLAG_WAVE: u32 = 0x00000001;
const DATA_FLAG_ENVELOPE: u32 = 0x00000002;
const DATA_FLAG_UNCOVERED: u32 = 0xfffffffc;

// ---- Waveform / Envelope ----

/// Oscillator waveform shape, used by `Coordinate` and `Overtone` voice types.
#[derive(Clone, Debug, Default)]
pub(crate) struct VoiceWave {
  /// Number of sample frames in one oscillation cycle (wave resolution).
  pub(crate) resolution: u32,
  /// Waveform points. In `Coordinate` mode each entry is `(position 0..reso, amplitude -128..127)`;
  /// in `Overtone` mode each entry is `(harmonic number, amplitude)`.
  pub(crate) points: TinyVec<[(i32, i32); 8]>,
}

/// Amplitude envelope definition attached to a voice layer.
#[derive(Clone, Debug, Default)]
pub(crate) struct VoiceEnvelope {
  /// Frames per second of the envelope timeline.
  pub(crate) fps: u32,
  /// Number of points in the attack (head) phase.
  pub(crate) head_count: u32,
  /// Number of points in the sustain (body) phase. Always `0` in the current format.
  pub(crate) body_count: u32,
  /// Number of points in the release (tail) phase. Always `1` in the current format.
  pub(crate) tail_count: u32,
  /// Envelope points ordered head → body → tail.
  /// Each entry is `(duration in frames, volume 0–100)`.
  pub(crate) points: TinyVec<[(i32, i32); 8]>,
}

// ---- Voice data ----

/// Type-specific synthesis data for one voice layer.
pub(crate) enum VoiceData {
  /// Coordinate-based oscillator waveform synthesis.
  Coordinate {
    wave: VoiceWave,
    envelope: VoiceEnvelope,
  },
  /// Overtone-based oscillator waveform synthesis.
  Overtone {
    wave: VoiceWave,
    envelope: VoiceEnvelope,
  },
  /// Raw PCM sample playback.
  Sampling(PcmMeta),
  /// PTN noise generator.
  Noise(Noise),
  /// OGG Vorbis stream.
  OggVorbis(OggMeta),
}

impl Default for VoiceData {
  fn default() -> Self {
    VoiceData::Coordinate {
      wave: VoiceWave::default(),
      envelope: VoiceEnvelope::default(),
    }
  }
}

// ---- Unit (design data) ----

/// Design parameters for one voice layer within an instrument.
pub(crate) struct VoiceUnit {
  /// Base pitch in raw pxtone key units. Event KEY values are relative to this.
  /// The default `EVENT_DEFAULT_BASIC_KEY` (`0x4500`) is the reference concert pitch.
  pub(crate) basic_key: u32,
  /// Base volume (0–128).
  pub(crate) volume: u32,
  /// Stereo pan position: `0` = full left, `64` = center, `128` = full right.
  pub(crate) pan: u32,
  /// Pitch fine-tuning multiplier applied on top of `basic_key`.
  pub(crate) tuning: f32,
  /// Combination of `VOICE_FLAG_*` constants (loop, smooth, beat-fit, etc.).
  pub(crate) voice_flags: u32,
  /// Synthesis algorithm and its associated data.
  pub(crate) data: VoiceData,
}

impl Default for VoiceUnit {
  fn default() -> Self {
    Self {
      basic_key: EVENT_DEFAULT_BASIC_KEY,
      volume: 128,
      pan: 64,
      tuning: 1.0,
      voice_flags: VOICE_FLAG_SMOOTH,
      data: VoiceData::default(),
    }
  }
}

// ---- Lazy binary data references ----

/// Metadata and file-offset reference for a lazily-loaded PCM sample block.
///
/// The actual sample bytes are not loaded during `read()`; they are read from
/// `raw_data` in `tones_ready()` using `data_offset` and `data_size`.
#[derive(Clone, Copy, Debug)]
pub(crate) struct PcmMeta {
  pub(crate) channels: u8,
  pub(crate) bits_per_sample: u8,
  pub(crate) sample_rate: u32,
  pub(crate) frame_count: u32,
  pub(crate) data_offset: u64,
  pub(crate) data_size: u32,
}

/// OGG Vorbis stream metadata and file-offset reference.
///
/// The compressed bitstream is not loaded during `read()`; it is read from
/// `raw_data` in `tones_ready()` using `data_offset` and `data_size`.
#[derive(Clone, Copy, Debug)]
pub(crate) struct OggMeta {
  /// The frame count the material header states. Only a capacity hint: the
  /// C++ decodes with the stream's own channels, rate and length, and never
  /// reads the header's back.
  pub(crate) frame_count: u32,
  pub(crate) data_offset: u64,
  pub(crate) data_size: u32,
}

// ---- Instance (synthesis buffer) ----

/// Pre-rendered synthesis buffer for one voice layer, rebuilt at playback start.
/// All sample counts and the `samples` buffer are normalized to 44100 Hz stereo 16-bit PCM.
#[derive(Default)]
pub(crate) struct VoiceInstance {
  /// Sample frames in the attack (pre-loop) section.
  pub(crate) head_frames: u32,
  /// Sample frames in the loop body.
  pub(crate) body_frames: u32,
  /// Sample frames in the release (post-loop) section.
  pub(crate) tail_frames: u32,
  /// Rendered waveform as stereo 16-bit frames at 44100 Hz.
  pub(crate) samples: Vec<[i16; 2]>,
  /// Amplitude envelope table; one byte per frame, range 0–128.
  pub(crate) envelope: Vec<u8>,
  /// Number of valid frames in `envelope`.
  pub(crate) envelope_size: u32,
  /// Release duration in sample frames.
  pub(crate) envelope_release: u32,
  /// Set to `true` if the waveform clipped during synthesis.
  pub(crate) clipped: bool,
}

impl VoiceInstance {
  /// Gets one stereo frame, or silence when `frame` is out of range.
  #[inline]
  pub(crate) fn get_frame(&self, frame: usize) -> [i16; 2] {
    self.samples.get(frame).copied().unwrap_or([0, 0])
  }
}

/// Reinterprets an interleaved stereo 16-bit little-endian PCM byte buffer as frames.
/// A trailing partial frame (if any) is dropped.
fn frames_from_le_bytes(bytes: &[u8]) -> Result<Vec<[i16; 2]>, PxtoneError> {
  let (frames, _) = bytes.as_chunks::<4>();
  let mut out = Vec::new();
  out
    .try_reserve_exact(frames.len())
    .map_err(|_| PxtoneError::OutOfMemory)?;
  out.extend(
    frames
      .iter()
      .map(|&[l0, l1, r0, r1]| [i16::from_le_bytes([l0, l1]), i16::from_le_bytes([r0, r1])]),
  );
  Ok(out)
}

// ---- Woice ----

/// An instrument in a pxtone song, comprising one or more voice layers.
pub(crate) struct Woice {
  /// Instrument name.
  pub(crate) name: String,
  /// Extra pitch tuning from legacy x3x-format data. `0.0` means no additional tuning.
  pub(crate) x3x_tuning: f32,
  /// Base pitch key from legacy x3x-format data.
  pub(crate) x3x_basic_key: u32,
  /// Voice layer design data (one entry per layer).
  pub(crate) voices: Vec<VoiceUnit>,
  /// Pre-rendered synthesis buffers, one per voice layer. Rebuilt by `tones_ready`.
  pub(crate) instances: Vec<VoiceInstance>,
}

impl Default for Woice {
  fn default() -> Self {
    Self {
      name: String::new(),
      x3x_tuning: 0.0,
      x3x_basic_key: 0,
      voices: Vec::new(),
      instances: Vec::new(),
    }
  }
}

impl Woice {
  pub(crate) fn new() -> Self {
    Self::default()
  }

  // ---- PCM material loading ----
  pub(crate) fn read_mate_pcm(&mut self, r: &mut Reader<'_>) -> Result<(), PxtoneError> {
    let _size = r.read_i32()?;
    // _MATERIALSTRUCT_PCM (24 bytes)
    let _x3x_unit_no = r.read_u16()?;
    let basic_key = r.read_u16()? as u32;
    let voice_flags = r.read_u32()?;
    let channels = r.read_u16()?;
    let bits_per_sample = r.read_u16()?;
    let sample_rate = r.read_u32()?;
    let tuning = r.read_f32()?;
    let data_size = r.read_u32()?;

    if voice_flags & VOICE_FLAG_UNCOVERED != 0 {
      return Err(PxtoneError::UnknownFormat);
    }

    // Checked before narrowing, so that 256 channels is not taken for 0 nor
    // 257 for mono. The C++ takes any count and rate here and only fails in
    // `Convert`, which handles mono and stereo; with 0 channels it divides by
    // zero first, and a rate of 0 sizes the converted buffer at infinity.
    if bits_per_sample != 8 && bits_per_sample != 16 {
      return Err(PxtoneError::UnknownFormat);
    }
    if !matches!(channels, 1 | 2) || sample_rate == 0 {
      return Err(PxtoneError::UnknownFormat);
    }
    let (channels, bits_per_sample) = (channels as u8, bits_per_sample as u8);
    let frame_count = data_size / (bits_per_sample as u32 / 8 * channels as u32);
    let data_offset = r.position();
    r.skip(data_size as u64)?;

    let unit = VoiceUnit {
      basic_key,
      tuning,
      voice_flags,
      data: VoiceData::Sampling(PcmMeta {
        channels,
        bits_per_sample,
        sample_rate,
        frame_count,
        data_offset,
        data_size,
      }),
      ..Default::default()
    };
    self.x3x_basic_key = basic_key;
    self.x3x_tuning = 0.0;
    self.voices = vec![unit];
    Ok(())
  }

  // ---- PTN material loading ----
  pub(crate) fn read_mate_ptn(&mut self, r: &mut Reader<'_>) -> Result<(), PxtoneError> {
    let _size = r.read_i32()?;
    // _MATERIALSTRUCT_PTN (16 bytes)
    let _x3x_unit_no = r.read_u16()?;
    let basic_key = r.read_u16()? as u32;
    let voice_flags = r.read_u32()?;
    let tuning = r.read_f32()?;
    let rrr = r.read_i32()?;

    if !(0..=1).contains(&rrr) {
      return Err(PxtoneError::UnknownFormat);
    }

    let mut noise = Noise::new();
    noise.read(r)?;

    let unit = VoiceUnit {
      basic_key,
      tuning,
      voice_flags,
      data: VoiceData::Noise(noise),
      ..Default::default()
    };
    self.x3x_basic_key = basic_key;
    self.x3x_tuning = 0.0;
    self.voices = vec![unit];
    Ok(())
  }

  // ---- PTV material loading ----
  pub(crate) fn read_mate_ptv(&mut self, r: &mut Reader<'_>) -> Result<(), PxtoneError> {
    let _size = r.read_i32()?;
    // _MATERIALSTRUCT_PTV (12 bytes)
    let _x3x_unit_no = r.read_u16()?;
    let rrr = r.read_u16()?;
    let x3x_tuning = r.read_f32()?;
    let _ptv_size = r.read_i32()?;

    if rrr != 0 {
      return Err(PxtoneError::UnknownFormat);
    }

    self.x3x_tuning = if x3x_tuning != 1.0 { x3x_tuning } else { 0.0 };
    self.ptv_read(r)?;
    Ok(())
  }

  // ---- OGGV material loading ----
  pub(crate) fn read_mate_oggv(&mut self, r: &mut Reader<'_>) -> Result<(), PxtoneError> {
    let _size = r.read_i32()?;
    // _MATERIALSTRUCT_OGGV (12 bytes)
    let _xxx = r.read_u16()?;
    let basic_key = r.read_u16()? as u32;
    let voice_flags = r.read_u32()?;
    let tuning = r.read_f32()?;

    if voice_flags & VOICE_FLAG_UNCOVERED != 0 {
      return Err(PxtoneError::UnknownFormat);
    }

    let _channels = r.read_u32()?;
    let _sample_rate = r.read_u32()?;
    let frame_count = r.read_u32()?;
    let size = r.read_i32()?;
    let data_offset = r.position();
    r.skip(size as u64)?;

    let unit = VoiceUnit {
      basic_key,
      tuning,
      voice_flags,
      data: VoiceData::OggVorbis(OggMeta {
        frame_count,
        data_offset,
        data_size: size as u32,
      }),
      ..Default::default()
    };
    self.x3x_basic_key = basic_key;
    self.x3x_tuning = 0.0;
    self.voices = vec![unit];
    Ok(())
  }

  // ---- PTV loading (PTVOICE- format) ----
  fn ptv_read(&mut self, r: &mut Reader<'_>) -> Result<(), PxtoneError> {
    let mut code = [0u8; 8];
    r.read_exact(&mut code)?;
    if &code != b"PTVOICE-" {
      return Err(PxtoneError::InvalidCode);
    }

    let version = r.read_i32()?;
    let _total = r.read_i32()?;
    if version > 20060111 {
      return Err(PxtoneError::NewFormat);
    }

    let x3x_basic_key = r.read_var_u32()?;
    let work1 = r.read_var_u32()?;
    let work2 = r.read_var_u32()?;
    if work1 != 0 || work2 != 0 {
      return Err(PxtoneError::UnknownFormat);
    }
    let voice_count = r.read_var_u32()?;
    // A unit sounds at most this many voices of an instrument and keeps a
    // tone for each; the C++ reads any count and plays a third voice past
    // the end of its array.
    if voice_count as usize > MAX_UNIT_CONTROL_VOICE {
      return Err(PxtoneError::UnknownFormat);
    }

    self.x3x_basic_key = x3x_basic_key;
    self.voices.clear();

    for _ in 0..voice_count {
      let basic_key = r.read_var_u32()?;
      let volume = r.read_var_u32()?;
      let pan = r.read_var_u32()?;
      let tuning = f32::from_bits(r.read_var_u32()?);
      let voice_flags = r.read_var_u32()?;
      let data_flags = r.read_var_u32()?;

      if voice_flags & VOICE_FLAG_UNCOVERED != 0 {
        return Err(PxtoneError::UnknownFormat);
      }
      if data_flags & DATA_FLAG_UNCOVERED != 0 {
        return Err(PxtoneError::UnknownFormat);
      }

      let mut data = if data_flags & DATA_FLAG_WAVE != 0 {
        ptv_read_wave(r)?
      } else {
        VoiceData::default()
      };

      if data_flags & DATA_FLAG_ENVELOPE != 0 {
        match &mut data {
          VoiceData::Coordinate { envelope, .. } | VoiceData::Overtone { envelope, .. } => {
            ptv_read_envelope(r, envelope)?;
          }
          _ => {}
        }
      }

      self.voices.push(VoiceUnit {
        basic_key,
        volume,
        pan,
        tuning,
        voice_flags,
        data,
      });
    }
    Ok(())
  }

  // ---- Sample buffer preparation ----
  pub(crate) fn tone_ready_sample(
    &mut self,
    frequency: &FrequencyTable,
    raw_data: &[u8],
  ) -> Result<(), PxtoneError> {
    let channels = RENDER_CHANNELS;
    let sample_rate = RENDER_SAMPLE_RATE;
    let bits_per_sample = RENDER_BITS_PER_SAMPLE;

    self.instances.clear();
    for unit in &mut self.voices {
      let mut instance = VoiceInstance::default();
      let pan = unit.pan;
      let volume = unit.volume;
      match &mut unit.data {
        VoiceData::Sampling(meta) => {
          let slice = &raw_data[meta.data_offset as usize..][..meta.data_size as usize];
          let mut work = Pcm::create(
            meta.channels,
            meta.sample_rate,
            meta.bits_per_sample,
            meta.frame_count,
          )?;
          let copy_len = slice.len().min(work.samples().len());
          work.samples_mut()[..copy_len].copy_from_slice(&slice[..copy_len]);
          work.convert(channels, sample_rate, bits_per_sample)?;
          instance.head_frames = work.head_frames;
          instance.body_frames = work.body_frames;
          instance.tail_frames = work.tail_frames;
          instance.samples = frames_from_le_bytes(work.samples())?;
        }
        VoiceData::Coordinate { wave, .. } => {
          let body_frames = PTV_BODY_FRAMES;
          instance.body_frames = body_frames;
          instance.samples = vec![[0i16; 2]; body_frames as usize];
          update_wave_ptv(pan, volume, false, wave, &mut instance, channels);
        }
        VoiceData::Overtone { wave, .. } => {
          let body_frames = PTV_BODY_FRAMES;
          instance.body_frames = body_frames;
          instance.samples = vec![[0i16; 2]; body_frames as usize];
          update_wave_ptv(pan, volume, true, wave, &mut instance, channels);
        }
        VoiceData::Noise(noise) => {
          let pcm = build_noise(noise, channels, sample_rate, bits_per_sample, frequency)?;
          // After the render, which clamps the length to 480000 frames; read
          // before it, a longer design looped through frames it never had.
          // The C++ reads `get_smp_num_44k()` after `BuildNoise` too.
          instance.body_frames = noise.frame_count_44k;
          instance.samples = frames_from_le_bytes(pcm.samples())?;
        }
        VoiceData::OggVorbis(ogg) => {
          let slice = &raw_data[ogg.data_offset as usize..][..ogg.data_size as usize];
          let mut work = decode_ogg(slice, ogg.frame_count)?;
          // The C++ leaves the voice without samples when the conversion
          // fails (a stream of more than two channels, say) and carries on:
          // `Tone_Ready_sample` jumps to its end with `res` still `pxtnOK`.
          // Keeping the unconverted buffer read it as 44.1 kHz stereo.
          if work.convert(channels, sample_rate, bits_per_sample).is_ok() {
            instance.head_frames = work.head_frames;
            instance.body_frames = work.body_frames;
            instance.tail_frames = work.tail_frames;
            instance.samples = frames_from_le_bytes(work.samples())?;
          }
        }
      }
      self.instances.push(instance);
    }
    Ok(())
  }

  // ---- Envelope buffer preparation ----
  pub(crate) fn tone_ready_envelope(&mut self, sample_rate: u32) -> Result<(), PxtoneError> {
    for (unit, inst) in self.voices.iter().zip(self.instances.iter_mut()) {
      inst.envelope.clear();
      inst.envelope_size = 0;
      inst.envelope_release = 0;

      let env = match &unit.data {
        VoiceData::Coordinate { envelope, .. } | VoiceData::Overtone { envelope, .. } => envelope,
        _ => continue,
      };

      if env.head_count > 0 {
        let size: i32 = env.points[..env.head_count as usize]
          .iter()
          .map(|p| p.0)
          .sum();
        inst.envelope_size = (size as f64 * sample_rate as f64 / env.fps as f64) as u32;
        if inst.envelope_size == 0 {
          inst.envelope_size = 1;
        }

        inst.envelope = zeroed(inst.envelope_size as usize)?;

        // Convert points to sample_rate scale, the way the C++ does: a (0, 0)
        // point after the first is skipped, but the kept ones stay at their
        // own index and only the first `kept` are read. Skipping one in the
        // middle leaves a zeroed hole among them and drops the last point,
        // which packing them together did not.
        let head = &env.points[..env.head_count as usize];
        let mut pts = vec![(0i32, 0i32); head.len()];
        let mut offset = 0i32;
        let mut kept = 0;
        for (e, &(x, y)) in head.iter().enumerate() {
          if e == 0 || x != 0 || y != 0 {
            offset += (x as f64 * sample_rate as f64 / env.fps as f64) as i32;
            pts[e] = (offset, y);
            kept += 1;
          }
        }
        let pts = &pts[..kept];

        // Fill the envelope table with linear interpolation
        let mut e = 0usize;
        let mut start = (0i32, 0i32);
        for s in 0..inst.envelope_size as usize {
          while e < pts.len() && s as i32 >= pts[e].0 {
            start = pts[e];
            e += 1;
          }
          inst.envelope[s] = if e < pts.len() {
            let dx = pts[e].0 - start.0;
            let dy = pts[e].1 - start.1;
            let x = s as i32 - start.0;
            (start.1 + if dx > 0 { dy * x / dx } else { 0 }) as u8
          } else {
            start.1 as u8
          };
        }
      }

      if env.tail_count > 0 {
        let tail_idx = env.head_count as usize;
        inst.envelope_release =
          (env.points[tail_idx].0 as f64 * sample_rate as f64 / env.fps as f64) as u32;
      }
    }
    Ok(())
  }

  pub(crate) fn tone_ready(
    &mut self,
    frequency: &FrequencyTable,
    sample_rate: u32,
    raw_data: &[u8],
  ) -> Result<(), PxtoneError> {
    self.tone_ready_sample(frequency, raw_data)?;
    self.tone_ready_envelope(sample_rate)?;
    Ok(())
  }
}

// ---- PTV wave-reading helpers ----
fn ptv_read_wave(r: &mut Reader<'_>) -> Result<VoiceData, PxtoneError> {
  let vtype = r.read_var_u32()?;
  match vtype {
    0 => {
      let num = r.read_var_u32()?;
      let reso = r.read_var_u32()?;
      let mut wave = VoiceWave {
        resolution: reso,
        points: TinyVec::new(),
      };
      for _ in 0..num {
        let x = r.read_u8()? as i32;
        let y = r.read_i8()? as i32;
        wave.points.push((x, y));
      }
      Ok(VoiceData::Coordinate {
        wave,
        envelope: VoiceEnvelope::default(),
      })
    }
    1 => {
      let num = r.read_var_u32()?;
      let mut wave = VoiceWave::default();
      for _ in 0..num {
        let x = r.read_var_i32()?;
        let y = r.read_var_i32()?;
        wave.points.push((x, y));
      }
      Ok(VoiceData::Overtone {
        wave,
        envelope: VoiceEnvelope::default(),
      })
    }
    _ => Err(PxtoneError::Unsupported("voice type")),
  }
}

fn ptv_read_envelope(r: &mut Reader<'_>, envelope: &mut VoiceEnvelope) -> Result<(), PxtoneError> {
  let fps = r.read_var_u32()?;
  let head_count = r.read_var_u32()?;
  let body_count = r.read_var_u32()?;
  let tail_count = r.read_var_u32()?;
  if body_count != 0 {
    return Err(PxtoneError::UnknownFormat);
  }
  if tail_count != 1 {
    return Err(PxtoneError::UnknownFormat);
  }
  // The points' x are in frames of `fps`, so 0 makes every duration
  // infinite; the C++ casts that to `int32_t`, which is undefined.
  if fps == 0 {
    return Err(PxtoneError::UnknownFormat);
  }

  envelope.fps = fps;
  envelope.head_count = head_count;
  envelope.body_count = body_count;
  envelope.tail_count = tail_count;

  // Wrapping, a head count near `u32::MAX` read no points at all and left
  // `tone_ready_envelope` slicing that many out of none.
  let total = head_count
    .checked_add(body_count + tail_count)
    .ok_or(PxtoneError::UnknownFormat)?;
  for _ in 0..total {
    let x = r.read_var_i32()?;
    let y = r.read_var_i32()?;
    envelope.points.push((x, y));
  }
  Ok(())
}

// ---- PTV wave buffer update ----
fn update_wave_ptv(
  pan: u32,
  volume: u32,
  is_overtone: bool,
  wave: &VoiceWave,
  instance: &mut VoiceInstance,
  channels: u8,
) {
  let pan_vol: [i32; 2] = match (channels, pan) {
    (2, p) if p > 64 => [128 - p as i32, 64],
    (2, p) if p < 64 => [64, p as i32],
    _ => [64, 64],
  };

  let pts: Vec<Point> = wave.points.iter().map(|&(x, y)| Point { x, y }).collect();
  let mut osci = Oscillator::new();
  osci.ready_get_sample(pts, volume, instance.body_frames, wave.resolution);

  let mut clipped = false;
  for s in 0..instance.body_frames {
    let osc = if is_overtone {
      osci.get_one_sample_overtone(s)
    } else {
      osci.get_one_sample_coordinate(s)
    };
    let frame = &mut instance.samples[s as usize];
    for (c, &pv) in pan_vol.iter().enumerate().take(channels as usize) {
      let raw = osc * pv as f64 / 64.0;
      if raw.abs() > 1.0 {
        clipped = true;
      }
      let work = raw.clamp(-1.0, 1.0);
      frame[c] = (work * 32767.0) as i16;
    }
  }
  instance.clipped = clipped;
}

// ---- OGG Vorbis decode (lewton) ----
//
// Decodes the whole stream as 16 bit little endian samples, with the
// channels and rate the stream itself states, as `pxtnPulse_Oggv::Decode`
// does (`vi->channels`, `vi->rate`, `ov_pcm_total`). The material header
// repeats them, but nothing makes it agree: trusting it read a stereo stream
// as mono when it said so, and a stated length of 2^28 frames allocated a
// gigabyte for a file of a few bytes.
fn decode_ogg(data: &[u8], frames_hint: u32) -> Result<Pcm, PxtoneError> {
  use lewton::inside_ogg::OggStreamReader;

  let mut reader = OggStreamReader::new(data).map_err(PxtoneError::OggVorbis)?;
  let channels = reader.ident_hdr.audio_channels;
  let sample_rate = reader.ident_hdr.audio_sample_rate;

  // The header's length saves the reallocations when it is right; capped so
  // that a wrong one cannot reserve more than any Vorbis stream of this size
  // decodes to (a few kilobits a second at the very least).
  let hint = (frames_hint as usize * channels as usize * 2).min(data.len().saturating_mul(256));
  let mut samples = Vec::new();
  let _ = samples.try_reserve_exact(hint);

  while let Some(pck) = reader
    .read_dec_packet_itl()
    .map_err(PxtoneError::OggVorbis)?
  {
    samples
      .try_reserve(pck.len() * 2)
      .map_err(|_| PxtoneError::OutOfMemory)?;
    samples.extend(pck.iter().flat_map(|s| s.to_le_bytes()));
  }
  Pcm::from_samples(channels, sample_rate, 16, samples)
}

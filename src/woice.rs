use crate::buffer::zeroed;
use crate::error::PxtoneError;
use crate::event::EVENT_DEFAULT_BASIC_KEY;
use crate::pulse::frequency::FrequencyTable;
use crate::pulse::noise::Noise;
use crate::pulse::noise_builder::build_noise;
use crate::pulse::oscillator::Oscillator;
use crate::pulse::pcm::Pcm;
use crate::reader::Reader;
use crate::unit::MAX_UNIT_CONTROL_VOICE;
use alloc::{vec, vec::Vec};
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

/// Oscillator waveform shape of a PTV voice.
#[derive(Clone, Debug, Default)]
pub(crate) struct VoiceWave {
  /// Whether the points are harmonics rather than coordinates.
  pub(crate) overtone: bool,
  /// Number of sample frames in one oscillation cycle (wave resolution).
  /// Coordinates only.
  pub(crate) resolution: u32,
  /// Waveform points. As coordinates each entry is `(position 0..reso, amplitude -128..127)`;
  /// as overtones each entry is `(harmonic number, amplitude)`.
  pub(crate) points: TinyVec<[(i32, i32); 8]>,
}

/// Amplitude envelope of a PTV voice.
///
/// The format has room for a sustained body between the head and the tail,
/// but the reader refuses any envelope that uses it, and any tail but one
/// point long.
#[derive(Clone, Debug, Default)]
pub(crate) struct VoiceEnvelope {
  /// Frames per second of the envelope timeline. Never 0.
  pub(crate) fps: u32,
  /// The attack. Each entry is `(duration in frames, volume 0–100)`.
  pub(crate) head: TinyVec<[(i32, i32); 8]>,
  /// Duration of the release, in frames.
  pub(crate) release: i32,
}

// ---- Voice data ----

/// Type-specific synthesis data for one voice layer.
pub(crate) enum VoiceData {
  /// An oscillator waveform, with the envelope if the voice has one.
  Wave {
    wave: VoiceWave,
    envelope: Option<VoiceEnvelope>,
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
    VoiceData::Wave {
      wave: VoiceWave::default(),
      envelope: None,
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

/// Where in the file a material's data is. It is not copied out during
/// `read()`: `tones_ready()` decodes it straight from the bytes `read()` kept.
#[derive(Clone, Copy, Debug)]
pub(crate) struct DataRange {
  pub(crate) offset: u64,
  pub(crate) size: u32,
}

impl DataRange {
  fn slice(self, raw_data: &[u8]) -> &[u8] {
    &raw_data[self.offset as usize..][..self.size as usize]
  }
}

/// A PCM sample block.
#[derive(Clone, Copy, Debug)]
pub(crate) struct PcmMeta {
  pub(crate) channels: u8,
  pub(crate) bits_per_sample: u8,
  pub(crate) sample_rate: u32,
  pub(crate) frame_count: u32,
  pub(crate) data: DataRange,
}

/// An OGG Vorbis stream.
#[derive(Clone, Copy, Debug)]
pub(crate) struct OggMeta {
  /// The frame count the material header states. Only a capacity hint: the
  /// C++ decodes with the stream's own channels, rate and length, and never
  /// reads the header's back.
  pub(crate) frame_count: u32,
  pub(crate) data: DataRange,
}

// ---- Instance (synthesis buffer) ----

/// Pre-rendered synthesis buffer for one voice layer, rebuilt at playback start.
/// All sample counts and the `samples` buffer are normalized to 44100 Hz stereo 16-bit PCM.
#[derive(Default)]
pub(crate) struct VoiceInstance {
  /// Sample frames in the loop body.
  pub(crate) body_frames: u32,
  /// Rendered waveform as stereo 16-bit frames at 44100 Hz.
  pub(crate) samples: Vec<[i16; 2]>,
  /// Amplitude envelope table; one byte per frame, range 0–128.
  pub(crate) envelope: Vec<u8>,
  /// Number of valid frames in `envelope`.
  pub(crate) envelope_size: u32,
  /// Release duration in sample frames.
  pub(crate) envelope_release: u32,
}

impl VoiceInstance {
  /// Gets one stereo frame, or silence when `frame` is out of range.
  #[inline]
  pub(crate) fn get_frame(&self, frame: usize) -> [i16; 2] {
    self.samples.get(frame).copied().unwrap_or([0, 0])
  }

  /// Takes the frames of a converted material.
  fn from_pcm(pcm: &Pcm) -> Result<Self, PxtoneError> {
    Ok(Self {
      body_frames: pcm.frames,
      samples: frames_from_le_bytes(pcm.samples())?,
      ..Self::default()
    })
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
#[derive(Default)]
pub(crate) struct Woice {
  /// Extra pitch tuning from legacy x3x-format data. `0.0` means no additional tuning.
  pub(crate) x3x_tuning: f32,
  /// Base pitch key from legacy x3x-format data.
  pub(crate) x3x_basic_key: u32,
  /// Voice layer design data (one entry per layer).
  pub(crate) voices: Vec<VoiceUnit>,
  /// Pre-rendered synthesis buffers, one per voice layer. Rebuilt by `tones_ready`.
  pub(crate) instances: Vec<VoiceInstance>,
}

impl Woice {
  /// An instrument of the one voice the PCM, PTN and OGGV materials hold.
  fn single(basic_key: u32, tuning: f32, voice_flags: u32, data: VoiceData) -> Self {
    Self {
      x3x_basic_key: basic_key,
      voices: vec![VoiceUnit {
        basic_key,
        tuning,
        voice_flags,
        data,
        ..Default::default()
      }],
      ..Default::default()
    }
  }

  // ---- PCM material loading ----
  pub(crate) fn read_mate_pcm(r: &mut Reader<'_>) -> Result<Self, PxtoneError> {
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
    let data = skip_data(r, data_size)?;

    let meta = PcmMeta {
      channels,
      bits_per_sample,
      sample_rate,
      frame_count,
      data,
    };
    Ok(Self::single(
      basic_key,
      tuning,
      voice_flags,
      VoiceData::Sampling(meta),
    ))
  }

  // ---- PTN material loading ----
  pub(crate) fn read_mate_ptn(r: &mut Reader<'_>) -> Result<Self, PxtoneError> {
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
    Ok(Self::single(
      basic_key,
      tuning,
      voice_flags,
      VoiceData::Noise(noise),
    ))
  }

  // ---- OGGV material loading ----
  pub(crate) fn read_mate_oggv(r: &mut Reader<'_>) -> Result<Self, PxtoneError> {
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
    let data = skip_data(r, size as u32)?;

    let meta = OggMeta { frame_count, data };
    Ok(Self::single(
      basic_key,
      tuning,
      voice_flags,
      VoiceData::OggVorbis(meta),
    ))
  }

  // ---- PTV material loading ----
  pub(crate) fn read_mate_ptv(r: &mut Reader<'_>) -> Result<Self, PxtoneError> {
    let _size = r.read_i32()?;
    // _MATERIALSTRUCT_PTV (12 bytes)
    let _x3x_unit_no = r.read_u16()?;
    let rrr = r.read_u16()?;
    let x3x_tuning = r.read_f32()?;
    let _ptv_size = r.read_i32()?;

    if rrr != 0 {
      return Err(PxtoneError::UnknownFormat);
    }

    let (x3x_basic_key, voices) = ptv_read(r)?;
    Ok(Self {
      x3x_tuning: if x3x_tuning != 1.0 { x3x_tuning } else { 0.0 },
      x3x_basic_key,
      voices,
      instances: Vec::new(),
    })
  }

  // ---- Instances ----

  /// Renders every voice into an instance the mixer plays.
  pub(crate) fn tone_ready(
    &mut self,
    frequency: &FrequencyTable,
    sample_rate: u32,
    raw_data: &[u8],
  ) -> Result<(), PxtoneError> {
    self.instances.clear();
    for voice in &mut self.voices {
      let mut instance = voice.render(frequency, raw_data)?;
      if let VoiceData::Wave {
        envelope: Some(envelope),
        ..
      } = &voice.data
      {
        envelope.render(&mut instance, sample_rate)?;
      }
      self.instances.push(instance);
    }
    Ok(())
  }
}

/// Notes where the `size` bytes of a material's data are, and steps over them.
fn skip_data(r: &mut Reader<'_>, size: u32) -> Result<DataRange, PxtoneError> {
  let offset = r.position();
  r.skip(size as u64)?;
  Ok(DataRange { offset, size })
}

impl VoiceUnit {
  /// The voice's samples, as stereo 16 bit frames at 44100 Hz.
  fn render(
    &mut self,
    frequency: &FrequencyTable,
    raw_data: &[u8],
  ) -> Result<VoiceInstance, PxtoneError> {
    match &mut self.data {
      VoiceData::Sampling(meta) => {
        let slice = meta.data.slice(raw_data);
        let mut work = Pcm::create(
          meta.channels,
          meta.sample_rate,
          meta.bits_per_sample,
          meta.frame_count,
        )?;
        let copy_len = slice.len().min(work.samples().len());
        work.samples_mut()[..copy_len].copy_from_slice(&slice[..copy_len]);
        work.convert(RENDER_CHANNELS, RENDER_SAMPLE_RATE, RENDER_BITS_PER_SAMPLE)?;
        VoiceInstance::from_pcm(&work)
      }
      VoiceData::Wave { wave, .. } => Ok(render_wave(self.pan, self.volume, wave)),
      VoiceData::Noise(noise) => {
        let pcm = build_noise(
          noise,
          RENDER_CHANNELS,
          RENDER_SAMPLE_RATE,
          RENDER_BITS_PER_SAMPLE,
          frequency,
        )?;
        Ok(VoiceInstance {
          // After the render, which clamps the length to 480000 frames; read
          // before it, a longer design looped through frames it never had.
          // The C++ reads `get_smp_num_44k()` after `BuildNoise` too.
          body_frames: noise.frame_count_44k,
          samples: frames_from_le_bytes(pcm.samples())?,
          ..VoiceInstance::default()
        })
      }
      VoiceData::OggVorbis(ogg) => {
        let mut work = decode_ogg(ogg.data.slice(raw_data), ogg.frame_count)?;
        // The C++ leaves the voice without samples when the conversion
        // fails (a stream of more than two channels, say) and carries on:
        // `Tone_Ready_sample` jumps to its end with `res` still `pxtnOK`.
        // Keeping the unconverted buffer read it as 44.1 kHz stereo.
        match work.convert(RENDER_CHANNELS, RENDER_SAMPLE_RATE, RENDER_BITS_PER_SAMPLE) {
          Ok(()) => VoiceInstance::from_pcm(&work),
          Err(_) => Ok(VoiceInstance::default()),
        }
      }
    }
  }
}

impl VoiceEnvelope {
  /// A duration in frames of `fps`, in samples of `sample_rate`.
  fn to_samples(&self, x: i32, sample_rate: u32) -> f64 {
    x as f64 * sample_rate as f64 / self.fps as f64
  }

  /// Fills in the instance's envelope table and release at `sample_rate`.
  fn render(&self, inst: &mut VoiceInstance, sample_rate: u32) -> Result<(), PxtoneError> {
    let head = self.head.as_slice();
    if !head.is_empty() {
      let size: i32 = head.iter().map(|p| p.0).sum();
      inst.envelope_size = (self.to_samples(size, sample_rate) as u32).max(1);
      inst.envelope = zeroed(inst.envelope_size as usize)?;

      // Convert points to sample_rate scale, the way the C++ does: a (0, 0)
      // point after the first is skipped, but the kept ones stay at their
      // own index and only the first `kept` are read. Skipping one in the
      // middle leaves a zeroed hole among them and drops the last point,
      // which packing them together did not.
      let mut pts = vec![(0i32, 0i32); head.len()];
      let mut offset = 0i32;
      let mut kept = 0;
      for (e, &(x, y)) in head.iter().enumerate() {
        if e == 0 || x != 0 || y != 0 {
          offset += self.to_samples(x, sample_rate) as i32;
          pts[e] = (offset, y);
          kept += 1;
        }
      }
      let pts = &pts[..kept];

      // Fill the envelope table with linear interpolation
      let mut e = 0usize;
      let mut start = (0i32, 0i32);
      for (s, slot) in inst.envelope.iter_mut().enumerate() {
        while e < pts.len() && s as i32 >= pts[e].0 {
          start = pts[e];
          e += 1;
        }
        *slot = match pts.get(e) {
          Some(&(x, y)) => {
            let dx = x - start.0;
            let dy = y - start.1;
            let x = s as i32 - start.0;
            (start.1 + if dx > 0 { dy * x / dx } else { 0 }) as u8
          }
          None => start.1 as u8,
        };
      }
    }

    inst.envelope_release = self.to_samples(self.release, sample_rate) as u32;
    Ok(())
  }
}

// ---- PTV loading (PTVOICE- format) ----

/// Reads a PTV voice: its x3x basic key, and its voices.
fn ptv_read(r: &mut Reader<'_>) -> Result<(u32, Vec<VoiceUnit>), PxtoneError> {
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

  let mut voices = Vec::with_capacity(voice_count as usize);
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

    let wave = if data_flags & DATA_FLAG_WAVE != 0 {
      ptv_read_wave(r)?
    } else {
      VoiceWave::default()
    };
    let envelope = if data_flags & DATA_FLAG_ENVELOPE != 0 {
      Some(ptv_read_envelope(r)?)
    } else {
      None
    };

    voices.push(VoiceUnit {
      basic_key,
      volume,
      pan,
      tuning,
      voice_flags,
      data: VoiceData::Wave { wave, envelope },
    });
  }
  Ok((x3x_basic_key, voices))
}

fn ptv_read_wave(r: &mut Reader<'_>) -> Result<VoiceWave, PxtoneError> {
  let mut wave = VoiceWave::default();
  match r.read_var_u32()? {
    0 => {
      let num = r.read_var_u32()?;
      wave.resolution = r.read_var_u32()?;
      for _ in 0..num {
        let x = r.read_u8()? as i32;
        let y = r.read_i8()? as i32;
        wave.points.push((x, y));
      }
    }
    1 => {
      wave.overtone = true;
      let num = r.read_var_u32()?;
      for _ in 0..num {
        let x = r.read_var_i32()?;
        let y = r.read_var_i32()?;
        wave.points.push((x, y));
      }
    }
    _ => return Err(PxtoneError::Unsupported("voice type")),
  }
  Ok(wave)
}

fn ptv_read_envelope(r: &mut Reader<'_>) -> Result<VoiceEnvelope, PxtoneError> {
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

  // A head count near `u32::MAX` makes the total wrap, which reads no points
  // at all in the C++.
  head_count
    .checked_add(body_count + tail_count)
    .ok_or(PxtoneError::UnknownFormat)?;
  let mut head = TinyVec::new();
  for _ in 0..head_count {
    let x = r.read_var_i32()?;
    let y = r.read_var_i32()?;
    head.push((x, y));
  }
  let release = r.read_var_i32()?;
  let _volume = r.read_var_i32()?;
  Ok(VoiceEnvelope { fps, head, release })
}

// ---- PTV wave buffer ----

/// One cycle of a PTV voice's waveform, panned and scaled into 16 bit frames.
fn render_wave(pan: u32, volume: u32, wave: &VoiceWave) -> VoiceInstance {
  let pan_vol: [i32; 2] = match pan {
    p if p > 64 => [128 - p as i32, 64],
    p if p < 64 => [64, p as i32],
    _ => [64, 64],
  };

  let osci = Oscillator::new(&wave.points, volume, PTV_BODY_FRAMES, wave.resolution);
  let samples = (0..PTV_BODY_FRAMES)
    .map(|s| {
      let osc = if wave.overtone {
        osci.get_one_sample_overtone(s)
      } else {
        osci.get_one_sample_coordinate(s)
      };
      pan_vol.map(|pv| ((osc * pv as f64 / 64.0).clamp(-1.0, 1.0) * 32767.0) as i16)
    })
    .collect();
  VoiceInstance {
    body_frames: PTV_BODY_FRAMES,
    samples,
    ..VoiceInstance::default()
  }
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

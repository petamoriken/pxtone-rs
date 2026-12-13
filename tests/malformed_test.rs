//! Malformed and edge case files, built by hand.
//!
//! The corpus only holds files the editor wrote. These are the ones it does
//! not write: each test holds one fix in place, most of them inputs that used
//! to panic (a trap on wasm) or hang.

use pxtone::{DestinationQuality, PxtoneError, PxtoneService, VomitPreparation};

/// A v5 project assembled one chunk at a time.
struct Song {
  bytes: Vec<u8>,
}

impl Song {
  fn new() -> Self {
    let mut bytes = b"PTCOLLAGE-071119".to_vec();
    bytes.extend_from_slice(&[0, 0, 0, 0]); // exe_ver, rrr
    Self { bytes }
  }

  fn chunk(mut self, code: &[u8; 8], body: &[u8]) -> Self {
    self.bytes.extend_from_slice(code);
    self
      .bytes
      .extend_from_slice(&(body.len() as u32).to_le_bytes());
    self.bytes.extend_from_slice(body);
    self
  }

  fn master(self, ticks_per_beat: i16, beats_per_measure: u8, tempo: f32) -> Self {
    let mut body = Vec::new();
    body.extend_from_slice(&ticks_per_beat.to_le_bytes());
    body.push(beats_per_measure);
    body.extend_from_slice(&tempo.to_le_bytes());
    body.extend_from_slice(&0i32.to_le_bytes()); // repeat
    body.extend_from_slice(&0i32.to_le_bytes()); // last
    self.chunk(b"MasterV5", &body)
  }

  fn units(self, count: i16) -> Self {
    let mut body = count.to_le_bytes().to_vec();
    body.extend_from_slice(&0i16.to_le_bytes());
    self.chunk(b"num UNIT", &body)
  }

  /// Events as `(delta tick, unit, kind, value)`.
  fn events(self, events: &[(i32, u8, u8, i32)]) -> Self {
    let mut body = (events.len() as u32).to_le_bytes().to_vec();
    for &(delta, unit, kind, value) in events {
      var_int(&mut body, delta);
      body.push(unit);
      body.push(kind);
      var_int(&mut body, value);
    }
    self.chunk(b"Event V5", &body)
  }

  fn end(mut self) -> Vec<u8> {
    self.bytes.extend_from_slice(b"pxtoneND");
    self.bytes.extend_from_slice(&0u32.to_le_bytes());
    self.bytes
  }
}

fn var_int(out: &mut Vec<u8>, value: i32) {
  let mut v = value as u32;
  loop {
    let byte = (v & 0x7f) as u8;
    v >>= 7;
    if v == 0 {
      out.push(byte);
      return;
    }
    out.push(byte | 0x80);
  }
}

fn service() -> PxtoneService {
  PxtoneService::new(DestinationQuality::default()).unwrap()
}

/// Reads, readies and renders up to `frames` frames, returning the error if
/// any step refuses the file.
fn play(data: Vec<u8>, frames: usize) -> Result<Vec<u8>, PxtoneError> {
  let mut svc = service();
  svc.read(data)?;
  svc.tones_ready()?;
  svc.moo_preparation(VomitPreparation::default())?;
  let mut buf = vec![0u8; frames * 4];
  let written = svc.moo(&mut buf);
  buf.truncate(written);
  Ok(buf)
}

#[test]
fn a_well_formed_song_plays() {
  let data = Song::new()
    .master(480, 4, 120.0)
    .units(1)
    .events(&[(0, 0, 1, 480)])
    .end();
  assert!(play(data, 64).is_ok());
}

/// `ticks_per_beat` and `beats_per_measure` divide the song length into
/// measures, and the tempo divides time into ticks. The C++ divides by zero
/// on the first two and renders nothing for a non-positive or NaN tempo, where
/// a NaN rate also left `moo` walking all of `u32` for every event.
#[test]
fn rejects_a_master_it_cannot_divide_by() {
  for (ticks_per_beat, beats_per_measure, tempo) in [
    (0, 4, 120.0),
    (480, 0, 120.0),
    (480, 4, 0.0),
    (480, 4, -120.0),
    (480, 4, f32::NAN),
    (480, 4, f32::INFINITY),
  ] {
    let data = Song::new()
      .master(ticks_per_beat, beats_per_measure, tempo)
      .units(1)
      .events(&[(480, 0, 1, 480)])
      .end();
    assert!(
      matches!(service().read(data), Err(PxtoneError::BrokenFile)),
      "{ticks_per_beat} ticks, {beats_per_measure} beats, tempo {tempo}"
    );
  }
}

/// A `matePCM ` chunk of `data` bytes.
fn pcm(channels: u16, bits_per_sample: u16, sample_rate: u32, data: &[u8]) -> Vec<u8> {
  let mut body = Vec::new();
  body.extend_from_slice(&0u16.to_le_bytes()); // x3x unit
  body.extend_from_slice(&0x6000u16.to_le_bytes()); // basic key
  body.extend_from_slice(&0u32.to_le_bytes()); // voice flags
  body.extend_from_slice(&channels.to_le_bytes());
  body.extend_from_slice(&bits_per_sample.to_le_bytes());
  body.extend_from_slice(&sample_rate.to_le_bytes());
  body.extend_from_slice(&1.0f32.to_le_bytes()); // tuning
  body.extend_from_slice(&(data.len() as u32).to_le_bytes());
  body.extend_from_slice(data);
  body
}

fn song_with_pcm(channels: u16, bits_per_sample: u16, sample_rate: u32) -> Vec<u8> {
  Song::new()
    .master(480, 4, 120.0)
    .units(1)
    .chunk(
      b"matePCM ",
      &pcm(channels, bits_per_sample, sample_rate, &[0; 64]),
    )
    .events(&[(0, 0, 1, 480)])
    .end()
}

/// Mono and stereo are all the conversion handles. 0 channels divided by zero
/// while reading, 256 read as 0 and 257 as mono, and a rate of 0 sized the
/// converted buffer at `usize::MAX`.
#[test]
fn rejects_pcm_it_cannot_convert() {
  for (channels, sample_rate) in [(0, 22050), (3, 22050), (256, 22050), (257, 22050), (1, 0)] {
    assert!(
      service()
        .read(song_with_pcm(channels, 16, sample_rate))
        .is_err(),
      "{channels} channels at {sample_rate} Hz"
    );
  }
  for channels in [1, 2] {
    for bits_per_sample in [8, 16] {
      assert!(play(song_with_pcm(channels, bits_per_sample, 11025), 64).is_ok());
    }
  }
}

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

/// A PTV envelope: `(fps, head points, head count as stored)`.
type Envelope = (u32, Vec<(i32, i32)>, u32);

/// One PTV voice: an optional coordinate wave and an optional envelope.
struct PtvVoice {
  wave: Option<Vec<(u8, i8)>>,
  envelope: Option<Envelope>,
}

impl PtvVoice {
  fn wave(points: &[(u8, i8)]) -> Self {
    Self {
      wave: Some(points.to_vec()),
      envelope: None,
    }
  }

  fn envelope(mut self, fps: u32, head: &[(i32, i32)]) -> Self {
    self.envelope = Some((fps, head.to_vec(), head.len() as u32));
    self
  }
}

/// A `matePTV ` chunk holding `voices`.
fn ptv(voices: &[PtvVoice]) -> Vec<u8> {
  let mut ptv = b"PTVOICE-".to_vec();
  ptv.extend_from_slice(&20060111i32.to_le_bytes());
  ptv.extend_from_slice(&0i32.to_le_bytes()); // total
  var_int(&mut ptv, 0x4500); // x3x basic key
  var_int(&mut ptv, 0);
  var_int(&mut ptv, 0);
  var_int(&mut ptv, voices.len() as i32);
  for voice in voices {
    var_int(&mut ptv, 0x4500); // basic key
    var_int(&mut ptv, 128); // volume
    var_int(&mut ptv, 64); // pan
    var_int(&mut ptv, 1.0f32.to_bits() as i32); // tuning
    var_int(&mut ptv, 0x3); // voice flags: wave loop, smooth
    let flags = voice.wave.is_some() as i32 | (voice.envelope.is_some() as i32) << 1;
    var_int(&mut ptv, flags);
    if let Some(points) = &voice.wave {
      var_int(&mut ptv, 0); // coordinate
      var_int(&mut ptv, points.len() as i32);
      var_int(&mut ptv, 256); // resolution
      for &(x, y) in points {
        ptv.push(x);
        ptv.push(y as u8);
      }
    }
    if let Some((fps, head, head_count)) = &voice.envelope {
      var_int(&mut ptv, *fps as i32);
      var_int(&mut ptv, *head_count as i32);
      var_int(&mut ptv, 0); // body
      var_int(&mut ptv, 1); // tail
      for &(x, y) in head.iter().chain(&[(10, 0)]) {
        var_int(&mut ptv, x);
        var_int(&mut ptv, y);
      }
    }
  }
  let mut body = Vec::new();
  body.extend_from_slice(&0u16.to_le_bytes()); // x3x unit
  body.extend_from_slice(&0u16.to_le_bytes()); // rrr
  body.extend_from_slice(&1.0f32.to_le_bytes()); // x3x tuning
  body.extend_from_slice(&(ptv.len() as i32).to_le_bytes());
  body.extend_from_slice(&ptv);
  body
}

fn song_with_ptv(voices: &[PtvVoice]) -> Vec<u8> {
  Song::new()
    .master(480, 4, 120.0)
    .units(1)
    .chunk(b"matePTV ", &ptv(voices))
    .events(&[(0, 0, 1, 480)])
    .end()
}

const SQUARE: &[(u8, i8)] = &[(0, 64), (128, -64)];

/// A unit keeps a tone for two voices of an instrument; a third indexed past
/// them in `moo_preparation`.
#[test]
fn rejects_a_ptv_of_more_voices_than_a_unit_plays() {
  let voices = || (0..3).map(|_| PtvVoice::wave(SQUARE));
  assert!(play(song_with_ptv(&voices().take(2).collect::<Vec<_>>()), 64).is_ok());
  assert!(
    service()
      .read(song_with_ptv(&voices().collect::<Vec<_>>()))
      .is_err()
  );
}

/// A coordinate wave of no points, or a voice whose data flags leave the wave
/// out, indexed the point before the first.
#[test]
fn plays_a_ptv_voice_without_a_wave_as_silence() {
  for voice in [
    PtvVoice::wave(&[]),
    PtvVoice {
      wave: None,
      envelope: None,
    },
  ] {
    let samples = play(song_with_ptv(&[voice]), 4096).unwrap();
    assert!(samples.iter().all(|&b| b == 0));
  }
}

/// `fps` divides every envelope duration, and a head count near `u32::MAX`
/// wrapped the point count to none.
#[test]
fn rejects_an_envelope_it_cannot_scale() {
  let ok = PtvVoice::wave(SQUARE).envelope(1000, &[(10, 128)]);
  assert!(play(song_with_ptv(&[ok]), 64).is_ok());

  let no_fps = PtvVoice::wave(SQUARE).envelope(0, &[(10, 128)]);
  assert!(service().read(song_with_ptv(&[no_fps])).is_err());

  let mut wrapped = PtvVoice::wave(SQUARE).envelope(1000, &[]);
  wrapped.envelope.as_mut().unwrap().2 = u32::MAX;
  assert!(service().read(song_with_ptv(&[wrapped])).is_err());
}

/// A text chunk whose stated size the file does not have behind it. The size
/// was allocated before the read found the file short: 2 GiB on wasm, where
/// that fails and traps.
#[test]
fn rejects_text_longer_than_the_file() {
  let mut data = Song::new().master(480, 4, 120.0).units(1).end();
  data.truncate(data.len() - 12); // drop the end chunk
  data.extend_from_slice(b"textNAME");
  data.extend_from_slice(&0x7fff_ffffi32.to_le_bytes());
  data.extend_from_slice(b"short");
  assert!(service().read(data).is_err());
}

/// An `effeDELA` chunk.
fn delay(unit: u16, rate: f32, frequency: f32) -> Vec<u8> {
  let mut body = Vec::new();
  body.extend_from_slice(&unit.to_le_bytes());
  body.extend_from_slice(&0u16.to_le_bytes()); // group
  body.extend_from_slice(&rate.to_le_bytes());
  body.extend_from_slice(&frequency.to_le_bytes());
  body
}

/// The delay line is `sample rate / frequency` samples (times the beat or the
/// measure). The C++ `malloc`s it and returns `pxtnERR_memory` when it cannot,
/// where a tiny frequency saturated the length and `vec!` aborted, and a
/// negative one quietly had no delay.
#[test]
fn refuses_a_delay_line_it_cannot_allocate() {
  let song = |frequency: f32| {
    Song::new()
      .master(480, 4, 120.0)
      .units(1)
      .chunk(b"effeDELA", &delay(2, 33.0, frequency))
      .events(&[(0, 0, 1, 480)])
      .end()
  };
  assert!(play(song(3.0), 64).is_ok());
  for frequency in [1e-30, -3.0, f32::NAN] {
    let mut svc = service();
    svc.read(song(frequency)).unwrap();
    assert!(
      matches!(svc.tones_ready(), Err(PxtoneError::OutOfMemory)),
      "frequency {frequency}"
    );
  }
}

/// A `mateOGGV` chunk whose header states `channels`, `sample_rate` and
/// `frames` for the stream `ogg`.
fn oggv(channels: u32, sample_rate: u32, frames: u32, ogg: &[u8]) -> Vec<u8> {
  let mut body = Vec::new();
  body.extend_from_slice(&0u16.to_le_bytes());
  body.extend_from_slice(&0x6000u16.to_le_bytes()); // basic key
  body.extend_from_slice(&0u32.to_le_bytes()); // voice flags
  body.extend_from_slice(&1.0f32.to_le_bytes()); // tuning
  body.extend_from_slice(&channels.to_le_bytes());
  body.extend_from_slice(&sample_rate.to_le_bytes());
  body.extend_from_slice(&frames.to_le_bytes());
  body.extend_from_slice(&(ogg.len() as i32).to_le_bytes());
  body.extend_from_slice(ogg);
  body
}

/// The C++ decodes an OGGV material with the channels, rate and length the
/// stream states and never reads the header's back. Trusting the header read
/// this stereo stream as mono, and a stated length of 2^28 frames allocated a
/// gigabyte up front.
#[test]
fn decodes_oggv_by_the_stream_not_the_header() {
  let ogg = std::fs::read("tests/sample/ogg/sweep_noise_stereo_44100.ogg").unwrap();
  let render = |channels, sample_rate, frames| {
    let data = Song::new()
      .master(480, 4, 120.0)
      .units(1)
      .chunk(b"mateOGGV", &oggv(channels, sample_rate, frames, &ogg))
      .events(&[(0, 0, 1, 480 * 4)])
      .end();
    play(data, 44100).unwrap()
  };
  let truthful = render(2, 44100, 0);
  assert!(truthful.iter().any(|&b| b != 0));
  for (channels, sample_rate, frames) in [(1, 44100, 0), (2, 8000, 0), (2, 44100, 1 << 28)] {
    assert!(
      render(channels, sample_rate, frames) == truthful,
      "header {channels} ch, {sample_rate} Hz, {frames} frames"
    );
  }
}

/// A `matePTN ` chunk holding a `.ptnoise` design.
fn ptn(voice_flags: u32, ptnoise: &[u8]) -> Vec<u8> {
  let mut body = Vec::new();
  body.extend_from_slice(&0u16.to_le_bytes());
  body.extend_from_slice(&0x6000u16.to_le_bytes()); // basic key
  body.extend_from_slice(&voice_flags.to_le_bytes());
  body.extend_from_slice(&1.0f32.to_le_bytes()); // tuning
  body.extend_from_slice(&1i32.to_le_bytes()); // rrr
  body.extend_from_slice(ptnoise);
  body
}

/// `drum_bass1.ptnoise` with its length replaced by `frames`.
fn ptnoise_of_length(frames: u32) -> Vec<u8> {
  let original = std::fs::read("tests/sample/ptnoise/drum_bass1.ptnoise").unwrap();
  let mut stated = 12;
  while original[stated] & 0x80 != 0 {
    stated += 1;
  }
  let mut out = original[..12].to_vec();
  var_int(&mut out, frames as i32);
  out.extend_from_slice(&original[stated + 1..]);
  out
}

/// A noise design is clamped to 480000 frames when it is rendered. Its
/// length was read before that, and a BEATFIT voice derives its pitch from
/// it, so a longer design played at the wrong pitch; the C++ reads it after.
#[test]
fn fits_a_noise_to_the_frames_it_rendered() {
  let render = |frames| {
    let data = Song::new()
      .master(480, 4, 120.0)
      .units(1)
      .chunk(b"matePTN ", &ptn(0x4, &ptnoise_of_length(frames)))
      .events(&[(0, 0, 1, 480 * 4)])
      .end();
    play(data, 44100).unwrap()
  };
  let clamped = render(480_000);
  assert!(clamped.iter().any(|&b| b != 0));
  assert!(render(500_000) == clamped);
}

const VOICE_NO: u8 = 12;

/// A VOICE_NO naming an instrument the song does not have leaves the unit on
/// the one it has: the C++ finds no instrument and returns. Clamping picked
/// the last one instead, for a negative number too.
#[test]
fn ignores_a_voice_number_out_of_range() {
  let render = |voice_events: &[(i32, u8, u8, i32)]| {
    let mut events = voice_events.to_vec();
    events.push((0, 0, 1, 480));
    let data = Song::new()
      .master(480, 4, 120.0)
      .units(1)
      .chunk(b"matePTV ", &ptv(&[PtvVoice::wave(SQUARE)]))
      .chunk(
        b"matePTV ",
        &ptv(&[PtvVoice::wave(&[(0, 127), (32, -127)])]),
      )
      .events(&events)
      .end();
    play(data, 4096).unwrap()
  };
  let first = render(&[]);
  assert!(render(&[(0, 0, VOICE_NO, 1)]) != first);
  for out_of_range in [2, 7, -1] {
    assert!(
      render(&[(0, 0, VOICE_NO, out_of_range)]) == first,
      "voice {out_of_range}"
    );
  }
}

const PAN_VOLUME: u8 = 3;
const VELOCITY: u8 = 4;

/// Peaks of each channel over a render.
fn peaks(samples: &[u8]) -> [i16; 2] {
  let (frames, _) = samples.as_chunks::<4>();
  frames.iter().fold([0, 0], |[l, r], &[l0, l1, r0, r1]| {
    let (a, b) = (
      i16::from_le_bytes([l0, l1]).saturating_abs(),
      i16::from_le_bytes([r0, r1]).saturating_abs(),
    );
    [l.max(a), r.max(b)]
  })
}

/// Velocity, volume and pan are signed in the C++, and each scaling step
/// truncates toward zero. Read unsigned, a pan of -1 counted as above 64 and
/// wrapped `128 - pan` to 129, and a negative velocity floored the scaled
/// sample instead of truncating it.
#[test]
fn takes_velocity_and_pan_as_signed() {
  let render = |setup: &[(i32, u8, u8, i32)]| {
    let mut events = setup.to_vec();
    events.push((0, 0, 1, 480));
    let data = Song::new()
      .master(480, 4, 120.0)
      .units(1)
      .chunk(b"matePTV ", &ptv(&[PtvVoice::wave(SQUARE)]))
      .events(&events)
      .end();
    play(data, 4096).unwrap()
  };
  let [left, right] = peaks(&render(&[]));
  assert_eq!(left, right);
  // Pan -1: the left channel at 64/64, the right at -1/64 of it.
  let [l, r] = peaks(&render(&[(0, 0, PAN_VOLUME, -1)]));
  assert_eq!(l, left);
  assert!(r < left / 32, "right {r} of {left}");
  // Every step truncates toward zero, which is symmetric, so velocity -1
  // renders exactly the negation of velocity 1. Flooring rounded the negated
  // steps the other way.
  let negate = |samples: Vec<u8>| -> Vec<u8> {
    let (values, _) = samples.as_chunks::<2>();
    values
      .iter()
      .flat_map(|&s| i16::from_le_bytes(s).wrapping_neg().to_le_bytes())
      .collect()
  };
  let positive = render(&[(0, 0, VELOCITY, 1)]);
  assert!(positive.iter().any(|&b| b != 0));
  assert!(render(&[(0, 0, VELOCITY, -1)]) == negate(positive));
}

/// The C++ skips a (0, 0) envelope point after the first but keeps the others
/// at their own index and reads only as many as it kept, so one in the middle
/// leaves a zero point among them and drops the last. With 10 ms to 50 and
/// then a hole, the envelope falls to 0 after the first point and stays there.
#[test]
fn leaves_a_hole_where_an_envelope_skips_a_point() {
  let render = |head: &[(i32, i32)]| {
    let voice = PtvVoice::wave(SQUARE).envelope(1000, head);
    play(song_with_ptv(&[voice]), 20_000).unwrap()
  };
  let held = |samples: &[u8]| samples[1000 * 4..].iter().any(|&b| b != 0);
  assert!(held(&render(&[(10, 50), (10, 100)])));
  assert!(!held(&render(&[(10, 50), (0, 0), (10, 100)])));
}

const KEY: u8 = 2;

/// Event deltas are signed. The C++ measures the song from 0 up to its last
/// event, so an event before the start leaves it a measure long; cast to
/// `u32`, a negative last tick made it two million measures.
#[test]
fn measures_a_song_of_events_before_the_start_from_zero() {
  let data = Song::new()
    .master(480, 4, 120.0)
    .units(1)
    .events(&[(-16, 0, KEY, 0x6000)])
    .end();
  let mut svc = service();
  svc.read(data).unwrap();
  assert_eq!(svc.master().measure_count(), 1);
}

/// An x4x project assembled one chunk at a time.
fn x4x(chunks: &[(&[u8; 8], Vec<u8>)]) -> Vec<u8> {
  let mut out = b"PTCOLLAGE-060930".to_vec();
  out.extend_from_slice(&[0, 0, 0, 0]);
  for (code, body) in chunks {
    out.extend_from_slice(*code);
    out.extend_from_slice(&(body.len() as u32).to_le_bytes());
    out.extend_from_slice(body);
  }
  out.extend_from_slice(b"END=====");
  out.extend_from_slice(&0u32.to_le_bytes());
  out
}

/// An x4x `evenMAST` chunk of `(status, tick, value)` records.
fn x4x_master(records: &[(u32, i32, i32)]) -> Vec<u8> {
  let mut body = Vec::new();
  body.extend_from_slice(&3u16.to_le_bytes()); // data count
  body.extend_from_slice(&0u16.to_le_bytes()); // rrr
  body.extend_from_slice(&(records.len() as u32).to_le_bytes());
  for &(status, tick, value) in records {
    var_int(&mut body, status as i32);
    var_int(&mut body, tick);
    var_int(&mut body, value);
  }
  body
}

/// An x4x `evenUNIT` chunk of one kind's `(tick, value)` records.
fn x4x_events(kind: u16, records: &[(i32, i32)]) -> Vec<u8> {
  let mut body = Vec::new();
  body.extend_from_slice(&0u16.to_le_bytes()); // unit
  body.extend_from_slice(&kind.to_le_bytes());
  body.extend_from_slice(&2u16.to_le_bytes()); // data count
  body.extend_from_slice(&0u16.to_le_bytes()); // rrr
  body.extend_from_slice(&(records.len() as u32).to_le_bytes());
  for &(tick, value) in records {
    var_int(&mut body, tick);
    var_int(&mut body, value);
  }
  body
}

/// The C++ checks an x4x master status and event kind at their full width,
/// where narrowing them to `u8` first took 0x107 for TICKS_PER_BEAT and 0x101
/// for ON.
#[test]
fn checks_x4x_kinds_at_their_full_width() {
  const TICKS_PER_BEAT: u32 = 7;
  const ON: u16 = 1;
  let read = |status: u32, kind: u16| {
    service().read(x4x(&[
      (b"evenMAST", x4x_master(&[(status, 0, 480)])),
      (b"pxtnUNIT", vec![0, 0, 0, 0]), // type, group
      (b"evenUNIT", x4x_events(kind, &[(0, 480)])),
    ]))
  };
  read(TICKS_PER_BEAT, ON).unwrap();
  assert!(read(0x100 | TICKS_PER_BEAT, ON).is_err());
  assert!(read(TICKS_PER_BEAT, 0x100 | ON).is_err());
}

/// Past a loop wrap, a note still sounding at the repeat point starts again
/// from the top of its wave, as in the C++. Resuming it part way, as a seek
/// does, ran a one-shot voice off its end and silenced it.
#[test]
fn replays_a_held_note_from_the_top_after_a_loop() {
  // A one-shot 16 bit mono square, 32 frames at 11025 Hz: 128 at 44100.
  let wave: Vec<u8> = (0..32)
    .flat_map(|i| if i % 8 < 4 { 8000i16 } else { -8000 }.to_le_bytes())
    .collect();
  let data = Song::new()
    .master(480, 4, 120.0)
    .units(1)
    .chunk(b"matePCM ", &pcm(1, 16, 11025, &wave))
    // From 20 ticks before the end of the first measure, for 200.
    .events(&[(1900, 0, 1, 200)])
    .end();
  let mut svc = service();
  svc.read(data).unwrap();
  svc.tones_ready().unwrap();
  svc
    .moo_preparation(VomitPreparation {
      flags: pxtone::VomitPrepFlags::LOOP,
      measure_end: Some(2),
      measure_repeat: Some(1),
      ..Default::default()
    })
    .unwrap();
  let measure = 4 * 22050;
  let mut buf = vec![0u8; (2 * measure + 1000) * 4];
  svc.moo(&mut buf);
  let loud = |from: usize| buf[from * 4..(from + 128) * 4].iter().any(|&b| b != 0);
  let start = (1900.0 * 44100.0 * 60.0 / 120.0 / 480.0) as usize;
  assert!(loud(start + 2), "the first time round");
  assert!(loud(2 * measure + 2), "after the wrap");
}

/// Starting part way into a note resumes its wave about where the song is,
/// which the C++ does not (it starts the note over). This is the one place
/// we depart from it on purpose, and the loop wrap above must not reach it.
#[test]
fn resumes_a_note_where_playback_starts() {
  let wave: Vec<u8> = (0..4000).flat_map(|i: i16| (i * 8).to_le_bytes()).collect();
  let data = || {
    Song::new()
      .master(480, 4, 120.0)
      .units(1)
      .chunk(b"matePCM ", &pcm(1, 16, 44100, &wave))
      .events(&[(0, 0, 1, 480)])
      .end()
  };
  let render = |start_pos| {
    let mut svc = service();
    svc.read(data()).unwrap();
    svc.tones_ready().unwrap();
    svc
      .moo_preparation(VomitPreparation {
        start_pos,
        ..Default::default()
      })
      .unwrap();
    let mut buf = vec![0u8; 3000 * 4];
    svc.moo(&mut buf);
    buf
  };
  let whole = render(pxtone::StartPos::Beginning);
  let seeked = render(pxtone::StartPos::Sample(1000));
  // The wave rises steadily, so where it resumes shows how far in it is.
  // The seek works in whole ticks, about 46 samples here, so it lands within
  // a tick of the song's position rather than on it; started over, it would
  // be back near 0.
  let at = |b: &[u8], i: usize| i16::from_le_bytes([b[i * 4], b[i * 4 + 1]]);
  let resumed = at(&seeked, 0);
  assert!(
    at(&whole, 1000 - 46) <= resumed && resumed <= at(&whole, 1000),
    "resumed at {resumed}"
  );
}

/// A start past the end renders nothing. At `u32::MAX` the sample count
/// wrapped to 0 after the first sample and played the whole song.
#[test]
fn renders_nothing_from_a_start_past_the_end() {
  let data = Song::new()
    .master(480, 4, 120.0)
    .units(1)
    .chunk(b"matePTV ", &ptv(&[PtvVoice::wave(SQUARE)]))
    .events(&[(0, 0, 1, 480)])
    .end();
  for start in [u32::MAX - 1, u32::MAX] {
    let mut svc = service();
    svc.read(data.clone()).unwrap();
    svc.tones_ready().unwrap();
    svc
      .moo_preparation(VomitPreparation {
        start_pos: pxtone::StartPos::Sample(start),
        ..Default::default()
      })
      .unwrap();
    let mut buf = vec![0u8; 100_000 * 4];
    assert!(svc.moo(&mut buf) <= 4, "from {start}");
  }
}

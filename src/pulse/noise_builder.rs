use crate::error::PxtoneError;
use crate::pulse::frequency::FrequencyTable;
use crate::pulse::noise::{Noise, NoiseOscillator, WaveType};
use crate::pulse::pcm::Pcm;
use alloc::vec::Vec;

const BASIC_SAMPLE_RATE: f64 = 44100.0;
const BASIC_FREQUENCY: f64 = 100.0;
const SAMPLING_TOP: i16 = 32767;
const SMP_COUNT_RAND: usize = 44100;
/// 40 key, the range a frequency oscillator's table read is scaled into.
const KEY_TOP: i32 = 0x3200;
const SMP_COUNT: usize = (BASIC_SAMPLE_RATE / BASIC_FREQUENCY) as usize; // 441
/// Frames a noise render accumulates before writing them out.
const BLOCK_FRAMES: usize = 1024;

// ---- PRNG ----
#[derive(Clone, Copy)]
struct Rand {
  buf: [u16; 2],
}
impl Rand {
  const fn new() -> Self {
    Self {
      buf: [0x4444, 0x8888],
    }
  }
  const fn get(&mut self) -> i16 {
    let w1 = (self.buf[0] as i32).wrapping_add(self.buf[1] as i32);
    let b = w1.to_le_bytes();
    let w2 = i32::from_le_bytes([b[1], b[0], 0, 0]);
    self.buf[1] = self.buf[0];
    self.buf[0] = w2 as u16;
    w2 as i16
  }
}

/// Entries of the Random table between two [`RANDOM_CHECKPOINTS`].
const RANDOM_CHECKPOINT_STRIDE: usize = 256;

/// The generator as it stands before entry `k * RANDOM_CHECKPOINT_STRIDE` of
/// the Random table, 692 bytes in all. Seeking from scratch costs up to 44100
/// steps an oscillator, which took `tones_ready` 80% longer over the corpus
/// than building the table once did; from the nearest of these it is at most
/// `RANDOM_CHECKPOINT_STRIDE`.
static RANDOM_CHECKPOINTS: [Rand; SMP_COUNT_RAND.div_ceil(RANDOM_CHECKPOINT_STRIDE)] = {
  let mut checkpoints = [Rand::new(); SMP_COUNT_RAND.div_ceil(RANDOM_CHECKPOINT_STRIDE)];
  let mut rng = Rand::new();
  let mut k = 0;
  while k < checkpoints.len() {
    checkpoints[k] = rng;
    let mut step = 0;
    while step < RANDOM_CHECKPOINT_STRIDE {
      rng.get();
      step += 1;
    }
    k += 1;
  }
  checkpoints
};

/// The C++'s Random table, read without the table.
///
/// That table is the first `SMP_COUNT_RAND` values of a freshly seeded
/// [`Rand`], and the random oscillators only ever walk it one entry at a time,
/// wrapping to the start. So the generator itself can stand in for it: step it
/// to move along, reseed it to wrap. That reads the same values in the same
/// order without the 88 KB the table would take.
#[derive(Clone, Copy)]
struct RandomTable {
  rng: Rand,
  index: usize,
  /// The table entry at `index`.
  value: i16,
}

impl RandomTable {
  /// For the oscillators that read no Random table.
  const UNUSED: Self = Self {
    rng: Rand::new(),
    index: 0,
    value: 0,
  };

  /// Positioned on entry `index`, stepping the generator on from the nearest
  /// checkpoint below it.
  fn at(index: usize) -> Self {
    debug_assert!(index < SMP_COUNT_RAND);
    let mut rng = RANDOM_CHECKPOINTS[index / RANDOM_CHECKPOINT_STRIDE];
    let mut value = rng.get();
    for _ in 0..index % RANDOM_CHECKPOINT_STRIDE {
      value = rng.get();
    }
    Self { rng, index, value }
  }

  /// Moves to the next entry, wrapping to the first after the last.
  fn advance(&mut self) {
    self.index += 1;
    if self.index == SMP_COUNT_RAND {
      self.index = 0;
      self.rng = Rand::new();
    }
    self.value = self.rng.get();
  }
}

// ---- Internal oscillator state ----
#[derive(Clone, Copy)]
struct OscState {
  increment: f64,
  offset: f64,
  volume: f64,
  wave_type: WaveType,
  /// The wave table this oscillator reads, resolved once. Empty for the two
  /// random types, which read none.
  table: &'static [i16],
  reversed: bool,
  rdm_start: i16,
  rdm_margin: i32,
  /// Where the random types are in the Random table. Unused by the others.
  rdm: RandomTable,
}

impl OscState {
  fn from_design(osc: &NoiseOscillator, sample_rate: u32) -> Self {
    let ran = matches!(osc.wave_type, WaveType::Random | WaveType::Random2);
    let increment =
      (BASIC_SAMPLE_RATE / sample_rate as f64) * (osc.frequency as f64 / BASIC_FREQUENCY);
    // The design holds these as `f32` and the C++ divides by an integer literal,
    // so the division happens in `f32` and only the result widens. Doing it in
    // `f64` lands `rdm_index` an entry further along for some offsets, which
    // shifts the whole random sequence of that oscillator.
    let offset = if ran {
      0.0
    } else {
      SMP_COUNT as f64 * (osc.offset / 100.0) as f64
    };
    let volume = (osc.volume / 100.0) as f64;
    // The held value starts at zero with the raw table entry in the margin; the
    // pair only becomes a start and a difference once `increment` first wraps.
    // The index is clamped, which the C++ does not do -- at an offset of exactly
    // 100 it reads one past the end of the table.
    let (rdm_margin, rdm) = if ran {
      let idx =
        ((SMP_COUNT_RAND as f64 * (osc.offset / 100.0) as f64) as usize).min(SMP_COUNT_RAND - 1);
      let rdm = RandomTable::at(idx);
      (rdm.value as i32, rdm)
    } else {
      (0, RandomTable::UNUSED)
    };
    OscState {
      increment,
      offset,
      volume,
      wave_type: osc.wave_type,
      table: wave_table(osc.wave_type),
      reversed: osc.reversed,
      rdm_start: 0,
      rdm_margin,
      rdm,
    }
  }

  /// One sample, in the shape the C++ computes it.
  ///
  /// The two random types read no wave table: they ramp between the values
  /// `increment` pulled out of the Random table, or hold the last one. That ramp
  /// is integer arithmetic there, truncating, so it is here too.
  ///
  /// `FREQUENCY` marks the oscillator that drives the playback rate rather than
  /// the waveform. A table read of its scales down into the key range; the
  /// random types do not.
  fn get_sample<const FREQUENCY: bool>(&self) -> f64 {
    let offset = self.offset as usize;
    let work = match self.wave_type {
      WaveType::Random => {
        (self.rdm_start as i32 + self.rdm_margin * offset as i32 / SMP_COUNT as i32) as f64
      }
      WaveType::Random2 => self.rdm_start as f64,
      _ => {
        let tbl = self.table;
        // `increment` wraps on `offset > SMP_COUNT`, so an offset of exactly
        // SMP_COUNT stays, and the C++ then reads one entry past the end of a
        // table that is SMP_COUNT long. It gets a zero: the tables are
        // zero-allocated and nothing has written there. Reading the last entry
        // instead put the frequency oscillator, and with it everything it
        // drives, off from that sample onwards.
        let sample = tbl.get(offset).copied().unwrap_or(0) as i32;
        if FREQUENCY {
          (KEY_TOP * sample / SAMPLING_TOP as i32) as f64
        } else {
          sample as f64
        }
      }
    };
    let work = if self.reversed { -work } else { work };
    work * self.volume
  }

  fn increment(&mut self, inc: f64) {
    self.offset += inc;
    if self.offset > SMP_COUNT as f64 {
      self.offset -= SMP_COUNT as f64;
      if self.offset >= SMP_COUNT as f64 {
        self.offset = 0.0;
      }
      if matches!(self.wave_type, WaveType::Random | WaveType::Random2) {
        self.rdm_start = self.rdm.value;
        self.rdm.advance();
        self.rdm_margin = self.rdm.value as i32 - self.rdm_start as i32;
      }
    }
  }
}

// ---- Unit state ----
struct UnitState {
  pan: [f64; 2],
  enves: Vec<(u32, f64)>, // (smp, mag)
  enve_index: usize,
  enve_mag_start: f64,
  enve_mag_margin: f64,
  enve_count: u32,
  main: OscState,
  frequency: OscState,
  volume: OscState,
}

// ---- Wave tables ----

type Table = [i16; SMP_COUNT];

/// Narrows an oscillator sample in `[-1, 1]` to a table entry.
const fn entry(sample: f64) -> i16 {
  (sample.clamp(-1.0, 1.0) * SAMPLING_TOP as f64) as i16
}

/// Overtone synthesis, as `Oscillator::get_one_sample_overtone` does it with a
/// volume of 128, each harmonic at `x` times the fundamental with `y` 128.
///
/// Evaluated at compile time with [`lite_math::sin_const`], the series wasm
/// would run, so the wasm build holds the table it used to compute. Elsewhere
/// the run time `sin` is libm; `the_tables_match_the_ones_built_at_run_time`
/// checks it lands on the same entries.
const fn overtone(harmonics: &[i32]) -> Table {
  use core::f64::consts::PI;
  let mut table = [0; SMP_COUNT];
  let mut s = 0;
  while s < SMP_COUNT {
    let mut work = 0.0f64;
    let mut h = 0;
    while h < harmonics.len() {
      let x = harmonics[h];
      let sss = 2.0 * PI * x as f64 * s as f64 / SMP_COUNT as f64;
      work += lite_math::sin_const(sss) * 128.0 / x as f64 / 128.0;
      h += 1;
    }
    table[s] = entry(work * 128.0 / 128.0);
    s += 1;
  }
  table
}

/// `N` harmonics, from the fundamental up in steps of `step`.
const fn harmonics<const N: usize>(step: i32) -> [i32; N] {
  let mut xs = [0; N];
  let mut i = 0;
  while i < N {
    xs[i] = 1 + i as i32 * step;
    i += 1;
  }
  xs
}

/// Linear interpolation between `points`, as `Oscillator::get_one_sample_coordinate`
/// does it with a volume of 128 and a resolution of `SMP_COUNT`.
const fn coordinate(points: &[(i32, i32)]) -> Table {
  let reso = SMP_COUNT as u32;
  let mut table = [0; SMP_COUNT];
  let mut s = 0;
  while s < SMP_COUNT {
    let i = reso * s as u32 / SMP_COUNT as u32;
    let mut c = 0;
    while c < points.len() && points[c].0 <= i as i32 {
      c += 1;
    }
    let (x1, y1, x2, y2) = if c == points.len() {
      (points[c - 1].0, points[c - 1].1, reso as i32, points[0].1)
    } else if c > 0 {
      (points[c - 1].0, points[c - 1].1, points[c].0, points[c].1)
    } else {
      (points[0].0, points[0].1, points[0].0, points[0].1)
    };
    let ii = i as i32 - x1;
    let work = if ii != 0 {
      y1 as f64 + (y2 - y1) as f64 * ii as f64 / (x2 - x1) as f64
    } else {
      y1 as f64
    };
    table[s] = entry(work * 128.0 / 128.0 / 128.0);
    s += 1;
  }
  table
}

/// Builds a table of `values.len()` equal steps, the way the C++ does:
///
///   a = _smp_num * k / n; for( s; s < a; s++ ){ *p = v; p++; }
///
/// The boundary is the truncated `_smp_num * k / n` and the fill runs up to
/// it, which is not the same as picking the step with `s * n / _smp_num`:
/// that rounds the other way and lands one sample per boundary in the
/// previous step. On a 441 entry table the two disagree on 7 of the 8 step
/// boundaries.
const fn steps(values: &[i16]) -> Table {
  let mut table = [0; SMP_COUNT];
  let mut s = 0;
  let mut k = 0;
  while k < values.len() {
    let end = SMP_COUNT * (k + 1) / values.len();
    while s < end {
      table[s] = values[k];
      s += 1;
    }
    k += 1;
  }
  table
}

/// A rectangle wave high for the first `high` entries.
const fn rect(high: usize) -> Table {
  let mut table = [-SAMPLING_TOP; SMP_COUNT];
  let mut s = 0;
  while s < high {
    table[s] = SAMPLING_TOP;
    s += 1;
  }
  table
}

const fn saw() -> Table {
  let top2 = (SAMPLING_TOP as i32 * 2) as f64;
  let mut table = [0; SMP_COUNT];
  let mut s = 0;
  while s < SMP_COUNT {
    table[s] = (SAMPLING_TOP as f64 - top2 * s as f64 / SMP_COUNT as f64) as i16;
    s += 1;
  }
  table
}

// The tables never change, so they are built at compile time and sit in the
// data section rather than being computed into the heap on first use. Statics
// rather than consts, so that each exists once.
static NONE: Table = [0; SMP_COUNT];
static SINE: Table = overtone(&[1]);
static SAW: Table = saw();
static RECT: Table = steps(&[SAMPLING_TOP, -SAMPLING_TOP]);
static SAW2: Table = overtone(&harmonics::<16>(1));
static RECT2: Table = overtone(&harmonics::<8>(2));
static TRI: Table = {
  let n = SMP_COUNT as i32;
  coordinate(&[(0, 0), (n / 4, 128), (n * 3 / 4, -128), (n, 0)])
};
static RECT3: Table = rect(SMP_COUNT / 3);
static RECT4: Table = rect(SMP_COUNT / 4);
static RECT8: Table = rect(SMP_COUNT / 8);
static RECT16: Table = rect(SMP_COUNT / 16);
static SAW3: Table = steps(&[SAMPLING_TOP, 0, -SAMPLING_TOP]);
static SAW4: Table = steps(&[
  SAMPLING_TOP,
  SAMPLING_TOP / 3,
  -(SAMPLING_TOP / 3),
  -SAMPLING_TOP,
]);
static SAW6: Table = steps(&[
  SAMPLING_TOP,
  (SAMPLING_TOP as i32 - SAMPLING_TOP as i32 * 2 / 5) as i16,
  (SAMPLING_TOP / 5),
  -(SAMPLING_TOP / 5),
  (-(SAMPLING_TOP as i32) + SAMPLING_TOP as i32 * 2 / 5) as i16,
  -SAMPLING_TOP,
]);
static SAW8: Table = steps(&[
  SAMPLING_TOP,
  (SAMPLING_TOP as i32 - SAMPLING_TOP as i32 * 2 / 7) as i16,
  (SAMPLING_TOP as i32 - SAMPLING_TOP as i32 * 4 / 7) as i16,
  SAMPLING_TOP / 7,
  -SAMPLING_TOP / 7,
  (-SAMPLING_TOP as i32 + SAMPLING_TOP as i32 * 4 / 7) as i16,
  (-SAMPLING_TOP as i32 + SAMPLING_TOP as i32 * 2 / 7) as i16,
  -SAMPLING_TOP,
]);

/// The wave table `wave_type` reads.
///
/// Empty for the two random types, which read none: they hold or ramp between
/// values taken from the Random table, which [`RandomTable`] stands in for.
fn wave_table(wave_type: WaveType) -> &'static [i16] {
  match wave_type {
    WaveType::None => &NONE,
    WaveType::Sine => &SINE,
    WaveType::Saw => &SAW,
    WaveType::Rect => &RECT,
    WaveType::Random | WaveType::Random2 => &[],
    WaveType::Saw2 => &SAW2,
    WaveType::Rect2 => &RECT2,
    WaveType::Tri => &TRI,
    WaveType::Rect3 => &RECT3,
    WaveType::Rect4 => &RECT4,
    WaveType::Rect8 => &RECT8,
    WaveType::Rect16 => &RECT16,
    WaveType::Saw3 => &SAW3,
    WaveType::Saw4 => &SAW4,
    WaveType::Saw6 => &SAW6,
    WaveType::Saw8 => &SAW8,
  }
}

// ---- Noise rendering ----

/// Generates PCM from a Noise design
pub(crate) fn build_noise(
  noise: &mut Noise,
  channels: u8,
  sample_rate: u32,
  bits_per_sample: u8,
  frequency: &FrequencyTable,
) -> Result<Pcm, PxtoneError> {
  noise.fix();

  let frame_count = (noise.frame_count_44k as f64 / (44100.0 / sample_rate as f64)) as u32;

  // Build unit states
  // The disabled ones neither sound nor advance, so leaving them out is what
  // skipping them every sample amounted to. The rest keep their order, which
  // is the order their samples are summed in.
  let mut units: Vec<UnitState> = noise
    .units
    .iter()
    .filter(|du| du.enabled)
    .map(|du| {
      let pan = if du.pan == 0 {
        [1.0, 1.0]
      } else if du.pan < 0 {
        [1.0, (100.0 + du.pan as f64) / 100.0]
      } else {
        [(100.0 - du.pan as f64) / 100.0, 1.0]
      };

      let enves: Vec<(u32, f64)> = du
        .envelopes
        .iter()
        .map(|e| (sample_rate * e.x / 1000, e.y as f64 / 100.0))
        .collect();

      let mut enve_index = 0usize;
      let mut enve_mag_start = 0.0f64;
      let mut enve_mag_margin = 0.0f64;
      while enve_index < enves.len() {
        enve_mag_margin = enves[enve_index].1 - enve_mag_start;
        if enves[enve_index].0 != 0 {
          break;
        }
        enve_mag_start = enves[enve_index].1;
        enve_index += 1;
      }

      UnitState {
        pan,
        enves,
        enve_index,
        enve_mag_start,
        enve_mag_margin,
        enve_count: 0,
        main: OscState::from_design(&du.main, sample_rate),
        frequency: OscState::from_design(&du.frequency, sample_rate),
        volume: OscState::from_design(&du.volume, sample_rate),
      }
    })
    .collect();

  let mut pcm = Pcm::create(channels, sample_rate, bits_per_sample, frame_count)?;
  let buf = pcm.samples_mut();
  let mut buf_pos = 0usize;

  // A unit at a time, a block of frames at a time. The frames a unit sounds
  // are independent of each other, so the whole of its state -- three
  // oscillators and an envelope -- can stay in registers for a block rather
  // than being read back out of the list for every frame. The sum is a left
  // fold from zero either way, so adding the units into the block in turn
  // adds the same numbers in the same order the per frame sum did.
  //
  // The oscillators do not advance between the channels of a frame, so
  // `main`, `vol` and the envelope are the same for both; only the pan
  // differs, and it enters last.
  let mut plane = alloc::vec![0.0f64; BLOCK_FRAMES * channels as usize];

  let channels = channels as usize;
  let mut remaining = frame_count as usize;

  while remaining > 0 {
    let frames = remaining.min(BLOCK_FRAMES);
    let block = &mut plane[..frames * channels];
    block.fill(0.0);

    for u in units.iter_mut() {
      let enves = u.enves.as_slice();
      let pan = u.pan;
      let (mut main_osc, mut freq_osc, mut volu_osc) = (u.main, u.frequency, u.volume);
      let mut index = u.enve_index;
      let mut mag_start = u.enve_mag_start;
      let mut mag_margin = u.enve_mag_margin;
      let mut count = u.enve_count;

      for slots in block.chunks_exact_mut(channels) {
        let main = main_osc.get_sample::<false>();
        let vol = volu_osc.get_sample::<false>();
        let work = main * (vol + SAMPLING_TOP as f64) / (SAMPLING_TOP as f64 * 2.0);
        let envelope = match enves.get(index) {
          Some(&(smp, _)) if smp > 0 => mag_start + mag_margin * count as f64 / smp as f64,
          _ => mag_start,
        };
        for (slot, &pan) in slots.iter_mut().zip(pan.iter()) {
          *slot += work * pan * envelope;
        }

        // Advance the oscillators.
        // freq → fre
        // Already reversed and scaled by volume in `get_sample`.
        let fre = freq_osc.get_sample::<true>();
        let main_inc = main_osc.increment * frequency.get(fre as i32) as f64;
        main_osc.increment(main_inc);
        let freq_inc = freq_osc.increment;
        freq_osc.increment(freq_inc);
        let volu_inc = volu_osc.increment;
        volu_osc.increment(volu_inc);

        // envelope
        if let Some(&(smp, _)) = enves.get(index) {
          count += 1;
          if count >= smp {
            count = 0;
            mag_start = enves[index].1;
            mag_margin = 0.0;
            index += 1;
            while let Some(&(smp, mag)) = enves.get(index) {
              mag_margin = mag - mag_start;
              if smp != 0 {
                break;
              }
              mag_start = mag;
              index += 1;
            }
          }
        }
      }

      u.main = main_osc;
      u.frequency = freq_osc;
      u.volume = volu_osc;
      u.enve_index = index;
      u.enve_mag_start = mag_start;
      u.enve_mag_margin = mag_margin;
      u.enve_count = count;
    }

    for &store in block.iter() {
      let byte4 = (store as i32).clamp(-SAMPLING_TOP as i32, SAMPLING_TOP as i32);
      if bits_per_sample == 8 {
        buf[buf_pos] = ((byte4 >> 8) + 128) as u8;
        buf_pos += 1;
      } else {
        let bytes = (byte4 as i16).to_le_bytes();
        buf[buf_pos] = bytes[0];
        buf[buf_pos + 1] = bytes[1];
        buf_pos += 2;
      }
    }

    remaining -= frames;
  }

  Ok(pcm)
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::pulse::noise::{NoiseOscillator, NoisePoint, NoiseUnit, WAVETYPE_COUNT};
  use crate::pulse::oscillator::{Oscillator, Point};
  use alloc::vec;

  /// The tables as they were built at run time before they moved into `const`s:
  /// through `Oscillator`, with the target's own `lite_math::sin`.
  fn run_time_table(wave_type: WaveType) -> Vec<i16> {
    let mut osci = Oscillator::new();
    let overtone = |osci: &mut Oscillator, points: Vec<Point>| -> Vec<i16> {
      osci.ready_get_sample(points, 128, SMP_COUNT as u32, 0);
      (0..SMP_COUNT as u32)
        .map(|s| (osci.get_one_sample_overtone(s).clamp(-1.0, 1.0) * SAMPLING_TOP as f64) as i16)
        .collect()
    };
    match wave_type {
      WaveType::Sine => overtone(&mut osci, vec![Point { x: 1, y: 128 }]),
      WaveType::Saw2 => overtone(
        &mut osci,
        (1..=16).map(|i| Point { x: i, y: 128 }).collect(),
      ),
      WaveType::Rect2 => overtone(
        &mut osci,
        (0..8)
          .map(|i| Point {
            x: 1 + i * 2,
            y: 128,
          })
          .collect(),
      ),
      WaveType::Tri => {
        let n = SMP_COUNT as i32;
        osci.ready_get_sample(
          vec![
            Point { x: 0, y: 0 },
            Point { x: n / 4, y: 128 },
            Point {
              x: n * 3 / 4,
              y: -128,
            },
            Point { x: n, y: 0 },
          ],
          128,
          SMP_COUNT as u32,
          SMP_COUNT as u32,
        );
        (0..SMP_COUNT as u32)
          .map(|s| {
            (osci.get_one_sample_coordinate(s).clamp(-1.0, 1.0) * SAMPLING_TOP as f64) as i16
          })
          .collect()
      }
      _ => unreachable!("only the oscillator tables are built differently"),
    }
  }

  /// The oscillator tables are now evaluated at compile time with
  /// `lite_math::sin_const`, the series wasm runs. Natively the run time `sin`
  /// is libm, which can sit an ulp off the series; this checks that it never
  /// moves a table entry, so the native build holds the same tables as before
  /// and as wasm.
  #[test]
  fn the_tables_match_the_ones_built_at_run_time() {
    for wave_type in [
      WaveType::Sine,
      WaveType::Saw2,
      WaveType::Rect2,
      WaveType::Tri,
    ] {
      assert_eq!(
        wave_table(wave_type),
        run_time_table(wave_type).as_slice(),
        "{wave_type:?}"
      );
    }
  }

  /// Every type but the two random ones reads a full table.
  #[test]
  fn every_table_type_has_a_full_table() {
    for t in 0..WAVETYPE_COUNT as i32 {
      let wave_type = WaveType::try_from(t).unwrap();
      let expected = if matches!(wave_type, WaveType::Random | WaveType::Random2) {
        0
      } else {
        SMP_COUNT
      };
      assert_eq!(wave_table(wave_type).len(), expected, "{wave_type:?}");
    }
  }

  /// `RandomTable` reads what indexing the C++'s Random table would, from any
  /// start and across the wrap.
  #[test]
  fn the_random_generator_walks_the_random_table() {
    let mut rng = Rand::new();
    let table: Vec<i16> = (0..SMP_COUNT_RAND).map(|_| rng.get()).collect();
    for (start, &entry) in table.iter().enumerate() {
      assert_eq!(RandomTable::at(start).value, entry, "start {start}");
    }
    let stride = RANDOM_CHECKPOINT_STRIDE;
    for start in [
      0,
      1,
      stride - 1,
      stride,
      stride + 1,
      12345,
      SMP_COUNT_RAND / stride * stride,
      SMP_COUNT_RAND - 2,
      SMP_COUNT_RAND - 1,
    ] {
      let mut walk = RandomTable::at(start);
      for step in 0..SMP_COUNT_RAND + 3 {
        let index = (start + step) % SMP_COUNT_RAND;
        assert_eq!(walk.index, index);
        assert_eq!(walk.value, table[index], "start {start}, step {step}");
        walk.advance();
      }
    }
  }

  /// The C++ fills each step up to the truncated boundary `_smp_num * k / n`,
  /// so the entry sitting exactly on a boundary belongs to the step that starts
  /// there. Selecting the step per entry with `s * n / _smp_num` rounds the
  /// other way and puts it in the step before -- 7 of the 8 boundaries here.
  #[test]
  fn a_step_starts_on_its_boundary() {
    let table = wave_table(WaveType::Saw8);
    assert_eq!(table.len(), SMP_COUNT);
    for k in 1..8 {
      let boundary = SMP_COUNT * k / 8;
      assert_ne!(
        table[boundary - 1],
        table[boundary],
        "the step should change at {boundary}"
      );
      assert_eq!(
        table[boundary],
        table[boundary + 1],
        "and not a sample later"
      );
    }
    assert_eq!(table[0], SAMPLING_TOP);
    assert_eq!(table[SMP_COUNT - 1], -SAMPLING_TOP);
  }

  fn osc(wave_type: WaveType) -> NoiseOscillator {
    NoiseOscillator {
      wave_type,
      frequency: 1000.0,
      volume: 100.0,
      offset: 0.0,
      reversed: false,
    }
  }

  /// `Random2` reads no table of its own but holds values taken from
  /// `Random`'s, so asking for it has to build that one. Rendering silence here
  /// would mean the table went missing.
  #[test]
  fn sounds_a_design_made_only_of_random2() {
    let mut noise = Noise::new();
    noise.frame_count_44k = 44100 / 10;
    let mut envelopes = tinyvec::ArrayVec::new();
    // A unit with no envelope point renders silence whatever its oscillators do.
    envelopes.push(NoisePoint { x: 0, y: 100 });
    noise.units.push(NoiseUnit {
      enabled: true,
      pan: 0,
      envelopes,
      main: osc(WaveType::Random2),
      frequency: osc(WaveType::Random2),
      volume: osc(WaveType::Random2),
    });

    let frequency = FrequencyTable::new();
    let pcm =
      build_noise(&mut noise, 2, 44100, 16, &frequency).expect("a Random2 design should render");
    assert_eq!(pcm.samples().len(), 44100 / 10 * 2 * 2);
    assert!(
      pcm.samples().iter().any(|&b| b != 0),
      "a Random2 oscillator should sound"
    );
  }
}

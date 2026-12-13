//! Playback: rendering the loaded song into PCM.
//!
//! Event-free stretches are rendered in blocks of up to [`MOO_BLOCK`] samples.
//! The sample an event fires on dispatches its events first
//! ([`PxtoneService::moo_dispatch`]) and is then rendered as a block of one.

use super::{PxtoneService, StartPos, VomitPrepFlags, VomitPreparation};
use crate::error::PxtoneError;
use crate::event::{
  EVENT_DEFAULT_BASIC_KEY, EVENT_DEFAULT_GROUP_NO, EVENT_DEFAULT_VOICE_NO, EVENT_KIND_GROUP_NO,
  EVENT_KIND_KEY, EVENT_KIND_ON, EVENT_KIND_PAN_TIME, EVENT_KIND_PAN_VOLUME, EVENT_KIND_PORTAMENT,
  EVENT_KIND_TUNING, EVENT_KIND_VELOCITY, EVENT_KIND_VOICE_NO, EVENT_KIND_VOLUME, EventRecord,
};
use crate::mix::{MOO_BLOCK, MixBuffer, MixView};
use crate::unit::{ENVELOPE_POS_HELD, MAX_GROUP_COUNT, MAX_UNIT_CONTROL_VOICE, ToneContext};
use crate::woice::{BUFSIZE_TIMEPAN, VOICE_FLAG_BEATFIT, VOICE_FLAG_WAVELOOP};

const MAX_OUTPUT_AMPLITUDE: i32 = 0x7fff;

/// A fade-in in progress.
#[derive(Clone, Copy)]
struct FadeIn {
  /// Samples into the fade. The fade numerator is this over 256.
  count: u32,
  /// The fade denominator. Never 0: a fade that short is no fade.
  max: u32,
}

/// The state of a playback session, set up by [`PxtoneService::moo_preparation`].
pub(super) struct Playback {
  /// Samples per tick, as `float _moo_clock_rate`.
  ///
  /// The C++ computes it in `double` and keeps it in a `float`, and every use
  /// but the song length is `int * float` or `int / float`, so the arithmetic
  /// runs in `f32` too. Holding the `f64` moves an event by a sample wherever
  /// the quotient lands near a tick boundary, which is exactly where notes
  /// start.
  samples_per_tick: f32,
  /// 44100 over the output rate: how far a 44.1 kHz wave moves a sample.
  sample_stride: f32,
  sample_count: u32,
  sample_end: u32,
  sample_repeat: u32,
  /// Whether the next events dispatched are the catch-up to a start position
  /// past the beginning. Only those resume a note part way through; see
  /// [`PxtoneService::note_on`].
  seeking: bool,
  smooth_samples: u32,
  /// Highest group any unit or effect can reach, plus one. The groups above
  /// it never receive a sample, so the mixer leaves them alone.
  group_count: usize,
  time_pan_index: usize,
  /// The next event to dispatch.
  event_index: usize,
  looping: bool,
  mute_by_unit: bool,
  master_volume: f32,
  fade_in: Option<FadeIn>,
  pub(super) ended: bool,
}

impl Default for Playback {
  fn default() -> Self {
    Self {
      samples_per_tick: 0.0,
      sample_stride: 1.0,
      sample_count: 0,
      sample_end: 0,
      sample_repeat: 0,
      seeking: false,
      smooth_samples: 0,
      group_count: MAX_GROUP_COUNT,
      time_pan_index: 0,
      event_index: 0,
      looping: true,
      mute_by_unit: false,
      master_volume: 1.0,
      fade_in: None,
      ended: true,
    }
  }
}

/// Wraps a sample position into `[0, body)`.
///
/// `%` would call libm's `fmod` on wasm, which drags 128 bit division in. This
/// only runs when seeking into a note, where sub-sample drift is inaudible.
fn wrap_sample_pos(pos: f64, body: f64) -> f64 {
  let wrapped = pos - body * lite_math::floor(pos / body);
  // Rounding can put the result just outside the interval.
  if wrapped >= 0.0 && wrapped < body {
    wrapped
  } else {
    0.0
  }
}

impl PxtoneService {
  /// Configures a playback session. Must be called before the first [`moo`](Self::moo) call.
  pub fn moo_preparation(&mut self, prep: VomitPreparation) -> Result<(), PxtoneError> {
    let sample_rate = self.quality.sample_rate;
    if !self.data_loaded || sample_rate == 0 {
      self.moo.ended = true;
      return Err(PxtoneError::Init);
    }

    let master = self.master;
    let measure_end = prep.measure_end.unwrap_or_else(|| master.get_play_meas());
    let measure_repeat = prep.measure_repeat.unwrap_or(master.repeat_measure);

    let samples_per_tick = (60.0 * sample_rate as f64
      / (master.beat_tempo as f64 * master.ticks_per_beat as f64))
      as f32;
    let samples_per_measure =
      master.beats_per_measure as f64 * master.ticks_per_beat as f64 * samples_per_tick as f64;

    let sample_start = match prep.start_pos {
      StartPos::Float(f) => (self.calc_total_sample() as f32 * f) as u32,
      StartPos::Sample(s) => s,
      StartPos::Meas(m) => (m as f64 * samples_per_measure) as u32,
      StartPos::Beginning => 0,
    };

    // A NaN length is no fade either.
    let fade_max = ((sample_rate as f32 * prep.fade_in_secs) as u32) >> 8;
    let fade_in = (prep.fade_in_secs > 0.0 && fade_max != 0).then_some(FadeIn {
      count: 0,
      max: fade_max,
    });

    self.moo = Playback {
      samples_per_tick,
      sample_stride: 44100.0 / sample_rate as f32,
      sample_count: sample_start,
      sample_end: (measure_end as f64 * samples_per_measure) as u32,
      sample_repeat: (measure_repeat as f64 * samples_per_measure) as u32,
      seeking: sample_start > 0,
      smooth_samples: sample_rate / 250,
      group_count: self.calc_group_count(),
      time_pan_index: 0,
      event_index: 0,
      looping: prep.flags & VomitPrepFlags::LOOP != 0,
      mute_by_unit: prep.flags & VomitPrepFlags::UNIT_MUTE != 0,
      master_volume: prep.master_volume,
      fade_in,
      ended: false,
    };

    for d in &mut self.delays {
      d.tone_clear();
    }
    for u in &mut self.units {
      u.tone_clear();
    }
    self.moo_init_unit_tone();
    Ok(())
  }

  /// Highest group index reachable by any unit or effect, plus one.
  fn calc_group_count(&self) -> usize {
    let units = self
      .events
      .records()
      .iter()
      .filter(|ev| ev.kind == EVENT_KIND_GROUP_NO)
      .map(|ev| ev.value as usize)
      .filter(|&group| group < MAX_GROUP_COUNT);
    let delays = self.delays.iter().map(|d| d.group);
    let overdrives = self.overdrives.iter().map(|od| od.group);
    units
      .chain(delays)
      .chain(overdrives)
      .fold(EVENT_DEFAULT_GROUP_NO, usize::max)
      .min(MAX_GROUP_COUNT - 1)
      + 1
  }

  fn calc_total_sample(&self) -> u32 {
    let tempo = self.master.beat_tempo;
    if tempo == 0.0 {
      return 0;
    }
    let total_beats = self.master.measure_count * self.master.beats_per_measure as u32;
    (self.quality.sample_rate as f64 * 60.0 * total_beats as f64 / tempo as f64) as u32
  }

  /// Every unit back to its defaults, playing the first instrument.
  fn moo_init_unit_tone(&mut self) {
    for u in 0..self.units.len() {
      self.units[u].tone_init();
      self.moo_reset_voice_on(u, EVENT_DEFAULT_VOICE_NO);
    }
  }

  fn moo_reset_voice_on(&mut self, unit_index: usize, woice_index: usize) {
    // An instrument that does not exist leaves the unit as it was: the C++'s
    // `Woice_Get` returns NULL for it and `_moo_ResetVoiceOn` returns early.
    // Clamping played the last instrument instead (and a negative number,
    // cast to `usize`, too).
    let (Some(woice), Some(unit)) = (self.woices.get(woice_index), self.units.get_mut(unit_index))
    else {
      return;
    };

    let mut voice_flags = [0u32; MAX_UNIT_CONTROL_VOICE];
    for (dst, voice) in voice_flags.iter_mut().zip(&woice.voices) {
      *dst = voice.voice_flags;
    }
    unit.set_woice(woice.voices.len(), voice_flags);
    unit.woice_index = woice_index;

    let samples_per_tick = self.moo.samples_per_tick;
    let beat_tempo = self.master.beat_tempo;
    for (v, (voice, inst)) in woice.voices.iter().zip(&woice.instances).enumerate() {
      let tuning = voice.tuning;
      let offset_frequency = if voice.voice_flags & VOICE_FLAG_BEATFIT != 0 {
        if tuning != 0.0 {
          (inst.body_frames as f32 * beat_tempo) / (44100.0 * 60.0 * tuning)
        } else {
          0.0
        }
      } else {
        self
          .frequency
          .get(EVENT_DEFAULT_BASIC_KEY as i32 - voice.basic_key as i32)
          * tuning
      };

      let release_ticks = if samples_per_tick > 0.0 {
        (inst.envelope_release as f32 / samples_per_tick) as u32
      } else {
        0
      };

      unit.tone_reset_and_2prm(v, release_ticks, offset_frequency);
    }
  }

  /// Fills `buf` with the next chunk of 16-bit interleaved PCM audio.
  ///
  /// `buf` must be a multiple of `channels * 2` bytes. Returns the number of
  /// bytes actually written, which may be less than `buf.len()` at the end of
  /// the song. Returns 0 when playback has already ended or the buffer length
  /// is invalid.
  pub fn moo(&mut self, buf: &mut [u8]) -> usize {
    if !self.data_loaded || self.moo.ended {
      return 0;
    }
    let frame_bytes = self.quality.channels as usize * 2;
    if !buf.len().is_multiple_of(frame_bytes) {
      return 0;
    }

    let total = buf.len() / frame_bytes;
    let mut pos = 0usize;

    // One accumulator for the whole call. Only the planes of the groups the
    // song uses are ever touched, so the unused ones cost nothing but address
    // space.
    let mut data: MixBuffer = [[[0; MOO_BLOCK]; _]; _];
    let mut mix = MixView::new(&mut data);

    // Samples left that need no event/boundary check. When none are, an event
    // fires on the next one: it dispatches its events and is rendered as a
    // block of one. One call site for `moo_block`, so that it is inlined here.
    let mut safe = 0usize;
    while pos < total {
      if safe == 0 {
        safe = (self.moo_safe_count() as usize).min(total - pos);
      }
      let boundary = safe == 0;
      if boundary {
        self.moo_dispatch();
      }
      let count = safe.clamp(1, MOO_BLOCK);
      self.moo_block(&mut mix, &mut buf[pos * frame_bytes..], count);
      if boundary {
        for unit in &mut self.units {
          unit.tone_note_on_settle();
        }
        // The last sample is rendered but, as in the C++, not counted.
        if !self.moo_wrap() {
          self.moo.ended = true;
          break;
        }
      } else {
        safe -= count;
      }
      pos += count;
    }

    pos * frame_bytes
  }

  /// Returns the number of samples that can be synthesized before the next
  /// event fires or the end of the song is reached. Processing this many
  /// samples is safe without event/boundary checks.
  fn moo_safe_count(&self) -> u32 {
    let count = self.moo.sample_count;

    // Samples until the next event would fire. The dispatch fires it on the
    // first sample whose tick, worked out as `(count as f32 / rate) as i32`,
    // has reached the event's. Multiplying back gives an estimate, not that
    // sample: the product and the quotient round in different directions, and
    // at large counts they disagree by a sample or two. So the estimate is
    // walked onto the sample the division itself fires on. Both walks take a
    // handful of steps -- the disagreement is of the order of `count * 2^-23`.
    let rate = self.moo.samples_per_tick;
    let event_safe = match self.events.records().get(self.moo.event_index) {
      None => u32::MAX,
      Some(_) if rate <= 0.0 => 0,
      Some(ev) => {
        let fires = |at: u32| ((at as f32 / rate) as i32) >= ev.tick;
        let mut fire = (ev.tick as f32 * rate) as u32;
        while fire < u32::MAX && !fires(fire) {
          fire += 1;
        }
        while fire > count && fires(fire - 1) {
          fire -= 1;
        }
        fire.saturating_sub(count)
      }
    };

    // Samples until the loop/end boundary (the boundary sample itself must go
    // through the full path, so subtract 1).
    let end_safe = self.moo.sample_end.saturating_sub(count.saturating_add(1));

    event_safe.min(end_safe)
  }

  /// Dispatches the events that fire on the next sample.
  ///
  /// The C++ steps the envelopes first; see [`Unit::tone_note_on_settle`] for
  /// why this need not.
  ///
  /// [`Unit::tone_note_on_settle`]: crate::unit::Unit::tone_note_on_settle
  fn moo_dispatch(&mut self) {
    let tick = (self.moo.sample_count as f32 / self.moo.samples_per_tick) as i32;
    while let Some(&ev) = self.events.records().get(self.moo.event_index) {
      if ev.tick > tick {
        break;
      }
      self.moo.event_index += 1;
      if (ev.unit_index as usize) < self.units.len() {
        self.process_event(&ev, tick);
      }
    }
    self.moo.seeking = false;
  }

  /// After the sample events fire on, loops back to the repeat point when it
  /// was the last. Returns `false` when playback ends instead.
  fn moo_wrap(&mut self) -> bool {
    if self.moo.sample_count >= self.moo.sample_end {
      if !self.moo.looping {
        return false;
      }
      self.moo.sample_count = self.moo.sample_repeat;
      self.moo.event_index = 0;
      self.moo_init_unit_tone();
    }
    true
  }

  /// Synthesizes `count` samples into `buf`.
  ///
  /// The whole block is rendered unit by unit rather than sample by sample:
  /// walking the samples inside the per-unit loop lets the backend hoist the
  /// unit's mixing parameters and its voice-layer state out of the loop, which
  /// measurements show costs far more than the arithmetic itself. Units are
  /// independent, and integer accumulation is order-insensitive, so the mix is
  /// identical to rendering sample by sample.
  ///
  /// The caller must guarantee (via `moo_safe_count`) that no event fires
  /// after the first sample and that the end of the song does not land inside
  /// the block.
  fn moo_block(&mut self, mix: &mut MixView<'_>, buf: &mut [u8], count: usize) {
    let channels = self.quality.channels as usize;
    let time_pan_index = self.moo.time_pan_index;
    mix.begin(count, self.moo.group_count, channels);

    let ctx = ToneContext {
      mute_by_unit: self.moo.mute_by_unit,
      channels,
      time_pan_index,
      smooth_samples: self.moo.smooth_samples,
      frequency: &self.frequency,
      sample_stride: self.moo.sample_stride,
    };
    for unit in &mut self.units {
      if let Some(woice) = self.woices.get(unit.woice_index) {
        unit.tone_block(&mut mix.planes(unit.group_index), &ctx, &woice.instances);
      }
    }

    self.moo_effects(mix, channels);

    let mut fade = [0i32; MOO_BLOCK];
    let fade = self.moo_fade_block(&mut fade, count);
    self.moo_output(mix, fade, buf);

    self.moo.sample_count = self.moo.sample_count.saturating_add(count as u32);
    self.moo.time_pan_index = (time_pan_index + count) & (BUFSIZE_TIMEPAN - 1);
  }

  /// Runs the overdrives and delays over a block of group accumulators.
  ///
  /// Effect by effect rather than sample by sample. Each sample still sees the
  /// same sequence -- all the overdrives, then the delays in order -- because an
  /// overdrive is stateless and each delay still walks its ring in sample order.
  /// What changes is that the group index, the rate, the ring offset and the
  /// buffer bounds are read once for the whole block instead of being loaded
  /// back through `&mut self` on every sample.
  ///
  /// Out of line: it is called once per block, so its size is worth more than
  /// the call.
  #[inline(never)]
  fn moo_effects(&mut self, mix: &mut MixView<'_>, channels: usize) {
    for od in &self.overdrives {
      od.tone_supple(&mut mix.planes(od.group), channels);
    }
    for d in &mut self.delays {
      d.tone_supple(&mut mix.planes(d.group), channels);
    }
  }

  /// Fills `out` with the fade numerator of each sample of a block of `count`
  /// and steps the fade on by the block.
  ///
  /// Returns the numerators the fade still applies to, with their denominator.
  /// They are a prefix of the block: a fade-in stops partway through the block
  /// it completes in. None at all when no fade is running.
  fn moo_fade_block<'a>(
    &mut self,
    out: &'a mut [i32; MOO_BLOCK],
    count: usize,
  ) -> (&'a [i32], i32) {
    let Some(fade) = &mut self.moo.fade_in else {
      return (&[], 1);
    };
    let max = fade.max;
    let mut applied = count;
    for (i, slot) in out[..count].iter_mut().enumerate() {
      *slot = (fade.count >> 8) as i32;
      if fade.count < (max << 8) {
        fade.count += 1;
      } else {
        applied = i + 1;
        self.moo.fade_in = None;
        break;
      }
    }
    (&out[..applied], max as i32)
  }

  /// Sums the used groups, applies fade, master volume and clipping, and writes
  /// the block's frames.
  #[inline(never)]
  fn moo_output(&self, mix: &mut MixView<'_>, (fade, fade_max): (&[i32], i32), buf: &mut [u8]) {
    let channels = self.quality.channels as usize;
    let count = mix.count();
    let mut planes = mix.fold(self.moo.group_count, channels);

    for plane in planes.iter_mut().take(channels) {
      for (work, &numerator) in plane.iter_mut().zip(fade) {
        *work = *work * numerator / fade_max;
      }
    }

    let volume = self.moo.master_volume;
    let scale = |work: i32| {
      ((work as f32 * volume) as i32).clamp(-MAX_OUTPUT_AMPLITUDE, MAX_OUTPUT_AMPLITUDE) as i16
    };

    let [left, right] = planes;
    if channels == 2 {
      let (frames, _) = buf[..count * 4].as_chunks_mut::<4>();
      for ((frame, &l), &r) in frames.iter_mut().zip(&*left).zip(&*right) {
        let packed = scale(l) as u16 as u32 | ((scale(r) as u16 as u32) << 16);
        *frame = packed.to_le_bytes();
      }
    } else {
      let (frames, _) = buf[..count * 2].as_chunks_mut::<2>();
      for (frame, &l) in frames.iter_mut().zip(&*left) {
        *frame = scale(l).to_le_bytes();
      }
    }
  }

  /// Processes one event of a unit that exists.
  fn process_event(&mut self, ev: &EventRecord, tick: i32) {
    let samples_per_tick = self.moo.samples_per_tick;
    let channels = self.quality.channels as u32;
    let u = ev.unit_index as usize;
    let unit = &mut self.units[u];
    match ev.kind {
      EVENT_KIND_ON => self.note_on(ev, tick),
      EVENT_KIND_KEY => unit.tone_key(ev.value),
      EVENT_KIND_PAN_VOLUME => unit.tone_pan_volume(channels, ev.value),
      EVENT_KIND_PAN_TIME => unit.tone_pan_time(channels, ev.value, self.quality.sample_rate),
      EVENT_KIND_VELOCITY => unit.tone_velocity(ev.value),
      EVENT_KIND_VOLUME => unit.tone_volume(ev.value),
      EVENT_KIND_PORTAMENT => unit.tone_portament((ev.value as f32 * samples_per_tick) as u32),
      EVENT_KIND_VOICE_NO => self.moo_reset_voice_on(u, ev.value as usize),
      EVENT_KIND_GROUP_NO => unit.tone_groupno(ev.value as usize),
      EVENT_KIND_TUNING => unit.tone_tuning(f32::from_bits(ev.value as u32)),
      _ => {} // TICKS_PER_BEAT, BEAT_TEMPO, BEATS_PER_MEASURE, REPEAT, LAST are ignored
    }
  }

  /// Starts the note of an ON event on every voice of its unit's instrument.
  fn note_on(&mut self, ev: &EventRecord, tick: i32) {
    let samples_per_tick = self.moo.samples_per_tick;
    let sample_end = self.moo.sample_end;
    let unit = &mut self.units[ev.unit_index as usize];

    let on_count = ((ev.tick + ev.value - tick) as f32 * samples_per_tick) as i32;
    if on_count <= 0 {
      unit.tone_zero_lives();
      return;
    }
    unit.tone_key_on();

    // The ticks of the note already behind the playback position, which the
    // voices are moved on by. Only for the seek itself, which is ours: the C++
    // starts every note from the top of its wave, and so do we otherwise. Past
    // a loop wrap, the notes still sounding at the repeat point are dispatched
    // with their ON tick behind, and so is a note whose tick a long sample
    // skips over; resuming those part way silenced a one-shot voice that the
    // C++ plays again from the start.
    let elapsed = if self.moo.seeking { tick - ev.tick } else { 0 };
    let unit_tuning = unit.tuning;
    let unit_freq = self.frequency.get2(unit.key) * self.moo.sample_stride;

    let Some(woice) = self.woices.get(unit.woice_index) else {
      return;
    };
    // `tones_ready` builds an instance per voice; before it there are none.
    for (v, voice) in woice.voices.iter().enumerate() {
      let instance = woice.instances.get(v);
      let envelope_release = instance.map_or(0, |i| i.envelope_release);
      let envelope_size = instance.map_or(0, |i| i.envelope_size);
      let body_frames = instance.map_or(0, |i| i.body_frames);
      let wave_loop = voice.voice_flags & VOICE_FLAG_WAVELOOP != 0;
      let Some(tone) = unit.tones.get_mut(v) else {
        continue;
      };

      let note_left = ((ev.value - (tick - ev.tick)) as f32 * samples_per_tick) as i32;
      let life_count = if envelope_release > 0 {
        // The release rings on past the note, up to the end of the song or the
        // next note of the unit, whichever comes first.
        let max_life1 = note_left + envelope_release as i32;
        let c_limit = ev.tick + ev.value + tone.envelope_release as i32;
        let next_on = self.events.records()[self.moo.event_index..]
          .iter()
          .take_while(|e| e.tick <= c_limit)
          .find(|e| e.unit_index == ev.unit_index && e.kind == EVENT_KIND_ON);
        let max_life2 = match next_on {
          Some(ne) => ((ne.tick - tick) as f32 * samples_per_tick) as i32,
          None => sample_end as i32 - (tick as f32 * samples_per_tick) as i32,
        };
        max_life1.min(max_life2)
      } else {
        note_left
      };

      // The C++ assigns the count whatever it came out to and only then
      // asks whether it is positive, so a note whose life works out
      // non-positive silences the tone. Writing it only when positive
      // leaves whatever was ringing before still alive.
      tone.life_count = life_count.max(0) as u32;
      if life_count <= 0 {
        continue;
      }
      tone.on_count = on_count as u32;

      // When seeking into the middle of a note, advance sample_pos by the
      // number of samples that would have elapsed since the note's ON tick.
      // This keeps PCM/OGG voices in sync with the song position.
      tone.sample_pos = if elapsed > 0 {
        let step = tone.offset_frequency as f64 * unit_tuning as f64 * unit_freq as f64;
        let initial_pos = elapsed as f64 * samples_per_tick as f64 * step;
        let body = body_frames as f64;
        if body > 0.0 && !wave_loop && initial_pos >= body {
          // Non-looping voice whose sample data is already exhausted.
          tone.life_count = 0;
          continue;
        }
        if wave_loop && body > 0.0 {
          wrap_sample_pos(initial_pos, body)
        } else {
          initial_pos
        }
      } else {
        0.0
      };

      tone.envelope_pos = ENVELOPE_POS_HELD;
      let start = if envelope_size > 0 { 0 } else { 128 };
      tone.envelope_volume = start;
      tone.envelope_start = start;
    }
  }

  // ---- Getters ----

  /// Returns `true` when playback has reached the end.
  #[inline]
  pub fn is_end_vomit(&self) -> bool {
    self.moo.ended
  }

  /// Returns the current playback position in ticks.
  #[inline]
  pub fn moo_get_now_tick(&self) -> u32 {
    self.sample_to_tick(self.moo.sample_count)
  }

  /// Returns the tick position at which playback will end.
  #[inline]
  pub fn moo_get_end_tick(&self) -> u32 {
    self.sample_to_tick(self.moo.sample_end)
  }

  fn sample_to_tick(&self, sample: u32) -> u32 {
    if self.moo.samples_per_tick > 0.0 {
      (sample as f32 / self.moo.samples_per_tick) as u32
    } else {
      0
    }
  }

  /// Returns the current playback position as a sample offset.
  #[inline]
  pub fn moo_get_sampling_offset(&self) -> u32 {
    if self.moo.ended {
      0
    } else {
      self.moo.sample_count
    }
  }

  /// Returns the sample position at which playback will end.
  #[inline]
  pub fn moo_get_sampling_end(&self) -> u32 {
    if self.moo.ended {
      0
    } else {
      self.moo.sample_end
    }
  }

  /// Returns the total number of samples in the current playback session.
  #[inline]
  pub fn moo_get_total_sample(&self) -> u32 {
    self.calc_total_sample()
  }
}

#[cfg(test)]
mod tests {
  use super::wrap_sample_pos;

  #[test]
  fn wraps_sample_positions_like_the_remainder_operator() {
    for body in [1.0f64, 3.0, 441.0, 65536.5] {
      for i in 0..2000 {
        let pos = i as f64 * 1234.567;
        let wrapped = wrap_sample_pos(pos, body);
        assert!(
          (0.0..body).contains(&wrapped),
          "{pos} % {body} = {wrapped} is outside the body"
        );
        assert!(
          (wrapped - pos % body).abs() < 1.0e-6,
          "{pos} % {body}: {wrapped} vs {}",
          pos % body
        );
      }
    }
    assert_eq!(wrap_sample_pos(9.0, 3.0), 0.0);
    assert_eq!(wrap_sample_pos(0.5, 3.0), 0.5);
    assert_eq!(wrap_sample_pos(f64::NAN, 3.0), 0.0);
  }
}

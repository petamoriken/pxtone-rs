//! The service a song is loaded into and played from.
//!
//! Split by phase: [`load`] parses a file, [`moo`] plays it. Preparing the
//! instruments in between is short enough to live here.

mod load;
mod moo;

use crate::effect::delay::Delay;
use crate::effect::overdrive::OverDrive;
use crate::error::PxtoneError;
use crate::event::EventList;
use crate::master::Master;
use crate::pulse::frequency::FrequencyTable;
use crate::pulse::noise::Noise;
use crate::pulse::noise_builder::build_noise;
use crate::reader::Reader;
use crate::text::Text;
use crate::unit::Unit;
use crate::woice::Woice;
use alloc::vec::Vec;
use tinyvec::ArrayVec;

use moo::Playback;

const MAX_DELAY_COUNT: usize = 4;
const MAX_OVERDRIVE_COUNT: usize = 2;

// ---- Public API ----

/// Output audio quality (channel count and sample rate) used for playback and rendering.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DestinationQuality {
  /// Number of output channels. `1` = mono, `2` = stereo.
  pub channels: u8,
  /// Sample rate in Hz (samples per second).
  pub sample_rate: u32,
}

impl Default for DestinationQuality {
  fn default() -> Self {
    Self {
      channels: 2,
      sample_rate: 44100,
    }
  }
}

impl DestinationQuality {
  /// Mono and stereo are the only layouts the mixer renders.
  fn check(self) -> Result<Self, PxtoneError> {
    match self.channels {
      1 | 2 => Ok(self),
      _ => Err(PxtoneError::Init),
    }
  }
}

/// Rendered audio returned by [`PxtoneService::render_noise`].
#[derive(Debug, Clone)]
pub struct NoiseWave {
  /// Raw PCM audio data in 16-bit little-endian signed format.
  pub samples: Vec<u8>,
  /// Number of channels. `1` = mono, `2` = stereo.
  pub channels: u8,
  /// Sample rate in Hz (samples per second).
  pub sample_rate: u32,
}

/// Start position for [`VomitPreparation`].
#[derive(Clone, Debug, Default)]
pub enum StartPos {
  /// Start from the beginning of the song.
  #[default]
  Beginning,
  /// Start at the given measure.
  Meas(u32),
  /// Start at the given sample offset.
  Sample(u32),
  /// Start at a fraction of the total song length (`0.0`–`1.0`).
  Float(f32),
}

/// Flag constants for [`VomitPreparation::flags`].
pub struct VomitPrepFlags;

impl VomitPrepFlags {
  /// Mute units whose [`Unit::played`](crate::unit::Unit::played) flag is `false`.
  pub const UNIT_MUTE: u8 = 0x1;
  /// Loop playback from [`VomitPreparation::measure_repeat`] when the end is reached.
  pub const LOOP: u8 = 0x2;
}

/// Playback settings passed to [`PxtoneService::moo_preparation`].
#[derive(Clone)]
pub struct VomitPreparation {
  /// Combination of [`VomitPrepFlags`] constants.
  pub flags: u8,
  /// Where in the song to begin playback.
  pub start_pos: StartPos,
  /// Measure at which playback ends. `None` uses the song's natural end.
  pub measure_end: Option<u32>,
  /// Measure to loop back to when the end is reached. `None` uses the song's repeat point.
  pub measure_repeat: Option<u32>,
  /// Fade-in duration in seconds. `0.0` means no fade-in.
  pub fade_in_secs: f32,
  /// Master volume scale factor. `1.0` is full volume.
  pub master_volume: f32,
}

impl Default for VomitPreparation {
  fn default() -> Self {
    Self {
      flags: 0,
      start_pos: StartPos::default(),
      measure_end: None,
      measure_repeat: None,
      fade_in_secs: 0.0,
      master_volume: 1.0,
    }
  }
}

// ---- PxtoneService ----

/// Decoder and playback engine for pxtone music files (`.ptcop`).
///
/// # Typical usage
///
/// ```no_run
/// use pxtone::{DestinationQuality, PxtoneService, VomitPreparation};
///
/// let mut service = PxtoneService::new(DestinationQuality::default()).unwrap();
/// let data = std::fs::read("song.ptcop").unwrap();
/// service.read(data).unwrap();
/// service.tones_ready().unwrap();
/// service.moo_preparation(VomitPreparation::default()).unwrap();
///
/// let q = service.get_destination_quality();
/// let mut buf = vec![0u8; q.channels as usize * 2 * 4096];
/// loop {
///     let written = service.moo(&mut buf);
///     if written == 0 { break; }
///     // process buf[..written] as 16-bit LE PCM...
/// }
/// ```
pub struct PxtoneService {
  text: Text,
  master: Master,
  events: EventList,
  units: Vec<Unit>,
  delays: ArrayVec<[Delay; MAX_DELAY_COUNT]>,
  overdrives: ArrayVec<[OverDrive; MAX_OVERDRIVE_COUNT]>,
  woices: Vec<Woice>,

  frequency: FrequencyTable,
  quality: DestinationQuality,

  moo: Playback,
  data_loaded: bool,

  /// The file [`read`](Self::read) kept for [`tones_ready`](Self::tones_ready)
  /// to decode the materials out of. Freed once it has.
  raw_data: Vec<u8>,
}

impl PxtoneService {
  pub fn new(quality: DestinationQuality) -> Result<Self, PxtoneError> {
    Ok(Self {
      text: Text::new(),
      master: Master::new(),
      events: EventList::new(),
      units: Vec::new(),
      delays: ArrayVec::new(),
      overdrives: ArrayVec::new(),
      woices: Vec::new(),
      frequency: FrequencyTable::new(),
      quality: quality.check()?,
      moo: Playback::default(),
      data_loaded: false,
      raw_data: Vec::new(),
    })
  }

  /// Sets the output audio quality. The default is stereo (2 ch) at 44100 Hz.
  ///
  /// Call this before [`tones_ready`](Self::tones_ready).
  pub fn set_destination_quality(
    &mut self,
    quality: DestinationQuality,
  ) -> Result<(), PxtoneError> {
    self.quality = quality.check()?;
    Ok(())
  }

  /// Returns the current output audio quality.
  #[inline]
  pub fn get_destination_quality(&self) -> DestinationQuality {
    self.quality
  }

  /// Returns a reference to the song text metadata.
  #[inline]
  pub fn text(&self) -> &Text {
    &self.text
  }

  /// Returns a reference to the song timing parameters.
  #[inline]
  pub fn master(&self) -> &Master {
    &self.master
  }

  /// Returns a reference to the event list.
  #[inline]
  pub fn events(&self) -> &EventList {
    &self.events
  }

  /// Returns a slice of the units (tracks).
  #[inline]
  pub fn units(&self) -> &[Unit] {
    &self.units
  }

  /// Returns a mutable slice of the units (tracks).
  #[inline]
  pub fn units_mut(&mut self) -> &mut [Unit] {
    &mut self.units
  }

  /// Returns `true` if a file has been successfully loaded.
  #[inline]
  pub fn is_valid_data(&self) -> bool {
    self.data_loaded
  }

  /// Loads a `.ptnoise` file and returns the rendered audio.
  ///
  /// The output format matches the current destination quality.
  pub fn render_noise(&mut self, data: &[u8]) -> Result<NoiseWave, PxtoneError> {
    let mut noise = Noise::new();
    noise.read(&mut Reader::new(data))?;
    let DestinationQuality {
      channels,
      sample_rate,
    } = self.quality;
    let pcm = build_noise(&mut noise, channels, sample_rate, 16, &self.frequency)?;
    Ok(NoiseWave {
      samples: pcm.into_samples(),
      channels,
      sample_rate,
    })
  }

  /// Prepares all instruments for playback.
  ///
  /// Must be called after [`read`](Self::read) and before [`moo_preparation`](Self::moo_preparation).
  pub fn tones_ready(&mut self) -> Result<(), PxtoneError> {
    let sample_rate = self.quality.sample_rate;
    for w in &mut self.woices {
      w.tone_ready(&self.frequency, sample_rate, &self.raw_data)?;
    }
    self.raw_data = Vec::new();
    for d in &mut self.delays {
      d.tone_ready(
        self.master.beats_per_measure,
        self.master.beat_tempo,
        sample_rate,
      )?;
    }
    for od in &mut self.overdrives {
      od.tone_ready();
    }
    Ok(())
  }
}

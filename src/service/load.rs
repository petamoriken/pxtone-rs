//! Parsing a `.ptcop` / `.pttune` file into the service.

use super::{MAX_DELAY_COUNT, MAX_OVERDRIVE_COUNT, PxtoneService};
use crate::effect::delay::Delay;
use crate::effect::overdrive::OverDrive;
use crate::error::PxtoneError;
use crate::event::{
  EVENT_DEFAULT_BASIC_KEY, EVENT_KIND_GROUP_NO, EVENT_KIND_KEY, EVENT_KIND_TUNING,
  EVENT_KIND_VOICE_NO,
};
use crate::master::Master;
use crate::reader::Reader;
use crate::text::{Text, until_nul};
use crate::unit::{MAX_GROUP_COUNT, Unit};
use crate::woice::Woice;
use alloc::vec::Vec;

const MAX_UNIT_COUNT: usize = 50;
const MAX_WOICE_COUNT: usize = 100;
const MAX_NAME: usize = 16;

/// The format generation a file was written in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FmtVer {
  X1x,
  X2x,
  X3x,
  X4x,
  V5,
}

impl FmtVer {
  /// Up to x3x the instruments carried their own key and tuning, and had no
  /// names; reading one of those files moves them into events.
  fn is_x3x_or_older(self) -> bool {
    matches!(self, FmtVer::X1x | FmtVer::X2x | FmtVer::X3x)
  }
}

impl PxtoneService {
  /// Loads a `.ptcop` or `.pttune` file for playback. Clears any previously loaded data.
  ///
  /// The raw bytes are retained internally so that [`tones_ready`](Self::tones_ready) can load
  /// and decode PCM samples and OGG streams. They are freed automatically after `tones_ready()`
  /// completes.
  ///
  /// Call [`tones_ready`](Self::tones_ready) after loading.
  pub fn read(&mut self, data: Vec<u8>) -> Result<(), PxtoneError> {
    self.read_metadata(data.as_slice())?;
    self.raw_data = data;
    Ok(())
  }

  /// Parses the file structure without retaining the binary data (PCM samples, OGG streams).
  ///
  /// Use this for lightweight validation. For playback, use [`read`](Self::read) instead.
  pub fn read_metadata(&mut self, data: &[u8]) -> Result<(), PxtoneError> {
    let r = &mut Reader::new(data);
    self.clear();

    let fmt_ver = read_version(r)?;
    self.read_tune_items(r)?;

    if fmt_ver.is_x3x_or_older() {
      self.x3x_tuning_key_event();
      self.x3x_add_tuning_event();
    }

    if !self.master.is_playable() {
      return Err(PxtoneError::BrokenFile);
    }

    let max_event_tick = self.events.get_max_tick() as u32;
    let last_master_tick = self.master.get_last_tick();
    self
      .master
      .adjust_measure_count(max_event_tick.max(last_master_tick));

    self.data_loaded = true;
    Ok(())
  }

  /// Forgets the song, and with it any playback of it.
  fn clear(&mut self) {
    self.text = Text::new();
    self.master = Master::new();
    self.events.clear();
    self.woices.clear();
    self.units.clear();
    self.delays.clear();
    self.overdrives.clear();
    self.moo.ended = true;
    self.data_loaded = false;
    self.raw_data = Vec::new();
  }

  fn read_tune_items(&mut self, r: &mut Reader<'_>) -> Result<(), PxtoneError> {
    loop {
      let mut code = [0u8; 8];
      r.read_exact(&mut code)?;

      match &code {
        // v5 tags
        b"num UNIT" => self.read_unit_count(r)?,
        b"MasterV5" => self.master.read_v5(r)?,
        b"Event V5" => self.events.read_v5(r)?,

        b"matePCM " | b"matePCM=" => self.add_woice(r, Woice::read_mate_pcm)?,
        b"matePTV " => self.add_woice(r, Woice::read_mate_ptv)?,
        b"matePTN " => self.add_woice(r, Woice::read_mate_ptn)?,
        b"mateOGGV" => self.add_woice(r, Woice::read_mate_oggv)?,
        b"effeDELA" => {
          if self.delays.len() >= MAX_DELAY_COUNT {
            return Err(PxtoneError::UnknownFormat);
          }
          self.delays.push(Delay::read(r)?);
        }
        b"effeOVER" => {
          if self.overdrives.len() >= MAX_OVERDRIVE_COUNT {
            return Err(PxtoneError::UnknownFormat);
          }
          self.overdrives.push(OverDrive::read(r)?);
        }
        b"textNAME" => self.text.read_name(r)?,
        b"textCOMM" => self.text.read_comment(r)?,
        b"assiWOIC" => self.read_assi_woic(r)?,
        b"assiUNIT" => self.read_assi_unit(r)?,

        b"pxtoneND" | b"END=====" => {
          let _end = r.read_i32()?; // 0
          return Ok(());
        }

        // Legacy formats
        b"evenMAST" => self.master.read_x4x(r)?,
        b"evenUNIT" => self.events.read_x4x_block(r, false, true)?,
        b"pxtnUNIT" => self.read_old_unit_v3(r)?,
        b"PROJECT=" => self.read_x1x_project(r)?,
        b"UNIT====" => self.read_old_unit_v1(r)?,
        b"EVENT===" => self.events.read_x4x_block(r, true, false)?,

        b"antiOPER" => return Err(PxtoneError::AntiOperation),

        _ => return Err(PxtoneError::UnknownFormat),
      }
    }
  }

  fn read_unit_count(&mut self, r: &mut Reader<'_>) -> Result<(), PxtoneError> {
    let size = r.read_i32()?;
    if size != 4 {
      return Err(PxtoneError::UnknownFormat);
    }
    let num = r.read_i16()? as usize;
    let rrr = r.read_i16()?;
    if rrr != 0 || num > MAX_UNIT_COUNT {
      return Err(PxtoneError::UnknownFormat);
    }
    self.units.clear();
    self.units.resize_with(num, Unit::new);
    Ok(())
  }

  /// Reads a material with `read`, once there is room for it.
  fn add_woice(
    &mut self,
    r: &mut Reader<'_>,
    read: fn(&mut Reader<'_>) -> Result<Woice, PxtoneError>,
  ) -> Result<(), PxtoneError> {
    if self.woices.len() >= MAX_WOICE_COUNT {
      return Err(PxtoneError::WoiceFull);
    }
    self.woices.push(read(r)?);
    Ok(())
  }

  /// Reads the name of an instrument. Nothing plays it by name, so it is only
  /// checked.
  fn read_assi_woic(&mut self, r: &mut Reader<'_>) -> Result<(), PxtoneError> {
    let (index, _) = read_assi(r)?;
    if index >= self.woices.len() {
      return Err(PxtoneError::UnknownFormat);
    }
    Ok(())
  }

  fn read_assi_unit(&mut self, r: &mut Reader<'_>) -> Result<(), PxtoneError> {
    let (index, name) = read_assi(r)?;
    let unit = self
      .units
      .get_mut(index)
      .ok_or(PxtoneError::UnknownFormat)?;
    unit.name = until_nul(&name).to_vec();
    Ok(())
  }

  /// Reads a v1x unit struct (size:i32 + name[16] + type:u16 + group:u16)
  fn read_old_unit_v1(&mut self, r: &mut Reader<'_>) -> Result<(), PxtoneError> {
    if self.units.len() >= MAX_UNIT_COUNT {
      return Err(PxtoneError::UnknownFormat);
    }
    let _size = r.read_i32()?;
    let mut name = [0u8; MAX_NAME];
    r.read_exact(&mut name)?;
    let _utype = r.read_u16()?;
    let group = r.read_u16()?;
    let mut unit = Unit::new();
    unit.name = until_nul(&name).to_vec();
    self.add_old_unit(unit, group);
    Ok(())
  }

  /// Reads a v3x unit struct (size:i32 + type:u16 + group:u16)
  fn read_old_unit_v3(&mut self, r: &mut Reader<'_>) -> Result<(), PxtoneError> {
    if self.units.len() >= MAX_UNIT_COUNT {
      return Err(PxtoneError::UnknownFormat);
    }
    let _size = r.read_i32()?;
    let _utype = r.read_u16()?;
    let group = r.read_u16()?;
    self.add_old_unit(Unit::new(), group);
    Ok(())
  }

  /// Adds a unit of the formats that numbered a unit's instrument after the
  /// unit, and that set its group in the unit rather than by an event.
  fn add_old_unit(&mut self, unit: Unit, group: u16) {
    let index = self.units.len();
    self.units.push(unit);

    let group = (group as i32).min(MAX_GROUP_COUNT as i32 - 1);
    self
      .events
      .add_i(0, index as u8, EVENT_KIND_GROUP_NO, group);
    self
      .events
      .add_i(0, index as u8, EVENT_KIND_VOICE_NO, index as i32);
  }

  /// Reads x1x project info (size:i32 + name[16] + ...)
  fn read_x1x_project(&mut self, r: &mut Reader<'_>) -> Result<(), PxtoneError> {
    let _size = r.read_i32()?;
    let mut name = [0u8; MAX_NAME];
    r.read_exact(&mut name)?;
    let beat_tempo = r.read_f32()?;
    let ticks_per_beat = r.read_u16()?;
    let beats_per_measure = r.read_u16()? as u8;
    let _beat_note = r.read_u16()?;
    let _measure_count = r.read_u16()?;
    let _channels = r.read_u16()?;
    let _bits_per_sample = r.read_u16()?;
    let _sample_rate = r.read_u32()?;

    self.text.set_name_raw(&name);
    self.master.beats_per_measure = beats_per_measure;
    self.master.beat_tempo = beat_tempo;
    self.master.ticks_per_beat = ticks_per_beat;
    Ok(())
  }

  // ---- x3x/x2x/x1x post-processing ----

  /// Units of these formats play the instrument of their own number. Moves
  /// each instrument's basic key into the key events of its unit.
  fn x3x_tuning_key_event(&mut self) {
    let unit_count = self.units.len().min(self.woices.len());
    for u in 0..unit_count {
      let unit_index = u as u8;
      let change = self.woices[u].x3x_basic_key as i32 - EVENT_DEFAULT_BASIC_KEY as i32;
      let has_key = self
        .events
        .records()
        .iter()
        .any(|e| e.unit_index == unit_index && e.kind == EVENT_KIND_KEY);
      if !has_key {
        self.events.add_i(0, unit_index, EVENT_KIND_KEY, 0x6000);
      }
      self
        .events
        .value_change(0, -1, unit_index, EVENT_KIND_KEY, change);
    }
  }

  /// Moves each instrument's tuning into a tuning event of its unit.
  fn x3x_add_tuning_event(&mut self) {
    for (u, woice) in self.woices.iter().take(self.units.len()).enumerate() {
      if woice.x3x_tuning != 0.0 {
        self
          .events
          .add_f(0, u as u8, EVENT_KIND_TUNING, woice.x3x_tuning);
      }
    }
  }
}

/// Reads the version string.
fn read_version(r: &mut Reader<'_>) -> Result<FmtVer, PxtoneError> {
  let mut ver = [0u8; 16];
  r.read_exact(&mut ver)?;

  let fmt_ver = match &ver {
    // x1x / x2x do not have the exe_ver / rrr fields.
    b"PTCOLLAGE-050227" => return Ok(FmtVer::X1x),
    b"PTCOLLAGE-050608" | b"PTTUNE--20050608" => return Ok(FmtVer::X2x),
    b"PTCOLLAGE-060115" | b"PTTUNE--20060115" => FmtVer::X3x,
    b"PTCOLLAGE-060930" | b"PTTUNE--20060930" => FmtVer::X4x,
    b"PTCOLLAGE-071119" | b"PTTUNE--20071119" => FmtVer::V5,
    _ => return Err(PxtoneError::UnknownFormat),
  };

  let _exe_ver = r.read_u16()?;
  let _rrr = r.read_u16()?;
  Ok(fmt_ver)
}

/// Reads an `assi` block: the index of what it names, and the name.
fn read_assi(r: &mut Reader<'_>) -> Result<(usize, [u8; MAX_NAME]), PxtoneError> {
  let size = r.read_i32()?;
  if size != (2 + 2 + MAX_NAME) as i32 {
    return Err(PxtoneError::UnknownFormat);
  }
  let index = r.read_u16()? as usize;
  let rrr = r.read_u16()?;
  let mut name = [0u8; MAX_NAME];
  r.read_exact(&mut name)?;
  if rrr != 0 {
    return Err(PxtoneError::UnknownFormat);
  }
  Ok((index, name))
}

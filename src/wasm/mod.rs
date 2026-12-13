use crate::error::PxtoneError;
use crate::event::EventRecord;
use crate::pulse::noise::Noise;
use crate::reader::Reader;
use crate::service::{
  DestinationQuality, PxtoneService, StartPos, VomitPrepFlags, VomitPreparation,
};
use alloc::alloc::{Layout, alloc as sys_alloc, dealloc as sys_dealloc};
use alloc::boxed::Box;

#[cfg(not(target_feature = "atomics"))]
use talc::wasm::{WasmDynamicTalc, new_wasm_dynamic_allocator};

#[cfg(not(target_feature = "atomics"))]
#[global_allocator]
static TALC: WasmDynamicTalc = new_wasm_dynamic_allocator();

/// Traps rather than unwinding, which the wasm build has no machinery for.
/// `tools/wasm_stub_panic.ts` then blanks whatever message data is left.
#[panic_handler]
fn panic(_info: &core::panic::PanicInfo<'_>) -> ! {
  core::arch::wasm32::unreachable()
}

#[inline(always)]
fn pack_ptr_len(ptr: *const u8, len: usize) -> u64 {
  (ptr as u32 as u64) << 32 | len as u32 as u64
}

/// `(ptr, len)` of `bytes` packed as for [`pack_ptr_len`], `(0, 0)` for none.
fn pack_bytes(bytes: Option<&[u8]>) -> u64 {
  bytes.map_or(0, |b| pack_ptr_len(b.as_ptr(), b.len()))
}

/// 0 for success, -1 for any error.
fn status(result: Result<(), PxtoneError>) -> i32 {
  if result.is_ok() { 0 } else { -1 }
}

/// The service `svc` points to, or `None` for null.
///
/// # Safety
/// `svc` must be null or a valid pointer from [`service_new`].
unsafe fn service<'a>(svc: *const PxtoneService) -> Option<&'a PxtoneService> {
  unsafe { svc.as_ref() }
}

/// [`service`], mutably.
///
/// # Safety
/// `svc` must be null or a valid pointer from [`service_new`].
unsafe fn service_mut<'a>(svc: *mut PxtoneService) -> Option<&'a mut PxtoneService> {
  unsafe { svc.as_mut() }
}

/// The `len` bytes at `data`, or `None` for null.
///
/// # Safety
/// `data` must be null or valid for `len` bytes.
unsafe fn bytes<'a>(data: *const u8, len: usize) -> Option<&'a [u8]> {
  (!data.is_null()).then(|| unsafe { core::slice::from_raw_parts(data, len) })
}

/// Event `idx` of the song in `svc`.
///
/// # Safety
/// `svc` must be null or a valid pointer from [`service_new`].
unsafe fn event<'a>(svc: *const PxtoneService, idx: u32) -> Option<&'a EventRecord> {
  unsafe { service(svc) }?
    .events()
    .records()
    .get(idx as usize)
}

/// Allocates `size` bytes on the heap and returns a pointer to the buffer.
/// Returns null if `size` is 0 or allocation fails.
/// Free with [`dealloc`].
#[unsafe(no_mangle)]
pub extern "C" fn alloc(size: usize) -> *mut u8 {
  if size == 0 {
    return core::ptr::null_mut();
  }
  let layout = match Layout::array::<u8>(size) {
    Ok(l) => l,
    Err(_) => return core::ptr::null_mut(),
  };
  unsafe { sys_alloc(layout) }
}

/// Frees a buffer previously allocated by [`alloc`].
/// Does nothing if `ptr` is null or `size` is 0.
///
/// # Safety
/// `ptr` must have been returned by [`alloc`] with the same `size`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn dealloc(ptr: *mut u8, size: usize) {
  if ptr.is_null() || size == 0 {
    return;
  }
  let layout = match Layout::array::<u8>(size) {
    Ok(l) => l,
    Err(_) => return,
  };
  unsafe { sys_dealloc(ptr, layout) };
}

/// Creates a new [`PxtoneService`] and returns an owning pointer.
/// `channels` must be `1` (mono) or `2` (stereo); returns null otherwise.
/// Free with [`service_free`].
#[unsafe(no_mangle)]
pub extern "C" fn service_new(channels: u32, sample_rate: u32) -> *mut PxtoneService {
  if channels != 1 && channels != 2 {
    return core::ptr::null_mut();
  }
  let quality = DestinationQuality {
    channels: channels as u8,
    sample_rate,
  };
  match PxtoneService::new(quality) {
    Ok(svc) => Box::into_raw(Box::new(svc)),
    Err(_) => core::ptr::null_mut(),
  }
}

/// Frees a [`PxtoneService`] previously created by [`service_new`].
///
/// # Safety
/// `ptr` must have been returned by [`service_new`] and must not be used after this call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn service_free(ptr: *mut PxtoneService) {
  if !ptr.is_null() {
    unsafe { drop(Box::from_raw(ptr)) };
  }
}

/// Reads a `.ptcop` file from `data[..len]` into the service.
/// Returns 0 on success, -1 on failure or if any pointer is null.
///
/// # Safety
/// `svc` must be a valid pointer from [`service_new`].
/// `data` must be valid for `len` bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn service_read(svc: *mut PxtoneService, data: *const u8, len: usize) -> i32 {
  let (Some(svc), Some(data)) = (unsafe { service_mut(svc) }, unsafe { bytes(data, len) }) else {
    return -1;
  };
  status(svc.read(data.to_vec()))
}

/// Validates a `.ptcop`/`.pttune` file from `data[..len]` without creating a persistent service.
/// Returns 0 if valid, -1 otherwise.
///
/// # Safety
/// `data` must be valid for `len` bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn validate(data: *const u8, len: usize) -> i32 {
  let Some(data) = (unsafe { bytes(data, len) }) else {
    return -1;
  };
  let Ok(mut svc) = PxtoneService::new(DestinationQuality::default()) else {
    return -1;
  };
  status(svc.read_metadata(data))
}

/// Prepares synthesizer tones. Must be called after [`service_read`].
/// Returns 0 on success, -1 on failure or if `svc` is null.
///
/// # Safety
/// `svc` must be a valid pointer from [`service_new`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn service_tones_ready(svc: *mut PxtoneService) -> i32 {
  let Some(svc) = (unsafe { service_mut(svc) }) else {
    return -1;
  };
  status(svc.tones_ready())
}

/// Prepares playback. Must be called after [`service_tones_ready`].
/// Returns 0 on success, -1 on failure or if `svc` is null.
///
/// `start_sample` — sample offset to start from; `0` means the beginning of the song.
/// `unit_mute` — non-zero to mute units whose played flag is false.
/// `loop_` — non-zero to loop playback from the song's repeat point.
///
/// # Safety
/// `svc` must be a valid pointer from [`service_new`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn service_moo_preparation(
  svc: *mut PxtoneService,
  start_sample: u32,
  unit_mute: i32,
  loop_: i32,
) -> i32 {
  let Some(svc) = (unsafe { service_mut(svc) }) else {
    return -1;
  };
  let start_pos = if start_sample == 0 {
    StartPos::Beginning
  } else {
    StartPos::Sample(start_sample)
  };
  let mut flags = 0u8;
  if unit_mute != 0 {
    flags |= VomitPrepFlags::UNIT_MUTE;
  }
  if loop_ != 0 {
    flags |= VomitPrepFlags::LOOP;
  }
  let prep = VomitPreparation {
    flags,
    start_pos,
    ..VomitPreparation::default()
  };
  status(svc.moo_preparation(prep))
}

/// Internal: renders PCM samples into `buf[..len]`.
/// Returns `(buf, written_len)` packed as `u64` (`buf << 32 | written_len`).
/// `written_len` may be less than `len` at the end of the song, and 0 when playback
/// has already ended. Returns `(0, 0)` if any pointer is null.
///
/// # Safety
/// `svc` must be a valid pointer from [`service_new`].
/// `buf` must be valid for `len` bytes.
#[unsafe(export_name = "_service_moo_impl")]
pub unsafe extern "C" fn service_moo(svc: *mut PxtoneService, buf: *mut u8, len: usize) -> u64 {
  let Some(svc) = (unsafe { service_mut(svc) }) else {
    return 0;
  };
  if buf.is_null() {
    return 0;
  }
  let slice = unsafe { core::slice::from_raw_parts_mut(buf, len) };
  let written = svc.moo(slice);
  pack_ptr_len(buf, written)
}

/// Internal: renders a `.ptnoise` file.
/// Returns `(ptr, samples_len)` packed as `u64` (`ptr << 32 | samples_len`).
/// `ptr` points to a heap-allocated buffer of signed 16-bit interleaved PCM samples.
/// The caller must free it with `dealloc(ptr, samples_len)`.
/// Returns `(0, 0)` on failure.
///
/// # Safety
/// `svc` must be a valid pointer from [`service_new`].
/// `data` must be valid for `data_len` bytes.
#[unsafe(export_name = "_service_render_noise_impl")]
pub unsafe extern "C" fn service_render_noise(
  svc: *mut PxtoneService,
  data: *const u8,
  data_len: usize,
) -> u64 {
  let (Some(svc), Some(data)) = (unsafe { service_mut(svc) }, unsafe {
    bytes(data, data_len)
  }) else {
    return 0;
  };
  let Ok(wave) = svc.render_noise(data) else {
    return 0;
  };
  let len = wave.samples.len();
  if len == 0 {
    return 0;
  }
  let layout = match Layout::array::<u8>(len) {
    Ok(l) => l,
    Err(_) => return 0,
  };
  let ptr = unsafe { sys_alloc(layout) };
  if ptr.is_null() {
    return 0;
  }
  unsafe { core::ptr::copy_nonoverlapping(wave.samples.as_ptr(), ptr, len) };
  pack_ptr_len(ptr, len)
}

/// Validates a `.ptnoise` file from `data[..len]` without using a service.
/// Returns 0 if valid, -1 otherwise.
///
/// # Safety
/// `data` must be valid for `len` bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn validate_noise(data: *const u8, len: usize) -> i32 {
  let Some(data) = (unsafe { bytes(data, len) }) else {
    return -1;
  };
  status(Noise::new().read(&mut Reader::new(data)))
}

// --- Master getters (internal; exported via WAT multi-value wrapper `service_get_master`) ---

/// Internal: returns the ticks per beat. Returns 0 if `svc` is null.
///
/// # Safety
/// `svc` must be a valid pointer from [`service_new`] or null.
#[unsafe(export_name = "_service_get_ticks_per_beat_impl")]
pub unsafe extern "C" fn service_get_ticks_per_beat(svc: *const PxtoneService) -> u32 {
  unsafe { service(svc) }.map_or(0, |svc| svc.master().ticks_per_beat() as u32)
}

/// Internal: returns the beats per measure. Returns 0 if `svc` is null.
///
/// # Safety
/// `svc` must be a valid pointer from [`service_new`] or null.
#[unsafe(export_name = "_service_get_beats_per_measure_impl")]
pub unsafe extern "C" fn service_get_beats_per_measure(svc: *const PxtoneService) -> u32 {
  unsafe { service(svc) }.map_or(0, |svc| svc.master().beats_per_measure() as u32)
}

/// Internal: returns the tempo in beats per minute. Returns 0.0 if `svc` is null.
///
/// # Safety
/// `svc` must be a valid pointer from [`service_new`] or null.
#[unsafe(export_name = "_service_get_beat_tempo_impl")]
pub unsafe extern "C" fn service_get_beat_tempo(svc: *const PxtoneService) -> f32 {
  unsafe { service(svc) }.map_or(0.0, |svc| svc.master().beat_tempo())
}

/// Internal: returns the measure count. Returns 0 if `svc` is null.
///
/// # Safety
/// `svc` must be a valid pointer from [`service_new`] or null.
#[unsafe(export_name = "_service_get_measure_count_impl")]
pub unsafe extern "C" fn service_get_measure_count(svc: *const PxtoneService) -> u32 {
  unsafe { service(svc) }.map_or(0, |svc| svc.master().measure_count())
}

/// Internal: returns the loop start in measures. Returns 0 if `svc` is null.
///
/// # Safety
/// `svc` must be a valid pointer from [`service_new`] or null.
#[unsafe(export_name = "_service_get_repeat_measure_impl")]
pub unsafe extern "C" fn service_get_repeat_measure(svc: *const PxtoneService) -> u32 {
  unsafe { service(svc) }.map_or(0, |svc| svc.master().repeat_measure())
}

/// Internal: returns the loop end in measures, 0 meaning the full song. Returns 0 if `svc` is null.
///
/// # Safety
/// `svc` must be a valid pointer from [`service_new`] or null.
#[unsafe(export_name = "_service_get_last_measure_impl")]
pub unsafe extern "C" fn service_get_last_measure(svc: *const PxtoneService) -> u32 {
  unsafe { service(svc) }.map_or(0, |svc| svc.master().last_measure())
}

// --- Text getters (internal; exported via WAT multi-value wrappers) ---

/// Internal: returns `(ptr, len)` for the song title as raw Shift-JIS bytes, packed as
/// `u64` (`ptr << 32 | len`). The pointer is valid as long as `svc` is alive and unmodified.
/// Returns `(0, 0)` if `svc` is null or no title is set.
///
/// # Safety
/// `svc` must be a valid pointer from [`service_new`] or null.
#[unsafe(export_name = "_service_get_text_name_impl")]
pub unsafe extern "C" fn service_get_text_name(svc: *const PxtoneService) -> u64 {
  pack_bytes(unsafe { service(svc) }.and_then(|svc| svc.text().name()))
}

/// Internal: returns `(ptr, len)` for the song comment as raw Shift-JIS bytes, packed as
/// `u64` (`ptr << 32 | len`). The pointer is valid as long as `svc` is alive and unmodified.
/// Returns `(0, 0)` if `svc` is null or no comment is set.
///
/// # Safety
/// `svc` must be a valid pointer from [`service_new`] or null.
#[unsafe(export_name = "_service_get_text_comment_impl")]
pub unsafe extern "C" fn service_get_text_comment(svc: *const PxtoneService) -> u64 {
  pack_bytes(unsafe { service(svc) }.and_then(|svc| svc.text().comment()))
}

// --- Unit getters ---

/// Returns the number of units in the loaded song.
/// Returns 0 if `svc` is null.
///
/// # Safety
/// `svc` must be a valid pointer from [`service_new`] or null.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn service_get_unit_count(svc: *const PxtoneService) -> u32 {
  unsafe { service(svc) }.map_or(0, |svc| svc.units().len() as u32)
}

/// Internal: returns `(ptr, len)` for the unit's raw name bytes, packed as
/// `u64` (`ptr << 32 | len`). The pointer is valid as long as `svc` is alive and unmodified.
/// Returns `(0, 0)` if `svc` is null or `idx` is out of range.
///
/// # Safety
/// `svc` must be a valid pointer from [`service_new`] or null.
#[unsafe(export_name = "_service_get_unit_name_impl")]
pub unsafe extern "C" fn service_get_unit_name(svc: *const PxtoneService, idx: u32) -> u64 {
  pack_bytes(unsafe { service(svc) }.and_then(|svc| Some(svc.units().get(idx as usize)?.name())))
}

/// Returns 1 if the unit at `idx` is active (not muted), 0 if muted, -1 on error.
///
/// # Safety
/// `svc` must be a valid pointer from [`service_new`] or null.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn service_get_unit_played(svc: *const PxtoneService, idx: u32) -> i32 {
  unsafe { service(svc) }
    .and_then(|svc| svc.units().get(idx as usize))
    .map_or(-1, |u| u.played() as i32)
}

/// Sets whether the unit at `idx` is active (not muted).
/// Returns 0 on success, -1 on error.
///
/// # Safety
/// `svc` must be a valid pointer from [`service_new`] or null.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn service_set_unit_played(
  svc: *mut PxtoneService,
  idx: u32,
  played: i32,
) -> i32 {
  match unsafe { service_mut(svc) }.and_then(|svc| svc.units_mut().get_mut(idx as usize)) {
    Some(u) => {
      u.set_played(played != 0);
      0
    }
    None => -1,
  }
}

// --- Event getters ---

/// Returns the number of events in the loaded song.
/// Returns 0 if `svc` is null.
///
/// # Safety
/// `svc` must be a valid pointer from [`service_new`] or null.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn service_get_event_count(svc: *const PxtoneService) -> u32 {
  unsafe { service(svc) }.map_or(0, |svc| svc.events().records().len() as u32)
}

/// Internal: returns the tick of event `idx`. Returns 0 if `svc` is null or `idx` is out of range.
///
/// # Safety
/// `svc` must be a valid pointer from [`service_new`] or null.
#[unsafe(export_name = "_service_get_event_tick_impl")]
pub unsafe extern "C" fn service_get_event_tick(svc: *const PxtoneService, idx: u32) -> i32 {
  unsafe { event(svc, idx) }.map_or(0, |e| e.tick())
}

/// Internal: returns the unit index of event `idx`. Returns 0 if `svc` is null or `idx` is out of range.
///
/// # Safety
/// `svc` must be a valid pointer from [`service_new`] or null.
#[unsafe(export_name = "_service_get_event_unit_index_impl")]
pub unsafe extern "C" fn service_get_event_unit_index(svc: *const PxtoneService, idx: u32) -> u32 {
  unsafe { event(svc, idx) }.map_or(0, |e| e.unit_index() as u32)
}

/// Internal: returns the kind of event `idx`. Returns 0 if `svc` is null or `idx` is out of range.
///
/// # Safety
/// `svc` must be a valid pointer from [`service_new`] or null.
#[unsafe(export_name = "_service_get_event_kind_impl")]
pub unsafe extern "C" fn service_get_event_kind(svc: *const PxtoneService, idx: u32) -> u32 {
  unsafe { event(svc, idx) }.map_or(0, |e| e.kind() as u32)
}

/// Internal: returns the value of event `idx`. Returns 0 if `svc` is null or `idx` is out of range.
///
/// # Safety
/// `svc` must be a valid pointer from [`service_new`] or null.
#[unsafe(export_name = "_service_get_event_value_impl")]
pub unsafe extern "C" fn service_get_event_value(svc: *const PxtoneService, idx: u32) -> i32 {
  unsafe { event(svc, idx) }.map_or(0, |e| e.value())
}

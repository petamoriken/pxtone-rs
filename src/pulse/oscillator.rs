// Oscillator (pxtnPulse_Oscillator)
// Generates samples one at a time from a waveform's points.

/// A waveform, read one sample at a time.
///
/// The points are `(x, y)`: in coordinate mode a position in `0..resolution`
/// and an amplitude in `-128..=127`, in overtone mode a harmonic number and
/// its amplitude.
pub(crate) struct Oscillator<'a> {
  points: &'a [(i32, i32)],
  volume: u32,
  sample_count: u32,
  resolution: u32,
}

impl<'a> Oscillator<'a> {
  pub(crate) fn new(
    points: &'a [(i32, i32)],
    volume: u32,
    sample_count: u32,
    resolution: u32,
  ) -> Self {
    Self {
      points,
      volume,
      sample_count,
      resolution,
    }
  }

  /// Gets one sample via overtone synthesis.
  ///
  /// In `f64` throughout, as the C++ is: at `f32` the table entries this feeds
  /// come out one off after truncation.
  pub(crate) fn get_one_sample_overtone(&self, index: u32) -> f64 {
    use core::f64::consts::PI;
    let mut work = 0.0f64;
    for &(x, y) in self.points {
      let sss = 2.0 * PI * x as f64 * index as f64 / self.sample_count as f64;
      work += lite_math::sin(sss) * y as f64 / x as f64 / 128.0;
    }
    work * self.volume as f64 / 128.0
  }

  /// Gets one sample via coordinate interpolation. In `f64`, as the C++ is.
  ///
  /// A wave of no points is silent. The C++ reads the point before the first
  /// one there; the editor never writes such a wave, but a voice whose data
  /// flags leave the wave out gets one.
  pub(crate) fn get_one_sample_coordinate(&self, index: u32) -> f64 {
    let points = self.points;
    let Some(&first) = points.first() else {
      return 0.0;
    };
    let i = self.resolution * index / self.sample_count;

    // The two points either side: past the last one, the wave wraps to the
    // first; before the first one, it holds.
    let c = points
      .iter()
      .position(|&(x, _)| x > i as i32)
      .unwrap_or(points.len());
    let ((x1, y1), (x2, y2)) = if c == points.len() {
      (points[c - 1], (self.resolution as i32, first.1))
    } else if c > 0 {
      (points[c - 1], points[c])
    } else {
      (first, first)
    };

    let ii = i as i32 - x1;
    let work = if ii != 0 {
      y1 as f64 + (y2 - y1) as f64 * ii as f64 / (x2 - x1) as f64
    } else {
      y1 as f64
    };

    work * self.volume as f64 / 128.0 / 128.0
  }
}

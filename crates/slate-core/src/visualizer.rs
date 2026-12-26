//! Pure-Rust 36-band logarithmic FFT spectrum analyzer (1024-pt FFT, 512 hop,
//! 25–16000 Hz, Hann window, attack/decay smoothing) and explicit Visualizer
//! state machine (`Active` / `Economy` / `Idle` / `Suspended`).

use std::f32::consts::PI;

use crate::config::VisualizerDecay;

pub const VIS_BAND_COUNT: usize = 36;
pub const VIS_MAX_BAR_COUNT: usize = 48;
pub const VIS_VALID_BAR_COUNTS: [usize; 3] = [24, 36, 48];
pub const VIS_FFT_SIZE: usize = 1024;
pub const VIS_HOP_SIZE: usize = 512;
pub const VIS_MIN_FREQ_HZ: f32 = 25.0;
pub const VIS_MAX_FREQ_HZ: f32 = 16_000.0;
pub const VIS_PEAK_THRESHOLD: f32 = 0.002;
pub const VIS_SILENCE_TIMEOUT_SECS: f64 = 2.0;
pub const VIS_ACTIVE_FPS: u32 = 25;
pub const VIS_ECONOMY_FPS: u32 = 15;

/// Explicit operating modes replacing the 4 legacy Visualizer `.ini` skins.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum VisualizerMode {
    /// AC power with active audio (25 FPS loopback capture).
    Active,
    /// Battery saver with active audio (15 FPS loopback capture).
    Economy,
    /// Silence >= 2.0 s (`peak < 0.002`): loopback dropped, wake on `peak >= 0.002`.
    #[default]
    Idle,
    /// Fullscreen-hidden: loopback dropped, 0% CPU until un-suspended.
    Suspended,
}

impl VisualizerMode {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Active => "Active",
            Self::Economy => "Economy",
            Self::Idle => "Idle",
            Self::Suspended => "Suspended",
        }
    }

    pub const fn target_fps(self) -> Option<u32> {
        match self {
            Self::Active => Some(VIS_ACTIVE_FPS),
            Self::Economy => Some(VIS_ECONOMY_FPS),
            Self::Idle | Self::Suspended => None,
        }
    }

    pub const fn captures_loopback(self) -> bool {
        matches!(self, Self::Active | Self::Economy)
    }
}

/// Deterministic state machine for Visualizer zero-idle lifecycle.
#[derive(Debug, Clone)]
pub struct VisualizerStateMachine {
    mode: VisualizerMode,
    pre_suspend_mode: VisualizerMode,
    silent_since_secs: Option<f64>,
}

impl Default for VisualizerStateMachine {
    fn default() -> Self {
        Self::new(VisualizerMode::Idle)
    }
}

impl VisualizerStateMachine {
    pub const fn new(initial: VisualizerMode) -> Self {
        let pre = match initial {
            VisualizerMode::Suspended => VisualizerMode::Idle,
            other => other,
        };
        Self {
            mode: initial,
            pre_suspend_mode: pre,
            silent_since_secs: None,
        }
    }

    pub const fn mode(&self) -> VisualizerMode {
        self.mode
    }

    pub const fn should_capture_loopback(&self) -> bool {
        self.mode.captures_loopback()
    }

    fn active_target(on_battery: bool, battery_saver: bool) -> VisualizerMode {
        if on_battery && battery_saver {
            VisualizerMode::Economy
        } else {
            VisualizerMode::Active
        }
    }

    /// Advances the state machine at monotonic timestamp `now_secs`.
    pub fn update(
        &mut self,
        now_secs: f64,
        peak: f32,
        on_battery: bool,
        battery_saver: bool,
        fullscreen_hidden: bool,
    ) -> VisualizerMode {
        let peak = if peak.is_finite() { peak } else { 0.0 };
        if fullscreen_hidden {
            if self.mode != VisualizerMode::Suspended {
                self.pre_suspend_mode = self.mode;
                self.mode = VisualizerMode::Suspended;
                self.silent_since_secs = None;
            }
            return self.mode;
        }
        if !now_secs.is_finite() {
            return self.mode;
        }

        let target = Self::active_target(on_battery, battery_saver);

        // Exiting fullscreen suspension.
        if self.mode == VisualizerMode::Suspended {
            self.silent_since_secs = None;
            if peak >= VIS_PEAK_THRESHOLD {
                self.mode = target;
            } else {
                self.mode = match self.pre_suspend_mode {
                    VisualizerMode::Active | VisualizerMode::Economy => target,
                    VisualizerMode::Idle | VisualizerMode::Suspended => VisualizerMode::Idle,
                };
                if self.mode.captures_loopback() {
                    self.silent_since_secs = Some(now_secs);
                }
            }
            return self.mode;
        }

        match self.mode {
            VisualizerMode::Idle => {
                if peak >= VIS_PEAK_THRESHOLD {
                    self.mode = target;
                    self.silent_since_secs = None;
                }
            }
            VisualizerMode::Active | VisualizerMode::Economy => {
                if peak < VIS_PEAK_THRESHOLD {
                    let since = *self.silent_since_secs.get_or_insert(now_secs);
                    if now_secs - since >= VIS_SILENCE_TIMEOUT_SECS {
                        self.mode = VisualizerMode::Idle;
                        self.silent_since_secs = None;
                    }
                } else {
                    self.silent_since_secs = None;
                    self.mode = target;
                }
            }
            VisualizerMode::Suspended => unreachable!(),
        }

        self.mode
    }
}

/// Frequency descriptor for one logarithmic visualizer band.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FrequencyBand {
    pub index: usize,
    pub low_hz: f32,
    pub high_hz: f32,
    pub low_bin: usize,
    pub high_bin: usize,
    pub low_bin_f: f32,
    pub high_bin_f: f32,
}

/// Computes the 36 logarithmic frequency bands across `25..=16000 Hz` for `sample_rate`.
pub fn compute_band_bin_ranges(sample_rate: u32) -> [FrequencyBand; VIS_BAND_COUNT] {
    let sr = sample_rate.max(8_000) as f32;
    let nyquist = sr * 0.5;
    let f_min = VIS_MIN_FREQ_HZ.min(nyquist * 0.5);
    let f_max = VIS_MAX_FREQ_HZ.min(nyquist).max(f_min + 1.0);
    let ratio = f_max / f_min;
    let max_bin = VIS_FFT_SIZE / 2;
    let hz_per_bin = sr / VIS_FFT_SIZE as f32;

    std::array::from_fn(|i| {
        let t0 = i as f32 / VIS_BAND_COUNT as f32;
        let t1 = (i + 1) as f32 / VIS_BAND_COUNT as f32;
        let low_hz = f_min * ratio.powf(t0);
        let high_hz = f_min * ratio.powf(t1);
        let low_bin_f = (low_hz / hz_per_bin).clamp(1.0, max_bin as f32);
        let high_bin_f = (high_hz / hz_per_bin).clamp(low_bin_f, max_bin as f32);
        let low_bin = (low_bin_f.floor() as usize).clamp(1, max_bin);
        let high_bin = (high_bin_f.ceil() as usize).clamp(low_bin, max_bin);
        FrequencyBand {
            index: i,
            low_hz,
            high_hz,
            low_bin,
            high_bin,
            low_bin_f,
            high_bin_f,
        }
    })
}

/// Pure-Rust in-place 1024-pt radix-2 Cooley-Tukey forward FFT.
pub fn fft_radix2_in_place(re: &mut [f32; VIS_FFT_SIZE], im: &mut [f32; VIS_FFT_SIZE]) {
    let n = VIS_FFT_SIZE;
    // Bit-reversal permutation.
    let mut j = 0usize;
    for i in 1..n {
        let mut bit = n >> 1;
        while j & bit != 0 {
            j ^= bit;
            bit >>= 1;
        }
        j ^= bit;
        if i < j {
            re.swap(i, j);
            im.swap(i, j);
        }
    }

    // Iterative butterfly stages.
    let mut len = 2usize;
    while len <= n {
        let half = len >> 1;
        let angle = -2.0 * PI / len as f32;
        let wlen_re = angle.cos();
        let wlen_im = angle.sin();
        let mut start = 0usize;
        while start < n {
            let mut w_re = 1.0f32;
            let mut w_im = 0.0f32;
            for k in 0..half {
                let u = start + k;
                let v = u + half;
                let vr = re[v] * w_re - im[v] * w_im;
                let vi = re[v] * w_im + im[v] * w_re;
                let ur = re[u];
                let ui = im[u];
                re[u] = ur + vr;
                im[u] = ui + vi;
                re[v] = ur - vr;
                im[v] = ui - vi;
                let next_re = w_re * wlen_re - w_im * wlen_im;
                let next_im = w_re * wlen_im + w_im * wlen_re;
                w_re = next_re;
                w_im = next_im;
            }
            start += len;
        }
        len <<= 1;
    }
}

/// 36-band logarithmic spectrum analyzer with Hann windowing, overlap-50% hop buffering,
/// precomputed twiddle/bit-reversal tables, and asymmetric attack/decay smoothing.
pub struct SpectrumAnalyzer {
    sample_rate: u32,
    bands: [FrequencyBand; VIS_BAND_COUNT],
    hann: Box<[f32; VIS_FFT_SIZE]>,
    window_norm: f32,
    bit_rev: Box<[usize; VIS_FFT_SIZE]>,
    cos_table: Box<[f32; VIS_FFT_SIZE / 2]>,
    sin_table: Box<[f32; VIS_FFT_SIZE / 2]>,
    ring: Box<[f32; VIS_FFT_SIZE]>,
    ring_pos: usize,
    samples_since_hop: usize,
    re: Box<[f32; VIS_FFT_SIZE]>,
    im: Box<[f32; VIS_FFT_SIZE]>,
    mag: Box<[f32; VIS_FFT_SIZE / 2 + 1]>,
    smoothed: [f32; VIS_BAND_COUNT],
    attack: f32,
    decay: f32,
    floor_db: f32,
    ceil_db: f32,
}

impl SpectrumAnalyzer {
    pub fn new(sample_rate: u32) -> Self {
        let sr = sample_rate.max(8_000);
        let mut hann = Box::new([0.0f32; VIS_FFT_SIZE]);
        let mut window_sum = 0.0f32;
        let denom = (VIS_FFT_SIZE - 1) as f32;
        for (i, slot) in hann.iter_mut().enumerate() {
            let w = 0.5 * (1.0 - (2.0 * PI * i as f32 / denom).cos());
            *slot = w;
            window_sum += w;
        }
        let window_norm = 2.0 / window_sum.max(1.0);

        let log2_n = VIS_FFT_SIZE.trailing_zeros();
        let bit_rev = Box::new(std::array::from_fn(|i| {
            i.reverse_bits() >> (usize::BITS - log2_n)
        }));
        let cos_table = Box::new(std::array::from_fn(|k| {
            (-2.0 * PI * k as f32 / VIS_FFT_SIZE as f32).cos()
        }));
        let sin_table = Box::new(std::array::from_fn(|k| {
            (-2.0 * PI * k as f32 / VIS_FFT_SIZE as f32).sin()
        }));

        Self {
            sample_rate: sr,
            bands: compute_band_bin_ranges(sr),
            hann,
            window_norm,
            bit_rev,
            cos_table,
            sin_table,
            ring: Box::new([0.0f32; VIS_FFT_SIZE]),
            ring_pos: 0,
            samples_since_hop: 0,
            re: Box::new([0.0f32; VIS_FFT_SIZE]),
            im: Box::new([0.0f32; VIS_FFT_SIZE]),
            mag: Box::new([0.0f32; VIS_FFT_SIZE / 2 + 1]),
            smoothed: [0.0f32; VIS_BAND_COUNT],
            attack: 0.65,
            decay: 0.24,
            floor_db: -58.0,
            ceil_db: -6.0,
        }
    }

    pub fn set_decay(&mut self, decay: VisualizerDecay) {
        self.decay = decay.analyzer_decay();
    }

    pub const fn sample_rate(&self) -> u32 {
        self.sample_rate
    }

    pub fn set_sample_rate(&mut self, sample_rate: u32) {
        let sr = sample_rate.max(8_000);
        if sr != self.sample_rate {
            self.sample_rate = sr;
            self.bands = compute_band_bin_ranges(sr);
            self.reset();
        }
    }

    pub const fn bands(&self) -> &[FrequencyBand; VIS_BAND_COUNT] {
        &self.bands
    }

    pub const fn current_levels(&self) -> &[f32; VIS_BAND_COUNT] {
        &self.smoothed
    }

    /// Clears ring buffer and smoothed bars (used when entering `Idle` / `Suspended`).
    pub fn reset(&mut self) {
        self.ring.fill(0.0);
        self.ring_pos = 0;
        self.samples_since_hop = 0;
        self.smoothed.fill(0.0);
    }

    /// Decays existing bar heights toward zero without computing an FFT (for quiet frames).
    pub fn decay_step(&mut self) -> [f32; VIS_BAND_COUNT] {
        for v in &mut self.smoothed {
            *v *= 1.0 - self.decay;
            if *v < 0.001 {
                *v = 0.0;
            }
        }
        self.smoothed
    }

    /// Pushes mono PCM samples (`-1.0..=1.0`). Runs a 1024-pt FFT on every 512-sample hop
    /// and returns the latest smoothed 36-band normalized levels when at least one hop ran.
    pub fn push_samples(&mut self, samples: &[f32]) -> Option<[f32; VIS_BAND_COUNT]> {
        let mut updated = false;
        for &s in samples {
            let clamped = if s.is_finite() {
                s.clamp(-1.0, 1.0)
            } else {
                0.0
            };
            self.ring[self.ring_pos] = clamped;
            self.ring_pos = (self.ring_pos + 1) & (VIS_FFT_SIZE - 1);
            self.samples_since_hop += 1;
            if self.samples_since_hop >= VIS_HOP_SIZE {
                self.samples_since_hop = 0;
                self.compute_fft_frame();
                updated = true;
            }
        }
        updated.then_some(self.smoothed)
    }

    fn compute_fft_frame(&mut self) {
        // Fill bit-reversed input with Hann-windowed samples in chronological order.
        for i in 0..VIS_FFT_SIZE {
            let ring_idx = (self.ring_pos + i) & (VIS_FFT_SIZE - 1);
            let dst = self.bit_rev[i];
            self.re[dst] = self.ring[ring_idx] * self.hann[i];
            self.im[dst] = 0.0;
        }

        // Precomputed-twiddle radix-2 FFT (zero trig calls per frame).
        let mut len = 2usize;
        while len <= VIS_FFT_SIZE {
            let half = len >> 1;
            let stride = VIS_FFT_SIZE / len;
            let mut start = 0usize;
            while start < VIS_FFT_SIZE {
                for k in 0..half {
                    let tw = k * stride;
                    let w_re = self.cos_table[tw];
                    let w_im = self.sin_table[tw];
                    let u = start + k;
                    let v = u + half;
                    let vr = self.re[v] * w_re - self.im[v] * w_im;
                    let vi = self.re[v] * w_im + self.im[v] * w_re;
                    let ur = self.re[u];
                    let ui = self.im[u];
                    self.re[u] = ur + vr;
                    self.im[u] = ui + vi;
                    self.re[v] = ur - vr;
                    self.im[v] = ui - vi;
                }
                start += len;
            }
            len <<= 1;
        }

        let norm = self.window_norm;
        let max_bin = VIS_FFT_SIZE / 2;
        for k in 0..=max_bin {
            self.mag[k] = self.re[k].hypot(self.im[k]) * norm;
        }

        let db_span = (self.ceil_db - self.floor_db).max(1.0);
        for (idx, band) in self.bands.iter().enumerate() {
            let raw_amp = if band.high_bin_f - band.low_bin_f < 1.0 {
                // Sub-bin interpolation so closely packed bass bands stay smooth and distinct.
                let center = 0.5 * (band.low_bin_f + band.high_bin_f);
                let lo = (center.floor() as usize).clamp(0, max_bin);
                let hi = (lo + 1).min(max_bin);
                let frac = (center - lo as f32).clamp(0.0, 1.0);
                self.mag[lo] * (1.0 - frac) + self.mag[hi] * frac
            } else {
                let mut peak = 0.0f32;
                let mut sum_sq = 0.0f32;
                let mut count = 0u32;
                for k in band.low_bin..=band.high_bin.min(max_bin) {
                    let m = self.mag[k];
                    if m > peak {
                        peak = m;
                    }
                    sum_sq += m * m;
                    count += 1;
                }
                let rms = if count > 0 {
                    (sum_sq / count as f32).sqrt()
                } else {
                    0.0
                };
                // Blend peak and RMS for punchy transients without single-bin jitter.
                0.65 * peak + 0.35 * rms
            };

            let db = 20.0 * raw_amp.max(1e-7).log10();
            // Mild perceptual tilt (+0..+4.5 dB toward treble).
            let tilt_db = (idx as f32 / (VIS_BAND_COUNT - 1) as f32) * 4.5;
            let norm_level = ((db + tilt_db - self.floor_db) / db_span).clamp(0.0, 1.0);

            let prev = self.smoothed[idx];
            let next = if norm_level > prev {
                prev + (norm_level - prev) * self.attack
            } else {
                prev + (norm_level - prev) * self.decay
            };
            self.smoothed[idx] = if next < 0.001 { 0.0 } else { next.clamp(0.0, 1.0) };
        }
    }
}

/// Zero-allocation linear resampling of the 36-band FFT spectrum into `24`, `36`, or `48` bars
/// with `sensitivity` gain applied and clamped to `0.0..=1.0`.
pub fn resample_spectrum(
    src: &[f32; VIS_BAND_COUNT],
    out: &mut [f32; VIS_MAX_BAR_COUNT],
    bar_count: usize,
    sensitivity: f32,
) -> usize {
    let count = match bar_count {
        0..=30 => 24,
        31..=42 => 36,
        _ => 48,
    };
    let gain = if sensitivity.is_finite() {
        sensitivity.clamp(0.5, 2.0)
    } else {
        1.0
    };
    if count == VIS_BAND_COUNT {
        for i in 0..VIS_BAND_COUNT {
            let v = if src[i].is_finite() { src[i] } else { 0.0 };
            out[i] = (v.max(0.0) * gain).clamp(0.0, 1.0);
        }
    } else {
        let max_src = (VIS_BAND_COUNT - 1) as f32;
        let denom = (count - 1).max(1) as f32;
        for (i, slot) in out[..count].iter_mut().enumerate() {
            let pos = i as f32 * max_src / denom;
            let lo = (pos.floor() as usize).min(VIS_BAND_COUNT - 1);
            let hi = (lo + 1).min(VIS_BAND_COUNT - 1);
            let frac = pos - lo as f32;
            let a = if src[lo].is_finite() { src[lo] } else { 0.0 };
            let b = if src[hi].is_finite() { src[hi] } else { 0.0 };
            *slot = ((a + (b - a) * frac).max(0.0) * gain).clamp(0.0, 1.0);
        }
    }
    for slot in &mut out[count..] {
        *slot = 0.0;
    }
    count
}

/// Zero-allocation floating peak-cap tracker that settles strictly to `0.0` when audio goes quiet.
#[derive(Debug, Clone)]
pub struct VisualizerPeakState {
    caps: [f32; VIS_MAX_BAR_COUNT],
    hold_secs: [f32; VIS_MAX_BAR_COUNT],
}

impl Default for VisualizerPeakState {
    fn default() -> Self {
        Self {
            caps: [0.0; VIS_MAX_BAR_COUNT],
            hold_secs: [0.0; VIS_MAX_BAR_COUNT],
        }
    }
}

impl VisualizerPeakState {
    pub fn reset(&mut self) {
        self.caps.fill(0.0);
        self.hold_secs.fill(0.0);
    }

    pub fn cap(&self, index: usize) -> f32 {
        self.caps.get(index).copied().unwrap_or(0.0)
    }

    pub fn has_active(&self, bar_count: usize) -> bool {
        let n = bar_count.min(VIS_MAX_BAR_COUNT);
        self.caps[..n].iter().any(|&v| v > 0.001)
    }

    /// Updates peak caps against live `levels` over elapsed `dt_secs`.
    /// Returns `true` while any cap remains above `0.0`.
    pub fn update(
        &mut self,
        levels: &[f32; VIS_MAX_BAR_COUNT],
        bar_count: usize,
        dt_secs: f32,
        decay: VisualizerDecay,
    ) -> bool {
        let n = bar_count.min(VIS_MAX_BAR_COUNT);
        let dt = if dt_secs.is_finite() {
            dt_secs.clamp(0.0, 0.25)
        } else {
            0.0
        };
        let hold_dur = decay.peak_hold_secs();
        let fall = decay.peak_fall_per_sec() * dt;
        let mut any_active = false;

        for i in 0..n {
            let lvl = if levels[i].is_finite() {
                levels[i].clamp(0.0, 1.0)
            } else {
                0.0
            };
            if lvl >= self.caps[i] {
                self.caps[i] = lvl;
                self.hold_secs[i] = if lvl > 0.001 { hold_dur } else { 0.0 };
            } else if self.hold_secs[i] > 0.0 {
                self.hold_secs[i] = (self.hold_secs[i] - dt).max(0.0);
            } else {
                let next = self.caps[i] - fall;
                self.caps[i] = if next <= 0.002 { 0.0 } else { next };
            }
            if self.caps[i] > 0.0 {
                any_active = true;
            }
        }
        for i in n..VIS_MAX_BAR_COUNT {
            self.caps[i] = 0.0;
            self.hold_secs[i] = 0.0;
        }
        any_active
    }

    /// Decays all peak caps toward `0.0` (used when audio enters `Idle` until caps settle).
    /// Returns `true` while at least one cap is still non-zero.
    pub fn decay_only(&mut self, bar_count: usize, dt_secs: f32, decay: VisualizerDecay) -> bool {
        let zeros = [0.0f32; VIS_MAX_BAR_COUNT];
        self.update(&zeros, bar_count, dt_secs, decay)
    }
}

/// Renders 36 normalized bar heights (`0.0..=1.0`) into a fixed 36-char ASCII meter.
pub fn render_ascii_bars(bands: &[f32; VIS_BAND_COUNT]) -> String {
    const RAMP: &[u8] = b" .:-=+*#%@";
    let mut s = String::with_capacity(VIS_BAND_COUNT);
    for &v in bands {
        let clamped = if v.is_finite() { v.clamp(0.0, 1.0) } else { 0.0 };
        let idx = ((clamped * (RAMP.len() - 1) as f32).round() as usize).min(RAMP.len() - 1);
        s.push(RAMP[idx] as char);
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn band_mapping_is_monotonic_logarithmic_25_to_16000_hz() {
        let bands = compute_band_bin_ranges(48_000);
        assert_eq!(bands.len(), VIS_BAND_COUNT);
        assert!((bands[0].low_hz - 25.0).abs() < 0.01);
        assert!((bands[VIS_BAND_COUNT - 1].high_hz - 16_000.0).abs() < 1.0);
        for i in 1..VIS_BAND_COUNT {
            assert!(bands[i].low_hz >= bands[i - 1].high_hz - 0.01);
            assert!(bands[i].low_bin >= 1 && bands[i].high_bin <= VIS_FFT_SIZE / 2);
            assert!(bands[i].high_bin >= bands[i].low_bin);
        }
        // Logarithmic ratio between adjacent bands must be constant.
        let r0 = bands[0].high_hz / bands[0].low_hz;
        let r_last = bands[VIS_BAND_COUNT - 1].high_hz / bands[VIS_BAND_COUNT - 1].low_hz;
        assert!((r0 - r_last).abs() < 0.001);
    }

    #[test]
    fn fft_detects_pure_1khz_sine_in_matching_band() {
        let sr = 48_000u32;
        let mut analyzer = SpectrumAnalyzer::new(sr);
        let freq = 1_000.0f32;
        let samples: Vec<f32> = (0..(VIS_FFT_SIZE * 2))
            .map(|n| 0.5 * (2.0 * PI * freq * n as f32 / sr as f32).sin())
            .collect();

        let levels = analyzer.push_samples(&samples).expect("FFT hop emitted");
        let (peak_band, &peak_val) = levels
            .iter()
            .enumerate()
            .max_by(|a, b| a.1.total_cmp(b.1))
            .unwrap();
        let band = analyzer.bands()[peak_band];
        assert!(
            band.low_hz <= freq && freq <= band.high_hz,
            "peak band {peak_band} ({:.1}..{:.1} Hz) should contain {freq} Hz; val={peak_val}",
            band.low_hz,
            band.high_hz
        );
        assert!(peak_val > 0.7, "expected strong peak level, got {peak_val}");

        // Verify standalone FFT helper matches bin 21 (~984 Hz) / 22 (~1031 Hz).
        let mut re = [0.0f32; VIS_FFT_SIZE];
        let mut im = [0.0f32; VIS_FFT_SIZE];
        for (i, slot) in re.iter_mut().enumerate() {
            *slot = (2.0 * PI * freq * i as f32 / sr as f32).sin();
        }
        fft_radix2_in_place(&mut re, &mut im);
        let peak_bin = (1..VIS_FFT_SIZE / 2)
            .max_by(|&a, &b| re[a].hypot(im[a]).total_cmp(&re[b].hypot(im[b])))
            .unwrap();
        assert!(peak_bin == 21 || peak_bin == 22, "unexpected bin {peak_bin}");
    }

    #[test]
    fn state_machine_transitions_active_economy_idle_suspended() {
        let mut sm = VisualizerStateMachine::new(VisualizerMode::Idle);
        assert!(!sm.should_capture_loopback());

        // Silence keeps it Idle.
        assert_eq!(sm.update(0.0, 0.001, false, true, false), VisualizerMode::Idle);
        // Immediate wake on AC -> Active (25 FPS).
        assert_eq!(sm.update(0.25, 0.05, false, true, false), VisualizerMode::Active);
        assert_eq!(sm.mode().target_fps(), Some(25));
        assert!(sm.should_capture_loopback());

        // Switching to battery with saver -> Economy (15 FPS).
        assert_eq!(sm.update(0.5, 0.05, true, true, false), VisualizerMode::Economy);
        assert_eq!(sm.mode().target_fps(), Some(15));

        // Brief silence (< 2.0 s) stays Economy.
        assert_eq!(sm.update(1.0, 0.001, true, true, false), VisualizerMode::Economy);
        assert_eq!(sm.update(2.9, 0.001, true, true, false), VisualizerMode::Economy);
        // At >= 2.0 s silence -> Idle (drops loopback).
        assert_eq!(sm.update(3.0, 0.001, true, true, false), VisualizerMode::Idle);
        assert!(!sm.should_capture_loopback());
        assert_eq!(sm.mode().target_fps(), None);

        // Immediate wake again on battery -> Economy.
        assert_eq!(sm.update(3.25, 0.002, true, true, false), VisualizerMode::Economy);
        // Fullscreen -> Suspended (drops loopback).
        assert_eq!(sm.update(3.5, 0.5, false, true, true), VisualizerMode::Suspended);
        assert!(!sm.should_capture_loopback());
        // Remains suspended even with loud peak while fullscreen-hidden.
        assert_eq!(sm.update(4.0, 0.9, false, true, true), VisualizerMode::Suspended);
        // Exit fullscreen on AC with loud peak -> Active.
        assert_eq!(sm.update(4.5, 0.5, false, true, false), VisualizerMode::Active);
        // Battery saver disabled -> Active even on battery.
        assert_eq!(sm.update(5.0, 0.5, true, false, false), VisualizerMode::Active);
    }

    #[test]
    fn ascii_bars_always_36_chars() {
        let mut bands = [0.0f32; VIS_BAND_COUNT];
        bands[0] = 1.0;
        bands[17] = 0.5;
        let rendered = render_ascii_bars(&bands);
        assert_eq!(rendered.len(), VIS_BAND_COUNT);
        assert!(rendered.starts_with('@'));
        assert!(rendered.ends_with(' '));
    }

    #[test]
    fn resample_spectrum_supports_24_36_48_and_sensitivity() {
        let mut src = [0.0f32; VIS_BAND_COUNT];
        for (i, slot) in src.iter_mut().enumerate() {
            *slot = i as f32 / (VIS_BAND_COUNT - 1) as f32;
        }
        let mut out = [0.0f32; VIS_MAX_BAR_COUNT];

        assert_eq!(resample_spectrum(&src, &mut out, 24, 1.0), 24);
        assert!((out[0] - 0.0).abs() < 1e-4);
        assert!((out[23] - 1.0).abs() < 1e-4);
        assert!((out[24] - 0.0).abs() < 1e-4);

        assert_eq!(resample_spectrum(&src, &mut out, 36, 1.5), 36);
        assert!((out[17] - (17.0f32 / 35.0 * 1.5).clamp(0.0, 1.0)).abs() < 1e-4);
        assert!((out[35] - 1.0).abs() < 1e-4);

        assert_eq!(resample_spectrum(&src, &mut out, 48, 0.5), 48);
        assert!((out[47] - 0.5).abs() < 1e-4);
    }

    #[test]
    fn peak_caps_hold_decay_and_settle_to_zero() {
        let mut peaks = VisualizerPeakState::default();
        let mut levels = [0.0f32; VIS_MAX_BAR_COUNT];
        levels[0] = 0.9;
        assert!(peaks.update(&levels, 36, 0.04, VisualizerDecay::Balanced));
        assert!((peaks.cap(0) - 0.9).abs() < 1e-4);

        // First silent step is still inside hold window.
        assert!(peaks.decay_only(36, 0.04, VisualizerDecay::Balanced));
        assert!((peaks.cap(0) - 0.9).abs() < 1e-4);

        // Advance until fully settled to strictly zero.
        let mut active = true;
        for _ in 0..80 {
            active = peaks.decay_only(36, 0.04, VisualizerDecay::Balanced);
            if !active {
                break;
            }
        }
        assert!(!active);
        assert_eq!(peaks.cap(0), 0.0);
        assert!(!peaks.has_active(36));

        // Fast decays faster than Smooth.
        let mut fast = VisualizerPeakState::default();
        let mut smooth = VisualizerPeakState::default();
        fast.update(&levels, 24, 0.04, VisualizerDecay::Fast);
        smooth.update(&levels, 24, 0.04, VisualizerDecay::Smooth);
        for _ in 0..10 {
            fast.decay_only(24, 0.04, VisualizerDecay::Fast);
            smooth.decay_only(24, 0.04, VisualizerDecay::Smooth);
        }
        assert!(fast.cap(0) < smooth.cap(0));
    }

    #[test]
    fn visualizer_state_machine_and_peaks_guard_non_finite_inputs() {
        let mut sm = VisualizerStateMachine::new(VisualizerMode::Idle);
        // NaN/Inf peak must never wake Idle or stall Active silence timeout.
        assert_eq!(sm.update(1.0, f32::NAN, false, true, false), VisualizerMode::Idle);
        assert_eq!(sm.update(1.5, f32::INFINITY, false, true, false), VisualizerMode::Idle);
        assert_eq!(sm.update(2.0, 0.2, false, true, false), VisualizerMode::Active);
        assert_eq!(sm.update(2.5, f32::NAN, false, true, false), VisualizerMode::Active);
        assert_eq!(sm.update(4.6, f32::NAN, false, true, false), VisualizerMode::Idle);

        // NaN/Inf dt_secs must never poison peak caps.
        let mut peaks = VisualizerPeakState::default();
        let mut levels = [0.0f32; VIS_MAX_BAR_COUNT];
        levels[0] = 0.8;
        assert!(peaks.update(&levels, 36, 0.04, VisualizerDecay::Balanced));
        assert!(peaks.update(&levels, 36, f32::NAN, VisualizerDecay::Balanced));
        assert!(peaks.cap(0).is_finite());
        assert!((peaks.cap(0) - 0.8).abs() < 1e-4);
        assert!(peaks.decay_only(36, f32::INFINITY, VisualizerDecay::Balanced));
        assert!(peaks.cap(0).is_finite());
    }
}

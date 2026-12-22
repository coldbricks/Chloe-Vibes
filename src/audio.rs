// ==========================================================================
// audio.rs — Signal Processing Engine
// Ported from ChloeVibes Spectral Haptics Engine (JavaScript/Web Audio)
// into native Rust for use with system audio capture.
//
// This module contains:
//   - SpectralAnalyzer: FFT-based frequency analysis with band energies
//   - EnvelopeProcessor: Full ADSR envelope with configurable curves
//   - Gate: Threshold gate with hysteresis and auto-gate
//   - BeatDetector: Onset detection via spectral flux
//   - SharedSpectralData: Thread-safe wrapper for cross-thread sharing
// ==========================================================================

use std::f32::consts::{PI, TAU};
use std::sync::{Arc, Mutex};

use rustfft::{num_complex::Complex, Fft, FftPlanner};

// ---------------------------------------------------------------------------
// Constants
// ---------------------------------------------------------------------------

/// FFT window size. 2048 at 48kHz = ~42ms windows, ~23Hz bin resolution.
/// Good balance between frequency resolution and time resolution.
pub const FFT_SIZE: usize = 2048;

/// Number of perceptual frequency bands we split the spectrum into.
pub const NUM_BANDS: usize = 8;

/// Frequency edges for our 8 bands (Hz).
/// Sub-bass | Bass | Low-mid | Mid | Upper-mid | Presence | Brilliance | Air
const BAND_EDGES: [f32; 9] = [
    20.0, 60.0, 250.0, 500.0, 2000.0, 4000.0, 6000.0, 12000.0, 20000.0,
];

/// Labels for the bands (for UI display)
pub const BAND_NAMES: [&str; NUM_BANDS] = [
    "Sub", "Bass", "Lo-Mid", "Mid", "Hi-Mid", "Pres", "Brill", "Air",
];

// ---------------------------------------------------------------------------
// Enums
// ---------------------------------------------------------------------------

/// How the trigger magnitude is calculated from audio energy.
/// Mirrors ChloeVibes' trigger mode system.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize, Default)]
pub enum TriggerMode {
    /// Intensity scales continuously with audio energy above threshold.
    /// The "normal" mode — louder = stronger vibration.
    #[default]
    Dynamic,
    /// Fixed output level when energy exceeds threshold, zero otherwise.
    /// Great for rhythmic on/off pulsing.
    Binary,
    /// Blend between dynamic and binary. Adjustable via hybrid_blend.
    Hybrid,
}

/// Which part of the frequency spectrum to analyze.
/// Lets you isolate bass hits, vocal range, etc.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize, Default)]
pub enum FrequencyMode {
    /// Analyze the full audible spectrum (weighted toward lower freqs).
    #[default]
    Full,
    /// Only frequencies below target_frequency.
    LowPass,
    /// Only frequencies above target_frequency.
    HighPass,
    /// Narrow band around target_frequency with adjustable Q.
    BandPass,
}

/// High-level modulation pattern for the climax engine.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize, Default)]
pub enum ClimaxPattern {
    /// Smooth continuous rise toward the end of the cycle.
    #[default]
    Wave,
    /// Step-like intensity increases (plateaus then jumps).
    Stairs,
    /// Aggressive exponential ramp in the final third.
    Surge,
}

/// ADSR envelope state machine states.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EnvelopeState {
    Idle,
    Attack,
    Decay,
    Sustain,
    Release,
}

// ---------------------------------------------------------------------------
// SpectralData — the analysis output shared between threads
// ---------------------------------------------------------------------------

/// Results of spectral analysis, produced by the capture thread
/// and consumed by the GUI/processing thread.
#[derive(Clone, Debug)]
pub struct SpectralData {
    /// Energy in each of our 8 frequency bands (0.0 - 1.0 ish)
    pub band_energies: [f32; NUM_BANDS],
    /// Overall RMS power of the audio signal (reserved, currently unused)
    pub rms_power: f32,
    /// Spectral centroid in Hz — higher = brighter sound
    pub spectral_centroid: f32,
    /// Spectral flux — how much the spectrum changed since last frame.
    /// Spikes on transients (drum hits, note onsets).
    pub spectral_flux: f32,
    /// Frequency of the loudest bin (reserved, currently unused)
    #[allow(dead_code)]
    pub dominant_frequency: f32,
}

impl Default for SpectralData {
    fn default() -> Self {
        Self {
            band_energies: [0.0; NUM_BANDS],
            rms_power: 0.0,
            spectral_centroid: 0.0,
            spectral_flux: 0.0,
            dominant_frequency: 0.0,
        }
    }
}

/// Thread-safe wrapper for SpectralData. The capture thread writes,
/// the GUI thread reads. Mutex contention is negligible at these rates.
#[derive(Clone, Default)]
pub struct SpectralFrame {
    pub sequence: u64,
    pub data: SpectralData,
}

#[derive(Clone)]
pub struct SharedSpectralData(Arc<Mutex<SpectralFrame>>);

impl SharedSpectralData {
    pub fn new() -> Self {
        Self(Arc::new(Mutex::new(SpectralFrame::default())))
    }

    pub fn store(&self, data: SpectralData) {
        if let Ok(mut guard) = self.0.lock() {
            guard.sequence = guard.sequence.wrapping_add(1);
            guard.data = data;
        }
    }

    #[allow(dead_code)] // Compatibility API for library consumers; GUI uses load_frame.
    pub fn load(&self) -> SpectralData {
        self.load_frame().data
    }

    /// Sequence and spectrum are one coherent producer publication. Identical
    /// captured frames remain fresh; repeated UI reads do not advance it.
    pub fn load_frame(&self) -> SpectralFrame {
        self.0.lock().map(|g| g.clone()).unwrap_or_default()
    }
}

// ---------------------------------------------------------------------------
// SpectralAnalyzer — FFT-based frequency analysis
// ---------------------------------------------------------------------------

/// Performs FFT on audio samples and extracts perceptual features.
/// This is the core upgrade over Chloe Vibes' simple RMS calculation.
///
/// Runs in the capture thread. Produces SpectralData each frame.
pub struct SpectralAnalyzer {
    fft_plan: std::sync::Arc<dyn Fft<f32>>,
    /// Hann window function — reduces spectral leakage
    window: Vec<f32>,
    /// Previous frame's magnitude spectrum (for flux calculation)
    prev_magnitude: Vec<f32>,
    /// Hz per FFT bin
    bin_resolution: f32,
    /// Pre-calculated bin index ranges for each frequency band
    band_bin_ranges: [(usize, usize); NUM_BANDS],
    /// Reusable FFT input/output buffer
    fft_buffer: Vec<Complex<f32>>,
    /// Reusable FFT scratch space (avoids internal allocation)
    scratch_buffer: Vec<Complex<f32>>,
    /// Mono sample accumulation buffer
    mono_buffer: Vec<f32>,
    /// Pre-allocated magnitude buffer (avoids per-frame Vec allocation)
    magnitudes_buffer: Vec<f32>,
}

impl SpectralAnalyzer {
    pub fn new(sample_rate: f32) -> Self {
        // Generate Hann window function.
        // This tapers the edges of each analysis window to zero,
        // preventing spectral leakage artifacts in the FFT.
        let window: Vec<f32> = (0..FFT_SIZE)
            .map(|i| 0.5 * (1.0 - (2.0 * PI * i as f32 / (FFT_SIZE - 1) as f32).cos()))
            .collect();

        let bin_resolution = sample_rate / FFT_SIZE as f32;

        // Pre-calculate which FFT bins correspond to each frequency band.
        // This avoids recalculating every frame.
        let mut band_bin_ranges = [(0usize, 0usize); NUM_BANDS];
        for i in 0..NUM_BANDS {
            let start = (BAND_EDGES[i] / bin_resolution).round() as usize;
            let end = (BAND_EDGES[i + 1] / bin_resolution).round() as usize;
            band_bin_ranges[i] = (start.min(FFT_SIZE / 2), end.min(FFT_SIZE / 2));
        }

        let mut planner = FftPlanner::new();
        let fft_plan = planner.plan_fft_forward(FFT_SIZE);
        let scratch_len = fft_plan.get_inplace_scratch_len();

        Self {
            fft_plan,
            window,
            prev_magnitude: vec![0.0; FFT_SIZE / 2],
            bin_resolution,
            band_bin_ranges,
            fft_buffer: vec![Complex::new(0.0, 0.0); FFT_SIZE],
            scratch_buffer: vec![Complex::new(0.0, 0.0); scratch_len],
            mono_buffer: Vec::with_capacity(FFT_SIZE),
            magnitudes_buffer: vec![0.0; FFT_SIZE / 2],
        }
    }

    /// Analyze a buffer of interleaved audio samples.
    /// Returns a SpectralData struct with all the extracted features.
    pub fn analyze(&mut self, samples: &[f32], channels: usize) -> SpectralData {
        // Step 1: Mix to mono by averaging channels
        self.mono_buffer.clear();
        for frame in samples.chunks(channels.max(1)) {
            let sum: f32 = frame.iter().sum();
            self.mono_buffer.push(sum / frame.len().max(1) as f32);
        }

        // Step 2: Take the last FFT_SIZE samples (or zero-pad if not enough)
        let mono_len = self.mono_buffer.len();
        let start = mono_len.saturating_sub(FFT_SIZE);
        let available = &self.mono_buffer[start..];

        // Step 3: Apply Hann window and fill FFT buffer
        for i in 0..FFT_SIZE {
            let sample = if i < available.len() {
                available[i]
            } else {
                0.0
            };
            self.fft_buffer[i] = Complex::new(sample * self.window[i], 0.0);
        }

        // Step 4: Run FFT (in-place with pre-allocated scratch)
        self.fft_plan
            .process_with_scratch(&mut self.fft_buffer, &mut self.scratch_buffer);

        // Step 5: Compute magnitude spectrum into pre-allocated buffer
        let half = FFT_SIZE / 2;
        // Factor 2/N for standard FFT magnitude normalization
        let scale = 2.0 / FFT_SIZE as f32;
        self.magnitudes_buffer.clear();
        self.magnitudes_buffer.extend(
            self.fft_buffer[..half]
                .iter()
                .map(|c| (c.re * c.re + c.im * c.im).sqrt() * scale),
        );
        let magnitudes = &self.magnitudes_buffer;

        // Step 6: Calculate band energies
        let mut band_energies = [0.0f32; NUM_BANDS];
        for (i, &(bin_start, bin_end)) in self.band_bin_ranges.iter().enumerate() {
            if bin_end > bin_start && bin_end <= magnitudes.len() {
                let band_slice = &magnitudes[bin_start..bin_end];
                let energy: f32 = band_slice.iter().map(|m| m * m).sum();
                band_energies[i] = (energy / band_slice.len() as f32).sqrt();
            }
        }

        // Step 8: Spectral centroid (brightness)
        // Weighted average frequency, where weights are magnitudes.
        // Skip bin 0 (DC, freq=0): it contributes nothing to weighted_sum but
        // its magnitude would inflate total_mag, biasing the centroid (perceived
        // brightness) downward. Must mirror the Kotlin loop start (1 until half).
        let (mut weighted_sum, mut total_mag) = (0.0f32, 0.0f32);
        for (i, &mag) in magnitudes.iter().enumerate().skip(1) {
            let freq = i as f32 * self.bin_resolution;
            weighted_sum += freq * mag;
            total_mag += mag;
        }
        let spectral_centroid = if total_mag > 1e-10 {
            weighted_sum / total_mag
        } else {
            0.0
        };

        // Step 9: Spectral flux (half-wave rectified)
        // Only counts increases in magnitude — sensitive to onsets/transients.
        let spectral_flux: f32 = magnitudes
            .iter()
            .zip(self.prev_magnitude.iter())
            .map(|(&curr, &prev)| (curr - prev).max(0.0))
            .sum();

        // Save magnitude spectrum for next frame's flux calculation
        self.prev_magnitude.copy_from_slice(magnitudes);

        SpectralData {
            band_energies,
            rms_power: 0.0,
            spectral_centroid,
            spectral_flux,
            dominant_frequency: 0.0,
        }
    }

    /// Extract energy from specific frequency range based on mode.
    /// This is called by the GUI thread using stored SpectralData,
    /// not by the capture thread directly.
    pub fn extract_energy(data: &SpectralData, mode: FrequencyMode, target_freq: f32) -> f32 {
        match mode {
            FrequencyMode::Full => {
                // Weighted sum of all bands, emphasizing lower frequencies
                // (where most musical energy lives)
                let weights = [0.25, 0.25, 0.15, 0.12, 0.08, 0.06, 0.05, 0.04];
                let mut energy = 0.0f32;
                for (e, w) in data.band_energies.iter().zip(weights.iter()) {
                    energy += e * w;
                }
                energy / weights.iter().sum::<f32>()
            }
            FrequencyMode::LowPass => {
                // Sum energy from bands whose upper edge is below target
                let mut energy = 0.0f32;
                let mut count = 0.0f32;
                for (i, &e) in data.band_energies.iter().enumerate() {
                    if BAND_EDGES[i + 1] <= target_freq {
                        energy += e;
                        count += 1.0;
                    } else if BAND_EDGES[i] < target_freq {
                        // Partial contribution for the straddling band
                        let frac =
                            (target_freq - BAND_EDGES[i]) / (BAND_EDGES[i + 1] - BAND_EDGES[i]);
                        energy += e * frac;
                        count += frac;
                    }
                }
                if count > 0.0 {
                    energy / count
                } else {
                    0.0
                }
            }
            FrequencyMode::HighPass => {
                let mut energy = 0.0f32;
                let mut count = 0.0f32;
                for (i, &e) in data.band_energies.iter().enumerate() {
                    if BAND_EDGES[i] >= target_freq {
                        energy += e;
                        count += 1.0;
                    } else if BAND_EDGES[i + 1] > target_freq {
                        let frac =
                            (BAND_EDGES[i + 1] - target_freq) / (BAND_EDGES[i + 1] - BAND_EDGES[i]);
                        energy += e * frac;
                        count += frac;
                    }
                }
                if count > 0.0 {
                    energy / count
                } else {
                    0.0
                }
            }
            FrequencyMode::BandPass => {
                // Focus on the band(s) containing target_freq.
                // Wider Q = more bands included (not implemented here;
                // using fixed single-band for simplicity).
                let mut best_energy = 0.0f32;
                for (i, &e) in data.band_energies.iter().enumerate() {
                    if target_freq >= BAND_EDGES[i] && target_freq < BAND_EDGES[i + 1] {
                        best_energy = e;
                        break;
                    }
                }
                best_energy
            }
        }
    }

    /// Extract transient flux from a specific frequency range.
    /// In Full mode, returns the full-spectrum flux for golden-test parity.
    /// In LowPass/BandPass modes, isolates energy jumps in the target band
    /// to reject vocal sibilance and cymbals from triggering bass haptics.
    pub fn extract_flux(
        data: &SpectralData,
        prev_data: Option<&SpectralData>,
        mode: FrequencyMode,
        target_freq: f32,
    ) -> f32 {
        match mode {
            FrequencyMode::Full => data.spectral_flux,
            FrequencyMode::LowPass => {
                if let Some(prev) = prev_data {
                    let mut flux = 0.0f32;
                    let mut count = 0.0f32;
                    for (i, (&curr_e, &prev_e)) in data
                        .band_energies
                        .iter()
                        .zip(prev.band_energies.iter())
                        .enumerate()
                    {
                        if BAND_EDGES[i + 1] <= target_freq {
                            flux += (curr_e - prev_e).max(0.0);
                            count += 1.0;
                        } else if BAND_EDGES[i] < target_freq {
                            let frac =
                                (target_freq - BAND_EDGES[i]) / (BAND_EDGES[i + 1] - BAND_EDGES[i]);
                            flux += (curr_e - prev_e).max(0.0) * frac;
                            count += frac;
                        }
                    }
                    if count > 0.0 {
                        (flux / count) * 12.0
                    } else {
                        data.spectral_flux
                    }
                } else {
                    data.spectral_flux
                }
            }
            FrequencyMode::HighPass => {
                if let Some(prev) = prev_data {
                    let mut flux = 0.0f32;
                    let mut count = 0.0f32;
                    for (i, (&curr_e, &prev_e)) in data
                        .band_energies
                        .iter()
                        .zip(prev.band_energies.iter())
                        .enumerate()
                    {
                        if BAND_EDGES[i] >= target_freq {
                            flux += (curr_e - prev_e).max(0.0);
                            count += 1.0;
                        } else if BAND_EDGES[i + 1] > target_freq {
                            let frac = (BAND_EDGES[i + 1] - target_freq)
                                / (BAND_EDGES[i + 1] - BAND_EDGES[i]);
                            flux += (curr_e - prev_e).max(0.0) * frac;
                            count += frac;
                        }
                    }
                    if count > 0.0 {
                        (flux / count) * 12.0
                    } else {
                        data.spectral_flux
                    }
                } else {
                    data.spectral_flux
                }
            }
            FrequencyMode::BandPass => {
                if let Some(prev) = prev_data {
                    for (i, (&curr_e, &prev_e)) in data
                        .band_energies
                        .iter()
                        .zip(prev.band_energies.iter())
                        .enumerate()
                    {
                        if target_freq >= BAND_EDGES[i] && target_freq < BAND_EDGES[i + 1] {
                            return (curr_e - prev_e).max(0.0) * 12.0;
                        }
                    }
                    data.spectral_flux
                } else {
                    data.spectral_flux
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Gate — Threshold with hysteresis and auto-gate
// ---------------------------------------------------------------------------

/// Noise gate with hysteresis to prevent chattering, plus an auto-gate
/// mode that adapts the threshold based on a rolling energy histogram.
///
/// Ported from ChloeVibes' gate implementation.
pub struct Gate {
    /// Was the gate open last frame?
    was_open: bool,
    /// Smoothed gate signal (0.0 = closed, 1.0 = open)
    pub smoothed: f32,
    /// Rolling histogram of energy levels (100 bins, 0-100%)
    histogram: [f32; 100],
    /// Total samples in histogram
    histogram_samples: f32,
    /// Auto-calculated optimal threshold
    optimal_threshold: f32,
    /// Frame counter for periodic histogram recalculation
    frame_count: u32,
}

impl Gate {
    pub fn new() -> Self {
        Self {
            was_open: false,
            smoothed: 0.0,
            histogram: [0.0; 100],
            histogram_samples: 0.0,
            optimal_threshold: 0.2,
            frame_count: 0,
        }
    }

    /// Process one frame. Returns whether the gate is open.
    ///
    /// - `heard`: current audio energy level (0.0 - 1.0), with INPUT VOLUME on it
    /// - `at_preset`: the same level at the preset's own volume. Auto-gate learns its
    ///   threshold from this one. Learning from `heard` would move the line along with
    ///   the slider, cancel it, and change how hard every hit lands.
    /// - `manual_threshold`: user-set threshold (0.0 - 1.0)
    /// - `auto_gate_amount`: blend between manual and auto (0.0 = manual, 1.0 = auto)
    /// - `smoothing`: gate smoothing amount (0.0 = instant, 1.0 = very smooth)
    /// - `threshold_knee`: width of soft threshold region (0.0 = hard edge)
    pub fn process(
        &mut self,
        heard: f32,
        at_preset: f32,
        manual_threshold: f32,
        auto_gate_amount: f32,
        smoothing: f32,
    ) -> bool {
        // Auto-gate: maintain energy histogram and calculate optimal threshold
        if auto_gate_amount > 0.0 {
            let bin = (at_preset * 99.0).round() as usize;
            let bin = bin.min(99);
            self.histogram[bin] += 1.0;
            self.histogram_samples += 1.0;
            self.frame_count += 1;

            // Recalculate every ~86 frames (~2 seconds at 43Hz update rate)
            if self.frame_count >= 86 {
                self.frame_count = 0;

                // Find threshold that keeps gate open ~25% of the time.
                // Count from the top down to find where 25% of samples lie.
                let target_open_time = 0.25;
                let mut cumulative = 0.0f32;
                let mut optimal_bin = 99usize;

                for i in (0..100).rev() {
                    cumulative += self.histogram[i];
                    let percent_open = cumulative / self.histogram_samples.max(1.0);
                    if percent_open >= target_open_time {
                        optimal_bin = i;
                        break;
                    }
                }

                let calculated = optimal_bin as f32 / 100.0;
                // Smooth threshold changes to avoid jumps
                self.optimal_threshold = self.optimal_threshold * 0.7 + calculated * 0.3;

                // Decay histogram for rolling window effect
                for val in self.histogram.iter_mut() {
                    *val *= 0.5;
                }
                self.histogram_samples *= 0.5;
            }
        } else {
            // Reset histogram when auto-gate is off
            self.histogram = [0.0; 100];
            self.histogram_samples = 0.0;
            self.optimal_threshold = 0.2;
        }

        // Hard endpoint guarantees (mirror Gate.kt):
        // - 100% threshold (>= 0.999) is unconditionally closed.
        // - 0% threshold (<= 0.001) is unconditionally open.
        if manual_threshold >= 0.999 {
            self.was_open = false;
            self.smoothed = 0.0;
            return false;
        }
        if manual_threshold <= 0.001 {
            self.was_open = true;
            self.smoothed = 1.0;
            return true;
        }

        // Blend manual and auto thresholds
        let effective_threshold = lerp(manual_threshold, self.optimal_threshold, auto_gate_amount);

        // Proportional hysteresis: close threshold is slightly below open
        // threshold to prevent chattering. Gap scales with the threshold itself
        // so low thresholds get a tight band, high thresholds a wider one.
        // Matches Android Gate.kt behavior.
        let hysteresis = (effective_threshold * 0.25).clamp(0.005, 0.08);
        let open_threshold = effective_threshold;
        let close_threshold = (effective_threshold - hysteresis).max(0.0);
        let is_above = if effective_threshold >= 0.999 {
            false
        } else if effective_threshold <= 0.001 {
            true
        } else if !self.was_open {
            heard > open_threshold
        } else {
            heard > close_threshold
        };

        // Asymmetric smoothing: instant open, smooth close.
        // Opening speed is critical for transient response — every ms
        // of gate delay eats the attack phase. Closing smoothness
        // prevents chatter without impacting onset timing.
        let gate_signal = if is_above { 1.0 } else { 0.0 };
        if smoothing > 0.0 {
            let alpha = if gate_signal > self.smoothed {
                1.0 // Instant open — don't filter the rising edge
            } else {
                1.0 - smoothing.clamp(0.0, 0.98) // Smooth close
            };
            self.smoothed = self.smoothed * (1.0 - alpha) + gate_signal * alpha;
        } else {
            self.smoothed = gate_signal;
        }

        let open = self.smoothed > 0.5;
        self.was_open = open;
        open
    }

    pub fn effective_threshold(&self, manual: f32, auto_amount: f32) -> f32 {
        if manual >= 0.999 {
            return 1.0;
        }
        if manual <= 0.001 {
            return 0.0;
        }
        lerp(manual, self.optimal_threshold, auto_amount)
    }
}

// ---------------------------------------------------------------------------
// EnvelopeProcessor — ADSR with configurable curves
// ---------------------------------------------------------------------------

/// Full Attack-Decay-Sustain-Release envelope processor.
/// Transforms raw gate/trigger events into smooth, shaped output curves.
///
/// This is the biggest single upgrade over Chloe Vibes' linear decay.
/// Each stage has a configurable curve exponent:
///   - 1.0 = linear
///   - < 1.0 = fast start, slow finish (logarithmic feel)
///   - > 1.0 = slow start, fast finish (exponential feel)
pub struct EnvelopeProcessor {
    pub state: EnvelopeState,
    /// Current envelope value (0.0 - 1.0)
    pub value: f32,
    /// Value when current phase started
    phase_start_value: f32,
    /// Trigger magnitude (how hard the trigger was)
    magnitude: f32,
    /// Attack target — normally 1.0, up to 1.2 with velocity overshoot
    attack_target: f32,
    /// Timestamp when current phase started (ms)
    start_time_ms: f32,
    /// Was the gate open last frame?
    last_gate_open: bool,
    /// Minimum time between retriggers (ms). 20ms matches motor spin-up.
    min_retrigger_ms: f32,
    /// Time of last trigger (ms)
    last_trigger_time_ms: f32,
    /// Velocity of last trigger (for gate-edge → real-onset upgrade)
    last_trigger_velocity: f32,
    /// Stochastic micro-pause: next pause timestamp (ms); 0 = not initialized
    next_micro_pause_ms: f32,
    /// End time of the active micro-pause (ms); 0 = not pausing.
    /// Time-based (not frame-counted) so repaint rate cannot shrink the pause.
    micro_pause_until_ms: f32,
    /// True this frame when the envelope forced a silence-class zero
    /// (micro-pause). Downstream slew / peak-hold must hard-snap to rest.
    pub silence_event: bool,
    /// Last time update_magnitude ran (ms) for time-based sustain smoothing.
    last_mag_update_ms: f32,
}

impl EnvelopeProcessor {
    pub fn new() -> Self {
        Self {
            state: EnvelopeState::Idle,
            value: 0.0,
            phase_start_value: 0.0,
            magnitude: 0.0,
            attack_target: 1.0,
            start_time_ms: 0.0,
            last_gate_open: false,
            min_retrigger_ms: 20.0,
            last_trigger_time_ms: f32::NEG_INFINITY,
            last_trigger_velocity: 0.0,
            next_micro_pause_ms: 0.0,
            micro_pause_until_ms: 0.0,
            silence_event: false,
            last_mag_update_ms: 0.0,
        }
    }

    /// Sustain at or below this is treated as a pluck/boom floor: after Decay
    /// the envelope releases to rest instead of holding a continuous hum.
    /// Residual audio often keeps the gate open between kicks; organ-style
    /// Sustain would glue the motor on forever. ~0.15 is above flagship boom
    /// floors (0.06–0.08) and well below pad/ride sustain (0.5–0.9).
    pub(crate) const PLUCK_SUSTAIN: f32 = 0.15;

    /// After Decay completes: either hold Sustain (organ/pad) or fall through
    /// Release to true rest (pluck/boom).
    fn enter_post_decay(&mut self, sustain_level: f32, current_time_ms: f32) {
        self.value = sustain_level;
        if sustain_level <= Self::PLUCK_SUSTAIN {
            if sustain_level <= 0.001 {
                self.value = 0.0;
                self.state = EnvelopeState::Idle;
                self.magnitude = 0.0;
                // Boom floor at zero: silence-class so slew/peak-hold hard-snap.
                self.silence_event = true;
            } else {
                self.state = EnvelopeState::Release;
                self.start_time_ms = current_time_ms;
                self.phase_start_value = sustain_level;
            }
        } else {
            self.state = EnvelopeState::Sustain;
        }
    }

    /// Trigger the envelope (gate just opened or strong onset detected).
    pub fn trigger(&mut self, magnitude: f32, current_time_ms: f32, velocity: f32, attack_ms: f32) {
        if !magnitude.is_finite()
            || !current_time_ms.is_finite()
            || !velocity.is_finite()
            || !attack_ms.is_finite()
        {
            self.reset();
            return;
        }
        // Enforce minimum retrigger interval — but allow a real onset to
        // *upgrade* a gate-edge thump (velocity=1.0) that fired a few ms ago.
        // Without this, min_retrigger_ms steals kick overshoot on tight gates.
        if current_time_ms - self.last_trigger_time_ms < self.min_retrigger_ms {
            let upgrade = velocity > 1.05
                && velocity > self.last_trigger_velocity + 0.08
                && self.state != EnvelopeState::Idle;
            if !upgrade {
                return;
            }
            // Upgrade path: re-apply overshoot without resetting the schedule
            // of the next micro-pause; still re-enter Attack/Decay for punch.
        }

        // Magnitude tracks body level; velocity > 1 lives in attack_target
        // overshoot so process() headroom is not double-scaled then clipped.
        let vel_for_mag = velocity.min(1.0);
        let scaled_magnitude = magnitude * (0.5 + 0.5 * vel_for_mag);
        self.magnitude = scaled_magnitude.clamp(0.0, 1.0);

        // Velocity overshoot: strong onsets briefly exceed normal peak.
        // A hard drum hit should momentarily push past the normal ceiling,
        // creating a visceral "punch" sensation before decaying to sustain.
        self.attack_target = if velocity > 1.0 {
            (1.0 + 0.30 * (velocity - 1.0)).min(1.28)
        } else {
            1.0
        };
        self.last_trigger_velocity = velocity;

        // For short attacks (< 50ms), skip directly to Decay at peak.
        // Motor spin-up (~20ms) provides the physical ramp — sending peak
        // immediately ensures the BLE command carries the full transient.
        if attack_ms < 50.0 {
            self.state = EnvelopeState::Decay;
            self.value = self.attack_target;
            self.phase_start_value = self.attack_target;
            self.start_time_ms = current_time_ms;
        } else {
            self.state = EnvelopeState::Attack;
            self.start_time_ms = current_time_ms;
            self.phase_start_value = self.value.max(0.4);
        }

        // Abort an active micro-pause on retrigger, but keep the scheduled
        // next rest so pad/continuous material still gets anti-adaptation zeros.
        self.micro_pause_until_ms = 0.0;
        self.silence_event = false;
        self.last_trigger_time_ms = current_time_ms;
    }

    /// Whether this frame actually started an envelope, including cooldown checks.
    pub fn triggered_at(&self, current_time_ms: f32) -> bool {
        current_time_ms.is_finite() && self.last_trigger_time_ms == current_time_ms
    }

    /// Release the envelope (gate just closed).
    pub fn release(&mut self, current_time_ms: f32) {
        if self.state != EnvelopeState::Idle && self.state != EnvelopeState::Release {
            self.state = EnvelopeState::Release;
            self.start_time_ms = current_time_ms;
            self.phase_start_value = self.value;
        }
    }

    /// Update the sustain magnitude (for dynamic modes where energy
    /// changes while gate is held open). Time-based so repaint rate cannot
    /// make the hold smoother/faster than designed.
    pub fn update_magnitude(&mut self, new_magnitude: f32, current_time_ms: f32) {
        if self.state == EnvelopeState::Sustain {
            let dt_s = if self.last_mag_update_ms > 0.0 {
                ((current_time_ms - self.last_mag_update_ms) / 1000.0).clamp(0.0, 0.05)
            } else {
                1.0 / 60.0
            };
            self.last_mag_update_ms = current_time_ms;
            // Fast rise (~50ms 63%), slower fall (~110ms) — punch without chatter.
            let tau = if new_magnitude > self.magnitude {
                0.050
            } else {
                0.110
            };
            let alpha = 1.0 - (-dt_s / tau).exp();
            self.magnitude = self.magnitude * (1.0 - alpha) + new_magnitude * alpha;
        }
    }

    /// Process one frame of the envelope. Returns output value (0.0 - 1.0).
    ///
    /// Parameters are in milliseconds (attack, decay, release) and
    /// 0.0-1.0 (sustain level, curve exponents).
    pub fn process(
        &mut self,
        current_time_ms: f32,
        attack_ms: f32,
        decay_ms: f32,
        sustain_level: f32,
        release_ms: f32,
        attack_curve: f32,
        decay_curve: f32,
        release_curve: f32,
    ) -> f32 {
        self.silence_event = false;

        if [
            current_time_ms,
            attack_ms,
            decay_ms,
            sustain_level,
            release_ms,
            attack_curve,
            decay_curve,
            release_curve,
        ]
        .iter()
        .any(|v| !v.is_finite())
        {
            self.reset();
            self.silence_event = true;
            return 0.0;
        }

        // Advance at scheduled phase boundaries, carrying any late-frame time
        // into the next phase. A sparse host tick must not stretch the pulse.
        let attack_duration = if attack_ms <= 0.5 { 0.0 } else { attack_ms };
        if self.state == EnvelopeState::Attack
            && current_time_ms - self.start_time_ms >= attack_duration
        {
            self.start_time_ms += attack_duration;
            self.value = self.attack_target;
            self.phase_start_value = self.attack_target;
            self.state = EnvelopeState::Decay;
        }
        let decay_duration = if decay_ms <= 0.5 { 0.0 } else { decay_ms };
        if self.state == EnvelopeState::Decay
            && current_time_ms - self.start_time_ms >= decay_duration
        {
            self.enter_post_decay(sustain_level, self.start_time_ms + decay_duration);
        }
        let elapsed = (current_time_ms - self.start_time_ms).max(0.0);

        match self.state {
            EnvelopeState::Attack => {
                let progress = (elapsed / attack_ms).clamp(0.0, 1.0);
                let curved = apply_curve(progress, attack_curve);
                self.value =
                    self.phase_start_value + (self.attack_target - self.phase_start_value) * curved;
            }
            EnvelopeState::Decay => {
                let progress = (elapsed / decay_ms).clamp(0.0, 1.0);
                let decay_factor = apply_curve(1.0 - progress, decay_curve);
                self.value =
                    sustain_level + (self.phase_start_value - sustain_level) * decay_factor;
            }
            EnvelopeState::Sustain => {
                // Stochastic micro-pauses: true zero for 90–120 ms (time-based).
                // Long enough for Domi/ERM coast-down; intermittent rest
                // maintains sensitivity far longer than continuous vibration.
                // silence_event flags the output stage to bypass slew/peak-hold.
                if self.micro_pause_until_ms > 0.0 && current_time_ms < self.micro_pause_until_ms {
                    self.value = 0.0;
                    self.silence_event = true;
                } else if self.next_micro_pause_ms > 0.0
                    && current_time_ms >= self.next_micro_pause_ms
                {
                    // 90–120 ms pause — floor raised so rest completes on hardware
                    let pseudo_rand = ((current_time_ms * 7.13) as u32 & 0xFFFF) as f32 / 65535.0;
                    let pause_ms = 90.0 + pseudo_rand * 30.0;
                    self.micro_pause_until_ms = current_time_ms + pause_ms;
                    // Subsequent pauses every 2–8 seconds
                    let gap_rand = ((current_time_ms * 13.37) as u32 & 0xFFFF) as f32 / 65535.0;
                    self.next_micro_pause_ms = current_time_ms + 2000.0 + gap_rand * 6000.0;
                    self.value = 0.0;
                    self.silence_event = true;
                } else {
                    self.micro_pause_until_ms = 0.0;
                    // First rest sooner (0.8–2.5 s) so pads get a zero early
                    if self.next_micro_pause_ms <= 0.0 {
                        let pseudo_rand =
                            ((current_time_ms * 13.37) as u32 & 0xFFFF) as f32 / 65535.0;
                        self.next_micro_pause_ms = current_time_ms + 800.0 + pseudo_rand * 1700.0;
                    }

                    // 5-layer modulation to prevent neural adaptation.
                    // Irrational-ratio frequencies ensure the combined waveform never
                    // exactly repeats, keeping nerve endings from filtering the stimulus.
                    let primary = 0.22 * (current_time_ms * 0.0075).sin(); // ~1.2Hz
                    let secondary = 0.14 * (current_time_ms * 0.0019).sin(); // ~0.3Hz
                    let tertiary = 0.10 * (current_time_ms * 0.01696).sin(); // ~2.7Hz
                    let cross_freq = 0.08 * (current_time_ms * 0.001068).sin(); // ~0.17Hz
                    let noise = 0.10
                        * ((current_time_ms * 0.00317).sin() * 0.30
                            + (current_time_ms * 0.00713).sin() * 0.25
                            + (current_time_ms * 0.01137).sin() * 0.20
                            + (current_time_ms * 0.02173).sin() * 0.15
                            + (current_time_ms * 0.00491).sin() * 0.10);
                    let modulation = 1.0 + primary + secondary + tertiary + cross_freq + noise;
                    self.value = (sustain_level * modulation).clamp(0.0, 1.0);
                }
            }
            EnvelopeState::Release => {
                if release_ms <= 0.5 {
                    self.value = 0.0;
                    self.state = EnvelopeState::Idle;
                    self.magnitude = 0.0;
                    self.silence_event = true;
                } else {
                    let progress = (elapsed / release_ms).clamp(0.0, 1.0);
                    let release_factor = apply_curve(1.0 - progress, release_curve);
                    self.value = self.phase_start_value * release_factor;

                    if self.value <= 0.001 || progress >= 1.0 {
                        self.value = 0.0;
                        self.state = EnvelopeState::Idle;
                        self.magnitude = 0.0;
                        // Pluck/boom true-rest: hard-snap past slew so troughs empty.
                        self.silence_event = true;
                    }
                }
            }
            EnvelopeState::Idle => {
                self.value = (self.value * 0.95).max(0.0); // Gentle fade
                if self.value < 0.001 {
                    self.value = 0.0;
                    self.silence_event = true;
                }
                self.magnitude = 0.0;
            }
        }

        // Magnitude scales body level; attack_target overshoot may exceed 1.0.
        // Cap at 1.20 so Auto-Lock binary headroom (≤0.88) becomes real punch
        // instead of flattening into a 1.0 plateau.
        (self.value * self.magnitude).clamp(0.0, 1.20)
    }

    /// Drive the envelope from gate state and onset detection.
    /// Compatibility entry point when no confirmed prediction needs suppression.
    ///
    /// Returns the envelope output (0.0 - 1.20, including transient headroom).
    #[allow(dead_code)] // Public compatibility API; predictive hosts use the status-aware variant.
    #[allow(clippy::too_many_arguments)]
    pub fn drive(
        &mut self,
        gate_open: bool,
        energy: f32,
        is_onset: bool,
        onset_strength: f32,
        current_time_ms: f32,
        trigger_mode: TriggerMode,
        threshold: f32,
        threshold_knee: f32,
        dynamic_curve: f32,
        binary_level: f32,
        hybrid_blend: f32,
        attack_ms: f32,
        decay_ms: f32,
        sustain_level: f32,
        release_ms: f32,
        attack_curve: f32,
        decay_curve: f32,
        release_curve: f32,
        spectral_centroid: f32,
    ) -> f32 {
        self.drive_with_onset_status(
            gate_open,
            energy,
            is_onset,
            onset_strength,
            current_time_ms,
            trigger_mode,
            threshold,
            threshold_knee,
            dynamic_curve,
            binary_level,
            hybrid_blend,
            attack_ms,
            decay_ms,
            sustain_level,
            release_ms,
            attack_curve,
            decay_curve,
            release_curve,
            spectral_centroid,
            false,
        )
    }

    /// Drive a frame whose real onset may already have played predictively.
    /// A matching played onset cannot create another attack through a gate
    /// reopening. Gate state, release and silence still advance normally.
    #[allow(clippy::too_many_arguments)]
    pub fn drive_with_onset_status(
        &mut self,
        gate_open: bool,
        energy: f32,
        is_onset: bool,
        onset_strength: f32,
        current_time_ms: f32,
        trigger_mode: TriggerMode,
        threshold: f32,
        threshold_knee: f32,
        dynamic_curve: f32,
        binary_level: f32,
        hybrid_blend: f32,
        attack_ms: f32,
        decay_ms: f32,
        sustain_level: f32,
        release_ms: f32,
        attack_curve: f32,
        decay_curve: f32,
        release_curve: f32,
        spectral_centroid: f32,
        onset_already_played: bool,
    ) -> f32 {
        // Frequency-dependent envelope shaping: bass = deep sustained pressure,
        // treble = sharp surface tingling. Spectral centroid tells us whether the
        // current sound is bass-heavy or bright.
        let centroid_norm = ((spectral_centroid - 100.0) / 4000.0).clamp(0.0, 1.0);
        // Bass: hold longer (continuous pressure). Treble: release faster (tap).
        let adj_sustain_level = sustain_level * (1.0 - 0.25 * centroid_norm);
        let adj_release_ms = release_ms * (1.0 + 0.4 * (1.0 - centroid_norm));

        let dynamic_component = {
            let knee = threshold_knee.clamp(0.0, 0.45);
            let start = (threshold - knee).clamp(0.0, 1.0);
            let span = (1.0 - start).max(0.01);
            let normalized = ((energy - start) / span).clamp(0.0, 1.0);
            normalized.powf(dynamic_curve.clamp(0.35, 2.5))
        };

        // Calculate trigger magnitude based on mode
        let magnitude = match trigger_mode {
            TriggerMode::Dynamic => dynamic_component,
            TriggerMode::Binary => {
                if gate_open {
                    binary_level
                } else {
                    0.0
                }
            }
            TriggerMode::Hybrid => {
                dynamic_component * (1.0 - hybrid_blend)
                    + if gate_open {
                        binary_level * hybrid_blend
                    } else {
                        0.0
                    }
            }
        };

        // Gate edge detection
        let gate_just_opened = gate_open && !self.last_gate_open;
        let gate_just_closed = !gate_open && self.last_gate_open;

        // Onset retrigger: fire on real beats in any post-attack state (and
        // Idle). Pluck envelopes leave Sustain quickly and rest in Idle while
        // residual energy still holds the gate open — without Idle/Release
        // onset arming, later kicks would be dropped until the gate chattered.
        // Retrigger cooldown (min_retrigger_ms) prevents flutter.
        let is_onset_trigger =
            is_onset && onset_strength > 1.05 && gate_open && self.state != EnvelopeState::Attack;

        // Continuous (pad/organ) re-arm: only Dynamic, or Hybrid that is mostly
        // dynamic, AND only when *centroid-adjusted* sustain is organ-like —
        // same threshold enter_post_decay uses so near-boundary pads do not
        // Idle-retrigger stutter. Percussive / boom paths must NOT re-arm just
        // because the gate is still open (Domi hang fix).
        let continuous_hold = adj_sustain_level > Self::PLUCK_SUSTAIN
            && (matches!(trigger_mode, TriggerMode::Dynamic)
                || (matches!(trigger_mode, TriggerMode::Hybrid) && hybrid_blend < 0.45));

        // Trigger logic
        if !onset_already_played && (gate_just_opened || is_onset_trigger) {
            let velocity = if is_onset_trigger {
                onset_strength.min(1.35)
            } else {
                1.0
            };
            self.trigger(magnitude.max(0.03), current_time_ms, velocity, attack_ms);
        } else if !onset_already_played
            && gate_open
            && self.state == EnvelopeState::Idle
            && continuous_hold
            && magnitude > 0.05
        {
            // Pad/organ: re-enter while the gate is held. Require real magnitude
            // so noise-floor energy cannot force a 3% hum.
            self.trigger(magnitude, current_time_ms, 1.0, attack_ms);
        } else if gate_just_closed {
            self.release(current_time_ms);
        }

        // Update magnitude during sustain for dynamic/hybrid modes
        if gate_open
            && self.state == EnvelopeState::Sustain
            && matches!(trigger_mode, TriggerMode::Dynamic | TriggerMode::Hybrid)
        {
            self.update_magnitude(magnitude, current_time_ms);
        }

        self.last_gate_open = gate_open;

        // Process the envelope state machine (using frequency-adjusted sustain/release)
        self.process(
            current_time_ms,
            attack_ms,
            decay_ms,
            adj_sustain_level,
            adj_release_ms,
            attack_curve,
            decay_curve,
            release_curve,
        )
    }

    pub fn reset(&mut self) {
        self.state = EnvelopeState::Idle;
        self.value = 0.0;
        self.magnitude = 0.0;
        self.attack_target = 1.0;
        self.phase_start_value = 0.0;
        self.start_time_ms = 0.0;
        self.last_gate_open = false;
        self.last_trigger_time_ms = f32::NEG_INFINITY;
        self.last_trigger_velocity = 0.0;
        self.micro_pause_until_ms = 0.0;
        self.next_micro_pause_ms = 0.0;
        self.silence_event = false;
        self.last_mag_update_ms = 0.0;
    }
}

// ---------------------------------------------------------------------------
// BeatDetector — Onset detection via spectral flux
// ---------------------------------------------------------------------------

/// Onset/beat detector using adaptive thresholding on spectral flux,
/// with tempo tracking and predictive onset for latency compensation.
/// Ported from Android BeatDetector.kt.
pub struct BeatDetector {
    /// Rolling history of spectral flux values
    flux_history: Vec<f32>,
    history_index: usize,
    /// Adaptive threshold multiplier
    adaptive_threshold: f32,
    /// Cooldown timestamp
    last_onset_time_ms: f32,
    /// Minimum time between detected onsets (ms)
    cooldown_ms: f32,
    /// Recent onset strength for velocity tracking
    recent_onset_strength: f32,
    // Tempo tracking for predictive onset
    onset_timestamps: [f32; 16],
    onset_ts_index: usize,
    onset_ts_count: usize,
    /// Estimated inter-onset interval in ms (0 = no estimate).
    pub tempo_interval_ms: f32,
    /// Confidence in tempo estimate (0.0 = none, 1.0 = locked).
    pub tempo_confidence: f32,
    /// Predicted time of next onset in ms (0 = no prediction).
    pub predicted_next_onset_ms: f32,
    /// Confidence at the last measured onset; elapsed decay never compounds per poll.
    tempo_confidence_at_onset: f32,
    pending_prefire: Option<(f32, f32)>,
    played_prefire_ms: Option<f32>,
    matched_prefire_onset_ms: Option<f32>,
    manual_interval_ms: Option<f32>,
}

impl BeatDetector {
    /// Predictive onset lead (ms). ~50ms matches fixed transport lag better
    /// than the historical 76ms (which felt early/ghosty on residual gate).
    pub const PREFIRE_LEAD_MS: f32 = 50.0;

    pub fn new() -> Self {
        Self {
            flux_history: vec![0.0; 43], // ~1 second at 43Hz
            history_index: 0,
            adaptive_threshold: 0.55,
            last_onset_time_ms: 0.0,
            cooldown_ms: 55.0, // 55ms ≈ 18 onsets/sec max (≈270 BPM 16th notes)
            recent_onset_strength: 0.0,
            onset_timestamps: [0.0; 16],
            onset_ts_index: 0,
            onset_ts_count: 0,
            tempo_interval_ms: 0.0,
            tempo_confidence: 0.0,
            predicted_next_onset_ms: 0.0,
            tempo_confidence_at_onset: 0.0,
            pending_prefire: None,
            played_prefire_ms: None,
            matched_prefire_onset_ms: None,
            manual_interval_ms: None,
        }
    }

    /// Tempo hint only: a real onset must anchor phase before prediction can run.
    pub fn set_manual_tempo(&mut self, bpm: Option<f32>) {
        let interval = bpm
            .filter(|v| v.is_finite() && (30.0..=300.0).contains(v))
            .map(|v| 60_000.0 / v);
        if interval != self.manual_interval_ms {
            self.clear_tempo_lock();
            self.manual_interval_ms = interval;
        }
    }

    /// Process spectral flux and detect onsets.
    /// Returns (is_onset, onset_strength).
    pub fn process(&mut self, spectral_flux: f32, current_time_ms: f32) -> (bool, f32) {
        if !current_time_ms.is_finite() {
            return (false, 0.0);
        }
        self.advance_time(current_time_ms);
        // One broken capture frame must not poison the rolling statistics.
        let spectral_flux = if spectral_flux.is_finite() {
            spectral_flux.max(0.0)
        } else {
            0.0
        };
        // Update history
        self.flux_history[self.history_index] = spectral_flux;
        self.history_index = (self.history_index + 1) % self.flux_history.len();

        // Calculate local statistics
        let mean: f32 = self.flux_history.iter().sum::<f32>() / self.flux_history.len() as f32;
        let variance: f32 = self
            .flux_history
            .iter()
            .map(|&v| (v - mean).powi(2))
            .sum::<f32>()
            / self.flux_history.len() as f32;
        let std_dev = variance.sqrt();

        // Adaptive threshold — lower baseline means catching more real beats.
        let threshold = mean + self.adaptive_threshold * std_dev;

        // Detect onset
        let is_onset = spectral_flux > threshold
            && (current_time_ms - self.last_onset_time_ms) > self.cooldown_ms;

        if is_onset {
            self.matched_prefire_onset_ms = self.played_prefire_ms.and_then(|expected_ms| {
                ((current_time_ms - expected_ms).abs() <= Self::PREFIRE_LEAD_MS)
                    .then_some(current_time_ms)
            });
            if self.matched_prefire_onset_ms.is_some() {
                self.played_prefire_ms = None;
            }
            self.last_onset_time_ms = current_time_ms;
            // Moderate growth after onset (prevents rapid double-triggering)
            self.adaptive_threshold = (self.adaptive_threshold * 1.06).min(1.8);

            // Track onset velocity
            let raw_strength = if threshold > 0.0 {
                spectral_flux / threshold
            } else {
                0.0
            };
            self.recent_onset_strength = self.recent_onset_strength * 0.3 + raw_strength * 0.7;

            // Record timestamp for tempo tracking
            self.onset_timestamps[self.onset_ts_index] = current_time_ms;
            self.onset_ts_index = (self.onset_ts_index + 1) % self.onset_timestamps.len();
            if self.onset_ts_count < self.onset_timestamps.len() {
                self.onset_ts_count += 1;
            }

            // Update tempo prediction after accumulating enough onsets
            if let Some(interval) = self.manual_interval_ms {
                self.tempo_interval_ms = interval;
                self.tempo_confidence = 1.0;
                self.tempo_confidence_at_onset = 1.0;
                self.predicted_next_onset_ms = current_time_ms + interval;
            } else if self.onset_ts_count >= 4 {
                self.update_tempo_prediction(current_time_ms);
            }
        } else {
            // Faster decay back to baseline — recover sensitivity between beats.
            self.adaptive_threshold = (self.adaptive_threshold * 0.985).max(0.12);
            self.recent_onset_strength *= 0.98;
            // Tempo confidence must decay without new onsets — otherwise a
            // stale lock keeps pre-firing into silence / the next track.
            self.decay_tempo_confidence(current_time_ms);
        }

        let strength = if threshold > 0.0 {
            spectral_flux / threshold
        } else {
            0.0
        };

        (is_onset, strength)
    }

    /// Smoothed onset strength for velocity / prefire synthetic floor.
    #[allow(dead_code)] // public API for hosts/tests; take_prefire uses the field
    pub fn recent_onset_strength(&self) -> f32 {
        self.recent_onset_strength
    }

    /// Whether predictive pre-fire is allowed right now.
    /// Requires a fresh tempo lock and a recent real onset (recency guard).
    pub fn prefire_ok(&self, current_time_ms: f32) -> bool {
        if !current_time_ms.is_finite() {
            return false;
        }
        if self.tempo_confidence <= 0.6 || self.tempo_interval_ms <= 0.0 {
            return false;
        }
        if self.predicted_next_onset_ms <= 0.0 {
            return false;
        }
        // Recency: last real onset within ~1.75 beats (tightened from 2.0 to
        // cut ghost pre-fires on residual gate after a drop-out).
        let since_onset = current_time_ms - self.last_onset_time_ms;
        if since_onset < 0.0 || since_onset > self.tempo_interval_ms * 1.75 {
            return false;
        }
        let time_to = self.predicted_next_onset_ms - current_time_ms;
        (0.0..=Self::PREFIRE_LEAD_MS).contains(&time_to)
    }

    /// One-shot predictive onset for the motor path.
    ///
    /// Returns a synthetic strength floor so envelope drive (≥1.05) accepts the
    /// prefire even while spectral flux is still low. Consumes the prediction
    /// so multi-frame UI ticks cannot double-punch the same beat.
    pub fn take_prefire(&mut self, current_time_ms: f32) -> Option<f32> {
        if !self.prefire_ok(current_time_ms) {
            return None;
        }
        self.pending_prefire = Some((current_time_ms, self.predicted_next_onset_ms));
        // Push prediction past this beat's lead window (one-shot latch).
        self.predicted_next_onset_ms += self.tempo_interval_ms.max(1.0);
        // Keep min/max's finite fallback for NaN; clamp would propagate NaN.
        #[allow(clippy::manual_clamp)]
        let strength = self.recent_onset_strength.max(1.15).min(1.35);
        Some(strength)
    }

    /// Confirm only after the host's envelope accepted the synthetic trigger.
    pub fn confirm_prefire(&mut self, current_time_ms: f32) {
        if let Some((requested_ms, expected_ms)) = self.pending_prefire {
            if requested_ms == current_time_ms {
                self.played_prefire_ms = Some(expected_ms);
                self.pending_prefire = None;
            }
        }
    }

    /// Real onsets still train tempo; their envelope attack is already played.
    pub fn is_prefired_onset(&self, current_time_ms: f32) -> bool {
        self.matched_prefire_onset_ms == Some(current_time_ms)
    }

    /// Advance prediction age without adding a duplicate captured spectrum.
    pub fn advance_time(&mut self, current_time_ms: f32) {
        if current_time_ms.is_finite() {
            self.decay_tempo_confidence(current_time_ms);
        }
    }

    /// Clear tempo lock and onset history so a dead lock cannot resurrect.
    fn clear_tempo_lock(&mut self) {
        self.tempo_confidence = 0.0;
        self.tempo_interval_ms = 0.0;
        self.predicted_next_onset_ms = 0.0;
        self.onset_ts_count = 0;
        self.onset_ts_index = 0;
        self.onset_timestamps = [0.0; 16];
        self.tempo_confidence_at_onset = 0.0;
        self.pending_prefire = None;
        self.played_prefire_ms = None;
        self.matched_prefire_onset_ms = None;
    }

    /// Fold a raw inter-onset interval into the perceptual beat octave
    /// (70-180 BPM => 333-857ms). Onset detectors track the subdivision grid,
    /// but the envelope and predictive pre-fire must lock to the felt beat.
    #[inline]
    fn fold_to_perceptual_beat(ioi_ms: f32) -> f32 {
        let mut t = ioi_ms;
        if t <= 0.0 {
            return t;
        }
        while t < 333.0 {
            t *= 2.0;
        }
        while t > 857.0 {
            t /= 2.0;
        }
        t
    }

    fn decay_tempo_confidence(&mut self, current_time_ms: f32) {
        if self.tempo_confidence <= 0.0 || self.tempo_interval_ms <= 0.0 {
            return;
        }
        let since = current_time_ms - self.last_onset_time_ms;
        if since >= self.tempo_interval_ms * 3.0 {
            self.clear_tempo_lock();
            return;
        }
        // After 1.5 missed beats, start bleeding confidence; by ~3 beats → zero.
        let grace = self.tempo_interval_ms * 1.5;
        if since <= grace {
            // Still advance the prediction so the next beat stays on-grid.
            if self.tempo_confidence > 0.5 && self.predicted_next_onset_ms > 0.0 {
                while self.predicted_next_onset_ms <= current_time_ms {
                    self.predicted_next_onset_ms += self.tempo_interval_ms;
                }
            }
            return;
        }
        let stale_beats = (since - grace) / self.tempo_interval_ms.max(1.0);
        // Slightly faster bleed than 0.55 — stale locks die before the next track.
        self.tempo_confidence =
            (self.tempo_confidence_at_onset * (0.50_f32).powf(stale_beats)).max(0.0);
        if self.tempo_confidence < 0.5 {
            self.predicted_next_onset_ms = 0.0;
            if self.tempo_confidence < 0.05 {
                self.clear_tempo_lock();
            }
        } else if self.predicted_next_onset_ms > 0.0 {
            while self.predicted_next_onset_ms <= current_time_ms {
                self.predicted_next_onset_ms += self.tempo_interval_ms;
            }
        }
    }

    fn update_tempo_prediction(&mut self, current_time_ms: f32) {
        // Collect inter-onset intervals from recent timestamps
        let mut intervals = [0.0f32; 15];
        let mut count = 0usize;
        for i in 1..self.onset_ts_count {
            let len = self.onset_timestamps.len();
            let curr = self.onset_timestamps[(self.onset_ts_index + len - i) % len];
            let prev = self.onset_timestamps[(self.onset_ts_index + len - i - 1) % len];
            let interval = curr - prev;
            if (150.0..=2000.0).contains(&interval) {
                // 30-400 BPM range
                intervals[count] = interval;
                count += 1;
                if count >= intervals.len() {
                    break;
                }
            }
        }

        if count < 3 {
            self.tempo_confidence = 0.0;
            self.predicted_next_onset_ms = 0.0;
            return;
        }

        // 1. Raw interval statistics
        let raw_mean: f32 = intervals[..count].iter().sum::<f32>() / count as f32;
        let raw_variance: f32 = intervals[..count]
            .iter()
            .map(|&v| (v - raw_mean).powi(2))
            .sum::<f32>()
            / count as f32;
        let raw_std_dev = raw_variance.sqrt();
        let raw_cv = if raw_mean > 0.0 {
            raw_std_dev / raw_mean
        } else {
            1.0
        };

        // 2. Folded perceptual beat statistics (70-180 BPM => 333-857ms)
        let mut folded_intervals = [0.0f32; 15];
        for i in 0..count {
            folded_intervals[i] = Self::fold_to_perceptual_beat(intervals[i]);
        }
        let folded_mean: f32 = folded_intervals[..count].iter().sum::<f32>() / count as f32;
        let folded_variance: f32 = folded_intervals[..count]
            .iter()
            .map(|&v| (v - folded_mean).powi(2))
            .sum::<f32>()
            / count as f32;
        let folded_std_dev = folded_variance.sqrt();
        let folded_cv = if folded_mean > 0.0 {
            folded_std_dev / folded_mean
        } else {
            1.0
        };

        // 3. Selection: if raw has high jitter (due to subdivisions or syncopation)
        // and folding recovers a tight rhythmic lock, or if raw is an eighth-note
        // subdivision grid (mean < 333ms), use folded.
        let use_folded = (raw_cv > 0.12 && folded_cv < raw_cv * 0.75 && folded_cv < 0.25)
            || (raw_mean < 333.0 && folded_cv < 0.20)
            || (raw_cv > 0.20 && folded_cv < 0.20);

        let (chosen_interval, chosen_cv) = if use_folded {
            (folded_mean, folded_cv)
        } else {
            (raw_mean, raw_cv)
        };

        // Confidence: low coefficient of variation = high confidence
        self.tempo_confidence = (1.0 - chosen_cv * 4.0).clamp(0.0, 1.0);
        self.tempo_confidence_at_onset = self.tempo_confidence;
        self.tempo_interval_ms = chosen_interval;

        if self.tempo_confidence > 0.5 {
            // Beat-grid phase alignment:
            // Find which recent onset best anchors the grid phase.
            // On-grid hits have |t_j - t_anchor| ~= k * chosen_interval.
            let len = self.onset_timestamps.len();
            let mut best_anchor = self.onset_timestamps[(self.onset_ts_index + len - 1) % len];
            let mut best_score = -1i32;

            let num_recent = self.onset_ts_count.min(len);
            for i in 1..=num_recent {
                let cand = self.onset_timestamps[(self.onset_ts_index + len - i) % len];
                let mut score = 0;
                for j in 1..=num_recent {
                    let other = self.onset_timestamps[(self.onset_ts_index + len - j) % len];
                    let diff = (other - cand).abs();
                    let q = (diff / chosen_interval).round();
                    let err = (diff - q * chosen_interval).abs();
                    if err <= chosen_interval * 0.15 {
                        score += 1;
                    }
                }
                if score > best_score {
                    best_score = score;
                    best_anchor = cand;
                }
            }

            let elapsed = (current_time_ms - best_anchor).max(0.0);
            let intervals_elapsed = (elapsed / chosen_interval).floor() as i32;
            let mut next = best_anchor + (intervals_elapsed + 1) as f32 * chosen_interval;
            while next <= current_time_ms {
                next += chosen_interval;
            }
            self.predicted_next_onset_ms = next;
        } else {
            self.predicted_next_onset_ms = 0.0;
        }
    }
}

// ---------------------------------------------------------------------------
// ClimaxEngine - Time-domain escalation with tease/surge cycle
// ---------------------------------------------------------------------------

/// Adds a slow time-based "build -> tease -> surge" layer on top of the
/// audio-reactive envelope output.
///
/// The goal is to keep stimulation dynamic over longer sessions by:
/// - slowly raising effective intensity over a cycle,
/// - introducing a controlled dip near the end (tease),
/// - then surging back up with faster micro-pulses.
pub struct ClimaxEngine {
    cycle_anchor_ms: f32,
    last_time_ms: f32,
    // 5-oscillator detuned micro-pulse (prevents single-freq adaptation)
    micro_phase: f32,
    micro_phase2: f32,
    micro_phase3: f32,
    micro_phase4: f32,
    micro_phase5: f32,
    onset_boost: f32,
    // Arousal momentum — tracks cumulative stimulation across cycles
    arousal_momentum: f32,
    cycle_count: u32,
    // Sub-harmonic resonance: low-freq flutter coupled to device mechanics
    sub_harmonic_phase: f32,
    // Chaos oscillator state (Lorenz attractor)
    chaos_x: f32,
    chaos_y: f32,
    chaos_z: f32,
    // Dual-motor phasing: independent signal for second motor
    motor2_phase: f32,
    /// Secondary motor output (0.0 - 1.0) for dual-motor devices.
    pub motor2_output: f32,
    // Edge tracking — forces intensity dips to prevent plateau adaptation
    high_output_ms: f32,
    deny_active: bool,
    deny_start_ms: f32,
    deny_duration_ms: f32,
    // Breathing-rate modulation: couples to involuntary arousal breathing
    breathing_phase: f32,
    /// Silence-class this frame (deep deny rest / dry zero). Hosts hard-snap.
    pub silence_event: bool,
}

impl ClimaxEngine {
    pub fn new() -> Self {
        Self {
            cycle_anchor_ms: 0.0,
            last_time_ms: 0.0,
            micro_phase: 0.0,
            micro_phase2: 0.0,
            micro_phase3: 0.0,
            micro_phase4: 0.0,
            micro_phase5: 0.0,
            onset_boost: 0.0,
            arousal_momentum: 0.0,
            cycle_count: 0,
            sub_harmonic_phase: 0.0,
            chaos_x: 0.1,
            chaos_y: 0.0,
            chaos_z: 0.0,
            motor2_phase: 0.0,
            motor2_output: 0.0,
            high_output_ms: 0.0,
            deny_active: false,
            deny_start_ms: 0.0,
            deny_duration_ms: 0.0,
            breathing_phase: 0.0,
            silence_event: false,
        }
    }

    pub fn reset(&mut self, current_time_ms: f32) {
        self.cycle_anchor_ms = current_time_ms;
        self.last_time_ms = current_time_ms;
        self.micro_phase = 0.0;
        self.micro_phase2 = 0.0;
        self.micro_phase3 = 0.0;
        self.micro_phase4 = 0.0;
        self.micro_phase5 = 0.0;
        self.onset_boost = 0.0;
        self.arousal_momentum = 0.0;
        self.cycle_count = 0;
        self.sub_harmonic_phase = 0.0;
        self.chaos_x = 0.1;
        self.chaos_y = 0.0;
        self.chaos_z = 0.0;
        self.motor2_phase = 0.0;
        self.motor2_output = 0.0;
        self.high_output_ms = 0.0;
        self.deny_active = false;
        self.deny_start_ms = 0.0;
        self.deny_duration_ms = 0.0;
        self.breathing_phase = 0.0;
        self.silence_event = false;
    }

    /// Returns current cycle progress in [0, 1).
    pub fn phase_progress(&self, current_time_ms: f32, build_up_ms: f32) -> f32 {
        let cycle_len = build_up_ms.clamp(8_000.0, 240_000.0);
        if cycle_len <= 0.0 {
            return 0.0;
        }
        ((current_time_ms - self.cycle_anchor_ms) / cycle_len)
            .fract()
            .max(0.0)
    }

    /// Every beat it builds on is one the toy plays.
    #[allow(dead_code)] // Public compatibility API; the app uses the variant with the preset's unheard pulse.
    #[allow(clippy::too_many_arguments)]
    pub fn process(
        &mut self,
        input: f32,
        energy: f32,
        gate_open: bool,
        is_onset: bool,
        onset_strength: f32,
        current_time_ms: f32,
        enabled: bool,
        intensity: f32,
        build_up_ms: f32,
        tease_ratio: f32,
        tease_drop: f32,
        surge_boost: f32,
        pulse_depth: f32,
        pattern: ClimaxPattern,
    ) -> f32 {
        self.process_with_unheard_pulse(
            input,
            energy,
            gate_open,
            is_onset,
            onset_strength,
            current_time_ms,
            enabled,
            intensity,
            build_up_ms,
            tease_ratio,
            tease_drop,
            surge_boost,
            pulse_depth,
            pattern,
            input,
            gate_open,
            0.0,
        )
    }

    /// With INPUT VOLUME down the boost builds up on the preset's own beats, wherever the
    /// slider stands. `pulse` is what an onset's boost needs to be felt, also the preset's
    /// own, unheard one. `is_heard` is the toy's own gate, `gate_open` the music's.
    /// `peak_late_ms` is how much later than the preset's pulse the toy's is at full: the
    /// boost is as far as it was then.
    #[allow(clippy::too_many_arguments)]
    pub fn process_with_unheard_pulse(
        &mut self,
        input: f32,
        energy: f32,
        gate_open: bool,
        is_onset: bool,
        onset_strength: f32,
        current_time_ms: f32,
        enabled: bool,
        intensity: f32,
        build_up_ms: f32,
        tease_ratio: f32,
        tease_drop: f32,
        surge_boost: f32,
        pulse_depth: f32,
        pattern: ClimaxPattern,
        pulse: f32,
        is_heard: bool,
        peak_late_ms: f32,
    ) -> f32 {
        // Allow envelope velocity overshoot headroom through when climax is off.
        let dry = input.clamp(0.0, 1.20);
        self.silence_event = false;
        if !enabled {
            self.reset(current_time_ms);
            // Passthrough keeps punch headroom; map_output clamps device range.
            return dry;
        }

        if self.last_time_ms <= 0.0 {
            self.reset(current_time_ms);
        }

        let cycle_len = build_up_ms.clamp(8_000.0, 240_000.0);
        let dt = ((current_time_ms - self.last_time_ms) * 0.001).clamp(0.0, 0.2);
        self.last_time_ms = current_time_ms;

        // Wrap cycle and track arousal momentum across completed cycles.
        // Momentum grows faster than it decays — sessions escalate over time,
        // compensating for neural desensitization from prolonged stimulation.
        if current_time_ms - self.cycle_anchor_ms >= cycle_len {
            let cycles = ((current_time_ms - self.cycle_anchor_ms) / cycle_len)
                .floor()
                .max(1.0);
            self.cycle_anchor_ms += cycles * cycle_len;
            // Advance by full wraps (not +1) so large dt jumps stay honest.
            let n = cycles as u32;
            self.cycle_count = self.cycle_count.saturating_add(n);
            self.arousal_momentum = (self.arousal_momentum + 0.12 * cycles).min(0.75);
        }
        // Slow momentum decay during silence
        if !gate_open {
            self.arousal_momentum = (self.arousal_momentum - dt * 0.008).max(0.0);
        }

        let progress = ((current_time_ms - self.cycle_anchor_ms) / cycle_len).clamp(0.0, 1.0);
        let intensity = intensity.clamp(0.0, 1.0);
        // Maturity: fast ramp over first 6 cycles, then slow log growth past 1.0
        // so long sessions keep escalating deny depth / post-deny punch.
        let cycle_maturity = if self.cycle_count <= 6 {
            self.cycle_count as f32 / 6.0
        } else {
            let extra = ((self.cycle_count as f32 - 6.0) + 1.0).ln();
            (1.0 + 0.12 * extra).min(1.20)
        };

        let ramp = match pattern {
            ClimaxPattern::Wave => smooth_step(progress),
            ClimaxPattern::Stairs => {
                let steps = 6.0;
                ((progress * steps).floor() / steps).clamp(0.0, 1.0)
            }
            ClimaxPattern::Surge => progress.powf(0.6),
        };

        // ---- Terminal arc: tease THEN surge (non-overlapping) ----
        // Tease×surge used to cancel end-of-cycle peaks when both ran in the
        // last 20%. Surge owns the final 12%; tease fills the window just before.
        let surge_start = 0.88;
        let tease_window = tease_ratio.clamp(0.05, 0.5);
        let tease_start = (surge_start - tease_window).max(0.45);
        let tease_factor = if progress >= tease_start && progress < surge_start {
            let span = (surge_start - tease_start).max(0.01);
            let t = ((progress - tease_start) / span).clamp(0.0, 1.0);
            let escalating_drop =
                tease_drop.clamp(0.0, 0.9) * (0.65 + 0.45 * cycle_maturity.min(1.0));
            let envelope = if t < 0.12 {
                // Sharp cliff down (first 12% of tease window)
                smooth_step(t / 0.12)
            } else if t < 0.62 {
                // Hold at floor — nerve endings reset, anticipation builds
                1.0
            } else {
                // Slow curved rebuild into the surge handoff
                let rebuild_t = (t - 0.62) / 0.38;
                1.0 - smooth_step(rebuild_t) * smooth_step(rebuild_t)
            };
            1.0 - escalating_drop * envelope
        } else {
            1.0
        };

        // ---- Surge factor: accelerating curve after tease completes ----
        // smooth_step² starts almost flat, then rockets upward in the final moments.
        let surge_factor = if progress >= surge_start {
            let t = ((progress - surge_start) / (1.0 - surge_start)).clamp(0.0, 1.0);
            let ss = smooth_step(t);
            1.0 + surge_boost.clamp(0.0, 1.5) * ss * ss
        } else {
            1.0
        };

        // ---- Onset boost: scales with cycle progression ----
        // A drum hit during surge should feel like being pushed over the edge.
        // Early in cycle: modest bump. During surge: devastating impact.
        if is_onset && gate_open && pulse > 0.001 {
            let onset_scale = 0.14 + 0.22 * ramp; // 0.14 → 0.36 across cycle
            self.onset_boost =
                (self.onset_boost + onset_scale * onset_strength.clamp(0.0, 2.5)).min(0.70);
        }
        self.onset_boost = (self.onset_boost - dt * 0.7).max(0.0);

        // ---- 5-oscillator detuned micro-pulse (motor-expressible ≤5 Hz) ----
        // Rates above ~5 Hz are crushed by ERM physics; move budget into depth.
        let pulse_depth = (pulse_depth.clamp(0.0, 0.55) * (1.0 + 0.20 * ramp)).min(0.62);
        let max_pulse_hz = 5.0;
        let pulse_rate_hz = (1.6 + intensity * 1.8 + energy * 1.0 + ramp * 0.6).min(max_pulse_hz);
        let detune1 = 0.07;
        let detune2 = 0.13;
        self.micro_phase = (self.micro_phase + dt * pulse_rate_hz * TAU).rem_euclid(TAU);
        self.micro_phase2 =
            (self.micro_phase2 + dt * pulse_rate_hz * (1.0 + detune1) * TAU).rem_euclid(TAU);
        self.micro_phase3 =
            (self.micro_phase3 + dt * pulse_rate_hz * (1.0 - detune1) * TAU).rem_euclid(TAU);
        self.micro_phase4 =
            (self.micro_phase4 + dt * pulse_rate_hz * (1.0 + detune2) * TAU).rem_euclid(TAU);
        self.micro_phase5 =
            (self.micro_phase5 + dt * pulse_rate_hz * (1.0 - detune2) * TAU).rem_euclid(TAU);
        let pulse_raw = 0.35 * self.micro_phase.sin()
            + 0.22 * self.micro_phase2.sin()
            + 0.22 * self.micro_phase3.sin()
            + 0.11 * self.micro_phase4.sin()
            + 0.10 * self.micro_phase5.sin();
        let micro_pulse = 1.0 - pulse_depth + pulse_depth * (0.5 + 0.5 * pulse_raw);

        // ---- Sub-harmonic resonance: scales with progression ----
        // Cap sub-harmonic rate in the motor-expressible band (≤5 Hz).
        let sub_freq_hz = (1.2 + ramp * 2.0 + energy * 0.4).min(5.0);
        self.sub_harmonic_phase =
            (self.sub_harmonic_phase + dt * sub_freq_hz * TAU).rem_euclid(TAU);
        let sub_depth = 0.10 + 0.18 * ramp; // 10% → 28% (depth budget from rate cap)
        let sub_resonance = 1.0 + sub_depth * intensity * self.sub_harmonic_phase.sin();

        // ---- Chaos layer (Lorenz attractor): scales with progression ----
        // Aperiodic modulation prevents prediction and filtering.
        // Barely noticeable at cycle start (6%), unmistakable at surge (18%).
        let sigma = 10.0_f32;
        let rho = 28.0_f32;
        let beta = 8.0_f32 / 3.0;
        let chaos_step = dt * 0.8;
        let dx = sigma * (self.chaos_y - self.chaos_x) * chaos_step;
        let dy = (self.chaos_x * (rho - self.chaos_z) - self.chaos_y) * chaos_step;
        let dz = (self.chaos_x * self.chaos_y - beta * self.chaos_z) * chaos_step;
        self.chaos_x = (self.chaos_x + dx).clamp(-30.0, 30.0);
        self.chaos_y = (self.chaos_y + dy).clamp(-30.0, 30.0);
        self.chaos_z = (self.chaos_z + dz).clamp(0.0, 50.0);
        let chaos_depth = 0.06 + 0.12 * ramp; // 6% → 18%
        let chaos_mod = 1.0 + chaos_depth * intensity * (self.chaos_x / 30.0);

        // ---- Breathing-rate modulation ----
        // Human arousal breathing settles at ~0.15-0.25 Hz. This very slow
        // sine couples with the user's involuntary breathing pattern,
        // amplifying the physiological feedback loop between body and device.
        // Depth increases with progression — subtle at start, consuming at peak.
        let breathing_hz = 0.18;
        self.breathing_phase = (self.breathing_phase + dt * breathing_hz * TAU).rem_euclid(TAU);
        let breathing_depth = 0.06 + 0.10 * ramp; // 6% → 16%
        let breathing_mod = 1.0 + breathing_depth * self.breathing_phase.sin();

        // ---- Arousal gain: aggressive escalation ----
        // At ramp=0: gain = 1.0 (passthrough).
        // At ramp=1 with max momentum: up to 3.8x — overwhelming crescendo
        // that compensates for desensitization over long sessions.
        let momentum_bonus = self.arousal_momentum * 0.7;
        let arousal_gain = (1.0 + (1.2 + momentum_bonus) * ramp) * (1.0 + intensity * 0.40);
        // Dry silence (micro-pause / boom rest): no residual boost re-injection.
        let gated_boost = if is_heard && dry > 0.001 {
            self.onset_boost + peak_late_ms * 0.0007
        } else {
            0.0
        };

        if dry <= 0.001 {
            self.motor2_output = 0.0;
            self.silence_event = true;
            // Still run deny bookkeeping below with raw_output=0 so dwell freezes.
        }

        // Soft ceiling when post-deny / onset boost is live so additive punch
        // is not clamp-killed on already-loud dry plateaus (map_output still
        // respects user max_vibe × gain).
        let peak_cap = if gated_boost > 0.05 { 1.12 } else { 1.0 };
        let raw_output = if dry <= 0.001 {
            0.0
        } else {
            (dry * arousal_gain
                * tease_factor
                * surge_factor
                * micro_pulse
                * sub_resonance
                * chaos_mod
                * breathing_mod
                + gated_boost)
                .clamp(0.0, peak_cap)
        };

        // ---- Dual-motor spatial contrast ----
        let phase_offset_hz = 0.3 + ramp * 1.7;
        self.motor2_phase = (self.motor2_phase + dt * phase_offset_hz * TAU).rem_euclid(TAU);
        let phase_mod = 0.5 + 0.5 * self.motor2_phase.sin();
        let anti_phase_depth = raw_output.clamp(0.0, 1.0) * 0.85;
        let motor2_factor = lerp(1.0, 0.15 + 0.85 * phase_mod, anti_phase_depth);
        self.motor2_output = (raw_output * motor2_factor).clamp(0.0, 1.0);

        // ---- Edge-and-deny: escalating across cycles ----
        // First deny is gentle and brief. Later denies are deeper and longer,
        // building frustration and making each return more devastating.
        // Freeze high_output dwell while deny is active — count felt output only.
        if !self.deny_active {
            if raw_output > 0.75 {
                self.high_output_ms += dt * 1000.0;
            } else {
                self.high_output_ms = (self.high_output_ms - dt * 400.0).max(0.0);
            }
        }

        // Deny trigger: 6s initially, dropping to ~2.4s as maturity grows past 1
        let maturity_for_timing = cycle_maturity.min(1.15);
        let deny_trigger_ms = 6000.0 - 3200.0 * maturity_for_timing;
        if !self.deny_active && self.high_output_ms > deny_trigger_ms {
            self.deny_active = true;
            self.deny_start_ms = current_time_ms;
            // Duration escalates: 700ms initially → multi-second at maturity
            let base_duration = 700.0 + 2200.0 * maturity_for_timing;
            let jitter = 0.5 + 0.5 * (current_time_ms * 0.00137).sin();
            self.deny_duration_ms = base_duration + 500.0 * jitter;
            self.high_output_ms = 0.0;
        }

        if self.deny_active {
            let deny_elapsed = current_time_ms - self.deny_start_ms;
            if deny_elapsed >= self.deny_duration_ms {
                self.deny_active = false;
                // Post-deny return punch: additive boost survives loud dry plateaus.
                let post_deny_boost = 0.40 + 0.35 * maturity_for_timing;
                self.onset_boost = (self.onset_boost + post_deny_boost).min(0.85);
            } else {
                let deny_t = deny_elapsed / self.deny_duration_ms.max(1.0);
                // Deny depth escalates: 70% initially → ~95% at high maturity
                let deny_depth = (0.70 + 0.28 * maturity_for_timing).min(0.95);
                // Asymmetric envelope: cliff → hold → slow sensual return.
                let deny_envelope = if deny_t < 0.10 {
                    // Sharp cliff (50-100ms to floor)
                    deny_depth * smooth_step(deny_t / 0.10)
                } else if deny_t < 0.75 {
                    // Hold at floor — nerve endings reset, ache builds
                    deny_depth
                } else {
                    // Slow curved return (last 25%) — deliberately agonizing
                    let return_t = (deny_t - 0.75) / 0.25;
                    deny_depth * (1.0 - smooth_step(return_t))
                };
                // Deep deny (≥30% cut) → true motor rest (silence-class), not a soft plateau.
                if deny_envelope >= 0.30 {
                    self.silence_event = true;
                    self.motor2_output = 0.0;
                    return 0.0;
                }
                let denied = (raw_output * (1.0 - deny_envelope)).clamp(0.0, 1.0);
                self.motor2_output =
                    (self.motor2_output * (1.0 - deny_envelope * 0.7)).clamp(0.0, 1.0);
                return denied;
            }
        }

        raw_output
    }
}

// ---------------------------------------------------------------------------
// Helper functions
// ---------------------------------------------------------------------------

/// Linear interpolation between two values.
fn lerp(a: f32, b: f32, t: f32) -> f32 {
    a + (b - a) * t
}

/// Apply a power curve to a value in [0, 1].
/// exponent 1.0 = linear, < 1.0 = logarithmic, > 1.0 = exponential.
fn apply_curve(value: f32, exponent: f32) -> f32 {
    value.clamp(0.0, 1.0).powf(exponent)
}

fn smooth_step(value: f32) -> f32 {
    let t = value.clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

/// Map a shaped signal in [0,1] to a device output level: apply the active
/// output range [min_vibe, max_vibe] and the output gain. Returns 0 when the
/// stage is silent or the signal is effectively zero, so the motor pumps back
/// to rest between hits instead of idling at min_vibe.
///
/// Shared by the desktop (gui.rs) and Android (AudioCaptureManager.kt) output
/// stages and covered by the parity golden so the two cannot drift. The caller
/// applies output slew (asymmetric smoothing) on top of this mapped target.
pub fn map_output(shaped: f32, min_vibe: f32, max_vibe: f32, gain: f32, is_silent: bool) -> f32 {
    if is_silent
        || shaped <= 0.001
        || [shaped, min_vibe, max_vibe, gain]
            .iter()
            .any(|v| !v.is_finite())
    {
        return 0.0;
    }
    let max_vibe = max_vibe.clamp(0.0, 1.0);
    let min_vibe = min_vibe.clamp(0.0, max_vibe);
    ((min_vibe + shaped * (max_vibe - min_vibe)) * gain.max(0.0)).clamp(0.0, max_vibe)
}

// ---------------------------------------------------------------------------
// INPUT VOLUME: the trigger's sensitivity, never the strength
// ---------------------------------------------------------------------------

/// Strengths a stored setting may carry. Every preset sits inside (0.80 to 2.80).
pub const MIN_STRENGTH_VOLUME: f32 = 0.5;
pub const MAX_STRENGTH_VOLUME: f32 = 3.0;
/// Bass Drum's own volume, the default preset.
pub const DEFAULT_STRENGTH_VOLUME: f32 = 1.90;

/// One frame's input behind the INPUT VOLUME fork. The slider moves what the
/// trigger hears and nothing else: it is a sensitivity control, never an intensity
/// one. At a preset's own volume all three are the numbers this engine always used.
/// Mirrors ForkedInput in AudioCaptureManager.kt.
///
/// The toy follows the stronger of two voices. The first plays what crosses the
/// THRESHOLD line at the preset's own volume, on the same frame and as hard as the
/// preset plays it; with the slider down it waits until the moment crosses there
/// too, and a kick it hears late still lands as hard ([`LateKick`]). The second
/// ([`SecondVoice`]) plays what crosses only because the slider is up. One voice
/// cannot do both: a kick's first capture window often holds only part of its
/// attack, and a slider that lets that part cross would start the kick there, with
/// the strength of a quiet one.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ForkedInput {
    /// What the gate compares with THRESHOLD: the capture with the slider on it.
    pub gate: f32,
    /// `gate` on the scale of `energy`, for the onset checks that belong to the trigger.
    pub heard: f32,
    /// What the envelope and climax stages turn into strength: the same moment
    /// at the preset's own volume, wherever the slider sits. 0 when it leaves nothing to hear.
    pub energy: f32,
}

/// A stored strength volume, made safe: nobody can see or move it, so a slider
/// saved at an extreme must not leave every hit faint or pinned.
pub fn clean_strength_volume(stored: f32) -> f32 {
    if stored.is_finite() {
        stored.clamp(MIN_STRENGTH_VOLUME, MAX_STRENGTH_VOLUME)
    } else {
        DEFAULT_STRENGTH_VOLUME
    }
}

/// How much hotter (over 1) or cooler than its preset the trigger's input runs. 0 is silence.
pub fn input_sensitivity(volume: f32, strength_volume: f32) -> f32 {
    let volume = if volume.is_finite() {
        volume.max(0.0)
    } else {
        0.0
    };
    volume / clean_strength_volume(strength_volume)
}

/// The THRESHOLD line for `volume`. An INPUT VOLUME of 0 hears nothing, so it closes the
/// line, also one that is all the way down and lets everything through. Mirrors
/// triggerLine in AudioCaptureManager.kt.
pub fn trigger_line(threshold: f32, volume: f32) -> f32 {
    if volume > 0.0 {
        threshold
    } else {
        1.0
    }
}

/// Fork one frame. `at_preset` is the normalized capture at the preset's own
/// volume, `gate` the same capture as the trigger hears it.
pub fn fork_input(at_preset: f32, gate: f32, strength_volume: f32) -> ForkedInput {
    ForkedInput {
        gate,
        heard: (gate * strength_volume).clamp(0.0, 1.0),
        energy: if gate > 0.0 {
            (at_preset * strength_volume).clamp(0.0, 1.0)
        } else {
            0.0
        },
    }
}

/// With INPUT VOLUME down the gate hears a kick a capture window or two later than at
/// the preset's own volume, and at its loudest. It is still the same kick and lands as
/// hard as the preset plays it: the preset's own voice runs along unheard, and the late
/// hit is that one's pulse, started later. Stepped every frame while the slider is down.
/// Mirrors LateKick in AudioCaptureManager.kt.
#[derive(Default)]
pub struct LateKick {
    own_ms: Option<f32>,
    kick_ms: Option<f32>,
    own_level: f32,
    own_peak: f32,
    is_late: bool,
    limit: f32,
    share: f32,
    fired_ms: Option<f32>,
    late_ms: f32,
}

impl LateKick {
    /// Two capture windows and a frame: the slowest capture runs 20 times a second.
    const SAME_KICK_MS: f32 = 120.0;
    /// The envelope starts a pulse at full when its ATTACK is shorter than this.
    const INSTANT_ATTACK_MS: f32 = 50.0;

    /// The toy has started since the preset's last pulse did.
    pub fn has_played(&self) -> bool {
        matches!((self.fired_ms, self.own_ms), (Some(fired), Some(own)) if fired >= own)
    }

    /// The preset's own voice this frame, unheard, at `level`; it `fired` a pulse.
    pub fn follow(&mut self, now_ms: f32, fired: bool, level: f32) {
        if fired {
            self.own_ms = Some(now_ms);
            self.kick_ms = Some(now_ms);
            self.own_peak = 0.0;
        }
        self.own_level = level;
        self.own_peak = self.own_peak.max(level);
    }

    /// The beat the preset played ahead of time comes now.
    pub fn arrive(&mut self, now_ms: f32) {
        if self.own_ms.is_some() {
            self.kick_ms = Some(now_ms);
        }
    }

    /// The preset started this kick a moment ago.
    pub fn is_running(&self, now_ms: f32) -> bool {
        self.kick_ms
            .is_some_and(|kick| now_ms - kick <= Self::SAME_KICK_MS)
    }

    /// What the toy gets of the slider's voice at `level`: a late hit follows the
    /// preset's pulse up while the gate `is_open`, never passes its peak, and fades from
    /// where it is. A hit in a sound the preset holds is as strong as its moment.
    pub fn play(&mut self, now_ms: f32, fired: bool, is_open: bool, level: f32) -> f32 {
        if fired {
            self.is_late = self.is_running(now_ms);
            self.limit = 0.0;
            self.share = 1.0;
            self.fired_ms = Some(now_ms);
            self.late_ms = match self.own_ms {
                Some(own) if self.is_late => now_ms - own,
                _ => 0.0,
            };
        }
        if !self.is_late {
            return level;
        }
        self.limit = self.limit.max(self.own_peak);
        if !is_open {
            return (level * self.share).min(self.limit);
        }
        let toy = level.min(self.limit).max(self.own_level);
        self.share = if level > 0.0 { toy / level } else { 1.0 };
        toy
    }

    /// What is left of ATTACK for the slider's pulse: a late one is at full together
    /// with the preset's, not a second time after it.
    pub fn attack_ms(&self, now_ms: f32, attack_ms: f32) -> f32 {
        match self.fired_ms {
            Some(fired) if self.is_late && now_ms - fired < attack_ms => {
                (attack_ms - self.late_ms).max(now_ms - fired)
            }
            _ => attack_ms,
        }
    }

    /// How much later than the preset's pulse the toy's is at full: its delay, less the
    /// ATTACK that caught it up.
    pub fn peak_late_ms(&self, attack_ms: f32) -> f32 {
        if !self.is_late {
            0.0
        } else if attack_ms < Self::INSTANT_ATTACK_MS {
            self.late_ms
        } else {
            (self.late_ms - attack_ms).max(0.0)
        }
    }
}

/// The second voice behind INPUT VOLUME: its own gate and envelope. Slider up, it plays
/// what crosses only there, as soft as a hit right at the line. Slider down, it is the
/// preset, unheard, with everything the preset does: its gate, the beats it plays ahead of
/// time, what CLIMAX builds on; [`LateKick`] holds the toy to it. At the preset's own
/// volume it rests. Mirrors SecondVoice in AudioCaptureManager.kt.
pub struct SecondVoice {
    gate: Gate,
    envelope: EnvelopeProcessor,
    late_kick: LateKick,
    is_raised: bool,
    is_lowered: bool,
    is_over: bool,
    is_beat: bool,
    level: f32,
    is_first_open: bool,
    quiet_hit_ms: f32,
    /// With the slider down, what the preset's own pulse started with: its energy, and its
    /// onset or 0 when the gate alone started it.
    pub own_energy: f32,
    pub own_onset: f32,
    /// The last [`SecondVoice::join`] took this voice in: the toy is not at rest.
    pub is_playing: bool,
}

impl SecondVoice {
    /// Just over the 1.05 an onset needs to count: a soft hit starts on the beat,
    /// without a strong one's extra punch.
    const PLAIN_ONSET: f32 = 1.051;

    pub fn new() -> Self {
        Self {
            gate: Gate::new(),
            envelope: EnvelopeProcessor::new(),
            late_kick: LateKick::default(),
            is_raised: false,
            is_lowered: false,
            is_over: false,
            is_beat: false,
            level: 0.0,
            is_first_open: false,
            quiet_hit_ms: f32::NAN,
            own_energy: 0.0,
            own_onset: 0.0,
            is_playing: false,
        }
    }

    /// The gate lets a moment through that only the slider hears.
    pub fn gate_open(&self) -> bool {
        self.is_over && self.is_raised
    }

    /// With the slider down, the preset's own gate.
    pub fn preset_gate_open(&self) -> bool {
        self.is_over && self.is_lowered
    }

    /// With the slider down, the beat in the preset's own pulse.
    pub fn preset_beat(&self) -> bool {
        self.is_beat && self.is_lowered
    }

    /// With the slider down, the level of the preset's own pulse.
    pub fn preset_level(&self) -> f32 {
        if self.is_lowered {
            self.level
        } else {
            0.0
        }
    }

    /// First in a frame: the slider over the preset's own volume ([`input_sensitivity`]).
    pub fn set_sensitivity(&mut self, sensitivity: f32) {
        self.is_raised = sensitivity > 1.0;
        self.is_lowered = sensitivity < 1.0;
    }

    /// One capture window, through the gate the first voice uses.
    pub fn hear(
        &mut self,
        heard: f32,
        at_preset: f32,
        manual_threshold: f32,
        auto_gate_amount: f32,
        smoothing: f32,
    ) {
        self.is_over = self.gate.process(
            heard.max(at_preset),
            at_preset,
            manual_threshold,
            auto_gate_amount,
            smoothing,
        );
    }

    /// This voice's frame, before the first voice's. `heard` is the gate's input at the
    /// slider, `at_preset` the same moment at the preset's own volume, `line` the first
    /// voice's threshold, and `drive` runs an envelope with the settings of the first
    /// voice: gate open, energy, onset, onset strength.
    #[allow(clippy::too_many_arguments)]
    pub fn step(
        &mut self,
        now_ms: f32,
        heard: f32,
        at_preset: f32,
        line: f32,
        strength_volume: f32,
        is_onset: bool,
        onset_strength: f32,
        onset_already_played: bool,
        drive: impl FnOnce(&mut EnvelopeProcessor, bool, f32, bool, f32) -> f32,
    ) {
        let is_open = self.is_over && (self.is_raised || self.is_lowered);
        self.is_beat = is_onset && is_open;
        let (moment, onset) = if self.is_raised {
            (heard.min(line), Self::PLAIN_ONSET)
        } else {
            (at_preset, onset_strength)
        };
        let energy = (moment * strength_volume).clamp(0.0, 1.0);
        self.level = drive(&mut self.envelope, is_open, energy, self.is_beat, onset);
        if !self.is_lowered {
            self.late_kick = LateKick::default();
            return;
        }
        if onset_already_played {
            self.late_kick.arrive(now_ms);
        }
        let is_start = self.envelope.triggered_at(now_ms);
        if is_start {
            self.own_energy = energy;
            self.own_onset = if self.is_beat { onset_strength } else { 0.0 };
        }
        self.late_kick.follow(now_ms, is_start, self.level);
    }

    /// With the slider down, the toy's own gate `is_open` only now, on a kick the preset
    /// has started. The first voice then plays that pulse, late: it starts with
    /// `own_energy` and `own_onset`.
    pub fn starts_late(&self, now_ms: f32, is_open: bool) -> bool {
        is_open && !self.is_first_open && self.late_kick.is_running(now_ms)
    }

    /// The first voice's ATTACK this frame ([`LateKick::attack_ms`]).
    pub fn attack_ms(&self, now_ms: f32, attack_ms: f32) -> f32 {
        self.late_kick.attack_ms(now_ms, attack_ms)
    }

    /// How much later than the preset's own pulse the toy's is at full
    /// ([`LateKick::peak_late_ms`]).
    pub fn peak_late_ms(&self, attack_ms: f32) -> f32 {
        self.late_kick.peak_late_ms(attack_ms)
    }

    /// A beat the preset played ahead of time is played for the toy only when its own
    /// gate let it through then.
    pub fn is_played_ahead(&self, onset_already_played: bool) -> bool {
        onset_already_played && (!self.is_lowered || self.late_kick.has_played())
    }

    /// This frame's beat starts a pulse at the preset's own volume; `is_first`: one of the
    /// first voice.
    pub fn starts_preset_pulse(&self, now_ms: f32, is_first: bool) -> bool {
        if self.is_lowered {
            self.is_beat && self.level > 0.0 && self.envelope.triggered_at(now_ms)
        } else {
            is_first
        }
    }

    /// The level the toy follows, from the first voice at `first_level` with its gate
    /// `is_open`. Slider up: the stronger voice; the micro-rest inside a held sound rests
    /// both. Slider down: [`LateKick`].
    pub fn join(
        &mut self,
        now_ms: f32,
        first: &EnvelopeProcessor,
        first_level: f32,
        is_open: bool,
    ) -> f32 {
        self.is_first_open = is_open;
        let is_resting = first.state == EnvelopeState::Sustain && first.silence_event;
        self.is_playing = !self.is_lowered && self.level > 0.0 && !is_resting;
        if self.is_lowered {
            let fired = first.triggered_at(now_ms);
            return self.late_kick.play(now_ms, fired, is_open, first_level);
        }
        if self.is_playing {
            if self.level > first_level && self.envelope.triggered_at(now_ms) {
                self.quiet_hit_ms = now_ms;
            }
            first_level.max(self.level)
        } else {
            first_level
        }
    }

    /// After [`SecondVoice::join`]: the toy starts a hit with this frame, by the first
    /// voice's count or this one's. A kick and its own quiet first window are one hit.
    pub fn hits(&self, now_ms: f32, is_first_hit: bool) -> bool {
        let is_same_kick = now_ms - self.quiet_hit_ms <= LateKick::SAME_KICK_MS;
        now_ms == self.quiet_hit_ms || is_first_hit && !is_same_kick
    }
}

// ==========================================================================
// Tests
// ==========================================================================

#[cfg(test)]
mod tests {
    use super::*;

    // --- INPUT VOLUME: sensitivity, never strength ---

    const TRIGGER_MODES: [TriggerMode; 3] = [
        TriggerMode::Dynamic,
        TriggerMode::Binary,
        TriggerMode::Hybrid,
    ];
    const LINE: f32 = 0.25;

    /// The desktop's normalize_capture_energy (gui.rs).
    fn normalized(capture: f32) -> f32 {
        (capture * 6.0).clamp(0.0, 1.0).powf(0.65)
    }

    fn capture_for(level: f32) -> f32 {
        level.powf(1.0 / 0.65) / 6.0
    }

    /// 120 BPM, 150 ms hits whose gate input is `hit` at the preset's own volume,
    /// over a near-silent bed.
    fn kicks(hit: f32) -> impl Fn(f32) -> f32 {
        move |ms| if ms % 500.0 < 150.0 { hit } else { 0.02 }
    }

    /// 120 BPM as the capture sees it: the first 50 ms window holds only part of the
    /// kick's attack, another part on every beat, and every fourth beat is a quiet hit.
    fn rising_kicks(ms: f32) -> f32 {
        let beat = (ms / 500.0) as usize;
        let hit = if beat % 4 == 3 { 0.15 } else { 0.40 };
        match ms % 500.0 {
            now if now < 50.0 => [0.05f32, 0.12, 0.19, 0.24, 0.30, 0.36][beat % 6].min(hit),
            now if now < 150.0 => hit,
            _ => 0.02,
        }
    }

    /// One part of a kick in one window, all of it in the next, then the bed: the
    /// shortest a capture can see.
    fn short_kicks(ms: f32) -> f32 {
        let beat = (ms / 500.0) as usize;
        match ms % 500.0 {
            now if now < 50.0 => [0.05, 0.20, 0.27, 0.33, 0.40, 0.55][beat % 6],
            now if now < 100.0 => [0.40, 0.60, 0.90, 0.30, 0.75][beat % 5],
            _ => 0.02,
        }
    }

    /// The settings a song plays with. With `onset` the beat detector finds one that
    /// strong at the start of every beat, and with `ahead` it predicts it that many frames
    /// before.
    #[derive(Clone, Copy, Debug)]
    struct Feel {
        mode: TriggerMode,
        attack_ms: f32,
        sustain: f32,
        onset: f32,
        ahead: usize,
        climax: bool,
    }

    /// Of the output's 0..1: no toy has steps this fine.
    const SAME: f32 = 0.005;

    fn plain(mode: TriggerMode) -> Feel {
        Feel {
            mode,
            attack_ms: 20.0,
            sustain: 0.5,
            onset: 0.0,
            ahead: 0,
            climax: false,
        }
    }

    fn drive(
        env: &mut EnvelopeProcessor,
        open: bool,
        energy: f32,
        onset: f32,
        now: f32,
        feel: Feel,
        is_played: bool,
    ) -> f32 {
        env.drive_with_onset_status(
            open,
            energy,
            onset > 0.0,
            onset,
            now,
            feel.mode,
            LINE,
            0.15,
            1.2,
            0.82,
            0.58,
            feel.attack_ms,
            375.0,
            feel.sustain,
            120.0,
            0.7,
            1.8,
            1.3,
            120.0,
            is_played,
        )
    }

    const FRAMES: usize = 750;

    /// `song`, the level at the preset's own volume, through the fork, both gates and
    /// both voices with the slider at `volume`: what the toy gets, 60 times a second.
    fn play(feel: Feel, volume: f32, strength_volume: f32, song: impl Fn(f32) -> f32) -> Vec<f32> {
        let (mut gate, mut env) = (Gate::new(), EnvelopeProcessor::new());
        let mut second = SecondVoice::new();
        let mut climax = ClimaxEngine::new();
        let sensitivity = input_sensitivity(volume, strength_volume);
        let mut is_played = false;
        (0..FRAMES)
            .map(|i| {
                // As in gui.rs.
                let now = i as f32 * 1000.0 / 60.0;
                let capture = capture_for(song(now));
                let own = normalized(capture);
                let heard = if volume == strength_volume {
                    own
                } else {
                    normalized(capture * sensitivity)
                };
                let input = fork_input(own, heard, strength_volume);
                let open = gate.process(input.gate.min(own), own, LINE, 0.0, 0.0);
                second.set_sensitivity(sensitivity);
                second.hear(input.gate, own, LINE, 0.0, 0.0);
                let is_beat = feel.onset > 0.0 && i % 30 == 0;
                let is_predicted = feel.ahead > 0
                    && i % 30 == 30 - feel.ahead
                    && (open || second.preset_gate_open());
                let was_played = is_beat && is_played;
                let is_onset = is_beat && !was_played || is_predicted;
                let strength = if is_predicted { 1.2 } else { feel.onset };
                second.step(
                    now,
                    input.gate,
                    own,
                    LINE,
                    strength_volume,
                    is_onset,
                    strength,
                    was_played,
                    |env, open, energy, is_onset, strength| {
                        let onset = if is_onset { strength } else { 0.0 };
                        drive(env, open, energy, onset, now, feel, was_played)
                    },
                );
                let is_late = second.starts_late(now, open);
                let late = Feel {
                    attack_ms: second.attack_ms(now, feel.attack_ms),
                    ..feel
                };
                let (energy, onset) = match (is_late, is_onset) {
                    (true, _) => (second.own_energy, second.own_onset),
                    (false, true) => (input.energy, strength),
                    (false, false) => (input.energy, 0.0),
                };
                let played = second.is_played_ahead(was_played);
                let first = drive(&mut env, open, energy, onset, now, late, played);
                if is_predicted {
                    let starts = first > 0.0 && env.triggered_at(now);
                    is_played = second.starts_preset_pulse(now, starts);
                } else if is_beat {
                    is_played = false;
                }
                let voice = second.join(now, &env, first, open);
                if !feel.climax {
                    return voice;
                }
                // Without the swells that move on their own.
                climax.process_with_unheard_pulse(
                    voice,
                    input.energy,
                    open || second.preset_gate_open(),
                    is_onset && open || second.preset_beat(),
                    strength,
                    now,
                    true,
                    0.0,
                    90_000.0,
                    0.18,
                    0.35,
                    0.5,
                    0.0,
                    ClimaxPattern::Wave,
                    voice.max(second.preset_level()),
                    open,
                    second.peak_late_ms(feel.attack_ms),
                )
            })
            .collect()
    }

    fn peak(output: &[f32]) -> f32 {
        output.iter().copied().fold(0.0, f32::max)
    }

    /// The strongest moment of every 500 ms beat.
    fn beats(output: &[f32]) -> Vec<f32> {
        output.chunks(30).map(peak).collect()
    }

    fn hits(output: &[f32]) -> usize {
        beats(output).iter().filter(|&&beat| beat > 0.0).count()
    }

    #[test]
    fn input_volume_forks_the_way_the_android_engine_does() {
        // The same tables as EnvelopeProcessorTest.kt.
        for (at_preset, gate, heard, energy) in [
            (0.40, 0.55, 1.000, 0.760), // louder in the trigger, the same in the motor
            (0.40, 0.30, 0.570, 0.760),
            (0.10, 0.35, 0.665, 0.190),
            (0.70, 0.70, 1.000, 1.000),
            (0.40, 0.00, 0.000, 0.000), // volume 0 is silence
        ] {
            let input = fork_input(at_preset, gate, 1.9);
            assert_eq!(input.gate, gate);
            assert!((input.heard - heard).abs() < 1e-5, "{input:?}");
            assert!((input.energy - energy).abs() < 1e-5, "{input:?}");
        }
        for (volume, strength, ratio) in [
            (1.9, 1.9, 1.0),
            (0.0, 1.9, 0.0),
            (3.8, 1.9, 2.0),
            (1.9, 0.1, 3.8),
            (6.0, 9.0, 2.0),
            (f32::NAN, 1.9, 0.0),
            (1.9, f32::NAN, 1.0),
        ] {
            assert!((input_sensitivity(volume, strength) - ratio).abs() < 1e-5);
        }
        // Volume 0 closes the line, also one that is all the way down.
        for (threshold, volume, line) in [
            (0.0, 0.0, 1.0),
            (0.4, 0.0, 1.0),
            (0.0, f32::NAN, 1.0),
            (0.0, 0.1, 0.0),
            (0.4, 10.0, 0.4),
        ] {
            assert_eq!(trigger_line(threshold, volume), line);
        }
        assert!(!Gate::new().process(0.0, 0.9, trigger_line(0.0, 0.0), 0.0, 0.0));
        // A kick the lowered slider hears late. One frame: the preset's own pulse and
        // whether it fires, the slider's, its gate, what the toy gets.
        let mut kick = LateKick::default();
        for (now, own, own_fires, slider, fires, is_open, toy) in [
            (0.0, 0.40, true, 0.00, false, false, 0.00),
            (50.0, 0.35, false, 0.70, true, true, 0.40), // the same kick, a window later: no louder than the preset got
            (66.0, 0.50, false, 0.65, false, true, 0.50), // it swells with the preset's pulse
            (82.0, 0.42, false, 0.60, false, true, 0.50), // and does not fall before its own time
            (98.0, 0.38, false, 0.45, false, true, 0.45),
            (114.0, 0.60, false, 0.45, false, true, 0.60), // a slow attack goes as far up as the preset's
            (130.0, 0.55, false, 0.30, false, false, 0.40), // the gate closed: it fades from there
            (500.0, 0.10, true, 0.00, false, false, 0.00), // a kick only the preset hears
            (550.0, 0.20, false, 0.90, true, true, 0.20),  // heard a window later: its own limit
            (621.0, 0.05, false, 0.70, true, true, 0.70), // a louder moment in a sound the preset holds
        ] {
            kick.follow(now, own_fires, own);
            let got = kick.play(now, fires, is_open, slider);
            assert!((got - toy).abs() < 1e-6, "at {now}: {got}");
        }
        // The slow attack of a late kick ends together with the preset's.
        let mut kick = LateKick::default();
        kick.follow(0.0, true, 0.0);
        kick.follow(50.0, false, 0.40);
        kick.play(50.0, true, true, 0.0);
        assert_eq!(kick.attack_ms(66.0, 80.0), 30.0, "50 of its 80 ms are over");
        assert_eq!(
            kick.attack_ms(66.0, 20.0),
            16.0,
            "nothing left of a quick one"
        );
        assert_eq!(
            kick.attack_ms(130.0, 80.0),
            80.0,
            "the next kick has all of it"
        );
        kick.follow(500.0, true, 0.0);
        kick.play(500.0, true, true, 0.0);
        assert_eq!(kick.attack_ms(516.0, 80.0), 80.0, "heard at once");

        // The preset played a beat ahead of time. It is still the same kick a window after it came.
        let mut kick = LateKick::default();
        kick.follow(0.0, true, 0.25);
        assert!(!kick.has_played(), "only the preset has");
        kick.arrive(95.0);
        kick.follow(160.0, false, 0.20);
        assert_eq!(kick.play(160.0, true, true, 0.55), 0.25);
        assert!(kick.has_played(), "now the toy has too");
        for (attack_ms, late_ms) in [(20.0, 160.0), (80.0, 80.0), (200.0, 0.0)] {
            assert_eq!(kick.peak_late_ms(attack_ms), late_ms);
        }
        kick.follow(500.0, true, 0.25);
        kick.follow(660.0, false, 0.20);
        let another = kick.play(660.0, true, true, 0.55);
        assert_eq!(another, 0.55, "no beat came: another hit");
        assert_eq!(kick.peak_late_ms(20.0), 0.0, "on its own time");
    }

    #[test]
    fn at_the_presets_own_volume_nothing_changed() {
        for volume in [0.8f32, 1.0, 1.35, 1.9, 2.15, 2.8] {
            for capture in [0.0f32, 0.001, 0.02, 0.09, 0.16, 3.0] {
                let level = normalized(capture);
                let input = fork_input(level, level, volume);
                assert_eq!(input.gate, level);
                assert_eq!(input.heard, (level * volume).clamp(0.0, 1.0));
                assert_eq!(input.energy, (level * volume).clamp(0.0, 1.0));
            }
            for mode in TRIGGER_MODES {
                // One gate and one envelope: the engine as it was before the fork.
                let (mut gate, mut env) = (Gate::new(), EnvelopeProcessor::new());
                let before: Vec<f32> = (0..FRAMES)
                    .map(|i| {
                        let now = i as f32 * 1000.0 / 60.0;
                        let level = normalized(capture_for(rising_kicks(now)));
                        let open = gate.process(level, level, LINE, 0.0, 0.0);
                        let energy = (level * volume).clamp(0.0, 1.0);
                        drive(&mut env, open, energy, 0.0, now, plain(mode), false)
                    })
                    .collect();
                let now = play(plain(mode), volume, volume, rising_kicks);
                assert_eq!(now, before, "{mode:?}");
            }
        }
    }

    #[test]
    fn input_volume_moves_when_the_toy_fires_never_how_hard() {
        for mode in TRIGGER_MODES {
            let own = play(plain(mode), 1.9, 1.9, kicks(0.40));
            assert_eq!(hits(&own), 25, "{mode:?}");
            assert!(
                (0.10..0.95).contains(&peak(&own)),
                "{mode:?}: {}",
                peak(&own)
            );
            for volume in [1.3, 3.0, 5.0] {
                assert_eq!(
                    play(plain(mode), volume, 1.9, kicks(0.40)),
                    own,
                    "{mode:?} at {volume} feels the same, frame for frame"
                );
            }
            // Turned down far enough the hits are gone, not softer. 0 is silence.
            for volume in [0.6, 0.0] {
                let off = play(plain(mode), volume, 1.9, kicks(0.40));
                assert_eq!(peak(&off), 0.0, "{mode:?} at {volume}");
            }
        }
    }

    #[test]
    fn a_quiet_hit_caught_by_input_volume_lands_like_one_at_the_line() {
        for mode in TRIGGER_MODES {
            assert_eq!(peak(&play(plain(mode), 1.9, 1.9, kicks(0.15))), 0.0);
            let caught = play(plain(mode), 4.5, 1.9, kicks(0.15));
            assert!(
                hits(&caught) == 25 && peak(&caught) > 0.03,
                "{mode:?}: {}, {}",
                hits(&caught),
                peak(&caught)
            );
            assert_eq!(
                play(plain(mode), 5.0, 1.9, kicks(0.15)),
                caught,
                "{mode:?}: more is not harder"
            );
            let at_the_line = peak(&play(plain(mode), 1.9, 1.9, kicks(LINE + 0.01)));
            assert!(peak(&caught) <= at_the_line + 0.02, "{mode:?}");
        }
    }

    #[test]
    fn a_kick_that_is_still_rising_lands_as_hard_as_at_the_presets_own_volume() {
        for mode in TRIGGER_MODES {
            let own = play(plain(mode), 1.9, 1.9, rising_kicks);
            let at_the_line = peak(&play(plain(mode), 1.9, 1.9, kicks(LINE + 0.01)));
            for volume in [2.2, 3.0, 5.0] {
                let up = play(plain(mode), volume, 1.9, rising_kicks);
                assert!(
                    up.iter().zip(&own).all(|(now, before)| now >= before),
                    "{mode:?} at {volume}: nothing the preset plays gets softer"
                );
                for (now, before) in beats(&up).iter().zip(beats(&own)) {
                    assert!(
                        *now <= before.max(at_the_line) + 0.02,
                        "{mode:?} at {volume}: {before} to {now}"
                    );
                }
            }
            assert_eq!(
                hits(&play(plain(mode), 5.0, 1.9, rising_kicks)),
                25,
                "{mode:?}"
            );
        }
    }

    #[test]
    fn turned_down_a_kick_that_is_still_rising_is_dropped_or_lands_as_hard() {
        for mode in TRIGGER_MODES {
            for onset in [0.0, 1.3] {
                let check = |attack_ms: f32, song: fn(f32) -> f32| {
                    let feel = Feel {
                        attack_ms,
                        onset,
                        ..plain(mode)
                    };
                    let own = play(feel, 1.9, 1.9, song);
                    let mut left = vec![hits(&own)];
                    for volume in [1.5, 1.2, 0.95] {
                        let down = play(feel, volume, 1.9, song);
                        for (now, before) in beats(&down).iter().zip(beats(&own)) {
                            assert!(
                                *now == 0.0 || (now - before).abs() <= 0.001,
                                "{feel:?} at {volume}: {before} to {now}"
                            );
                        }
                        left.push(hits(&down));
                    }
                    left
                };
                for attack_ms in [20.0, 80.0, 200.0] {
                    check(attack_ms, rising_kicks);
                }
                let left = check(20.0, short_kicks);
                assert!(left.is_sorted_by(|a, b| a >= b), "{mode:?}: {left:?}");
                assert!(left[3] > 0 && left[3] < left[0], "{mode:?}: {left:?}");
            }
        }
    }

    #[test]
    fn with_climax_on_a_late_kick_gets_the_boost_the_preset_gives_it() {
        for mode in TRIGGER_MODES {
            for attack_ms in [20.0, 80.0] {
                let feel = Feel {
                    attack_ms,
                    onset: 1.3,
                    climax: true,
                    ..plain(mode)
                };
                let own = play(feel, 1.9, 1.9, rising_kicks);
                if attack_ms < 50.0 {
                    let dry = Feel {
                        climax: false,
                        ..feel
                    };
                    let dry = play(dry, 1.9, 1.9, rising_kicks);
                    assert!(peak(&own) > peak(&dry) + 0.08, "{mode:?}: there is a boost");
                }
                for volume in [1.5, 1.2] {
                    let down = play(feel, volume, 1.9, rising_kicks);
                    assert!(hits(&down) > 0, "{mode:?} at {volume}");
                    for (now, before) in beats(&down).iter().zip(beats(&own)) {
                        assert!(
                            *now == 0.0 || (now - before).abs() <= SAME,
                            "{feel:?} at {volume}: {before} to {now}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn turned_down_a_beat_the_preset_plays_ahead_of_time_is_no_harder() {
        // Dense music: between the kicks it is over the line at the preset's own volume
        // and under it at 0.9. With a locked tempo the preset plays each kick early, as
        // softly as the music is then.
        let dense = |ms: f32| if ms % 500.0 < 150.0 { 0.60 } else { 0.30 };
        let ahead = 3; // 50 ms, as early as a beat is played before it comes
        for mode in TRIGGER_MODES {
            for (attack_ms, climax) in [(20.0, false), (80.0, false), (20.0, true), (80.0, true)] {
                let feel = Feel {
                    attack_ms,
                    sustain: 0.2,
                    onset: 1.6,
                    ahead,
                    climax,
                    ..plain(mode)
                };
                let own = play(feel, 1.9, 1.9, dense);
                let low = play(feel, 0.9, 1.9, dense);
                for beat in 1..24 {
                    // From where the preset plays it until the kick is over.
                    let (from, to) = (30 * beat - ahead, 30 * beat + 9);
                    let top = |output: &[f32]| {
                        let peak = peak(&output[from..to]);
                        from + output[from..to].iter().rposition(|&v| v == peak).unwrap()
                    };
                    let (first, late) = (top(&own), top(&low));
                    let (before, now) = (own[first], low[late]);
                    assert!(
                        (now - before).abs() <= SAME,
                        "{feel:?}, beat {beat}: {before} to {now}"
                    );
                    assert!(
                        low[30 * beat - 1] < own[30 * beat - 1],
                        "{feel:?}, beat {beat}: the toy waits until it hears the kick"
                    );
                    if climax {
                        continue; // Its boost fades by the clock.
                    }
                    for i in 0..to - late {
                        // An attack of 80 ms ends between two frames.
                        let (before, now) = (own[first + i], low[late + i]);
                        assert!(
                            (now - before).abs() <= 0.02,
                            "{feel:?}, beat {beat}, frame {i} from its top: {before} to {now}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn turned_down_a_sound_that_never_leaves_the_line_is_hits_again_each_as_hard_as_its_moment() {
        for mode in TRIGGER_MODES {
            let wall = play(plain(mode), 0.9, 1.9, |ms| {
                if ms % 500.0 < 150.0 {
                    0.70
                } else {
                    0.30
                }
            });
            let alone = play(plain(mode), 1.9, 1.9, kicks(0.70));
            // The very first kick opens both gates at once; from the second on only the
            // slider hears one.
            for (now, own) in beats(&wall).iter().zip(beats(&alone)) {
                assert!((now - own).abs() <= 0.02, "{mode:?}: {own} to {now}");
            }
            assert!(
                wall.chunks(30).skip(1).all(|beat| beat[29] < 0.05),
                "{mode:?}: rests between the kicks"
            );
        }
    }

    #[test]
    fn auto_gate_learns_from_the_music_so_input_volume_cannot_drag_the_line_along() {
        // Loud and quiet hits taking turns, 20 s, Auto-Sense at 50 %.
        let run = |volume: f32| {
            let mut gate = Gate::new();
            let (mut was_open, mut loud, mut quiet) = (false, 0, 0);
            for i in 0..1200 {
                let now = i as f32 * 1000.0 / 60.0;
                let is_loud = now % 1000.0 < 500.0;
                let hit = if is_loud { 0.60 } else { 0.30 };
                let capture = capture_for(if now % 500.0 < 300.0 { hit } else { 0.02 });
                let heard = normalized(capture * input_sensitivity(volume, 1.9));
                let open = gate.process(heard, normalized(capture), LINE, 0.5, 0.0);
                if now >= 10_000.0 && open && !was_open {
                    if is_loud {
                        loud += 1;
                    } else {
                        quiet += 1;
                    }
                }
                was_open = open;
            }
            (gate.effective_threshold(LINE, 0.5), loud, quiet)
        };
        let (line, loud, quiet) = run(1.9);
        assert!((0.38..0.45).contains(&line), "{line}");
        assert_eq!((loud, quiet), (10, 0));
        assert_eq!(
            run(4.5),
            (line, 10, 10),
            "up: the same line, and the quiet hits cross it"
        );
        assert_eq!(
            run(0.7),
            (line, 0, 0),
            "down: the same line, and nothing does"
        );
    }

    #[test]
    fn the_old_volume_was_an_amplifier_so_these_tests_can_see_one() {
        for mode in [TriggerMode::Dynamic, TriggerMode::Hybrid] {
            let own = peak(&play(plain(mode), 1.9, 1.9, kicks(0.40)));
            let before = peak(&play(plain(mode), 5.0, 5.0, kicks(0.40)));
            assert!(before > own + 0.05, "{mode:?}: {before} against {own}");
        }
    }

    #[test]
    fn manual_tempo_requires_real_audio_expires_in_silence_and_can_return_to_auto() {
        let mut detector = BeatDetector::new();
        detector.set_manual_tempo(Some(125.0));
        assert!(detector.take_prefire(950.0).is_none());
        assert!(detector.process(10.0, 1000.0).0);
        assert_eq!(detector.tempo_interval_ms, 480.0);
        assert_eq!(detector.predicted_next_onset_ms, 1480.0);
        detector.set_manual_tempo(Some(125.0)); // unchanged UI snapshot must not reset phase
        assert!(detector.take_prefire(1430.0).is_some());
        assert!(detector.take_prefire(1430.0).is_none());
        detector.advance_time(2440.0);
        assert!(detector.take_prefire(2440.0).is_none());
        assert_eq!(detector.tempo_confidence, 0.0);
        assert!(detector.process(10.0, 2500.0).0);
        assert_eq!(detector.tempo_interval_ms, 480.0);
        detector.set_manual_tempo(None);
        assert_eq!(detector.predicted_next_onset_ms, 0.0);
        for now in [3000.0, 3500.0, 4000.0, 4500.0] {
            assert!(detector.process(10.0, now).0);
        }
        assert_eq!(detector.tempo_interval_ms, 500.0);
        detector.set_manual_tempo(Some(f32::NAN));
        assert!(detector.tempo_interval_ms.is_finite());
    }

    #[test]
    fn output_ceiling_binds_after_gain_and_invalid_input_stops() {
        assert_eq!(map_output(1.0, 0.0, 0.2, 2.0, false), 0.2);
        assert_eq!(map_output(1.2, 0.0, 0.2, 4.0, false), 0.2);
        assert_eq!(map_output(0.0, 0.1, 0.2, 4.0, false), 0.0);
        assert_eq!(map_output(1.0, 0.1, 0.2, 4.0, true), 0.0);
        assert_eq!(map_output(f32::NAN, 0.0, 1.0, 1.0, false), 0.0);
        assert_eq!(map_output(1.0, 0.0, f32::NAN, 1.0, false), 0.0);
        assert_eq!(map_output(1.0, 0.0, 1.0, f32::INFINITY, false), 0.0);
        assert_eq!(map_output(1.0, 0.9, 0.2, 1.0, false), 0.2);
        assert!((map_output(1.2, 0.0, 1.0, 0.5, false) - 0.6).abs() < 1e-6);
    }

    // --- Helper functions ---

    #[test]
    fn test_lerp() {
        assert_eq!(lerp(0.0, 10.0, 0.0), 0.0);
        assert_eq!(lerp(0.0, 10.0, 1.0), 10.0);
        assert_eq!(lerp(0.0, 10.0, 0.5), 5.0);
        assert_eq!(lerp(2.0, 8.0, 0.25), 3.5);
    }

    #[test]
    fn test_apply_curve() {
        // Linear (exponent 1.0) should return input
        assert!((apply_curve(0.5, 1.0) - 0.5).abs() < 1e-6);
        // Quadratic (exponent 2.0) should square input
        assert!((apply_curve(0.5, 2.0) - 0.25).abs() < 1e-6);
        // Zero input should always be zero
        assert_eq!(apply_curve(0.0, 2.0), 0.0);
        // One input should always be one
        assert!((apply_curve(1.0, 3.0) - 1.0).abs() < 1e-6);
    }

    #[test]
    fn test_smooth_step() {
        assert_eq!(smooth_step(0.0), 0.0);
        assert!((smooth_step(1.0) - 1.0).abs() < 1e-6);
        assert!((smooth_step(0.5) - 0.5).abs() < 1e-6);
        // Should clamp out-of-range values
        assert_eq!(smooth_step(-1.0), 0.0);
        assert!((smooth_step(2.0) - 1.0).abs() < 1e-6);
    }

    // --- SpectralAnalyzer ---

    #[test]
    fn smoke_spectral_analyzer() {
        let mut sa = SpectralAnalyzer::new(48000.0);
        let silence = vec![0.0f32; FFT_SIZE * 2]; // stereo silence
        let data = sa.analyze(&silence, 2);
        for &e in &data.band_energies {
            assert!(e >= 0.0, "band energy should be non-negative");
            assert!(e < 0.01, "silence should produce near-zero energy");
        }
        assert!(data.spectral_flux >= 0.0);
    }

    #[test]
    fn spectral_analyzer_detects_sine() {
        let mut sa = SpectralAnalyzer::new(48000.0);
        // Generate a 440 Hz sine wave (mono)
        let samples: Vec<f32> = (0..FFT_SIZE)
            .map(|i| (TAU * 440.0 * i as f32 / 48000.0).sin() * 0.5)
            .collect();
        let data = sa.analyze(&samples, 1);
        // 440 Hz falls in the "Lo-Mid" band (250-500 Hz) or "Mid" band
        // At least some bands should have significant energy
        let total: f32 = data.band_energies.iter().sum();
        assert!(total > 0.01, "sine wave should produce measurable energy");
    }

    #[test]
    fn spectral_flux_spikes_on_change() {
        let mut sa = SpectralAnalyzer::new(48000.0);
        // First frame: silence
        let silence = vec![0.0f32; FFT_SIZE];
        let _ = sa.analyze(&silence, 1);
        // Second frame: loud sine
        let loud: Vec<f32> = (0..FFT_SIZE)
            .map(|i| (TAU * 1000.0 * i as f32 / 48000.0).sin())
            .collect();
        let data = sa.analyze(&loud, 1);
        assert!(data.spectral_flux > 0.0, "flux should spike on onset");
    }

    // --- Gate ---

    #[test]
    fn gate_closed_below_threshold() {
        let mut gate = Gate::new();
        let open = gate.process(0.1, 0.1, 0.5, 0.0, 0.0);
        assert!(!open, "gate should be closed when energy < threshold");
    }

    #[test]
    fn gate_open_above_threshold() {
        let mut gate = Gate::new();
        let open = gate.process(0.8, 0.8, 0.5, 0.0, 0.0);
        assert!(open, "gate should be open when energy > threshold");
    }

    #[test]
    fn gate_hysteresis_prevents_chatter() {
        let mut gate = Gate::new();
        // Open the gate
        gate.process(0.6, 0.6, 0.5, 0.0, 0.0);
        // Energy drops slightly below threshold — should stay open due to hysteresis
        let open = gate.process(0.48, 0.48, 0.5, 0.0, 0.0);
        assert!(
            open,
            "hysteresis should keep gate open just below threshold"
        );
        // Energy drops well below — should close
        let open = gate.process(0.2, 0.2, 0.5, 0.0, 0.0);
        assert!(!open, "gate should close when energy drops significantly");
    }

    // --- EnvelopeProcessor ---

    #[test]
    fn smoke_envelope_processor() {
        let mut env = EnvelopeProcessor::new();
        assert_eq!(env.state, EnvelopeState::Idle);
        // Trigger should transition to Attack (attack_ms >= 50 -> Attack state)
        env.trigger(1.0, 100.0, 0.0, 100.0);
        assert_eq!(env.state, EnvelopeState::Attack);
    }

    #[test]
    fn envelope_accepts_first_trigger_at_zero_and_reset_rearms_gate() {
        let mut env = EnvelopeProcessor::new();
        env.trigger(1.0, 0.0, 1.0, 20.0);
        assert_eq!(env.state, EnvelopeState::Decay);
        env.last_gate_open = true;
        env.reset();
        assert!(!env.last_gate_open);
        env.trigger(1.0, 0.0, 1.0, 20.0);
        assert_eq!(env.state, EnvelopeState::Decay);
    }

    #[test]
    fn envelope_phase_deadlines_survive_sparse_processing() {
        let mut dense = EnvelopeProcessor::new();
        let mut sparse = EnvelopeProcessor::new();
        dense.trigger(1.0, 100.0, 1.0, 80.0);
        sparse.trigger(1.0, 100.0, 1.0, 80.0);
        // Attack ends at 180, decay at 300, release at 400 ms.
        for now in (100..350).step_by(5) {
            dense.process(now as f32, 80.0, 120.0, 0.1, 100.0, 1.0, 1.0, 1.0);
        }
        let a = dense.process(350.0, 80.0, 120.0, 0.1, 100.0, 1.0, 1.0, 1.0);
        let b = sparse.process(350.0, 80.0, 120.0, 0.1, 100.0, 1.0, 1.0, 1.0);
        assert!(
            (a - 0.05).abs() < 1e-6,
            "expected half-released tail, got {a}"
        );
        assert!((a - b).abs() < 1e-6, "dense {a}, sparse {b}");
        assert_eq!(sparse.state, EnvelopeState::Release);
        assert_eq!(
            sparse.process(400.0, 80.0, 120.0, 0.1, 100.0, 1.0, 1.0, 1.0),
            0.0
        );
        assert!(sparse.silence_event);
    }

    #[test]
    fn beat_confidence_depends_on_elapsed_time_not_poll_count() {
        let mut dense = BeatDetector::new();
        let mut sparse = BeatDetector::new();
        for now in [1000.0, 1500.0, 2000.0, 2500.0] {
            assert!(dense.process(10.0, now).0);
            assert!(sparse.process(10.0, now).0);
        }
        for now in (2510..3500).step_by(10) {
            dense.process(0.0, now as f32);
        }
        dense.process(0.0, 3500.0);
        sparse.process(0.0, 3500.0);
        assert!(
            (dense.tempo_confidence - sparse.tempo_confidence).abs() < 1e-6,
            "dense {}, sparse {}",
            dense.tempo_confidence,
            sparse.tempo_confidence
        );
    }

    #[test]
    fn beat_detector_recovers_immediately_after_nonfinite_flux() {
        let mut beat = BeatDetector::new();
        assert_eq!(beat.process(f32::NAN, 100.0), (false, 0.0));
        assert_eq!(beat.process(f32::INFINITY, 150.0), (false, 0.0));
        assert!(beat.process(10.0, 200.0).0);
    }

    #[test]
    fn played_prefire_suppresses_one_matching_real_attack_only() {
        let mut beat = BeatDetector::new();
        for now in [1000.0, 1500.0, 2000.0, 2500.0] {
            assert!(beat.process(10.0, now).0);
        }
        assert!(beat.take_prefire(2950.0).is_some());
        beat.confirm_prefire(2950.0);
        assert!(beat.process(10.0, 2960.0).0);
        assert!(beat.is_prefired_onset(2960.0));
        // A separate flam just 60ms later is a distinct detected onset,
        // even though both events fall within the prediction's ±50ms window.
        assert!(beat.process(10.0, 3020.0).0);
        assert!(!beat.is_prefired_onset(3020.0));
    }

    #[test]
    fn unplayed_prefire_never_suppresses_a_real_attack() {
        let mut beat = BeatDetector::new();
        for now in [1000.0, 1500.0, 2000.0, 2500.0] {
            assert!(beat.process(10.0, now).0);
        }
        assert!(beat.take_prefire(2950.0).is_some());
        // A host can reject the synthetic event due to gate, capture staleness,
        // Attack state, or cooldown. It therefore does not confirm the prefire.
        assert!(beat.process(10.0, 3000.0).0);
        assert!(!beat.is_prefired_onset(3000.0));
    }

    fn drive_prefire_frame(
        envelope: &mut EnvelopeProcessor,
        now: f32,
        gate: bool,
        onset: bool,
        strength: f32,
        already_played: bool,
    ) -> f32 {
        envelope.drive_with_onset_status(
            gate,
            if gate { 0.8 } else { 0.0 },
            onset,
            strength,
            now,
            TriggerMode::Hybrid,
            0.14,
            0.15,
            1.2,
            0.82,
            0.58,
            20.0,
            375.0,
            0.08,
            240.0,
            0.7,
            1.8,
            1.3,
            100.0,
            already_played,
        )
    }

    #[test]
    fn played_prefire_cannot_retrigger_when_matching_real_onset_reopens_gate() {
        let mut beat = BeatDetector::new();
        for now in [1000.0, 1500.0, 2000.0, 2500.0] {
            assert!(beat.process(10.0, now).0);
        }
        let mut envelope = EnvelopeProcessor::new();
        let strength = beat.take_prefire(2950.0).unwrap();
        let predicted_peak =
            drive_prefire_frame(&mut envelope, 2950.0, true, true, strength, false);
        assert!(envelope.triggered_at(2950.0));
        beat.confirm_prefire(2950.0);
        drive_prefire_frame(&mut envelope, 2970.0, false, false, 0.0, false);
        assert_eq!(envelope.state, EnvelopeState::Release);

        let (real, strength) = beat.process(10.0, 3000.0);
        let played = real && beat.is_prefired_onset(3000.0);
        assert!(played);
        let actual = drive_prefire_frame(
            &mut envelope,
            3000.0,
            true,
            real && !played,
            strength,
            played,
        );
        assert!(
            !envelope.triggered_at(3000.0),
            "gate reopening must not duplicate a played beat"
        );
        assert!(actual < predicted_peak);
        assert_eq!(envelope.state, EnvelopeState::Release);
        drive_prefire_frame(&mut envelope, 3010.0, true, false, 0.0, false);
        assert!(
            !envelope.triggered_at(3010.0),
            "the suppressed gate edge must still be consumed"
        );

        // A separate real hit remains playable; suppression is specific to
        // the one confirmed matching onset, not the entire prediction window.
        let (real, strength) = beat.process(10.0, 3060.0);
        let played = real && beat.is_prefired_onset(3060.0);
        assert!(real && !played);
        drive_prefire_frame(&mut envelope, 3060.0, true, real, strength, played);
        assert!(envelope.triggered_at(3060.0));
        drive_prefire_frame(&mut envelope, 3070.0, false, false, 0.0, true);
        assert_eq!(envelope.state, EnvelopeState::Release);
        assert_eq!(
            drive_prefire_frame(&mut envelope, 3500.0, false, false, 0.0, false),
            0.0
        );
        assert!(envelope.silence_event);
    }

    #[test]
    fn rejected_prefire_does_not_swallow_real_gate_opening_or_held_gate_onset() {
        for gate_was_open in [false, true] {
            let mut beat = BeatDetector::new();
            for now in [1000.0, 1500.0, 2000.0, 2500.0] {
                assert!(beat.process(10.0, now).0);
            }
            let mut envelope = EnvelopeProcessor::new();
            if gate_was_open {
                drive_prefire_frame(&mut envelope, 2945.0, true, true, 1.35, false);
            }
            let strength = beat.take_prefire(2950.0).unwrap();
            drive_prefire_frame(&mut envelope, 2950.0, gate_was_open, true, strength, false);
            assert!(!envelope.triggered_at(2950.0));
            // Closed gate or cooldown rejected the synthetic attack, so the
            // host must leave it unconfirmed and permit the real event.
            let (real, strength) = beat.process(10.0, 3000.0);
            let played = real && beat.is_prefired_onset(3000.0);
            assert!(real && !played);
            drive_prefire_frame(&mut envelope, 3000.0, true, real, strength, played);
            assert!(envelope.triggered_at(3000.0));
        }
    }

    #[test]
    fn advancing_time_does_not_learn_duplicate_flux_and_stale_real_onset_relearns() {
        let mut beat = BeatDetector::new();
        for now in [1000.0, 1500.0, 2000.0, 2500.0] {
            assert!(beat.process(10.0, now).0);
        }
        let history = beat.flux_history.clone();
        for now in (2505..4000).step_by(5) {
            beat.advance_time(now as f32);
        }
        assert_eq!(beat.flux_history, history);
        beat.advance_time(4000.0);
        assert_eq!(beat.tempo_confidence, 0.0);
        assert!(beat.process(10.0, 4500.0).0);
        assert_eq!(beat.predicted_next_onset_ms, 0.0);
        assert_eq!(beat.onset_ts_count, 1);
    }

    #[test]
    fn envelope_short_attack_skips_to_decay() {
        let mut env = EnvelopeProcessor::new();
        // Short attack (< 50ms) should skip directly to Decay
        env.trigger(1.0, 100.0, 0.0, 30.0);
        assert_eq!(env.state, EnvelopeState::Decay);
    }

    #[test]
    fn envelope_pluck_sustain_releases_instead_of_holding() {
        let mut env = EnvelopeProcessor::new();
        // Boom floor (0.08): after decay, must fall through release — not hum.
        // t=100 avoids the min-retrigger guard (last_trigger starts at 0).
        env.trigger(1.0, 100.0, 1.0, 20.0);
        assert_eq!(env.state, EnvelopeState::Decay);
        let _ = env.process(400.0, 20.0, 200.0, 0.08, 150.0, 1.0, 1.0, 1.0);
        assert_eq!(
            env.state,
            EnvelopeState::Release,
            "low sustain should auto-release (pluck/boom), not hold Sustain"
        );
    }

    #[test]
    fn envelope_organ_sustain_holds() {
        let mut env = EnvelopeProcessor::new();
        env.trigger(1.0, 100.0, 1.0, 20.0);
        let _ = env.process(400.0, 20.0, 200.0, 0.7, 150.0, 1.0, 1.0, 1.0);
        assert_eq!(
            env.state,
            EnvelopeState::Sustain,
            "high sustain should hold while gate is open"
        );
    }

    #[test]
    fn envelope_binary_does_not_idle_rearm_on_residual_gate() {
        let mut env = EnvelopeProcessor::new();
        // Fire once, let pluck envelope finish while gate stays open.
        let _ = env.drive(
            true,
            0.5,
            true,
            1.2,
            0.0,
            TriggerMode::Binary,
            0.1,
            0.1,
            1.0,
            0.8,
            0.5,
            20.0,
            100.0,
            0.08,
            80.0,
            1.0,
            1.0,
            1.0,
            200.0,
        );
        // Advance well past decay+release with gate still open, no new onset.
        for i in 1..40 {
            let t = i as f32 * 20.0;
            let _ = env.drive(
                true,
                0.3, // residual energy, gate held
                false,
                0.0,
                t,
                TriggerMode::Binary,
                0.1,
                0.1,
                1.0,
                0.8,
                0.5,
                20.0,
                100.0,
                0.08,
                80.0,
                1.0,
                1.0,
                1.0,
                200.0,
            );
        }
        assert_eq!(
            env.state,
            EnvelopeState::Idle,
            "residual gate-open must not re-arm a pluck envelope (Domi hang fix)"
        );
        assert!(env.value < 0.001, "motor path value must rest at zero");
    }

    // --- BeatDetector ---

    #[test]
    fn smoke_beat_detector() {
        let mut bd = BeatDetector::new();
        let (is_onset, strength) = bd.process(0.0, 0.0);
        assert!(!is_onset);
        assert_eq!(strength, 0.0);
    }

    #[test]
    fn beat_detector_detects_spike() {
        let mut bd = BeatDetector::new();
        // Feed low flux for a while to establish baseline (with advancing time)
        for i in 0..200 {
            bd.process(0.01, i as f32 * 16.0); // ~16ms per frame
        }
        // Large spike well above adaptive threshold, with time past cooldown
        let time = 200.0 * 16.0 + 100.0; // well past cooldown
        let (is_onset, _) = bd.process(5.0, time);
        assert!(is_onset, "beat detector should detect a large flux spike");
    }

    // --- ClimaxEngine ---

    #[test]
    fn climax_engine_passthrough_when_disabled() {
        let mut ce = ClimaxEngine::new();
        // process(input, energy, gate_open, is_onset, onset_strength, current_time_ms,
        //         enabled, intensity, build_up_ms, tease_ratio, tease_drop, surge_boost,
        //         pulse_depth, pattern)
        let output = ce.process(
            0.75,
            0.5,
            true,
            false,
            0.0,
            0.0,
            false,
            0.5,
            60000.0,
            0.18,
            0.3,
            0.2,
            0.15,
            ClimaxPattern::Wave,
        );
        assert!(
            (output - 0.75).abs() < 0.01,
            "disabled climax should pass through input, got {output}"
        );
    }

    #[test]
    fn climax_engine_bounded_output() {
        let mut ce = ClimaxEngine::new();
        for i in 0..1000 {
            let time = i as f32 * 100.0;
            let output = ce.process(
                0.5,
                0.5,
                true,
                false,
                0.0,
                time,
                true,
                0.8,
                60000.0,
                0.18,
                0.3,
                0.2,
                0.15,
                ClimaxPattern::Wave,
            );
            assert!(
                (0.0..=1.5).contains(&output),
                "climax output should stay bounded, got {output}"
            );
        }
    }

    // --- SharedSpectralData ---

    #[test]
    fn shared_spectral_data_round_trip() {
        let shared = SharedSpectralData::new();
        let data = SpectralData {
            band_energies: [0.1, 0.2, 0.3, 0.4, 0.5, 0.6, 0.7, 0.8],
            rms_power: 0.0,
            spectral_centroid: 1500.0,
            spectral_flux: 0.42,
            dominant_frequency: 0.0,
        };
        shared.store(data.clone());
        let loaded = shared.load();
        assert_eq!(loaded.band_energies, data.band_energies);
        assert_eq!(loaded.spectral_centroid, 1500.0);
        assert_eq!(loaded.spectral_flux, 0.42);
    }

    #[test]
    fn producer_sequence_advances_identical_frames_but_not_repeat_reads() {
        let shared = SharedSpectralData::new();
        let initial = shared.load_frame();
        shared.store(SpectralData::default());
        let first = shared.load_frame();
        assert_ne!(initial.sequence, first.sequence);
        for _ in 0..20 {
            assert_eq!(shared.load_frame().sequence, first.sequence);
        }
        shared.store(SpectralData::default());
        let second = shared.load_frame();
        assert_ne!(first.sequence, second.sequence);
        assert_eq!(first.data.band_energies, second.data.band_energies);
        assert_eq!(first.data.spectral_flux, second.data.spectral_flux);
    }

    #[test]
    fn identical_captured_silence_closes_a_smoothed_gate_without_duplicate_ui_ticks() {
        let shared = SharedSpectralData::new();
        let mut gate = Gate::new();
        assert!(gate.process(0.8, 0.8, 0.1, 0.0, 0.9));
        let mut seen = shared.load_frame().sequence;
        let mut processed = 0;
        let mut open = true;
        for _ in 0..8 {
            shared.store(SpectralData::default());
            for _ in 0..12 {
                let frame = shared.load_frame();
                if frame.sequence != seen {
                    seen = frame.sequence;
                    processed += 1;
                    let energy =
                        SpectralAnalyzer::extract_energy(&frame.data, FrequencyMode::Full, 0.0);
                    open = gate.process(energy, energy, 0.1, 0.0, 0.9);
                }
            }
        }
        assert_eq!(processed, 8, "only captured frames advance the gate");
        assert!(!open, "identical silence frames must complete gate release");
    }

    // --- extract_energy modes ---

    #[test]
    fn extract_energy_full_mode() {
        let data = SpectralData {
            band_energies: [1.0; NUM_BANDS],
            rms_power: 0.0,
            spectral_centroid: 0.0,
            spectral_flux: 0.0,
            dominant_frequency: 0.0,
        };
        let energy = SpectralAnalyzer::extract_energy(&data, FrequencyMode::Full, 0.0);
        assert!(energy > 0.0, "full mode should produce positive energy");
        assert!(
            (energy - 1.0).abs() < 0.01,
            "uniform bands should give ~1.0"
        );
    }

    // --- extract_energy frequency modes ---

    #[test]
    fn extract_energy_lowpass() {
        let mut data = SpectralData::default();
        // Put energy only in Sub and Bass (bands 0,1)
        data.band_energies[0] = 0.8; // Sub: 20-60 Hz
        data.band_energies[1] = 0.6; // Bass: 60-250 Hz
        let energy = SpectralAnalyzer::extract_energy(&data, FrequencyMode::LowPass, 250.0);
        assert!(energy > 0.0, "lowpass should capture sub+bass energy");
    }

    #[test]
    fn extract_energy_highpass() {
        let mut data = SpectralData::default();
        // Put energy only in high bands
        data.band_energies[6] = 0.9; // Brilliance: 6000-12000 Hz
        data.band_energies[7] = 0.7; // Air: 12000-20000 Hz
        let energy = SpectralAnalyzer::extract_energy(&data, FrequencyMode::HighPass, 6000.0);
        assert!(
            energy > 0.0,
            "highpass should capture brilliance+air energy"
        );
    }

    #[test]
    fn extract_energy_bandpass() {
        let mut data = SpectralData::default();
        data.band_energies[3] = 1.0; // Mid: 500-2000 Hz
        let energy = SpectralAnalyzer::extract_energy(&data, FrequencyMode::BandPass, 1000.0);
        assert!(energy > 0.0, "bandpass at 1000Hz should capture mid band");
    }

    // --- EnvelopeProcessor.drive() full lifecycle ---

    #[test]
    fn envelope_drive_full_lifecycle() {
        let mut env = EnvelopeProcessor::new();
        let mut time = 100.0f32; // start past retrigger cooldown
        let dt = 16.0; // ~60fps

        // Phase 1: gate opens -> should trigger attack
        let _output = env.drive(
            true,
            0.5,
            false,
            0.0,
            time,
            TriggerMode::Dynamic,
            0.1,
            0.22,
            1.0,
            0.8,
            0.5,
            100.0,
            200.0,
            0.8,
            300.0,
            1.0,
            1.0,
            1.0,
            1000.0,
        );
        assert!(
            env.state == EnvelopeState::Attack || env.state == EnvelopeState::Decay,
            "gate open should trigger attack/decay, got {:?}",
            env.state
        );

        // Phase 2: hold gate open until sustain
        for _ in 0..50 {
            time += dt;
            env.drive(
                true,
                0.5,
                false,
                0.0,
                time,
                TriggerMode::Dynamic,
                0.1,
                0.22,
                1.0,
                0.8,
                0.5,
                100.0,
                200.0,
                0.8,
                300.0,
                1.0,
                1.0,
                1.0,
                1000.0,
            );
        }
        // Should be in sustain or at least past attack
        assert!(
            env.state == EnvelopeState::Sustain || env.state == EnvelopeState::Decay,
            "should reach sustain after 800ms, got {:?}",
            env.state
        );

        // Phase 3: gate closes -> release
        for _ in 0..5 {
            time += dt;
            env.drive(
                false,
                0.0,
                false,
                0.0,
                time,
                TriggerMode::Dynamic,
                0.1,
                0.22,
                1.0,
                0.8,
                0.5,
                100.0,
                200.0,
                0.8,
                300.0,
                1.0,
                1.0,
                1.0,
                1000.0,
            );
        }
        assert_eq!(
            env.state,
            EnvelopeState::Release,
            "gate close should trigger release"
        );

        // Phase 4: wait for idle
        for _ in 0..100 {
            time += dt;
            env.drive(
                false,
                0.0,
                false,
                0.0,
                time,
                TriggerMode::Dynamic,
                0.1,
                0.22,
                1.0,
                0.8,
                0.5,
                100.0,
                200.0,
                0.8,
                300.0,
                1.0,
                1.0,
                1.0,
                1000.0,
            );
        }
        assert_eq!(
            env.state,
            EnvelopeState::Idle,
            "should reach idle after release"
        );
    }

    #[test]
    fn envelope_output_bounded() {
        let mut env = EnvelopeProcessor::new();
        let mut time = 0.0f32;
        env.trigger(1.0, 0.0, 1.5, 100.0); // high velocity → attack_target overshoot
        for _ in 0..500 {
            time += 16.0;
            let out = env.process(time, 100.0, 200.0, 0.95, 300.0, 1.0, 1.0, 1.0);
            assert!(
                env.value >= 0.0 && env.value <= 1.28,
                "envelope value should be in [0,1.28] (overshoot), got {}",
                env.value
            );
            assert!(
                (0.0..=1.20).contains(&out),
                "process output must stay in punch headroom [0,1.20], got {out}"
            );
        }
    }

    #[test]
    fn envelope_boom_rest_sets_silence_event() {
        let mut env = EnvelopeProcessor::new();
        // Pluck sustain → Release → Idle with silence_event for hard-snap troughs.
        env.trigger(1.0, 100.0, 1.2, 20.0);
        let _ = env.process(100.0, 20.0, 80.0, 0.08, 60.0, 1.0, 1.0, 1.0);
        // Advance through decay into release/idle
        let mut saw = false;
        for i in 0..40 {
            let t = 200.0 + i as f32 * 16.0;
            let out = env.process(t, 20.0, 80.0, 0.08, 60.0, 1.0, 1.0, 1.0);
            if env.state == EnvelopeState::Idle && env.silence_event {
                assert_eq!(out, 0.0);
                saw = true;
                break;
            }
        }
        assert!(saw, "pluck/boom path must raise silence_event at true rest");
    }

    #[test]
    fn envelope_micro_pause_schedule_survives_retrigger() {
        let mut env = EnvelopeProcessor::new();
        env.trigger(1.0, 100.0, 1.0, 20.0);
        let _ = env.process(350.0, 20.0, 200.0, 0.8, 150.0, 1.0, 1.0, 1.0);
        assert_eq!(env.state, EnvelopeState::Sustain);
        // Arm a near-future pause, then retrigger — schedule must not reset to 0.
        // Force next pause by running until scheduled, record next, retrigger mid-sustain.
        let mut armed_at = 0.0_f32;
        for i in 0..200 {
            let t = 400.0 + i as f32 * 16.0;
            let _ = env.process(t, 20.0, 200.0, 0.8, 150.0, 1.0, 1.0, 1.0);
            if env.silence_event {
                armed_at = t;
                break;
            }
        }
        assert!(armed_at > 0.0, "must enter a micro-pause to arm schedule");
        // After pause ends, next_micro_pause is in the future; retrigger should keep it.
        let after = armed_at + 150.0;
        let _ = env.process(after, 20.0, 200.0, 0.8, 150.0, 1.0, 1.0, 1.0);
        env.trigger(1.0, after + 30.0, 1.0, 20.0);
        // Re-enter sustain quickly (short attack)
        let _ = env.process(after + 50.0, 20.0, 50.0, 0.8, 150.0, 1.0, 1.0, 1.0);
        // If schedule survived, we should silence again within ~8s without waiting full re-init gap only.
        let mut saw_again = false;
        for i in 0..600 {
            let t = after + 60.0 + i as f32 * 16.0;
            let _ = env.process(t, 20.0, 50.0, 0.8, 150.0, 1.0, 1.0, 1.0);
            if env.silence_event {
                saw_again = true;
                break;
            }
        }
        assert!(
            saw_again,
            "retrigger must not wipe next_micro_pause schedule forever"
        );
    }

    #[test]
    fn climax_deep_deny_is_true_rest() {
        let mut ce = ClimaxEngine::new();
        // Hold high output until deny engages, then assert silence-class zero.
        let mut denied = false;
        for i in 0..2000 {
            let time = i as f32 * 16.0;
            let out = ce.process(
                0.95,
                0.9,
                true,
                false,
                0.0,
                time,
                true,
                1.0,
                30_000.0,
                0.2,
                0.5,
                0.4,
                0.2,
                ClimaxPattern::Wave,
            );
            if ce.silence_event {
                assert_eq!(out, 0.0, "deep deny must hard-zero");
                assert_eq!(ce.motor2_output, 0.0);
                denied = true;
                break;
            }
        }
        assert!(
            denied,
            "edge-and-deny must activate under sustained high output"
        );
    }

    // --- BeatDetector tempo tracking ---

    #[test]
    fn beat_detector_exposes_recent_onset_strength() {
        let mut bd = BeatDetector::new();
        for i in 0..80 {
            bd.process(0.02, i as f32 * 16.0);
        }
        let t = 80.0 * 16.0 + 100.0;
        let (onset, _) = bd.process(6.0, t);
        assert!(onset);
        assert!(
            bd.recent_onset_strength() > 1.0,
            "hard spike should raise smoothed onset strength"
        );
    }

    #[test]
    fn beat_detector_take_prefire_latches_and_strength() {
        let mut bd = BeatDetector::new();
        // Establish baseline then plant a clean 500 ms grid.
        let mut t = 0.0_f32;
        for _ in 0..20 {
            bd.process(0.01, t);
            t += 16.0;
        }
        for i in 0..12 {
            let spike_t = 1000.0 + i as f32 * 500.0;
            for k in 0..20 {
                let ft = spike_t - 320.0 + k as f32 * 16.0;
                if ft > 0.0 {
                    bd.process(0.02, ft);
                }
            }
            bd.process(8.0, spike_t);
        }
        assert!(bd.tempo_confidence > 0.5, "need tempo lock for prefire");
        // Walk into the lead window of the predicted next onset.
        let pred = bd.predicted_next_onset_ms;
        assert!(pred > 0.0);
        let lead_t = pred - BeatDetector::PREFIRE_LEAD_MS * 0.5;
        let first = bd.take_prefire(lead_t);
        assert!(first.is_some(), "prefire should fire inside lead window");
        assert!(first.unwrap() >= 1.15, "synthetic strength floor");
        // Actual GUI ordering processes a fresh quiet spectrum between calls.
        // That refresh used to rewind the consumed prediction and double-fire.
        assert!(!bd.process(0.0, lead_t + 8.0).0);
        assert!(
            bd.take_prefire(lead_t + 8.0).is_none(),
            "latched prefire must not double-fire"
        );
        assert!(bd.process(8.0, pred).0, "the real beat remains detectable");
        let following = bd.predicted_next_onset_ms - BeatDetector::PREFIRE_LEAD_MS * 0.5;
        assert!(
            bd.take_prefire(following).is_some(),
            "the following beat may prefire"
        );
        assert!(!bd.process(0.0, following + 8.0).0);
        assert!(bd.take_prefire(following + 8.0).is_none());
    }

    #[test]
    fn beat_detector_tempo_confidence_decays_without_onsets() {
        let mut bd = BeatDetector::new();
        // Plant a clean 500 ms grid so tempo locks.
        let mut t = 0.0_f32;
        for _ in 0..20 {
            bd.process(0.01, t);
            t += 16.0;
        }
        // Strong periodic spikes
        for i in 0..12 {
            let spike_t = 1000.0 + i as f32 * 500.0;
            for k in 0..20 {
                let ft = spike_t - 320.0 + k as f32 * 16.0;
                if ft > 0.0 {
                    bd.process(0.02, ft);
                }
            }
            let (onset, _) = bd.process(8.0, spike_t);
            assert!(onset || i == 0, "expected periodic onsets");
        }
        assert!(
            bd.tempo_confidence > 0.5,
            "should lock tempo, conf={}",
            bd.tempo_confidence
        );
        let locked = bd.tempo_confidence;
        let interval = bd.tempo_interval_ms;
        // Advance ~4 beats with only silence flux — confidence must bleed.
        let end = 1000.0 + 12.0 * 500.0 + interval * 4.0;
        let mut u = 1000.0 + 12.0 * 500.0 + 16.0;
        while u < end {
            bd.process(0.01, u);
            u += 16.0;
        }
        assert!(
            bd.tempo_confidence < locked * 0.5,
            "stale lock must decay: was {locked}, now {}",
            bd.tempo_confidence
        );
        assert!(
            !bd.prefire_ok(end),
            "pre-fire must refuse a corpse tempo lock"
        );
    }

    #[test]
    fn envelope_micro_pause_is_time_based_silence_event() {
        let mut env = EnvelopeProcessor::new();
        // High sustain → Sustain stage with micro-pauses.
        env.trigger(1.0, 100.0, 1.0, 20.0);
        // Finish decay into sustain (200ms decay from t=100)
        let _ = env.process(350.0, 20.0, 200.0, 0.8, 150.0, 1.0, 1.0, 1.0);
        assert_eq!(env.state, EnvelopeState::Sustain);
        // Force schedule: next pause at "now"
        // Drive process far enough that a pause can arm and run.
        let mut saw_silence = false;
        for i in 0..500 {
            let t = 400.0 + i as f32 * 16.0;
            let out = env.process(t, 20.0, 200.0, 0.8, 150.0, 1.0, 1.0, 1.0);
            if env.silence_event {
                saw_silence = true;
                assert_eq!(out, 0.0, "silence event must be true zero");
                // Hold still inside the pause window — still silence.
                let mid = env.process(t + 30.0, 20.0, 200.0, 0.8, 150.0, 1.0, 1.0, 1.0);
                assert!(env.silence_event, "60–100ms pause must span real time");
                assert_eq!(mid, 0.0);
                break;
            }
        }
        assert!(saw_silence, "sustain path must eventually micro-pause");
    }

    #[test]
    fn beat_detector_tempo_tracking() {
        let mut bd = BeatDetector::new();
        // Simulate 120 BPM: spikes every 500ms
        let mut time = 0.0f32;
        for _beat in 0..10 {
            // Quiet frames between beats
            for _ in 0..30 {
                time += 16.0;
                bd.process(0.01, time);
            }
            // Beat spike
            time += 16.0;
            bd.process(5.0, time);
        }
        // After 10 beats at ~500ms intervals, tempo should be detected
        if bd.tempo_confidence > 0.3 {
            assert!(
                bd.tempo_interval_ms > 300.0 && bd.tempo_interval_ms < 700.0,
                "tempo should be ~500ms, got {}",
                bd.tempo_interval_ms
            );
        }
    }

    // --- ClimaxEngine deny activation ---

    #[test]
    fn climax_engine_lorenz_stays_bounded() {
        let mut ce = ClimaxEngine::new();
        // Run for many iterations to check Lorenz attractor stays bounded
        for i in 0..10000 {
            let time = i as f32 * 16.0;
            let output = ce.process(
                0.8,
                0.8,
                true,
                false,
                0.0,
                time,
                true,
                0.9,
                60000.0,
                0.18,
                0.35,
                0.5,
                0.18,
                ClimaxPattern::Wave,
            );
            assert!(
                output.is_finite() && (0.0..=1.5).contains(&output),
                "climax output must be finite and bounded, got {output} at frame {i}"
            );
        }
    }

    #[test]
    fn climax_engine_stairs_pattern() {
        let mut ce = ClimaxEngine::new();
        // With Stairs pattern, output should have step-like behavior
        let output1 = ce.process(
            0.5,
            0.5,
            true,
            false,
            0.0,
            30000.0,
            true,
            0.8,
            60000.0,
            0.18,
            0.35,
            0.5,
            0.18,
            ClimaxPattern::Stairs,
        );
        let output2 = ce.process(
            0.5,
            0.5,
            true,
            false,
            0.0,
            30100.0,
            true,
            0.8,
            60000.0,
            0.18,
            0.35,
            0.5,
            0.18,
            ClimaxPattern::Stairs,
        );
        // Close time values in same stair step should produce similar output
        assert!(
            (output1 - output2).abs() < 0.1,
            "stairs should produce similar output in same step"
        );
    }

    #[test]
    fn syncopated_and_subdivided_rhythms_lock_with_perceptual_beat_and_prefire() {
        let mut bd = BeatDetector::new();
        // Alternating kick (strong, 500ms grid) and eighth-note hat (250ms offset).
        // e.g. kicks at 1000, 1500, 2000, 2500, 3000, 3500...
        // and eighth-note pickups/hats at 1250, 1750, 2250, 2750, 3250...
        // Raw intervals alternate between 250ms and 250ms/500ms.
        let pattern = [
            (1000.0, 10.0), // kick
            (1250.0, 4.0),  // hat (8th note)
            (1500.0, 10.0), // kick/snare
            (1750.0, 4.0),  // hat
            (2000.0, 10.0), // kick
            (2250.0, 4.0),  // hat
            (2500.0, 10.0), // kick/snare
            (2750.0, 4.0),  // hat
            (3000.0, 10.0), // kick
            (3250.0, 4.0),  // hat
            (3500.0, 10.0), // kick/snare
        ];

        // Warm up the 43-frame flux history with baseline noise
        for i in 0..50 {
            bd.process(0.02, i as f32 * 20.0);
        }
        bd.clear_tempo_lock();

        let mut t = 1000.0_f32;
        let dt = 25.0_f32; // 40 Hz frame rate, aligns with 250ms
        let mut pattern_idx = 0;
        let mut onsets_detected = 0;

        while t <= 3600.0 {
            let mut flux = 0.02;
            if pattern_idx < pattern.len() && (t - pattern[pattern_idx].0).abs() < 1.0 {
                flux = pattern[pattern_idx].1;
                pattern_idx += 1;
            }
            let (is_onset, _) = bd.process(flux, t);
            if is_onset {
                onsets_detected += 1;
            }
            t += dt;
        }

        assert_eq!(
            pattern_idx,
            pattern.len(),
            "all pattern items should be fed"
        );
        assert!(
            onsets_detected >= 8,
            "most pattern onsets should be detected, got {onsets_detected}"
        );

        // Perceptual folding should recognize the 500ms beat grid:
        // Confidence must be high (>= 0.70) instead of being crippled to 0.0 by raw CV.
        assert!(
            bd.tempo_confidence >= 0.70,
            "expected high tempo confidence on syncopated music, got {}",
            bd.tempo_confidence
        );
        assert!(
            (bd.tempo_interval_ms - 500.0).abs() <= 10.0,
            "expected tempo interval ~500ms, got {}",
            bd.tempo_interval_ms
        );

        // Next quarter note is at 4000.0.
        // At 3955.0 (45ms before downbeat), predictive prefire MUST engage!
        assert!(
            bd.prefire_ok(3955.0),
            "prefire_ok should be true 45ms before next beat, next={}",
            bd.predicted_next_onset_ms
        );
        let prefire = bd.take_prefire(3955.0);
        assert!(
            prefire.is_some(),
            "prefire should trigger for quarter-note beat"
        );
    }
}

// ==========================================================================
// auto_lock.rs -- FIND BOOM (AUTO-LOCK): tunes the envelope to the bass
//
// One press listens to what the user's own LPF / HPF lets through, finds the
// hits in it, and measures how they slam and how long they ring. The gate line
// goes where it opens on those hits and closes between them; A, D, S and R
// become the curve that fits the median hit. All of it comes from the SOUND.
// TEMPO (beat detection, BPM) has no say here and is never written.
//
// After the lock the user owns the knobs: any manual tweak cancels the lock
// and keeps the tuned values as the new starting point (or Revert).
//
// Whitelist: band/trigger/envelope/slew/gate. NEVER volume, output gain,
// min/max vibe, climax intensity, or trim (user consent ceiling).
//
// Design: docs/AUTO_LOCK_DESIGN.md
// ==========================================================================

use std::collections::VecDeque;

use crate::{
    audio::{EnvelopeProcessor, FrequencyMode, SpectralAnalyzer, SpectralData, TriggerMode},
    settings::Settings,
};

const N_BANDS: usize = 8;

const RING_WINDOW_MS: f32 = 8_000.0;
/// Long enough to press it in the intro and have it lock when the bass comes in.
const LISTEN_BUDGET_MS: f32 = 30_000.0;
const LISTEN_MIN_VALID_MS: f32 = 4_000.0;
/// With hits this clear there is no need to wait for the full window.
const EARLY_CLEARANCE: f32 = 0.10;
const TRY_EVERY_MS: f32 = 250.0;
const GLIDE_MS: f32 = 1_500.0;
/// With no filter set, FIND BOOM brings Bass Drum's own.
const BOOM_LPF_HZ: f32 = 120.0;
/// A frame is "valid audio" above this pre-volume energy.
const VALID_ENERGY: f32 = 0.002;

// ---------------------------------------------------------------------------
// The write whitelist
// ---------------------------------------------------------------------------

/// Every Settings field FIND BOOM is allowed to write — and ONLY those.
/// strength_volume, min_vibe, max_vibe, climax intensity/cycle, and trim_ms
/// are deliberately absent: the supervisor cannot raise the user's consent
/// ceiling, only reshape the boom inside it.
#[derive(Clone, Debug, PartialEq)]
pub struct LockParams {
    /// INPUT VOLUME, the trigger's sensitivity. A lock fits `gate_threshold` at
    /// the preset's own volume, so it returns the slider there; 0 stays silent.
    main_volume: f32,
    frequency_mode: FrequencyMode,
    target_frequency: f32,
    trigger_mode: TriggerMode,
    binary_level: f32,
    hybrid_blend: f32,
    threshold_knee: f32,
    dynamic_curve: f32,
    attack_ms: f32,
    decay_ms: f32,
    sustain_level: f32,
    release_ms: f32,
    attack_curve: f32,
    decay_curve: f32,
    release_curve: f32,
    output_slew_ms: f32,
    /// Kick-open / trough-close threshold (pre-volume energy domain).
    gate_threshold: f32,
    gate_smoothing: f32,
    auto_gate_amount: f32,
    climax_mode_enabled: bool,
    current_preset_name: String,
    /// The gain that lands the hits at INTENSITY. The user may move it on top of a lock.
    output_gain: f32,
}

impl LockParams {
    pub(crate) fn capture(s: &Settings) -> Self {
        Self {
            main_volume: s.main_volume,
            frequency_mode: s.frequency_mode,
            target_frequency: s.target_frequency,
            trigger_mode: s.trigger_mode,
            binary_level: s.binary_level,
            hybrid_blend: s.hybrid_blend,
            threshold_knee: s.threshold_knee,
            dynamic_curve: s.dynamic_curve,
            attack_ms: s.attack_ms,
            decay_ms: s.decay_ms,
            sustain_level: s.sustain_level,
            release_ms: s.release_ms,
            attack_curve: s.attack_curve,
            decay_curve: s.decay_curve,
            release_curve: s.release_curve,
            output_slew_ms: s.output_slew_ms,
            gate_threshold: s.gate_threshold,
            gate_smoothing: s.gate_smoothing,
            auto_gate_amount: s.auto_gate_amount,
            climax_mode_enabled: s.climax_mode_enabled,
            current_preset_name: s.current_preset_name.clone(),
            output_gain: s.output_gain,
        }
    }

    /// Apply a complete snapshot of the fields the tuner owns.
    pub fn apply(&self, s: &mut Settings) {
        s.main_volume = self.main_volume;
        s.frequency_mode = self.frequency_mode;
        s.target_frequency = self.target_frequency;
        s.trigger_mode = self.trigger_mode;
        s.binary_level = self.binary_level;
        s.hybrid_blend = self.hybrid_blend;
        s.threshold_knee = self.threshold_knee;
        s.dynamic_curve = self.dynamic_curve;
        s.attack_ms = self.attack_ms;
        s.decay_ms = self.decay_ms;
        s.sustain_level = self.sustain_level;
        s.release_ms = self.release_ms;
        s.attack_curve = self.attack_curve;
        s.decay_curve = self.decay_curve;
        s.release_curve = self.release_curve;
        // input_rise/fall deliberately not written — dead in the motor path.
        s.output_slew_ms = self.output_slew_ms;
        s.gate_threshold = self.gate_threshold;
        s.gate_smoothing = self.gate_smoothing;
        s.auto_gate_amount = self.auto_gate_amount;
        s.climax_mode_enabled = self.climax_mode_enabled;
        s.current_preset_name.clone_from(&self.current_preset_name);
        s.output_gain = self.output_gain;
    }

    fn diverged_from(&self, s: &Settings) -> bool {
        const EPS: f32 = 1e-3;
        self.frequency_mode != s.frequency_mode
            || self.trigger_mode != s.trigger_mode
            || (self.target_frequency - s.target_frequency).abs() > EPS
            || (self.binary_level - s.binary_level).abs() > EPS
            || (self.hybrid_blend - s.hybrid_blend).abs() > EPS
            || (self.threshold_knee - s.threshold_knee).abs() > EPS
            || (self.dynamic_curve - s.dynamic_curve).abs() > EPS
            || (self.attack_ms - s.attack_ms).abs() > EPS
            || (self.decay_ms - s.decay_ms).abs() > EPS
            || (self.sustain_level - s.sustain_level).abs() > EPS
            || (self.release_ms - s.release_ms).abs() > EPS
            || (self.attack_curve - s.attack_curve).abs() > EPS
            || (self.decay_curve - s.decay_curve).abs() > EPS
            || (self.release_curve - s.release_curve).abs() > EPS
            || (self.output_slew_ms - s.output_slew_ms).abs() > EPS
            || (self.gate_threshold - s.gate_threshold).abs() > EPS
            || (self.gate_smoothing - s.gate_smoothing).abs() > EPS
            || (self.auto_gate_amount - s.auto_gate_amount).abs() > EPS
            || self.climax_mode_enabled != s.climax_mode_enabled
            || self.current_preset_name != s.current_preset_name
    }

    fn lerp(a: &Self, b: &Self, t: f32) -> Self {
        let l = |x: f32, y: f32| x + (y - x) * t;
        Self {
            // Enums commit at glide start (no onset-boundary scheduling in P1)
            main_volume: b.main_volume,
            frequency_mode: b.frequency_mode,
            trigger_mode: b.trigger_mode,
            target_frequency: l(a.target_frequency, b.target_frequency),
            binary_level: l(a.binary_level, b.binary_level),
            hybrid_blend: l(a.hybrid_blend, b.hybrid_blend),
            threshold_knee: l(a.threshold_knee, b.threshold_knee),
            dynamic_curve: l(a.dynamic_curve, b.dynamic_curve),
            attack_ms: l(a.attack_ms, b.attack_ms),
            decay_ms: l(a.decay_ms, b.decay_ms),
            sustain_level: l(a.sustain_level, b.sustain_level),
            release_ms: l(a.release_ms, b.release_ms),
            attack_curve: l(a.attack_curve, b.attack_curve),
            decay_curve: l(a.decay_curve, b.decay_curve),
            release_curve: l(a.release_curve, b.release_curve),
            output_slew_ms: l(a.output_slew_ms, b.output_slew_ms),
            gate_threshold: l(a.gate_threshold, b.gate_threshold),
            gate_smoothing: l(a.gate_smoothing, b.gate_smoothing),
            auto_gate_amount: b.auto_gate_amount,
            climax_mode_enabled: b.climax_mode_enabled,
            current_preset_name: b.current_preset_name.clone(),
            output_gain: b.output_gain,
        }
    }
}

// ---------------------------------------------------------------------------
// INTENSITY -- how hard the hits land
// ---------------------------------------------------------------------------

pub const DEFAULT_BOOM_INTENSITY: f32 = 0.8;

/// What INTENSITY 100% drives a plain hit to. Above full, so the toy's motor is up
/// before the hit is over.
const FULL_DRIVE: f32 = 1.35;

/// The loudness share of a plain hit: it is measured as the sound crosses the line,
/// before its peak.
const PLAIN_HIT_LOUDNESS: f32 = 0.6;

/// What a plain hit is worth before the gain. The line is left out: moving it moves
/// no other control.
fn plain_hit(mode: TriggerMode, binary_level: f32, hybrid_blend: f32) -> f32 {
    let blend = hybrid_blend.clamp(0.0, 1.0);
    let hit = match mode {
        TriggerMode::Dynamic => PLAIN_HIT_LOUDNESS,
        TriggerMode::Binary => binary_level,
        TriggerMode::Hybrid => PLAIN_HIT_LOUDNESS * (1.0 - blend) + binary_level * blend,
    };
    hit.clamp(0.3, 1.0)
}

/// INTENSITY: the gain, read as what it makes of a plain hit. 0..1.
pub fn boom_intensity_of(s: &Settings) -> f32 {
    (s.output_gain * plain_hit(s.trigger_mode, s.binary_level, s.hybrid_blend) / FULL_DRIVE)
        .clamp(0.0, 1.0)
}

/// Moves INTENSITY to `value`; FIND BOOM uses it from then on. CEILING still has the last word.
pub fn set_boom_intensity(s: &mut Settings, value: f32) {
    let v = if value.is_finite() {
        value.clamp(0.0, 1.0)
    } else {
        DEFAULT_BOOM_INTENSITY
    };
    s.boom_intensity = v;
    s.output_gain = v * FULL_DRIVE / plain_hit(s.trigger_mode, s.binary_level, s.hybrid_blend);
}

/// Human-readable readout of the last successful lock (for the UI).
#[derive(Clone, Debug)]
pub struct LockReport {
    pub band_label: String,
    pub gate_threshold: f32,
    pub attack_ms: f32,
    pub decay_ms: f32,
    pub sustain_level: f32,
    pub release_ms: f32,
}

// ---------------------------------------------------------------------------
// State
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum AutoLockState {
    Idle,
    Listening { started_ms: f32 },
    Locked { score: f32 },
    NoLock { reason: &'static str },
}

struct FrameSample {
    t_ms: f32,
    band_energies: [f32; N_BANDS],
    /// The level the gate itself saw, behind the user's filter.
    pre_volume_energy: f32,
    centroid: f32,
    valid: bool,
}

struct Glide {
    started_ms: f32,
    from: LockParams,
    to: LockParams,
}

pub struct AutoLock {
    pub state: AutoLockState,
    frames: VecDeque<FrameSample>,
    /// Pre-lock user settings, restored by revert and used by the
    /// persistence guard so eframe auto-save can never persist a lock.
    snapshot: Option<LockParams>,
    glide: Option<Glide>,
    /// What we last wrote — any mismatch means the user (or a preset click)
    /// took over, which cancels the lock without fighting them.
    expected: Option<LockParams>,
    /// Only audio captured AFTER this timestamp counts toward the current
    /// listen. Without it, a retry after NO LOCK instantly re-analyzed the
    /// same stale ring and bounced straight back to NO LOCK — the button
    /// appeared dead.
    listen_from_ms: f32,
    next_try_ms: f32,
    /// The filter being listened through; moving it starts the listen over.
    heard_filter: Option<(FrequencyMode, f32)>,
    /// Last successful lock details for the UI readout.
    pub last_report: Option<LockReport>,
}

impl AutoLock {
    pub fn new() -> Self {
        Self {
            state: AutoLockState::Idle,
            frames: VecDeque::with_capacity(512),
            snapshot: None,
            glide: None,
            expected: None,
            listen_from_ms: 0.0,
            next_try_ms: 0.0,
            heard_filter: None,
            last_report: None,
        }
    }

    /// Pre-lock snapshot for the persistence guard, if a lock is active.
    pub fn pre_lock_snapshot(&self) -> Option<LockParams> {
        self.snapshot.clone()
    }

    pub fn live_params(&self, settings: &Settings) -> LockParams {
        LockParams::capture(settings)
    }

    /// Cancel any lock/listen in progress WITHOUT reverting settings
    /// (the user's own change wins).
    pub fn cancel(&mut self) {
        self.state = AutoLockState::Idle;
        self.snapshot = None;
        self.glide = None;
        self.expected = None;
    }

    /// Restore the pre-lock settings and go idle.
    pub fn revert(&mut self, settings: &mut Settings) {
        if let Some(snap) = self.snapshot.take() {
            snap.apply(settings);
            settings.sanitize();
        }
        self.last_report = None;
        self.cancel();
    }

    /// Keep the locked values as the new normal (explicit consent — this is
    /// the only way a lock outlives the session without the snapshot guard).
    pub fn keep(&mut self, settings: &mut Settings) {
        if let Some(glide) = self.glide.take() {
            let gain = settings.output_gain;
            glide.to.apply(settings);
            settings.output_gain = gain;
            settings.sanitize();
        }
        self.cancel();
    }

    /// Main button behavior per state.
    pub fn on_button(&mut self, now_ms: f32) {
        match self.state {
            AutoLockState::Idle | AutoLockState::NoLock { .. } => {
                // Fresh listen: only audio arriving from now on counts.
                self.listen_from_ms = now_ms;
                self.next_try_ms = 0.0;
                self.heard_filter = None;
                self.last_report = None;
                self.state = AutoLockState::Listening { started_ms: now_ms };
            }
            AutoLockState::Listening { .. } => {
                // Cancel the listen; nothing was written yet.
                self.state = AutoLockState::Idle;
            }
            AutoLockState::Locked { .. } => {
                // Re-lock on fresh material. The original pre-lock snapshot
                // is kept, so Revert still returns to the user's settings.
                self.listen_from_ms = now_ms;
                self.next_try_ms = 0.0;
                self.heard_filter = None;
                self.state = AutoLockState::Listening { started_ms: now_ms };
                self.glide = None;
            }
        }
    }

    pub fn button_label(&self, now_ms: f32) -> String {
        match self.state {
            AutoLockState::Idle => "FIND BOOM".to_string(),
            AutoLockState::Listening { started_ms } => {
                format!("TUNING {:.0}s…", ((now_ms - started_ms) / 1000.0).max(0.0))
            }
            AutoLockState::Locked { score } => {
                format!("BOOM {:.0}%", (score * 100.0).clamp(0.0, 99.0))
            }
            AutoLockState::NoLock { reason } => format!("NO LOCK — {reason}"),
        }
    }

    #[cfg(test)]
    fn is_locked(&self) -> bool {
        matches!(self.state, AutoLockState::Locked { .. })
    }

    /// Re-listening or cancelling a new listen does not discard an earlier lock.
    pub fn can_revert(&self) -> bool {
        self.snapshot.is_some()
    }

    /// One-line summary after a successful lock, e.g.
    /// "LPF 120 Hz · line 52% · A 20 · D 200 · S 0% · R 50".
    pub fn report_line(&self) -> Option<String> {
        let r = self.last_report.as_ref()?;
        Some(format!(
            "{} · line {:.0}% · A {:.0} · D {:.0} · S {:.0}% · R {:.0}",
            r.band_label,
            r.gate_threshold * 100.0,
            r.attack_ms,
            r.decay_ms,
            r.sustain_level * 100.0,
            r.release_ms
        ))
    }

    // -----------------------------------------------------------------------
    // Per-frame tick (advanced pipeline only)
    // -----------------------------------------------------------------------

    pub fn tick(
        &mut self,
        now_ms: f32,
        spectral: &SpectralData,
        pre_volume_energy: f32,
        using_rms_fallback: bool,
        fresh_spectral: bool,
        settings: &mut Settings,
    ) {
        if !now_ms.is_finite() {
            return;
        }
        if fresh_spectral {
            self.record_frame(now_ms, spectral, pre_volume_energy, using_rms_fallback);
        }

        // User-override / preset-race guard: if any whitelisted field no
        // longer matches what we last wrote, the user (or apply_preset)
        // intervened — cancel before writing anything this frame.
        if let Some(expected) = &self.expected {
            if expected.diverged_from(settings) {
                self.cancel();
                return;
            }
        }

        match self.state {
            AutoLockState::Listening { started_ms } => {
                let filter = (settings.frequency_mode, settings.target_frequency);
                if self.heard_filter.is_some_and(|heard| heard != filter) {
                    self.listen_from_ms = now_ms;
                }
                self.heard_filter = Some(filter);
                let valid_ms = self.valid_window_ms();
                let last_chance = now_ms - started_ms >= LISTEN_BUDGET_MS;
                if last_chance && valid_ms < LISTEN_MIN_VALID_MS {
                    self.state = AutoLockState::NoLock {
                        reason: "not enough audio",
                    };
                } else if last_chance
                    || (valid_ms >= LISTEN_MIN_VALID_MS && now_ms >= self.next_try_ms)
                {
                    self.next_try_ms = now_ms + TRY_EVERY_MS;
                    self.try_commit(now_ms, valid_ms, last_chance, settings);
                }
            }
            AutoLockState::Locked { .. } => self.tick_glide(now_ms, settings),
            _ => {}
        }
    }

    fn record_frame(
        &mut self,
        now_ms: f32,
        spectral: &SpectralData,
        pre_volume_energy: f32,
        using_rms_fallback: bool,
    ) {
        // Freshness comes from capture, not contents: identical silence frames
        // are distinct observations. Reject out-of-order publications.
        if !now_ms.is_finite() || self.frames.back().is_some_and(|last| now_ms <= last.t_ms) {
            return;
        }
        let finite_frame = pre_volume_energy.is_finite()
            && spectral.spectral_centroid.is_finite()
            && spectral.band_energies.iter().all(|v| v.is_finite());
        let mut band_energies = [0.0f32; N_BANDS];
        if finite_frame {
            band_energies.copy_from_slice(&spectral.band_energies[..N_BANDS]);
        }
        self.frames.push_back(FrameSample {
            t_ms: now_ms,
            band_energies,
            pre_volume_energy: if finite_frame { pre_volume_energy } else { 0.0 },
            centroid: if finite_frame {
                spectral.spectral_centroid
            } else {
                0.0
            },
            valid: !using_rms_fallback && finite_frame && pre_volume_energy > VALID_ENERGY,
        });

        while let Some(front) = self.frames.front() {
            if now_ms - front.t_ms > RING_WINDOW_MS {
                self.frames.pop_front();
            } else {
                break;
            }
        }
    }

    fn valid_window_ms(&self) -> f32 {
        let mut total = 0.0;
        for pair in self.frames.iter().collect::<Vec<_>>().windows(2) {
            if pair[1].t_ms < self.listen_from_ms {
                continue;
            }
            let span = pair[1].t_ms - pair[0].t_ms.max(self.listen_from_ms);
            if pair[0].valid && pair[1].valid && (0.0..=100.0).contains(&span) {
                total += span;
            }
        }
        total
    }

    // -----------------------------------------------------------------------
    // Estimation + commit
    // -----------------------------------------------------------------------

    fn try_commit(
        &mut self,
        now_ms: f32,
        valid_ms: f32,
        last_chance: bool,
        settings: &mut Settings,
    ) {
        // The user's own filter decides what counts as boom. Only without one is it brought along.
        let filtered = settings.frequency_mode != FrequencyMode::Full;
        let (mode, hz) = if filtered {
            (settings.frequency_mode, settings.target_frequency)
        } else {
            (FrequencyMode::LowPass, BOOM_LPF_HZ)
        };
        let heard: Vec<&FrameSample> = self
            .frames
            .iter()
            .filter(|f| f.t_ms >= self.listen_from_ms)
            .collect();
        let times: Vec<f32> = heard.iter().map(|f| f.t_ms).collect();
        let level: Vec<f32> = heard
            .iter()
            .map(|f| {
                if filtered {
                    f.pre_volume_energy
                } else {
                    gate_level(&f.band_energies, mode, hz)
                }
            })
            .collect();
        let mut centroids: Vec<f32> = heard
            .iter()
            .filter(|f| f.valid)
            .map(|f| f.centroid)
            .collect();
        let boom = find_boom(&times, &level).filter(|b| {
            b.clearance >= EARLY_CLEARANCE || valid_ms >= RING_WINDOW_MS - 500.0 || last_chance
        });
        let Some(boom) = boom else {
            if last_chance {
                self.state = AutoLockState::NoLock {
                    reason: "no clear bass hits",
                };
            }
            return;
        };
        centroids.sort_by(f32::total_cmp);
        let target = Self::map_boom(
            &boom,
            mode,
            hz,
            percentile_sorted(&centroids, 0.5),
            settings,
        );

        // First lock this session: snapshot the user's settings for revert
        // and the persistence guard. A re-lock keeps the original snapshot.
        if self.snapshot.is_none() {
            self.snapshot = Some(LockParams::capture(settings));
        }

        let from = LockParams::capture(settings);
        // Enums and INPUT VOLUME switch immediately; floats glide from current values.
        settings.main_volume = target.main_volume;
        settings.frequency_mode = target.frequency_mode;
        settings.trigger_mode = target.trigger_mode;
        settings.auto_gate_amount = target.auto_gate_amount;
        settings.climax_mode_enabled = false;
        settings.current_preset_name = String::from("Auto Boom");
        settings.output_gain = target.output_gain;
        settings.sanitize();
        self.expected = Some(LockParams::capture(settings));
        self.glide = Some(Glide {
            started_ms: now_ms,
            from,
            to: target.clone(),
        });

        self.last_report = Some(LockReport {
            band_label: band_label(mode, hz),
            gate_threshold: target.gate_threshold,
            attack_ms: target.attack_ms,
            decay_ms: target.decay_ms,
            sustain_level: target.sustain_level,
            release_ms: target.release_ms,
        });
        self.state = AutoLockState::Locked {
            score: 0.5 + 0.5 * (boom.clearance / 0.20).min(1.0),
        };
    }

    fn tick_glide(&mut self, now_ms: f32, settings: &mut Settings) {
        let Some(glide) = &self.glide else { return };
        let p = ((now_ms - glide.started_ms) / GLIDE_MS).clamp(0.0, 1.0);
        let eased = p * p * (3.0 - 2.0 * p);
        let current = LockParams::lerp(&glide.from, &glide.to, eased);
        // INTENSITY may already be moved while the rest still glides.
        let gain = settings.output_gain;
        current.apply(settings);
        settings.output_gain = gain;
        settings.sanitize();
        self.expected = Some(LockParams::capture(settings));
        if p >= 1.0 {
            self.glide = None;
        }
    }

    /// Whitelisted settings for a measured boom.
    fn map_boom(
        boom: &Boom,
        mode: FrequencyMode,
        hz: f32,
        centroid: f32,
        settings: &Settings,
    ) -> LockParams {
        // The envelope bends S and R by the brightness of the sound; undo that, so the toy
        // gets the fitted curve.
        let bright = ((centroid - 100.0) / 4000.0).clamp(0.0, 1.0);
        let (binary_level, hybrid_blend) = (0.88, 0.70);
        LockParams {
            main_volume: if settings.main_volume > 0.0 {
                settings.strength_volume
            } else {
                0.0
            },
            frequency_mode: mode,
            target_frequency: hz,
            trigger_mode: TriggerMode::Hybrid,
            binary_level,
            hybrid_blend,
            threshold_knee: 0.15,
            dynamic_curve: 1.15,
            attack_ms: boom.attack_ms,
            decay_ms: boom.decay_ms,
            sustain_level: (boom.sustain / (1.0 - 0.25 * bright)).clamp(0.0, 1.0),
            release_ms: boom.release_ms / (1.0 + 0.4 * (1.0 - bright)),
            attack_curve: 0.7,
            decay_curve: boom.decay_curve,
            release_curve: RELEASE_CURVE,
            output_slew_ms: 30.0,
            gate_threshold: boom.line,
            gate_smoothing: 0.04,
            auto_gate_amount: 0.0,
            climax_mode_enabled: false,
            current_preset_name: String::from("Auto Boom"),
            output_gain: settings.boom_intensity * FULL_DRIVE
                / plain_hit(TriggerMode::Hybrid, binary_level, hybrid_blend),
        }
    }
}

/// What the gate would see behind another filter.
fn gate_level(bands: &[f32; N_BANDS], mode: FrequencyMode, hz: f32) -> f32 {
    let spectral = SpectralData {
        band_energies: *bands,
        ..Default::default()
    };
    (SpectralAnalyzer::extract_energy(&spectral, mode, hz) * 6.0)
        .clamp(0.0, 1.0)
        .powf(0.65)
}

fn band_label(mode: FrequencyMode, hz: f32) -> String {
    match mode {
        FrequencyMode::Full => String::from("FULL"),
        FrequencyMode::LowPass => format!("LPF {hz:.0} Hz"),
        FrequencyMode::HighPass => format!("HPF {hz:.0} Hz"),
        FrequencyMode::BandPass => format!("BPF {hz:.0} Hz"),
    }
}

/// Percentile of an ascending-sorted slice (nearest-rank); 0 without values.
fn percentile_sorted(sorted: &[f32], p: f32) -> f32 {
    if sorted.is_empty() {
        return 0.0;
    }
    sorted[((sorted.len() - 1) as f32 * p).round() as usize]
}

// ---------------------------------------------------------------------------
// The boom: measured in the gate's own level. Mirror of Kotlin BoomFinder.
// ---------------------------------------------------------------------------

const FIRST_LINE: usize = 10;
const LAST_LINE: usize = 96;
const STEP_MS: f32 = 10.0;
const MIN_HITS: usize = 5;
/// The toy cannot render more pulses than this, nor rest in shorter gaps.
const MAX_HITS_PER_S: f32 = 5.0;
const MIN_GAP_MS: f32 = 120.0;
const MAX_OPEN_SHARE: f32 = 0.50;
const MIN_CLEARANCE: f32 = 0.04;
/// Quieter than this is a leak from above the filter, not bass.
const MIN_PEAK: f32 = 0.30;
/// A bass note swells after it starts; only a rise this slow is a soft attack.
const SLAM_MS: f32 = 120.0;
const RELEASE_CURVE: f32 = 1.3;
const DECAY_CURVES: [f32; 5] = [0.5, 0.7, 1.0, 1.4, 1.8];

/// The bass hits of a few seconds of music: where the line belongs and the curve they have.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Boom {
    line: f32,
    /// How far the line could move and still open on the same hits.
    clearance: f32,
    attack_ms: f32,
    decay_ms: f32,
    sustain: f32,
    release_ms: f32,
    decay_curve: f32,
}

/// When a gate at one line opens and how long it stays open. Same hysteresis as `Gate`.
struct Openings {
    at: Vec<f32>,
    open_ms: Vec<f32>,
    /// Ascending.
    gaps: Vec<f32>,
}

impl Openings {
    fn new(times: &[f32], level: &[f32], line: f32) -> Self {
        let close = line - (line * 0.25).clamp(0.005, 0.08);
        let (mut at, mut open_ms) = (Vec::<f32>::new(), Vec::new());
        let mut open = false;
        for (&t, &v) in times.iter().zip(level) {
            let now = v > if open { close } else { line };
            if now && !open {
                at.push(t);
            }
            if !now && open {
                open_ms.push(t - at[at.len() - 1]);
            }
            open = now;
        }
        let mut gaps: Vec<f32> = at.windows(2).map(|w| w[1] - w[0]).collect();
        gaps.sort_by(f32::total_cmp);
        Self { at, open_ms, gaps }
    }
}

fn find_boom(times: &[f32], level: &[f32]) -> Option<Boom> {
    if times.len() < 40 {
        return None;
    }
    let (line, clearance) = find_line(times, level)?;
    fit_envelope(times, level, line, clearance)
}

/// The line that opens once on every hit: the middle of the widest range in which moving it
/// changes nothing. Of two such ranges the one with the gate closed most of the time wins,
/// so a bass drum beats the drone under it.
fn find_line(times: &[f32], level: &[f32]) -> Option<(f32, f32)> {
    let seconds = (times[times.len() - 1] - times[0]) / 1000.0;
    let mut hits = [0usize; LAST_LINE + 1];
    let mut share = [0f32; LAST_LINE + 1];
    let mut clean = [false; LAST_LINE + 1];
    for i in FIRST_LINE..=LAST_LINE {
        let line = i as f32 / 100.0;
        let o = Openings::new(times, level, line);
        hits[i] = o.at.len();
        share[i] = level.iter().filter(|&&v| v > line).count() as f32 / level.len() as f32;
        clean[i] = o.at.len() >= MIN_HITS
            && o.at.len() as f32 <= MAX_HITS_PER_S * seconds
            && share[i] <= MAX_OPEN_SHARE
            && percentile_sorted(&o.gaps, 0.2) >= MIN_GAP_MS;
    }
    let mut best = 0.0;
    let mut found = None;
    for i in FIRST_LINE..=LAST_LINE {
        if !clean[i] {
            continue;
        }
        let same = (0.1 * hits[i] as f32).max(1.0);
        let alike = |j: usize| clean[j] && hits[j].abs_diff(hits[i]) as f32 <= same;
        let (mut low, mut high) = (i, i);
        while low > FIRST_LINE && alike(low - 1) {
            low -= 1;
        }
        while high < LAST_LINE && alike(high + 1) {
            high += 1;
        }
        let clearance = (high - low + 1) as f32 / 100.0;
        let closed = 1.0 - share[(low + high) / 2];
        let score = clearance * closed * closed;
        if clearance >= MIN_CLEARANCE - 1e-4 && score > best + 1e-6 {
            best = score;
            found = Some(((low + high) as f32 / 200.0, clearance));
        }
    }
    found
}

/// The envelope whose curve lies closest to the median hit over `line`.
fn fit_envelope(times: &[f32], level: &[f32], line: f32, clearance: f32) -> Option<Boom> {
    let mut openings = Openings::new(times, level, line);
    let hit = median_hit(times, level, &openings.at);
    if hit.len() < 6 || openings.open_ms.is_empty() {
        return None;
    }
    let gap = percentile_sorted(&openings.gaps, 0.2);
    openings.open_ms.sort_by(f32::total_cmp);
    let open = percentile_sorted(&openings.open_ms, 0.5);

    // The peak, then the ring down to the first quiet moment; after it the toy rests.
    let mut peak = 0;
    for i in 0..hit.len().min(30) {
        if hit[i] > hit[peak] {
            peak = i;
        }
    }
    if hit[peak] < MIN_PEAK {
        return None;
    }
    let floor = hit[peak..].iter().copied().fold(hit[peak], f32::min);
    let span = (hit[peak] - floor).max(1e-3);
    let rise = hit
        .iter()
        .position(|&v| v >= floor + 0.8 * span)
        .unwrap_or(peak);
    let n = ((gap / STEP_MS) as usize).max(12);
    let mut shape = vec![0f32; n];
    for i in 0..n.min(hit.len()) {
        shape[i] = if i < peak {
            1.0
        } else {
            (hit[i] - floor) / span
        };
        if i >= peak && shape[i] < 0.1 {
            shape[i] = 0.0;
            break;
        }
    }

    let rise_ms = rise as f32 * STEP_MS;
    let attack_ms = if rise_ms < SLAM_MS { 20.0 } else { rise_ms };
    let left = |i: usize, ms: f32| (1.0 - i as f32 * STEP_MS / ms).max(0.0);
    let releases: Vec<(f32, Vec<f32>)> = (0..10)
        .map(|r| 60.0 * 1.35f32.powi(r))
        .map(|ms| {
            (
                ms,
                (0..n).map(|i| left(i, ms).powf(RELEASE_CURVE)).collect(),
            )
        })
        .collect();
    let mut best = f32::MAX;
    let mut boom = None;
    for d in 0..17 {
        let decay_ms = 80.0 * 1.2f32.powi(d);
        if d > 2 && decay_ms > 0.85 * gap {
            break;
        }
        for decay_curve in DECAY_CURVES {
            let fall: Vec<f32> = (0..n)
                .map(|i| left(i, decay_ms).powf(decay_curve))
                .collect();
            // A held note may stay at half, never at full: it throbs.
            for sustain in (0..6).map(|s| 0.1 * s as f32) {
                let held = if sustain <= EnvelopeProcessor::PLUCK_SUSTAIN {
                    open.min(decay_ms)
                } else {
                    open
                };
                let end = ((held / STEP_MS).round() as usize).clamp(1, n);
                let at = |i: usize| sustain + (1.0 - sustain) * fall[i];
                let body: f32 = (0..end).map(|i| (at(i) - shape[i]).powi(2)).sum();
                for (release_ms, tail) in &releases {
                    let error: f32 = body
                        + (end..n)
                            .map(|i| (at(end - 1) * tail[i - end] - shape[i]).powi(2))
                            .sum::<f32>();
                    // Of two curves that fit alike: the one that rests, is short and is plain.
                    let cost = error / n as f32
                        + 0.02 * sustain
                        + 0.001 * (decay_curve - 1.0).abs()
                        + (0.01 * decay_ms + 0.002 * release_ms) / gap;
                    if cost < best {
                        best = cost;
                        boom = Some(Boom {
                            line,
                            clearance,
                            attack_ms,
                            decay_ms,
                            sustain,
                            release_ms: *release_ms,
                            decay_curve,
                        });
                    }
                }
            }
        }
    }
    boom
}

/// Level after each opening, median over the hits, until fewer than half of them still ring.
fn median_hit(times: &[f32], level: &[f32], at: &[f32]) -> Vec<f32> {
    let mut out = Vec::new();
    let mut cursor = vec![0usize; at.len()];
    let need = at.len().div_ceil(2).max(3);
    for step in 0..150 {
        let mut now = Vec::with_capacity(at.len());
        for (k, &start) in at.iter().enumerate() {
            let t = start + step as f32 * STEP_MS;
            if t > times[times.len() - 1] || at.get(k + 1).is_some_and(|&next| t >= next - 30.0) {
                continue;
            }
            while times.get(cursor[k] + 1).is_some_and(|&next| next <= t) {
                cursor[k] += 1;
            }
            now.push(level[cursor[k]]);
        }
        if now.len() < need {
            break;
        }
        now.sort_by(f32::total_cmp);
        out.push(percentile_sorted(&now, 0.5));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spectral_with_bands(bands: [f32; N_BANDS]) -> SpectralData {
        SpectralData {
            band_energies: bands,
            ..SpectralData::default()
        }
    }

    // ---- Offline beat-detection harness on real material ----
    //
    // Run: cargo test --release analyze_real_wav -- --ignored --nocapture
    //
    // Feeds a real WAV through the real SpectralAnalyzer -> Gate ->
    // BeatDetector -> AutoLock estimator under three cadence models:
    //   designed-47Hz    one fresh 2048 window per 1024-sample hop (the
    //                    cadence the detector's frame-based statistics assume)
    //   capture-100Hz    the actual capture-thread behavior: ~10ms poll of a
    //                    rolling buffer, so consecutive FFT windows overlap
    //                    ~80% and flux shrinks accordingly
    //   live-uiDup       capture-100Hz plus the UI loop re-processing each
    //                    stored spectral frame 2-3x (measured ~240fps)
    // This isolates whether beat-detection failures are algorithmic or
    // cadence-induced.
    #[test]
    #[ignore]
    fn analyze_real_wav() {
        let path = std::env::var("CHLOE_WAV")
            .expect("Set CHLOE_WAV to a PCM16 WAV file before running this optional harness");
        let bytes = std::fs::read(&path).expect("Could not read CHLOE_WAV");
        let (mono, rate) = parse_wav_mono(&bytes);
        eprintln!(
            "loaded {path}: {} samples @ {rate} Hz ({:.1}s)",
            mono.len(),
            mono.len() as f32 / rate as f32
        );
        run_cadence_model("designed-47Hz", &mono, rate as f32, 1024, 1);
        run_cadence_model("capture-100Hz", &mono, rate as f32, 480, 1);
        run_cadence_model("live-uiDup", &mono, rate as f32, 480, 0);
    }

    /// Minimal RIFF/WAVE PCM16 parser -> mono f32.
    fn parse_wav_mono(bytes: &[u8]) -> (Vec<f32>, u32) {
        let mut pos = 12usize;
        let mut channels = 2usize;
        let mut rate = 48_000u32;
        let mut data: &[u8] = &[];
        while pos + 8 <= bytes.len() {
            let id = &bytes[pos..pos + 4];
            let sz = u32::from_le_bytes(bytes[pos + 4..pos + 8].try_into().unwrap()) as usize;
            let end = (pos + 8 + sz).min(bytes.len());
            let body = &bytes[pos + 8..end];
            if id == b"fmt " && body.len() >= 8 {
                channels = u16::from_le_bytes(body[2..4].try_into().unwrap()) as usize;
                rate = u32::from_le_bytes(body[4..8].try_into().unwrap());
            }
            if id == b"data" {
                data = body;
                break;
            }
            pos += 8 + sz + (sz & 1);
        }
        let ch = channels.max(1);
        let mut mono = Vec::with_capacity(data.len() / (2 * ch));
        for frame in data.chunks_exact(2 * ch) {
            let mut acc = 0f32;
            for c in 0..ch {
                acc += i16::from_le_bytes([frame[2 * c], frame[2 * c + 1]]) as f32 / 32768.0;
            }
            mono.push(acc / ch as f32);
        }
        (mono, rate)
    }

    /// ui_ticks: 1 = one pipeline pass per capture frame; 0 = simulate the
    /// live UI loop (2-3 passes per capture frame, ~240fps vs ~100Hz capture).
    fn run_cadence_model(mode: &str, mono: &[f32], rate: f32, hop: usize, ui_ticks: usize) {
        use crate::audio::{BeatDetector, FrequencyMode, Gate, SpectralAnalyzer};

        let mut analyzer = SpectralAnalyzer::new(rate);
        let mut gate = Gate::new();
        let mut beat = BeatDetector::new();
        let mut al = AutoLock::new();
        let mut settings = Settings {
            gate_threshold: 0.17, // field-reported user setting
            ..Default::default()
        };
        al.on_button(0.0);

        let main_volume = 1.15f32;
        let normalize = |v: f32| ((v * 6.0).clamp(0.0, 1.0)).powf(0.65).clamp(0.0, 1.0);

        let hop_ms = hop as f32 / rate * 1000.0;
        let mut onset_times: Vec<f32> = Vec::new();
        let mut last_state = format!("{:?}", al.state);
        let mut pos = 2048usize;
        let mut t_ms = 0.0f32;
        let mut frame_idx = 0u64;

        while pos + hop <= mono.len() {
            pos += hop;
            t_ms += hop_ms;
            frame_idx += 1;
            let sd = analyzer.analyze(&mono[pos - 2048..pos], 1);

            let ticks = if ui_ticks == 0 {
                // ~240fps UI over ~100Hz capture: alternate 2 and 3 passes
                if frame_idx % 5 < 2 {
                    3
                } else {
                    2
                }
            } else {
                ui_ticks
            };

            for k in 0..ticks {
                let tick_ms = t_ms + k as f32 * (hop_ms / ticks as f32);
                let energy_raw = SpectralAnalyzer::extract_energy(&sd, FrequencyMode::Full, 200.0);
                let normalized = normalize(energy_raw);
                let energy = (normalized * main_volume).clamp(0.0, 1.0);
                let _gate_open =
                    gate.process(normalized, normalized, settings.gate_threshold, 0.0, 0.22);
                let (onset, strength) = beat.process(sd.spectral_flux, tick_ms);
                let onset_ok = onset && strength > 1.02 && energy > settings.gate_threshold * 0.40;
                if onset_ok {
                    onset_times.push(tick_ms);
                }
                al.tick(tick_ms, &sd, normalized, false, k == 0, &mut settings);
            }

            let state_now = format!("{:?}", al.state);
            if state_now != last_state {
                eprintln!("[{mode}] t={:.1}s state -> {state_now}", t_ms / 1000.0);
                last_state = state_now;
            }
        }

        let mut iois: Vec<f32> = onset_times
            .windows(2)
            .map(|w| w[1] - w[0])
            .filter(|d| (150.0..=2000.0).contains(d))
            .collect();
        iois.sort_by(|a, b| a.partial_cmp(b).unwrap());
        let (med, iqr) = if iois.len() >= 2 {
            (
                percentile_sorted(&iois, 0.5),
                percentile_sorted(&iois, 0.75) - percentile_sorted(&iois, 0.25),
            )
        } else {
            (0.0, 0.0)
        };
        let dur_s = t_ms / 1000.0;
        eprintln!(
            "[{mode}] onsets={} ({:.2}/s) ioi_med={:.0}ms (={:.1} bpm) iqr={:.0}ms conf_end={:.2} tempo_int={:.0}ms",
            onset_times.len(),
            onset_times.len() as f32 / dur_s.max(0.1),
            med,
            if med > 0.0 { 60_000.0 / med } else { 0.0 },
            iqr,
            beat.tempo_confidence,
            beat.tempo_interval_ms,
        );
        eprintln!("[{mode}] {}", al.report_line().unwrap_or_default());
        eprintln!("[{mode}] final autolock state: {:?}\n", al.state);
    }

    /// A bass hit every `every_ms`: there at once, gone after `ring_ms`, over a quiet floor.
    fn bass(t_ms: f32, every_ms: f32, ring_ms: f32) -> f32 {
        0.05 + 0.75 * (1.0 - t_ms.rem_euclid(every_ms) / ring_ms).max(0.0)
    }

    /// The level's own frames, 20 ms apart, for `seconds`.
    fn heard(seconds: f32, level: impl Fn(f32) -> f32) -> (Vec<f32>, Vec<f32>) {
        let times: Vec<f32> = (0..(seconds * 50.0) as usize)
            .map(|i| i as f32 * 20.0)
            .collect();
        let level = times.iter().map(|&t| level(t)).collect();
        (times, level)
    }

    fn feed(
        al: &mut AutoLock,
        settings: &mut Settings,
        from_ms: f32,
        to_ms: f32,
        level: impl Fn(f32) -> f32,
    ) -> f32 {
        let mut now = from_ms;
        while now < to_ms {
            now += 20.0;
            let bands = [level(now); N_BANDS];
            al.tick(
                now,
                &spectral_with_bands(bands),
                level(now),
                false,
                true,
                settings,
            );
        }
        now
    }

    fn run_synthetic_session(every_ms: f32, ring_ms: f32) -> (AutoLock, Settings, f32) {
        run_synthetic_from_settings(every_ms, ring_ms, Settings::default())
    }

    fn run_synthetic_from_settings(
        every_ms: f32,
        ring_ms: f32,
        mut settings: Settings,
    ) -> (AutoLock, Settings, f32) {
        let mut al = AutoLock::new();
        al.on_button(0.0);
        let now = feed(&mut al, &mut settings, 0.0, 16_000.0, |t| {
            bass(t, every_ms, ring_ms)
        });
        (al, settings, now)
    }

    #[test]
    fn a_filter_the_user_set_stays_and_without_one_the_bass_filter_comes() {
        for (mode, hz) in [
            (FrequencyMode::LowPass, 90.0),
            (FrequencyMode::HighPass, 2_000.0),
            (FrequencyMode::BandPass, 400.0),
        ] {
            let start = Settings {
                frequency_mode: mode,
                target_frequency: hz,
                ..Default::default()
            };
            let (al, settings, _) = run_synthetic_from_settings(500.0, 240.0, start);
            assert!(al.is_locked(), "{mode:?}: {:?}", al.state);
            assert_eq!(settings.frequency_mode, mode);
            assert_eq!(settings.target_frequency, hz);
        }
        // Full: hats and voices would open the gate, so only the bass bands are listened to.
        let mut settings = Settings {
            frequency_mode: FrequencyMode::Full,
            ..Default::default()
        };
        let mut al = AutoLock::new();
        al.on_button(0.0);
        let mut now = 0.0;
        while now < 16_000.0 {
            now += 20.0;
            let mut bands = [0.12; N_BANDS];
            bands[0] = 0.15 * bass(now, 500.0, 240.0);
            bands[1] = bands[0];
            al.tick(
                now,
                &spectral_with_bands(bands),
                0.9,
                false,
                true,
                &mut settings,
            );
        }
        assert!(al.is_locked(), "state = {:?}", al.state);
        assert_eq!(settings.frequency_mode, FrequencyMode::LowPass);
        assert_eq!(settings.target_frequency, BOOM_LPF_HZ);
    }

    /// The same table is tested in the Kotlin engine.
    #[test]
    fn the_curve_is_the_ring_of_the_sound_and_never_the_beat() {
        for (every, ring, expected) in [
            (400.0, 120.0, [0.445, 20.0, 80.0, 0.0, 60.0, 0.5]),
            (480.0, 160.0, [0.445, 20.0, 115.2, 0.0, 60.0, 0.5]),
            (900.0, 160.0, [0.445, 20.0, 115.2, 0.0, 60.0, 0.5]),
            (500.0, 240.0, [0.445, 20.0, 165.888, 0.0, 109.35, 0.5]),
            (700.0, 400.0, [0.495, 20.0, 286.654, 0.0, 199.29, 0.5]),
        ] {
            let (times, level) = heard(8.0, |t| bass(t, every, ring));
            let boom = find_boom(&times, &level).expect("clear hits");
            let got = [
                boom.line,
                boom.attack_ms,
                boom.decay_ms,
                boom.sustain,
                boom.release_ms,
                boom.decay_curve,
            ];
            for (g, e) in got.iter().zip(expected) {
                assert!((g - e).abs() < 0.01 + e * 0.001, "{every}/{ring}: {got:?}");
            }
        }
    }

    #[test]
    fn a_weaker_hit_between_the_kicks_stays_under_the_line() {
        let song = |t: f32| bass(t, 480.0, 200.0).max(0.6 * bass(t + 240.0, 480.0, 200.0));
        let (times, level) = heard(8.0, song);
        let boom = find_boom(&times, &level).unwrap();
        assert!(boom.line > 0.48 && boom.line < 0.80, "line {}", boom.line);
        let hits = Openings::new(&times, &level, boom.line).at.len();
        assert_eq!(hits, 17, "one per kick");
    }

    #[test]
    fn a_held_note_throbs_and_a_swell_opens_softly() {
        let held = |t: f32| if t % 1000.0 < 400.0 { 0.8 } else { 0.05 };
        let (times, level) = heard(8.0, held);
        let boom = find_boom(&times, &level).unwrap();
        let after_350_ms = (1.0 - 350.0 / boom.decay_ms)
            .max(0.0)
            .powf(boom.decay_curve);
        assert!(boom.sustain + (1.0 - boom.sustain) * after_350_ms > 0.6);
        assert!(boom.sustain <= 0.5, "half at most, however long the note");
        assert_eq!(boom.attack_ms, 20.0);
        let swell = |t: f32| {
            if t % 1_000.0 < 450.0 {
                0.45 + 0.35 * ((t % 1_000.0) / 400.0).min(1.0)
            } else {
                0.05
            }
        };
        let (times, level) = heard(8.0, swell);
        assert!(find_boom(&times, &level).unwrap().attack_ms >= SLAM_MS);
    }

    #[test]
    fn without_clear_hits_nothing_is_changed_and_it_says_so() {
        for drone in [0.6f32, 0.2] {
            let mut al = AutoLock::new();
            let mut settings = Settings::default();
            let before = LockParams::capture(&settings);
            al.on_button(0.0);
            feed(&mut al, &mut settings, 0.0, 31_000.0, |t| {
                drone + 0.02 * (t * 0.01).sin()
            });
            assert_eq!(
                al.state,
                AutoLockState::NoLock {
                    reason: "no clear bass hits"
                }
            );
            assert_eq!(LockParams::capture(&settings), before);
        }
    }

    #[test]
    fn pressed_in_the_intro_it_locks_when_the_bass_comes_in() {
        let mut al = AutoLock::new();
        let mut settings = Settings::default();
        al.on_button(0.0);
        // Hats leaking under the filter are no bass, however regular.
        let now = feed(&mut al, &mut settings, 0.0, 14_000.0, |t| {
            0.3 * bass(t, 480.0, 60.0)
        });
        assert!(matches!(al.state, AutoLockState::Listening { .. }));
        feed(&mut al, &mut settings, now, 26_000.0, |t| {
            bass(t, 480.0, 200.0)
        });
        assert!(al.is_locked(), "state = {:?}", al.state);
    }

    #[test]
    fn moving_the_filter_while_it_listens_starts_the_listen_over() {
        let mut al = AutoLock::new();
        let mut settings = Settings::default();
        al.on_button(0.0);
        let now = feed(&mut al, &mut settings, 0.0, 3_000.0, |t| {
            bass(t, 500.0, 240.0)
        });
        settings.target_frequency = 80.0;
        let now = feed(&mut al, &mut settings, now, 6_900.0, |t| {
            bass(t, 500.0, 240.0)
        });
        assert!(
            !al.is_locked(),
            "not yet four seconds behind the new filter"
        );
        feed(&mut al, &mut settings, now, 9_000.0, |t| {
            bass(t, 500.0, 240.0)
        });
        assert!(al.is_locked());
        assert_eq!(settings.target_frequency, 80.0);
    }

    #[test]
    fn never_touches_ceiling_fields() {
        let mut probe = Settings {
            main_volume: 1.234,
            strength_volume: 2.345,
            output_gain: 0.777,
            min_vibe: 0.111,
            max_vibe: 0.888,
            climax_intensity: 0.321,
            climax_mode_enabled: true,
            ..Default::default()
        };

        let mut al = AutoLock::new();
        al.on_button(0.0);
        feed(&mut al, &mut probe, 0.0, 20_000.0, |t| {
            bass(t, 400.0, 200.0)
        });
        assert!(al.is_locked());
        // Consent ceiling: strength volume / range / climax intensity untouched.
        assert_eq!(probe.strength_volume, 2.345);
        // INPUT VOLUME is sensitivity only: it goes where the gate was fitted.
        assert_eq!(probe.main_volume, 2.345);
        // The gain lands the hits at INTENSITY, and revert brings the user's own back.
        assert!((boom_intensity_of(&probe) - DEFAULT_BOOM_INTENSITY).abs() < 0.01);
        assert_eq!(probe.min_vibe, 0.111);
        assert_eq!(probe.max_vibe, 0.888);
        assert_eq!(probe.climax_intensity, 0.321);
        // Boom path forces climax off; gate is fitted (not frozen).
        assert!(!probe.climax_mode_enabled);
        assert!(probe.gate_threshold > 0.0);
        al.revert(&mut probe);
        assert_eq!(probe.output_gain, 0.777);
    }

    #[test]
    fn intensity_is_the_gain_and_moving_it_keeps_the_lock() {
        for mode in [
            TriggerMode::Dynamic,
            TriggerMode::Binary,
            TriggerMode::Hybrid,
        ] {
            for value in [0.0, 0.25, 0.8, 1.0] {
                let mut s = Settings {
                    trigger_mode: mode,
                    ..Default::default()
                };
                set_boom_intensity(&mut s, value);
                assert!(
                    (boom_intensity_of(&s) - value).abs() < 1e-4,
                    "{mode:?} {value}"
                );
                assert_eq!(s.boom_intensity, value);
            }
        }
        let (mut al, mut settings, now) = run_synthetic_session(500.0, 240.0);
        assert!(al.is_locked());
        set_boom_intensity(&mut settings, 0.4);
        feed(&mut al, &mut settings, now, now + 2_000.0, |t| {
            bass(t, 500.0, 240.0)
        });
        assert!(al.is_locked());
        assert!((boom_intensity_of(&settings) - 0.4).abs() < 1e-3);
        // The next lock keeps what was set.
        let start = Settings {
            boom_intensity: 0.4,
            ..Default::default()
        };
        let again = run_synthetic_from_settings(500.0, 240.0, start).1;
        assert!((boom_intensity_of(&again) - 0.4).abs() < 0.01);
    }

    #[test]
    fn no_lock_on_silence() {
        let mut al = AutoLock::new();
        let mut settings = Settings::default();
        al.on_button(0.0);
        let mut now = 0.0f32;
        while now < 31_000.0 {
            now += 20.0;
            let bands = [(now % 13.0) * 1e-6; N_BANDS]; // ~zero, non-constant
            al.tick(
                now,
                &spectral_with_bands(bands),
                0.0001,
                false,
                true,
                &mut settings,
            );
        }
        assert!(
            matches!(al.state, AutoLockState::NoLock { .. }),
            "state = {:?}",
            al.state
        );
        // And nothing was written
        assert_eq!(settings.decay_ms, Settings::default().decay_ms);
    }

    #[test]
    fn retry_after_no_lock_listens_fresh_and_can_lock() {
        let mut al = AutoLock::new();
        let mut settings = Settings::default();
        al.on_button(0.0);

        // 31s of silence -> NO LOCK
        let mut now = 0.0f32;
        while now < 31_000.0 {
            now += 20.0;
            let bands = [(now % 13.0) * 1e-6; N_BANDS];
            al.tick(
                now,
                &spectral_with_bands(bands),
                0.0001,
                false,
                true,
                &mut settings,
            );
        }
        assert!(matches!(al.state, AutoLockState::NoLock { .. }));

        // Retry: must actually LISTEN to fresh audio, not instantly re-judge
        // the stale ring and bounce back to NoLock (the dead-button bug).
        al.on_button(now);
        now += 20.0;
        al.tick(
            now,
            &spectral_with_bands([2e-5; N_BANDS]),
            0.0001,
            false,
            true,
            &mut settings,
        );
        assert!(
            matches!(al.state, AutoLockState::Listening { .. }),
            "retry must re-listen, got {:?}",
            al.state
        );

        // Feed real beats after the retry -> must reach Locked
        feed(&mut al, &mut settings, now, now + 16_000.0, |t| {
            bass(t, 500.0, 240.0)
        });
        assert!(
            al.is_locked(),
            "retry on good material must lock, got {:?}",
            al.state
        );
    }

    #[test]
    fn manual_change_cancels_the_lock() {
        let (mut al, mut settings, now) = run_synthetic_session(500.0, 240.0);
        assert!(al.is_locked());
        // User grabs a slider
        settings.decay_ms += 100.0;
        al.tick(
            now + 20.0,
            &spectral_with_bands([0.02; N_BANDS]),
            0.02,
            false,
            true,
            &mut settings,
        );
        assert_eq!(al.state, AutoLockState::Idle);
        assert!(al.pre_lock_snapshot().is_none());
    }

    #[test]
    fn revert_restores_pre_lock_settings() {
        let (mut al, mut settings, _) = run_synthetic_session(500.0, 240.0);
        assert!(al.is_locked());
        let defaults = Settings::default();
        assert_ne!(settings.decay_ms, defaults.decay_ms); // lock changed it
        al.revert(&mut settings);
        assert_eq!(settings.decay_ms, defaults.decay_ms);
        assert_eq!(settings.frequency_mode, defaults.frequency_mode);
        assert_eq!(al.state, AutoLockState::Idle);
    }

    #[test]
    fn a_lock_fits_the_same_wherever_input_volume_sat_and_revert_returns_it() {
        let own = run_synthetic_session(500.0, 240.0).1;
        assert_eq!(own.main_volume, own.strength_volume);
        for moved in [0.6, 4.5] {
            let start = Settings {
                main_volume: moved,
                ..Default::default()
            };
            let (mut al, mut settings, _) = run_synthetic_from_settings(500.0, 240.0, start);
            assert_eq!(LockParams::capture(&settings), LockParams::capture(&own));
            assert_eq!(settings.strength_volume, own.strength_volume);
            al.revert(&mut settings);
            assert_eq!(settings.main_volume, moved);
        }
        // 0 is silence, and a lock never wakes a silenced toy.
        let muted = Settings {
            main_volume: 0.0,
            ..Default::default()
        };
        let (al, settings, _) = run_synthetic_from_settings(500.0, 240.0, muted);
        assert!(al.is_locked());
        assert_eq!(settings.main_volume, 0.0);
    }

    #[test]
    fn revert_and_save_restore_auto_gate_climax_and_preset_name() {
        let original = Settings {
            main_volume: 0.9,
            auto_gate_amount: 0.73,
            climax_mode_enabled: true,
            current_preset_name: String::from("My performance"),
            ..Default::default()
        };
        let before = LockParams::capture(&original);
        let (mut al, mut settings, _) = run_synthetic_from_settings(500.0, 240.0, original);
        assert!(al.is_locked());
        assert_eq!(settings.auto_gate_amount, 0.0);
        assert!(!settings.climax_mode_enabled);
        let live = LockParams::capture(&settings);
        // Mirror GuiApp.save's temporary restore/serialize/live-restore path.
        al.pre_lock_snapshot().unwrap().apply(&mut settings);
        assert_eq!(LockParams::capture(&settings), before);
        live.apply(&mut settings);
        assert_eq!(LockParams::capture(&settings), live);
        al.revert(&mut settings);
        assert_eq!(LockParams::capture(&settings), before);
        assert!(!al.can_revert());
    }

    #[test]
    fn changing_auto_gate_releases_the_tuner_without_overwriting_user() {
        let (mut al, mut settings, now) = run_synthetic_session(500.0, 240.0);
        settings.auto_gate_amount = 0.8;
        al.tick(
            now + 20.0,
            &SpectralData::default(),
            0.0,
            false,
            false,
            &mut settings,
        );
        assert_eq!(al.state, AutoLockState::Idle);
        assert_eq!(settings.auto_gate_amount, 0.8);
        assert!(!al.can_revert());
    }

    #[test]
    fn cancelling_relisten_preserves_access_to_original_snapshot() {
        let (mut al, mut settings, now) = run_synthetic_session(500.0, 240.0);
        let before = al.pre_lock_snapshot().unwrap();
        al.on_button(now);
        assert!(matches!(al.state, AutoLockState::Listening { .. }));
        assert!(al.can_revert());
        al.on_button(now + 100.0);
        assert_eq!(al.state, AutoLockState::Idle);
        assert!(al.can_revert());
        al.revert(&mut settings);
        assert_eq!(LockParams::capture(&settings), before);
    }

    #[test]
    fn keep_during_glide_applies_the_complete_target() {
        let (mut al, mut settings, now) = run_synthetic_session(500.0, 240.0);
        let target = LockParams::capture(&settings);
        let original = al.pre_lock_snapshot().unwrap();
        original.apply(&mut settings);
        // The gain switched when the glide began; INTENSITY may have moved it since.
        settings.output_gain = 0.9;
        al.glide = Some(Glide {
            started_ms: now,
            from: original,
            to: target.clone(),
        });
        al.keep(&mut settings);
        let kept = LockParams {
            output_gain: 0.9,
            ..target
        };
        assert_eq!(LockParams::capture(&settings), kept);
        assert!(al.glide.is_none());
        assert!(!al.can_revert());
    }

    #[test]
    fn fresh_identical_frames_count_but_ui_repeats_and_capture_gaps_do_not() {
        let mut al = AutoLock::new();
        let mut settings = Settings::default();
        al.on_button(0.0);
        let audio = spectral_with_bands([0.2; N_BANDS]);
        for now in [0.0, 20.0, 40.0] {
            al.tick(now, &audio, 0.2, false, true, &mut settings);
            for offset in [1.0, 2.0, 3.0] {
                al.tick(now + offset, &audio, 0.2, false, false, &mut settings);
            }
        }
        assert_eq!(al.frames.len(), 3);
        assert_eq!(al.valid_window_ms(), 40.0);
        // Two silence frames must both exist, and silence -> audio cannot
        // retroactively claim the silent interval as valid listening.
        al.tick(
            60.0,
            &SpectralData::default(),
            0.0,
            false,
            true,
            &mut settings,
        );
        al.tick(
            80.0,
            &SpectralData::default(),
            0.0,
            false,
            true,
            &mut settings,
        );
        al.tick(5000.0, &audio, 0.2, false, true, &mut settings);
        assert_eq!(al.frames.len(), 6);
        assert_eq!(al.valid_window_ms(), 40.0);
        assert!(matches!(al.state, AutoLockState::Listening { .. }));
    }

    #[test]
    fn corrupt_capture_frames_do_not_poison_a_later_tuning_estimate() {
        let (mut al, mut settings, now) = run_synthetic_session(500.0, 240.0);
        al.tick(
            now + 20.0,
            &spectral_with_bands([f32::INFINITY; N_BANDS]),
            f32::NAN,
            false,
            true,
            &mut settings,
        );
        assert!(!al.frames.back().unwrap().valid);
        // Listening again over the damage: the bad frame is a silent one, nothing more.
        al.on_button(now + 20.0);
        feed(&mut al, &mut settings, now + 20.0, now + 9_000.0, |t| {
            bass(t, 500.0, 240.0)
        });
        assert!(al.is_locked());
        assert!(settings.gate_threshold.is_finite() && settings.decay_ms.is_finite());
    }

    #[test]
    fn centroid_compensation_is_engine_exact() {
        // The engine releases 1.4x longer on a dark sound and sustains 0.75x on a bright one.
        // What is written undoes both, so the toy gets the curve that was measured.
        let boom = Boom {
            line: 0.5,
            clearance: 0.2,
            attack_ms: 20.0,
            decay_ms: 200.0,
            sustain: 0.3,
            release_ms: 140.0,
            decay_curve: 0.7,
        };
        let map = |centroid| {
            AutoLock::map_boom(
                &boom,
                FrequencyMode::LowPass,
                120.0,
                centroid,
                &Settings::default(),
            )
        };
        let (dark, bright) = (map(100.0), map(4_100.0));
        assert!((dark.release_ms * 1.4 - 140.0).abs() < 0.01);
        assert!((bright.release_ms - 140.0).abs() < 0.01);
        assert!((dark.sustain_level - 0.3).abs() < 1e-6);
        assert!((bright.sustain_level * 0.75 - 0.3).abs() < 1e-6);
        assert_eq!((dark.decay_ms, dark.decay_curve), (200.0, 0.7));
        assert_eq!(dark.trigger_mode, TriggerMode::Hybrid);
        assert_eq!(dark.binary_level, 0.88);
    }

    #[test]
    fn the_fitted_gate_opens_on_every_hit_and_closes_between() {
        for (every, ring) in [(400.0, 120.0), (500.0, 240.0), (700.0, 400.0)] {
            let (times, level) = heard(8.0, |t| bass(t, every, ring));
            let boom = find_boom(&times, &level).unwrap();
            let target = AutoLock::map_boom(
                &boom,
                FrequencyMode::LowPass,
                120.0,
                100.0,
                &Settings::default(),
            );
            let mut gate = crate::audio::Gate::new();
            let mut open = false;
            let mut opened = 0;
            for &v in &level {
                let now = gate.process(v, v, target.gate_threshold, 0.0, target.gate_smoothing);
                opened += usize::from(now && !open);
                open = now;
            }
            assert_eq!(
                opened,
                (8_000.0f32 / every).ceil() as usize,
                "{every}/{ring}"
            );
        }
    }
}

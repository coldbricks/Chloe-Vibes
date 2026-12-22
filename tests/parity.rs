// ==========================================================================
// parity.rs -- Golden-file parity test harness
//
// Runs the complete Rust signal chain over a deterministic synthetic PCM
// buffer and emits, per frame, the envelope + climax + raw motor2 outputs
// AND the mapped device outputs (after the shared output stage). The Kotlin
// side (android/app/src/test/.../ParityTest.kt) generates the same PCM with
// the same formula, runs the same chain + the same shared map, and asserts
// every column matches this CSV within a small epsilon.
//
// The chain is run once per SCENARIO (see SCENARIOS below). Each scenario
// varies a few parameters (trigger mode, sustain level, climax pattern) so
// the golden exercises Dynamic/Binary/Hybrid triggers, Wave/Stairs/Surge
// climax patterns, and a high sustain level that pushes the sustain
// modulation into its clamp region. The mapped columns exercise the shared
// `map_output` (range mapping + gain + silence-zero), which is the output
// stage that previously diverged between platforms.
//
// If the two sides drift (someone edits one and forgets the other),
// the CI parity test will fail and surface the regression immediately.
//
// Synthetic signal formula (must match Kotlin side byte-for-byte):
//
//   for sample i in [0, N):
//     t = i / SAMPLE_RATE
//     sig = 0.05                                       // DC offset
//         + 0.50 * sin(2π * 100  * t)                   // bass sine
//         + 0.30 * sin(2π * 1000 * t)                   // mid sine
//         + drum_hit(t)                                 // transient
//         + noise(i)                                    // LCG noise
//     window = hann_envelope(t, DURATION)               // 50ms fades
//     pcm[i] = sig * window
//
//   drum_hit(t):
//     let T = floor(t / 0.5) * 0.5    // trigger at t = 0, 0.5, 1.0, ...
//     let u = t - T                    // time since last trigger
//     if u < 0.05: 0.6 * exp(-u / 0.010)  // 50ms window, 10ms tau
//     else:        0
//
//   noise(i):
//     LCG state_{i+1} = (state_i * 1664525 + 1013904223) mod 2^32
//     return ((state_i >> 8) / 2^24 - 0.5) * 0.04       // ±0.02 RMS-ish
//     seed = 0x51ED_5EED
//
// Fixed preset parameters are committed in this file (see TestPreset); the
// per-scenario overrides are in SCENARIOS. The output is fully
// deterministic given the input.
// ==========================================================================

use chloe_vibes::audio::{
    map_output, BeatDetector, ClimaxEngine, ClimaxPattern, EnvelopeProcessor, EnvelopeState,
    FrequencyMode, Gate, SpectralAnalyzer, TriggerMode, FFT_SIZE,
};
use std::f32::consts::TAU;
use std::fs;
use std::path::PathBuf;
use std::time::{Duration, Instant};

// ---------------------------------------------------------------------------
// Synthetic PCM generation
// ---------------------------------------------------------------------------

const SAMPLE_RATE: f32 = 48_000.0;
const DURATION_SEC: f32 = 10.0;
const TOTAL_SAMPLES: usize = (SAMPLE_RATE as usize) * (DURATION_SEC as usize);
const FRAME_SIZE: usize = 1024;
const LCG_SEED: u32 = 0x51ED_5EED;

/// 32-bit linear congruential generator (Numerical Recipes constants).
/// Must match Kotlin side exactly: returns (state, value).
/// state update is unsigned 32-bit wrap; value is centered at 0 with
/// amplitude ~±0.02.
fn lcg_step(state: u32) -> (u32, f32) {
    let next = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
    let unit = ((next >> 8) as f32) / ((1u32 << 24) as f32);
    let noise = (unit - 0.5) * 0.04;
    (next, noise)
}

/// Drum-hit shape: 50ms exponential decay at 0.6 peak, retriggering at 2 Hz.
fn drum_hit(t: f32) -> f32 {
    let period = 0.5_f32;
    let trigger = (t / period).floor() * period;
    let u = t - trigger;
    if u < 0.05 {
        0.6 * (-u / 0.010).exp()
    } else {
        0.0
    }
}

/// Raised-cosine fade-in/fade-out envelope (50ms each end).
/// Avoids a click at sample 0 / the last sample.
fn hann_envelope(t: f32, duration: f32) -> f32 {
    let fade = 0.050_f32;
    if t < fade {
        0.5 * (1.0 - (std::f32::consts::PI * t / fade).cos())
    } else if t > duration - fade {
        let u = (duration - t) / fade;
        0.5 * (1.0 - (std::f32::consts::PI * u).cos())
    } else {
        1.0
    }
}

/// Generate the whole 10-second mono PCM buffer.
fn generate_pcm() -> Vec<f32> {
    let mut pcm = vec![0.0f32; TOTAL_SAMPLES];
    let mut state: u32 = LCG_SEED;
    for (i, sample) in pcm.iter_mut().enumerate() {
        let (next, noise) = lcg_step(state);
        state = next;
        let t = i as f32 / SAMPLE_RATE;
        let sig = 0.05
            + 0.50 * (TAU * 100.0 * t).sin()
            + 0.30 * (TAU * 1000.0 * t).sin()
            + drum_hit(t)
            + noise;
        *sample = sig * hann_envelope(t, DURATION_SEC);
    }
    pcm
}

// ---------------------------------------------------------------------------
// Fixed test preset parameters.  Changing these invalidates the golden file.
// Matches the values committed in the Kotlin ParityTest.
// Per-scenario overrides (trigger mode, sustain level, climax pattern) live
// in SCENARIOS below.
// ---------------------------------------------------------------------------

struct TestPreset;

impl TestPreset {
    // Gate
    const GATE_THRESHOLD: f32 = 0.02;
    const GATE_AUTO_AMOUNT: f32 = 0.0; // auto-gate OFF for determinism
    const GATE_SMOOTHING: f32 = 0.0;

    // Envelope (drive)
    const THRESHOLD: f32 = 0.02;
    const THRESHOLD_KNEE: f32 = 0.0;
    const DYNAMIC_CURVE: f32 = 1.0;
    const BINARY_LEVEL: f32 = 1.0;
    const HYBRID_BLEND: f32 = 0.5;
    const ATTACK_MS: f32 = 20.0; // <50 → fast-path (Attack skipped)
    const DECAY_MS: f32 = 120.0;
    const RELEASE_MS: f32 = 180.0;
    const ATTACK_CURVE: f32 = 1.0;
    const DECAY_CURVE: f32 = 1.0;
    const RELEASE_CURVE: f32 = 1.0;

    // Climax
    const CLIMAX_ENABLED: bool = true;
    const CLIMAX_INTENSITY: f32 = 0.5;
    const CLIMAX_BUILD_UP_MS: f32 = 8_000.0; // minimum cycle length
    const CLIMAX_TEASE_RATIO: f32 = 0.25;
    const CLIMAX_TEASE_DROP: f32 = 0.4;
    const CLIMAX_SURGE_BOOST: f32 = 0.6;
    const CLIMAX_PULSE_DEPTH: f32 = 0.2;

    // Frequency extraction
    const FREQ_MODE: FrequencyMode = FrequencyMode::Full;
    const FREQ_TARGET: f32 = 1000.0;

    // Output stage (shared map_output). Non-trivial range + gain so the
    // mapped columns actually exercise the mapping, not an identity.
    const MIN_VIBE: f32 = 0.1;
    const MAX_VIBE: f32 = 0.9;
    const OUTPUT_GAIN: f32 = 1.2;
}

/// A scenario varies the handful of parameters that select distinct code
/// paths in the engine. Everything else comes from TestPreset.
struct Scenario {
    label: &'static str,
    trigger_mode: TriggerMode,
    sustain_level: f32,
    climax_pattern: ClimaxPattern,
}

/// Coverage matrix. Order is significant — the golden stores rows in this
/// order. The Kotlin side iterates the identical list.
const SCENARIOS: &[Scenario] = &[
    // Baseline: Dynamic trigger, Wave climax, mid sustain.
    Scenario {
        label: "dynamic_wave",
        trigger_mode: TriggerMode::Dynamic,
        sustain_level: 0.5,
        climax_pattern: ClimaxPattern::Wave,
    },
    // Binary trigger path (fixed on/off level).
    Scenario {
        label: "binary_wave",
        trigger_mode: TriggerMode::Binary,
        sustain_level: 0.5,
        climax_pattern: ClimaxPattern::Wave,
    },
    // Hybrid trigger path (blend of dynamic and binary).
    Scenario {
        label: "hybrid_wave",
        trigger_mode: TriggerMode::Hybrid,
        sustain_level: 0.5,
        climax_pattern: ClimaxPattern::Wave,
    },
    // High sustain pushes sustain_level * modulation past 1.0, exercising the
    // Sustain-stage clamp where Rust and Kotlin previously diverged.
    Scenario {
        label: "dynamic_highsustain",
        trigger_mode: TriggerMode::Dynamic,
        sustain_level: 0.9,
        climax_pattern: ClimaxPattern::Wave,
    },
    // Stairs climax pattern (stepped escalation).
    Scenario {
        label: "dynamic_stairs",
        trigger_mode: TriggerMode::Dynamic,
        sustain_level: 0.5,
        climax_pattern: ClimaxPattern::Stairs,
    },
    // Surge climax pattern (aggressive final-third ramp).
    Scenario {
        label: "dynamic_surge",
        trigger_mode: TriggerMode::Dynamic,
        sustain_level: 0.5,
        climax_pattern: ClimaxPattern::Surge,
    },
];

/// Per-frame outputs recorded to the golden.
struct FrameOut {
    envelope: f32,
    climax: f32,
    motor2_shaped: f32,
    motor1_out: f32,
    motor2_out: f32,
}

// ---------------------------------------------------------------------------
// Run the signal chain for one scenario; return per-frame outputs including
// the shared output-stage mapping for both motors.
// ---------------------------------------------------------------------------

fn run_chain(pcm: &[f32], scenario: &Scenario) -> Vec<FrameOut> {
    run_chain_measured(pcm, scenario, None, FRAME_SIZE)
}

fn run_chain_measured(
    pcm: &[f32],
    scenario: &Scenario,
    mut timings: Option<&mut Vec<Duration>>,
    analysis_window_samples: usize,
) -> Vec<FrameOut> {
    let mut analyzer = SpectralAnalyzer::new(SAMPLE_RATE);
    let mut gate = Gate::new();
    let mut beat = BeatDetector::new();
    let mut env = EnvelopeProcessor::new();
    let mut climax = ClimaxEngine::new();

    let num_frames = pcm.len() / FRAME_SIZE;
    let mut out = Vec::with_capacity(num_frames);

    for frame_idx in 0..num_frames {
        let start = frame_idx * FRAME_SIZE;
        let end = start + FRAME_SIZE;
        let chunk = &pcm[end.saturating_sub(analysis_window_samples)..end];

        // currentTimeMs advances by FRAME_SIZE samples per frame.
        let current_time_ms = (frame_idx as f32) * (FRAME_SIZE as f32) * 1000.0 / SAMPLE_RATE;

        let started = timings.as_ref().map(|_| Instant::now());

        // 1) Spectral analysis (mono, 1 channel)
        let spectral = analyzer.analyze(chunk, 1);

        // 2) Extract energy (Full mode)
        let energy = SpectralAnalyzer::extract_energy(
            &spectral,
            TestPreset::FREQ_MODE,
            TestPreset::FREQ_TARGET,
        );

        // 3) Gate
        let gate_open = gate.process(
            energy,
            energy,
            TestPreset::GATE_THRESHOLD,
            TestPreset::GATE_AUTO_AMOUNT,
            TestPreset::GATE_SMOOTHING,
        );

        // 4) Beat detector
        let (is_onset, onset_strength) = beat.process(spectral.spectral_flux, current_time_ms);

        // 5) Envelope (drive does threshold + ADSR internally)
        let env_out = env.drive(
            gate_open,
            energy,
            is_onset,
            onset_strength,
            current_time_ms,
            scenario.trigger_mode,
            TestPreset::THRESHOLD,
            TestPreset::THRESHOLD_KNEE,
            TestPreset::DYNAMIC_CURVE,
            TestPreset::BINARY_LEVEL,
            TestPreset::HYBRID_BLEND,
            TestPreset::ATTACK_MS,
            TestPreset::DECAY_MS,
            scenario.sustain_level,
            TestPreset::RELEASE_MS,
            TestPreset::ATTACK_CURVE,
            TestPreset::DECAY_CURVE,
            TestPreset::RELEASE_CURVE,
            spectral.spectral_centroid,
        );

        // 6) Climax
        let climax_out = climax.process(
            env_out,
            energy,
            gate_open,
            is_onset,
            onset_strength,
            current_time_ms,
            TestPreset::CLIMAX_ENABLED,
            TestPreset::CLIMAX_INTENSITY,
            TestPreset::CLIMAX_BUILD_UP_MS,
            TestPreset::CLIMAX_TEASE_RATIO,
            TestPreset::CLIMAX_TEASE_DROP,
            TestPreset::CLIMAX_SURGE_BOOST,
            TestPreset::CLIMAX_PULSE_DEPTH,
            scenario.climax_pattern,
        );

        // 7) Shared output stage (range map + gain + silence-zero). Mirrors the
        // desktop/Android output path so map_output cannot drift across ports.
        let is_silent = energy < 0.005 && !gate_open && env.state == EnvelopeState::Idle;
        let motor2_shaped = climax.motor2_output;
        let motor1_out = map_output(
            climax_out,
            TestPreset::MIN_VIBE,
            TestPreset::MAX_VIBE,
            TestPreset::OUTPUT_GAIN,
            is_silent,
        );
        let motor2_out = map_output(
            motor2_shaped,
            TestPreset::MIN_VIBE,
            TestPreset::MAX_VIBE,
            TestPreset::OUTPUT_GAIN,
            is_silent,
        );

        let frame = std::hint::black_box(FrameOut {
            envelope: env_out,
            climax: climax_out,
            motor2_shaped,
            motor1_out,
            motor2_out,
        });
        if let Some(started) = started {
            let elapsed = started.elapsed();
            timings.as_deref_mut().unwrap().push(elapsed);
        }
        out.push(frame);
    }

    out
}

/// Run every scenario and flatten into labelled rows.
fn run_all_scenarios(pcm: &[f32]) -> Vec<(&'static str, usize, FrameOut)> {
    let mut rows = Vec::new();
    for scenario in SCENARIOS {
        let frames = run_chain(pcm, scenario);
        for (i, f) in frames.into_iter().enumerate() {
            rows.push((scenario.label, i, f));
        }
    }
    rows
}

// ---------------------------------------------------------------------------
// CSV I/O
// ---------------------------------------------------------------------------

fn format_csv(rows: &[(&'static str, usize, FrameOut)]) -> String {
    let mut s = String::with_capacity(rows.len() * 72);
    s.push_str("scenario,frame,envelope_out,climax_out,motor2_shaped,motor1_out,motor2_out\n");
    for (label, i, f) in rows {
        // Fixed 7-decimal precision keeps files stable and readable.
        s.push_str(&format!(
            "{},{},{:.7},{:.7},{:.7},{:.7},{:.7}\n",
            label, i, f.envelope, f.climax, f.motor2_shaped, f.motor1_out, f.motor2_out
        ));
    }
    s
}

struct GoldenRow {
    scenario: String,
    frame: u32,
    envelope: f32,
    climax: f32,
    motor2_shaped: f32,
    motor1_out: f32,
    motor2_out: f32,
}

fn parse_csv(raw: &str) -> Vec<GoldenRow> {
    let mut rows = Vec::new();
    for (li, line) in raw.lines().enumerate() {
        if li == 0 {
            continue; // header
        }
        if line.trim().is_empty() {
            continue;
        }
        let mut it = line.split(',');
        let scenario = it.next().unwrap().trim().to_string();
        let frame: u32 = it.next().unwrap().trim().parse().unwrap();
        let envelope: f32 = it.next().unwrap().trim().parse().unwrap();
        let climax: f32 = it.next().unwrap().trim().parse().unwrap();
        let motor2_shaped: f32 = it.next().unwrap().trim().parse().unwrap();
        let motor1_out: f32 = it.next().unwrap().trim().parse().unwrap();
        let motor2_out: f32 = it.next().unwrap().trim().parse().unwrap();
        rows.push(GoldenRow {
            scenario,
            frame,
            envelope,
            climax,
            motor2_shaped,
            motor1_out,
            motor2_out,
        });
    }
    rows
}

fn golden_path() -> PathBuf {
    // CARGO_MANIFEST_DIR is the crate root when running `cargo test`.
    let mut p = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    p.push("tests");
    p.push("parity_golden.csv");
    p
}

// ---------------------------------------------------------------------------
// The test
// ---------------------------------------------------------------------------

/// Opt-in benchmark of the existing CPU engine, not a substitute FFT backend.
/// Run: cargo test --release --test parity benchmark_signal_chain -- --ignored --nocapture
#[test]
#[ignore = "opt-in release timing benchmark; no wall-clock pass/fail threshold"]
fn benchmark_signal_chain() -> Result<(), &'static str> {
    if cfg!(debug_assertions) {
        return Err("Use --release for meaningful engine timings");
    }
    const REPETITIONS: usize = 20;
    const WARMUP_REPETITIONS: usize = 2;
    let pcm = generate_pcm();
    let frames_per_run = pcm.len() / FRAME_SIZE;
    let mut all_timings = Vec::with_capacity(frames_per_run * REPETITIONS * SCENARIOS.len());
    let mut scenario_timings = Vec::with_capacity(SCENARIOS.len());

    // PCM generation, engine construction, vector allocation and reporting all
    // stay outside the timed segment. State evolves through each 10s scenario.
    for scenario in SCENARIOS {
        for _ in 0..WARMUP_REPETITIONS {
            std::hint::black_box(run_chain_measured(&pcm, scenario, None, FFT_SIZE));
        }
        let mut timings = Vec::with_capacity(frames_per_run * REPETITIONS);
        for _ in 0..REPETITIONS {
            std::hint::black_box(run_chain_measured(
                &pcm,
                scenario,
                Some(&mut timings),
                FFT_SIZE,
            ));
        }
        all_timings.extend_from_slice(&timings);
        scenario_timings.push((scenario.label, timings));
    }

    fn report(label: &str, samples: &mut [Duration]) {
        samples.sort_unstable();
        let percentile = |p: f64| {
            let index = ((p * samples.len() as f64).ceil() as usize).saturating_sub(1);
            samples[index].as_secs_f64() * 1_000_000.0
        };
        let total_seconds = samples.iter().map(Duration::as_secs_f64).sum::<f64>();
        let mean_us = total_seconds * 1_000_000.0 / samples.len() as f64;
        let max_us = samples.last().unwrap().as_secs_f64() * 1_000_000.0;
        eprintln!(
            "{label}: frames={} p50_us={:.3} p95_us={:.3} p99_us={:.3} max_us={max_us:.3} mean_us={mean_us:.3} throughput_frames_s={:.0} p99_of_60Hz_budget_percent={:.3}",
            samples.len(), percentile(0.50), percentile(0.95), percentile(0.99),
            samples.len() as f64 / total_seconds,
            percentile(0.99) / (1_000_000.0 / 60.0) * 100.0,
        );
    }

    eprintln!(
        "CPU release engine benchmark: 48kHz mono, 1024-sample hop, rolling 2048-sample FFT window; FFT -> energy -> gate -> beat -> ADSR -> Climax -> both output maps."
    );
    eprintln!(
        "Warmup={WARMUP_REPETITIONS} runs/scenario, measured={REPETITIONS} runs/scenario. Excludes capture, UI scheduling, output slew/delay, Bluetooth and physical motor latency."
    );
    for (label, mut timings) in scenario_timings {
        report(label, &mut timings);
    }
    report("ALL", &mut all_timings);
    Ok(())
}

#[test]
fn parity_rust_golden() {
    let pcm = generate_pcm();
    assert_eq!(pcm.len(), TOTAL_SAMPLES, "PCM length mismatch");

    let rows = run_all_scenarios(&pcm);
    let csv = format_csv(&rows);

    let path = golden_path();
    let epsilon: f32 = 1e-4;

    match fs::read_to_string(&path) {
        Ok(existing) => {
            let golden = parse_csv(&existing);
            assert_eq!(
                golden.len(),
                rows.len(),
                "row count differs: golden={} new={}",
                golden.len(),
                rows.len()
            );

            let mut max_diff = 0.0_f32;
            let mut worst = String::new();
            let mut mismatches: Vec<String> = Vec::new();

            for ((label, i, f), g) in rows.iter().zip(golden.iter()) {
                assert_eq!(g.scenario, *label, "scenario mismatch at row {}", i);
                assert_eq!(g.frame as usize, *i, "frame index mismatch at row {}", i);
                let diffs = [
                    (f.envelope - g.envelope).abs(),
                    (f.climax - g.climax).abs(),
                    (f.motor2_shaped - g.motor2_shaped).abs(),
                    (f.motor1_out - g.motor1_out).abs(),
                    (f.motor2_out - g.motor2_out).abs(),
                ];
                let row_max = diffs.iter().cloned().fold(0.0_f32, f32::max);
                if row_max > max_diff {
                    max_diff = row_max;
                }
                if row_max > epsilon {
                    worst = format!("{}#{}", label, i);
                    if mismatches.len() < 8 {
                        mismatches.push(format!(
                            "{} frame {}: env {:.7}/{:.7} climax {:.7}/{:.7} m2s {:.7}/{:.7} m1 {:.7}/{:.7} m2 {:.7}/{:.7} (max Δ={:.2e})",
                            label, i,
                            f.envelope, g.envelope, f.climax, g.climax,
                            f.motor2_shaped, g.motor2_shaped,
                            f.motor1_out, g.motor1_out, f.motor2_out, g.motor2_out, row_max
                        ));
                    }
                }
            }

            if !mismatches.is_empty() {
                // Write the new file next to the golden so a human can diff.
                let mut new_path = path.clone();
                new_path.set_extension("csv.new");
                fs::write(&new_path, &csv).expect("write .csv.new");
                panic!(
                    "Rust parity regression vs committed golden (epsilon={}):\n  worst: {}\n  max diff: {:.2e}\n  first mismatches:\n    {}\n  new output written to: {}\n  (If this change is intentional, overwrite tests/parity_golden.csv and verify the Kotlin ParityTest still passes with epsilon 1e-3.)",
                    epsilon,
                    worst,
                    max_diff,
                    mismatches.join("\n    "),
                    new_path.display(),
                );
            }
        }
        Err(_) => {
            // No golden yet: write it and fail so the user can review+commit.
            fs::write(&path, &csv).expect("write golden CSV");
            panic!(
                "No golden file existed at {} — wrote a fresh one. Review it, commit it, then re-run `cargo test --test parity`.",
                path.display()
            );
        }
    }
}

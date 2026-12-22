// ==========================================================================
// gui.rs — Main Application GUI and Processing Pipeline
//
// Major changes from original:
//   - Capture thread now produces SpectralData via FFT (not just RMS)
//   - New processing pipeline: Spectral → Gate → Trigger → ADSR Envelope
//   - Device tasks read processed output (not raw audio power)
//   - UI panels for all new ChloeVibes-derived controls
//   - Toggle to switch between legacy and advanced processing
// ==========================================================================

use std::{
    collections::{HashMap, HashSet, VecDeque},
    iter::from_fn,
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc, Mutex, OnceLock,
    },
    thread::JoinHandle,
    time::{Duration, Instant},
};

use audio_capture::win::capture::{enumerate_render_endpoints, AudioCapture};
use buttplug::{
    client::{ButtplugClient, ButtplugClientDevice, ScalarValueCommand},
    core::message::ActuatorType,
};
use clap::Parser;
use eframe::{
    egui::{
        self, Button, Color32, ComboBox, CornerRadius, RichText, Slider, Stroke, StrokeKind,
        TextFormat, Ui, Visuals, Window,
    },
    epaint::{pos2, text::LayoutJob, vec2, FontId, Pos2, Rect, Shape},
    CreationContext, Storage,
};
use tokio::runtime::Runtime;

use crate::{
    audio::{
        self, BeatDetector, ClimaxEngine, ClimaxPattern, EnvelopeProcessor, FrequencyMode, Gate,
        SharedSpectralData, SpectralAnalyzer, SpectralData, TriggerMode, BAND_NAMES,
    },
    audio_source::{AudioSource, AudioSources},
    auto_lock::{self, AutoLock, AutoLockState},
    capture_frames::{CaptureActivity, CaptureFrames},
    device_dispatch::{
        actuator_output, DeviceDispatchSchedule, DeviceDispatchState, DeviceOutput, OutputFrame,
        QuietStopSchedule, DEVICE_UPDATE_INTERVAL,
    },
    presets::{self, PresetCategory},
    settings::{defaults, DeviceSettings, OscillatorSettings, Settings, VibratorSettings},
    util::{self, MinCutoff, SharedF32},
};

// ---------------------------------------------------------------------------
// CLI Arguments
// ---------------------------------------------------------------------------

#[derive(Parser, Default)]
pub struct Gui {
    #[clap(short, long)]
    server_addr: Option<String>,
    /// Analyze audio without connecting to a device server or scanning for toys.
    #[clap(long, conflicts_with = "server_addr")]
    audio_only: bool,
    /// Use a separate settings file, useful for isolated diagnostics.
    #[clap(long)]
    settings_path: Option<std::path::PathBuf>,
}

pub fn gui(args: Gui) {
    let native_options = eframe::NativeOptions {
        persistence_path: args.settings_path,
        viewport: egui::ViewportBuilder::default()
            .with_icon(
                eframe::icon_data::from_png_bytes(include_bytes!("../assets/chloevibes.png"))
                    .expect("The embedded ChloeVibes icon must be a valid PNG"),
            )
            .with_inner_size([1100.0, 900.0])
            .with_min_inner_size([640.0, 480.0]),
        ..Default::default()
    };
    if let Err(e) = eframe::run_native(
        "Chloe Vibes",
        native_options,
        Box::new(|ctx| {
            Ok(Box::new(GuiApp::new(
                args.server_addr,
                args.audio_only,
                ctx,
            )))
        }),
    ) {
        crate::log_stderr!("eframe exited with error: {e}");
        let log_dir = std::env::var("APPDATA")
            .map(|d| std::path::PathBuf::from(d).join("chloe-vibes"))
            .unwrap_or_else(|_| std::env::temp_dir().join("chloe-vibes"));
        let _ = std::fs::create_dir_all(&log_dir);
        let msg = format!("eframe error: {e}\n");
        let _ = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(log_dir.join("crash.log"))
            .and_then(|mut f| std::io::Write::write_all(&mut f, msg.as_bytes()));
    }
}

// ---------------------------------------------------------------------------
// Connection State
// ---------------------------------------------------------------------------

enum ConnectionState {
    AudioOnly,
    Connecting,
    Connected,
    Error(String),
}

// ---------------------------------------------------------------------------
// Device structs
// ---------------------------------------------------------------------------

struct Device {
    name: String,
    props: Arc<Mutex<DeviceProps>>,
    task: tokio::task::JoinHandle<()>,
}

/// Toy class for motor feel. Linear 0–1 commands do not map to equal body
/// sensation: ERM wands (Domi) crush soft dynamics and hang above rest;
/// compact insertables feel weaker and need a slightly higher rest floor.
/// Goal: music on genitals — punch on hits, true quiet between them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MotorKind {
    /// Domi / wand-style big ERM
    Wand,
    /// Lush / Ferri / Gush / Hush-style compact
    Compact,
    /// Edge / Nora / dual-focus insertables
    DualBody,
    Generic,
}

impl MotorKind {
    fn from_device_name(name: &str) -> Self {
        let n = name.to_ascii_lowercase();
        if n.contains("domi")
            || n.contains("wand")
            || n.contains("magic wand")
            || n.contains("hyphy")
        {
            Self::Wand
        } else if n.contains("edge")
            || n.contains("nora")
            || n.contains("dolce")
            || n.contains("gemini")
            || n.contains("osci")
        {
            Self::DualBody
        } else if n.contains("lush")
            || n.contains("ferri")
            || n.contains("gush")
            || n.contains("hush")
            || n.contains("ambi")
            || n.contains("diamo")
            || n.contains("exomoon")
            || n.contains("calor")
            || n.contains("flexer")
            || n.contains("max ")
            || n.contains("max2")
        {
            Self::Compact
        } else {
            Self::Generic
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Wand => "wand feel",
            Self::Compact => "compact feel",
            Self::DualBody => "dual-body feel",
            Self::Generic => "generic feel",
        }
    }

    /// Below this shaped input the motor is commanded fully off.
    /// Prefer true-zero rest: Domi/wand ERMs hang on residual softs, so the
    /// floor is slightly higher than a pure linear map would suggest. Do not
    /// lower these without Domi A/B — residual gate re-arm hang returns.
    fn rest_floor(self) -> f32 {
        match self {
            Self::Wand => 0.026,
            Self::Compact => 0.032,
            Self::DualBody => 0.026,
            Self::Generic => 0.024,
        }
    }

    /// Power curve after rest remap. >1 keeps quiet quieter so Domi 0–20
    /// steps don't turn musical softs into a permanent hum; higher wand
    /// gamma preserves punch contrast once past the rest floor.
    fn feel_gamma(self) -> f32 {
        match self {
            Self::Wand => 1.68,
            Self::Compact => 1.40,
            Self::DualBody => 1.55,
            Self::Generic => 1.48,
        }
    }
}

/// Values-only snapshot of a dropped device's tuning, restored on reconnect
/// within the grace window. Without this, a 2s RF blip rebuilt DeviceProps
/// from defaults — a multiplier the user lowered for comfort snapped back to
/// 1.0 on a running session.
struct SavedDeviceTuning {
    is_enabled: bool,
    multiplier: f32,
    min: f32,
    max: f32,
    vibrators: Vec<VibratorProps>,
    oscillators: Vec<OscillatorProps>,
}

impl Device {
    /// Abort the command and battery tasks. Must be called when the device
    /// leaves the map, otherwise a stale task keeps polling a dead handle
    /// and a reconnected device (same name) never gets a live task again.
    fn abort_tasks(&self) {
        self.task.abort();
        self.props
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .battery_state
            .task
            .abort();
    }
}

struct DeviceProps {
    is_enabled: bool,
    battery_state: BatteryState,
    multiplier: f32,
    min: f32,
    max: f32,
    vibrators: Vec<VibratorProps>,
    oscillators: Vec<OscillatorProps>,
    motor_kind: MotorKind,
}

struct BatteryState {
    shared_level: SharedF32,
    task: tokio::task::JoinHandle<()>,
}

impl BatteryState {
    pub fn new(runtime: &Runtime, device: Arc<ButtplugClientDevice>) -> Self {
        let shared_level = SharedF32::new(0.0);
        let task = {
            let shared_level = shared_level.clone();
            runtime.spawn(battery_check_bg_task(device, shared_level))
        };
        Self { shared_level, task }
    }

    pub fn get_level(&self) -> Option<f32> {
        let value = self.shared_level.load();
        if value.is_nan() {
            None
        } else {
            Some(value)
        }
    }
}

async fn battery_check_bg_task(device: Arc<ButtplugClientDevice>, shared_level: SharedF32) {
    let mut interval = tokio::time::interval(Duration::from_secs(5));
    let mut consecutive_errors: u32 = 0;
    loop {
        interval.tick().await;
        match device.battery_level().await {
            Ok(level) => {
                shared_level.store(level as f32);
                consecutive_errors = 0;
            }
            Err(_) => {
                consecutive_errors += 1;
                if consecutive_errors >= 5 {
                    shared_level.store(f32::NAN);
                    break;
                }
            }
        }
    }
}

impl DeviceProps {
    fn new(runtime: &Runtime, device: Arc<ButtplugClientDevice>, settings: &Settings) -> Self {
        let mut vibe_count = 0;
        let mut osci_count = 0;
        if let Some(messages) = device.message_attributes().scalar_cmd().as_ref() {
            for message in messages {
                match message.actuator_type() {
                    ActuatorType::Vibrate => vibe_count += 1,
                    ActuatorType::Oscillate => osci_count += 1,
                    _ => (),
                }
            }
        }

        let device_settings = if settings.save_device_settings {
            settings.device_settings.get(device.name().as_str())
        } else {
            None
        };

        let (_is_enabled, multiplier, min, max, vibrators, oscillators) =
            if let Some(ds) = device_settings {
                let mut vibrators = Vec::new();
                for vs in &ds.vibrators {
                    vibrators.push(VibratorProps {
                        is_enabled: vs.is_enabled,
                        multiplier: vs.multiplier,
                        min: vs.min,
                        max: vs.max,
                    });
                }
                while vibrators.len() < vibe_count {
                    vibrators.push(VibratorProps::default());
                }
                let mut oscillators = Vec::new();
                for osc in &ds.oscillators {
                    oscillators.push(OscillatorProps {
                        is_enabled: osc.is_enabled,
                        multiplier: osc.multiplier,
                        min: osc.min,
                        max: osc.max,
                    });
                }
                while oscillators.len() < osci_count {
                    oscillators.push(OscillatorProps::default());
                }
                (
                    ds.is_enabled,
                    ds.multiplier,
                    ds.min,
                    ds.max,
                    vibrators,
                    oscillators,
                )
            } else {
                let vibrators = from_fn(|| Some(VibratorProps::default()))
                    .take(vibe_count)
                    .collect();
                let oscillators = from_fn(|| Some(OscillatorProps::default()))
                    .take(osci_count)
                    .collect();
                (false, 1.0, 0.0, 1.0, vibrators, oscillators)
            };
        let motor_kind = MotorKind::from_device_name(device.name());
        Self {
            is_enabled: false,
            battery_state: BatteryState::new(runtime, device),
            multiplier,
            min,
            max,
            vibrators,
            oscillators,
            motor_kind,
        }
    }
}

impl DeviceProps {
    /// Shape pipeline level → device command for this motor class.
    fn shape_for_motor(&self, input: f32) -> f32 {
        let x = input.clamp(0.0, 1.0);
        let rest = self.motor_kind.rest_floor();
        if x <= rest {
            return 0.0;
        }
        // Stretch rest..1 → 0..1 so soft musical content can still sit under
        // the rest floor and truly stop the motor.
        let n = ((x - rest) / (1.0 - rest).max(1e-6)).clamp(0.0, 1.0);
        n.powf(self.motor_kind.feel_gamma())
    }

    fn calculate_visual_output(&self, input: f32) -> (f32, bool) {
        let shaped = self.shape_for_motor(input);
        let power = (shaped * self.multiplier).clamp(0.0, self.max);
        (power, power < self.min && power > 0.0)
    }

    fn calculate_output(&self, input: f32) -> f32 {
        let shaped = self.shape_for_motor(input);
        if shaped <= 0.0 {
            return 0.0;
        }
        (shaped * self.multiplier)
            .clamp(0.0, self.max)
            .min_cutoff(self.min)
    }
}

// ---------------------------------------------------------------------------
// Main Application State
// ---------------------------------------------------------------------------

struct GuiApp {
    runtime: tokio::runtime::Runtime,
    client: Option<Arc<ButtplugClient>>,
    connection_state: ConnectionState,
    connection_task: Option<tokio::task::JoinHandle<util::ClientConnectionResult>>,
    server_addr: Option<String>,
    server_name: String,
    capture_status: Arc<Mutex<String>>,
    audio_sources: Arc<Mutex<AudioSources>>,
    audio_source_selection: Arc<Mutex<Option<String>>>,
    capture_epoch: Arc<AtomicU64>,
    last_capture_epoch: u64,
    // Keyed by Buttplug device INDEX (unique per connection); names collide
    // when two identical toys are connected.
    devices: HashMap<u32, Device>,
    // Tuning of recently dropped devices (by name -> (tuning, when)), so an
    // RF blip resumes the session with the user's comfort settings intact.
    // Pruned by RECONNECT_GRACE.
    recent_disconnects: HashMap<String, (SavedDeviceTuning, Instant)>,
    // Written every update() with app_now_ms(); device tasks stop output when
    // it goes stale (dead-man watchdog).
    pipeline_heartbeat: Arc<AtomicU64>,
    capture_heartbeat: Arc<AtomicU64>,
    capture_active: Arc<AtomicBool>,
    // Definitive result of the last scan start/stop op.
    scan_result: Arc<Mutex<Option<ScanOpResult>>>,
    // True while a scan start/stop op is in flight (button disabled).
    scan_op_in_flight: Arc<AtomicBool>,
    // Result of the last "Stop all devices" command; Some = stop FAILED.
    stop_all_error: Arc<Mutex<Option<String>>>,

    // Audio data from capture thread
    sound_power: SharedF32,            // Legacy: simple RMS power
    spectral_data: SharedSpectralData, // NEW: full spectral analysis

    // One coherent, latest-only publication wakes every device on output changes.
    processed_output: tokio::sync::watch::Sender<OutputFrame>,

    _capture_thread: JoinHandle<()>,
    use_advanced_shared: Arc<AtomicBool>,
    is_scanning: bool,
    show_settings: bool,
    show_timing_test: bool,
    timing_test: crate::timing_test::TimingTest,
    /// The user's own sound settings while the metronome runs with its short pulse.
    sync_pulse: Option<crate::timing_test::SyncPulse>,
    tap_tempo: crate::tap_tempo::TapTempo,

    // Processing state
    vibration_level: f32,
    motor2_level: f32,
    hold_start_time: Option<Instant>,

    // NEW: Signal processors (from ChloeVibes)
    gate: Gate,
    envelope: EnvelopeProcessor,
    adsr_editor: crate::adsr_editor::AdsrEditor,
    beat_detector: BeatDetector,
    climax_engine: ClimaxEngine,

    // AUTO-LOCK supervisor (see docs/AUTO_LOCK_DESIGN.md)
    auto_lock: AutoLock,

    // Fresh-spectral-frame detection: gate + beat detector must be ticked
    // once per capture frame, not once per UI repaint.
    last_spectral_sequence: u64,
    last_onset_strength: f32,

    // NEW: cached spectral data for UI display
    last_spectral: SpectralData,
    prev_spectral: Option<SpectralData>,
    /// Something plays, for the panels: either voice's gate.
    gate_is_open: bool,
    /// The gate of what crosses at the preset's own volume too (audio::ForkedInput).
    own_gate_open: bool,
    /// INPUT VOLUME is sensitivity only: up, what it adds; down, the preset, unheard.
    second_voice: audio::SecondVoice,
    climax_phase: f32,

    // Visualization history buffers
    output_history: VecDeque<f32>,
    energy_history: VecDeque<f32>,
    /// What the gate heard, frame by frame, and where hits started: the THRESHOLD wave.
    trigger_history: VecDeque<(f32, bool)>,
    hit_this_frame: bool,
    input_level: f32,
    smoothed_energy: f32,
    raw_energy: f32,
    using_rms_fallback: bool,
    output_delay: util::OutputDelay,
    output_delay_2: util::OutputDelay,

    // Preset UI state
    selected_preset_category: PresetCategory,

    // Logo texture (optional — app works fine without it)
    logo_texture: Option<egui::TextureHandle>,

    settings: Settings,
}

// ---------------------------------------------------------------------------
// Color palette — dark theme with accent colors
// ---------------------------------------------------------------------------

#[allow(dead_code)] // design tokens -- not every tier is referenced yet
mod palette {
    use eframe::egui::Color32;

    // Gold EICAS aviation cockpit palette: dark blue-gray instrument panels,
    // deep recessed glass wells, crisp mint/cyan telemetry, restrained gold
    // callouts/set-points, and strict red reserved for stop/fault/clip states.

    // --- Surfaces (dark blue-gray aviation instrument panels) ---
    pub const BG_PRIMARY: Color32 = Color32::from_rgb(10, 14, 21); // deep cockpit backdrop
    pub const BG_SECONDARY: Color32 = Color32::from_rgb(17, 24, 35); // dark blue-gray instrument panel
    pub const PANEL_HEADER: Color32 = Color32::from_rgb(22, 31, 45); // raised panel header strip
    pub const BG_TERTIARY: Color32 = Color32::from_rgb(30, 41, 57); // tactile switch/control body
    pub const WELL: Color32 = Color32::from_rgb(7, 11, 17); // recessed glass gauge well
    pub const EDGE_HIGHLIGHT: Color32 = Color32::from_rgb(42, 57, 78); // restrained hover lift

    // --- Telemetry & EICAS Accents ---
    pub const CYAN: Color32 = Color32::from_rgb(78, 216, 232); // primary data / active selection
    pub const CYAN_DIM: Color32 = Color32::from_rgb(24, 74, 90); // selected tab / active fill
    pub const MINT: Color32 = Color32::from_rgb(68, 230, 178); // live / armed / healthy mint
    pub const GREEN: Color32 = MINT; // active / engaged / safe
    pub const GOLD: Color32 = Color32::from_rgb(218, 177, 86); // restrained EICAS gold highlight
    pub const GOLD_DIM: Color32 = Color32::from_rgb(62, 51, 27); // muted gold pill fill
    pub const GOLD_LINE: Color32 = Color32::from_rgb(138, 112, 54); // restrained gold trim/border
    pub const AMBER: Color32 = Color32::from_rgb(245, 176, 56); // caution / waiting / 60-85% zone
    pub const RED: Color32 = Color32::from_rgb(228, 66, 62); // warning / clip / fault
    pub const STOP_RED: Color32 = Color32::from_rgb(184, 34, 34); // master emergency stop fill
    pub const STOP_RED_BORDER: Color32 = Color32::from_rgb(245, 92, 88); // master stop bezel

    // --- Back-compat aliases (mapped cleanly to EICAS roles; never red for normal labels) ---
    pub const ACCENT_PURPLE: Color32 = CYAN;
    pub const ACCENT_PURPLE_DIM: Color32 = CYAN_DIM;
    pub const ACCENT_TEAL: Color32 = MINT;
    pub const ACCENT_PINK: Color32 = GOLD;
    pub const ACCENT_AMBER: Color32 = GOLD;

    // --- Text tiers ---
    pub const TEXT_PRIMARY: Color32 = Color32::from_rgb(234, 241, 248); // crisp instrument white
    pub const TEXT_SECONDARY: Color32 = Color32::from_rgb(156, 174, 196); // clear captions / units
    pub const TEXT_DIM: Color32 = Color32::from_rgb(112, 130, 152); // secondary / standby text

    // --- Structure ---
    pub const HAIRLINE: Color32 = Color32::from_rgb(44, 59, 80); // 1px panel/bezel dividers
    pub const GRID_LINE: Color32 = Color32::from_rgb(28, 39, 54); // recessed scope graticule
    pub const TRACE_IDLE: Color32 = Color32::from_rgb(50, 66, 88); // truthful dim baseline when 0%

    /// Theme-resolved Gold EICAS cockpit palette.
    /// `DARK` preserves the exact dark EICAS tokens; `LIGHT` provides a high-contrast
    /// daylight cockpit surface so `use_dark_mode == false` stays legible across every panel.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub struct Theme {
        pub dark: bool,
        pub bg_primary: Color32,
        pub bg_secondary: Color32,
        pub panel_header: Color32,
        pub bg_tertiary: Color32,
        pub well: Color32,
        pub meter_track: Color32,
        pub meter_border: Color32,
        pub meter_tick: Color32,
        pub edge_highlight: Color32,
        pub cyan: Color32,
        pub cyan_dim: Color32,
        pub mint: Color32,
        pub mint_dim: Color32,
        pub gold: Color32,
        pub gold_dim: Color32,
        pub gold_line: Color32,
        pub amber: Color32,
        pub amber_dim: Color32,
        pub red: Color32,
        pub red_dim: Color32,
        pub stop_red: Color32,
        pub stop_red_border: Color32,
        pub text_primary: Color32,
        pub text_secondary: Color32,
        pub text_dim: Color32,
        pub on_accent: Color32,
        pub hairline: Color32,
        pub grid_line: Color32,
        pub trace_idle: Color32,
        pub gauge_unlit: Color32,
        pub spec_slot: Color32,
        pub selection_bg: Color32,
    }

    impl Theme {
        pub fn dark() -> Self {
            Self {
                dark: true,
                bg_primary: BG_PRIMARY,
                bg_secondary: BG_SECONDARY,
                panel_header: PANEL_HEADER,
                bg_tertiary: BG_TERTIARY,
                well: WELL,
                meter_track: Color32::from_rgb(18, 26, 38),
                meter_border: HAIRLINE,
                meter_tick: GRID_LINE,
                edge_highlight: EDGE_HIGHLIGHT,
                cyan: CYAN,
                cyan_dim: CYAN_DIM,
                mint: MINT,
                mint_dim: Color32::from_rgba_unmultiplied(68, 230, 178, 28),
                gold: GOLD,
                gold_dim: GOLD_DIM,
                gold_line: GOLD_LINE,
                amber: AMBER,
                amber_dim: Color32::from_rgba_unmultiplied(245, 176, 56, 28),
                red: RED,
                red_dim: Color32::from_rgba_unmultiplied(184, 34, 34, 48),
                stop_red: STOP_RED,
                stop_red_border: STOP_RED_BORDER,
                text_primary: TEXT_PRIMARY,
                text_secondary: TEXT_SECONDARY,
                text_dim: TEXT_DIM,
                on_accent: BG_PRIMARY,
                hairline: HAIRLINE,
                grid_line: GRID_LINE,
                trace_idle: TRACE_IDLE,
                gauge_unlit: Color32::from_rgb(18, 26, 38),
                spec_slot: Color32::from_rgb(13, 19, 29),
                selection_bg: Color32::from_rgba_unmultiplied(78, 216, 232, 64),
            }
        }

        pub fn light() -> Self {
            Self {
                dark: false,
                bg_primary: Color32::from_rgb(236, 241, 247),
                bg_secondary: Color32::from_rgb(248, 250, 253),
                panel_header: Color32::from_rgb(232, 238, 246),
                bg_tertiary: Color32::from_rgb(224, 232, 242),
                well: Color32::from_rgb(238, 243, 249),
                meter_track: Color32::from_rgb(220, 229, 240),
                meter_border: Color32::from_rgb(92, 110, 132),
                meter_tick: Color32::from_rgb(140, 156, 176),
                edge_highlight: Color32::from_rgb(208, 220, 234),
                cyan: Color32::from_rgb(0, 110, 132),
                cyan_dim: Color32::from_rgb(206, 236, 244),
                mint: Color32::from_rgb(8, 114, 82),
                mint_dim: Color32::from_rgb(222, 245, 236),
                gold: Color32::from_rgb(134, 94, 8),
                gold_dim: Color32::from_rgb(246, 236, 208),
                gold_line: Color32::from_rgb(176, 136, 44),
                amber: Color32::from_rgb(148, 86, 0),
                amber_dim: Color32::from_rgb(249, 234, 202),
                red: Color32::from_rgb(184, 34, 34),
                red_dim: Color32::from_rgb(250, 224, 224),
                stop_red: Color32::from_rgb(184, 34, 34),
                stop_red_border: Color32::from_rgb(140, 20, 20),
                text_primary: Color32::from_rgb(18, 28, 42),
                text_secondary: Color32::from_rgb(56, 72, 94),
                text_dim: Color32::from_rgb(74, 90, 112),
                on_accent: Color32::WHITE,
                hairline: Color32::from_rgb(184, 198, 214),
                grid_line: Color32::from_rgb(208, 218, 230),
                trace_idle: Color32::from_rgb(148, 164, 184),
                gauge_unlit: Color32::from_rgb(214, 224, 236),
                spec_slot: Color32::from_rgb(224, 232, 242),
                selection_bg: Color32::from_rgba_unmultiplied(0, 110, 132, 48),
            }
        }

        pub fn for_dark(dark: bool) -> Self {
            if dark {
                Self::dark()
            } else {
                Self::light()
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Visualization constants
// ---------------------------------------------------------------------------

const HISTORY_LEN: usize = 256;
const THRESHOLD_WAVE_HEIGHT: f32 = 72.0;
const THRESHOLD_WAVE_PADDING: f32 = 4.0;
const OUTPUT_HISTORY_HEIGHT: f32 = 76.0;

// ---------------------------------------------------------------------------
// Safety plumbing: pipeline heartbeat, dead-man watchdog, panic-stop
// ---------------------------------------------------------------------------

/// If the UI/pipeline thread stops producing fresh output for this long,
/// the per-device tasks command a stop rather than hold the last intensity
/// on a human body. Sized to sit well above normal frame hitches (window
/// drags, shader stalls) but far below "the app is actually hung".
const WATCHDOG_TIMEOUT_MS: u64 = 2_000;

/// How long a dropped device's enable state is remembered, so a brief BLE
/// blip resumes the session instead of coming back silently disabled.
const RECONNECT_GRACE: Duration = Duration::from_secs(60);

/// Milliseconds since app start on a monotonic clock. Shared time base for
/// the pipeline heartbeat and the device watchdogs.
fn app_now_ms() -> u64 {
    static START: OnceLock<Instant> = OnceLock::new();
    START.get_or_init(Instant::now).elapsed().as_millis() as u64
}

type PanicStopPair = (tokio::runtime::Handle, Arc<ButtplugClient>);

/// (was_start, error message if the scan op failed)
type ScanOpResult = (bool, Option<String>);

/// Debug diagnostics: onset events since the last [pipe] snapshot.
#[cfg(debug_assertions)]
static DIAG_ONSETS: AtomicU64 = AtomicU64::new(0);

fn panic_stop_slot() -> &'static Mutex<Option<PanicStopPair>> {
    static SLOT: OnceLock<Mutex<Option<PanicStopPair>>> = OnceLock::new();
    SLOT.get_or_init(|| Mutex::new(None))
}

/// Best-effort: command all devices to stop before the process dies from a
/// panic. Chained in FRONT of the existing crash-log hook; bounded so a dead
/// server cannot hang the crash path.
fn register_panic_stop(handle: tokio::runtime::Handle, client: Arc<ButtplugClient>) {
    static HOOK_INSTALLED: OnceLock<()> = OnceLock::new();
    *panic_stop_slot().lock().unwrap_or_else(|e| e.into_inner()) = Some((handle, client));
    HOOK_INSTALLED.get_or_init(|| {
        let prev = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            // The capture thread catches and retries its own init panics
            // (device busy/unplugged); a recovered panic must not stop a
            // running session. Panics anywhere else are treated as fatal.
            let is_recovered_capture_panic = std::thread::current().name() == Some("capture");
            if !is_recovered_capture_panic {
                let _ = std::panic::catch_unwind(panic_stop_devices);
            }
            prev(info);
        }));
    });
}

fn panic_stop_devices() {
    let pair = panic_stop_slot()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    if let Some((handle, client)) = pair {
        let (tx, rx) = std::sync::mpsc::channel();
        handle.spawn(async move {
            let _ = client.stop_all_devices().await;
            let _ = tx.send(());
        });
        // Give the stop command a bounded window to reach the hardware.
        let _ = rx.recv_timeout(Duration::from_millis(1_500));
    }
}

// Stop devices on shutdown. Never panic in Drop — a Drop panic on Windows
// (subsystem windows) looks like a silent "app just vanished" crash.
impl Drop for GuiApp {
    fn drop(&mut self) {
        self.timing_test.stop();
        // Stop command producers before the final stop RPC, otherwise a live
        // dispatch task can re-arm a motor while shutdown is awaiting its reply.
        self.processed_output.send_replace(OutputFrame::stopped(
            self.capture_epoch.load(Ordering::Relaxed),
        ));
        for device in self.devices.values() {
            device
                .props
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .is_enabled = false;
            device.abort_tasks();
        }
        let Some(client) = self.client.take() else {
            return;
        };
        // block_on in Drop can re-enter / poison the runtime if something is
        // already panicking. Best-effort only; panic-stop hook covers hard fails.
        if std::thread::panicking() {
            return;
        }
        let stop = client.stop_all_devices();
        let _ = self
            .runtime
            .block_on(async { tokio::time::timeout(Duration::from_millis(800), stop).await });
    }
}

// ---------------------------------------------------------------------------
// Capture Thread — now with FFT spectral analysis
// ---------------------------------------------------------------------------

/// Audio capture thread. Reads system audio via WASAPI loopback,
/// performs FFT-based spectral analysis, and shares results.
///
/// This replaces the original simple RMS calculation with the full
/// spectral pipeline from ChloeVibes.
fn capture_thread(
    sound_power: SharedF32,
    spectral_shared: SharedSpectralData,
    low_pass_freq: SharedF32,
    polling_rate_ms: SharedF32,
    capture_buffer_ms: SharedF32,
    use_polling_rate: Arc<AtomicBool>,
    use_advanced: Arc<AtomicBool>,
    capture_status: Arc<Mutex<String>>,
    capture_heartbeat: Arc<AtomicU64>,
    audio_sources: Arc<Mutex<AudioSources>>,
    audio_source_selection: Arc<Mutex<Option<String>>>,
    capture_epoch: Arc<AtomicU64>,
    capture_active: Arc<AtomicBool>,
    repaint: egui::Context,
    output: tokio::sync::watch::Sender<OutputFrame>,
) -> ! {
    loop {
        capture_active.store(false, Ordering::Release);
        capture_heartbeat.store(util::NO_CAPTURE_PACKET, Ordering::Relaxed);
        let epoch = capture_epoch.fetch_add(1, Ordering::AcqRel) + 1;
        output.send_replace(OutputFrame::stopped(epoch));
        repaint.request_repaint();
        sound_power.store(0.0);
        spectral_shared.store(SpectralData::default());
        set_capture_status(&capture_status, "audio: initializing");

        let mut requested_source = audio_source_selection
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let sources = refresh_audio_sources(&audio_sources);
        let Some(source) = sources.resolve(requested_source.as_deref()) else {
            set_capture_status(&capture_status, sources.label(requested_source.as_deref()));
            std::thread::sleep(Duration::from_millis(500));
            continue;
        };
        let source_id = source.id.clone();
        let source_name = source.name.clone();

        let requested_polling = use_polling_rate.load(Ordering::Relaxed);
        let requested_buffer = capture_buffer_ms.load().clamp(10.0, 200.0);
        let buffer_request = Duration::from_secs_f32(requested_buffer / 1000.0);
        // Recover from driver initialization failures without taking down the UI.
        // Catch so the UI + BLE stay alive; we just retry audio.
        let mut capture = match std::panic::catch_unwind(|| {
            if requested_polling {
                AudioCapture::init_for_device_polling(buffer_request, Some(&source_id))
            } else {
                AudioCapture::init_for_device(buffer_request, Some(&source_id))
            }
        }) {
            Ok(Ok(capture)) => capture,
            Ok(Err(e)) => {
                crate::log_stderr!("Audio init failed: {e}");
                set_capture_status(&capture_status, format!("audio: init failed ({e})"));
                sound_power.store(0.0);
                spectral_shared.store(SpectralData::default());
                std::thread::sleep(Duration::from_millis(1500));
                continue;
            }
            Err(_) => {
                crate::log_stderr!("Audio init panicked; retrying (device busy/format blip)");
                set_capture_status(&capture_status, "audio: waiting for playback device…");
                sound_power.store(0.0);
                spectral_shared.store(SpectralData::default());
                std::thread::sleep(Duration::from_millis(1500));
                continue;
            }
        };

        let format = match capture.format() {
            Ok(format) => format,
            Err(e) => {
                crate::log_stderr!("Audio format error: {e}");
                set_capture_status(&capture_status, format!("audio: format error ({e})"));
                sound_power.store(0.0);
                spectral_shared.store(SpectralData::default());
                std::thread::sleep(Duration::from_millis(750));
                continue;
            }
        };

        let sample_rate = (format.sample_rate as f32).max(1.0);
        let channels = (format.channels as usize).max(1);

        // The WASAPI buffer is capacity, not a latency target. Poll often
        // enough to publish each 1024-frame analysis hop instead of waiting
        // half an 80ms buffer and merging distinct transients.
        let engine_period = capture.device_period().unwrap_or(Duration::from_millis(10));
        // Events wake immediately; a 1 ms timeout also covers drivers that
        // accept event mode but do not reliably signal loopback events.
        let default_poll = Duration::from_millis(1);
        let sample_dt = Duration::from_secs_f32(1.0 / sample_rate);

        // Buffer large enough for FFT analysis.
        // Need at least FFT_SIZE mono samples = FFT_SIZE * channels interleaved
        let min_buffer = audio::FFT_SIZE * channels;
        let buffer_duration = Duration::from_millis(120);
        let buffer_size =
            ((sample_rate * buffer_duration.as_secs_f32()) as usize * channels).max(min_buffer * 2);
        let mut buf = VecDeque::with_capacity(buffer_size);

        let mut analyzer = SpectralAnalyzer::new(sample_rate);
        // Analyze on a fixed ~1024-frame hop (~47Hz at 48k), not per poll.
        // The beat detector's frame-based statistics (43-frame flux window)
        // assume this cadence; analyzing every ~11ms poll produced 77%-overlap
        // windows whose shrunken flux inflated inter-onset jitter ~6x on real
        // material (measured: IOI IQR 21ms at this hop vs 130ms per-poll).
        let analysis_hop_frames = (audio::FFT_SIZE / 2).max(1);
        let mut analysis_frames =
            CaptureFrames::new(channels, audio::FFT_SIZE, analysis_hop_frames);
        let mut last_status_time = Instant::now();
        let mut last_packet_time = Instant::now();
        let mut last_source_check = Instant::now();
        let mut starved = false;
        let mut activity = CaptureActivity::new(format.sample_rate, channels);
        let capture_details = format!(
            "{} · {} Hz / {} ch · {} · buffer {:.1} ms / default period {:.1} ms",
            source_name,
            format.sample_rate,
            format.channels,
            if capture.is_event_driven() {
                "event-driven"
            } else {
                "polling fallback"
            },
            capture.buffer_frame_size as f32 * 1000.0 / sample_rate,
            engine_period.as_secs_f32() * 1000.0
        );

        if let Err(e) = capture.start() {
            crate::log_stderr!("Audio start failed: {e}");
            set_capture_status(&capture_status, format!("audio: start failed ({e})"));
            sound_power.store(0.0);
            spectral_shared.store(SpectralData::default());
            std::thread::sleep(Duration::from_millis(750));
            continue;
        }

        set_capture_status(&capture_status, &capture_details);

        loop {
            let use_custom = use_polling_rate.load(Ordering::Relaxed);
            if use_custom != requested_polling
                || capture_buffer_ms.load().clamp(10.0, 200.0) != requested_buffer
            {
                break;
            }
            let sleep_duration = if use_custom {
                Duration::from_millis(polling_rate_ms.load().clamp(1.0, 100.0) as u64)
            } else {
                default_poll
            };
            if use_custom {
                std::thread::sleep(sleep_duration);
            } else if let Err(error) = capture.wait_for_packet(default_poll) {
                set_capture_status(
                    &capture_status,
                    format!("audio: reconnecting after wait error ({error})"),
                );
                break;
            }

            let selection_changed = *audio_source_selection
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                != requested_source;
            if selection_changed || last_source_check.elapsed() >= Duration::from_millis(500) {
                let sources = refresh_audio_sources(&audio_sources);
                let selection = audio_source_selection
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .clone();
                if sources
                    .resolve(selection.as_deref())
                    .map(|source| source.id.as_str())
                    != Some(source_id.as_str())
                {
                    capture_heartbeat.store(util::NO_CAPTURE_PACKET, Ordering::Relaxed);
                    sound_power.store(0.0);
                    spectral_shared.store(SpectralData::default());
                    set_capture_status(&capture_status, "switching audio source…");
                    break;
                }
                requested_source = selection;
                last_source_check = Instant::now();
            }

            let mut frames_read_this_tick: usize = 0;
            // read_samples can also panic on device invalidate — catch it.
            let read_result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                capture.read_samples::<(), _>(|samples, info| {
                    // Source changes and publication share this lock. Once the
                    // selector changes, an in-flight old packet cannot re-arm output.
                    let selection = audio_source_selection
                        .lock()
                        .unwrap_or_else(|e| e.into_inner());
                    if *selection != requested_source {
                        return Ok(());
                    }
                    if info.data_discontinuity {
                        buf.clear();
                        analysis_frames.clear();
                        analyzer = SpectralAnalyzer::new(sample_rate);
                        spectral_shared.store(SpectralData::default());
                        capture_epoch.fetch_add(1, Ordering::Relaxed);
                    }
                    let was_active = capture_active.load(Ordering::Acquire);
                    let active = activity.push(samples);
                    if active != was_active {
                        capture_active.store(false, Ordering::Release);
                        let epoch = capture_epoch.fetch_add(1, Ordering::AcqRel) + 1;
                        output.send_replace(OutputFrame::stopped(epoch));
                        buf.clear();
                        analysis_frames.clear();
                        analyzer = SpectralAnalyzer::new(sample_rate);
                        spectral_shared.store(SpectralData::default());
                        sound_power.store(0.0);
                        repaint.request_repaint();
                    }
                    capture_active.store(active, Ordering::Release);
                    buf.extend(samples.iter().copied());
                    frames_read_this_tick += samples.len() / channels;
                    let len = buf.len();
                    if len > buffer_size {
                        buf.drain(0..(len - buffer_size));
                    }
                    analysis_frames.push(samples, |window, _frame_end| {
                        spectral_shared.store(analyzer.analyze(window, channels));
                        repaint.request_repaint();
                    });
                    Ok(())
                })
            }));
            match read_result {
                Ok(Ok(())) => {}
                Ok(Err(e)) => {
                    crate::log_stderr!("Audio read failed, reinitializing capture: {e:?}");
                    set_capture_status(&capture_status, format!("audio: read error ({e:?})"));
                    sound_power.store(0.0);
                    spectral_shared.store(SpectralData::default());
                    break;
                }
                Err(_) => {
                    crate::log_stderr!("Audio read panicked; reinitializing capture");
                    set_capture_status(&capture_status, "audio: device blip — reinitializing…");
                    sound_power.store(0.0);
                    spectral_shared.store(SpectralData::default());
                    break;
                }
            }
            // Keep the same source selected through heartbeat/legacy publication.
            // The selector can then invalidate both without a late old-source write.
            let selection = audio_source_selection
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if *selection != requested_source {
                break;
            }
            if frames_read_this_tick == 0 {
                if last_packet_time.elapsed() >= Duration::from_millis(util::CAPTURE_STALE_MS) {
                    // WASAPI can return no packets during pause/device changes.
                    // Never turn the retained PCM window into fresh music.
                    sound_power.store(0.0);
                    if !starved {
                        starved = true;
                        capture_active.store(false, Ordering::Release);
                        output.send_replace(OutputFrame::stopped(
                            capture_epoch.load(Ordering::Acquire),
                        ));
                        repaint.request_repaint();
                        // Resuming the same stream must not authorize output
                        // produced before this gap while the UI catches up.
                        capture_epoch.fetch_add(1, Ordering::Relaxed);
                        buf.clear();
                        analysis_frames.clear();
                        analyzer = SpectralAnalyzer::new(sample_rate);
                        spectral_shared.store(SpectralData::default());
                        set_capture_status(
                            &capture_status,
                            "audio: waiting for playback — output stopped",
                        );
                    }
                    if last_packet_time.elapsed() >= Duration::from_secs(2) {
                        set_capture_status(&capture_status, "audio: reconnecting playback source…");
                        break;
                    }
                }
                continue;
            }
            last_packet_time = Instant::now();
            capture_heartbeat.store(app_now_ms(), Ordering::Relaxed);
            starved = false;

            let samples = buf.make_contiguous();
            if samples.is_empty() {
                sound_power.store(0.0);
                spectral_shared.store(SpectralData::default());

                if last_status_time.elapsed() >= Duration::from_secs(1) {
                    set_capture_status(
                        &capture_status,
                        format!(
                            "audio: waiting packets ({} Hz / {} ch / poll {} ms)",
                            format.sample_rate,
                            format.channels,
                            sleep_duration.as_millis()
                        ),
                    );
                    last_status_time = Instant::now();
                }
                continue;
            }

            // Legacy: low-pass filter + RMS (only when advanced processing is off)
            if !use_advanced.load(Ordering::Relaxed) {
                let rc = 1.0 / low_pass_freq.load().max(1.0);
                let filtered = util::low_pass(samples, sample_dt, rc, channels);
                let low_pass_rms = if filtered.is_empty() {
                    0.0
                } else {
                    let speeds = util::calculate_power(&filtered, channels);
                    sanitize_unit(util::avg(&speeds))
                };
                let raw_rms = if samples.is_empty() {
                    0.0
                } else {
                    let sum_sq: f32 = samples.iter().map(|s| s * s).sum();
                    sanitize_unit((sum_sq / samples.len() as f32).sqrt())
                };
                sound_power.store(low_pass_rms.max(raw_rms));
            } else {
                // Do not reuse a legacy RMS level after changing algorithms.
                sound_power.store(0.0);
            }

            if last_status_time.elapsed() >= Duration::from_secs(1) {
                set_capture_status(
                    &capture_status,
                    if capture_active.load(Ordering::Acquire) {
                        capture_details.clone()
                    } else {
                        format!("{} · silence — output stopped", capture_details)
                    },
                );
                last_status_time = Instant::now();
            }
        }
    }
}

fn refresh_audio_sources(shared: &Arc<Mutex<AudioSources>>) -> AudioSources {
    static DISCOVERY_FAILED: AtomicBool = AtomicBool::new(false);

    let discovered = enumerate_render_endpoints().map(|endpoints| {
        endpoints
            .into_iter()
            .map(|source| AudioSource {
                id: source.id,
                name: source.name,
                is_default: source.is_default,
            })
            .collect()
    });
    let (sources, result) = {
        let mut current = shared.lock().unwrap_or_else(|e| e.into_inner());
        let result = current.apply_discovery(discovered);
        (current.clone(), result)
    };
    // Log transitions outside the catalog lock, once per failure period.
    // The HRESULT identifies the failure without exposing endpoint IDs.
    match result {
        Ok(()) => {
            if DISCOVERY_FAILED.swap(false, Ordering::Relaxed) {
                crate::log_stderr!("Audio endpoint discovery recovered");
            }
        }
        Err(error) => {
            if !DISCOVERY_FAILED.swap(true, Ordering::Relaxed) {
                crate::log_stderr!(
                    "Audio endpoint discovery failed (Windows error 0x{:08X}); retaining the previous device list until discovery recovers",
                    error.0 as u32,
                );
            }
        }
    }
    sources
}

// ---------------------------------------------------------------------------
// GuiApp Construction
// ---------------------------------------------------------------------------

/// Install a condensed technical label font + a tabular mono readout font from
/// the Windows system fonts: Bahnschrift (DIN-style condensed, the cockpit/
/// console feel) for proportional text, Consolas for monospace readouts.
/// Falls back silently to egui defaults if a font file isn't present.
fn install_fonts(ctx: &egui::Context) {
    let mut fonts = egui::FontDefinitions::default();
    let mut changed = false;
    if let Ok(bytes) = std::fs::read("C:/Windows/Fonts/bahnschrift.ttf") {
        fonts.font_data.insert(
            "bahnschrift".to_owned(),
            egui::FontData::from_owned(bytes).into(),
        );
        fonts
            .families
            .entry(egui::FontFamily::Proportional)
            .or_default()
            .insert(0, "bahnschrift".to_owned());
        changed = true;
    }
    if let Ok(bytes) = std::fs::read("C:/Windows/Fonts/consola.ttf") {
        fonts.font_data.insert(
            "consolas".to_owned(),
            egui::FontData::from_owned(bytes).into(),
        );
        fonts
            .families
            .entry(egui::FontFamily::Monospace)
            .or_default()
            .insert(0, "consolas".to_owned());
        changed = true;
    }
    if changed {
        ctx.set_fonts(fonts);
    }
}

impl GuiApp {
    /// While the metronome runs the toy plays its short pulse; the user's own settings come back
    /// with the end of the sound. The delay and the ceiling set meanwhile stay.
    fn follow_metronome(&mut self) {
        use crate::timing_test::SyncPulse;
        if self.timing_test.metronome_running() {
            if self.sync_pulse.is_none() {
                // A finished FIND BOOM is the user's sound now, and must not tune itself to the boop.
                self.auto_lock.keep(&mut self.settings);
                self.sync_pulse = Some(SyncPulse::begin(&mut self.settings));
            }
            self.auto_lock.cancel();
            SyncPulse::hold(&mut self.settings);
        } else if let Some(pulse) = self.sync_pulse.take() {
            pulse.give_back(&mut self.settings);
        }
    }

    fn reset_audio_response(&mut self) {
        self.gate = Gate::new();
        self.beat_detector = BeatDetector::new();
        self.envelope.reset();
        self.gate_is_open = false;
        self.own_gate_open = false;
        self.second_voice = audio::SecondVoice::new();
        self.last_onset_strength = 0.0;
        self.last_spectral = SpectralData::default();
        self.smoothed_energy = 0.0;
        self.raw_energy = 0.0;
        self.input_level = 0.0;
        self.vibration_level = 0.0;
        self.motor2_level = 0.0;
        self.hold_start_time = None;
        self.output_delay.clear();
        self.output_delay_2.clear();
        self.processed_output.send_replace(OutputFrame::stopped(
            self.capture_epoch.load(Ordering::Relaxed),
        ));
    }

    fn new(server_addr: Option<String>, audio_only: bool, ctx: &CreationContext) -> Self {
        install_fonts(&ctx.egui_ctx);
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let client = None;
        let devices = Default::default();

        let (connection_state, connection_task) = if audio_only {
            (ConnectionState::AudioOnly, None)
        } else {
            let server_addr_clone = server_addr.clone();
            (
                ConnectionState::Connecting,
                Some(runtime.spawn(async move { util::start_bp_server(server_addr_clone).await })),
            )
        };

        let sound_power = SharedF32::new(0.0);
        let sound_power2 = sound_power.clone();
        let spectral_data = SharedSpectralData::new();
        let spectral_data2 = spectral_data.clone();
        let (processed_output, _) = tokio::sync::watch::channel(OutputFrame::default());
        let capture_status = Arc::new(Mutex::new(String::from("audio: starting")));
        let capture_status2 = capture_status.clone();
        let capture_heartbeat = Arc::new(AtomicU64::new(util::NO_CAPTURE_PACKET));
        let capture_heartbeat2 = capture_heartbeat.clone();
        let pipeline_heartbeat = Arc::new(AtomicU64::new(app_now_ms()));

        // Debug diagnostic: log heartbeat age so pipeline stalls (minimize,
        // window drag, hangs) are measurable during development.
        #[cfg(debug_assertions)]
        {
            let hb = pipeline_heartbeat.clone();
            runtime.spawn(async move {
                let mut interval = tokio::time::interval(Duration::from_secs(1));
                loop {
                    interval.tick().await;
                    let age = app_now_ms().saturating_sub(hb.load(Ordering::Relaxed));
                    crate::log_stderr!("[hb-probe] pipeline heartbeat age: {age}ms");
                }
            });
        }

        let mut settings = ctx.storage.map(Settings::load).unwrap_or_default();
        settings.sanitize();
        let audio_sources = Arc::new(Mutex::new(AudioSources::default()));
        let audio_sources2 = audio_sources.clone();
        let audio_source_selection = Arc::new(Mutex::new(settings.audio_source_id.clone()));
        let audio_source_selection2 = audio_source_selection.clone();
        let capture_epoch = Arc::new(AtomicU64::new(0));
        let capture_epoch2 = capture_epoch.clone();
        // Migrate the old ineffective negative nudge to a real delay-only
        // control, preserving a user's chosen positive delay across restarts.
        settings.trim_ms = settings.trim_ms.clamp(0.0, 500.0);
        // Recover from a stored preset name that no longer maps to a real preset:
        // legacy "Default" files, or a preset renamed/removed across versions.
        // An empty name means "custom" (user-edited) and must be left untouched.
        let stored_name = settings.current_preset_name.clone();
        // Legacy Android/desktop Chloe tempo macro names → catalog Deep 90 / Club 125 / Hard 140.
        let migrated_name = match stored_name.as_str() {
            n if n.eq_ignore_ascii_case("Chloe Loose") => Some("Deep 90"),
            n if n.eq_ignore_ascii_case("Chloe Medium") => Some("Club 125"),
            n if n.eq_ignore_ascii_case("Chloe Ultimate") => Some("Hard 140"),
            _ => None,
        };
        if let Some(new_name) = migrated_name {
            if let Some(preset) = presets::find_preset(new_name) {
                settings.apply_preset(&preset);
            }
        }
        let stored_name = settings.current_preset_name.clone();
        let is_unknown_named =
            !stored_name.is_empty() && presets::find_preset(&stored_name).is_none();
        if stored_name.eq_ignore_ascii_case("Default") || is_unknown_named {
            if let Some(preset) = presets::find_preset("Bass Drum") {
                settings.apply_preset(&preset);
            }
        }
        let low_pass_freq = settings.low_pass_freq.clone();
        let polling_rate_ms = settings.polling_rate_ms.clone();
        let capture_buffer_ms = settings.capture_buffer_ms.clone();
        let use_polling_rate = settings.use_polling_rate.clone();
        let use_advanced_shared = Arc::new(AtomicBool::new(settings.use_advanced_processing));
        let use_advanced_capture = use_advanced_shared.clone();
        let capture_active = Arc::new(AtomicBool::new(false));
        let capture_active2 = capture_active.clone();
        let capture_repaint = ctx.egui_ctx.clone();
        let capture_output = processed_output.clone();

        // Named so the panic-stop hook can recognize this thread's RECOVERED
        // panics (capture init is wrapped in catch_unwind + retry) and not
        // halt a running session for them.
        let _capture_thread = std::thread::Builder::new()
            .name("capture".to_string())
            .spawn(move || {
                capture_thread(
                    sound_power2,
                    spectral_data2,
                    low_pass_freq,
                    polling_rate_ms,
                    capture_buffer_ms,
                    use_polling_rate,
                    use_advanced_capture,
                    capture_status2,
                    capture_heartbeat2,
                    audio_sources2,
                    audio_source_selection2,
                    capture_epoch2,
                    capture_active2,
                    capture_repaint,
                    capture_output,
                )
            })
            .expect("failed to spawn audio capture thread");

        // Load embedded ChloeVibes PNG emblem for the cockpit header bar.
        // Uses chloevibes.png (valid PNG matching the window icon) rather than
        // assets/logo.png (which holds JPEG bytes while image has png-only enabled).
        let logo_texture = match image::load_from_memory(include_bytes!("../assets/chloevibes.png"))
        {
            Ok(img) => {
                let logo_size = [img.width() as usize, img.height() as usize];
                let logo_rgba = img.to_rgba8();
                let logo_color_image =
                    egui::ColorImage::from_rgba_unmultiplied(logo_size, logo_rgba.as_raw());
                Some(ctx.egui_ctx.load_texture(
                    "chloevibes-emblem",
                    logo_color_image,
                    egui::TextureOptions::LINEAR,
                ))
            }
            Err(e) => {
                crate::log_stderr!("Failed to load emblem: {e}");
                None
            }
        };

        GuiApp {
            runtime,
            client,
            connection_state,
            connection_task,
            server_addr,
            server_name: String::from("<not connected>"),
            capture_status,
            audio_sources,
            audio_source_selection,
            capture_epoch,
            last_capture_epoch: 0,
            devices,
            recent_disconnects: HashMap::new(),
            pipeline_heartbeat,
            capture_heartbeat,
            capture_active,
            scan_result: Arc::new(Mutex::new(None)),
            scan_op_in_flight: Arc::new(AtomicBool::new(false)),
            stop_all_error: Arc::new(Mutex::new(None)),
            sound_power,
            spectral_data,
            processed_output,
            _capture_thread,
            use_advanced_shared,
            is_scanning: false,
            show_settings: false,
            show_timing_test: false,
            timing_test: crate::timing_test::TimingTest::default(),
            sync_pulse: None,
            tap_tempo: crate::tap_tempo::TapTempo::default(),
            settings,
            vibration_level: 0.0,
            motor2_level: 0.0,
            hold_start_time: None,

            // New processors
            gate: Gate::new(),
            envelope: EnvelopeProcessor::new(),
            adsr_editor: crate::adsr_editor::AdsrEditor::default(),
            beat_detector: BeatDetector::new(),
            climax_engine: ClimaxEngine::new(),
            auto_lock: AutoLock::new(),
            last_spectral_sequence: 0,
            last_onset_strength: 0.0,
            last_spectral: SpectralData::default(),
            prev_spectral: None,
            gate_is_open: false,
            own_gate_open: false,
            second_voice: audio::SecondVoice::new(),
            climax_phase: 0.0,

            // Visualization history
            output_history: VecDeque::from(vec![0.0; HISTORY_LEN]),
            energy_history: VecDeque::from(vec![0.0; HISTORY_LEN]),
            trigger_history: VecDeque::from(vec![(0.0, false); HISTORY_LEN]),
            hit_this_frame: false,
            input_level: 0.0,
            smoothed_energy: 0.0,
            raw_energy: 0.0,
            using_rms_fallback: false,
            output_delay: util::OutputDelay::default(),
            output_delay_2: util::OutputDelay::default(),

            // Preset UI
            selected_preset_category: PresetCategory::Init,

            // Logo
            logo_texture,
        }
    }
}

// ---------------------------------------------------------------------------
// Main Update Loop
// ---------------------------------------------------------------------------

impl eframe::App for GuiApp {
    fn save(&mut self, storage: &mut dyn Storage) {
        // Save device settings if toggle is enabled
        if self.settings.save_device_settings {
            for device in self.devices.values() {
                let mut vibrators = Vec::new();
                let mut oscillators = Vec::new();
                let props = &device.props.lock().unwrap_or_else(|e| e.into_inner());
                for vibe in &props.vibrators {
                    vibrators.push(VibratorSettings {
                        is_enabled: vibe.is_enabled,
                        multiplier: vibe.multiplier,
                        min: vibe.min,
                        max: vibe.max,
                    });
                }
                for osc in &props.oscillators {
                    oscillators.push(OscillatorSettings {
                        is_enabled: osc.is_enabled,
                        multiplier: osc.multiplier,
                        min: osc.min,
                        max: osc.max,
                    });
                }
                let device_settings = DeviceSettings {
                    is_enabled: false,
                    multiplier: props.multiplier,
                    min: props.min,
                    max: props.max,
                    vibrators,
                    oscillators,
                };
                self.settings
                    .device_settings
                    .insert(device.name.clone(), device_settings);
            }
        }
        // Persistence guard: never let auto-save persist an active Auto-Lock.
        // A crash or quit mid-lock must not silently replace the user's tuned
        // settings, so the pre-lock values are swapped in for the write.
        if let Some(pulse) = &self.sync_pulse {
            // The same guard for the metronome's borrowed pulse.
            pulse.give_back(&mut self.settings);
            self.settings.save(storage);
            crate::timing_test::SyncPulse::hold(&mut self.settings);
        } else if let Some(snapshot) = self.auto_lock.pre_lock_snapshot() {
            let live = self.auto_lock.live_params(&self.settings);
            snapshot.apply(&mut self.settings);
            self.settings.save(storage);
            live.apply(&mut self.settings);
        } else {
            self.settings.save(storage);
        }
        storage.flush();
    }

    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        let capture_epoch = self.capture_epoch.load(Ordering::Relaxed);
        if capture_epoch != self.last_capture_epoch {
            self.last_capture_epoch = capture_epoch;
            self.auto_lock.cancel();
            self.reset_audio_response();
        }
        // Sync advanced processing flag with capture thread
        let mode_changed = self
            .use_advanced_shared
            .swap(self.settings.use_advanced_processing, Ordering::Relaxed)
            != self.settings.use_advanced_processing;
        if mode_changed {
            self.auto_lock.cancel();
            self.reset_audio_response();
            self.sound_power.store(0.0);
        }

        // Apply the Gold EICAS aviation cockpit theme (dark or daylight):
        // dark blue-gray or light anodized instrument panels, crisp telemetry,
        // restrained gold accents, hairline structure, and tactile bezels.
        let t = palette::Theme::for_dark(self.settings.use_dark_mode);
        let mut visuals = if self.settings.use_dark_mode {
            Visuals::dark()
        } else {
            Visuals::light()
        };
        {
            let cr = CornerRadius::same(4);
            let hairline = Stroke::new(1.0_f32, t.hairline);

            visuals.panel_fill = t.bg_primary;
            visuals.window_fill = t.bg_secondary;
            visuals.extreme_bg_color = t.well;
            visuals.faint_bg_color = t.panel_header;
            visuals.selection.bg_fill = t.selection_bg;
            visuals.selection.stroke = Stroke::new(1.0_f32, t.cyan);
            visuals.hyperlink_color = t.cyan;
            visuals.warn_fg_color = t.amber;
            visuals.error_fg_color = t.red;
            visuals.window_corner_radius = CornerRadius::same(6);
            visuals.window_stroke = Stroke::new(1.0_f32, t.hairline);

            let w = &mut visuals.widgets;
            // Labels, separators, frames
            w.noninteractive.bg_fill = t.bg_secondary;
            w.noninteractive.bg_stroke = hairline;
            w.noninteractive.fg_stroke = Stroke::new(1.0_f32, t.text_primary);
            w.noninteractive.corner_radius = cr;
            // Buttons / inputs at rest sit on bezel fill with hairline edge
            w.inactive.bg_fill = t.bg_tertiary;
            w.inactive.bg_stroke = hairline;
            w.inactive.fg_stroke = Stroke::new(1.0_f32, t.text_primary);
            w.inactive.corner_radius = cr;
            // Hovered: restrained lift + cyan bezel line
            w.hovered.bg_fill = t.edge_highlight;
            w.hovered.bg_stroke = Stroke::new(1.0_f32, t.cyan);
            w.hovered.fg_stroke = Stroke::new(1.0_f32, t.text_primary);
            w.hovered.corner_radius = cr;
            w.hovered.expansion = 0.5;
            // Active / pressed: cyan body, high-contrast accent text
            w.active.bg_fill = t.cyan;
            w.active.bg_stroke = Stroke::new(1.0_f32, t.cyan);
            w.active.fg_stroke = Stroke::new(1.0_f32, t.on_accent);
            w.active.corner_radius = cr;
            w.active.expansion = 0.5;
            // Open combo/menus
            w.open.bg_fill = t.panel_header;
            w.open.bg_stroke = Stroke::new(1.0_f32, t.gold_line);
            w.open.fg_stroke = Stroke::new(1.0_f32, t.text_primary);
            w.open.corner_radius = cr;
        }
        ctx.set_visuals(visuals);
        ctx.style_mut(|s| {
            s.spacing.item_spacing = vec2(7.0, 5.0);
            s.spacing.button_padding = vec2(9.0, 4.5);
        });

        // --- Pipeline heartbeat (dead-man watchdog time base) ---
        self.pipeline_heartbeat
            .store(app_now_ms(), Ordering::Relaxed);

        // Engine clock, shared by the pipeline and the Auto-Lock UI.
        let current_time_ms = {
            static START: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
            let start = START.get_or_init(Instant::now);
            start.elapsed().as_secs_f32() * 1000.0
        };

        // --- Definitive scan start/stop results ---
        // is_scanning reflects what the server actually did, not what we
        // hoped: a failed START leaves it off, a failed STOP leaves it ON.
        if let Some((was_start, err)) = self
            .scan_result
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            match err {
                None => self.is_scanning = was_start,
                Some(e) => {
                    self.is_scanning = !was_start;
                    let what = if was_start {
                        "Start scan failed"
                    } else {
                        "Stop scan failed"
                    };
                    self.connection_state = ConnectionState::Error(format!("{what}: {e}"));
                }
            }
        }

        // --- Server health check ---
        // A dead Intiface/websocket link used to leave the app claiming
        // "Connected" with dead output and no recovery UI short of restart.
        if matches!(self.connection_state, ConnectionState::Connected) {
            let alive = self.client.as_ref().map(|c| c.connected()).unwrap_or(false);
            if !alive {
                for (_, device) in self.devices.drain() {
                    device.abort_tasks();
                }
                self.client = None;
                self.is_scanning = false;
                self.connection_state =
                    ConnectionState::Error("Server connection lost".to_string());
            }
        }

        // --- Connection Handling ---
        if let Some(task) = self.connection_task.take() {
            if task.is_finished() {
                match self.runtime.block_on(task) {
                    Ok(Ok(client)) => {
                        let client = Arc::new(client);
                        self.server_name = client
                            .server_name()
                            .as_deref()
                            .unwrap_or("<unknown>")
                            .to_string();
                        register_panic_stop(self.runtime.handle().clone(), client.clone());
                        self.client = Some(client);
                        self.connection_state = ConnectionState::Connected;
                        // Always start looking for toys on connect. Manual
                        // toggle still works after; waiting on a checkbox that
                        // defaults false made it feel like "search then died".
                        if let Some(client) = &self.client {
                            let c = client.clone();
                            self.runtime.spawn(async move {
                                let _ = c.start_scanning().await;
                            });
                            self.is_scanning = true;
                        }
                    }
                    Ok(Err(e)) => {
                        self.connection_state =
                            ConnectionState::Error(format!("Connection failed: {e}"));
                    }
                    Err(e) => {
                        self.connection_state =
                            ConnectionState::Error(format!("Task panicked: {e:?}"));
                    }
                }
            } else {
                self.connection_task = Some(task);
            }
        }

        egui::CentralPanel::default()
            .frame(
                egui::Frame::central_panel(&ctx.style())
                    .inner_margin(egui::Margin::symmetric(12, 10)),
            )
            .show(ctx, |ui| {
            egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
            // ============================================================
            // COCKPIT HEADER BAR: Identity + Command Deck + Master Stop
            // ============================================================
            eicas_header_panel(ui, |ui| {
                // Row 1: Brand identity on left, Settings / Timing test / Stop all devices on right
                ui.horizontal_wrapped(|ui| {
                    if let Some(emblem) = &self.logo_texture {
                        ui.add(
                            egui::Image::new(emblem)
                                .fit_to_exact_size(vec2(24.0, 24.0))
                                .corner_radius(CornerRadius::same(4)),
                        );
                    }
                    ui.label(
                        RichText::new("CHLOE VIBES")
                            .size(15.0)
                            .strong()
                            .color(t.text_primary),
                    );
                    eicas_pill(
                        ui,
                        concat!("v", env!("CARGO_PKG_VERSION")),
                        t.gold,
                        t.gold_dim,
                        t.gold_line,
                    );
                    if ui.available_width() >= 660.0 {
                        ui.label(
                            RichText::new("AUDIO-REACTIVE HAPTICS")
                                .size(9.5)
                                .color(t.text_dim)
                                .monospace(),
                        );
                    }

                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let stop_btn = Button::new(
                            RichText::new("Stop all devices")
                                .strong()
                                .color(Color32::WHITE),
                        )
                        .fill(t.stop_red)
                        .stroke(Stroke::new(1.25_f32, t.stop_red_border))
                        .corner_radius(CornerRadius::same(4));
                        if ui.add_sized([126.0, 28.0], stop_btn).clicked() {
                            self.timing_test.stop();
                            if let Some(client) = &self.client {
                                // Verified stop: the result is checked and a failure is
                                // shown in red. Disabling every device also makes the
                                // per-device tasks send zeros within one 20ms tick, so
                                // the hardware stops even if this RPC fails.
                                let client = client.clone();
                                let err_slot = self.stop_all_error.clone();
                                self.runtime.spawn(async move {
                                    let res = client.stop_all_devices().await;
                                    *err_slot.lock().unwrap_or_else(|p| p.into_inner()) = match res {
                                        Ok(_) => None,
                                        Err(e) => Some(format!(
                                            "STOP COMMAND FAILED: {e} — power the device off"
                                        )),
                                    };
                                });
                                for device in self.devices.values_mut() {
                                    device.props.lock().unwrap_or_else(|e| e.into_inner()).is_enabled = false;
                                }
                            }
                        }

                        if ui.add_sized([90.0, 28.0], Button::new("Metronome")).on_hover_text("Line the toy up with the sound").clicked() {
                            self.show_timing_test = true;
                        }
                        if ui.add_sized([74.0, 28.0], Button::new("Settings")).clicked() {
                            self.show_settings = true;
                        }
                    });
                });

                ui.add_space(4.0);
                ui.separator();
                ui.add_space(3.0);

                // Row 2: Command Deck — Connection/Scan + FIND BOOM + TAP TEMPO
                ui.horizontal_wrapped(|ui| {
                    match self.connection_state {
                        ConnectionState::Error(_) => {
                            let conn_btn = Button::new(
                                RichText::new("Connect to Server")
                                    .strong()
                                    .color(t.text_primary),
                            )
                            .fill(t.bg_tertiary)
                            .stroke(Stroke::new(1.0_f32, t.gold_line));
                            if ui.add_sized([138.0, 28.0], conn_btn).clicked() {
                                self.connection_state = ConnectionState::Connecting;
                                let addr = self.server_addr.clone();
                                self.connection_task = Some(self.runtime.spawn(async move {
                                    util::start_bp_server(addr).await
                                }));
                            }
                        }
                        ConnectionState::Connected => {
                            if let Some(client) = &self.client {
                                let label = if self.is_scanning {
                                    "Stop scanning"
                                } else {
                                    "Start scanning"
                                };
                                let scan_btn = Button::new(
                                    RichText::new(label)
                                        .strong()
                                        .color(if self.is_scanning {
                                            t.on_accent
                                        } else {
                                            t.text_primary
                                        }),
                                )
                                .fill(if self.is_scanning {
                                    t.cyan
                                } else {
                                    t.bg_tertiary
                                })
                                .stroke(Stroke::new(
                                    1.0_f32,
                                    if self.is_scanning {
                                        t.cyan
                                    } else {
                                        t.hairline
                                    },
                                ));
                                // Never block the UI thread on a server
                                // round-trip: a slow/hung Intiface froze the
                                // whole app here. One op in flight at a time;
                                // is_scanning only changes when the server
                                // confirms (drained at frame start).
                                let scan_busy =
                                    self.scan_op_in_flight.load(Ordering::Relaxed);
                                if ui.add_enabled(!scan_busy, scan_btn).clicked() {
                                    let start = !self.is_scanning;
                                    self.scan_op_in_flight.store(true, Ordering::Relaxed);
                                    let client = client.clone();
                                    let slot = self.scan_result.clone();
                                    let in_flight = self.scan_op_in_flight.clone();
                                    self.runtime.spawn(async move {
                                        let res = if start {
                                            client.start_scanning().await
                                        } else {
                                            client.stop_scanning().await
                                        };
                                        *slot.lock().unwrap_or_else(|p| p.into_inner()) =
                                            Some((start, res.err().map(|e| e.to_string())));
                                        in_flight.store(false, Ordering::Relaxed);
                                    });
                                }
                            }
                        }
                        ConnectionState::AudioOnly => {
                            ui.add_enabled(
                                false,
                                Button::new(RichText::new("Audio only").monospace())
                                    .min_size(vec2(96.0, 28.0)),
                            );
                        }
                        ConnectionState::Connecting => {
                            ui.add_enabled(
                                false,
                                Button::new(
                                    RichText::new("Connecting…")
                                        .color(t.amber)
                                        .monospace(),
                                )
                                .min_size(vec2(106.0, 28.0)),
                            );
                        }
                    }

                    // FIND BOOM: listen → max-dynamic bass-drum sweet spot.
                    // Advanced pipeline only. After lock, tweak any slider —
                    // that takes ownership (or Revert / Keep).
                    if self.settings.use_advanced_processing {
                        let (al_fill, al_fg, al_border) = match self.auto_lock.state {
                            AutoLockState::Locked { .. } => (t.mint, t.on_accent, t.mint),
                            AutoLockState::Listening { .. } => (t.cyan, t.on_accent, t.cyan),
                            AutoLockState::NoLock { .. } => (t.amber, t.on_accent, t.amber),
                            AutoLockState::Idle => (t.cyan_dim, t.text_primary, t.cyan),
                        };
                        let al_btn = Button::new(
                            RichText::new(self.auto_lock.button_label(current_time_ms))
                                .color(al_fg)
                                .strong()
                                .monospace(),
                        )
                        .fill(al_fill)
                        .stroke(Stroke::new(1.0_f32, al_border));
                        let al_resp = ui.add_sized([126.0, 28.0], al_btn.truncate());
                        if al_resp.clicked() {
                            self.auto_lock.on_button(current_time_ms);
                        }
                        al_resp.on_hover_text(
                            "Play a track with bass, press FIND BOOM.\n\
                             It hears what your LPF / HPF lets through and fits the\n\
                             threshold and A D S R to the bass hits. Then tweak freely.",
                        );
                        if self.auto_lock.can_revert() {
                            if ui.small_button("Revert").clicked() {
                                self.auto_lock.revert(&mut self.settings);
                            }
                            if ui.small_button("Keep").clicked() {
                                self.auto_lock.keep(&mut self.settings);
                            }
                        }
                        let mut percent =
                            auto_lock::boom_intensity_of(&self.settings) * 100.0;
                        let intensity = ui
                            .add(
                                Slider::new(&mut percent, 0.0..=100.0)
                                    .fixed_decimals(0)
                                    .suffix("%")
                                    .text("Intensity"),
                            )
                            .on_hover_text(
                                "How hard the hits land. FIND BOOM starts at 80% and then keeps\n\
                                 your setting. Double-click for 80%.",
                            );
                        if intensity.changed() {
                            auto_lock::set_boom_intensity(&mut self.settings, percent / 100.0);
                        }
                        if intensity.double_clicked() {
                            auto_lock::set_boom_intensity(
                                &mut self.settings,
                                auto_lock::DEFAULT_BOOM_INTENSITY,
                            );
                        }
                    }

                    ui.separator();

                    let tap_btn = Button::new(
                        RichText::new("TAP TEMPO")
                            .strong()
                            .monospace()
                            .color(if self.tap_tempo.bpm.is_some() {
                                t.gold
                            } else {
                                t.text_primary
                            }),
                    )
                    .fill(if self.tap_tempo.bpm.is_some() {
                        t.gold_dim
                    } else {
                        t.bg_tertiary
                    })
                    .stroke(Stroke::new(
                        1.0_f32,
                        if self.tap_tempo.bpm.is_some() {
                            t.gold
                        } else {
                            t.gold_line
                        },
                    ))
                    .min_size(vec2(96.0, 28.0));
                    if ui
                        .add_enabled(self.settings.use_advanced_processing, tap_btn)
                        .on_hover_text("Tap four beats to guide prediction. Real audio still triggers output; presets and gates are unchanged.")
                        .clicked()
                    {
                        self.tap_tempo.tap(ctx.input(|i| i.time) * 1000.0);
                    }
                    let (tempo_text, tempo_color) = if !self.settings.use_advanced_processing {
                        ("Advanced mode only".into(), t.text_dim)
                    } else if let Some(bpm) = self.tap_tempo.bpm {
                        (format!("Manual {bpm:.1} BPM"), t.gold)
                    } else if self.tap_tempo.count() > 0 {
                        (format!("Tap {}/4", self.tap_tempo.count()), t.cyan)
                    } else if self.beat_detector.tempo_confidence > 0.6
                        && self.beat_detector.tempo_interval_ms > 0.0
                    {
                        (
                            format!(
                                "Detected {:.1} BPM",
                                60_000.0 / self.beat_detector.tempo_interval_ms
                            ),
                            t.mint,
                        )
                    } else {
                        ("Auto · listening".into(), t.text_secondary)
                    };
                    ui.label(
                        RichText::new(tempo_text)
                            .size(11.0)
                            .color(tempo_color)
                            .monospace(),
                    );
                    if ui
                        .add_enabled(self.tap_tempo.count() > 0, Button::new("Auto"))
                        .clicked()
                    {
                        self.tap_tempo.reset();
                    }
                });

                ui.add_space(3.0);

                // Row 3: Audio Source selector
                let sources = self.audio_sources.lock().unwrap_or_else(|e| e.into_inner()).clone();
                let previous_source = self.settings.audio_source_id.clone();
                ui.horizontal_wrapped(|ui| {
                    ui.label(
                        RichText::new("Audio source")
                            .size(10.5)
                            .color(t.text_secondary)
                            .monospace(),
                    );
                    ComboBox::from_id_salt("audio_source")
                        .width(ui.available_width().min(480.0))
                        .truncate()
                        .selected_text(sources.label(self.settings.audio_source_id.as_deref()))
                        .show_ui(ui, |ui| {
                            ui.selectable_value(&mut self.settings.audio_source_id, None, "Follow Windows default");
                            for source in &sources.available {
                                ui.selectable_value(&mut self.settings.audio_source_id, Some(source.id.clone()), &source.name);
                            }
                        })
                        .response
                        .on_hover_text("Capture music playing through these speakers or headphones. Windows default follows device changes automatically.");
                });
                if self.settings.audio_source_id != previous_source {
                    *self.audio_source_selection.lock().unwrap_or_else(|e| e.into_inner()) = self.settings.audio_source_id.clone();
                    self.capture_heartbeat.store(util::NO_CAPTURE_PACKET, Ordering::Relaxed);
                    self.auto_lock.cancel();
                    self.reset_audio_response();
                }

                // Fixed-height single-line EICAS status messages (layout-jitter safe)
                let (connection_message, connection_color) = match &self.connection_state {
                    ConnectionState::AudioOnly => ("Audio only — devices disconnected".to_owned(), t.text_secondary),
                    ConnectionState::Connecting => ("Connecting to device server…".to_owned(), t.amber),
                    ConnectionState::Error(message) => (format!("Connection error: {message}"), t.red),
                    ConnectionState::Connected => (format!("Server: {}", self.server_name), t.mint),
                };
                status_line(ui, &connection_message, connection_color);
                let audio_status = self.capture_status.lock().unwrap_or_else(|e| e.into_inner()).clone();
                let audio_fresh = util::capture_is_fresh(app_now_ms(), self.capture_heartbeat.load(Ordering::Relaxed));
                status_line(ui, &audio_status, if audio_fresh { t.cyan } else { t.amber });
                if self.settings.use_advanced_processing {
                    if let Some(report) = self.auto_lock.report_line() {
                        status_line(ui, &report, t.gold);
                    }
                }

                let stop_error = self
                    .stop_all_error
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .clone();
                if let Some(msg) = stop_error {
                    egui::Frame::NONE
                        .fill(t.red_dim)
                        .stroke(Stroke::new(1.0_f32, t.red))
                        .corner_radius(CornerRadius::same(4))
                        .inner_margin(egui::Margin::symmetric(8, 3))
                        .show(ui, |ui| {
                            status_line(ui, &msg, t.red);
                        });
                }
            });

            ui.add_space(6.0);

            // ============================================================
            // AUDIO PROCESSING PIPELINE
            // ============================================================
            let delta_time = ctx.input(|x| x.stable_dt);
            let main_mul = self.settings.main_volume;
            let mut undelayed_primary = 0.0;

            let capture_fresh = util::capture_is_fresh(
                app_now_ms(), self.capture_heartbeat.load(Ordering::Relaxed),
            );
            if !capture_fresh || !self.capture_active.load(Ordering::Acquire) {
                self.reset_audio_response();
                if self.settings.use_advanced_processing {
                    self.auto_lock.tick(current_time_ms, &self.last_spectral, 0.0, false, false, &mut self.settings);
                }
            } else if self.settings.use_advanced_processing {
                // ====== NEW PIPELINE (ChloeVibes-derived) ======
                self.beat_detector.set_manual_tempo(self.tap_tempo.bpm);

                // 1. Read spectral data from capture thread
                let spectral_frame = self.spectral_data.load_frame();
                let fresh_spectral = spectral_frame.sequence != self.last_spectral_sequence;
                if fresh_spectral {
                    self.prev_spectral = Some(self.last_spectral.clone());
                    self.last_spectral = spectral_frame.data;
                    self.last_spectral_sequence = spectral_frame.sequence;
                }

                // 2. Extract energy based on frequency mode
                let spectral_energy = SpectralAnalyzer::extract_energy(
                    &self.last_spectral,
                    self.settings.frequency_mode,
                    self.settings.target_frequency,
                );
                let spectral_energy = sanitize_unit(spectral_energy);
                let legacy_energy = sanitize_unit(self.sound_power.load());
                let spectral_rms = sanitize_unit(self.last_spectral.rms_power);
                let spectral_total = sanitize_unit(
                    self.last_spectral.band_energies.iter().copied().sum::<f32>()
                        / BAND_NAMES.len() as f32,
                );
                let using_rms_fallback =
                    spectral_total < 0.0008 && (spectral_rms > 0.003 || legacy_energy > 0.003);
                let capture_energy = if using_rms_fallback {
                    spectral_rms.max(legacy_energy)
                } else {
                    spectral_energy
                };
                let normalized_input = normalize_capture_energy(capture_energy);

                // 3. Input volume is the trigger's sensitivity and nothing else:
                // the gate hears the slider, the strength hears the same moment
                // at the preset's own volume (audio::fork_input).
                let strength_volume = self.settings.strength_volume;
                let sensitivity = audio::input_sensitivity(main_mul, strength_volume);
                let input = audio::fork_input(
                    normalized_input,
                    if main_mul == strength_volume {
                        normalized_input
                    } else {
                        normalize_capture_energy(capture_energy * sensitivity)
                    },
                    strength_volume,
                );
                let energy = input.energy;
                // The meters show what the trigger hears, on the threshold line's scale.
                let rise_alpha = smoothing_alpha(delta_time, self.settings.input_rise_ms);
                let fall_alpha = smoothing_alpha(delta_time, self.settings.input_fall_ms);
                if input.gate >= self.smoothed_energy {
                    self.smoothed_energy += (input.gate - self.smoothed_energy) * rise_alpha;
                } else {
                    self.smoothed_energy += (input.gate - self.smoothed_energy) * fall_alpha;
                }
                let stable_energy = sanitize_unit(self.smoothed_energy);
                self.input_level = input.gate;
                self.raw_energy = stable_energy;
                self.using_rms_fallback = using_rms_fallback;

                // 4. Gate FIRST (frozen chain: Spectral → Gate → Beat → …).
                // Opens on what crosses at the slider and at the preset's own volume;
                // what only a raised slider lets in belongs to the second voice (Android
                // parity). Same fresh-frame rule: close smoothing is per-call, so
                // duplicate ticks closed several times too fast.
                self.second_voice.set_sensitivity(sensitivity);
                let line = audio::trigger_line(self.settings.gate_threshold, main_mul);
                if fresh_spectral {
                    self.own_gate_open = self.gate.process(
                        input.gate.min(normalized_input),
                        normalized_input,
                        line,
                        self.settings.auto_gate_amount,
                        self.settings.gate_smoothing,
                    );
                    self.second_voice.hear(
                        input.gate,
                        normalized_input,
                        line,
                        self.settings.auto_gate_amount,
                        self.settings.gate_smoothing,
                    );
                }

                // 5. Beat detection + prefire (current-frame gate for prefire)
                let (detected_onset, onset_strength) = if fresh_spectral {
                    let flux = SpectralAnalyzer::extract_flux(
                        &self.last_spectral,
                        self.prev_spectral.as_ref(),
                        self.settings.frequency_mode,
                        self.settings.target_frequency,
                    );
                    let (onset, strength) = self
                        .beat_detector
                        .process(flux, current_time_ms);
                    self.last_onset_strength = strength;
                    (onset, strength)
                } else {
                    self.beat_detector.advance_time(current_time_ms);
                    (false, self.last_onset_strength)
                };

                // Predictive onset: tempo-locked pre-trigger so attack lands
                // on-beat. take_prefire injects strength floor + one-shot latch.
                // Uses THIS frame's gate (not stale prior-frame), and with INPUT
                // VOLUME down also the preset's own.
                let onset_already_played = detected_onset
                    && self.beat_detector.is_prefired_onset(current_time_ms);
                let real_envelope_onset = detected_onset && !onset_already_played;
                let onset_floor = self.settings.gate_threshold * 0.40;
                let loud_enough = input.heard.min(energy) > onset_floor;
                let loud_to_second = input.heard.max(energy) > onset_floor;
                let is_listening = self.own_gate_open && loud_enough
                    || self.second_voice.preset_gate_open() && loud_to_second;
                let (is_onset, onset_strength) = if !detected_onset && is_listening {
                    if let Some(pre_str) = self.beat_detector.take_prefire(current_time_ms) {
                        (true, pre_str)
                    } else {
                        (false, onset_strength)
                    }
                } else {
                    (real_envelope_onset, onset_strength)
                };

                // Single onset threshold 1.05 (matches envelope drive; kills
                // the old 1.02–1.05 dead band that ate weak real onsets).
                // Each voice takes the beats it hears itself.
                let onset_ok = is_onset && onset_strength > 1.05 && loud_enough;
                let second_onset = is_onset && onset_strength > 1.05 && loud_to_second;

                #[cfg(debug_assertions)]
                if onset_ok {
                    DIAG_ONSETS.fetch_add(1, Ordering::Relaxed);
                }

                // 6. Envelope ADSR (the big upgrade)
                let effective_threshold = self.gate.effective_threshold(
                    self.settings.gate_threshold,
                    self.settings.auto_gate_amount,
                );
                let settings = &self.settings;
                let centroid = self.last_spectral.spectral_centroid;
                let drive = |envelope: &mut EnvelopeProcessor,
                             attack_ms: f32,
                             gate_open: bool,
                             energy: f32,
                             is_onset: bool,
                             onset_strength: f32,
                             onset_already_played: bool| {
                    envelope.drive_with_onset_status(
                        gate_open,
                        energy,
                        is_onset,
                        onset_strength,
                        current_time_ms,
                        settings.trigger_mode,
                        effective_threshold,
                        settings.threshold_knee,
                        settings.dynamic_curve,
                        settings.binary_level,
                        settings.hybrid_blend,
                        attack_ms,
                        settings.decay_ms,
                        settings.sustain_level,
                        settings.release_ms,
                        settings.attack_curve,
                        settings.decay_curve,
                        settings.release_curve,
                        centroid,
                        onset_already_played,
                    )
                };
                // What a raised INPUT VOLUME adds is a second, soft voice. It goes first:
                // with the slider down it is the preset, unheard, and says how a late
                // kick starts.
                self.second_voice.step(
                    current_time_ms,
                    input.gate,
                    normalized_input,
                    effective_threshold,
                    strength_volume,
                    second_onset,
                    onset_strength,
                    onset_already_played,
                    |envelope, gate_open, energy, is_onset, onset_strength| {
                        drive(
                            envelope,
                            settings.attack_ms,
                            gate_open,
                            energy,
                            is_onset,
                            onset_strength,
                            onset_already_played,
                        )
                    },
                );
                let is_late_kick = self
                    .second_voice
                    .starts_late(current_time_ms, self.own_gate_open);
                let envelope_output = drive(
                    &mut self.envelope,
                    self.second_voice
                        .attack_ms(current_time_ms, settings.attack_ms),
                    self.own_gate_open,
                    if is_late_kick { self.second_voice.own_energy } else { energy },
                    onset_ok || is_late_kick,
                    if is_late_kick { self.second_voice.own_onset } else { onset_strength },
                    self.second_voice.is_played_ahead(onset_already_played),
                );

                let starts_pulse = onset_ok && self.envelope.triggered_at(current_time_ms);
                if !detected_onset
                    && self
                        .second_voice
                        .starts_preset_pulse(current_time_ms, starts_pulse)
                {
                    self.beat_detector.confirm_prefire(current_time_ms);
                }

                let voice_output = self.second_voice.join(
                    current_time_ms,
                    &self.envelope,
                    envelope_output,
                    self.own_gate_open,
                );
                self.gate_is_open = self.own_gate_open || self.second_voice.gate_open();
                self.hit_this_frame = self
                    .second_voice
                    .hits(current_time_ms, self.envelope.triggered_at(current_time_ms));

                // 7. Optional climax modulation layer. It builds on the music and the
                // beats at the preset's own volume, wherever INPUT VOLUME stands.
                let shaped_output = self.climax_engine.process_with_unheard_pulse(
                    voice_output,
                    energy,
                    self.own_gate_open || self.second_voice.preset_gate_open(),
                    onset_ok && self.own_gate_open || self.second_voice.preset_beat(),
                    onset_strength,
                    current_time_ms,
                    self.settings.climax_mode_enabled,
                    self.settings.climax_intensity,
                    self.settings.climax_build_up_ms,
                    self.settings.climax_tease_ratio,
                    self.settings.climax_tease_drop,
                    self.settings.climax_surge_boost,
                    self.settings.climax_pulse_depth,
                    self.settings.climax_pattern,
                    voice_output.max(self.second_voice.preset_level()),
                    self.own_gate_open,
                    self.second_voice.peak_late_ms(self.settings.attack_ms),
                );
                self.climax_phase = if self.settings.climax_mode_enabled {
                    self.climax_engine.phase_progress(
                        current_time_ms,
                        self.settings.climax_build_up_ms,
                    )
                } else {
                    0.0
                };

                // 8. Apply output range (min_vibe / max_vibe) + output gain via
                // the shared, parity-tested output mapping. Silence-class
                // (energy/gate/Idle OR envelope/climax silence_event) forces
                // true zero through map_output so min_vibe cannot re-enter rests.
                // Climax engine is NOT reset so minutes of build-up survive.
                let is_silent = energy < 0.005
                    && !self.own_gate_open
                    && self.envelope.state == audio::EnvelopeState::Idle
                    && !self.second_voice.is_playing;
                let silence_class_pre = is_silent
                    || (self.envelope.silence_event && !self.second_voice.is_playing)
                    || self.climax_engine.silence_event;
                let final_intensity = audio::map_output(
                    shaped_output,
                    self.settings.min_vibe,
                    self.settings.max_vibe,
                    self.settings.output_gain,
                    silence_class_pre,
                );
                undelayed_primary = final_intensity;

                // Delay the complete shaped phrase in elapsed time, including
                // its rests, instead of converting milliseconds into repaint counts.
                let trimmed_intensity = self.output_delay.push(
                    f64::from(current_time_ms), final_intensity, self.settings.trim_ms,
                );
                let silence_class = trimmed_intensity <= 0.001;
                if silence_class {
                    self.vibration_level = 0.0;
                } else {
                    let jump_up = trimmed_intensity - self.vibration_level;
                    let output_up_ms = if jump_up > 0.25 {
                        // Transient punch: ~8ms command rise (motor spin owns rest)
                        (self.settings.output_slew_ms * 0.15).clamp(1.0, 12.0)
                    } else {
                        (self.settings.output_slew_ms * 0.35).max(1.0)
                    };
                    let output_down_ms = self.settings.output_slew_ms.max(1.0);
                    let output_alpha = if trimmed_intensity >= self.vibration_level {
                        smoothing_alpha(delta_time, output_up_ms)
                    } else {
                        smoothing_alpha(delta_time, output_down_ms)
                    };
                    self.vibration_level +=
                        (trimmed_intensity - self.vibration_level) * output_alpha;
                    // Hard snap residual near-zero (exponential asymptote).
                    if trimmed_intensity <= 0.001 && self.vibration_level < 0.03 {
                        self.vibration_level = 0.0;
                    }
                }
                self.vibration_level = self.vibration_level.clamp(0.0, 1.0);

                // Debug diagnostic: one pipeline snapshot per ~second, for
                // chasing no-signal/oscillation reports against real settings.
                #[cfg(debug_assertions)]
                {
                    use std::sync::atomic::AtomicU32;
                    static DIAG_FRAME: AtomicU32 = AtomicU32::new(0);
                    if DIAG_FRAME.fetch_add(1, Ordering::Relaxed).is_multiple_of(60) {
                        let onsets = DIAG_ONSETS.swap(0, Ordering::Relaxed);
                        crate::log_stderr!(
                            "[pipe] e={:.5} stable={:.5} gate={} th_eff={:.4} auto={:.2} env={:?} out={:.4} trig={:?} minv={:.2} rmsfb={} conf={:.2} pred_in={:.0}ms str={:.2} onsets={}",
                            energy,
                            stable_energy,
                            self.gate_is_open,
                            self.gate.effective_threshold(
                                self.settings.gate_threshold,
                                self.settings.auto_gate_amount
                            ),
                            self.settings.auto_gate_amount,
                            self.envelope.state,
                            self.vibration_level,
                            self.settings.trigger_mode,
                            self.settings.min_vibe,
                            using_rms_fallback,
                            self.beat_detector.tempo_confidence,
                            self.beat_detector.predicted_next_onset_ms - current_time_ms,
                            onset_strength,
                            onsets
                        );
                    }
                }

                // AUTO-LOCK supervisor: observes this frame, manages the
                // listen/commit/glide state machine. Writes only whitelisted
                // Settings fields (docs/AUTO_LOCK_DESIGN.md).
                self.auto_lock.tick(current_time_ms, &self.last_spectral, normalized_input, using_rms_fallback, fresh_spectral, &mut self.settings);
            } else {
                // ====== LEGACY PIPELINE (original Chloe Vibes) ======
                // Auto-Lock only supervises the advanced pipeline.
                if !matches!(self.auto_lock.state, AutoLockState::Idle) {
                    self.auto_lock.cancel();
                }
                let source = sanitize_unit(self.sound_power.load());
                let sound_power = sanitize_unit(source * main_mul);
                self.input_level = source;
                self.smoothed_energy = source;
                self.raw_energy = sound_power;
                self.using_rms_fallback = false;
                self.climax_phase = 0.0;
                self.climax_engine.reset(current_time_ms);

                let mut persistent_level = self.vibration_level;

                if !self.settings.enable_persistence {
                    persistent_level = sound_power;
                    self.hold_start_time = None;
                } else {
                    if sound_power >= persistent_level {
                        persistent_level = sound_power;
                        self.hold_start_time = None;
                    } else {
                        match self.hold_start_time {
                            None => {
                                if self.settings.hold_delay_ms >= 1.0 {
                                    self.hold_start_time = Some(Instant::now());
                                } else {
                                    let rate =
                                        self.settings.decay_rate_per_sec;
                                    if rate <= 0.0 {
                                        persistent_level = sound_power;
                                    } else {
                                        persistent_level -= rate * delta_time;
                                        persistent_level =
                                            persistent_level.max(sound_power);
                                    }
                                }
                            }
                            Some(start_time) => {
                                let hold = Duration::from_millis(
                                    self.settings.hold_delay_ms as u64,
                                );
                                if start_time.elapsed() >= hold {
                                    let rate =
                                        self.settings.decay_rate_per_sec;
                                    if rate <= 0.0 {
                                        persistent_level = sound_power;
                                        self.hold_start_time = None;
                                    } else {
                                        persistent_level -= rate * delta_time;
                                        persistent_level =
                                            persistent_level.max(sound_power);
                                    }
                                }
                            }
                        }
                    }
                    persistent_level = persistent_level.max(0.0);
                }
                self.vibration_level = persistent_level.clamp(0.0, 1.0);
                undelayed_primary = self.vibration_level;
            }

            // Store processed output for device tasks
            let final_ceiling = if self.settings.use_advanced_processing {
                self.settings.max_vibe
            } else {
                1.0
            };
            self.vibration_level = util::limit_output(self.vibration_level, final_ceiling);

            // Secondary motor (motor 2):
            // - Climax ON → ClimaxEngine.motor2_output (spatial anti-phase arc)
            //   mapped through the same min/max/gain as motor 1.
            // - Climax OFF → treble spectral shadow of motor 1 (bass/body vs
            //   sizzle), legacy dual-motor music path.
            let is_silent = self.raw_energy < 0.005
                && !self.gate_is_open
                && self.envelope.state == audio::EnvelopeState::Idle
                && !self.second_voice.is_playing;
            let m2_silence = !capture_fresh || !self.capture_active.load(Ordering::Acquire) || is_silent
                || (self.envelope.silence_event && !self.second_voice.is_playing)
                || self.climax_engine.silence_event;
            let motor2_target = if m2_silence {
                0.0
            } else if self.settings.climax_mode_enabled {
                audio::map_output(
                    self.climax_engine.motor2_output,
                    self.settings.min_vibe,
                    self.settings.max_vibe,
                    self.settings.output_gain,
                    false,
                )
            } else {
                // Treble fraction = high bands (Hi-Mid..Air) / total band energy.
                let be = &self.last_spectral.band_energies;
                let low_e = be[0] + be[1] + be[2] + be[3];
                let high_e = be[4] + be[5] + be[6] + be[7];
                let total = low_e + high_e;
                let treble_frac = if total > 1e-9 { high_e / total } else { 0.0 };
                let treble_weight = (treble_frac * 3.0).clamp(0.0, 1.0);
                (undelayed_primary * treble_weight).clamp(0.0, 1.0)
            };
            let motor2_target = if capture_fresh {
                self.output_delay_2.push(f64::from(current_time_ms), motor2_target, self.settings.trim_ms)
            } else {
                0.0
            };
            if motor2_target <= 0.001 {
                self.motor2_level = 0.0;
            } else {
                let jump_up = motor2_target - self.motor2_level;
                let m2_up_ms = if jump_up > 0.25 {
                    (self.settings.output_slew_ms * 0.15).clamp(1.0, 12.0)
                } else {
                    (self.settings.output_slew_ms * 0.35).max(1.0)
                };
                let m2_down_ms = self.settings.output_slew_ms.max(1.0);
                let motor2_alpha = if motor2_target >= self.motor2_level {
                    smoothing_alpha(delta_time, m2_up_ms)
                } else {
                    smoothing_alpha(delta_time, m2_down_ms)
                };
                self.motor2_level += (motor2_target - self.motor2_level) * motor2_alpha;
                if motor2_target <= 0.001 && self.motor2_level < 0.03 {
                    self.motor2_level = 0.0;
                }
            }
            self.motor2_level = util::limit_output(self.motor2_level, final_ceiling);
            let output = OutputFrame::new([self.vibration_level, self.motor2_level], capture_epoch);
            self.processed_output.send_if_modified(|previous| {
                if *previous == output {
                    false
                } else {
                    *previous = output;
                    true
                }
            });

            // Push to visualization history
            self.output_history.push_back(self.vibration_level);
            if self.output_history.len() > HISTORY_LEN {
                self.output_history.pop_front();
            }
            self.energy_history.push_back(self.raw_energy);
            if self.energy_history.len() > HISTORY_LEN {
                self.energy_history.pop_front();
            }
            self.trigger_history
                .push_back((self.input_level, std::mem::take(&mut self.hit_this_frame)));
            if self.trigger_history.len() > HISTORY_LEN {
                self.trigger_history.pop_front();
            }

            // ============================================================
            // UI: EICAS Telemetry & Visualizations (Gold EICAS Cockpit)
            // ============================================================
            let total_devices = self.devices.len();
            let enabled_devices = self
                .devices
                .values()
                .filter(|d| d.props.lock().unwrap_or_else(|e| e.into_inner()).is_enabled)
                .count();
            let output_pct = self.vibration_level * 100.0;
            let input_pct = self.input_level * 100.0;
            let has_armed_output = matches!(self.connection_state, ConnectionState::Connected)
                && enabled_devices > 0;
            let output_live = has_armed_output && self.vibration_level > 0.005;

            let (out_badge, out_fg, out_bg, out_border, out_detail) = pipeline_telemetry_state(
                &self.connection_state,
                total_devices,
                enabled_devices,
                self.is_scanning,
                self.vibration_level,
                t,
            );

            let (dev_badge, dev_fg, dev_bg, dev_border, dev_detail) = match &self.connection_state {
                ConnectionState::AudioOnly => (
                    "DISCONNECTED",
                    t.text_secondary,
                    t.panel_header,
                    t.hairline,
                    "Diagnostic mode".to_owned(),
                ),
                ConnectionState::Error(_) => (
                    "OFFLINE",
                    t.red,
                    t.red_dim,
                    t.red,
                    "Reconnect required".to_owned(),
                ),
                ConnectionState::Connecting => (
                    "LINKING",
                    t.amber,
                    t.amber_dim,
                    t.amber,
                    "Contacting Intiface".to_owned(),
                ),
                ConnectionState::Connected if total_devices == 0 => (
                    if self.is_scanning { "SCANNING" } else { "0 LINKED" },
                    t.cyan,
                    t.panel_header,
                    t.hairline,
                    self.server_name.clone(),
                ),
                ConnectionState::Connected => (
                    if enabled_devices > 0 { "ENABLED" } else { "LINKED" },
                    if enabled_devices > 0 { t.mint } else { t.gold },
                    if enabled_devices > 0 {
                        t.mint_dim
                    } else {
                        t.gold_dim
                    },
                    if enabled_devices > 0 { t.mint } else { t.gold_line },
                    format!("{total_devices} toy(s) · {enabled_devices} in app"),
                ),
            };

            let capture_is_live = capture_fresh && self.capture_active.load(Ordering::Acquire);
            let filter_summary = if !self.settings.use_advanced_processing {
                format!("LP {:.0} Hz", self.settings.low_pass_freq.load())
            } else {
                match self.settings.frequency_mode {
                    FrequencyMode::Full => "FULL".to_owned(),
                    FrequencyMode::LowPass => {
                        format!("LP {:.0} Hz", self.settings.target_frequency)
                    }
                    FrequencyMode::HighPass => {
                        format!("HP {:.0} Hz", self.settings.target_frequency)
                    }
                    FrequencyMode::BandPass => {
                        format!("BP {:.0} Hz", self.settings.target_frequency)
                    }
                }
            };
            let active_preset_display = if self.settings.current_preset_name.is_empty() {
                "Custom".to_owned()
            } else {
                self.settings.current_preset_name.clone()
            };

            // Prominent EICAS Primary Pipeline & Device Telemetry Panel
            eicas_panel(ui, |ui| {
                panel_header(
                    ui,
                    "PIPELINE & DEVICE TELEMETRY",
                    t.gold,
                    Some((out_badge, out_fg)),
                );

                // Responsive 4-tile (wide) or 2x2 (narrow) EICAS readout strip
                let wide_strip = ui.available_width() >= 700.0;
                const TILE_MIN_H: f32 = 58.0;
                let draw_tile_output = |ui: &mut Ui| {
                    eicas_tile_fixed(ui, TILE_MIN_H, |ui| {
                        ui.horizontal(|ui| {
                            ui.label(
                                RichText::new("PIPELINE")
                                    .size(9.5)
                                    .color(t.text_dim)
                                    .monospace(),
                            )
                            .on_hover_text(
                                "Pre-device software pipeline level. Actual commands may be lower or 0% after device Cut-off/Cap/motor settings; does not verify wireless delivery or physical motion.",
                            );
                            eicas_pill(ui, out_badge, out_fg, out_bg, out_border).on_hover_text(
                                "Software pipeline/enable state only — never proves wireless delivery or physical motor response.",
                            );
                        });
                        let val_color = if output_live {
                            if self.vibration_level > 0.85 {
                                t.red
                            } else if self.vibration_level > 0.6 {
                                t.amber
                            } else {
                                t.mint
                            }
                        } else if self.vibration_level > 0.005 {
                            t.cyan
                        } else {
                            t.text_dim
                        };
                        ui.label(
                            RichText::new(format!("{output_pct:5.1}%"))
                                .size(18.0)
                                .strong()
                                .color(val_color)
                                .monospace(),
                        )
                        .on_hover_text(
                            "Pre-device software pipeline percentage (not confirmed motor actuation).",
                        );
                        ui.add(
                            egui::Label::new(
                                RichText::new(&out_detail)
                                    .size(9.5)
                                    .color(t.text_secondary)
                                    .monospace(),
                            )
                            .truncate(),
                        );
                    });
                };
                let draw_tile_devices = |ui: &mut Ui| {
                    eicas_tile_fixed(ui, TILE_MIN_H, |ui| {
                        ui.horizontal(|ui| {
                            ui.label(
                                RichText::new("DEVICE BUS")
                                    .size(9.5)
                                    .color(t.text_dim)
                                    .monospace(),
                            )
                            .on_hover_text(
                                "App-side link and enable count only — does not prove wireless delivery or physical motor response.",
                            );
                            eicas_pill(ui, dev_badge, dev_fg, dev_bg, dev_border).on_hover_text(
                                "App-side server link and enable state only — does not prove wireless delivery or physical motor response.",
                            );
                        });
                        ui.label(
                            RichText::new(format!("{enabled_devices}/{total_devices}"))
                                .size(18.0)
                                .strong()
                                .color(if enabled_devices > 0 {
                                    t.mint
                                } else if total_devices > 0 {
                                    t.gold
                                } else {
                                    t.text_dim
                                })
                                .monospace(),
                        );
                        ui.add(
                            egui::Label::new(
                                RichText::new(&dev_detail)
                                    .size(9.5)
                                    .color(t.text_secondary)
                                    .monospace(),
                            )
                            .truncate(),
                        );
                    });
                };
                let draw_tile_audio = |ui: &mut Ui| {
                    eicas_tile_fixed(ui, TILE_MIN_H, |ui| {
                        ui.horizontal(|ui| {
                            ui.label(
                                RichText::new("AUDIO IN")
                                    .size(9.5)
                                    .color(t.text_dim)
                                    .monospace(),
                            );
                            if capture_is_live {
                                eicas_pill(ui, "LIVE", t.mint, t.mint_dim, t.mint);
                            } else {
                                eicas_pill(ui, "STANDBY", t.amber, t.amber_dim, t.gold_line);
                            }
                        });
                        ui.label(
                            RichText::new(format!("{input_pct:5.1}%"))
                                .size(18.0)
                                .strong()
                                .color(if self.input_level > 0.005 {
                                    t.cyan
                                } else {
                                    t.text_dim
                                })
                                .monospace(),
                        );
                        let gate_caption = if !self.settings.use_advanced_processing {
                            "RMS MODE"
                        } else if self.using_rms_fallback {
                            if self.gate_is_open {
                                "GATE OPEN · RMS"
                            } else {
                                "GATE CLOSED · RMS"
                            }
                        } else if self.gate_is_open {
                            "GATE OPEN"
                        } else {
                            "GATE CLOSED"
                        };
                        let gate_col = if self.settings.use_advanced_processing
                            && self.using_rms_fallback
                        {
                            t.amber
                        } else if self.gate_is_open && self.settings.use_advanced_processing {
                            t.mint
                        } else {
                            t.text_dim
                        };
                        ui.add(
                            egui::Label::new(
                                RichText::new(gate_caption)
                                    .size(9.5)
                                    .color(gate_col)
                                    .monospace(),
                            )
                            .truncate(),
                        );
                    });
                };
                let draw_tile_engine = |ui: &mut Ui| {
                    eicas_tile_fixed(ui, TILE_MIN_H, |ui| {
                        ui.horizontal(|ui| {
                            ui.label(
                                RichText::new("ENGINE")
                                    .size(9.5)
                                    .color(t.text_dim)
                                    .monospace(),
                            );
                            let eng_tag = if self.settings.use_advanced_processing {
                                "FFT + ADSR"
                            } else {
                                "LEGACY RMS"
                            };
                            eicas_pill(ui, eng_tag, t.cyan, t.cyan_dim, t.cyan);
                        });
                        ui.add(
                            egui::Label::new(
                                RichText::new(format!("▸ {active_preset_display}"))
                                    .size(16.0)
                                    .strong()
                                    .color(t.gold)
                                    .monospace(),
                            )
                            .truncate(),
                        );
                        ui.add(
                            egui::Label::new(
                                RichText::new(format!(
                                    "{filter_summary} · RNG {:.0}–{:.0}%",
                                    self.settings.min_vibe * 100.0,
                                    self.settings.max_vibe * 100.0
                                ))
                                .size(9.5)
                                .color(t.text_secondary)
                                .monospace(),
                            )
                            .truncate(),
                        );
                    });
                };

                if wide_strip {
                    ui.columns(4, |cols| {
                        draw_tile_output(&mut cols[0]);
                        draw_tile_devices(&mut cols[1]);
                        draw_tile_audio(&mut cols[2]);
                        draw_tile_engine(&mut cols[3]);
                    });
                } else {
                    ui.columns(2, |cols| {
                        draw_tile_output(&mut cols[0]);
                        draw_tile_devices(&mut cols[1]);
                    });
                    ui.add_space(4.0);
                    ui.columns(2, |cols| {
                        draw_tile_audio(&mut cols[0]);
                        draw_tile_engine(&mut cols[1]);
                    });
                }

                ui.add_space(6.0);

                // Calibrated EICAS Master Pipeline & Input Gauge
                let gauge_size = vec2(ui.available_width(), 38.0);
                let (gauge_rect, gauge_resp) =
                    ui.allocate_exact_size(gauge_size, egui::Sense::hover());
                draw_master_output_gauge(
                    ui.painter(),
                    gauge_rect,
                    self.vibration_level,
                    self.input_level,
                    self.settings.min_vibe,
                    self.settings.max_vibe,
                    has_armed_output,
                    t,
                );
                gauge_resp.on_hover_text(
                    "Pre-device software pipeline gauge (and input bar below). Actual app commands may be lower or 0% after device Cut-off/Cap/motor settings; does not verify wireless delivery.",
                );

                ui.horizontal_wrapped(|ui| {
                    let out_caption = if has_armed_output {
                        format!("PIPELINE  {:.1}% (PRE-DEVICE · SOFTWARE STATE)", output_pct)
                    } else {
                        format!("PIPELINE  {:.1}% (PREVIEW · NO DEVICE ENABLED)", output_pct)
                    };
                    ui.label(
                        RichText::new(out_caption)
                            .size(9.5)
                            .color(if output_live {
                                t.mint
                            } else {
                                t.text_secondary
                            })
                            .monospace(),
                    );
                    ui.label(
                        RichText::new(format!("  INPUT  {:.1}%", input_pct))
                            .size(9.5)
                            .color(t.text_dim)
                            .monospace(),
                    );
                    if self.gate_is_open && self.settings.use_advanced_processing {
                        ui.label(
                            RichText::new("  GATE OPEN")
                                .size(9.5)
                                .color(t.mint)
                                .monospace(),
                        );
                    }
                    if self.settings.use_advanced_processing && self.using_rms_fallback {
                        ui.label(
                            RichText::new("  RMS FALLBACK")
                                .size(9.5)
                                .color(t.amber)
                                .monospace(),
                        );
                    }
                });
            });

            ui.add_space(6.0);

            if self.settings.use_advanced_processing {
                // ==========================================================
                // INSTRUMENT SCOPES: ENERGY GATE & 8-BAND SPECTRUM
                // ==========================================================
                let draw_gate_scope = |ui: &mut Ui| {
                    eicas_panel(ui, |ui| {
                        let gate_tag = if self.gate_is_open {
                            ("GATE OPEN", t.mint)
                        } else {
                            ("GATE CLOSED", t.text_dim)
                        };
                        panel_header(ui, "ENERGY GATE", t.mint, Some(gate_tag));
                        let desired = vec2(ui.available_width(), OUTPUT_HISTORY_HEIGHT);
                        let (rect, _) = ui.allocate_exact_size(desired, egui::Sense::hover());
                        draw_output_history(
                            ui.painter(),
                            rect,
                            &self.output_history,
                            &self.energy_history,
                            self.gate_is_open,
                            self.settings.gate_threshold,
                            t,
                        );
                    });
                };
                let draw_spec_scope = |ui: &mut Ui| {
                    eicas_panel(ui, |ui| {
                        panel_header(
                            ui,
                            "SPECTRUM",
                            t.cyan,
                            Some((&filter_summary, t.cyan)),
                        );
                        let desired = vec2(ui.available_width(), OUTPUT_HISTORY_HEIGHT);
                        let (rect, _) = ui.allocate_exact_size(desired, egui::Sense::hover());
                        draw_spectrum_bars(
                            ui.painter(),
                            rect,
                            &self.last_spectral.band_energies,
                            self.gate_is_open,
                            t,
                        );
                    });
                };

                if ui.available_width() >= 620.0 {
                    ui.columns(2, |cols| {
                        draw_gate_scope(&mut cols[0]);
                        draw_spec_scope(&mut cols[1]);
                    });
                } else {
                    draw_gate_scope(ui);
                    ui.add_space(4.0);
                    draw_spec_scope(ui);
                }

                ui.add_space(6.0);

                // ==========================================================
                // ENVELOPE EDITOR PANEL
                // ==========================================================
                eicas_panel(ui, |ui| {
                    panel_header(
                        ui,
                        "ENVELOPE",
                        t.mint,
                        Some(("Drag the handles to shape each pulse", t.text_dim)),
                    );
                    if crate::adsr_editor::show(
                        ui,
                        &mut self.adsr_editor,
                        &mut self.settings,
                        &self.envelope,
                    ) {
                        self.auto_lock.cancel();
                        mark_custom(&mut self.settings);
                    }
                });

                ui.add_space(6.0);

                // ==========================================================
                // ALGORITHM & PRESETS PANEL
                // ==========================================================
                eicas_panel(ui, |ui| {
                    panel_header(
                        ui,
                        "ALGORITHM & PRESETS",
                        t.gold,
                        Some((&active_preset_display, t.gold)),
                    );

                    ui.horizontal_wrapped(|ui| {
                        section_label(ui, "ALGORITHM", t.gold);

                        let legacy_active = !self.settings.use_advanced_processing;
                        let legacy_btn = Button::new(
                            RichText::new("Original Chloe Vibes (RMS)")
                                .size(10.0)
                                .monospace()
                                .color(if legacy_active {
                                    t.on_accent
                                } else {
                                    t.text_primary
                                }),
                        )
                        .fill(if legacy_active {
                            t.cyan
                        } else {
                            t.bg_tertiary
                        })
                        .stroke(Stroke::new(
                            1.0_f32,
                            if legacy_active {
                                t.cyan
                            } else {
                                t.hairline
                            },
                        ))
                        .corner_radius(CornerRadius::same(4));

                        if ui.add(legacy_btn).clicked() {
                            self.settings.use_advanced_processing = false;
                            self.settings.climax_mode_enabled = false;
                            self.envelope.reset();
                            self.second_voice = audio::SecondVoice::new();
                            self.climax_engine.reset(current_time_ms);
                            mark_custom(&mut self.settings);
                        }

                        let advanced_active = self.settings.use_advanced_processing;
                        let advanced_btn = Button::new(
                            RichText::new("Advanced FFT + ADSR")
                                .size(10.0)
                                .monospace()
                                .color(if advanced_active {
                                    t.on_accent
                                } else {
                                    t.text_primary
                                }),
                        )
                        .fill(if advanced_active {
                            t.cyan
                        } else {
                            t.bg_tertiary
                        })
                        .stroke(Stroke::new(
                            1.0_f32,
                            if advanced_active {
                                t.cyan
                            } else {
                                t.hairline
                            },
                        ))
                        .corner_radius(CornerRadius::same(4));

                        if ui.add(advanced_btn).clicked() {
                            self.settings.use_advanced_processing = true;
                            self.envelope.reset();
                            self.climax_engine.reset(current_time_ms);
                            mark_custom(&mut self.settings);
                        }
                    });

                    ui.label(
                        RichText::new("FFT spectrum -> gate -> trigger -> ADSR -> optional beat/climax modulation -> output range.")
                            .size(9.5)
                            .color(t.text_dim)
                            .monospace(),
                    );

                    ui.add_space(4.0);
                    ui.separator();
                    ui.add_space(3.0);

                    // PRESET SELECTOR — Synth-style patch browser
                    ui.horizontal_wrapped(|ui| {
                        section_label(ui, "PRESET", t.gold);

                        // Category tabs
                        for &cat in PresetCategory::all() {
                            let is_selected = self.selected_preset_category == cat;
                            let label = RichText::new(cat.label())
                                .size(9.5)
                                .monospace()
                                .color(if is_selected {
                                    t.text_primary
                                } else {
                                    t.text_secondary
                                });
                            let btn = Button::new(label)
                                .fill(if is_selected {
                                    t.cyan_dim
                                } else {
                                    t.bg_tertiary
                                })
                                .stroke(Stroke::new(
                                    1.0_f32,
                                    if is_selected {
                                        t.cyan
                                    } else {
                                        t.hairline
                                    },
                                ))
                                .corner_radius(CornerRadius::same(4));
                            if ui.add(btn).clicked() {
                                self.selected_preset_category = cat;
                            }
                        }

                        ui.add_space(6.0);
                        ui.label(
                            RichText::new(format!("▸ {}", active_preset_display))
                                .size(10.5)
                                .strong()
                                .color(t.gold)
                                .monospace(),
                        );
                    });

                    // Preset buttons for selected category
                    {
                        let category_presets =
                            presets::presets_in_category(self.selected_preset_category);
                        ui.horizontal_wrapped(|ui| {
                            if ui.available_width() >= 680.0 {
                                ui.add_space(68.0);
                            }
                            for preset in &category_presets {
                                let is_active = self.settings.current_preset_name == preset.name;
                                let btn_text = RichText::new(preset.name)
                                    .size(10.0)
                                    .monospace()
                                    .color(if is_active {
                                        t.on_accent
                                    } else {
                                        t.text_primary
                                    });
                                let btn = Button::new(btn_text)
                                    .fill(if is_active {
                                        t.cyan
                                    } else {
                                        t.panel_header
                                    })
                                    .stroke(Stroke::new(
                                        1.0_f32,
                                        if is_active {
                                            t.cyan
                                        } else {
                                            t.hairline
                                        },
                                    ))
                                    .corner_radius(CornerRadius::same(4));
                                let response = ui.add(btn);
                                if response.clicked() {
                                    self.auto_lock.cancel();
                                    self.settings.apply_preset(preset);
                                    self.reset_audio_response();
                                    self.climax_engine.reset(current_time_ms);
                                }
                                response.on_hover_text(preset.description);
                            }
                        });
                    }

                    ui.add_space(3.0);

                    ui.horizontal_wrapped(|ui| {
                        section_label(ui, "BOOM", t.gold);
                        ui.label(
                            RichText::new("Presets · or press FIND BOOM (top) to auto-tune")
                                .size(9.5)
                                .color(t.text_dim)
                                .monospace(),
                        );
                        if ui.button("Bass Drum").clicked() {
                            if let Some(preset) = presets::find_preset("Bass Drum") {
                                self.settings.apply_preset(&preset);
                            }
                            self.settings.use_advanced_processing = true;
                            self.settings.climax_mode_enabled = false;
                            self.auto_lock.cancel();
                            self.reset_audio_response();
                            self.climax_engine.reset(current_time_ms);
                        }
                        if ui.button("Deep 90").clicked() {
                            apply_chloe_rhythm_profile(
                                &mut self.settings,
                                ChloeRhythmProfile::Loose,
                            );
                            self.auto_lock.cancel();
                            self.reset_audio_response();
                            self.climax_engine.reset(current_time_ms);
                        }
                        if ui.button("Club 125").clicked() {
                            apply_chloe_rhythm_profile(
                                &mut self.settings,
                                ChloeRhythmProfile::Medium,
                            );
                            self.auto_lock.cancel();
                            self.reset_audio_response();
                            self.climax_engine.reset(current_time_ms);
                        }
                        if ui.button("Hard 140").clicked() {
                            apply_chloe_rhythm_profile(
                                &mut self.settings,
                                ChloeRhythmProfile::Ultimate,
                            );
                            self.auto_lock.cancel();
                            self.reset_audio_response();
                            self.climax_engine.reset(current_time_ms);
                        }
                    });
                });

                ui.add_space(6.0);

                // ==========================================================
                // SIGNAL GAIN, OUTPUT RANGE & FULL TUNING PANEL
                // ==========================================================
                eicas_panel(ui, |ui| {
                    panel_header(
                        ui,
                        "SIGNAL GAIN & OUTPUT RANGE",
                        t.cyan,
                        Some((
                            &format!(
                                "VOL {:.0}% · GAIN {:.2}x",
                                self.settings.main_volume * 100.0,
                                self.settings.output_gain
                            ),
                            t.cyan,
                        )),
                    );

                    ui.horizontal_wrapped(|ui| {
                        section_label(ui, "INPUT", t.text_secondary);
                        // Cubic taper: linear 0–500% crammed useful volume into a
                        // tiny left edge (tiny mouse moves = huge feel jumps).
                        let vol_max = 5.0_f32;
                        let mut vol_t = (self.settings.main_volume / vol_max)
                            .clamp(0.0, 1.0)
                            .powf(1.0 / 3.0);
                        let slider = ui.add(
                            Slider::new(&mut vol_t, 0.0..=1.0).text("Input volume"),
                        );
                        let slider = slider.on_hover_text(
                            "Sensitivity: how easily the music fires a hit. It never makes a hit stronger;\n\
                             Gain and Ceiling do that. Double-click for the preset's own.",
                        );
                        if slider.changed() {
                            self.settings.main_volume = vol_t.powi(3) * vol_max;
                            mark_custom(&mut self.settings);
                        }
                        if slider.double_clicked() {
                            self.settings.main_volume = self.settings.strength_volume;
                        }
                        eicas_pill(
                            ui,
                            &format!("{:.0}%", self.settings.main_volume * 100.0),
                            t.cyan,
                            t.panel_header,
                            t.hairline,
                        );
                    });

                    let wide_output = ui.available_width() >= 740.0;
                    let draw_gain_controls = |ui: &mut Ui, settings: &mut Settings| {
                        // Mild power taper so 1.0 isn't jammed mid-travel of 0–2.
                        let gain_max = 2.0_f32;
                        let mut gain_t = (settings.output_gain / gain_max)
                            .clamp(0.0, 1.0)
                            .powf(1.0 / 2.0);
                        let slider = ui.add(Slider::new(&mut gain_t, 0.0..=1.0).text("Gain"));
                        let slider = slider.on_hover_text(
                            "Final multiplier after range map. 1.0 = unity.",
                        );
                        if slider.changed() {
                            settings.output_gain = gain_t.powi(2) * gain_max;
                            mark_custom(settings);
                        }
                        if slider.double_clicked() {
                            settings.output_gain = defaults::OUTPUT_GAIN;
                        }
                        eicas_pill(
                            ui,
                            &format!("{:.2}", settings.output_gain),
                            t.cyan,
                            t.panel_header,
                            t.hairline,
                        );
                    };

                    slider_row(ui, |ui| {
                        section_label(ui, "OUTPUT", t.gold);
                        let slider = ui.add(
                            Slider::new(&mut self.settings.min_vibe, 0.0..=1.0)
                                .fixed_decimals(2)
                                .text("Floor"),
                        );
                        let slider = slider.on_hover_text(
                            "Minimum output level when active.\n\
                             Raise this to keep a base vibration always present.",
                        );
                        if slider.changed() {
                            mark_custom(&mut self.settings);
                        }
                        if slider.double_clicked() {
                            self.settings.min_vibe = defaults::MIN_VIBE;
                        }

                        let slider = ui.add(
                            Slider::new(&mut self.settings.max_vibe, 0.0..=1.0)
                                .fixed_decimals(2)
                                .text("Ceiling"),
                        );
                        let slider = slider.on_hover_text(
                            "Maximum output level. Limits intensity to protect\n\
                             the device or your... comfort threshold.",
                        );
                        if slider.changed() {
                            mark_custom(&mut self.settings);
                        }
                        if slider.double_clicked() {
                            self.settings.max_vibe = defaults::MAX_VIBE;
                        }

                        if wide_output {
                            draw_gain_controls(ui, &mut self.settings);
                        }
                    });
                    if !wide_output {
                        slider_row(ui, |ui| {
                            section_label(ui, "    ", t.text_dim);
                            draw_gain_controls(ui, &mut self.settings);
                        });
                    }

                    ui.add_space(3.0);
                    ui.separator();
                    ui.add_space(2.0);

                    ui.collapsing("Shape the response · full ADSR & tuning", |ui| {
                    ui.label(
                        RichText::new("Choose a preset or use FIND BOOM to start. Tune any part of the response here.")
                            .size(10.0)
                            .color(t.text_secondary),
                    );
                    ui.horizontal_wrapped(|ui| {
                        section_label(ui, "FREQ", t.text_secondary);
                    ComboBox::from_id_salt("freq_mode")
                        .selected_text(match self.settings.frequency_mode {
                            FrequencyMode::Full => "Full Range",
                            FrequencyMode::LowPass => "Low Pass",
                            FrequencyMode::HighPass => "High Pass",
                            FrequencyMode::BandPass => "Band Pass",
                        })
                        .show_ui(ui, |ui| {
                            let changed = false
                                | ui.selectable_value(
                                    &mut self.settings.frequency_mode,
                                    FrequencyMode::Full,
                                    "Full Range — all frequencies",
                                )
                                .changed()
                                | ui.selectable_value(
                                    &mut self.settings.frequency_mode,
                                    FrequencyMode::LowPass,
                                    "Low Pass — bass & sub only",
                                )
                                .changed()
                                | ui.selectable_value(
                                    &mut self.settings.frequency_mode,
                                    FrequencyMode::HighPass,
                                    "High Pass — treble & air only",
                                )
                                .changed()
                                | ui.selectable_value(
                                    &mut self.settings.frequency_mode,
                                    FrequencyMode::BandPass,
                                    "Band Pass — narrow range",
                                )
                                .changed();
                            if changed {
                                mark_custom(&mut self.settings);
                            }
                        });

                    if self.settings.frequency_mode != FrequencyMode::Full {
                        let slider = ui.add(
                            Slider::new(
                                &mut self.settings.target_frequency,
                                20.0..=8000.0,
                            )
                            .logarithmic(true)
                            .suffix(" Hz")
                            .text("Cutoff"),
                        );
                        if slider.changed() {
                            mark_custom(&mut self.settings);
                        }
                        if slider.double_clicked() {
                            self.settings.target_frequency =
                                defaults::TARGET_FREQUENCY;
                        }
                    }

                    // Polling rate (if enabled)
                    let is_custom =
                        self.settings.use_polling_rate.load(Ordering::Relaxed);
                    if is_custom {
                        ui.separator();
                        ui.label(
                            RichText::new("POLL")
                                .size(9.0)
                                .color(t.text_dim)
                                .monospace(),
                        );
                        let mut rate = self.settings.polling_rate_ms.load();
                        let slider = ui.add(
                            Slider::new(&mut rate, 1.0..=100.0)
                                .integer()
                                .logarithmic(true),
                        );
                        if slider.changed() {
                            self.settings.polling_rate_ms.store(rate);
                        }
                        if slider.double_clicked() {
                            self.settings
                                .polling_rate_ms
                                .store(defaults::POLLING_RATE_MS);
                        }
                    }
                });

                // Desktop WASAPI path is already low-latency — no delay/trim
                // on the main surface. Expert knobs live under OVERRIDE below.

                ui.add_space(2.0);

                // ==========================================================
                // THRESHOLD — when does vibration fire?
                // ==========================================================

                ui.horizontal(|ui| {
                    section_label(ui, "THRESHOLD", t.gold);

                    // Gate status indicator
                    let gate_text = if self.gate_is_open { "ON" } else { "OFF" };
                    let gate_color = if self.gate_is_open {
                        t.mint
                    } else {
                        t.text_dim
                    };
                    ui.label(
                        RichText::new(gate_text)
                            .size(9.0)
                            .color(gate_color)
                            .monospace(),
                    );

                    let slider = ui.add(
                        Slider::new(
                            &mut self.settings.gate_threshold,
                            0.0..=1.0,
                        )
                        .fixed_decimals(2),
                    );
                    let slider = slider.on_hover_text(
                        "How loud the music must be to vibrate.\n\
                         Higher can wait until a bass note swells, delaying the pulse.\n\
                         Lower starts earlier but may include extra notes.",
                    );
                    if slider.changed() {
                        mark_custom(&mut self.settings);
                    }
                    if slider.double_clicked() {
                        self.settings.gate_threshold =
                            defaults::GATE_THRESHOLD;
                    }
                });
                let (rect, wave) = ui.allocate_exact_size(
                    vec2(ui.available_width(), THRESHOLD_WAVE_HEIGHT),
                    egui::Sense::click_and_drag(),
                );
                let wave = wave.on_hover_text(
                    "What the gate hears, live. Drag the line between the quiet and the kicks.\n\
                     What rises over it vibrates; a beam marks every hit.",
                );
                if wave.clicked() || wave.dragged() {
                    if let Some(pointer) = wave.interact_pointer_pos() {
                        self.settings.gate_threshold =
                            threshold_at(rect.shrink(THRESHOLD_WAVE_PADDING), pointer.y);
                        mark_custom(&mut self.settings);
                    }
                }
                draw_threshold_wave(
                    ui.painter(),
                    rect,
                    &self.trigger_history,
                    self.settings.gate_threshold,
                    self.gate_is_open,
                    t,
                );

                ui.add_space(2.0);

                // ==========================================================
                // ADSR ENVELOPE — the shape of each vibration pulse
                // ==========================================================

                ui.horizontal(|ui| {
                    section_label(ui, "ENVELOPE", t.mint);
                    let slider = ui.add(
                        Slider::new(&mut self.settings.attack_ms, 0.5..=500.0)
                            .logarithmic(true)
                            .suffix("ms")
                            .text("Attack"),
                    );
                    let slider = slider.on_hover_text(
                        "Short attacks (under 50 ms) send an immediate punch.\n\
                         Longer attacks ramp gradually.",
                    );
                    if slider.changed() {
                        mark_custom(&mut self.settings);
                    }
                    if slider.double_clicked() {
                        self.settings.attack_ms = defaults::ATTACK_MS;
                    }

                    let slider = ui.add(
                        Slider::new(&mut self.settings.decay_ms, 1.0..=1000.0)
                            .logarithmic(true)
                            .suffix("ms")
                            .text("Decay"),
                    );
                    let slider = slider.on_hover_text(
                        "How long the boom lasts after the peak.",
                    );
                    if slider.changed() {
                        mark_custom(&mut self.settings);
                    }
                    if slider.double_clicked() {
                        self.settings.decay_ms = defaults::DECAY_MS;
                    }
                });
                ui.horizontal(|ui| {
                    section_label(ui, "    ", t.text_dim);
                    let slider = ui.add(
                        Slider::new(&mut self.settings.sustain_level, 0.0..=1.0)
                            .fixed_decimals(2)
                            .text("Sustain"),
                    );
                    let slider = slider.on_hover_text(
                        "Low (~0.1) = silence between hits (boom).\n\
                         High = continuous ride while music is loud.",
                    );
                    if slider.changed() {
                        mark_custom(&mut self.settings);
                    }
                    if slider.double_clicked() {
                        self.settings.sustain_level = defaults::SUSTAIN_LEVEL;
                    }

                    let slider = ui.add(
                        Slider::new(&mut self.settings.release_ms, 1.0..=2000.0)
                            .logarithmic(true)
                            .suffix("ms")
                            .text("Release"),
                    );
                    let slider = slider.on_hover_text(
                        "How fast it dies when the hit/music stops.",
                    );
                    if slider.changed() {
                        mark_custom(&mut self.settings);
                    }
                    if slider.double_clicked() {
                        self.settings.release_ms = defaults::RELEASE_MS;
                    }
                });

                ui.add_space(2.0);

                // ==========================================================
                // OVERRIDE — expert only (defaults from FIND BOOM / presets)
                // ==========================================================
                // Plain string header — RichText headers have glitched collapse
                // state recovery on some egui versions.
                ui.collapsing("Trigger, curves & timing", |ui| {
                        ui.label(
                            RichText::new(
                                "FIND BOOM / presets already set these. Only open if you need to hand-tune.",
                            )
                            .size(10.0)
                            .color(t.text_dim),
                        );
                        ui.add_space(4.0);

                        // Trigger mode + punch extras (reflow at narrow widths so sliders never clip)
                        let wide_trigger = ui.available_width() >= 840.0;
                        let draw_trigger_secondary = |ui: &mut Ui, settings: &mut Settings| {
                            if matches!(settings.trigger_mode, TriggerMode::Hybrid) {
                                let slider = ui.add(
                                    Slider::new(
                                        &mut settings.hybrid_blend,
                                        0.0..=1.0,
                                    )
                                    .fixed_decimals(2)
                                    .text("Punch mix"),
                                );
                                if slider.changed() {
                                    mark_custom(settings);
                                }
                            }
                            if matches!(
                                settings.trigger_mode,
                                TriggerMode::Dynamic | TriggerMode::Hybrid
                            ) {
                                let slider = ui.add(
                                    Slider::new(
                                        &mut settings.dynamic_curve,
                                        0.4..=2.4,
                                    )
                                    .fixed_decimals(2)
                                    .text("Curve"),
                                );
                                if slider.changed() {
                                    mark_custom(settings);
                                }
                            }
                        };
                        slider_row(ui, |ui| {
                            ui.label(
                                RichText::new("Trigger")
                                    .size(10.0)
                                    .color(t.text_dim)
                                    .monospace(),
                            );
                            ComboBox::from_id_salt("trigger_mode")
                                .selected_text(match self.settings.trigger_mode {
                                    TriggerMode::Dynamic => "Follow loudness",
                                    TriggerMode::Binary => "On/Off punch",
                                    TriggerMode::Hybrid => "Hybrid punch",
                                })
                                .show_ui(ui, |ui| {
                                    let changed = false
                                        | ui.selectable_value(
                                            &mut self.settings.trigger_mode,
                                            TriggerMode::Dynamic,
                                            "Follow loudness",
                                        )
                                        .changed()
                                        | ui.selectable_value(
                                            &mut self.settings.trigger_mode,
                                            TriggerMode::Binary,
                                            "On/Off punch",
                                        )
                                        .changed()
                                        | ui.selectable_value(
                                            &mut self.settings.trigger_mode,
                                            TriggerMode::Hybrid,
                                            "Hybrid punch",
                                        )
                                        .changed();
                                    if changed {
                                        mark_custom(&mut self.settings);
                                    }
                                });

                            if matches!(
                                self.settings.trigger_mode,
                                TriggerMode::Binary | TriggerMode::Hybrid
                            ) {
                                let slider = ui.add(
                                    Slider::new(
                                        &mut self.settings.binary_level,
                                        0.0..=1.0,
                                    )
                                    .fixed_decimals(2)
                                    .text("Punch"),
                                );
                                if slider.changed() {
                                    mark_custom(&mut self.settings);
                                }
                            }
                            if wide_trigger {
                                draw_trigger_secondary(ui, &mut self.settings);
                            }
                        });
                        if !wide_trigger
                            && matches!(
                                self.settings.trigger_mode,
                                TriggerMode::Dynamic | TriggerMode::Hybrid
                            )
                        {
                            slider_row(ui, |ui| {
                                draw_trigger_secondary(ui, &mut self.settings);
                            });
                        }

                        ui.horizontal(|ui| {
                            ui.label(
                                RichText::new("Smooth")
                                    .size(10.0)
                                    .color(t.text_dim)
                                    .monospace(),
                            );
                            self.settings.output_slew_ms =
                                self.settings.output_slew_ms.clamp(1.0, 220.0);
                            let slew = ui.add(
                                Slider::new(
                                    &mut self.settings.output_slew_ms,
                                    1.0..=220.0,
                                )
                                .logarithmic(true)
                                .suffix("ms")
                                .text("Motor ramp"),
                            );
                            let slew = slew.on_hover_text(
                                "Softens steps between motor levels.\n\
                                 Lower = snappier. Leave alone unless it feels harsh.",
                            );
                            if slew.changed() {
                                mark_custom(&mut self.settings);
                            }
                            if slew.double_clicked() {
                                self.settings.output_slew_ms = defaults::OUTPUT_SLEW_MS;
                            }

                            let knee = ui.add(
                                Slider::new(
                                    &mut self.settings.threshold_knee,
                                    0.0..=0.35,
                                )
                                .fixed_decimals(2)
                                .text("Edge soft"),
                            );
                            if knee.changed() {
                                mark_custom(&mut self.settings);
                            }
                        });

                        let wide_curves = ui.available_width() >= 600.0;
                        let mut curves_changed = false;
                        slider_row(ui, |ui| {
                            ui.label(
                                RichText::new("Curves")
                                    .size(10.0)
                                    .color(t.text_dim)
                                    .monospace(),
                            );
                            let s1 = ui.add(
                                Slider::new(
                                    &mut self.settings.attack_curve,
                                    0.1..=4.0,
                                )
                                .fixed_decimals(1)
                                .text("A"),
                            );
                            let s2 = ui.add(
                                Slider::new(
                                    &mut self.settings.decay_curve,
                                    0.1..=4.0,
                                )
                                .fixed_decimals(1)
                                .text("D"),
                            );
                            curves_changed |= s1.changed() || s2.changed();
                            if wide_curves {
                                let s3 = ui.add(
                                    Slider::new(
                                        &mut self.settings.release_curve,
                                        0.1..=4.0,
                                    )
                                    .fixed_decimals(1)
                                    .text("R"),
                                );
                                curves_changed |= s3.changed();
                            }
                        });
                        if !wide_curves {
                            slider_row(ui, |ui| {
                                let s3 = ui.add(
                                    Slider::new(
                                        &mut self.settings.release_curve,
                                        0.1..=4.0,
                                    )
                                    .fixed_decimals(1)
                                    .text("R"),
                                );
                                curves_changed |= s3.changed();
                            });
                        }
                        if curves_changed {
                            mark_custom(&mut self.settings);
                        }

                        // Windows loopback is already tight — trim stays 0 unless
                        // someone is on a weird path and needs a nudge.
                        ui.horizontal(|ui| {
                            ui.label(
                                RichText::new("Rare")
                                    .size(10.0)
                                    .color(t.text_dim)
                                    .monospace(),
                            );
                            let trim = ui.add(
                                Slider::new(
                                    &mut self.settings.trim_ms,
                                    0.0..=500.0,
                                )
                                .suffix("ms")
                                .text("Output delay"),
                            );
                            let trim = trim.on_hover_text(
                                "Delays both motor channels when haptics arrive before the audio.\n\
                                 Zero adds no delay. Beat prediction handles anticipation separately.",
                            );
                            if trim.changed() {
                                mark_custom(&mut self.settings);
                            }
                            if trim.double_clicked() {
                                self.settings.trim_ms = 0.0;
                            }
                            if ui
                                .button("Reset sync")
                                .on_hover_text("Remove added output delay")
                                .clicked()
                            {
                                self.settings.trim_ms = 0.0;
                                mark_custom(&mut self.settings);
                            }
                        });
                });

                ui.add_space(2.0);

                // ==========================================================
                // CLIMAX ENGINE - Long-cycle build/tease/surge modulation
                // ==========================================================
                ui.horizontal(|ui| {
                    section_label(ui, "CLIMAX", t.gold);
                    let changed = ui
                        .checkbox(
                            &mut self.settings.climax_mode_enabled,
                            "Enable",
                        )
                        .on_hover_text(
                            "Adds a longer build-up cycle with tease dips,\n\
                             end surges, and faster micro-pulses.",
                        )
                        .changed();
                    if changed {
                        if self.settings.climax_mode_enabled {
                            self.climax_engine.reset(current_time_ms);
                        }
                        mark_custom(&mut self.settings);
                    }

                    if self.settings.climax_mode_enabled {
                        ui.label(
                            RichText::new(format!(
                                "CYCLE {:>5.1}%",
                                self.climax_phase * 100.0
                            ))
                            .size(9.0)
                            .color(t.mint)
                            .monospace(),
                        );
                        if ui.button("Reset").clicked() {
                            self.climax_engine.reset(current_time_ms);
                        }
                    }
                });

                if self.settings.climax_mode_enabled {
                    ui.horizontal(|ui| {
                        let intensity = ui.add(
                            Slider::new(
                                &mut self.settings.climax_intensity,
                                0.0..=1.0,
                            )
                            .fixed_decimals(2)
                            .text("Heat"),
                        );
                        let intensity = intensity.on_hover_text(
                            "How strongly climax modulation pushes output upward.",
                        );
                        if intensity.changed() {
                            mark_custom(&mut self.settings);
                        }
                        if intensity.double_clicked() {
                            self.settings.climax_intensity =
                                defaults::CLIMAX_INTENSITY;
                        }

                        let mut build_secs =
                            self.settings.climax_build_up_ms / 1000.0;
                        let cycle = ui.add(
                            Slider::new(&mut build_secs, 8.0..=240.0)
                                .fixed_decimals(0)
                                .suffix("s")
                                .text("Cycle"),
                        );
                        let cycle = cycle.on_hover_text(
                            "Duration of one full build cycle.\n\
                             Lower values ramp faster; higher values edge longer.",
                        );
                        if cycle.changed() {
                            self.settings.climax_build_up_ms =
                                build_secs * 1000.0;
                            mark_custom(&mut self.settings);
                        }
                        if cycle.double_clicked() {
                            self.settings.climax_build_up_ms =
                                defaults::CLIMAX_BUILD_UP_MS;
                        }
                    });

                    let wide_climax = ui.available_width() >= 880.0;
                    let draw_climax_secondary = |ui: &mut Ui, settings: &mut Settings| {
                        let surge_boost = ui.add(
                            Slider::new(
                                &mut settings.climax_surge_boost,
                                0.0..=1.20,
                            )
                            .fixed_decimals(2)
                            .text("Surge"),
                        );
                        if surge_boost.changed() {
                            mark_custom(settings);
                        }
                        if surge_boost.double_clicked() {
                            settings.climax_surge_boost =
                                defaults::CLIMAX_SURGE_BOOST;
                        }

                        let pulse_depth = ui.add(
                            Slider::new(
                                &mut settings.climax_pulse_depth,
                                0.0..=0.45,
                            )
                            .fixed_decimals(2)
                            .text("Pulse"),
                        );
                        if pulse_depth.changed() {
                            mark_custom(settings);
                        }
                        if pulse_depth.double_clicked() {
                            settings.climax_pulse_depth =
                                defaults::CLIMAX_PULSE_DEPTH;
                        }
                    };
                    slider_row(ui, |ui| {
                        let tease_ratio = ui.add(
                            Slider::new(
                                &mut self.settings.climax_tease_ratio,
                                0.05..=0.50,
                            )
                            .fixed_decimals(2)
                            .text("Tease Span"),
                        );
                        if tease_ratio.changed() {
                            mark_custom(&mut self.settings);
                        }
                        if tease_ratio.double_clicked() {
                            self.settings.climax_tease_ratio =
                                defaults::CLIMAX_TEASE_RATIO;
                        }

                        let tease_drop = ui.add(
                            Slider::new(
                                &mut self.settings.climax_tease_drop,
                                0.0..=0.90,
                            )
                            .fixed_decimals(2)
                            .text("Tease Dip"),
                        );
                        if tease_drop.changed() {
                            mark_custom(&mut self.settings);
                        }
                        if tease_drop.double_clicked() {
                            self.settings.climax_tease_drop =
                                defaults::CLIMAX_TEASE_DROP;
                        }

                        if wide_climax {
                            draw_climax_secondary(ui, &mut self.settings);
                        }
                    });
                    if !wide_climax {
                        slider_row(ui, |ui| {
                            draw_climax_secondary(ui, &mut self.settings);
                        });
                    }

                    ui.horizontal(|ui| {
                        ui.label(
                            RichText::new("Pattern")
                                .size(9.0)
                                .color(t.text_dim)
                                .monospace(),
                        );
                        ComboBox::from_id_salt("climax_pattern")
                            .selected_text(match self.settings.climax_pattern {
                                ClimaxPattern::Wave => "Wave",
                                ClimaxPattern::Stairs => "Stairs",
                                ClimaxPattern::Surge => "Surge",
                            })
                            .show_ui(ui, |ui| {
                                let changed = false
                                    | ui
                                        .selectable_value(
                                            &mut self.settings.climax_pattern,
                                            ClimaxPattern::Wave,
                                            "Wave - smooth rise",
                                        )
                                        .changed()
                                    | ui
                                        .selectable_value(
                                            &mut self.settings.climax_pattern,
                                            ClimaxPattern::Stairs,
                                            "Stairs - stepped climb",
                                        )
                                        .changed()
                                    | ui
                                        .selectable_value(
                                            &mut self.settings.climax_pattern,
                                            ClimaxPattern::Surge,
                                            "Surge - hard end ramp",
                                        )
                                        .changed();
                                if changed {
                                    mark_custom(&mut self.settings);
                                }
                            });

                        ui.add_space(8.0);
                        ui.label(
                            RichText::new("Profiles")
                                .size(9.0)
                                .color(t.text_dim)
                                .monospace(),
                        );
                        if ui.button("Edge").clicked() {
                            apply_climax_profile(
                                &mut self.settings,
                                ClimaxProfile::Edge,
                            );
                        }
                        if ui.button("Overload").clicked() {
                            apply_climax_profile(
                                &mut self.settings,
                                ClimaxProfile::Overload,
                            );
                        }
                        if ui.button("Punisher").clicked() {
                            apply_climax_profile(
                                &mut self.settings,
                                ClimaxProfile::Punisher,
                            );
                        }
                    });
                }

                ui.add_space(2.0);
                });
                }); // end SIGNAL GAIN & OUTPUT RANGE eicas_panel
            } else {
                // --- Legacy pipeline UI (also exposes Algorithm switcher cleanly) ---
                eicas_panel(ui, |ui| {
                    panel_header(
                        ui,
                        "ALGORITHM & LEGACY RMS CONTROLS",
                        t.gold,
                        Some(("LEGACY RMS", t.cyan)),
                    );
                    ui.horizontal_wrapped(|ui| {
                        section_label(ui, "ALGORITHM", t.gold);
                        let legacy_btn = Button::new(
                            RichText::new("Original Chloe Vibes (RMS)")
                                .size(10.0)
                                .monospace()
                                .color(t.on_accent),
                        )
                        .fill(t.cyan)
                        .stroke(Stroke::new(1.0_f32, t.cyan))
                        .corner_radius(CornerRadius::same(4));
                        let _ = ui.add(legacy_btn);

                        let advanced_btn = Button::new(
                            RichText::new("Advanced FFT + ADSR")
                                .size(10.0)
                                .monospace()
                                .color(t.text_primary),
                        )
                        .fill(t.bg_tertiary)
                        .stroke(Stroke::new(1.0_f32, t.hairline))
                        .corner_radius(CornerRadius::same(4));
                        if ui.add(advanced_btn).clicked() {
                            self.settings.use_advanced_processing = true;
                            self.envelope.reset();
                            self.climax_engine.reset(current_time_ms);
                            mark_custom(&mut self.settings);
                        }
                    });
                    ui.label(
                        RichText::new("RMS loudness -> volume scaling -> optional hold/decay persistence -> clamp 0..1 -> device output.")
                            .size(9.5)
                            .color(t.text_dim)
                            .monospace(),
                    );
                    ui.add_space(4.0);
                    ui.horizontal_wrapped(|ui| {
                        let r1 = ui.label("Main volume: ");
                        let mut vol_pct = self.settings.main_volume * 100.0;
                        let slider = ui.add(
                            Slider::new(&mut vol_pct, 0.0..=500.0).suffix("%"),
                        );
                        if slider.changed() {
                            self.settings.main_volume = vol_pct / 100.0;
                        }
                        if slider.double_clicked() {
                            self.settings.main_volume = defaults::MAIN_VOLUME;
                        }
                        let mut text = LayoutJob::default();
                        text.append(
                            "Controls global volume\n",
                            0.0,
                            TextFormat::default(),
                        );
                        text.append(
                            "Linear scaling: 200% = 2x.",
                            0.0,
                            TextFormat::default(),
                        );
                        r1.union(slider).on_hover_text_at_pointer(text);

                        let mut lpf = self.settings.low_pass_freq.load();
                        let r1 = ui.label("Low pass: ");
                        let slider = ui.add(
                            Slider::new(&mut lpf, 0.0..=20_000.0)
                                .logarithmic(true)
                                .integer(),
                        );
                        if slider.changed() {
                            self.settings.low_pass_freq.store(lpf);
                        }
                        if slider.double_clicked() {
                            self.settings
                                .low_pass_freq
                                .store(defaults::LOW_PASS_FREQ);
                        }
                        r1.union(slider).on_hover_text_at_pointer(
                            "Filters frequencies above this value",
                        );
                    });

                    ui.horizontal_wrapped(|ui| {
                        if self.settings.enable_persistence {
                            ui.label("Hold Delay: ");
                            ui.add(
                                Slider::new(
                                    &mut self.settings.hold_delay_ms,
                                    0.0..=500.0,
                                )
                                .integer()
                                .logarithmic(true),
                            );
                            ui.label("Decay Rate: ");
                            ui.add(
                                Slider::new(
                                    &mut self.settings.decay_rate_per_sec,
                                    0.01..=4.0,
                                )
                                .fixed_decimals(2),
                            );
                        }
                    });
                });
            }

            ui.add_space(6.0);

            // ============================================================
            // Devices (prominent framed panel; truthful standby state)
            // ============================================================
            eicas_panel(ui, |ui| {
            panel_header(ui, "DEVICES", t.gold, Some((dev_badge, dev_fg)));
            if let Some(client) = &self.client {
                let bp_devices = client.devices();

                // Prune devices that dropped. Without this, entries lived
                // forever: on reconnect no new command task was spawned, and
                // the old task kept polling a dead handle — the device
                // reappeared in the list but never vibrated again. Keyed by
                // Buttplug device INDEX: names collide when two identical
                // toys are connected.
                let live: HashSet<u32> = bp_devices.iter().map(|d| d.index()).collect();
                let gone: Vec<u32> = self
                    .devices
                    .keys()
                    .filter(|idx| !live.contains(idx))
                    .copied()
                    .collect();
                for idx in gone {
                    if let Some(device) = self.devices.remove(&idx) {
                        let saved = {
                            let props =
                                device.props.lock().unwrap_or_else(|e| e.into_inner());
                            SavedDeviceTuning {
                                is_enabled: props.is_enabled,
                                multiplier: props.multiplier,
                                min: props.min,
                                max: props.max,
                                vibrators: props.vibrators.clone(),
                                oscillators: props.oscillators.clone(),
                            }
                        };
                        device.abort_tasks();
                        self.recent_disconnects
                            .insert(device.name.clone(), (saved, Instant::now()));
                    }
                }
                self.recent_disconnects
                    .retain(|_, (_, at)| at.elapsed() < RECONNECT_GRACE);

                if bp_devices.is_empty() {
                    eicas_standby_notice(
                        ui,
                        if self.is_scanning {
                            "Connected to device server — scanning for compatible Bluetooth / Intiface toys. No device output is active."
                        } else {
                            "Connected to device server — no devices linked. Power on your toy and click Start scanning."
                        },
                        t.cyan,
                    );
                }
                for bp_device in bp_devices {
                    let device_index = bp_device.index();
                    let device_name = bp_device.name().to_string();
                    if !self.devices.contains_key(&device_index) {
                        let props = Arc::new(Mutex::new(DeviceProps::new(
                            &self.runtime,
                            bp_device.clone(),
                            &self.settings,
                        )));

                        // Resume the session after a brief RF blip with the
                        // user's tuning intact — enable state AND comfort
                        // settings (multiplier/min/max/per-motor), so output
                        // never jumps past what they had dialed in.
                        if let Some((saved, _)) =
                            self.recent_disconnects.remove(&device_name)
                        {
                            let mut p = props.lock().unwrap_or_else(|e| e.into_inner());
                            p.is_enabled = saved.is_enabled;
                            p.multiplier = saved.multiplier;
                            p.min = saved.min;
                            p.max = saved.max;
                            if saved.vibrators.len() == p.vibrators.len() {
                                p.vibrators = saved.vibrators;
                            }
                            if saved.oscillators.len() == p.oscillators.len() {
                                p.oscillators = saved.oscillators;
                            }
                        }

                        // Spawn per-device task.
                        // Reads processed_output (after envelope/gate).
                        // RATE LIMITED: Only sends BT commands when intensity
                        // actually changes, at max 50Hz. Prevents Intiface
                        // crash/lag from BT packet flooding.
                        let task = self.runtime.spawn({
                            let bp_device = bp_device.clone();
                            let props = props.clone();
                            let mut processed = self.processed_output.subscribe();
                            let heartbeat = self.pipeline_heartbeat.clone();
                            let capture_heartbeat = self.capture_heartbeat.clone();
                            let capture_epoch = self.capture_epoch.clone();
                            let capture_active = self.capture_active.clone();
                            async move {
                                let mut dispatch = DeviceDispatchState::default();
                                let mut schedule = DeviceDispatchSchedule::default();
                                let schedule_clock = tokio::time::Instant::now();
                                let mut consecutive_errors: u32 = 0;
                                let mut quiet_stops = QuietStopSchedule::default();

                                loop {
                                    // Dead-man watchdog: if the pipeline stops
                                    // producing fresh output (UI hang, panic
                                    // mid-frame), do not hold the last intensity
                                    // on a human body — stop and idle until the
                                    // heartbeat resumes.
                                    let heartbeat_age = app_now_ms()
                                        .saturating_sub(heartbeat.load(Ordering::Relaxed));
                                    if heartbeat_age > WATCHDOG_TIMEOUT_MS
                                        || !capture_active.load(Ordering::Acquire)
                                        || !util::capture_is_fresh(app_now_ms(), capture_heartbeat.load(Ordering::Relaxed))
                                    {
                                        if quiet_stops.due(schedule_clock.elapsed(), dispatch.needs_stop()) {
                                            crate::log_stderr!(
                                                "Audio quiet or pipeline stale ({heartbeat_age}ms); stopping device"
                                            );
                                            // Only mark stopped on SUCCESS —
                                            // a failed stop must be retried
                                            // on a subsequent paced attempt, not
                                            // forgotten while the motor runs.
                                            match tokio::time::timeout(Duration::from_millis(500), bp_device.stop()).await {
                                                Ok(Ok(_)) => {
                                                    dispatch.confirm_stop();
                                                    quiet_stops.attempted(schedule_clock.elapsed(), true);
                                                }
                                                result => {
                                                    quiet_stops.attempted(schedule_clock.elapsed(), false);
                                                    crate::log_stderr!("Watchdog stop failed (will retry): {result:?}");
                                                },
                                            }
                                        }
                                        // Resume on fresh output, without the old 250 ms
                                        // sleep that could swallow the first beat after idle.
                                        if matches!(tokio::time::timeout(DEVICE_UPDATE_INTERVAL, processed.changed()).await, Ok(Err(_))) { break; }
                                        continue;
                                    }

                                    quiet_stops = QuietStopSchedule::default();
                                    let output_frame = *processed.borrow_and_update();
                                    let [vibration_level, vibration_level_2] = output_frame
                                        .levels_for_epoch(capture_epoch.load(Ordering::Relaxed));
                                    // Compare the final per-actuator values, so changing
                                    // a motor's multiplier or limit takes effect even
                                    // during a steady note. Zero is never dead-banded.
                                    let requested_output = {
                                        let guard = props.lock().unwrap_or_else(|e| e.into_inner());
                                        let levels = [vibration_level, vibration_level_2].map(|input| {
                                            let level = if guard.is_enabled {
                                                guard.calculate_output(input)
                                            } else { 0.0 };
                                            if level < 0.008 { 0.0 } else { level }
                                        });
                                        DeviceOutput {
                                            vibrators: guard.vibrators.iter().enumerate().map(|(index, v)| {
                                                actuator_output(levels[usize::from(index > 0)],
                                                    v.multiplier, v.min, v.max.min(guard.max),
                                                    guard.is_enabled && v.is_enabled)
                                            }).collect(),
                                            oscillators: guard.oscillators.iter().map(|o| {
                                                actuator_output(levels[0], o.multiplier, o.min,
                                                    o.max.min(guard.max), guard.is_enabled && o.is_enabled)
                                            }).collect(),
                                        }
                                    };
                                    let should_send = dispatch.should_send(&requested_output);
                                    let send_delay = schedule.delay(schedule_clock.elapsed());
                                    let vibrate_cmd = (!requested_output.vibrators.is_empty()).then(||
                                        ScalarValueCommand::ScalarValueVec(requested_output.vibrators.clone()));
                                    let oscillate_cmd = (!requested_output.oscillators.is_empty()).then(||
                                        ScalarValueCommand::ScalarValueVec(requested_output.oscillators.clone()));

                                    // Only hit the BT stack when we have something new
                                    if should_send && send_delay.is_zero() {
                                        schedule.started(schedule_clock.elapsed());
                                        let mut had_error = false;
                                        if let Some(cmd) = vibrate_cmd {
                                            if !matches!(tokio::time::timeout(
                                                Duration::from_millis(500), bp_device.vibrate(&cmd),
                                            ).await, Ok(Ok(_))) {
                                                crate::log_stderr!(
                                                    "Vibrate command failed or timed out; retrying latest output"
                                                );
                                                had_error = true;
                                            }
                                        }
                                        if let Some(cmd) = oscillate_cmd {
                                            if !matches!(tokio::time::timeout(
                                                Duration::from_millis(500), bp_device.oscillate(&cmd),
                                            ).await, Ok(Ok(_))) {
                                                crate::log_stderr!(
                                                    "Oscillate command failed or timed out; retrying latest output"
                                                );
                                                had_error = true;
                                            }
                                        }
                                        if had_error {
                                            consecutive_errors += 1;
                                            if consecutive_errors >= 10 {
                                                // Do NOT exit: an exited task
                                                // means a device that looks
                                                // connected but never vibrates.
                                                // Back off; if the device is
                                                // really gone the client drops
                                                // it and the UI thread aborts
                                                // this task.
                                                crate::log_stderr!("10+ consecutive BLE errors; backing off");
                                                tokio::time::sleep(Duration::from_secs(1)).await;
                                            }
                                        } else {
                                            consecutive_errors = 0;
                                        }
                                        // A failed command is not an acknowledgment. Retry
                                        // the current desired output on the next rate-limited
                                        // pass, including unchanged zero/disable commands.
                                        dispatch.complete(&requested_output, !had_error);
                                        // A newer output may have arrived during the await.
                                        // Read it immediately, retaining the send deadline.
                                        continue;
                                    }

                                    // Output changes wake an idle device immediately.
                                    // The deadline still caps active dispatch at 50Hz;
                                    // periodic checks cover settings-only edits and safety.
                                    let wait = if should_send {
                                        send_delay
                                    } else {
                                        DEVICE_UPDATE_INTERVAL
                                    };
                                    if matches!(
                                        tokio::time::timeout(wait, processed.changed()).await,
                                        Ok(Err(_))
                                    ) {
                                        break;
                                    }
                                }
                            }
                        });

                        let device = Device {
                            name: device_name.clone(),
                            props,
                            task,
                        };
                        self.devices.insert(device_index, device);
                    }
                    if let Some(device) = self.devices.get_mut(&device_index) {
                        device_widget(
                            ui,
                            bp_device,
                            &mut device.props.lock().unwrap_or_else(|e| e.into_inner()),
                            self.vibration_level,
                            &self.runtime,
                        );
                    }
                }
            } else {
                let (standby_msg, standby_accent) = match &self.connection_state {
                    ConnectionState::AudioOnly => (
                        "Audio-only mode active — device server and Bluetooth scanning are disabled. No hardware output is sent.",
                        t.text_dim,
                    ),
                    ConnectionState::Connecting => (
                        "Connecting to device server… Waiting for Intiface / in-process Buttplug server.",
                        t.amber,
                    ),
                    ConnectionState::Error(msg) => (
                        msg.as_str(),
                        t.red,
                    ),
                    ConnectionState::Connected => (
                        "No device client active.",
                        t.text_dim,
                    ),
                };
                eicas_standby_notice(ui, standby_msg, standby_accent);
            }
            }); // end DEVICES eicas_panel
            });
        });

        settings_window_widget(ctx, &mut self.show_settings, &mut self.settings);
        let sources = self
            .audio_sources
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let source = sources.resolve(self.settings.audio_source_id.as_deref());
        self.timing_test.check_route(source);
        self.timing_test.show(
            ctx,
            &mut self.show_timing_test,
            source,
            &mut self.settings,
            self.vibration_level,
            self.capture_active.load(Ordering::Acquire),
        );
        self.follow_metronome();
        ctx.request_repaint_after(Duration::from_millis(16));
    }
}

// ---------------------------------------------------------------------------
// Visualization Drawing Functions & EICAS Instrument Helpers
// ---------------------------------------------------------------------------

/// Top cockpit header panel with subtle restrained gold accent top rule.
fn eicas_header_panel(ui: &mut Ui, add_contents: impl FnOnce(&mut Ui)) {
    let t = palette::Theme::for_dark(ui.visuals().dark_mode);
    let frame = egui::Frame::NONE
        .fill(t.bg_secondary)
        .stroke(Stroke::new(1.0_f32, t.hairline))
        .corner_radius(CornerRadius::same(5))
        .inner_margin(egui::Margin::symmetric(10, 8));
    let resp = frame.show(ui, add_contents).response;
    let r = resp.rect;
    ui.painter().line_segment(
        [
            pos2(r.left() + 6.0, r.top() + 1.0),
            pos2(r.right() - 6.0, r.top() + 1.0),
        ],
        Stroke::new(1.5_f32, t.gold_line),
    );
}

/// Framed aviation instrument module (dark or daylight EICAS surface).
fn eicas_panel(ui: &mut Ui, add_contents: impl FnOnce(&mut Ui)) {
    let t = palette::Theme::for_dark(ui.visuals().dark_mode);
    egui::Frame::NONE
        .fill(t.bg_secondary)
        .stroke(Stroke::new(1.0_f32, t.hairline))
        .corner_radius(CornerRadius::same(5))
        .inner_margin(egui::Margin::symmetric(10, 8))
        .show(ui, add_contents);
}

/// Recessed telemetry readout cell inside the EICAS status strip.
fn eicas_tile(ui: &mut Ui, add_contents: impl FnOnce(&mut Ui)) {
    eicas_tile_fixed(ui, 0.0, add_contents);
}

/// Recessed telemetry cell with an enforced minimum height so grid rows align cleanly.
fn eicas_tile_fixed(ui: &mut Ui, min_height: f32, add_contents: impl FnOnce(&mut Ui)) {
    let t = palette::Theme::for_dark(ui.visuals().dark_mode);
    egui::Frame::NONE
        .fill(t.well)
        .stroke(Stroke::new(1.0_f32, t.hairline))
        .corner_radius(CornerRadius::same(4))
        .inner_margin(egui::Margin::symmetric(8, 5))
        .show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            if min_height > 0.0 {
                ui.set_min_height(min_height);
            }
            add_contents(ui);
        });
}

/// Consistent uppercase monospace module header with accent pip and optional right readout.
fn panel_header(ui: &mut Ui, title: &str, accent: Color32, right_tag: Option<(&str, Color32)>) {
    let t = palette::Theme::for_dark(ui.visuals().dark_mode);
    ui.horizontal(|ui| {
        let (pip_rect, _) = ui.allocate_exact_size(vec2(3.0, 13.0), egui::Sense::hover());
        ui.painter().rect_filled(pip_rect, 1.0, accent);
        ui.label(
            RichText::new(title)
                .size(10.5)
                .strong()
                .color(t.text_primary)
                .monospace(),
        );
        if let Some((tag, color)) = right_tag {
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.add(
                    egui::Label::new(RichText::new(tag).size(9.5).color(color).monospace())
                        .truncate(),
                );
            });
        }
    });
    ui.add_space(3.0);
}

/// Compact rounded EICAS status badge pill.
fn eicas_pill(
    ui: &mut Ui,
    text: &str,
    fg: Color32,
    bg: Color32,
    border: Color32,
) -> egui::Response {
    egui::Frame::NONE
        .fill(bg)
        .stroke(Stroke::new(0.85_f32, border))
        .corner_radius(CornerRadius::same(3))
        .inner_margin(egui::Margin::symmetric(5, 1))
        .show(ui, |ui| {
            ui.label(RichText::new(text).size(9.0).strong().color(fg).monospace());
        })
        .response
}

/// Truthful software-state badge & detail for the primary PIPELINE telemetry tile.
/// Conditions mirror the existing pre-device pipeline gate verbatim; wording clarifies
/// that badges reflect app/pipeline state rather than verified wireless delivery or
/// physical motor actuation, and shows the actual sub-threshold pipeline percentage
/// while idle instead of hardcoding 0.0%.
fn pipeline_telemetry_state(
    connection_state: &ConnectionState,
    total_devices: usize,
    enabled_devices: usize,
    is_scanning: bool,
    vibration_level: f32,
    t: palette::Theme,
) -> (&'static str, Color32, Color32, Color32, String) {
    let output_pct = vibration_level * 100.0;
    let has_armed_output =
        matches!(connection_state, ConnectionState::Connected) && enabled_devices > 0;
    let output_live = has_armed_output && vibration_level > 0.005;

    match connection_state {
        ConnectionState::AudioOnly => (
            "AUDIO ONLY",
            t.text_secondary,
            t.panel_header,
            t.hairline,
            "No device server".to_owned(),
        ),
        ConnectionState::Error(_) => (
            "SERVER ERROR",
            t.red,
            t.red_dim,
            t.red,
            "No device output".to_owned(),
        ),
        ConnectionState::Connecting => (
            "CONNECTING",
            t.amber,
            t.amber_dim,
            t.amber,
            "Waiting for server".to_owned(),
        ),
        ConnectionState::Connected if total_devices == 0 => (
            if is_scanning {
                "SCANNING"
            } else {
                "NO DEVICES"
            },
            t.cyan,
            t.panel_header,
            t.hairline,
            "0 linked".to_owned(),
        ),
        ConnectionState::Connected if enabled_devices == 0 => (
            "DISARMED",
            t.gold,
            t.gold_dim,
            t.gold_line,
            format!("{total_devices} linked · 0 enabled"),
        ),
        ConnectionState::Connected if output_live => (
            "SIGNAL",
            t.mint,
            t.mint_dim,
            t.mint,
            format!("{enabled_devices}/{total_devices} enabled · pre-device"),
        ),
        ConnectionState::Connected => (
            "ENABLED · IDLE",
            t.cyan,
            t.cyan_dim,
            t.cyan,
            format!("{enabled_devices}/{total_devices} enabled · {output_pct:.1}%"),
        ),
    }
}

/// Recessed truthful standby card when no device is connected or active.
fn eicas_standby_notice(ui: &mut Ui, message: &str, accent: Color32) {
    let t = palette::Theme::for_dark(ui.visuals().dark_mode);
    egui::Frame::NONE
        .fill(t.well)
        .stroke(Stroke::new(1.0_f32, t.hairline))
        .corner_radius(CornerRadius::same(4))
        .inner_margin(egui::Margin::symmetric(10, 8))
        .show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.horizontal_wrapped(|ui| {
                let (dot_rect, _) = ui.allocate_exact_size(vec2(6.0, 12.0), egui::Sense::hover());
                ui.painter().circle_filled(
                    pos2(dot_rect.center().x, dot_rect.center().y),
                    3.0,
                    accent,
                );
                ui.label(
                    RichText::new(message)
                        .size(10.5)
                        .color(t.text_secondary)
                        .monospace(),
                );
            });
        });
}

/// Calibrated EICAS segmented horizontal output gauge with Floor/Ceiling set-point
/// bugs and slim Input sub-bar directly underneath. Stays dark/unlit at 0.0%.
#[allow(clippy::too_many_arguments)]
fn draw_master_output_gauge(
    painter: &egui::Painter,
    rect: Rect,
    output_level: f32,
    input_level: f32,
    floor: f32,
    ceiling: f32,
    is_armed: bool,
    t: palette::Theme,
) {
    let main_bar = Rect::from_min_max(rect.min, pos2(rect.max.x, rect.min.y + 16.0));
    let input_bar = Rect::from_min_max(
        pos2(rect.min.x, rect.min.y + 19.0),
        pos2(rect.max.x, rect.min.y + 23.0),
    );
    let scale_y = rect.min.y + 31.0;

    // Recessed glass well + steel bezel border
    painter.rect_filled(main_bar, 3.0, t.well);
    painter.rect_stroke(
        main_bar,
        3.0,
        Stroke::new(1.0_f32, t.hairline),
        StrokeKind::Inside,
    );

    // Subtle unlit segment grid inside the recessed well (40 x 2.5% ticks)
    let inner_x0 = main_bar.left() + 2.0;
    let inner_w = (main_bar.width() - 4.0).max(1.0);
    let seg_count = 40usize;
    let seg_gap = 1.5_f32;
    let seg_w = ((inner_w - seg_gap * (seg_count as f32 - 1.0)) / seg_count as f32).max(1.0);
    let out_clamped = output_level.clamp(0.0, 1.0);

    for i in 0..seg_count {
        let frac_lo = i as f32 / seg_count as f32;
        let frac_mid = (i as f32 + 0.5) / seg_count as f32;
        let sx = inner_x0 + i as f32 * (seg_w + seg_gap);
        let seg_rect = Rect::from_min_max(
            pos2(sx, main_bar.top() + 2.5),
            pos2(
                (sx + seg_w).min(main_bar.right() - 2.0),
                main_bar.bottom() - 2.5,
            ),
        );
        let lit = out_clamped > 0.002 && frac_lo < out_clamped;
        let color = if !lit {
            t.gauge_unlit
        } else if !is_armed {
            // Preview-only muted cyan so disarmed/audio-only never mimics live actuation
            Color32::from_rgba_unmultiplied(t.cyan.r(), t.cyan.g(), t.cyan.b(), 165)
        } else if frac_mid > 0.85 {
            t.red
        } else if frac_mid > 0.60 {
            t.amber
        } else {
            t.mint
        };
        painter.rect_filled(seg_rect, 1.0, color);
    }

    // Restrained gold Floor & Ceiling set-point markers on the main bar
    let draw_bug = |val: f32, color: Color32| {
        let bx = inner_x0 + val.clamp(0.0, 1.0) * inner_w;
        painter.line_segment(
            [pos2(bx, main_bar.top()), pos2(bx, main_bar.bottom())],
            Stroke::new(1.5_f32, color),
        );
    };
    if floor > 0.005 {
        draw_bug(floor, t.gold_line);
    }
    if ceiling < 0.995 {
        draw_bug(ceiling, t.gold);
    }

    // Slim Input telemetry bar directly underneath
    painter.rect_filled(input_bar, 2.0, t.well);
    painter.rect_stroke(
        input_bar,
        2.0,
        Stroke::new(0.75_f32, t.grid_line),
        StrokeKind::Inside,
    );
    let in_w = (input_bar.width() - 2.0).max(0.0) * input_level.clamp(0.0, 1.0);
    if in_w > 0.5 {
        painter.rect_filled(
            Rect::from_min_size(
                pos2(input_bar.left() + 1.0, input_bar.top() + 0.5),
                vec2(in_w, (input_bar.height() - 1.0).max(1.0)),
            ),
            1.5,
            Color32::from_rgba_unmultiplied(t.cyan.r(), t.cyan.g(), t.cyan.b(), 180),
        );
    }

    // Calibrated major scale ticks & numerals (0%, 25%, 50%, 75%, 100%)
    for pct in [0u32, 25, 50, 75, 100] {
        let f = pct as f32 / 100.0;
        let tx = inner_x0 + f * inner_w;
        painter.line_segment(
            [
                pos2(tx, input_bar.bottom() + 1.0),
                pos2(tx, input_bar.bottom() + 4.0),
            ],
            Stroke::new(0.75_f32, t.hairline),
        );
        let align = match pct {
            0 => egui::Align2::LEFT_CENTER,
            100 => egui::Align2::RIGHT_CENTER,
            _ => egui::Align2::CENTER_CENTER,
        };
        painter.text(
            pos2(tx, scale_y),
            align,
            format!("{pct}%"),
            FontId::monospace(8.5),
            t.text_dim,
        );
    }
}

/// Calibrated recessed per-device estimated-output meter bar.
/// Uses a visibly contrasting track and boundary stroke (1.25px high-contrast border in
/// light mode so the empty meter meets WCAG >= 3:1 UI-component boundary contrast while
/// keeping filled bars >= 4.5:1; unchanged 1px hairline in dark mode).
#[allow(clippy::too_many_arguments)]
fn draw_device_output_meter(
    painter: &egui::Painter,
    rect: Rect,
    shown_speed: f32,
    is_enabled: bool,
    cutoff: bool,
    min_cutoff: f32,
    max_cap: f32,
    t: palette::Theme,
) {
    painter.rect_filled(rect, 3.0, t.meter_track);
    let border_w = if t.dark { 1.0_f32 } else { 1.25_f32 };
    painter.rect_stroke(
        rect,
        3.0,
        Stroke::new(border_w, t.meter_border),
        StrokeKind::Inside,
    );

    let inner = rect.shrink(2.0);
    if inner.width() <= 1.0 || inner.height() <= 1.0 {
        return;
    }

    // Quarter-scale reference ticks so the full 0–100% span stays readable at 0.00%
    for pct in [25u32, 50, 75] {
        let tx = inner.left() + inner.width() * (pct as f32 / 100.0);
        painter.line_segment(
            [pos2(tx, inner.top()), pos2(tx, inner.bottom())],
            Stroke::new(0.75_f32, t.meter_tick),
        );
    }

    let level = shown_speed.clamp(0.0, 1.0);
    if is_enabled && level > 0.002 {
        let fill_color = if cutoff || level > 0.85 {
            t.red
        } else if level > 0.60 {
            t.amber
        } else {
            t.mint
        };
        let fill_rect = Rect::from_min_size(inner.min, vec2(inner.width() * level, inner.height()));
        painter.rect_filled(fill_rect, 2.0, fill_color);
    }

    // Restrained gold Cut-off / Cap set-point ticks when tightened from defaults
    if min_cutoff > 0.005 {
        let mx = inner.left() + min_cutoff.clamp(0.0, 1.0) * inner.width();
        painter.line_segment(
            [pos2(mx, rect.top() + 1.0), pos2(mx, rect.bottom() - 1.0)],
            Stroke::new(1.25_f32, t.gold_line),
        );
    }
    if max_cap < 0.995 {
        let cx = inner.left() + max_cap.clamp(0.0, 1.0) * inner.width();
        painter.line_segment(
            [pos2(cx, rect.top() + 1.0), pos2(cx, rect.bottom() - 1.0)],
            Stroke::new(1.5_f32, t.gold),
        );
    }
}

/// Draw the rolling output history as a waveform with energy overlay.
fn draw_output_history(
    painter: &egui::Painter,
    rect: Rect,
    output_history: &VecDeque<f32>,
    energy_history: &VecDeque<f32>,
    gate_is_open: bool,
    gate_threshold: f32,
    t: palette::Theme,
) {
    painter.rect_filled(rect, 4.0, t.well);
    let border_color = if gate_is_open { t.mint } else { t.hairline };
    painter.rect_stroke(
        rect,
        4.0,
        Stroke::new(1.0_f32, border_color),
        StrokeKind::Inside,
    );

    let w = rect.width();
    let h = rect.height();
    let padding = 7.0;
    let draw_w = (w - padding * 2.0).max(1.0);
    let draw_h = (h - padding * 2.0).max(1.0);

    // Calibrated graticule lines (25%, 50%, 75%)
    for i in 1..=3 {
        let y = rect.min.y + padding + draw_h * (1.0 - i as f32 / 4.0);
        painter.line_segment(
            [pos2(rect.min.x + padding, y), pos2(rect.max.x - padding, y)],
            Stroke::new(0.6_f32, t.grid_line),
        );
    }

    // Restrained Gold dashed threshold line + crisp numeric tag
    let thresh_y = rect.min.y + padding + draw_h * (1.0 - gate_threshold.clamp(0.0, 1.0));
    let dash_len = 6.0;
    let gap_len = 4.0;
    let x_start = rect.min.x + padding;
    let x_end = rect.max.x - padding;
    let mut x = x_start;
    let thresh_color = if gate_is_open {
        t.gold
    } else if t.dark {
        Color32::from_rgba_unmultiplied(t.gold.r(), t.gold.g(), t.gold.b(), 130)
    } else {
        Color32::from_rgba_unmultiplied(t.gold.r(), t.gold.g(), t.gold.b(), 200)
    };
    while x < x_end {
        let seg_end = (x + dash_len).min(x_end);
        painter.line_segment(
            [pos2(x, thresh_y), pos2(seg_end, thresh_y)],
            Stroke::new(1.25_f32, thresh_color),
        );
        x = seg_end + gap_len;
    }
    let tag_y = (thresh_y - 7.0).clamp(rect.top() + 9.0, rect.bottom() - 9.0);
    painter.text(
        pos2(x_end - 2.0, tag_y),
        egui::Align2::RIGHT_CENTER,
        format!("THR {:.0}%", gate_threshold.clamp(0.0, 1.0) * 100.0),
        FontId::monospace(8.5),
        thresh_color,
    );

    let len = output_history.len();
    if len < 2 {
        return;
    }

    // Energy history (cool slate-cyan silhouette fill)
    for i in 0..len.saturating_sub(1) {
        let val0 = energy_history[i].clamp(0.0, 1.0);
        let val1 = energy_history[i + 1].clamp(0.0, 1.0);
        if val0 <= 0.002 && val1 <= 0.002 {
            continue;
        }
        let x0 = rect.min.x + padding + (i as f32 / (len - 1) as f32) * draw_w;
        let x1 = rect.min.x + padding + ((i + 1) as f32 / (len - 1) as f32) * draw_w;
        let y0 = rect.min.y + padding + draw_h * (1.0 - val0);
        let y1 = rect.min.y + padding + draw_h * (1.0 - val1);
        let bottom = rect.min.y + padding + draw_h;

        painter.add(Shape::convex_polygon(
            vec![
                pos2(x0, bottom),
                pos2(x0, y0),
                pos2(x1, y1),
                pos2(x1, bottom),
            ],
            Color32::from_rgba_unmultiplied(t.cyan.r(), t.cyan.g(), t.cyan.b(), 24),
            Stroke::NONE,
        ));
    }

    // Truthful output trace: stays muted slate along 0% when inactive,
    // lights up in crisp mint only where output is genuinely non-zero.
    let has_signal = output_history.iter().any(|&v| v > 0.003);
    let mut line_points: Vec<Pos2> = Vec::with_capacity(len);
    for (i, &val) in output_history.iter().enumerate() {
        let x = rect.min.x + padding + (i as f32 / (len - 1) as f32) * draw_w;
        let y = rect.min.y + padding + draw_h * (1.0 - val.clamp(0.0, 1.0));
        line_points.push(pos2(x, y));
    }

    if line_points.len() >= 2 {
        let trace_color = if has_signal { t.mint } else { t.trace_idle };
        let trace_width = if has_signal { 1.75_f32 } else { 1.0_f32 };
        painter.add(Shape::line(
            line_points,
            Stroke::new(trace_width, trace_color),
        ));
    }
}

/// The threshold a press at `y` on the wave sets, to the slider's two decimals.
fn threshold_at(plot: Rect, y: f32) -> f32 {
    let fraction = ((plot.max.y - y) / plot.height().max(1.0)).clamp(0.0, 1.0);
    (fraction * 100.0).round() / 100.0
}

/// What the gate hears, moving with the music behind the threshold line, like a noise
/// gate's meter: under the line it stays dim and does nothing, over it it lights up, and
/// a beam marks every hit.
fn draw_threshold_wave(
    painter: &egui::Painter,
    rect: Rect,
    trigger_history: &VecDeque<(f32, bool)>,
    gate_threshold: f32,
    gate_is_open: bool,
    t: palette::Theme,
) {
    painter.rect_filled(rect, 4.0, t.well);
    painter.rect_stroke(
        rect,
        4.0,
        Stroke::new(1.0_f32, t.hairline),
        StrokeKind::Inside,
    );
    let plot = rect.shrink(THRESHOLD_WAVE_PADDING);
    let y_of = |level: f32| plot.max.y - plot.height() * level.clamp(0.0, 1.0);
    let line = y_of(gate_threshold);
    let last = trigger_history.len().saturating_sub(1).max(1) as f32;
    let x_of = |i: usize| plot.min.x + plot.width() * i as f32 / last;
    let faded = |color: Color32, alpha: f32| color.gamma_multiply(alpha);

    for (i, _) in trigger_history
        .iter()
        .enumerate()
        .filter(|(_, (_, hit))| *hit)
    {
        let age = i as f32 / last;
        painter.line_segment(
            [pos2(x_of(i), plot.min.y), pos2(x_of(i), line)],
            Stroke::new(2.0_f32, faded(t.gold, 0.25 + 0.65 * age * age)),
        );
    }
    let over = painter.with_clip_rect(Rect::from_min_max(plot.min, pos2(plot.max.x, line)));
    let under = painter.with_clip_rect(Rect::from_min_max(pos2(plot.min.x, line), plot.max));
    let levels: Vec<Pos2> = trigger_history
        .iter()
        .enumerate()
        .map(|(i, (level, _))| pos2(x_of(i), y_of(*level)))
        .collect();
    for (part, fill, edge) in [
        (&under, faded(t.cyan, 0.22), faded(t.cyan, 0.7)),
        (&over, faded(t.gold, 0.75), t.gold),
    ] {
        let mut area = egui::Mesh::default();
        for (i, top) in levels.iter().enumerate() {
            area.colored_vertex(pos2(top.x, plot.max.y), fill);
            area.colored_vertex(*top, fill);
            if i > 0 {
                let v = 2 * i as u32;
                area.add_triangle(v - 2, v - 1, v);
                area.add_triangle(v - 1, v, v + 1);
            }
        }
        part.add(Shape::mesh(area));
        part.add(Shape::line(levels.clone(), Stroke::new(1.5_f32, edge)));
    }
    let ink = if gate_is_open { t.gold } else { t.text_primary };
    for (width, alpha) in [(6.0_f32, 0.15_f32), (1.5, 1.0)] {
        painter.line_segment(
            [pos2(plot.min.x, line), pos2(plot.max.x, line)],
            Stroke::new(width, faded(ink, alpha)),
        );
    }
}

/// Draw calibrated EICAS 8-band FFT spectrum meter.
fn draw_spectrum_bars(
    painter: &egui::Painter,
    rect: Rect,
    band_energies: &[f32],
    gate_is_open: bool,
    t: palette::Theme,
) {
    painter.rect_filled(rect, 4.0, t.well);
    let border_color = if gate_is_open { t.cyan } else { t.hairline };
    painter.rect_stroke(
        rect,
        4.0,
        Stroke::new(1.0_f32, border_color),
        StrokeKind::Inside,
    );

    let pad_x = 8.0;
    let pad_top = 8.0;
    let label_h = 15.0;
    let draw_w = (rect.width() - pad_x * 2.0).max(1.0);
    let draw_h = (rect.height() - pad_top - label_h).max(1.0);
    let bar_bottom = rect.max.y - label_h;
    let num_bands = band_energies.len().max(1);
    let gap = 5.0;
    let bar_w = ((draw_w - gap * (num_bands as f32 - 1.0)) / num_bands as f32).max(2.0);

    // Subtle horizontal graticule
    for i in 1..=3 {
        let gy = bar_bottom - draw_h * (i as f32 / 4.0);
        painter.line_segment(
            [pos2(rect.min.x + pad_x, gy), pos2(rect.max.x - pad_x, gy)],
            Stroke::new(0.6_f32, t.grid_line),
        );
    }

    for (i, &energy) in band_energies.iter().enumerate() {
        let x = rect.min.x + pad_x + i as f32 * (bar_w + gap);

        // Recessed vertical slot track behind every band so the display reads
        // as an avionics meter bank even at idle.
        let slot_rect =
            Rect::from_min_max(pos2(x, rect.min.y + pad_top), pos2(x + bar_w, bar_bottom));
        painter.rect_filled(slot_rect, 2.0, t.spec_slot);

        let level = energy.clamp(0.0, 1.0);
        let bar_h = level * draw_h;
        if bar_h > 0.75 {
            let y = bar_bottom - bar_h;
            // Cohesive EICAS band gradient: Mint (sub/bass) -> Cyan (mids) -> Gold (highs)
            let frac = i as f32 / (num_bands - 1).max(1) as f32;
            let (c0, c1, s) = if frac < 0.55 {
                (t.mint, t.cyan, frac / 0.55)
            } else {
                (t.cyan, t.gold, (frac - 0.55) / 0.45)
            };
            let r = (c0.r() as f32 * (1.0 - s) + c1.r() as f32 * s) as u8;
            let g = (c0.g() as f32 * (1.0 - s) + c1.g() as f32 * s) as u8;
            let b = (c0.b() as f32 * (1.0 - s) + c1.b() as f32 * s) as u8;

            let alpha = if gate_is_open { 230 } else { 150 };
            let bar_color = Color32::from_rgba_unmultiplied(r, g, b, alpha);
            let bar_rect = Rect::from_min_size(pos2(x, y), vec2(bar_w, bar_h));
            painter.rect_filled(bar_rect, 2.0, bar_color);

            // Crisp top cap highlight
            painter.line_segment(
                [pos2(x + 1.0, y), pos2(x + bar_w - 1.0, y)],
                Stroke::new(1.25_f32, Color32::from_rgb(r, g, b)),
            );
        }

        // Band label cleanly below bar baseline
        if i < BAND_NAMES.len() {
            painter.text(
                pos2(x + bar_w * 0.5, rect.max.y - 2.0),
                egui::Align2::CENTER_BOTTOM,
                BAND_NAMES[i],
                FontId::monospace(8.0),
                t.text_secondary,
            );
        }
    }
}

// ---------------------------------------------------------------------------
// UI Helper Functions
// ---------------------------------------------------------------------------

/// Draw a consistent section label (e.g., "GATE", "ENVELOPE", "INPUT")
fn section_label(ui: &mut Ui, text: &str, color: Color32) {
    let label = RichText::new(text)
        .size(9.5)
        .strong()
        .color(color)
        .monospace();
    ui.add_sized([64.0, 18.0], egui::Label::new(label));
}

/// Horizontal row for sibling `egui::Slider` controls.
/// Top-aligning sibling sliders avoids egui's `left_to_right(Center)` downward
/// stair-step when `DragValue` height exceeds `interact_size.y`, while keeping
/// normal `interact_size.y` so slider handles remain circular.
fn slider_row(ui: &mut Ui, add_contents: impl FnOnce(&mut Ui)) {
    ui.horizontal_top(add_contents);
}

#[derive(Clone, Copy)]
enum ClimaxProfile {
    Edge,
    Overload,
    Punisher,
}

#[derive(Clone, Copy)]
enum ChloeRhythmProfile {
    Loose,
    Medium,
    Ultimate,
}

fn apply_climax_profile(settings: &mut Settings, profile: ClimaxProfile) {
    settings.climax_mode_enabled = true;
    match profile {
        ClimaxProfile::Edge => {
            settings.climax_pattern = ClimaxPattern::Wave;
            settings.climax_intensity = 0.62;
            settings.climax_build_up_ms = 130_000.0;
            settings.climax_tease_ratio = 0.28;
            settings.climax_tease_drop = 0.48;
            settings.climax_surge_boost = 0.34;
            settings.climax_pulse_depth = 0.16;
            settings.min_vibe = settings.min_vibe.max(0.08);
        }
        ClimaxProfile::Overload => {
            settings.climax_pattern = ClimaxPattern::Surge;
            settings.climax_intensity = 0.88;
            settings.climax_build_up_ms = 75_000.0;
            settings.climax_tease_ratio = 0.16;
            settings.climax_tease_drop = 0.26;
            settings.climax_surge_boost = 0.82;
            settings.climax_pulse_depth = 0.28;
            settings.min_vibe = settings.min_vibe.max(0.14);
        }
        ClimaxProfile::Punisher => {
            settings.climax_pattern = ClimaxPattern::Stairs;
            settings.climax_intensity = 1.0;
            settings.climax_build_up_ms = 55_000.0;
            settings.climax_tease_ratio = 0.12;
            settings.climax_tease_drop = 0.15;
            settings.climax_surge_boost = 1.0;
            settings.climax_pulse_depth = 0.36;
            settings.min_vibe = settings.min_vibe.max(0.20);
        }
    }
    if settings.max_vibe <= settings.min_vibe {
        settings.max_vibe = (settings.min_vibe + 0.1).min(1.0);
    }
    settings.current_preset_name.clear();
}

/// Bass-drum body macros. Same shape as AUTO-LOCK / "Bass Drum" preset:
/// instant peak → ~0.78× beat exponential decay → near-zero floor.
/// Climax always off — this path is pure boom + silence.
fn apply_chloe_rhythm_profile(settings: &mut Settings, profile: ChloeRhythmProfile) {
    settings.use_advanced_processing = true;
    settings.auto_gate_amount = 0.0;
    settings.gate_smoothing = 0.06;
    settings.trigger_mode = TriggerMode::Hybrid;
    settings.frequency_mode = FrequencyMode::LowPass;
    settings.attack_ms = 20.0;
    settings.attack_curve = 0.7;
    settings.decay_curve = 1.8;
    settings.release_curve = 1.3;
    settings.threshold_knee = 0.15;
    settings.dynamic_curve = 1.2;
    settings.input_rise_ms = 8.0;
    settings.min_vibe = 0.0;
    settings.max_vibe = 1.0;
    settings.climax_mode_enabled = false;

    match profile {
        // ~90 BPM (beat ≈ 667 ms) — deep, slow, body-long decay
        ChloeRhythmProfile::Loose => {
            settings.current_preset_name = String::from("Deep 90");
            settings.main_volume = 1.85;
            settings.strength_volume = 1.85;
            settings.target_frequency = 100.0;
            settings.gate_threshold = 0.13;
            settings.binary_level = 0.80;
            settings.hybrid_blend = 0.55;
            settings.decay_ms = 520.0;
            settings.sustain_level = 0.08;
            settings.release_ms = 330.0;
            settings.input_fall_ms = 230.0;
            settings.output_slew_ms = 55.0;
        }
        // ~125 BPM (beat ≈ 480 ms) — club kick, default boom
        ChloeRhythmProfile::Medium => {
            settings.current_preset_name = String::from("Club 125");
            settings.main_volume = 1.90;
            settings.strength_volume = 1.90;
            settings.target_frequency = 120.0;
            settings.gate_threshold = 0.14;
            settings.binary_level = 0.82;
            settings.hybrid_blend = 0.58;
            settings.decay_ms = 375.0;
            settings.sustain_level = 0.08;
            settings.release_ms = 240.0;
            settings.input_fall_ms = 160.0;
            // Match Bass Drum / WAVE-001 trough honesty (was 48 ms — softer).
            settings.output_slew_ms = 42.0;
        }
        // ~140 BPM (beat ≈ 429 ms) — harder hit, still a full musical boom
        ChloeRhythmProfile::Ultimate => {
            settings.current_preset_name = String::from("Hard 140");
            settings.main_volume = 2.15;
            settings.strength_volume = 2.15;
            settings.target_frequency = 120.0;
            settings.gate_threshold = 0.16;
            settings.binary_level = 0.90;
            settings.hybrid_blend = 0.68;
            settings.decay_ms = 335.0;
            settings.sustain_level = 0.06;
            settings.release_ms = 210.0;
            settings.input_fall_ms = 140.0;
            settings.output_slew_ms = 42.0;
            settings.decay_curve = 1.9;
        }
    }
}

/// Mark settings as custom (no longer matching a preset)
fn mark_custom(settings: &mut Settings) {
    settings.current_preset_name.clear();
}

fn sanitize_unit(value: f32) -> f32 {
    if value.is_finite() {
        value.clamp(0.0, 1.0)
    } else {
        0.0
    }
}

pub(crate) fn normalize_capture_energy(value: f32) -> f32 {
    // Gentler normalization that preserves dynamic range.
    // Old: value*10 then pow(0.75) — anything above 0.1 saturated, killing dynamics.
    // New: value*6 then pow(0.65) — broader usable range before saturation,
    // with slightly more compression to keep quiet signals visible.
    // This means:
    //   0.02 raw → 0.08 output  (quiet passage — perceptible but subtle)
    //   0.05 raw → 0.18 output  (moderate — clear vibration)
    //   0.10 raw → 0.31 output  (loud — strong vibration)
    //   0.16 raw → 0.55 output  (very loud — near peak)
    //   0.25 raw → 0.80 output  (peak — near max)
    let boosted = sanitize_unit(value * 6.0);
    sanitize_unit(boosted.powf(0.65))
}

fn smoothing_alpha(delta_time_s: f32, time_ms: f32) -> f32 {
    if time_ms <= 1.0 {
        1.0
    } else {
        let tau = (time_ms / 1000.0).max(0.001);
        (1.0 - (-delta_time_s / tau).exp()).clamp(0.0, 1.0)
    }
}

fn status_line(ui: &mut Ui, text: &str, color: Color32) {
    let single_line = text.replace(['\r', '\n'], " ");
    let size = vec2(ui.available_width(), 18.0);
    ui.allocate_ui_with_layout(
        size,
        egui::Layout::left_to_right(egui::Align::Center),
        |ui| {
            ui.set_min_size(size);
            ui.add(egui::Label::new(RichText::new(single_line).size(10.0).color(color)).truncate())
                .on_hover_text(text);
        },
    );
}

#[cfg(test)]
mod layout_tests {
    use super::*;

    #[test]
    fn the_threshold_wave_reads_the_line_where_it_draws_it() {
        let plot = Rect::from_min_max(pos2(10.0, 20.0), pos2(300.0, 84.0));
        for hundredths in 0..=100 {
            let threshold = hundredths as f32 / 100.0;
            let y = plot.max.y - plot.height() * threshold;
            assert!((threshold_at(plot, y) - threshold).abs() < 1e-6);
        }
        assert_eq!(threshold_at(plot, -500.0), 1.0);
        assert_eq!(threshold_at(plot, 500.0), 0.0);
    }

    #[test]
    fn a_new_second_voice_counts_only_the_first_voices_hits() {
        let voice = audio::SecondVoice::new();
        assert!(voice.hits(16.0, true));
        assert!(!voice.hits(16.0, false));
    }

    #[test]
    fn cycling_long_connection_messages_cannot_change_status_row_size() {
        for width in [640.0, 1100.0] {
            let ctx = egui::Context::default();
            let long_error =
                "Disconnected: reconnecting to a playback device with a long name.\n".repeat(40);
            let mut baseline = None;
            for text in ["", "Connected", &long_error, "Reconnecting…", "Ready"] {
                let _ = ctx.run(
                    egui::RawInput {
                        screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(width, 480.0))),
                        ..Default::default()
                    },
                    |ctx| {
                        egui::CentralPanel::default().show(ctx, |ui| {
                            let top = ui.cursor().top();
                            status_line(ui, text, Color32::WHITE);
                            let height = ui.cursor().top() - top;
                            assert!(ui.min_rect().width() <= width - 16.0 + 0.01);
                            if let Some(expected) = baseline {
                                assert_eq!(height, expected);
                            } else {
                                baseline = Some(height);
                            }
                        });
                    },
                );
            }
        }
    }

    fn relative_luminance(c: Color32) -> f64 {
        let ch = |v: u8| {
            let s = f64::from(v) / 255.0;
            if s <= 0.03928 {
                s / 12.92
            } else {
                ((s + 0.055) / 1.055).powf(2.4)
            }
        };
        0.2126 * ch(c.r()) + 0.7152 * ch(c.g()) + 0.0722 * ch(c.b())
    }

    fn contrast_ratio(a: Color32, b: Color32) -> f64 {
        let (la, lb) = (relative_luminance(a), relative_luminance(b));
        (la.max(lb) + 0.05) / (la.min(lb) + 0.05)
    }

    #[test]
    fn dark_theme_preserves_exact_eicas_palette() {
        let d = palette::Theme::for_dark(true);
        assert!(d.dark);
        assert_eq!(d.bg_primary, palette::BG_PRIMARY);
        assert_eq!(d.bg_secondary, palette::BG_SECONDARY);
        assert_eq!(d.well, palette::WELL);
        assert_eq!(d.text_primary, palette::TEXT_PRIMARY);
        assert_eq!(d.text_secondary, palette::TEXT_SECONDARY);
        assert_eq!(d.text_dim, palette::TEXT_DIM);
        assert_eq!(d.cyan, palette::CYAN);
        assert_eq!(d.mint, palette::MINT);
        assert_eq!(d.gold, palette::GOLD);
        assert_eq!(d.on_accent, palette::BG_PRIMARY);
        assert_eq!(d.meter_border, palette::HAIRLINE);
        assert_eq!(d.meter_tick, palette::GRID_LINE);
        assert_ne!(d.meter_track, d.well);
    }

    #[test]
    fn light_theme_meets_wcag_contrast_targets() {
        let l = palette::Theme::for_dark(false);
        assert!(!l.dark);
        assert_ne!(l.meter_track, l.well);

        let pairs = [
            (
                "text_primary/bg_secondary",
                l.text_primary,
                l.bg_secondary,
                7.0,
            ),
            ("text_primary/well", l.text_primary, l.well, 7.0),
            (
                "text_primary/bg_tertiary",
                l.text_primary,
                l.bg_tertiary,
                7.0,
            ),
            (
                "text_primary/panel_header",
                l.text_primary,
                l.panel_header,
                7.0,
            ),
            ("text_primary/cyan_dim", l.text_primary, l.cyan_dim, 7.0),
            (
                "text_secondary/bg_secondary",
                l.text_secondary,
                l.bg_secondary,
                4.5,
            ),
            ("text_secondary/well", l.text_secondary, l.well, 4.5),
            ("text_dim/bg_secondary", l.text_dim, l.bg_secondary, 4.5),
            ("text_dim/well", l.text_dim, l.well, 4.5),
            ("cyan/bg_secondary", l.cyan, l.bg_secondary, 4.5),
            ("cyan/well", l.cyan, l.well, 4.5),
            ("mint/bg_secondary", l.mint, l.bg_secondary, 4.5),
            ("mint/mint_dim", l.mint, l.mint_dim, 4.5),
            ("gold/bg_secondary", l.gold, l.bg_secondary, 4.5),
            ("gold/gold_dim", l.gold, l.gold_dim, 4.5),
            ("amber/bg_secondary", l.amber, l.bg_secondary, 4.5),
            ("amber/amber_dim", l.amber, l.amber_dim, 4.5),
            ("red/bg_secondary", l.red, l.bg_secondary, 4.5),
            ("red/red_dim", l.red, l.red_dim, 4.5),
            ("on_accent/cyan", l.on_accent, l.cyan, 4.5),
            ("on_accent/mint", l.on_accent, l.mint, 4.5),
            ("on_accent/stop_red", Color32::WHITE, l.stop_red, 4.5),
            // Empty & filled device meter boundary contrast (WCAG 1.4.11 >= 3:1; fills >= 4.5:1)
            ("meter_border/well", l.meter_border, l.well, 3.0),
            (
                "meter_border/meter_track",
                l.meter_border,
                l.meter_track,
                3.0,
            ),
            ("mint/meter_track", l.mint, l.meter_track, 4.5),
            ("amber/meter_track", l.amber, l.meter_track, 4.5),
            ("red/meter_track", l.red, l.meter_track, 4.5),
            ("gold/meter_track", l.gold, l.meter_track, 4.5),
        ];
        for (name, fg, bg, min_ratio) in pairs {
            let ratio = contrast_ratio(fg, bg);
            assert!(
                ratio >= min_ratio,
                "{name} contrast {ratio:.2}:1 below required {min_ratio:.1}:1"
            );
        }
    }

    #[test]
    fn pipeline_telemetry_badges_stay_software_truthful() {
        for dark in [true, false] {
            let t = palette::Theme::for_dark(dark);

            // Active pre-device signal (> 0.5%) with enabled device -> SIGNAL, never LIVE OUTPUT
            let (badge, _, _, _, detail) =
                pipeline_telemetry_state(&ConnectionState::Connected, 2, 1, false, 0.42, t);
            assert_eq!(badge, "SIGNAL");
            assert_ne!(badge, "LIVE OUTPUT");
            assert!(
                detail.contains("pre-device") && detail.contains("1/2 enabled"),
                "unexpected active detail: {detail}"
            );

            // Enabled device with sub-threshold nonzero pipeline (0.4%) must report actual 0.4%, not hardcoded 0.0%
            let (badge, _, _, _, detail) =
                pipeline_telemetry_state(&ConnectionState::Connected, 1, 1, false, 0.004, t);
            assert_eq!(badge, "ENABLED · IDLE");
            assert!(
                detail.contains("0.4%"),
                "idle detail must show actual sub-threshold pipeline pct, got: {detail}"
            );
            assert!(!detail.contains("0.0%"));

            // Exact zero idle reports 0.0%
            let (badge, _, _, _, detail) =
                pipeline_telemetry_state(&ConnectionState::Connected, 1, 1, false, 0.0, t);
            assert_eq!(badge, "ENABLED · IDLE");
            assert!(detail.contains("0.0%"), "got: {detail}");

            // Disarmed (linked devices, 0 enabled) even with nonzero preview signal
            let (badge, _, _, _, detail) =
                pipeline_telemetry_state(&ConnectionState::Connected, 2, 0, false, 0.85, t);
            assert_eq!(badge, "DISARMED");
            assert_eq!(detail, "2 linked · 0 enabled");

            // Audio-only and Error states
            let (badge, _, _, _, _) =
                pipeline_telemetry_state(&ConnectionState::AudioOnly, 0, 0, false, 0.5, t);
            assert_eq!(badge, "AUDIO ONLY");
            let (badge, _, _, _, _) = pipeline_telemetry_state(
                &ConnectionState::Error("timeout".to_owned()),
                0,
                0,
                false,
                0.5,
                t,
            );
            assert_eq!(badge, "SERVER ERROR");
        }
    }

    #[test]
    fn device_output_meter_expands_with_contrasting_track_in_dark_and_light_modes() {
        for dark in [true, false] {
            let t = palette::Theme::for_dark(dark);
            for (win_w, min_expected_meter_w) in [(640.0, 360.0), (1100.0, 800.0)] {
                let ctx = egui::Context::default();
                ctx.set_visuals(if dark {
                    Visuals::dark()
                } else {
                    Visuals::light()
                });
                let mut meter_rect_out = Rect::NOTHING;
                let _ = ctx.run(
                    egui::RawInput {
                        screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(win_w, 320.0))),
                        ..Default::default()
                    },
                    |ctx| {
                        egui::CentralPanel::default().show(ctx, |ui| {
                            eicas_panel(ui, |ui| {
                                eicas_tile(ui, |ui| {
                                    ui.horizontal(|ui| {
                                        ui.vertical(|ui| {
                                            let _ =
                                                ui.add_sized([68.0, 56.0], Button::new("Enable"));
                                        });
                                        ui.vertical(|ui| {
                                            ui.horizontal(|ui| {
                                                ui.add_sized(
                                                    [52.0, 16.0],
                                                    egui::Label::new("0.00%"),
                                                );
                                                eicas_pill(
                                                    ui,
                                                    "EST",
                                                    t.text_dim,
                                                    t.panel_header,
                                                    t.hairline,
                                                );
                                                let meter_w = ui.available_width().max(120.0);
                                                let (rect, _) = ui.allocate_exact_size(
                                                    vec2(meter_w, 14.0),
                                                    egui::Sense::hover(),
                                                );
                                                draw_device_output_meter(
                                                    ui.painter(),
                                                    rect,
                                                    0.0,
                                                    false,
                                                    false,
                                                    0.0,
                                                    1.0,
                                                    t,
                                                );
                                                meter_rect_out = rect;
                                            });
                                        });
                                    });
                                });
                            });
                        });
                    },
                );
                assert!(
                    meter_rect_out.width() >= min_expected_meter_w,
                    "dark={dark} win_w={win_w}: meter width {:.1} < expected {min_expected_meter_w}",
                    meter_rect_out.width()
                );
                assert!(
                    meter_rect_out.right() <= win_w,
                    "dark={dark} win_w={win_w}: meter right {:.1} exceeded viewport {win_w}",
                    meter_rect_out.right()
                );
                assert!((meter_rect_out.height() - 14.0).abs() < 0.01);
            }
        }
    }

    #[test]
    fn narrow_640px_controls_and_nested_device_rows_stay_within_viewport() {
        for dark in [true, false] {
            let t = palette::Theme::for_dark(dark);
            // Sweep minimum (624/640), transition widths (700/760/820/900), and common desktop (1100)
            for win_w in [624.0_f32, 640.0, 700.0, 760.0, 820.0, 900.0, 1100.0] {
                let ctx = egui::Context::default();
                ctx.set_visuals(if dark {
                    Visuals::dark()
                } else {
                    Visuals::light()
                });
                ctx.style_mut(|s| {
                    s.spacing.item_spacing = vec2(7.0, 5.0);
                    s.spacing.button_padding = vec2(9.0, 4.5);
                });

                let mut min_vibe = 0.0_f32;
                let mut max_vibe = 1.0_f32;
                let output_gain = 1.0_f32;
                let mut binary_level = 0.80_f32;
                let mut hybrid_blend = 0.55_f32;
                let mut dynamic_curve = 1.2_f32;
                let mut attack_curve = 0.7_f32;
                let mut decay_curve = 1.8_f32;
                let mut release_curve = 1.3_f32;
                let mut tease_ratio = 0.28_f32;
                let mut tease_drop = 0.48_f32;
                let mut surge_boost = 0.34_f32;
                let mut pulse_depth = 0.16_f32;
                let mut dev_mul = 1.0_f32;
                let mut dev_min = 0.0_f32;
                let mut dev_max = 1.0_f32;
                let mut vibe = VibratorProps::default();
                let mut osc = OscillatorProps::default();

                let mut max_content_right = 0.0_f32;
                let mut gain_rect = Rect::NOTHING;
                let mut cap_rect = Rect::NOTHING;
                let mut floor_rect = Rect::NOTHING;
                let mut ceiling_rect = Rect::NOTHING;
                let mut strength_rect = Rect::NOTHING;

                for _ in 0..3 {
                    let _ = ctx.run(
                        egui::RawInput {
                            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(win_w, 2000.0))),
                            ..Default::default()
                        },
                        |ctx| {
                            egui::CentralPanel::default()
                                .frame(
                                    egui::Frame::central_panel(&ctx.style())
                                        .inner_margin(egui::Margin::symmetric(12, 10)),
                                )
                                .show(ctx, |ui| {
                                    eicas_panel(ui, |ui| {
                                        // 1. OUTPUT split row
                                        let wide_output = ui.available_width() >= 740.0;
                                        let mut draw_gain = |ui: &mut Ui| {
                                            let mut gain_t =
                                                (output_gain / 2.0).clamp(0.0, 1.0).sqrt();
                                            let r = ui.add(
                                                Slider::new(&mut gain_t, 0.0..=1.0).text("Gain"),
                                            );
                                            gain_rect = r.rect;
                                            eicas_pill(
                                                ui,
                                                &format!("{output_gain:.2}"),
                                                t.cyan,
                                                t.panel_header,
                                                t.hairline,
                                            );
                                        };
                                        slider_row(ui, |ui| {
                                            section_label(ui, "OUTPUT", t.gold);
                                            floor_rect = ui
                                                .add(
                                                    Slider::new(&mut min_vibe, 0.0..=1.0)
                                                        .fixed_decimals(2)
                                                        .text("Floor"),
                                                )
                                                .rect;
                                            ceiling_rect = ui
                                                .add(
                                                    Slider::new(&mut max_vibe, 0.0..=1.0)
                                                        .fixed_decimals(2)
                                                        .text("Ceiling"),
                                                )
                                                .rect;
                                            if wide_output {
                                                draw_gain(ui);
                                            }
                                        });
                                        if !wide_output {
                                            slider_row(ui, |ui| {
                                                section_label(ui, "    ", t.text_dim);
                                                draw_gain(ui);
                                            });
                                        }

                                        // 2. Expanded Envelope + Smooth + Trigger (Hybrid) + Curves + Climax rows
                                        let mut attack_ms = defaults::ATTACK_MS;
                                        let mut decay_ms = defaults::DECAY_MS;
                                        let mut sustain_level = defaults::SUSTAIN_LEVEL;
                                        let mut release_ms = defaults::RELEASE_MS;
                                        let mut output_slew_ms = defaults::OUTPUT_SLEW_MS;
                                        let mut threshold_knee = defaults::THRESHOLD_KNEE;
                                        ui.indent("shape_indent", |ui| {
                                            ui.horizontal(|ui| {
                                                section_label(ui, "ENVELOPE", t.mint);
                                                ui.add(
                                                    Slider::new(&mut attack_ms, 0.5..=500.0)
                                                        .logarithmic(true)
                                                        .suffix("ms")
                                                        .text("Attack"),
                                                );
                                                ui.add(
                                                    Slider::new(&mut decay_ms, 1.0..=1000.0)
                                                        .logarithmic(true)
                                                        .suffix("ms")
                                                        .text("Decay"),
                                                );
                                            });
                                            ui.horizontal(|ui| {
                                                section_label(ui, "    ", t.text_dim);
                                                ui.add(
                                                    Slider::new(&mut sustain_level, 0.0..=1.0)
                                                        .fixed_decimals(2)
                                                        .text("Sustain"),
                                                );
                                                ui.add(
                                                    Slider::new(&mut release_ms, 1.0..=2000.0)
                                                        .logarithmic(true)
                                                        .suffix("ms")
                                                        .text("Release"),
                                                );
                                            });
                                            ui.indent("trigger_indent", |ui| {
                                                let wide_trigger = ui.available_width() >= 840.0;
                                                let mut draw_trig_sec = |ui: &mut Ui| {
                                                    ui.add(
                                                        Slider::new(&mut hybrid_blend, 0.0..=1.0)
                                                            .fixed_decimals(2)
                                                            .text("Punch mix"),
                                                    );
                                                    ui.add(
                                                        Slider::new(&mut dynamic_curve, 0.4..=2.4)
                                                            .fixed_decimals(2)
                                                            .text("Curve"),
                                                    );
                                                };
                                                ui.horizontal(|ui| {
                                                    ui.label("Trigger");
                                                    ComboBox::from_id_salt("test_trigger_mode")
                                                        .selected_text("Hybrid punch")
                                                        .show_ui(ui, |_| {});
                                                    ui.add(
                                                        Slider::new(&mut binary_level, 0.0..=1.0)
                                                            .fixed_decimals(2)
                                                            .text("Punch"),
                                                    );
                                                    if wide_trigger {
                                                        draw_trig_sec(ui);
                                                    }
                                                });
                                                if !wide_trigger {
                                                    ui.horizontal(|ui| {
                                                        draw_trig_sec(ui);
                                                    });
                                                }

                                                ui.horizontal(|ui| {
                                                    ui.label("Smooth");
                                                    ui.add(
                                                        Slider::new(
                                                            &mut output_slew_ms,
                                                            1.0..=220.0,
                                                        )
                                                        .logarithmic(true)
                                                        .suffix("ms")
                                                        .text("Motor ramp"),
                                                    );
                                                    ui.add(
                                                        Slider::new(
                                                            &mut threshold_knee,
                                                            0.0..=0.35,
                                                        )
                                                        .fixed_decimals(2)
                                                        .text("Edge soft"),
                                                    );
                                                });

                                                let wide_curves = ui.available_width() >= 600.0;
                                                ui.horizontal(|ui| {
                                                    ui.label("Curves");
                                                    ui.add(
                                                        Slider::new(&mut attack_curve, 0.1..=4.0)
                                                            .text("A"),
                                                    );
                                                    ui.add(
                                                        Slider::new(&mut decay_curve, 0.1..=4.0)
                                                            .text("D"),
                                                    );
                                                    if wide_curves {
                                                        ui.add(
                                                            Slider::new(
                                                                &mut release_curve,
                                                                0.1..=4.0,
                                                            )
                                                            .text("R"),
                                                        );
                                                    }
                                                });
                                                if !wide_curves {
                                                    ui.horizontal(|ui| {
                                                        ui.add(
                                                            Slider::new(
                                                                &mut release_curve,
                                                                0.1..=4.0,
                                                            )
                                                            .text("R"),
                                                        );
                                                    });
                                                }
                                            });

                                            let wide_climax = ui.available_width() >= 880.0;
                                            let mut draw_climax_sec = |ui: &mut Ui| {
                                                ui.add(
                                                    Slider::new(&mut surge_boost, 0.0..=1.20)
                                                        .text("Surge"),
                                                );
                                                ui.add(
                                                    Slider::new(&mut pulse_depth, 0.0..=0.45)
                                                        .text("Pulse"),
                                                );
                                            };
                                            ui.horizontal(|ui| {
                                                ui.add(
                                                    Slider::new(&mut tease_ratio, 0.05..=0.50)
                                                        .text("Tease Span"),
                                                );
                                                ui.add(
                                                    Slider::new(&mut tease_drop, 0.0..=0.90)
                                                        .text("Tease Dip"),
                                                );
                                                if wide_climax {
                                                    draw_climax_sec(ui);
                                                }
                                            });
                                            if !wide_climax {
                                                ui.horizontal(|ui| {
                                                    draw_climax_sec(ui);
                                                });
                                            }
                                        });
                                    });

                                    // 3. Nested synthetic device panel with Cap + Vibrator + Oscillator
                                    eicas_panel(ui, |ui| {
                                        eicas_tile(ui, |ui| {
                                            ui.horizontal(|ui| {
                                                ui.vertical(|ui| {
                                                    let _ = ui.add_sized(
                                                        [68.0, 56.0],
                                                        Button::new("Enable"),
                                                    );
                                                });
                                                ui.vertical(|ui| {
                                                    let wide_dev = ui.available_width() >= 660.0;
                                                    let mut draw_cap = |ui: &mut Ui| {
                                                        ui.label("Cap: ");
                                                        cap_rect = ui
                                                            .add(
                                                                Slider::new(
                                                                    &mut dev_max,
                                                                    0.0..=1.0,
                                                                )
                                                                .fixed_decimals(2),
                                                            )
                                                            .rect;
                                                    };
                                                    slider_row(ui, |ui| {
                                                        ui.label("Strength: ");
                                                        strength_rect = ui
                                                            .add(
                                                                Slider::new(
                                                                    &mut dev_mul,
                                                                    0.05..=10.0,
                                                                )
                                                                .logarithmic(true),
                                                            )
                                                            .rect;
                                                        ui.label("Cut-off: ");
                                                        ui.add(
                                                            Slider::new(&mut dev_min, 0.0..=1.0)
                                                                .fixed_decimals(2),
                                                        );
                                                        if wide_dev {
                                                            draw_cap(ui);
                                                        }
                                                    });
                                                    if !wide_dev {
                                                        slider_row(ui, |ui| {
                                                            draw_cap(ui);
                                                        });
                                                    }
                                                    ui.indent("vibe_indent", |ui| {
                                                        ui.group(|ui| {
                                                            vibrator_widget(ui, 0, &mut vibe);
                                                            oscillator_widget(ui, 0, &mut osc);
                                                        });
                                                    });
                                                });
                                            });
                                        });
                                    });

                                    max_content_right = ui.min_rect().right();
                                });
                        },
                    );
                }

                // Zero horizontal overflow beyond the viewport inner right edge (win_w - 12px margin + 1px tolerance)
                assert!(
                    max_content_right <= win_w - 11.0,
                    "dark={dark} win_w={win_w}: content right {max_content_right:.1} overflowed viewport (limit {:.1})",
                    win_w - 11.0
                );
                assert!(gain_rect.right() <= win_w - 12.0);
                assert!(cap_rect.right() <= win_w - 12.0);

                // Verify split at narrow widths vs single-row at desktop 1100px
                if win_w <= 640.0 {
                    assert!(
                        gain_rect.top() > floor_rect.top() + 10.0,
                        "win_w={win_w}: Gain should wrap below Floor (gain={gain_rect:?}, floor={floor_rect:?})"
                    );
                    assert!(
                        cap_rect.top() > strength_rect.top() + 10.0,
                        "win_w={win_w}: Cap should wrap below Strength (cap={cap_rect:?}, strength={strength_rect:?})"
                    );
                } else if win_w >= 1100.0 {
                    assert!(
                        gain_rect.left() > floor_rect.right()
                            && (gain_rect.top() - floor_rect.top()).abs() < 0.5
                            && (ceiling_rect.top() - floor_rect.top()).abs() < 0.5,
                        "win_w={win_w}: Floor/Ceiling/Gain must sit level inline at desktop width (floor={floor_rect:?}, ceil={ceiling_rect:?}, gain={gain_rect:?})"
                    );
                    assert!(
                        cap_rect.left() > strength_rect.right()
                            && (cap_rect.top() - strength_rect.top()).abs() < 0.5,
                        "win_w={win_w}: Strength/Cap must sit level inline at desktop width (strength={strength_rect:?}, cap={cap_rect:?})"
                    );
                }
            }
        }
    }

    #[test]
    fn narrow_640px_split_sliders_remain_interactive() {
        let ctx = egui::Context::default();
        ctx.set_visuals(Visuals::light());
        let mut output_gain = 1.0_f32;
        let mut dev_max = 1.0_f32;
        let mut gain_track_rect = Rect::NOTHING;
        let mut cap_track_rect = Rect::NOTHING;

        let render_frame = |ctx: &egui::Context,
                            events: Vec<egui::Event>,
                            output_gain: &mut f32,
                            dev_max: &mut f32,
                            gain_track_rect: &mut Rect,
                            cap_track_rect: &mut Rect| {
            let t = palette::Theme::for_dark(false);
            let _ = ctx.run(
                egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(640.0, 480.0))),
                    events,
                    ..Default::default()
                },
                |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| {
                        let wide_output = ui.available_width() >= 740.0;
                        assert!(!wide_output);
                        ui.horizontal(|ui| {
                            section_label(ui, "    ", t.text_dim);
                            let gain_max = 2.0_f32;
                            let mut gain_t = (*output_gain / gain_max).clamp(0.0, 1.0).sqrt();
                            let r = ui.add(Slider::new(&mut gain_t, 0.0..=1.0).text("Gain"));
                            if r.changed() {
                                *output_gain = gain_t.powi(2) * gain_max;
                            }
                            *gain_track_rect = r.rect;
                        });
                        ui.horizontal(|ui| {
                            ui.label("Cap: ");
                            let r = ui.add(Slider::new(dev_max, 0.0..=1.0).fixed_decimals(2));
                            *cap_track_rect = r.rect;
                        });
                    });
                },
            );
        };

        // Frame 1: measure slider rects
        render_frame(
            &ctx,
            vec![],
            &mut output_gain,
            &mut dev_max,
            &mut gain_track_rect,
            &mut cap_track_rect,
        );
        assert!(gain_track_rect.width() > 40.0 && gain_track_rect.right() < 640.0);
        assert!(cap_track_rect.width() > 40.0 && cap_track_rect.right() < 640.0);

        // Frame 2-3: drag near left side of Gain slider track (first 40px of widget rect)
        let gain_pt = pos2(gain_track_rect.left() + 25.0, gain_track_rect.center().y);
        render_frame(
            &ctx,
            vec![
                egui::Event::PointerMoved(gain_pt),
                egui::Event::PointerButton {
                    pos: gain_pt,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: egui::Modifiers::NONE,
                },
            ],
            &mut output_gain,
            &mut dev_max,
            &mut gain_track_rect,
            &mut cap_track_rect,
        );
        render_frame(
            &ctx,
            vec![egui::Event::PointerButton {
                pos: gain_pt,
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: egui::Modifiers::NONE,
            }],
            &mut output_gain,
            &mut dev_max,
            &mut gain_track_rect,
            &mut cap_track_rect,
        );
        assert!(
            (output_gain - 1.0).abs() > 0.05,
            "narrow Gain slider should respond to pointer drag (got {output_gain})"
        );

        // Frame 4-5: drag near middle of Cap slider track
        let cap_pt = pos2(cap_track_rect.left() + 45.0, cap_track_rect.center().y);
        render_frame(
            &ctx,
            vec![
                egui::Event::PointerMoved(cap_pt),
                egui::Event::PointerButton {
                    pos: cap_pt,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: egui::Modifiers::NONE,
                },
            ],
            &mut output_gain,
            &mut dev_max,
            &mut gain_track_rect,
            &mut cap_track_rect,
        );
        render_frame(
            &ctx,
            vec![egui::Event::PointerButton {
                pos: cap_pt,
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: egui::Modifiers::NONE,
            }],
            &mut output_gain,
            &mut dev_max,
            &mut gain_track_rect,
            &mut cap_track_rect,
        );
        assert!(
            dev_max < 0.85,
            "narrow Cap slider should respond to pointer drag (got {dev_max})"
        );
    }
}

fn set_capture_status(status: &Arc<Mutex<String>>, value: impl Into<String>) {
    if let Ok(mut guard) = status.lock() {
        *guard = value.into();
    }
}

// ---------------------------------------------------------------------------
// Settings Window
// ---------------------------------------------------------------------------

fn settings_window_widget(ctx: &egui::Context, show_settings: &mut bool, settings: &mut Settings) {
    Window::new("Settings")
        .open(show_settings)
        .resizable(false)
        .collapsible(false)
        .show(ctx, |ui| {
            ui.checkbox(&mut settings.use_dark_mode, "Use dark mode");
            ui.checkbox(
                &mut settings.start_scanning_on_startup,
                "Start scanning on startup",
            );
            ui.checkbox(
                &mut settings.save_device_settings,
                "Remember device settings",
            );

            ui.label("Automatic fast capture is the default: event wakeups + 1 ms fallback checks.");
            let mut current_value = settings.use_polling_rate.load(Ordering::Relaxed);
            if ui
                .checkbox(&mut current_value, "Compatibility: fixed polling interval")
                .changed()
            {
                settings
                    .use_polling_rate
                    .store(current_value, Ordering::Relaxed);
            }

            ui.separator();

            ui.add_enabled_ui(current_value, |ui| {
                let mut poll = settings.polling_rate_ms.load();
                if ui.add(Slider::new(&mut poll, 1.0..=100.0).text("Polling interval (ms)")).changed() { settings.polling_rate_ms.store(poll); }
                let mut buffer = settings.capture_buffer_ms.load();
                if ui.add(Slider::new(&mut buffer, 10.0..=200.0).text("Compatibility buffer (ms)")).changed() { settings.capture_buffer_ms.store(buffer); }
            });
            ui.label("Fixed polling is not sample rate. Native-rate capture avoids app resampling.");
            ui.label("Automatic mode lets Windows choose the buffer; actual values appear in audio status.");

            // Pipeline toggle
            ui.checkbox(
                &mut settings.use_advanced_processing,
                "Use advanced processing (ChloeVibes engine)",
            )
            .on_hover_text(
                "When enabled, uses FFT spectral analysis, ADSR envelope,\n\
                 and gate with hysteresis. When disabled, uses original\n\
                 simple RMS processing.",
            );

            if !settings.use_advanced_processing {
                ui.checkbox(
                    &mut settings.enable_persistence,
                    "Enable vibration persistence (legacy)",
                );
            }
        });
}

// ---------------------------------------------------------------------------
// Device Widget (unchanged from original)
// ---------------------------------------------------------------------------

#[derive(Clone)]
struct VibratorProps {
    is_enabled: bool,
    multiplier: f32,
    min: f32,
    max: f32,
}

impl Default for VibratorProps {
    fn default() -> Self {
        Self {
            is_enabled: true,
            multiplier: 1.0,
            min: 0.0,
            max: 1.0,
        }
    }
}

#[derive(Clone)]
struct OscillatorProps {
    is_enabled: bool,
    multiplier: f32,
    min: f32,
    max: f32,
}

impl Default for OscillatorProps {
    fn default() -> Self {
        Self {
            is_enabled: true,
            multiplier: 1.0,
            min: 0.0,
            max: 1.0,
        }
    }
}

fn device_widget(
    ui: &mut Ui,
    device: Arc<ButtplugClientDevice>,
    props: &mut DeviceProps,
    vibration_level: f32,
    runtime: &Runtime,
) {
    let t = palette::Theme::for_dark(ui.visuals().dark_mode);
    eicas_tile(ui, |ui| {
        ui.horizontal_wrapped(|ui| {
            let title = if cfg!(debug_assertions) {
                format!("({}) {}", device.index(), device.name())
            } else {
                device.name().to_string()
            };
            ui.label(
                RichText::new(title)
                    .size(12.0)
                    .strong()
                    .color(t.text_primary),
            );
            eicas_pill(
                ui,
                props.motor_kind.label(),
                t.cyan,
                t.panel_header,
                t.hairline,
            );
            if props.is_enabled {
                eicas_pill(ui, "ENABLED", t.on_accent, t.mint, t.mint).on_hover_text(
                    "Enabled in app (software state only — does not verify wireless delivery or physical motor response).",
                );
            } else {
                eicas_pill(ui, "STANDBY", t.text_dim, t.panel_header, t.hairline).on_hover_text(
                    "Disarmed in app — app commands 0% (software state only; does not verify wireless delivery or physical stop).",
                );
            }
            if let Some(bat) = props.battery_state.get_level() {
                let bat_pct = (bat * 100.0).clamp(0.0, 100.0);
                let bat_col = if bat_pct <= 20.0 {
                    t.amber
                } else {
                    t.text_secondary
                };
                ui.label(
                    RichText::new(format!("Battery: {:.0}%", bat_pct))
                        .size(10.0)
                        .color(bat_col)
                        .monospace(),
                );
            }
        });

        ui.add_space(4.0);
        let (speed, cutoff) = props.calculate_visual_output(vibration_level);

        ui.horizontal(|ui| {
            let label = if props.is_enabled {
                "Enabled"
            } else {
                "Enable"
            };
            let enable_button =
                Button::new(RichText::new(label).strong().color(if props.is_enabled {
                    t.on_accent
                } else {
                    t.text_primary
                }))
                .fill(if props.is_enabled {
                    t.mint
                } else {
                    t.bg_tertiary
                })
                .stroke(Stroke::new(
                    1.0_f32,
                    if props.is_enabled { t.mint } else { t.hairline },
                ));
            ui.vertical(|ui| {
                if ui.add_sized([68.0, 56.0], enable_button).clicked() {
                    props.is_enabled = !props.is_enabled;
                    if !props.is_enabled {
                        runtime.spawn(device.stop());
                    }
                }
            });
            ui.vertical(|ui| {
                const DEVICE_METER_TIP: &str = "Software pre-motor estimate (includes motor rest floor, feel curve, Strength, and Cap; omits per-motor Vibrator/Oscillator settings and the below-0.8% cut to zero; red CUT->0 indicates Cut-off zeroes the app command). Does not verify wireless delivery or physical response.";
                ui.horizontal(|ui| {
                    let shown_speed = if props.is_enabled { speed } else { 0.0 };
                    ui.add_sized(
                        [52.0, 16.0],
                        egui::Label::new(
                            RichText::new(format!("{:.2}%", shown_speed * 100.0))
                                .size(11.0)
                                .strong()
                                .color(if !props.is_enabled {
                                    t.text_dim
                                } else if cutoff {
                                    t.red
                                } else if speed > 0.005 {
                                    t.mint
                                } else {
                                    t.text_secondary
                                })
                                .monospace(),
                        ),
                    )
                    .on_hover_text(DEVICE_METER_TIP);
                    if props.is_enabled && cutoff {
                        eicas_pill(ui, "CUT→0", t.red, t.red_dim, t.red)
                            .on_hover_text(DEVICE_METER_TIP);
                    } else {
                        eicas_pill(ui, "EST", t.text_dim, t.panel_header, t.hairline)
                            .on_hover_text(DEVICE_METER_TIP);
                    }
                    let meter_w = ui.available_width().max(120.0);
                    let (meter_rect, meter_resp) =
                        ui.allocate_exact_size(vec2(meter_w, 14.0), egui::Sense::hover());
                    draw_device_output_meter(
                        ui.painter(),
                        meter_rect,
                        shown_speed,
                        props.is_enabled,
                        cutoff,
                        props.min,
                        props.max,
                        t,
                    );
                    meter_resp.on_hover_text(DEVICE_METER_TIP);
                });
                let wide_device_controls = ui.available_width() >= 660.0;
                let mut draw_cap_control = |ui: &mut Ui| {
                    ui.label("Cap: ");
                    let slider = ui.add(Slider::new(&mut props.max, 0.0..=1.0).fixed_decimals(2));
                    if slider.double_clicked() {
                        props.max = 1.0;
                    }
                };
                slider_row(ui, |ui| {
                    ui.label("Strength: ");
                    // Log scale must stay > 0 (egui panics on log(0)).
                    props.multiplier = props.multiplier.clamp(0.05, 10.0);
                    let slider =
                        ui.add(Slider::new(&mut props.multiplier, 0.05..=10.0).logarithmic(true));
                    if slider.double_clicked() {
                        props.multiplier = 1.0;
                    }
                    ui.label("Cut-off: ");
                    let slider = ui.add(Slider::new(&mut props.min, 0.0..=1.0).fixed_decimals(2));
                    if slider.double_clicked() {
                        props.min = 0.0;
                    }
                    if wide_device_controls {
                        draw_cap_control(ui);
                    }
                });
                if !wide_device_controls {
                    slider_row(ui, |ui| {
                        draw_cap_control(ui);
                    });
                }
                if !props.vibrators.is_empty() {
                    ui.push_id(("vibrators", device.index()), |ui| {
                        ui.collapsing("Vibrators", |ui| {
                            ui.group(|ui| {
                                for (i, vibe) in props.vibrators.iter_mut().enumerate() {
                                    vibrator_widget(ui, i, vibe);
                                }
                            });
                        });
                    });
                }
                if !props.oscillators.is_empty() {
                    ui.push_id(("oscillators", device.index()), |ui| {
                        ui.collapsing("Oscillators", |ui| {
                            ui.group(|ui| {
                                for (i, osc) in props.oscillators.iter_mut().enumerate() {
                                    oscillator_widget(ui, i, osc);
                                }
                            });
                        });
                    });
                }
            })
        });
    });
}

fn vibrator_widget(ui: &mut Ui, index: usize, vibe: &mut VibratorProps) {
    let t = palette::Theme::for_dark(ui.visuals().dark_mode);
    let avail = ui.available_width();
    let wide = avail >= 860.0;
    let medium = avail >= 500.0;
    let mut draw_min = |ui: &mut Ui| {
        ui.label("Minimum: ");
        let slider = ui.add(Slider::new(&mut vibe.min, 0.0..=1.0).fixed_decimals(2));
        if slider.double_clicked() {
            vibe.min = 0.0;
        }
    };
    let mut draw_max = |ui: &mut Ui| {
        ui.label("Maximum: ");
        let slider = ui.add(Slider::new(&mut vibe.max, 0.0..=1.0).fixed_decimals(2));
        if slider.double_clicked() {
            vibe.max = 1.0;
        }
    };
    slider_row(ui, |ui| {
        ui.label(format!("Vibe {index}: "));
        let label = if vibe.is_enabled { "Enabled" } else { "Enable" };
        let button = Button::new(RichText::new(label).color(if vibe.is_enabled {
            t.on_accent
        } else {
            t.text_primary
        }))
        .fill(if vibe.is_enabled {
            t.mint
        } else {
            t.bg_tertiary
        });
        if ui.add(button).clicked() {
            vibe.is_enabled = !vibe.is_enabled;
        }
        ui.label("Multiplier: ");
        // NEVER log-scale from 0 — panics every frame when Vibrators panel is open.
        vibe.multiplier = vibe.multiplier.clamp(0.05, 5.0);
        let slider = ui.add(Slider::new(&mut vibe.multiplier, 0.05..=5.0).logarithmic(true));
        if slider.double_clicked() {
            vibe.multiplier = 1.0;
        }
        if wide {
            draw_min(ui);
            draw_max(ui);
        }
    });
    if !wide {
        if medium {
            slider_row(ui, |ui| {
                draw_min(ui);
                draw_max(ui);
            });
        } else {
            slider_row(ui, |ui| {
                draw_min(ui);
            });
            slider_row(ui, |ui| {
                draw_max(ui);
            });
        }
    }
}

fn oscillator_widget(ui: &mut Ui, index: usize, osc: &mut OscillatorProps) {
    let t = palette::Theme::for_dark(ui.visuals().dark_mode);
    let avail = ui.available_width();
    let wide = avail >= 860.0;
    let medium = avail >= 500.0;
    let mut draw_min = |ui: &mut Ui| {
        ui.label("Minimum: ");
        let slider = ui.add(Slider::new(&mut osc.min, 0.0..=1.0).fixed_decimals(2));
        if slider.double_clicked() {
            osc.min = 0.0;
        }
    };
    let mut draw_max = |ui: &mut Ui| {
        ui.label("Maximum: ");
        let slider = ui.add(Slider::new(&mut osc.max, 0.0..=1.0).fixed_decimals(2));
        if slider.double_clicked() {
            osc.max = 1.0;
        }
    };
    slider_row(ui, |ui| {
        ui.label(format!("Oscillator {index}: "));
        let label = if osc.is_enabled { "Enabled" } else { "Enable" };
        let button = Button::new(RichText::new(label).color(if osc.is_enabled {
            t.on_accent
        } else {
            t.text_primary
        }))
        .fill(if osc.is_enabled {
            t.mint
        } else {
            t.bg_tertiary
        });
        if ui.add(button).clicked() {
            osc.is_enabled = !osc.is_enabled;
        }
        ui.label("Multiplier: ");
        // NEVER log-scale from 0 — panics every frame when Oscillators panel is open.
        osc.multiplier = osc.multiplier.clamp(0.05, 5.0);
        let slider = ui.add(Slider::new(&mut osc.multiplier, 0.05..=5.0).logarithmic(true));
        if slider.double_clicked() {
            osc.multiplier = 1.0;
        }
        if wide {
            draw_min(ui);
            draw_max(ui);
        }
    });
    if !wide {
        if medium {
            slider_row(ui, |ui| {
                draw_min(ui);
                draw_max(ui);
            });
        } else {
            slider_row(ui, |ui| {
                draw_min(ui);
            });
            slider_row(ui, |ui| {
                draw_max(ui);
            });
        }
    }
}

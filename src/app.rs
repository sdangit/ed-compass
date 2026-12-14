//! Application runtime: owns the capture source, the analysis engine, the
//! journal watcher, and the capture writer, and glues them together.
//!
//! Deliberately free of UI: `pump()` drains whatever capture has produced and
//! returns; the caller decides how often to call it and when to take a snapshot.
//! That is what keeps the display rate independent of the capture rate, and it
//! lets the headless mode and the GUI share one implementation.

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::Result;
use crossbeam_channel::{Receiver, Sender, TryRecvError};

use crate::audio::StreamFormat;
use crate::audio::capture::{CaptureHandle, CaptureHealth, CaptureMessage};
use crate::capture_writer::{CaptureWriter, DetectorSidecar, TriggerDecision};

/// What the recordings and exports are costing, for the control panel.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DiskUsage {
    pub capture_bytes: u64,
    pub capture_budget: u64,
    pub export_bytes: u64,
    pub export_budget: u64,
    /// Observations held, including those whose audio has been evicted. This is
    /// the number that only ever goes up.
    pub records: usize,
}

#[derive(Debug, Clone)]
pub struct UserSettings {
    pub appearance: String,
    pub journal_enabled: bool,
    pub journal_path: String,
    pub journal_audio_offset_seconds: f32,
    pub show_journal_timing_overlay: bool,
    pub spectrogram_show_excess: bool,
    pub spectrogram_palette: String,
    pub detect_keying: bool,
    pub detect_structure: bool,
    pub direction_finding: bool,
}
use crate::config::Config;
use crate::journal::{GameState, JournalCorrelation, JournalWatcher, TimelineMarkerKind};
use crate::jump_timing::{JumpMilestone, JumpTimingStore, JumpTimingTracker};
use crate::pipeline::{AnalysisEngine, AnalysisSnapshot, Detection};

/// How far from 109.5 s still counts as the Landscape Signal.
///
/// The tool measures the reference at 109.67 s, so a couple of seconds is
/// generous without being loose.
/// How recently something must have been detected for SIGNAL to be lit.
///
/// Long enough to catch your eye after it has passed, short enough that the lamp
/// still describes the present.
const SIGNAL_RECENCY_SECONDS: f64 = 15.0;

const LANDSCAPE_TOLERANCE_SECONDS: f32 = 2.0;

fn journal_timestamp_to_timeline(
    timeline_now: f64,
    utc_now: chrono::DateTime<chrono::Utc>,
    journal_utc: chrono::DateTime<chrono::Utc>,
    route_offset_seconds: f32,
) -> f64 {
    let route_offset = chrono::Duration::milliseconds((route_offset_seconds * 1000.0) as i64);
    let audio_utc = journal_utc - route_offset;
    let delta = audio_utc.signed_duration_since(utc_now);
    timeline_now + delta.num_milliseconds() as f64 / 1000.0
}

/// A detection as shown in the event list.
#[derive(Debug, Clone)]
pub struct EventRecord {
    pub detection: Detection,
    pub star_system: Option<String>,
    pub star_pos: Option<[f64; 3]>,
    pub timestamp: String,
    pub captured_to: Option<PathBuf>,
    pub decision: TriggerDecision,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct JournalTimelineMarker {
    pub timeline_seconds: f64,
    pub kind: TimelineMarkerKind,
}

#[derive(Debug, Clone, PartialEq)]
pub struct JournalTimelineSpan {
    pub start_seconds: f64,
    pub end_seconds: f64,
    pub duration_seconds: f64,
    pub timing_outlier: bool,
    pub milestones: Vec<JumpMilestone>,
}

/// A detection waiting for its post-roll to arrive before being written.
struct PendingCapture {
    detection: Detection,
    /// Absolute frame at which enough post-roll exists.
    ready_at: u64,
    start_sample: u64,
    end_sample: u64,
    game: GameState,
    audio_start_utc: chrono::DateTime<chrono::Utc>,
    audio_end_utc: chrono::DateTime<chrono::Utc>,
    timestamp: String,
}

/// Why the status indicator reads what it does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    Starting,
    Warming,
    Capturing,
    NoSignal,
    Anomaly,
    DeviceLost,
}

impl Status {
    pub fn label(self) -> &'static str {
        match self {
            Status::Starting => "● STARTING",
            Status::Warming => "● LEARNING BACKGROUND",
            Status::Capturing => "● CAPTURING",
            Status::NoSignal => "● NO SIGNAL",
            Status::Anomaly => "● ANOMALY",
            Status::DeviceLost => "● DEVICE LOST",
        }
    }
}

pub struct App {
    cfg: Config,
    device_label: String,
    rx: Receiver<CaptureMessage>,
    /// Kept so capture can be started again on a device that appears later.
    tx: Sender<CaptureMessage>,
    /// Held so capture stops when the app is dropped.
    _capture: CaptureHandle,
    /// Watch for an output device and attach to it when one appears.
    ///
    /// Live capture only. A file or synthetic source has no device to lose, and
    /// probing on their behalf would attach a real one underneath them.
    reconnect: bool,
    last_device_probe: Option<Instant>,
    /// When a live stream disappeared. A short same-format reconnect can keep
    /// its analysis history by inserting this interval as a truthful gap.
    device_lost_at: Option<Instant>,
    /// Id of the endpoint or program the stream is open on, if any. Differs
    /// from the configured device while a stand-in is in use — see
    /// `on_stand_in`.
    device_id: Option<String>,
    /// Why the last choice could not be saved, until one is saved again.
    settings_problem: Option<String>,
    /// Run long analysis off the pumping thread. See `analyse_in_background`.
    background_analysis: bool,

    engine: Option<AnalysisEngine>,
    journal: Option<JournalWatcher>,
    writer: CaptureWriter,
    /// When the last capture was written, and where.
    ///
    /// Export consults this before writing. A capture from moments ago already
    /// contains the moment being asked about — the spans are longer than the gap
    /// — so writing a second copy would spend a hundred and fifty seconds of
    /// disk to save what is already saved, and telling someone their audio
    /// "failed" when it is sitting on disk is worse than either.
    last_capture: Option<(Instant, PathBuf)>,
    disk_usage: DiskUsage,
    disk_usage_at: Option<Instant>,

    pending: Vec<PendingCapture>,
    events: Vec<EventRecord>,
    journal_timeline_markers: VecDeque<JournalTimelineMarker>,
    journal_timeline_spans: VecDeque<JournalTimelineSpan>,
    jump_timing_tracker: JumpTimingTracker,
    jump_timing_store: Option<JumpTimingStore>,
    status: Status,
    error: Option<String>,
    /// Frame at which the most recent anomaly ended, for the status indicator.
    last_anomaly_frame: u64,
    last_journal_poll: Instant,
    config_path: Option<PathBuf>,

    /// Analysis suspended. Capture keeps running so the stream stays open, but
    /// nothing is fed to the engine.
    paused: bool,
    /// The negotiated format, kept so the engine can be rebuilt when a setting
    /// changes its buffer shapes.
    last_format: Option<StreamFormat>,
    capture_health: Option<CaptureHealth>,
    /// Whether each detector currently reports present, for the indicators.
    keying_present: bool,
    structure_present: bool,
    /// Keying is firing, but the game is playing music — so it may be the music.
    keying_suspect: bool,
    /// The period matches the Landscape Signal with high confidence. This is the
    /// only indicator that reliably separates the real signal from ship
    /// ambience — structure and keying both overlap with it.
    landscape_present: bool,
}

impl App {
    pub fn new(
        cfg: Config,
        device_label: String,
        capture: CaptureHandle,
        tx: Sender<CaptureMessage>,
        rx: Receiver<CaptureMessage>,
        capture_dir: PathBuf,
    ) -> Self {
        let journal = if cfg.journal_enabled {
            let dir = if cfg.journal_path.is_empty() {
                JournalWatcher::default_dir()
            } else {
                Some(PathBuf::from(&cfg.journal_path))
            };
            match dir {
                Some(d) => Some(JournalWatcher::new(d)),
                None => {
                    log::warn!("could not determine the journal directory; running without it");
                    None
                }
            }
        } else {
            None
        };

        Self {
            writer: CaptureWriter::new(capture_dir, &cfg),
            last_capture: None,
            disk_usage: DiskUsage::default(),
            disk_usage_at: None,
            cfg,
            device_label,
            rx,
            _capture: capture,
            tx,
            reconnect: false,
            last_device_probe: None,
            device_lost_at: None,
            device_id: None,
            settings_problem: None,
            background_analysis: false,
            engine: None,
            journal,
            pending: Vec::new(),
            events: Vec::new(),
            journal_timeline_markers: VecDeque::new(),
            journal_timeline_spans: VecDeque::new(),
            jump_timing_tracker: JumpTimingTracker::default(),
            jump_timing_store: None,
            status: Status::Starting,
            error: None,
            last_anomaly_frame: 0,
            last_journal_poll: Instant::now(),
            config_path: None,
            paused: false,
            last_format: None,
            capture_health: None,
            keying_present: false,
            structure_present: false,
            keying_suspect: false,
            landscape_present: false,
        }
    }

    // ---- runtime controls ----

    pub fn is_paused(&self) -> bool {
        self.paused
    }

    /// Suspend or resume analysis. The stream stays open either way, so
    /// resuming does not re-negotiate the device or restart the warm-up.
    pub fn set_paused(&mut self, paused: bool) {
        if self.paused != paused {
            log::info!("analysis {}", if paused { "paused" } else { "resumed" });
        }
        self.paused = paused;
    }

    /// Switch the spectrogram between raw level and background-subtracted.
    pub fn set_show_excess(&mut self, show: bool) {
        self.cfg.spectrogram_show_excess = show;
        self.remember(|c| c.spectrogram_show_excess = show);
    }

    pub fn detect_keying(&self) -> bool {
        self.cfg.detect_keying
    }

    pub fn detect_structure(&self) -> bool {
        self.cfg.detect_structure
    }

    pub fn overlay_enabled(&self) -> bool {
        self.cfg.overlay_enabled
    }

    /// Turn the in-game overlay on or off. Analysis is unaffected either way.
    pub fn set_overlay_enabled(&mut self, on: bool) {
        self.cfg.overlay_enabled = on;
        self.remember(|c| c.overlay_enabled = on);
    }

    /// Toggle either primary detector. Cheap: the background model is untouched.
    pub fn set_detectors(&mut self, keying: bool, structure: bool) {
        self.cfg.detect_keying = keying;
        self.cfg.detect_structure = structure;
        self.remember(|c| {
            c.detect_keying = keying;
            c.detect_structure = structure;
        });
        if let Some(engine) = self.engine.as_mut() {
            engine.set_detectors(keying, structure);
        }
        if !keying {
            self.keying_present = false;
        }
        if !structure {
            self.structure_present = false;
        }
    }

    pub fn direction_finding(&self) -> bool {
        self.cfg.direction_finding
    }

    /// Turn direction finding on or off.
    ///
    /// Unlike the detectors this changes the shape of every buffer — the ring
    /// gains or loses channels and the transform count changes — so the engine
    /// is rebuilt and the accumulated history is lost.
    pub fn set_direction_finding(&mut self, enabled: bool) {
        if self.cfg.direction_finding == enabled {
            return;
        }
        self.cfg.direction_finding = enabled;
        self.remember(|c| c.direction_finding = enabled);
        log::info!(
            "direction finding {} — rebuilding the analysis engine, history is lost",
            if enabled { "on" } else { "off" }
        );
        self.rebuild_engine();
    }

    fn rebuild_engine(&mut self) {
        if let Some(format) = self.last_format.clone() {
            self.engine = Some(self.new_engine(format));
            self.pending.clear();
            // A format means the endpoint is delivering again, so any recorded
            // failure is history. Clearing it together with the status keeps
            // the two from contradicting each other — "warming up" beside a
            // stale "device lost" message helps nobody.
            self.error = None;
            self.status = Status::Warming;
        }
    }

    /// Whether each primary detector currently reports something present.
    /// Frequency span of whatever is being detected right now, if anything.
    ///
    /// The overlay's lowest rung reports where something was found rather than
    /// what it was, because the whole point of that rung is things the named
    /// detectors cannot describe.
    pub fn active_band_hz(&self) -> Option<(f32, f32)> {
        self.engine.as_ref().and_then(|e| e.active_band_hz())
    }

    pub fn detections_present(&self) -> (bool, bool) {
        (self.keying_present, self.structure_present)
    }

    /// True when keying is firing while music plays, so the reading is suspect.
    pub fn keying_suspect(&self) -> bool {
        self.keying_suspect
    }

    /// The period matches the Landscape Signal. The strongest claim the tool
    /// makes, and the one worth acting on.
    pub fn landscape_present(&self) -> bool {
        self.landscape_present
    }

    /// Thargoid Sensor Morse, if it is being heard.
    pub fn morse(&self) -> Option<crate::analysis::morse::MorseDetection> {
        self.engine.as_ref().and_then(|e| e.morse())
    }

    /// Whether the SIGNAL lamp should be lit.
    ///
    /// One lamp, several recognised signals. The Landscape Signal is identified
    /// by its period and Thargoid Sensor Morse by its dot/dash ratio; both mean
    /// "something known is transmitting", so both light the same indicator and
    /// the detail line says which.
    /// Is SIGNAL lit?
    ///
    /// Lit while something was detected **recently**, timed from when it
    /// happened rather than from when the software noticed.
    ///
    /// The window is short on purpose. Lighting the lamp for anything still on
    /// screen sounds right and is not: detections are sparse but the display
    /// holds two minutes, so at least one is nearly always present and the lamp
    /// never goes out. Meanwhile the timeline strip showed the truth — a few
    /// marks, correctly placed. The lamp answers "is something happening"; the
    /// strip answers "when did things happen". Those are different windows, and
    /// giving them the same one made the lamp useless.
    /// Only what can be *named*: the Landscape Signal by its period, or a keyed
    /// transmission by its decode.
    ///
    /// A traced stroke used to count here too, and that was the wrong rung for
    /// it. The tracer is the least-established detector in the tool — it has
    /// never been validated against a reference sample anyone trusts — yet it was
    /// the only thing able to light the rung that means "this is a find". In
    /// flight it carpeted the timeline with the colour reserved for certainty.
    /// It now reports to ANOMALY.
    pub fn signal_present(&self) -> bool {
        self.landscape_present
            || self
                .morse()
                .is_some_and(|m| m.is_present(self.cfg.morse_threshold))
    }

    /// Has the tracer followed a stroke in the last few seconds?
    ///
    /// Feeds the ANOMALY rung: something changed and nothing here can say what.
    /// Timed from when the stroke happened rather than from when it was noticed,
    /// for the reason given on [`Self::signal_present`].
    pub fn traced_recently(&self) -> bool {
        let Some(engine) = self.engine.as_ref() else {
            return false;
        };
        let now = engine.timeline_seconds();
        engine
            .traced_strokes()
            .iter()
            .any(|s| now - s.end_seconds <= SIGNAL_RECENCY_SECONDS)
    }

    /// The current period estimate, for display.
    pub fn periodicity(&self) -> Option<crate::analysis::periodicity::PeriodicityResult> {
        self.engine.as_ref().and_then(|e| e.periodicity())
    }

    /// Track what the primary detectors report, and keep the audio for anything
    /// newly present.
    ///
    /// Deliberately silent. An audible alert was tried and removed: it played
    /// through the same endpoint being captured, so the tool fed its own
    /// two-tone chirp back into its own keying detector.
    fn check_detectors(&mut self) {
        let Some(engine) = self.engine.as_ref() else {
            return;
        };
        let keying = engine
            .keying()
            .is_some_and(|k| k.is_present(self.cfg.keying_threshold));
        // Two routes to the same claim, and the folded one is the only one that
        // has ever worked on real audio.
        //
        // The live scan reads the last few seconds of spectrogram, which on real
        // recordings scores drawn signals and ordinary ship ambience about
        // equally. The fold averages an hour of the excess tier against its own
        // period: a signal that repeats survives, and ambience — which does not
        // repeat — averages toward flat. Measured, the fold scored a synthetic
        // Landscape at 0.54 while two real ambience recordings scored 0.000.
        //
        // Either is allowed to light the lamp. The fold needs several cycles
        // before it says anything at all, so it is silent early in a session and
        // grows more sensitive the longer the ship sits still.
        let live_structure = engine.structure().is_present(self.cfg.structure_threshold);
        let folded_structure = engine
            .folded_structure()
            .is_present(self.cfg.structure_threshold);
        let structure = live_structure || folded_structure;

        // Music is the keying detector's main false positive, so a detection
        // made while a track is selected is marked suspect in the display.
        self.keying_suspect = keying && self.game_state().music_playing();

        let was_landscape = self.landscape_present;
        // Both routes to the period, because they fail differently. The live
        // autocorrelation never found it at all — measured across 465 captures,
        // not one matched — while the fold found it repeatedly, at whole
        // multiples. Consulting only the live one is why a confirmed encounter
        // showed as an ordinary anomaly.
        let live_landscape = engine.periodicity().is_some_and(|p| {
            crate::analysis::periodicity::matches_landscape(&p, LANDSCAPE_TOLERANCE_SECONDS)
        });
        let folded_landscape = engine.folded().is_some_and(|f| {
            crate::analysis::periodicity::fold_matches_landscape(
                f.period_seconds,
                f.cycles,
                LANDSCAPE_TOLERANCE_SECONDS,
            )
        });
        self.landscape_present = live_landscape || folded_landscape;

        // Keep the audio on the *rising edge*. The primary detectors used to
        // light up without recording anything, because only the novelty-event
        // scorer could trigger a capture — so the one thing worth keeping was
        // the one thing not kept.
        let rising_keying = keying && !self.keying_present;
        let rising_structure = structure && !self.structure_present;
        let rising_landscape = self.landscape_present && !was_landscape;
        if rising_landscape || rising_keying || rising_structure {
            let reason = if rising_landscape {
                "landscape"
            } else if rising_keying {
                "keying"
            } else {
                "structure"
            };
            if let Err(e) = self.keep_recent(self.cfg.detector_capture_seconds, reason, false) {
                log::warn!("could not keep the detected audio: {e:#}");
            }
        }

        self.keying_present = keying;
        self.structure_present = structure;
    }

    /// Write the most recent `seconds` of audio to disk with a sidecar.
    ///
    /// `forced` skips the cooldown and the hourly cap. Those exist to stop the
    /// *detectors* filling the disk while nobody is watching; a person pressing
    /// Export is not that. Applied to a deliberate action they refuse the one
    /// moment somebody actually wanted — which is exactly what happened the first
    /// time this was tried in the field, on a signal that was visible on screen
    /// and is now gone. The disk budget still applies, so this cannot run away.
    pub fn keep_recent(&mut self, seconds: f32, reason: &str, forced: bool) -> Result<PathBuf> {
        let engine = self
            .engine
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("no stream yet"))?;

        let now = Instant::now();
        if !forced {
            // A score of 1.0 clears the threshold; what is being tested here is
            // the rate limiting, not the evidence.
            let decision = self.writer.evaluate(1.0, now);
            if !decision.accepted() {
                anyhow::bail!("declined ({decision:?})");
            }
        }

        let format = engine.ring_format();
        let ring = engine.ring();
        let wanted = format.seconds_to_frames(seconds).min(ring.len_frames());
        if wanted == 0 {
            anyhow::bail!("there is no audio to keep yet");
        }
        let mut samples = Vec::new();
        ring.copy_latest(wanted, &mut samples);

        let period = engine.periodicity();
        let keying = engine.keying();
        let structure = engine.structure().clone();
        let game = self.game_state();
        let device = self.device_label.clone();
        let audio_end = chrono::Utc::now();
        let audio_start = audio_end
            - chrono::Duration::milliseconds(
                (wanted as f64 / format.sample_rate as f64 * 1000.0) as i64,
            );
        let journal_correlation = self.correlate_journal(audio_start, audio_end);

        let sidecar = DetectorSidecar {
            audio_evicted: false,
            captured_utc: chrono::Utc::now().to_rfc3339(),
            audio_file: String::new(),
            reason: reason.to_owned(),
            star_system: game.star_system.clone(),
            star_pos: game.star_pos,
            body: game.body.clone(),
            music_track: game.music_track.clone(),
            in_supercruise: game.in_supercruise,
            journal_correlation,
            sample_rate: format.sample_rate,
            channels: format.channels,
            device: device.clone(),
            seconds: wanted as f32 / format.sample_rate as f32,
            keying_confidence: keying.as_ref().map(|k| k.confidence),
            keying_tones_hz: keying
                .as_ref()
                .map(|k| k.tones_hz.clone())
                .unwrap_or_default(),
            keying_symbol_rate_hz: keying.as_ref().map(|k| k.symbol_rate_hz),
            structure_score: structure.score,
            folded_structure_score: engine.folded_structure().score,
            folded_period_seconds: engine.folded().map(|f| f.period_seconds),
            folded_cycles: engine.folded().map(|f| f.cycles),
            structure_coherence: structure.coherence,
            structure_sparsity: structure.sparsity,
            structure_orientation_diversity: structure.orientation_diversity,
            period_seconds: period.as_ref().map(|p| p.period_seconds),
            period_confidence: period.as_ref().map(|p| p.confidence),
            matches_landscape: period
                .as_ref()
                .is_some_and(|p| crate::analysis::periodicity::matches_landscape(p, 2.0)),
        };

        let written = self
            .writer
            .write_span(&samples, &format, &device, &game, sidecar, now);
        if let Ok(path) = &written {
            self.last_capture = Some((now, path.clone()));
        }
        written
    }

    /// A capture written within `within`, if there is one.
    ///
    /// Used by Export to report what is already on disk rather than duplicating
    /// it. Detector captures count: they are the same audio.
    pub fn recent_capture(&self, within: std::time::Duration) -> Option<&Path> {
        self.last_capture
            .as_ref()
            .filter(|(at, _)| at.elapsed() <= within)
            .map(|(_, p)| p.as_path())
    }

    pub fn config(&self) -> &Config {
        &self.cfg
    }

    /// Where choices made in the window are written back. Without it they last
    /// only until the window closes.
    pub fn set_config_path(&mut self, path: PathBuf) {
        let timing_path = JumpTimingStore::path_for_config(&path);
        self.jump_timing_store = match JumpTimingStore::load(timing_path) {
            Ok(store) => Some(store),
            Err(error) => {
                log::warn!("could not load hyperspace timing log: {error:#}");
                None
            }
        };
        self.config_path = Some(path);
    }

    pub fn config_path(&self) -> Option<&Path> {
        self.config_path.as_deref()
    }

    /// Commit the one-time desktop setup and redirect future user artifacts.
    pub fn complete_setup(&mut self, library_path: String, appearance: String) -> Result<()> {
        let root = PathBuf::from(library_path.trim());
        anyhow::ensure!(!library_path.trim().is_empty(), "choose a capture library");
        std::fs::create_dir_all(root.join("Captures"))?;
        std::fs::create_dir_all(root.join("Exports"))?;
        self.commit_settings(|cfg| {
            cfg.library_path = root.display().to_string();
            cfg.export_dir = Some(root.join("Exports").display().to_string());
            cfg.appearance.clone_from(&appearance);
            cfg.setup_complete = true;
        })?;
        self.writer.set_dir(root.join("Captures"));
        Ok(())
    }

    pub fn set_appearance(&mut self, appearance: String) {
        self.cfg.appearance.clone_from(&appearance);
        self.remember(|cfg| cfg.appearance = appearance);
    }

    /// Validate against the running configuration, update only the selected
    /// fields on disk, then make the same changes live.
    fn commit_settings(&mut self, update: impl Fn(&mut Config)) -> Result<()> {
        let mut next = self.cfg.clone();
        update(&mut next);
        next.validate()?;
        if let Some(path) = &self.config_path {
            Config::remember(path, update)?;
            self.settings_problem = None;
        }
        self.cfg = next;
        Ok(())
    }

    /// Validate and persist the settings dialog as one unit before changing
    /// live subsystems. Device switching remains separate because opening an
    /// external endpoint can fail independently of configuration validation.
    pub fn apply_user_settings(&mut self, settings: UserSettings) -> Result<()> {
        let journal_changed = self.cfg.journal_enabled != settings.journal_enabled
            || self.cfg.journal_path != settings.journal_path
            || self.cfg.journal_audio_offset_seconds != settings.journal_audio_offset_seconds;
        let direction_changed = self.cfg.direction_finding != settings.direction_finding;
        self.commit_settings(|cfg| {
            cfg.appearance.clone_from(&settings.appearance);
            cfg.journal_enabled = settings.journal_enabled;
            cfg.journal_path.clone_from(&settings.journal_path);
            cfg.journal_audio_offset_seconds = settings.journal_audio_offset_seconds;
            cfg.show_journal_timing_overlay = settings.show_journal_timing_overlay;
            cfg.spectrogram_show_excess = settings.spectrogram_show_excess;
            cfg.spectrogram_palette
                .clone_from(&settings.spectrogram_palette);
            cfg.detect_keying = settings.detect_keying;
            cfg.detect_structure = settings.detect_structure;
            cfg.direction_finding = settings.direction_finding;
        })?;
        if journal_changed {
            let dir = if self.cfg.journal_path.trim().is_empty() {
                JournalWatcher::default_dir()
            } else {
                Some(PathBuf::from(self.cfg.journal_path.trim()))
            };
            self.journal = if self.cfg.journal_enabled {
                dir.map(JournalWatcher::new)
            } else {
                None
            };
            self.journal_timeline_markers.clear();
            self.journal_timeline_spans.clear();
            self.jump_timing_tracker = JumpTimingTracker::default();
            self.last_journal_poll = Instant::now() - Duration::from_secs(1);
        }
        if direction_changed {
            log::info!(
                "direction finding {} — rebuilding the analysis engine, history is lost",
                if self.cfg.direction_finding {
                    "on"
                } else {
                    "off"
                }
            );
            self.rebuild_engine();
        } else if let Some(engine) = self.engine.as_mut() {
            engine.set_detectors(self.cfg.detect_keying, self.cfg.detect_structure);
        }
        if !self.cfg.detect_keying {
            self.keying_present = false;
        }
        if !self.cfg.detect_structure {
            self.structure_present = false;
        }
        Ok(())
    }

    pub fn persist_last_view(
        &mut self,
        time_seconds: f32,
        min_hz: f32,
        max_hz: f32,
        frequency_axis: &str,
        channel: &str,
    ) -> Result<()> {
        self.commit_settings(|cfg| {
            cfg.last_view_time_seconds = time_seconds;
            cfg.last_view_min_hz = min_hz;
            cfg.last_view_max_hz = max_hz;
            cfg.last_view_frequency_axis = frequency_axis.into();
            cfg.last_view_channel = channel.into();
        })
    }

    /// Change the journal directory without disturbing audio capture.
    /// An empty value restores the platform default.
    pub fn set_journal_path(&mut self, path: String) {
        self.cfg.journal_path.clone_from(&path);
        let dir = if self.cfg.journal_path.trim().is_empty() {
            JournalWatcher::default_dir()
        } else {
            Some(PathBuf::from(self.cfg.journal_path.trim()))
        };
        self.journal = if self.cfg.journal_enabled {
            dir.map(JournalWatcher::new)
        } else {
            None
        };
        self.journal_timeline_markers.clear();
        self.journal_timeline_spans.clear();
        self.jump_timing_tracker = JumpTimingTracker::default();
        self.last_journal_poll = Instant::now() - Duration::from_secs(1);
        self.remember(|cfg| cfg.journal_path = path);
    }

    /// Write one choice back to the config file, so the next launch starts the
    /// way this one was left.
    ///
    /// A failure is kept for the window to show, not only logged: a setting
    /// that silently reverts at the next launch is exactly the complaint this
    /// exists to answer.
    fn remember(&mut self, choice: impl FnOnce(&mut Config)) {
        let Some(path) = &self.config_path else {
            return;
        };
        match Config::remember(path, choice) {
            Ok(()) => self.settings_problem = None,
            Err(e) => {
                log::warn!("could not save the setting: {e:#}");
                self.settings_problem = Some(format!("settings not saved: {e:#}"));
            }
        }
    }

    /// Why choices made in the window are not being kept, if they are not.
    pub fn settings_problem(&self) -> Option<&str> {
        self.settings_problem.as_deref()
    }

    /// What the stream is standing in for, while the chosen output is absent.
    pub fn stand_in_note(&self) -> Option<String> {
        if !self.on_stand_in() {
            return None;
        }
        let chosen = if self.cfg.device_name.is_empty() {
            "the chosen output"
        } else {
            &self.cfg.device_name
        };
        Some(format!(
            "{chosen} is not connected — using {} until it is",
            self.device_label
        ))
    }

    /// Tear down the current stream and open another endpoint.
    ///
    /// The analysis engine is discarded rather than reused: a new endpoint can
    /// have a different sample rate and channel layout, which would make every
    /// buffer and every bin mapping wrong.
    pub fn switch_device(&mut self, device: &crate::audio::device::AudioDevice) -> Result<()> {
        // Setup can confirm the already-open input. On macOS, reopening it
        // can block the UI thread during Core Audio teardown. Compare against
        // the actual stream because Windows may be using a stand-in.
        if self.device_id.as_deref() != Some(device.id.as_str()) || !self._capture.is_running() {
            self.open(device)?;
        }
        self.cfg.device = device.id.clone();
        self.cfg.device_name = device.display_name();
        let (id, name) = (device.id.clone(), device.display_name());
        self.remember(|c| {
            c.device = id;
            c.device_name = name;
        });
        Ok(())
    }

    /// Open `device` in place of whatever is open now, without making it the
    /// choice.
    fn open(&mut self, device: &crate::audio::device::AudioDevice) -> Result<()> {
        log::info!("switching to {}", device.display_name());
        let (tx, rx) = crossbeam_channel::bounded(256);
        let handle = crate::audio::capture::start(device, tx.clone())?;

        // Replacing the handle drops the old one, which joins its thread.
        self._capture = handle;
        // Both ends of the new channel. Replacing only the receiver left the
        // reconnect probe holding the old sender, whose receiver had just been
        // dropped: after switching devices, the next reconnect started capture
        // into a channel nothing read, and the app stayed silent.
        self.rx = rx;
        self.tx = tx;
        self.engine = None;
        self.pending.clear();
        self.error = None;
        self.status = Status::Starting;
        self.last_anomaly_frame = 0;
        self.capture_health = None;
        self.device_lost_at = None;
        self.device_label = device.display_name();
        self.device_id = Some(device.id.clone());
        Ok(())
    }

    /// Add a frequency range to the ignore list and apply it immediately.
    pub fn mute_band(&mut self, low_hz: f32, high_hz: f32) {
        let band = crate::config::IgnoreBand {
            low_hz: low_hz.min(high_hz),
            high_hz: low_hz.max(high_hz),
        };
        log::info!("muting {:.0}–{:.0} Hz", band.low_hz, band.high_hz);
        self.cfg.ignore_bands.push(band);
        if let Some(engine) = self.engine.as_mut() {
            engine.set_ignore_bands(&self.cfg.ignore_bands);
        }
        self.remember_bands();
    }

    pub fn clear_muted_bands(&mut self) {
        self.cfg.ignore_bands.clear();
        if let Some(engine) = self.engine.as_mut() {
            engine.set_ignore_bands(&[]);
        }
        self.remember_bands();
    }

    /// Write the muted bands to their own file beside the configuration.
    /// Reported the same way as a setting that would not save.
    fn remember_bands(&mut self) {
        let Some(path) = &self.config_path else {
            return;
        };
        let path = crate::muted_bands::path_beside(path);
        match crate::muted_bands::save(&path, &self.cfg.ignore_bands) {
            Ok(()) => self.settings_problem = None,
            Err(e) => {
                log::warn!("could not save the muted bands: {e:#}");
                self.settings_problem = Some(format!("muted bands not saved: {e:#}"));
            }
        }
    }

    pub fn device_label(&self) -> &str {
        &self.device_label
    }

    pub fn engine(&self) -> Option<&AnalysisEngine> {
        self.engine.as_ref()
    }

    pub fn format(&self) -> Option<&StreamFormat> {
        self.engine.as_ref().map(|e| e.format())
    }

    pub fn events(&self) -> &[EventRecord] {
        &self.events
    }

    pub fn journal_timeline_markers(&self) -> &VecDeque<JournalTimelineMarker> {
        &self.journal_timeline_markers
    }

    pub fn journal_timeline_spans(&self) -> &VecDeque<JournalTimelineSpan> {
        &self.journal_timeline_spans
    }

    pub fn status(&self) -> Status {
        self.status
    }

    pub fn error(&self) -> Option<&str> {
        self.error.as_deref()
    }

    pub fn game_state(&self) -> GameState {
        self.journal
            .as_ref()
            .map(|j| j.state().clone())
            .unwrap_or_default()
    }

    fn correlate_journal(
        &self,
        audio_start: chrono::DateTime<chrono::Utc>,
        audio_end: chrono::DateTime<chrono::Utc>,
    ) -> Option<JournalCorrelation> {
        self.journal.as_ref().map(|journal| {
            journal.correlate(
                audio_start,
                audio_end,
                self.cfg.journal_audio_offset_seconds,
                self.cfg.journal_correlation_window_seconds,
            )
        })
    }

    pub fn captures_written(&self) -> u64 {
        self.writer.captures_written()
    }

    pub fn capture_health(&self) -> Option<CaptureHealth> {
        self.capture_health
    }

    /// How much disk the recordings and exports are using.
    ///
    /// Scanning a directory is far too slow to do every frame, so the answer is
    /// cached and refreshed at most every few seconds. `force` is for after a
    /// deliberate clean-up, when the stale number would be the wrong answer at
    /// exactly the moment someone is looking at it.
    pub fn disk_usage(&mut self, force: bool) -> DiskUsage {
        const REFRESH: Duration = Duration::from_secs(5);
        if force || self.disk_usage_at.is_none_or(|t| t.elapsed() >= REFRESH) {
            let exports = self
                .cfg
                .export_dir
                .clone()
                .map(std::path::PathBuf::from)
                .unwrap_or_else(|| self.writer.dir().with_file_name("exports"));
            self.disk_usage = DiskUsage {
                capture_bytes: self.writer.bytes_on_disk(),
                capture_budget: self.writer.budget_bytes(),
                export_bytes: crate::retention::extension_bytes(&exports, "png"),
                export_budget: self.cfg.export_budget_mb.saturating_mul(1_048_576),
                records: crate::retention::record_count(self.writer.dir()),
            };
            self.disk_usage_at = Some(Instant::now());
        }
        self.disk_usage
    }

    /// Delete every recording on disk, keeping every record.
    ///
    /// The budgets are enforced automatically after each capture, so this is not
    /// "apply them now" — that would have nothing to do. It is the blunt one:
    /// reclaim the whole folder in a single step.
    pub fn erase_recordings(&mut self) -> u64 {
        let freed = crate::retention::erase_all(self.writer.dir());
        self.disk_usage(true);
        freed
    }

    /// Start with no device, waiting for one to appear.
    ///
    /// A window that opens and explains itself beats a console message nobody
    /// sees: the usual way to hit this is launching before the headphones are
    /// plugged in, and the fix is to plug them in — which this notices, so the
    /// application never has to be restarted for it.
    pub fn waiting_for_device(
        cfg: Config,
        tx: Sender<CaptureMessage>,
        rx: Receiver<CaptureMessage>,
        capture_dir: PathBuf,
        label: String,
        why: String,
    ) -> Self {
        let mut app = Self::new(cfg, label, CaptureHandle::idle(), tx, rx, capture_dir);
        app.reconnect = true;
        app.status = Status::DeviceLost;
        app.error = Some(why);
        app
    }

    /// Keep long analysis off the calling thread. For the windowed app, whose
    /// interface runs on the thread that pumps; see `AnalysisEngine::update_fold`.
    pub fn analyse_in_background(&mut self) {
        self.background_analysis = true;
        if let Some(engine) = self.engine.as_mut() {
            engine.set_fold_in_background(true);
        }
    }

    fn new_engine(&self, format: StreamFormat) -> AnalysisEngine {
        let mut engine = AnalysisEngine::new(self.cfg.clone(), format);
        engine.set_fold_in_background(self.background_analysis);
        engine
    }

    /// Watch for a device if `current` is ever lost — and, when `current` is
    /// only standing in for a chosen device that was absent, for that one to
    /// appear. Live capture only.
    pub fn reconnect_on_device_loss(&mut self, current: &crate::audio::device::AudioDevice) {
        self.reconnect = true;
        self.device_id = Some(current.id.clone());
    }

    /// Whether the stream is on the default output only because the chosen
    /// output was not there when it opened — headphones still off when the app
    /// started, say.
    ///
    /// A chosen *program* never gets a stand-in (see `device::select`), so this
    /// is about output devices alone.
    fn on_stand_in(&self) -> bool {
        let chosen = &self.cfg.device;
        !chosen.is_empty()
            && crate::audio::device::program_of(chosen).is_none()
            && self.device_id.as_ref().is_some_and(|open| open != chosen)
    }

    /// Attach to an output device if one has appeared.
    ///
    /// Covers both ways of having no audio — none present at startup, and one
    /// unplugged mid-session — because to everything downstream they are the
    /// same state, and both are fixed by the same act of plugging something in.
    ///
    /// Also returns to the chosen output once it appears, when the stream had
    /// to start on a stand-in. The choice was saved; honouring it only while the
    /// device happened to be present at launch would make it look forgotten.
    fn probe_for_device(&mut self) {
        /// Cheap, but not free: enumeration crosses into the audio subsystem.
        const PROBE: Duration = Duration::from_secs(2);
        /// Something is already playing through the stand-in, so there is less
        /// hurry — and this may run for a whole session.
        const STAND_IN_PROBE: Duration = Duration::from_secs(5);

        if !self.reconnect {
            return;
        }
        let interval = if self.status == Status::DeviceLost {
            PROBE
        } else if self.on_stand_in() {
            STAND_IN_PROBE
        } else {
            return;
        };
        if self
            .last_device_probe
            .is_some_and(|t| t.elapsed() < interval)
        {
            return;
        }
        self.last_device_probe = Some(Instant::now());

        let Ok(devices) = crate::audio::device::enumerate() else {
            return;
        };

        if self.status != Status::DeviceLost {
            let Some(chosen) = devices
                .iter()
                .find(|d| d.id == self.cfg.device && d.kind.is_loopback())
            else {
                return;
            };
            log::info!("{} is back; moving to it", chosen.display_name());
            // `open`, not attaching on the shared channel: the stand-in's stream
            // is still running, and its closing `Stopped` must not land on the
            // new one and read as the new device being lost.
            if let Err(e) = self.open(chosen) {
                log::debug!("chosen device present but not ready: {e}");
            }
            return;
        }
        // `resolve`, not `select`: a chosen program is found by its process even
        // while it has no output to play to, so it is attached as soon as it
        // runs rather than once a headset happens to connect.
        let Some(device) = crate::audio::device::resolve(&devices, &self.cfg.device) else {
            return;
        };
        let device = &device;
        match crate::audio::capture::start(device, self.tx.clone()) {
            Ok(handle) => {
                log::info!("attached to {}", device.display_name());
                self.device_label = device.display_name();
                self.device_id = Some(device.id.clone());
                self._capture = handle;
                self.error = None;
                self.status = Status::Starting;
                self.capture_health = None;
                // Keep the engine provisionally. The Format message either
                // confirms that its buffers are still valid and inserts the
                // disconnected interval, or replaces it if the shape changed.
            }
            // Logged once per probe rather than surfaced: the device is there
            // but not yet usable, which resolves itself in a second or two.
            Err(e) => log::debug!("device present but not ready: {e}"),
        }
    }

    /// Drain everything capture has produced. Returns the number of new
    /// detections.
    pub fn pump(&mut self) -> usize {
        let mut new_detections = 0;
        // Bounded, not `loop {}`. A producer faster than the consumer — an
        // offline file replayed at full speed, or a device catching up after a
        // stall — refills the channel quicker than it drains, so an unbounded
        // drain never sees `Empty` and never returns. Observed: a looped file
        // analysis that should have stopped after 25 s ran past ten minutes.
        const MAX_MESSAGES_PER_PUMP: usize = 512;
        for _ in 0..MAX_MESSAGES_PER_PUMP {
            match self.rx.try_recv() {
                Ok(CaptureMessage::Format(format)) => {
                    log::info!("stream format: {}", format.describe());
                    let bytes = self.cfg.pcm_ring_bytes(format.sample_rate, format.channels);
                    log::info!(
                        "pcm ring: {:.0} s, {:.1} MB; direction finding uses {} of {} channels",
                        self.cfg.pcm_ring_seconds,
                        bytes as f64 / 1_048_576.0,
                        format.directional_channels(),
                        format.channels
                    );
                    if format.directional_channels() < 2 {
                        log::warn!("this device gives no usable directional bearing");
                    }
                    const MAX_CONTINUOUS_RECONNECT: Duration = Duration::from_secs(30);
                    let outage = self.device_lost_at.take().map(|lost| lost.elapsed());
                    let same_format = self.last_format.as_ref() == Some(&format);
                    if same_format
                        && self.engine.is_some()
                        && let Some(duration) = outage
                        && duration <= MAX_CONTINUOUS_RECONNECT
                    {
                        let frames = format.seconds_to_frames(duration.as_secs_f32());
                        if frames > 0 {
                            self.engine.as_mut().unwrap().push_gap(frames);
                        }
                        log::info!(
                            "resumed the existing analysis after a {:.1} s device gap",
                            duration.as_secs_f32()
                        );
                        self.update_status();
                    } else {
                        if let Some(duration) = outage {
                            log::info!(
                                "restarting analysis after a {:.1} s outage or format change",
                                duration.as_secs_f32()
                            );
                        }
                        self.last_format = Some(format.clone());
                        self.engine = Some(self.new_engine(format));
                        self.journal_timeline_markers.clear();
                        self.journal_timeline_spans.clear();
                        self.status = Status::Warming;
                    }
                }
                Ok(CaptureMessage::Audio(samples)) if self.paused => {
                    // Drop it. The stream stays open; only analysis is idle.
                    let _ = samples;
                }
                Ok(CaptureMessage::Audio(samples)) => {
                    if let Some(engine) = self.engine.as_mut() {
                        for d in engine.push_interleaved(&samples) {
                            self.queue(d);
                            new_detections += 1;
                        }
                    }
                }
                Ok(CaptureMessage::Gap { frames, idle }) => {
                    if let Some(engine) = self.engine.as_mut() {
                        engine.push_gap(frames);
                    }
                    if !idle {
                        log::debug!("filled a {frames}-frame device gap");
                    }
                }
                Ok(CaptureMessage::Health(health)) => self.capture_health = Some(health),
                Ok(CaptureMessage::Error(e)) => {
                    log::error!("capture error: {e}");
                    self.error = Some(e);
                    self.status = Status::DeviceLost;
                    self.device_lost_at.get_or_insert_with(Instant::now);
                }
                Ok(CaptureMessage::Stopped) => {
                    if self.error.is_none() {
                        self.status = Status::DeviceLost;
                    }
                    self.device_lost_at.get_or_insert_with(Instant::now);
                }
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    self.status = Status::DeviceLost;
                    self.device_lost_at.get_or_insert_with(Instant::now);
                    break;
                }
            }
        }

        // Anchor journal UTC after draining audio, when the waterfall clock is
        // closest to the samples currently represented on screen.
        if self.last_journal_poll.elapsed() >= Duration::from_secs(1) {
            self.poll_journal_timeline();
            self.last_journal_poll = Instant::now();
        }

        self.flush_pending();
        self.check_detectors();
        self.update_status();
        self.probe_for_device();
        new_detections
    }

    fn poll_journal_timeline(&mut self) {
        let Some(journal) = self.journal.as_mut() else {
            return;
        };
        journal.poll();
        let fresh = journal.take_fresh_events();
        let Some(engine) = self.engine.as_ref() else {
            return;
        };
        let timeline_now = engine.timeline_seconds();
        let utc_now = chrono::Utc::now();
        for event in fresh {
            let Some(stamp) = event
                .timestamp_utc
                .as_deref()
                .and_then(|stamp| chrono::DateTime::parse_from_rfc3339(stamp).ok())
                .map(|stamp| stamp.with_timezone(&chrono::Utc))
            else {
                continue;
            };
            if let Some(kind) = event.timeline_marker_kind() {
                self.journal_timeline_markers
                    .push_back(JournalTimelineMarker {
                        timeline_seconds: journal_timestamp_to_timeline(
                            timeline_now,
                            utc_now,
                            stamp,
                            self.cfg.journal_audio_offset_seconds,
                        ),
                        kind,
                    });
            }
            if let Some(mut observation) = self.jump_timing_tracker.consume(&event) {
                let start = chrono::DateTime::parse_from_rfc3339(&observation.start_timestamp_utc)
                    .ok()
                    .map(|value| value.with_timezone(&chrono::Utc));
                let end = chrono::DateTime::parse_from_rfc3339(&observation.end_timestamp_utc)
                    .ok()
                    .map(|value| value.with_timezone(&chrono::Utc));
                if let (Some(start), Some(end)) = (start, end) {
                    let analysis_start = journal_timestamp_to_timeline(
                        timeline_now,
                        utc_now,
                        start,
                        self.cfg.journal_audio_offset_seconds,
                    );
                    let analysis_end = journal_timestamp_to_timeline(
                        timeline_now,
                        utc_now,
                        end,
                        self.cfg.journal_audio_offset_seconds,
                    );
                    observation.audio_route_offset_seconds =
                        Some(self.cfg.journal_audio_offset_seconds);
                    observation.analysis_start_seconds = Some(analysis_start);
                    observation.analysis_end_seconds = Some(analysis_end);
                    let timing_outlier = self
                        .jump_timing_store
                        .as_ref()
                        .is_some_and(|store| store.is_outlier(observation.duration_seconds));
                    self.journal_timeline_spans.push_back(JournalTimelineSpan {
                        start_seconds: analysis_start,
                        end_seconds: analysis_end,
                        duration_seconds: observation.duration_seconds,
                        timing_outlier,
                        milestones: observation.milestones.clone(),
                    });
                    if let Some(store) = self.jump_timing_store.as_mut()
                        && let Err(error) = store.append(&observation)
                    {
                        log::warn!("could not append hyperspace timing observation: {error:#}");
                    }
                }
            }
        }
        const MAX_MARKERS: usize = 512;
        while self.journal_timeline_markers.len() > MAX_MARKERS {
            self.journal_timeline_markers.pop_front();
        }
        while self.journal_timeline_spans.len() > MAX_MARKERS / 2 {
            self.journal_timeline_spans.pop_front();
        }
    }

    /// Queue a detection, waiting for its post-roll before writing anything.
    fn queue(&mut self, detection: Detection) {
        let Some(engine) = self.engine.as_ref() else {
            return;
        };
        let format = engine.format();
        let game = self.game_state();
        let observed_utc = chrono::Utc::now();
        let timestamp = observed_utc.to_rfc3339();
        let timeline_now = engine.timeline_seconds();
        let audio_start = observed_utc
            - chrono::Duration::milliseconds(
                ((timeline_now - detection.event.start_seconds).max(0.0) * 1000.0) as i64,
            );
        let audio_end = audio_start
            + chrono::Duration::milliseconds((detection.event.duration_seconds * 1000.0) as i64);
        let pre_roll = format.seconds_to_frames(self.cfg.capture_pre_roll_seconds) as u64;
        let post_roll = format.seconds_to_frames(self.cfg.capture_post_roll_seconds) as u64;
        let start_sample = detection.start_sample.saturating_sub(pre_roll);
        let end_sample = detection.end_sample + post_roll;

        self.last_anomaly_frame = engine.ring().total_frames();

        let decision = self.writer.evaluate(detection.event.score, Instant::now());
        if !decision.accepted() {
            log::info!(
                "detection at {:.0} Hz scored {:.2}; not captured ({decision:?})",
                detection.event.peak_hz,
                detection.event.score
            );
            self.events.push(EventRecord {
                detection,
                star_system: game.star_system,
                star_pos: game.star_pos,
                timestamp,
                captured_to: None,
                decision,
            });
            return;
        }

        self.pending.push(PendingCapture {
            ready_at: end_sample,
            start_sample,
            end_sample,
            game,
            audio_start_utc: audio_start,
            audio_end_utc: audio_end,
            timestamp,
            detection,
        });
    }

    /// Write any queued capture whose post-roll has now arrived.
    fn flush_pending(&mut self) {
        let Some(engine) = self.engine.as_ref() else {
            return;
        };
        let available = engine.ring().total_frames();
        let ready: Vec<usize> = self
            .pending
            .iter()
            .enumerate()
            .filter(|(_, p)| available >= p.ready_at)
            .map(|(i, _)| i)
            .collect();

        for index in ready.into_iter().rev() {
            let p = self.pending.remove(index);
            match self.write_capture(&p) {
                Ok(path) => self.events.push(EventRecord {
                    detection: p.detection,
                    star_system: p.game.star_system,
                    star_pos: p.game.star_pos,
                    timestamp: p.timestamp,
                    captured_to: Some(path),
                    decision: TriggerDecision::Accept,
                }),
                Err(e) => {
                    log::error!("could not write capture: {e:#}");
                    self.events.push(EventRecord {
                        detection: p.detection,
                        star_system: p.game.star_system,
                        star_pos: p.game.star_pos,
                        timestamp: p.timestamp,
                        captured_to: None,
                        decision: TriggerDecision::Accept,
                    });
                }
            }
        }
    }

    fn write_capture(&mut self, p: &PendingCapture) -> Result<PathBuf> {
        let engine = self
            .engine
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("no stream"))?;
        let ring = engine.ring();

        // The pre-roll may already have been evicted if the ring is short
        // relative to the configured roll; take what is actually there.
        let start = p.start_sample.max(ring.oldest_frame());
        let end = p.end_sample.min(ring.total_frames());
        if end <= start {
            anyhow::bail!("the requested span is no longer resident in the ring");
        }
        if start > p.start_sample {
            log::warn!(
                "pre-roll truncated by {:.1} s: the ring is shorter than the requested roll",
                (start - p.start_sample) as f64 / engine.format().sample_rate as f64
            );
        }

        let mut samples = Vec::new();
        ring.copy_range(start, (end - start) as usize, &mut samples)?;

        // The ring is mono unless direction finding is on, so the WAV header
        // must describe the ring, not the endpoint.
        let format = engine.ring_format();
        let period = engine.periodicity();
        let device = self.device_label.clone();
        let journal_correlation = self.correlate_journal(p.audio_start_utc, p.audio_end_utc);
        self.writer.write(
            crate::capture_writer::CaptureRequest {
                detection: &p.detection,
                samples: &samples,
                format: &format,
                device: &device,
                game: &p.game,
                journal_correlation: journal_correlation.as_ref(),
                period: period.as_ref(),
                timestamp: &p.timestamp,
            },
            Instant::now(),
        )
    }

    fn update_status(&mut self) {
        if matches!(self.status, Status::DeviceLost) {
            return;
        }
        let Some(engine) = self.engine.as_ref() else {
            self.status = Status::Starting;
            return;
        };
        let recent = engine
            .ring()
            .total_frames()
            .saturating_sub(self.last_anomaly_frame);
        let recent_seconds = engine.format().frames_to_seconds(recent);

        self.status = if !self.detector_warm() {
            Status::Warming
        } else if self.last_anomaly_frame > 0 && recent_seconds < 10.0 {
            Status::Anomaly
        } else if self.silent() {
            Status::NoSignal
        } else {
            Status::Capturing
        };
    }

    fn detector_warm(&self) -> bool {
        self.warmup_progress() >= 1.0
    }

    /// How far the background model has settled, 0..1.
    pub fn warmup_progress(&self) -> f32 {
        self.engine
            .as_ref()
            .map(|e| e.warmup_progress())
            .unwrap_or(0.0)
    }

    fn silent(&self) -> bool {
        self.engine.as_ref().map(|e| e.is_silent()).unwrap_or(true)
    }

    /// Build a fresh snapshot for display. Call at `analysis_update_hz`.
    pub fn snapshot(&mut self) -> Option<AnalysisSnapshot> {
        self.engine.as_mut().map(|e| e.snapshot())
    }
}

#[cfg(test)]
mod tests {

    use super::*;
    use crate::audio::SampleFormat;
    use crate::audio::capture::start_synthetic;
    use crate::audio::device::{AudioDevice, DeviceKind};
    use crate::audio::format::MASK_7_1;
    use crate::audio::synthetic::{SyntheticSource, TestSignal};
    use crate::config::IgnoreBand;

    #[test]
    fn journal_marker_mapping_applies_age_and_route_offset() {
        let now = chrono::DateTime::parse_from_rfc3339("2026-08-27T12:00:20Z")
            .unwrap()
            .with_timezone(&chrono::Utc);
        let journal = chrono::DateTime::parse_from_rfc3339("2026-08-27T12:00:15Z")
            .unwrap()
            .with_timezone(&chrono::Utc);

        assert_eq!(
            journal_timestamp_to_timeline(100.0, now, journal, 0.0),
            95.0
        );
        // journal = audio + route offset, so a positive offset places the
        // corresponding audio earlier on the analysis timeline.
        assert_eq!(
            journal_timestamp_to_timeline(100.0, now, journal, 2.0),
            93.0
        );
    }

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "ed-compass-app-{tag}-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    fn config() -> Config {
        let mut c = Config::default();
        c.fft_size = 1024;
        c.hop = 512;
        c.pcm_ring_seconds = 4.0;
        c.waterfall_seconds = 20.0;
        c.longterm_fps = 2.0;
        c.longterm_bands = 32;
        c.background_time_constant_seconds = 1.0;
        c.background_max_freeze_seconds = 300.0;
        c.min_event_seconds = 0.3;
        c.capture_pre_roll_seconds = 0.5;
        c.capture_post_roll_seconds = 0.5;
        c.capture_cooldown_seconds = 0.0;
        c.journal_enabled = false;
        c
    }

    #[test]
    fn starts_without_a_device_and_says_why() {
        let dir = std::env::temp_dir().join(format!("ed-compass-nodev-{}", std::process::id()));
        let (tx, rx) = crossbeam_channel::unbounded();
        let mut app = App::waiting_for_device(
            config(),
            tx,
            rx,
            dir,
            "no output device".into(),
            "no audio output device — plug in headphones or speakers".into(),
        );

        // The point of the exercise: it exists, rather than having refused to
        // start, and it carries the reason where the window can show it.
        assert_eq!(app.status(), Status::DeviceLost);
        assert!(
            app.error().is_some_and(|e| e.contains("no audio output")),
            "the reason reaches the interface"
        );

        // And it keeps running. Pumping with nothing attached must not panic or
        // wedge; this is the state it sits in until something is plugged in.
        for _ in 0..3 {
            assert_eq!(app.pump(), 0);
        }
        assert_eq!(app.status(), Status::DeviceLost);
    }

    #[test]
    fn settings_apply_atomically_and_last_view_round_trips() {
        let dir = temp_dir("settings");
        std::fs::create_dir_all(&dir).unwrap();
        let config_path = dir.join("config.toml");
        let (tx, rx) = crossbeam_channel::unbounded();
        let mut app = App::waiting_for_device(
            config(),
            tx,
            rx,
            dir.clone(),
            "no audio device".into(),
            "test".into(),
        );
        app.set_config_path(config_path.clone());

        Config::remember(&config_path, |cfg| cfg.device = "on disk".into()).unwrap();
        app.apply_user_settings(UserSettings {
            appearance: "dark".into(),
            journal_enabled: false,
            journal_path: "/tmp/journals".into(),
            journal_audio_offset_seconds: 1.25,
            show_journal_timing_overlay: false,
            spectrogram_show_excess: true,
            spectrogram_palette: "viridis".into(),
            detect_keying: false,
            detect_structure: true,
            direction_finding: false,
        })
        .unwrap();
        app.persist_last_view(15.0, 500.0, 4_000.0, "linear", "group:left")
            .unwrap();

        let loaded = Config::load_or_create(&config_path).unwrap();
        assert_eq!(
            loaded.device, "on disk",
            "desktop saves preserve unrelated edits"
        );
        assert_eq!(loaded.appearance, "dark");
        assert!(!loaded.show_journal_timing_overlay);
        assert!(loaded.spectrogram_show_excess);
        assert_eq!(loaded.spectrogram_palette, "viridis");
        assert_eq!(loaded.journal_audio_offset_seconds, 1.25);
        assert_eq!(loaded.last_view_time_seconds, 15.0);
        assert_eq!(loaded.last_view_frequency_axis, "linear");
        assert_eq!(loaded.last_view_channel, "group:left");

        let before = app.config().clone();
        assert!(
            app.persist_last_view(15.0, 500.0, 4_000.0, "invalid", "combined")
                .is_err()
        );
        assert_eq!(
            app.config(),
            &before,
            "failed validation must not mutate state"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_file_source_never_reaches_for_a_device() {
        // Probing exists for live capture. A file or synthetic source has no
        // device to lose, and attaching one underneath it would replace the very
        // thing being analysed.
        let dir = std::env::temp_dir().join(format!("ed-compass-nodev2-{}", std::process::id()));
        let app = app_with(TestSignal::Silence, dir);
        assert!(
            !app.reconnect,
            "synthetic and file sources do not reconnect"
        );
    }

    fn app_with(signal: TestSignal, dir: PathBuf) -> App {
        let cfg = config();
        let format = StreamFormat::new(8_000, 8, MASK_7_1, SampleFormat::F32);
        let (tx, rx) = crossbeam_channel::unbounded();
        let capture = start_synthetic(SyntheticSource::new(signal, format, -45.0), tx.clone());
        App::new(cfg, "synthetic".into(), capture, tx, rx, dir)
    }

    #[test]
    fn confirming_the_running_device_does_not_restart_capture() {
        let dir = temp_dir("same-device");
        let mut app = app_with(TestSignal::Silence, dir.clone());
        let device = crate::audio::device::AudioDevice {
            id: "already-open".into(),
            name: "ED Compass Audio".into(),
            kind: crate::audio::device::DeviceKind::Capture,
            is_default: false,
        };

        app.reconnect_on_device_loss(&device);
        app.switch_device(&device)
            .expect("the existing stream should be retained without opening Core Audio");
        assert!(app._capture.is_running());
        assert_eq!(app.device_label(), "synthetic");
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Pump until a condition holds or the deadline passes.
    ///
    /// Deadlines are deliberately generous. These drive a real capture thread,
    /// so on a loaded machine a tight bound fails for lack of CPU rather than
    /// for anything wrong with the code — which is a flaky test, not a useful
    /// one.
    fn pump_until(app: &mut App, seconds: f32, mut done: impl FnMut(&App) -> bool) -> bool {
        let deadline = Instant::now() + std::time::Duration::from_secs_f32(seconds);
        while Instant::now() < deadline {
            app.pump();
            if done(app) {
                return true;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        false
    }

    #[test]
    fn the_format_message_starts_the_engine() {
        let dir = temp_dir("format");
        let mut app = app_with(TestSignal::Silence, dir.clone());
        assert_eq!(app.status(), Status::Starting);
        assert!(pump_until(&mut app, 15.0, |a| a.format().is_some()));

        let f = app.format().unwrap();
        assert_eq!(f.channels, 8);
        assert_eq!(f.layout_name(), "7.1");
        assert_ne!(app.status(), Status::Starting);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn pump_handles_an_overnight_gap_without_wedging() {
        let dir = temp_dir("overnight-gap");
        let (tx, rx) = crossbeam_channel::unbounded();
        let mut app = App::new(
            config(),
            "test".into(),
            CaptureHandle::idle(),
            tx.clone(),
            rx,
            dir.clone(),
        );
        let format = StreamFormat::new(8_000, 8, MASK_7_1, SampleFormat::F32);
        tx.send(CaptureMessage::Format(format.clone())).unwrap();
        tx.send(CaptureMessage::Gap {
            frames: format.sample_rate as usize * 12 * 60 * 60,
            idle: false,
        })
        .unwrap();

        let started = Instant::now();
        assert_eq!(app.pump(), 0);
        assert!(started.elapsed() < Duration::from_secs(15));
        let snapshot = app.snapshot().unwrap();
        assert!((snapshot.timeline_seconds - 12.0 * 60.0 * 60.0).abs() < 0.001);
        assert_eq!(snapshot.gap_count, 1);
        assert!(app.error().is_none());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn silence_reports_no_signal_and_writes_nothing() {
        let dir = temp_dir("silent");
        let mut app = app_with(TestSignal::Silence, dir.clone());
        pump_until(&mut app, 15.0, |a| a.status() == Status::NoSignal);

        assert_eq!(app.status(), Status::NoSignal);
        assert!(app.events().is_empty());
        assert_eq!(app.captures_written(), 0);
        assert!(!dir.exists(), "nothing should have touched the disk");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_snapshot_is_available_once_audio_flows() {
        let dir = temp_dir("snapshot");
        let mut app = app_with(TestSignal::Noise, dir.clone());
        assert!(pump_until(&mut app, 15.0, |a| a.format().is_some()));

        let snap = app.snapshot().unwrap();
        assert_eq!(snap.format.channels, 8);
        assert!(snap.timeline_seconds > 0.0);
        assert_eq!(snap.spectrum_db.len(), 513);
        assert!(!snap.is_silent);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_capture_error_is_surfaced_rather_than_swallowed() {
        let dir = temp_dir("error");
        let cfg = config();
        let (tx, rx) = crossbeam_channel::unbounded();
        let format = StreamFormat::new(8_000, 2, 0, SampleFormat::F32);
        let capture = start_synthetic(
            SyntheticSource::new(TestSignal::Silence, format, 0.0),
            tx.clone(),
        );
        let mut app = App::new(cfg, "dev".into(), capture, tx.clone(), rx, dir.clone());

        // Let the stream establish itself first. Sending the error immediately
        // raced the capture thread's own `Format` message, and a format means
        // the device is working — so the rebuild cleared the very error this
        // test was asserting, roughly half the time.
        assert!(
            pump_until(&mut app, 15.0, |a| a.format().is_some()),
            "the stream never started"
        );

        tx.send(CaptureMessage::Error("the endpoint went away".into()))
            .unwrap();
        assert!(
            pump_until(&mut app, 15.0, |a| a.error().is_some()),
            "the error never arrived; a bare status assertion after a silent \
             timeout reports the wrong cause"
        );

        assert_eq!(app.status(), Status::DeviceLost);
        assert_eq!(app.error(), Some("the endpoint went away"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_short_same_format_reconnect_preserves_history_and_marks_the_gap() {
        let dir = temp_dir("reconnect");
        let mut app = app_with(TestSignal::Noise, dir.clone());
        assert!(pump_until(&mut app, 15.0, |a| a.format().is_some()));
        let format = app.format().unwrap().clone();
        let before = app.snapshot().unwrap().timeline_seconds;

        app.device_lost_at = Some(Instant::now() - Duration::from_secs(2));
        app.tx
            .send(CaptureMessage::Error("test disconnect".into()))
            .unwrap();
        app.tx.send(CaptureMessage::Format(format)).unwrap();
        app.pump();

        let after = app.snapshot().unwrap();
        assert!(after.timeline_seconds >= before + 1.9);
        assert!(after.gap_count >= 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn status_recovers_from_warming_to_a_steady_state() {
        let dir = temp_dir("warming");
        let mut app = app_with(TestSignal::Noise, dir.clone());
        assert!(pump_until(&mut app, 15.0, |a| a.status() == Status::Warming));
        assert!(
            pump_until(&mut app, 25.0, |a| a.status() == Status::Capturing),
            "should settle into steady capture, stuck at {:?}",
            app.status()
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    fn idle_app(cfg: Config, dir: &Path, label: &str) -> App {
        let (tx, rx) = crossbeam_channel::unbounded();
        App::new(
            cfg,
            label.into(),
            CaptureHandle::idle(),
            tx,
            rx,
            dir.join("captures"),
        )
    }

    fn output(id: &str, name: &str) -> AudioDevice {
        AudioDevice {
            id: id.into(),
            name: name.into(),
            kind: DeviceKind::RenderLoopback,
            is_default: true,
        }
    }

    /// The complaint this answers: every launch started from the defaults
    /// again, whatever had been switched on or off last time.
    #[test]
    fn choices_made_in_the_window_survive_a_restart() {
        let dir = temp_dir("remember");
        std::fs::create_dir_all(&dir).expect("dir");
        let path = dir.join("config.toml");
        let d = Config::default();
        let mut app = idle_app(
            Config::load_or_create(&path).expect("load"),
            &dir,
            "Speakers",
        );
        app.set_config_path(path.clone());

        app.set_direction_finding(!d.direction_finding);
        app.set_detectors(!d.detect_keying, !d.detect_structure);
        app.set_overlay_enabled(!d.overlay_enabled);
        app.set_show_excess(!d.spectrogram_show_excess);
        app.mute_band(1200.0, 900.0);
        assert_eq!(app.settings_problem(), None);

        let next = Config::load_or_create(&path).expect("next launch");
        assert_eq!(next.direction_finding, !d.direction_finding);
        assert_eq!(next.detect_keying, !d.detect_keying);
        assert_eq!(next.detect_structure, !d.detect_structure);
        assert_eq!(next.overlay_enabled, !d.overlay_enabled);
        assert_eq!(next.spectrogram_show_excess, !d.spectrogram_show_excess);
        // The bands have their own file, and config.toml does not carry them.
        let bands_path = crate::muted_bands::path_beside(&path);
        assert_eq!(
            crate::muted_bands::load(&bands_path),
            vec![IgnoreBand {
                low_hz: 900.0,
                high_hz: 1200.0
            }]
        );
        assert!(next.ignore_bands.is_empty());
        assert!(
            !std::fs::read_to_string(&path)
                .unwrap()
                .contains("ignore_bands")
        );

        app.clear_muted_bands();
        assert!(crate::muted_bands::load(&bands_path).is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_setting_that_cannot_be_saved_says_so_until_one_is() {
        let dir = temp_dir("unsaveable");
        std::fs::create_dir_all(&dir).expect("dir");
        let mut app = idle_app(config(), &dir, "Speakers");
        // A directory where the file should be: unreadable as a config.
        app.set_config_path(dir.clone());
        app.set_show_excess(true);
        assert!(
            app.settings_problem()
                .is_some_and(|p| p.starts_with("settings not saved")),
            "a lost setting must be visible, got {:?}",
            app.settings_problem()
        );

        app.set_config_path(dir.join("config.toml"));
        app.set_show_excess(false);
        assert_eq!(app.settings_problem(), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_stand_in_says_what_it_is_waiting_for() {
        let dir = temp_dir("stand-in");
        let mut cfg = config();
        cfg.device = "{headset}".into();
        cfg.device_name = "Headset (WH-1000XM4)".into();
        let mut app = idle_app(cfg, &dir, "Speakers");
        app.reconnect_on_device_loss(&output("{speakers}", "Speakers"));

        let note = app
            .stand_in_note()
            .expect("on the speakers in place of the headset");
        assert!(note.contains("Headset (WH-1000XM4)"), "{note}");
        assert!(note.contains("Speakers"), "{note}");
    }

    #[test]
    fn the_chosen_output_the_default_and_a_program_are_never_stand_ins() {
        let dir = temp_dir("not-stand-in");
        let speakers = output("{speakers}", "Speakers");
        for chosen in ["{speakers}", "", "program:EliteDangerous64.exe"] {
            let mut cfg = config();
            cfg.device = chosen.into();
            let mut app = idle_app(cfg, &dir, "Speakers");
            app.reconnect_on_device_loss(&speakers);
            assert_eq!(app.stand_in_note(), None, "chosen {chosen:?}");
        }
    }
}

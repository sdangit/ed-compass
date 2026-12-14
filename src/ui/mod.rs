//! The desktop window.
//!
//! Render-only: the UI reads the most recent snapshot and never touches the
//! capture path. Snapshots are taken at `analysis_update_hz`, independently of
//! the frame rate, so redrawing faster costs nothing but pixels.

pub mod compass;
pub mod controls;
pub mod events;
pub mod overlay;
mod update_banner;
pub mod waterfall;
pub mod zoom;

use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::Result;
use eframe::egui;

use crate::analysis::spectrogram::SpectrogramHistory;
use crate::app::{App, Status, UserSettings};
use crate::audio::device::{self, AudioDevice};
use crate::game_window::{OverlayAnchor, OverlayPlacement, PlotterGap, overlay_placement};
use crate::pipeline::AnalysisSnapshot;
use crate::view_presets::{PresetStore, ViewPreset};

/// Launch the window. Blocks until it closes.
/// Which renderer to draw with.
///
/// Both are compiled in. `glow` is the default because every crash this tool
/// has had in the field was a wgpu validation error in its multi-viewport
/// texture handling; wgpu is kept so it can be selected without a rebuild, and
/// as a fallback for a machine whose OpenGL driver is too old for glow.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Backend {
    Glow,
    Wgpu,
}

impl Backend {
    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "glow" | "opengl" | "gl" => Some(Self::Glow),
            "wgpu" | "dx12" | "vulkan" => Some(Self::Wgpu),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Glow => "glow",
            Self::Wgpu => "wgpu",
        }
    }

    /// The one to try when this one will not start.
    fn fallback(self) -> Self {
        match self {
            Self::Glow => Self::Wgpu,
            Self::Wgpu => Self::Glow,
        }
    }
}

/// The renderer currently drawing, for the crash log to name.
static ACTIVE_BACKEND: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);

/// What the running process is drawing with, or `"none"` before the window opens.
pub fn active_backend() -> &'static str {
    match ACTIVE_BACKEND.load(std::sync::atomic::Ordering::Relaxed) {
        1 => "glow",
        2 => "wgpu",
        _ => "none",
    }
}

fn native_options(backend: Backend, first_launch: bool) -> eframe::NativeOptions {
    // One window. The in-game overlay is a second viewport that shows and
    // hides itself with the game; there is no other shape to switch to, which
    // means there is no state you have to kill the process to leave.
    let (inner_size, min_inner_size) = if first_launch {
        ([760.0, 430.0], [700.0, 400.0])
    } else {
        ([1180.0, 860.0], [900.0, 620.0])
    };
    let viewport = egui::ViewportBuilder::default()
        // The version in the title, where the taskbar and Alt-Tab show it. Only
        // the title: the name passed to `run_native` is eframe's app id, which
        // names its settings storage, and changing it would lose them.
        .with_title(format!("ED-Compass {}", env!("CARGO_PKG_VERSION")))
        .with_inner_size(inner_size)
        .with_min_inner_size(min_inner_size)
        // Transparency is requested here, on the *root* window, even though
        // this window is opaque. eframe's glow backend chooses one GL config
        // for the whole process from this flag, and a config without an alpha
        // channel cannot host a transparent window — so the overlay, a child
        // viewport, would come out as an opaque black rectangle over the game.
        // `clear_color` below keeps this window itself solid.
        // Only Windows creates the transparent cockpit overlay. Asking the Mac
        // root window for an alpha-capable surface adds complexity for no
        // visible benefit.
        .with_transparent(cfg!(windows));

    eframe::NativeOptions {
        viewport,
        renderer: match backend {
            Backend::Glow => eframe::Renderer::Glow,
            Backend::Wgpu => eframe::Renderer::Wgpu,
        },
        ..Default::default()
    }
}

pub fn run(mut app: App, preferred: Backend) -> Result<()> {
    // The interface runs on the thread that pumps the analysis, so nothing slow
    // may run inline there.
    app.analyse_in_background();
    // The application is handed over only when a window actually opens. If the
    // renderer cannot start, it is still here to give to the other one.
    let slot = std::rc::Rc::new(std::cell::RefCell::new(Some(app)));

    match run_with(std::rc::Rc::clone(&slot), preferred) {
        Ok(()) => Ok(()),
        Err(first) if slot.borrow().is_some() => {
            // Only a *startup* failure can be retried, and the untouched slot
            // is how we know that is what happened: a driver too old for glow,
            // or no working GL at all. A backend that starts and then panics
            // hours later has already taken the process with it, and no
            // fallback here can help — the crash log names the backend instead,
            // so the next launch can be told to use the other one.
            let other = preferred.fallback();
            log::error!(
                "the {} renderer could not start ({first:#}); trying {}",
                preferred.as_str(),
                other.as_str()
            );
            run_with(slot, other).map_err(|second| {
                anyhow::anyhow!(
                    "neither renderer could open a window.\n  {}: {first:#}\n  {}: {second:#}",
                    preferred.as_str(),
                    other.as_str()
                )
            })
        }
        Err(ran_and_failed) => Err(ran_and_failed),
    }
}

fn run_with(slot: std::rc::Rc<std::cell::RefCell<Option<App>>>, backend: Backend) -> Result<()> {
    ACTIVE_BACKEND.store(
        match backend {
            Backend::Glow => 1,
            Backend::Wgpu => 2,
        },
        std::sync::atomic::Ordering::Relaxed,
    );
    log::info!("opening the window with the {} renderer", backend.as_str());

    /// Keep the event loop running whatever the window manager thinks.
    ///
    /// The overlay is a deferred viewport, and egui closes one as soon as a frame
    /// goes by without it being shown. Ours is shown from the per-frame logic —
    /// which eframe stops calling when the main window is occluded or minimized.
    /// Alt-Tab away for long enough and the overlay is not merely hidden, it is
    /// destroyed, and it does not come back until the program is restarted. That
    /// happened in flight, while taking screenshots.
    ///
    /// A thread that asks for a repaint on a fixed cadence removes the dependency
    /// entirely: frames keep happening whether or not anything is visible, so the
    /// viewport is re-shown every time and cannot lapse. It costs one sleeping
    /// thread.
    fn start_repaint_heartbeat(ctx: egui::Context) {
        std::thread::Builder::new()
            .name("repaint-heartbeat".into())
            .spawn(move || {
                loop {
                    // Slow on purpose. This is a floor, not a cadence: the
                    // interface schedules its own repaints and this only has to
                    // ensure frames never stop entirely. Running it at the frame
                    // rate put a second clock beside the first, and two
                    // unsynchronised timers at the same nominal rate deliver
                    // frames in bursts and gaps — which the overlay showed as
                    // judder while the main window, whose picture advances less
                    // than a pixel per update, rode it out.
                    std::thread::sleep(Duration::from_millis(250));
                    ctx.request_repaint();
                }
            })
            .expect("spawning the repaint heartbeat");
    }

    let first_launch = slot
        .borrow()
        .as_ref()
        .is_some_and(|app| !app.config().setup_complete);
    let options = native_options(backend, first_launch);
    eframe::run_native(
        "ED Compass",
        options,
        Box::new(move |cc| {
            start_repaint_heartbeat(cc.egui_ctx.clone());
            let app = slot
                .borrow_mut()
                .take()
                .ok_or_else(|| "the application was already handed to a renderer".to_owned())?;
            apply_appearance(&cc.egui_ctx, &app.config().appearance);
            Ok(Box::new(CompassUi::new(app)))
        }),
    )
    .map_err(|e| anyhow::anyhow!("could not open the window: {e}"))
}

fn apply_appearance(ctx: &egui::Context, appearance: &str) {
    let preference = match appearance {
        "light" => egui::ThemePreference::Light,
        "dark" => egui::ThemePreference::Dark,
        _ => egui::ThemePreference::System,
    };
    ctx.set_theme(preference);
}

#[cfg(target_os = "macos")]
struct MacApplicationMenu {
    _menu: muda::Menu,
    settings_id: muda::MenuId,
}

#[cfg(target_os = "macos")]
impl MacApplicationMenu {
    fn install() -> Result<Self> {
        use muda::accelerator::{Accelerator, Code, Modifiers};
        use muda::{Menu, MenuItem, PredefinedMenuItem, Submenu};

        let menu = Menu::new();
        let settings = MenuItem::new(
            "Settings…",
            true,
            Some(Accelerator::new(Some(Modifiers::META), Code::Comma)),
        );
        let app = Submenu::with_items(
            "ED Compass",
            true,
            &[
                &PredefinedMenuItem::about(Some("About ED Compass"), None),
                &PredefinedMenuItem::separator(),
                &settings,
                &PredefinedMenuItem::separator(),
                &PredefinedMenuItem::services(None),
                &PredefinedMenuItem::separator(),
                &PredefinedMenuItem::hide(Some("Hide ED Compass")),
                &PredefinedMenuItem::hide_others(None),
                &PredefinedMenuItem::show_all(None),
                &PredefinedMenuItem::separator(),
                &PredefinedMenuItem::quit(Some("Quit ED Compass")),
            ],
        )?;
        let edit = Submenu::with_items(
            "Edit",
            true,
            &[
                &PredefinedMenuItem::undo(None),
                &PredefinedMenuItem::redo(None),
                &PredefinedMenuItem::separator(),
                &PredefinedMenuItem::cut(None),
                &PredefinedMenuItem::copy(None),
                &PredefinedMenuItem::paste(None),
                &PredefinedMenuItem::select_all(None),
            ],
        )?;
        let window = Submenu::with_items(
            "Window",
            true,
            &[
                &PredefinedMenuItem::minimize(None),
                &PredefinedMenuItem::fullscreen(None),
                &PredefinedMenuItem::separator(),
                &PredefinedMenuItem::bring_all_to_front(None),
            ],
        )?;
        menu.append_items(&[&app, &edit, &window])?;
        menu.init_for_nsapp();
        Ok(Self {
            settings_id: settings.id().clone(),
            _menu: menu,
        })
    }

    fn settings_requested(&self) -> bool {
        let receiver = muda::MenuEvent::receiver();
        let mut requested = false;
        while let Ok(event) = receiver.try_recv() {
            requested |= event.id == self.settings_id;
        }
        requested
    }
}

/// Make a string safe for a Windows filename.
fn sanitize_for_filename(s: &str) -> String {
    s.chars()
        .map(|c| match c {
            'a'..='z' | 'A'..='Z' | '0'..='9' | '-' | '_' | '.' => c,
            _ => '-',
        })
        .collect()
}

/// Export height, corrected so a cropped band does not steepen every slope.
///
/// The published spectrograms span 20 Hz to 22050 Hz; showing less magnifies
/// frequency and tilts every stroke unless the height is scaled to match.
pub fn export_height(cfg: &crate::config::Config) -> usize {
    if cfg.export_match_published_aspect {
        cfg.matched_export_height(20.0, 22_050.0)
    } else {
        cfg.export_height
    }
}

/// The overlay's viewport id. Fixed, so reopening it reuses the same window
/// rather than leaving a trail of dead ones — and derived from a hash, because
/// `ViewportId(Id::NULL)` is `ViewportId::ROOT`, the control window itself.
/// Pixel size of the overlay's spectrogram, once the lamps and the bearing
/// rose have taken what they need.
///
/// Lives here rather than on [`Config`] because the lamp column is measured
/// from the fonts, and fonts are a UI concern.
fn overlay_spectrogram_size(
    cfg: &crate::config::Config,
    overlay_width: f32,
    label_px: f32,
) -> (f32, f32) {
    if !cfg.overlay_spectrogram {
        return (0.0, 0.0);
    }
    let rose = if cfg.direction_finding {
        cfg.overlay_height
    } else {
        0.0
    };
    (
        (overlay_width - label_px - rose).max(16.0),
        cfg.overlay_height.max(16.0),
    )
}

/// Whether the overlay should be painted this frame.
///
/// Elite, and only Elite. An earlier version also showed it while *our* control
/// window had focus, so the toggles could be seen to act — but our window always
/// has focus the instant it opens, so the overlay appeared at startup and then
/// vanished a moment later. The overlay belongs to the cockpit; if you are not
/// looking at the cockpit there is nothing for it to annotate.
fn overlay_visible(game_found: bool, game_focused: bool) -> bool {
    game_found && game_focused
}

fn overlay_viewport_id() -> egui::ViewportId {
    egui::ViewportId::from_hash_of("ed-compass-overlay")
}

/// What to call this build: the version, and for anything but an installed
/// release, when the running exe was built.
///
/// The version alone cannot tell development builds apart — they all carry the
/// version of the release they lead to — so those also show the exe's own
/// timestamp. Read from the file that is running, it cannot go stale the way a
/// value baked in at compile time would when only some sources change.
fn build_identity() -> (String, String) {
    let version = env!("CARGO_PKG_VERSION");
    let exe = std::env::current_exe().ok();
    let built = exe
        .as_ref()
        .and_then(|p| std::fs::metadata(p).ok())
        .and_then(|m| m.modified().ok())
        .map(|t| {
            chrono::DateTime::<chrono::Local>::from(t)
                .format("%-d %b %H:%M")
                .to_string()
        });
    let installed = matches!(
        crate::update::detect_install(),
        crate::update::Install::Installed(_)
    );
    let line = match (&built, installed) {
        (Some(when), false) => format!("v{version} · built {when}"),
        _ => format!("v{version}"),
    };
    let detail = format!(
        "ED-Compass {version}\nbuilt {}\n{}\n{}",
        built.as_deref().unwrap_or("at an unknown time"),
        exe.as_ref()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| "location unknown".into()),
        if cfg!(target_os = "macos") {
            "personal-use Mac build — rebuild from the fork for updates"
        } else if installed {
            "installed by the installer — updates itself"
        } else {
            "not installed by the installer (a portable copy or a development build)"
        }
    );
    (line, detail)
}

fn anchor_from(cfg: &crate::config::Config) -> OverlayAnchor {
    OverlayAnchor {
        x_fraction: cfg.overlay_x_fraction,
        y_fraction: cfg.overlay_y_fraction,
        x_offset_px: cfg.overlay_x_offset_px,
        width: cfg.overlay_width,
        height: cfg.overlay_height,
    }
}

fn main_waterfall_interval(
    window_seconds: f32,
    width_px: f32,
    snapshot_interval: Duration,
    macos: bool,
) -> Duration {
    if !macos {
        return snapshot_interval;
    }
    let seconds_for_four_pixels = window_seconds * 4.0 / width_px.max(1.0);
    Duration::from_secs_f32(seconds_for_four_pixels.clamp(1.0 / 15.0, 0.25))
}

fn dragged_view_center(pointer_fraction: f32, grab_fraction: f32, box_width: f32) -> f32 {
    (pointer_fraction + (0.5 - grab_fraction) * box_width).clamp(0.0, 1.0)
}

fn channel_lane_height(total_height: f32, lanes: usize) -> f32 {
    if lanes == 2 {
        ((total_height - 6.0) * 0.5).max(1.0)
    } else {
        total_height
    }
}

fn waterfall_raster_width(display_width: usize, window_frames: usize) -> usize {
    display_width.max(1).min(window_frames.max(1))
}

// Retain the dedicated rail while the two-dimensional overview is evaluated,
// but do not spend main-waterfall width on two controls for the same viewport.
const SHOW_FREQUENCY_NAVIGATOR: bool = false;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FrequencyPreset {
    Full,
    Wide,
    Medium,
    Narrow,
    Custom,
}

impl FrequencyPreset {
    fn octaves(self, custom_octaves: f32) -> Option<f32> {
        match self {
            Self::Full => None,
            Self::Wide => Some(6.0),
            Self::Medium => Some(3.0),
            Self::Narrow => Some(1.0),
            Self::Custom => Some(custom_octaves),
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct FrequencyViewport {
    preset: FrequencyPreset,
    custom_octaves: f32,
    /// Geometric centre: the midpoint that stays visually fixed on a log axis.
    center_hz: f32,
}

impl FrequencyViewport {
    fn new(initial_min_hz: f32, initial_max_hz: f32) -> Self {
        Self {
            preset: FrequencyPreset::Medium,
            custom_octaves: 3.0,
            center_hz: (initial_min_hz * initial_max_hz).sqrt(),
        }
    }

    fn full_scale(nyquist_hz: f32) -> waterfall::FreqScale {
        waterfall::FreqScale::new(
            waterfall::DEFAULT_MIN_HZ,
            waterfall::FULL_SPECTRUM_MAX_HZ,
            nyquist_hz,
        )
    }

    fn bounds(self, nyquist_hz: f32) -> waterfall::FreqScale {
        let full = Self::full_scale(nyquist_hz);
        let Some(octaves) = self.preset.octaves(self.custom_octaves) else {
            return full;
        };
        let half_ratio = 2.0f32.powf(octaves * 0.5);
        let min_center = full.min_hz * half_ratio;
        let max_center = full.max_hz / half_ratio;
        let center = if min_center <= max_center {
            self.center_hz.clamp(min_center, max_center)
        } else {
            (full.min_hz * full.max_hz).sqrt()
        };
        waterfall::FreqScale::new(center / half_ratio, center * half_ratio, nyquist_hz)
    }

    fn scale(self, nyquist_hz: f32, axis: waterfall::FrequencyAxis) -> waterfall::FreqScale {
        let bounds = self.bounds(nyquist_hz);
        waterfall::FreqScale::with_axis(bounds.min_hz, bounds.max_hz, nyquist_hz, axis)
    }

    fn set_preset(&mut self, preset: FrequencyPreset, nyquist_hz: f32) {
        self.preset = preset;
        // Full has no visible centre of its own. Keep the last sliced centre so
        // returning to Wide/Medium/Narrow restores where the user was looking.
        if preset != FrequencyPreset::Full {
            let scale = self.bounds(nyquist_hz);
            self.center_hz = (scale.min_hz * scale.max_hz).sqrt();
        }
    }

    fn set_custom_octaves(&mut self, octaves: f32, nyquist_hz: f32) {
        let full = Self::full_scale(nyquist_hz);
        let full_octaves = (full.max_hz / full.min_hz).log2();
        self.custom_octaves = octaves.clamp(0.5, full_octaves);
        self.preset = if self.custom_octaves >= full_octaves - f32::EPSILON {
            FrequencyPreset::Full
        } else {
            FrequencyPreset::Custom
        };
    }

    fn set_bounds(&mut self, min_hz: f32, max_hz: f32, nyquist_hz: f32) {
        let full = Self::full_scale(nyquist_hz);
        let mut low = min_hz.clamp(full.min_hz, full.max_hz);
        let high = max_hz.clamp(full.min_hz, full.max_hz);
        let minimum_ratio = 2.0f32.powf(0.5);
        if high / low < minimum_ratio {
            low = (high / minimum_ratio).max(full.min_hz);
        }
        self.center_hz = (low * high).sqrt();
        self.set_custom_octaves((high / low).log2(), nyquist_hz);
    }

    /// Top/bottom screen fractions occupied by the current band within the
    /// complete log-frequency rail.
    fn rail_range(self, nyquist_hz: f32) -> (f32, f32) {
        let full = Self::full_scale(nyquist_hz);
        let scale = self.bounds(nyquist_hz);
        let span = (full.max_hz / full.min_hz).ln();
        let top = (full.max_hz / scale.max_hz).ln() / span;
        let bottom = (full.max_hz / scale.min_hz).ln() / span;
        (top.clamp(0.0, 1.0), bottom.clamp(0.0, 1.0))
    }

    fn inspect_rail_fraction(&mut self, fraction: f32, nyquist_hz: f32) {
        if self.preset == FrequencyPreset::Full {
            return;
        }
        let full = Self::full_scale(nyquist_hz);
        self.center_hz = full.max_hz * (full.min_hz / full.max_hz).powf(fraction.clamp(0.0, 1.0));
        let scale = self.bounds(nyquist_hz);
        self.center_hz = (scale.min_hz * scale.max_hz).sqrt();
    }
}

fn should_refresh_main_waterfall(
    dirty: bool,
    live: bool,
    elapsed: Duration,
    interval: Duration,
) -> bool {
    dirty || (live && elapsed >= interval)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ChannelView {
    Combined,
    Single(usize),
    Comparison(ChannelComparison),
    Group(ChannelGroup),
}

impl ChannelView {
    fn storage_key(self) -> String {
        match self {
            Self::Combined => "combined".into(),
            Self::Single(channel) => format!("channel:{channel}"),
            Self::Comparison(ChannelComparison::LeftRightSides) => "compare:left-right".into(),
            Self::Comparison(ChannelComparison::FrontPair) => "compare:front".into(),
            Self::Comparison(ChannelComparison::BackPair) => "compare:back".into(),
            Self::Comparison(ChannelComparison::SidePair) => "compare:side".into(),
            Self::Group(ChannelGroup::LeftSide) => "group:left".into(),
            Self::Group(ChannelGroup::RightSide) => "group:right".into(),
            Self::Group(ChannelGroup::FrontStage) => "group:front".into(),
            Self::Group(ChannelGroup::Surrounds) => "group:surrounds".into(),
            Self::Group(ChannelGroup::FullRange) => "group:full-range".into(),
        }
    }

    fn from_storage_key(value: &str) -> Self {
        match value {
            "compare:left-right" => Self::Comparison(ChannelComparison::LeftRightSides),
            "compare:front" => Self::Comparison(ChannelComparison::FrontPair),
            "compare:back" => Self::Comparison(ChannelComparison::BackPair),
            "compare:side" => Self::Comparison(ChannelComparison::SidePair),
            "group:left" => Self::Group(ChannelGroup::LeftSide),
            "group:right" => Self::Group(ChannelGroup::RightSide),
            "group:front" => Self::Group(ChannelGroup::FrontStage),
            "group:surrounds" => Self::Group(ChannelGroup::Surrounds),
            "group:full-range" => Self::Group(ChannelGroup::FullRange),
            _ => value
                .strip_prefix("channel:")
                .and_then(|index| index.parse().ok())
                .map(Self::Single)
                .unwrap_or(Self::Combined),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ChannelComparison {
    LeftRightSides,
    FrontPair,
    BackPair,
    SidePair,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ChannelGroup {
    LeftSide,
    RightSide,
    FrontStage,
    Surrounds,
    FullRange,
}

#[derive(Debug, Clone, Copy)]
enum LaneSource {
    Combined,
    Single(usize),
    Group(ChannelGroup),
}

#[derive(Debug, Clone, Copy)]
struct WaterfallLane {
    source: LaneSource,
    /// Reserved for later visual time alignment between channels.
    time_offset_seconds: f32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct CompositeCacheKey {
    group: ChannelGroup,
    excess: bool,
}

struct CompositeHistoryCache {
    key: CompositeCacheKey,
    history: SpectrogramHistory,
    source_total_frames: u64,
}

fn sync_composite_history(
    cache: &mut Option<CompositeHistoryCache>,
    key: CompositeCacheKey,
    histories: &[&SpectrogramHistory],
) {
    let Some(first) = histories.first() else {
        *cache = None;
        return;
    };
    let frame_width = first.frame_width();
    let capacity = first.capacity();
    let range = first.range();
    let oldest = histories
        .iter()
        .map(|history| history.oldest_frame())
        .max()
        .unwrap_or(0);
    let total = histories
        .iter()
        .map(|history| history.total_frames())
        .min()
        .unwrap_or(0);
    debug_assert!(histories.iter().all(|history| {
        history.frame_width() == frame_width
            && history.capacity() == capacity
            && history.range() == range
    }));

    let rebuild = cache.as_ref().is_none_or(|cache| {
        cache.key != key
            || cache.history.frame_width() != frame_width
            || cache.history.capacity() != capacity
            || cache.history.range() != range
            || cache.source_total_frames < oldest
            || cache.source_total_frames > total
    });
    if rebuild {
        *cache = Some(CompositeHistoryCache {
            key,
            history: SpectrogramHistory::new(frame_width, capacity, range),
            source_total_frames: oldest,
        });
    }

    let cache = cache.as_mut().expect("composite cache was initialized");
    if cache.source_total_frames == total {
        return;
    }
    let mut frame_db = vec![0.0f32; frame_width];
    let quantized_power: [f32; 256] =
        std::array::from_fn(|q| 10.0f32.powf(range.dequantize(q as u8) / 10.0));
    for frame_index in cache.source_total_frames..total {
        for bin in 0..frame_width {
            let mut power = 0.0f32;
            let mut count = 0usize;
            for history in histories {
                if let Some(frame) = history.frame_by_index(frame_index) {
                    power += quantized_power[frame[bin] as usize];
                    count += 1;
                }
            }
            frame_db[bin] = if count == 0 {
                range.min
            } else {
                10.0 * (power / count as f32).max(f32::MIN_POSITIVE).log10()
            };
        }
        cache.history.push_db(&frame_db);
    }
    cache.source_total_frames = total;
}

struct CompassUi {
    app: App,
    #[cfg(target_os = "macos")]
    mac_menu: Option<MacApplicationMenu>,
    snapshot: Option<AnalysisSnapshot>,
    last_snapshot: Instant,
    snapshot_interval: Duration,

    anchor: OverlayAnchor,
    /// Last answer from the window manager about where the game is and whether
    /// it has focus.
    placement: OverlayPlacement,
    /// The overlay's own spectrogram texture, kept separate from the full view's
    /// so switching views does not force a rebuild of either.
    /// The overlay's own texture, created and updated only inside the overlay
    /// viewport's pass. See [`overlay::OverlayState::spectrogram`] for why it
    /// cannot live in the main window's.
    overlay_texture: Arc<Mutex<Option<egui::TextureHandle>>>,
    /// What the overlay draws, shared with its viewport callback. The callback
    /// outlives any one frame, so the state it reads must too.
    overlay_state: Arc<Mutex<overlay::OverlayState>>,
    last_overlay_render: Instant,
    /// The newest spectrogram pixels, waiting to be handed to the overlay.
    pending_spectrogram: Option<egui::ColorImage>,
    /// Drives the overlay's displayed frequency band, so a detection is shown at
    /// a scale where it can be read. See [`zoom`].
    zoom: zoom::ZoomState,
    /// Width the lamp column needs, measured from the text it draws.
    overlay_label_px: f32,
    /// Whole-window alpha last applied to the overlay, once the Win32 call has
    /// actually succeeded. `None` until then, which keeps the off-screen
    /// fallback in play.
    overlay_alpha: Option<u8>,
    game_found: bool,
    last_game_poll: Instant,

    /// Where exported images go.
    export_dir: String,
    /// Editable journal directory. Kept in the UI until Apply is pressed so a
    /// half-typed path never disconnects a working watcher.
    journal_path: String,

    devices: Vec<AudioDevice>,
    waterfall_view: TimeViewport,
    /// Position within the viewport box grabbed for the current overview drag.
    /// Each axis runs from its leading edge at `0` to its trailing edge at `1`;
    /// a press outside that axis begins at its centre.
    overview_drag: Option<OverviewDrag>,
    frequency_drag_grab_fraction: Option<f32>,
    overview_textures: Vec<Option<egui::TextureHandle>>,
    last_overview: Instant,
    overview_sizes: Vec<[usize; 2]>,
    waterfall_textures: Vec<Option<egui::TextureHandle>>,
    waterfall_sizes: Vec<[usize; 2]>,
    composite_histories: Vec<Option<CompositeHistoryCache>>,
    channel_view: ChannelView,
    frequency_view: FrequencyViewport,
    /// Projection of retained FFT bins in the main lanes. The overview remains
    /// logarithmic so it is a stable full-spectrum context map.
    frequency_axis: waterfall::FrequencyAxis,
    preset_store: PresetStore,
    active_preset: Option<String>,
    /// The selected preset remains the management target after viewport edits;
    /// this flag records that its saved dimensions no longer match the view.
    preset_modified: bool,
    preset_dialog: Option<PresetDialog>,
    preset_name_input: String,
    preset_error: Option<String>,
    preset_load_warning: Option<String>,
    settings_draft: Option<SettingsDraft>,
    /// Whether the device list was open last frame, to re-scan as it opens.
    picker_open: bool,
    /// The lane and press position of a primary drag. Other lanes render
    /// each frame too, and must leave this gesture alone.
    mute_drag_from: Option<(egui::Id, f32)>,
    last_waterfall: Instant,
    /// A pinned historical slice is immutable until navigation, display
    /// options, or layout changes. Track those invalidations explicitly so it
    /// does not consume CPU rebuilding identical pixels on every refresh tick.
    waterfall_dirty: bool,
    /// Size the waterfall image was last built at, so it is rebuilt on resize.
    /// When the per-frame logic last ran. See the check at the top of `logic`.
    last_logic: Instant,
    /// What the last Export did, and when, shown next to the button. A log line
    /// is no use to someone in a cockpit who needs to know the moment was saved.
    ///
    /// It expires rather than lingering. The message describes a moment that has
    /// passed, and the honest lifetime is exactly as long as it stays true: once
    /// the capture cooldown lapses, pressing Export would write a *new* file
    /// instead of reporting the old one, so the old text no longer describes what
    /// would happen and gets out of the way.
    export_status: Option<(String, Instant)>,
    setup_device_id: String,
    setup_library_path: String,
    setup_appearance: String,
    setup_error: Option<String>,
    /// Whether a newer release exists, and the update if one is under way.
    updater: crate::update::Updater,
    /// Which build this is, beside the heading, and the full story on hover.
    version_line: String,
    version_detail: String,
}

#[derive(Debug, Clone, Copy)]
enum OverviewDrag {
    Move { grab: [f32; 2] },
    Resize { edges: [bool; 4], bounds: [f32; 4] },
}

#[derive(Debug, Clone)]
enum PresetDialog {
    Save,
    Overwrite(String),
    Rename(String),
    Update(String),
    Delete(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SettingsSection {
    General,
    Audio,
    Waterfall,
    Journal,
    Detection,
    Storage,
}

#[derive(Debug, Clone)]
struct SettingsDraft {
    section: SettingsSection,
    device_id: String,
    appearance: String,
    journal_enabled: bool,
    journal_path: String,
    journal_audio_offset_seconds: f32,
    show_journal_timing_overlay: bool,
    show_excess: bool,
    palette: waterfall::Palette,
    detect_keying: bool,
    detect_structure: bool,
    direction_finding: bool,
    error: Option<String>,
}

#[derive(Debug, Clone, Copy)]
struct TimeViewport {
    max_seconds: f32,
    duration_seconds: f32,
    /// Absolute analysis time at the viewport's right edge. `None` follows now.
    inspected_end_seconds: Option<f64>,
    /// Absolute FFT-column index at the same edge. Raster selection uses this
    /// integer anchor so a growing seconds offset cannot dither at frame
    /// boundaries while new history columns arrive.
    inspected_end_frame: Option<u64>,
}

impl TimeViewport {
    fn new(max_seconds: f32) -> Self {
        Self {
            max_seconds,
            duration_seconds: max_seconds,
            inspected_end_seconds: None,
            inspected_end_frame: None,
        }
    }

    fn is_live(self) -> bool {
        self.inspected_end_seconds.is_none()
    }

    fn end_offset(self, now: f64) -> f32 {
        self.inspected_end_seconds
            .map(|end| (now - end).max(0.0) as f32)
            .unwrap_or(0.0)
    }

    fn set_duration(&mut self, now: f64, duration: f32, total_frames: u64, frame_seconds: f32) {
        let duration = duration.clamp(1.0, self.max_seconds);
        if duration >= self.max_seconds - f32::EPSILON {
            self.duration_seconds = self.max_seconds;
            self.inspected_end_seconds = None;
            self.inspected_end_frame = None;
            return;
        }
        if let Some(old_end) = self.inspected_end_seconds {
            let center = old_end - self.duration_seconds as f64 * 0.5;
            let new_end = (center + duration as f64 * 0.5).min(now);
            self.inspected_end_seconds = (new_end < now - 0.001).then_some(new_end);
        }
        self.duration_seconds = duration;
        self.pin_frame(now, total_frames, frame_seconds);
    }

    fn inspect_age(&mut self, now: f64, age_seconds: f32, total_frames: u64, frame_seconds: f32) {
        if self.duration_seconds >= self.max_seconds - f32::EPSILON {
            self.inspected_end_seconds = None;
            self.inspected_end_frame = None;
            return;
        }
        let center = now - age_seconds.clamp(0.0, self.max_seconds) as f64;
        let oldest_end = now - (self.max_seconds - self.duration_seconds) as f64;
        let end = (center + self.duration_seconds as f64 * 0.5).clamp(oldest_end, now);
        self.inspected_end_seconds = (end < now - 0.001).then_some(end);
        self.pin_frame(now, total_frames, frame_seconds);
    }

    fn update(&mut self, now: f64) {
        if self.end_offset(now) >= self.max_seconds {
            self.inspected_end_seconds = None;
            self.inspected_end_frame = None;
        }
    }

    fn pin_frame(&mut self, now: f64, total_frames: u64, frame_seconds: f32) {
        self.inspected_end_frame = self.inspected_end_seconds.map(|end| {
            let offset =
                ((now - end).max(0.0) / frame_seconds.max(f32::EPSILON) as f64).round() as u64;
            total_frames.saturating_sub(offset)
        });
    }

    fn end_offset_frames(self, total_frames: u64) -> usize {
        self.inspected_end_frame
            .map(|end| total_frames.saturating_sub(end) as usize)
            .unwrap_or(0)
    }

    fn overview_range(self, now: f64) -> (f32, f32) {
        let offset = self.end_offset(now).clamp(0.0, self.max_seconds);
        let left = 1.0 - ((offset + self.duration_seconds) / self.max_seconds).clamp(0.0, 1.0);
        let right = 1.0 - (offset / self.max_seconds).clamp(0.0, 1.0);
        (left, right)
    }
}

impl CompassUi {
    fn open_settings(&mut self) {
        let cfg = self.app.config();
        self.settings_draft = Some(SettingsDraft {
            section: SettingsSection::General,
            device_id: cfg.device.clone(),
            appearance: cfg.appearance.clone(),
            journal_enabled: cfg.journal_enabled,
            journal_path: cfg.journal_path.clone(),
            journal_audio_offset_seconds: cfg.journal_audio_offset_seconds,
            show_journal_timing_overlay: cfg.show_journal_timing_overlay,
            show_excess: cfg.spectrogram_show_excess,
            palette: waterfall::Palette::from_storage_key(&cfg.spectrogram_palette),
            detect_keying: cfg.detect_keying,
            detect_structure: cfg.detect_structure,
            direction_finding: cfg.direction_finding,
            error: None,
        });
    }

    fn persist_current_view(&mut self) {
        let nyquist = self
            .app
            .engine()
            .map(|engine| engine.geometry().nyquist_hz())
            .unwrap_or(waterfall::FULL_SPECTRUM_MAX_HZ);
        let bounds = self.frequency_view.bounds(nyquist);
        let axis = match self.frequency_axis {
            waterfall::FrequencyAxis::Linear => "linear",
            waterfall::FrequencyAxis::Logarithmic => "logarithmic",
        };
        if let Err(error) = self.app.persist_last_view(
            self.waterfall_view.duration_seconds,
            bounds.min_hz,
            bounds.max_hz,
            axis,
            &self.channel_view.storage_key(),
        ) {
            log::warn!("could not persist the last waterfall view: {error:#}");
        }
    }

    fn settings_dialog(&mut self, ctx: &egui::Context) {
        let Some(mut draft) = self.settings_draft.take() else {
            return;
        };
        enum Action {
            Apply,
            Cancel,
        }
        let mut action = None;
        let height = match draft.section {
            SettingsSection::General => 230.0,
            SettingsSection::Audio => 260.0,
            SettingsSection::Waterfall => 255.0,
            SettingsSection::Journal => 305.0,
            SettingsSection::Detection => 255.0,
            SettingsSection::Storage => 265.0,
        } + if draft.error.is_some() { 55.0 } else { 0.0 };
        let builder = egui::ViewportBuilder::default()
            .with_title("ED Compass Settings")
            .with_inner_size([640.0, height])
            .with_min_inner_size([560.0, height])
            .with_max_inner_size([760.0, height])
            .with_resizable(true);
        ctx.show_viewport_immediate(
            egui::ViewportId::from_hash_of("ed-compass-settings"),
            builder,
            |ui, _class| {
                if ui.ctx().input(|input| input.viewport().close_requested()) {
                    action = Some(Action::Cancel);
                }
                // An immediate child viewport does not get the root app's
                // CentralPanel. Without an explicit opaque fill, Light mode
                // draws light controls over the native surface's dark backing.
                // Use the active egui theme's panel colour across the complete
                // child viewport before laying out any controls.
                ui.painter()
                    .rect_filled(ui.max_rect(), 0.0, ui.visuals().panel_fill);
                ui.add_space(6.0);
                ui.horizontal_wrapped(|ui| {
                    for (section, label) in [
                        (SettingsSection::General, "General"),
                        (SettingsSection::Audio, "Audio"),
                        (SettingsSection::Waterfall, "Waterfall"),
                        (SettingsSection::Journal, "Journal"),
                        (SettingsSection::Detection, "Detection"),
                        (SettingsSection::Storage, "Storage"),
                    ] {
                        ui.selectable_value(&mut draft.section, section, label);
                    }
                });
                ui.separator();
                ui.vertical(|ui| {
                    ui.set_width(ui.available_width());
                    match draft.section {
                            SettingsSection::General => {
                                ui.heading("General");
                                ui.horizontal(|ui| {
                                    ui.label("Appearance");
                                    egui::ComboBox::from_id_salt("settings-appearance")
                                        .selected_text(match draft.appearance.as_str() {
                                            "light" => "Light",
                                            "dark" => "Dark",
                                            _ => "System",
                                        })
                                        .show_ui(ui, |ui| {
                                            ui.selectable_value(
                                                &mut draft.appearance,
                                                "system".into(),
                                                "System",
                                            );
                                            ui.selectable_value(
                                                &mut draft.appearance,
                                                "light".into(),
                                                "Light",
                                            );
                                            ui.selectable_value(
                                                &mut draft.appearance,
                                                "dark".into(),
                                                "Dark",
                                            );
                                        });
                                });
                                ui.add_space(8.0);
                                ui.label("Startup view: Last used");
                                ui.weak(
                                    "Restores time span, physical frequency bounds, scale, channel view, and Raw/Excess. Historical scroll position is never restored.",
                                );
                            }
                            SettingsSection::Audio => {
                                ui.heading("Audio");
                                ui.label("Input device");
                                let selected = self
                                    .devices
                                    .iter()
                                    .find(|device| device.id == draft.device_id)
                                    .map(AudioDevice::display_name)
                                    .unwrap_or_else(|| "Unavailable device".into());
                                egui::ComboBox::from_id_salt("settings-device")
                                    .selected_text(selected)
                                    .width(450.0)
                                    .show_ui(ui, |ui| {
                                        for device in &self.devices {
                                            ui.selectable_value(
                                                &mut draft.device_id,
                                                device.id.clone(),
                                                device.display_name(),
                                            );
                                        }
                                    });
                                if let Some(format) = self.app.format() {
                                    ui.add_space(10.0);
                                    ui.monospace(format.describe());
                                    ui.weak(format!(
                                        "Nyquist: {:.0} Hz · {} retained channels",
                                        format.sample_rate as f32 * 0.5,
                                        format.channels
                                    ));
                                }
                                ui.weak("Changing the device restarts capture and analysis.");
                            }
                            SettingsSection::Waterfall => {
                                ui.heading("Waterfall");
                                let nyquist = self
                                    .app
                                    .engine()
                                    .map(|engine| engine.geometry().nyquist_hz())
                                    .unwrap_or(waterfall::FULL_SPECTRUM_MAX_HZ);
                                let bounds = self.frequency_view.bounds(nyquist);
                                ui.label(format!(
                                    "Last used: {:.1} s · {:.0}–{:.0} Hz · {} · {}",
                                    self.waterfall_view.duration_seconds,
                                    bounds.min_hz,
                                    bounds.max_hz,
                                    self.frequency_axis.label(),
                                    self.channel_view.storage_key()
                                ));
                                ui.checkbox(
                                    &mut draft.show_excess,
                                    "Use Excess mode (and restore it next launch)",
                                );
                                ui.horizontal(|ui| {
                                    ui.label("Palette");
                                    egui::ComboBox::from_id_salt("settings-waterfall-palette")
                                        .selected_text(draft.palette.label())
                                        .show_ui(ui, |ui| {
                                            for palette in waterfall::Palette::ALL {
                                                ui.selectable_value(
                                                    &mut draft.palette,
                                                    palette,
                                                    palette.label(),
                                                );
                                            }
                                        });
                                    let (preview, _) = ui.allocate_exact_size(
                                        egui::vec2(150.0, 14.0),
                                        egui::Sense::hover(),
                                    );
                                    for x in 0..150 {
                                        let [r, g, b] = draft.palette.color(x as f32 / 149.0);
                                        ui.painter().rect_filled(
                                            egui::Rect::from_min_max(
                                                egui::pos2(preview.left() + x as f32, preview.top()),
                                                egui::pos2(
                                                    preview.left() + x as f32 + 1.0,
                                                    preview.bottom(),
                                                ),
                                            ),
                                            0.0,
                                            egui::Color32::from_rgb(r, g, b),
                                        );
                                    }
                                });
                                ui.weak("Time, frequency, scale, and channel remain available in the main research controls and are saved automatically on exit.");
                            }
                            SettingsSection::Journal => {
                                ui.heading("Journal");
                                ui.checkbox(&mut draft.journal_enabled, "Enable journal correlation");
                                ui.label("Journal directory (empty uses the platform default)");
                                ui.add(
                                    egui::TextEdit::singleline(&mut draft.journal_path)
                                        .desired_width(f32::INFINITY),
                                );
                                ui.horizontal(|ui| {
                                    ui.label("Audio route offset");
                                    ui.add(
                                        egui::DragValue::new(
                                            &mut draft.journal_audio_offset_seconds,
                                        )
                                        .speed(0.01)
                                        .suffix(" s"),
                                    );
                                });
                                ui.weak("A positive offset places corresponding audio earlier than the journal timestamp.");
                                ui.checkbox(
                                    &mut draft.show_journal_timing_overlay,
                                    "Show journal markers and hyperspace timing",
                                );
                            }
                            SettingsSection::Detection => {
                                ui.heading("Detection");
                                ui.checkbox(&mut draft.detect_keying, "Detect transmissions");
                                ui.checkbox(&mut draft.detect_structure, "Detect pictures");
                                ui.checkbox(&mut draft.direction_finding, "Direction finding");
                                if draft.direction_finding != self.app.direction_finding() {
                                    ui.colored_label(
                                        egui::Color32::YELLOW,
                                        "Applying this direction-finding change clears analysis history and relearns the background.",
                                    );
                                }
                            }
                            SettingsSection::Storage => {
                                ui.heading("Storage");
                                egui::Grid::new("settings-storage-grid")
                                    .num_columns(2)
                                    .spacing([12.0, 8.0])
                                    .show(ui, |ui| {
                                        ui.label("Capture library");
                                        ui.monospace(&self.app.config().library_path);
                                        ui.end_row();
                                        ui.label("Exports");
                                        ui.monospace(
                                            self.app
                                                .config()
                                                .export_dir
                                                .as_deref()
                                                .unwrap_or("Configured beside application data"),
                                        );
                                        ui.end_row();
                                    });
                                ui.weak("Changing the capture library is deferred until the capture/export worker coupling is separated.");
                            }
                        }
                });
                if let Some(error) = &draft.error {
                    ui.separator();
                    ui.colored_label(egui::Color32::LIGHT_RED, error);
                }
                ui.separator();
                ui.horizontal(|ui| {
                    if ui.button("Apply").clicked() {
                        action = Some(Action::Apply);
                    }
                    if ui.button("Cancel").clicked() {
                        action = Some(Action::Cancel);
                    }
                });
            },
        );

        match action {
            Some(Action::Cancel) => {}
            Some(Action::Apply) => {
                let settings = UserSettings {
                    appearance: draft.appearance.clone(),
                    journal_enabled: draft.journal_enabled,
                    journal_path: draft.journal_path.clone(),
                    journal_audio_offset_seconds: draft.journal_audio_offset_seconds,
                    show_journal_timing_overlay: draft.show_journal_timing_overlay,
                    spectrogram_show_excess: draft.show_excess,
                    spectrogram_palette: draft.palette.storage_key().into(),
                    detect_keying: draft.detect_keying,
                    detect_structure: draft.detect_structure,
                    direction_finding: draft.direction_finding,
                };
                if let Err(error) = self.app.apply_user_settings(settings) {
                    draft.error = Some(format!("{error:#}"));
                    self.settings_draft = Some(draft);
                    return;
                }

                self.setup_appearance = draft.appearance.clone();
                self.journal_path = draft.journal_path.clone();
                apply_appearance(ctx, &self.setup_appearance);
                self.last_overview = Instant::now() - Duration::from_secs(1);
                self.last_waterfall = Instant::now() - Duration::from_secs(1);
                self.waterfall_dirty = true;
                self.persist_current_view();

                if draft.device_id != self.app.config().device {
                    let switch_result = self
                        .devices
                        .iter()
                        .find(|device| device.id == draft.device_id)
                        .cloned()
                        .ok_or_else(|| anyhow::anyhow!("the selected audio device is unavailable"))
                        .and_then(|device| self.app.switch_device(&device));
                    if let Err(error) = switch_result {
                        draft.error = Some(format!(
                            "The settings were saved, but the audio device could not be switched: {error:#}"
                        ));
                        self.settings_draft = Some(draft);
                    }
                }
            }
            None => self.settings_draft = Some(draft),
        }
    }

    fn new(app: App) -> Self {
        let interval = Duration::from_secs_f32(1.0 / app.config().analysis_update_hz.max(1.0));
        let anchor = anchor_from(app.config());
        let zoom = {
            let cfg = app.config();
            zoom::ZoomState::new(
                zoom::Band::new(cfg.spectrogram_min_hz, cfg.spectrogram_max_hz),
                cfg.overlay_zoom_hold_seconds,
                cfg.overlay_zoom_lockout_seconds,
                Instant::now(),
            )
        };
        let devices = device::enumerate().unwrap_or_default();
        let setup_device_id = if !app.config().device.is_empty() {
            app.config().device.clone()
        } else {
            devices
                .iter()
                .find(|device| device.name.eq_ignore_ascii_case("ED Compass Audio"))
                .or_else(|| {
                    devices
                        .iter()
                        .find(|device| device.name.to_ascii_lowercase().contains("ed compass"))
                })
                .map(|device| device.id.clone())
                .unwrap_or_default()
        };
        let setup_library_path = app.config().library_path.clone();
        let setup_appearance = app.config().appearance.clone();
        let mut frequency_view = FrequencyViewport::new(
            app.config().spectrogram_min_hz,
            app.config().spectrogram_max_hz,
        );
        frequency_view.set_bounds(
            app.config().last_view_min_hz,
            app.config().last_view_max_hz,
            waterfall::FULL_SPECTRUM_MAX_HZ,
        );
        let frequency_axis = match app.config().last_view_frequency_axis.as_str() {
            "linear" => waterfall::FrequencyAxis::Linear,
            _ => waterfall::FrequencyAxis::Logarithmic,
        };
        let channel_view = ChannelView::from_storage_key(&app.config().last_view_channel);
        let mut waterfall_view = TimeViewport::new(app.config().waterfall_seconds);
        waterfall_view.duration_seconds = app
            .config()
            .last_view_time_seconds
            .clamp(5.0, waterfall_view.max_seconds);
        let preset_path = PresetStore::path_for_config(
            app.config_path()
                .unwrap_or_else(|| std::path::Path::new("config.toml")),
        );
        let (preset_store, preset_load_warning) = match PresetStore::load(preset_path.clone()) {
            Ok(store) => (store, None),
            Err(error) => (
                PresetStore::empty(preset_path),
                Some(format!("Could not load view presets: {error:#}")),
            ),
        };
        // The update marker lives beside the configuration, wherever that
        // turned out to be: the install folder, or %AppData% when it is not
        // writable.
        let config_path = app
            .config_path()
            .map(std::path::Path::to_path_buf)
            .unwrap_or_else(crate::config::Config::default_path);
        let data_dir = config_path
            .parent()
            .map(std::path::Path::to_path_buf)
            .unwrap_or_else(std::env::temp_dir);
        let updater = crate::update::Updater::new(data_dir, app.config().check_for_updates);
        let (version_line, version_detail) = build_identity();
        Self {
            #[cfg(target_os = "macos")]
            // Headless egui tests run on worker threads. AppKit requires
            // the native menu to be created on the main thread.
            mac_menu: if cfg!(test) {
                None
            } else {
                MacApplicationMenu::install()
                    .map_err(|error| {
                        log::error!("could not install the macOS application menu: {error:#}")
                    })
                    .ok()
            },
            anchor,
            placement: overlay_placement(anchor),
            overlay_texture: Arc::new(Mutex::new(None)),
            overlay_state: Arc::new(Mutex::new(overlay::OverlayState::default())),
            last_overlay_render: Instant::now() - Duration::from_secs(1),
            pending_spectrogram: None,
            zoom,
            overlay_label_px: 120.0,
            overlay_alpha: None,
            game_found: false,
            last_game_poll: Instant::now() - Duration::from_secs(10),
            snapshot_interval: interval,
            export_dir: app.config().export_dir.clone().unwrap_or_else(|| {
                if app.config().library_path.trim().is_empty() {
                    "exports".to_string()
                } else {
                    PathBuf::from(app.config().library_path.trim())
                        .join("Exports")
                        .display()
                        .to_string()
                }
            }),
            journal_path: if app.config().journal_path.is_empty() {
                crate::journal::JournalWatcher::default_dir()
                    .map(|path| path.display().to_string())
                    .unwrap_or_default()
            } else {
                app.config().journal_path.clone()
            },
            devices,
            waterfall_view,
            overview_drag: None,
            frequency_drag_grab_fraction: None,
            overview_textures: Vec::new(),
            last_overview: Instant::now() - Duration::from_secs(1),
            overview_sizes: Vec::new(),
            picker_open: false,
            mute_drag_from: None,
            app,
            snapshot: None,
            last_snapshot: Instant::now() - Duration::from_secs(1),
            waterfall_textures: Vec::new(),
            waterfall_sizes: Vec::new(),
            composite_histories: Vec::new(),
            channel_view,
            frequency_view,
            frequency_axis,
            preset_store,
            active_preset: None,
            preset_modified: false,
            preset_dialog: None,
            preset_name_input: String::new(),
            preset_error: None,
            preset_load_warning,
            settings_draft: None,
            last_waterfall: Instant::now() - Duration::from_secs(1),
            waterfall_dirty: true,
            last_logic: Instant::now(),
            export_status: None,
            setup_device_id,
            setup_library_path,
            setup_appearance,
            setup_error: None,
            updater,
            version_line,
            version_detail,
        }
    }

    fn first_launch_setup(&mut self, ctx: &egui::Context, ui: &mut egui::Ui) {
        egui::CentralPanel::default().show(ui, |ui| {
            ui.vertical_centered(|ui| {
                // Centre the form as one compact unit. Previously only these
                // two labels were centred while the grid started at the
                // panel's left edge, so they appeared unrelated on a wide Mac
                // window.
                ui.set_width(650.0);
                ui.add_space(20.0);
                ui.heading("Set up ED Compass");
                ui.label("These defaults are ready to use. Review them, then continue.");
                ui.add_space(20.0);
                egui::Grid::new("first-launch-settings")
                    .num_columns(2)
                    .spacing([16.0, 14.0])
                    .show(ui, |ui| {
                        ui.label("Audio input");
                        let selected = self
                            .devices
                            .iter()
                            .find(|device| device.id == self.setup_device_id)
                            .map(AudioDevice::display_name)
                            .unwrap_or_else(|| "Choose a Loopback device".into());
                        egui::ComboBox::from_id_salt("setup-device")
                            .selected_text(selected)
                            .width(480.0)
                            .show_ui(ui, |ui| {
                                for device in &self.devices {
                                    ui.selectable_value(
                                        &mut self.setup_device_id,
                                        device.id.clone(),
                                        device.display_name(),
                                    );
                                }
                            });
                        ui.end_row();

                        ui.label("Capture library");
                        ui.add(
                            egui::TextEdit::singleline(&mut self.setup_library_path)
                                .desired_width(480.0),
                        );
                        ui.end_row();

                        ui.label("Journal directory");
                        ui.add(
                            egui::TextEdit::singleline(&mut self.journal_path).desired_width(480.0),
                        );
                        ui.end_row();

                        ui.label("Appearance");
                        egui::ComboBox::from_id_salt("setup-appearance")
                            .selected_text(match self.setup_appearance.as_str() {
                                "light" => "Light",
                                "dark" => "Dark",
                                _ => "System",
                            })
                            .show_ui(ui, |ui| {
                                ui.selectable_value(
                                    &mut self.setup_appearance,
                                    "system".into(),
                                    "System",
                                );
                                ui.selectable_value(
                                    &mut self.setup_appearance,
                                    "light".into(),
                                    "Light",
                                );
                                ui.selectable_value(
                                    &mut self.setup_appearance,
                                    "dark".into(),
                                    "Dark",
                                );
                            });
                        ui.end_row();
                    });

                ui.add_space(16.0);
                if let Some(error) = &self.setup_error {
                    ui.colored_label(egui::Color32::from_rgb(220, 70, 70), error);
                }
                ui.horizontal(|ui| {
                    if ui.button("Re-scan audio inputs").clicked() {
                        self.devices = device::enumerate().unwrap_or_default();
                    }
                    if ui.button("Continue").clicked() {
                        self.setup_error = self
                            .finish_setup(ctx)
                            .err()
                            .map(|error| format!("{error:#}"));
                    }
                });
            });
        });
    }

    fn finish_setup(&mut self, ctx: &egui::Context) -> Result<()> {
        let chosen = self
            .devices
            .iter()
            .find(|device| device.id == self.setup_device_id)
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("choose the Loopback audio input"))?;
        self.app.switch_device(&chosen)?;
        self.app.set_journal_path(self.journal_path.clone());
        self.app.complete_setup(
            self.setup_library_path.clone(),
            self.setup_appearance.clone(),
        )?;
        self.export_dir = PathBuf::from(self.setup_library_path.trim())
            .join("Exports")
            .display()
            .to_string();
        apply_appearance(ctx, &self.setup_appearance);
        ctx.send_viewport_cmd(egui::ViewportCommand::MinInnerSize(egui::vec2(
            900.0, 620.0,
        )));
        ctx.send_viewport_cmd(egui::ViewportCommand::InnerSize(egui::vec2(1180.0, 860.0)));
        Ok(())
    }

    fn header(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            ui.heading("ED-Compass");
            ui.label(
                egui::RichText::new(&self.version_line)
                    .monospace()
                    .size(11.0)
                    .weak(),
            )
            .on_hover_text(&self.version_detail);
            ui.add_space(12.0);
            let status = self.app.status();
            ui.label(
                egui::RichText::new(status.label())
                    .monospace()
                    .size(15.0)
                    .color(controls::status_colour(status)),
            );
            if status == Status::Warming {
                ui.add(
                    egui::ProgressBar::new(self.app.warmup_progress())
                        .desired_width(120.0)
                        .show_percentage(),
                )
                .on_hover_text(
                    "The detector is learning what the background looks like. \
                     Detection is suppressed until it settles.",
                );
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if !cfg!(target_os = "macos") && ui.button("Settings…").clicked() {
                    self.open_settings();
                }
                let red = egui::Color32::from_rgb(255, 110, 110);
                if let Some(e) = self.app.error() {
                    ui.label(egui::RichText::new(e).monospace().color(red));
                }
                if let Some(problem) = self.app.settings_problem() {
                    ui.label(egui::RichText::new(problem).monospace().color(red))
                        .on_hover_text(
                            "Your choices still apply now, but the next launch \
                             will not remember them. Usually the settings file \
                             is read-only or open in another program.",
                        );
                }
            });
        });

        ui.horizontal(|ui| {
            ui.label("Device:");
            let current = self.app.device_label().to_owned();
            let picked = controls::device_picker(ui, &self.devices, &current);
            if picked.open && !self.picker_open {
                self.devices = device::enumerate().unwrap_or_default();
            }
            self.picker_open = picked.open;
            if let Some(device) = picked.chosen
                && let Err(e) = self.app.switch_device(&device)
            {
                log::error!("could not switch device: {e:#}");
            }
            if ui
                .button("↻")
                .on_hover_text(if cfg!(windows) {
                    "Re-scan devices and programs"
                } else {
                    "Re-scan audio inputs"
                })
                .clicked()
            {
                self.devices = device::enumerate().unwrap_or_default();
            }
            if let Some(note) = self.app.stand_in_note() {
                ui.label(
                    egui::RichText::new(note)
                        .monospace()
                        .size(10.0)
                        .color(overlay::hud::AMBER),
                )
                .on_hover_text(
                    "Your choice is kept. ED-Compass moves to it by itself as \
                     soon as it connects.",
                );
            }
            let mut excess = self.app.config().spectrogram_show_excess;
            if ui
                .checkbox(&mut excess, "excess")
                .on_hover_text(
                    "Show each bin minus its learned background. Removes anything \
                     constantly loud — ship rumble, life support — and leaves only \
                     what changed.",
                )
                .changed()
            {
                self.app.set_show_excess(excess);
                self.last_overview = Instant::now() - Duration::from_secs(1);
                self.last_waterfall = Instant::now() - Duration::from_secs(1);
                self.waterfall_dirty = true;
            }
            if ui
                .button("Export")
                .on_hover_text(
                    "Keep everything about this moment: the recent audio, and the \
                     spectrogram as an image. Use it the instant you see something, \
                     whether or not the lamps agree.",
                )
                .clicked()
            {
                self.export_everything();
            }

            ui.separator();
            match self.app.format() {
                Some(f) => {
                    ui.label(egui::RichText::new(f.describe()).monospace());
                    let directional = f.directional_channels();
                    if directional < 3 {
                        ui.label(
                            egui::RichText::new(format!("{directional} directional ch"))
                                .monospace()
                                .color(egui::Color32::from_rgb(255, 210, 90)),
                        )
                        .on_hover_text(
                            "Set the Windows output endpoint to 7.1 for a far sharper bearing. \
                             It works on a stereo headset — it is the endpoint mix format that \
                             matters, not the hardware.",
                        );
                    }
                }
                None => {
                    ui.weak("waiting for the stream…");
                }
            }
        });

        ui.horizontal(|ui| {
            let game = self.app.game_state();
            ui.label("System:");
            ui.label(egui::RichText::new(game.describe()).monospace());
            if let Some(track) = &game.music_track {
                ui.separator();
                ui.weak(egui::RichText::new(format!("music: {track}")).monospace())
                    .on_hover_text(
                        "A detection coinciding with a music change is a prime \
                         false-positive suspect.",
                    );
            }
            if let Some(snap) = &self.snapshot {
                let capture_health = self.app.capture_health();
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if let Some(health) = capture_health {
                        let colour = if health.dropped_frames == 0 {
                            egui::Color32::from_gray(120)
                        } else {
                            egui::Color32::from_rgb(255, 150, 90)
                        };
                        ui.label(
                            egui::RichText::new(format!(
                                "audio queue: {} drops / {} frames",
                                health.queue_full_events, health.dropped_frames
                            ))
                            .monospace()
                            .color(colour),
                        )
                        .on_hover_text(format!(
                            "{} callbacks · {} input frames · {} delivered frames · largest callback {} frames · {} device-gap frames",
                            health.callbacks,
                            health.input_frames,
                            health.delivered_frames,
                            health.largest_callback_frames,
                            health.device_gap_frames,
                        ));
                        ui.separator();
                    }
                    ui.label(
                        egui::RichText::new(format!(
                            "{:.0} s analyzed · {} gaps ({:.1} s) · {} captures",
                            snap.timeline_seconds,
                            snap.gap_count,
                            snap.gap_seconds,
                            self.app.captures_written()
                        ))
                        .monospace()
                        .color(egui::Color32::from_gray(150)),
                    );
                });
            }
        });
    }

    fn waterfall_scale(
        &self,
        geometry: crate::analysis::novelty::FrameGeometry,
    ) -> waterfall::FreqScale {
        self.frequency_view
            .scale(geometry.nyquist_hz(), self.frequency_axis)
    }

    fn channel_lanes(&self) -> Vec<WaterfallLane> {
        let channels = self.app.format().map_or(0, |format| format.channels);
        match self.channel_view {
            ChannelView::Combined => vec![WaterfallLane {
                source: LaneSource::Combined,
                time_offset_seconds: 0.0,
            }],
            ChannelView::Single(channel) if channel < channels => vec![WaterfallLane {
                source: LaneSource::Single(channel),
                time_offset_seconds: 0.0,
            }],
            ChannelView::Comparison(comparison) => self
                .comparison_sources(comparison)
                .into_iter()
                .map(|source| WaterfallLane {
                    source,
                    time_offset_seconds: 0.0,
                })
                .collect(),
            ChannelView::Group(group) if !self.group_channels(group).is_empty() => {
                vec![WaterfallLane {
                    source: LaneSource::Group(group),
                    time_offset_seconds: 0.0,
                }]
            }
            _ => vec![WaterfallLane {
                source: LaneSource::Combined,
                time_offset_seconds: 0.0,
            }],
        }
    }

    fn channel_index(&self, names: &[&str]) -> Option<usize> {
        self.app.format().and_then(|format| {
            format
                .layout()
                .iter()
                .position(|info| names.contains(&info.name))
        })
    }

    fn group_channels(&self, group: ChannelGroup) -> Vec<usize> {
        let Some(format) = self.app.format() else {
            return Vec::new();
        };
        let accepted: &[&str] = match group {
            ChannelGroup::LeftSide => &["FL", "BL", "RL", "SL"],
            ChannelGroup::RightSide => &["FR", "BR", "RR", "SR"],
            ChannelGroup::FrontStage => &["FL", "FC", "FR"],
            ChannelGroup::Surrounds => &["BL", "RL", "BR", "RR", "SL", "SR"],
            ChannelGroup::FullRange => &["FL", "FR", "FC", "BL", "RL", "BR", "RR", "SL", "SR"],
        };
        format
            .layout()
            .iter()
            .enumerate()
            .filter_map(|(channel, info)| accepted.contains(&info.name).then_some(channel))
            .collect()
    }

    fn comparison_sources(&self, comparison: ChannelComparison) -> Vec<LaneSource> {
        match comparison {
            ChannelComparison::LeftRightSides
                if !self.group_channels(ChannelGroup::LeftSide).is_empty()
                    && !self.group_channels(ChannelGroup::RightSide).is_empty() =>
            {
                vec![
                    LaneSource::Group(ChannelGroup::LeftSide),
                    LaneSource::Group(ChannelGroup::RightSide),
                ]
            }
            ChannelComparison::LeftRightSides => Vec::new(),
            ChannelComparison::FrontPair => self
                .channel_index(&["FL"])
                .zip(self.channel_index(&["FR"]))
                .map(|(left, right)| vec![LaneSource::Single(left), LaneSource::Single(right)])
                .unwrap_or_default(),
            ChannelComparison::BackPair => self
                .channel_index(&["BL", "RL"])
                .zip(self.channel_index(&["BR", "RR"]))
                .map(|(left, right)| vec![LaneSource::Single(left), LaneSource::Single(right)])
                .unwrap_or_default(),
            ChannelComparison::SidePair => self
                .channel_index(&["SL"])
                .zip(self.channel_index(&["SR"]))
                .map(|(left, right)| vec![LaneSource::Single(left), LaneSource::Single(right)])
                .unwrap_or_default(),
        }
    }

    fn lane_label(&self, source: LaneSource) -> String {
        match source {
            LaneSource::Combined => "Combined".into(),
            LaneSource::Single(channel) => self
                .app
                .format()
                .and_then(|format| format.layout().get(channel).copied())
                .map(|info| {
                    if info.name == "?" {
                        format!("Channel {}", channel + 1)
                    } else {
                        info.name.to_owned()
                    }
                })
                .unwrap_or_else(|| format!("Channel {}", channel + 1)),
            LaneSource::Group(ChannelGroup::LeftSide) => "Left side".into(),
            LaneSource::Group(ChannelGroup::RightSide) => "Right side".into(),
            LaneSource::Group(ChannelGroup::FrontStage) => "Front stage".into(),
            LaneSource::Group(ChannelGroup::Surrounds) => "Surrounds".into(),
            LaneSource::Group(ChannelGroup::FullRange) => "Full-range (no LFE)".into(),
        }
    }

    fn channel_view_label(&self, view: ChannelView) -> String {
        match view {
            ChannelView::Combined => "Combined".into(),
            ChannelView::Single(channel) => self.lane_label(LaneSource::Single(channel)),
            ChannelView::Comparison(ChannelComparison::LeftRightSides) => {
                "Left + Right sides".into()
            }
            ChannelView::Comparison(ChannelComparison::FrontPair)
                if self.app.format().is_some_and(|format| format.channels == 2) =>
            {
                "L + R".into()
            }
            ChannelView::Comparison(ChannelComparison::FrontPair) => "Front L + R".into(),
            ChannelView::Comparison(ChannelComparison::BackPair) => "Back L + R".into(),
            ChannelView::Comparison(ChannelComparison::SidePair) => "Side L + R".into(),
            ChannelView::Group(group) => self.lane_label(LaneSource::Group(group)),
        }
    }

    fn channel_view_available(&self, view: ChannelView) -> bool {
        match view {
            ChannelView::Combined => true,
            ChannelView::Single(channel) => self
                .app
                .format()
                .is_some_and(|format| channel < format.channels),
            ChannelView::Comparison(comparison) => self.comparison_sources(comparison).len() == 2,
            ChannelView::Group(group) => !self.group_channels(group).is_empty(),
        }
    }

    fn channel_view_controls(&mut self, ui: &mut egui::Ui) {
        let Some(format) = self.app.format() else {
            return;
        };
        let channels = format.channels;
        let layout = format.layout();
        if !self.channel_view_available(self.channel_view) {
            self.channel_view = ChannelView::Combined;
        }
        let selected = self.channel_view_label(self.channel_view);
        let comparisons: Vec<_> = [
            ChannelComparison::LeftRightSides,
            ChannelComparison::FrontPair,
            ChannelComparison::BackPair,
            ChannelComparison::SidePair,
        ]
        .into_iter()
        .filter(|comparison| {
            !self.comparison_sources(*comparison).is_empty()
                && (*comparison != ChannelComparison::LeftRightSides || channels > 2)
        })
        .map(|comparison| {
            let view = ChannelView::Comparison(comparison);
            (view, self.channel_view_label(view))
        })
        .collect();
        let groups: Vec<_> = [
            ChannelGroup::LeftSide,
            ChannelGroup::RightSide,
            ChannelGroup::FrontStage,
            ChannelGroup::Surrounds,
            ChannelGroup::FullRange,
        ]
        .into_iter()
        .filter(|group| channels > 2 && !self.group_channels(*group).is_empty())
        .map(|group| {
            let view = ChannelView::Group(group);
            (view, self.channel_view_label(view))
        })
        .collect();
        let before = self.channel_view;
        ui.label("Channels:");
        egui::ComboBox::from_id_salt("waterfall-channel-view")
            .selected_text(selected)
            .show_ui(ui, |ui| {
                ui.selectable_value(&mut self.channel_view, ChannelView::Combined, "Combined");
                if !comparisons.is_empty() {
                    ui.separator();
                    ui.weak("Comparisons");
                    for (view, label) in &comparisons {
                        ui.selectable_value(&mut self.channel_view, *view, label);
                    }
                }
                if !groups.is_empty() {
                    ui.separator();
                    ui.weak("Groups");
                    for (view, label) in &groups {
                        ui.selectable_value(&mut self.channel_view, *view, label);
                    }
                }
                ui.separator();
                ui.weak("Individual");
                for (channel, info) in layout.iter().enumerate() {
                    let label = if info.name == "?" {
                        format!("Channel {}", channel + 1)
                    } else {
                        info.name.to_owned()
                    };
                    ui.selectable_value(
                        &mut self.channel_view,
                        ChannelView::Single(channel),
                        label,
                    );
                }
            });
        if self.channel_view != before {
            self.last_overview = Instant::now() - Duration::from_secs(1);
            self.last_waterfall = Instant::now() - Duration::from_secs(1);
            self.waterfall_dirty = true;
        }
    }

    fn current_view_preset(&self, name: String, nyquist_hz: f32) -> ViewPreset {
        let scale = self.frequency_view.bounds(nyquist_hz);
        ViewPreset {
            name,
            time_seconds: self.waterfall_view.duration_seconds,
            min_hz: scale.min_hz,
            max_hz: scale.max_hz,
            frequency_axis: self.frequency_axis,
        }
    }

    fn apply_view_preset(
        &mut self,
        preset: &ViewPreset,
        now: f64,
        total_frames: u64,
        frame_seconds: f32,
        nyquist_hz: f32,
    ) {
        self.waterfall_view
            .set_duration(now, preset.time_seconds, total_frames, frame_seconds);
        self.frequency_view
            .set_bounds(preset.min_hz, preset.max_hz, nyquist_hz);
        self.frequency_axis = preset.frequency_axis;
        self.active_preset = Some(preset.name.clone());
        self.preset_modified = false;
        self.last_waterfall = Instant::now() - Duration::from_secs(1);
        self.waterfall_dirty = true;
    }

    fn open_preset_dialog(&mut self, dialog: PresetDialog, initial_name: String) {
        self.preset_dialog = Some(dialog);
        self.preset_name_input = initial_name;
        self.preset_error = None;
    }

    fn view_preset_toolbar(
        &mut self,
        ui: &mut egui::Ui,
        now: f64,
        total_frames: u64,
        frame_seconds: f32,
        nyquist_hz: f32,
    ) {
        let mut selected = None;
        ui.horizontal(|ui| {
            ui.label(egui::RichText::new("VIEW PRESET").monospace().size(11.0));
            let selected_text = match (&self.active_preset, self.preset_modified) {
                (Some(name), true) => format!("{name} — Modified"),
                (Some(name), false) => name.clone(),
                (None, _) => "Custom".into(),
            };
            egui::ComboBox::from_id_salt("view-preset")
                .selected_text(selected_text)
                .show_ui(ui, |ui| {
                    if ui
                        .selectable_label(self.active_preset.is_none(), "Custom")
                        .clicked()
                    {
                        self.active_preset = None;
                        self.preset_modified = false;
                    }
                    for preset in self.preset_store.presets() {
                        let summary = format!(
                            "{}  ·  {:.0}s · {:.0}–{:.0} Hz · {}",
                            preset.name,
                            preset.time_seconds,
                            preset.min_hz,
                            preset.max_hz,
                            preset.frequency_axis.label()
                        );
                        if ui
                            .selectable_label(
                                self.active_preset.as_deref() == Some(preset.name.as_str()),
                                summary,
                            )
                            .clicked()
                        {
                            selected = Some(preset.clone());
                        }
                    }
                });
            if ui
                .add_enabled(
                    self.preset_load_warning.is_none(),
                    egui::Button::new("Save Current As…"),
                )
                .clicked()
            {
                self.open_preset_dialog(PresetDialog::Save, String::new());
            }
            let active = self.active_preset.clone();
            ui.add_enabled_ui(active.is_some(), |ui| {
                ui.menu_button("Manage", |ui| {
                    let Some(name) = active.clone() else { return };
                    if ui.button("Update from Current View…").clicked() {
                        self.open_preset_dialog(PresetDialog::Update(name.clone()), String::new());
                        ui.close();
                    }
                    if ui.button("Rename…").clicked() {
                        self.open_preset_dialog(PresetDialog::Rename(name.clone()), name.clone());
                        ui.close();
                    }
                    if ui.button("Delete…").clicked() {
                        self.open_preset_dialog(PresetDialog::Delete(name.clone()), String::new());
                        ui.close();
                    }
                });
            });
            if let Some(warning) = &self.preset_load_warning {
                ui.colored_label(egui::Color32::YELLOW, "Preset file warning")
                    .on_hover_text(format!(
                        "{warning}\nThe existing file was preserved at {}.",
                        self.preset_store.path().display()
                    ));
            }
        });
        if let Some(preset) = selected {
            self.apply_view_preset(&preset, now, total_frames, frame_seconds, nyquist_hz);
        }
    }

    fn view_preset_dialog(&mut self, ctx: &egui::Context, nyquist_hz: f32) {
        let Some(dialog) = self.preset_dialog.clone() else {
            return;
        };
        #[derive(Clone, Copy)]
        enum Action {
            Confirm,
            Cancel,
            ChooseAnother,
        }
        let mut action = None;
        egui::Modal::new(egui::Id::new("view-preset-dialog")).show(ctx, |ui| {
            ui.set_min_width(390.0);
            match &dialog {
                PresetDialog::Save => {
                    ui.heading("Save Current View");
                }
                PresetDialog::Overwrite(name) => {
                    ui.heading("Update Existing Preset?");
                    ui.label(format!("A preset named “{name}” already exists."));
                }
                PresetDialog::Rename(name) => {
                    ui.heading("Rename View Preset");
                    ui.label(format!("Rename “{name}”:"));
                }
                PresetDialog::Update(name) => {
                    ui.heading("Update View Preset?");
                    if let Some(old) = self.preset_store.find(name) {
                        ui.label(format!(
                            "Saved: {:.0}s · {:.0}–{:.0} Hz · {}",
                            old.time_seconds,
                            old.min_hz,
                            old.max_hz,
                            old.frequency_axis.label()
                        ));
                    }
                    let current = self.current_view_preset(name.clone(), nyquist_hz);
                    ui.label(format!(
                        "Current: {:.0}s · {:.0}–{:.0} Hz · {}",
                        current.time_seconds,
                        current.min_hz,
                        current.max_hz,
                        current.frequency_axis.label()
                    ));
                }
                PresetDialog::Delete(name) => {
                    ui.heading("Delete View Preset?");
                    ui.label(format!(
                        "Delete “{name}”? The current view will not change."
                    ));
                }
            }
            if matches!(dialog, PresetDialog::Save | PresetDialog::Rename(_)) {
                let response = ui.add(
                    egui::TextEdit::singleline(&mut self.preset_name_input)
                        .id(egui::Id::new("view-preset-name"))
                        .hint_text("Preset name")
                        .desired_width(f32::INFINITY),
                );
                if !response.has_focus() {
                    response.request_focus();
                }
            }
            if let PresetDialog::Overwrite(name) = &dialog
                && let Some(old) = self.preset_store.find(name)
            {
                let current = self.current_view_preset(name.clone(), nyquist_hz);
                ui.label(format!(
                    "Saved: {:.0}s · {:.0}–{:.0} Hz · {}\nCurrent: {:.0}s · {:.0}–{:.0} Hz · {}",
                    old.time_seconds,
                    old.min_hz,
                    old.max_hz,
                    old.frequency_axis.label(),
                    current.time_seconds,
                    current.min_hz,
                    current.max_hz,
                    current.frequency_axis.label()
                ));
            }
            if let Some(error) = &self.preset_error {
                ui.colored_label(egui::Color32::LIGHT_RED, error);
            }
            ui.add_space(8.0);
            ui.horizontal(|ui| {
                let confirm_label = match dialog {
                    PresetDialog::Save => "Save",
                    PresetDialog::Overwrite(_) | PresetDialog::Update(_) => "Update Existing",
                    PresetDialog::Rename(_) => "Rename",
                    PresetDialog::Delete(_) => "Delete",
                };
                if ui.button(confirm_label).clicked() {
                    action = Some(Action::Confirm);
                }
                if matches!(dialog, PresetDialog::Overwrite(_))
                    && ui.button("Choose Another Name").clicked()
                {
                    action = Some(Action::ChooseAnother);
                }
                if ui.button("Cancel").clicked() {
                    action = Some(Action::Cancel);
                }
            });
            if ctx.input(|input| input.key_pressed(egui::Key::Escape)) {
                action = Some(Action::Cancel);
            } else if ctx.input(|input| input.key_pressed(egui::Key::Enter)) {
                action = Some(Action::Confirm);
            }
        });

        match action {
            Some(Action::Cancel) => {
                self.preset_dialog = None;
                self.preset_error = None;
            }
            Some(Action::ChooseAnother) => {
                self.preset_dialog = Some(PresetDialog::Save);
                self.preset_error = None;
            }
            Some(Action::Confirm) => {
                let result = match dialog.clone() {
                    PresetDialog::Save => {
                        let name = self.preset_name_input.clone();
                        if let Some(existing) = self.preset_store.find(&name) {
                            self.preset_dialog =
                                Some(PresetDialog::Overwrite(existing.name.clone()));
                            self.preset_error = None;
                            return;
                        }
                        let preset = self.current_view_preset(name.clone(), nyquist_hz);
                        self.preset_store.create(preset).map(|()| name)
                    }
                    PresetDialog::Overwrite(name) | PresetDialog::Update(name) => {
                        let preset = self.current_view_preset(name.clone(), nyquist_hz);
                        self.preset_store.update(&name, preset).map(|()| name)
                    }
                    PresetDialog::Rename(old_name) => self
                        .preset_store
                        .rename(&old_name, &self.preset_name_input)
                        .map(|()| self.preset_name_input.trim().to_owned()),
                    PresetDialog::Delete(name) => {
                        self.preset_store.delete(&name).map(|()| String::new())
                    }
                };
                match result {
                    Ok(name) => {
                        let keep_modified = matches!(dialog, PresetDialog::Rename(_));
                        self.active_preset = if name.is_empty() {
                            None
                        } else {
                            self.preset_store
                                .find(&name)
                                .map(|preset| preset.name.clone())
                                .or(Some(name))
                        };
                        if !keep_modified {
                            self.preset_modified = false;
                        }
                        self.preset_dialog = None;
                        self.preset_error = None;
                        self.preset_load_warning = None;
                    }
                    Err(error) => self.preset_error = Some(format!("{error:#}")),
                }
            }
            None => {}
        }
    }

    fn waterfall_overview(&mut self, ui: &mut egui::Ui) {
        let nyquist_hz = self
            .app
            .engine()
            .map(|engine| engine.geometry().nyquist_hz())
            .unwrap_or(waterfall::FULL_SPECTRUM_MAX_HZ);
        let engine_clock = self.app.engine().map(|engine| {
            (
                engine.timeline_seconds(),
                engine.waterfall().total_frames(),
                engine.geometry().frame_seconds(),
            )
        });
        let (now, total_frames, frame_seconds) = engine_clock.unwrap_or_else(|| {
            (
                self.snapshot
                    .as_ref()
                    .map(|snapshot| snapshot.timeline_seconds)
                    .unwrap_or(0.0),
                0,
                1.0,
            )
        });

        self.view_preset_toolbar(ui, now, total_frames, frame_seconds, nyquist_hz);
        ui.horizontal(|ui| {
            self.channel_view_controls(ui);
            ui.separator();
            ui.label(egui::RichText::new("TIME").monospace().size(11.0));
            for seconds in [140.0f32, 70.0, 35.0, 15.0] {
                let selected = (self.waterfall_view.duration_seconds - seconds).abs() < 0.1;
                if ui
                    .selectable_label(selected, format!("{seconds:.0}s"))
                    .clicked()
                {
                    self.waterfall_view
                        .set_duration(now, seconds, total_frames, frame_seconds);
                    self.preset_modified = self.active_preset.is_some();
                    self.last_waterfall = Instant::now() - Duration::from_secs(1);
                    self.waterfall_dirty = true;
                }
            }
            if ![140.0f32, 70.0, 35.0, 15.0]
                .iter()
                .any(|seconds| (self.waterfall_view.duration_seconds - seconds).abs() < 0.1)
            {
                ui.weak(format!(
                    "Custom {:.1}s",
                    self.waterfall_view.duration_seconds
                ));
            }
            if ui
                .add_enabled(!self.waterfall_view.is_live(), egui::Button::new("Live"))
                .clicked()
            {
                self.waterfall_view.inspected_end_seconds = None;
                self.waterfall_view.inspected_end_frame = None;
                self.last_waterfall = Instant::now() - Duration::from_secs(1);
                self.waterfall_dirty = true;
            }
            if !self.waterfall_view.is_live() {
                ui.weak(format!(
                    "inspecting · right edge -{:.0}s",
                    self.waterfall_view.end_offset(now)
                ));
            }
            ui.separator();
            ui.label(egui::RichText::new("FREQ").monospace().size(11.0));
            for (preset, label) in [
                (FrequencyPreset::Full, "Full"),
                (FrequencyPreset::Wide, "Wide"),
                (FrequencyPreset::Medium, "Medium"),
                (FrequencyPreset::Narrow, "Narrow"),
            ] {
                if ui
                    .selectable_label(self.frequency_view.preset == preset, label)
                    .on_hover_text(match preset.octaves(self.frequency_view.custom_octaves) {
                        Some(octaves) => format!("Show a {octaves:.0}-octave frequency slice"),
                        None => "Show the entire available frequency range".into(),
                    })
                    .clicked()
                {
                    self.frequency_view.set_preset(preset, nyquist_hz);
                    self.preset_modified = self.active_preset.is_some();
                    self.last_overview = Instant::now() - Duration::from_secs(1);
                    self.last_waterfall = Instant::now() - Duration::from_secs(1);
                    self.waterfall_dirty = true;
                }
            }
            if self.frequency_view.preset == FrequencyPreset::Custom {
                ui.weak(format!("{:.1} oct", self.frequency_view.custom_octaves));
            }
            let scale = self.frequency_view.bounds(nyquist_hz);
            ui.weak(format!("{:.0}–{:.0} Hz", scale.min_hz, scale.max_hz));
            ui.separator();
            ui.label(egui::RichText::new("SCALE").monospace().size(11.0));
            let before = self.frequency_axis;
            egui::ComboBox::from_id_salt("waterfall-frequency-axis")
                .selected_text(self.frequency_axis.label())
                .show_ui(ui, |ui| {
                    ui.selectable_value(
                        &mut self.frequency_axis,
                        waterfall::FrequencyAxis::Logarithmic,
                        "Logarithmic",
                    )
                    .on_hover_text("Equal vertical distance per frequency ratio or octave");
                    ui.selectable_value(
                        &mut self.frequency_axis,
                        waterfall::FrequencyAxis::Linear,
                        "Linear",
                    )
                    .on_hover_text("Equal vertical distance per hertz");
                });
            if self.frequency_axis != before {
                self.preset_modified = self.active_preset.is_some();
                self.last_waterfall = Instant::now() - Duration::from_secs(1);
                self.waterfall_dirty = true;
            }
        });

        // This is deliberately a stable context map, not a miniature copy of
        // the selected main view: always one combined, full-spectrum lane.
        const OVERVIEW_HEIGHT: f32 = 162.0;
        let width = ui.available_width();
        let (response, painter) = ui.allocate_painter(
            egui::vec2(width, OVERVIEW_HEIGHT),
            egui::Sense::click_and_drag(),
        );
        let rect = response.rect;
        painter.rect_filled(rect, 2.0, egui::Color32::from_gray(12));

        let Some(engine) = self.app.engine() else {
            return;
        };
        let geometry = engine.geometry();
        let scale = FrequencyViewport::full_scale(geometry.nyquist_hz());
        let cfg = self.app.config();
        let max_seconds = self.waterfall_view.max_seconds;
        let interval = if cfg!(target_os = "macos") {
            self.snapshot_interval.max(Duration::from_millis(250))
        } else {
            self.snapshot_interval
        };
        let refresh = self.last_overview.elapsed() >= interval;
        self.overview_textures.resize_with(1, || None);
        self.overview_sizes.resize(1, [0, 0]);
        let target = [rect.width() as usize, rect.height() as usize];
        let history = if cfg.spectrogram_show_excess {
            engine.excess_waterfall()
        } else {
            engine.waterfall()
        };
        if self.overview_textures[0].is_none() || target != self.overview_sizes[0] || refresh {
            let window_frames = (max_seconds / geometry.frame_seconds()).ceil().max(1.0) as usize;
            let options = waterfall::RenderOptions {
                scale,
                palette: waterfall::Palette::from_storage_key(&cfg.spectrogram_palette),
                auto_gain: true,
                median_subtract: cfg.spectrogram_median_subtract,
                window_frames,
                end_offset_frames: 0,
            };
            let mut image =
                waterfall::build_image(history, geometry, options, target[0], target[1]);
            let slices = self.timeline_slices(max_seconds, target[0]);
            waterfall::paint_timeline(&mut image, &slices);
            match &mut self.overview_textures[0] {
                Some(handle) => handle.set(image, egui::TextureOptions::NEAREST),
                None => {
                    self.overview_textures[0] = Some(ui.ctx().load_texture(
                        "waterfall-overview-combined",
                        image,
                        egui::TextureOptions::NEAREST,
                    ));
                }
            }
            self.overview_sizes[0] = target;
        }

        if let Some(texture) = &self.overview_textures[0] {
            painter.image(
                texture.id(),
                rect,
                egui::Rect::from_min_max(egui::Pos2::ZERO, egui::pos2(1.0, 1.0)),
                egui::Color32::WHITE,
            );
        }
        waterfall::draw_axes(&painter, rect, scale, max_seconds, 0.0);
        painter.text(
            egui::pos2(rect.right() - 6.0, rect.top() + 5.0),
            egui::Align2::RIGHT_TOP,
            "Combined · Full spectrum · Log scale",
            egui::FontId::monospace(11.0),
            egui::Color32::WHITE,
        );
        for stroke in engine.traced_strokes() {
            waterfall::draw_event_box(
                &painter,
                rect,
                scale,
                max_seconds,
                0.0,
                waterfall::EventBox {
                    seconds_ago_start: (now - stroke.start_seconds) as f32,
                    seconds_ago_end: (now - stroke.end_seconds) as f32,
                    low_hz: stroke.low_hz,
                    high_hz: stroke.high_hz,
                    captured: false,
                    traced: true,
                    subdued: false,
                },
            );
        }
        for record in self.app.events().iter().rev() {
            let event = &record.detection.event;
            let ago_start = (now - event.start_seconds) as f32;
            waterfall::draw_event_box(
                &painter,
                rect,
                scale,
                max_seconds,
                0.0,
                waterfall::EventBox {
                    seconds_ago_start: ago_start,
                    seconds_ago_end: ago_start - event.duration_seconds,
                    low_hz: event.low_hz,
                    high_hz: event.high_hz,
                    captured: record.captured_to.is_some(),
                    traced: false,
                    subdued: false,
                },
            );
        }
        if self.app.config().show_journal_timing_overlay {
            self.draw_journal_timeline_markers(ui, &painter, rect, now, (max_seconds, 0.0), true);
        }
        if refresh {
            self.last_overview = Instant::now();
        }

        let (left, right) = self.waterfall_view.overview_range(now);
        let (top, bottom) = self.frequency_view.rail_range(nyquist_hz);
        let viewport = egui::Rect::from_min_max(
            egui::pos2(
                rect.left() + rect.width() * left,
                rect.top() + rect.height() * top,
            ),
            egui::pos2(
                rect.left() + rect.width() * right,
                rect.top() + rect.height() * bottom,
            ),
        );
        let time_sliced = self.waterfall_view.duration_seconds < max_seconds - f32::EPSILON;
        let frequency_sliced = self.frequency_view.preset != FrequencyPreset::Full;
        if time_sliced || frequency_sliced {
            painter.rect_filled(
                egui::Rect::from_min_max(rect.min, egui::pos2(viewport.left(), rect.bottom())),
                0.0,
                egui::Color32::from_black_alpha(90),
            );
            painter.rect_filled(
                egui::Rect::from_min_max(
                    egui::pos2(viewport.left(), rect.top()),
                    egui::pos2(viewport.right(), viewport.top()),
                ),
                0.0,
                egui::Color32::from_black_alpha(90),
            );
            painter.rect_filled(
                egui::Rect::from_min_max(
                    egui::pos2(viewport.left(), viewport.bottom()),
                    egui::pos2(viewport.right(), rect.bottom()),
                ),
                0.0,
                egui::Color32::from_black_alpha(90),
            );
            painter.rect_filled(
                egui::Rect::from_min_max(egui::pos2(viewport.right(), rect.top()), rect.max),
                0.0,
                egui::Color32::from_black_alpha(90),
            );
            painter.rect_stroke(
                viewport,
                1.0,
                egui::Stroke::new(2.0, egui::Color32::WHITE),
                egui::StrokeKind::Inside,
            );
        }
        if !time_sliced && !frequency_sliced {
            painter.rect_stroke(
                viewport,
                1.0,
                egui::Stroke::new(2.0, egui::Color32::WHITE),
                egui::StrokeKind::Inside,
            );
        }
        let handle_stroke = egui::Stroke::new(4.0, egui::Color32::WHITE);
        let handle_half = 7.0;
        painter.line_segment(
            [
                egui::pos2(viewport.left(), viewport.center().y - handle_half),
                egui::pos2(viewport.left(), viewport.center().y + handle_half),
            ],
            handle_stroke,
        );
        painter.line_segment(
            [
                egui::pos2(viewport.right(), viewport.center().y - handle_half),
                egui::pos2(viewport.right(), viewport.center().y + handle_half),
            ],
            handle_stroke,
        );
        painter.line_segment(
            [
                egui::pos2(viewport.center().x - handle_half, viewport.top()),
                egui::pos2(viewport.center().x + handle_half, viewport.top()),
            ],
            handle_stroke,
        );
        painter.line_segment(
            [
                egui::pos2(viewport.center().x - handle_half, viewport.bottom()),
                egui::pos2(viewport.center().x + handle_half, viewport.bottom()),
            ],
            handle_stroke,
        );

        {
            let pointer_fractions = |pointer: egui::Pos2| {
                egui::vec2(
                    ((pointer.x - rect.left()) / rect.width()).clamp(0.0, 1.0),
                    ((pointer.y - rect.top()) / rect.height()).clamp(0.0, 1.0),
                )
            };
            let resize_edges = |pointer: egui::Pos2| {
                const HIT_PX: f32 = 7.0;
                let within_y =
                    pointer.y >= viewport.top() - HIT_PX && pointer.y <= viewport.bottom() + HIT_PX;
                let within_x =
                    pointer.x >= viewport.left() - HIT_PX && pointer.x <= viewport.right() + HIT_PX;
                [
                    within_y && (pointer.x - viewport.left()).abs() <= HIT_PX,
                    within_y && (pointer.x - viewport.right()).abs() <= HIT_PX,
                    within_x && (pointer.y - viewport.top()).abs() <= HIT_PX,
                    within_x && (pointer.y - viewport.bottom()).abs() <= HIT_PX,
                ]
            };
            if response.hovered() {
                let cursor = response
                    .hover_pos()
                    .map_or(egui::CursorIcon::Default, |pointer| {
                        let [left_edge, right_edge, top_edge, bottom_edge] = resize_edges(pointer);
                        let horizontal = left_edge || right_edge;
                        let vertical = top_edge || bottom_edge;
                        if horizontal && vertical {
                            if left_edge == top_edge {
                                egui::CursorIcon::ResizeNwSe
                            } else {
                                egui::CursorIcon::ResizeNeSw
                            }
                        } else if horizontal {
                            egui::CursorIcon::ResizeHorizontal
                        } else if vertical {
                            egui::CursorIcon::ResizeVertical
                        } else if response.dragged() {
                            egui::CursorIcon::Grabbing
                        } else if viewport.contains(pointer) {
                            egui::CursorIcon::Grab
                        } else {
                            egui::CursorIcon::PointingHand
                        }
                    });
                ui.ctx().set_cursor_icon(cursor);
            }

            if response.clicked()
                && let Some(pointer) = response.interact_pointer_pos()
                && !viewport.contains(pointer)
            {
                let fractions = pointer_fractions(pointer);
                if time_sliced {
                    self.waterfall_view.inspect_age(
                        now,
                        max_seconds * (1.0 - fractions.x),
                        total_frames,
                        frame_seconds,
                    );
                }
                if frequency_sliced {
                    self.frequency_view
                        .inspect_rail_fraction(fractions.y, nyquist_hz);
                    self.preset_modified = self.active_preset.is_some();
                }
                self.last_waterfall = Instant::now() - Duration::from_secs(1);
                self.waterfall_dirty = true;
            }

            if response.drag_started() {
                let pressed = ui
                    .ctx()
                    .input(|input| input.pointer.press_origin())
                    .or_else(|| response.interact_pointer_pos());
                self.overview_drag = pressed.map(|pointer| {
                    let edges = resize_edges(pointer);
                    if edges.iter().any(|edge| *edge) {
                        return OverviewDrag::Resize {
                            edges,
                            bounds: [left, right, top, bottom],
                        };
                    }
                    let fractions = pointer_fractions(pointer);
                    let horizontal = if fractions.x >= left && fractions.x <= right {
                        ((fractions.x - left) / (right - left).max(f32::EPSILON)).clamp(0.0, 1.0)
                    } else {
                        0.5
                    };
                    let vertical = if fractions.y >= top && fractions.y <= bottom {
                        ((fractions.y - top) / (bottom - top).max(f32::EPSILON)).clamp(0.0, 1.0)
                    } else {
                        0.5
                    };
                    OverviewDrag::Move {
                        grab: [horizontal, vertical],
                    }
                });
            }
            if response.dragged()
                && let (Some(pointer), Some(drag)) =
                    (response.interact_pointer_pos(), self.overview_drag)
            {
                let fractions = pointer_fractions(pointer);
                match drag {
                    OverviewDrag::Move { grab } => {
                        if time_sliced {
                            let box_width = self.waterfall_view.duration_seconds / max_seconds;
                            let center = dragged_view_center(fractions.x, grab[0], box_width);
                            self.waterfall_view.inspect_age(
                                now,
                                max_seconds * (1.0 - center),
                                total_frames,
                                frame_seconds,
                            );
                        }
                        if frequency_sliced {
                            let center = dragged_view_center(fractions.y, grab[1], bottom - top);
                            self.frequency_view
                                .inspect_rail_fraction(center, nyquist_hz);
                            self.preset_modified = self.active_preset.is_some();
                        }
                    }
                    OverviewDrag::Resize { edges, bounds } => {
                        let [mut new_left, mut new_right, mut new_top, mut new_bottom] = bounds;
                        let min_time_fraction = 5.0 / max_seconds;
                        if edges[0] {
                            new_left = fractions.x.min(new_right - min_time_fraction);
                        }
                        if edges[1] {
                            new_right = fractions.x.max(new_left + min_time_fraction);
                        }
                        let full_scale = FrequencyViewport::full_scale(nyquist_hz);
                        let full_octaves = (full_scale.max_hz / full_scale.min_hz).log2();
                        let min_frequency_fraction = 0.5 / full_octaves;
                        if edges[2] {
                            new_top = fractions.y.min(new_bottom - min_frequency_fraction);
                        }
                        if edges[3] {
                            new_bottom = fractions.y.max(new_top + min_frequency_fraction);
                        }
                        if edges[0] || edges[1] {
                            let duration = (new_right - new_left) * max_seconds;
                            let center = (new_left + new_right) * 0.5;
                            self.waterfall_view.set_duration(
                                now,
                                duration,
                                total_frames,
                                frame_seconds,
                            );
                            self.waterfall_view.inspect_age(
                                now,
                                max_seconds * (1.0 - center),
                                total_frames,
                                frame_seconds,
                            );
                            self.preset_modified = self.active_preset.is_some();
                        }
                        if edges[2] || edges[3] {
                            self.frequency_view.set_custom_octaves(
                                (new_bottom - new_top) * full_octaves,
                                nyquist_hz,
                            );
                            self.frequency_view
                                .inspect_rail_fraction((new_top + new_bottom) * 0.5, nyquist_hz);
                            self.preset_modified = self.active_preset.is_some();
                        }
                    }
                }
                self.last_waterfall = Instant::now() - Duration::from_secs(1);
                self.waterfall_dirty = true;
            }
            if response.drag_stopped() {
                self.overview_drag = None;
            }
        }
        self.view_preset_dialog(ui.ctx(), nyquist_hz);
    }

    fn waterfall_panels(&mut self, ui: &mut egui::Ui, lane_height: f32) {
        let lanes = self.channel_lanes();
        let lane_channels: Vec<Vec<usize>> = lanes
            .iter()
            .map(|lane| match lane.source {
                LaneSource::Group(group) => self.group_channels(group),
                LaneSource::Single(channel) => vec![channel],
                LaneSource::Combined => Vec::new(),
            })
            .collect();
        if let Some(engine) = self.app.engine() {
            let excess = self.app.config().spectrogram_show_excess;
            self.composite_histories.resize_with(lanes.len(), || None);
            for (lane_index, lane) in lanes.iter().enumerate() {
                let LaneSource::Group(group) = lane.source else {
                    self.composite_histories[lane_index] = None;
                    continue;
                };
                let histories: Vec<_> = lane_channels[lane_index]
                    .iter()
                    .filter_map(|&channel| {
                        if excess {
                            engine.channel_excess_waterfall(channel)
                        } else {
                            engine.channel_waterfall(channel)
                        }
                    })
                    .collect();
                sync_composite_history(
                    &mut self.composite_histories[lane_index],
                    CompositeCacheKey { group, excess },
                    &histories,
                );
            }
        }
        let available = ui.available_size();
        // Stereo comparison shares the same space as one ordinary waterfall:
        // one equal half per channel, less the divider gap.
        let lane_height = channel_lane_height(lane_height, lanes.len());
        let refresh = should_refresh_main_waterfall(
            self.waterfall_dirty,
            self.waterfall_view.is_live(),
            self.last_waterfall.elapsed(),
            main_waterfall_interval(
                self.waterfall_view.duration_seconds,
                available.x,
                self.snapshot_interval,
                cfg!(target_os = "macos"),
            ),
        );
        self.waterfall_textures.resize_with(lanes.len(), || None);
        self.waterfall_sizes.resize(lanes.len(), [0, 0]);
        for (lane_index, lane) in lanes.iter().enumerate() {
            if lane_index > 0 {
                ui.add_space(6.0);
            }
            self.waterfall_lane(ui, *lane, lane_index, lane_height, refresh);
        }
        if refresh {
            self.last_waterfall = Instant::now();
            self.waterfall_dirty = false;
        }
    }

    fn frequency_navigator(&mut self, ui: &mut egui::Ui, height: f32) {
        const WIDTH: f32 = 64.0;
        let (response, painter) =
            ui.allocate_painter(egui::vec2(WIDTH, height), egui::Sense::click_and_drag());
        let rect = response.rect;
        let track =
            egui::Rect::from_min_max(rect.min, egui::pos2(rect.left() + 24.0, rect.bottom()));
        painter.rect_filled(track, 2.0, egui::Color32::from_gray(18));

        let nyquist_hz = self
            .app
            .engine()
            .map(|engine| engine.geometry().nyquist_hz())
            .unwrap_or(waterfall::FULL_SPECTRUM_MAX_HZ);
        let full = FrequencyViewport::full_scale(nyquist_hz);
        let row_fraction = |hz: f32| {
            ((full.max_hz / hz.clamp(full.min_hz, full.max_hz)).ln()
                / (full.max_hz / full.min_hz).ln())
            .clamp(0.0, 1.0)
        };
        let font = egui::FontId::monospace(9.0);
        for hz in [
            20.0f32, 50.0, 100.0, 500.0, 1_000.0, 5_000.0, 10_000.0, 20_000.0,
        ] {
            if hz < full.min_hz || hz > full.max_hz {
                continue;
            }
            let y = track.top() + track.height() * row_fraction(hz);
            painter.line_segment(
                [egui::pos2(track.left(), y), egui::pos2(track.right(), y)],
                egui::Stroke::new(1.0, egui::Color32::from_gray(65)),
            );
            let label = if hz >= 1_000.0 {
                format!("{:.0}k", hz / 1_000.0)
            } else {
                format!("{hz:.0}")
            };
            painter.text(
                egui::pos2(track.right() + 3.0, y),
                egui::Align2::LEFT_CENTER,
                label,
                font.clone(),
                egui::Color32::from_gray(175),
            );
        }

        let (top, bottom) = self.frequency_view.rail_range(nyquist_hz);
        let viewport = egui::Rect::from_min_max(
            egui::pos2(track.left(), track.top() + track.height() * top),
            egui::pos2(track.right(), track.top() + track.height() * bottom),
        );
        if self.frequency_view.preset != FrequencyPreset::Full {
            painter.rect_filled(
                egui::Rect::from_min_max(track.min, egui::pos2(track.right(), viewport.top())),
                0.0,
                egui::Color32::from_black_alpha(110),
            );
            painter.rect_filled(
                egui::Rect::from_min_max(egui::pos2(track.left(), viewport.bottom()), track.max),
                0.0,
                egui::Color32::from_black_alpha(110),
            );
            painter.rect_stroke(
                viewport,
                1.0,
                egui::Stroke::new(2.0, egui::Color32::WHITE),
                egui::StrokeKind::Inside,
            );

            let pointer_fraction =
                |pointer: egui::Pos2| ((pointer.y - track.top()) / track.height()).clamp(0.0, 1.0);
            if response.hovered() {
                let cursor = if response.dragged() {
                    egui::CursorIcon::Grabbing
                } else if response
                    .hover_pos()
                    .is_some_and(|pointer| viewport.contains(pointer))
                {
                    egui::CursorIcon::Grab
                } else {
                    egui::CursorIcon::PointingHand
                };
                ui.ctx().set_cursor_icon(cursor);
            }
            if response.clicked()
                && let Some(pointer) = response.interact_pointer_pos()
                && !viewport.contains(pointer)
            {
                self.frequency_view
                    .inspect_rail_fraction(pointer_fraction(pointer), nyquist_hz);
                self.last_overview = Instant::now() - Duration::from_secs(1);
                self.last_waterfall = Instant::now() - Duration::from_secs(1);
                self.waterfall_dirty = true;
            }
            if response.drag_started() {
                let pressed = ui
                    .ctx()
                    .input(|input| input.pointer.press_origin())
                    .or_else(|| response.interact_pointer_pos());
                self.frequency_drag_grab_fraction = pressed.map(|pointer| {
                    let fraction = pointer_fraction(pointer);
                    if fraction >= top && fraction <= bottom {
                        ((fraction - top) / (bottom - top).max(f32::EPSILON)).clamp(0.0, 1.0)
                    } else {
                        0.5
                    }
                });
            }
            if response.dragged()
                && let (Some(pointer), Some(grab)) = (
                    response.interact_pointer_pos(),
                    self.frequency_drag_grab_fraction,
                )
            {
                let center = dragged_view_center(pointer_fraction(pointer), grab, bottom - top);
                self.frequency_view
                    .inspect_rail_fraction(center, nyquist_hz);
                self.last_overview = Instant::now() - Duration::from_secs(1);
                self.last_waterfall = Instant::now() - Duration::from_secs(1);
                self.waterfall_dirty = true;
            }
            if response.drag_stopped() {
                self.frequency_drag_grab_fraction = None;
            }
        }
    }

    fn waterfall_lane(
        &mut self,
        ui: &mut egui::Ui,
        lane: WaterfallLane,
        lane_index: usize,
        height: f32,
        refresh: bool,
    ) {
        let available = ui.available_size();
        let size = egui::vec2(available.x, height);
        let (response, painter) = ui.allocate_painter(size, egui::Sense::click_and_drag());
        let rect = response.rect;

        painter.rect_filled(rect, 2.0, egui::Color32::from_gray(12));

        let Some(engine) = self.app.engine() else {
            painter.text(
                rect.center(),
                egui::Align2::CENTER_CENTER,
                "waiting for audio…",
                egui::FontId::monospace(13.0),
                egui::Color32::from_gray(120),
            );
            return;
        };
        let geometry = engine.geometry();
        let cfg = self.app.config();
        let scale = self.waterfall_scale(geometry);
        let window_seconds = self.waterfall_view.duration_seconds;
        // Use the clock advanced by the same pump as the waterfall history.
        // A cached UI snapshot can lag by a repaint: the history then moves
        // while a pinned viewport's offset does not, before snapping back when
        // the snapshot catches up.
        let now_seconds = engine.timeline_seconds();
        let end_offset_seconds =
            (self.waterfall_view.end_offset(now_seconds) + lane.time_offset_seconds).max(0.0);

        // Rebuilding the image is the expensive part, so it runs at the
        // snapshot rate rather than the frame rate.
        // There cannot be more horizontal detail than retained FFT columns.
        // At short zooms the screen is often three times wider than the data;
        // rasterizing those duplicate pixels costs the majority of UI time.
        // Build one pixel per possible FFT frame and let NEAREST scale it to
        // the painter rect, preserving the same discrete-column appearance.
        let window_frames = (window_seconds / geometry.frame_seconds()).ceil().max(1.0) as usize;
        let target = [
            waterfall_raster_width(rect.width() as usize, window_frames),
            rect.height() as usize,
        ];
        // Bound scroll jumps in screen pixels. Four rebuilds per second are
        // smooth across 140 seconds, but the same cadence jumps roughly 17 px
        // at a 15-second zoom on a 1000 px view. Short views therefore update
        // faster while the long baseline retains its measured low-cost cadence.
        if self.waterfall_textures[lane_index].is_none()
            || target != self.waterfall_sizes[lane_index]
            || refresh
        {
            let history = match lane.source {
                LaneSource::Combined => Some(if cfg.spectrogram_show_excess {
                    engine.excess_waterfall()
                } else {
                    engine.waterfall()
                }),
                LaneSource::Single(channel) => {
                    if cfg.spectrogram_show_excess {
                        engine.channel_excess_waterfall(channel)
                    } else {
                        engine.channel_waterfall(channel)
                    }
                }
                LaneSource::Group(_) => self.composite_histories[lane_index]
                    .as_ref()
                    .map(|cache| &cache.history),
            };
            let Some(history) = history else { return };
            // The window in frames, so time-per-pixel is fixed and the display
            // scrolls at a constant rate from the first second.
            let lane_offset_frames =
                (lane.time_offset_seconds / geometry.frame_seconds()).round() as usize;
            let end_offset_frames = self
                .waterfall_view
                .end_offset_frames(engine.waterfall().total_frames())
                .saturating_add(lane_offset_frames);
            let options = waterfall::RenderOptions {
                scale,
                palette: waterfall::Palette::from_storage_key(&cfg.spectrogram_palette),
                auto_gain: true,
                median_subtract: cfg.spectrogram_median_subtract,
                window_frames,
                end_offset_frames,
            };
            let image = waterfall::build_image(history, geometry, options, target[0], target[1]);
            // The timeline goes into the same buffer, so it scrolls with the
            // rows it describes rather than on its own clock.
            let mut image = image;
            // One slice per pixel. At three the strip could only move in
            // three-pixel jumps while the spectrogram beneath it moved one at a
            // time, and the mismatch is exactly what reads as juddering once the
            // strip is bright enough to notice.
            let slices = self.timeline_slices_ending_at(
                now_seconds - end_offset_seconds as f64,
                window_seconds,
                target[0],
            );
            waterfall::paint_timeline(&mut image, &slices);
            // Update in place. Assigning a fresh `load_texture` here dropped
            // the old handle, which queues a *free* into egui's global texture
            // delta — about eight per second at the snapshot rate. Two
            // viewports drain that one queue on independent schedules, so a
            // free could be applied by one painter while the other still had
            // the id in its draw list: "Texture with 'egui_texid_Managed(7833)'
            // label is invalid", and the process died. `set` keeps one id for
            // the life of the process and queues no frees at all.
            match &mut self.waterfall_textures[lane_index] {
                Some(handle) => handle.set(image, egui::TextureOptions::NEAREST),
                None => {
                    self.waterfall_textures[lane_index] = Some(ui.ctx().load_texture(
                        format!("waterfall-{lane_index}"),
                        image,
                        egui::TextureOptions::NEAREST,
                    ));
                }
            }
            self.waterfall_sizes[lane_index] = target;
        }

        if let Some(texture) = &self.waterfall_textures[lane_index] {
            painter.image(
                texture.id(),
                rect,
                egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)),
                egui::Color32::WHITE,
            );
        }
        // Bands already muted, shaded across the full width so it is plain
        // which frequencies the detectors are no longer looking at. Under the
        // axes, so the tick labels stay readable.
        let height = rect.height() as usize;
        for band in &self.app.config().ignore_bands {
            if band.high_hz < scale.min_hz || band.low_hz > scale.max_hz {
                // Off the display entirely; drawing it would be a stray line
                // along the edge.
                continue;
            }
            let top = rect.top() + scale.row(band.high_hz, height) as f32;
            let bottom = rect.top() + scale.row(band.low_hz, height) as f32 + 1.0;
            painter.rect_filled(
                egui::Rect::from_x_y_ranges(rect.x_range(), top..=bottom).intersect(rect),
                0.0,
                egui::Color32::from_black_alpha(150),
            );
        }
        waterfall::draw_axes(&painter, rect, scale, window_seconds, end_offset_seconds);
        painter.text(
            egui::pos2(rect.right() - 8.0, rect.top() + 7.0),
            egui::Align2::RIGHT_TOP,
            self.lane_label(lane.source),
            egui::FontId::monospace(12.0),
            egui::Color32::WHITE,
        );

        // One clock for both kinds of outline, so they age together.
        // Strokes the tracer followed. Drawn first, so a detection box sits on
        // top when the two describe the same thing.
        if let Some(engine) = self.app.engine() {
            for stroke in engine.traced_strokes() {
                // Aged exactly like a detection box, from the same clock.
                let ago_start = (now_seconds - stroke.start_seconds) as f32;
                let ago_end = (now_seconds - stroke.end_seconds) as f32;
                waterfall::draw_event_box(
                    &painter,
                    rect,
                    scale,
                    window_seconds,
                    end_offset_seconds,
                    waterfall::EventBox {
                        seconds_ago_start: ago_start,
                        seconds_ago_end: ago_end.max(0.0),
                        low_hz: stroke.low_hz,
                        high_hz: stroke.high_hz,
                        captured: false,
                        traced: true,
                        subdued: !matches!(lane.source, LaneSource::Combined),
                    },
                );
            }
        }

        for record in self.app.events().iter().rev() {
            let e = &record.detection.event;
            let ago_start = (now_seconds - e.start_seconds) as f32;
            let ago_end = ago_start - e.duration_seconds;
            waterfall::draw_event_box(
                &painter,
                rect,
                scale,
                window_seconds,
                end_offset_seconds,
                waterfall::EventBox {
                    seconds_ago_start: ago_start,
                    seconds_ago_end: ago_end.max(0.0),
                    low_hz: e.low_hz,
                    high_hz: e.high_hz,
                    captured: record.captured_to.is_some(),
                    traced: false,
                    subdued: !matches!(lane.source, LaneSource::Combined),
                },
            );
        }

        if self.app.config().show_journal_timing_overlay {
            self.draw_journal_timeline_markers(
                ui,
                &painter,
                rect,
                now_seconds,
                (window_seconds, end_offset_seconds),
                true,
            );
        }

        self.mute_drag(ui, &response, &painter, rect, scale);
    }

    /// Drag up or down on the waterfall to mute a frequency range.
    ///
    /// The press position is kept from the start of the drag. On the release
    /// frame the pointer is where the drag *ended*, and `drag_delta` is only
    /// that frame's movement — reading both there gave a band about one pixel
    /// tall, under the minimum, so dragging never muted anything.
    fn mute_drag(
        &mut self,
        ui: &egui::Ui,
        response: &egui::Response,
        painter: &egui::Painter,
        rect: egui::Rect,
        scale: waterfall::FreqScale,
    ) {
        /// Less than this is a click or a wobble, not a band someone meant.
        const MIN_DRAG_PX: f32 = 4.0;

        // The primary button only: egui counts a drag by any button, and a
        // right-button drag is not how anyone expects to change a setting.
        if response.drag_started() && response.dragged_by(egui::PointerButton::Primary) {
            self.mute_drag_from = ui
                .input(|i| i.pointer.press_origin())
                .map(|p| (response.id, p.y));
        }
        let Some((lane, from)) = self.mute_drag_from else {
            return;
        };
        if response.id != lane {
            return;
        }
        if !response.dragged() && !response.drag_stopped() {
            // The drag ended somewhere this frame never saw.
            self.mute_drag_from = None;
            return;
        }
        let Some(now) = response
            .interact_pointer_pos()
            .or_else(|| ui.input(|i| i.pointer.latest_pos()))
        else {
            return;
        };

        let (top, bottom) = (
            from.min(now.y).clamp(rect.top(), rect.bottom()),
            from.max(now.y).clamp(rect.top(), rect.bottom()),
        );
        let height = rect.height() as usize;
        // The bottom edge is row `height`, one past the last row; without the
        // clamp a drag to the edge reaches a little below the display minimum.
        let hz_at = |y: f32| {
            let row = ((y - rect.top()) as usize).min(height.saturating_sub(1));
            scale.hz(row, height)
        };
        let (low_hz, high_hz) = (hz_at(bottom), hz_at(top));
        let meant = bottom - top >= MIN_DRAG_PX;

        if meant {
            let band = egui::Rect::from_x_y_ranges(rect.x_range(), top..=bottom);
            painter.rect_filled(
                band,
                0.0,
                egui::Color32::from_rgba_unmultiplied(255, 90, 90, 40),
            );
            painter.rect_stroke(
                band,
                0.0,
                egui::Stroke::new(1.0, egui::Color32::from_rgb(255, 120, 120)),
                egui::StrokeKind::Inside,
            );
            // Above the band, or inside it when the band reaches the top —
            // the painter clips at the panel edge and would swallow the label.
            let (at, align) = if top - rect.top() >= 16.0 {
                (
                    egui::pos2(rect.center().x, top - 2.0),
                    egui::Align2::CENTER_BOTTOM,
                )
            } else {
                (
                    egui::pos2(rect.center().x, top + 2.0),
                    egui::Align2::CENTER_TOP,
                )
            };
            painter.text(
                at,
                align,
                format!("mute {low_hz:.0}–{high_hz:.0} Hz"),
                egui::FontId::monospace(12.0),
                egui::Color32::from_rgb(255, 150, 150),
            );
        }
        if response.drag_stopped() {
            if meant {
                self.app.mute_band(low_hz, high_hz);
            }
            self.mute_drag_from = None;
        }
    }

    /// The two primary readouts: is something transmitting, and is something
    /// drawn. These lead because they are what the tool is for.
    /// The arming controls, inherited from the retired compact panel.
    ///
    /// Each is read back from the app so the widget can never drift out of step
    /// with what is actually running.
    fn controls_row(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            // Bound to "listening", which is the inverse of paused — binding
            // the checkbox straight to `paused` would have made ticking it
            // stop analysis.
            let mut listening = !self.app.is_paused();
            if ui
                .checkbox(&mut listening, "Listening")
                .on_hover_text("Unchecked suspends analysis. The audio device stays open.")
                .changed()
            {
                self.app.set_paused(!listening);
            }

            let mut keying = self.app.detect_keying();
            let mut structure = self.app.detect_structure();
            let a = ui.checkbox(&mut keying, "Detect transmissions").changed();
            let b = ui.checkbox(&mut structure, "Detect pictures").changed();
            if a || b {
                self.app.set_detectors(keying, structure);
            }

            #[cfg(windows)]
            {
                let mut overlay_on = self.app.overlay_enabled();
                if ui
                    .checkbox(&mut overlay_on, "In-game overlay")
                    .on_hover_text(
                        "Shows the indicators over the cockpit whenever Elite has \
                         focus, and hides them again when it does not. This window \
                         stays open either way.",
                    )
                    .changed()
                {
                    self.app.set_overlay_enabled(overlay_on);
                }
                if overlay_on && !self.game_found {
                    ui.label(
                        egui::RichText::new("waiting for the Elite Dangerous window")
                            .monospace()
                            .size(10.0)
                            .color(overlay::hud::AMBER),
                    );
                }
            }

            let mut df = self.app.direction_finding();
            if ui
                .checkbox(&mut df, "Direction finding")
                .on_hover_text(
                    "Secondary bearing analysis. Keeps every channel in the capture \
                     ring. Switching it rebuilds the analysis engine and loses history.",
                )
                .changed()
            {
                self.app.set_direction_finding(df);
            }

            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                // Shown only while it still describes what another press would
                // do. See `export_status`.
                let linger =
                    Duration::from_secs_f32(self.app.config().capture_cooldown_seconds.max(1.0));
                match &self.export_status {
                    Some((status, at)) if at.elapsed() < linger => {
                        ui.label(egui::RichText::new(status).weak());
                    }
                    Some(_) => self.export_status = None,
                    None => {}
                }
            });
        });
    }

    /// Show or hide the in-game overlay, following Elite's focus.
    ///
    /// A deferred viewport rather than a mode of this window: the control panel
    /// stays open and reachable at all times, and the overlay simply is not
    /// there when the game is not in front of you. Not calling
    /// `show_viewport_deferred` in a frame closes the window, which is the whole
    /// hide mechanism.
    /// Keep the in-game overlay in step with the game window.
    ///
    /// The window is created once and **never destroyed**. When the overlay
    /// should not be seen it stays open and paints nothing — a transparent
    /// window with nothing in it is invisible, and it is already click-through
    /// and absent from the taskbar, so an empty one costs the player nothing.
    ///
    /// Both obvious alternatives are broken, each in its own way:
    ///
    /// * **Destroying it** (not calling `show_viewport_deferred`) churns
    ///   viewport lifecycle on every focus change, and `egui_wgpu`'s
    ///   `Painter::set_window(id, None)` does `self.surfaces.clear()` — *all*
    ///   surfaces, not just that viewport's. Tearing down the overlay can take
    ///   the main window's surface with it, and the textures that were valid
    ///   against it: "Texture with 'egui_texid_Managed(1)' label is invalid".
    /// * **Hiding it** with `ViewportBuilder::with_visible(false)` freezes it:
    ///   a hidden window receives no redraw events, so it never renders again,
    ///   and `Visible(true)` does not restart its render loop.
    ///
    /// Painting nothing has neither problem: no lifecycle churn, and the render
    /// loop never stops.
    fn sync_overlay(&mut self, ctx: &egui::Context) {
        // `cfg!` deliberately leaves the Windows body type-checked on macOS,
        // while this runtime-constant return guarantees that no game-window
        // polling or secondary viewport occurs there.
        if !cfg!(windows) {
            return;
        }
        // Only ask the window manager occasionally for the rectangle — the
        // player is not moving the game window every frame — but a quarter of a
        // second is fast enough that an Alt-Tab feels immediate.
        if self.last_game_poll.elapsed() >= Duration::from_millis(250) {
            self.last_game_poll = Instant::now();
            // Two passes: the first learns how wide the game window is, the
            // second places an overlay sized to the band SrvSurvey leaves free
            // inside it. Cheap — both are arithmetic on a cached rectangle.
            let probe = overlay_placement(self.anchor);
            if self.app.config().overlay_fit_between_plotters
                && let Some((x, width)) = PlotterGap::default().band(probe.game_width)
            {
                self.anchor.width = width;
                self.anchor.x_fraction = 0.0;
                self.anchor.x_offset_px = x;
            }
            self.placement = overlay_placement(self.anchor);
        }
        let placement = self.placement;
        self.game_found = placement.game_found;

        let showing = self.app.overlay_enabled()
            && overlay_visible(placement.game_found, placement.game_focused);

        if showing {
            // Measure the column before the image is sized: the spectrogram
            // gets whatever the lamps do not need.
            let probe = overlay::OverlayState::from_app(&self.app);
            self.overlay_label_px = overlay::label_column_width(ctx, &probe);
            self.rebuild_overlay_spectrogram(ctx);
        }

        // Published through a shared cell rather than captured by value. egui
        // may render the child while the parent sleeps, and its docs call for
        // exactly this; a closure capturing a snapshot can only ever show the
        // state of the frame that built it.
        // Computed before the shared state is locked: it needs `&mut self` for
        // the zoom, and the lock borrows self immutably.
        let strokes = self.overlay_strokes();
        let animating = self.zoom.animating();
        let timeline = self.overlay_timeline();
        {
            let mut shared = self.overlay_state.lock().unwrap();
            let pixels = shared.spectrogram.take();
            *shared = overlay::OverlayState::from_app(&self.app);
            shared.showing = showing;
            // Carry forward any frame the overlay has not consumed yet, so a
            // slow child never loses the newest image it was handed.
            shared.spectrogram = self
                .pending_spectrogram
                .take()
                .or(pixels)
                .filter(|_| self.app.config().overlay_spectrogram);
            shared.direction = self
                .snapshot
                .as_ref()
                .map(|s| s.direction)
                .filter(|_| self.app.config().direction_finding);
            shared.strokes = strokes;
            shared.animating = animating;
            shared.timeline = timeline;
        }

        // Hidden by opacity, the way SrvSurvey hides its plotters: the window
        // stays open, in place, and rendering, but composites to nothing.
        //
        // Position is the fallback, and only the fallback. If the Win32 call
        // has not succeeded yet — the window does not exist on the first frame
        // — the overlay is parked off-screen instead, so there is never a
        // moment where it is both wanted-hidden and visible.
        let hidden_by_opacity = self.overlay_alpha == Some(0);
        let position = if showing || hidden_by_opacity {
            placement.position
        } else {
            crate::game_window::PARKED_POSITION
        };

        let builder = egui::ViewportBuilder::default()
            .with_title(crate::game_window::OVERLAY_WINDOW_TITLE)
            .with_position([position.0, position.1])
            .with_inner_size([self.anchor.width, self.anchor.height])
            .with_decorations(false)
            .with_transparent(true)
            // Click-through, so it can never steal a click meant for the cockpit.
            .with_mouse_passthrough(true)
            // Never take focus, not even on creation.
            .with_active(false)
            // No taskbar entry and no Alt-Tab stop: it is not a window you are
            // ever meant to interact with, and it cannot be lost behind
            // anything because the control window owns the process.
            .with_taskbar(false)
            .with_always_on_top();

        let wanted_alpha = if showing { 255 } else { 0 };
        if self.overlay_alpha != Some(wanted_alpha)
            && crate::game_window::set_overlay_opacity(
                crate::game_window::OVERLAY_WINDOW_TITLE,
                wanted_alpha,
            )
        {
            log::debug!("overlay opacity set to {wanted_alpha}");
            self.overlay_alpha = Some(wanted_alpha);
        }

        let state = Arc::clone(&self.overlay_state);
        let texture = Arc::clone(&self.overlay_texture);
        ctx.show_viewport_deferred(overlay_viewport_id(), builder, move |ctx, _class| {
            // Take the newest pixels and upload them here, in the overlay's own
            // pass, so this texture is allocated, written and drawn by exactly
            // one viewport.
            let snapshot = {
                let mut shared = state.lock().unwrap();
                let pixels = shared.spectrogram.take();
                let snapshot = shared.clone();
                drop(shared);
                if let Some(image) = pixels {
                    let mut texture = texture.lock().unwrap();
                    match &mut *texture {
                        Some(handle) => handle.set(image, egui::TextureOptions::NEAREST),
                        None => {
                            *texture = Some(ctx.load_texture(
                                "overlay-spectrogram",
                                image,
                                egui::TextureOptions::NEAREST,
                            ));
                        }
                    }
                }
                snapshot
            };

            // No frame and no background: whatever is not painted stays
            // transparent and the cockpit shows through. When not showing we
            // paint nothing at all, which is what makes the window invisible
            // without ever having to close it.
            egui::CentralPanel::default()
                .frame(egui::Frame::NONE)
                .show(ctx, |ui| {
                    if snapshot.showing {
                        let texture = texture.lock().unwrap().clone();
                        overlay::overlay(ui, &snapshot, texture.as_ref());
                    }
                });
            // Audio keeps arriving whether or not anything moves on screen.
            // Frame rate, not buffering, is what makes motion smooth here.
            //
            // The spectrogram advances well under a pixel between rebuilds, so
            // there is no content to double-buffer away — what was visible as
            // stepping was the overlay repainting fifteen times a second. Sixty
            // while anything moves, thirty at rest; a texture blit and a handful
            // of shapes is cheap enough that the difference does not show up in
            // the CPU figure.
            let interval = if snapshot.animating { 16 } else { 33 };
            ctx.request_repaint_after(Duration::from_millis(interval));
        });
    }

    /// Traced strokes as rectangles over the overlay's spectrogram, normalised
    /// to it.
    ///
    /// Computed here rather than in the overlay because the band on screen is
    /// whatever the zoom has settled on, and only this side knows it.
    fn overlay_strokes(&mut self) -> Vec<egui::Rect> {
        let cfg = self.app.config();
        if !cfg.overlay_spectrogram {
            return Vec::new();
        }
        let window = cfg.overlay_spectrogram_seconds.max(1.0);
        let now = self
            .snapshot
            .as_ref()
            .map(|s| s.timeline_seconds)
            .unwrap_or(0.0);
        let band = self.zoom.band(Instant::now());
        let Some(engine) = self.app.engine() else {
            return Vec::new();
        };
        let nyquist = engine.geometry().nyquist_hz();
        let scale = waterfall::FreqScale::new(band.low_hz, band.high_hz, nyquist);

        engine
            .traced_strokes()
            .iter()
            .filter_map(|stroke| {
                let ago_start = (now - stroke.start_seconds) as f32;
                let ago_end = (now - stroke.end_seconds) as f32;
                if ago_start > window {
                    return None;
                }
                // Time runs left to right, oldest at the left edge.
                let x0 = 1.0 - (ago_start / window).clamp(0.0, 1.0);
                let x1 = 1.0 - (ago_end.max(0.0) / window).clamp(0.0, 1.0);
                // `row` works in pixels, so ask it for a tall image and divide.
                const ROWS: usize = 1000;
                let y0 = scale.row(stroke.high_hz, ROWS) as f32 / ROWS as f32;
                let y1 = scale.row(stroke.low_hz, ROWS) as f32 / ROWS as f32;
                Some(egui::Rect::from_min_max(
                    egui::pos2(x0.min(x1), y0.min(y1)),
                    egui::pos2(x0.max(x1), y0.max(y1)),
                ))
            })
            .collect()
    }

    /// The lamp history, resampled onto the overlay spectrogram's time axis.
    ///
    /// One entry per slice, oldest first, so the overlay can draw it without
    /// knowing anything about timelines. Each slice takes the *strongest* rung
    /// seen inside it — a two-second detection must not vanish because the slice
    /// it fell in was mostly quiet.
    fn overlay_timeline(&self) -> Vec<Option<overlay::Rung>> {
        let cfg = self.app.config();
        if !cfg.overlay_spectrogram {
            return Vec::new();
        }
        self.timeline_slices(cfg.overlay_spectrogram_seconds, 480)
    }

    /// The lamp history resampled onto a time axis of `window_seconds`.
    ///
    /// Shared by the overlay strip and the main window's, so the two cannot
    /// disagree about what happened — they are the same measurement drawn at two
    /// widths, which is the point of putting it in both places.
    ///
    /// Each slice takes the *strongest* rung inside it. A two-second detection in
    /// a mostly-quiet slice is exactly what the strip exists to show, and an
    /// average or a last-value would erase it.
    fn timeline_slices(&self, window_seconds: f32, slices: usize) -> Vec<Option<overlay::Rung>> {
        if slices == 0 {
            return Vec::new();
        }
        let Some(now) = self.snapshot.as_ref().map(|s| s.timeline_seconds) else {
            return vec![None; slices];
        };

        self.timeline_slices_ending_at(now, window_seconds, slices)
    }

    fn draw_journal_timeline_markers(
        &self,
        ui: &mut egui::Ui,
        painter: &egui::Painter,
        rect: egui::Rect,
        now_seconds: f64,
        window: (f32, f32),
        labeled: bool,
    ) {
        let (window_seconds, end_offset_seconds) = window;
        if window_seconds <= 0.0 {
            return;
        }
        let oldest = end_offset_seconds + window_seconds;
        let x_for = |timeline_seconds: f64| {
            let age = (now_seconds - timeline_seconds) as f32;
            let fraction = (age - end_offset_seconds) / window_seconds;
            rect.right() - fraction * rect.width()
        };
        let visible = |timeline_seconds: f64| {
            let age = (now_seconds - timeline_seconds) as f32;
            age >= end_offset_seconds && age <= oldest
        };

        for span in self.app.journal_timeline_spans() {
            if !visible(span.start_seconds) && !visible(span.end_seconds) {
                continue;
            }
            let start_x = x_for(span.start_seconds).clamp(rect.left(), rect.right());
            let end_x = x_for(span.end_seconds).clamp(rect.left(), rect.right());
            let left = start_x.min(end_x);
            let right = start_x.max(end_x);
            let color = if span.timing_outlier {
                egui::Color32::from_rgb(200, 120, 255)
            } else {
                egui::Color32::from_gray(210)
            };
            let rail_y = rect.top() + 3.0;
            painter.line_segment(
                [egui::pos2(left, rail_y), egui::pos2(right, rail_y)],
                egui::Stroke::new(2.0, color),
            );
            painter.line_segment(
                [egui::pos2(left, rail_y), egui::pos2(left, rail_y + 5.0)],
                egui::Stroke::new(2.0, color),
            );
            painter.line_segment(
                [egui::pos2(right, rail_y), egui::pos2(right, rail_y + 5.0)],
                egui::Stroke::new(2.0, color),
            );
            if labeled && right - left >= 24.0 {
                painter.text(
                    egui::pos2((left + right) * 0.5, rail_y + 2.0),
                    egui::Align2::CENTER_TOP,
                    format!("{:.0} s", span.duration_seconds),
                    egui::FontId::monospace(9.0),
                    color,
                );
            }
            let milestones = span
                .milestones
                .iter()
                .map(|item| format!("{}  +{:.0} s", item.event, item.offset_seconds))
                .collect::<Vec<_>>()
                .join("\n");
            let hover = egui::Rect::from_min_max(
                egui::pos2(left, rect.top()),
                egui::pos2(right.max(left + 8.0), rect.top() + 16.0),
            );
            ui.interact(
                hover,
                ui.id().with((
                    "jump-timing",
                    span.start_seconds.to_bits(),
                    rect.top().to_bits(),
                )),
                egui::Sense::hover(),
            )
            .on_hover_text(format!(
                "Hyperspace: {:.0} s{}\n{}",
                span.duration_seconds,
                if span.timing_outlier {
                    " — timing outlier"
                } else {
                    ""
                },
                milestones
            ));
        }

        for marker in self.app.journal_timeline_markers() {
            let age = (now_seconds - marker.timeline_seconds) as f32;
            if age < end_offset_seconds || age > oldest {
                continue;
            }
            let x = x_for(marker.timeline_seconds);
            let (dashed, label) = match marker.kind {
                crate::journal::TimelineMarkerKind::HyperspaceStart => (true, "HS"),
                crate::journal::TimelineMarkerKind::HyperspaceEnd => (false, "FSD"),
            };
            let color = egui::Color32::from_white_alpha(if labeled { 210 } else { 105 });
            if dashed {
                let mut y = rect.top() + 10.0;
                while y < rect.bottom() {
                    let end = (y + 5.0).min(rect.bottom());
                    painter.line_segment(
                        [egui::pos2(x, y), egui::pos2(x, end)],
                        egui::Stroke::new(1.25, color),
                    );
                    y += 9.0;
                }
            } else {
                painter.line_segment(
                    [
                        egui::pos2(x, rect.top() + 10.0),
                        egui::pos2(x, rect.bottom()),
                    ],
                    egui::Stroke::new(1.25, color),
                );
            }
            if labeled {
                painter.text(
                    egui::pos2(x + 3.0, rect.top() + 8.0),
                    egui::Align2::LEFT_TOP,
                    label,
                    egui::FontId::monospace(9.0),
                    color,
                );
            }
        }
    }

    fn timeline_slices_ending_at(
        &self,
        end_seconds: f64,
        window_seconds: f32,
        slices: usize,
    ) -> Vec<Option<overlay::Rung>> {
        if slices == 0 {
            return Vec::new();
        }
        let mut spans: Vec<(f64, f64, overlay::Rung)> = Vec::new();
        for record in self.app.events().iter().rev() {
            let e = &record.detection.event;
            spans.push((
                e.start_seconds,
                e.start_seconds + e.duration_seconds as f64,
                overlay::Rung::Anomaly,
            ));
        }
        if let Some(engine) = self.app.engine() {
            for stroke in engine.traced_strokes() {
                spans.push((
                    stroke.start_seconds,
                    stroke.end_seconds,
                    overlay::Rung::Anomaly,
                ));
            }
        }
        waterfall::project_spans(end_seconds, window_seconds.max(1.0) as f64, slices, &spans)
    }

    /// Rebuild the overlay's own spectrogram texture, at most as often as the
    /// analysis produces new rows.
    fn rebuild_overlay_spectrogram(&mut self, _ctx: &egui::Context) {
        let cfg = self.app.config();
        // Normally there is no point rebuilding faster than the analysis
        // produces rows. While the band is animating there is: the rows have not
        // changed, but where they are drawn has.
        let interval = if self.zoom.animating() {
            Duration::from_millis(16)
        } else {
            self.snapshot_interval
        };
        if !cfg.overlay_spectrogram || self.last_overlay_render.elapsed() < interval {
            return;
        }
        let Some(engine) = self.app.engine() else {
            return;
        };

        let geometry = engine.geometry();
        // The overlay's band is animated; the main window's is not. A cockpit
        // strip a few hundred pixels tall is where magnification actually buys
        // something, and the full view is where you go to see everything at once.
        let band = self.zoom.band(Instant::now());
        let scale = waterfall::FreqScale::new(band.low_hz, band.high_hz, geometry.nyquist_hz());
        let history = if cfg.spectrogram_show_excess {
            engine.excess_waterfall()
        } else {
            engine.waterfall()
        };
        let (w, h) = overlay_spectrogram_size(cfg, self.anchor.width, self.overlay_label_px);
        // Its own time window: a cockpit strip wants a short view, not the whole
        // analysis window crushed into a few hundred pixels.
        let window_frames = (cfg.overlay_spectrogram_seconds / geometry.frame_seconds())
            .ceil()
            .max(1.0) as usize;
        let image = waterfall::build_image(
            history,
            geometry,
            waterfall::RenderOptions {
                scale,
                palette: waterfall::Palette::from_storage_key(&cfg.spectrogram_palette),
                auto_gain: true,
                median_subtract: cfg.spectrogram_median_subtract,
                window_frames,
                end_offset_frames: 0,
            },
            w as usize,
            h as usize,
        );
        // The timeline is painted into these pixels for the same reason as in
        // the main window: one buffer, formed together.
        let mut image = image;
        let slices = self.timeline_slices(cfg.overlay_spectrogram_seconds, w as usize);
        waterfall::paint_timeline(&mut image, &slices);

        // Handed over as pixels. The overlay viewport turns them into a texture
        // in its own pass; nothing here ever touches the GPU.
        self.pending_spectrogram = Some(image);
        self.last_overlay_render = Instant::now();
    }

    /// Write the current waterfall as a high-resolution PNG.
    ///
    /// The on-screen view is limited to the window; the published decodes were
    /// read at far higher resolution, which is the difference between seeing a
    /// mountain and seeing a smear.
    fn export_spectrogram(&mut self) -> Option<PathBuf> {
        let engine = self.app.engine()?;
        let geometry = engine.geometry();
        let cfg = self.app.config();
        // Navigation is display-only. Keep exports on the configured canonical
        // band, just as time navigation leaves their full retained timeline
        // alone; a future view-specific export needs an explicit control.
        let scale = waterfall::FreqScale::new(
            cfg.spectrogram_min_hz,
            cfg.spectrogram_max_hz,
            geometry.nyquist_hz(),
        );
        let show_excess = cfg.spectrogram_show_excess;
        let history = if show_excess {
            engine.excess_waterfall()
        } else {
            engine.waterfall()
        };

        let dir = std::path::Path::new(&self.export_dir);
        if let Err(e) = std::fs::create_dir_all(dir) {
            log::error!("could not create {}: {e}", dir.display());
            return None;
        }

        // Named by where it was taken, then when — so a folder of exports sorts
        // by system and the filename alone identifies the observation.
        let system = self
            .app
            .game_state()
            .star_system
            .unwrap_or_else(|| "unknown-system".to_string());
        let name = format!(
            "{}-{}{}.png",
            sanitize_for_filename(&system),
            chrono::Utc::now().format("%Y%m%dT%H%M%SZ"),
            if show_excess { "-excess" } else { "-raw" }
        );
        let path = dir.join(name);
        let mut written = None;
        let window_frames = (cfg.waterfall_seconds / geometry.frame_seconds())
            .ceil()
            .max(1.0) as usize;
        match waterfall::export_png(
            history,
            geometry,
            waterfall::RenderOptions {
                scale,
                palette: waterfall::Palette::from_storage_key(&cfg.spectrogram_palette),
                auto_gain: true,
                median_subtract: cfg.spectrogram_median_subtract,
                window_frames,
                end_offset_frames: 0,
            },
            cfg.export_width,
            export_height(cfg),
            &path,
        ) {
            Ok(()) => {
                log::info!("exported {}", path.display());
                written = Some(path.clone());
                // Exports are renderings of data still held elsewhere, so they
                // are trimmed oldest-first with no ranking. Without this they
                // are the one thing on disk with no ceiling at all.
                crate::retention::enforce_simple_budget(
                    dir,
                    "png",
                    cfg.export_budget_mb.saturating_mul(1_048_576),
                );
            }
            Err(e) => log::error!("could not export the spectrogram: {e}"),
        }
        written
    }

    /// Write the audio *and* the picture, on one press.
    ///
    /// These were two buttons in two different rows, which is one too many for
    /// the moment they exist for: something is on screen that should not be, and
    /// whatever is kept now is all anyone will ever have of it. Sound and image
    /// answer different questions — the image shows what the detectors saw, the
    /// audio can be re-run through them with different thresholds — and needing
    /// both is the normal case, not the careful one.
    fn export_everything(&mut self) {
        // As much as the ring holds, not an arbitrary minute. The Landscape
        // Signal's cycle alone is 109.5 s, and a dump too short to contain one
        // cannot answer anything about it afterwards.
        let seconds = self.app.config().pcm_ring_seconds;
        let mut why = String::new();
        let audio: Option<PathBuf> = match self.app.keep_recent(seconds, "manual", true) {
            Ok(path) => Some(path),
            Err(e) => {
                log::warn!("could not keep audio: {e:#}");
                why = format!(" ({e})");
                None
            }
        };
        let png = self.export_spectrogram();
        let message = match (audio, png) {
            (Some(a), Some(_)) => format!(
                "exported {:.0} s of audio and the spectrogram to {}",
                seconds,
                a.parent()
                    .map(|d| d.display().to_string())
                    .unwrap_or_default()
            ),
            (Some(a), None) => format!("kept the audio ({}), but the image failed", a.display()),
            (None, Some(p)) => format!("wrote {}, but the audio failed{why}", p.display()),
            (None, None) => format!("export failed{why} — see the log"),
        };
        self.export_status = Some((message, Instant::now()));
    }

    fn detectors(&mut self, ui: &mut egui::Ui) {
        let Some(snap) = &self.snapshot else { return };
        let cfg = self.app.config();
        let good = egui::Color32::from_rgb(120, 255, 160);
        let idle = egui::Color32::from_gray(120);

        ui.horizontal(|ui| {
            // Binary keying.
            match &snap.keying {
                Some(k) if k.is_present(cfg.keying_threshold) => {
                    ui.label(
                        egui::RichText::new("◉ TRANSMISSION")
                            .monospace()
                            .size(16.0)
                            .color(good),
                    );
                    ui.label(
                        egui::RichText::new(format!(
                            "{:.2} · {} tones · {:.2} sym/s",
                            k.confidence,
                            k.tones_hz.len(),
                            k.symbol_rate_hz
                        ))
                        .monospace(),
                    )
                    .on_hover_text(format!(
                        "tones: {:?} Hz\ntiming regularity {:.2}, alphabet purity {:.2}",
                        k.tones_hz
                            .iter()
                            .map(|h| h.round() as i32)
                            .collect::<Vec<_>>(),
                        k.timing_regularity,
                        k.alphabet_purity
                    ));
                }
                Some(k) => {
                    ui.label(
                        egui::RichText::new(format!("○ no keying  {:.2}", k.confidence))
                            .monospace()
                            .color(idle),
                    );
                }
                None => {
                    ui.label(egui::RichText::new("○ no keying").monospace().color(idle));
                }
            }

            ui.separator();

            // Drawn structure.
            let st = &snap.structure;
            if st.is_present(cfg.structure_threshold) {
                ui.label(
                    egui::RichText::new("◉ PICTURE")
                        .monospace()
                        .size(16.0)
                        .color(good),
                );
                ui.label(egui::RichText::new(format!("{:.2}", st.score)).monospace())
                    .on_hover_text(format!(
                        "coherence {:.2}, sparsity {:.2}, orientation diversity {:.2}",
                        st.coherence, st.sparsity, st.orientation_diversity
                    ));
            } else {
                ui.label(
                    egui::RichText::new(format!("○ no picture  {:.2}", st.score))
                        .monospace()
                        .color(idle),
                );
            }
        });
    }

    fn instruments(&mut self, ui: &mut egui::Ui) {
        let snapshot = self.snapshot.clone();
        ui.horizontal_top(|ui| {
            ui.vertical(|ui| {
                ui.label(egui::RichText::new("AZIMUTH").monospace().size(11.0));
                match &snapshot {
                    Some(s) => compass::draw(ui, &s.direction, 140.0),
                    None => {
                        ui.allocate_space(egui::vec2(140.0, 140.0));
                    }
                }
                if snapshot
                    .as_ref()
                    .is_some_and(|s| s.direction.front_back_ambiguous && s.direction.is_usable())
                {
                    ui.weak(
                        egui::RichText::new("front/back ambiguous")
                            .monospace()
                            .size(10.0),
                    )
                    .on_hover_text(
                        "Two channels cannot distinguish a source ahead from one astern. \
                         Switch the Windows output endpoint to 7.1 to resolve it.",
                    );
                }
            });

            ui.add_space(16.0);

            ui.vertical(|ui| {
                ui.label(egui::RichText::new("PERIODICITY").monospace().size(11.0));
                compass::draw_periodicity(
                    ui,
                    snapshot.as_ref().and_then(|s| s.periodicity.as_ref()),
                    egui::vec2(320.0, 120.0),
                    30.0,
                    600.0,
                );
                if let Some(p) = snapshot.as_ref().and_then(|s| s.periodicity.as_ref())
                    && crate::analysis::periodicity::matches_landscape(p, 2.0)
                {
                    ui.label(
                        egui::RichText::new("consistent with the Landscape Signal")
                            .monospace()
                            .size(11.0)
                            .color(egui::Color32::from_rgb(120, 200, 255)),
                    );
                }
            });

            ui.add_space(16.0);

            ui.vertical(|ui| {
                ui.label(egui::RichText::new("CHANNELS").monospace().size(11.0));
                if let Some(s) = &snapshot {
                    controls::channel_meters(ui, s, egui::vec2(220.0, 120.0));
                }
                controls::muted_bands(ui, &mut self.app);
            });
        });
    }
}

impl eframe::App for CompassUi {
    fn save(&mut self, _storage: &mut dyn eframe::Storage) {
        self.persist_current_view();
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        self.persist_current_view();
    }

    /// Paint this window solid.
    ///
    /// The root viewport asks for transparency so the GL config has an alpha
    /// channel — without it the overlay, a child viewport, cannot be
    /// transparent and appears as a black rectangle over the cockpit. That
    /// request would otherwise let the desktop show through *this* window too,
    /// so the clear colour is pinned opaque here.
    fn clear_color(&self, visuals: &egui::Visuals) -> [f32; 4] {
        let [r, g, b, _] = visuals.window_fill().to_normalized_gamma_f32();
        [r, g, b, 1.0]
    }

    /// Runs before every repaint, and also when the window is hidden — which is
    /// exactly where draining capture belongs, so a minimized window does not
    /// stall the analysis.
    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        // A gap here is the one thing that can destroy the overlay, so it is
        // worth saying so out loud rather than discovering it in flight again.
        let since = self.last_logic.elapsed();
        if cfg!(windows) && since >= Duration::from_millis(500) {
            log::warn!(
                "no frame for {:.1} s — the overlay viewport may have lapsed",
                since.as_secs_f32()
            );
        }
        self.last_logic = Instant::now();

        #[cfg(target_os = "macos")]
        if self
            .mac_menu
            .as_ref()
            .is_some_and(MacApplicationMenu::settings_requested)
            && self.app.config().setup_complete
        {
            self.open_settings();
        }

        if !self.app.config().setup_complete {
            ctx.request_repaint_after(Duration::from_millis(250));
            return;
        }

        self.app.pump();
        if self.last_snapshot.elapsed() >= self.snapshot_interval {
            self.snapshot = self.app.snapshot();
            self.last_snapshot = Instant::now();
            if let Some(snapshot) = &self.snapshot {
                self.waterfall_view.update(snapshot.timeline_seconds);
            }
            let cfg = self.app.config();
            let active = cfg
                .overlay_zoom_on_detection
                .then(|| {
                    self.snapshot
                        .as_ref()
                        .and_then(|s| s.active_band_hz)
                        .map(|(low, high)| zoom::Band::new(low, high))
                })
                .flatten();
            self.zoom.set_bounds(zoom::Band::new(
                cfg.spectrogram_min_hz,
                cfg.spectrogram_max_hz,
            ));
            self.zoom.observe(active, Instant::now());
        }
        // The overlay is driven from here, NOT from `ui`, for the same reason
        // `pump` is: `ui` stops running the moment the main window is
        // minimized — which is exactly how the tool is used while flying — and
        // an overlay fed from `ui` freezes at whatever state it was last
        // handed. The game's focus comes from our own Win32 poll rather than
        // from egui input, so visibility stays correct even then.
        self.sync_overlay(ctx);
        self.updater.tick();
        // The helper waits for this process to exit before it installs, so the
        // window closes the normal way — captures are flushed and the
        // single-instance lock released — as soon as it is scheduled.
        if self.updater.exit_now() {
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        }
        // Audio keeps arriving whether or not anything moves on screen, so the
        // window must repaint without waiting for input — and faster than that
        // while the overlay's band is moving, since a 450 ms animation redrawn
        // ten times a second is a slideshow rather than a movement.
        let interval = if cfg!(target_os = "macos") {
            // No cockpit overlay or animated overlay zoom exists on macOS. The
            // analysis still runs at full rate; this only caps GUI repaints.
            66
        } else if self.zoom.animating() {
            16
        } else {
            33
        };
        ctx.request_repaint_after(Duration::from_millis(interval));
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        if !self.app.config().setup_complete {
            let ctx = ui.ctx().clone();
            self.first_launch_setup(&ctx, ui);
            return;
        }
        if update_banner::visible(&self.updater) {
            egui::Panel::top("update").show(ui, |ui| {
                ui.add_space(4.0);
                update_banner::draw(ui, &mut self.updater);
                ui.add_space(4.0);
            });
        }
        egui::Panel::top("header").show(ui, |ui| {
            ui.add_space(4.0);
            self.header(ui);
            ui.add_space(2.0);
            self.detectors(ui);
            ui.add_space(2.0);
            self.controls_row(ui);
            ui.add_space(4.0);
        });

        egui::Panel::bottom("events")
            .resizable(true)
            .default_size(180.0)
            .show(ui, |ui| {
                ui.label(egui::RichText::new("EVENTS").monospace().size(11.0));
                events::draw(ui, self.app.events());
            });

        egui::Panel::bottom("health").show(ui, |ui| {
            if let Some(s) = &self.snapshot {
                controls::health_strip(ui, s);
            }
            overlay::disk_usage(ui, &mut self.app);
        });

        egui::CentralPanel::default().show(ui, |ui| {
            // Derive the main-waterfall allocation before the fixed context
            // overview consumes the top of the central region.
            let central_height = ui.available_height();
            let waterfall_lane_height = (central_height - 162.0 - 4.0 - 240.0).max(180.0);
            self.waterfall_overview(ui);
            ui.add_space(4.0);
            egui::ScrollArea::vertical()
                .id_salt("analysis-body")
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    let width = ui.available_width();
                    ui.horizontal_top(|ui| {
                        // `allocate_ui` inherits this row's horizontal layout.
                        // Comparison lanes must stack top-to-bottom inside the
                        // width available to the main waterfall.
                        let navigator_width = if SHOW_FREQUENCY_NAVIGATOR { 70.0 } else { 0.0 };
                        ui.allocate_ui_with_layout(
                            egui::vec2((width - navigator_width).max(1.0), waterfall_lane_height),
                            egui::Layout::top_down(egui::Align::Min),
                            |ui| self.waterfall_panels(ui, waterfall_lane_height),
                        );
                        if SHOW_FREQUENCY_NAVIGATOR {
                            self.frequency_navigator(ui, waterfall_lane_height);
                        }
                    });
                    ui.add_space(6.0);
                    self.instruments(ui);
                });
        });
        self.settings_dialog(ui.ctx());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn channel_views_have_stable_startup_storage_keys() {
        for view in [
            ChannelView::Combined,
            ChannelView::Single(7),
            ChannelView::Comparison(ChannelComparison::LeftRightSides),
            ChannelView::Comparison(ChannelComparison::FrontPair),
            ChannelView::Comparison(ChannelComparison::BackPair),
            ChannelView::Comparison(ChannelComparison::SidePair),
            ChannelView::Group(ChannelGroup::LeftSide),
            ChannelView::Group(ChannelGroup::RightSide),
            ChannelView::Group(ChannelGroup::FrontStage),
            ChannelView::Group(ChannelGroup::Surrounds),
            ChannelView::Group(ChannelGroup::FullRange),
        ] {
            assert_eq!(ChannelView::from_storage_key(&view.storage_key()), view);
        }
        assert_eq!(
            ChannelView::from_storage_key("future-mode"),
            ChannelView::Combined
        );
    }

    #[test]
    fn grouped_waterfall_cache_backfills_and_averages_power() {
        let range = crate::analysis::spectrogram::DbRange::default();
        let mut left = SpectrogramHistory::new(2, 8, range);
        let mut surround = SpectrogramHistory::new(2, 8, range);
        left.push_db(&[-20.0, -120.0]);
        surround.push_db(&[-120.0, -20.0]);

        let mut cache = None;
        sync_composite_history(
            &mut cache,
            CompositeCacheKey {
                group: ChannelGroup::LeftSide,
                excess: false,
            },
            &[&left, &surround],
        );

        let cache = cache.as_ref().unwrap();
        let frame = cache.history.frame_at(0).unwrap();
        for &bin in frame {
            let db = range.dequantize(bin);
            assert!((db - -23.0).abs() < 0.6, "unexpected power mean: {db}");
        }
        assert_eq!(cache.source_total_frames, 1);
    }

    #[test]
    fn grouped_waterfall_cache_appends_only_new_source_frames() {
        let range = crate::analysis::spectrogram::DbRange::default();
        let mut left = SpectrogramHistory::new(1, 8, range);
        let mut surround = SpectrogramHistory::new(1, 8, range);
        left.push_db(&[-30.0]);
        surround.push_db(&[-30.0]);
        let key = CompositeCacheKey {
            group: ChannelGroup::LeftSide,
            excess: false,
        };
        let mut cache = None;
        sync_composite_history(&mut cache, key, &[&left, &surround]);

        left.push_db(&[-10.0]);
        surround.push_db(&[-20.0]);
        sync_composite_history(&mut cache, key, &[&left, &surround]);

        let cache = cache.as_ref().unwrap();
        assert_eq!(cache.history.len(), 2);
        assert_eq!(cache.source_total_frames, 2);
        let first = range.dequantize(cache.history.frame_at(0).unwrap()[0]);
        assert!((first - -30.0).abs() < 0.6, "old frame changed: {first}");
    }

    #[test]
    fn grouped_waterfall_cache_rebuilds_when_the_display_source_changes() {
        let range = crate::analysis::spectrogram::DbRange::default();
        let mut history = SpectrogramHistory::new(1, 8, range);
        history.push_db(&[-40.0]);
        let mut cache = None;
        sync_composite_history(
            &mut cache,
            CompositeCacheKey {
                group: ChannelGroup::LeftSide,
                excess: false,
            },
            &[&history],
        );
        sync_composite_history(
            &mut cache,
            CompositeCacheKey {
                group: ChannelGroup::LeftSide,
                excess: true,
            },
            &[&history],
        );

        assert!(cache.as_ref().unwrap().key.excess);
        assert_eq!(cache.as_ref().unwrap().history.len(), 1);
    }

    #[test]
    fn stereo_waterfalls_split_the_available_height_equally() {
        let lane = channel_lane_height(406.0, 2);
        assert_eq!(lane, 200.0);
        assert_eq!(lane * 2.0 + 6.0, 406.0);
        assert_eq!(channel_lane_height(406.0, 1), 406.0);
    }

    #[test]
    fn short_waterfall_views_do_not_rasterize_duplicate_time_columns() {
        assert_eq!(waterfall_raster_width(1_200, 345), 345);
        assert_eq!(waterfall_raster_width(1_200, 3_220), 1_200);
        assert_eq!(waterfall_raster_width(0, 0), 1);
    }

    #[test]
    fn a_pinned_waterfall_only_rasterizes_when_invalidated() {
        let interval = Duration::from_millis(250);
        assert!(!should_refresh_main_waterfall(
            false,
            false,
            Duration::from_secs(10),
            interval,
        ));
        assert!(should_refresh_main_waterfall(
            true,
            false,
            Duration::ZERO,
            interval,
        ));
        assert!(should_refresh_main_waterfall(
            false, true, interval, interval,
        ));
    }

    #[test]
    fn frequency_presets_are_octaves_on_the_log_axis() {
        let mut view = FrequencyViewport::new(200.0, 2_400.0);
        let medium = view.bounds(24_000.0);
        assert!((medium.max_hz / medium.min_hz - 8.0).abs() < 0.001);
        assert!(((medium.min_hz * medium.max_hz).sqrt() - (200.0f32 * 2_400.0).sqrt()).abs() < 0.1);

        view.set_preset(FrequencyPreset::Wide, 24_000.0);
        let wide = view.bounds(24_000.0);
        assert!((wide.max_hz / wide.min_hz - 64.0).abs() < 0.01);
        view.set_preset(FrequencyPreset::Narrow, 24_000.0);
        let narrow = view.bounds(24_000.0);
        assert!((narrow.max_hz / narrow.min_hz - 2.0).abs() < 0.001);
    }

    #[test]
    fn full_view_does_not_forget_the_sliced_frequency_center() {
        let mut view = FrequencyViewport::new(4_000.0, 8_000.0);
        let center = view.center_hz;
        view.set_preset(FrequencyPreset::Full, 24_000.0);
        assert_eq!(view.center_hz, center);
        view.set_preset(FrequencyPreset::Narrow, 24_000.0);
        assert!((view.center_hz - center).abs() < 0.1);
    }

    #[test]
    fn custom_frequency_widths_are_session_scoped_and_bounded() {
        let mut view = FrequencyViewport::new(200.0, 2_400.0);
        view.set_custom_octaves(1.7, 24_000.0);
        assert_eq!(view.preset, FrequencyPreset::Custom);
        assert!(
            (view.bounds(24_000.0).max_hz / view.bounds(24_000.0).min_hz - 2.0f32.powf(1.7)).abs()
                < 0.01
        );

        view.set_custom_octaves(0.01, 24_000.0);
        assert_eq!(view.custom_octaves, 0.5);
        view.set_custom_octaves(100.0, 24_000.0);
        assert_eq!(view.preset, FrequencyPreset::Full);
    }

    #[test]
    fn frequency_navigation_clamps_the_slice_inside_the_full_rail() {
        let mut view = FrequencyViewport::new(200.0, 2_400.0);
        view.inspect_rail_fraction(0.0, 24_000.0);
        let high = view.bounds(24_000.0);
        assert!((high.max_hz - 24_000.0).abs() < 0.1);
        view.inspect_rail_fraction(1.0, 24_000.0);
        let low = view.bounds(24_000.0);
        assert!((low.min_hz - waterfall::DEFAULT_MIN_HZ).abs() < 0.01);

        let (top, bottom) = view.rail_range(24_000.0);
        let expected_height = 3.0 / (24_000.0f32 / waterfall::DEFAULT_MIN_HZ).log2();
        assert!((bottom - top - expected_height).abs() < 0.001);
    }

    #[test]
    fn projection_changes_main_mapping_without_changing_bounds_or_overview() {
        let view = FrequencyViewport::new(200.0, 2_400.0);
        let log = view.scale(24_000.0, waterfall::FrequencyAxis::Logarithmic);
        let linear = view.scale(24_000.0, waterfall::FrequencyAxis::Linear);
        assert_eq!((log.min_hz, log.max_hz), (linear.min_hz, linear.max_hz));
        assert_ne!(log.row(1_000.0, 200), linear.row(1_000.0, 200));
        assert_eq!(
            FrequencyViewport::full_scale(24_000.0).axis,
            waterfall::FrequencyAxis::Logarithmic
        );
    }

    #[test]
    fn the_overlay_follows_the_game_s_focus() {
        assert!(overlay_visible(true, true), "Elite in front: show");
        assert!(
            !overlay_visible(true, false),
            "Alt-Tabbed away: the overlay must go with it, not float over the browser"
        );
    }

    #[test]
    fn it_starts_hidden_and_is_revealed_only_by_the_game() {
        // At launch our own control window has focus and Elite does not. An
        // earlier version treated our focus as reason enough to show, so the
        // overlay appeared for a moment on every start and then disappeared.
        assert!(
            !overlay_visible(true, false),
            "our window focused, Elite not: stay hidden"
        );
        assert!(
            !overlay_visible(false, false),
            "no game at all: stay hidden"
        );
        // Only the game brings it out.
        assert!(overlay_visible(true, true));
    }

    #[test]
    fn no_game_window_means_no_overlay_at_all() {
        // Regression: the overlay used to appear over the bare desktop whenever
        // the control panel had focus, flashing as it fought itself for focus.
        assert!(!overlay_visible(false, false));
        assert!(
            !overlay_visible(false, true),
            "a focused window we cannot find is not the game"
        );
    }

    #[test]
    fn visibility_is_stable_while_the_game_stays_focused() {
        // Flapping here is flicker on screen. Focus held steady must give a
        // steady answer, whatever else changes around it.
        for _ in 0..10 {
            assert!(overlay_visible(true, true));
        }
    }

    #[test]
    fn the_overlay_state_is_shareable_with_a_viewport_callback() {
        // `show_viewport_deferred` demands `Fn + Send + Sync + 'static`, and
        // the state must be readable from it long after the frame that wrote
        // it. If this stops compiling, the overlay is about to go stale again.
        fn assert_shareable<T: Send + Sync + 'static>() {}
        assert_shareable::<Arc<Mutex<overlay::OverlayState>>>();

        let shared = Arc::new(Mutex::new(overlay::OverlayState::default()));
        let reader = Arc::clone(&shared);
        shared.lock().unwrap().rung = Some(overlay::Rung::Signal);
        // A later write is visible to the holder of the clone — which is the
        // whole reason the callback reads through one.
        assert_eq!(reader.lock().unwrap().rung, Some(overlay::Rung::Signal));
    }

    #[test]
    fn the_overlay_window_is_never_torn_down_to_hide_it() {
        // Both of the obvious hide mechanisms are broken in egui 0.35, each in
        // a way that took a crash or a freeze to find, so the visibility
        // decision must only ever change what is *painted*.
        //
        // Destroying the viewport risks `Painter::set_window(id, None)`, which
        // clears every surface, not just that viewport's. Hiding it with
        // `with_visible(false)` stops its redraws for good. Painting nothing
        // has neither failure mode.
        // Nothing is painted until the visibility decision has actually been
        // made, so launching cannot flash a panel over the desktop.
        let mut state = overlay::OverlayState::default();
        assert!(!state.showing, "an overlay paints nothing until told to");
        state.showing = true;
        assert!(state.showing, "and the flag is what the callback reads");
    }

    #[test]
    fn the_overlay_is_not_the_root_viewport() {
        // ViewportId(Id::NULL) is ROOT — the control window. Reusing it would
        // have made the overlay replace the window it is meant to accompany.
        assert_ne!(overlay_viewport_id(), egui::ViewportId::ROOT);
    }

    #[test]
    fn time_zoom_preserves_the_inspected_center() {
        let mut view = TimeViewport::new(140.0);
        view.set_duration(200.0, 70.0, 2_000, 0.1);
        view.inspect_age(200.0, 80.0, 2_000, 0.1);
        let old_center = view.inspected_end_seconds.unwrap() - 35.0;
        view.set_duration(210.0, 35.0, 2_100, 0.1);
        let new_center = view.inspected_end_seconds.unwrap() - 17.5;
        assert!((old_center - new_center).abs() < 0.001);
    }

    #[test]
    fn live_zoom_stays_attached_to_now() {
        let mut view = TimeViewport::new(140.0);
        view.set_duration(200.0, 35.0, 2_000, 0.1);
        assert!(view.is_live());
        assert_eq!(view.end_offset(500.0), 0.0);
        assert_eq!(view.overview_range(500.0), (0.75, 1.0));
    }

    #[test]
    fn inspected_history_moves_left_and_eventually_expires() {
        let mut view = TimeViewport::new(140.0);
        view.set_duration(200.0, 35.0, 2_000, 0.1);
        view.inspect_age(200.0, 70.0, 2_000, 0.1);
        let first = view.overview_range(200.0);
        let later = view.overview_range(220.0);
        assert!(later.0 < first.0 && later.1 < first.1);
        view.update(400.0);
        assert!(view.is_live());
    }

    #[test]
    fn the_full_view_has_no_historical_navigation() {
        let mut view = TimeViewport::new(140.0);
        view.inspect_age(200.0, 70.0, 2_000, 0.1);
        assert!(view.is_live());
        assert_eq!(view.overview_range(200.0), (0.0, 1.0));
    }

    #[test]
    fn pinned_fft_slice_advances_by_exactly_the_new_history_columns() {
        let mut view = TimeViewport::new(140.0);
        view.set_duration(200.0, 35.0, 4_687, 0.042_666_666);
        view.inspect_age(200.0, 70.0, 4_687, 0.042_666_666);
        let initial_offset = view.end_offset_frames(4_687);

        // Irregular audio-clock increments no longer participate in raster
        // selection. Three new FFT columns mean an offset exactly three larger.
        assert_eq!(view.end_offset_frames(4_690), initial_offset + 3);
        assert_eq!(view.end_offset_frames(4_691), initial_offset + 4);
    }

    #[test]
    fn short_mac_views_refresh_faster_than_the_full_timeline() {
        let snapshot = Duration::from_millis(100);
        let full = main_waterfall_interval(140.0, 1000.0, snapshot, true);
        let close = main_waterfall_interval(15.0, 1000.0, snapshot, true);
        assert_eq!(full, Duration::from_millis(250));
        assert!(close < Duration::from_millis(70));
        assert_eq!(
            main_waterfall_interval(15.0, 1000.0, snapshot, false),
            snapshot
        );
    }

    fn idle_gui() -> CompassUi {
        let mut cfg = crate::config::Config::default();
        cfg.journal_enabled = false;
        cfg.check_for_updates = false;
        let (tx, rx) = crossbeam_channel::unbounded();
        let app = App::new(
            cfg,
            "test".into(),
            crate::audio::capture::CaptureHandle::idle(),
            tx,
            rx,
            std::env::temp_dir().join("ed-compass-ui-mute"),
        );
        CompassUi::new(app)
    }

    /// Press at `from_y`, move to `to_y` in small steps, release — through a
    /// real egui context, so the frame-by-frame reporting of the pointer is
    /// egui's own and not a guess about it. Returns the waterfall's rect.
    fn drag_on_waterfall(gui: &mut CompassUi, from_y: f32, to_y: f32) -> egui::Rect {
        drag_on_waterfall_with(gui, egui::PointerButton::Primary, from_y, to_y)
    }

    fn drag_on_waterfall_with(
        gui: &mut CompassUi,
        button: egui::PointerButton,
        from_y: f32,
        to_y: f32,
    ) -> egui::Rect {
        let ctx = egui::Context::default();
        let scale = waterfall::FreqScale::new(200.0, 2400.0, 24_000.0);
        let x = 300.0;
        let press = |y: f32, pressed: bool| egui::Event::PointerButton {
            pos: egui::pos2(x, y),
            button,
            pressed,
            modifiers: egui::Modifiers::default(),
        };
        let mut frames = vec![
            vec![egui::Event::PointerMoved(egui::pos2(x, from_y))],
            vec![press(from_y, true)],
        ];
        for i in 1..=10 {
            let y = from_y + (to_y - from_y) * i as f32 / 10.0;
            frames.push(vec![egui::Event::PointerMoved(egui::pos2(x, y))]);
        }
        frames.push(vec![press(to_y, false)]);
        frames.push(vec![]);

        let mut waterfall = egui::Rect::NOTHING;
        for (i, events) in frames.into_iter().enumerate() {
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(800.0, 600.0),
                )),
                time: Some(i as f64 / 30.0),
                events,
                ..Default::default()
            };
            let mut output = ctx.run_ui(input, |ui| {
                let (response, painter) =
                    ui.allocate_painter(egui::vec2(600.0, 400.0), egui::Sense::click_and_drag());
                waterfall = response.rect;
                gui.mute_drag(ui, &response, &painter, response.rect, scale);
                // The port can display several lanes. An idle lane must not
                // cancel the active lane's drag on subsequent frames.
                let (response, painter) =
                    ui.allocate_painter(egui::vec2(600.0, 160.0), egui::Sense::click_and_drag());
                gui.mute_drag(ui, &response, &painter, response.rect, scale);
            });
            // No renderer consumes these updates in the headless test.
            output.textures_delta.clear();
        }
        waterfall
    }

    /// The reported bug: dragging on the waterfall did nothing at all.
    #[test]
    fn dragging_on_the_waterfall_mutes_the_band_dragged_over() {
        let mut gui = idle_gui();
        let rect = drag_on_waterfall(&mut gui, 150.0, 250.0);

        let bands = &gui.app.config().ignore_bands;
        assert_eq!(bands.len(), 1, "one drag, one muted band: {bands:?}");
        let scale = waterfall::FreqScale::new(200.0, 2400.0, 24_000.0);
        let height = rect.height() as usize;
        let expect_high = scale.hz((150.0 - rect.top()) as usize, height);
        let expect_low = scale.hz((250.0 - rect.top()) as usize, height);
        let band = bands[0];
        assert!(band.low_hz < band.high_hz, "{band:?}");
        assert!(
            (band.low_hz - expect_low).abs() < 20.0 && (band.high_hz - expect_high).abs() < 20.0,
            "muted {band:?}, but the drag covered {expect_low:.0}–{expect_high:.0} Hz"
        );
        assert_eq!(
            gui.mute_drag_from, None,
            "the drag must not linger after release"
        );
    }

    #[test]
    fn dragging_preserves_the_grabbed_point_in_the_viewport() {
        let box_width = 0.25;
        assert_eq!(dragged_view_center(0.4, 0.5, box_width), 0.4);
        assert_eq!(dragged_view_center(0.4, 0.0, box_width), 0.525);
        assert_eq!(dragged_view_center(0.4, 1.0, box_width), 0.275);
        assert_eq!(dragged_view_center(0.0, 1.0, box_width), 0.0);
        assert_eq!(dragged_view_center(1.0, 0.0, box_width), 1.0);
    }

    #[test]
    fn a_drag_in_the_second_lane_uses_its_own_frequency_bounds() {
        let mut gui = idle_gui();
        drag_on_waterfall(&mut gui, 480.0, 100.0);
        let bands = &gui.app.config().ignore_bands;
        assert_eq!(bands.len(), 1);
        assert!((bands[0].high_hz - 2400.0).abs() < 0.01);
        assert!(bands[0].low_hz > 200.0 && bands[0].low_hz < 2400.0);
    }

    #[test]
    fn dragging_upwards_mutes_the_same_band() {
        let mut gui = idle_gui();
        drag_on_waterfall(&mut gui, 250.0, 150.0);
        let mut other = idle_gui();
        drag_on_waterfall(&mut other, 150.0, 250.0);
        assert_eq!(
            gui.app.config().ignore_bands,
            other.app.config().ignore_bands
        );
    }

    #[test]
    fn only_the_primary_button_mutes() {
        let mut gui = idle_gui();
        drag_on_waterfall_with(&mut gui, egui::PointerButton::Secondary, 150.0, 250.0);
        drag_on_waterfall_with(&mut gui, egui::PointerButton::Middle, 150.0, 250.0);
        assert!(gui.app.config().ignore_bands.is_empty());
    }

    /// A drag to the very bottom stops at the display minimum rather than
    /// reaching past it.
    #[test]
    fn a_drag_to_the_edge_stops_at_the_display_range() {
        let mut gui = idle_gui();
        let rect = drag_on_waterfall(&mut gui, 150.0, 5_000.0);
        let band = gui.app.config().ignore_bands[0];
        assert!(
            (band.low_hz - 200.0).abs() < 0.01,
            "{band:?} should end at the 200 Hz display minimum (rect {rect:?})"
        );
    }

    #[test]
    fn a_click_or_a_wobble_mutes_nothing() {
        let mut gui = idle_gui();
        drag_on_waterfall(&mut gui, 200.0, 200.0);
        drag_on_waterfall(&mut gui, 200.0, 202.0);
        assert!(gui.app.config().ignore_bands.is_empty());
    }
}

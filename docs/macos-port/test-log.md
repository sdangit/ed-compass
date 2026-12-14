# macOS port test log

Record observed evidence here. Do not commit copyrighted game recordings,
personal journal contents, CrossOver bottle data, account information, or local
absolute paths. Refer to ignored local artifacts by a descriptive label.

## Environment template

- Date:
- Commit:
- Mac model:
- CPU architecture:
- macOS version:
- Rust version:
- CrossOver version:
- Elite Dangerous version:
- Virtual audio product and version:
- Virtual-device configuration:
- Output/monitor device:
- Probe or app command:

## Phase 0 — device enumeration

Status: **pass**

Baseline environment, 2026-08-23:

- Commit: `e482038` plus uncommitted macOS-port prototype files
- CPU architecture: Apple Silicon (`arm64`)
- macOS: 27.0, build 26A5416b
- Rust: 1.97.1 (Homebrew)
- Audio host: CoreAudio through CPAL 0.18.2
- Virtual audio product: Rogue Amoeba Loopback
- Virtual device: `ED Compass Audio`

Before Loopback was installed, the release probe enumerated one input,
`MacBook Pro Microphone`, with stable ID
`coreaudio:BuiltInMicrophoneDevice`. Its default format was 48 kHz, mono,
32-bit float; CPAL reported 44.1, 48, 88.2, and 96 kHz float configurations.
The probe was not permitted to open it because capture requires an explicit
selector and the physical microphone is irrelevant to the gate.

After Loopback installation, the user created `ED Compass Audio`, routed Brave
Browser into it, and ran the probe's bounded WAV capture. The probe opened the
virtual input and recorded the routed browser audio. Listening to the resulting
temporary WAV confirmed that it contained the expected source audio. This
proves the core path independently of Elite/CrossOver:

```text
application audio -> Loopback virtual input -> Core Audio/CPAL -> Rust -> WAV
```

| Check | Result | Evidence/notes |
|---|---|---|
| Core Audio input enumeration works | Pass | Built-in input and formats reported |
| Missing selector cannot fall back to microphone | Pass | Explicit nonexistent selector failed with an actionable error |
| Virtual device appears as an input | Pass | `ED Compass Audio` was selectable by the probe |
| Identity survives probe restart | Not recorded | Capture reliability did not depend on this; verify before persisting selection in Phase 3 |
| Supported formats are reported | Pass | Loopback negotiated 48 kHz stereo float32 |
| Device opens explicitly | Pass | Bounded capture opened `ED Compass Audio` |
| No physical microphone is selected implicitly | Pass | Capture requires `--device`; no default fallback exists |

## Phase 0 — live capture

Status: **pass**

| Check | Result | Evidence/notes |
|---|---|---|
| Idle behavior is truthful | Not run | |
| Routed application audio changes RMS/peak | Pass | Brave Browser used as the initial source |
| CrossOver/Elite audio changes RMS/peak | Pass in subsequent production tests | Phase 0 first proved routing with Brave; later GUI tests used Elite through CrossOver |
| Player can still hear monitored audio | Pass | Adding an output device to the Loopback configuration enabled concurrent monitoring |
| Bounded WAV is recognizable | Pass | Temporary WAV contained the expected Brave audio |
| Duration and frame count agree | Pass, qualitative | Full 30-minute recording played correctly; exact numeric comparison remains available from probe output |
| 30-minute run remains stable | Pass | Entire run recorded successfully |
| CrossOver restart behavior recorded | Pass | Capture remained active and resumed routed audio across the restart |
| Virtual-device removal behavior recorded | Pass | Disabling Loopback stopped capture immediately |

### Phase 0 conclusion

The feasibility gate passes. Loopback provides a usable, monitored, continuous
Core Audio input to the Rust probe. The stream is independent enough of the
source application that restarting CrossOver does not close it. Removing the
virtual device terminates capture promptly, which is safe and observable; the
production backend must turn this into a clear device-lost state and probe for
the same saved device when it becomes available again.

## Phase 1 — signal integrity

Status: **pass for the virtual-input and file-analysis path**

Four Phase 0 WAVs were found in temporary storage and inspected without
modification:

| Recording | Duration | Format | Overall peak | Overall RMS |
|---|---:|---|---:|---:|
| 1 | 30.005 s | 48 kHz, stereo, float32 | -21.91 dBFS | -38.01 dBFS |
| 2 | 30.005 s | 48 kHz, stereo, float32 | -18.35 dBFS | -35.14 dBFS |
| 3 | 1301.547 s | 48 kHz, stereo, float32 | +0.09 dBFS | -29.65 dBFS |
| 4 | 1800.011 s | 48 kHz, stereo, float32 | +0.03 dBFS | -34.97 dBFS |

FFmpeg reported zero NaNs, infinities, or denormal samples in every file and
negligible DC offset. The two long files each contained an isolated float sample
slightly above nominal full scale. Float capture preserves it rather than
clipping it, but the Loopback/source gain should be reduced slightly to leave
headroom in future sessions.

All four files loaded through ED Compass's existing headless `--input` path and
exported readable spectrogram PNGs. The 30-second files completed with no
detections, as is plausible for ordinary routed material. The 1301.5-second file
completed with 22 anomaly detections and the 1800-second file with 8; both
reported zero timeline gaps and completed normal periodicity, keying, and
structure analysis. Their exported spectrograms contained coherent audio
features separated by truthful silent regions rather than malformed or stale
sample patterns.

| Check | Result | Evidence/notes |
|---|---|---|
| Existing file-input path accepts probe WAV | Pass | All four completed offline analysis |
| Spectrogram is credible | Pass | Both long exports were visually inspected |
| No clipping or DC-offset concern | Conditional pass | Negligible DC; isolated samples at +0.03/+0.09 dBFS suggest lowering source gain |
| No repeated/stale buffers | Pass | Long spectrograms and playback show changing audio and genuine silence |
| Channel mapping is understood | Pass | Stereo interleaved float32 throughout |
| Audio/journal latency measured | Deferred | Required when real journal correlation is exercised in Phase 4 |

### Phase 1 conclusion

The probe's native output is directly consumable by the existing ED Compass
file loader and analysis engine. Sample representation, duration, channel layout,
and spectral content are suitable for integration. The small headroom issue is
a Loopback/source configuration recommendation, not a blocker. A known-signal
round trip can later strengthen detector validation, but the existing repository
acceptance tests already cover detector behavior independently of Core Audio.

## Regression baseline

On 2026-08-23, before macOS-port implementation, `cargo test --all-targets`
passed on macOS: 407 tests passed, 0 failed.

The isolated Phase 0 probe passed its two unit tests and strict Clippy checks on
2026-08-23. Its release build successfully enumerated the Core Audio host.

## Phase 2 — production live backend

Status: **pass**

The production audio abstraction now has a CPAL/Core Audio backend with exact
device selection, typed sample conversion to interleaved `f32`, bounded
nonblocking delivery, gap reporting, clean stop, and terminal stream-error
handling. WASAPI remains unchanged. macOS never falls back to the default input,
because that could silently open the physical microphone.

On 2026-08-23, `cargo test --all-targets` passed 403 tests and strict Clippy
passed with no warnings. The lower count than the pre-port baseline is expected:
four Windows-only selection tests are now correctly compiled only on Windows,
while two macOS-specific backend tests run on macOS.

The previously authorized Phase 0 probe still enumerated both inputs, including
`ED Compass Audio` at 48 kHz, stereo, float32. The newly built production
executable received an empty Core Audio enumeration and could not open the same
exact ID. This isolates the remaining gate to macOS privacy authorization for
the new executable, not Loopback routing or CPAL generally. Startup permits an
explicit ID to be attempted even when enumeration is withheld, while retaining
the no-default-input safety policy.

The user then ran the production executable directly. It completed the live
headless run with no capture or analysis warning; the only warning concerned
the old native-Windows journal default. This confirms that the selected
Loopback stream reached normal ED Compass runtime initialization. The macOS
journal default was subsequently changed to the standard `Elite Dangerous`
CrossOver bottle beneath the user's `Library/Application Support` directory.

| Check | Result | Evidence/notes |
|---|---|---|
| Production backend compiles | Pass | Native Apple Silicon debug build |
| Unit/regression suite | Pass | 403 passed, 0 failed |
| Strict Clippy | Pass | No warnings |
| Loopback opens in production executable | Pass | Direct user-run completed without a capture error |
| Live runtime state transitions | Pass | Only the unrelated missing-journal warning was emitted |
| Stop and device-loss lifecycle | Pass in subsequent Phase 5 test | Live Loopback removal, waiting, exact-device reattachment, and gap rendering passed |

## Phase 3 — native GUI integration

Status: **pass**

The existing egui device picker now persists changes to the active config file.
An explicit `--device` selection is also saved, making it suitable for the first
Mac launch. New macOS configs prefer the wgpu renderer, which uses Metal through
wgpu. The root window does not request transparency on macOS, the unsupported
overlay control is omitted, and overlay synchronization exits before polling
for a game window or creating a secondary viewport.

The full 404-test suite and strict Clippy pass after these changes.

The user completed those interactive checks on 2026-08-23. The native main
window opened without an overlay window; `ED Compass Audio` appeared in the
picker; live levels and the spectrogram responded to routed audio; the UI stayed
responsive and moved normally between displays; Export produced both audio and
spectrogram output; and a restart without `--device` restored the persisted
selection. All Phase 3 pass criteria are therefore satisfied.

## Phase 4 — journal discovery and correlation

Status: **pass**

On 2026-08-23 the user observed journal-derived information in the bottom area
of the main window while Elite Dangerous was running through CrossOver. This
confirms that the default CrossOver path is readable and that journal polling is
feeding the GUI.

Before the Phase 4 changes, the watcher chose the newest `Journal*.log` and
reduced selected events to current state—system and coordinates, body, music
track, supercruise, game-running state, and the last applied timestamp. Capture
sidecars stored only a snapshot of some of that state, without an event timeline
or source provenance.

The watcher now retains up to 4096 complete, valid journal events. Each retained
record includes its timestamp, event name, raw JSON, source journal filename,
and byte offset. Capture sidecars include the records found around an estimated
audio UTC interval, along with the search window and the explicitly recorded
virtual-route offset. The default offset is zero and is documented as
uncalibrated rather than asserted to be zero. Correlation is assembled when the
post-roll completes so journal actions immediately after an audio event are not
missed.

The main window now exposes the effective journal directory and applies and
persists edits without restarting or disturbing audio. Existing sidecars remain
readable because the new correlation object is optional. A source-offset and
time-window regression test passes; the full suite now contains 405 tests.

The remaining gate is a live experiment: perform a deliberate timestamped
in-game action near a manual or automatic capture, then verify the generated
sidecar references the correct newest journal file, source offset, raw action,
and plausible time separation.

The user completed this live experiment on 2026-08-23 and confirmed every
required field. A deliberate in-game action appeared in the generated capture
sidecar inside `journal_correlation`; the recorded audio interval, route offset,
search window, nearby raw journal event, newest source filename, and byte offset
were all present and correct. Phase 4 passes. The route offset remains explicitly
uncalibrated at zero; measuring its value and variance belongs to Phase 5.

On 2026-08-27, a local 18-file journal corpus supplied for the waterfall-marker
experiment contained 268 fully paired hyperspace `StartJump`/`FSDJump`
sequences. Automated coverage now distinguishes hyperspace starts from
supercruise starts and verifies the UTC/audio-route-offset mapping used by the
display overlays. Live placement against an actual jump remains pending.

The follow-up implementation pairs those boundaries, records intermediate jump
milestones, persists deduplicated observations to an append-only JSONL log, and
uses a robust prior-observation baseline for timing-outlier presentation. Unit
coverage exercises pairing, system context, milestone offsets, the 20-jump
warm-up, the 18/19-second nominal cluster, persistence reload, and outlier
classification. Live bracket alignment and hover presentation remain pending.

The corpus was subsequently expanded to 584 journals covering 25 game builds:
6,189 of 6,193 starts paired cleanly. This exposed three interrupted starts
that were superseded by another `StartJump`; regression coverage now ensures
the tracker closes those incomplete observations instead of manufacturing a
later long-duration pair.

## Phase 5 — reliability and performance

Status: **pass; sleep/wake explicitly deferred**

The Core Audio callback now publishes best-effort cumulative health once per
second without blocking. The GUI shows audio-queue full events and dropped
frames, with a tooltip for callback count, input and delivered frames, largest
callback, and device-gap frames. A full queue still becomes an explicit
timeline gap; telemetry itself may be discarded rather than competing with
audio.

On 2026-08-28, an app left idle overnight became unresponsive on interaction.
A live process sample showed the main thread continuously copying a giant
silence allocation from `AnalysisEngine::push_gap`; the process had reached a
42.8 GB physical footprint. Core Audio had correctly kept its callback
nonblocking and accumulated undelivered callbacks into one gap, but the analysis
consumer then materialized and FFT-processed every missing sample once it woke.

Gap handling now fast-forwards in work bounded by retained history and rolling
model sizes. It preserves the raw-sample timeline, hop-aligned STFT counters and
residual state, spectrogram absolute indices, background warm-up, summary phase,
and channel alignment while resetting event, keying, and Morse continuity.
Regression coverage compares optimized constant-frame advancement with ordinary
updates and drives a 12-hour, eight-channel gap through both the analysis engine
and the real `App::pump` path. The analysis test also verifies fixed retained
history memory and successful processing of new audio after the gap. A repeated
live overnight idle test remains pending.

The 2026-08-28 validation completed with 449 tests passing across all targets,
strict Clippy with warnings denied, an optimized 12-hour/eight-channel recovery
in 0.13 seconds, a successful Apple Silicon package build and signature check,
and a clean `git diff --check`.

The release throughput harness was changed from whole-run pre-rendering to
bounded ten-second batches. Its memory usage no longer scales with simulated
duration. Results on the baseline Apple Silicon Mac:

| Simulation | Wall time | Realtime factor | Approx. one-core cost | Accounted analysis memory |
|---|---:|---:|---:|---:|
| 1 hour, 48 kHz stereo, direction off | 116.77 s | 31x | 3.24% | 34.8 MB |
| 10 min, 48 kHz stereo, direction off | 12.15 s | 49x | 2.02% | 34.8 MB |
| 10 min, 48 kHz 7.1, direction on | 9.77 s | 61x | 1.63% | 227.0 MB |

The one-hour simulation exercised bounded histories, detectors, periodic
folding, and 36,000 UI-rate snapshots. The shorter figures are useful for
configuration comparison; differences at this size include run-to-run noise.
The memory figure covers the PCM ring and spectrogram tiers, not process/runtime
overhead. Direction finding is intentionally off in the supported Mac stereo
configuration.

The reliability matrix closed as follows; deferred entries are not part of the
supported active-session claim:

| Check | Result |
|---|---|
| Extended active Loopback/game session | Pass; no operational problem reported after rebuilt endurance run |
| Multi-hour idle Loopback session | Regression found and bounded fast-forward implemented; 12-hour eight-channel simulation passes, repeated live overnight run pending |
| Queue drops stay at zero in ordinary use | Pass; telemetry showed no reported operational drops |
| CrossOver/game restart | Pass; audio capture remained active across game/CrossOver lifecycle testing |
| Loopback disable/re-enable and automatic attachment | Pass; exact device returned automatically with a truthful gap |
| macOS sleep/wake | Deferred outside the supported active-session use case |
| Minimize, cover, and move between displays | Pass in exercised GUI tests |
| Export/capture during active analysis | Pass for manual and automatic FLAC plus PNG export |
| Journal rotation during capture | Pass in unit and exercised live watcher paths |
| Process CPU and RSS remain bounded | Pass; user found both acceptable after GUI throttling, with stable memory |

### Live endurance observations and follow-up

During the 2026-08-24 live run, ED Compass remained operational while Elite,
CrossOver, and other Loopback sources were active. Disabling Loopback produced
a clear Core Audio `Device disconnected` state; the app stayed open, retried the
exact saved device, attached automatically after it returned, renegotiated 48
kHz stereo, and resumed analysis. Manual and automatic FLAC capture plus PNG
export succeeded during the run. The user subsequently ran the rebuilt binary
for an extended period and reported no further problems.

Activity Monitor showed approximately 60% of one core with Elite running and
38% after Elite quit while Brave continued supplying audio. RSS remained stable
at approximately 560 MB across that comparison. The stability is encouraging,
but both figures exceed the analysis-only baseline and point to presentation,
Metal/shared-GPU accounting, and CrossOver contention as the remaining costs.

Two optimizations follow from that evidence:

- macOS repaints are capped near 15 FPS and full waterfall CPU rebuild/upload
  near 4 FPS; audio capture and analysis cadence are unchanged;
- a reconnect within 30 seconds at the identical stream format preserves the
  analysis engine and inserts the outage as a timeline gap. A longer outage or
  changed format still resets safely.

The prior production build reset the spectrogram on every reattachment. The
new same-format continuity behavior first gained regression coverage, then
received the live disable/re-enable confirmation described below.

Live confirmation subsequently passed: disabling Loopback froze spectrogram
scrolling without closing the app; re-enabling the identical 48 kHz stereo
device preserved the prior image, shifted it left by the measured outage, and
rendered a blank gap for the missing interval. This is the intended truthful
timeline behavior and replaces the former full analysis reset.

Final live review found CPU and memory acceptable after the macOS presentation
throttling. Headless and GUI memory remained stable, queue/drop telemetry found
no reported operational problem, reconnect recovery passed, and capture/export
continued to work under use. Sleep/wake was deliberately not tested because it
is outside the expected session model. It remains an unverified platform edge
case, not a claimed pass and not a blocker for this personal-use port. Phase 5
passes on the exercised requirements.

Renderer comparison on the same Mac found approximately 560 MB in Activity
Monitor with the default wgpu/Metal renderer and approximately 750 MB with
Glow/OpenGL. Glow is therefore rejected as a memory optimization; wgpu remains
the supported Mac default. The difference also confirms that a material part of
the reported footprint belongs to presentation/driver resources rather than
the explicitly accounted analysis buffers.

A subsequent ten-minute headless live run retained Core Audio, journal polling,
and the full analysis/detection pipeline while removing egui and the GPU
presentation path. Activity Monitor fell as low as approximately 3% CPU and
70 MB. This closely matches the release analysis benchmark and rules out audio,
journal correlation, and detector history as the source of the GUI process's
larger footprint. The remaining roughly 490 MB and most GUI-mode CPU belong to
windowing/rendering/driver resources and waterfall presentation. Because the
GUI footprint remained stable during endurance testing, this is overhead rather
than evidence of unbounded application-state growth.

## Phase 6 — first-launch and storage integration

The macOS configuration default now uses
`~/Library/Application Support/ED Compass/config.toml`. A new installation
opens a one-time setup screen pre-filled with the detected `ED Compass Audio`
input, `~/Documents/ED Compass` as the capture library, the discovered
CrossOver journal directory, and System appearance. Confirmation creates
`Captures` and `Exports` below that library. Subsequent manual exports remain a
single immediate action and use timestamped names; no per-export dialog was
introduced. System, Light, and Dark remain selectable after setup. The compact
setup layout and its Continue transition were corrected after live review; the
user confirmed that setup now enters the analyzer without reopening or hanging
the already-active Core Audio device. The full suite contains 407 tests,
including a regression for retaining that active stream.

The repeatable `packaging/macos/package.sh` flow subsequently produced
`dist/ED Compass.app` for Apple Silicon. The bundle reports version 0.4.5 and
identifier `com.edcompass.ed-compass`, contains the original icon, standard
About-panel attribution, MIT license, and the virtual-audio input purpose
string, and passes strict code-signature verification with an ad-hoc local
signature. Launch Services opened this exact bundle and its arm64 process
remained running, validating Finder-style startup and working-directory
independence.

The user completed the final bundle review on 2026-08-24: **About ED Compass**
was present, live Loopback audio analysis worked, manual captures and
spectrogram exports were written successfully, and CrossOver journal access
showed the expected current context. The local Apple Silicon package gate
therefore passes. Developer ID signing, notarization, broader architecture and
OS support, and publication remain separate distribution decisions.

## 2026-08-25 — waterfall experiment endurance profile

After roughly two hours of live Elite/Loopback use on the multichannel
waterfall experiment, the process remained bounded at about 1.2 GB RSS and
roughly 30–36% of one CPU core. `vmmap` attributed most of the footprint to the
expected multichannel analysis histories plus Metal/graphics allocations; the
process had peaked near 1.9 GB, consistent with the already-recorded synchronous
capture/export buffer debt, but there was no evidence of continuing growth.

A 15-second stack sample attributed about 16% of one core to repeated waterfall
rasterization and about 2% to repeated long-term periodicity derivation. The
follow-up changes therefore leave a pinned historical main viewport cached
until its view, display options, or layout changes, and derive periodicity only
when the one-Hz long-term tier gains a row. Live views, overview strips,
detector overlays, and analysis cadence remain active.

The intrusive stack sample itself suspended the process long enough for Core
Audio to tear down its AUHAL stream. This exposed a recovery case that ordinary
Loopback disable/re-enable testing had not: CPAL can lose all input callbacks
without promptly reporting another stream error. The Mac capture worker now
uses a lock-free callback heartbeat, declares a stream dead after three seconds
without callbacks, and retries the exact configured device through the existing
reconnect path. Stream format is announced only after Core Audio accepts the
replacement stream. This recovery and the profile-derived optimizations require
a fresh live endurance/reconnect confirmation; the automated validation result
is recorded with the experiment commit.

The same review found and corrected an unrelated pre-existing detector bug:
the prior Landscape state was captured after assigning the new state, making
its rising edge impossible and preventing Landscape alone from initiating its
intended automatic capture.

## 2026-08-28 — selectable frequency projection

The experimental main waterfall now switches between Logarithmic and Linear
post-FFT projection while its combined full-spectrum overview and canonical PNG
export remain logarithmic. One shared invertible scale drives raster rows,
frequency ticks, annotations, and mute gestures. Named view presets retain the
projection; legacy schema-1 preset files without that additive field load as
Logarithmic.

Automated coverage verifies equal-Hz linear placement, logarithmic defaults and
reference ticks, inverse mapping, physical-band stability, the overview's fixed
projection, precise fractional-kilohertz labels, preset round-trip, and legacy
preset migration. Validation completed with all 453 tests passing across all
targets, strict Clippy with warnings denied, a successful Apple Silicon package
and signature check, and a clean `git diff --check`. Live UI review remains
pending.

## 2026-08-28 — Settings and last-used startup view

The first Settings implementation groups General, Audio, Waterfall, Journal,
Detection, and read-only Storage information. On macOS it is a separate compact
window opened by the conventional **ED Compass > Settings…** item or Command-,;
the main analyzer no longer carries a Settings button or gets blocked by an
in-window modal. Apply validates and saves the draft before mutating live
subsystems; Cancel or closing the window discards it. Direction-finding changes
retain their explicit history-loss warning, journal source or route-offset
changes reset timestamp projections, and an independently failing audio-device
switch is reported without claiming that already-saved settings were rolled
back.

A graceful exit now saves the last-used time span, physical frequency bounds,
projection, channel presentation, and Raw/Excess choice. Startup restores those
display choices at the live edge and deliberately does not restore historical
position. Coverage verifies settings persistence, last-view round-trip, atomic
validation failure, and stable channel-view storage keys. Validation completed
with all 455 tests passing across all targets, strict Clippy with warnings
denied, and a successful Apple Silicon package and signature check. Live dialog,
restart, device-switch, journal-marker, and direction-relearn smoke testing
remain pending.

## 2026-08-28 — waterfall palette experiment

Settings now persists one global ED Compass, Inferno, Viridis, or Grayscale
colour ramp with a visual preview. The selected lookup table is applied after
normalization to overview, main/channel, Windows overlay, and export rasters;
semantic overlays retain their established colours. Tests cover stable storage
keys, safe legacy/unknown fallback, clamping, grayscale values, and distinct
ramp output. Validation completed with all 456 tests passing across all targets,
strict Clippy with warnings denied, and a successful Apple Silicon package and
signature check. Live palette comparison and export inspection remain pending.

## 2026-10-14 — experiment checkpoint review

The owner confirmed that the requested live checks had already been performed:
Settings/Command-,, restart restoration, presets and palettes, PNG export,
jump markers, Loopback reconnect, and overnight idle recovery. This confirmation
supersedes the earlier pending-live-review notes for this checkpoint; the exact
test dates and individual observations were not recorded in this session.

The pre-commit review found a release-only defect in the bounded gap path:
secondary analysis and display STFT streams advanced inside `debug_assert_eq!`,
so optimized builds omitted those state changes. Advancement now runs outside
the assertions. A new regression checks every stream immediately after a gap
and after resumed audio, with direction finding both enabled and disabled. It
failed against the old code in release mode and passes with the correction.
This last correction received automated validation, not a new live run.

Final local validation passed:

- `cargo test --all-targets`: 457 tests, no failures;
- `cargo test --release --lib gap_keeps_every_stft_stream_aligned_in_both_direction_modes`;
- `cargo clippy --all-targets -- -D warnings`;
- `cargo fmt --all -- --check` and `git diff --check`;
- `packaging/macos/package.sh`, including Apple Silicon verification, plist
  validation, ad-hoc signing, and signature verification.

This is a stopping point on `experiment/waterfall-appearance`. Epoch-folding
stalls and steady waterfall-rendering cost remain documented follow-up work in
[`performance-investigation.md`](performance-investigation.md), rather than
resolved performance claims. Windows CI has not been run in this local session.
The temporary journal corpus stays local under the ignored `tmp/` directory.

## 2026-10-14 — upstream v0.5.0 synchronization

Fetched upstream and fast-forwarded `main` from `2e866d2` to `124e9e7`, an
exact mirror of `upstream/main`. Merged that history into `macos-port` before
integrating the separate `experiment/waterfall-appearance` checkpoint.

The merge brings upstream's v0.4.9/v0.5.0 direction-coherence correction,
Landscape recognition from folded periods and whole period multiples, and
restriction of SIGNAL to named detections. Conflicts were resolved by retaining
the Mac branch's complete per-channel deinterleaving buffers and the saved
previous Landscape state needed for automatic capture on a rising edge, while
also retaining upstream's new raw-power accumulators and folded-period path.
The README keeps the personal-use Mac scope alongside upstream's beta status;
pre-1.0 maintenance wording replaces the now-stale upstream alpha description.
The Mac support, signing, and distribution policy has not changed.

Local validation passed all 433 tests across all targets, strict Clippy with
warnings denied, formatting, `git diff --check`, and
`packaging/macos/package.sh`. The resulting v0.5.0 Apple Silicon bundle passed
plist and strict ad-hoc-signature verification and includes the MIT license.
The experiment checkpoint remains separate and has a larger test suite.

The owner will perform the requested fresh live smoke test of bundled launch,
Loopback analysis, capture/PNG export, journal context, and reconnect. Its result
is pending; the earlier experiment's live confirmation does not validate these
new upstream changes.

## 2026-10-14 — waterfall appearance integration

Merged `experiment/waterfall-appearance` at `1371f49` into the synchronized
v0.5.0 `macos-port` history. The only textual conflict was this log; both
branches' evidence was retained. The prior upstream synchronization passed
both Windows and Apple Silicon CI before this integration.

Semantic review identified one interaction between upstream's coherence fix
and the experiment's bounded gap recovery: the new smoothed raw-channel power
accumulators also need to reset when the cross-spectrum resets. Both now clear
on a gap. The stereo gap regression enables direction finding, verifies that
real audio populates those accumulators, checks their reset, and then resumes
audio. The Landscape rising-edge fix, folded-period recognition, named SIGNAL
classification, per-channel histories, and release-mode STFT advancement remain
present in the combined source.

Local validation passed all 462 tests across all targets, the five release-mode
gap regressions (`cargo test --release --lib gap_`), strict Clippy with warnings
denied, formatting, and `git diff --check`. The packaging script rebuilt the
combined v0.5.0 Apple Silicon app, validated its plist and ad-hoc signature, and
preserved the MIT license. No release was created.

The owner has agreed to test the updated bundle. A fresh live result for this
combined build is still pending: bundled launch, Settings and startup view,
presets/palettes, Loopback analysis and reconnect, capture/PNG export, and
journal context/timing. The earlier experimental checkpoint's live-test
confirmation remains evidence for that checkpoint, not a new test of this merge.
The folding/rendering performance follow-ups remain open.

## 2026-10-29 — upstream v0.6.1 synchronization

Fetched upstream and fast-forwarded `main` from `124e9e7` to `a78f35f`, exactly
matching `upstream/main`, then pushed that mirror to `origin/main`. Merged the
complete upstream history into `macos-port` without rebasing or cherry-picking.
The four upstream commits add the Windows installer updater, Windows 11
per-program audio capture, run logging, and v0.6.1 installer fixes.

Conflicts in startup, device selection, configuration, and the UI were resolved
by retaining both upstream's Windows behavior and the Mac integration's exact
Core Audio input rule, first-launch setup, native Settings, saved views,
presets, palettes, and journal correlation. The reconnect path retains
upstream's fix to replace the sender as well as the receiver after switching
devices. The Mac updater is explicitly inactive: upstream's Windows releases
must not replace or be offered as updates to this personal Mac build. The
updater marker uses the actual configuration directory when one is supplied.
The shared log lives beside that configuration and retains the previous run.
MIT licensing, original attribution, Mac packaging, and release policy remain
unchanged; no release or tag was created.

Regression coverage verifies that the program-aware resolver still refuses
missing, output, and program sources on macOS, and that non-Windows builds do
not start a Windows release check. Windows program-selection regressions also
run against the pure Windows selection helper on the Mac.

Local validation used Rust 1.99.1. `cargo test --all-targets` passed all 477
tests, and strict Clippy with warnings denied passed. An earlier sandboxed run
could not write the existing Application Support writability probe; the full
suite passed with native filesystem access. Formatting and `git diff --check`
passed. `packaging/macos/package.sh` built the v0.6.1 arm64 bundle and verified
its plist and ad-hoc signature; its bundled license matches the root `LICENSE`.
The bundled executable completed a 60-second synthetic Landscape pipeline run
with capture and PNG output. Two short synthetic restarts with an explicit
info-level logging filter verified the current and previous-run logs (the
session's inherited `RUST_LOG=warn` otherwise suppresses routine run messages).

The owner confirmed that the fresh live smoke test worked on this merged
v0.6.1 bundle, covering the requested launch/Settings, Loopback analysis,
device-switch and disable/re-enable reconnect, capture/PNG export, and journal
context checks. Individual observations were not recorded. Automated bundled
runs separately verified the new run log and rotation. This is a fresh
confirmation for the merge, superseding its earlier pending-live-test status.
[CI for integration commit `4d25d66`](https://github.com/sdangit/ed-compass/actions/runs/40988406622)
passed both Windows and Apple Silicon jobs, including the Windows headless
pipeline soak and native Mac package/signature checks. The clean
[`main` mirror's Windows CI](https://github.com/sdangit/ed-compass/actions/runs/40988107979)
also passed at `a78f35f`. The later documentation-only commit recording these
results and the owner's live confirmation skips CI; application code is
unchanged from the validated integration commit.

## 2026-11-13 — upstream v0.6.3 synchronization

Fetched upstream and fast-forwarded `main` from `a78f35f` to `70fae99`, exactly
matching `upstream/main`, then pushed that mirror to `origin/main`. Merged the
complete upstream history into `macos-port` without rewriting published history.
The unintegrated `feature/channel-activity-hints` branch remains at `d32b8dd`;
its feature is not part of this synchronization.

Upstream adds background fold search for the windowed app, quieter Windows
program-capture reconnects, ED-Compass display branding, and installer artwork.
Merge conflicts in engine lifecycle and window sizing preserve Mac first-launch
sizing and same-format reconnect history while enabling background folding on
initial engine creation and rebuild. Review also found that a pre-gap worker
could restore a stale fold after reconnect; gaps now discard its result receiver
without waiting for the worker. A deterministic regression covers both queued
and unfinished results. The new upstream program-selection test uses the
existing Windows selection helper so it remains meaningful on the Mac, whose
actual resolver continues refusing program and output sources.

The existing Mac app bundle name, bundle identifier, settings/capture locations,
native menu, and personal-use packaging policy remain unchanged. Shared UI
headings and window titles adopt upstream's ED-Compass spelling. MIT licensing,
original authorship, and the inactive Mac Windows-release updater are preserved.

Local validation with Rust 1.99.1 passed all 480 tests across all targets,
strict Clippy, formatting, and `git diff --check`. The initial test run exposed
the Windows-picker test assumption and the sandbox's existing Application
Support writability restriction; the corrected full suite passed with native
filesystem access. `packaging/macos/package.sh` built the v0.6.3 arm64 bundle,
validated its plist and ad-hoc signature, and retained a byte-identical MIT
license notice. The bundled executable also completed a 60-second synthetic
Landscape run with a FLAC capture, JSON sidecar, and PNG export under a temporary
configuration and capture directory.

Fresh live validation has been requested for bundled launch/Settings, Loopback
analysis, device disable/re-enable, capture/PNG export, and journal context,
plus responsiveness after several minutes of fold history. The owner confirmed
"manual smoke test completed" for this bundle, with no failures reported.
Individual observations and long-session responsiveness measurements were not
provided. No release or tag was created.

The clean [`main` mirror's CI](https://github.com/sdangit/ed-compass/actions/runs/43542760725)
failed upstream's strict Clippy check under its floating stable toolchain
(Rust 1.100.0): `needless_range_loop` in `src/audio/synthetic.rs:409`.
The mirror is deliberately unchanged so it remains identical to upstream.
The integration branch's pinned Rust 1.98.0 Clippy passed on both platforms.

[CI for integration commit `f8531f2`](https://github.com/sdangit/ed-compass/actions/runs/43542832218)
passed both Windows and Apple Silicon jobs, including the Windows headless
pipeline soak and native Mac packaging, signature checks, and artifact upload.
The follow-up documentation-only commit records these results and the owner's
manual smoke-test confirmation with CI skipped; application code remains the
validated integration commit.

## 2026-11-24 — upstream v0.6.4 synchronization

Fast-forwarded the clean `main` mirror from `70fae99` to `7647987`. The two
upstream commits add v0.6.4 settings persistence, return Windows capture to
the chosen output when it reconnects, and fix the Rust 1.100 Clippy diagnostic
that failed the previous mirror build.

Reconciled the port's Settings window, first-launch setup, and last-view saves
with upstream's field-specific writes. A regression check verifies that applying
Settings and saving the view preserve an unrelated on-disk device selection.
Confirming an already-open input compares the selection with the actual stream
ID, which also handles Windows sessions using a temporary output. macOS still
requires the selected Core Audio input and remembers an explicit `--device`.

Local validation on Rust 1.100.0 passed all 487 tests, strict Clippy, formatting,
and both staged and worktree whitespace checks. Cargo emitted manifest warnings
for `arc-swap` and `winresource` during the Mac build. The packaging script
built the v0.6.4 arm64 bundle and verified its plist and ad-hoc signature. The
bundled MIT notice matched the root license byte for byte.

The bundled executable completed a 60-second headless synthetic Landscape run
using a temporary configuration. It wrote a FLAC capture, JSON sidecar, and
8192 × 568 PNG. A live Mac check of settings across relaunch, Loopback
reattachment, capture/export, and journal context was requested.

The owner confirmed that Raw/Excess persisted after relaunch, Loopback capture
resumed after disable/re-enable, and capture and PNG export worked. For the
20:42 Pacific manual capture, a separate read-only check matched its star
system to the configured game journal. Both the journal and sidecar contained
zero events in the adjusted correlation window. This run verified the location
snapshot and empty-window result. A fresh event-bearing capture was not tested.

The [Windows mirror run](https://github.com/sdangit/ed-compass/actions/runs/45548348473)
passed at `7647987`, including strict Clippy. The
[integration run](https://github.com/sdangit/ed-compass/actions/runs/45548348535)
passed at `1ec26b5` on Windows and Apple Silicon, including the Windows
60-second pipeline soak and the Mac bundle verification and artifact upload.

## 2026-12-03 — upstream README synchronization

Fast-forwarded `main` from `7647987` to `e9687e6` and merged it into
`macos-port` at `117370e`. The four upstream commits add a Patreon link and
badge to the README. The app remains at v0.6.4.

All 487 local tests passed with access to the macOS Application Support
directory. Formatting, strict Clippy, and whitespace checks passed. The
packaging script verified the arm64 bundle and its ad-hoc signature, and the
bundled MIT notice matched the root license. A 60-second headless Landscape
run from the bundle wrote a FLAC capture, JSON sidecar, and PNG export.

The [mirror's Windows check](https://github.com/sdangit/ed-compass/actions/runs/47245637206)
passed at `e9687e6`. Both the Windows and Apple Silicon jobs passed for the
[integration merge](https://github.com/sdangit/ed-compass/actions/runs/47245968395).

## 2026-12-14 — upstream v0.6.5 synchronization

Fast-forwarded `main` from `e9687e6` to `c2da358` and merged it into
`macos-port` at `142f9f6`. The merge preserves explicit Core Audio device
selection and journal timing. A mute drag belongs to the waterfall lane
where it started, so rendering another lane cannot cancel the gesture.
Headless gesture tests skip native menu creation and discard unused egui
texture updates. A regression covers dragging out of the second lane.

All 499 tests passed on Rust 1.100.1, along with formatting, strict Clippy
and whitespace checks. Cargo reported the existing Mac manifest warnings
for `arc-swap` and `winresource`. Packaging verified the arm64 bundle, plist
and ad-hoc signature. The bundled MIT notice matched the root license.

The bundled app completed a 60-second headless Landscape run and produced a
FLAC capture, JSON sidecar and 8192 × 568 PNG. The built-in tightbeam source
alone produced no symbols in either 40-second run. For a positive control,
the same stereo WAV with 15 seconds of silence followed by 25 seconds of
1200/2400 Hz keying was analyzed twice. With identical configuration files,
the unmuted run reported 0.96 confidence and wrote one capture. A saved
1000–2600 Hz band in `muted-bands.toml` suppressed all symbols and captures.

Commit `df6a2a3` moves the fork summary above the upstream README. The
remaining 12,697 bytes matched `main:README.md` exactly. The owner deferred
the live test of bundled launch, Loopback analysis and reconnect, stacked
lane muting, persistence across relaunch, clearing and capture/PNG export
with journal context.

The [mirror Windows job](https://github.com/sdangit/ed-compass/actions/runs/49374716282)
passed at `c2da358`. The [integration run](https://github.com/sdangit/ed-compass/actions/runs/49375402831)
at `df6a2a3` passed Windows, including the headless soak. GitHub cancelled
both Mac attempts before any steps ran because it could not allocate a hosted
arm64 runner. The overall run is red. Native Mac CI and artifact upload
remain unverified for this sync.

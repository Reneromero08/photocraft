//! Window › Timelapse: records a painting session as numbered JPEG frames and renders them into
//! a video with ffmpeg.
//!
//! - A frame is written for every committed document revision (a stroke, a filter, an undo, a
//!   layer edit): `tick` polls `DocState::revision` once per UI frame. With the debounce at 0
//!   (the default) that is one frame per revision. A debounce > 0 waits for that many quiet
//!   seconds before capturing, so a burst coalesces to its last revision ("when I rest"). At most
//!   one frame is in flight; revisions that arrive while it renders are coalesced into the next
//!   capture, so the queue is bounded. The worker renders a copy of the document with every layer
//!   or
//!   group whose name starts with the reference prefix (default `REF_`) hidden, so references
//!   never appear in the video and the real document, its history and its saved state are left
//!   alone.
//! - Frames are flattened and shrunk to the video's size (at most [`VIDEO_MAX_SIDE`] on the long
//!   side) before they're saved, so a long session stays small: about 0.2–0.5 MB a frame.
//! - Frames and `session.json` live in `<document folder>/<document name>_timelapse/`, the same
//!   layout as the PS Timelapse UXP plug-in, so a session resumes across launches (and continues
//!   one started in Photoshop).
//! - Export runs ffmpeg from `PATH` in the background: `full_timelapse.mp4` (every frame at the
//!   playback FPS) and a sped clip fitted to the target length. The workbench settings (resolution,
//!   length, playback FPS, final-frame hold, finished-frame preview, quality, auto-clean) live in
//!   `session.json`; resolution caps the short side and never changes the artboard's ratio.
//!
//! The recorder lives in [`crate::state::UiState::timelapse`]; everything else is in this module.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use craft::behavior::IconId;
use craft::theme::variant::Tone;
use craft::ui::contract::{Props as _, Show as _};
use craft::ui::display::Icon;
use craft::ui::primitives::IconSpec;
use egui::RichText;
use egui::{DragValue, TextEdit, Window};
use photocraft_doc::{DocId, Document, Layer, LayerContent};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::PhotocraftApp;
use crate::theme::Tokens;

const MENU_ID: &str = "window.timelapse";
/// Longest side of the exported video; frames keep the document's full size.
const VIDEO_MAX_SIDE: u32 = 1920;
/// Frames are re-encoded once more by ffmpeg, so 85 loses nothing visible and is about half of 95.
const FRAME_JPEG_QUALITY: u8 = 85;
const LOG_LINES: usize = 40;
/// Painting time pauses after this many quiet seconds, so the clock stops when drawing stops.
const IDLE_SECONDS: Duration = Duration::from_secs(3);

/// `session.json`, field-compatible with the PS Timelapse plug-in. Unknown fields are kept.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SessionFile {
    #[serde(default)]
    session_id: String,
    #[serde(default)]
    created_at: String,
    #[serde(default)]
    frame_count: u32,
    #[serde(default = "default_interval")]
    interval_seconds: u32,
    #[serde(default = "default_tag")]
    reference_tag: String,
    /// Seconds actually spent recording, summed across start/stop cycles. Drives the mini-bar clock.
    #[serde(default)]
    recording_seconds: u64,
    #[serde(default = "default_resolution")]
    export_resolution: String,
    #[serde(default = "default_target_seconds")]
    target_seconds: f32,
    #[serde(default = "default_playback_fps")]
    playback_fps: u32,
    #[serde(default = "default_length_mode")]
    length_mode: String,
    #[serde(default = "default_hold_seconds")]
    hold_seconds: f32,
    #[serde(default = "default_preview_seconds")]
    preview_seconds: f32,
    #[serde(default = "default_quality")]
    quality: String,
    #[serde(default)]
    auto_clean: bool,
    #[serde(default)]
    auto_start: bool,
    #[serde(default)]
    open_after_export: bool,
    #[serde(default = "default_output_mode")]
    output_mode: String,
    #[serde(flatten)]
    other: serde_json::Map<String, Value>,
}

/// 0 = one frame per committed revision (every stroke). >0 = quiet-period debounce in seconds.
fn default_interval() -> u32 {
    0
}

fn default_tag() -> String {
    "REF_".into()
}

/// Resolution caps the video's short side, never upscales, and keeps the artboard's own ratio.
fn default_resolution() -> String {
    "original".into()
}

fn default_target_seconds() -> f32 {
    30.0
}

fn default_playback_fps() -> u32 {
    24
}

/// Krita and Fresco just play the captured frames at the playback FPS; a target length is an
/// explicit speed-up, never a stretch. Natural is therefore the default.
fn default_length_mode() -> String {
    "natural".into()
}

/// Krita and PSFlow both hold the finished piece for a couple of seconds at the end.
fn default_hold_seconds() -> f32 {
    2.0
}

/// Krita's Result Preview and PSFlow's intro both open on the finished image.
fn default_preview_seconds() -> f32 {
    1.0
}

fn default_quality() -> String {
    "standard".into()
}

/// The full clip at playback FPS is the default output: it preserves every captured frame at a
/// constant rate and can be edited later. Sped or both clips are opt-in in the workbench.
fn default_output_mode() -> String {
    "full".into()
}

impl SessionFile {
    fn fresh() -> Self {
        let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
        Self {
            session_id: format!("{}_{:06x}", now.as_millis(), now.subsec_nanos() & 0xff_ffff),
            created_at: format!("{}", now.as_secs()),
            frame_count: 0,
            interval_seconds: default_interval(),
            reference_tag: default_tag(),
            recording_seconds: 0,
            export_resolution: default_resolution(),
            target_seconds: default_target_seconds(),
            playback_fps: default_playback_fps(),
            length_mode: default_length_mode(),
            hold_seconds: default_hold_seconds(),
            preview_seconds: default_preview_seconds(),
            quality: default_quality(),
            auto_clean: false,
            auto_start: false,
            open_after_export: false,
            output_mode: default_output_mode(),
            other: serde_json::Map::new(),
        }
    }
}

/// The document a session records and where its frames go.
struct Attached {
    doc: DocId,
    name: String,
    folder: PathBuf,
    state: SessionFile,
    /// Bytes the session's frames take on disk.
    bytes: u64,
}

/// What a frame worker did.
enum FrameDone {
    /// Wrote the frame: its size in bytes, and what it showed (to compare the next one with).
    Written(u64, Arc<Document>),
    /// Nothing visible changed since the last frame, so none was written.
    Unchanged,
}

/// Where a frame worker leaves its result.
type FrameSlot = Arc<Mutex<Option<Result<FrameDone, String>>>>;

/// Export progress: message, finished, succeeded.
type ExportStatus = Arc<Mutex<(String, bool, bool)>>;

#[derive(Default)]
struct Recorder {
    open: bool,
    expanded: bool,
    workbench_open: bool,
    dev_open: bool,
    /// Editable export settings, owned by the workbench rather than re-read each frame.
    wb: WorkbenchSettings,
    /// The document whose saved session we last checked for the opt-in auto-start setting.
    auto_start_checked: Option<DocId>,
    recording: bool,
    /// Start of the current recording stretch; `None` while stopped.
    record_started: Option<Instant>,
    /// Last committed revision while recording; the clock pauses after a quiet period.
    last_change: Option<Instant>,
    auto_start_setting: bool,
    session: Option<Attached>,
    last_revision: u64,
    /// What the last frame showed (references hidden), to skip frames that would look the same.
    last_frame: Option<Arc<Document>>,
    /// Start of the quiet period for the current unrecorded revision; `None` once captured.
    last_capture: Option<Instant>,
    /// The one frame in flight: its number and the worker's result slot.
    capture: Option<(u32, FrameSlot)>,
    /// An ffmpeg export in progress: message, finished, succeeded.
    export: Option<ExportStatus>,
    /// Clear the attached session after a successful auto-clean export.
    cleanup_pending: bool,
    /// The most recent export folder, for Watch and the completion banner.
    last_export: Option<PathBuf>,
    /// A finished export has already been announced (and maybe opened) this session.
    export_notified: bool,
    /// Settings being edited in the panel (applied to the session on change).
    interval_edit: f32,
    tag_edit: String,
    log: Vec<String>,
    /// Take a frame as soon as no other is being written (Capture Frame Now, recording start).
    pending_capture: bool,
}

/// The app's recorder: shared by clones of the UI state, never saved with it, and equal to any
/// other (it's not part of the state that's compared or restored).
#[derive(Clone, Default)]
pub struct Timelapse(Arc<Mutex<Recorder>>);

impl Timelapse {
    fn handle(app: &PhotocraftApp) -> Arc<Mutex<Recorder>> {
        app.ui.timelapse.0.clone()
    }
}

impl std::fmt::Debug for Timelapse {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Timelapse")
    }
}

impl PartialEq for Timelapse {
    fn eq(&self, _: &Self) -> bool {
        true
    }
}

fn lock_status(s: &Mutex<(String, bool, bool)>) -> std::sync::MutexGuard<'_, (String, bool, bool)> {
    s.lock().unwrap_or_else(PoisonError::into_inner)
}

fn lock(r: &Mutex<Recorder>) -> std::sync::MutexGuard<'_, Recorder> {
    r.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The workbench's own editable copy of the export settings. It must not be re-read from the
/// session every frame: before the first capture there is no session, and edits would snap back.
#[derive(Clone)]
struct WorkbenchSettings {
    resolution: String,
    length_mode: String,
    target: f32,
    fps: u32,
    hold: f32,
    preview: f32,
    quality: String,
    auto_clean: bool,
    open_after_export: bool,
    output_mode: String,
}

impl Default for WorkbenchSettings {
    fn default() -> Self {
        Self {
            resolution: default_resolution(),
            length_mode: default_length_mode(),
            target: default_target_seconds(),
            fps: default_playback_fps(),
            hold: default_hold_seconds(),
            preview: default_preview_seconds(),
            quality: default_quality(),
            auto_clean: false,
            open_after_export: false,
            output_mode: default_output_mode(),
        }
    }
}

impl Recorder {
    /// Open the workbench, seeded from the session only once, at open time.
    fn open_workbench(&mut self) {
        if let Some(s) = &self.session {
            self.wb = WorkbenchSettings {
                resolution: s.state.export_resolution.clone(),
                length_mode: s.state.length_mode.clone(),
                target: s.state.target_seconds,
                fps: s.state.playback_fps,
                hold: s.state.hold_seconds,
                preview: s.state.preview_seconds,
                quality: s.state.quality.clone(),
                auto_clean: s.state.auto_clean,
                open_after_export: s.state.open_after_export,
                output_mode: s.state.output_mode.clone(),
            };
        }
        self.workbench_open = true;
    }

    /// Every stop path goes through here so the clock can never keep running after Stop.
    fn stop_recording(&mut self) {
        if let Some(started) = self.record_started.take()
            && let Some(s) = &mut self.session
        {
            s.state.recording_seconds = s.state.recording_seconds.saturating_add(started.elapsed().as_secs());
            if let Err(e) = self.save() {
                self.log(e);
            }
        }
        self.record_started = None;
        self.last_change = None;
        self.recording = false;
    }

    /// Apply the export result once: announce it, optionally open the video, and clean only on
    /// success. The pending flags clear either way so a later export cannot inherit them.
    fn finish_export(&mut self, app: &PhotocraftApp) {
        if !self.export.as_ref().is_some_and(|e| lock_status(e).1) {
            return;
        }
        let ok = self.export.as_ref().is_some_and(|e| lock_status(e).2);
        if ok && !self.export_notified {
            self.export_notified = true;
            let open = self.session.as_ref().is_some_and(|s| s.state.open_after_export);
            if open && let Some(folder) = &self.last_export {
                let video = self.last_export.as_ref().unwrap_or(folder).join("full_timelapse.mp4").to_string_lossy().into_owned();
                if let Some(open_url) = &app.services.open_url && let Err(e) = open_url(&video) {
                    self.log(crate::i18n::fmt(tl!("Could not open the video: {error}"), &[("error", &e)]));
                }
            }
        }
        if self.cleanup_pending {
            self.cleanup_pending = false;
            if ok {
                self.session = None;
                self.last_frame = None;
                self.stop_recording();
                self.log(tl!("Frames cleaned after export."));
            }
        }
    }

    fn log(&mut self, msg: impl Into<String>) {
        let secs = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs();
        let (h, m, s) = ((secs / 3600) % 24, (secs / 60) % 60, secs % 60);
        self.log.insert(0, format!("[{h:02}:{m:02}:{s:02} UTC] {}", msg.into()));
        self.log.truncate(LOG_LINES);
    }

    /// Attach to the active document, loading or starting its session folder.
    fn attach(&mut self, app: &PhotocraftApp) -> Result<(), String> {
        let st = app.session.active().ok_or_else(|| tl!("No document is open.").to_string())?;
        if self.session.as_ref().is_some_and(|s| s.doc == st.doc.id) {
            return Ok(());
        }
        let path = st.path.as_deref().ok_or_else(|| tl!("Save the document first: frames are stored next to its file.").to_string())?;
        let (folder, name) = session_folder(Path::new(path)).ok_or_else(|| tl!("Could not work out a folder next to the document.").to_string())?;
        std::fs::create_dir_all(&folder).map_err(|e| crate::i18n::fmt(tl!("Could not create {folder}: {error}"), &[("folder", &folder.display().to_string()), ("error", &e.to_string())]))?;
        let file = folder.join("session.json");
        let mut state = match std::fs::read_to_string(&file) {
            Ok(text) => serde_json::from_str::<SessionFile>(&text).map_err(|e| crate::i18n::fmt(tl!("session.json is unreadable ({error}); move it aside to start over."), &[("error", &e.to_string())]))?,
            Err(_) => SessionFile::fresh(),
        };
        // Never overwrite frames a stale count doesn't know about.
        state.frame_count = state.frame_count.max(highest_frame(&folder));
        let resumed = state.frame_count;
        self.interval_edit = state.interval_seconds as f32;
        self.tag_edit = state.reference_tag.clone();
        self.auto_start_setting = state.auto_start;
        let bytes = frames_bytes(&folder);
        self.session = Some(Attached { doc: st.doc.id, name, folder, state, bytes });
        self.last_revision = st.revision;
        self.last_frame = None;
        self.last_capture = None;
        self.record_started = None;
        self.last_change = None;
        self.save()?;
        self.log(if resumed > 0 {
            crate::i18n::fmt(tl!("Resumed session: {count} frame(s) already captured."), &[("count", &resumed.to_string())])
        } else {
            tl!("Started a new timelapse session.").to_string()
        });
        Ok(())
    }

    fn save(&self) -> Result<(), String> {
        let Some(s) = &self.session else { return Ok(()) };
        let text = serde_json::to_string_pretty(&s.state).map_err(|e| e.to_string())?;
        std::fs::write(s.folder.join("session.json"), text).map_err(|e| crate::i18n::fmt(tl!("Could not write session.json: {error}"), &[("error", &e.to_string())]))
    }

    fn set_recording(&mut self, app: &PhotocraftApp, on: bool) {
        if on == self.recording {
            return;
        }
        if on {
            if let Err(e) = self.attach(app) {
                self.log(crate::i18n::fmt(tl!("Cannot start: {error}"), &[("error", &e)]));
                return;
            }
            self.recording = true;
            self.record_started = Some(Instant::now());
            self.last_change = Some(Instant::now());
            // The first frame shows where the session (re)starts.
            self.pending_capture = true;
            self.log(tl!("Recording started."));
        } else {
            self.stop_recording();
            self.log(tl!("Recording stopped."));
        }
    }

    /// Collect a finished frame, then record the latest revision when its quiet period is over.
    fn tick(&mut self, app: &PhotocraftApp, ctx: &egui::Context, force: bool) {
        // The clock follows painting, not recording wall time: a quiet period pauses it. Whole
        // seconds are banked so a crash does not lose them.
        if self.recording && let Some(started) = self.record_started {
            let idle = self.last_change.map_or(true, |t| t.elapsed() > IDLE_SECONDS);
            let secs = started.elapsed().as_secs();
            if idle || secs >= 1 {
                if let Some(s) = &mut self.session {
                    s.state.recording_seconds = s.state.recording_seconds.saturating_add(secs);
                }
                self.record_started = if idle { None } else { Some(started + Duration::from_secs(secs)) };
                if idle {
                    self.last_change = None;
                }
                if let Err(e) = self.save() {
                    self.log(e);
                }
            }
        }
        if let Some((n, slot)) = &self.capture {
            let done = slot.lock().unwrap_or_else(PoisonError::into_inner).take();
            match done {
                None => return,
                Some(result) => {
                    let n = *n;
                    self.capture = None;
                    match result {
                        Ok(FrameDone::Written(size, frame)) => {
                            if let Some(s) = &mut self.session {
                                s.state.frame_count = s.state.frame_count.max(n);
                                s.bytes = s.bytes.saturating_add(size);
                            }
                            self.last_frame = Some(frame);
                            if let Err(e) = self.save() {
                                self.log(e);
                            }
                            self.log(crate::i18n::fmt(tl!("Captured frame {n}."), &[("n", &n.to_string())]));
                        }
                        Ok(FrameDone::Unchanged) => {
                            // The revision was consumed by the capture; don't trigger it again.
                        }
                        Err(e) => self.log(crate::i18n::fmt(tl!("Frame {n} failed: {error}"), &[("n", &n.to_string()), ("error", &e)])),
                    }
                }
            }
        }
        if !self.recording && !force {
            return;
        }
        let Some(session) = &self.session else { return };
        let Some(st) = app.session.documents().iter().find(|d| d.doc.id == session.doc) else {
            self.stop_recording();
            self.session = None;
            self.log(tl!("The recorded document was closed; recording stopped."));
            return;
        };
        if st.revision != self.last_revision {
            let now = Instant::now();
            self.last_change = Some(now);
            if self.record_started.is_none() {
                self.record_started = Some(now);
            }
        }
        let debounce = Duration::from_secs(u64::from(session.state.interval_seconds));
        if !force {
            if st.revision != self.last_revision {
                // A committed edit: (re)start the quiet timer. Bursts coalesce to the last one.
                self.last_capture = Some(Instant::now());
            }
            let Some(changed_at) = self.last_capture else { return };
            let waited = changed_at.elapsed();
            if waited < debounce {
                ctx.request_repaint_after(debounce.saturating_sub(waited));
                return;
            }
            if st.revision == self.last_revision {
                return;
            }
        }
        let n = session.state.frame_count + 1;
        let path = session.folder.join(frame_name(n));
        let tag = session.state.reference_tag.clone();
        let doc = st.doc.clone();
        // A forced frame is always written; a revision-driven one only when the picture changed.
        let previous = if force { None } else { self.last_frame.clone() };
        let slot = Arc::new(Mutex::new(None));
        let shared = slot.clone();
        let repaint = ctx.clone();
        let spawned = std::thread::Builder::new().name("timelapse-frame".into()).spawn(move || {
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| capture_frame(&doc, previous.as_deref(), &tag, &path)))
                .unwrap_or_else(|_| Err(tl!("frame worker panicked").to_string()));
            *shared.lock().unwrap_or_else(PoisonError::into_inner) = Some(result);
            repaint.request_repaint();
        });
        self.last_revision = st.revision;
        self.last_capture = None;
        match spawned {
            Ok(_) => self.capture = Some((n, slot)),
            Err(e) => self.log(crate::i18n::fmt(tl!("Could not start the frame worker: {error}"), &[("error", &e.to_string())])),
        }
    }

    /// The external export workbench and the developer-only log overlay. Neither is a panel body:
    /// the workbench is opened from Window › Export Video… or the mini bar, the overlay by Ctrl+Shift+L.
    fn overlay_windows(&mut self, app: &PhotocraftApp, ctx: &egui::Context) {
        if self.workbench_open {
            let mut resolution = self.wb.resolution.clone();
            let mut length_mode = self.wb.length_mode.clone();
            let mut target = self.wb.target;
            let mut fps = self.wb.fps;
            let mut hold = self.wb.hold;
            let mut preview = self.wb.preview;
            let mut quality = self.wb.quality.clone();
            let mut clean = self.wb.auto_clean;
            let mut open_after = self.wb.open_after_export;
            let mut output_mode = self.wb.output_mode.clone();
            let frames = self.session.as_ref().map_or(0, |s| s.state.frame_count);
            let bytes = self.session.as_ref().map_or(0, |s| s.bytes);
            let exporting = self.export.as_ref().is_some_and(|e| !lock_status(e).1);
            let size = self.session.as_ref().and_then(|s| app.session.documents().iter().find(|d| d.doc.id == s.doc)).map(|d| d.doc.bounds()).map(|b| (b.width().max(1), b.height().max(1)));
            let (w, h) = size.map(|s| video_size(s, &resolution)).unwrap_or((0, 0));
            let mut changed = false;
            let mut do_export = false;
            let mut watch = false;
            let mut reveal = false;
            let mut clean_now = false;
            Window::new(tl!("Export Workbench")).open(&mut self.workbench_open).resizable(false).default_width(340.0).show(ctx, |ui| {
                ui.label(RichText::new(tl!("EXPORT WORKBENCH — external")).strong());
                ui.label(RichText::new(tl!("Not part of the recording panel")).color(egui::Color32::GRAY).size(11.0));
                ui.separator();
                ui.label(RichText::new(crate::i18n::fmt(tl!("Frames: {frames} · {w}×{h} · estimated {size}"), &[
                    ("frames", &frames.to_string()), ("w", &w.to_string()), ("h", &h.to_string()), ("size", &human_size(bytes)),
                ])).size(11.0));
                ui.add_space(4.0);
                let resolution_label = match resolution.as_str() {
                    "720" => tl!("720p"), "1080" => tl!("1080p"), "1440" => tl!("1440p"), _ => tl!("Original"),
                };
                egui::ComboBox::from_label(tl!("Resolution")).selected_text(resolution_label).show_ui(ui, |ui| {
                    for (id, label) in [("original", tl!("Original")), ("720", tl!("720p")), ("1080", tl!("1080p")), ("1440", tl!("1440p"))] {
                        if ui.selectable_value(&mut resolution, id.to_string(), label).changed() {
                            changed = true;
                        }
                    }
                }).response.on_hover_text(tl!("Limits the short side; the artboard's ratio is kept and frames are never enlarged."));
                let mode_label = match length_mode.as_str() {
                    "natural" => tl!("Natural — frames at playback FPS"),
                    "15" => tl!("15 s"),
                    "30" => tl!("30 s"),
                    "60" => tl!("60 s"),
                    _ => tl!("Custom length"),
                };
                egui::ComboBox::from_label(tl!("Length")).selected_text(mode_label).show_ui(ui, |ui| {
                    for (id, label) in [
                        ("natural", tl!("Natural — frames at playback FPS")),
                        ("15", tl!("15 s")),
                        ("30", tl!("30 s")),
                        ("60", tl!("60 s")),
                        ("custom", tl!("Custom length")),
                    ] {
                        if ui.selectable_value(&mut length_mode, id.to_string(), label).changed() {
                            if let Ok(seconds) = id.parse::<f32>() {
                                target = seconds;
                            }
                            changed = true;
                        }
                    }
                }).response.on_hover_text(tl!("Natural plays each frame once at playback FPS; 15/30/60 s only speed frames up, never stretch them."));
                if length_mode != "natural" && length_mode != "15" && length_mode != "30" && length_mode != "60" {
                    ui.horizontal(|ui| {
                        ui.label(tl!("Target length"));
                        if ui.add(DragValue::new(&mut target).range(1.0..=3600.0).suffix("s")).changed() { changed = true; }
                    });
                }
                let rate = (f64::from(frames.max(1)) / f64::from(target.max(0.1))).max(f64::from(fps.max(1)));
                ui.label(RichText::new(crate::i18n::fmt(tl!("{frames} frames at {rate} fps, about {seconds} s"), &[
                    ("frames", &frames.to_string()),
                    ("rate", &format!("{rate:.2}")),
                    ("seconds", &format!("{:.1}", f64::from(frames) / rate)),
                ])).size(11.0));
                ui.horizontal(|ui| {
                    ui.label(tl!("Playback FPS"));
                    if ui.add(DragValue::new(&mut fps).range(1..=60)).on_hover_text(tl!("Frames per second in the video. Raising it makes the clip shorter and smoother.")).changed() { changed = true; }
                });
                ui.horizontal(|ui| {
                    ui.label(tl!("Hold final frame"));
                    if ui.add(DragValue::new(&mut hold).range(0.0..=30.0).suffix("s")).on_hover_text(tl!("Keeps the finished artwork on screen at the end so viewers can see it.")).changed() { changed = true; }
                });
                ui.horizontal(|ui| {
                    ui.label(tl!("Show finished frame first"));
                    if ui.add(DragValue::new(&mut preview).range(0.0..=30.0).suffix("s")).on_hover_text(tl!("Opens the video on the finished artwork before playing the process.")).changed() { changed = true; }
                });
                let quality_label = if quality == "high" { tl!("High") } else { tl!("Standard") };
                egui::ComboBox::from_label(tl!("Quality")).selected_text(quality_label).show_ui(ui, |ui| {
                    if ui.selectable_value(&mut quality, "standard".to_string(), tl!("Standard")).changed() { changed = true; }
                    if ui.selectable_value(&mut quality, "high".to_string(), tl!("High")).changed() { changed = true; }
                }).response.on_hover_text(tl!("H.264 quality: Standard is smaller, High keeps fine lines and gradients."));
                let output_label = match output_mode.as_str() {
                    "sped" => tl!("Sped clip only"), "full" => tl!("Full clip only"), _ => tl!("Both clips"),
                };
                egui::ComboBox::from_label(tl!("Output")).selected_text(output_label).show_ui(ui, |ui| {
                    for (id, label) in [("both", tl!("Both clips")), ("sped", tl!("Sped clip only")), ("full", tl!("Full clip only"))] {
                        if ui.selectable_value(&mut output_mode, id.to_string(), label).changed() { changed = true; }
                    }
                }).response.on_hover_text(tl!("Full plays every frame at playback FPS; sped fits them to the chosen length. Both is the default."));
                if ui.checkbox(&mut open_after, tl!("Open video after export (default: off)")).on_hover_text(tl!("Launch the finished MP4 in the system video player when rendering completes.")).changed() {
                    changed = true;
                }
                if ui.checkbox(&mut clean, tl!("Auto-clean frames after export (default: off)")).on_hover_text(tl!("Delete captured frames after a successful export. Videos are kept.")).changed() {
                    changed = true;
                }
                ui.separator();
                ui.label(RichText::new(tl!("Deferred: trim, exclude frames, speed edit, suggest 15 s.")).size(10.0));
                ui.add_space(4.0);
                ui.add_enabled_ui(!exporting && frames >= 2, |ui| {
                    if ui.button(tl!("Export MP4")).on_hover_text(tl!("Render into a new timestamped folder; earlier exports are never overwritten.")).clicked() { do_export = true; }
                });
                ui.horizontal(|ui| {
                    if ui.button(tl!("Watch")).on_hover_text(tl!("Open the most recent exported video.")).clicked() { watch = true; }
                    if ui.button(tl!("Show video folder")).on_hover_text(tl!("Open the folder holding the exported videos.")).clicked() { reveal = true; }
                    if ui.button(tl!("Clean frames now")).on_hover_text(tl!("Delete captured frames now, keeping any exported videos.")).clicked() { clean_now = true; }
                });
            });
            if changed {
                self.wb = WorkbenchSettings {
                    resolution: resolution.clone(),
                    length_mode: length_mode.clone(),
                    target: target.max(0.1),
                    fps: fps.max(1),
                    hold: hold.max(0.0),
                    preview: preview.max(0.0),
                    quality: quality.clone(),
                    auto_clean: clean,
                    open_after_export: open_after,
                    output_mode: output_mode.clone(),
                };
                if let Some(s) = &mut self.session {
                    s.state.export_resolution = resolution;
                    s.state.length_mode = length_mode;
                    s.state.target_seconds = target.max(0.1);
                    s.state.playback_fps = fps.max(1);
                    s.state.hold_seconds = hold.max(0.0);
                    s.state.preview_seconds = preview.max(0.0);
                    s.state.quality = quality;
                    s.state.auto_clean = clean;
                    s.state.open_after_export = open_after;
                    s.state.output_mode = output_mode;
                }
                if let Err(e) = self.save() { self.log(e); }
            }
            if do_export {
                self.start_export(app);
            }
            let folder = self.session.as_ref().map(|s| s.folder.clone());
            if watch && let Some(folder) = &folder {
                let video = self.last_export.as_ref().unwrap_or(folder).join("full_timelapse.mp4").to_string_lossy().into_owned();
                if let Some(open) = &app.services.open_url && let Err(e) = open(&video) {
                    self.log(crate::i18n::fmt(tl!("Could not open the video: {error}"), &[("error", &e)]));
                }
            }
            if reveal && let Some(folder) = self.last_export.as_ref().or(folder.as_ref()) {
                let folder = folder.to_string_lossy().into_owned();
                if let Some(open) = &app.services.open_url && let Err(e) = open(&folder) {
                    self.log(crate::i18n::fmt(tl!("Could not open the folder: {error}"), &[("error", &e)]));
                }
            }
            if clean_now && let Some(folder) = &folder && let Err(e) = clean_frames(folder) {
                self.log(e);
            }
        }
        if self.dev_open {
            let lines = self.log.clone();
            Window::new("DEV OVERLAY — external").open(&mut self.dev_open).default_width(420.0).show(ctx, |ui| {
                ui.label(RichText::new("DEV OVERLAY — external").strong());
                ui.label(RichText::new("Ctrl+Shift+L · not in the menu").color(egui::Color32::GRAY).size(11.0));
                ui.separator();
                egui::ScrollArea::vertical().auto_shrink([false, true]).show(ui, |ui| {
                    for line in &lines {
                        ui.label(RichText::new(line).size(10.5).monospace());
                    }
                });
            });
        }
    }

    fn start_export(&mut self, app: &PhotocraftApp) {
        if self.export.as_ref().is_some_and(|e| !lock_status(e).1) {
            return;
        }
        let Some(s) = &self.session else {
            self.log(tl!("Start or resume a session first."));
            return;
        };
        let frames = s.state.frame_count;
        if frames < 2 {
            self.log(tl!("Capture at least two frames before exporting."));
            return;
        }
        let size = app.session.documents().iter().find(|d| d.doc.id == s.doc).map(|d| d.doc.bounds()).map(|b| (b.width().max(1), b.height().max(1)));
        let state = &s.state;
        let (w, h) = video_size(size.unwrap_or((VIDEO_MAX_SIDE, VIDEO_MAX_SIDE)), &state.export_resolution);
        let opts = ExportOptions {
            frames,
            width: w,
            height: h,
            playback_fps: state.playback_fps.max(1),
            // Natural mode plays each frame once at the playback FPS — no duplicated frames.
            target_seconds: if state.length_mode == "natural" {
                frames as f32 / state.playback_fps.max(1) as f32
            } else {
                state.target_seconds.max(0.1)
            },
            hold_seconds: state.hold_seconds.max(0.0),
            preview_seconds: state.preview_seconds.max(0.0),
            crf: if state.quality == "high" { 18 } else { 23 },
        };
        let folder = s.folder.clone();
        let auto_clean = state.auto_clean;
        let output_mode = state.output_mode.clone();
        // Each export gets its own folder so re-exporting never overwrites the previous videos.
        let stamp = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_millis();
        let export_folder = folder.join("exports").join(stamp.to_string());
        if let Err(e) = std::fs::create_dir_all(&export_folder) {
            self.log(crate::i18n::fmt(tl!("Could not create the export folder: {error}"), &[("error", &e.to_string())]));
            return;
        }
        let sped_name = opts.sped_name();
        let thread_folder = export_folder.clone();
        let status: ExportStatus = Arc::new(Mutex::new((tl!("Rendering the video…").to_string(), false, false)));
        let shared = status.clone();
        let spawned = std::thread::Builder::new().name("timelapse-export".into()).spawn(move || {
            let set = |msg: String, done: bool, ok: bool| *shared.lock().unwrap_or_else(PoisonError::into_inner) = (msg, done, ok);
            for (out, args) in ffmpeg_jobs(opts, &thread_folder, &output_mode) {
                set(crate::i18n::fmt(tl!("Rendering {out}…"), &[("out", &out)]), false, false);
                if let Err(e) = run_ffmpeg(&folder, &args) {
                    set(crate::i18n::fmt(tl!("{out}: {error}"), &[("out", &out), ("error", &e)]), true, false);
                    return;
                }
            }
            if auto_clean && let Err(e) = clean_frames(&folder) {
                set(crate::i18n::fmt(tl!("Export complete, but frames could not be cleaned: {error}"), &[("error", &e)]), true, true);
                return;
            }
            let folder_display = thread_folder.display().to_string();
            set(crate::i18n::fmt(tl!("Export complete · {sped} in {folder}"), &[("sped", &sped_name), ("folder", &folder_display)]), true, true);
        });
        match spawned {
            Ok(_) => {
                self.cleanup_pending = auto_clean;
                self.export_notified = false;
                self.last_export = Some(export_folder);
                self.log(crate::i18n::fmt(tl!("Exporting {frames} frames at {width}×{height}."), &[("frames", &frames.to_string()), ("width", &w.to_string()), ("height", &h.to_string())]));
                self.export = Some(status);
            }
            Err(e) => self.log(crate::i18n::fmt(tl!("Could not start the export: {error}"), &[("error", &e.to_string())])),
        }
    }
}

/// `<folder>/<stem>_timelapse` for a document saved at `path`, and the document's display name.
fn session_folder(path: &Path) -> Option<(PathBuf, String)> {
    let stem = path.file_stem()?.to_string_lossy().into_owned();
    let parent = path.parent()?;
    Some((parent.join(format!("{stem}_timelapse")), path.file_name()?.to_string_lossy().into_owned()))
}

fn frame_name(n: u32) -> String {
    format!("frame_{n:06}.jpg")
}

/// The highest `frame_NNNNNN.jpg` number in `folder` (0 when there is none).
fn highest_frame(folder: &Path) -> u32 {
    let Ok(entries) = std::fs::read_dir(folder) else { return 0 };
    entries.filter_map(|e| e.ok()).filter_map(|e| e.file_name().to_str()?.strip_prefix("frame_")?.strip_suffix(".jpg")?.parse::<u32>().ok()).max().unwrap_or(0)
}

/// Bytes taken by the `frame_*.jpg` files in `folder`.
fn frames_bytes(folder: &Path) -> u64 {
    let Ok(entries) = std::fs::read_dir(folder) else { return 0 };
    entries
        .filter_map(|e| e.ok())
        .filter(|e| e.file_name().to_str().is_some_and(|n| n.starts_with("frame_") && n.ends_with(".jpg")))
        .filter_map(|e| e.metadata().ok())
        .map(|m| m.len())
        .fold(0, u64::saturating_add)
}

/// `bytes` for people: "840 KB", "148 MB", "2.4 GB".
fn human_size(bytes: u64) -> String {
    let b = bytes as f64;
    if b >= 1e9 {
        format!("{:.1} GB", b / 1e9)
    } else if b >= 1e6 {
        format!("{:.0} MB", b / 1e6)
    } else {
        format!("{:.0} KB", b / 1e3)
    }
}

/// Hide every layer or group whose name starts with `tag` (case-insensitive), at any depth.
fn hide_references(layers: &mut [Layer], tag: &str) -> usize {
    let mut hidden = 0;
    for layer in layers {
        if layer.name.to_uppercase().starts_with(tag) {
            if layer.visible {
                layer.visible = false;
                hidden += 1;
            }
        } else if let LayerContent::Group(g) = &mut layer.content {
            hidden += hide_references(&mut g.children, tag);
        }
    }
    hidden
}

/// The document as one timelapse frame shows it: references hidden.
fn frame_document(doc: &Document, tag: &str) -> Document {
    let mut copy = doc.clone();
    let tag = tag.trim().to_uppercase();
    if !tag.is_empty() {
        hide_references(&mut copy.layers, &tag);
    }
    copy
}

/// `doc` flattened and fitted inside `max_side` pixels (never enlarged), through the same engine
/// commands as Export As, so depth, colour mode and profile are handled as a real export.
fn shrunk(doc: Document, max_side: u32) -> Result<Document, String> {
    let (w, h) = (doc.size.width.max(1), doc.size.height.max(1));
    let mut session = photocraft_engine::Session::new();
    session.add_document(doc, None);
    session.execute("layer.flattenImage", json!({})).map_err(|e| e.to_string())?;
    let scale = f64::from(max_side) / f64::from(w.max(h));
    if scale < 1.0 {
        let fit = |v: u32| (f64::from(v) * scale).round().max(1.0);
        session.execute("image.imageSize", json!({"width": fit(w), "height": fit(h), "resample": "bicubic"})).map_err(|e| e.to_string())?;
    }
    session.active().map(|d| (*d.doc).clone()).ok_or_else(|| tl!("the frame document went missing").to_string())
}

/// Whether two frames would look the same: same canvas and identical layers. Selections, guides,
/// paths and the like live on the document too but never show in a frame.
fn looks_the_same(a: &Document, b: &Document) -> bool {
    a.size == b.size && a.mode == b.mode && a.depth == b.depth && a.icc_profile == b.icc_profile && a.layers == b.layers
}

/// Writes the frame for `doc` unless it would look exactly like `previous`.
fn capture_frame(doc: &Document, previous: Option<&Document>, tag: &str, path: &Path) -> Result<FrameDone, String> {
    let frame = frame_document(doc, tag);
    if previous.is_some_and(|p| looks_the_same(p, &frame)) {
        return Ok(FrameDone::Unchanged);
    }
    let size = write_frame(&frame, path)?;
    Ok(FrameDone::Written(size, Arc::new(frame)))
}

/// Writes one frame (references already hidden) and returns its size in bytes.
fn write_frame(frame: &Document, path: &Path) -> Result<u64, String> {
    let frame = shrunk(frame.clone(), VIDEO_MAX_SIDE)?;
    let mut opts = photocraft_io::ExportOptions::default();
    opts.encode.jpeg_quality = FRAME_JPEG_QUALITY;
    let bytes = photocraft_io::export(&frame, "jpg", &opts).map_err(|e| e.to_string())?.bytes;
    // Write beside the target and rename, so an interrupted write never leaves a broken frame.
    let tmp = path.with_extension("jpg.part");
    std::fs::write(&tmp, &bytes).map_err(|e| crate::i18n::fmt(tl!("write {path}: {error}"), &[("path", &tmp.display().to_string()), ("error", &e.to_string())]))?;
    std::fs::rename(&tmp, path).map_err(|e| crate::i18n::fmt(tl!("rename to {path}: {error}"), &[("path", &path.display().to_string()), ("error", &e.to_string())]))?;
    Ok(bytes.len() as u64)
}

/// Short-side cap of a resolution preset. `original` keeps the old long-side cap in [`VIDEO_MAX_SIDE`].
/// The artboard's own ratio is never changed and the source is never enlarged.
fn short_side_cap(resolution: &str) -> Option<u32> {
    match resolution {
        "720" => Some(720),
        "1080" => Some(1080),
        "1440" => Some(1440),
        _ => None,
    }
}

/// The video frame size: the artboard fitted to `resolution`, never enlarged, even sides (H.264 4:2:0 needs them).
fn video_size((w, h): (u32, u32), resolution: &str) -> (u32, u32) {
    let w = w.max(1);
    let h = h.max(1);
    let mut scale = (f64::from(VIDEO_MAX_SIDE) / f64::from(w.max(h))).min(1.0);
    if let Some(cap) = short_side_cap(resolution) {
        scale = scale.min(f64::from(cap) / f64::from(w.min(h)));
    }
    let even = |v: u32| ((f64::from(v) * scale).round() as u32 / 2 * 2).max(2);
    (even(w), even(h))
}

/// Everything the two ffmpeg runs need. Copied out of the session before the worker starts.
#[derive(Clone, Copy)]
struct ExportOptions {
    frames: u32,
    width: u32,
    height: u32,
    playback_fps: u32,
    target_seconds: f32,
    hold_seconds: f32,
    preview_seconds: f32,
    crf: u32,
}

impl ExportOptions {
    fn last_frame(&self) -> String {
        format!("frame_{:06}.jpg", self.frames)
    }

    fn sped_name(&self) -> String {
        if self.target_seconds < 1.0 {
            "sped_up_natural.mp4".to_string()
        } else {
            format!("sped_up_{}s.mp4", self.target_seconds.round() as u32)
        }
    }
}

/// The two runs: the full clip at playback FPS and the whole session fitted to the target length.
/// A preview of the finished frame is prepended and the final frame is held, both via ffmpeg filters.
fn ffmpeg_jobs(opts: ExportOptions, out_folder: &Path, mode: &str) -> Vec<(String, Vec<String>)> {
    let fit = format!("scale={}:{}:force_original_aspect_ratio=decrease,pad={}:{}:(ow-iw)/2:(oh-ih)/2:white,setsar=1", opts.width, opts.height, opts.width, opts.height);
    let hold = opts.hold_seconds.max(0.0);
    let preview = opts.preview_seconds.max(0.0);
    // Never play slower than the playback FPS: that would duplicate frames and stretch a short
    // drawing into a long, choppy slideshow. A target length can only speed the frames up.
    let sped_rate = (f64::from(opts.frames) / f64::from(opts.target_seconds.max(0.1))).max(f64::from(opts.playback_fps));
    let playback = opts.playback_fps.max(1).to_string();
    let preview_len = format!("{preview:.3}");
    let hold_len = format!("{hold:.3}");
    let last = opts.last_frame();
    let job = |rate: String, pts_rate: f64, extra: Vec<String>, out: &str| {
        let mut args: Vec<String> = ["-y", "-hide_banner", "-loglevel", "error", "-framerate", &rate]
            .iter().map(|s| s.to_string()).collect();
        let mut next_input = 0;
        if preview > 0.0 {
            args.extend(["-loop", "1", "-framerate", &playback, "-t", &preview_len, "-i", &last].iter().map(|s| s.to_string()));
            next_input += 1;
        }
        let main = next_input;
        args.extend(["-i", "frame_%06d.jpg"].iter().map(|s| s.to_string()));
        next_input += 1;
        // `tpad` after `concat` silently emits no extra frames, so the hold is a third explicit
        // input of the same finished frame. Verified: 2 frames + 1 s preview + 2 s hold = 74 frames.
        let tail = (preview > 0.0 && hold > 0.0).then_some(next_input);
        if tail.is_some() {
            args.extend(["-loop", "1", "-framerate", &playback, "-t", &hold_len, "-i", &last].iter().map(|s| s.to_string()));
        }
        if preview > 0.0 {
            // Every stream needs explicit, uniform timestamps: a looped image's PTS makes concat
            // miscompute the duration otherwise.
            let pts = format!("N/({pts_rate:.3}*TB)");
            let mut graph = format!("[0:v]setpts={pts}[prev];[{main}:v]setpts={pts}[main];");
            let (join, count) = if let Some(tail) = tail {
                graph.push_str(&format!("[{tail}:v]setpts={pts}[tail];"));
                ("[prev][main][tail]", 3)
            } else {
                ("[prev][main]", 2)
            };
            let complex = format!("{graph}{join}concat=n={count}:v=1:a=0,{fit}[v]");
            args.extend(["-filter_complex", &complex, "-map", "[v]"].iter().map(|s| s.to_string()));
        } else {
            let vf = if hold > 0.0 { format!("{fit},tpad=stop_mode=clone:stop_duration={hold_len}") } else { fit.clone() };
            args.extend(["-vf", &vf].iter().map(|s| s.to_string()));
        }
        args.extend(["-c:v", "libx264", "-crf", &opts.crf.to_string(), "-pix_fmt", "yuv420p"].iter().map(|s| s.to_string()));
        args.extend(extra);
        args.push(out.to_string());
        args
    };
    let full = job(playback.clone(), f64::from(opts.playback_fps), Vec::new(), &out_folder.join("full_timelapse.mp4").to_string_lossy());
    let sped = job(
        format!("{sped_rate:.3}"),
        sped_rate,
        vec!["-r".to_string(), playback.clone()],
        &out_folder.join(opts.sped_name()).to_string_lossy(),
    );
    match mode {
        "sped" => vec![(opts.sped_name(), sped)],
        "full" => vec![("full_timelapse.mp4".to_string(), full)],
        _ => vec![("full_timelapse.mp4".to_string(), full), (opts.sped_name(), sped)],
    }
}

/// Deletes captured frames and `session.json` after a successful export; keeps the exported videos.
fn clean_frames(folder: &Path) -> Result<(), String> {
    for entry in std::fs::read_dir(folder).map_err(|e| e.to_string())? {
        let entry = entry.map_err(|e| e.to_string())?;
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if (name.starts_with("frame_") && name.ends_with(".jpg")) || name == "session.json" {
            std::fs::remove_file(entry.path()).map_err(|e| e.to_string())?;
        }
    }
    Ok(())
}

fn run_ffmpeg(folder: &Path, args: &[String]) -> Result<(), String> {
    let mut cmd = std::process::Command::new("ffmpeg");
    cmd.args(args).current_dir(folder).stdin(std::process::Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    let out = cmd.output().map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            tl!("ffmpeg was not found. Install it (Windows: winget install ffmpeg, macOS: brew install ffmpeg) and restart PhotoCraft.").to_string()
        } else {
            crate::i18n::fmt(tl!("could not run ffmpeg: {error}"), &[("error", &e.to_string())])
        }
    })?;
    if out.status.success() {
        Ok(())
    } else {
        let err = String::from_utf8_lossy(&out.stderr);
        Err(crate::i18n::fmt(tl!("ffmpeg failed: {output}"), &[("output", err.lines().last().unwrap_or(tl!("no output")).trim())]))
    }
}

// ------------------------------------------------------------------ menu hooks

/// Ids this module owns.
pub fn handles(id: &str) -> bool {
    matches!(id, MENU_ID | "timelapse.exportWorkbench" | "timelapse.devOverlay")
}

pub fn checked(app: &PhotocraftApp, id: &str) -> Option<bool> {
    (id == MENU_ID).then(|| crate::panel_docking::is_checked(app, "timelapse"))
}

/// Window › Timelapse toggles the panel; `{"record": bool}` starts or stops recording,
/// `{"capture": true}` takes a frame now and `{"export": true}` starts the video export (for the
/// control channel; the export's progress shows in the panel).
pub fn menu(app: &mut PhotocraftApp, id: &str, params: &Value) -> Option<Result<Value, String>> {
    if !handles(id) {
        return None;
    }
    let handle = Timelapse::handle(app);
    if id == "timelapse.exportWorkbench" {
        lock(&handle).open_workbench();
        return Some(Ok(json!({"open": true})));
    }
    if id == "timelapse.devOverlay" {
        let mut r = lock(&handle);
        r.dev_open = !r.dev_open;
        let open = r.dev_open;
        return Some(Ok(json!({"open": open})));
    }
    let mut r = lock(&handle);
    if let Some(on) = params.get("record").and_then(Value::as_bool) {
        r.open = true;
        r.set_recording(app, on);
    } else if params.get("capture").and_then(Value::as_bool) == Some(true) {
        if let Err(e) = r.attach(app) {
            return Some(Err(e));
        }
        r.pending_capture = true;
    } else if params.get("export").and_then(Value::as_bool) == Some(true) {
        if let Err(e) = r.attach(app) {
            return Some(Err(e));
        }
        r.open = true;
        r.start_export(app);
    } else {
        // The panel is docked now: the shell's Window › Timelapse row uses `window.panel.timelapse`,
        // and `show` here is only for the control channel.
        let show = params.get("show").and_then(Value::as_bool);
        let shown = crate::panel_docking::show_panel(app, "timelapse", show).unwrap_or(false);
        r.open = shown;
    }
    let frames = r.session.as_ref().map_or(0, |s| s.state.frame_count);
    let elapsed = r.session.as_ref().map_or(0, |s| s.state.recording_seconds)
        + r.record_started.map_or(0, |started| started.elapsed().as_secs());
    Some(Ok(json!({"open": r.open, "recording": r.recording, "frames": frames, "elapsed": elapsed})))
}

// ------------------------------------------------------------------ panel

/// Start a requested frame once the previous one is written.
fn take_pending(r: &mut Recorder, app: &PhotocraftApp, ctx: &egui::Context) {
    if r.pending_capture && r.capture.is_none() {
        r.pending_capture = false;
        r.tick(app, ctx, true);
    }
}


/// Runs the recorder every frame, whether or not its panel is showing.
pub fn tick(app: &mut PhotocraftApp, ctx: &egui::Context) {
    let handle = Timelapse::handle(app);
    let mut r = lock(&handle);
    let active = app.session.active();
    let active_id = active.as_ref().map(|st| st.doc.id);
    if r.auto_start_checked != active_id {
        r.auto_start_checked = active_id;
        let auto = active.as_ref().and_then(|st| st.path.as_deref())
            .and_then(|path| session_folder(Path::new(path))).and_then(|(folder, _)| std::fs::read_to_string(folder.join("session.json")).ok())
            .and_then(|text| serde_json::from_str::<SessionFile>(&text).ok()).is_some_and(|s| s.auto_start);
        if auto {
            r.set_recording(app, true);
        }
    }
    r.tick(app, ctx, false);
    r.finish_export(app);
    take_pending(&mut r, app, ctx);
    let exporting = r.export.as_ref().is_some_and(|e| !lock_status(e).1);
    // The mini-bar clock advances even when no strokes arrive, so it needs repaints while recording.
    if exporting || r.recording || r.capture.is_some() || r.pending_capture {
        ctx.request_repaint_after(Duration::from_millis(250));
    }
    r.overlay_windows(app, ctx);
}

fn section_label(ui: &mut egui::Ui, text: &str) {
    ui.label(RichText::new(text).strong());
}

fn value_field(
    ui: &mut egui::Ui,
    _id: &str,
    value: &mut f32,
    range: std::ops::RangeInclusive<f32>,
    suffix: &str,
    width: f32,
) -> egui::Response {
    ui.add_sized([width, 26.0], DragValue::new(value).range(range).suffix(suffix))
}

fn text_field(ui: &mut egui::Ui, id: egui::Id, value: &mut String, placeholder: &str, width: f32, _mono: bool) -> egui::Response {
    ui.add_sized([width, 26.0], TextEdit::singleline(value).id(id).hint_text(placeholder))
}

fn clock(secs: u64) -> String {
    format!("{:02}:{:02}:{:02}", (secs / 3600) % 24, (secs / 60) % 60, secs % 60)
}

/// Draws the dockable panel body. Recording runs in [`tick`], so closing the panel never stops it.
/// The mini bar is always at the top; expanding keeps it pinned and adds the details below.
pub fn panel(app: &mut PhotocraftApp, ui: &mut egui::Ui) {
    let t = Tokens::get(ui.ctx());
    let handle = Timelapse::handle(app);
    let mut r = lock(&handle);
    let mut toggle = false;
    let mut toggle_expand = false;
    let mut export = false;
    let mut reveal = false;
    let mut watch = false;
    let mut workbench = false;
    let mut settings_changed = false;
    let (name, frames, bytes) = r.session.as_ref().map_or((tl!("no session").to_string(), 0, 0), |s| (s.name.clone(), s.state.frame_count, s.bytes));
    // The clock accumulates only while recording; it stops with the Stop button.
    let elapsed = r.session.as_ref().map_or(0, |s| s.state.recording_seconds)
        + r.record_started.map_or(0, |started| started.elapsed().as_secs());
    let exporting = r.export.as_ref().is_some_and(|e| !lock_status(e).1);
    let errors = r.log.iter().filter(|line| line.contains("failed") || line.contains("Could not") || line.contains("Cannot")).count();
    let status = if r.capture.is_some() { tl!("capturing…") } else if r.recording { tl!("recording") } else { tl!("stopped") };

    // Pinned mini bar. Two rows: the status line gets the full width, and the buttons use the
    // app's icon buttons (a single right-to-left row overlaps in a narrow dock panel).
    ui.vertical(|ui| {
        ui.horizontal(|ui| {
            Icon::new(IconSpec::svg(IconId::new(if r.recording { "circle_filled" } else { "circle" })))
                .tone(if r.recording { Tone::Bad } else { Tone::Neutral })
                .show(ui);
            ui.label(RichText::new(format!("{status} · {frames} · {}", clock(elapsed))).color(t.text_dim));
            if errors > 0
                && craft::ui::buttons::Button::new(format!("{errors}"))
                    .icon(IconSpec::svg(IconId::new("warning")))
                    .show(ui)
                    .clicked()
            {
                r.dev_open = true;
            }
        });
        ui.horizontal(|ui| {
            let (label, painted, icon) = if r.recording { (tl!("Stop"), tl!("Stop"), "pause") } else { (tl!("Start Recording"), tl!("Start"), "play") };
            let start = craft::ui::buttons::Button::new(label).painted(painted).icon(IconSpec::svg(IconId::new(icon))).show(ui);
            if start.response.on_hover_text(tl!("Start recording, or stop it. A frame is saved for each edit while recording.")).clicked() {
                toggle = true;
            }
            ui.add_enabled_ui(!exporting && frames >= 2, |ui| {
                let button = craft::ui::buttons::Button::new(tl!("Export")).icon(IconSpec::svg(IconId::new("image"))).show(ui);
                if button.response.on_hover_text(tl!("Render the videos with the settings from the export workbench.")).clicked() {
                    export = true;
                }
            });
            let (label, icon) = if r.expanded { (tl!("Collapse"), "chevron_up") } else { (tl!("Expand"), "chevron_down") };
            let expand = craft::ui::buttons::Button::new(label).icon(IconSpec::svg(IconId::new(icon))).show(ui);
            if expand.response.on_hover_text(tl!("Show or hide session details and settings.")).clicked() {
                toggle_expand = true;
            }
        });
    });

    if r.expanded {
        ui.separator();
        egui::ScrollArea::vertical().auto_shrink([false, true]).show(ui, |ui| {
        let row = |ui: &mut egui::Ui, label: &str, value: String| {
            ui.horizontal(|ui| {
                ui.label(RichText::new(label).color(t.text_dim));
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| ui.label(RichText::new(value).color(t.text)));
            });
        };
        row(ui, tl!("Document"), name);
        row(ui, tl!("Frames"), if bytes > 0 { crate::i18n::fmt(tl!("{frames} · {size}"), &[("frames", &frames.to_string()), ("size", &human_size(bytes))]) } else { frames.to_string() });
        ui.add_space(6.0);
        section_label(ui, tl!("SETTINGS"));
        let mut auto_start = r.auto_start_setting;
        ui.horizontal(|ui| {
            let interval = ui.push_id("timelapse-interval", |ui| value_field(ui, "timelapse-interval", &mut r.interval_edit, 0.0..=3600.0, "s", 80.0)).inner;
            if interval.on_hover_text(tl!("Minimum quiet seconds before a new frame. 0 = one frame per edit.")).changed() {
                settings_changed = true;
            }
            let tag = text_field(ui, egui::Id::unique("timelapse-ref-tag"), &mut r.tag_edit, "REF_", ui.available_width(), true);
            if tag.on_hover_text(tl!("Layers or groups starting with this prefix are hidden in every frame.")).changed() {
                settings_changed = true;
            }
        });
        let auto = ui.checkbox(&mut auto_start, tl!("Record automatically (default: off)"));
        if auto.on_hover_text(tl!("Start recording when a saved document is opened. Off by default; manual Start is always available.")).changed() {
            r.auto_start_setting = auto_start;
            if let Some(s) = &mut r.session {
                s.state.auto_start = auto_start;
            }
            settings_changed = true;
        }
        ui.add_space(6.0);
        section_label(ui, tl!("EXPORT"));
        ui.horizontal(|ui| {
            let settings_button = craft::ui::buttons::Button::new(tl!("Export settings")).id_salt("timelapse-export-settings").show(ui);
            if settings_button.response.on_hover_text(tl!("Open the external workbench: resolution, length, quality and output files.")).clicked() {
                workbench = true;
            }
            ui.add_enabled_ui(r.session.is_some(), |ui| {
                let folder_button = craft::ui::buttons::Button::new(tl!("Open Frames Folder")).id_salt("timelapse-open-frames").show(ui);
                if folder_button.response.on_hover_text(tl!("Open the folder containing the captured frames and session.json.")).clicked() {
                    reveal = true;
                }
            });
        });
        });
    }

    // Pinned export progress/completion, so "done" is visible without scrolling.
    if let Some(status) = &r.export {
        let (msg, done, ok) = lock_status(status).clone();
        ui.separator();
        ui.vertical(|ui| {
            ui.horizontal(|ui| {
                if done {
                    Icon::new(IconSpec::svg(IconId::new(if ok { "check" } else { "warning" })))
                        .tone(if ok { Tone::Good } else { Tone::Bad })
                        .show(ui);
                }
                ui.label(RichText::new(msg).color(if done && ok { t.text } else { t.text_dim }).size(11.0));
            });
            if done && ok && ui.button(tl!("Watch video")).clicked() {
                watch = true;
            }
        });
    }

    if toggle_expand {
        r.expanded = !r.expanded;
    }
    if settings_changed {
        let tag = r.tag_edit.trim().to_string();
        let interval = r.interval_edit.round().clamp(0.0, 3600.0) as u32;
        if let Some(s) = &mut r.session {
            s.state.interval_seconds = interval;
            s.state.reference_tag = tag;
        }
        if let Err(e) = r.save() {
            r.log(e);
        }
    }
    if toggle {
        let on = !r.recording;
        r.set_recording(app, on);
    }
    take_pending(&mut r, app, ui.ctx());
    if export {
        r.start_export(app);
    }
    if watch && let Some(folder) = &r.last_export {
        let video = folder.join("full_timelapse.mp4").to_string_lossy().into_owned();
        if let Some(open) = &app.services.open_url && let Err(e) = open(&video) {
            r.log(crate::i18n::fmt(tl!("Could not open the video: {error}"), &[("error", &e)]));
        }
    }
    if workbench {
        r.workbench_open = true;
    }
    if reveal && let Some(s) = &r.session {
        let folder = s.folder.to_string_lossy().into_owned();
        let opened = app.services.open_url.as_ref().map(|open| open(&folder));
        if let Some(Err(e)) = opened {
            r.log(crate::i18n::fmt(tl!("Could not open the folder: {error}"), &[("error", &e)]));
        }
    }
}

#[cfg(test)]
mod ui_tests {
    use egui::accesskit::{Role, Toggled};
    use egui::vec2;
    use egui_kittest::Harness;
    use egui_kittest::kittest::{NodeT, Queryable};
    use serde_json::json;

    use super::*;

    fn app() -> Box<PhotocraftApp> {
        let app = PhotocraftApp::new(photocraft_engine::Session::new(), crate::Services::default());
        crate::theme::install_fonts(app.ctx());
        crate::icons::register();
        egui_extras::install_image_loaders(app.ctx());
        app
    }

    #[test]
    fn mini_bar_buttons_do_not_overlap_at_dock_width() {
        let mut h = Harness::builder().with_context(app().ctx().clone()).with_size(vec2(292.0, 160.0)).build_ui_state(
            |ui, app: &mut Box<PhotocraftApp>| crate::timelapse::panel(app, ui),
            app(),
        );
        h.run_steps(3);
        let rect = |label: &str| {
            h.query_all_by_role(Role::Button)
                .find(|n| n.accesskit_node().label().as_deref() == Some(label))
                .unwrap_or_else(|| panic!("no button {label:?}"))
                .rect()
        };
        let start = rect("Start Recording");
        let export = rect("Export");
        let expand = rect("Expand");
        assert!(start.right() <= export.left(), "Start and Export overlap: {start:?} {export:?}");
        assert!(export.right() <= expand.left(), "Export and Expand overlap: {export:?} {expand:?}");
    }

    #[test]
    fn export_settings_and_frames_folder_are_buttons() {
        let mut h = Harness::builder().with_context(app().ctx().clone()).with_size(vec2(292.0, 600.0)).build_ui_state(
            |ui, app: &mut Box<PhotocraftApp>| crate::timelapse::panel(app, ui),
            app(),
        );
        h.run_steps(2);
        h.get_by_role_and_label(Role::Button, "Expand").click();
        h.run_steps(2);
        for label in ["Export settings", "Open Frames Folder"] {
            h.get_by_role_and_label(Role::Button, label);
        }
    }

    #[test]
    fn auto_start_checkbox_survives_frames_without_a_session() {
        let mut h = Harness::builder().with_context(app().ctx().clone()).with_size(vec2(292.0, 600.0)).build_ui_state(
            |ui, app: &mut Box<PhotocraftApp>| crate::timelapse::panel(app, ui),
            app(),
        );
        h.run_steps(2);
        h.get_by_role_and_label(Role::Button, "Expand").click();
        h.run_steps(2);
        let checkbox = h.get_by_role_and_label(Role::CheckBox, "Record automatically (default: off)");
        checkbox.click();
        h.run_steps(3);
        assert!(lock(&Timelapse::handle(h.state())).auto_start_setting, "the toggle must stick without a session");
        assert_eq!(
            h.get_by_role_and_label(Role::CheckBox, "Record automatically (default: off)").accesskit_node().toggled(),
            Some(Toggled::True)
        );
    }

    #[test]
    fn workbench_numbers_survive_frames_without_a_session() {
        let mut h = Harness::builder().with_context(app().ctx().clone()).with_size(vec2(900.0, 700.0)).build_ui_state(
            |ui, app: &mut Box<PhotocraftApp>| {
                let ctx = ui.ctx().clone();
                crate::timelapse::tick(app, &ctx);
                crate::timelapse::panel(app, ui);
            },
            app(),
        );
        h.run_steps(2);
        menu(h.state_mut(), "timelapse.exportWorkbench", &json!({})).unwrap().unwrap();
        h.run_steps(2);
        lock(&Timelapse::handle(h.state())).wb.target = 45.0;
        h.run_steps(4);
        assert_eq!(lock(&Timelapse::handle(h.state())).wb.target, 45.0, "an edit must not snap back");
        h.query_all_by_label("Length").next().unwrap_or_else(|| panic!("workbench has no Length selector"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn named(name: &str, visible: bool) -> Layer {
        let mut l = Layer::new(name, LayerContent::Group(photocraft_doc::Group { children: Vec::new(), expanded: true, artboard: None, frame_stroke: None }));
        l.visible = visible;
        l
    }

    #[test]
    fn references_are_hidden_at_any_depth() {
        let mut group = named("Sketches", true);
        if let LayerContent::Group(g) = &mut group.content {
            g.children = vec![named("ref_pose", true), named("Lines", true)];
        }
        let mut layers = vec![named("REF_photo", true), group, named("Paint", true), named("REF_off", false)];
        assert_eq!(hide_references(&mut layers, "REF_"), 2);
        assert!(!layers[0].visible);
        assert!(layers[2].visible);
        assert!(matches!(&layers[1].content, LayerContent::Group(g) if !g.children[0].visible && g.children[1].visible));
    }

    #[test]
    fn a_frame_leaves_out_the_reference_and_the_document_alone() {
        let mut doc = Document::new("t", photocraft_geom::Size::new(8, 8), photocraft_doc::ColorMode::Rgb, photocraft_doc::SampleType::U8);
        let fmt = doc.pixel_format();
        let solid = |name: &str, rgb: [f32; 3]| {
            let mut layer = Layer::raster(name, fmt);
            let mut px = vec![1.0; fmt.channels()];
            px[..3].copy_from_slice(&rgb);
            if let LayerContent::Raster(s) = &mut layer.content {
                s.fill_rect(doc.bounds(), &px);
            }
            layer
        };
        // Bottom first: the reference sits on top of the paint.
        doc.layers = vec![solid("Paint", [1.0, 0.0, 0.0]), solid("ref_photo", [0.0, 0.0, 1.0])].into();
        let shown = photocraft_compose::flatten(&doc).get(4, 4);
        let frame = photocraft_compose::flatten(&frame_document(&doc, "REF_")).get(4, 4);
        assert_ne!(shown, frame, "the reference covers the paint in the document");
        assert!(frame[0] > 0.9 && frame[2] < 0.1, "frame shows the paint: {frame:?}");
        assert!(doc.layers.iter().all(|l| l.visible), "the document itself is untouched");
    }

    #[test]
    fn frames_are_flattened_and_shrunk_without_the_reference() {
        let mut doc = Document::new("t", photocraft_geom::Size::new(400, 100), photocraft_doc::ColorMode::Rgb, photocraft_doc::SampleType::U16);
        let fmt = doc.pixel_format();
        let solid = |name: &str, rgb: [f32; 3]| {
            let mut layer = Layer::raster(name, fmt);
            let mut px = vec![1.0; fmt.channels()];
            px[..3].copy_from_slice(&rgb);
            if let LayerContent::Raster(s) = &mut layer.content {
                s.fill_rect(doc.bounds(), &px);
            }
            layer
        };
        doc.layers = vec![solid("Paint", [1.0, 0.0, 0.0]), solid("Paint 2", [1.0, 0.0, 0.0]), solid("REF_photo", [0.0, 0.0, 1.0])].into();
        let frame = shrunk(frame_document(&doc, "REF_"), 40).unwrap();
        assert_eq!((frame.size.width, frame.size.height), (40, 10));
        assert_eq!(frame.layers.len(), 1, "flattened");
        let px = photocraft_compose::flatten(&frame).get(20, 5);
        assert!(px[0] > 0.9 && px[2] < 0.1, "the reference stays out: {px:?}");
        let small = Document::new("s", photocraft_geom::Size::new(30, 20), photocraft_doc::ColorMode::Rgb, photocraft_doc::SampleType::U8);
        let kept = shrunk(small, 40).unwrap();
        assert_eq!((kept.size.width, kept.size.height), (30, 20), "never enlarged");
    }

    #[test]
    fn only_a_visible_change_makes_a_new_frame() {
        let mut doc = Document::new("t", photocraft_geom::Size::new(8, 8), photocraft_doc::ColorMode::Rgb, photocraft_doc::SampleType::U8);
        let fmt = doc.pixel_format();
        doc.layers = vec![Layer::raster("Paint", fmt), named("REF_photo", true)].into();
        let dir = std::env::temp_dir().join(format!("photocraft-timelapse-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(frame_name(1));
        let Ok(FrameDone::Written(_, first)) = capture_frame(&doc, None, "REF_", &path) else { panic!("first frame is written") };

        // A selection and hiding the reference change the document, not the picture.
        let mut edited = doc.clone();
        edited.selection = Some(photocraft_raster::Surface::new(fmt));
        edited.layers[1].visible = false;
        assert!(matches!(capture_frame(&edited, Some(&first), "REF_", &path), Ok(FrameDone::Unchanged)));

        // A stroke does.
        if let LayerContent::Raster(s) = &mut edited.layers[0].content {
            s.fill_rect(photocraft_geom::Rect::new(0, 0, 2, 2), &[1.0, 0.0, 0.0, 1.0]);
        }
        assert!(matches!(capture_frame(&edited, Some(&first), "REF_", &path), Ok(FrameDone::Written(..))));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn sizes_read_well() {
        assert_eq!(human_size(840_000), "840 KB");
        assert_eq!(human_size(148_200_000), "148 MB");
        assert_eq!(human_size(2_400_000_000), "2.4 GB");
    }

    #[test]
    fn session_folder_sits_next_to_the_file() {
        let (folder, name) = session_folder(Path::new("C:/art/piece.v2.psd")).unwrap();
        assert_eq!(folder, Path::new("C:/art/piece.v2_timelapse"));
        assert_eq!(name, "piece.v2.psd");
    }

    #[test]
    fn video_size_fits_and_stays_even() {
        assert_eq!(video_size((4000, 3000), "original"), (1920, 1440));
        assert_eq!(video_size((1001, 777), "original"), (1000, 776));
        assert_eq!(video_size((3000, 9000), "original"), (640, 1920));
        // Resolution caps the short side and keeps the artboard's ratio; it never enlarges.
        assert_eq!(video_size((4000, 4000), "720"), (720, 720));
        assert_eq!(video_size((4000, 3000), "1080"), (1440, 1080));
        assert_eq!(video_size((800, 600), "1080"), (800, 600));
    }

    #[test]
    fn reads_a_ps_timelapse_session_and_keeps_its_fields() {
        let text = r#"{"sessionId":"1_abc","createdAt":"2026-01-01T00:00:00Z","frameCount":42,"intervalSeconds":15,"referenceTag":"REF_","lastHistorySignature":"3:Brush:9"}"#;
        let s: SessionFile = serde_json::from_str(text).unwrap();
        assert_eq!((s.frame_count, s.interval_seconds), (42, 15));
        let back = serde_json::to_value(&s).unwrap();
        assert_eq!(back["lastHistorySignature"], "3:Brush:9");
        // Export settings default when an older session has none.
        assert_eq!(s.export_resolution, "original");
        assert_eq!(s.target_seconds, 30.0);
        assert_eq!(s.playback_fps, 24);
        assert_eq!(s.hold_seconds, 2.0);
        assert_eq!(s.preview_seconds, 1.0);
        assert_eq!(s.quality, "standard");
        assert_eq!(s.length_mode, "natural");
        assert_eq!(s.output_mode, "full");
        assert!(!s.open_after_export);
        assert_eq!(s.recording_seconds, 0);
        assert!(!s.auto_clean);
    }

    #[test]
    fn sped_up_job_fits_the_target_length() {
        let opts = ExportOptions {
            frames: 900,
            width: 1920,
            height: 1080,
            playback_fps: 24,
            target_seconds: 30.0,
            hold_seconds: 0.0,
            preview_seconds: 0.0,
            crf: 23,
        };
        let jobs = ffmpeg_jobs(opts, Path::new("."), "both");
        assert_eq!(jobs[1].1[jobs[1].1.iter().position(|a| a == "-framerate").unwrap() + 1], "30.000");
        assert!(jobs[0].1.contains(&"24".to_string()));
        assert_eq!(jobs[1].0, "sped_up_30s.mp4");
    }

    fn attached() -> Attached {
        Attached {
            doc: photocraft_doc::DocId::fresh(),
            name: "test.psd".into(),
            folder: std::env::temp_dir().join(format!("photocraft-tl-stop-{}", std::process::id())),
            state: SessionFile::fresh(),
            bytes: 0,
        }
    }

    #[test]
    fn every_stop_path_banks_time_and_clears_the_clock() {
        let mut r = Recorder::default();
        let dir = tempfile::tempdir().unwrap();
        let mut attached = attached();
        attached.folder = dir.path().to_path_buf();
        r.session = Some(attached);
        r.recording = true;
        r.record_started = Some(Instant::now() - Duration::from_secs(7));
        r.stop_recording();
        assert!(!r.recording);
        assert!(r.record_started.is_none());
        assert!(r.session.as_ref().unwrap().state.recording_seconds >= 7);
    }

    #[test]
    fn a_failed_export_never_inherits_clean_pending() {
        let mut r = Recorder::default();
        r.cleanup_pending = true;
        r.export = Some(Arc::new(Mutex::new(("failed".into(), true, false))));
        let app = PhotocraftApp::new(photocraft_engine::Session::new(), crate::Services::default());
        r.finish_export(&app);
        assert!(!r.cleanup_pending, "the flag must clear even on failure");
        assert!(r.session.is_none());
    }

    #[test]
    fn a_successful_clean_clears_the_session() {
        let mut r = Recorder::default();
        r.cleanup_pending = true;
        r.export = Some(Arc::new(Mutex::new(("done".into(), true, true))));
        r.session = Some(attached());
        let app = PhotocraftApp::new(photocraft_engine::Session::new(), crate::Services::default());
        r.finish_export(&app);
        assert!(!r.cleanup_pending);
        assert!(r.session.is_none());
    }

    #[test]
    fn output_mode_selects_only_the_requested_clips() {
        let opts = ExportOptions {
            frames: 24,
            width: 640,
            height: 640,
            playback_fps: 24,
            target_seconds: 1.0,
            hold_seconds: 0.0,
            preview_seconds: 0.0,
            crf: 23,
        };
        let out = Path::new("exports/1");
        let sped = ffmpeg_jobs(opts, out, "sped");
        assert_eq!(sped.len(), 1);
        assert!(sped[0].1.iter().any(|a| a.contains("sped_up_1s.mp4")));
        let full = ffmpeg_jobs(opts, out, "full");
        assert_eq!(full.len(), 1);
        assert!(full[0].1.iter().any(|a| a.contains("full_timelapse.mp4")));
        assert_eq!(ffmpeg_jobs(opts, out, "both").len(), 2);
    }

    #[test]
    fn a_short_session_is_not_stretched_to_the_target_length() {
        // 12 frames at 24 fps is half a second. A 30 s target must not slow it to 0.4 fps and
        // duplicate every frame; the clip stays natural-length.
        let opts = ExportOptions {
            frames: 12,
            width: 640,
            height: 640,
            playback_fps: 24,
            target_seconds: 30.0,
            hold_seconds: 0.0,
            preview_seconds: 0.0,
            crf: 23,
        };
        let jobs = ffmpeg_jobs(opts, Path::new("."), "both");
        assert_eq!(jobs[1].1[jobs[1].1.iter().position(|a| a == "-framerate").unwrap() + 1], "24.000");
    }

    #[test]
    fn preview_and_hold_are_rendered_by_ffmpeg() {
        let opts = ExportOptions {
            frames: 12,
            width: 640,
            height: 640,
            playback_fps: 24,
            target_seconds: 15.0,
            hold_seconds: 2.0,
            preview_seconds: 1.0,
            crf: 18,
        };
        let jobs = ffmpeg_jobs(opts, Path::new("."), "both");
        let full = &jobs[0].1;
        assert!(full.iter().any(|a| a == "frame_000012.jpg"), "preview is the finished frame");
        assert!(full.iter().any(|a| a.contains("concat=n=3")), "preview, frames and hold are concatenated");
        assert_eq!(full.iter().filter(|a| **a == "frame_000012.jpg").count(), 2, "the finished frame is both preview and hold");
        assert!(full.iter().any(|a| a == "18"), "high quality uses CRF 18");
    }
}

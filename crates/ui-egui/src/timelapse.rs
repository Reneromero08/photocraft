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
//! - Frames and `session.json` live in `<document folder>/<document name>_timelapse/`, beside the
//!   document, so a session resumes across launches.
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
use craft::ui::contract::{Bind, Entry, Props as _, Show as _};
use craft::ui::display::Icon;
use craft::ui::pickers::ComboBox;
use craft::ui::primitives::IconSpec;
use egui::RichText;
use egui::{DragValue, TextEdit, Window};
use photocraft_doc::{DocId, Document, Layer, LayerContent};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::PhotocraftApp;
use crate::theme::Tokens;

const MENU_ID: &str = "window.timelapse";
/// Longest side of a stored frame, large enough for the 1440p short-side preset on a 16:9 artboard.
const VIDEO_MAX_SIDE: u32 = 2560;
/// Frames are re-encoded once more by ffmpeg, so 85 loses nothing visible and is about half of 95.
const FRAME_JPEG_QUALITY: u8 = 85;

/// `session.json`, a stable per-document schema. Unknown fields are kept.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SessionFile {
    #[serde(default)]
    session_id: String,
    /// Document path that owns this session, so two extensions at the same stem don't share frames.
    #[serde(default)]
    doc_path: Option<String>,
    #[serde(default)]
    created_at: String,
    #[serde(default)]
    frame_count: u32,
    /// Stored frame size, fixed at the first capture so a canvas resize can't mix sizes.
    #[serde(default)]
    frame_width: u32,
    #[serde(default)]
    frame_height: u32,
    #[serde(default = "default_interval")]
    interval_seconds: u32,
    #[serde(default = "default_tag")]
    reference_tag: String,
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

/// Playing the captured frames at the playback FPS is the simple mode; a target length is an
/// explicit speed-up, never a stretch. Natural is therefore the default.
fn default_length_mode() -> String {
    "natural".into()
}

/// Holding the finished piece for a couple of seconds at the end is the common finish.
fn default_hold_seconds() -> f32 {
    2.0
}

/// Opening on the finished image gives viewers context before the process plays.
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
            doc_path: None,
            created_at: format!("{}", now.as_secs()),
            frame_count: 0,
            frame_width: 0,
            frame_height: 0,
            interval_seconds: default_interval(),
            reference_tag: default_tag(),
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
    /// Saved path at attach time, so Save As moves the session to the new document's folder.
    path: String,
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

/// Export progress: message, finished, video succeeded, cleanup succeeded.
type ExportStatus = Arc<Mutex<(String, bool, bool, bool)>>;

/// The exact export whose frames may be cleaned, so switching documents can't clean the wrong folder.
#[derive(Clone)]
struct ExportCleanup {
    /// Session folder holding the captured frames (not the timestamped export folder).
    source: PathBuf,
    up_to: u32,
    doc: DocId,
}

struct Recorder {
    open: bool,
    workbench_open: bool,
    /// Editable export settings, owned by the workbench rather than re-read each frame.
    wb: WorkbenchSettings,
    /// The document whose saved session we last checked for the opt-in auto-start setting.
    auto_start_checked: Option<(Option<DocId>, Option<String>)>,
    recording: bool,
    auto_start_setting: bool,
    session: Option<Attached>,
    /// Last revision submitted for capture (advanced only when a frame succeeds).
    last_revision: u64,
    /// Last revision seen on the document; separate so a debounce isn't restarted every poll.
    last_observed: u64,
    /// What the last frame showed (references hidden), to skip frames that would look the same.
    last_frame: Option<Arc<Document>>,
    /// Start of the quiet period for the current unrecorded revision; `None` once captured.
    last_capture: Option<Instant>,
    /// The one frame in flight: its number, document revision and result slot.
    capture: Option<(u32, u64, FrameSlot)>,
    /// An ffmpeg export in progress: message, finished, video and cleanup results.
    export: Option<ExportStatus>,
    /// Cleanup target captured when the export was started, not whatever session is attached later.
    cleanup: Option<ExportCleanup>,
    /// The most recent export's primary video, for Watch.
    last_export_video: Option<PathBuf>,
    /// A finished export has already been announced (and maybe opened) this session.
    export_notified: bool,
    /// A failed export has already been posted as a notice.
    export_failed_notified: bool,
    /// The exporting document's "open video after export" choice, captured at export start.
    export_open_video: bool,
    /// Settings being edited in the panel (applied to the session on change).
    interval_edit: f32,
    tag_edit: String,
    /// Which document a pre-session draft belongs to, so an opt-in cannot migrate.
    draft_owner: Option<(DocId, Option<String>)>,
    /// Documents whose auto-start already fired while they stayed open across tab switches.
    auto_started: std::collections::HashSet<DocId>,
    /// Bumped whenever something the docked panel shows changes, so `MemoView` replays its body.
    ui_rev: u64,
    ui_sig: String,
    /// Take a frame as soon as no other is being written (Capture Frame Now, recording start).
    pending_capture: bool,
    /// The document that requested the queued capture, so a tab switch can't redirect it.
    pending_doc: Option<DocId>,
    /// A Stop flush: the revision and document snapshot at Stop time, so later edits cannot leak in.
    pending_stop: Option<(u64, Arc<Document>)>,
    /// A failed revision to try again after a short pause, at most a few times.
    retry_revision: Option<u64>,
    retry_at: Option<Instant>,
    retry_attempts: u8,
    /// The failed frame's document, retried as it looked then rather than as the live document.
    retry_doc: Option<Arc<Document>>,
    /// The document of the frame in flight, kept for a retry if its write fails.
    capture_doc: Option<Arc<Document>>,
}

impl Default for Recorder {
    fn default() -> Self {
        Self {
            tag_edit: default_tag(),
            wb: WorkbenchSettings::default(),
            open: false,
            workbench_open: false,
            auto_start_checked: None,
            recording: false,
            auto_start_setting: false,
            session: None,
            last_revision: 0,
            last_observed: 0,
            last_frame: None,
            last_capture: None,
            capture: None,
            export: None,
            cleanup: None,
            last_export_video: None,
            export_notified: false,
            export_failed_notified: false,
            export_open_video: false,
            interval_edit: 0.0,
            draft_owner: None,
            auto_started: std::collections::HashSet::new(),
            ui_rev: 0,
            ui_sig: String::new(),
            pending_capture: false,
            pending_doc: None,
            pending_stop: None,
            retry_revision: None,
            retry_at: None,
            retry_attempts: 0,
            retry_doc: None,
            capture_doc: None,
        }
    }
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

fn lock_status(s: &Mutex<(String, bool, bool, bool)>) -> std::sync::MutexGuard<'_, (String, bool, bool, bool)> {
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
    fn seed_workbench(&mut self, state: &SessionFile) {
        self.wb = WorkbenchSettings {
            resolution: state.export_resolution.clone(),
            length_mode: state.length_mode.clone(),
            target: state.target_seconds,
            fps: state.playback_fps,
            hold: state.hold_seconds,
            preview: state.preview_seconds,
            quality: state.quality.clone(),
            auto_clean: state.auto_clean,
            open_after_export: state.open_after_export,
            output_mode: state.output_mode.clone(),
        };
    }

    fn open_workbench(&mut self) {
        if let Some(state) = self.session.as_ref().map(|s| s.state.clone()) {
            self.seed_workbench(&state);
        }
        self.workbench_open = true;
    }

    /// Every stop path goes through here so recording state stays consistent.
    fn stop_recording(&mut self) {
        self.recording = false;
    }

    fn clear_retry(&mut self) {
        self.retry_revision = None;
        self.retry_at = None;
        self.retry_attempts = 0;
        self.retry_doc = None;
    }

    fn reset_draft(&mut self) {
        self.interval_edit = 0.0;
        self.tag_edit = default_tag();
        self.auto_start_setting = false;
        self.wb = WorkbenchSettings::default();
        self.draft_owner = None;
    }

    /// Clear a draft that belonged to another document, keeping only edits already made for `doc`.
    fn reset_draft_unless(&mut self, doc: DocId, path: Option<&str>) {
        let keep = self.draft_owner.as_ref().is_some_and(|(owner, owner_path)| *owner == doc && owner_path.as_deref() == path);
        if !keep {
            self.reset_draft();
        }
    }

    /// Apply the export result once: announce it, optionally open the video, and reset the session
    /// only when both the video and its optional cleanup succeeded.
    fn finish_export(&mut self, app: &mut PhotocraftApp) {
        let Some(status) = self.export.as_ref() else { return };
        let (done, video_ok, message) = {
            let s = lock_status(status);
            (s.1, s.2, s.0.clone())
        };
        if !done {
            return;
        }
        if !video_ok {
            self.cleanup = None;
            if !self.export_failed_notified {
                self.export_failed_notified = true;
                crate::notices::error(app, message);
            }
            return;
        }
        if video_ok && !self.export_notified {
            self.export_notified = true;
            if self.export_open_video
                && let Some(video) = &self.last_export_video
                && let Some(open_url) = &app.services.open_url
                && let Err(e) = open_url(&video.to_string_lossy())
            {
                crate::notices::error(app, crate::i18n::fmt(tl!("Could not open the video: {error}"), &[("error", &e)]));
            }
        }
        if video_ok && let Some(cleanup) = self.cleanup.take() {
            // Auto-clean only when nothing new has been added since the export started. Otherwise
            // the remaining high-numbered frames would leave a gap and break the next export.
            let safe = self.capture.is_none()
                && self.session.as_ref().is_some_and(|s| s.doc == cleanup.doc && s.folder == cleanup.source && s.state.frame_count <= cleanup.up_to);
            if !safe {
                crate::notices::error(app, tl!("New frames were captured during export; auto-clean was skipped.").to_string());
            } else if let Err(e) = clean_frames(&cleanup.source, Some(cleanup.up_to)) {
                crate::notices::error(app, e);
            } else if self.session.as_ref().is_some_and(|s| s.doc == cleanup.doc && s.folder == cleanup.source)
                && let Some(s) = &mut self.session
            {
                s.state.frame_count = 0;
                s.state.frame_width = 0;
                s.state.frame_height = 0;
                s.bytes = 0;
                self.last_frame = None;
                if let Err(e) = self.save() {
                    crate::notices::error(app, e);
                }
            }
        }
    }

    /// Delete captured frames and reset the session so the next recording starts at frame 1.
    /// The session stays attached, so the folder button keeps working and `session.json` is rewritten.
    fn clear_frames(&mut self) -> Result<(), String> {
        if self.capture.is_some() || self.export.as_ref().is_some_and(|e| !lock_status(e).1) {
            return Err(tl!("Wait for the current capture or export to finish before cleaning.").to_string());
        }
        let folder = self.session.as_ref().map(|s| s.folder.clone()).ok_or_else(|| tl!("No session to clean.").to_string())?;
        clean_frames(&folder, None)?;
        if let Some(s) = &mut self.session {
            s.state.frame_count = 0;
            s.state.frame_width = 0;
            s.state.frame_height = 0;
            s.bytes = 0;
        }
        self.last_frame = None;
        self.save()
    }

    /// Attach to the active document, loading or starting its session folder.
    fn attach(&mut self, app: &PhotocraftApp) -> Result<(), String> {
        let st = app.session.active().ok_or_else(|| tl!("No document is open.").to_string())?;
        let previous = self.session.as_ref().map(|s| (s.doc, s.path.clone()));
        if previous.as_ref().is_some_and(|(doc, path)| *doc == st.doc.id && Some(path.as_str()) == st.path.as_deref()) {
            return Ok(());
        }
        let previous_doc = previous.as_ref().map(|(doc, _)| *doc);
        if self.capture.is_some() {
            return Err(tl!("Wait for the current frame before switching documents.").to_string());
        }
        if previous.is_some() && self.export.as_ref().is_some_and(|e| !lock_status(e).1) {
            return Err(tl!("Wait for the export to finish before switching documents.").to_string());
        }
        if previous_doc.is_some_and(|doc| doc != st.doc.id) {
            self.stop_recording();
            self.clear_retry();
            self.reset_draft_unless(st.doc.id, st.path.as_deref());
        }
        let path = st.path.as_deref().ok_or_else(|| tl!("Save the document first: frames are stored next to its file.").to_string())?;
        if !Path::new(path).is_absolute() {
            return Err(tl!("Save the document with an absolute path before recording.").to_string());
        }
        let (_, name) = session_folder(Path::new(path)).ok_or_else(|| tl!("Could not work out a folder next to the document.").to_string())?;
        // Prefer an existing folder this document owns, then an unused one; never reuse a folder
        // whose session.json names another document (piece.psd vs piece.png).
        let mut folder = owned_session_folder(Path::new(path));
        if folder.is_none() {
            folder = session_candidates(Path::new(path)).into_iter().find(|candidate| !folder_owned_by_other(candidate, path));
        }
        if folder.is_none() {
            folder = (100..1000).map(|n| suffixed_folder(Path::new(path), n)).find(|candidate| !folder_owned_by_other(candidate, path));
        }
        let folder = folder.ok_or_else(|| tl!("Could not find an unused session folder next to the document.").to_string())?;
        std::fs::create_dir_all(&folder).map_err(|e| {
            crate::i18n::fmt(tl!("Could not create {folder}: {error}"), &[("folder", &folder.display().to_string()), ("error", &e.to_string())])
        })?;
        let file = folder.join("session.json");
        let (mut state, fresh) = match std::fs::read_to_string(&file) {
            Ok(text) => (
                serde_json::from_str::<SessionFile>(&text)
                    .map_err(|e| crate::i18n::fmt(tl!("session.json is unreadable ({error}); move it aside to start over."), &[("error", &e.to_string())]))?,
                false,
            ),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => (SessionFile::fresh(), true),
            Err(e) => {
                return Err(crate::i18n::fmt(
                    tl!("session.json could not be read ({error}); leave it in place and fix the file."),
                    &[("error", &e.to_string())],
                ));
            }
        };
        if fresh {
            // Drafts edited before a session existed must survive the first attach, but the
            // opt-in to start recording is per document and must not leak from the previous one.
            if self.draft_owner.as_ref().is_some_and(|(doc, path)| *doc != st.doc.id || path.as_deref().is_some_and(|p| Some(p) != st.path.as_deref())) {
                self.auto_start_setting = false;
                self.wb.auto_clean = false;
            }
            if previous_doc.is_some() {
                state.auto_start = false;
                self.auto_start_setting = false;
                // Deleting frames is never inherited by another document.
                state.auto_clean = false;
                self.wb.auto_clean = false;
            }
            state.interval_seconds = self.interval_edit.round().clamp(0.0, 3600.0) as u32;
            state.reference_tag = self.tag_edit.clone();
            state.auto_start = self.auto_start_setting;
            state.export_resolution = self.wb.resolution.clone();
            state.length_mode = self.wb.length_mode.clone();
            state.target_seconds = self.wb.target;
            state.playback_fps = self.wb.fps;
            state.hold_seconds = self.wb.hold;
            state.preview_seconds = self.wb.preview;
            state.quality = self.wb.quality.clone();
            state.auto_clean = self.wb.auto_clean;
            state.open_after_export = self.wb.open_after_export;
            state.output_mode = self.wb.output_mode.clone();
        }
        state.doc_path = Some(path.to_string());
        // Trust the files, not a count that a failed cleanup or a partial delete left behind.
        let highest = highest_frame(&folder);
        if highest > 0 && !frames_contiguous(&folder, highest) {
            return Err(tl!("The frame files are not contiguous; move the session folder aside before recording again.").to_string());
        }
        state.frame_count = highest;
        let resumed = state.frame_count;
        // Persist before installing the attachment, so a failed write leaves no half-loaded session.
        let text = serde_json::to_string_pretty(&state).map_err(|e| e.to_string())?;
        write_session(&file, &text).map_err(|e| crate::i18n::fmt(tl!("Could not write session.json: {error}"), &[("error", &e)]))?;
        self.interval_edit = state.interval_seconds as f32;
        self.tag_edit = state.reference_tag.clone();
        self.auto_start_setting = state.auto_start;
        self.seed_workbench(&state);
        let bytes = frames_bytes(&folder);
        self.session = Some(Attached { doc: st.doc.id, path: path.to_string(), name, folder, state, bytes });
        self.last_revision = st.revision;
        self.last_observed = st.revision;
        self.last_frame = None;
        self.last_capture = None;
        log::info!(
            "{}",
            if resumed > 0 {
                crate::i18n::fmt(tl!("Resumed session: {count} frame(s) already captured."), &[("count", &resumed.to_string())])
            } else {
                tl!("Started a new timelapse session.").to_string()
            }
        );
        Ok(())
    }

    fn save(&self) -> Result<(), String> {
        let Some(s) = &self.session else { return Ok(()) };
        let text = serde_json::to_string_pretty(&s.state).map_err(|e| e.to_string())?;
        write_session(&s.folder.join("session.json"), &text).map_err(|e| crate::i18n::fmt(tl!("Could not write session.json: {error}"), &[("error", &e)]))
    }

    fn set_recording(&mut self, app: &mut PhotocraftApp, on: bool) -> Result<(), String> {
        if on == self.recording {
            return Ok(());
        }
        if on {
            // Observe completion once: the same observation decides finalization and clearing.
            let export_done = self.export.as_ref().is_none_or(|e| lock_status(e).1);
            self.finish_export(app);
            // Watch reverts to Export, but a running worker keeps its handle and cleanup target.
            if export_done {
                self.export = None;
                self.export_notified = false;
                self.export_failed_notified = false;
            }
            if let Err(e) = self.attach(app) {
                let msg = crate::i18n::fmt(tl!("Cannot start: {error}"), &[("error", &e)]);
                return Err(msg);
            }
            self.recording = true;
            if let Some(st) = app.session.active() {
                self.auto_started.insert(st.doc.id);
            }
            self.pending_capture = true;
            self.pending_doc = app.session.active().map(|st| st.doc.id);
            self.pending_stop = None;
            self.clear_retry();
            log::info!("{}", tl!("Recording started."));
        } else {
            // Flush a revision still waiting in the debounce so Stop ends on the final artwork.
            if let (Some(s), Some(st)) = (self.session.as_ref(), app.session.active())
                && s.doc == st.doc.id
                && st.revision != self.last_revision
            {
                self.pending_capture = true;
                self.pending_doc = Some(st.doc.id);
                self.pending_stop = Some((st.revision, st.doc.clone()));
            }
            self.stop_recording();
            log::info!("{}", tl!("Recording stopped."));
        }
        Ok(())
    }

    /// Collect a finished frame, then record the latest revision when its quiet period is over.
    fn tick(&mut self, app: &mut PhotocraftApp, ctx: &egui::Context, force: bool) {
        if let Some((n, revision, slot)) = &self.capture {
            let done = slot.lock().unwrap_or_else(PoisonError::into_inner).take();
            match done {
                None => return,
                Some(result) => {
                    let n = *n;
                    let revision = *revision;
                    self.capture = None;
                    let captured_doc = self.capture_doc.take();
                    match result {
                        Ok(FrameDone::Written(size, frame)) => {
                            if let Some(s) = &mut self.session {
                                s.state.frame_count = s.state.frame_count.max(n);
                                s.bytes = s.bytes.saturating_add(size);
                            }
                            self.last_frame = Some(frame);
                            self.last_revision = self.last_revision.max(revision);
                            self.clear_retry();
                            if let Err(e) = self.save() {
                                crate::notices::error(app, e);
                            }
                            log::info!("{}", crate::i18n::fmt(tl!("Captured frame {n}."), &[("n", &n.to_string())]));
                        }
                        Ok(FrameDone::Unchanged) => {
                            self.last_revision = self.last_revision.max(revision);
                            self.clear_retry();
                        }
                        Err(e) => {
                            crate::notices::error(app, crate::i18n::fmt(tl!("Frame {n} failed: {error}"), &[("n", &n.to_string()), ("error", &e)]));
                            // Keep the revision eligible, but retry only after a pause and only a
                            // few times, so a full disk doesn't spin at UI frame rate.
                            self.retry_attempts = self.retry_attempts.saturating_add(1);
                            self.retry_doc = captured_doc;
                            if self.retry_attempts >= 3 {
                                self.clear_retry();
                            } else {
                                self.retry_revision = Some(revision);
                                self.retry_at = Some(Instant::now() + Duration::from_secs(5));
                            }
                        }
                    }
                }
            }
        }
        let Some((session_doc, session_folder, session_path, frame_count, interval_seconds, reference_tag)) = self
            .session
            .as_ref()
            .map(|s| (s.doc, s.folder.clone(), s.path.clone(), s.state.frame_count, s.state.interval_seconds, s.state.reference_tag.clone()))
        else {
            return;
        };
        let Some(st) = app.session.documents().iter().find(|d| d.doc.id == session_doc) else {
            if self.recording {
                self.stop_recording();
                log::info!("{}", tl!("The recorded document was closed; recording stopped."));
            }
            // Leave the attachment for pub::tick's stale path, which finalizes the export and
            // clears every per-document field in one place.
            return;
        };
        let stop = if force { self.pending_stop.take() } else { None };
        let retry = (!force).then(|| self.retry_revision.zip(self.retry_doc.clone())).flatten();
        let (revision, doc) = retry.unwrap_or_else(|| stop.unwrap_or_else(|| (st.revision, st.doc.clone())));
        if !self.recording && !force && !(self.retry_revision == Some(revision) && self.retry_attempts < 3) {
            self.clear_retry();
            return;
        }
        // Save As keeps the DocId but moves the folder; never dispatch the next frame to the old path.
        if session_path.as_str() != st.path.as_deref().unwrap_or_default() {
            self.stop_recording();
            self.clear_retry();
            return;
        }
        let debounce = Duration::from_secs(u64::from(interval_seconds));
        if !force {
            if self.retry_revision == Some(revision) && self.retry_attempts < 3 {
                if let Some(at) = self.retry_at
                    && Instant::now() < at
                {
                    ctx.request_repaint_after(at.saturating_duration_since(Instant::now()));
                    return;
                }
            } else {
                if self.retry_revision.is_some_and(|failed| failed != revision) {
                    self.clear_retry();
                }
                if revision != self.last_observed {
                    self.last_observed = revision;
                    // A committed edit: (re)start the quiet timer. Bursts coalesce to the last one.
                    self.last_capture = Some(Instant::now());
                }
                let Some(changed_at) = self.last_capture else { return };
                let waited = changed_at.elapsed();
                if waited < debounce {
                    ctx.request_repaint_after(debounce.saturating_sub(waited));
                    return;
                }
                if revision == self.last_revision {
                    return;
                }
            }
        }
        let n = frame_count + 1;
        let path = session_folder.join(frame_name(n));
        let tag = reference_tag;
        // Frames must keep one size: a canvas resize would corrupt the stateful Full filtergraph.
        let (frame_w, frame_h) = stored_frame_size(&doc);
        let empty = frame_count == 0;
        let known = self.session.as_ref().map(|s| (s.state.frame_width, s.state.frame_height)).unwrap_or((0, 0));
        if !empty && known != (0, 0) && known != (frame_w, frame_h) {
            crate::notices::error(app, tl!("The document size changed; start a new timelapse session to record it.").to_string());
            self.stop_recording();
            return;
        }
        if empty || known == (0, 0) {
            if let Some(s) = &mut self.session {
                s.state.frame_width = frame_w;
                s.state.frame_height = frame_h;
            }
            if let Err(e) = self.save() {
                crate::notices::error(app, e);
            }
        }
        // A forced frame is always written; a revision-driven one only when the picture changed.
        let previous = if force { None } else { self.last_frame.clone() };
        let slot = Arc::new(Mutex::new(None));
        let shared = slot.clone();
        let repaint = ctx.clone();
        let lang = crate::i18n::current();
        let frame_doc = doc.clone();
        let spawned = std::thread::Builder::new().name("timelapse-frame".into()).spawn(move || {
            let result = crate::i18n::with_language(lang, || {
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| capture_frame(&frame_doc, previous.as_deref(), &tag, &path)))
                    .unwrap_or_else(|_| Err(tl!("frame worker panicked").to_string()))
            });
            *shared.lock().unwrap_or_else(PoisonError::into_inner) = Some(result);
            repaint.request_repaint();
        });
        match spawned {
            Ok(_) => {
                self.capture = Some((n, revision, slot));
                self.capture_doc = Some(doc);
                self.last_capture = None;
            }
            Err(e) => crate::notices::error(app, crate::i18n::fmt(tl!("Could not start the frame worker: {error}"), &[("error", &e.to_string())])),
        }
    }

    /// The external Settings window. It is not a panel body: it opens from the mini bar's gear
    /// button or Window › Timelapse Settings….
    fn overlay_windows(&mut self, app: &mut PhotocraftApp, ctx: &egui::Context) {
        if self.workbench_open {
            let mut interval = self.interval_edit;
            let mut tag = self.tag_edit.clone();
            let mut auto_start = self.auto_start_setting;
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
            let has_session = self.session.is_some();
            let mut changed = false;
            let mut clean_now = false;
            let mut close = false;
            let attached_active =
                self.session.as_ref().is_none_or(|s| app.session.active().is_some_and(|st| st.doc.id == s.doc && Some(s.path.as_str()) == st.path.as_deref()));
            Window::new(tl!("Timelapse Settings")).open(&mut self.workbench_open).resizable(false).default_width(340.0).show(ctx, |ui| {
                if !ui.ctx().egui_wants_keyboard_input() && ui.input_mut(|input| input.consume_key(egui::Modifiers::NONE, egui::Key::Escape)) {
                    close = true;
                }
                if !attached_active {
                    ui.disable();
                    ui.label(tl!("This session belongs to another document. Switch back to edit its settings."));
                }
                ui.label(RichText::new(tl!("RECORDING")).strong());
                ui.add_space(4.0);
                ui.horizontal(|ui| {
                    ui.label(tl!("Interval"));
                    let field = ui.push_id("timelapse-interval", |ui| ui.add(DragValue::new(&mut interval).range(0.0..=3600.0).suffix("s")));
                    if field.inner.on_hover_text(tl!("Minimum quiet seconds before a new frame. 0 = one frame per edit.")).changed() {
                        changed = true;
                    }
                });
                ui.horizontal(|ui| {
                    ui.label(tl!("Reference prefix"));
                    let field = ui.push_id("timelapse-ref-tag", |ui| ui.add(TextEdit::singleline(&mut tag).hint_text("REF_").desired_width(140.0)));
                    if field.inner.on_hover_text(tl!("Layers or groups starting with this prefix are hidden in every frame.")).changed() {
                        changed = true;
                    }
                });
                if ui
                    .checkbox(&mut auto_start, tl!("Record automatically"))
                    .on_hover_text(tl!("Start recording when a saved document is opened. Off by default."))
                    .changed()
                {
                    changed = true;
                }
                ui.separator();
                if pick(
                    ui,
                    tl!("Resolution"),
                    &mut resolution,
                    &[("original", tl!("Original")), ("720", tl!("720p")), ("1080", tl!("1080p")), ("1440", tl!("1440p"))],
                    tl!("Limits the short side; the artboard's ratio is kept and frames are never enlarged."),
                ) {
                    changed = true;
                }
                if pick(
                    ui,
                    tl!("Output"),
                    &mut output_mode,
                    &[("full", tl!("Full clip only")), ("sped", tl!("Sped clip only")), ("both", tl!("Both clips"))],
                    tl!("Full plays every frame at playback FPS; sped fits them to the chosen length. Full clip is the default."),
                ) {
                    changed = true;
                }
                if output_mode != "full" {
                    if pick(
                        ui,
                        tl!("Length"),
                        &mut length_mode,
                        &[
                            ("natural", tl!("Natural — frames at playback FPS")),
                            ("15", tl!("15 s")),
                            ("30", tl!("30 s")),
                            ("60", tl!("60 s")),
                            ("custom", tl!("Custom length")),
                        ],
                        tl!("Natural plays each frame once at playback FPS; 15/30/60 s only speed frames up, never stretch them."),
                    ) {
                        if let Ok(seconds) = length_mode.parse::<f32>() {
                            target = seconds;
                        }
                        changed = true;
                    }
                    if length_mode != "natural" && length_mode != "15" && length_mode != "30" && length_mode != "60" {
                        ui.horizontal(|ui| {
                            ui.label(tl!("Target length"));
                            if ui.add(DragValue::new(&mut target).range(1.0..=3600.0).suffix("s")).changed() {
                                changed = true;
                            }
                        });
                    }
                }
                ui.horizontal(|ui| {
                    ui.label(tl!("Playback FPS"));
                    if ui
                        .add(DragValue::new(&mut fps).range(1..=60))
                        .on_hover_text(tl!("Frames per second in the video. Raising it makes the clip shorter and smoother."))
                        .changed()
                    {
                        changed = true;
                    }
                });
                ui.horizontal(|ui| {
                    ui.label(tl!("Hold final frame"));
                    if ui
                        .add(DragValue::new(&mut hold).range(0.0..=30.0).suffix("s"))
                        .on_hover_text(tl!("Keeps the finished artwork on screen at the end so viewers can see it."))
                        .changed()
                    {
                        changed = true;
                    }
                });
                ui.horizontal(|ui| {
                    ui.label(tl!("Show finished frame first"));
                    if ui
                        .add(DragValue::new(&mut preview).range(0.0..=30.0).suffix("s"))
                        .on_hover_text(tl!("Opens the video on the finished artwork before playing the process."))
                        .changed()
                    {
                        changed = true;
                    }
                });
                if pick(
                    ui,
                    tl!("Quality"),
                    &mut quality,
                    &[("standard", tl!("Standard")), ("high", tl!("High"))],
                    tl!("H.264 quality: Standard is smaller, High keeps fine lines and gradients."),
                ) {
                    changed = true;
                }
                if ui
                    .checkbox(&mut open_after, tl!("Open video after export"))
                    .on_hover_text(tl!("Launch the finished MP4 in the system video player when rendering completes."))
                    .changed()
                {
                    changed = true;
                }
                if ui
                    .checkbox(&mut clean, tl!("Auto-clean frames after export"))
                    .on_hover_text(tl!("Delete captured frames after a successful export. Videos are kept."))
                    .changed()
                {
                    changed = true;
                }
                ui.separator();
                let can_clean = has_session && self.capture.is_none() && !self.export.as_ref().is_some_and(|e| !lock_status(e).1);
                ui.add_enabled_ui(can_clean, |ui| {
                    if ui.button(tl!("Clean frames now")).on_hover_text(tl!("Delete captured frames now, keeping any exported videos.")).clicked() {
                        clean_now = true;
                    }
                });
            });
            if changed {
                self.draft_owner = app.session.active().map(|st| (st.doc.id, st.path.clone()));
                self.interval_edit = interval;
                self.tag_edit = tag.clone();
                self.auto_start_setting = auto_start;
                if let Some(s) = &mut self.session {
                    s.state.interval_seconds = interval.round().clamp(0.0, 3600.0) as u32;
                    s.state.reference_tag = tag.trim().to_string();
                    s.state.auto_start = auto_start;
                }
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
                if let Err(e) = self.save() {
                    crate::notices::error(app, e);
                }
            }
            if changed || clean_now {
                ctx.request_repaint();
            }
            if close {
                self.workbench_open = false;
            }
            if clean_now && let Err(e) = self.clear_frames() {
                crate::notices::error(app, e);
            }
        }
    }

    fn start_export(&mut self, app: &mut PhotocraftApp) -> Result<(), String> {
        self.finish_export(app);
        if self.export.as_ref().is_some_and(|e| !lock_status(e).1) {
            return Err(tl!("An export is already running.").to_string());
        }
        if self.capture.is_some() || self.pending_capture {
            return Err(tl!("Wait for the pending frame before exporting.").to_string());
        }
        let Some(s) = &self.session else {
            let msg = tl!("Start or resume a session first.").to_string();
            return Err(msg);
        };
        let frames = s.state.frame_count;
        if frames < 2 {
            let msg = tl!("Capture at least two frames before exporting.").to_string();
            return Err(msg);
        }
        if !frames_contiguous(&s.folder, frames) {
            return Err(tl!("Frame files are missing; repair or remove the session folder before exporting.").to_string());
        }
        let stored = (s.state.frame_width, s.state.frame_height);
        let size = if stored.0 > 0 && stored.1 > 0 {
            Some(stored)
        } else {
            app.session.documents().iter().find(|d| d.doc.id == s.doc).map(|d| d.doc.bounds()).map(|b| (b.width().max(1), b.height().max(1)))
        };
        let state = &s.state;
        let (w, h) = video_size(size.unwrap_or((VIDEO_MAX_SIDE, VIDEO_MAX_SIDE)), &state.export_resolution);
        let opts = ExportOptions {
            frames,
            width: w,
            height: h,
            playback_fps: state.playback_fps.max(1),
            // Natural mode plays each frame once at the playback FPS — no duplicated frames.
            target_seconds: effective_target(state, frames),
            hold_seconds: state.hold_seconds.max(0.0),
            preview_seconds: state.preview_seconds.max(0.0),
            crf: if state.quality == "high" { 18 } else { 23 },
        };
        let folder = s.folder.clone();
        let auto_clean = state.auto_clean;
        let open_after = state.open_after_export;
        let output_mode = state.output_mode.clone();
        // Each export gets its own folder so re-exporting never overwrites the previous videos.
        let stamp = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_millis();
        let export_folder = folder.join("exports").join(stamp.to_string());
        if let Err(e) = std::fs::create_dir_all(&export_folder) {
            let msg = crate::i18n::fmt(tl!("Could not create the export folder: {error}"), &[("error", &e.to_string())]);
            return Err(msg);
        }
        let sped_name = opts.sped_name();
        let outputs = match output_mode.as_str() {
            "sped" => sped_name.clone(),
            "full" => "full_timelapse.mp4".to_string(),
            _ => format!("full_timelapse.mp4 and {sped_name}"),
        };
        let primary = primary_video(&output_mode, &sped_name);
        let thread_folder = export_folder.clone();
        let source_folder = folder.clone();
        let status: ExportStatus = Arc::new(Mutex::new((tl!("Rendering the video…").to_string(), false, false, false)));
        let shared = status.clone();
        let repaint = app.ctx().clone();
        let lang = crate::i18n::current();
        let spawned = std::thread::Builder::new().name("timelapse-export".into()).spawn(move || {
            crate::i18n::with_language(lang, || {
                let set = |msg: String, done: bool, video_ok: bool, cleanup_ok: bool| {
                    *shared.lock().unwrap_or_else(PoisonError::into_inner) = (msg, done, video_ok, cleanup_ok);
                    repaint.request_repaint();
                };
                for (out, args) in ffmpeg_jobs(opts, &thread_folder, &output_mode) {
                    set(crate::i18n::fmt(tl!("Rendering {out}…"), &[("out", &out)]), false, false, false);
                    if let Err(e) = run_ffmpeg(&folder, &args) {
                        set(crate::i18n::fmt(tl!("{out}: {error}"), &[("out", &out), ("error", &e)]), true, false, false);
                        return;
                    }
                }
                let folder_display = thread_folder.display().to_string();
                set(crate::i18n::fmt(tl!("Export complete · {outputs} in {folder}"), &[("outputs", &outputs), ("folder", &folder_display)]), true, true, true);
            });
        });
        match spawned {
            Ok(_) => {
                self.cleanup = auto_clean.then_some(ExportCleanup { source: source_folder, up_to: frames, doc: s.doc });
                self.export_open_video = open_after;
                self.export_notified = false;
                self.export_failed_notified = false;
                self.last_export_video = Some(export_folder.join(primary));
                log::info!(
                    "{}",
                    crate::i18n::fmt(
                        tl!("Exporting {frames} frames at {width}×{height}."),
                        &[("frames", &frames.to_string()), ("width", &w.to_string()), ("height", &h.to_string())],
                    )
                );
                self.export = Some(status);
            }
            Err(e) => {
                let msg = crate::i18n::fmt(tl!("Could not start the export: {error}"), &[("error", &e.to_string())]);
                return Err(msg);
            }
        }
        Ok(())
    }
}

/// Every session folder a document may own: primary, extension fallback, then numbered fallbacks.
fn session_candidates(path: &Path) -> Vec<PathBuf> {
    let Some((primary, _)) = session_folder(path) else { return Vec::new() };
    let mut candidates = vec![primary, alternate_folder(path)];
    for n in 2..=99 {
        candidates.push(suffixed_folder(path, n));
    }
    candidates
}

/// The existing session folder this document owns, including numbered fallbacks past the
/// allocatable range. Legacy folders with no owner are accepted only when no one else owns them.
fn owned_session_folder(path: &Path) -> Option<PathBuf> {
    let owner = path.to_string_lossy();
    let candidates = session_candidates(path);
    if let Some(folder) = candidates.iter().find(|candidate| folder_owned_by(candidate, &owner)) {
        return Some(folder.clone());
    }
    if let Some(folder) = candidates.iter().find(|candidate| candidate.join("session.json").is_file() && !folder_owned_by_other(candidate, &owner)) {
        return Some(folder.clone());
    }
    let stem = path.file_stem()?.to_string_lossy();
    let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("doc");
    let prefix = format!("{stem}_{ext}_");
    std::fs::read_dir(path.parent()?).ok()?.filter_map(|entry| entry.ok()).find_map(|entry| {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        (name.starts_with(&prefix) && name.ends_with("_timelapse") && folder_owned_by(&entry.path(), &owner)).then(|| entry.path())
    })
}

/// A folder for documents whose stem collides with a different extension's session.
fn alternate_folder(path: &Path) -> PathBuf {
    let stem = path.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_else(|| "untitled".into());
    let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("doc");
    path.parent().unwrap_or_else(|| Path::new(".")).join(format!("{stem}_{ext}_timelapse"))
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

/// Whether `folder`'s session.json belongs to `path`.
fn folder_owned_by(folder: &Path, path: &str) -> bool {
    std::fs::read_to_string(folder.join("session.json"))
        .ok()
        .and_then(|text| serde_json::from_str::<SessionFile>(&text).ok())
        .and_then(|session| session.doc_path)
        .is_some_and(|owner| owner == path)
}

/// Whether `folder`'s session.json belongs to a different document than `path`.
fn folder_owned_by_other(folder: &Path, path: &str) -> bool {
    std::fs::read_to_string(folder.join("session.json"))
        .ok()
        .and_then(|text| serde_json::from_str::<SessionFile>(&text).ok())
        .and_then(|session| session.doc_path)
        .is_some_and(|owner| owner != path)
}

/// A folder for a document whose stem and extension folder are both taken: `<stem>_<ext>_<n>_timelapse`.
fn suffixed_folder(path: &Path, n: u32) -> PathBuf {
    let stem = path.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_else(|| "untitled".into());
    let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("doc");
    path.parent().unwrap_or_else(|| Path::new(".")).join(format!("{stem}_{ext}_{n}_timelapse"))
}

/// Whether `1..=highest` all have a `frame_NNNNNN.jpg` on disk.
fn frames_contiguous(folder: &Path, highest: u32) -> bool {
    (1..=highest).all(|n| folder.join(frame_name(n)).is_file())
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

/// The size [`shrunk`] will store for `doc`: the document fitted inside [`VIDEO_MAX_SIDE`].
fn stored_frame_size(doc: &Document) -> (u32, u32) {
    let (w, h) = (doc.size.width.max(1), doc.size.height.max(1));
    let scale = f64::from(VIDEO_MAX_SIDE) / f64::from(w.max(h));
    if scale < 1.0 { ((f64::from(w) * scale).round().max(1.0) as u32, (f64::from(h) * scale).round().max(1.0) as u32) } else { (w, h) }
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

/// Whether two frames would look the same: same canvas and identical rendered layers. Selections,
/// guides, paths, layer names and group expansion never show in a frame.
fn looks_the_same(a: &Document, b: &Document) -> bool {
    if a.size != b.size || a.mode != b.mode || a.depth != b.depth || a.icc_profile != b.icc_profile || a.global_light != b.global_light {
        return false;
    }
    if a.layers == b.layers {
        return true;
    }
    let mut a = a.clone();
    let mut b = b.clone();
    clear_nonrendering(&mut a.layers);
    clear_nonrendering(&mut b.layers);
    a.layers == b.layers
}

fn clear_nonrendering(layers: &mut [Layer]) {
    for layer in layers {
        layer.name.clear();
        if let LayerContent::Group(group) = &mut layer.content {
            group.expanded = true;
            clear_nonrendering(&mut group.children);
        }
    }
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
    std::fs::write(&tmp, &bytes)
        .map_err(|e| crate::i18n::fmt(tl!("write {path}: {error}"), &[("path", &tmp.display().to_string()), ("error", &e.to_string())]))?;
    std::fs::rename(&tmp, path)
        .map_err(|e| crate::i18n::fmt(tl!("rename to {path}: {error}"), &[("path", &path.display().to_string()), ("error", &e.to_string())]))?;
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
        if self.target_seconds < 1.0 { "sped_up_natural.mp4".to_string() } else { format!("sped_up_{}s.mp4", self.target_seconds.round() as u32) }
    }
}

/// The two runs: the full clip at playback FPS and the whole session fitted to the target length.
/// A preview of the finished frame is prepended and the final frame is held, both via ffmpeg filters.
fn ffmpeg_jobs(opts: ExportOptions, out_folder: &Path, mode: &str) -> Vec<(String, Vec<String>)> {
    let fit = format!(
        "scale={}:{}:force_original_aspect_ratio=decrease,pad={}:{}:(ow-iw)/2:(oh-ih)/2:white,setsar=1",
        opts.width, opts.height, opts.width, opts.height
    );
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
        let mut args: Vec<String> = ["-y", "-hide_banner", "-loglevel", "error"].iter().map(|s| s.to_string()).collect();
        let mut next_input = 0;
        if preview > 0.0 {
            args.extend(["-loop", "1", "-framerate", &playback, "-t", &preview_len, "-i", &last].iter().map(|s| s.to_string()));
            next_input += 1;
        }
        let main = next_input;
        // The main sequence needs its own rate; a leading -framerate would apply to the preview input.
        args.extend(["-framerate", &rate, "-i", "frame_%06d.jpg"].iter().map(|s| s.to_string()));
        next_input += 1;
        // `tpad` after `concat` silently emits no extra frames, so the hold is a third explicit
        // input of the same finished frame.
        let tail = (preview > 0.0 && hold > 0.0).then_some(next_input);
        if tail.is_some() {
            args.extend(["-loop", "1", "-framerate", &playback, "-t", &hold_len, "-i", &last].iter().map(|s| s.to_string()));
        }
        if preview > 0.0 {
            // Scale each stream before concat (the finished still is full size, frames are fitted),
            // and give the stills playback-FPS spacing while the frames use the export rate.
            let still_pts = format!("N/({:.3}*TB)", f64::from(opts.playback_fps));
            let frame_pts = format!("N/({pts_rate:.3}*TB)");
            let mut graph = format!("[0:v]{fit},setpts={still_pts}[prev];[{main}:v]trim=end_frame={},{fit},setpts={frame_pts}[main];", opts.frames);
            let (join, count) = if let Some(tail) = tail {
                graph.push_str(&format!("[{tail}:v]{fit},setpts={still_pts}[tail];"));
                ("[prev][main][tail]", 3)
            } else {
                ("[prev][main]", 2)
            };
            let complex = format!("{graph}{join}concat=n={count}:v=1:a=0[v]");
            args.extend(["-filter_complex", &complex, "-map", "[v]"].iter().map(|s| s.to_string()));
        } else {
            let trim = format!("trim=end_frame={},", opts.frames);
            let vf = if hold > 0.0 { format!("{trim}{fit},tpad=stop_mode=clone:stop_duration={hold_len}") } else { format!("{trim}{fit}") };
            args.extend(["-vf", &vf].iter().map(|s| s.to_string()));
        }
        args.extend(["-c:v", "libx264", "-crf", &opts.crf.to_string(), "-pix_fmt", "yuv420p"].iter().map(|s| s.to_string()));
        args.extend(extra);
        args.push(out.to_string());
        args
    };
    let full = job(playback.clone(), f64::from(opts.playback_fps), Vec::new(), &out_folder.join("full_timelapse.mp4").to_string_lossy());
    let sped = job(format!("{sped_rate:.3}"), sped_rate, vec!["-r".to_string(), playback.clone()], &out_folder.join(opts.sped_name()).to_string_lossy());
    match mode {
        "sped" => vec![(opts.sped_name(), sped)],
        "full" => vec![("full_timelapse.mp4".to_string(), full)],
        _ => vec![("full_timelapse.mp4".to_string(), full), (opts.sped_name(), sped)],
    }
}

/// Replace `session.json` without ever leaving a half-written file after a crash.
fn write_session(file: &Path, text: &str) -> Result<(), String> {
    photocraft_format::atomic_write(file, text.as_bytes()).map_err(|e| e.to_string())
}

/// Deletes captured frames only. `session.json` stays: it carries the document's settings and is
/// rewritten by the caller with the frame count that matches the frames left on disk.
fn clean_frames(folder: &Path, up_to: Option<u32>) -> Result<(), String> {
    // Finish enumerating before staging anything: a directory error must not leave a half-staged
    // sequence behind. Stage every target before deleting any, so a rename failure can roll back.
    let mut targets = Vec::new();
    for entry in std::fs::read_dir(folder).map_err(|e| e.to_string())? {
        let entry = entry.map_err(|e| e.to_string())?;
        let name = entry.file_name();
        let name = name.to_string_lossy();
        let Some((n, already_staged)) = frame_number(&name) else { continue };
        let remove = already_staged || up_to.is_none_or(|max| n <= max);
        if remove {
            targets.push((entry.path(), already_staged));
        }
    }
    let mut staged = Vec::new();
    let mut leftovers = Vec::new();
    for (path, already_staged) in targets {
        if already_staged {
            leftovers.push(path);
            continue;
        }
        let staged_path = path.with_extension(format!("{}.deleting", path.extension().and_then(|e| e.to_str()).unwrap_or("jpg")));
        let _ = std::fs::remove_file(&staged_path);
        if let Err(e) = std::fs::rename(&path, &staged_path) {
            let mut rollback_failed = false;
            for (from, to) in staged.iter().rev() {
                if std::fs::rename(to, from).is_err() {
                    rollback_failed = true;
                }
            }
            return Err(if rollback_failed { format!("{e}; rolling back the staged frames also failed") } else { e.to_string() });
        }
        staged.push((path, staged_path));
    }
    // The original names are gone once every rename succeeded; a delete failure only leaves a
    // stray `.deleting` file, not a hole in the sequence. Later runs reclaim those files.
    let mut failed = 0;
    for (_, path) in &staged {
        if let Err(e) = std::fs::remove_file(path)
            && e.kind() != std::io::ErrorKind::NotFound
        {
            failed += 1;
        }
    }
    for path in &leftovers {
        if let Err(e) = std::fs::remove_file(path)
            && e.kind() != std::io::ErrorKind::NotFound
        {
            failed += 1;
        }
    }
    if failed > 0 {
        log::warn!("timelapse cleanup left {failed} staged frame file(s) for the next run");
    }
    Ok(())
}

/// `frame_NNNNNN.jpg`, its `.part` write, or a staged `.deleting` leftover: the number and whether
/// the file is already staged.
fn frame_number(name: &str) -> Option<(u32, bool)> {
    let (digits, suffix) = name.strip_prefix("frame_")?.split_once(".jpg")?;
    let number = digits.parse().ok()?;
    let staged = suffix.contains("deleting");
    let known = suffix.is_empty() || matches!(suffix, ".part" | ".deleting" | ".part.deleting");
    known.then_some((number, staged))
}

/// The file Watch opens: a sped-only export has no full clip.
fn primary_video(mode: &str, sped_name: &str) -> String {
    if mode == "sped" { sped_name.to_string() } else { "full_timelapse.mp4".to_string() }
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
    matches!(id, MENU_ID | "timelapse.exportWorkbench")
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
    let mut r = lock(&handle);
    if let Some(on) = params.get("record").and_then(Value::as_bool) {
        r.open = true;
        if let Err(e) = r.set_recording(app, on) {
            crate::notices::error(app, e.clone());
            return Some(Err(e));
        }
    } else if params.get("capture").and_then(Value::as_bool) == Some(true) {
        if let Err(e) = r.attach(app) {
            return Some(Err(e));
        }
        r.pending_capture = true;
        r.pending_doc = app.session.active().map(|st| st.doc.id);
    } else if params.get("export").and_then(Value::as_bool) == Some(true) {
        r.finish_export(app);
        if let Err(e) = r.attach(app) {
            return Some(Err(e));
        }
        r.open = true;
        if let Err(e) = r.start_export(app) {
            crate::notices::error(app, e.clone());
            return Some(Err(e));
        }
    } else {
        // The panel is docked now: the shell's Window › Timelapse row uses `window.panel.timelapse`,
        // and `show` here is only for the control channel.
        let show = params.get("show").and_then(Value::as_bool);
        let shown = crate::panel_docking::show_panel(app, "timelapse", show).unwrap_or(false);
        r.open = shown;
    }
    let frames = r.session.as_ref().map_or(0, |s| s.state.frame_count);
    Some(Ok(json!({"open": r.open, "recording": r.recording, "frames": frames})))
}

// ------------------------------------------------------------------ panel

/// Start a requested frame once the previous one is written.
fn take_pending(r: &mut Recorder, app: &mut PhotocraftApp, ctx: &egui::Context) {
    let active = app.session.active().map(|st| st.doc.id);
    let active_path = app.session.active().and_then(|st| st.path.clone());
    let attached_path = r.session.as_ref().map(|s| s.path.clone());
    let same_path = attached_path.as_deref() == active_path.as_deref();
    if r.pending_capture && r.capture.is_none() && r.pending_doc.is_none_or(|doc| Some(doc) == active) && same_path {
        let already = r.pending_stop.as_ref().is_some_and(|(revision, _)| r.last_revision >= *revision);
        r.pending_capture = false;
        r.pending_doc = None;
        if already {
            r.pending_stop = None;
        } else {
            r.tick(app, ctx, true);
        }
    } else if r.pending_capture && r.pending_doc.is_some_and(|doc| Some(doc) != active) {
        r.pending_capture = false;
        r.pending_doc = None;
        r.pending_stop = None;
    }
}

/// Runs the recorder every frame, whether or not its panel is showing.
pub fn tick(app: &mut PhotocraftApp, ctx: &egui::Context) {
    let handle = Timelapse::handle(app);
    let mut r = lock(&handle);
    // Collect a finished frame first: a tab switch must not hide a worker result that arrived
    // on this same frame.
    r.tick(app, ctx, false);
    // Read completion once: the same observation decides finalization and detachment.
    let export_done = r.export.as_ref().is_none_or(|e| lock_status(e).1);
    // Finish an export before any document-switch detach can drop its cleanup/open state.
    r.finish_export(app);
    let active = app.session.active();
    let active_id = active.as_ref().map(|st| st.doc.id);
    let active_path = active.as_ref().and_then(|st| st.path.clone());
    // Auto-start is remembered for as long as the document stays open, not just its tab.
    r.auto_started.retain(|id| app.session.documents().iter().any(|d| d.doc.id == *id));
    // A draft typed for an unattached document must not follow the user to another one.
    if r.session.is_none()
        && r.draft_owner.as_ref().is_some_and(|(doc, path)| Some(*doc) != active_id || path.as_deref().is_some_and(|p| Some(p) != active_path.as_deref()))
    {
        r.reset_draft();
    }
    // A frame worker may still be writing to the old document's folder; defer the switch.
    let stale = r.session.as_ref().is_some_and(|s| Some(s.doc) != active_id || s.path.as_str() != active_path.as_deref().unwrap_or_default());
    let switching = stale && (r.capture.is_some() || !export_done);
    if stale && !switching {
        r.stop_recording();
        r.session = None;
        r.last_frame = None;
        r.last_capture = None;
        r.pending_capture = false;
        r.pending_doc = None;
        r.pending_stop = None;
        r.clear_retry();
        // Every draft setting belongs to the document it was enabled for.
        if let Some(id) = active_id {
            r.reset_draft_unless(id, active_path.as_deref());
        } else {
            r.reset_draft();
        }
        r.export = None;
        r.export_notified = false;
        r.export_failed_notified = false;
        r.last_export_video = None;
        r.cleanup = None;
        r.auto_start_checked = None;
    }
    let auto_key = (active_id, active_path.clone());
    if !switching && r.auto_start_checked.as_ref() != Some(&auto_key) {
        r.auto_start_checked = Some(auto_key);
        // Reopening a saved document must load its session even when auto-start is off: otherwise
        // the panel shows "no session" and Clean frames stays disabled until Start is pressed.
        let saved = active
            .as_ref()
            .and_then(|st| st.path.as_deref())
            .is_some_and(|path| Path::new(path).is_absolute() && owned_session_folder(Path::new(path)).is_some());
        if saved && let Err(e) = r.attach(app) {
            log::info!("{}", e);
        }
        let auto_start = r.session.as_ref().is_some_and(|s| s.state.auto_start);
        if auto_start
            && let Some(id) = active_id
            && !r.auto_started.contains(&id)
            && let Err(e) = r.set_recording(app, true)
        {
            crate::notices::error(app, e);
        }
    }
    take_pending(&mut r, app, ctx);
    // A capture or export in flight changes the panel's status without any stroke.
    if r.export.as_ref().is_some_and(|e| !lock_status(e).1) || r.capture.is_some() || r.pending_capture {
        ctx.request_repaint_after(Duration::from_millis(250));
    }
    let sig = format!(
        "{}|{}|{}|{}|{}",
        r.recording,
        r.session.as_ref().map_or(0, |s| s.state.frame_count),
        r.session.as_ref().map_or_else(String::new, |s| format!("{}:{:?}", s.name, s.state)),
        r.export.as_ref().map_or_else(String::new, |e| lock_status(e).0.clone()),
        r.export_notified
    );
    if sig != r.ui_sig {
        r.ui_sig = sig;
        r.ui_rev = r.ui_rev.wrapping_add(1);
    }
}

/// The recorder's dock-body version: changes only when the panel has something new to show.
pub fn ui_rev(app: &PhotocraftApp) -> u64 {
    lock(&Timelapse::handle(app)).ui_rev
}

/// The Settings window is an overlay, drawn after the shell so it stays above the docked panel.
#[cfg(not(target_arch = "wasm32"))]
pub fn overlay_windows(app: &mut PhotocraftApp, ctx: &egui::Context) {
    lock(&Timelapse::handle(app)).overlay_windows(app, ctx);
}

/// A themed combo box that reports a real edit (egui's ComboBox is disallowed by CI).
fn pick(ui: &mut egui::Ui, label: &'static str, value: &mut String, options: &[(&'static str, &'static str)], tip: &'static str) -> bool {
    let entries: Vec<Entry<String>> = options.iter().map(|(id, text)| Entry::new((*id).to_string(), *text)).collect();
    let out = ComboBox::new(label, Bind::bound(value), &entries).show(ui);
    out.edit.response.on_hover_text(tip);
    !out.edit.events.is_empty()
}

fn clock(secs: f64) -> String {
    let secs = secs.max(0.0).round() as u64;
    if secs >= 3600 { format!("{:02}:{:02}:{:02}", secs / 3600, (secs / 60) % 60, secs % 60) } else { format!("{:02}:{:02}", secs / 60, secs % 60) }
}

/// The target the exporter actually uses, shared by the job builder and the mini-bar readout.
fn effective_target(state: &SessionFile, frames: u32) -> f32 {
    if state.length_mode == "natural" { frames as f32 / state.playback_fps.max(1) as f32 } else { state.target_seconds.max(0.1) }
}

/// Length of the clip the current settings will produce: the full clip plays every frame at
/// playback FPS, while a sped-only export uses the chosen target length.
fn clip_seconds(state: &SessionFile, frames: u32) -> f64 {
    let playback = state.playback_fps.max(1) as f64;
    let target = f64::from(effective_target(state, frames));
    // A sped export can only go as fast as one frame per playback tick; beyond that the clip is
    // naturally shorter than the requested target.
    let rate = if state.output_mode == "full" { playback } else { playback.max(f64::from(frames) / target.max(0.1)) };
    f64::from(frames) / rate + f64::from(state.preview_seconds.max(0.0)) + f64::from(state.hold_seconds.max(0.0))
}

/// Draws the dockable panel body. Recording runs in [`tick`], so closing the panel never stops it.
/// The mini bar is always at the top; expanding keeps it pinned and adds the details below.
pub fn panel(app: &mut PhotocraftApp, ui: &mut egui::Ui) {
    let t = Tokens::get(ui.ctx());
    let handle = Timelapse::handle(app);
    let mut r = lock(&handle);
    let mut toggle = false;
    let mut export = false;
    let mut watch = false;
    let mut reveal = false;
    let mut settings = false;
    let (name, frames, bytes) = r.session.as_ref().map_or((tl!("no session").to_string(), 0, 0), |s| (s.name.clone(), s.state.frame_count, s.bytes));
    let name = if name.chars().count() > 14 { format!("{}...", name.chars().take(12).collect::<String>()) } else { name };
    let clip = r.session.as_ref().map_or(0.0, |s| clip_seconds(&s.state, frames));
    let exporting = r.export.as_ref().is_some_and(|e| !lock_status(e).1);
    let exported_ok = r.export.as_ref().is_some_and(|e| {
        let s = lock_status(e);
        s.1 && s.2
    });

    ui.vertical(|ui| {
        // Data rows: icons keep the labels short, and the name truncates in a narrow dock.
        ui.horizontal(|ui| {
            Icon::new(IconSpec::svg(IconId::new(if r.recording { "circle_filled" } else { "circle" })))
                .tone(if r.recording { Tone::Bad } else { Tone::Neutral })
                .show(ui)
                .on_hover_text(if r.recording { tl!("Recording") } else { tl!("Stopped") });
            Icon::new(IconSpec::svg(IconId::new("file"))).show(ui);
            ui.label(RichText::new(name).color(t.text));
        });
        ui.horizontal(|ui| {
            Icon::new(IconSpec::svg(IconId::new("layers"))).show(ui);
            ui.label(RichText::new(frames.to_string()).color(t.text));
            ui.add_space(6.0);
            Icon::new(IconSpec::svg(IconId::new("image"))).show(ui);
            ui.label(RichText::new(human_size(bytes)).color(t.text));
            ui.add_space(6.0);
            Icon::new(IconSpec::svg(IconId::new("clock"))).show(ui);
            ui.label(RichText::new(clock(clip)).color(t.text));
        });

        // Action row: Export and Watch share one slot; Start flips Watch back to Export.
        ui.horizontal(|ui| {
            let (label, painted, icon) = if r.recording { (tl!("Stop"), tl!("Stop"), "pause") } else { (tl!("Start Recording"), tl!("Start"), "play") };
            let start = craft::ui::buttons::Button::new(label).painted(painted).icon(IconSpec::svg(IconId::new(icon))).show(ui);
            if start.response.on_hover_text(tl!("Start or stop recording. A frame is saved for each committed edit.")).clicked() {
                toggle = true;
            }
            let ready = frames >= 2 && !exporting;
            ui.add_enabled_ui(ready, |ui| {
                let button = craft::ui::buttons::Button::new(tl!("Export")).icon(IconSpec::svg(IconId::new("image"))).show(ui);
                if button.response.on_hover_text(tl!("Render the video with the current settings.")).clicked() {
                    export = true;
                }
            });
            if exported_ok {
                ui.add_enabled_ui(!exporting, |ui| {
                    let button = craft::ui::buttons::IconButton::new(craft::behavior::IconId::new("play")).label(tl!("Watch")).id_salt("timelapse-watch");
                    if button.show(ui).response.on_hover_text(tl!("Play the finished video.")).clicked() {
                        watch = true;
                    }
                });
            }
            let folder =
                craft::ui::buttons::IconButton::new(craft::behavior::IconId::new("folder")).label(tl!("Open frames folder")).id_salt("timelapse-folder");
            if folder.show(ui).response.on_hover_text(tl!("Open the folder with frames, session.json and exports.")).clicked() {
                reveal = true;
            }
            let settings_button =
                craft::ui::buttons::IconButton::new(craft::behavior::IconId::new("settings")).label(tl!("Settings")).id_salt("timelapse-settings");
            if settings_button.show(ui).response.on_hover_text(tl!("Open the settings menu.")).clicked() {
                settings = true;
            }
        });

        // Export progress and completion stay visible without a separate expand step.
        if let Some(status) = &r.export {
            let (msg, done, ok, _) = lock_status(status).clone();
            ui.horizontal(|ui| {
                if done {
                    Icon::new(IconSpec::svg(IconId::new(if ok { "check" } else { "warning" }))).tone(if ok { Tone::Good } else { Tone::Bad }).show(ui);
                }
                ui.label(RichText::new(msg).color(if done && ok { t.text } else { t.text_dim }));
            });
        }
    });

    if settings {
        r.workbench_open = true;
    }
    if toggle {
        let on = !r.recording;
        if let Err(e) = r.set_recording(app, on) {
            crate::notices::error(app, e);
        }
    }
    take_pending(&mut r, app, ui.ctx());
    if export && let Err(e) = r.start_export(app) {
        crate::notices::error(app, e);
    }
    if watch && let Some(video) = &r.last_export_video {
        let video = video.to_string_lossy().into_owned();
        if let Some(open) = &app.services.open_url
            && let Err(e) = open(&video)
        {
            log::info!("{}", crate::i18n::fmt(tl!("Could not open the video: {error}"), &[("error", &e)]));
        }
    }
    if reveal && let Some(s) = &r.session {
        let folder = s.folder.to_string_lossy().into_owned();
        let opened = app.services.open_url.as_ref().map(|open| open(&folder));
        if let Some(Err(e)) = opened {
            log::info!("{}", crate::i18n::fmt(tl!("Could not open the folder: {error}"), &[("error", &e)]));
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

    fn harness() -> Harness<'static, Box<PhotocraftApp>> {
        let mut h = Harness::builder().with_context(app().ctx().clone()).with_size(vec2(900.0, 700.0)).build_ui_state(
            |ui, app: &mut Box<PhotocraftApp>| {
                let ctx = ui.ctx().clone();
                crate::timelapse::tick(app, &ctx);
                crate::timelapse::panel(app, ui);
                crate::timelapse::overlay_windows(app, &ctx);
            },
            app(),
        );
        h.run_steps(2);
        h
    }

    #[test]
    fn mini_bar_action_buttons_do_not_overlap() {
        let h = harness();
        let rect = |label: &str| {
            h.query_all_by_role(Role::Button)
                .find(|n| n.accesskit_node().label().as_deref() == Some(label))
                .unwrap_or_else(|| panic!("no button {label:?}"))
                .rect()
        };
        let start = rect("Start Recording");
        let export = rect("Export");
        let folder = rect("Open frames folder");
        let settings = rect("Settings");
        assert!(start.right() <= export.left(), "Start and Export overlap");
        assert!(export.right() <= folder.left() && folder.right() <= settings.left(), "action buttons overlap");
    }

    #[test]
    fn reopening_a_document_loads_its_session_without_starting() {
        let dir = tempfile::tempdir().unwrap();
        let doc_path = dir.path().join("reopen.png");
        let folder = dir.path().join("reopen_timelapse");
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(folder.join("session.json"), r#"{"sessionId":"x","frameCount":3,"referenceTag":"REF_"}"#).unwrap();
        for n in 1..=3 {
            std::fs::write(folder.join(frame_name(n)), b"x").unwrap();
        }
        let mut h = harness();
        h.state_mut().run("file.new", json!({"width": 64, "height": 64, "background": "white"})).unwrap();
        h.state_mut().session.active_mut().unwrap().path = Some(doc_path.to_string_lossy().into_owned());
        h.run_steps(3);
        let handle = Timelapse::handle(h.state());
        let r = lock(&handle);
        assert_eq!(r.session.as_ref().unwrap().state.frame_count, 3, "saved frames must load on reopen");
        assert!(!r.recording, "loading must not start recording when auto-start is off");
    }

    #[test]
    fn new_session_inherits_draft_settings() {
        let dir = tempfile::tempdir().unwrap();
        let mut h = harness();
        {
            let handle = Timelapse::handle(h.state());
            let mut r = lock(&handle);
            r.interval_edit = 5.0;
            r.tag_edit = "SKETCH_".into();
            r.auto_start_setting = false;
        }
        h.state_mut().run("file.new", json!({"width": 64, "height": 64, "background": "white"})).unwrap();
        let path = dir.path().join("draft.png");
        h.state_mut().session.active_mut().unwrap().path = Some(path.to_string_lossy().into_owned());
        menu(h.state_mut(), "window.timelapse", &json!({"record": true})).unwrap().unwrap();
        menu(h.state_mut(), "window.timelapse", &json!({"record": false})).unwrap().unwrap();
        h.run_steps(3);
        let handle = Timelapse::handle(h.state());
        let r = lock(&handle);
        let state = &r.session.as_ref().unwrap().state;
        assert_eq!(state.interval_seconds, 5);
        assert_eq!(state.reference_tag, "SKETCH_");
        assert!(!state.auto_start);
    }

    #[test]
    fn settings_icon_opens_the_settings_window() {
        let mut h = harness();
        h.get_by_role_and_label(Role::Button, "Settings").click();
        h.run_steps(2);
        assert!(lock(&Timelapse::handle(h.state())).workbench_open, "the Settings icon must open the window");
    }

    #[test]
    fn auto_start_checkbox_survives_frames_without_a_session() {
        let mut h = harness();
        menu(h.state_mut(), "timelapse.exportWorkbench", &json!({})).unwrap().unwrap();
        h.run_steps(2);
        let label = "Record automatically";
        h.get_by_role_and_label(Role::CheckBox, label).click();
        h.run_steps(3);
        assert!(lock(&Timelapse::handle(h.state())).auto_start_setting, "the toggle must stick without a session");
        assert_eq!(h.get_by_role_and_label(Role::CheckBox, label).accesskit_node().toggled(), Some(Toggled::True));
    }

    #[test]
    fn settings_values_survive_frames_without_a_session() {
        let mut h = harness();
        menu(h.state_mut(), "timelapse.exportWorkbench", &json!({})).unwrap().unwrap();
        h.run_steps(2);
        lock(&Timelapse::handle(h.state())).wb.target = 45.0;
        h.run_steps(4);
        assert_eq!(lock(&Timelapse::handle(h.state())).wb.target, 45.0, "an edit must not snap back");
        h.query_all_by_label("Output").next().unwrap_or_else(|| panic!("Settings has no Output selector"));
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
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(frame_name(1));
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
    }

    #[test]
    fn session_folder_sits_next_to_the_file() {
        let (folder, name) = session_folder(Path::new("C:/art/piece.v2.psd")).unwrap();
        assert_eq!(folder, Path::new("C:/art/piece.v2_timelapse"));
        assert_eq!(name, "piece.v2.psd");
    }

    #[test]
    fn colliding_stems_use_separate_folders() {
        let a = session_folder(Path::new("C:/art/piece.psd")).unwrap().0;
        let b = alternate_folder(Path::new("C:/art/piece.png"));
        assert_ne!(a, b);
        assert!(b.to_string_lossy().contains("piece_png_timelapse"));
    }

    #[test]
    fn video_size_fits_and_stays_even() {
        assert_eq!(video_size((4000, 3000), "original"), (2560, 1920));
        assert_eq!(video_size((1001, 777), "original"), (1000, 776));
        assert_eq!(video_size((3000, 9000), "original"), (852, 2560));
        // Resolution caps the short side and keeps the artboard's ratio; it never enlarges.
        assert_eq!(video_size((4000, 4000), "720"), (720, 720));
        assert_eq!(video_size((4000, 3000), "1080"), (1440, 1080));
        assert_eq!(video_size((3840, 2160), "1440"), (2560, 1440), "16:9 artboards reach the 1440p preset");
        assert_eq!(video_size((800, 600), "1080"), (800, 600));
    }

    #[test]
    fn reads_a_saved_session_and_keeps_unknown_fields() {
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
        assert!(!s.auto_clean);
    }

    #[test]
    fn sped_up_job_fits_the_target_length() {
        let opts =
            ExportOptions { frames: 900, width: 1920, height: 1080, playback_fps: 24, target_seconds: 30.0, hold_seconds: 0.0, preview_seconds: 0.0, crf: 23 };
        let jobs = ffmpeg_jobs(opts, Path::new("."), "both");
        assert_eq!(jobs[1].1[jobs[1].1.iter().position(|a| a == "-framerate").unwrap() + 1], "30.000");
        assert!(jobs[0].1.contains(&"24".to_string()));
        assert_eq!(jobs[1].0, "sped_up_30s.mp4");
    }

    fn attached() -> Attached {
        Attached {
            doc: photocraft_doc::DocId::fresh(),
            path: "/tmp/test.psd".into(),
            name: "test.psd".into(),
            folder: std::env::temp_dir().join(format!("photocraft-tl-stop-{}", std::process::id())),
            state: SessionFile::fresh(),
            bytes: 0,
        }
    }

    #[test]
    fn starting_again_clears_the_watch_slot() {
        let mut r = Recorder { export: Some(Arc::new(Mutex::new(("done".into(), true, true, true)))), export_notified: true, ..Default::default() };
        let mut app = PhotocraftApp::new(photocraft_engine::Session::new(), crate::Services::default());
        let _ = r.set_recording(&mut app, true);
        assert!(r.export.is_none(), "Watch must flip back to Export on Start");
        assert!(!r.export_notified);
    }

    #[test]
    fn clip_time_comes_from_frames_and_fps() {
        let mut state = SessionFile::fresh();
        state.frame_count = 214;
        state.playback_fps = 24;
        assert!((clip_seconds(&state, 214) - (214.0 / 24.0 + 3.0)).abs() < 0.001);
        state.output_mode = "sped".into();
        state.length_mode = "custom".into();
        state.target_seconds = 30.0;
        // A target longer than the natural clip must not stretch it; preview and hold are included.
        assert!((clip_seconds(&state, 214) - (214.0 / 24.0 + 3.0)).abs() < 0.001);
    }

    #[test]
    fn clearing_frames_resets_the_session_and_keeps_the_folder() {
        let mut r = Recorder::default();
        let dir = tempfile::tempdir().unwrap();
        let mut attached = attached();
        attached.folder = dir.path().to_path_buf();
        attached.state.frame_count = 5;
        attached.bytes = 500;
        std::fs::write(dir.path().join("frame_000001.jpg"), b"x").unwrap();
        std::fs::write(dir.path().join("frame_000002.jpg.part"), b"x").unwrap();
        std::fs::write(dir.path().join("session.json"), b"{}").unwrap();
        r.session = Some(attached);
        r.clear_frames().unwrap();
        let session = r.session.as_ref().unwrap();
        assert_eq!(session.state.frame_count, 0);
        assert_eq!(session.bytes, 0);
        assert!(!dir.path().join("frame_000001.jpg").exists());
        assert!(!dir.path().join("frame_000002.jpg.part").exists(), "interrupted writes must be cleaned too");
        let text = std::fs::read_to_string(dir.path().join("session.json")).unwrap();
        assert!(text.contains("\"frameCount\": 0"));
    }

    #[test]
    fn a_failed_export_never_inherits_clean_pending() {
        let mut r = Recorder {
            cleanup: Some(ExportCleanup { source: PathBuf::from("unused"), up_to: 1, doc: DocId::fresh() }),
            export: Some(Arc::new(Mutex::new(("failed".into(), true, false, false)))),
            ..Default::default()
        };
        let mut app = PhotocraftApp::new(photocraft_engine::Session::new(), crate::Services::default());
        r.finish_export(&mut app);
        assert!(r.cleanup.is_none(), "the cleanup target must clear even on failure");
    }

    #[test]
    fn a_successful_clean_clears_the_session() {
        let dir = tempfile::tempdir().unwrap();
        let mut attached = attached();
        attached.folder = dir.path().to_path_buf();
        attached.state.frame_count = 4;
        let mut r = Recorder {
            cleanup: Some(ExportCleanup { source: dir.path().to_path_buf(), up_to: 4, doc: attached.doc }),
            export: Some(Arc::new(Mutex::new(("done".into(), true, true, true)))),
            session: Some(attached),
            ..Default::default()
        };
        let mut app = PhotocraftApp::new(photocraft_engine::Session::new(), crate::Services::default());
        r.finish_export(&mut app);
        assert!(r.cleanup.is_none());
        assert_eq!(r.session.as_ref().unwrap().state.frame_count, 0, "cleaning keeps the session attached");
    }

    #[test]
    fn cleanup_removes_only_numbered_frames_up_to_the_export() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("frame_000001.jpg"), b"x").unwrap();
        std::fs::write(dir.path().join("frame_000002.jpg.part"), b"x").unwrap();
        std::fs::write(dir.path().join("frame_notes.txt"), b"keep").unwrap();
        std::fs::write(dir.path().join("session.json"), b"{}").unwrap();
        clean_frames(dir.path(), Some(1)).unwrap();
        assert!(!dir.path().join("frame_000001.jpg").exists());
        assert!(dir.path().join("frame_000002.jpg.part").exists(), "frames after the export stay");
        assert!(dir.path().join("frame_notes.txt").exists(), "unrelated files stay");
        assert!(dir.path().join("session.json").exists(), "settings survive frame cleanup");
        clean_frames(dir.path(), None).unwrap();
        assert!(!dir.path().join("frame_000002.jpg.part").exists());
    }

    #[test]
    fn preview_hold_and_main_frames_use_their_own_rates() {
        let opts =
            ExportOptions { frames: 900, width: 640, height: 640, playback_fps: 24, target_seconds: 30.0, hold_seconds: 2.0, preview_seconds: 1.0, crf: 23 };
        let jobs = ffmpeg_jobs(opts, Path::new("exports/1"), "sped");
        let args = &jobs[0].1;
        let graph = args.iter().find(|a| a.contains("concat=n=")).unwrap();
        assert!(graph.contains("setpts=N/(24.000*TB)[prev]"), "preview uses playback FPS");
        assert!(graph.contains("setpts=N/(24.000*TB)[tail]"), "hold uses playback FPS");
        assert!(graph.contains("setpts=N/(30.000*TB)[main]"), "the sped main sequence uses its own rate");
        let at = args.iter().position(|a| a == "frame_%06d.jpg").unwrap();
        assert_eq!(args[at - 2], "30.000", "the main input carries the sped rate");
        assert_eq!(args[at - 3], "-framerate");
    }

    #[test]
    fn watch_target_matches_the_output_mode() {
        assert_eq!(primary_video("full", "sped_up_30s.mp4"), "full_timelapse.mp4");
        assert_eq!(primary_video("both", "sped_up_30s.mp4"), "full_timelapse.mp4");
        assert_eq!(primary_video("sped", "sped_up_30s.mp4"), "sped_up_30s.mp4");
    }

    #[test]
    fn output_mode_selects_only_the_requested_clips() {
        let opts =
            ExportOptions { frames: 24, width: 640, height: 640, playback_fps: 24, target_seconds: 1.0, hold_seconds: 0.0, preview_seconds: 0.0, crf: 23 };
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
        let opts =
            ExportOptions { frames: 12, width: 640, height: 640, playback_fps: 24, target_seconds: 30.0, hold_seconds: 0.0, preview_seconds: 0.0, crf: 23 };
        let jobs = ffmpeg_jobs(opts, Path::new("."), "both");
        assert_eq!(jobs[1].1[jobs[1].1.iter().position(|a| a == "-framerate").unwrap() + 1], "24.000");
    }

    #[test]
    fn preview_and_hold_are_rendered_by_ffmpeg() {
        let opts =
            ExportOptions { frames: 12, width: 640, height: 640, playback_fps: 24, target_seconds: 15.0, hold_seconds: 2.0, preview_seconds: 1.0, crf: 18 };
        let jobs = ffmpeg_jobs(opts, Path::new("."), "both");
        let full = &jobs[0].1;
        assert!(full.iter().any(|a| a == "frame_000012.jpg"), "preview is the finished frame");
        assert!(full.iter().any(|a| a.contains("concat=n=3")), "preview, frames and hold are concatenated");
        assert_eq!(full.iter().filter(|a| **a == "frame_000012.jpg").count(), 2, "the finished frame is both preview and hold");
        assert!(full.iter().any(|a| a == "18"), "high quality uses CRF 18");
    }
}

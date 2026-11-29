# Timelapse panel UX/UI — changelog

Working folder for the native Window › Timelapse panel that lives on branch
`timelapse-native-stroke` (base: PR #5899 by @VegaEX, plus local commits).

All design iterations are kept here so the decisions are auditable. The latest
approved direction is **v6 — research-backed export settings**; earlier versions are retained for history.

---

## v6 — research-backed export settings (current direction)

**Files**
- `designs/timelapse-panel-export-settings.figcraft`
- `previews/timelapse-panel-export-settings.png`

**What changed from v5**
- **Removed "Preset — Original ratio".** The artboard already defines the ratio; a ratio preset
  was invented noise. Confirmed against Krita, PixelRec and PSFlow: none exposes an output-ratio
  control for artboard capture. Ratio/framing presets only exist for fixed social formats
  (crop/pad to 16:9 or 9:16), a separate feature.
- **Resolution** is now the only size control: Original / 720p / 1080p / 1440p, applied to the
  short side, preserving the artboard ratio, never upscaling (Krita Resize, PSFlow short-side
  presets, PixelRec 720/1080/1440).
- **Hold final frame** changed from 0 s to **2 s** (Krita Extend End Result, PSFlow outro; both
  recommend 2–5 s so the finished piece is viewable).
- **Show finished frame first — 1 s** added (Krita Result Preview, PSFlow intro).
- **Quality — Standard (CRF 23) / High (CRF 18)** added (Krita MP4 x264; PSFlow Standard/High).
- Deferred list updated to: trim, exclude frames, speed edit, suggest 15 s.

**Research receipts**
- Krita manual, Recorder Docker — Export Options: Input FPS, Video FPS, Extend End Result,
  Enable Result Preview, Resize, Render As (MP4 x264), Video Duration, Watch / Show in folder /
  Remove recordings. https://docs.krita.org/en/reference_manual/dockers/recorder_docker.html
- PixelRec — resolution 720/1080/1440/4K, MP4 H.264, adjustable speed, frame count.
  https://pixelrec.com
- PSFlow usage — target length, resolution on the short side with no upscale, aspect framing for
  destinations, MP4 Standard/High, lossless MKV, Video Workbench with trim/exclude.
  https://psflow.io/usage and https://psflow.io/blog/how-to-record-a-timelapse-in-photoshop

**Implementation in code**
- `session.json` carries `exportResolution`, `targetSeconds`, `playbackFps`, `holdSeconds`,
  `previewSeconds`, `quality`, `autoClean`, `autoStart` (all defaulted, old sessions stay readable).
- `ffmpeg_jobs()` builds two H.264 jobs with explicit `setpts`, `concat`, `tpad` for the preview
  and final-frame hold, and CRF from the quality setting.
- The panel is now a registered dock panel; the mini bar is pinned at the top, Export is on it,
  and the external workbench/dev overlay are separate windows. The mini bar uses the app's SVG
  icon buttons (play/pause, image, chevron, warning), not missing Unicode glyphs.

**Verification**
- Headless `egui_kittest` tests render the mini bar at a 292 px dock width and assert the three
  buttons do not overlap, and that a workbench edit survives subsequent frames without a session.
- Real app run under Xvfb with a saved document: panel registered in the dock (History group,
  draggable to a side dock); Start → stroke → Stop produced frames and a `session.json` carrying all export fields;
  typing `45` into Target length persisted across frames; Expand and scrolling reached all
  settings with the mini bar still pinned.

### Timer and length corrections
- The mini-bar clock now accumulates **recording time only** (`recordingSeconds` in `session.json`)
  and freezes on Stop. It was previously computed from session creation, so it kept running while
  stopped; repaints are now requested while recording so it also ticks while idle.
- **Target length can only speed frames up**, never stretch them: the export rate is
  `max(playbackFPS, frames/target)`. Default length mode is **Natural — frames at playback FPS**
  (Krita/Fresco behavior); 15/30/60 s and Custom remain explicit speed presets. This avoids
  duplicating every frame of a short drawing into a long, choppy clip.
- Research: Krita's Export dialog exposes Input FPS and Video FPS with duration `frames / inputFPS`
  and warns that few frames + high FPS makes a tiny video; Adobe Fresco exports the captured frames
  and sends them to Premiere to adjust duration; PixelRec Ultra offers 15/30/60 s or full length
  with explicit 0.25×–8× timeline speed edits. None silently stretches a short session.
- The final-frame hold is now a third concatenated input of the finished frame: `tpad` after
  `concat` silently emitted no frames. Verified: 4 frames at 24 fps + 1 s preview + 2 s hold
  exported as ~3.1 s MP4s, not 30 s.
- More edge cases closed: every stop path (including the document being closed) banks elapsed
  time and clears the clock; whole seconds are persisted while recording so a crash does not lose
  the timer; a failed export no longer leaves a stale auto-clean pending; the auto-start toggle is
  owned by the recorder so it does not snap back before a session exists; natural mode under one
  second names its clip `sped_up_natural.mp4` instead of `sped_up_0s.mp4`.
- The panel stays in the History dock group rather than adding a fifth expanded column: adding that
  column changed the default workspace enough to break unrelated Layers-panel tests, so the panel
  remains dockable/draggable without altering the built-in layout.

### v7.2 — reopen loads the saved session
- On launch, opening a saved document now attaches its `session.json` immediately, even when
  auto-start is off. Previously the recorder stayed unattached until Start, so the panel showed
  "no session" and `Clean frames now` was disabled after a restart.
- Verified end-to-end: record → close → reopen shows the saved frame count with Export and Clean
  enabled; clicking Clean removes frames and resets the count to 0 without pressing Start.

### v7.1 — clean resets the session
- `Clean frames now` (and auto-clean after export) now reset `frameCount` and `bytes` to 0 and
  rewrite `session.json`, instead of deleting frame files while leaving the old count in memory.
  Without this, a new recording resumed at the old frame number and the next export re-used the
  deleted frames. The session stays attached so the folder button keeps working.
- Verified end-to-end: after cleaning, frames are gone, `session.json` reports 0 frames, and the
  control channel reports `frames: 0`.

### v7 — minimal panel, one Settings menu (superseded)
- The panel is now only a mini bar: row 1 shows the state dot, document icon + truncated name and
  the error badge; row 2 shows frames, size and clip time with icons; row 3 has Start/Stop, the
  shared Export/Watch slot, an icon-only frames-folder button and an icon-only Settings button.
- Expand/Collapse and the panel's settings section are gone. Every setting lives in the external
  window, now simply called **Settings**.
- The mini clock is **clip length**, not painting time: full/both mode shows `frames ÷ playback FPS`,
  sped-only mode shows the chosen target. It updates as soon as playback FPS or output mode changes.
  Wall-clock and idle-pause state were removed entirely.
- `Watch` replaced `Export` after a successful render; pressing Start flips it back. Export and Watch
  are no longer duplicated inside Settings.
- Settings shows Output above the playback controls and hides Length when Output is Full clip only,
  since length has no effect on a full-clip render.

### v6.1 — sketch-driven cleanup (superseded)
- The mini-bar clock now measures **painting time**, not recording wall time: it pauses after three
  quiet seconds and resumes on the next edit. Verified over the control channel: `elapsed: 4` both
  6 s and 12 s after the last stroke.
- Removed **Capture Frame Now** from the panel — a frame is captured for every committed edit, so
  the button was redundant. The control-channel `capture` command remains.
- Export completion is now unmistakable: a pinned green check, `Export complete · <file> in <folder>`,
  and a **Watch video** button that stays visible without scrolling.
- Added **Open video after export** (default off) and an **Output** selector:
  Full clip only (default) / Sped clip only / Both clips. The full clip preserves every captured
  frame at playback FPS and can be edited later; the sped clip and the original two-file output are
  opt-in.
- **Export settings** and **Open Frames Folder** are now framed buttons side by side under EXPORT,
  matching the updated sketch and the workbench's Export MP4 / Watch / folder buttons.
- Every export writes to a new timestamped `exports/<ms>/` folder, so re-exporting no longer
  overwrites the previous videos. Verified: two exports produced two separate folders with both MP4s.
- Added hover explanations to every setting and button, including the side-by-side interval and
  reference-prefix fields (still data entry, as in the updated sketch).
- Workbench **Show folder** now opens the exported-video folder, not the frames folder.

---

## v5 — mini-export (superseded)

**Files**
- `designs/timelapse-panel-mini-export.figcraft`
- `previews/timelapse-panel-mini-export.png`

**What changed from v4**
- **Export is now on the mini bar**, at the top right: a small `Export ▸` button
  next to `Expand ▾`. Export is no longer buried in the expanded settings.
- The expanded panel's export row now reads `Export settings →`, pointing to the
  external workbench.
- The external export workbench gained **real, implementable settings**:
  - Preset — Original ratio
  - Resolution — 720p / 1080p / Original
  - Full video FPS — 24
  - Sped clip length — 30 s
  - Hold final frame — 0 s
  - Auto-clean frames after export — default off
  - Frame summary: count, document size, estimated bytes
  - Actions: Export MP4 / Watch / Show folder
  - Explicitly deferred: timeline trim, speed edit, "suggest 15 s"

**Decisions locked**
- Start/Stop remains **manual by default**. Auto-start is a setting, default off.
- Mini bar is the default UI state; expanding keeps the mini bar pinned at top.
- Development log is **not** in the panel. It lives in an external dev overlay
  (`Ctrl+Shift+L`) and errors surface as a badge on the mini bar.
- Export workbench is external (Window menu / Export Video…), not part of the
  recording panel.

---

## v4 — mini-first / divergent concepts

**Files**
- `designs/timelapse-panel-mini-first.figcraft`, `previews/timelapse-panel-mini-first.png`
- `designs/timelapse-ux-concepts.figcraft`, `previews/timelapse-ux-concepts.png`

Divergent concepts explored:
- **A Mini bar** — Krita-style REC indicator / PixelRec mini bar; ambient status.
- **B Session docker** — Krita recordings manager + PixelRec panel; session control.
- **C Export workbench** — PixelRec Ultra post-production timeline; deferred to later.
- **D Dev overlay** — developer-only event log, external to the UI.

Recommendation adopted: **A + B + D**, with C kept as a future feature.

Research receipts used for this decision:
- Krita manual, Recorder Docker:
  https://docs.krita.org/en/reference_manual/dockers/recorder_docker.html
  — capture on document change, minimum interval, status-bar REC indicator,
  separate recordings manager, export dialog, post-export Watch / Show folder /
  Remove recordings.
- Krita recorder enhancements MR !522:
  https://invent.kde.org/graphics/krita/-/merge_requests/522
  — per-document snapshot directories, status indicator colors, export dialog states.
- PixelRec: https://pixelrec.com and
  https://pixelrec.com/photoshop-timelapse-plugin
  — automatic per-stroke recording, mini bar with frames + painting time + Pause,
  no Start button in Ultra, separate Export, Empty, no log.
- PSFlow: https://psflow.io/usage
  — big Record button, panel can be closed while recording, history tab for count/size,
  interval 0 = every action, export workbench.

Key conclusion: **none of the reference tools put a log in the recording UI**.
Our panel log was a development artifact, so it was moved out of the default UI.

---

## v3 — annotated actual panel

**Files**
- `designs/timelapse-panel-annotated.figcraft`
- `previews/timelapse-panel-annotated.png`

Added 12 pinned comment threads and a visible notes board describing what each
real UI element does, why it exists, and what is missing.

Gaps identified:
- no Pause / Reset
- no live frame thumbnail
- no elapsed duration or fps
- no export presets / fps / resolution in-panel
- no auto-clean toggle
- no per-stroke visual feedback

---

## v2 — faithful reproduction of the real panel

**Files**
- `designs/timelapse-panel-actual.figcraft`
- `previews/timelapse-panel-actual.png`
- `references/gui-final.png`, `references/gui.png` (real PhotoCraft screenshots)

Rebuilt after v1 was rejected for inventing colors and rounded corners. The panel
uses colors sampled from the actual screenshot:
- panel `#535353`
- buttons `#7D7D7D`
- input fields `#454545`
- text `#E8E8E8`

Geometry: 292×548 flat, square-cornered floating window matching the real panel.

---

## v1 — compact concept (rejected)

**Files**
- `designs/timelapse-panel-v1.figcraft`
- `designs/timelapse-panel-v2.figcraft`, `previews/timelapse-panel-v2.png`

An early concept with blue/green accents and rounded corners. It did **not** match
PhotoCraft's actual visual language and was discarded. Retained only to show why
the palette was later sampled from the real app.

---

## PR history and commit lineage

### Upstream PR #5899 — source of the work
Receipt: `https://github.com/storytold/photocraft/pull/5899`

| Field | Value |
|---|---|
| Title | Window › Timelapse: record a painting session as a video, with reference layers left out (#5004) |
| Author / head | `VegaEX/photocraft`, branch `feat/timelapse-recorder` |
| Head SHA | `ca57abc65d28105c0908dda7d0377c68dad92c84` |
| Created | 2026-10-14T23:48:48Z |
| Last updated | 2026-11-05T22:15:08Z |
| State | **open, not merged** |

Its single upstream commit:
- `ca57abc65d28105c0908dda7d0377c68dad92c84` (2026-10-14) — `feat(ui): Window › Timelapse records a painting session as a video (#5004)`. Introduced `crates/ui-egui/src/timelapse.rs`, JPEG frames into `<document>_timelapse/`, `session.json` resume, REF_ prefix hiding, worker-thread capture and ffmpeg export of `full_timelapse.mp4` + `sped_up_30s.mp4`. Original default was interval-based capture (20 s).

### Why we did not merge through the original PR
- #5899 remained open/unmerged and had one unaddressed CHANGES_REQUESTED review (`FredApps`, 2026-10-17): hard-coded log strings not via `tl!()`, conflicts with main, ffmpeg scope question.
- We took the work directly, rebased it onto current `main` (`ac2e39a063097f6760054554b834d58e14695044`), and kept the original commit as the base of our branch so authorship is preserved.

### Our fork and PR
Fork: `https://github.com/Reneromero08/photocraft`
Branch: `timelapse-native-stroke`
Draft PR: `https://github.com/Reneromero08/photocraft/pull/1`
- Created 2026-11-27T20:56:36Z; last updated 2026-11-27T21:15:00Z; state **open, draft**; base `main` ← head `timelapse-native-stroke`.
- Purpose: bot review (Greptile / CodeRabbit) and iteration before a direct upstream PR from our fork. No middleman PR into VegaEX's branch.

### Our branch commits (newest first, local)
| SHA | Date | Commit |
|---|---|---|
| `c6ae196265636f611ca8637c3418c9b5aa1242ba` | 2026-11-27 | `docs(ui): archive timelapse panel UX research and design iterations` (this folder) |
| `c2f3d305772c8e71fdc2a9582ac69d755de4d5b1` | 2026-11-27 | `test(ui): adapt timelapse tests to current LayerTree API and clean ID deprecations` |
| `e8750a2a42d3862abe27527b9f3bd2c23bd2462c` | 2026-11-27 | `fix(ui): port timelapse strings to i18n and adapt panel to current main` |
| `e5e2f6d7e81a03d715d3d7596819895cd88629dd` | 2026-11-24 | `fix(ui): stroke-event-driven timelapse capture (debounce 0 = every revision)` |
| `4cd071fc6274604c135545679a2f37a3924bcc16` | 2026-10-14 | original PR #5899 implementation (rebased, author preserved) |
| `ac2e39a063097f6760054554b834d58e14695044` | 2026-11-25 | base: `origin/main` at rebase time |

### Verification on that tree
- `cargo build --release -p photocraft -j 2` — clean
- `cargo test -p photocraft-ui-egui --lib timelapse -j 2` — 9 passed
- end-to-end control-channel test — 30 strokes → 26 frames, filter captured,
  both MP4s valid, zoom-independent artboard capture

Current export implementation is still the simple two-MP4 export (24 fps full clip
+ 30 s sped clip). The richer export settings in v5 are a design target, not yet
implemented. All commits are local / on the fork; nothing was pushed to upstream.

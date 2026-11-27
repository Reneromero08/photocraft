# Timelapse panel UX/UI — changelog

Working folder for the native Window › Timelapse panel that lives on branch
`timelapse-native-stroke` (base: PR #5899 by @VegaEX, plus local commits).

All design iterations are kept here so the decisions are auditable. The latest
approved direction is **v5 — mini-export**; earlier versions are retained for history.

---

## v5 — mini-export (current direction)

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

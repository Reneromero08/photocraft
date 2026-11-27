# Timelapse panel UX/UI archive

This folder holds the design history for the native **Window › Timelapse** panel.

- `CHANGELOG.md` — chronological decisions, research receipts, and the current direction.
- `designs/` — FigCraft source files (`.figcraft`), newest first is `timelapse-panel-mini-export.figcraft`.
- `previews/` — exported PNG previews of each design iteration.
- `references/` — screenshots sampled from the real PhotoCraft panel.

## Current direction (v5 — mini-export)

1. **Mini bar by default** — status, frames, time, Start (manual) and Export.
2. **Expand keeps the mini pinned at top** — session info, settings, last-event line.
3. **Manual start is the default** — "Record automatically" is an opt-in setting, off by default.
4. **Export is on the mini bar** and opens an external workbench with real settings:
   preset, resolution, full-video FPS, sped clip length, hold final frame,
   auto-clean (off), and post-export Watch / Show folder.
5. **Dev overlay is external** (`Ctrl+Shift+L`) — no log in the panel; errors appear as a badge.

The FigCraft files are editable design artifacts, not code. The code state they refer
to is the local branch `timelapse-native-stroke`; see `CHANGELOG.md` for commit SHAs
and verification evidence.

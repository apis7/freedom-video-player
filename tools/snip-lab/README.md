# FVP Snip Lab

A small, separate test bench for **experimental snip types**. It never ships
with FVP and can't affect it — its own build, its own windows, its own data.

- Video plays in **mpv's own window** ("Snip Lab — video").
- The control window ("FVP Snip Lab") has: open file, play/pause, speed,
  volume, a click-to-seek timeline (snips red, replacement-source ranges blue),
  a snip editor, live engine stats, and a copyable log.
- Test snips are saved per video in the lab only.

## Run

From the repo root:

```
npm run lab:build                                   # build (debug, ~1 min after the first time)
tools\snip-lab\src-tauri\target\debug\snip-lab.exe  # run
```

or `npm run lab` for hot-reload dev mode (frontend edits apply live).

The VS Build Tools env must be loaded first (`. .\scripts\dev-env.ps1`).

## Adding an experiment

1. Create `src/engines/<name>.ts` implementing `SnipEngine` (see `types.ts`):
   `prepare()` (optional, runs when snips change) and `tick()` (runs ~60×/s
   with the live playback position).
2. Register it in `src/engines/index.ts`.

Backend helpers available to engines (`Ctx`): `seek`, `setVolume` (duck
mpv's volume), `extractAudio` (cut a time range of the file to WAV bytes via a
separate decoder), and a shared WebAudio `AudioContext`.

## Current experiments

| Engine | What it tests |
|---|---|
| Audio replace (new design) | Pre-rendered nearby audio played over the snip with a crossfade while mpv is ducked. Stats show **drift** (clip vs. where it should be) and resync count. |
| Skip (baseline) | What FVP does today — for comparison. |

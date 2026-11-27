# Freedom Video Player

A cross-platform video player with profile-based filtering. Create or
share `.free` profiles to automate modified playback of your own video
files without modifying them.

> *Freedom Video Player. Helping you hit the "skip" button.*
> 
https://github.com/user-attachments/assets/c32f8c10-a10b-465a-9b04-07d98bdc7679
<sub>Demo footage: *Sprite Fright* © Blender Foundation | studio.blender.org — CC BY 4.0</sub>


## Status

Alpha. Windows-first (Chapter 1). Daily-driver usable for the
maintainer; rough edges remain — the library DB schema is still
actively migrating, so expect occasional churn until Chapter 2.

## Download

**Latest Windows installer (NSIS, x64):** see the
[Releases page](https://github.com/apis7/freedom-video-player/releases/latest).

After installing, FVP shows a one-time tip about the optional
Library Networking feature (see below).

## Library Networking

Share one library across multiple FVP installs (Windows now; Mac / iOS
/ Android later) on the same LAN. Set in `Settings → Library → Library
Networking` or the first-run wizard.

Three roles:
- **Standalone** (default) — library lives only on this device.
- **Host** — this device runs the FVP library service. Others connect to it.
- **Client** — connects to a Host on the LAN.

### Important: "Host" is the FVP install, not the storage location

The Host is the **device running FVP** with the library DB. Your media
files can (and usually do) live elsewhere — typically on a NAS that
all devices have mounted. The home folder on that NAS is just shared
storage for the poster cache, snapshots, and the Host's connection
info. **The NAS doesn't run FVP.**

So a common setup looks like:
- NAS: stores the videos + the FVP home folder (network share)
- Desktop / main laptop: FVP installed, runs as **Host**
- Other laptops, phones (future): FVP installed, run as **Client**

When the Host device is offline, Clients show a lockout overlay
(Player and Profile Creator modes still work). For 24/7 library
availability you'd need a second always-on device running FVP — a
future Linux/headless build would let the NAS itself be the Host.

The library SQLite DB itself stays LOCAL to the Host (SQLite over SMB
corrupts). The home folder on the share holds only the shared poster
cache, weekly DB snapshots, LAN auth token, and Host discovery info.

## Stack

- **Backend:** Rust + Tauri 2, libmpv2 4.1 wraps libmpv for playback
- **Frontend:** React 18 + TypeScript + Vite + Tailwind + Zustand 5
- **IPC:** Tauri commands (frontend → backend) + Tauri events (backend → frontend)
- **Platform glue (Windows):** intermediate STATIC child HWND hosts the
  libmpv render surface inside the Tauri webview; a WNDPROC subclass
  forwards right-clicks back to the frontend as a Tauri event

## Building

### Prerequisites

- Node 20+
- Rust stable (1.80+) — make sure `%USERPROFILE%\.cargo\bin` is on PATH
- Visual Studio Build Tools 2022 (for the MSVC linker on Windows)
- WebView2 Runtime (Win 10+ usually has it)
- **libmpv binary** — see `src-tauri/vendor/libmpv/README.md`.
  Not committed to the repo (~113 MB, exceeds GitHub's single-file limit).

### Dev workflow

```powershell
npm install
npm run tauri dev        # full app with Vite HMR + backend rebuild
```

Or build the dev binary directly without the Vite dev server — the
`build.rs` runs `npm run build` automatically when the frontend is
stale, so a bare `cargo build` always ships the latest UI inside the
binary:

```powershell
cargo build --manifest-path src-tauri/Cargo.toml
# launch: src-tauri/target/debug/fvp.exe
```

### Installer

```powershell
npm run tauri build
# output: src-tauri/target/release/bundle/nsis/Freedom Video Player_0.1.0_x64-setup.exe
```

Per-user NSIS installer, registers file associations for common video
extensions + `.free`.

## Repo layout

```
src/                   React + TypeScript frontend
src-tauri/             Rust backend (Tauri app)
  src/
    playback/          libmpv wrapper + audio overlay
    profile/           .free schema, signing, I/O
    fingerprint/       perceptual hash + match scoring
    autosnip/          subtitle keyword scanner
    commands/          Tauri command surface
    tmdb/              TMDb API client (movie info auto-fill)
  vendor/libmpv/       Binary not committed — see README there
  assets/              Bundled wordlists for AutoSnip
  icons/               App icons
md_files/              Spec documents (directives, UI plans, etc.)
WORDLISTS.md           Quick-reference for editing AutoSnip wordlists
UI_mockup/             Reference-only Claude Design mockup
```

## Documentation

- `CLAUDE.md` — Project guide for AI-assisted development
- `md_files/directives.md` — Source of truth for hotkeys + behavior
- `md_files/maps_rating_and_movie_info.md` — MAPS rating system spec
- `WORDLISTS.md` — Where + how to edit AutoSnip wordlists
- `md_files/website_specs.md` — Eventual sharing-site design

## License

TBD. All rights reserved during early development.

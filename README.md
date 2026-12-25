# ytm-client

A lightweight, memory-efficient YouTube Music desktop client written in Rust. Built to replace the heavy browser PWA (~511 MB RAM) with a native Slint desktop UI, `mpv` JSON IPC audio engine, and `ytmapi-rs`, keeping steady-state memory usage around **~43–45 MB RAM** (~6.7 MB for the Slint GUI itself, plus `mpv`).

## Features

- **Lightweight Slint desktop GUI (default):** Built with Slint's software renderer (`backend-winit` + `renderer-software`) to avoid GPU driver memory overhead—features a library & saved playlists sidebar (with `Playlist URL or ID` pinning and `×` unpinning), song search (`Play` / `+ Queue`), interactive queue view, and a bottom Now Playing bar with live seek and volume sliders.
- **Zero-auth mode & saved playlists:** Song search and public/unlisted playlists (by URL or ID) work out of the box without cookies or login. Pinned playlists are persisted in `%APPDATA%\ytm-client\saved_playlists.json` so launching `target\release\ytm-client.exe` from any folder works immediately.
- **OAuth auto-refresh (`--login`) & cookie fallback:** One-time `ytm-client --login` device-code flow saves an auto-refreshing OAuth token to `%APPDATA%\ytm-client\oauth.json` for synced account library playlists, with optional browser cookie fallback (`cookies.txt` / `browser.json` or `--cookies <path>`). Credentials are never logged and are ignored by Git by default.
- **Fast, low-memory audio playback:** Streams audio through `mpv` via Windows Named Pipe JSON IPC (`--no-video --idle --demuxer-max-bytes=15MiB`, cookieless streaming, fast-start audio-only flags). Includes background next-track URL prefetching and an in-memory 2.5-hour bounded `StreamCache` for near-instant `Next`, `Prev`, and auto-advance transitions, with seamless `ytdl_hook` fallback on cache miss/403, immediate stop on HTTP 429, and guaranteed `mpv.exe` cleanup on exit.
- **Interactive CLI fallback (`--cli`):** Full terminal interface with `search`, `play`, `playlists`, `playlist <n|id|url>`, `save-playlist`, `remove-playlist`, `queue`, `status`, `next`, `prev`, `seek`, `add`, `pause`, `resume`, `volume`, and `quit`.

## Prerequisites

Make sure the following are installed and available in your `PATH`:

- [Rust & Cargo](https://rustup.rs/)
- [mpv](https://mpv.io/)
- [yt-dlp](https://github.com/yt-dlp/yt-dlp) *(recommended: Python `pip install -U "yt-dlp[default]"` + `deno` for fast startup without PyInstaller overhead)*

## Setup

1. Clone the repository:
   ```bash
   git clone https://github.com/Emiliovo115/ytm-client.git
   cd ytm-client
   ```
2. *(Optional, for synced account playlists)* Run one-time OAuth setup:
   ```powershell
   cargo run -- --login
   ```
   This saves an auto-refreshing token to `%APPDATA%\ytm-client\oauth.json`. Alternatively, you can place a browser `Cookie` header in `%APPDATA%\ytm-client\cookies.txt` (or `./cookies.txt`), or skip auth entirely to use zero-auth search and saved public/unlisted playlists.

## Usage

- **Desktop GUI (default):**
  ```powershell
  cargo run
  # or build a standalone release binary:
  cargo build --release
  ```
- **One-time OAuth login:**
  ```powershell
  cargo run -- --login
  ```
- **CLI mode:**
  ```powershell
  cargo run -- --cli
  cargo run -- --cli <video_id> [video_id ...]
  ```
- **Custom cookies override:**
  ```powershell
  cargo run -- --cookies ./cookies.txt
  ```

## Roadmap

- [x] **Phase 1:** Core `mpv` JSON IPC playback engine, `ytdl_hook` streaming, HTTP 403 single-retry, HTTP 429 stop, clean process shutdown.
- [x] **Phase 2:** `Track` / `Queue` model, auto-advance, `next`/`prev`, `seek`, and `mpv` property observation (`time-pos`, `duration`, `pause`, `volume`).
- [x] **Phase 3:** `ytmapi-rs` integration for song search, library playlists, and full track metadata.
- [x] **Phase 4:** Lightweight Slint desktop GUI (~6.7 MB GUI / ~43–45 MB total RAM) with `--cli` mode preserved.
- [x] **Phase 5:** Zero-auth mode, `%APPDATA%\ytm-client\` persistence, saved public/unlisted playlists by URL/ID, `--login` OAuth with auto-refresh, background next-track prefetching (`StreamCache`), and fast-start `mpv` flags.

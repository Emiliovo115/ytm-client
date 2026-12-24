# ytm-client

A lightweight, memory-efficient YouTube Music desktop client written in Rust. Built to replace the heavy browser PWA (~511 MB RAM) with a native Slint desktop UI, `mpv` JSON IPC audio engine, and `ytmapi-rs`, keeping total memory usage around **~37 MB RAM** (including `mpv`).

## Features

- **Lightweight Slint desktop GUI (default):** Built with Slint's software renderer (`backend-winit` + `renderer-software`) to avoid GPU driver memory overhead—features a library playlists sidebar, song search (`Play` / `+ Queue`), interactive queue view, and a bottom Now Playing bar with seek and volume sliders.
- **Interactive CLI fallback (`--cli`):** Full terminal interface with `search`, `play`, `playlists`, `playlist`, `queue`, `status`, `next`, `prev`, `seek`, `add`, `pause`, `resume`, `volume`, and `quit`.
- **Low-memory audio playback:** Streams audio through `mpv` via Windows Named Pipe JSON IPC and `ytdl_hook` (`--no-video --idle --demuxer-max-bytes=15MiB`, cookieless streaming, automatic single retry on HTTP 403, immediate stop on HTTP 429, and guaranteed `mpv.exe` cleanup on exit).
- **YouTube Music integration (`ytmapi-rs`):** Search songs, browse your library playlists, and load full playlists directly into the playback queue with artist, title, and duration metadata.
- **Privacy-first auth:** Uses local browser cookies (`cookies.txt` / `browser.json`) strictly for `ytmapi-rs` metadata queries, ignored by Git by default.

## Prerequisites

Make sure the following are installed and available in your `PATH`:

- [Rust & Cargo](https://rustup.rs/)
- [mpv](https://mpv.io/)
- [yt-dlp](https://github.com/yt-dlp/yt-dlp)

## Setup

1. Clone the repository:
   ```bash
   git clone https://github.com/Emiliovo115/ytm-client.git
   cd ytm-client
   ```
2. *(Optional, for search & library playlists)* Copy your `Cookie` request header from a signed-in `music.youtube.com` request (browser DevTools → Network → any `youtubei/v1/browse` request → `Cookie` header) into `cookies.txt` in the project root (or pass `--cookies <path>` / set `YTM_COOKIES_PATH`).

## Usage

- **Desktop GUI (default):**
  ```powershell
  cargo run
  ```
- **CLI mode:**
  ```powershell
  cargo run -- --cli
  cargo run -- --cli <video_id> [video_id ...]
  ```
- **Custom cookies file:**
  ```powershell
  cargo run -- --cookies ./cookies.txt
  ```

## Roadmap

- [x] **Phase 1:** Core `mpv` JSON IPC playback engine, `ytdl_hook` streaming, HTTP 403 single-retry, HTTP 429 stop, clean process shutdown.
- [x] **Phase 2:** `Track` / `Queue` model, auto-advance, `next`/`prev`, `seek`, and `mpv` property observation (`time-pos`, `duration`, `pause`, `volume`).
- [x] **Phase 3:** `ytmapi-rs` integration with browser cookies for song search, library playlists, and full track metadata.
- [x] **Phase 4:** Lightweight Slint desktop GUI (~37 MB total RAM) with `--cli` mode preserved.

# ytm-client

A lightweight, memory-efficient YouTube Music client written in Rust. Built to replace the heavy browser PWA (~511 MB RAM) with a fast native audio engine using `mpv` JSON IPC and `ytmapi-rs`, keeping total memory usage around **~50 MB RAM**.

## Features

- **Low-memory audio playback:** Streams audio through `mpv` via JSON IPC and `ytdl_hook` (cookieless streaming, automatic single retry on HTTP 403, and clean stop on HTTP 429).
- **Queue & playback controls:** Full track queue with auto-advance, `next`, `prev`, `seek` (relative, absolute, or `mm:ss`), `pause`/`resume`, `volume`, and live `status`.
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
   git clone [https://github.com/Emiliovo115/ytm-client.git](https://github.com/Emiliovo115/ytm-client.git)
   cd ytm-client

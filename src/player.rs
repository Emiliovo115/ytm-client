use std::collections::VecDeque;

use tokio::sync::mpsc;

use crate::error::{ClientError, HttpErrorCode, detect_http_error};
use crate::mpv::{MpvClient, MpvEvent};
use crate::ytdlp;

const MAX_403_RETRIES: u8 = 1;

/// High-level playback events emitted by [`Player`] for any frontend (CLI now, Slint later).
#[derive(Debug, Clone)]
pub enum PlayerEvent {
    LoadingTrack {
        video_id: String,
    },
    Status(String),
    Playing {
        video_id: String,
    },
    RetryingAfter403 {
        detail: String,
    },
    RateLimited429 {
        detail: String,
    },
    PlaybackFinished,
    PlaybackError(String),
    MpvExited,
}

/// Coordinates `mpv` playback using `mpv`'s built-in `ytdl_hook`, including HTTP 429
/// immediate-stop and single HTTP 403 retry based on `mpv` IPC logs and events.
pub struct Player {
    mpv: MpvClient,
    mpv_events: mpsc::UnboundedReceiver<MpvEvent>,
    current_video_id: Option<String>,
    retry_403_remaining: u8,
    pending_mpv_http_error: Option<(HttpErrorCode, String)>,
    queued_events: VecDeque<PlayerEvent>,
}

impl Player {
    /// Starts the underlying `mpv.exe` backend and initializes the player controller.
    pub async fn start() -> Result<Self, ClientError> {
        let (mpv, mpv_events) = MpvClient::spawn().await?;
        Ok(Self {
            mpv,
            mpv_events,
            current_video_id: None,
            retry_403_remaining: MAX_403_RETRIES,
            pending_mpv_http_error: None,
            queued_events: VecDeque::new(),
        })
    }

    /// Validates the YouTube video ID and loads its watch URL directly into `mpv` via `ytdl_hook`.
    pub async fn play_video(&mut self, video_id: &str) -> Result<(), ClientError> {
        let valid_id = ytdlp::validate_video_id(video_id)?.to_string();
        let watch_url = ytdlp::watch_url(&valid_id)?;

        self.current_video_id = Some(valid_id.clone());
        self.retry_403_remaining = MAX_403_RETRIES;
        self.pending_mpv_http_error = None;

        self.mpv.load_url(&watch_url).await?;
        self.queued_events
            .push_back(PlayerEvent::LoadingTrack { video_id: valid_id });
        Ok(())
    }

    pub async fn pause(&self) -> Result<(), ClientError> {
        self.mpv.pause().await
    }

    pub async fn resume(&self) -> Result<(), ClientError> {
        self.mpv.resume().await
    }

    pub async fn set_volume(&self, volume: u8) -> Result<(), ClientError> {
        self.mpv.set_volume(volume).await
    }

    /// Cleanly terminates `mpv.exe`.
    pub async fn shutdown(&mut self) {
        self.mpv.shutdown().await;
    }

    /// Waits for the next high-level [`PlayerEvent`].
    ///
    /// Cancellation-safe for use inside `tokio::select!`.
    pub async fn next_event(&mut self) -> Option<PlayerEvent> {
        loop {
            if let Some(event) = self.queued_events.pop_front() {
                return Some(event);
            }

            let mpv_evt = self.mpv_events.recv().await?;
            if let Some(player_evt) = self.handle_mpv_event(mpv_evt).await {
                return Some(player_evt);
            }
        }
    }

    async fn handle_mpv_event(&mut self, event: MpvEvent) -> Option<PlayerEvent> {
        match event {
            MpvEvent::StartFile { .. } => {
                self.pending_mpv_http_error = None;
                None
            }
            MpvEvent::FileLoaded => Some(PlayerEvent::Playing {
                video_id: self.current_video_id.clone().unwrap_or_default(),
            }),
            MpvEvent::LogMessage {
                prefix,
                level,
                text,
            } => {
                let trimmed = text.trim();
                if let Some(http_err) = detect_http_error(trimmed) {
                    let detail = format!("[{prefix}/{level}] {trimmed}");
                    match http_err {
                        HttpErrorCode::TooManyRequests429 => {
                            let _ = self.mpv.stop().await;
                            return Some(PlayerEvent::RateLimited429 { detail });
                        }
                        HttpErrorCode::Forbidden403 => {
                            // Record the 403 and wait for `end-file` so multiple 403 log lines
                            // during a single open attempt do not trigger duplicate retries.
                            if self.pending_mpv_http_error.is_none() {
                                self.pending_mpv_http_error =
                                    Some((HttpErrorCode::Forbidden403, detail));
                            }
                        }
                    }
                    return None;
                }

                // Surface ytdl_hook stream-availability waits so the user knows loading is active.
                if prefix == "ytdl_hook" && trimmed.contains("Waiting ") {
                    return Some(PlayerEvent::Status(format!("[ytdl_hook] {trimmed}")));
                }

                None
            }
            MpvEvent::EndFile {
                reason, file_error, ..
            } => {
                let recorded_http_err = self.pending_mpv_http_error.take();

                // Ignore expected transitions caused by replacing/stopping a stream.
                if reason == "stop" || reason == "quit" || reason == "redirect" {
                    return None;
                }

                if let Some((HttpErrorCode::Forbidden403, detail)) = recorded_http_err {
                    if self.retry_403_remaining > 0
                        && let Some(video_id) = self.current_video_id.clone()
                    {
                        self.retry_403_remaining -= 1;
                        match ytdlp::watch_url(&video_id) {
                            Ok(watch_url) => {
                                if let Err(err) = self.mpv.load_url(&watch_url).await {
                                    return Some(PlayerEvent::PlaybackError(format!(
                                        "failed to retry playback after HTTP 403: {err}"
                                    )));
                                }
                                return Some(PlayerEvent::RetryingAfter403 { detail });
                            }
                            Err(err) => {
                                return Some(PlayerEvent::PlaybackError(err.to_string()));
                            }
                        }
                    }

                    return Some(PlayerEvent::PlaybackError(format!(
                        "HTTP 403 Forbidden (retry exhausted): {detail}"
                    )));
                }

                if reason == "error" {
                    let detail = file_error.unwrap_or_else(|| "unknown playback error".to_string());
                    return Some(PlayerEvent::PlaybackError(format!(
                        "mpv failed to play stream: {detail}"
                    )));
                }

                if reason == "eof" {
                    return Some(PlayerEvent::PlaybackFinished);
                }

                None
            }
            MpvEvent::Shutdown | MpvEvent::Disconnected => Some(PlayerEvent::MpvExited),
        }
    }
}

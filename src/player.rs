use std::collections::VecDeque;
use std::fmt;

use tokio::sync::mpsc;
use tokio::task::JoinHandle;

use crate::error::{ClientError, HttpErrorCode, detect_http_error};
use crate::mpv::{MpvClient, MpvEvent, MpvProperty};
use crate::queue::{Queue, Track};
use crate::ytdlp::{self, ResolvedStream, StreamCache, StreamFetchError};

const MAX_403_RETRIES: u8 = 1;

/// High-level lifecycle status of the player.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlaybackStatus {
    Idle,
    Loading,
    Playing,
    Paused,
    Finished,
}

impl fmt::Display for PlaybackStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let label = match self {
            Self::Idle => "Idle",
            Self::Loading => "Loading",
            Self::Playing => "Playing",
            Self::Paused => "Paused",
            Self::Finished => "Finished",
        };
        f.write_str(label)
    }
}

/// Snapshot of current playback and queue state for any frontend (CLI or Slint UI).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlaybackState {
    pub status: PlaybackStatus,
    pub current_track: Option<Track>,
    pub queue_index: Option<usize>,
    pub queue_len: usize,
    pub is_paused: bool,
    pub volume: u8,
    pub position_secs: Option<u64>,
    pub duration_secs: Option<u64>,
}

/// High-level playback events emitted by [`Player`] for any frontend (CLI now, Slint later).
#[derive(Debug, Clone)]
pub enum PlayerEvent {
    LoadingTrack {
        track: Track,
        queue_index: usize,
        queue_len: usize,
    },
    Status(String),
    Playing {
        track: Track,
    },
    /// Observed playback properties (`time-pos`, `duration`, `pause`, `volume`) changed.
    StateChanged,
    RetryingAfter403 {
        detail: String,
    },
    RateLimited429 {
        detail: String,
    },
    QueueFinished,
    PlaybackError(String),
    MpvExited,
}

/// Coordinates `mpv` playback with an in-memory TTL [`StreamCache`], background next-track
/// prefetching, seamless `ytdl_hook` fallback on cache miss/403, queue auto-advance,
/// HTTP 429 immediate-stop, and single HTTP 403 retry.
pub struct Player {
    mpv: MpvClient,
    mpv_events: mpsc::UnboundedReceiver<MpvEvent>,
    queue: Queue,
    stream_cache: StreamCache,
    loaded_from_cache: bool,
    prefetch_task: Option<(String, JoinHandle<Result<ResolvedStream, StreamFetchError>>)>,
    status: PlaybackStatus,
    is_paused: bool,
    volume: u8,
    position_secs: Option<u64>,
    duration_secs: Option<u64>,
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
            queue: Queue::new(),
            stream_cache: StreamCache::default(),
            loaded_from_cache: false,
            prefetch_task: None,
            status: PlaybackStatus::Idle,
            is_paused: false,
            volume: 100,
            position_secs: None,
            duration_secs: None,
            retry_403_remaining: MAX_403_RETRIES,
            pending_mpv_http_error: None,
            queued_events: VecDeque::new(),
        })
    }

    /// Replaces the queue with `tracks` and starts playing the first track if non-empty.
    pub async fn load_queue(&mut self, tracks: Vec<Track>) -> Result<(), ClientError> {
        self.abort_prefetch();
        self.queue.set_tracks(tracks);
        if self.queue.is_empty() {
            self.status = PlaybackStatus::Idle;
            self.position_secs = None;
            self.duration_secs = None;
            self.mpv.stop().await?;
            return Ok(());
        }
        self.load_current_track().await
    }

    /// Validates a single YouTube video ID and loads it as a 1-track queue.
    pub async fn play_video(&mut self, video_id: &str) -> Result<(), ClientError> {
        let track = Track::from_video_id(video_id)?;
        self.load_queue(vec![track]).await
    }

    /// Appends a track to the queue. If the player is idle or finished, starts playing it immediately.
    ///
    /// Returns `Ok(true)` if playback started immediately, or `Ok(false)` if queued for later.
    pub async fn enqueue(&mut self, track: Track) -> Result<bool, ClientError> {
        let idx = self.queue.push(track);
        if matches!(self.status, PlaybackStatus::Idle | PlaybackStatus::Finished) {
            self.queue.select(idx);
            self.load_current_track().await?;
            Ok(true)
        } else {
            // If a track is already playing and this became the immediate next track, prefetch it.
            if matches!(self.status, PlaybackStatus::Playing | PlaybackStatus::Paused) {
                self.maybe_prefetch_next();
            }
            Ok(false)
        }
    }

    /// Advances to the next track in the queue and starts playing it.
    pub async fn next_track(&mut self) -> Result<Option<Track>, ClientError> {
        let Some(track) = self.queue.advance().cloned() else {
            return Ok(None);
        };
        self.load_current_track().await?;
        Ok(Some(track))
    }

    /// Moves to the previous track in the queue and starts playing it.
    pub async fn prev_track(&mut self) -> Result<Option<Track>, ClientError> {
        let Some(track) = self.queue.previous().cloned() else {
            return Ok(None);
        };
        self.load_current_track().await?;
        Ok(Some(track))
    }

    /// Jumps directly to a specific track index in the queue and starts playing it.
    pub async fn select_track(&mut self, index: usize) -> Result<Option<Track>, ClientError> {
        let Some(track) = self.queue.select(index).cloned() else {
            return Ok(None);
        };
        self.load_current_track().await?;
        Ok(Some(track))
    }

    pub async fn pause(&self) -> Result<(), ClientError> {
        self.mpv.pause().await
    }

    pub async fn resume(&self) -> Result<(), ClientError> {
        self.mpv.resume().await
    }

    /// Toggles pause state based on the latest observed `pause` property.
    /// Returns the new paused state (`true` = paused, `false` = playing).
    pub async fn toggle_pause(&self) -> Result<bool, ClientError> {
        if self.is_paused {
            self.mpv.resume().await?;
            Ok(false)
        } else {
            self.mpv.pause().await?;
            Ok(true)
        }
    }

    pub async fn set_volume(&self, volume: u8) -> Result<(), ClientError> {
        self.mpv.set_volume(volume).await
    }

    pub async fn seek_relative(&self, seconds: f64) -> Result<(), ClientError> {
        self.mpv.seek_relative(seconds).await
    }

    pub async fn seek_absolute(&self, seconds: f64) -> Result<(), ClientError> {
        self.mpv.seek_absolute(seconds).await
    }

    /// Returns a snapshot of the current playback and queue state.
    pub fn state(&self) -> PlaybackState {
        let current_track = self.queue.current().cloned();
        let duration_secs = self
            .duration_secs
            .or_else(|| current_track.as_ref().and_then(|t| t.duration_secs));

        PlaybackState {
            status: self.status,
            current_track,
            queue_index: self.queue.current_index(),
            queue_len: self.queue.len(),
            is_paused: self.is_paused,
            volume: self.volume,
            position_secs: self.position_secs,
            duration_secs,
        }
    }

    /// Provides read-only access to the current queue.
    pub fn queue(&self) -> &Queue {
        &self.queue
    }

    /// Cleanly cancels any background `yt-dlp` prefetch and terminates `mpv.exe`.
    pub async fn shutdown(&mut self) {
        self.abort_prefetch();
        self.mpv.shutdown().await;
    }

    /// Waits for the next high-level [`PlayerEvent`].
    ///
    /// Cancellation-safe for use inside `tokio::select!`.
    pub async fn next_event(&mut self) -> Option<PlayerEvent> {
        enum PollOutcome {
            Prefetch(Result<Result<ResolvedStream, StreamFetchError>, tokio::task::JoinError>),
            Mpv(Option<MpvEvent>),
        }

        loop {
            if let Some(event) = self.queued_events.pop_front() {
                return Some(event);
            }

            if self.prefetch_task.is_some() {
                let outcome = {
                    let (_, handle) = self.prefetch_task.as_mut().expect("checked");
                    let mpv_events = &mut self.mpv_events;
                    tokio::select! {
                        biased;
                        res = handle => PollOutcome::Prefetch(res),
                        evt = mpv_events.recv() => PollOutcome::Mpv(evt),
                    }
                };

                match outcome {
                    PollOutcome::Prefetch(join_result) => {
                        let (video_id, _) = self.prefetch_task.take().expect("checked");
                        if let Some(player_evt) =
                            self.handle_prefetch_result(video_id, join_result).await
                        {
                            return Some(player_evt);
                        }
                    }
                    PollOutcome::Mpv(Some(mpv_evt)) => {
                        if let Some(player_evt) = self.handle_mpv_event(mpv_evt).await {
                            return Some(player_evt);
                        }
                    }
                    PollOutcome::Mpv(None) => {
                        self.abort_prefetch();
                        return None;
                    }
                }
            } else {
                let mpv_evt = self.mpv_events.recv().await?;
                if let Some(player_evt) = self.handle_mpv_event(mpv_evt).await {
                    return Some(player_evt);
                }
            }
        }
    }

    async fn load_current_track(&mut self) -> Result<(), ClientError> {
        let Some(track) = self.queue.current().cloned() else {
            return Ok(());
        };
        let queue_index = self.queue.current_index().unwrap_or(0);
        let queue_len = self.queue.len();

        // Cancel any stale prefetch for another track so it doesn't waste bandwidth.
        self.abort_prefetch();

        self.retry_403_remaining = MAX_403_RETRIES;
        self.pending_mpv_http_error = None;
        self.position_secs = None;
        self.duration_secs = None;
        self.status = PlaybackStatus::Loading;

        if let Some(cached) = self.stream_cache.get(&track.video_id) {
            self.loaded_from_cache = true;
            self.mpv
                .load_direct_url(
                    &cached.url,
                    cached.user_agent.as_deref(),
                    &cached.http_headers,
                )
                .await?;
        } else {
            self.loaded_from_cache = false;
            let watch_url = ytdlp::watch_url(&track.video_id)?;
            self.mpv.load_url(&watch_url).await?;
        }

        self.queued_events.push_back(PlayerEvent::LoadingTrack {
            track,
            queue_index,
            queue_len,
        });
        Ok(())
    }

    fn abort_prefetch(&mut self) {
        if let Some((_, handle)) = self.prefetch_task.take() {
            handle.abort();
        }
    }

    fn maybe_prefetch_next(&mut self) {
        let Some(next_idx) = self.queue.current_index().map(|i| i + 1) else {
            return;
        };
        let Some(next_video_id) = self
            .queue
            .tracks()
            .get(next_idx)
            .map(|track| track.video_id.clone())
        else {
            return;
        };

        if self.stream_cache.has_fresh_entry(&next_video_id) {
            return;
        }
        if self
            .prefetch_task
            .as_ref()
            .is_some_and(|(id, _)| id == &next_video_id)
        {
            return;
        }

        self.abort_prefetch();
        let vid = next_video_id.clone();
        let handle = tokio::spawn(async move { ytdlp::fetch_stream(&vid).await });
        self.prefetch_task = Some((next_video_id, handle));
    }

    async fn capture_ytdl_resolved_stream(&mut self, video_id: &str) {
        if self.loaded_from_cache || self.stream_cache.has_fresh_entry(video_id) {
            return;
        }

        let Ok(Some(stream_url)) = self.mpv.get_string_property("stream-open-filename").await
        else {
            return;
        };

        // Only cache direct media URLs resolved by ytdl_hook (never the watch page itself).
        if !(stream_url.starts_with("http://") || stream_url.starts_with("https://"))
            || stream_url.contains("youtube.com/watch")
        {
            return;
        }

        let user_agent = self
            .mpv
            .get_string_property("user-agent")
            .await
            .ok()
            .flatten()
            .filter(|ua| !ua.is_empty() && ua != "libmpv");

        let raw_headers = self
            .mpv
            .get_string_list_property("http-header-fields")
            .await
            .unwrap_or_default();
        let http_headers: Vec<(String, String)> = raw_headers
            .into_iter()
            .filter_map(|line| {
                let (k, v) = line.split_once(':')?;
                Some((k.trim().to_string(), v.trim().to_string()))
            })
            .collect();

        self.stream_cache.insert(
            video_id.to_string(),
            ResolvedStream {
                url: stream_url,
                user_agent,
                http_headers,
                available_at: None,
            },
        );
    }

    async fn handle_prefetch_result(
        &mut self,
        video_id: String,
        join_result: Result<Result<ResolvedStream, StreamFetchError>, tokio::task::JoinError>,
    ) -> Option<PlayerEvent> {
        match join_result {
            Ok(Ok(stream)) => {
                self.stream_cache.insert(video_id, stream);
                None
            }
            Ok(Err(StreamFetchError::RateLimited429(detail))) => {
                self.status = PlaybackStatus::Idle;
                let _ = self.mpv.stop().await;
                Some(PlayerEvent::RateLimited429 {
                    detail: format!("[prefetch/yt-dlp] {detail}"),
                })
            }
            Ok(Err(_)) | Err(_) => {
                // Non-429 prefetch failures are ignored; playback will fall back to ytdl_hook.
                None
            }
        }
    }

    async fn handle_mpv_event(&mut self, event: MpvEvent) -> Option<PlayerEvent> {
        match event {
            MpvEvent::StartFile { .. } => {
                self.pending_mpv_http_error = None;
                self.position_secs = Some(0);
                self.duration_secs = None;
                self.status = PlaybackStatus::Loading;
                None
            }
            MpvEvent::FileLoaded => {
                self.status = if self.is_paused {
                    PlaybackStatus::Paused
                } else {
                    PlaybackStatus::Playing
                };

                let current = self.queue.current().cloned();
                if let Some(ref track) = current {
                    self.capture_ytdl_resolved_stream(&track.video_id).await;
                }
                self.maybe_prefetch_next();

                current.map(|track| PlayerEvent::Playing { track })
            }
            MpvEvent::PropertyChange(prop) => {
                match prop {
                    MpvProperty::Pause(paused) => {
                        self.is_paused = paused;
                        if matches!(self.status, PlaybackStatus::Playing | PlaybackStatus::Paused) {
                            self.status = if paused {
                                PlaybackStatus::Paused
                            } else {
                                PlaybackStatus::Playing
                            };
                        }
                    }
                    MpvProperty::Volume(vol) => {
                        self.volume = vol;
                    }
                    MpvProperty::Duration(dur) => {
                        self.duration_secs = dur;
                    }
                    MpvProperty::TimePos(pos) => {
                        self.position_secs = pos;
                    }
                }
                Some(PlayerEvent::StateChanged)
            }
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
                            self.abort_prefetch();
                            self.status = PlaybackStatus::Idle;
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

                // Ignore expected transitions caused by replacing/stopping a stream (e.g. next/prev).
                if reason == "stop" || reason == "quit" || reason == "redirect" {
                    return None;
                }

                if let Some((HttpErrorCode::Forbidden403, detail)) = recorded_http_err {
                    if let Some(track) = self.queue.current().cloned() {
                        self.stream_cache.invalidate(&track.video_id);
                        if self.retry_403_remaining > 0 {
                            self.retry_403_remaining -= 1;
                            self.loaded_from_cache = false;
                            match ytdlp::watch_url(&track.video_id) {
                                Ok(watch_url) => {
                                    if let Err(err) = self.mpv.load_url(&watch_url).await {
                                        self.status = PlaybackStatus::Idle;
                                        return Some(PlayerEvent::PlaybackError(format!(
                                            "failed to retry playback after HTTP 403: {err}"
                                        )));
                                    }
                                    return Some(PlayerEvent::RetryingAfter403 { detail });
                                }
                                Err(err) => {
                                    self.status = PlaybackStatus::Idle;
                                    return Some(PlayerEvent::PlaybackError(err.to_string()));
                                }
                            }
                        }
                    }

                    self.status = PlaybackStatus::Idle;
                    return Some(PlayerEvent::PlaybackError(format!(
                        "HTTP 403 Forbidden (retry exhausted): {detail}"
                    )));
                }

                // If a cached direct URL failed for any other reason (e.g. expired signature),
                // invalidate it and fall back cleanly to mpv's ytdl_hook.
                if reason == "error" && self.loaded_from_cache {
                    self.loaded_from_cache = false;
                    if let Some(track) = self.queue.current().cloned() {
                        self.stream_cache.invalidate(&track.video_id);
                        if let Ok(watch_url) = ytdlp::watch_url(&track.video_id)
                            && self.mpv.load_url(&watch_url).await.is_ok()
                        {
                            return Some(PlayerEvent::Status(
                                "Cached stream expired; reloading via ytdl_hook...".to_string(),
                            ));
                        }
                    }
                }

                if reason == "error" {
                    self.status = PlaybackStatus::Idle;
                    let detail = file_error.unwrap_or_else(|| "unknown playback error".to_string());
                    return Some(PlayerEvent::PlaybackError(format!(
                        "mpv failed to play stream: {detail}"
                    )));
                }

                if reason == "eof" {
                    if self.queue.advance().is_some() {
                        if let Err(err) = self.load_current_track().await {
                            self.status = PlaybackStatus::Idle;
                            return Some(PlayerEvent::PlaybackError(err.to_string()));
                        }
                        return self.queued_events.pop_front();
                    }

                    self.status = PlaybackStatus::Finished;
                    self.position_secs = None;
                    return Some(PlayerEvent::QueueFinished);
                }

                None
            }
            MpvEvent::Shutdown | MpvEvent::Disconnected => {
                self.abort_prefetch();
                self.status = PlaybackStatus::Idle;
                Some(PlayerEvent::MpvExited)
            }
        }
    }
}

impl Drop for Player {
    fn drop(&mut self) {
        self.abort_prefetch();
    }
}

use std::path::PathBuf;
use std::process::ExitCode;
use std::rc::Rc;

use slint::{ComponentHandle, ModelRc, SharedString, VecModel, Weak};
use tokio::sync::mpsc;

use ytm_client::config::{self, AuthSource, SavedPlaylist};
use ytm_client::error::ClientError;
use ytm_client::player::{PlaybackState, Player, PlayerEvent};
use ytm_client::queue::{Queue, Track, format_duration};
use ytm_client::ytm::{self, PlaylistSummary, YtmClient};

slint::include_modules!();

const GUI_SEARCH_LIMIT: usize = 20;

enum UiCommand {
    RefreshPlaylists,
    AddSavedPlaylist(String),
    RemoveSavedPlaylist(String),
    LoadPlaylist(String),
    Search(String),
    PlaySearchResult(usize),
    QueueSearchResult(usize),
    SelectQueueTrack(usize),
    TogglePlayPause,
    Prev,
    Next,
    SeekAbsolute(f64),
    SetVolume(u8),
    Shutdown,
}

/// Runs the Slint desktop GUI on the main thread and bridges to a single-threaded
/// Tokio worker thread hosting [`Player`] and [`YtmClient`].
pub fn run(explicit_cookies: Option<PathBuf>, video_ids: Vec<String>) -> ExitCode {
    let ui = match AppWindow::new() {
        Ok(ui) => ui,
        Err(err) => {
            eprintln!("Failed to initialize Slint UI: {err}");
            return ExitCode::FAILURE;
        }
    };

    let (cmd_tx, cmd_rx) = mpsc::unbounded_channel::<UiCommand>();

    wire_callbacks(&ui, &cmd_tx);

    let ui_weak = ui.as_weak();
    let worker_handle = std::thread::Builder::new()
        .name("ytm-backend".to_string())
        .spawn(move || {
            let rt = match tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            {
                Ok(rt) => rt,
                Err(err) => {
                    set_status(&ui_weak, format!("Failed to start runtime: {err}"), true);
                    return;
                }
            };
            rt.block_on(backend_loop(ui_weak, explicit_cookies, video_ids, cmd_rx));
        });

    let run_result = ui.run();

    // Ensure `mpv.exe` is cleanly terminated before exiting when the window closes.
    let _ = cmd_tx.send(UiCommand::Shutdown);
    drop(cmd_tx);
    if let Ok(handle) = worker_handle {
        let _ = handle.join();
    }

    match run_result {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("Slint UI error: {err}");
            ExitCode::FAILURE
        }
    }
}

fn wire_callbacks(ui: &AppWindow, cmd_tx: &mpsc::UnboundedSender<UiCommand>) {
    {
        let tx = cmd_tx.clone();
        ui.on_refresh_playlists(move || {
            let _ = tx.send(UiCommand::RefreshPlaylists);
        });
    }
    {
        let tx = cmd_tx.clone();
        ui.on_add_saved_playlist(move |input| {
            let _ = tx.send(UiCommand::AddSavedPlaylist(input.to_string()));
        });
    }
    {
        let tx = cmd_tx.clone();
        ui.on_remove_saved_playlist(move |playlist_id| {
            let _ = tx.send(UiCommand::RemoveSavedPlaylist(playlist_id.to_string()));
        });
    }
    {
        let tx = cmd_tx.clone();
        ui.on_select_playlist(move |playlist_id| {
            let _ = tx.send(UiCommand::LoadPlaylist(playlist_id.to_string()));
        });
    }
    {
        let tx = cmd_tx.clone();
        ui.on_submit_search(move |query| {
            let _ = tx.send(UiCommand::Search(query.to_string()));
        });
    }
    {
        let tx = cmd_tx.clone();
        ui.on_play_search_result(move |idx| {
            if let Ok(i) = usize::try_from(idx) {
                let _ = tx.send(UiCommand::PlaySearchResult(i));
            }
        });
    }
    {
        let tx = cmd_tx.clone();
        ui.on_queue_search_result(move |idx| {
            if let Ok(i) = usize::try_from(idx) {
                let _ = tx.send(UiCommand::QueueSearchResult(i));
            }
        });
    }
    {
        let tx = cmd_tx.clone();
        ui.on_select_queue_track(move |idx| {
            if let Ok(i) = usize::try_from(idx) {
                let _ = tx.send(UiCommand::SelectQueueTrack(i));
            }
        });
    }
    {
        let tx = cmd_tx.clone();
        ui.on_toggle_play_pause(move || {
            let _ = tx.send(UiCommand::TogglePlayPause);
        });
    }
    {
        let tx = cmd_tx.clone();
        ui.on_prev_track(move || {
            let _ = tx.send(UiCommand::Prev);
        });
    }
    {
        let tx = cmd_tx.clone();
        ui.on_next_track(move || {
            let _ = tx.send(UiCommand::Next);
        });
    }
    {
        let ui_weak = ui.as_weak();
        ui.on_preview_seek(move |secs| {
            if secs.is_finite()
                && let Some(app) = ui_weak.upgrade()
            {
                let text = format_duration(Some(secs.max(0.0).floor() as u64));
                app.set_position_text(SharedString::from(text));
            }
        });
    }
    {
        let tx = cmd_tx.clone();
        let ui_weak = ui.as_weak();
        ui.on_seek_to(move |secs| {
            if secs.is_finite() {
                let target = secs.max(0.0);
                if let Some(app) = ui_weak.upgrade() {
                    app.set_is_seeking(false);
                    app.set_position_secs(target);
                    app.set_position_text(SharedString::from(format_duration(Some(
                        target.floor() as u64,
                    ))));
                }
                let _ = tx.send(UiCommand::SeekAbsolute(target as f64));
            }
        });
    }
    {
        let tx = cmd_tx.clone();
        let ui_weak = ui.as_weak();
        ui.on_change_volume(move |vol| {
            let clamped = vol.round().clamp(0.0, 100.0) as u8;
            if let Some(app) = ui_weak.upgrade() {
                app.set_volume_text(SharedString::from(format!("{clamped}%")));
            }
            let _ = tx.send(UiCommand::SetVolume(clamped));
        });
    }
}

async fn ensure_ytm_client<'a>(
    slot: &'a mut Option<YtmClient>,
    auth_source: &AuthSource,
) -> Result<&'a mut YtmClient, ClientError> {
    if slot.is_none() {
        let client = YtmClient::connect(auth_source).await?;
        *slot = Some(client);
    }
    Ok(slot.as_mut().expect("initialized above"))
}

async fn backend_loop(
    ui_weak: Weak<AppWindow>,
    explicit_cookies: Option<PathBuf>,
    video_ids: Vec<String>,
    mut cmd_rx: mpsc::UnboundedReceiver<UiCommand>,
) {
    let mut player = match Player::start().await {
        Ok(player) => player,
        Err(err) => {
            set_status(
                &ui_weak,
                format!("Failed to initialize mpv player: {err}"),
                true,
            );
            return;
        }
    };

    let auth_source = config::resolve_auth_source(explicit_cookies.as_deref());
    let saved_path = config::saved_playlists_path();

    let mut ytm_client: Option<YtmClient> = None;
    let mut last_search: Vec<Track> = Vec::new();
    let mut library_playlists: Vec<PlaylistSummary> = Vec::new();
    let mut saved_playlists: Vec<SavedPlaylist> = match config::load_saved_playlists(&saved_path) {
        Ok(list) => list,
        Err(err) => {
            set_status(&ui_weak, err.to_string(), true);
            Vec::new()
        }
    };
    let mut active_playlist_id: Option<String> = None;
    let mut last_sent_volume: Option<u8> = None;

    // Immediately show any locally saved playlists in the sidebar.
    if !saved_playlists.is_empty() {
        let merged = ytm::merge_playlists(&library_playlists, &saved_playlists);
        push_playlists_model(&ui_weak, &merged, active_playlist_id.as_deref());
    }

    // Load any video IDs supplied on the command line.
    if !video_ids.is_empty() {
        let mut tracks = Vec::with_capacity(video_ids.len());
        let mut invalid_err = None;
        for id in &video_ids {
            match Track::from_video_id(id) {
                Ok(t) => tracks.push(t),
                Err(err) => {
                    invalid_err = Some(err.to_string());
                    break;
                }
            }
        }
        if let Some(msg) = invalid_err {
            set_status(&ui_weak, msg, true);
        } else if let Err(err) = player.load_queue(tracks).await {
            set_status(&ui_weak, format!("Failed to load tracks: {err}"), true);
        } else {
            push_queue_model(&ui_weak, player.queue());
            push_playback_state(&ui_weak, &player.state(), player.queue());
        }
    }

    // Load account library playlists on startup if authenticated, or initialize NoAuth cleanly.
    if !matches!(auth_source, AuthSource::Unauthenticated) {
        load_playlists_into_ui(
            &ui_weak,
            &mut ytm_client,
            &auth_source,
            &mut library_playlists,
            &saved_playlists,
            active_playlist_id.as_deref(),
        )
        .await;
    } else if video_ids.is_empty() {
        set_status(
            &ui_weak,
            "Unauthenticated mode — search & public/unlisted playlists ready (run 'ytm-client --login' for account playlists).".to_string(),
            false,
        );
    }

    loop {
        tokio::select! {
            maybe_cmd = cmd_rx.recv() => {
                let Some(cmd) = maybe_cmd else {
                    break;
                };

                match cmd {
                    UiCommand::Shutdown => break,
                    UiCommand::RefreshPlaylists => {
                        if let Ok(reloaded) = config::load_saved_playlists(&saved_path) {
                            saved_playlists = reloaded;
                        }
                        load_playlists_into_ui(
                            &ui_weak,
                            &mut ytm_client,
                            &auth_source,
                            &mut library_playlists,
                            &saved_playlists,
                            active_playlist_id.as_deref(),
                        ).await;
                    }
                    UiCommand::AddSavedPlaylist(input) => {
                        let trimmed = input.trim().to_string();
                        if trimmed.is_empty() {
                            continue;
                        }
                        set_adding_playlist(&ui_weak, true);
                        set_status(&ui_weak, "Resolving playlist...".to_string(), false);

                        match ensure_ytm_client(&mut ytm_client, &auth_source).await {
                            Ok(client) => match client.playlist_summary(&trimmed).await {
                                Ok(summary) => {
                                    let already_in_library = library_playlists.iter().any(|p| p.id == summary.id);
                                    if !already_in_library {
                                        match config::upsert_saved_playlist(
                                            &saved_path,
                                            SavedPlaylist {
                                                id: summary.id.clone(),
                                                title: summary.title.clone(),
                                                track_count: summary.track_count.clone(),
                                            },
                                        ) {
                                            Ok(updated) => {
                                                saved_playlists = updated;
                                            }
                                            Err(err) => {
                                                set_status(&ui_weak, err.to_string(), true);
                                            }
                                        }
                                    }

                                    clear_playlist_input(&ui_weak);
                                    let playlist_id = summary.id.clone();
                                    let title = summary.title.clone();

                                    match client.playlist_tracks(&playlist_id).await {
                                        Ok(tracks) if tracks.is_empty() => {
                                            let merged = ytm::merge_playlists(&library_playlists, &saved_playlists);
                                            push_playlists_model(&ui_weak, &merged, active_playlist_id.as_deref());
                                            set_status(
                                                &ui_weak,
                                                format!("Saved '{title}', but it has no playable tracks."),
                                                false,
                                            );
                                        }
                                        Ok(tracks) => {
                                            let count = tracks.len();
                                            active_playlist_id = Some(playlist_id);
                                            let merged = ytm::merge_playlists(&library_playlists, &saved_playlists);
                                            push_playlists_model(&ui_weak, &merged, active_playlist_id.as_deref());
                                            if let Err(err) = player.load_queue(tracks).await {
                                                set_status(&ui_weak, format!("Failed to start playlist: {err}"), true);
                                            } else {
                                                push_queue_model(&ui_weak, player.queue());
                                                push_playback_state(&ui_weak, &player.state(), player.queue());
                                                set_active_tab(&ui_weak, 0);
                                                set_status(
                                                    &ui_weak,
                                                    format!("Saved & loaded {count} track(s) from '{title}'."),
                                                    false,
                                                );
                                            }
                                        }
                                        Err(err) => {
                                            let merged = ytm::merge_playlists(&library_playlists, &saved_playlists);
                                            push_playlists_model(&ui_weak, &merged, active_playlist_id.as_deref());
                                            set_status(
                                                &ui_weak,
                                                format!("Saved '{title}', but failed to load tracks: {err}"),
                                                true,
                                            );
                                        }
                                    }
                                }
                                Err(err) => {
                                    set_status(&ui_weak, format!("Could not add playlist: {err}"), true);
                                }
                            },
                            Err(err) => set_status(&ui_weak, err.to_string(), true),
                        }
                        set_adding_playlist(&ui_weak, false);
                    }
                    UiCommand::RemoveSavedPlaylist(playlist_id) => {
                        match config::remove_saved_playlist(&saved_path, &playlist_id) {
                            Ok((updated, true)) => {
                                saved_playlists = updated;
                                if active_playlist_id.as_deref() == Some(playlist_id.as_str()) {
                                    active_playlist_id = None;
                                }
                                let merged = ytm::merge_playlists(&library_playlists, &saved_playlists);
                                push_playlists_model(&ui_weak, &merged, active_playlist_id.as_deref());
                                set_status(&ui_weak, "Removed saved playlist.".to_string(), false);
                            }
                            Ok((_, false)) => {}
                            Err(err) => set_status(&ui_weak, err.to_string(), true),
                        }
                    }
                    UiCommand::LoadPlaylist(playlist_id) => {
                        let merged_now = ytm::merge_playlists(&library_playlists, &saved_playlists);
                        let title = merged_now
                            .iter()
                            .find(|p| p.id == playlist_id)
                            .map(|p| p.title.clone())
                            .unwrap_or_else(|| playlist_id.clone());
                        set_status(&ui_weak, format!("Loading playlist '{title}'..."), false);

                        match ensure_ytm_client(&mut ytm_client, &auth_source).await {
                            Ok(client) => match client.playlist_tracks(&playlist_id).await {
                                Ok(tracks) if tracks.is_empty() => {
                                    set_status(
                                        &ui_weak,
                                        format!("Playlist '{title}' has no playable tracks."),
                                        false,
                                    );
                                }
                                Ok(tracks) => {
                                    let count = tracks.len();
                                    active_playlist_id = Some(playlist_id);
                                    let merged = ytm::merge_playlists(&library_playlists, &saved_playlists);
                                    push_playlists_model(
                                        &ui_weak,
                                        &merged,
                                        active_playlist_id.as_deref(),
                                    );
                                    if let Err(err) = player.load_queue(tracks).await {
                                        set_status(
                                            &ui_weak,
                                            format!("Failed to start playlist: {err}"),
                                            true,
                                        );
                                    } else {
                                        push_queue_model(&ui_weak, player.queue());
                                        push_playback_state(&ui_weak, &player.state(), player.queue());
                                        set_active_tab(&ui_weak, 0);
                                        set_status(
                                            &ui_weak,
                                            format!("Loaded {count} track(s) from '{title}'."),
                                            false,
                                        );
                                    }
                                }
                                Err(err) => {
                                    set_status(
                                        &ui_weak,
                                        format!("Failed to load playlist: {err}"),
                                        true,
                                    );
                                }
                            },
                            Err(err) => set_status(&ui_weak, err.to_string(), true),
                        }
                    }
                    UiCommand::Search(query) => {
                        let trimmed = query.trim().to_string();
                        if trimmed.is_empty() {
                            continue;
                        }
                        set_searching(&ui_weak, true);
                        set_status(&ui_weak, format!("Searching '{trimmed}'..."), false);

                        match ensure_ytm_client(&mut ytm_client, &auth_source).await {
                            Ok(client) => match client.search_songs(&trimmed, GUI_SEARCH_LIMIT).await {
                                Ok(results) => {
                                    let count = results.len();
                                    last_search = results;
                                    push_search_model(&ui_weak, &last_search);
                                    set_status(
                                        &ui_weak,
                                        format!("Found {count} song(s) for '{trimmed}'."),
                                        false,
                                    );
                                }
                                Err(err) => {
                                    set_status(&ui_weak, format!("Search failed: {err}"), true);
                                }
                            },
                            Err(err) => set_status(&ui_weak, err.to_string(), true),
                        }
                        set_searching(&ui_weak, false);
                    }
                    UiCommand::PlaySearchResult(idx) => {
                        if let Some(track) = last_search.get(idx).cloned() {
                            let label = track.display_label();
                            active_playlist_id = None;
                            let merged = ytm::merge_playlists(&library_playlists, &saved_playlists);
                            push_playlists_model(&ui_weak, &merged, None);
                            if let Err(err) = player.load_queue(vec![track]).await {
                                set_status(&ui_weak, format!("Failed to play '{label}': {err}"), true);
                            } else {
                                push_queue_model(&ui_weak, player.queue());
                                push_playback_state(&ui_weak, &player.state(), player.queue());
                                set_active_tab(&ui_weak, 0);
                            }
                        }
                    }
                    UiCommand::QueueSearchResult(idx) => {
                        if let Some(track) = last_search.get(idx).cloned() {
                            let label = track.display_label();
                            match player.enqueue(track).await {
                                Ok(started) => {
                                    push_queue_model(&ui_weak, player.queue());
                                    push_playback_state(&ui_weak, &player.state(), player.queue());
                                    let msg = if started {
                                        format!("Added '{label}' and started playback.")
                                    } else {
                                        format!("Queued '{label}'.")
                                    };
                                    set_status(&ui_weak, msg, false);
                                }
                                Err(err) => {
                                    set_status(&ui_weak, format!("Failed to queue '{label}': {err}"), true);
                                }
                            }
                        }
                    }
                    UiCommand::SelectQueueTrack(idx) => {
                        match player.select_track(idx).await {
                            Ok(Some(_)) => {
                                push_queue_model(&ui_weak, player.queue());
                                push_playback_state(&ui_weak, &player.state(), player.queue());
                            }
                            Ok(None) => {}
                            Err(err) => set_status(&ui_weak, format!("Failed to play track: {err}"), true),
                        }
                    }
                    UiCommand::TogglePlayPause => {
                        if let Err(err) = player.toggle_pause().await {
                            set_status(&ui_weak, format!("Pause/Resume failed: {err}"), true);
                        }
                    }
                    UiCommand::Prev => {
                        match player.prev_track().await {
                            Ok(Some(_)) => {
                                push_queue_model(&ui_weak, player.queue());
                                push_playback_state(&ui_weak, &player.state(), player.queue());
                            }
                            Ok(None) => {}
                            Err(err) => set_status(&ui_weak, format!("Previous track failed: {err}"), true),
                        }
                    }
                    UiCommand::Next => {
                        match player.next_track().await {
                            Ok(Some(_)) => {
                                push_queue_model(&ui_weak, player.queue());
                                push_playback_state(&ui_weak, &player.state(), player.queue());
                            }
                            Ok(None) => {}
                            Err(err) => set_status(&ui_weak, format!("Next track failed: {err}"), true),
                        }
                    }
                    UiCommand::SeekAbsolute(secs) => {
                        if let Err(err) = player.seek_absolute(secs).await {
                            set_status(&ui_weak, format!("Seek failed: {err}"), true);
                        }
                    }
                    UiCommand::SetVolume(vol) => {
                        if last_sent_volume != Some(vol) {
                            last_sent_volume = Some(vol);
                            if let Err(err) = player.set_volume(vol).await {
                                set_status(&ui_weak, format!("Volume update failed: {err}"), true);
                            }
                        }
                    }
                }
            }
            maybe_event = player.next_event() => {
                match maybe_event {
                    Some(PlayerEvent::LoadingTrack { track, queue_index, queue_len }) => {
                        clear_seeking(&ui_weak);
                        push_queue_model(&ui_weak, player.queue());
                        push_playback_state(&ui_weak, &player.state(), player.queue());
                        set_status(
                            &ui_weak,
                            format!(
                                "Loading [{}/{}] '{}'...",
                                queue_index + 1,
                                queue_len,
                                track.display_label()
                            ),
                            false,
                        );
                    }
                    Some(PlayerEvent::Status(msg)) => {
                        set_status(&ui_weak, msg, false);
                    }
                    Some(PlayerEvent::Playing { .. }) => {
                        push_playback_state(&ui_weak, &player.state(), player.queue());
                        set_status(&ui_weak, String::new(), false);
                    }
                    Some(PlayerEvent::StateChanged) => {
                        push_playback_state(&ui_weak, &player.state(), player.queue());
                    }
                    Some(PlayerEvent::RetryingAfter403 { detail }) => {
                        set_status(
                            &ui_weak,
                            format!("HTTP 403 ({detail}). Retrying once..."),
                            true,
                        );
                    }
                    Some(PlayerEvent::RateLimited429 { detail }) => {
                        push_playback_state(&ui_weak, &player.state(), player.queue());
                        set_status(
                            &ui_weak,
                            format!("HTTP 429 Too Many Requests ({detail}). Playback stopped."),
                            true,
                        );
                    }
                    Some(PlayerEvent::QueueFinished) => {
                        clear_seeking(&ui_weak);
                        push_playback_state(&ui_weak, &player.state(), player.queue());
                        set_status(&ui_weak, "Queue finished.".to_string(), false);
                    }
                    Some(PlayerEvent::PlaybackError(err)) => {
                        push_playback_state(&ui_weak, &player.state(), player.queue());
                        set_status(&ui_weak, format!("Playback error: {err}"), true);
                    }
                    Some(PlayerEvent::MpvExited) | None => {
                        push_playback_state(&ui_weak, &player.state(), player.queue());
                        set_status(&ui_weak, "mpv process exited unexpectedly.".to_string(), true);
                        break;
                    }
                }
            }
        }
    }

    player.shutdown().await;
}

async fn load_playlists_into_ui(
    ui_weak: &Weak<AppWindow>,
    ytm_client: &mut Option<YtmClient>,
    auth_source: &AuthSource,
    library_playlists: &mut Vec<PlaylistSummary>,
    saved_playlists: &[SavedPlaylist],
    active_playlist_id: Option<&str>,
) {
    set_loading_playlists(ui_weak, true);
    match ensure_ytm_client(ytm_client, auth_source).await {
        Ok(client) => {
            let mode = client.auth_mode_label();
            let authenticated = client.is_authenticated();
            match client.library_playlists().await {
                Ok(playlists) => {
                    let lib_count = playlists.len();
                    *library_playlists = playlists;
                    let merged = ytm::merge_playlists(library_playlists, saved_playlists);
                    push_playlists_model(ui_weak, &merged, active_playlist_id);
                    let status = if authenticated {
                        format!(
                            "Connected via {mode}: {lib_count} library playlist(s), {} saved.",
                            saved_playlists.len()
                        )
                    } else {
                        format!(
                            "Unauthenticated mode: {} saved playlist(s). Paste a playlist URL/ID or run 'ytm-client --login'.",
                            saved_playlists.len()
                        )
                    };
                    set_status(ui_weak, status, false);
                }
                Err(err) => {
                    let merged = ytm::merge_playlists(library_playlists, saved_playlists);
                    push_playlists_model(ui_weak, &merged, active_playlist_id);
                    set_status(ui_weak, format!("Failed to load playlists: {err}"), true);
                }
            }
        }
        Err(err) => {
            let merged = ytm::merge_playlists(library_playlists, saved_playlists);
            push_playlists_model(ui_weak, &merged, active_playlist_id);
            set_status(ui_weak, err.to_string(), true);
        }
    }
    set_loading_playlists(ui_weak, false);
}

fn push_playback_state(ui_weak: &Weak<AppWindow>, state: &PlaybackState, queue: &Queue) {
    let label = state
        .current_track
        .as_ref()
        .map(Track::display_label)
        .unwrap_or_else(|| "Nothing playing".to_string());
    let status = state.status.to_string();
    let is_paused = state.is_paused;
    let has_track = state.current_track.is_some();
    let can_prev = queue.has_previous();
    let can_next = queue.has_next();
    let pos_secs = state.position_secs.unwrap_or(0) as f32;
    let dur_secs = state.duration_secs.unwrap_or(0) as f32;
    let pos_text = format_duration(state.position_secs);
    let dur_text = format_duration(state.duration_secs);
    let vol = state.volume;
    let vol_text = format!("{vol}%");

    let weak = ui_weak.clone();
    let _ = slint::invoke_from_event_loop(move || {
        if let Some(app) = weak.upgrade() {
            app.set_now_playing_label(SharedString::from(label));
            app.set_playback_status(SharedString::from(status));
            app.set_is_paused(is_paused);
            app.set_has_track(has_track);
            app.set_can_prev(can_prev);
            app.set_can_next(can_next);
            app.set_duration_secs(dur_secs);
            app.set_duration_text(SharedString::from(dur_text));
            if !app.get_is_seeking() {
                app.set_position_secs(pos_secs);
                app.set_position_text(SharedString::from(pos_text));
            }
            app.set_volume(vol as f32);
            app.set_volume_text(SharedString::from(vol_text));
        }
    });
}

fn push_queue_model(ui_weak: &Weak<AppWindow>, queue: &Queue) {
    let current_idx = queue.current_index();
    let rows: Vec<TrackRow> = queue
        .tracks()
        .iter()
        .enumerate()
        .map(|(idx, track)| TrackRow {
            display_label: SharedString::from(track.display_label()),
            duration: SharedString::from(format_duration(track.duration_secs)),
            is_active: current_idx == Some(idx),
        })
        .collect();

    let weak = ui_weak.clone();
    let _ = slint::invoke_from_event_loop(move || {
        if let Some(app) = weak.upgrade() {
            let model = Rc::new(VecModel::from(rows));
            app.set_queue_tracks(ModelRc::from(model));
        }
    });
}

fn push_search_model(ui_weak: &Weak<AppWindow>, results: &[Track]) {
    let rows: Vec<TrackRow> = results
        .iter()
        .map(|track| TrackRow {
            display_label: SharedString::from(track.display_label()),
            duration: SharedString::from(format_duration(track.duration_secs)),
            is_active: false,
        })
        .collect();

    let weak = ui_weak.clone();
    let _ = slint::invoke_from_event_loop(move || {
        if let Some(app) = weak.upgrade() {
            let model = Rc::new(VecModel::from(rows));
            app.set_search_results(ModelRc::from(model));
        }
    });
}

fn push_playlists_model(
    ui_weak: &Weak<AppWindow>,
    playlists: &[PlaylistSummary],
    active_id: Option<&str>,
) {
    let rows: Vec<PlaylistRow> = playlists
        .iter()
        .map(|pl| PlaylistRow {
            id: SharedString::from(pl.id.as_str()),
            title: SharedString::from(pl.title.as_str()),
            track_count: SharedString::from(pl.track_count.as_deref().unwrap_or("")),
            is_active: active_id == Some(pl.id.as_str()),
            is_saved: pl.is_saved,
        })
        .collect();

    let weak = ui_weak.clone();
    let _ = slint::invoke_from_event_loop(move || {
        if let Some(app) = weak.upgrade() {
            let model = Rc::new(VecModel::from(rows));
            app.set_playlists(ModelRc::from(model));
        }
    });
}

fn set_status(ui_weak: &Weak<AppWindow>, msg: String, is_error: bool) {
    let weak = ui_weak.clone();
    let _ = slint::invoke_from_event_loop(move || {
        if let Some(app) = weak.upgrade() {
            app.set_status_message(SharedString::from(msg));
            app.set_status_is_error(is_error);
        }
    });
}

fn set_searching(ui_weak: &Weak<AppWindow>, searching: bool) {
    let weak = ui_weak.clone();
    let _ = slint::invoke_from_event_loop(move || {
        if let Some(app) = weak.upgrade() {
            app.set_is_searching(searching);
        }
    });
}

fn set_loading_playlists(ui_weak: &Weak<AppWindow>, loading: bool) {
    let weak = ui_weak.clone();
    let _ = slint::invoke_from_event_loop(move || {
        if let Some(app) = weak.upgrade() {
            app.set_is_loading_playlists(loading);
        }
    });
}

fn set_adding_playlist(ui_weak: &Weak<AppWindow>, adding: bool) {
    let weak = ui_weak.clone();
    let _ = slint::invoke_from_event_loop(move || {
        if let Some(app) = weak.upgrade() {
            app.set_is_adding_playlist(adding);
        }
    });
}

fn clear_playlist_input(ui_weak: &Weak<AppWindow>) {
    let weak = ui_weak.clone();
    let _ = slint::invoke_from_event_loop(move || {
        if let Some(app) = weak.upgrade() {
            app.set_playlist_input(SharedString::new());
        }
    });
}

fn set_active_tab(ui_weak: &Weak<AppWindow>, tab: i32) {
    let weak = ui_weak.clone();
    let _ = slint::invoke_from_event_loop(move || {
        if let Some(app) = weak.upgrade() {
            app.set_active_tab(tab);
        }
    });
}

fn clear_seeking(ui_weak: &Weak<AppWindow>) {
    let weak = ui_weak.clone();
    let _ = slint::invoke_from_event_loop(move || {
        if let Some(app) = weak.upgrade() {
            app.set_is_seeking(false);
        }
    });
}

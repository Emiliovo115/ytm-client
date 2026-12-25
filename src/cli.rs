use std::io::{self, BufRead, Write};
use std::path::PathBuf;
use std::process::ExitCode;

use tokio::sync::mpsc;

use ytm_client::config::{self, AuthSource, SavedPlaylist};
use ytm_client::error::ClientError;
use ytm_client::player::{PlaybackState, Player, PlayerEvent};
use ytm_client::queue::{Queue, Track, format_duration};
use ytm_client::ytm::{self, PlaylistSummary, YtmClient};

const DEFAULT_SEARCH_LIMIT: usize = 10;

#[derive(Debug, PartialEq)]
enum SeekTarget {
    Relative(f64),
    Absolute(f64),
}

#[derive(Debug, PartialEq, Eq)]
enum AddTarget {
    VideoId(String),
    SearchIndex(usize),
}

#[derive(Debug, PartialEq)]
enum CliCommand {
    Pause,
    Resume,
    Volume(u8),
    Next,
    Prev,
    Seek(SeekTarget),
    Add(AddTarget),
    Search(String),
    PlaySearchIndex(usize),
    Playlists,
    LoadPlaylist(String),
    SavePlaylist(String),
    RemovePlaylist(String),
    Queue,
    Status,
    Quit,
    Help,
    Empty,
    Invalid(String),
}

fn parse_seek_arg(arg: &str) -> Result<SeekTarget, String> {
    if arg.starts_with('+') || arg.starts_with('-') {
        let secs = arg
            .parse::<f64>()
            .ok()
            .filter(|v| v.is_finite())
            .ok_or_else(|| "Usage: seek <+10|-10|mm:ss|secs>".to_string())?;
        return Ok(SeekTarget::Relative(secs));
    }

    if arg.contains(':') {
        let parts: Vec<&str> = arg.split(':').collect();
        let secs = match parts.as_slice() {
            [mm, ss] => {
                let m = mm
                    .parse::<u64>()
                    .map_err(|_| "Invalid timestamp; expected mm:ss.".to_string())?;
                let s = ss
                    .parse::<u64>()
                    .map_err(|_| "Invalid timestamp; expected mm:ss.".to_string())?;
                if s >= 60 {
                    return Err("Seconds must be less than 60 in mm:ss format.".to_string());
                }
                m.saturating_mul(60).saturating_add(s)
            }
            [hh, mm, ss] => {
                let h = hh
                    .parse::<u64>()
                    .map_err(|_| "Invalid timestamp; expected hh:mm:ss.".to_string())?;
                let m = mm
                    .parse::<u64>()
                    .map_err(|_| "Invalid timestamp; expected hh:mm:ss.".to_string())?;
                let s = ss
                    .parse::<u64>()
                    .map_err(|_| "Invalid timestamp; expected hh:mm:ss.".to_string())?;
                if m >= 60 || s >= 60 {
                    return Err(
                        "Minutes and seconds must be less than 60 in hh:mm:ss format.".to_string(),
                    );
                }
                h.saturating_mul(3600)
                    .saturating_add(m.saturating_mul(60))
                    .saturating_add(s)
            }
            _ => return Err("Usage: seek <+10|-10|mm:ss|secs>".to_string()),
        };
        return Ok(SeekTarget::Absolute(secs as f64));
    }

    let secs = arg
        .parse::<f64>()
        .ok()
        .filter(|v| v.is_finite() && *v >= 0.0)
        .ok_or_else(|| "Usage: seek <+10|-10|mm:ss|secs>".to_string())?;
    Ok(SeekTarget::Absolute(secs))
}

fn parse_one_based_index(raw: &str, usage: &str) -> Result<usize, String> {
    raw.parse::<usize>()
        .ok()
        .filter(|&n| n >= 1)
        .map(|n| n - 1)
        .ok_or_else(|| usage.to_string())
}

fn parse_command(line: &str) -> CliCommand {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return CliCommand::Empty;
    }

    let (cmd, rest) = match trimmed.split_once(char::is_whitespace) {
        Some((c, r)) => (c, r.trim()),
        None => (trimmed, ""),
    };

    match cmd.to_ascii_lowercase().as_str() {
        "pause" if rest.is_empty() => CliCommand::Pause,
        "resume" if rest.is_empty() => CliCommand::Resume,
        "next" if rest.is_empty() => CliCommand::Next,
        "prev" | "previous" if rest.is_empty() => CliCommand::Prev,
        "playlists" if rest.is_empty() => CliCommand::Playlists,
        "queue" if rest.is_empty() => CliCommand::Queue,
        "status" if rest.is_empty() => CliCommand::Status,
        "quit" | "exit" if rest.is_empty() => CliCommand::Quit,
        "help" | "?" if rest.is_empty() => CliCommand::Help,
        "volume" => {
            let mut parts = rest.split_whitespace();
            let Some(val) = parts.next() else {
                return CliCommand::Invalid("Usage: volume <0-100>".to_string());
            };
            if parts.next().is_some() {
                return CliCommand::Invalid("Usage: volume <0-100>".to_string());
            }
            match val.parse::<u8>() {
                Ok(v) if v <= 100 => CliCommand::Volume(v),
                _ => CliCommand::Invalid("Volume must be an integer from 0 to 100.".to_string()),
            }
        }
        "seek" => {
            let mut parts = rest.split_whitespace();
            let Some(arg) = parts.next() else {
                return CliCommand::Invalid("Usage: seek <+10|-10|mm:ss|secs>".to_string());
            };
            if parts.next().is_some() {
                return CliCommand::Invalid("Usage: seek <+10|-10|mm:ss|secs>".to_string());
            }
            match parse_seek_arg(arg) {
                Ok(target) => CliCommand::Seek(target),
                Err(msg) => CliCommand::Invalid(msg),
            }
        }
        "add" => {
            let mut parts = rest.split_whitespace();
            let Some(arg) = parts.next() else {
                return CliCommand::Invalid("Usage: add <video_id | n | #n>".to_string());
            };
            if parts.next().is_some() {
                return CliCommand::Invalid("Usage: add <video_id | n | #n>".to_string());
            }
            if let Some(num) = arg.strip_prefix('#') {
                match parse_one_based_index(num, "Usage: add <video_id | n | #n>") {
                    Ok(idx) => CliCommand::Add(AddTarget::SearchIndex(idx)),
                    Err(msg) => CliCommand::Invalid(msg),
                }
            } else if arg.len() < 11 && arg.bytes().all(|b| b.is_ascii_digit()) {
                match parse_one_based_index(arg, "Usage: add <video_id | n | #n>") {
                    Ok(idx) => CliCommand::Add(AddTarget::SearchIndex(idx)),
                    Err(msg) => CliCommand::Invalid(msg),
                }
            } else {
                CliCommand::Add(AddTarget::VideoId(arg.to_string()))
            }
        }
        "search" => {
            if rest.is_empty() {
                CliCommand::Invalid("Usage: search <query>".to_string())
            } else {
                CliCommand::Search(rest.to_string())
            }
        }
        "play" => {
            let mut parts = rest.split_whitespace();
            let Some(arg) = parts.next() else {
                return CliCommand::Invalid("Usage: play <search_index>".to_string());
            };
            if parts.next().is_some() {
                return CliCommand::Invalid("Usage: play <search_index>".to_string());
            }
            let raw = arg.strip_prefix('#').unwrap_or(arg);
            match parse_one_based_index(raw, "Usage: play <search_index>") {
                Ok(idx) => CliCommand::PlaySearchIndex(idx),
                Err(msg) => CliCommand::Invalid(msg),
            }
        }
        "playlist" => {
            let mut parts = rest.split_whitespace();
            let Some(arg) = parts.next() else {
                return CliCommand::Invalid("Usage: playlist <index | id | url>".to_string());
            };
            if parts.next().is_some() {
                return CliCommand::Invalid("Usage: playlist <index | id | url>".to_string());
            }
            CliCommand::LoadPlaylist(arg.to_string())
        }
        "save-playlist" => {
            let mut parts = rest.split_whitespace();
            let Some(arg) = parts.next() else {
                return CliCommand::Invalid("Usage: save-playlist <id | url>".to_string());
            };
            if parts.next().is_some() {
                return CliCommand::Invalid("Usage: save-playlist <id | url>".to_string());
            }
            CliCommand::SavePlaylist(arg.to_string())
        }
        "remove-playlist" => {
            let mut parts = rest.split_whitespace();
            let Some(arg) = parts.next() else {
                return CliCommand::Invalid("Usage: remove-playlist <index | id>".to_string());
            };
            if parts.next().is_some() {
                return CliCommand::Invalid("Usage: remove-playlist <index | id>".to_string());
            }
            CliCommand::RemovePlaylist(arg.to_string())
        }
        _ => CliCommand::Invalid(format!(
            "Unknown command '{trimmed}'. Type 'help' to see available commands."
        )),
    }
}

fn print_status(state: &PlaybackState) {
    let track_info = match (&state.current_track, state.queue_index) {
        (Some(track), Some(idx)) => {
            format!("[{}/{}] {}", idx + 1, state.queue_len, track.display_label())
        }
        _ => "None".to_string(),
    };

    println!(
        "Status: {} | Track: {} | Time: {} / {} | Volume: {}%",
        state.status,
        track_info,
        format_duration(state.position_secs),
        format_duration(state.duration_secs),
        state.volume,
    );
}

fn print_queue(queue: &Queue) {
    if queue.is_empty() {
        println!("Queue is empty.");
        return;
    }

    println!("Queue ({} track(s)):", queue.len());
    for (idx, track) in queue.tracks().iter().enumerate() {
        let marker = if queue.current_index() == Some(idx) {
            ">"
        } else {
            " "
        };
        if let Some(dur) = track.duration_secs {
            println!(
                "  {marker} {}. {} [{}]",
                idx + 1,
                track.display_label(),
                format_duration(Some(dur))
            );
        } else {
            println!("  {marker} {}. {}", idx + 1, track.display_label());
        }
    }
}

fn print_search_results(results: &[Track]) {
    if results.is_empty() {
        println!("No matching songs found.");
        return;
    }

    println!("Search results ({}):", results.len());
    for (idx, track) in results.iter().enumerate() {
        println!(
            "  {}. {} [{}]",
            idx + 1,
            track.display_label(),
            format_duration(track.duration_secs)
        );
    }
    println!("Use 'play <n>' to play now or 'add <n>' to queue.");
}

fn print_playlists(playlists: &[PlaylistSummary], authenticated: bool) {
    if playlists.is_empty() {
        if authenticated {
            println!("No playlists found.");
        } else {
            println!("No saved playlists yet. Use 'save-playlist <url|id>' or run 'ytm-client --login' for account playlists.");
        }
        return;
    }

    println!("Playlists ({}):", playlists.len());
    for (idx, pl) in playlists.iter().enumerate() {
        let tag = if pl.is_saved { " [saved]" } else { "" };
        match &pl.track_count {
            Some(count) => println!("  {}. {} ({}){} [{}]", idx + 1, pl.title, count, tag, pl.id),
            None => println!("  {}. {}{} [{}]", idx + 1, pl.title, tag, pl.id),
        }
    }
    println!("Use 'playlist <n|id|url>' to load, 'save-playlist <id|url>' to pin, or 'remove-playlist <n|id>' to unpin.");
}

fn print_help() {
    println!("Playback:  pause | resume | volume <0-100> | next | prev | seek <+10|-10|mm:ss|secs>");
    println!("Library:   search <query> | play <n> | playlists | playlist <n|id|url>");
    println!("Bookmarks: save-playlist <id|url> | remove-playlist <n|id>");
    println!("Queue:     add <video_id|n> | queue | status | quit");
}

fn print_prompt() {
    print!("> ");
    let _ = io::stdout().flush();
}

async fn ensure_ytm_client<'a>(
    slot: &'a mut Option<YtmClient>,
    auth_source: &AuthSource,
) -> Result<&'a mut YtmClient, ClientError> {
    if slot.is_none() {
        let client = YtmClient::connect(auth_source).await?;
        println!("YouTube Music mode: {}", client.auth_mode_label());
        *slot = Some(client);
    }
    Ok(slot.as_mut().expect("initialized above"))
}

/// Spawns a detached OS thread to read lines from stdin so shutdown (`Ctrl+C`, `quit`, HTTP 429)
/// does not block waiting for a final Enter keypress on Windows.
fn spawn_stdin_reader() -> mpsc::UnboundedReceiver<String> {
    let (tx, rx) = mpsc::unbounded_channel();
    std::thread::spawn(move || {
        let stdin = io::stdin();
        for line in stdin.lock().lines() {
            match line {
                Ok(text) => {
                    if tx.send(text).is_err() {
                        break;
                    }
                }
                Err(_) => break,
            }
        }
    });
    rx
}

async fn wait_for_termination_signal() {
    #[cfg(windows)]
    {
        use tokio::signal::windows;

        let mut sig_c = windows::ctrl_c().ok();
        let mut sig_break = windows::ctrl_break().ok();
        let mut sig_close = windows::ctrl_close().ok();

        tokio::select! {
            _ = async {
                if let Some(s) = sig_c.as_mut() {
                    s.recv().await;
                } else {
                    std::future::pending::<()>().await;
                }
            } => {}
            _ = async {
                if let Some(s) = sig_break.as_mut() {
                    s.recv().await;
                } else {
                    std::future::pending::<()>().await;
                }
            } => {}
            _ = async {
                if let Some(s) = sig_close.as_mut() {
                    s.recv().await;
                } else {
                    std::future::pending::<()>().await;
                }
            } => {}
        }
    }

    #[cfg(not(windows))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

/// Runs the interactive CLI mode on a single-threaded Tokio runtime.
pub fn run(explicit_cookies: Option<PathBuf>, video_ids: Vec<String>) -> ExitCode {
    let rt = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(err) => {
            eprintln!("Failed to initialize async runtime: {err}");
            return ExitCode::FAILURE;
        }
    };

    rt.block_on(run_async(explicit_cookies, video_ids))
}

async fn run_async(explicit_cookies: Option<PathBuf>, video_ids: Vec<String>) -> ExitCode {
    let auth_source = config::resolve_auth_source(explicit_cookies.as_deref());
    let saved_path = config::saved_playlists_path();

    let mut initial_tracks = Vec::with_capacity(video_ids.len());
    for id in &video_ids {
        match Track::from_video_id(id) {
            Ok(track) => initial_tracks.push(track),
            Err(err) => {
                eprintln!("Error: {err}");
                return ExitCode::FAILURE;
            }
        }
    }

    let mut player = match Player::start().await {
        Ok(player) => player,
        Err(err) => {
            eprintln!("Failed to initialize mpv player: {err}");
            return ExitCode::FAILURE;
        }
    };

    if !initial_tracks.is_empty()
        && let Err(err) = player.load_queue(initial_tracks).await
    {
        eprintln!("Error: {err}");
        player.shutdown().await;
        return ExitCode::FAILURE;
    }

    print_help();
    if video_ids.is_empty() {
        println!(
            "Started in idle mode. Use 'search <query>', 'playlists', 'save-playlist <url|id>', or 'add <video_id>'."
        );
    }
    print_prompt();

    let mut ytm_client: Option<YtmClient> = None;
    let mut last_search: Vec<Track> = Vec::new();
    let mut last_playlists: Vec<PlaylistSummary> = config::load_saved_playlists(&saved_path)
        .map(|saved| ytm::merge_playlists(&[], &saved))
        .unwrap_or_default();

    let mut stdin_rx = spawn_stdin_reader();
    let shutdown_signal = wait_for_termination_signal();
    tokio::pin!(shutdown_signal);

    let mut exit_code = ExitCode::SUCCESS;

    loop {
        tokio::select! {
            _ = &mut shutdown_signal => {
                println!("\nTermination signal received. Shutting down mpv...");
                break;
            }
            maybe_line = stdin_rx.recv() => {
                let Some(line) = maybe_line else {
                    println!("\nInput closed. Shutting down...");
                    break;
                };

                match parse_command(&line) {
                    CliCommand::Pause => {
                        if let Err(err) = player.pause().await {
                            eprintln!("Pause failed: {err}");
                        } else {
                            println!("Paused.");
                        }
                    }
                    CliCommand::Resume => {
                        if let Err(err) = player.resume().await {
                            eprintln!("Resume failed: {err}");
                        } else {
                            println!("Resumed.");
                        }
                    }
                    CliCommand::Volume(vol) => {
                        if let Err(err) = player.set_volume(vol).await {
                            eprintln!("Set volume failed: {err}");
                        } else {
                            println!("Volume set to {vol}%.");
                        }
                    }
                    CliCommand::Next => {
                        match player.next_track().await {
                            Ok(Some(track)) => {
                                println!("Skipping to next track: {}", track.display_label());
                            }
                            Ok(None) => println!("Already at the end of the queue."),
                            Err(err) => eprintln!("Next track failed: {err}"),
                        }
                    }
                    CliCommand::Prev => {
                        match player.prev_track().await {
                            Ok(Some(track)) => {
                                println!("Returning to previous track: {}", track.display_label());
                            }
                            Ok(None) => println!("Already at the beginning of the queue."),
                            Err(err) => eprintln!("Previous track failed: {err}"),
                        }
                    }
                    CliCommand::Seek(target) => {
                        let res = match target {
                            SeekTarget::Relative(secs) => player.seek_relative(secs).await,
                            SeekTarget::Absolute(secs) => player.seek_absolute(secs).await,
                        };
                        match res {
                            Ok(()) => match target {
                                SeekTarget::Relative(secs) => {
                                    println!("Seeked {:+}s.", secs);
                                }
                                SeekTarget::Absolute(secs) => {
                                    println!("Seeked to {}.", format_duration(Some(secs as u64)));
                                }
                            },
                            Err(err) => eprintln!("Seek failed: {err}"),
                        }
                    }
                    CliCommand::Add(AddTarget::VideoId(video_id)) => {
                        match Track::from_video_id(&video_id) {
                            Ok(track) => {
                                let label = track.display_label();
                                match player.enqueue(track).await {
                                    Ok(true) => println!("Added '{label}' and started playback."),
                                    Ok(false) => println!("Added '{label}' to queue."),
                                    Err(err) => eprintln!("Failed to add track: {err}"),
                                }
                            }
                            Err(err) => eprintln!("Error: {err}"),
                        }
                    }
                    CliCommand::Add(AddTarget::SearchIndex(idx)) => {
                        if let Some(track) = last_search.get(idx).cloned() {
                            let label = track.display_label();
                            match player.enqueue(track).await {
                                Ok(true) => println!("Added '{label}' and started playback."),
                                Ok(false) => println!("Added '{label}' to queue."),
                                Err(err) => eprintln!("Failed to add track: {err}"),
                            }
                        } else if last_search.is_empty() {
                            eprintln!("No search results yet. Run 'search <query>' first.");
                        } else {
                            eprintln!(
                                "Invalid search index #{}. Choose 1..={}.",
                                idx + 1,
                                last_search.len()
                            );
                        }
                    }
                    CliCommand::Search(query) => {
                        match ensure_ytm_client(&mut ytm_client, &auth_source).await {
                            Ok(client) => match client.search_songs(&query, DEFAULT_SEARCH_LIMIT).await {
                                Ok(results) => {
                                    last_search = results;
                                    print_search_results(&last_search);
                                }
                                Err(err) => eprintln!("Search failed: {err}"),
                            },
                            Err(err) => eprintln!("{err}"),
                        }
                    }
                    CliCommand::PlaySearchIndex(idx) => {
                        if let Some(track) = last_search.get(idx).cloned() {
                            let label = track.display_label();
                            if let Err(err) = player.load_queue(vec![track]).await {
                                eprintln!("Failed to play '{label}': {err}");
                            }
                        } else if last_search.is_empty() {
                            eprintln!("No search results yet. Run 'search <query>' first.");
                        } else {
                            eprintln!(
                                "Invalid search index {}. Choose 1..={}.",
                                idx + 1,
                                last_search.len()
                            );
                        }
                    }
                    CliCommand::Playlists => {
                        let saved = config::load_saved_playlists(&saved_path).unwrap_or_default();
                        match ensure_ytm_client(&mut ytm_client, &auth_source).await {
                            Ok(client) => {
                                let authenticated = client.is_authenticated();
                                match client.library_playlists().await {
                                    Ok(library) => {
                                        last_playlists = ytm::merge_playlists(&library, &saved);
                                        print_playlists(&last_playlists, authenticated);
                                    }
                                    Err(err) => eprintln!("Failed to load playlists: {err}"),
                                }
                            }
                            Err(err) => eprintln!("{err}"),
                        }
                    }
                    CliCommand::SavePlaylist(input) => {
                        match ensure_ytm_client(&mut ytm_client, &auth_source).await {
                            Ok(client) => match client.playlist_summary(&input).await {
                                Ok(summary) => {
                                    match config::upsert_saved_playlist(
                                        &saved_path,
                                        SavedPlaylist {
                                            id: summary.id.clone(),
                                            title: summary.title.clone(),
                                            track_count: summary.track_count.clone(),
                                        },
                                    ) {
                                        Ok(updated) => {
                                            println!(
                                                "Saved playlist '{}' [{}] to '{}'.",
                                                summary.title,
                                                summary.id,
                                                saved_path.display()
                                            );
                                            let existing_lib: Vec<PlaylistSummary> = last_playlists
                                                .iter()
                                                .filter(|p| !p.is_saved)
                                                .cloned()
                                                .collect();
                                            last_playlists = ytm::merge_playlists(&existing_lib, &updated);
                                        }
                                        Err(err) => eprintln!("{err}"),
                                    }
                                }
                                Err(err) => eprintln!("Failed to resolve playlist: {err}"),
                            },
                            Err(err) => eprintln!("{err}"),
                        }
                    }
                    CliCommand::RemovePlaylist(arg) => {
                        let target_id = if let Ok(idx) = parse_one_based_index(&arg, "") {
                            match last_playlists.get(idx) {
                                Some(pl) if pl.is_saved => Some(pl.id.clone()),
                                Some(pl) => {
                                    eprintln!("'{}' is a synced account playlist and cannot be unpinned locally.", pl.title);
                                    None
                                }
                                None => {
                                    eprintln!("Invalid playlist index {arg}. Run 'playlists' first.");
                                    None
                                }
                            }
                        } else {
                            ytm::parse_playlist_id(&arg).ok().or(Some(arg))
                        };

                        if let Some(id) = target_id {
                            match config::remove_saved_playlist(&saved_path, &id) {
                                Ok((updated, true)) => {
                                    println!("Removed saved playlist [{id}].");
                                    let existing_lib: Vec<PlaylistSummary> = last_playlists
                                        .iter()
                                        .filter(|p| !p.is_saved)
                                        .cloned()
                                        .collect();
                                    last_playlists = ytm::merge_playlists(&existing_lib, &updated);
                                }
                                Ok((_, false)) => println!("No locally saved playlist found for '{id}'."),
                                Err(err) => eprintln!("{err}"),
                            }
                        }
                    }
                    CliCommand::LoadPlaylist(arg) => {
                        let resolved = if let Ok(idx) = parse_one_based_index(&arg, "") {
                            if let Some(pl) = last_playlists.get(idx) {
                                Some((pl.id.clone(), pl.title.clone()))
                            } else {
                                eprintln!(
                                    "Invalid playlist index {arg}. Run 'playlists' first or pass a playlist ID/URL."
                                );
                                None
                            }
                        } else {
                            Some((arg.clone(), arg))
                        };

                        if let Some((playlist_id, display_name)) = resolved {
                            match ensure_ytm_client(&mut ytm_client, &auth_source).await {
                                Ok(client) => {
                                    println!("Fetching tracks for playlist '{display_name}'...");
                                    match client.playlist_tracks(&playlist_id).await {
                                        Ok(tracks) if tracks.is_empty() => {
                                            println!("Playlist '{display_name}' has no playable tracks.");
                                        }
                                        Ok(tracks) => {
                                            let count = tracks.len();
                                            if let Err(err) = player.load_queue(tracks).await {
                                                eprintln!("Failed to load playlist into queue: {err}");
                                            } else {
                                                println!(
                                                    "Loaded {count} track(s) from '{display_name}' into queue."
                                                );
                                            }
                                        }
                                        Err(err) => eprintln!("Failed to fetch playlist tracks: {err}"),
                                    }
                                }
                                Err(err) => eprintln!("{err}"),
                            }
                        }
                    }
                    CliCommand::Queue => {
                        print_queue(player.queue());
                    }
                    CliCommand::Status => {
                        print_status(&player.state());
                    }
                    CliCommand::Quit => {
                        println!("Quitting...");
                        break;
                    }
                    CliCommand::Help => {
                        print_help();
                    }
                    CliCommand::Empty => {}
                    CliCommand::Invalid(msg) => {
                        eprintln!("{msg}");
                    }
                }
                print_prompt();
            }
            maybe_event = player.next_event() => {
                match maybe_event {
                    Some(PlayerEvent::LoadingTrack { track, queue_index, queue_len }) => {
                        println!(
                            "\rLoading [{}/{}] '{}' via mpv ytdl_hook...",
                            queue_index + 1,
                            queue_len,
                            track.display_label()
                        );
                        print_prompt();
                    }
                    Some(PlayerEvent::Status(msg)) => {
                        println!("\r{msg}");
                        print_prompt();
                    }
                    Some(PlayerEvent::Playing { track }) => {
                        println!("\rPlaying '{}'.", track.display_label());
                        print_prompt();
                    }
                    Some(PlayerEvent::StateChanged) => {
                        // Silently tracked in PlaybackState for the `status` command.
                    }
                    Some(PlayerEvent::RetryingAfter403 { detail }) => {
                        eprintln!(
                            "\rHTTP 403 detected ({detail}). Retrying once with a fresh load..."
                        );
                        print_prompt();
                    }
                    Some(PlayerEvent::RateLimited429 { detail }) => {
                        eprintln!(
                            "\rHTTP 429 Too Many Requests ({detail}). Stopping playback."
                        );
                        exit_code = ExitCode::FAILURE;
                        break;
                    }
                    Some(PlayerEvent::QueueFinished) => {
                        println!(
                            "\rQueue finished. Use 'search <query>', 'playlists', 'add <video_id>', 'prev', or 'quit'."
                        );
                        print_prompt();
                    }
                    Some(PlayerEvent::PlaybackError(err)) => {
                        eprintln!("\rPlayback error: {err}");
                        exit_code = ExitCode::FAILURE;
                        break;
                    }
                    Some(PlayerEvent::MpvExited) | None => {
                        eprintln!("\rmpv process exited unexpectedly.");
                        exit_code = ExitCode::FAILURE;
                        break;
                    }
                }
            }
        }
    }

    player.shutdown().await;
    exit_code
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_cli_commands() {
        assert_eq!(parse_command("pause"), CliCommand::Pause);
        assert_eq!(parse_command("  RESUME "), CliCommand::Resume);
        assert_eq!(parse_command("volume 0"), CliCommand::Volume(0));
        assert_eq!(parse_command("volume 75"), CliCommand::Volume(75));
        assert_eq!(parse_command("volume 100"), CliCommand::Volume(100));
        assert_eq!(parse_command("next"), CliCommand::Next);
        assert_eq!(parse_command("prev"), CliCommand::Prev);
        assert_eq!(parse_command("previous"), CliCommand::Prev);
        assert_eq!(parse_command("queue"), CliCommand::Queue);
        assert_eq!(parse_command("status"), CliCommand::Status);
        assert_eq!(parse_command("playlists"), CliCommand::Playlists);
        assert_eq!(
            parse_command("search Daft Punk Around the World"),
            CliCommand::Search("Daft Punk Around the World".to_string())
        );
        assert_eq!(parse_command("play 1"), CliCommand::PlaySearchIndex(0));
        assert_eq!(parse_command("play #3"), CliCommand::PlaySearchIndex(2));
        assert_eq!(
            parse_command("playlist 2"),
            CliCommand::LoadPlaylist("2".to_string())
        );
        assert_eq!(
            parse_command("playlist https://music.youtube.com/playlist?list=PLabc123"),
            CliCommand::LoadPlaylist("https://music.youtube.com/playlist?list=PLabc123".to_string())
        );
        assert_eq!(
            parse_command("save-playlist PLabc123"),
            CliCommand::SavePlaylist("PLabc123".to_string())
        );
        assert_eq!(
            parse_command("remove-playlist 1"),
            CliCommand::RemovePlaylist("1".to_string())
        );
        assert_eq!(
            parse_command("add dQw4w9WgXcQ"),
            CliCommand::Add(AddTarget::VideoId("dQw4w9WgXcQ".to_string()))
        );
        assert_eq!(
            parse_command("add 8"),
            CliCommand::Add(AddTarget::SearchIndex(7))
        );
        assert_eq!(
            parse_command("add #2"),
            CliCommand::Add(AddTarget::SearchIndex(1))
        );
        assert_eq!(
            parse_command("seek +10"),
            CliCommand::Seek(SeekTarget::Relative(10.0))
        );
        assert_eq!(
            parse_command("seek -15"),
            CliCommand::Seek(SeekTarget::Relative(-15.0))
        );
        assert_eq!(
            parse_command("seek 1:30"),
            CliCommand::Seek(SeekTarget::Absolute(90.0))
        );
        assert_eq!(
            parse_command("seek 1:02:05"),
            CliCommand::Seek(SeekTarget::Absolute(3725.0))
        );
        assert_eq!(
            parse_command("seek 45"),
            CliCommand::Seek(SeekTarget::Absolute(45.0))
        );
        assert_eq!(parse_command("quit"), CliCommand::Quit);
        assert_eq!(parse_command(""), CliCommand::Empty);

        assert!(matches!(parse_command("volume 101"), CliCommand::Invalid(_)));
        assert!(matches!(parse_command("volume -5"), CliCommand::Invalid(_)));
        assert!(matches!(parse_command("volume"), CliCommand::Invalid(_)));
        assert!(matches!(parse_command("pause now"), CliCommand::Invalid(_)));
        assert!(matches!(parse_command("seek"), CliCommand::Invalid(_)));
        assert!(matches!(parse_command("seek 1:60"), CliCommand::Invalid(_)));
        assert!(matches!(parse_command("add"), CliCommand::Invalid(_)));
        assert!(matches!(parse_command("add 0"), CliCommand::Invalid(_)));
        assert!(matches!(parse_command("add #0"), CliCommand::Invalid(_)));
        assert!(matches!(parse_command("search"), CliCommand::Invalid(_)));
        assert!(matches!(parse_command("play 0"), CliCommand::Invalid(_)));
        assert!(matches!(parse_command("playlist"), CliCommand::Invalid(_)));
        assert!(matches!(parse_command("save-playlist"), CliCommand::Invalid(_)));
        assert!(matches!(parse_command("remove-playlist"), CliCommand::Invalid(_)));
    }
}

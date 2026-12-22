use std::io::{self, BufRead, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use tokio::sync::mpsc;

use ytm_client::error::ClientError;
use ytm_client::player::{PlaybackState, Player, PlayerEvent};
use ytm_client::queue::{Queue, Track};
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
    Queue,
    Status,
    Quit,
    Help,
    Empty,
    Invalid(String),
}

#[derive(Debug, PartialEq, Eq)]
struct StartupArgs {
    show_help: bool,
    cookies_path: Option<PathBuf>,
    video_ids: Vec<String>,
}

fn parse_startup_args(args: &[String]) -> Result<StartupArgs, String> {
    let mut cookies_path = None;
    let mut video_ids = Vec::new();
    let mut iter = args.iter();

    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "-h" | "--help" => {
                return Ok(StartupArgs {
                    show_help: true,
                    cookies_path: None,
                    video_ids: Vec::new(),
                });
            }
            "--cookies" => {
                let Some(path) = iter.next() else {
                    return Err("Missing path after --cookies.".to_string());
                };
                cookies_path = Some(PathBuf::from(path));
            }
            other if other.starts_with("--cookies=") => {
                let path = &other["--cookies=".len()..];
                if path.is_empty() {
                    return Err("Missing path after --cookies=.".to_string());
                }
                cookies_path = Some(PathBuf::from(path));
            }
            other => video_ids.push(other.to_string()),
        }
    }

    Ok(StartupArgs {
        show_help: false,
        cookies_path,
        video_ids,
    })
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
                return CliCommand::Invalid("Usage: playlist <index | playlist_id>".to_string());
            };
            if parts.next().is_some() {
                return CliCommand::Invalid("Usage: playlist <index | playlist_id>".to_string());
            }
            CliCommand::LoadPlaylist(arg.to_string())
        }
        _ => CliCommand::Invalid(format!(
            "Unknown command '{trimmed}'. Type 'help' to see available commands."
        )),
    }
}

fn format_time(secs: Option<u64>) -> String {
    match secs {
        None => "--:--".to_string(),
        Some(total) => {
            let hours = total / 3600;
            let mins = (total % 3600) / 60;
            let secs = total % 60;
            if hours > 0 {
                format!("{hours}:{mins:02}:{secs:02}")
            } else {
                format!("{mins:02}:{secs:02}")
            }
        }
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
        format_time(state.position_secs),
        format_time(state.duration_secs),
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
                format_time(Some(dur))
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
            format_time(track.duration_secs)
        );
    }
    println!("Use 'play <n>' to play now or 'add <n>' to queue.");
}

fn print_playlists(playlists: &[PlaylistSummary]) {
    if playlists.is_empty() {
        println!("No playlists found in your library.");
        return;
    }

    println!("Library playlists ({}):", playlists.len());
    for (idx, pl) in playlists.iter().enumerate() {
        match &pl.track_count {
            Some(count) => println!("  {}. {} ({}) [{}]", idx + 1, pl.title, count, pl.id),
            None => println!("  {}. {} [{}]", idx + 1, pl.title, pl.id),
        }
    }
    println!("Use 'playlist <n>' or 'playlist <id>' to load into the queue.");
}

fn print_help() {
    println!("Playback: pause | resume | volume <0-100> | next | prev | seek <+10|-10|mm:ss|secs>");
    println!("Library:  search <query> | play <n> | playlists | playlist <n|id>");
    println!("Queue:    add <video_id|n> | queue | status | quit");
}

fn print_prompt() {
    print!("> ");
    let _ = io::stdout().flush();
}

async fn ensure_ytm_client<'a>(
    slot: &'a mut Option<YtmClient>,
    cookies_path: &Path,
) -> Result<&'a YtmClient, ClientError> {
    if slot.is_none() {
        println!(
            "Connecting to YouTube Music using cookies from '{}'...",
            cookies_path.display()
        );
        let client = YtmClient::from_cookie_file(cookies_path).await?;
        *slot = Some(client);
    }
    Ok(slot.as_ref().expect("initialized above"))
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

#[tokio::main(flavor = "current_thread")]
async fn main() -> ExitCode {
    let raw_args: Vec<String> = std::env::args().skip(1).collect();
    let startup = match parse_startup_args(&raw_args) {
        Ok(parsed) => parsed,
        Err(msg) => {
            eprintln!("Error: {msg}");
            eprintln!("Usage: ytm-client [--cookies <path>] [video_id ...]");
            return ExitCode::FAILURE;
        }
    };

    if startup.show_help {
        println!("Usage: ytm-client [--cookies <path>] [video_id ...]");
        println!("Examples:");
        println!("  ytm-client");
        println!("  ytm-client oGWH7C0proI dQw4w9WgXcQ");
        println!("  ytm-client --cookies ./cookies.txt");
        return ExitCode::SUCCESS;
    }

    let cookies_path = ytm::resolve_cookie_path(startup.cookies_path.as_deref());

    let mut initial_tracks = Vec::with_capacity(startup.video_ids.len());
    for id in &startup.video_ids {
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
    if startup.video_ids.is_empty() {
        println!("Started in idle mode. Use 'search <query>', 'playlists', or 'add <video_id>'.");
    }
    print_prompt();

    let mut ytm_client: Option<YtmClient> = None;
    let mut last_search: Vec<Track> = Vec::new();
    let mut last_playlists: Vec<PlaylistSummary> = Vec::new();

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
                                    println!("Seeked to {}.", format_time(Some(secs as u64)));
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
                        match ensure_ytm_client(&mut ytm_client, &cookies_path).await {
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
                        match ensure_ytm_client(&mut ytm_client, &cookies_path).await {
                            Ok(client) => match client.library_playlists().await {
                                Ok(playlists) => {
                                    last_playlists = playlists;
                                    print_playlists(&last_playlists);
                                }
                                Err(err) => eprintln!("Failed to load playlists: {err}"),
                            },
                            Err(err) => eprintln!("{err}"),
                        }
                    }
                    CliCommand::LoadPlaylist(arg) => {
                        let resolved = if let Ok(idx) = parse_one_based_index(&arg, "") {
                            if let Some(pl) = last_playlists.get(idx) {
                                Some((pl.id.clone(), pl.title.clone()))
                            } else {
                                eprintln!(
                                    "Invalid playlist index {arg}. Run 'playlists' first or pass a playlist ID."
                                );
                                None
                            }
                        } else {
                            Some((arg.clone(), arg))
                        };

                        if let Some((playlist_id, display_name)) = resolved {
                            match ensure_ytm_client(&mut ytm_client, &cookies_path).await {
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
    fn parses_startup_args() {
        let empty = parse_startup_args(&[]).unwrap();
        assert!(!empty.show_help);
        assert_eq!(empty.cookies_path, None);
        assert!(empty.video_ids.is_empty());

        let with_flags = parse_startup_args(&[
            "--cookies".to_string(),
            "my_cookies.txt".to_string(),
            "oGWH7C0proI".to_string(),
        ])
        .unwrap();
        assert_eq!(with_flags.cookies_path, Some(PathBuf::from("my_cookies.txt")));
        assert_eq!(with_flags.video_ids, vec!["oGWH7C0proI".to_string()]);

        let equals_flag = parse_startup_args(&["--cookies=browser.json".to_string()]).unwrap();
        assert_eq!(equals_flag.cookies_path, Some(PathBuf::from("browser.json")));
    }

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
            parse_command("playlist PLabc123"),
            CliCommand::LoadPlaylist("PLabc123".to_string())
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
    }

    #[test]
    fn formats_timestamps() {
        assert_eq!(format_time(None), "--:--");
        assert_eq!(format_time(Some(0)), "00:00");
        assert_eq!(format_time(Some(65)), "01:05");
        assert_eq!(format_time(Some(3661)), "1:01:01");
    }
}

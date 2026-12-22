use std::io::{self, BufRead, Write};
use std::process::ExitCode;

use tokio::sync::mpsc;

use ytm_client::player::{PlaybackState, Player, PlayerEvent};
use ytm_client::queue::{Queue, Track};

#[derive(Debug, PartialEq)]
enum SeekTarget {
    Relative(f64),
    Absolute(f64),
}

#[derive(Debug, PartialEq)]
enum CliCommand {
    Pause,
    Resume,
    Volume(u8),
    Next,
    Prev,
    Seek(SeekTarget),
    Add(String),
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

fn parse_command(line: &str) -> CliCommand {
    let mut parts = line.split_whitespace();
    let Some(cmd) = parts.next() else {
        return CliCommand::Empty;
    };

    match cmd.to_ascii_lowercase().as_str() {
        "pause" if parts.next().is_none() => CliCommand::Pause,
        "resume" if parts.next().is_none() => CliCommand::Resume,
        "next" if parts.next().is_none() => CliCommand::Next,
        "prev" | "previous" if parts.next().is_none() => CliCommand::Prev,
        "queue" if parts.next().is_none() => CliCommand::Queue,
        "status" if parts.next().is_none() => CliCommand::Status,
        "quit" | "exit" if parts.next().is_none() => CliCommand::Quit,
        "help" | "?" if parts.next().is_none() => CliCommand::Help,
        "volume" => {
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
            let Some(video_id) = parts.next() else {
                return CliCommand::Invalid("Usage: add <video_id>".to_string());
            };
            if parts.next().is_some() {
                return CliCommand::Invalid("Usage: add <video_id>".to_string());
            }
            CliCommand::Add(video_id.to_string())
        }
        _ => CliCommand::Invalid(format!(
            "Unknown command '{line}'. Type 'help' to see available commands."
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
        println!("  {marker} {}. {}", idx + 1, track.display_label());
    }
}

fn print_help() {
    println!(
        "Commands: pause | resume | volume <0-100> | next | prev | seek <+10|-10|mm:ss|secs> | add <video_id> | queue | status | quit"
    );
}

fn print_prompt() {
    print!("> ");
    let _ = io::stdout().flush();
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
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.is_empty() || matches!(args.first().map(String::as_str), Some("-h" | "--help")) {
        eprintln!("Usage: ytm-client <video_id> [video_id ...]");
        eprintln!("Example: ytm-client oGWH7C0proI dQw4w9WgXcQ");
        return if matches!(args.first().map(String::as_str), Some("-h" | "--help")) {
            ExitCode::SUCCESS
        } else {
            ExitCode::FAILURE
        };
    }

    let mut initial_tracks = Vec::with_capacity(args.len());
    for arg in &args {
        match Track::from_video_id(arg) {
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

    if let Err(err) = player.load_queue(initial_tracks).await {
        eprintln!("Error: {err}");
        player.shutdown().await;
        return ExitCode::FAILURE;
    }

    print_help();
    print_prompt();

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
                    CliCommand::Add(video_id) => {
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
                            "\rQueue finished. Use 'add <video_id>', 'prev', or 'quit'."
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
        assert_eq!(
            parse_command("add dQw4w9WgXcQ"),
            CliCommand::Add("dQw4w9WgXcQ".to_string())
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
    }

    #[test]
    fn formats_timestamps() {
        assert_eq!(format_time(None), "--:--");
        assert_eq!(format_time(Some(0)), "00:00");
        assert_eq!(format_time(Some(65)), "01:05");
        assert_eq!(format_time(Some(3661)), "1:01:01");
    }
}

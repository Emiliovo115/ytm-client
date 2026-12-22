use std::io::{self, BufRead, Write};
use std::process::ExitCode;

use tokio::sync::mpsc;

use ytm_client::player::{Player, PlayerEvent};
use ytm_client::ytdlp;

#[derive(Debug, PartialEq, Eq)]
enum CliCommand {
    Pause,
    Resume,
    Volume(u8),
    Quit,
    Help,
    Empty,
    Invalid(String),
}

fn parse_command(line: &str) -> CliCommand {
    let mut parts = line.split_whitespace();
    let Some(cmd) = parts.next() else {
        return CliCommand::Empty;
    };

    match cmd.to_ascii_lowercase().as_str() {
        "pause" if parts.next().is_none() => CliCommand::Pause,
        "resume" if parts.next().is_none() => CliCommand::Resume,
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
        _ => CliCommand::Invalid(format!(
            "Unknown command '{line}'. Available: pause, resume, volume <0-100>, quit"
        )),
    }
}

fn print_help() {
    println!("Commands: pause | resume | volume <0-100> | quit");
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
    if args.len() != 1 || matches!(args[0].as_str(), "-h" | "--help") {
        eprintln!("Usage: ytm-client <video_id>");
        eprintln!("Example: ytm-client dQw4w9WgXcQ");
        return if args.len() == 1 {
            ExitCode::SUCCESS
        } else {
            ExitCode::FAILURE
        };
    }

    let video_id = match ytdlp::validate_video_id(&args[0]) {
        Ok(id) => id.to_string(),
        Err(err) => {
            eprintln!("Error: {err}");
            return ExitCode::FAILURE;
        }
    };

    let mut player = match Player::start().await {
        Ok(player) => player,
        Err(err) => {
            eprintln!("Failed to initialize mpv player: {err}");
            return ExitCode::FAILURE;
        }
    };

    if let Err(err) = player.play_video(&video_id).await {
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
                    Some(PlayerEvent::LoadingTrack { video_id }) => {
                        println!("\rLoading '{video_id}' via mpv ytdl_hook...");
                        print_prompt();
                    }
                    Some(PlayerEvent::Status(msg)) => {
                        println!("\r{msg}");
                        print_prompt();
                    }
                    Some(PlayerEvent::Playing { video_id }) => {
                        println!("\rPlaying '{video_id}'.");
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
                    Some(PlayerEvent::PlaybackFinished) => {
                        println!("\rPlayback finished. Type 'quit' or press Ctrl+C to exit.");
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
        assert_eq!(parse_command("quit"), CliCommand::Quit);
        assert_eq!(parse_command(""), CliCommand::Empty);

        assert!(matches!(parse_command("volume 101"), CliCommand::Invalid(_)));
        assert!(matches!(parse_command("volume -5"), CliCommand::Invalid(_)));
        assert!(matches!(parse_command("volume"), CliCommand::Invalid(_)));
        assert!(matches!(parse_command("pause now"), CliCommand::Invalid(_)));
    }
}

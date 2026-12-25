mod cli;
mod gui;

use std::io::{self, Write};
use std::path::PathBuf;
use std::process::ExitCode;

use ytm_client::config;
use ytm_client::ytm;

#[derive(Debug, PartialEq, Eq)]
struct StartupArgs {
    show_help: bool,
    login: bool,
    cli_mode: bool,
    cookies_path: Option<PathBuf>,
    video_ids: Vec<String>,
}

fn parse_startup_args(args: &[String]) -> Result<StartupArgs, String> {
    let mut login = false;
    let mut cli_mode = false;
    let mut cookies_path = None;
    let mut video_ids = Vec::new();
    let mut iter = args.iter();

    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "-h" | "--help" => {
                return Ok(StartupArgs {
                    show_help: true,
                    login: false,
                    cli_mode: false,
                    cookies_path: None,
                    video_ids: Vec::new(),
                });
            }
            "--login" => login = true,
            "--cli" => cli_mode = true,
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
        login,
        cli_mode,
        cookies_path,
        video_ids,
    })
}

fn prompt_line(prompt: &str) -> Result<String, io::Error> {
    print!("{prompt}");
    io::stdout().flush()?;
    let mut buf = String::new();
    io::stdin().read_line(&mut buf)?;
    Ok(buf.trim().to_string())
}

fn run_oauth_login() -> ExitCode {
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

    rt.block_on(async {
        println!("=== YouTube Music OAuth Setup ===");
        println!("Requires a Google Cloud OAuth client of type 'TV and Limited Input devices' (YouTube Data API v3 enabled).");
        println!(
            "The token will be saved to '{}' and refreshed automatically.\n",
            config::oauth_token_save_path().display()
        );

        let client_id = match std::env::var("YTM_OAUTH_CLIENT_ID")
            .ok()
            .filter(|s| !s.trim().is_empty())
        {
            Some(v) => {
                println!("Using YTM_OAUTH_CLIENT_ID from environment.");
                v
            }
            None => match prompt_line("Google OAuth Client ID: ") {
                Ok(v) => v,
                Err(err) => {
                    eprintln!("Failed to read Client ID: {err}");
                    return ExitCode::FAILURE;
                }
            },
        };

        let client_secret = match std::env::var("YTM_OAUTH_CLIENT_SECRET")
            .ok()
            .filter(|s| !s.trim().is_empty())
        {
            Some(v) => {
                println!("Using YTM_OAUTH_CLIENT_SECRET from environment.");
                v
            }
            None => match prompt_line("Google OAuth Client Secret: ") {
                Ok(v) => v,
                Err(err) => {
                    eprintln!("Failed to read Client Secret: {err}");
                    return ExitCode::FAILURE;
                }
            },
        };

        let pending = match ytm::start_oauth_device_login(&client_id).await {
            Ok(p) => p,
            Err(err) => {
                eprintln!("Failed to start OAuth login: {err}");
                return ExitCode::FAILURE;
            }
        };

        println!("\n1. Open this URL in your browser and sign in with your YouTube Music account:");
        println!("   {}", pending.verification_url);
        println!("2. After approving access, press Enter here to finish...");

        if let Err(err) = prompt_line("") {
            eprintln!("Failed waiting for confirmation: {err}");
            return ExitCode::FAILURE;
        }

        let save_path = config::oauth_token_save_path();
        match ytm::finish_oauth_device_login(pending, &client_secret, &save_path).await {
            Ok(()) => {
                println!("OAuth login successful! Token saved to '{}'.", save_path.display());
                ExitCode::SUCCESS
            }
            Err(err) => {
                eprintln!("OAuth login failed: {err}");
                ExitCode::FAILURE
            }
        }
    })
}

fn main() -> ExitCode {
    let raw_args: Vec<String> = std::env::args().skip(1).collect();
    let startup = match parse_startup_args(&raw_args) {
        Ok(parsed) => parsed,
        Err(msg) => {
            eprintln!("Error: {msg}");
            eprintln!("Usage: ytm-client [--login | --cli] [--cookies <path>] [video_id ...]");
            return ExitCode::FAILURE;
        }
    };

    if startup.show_help {
        println!("Usage: ytm-client [--login | --cli] [--cookies <path>] [video_id ...]");
        println!("Examples:");
        println!("  ytm-client                              # Launch Slint desktop GUI");
        println!("  ytm-client --login                      # One-time OAuth setup (saved to %APPDATA%\\ytm-client\\)");
        println!("  ytm-client --cli                        # Launch interactive CLI mode");
        println!("  ytm-client --cli oGWH7C0proI            # Play video ID in CLI mode");
        println!("  ytm-client --cookies ./cookies.txt      # Override with explicit cookies file");
        return ExitCode::SUCCESS;
    }

    if startup.login {
        return run_oauth_login();
    }

    if startup.cli_mode {
        cli::run(startup.cookies_path, startup.video_ids)
    } else {
        gui::run(startup.cookies_path, startup.video_ids)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_startup_args() {
        let empty = parse_startup_args(&[]).unwrap();
        assert!(!empty.show_help);
        assert!(!empty.login);
        assert!(!empty.cli_mode);
        assert_eq!(empty.cookies_path, None);
        assert!(empty.video_ids.is_empty());

        let login = parse_startup_args(&["--login".to_string()]).unwrap();
        assert!(login.login);
        assert!(!login.cli_mode);

        let with_flags = parse_startup_args(&[
            "--cli".to_string(),
            "--cookies".to_string(),
            "my_cookies.txt".to_string(),
            "oGWH7C0proI".to_string(),
        ])
        .unwrap();
        assert!(with_flags.cli_mode);
        assert_eq!(with_flags.cookies_path, Some(PathBuf::from("my_cookies.txt")));
        assert_eq!(with_flags.video_ids, vec!["oGWH7C0proI".to_string()]);

        let equals_flag = parse_startup_args(&["--cookies=browser.json".to_string()]).unwrap();
        assert!(!equals_flag.cli_mode);
        assert_eq!(equals_flag.cookies_path, Some(PathBuf::from("browser.json")));
    }
}

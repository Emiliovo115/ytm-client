mod cli;
mod gui;

use std::path::PathBuf;
use std::process::ExitCode;

use ytm_client::ytm;

#[derive(Debug, PartialEq, Eq)]
struct StartupArgs {
    show_help: bool,
    cli_mode: bool,
    cookies_path: Option<PathBuf>,
    video_ids: Vec<String>,
}

fn parse_startup_args(args: &[String]) -> Result<StartupArgs, String> {
    let mut cli_mode = false;
    let mut cookies_path = None;
    let mut video_ids = Vec::new();
    let mut iter = args.iter();

    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "-h" | "--help" => {
                return Ok(StartupArgs {
                    show_help: true,
                    cli_mode: false,
                    cookies_path: None,
                    video_ids: Vec::new(),
                });
            }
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
        cli_mode,
        cookies_path,
        video_ids,
    })
}

fn main() -> ExitCode {
    let raw_args: Vec<String> = std::env::args().skip(1).collect();
    let startup = match parse_startup_args(&raw_args) {
        Ok(parsed) => parsed,
        Err(msg) => {
            eprintln!("Error: {msg}");
            eprintln!("Usage: ytm-client [--cli] [--cookies <path>] [video_id ...]");
            return ExitCode::FAILURE;
        }
    };

    if startup.show_help {
        println!("Usage: ytm-client [--cli] [--cookies <path>] [video_id ...]");
        println!("Examples:");
        println!("  ytm-client                              # Launch Slint desktop GUI");
        println!("  ytm-client --cli                        # Launch interactive CLI mode");
        println!("  ytm-client --cli oGWH7C0proI            # Play video ID in CLI mode");
        println!("  ytm-client --cookies ./cookies.txt      # Use custom cookies file");
        return ExitCode::SUCCESS;
    }

    let cookies_path = ytm::resolve_cookie_path(startup.cookies_path.as_deref());

    if startup.cli_mode {
        cli::run(cookies_path, startup.video_ids)
    } else {
        gui::run(cookies_path, startup.video_ids)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_startup_args() {
        let empty = parse_startup_args(&[]).unwrap();
        assert!(!empty.show_help);
        assert!(!empty.cli_mode);
        assert_eq!(empty.cookies_path, None);
        assert!(empty.video_ids.is_empty());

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

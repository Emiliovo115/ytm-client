use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::error::ClientError;

pub const APP_DIR_NAME: &str = "ytm-client";
pub const OAUTH_TOKEN_FILE: &str = "oauth.json";
pub const DEFAULT_COOKIES_FILE: &str = "cookies.txt";
pub const ALT_BROWSER_JSON_FILE: &str = "browser.json";
pub const SAVED_PLAYLISTS_FILE: &str = "saved_playlists.json";
pub const COOKIES_PATH_ENV: &str = "YTM_COOKIES_PATH";

/// Resolved authentication source for [`crate::ytm::YtmClient`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AuthSource {
    OAuthFile(PathBuf),
    BrowserCookieFile(PathBuf),
    Unauthenticated,
}

/// Locally bookmarked public/unlisted YouTube Music playlist stored in `%APPDATA%\ytm-client\`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedPlaylist {
    pub id: String,
    pub title: String,
    pub track_count: Option<String>,
}

/// Returns the per-user configuration directory (`%APPDATA%\ytm-client` on Windows).
pub fn config_dir() -> PathBuf {
    #[cfg(windows)]
    {
        if let Some(app_data) = std::env::var_os("APPDATA")
            && !app_data.is_empty()
        {
            return PathBuf::from(app_data).join(APP_DIR_NAME);
        }
    }

    #[cfg(not(windows))]
    {
        if let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME")
            && !xdg.is_empty()
        {
            return PathBuf::from(xdg).join(APP_DIR_NAME);
        }
        if let Some(home) = std::env::var_os("HOME")
            && !home.is_empty()
        {
            return PathBuf::from(home).join(".config").join(APP_DIR_NAME);
        }
    }

    PathBuf::from(".")
}

/// Default save location for the auto-refreshed OAuth token (`%APPDATA%\ytm-client\oauth.json`).
pub fn oauth_token_save_path() -> PathBuf {
    config_dir().join(OAUTH_TOKEN_FILE)
}

/// Default save location for locally pinned public/unlisted playlists.
pub fn saved_playlists_path() -> PathBuf {
    config_dir().join(SAVED_PLAYLISTS_FILE)
}

/// Resolves authentication credentials using precedence:
/// 1. Explicit `--cookies <path>` CLI flag
/// 2. `YTM_COOKIES_PATH` environment variable
/// 3. `%APPDATA%\ytm-client\oauth.json` (fallback: `./oauth.json`)
/// 4. `%APPDATA%\ytm-client\cookies.txt` or `browser.json` (fallback: `./cookies.txt`, `./browser.json`)
/// 5. Unauthenticated (`NoAuthToken`) fallback
pub fn resolve_auth_source(explicit_cookies: Option<&Path>) -> AuthSource {
    let env_cookies = std::env::var(COOKIES_PATH_ENV)
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .map(PathBuf::from);

    resolve_auth_source_in(
        explicit_cookies,
        env_cookies.as_deref(),
        &config_dir(),
        Path::new("."),
    )
}

fn resolve_auth_source_in(
    explicit_cookies: Option<&Path>,
    env_cookies: Option<&Path>,
    app_dir: &Path,
    cwd: &Path,
) -> AuthSource {
    if let Some(path) = explicit_cookies {
        return AuthSource::BrowserCookieFile(path.to_path_buf());
    }
    if let Some(path) = env_cookies {
        return AuthSource::BrowserCookieFile(path.to_path_buf());
    }

    for dir in [app_dir, cwd] {
        let oauth = dir.join(OAUTH_TOKEN_FILE);
        if oauth.is_file() {
            return AuthSource::OAuthFile(oauth);
        }
    }

    for dir in [app_dir, cwd] {
        let cookies = dir.join(DEFAULT_COOKIES_FILE);
        if cookies.is_file() {
            return AuthSource::BrowserCookieFile(cookies);
        }
        let browser_json = dir.join(ALT_BROWSER_JSON_FILE);
        if browser_json.is_file() {
            return AuthSource::BrowserCookieFile(browser_json);
        }
    }

    AuthSource::Unauthenticated
}

/// Loads locally saved playlists from `path`, returning an empty list if the file does not exist yet.
pub fn load_saved_playlists(path: &Path) -> Result<Vec<SavedPlaylist>, ClientError> {
    match std::fs::read_to_string(path) {
        Ok(raw) => {
            if raw.trim().is_empty() {
                return Ok(Vec::new());
            }
            serde_json::from_str(&raw).map_err(|err| {
                ClientError::Config(format!(
                    "failed to parse saved playlists '{}': {err}",
                    path.display()
                ))
            })
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(err) => Err(ClientError::Config(format!(
            "failed to read saved playlists '{}': {err}",
            path.display()
        ))),
    }
}

/// Writes locally saved playlists to `path`, creating parent directories if needed.
pub fn save_saved_playlists(path: &Path, playlists: &[SavedPlaylist]) -> Result<(), ClientError> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent).map_err(|err| {
            ClientError::Config(format!(
                "failed to create config directory '{}': {err}",
                parent.display()
            ))
        })?;
    }

    let serialized = serde_json::to_string_pretty(playlists)
        .map_err(|err| ClientError::Config(format!("failed to serialize saved playlists: {err}")))?;
    std::fs::write(path, serialized).map_err(|err| {
        ClientError::Config(format!(
            "failed to write saved playlists '{}': {err}",
            path.display()
        ))
    })
}

/// Inserts or updates a saved playlist by normalized `id`, persists to `path`, and returns the updated list.
pub fn upsert_saved_playlist(
    path: &Path,
    entry: SavedPlaylist,
) -> Result<Vec<SavedPlaylist>, ClientError> {
    let mut list = load_saved_playlists(path)?;
    if let Some(existing) = list.iter_mut().find(|p| p.id == entry.id) {
        existing.title = entry.title;
        existing.track_count = entry.track_count;
    } else {
        list.push(entry);
    }
    save_saved_playlists(path, &list)?;
    Ok(list)
}

/// Removes a saved playlist by `id`, persists to `path`, and returns `(updated_list, was_removed)`.
pub fn remove_saved_playlist(
    path: &Path,
    id: &str,
) -> Result<(Vec<SavedPlaylist>, bool), ClientError> {
    let mut list = load_saved_playlists(path)?;
    let before = list.len();
    list.retain(|p| p.id != id);
    let removed = list.len() != before;
    if removed {
        save_saved_playlists(path, &list)?;
    }
    Ok((list, removed))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn unique_temp_dir(name: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("ytm_client_test_{name}_{nanos}"));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn resolves_auth_precedence_correctly() {
        let app_dir = unique_temp_dir("app");
        let cwd = unique_temp_dir("cwd");

        // Nothing exists -> Unauthenticated
        assert_eq!(
            resolve_auth_source_in(None, None, &app_dir, &cwd),
            AuthSource::Unauthenticated
        );

        // CWD cookies.txt picked up when no oauth exists
        let cwd_cookies = cwd.join("cookies.txt");
        std::fs::write(&cwd_cookies, "SAPISID=abc;").unwrap();
        assert_eq!(
            resolve_auth_source_in(None, None, &app_dir, &cwd),
            AuthSource::BrowserCookieFile(cwd_cookies.clone())
        );

        // AppData cookies.txt beats CWD cookies.txt
        let app_cookies = app_dir.join("cookies.txt");
        std::fs::write(&app_cookies, "SAPISID=def;").unwrap();
        assert_eq!(
            resolve_auth_source_in(None, None, &app_dir, &cwd),
            AuthSource::BrowserCookieFile(app_cookies)
        );

        // AppData oauth.json beats cookies.txt
        let app_oauth = app_dir.join("oauth.json");
        std::fs::write(&app_oauth, "{}").unwrap();
        assert_eq!(
            resolve_auth_source_in(None, None, &app_dir, &cwd),
            AuthSource::OAuthFile(app_oauth)
        );

        // Explicit --cookies flag beats oauth.json
        let custom = cwd.join("custom.txt");
        assert_eq!(
            resolve_auth_source_in(Some(&custom), None, &app_dir, &cwd),
            AuthSource::BrowserCookieFile(custom)
        );

        let _ = std::fs::remove_dir_all(&app_dir);
        let _ = std::fs::remove_dir_all(&cwd);
    }

    #[test]
    fn saved_playlists_roundtrip_upsert_and_remove() {
        let dir = unique_temp_dir("saved");
        let file = dir.join("saved_playlists.json");

        assert!(load_saved_playlists(&file).unwrap().is_empty());

        let list = upsert_saved_playlist(
            &file,
            SavedPlaylist {
                id: "VLPL123".to_string(),
                title: "Chill Mix".to_string(),
                track_count: Some("12 songs".to_string()),
            },
        )
        .unwrap();
        assert_eq!(list.len(), 1);

        // Upsert same ID updates title instead of duplicating
        let list = upsert_saved_playlist(
            &file,
            SavedPlaylist {
                id: "VLPL123".to_string(),
                title: "Chill Mix Updated".to_string(),
                track_count: Some("15 songs".to_string()),
            },
        )
        .unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].title, "Chill Mix Updated");

        let (list, removed) = remove_saved_playlist(&file, "VLPL123").unwrap();
        assert!(removed);
        assert!(list.is_empty());

        let (_, removed_again) = remove_saved_playlist(&file, "VLPL123").unwrap();
        assert!(!removed_again);

        let _ = std::fs::remove_dir_all(&dir);
    }
}

use std::path::{Path, PathBuf};

use ytmapi_rs::YtMusic;
use ytmapi_rs::auth::BrowserToken;
use ytmapi_rs::common::{PlaylistID, YoutubeID};
use ytmapi_rs::error::ErrorKind;
use ytmapi_rs::parse::{LibraryPlaylist, PlaylistItem, SearchResultSong};

use crate::error::{ClientError, HttpErrorCode, detect_http_error};
use crate::queue::Track;
use crate::ytdlp;

pub const DEFAULT_COOKIES_FILE: &str = "cookies.txt";
pub const ALT_BROWSER_JSON_FILE: &str = "browser.json";
pub const COOKIES_PATH_ENV: &str = "YTM_COOKIES_PATH";

/// Lightweight summary of a YouTube Music library playlist.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlaylistSummary {
    pub id: String,
    pub title: String,
    pub track_count: Option<String>,
    pub author: Option<String>,
}

/// Resolves the cookie file path using precedence:
/// 1. Explicit CLI `--cookies` path
/// 2. `YTM_COOKIES_PATH` environment variable
/// 3. `./cookies.txt` (or `./browser.json` if `cookies.txt` is absent and `browser.json` exists)
pub fn resolve_cookie_path(explicit_path: Option<&Path>) -> PathBuf {
    if let Some(path) = explicit_path {
        return path.to_path_buf();
    }
    if let Ok(env_path) = std::env::var(COOKIES_PATH_ENV) {
        let trimmed = env_path.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed);
        }
    }

    let default = PathBuf::from(DEFAULT_COOKIES_FILE);
    if default.exists() {
        return default;
    }

    let alt = PathBuf::from(ALT_BROWSER_JSON_FILE);
    if alt.exists() {
        return alt;
    }

    default
}

/// Authenticated YouTube Music client backed by `ytmapi-rs` (`BrowserToken`).
///
/// Reuses a single internal HTTP client/connection pool to keep memory usage low.
pub struct YtmClient {
    inner: YtMusic<BrowserToken>,
}

impl YtmClient {
    /// Reads browser cookies from `path` (supports raw `Cookie` header text or a JSON
    /// file containing a `"cookie"` field) and authenticates with YouTube Music.
    ///
    /// Cookie contents are never logged or embedded in error messages.
    pub async fn from_cookie_file(path: impl AsRef<Path>) -> Result<Self, ClientError> {
        let path = path.as_ref();
        let raw = tokio::fs::read_to_string(path).await.map_err(|err| {
            if err.kind() == std::io::ErrorKind::NotFound {
                ClientError::YtmCookieFileMissing(path.display().to_string())
            } else {
                ClientError::YtmApiError(format!(
                    "failed to read cookies file '{}': {err}",
                    path.display()
                ))
            }
        })?;

        let cookie_header = normalize_cookie_content(&raw)?;
        let inner = YtMusic::from_cookie(cookie_header)
            .await
            .map_err(map_ytm_error)?;

        Ok(Self { inner })
    }

    /// Searches YouTube Music songs and maps playable results into [`Track`]s.
    pub async fn search_songs(
        &self,
        query: &str,
        limit: usize,
    ) -> Result<Vec<Track>, ClientError> {
        let trimmed = query.trim();
        if trimmed.is_empty() {
            return Ok(Vec::new());
        }

        let results = self
            .inner
            .search_songs(trimmed)
            .await
            .map_err(map_ytm_error)?;

        Ok(results
            .into_iter()
            .filter_map(map_search_song)
            .take(limit)
            .collect())
    }

    /// Fetches playlists from the authenticated account's YouTube Music library.
    pub async fn library_playlists(&self) -> Result<Vec<PlaylistSummary>, ClientError> {
        let playlists = self
            .inner
            .get_library_playlists()
            .await
            .map_err(map_ytm_error)?;

        Ok(playlists.into_iter().map(map_library_playlist).collect())
    }

    /// Fetches playable tracks from a playlist (accepting either a browse ID starting with `VL`
    /// or a standard playlist ID like `PL...` / `LM`).
    pub async fn playlist_tracks(&self, playlist_id: &str) -> Result<Vec<Track>, ClientError> {
        let browse_id = normalize_playlist_browse_id(playlist_id)?;
        let pid = PlaylistID::from_raw(browse_id);
        let items = self
            .inner
            .get_playlist_tracks(&pid)
            .await
            .map_err(map_ytm_error)?;

        Ok(items.into_iter().filter_map(map_playlist_item).collect())
    }
}

/// Normalizes a raw `cookies.txt` or `browser.json` file into a clean `Cookie` header string
/// suitable for `ytmapi_rs::YtMusic::from_cookie`.
fn normalize_cookie_content(raw: &str) -> Result<String, ClientError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(ClientError::YtmAuthError(
            "Cookies file is empty. Paste your Cookie header from music.youtube.com.".to_string(),
        ));
    }

    // Support `browser.json` files (e.g. `{"cookie": "..."}` or `{"Cookie": "..."}`).
    let extracted = if trimmed.starts_with('{') {
        let parsed: serde_json::Value = serde_json::from_str(trimmed).map_err(|_| {
            ClientError::YtmAuthError(
                "Cookies file starts with '{' but is not valid JSON.".to_string(),
            )
        })?;
        let obj = parsed.as_object().ok_or_else(|| {
            ClientError::YtmAuthError("Expected a JSON object in browser cookies file.".to_string())
        })?;
        obj.iter()
            .find(|(k, _)| k.eq_ignore_ascii_case("cookie"))
            .and_then(|(_, v)| v.as_str())
            .ok_or_else(|| {
                ClientError::YtmAuthError(
                    "JSON cookies file does not contain a string 'cookie' field.".to_string(),
                )
            })?
            .to_string()
    } else {
        trimmed.to_string()
    };

    // Strip an accidental leading `Cookie:` prefix and collapse line breaks.
    let without_prefix = if extracted.len() >= 7 && extracted[..7].eq_ignore_ascii_case("cookie:") {
        extracted[7..].trim()
    } else {
        extracted.trim()
    };

    let mut collapsed: String = without_prefix
        .chars()
        .filter(|&c| c != '\r' && c != '\n')
        .collect();
    let trimmed_len = collapsed.trim_end().len();
    collapsed.truncate(trimmed_len);

    if collapsed.is_empty() {
        return Err(ClientError::YtmAuthError(
            "Cookies header is empty after parsing.".to_string(),
        ));
    }

    // `ytmapi-rs` splits `SAPISID=` up to `;`, so ensure a trailing semicolon exists.
    if !collapsed.ends_with(';') {
        collapsed.push(';');
    }

    if !collapsed.contains("SAPISID=") {
        return Err(ClientError::YtmAuthError(
            "Cookies are missing 'SAPISID'. Make sure you copied the Cookie header from a signed-in music.youtube.com request.".to_string(),
        ));
    }

    Ok(collapsed)
}

fn normalize_playlist_browse_id(playlist_id: &str) -> Result<String, ClientError> {
    let trimmed = playlist_id.trim();
    if trimmed.is_empty() || trimmed.chars().any(char::is_whitespace) {
        return Err(ClientError::YtmApiError(format!(
            "invalid playlist ID '{playlist_id}'"
        )));
    }
    if trimmed.starts_with("VL") {
        Ok(trimmed.to_string())
    } else {
        Ok(format!("VL{trimmed}"))
    }
}

/// Parses `"mm:ss"` or `"hh:mm:ss"` duration strings returned by YouTube Music into seconds.
pub fn parse_duration_str(raw: &str) -> Option<u64> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }

    let parts: Vec<&str> = trimmed.split(':').collect();
    match parts.as_slice() {
        [mm, ss] => {
            let m = mm.parse::<u64>().ok()?;
            let s = ss.parse::<u64>().ok()?;
            if s >= 60 {
                return None;
            }
            Some(m.saturating_mul(60).saturating_add(s))
        }
        [hh, mm, ss] => {
            let h = hh.parse::<u64>().ok()?;
            let m = mm.parse::<u64>().ok()?;
            let s = ss.parse::<u64>().ok()?;
            if m >= 60 || s >= 60 {
                return None;
            }
            Some(
                h.saturating_mul(3600)
                    .saturating_add(m.saturating_mul(60))
                    .saturating_add(s),
            )
        }
        _ => None,
    }
}

fn non_empty(s: String) -> Option<String> {
    let trimmed = s.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

fn map_search_song(song: SearchResultSong) -> Option<Track> {
    let video_id = ytdlp::validate_video_id(song.video_id.get_raw())
        .ok()?
        .to_string();
    Some(Track {
        video_id,
        title: non_empty(song.title),
        artist: non_empty(song.artist),
        duration_secs: parse_duration_str(&song.duration),
    })
}

fn map_library_playlist(playlist: LibraryPlaylist) -> PlaylistSummary {
    PlaylistSummary {
        id: playlist.playlist_id.get_raw().to_string(),
        title: playlist.title.trim().to_string(),
        track_count: non_empty(playlist.tracks),
        author: non_empty(playlist.author),
    }
}

fn map_playlist_item(item: PlaylistItem) -> Option<Track> {
    match item {
        PlaylistItem::Song(song) => {
            if !song.is_available {
                return None;
            }
            let video_id = ytdlp::validate_video_id(song.video_id.get_raw())
                .ok()?
                .to_string();
            let artists: Vec<&str> = song
                .artists
                .iter()
                .map(|a| a.name.trim())
                .filter(|n| !n.is_empty())
                .collect();
            let artist = if artists.is_empty() {
                None
            } else {
                Some(artists.join(", "))
            };
            Some(Track {
                video_id,
                title: non_empty(song.title),
                artist,
                duration_secs: parse_duration_str(&song.duration),
            })
        }
        PlaylistItem::Video(video) => {
            if !video.is_available {
                return None;
            }
            let video_id = ytdlp::validate_video_id(video.video_id.get_raw())
                .ok()?
                .to_string();
            Some(Track {
                video_id,
                title: non_empty(video.title),
                artist: non_empty(video.channel_name),
                duration_secs: parse_duration_str(&video.duration),
            })
        }
        PlaylistItem::UploadSong(upload) => {
            let video_id = ytdlp::validate_video_id(upload.video_id.get_raw())
                .ok()?
                .to_string();
            let artists: Vec<&str> = upload
                .artists
                .iter()
                .map(|a| a.name.trim())
                .filter(|n| !n.is_empty())
                .collect();
            let artist = if artists.is_empty() {
                None
            } else {
                Some(artists.join(", "))
            };
            Some(Track {
                video_id,
                title: non_empty(upload.title),
                artist,
                duration_secs: parse_duration_str(&upload.duration),
            })
        }
        PlaylistItem::Episode(_) => None,
    }
}

fn map_ytm_error(err: ytmapi_rs::Error) -> ClientError {
    match err.into_kind() {
        ErrorKind::Io(io_err) if io_err.kind() == std::io::ErrorKind::NotFound => {
            ClientError::YtmCookieFileMissing(DEFAULT_COOKIES_FILE.to_string())
        }
        ErrorKind::Header => ClientError::YtmAuthError(
            "Invalid or incomplete browser cookies. Re-export your Cookie header from music.youtube.com.".to_string(),
        ),
        ErrorKind::OtherErrorCodeInResponse { code: 429, .. } => ClientError::YtmRateLimited,
        ErrorKind::OtherErrorCodeInResponse {
            code: 401 | 403,
            message,
        } => ClientError::YtmAuthError(format!(
            "YouTube Music rejected authentication (HTTP error: {message}). Your cookies may be expired—please refresh cookies.txt."
        )),
        ErrorKind::OtherErrorCodeInResponse { code, message } => {
            ClientError::YtmApiError(format!("HTTP {code}: {message}"))
        }
        ErrorKind::Web { message } => {
            if let Some(HttpErrorCode::TooManyRequests429) = detect_http_error(&message) {
                ClientError::YtmRateLimited
            } else {
                ClientError::YtmApiError(format!("network request failed: {message}"))
            }
        }
        ErrorKind::InvalidUserAgent(_) => ClientError::YtmApiError(
            "YouTube Music rejected the client User-Agent.".to_string(),
        ),
        ErrorKind::ApiStatusFailed => {
            ClientError::YtmApiError("YouTube Music API returned STATUS_FAILED.".to_string())
        }
        ErrorKind::InvalidResponse { .. } | ErrorKind::UnableToParseYtCfg { .. } => {
            ClientError::YtmAuthError(
                "Unexpected response from YouTube Music. Your browser cookies may be invalid or expired.".to_string(),
            )
        }
        ErrorKind::Io(io_err) => ClientError::YtmApiError(format!("I/O error: {io_err}")),
        other => ClientError::YtmApiError(other.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_duration_strings() {
        assert_eq!(parse_duration_str("3:45"), Some(225));
        assert_eq!(parse_duration_str("03:05"), Some(185));
        assert_eq!(parse_duration_str("1:02:03"), Some(3723));
        assert_eq!(parse_duration_str("0:00"), Some(0));
        assert_eq!(parse_duration_str(""), None);
        assert_eq!(parse_duration_str("LIVE"), None);
        assert_eq!(parse_duration_str("3:60"), None);
    }

    #[test]
    fn normalizes_raw_and_json_cookies() {
        let raw = "Cookie: HSID=abc; SAPISID=123/xyz\n";
        assert_eq!(
            normalize_cookie_content(raw).unwrap(),
            "HSID=abc; SAPISID=123/xyz;"
        );

        let json = r#"{"Cookie": "SID=1; SAPISID=abc/def;"}"#;
        assert_eq!(
            normalize_cookie_content(json).unwrap(),
            "SID=1; SAPISID=abc/def;"
        );
    }

    #[test]
    fn rejects_empty_or_incomplete_cookies_without_leaking_secrets() {
        assert!(matches!(
            normalize_cookie_content("   "),
            Err(ClientError::YtmAuthError(_))
        ));

        let err = normalize_cookie_content("SECRET_TOKEN=super_secret_value;").unwrap_err();
        let msg = err.to_string();
        assert!(matches!(err, ClientError::YtmAuthError(_)));
        assert!(!msg.contains("super_secret_value"));
    }

    #[test]
    fn normalizes_playlist_browse_ids() {
        assert_eq!(
            normalize_playlist_browse_id("PL12345").unwrap(),
            "VLPL12345"
        );
        assert_eq!(
            normalize_playlist_browse_id("VLPL12345").unwrap(),
            "VLPL12345"
        );
        assert_eq!(normalize_playlist_browse_id("LM").unwrap(), "VLLM");
        assert!(normalize_playlist_browse_id("  ").is_err());
    }

    #[tokio::test]
    async fn missing_cookie_file_returns_clear_error() {
        let err = YtmClient::from_cookie_file("nonexistent_cookies_file_12345.txt")
            .await
            .err()
            .expect("should fail when cookie file is missing");
        assert!(matches!(err, ClientError::YtmCookieFileMissing(_)));
    }
}

use std::path::{Path, PathBuf};

use ytmapi_rs::YtMusic;
use ytmapi_rs::auth::noauth::NoAuthToken;
use ytmapi_rs::auth::oauth::OAuthDeviceCode;
use ytmapi_rs::auth::{BrowserToken, OAuthToken};
use ytmapi_rs::common::{PlaylistID, YoutubeID};
use ytmapi_rs::error::ErrorKind;
use ytmapi_rs::parse::{GetPlaylistDetails, LibraryPlaylist, PlaylistItem, SearchResultSong};

use crate::config::{AuthSource, DEFAULT_COOKIES_FILE, SavedPlaylist};
use crate::error::{ClientError, HttpErrorCode, detect_http_error};
use crate::queue::Track;
use crate::ytdlp;

/// Lightweight summary of a YouTube Music playlist (either synced from an account or saved locally).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlaylistSummary {
    pub id: String,
    pub title: String,
    pub track_count: Option<String>,
    pub author: Option<String>,
    pub is_saved: bool,
}

/// Active device-code authorization session started by [`start_oauth_device_login`].
pub struct PendingOAuthLogin {
    client: ytmapi_rs::Client,
    device_code: OAuthDeviceCode,
    client_id: String,
    pub verification_url: String,
}

enum AuthBackend {
    OAuth {
        yt: YtMusic<OAuthToken>,
        token_path: PathBuf,
    },
    Browser(YtMusic<BrowserToken>),
    Unauthenticated(YtMusic<NoAuthToken>),
}

/// YouTube Music client backed by `ytmapi-rs`.
///
/// Supports OAuth (with transparent auto-refresh and persistence), browser cookies,
/// and unauthenticated access (for song search and public/unlisted playlists).
pub struct YtmClient {
    backend: AuthBackend,
}

impl YtmClient {
    /// Connects using the resolved [`AuthSource`].
    pub async fn connect(source: &AuthSource) -> Result<Self, ClientError> {
        match source {
            AuthSource::OAuthFile(path) => Self::from_oauth_file(path).await,
            AuthSource::BrowserCookieFile(path) => Self::from_cookie_file(path).await,
            AuthSource::Unauthenticated => Self::new_unauthenticated().await,
        }
    }

    /// Loads an existing OAuth token JSON file (`%APPDATA%\ytm-client\oauth.json`).
    ///
    /// Token contents are never logged or embedded in error messages.
    pub async fn from_oauth_file(path: impl AsRef<Path>) -> Result<Self, ClientError> {
        let path = path.as_ref();
        let raw = tokio::fs::read_to_string(path).await.map_err(|err| {
            ClientError::YtmAuthError(format!(
                "failed to read OAuth token file '{}': {err}",
                path.display()
            ))
        })?;

        let token: OAuthToken = serde_json::from_str(&raw).map_err(|_| {
            ClientError::YtmAuthError(format!(
                "OAuth token file '{}' is invalid or corrupted. Run 'ytm-client --login' to re-authorize.",
                path.display()
            ))
        })?;

        let yt = YtMusic::from_auth_token(token);
        Ok(Self {
            backend: AuthBackend::OAuth {
                yt,
                token_path: path.to_path_buf(),
            },
        })
    }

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

        Ok(Self {
            backend: AuthBackend::Browser(inner),
        })
    }

    /// Initializes an unauthenticated client (`NoAuthToken`) capable of song search
    /// and loading public/unlisted playlists without cookies or OAuth.
    pub async fn new_unauthenticated() -> Result<Self, ClientError> {
        let inner = YtMusic::new_unauthenticated()
            .await
            .map_err(map_ytm_error)?;
        Ok(Self {
            backend: AuthBackend::Unauthenticated(inner),
        })
    }

    /// Human-readable label describing the active authentication backend.
    pub fn auth_mode_label(&self) -> &'static str {
        match self.backend {
            AuthBackend::OAuth { .. } => "OAuth (auto-refresh)",
            AuthBackend::Browser(_) => "Browser cookies",
            AuthBackend::Unauthenticated(_) => "Unauthenticated",
        }
    }

    /// Returns `true` when authenticated with OAuth or browser cookies (library playlists available).
    pub fn is_authenticated(&self) -> bool {
        !matches!(self.backend, AuthBackend::Unauthenticated(_))
    }

    /// Searches YouTube Music songs and maps playable results into [`Track`]s.
    /// Works across OAuth, browser cookies, and unauthenticated modes.
    pub async fn search_songs(
        &mut self,
        query: &str,
        limit: usize,
    ) -> Result<Vec<Track>, ClientError> {
        let trimmed = query.trim();
        if trimmed.is_empty() {
            return Ok(Vec::new());
        }

        let results = match &mut self.backend {
            AuthBackend::OAuth { yt, token_path } => match yt.search_songs(trimmed).await {
                Ok(res) => res,
                Err(err) if is_oauth_expired(&err) => {
                    refresh_oauth_and_save(yt, token_path).await?;
                    yt.search_songs(trimmed).await.map_err(map_ytm_error)?
                }
                Err(err) => return Err(map_ytm_error(err)),
            },
            AuthBackend::Browser(yt) => yt.search_songs(trimmed).await.map_err(map_ytm_error)?,
            AuthBackend::Unauthenticated(yt) => {
                yt.search_songs(trimmed).await.map_err(map_ytm_error)?
            }
        };

        Ok(results
            .into_iter()
            .filter_map(map_search_song)
            .take(limit)
            .collect())
    }

    /// Fetches playlists from the authenticated account's YouTube Music library.
    /// Returns an empty list when running unauthenticated.
    pub async fn library_playlists(&mut self) -> Result<Vec<PlaylistSummary>, ClientError> {
        let playlists = match &mut self.backend {
            AuthBackend::OAuth { yt, token_path } => match yt.get_library_playlists().await {
                Ok(res) => res,
                Err(err) if is_oauth_expired(&err) => {
                    refresh_oauth_and_save(yt, token_path).await?;
                    yt.get_library_playlists().await.map_err(map_ytm_error)?
                }
                Err(err) => return Err(map_ytm_error(err)),
            },
            AuthBackend::Browser(yt) => yt.get_library_playlists().await.map_err(map_ytm_error)?,
            AuthBackend::Unauthenticated(_) => return Ok(Vec::new()),
        };

        Ok(playlists.into_iter().map(map_library_playlist).collect())
    }

    /// Fetches metadata (title & track count) for any accessible playlist URL or ID.
    /// Works across OAuth, browser cookies, and unauthenticated modes (for public/unlisted playlists).
    pub async fn playlist_summary(
        &mut self,
        playlist_input: &str,
    ) -> Result<PlaylistSummary, ClientError> {
        let browse_id = parse_playlist_id(playlist_input)?;
        let pid = PlaylistID::from_raw(browse_id.as_str());

        let details: GetPlaylistDetails = match &mut self.backend {
            AuthBackend::OAuth { yt, token_path } => match yt.get_playlist_details(&pid).await {
                Ok(res) => res,
                Err(err) if is_oauth_expired(&err) => {
                    refresh_oauth_and_save(yt, token_path).await?;
                    yt.get_playlist_details(&pid)
                        .await
                        .map_err(map_ytm_error)?
                }
                Err(err) => return Err(map_ytm_error(err)),
            },
            AuthBackend::Browser(yt) => yt
                .get_playlist_details(&pid)
                .await
                .map_err(map_ytm_error)?,
            AuthBackend::Unauthenticated(yt) => yt
                .get_playlist_details(&pid)
                .await
                .map_err(map_ytm_error)?,
        };

        let title = non_empty(details.title).unwrap_or_else(|| browse_id.clone());
        Ok(PlaylistSummary {
            id: browse_id,
            title,
            track_count: non_empty(details.track_count_text),
            author: non_empty(details.author),
            is_saved: true,
        })
    }

    /// Fetches playable tracks from a playlist URL or ID (`PL...`, `VLPL...`, `LM`, or full URL).
    /// Works across OAuth, browser cookies, and unauthenticated modes (for public/unlisted playlists).
    pub async fn playlist_tracks(&mut self, playlist_input: &str) -> Result<Vec<Track>, ClientError> {
        let browse_id = parse_playlist_id(playlist_input)?;
        let pid = PlaylistID::from_raw(browse_id);

        let items = match &mut self.backend {
            AuthBackend::OAuth { yt, token_path } => match yt.get_playlist_tracks(&pid).await {
                Ok(res) => res,
                Err(err) if is_oauth_expired(&err) => {
                    refresh_oauth_and_save(yt, token_path).await?;
                    yt.get_playlist_tracks(&pid).await.map_err(map_ytm_error)?
                }
                Err(err) => return Err(map_ytm_error(err)),
            },
            AuthBackend::Browser(yt) => yt.get_playlist_tracks(&pid).await.map_err(map_ytm_error)?,
            AuthBackend::Unauthenticated(yt) => {
                yt.get_playlist_tracks(&pid).await.map_err(map_ytm_error)?
            }
        };

        Ok(items.into_iter().filter_map(map_playlist_item).collect())
    }
}

/// Starts a Google TV/Device OAuth login flow and returns a verification URL for the user to open.
pub async fn start_oauth_device_login(client_id: &str) -> Result<PendingOAuthLogin, ClientError> {
    let client_id = client_id.trim();
    if client_id.is_empty() {
        return Err(ClientError::YtmAuthError(
            "OAuth Client ID cannot be empty.".to_string(),
        ));
    }

    let client = ytmapi_rs::Client::new().map_err(map_ytm_error)?;
    let (device_code, verification_url) = ytmapi_rs::generate_oauth_code_and_url(&client, client_id)
        .await
        .map_err(map_ytm_error)?;

    Ok(PendingOAuthLogin {
        client,
        device_code,
        client_id: client_id.to_string(),
        verification_url,
    })
}

/// Completes the OAuth device login after user authorization and saves the token to `save_path`.
pub async fn finish_oauth_device_login(
    pending: PendingOAuthLogin,
    client_secret: &str,
    save_path: &Path,
) -> Result<(), ClientError> {
    let client_secret = client_secret.trim();
    if client_secret.is_empty() {
        return Err(ClientError::YtmAuthError(
            "OAuth Client Secret cannot be empty.".to_string(),
        ));
    }

    let token = ytmapi_rs::generate_oauth_token(
        &pending.client,
        pending.device_code,
        pending.client_id,
        client_secret.to_string(),
    )
    .await
    .map_err(map_ytm_error)?;

    save_oauth_token(save_path, &token).await
}

/// Merges synced account library playlists (`is_saved = false`) with locally saved playlists
/// (`is_saved = true`), skipping saved duplicates already present in the synced library.
pub fn merge_playlists(
    library: &[PlaylistSummary],
    saved: &[SavedPlaylist],
) -> Vec<PlaylistSummary> {
    let mut merged = library.to_vec();
    for entry in saved {
        if !merged.iter().any(|p| p.id == entry.id) {
            merged.push(PlaylistSummary {
                id: entry.id.clone(),
                title: entry.title.clone(),
                track_count: entry.track_count.clone(),
                author: None,
                is_saved: true,
            });
        }
    }
    merged
}

async fn save_oauth_token(path: &Path, token: &OAuthToken) -> Result<(), ClientError> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        tokio::fs::create_dir_all(parent).await.map_err(|err| {
            ClientError::Config(format!(
                "failed to create config directory '{}': {err}",
                parent.display()
            ))
        })?;
    }

    let serialized = serde_json::to_string_pretty(token)
        .map_err(|err| ClientError::Config(format!("failed to serialize OAuth token: {err}")))?;

    tokio::fs::write(path, serialized).await.map_err(|err| {
        ClientError::Config(format!(
            "failed to save OAuth token to '{}': {err}",
            path.display()
        ))
    })
}

async fn refresh_oauth_and_save(
    yt: &mut YtMusic<OAuthToken>,
    token_path: &Path,
) -> Result<(), ClientError> {
    let refreshed = yt.refresh_token().await.map_err(map_ytm_error)?;
    save_oauth_token(token_path, &refreshed).await
}

fn is_oauth_expired(err: &ytmapi_rs::Error) -> bool {
    let msg = err.to_string();
    msg.contains("OAuth token has expired") || msg.contains("Http error code 401")
}

/// Extracts and normalizes a YouTube Music playlist browse ID (`VL...`) from either
/// a full YouTube / YouTube Music URL (`?list=PL...`) or a raw playlist ID (`PL...`, `VLPL...`, `LM`).
pub fn parse_playlist_id(input: &str) -> Result<String, ClientError> {
    let trimmed = input.trim();
    if trimmed.is_empty() || trimmed.chars().any(char::is_whitespace) {
        return Err(ClientError::YtmApiError(format!(
            "invalid playlist URL or ID '{input}'"
        )));
    }

    let raw_id = if trimmed.contains("://") || trimmed.contains("list=") {
        let after_list = trimmed
            .split_once("list=")
            .map(|(_, rest)| rest)
            .ok_or_else(|| {
                ClientError::YtmApiError(
                    "URL does not contain a 'list=' playlist parameter.".to_string(),
                )
            })?;
        after_list
            .split(['&', '#', '?'])
            .next()
            .unwrap_or("")
            .trim()
    } else {
        trimmed
    };

    if raw_id.is_empty()
        || !raw_id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return Err(ClientError::YtmApiError(format!(
            "invalid playlist ID '{input}'"
        )));
    }

    if raw_id.starts_with("VL") {
        Ok(raw_id.to_string())
    } else {
        Ok(format!("VL{raw_id}"))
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
        is_saved: false,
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
            "Invalid or incomplete browser cookies. Run 'ytm-client --login' for OAuth or refresh cookies.txt.".to_string(),
        ),
        ErrorKind::OAuthTokenExpired { .. } => ClientError::YtmAuthError(
            "OAuth token expired and could not be refreshed. Run 'ytm-client --login' to re-authorize.".to_string(),
        ),
        ErrorKind::UnableToSerializeGoogleOAuthToken { .. } => ClientError::YtmAuthError(
            "Google rejected the OAuth token exchange/refresh. Check your Client ID/Secret or re-run 'ytm-client --login'.".to_string(),
        ),
        ErrorKind::OtherErrorCodeInResponse { code: 429, .. } => ClientError::YtmRateLimited,
        ErrorKind::OtherErrorCodeInResponse {
            code: 401 | 403,
            message,
        } => ClientError::YtmAuthError(format!(
            "YouTube Music rejected authentication ({message}). Your credentials may be expired—run 'ytm-client --login' or refresh cookies.txt."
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
                "Unexpected response from YouTube Music. Your credentials may be invalid or expired.".to_string(),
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
    fn parses_playlist_urls_and_ids() {
        assert_eq!(parse_playlist_id("PL12345").unwrap(), "VLPL12345");
        assert_eq!(parse_playlist_id("VLPL12345").unwrap(), "VLPL12345");
        assert_eq!(parse_playlist_id("LM").unwrap(), "VLLM");
        assert_eq!(
            parse_playlist_id("https://music.youtube.com/playlist?list=PLabc_123-xyz&si=foo")
                .unwrap(),
            "VLPLabc_123-xyz"
        );
        assert_eq!(
            parse_playlist_id("https://www.youtube.com/watch?v=oGWH7C0proI&list=PL999#t=5")
                .unwrap(),
            "VLPL999"
        );
        assert!(parse_playlist_id("  ").is_err());
        assert!(parse_playlist_id("https://music.youtube.com/watch?v=oGWH7C0proI").is_err());
    }

    #[test]
    fn merges_library_and_saved_playlists_without_duplicates() {
        let library = vec![PlaylistSummary {
            id: "VLPL1".to_string(),
            title: "My Account Playlist".to_string(),
            track_count: Some("10 songs".to_string()),
            author: None,
            is_saved: false,
        }];
        let saved = vec![
            SavedPlaylist {
                id: "VLPL1".to_string(),
                title: "Duplicate".to_string(),
                track_count: None,
            },
            SavedPlaylist {
                id: "VLPL2".to_string(),
                title: "Public Chill".to_string(),
                track_count: Some("25 songs".to_string()),
            },
        ];

        let merged = merge_playlists(&library, &saved);
        assert_eq!(merged.len(), 2);
        assert!(!merged[0].is_saved);
        assert_eq!(merged[1].id, "VLPL2");
        assert!(merged[1].is_saved);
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

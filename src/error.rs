use thiserror::Error;

/// HTTP status errors that require special playback handling.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HttpErrorCode {
    Forbidden403,
    TooManyRequests429,
}

impl HttpErrorCode {
    pub fn as_u16(self) -> u16 {
        match self {
            Self::Forbidden403 => 403,
            Self::TooManyRequests429 => 429,
        }
    }
}

/// Inspects a log line from `mpv` (`ytdl_hook`, `curl`, `ffmpeg`, etc.) for HTTP 429 or 403 errors.
///
/// HTTP 429 takes precedence over HTTP 403 if both appear in the same text.
pub fn detect_http_error(text: &str) -> Option<HttpErrorCode> {
    let lower = text.to_ascii_lowercase();

    const PATTERNS_429: &[&str] = &[
        "http error 429",
        "http 429",
        "429 too many requests",
        "429: too many requests",
        "status 429",
        "status code 429",
        "error 429",
        "returned 429",
        "code 429",
    ];
    if PATTERNS_429.iter().any(|p| lower.contains(p)) {
        return Some(HttpErrorCode::TooManyRequests429);
    }

    const PATTERNS_403: &[&str] = &[
        "http error 403",
        "http 403",
        "403 forbidden",
        "403: forbidden",
        "status 403",
        "status code 403",
        "error 403",
        "returned 403",
        "code 403",
    ];
    if PATTERNS_403.iter().any(|p| lower.contains(p)) {
        return Some(HttpErrorCode::Forbidden403);
    }

    None
}

#[derive(Debug, Error)]
pub enum ClientError {
    #[error("invalid YouTube video ID '{0}'")]
    InvalidVideoId(String),

    #[error("failed to spawn mpv.exe: {0}")]
    MpvSpawn(#[source] std::io::Error),

    #[error("failed to connect to mpv IPC pipe: {0}")]
    MpvIpcConnect(String),

    #[error("mpv IPC error: {0}")]
    MpvIpc(String),

    #[error("mpv rejected command '{command}': {error}")]
    MpvCommandRejected { command: String, error: String },

    #[error("volume must be between 0 and 100 (got {0})")]
    InvalidVolume(u8),

    #[error(
        "YouTube Music cookies file not found at '{0}'. Run 'ytm-client --login' for OAuth, or export cookies into cookies.txt."
    )]
    YtmCookieFileMissing(String),

    #[error("YouTube Music authentication error: {0}")]
    YtmAuthError(String),

    #[error("YouTube Music API returned HTTP 429 Too Many Requests; please wait before retrying")]
    YtmRateLimited,

    #[error("YouTube Music API error: {0}")]
    YtmApiError(String),

    #[error("configuration error: {0}")]
    Config(String),
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_ytdl_hook_http_429() {
        let log = "ERROR: [youtube] dQw4w9WgXcQ: Unable to download API page: HTTP Error 429: Too Many Requests";
        assert_eq!(
            detect_http_error(log),
            Some(HttpErrorCode::TooManyRequests429)
        );
    }

    #[test]
    fn detects_ytdl_hook_http_403() {
        let log = "ERROR: unable to download video data: HTTP Error 403: Forbidden";
        assert_eq!(detect_http_error(log), Some(HttpErrorCode::Forbidden403));
    }

    #[test]
    fn detects_mpv_curl_and_ffmpeg_http_403() {
        let ffmpeg_log = "https: HTTP error 403 Forbidden\n";
        assert_eq!(
            detect_http_error(ffmpeg_log),
            Some(HttpErrorCode::Forbidden403)
        );

        let alt_log = "Server returned 403 Forbidden (access denied)";
        assert_eq!(
            detect_http_error(alt_log),
            Some(HttpErrorCode::Forbidden403)
        );

        let curl_log = "HTTP error 403";
        assert_eq!(
            detect_http_error(curl_log),
            Some(HttpErrorCode::Forbidden403)
        );
    }

    #[test]
    fn detects_mpv_curl_and_ffmpeg_http_429() {
        let log = "https: HTTP error 429 Too Many Requests\n";
        assert_eq!(
            detect_http_error(log),
            Some(HttpErrorCode::TooManyRequests429)
        );
    }

    #[test]
    fn avoids_false_positives_on_unrelated_numbers() {
        assert_eq!(detect_http_error("Audio bitrate: 140320 bps"), None);
        assert_eq!(detect_http_error("Opening video id abc429403xy"), None);
        assert_eq!(detect_http_error("demuxer cache: 403 KiB"), None);
    }
}

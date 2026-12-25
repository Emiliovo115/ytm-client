use std::collections::HashMap;
use std::process::Stdio;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::Value;
use tokio::process::Command;

use crate::error::{ClientError, HttpErrorCode, detect_http_error};

/// Default in-memory TTL for resolved direct audio stream URLs (2.5 hours).
pub const STREAM_CACHE_TTL: Duration = Duration::from_secs(150 * 60);

/// Maximum number of resolved stream entries kept in memory (~<50 KB total).
pub const STREAM_CACHE_MAX_ENTRIES: usize = 64;

/// A resolved direct audio stream URL and HTTP headers ready for `mpv`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedStream {
    pub url: String,
    pub user_agent: Option<String>,
    pub http_headers: Vec<(String, String)>,
    /// Optional earliest time at which YouTube allows opening this URL.
    pub available_at: Option<SystemTime>,
}

/// Errors produced during background stream URL prefetching.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StreamFetchError {
    RateLimited429(String),
    Forbidden403(String),
    Other(String),
}

#[derive(Debug, Clone)]
struct CachedEntry {
    stream: ResolvedStream,
    inserted_at: Instant,
}

/// Bounded, TTL-expiring in-memory cache of resolved direct audio stream URLs.
#[derive(Debug)]
pub struct StreamCache {
    entries: HashMap<String, CachedEntry>,
    ttl: Duration,
    max_entries: usize,
}

impl Default for StreamCache {
    fn default() -> Self {
        Self::new(STREAM_CACHE_TTL, STREAM_CACHE_MAX_ENTRIES)
    }
}

impl StreamCache {
    pub fn new(ttl: Duration, max_entries: usize) -> Self {
        Self {
            entries: HashMap::new(),
            ttl,
            max_entries: max_entries.max(1),
        }
    }

    /// Returns a cached stream if it exists, has not exceeded its TTL, and has passed
    /// any `available_at` timestamp.
    pub fn get(&mut self, video_id: &str) -> Option<ResolvedStream> {
        self.get_at(video_id, Instant::now(), SystemTime::now())
    }

    fn get_at(
        &mut self,
        video_id: &str,
        now_instant: Instant,
        now_system: SystemTime,
    ) -> Option<ResolvedStream> {
        let is_expired = self
            .entries
            .get(video_id)
            .is_some_and(|e| now_instant.saturating_duration_since(e.inserted_at) >= self.ttl);

        if is_expired {
            self.entries.remove(video_id);
            return None;
        }

        let entry = self.entries.get(video_id)?;
        if let Some(avail) = entry.stream.available_at
            && now_system < avail
        {
            return None;
        }

        Some(entry.stream.clone())
    }

    /// Returns `true` if a non-expired entry exists for `video_id` (even if still awaiting `available_at`).
    pub fn has_fresh_entry(&self, video_id: &str) -> bool {
        self.has_fresh_entry_at(video_id, Instant::now())
    }

    fn has_fresh_entry_at(&self, video_id: &str, now_instant: Instant) -> bool {
        self.entries
            .get(video_id)
            .is_some_and(|e| now_instant.saturating_duration_since(e.inserted_at) < self.ttl)
    }

    /// Inserts a resolved stream into the cache, evicting expired entries or the oldest entry
    /// if the capacity limit is reached.
    pub fn insert(&mut self, video_id: String, stream: ResolvedStream) {
        self.insert_at(video_id, stream, Instant::now());
    }

    fn insert_at(&mut self, video_id: String, stream: ResolvedStream, now_instant: Instant) {
        self.entries
            .retain(|_, entry| now_instant.saturating_duration_since(entry.inserted_at) < self.ttl);

        if !self.entries.contains_key(&video_id) && self.entries.len() >= self.max_entries {
            if let Some(oldest_key) = self
                .entries
                .iter()
                .min_by_key(|(_, entry)| entry.inserted_at)
                .map(|(k, _)| k.clone())
            {
                self.entries.remove(&oldest_key);
            }
        }

        self.entries.insert(
            video_id,
            CachedEntry {
                stream,
                inserted_at: now_instant,
            },
        );
    }

    /// Removes any cached entry for `video_id` (e.g. after an HTTP 403 or playback failure).
    pub fn invalidate(&mut self, video_id: &str) {
        self.entries.remove(video_id);
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

/// Validates a YouTube video ID (11 ASCII alphanumeric, `-`, or `_` characters)
/// so it can safely be embedded in a watch URL.
pub fn validate_video_id(video_id: &str) -> Result<&str, ClientError> {
    let trimmed = video_id.trim();
    if trimmed.len() != 11
        || !trimmed
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return Err(ClientError::InvalidVideoId(video_id.to_string()));
    }
    Ok(trimmed)
}

/// Builds a canonical YouTube watch URL from a validated video ID for `mpv`'s `ytdl_hook`.
pub fn watch_url(video_id: &str) -> Result<String, ClientError> {
    let id = validate_video_id(video_id)?;
    Ok(format!("https://www.youtube.com/watch?v={id}"))
}

/// Resolves the direct best-audio stream URL and HTTP headers via cookieless `yt-dlp`
/// using lightweight `--print` output (avoiding full `-j` metadata serialization).
pub async fn fetch_stream(video_id: &str) -> Result<ResolvedStream, StreamFetchError> {
    let url = watch_url(video_id).map_err(|e| StreamFetchError::Other(e.to_string()))?;

    let mut cmd = Command::new("yt-dlp");
    cmd.args([
        "-f",
        "bestaudio",
        "--no-playlist",
        "--no-cookies",
        "--no-cookies-from-browser",
        "--no-warnings",
        "--no-check-formats",
        "--print",
        "%(url)s",
        "--print",
        "%(http_headers)j",
        "--print",
        "%(available_at)s",
        "--",
        &url,
    ])
    .stdin(Stdio::null())
    .stdout(Stdio::piped())
    .stderr(Stdio::piped())
    .kill_on_drop(true);

    #[cfg(windows)]
    {
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }

    let output = cmd
        .output()
        .await
        .map_err(|err| StreamFetchError::Other(format!("failed to spawn yt-dlp: {err}")))?;

    let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();

    if !output.status.success() {
        if let Some(http_err) = detect_http_error(&stderr) {
            let detail = summarize_stderr(&stderr);
            return Err(match http_err {
                HttpErrorCode::TooManyRequests429 => StreamFetchError::RateLimited429(detail),
                HttpErrorCode::Forbidden403 => StreamFetchError::Forbidden403(detail),
            });
        }
        return Err(StreamFetchError::Other(summarize_stderr(&stderr)));
    }

    let stdout = String::from_utf8_lossy(&output.stdout);
    parse_print_output(&stdout)
}

fn parse_print_output(stdout: &str) -> Result<ResolvedStream, StreamFetchError> {
    let lines: Vec<&str> = stdout
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect();

    let url = lines
        .first()
        .copied()
        .filter(|line| line.starts_with("http://") || line.starts_with("https://"))
        .ok_or_else(|| StreamFetchError::Other("yt-dlp did not output a stream URL".to_string()))?
        .to_string();

    let mut user_agent = None;
    let mut http_headers = Vec::new();

    if let Some(headers_line) = lines.get(1)
        && headers_line.starts_with('{')
        && let Ok(Value::Object(map)) = serde_json::from_str::<Value>(headers_line)
    {
        for (key, value) in map {
            let Some(val_str) = value.as_str() else {
                continue;
            };
            let clean_val = val_str.trim();
            if key.eq_ignore_ascii_case("user-agent") {
                user_agent = Some(clean_val.to_string());
            } else {
                http_headers.push((key, clean_val.to_string()));
            }
        }
    }

    let available_at = lines
        .get(2)
        .and_then(|raw| raw.parse::<u64>().ok())
        .map(|epoch_secs| UNIX_EPOCH + Duration::from_secs(epoch_secs));

    Ok(ResolvedStream {
        url,
        user_agent,
        http_headers,
        available_at,
    })
}

fn summarize_stderr(stderr: &str) -> String {
    if stderr.is_empty() {
        return "no error output".to_string();
    }
    stderr
        .lines()
        .rev()
        .find(|line| !line.trim().is_empty())
        .unwrap_or(stderr)
        .trim()
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_valid_video_ids() {
        assert_eq!(validate_video_id("dQw4w9WgXcQ").unwrap(), "dQw4w9WgXcQ");
        assert_eq!(validate_video_id("  -abc_123XYZ ").unwrap(), "-abc_123XYZ");
    }

    #[test]
    fn rejects_invalid_video_ids() {
        assert!(validate_video_id("").is_err());
        assert!(validate_video_id("   ").is_err());
        assert!(validate_video_id("8").is_err());
        assert!(validate_video_id("short").is_err());
        assert!(validate_video_id("https://youtube.com/watch?v=dQw4w9WgXcQ").is_err());
        assert!(validate_video_id("abc def1234").is_err());
    }

    #[test]
    fn builds_watch_url_from_video_id() {
        assert_eq!(
            watch_url("oGWH7C0proI").unwrap(),
            "https://www.youtube.com/watch?v=oGWH7C0proI"
        );
    }

    #[test]
    fn parses_ytdlp_print_output_with_headers_and_available_at() {
        let stdout = "\
https://rr1---sn.googlevideo.com/videoplayback?id=123
{\"User-Agent\": \"Mozilla/5.0 Test\", \"Accept\": \"*/*\", \"Sec-Fetch-Mode\": \"navigate\"}
1766616500
";
        let stream = parse_print_output(stdout).unwrap();
        assert_eq!(
            stream.url,
            "https://rr1---sn.googlevideo.com/videoplayback?id=123"
        );
        assert_eq!(stream.user_agent.as_deref(), Some("Mozilla/5.0 Test"));
        assert_eq!(
            stream.http_headers,
            vec![
                ("Accept".to_string(), "*/*".to_string()),
                ("Sec-Fetch-Mode".to_string(), "navigate".to_string()),
            ]
        );
        assert_eq!(
            stream.available_at,
            Some(UNIX_EPOCH + Duration::from_secs(1766616500))
        );
    }

    #[test]
    fn parses_ytdlp_print_output_with_na_fields() {
        let stdout = "https://rr2---sn.googlevideo.com/audio\nNA\nNA\n";
        let stream = parse_print_output(stdout).unwrap();
        assert_eq!(stream.url, "https://rr2---sn.googlevideo.com/audio");
        assert_eq!(stream.user_agent, None);
        assert!(stream.http_headers.is_empty());
        assert_eq!(stream.available_at, None);
    }

    #[test]
    fn stream_cache_enforces_ttl_available_at_and_eviction() {
        let ttl = Duration::from_secs(600);
        let mut cache = StreamCache::new(ttl, 2);
        let t0 = Instant::now();
        let sys0 = UNIX_EPOCH + Duration::from_secs(1_000);

        let stream_a = ResolvedStream {
            url: "https://example.com/a".to_string(),
            user_agent: None,
            http_headers: Vec::new(),
            available_at: Some(sys0 + Duration::from_secs(15)),
        };
        cache.insert_at("aaa11111111".to_string(), stream_a.clone(), t0);

        // Not yet past `available_at`, but entry is still fresh in cache.
        assert!(cache.has_fresh_entry_at("aaa11111111", t0));
        assert_eq!(cache.get_at("aaa11111111", t0, sys0), None);
        // Once past `available_at`, it becomes a cache hit.
        assert_eq!(
            cache.get_at("aaa11111111", t0, sys0 + Duration::from_secs(20)),
            Some(stream_a)
        );

        // Insert two more entries -> capacity 2 evicts oldest ("aaa11111111").
        let stream_b = ResolvedStream {
            url: "https://example.com/b".to_string(),
            user_agent: None,
            http_headers: Vec::new(),
            available_at: None,
        };
        let stream_c = ResolvedStream {
            url: "https://example.com/c".to_string(),
            user_agent: None,
            http_headers: Vec::new(),
            available_at: None,
        };
        cache.insert_at(
            "bbb22222222".to_string(),
            stream_b,
            t0 + Duration::from_secs(1),
        );
        cache.insert_at(
            "ccc33333333".to_string(),
            stream_c,
            t0 + Duration::from_secs(2),
        );
        assert_eq!(cache.len(), 2);
        assert!(!cache.has_fresh_entry_at("aaa11111111", t0 + Duration::from_secs(3)));

        // Past TTL -> expired and removed.
        assert_eq!(
            cache.get_at("bbb22222222", t0 + ttl + Duration::from_secs(5), sys0),
            None
        );

        // Explicit invalidation.
        cache.invalidate("ccc33333333");
        assert!(cache.is_empty());
    }
}

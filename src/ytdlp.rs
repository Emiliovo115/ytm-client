use crate::error::ClientError;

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
}

use crate::error::ClientError;
use crate::ytdlp;

/// A playable YouTube / YouTube Music track.
///
/// Metadata fields are optional when constructed from raw CLI video IDs and
/// will be populated once `ytmapi-rs` integration is added.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Track {
    pub video_id: String,
    pub title: Option<String>,
    pub artist: Option<String>,
    pub duration_secs: Option<u64>,
}

impl Track {
    /// Creates a [`Track`] after validating the YouTube video ID.
    pub fn from_video_id(video_id: &str) -> Result<Self, ClientError> {
        let valid_id = ytdlp::validate_video_id(video_id)?;
        Ok(Self {
            video_id: valid_id.to_string(),
            title: None,
            artist: None,
            duration_secs: None,
        })
    }

    /// Returns a human-readable label for display in CLI or UI lists.
    pub fn display_label(&self) -> String {
        match (&self.artist, &self.title) {
            (Some(artist), Some(title)) => format!("{artist} - {title}"),
            (None, Some(title)) => title.clone(),
            _ => self.video_id.clone(),
        }
    }
}

/// Formats an optional duration/timestamp in seconds as `mm:ss`, `h:mm:ss`, or `--:--`.
pub fn format_duration(secs: Option<u64>) -> String {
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

/// Ordered playback queue without shuffle or repeat.
#[derive(Debug, Default, Clone)]
pub struct Queue {
    tracks: Vec<Track>,
    current_index: Option<usize>,
}

impl Queue {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn is_empty(&self) -> bool {
        self.tracks.is_empty()
    }

    pub fn len(&self) -> usize {
        self.tracks.len()
    }

    pub fn tracks(&self) -> &[Track] {
        &self.tracks
    }

    pub fn current_index(&self) -> Option<usize> {
        self.current_index
    }

    pub fn current(&self) -> Option<&Track> {
        self.current_index.and_then(|idx| self.tracks.get(idx))
    }

    /// Replaces the entire queue and resets the cursor to the first track if non-empty.
    pub fn set_tracks(&mut self, tracks: Vec<Track>) {
        self.current_index = if tracks.is_empty() { None } else { Some(0) };
        self.tracks = tracks;
    }

    /// Appends a track to the end of the queue and returns its index.
    pub fn push(&mut self, track: Track) -> usize {
        let idx = self.tracks.len();
        self.tracks.push(track);
        idx
    }

    /// Moves the cursor to a specific index if it is in bounds.
    pub fn select(&mut self, index: usize) -> Option<&Track> {
        if index < self.tracks.len() {
            self.current_index = Some(index);
            self.tracks.get(index)
        } else {
            None
        }
    }

    /// Advances to the next track if one exists.
    pub fn advance(&mut self) -> Option<&Track> {
        let next_idx = match self.current_index {
            Some(idx) => idx + 1,
            None => 0,
        };
        if next_idx < self.tracks.len() {
            self.current_index = Some(next_idx);
            self.tracks.get(next_idx)
        } else {
            None
        }
    }

    /// Moves to the previous track if one exists.
    pub fn previous(&mut self) -> Option<&Track> {
        let current = self.current_index?;
        if current > 0 {
            let prev_idx = current - 1;
            self.current_index = Some(prev_idx);
            self.tracks.get(prev_idx)
        } else {
            None
        }
    }

    pub fn has_next(&self) -> bool {
        match self.current_index {
            Some(idx) => idx + 1 < self.tracks.len(),
            None => !self.tracks.is_empty(),
        }
    }

    pub fn has_previous(&self) -> bool {
        matches!(self.current_index, Some(idx) if idx > 0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn track(id: &str) -> Track {
        Track::from_video_id(id).unwrap()
    }

    #[test]
    fn track_display_label_prefers_metadata() {
        let mut t = track("oGWH7C0proI");
        assert_eq!(t.display_label(), "oGWH7C0proI");

        t.title = Some("Song Title".to_string());
        assert_eq!(t.display_label(), "Song Title");

        t.artist = Some("Artist Name".to_string());
        assert_eq!(t.display_label(), "Artist Name - Song Title");
    }

    #[test]
    fn queue_set_advance_and_previous() {
        let mut q = Queue::new();
        assert!(q.is_empty());
        assert_eq!(q.current(), None);
        assert_eq!(q.advance(), None);
        assert_eq!(q.previous(), None);

        q.set_tracks(vec![track("aaa11111111"), track("bbb22222222"), track("ccc33333333")]);
        assert_eq!(q.len(), 3);
        assert_eq!(q.current_index(), Some(0));
        assert_eq!(q.current().unwrap().video_id, "aaa11111111");
        assert!(!q.has_previous());
        assert!(q.has_next());

        assert_eq!(q.previous(), None);
        assert_eq!(q.advance().unwrap().video_id, "bbb22222222");
        assert_eq!(q.current_index(), Some(1));
        assert!(q.has_previous());
        assert!(q.has_next());

        assert_eq!(q.advance().unwrap().video_id, "ccc33333333");
        assert_eq!(q.current_index(), Some(2));
        assert!(!q.has_next());
        assert_eq!(q.advance(), None);
        assert_eq!(q.current_index(), Some(2));

        assert_eq!(q.previous().unwrap().video_id, "bbb22222222");
        assert_eq!(q.current_index(), Some(1));
    }

    #[test]
    fn queue_push_and_select() {
        let mut q = Queue::new();
        assert_eq!(q.push(track("aaa11111111")), 0);
        assert_eq!(q.push(track("bbb22222222")), 1);
        assert_eq!(q.current_index(), None);

        assert_eq!(q.advance().unwrap().video_id, "aaa11111111");
        assert_eq!(q.select(1).unwrap().video_id, "bbb22222222");
        assert_eq!(q.select(5), None);
        assert_eq!(q.current_index(), Some(1));
    }

    #[test]
    fn formats_duration_values() {
        assert_eq!(format_duration(None), "--:--");
        assert_eq!(format_duration(Some(0)), "00:00");
        assert_eq!(format_duration(Some(65)), "01:05");
        assert_eq!(format_duration(Some(3661)), "1:01:01");
    }
}

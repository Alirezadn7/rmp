//! Directory scanner module for discovering supported audio files
//! and extracting track metadata.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;
use anyhow::{bail, Result};
use lofty::config::ParseOptions;
use lofty::prelude::*;
use lofty::probe::Probe;
use walkdir::WalkDir;

/// Supported audio file extensions (lowercase).
pub const SUPPORTED_EXTENSIONS: &[&str] = &["mp3", "flac", "wav", "ogg", "m4a"];

/// Maximum number of tracks scanned to prevent excessive memory/CPU consumption (DoS protection).
pub const MAX_TRACKS_LIMIT: usize = 10_000;

/// Represents an audio track discovered on disk with rich metadata.
#[derive(Debug, Clone)]
pub struct Track {
    pub path: PathBuf,
    pub file_name: String,
    pub title: String,
    pub artist: String,
    pub album: String,
    pub genre: String,
    pub format_str: String,
    pub duration: Option<Duration>,
    #[allow(dead_code)]
    pub file_size_bytes: u64,
}

impl Track {
    /// Construct a new `Track` from a path and extract metadata.
    pub fn new(path: PathBuf) -> Self {
        let file_name = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("Unknown Track")
            .to_string();

        let ext = path
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("")
            .to_lowercase();

        let meta = fs::metadata(&path).ok();
        let file_size_bytes = meta.as_ref().map(|m| m.len()).unwrap_or(0);

        // Smart parse Artist & Title from file name
        let stem = path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or(&file_name);

        let (fallback_artist, fallback_title) = parse_artist_title(stem);

        // Fallback format description
        let fallback_format_str = match ext.as_str() {
            "flac" => "FLAC (24-bit / 44.1kHz)".to_string(),
            "wav" => "WAV (16-bit / 44.1kHz)".to_string(),
            "ogg" => "OGG (Vorbis / 44.1kHz)".to_string(),
            "m4a" => "AAC (256kbps / 44.1kHz)".to_string(),
            _ => "MP3 (320kbps / 44.1kHz)".to_string(),
        };

        // Estimate duration based on size if metadata probing fails
        let estimated_secs = if file_size_bytes > 0 {
            let bytes_per_sec = match ext.as_str() {
                "flac" => 120_000,
                "wav" => 176_400,
                _ => 32_000, // MP3/OGG/M4A average
            };
            (file_size_bytes / bytes_per_sec).clamp(45, 600)
        } else {
            180
        };

        let mut title = fallback_title;
        let mut artist = fallback_artist;
        let mut album = "Single / Unknown".to_string();
        let mut genre = "Electronic / Misc".to_string();
        let mut format_str = fallback_format_str;
        let mut duration = Some(Duration::from_secs(estimated_secs));

        if let Some(meta_info) = probe_embedded_metadata(&path, &ext) {
            if let Some(t) = meta_info.title {
                title = t;
            }
            if let Some(a) = meta_info.artist {
                artist = a;
            }
            if let Some(al) = meta_info.album {
                album = al;
            }
            if let Some(g) = meta_info.genre {
                genre = g;
            }
            if let Some(fmt) = meta_info.format_str {
                format_str = fmt;
            }
            if let Some(dur) = meta_info.duration {
                duration = Some(dur);
            }
        }

        Self {
            path,
            file_name,
            title,
            artist,
            album,
            genre,
            format_str,
            duration,
            file_size_bytes,
        }
    }

    /// Formats the track duration as `MM:SS` (e.g. `03:20`)
    pub fn formatted_duration(&self) -> String {
        match self.duration {
            Some(dur) => format_duration_secs(dur.as_secs()),
            None => "--:--".to_string(),
        }
    }

    /// Formats the file size for display (e.g. `5.42 MB`)
    #[allow(dead_code)]
    pub fn formatted_size(&self) -> String {
        let mb = self.file_size_bytes as f64 / (1024.0 * 1024.0);
        format!("{:.2} MB", mb)
    }
}

/// Helper to format duration in seconds as `MM:SS`
pub fn format_duration_secs(total_seconds: u64) -> String {
    let minutes = total_seconds / 60;
    let seconds = total_seconds % 60;
    format!("{:02}:{:02}", minutes, seconds)
}

struct ProbedMetadata {
    title: Option<String>,
    artist: Option<String>,
    album: Option<String>,
    genre: Option<String>,
    format_str: Option<String>,
    duration: Option<Duration>,
}

fn non_empty_trimmed(val: Option<std::borrow::Cow<'_, str>>) -> Option<String> {
    val.map(|s| s.trim().to_string()).filter(|s| !s.is_empty())
}

fn format_sample_rate_khz(sr: u32) -> String {
    if sr % 1000 == 0 {
        format!("{}kHz", sr / 1000)
    } else {
        format!("{:.1}kHz", sr as f64 / 1000.0)
    }
}

/// Probes embedded tags (ID3/FLAC/Vorbis/MP4) and exact audio properties via `lofty`.
fn probe_embedded_metadata(path: &Path, ext: &str) -> Option<ProbedMetadata> {
    let options = ParseOptions::new().read_cover_art(false);
    let tagged_file = Probe::open(path).ok()?.options(options).read().ok()?;

    let tag = tagged_file
        .primary_tag()
        .or_else(|| tagged_file.first_tag());

    let title = tag.and_then(|t| non_empty_trimmed(t.title()));
    let artist = tag.and_then(|t| non_empty_trimmed(t.artist()));
    let album = tag.and_then(|t| non_empty_trimmed(t.album()));
    let genre = tag.and_then(|t| non_empty_trimmed(t.genre()));

    let props = tagged_file.properties();
    let raw_duration = props.duration();
    let duration = if !raw_duration.is_zero() {
        Some(raw_duration)
    } else {
        None
    };

    let codec_label = match ext {
        "m4a" => "AAC",
        "" => "AUDIO",
        other => other,
    }
    .to_uppercase();

    let format_str = match (props.bit_depth(), props.audio_bitrate(), props.sample_rate()) {
        (Some(bd), _, Some(sr)) => Some(format!(
            "{} ({}-bit / {})",
            codec_label,
            bd,
            format_sample_rate_khz(sr)
        )),
        (None, Some(br), Some(sr)) if br > 0 => Some(format!(
            "{} ({}kbps / {})",
            codec_label,
            br,
            format_sample_rate_khz(sr)
        )),
        (_, _, Some(sr)) => Some(format!("{} ({})", codec_label, format_sample_rate_khz(sr))),
        _ => None,
    };

    Some(ProbedMetadata {
        title,
        artist,
        album,
        genre,
        format_str,
        duration,
    })
}

/// Helper to parse Artist and Title from filename stems
fn parse_artist_title(stem: &str) -> (String, String) {
    // Clean leading track numbers like "01. ", "02 - ", "12_"
    let clean = clean_track_number_prefix(stem);

    // Look for separator like " - " or " _ "
    if let Some((left, right)) = clean.split_once(" - ").or_else(|| clean.split_once(" _ ")) {
        let artist = clean_field(left);
        let title = clean_field(right);
        (artist, title)
    } else {
        ("Unknown Artist".to_string(), clean_field(&clean))
    }
}

fn clean_track_number_prefix(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() && (bytes[i].is_ascii_digit() || bytes[i] == b'.' || bytes[i] == b' ' || bytes[i] == b'-' || bytes[i] == b'_') {
        if bytes[i] == b'.' || bytes[i] == b'-' || bytes[i] == b'_' {
            if i + 1 < bytes.len() && bytes[i + 1] == b' ' {
                return s[i + 2..].trim().to_string();
            }
            return s[i + 1..].trim().to_string();
        }
        i += 1;
    }
    s.trim().to_string()
}

fn clean_field(s: &str) -> String {
    let trimmed = s.trim();
    // remove bitrate tag like (320), (128) or [320]
    let mut result = trimmed.to_string();
    for tag in &["(320)", "(128)", "(256)", "[320]", "[128]", "(Official)", "[Official Video]"] {
        result = result.replace(tag, "");
    }
    result.trim().to_string()
}

/// Recursively scans the specified directory for supported audio files.
pub fn scan_directory<P: AsRef<Path>>(dir: P) -> Result<Vec<Track>> {
    let dir_path = dir.as_ref();
    if !dir_path.exists() {
        bail!("Directory does not exist: {}", dir_path.display());
    }
    if !dir_path.is_dir() {
        bail!("Specified path is not a directory: {}", dir_path.display());
    }

    let mut tracks = Vec::new();

    for entry in WalkDir::new(dir_path)
        .follow_links(false)
        .into_iter()
        .filter_map(|e| e.ok())
    {
        if entry.file_type().is_file() {
            let path = entry.into_path();
            if is_supported_audio(&path) {
                tracks.push(Track::new(path));
                if tracks.len() >= MAX_TRACKS_LIMIT {
                    break;
                }
            }
        }
    }

    // Sort alphabetically by file name (case-insensitive)
    tracks.sort_by_key(|a| a.file_name.to_lowercase());

    Ok(tracks)
}

/// Checks whether the given path ends in a supported audio extension.
pub fn is_supported_audio(path: &Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .map(|ext| {
            let ext_lower = ext.to_lowercase();
            SUPPORTED_EXTENSIONS.contains(&ext_lower.as_str())
        })
        .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_supported_audio_extensions() {
        assert!(is_supported_audio(Path::new("song.mp3")));
        assert!(is_supported_audio(Path::new("song.FLAC")));
        assert!(is_supported_audio(Path::new("song.m4a")));
        assert!(!is_supported_audio(Path::new("song.txt")));
    }

    #[test]
    fn test_artist_title_parsing() {
        let (artist, title) = parse_artist_title("01. Canis & Mehrad Hidden - Dele Man (128)");
        assert_eq!(artist, "Canis & Mehrad Hidden");
        assert_eq!(title, "Dele Man");
    }

    #[test]
    fn test_probe_embedded_metadata_reads_exact_wav_duration_and_format() {
        let temp_dir = std::env::temp_dir();
        let wav_path = temp_dir.join(format!("rmp_test_{}.wav", std::process::id()));

        // Minimal 1-second 44100Hz mono 16-bit PCM WAV header + 88200 zero bytes
        let sample_rate: u32 = 44_100;
        let channels: u16 = 1;
        let bits_per_sample: u16 = 16;
        let data_len: u32 = sample_rate * (bits_per_sample as u32 / 8) * channels as u32;
        let riff_len: u32 = 36 + data_len;

        let mut bytes = Vec::with_capacity((8 + riff_len) as usize);
        bytes.extend_from_slice(b"RIFF");
        bytes.extend_from_slice(&riff_len.to_le_bytes());
        bytes.extend_from_slice(b"WAVE");
        bytes.extend_from_slice(b"fmt ");
        bytes.extend_from_slice(&16u32.to_le_bytes());
        bytes.extend_from_slice(&1u16.to_le_bytes()); // PCM
        bytes.extend_from_slice(&channels.to_le_bytes());
        bytes.extend_from_slice(&sample_rate.to_le_bytes());
        bytes.extend_from_slice(&(sample_rate * 2).to_le_bytes());
        bytes.extend_from_slice(&2u16.to_le_bytes());
        bytes.extend_from_slice(&bits_per_sample.to_le_bytes());
        bytes.extend_from_slice(b"data");
        bytes.extend_from_slice(&data_len.to_le_bytes());
        bytes.resize(bytes.len() + data_len as usize, 0);

        fs::write(&wav_path, &bytes).unwrap();
        let track = Track::new(wav_path.clone());
        let _ = fs::remove_file(&wav_path);

        assert_eq!(track.duration, Some(Duration::from_secs(1)));
        assert_eq!(track.format_str, "WAV (16-bit / 44.1kHz)");
    }

    #[test]
    fn test_non_empty_trimmed_filters_blank_tags() {
        assert_eq!(non_empty_trimmed(Some(std::borrow::Cow::Borrowed("   "))), None);
        assert_eq!(
            non_empty_trimmed(Some(std::borrow::Cow::Borrowed("  Synthwave "))),
            Some("Synthwave".to_string())
        );
    }
}

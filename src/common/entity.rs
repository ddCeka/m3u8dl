use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::PathBuf;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum MediaType {
    Audio,
    Video,
    Subtitles,
    ClosedCaptions,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ExtractorType {
    MpegDash,
    Hls,
    Mss,
    HttpLive,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum EncryptMethod {
    None,
    Aes128,
    Aes128Ecb,
    SampleAes,
    SampleAesCtr,
    Cenc,
    Chacha20,
    Unknown,
}

/// Byte range slice for partial segment downloads (`start..start+length`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ByteRange {
    pub start: u64,
    pub length: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EncryptInfo {
    pub method: EncryptMethod,
    pub key: Option<Vec<u8>>,
    pub iv: Option<Vec<u8>>,
    pub key_uri: Option<String>,
    /// Key ID (KID) in lowercase hex, primarily used for DASH/CENC streams.
    pub kid: Option<String>,
}

impl Default for EncryptInfo {
    fn default() -> Self {
        Self {
            method: EncryptMethod::None,
            key: None,
            iv: None,
            key_uri: None,
            kid: None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MediaSegment {
    pub index: u64,
    pub duration: f64,
    pub url: String,
    pub title: Option<String>,
    pub byte_range: Option<ByteRange>,
    pub encrypt_info: EncryptInfo,
    /// Marks ad/discontinuity boundaries so muxers know when stream parameters reset.
    pub is_discontinuity: bool,
    /// Populated after download to track progress and speed metrics.
    pub downloaded_bytes: Option<u64>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct MediaPart {
    pub media_segments: Vec<MediaSegment>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Playlist {
    pub url: String,
    pub is_live: bool,
    /// Target refresh interval in seconds for live playlists.
    pub refresh_interval: f64,
    pub total_duration: f64,
    pub media_init: Option<MediaSegment>,
    pub media_parts: Vec<MediaPart>,
}

impl Playlist {
    pub fn total_segments(&self) -> usize {
        self.media_parts
            .iter()
            .map(|p| p.media_segments.len())
            .sum()
    }
}

/// Represents a selectable audio, video, or subtitle track extracted from a manifest.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StreamSpec {
    pub media_type: Option<MediaType>,
    pub group_id: Option<String>,
    pub language: Option<String>,
    pub name: Option<String>,
    pub default: Option<bool>,
    pub autoselect: Option<bool>,
    pub characteristics: Option<String>,
    pub bandwidth: Option<u64>,
    pub codecs: Option<String>,
    pub resolution: Option<String>,
    pub frame_rate: Option<f64>,
    pub channels: Option<String>,
    /// File extension hint (e.g., `mp4`, `m4a`, `ts`, `vtt`).
    pub extension: Option<String>,
    pub url: String,
    pub original_url: String,
    pub playlist: Option<Playlist>,
    /// Tracks distinct discontinuity periods when merging multi-period DASH or ad-stitched HLS.
    pub period_id: Option<String>,
}

/// Output tracking state for a single downloaded and decrypted track prior to muxing.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OutputFile {
    pub index: usize,
    pub file_path: PathBuf,
    pub needs_external_decryption: bool,
    pub lang_code: Option<String>,
    pub description: Option<String>,
    pub mediainfos: Vec<MediaInfo>,
}

/// Probed codec metadata from `ffmpeg` used to decide stream copy vs. transcode rules.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MediaInfo {
    pub id: Option<String>,
    pub format: Option<String>,
    pub format_info: Option<String>,
    pub bitrate: Option<String>,
    pub media_type: Option<MediaType>,
    pub resolution: Option<String>,
    pub fps: Option<String>,
    pub hdr: bool,
    pub dolby_vision: bool,
}

#[derive(Debug, Clone)]
pub struct ExtractorContext {
    pub base_url: String,
    pub headers: HashMap<String, String>,
    pub extractor_type: ExtractorType,
    pub raw_content: String,
}

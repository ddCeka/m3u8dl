use crate::common::entity::{MediaInfo, MediaType, OutputFile};
use crate::common::util::find_binary;
use crate::error::{M3u8dlError, Result};
use regex_lite::Regex;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::OnceLock;
use tokio::process::Command;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MuxFormat {
    Mp4,
    Mkv,
    Ts,
}

impl MuxFormat {
    pub fn extension(self) -> &'static str {
        match self {
            MuxFormat::Mp4 => "mp4",
            MuxFormat::Mkv => "mkv",
            MuxFormat::Ts => "ts",
        }
    }
}

#[derive(Debug, Clone)]
pub struct MuxOptions {
    pub ffmpeg_path: Option<PathBuf>,
    pub format: MuxFormat,
    pub output_path: PathBuf,
    pub use_concat_demuxer: bool,
    pub keep_temp_files: bool,
    /// Optional AAC bitstream filter (`aac_adtstoasc`) when remuxing raw ADTS/TS audio into MP4.
    pub apply_aac_bsf: bool,
}

/// Probes codec, resolution, HDR, and Dolby Vision metadata from a track using `ffmpeg -i`.
pub async fn probe_media_info(
    ffmpeg_path: Option<&Path>,
    file_path: &Path,
) -> Result<Vec<MediaInfo>> {
    let bin = find_binary(ffmpeg_path, "ffmpeg")?;
    // `ffmpeg -i <file>` without an output exits non-zero while printing stream info to stderr.
    let output = Command::new(&bin)
        .arg("-hide_banner")
        .arg("-i")
        .arg(file_path)
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .output()
        .await?;

    let stderr = String::from_utf8_lossy(&output.stderr);
    Ok(parse_ffmpeg_probe(&stderr))
}

fn parse_ffmpeg_probe(stderr: &str) -> Vec<MediaInfo> {
    static STREAM_RE: OnceLock<Regex> = OnceLock::new();
    let re = STREAM_RE.get_or_init(|| {
        Regex::new(r"Stream #(\d+:\d+)(?:\[0x[0-9a-fA-F]+\])?(?:\(([^)]+)\))?: (Video|Audio|Subtitle): ([^,\r\n]+)(.*)").unwrap()
    });

    let mut infos = Vec::new();
    for line in stderr.lines() {
        if let Some(caps) = re.captures(line) {
            let id = caps.get(1).map(|m| m.as_str().to_string());
            let kind_str = caps.get(3).map(|m| m.as_str()).unwrap_or("");
            let format = caps.get(4).map(|m| m.as_str().trim().to_string());
            let rest = caps.get(5).map(|m| m.as_str()).unwrap_or("");

            let media_type = match kind_str {
                "Video" => Some(MediaType::Video),
                "Audio" => Some(MediaType::Audio),
                "Subtitle" => Some(MediaType::Subtitles),
                _ => None,
            };

            let resolution = rest
                .split(',')
                .map(str::trim)
                .find(|part| {
                    part.split_once('x').is_some_and(|(w, h)| {
                        w.chars().all(|c| c.is_ascii_digit())
                            && h.split_whitespace()
                                .next()
                                .is_some_and(|digits| digits.chars().all(|c| c.is_ascii_digit()))
                    })
                })
                .and_then(|part| part.split_whitespace().next())
                .map(ToString::to_string);

            let fps = rest
                .split(',')
                .map(str::trim)
                .find(|part| part.ends_with(" fps"))
                .map(|part| part.trim_end_matches(" fps").to_string());

            let lower = line.to_ascii_lowercase();
            let hdr = lower.contains("bt2020")
                || lower.contains("smpte2084")
                || lower.contains("arib-std-b67");
            let dolby_vision =
                lower.contains("dvhe") || lower.contains("dvh1") || lower.contains("dolby vision");

            infos.push(MediaInfo {
                id,
                format,
                format_info: Some(rest.trim().to_string()),
                bitrate: None,
                media_type,
                resolution,
                fps,
                hdr,
                dolby_vision,
            });
        }
    }

    infos
}

/// Losslessly muxes downloaded audio, video, and subtitle tracks into a single container.
pub async fn mux_tracks(tracks: &[OutputFile], options: &MuxOptions) -> Result<()> {
    if tracks.is_empty() {
        return Err(M3u8dlError::NoStreamsFound);
    }

    let bin = find_binary(options.ffmpeg_path.as_deref(), "ffmpeg")?;
    let mut cmd = Command::new(&bin);
    cmd.arg("-y")
        .arg("-loglevel")
        .arg("warning")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    for track in tracks {
        cmd.arg("-i").arg(&track.file_path);
    }

    for i in 0..tracks.len() {
        cmd.arg("-map").arg(format!("{i}"));
    }

    cmd.arg("-c").arg("copy");

    // MKV requires WebVTT/SRT subtitles rather than raw mov_text; MP4 uses mov_text for text subs.
    let has_subs = tracks.iter().any(|t| {
        t.file_path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|ext| matches!(ext.to_ascii_lowercase().as_str(), "vtt" | "srt" | "ttml"))
    });
    if has_subs {
        match options.format {
            MuxFormat::Mp4 => {
                cmd.arg("-c:s").arg("mov_text");
            }
            MuxFormat::Mkv => {
                cmd.arg("-c:s").arg("srt");
            }
            MuxFormat::Ts => {}
        }
    }

    let mut global_out_idx = 0usize;
    let mut audio_out_idx = 0usize;

    for track in tracks {
        let infos = probe_media_info(options.ffmpeg_path.as_deref(), &track.file_path)
            .await
            .unwrap_or_default();

        for info in &infos {
            if info.media_type == Some(MediaType::Audio) {
                let is_aac = info
                    .format
                    .as_deref()
                    .is_some_and(|f| f.to_ascii_lowercase().starts_with("aac"));

                if options.apply_aac_bsf && options.format == MuxFormat::Mp4 && is_aac {
                    cmd.arg(format!("-bsf:a:{audio_out_idx}"))
                        .arg("aac_adtstoasc");
                }
                audio_out_idx += 1;
            }

            if let Some(lang) = &track.lang_code {
                cmd.arg(format!("-metadata:s:{global_out_idx}"))
                    .arg(format!("language={lang}"));
            }
            if let Some(desc) = &track.description {
                cmd.arg(format!("-metadata:s:{global_out_idx}"))
                    .arg(format!("title={desc}"));
            }
            global_out_idx += 1;
        }
    }

    cmd.arg(&options.output_path);

    let output = cmd.output().await?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(M3u8dlError::ExternalTool {
            tool: "ffmpeg".into(),
            message: stderr.trim().to_string(),
        });
    }

    Ok(())
}

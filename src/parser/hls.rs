use crate::common::crypto::parse_hex_bytes;
use crate::common::entity::{
    ByteRange, EncryptInfo, EncryptMethod, ExtractorContext, MediaPart, MediaSegment, MediaType,
    Playlist, StreamSpec,
};
use crate::common::http::HttpClient;
use crate::common::util::combine_url;
use crate::error::{M3u8dlError, Result};
use crate::parser::extractor::StreamExtractor;
use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;

pub struct HlsExtractor {
    context: ExtractorContext,
    http: HttpClient,
    /// Pre-supplied CLI decryption keys keyed by lowercase KID or default `"*"`.
    custom_keys: HashMap<String, Vec<u8>>,
}

impl HlsExtractor {
    pub fn new(
        context: ExtractorContext,
        http: HttpClient,
        custom_keys: HashMap<String, Vec<u8>>,
    ) -> Self {
        Self {
            context,
            http,
            custom_keys,
        }
    }

    fn parse_master_playlist(&self, content: &str, base_url: &str) -> Result<Vec<StreamSpec>> {
        let mut streams = Vec::new();
        let mut pending_stream_inf: Option<HashMap<String, String>> = None;

        for raw_line in content.lines() {
            let line = raw_line.trim();
            if line.is_empty() {
                continue;
            }

            if let Some(rest) = line.strip_prefix("#EXT-X-MEDIA:") {
                let attrs = parse_attributes(rest);
                let Some(uri) = attrs.get("URI") else {
                    // Muxed audio/subtitles without a separate URI belong to the main video variant.
                    continue;
                };

                let media_type = match attrs.get("TYPE").map(|s| s.as_str()) {
                    Some("AUDIO") => Some(MediaType::Audio),
                    Some("SUBTITLES") => Some(MediaType::Subtitles),
                    Some("CLOSED-CAPTIONS") => Some(MediaType::ClosedCaptions),
                    Some("VIDEO") => Some(MediaType::Video),
                    _ => None,
                };

                let resolved_url = combine_url(base_url, uri)?;
                let extension = infer_hls_extension(&resolved_url, media_type, None);

                streams.push(StreamSpec {
                    media_type,
                    group_id: attrs.get("GROUP-ID").cloned(),
                    language: attrs.get("LANGUAGE").cloned(),
                    name: attrs.get("NAME").cloned(),
                    default: attrs.get("DEFAULT").map(|v| v == "YES"),
                    autoselect: attrs.get("AUTOSELECT").map(|v| v == "YES"),
                    characteristics: attrs.get("CHARACTERISTICS").cloned(),
                    bandwidth: None,
                    codecs: None,
                    resolution: None,
                    frame_rate: None,
                    channels: attrs.get("CHANNELS").cloned(),
                    extension,
                    url: resolved_url.clone(),
                    original_url: resolved_url,
                    playlist: None,
                    period_id: None,
                });
            } else if let Some(rest) = line.strip_prefix("#EXT-X-STREAM-INF:") {
                pending_stream_inf = Some(parse_attributes(rest));
            } else if line.starts_with("#EXT-X-I-FRAME-STREAM-INF:") {
                // Skip I-frame trick-play playlists to match N_m3u8DL-RE stream selection.
                continue;
            } else if !line.starts_with('#')
                && let Some(attrs) = pending_stream_inf.take()
            {
                let resolved_url = combine_url(base_url, line)?;
                let codecs = attrs.get("CODECS").cloned();
                let resolution = attrs.get("RESOLUTION").cloned();
                let media_type = infer_variant_media_type(codecs.as_deref(), resolution.as_deref());
                let extension = infer_hls_extension(&resolved_url, media_type, codecs.as_deref());

                streams.push(StreamSpec {
                    media_type,
                    group_id: attrs.get("AUDIO").cloned(),
                    language: None,
                    name: attrs.get("NAME").cloned(),
                    default: None,
                    autoselect: None,
                    characteristics: None,
                    bandwidth: attrs.get("BANDWIDTH").and_then(|v| v.parse().ok()),
                    codecs,
                    resolution,
                    frame_rate: attrs.get("FRAME-RATE").and_then(|v| v.parse().ok()),
                    channels: None,
                    extension,
                    url: resolved_url.clone(),
                    original_url: resolved_url,
                    playlist: None,
                    period_id: None,
                });
            }
        }

        Ok(streams)
    }

    async fn parse_media_playlist(&self, content: &str, base_url: &str) -> Result<Playlist> {
        let mut target_duration = 5.0_f64;
        let mut media_sequence = 0_u64;
        let mut is_live = true;
        let mut current_encrypt = EncryptInfo::default();
        let mut key_cache: HashMap<String, Vec<u8>> = HashMap::new();

        let mut media_init: Option<MediaSegment> = None;
        let mut media_parts: Vec<MediaPart> = vec![MediaPart::default()];
        let mut pending_duration: Option<f64> = None;
        let mut pending_title: Option<String> = None;
        let mut pending_byte_range: Option<ByteRange> = None;
        let mut last_byte_range_end: u64 = 0;
        let mut pending_discontinuity = false;
        let mut seg_index = 0_u64;
        let mut total_duration = 0.0_f64;

        for raw_line in content.lines() {
            let line = raw_line.trim();
            if line.is_empty() {
                continue;
            }

            if let Some(rest) = line.strip_prefix("#EXT-X-TARGETDURATION:") {
                if let Ok(val) = rest.trim().parse::<f64>() {
                    target_duration = val;
                }
            } else if let Some(rest) = line.strip_prefix("#EXT-X-MEDIA-SEQUENCE:") {
                if let Ok(val) = rest.trim().parse::<u64>() {
                    media_sequence = val;
                    seg_index = val;
                }
            } else if line.starts_with("#EXT-X-ENDLIST") {
                is_live = false;
            } else if line.starts_with("#EXT-X-DISCONTINUITY")
                && !line.starts_with("#EXT-X-DISCONTINUITY-SEQUENCE")
            {
                pending_discontinuity = true;
                if !media_parts
                    .last()
                    .is_none_or(|p| p.media_segments.is_empty())
                {
                    media_parts.push(MediaPart::default());
                }
            } else if let Some(rest) = line.strip_prefix("#EXT-X-KEY:") {
                current_encrypt = self.parse_ext_x_key(rest, base_url, &mut key_cache).await?;
            } else if let Some(rest) = line.strip_prefix("#EXT-X-MAP:") {
                let attrs = parse_attributes(rest);
                if let Some(uri) = attrs.get("URI") {
                    let resolved_url = combine_url(base_url, uri)?;
                    let byte_range = attrs
                        .get("BYTERANGE")
                        .and_then(|br| parse_byte_range(br, 0));

                    media_init = Some(MediaSegment {
                        index: 0,
                        duration: 0.0,
                        url: resolved_url,
                        title: None,
                        byte_range,
                        encrypt_info: current_encrypt.clone(),
                        is_discontinuity: false,
                        downloaded_bytes: None,
                    });
                }
            } else if let Some(rest) = line.strip_prefix("#EXT-X-BYTERANGE:") {
                pending_byte_range = parse_byte_range(rest.trim(), last_byte_range_end);
                if let Some(br) = pending_byte_range {
                    last_byte_range_end = br.start + br.length;
                }
            } else if let Some(rest) = line.strip_prefix("#EXTINF:") {
                let (dur_str, title_str) = rest.split_once(',').unwrap_or((rest, ""));
                pending_duration = dur_str.trim().parse::<f64>().ok();
                let title = title_str.trim();
                pending_title = if title.is_empty() {
                    None
                } else {
                    Some(title.to_string())
                };
            } else if !line.starts_with('#') {
                let duration = pending_duration.take().unwrap_or(0.0);
                let resolved_url = combine_url(base_url, line)?;
                total_duration += duration;

                let segment = MediaSegment {
                    index: seg_index,
                    duration,
                    url: resolved_url,
                    title: pending_title.take(),
                    byte_range: pending_byte_range.take(),
                    encrypt_info: current_encrypt.clone(),
                    is_discontinuity: pending_discontinuity,
                    downloaded_bytes: None,
                };

                pending_discontinuity = false;
                seg_index += 1;
                if let Some(part) = media_parts.last_mut() {
                    part.media_segments.push(segment);
                }
            }
        }

        // Drop trailing empty part if a discontinuity marker appeared at the very end of the file.
        if media_parts.len() > 1
            && media_parts
                .last()
                .is_some_and(|p| p.media_segments.is_empty())
        {
            media_parts.pop();
        }

        let _ = media_sequence;
        Ok(Playlist {
            url: base_url.to_string(),
            is_live,
            refresh_interval: (target_duration / 2.0).max(1.0),
            total_duration,
            media_init,
            media_parts,
        })
    }

    async fn parse_ext_x_key(
        &self,
        attr_str: &str,
        base_url: &str,
        key_cache: &mut HashMap<String, Vec<u8>>,
    ) -> Result<EncryptInfo> {
        let attrs = parse_attributes(attr_str);
        let method = match attrs.get("METHOD").map(|s| s.as_str()) {
            None | Some("NONE") => EncryptMethod::None,
            Some("AES-128") => EncryptMethod::Aes128,
            Some("AES-128-ECB") => EncryptMethod::Aes128Ecb,
            Some("SAMPLE-AES") => EncryptMethod::SampleAes,
            Some("SAMPLE-AES-CTR") | Some("SAMPLE-AES-CENC") => EncryptMethod::SampleAesCtr,
            Some("CHACHA20") => EncryptMethod::Chacha20,
            Some(_) => EncryptMethod::Unknown,
        };

        if method == EncryptMethod::None {
            return Ok(EncryptInfo::default());
        }

        let iv = match attrs.get("IV") {
            Some(iv_str) => Some(parse_hex_bytes(iv_str)?),
            None => None,
        };

        let kid = attrs.get("KEYID").map(|k| {
            k.trim_start_matches("0x")
                .trim_start_matches("0X")
                .to_lowercase()
        });

        let key_uri = match attrs.get("URI") {
            Some(u) => Some(combine_url(base_url, u)?),
            None => None,
        };

        let key = if let Some(custom) = kid
            .as_ref()
            .and_then(|k| self.custom_keys.get(k))
            .or_else(|| self.custom_keys.get("*"))
        {
            Some(custom.clone())
        } else if let Some(uri) = &key_uri {
            Some(self.fetch_key(uri, key_cache).await?)
        } else {
            None
        };

        Ok(EncryptInfo {
            method,
            key,
            iv,
            key_uri,
            kid,
        })
    }

    async fn fetch_key(
        &self,
        uri: &str,
        key_cache: &mut HashMap<String, Vec<u8>>,
    ) -> Result<Vec<u8>> {
        if let Some(cached) = key_cache.get(uri) {
            return Ok(cached.clone());
        }

        let key_bytes = if let Some(b64_data) = uri.strip_prefix("data:text/plain;base64,") {
            BASE64
                .decode(b64_data.trim())
                .map_err(|e| M3u8dlError::Crypto(format!("Invalid base64 key URI: {e}")))?
        } else if let Some((_, payload)) = uri
            .strip_prefix("data:")
            .and_then(|s| s.split_once(";base64,"))
        {
            BASE64
                .decode(payload.trim())
                .map_err(|e| M3u8dlError::Crypto(format!("Invalid data key URI: {e}")))?
        } else {
            self.http.get_bytes(uri, None).await?
        };

        key_cache.insert(uri.to_string(), key_bytes.clone());
        Ok(key_bytes)
    }
}

impl StreamExtractor for HlsExtractor {
    fn extract_streams<'a>(
        &'a self,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<StreamSpec>>> + Send + 'a>> {
        Box::pin(async move {
            let content = &self.context.raw_content;
            let base_url = &self.context.base_url;

            if content.contains("#EXT-X-STREAM-INF") || content.contains("#EXT-X-MEDIA") {
                self.parse_master_playlist(content, base_url)
            } else {
                let playlist = self.parse_media_playlist(content, base_url).await?;
                let extension = if playlist.media_init.is_some() {
                    Some("mp4".to_string())
                } else {
                    Some("ts".to_string())
                };

                Ok(vec![StreamSpec {
                    media_type: Some(MediaType::Video),
                    group_id: None,
                    language: None,
                    name: None,
                    default: Some(true),
                    autoselect: Some(true),
                    characteristics: None,
                    bandwidth: None,
                    codecs: None,
                    resolution: None,
                    frame_rate: None,
                    channels: None,
                    extension,
                    url: base_url.clone(),
                    original_url: base_url.clone(),
                    playlist: Some(playlist),
                    period_id: None,
                }])
            }
        })
    }

    fn fetch_play_list<'a>(
        &'a self,
        stream: &'a mut StreamSpec,
    ) -> Pin<Box<dyn Future<Output = Result<()>> + Send + 'a>> {
        Box::pin(async move {
            let (raw, final_url) = self.http.get_text(&stream.url).await?;
            stream.url = final_url.clone();
            let playlist = self.parse_media_playlist(&raw, &final_url).await?;
            if playlist.media_init.is_some() && stream.media_type != Some(MediaType::Subtitles) {
                stream.extension = Some(if stream.media_type == Some(MediaType::Audio) {
                    "m4a".to_string()
                } else {
                    "mp4".to_string()
                });
            }
            stream.playlist = Some(playlist);
            Ok(())
        })
    }
}

/// Parses comma-separated `KEY=VALUE` HLS attribute lists without splitting inside quoted strings.
fn parse_attributes(input: &str) -> HashMap<String, String> {
    let mut map = HashMap::new();
    let mut key = String::new();
    let mut val = String::new();
    let mut in_quotes = false;
    let mut reading_key = true;

    for ch in input.chars() {
        match ch {
            '"' => in_quotes = !in_quotes,
            '=' if !in_quotes && reading_key => reading_key = false,
            ',' if !in_quotes => {
                if !key.trim().is_empty() {
                    map.insert(key.trim().to_string(), val.trim().to_string());
                }
                key.clear();
                val.clear();
                reading_key = true;
            }
            _ => {
                if reading_key {
                    key.push(ch);
                } else {
                    val.push(ch);
                }
            }
        }
    }

    if !key.trim().is_empty() {
        map.insert(key.trim().to_string(), val.trim().to_string());
    }

    map
}

fn parse_byte_range(input: &str, default_start: u64) -> Option<ByteRange> {
    let clean = input.trim().trim_matches('"');
    if let Some((len_str, start_str)) = clean.split_once('@') {
        Some(ByteRange {
            length: len_str.parse().ok()?,
            start: start_str.parse().ok()?,
        })
    } else {
        Some(ByteRange {
            length: clean.parse().ok()?,
            start: default_start,
        })
    }
}

fn infer_variant_media_type(codecs: Option<&str>, resolution: Option<&str>) -> Option<MediaType> {
    if resolution.is_some() {
        return Some(MediaType::Video);
    }
    if let Some(c) = codecs {
        let lower = c.to_lowercase();
        let has_video = lower.contains("avc1")
            || lower.contains("hvc1")
            || lower.contains("hev1")
            || lower.contains("vp09")
            || lower.contains("av01");
        if !has_video
            && (lower.contains("mp4a")
                || lower.contains("ac-3")
                || lower.contains("ec-3")
                || lower.contains("opus")
                || lower.contains("flac"))
        {
            return Some(MediaType::Audio);
        }
    }
    Some(MediaType::Video)
}

fn infer_hls_extension(
    url: &str,
    media_type: Option<MediaType>,
    codecs: Option<&str>,
) -> Option<String> {
    if media_type == Some(MediaType::Subtitles) {
        return Some(if url.contains(".ttml") { "ttml" } else { "vtt" }.to_string());
    }
    if media_type == Some(MediaType::Audio) {
        return Some("m4a".to_string());
    }
    if let Some(c) = codecs
        && (c.contains("hvc1") || c.contains("hev1") || c.contains("av01"))
    {
        return Some("mp4".to_string());
    }
    Some("ts".to_string())
}

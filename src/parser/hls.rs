use crate::common::crypto::parse_hex_bytes;
use crate::common::entity::{
    ByteRange, EncryptInfo, EncryptMethod, ExtractorContext, ExtractorType, MediaPart,
    MediaSegment, MediaType, Playlist, StreamSpec,
};
use crate::common::http::HttpClient;
use crate::common::util::combine_url;
use crate::error::{M3u8dlError, Result};
use crate::parser::extractor::{ExtractorOptions, StreamExtractor};
use async_trait::async_trait;
use base64::Engine;
use std::collections::HashMap;

pub struct HlsExtractor {
    http: HttpClient,
    options: ExtractorOptions,
}

impl HlsExtractor {
    pub fn new(http: HttpClient, options: ExtractorOptions) -> Self {
        Self { http, options }
    }

    pub async fn parse_manifest(&self, content: &str, base_url: &str) -> Result<Vec<StreamSpec>> {
        let cleaned = content.trim_start_matches('\u{feff}');
        if cleaned.contains("#EXT-X-STREAM-INF") || cleaned.contains("#EXT-X-I-FRAME-STREAM-INF") {
            self.parse_master_playlist(cleaned, base_url)
        } else {
            let playlist = self.parse_media_playlist(cleaned, base_url).await?;
            let ext = infer_segment_extension(&playlist);
            Ok(vec![StreamSpec {
                media_type: None,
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
                extension: Some(ext),
                url: base_url.to_string(),
                original_url: base_url.to_string(),
                playlist: Some(playlist),
                period_id: None,
            }])
        }
    }

    fn parse_master_playlist(&self, content: &str, base_url: &str) -> Result<Vec<StreamSpec>> {
        let mut streams = Vec::new();
        let mut pending_stream_attrs: Option<HashMap<String, String>> = None;

        for raw_line in content.lines() {
            let line = raw_line.trim();
            if line.is_empty() {
                continue;
            }

            if let Some(rest) = line.strip_prefix("#EXT-X-MEDIA:") {
                let attrs = parse_tag_attributes(rest);
                let media_type = match attrs.get("TYPE").map(String::as_str) {
                    Some("AUDIO") => Some(MediaType::Audio),
                    Some("SUBTITLES") => Some(MediaType::Subtitles),
                    Some("CLOSED-CAPTIONS") => Some(MediaType::ClosedCaptions),
                    Some("VIDEO") => Some(MediaType::Video),
                    _ => None,
                };

                if let Some(uri) = attrs.get("URI") {
                    let resolved = combine_url(base_url, uri)?;
                    let extension = match media_type {
                        Some(MediaType::Subtitles) => Some("vtt".to_string()),
                        Some(MediaType::Audio) => Some("m4a".to_string()),
                        _ => Some("ts".to_string()),
                    };

                    streams.push(StreamSpec {
                        media_type,
                        group_id: attrs.get("GROUP-ID").cloned(),
                        language: attrs.get("LANGUAGE").cloned(),
                        name: attrs.get("NAME").cloned(),
                        default: attrs.get("DEFAULT").map(|v| v.eq_ignore_ascii_case("YES")),
                        autoselect: attrs
                            .get("AUTOSELECT")
                            .map(|v| v.eq_ignore_ascii_case("YES")),
                        characteristics: attrs.get("CHARACTERISTICS").cloned(),
                        bandwidth: None,
                        codecs: None,
                        resolution: None,
                        frame_rate: None,
                        channels: attrs.get("CHANNELS").cloned(),
                        extension,
                        url: resolved.clone(),
                        original_url: resolved,
                        playlist: None,
                        period_id: None,
                    });
                }
            } else if let Some(rest) = line.strip_prefix("#EXT-X-STREAM-INF:") {
                pending_stream_attrs = Some(parse_tag_attributes(rest));
            } else if !line.starts_with('#') {
                if let Some(attrs) = pending_stream_attrs.take() {
                    let resolved = combine_url(base_url, line)?;
                    let bandwidth = attrs
                        .get("AVERAGE-BANDWIDTH")
                        .or_else(|| attrs.get("BANDWIDTH"))
                        .and_then(|v| v.parse::<u64>().ok());
                    let frame_rate = attrs.get("FRAME-RATE").and_then(|v| v.parse::<f64>().ok());

                    streams.push(StreamSpec {
                        media_type: Some(MediaType::Video),
                        group_id: None,
                        language: None,
                        name: None,
                        default: None,
                        autoselect: None,
                        characteristics: None,
                        bandwidth,
                        codecs: attrs.get("CODECS").cloned(),
                        resolution: attrs.get("RESOLUTION").cloned(),
                        frame_rate,
                        channels: None,
                        extension: Some("ts".to_string()),
                        url: resolved.clone(),
                        original_url: resolved,
                        playlist: None,
                        period_id: None,
                    });
                }
            }
        }

        Ok(streams)
    }

    async fn parse_media_playlist(&self, content: &str, base_url: &str) -> Result<Playlist> {
        let mut target_duration: f64 = 5.0;
        let mut media_sequence: u64 = 0;
        let mut is_live = true;
        let mut media_init: Option<MediaSegment> = None;
        let mut current_encrypt = self.initial_custom_encrypt();
        let mut next_byte_range: Option<ByteRange> = None;
        let mut last_byte_end: u64 = 0;
        let mut pending_duration: Option<f64> = None;
        let mut pending_title: Option<String> = None;
        let mut pending_discontinuity = false;

        let mut parts: Vec<MediaPart> = vec![MediaPart::default()];
        let mut key_cache: HashMap<String, Vec<u8>> = HashMap::new();

        for raw_line in content.lines() {
            let line = raw_line.trim();
            if line.is_empty() {
                continue;
            }

            if let Some(val) = line.strip_prefix("#EXT-X-TARGETDURATION:") {
                if let Ok(td) = val.trim().parse::<f64>() {
                    target_duration = td;
                }
            } else if let Some(val) = line.strip_prefix("#EXT-X-MEDIA-SEQUENCE:") {
                if let Ok(seq) = val.trim().parse::<u64>() {
                    media_sequence = seq;
                }
            } else if line == "#EXT-X-ENDLIST" {
                is_live = false;
            } else if line == "#EXT-X-DISCONTINUITY" {
                pending_discontinuity = true;
                if !parts.last().is_none_or(|p| p.media_segments.is_empty()) {
                    parts.push(MediaPart::default());
                }
            } else if let Some(rest) = line.strip_prefix("#EXT-X-MAP:") {
                let attrs = parse_tag_attributes(rest);
                if let Some(uri) = attrs.get("URI") {
                    let resolved = combine_url(base_url, uri)?;
                    let byte_range = attrs
                        .get("BYTERANGE")
                        .and_then(|br| parse_byte_range(br, 0));
                    media_init = Some(MediaSegment {
                        index: 0,
                        duration: 0.0,
                        url: resolved,
                        title: None,
                        byte_range,
                        encrypt_info: current_encrypt.clone(),
                        is_discontinuity: false,
                        downloaded_bytes: None,
                    });
                }
            } else if let Some(rest) = line.strip_prefix("#EXT-X-KEY:") {
                if self.options.custom_key.is_none() {
                    current_encrypt = self
                        .resolve_ext_x_key(rest, base_url, &mut key_cache)
                        .await?;
                }
            } else if let Some(rest) = line.strip_prefix("#EXT-X-BYTERANGE:") {
                next_byte_range = parse_byte_range(rest.trim(), last_byte_end);
            } else if let Some(rest) = line.strip_prefix("#EXTINF:") {
                let (dur_str, title_str) = rest.split_once(',').unwrap_or((rest, ""));
                pending_duration = dur_str.trim().parse::<f64>().ok();
                let t = title_str.trim();
                pending_title = if t.is_empty() {
                    None
                } else {
                    Some(t.to_string())
                };
            } else if !line.starts_with('#') {
                let duration = pending_duration.take().unwrap_or(0.0);
                let title = pending_title.take();
                let byte_range = next_byte_range.take();
                if let Some(br) = byte_range {
                    last_byte_end = br.start + br.length;
                }

                let resolved_url = combine_url(base_url, line)?;
                let is_ad = self
                    .options
                    .ad_keywords
                    .iter()
                    .any(|kw| !kw.is_empty() && resolved_url.contains(kw));

                let seg_idx = media_sequence;
                media_sequence += 1;

                if is_ad {
                    pending_discontinuity = false;
                    continue;
                }

                let seg = MediaSegment {
                    index: seg_idx,
                    duration,
                    url: resolved_url,
                    title,
                    byte_range,
                    encrypt_info: current_encrypt.clone(),
                    is_discontinuity: pending_discontinuity,
                    downloaded_bytes: None,
                };
                pending_discontinuity = false;

                if let Some(part) = parts.last_mut() {
                    part.media_segments.push(seg);
                }
            }
        }

        parts.retain(|p| !p.media_segments.is_empty());
        let total_duration = parts
            .iter()
            .flat_map(|p| p.media_segments.iter())
            .map(|s| s.duration)
            .sum();

        Ok(Playlist {
            url: base_url.to_string(),
            is_live,
            refresh_interval: (target_duration / 2.0).max(1.0),
            total_duration,
            media_init,
            media_parts: parts,
        })
    }

    fn initial_custom_encrypt(&self) -> EncryptInfo {
        if let Some(key) = &self.options.custom_key {
            let method = match self.options.custom_method.as_deref() {
                Some(m) if m.eq_ignore_ascii_case("AES-128-ECB") => EncryptMethod::Aes128Ecb,
                Some(m) if m.eq_ignore_ascii_case("CHACHA20") => EncryptMethod::Chacha20,
                _ => EncryptMethod::Aes128,
            };
            EncryptInfo {
                method,
                key: Some(key.clone()),
                iv: self.options.custom_iv.clone(),
                key_uri: None,
                kid: None,
            }
        } else {
            EncryptInfo::default()
        }
    }

    async fn resolve_ext_x_key(
        &self,
        raw_attrs: &str,
        base_url: &str,
        cache: &mut HashMap<String, Vec<u8>>,
    ) -> Result<EncryptInfo> {
        let attrs = parse_tag_attributes(raw_attrs);
        let method = match attrs.get("METHOD").map(String::as_str) {
            Some("NONE") | None => return Ok(EncryptInfo::default()),
            Some("AES-128") => EncryptMethod::Aes128,
            Some("AES-128-ECB") => EncryptMethod::Aes128Ecb,
            Some("SAMPLE-AES") => EncryptMethod::SampleAes,
            Some("SAMPLE-AES-CTR") => EncryptMethod::SampleAesCtr,
            _ => EncryptMethod::Unknown,
        };

        let iv = match attrs.get("IV") {
            Some(iv_hex) => Some(parse_hex_bytes(iv_hex)?),
            None => None,
        };

        let mut key_bytes = None;
        let mut resolved_uri = None;

        if let Some(uri) = attrs.get("URI") {
            let full_uri = combine_url(base_url, uri)?;
            resolved_uri = Some(full_uri.clone());

            if let Some(cached) = cache.get(&full_uri) {
                key_bytes = Some(cached.clone());
            } else if let Some(b64_part) = full_uri.split_once(";base64,").map(|(_, d)| d) {
                let decoded = base64::engine::general_purpose::STANDARD
                    .decode(b64_part.trim())
                    .map_err(|e| M3u8dlError::Crypto(format!("Invalid base64 key URI: {e}")))?;
                cache.insert(full_uri, decoded.clone());
                key_bytes = Some(decoded);
            } else if full_uri.starts_with("http://") || full_uri.starts_with("https://") {
                let fetched = self.http.get_bytes(&full_uri, None).await?;
                cache.insert(full_uri, fetched.clone());
                key_bytes = Some(fetched);
            }
        }

        Ok(EncryptInfo {
            method,
            key: key_bytes,
            iv,
            key_uri: resolved_uri,
            kid: None,
        })
    }
}

#[async_trait]
impl StreamExtractor for HlsExtractor {
    fn extractor_type(&self) -> ExtractorType {
        ExtractorType::Hls
    }

    async fn extract_streams(&self, ctx: &ExtractorContext) -> Result<Vec<StreamSpec>> {
        self.parse_manifest(&ctx.raw_content, &ctx.base_url).await
    }

    async fn fetch_playlist(&self, spec: &mut StreamSpec) -> Result<Playlist> {
        if let Some(existing) = &spec.playlist {
            if !existing.is_live && !existing.media_parts.is_empty() {
                return Ok(existing.clone());
            }
        }

        let (raw, final_url) = self.http.get_text(&spec.url).await?;
        let base_url = self.options.base_url_override.clone().unwrap_or(final_url);
        let parsed = self.parse_manifest(&raw, &base_url).await?;
        let playlist = parsed
            .into_iter()
            .find_map(|s| s.playlist)
            .ok_or(M3u8dlError::NoStreamsFound)?;

        spec.playlist = Some(playlist.clone());
        Ok(playlist)
    }
}

fn parse_tag_attributes(input: &str) -> HashMap<String, String> {
    let mut map = HashMap::new();
    let mut key = String::new();
    let mut val = String::new();
    let mut in_quotes = false;
    let mut reading_val = false;

    for ch in input.chars() {
        match ch {
            '"' => in_quotes = !in_quotes,
            '=' if !in_quotes && !reading_val => reading_val = true,
            ',' if !in_quotes => {
                if !key.is_empty() {
                    map.insert(key.trim().to_string(), val.trim().to_string());
                }
                key.clear();
                val.clear();
                reading_val = false;
            }
            _ => {
                if reading_val {
                    val.push(ch);
                } else {
                    key.push(ch);
                }
            }
        }
    }

    if !key.is_empty() {
        map.insert(key.trim().to_string(), val.trim().to_string());
    }
    map
}

fn parse_byte_range(raw: &str, default_start: u64) -> Option<ByteRange> {
    let trimmed = raw.trim().trim_matches('"');
    if let Some((len_str, start_str)) = trimmed.split_once('@') {
        Some(ByteRange {
            start: start_str.parse().ok()?,
            length: len_str.parse().ok()?,
        })
    } else {
        Some(ByteRange {
            start: default_start,
            length: trimmed.parse().ok()?,
        })
    }
}

fn infer_segment_extension(playlist: &Playlist) -> String {
    let sample_url = playlist
        .media_init
        .as_ref()
        .map(|s| s.url.as_str())
        .or_else(|| {
            playlist
                .media_parts
                .first()
                .and_then(|p| p.media_segments.first())
                .map(|s| s.url.as_str())
        })
        .unwrap_or("");

    let path = sample_url.split('?').next().unwrap_or(sample_url);
    if path.ends_with(".m4s") || path.ends_with(".mp4") {
        "mp4".to_string()
    } else if path.ends_with(".m4a") {
        "m4a".to_string()
    } else if path.ends_with(".vtt") {
        "vtt".to_string()
    } else {
        "ts".to_string()
    }
}

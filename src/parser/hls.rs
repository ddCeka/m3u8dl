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
        if cleaned.contains("#EXT-X-STREAM-INF") || cleaned.contains("#EXT-X-MEDIA") {
            self.parse_master_playlist(cleaned, base_url)
        } else {
            let playlist = self.parse_media_playlist(cleaned, base_url).await?;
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
                extension: Some(infer_hls_extension(&playlist)),
                url: base_url.to_string(),
                original_url: base_url.to_string(),
                playlist: Some(playlist),
                period_id: None,
            }])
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

            if let Some(attr_str) = line.strip_prefix("#EXT-X-MEDIA:") {
                let attrs = parse_attribute_list(attr_str);
                let Some(uri) = attrs.get("URI") else {
                    continue;
                };
                let resolved_url = combine_url(base_url, uri)?;
                let media_type = match attrs.get("TYPE").map(String::as_str) {
                    Some("AUDIO") => Some(MediaType::Audio),
                    Some("VIDEO") => Some(MediaType::Video),
                    Some("SUBTITLES") => Some(MediaType::Subtitles),
                    Some("CLOSED-CAPTIONS") => Some(MediaType::ClosedCaptions),
                    _ => None,
                };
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
            } else if let Some(attr_str) = line.strip_prefix("#EXT-X-STREAM-INF:") {
                pending_stream_inf = Some(parse_attribute_list(attr_str));
            } else if !line.starts_with('#') {
                if let Some(attrs) = pending_stream_inf.take() {
                    let resolved_url = combine_url(base_url, line)?;
                    let bandwidth = attrs
                        .get("BANDWIDTH")
                        .or_else(|| attrs.get("AVERAGE-BANDWIDTH"))
                        .and_then(|v| v.parse::<u64>().ok());
                    let frame_rate = attrs.get("FRAME-RATE").and_then(|v| v.parse::<f64>().ok());
                    let codecs = attrs.get("CODECS").cloned();

                    // Streams with `mp4a` or `ec-3` only and no resolution are audio-only variants.
                    let is_audio_only = attrs.get("RESOLUTION").is_none()
                        && codecs.as_deref().is_some_and(|c| {
                            !c.contains("avc")
                                && !c.contains("hvc")
                                && !c.contains("hev")
                                && !c.contains("vp9")
                                && !c.contains("av01")
                        });

                    let media_type = if is_audio_only {
                        Some(MediaType::Audio)
                    } else {
                        Some(MediaType::Video)
                    };

                    streams.push(StreamSpec {
                        media_type,
                        group_id: attrs.get("AUDIO").cloned(),
                        language: None,
                        name: attrs.get("NAME").cloned(),
                        default: None,
                        autoselect: None,
                        characteristics: None,
                        bandwidth,
                        codecs,
                        resolution: attrs.get("RESOLUTION").cloned(),
                        frame_rate,
                        channels: None,
                        extension: Some(if is_audio_only { "m4a" } else { "ts" }.to_string()),
                        url: resolved_url.clone(),
                        original_url: resolved_url,
                        playlist: None,
                        period_id: None,
                    });
                }
            }
        }

        Ok(streams)
    }

    async fn parse_media_playlist(&self, content: &str, base_url: &str) -> Result<Playlist> {
        let mut is_live = true;
        let mut refresh_interval = 5.0_f64;
        let mut media_sequence: u64 = 0;
        let mut current_encrypt = self.default_encrypt_info();
        let mut key_cache: HashMap<String, Vec<u8>> = HashMap::new();

        let mut media_init: Option<MediaSegment> = None;
        let mut parts: Vec<MediaPart> = Vec::new();
        let mut current_segments: Vec<MediaSegment> = Vec::new();

        let mut pending_duration: Option<f64> = None;
        let mut pending_title: Option<String> = None;
        let mut pending_byte_range: Option<ByteRange> = None;
        let mut last_range_end: u64 = 0;
        let mut next_is_discontinuity = false;

        for raw_line in content.lines() {
            let line = raw_line.trim();
            if line.is_empty() {
                continue;
            }

            if line == "#EXT-X-ENDLIST" {
                is_live = false;
            } else if let Some(val) = line.strip_prefix("#EXT-X-TARGETDURATION:") {
                if let Ok(td) = val.trim().parse::<f64>() {
                    refresh_interval = (td / 2.0).max(1.0);
                }
            } else if let Some(val) = line.strip_prefix("#EXT-X-MEDIA-SEQUENCE:") {
                if let Ok(seq) = val.trim().parse::<u64>() {
                    media_sequence = seq;
                }
            } else if line == "#EXT-X-DISCONTINUITY" {
                next_is_discontinuity = true;
                if !current_segments.is_empty() {
                    parts.push(MediaPart {
                        media_segments: std::mem::take(&mut current_segments),
                    });
                }
            } else if let Some(attr_str) = line.strip_prefix("#EXT-X-KEY:") {
                current_encrypt = self
                    .resolve_key_tag(attr_str, base_url, &mut key_cache)
                    .await?;
            } else if let Some(attr_str) = line.strip_prefix("#EXT-X-MAP:") {
                let attrs = parse_attribute_list(attr_str);
                if let Some(uri) = attrs.get("URI") {
                    let init_url = combine_url(base_url, uri)?;
                    let byte_range = attrs
                        .get("BYTERANGE")
                        .and_then(|br| parse_byte_range(br, 0));
                    media_init = Some(MediaSegment {
                        index: 0,
                        duration: 0.0,
                        url: init_url,
                        title: None,
                        byte_range,
                        encrypt_info: current_encrypt.clone(),
                        is_discontinuity: false,
                        downloaded_bytes: None,
                    });
                }
            } else if let Some(br_str) = line.strip_prefix("#EXT-X-BYTERANGE:") {
                if let Some(br) = parse_byte_range(br_str, last_range_end) {
                    last_range_end = br.start + br.length;
                    pending_byte_range = Some(br);
                }
            } else if let Some(inf) = line.strip_prefix("#EXTINF:") {
                let (dur_part, title_part) = inf.split_once(',').unwrap_or((inf, ""));
                pending_duration = dur_part.trim().parse::<f64>().ok();
                let trimmed_title = title_part.trim();
                pending_title = if trimmed_title.is_empty() {
                    None
                } else {
                    Some(trimmed_title.to_string())
                };
            } else if !line.starts_with('#') {
                let duration = pending_duration.take().unwrap_or(0.0);
                let title = pending_title.take();
                let byte_range = pending_byte_range.take();
                let seg_url = combine_url(base_url, line)?;

                let is_ad = self
                    .options
                    .ad_keywords
                    .iter()
                    .any(|kw| !kw.is_empty() && seg_url.contains(kw));

                if !is_ad {
                    current_segments.push(MediaSegment {
                        index: media_sequence,
                        duration,
                        url: seg_url,
                        title,
                        byte_range,
                        encrypt_info: current_encrypt.clone(),
                        is_discontinuity: next_is_discontinuity,
                        downloaded_bytes: None,
                    });
                }

                media_sequence += 1;
                next_is_discontinuity = false;
            }
        }

        if !current_segments.is_empty() {
            parts.push(MediaPart {
                media_segments: current_segments,
            });
        }

        let total_duration = parts
            .iter()
            .flat_map(|p| p.media_segments.iter())
            .map(|s| s.duration)
            .sum();

        Ok(Playlist {
            url: base_url.to_string(),
            is_live,
            refresh_interval,
            total_duration,
            media_init,
            media_parts: parts,
        })
    }

    fn default_encrypt_info(&self) -> EncryptInfo {
        if let Some(key) = &self.options.custom_key {
            let method = match self.options.custom_method.as_deref() {
                Some("AES-128-ECB") => EncryptMethod::Aes128Ecb,
                Some("CENC") => EncryptMethod::Cenc,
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

    async fn resolve_key_tag(
        &self,
        attr_str: &str,
        base_url: &str,
        key_cache: &mut HashMap<String, Vec<u8>>,
    ) -> Result<EncryptInfo> {
        let attrs = parse_attribute_list(attr_str);
        let method_raw = attrs.get("METHOD").map(String::as_str).unwrap_or("NONE");

        if method_raw == "NONE" {
            return Ok(EncryptInfo::default());
        }

        let method = if let Some(custom) = &self.options.custom_method {
            match custom.as_str() {
                "AES-128" => EncryptMethod::Aes128,
                "AES-128-ECB" => EncryptMethod::Aes128Ecb,
                "SAMPLE-AES" => EncryptMethod::SampleAes,
                "SAMPLE-AES-CTR" => EncryptMethod::SampleAesCtr,
                "CENC" => EncryptMethod::Cenc,
                _ => EncryptMethod::Unknown,
            }
        } else {
            match method_raw {
                "AES-128" => EncryptMethod::Aes128,
                "SAMPLE-AES" => EncryptMethod::SampleAes,
                "SAMPLE-AES-CTR" => EncryptMethod::SampleAesCtr,
                _ => EncryptMethod::Unknown,
            }
        };

        let iv = if let Some(custom_iv) = &self.options.custom_iv {
            Some(custom_iv.clone())
        } else if let Some(iv_hex) = attrs.get("IV") {
            Some(parse_hex_bytes(iv_hex)?)
        } else {
            None
        };

        let key_uri = attrs.get("URI").cloned();
        let key = if let Some(custom_key) = &self.options.custom_key {
            Some(custom_key.clone())
        } else if let Some(uri) = &key_uri {
            let resolved_uri = combine_url(base_url, uri)?;
            if let Some(cached) = key_cache.get(&resolved_uri) {
                Some(cached.clone())
            } else {
                let fetched = self.fetch_key_bytes(&resolved_uri).await?;
                key_cache.insert(resolved_uri, fetched.clone());
                Some(fetched)
            }
        } else {
            None
        };

        Ok(EncryptInfo {
            method,
            key,
            iv,
            key_uri,
            kid: None,
        })
    }

    async fn fetch_key_bytes(&self, uri: &str) -> Result<Vec<u8>> {
        if let Some(b64_part) = uri.strip_prefix("data:") {
            let (_, payload) = b64_part
                .split_once(";base64,")
                .ok_or_else(|| M3u8dlError::Crypto("Unsupported non-base64 key data URI".into()))?;
            use base64::Engine;
            return base64::engine::general_purpose::STANDARD
                .decode(payload.trim())
                .map_err(|e| M3u8dlError::Crypto(format!("Invalid base64 key URI: {e}")));
        }

        self.http.get_bytes(uri, None).await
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

/// Parses RFC 8216 `KEY=VALUE` attribute lists while respecting quoted values containing commas.
fn parse_attribute_list(input: &str) -> HashMap<String, String> {
    let mut map = HashMap::new();
    let mut key = String::new();
    let mut val = String::new();
    let mut in_key = true;
    let mut in_quotes = false;

    for ch in input.chars() {
        if in_key {
            if ch == '=' {
                in_key = false;
            } else {
                key.push(ch);
            }
        } else if ch == '"' {
            in_quotes = !in_quotes;
        } else if ch == ',' && !in_quotes {
            map.insert(key.trim().to_string(), val.trim().to_string());
            key.clear();
            val.clear();
            in_key = true;
        } else {
            val.push(ch);
        }
    }

    if !key.trim().is_empty() {
        map.insert(key.trim().to_string(), val.trim().to_string());
    }

    map
}

fn parse_byte_range(raw: &str, default_offset: u64) -> Option<ByteRange> {
    let trimmed = raw.trim().trim_matches('"');
    if let Some((len_str, offset_str)) = trimmed.split_once('@') {
        Some(ByteRange {
            start: offset_str.parse().ok()?,
            length: len_str.parse().ok()?,
        })
    } else {
        Some(ByteRange {
            start: default_offset,
            length: trimmed.parse().ok()?,
        })
    }
}

fn infer_hls_extension(playlist: &Playlist) -> String {
    if playlist.media_init.is_some() {
        return "mp4".to_string();
    }
    if let Some(first_seg) = playlist
        .media_parts
        .first()
        .and_then(|p| p.media_segments.first())
    {
        let path = first_seg.url.split('?').next().unwrap_or(&first_seg.url);
        if path.ends_with(".m4s") || path.ends_with(".mp4") {
            return "mp4".to_string();
        }
        if path.ends_with(".vtt") {
            return "vtt".to_string();
        }
        if path.ends_with(".aac") {
            return "aac".to_string();
        }
    }
    "ts".to_string()
}

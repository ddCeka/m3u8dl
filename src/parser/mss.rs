use crate::common::entity::{
    EncryptInfo, EncryptMethod, ExtractorContext, ExtractorType, MediaPart, MediaSegment,
    MediaType, Playlist, StreamSpec,
};
use crate::common::http::HttpClient;
use crate::common::util::combine_url;
use crate::error::{M3u8dlError, Result};
use crate::parser::extractor::{ExtractorOptions, StreamExtractor};
use async_trait::async_trait;
use quick_xml::Reader;
use quick_xml::events::{BytesStart, Event};
use std::collections::HashMap;

pub struct MssExtractor {
    http: HttpClient,
    options: ExtractorOptions,
}

impl MssExtractor {
    pub fn new(http: HttpClient, options: ExtractorOptions) -> Self {
        Self { http, options }
    }
}

#[async_trait]
impl StreamExtractor for MssExtractor {
    fn extractor_type(&self) -> ExtractorType {
        ExtractorType::Mss
    }

    async fn extract_streams(&self, ctx: &ExtractorContext) -> Result<Vec<StreamSpec>> {
        parse_ism(&ctx.raw_content, &ctx.base_url, &self.options)
    }

    async fn fetch_playlist(&self, spec: &mut StreamSpec) -> Result<Playlist> {
        if let Some(existing) = &spec.playlist {
            if !existing.is_live && !existing.media_parts.is_empty() {
                return Ok(existing.clone());
            }
        }

        let (xml, final_url) = self.http.get_text(&spec.url).await?;
        let base_url = self.options.base_url_override.clone().unwrap_or(final_url);
        let refreshed = parse_ism(&xml, &base_url, &self.options)?;

        let matched = refreshed
            .into_iter()
            .find(|s| {
                s.media_type == spec.media_type
                    && s.bandwidth == spec.bandwidth
                    && s.language == spec.language
                    && s.name == spec.name
            })
            .ok_or(M3u8dlError::NoStreamsFound)?;

        let playlist = matched.playlist.ok_or(M3u8dlError::NoStreamsFound)?;
        spec.playlist = Some(playlist.clone());
        Ok(playlist)
    }
}

#[derive(Debug, Clone)]
struct ChunkEntry {
    start_time: Option<u64>,
    duration: u64,
    repeat: i64,
}

#[derive(Debug, Clone, Default)]
struct QualityLevel {
    _index: usize,
    bitrate: Option<u64>,
    four_cc: Option<String>,
    _codec_private_data: Option<String>,
    max_width: Option<u32>,
    max_height: Option<u32>,
    channels: Option<String>,
    _sampling_rate: Option<u32>,
    custom_attributes: HashMap<String, String>,
}

#[derive(Debug, Clone, Default)]
struct StreamIndex {
    stream_type: String,
    subtype: Option<String>,
    name: Option<String>,
    language: Option<String>,
    url_template: String,
    time_scale: Option<u64>,
    quality_levels: Vec<QualityLevel>,
    chunks: Vec<ChunkEntry>,
}

pub fn parse_ism(
    xml: &str,
    manifest_url: &str,
    options: &ExtractorOptions,
) -> Result<Vec<StreamSpec>> {
    let mut reader = Reader::from_str(xml);
    reader.config_mut().trim_text(true);

    let mut is_live = false;
    // Smooth Streaming defaults to 10,000,000 ticks per second (100ns units) when omitted.
    let mut root_time_scale: u64 = 10_000_000;
    let mut total_duration_ticks: u64 = 0;
    let mut default_kid: Option<String> = None;

    let mut stream_indices: Vec<StreamIndex> = Vec::new();
    let mut current_stream: Option<StreamIndex> = None;
    let mut current_quality: Option<QualityLevel> = None;
    let mut in_protection_header = false;
    let mut protection_system_id = String::new();

    let mut buf = Vec::new();
    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(ref e)) => {
                let name = local_name(e.name().as_ref());
                match name.as_str() {
                    "SmoothStreamingMedia" => {
                        is_live = attr_str(e, "IsLive")
                            .map(|v| v.eq_ignore_ascii_case("true"))
                            .unwrap_or(false);
                        if let Some(ts) = attr_u64(e, "TimeScale") {
                            root_time_scale = ts;
                        }
                        if let Some(dur) = attr_u64(e, "Duration") {
                            total_duration_ticks = dur;
                        }
                    }
                    "ProtectionHeader" => {
                        in_protection_header = true;
                        protection_system_id = attr_str(e, "SystemID")
                            .unwrap_or_default()
                            .to_ascii_lowercase();
                    }
                    "StreamIndex" => {
                        let si = parse_stream_index_attrs(e);
                        current_stream = Some(si);
                    }
                    "QualityLevel" => {
                        let idx = current_stream
                            .as_ref()
                            .map(|s| s.quality_levels.len())
                            .unwrap_or(0);
                        current_quality = Some(parse_quality_level_attrs(e, idx));
                    }
                    "Attribute" => {
                        if let Some(ql) = current_quality.as_mut() {
                            if let (Some(k), Some(v)) = (attr_str(e, "Name"), attr_str(e, "Value"))
                            {
                                ql.custom_attributes.insert(k, v);
                            }
                        }
                    }
                    "c" => {
                        if let Some(si) = current_stream.as_mut() {
                            if let Some(chunk) = parse_chunk_attrs(e) {
                                si.chunks.push(chunk);
                            }
                        }
                    }
                    _ => {}
                }
            }
            Ok(Event::Empty(ref e)) => {
                let name = local_name(e.name().as_ref());
                match name.as_str() {
                    "QualityLevel" => {
                        if let Some(si) = current_stream.as_mut() {
                            let ql = parse_quality_level_attrs(e, si.quality_levels.len());
                            si.quality_levels.push(ql);
                        }
                    }
                    "Attribute" => {
                        if let Some(ql) = current_quality.as_mut() {
                            if let (Some(k), Some(v)) = (attr_str(e, "Name"), attr_str(e, "Value"))
                            {
                                ql.custom_attributes.insert(k, v);
                            }
                        }
                    }
                    "c" => {
                        if let Some(si) = current_stream.as_mut() {
                            if let Some(chunk) = parse_chunk_attrs(e) {
                                si.chunks.push(chunk);
                            }
                        }
                    }
                    _ => {}
                }
            }
            Ok(Event::Text(ref e)) => {
                // PlayReady SystemID `{9a04f079-9840-4286-ab92-e65be0885f95}` embeds UTF-16LE XML containing `<KID>`.
                if in_protection_header
                    && protection_system_id.contains("9a04f079-9840-4286-ab92-e65be0885f95")
                {
                    if let Ok(b64) = e.unescape() {
                        if let Some(kid) = extract_playready_kid(b64.trim()) {
                            default_kid = Some(kid);
                        }
                    }
                }
            }
            Ok(Event::End(ref e)) => {
                let name = local_name(e.name().as_ref());
                match name.as_str() {
                    "ProtectionHeader" => {
                        in_protection_header = false;
                        protection_system_id.clear();
                    }
                    "QualityLevel" => {
                        if let (Some(si), Some(ql)) =
                            (current_stream.as_mut(), current_quality.take())
                        {
                            si.quality_levels.push(ql);
                        }
                    }
                    "StreamIndex" => {
                        if let Some(si) = current_stream.take() {
                            stream_indices.push(si);
                        }
                    }
                    _ => {}
                }
            }
            Ok(Event::Eof) => break,
            Err(e) => return Err(M3u8dlError::Xml(e)),
            _ => {}
        }
        buf.clear();
    }

    let mut specs = Vec::new();
    for si in stream_indices {
        let media_type = map_stream_type(&si.stream_type);
        let time_scale = si.time_scale.unwrap_or(root_time_scale).max(1);

        // Some text/subtitle StreamIndex blocks omit QualityLevel; synthesize a default one.
        let levels = if si.quality_levels.is_empty() {
            vec![QualityLevel::default()]
        } else {
            si.quality_levels.clone()
        };

        for ql in &levels {
            let mut segments = Vec::new();
            let mut current_time: u64 = 0;
            let mut seg_index: u64 = 0;

            let encrypt_info = build_encrypt_info(default_kid.as_deref(), options);

            for chunk in &si.chunks {
                if let Some(t) = chunk.start_time {
                    current_time = t;
                }
                // In Smooth Streaming `<c r="...">`, `r` is the total count (unlike DASH `r` which is extra repeats).
                let repeat_count = if chunk.repeat > 0 {
                    chunk.repeat as u64
                } else {
                    1
                };

                for _ in 0..repeat_count {
                    let rel_url = render_mss_url(&si.url_template, ql, current_time);
                    let full_url = combine_url(manifest_url, &rel_url)?;
                    let duration_secs = chunk.duration as f64 / time_scale as f64;

                    segments.push(MediaSegment {
                        index: seg_index,
                        duration: duration_secs,
                        url: full_url,
                        title: None,
                        byte_range: None,
                        encrypt_info: encrypt_info.clone(),
                        is_discontinuity: false,
                        downloaded_bytes: None,
                    });

                    current_time = current_time.saturating_add(chunk.duration);
                    seg_index += 1;
                }
            }

            let total_duration = if !segments.is_empty() {
                segments.iter().map(|s| s.duration).sum()
            } else {
                total_duration_ticks as f64 / root_time_scale.max(1) as f64
            };

            let playlist = Playlist {
                url: manifest_url.to_string(),
                is_live,
                refresh_interval: 2.0,
                total_duration,
                media_init: None,
                media_parts: if segments.is_empty() {
                    Vec::new()
                } else {
                    vec![MediaPart {
                        media_segments: segments,
                    }]
                },
            };

            let resolution = match (ql.max_width, ql.max_height) {
                (Some(w), Some(h)) => Some(format!("{w}x{h}")),
                _ => None,
            };

            let extension = match media_type {
                Some(MediaType::Subtitles) => Some("ttml".to_string()),
                Some(MediaType::Audio) => Some("m4a".to_string()),
                _ => Some("mp4".to_string()),
            };

            specs.push(StreamSpec {
                media_type,
                group_id: si.subtype.clone(),
                language: si.language.clone(),
                name: si.name.clone(),
                default: None,
                autoselect: None,
                characteristics: None,
                bandwidth: ql.bitrate,
                codecs: ql.four_cc.clone(),
                resolution,
                frame_rate: None,
                channels: ql.channels.clone(),
                extension,
                url: manifest_url.to_string(),
                original_url: manifest_url.to_string(),
                playlist: Some(playlist),
                period_id: None,
            });
        }
    }

    Ok(specs)
}

fn parse_stream_index_attrs(e: &BytesStart<'_>) -> StreamIndex {
    StreamIndex {
        stream_type: attr_str(e, "Type").unwrap_or_default(),
        subtype: attr_str(e, "Subtype"),
        name: attr_str(e, "Name"),
        language: attr_str(e, "Language"),
        url_template: attr_str(e, "Url").unwrap_or_default(),
        time_scale: attr_u64(e, "TimeScale"),
        quality_levels: Vec::new(),
        chunks: Vec::new(),
    }
}

fn parse_quality_level_attrs(e: &BytesStart<'_>, fallback_index: usize) -> QualityLevel {
    QualityLevel {
        _index: attr_u64(e, "Index")
            .map(|v| v as usize)
            .unwrap_or(fallback_index),
        bitrate: attr_u64(e, "Bitrate"),
        four_cc: attr_str(e, "FourCC"),
        _codec_private_data: attr_str(e, "CodecPrivateData"),
        max_width: attr_u64(e, "MaxWidth").map(|v| v as u32),
        max_height: attr_u64(e, "MaxHeight").map(|v| v as u32),
        channels: attr_str(e, "Channels"),
        _sampling_rate: attr_u64(e, "SamplingRate").map(|v| v as u32),
        custom_attributes: HashMap::new(),
    }
}

fn parse_chunk_attrs(e: &BytesStart<'_>) -> Option<ChunkEntry> {
    let duration = attr_u64(e, "d")?;
    Some(ChunkEntry {
        start_time: attr_u64(e, "t"),
        duration,
        repeat: attr_str(e, "r")
            .and_then(|v| v.parse::<i64>().ok())
            .unwrap_or(1),
    })
}

fn render_mss_url(template: &str, ql: &QualityLevel, start_time: u64) -> String {
    let mut out = template
        .replace("{bitrate}", &ql.bitrate.unwrap_or(0).to_string())
        .replace("{Bitrate}", &ql.bitrate.unwrap_or(0).to_string())
        .replace("{start time}", &start_time.to_string())
        .replace("{start_time}", &start_time.to_string());

    for (k, v) in &ql.custom_attributes {
        out = out.replace(&format!("{{{k}}}"), v);
    }

    out
}

fn build_encrypt_info(default_kid: Option<&str>, options: &ExtractorOptions) -> EncryptInfo {
    if options.custom_key.is_some() || default_kid.is_some() {
        EncryptInfo {
            method: EncryptMethod::Cenc,
            key: options.custom_key.clone(),
            iv: options.custom_iv.clone(),
            key_uri: None,
            kid: default_kid.map(|k| k.to_ascii_lowercase()),
        }
    } else {
        EncryptInfo::default()
    }
}

/// Decodes PlayReady header bytes and extracts the 16-byte GUID KID in standard big-endian hex.
fn extract_playready_kid(b64_payload: &str) -> Option<String> {
    use base64::Engine;
    let raw = base64::engine::general_purpose::STANDARD
        .decode(b64_payload)
        .ok()?;

    let utf16_units: Vec<u16> = raw
        .chunks_exact(2)
        .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
        .collect();
    let text = String::from_utf16_lossy(&utf16_units);

    let start = text.find("<KID>")? + 5;
    let end = text[start..].find("</KID>")? + start;
    let kid_b64 = text[start..end].trim();

    let kid_bytes = base64::engine::general_purpose::STANDARD
        .decode(kid_b64)
        .ok()?;
    if kid_bytes.len() != 16 {
        return None;
    }

    // PlayReady stores the first three GUID fields in little-endian byte order.
    let reordered = [
        kid_bytes[3],
        kid_bytes[2],
        kid_bytes[1],
        kid_bytes[0],
        kid_bytes[5],
        kid_bytes[4],
        kid_bytes[7],
        kid_bytes[6],
        kid_bytes[8],
        kid_bytes[9],
        kid_bytes[10],
        kid_bytes[11],
        kid_bytes[12],
        kid_bytes[13],
        kid_bytes[14],
        kid_bytes[15],
    ];
    Some(hex::encode(reordered))
}

fn map_stream_type(stream_type: &str) -> Option<MediaType> {
    match stream_type.to_ascii_lowercase().as_str() {
        "video" => Some(MediaType::Video),
        "audio" => Some(MediaType::Audio),
        "text" => Some(MediaType::Subtitles),
        _ => None,
    }
}

fn local_name(raw: &[u8]) -> String {
    let s = std::str::from_utf8(raw).unwrap_or("");
    s.rsplit(':').next().unwrap_or(s).to_string()
}

fn attr_str(e: &BytesStart<'_>, key: &str) -> Option<String> {
    for attr in e.attributes().flatten() {
        let k = std::str::from_utf8(attr.key.as_ref()).ok()?;
        if k == key || k.rsplit(':').next() == Some(key) {
            return attr.unescape_value().ok().map(|v| v.into_owned());
        }
    }
    None
}

fn attr_u64(e: &BytesStart<'_>, key: &str) -> Option<u64> {
    attr_str(e, key)?.parse().ok()
}

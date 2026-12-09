use crate::common::entity::{
    EncryptInfo, EncryptMethod, ExtractorContext, ExtractorType, MediaPart, MediaSegment,
    MediaType, Playlist, StreamSpec,
};
use crate::common::http::HttpClient;
use crate::common::util::combine_url;
use crate::error::{M3u8dlError, Result};
use crate::parser::extractor::{ExtractorOptions, StreamExtractor};
use async_trait::async_trait;
use base64::Engine;
use quick_xml::events::{BytesStart, Event};
use quick_xml::name::QName;
use quick_xml::{Reader, XmlVersion};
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
    codec_private_data: Option<String>,
    max_width: Option<u32>,
    max_height: Option<u32>,
    channels: Option<String>,
    sampling_rate: Option<u32>,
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
                let name = local_name(e.name());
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
                        current_stream = Some(parse_stream_index_attrs(e));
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
                let name = local_name(e.name());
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
                if in_protection_header
                    && protection_system_id.contains("9a04f079-9840-4286-ab92-e65be0885f95")
                {
                    if let Ok(b64) = e.xml_content(XmlVersion::Implicit1_0) {
                        if let Some(kid) = extract_playready_kid(b64.trim()) {
                            default_kid = Some(kid);
                        }
                    }
                }
            }
            Ok(Event::End(ref e)) => {
                let name = local_name(e.name());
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
        // Each downloaded track is a standalone single-track fMP4; Smooth Streaming fragments use track_ID = 1.
        let track_id = 1;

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

            // Synthesize ftyp+moov+mvex/trex so concatenated moof+mdat fragments form a valid fMP4.
            let media_init = build_mss_init_segment(
                media_type,
                track_id,
                time_scale as u32,
                total_duration_ticks,
                ql,
            )
            .map(|init_bytes| {
                let encoded = base64::engine::general_purpose::STANDARD.encode(&init_bytes);
                MediaSegment {
                    index: 0,
                    duration: 0.0,
                    url: format!("data:application/octet-stream;base64,{encoded}"),
                    title: None,
                    byte_range: None,
                    encrypt_info: EncryptInfo::default(),
                    is_discontinuity: false,
                    downloaded_bytes: None,
                }
            });

            let playlist = Playlist {
                url: manifest_url.to_string(),
                is_live,
                refresh_interval: 2.0,
                total_duration,
                media_init,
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

fn mp4_box(box_type: &[u8; 4], payload: &[u8]) -> Vec<u8> {
    let size = (8 + payload.len()) as u32;
    let mut out = Vec::with_capacity(size as usize);
    out.extend_from_slice(&size.to_be_bytes());
    out.extend_from_slice(box_type);
    out.extend_from_slice(payload);
    out
}

fn mp4_full_box(box_type: &[u8; 4], version: u8, flags: u32, payload: &[u8]) -> Vec<u8> {
    let mut full = Vec::with_capacity(4 + payload.len());
    full.push(version);
    full.extend_from_slice(&flags.to_be_bytes()[1..4]);
    full.extend_from_slice(payload);
    mp4_box(box_type, &full)
}

fn identity_matrix() -> [u8; 36] {
    let mut m = [0u8; 36];
    m[0..4].copy_from_slice(&0x0001_0000u32.to_be_bytes());
    m[16..20].copy_from_slice(&0x0001_0000u32.to_be_bytes());
    m[32..36].copy_from_slice(&0x4000_0000u32.to_be_bytes());
    m
}

/// Synthesizes an ISO-BMFF `ftyp` + `moov` + `mvex`/`trex` header for Smooth Streaming fragments.
fn build_mss_init_segment(
    media_type: Option<MediaType>,
    track_id: u32,
    timescale: u32,
    duration: u64,
    ql: &QualityLevel,
) -> Option<Vec<u8>> {
    let sample_entry = match media_type {
        Some(MediaType::Video) => build_avc1_sample_entry(ql)?,
        Some(MediaType::Audio) => build_mp4a_sample_entry(ql)?,
        _ => return None,
    };

    let mut ftyp_payload = Vec::new();
    ftyp_payload.extend_from_slice(b"isml");
    ftyp_payload.extend_from_slice(&1u32.to_be_bytes());
    ftyp_payload.extend_from_slice(b"piffiso2");
    let ftyp = mp4_box(b"ftyp", &ftyp_payload);

    let mut mvhd_payload = Vec::new();
    mvhd_payload.extend_from_slice(&0u32.to_be_bytes()); // creation_time
    mvhd_payload.extend_from_slice(&0u32.to_be_bytes()); // modification_time
    mvhd_payload.extend_from_slice(&timescale.to_be_bytes());
    mvhd_payload.extend_from_slice(&(duration as u32).to_be_bytes());
    mvhd_payload.extend_from_slice(&0x0001_0000u32.to_be_bytes()); // rate 1.0
    mvhd_payload.extend_from_slice(&0x0100u16.to_be_bytes()); // volume 1.0
    mvhd_payload.extend_from_slice(&[0u8; 10]); // reserved
    mvhd_payload.extend_from_slice(&identity_matrix());
    mvhd_payload.extend_from_slice(&[0u8; 24]); // pre_defined
    mvhd_payload.extend_from_slice(&(track_id + 1).to_be_bytes()); // next_track_ID
    let mvhd = mp4_full_box(b"mvhd", 0, 0, &mvhd_payload);

    let width = ql.max_width.unwrap_or(0) as u16;
    let height = ql.max_height.unwrap_or(0) as u16;
    let is_audio = media_type == Some(MediaType::Audio);

    let mut tkhd_payload = Vec::new();
    tkhd_payload.extend_from_slice(&0u32.to_be_bytes());
    tkhd_payload.extend_from_slice(&0u32.to_be_bytes());
    tkhd_payload.extend_from_slice(&track_id.to_be_bytes());
    tkhd_payload.extend_from_slice(&0u32.to_be_bytes());
    tkhd_payload.extend_from_slice(&(duration as u32).to_be_bytes());
    tkhd_payload.extend_from_slice(&[0u8; 8]);
    tkhd_payload.extend_from_slice(&0u16.to_be_bytes()); // layer
    tkhd_payload.extend_from_slice(&0u16.to_be_bytes()); // alternate_group
    tkhd_payload.extend_from_slice(&(if is_audio { 0x0100u16 } else { 0u16 }).to_be_bytes());
    tkhd_payload.extend_from_slice(&0u16.to_be_bytes());
    tkhd_payload.extend_from_slice(&identity_matrix());
    tkhd_payload.extend_from_slice(&((width as u32) << 16).to_be_bytes());
    tkhd_payload.extend_from_slice(&((height as u32) << 16).to_be_bytes());
    // flags = 0x000007 (track_enabled | track_in_movie | track_in_preview)
    let tkhd = mp4_full_box(b"tkhd", 0, 0x000007, &tkhd_payload);

    let mut mdhd_payload = Vec::new();
    mdhd_payload.extend_from_slice(&0u32.to_be_bytes());
    mdhd_payload.extend_from_slice(&0u32.to_be_bytes());
    mdhd_payload.extend_from_slice(&timescale.to_be_bytes());
    mdhd_payload.extend_from_slice(&(duration as u32).to_be_bytes());
    mdhd_payload.extend_from_slice(&0x55C4u16.to_be_bytes()); // "und"
    mdhd_payload.extend_from_slice(&0u16.to_be_bytes());
    let mdhd = mp4_full_box(b"mdhd", 0, 0, &mdhd_payload);

    let (handler_type, handler_name) = if is_audio {
        (b"soun", b"SoundHandler ".as_slice())
    } else {
        (b"vide", b"VideoHandler ".as_slice())
    };
    let mut hdlr_payload = Vec::new();
    hdlr_payload.extend_from_slice(&0u32.to_be_bytes());
    hdlr_payload.extend_from_slice(handler_type);
    hdlr_payload.extend_from_slice(&[0u8; 12]);
    hdlr_payload.extend_from_slice(handler_name);
    let hdlr = mp4_full_box(b"hdlr", 0, 0, &hdlr_payload);

    let media_header = if is_audio {
        mp4_full_box(b"smhd", 0, 0, &[0u8; 4])
    } else {
        mp4_full_box(b"vmhd", 0, 1, &[0u8; 8])
    };

    let url_box = mp4_full_box(b"url ", 0, 1, &[]);
    let mut dref_payload = Vec::new();
    dref_payload.extend_from_slice(&1u32.to_be_bytes());
    dref_payload.extend_from_slice(&url_box);
    let dref = mp4_full_box(b"dref", 0, 0, &dref_payload);
    let dinf = mp4_box(b"dinf", &dref);

    let mut stsd_payload = Vec::new();
    stsd_payload.extend_from_slice(&1u32.to_be_bytes());
    stsd_payload.extend_from_slice(&sample_entry);
    let stsd = mp4_full_box(b"stsd", 0, 0, &stsd_payload);

    let stts = mp4_full_box(b"stts", 0, 0, &0u32.to_be_bytes());
    let stsc = mp4_full_box(b"stsc", 0, 0, &0u32.to_be_bytes());
    let stsz = mp4_full_box(b"stsz", 0, 0, &[0u8; 8]);
    let stco = mp4_full_box(b"stco", 0, 0, &0u32.to_be_bytes());

    let mut stbl_payload = Vec::new();
    stbl_payload.extend_from_slice(&stsd);
    stbl_payload.extend_from_slice(&stts);
    stbl_payload.extend_from_slice(&stsc);
    stbl_payload.extend_from_slice(&stsz);
    stbl_payload.extend_from_slice(&stco);
    let stbl = mp4_box(b"stbl", &stbl_payload);

    let mut minf_payload = Vec::new();
    minf_payload.extend_from_slice(&media_header);
    minf_payload.extend_from_slice(&dinf);
    minf_payload.extend_from_slice(&stbl);
    let minf = mp4_box(b"minf", &minf_payload);

    let mut mdia_payload = Vec::new();
    mdia_payload.extend_from_slice(&mdhd);
    mdia_payload.extend_from_slice(&hdlr);
    mdia_payload.extend_from_slice(&minf);
    let mdia = mp4_box(b"mdia", &mdia_payload);

    let mut trak_payload = Vec::new();
    trak_payload.extend_from_slice(&tkhd);
    trak_payload.extend_from_slice(&mdia);
    let trak = mp4_box(b"trak", &trak_payload);

    let mut trex_payload = Vec::new();
    trex_payload.extend_from_slice(&track_id.to_be_bytes());
    trex_payload.extend_from_slice(&1u32.to_be_bytes()); // default_sample_description_index
    trex_payload.extend_from_slice(&0u32.to_be_bytes()); // default_sample_duration
    trex_payload.extend_from_slice(&0u32.to_be_bytes()); // default_sample_size
    trex_payload.extend_from_slice(&0u32.to_be_bytes()); // default_sample_flags
    let trex = mp4_full_box(b"trex", 0, 0, &trex_payload);
    let mvex = mp4_box(b"mvex", &trex);

    let mut moov_payload = Vec::new();
    moov_payload.extend_from_slice(&mvhd);
    moov_payload.extend_from_slice(&trak);
    moov_payload.extend_from_slice(&mvex);
    let moov = mp4_box(b"moov", &moov_payload);

    let mut init = Vec::with_capacity(ftyp.len() + moov.len());
    init.extend_from_slice(&ftyp);
    init.extend_from_slice(&moov);
    Some(init)
}

fn build_avc1_sample_entry(ql: &QualityLevel) -> Option<Vec<u8>> {
    let private_hex = ql.codec_private_data.as_deref()?.trim();
    let raw = hex::decode(private_hex).ok()?;
    let (sps, pps) = split_annexb_sps_pps(&raw)?;

    let profile_idc = *sps.get(1).unwrap_or(&0x64);
    let mut avcc_payload = Vec::new();
    avcc_payload.push(1);
    avcc_payload.push(profile_idc);
    avcc_payload.push(*sps.get(2).unwrap_or(&0x00));
    avcc_payload.push(*sps.get(3).unwrap_or(&0x1F));
    avcc_payload.push(0xFF);
    avcc_payload.push(0xE1);
    avcc_payload.extend_from_slice(&(sps.len() as u16).to_be_bytes());
    avcc_payload.extend_from_slice(&sps);
    avcc_payload.push(1);
    avcc_payload.extend_from_slice(&(pps.len() as u16).to_be_bytes());
    avcc_payload.extend_from_slice(&pps);

    if matches!(profile_idc, 100 | 110 | 122 | 244) {
        avcc_payload.push(0xFD);
        avcc_payload.push(0xF8);
        avcc_payload.push(0xF8);
        avcc_payload.push(0x00);
    }

    let avcc = mp4_box(b"avcC", &avcc_payload);

    let width = ql.max_width.unwrap_or(1280) as u16;
    let height = ql.max_height.unwrap_or(720) as u16;

    let mut avc1_payload = Vec::new();
    avc1_payload.extend_from_slice(&[0u8; 6]); // reserved
    avc1_payload.extend_from_slice(&1u16.to_be_bytes()); // data_reference_index
    avc1_payload.extend_from_slice(&[0u8; 16]); // pre_defined + reserved
    avc1_payload.extend_from_slice(&width.to_be_bytes());
    avc1_payload.extend_from_slice(&height.to_be_bytes());
    avc1_payload.extend_from_slice(&0x0048_0000u32.to_be_bytes()); // horizresolution 72 dpi
    avc1_payload.extend_from_slice(&0x0048_0000u32.to_be_bytes()); // vertresolution 72 dpi
    avc1_payload.extend_from_slice(&0u32.to_be_bytes()); // reserved
    avc1_payload.extend_from_slice(&1u16.to_be_bytes()); // frame_count
    avc1_payload.extend_from_slice(&[0u8; 32]); // compressorname
    avc1_payload.extend_from_slice(&0x0018u16.to_be_bytes()); // depth = 24
    avc1_payload.extend_from_slice(&(-1i16).to_be_bytes()); // pre_defined = -1
    avc1_payload.extend_from_slice(&avcc);

    Some(mp4_box(b"avc1", &avc1_payload))
}

fn split_annexb_sps_pps(data: &[u8]) -> Option<(Vec<u8>, Vec<u8>)> {
    let mut nalus = Vec::new();
    let mut i = 0;
    let mut start = None;

    while i < data.len() {
        let sc_len = if data[i..].starts_with(&[0, 0, 0, 1]) {
            4
        } else if data[i..].starts_with(&[0, 0, 1]) {
            3
        } else {
            0
        };

        if sc_len > 0 {
            if let Some(s) = start {
                if s < i {
                    nalus.push(data[s..i].to_vec());
                }
            }
            i += sc_len;
            start = Some(i);
        } else {
            i += 1;
        }
    }
    if let Some(s) = start {
        if s < data.len() {
            nalus.push(data[s..].to_vec());
        }
    }

    let sps = nalus
        .iter()
        .find(|n| !n.is_empty() && (n[0] & 0x1F) == 7)?
        .clone();
    let pps = nalus
        .iter()
        .find(|n| !n.is_empty() && (n[0] & 0x1F) == 8)?
        .clone();
    Some((sps, pps))
}

fn build_mp4a_sample_entry(ql: &QualityLevel) -> Option<Vec<u8>> {
    let channels = ql
        .channels
        .as_deref()
        .and_then(|c| c.parse::<u16>().ok())
        .unwrap_or(2);
    let sample_rate = ql.sampling_rate.unwrap_or(44_100);

    let asc = match ql
        .codec_private_data
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(hex_str) => hex::decode(hex_str).ok()?,
        None => synthesize_aac_lc_asc(sample_rate, channels),
    };

    let bitrate = ql.bitrate.unwrap_or(128_000) as u32;

    // Build ES_Descriptor (tag 0x03) -> DecoderConfigDescriptor (0x04) -> DecoderSpecificInfo (0x05).
    let mut dec_spec = vec![0x05, asc.len() as u8];
    dec_spec.extend_from_slice(&asc);

    let mut dec_cfg = vec![0x04, (13 + dec_spec.len()) as u8];
    dec_cfg.push(0x40);
    dec_cfg.push(0x15);
    dec_cfg.extend_from_slice(&[0x00, 0x00, 0x00]);
    dec_cfg.extend_from_slice(&bitrate.to_be_bytes());
    dec_cfg.extend_from_slice(&bitrate.to_be_bytes());
    dec_cfg.extend_from_slice(&dec_spec);

    let sl_cfg = [0x06, 0x01, 0x02];
    let mut es_desc = vec![0x03, (3 + dec_cfg.len() + sl_cfg.len()) as u8];
    es_desc.extend_from_slice(&1u16.to_be_bytes());
    es_desc.push(0x00);
    es_desc.extend_from_slice(&dec_cfg);
    es_desc.extend_from_slice(&sl_cfg);

    let esds = mp4_full_box(b"esds", 0, 0, &es_desc);

    let mut mp4a_payload = Vec::new();
    mp4a_payload.extend_from_slice(&[0u8; 6]);
    mp4a_payload.extend_from_slice(&1u16.to_be_bytes());
    mp4a_payload.extend_from_slice(&[0u8; 8]);
    mp4a_payload.extend_from_slice(&channels.to_be_bytes());
    mp4a_payload.extend_from_slice(&16u16.to_be_bytes());
    mp4a_payload.extend_from_slice(&0u16.to_be_bytes());
    mp4a_payload.extend_from_slice(&0u16.to_be_bytes());
    mp4a_payload.extend_from_slice(&(sample_rate << 16).to_be_bytes());
    mp4a_payload.extend_from_slice(&esds);

    Some(mp4_box(b"mp4a", &mp4a_payload))
}

fn synthesize_aac_lc_asc(sample_rate: u32, channels: u16) -> Vec<u8> {
    let freq_idx: u8 = match sample_rate {
        96_000 => 0,
        88_200 => 1,
        64_000 => 2,
        48_000 => 3,
        44_100 => 4,
        32_000 => 5,
        24_000 => 6,
        22_050 => 7,
        16_000 => 8,
        12_000 => 9,
        11_025 => 10,
        8_000 => 11,
        7_350 => 12,
        _ => 4,
    };
    let audio_object_type: u8 = 2; // AAC-LC
    let chan_cfg = (channels as u8) & 0x0F;
    let b0 = (audio_object_type << 3) | (freq_idx >> 1);
    let b1 = ((freq_idx & 0x01) << 7) | (chan_cfg << 3);
    vec![b0, b1]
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
        codec_private_data: attr_str(e, "CodecPrivateData"),
        max_width: attr_u64(e, "MaxWidth").map(|v| v as u32),
        max_height: attr_u64(e, "MaxHeight").map(|v| v as u32),
        channels: attr_str(e, "Channels"),
        sampling_rate: attr_u64(e, "SamplingRate").map(|v| v as u32),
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

fn extract_playready_kid(b64_payload: &str) -> Option<String> {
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

fn local_name(name: QName<'_>) -> String {
    let s = std::str::from_utf8(name.as_ref()).unwrap_or("");
    s.rsplit(':').next().unwrap_or(s).to_string()
}

fn attr_str(e: &BytesStart<'_>, key: &str) -> Option<String> {
    for attr in e.attributes().flatten() {
        let k = std::str::from_utf8(attr.key.as_ref()).ok()?;
        if k == key || k.rsplit(':').next() == Some(key) {
            return attr
                .normalized_value(XmlVersion::Implicit1_0)
                .ok()
                .map(|v| v.into_owned());
        }
    }
    None
}

fn attr_u64(e: &BytesStart<'_>, key: &str) -> Option<u64> {
    attr_str(e, key)?.parse().ok()
}

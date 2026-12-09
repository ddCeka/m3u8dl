use crate::common::entity::{
    ByteRange, EncryptInfo, EncryptMethod, ExtractorContext, ExtractorType, MediaPart,
    MediaSegment, MediaType, Playlist, StreamSpec,
};
use crate::common::http::HttpClient;
use crate::common::util::{combine_url, parse_iso8601_duration};
use crate::error::{M3u8dlError, Result};
use crate::parser::extractor::{ExtractorOptions, StreamExtractor};
use async_trait::async_trait;
use quick_xml::events::{BytesStart, Event};
use quick_xml::name::QName;
use quick_xml::{Reader, XmlVersion};

pub struct DashExtractor {
    http: HttpClient,
    options: ExtractorOptions,
}

impl DashExtractor {
    pub fn new(http: HttpClient, options: ExtractorOptions) -> Self {
        Self { http, options }
    }
}

#[async_trait]
impl StreamExtractor for DashExtractor {
    fn extractor_type(&self) -> ExtractorType {
        ExtractorType::MpegDash
    }

    async fn extract_streams(&self, ctx: &ExtractorContext) -> Result<Vec<StreamSpec>> {
        parse_mpd(&ctx.raw_content, &ctx.base_url, &self.options)
    }

    async fn fetch_playlist(&self, spec: &mut StreamSpec) -> Result<Playlist> {
        if let Some(existing) = &spec.playlist {
            if !existing.is_live && !existing.media_parts.is_empty() {
                return Ok(existing.clone());
            }
        }

        let (xml, final_url) = self.http.get_text(&spec.url).await?;
        let base_url = self.options.base_url_override.clone().unwrap_or(final_url);
        let refreshed = parse_mpd(&xml, &base_url, &self.options)?;

        let matched = refreshed
            .into_iter()
            .find(|s| {
                s.media_type == spec.media_type
                    && s.bandwidth == spec.bandwidth
                    && s.language == spec.language
                    && s.period_id == spec.period_id
            })
            .ok_or(M3u8dlError::NoStreamsFound)?;

        let playlist = matched.playlist.ok_or(M3u8dlError::NoStreamsFound)?;
        spec.playlist = Some(playlist.clone());
        Ok(playlist)
    }
}

#[derive(Debug, Clone)]
struct TimelineEntry {
    start_time: Option<u64>,
    duration: u64,
    repeat: i64,
}

#[derive(Debug, Clone, Default)]
struct SegmentTemplate {
    timescale: Option<u64>,
    duration: Option<u64>,
    start_number: Option<u64>,
    initialization: Option<String>,
    media: Option<String>,
    timeline: Vec<TimelineEntry>,
}

impl SegmentTemplate {
    fn merge_over(&self, parent: Option<&SegmentTemplate>) -> SegmentTemplate {
        let Some(p) = parent else {
            return self.clone();
        };
        SegmentTemplate {
            timescale: self.timescale.or(p.timescale),
            duration: self.duration.or(p.duration),
            start_number: self.start_number.or(p.start_number),
            initialization: self
                .initialization
                .clone()
                .or_else(|| p.initialization.clone()),
            media: self.media.clone().or_else(|| p.media.clone()),
            timeline: if self.timeline.is_empty() {
                p.timeline.clone()
            } else {
                self.timeline.clone()
            },
        }
    }
}

#[derive(Debug, Clone)]
struct SegmentUrlItem {
    media: String,
    media_range: Option<ByteRange>,
}

#[derive(Debug, Clone, Default)]
struct SegmentList {
    timescale: Option<u64>,
    duration: Option<u64>,
    initialization_url: Option<String>,
    initialization_range: Option<ByteRange>,
    items: Vec<SegmentUrlItem>,
}

impl SegmentList {
    fn merge_over(&self, parent: Option<&SegmentList>) -> SegmentList {
        let Some(p) = parent else {
            return self.clone();
        };
        SegmentList {
            timescale: self.timescale.or(p.timescale),
            duration: self.duration.or(p.duration),
            initialization_url: self
                .initialization_url
                .clone()
                .or_else(|| p.initialization_url.clone()),
            initialization_range: self.initialization_range.or(p.initialization_range),
            items: if self.items.is_empty() {
                p.items.clone()
            } else {
                self.items.clone()
            },
        }
    }
}

#[derive(Debug, Clone, Default)]
struct SegmentBase {
    initialization_url: Option<String>,
    initialization_range: Option<ByteRange>,
    _index_range: Option<ByteRange>,
}

#[derive(Debug, Clone, Default)]
struct LevelContext {
    base_urls: Vec<String>,
    segment_template: Option<SegmentTemplate>,
    segment_list: Option<SegmentList>,
    segment_base: Option<SegmentBase>,
    default_kid: Option<String>,
    is_encrypted: bool,
}

#[derive(Debug, Clone, Default)]
struct AdaptationSetCtx {
    id: Option<String>,
    content_type: Option<String>,
    mime_type: Option<String>,
    lang: Option<String>,
    codecs: Option<String>,
    frame_rate: Option<String>,
    role: Option<String>,
    level: LevelContext,
}

#[derive(Debug, Clone, Default)]
struct RepresentationCtx {
    id: Option<String>,
    bandwidth: Option<u64>,
    width: Option<u32>,
    height: Option<u32>,
    frame_rate: Option<String>,
    codecs: Option<String>,
    mime_type: Option<String>,
    audio_channels: Option<String>,
    level: LevelContext,
}

#[derive(Debug, Clone, Default)]
struct PeriodCtx {
    id: Option<String>,
    duration_secs: Option<f64>,
    level: LevelContext,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Scope {
    Mpd,
    Period,
    AdaptationSet,
    Representation,
}

pub fn parse_mpd(
    xml: &str,
    manifest_url: &str,
    options: &ExtractorOptions,
) -> Result<Vec<StreamSpec>> {
    let mut reader = Reader::from_str(xml);
    reader.config_mut().trim_text(true);

    let mut is_live = false;
    let mut mpd_duration_secs: Option<f64> = None;
    let mut minimum_update_period_secs: f64 = 2.0;

    let mut mpd_level = LevelContext::default();
    let mut current_period: Option<PeriodCtx> = None;
    let mut current_adaptation: Option<AdaptationSetCtx> = None;
    let mut current_rep: Option<RepresentationCtx> = None;

    let mut active_template: Option<SegmentTemplate> = None;
    let mut active_list: Option<SegmentList> = None;
    let mut active_base: Option<SegmentBase> = None;
    let mut in_base_url = false;
    let mut base_url_buf = String::new();
    let mut scope_stack: Vec<Scope> = Vec::new();

    let mut specs: Vec<StreamSpec> = Vec::new();
    let mut buf = Vec::new();

    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(ref e)) => {
                let tag = local_name(e.name());
                match tag.as_str() {
                    "MPD" => {
                        scope_stack.push(Scope::Mpd);
                        is_live = attr_str(e, "type")
                            .map(|t| t.eq_ignore_ascii_case("dynamic"))
                            .unwrap_or(false);
                        mpd_duration_secs = attr_str(e, "mediaPresentationDuration")
                            .and_then(|d| parse_iso8601_duration(&d));
                        if let Some(mup) = attr_str(e, "minimumUpdatePeriod")
                            .and_then(|d| parse_iso8601_duration(&d))
                        {
                            minimum_update_period_secs = mup.max(0.5);
                        }
                    }
                    "Period" => {
                        scope_stack.push(Scope::Period);
                        current_period = Some(PeriodCtx {
                            id: attr_str(e, "id"),
                            duration_secs: attr_str(e, "duration")
                                .and_then(|d| parse_iso8601_duration(&d)),
                            level: LevelContext::default(),
                        });
                    }
                    "AdaptationSet" => {
                        scope_stack.push(Scope::AdaptationSet);
                        current_adaptation = Some(AdaptationSetCtx {
                            id: attr_str(e, "id"),
                            content_type: attr_str(e, "contentType"),
                            mime_type: attr_str(e, "mimeType"),
                            lang: attr_str(e, "lang"),
                            codecs: attr_str(e, "codecs"),
                            frame_rate: attr_str(e, "frameRate"),
                            role: None,
                            level: LevelContext::default(),
                        });
                    }
                    "Representation" => {
                        scope_stack.push(Scope::Representation);
                        current_rep = Some(RepresentationCtx {
                            id: attr_str(e, "id"),
                            bandwidth: attr_u64(e, "bandwidth"),
                            width: attr_u64(e, "width").map(|v| v as u32),
                            height: attr_u64(e, "height").map(|v| v as u32),
                            frame_rate: attr_str(e, "frameRate"),
                            codecs: attr_str(e, "codecs"),
                            mime_type: attr_str(e, "mimeType"),
                            audio_channels: None,
                            level: LevelContext::default(),
                        });
                    }
                    "BaseURL" => {
                        in_base_url = true;
                        base_url_buf.clear();
                    }
                    "ContentProtection" => {
                        apply_content_protection(
                            e,
                            current_level_mut(
                                &scope_stack,
                                &mut mpd_level,
                                &mut current_period,
                                &mut current_adaptation,
                                &mut current_rep,
                            ),
                        );
                    }
                    "Role" => {
                        if let (Some(adap), Some(val)) =
                            (current_adaptation.as_mut(), attr_str(e, "value"))
                        {
                            adap.role = Some(val);
                        }
                    }
                    "AudioChannelConfiguration" => {
                        if let (Some(rep), Some(val)) = (current_rep.as_mut(), attr_str(e, "value"))
                        {
                            rep.audio_channels = Some(val);
                        }
                    }
                    "SegmentTemplate" => {
                        active_template = Some(parse_segment_template_attrs(e));
                    }
                    "S" => {
                        if let Some(tpl) = active_template.as_mut() {
                            if let Some(d) = attr_u64(e, "d") {
                                tpl.timeline.push(TimelineEntry {
                                    start_time: attr_u64(e, "t"),
                                    duration: d,
                                    repeat: attr_str(e, "r")
                                        .and_then(|v| v.parse::<i64>().ok())
                                        .unwrap_or(0),
                                });
                            }
                        }
                    }
                    "SegmentList" => {
                        active_list = Some(SegmentList {
                            timescale: attr_u64(e, "timescale"),
                            duration: attr_u64(e, "duration"),
                            ..Default::default()
                        });
                    }
                    "SegmentBase" => {
                        active_base = Some(SegmentBase {
                            initialization_url: None,
                            initialization_range: None,
                            _index_range: attr_str(e, "indexRange")
                                .and_then(|r| parse_dash_range(&r)),
                        });
                    }
                    "Initialization" => {
                        let source_url = attr_str(e, "sourceURL");
                        let range = attr_str(e, "range").and_then(|r| parse_dash_range(&r));
                        if let Some(list) = active_list.as_mut() {
                            list.initialization_url = source_url;
                            list.initialization_range = range;
                        } else if let Some(base) = active_base.as_mut() {
                            base.initialization_url = source_url;
                            base.initialization_range = range;
                        }
                    }
                    "SegmentURL" => {
                        if let (Some(list), Some(media)) =
                            (active_list.as_mut(), attr_str(e, "media"))
                        {
                            list.items.push(SegmentUrlItem {
                                media,
                                media_range: attr_str(e, "mediaRange")
                                    .and_then(|r| parse_dash_range(&r)),
                            });
                        }
                    }
                    _ => {}
                }
            }
            Ok(Event::Empty(ref e)) => {
                let tag = local_name(e.name());
                match tag.as_str() {
                    "Representation" => {
                        let rep = RepresentationCtx {
                            id: attr_str(e, "id"),
                            bandwidth: attr_u64(e, "bandwidth"),
                            width: attr_u64(e, "width").map(|v| v as u32),
                            height: attr_u64(e, "height").map(|v| v as u32),
                            frame_rate: attr_str(e, "frameRate"),
                            codecs: attr_str(e, "codecs"),
                            mime_type: attr_str(e, "mimeType"),
                            audio_channels: None,
                            level: LevelContext::default(),
                        };
                        if let (Some(period), Some(adap)) =
                            (current_period.as_ref(), current_adaptation.as_ref())
                        {
                            if let Some(spec) = build_stream_spec(
                                manifest_url,
                                is_live,
                                mpd_duration_secs,
                                minimum_update_period_secs,
                                &mpd_level,
                                period,
                                adap,
                                &rep,
                                options,
                            )? {
                                specs.push(spec);
                            }
                        }
                    }
                    "ContentProtection" => {
                        apply_content_protection(
                            e,
                            current_level_mut(
                                &scope_stack,
                                &mut mpd_level,
                                &mut current_period,
                                &mut current_adaptation,
                                &mut current_rep,
                            ),
                        );
                    }
                    "Role" => {
                        if let (Some(adap), Some(val)) =
                            (current_adaptation.as_mut(), attr_str(e, "value"))
                        {
                            adap.role = Some(val);
                        }
                    }
                    "AudioChannelConfiguration" => {
                        if let (Some(rep), Some(val)) = (current_rep.as_mut(), attr_str(e, "value"))
                        {
                            rep.audio_channels = Some(val);
                        }
                    }
                    "SegmentTemplate" => {
                        let tpl = parse_segment_template_attrs(e);
                        current_level_mut(
                            &scope_stack,
                            &mut mpd_level,
                            &mut current_period,
                            &mut current_adaptation,
                            &mut current_rep,
                        )
                        .segment_template = Some(tpl);
                    }
                    "S" => {
                        if let Some(tpl) = active_template.as_mut() {
                            if let Some(d) = attr_u64(e, "d") {
                                tpl.timeline.push(TimelineEntry {
                                    start_time: attr_u64(e, "t"),
                                    duration: d,
                                    repeat: attr_str(e, "r")
                                        .and_then(|v| v.parse::<i64>().ok())
                                        .unwrap_or(0),
                                });
                            }
                        }
                    }
                    "Initialization" => {
                        let source_url = attr_str(e, "sourceURL");
                        let range = attr_str(e, "range").and_then(|r| parse_dash_range(&r));
                        if let Some(list) = active_list.as_mut() {
                            list.initialization_url = source_url;
                            list.initialization_range = range;
                        } else if let Some(base) = active_base.as_mut() {
                            base.initialization_url = source_url;
                            base.initialization_range = range;
                        }
                    }
                    "SegmentURL" => {
                        if let (Some(list), Some(media)) =
                            (active_list.as_mut(), attr_str(e, "media"))
                        {
                            list.items.push(SegmentUrlItem {
                                media,
                                media_range: attr_str(e, "mediaRange")
                                    .and_then(|r| parse_dash_range(&r)),
                            });
                        }
                    }
                    _ => {}
                }
            }
            Ok(Event::Text(ref e)) => {
                if in_base_url {
                    if let Ok(text) = e.xml_content(XmlVersion::Implicit1_0) {
                        base_url_buf.push_str(&text);
                    }
                }
            }
            Ok(Event::GeneralRef(ref e)) => {
                if in_base_url {
                    if let Ok(Some(ch)) = e.resolve_char_ref() {
                        base_url_buf.push(ch);
                    } else if let Ok(s) = std::str::from_utf8(e) {
                        if let Some(resolved) = quick_xml::escape::resolve_xml_entity(s) {
                            base_url_buf.push_str(resolved);
                        }
                    }
                }
            }
            Ok(Event::End(ref e)) => {
                let tag = local_name(e.name());
                match tag.as_str() {
                    "BaseURL" => {
                        if in_base_url {
                            let url_text = base_url_buf.trim().to_string();
                            if !url_text.is_empty() {
                                current_level_mut(
                                    &scope_stack,
                                    &mut mpd_level,
                                    &mut current_period,
                                    &mut current_adaptation,
                                    &mut current_rep,
                                )
                                .base_urls
                                .push(url_text);
                            }
                            base_url_buf.clear();
                            in_base_url = false;
                        }
                    }
                    "SegmentTemplate" => {
                        if let Some(tpl) = active_template.take() {
                            current_level_mut(
                                &scope_stack,
                                &mut mpd_level,
                                &mut current_period,
                                &mut current_adaptation,
                                &mut current_rep,
                            )
                            .segment_template = Some(tpl);
                        }
                    }
                    "SegmentList" => {
                        if let Some(list) = active_list.take() {
                            current_level_mut(
                                &scope_stack,
                                &mut mpd_level,
                                &mut current_period,
                                &mut current_adaptation,
                                &mut current_rep,
                            )
                            .segment_list = Some(list);
                        }
                    }
                    "SegmentBase" => {
                        if let Some(base) = active_base.take() {
                            current_level_mut(
                                &scope_stack,
                                &mut mpd_level,
                                &mut current_period,
                                &mut current_adaptation,
                                &mut current_rep,
                            )
                            .segment_base = Some(base);
                        }
                    }
                    "Representation" => {
                        scope_stack.pop();
                        if let (Some(period), Some(adap), Some(rep)) = (
                            current_period.as_ref(),
                            current_adaptation.as_ref(),
                            current_rep.take(),
                        ) {
                            if let Some(spec) = build_stream_spec(
                                manifest_url,
                                is_live,
                                mpd_duration_secs,
                                minimum_update_period_secs,
                                &mpd_level,
                                period,
                                adap,
                                &rep,
                                options,
                            )? {
                                specs.push(spec);
                            }
                        }
                    }
                    "AdaptationSet" => {
                        scope_stack.pop();
                        current_adaptation = None;
                    }
                    "Period" => {
                        scope_stack.pop();
                        current_period = None;
                    }
                    "MPD" => {
                        scope_stack.pop();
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

    Ok(specs)
}

#[allow(clippy::too_many_arguments)]
fn build_stream_spec(
    manifest_url: &str,
    is_live: bool,
    mpd_duration_secs: Option<f64>,
    refresh_interval: f64,
    mpd_level: &LevelContext,
    period: &PeriodCtx,
    adap: &AdaptationSetCtx,
    rep: &RepresentationCtx,
    options: &ExtractorOptions,
) -> Result<Option<StreamSpec>> {
    let mut resolved_base = manifest_url.to_string();
    for level in [mpd_level, &period.level, &adap.level, &rep.level] {
        if let Some(first_base) = level.base_urls.first() {
            resolved_base = combine_url(&resolved_base, first_base)?;
        }
    }

    let is_encrypted = mpd_level.is_encrypted
        || period.level.is_encrypted
        || adap.level.is_encrypted
        || rep.level.is_encrypted;

    let kid = rep
        .level
        .default_kid
        .clone()
        .or_else(|| adap.level.default_kid.clone())
        .or_else(|| period.level.default_kid.clone())
        .or_else(|| mpd_level.default_kid.clone());

    let encrypt_info = if is_encrypted || options.custom_key.is_some() {
        EncryptInfo {
            method: EncryptMethod::Cenc,
            key: options.custom_key.clone(),
            iv: options.custom_iv.clone(),
            key_uri: None,
            kid,
        }
    } else {
        EncryptInfo::default()
    };

    let merged_template = merge_templates(&[
        mpd_level.segment_template.as_ref(),
        period.level.segment_template.as_ref(),
        adap.level.segment_template.as_ref(),
        rep.level.segment_template.as_ref(),
    ]);

    let merged_list = merge_lists(&[
        mpd_level.segment_list.as_ref(),
        period.level.segment_list.as_ref(),
        adap.level.segment_list.as_ref(),
        rep.level.segment_list.as_ref(),
    ]);

    let merged_base = rep
        .level
        .segment_base
        .as_ref()
        .or(adap.level.segment_base.as_ref())
        .or(period.level.segment_base.as_ref())
        .or(mpd_level.segment_base.as_ref());

    let duration_secs = period.duration_secs.or(mpd_duration_secs).unwrap_or(0.0);
    let rep_id = rep.id.as_deref().unwrap_or("");
    let bandwidth = rep.bandwidth.unwrap_or(0);

    let mut media_init: Option<MediaSegment> = None;
    let mut segments: Vec<MediaSegment> = Vec::new();

    if let Some(tpl) = merged_template {
        if let Some(init_tpl) = &tpl.initialization {
            let rendered = render_dash_template(init_tpl, rep_id, bandwidth, 0, 0);
            let init_url = combine_url(&resolved_base, &rendered)?;
            media_init = Some(MediaSegment {
                index: 0,
                duration: 0.0,
                url: init_url,
                title: None,
                byte_range: None,
                encrypt_info: encrypt_info.clone(),
                is_discontinuity: false,
                downloaded_bytes: None,
            });
        }

        if let Some(media_tpl) = &tpl.media {
            let timescale = tpl.timescale.unwrap_or(1).max(1);
            let start_num = tpl.start_number.unwrap_or(1);

            if !tpl.timeline.is_empty() {
                let mut current_time: u64 = 0;
                let mut seg_num = start_num;
                let mut idx: u64 = 0;

                for entry in &tpl.timeline {
                    if let Some(t) = entry.start_time {
                        current_time = t;
                    }
                    // DASH `r` specifies extra repeats after the first segment (`r=0` => 1 segment).
                    let count = if entry.repeat >= 0 {
                        (entry.repeat as u64) + 1
                    } else {
                        1
                    };

                    for _ in 0..count {
                        let rendered = render_dash_template(
                            media_tpl,
                            rep_id,
                            bandwidth,
                            seg_num,
                            current_time,
                        );
                        let url = combine_url(&resolved_base, &rendered)?;
                        segments.push(MediaSegment {
                            index: idx,
                            duration: entry.duration as f64 / timescale as f64,
                            url,
                            title: None,
                            byte_range: None,
                            encrypt_info: encrypt_info.clone(),
                            is_discontinuity: false,
                            downloaded_bytes: None,
                        });
                        current_time = current_time.saturating_add(entry.duration);
                        seg_num += 1;
                        idx += 1;
                    }
                }
            } else if let Some(seg_dur_ticks) = tpl.duration {
                let seg_dur_secs = seg_dur_ticks as f64 / timescale as f64;
                let total_count = if duration_secs > 0.0 && seg_dur_secs > 0.0 {
                    (duration_secs / seg_dur_secs).ceil() as u64
                } else {
                    1
                };

                for i in 0..total_count {
                    let seg_num = start_num + i;
                    let time_ticks = i * seg_dur_ticks;
                    let rendered =
                        render_dash_template(media_tpl, rep_id, bandwidth, seg_num, time_ticks);
                    let url = combine_url(&resolved_base, &rendered)?;
                    segments.push(MediaSegment {
                        index: i,
                        duration: seg_dur_secs,
                        url,
                        title: None,
                        byte_range: None,
                        encrypt_info: encrypt_info.clone(),
                        is_discontinuity: false,
                        downloaded_bytes: None,
                    });
                }
            }
        }
    } else if let Some(list) = merged_list {
        if let Some(init_rel) = &list.initialization_url {
            let init_url = combine_url(&resolved_base, init_rel)?;
            media_init = Some(MediaSegment {
                index: 0,
                duration: 0.0,
                url: init_url,
                title: None,
                byte_range: list.initialization_range,
                encrypt_info: encrypt_info.clone(),
                is_discontinuity: false,
                downloaded_bytes: None,
            });
        }

        let timescale = list.timescale.unwrap_or(1).max(1);
        let seg_dur = list
            .duration
            .map(|d| d as f64 / timescale as f64)
            .unwrap_or(0.0);

        for (i, item) in list.items.iter().enumerate() {
            let url = combine_url(&resolved_base, &item.media)?;
            segments.push(MediaSegment {
                index: i as u64,
                duration: seg_dur,
                url,
                title: None,
                byte_range: item.media_range,
                encrypt_info: encrypt_info.clone(),
                is_discontinuity: false,
                downloaded_bytes: None,
            });
        }
    } else {
        // Single-file Representation using BaseURL and optional SegmentBase byte ranges.
        if let Some(base) = merged_base {
            if let Some(init_range) = base.initialization_range {
                let init_url = match &base.initialization_url {
                    Some(u) => combine_url(&resolved_base, u)?,
                    None => resolved_base.clone(),
                };
                media_init = Some(MediaSegment {
                    index: 0,
                    duration: 0.0,
                    url: init_url,
                    title: None,
                    byte_range: Some(init_range),
                    encrypt_info: encrypt_info.clone(),
                    is_discontinuity: false,
                    downloaded_bytes: None,
                });
            }
        }

        segments.push(MediaSegment {
            index: 0,
            duration: duration_secs,
            url: resolved_base.clone(),
            title: None,
            byte_range: None,
            encrypt_info,
            is_discontinuity: false,
            downloaded_bytes: None,
        });
    }

    let mime_type = rep
        .mime_type
        .as_deref()
        .or(adap.mime_type.as_deref())
        .unwrap_or("");
    let content_type = adap.content_type.as_deref().unwrap_or("");
    let codecs = rep.codecs.clone().or_else(|| adap.codecs.clone());
    let media_type = infer_dash_media_type(content_type, mime_type, codecs.as_deref());

    let resolution = match (rep.width, rep.height) {
        (Some(w), Some(h)) => Some(format!("{w}x{h}")),
        _ => None,
    };

    let frame_rate = rep
        .frame_rate
        .as_deref()
        .or(adap.frame_rate.as_deref())
        .and_then(parse_frame_rate);

    let extension = infer_dash_extension(media_type, mime_type, codecs.as_deref());
    let total_duration = if !segments.is_empty() {
        segments.iter().map(|s| s.duration).sum()
    } else {
        duration_secs
    };

    let playlist = Playlist {
        url: manifest_url.to_string(),
        is_live,
        refresh_interval,
        total_duration,
        media_init,
        media_parts: vec![MediaPart {
            media_segments: segments,
        }],
    };

    Ok(Some(StreamSpec {
        media_type,
        group_id: adap.id.clone(),
        language: adap.lang.clone(),
        name: rep.id.clone(),
        default: adap.role.as_deref().map(|r| r.eq_ignore_ascii_case("main")),
        autoselect: None,
        characteristics: adap.role.clone(),
        bandwidth: rep.bandwidth,
        codecs,
        resolution,
        frame_rate,
        channels: rep.audio_channels.clone(),
        extension: Some(extension),
        url: manifest_url.to_string(),
        original_url: manifest_url.to_string(),
        playlist: Some(playlist),
        period_id: period.id.clone(),
    }))
}

fn render_dash_template(
    template: &str,
    rep_id: &str,
    bandwidth: u64,
    number: u64,
    time: u64,
) -> String {
    let mut out = template
        .replace("$$", " ")
        .replace("$RepresentationID$", rep_id)
        .replace("$Bandwidth$", &bandwidth.to_string())
        .replace("$Number$", &number.to_string())
        .replace("$Time$", &time.to_string());

    out = replace_formatted_token(&out, "$Number%", number);
    out = replace_formatted_token(&out, "$Time%", time);
    out.replace(' ', "$")
}

/// Expands printf-style width specifiers such as `$Number%05d$` or `$Time%06d$`.
fn replace_formatted_token(input: &str, prefix: &str, value: u64) -> String {
    let mut result = input.to_string();
    while let Some(start) = result.find(prefix) {
        let rest = &result[start + prefix.len()..];
        let Some(end_rel) = rest.find('$') else {
            break;
        };
        let fmt_spec = &rest[..end_rel];
        let digits: String = fmt_spec
            .chars()
            .take_while(|c| c.is_ascii_digit())
            .collect();
        let width = digits.parse::<usize>().unwrap_or(1);
        let formatted = format!("{value:0>width$}");
        result.replace_range(start..start + prefix.len() + end_rel + 1, &formatted);
    }
    result
}

fn merge_templates(chain: &[Option<&SegmentTemplate>]) -> Option<SegmentTemplate> {
    let mut acc: Option<SegmentTemplate> = None;
    for item in chain.iter().flatten() {
        acc = Some(item.merge_over(acc.as_ref()));
    }
    acc
}

fn merge_lists(chain: &[Option<&SegmentList>]) -> Option<SegmentList> {
    let mut acc: Option<SegmentList> = None;
    for item in chain.iter().flatten() {
        acc = Some(item.merge_over(acc.as_ref()));
    }
    acc
}

fn apply_content_protection(e: &BytesStart<'_>, level: &mut LevelContext) {
    level.is_encrypted = true;
    if let Some(kid_raw) = attr_str(e, "default_KID") {
        let normalized = kid_raw.replace('-', "").to_ascii_lowercase();
        if !normalized.is_empty() {
            level.default_kid = Some(normalized);
        }
    }
}

fn current_level_mut<'a>(
    stack: &[Scope],
    mpd: &'a mut LevelContext,
    period: &'a mut Option<PeriodCtx>,
    adap: &'a mut Option<AdaptationSetCtx>,
    rep: &'a mut Option<RepresentationCtx>,
) -> &'a mut LevelContext {
    match stack.last().copied().unwrap_or(Scope::Mpd) {
        Scope::Representation => rep.as_mut().map(|r| &mut r.level).unwrap_or(mpd),
        Scope::AdaptationSet => adap.as_mut().map(|a| &mut a.level).unwrap_or(mpd),
        Scope::Period => period.as_mut().map(|p| &mut p.level).unwrap_or(mpd),
        Scope::Mpd => mpd,
    }
}

fn parse_segment_template_attrs(e: &BytesStart<'_>) -> SegmentTemplate {
    SegmentTemplate {
        timescale: attr_u64(e, "timescale"),
        duration: attr_u64(e, "duration"),
        start_number: attr_u64(e, "startNumber"),
        initialization: attr_str(e, "initialization"),
        media: attr_str(e, "media"),
        timeline: Vec::new(),
    }
}

fn parse_dash_range(raw: &str) -> Option<ByteRange> {
    let (start_s, end_s) = raw.trim().split_once('-')?;
    let start: u64 = start_s.parse().ok()?;
    let end: u64 = end_s.parse().ok()?;
    Some(ByteRange {
        start,
        length: end.saturating_sub(start) + 1,
    })
}

fn parse_frame_rate(raw: &str) -> Option<f64> {
    if let Some((num_s, den_s)) = raw.split_once('/') {
        let num: f64 = num_s.parse().ok()?;
        let den: f64 = den_s.parse().ok()?;
        if den > 0.0 {
            return Some(num / den);
        }
    }
    raw.parse().ok()
}

fn infer_dash_media_type(
    content_type: &str,
    mime_type: &str,
    codecs: Option<&str>,
) -> Option<MediaType> {
    let ct = content_type.to_ascii_lowercase();
    let mt = mime_type.to_ascii_lowercase();

    if ct == "video" || mt.starts_with("video/") {
        return Some(MediaType::Video);
    }
    if ct == "audio" || mt.starts_with("audio/") {
        return Some(MediaType::Audio);
    }
    if ct == "text" || mt.starts_with("text/") || mt.contains("ttml") || mt.contains("vtt") {
        return Some(MediaType::Subtitles);
    }
    if let Some(c) = codecs {
        let cl = c.to_ascii_lowercase();
        if cl.starts_with("avc")
            || cl.starts_with("hev")
            || cl.starts_with("hvc")
            || cl.starts_with("vp9")
            || cl.starts_with("av01")
        {
            return Some(MediaType::Video);
        }
        if cl.starts_with("mp4a")
            || cl.starts_with("ac-3")
            || cl.starts_with("ec-3")
            || cl.starts_with("opus")
        {
            return Some(MediaType::Audio);
        }
        if cl.starts_with("wvtt") || cl.starts_with("stpp") {
            return Some(MediaType::Subtitles);
        }
    }
    None
}

fn infer_dash_extension(
    media_type: Option<MediaType>,
    mime_type: &str,
    codecs: Option<&str>,
) -> String {
    let mt = mime_type.to_ascii_lowercase();
    let cl = codecs.unwrap_or("").to_ascii_lowercase();

    if mt.contains("vtt") || cl.contains("wvtt") {
        return "vtt".to_string();
    }
    if mt.contains("ttml") || cl.contains("stpp") {
        return "ttml".to_string();
    }
    match media_type {
        Some(MediaType::Audio) => "m4a".to_string(),
        Some(MediaType::Subtitles) => "vtt".to_string(),
        _ => "mp4".to_string(),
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

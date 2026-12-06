use crate::common::entity::{
    ByteRange, EncryptInfo, EncryptMethod, ExtractorContext, ExtractorType, MediaPart,
    MediaSegment, MediaType, Playlist, StreamSpec,
};
use crate::common::http::HttpClient;
use crate::common::util::{combine_url, parse_iso8601_duration};
use crate::error::{M3u8dlError, Result};
use crate::parser::extractor::{ExtractorOptions, StreamExtractor};
use async_trait::async_trait;
use quick_xml::Reader;
use quick_xml::events::{BytesStart, Event};
use std::collections::HashMap;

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
        let (raw_xml, resolved_url) = self.http.get_text(&spec.url).await?;
        let base_url = self
            .options
            .base_url_override
            .clone()
            .unwrap_or(resolved_url);

        let refreshed = parse_mpd(&raw_xml, &base_url, &self.options)?;

        let matched = refreshed
            .into_iter()
            .find(|s| {
                s.media_type == spec.media_type
                    && s.group_id == spec.group_id
                    && s.bandwidth == spec.bandwidth
                    && s.language == spec.language
            })
            .ok_or_else(|| {
                M3u8dlError::Parse("Matching DASH representation lost on refresh".into())
            })?;

        if let Some(pl) = matched.playlist {
            spec.playlist = Some(pl.clone());
            Ok(pl)
        } else {
            Err(M3u8dlError::Parse(
                "Refreshed DASH stream contained no playlist".into(),
            ))
        }
    }
}

#[derive(Debug, Clone, Default)]
struct SegmentTemplate {
    timescale: u64,
    duration: Option<u64>,
    start_number: u64,
    media: Option<String>,
    initialization: Option<String>,
    timeline: Vec<TimelineEntry>,
}

#[derive(Debug, Clone, Copy)]
struct TimelineEntry {
    /// Start time (`t`) in timescale units.
    t: Option<u64>,
    /// Duration (`d`) in timescale units.
    d: u64,
    /// Repeat count (`r`); negative values in dynamic MPD indicate open-ended repeats.
    r: i64,
}

#[derive(Debug, Clone, Default)]
struct SegmentList {
    timescale: u64,
    duration: Option<u64>,
    start_number: u64,
    initialization: Option<(String, Option<ByteRange>)>,
    segments: Vec<(String, Option<ByteRange>)>,
}

#[derive(Debug, Clone, Default)]
struct InheritanceScope {
    base_url: String,
    mime_type: Option<String>,
    codecs: Option<String>,
    bandwidth: Option<u64>,
    width: Option<u32>,
    height: Option<u32>,
    frame_rate: Option<f64>,
    lang: Option<String>,
    channels: Option<String>,
    role: Option<String>,
    kid: Option<String>,
    is_encrypted: bool,
    template: Option<SegmentTemplate>,
    list: Option<SegmentList>,
    single_base_range: Option<ByteRange>,
}

/// Parses an MPEG-DASH MPD XML document into selectable `StreamSpec` tracks with populated segments.
pub fn parse_mpd(
    xml: &str,
    manifest_url: &str,
    options: &ExtractorOptions,
) -> Result<Vec<StreamSpec>> {
    let mut reader = Reader::from_str(xml);
    reader.config_mut().trim_text(true);

    let mut is_dynamic = false;
    let mut mpd_duration = 0.0;
    let mut min_update_period = 4.0;

    let mut period_idx = 0usize;
    let mut period_id: Option<String> = None;
    let mut period_duration: Option<f64> = None;

    // Hierarchy stack: [MPD, Period, AdaptationSet, Representation]
    let mut stack: Vec<(String, InheritanceScope)> = Vec::new();
    let mut streams: Vec<StreamSpec> = Vec::new();

    let mut buf = Vec::new();
    let mut in_base_url = false;
    let mut in_timeline = false;
    let mut in_seg_list = false;

    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(ref e)) => {
                let name = local_name(e);
                let mut current =
                    stack
                        .last()
                        .map(|(_, s)| s.clone())
                        .unwrap_or_else(|| InheritanceScope {
                            base_url: manifest_url.to_string(),
                            ..Default::default()
                        });

                match name.as_str() {
                    "MPD" => {
                        if let Some(t) = attr_str(e, "type") {
                            is_dynamic = t.eq_ignore_ascii_case("dynamic");
                        }
                        if let Some(dur) = attr_str(e, "mediaPresentationDuration")
                            .and_then(|v| parse_iso8601_duration(&v))
                        {
                            mpd_duration = dur;
                        }
                        if let Some(upd) = attr_str(e, "minimumUpdatePeriod")
                            .and_then(|v| parse_iso8601_duration(&v))
                        {
                            min_update_period = upd.max(1.0);
                        }
                        stack.push((name, current));
                    }
                    "Period" => {
                        period_id = attr_str(e, "id").or_else(|| Some(period_idx.to_string()));
                        period_duration =
                            attr_str(e, "duration").and_then(|v| parse_iso8601_duration(&v));
                        period_idx += 1;
                        stack.push((name, current));
                    }
                    "AdaptationSet" | "Representation" => {
                        apply_track_attrs(e, &mut current);
                        stack.push((name, current));
                    }
                    "BaseURL" => {
                        in_base_url = true;
                        stack.push((name, current));
                    }
                    "SegmentTemplate" => {
                        let mut tpl = current.template.clone().unwrap_or(SegmentTemplate {
                            timescale: 1,
                            start_number: 1,
                            ..Default::default()
                        });
                        apply_template_attrs(e, &mut tpl);
                        current.template = Some(tpl);
                        if let Some((_, top)) = stack.last_mut() {
                            top.template = current.template.clone();
                        }
                        stack.push((name, current));
                    }
                    "SegmentTimeline" => {
                        in_timeline = true;
                        stack.push((name, current));
                    }
                    "SegmentList" => {
                        in_seg_list = true;
                        let mut sl = current.list.clone().unwrap_or(SegmentList {
                            timescale: 1,
                            start_number: 1,
                            ..Default::default()
                        });
                        if let Some(ts) = attr_u64(e, "timescale") {
                            sl.timescale = ts.max(1);
                        }
                        if let Some(d) = attr_u64(e, "duration") {
                            sl.duration = Some(d);
                        }
                        if let Some(sn) = attr_u64(e, "startNumber") {
                            sl.start_number = sn;
                        }
                        current.list = Some(sl);
                        if let Some((_, top)) = stack.last_mut() {
                            top.list = current.list.clone();
                        }
                        stack.push((name, current));
                    }
                    "ContentProtection" => {
                        current.is_encrypted = true;
                        if let Some(kid) = extract_kid(e) {
                            current.kid = Some(kid);
                        }
                        if let Some((_, top)) = stack.last_mut() {
                            top.is_encrypted = true;
                            if current.kid.is_some() {
                                top.kid = current.kid.clone();
                            }
                        }
                        stack.push((name, current));
                    }
                    _ => {
                        stack.push((name, current));
                    }
                }
            }
            Ok(Event::Empty(ref e)) => {
                let name = local_name(e);
                match name.as_str() {
                    "SegmentTemplate" => {
                        if let Some((_, top)) = stack.last_mut() {
                            let mut tpl = top.template.clone().unwrap_or(SegmentTemplate {
                                timescale: 1,
                                start_number: 1,
                                ..Default::default()
                            });
                            apply_template_attrs(e, &mut tpl);
                            top.template = Some(tpl);
                        }
                    }
                    "S" if in_timeline => {
                        if let Some(d) = attr_u64(e, "d") {
                            let entry = TimelineEntry {
                                t: attr_u64(e, "t"),
                                d,
                                r: attr_i64(e, "r").unwrap_or(0),
                            };
                            // Propagate timeline entries down to the enclosing AdaptationSet/Representation.
                            for (_, scope) in stack.iter_mut().rev() {
                                if let Some(ref mut tpl) = scope.template {
                                    tpl.timeline.push(entry);
                                    break;
                                }
                            }
                        }
                    }
                    "Initialization" => {
                        let source = attr_str(e, "sourceURL");
                        let range = attr_str(e, "range").and_then(|r| parse_dash_range(&r));
                        if in_seg_list {
                            for (_, scope) in stack.iter_mut().rev() {
                                if let Some(ref mut sl) = scope.list {
                                    sl.initialization = Some((source.unwrap_or_default(), range));
                                    break;
                                }
                            }
                        } else if let Some((_, top)) = stack.last_mut() {
                            top.single_base_range = range;
                        }
                    }
                    "SegmentURL" if in_seg_list => {
                        let media = attr_str(e, "media").unwrap_or_default();
                        let range = attr_str(e, "mediaRange").and_then(|r| parse_dash_range(&r));
                        for (_, scope) in stack.iter_mut().rev() {
                            if let Some(ref mut sl) = scope.list {
                                sl.segments.push((media, range));
                                break;
                            }
                        }
                    }
                    "ContentProtection" => {
                        if let Some((_, top)) = stack.last_mut() {
                            top.is_encrypted = true;
                            if let Some(kid) = extract_kid(e) {
                                top.kid = Some(kid);
                            }
                        }
                    }
                    "AudioChannelConfiguration" => {
                        if let Some(val) = attr_str(e, "value")
                            && let Some((_, top)) = stack.last_mut()
                        {
                            top.channels = Some(val);
                        }
                    }
                    "Role" => {
                        if let Some(val) = attr_str(e, "value")
                            && let Some((_, top)) = stack.last_mut()
                        {
                            top.role = Some(val);
                        }
                    }
                    "Representation" => {
                        let mut scope = stack.last().map(|(_, s)| s.clone()).unwrap_or_else(|| {
                            InheritanceScope {
                                base_url: manifest_url.to_string(),
                                ..Default::default()
                            }
                        });
                        apply_track_attrs(e, &mut scope);
                        let effective_dur = period_duration.unwrap_or(mpd_duration);
                        if let Some(spec) = build_stream_spec(
                            &scope,
                            manifest_url,
                            is_dynamic,
                            min_update_period,
                            effective_dur,
                            period_id.clone(),
                            options,
                        )? {
                            streams.push(spec);
                        }
                    }
                    _ => {}
                }
            }
            Ok(Event::Text(ref e)) => {
                if in_base_url {
                    let raw = e.unescape().unwrap_or_default().trim().to_string();
                    if !raw.is_empty() {
                        // Update BaseURL on both the BaseURL node and its parent container.
                        let parent_base = stack
                            .iter()
                            .rev()
                            .nth(1)
                            .map(|(_, s)| s.base_url.clone())
                            .unwrap_or_else(|| manifest_url.to_string());
                        if let Ok(resolved) = combine_url(&parent_base, &raw) {
                            if let Some((_, top)) = stack.last_mut() {
                                top.base_url = resolved.clone();
                            }
                            if let Some((_, parent)) = stack.iter_mut().rev().nth(1) {
                                parent.base_url = resolved;
                            }
                        }
                    }
                }
            }
            Ok(Event::End(ref e)) => {
                let name = local_name(e);
                match name.as_str() {
                    "BaseURL" => in_base_url = false,
                    "SegmentTimeline" => in_timeline = false,
                    "SegmentList" => in_seg_list = false,
                    "Representation" => {
                        if let Some((_, scope)) = stack.last() {
                            let effective_dur = period_duration.unwrap_or(mpd_duration);
                            if let Some(spec) = build_stream_spec(
                                scope,
                                manifest_url,
                                is_dynamic,
                                min_update_period,
                                effective_dur,
                                period_id.clone(),
                                options,
                            )? {
                                streams.push(spec);
                            }
                        }
                    }
                    _ => {}
                }
                stack.pop();
            }
            Ok(Event::Eof) => break,
            Err(e) => return Err(M3u8dlError::Xml(e)),
            _ => {}
        }
        buf.clear();
    }

    Ok(streams)
}

fn build_stream_spec(
    scope: &InheritanceScope,
    manifest_url: &str,
    is_dynamic: bool,
    refresh_interval: f64,
    total_duration: f64,
    period_id: Option<String>,
    options: &ExtractorOptions,
) -> Result<Option<StreamSpec>> {
    let rep_id = scope.role.clone().unwrap_or_default();
    let mut vars = HashMap::new();
    if let Some(bw) = scope.bandwidth {
        vars.insert("Bandwidth", bw.to_string());
    }

    let media_type = infer_media_type(scope.mime_type.as_deref(), scope.codecs.as_deref());
    let extension = infer_extension(scope.mime_type.as_deref(), scope.codecs.as_deref());

    let encrypt_info = if scope.is_encrypted || options.custom_key.is_some() {
        EncryptInfo {
            method: EncryptMethod::Cenc,
            key: options.custom_key.clone(),
            iv: options.custom_iv.clone(),
            key_uri: None,
            kid: scope.kid.clone(),
        }
    } else {
        EncryptInfo::default()
    };

    let (media_init, segments, computed_duration) = if let Some(ref tpl) = scope.template {
        expand_segment_template(tpl, &scope.base_url, &vars, total_duration, &encrypt_info)?
    } else if let Some(ref sl) = scope.list {
        expand_segment_list(sl, &scope.base_url, &encrypt_info)?
    } else {
        // Single-file Representation using BaseURL directly (common for WebVTT/TTML subtitles).
        let seg = MediaSegment {
            index: 0,
            duration: total_duration,
            url: scope.base_url.clone(),
            title: None,
            byte_range: None,
            encrypt_info: encrypt_info.clone(),
            is_discontinuity: false,
            downloaded_bytes: None,
        };
        (None, vec![seg], total_duration)
    };

    let final_duration = if total_duration > 0.0 {
        total_duration
    } else {
        computed_duration
    };

    let playlist = Playlist {
        url: manifest_url.to_string(),
        is_live: is_dynamic,
        refresh_interval,
        total_duration: final_duration,
        media_init,
        media_parts: vec![MediaPart {
            media_segments: segments,
        }],
    };

    let resolution = match (scope.width, scope.height) {
        (Some(w), Some(h)) => Some(format!("{w}x{h}")),
        _ => None,
    };

    Ok(Some(StreamSpec {
        media_type,
        group_id: scope.role.clone(),
        language: scope.lang.clone(),
        name: if rep_id.is_empty() {
            None
        } else {
            Some(rep_id)
        },
        default: None,
        autoselect: None,
        characteristics: scope.role.clone(),
        bandwidth: scope.bandwidth,
        codecs: scope.codecs.clone(),
        resolution,
        frame_rate: scope.frame_rate,
        channels: scope.channels.clone(),
        extension: Some(extension),
        url: manifest_url.to_string(),
        original_url: manifest_url.to_string(),
        playlist: Some(playlist),
        period_id,
    }))
}

fn expand_segment_template(
    tpl: &SegmentTemplate,
    base_url: &str,
    vars: &HashMap<&str, String>,
    total_duration: f64,
    encrypt_info: &EncryptInfo,
) -> Result<(Option<MediaSegment>, Vec<MediaSegment>, f64)> {
    let timescale = tpl.timescale.max(1) as f64;

    let media_init = if let Some(ref init_tpl) = tpl.initialization {
        let rendered = render_dash_template(init_tpl, vars, None, None);
        let url = combine_url(base_url, &rendered)?;
        Some(MediaSegment {
            index: 0,
            duration: 0.0,
            url,
            title: None,
            byte_range: None,
            encrypt_info: encrypt_info.clone(),
            is_discontinuity: false,
            downloaded_bytes: None,
        })
    } else {
        None
    };

    let Some(ref media_tpl) = tpl.media else {
        return Ok((media_init, Vec::new(), 0.0));
    };

    let mut segments = Vec::new();
    let mut sum_duration = 0.0;

    if !tpl.timeline.is_empty() {
        let mut current_time = 0u64;
        let mut seg_num = tpl.start_number;

        for entry in &tpl.timeline {
            if let Some(t) = entry.t {
                current_time = t;
            }
            let repeat_count = if entry.r < 0 { 1 } else { (entry.r + 1) as u64 };
            let seg_dur = entry.d as f64 / timescale;

            for _ in 0..repeat_count {
                let rendered =
                    render_dash_template(media_tpl, vars, Some(seg_num), Some(current_time));
                let url = combine_url(base_url, &rendered)?;
                segments.push(MediaSegment {
                    index: seg_num,
                    duration: seg_dur,
                    url,
                    title: None,
                    byte_range: None,
                    encrypt_info: encrypt_info.clone(),
                    is_discontinuity: false,
                    downloaded_bytes: None,
                });
                current_time += entry.d;
                seg_num += 1;
                sum_duration += seg_dur;
            }
        }
    } else if let Some(raw_dur) = tpl.duration {
        let seg_dur = raw_dur as f64 / timescale;
        let count = if total_duration > 0.0 && seg_dur > 0.0 {
            (total_duration / seg_dur).ceil() as u64
        } else {
            1
        };

        for idx in 0..count {
            let seg_num = tpl.start_number + idx;
            let time = idx * raw_dur;
            let rendered = render_dash_template(media_tpl, vars, Some(seg_num), Some(time));
            let url = combine_url(base_url, &rendered)?;
            segments.push(MediaSegment {
                index: seg_num,
                duration: seg_dur,
                url,
                title: None,
                byte_range: None,
                encrypt_info: encrypt_info.clone(),
                is_discontinuity: false,
                downloaded_bytes: None,
            });
            sum_duration += seg_dur;
        }
    }

    Ok((media_init, segments, sum_duration))
}

fn expand_segment_list(
    sl: &SegmentList,
    base_url: &str,
    encrypt_info: &EncryptInfo,
) -> Result<(Option<MediaSegment>, Vec<MediaSegment>, f64)> {
    let timescale = sl.timescale.max(1) as f64;
    let seg_dur = sl.duration.map(|d| d as f64 / timescale).unwrap_or(0.0);

    let media_init = if let Some((ref rel, range)) = sl.initialization {
        let url = if rel.is_empty() {
            base_url.to_string()
        } else {
            combine_url(base_url, rel)?
        };
        Some(MediaSegment {
            index: 0,
            duration: 0.0,
            url,
            title: None,
            byte_range: range,
            encrypt_info: encrypt_info.clone(),
            is_discontinuity: false,
            downloaded_bytes: None,
        })
    } else {
        None
    };

    let mut segments = Vec::with_capacity(sl.segments.len());
    for (i, (rel, range)) in sl.segments.iter().enumerate() {
        let url = if rel.is_empty() {
            base_url.to_string()
        } else {
            combine_url(base_url, rel)?
        };
        segments.push(MediaSegment {
            index: sl.start_number + i as u64,
            duration: seg_dur,
            url,
            title: None,
            byte_range: *range,
            encrypt_info: encrypt_info.clone(),
            is_discontinuity: false,
            downloaded_bytes: None,
        });
    }

    let sum_duration = seg_dur * segments.len() as f64;
    Ok((media_init, segments, sum_duration))
}

/// Replaces DASH template identifiers (`$Number$`, `$Number%05d$`, `$Time$`, `$Bandwidth$`, `$$`).
fn render_dash_template(
    template: &str,
    vars: &HashMap<&str, String>,
    number: Option<u64>,
    time: Option<u64>,
) -> String {
    let mut out = String::with_capacity(template.len() + 16);
    let mut chars = template.chars().peekable();

    while let Some(ch) = chars.next() {
        if ch != '$' {
            out.push(ch);
            continue;
        }

        let mut token = String::new();
        while let Some(&next) = chars.peek() {
            chars.next();
            if next == '$' {
                break;
            }
            token.push(next);
        }

        if token.is_empty() {
            out.push('$');
            continue;
        }

        let (key, fmt) = match token.split_once('%') {
            Some((k, f)) => (k, Some(f)),
            None => (token.as_str(), None),
        };

        match key {
            "Number" => {
                if let Some(n) = number {
                    out.push_str(&format_dash_num(n, fmt));
                }
            }
            "Time" => {
                if let Some(t) = time {
                    out.push_str(&format_dash_num(t, fmt));
                }
            }
            other => {
                if let Some(val) = vars.get(other) {
                    out.push_str(val);
                }
            }
        }
    }

    out
}

fn format_dash_num(val: u64, fmt: Option<&str>) -> String {
    if let Some(f) = fmt
        && let Some(width_str) = f.strip_prefix('0').and_then(|s| s.strip_suffix('d'))
        && let Ok(width) = width_str.parse::<usize>()
    {
        return format!("{val:0width$}");
    }
    val.to_string()
}

fn apply_track_attrs(e: &BytesStart, scope: &mut InheritanceScope) {
    if let Some(id) = attr_str(e, "id") {
        scope.role = Some(id);
    }
    if let Some(mime) = attr_str(e, "mimeType") {
        scope.mime_type = Some(mime);
    }
    if let Some(codecs) = attr_str(e, "codecs") {
        scope.codecs = Some(codecs);
    }
    if let Some(bw) = attr_u64(e, "bandwidth") {
        scope.bandwidth = Some(bw);
    }
    if let Some(w) = attr_u64(e, "width") {
        scope.width = Some(w as u32);
    }
    if let Some(h) = attr_u64(e, "height") {
        scope.height = Some(h as u32);
    }
    if let Some(fr) = attr_str(e, "frameRate").and_then(|v| parse_frame_rate(&v)) {
        scope.frame_rate = Some(fr);
    }
    if let Some(lang) = attr_str(e, "lang") {
        scope.lang = Some(lang);
    }
}

fn apply_template_attrs(e: &BytesStart, tpl: &mut SegmentTemplate) {
    if let Some(ts) = attr_u64(e, "timescale") {
        tpl.timescale = ts.max(1);
    }
    if let Some(d) = attr_u64(e, "duration") {
        tpl.duration = Some(d);
    }
    if let Some(sn) = attr_u64(e, "startNumber") {
        tpl.start_number = sn;
    }
    if let Some(m) = attr_str(e, "media") {
        tpl.media = Some(m);
    }
    if let Some(init) = attr_str(e, "initialization") {
        tpl.initialization = Some(init);
    }
}

fn extract_kid(e: &BytesStart) -> Option<String> {
    attr_str(e, "default_KID")
        .or_else(|| attr_str(e, "cenc:default_KID"))
        .map(|k| k.replace('-', "").to_ascii_lowercase())
}

fn parse_frame_rate(raw: &str) -> Option<f64> {
    if let Some((num, den)) = raw.split_once('/') {
        let n: f64 = num.parse().ok()?;
        let d: f64 = den.parse().ok()?;
        if d > 0.0 {
            return Some((n / d * 1000.0).round() / 1000.0);
        }
    }
    raw.parse().ok()
}

fn parse_dash_range(raw: &str) -> Option<ByteRange> {
    let (start_s, end_s) = raw.trim().split_once('-')?;
    let start: u64 = start_s.parse().ok()?;
    let end: u64 = end_s.parse().ok()?;
    if end >= start {
        Some(ByteRange {
            start,
            length: end - start + 1,
        })
    } else {
        None
    }
}

fn infer_media_type(mime: Option<&str>, codecs: Option<&str>) -> Option<MediaType> {
    if let Some(m) = mime {
        let lower = m.to_ascii_lowercase();
        if lower.starts_with("video/") {
            return Some(MediaType::Video);
        }
        if lower.starts_with("audio/") {
            return Some(MediaType::Audio);
        }
        if lower.starts_with("text/") || lower.contains("ttml") || lower.contains("vtt") {
            return Some(MediaType::Subtitles);
        }
    }
    if let Some(c) = codecs {
        let lower = c.to_ascii_lowercase();
        if lower.starts_with("avc")
            || lower.starts_with("hev")
            || lower.starts_with("hvc")
            || lower.starts_with("vp9")
            || lower.starts_with("av01")
        {
            return Some(MediaType::Video);
        }
        if lower.starts_with("mp4a")
            || lower.starts_with("ac-3")
            || lower.starts_with("ec-3")
            || lower.starts_with("opus")
        {
            return Some(MediaType::Audio);
        }
        if lower.starts_with("wvtt") || lower.starts_with("stpp") {
            return Some(MediaType::Subtitles);
        }
    }
    None
}

fn infer_extension(mime: Option<&str>, codecs: Option<&str>) -> String {
    if let Some(m) = mime {
        let lower = m.to_ascii_lowercase();
        if lower.contains("vtt") || codecs.is_some_and(|c| c.contains("wvtt")) {
            return "vtt".to_string();
        }
        if lower.contains("ttml") || codecs.is_some_and(|c| c.contains("stpp")) {
            return "ttml".to_string();
        }
        if lower.starts_with("audio/") {
            return "m4a".to_string();
        }
    }
    "mp4".to_string()
}

fn local_name(e: &BytesStart) -> String {
    let qname = e.name();
    let raw = std::str::from_utf8(qname.as_ref()).unwrap_or_default();
    raw.rsplit_once(':')
        .map_or(raw, |(_, local)| local)
        .to_string()
}

fn attr_str(e: &BytesStart, key: &str) -> Option<String> {
    e.attributes().flatten().find_map(|a| {
        let k = std::str::from_utf8(a.key.as_ref()).ok()?;
        let local = k.rsplit_once(':').map_or(k, |(_, l)| l);
        if k == key || local == key {
            a.unescape_value().ok().map(|v| v.into_owned())
        } else {
            None
        }
    })
}

fn attr_u64(e: &BytesStart, key: &str) -> Option<u64> {
    attr_str(e, key)?.parse().ok()
}

fn attr_i64(e: &BytesStart, key: &str) -> Option<i64> {
    attr_str(e, key)?.parse().ok()
}

use m3u8dl::common::entity::{EncryptMethod, ExtractorContext, ExtractorType, MediaType};
use m3u8dl::common::http::{HttpClient, HttpConfig};
use m3u8dl::parser::dash::parse_mpd;
use m3u8dl::parser::extractor::{ExtractorOptions, StreamExtractor, detect_extractor_type};
use m3u8dl::parser::hls::HlsExtractor;
use m3u8dl::parser::mss::parse_ism;
use std::collections::HashMap;

fn test_http_client() -> HttpClient {
    HttpClient::new(&HttpConfig::default()).expect("default http client")
}

#[test]
fn detects_manifest_types_from_content_and_url() {
    assert_eq!(
        detect_extractor_type(
            "\u{feff}#EXTM3U\n#EXT-X-VERSION:3",
            "https://example.com/live"
        )
        .unwrap(),
        ExtractorType::Hls
    );
    assert_eq!(
        detect_extractor_type(
            "<MPD xmlns=\"urn:mpeg:dash:schema:mpd:2011\">",
            "https://example.com/stream"
        )
        .unwrap(),
        ExtractorType::MpegDash
    );
    assert_eq!(
        detect_extractor_type(
            "<SmoothStreamingMedia MajorVersion=\"2\">",
            "https://example.com/Manifest"
        )
        .unwrap(),
        ExtractorType::Mss
    );
    assert_eq!(
        detect_extractor_type("fallback", "https://example.com/video/index.m3u8?token=abc")
            .unwrap(),
        ExtractorType::Hls
    );
    assert_eq!(
        detect_extractor_type("fallback", "https://example.com/video/manifest.mpd").unwrap(),
        ExtractorType::MpegDash
    );
    assert_eq!(
        detect_extractor_type("fallback", "https://example.com/video.ism/Manifest").unwrap(),
        ExtractorType::Mss
    );
    assert!(detect_extractor_type("unknown body", "https://example.com/blob").is_err());
}

#[tokio::test]
async fn parses_hls_master_playlist() {
    let manifest = r#"#EXTM3U
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID="aac",NAME="English",LANGUAGE="en",DEFAULT=YES,AUTOSELECT=YES,URI="audio_en/prog.m3u8"
#EXT-X-MEDIA:TYPE=SUBTITLES,GROUP-ID="subs",NAME="Indonesian",LANGUAGE="id",URI="subs_id/prog.m3u8"
#EXT-X-STREAM-INF:BANDWIDTH=2500000,RESOLUTION=1280x720,FRAME-RATE=29.97,CODECS="avc1.64001f,mp4a.40.2",AUDIO="aac",SUBTITLES="subs"
video_720p/prog.m3u8
#EXT-X-STREAM-INF:BANDWIDTH=5000000,RESOLUTION=1920x1080,FRAME-RATE=60.0,CODECS="avc1.640028,mp4a.40.2",AUDIO="aac"
video_1080p/prog.m3u8
"#;

    let extractor = HlsExtractor::new(test_http_client(), ExtractorOptions::default());
    let ctx = ExtractorContext {
        base_url: "https://example.com/vod/master.m3u8".to_string(),
        headers: HashMap::new(),
        extractor_type: ExtractorType::Hls,
        raw_content: manifest.to_string(),
    };

    let streams = extractor.extract_streams(&ctx).await.unwrap();
    assert_eq!(streams.len(), 4);

    let audio = &streams[0];
    assert_eq!(audio.media_type, Some(MediaType::Audio));
    assert_eq!(audio.language.as_deref(), Some("en"));
    assert_eq!(audio.default, Some(true));
    assert_eq!(audio.url, "https://example.com/vod/audio_en/prog.m3u8");

    let sub = &streams[1];
    assert_eq!(sub.media_type, Some(MediaType::Subtitles));
    assert_eq!(sub.language.as_deref(), Some("id"));
    assert_eq!(sub.extension.as_deref(), Some("vtt"));

    let v1080 = &streams[3];
    assert_eq!(v1080.media_type, Some(MediaType::Video));
    assert_eq!(v1080.resolution.as_deref(), Some("1920x1080"));
    assert_eq!(v1080.bandwidth, Some(5_000_000));
    assert_eq!(v1080.frame_rate, Some(60.0));
}

#[tokio::test]
async fn parses_hls_media_playlist_with_encryption_byterange_and_ad_filter() {
    // 16-byte AES key `000102030405060708090a0b0c0d0e0f` encoded in base64.
    let manifest = r#"#EXTM3U
#EXT-X-VERSION:7
#EXT-X-TARGETDURATION:6
#EXT-X-MEDIA-SEQUENCE:100
#EXT-X-MAP:URI="init.mp4",BYTERANGE="720@0"
#EXT-X-KEY:METHOD=AES-128,URI="data:application/octet-stream;base64,AAECAwQFBgcICQoLDA0ODw==",IV=0x00000000000000000000000000000064
#EXTINF:5.005,
seg_100.m4s
#EXT-X-BYTERANGE:1024@2048
#EXTINF:4.500,
seg_101.m4s
#EXT-X-DISCONTINUITY
#EXTINF:6.000,
https://ads.example.com/preroll_ad_01.m4s
#EXT-X-ENDLIST
"#;

    let options = ExtractorOptions {
        ad_keywords: vec!["preroll_ad".to_string()],
        ..Default::default()
    };
    let extractor = HlsExtractor::new(test_http_client(), options);
    let ctx = ExtractorContext {
        base_url: "https://example.com/hls/playlist.m3u8".to_string(),
        headers: HashMap::new(),
        extractor_type: ExtractorType::Hls,
        raw_content: manifest.to_string(),
    };

    let streams = extractor.extract_streams(&ctx).await.unwrap();
    assert_eq!(streams.len(), 1);

    let playlist = streams[0].playlist.as_ref().unwrap();
    assert!(!playlist.is_live);
    assert_eq!(playlist.total_segments(), 2);

    let init = playlist.media_init.as_ref().unwrap();
    assert_eq!(init.url, "https://example.com/hls/init.mp4");
    assert_eq!(init.byte_range.unwrap().start, 0);
    assert_eq!(init.byte_range.unwrap().length, 720);

    let seg0 = &playlist.media_parts[0].media_segments[0];
    assert_eq!(seg0.index, 100);
    assert_eq!(seg0.encrypt_info.method, EncryptMethod::Aes128);
    assert_eq!(
        seg0.encrypt_info.key.as_deref(),
        Some(&[0u8, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15][..])
    );
    assert!(seg0.byte_range.is_none());

    let seg1 = &playlist.media_parts[0].media_segments[1];
    assert_eq!(seg1.index, 101);
    assert_eq!(seg1.byte_range.unwrap().start, 2048);
    assert_eq!(seg1.byte_range.unwrap().length, 1024);
}

#[test]
fn parses_dash_mpd_segment_template_and_timeline() {
    let mpd = r#"<?xml version="1.0" encoding="UTF-8"?>
<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" type="static" mediaPresentationDuration="PT12S">
  <Period id="p0">
    <BaseURL>media/</BaseURL>
    <AdaptationSet contentType="video" mimeType="video/mp4">
      <ContentProtection schemeIdUri="urn:mpeg:dash:mp4protection:2011" value="cenc" cenc:default_KID="12345678-1234-1234-1234-1234567890ab"/>
      <SegmentTemplate timescale="1000" initialization="$RepresentationID$/init.mp4" media="$RepresentationID$/seg_$Time$.m4s">
        <SegmentTimeline>
          <S t="0" d="4000" r="2"/>
        </SegmentTimeline>
      </SegmentTemplate>
      <Representation id="1080p" bandwidth="4500000" width="1920" height="1080" frameRate="30000/1001" codecs="avc1.640028"/>
    </AdaptationSet>
    <AdaptationSet contentType="audio" mimeType="audio/mp4" lang="ja">
      <SegmentTemplate timescale="48000" duration="96000" startNumber="1" initialization="audio/init.mp4" media="audio/seg_$Number%04d$.m4a"/>
      <Representation id="aac_ja" bandwidth="128000" codecs="mp4a.40.2"/>
    </AdaptationSet>
  </Period>
</MPD>"#;

    let streams = parse_mpd(
        mpd,
        "https://example.com/dash/manifest.mpd",
        &ExtractorOptions::default(),
    )
    .unwrap();
    assert_eq!(streams.len(), 2);

    let video = &streams[0];
    assert_eq!(video.media_type, Some(MediaType::Video));
    assert_eq!(video.resolution.as_deref(), Some("1920x1080"));
    assert!((video.frame_rate.unwrap() - 29.97).abs() < 0.01);

    let v_pl = video.playlist.as_ref().unwrap();
    assert_eq!(
        v_pl.media_init.as_ref().unwrap().url,
        "https://example.com/dash/media/1080p/init.mp4"
    );
    let v_segs = &v_pl.media_parts[0].media_segments;
    // `r="2"` in DASH means 1 initial segment + 2 repeats = 3 segments total.
    assert_eq!(v_segs.len(), 3);
    assert_eq!(
        v_segs[0].url,
        "https://example.com/dash/media/1080p/seg_0.m4s"
    );
    assert_eq!(
        v_segs[2].url,
        "https://example.com/dash/media/1080p/seg_8000.m4s"
    );
    assert_eq!(v_segs[0].encrypt_info.method, EncryptMethod::Cenc);
    assert_eq!(
        v_segs[0].encrypt_info.kid.as_deref(),
        Some("123456781234123412341234567890ab")
    );

    let audio = &streams[1];
    assert_eq!(audio.media_type, Some(MediaType::Audio));
    assert_eq!(audio.language.as_deref(), Some("ja"));
    let a_segs = &audio.playlist.as_ref().unwrap().media_parts[0].media_segments;
    // 12s total duration / 2s segment duration = 6 segments.
    assert_eq!(a_segs.len(), 6);
    assert_eq!(
        a_segs[0].url,
        "https://example.com/dash/media/audio/seg_0001.m4a"
    );
    assert_eq!(
        a_segs[5].url,
        "https://example.com/dash/media/audio/seg_0006.m4a"
    );
}

#[test]
fn parses_mss_ism_manifest() {
    let ism = r#"<?xml version="1.0" encoding="utf-8"?>
<SmoothStreamingMedia MajorVersion="2" MinorVersion="2" TimeScale="10000000" Duration="60000000">
  <StreamIndex Type="video" Name="video" Chunks="3" QualityLevels="1" Url="QualityLevels({bitrate})/Fragments(video={start time})">
    <QualityLevel Index="0" Bitrate="3000000" FourCC="H264" MaxWidth="1280" MaxHeight="720"/>
    <c t="0" d="20000000" r="3"/>
  </StreamIndex>
  <StreamIndex Type="audio" Name="audio_en" Language="en" Chunks="3" QualityLevels="1" Url="QualityLevels({bitrate})/Fragments(audio_en={start time})">
    <QualityLevel Index="0" Bitrate="128000" FourCC="AACL" Channels="2" SamplingRate="48000"/>
    <c t="0" d="20000000"/>
    <c d="20000000"/>
    <c d="20000000"/>
  </StreamIndex>
</SmoothStreamingMedia>"#;

    let streams = parse_ism(
        ism,
        "https://example.com/smooth/movie.ism/Manifest",
        &ExtractorOptions::default(),
    )
    .unwrap();
    assert_eq!(streams.len(), 2);

    let video = &streams[0];
    assert_eq!(video.media_type, Some(MediaType::Video));
    assert_eq!(video.resolution.as_deref(), Some("1280x720"));
    let v_segs = &video.playlist.as_ref().unwrap().media_parts[0].media_segments;
    // `r="3"` in Smooth Streaming means 3 total chunks.
    assert_eq!(v_segs.len(), 3);
    assert_eq!(
        v_segs[1].url,
        "https://example.com/smooth/movie.ism/QualityLevels(3000000)/Fragments(video=20000000)"
    );

    let audio = &streams[1];
    assert_eq!(audio.media_type, Some(MediaType::Audio));
    assert_eq!(audio.language.as_deref(), Some("en"));
    assert_eq!(audio.playlist.as_ref().unwrap().total_segments(), 3);
}

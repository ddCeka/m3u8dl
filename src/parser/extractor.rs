use crate::common::entity::{ExtractorContext, ExtractorType, Playlist, StreamSpec};
use crate::common::http::HttpClient;
use crate::error::{M3u8dlError, Result};
use crate::parser::dash::DashExtractor;
use crate::parser::hls::HlsExtractor;
use crate::parser::mss::MssExtractor;
use async_trait::async_trait;
use std::collections::HashMap;
use std::path::Path;

#[async_trait]
pub trait StreamExtractor: Send + Sync {
    fn extractor_type(&self) -> ExtractorType;

    /// Parses a master or media manifest into selectable audio, video, and subtitle tracks.
    async fn extract_streams(&self, ctx: &ExtractorContext) -> Result<Vec<StreamSpec>>;

    /// Populates or refreshes the segment playlist for a specific selected track.
    async fn fetch_playlist(&self, spec: &mut StreamSpec) -> Result<Playlist>;
}

#[derive(Debug, Clone, Default)]
pub struct ExtractorOptions {
    pub base_url_override: Option<String>,
    pub custom_method: Option<String>,
    pub custom_key: Option<Vec<u8>>,
    pub custom_iv: Option<Vec<u8>>,
    pub ad_keywords: Vec<String>,
}

/// Loads local or remote manifests, detects stream format, and dispatches to the matching extractor.
pub struct StreamDispatcher {
    http: HttpClient,
    options: ExtractorOptions,
}

impl StreamDispatcher {
    pub fn new(http: HttpClient, options: ExtractorOptions) -> Self {
        Self { http, options }
    }

    pub async fn extract(
        &self,
        input: &str,
        headers: HashMap<String, String>,
    ) -> Result<(Box<dyn StreamExtractor>, ExtractorContext, Vec<StreamSpec>)> {
        let (raw_content, resolved_url) = self.load_manifest(input).await?;
        let base_url = self
            .options
            .base_url_override
            .clone()
            .unwrap_or(resolved_url);

        let extractor_type = detect_extractor_type(&raw_content, &base_url)?;
        let ctx = ExtractorContext {
            base_url,
            headers,
            extractor_type,
            raw_content,
        };

        let extractor = self.build_extractor(extractor_type)?;
        let streams = extractor.extract_streams(&ctx).await?;
        if streams.is_empty() {
            return Err(M3u8dlError::NoStreamsFound);
        }

        Ok((extractor, ctx, streams))
    }

    async fn load_manifest(&self, input: &str) -> Result<(String, String)> {
        if input.starts_with("http://") || input.starts_with("https://") {
            return self.http.get_text(input).await;
        }

        let path = Path::new(input);
        let content = tokio::fs::read_to_string(path).await?;
        let abs_path = std::fs::canonicalize(path)?;
        // File URLs allow relative segment paths inside local manifests to resolve predictably.
        let file_url = url::Url::from_file_path(&abs_path)
            .map_err(|_| M3u8dlError::Parse(format!("Invalid local path: {}", path.display())))?
            .to_string();

        Ok((content, file_url))
    }

    fn build_extractor(&self, kind: ExtractorType) -> Result<Box<dyn StreamExtractor>> {
        match kind {
            ExtractorType::Hls => Ok(Box::new(HlsExtractor::new(
                self.http.clone(),
                self.options.clone(),
            ))),
            ExtractorType::MpegDash => Ok(Box::new(DashExtractor::new(
                self.http.clone(),
                self.options.clone(),
            ))),
            ExtractorType::Mss => Ok(Box::new(MssExtractor::new(
                self.http.clone(),
                self.options.clone(),
            ))),
            ExtractorType::HttpLive => Err(M3u8dlError::Parse(
                "HTTP Live extractor not yet implemented".to_string(),
            )),
        }
    }
}

/// Inspects manifest headers first since CDN URLs frequently omit or mask file extensions.
pub fn detect_extractor_type(content: &str, url: &str) -> Result<ExtractorType> {
    let trimmed = content.trim_start_matches('\u{feff}').trim_start();

    if trimmed.starts_with("#EXTM3U") {
        return Ok(ExtractorType::Hls);
    }
    if trimmed.contains("<MPD") {
        return Ok(ExtractorType::MpegDash);
    }
    if trimmed.contains("<SmoothStreamingMedia") {
        return Ok(ExtractorType::Mss);
    }

    let path_lower = url.split('?').next().unwrap_or(url).to_ascii_lowercase();
    if path_lower.ends_with(".m3u8") || path_lower.ends_with(".m3u") {
        return Ok(ExtractorType::Hls);
    }
    if path_lower.ends_with(".mpd") {
        return Ok(ExtractorType::MpegDash);
    }
    if path_lower.contains(".ism") {
        return Ok(ExtractorType::Mss);
    }

    Err(M3u8dlError::Parse(
        "Unrecognized manifest format (expected M3U8, MPD, or ISM)".to_string(),
    ))
}

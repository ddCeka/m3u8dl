use crate::common::crypto::decrypt_segment;
use crate::common::entity::{EncryptMethod, MediaSegment, OutputFile, StreamSpec};
use crate::common::http::HttpClient;
use crate::common::util::sanitize_file_name;
use crate::downloader::progress::{DownloadProgress, TrackProgress};
use crate::error::{M3u8dlError, Result};
use crate::parser::extractor::StreamExtractor;
use base64::Engine;
use futures_util::stream::{self, StreamExt};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::fs::{self, File};
use tokio::io::AsyncWriteExt;
use tokio::sync::{Mutex, Semaphore};
use tokio::time::sleep;
use tokio_util::sync::CancellationToken;

#[derive(Debug, Clone)]
pub struct DownloadConfig {
    pub tmp_dir: PathBuf,
    pub save_name: String,
    pub thread_count: usize,
    /// Optional global speed cap in bytes per second (`None` = unlimited).
    pub max_speed_bytes_per_sec: Option<u64>,
    /// Skip segment download errors instead of aborting the whole track.
    pub skip_merge_error: bool,
    /// Optional maximum recording duration in seconds for live streams.
    pub live_record_limit_secs: Option<u64>,
    pub concurrent_download: bool,
}

impl Default for DownloadConfig {
    fn default() -> Self {
        Self {
            tmp_dir: PathBuf::from("./tmp"),
            save_name: "output".to_string(),
            thread_count: 16,
            max_speed_bytes_per_sec: None,
            skip_merge_error: false,
            live_record_limit_secs: None,
            concurrent_download: true,
        }
    }
}

/// Token-bucket rate limiter shared across all concurrent segment workers.
struct SpeedLimiter {
    bytes_per_sec: u64,
    state: Mutex<(f64, Instant)>,
}

impl SpeedLimiter {
    fn new(bytes_per_sec: u64) -> Self {
        Self {
            bytes_per_sec: bytes_per_sec.max(1024),
            state: Mutex::new((bytes_per_sec as f64, Instant::now())),
        }
    }

    async fn acquire(&self, bytes: usize) {
        let needed = bytes as f64;
        loop {
            let wait_duration = {
                let mut guard = self.state.lock().await;
                let now = Instant::now();
                let elapsed = now.duration_since(guard.1).as_secs_f64();
                guard.1 = now;
                guard.0 =
                    (guard.0 + elapsed * self.bytes_per_sec as f64).min(self.bytes_per_sec as f64);

                if guard.0 >= needed {
                    guard.0 -= needed;
                    None
                } else {
                    let deficit = needed - guard.0;
                    guard.0 = 0.0;
                    Some(Duration::from_secs_f64(deficit / self.bytes_per_sec as f64))
                }
            };

            match wait_duration {
                Some(d) => sleep(d).await,
                None => return,
            }
        }
    }
}

pub struct DownloadManager {
    http: HttpClient,
    config: DownloadConfig,
    semaphore: Arc<Semaphore>,
    limiter: Option<Arc<SpeedLimiter>>,
    progress: DownloadProgress,
    cancel: CancellationToken,
}

impl DownloadManager {
    pub fn new(http: HttpClient, config: DownloadConfig, cancel: CancellationToken) -> Self {
        let threads = config.thread_count.max(1);
        let limiter = config
            .max_speed_bytes_per_sec
            .map(|bps| Arc::new(SpeedLimiter::new(bps)));

        Self {
            http,
            config,
            semaphore: Arc::new(Semaphore::new(threads)),
            limiter,
            progress: DownloadProgress::new(),
            cancel,
        }
    }

    pub async fn download_tracks(
        &self,
        extractor: &dyn StreamExtractor,
        specs: &mut [StreamSpec],
    ) -> Result<Vec<OutputFile>> {
        fs::create_dir_all(&self.config.tmp_dir).await?;

        for spec in specs.iter_mut() {
            if spec.playlist.is_none() {
                extractor.fetch_playlist(spec).await?;
            }
        }

        let mut outputs = Vec::with_capacity(specs.len());
        for (idx, spec) in specs.iter_mut().enumerate() {
            let out = self.download_single_track(extractor, spec, idx).await?;
            outputs.push(out);
        }
        Ok(outputs)
    }

    async fn download_single_track(
        &self,
        extractor: &dyn StreamExtractor,
        spec: &mut StreamSpec,
        track_idx: usize,
    ) -> Result<OutputFile> {
        let playlist = spec.playlist.clone().ok_or(M3u8dlError::NoStreamsFound)?;

        let track_dir = self.config.tmp_dir.join(format!(
            "{}_track_{}",
            sanitize_file_name(&self.config.save_name),
            track_idx
        ));
        fs::create_dir_all(&track_dir).await?;

        let label = format_track_label(spec, track_idx);
        let total_segs = if playlist.is_live {
            0
        } else {
            playlist.total_segments() as u64
        };
        let bar = self.progress.add_track_bar(&label, total_segs);

        let ext = spec.extension.as_deref().unwrap_or("ts");
        let merged_path = self.config.tmp_dir.join(format!(
            "{}_{}.{}",
            sanitize_file_name(&self.config.save_name),
            track_idx,
            ext
        ));

        let init_bytes = if let Some(init_seg) = &playlist.media_init {
            let raw = self.fetch_and_decrypt(init_seg).await?;
            bar.record_segment(raw.len() as u64);
            Some(raw)
        } else {
            None
        };

        if playlist.is_live {
            self.record_live_track(
                extractor,
                spec,
                &track_dir,
                &merged_path,
                init_bytes.as_deref(),
                &bar,
            )
            .await?;
        } else {
            let segments: Vec<MediaSegment> = playlist
                .media_parts
                .iter()
                .flat_map(|p| p.media_segments.clone())
                .collect();
            self.download_vod_track(
                &segments,
                &track_dir,
                &merged_path,
                init_bytes.as_deref(),
                &bar,
            )
            .await?;
        }

        bar.finish("Done");

        Ok(OutputFile {
            index: track_idx,
            file_path: merged_path,
            needs_external_decryption: playlist
                .media_parts
                .iter()
                .flat_map(|part| part.media_segments.iter())
                .any(|segment| {
                    matches!(
                        segment.encrypt_info.method,
                        EncryptMethod::Cenc
                            | EncryptMethod::SampleAes
                            | EncryptMethod::SampleAesCtr
                    )
                }),
            lang_code: spec.language.clone(),
            description: spec.name.clone(),
            mediainfos: Vec::new(),
        })
    }

    async fn download_vod_track(
        &self,
        segments: &[MediaSegment],
        track_dir: &Path,
        merged_path: &Path,
        init_bytes: Option<&[u8]>,
        bar: &TrackProgress,
    ) -> Result<()> {
        let mut results: Vec<Result<(u64, PathBuf)>> = stream::iter(segments.iter().cloned())
            .map(|seg| {
                let sem = Arc::clone(&self.semaphore);
                let cancel = self.cancel.clone();
                let seg_path = track_dir.join(format!("{:08}.seg", seg.index));
                let bar = bar.clone();

                async move {
                    if cancel.is_cancelled() {
                        return Err(M3u8dlError::Cancelled);
                    }
                    let _permit = sem.acquire().await.map_err(|_| M3u8dlError::Cancelled)?;

                    if let Ok(meta) = fs::metadata(&seg_path).await
                        && meta.len() > 0
                    {
                        bar.record_segment(meta.len());
                        return Ok((seg.index, seg_path));
                    }

                    let data = self.fetch_and_decrypt(&seg).await?;
                    fs::write(&seg_path, &data).await?;
                    bar.record_segment(data.len() as u64);
                    Ok((seg.index, seg_path))
                }
            })
            .buffer_unordered(self.config.thread_count.max(1))
            .collect()
            .await;

        let mut ordered_files = Vec::with_capacity(results.len());
        for res in results.drain(..) {
            match res {
                Ok(pair) => ordered_files.push(pair),
                Err(e) if self.config.skip_merge_error => {
                    tracing::warn!("Skipping failed segment: {e}");
                }
                Err(e) => return Err(e),
            }
        }
        ordered_files.sort_by_key(|(idx, _)| *idx);

        let mut out = File::create(merged_path).await?;
        if let Some(init) = init_bytes {
            let mut init_buf = init.to_vec();
            if let Some((_, first_seg_path)) = ordered_files.first()
                && let Ok(first_chunk) = fs::read(first_seg_path).await
                && let Some(actual_track_id) = extract_tfhd_track_id(&first_chunk)
            {
                patch_init_track_id(&mut init_buf, actual_track_id);
            }
            out.write_all(&init_buf).await?;
        }
        for (_, seg_path) in ordered_files {
            let chunk = fs::read(&seg_path).await?;
            out.write_all(&chunk).await?;
        }
        out.flush().await?;
        Ok(())
    }

    async fn record_live_track(
        &self,
        extractor: &dyn StreamExtractor,
        spec: &mut StreamSpec,
        track_dir: &Path,
        merged_path: &Path,
        init_bytes: Option<&[u8]>,
        bar: &TrackProgress,
    ) -> Result<()> {
        let mut out = File::create(merged_path).await?;
        let mut pending_init = init_bytes.map(|b| b.to_vec());

        let mut seen_urls: HashSet<String> = HashSet::new();
        let started = Instant::now();
        let mut seg_counter: u64 = 0;

        loop {
            if self.cancel.is_cancelled() {
                break;
            }
            if let Some(limit) = self.config.live_record_limit_secs
                && started.elapsed().as_secs() >= limit
            {
                break;
            }

            let playlist = extractor.fetch_playlist(spec).await?;
            let new_segments: Vec<MediaSegment> = playlist
                .media_parts
                .into_iter()
                .flat_map(|p| p.media_segments)
                .filter(|s| seen_urls.insert(s.url.clone()))
                .collect();

            for seg in new_segments {
                if self.cancel.is_cancelled() {
                    break;
                }
                match self.fetch_and_decrypt(&seg).await {
                    Ok(data) => {
                        if let Some(mut init_buf) = pending_init.take() {
                            if let Some(actual_track_id) = extract_tfhd_track_id(&data) {
                                patch_init_track_id(&mut init_buf, actual_track_id);
                            }
                            out.write_all(&init_buf).await?;
                        }
                        let seg_path = track_dir.join(format!("live_{:08}.seg", seg_counter));
                        let _ = fs::write(&seg_path, &data).await;
                        out.write_all(&data).await?;
                        bar.record_segment(data.len() as u64);
                        seg_counter += 1;
                    }
                    Err(e) => {
                        tracing::warn!("Live segment {} failed: {e}", seg.index);
                    }
                }
            }

            out.flush().await?;

            if !playlist.is_live {
                break;
            }

            let wait_secs = playlist.refresh_interval.max(1.0);
            tokio::select! {
                _ = self.cancel.cancelled() => break,
                _ = sleep(Duration::from_secs_f64(wait_secs)) => {}
            }
        }

        Ok(())
    }

    async fn fetch_and_decrypt(&self, seg: &MediaSegment) -> Result<Vec<u8>> {
        // Synthesized initialization headers (such as Smooth Streaming moov boxes) use inline data URIs.
        let raw = if let Some(rest) = seg.url.strip_prefix("data:") {
            let (_, payload) = rest
                .split_once(',')
                .ok_or_else(|| M3u8dlError::Parse("Malformed data: URI in segment".into()))?;
            base64::engine::general_purpose::STANDARD
                .decode(payload.trim())
                .map_err(|e| M3u8dlError::Parse(format!("Invalid base64 data URI: {e}")))?
        } else {
            self.http.get_bytes(&seg.url, seg.byte_range).await?
        };

        if let Some(limiter) = &self.limiter {
            limiter.acquire(raw.len()).await;
        }
        decrypt_segment(&raw, &seg.encrypt_info, seg.index)
    }
}

fn extract_tfhd_track_id(fragment: &[u8]) -> Option<u32> {
    let mut pos = 0;
    while pos + 8 <= fragment.len() {
        let size = u32::from_be_bytes(fragment[pos..pos + 4].try_into().ok()?) as usize;
        let box_type = &fragment[pos + 4..pos + 8];
        if size < 8 || pos + size > fragment.len() {
            break;
        }
        if box_type == b"moof" {
            let mut mpos = pos + 8;
            let mend = pos + size;
            while mpos + 8 <= mend {
                let msize = u32::from_be_bytes(fragment[mpos..mpos + 4].try_into().ok()?) as usize;
                let mtype = &fragment[mpos + 4..mpos + 8];
                if msize < 8 || mpos + msize > mend {
                    break;
                }
                if mtype == b"traf" {
                    let mut tpos = mpos + 8;
                    let tend = mpos + msize;
                    while tpos + 8 <= tend {
                        let tsize =
                            u32::from_be_bytes(fragment[tpos..tpos + 4].try_into().ok()?) as usize;
                        let ttype = &fragment[tpos + 4..tpos + 8];
                        if tsize < 8 || tpos + tsize > tend {
                            break;
                        }
                        if ttype == b"tfhd" && tpos + 16 <= tend {
                            return Some(u32::from_be_bytes(
                                fragment[tpos + 12..tpos + 16].try_into().ok()?,
                            ));
                        }
                        tpos += tsize;
                    }
                }
                mpos += msize;
            }
        }
        pos += size;
    }
    None
}

fn patch_init_track_id(init: &mut [u8], track_id: u32) {
    fn walk(buf: &mut [u8], track_id: u32) {
        let mut pos = 0;
        while pos + 8 <= buf.len() {
            let size = u32::from_be_bytes(buf[pos..pos + 4].try_into().unwrap()) as usize;
            if size < 8 || pos + size > buf.len() {
                break;
            }
            let box_type = [buf[pos + 4], buf[pos + 5], buf[pos + 6], buf[pos + 7]];
            match &box_type {
                b"moov" | b"trak" | b"mvex" => {
                    walk(&mut buf[pos + 8..pos + size], track_id);
                }
                b"mvhd" if pos + 108 <= buf.len() => {
                    let next_id = track_id.saturating_add(1);
                    buf[pos + 104..pos + 108].copy_from_slice(&next_id.to_be_bytes());
                }
                b"tkhd" if pos + 24 <= buf.len() => {
                    buf[pos + 20..pos + 24].copy_from_slice(&track_id.to_be_bytes());
                }
                b"trex" if pos + 16 <= buf.len() => {
                    buf[pos + 12..pos + 16].copy_from_slice(&track_id.to_be_bytes());
                }
                _ => {}
            }
            pos += size;
        }
    }
    walk(init, track_id);
}

fn format_track_label(spec: &StreamSpec, idx: usize) -> String {
    let kind = match spec.media_type {
        Some(t) => format!("{t:?}"),
        None => "Stream".to_string(),
    };
    if let Some(res) = &spec.resolution {
        format!("#{idx} {kind} {res}")
    } else if let Some(lang) = &spec.language {
        format!("#{idx} {kind} [{lang}]")
    } else {
        format!("#{idx} {kind}")
    }
}

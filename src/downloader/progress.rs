use crate::common::util::format_bytes;
use indicatif::{MultiProgress, ProgressBar, ProgressStyle};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

#[derive(Clone)]
pub struct DownloadProgress {
    multi: MultiProgress,
    total_bytes: Arc<AtomicU64>,
    started_at: Instant,
}

impl Default for DownloadProgress {
    fn default() -> Self {
        Self::new()
    }
}

impl DownloadProgress {
    pub fn new() -> Self {
        Self {
            multi: MultiProgress::new(),
            total_bytes: Arc::new(AtomicU64::new(0)),
            started_at: Instant::now(),
        }
    }

    /// Creates a styled progress bar for a single audio, video, or subtitle track.
    pub fn add_track_bar(&self, label: &str, total_segments: u64) -> TrackProgress {
        let bar = if total_segments > 0 {
            let pb = self.multi.add(ProgressBar::new(total_segments));
            pb.set_style(
                ProgressStyle::with_template(
                    "{prefix:<22.bold.cyan} [{bar:30.green/white}] {pos}/{len} ({percent}%) | {msg}",
                )
                .unwrap_or_else(|_| ProgressStyle::default_bar())
                .progress_chars("━╸─"),
            );
            pb
        } else {
            let pb = self.multi.add(ProgressBar::new_spinner());
            pb.set_style(
                ProgressStyle::with_template(
                    "{prefix:<22.bold.cyan} {spinner.green} {pos} segs | {msg}",
                )
                .unwrap_or_else(|_| ProgressStyle::default_spinner()),
            );
            pb.enable_steady_tick(Duration::from_millis(120));
            pb
        };

        bar.set_prefix(label.to_string());
        bar.set_message("0 B | 0 B/s");

        TrackProgress {
            bar,
            track_bytes: Arc::new(AtomicU64::new(0)),
            global_bytes: Arc::clone(&self.total_bytes),
            started_at: Instant::now(),
        }
    }

    pub fn total_downloaded_bytes(&self) -> u64 {
        self.total_bytes.load(Ordering::Relaxed)
    }

    pub fn average_speed_bytes_per_sec(&self) -> f64 {
        let elapsed = self.started_at.elapsed().as_secs_f64().max(0.001);
        self.total_downloaded_bytes() as f64 / elapsed
    }
}

#[derive(Clone)]
pub struct TrackProgress {
    bar: ProgressBar,
    track_bytes: Arc<AtomicU64>,
    global_bytes: Arc<AtomicU64>,
    started_at: Instant,
}

impl TrackProgress {
    pub fn set_length(&self, len: u64) {
        self.bar.set_length(len);
    }

    pub fn record_segment(&self, bytes: u64) {
        let track_total = self.track_bytes.fetch_add(bytes, Ordering::Relaxed) + bytes;
        self.global_bytes.fetch_add(bytes, Ordering::Relaxed);

        let elapsed = self.started_at.elapsed().as_secs_f64().max(0.001);
        let speed = (track_total as f64 / elapsed) as u64;

        self.bar.inc(1);
        self.bar.set_message(format!(
            "{} | {}/s",
            format_bytes(track_total),
            format_bytes(speed)
        ));
    }

    pub fn finish(&self, status: &str) {
        let total = self.track_bytes.load(Ordering::Relaxed);
        self.bar
            .finish_with_message(format!("{} | {}", format_bytes(total), status));
    }
}

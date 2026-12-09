use anyhow::Result;
use clap::{Parser, ValueEnum};
use console::Term;
use m3u8dl::common::crypto::parse_hex_bytes;
use m3u8dl::common::entity::{MediaType, StreamSpec};
use m3u8dl::common::http::{HttpClient, HttpConfig};
use m3u8dl::common::util::{
    format_bytes, format_duration, infer_save_name, parse_iso8601_duration, sanitize_file_name,
};
use m3u8dl::downloader::manager::{DownloadConfig, DownloadManager};
use m3u8dl::muxer::decryptor::{DecryptEngine, DecryptOptions, decrypt_track};
use m3u8dl::muxer::ffmpeg::{MuxFormat, MuxOptions, mux_tracks};
use m3u8dl::parser::extractor::{ExtractorOptions, StreamDispatcher};
use regex_lite::Regex;
use std::collections::HashMap;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use tokio_util::sync::CancellationToken;

#[derive(Debug, Clone, Copy, ValueEnum)]
enum CliDecryptEngine {
    Mp4decrypt,
    ShakaPackager,
    Ffmpeg,
}

impl From<CliDecryptEngine> for DecryptEngine {
    fn from(value: CliDecryptEngine) -> Self {
        match value {
            CliDecryptEngine::Mp4decrypt => DecryptEngine::Mp4Decrypt,
            CliDecryptEngine::ShakaPackager => DecryptEngine::ShakaPackager,
            CliDecryptEngine::Ffmpeg => DecryptEngine::Ffmpeg,
        }
    }
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum CliMuxFormat {
    Mp4,
    Mkv,
    Ts,
}

impl From<CliMuxFormat> for MuxFormat {
    fn from(value: CliMuxFormat) -> Self {
        match value {
            CliMuxFormat::Mp4 => MuxFormat::Mp4,
            CliMuxFormat::Mkv => MuxFormat::Mkv,
            CliMuxFormat::Ts => MuxFormat::Ts,
        }
    }
}

#[derive(Parser, Debug)]
#[command(
    name = "m3u8dl",
    version,
    about = "Cross-Platform stream downloader for MPD/M3U8/ISM written in Rust"
)]
struct Cli {
    /// Stream URL or local manifest file path
    input: String,

    /// Set output directory
    #[arg(long, default_value = ".")]
    save_dir: PathBuf,

    /// Set output file name (without extension)
    #[arg(long)]
    save_name: Option<String>,

    /// Set temporary file directory
    #[arg(long)]
    tmp_dir: Option<PathBuf>,

    /// Override base URL for relative manifest paths
    #[arg(long)]
    base_url: Option<String>,

    /// Number of concurrent download threads
    #[arg(long, default_value_t = 16)]
    thread_count: usize,

    /// HTTP request retry count per segment
    #[arg(long, default_value_t = 3)]
    download_retry_count: u32,

    /// HTTP request timeout in seconds
    #[arg(long, default_value_t = 30)]
    http_request_timeout: u64,

    /// Limit download speed (e.g. `10M`, `500K`)
    #[arg(short = 'R', long)]
    max_speed: Option<String>,

    /// Custom HTTP headers (e.g. `-H "User-Agent: ..."`)
    #[arg(short = 'H', long = "header")]
    headers: Vec<String>,

    /// Custom proxy URL (e.g. `http://127.0.0.1:7890` or `socks5://127.0.0.1:1080`)
    #[arg(long)]
    custom_proxy: Option<String>,

    /// Disable system proxy auto-detection
    #[arg(long, default_value_t = false)]
    no_system_proxy: bool,

    /// Automatically select best video, audio, and subtitle tracks
    #[arg(long, default_value_t = false)]
    auto_select: bool,

    /// Video track filter (`best`, `worst`, `all`, or regex matching resolution/codecs)
    #[arg(short = 'v', long)]
    select_video: Option<String>,

    /// Audio track filter (`best`, `worst`, `all`, or regex matching language/name/codecs)
    #[arg(short = 'a', long)]
    select_audio: Option<String>,

    /// Subtitle track filter (`best`, `worst`, `all`, or regex matching language/name)
    #[arg(short = 's', long)]
    select_subtitle: Option<String>,

    /// Drop/exclude subtitle tracks
    #[arg(long, default_value_t = false)]
    drop_subtitle: bool,

    /// Filter out HLS segments matching ad URL keywords
    #[arg(long)]
    ad_keyword: Vec<String>,

    /// Decryption keys in `KID:KEY` or `KEY` hex format
    #[arg(long)]
    key: Vec<String>,

    /// Override HLS encryption method (`AES-128`, `AES-128-ECB`, `NONE`)
    #[arg(long)]
    custom_hls_method: Option<String>,

    /// Override HLS decryption key in hex
    #[arg(long)]
    custom_hls_key: Option<String>,

    /// Override HLS decryption IV in hex
    #[arg(long)]
    custom_hls_iv: Option<String>,

    /// External CENC decryption engine
    #[arg(long, value_enum, default_value_t = CliDecryptEngine::Mp4decrypt)]
    decryption_engine: CliDecryptEngine,

    /// Custom path to decryption binary
    #[arg(long)]
    decryption_binary_path: Option<PathBuf>,

    /// Custom path to ffmpeg binary
    #[arg(long)]
    ffmpeg_binary_path: Option<PathBuf>,

    /// Skip muxing and keep individual downloaded track files
    #[arg(long, default_value_t = false)]
    skip_merge: bool,

    /// Skip segment download errors instead of aborting
    #[arg(long, default_value_t = false)]
    skip_merge_error: bool,

    /// Delete temporary segment files after muxing
    #[arg(long, default_value_t = true)]
    del_after_done: bool,

    /// Output container format (`mp4`, `mkv`, `ts`)
    #[arg(short = 'M', long, value_enum, default_value_t = CliMuxFormat::Mp4)]
    mux_format: CliMuxFormat,

    /// Live recording duration limit (e.g. `01:30:00` or `PT1H30M` or seconds)
    #[arg(long)]
    live_record_limit: Option<String>,
}

struct SimpleLogger;

impl log::Log for SimpleLogger {
    fn enabled(&self, metadata: &log::Metadata) -> bool {
        metadata.level() <= log::max_level()
    }

    fn log(&self, record: &log::Record) {
        if self.enabled(record.metadata()) {
            let level = match record.level() {
                log::Level::Error => console::style("ERROR").red().bold(),
                log::Level::Warn => console::style("WARN ").yellow().bold(),
                log::Level::Info => console::style("INFO ").green(),
                log::Level::Debug => console::style("DEBUG").blue(),
                log::Level::Trace => console::style("TRACE").dim(),
            };
            eprintln!("[{level}] {}", record.args());
        }
    }

    fn flush(&self) {}
}

static LOGGER: SimpleLogger = SimpleLogger;

fn init_logger() {
    let level = std::env::var("RUST_LOG")
        .ok()
        .and_then(|s| s.parse::<log::LevelFilter>().ok())
        .unwrap_or(log::LevelFilter::Info);
    let _ = log::set_logger(&LOGGER);
    log::set_max_level(level);
}

#[tokio::main]
async fn main() -> Result<()> {
    init_logger();

    let expanded_args = expand_config_and_arg_files(std::env::args().collect())?;
    let cli = Cli::parse_from(expanded_args);

    let cancel = CancellationToken::new();
    let cancel_signal = cancel.clone();
    tokio::spawn(async move {
        if tokio::signal::ctrl_c().await.is_ok() {
            log::warn!("Ctrl+C received, stopping downloads...");
            cancel_signal.cancel();
        }
    });

    let headers = parse_headers(&cli.headers);
    let http = HttpClient::new(&HttpConfig {
        headers: headers.clone(),
        proxy: cli.custom_proxy.clone(),
        use_system_proxy: !cli.no_system_proxy,
        timeout_secs: cli.http_request_timeout,
        retry_count: cli.download_retry_count,
    })?;

    let extractor_opts = ExtractorOptions {
        base_url_override: cli.base_url.clone(),
        custom_method: cli.custom_hls_method.clone(),
        custom_key: cli
            .custom_hls_key
            .as_deref()
            .map(parse_hex_bytes)
            .transpose()?,
        custom_iv: cli
            .custom_hls_iv
            .as_deref()
            .map(parse_hex_bytes)
            .transpose()?,
        ad_keywords: cli.ad_keyword.clone(),
    };

    log::info!("Extracting manifest: {}", cli.input);
    let dispatcher = StreamDispatcher::new(http.clone(), extractor_opts);
    let (extractor, _ctx, mut streams) = dispatcher.extract(&cli.input, headers).await?;

    print_stream_table(&streams);

    let mut selected = select_streams(&cli, &mut streams)?;
    if selected.is_empty() {
        log::warn!("No streams selected. Exiting.");
        return Ok(());
    }

    let save_name = sanitize_file_name(
        cli.save_name
            .as_deref()
            .unwrap_or(&infer_save_name(&cli.input)),
    );
    let tmp_dir = cli
        .tmp_dir
        .clone()
        .unwrap_or_else(|| cli.save_dir.join(format!(".{save_name}_tmp")));

    let dl_config = DownloadConfig {
        tmp_dir: tmp_dir.clone(),
        save_name: save_name.clone(),
        thread_count: cli.thread_count,
        max_speed_bytes_per_sec: cli.max_speed.as_deref().and_then(parse_speed_limit),
        skip_merge_error: cli.skip_merge_error,
        live_record_limit_secs: cli
            .live_record_limit
            .as_deref()
            .and_then(parse_record_limit),
        concurrent_download: true,
    };

    let manager = DownloadManager::new(http, dl_config, cancel);
    let mut downloaded = manager
        .download_tracks(extractor.as_ref(), &mut selected)
        .await?;

    let needs_external_decryption = downloaded
        .iter()
        .any(|output| output.needs_external_decryption);

    if needs_external_decryption {
        if cli.key.is_empty() {
            anyhow::bail!(
                "Selected track(s) require CENC or SAMPLE-AES decryption, but no --key was supplied"
            );
        }

        for key in &cli.key {
            if let Some((kid, key_hex)) = key.split_once(':') {
                if kid.is_empty()
                    || parse_hex_bytes(kid).is_err()
                    || key_hex.is_empty()
                    || parse_hex_bytes(key_hex).is_err()
                {
                    anyhow::bail!("Invalid KID:KEY decryption key: {key}");
                }
            } else if parse_hex_bytes(key).is_err() {
                anyhow::bail!("Invalid hex decryption key: {key}");
            }
        }

        let decrypt_opts = DecryptOptions {
            engine: cli.decryption_engine.into(),
            binary_path: cli.decryption_binary_path.clone(),
            keys: cli.key.clone(),
        };
        for out in &mut downloaded {
            if !out.needs_external_decryption {
                continue;
            }

            let dec_path = out.file_path.with_extension("dec.mp4");
            log::info!("Decrypting track #{}...", out.index);
            if let Err(error) = decrypt_track(&out.file_path, &dec_path, &decrypt_opts).await {
                log::error!(
                    "Failed to decrypt track #{} ({}): {error}",
                    out.index,
                    out.file_path.display()
                );
                return Err(error.into());
            }

            if let Err(error) = tokio::fs::rename(&dec_path, &out.file_path).await {
                log::error!("Failed to replace decrypted track #{}: {error}", out.index);
                return Err(error.into());
            }
        }
    }

    tokio::fs::create_dir_all(&cli.save_dir).await?;
    let mux_format: MuxFormat = cli.mux_format.into();

    let video_count = selected
        .iter()
        .filter(|s| s.media_type == Some(MediaType::Video))
        .count();

    if cli.skip_merge || video_count > 1 {
        // Save each track individually with resolution/index suffixes when multiple video tracks are selected.
        for (out, spec) in downloaded.iter().zip(selected.iter()) {
            let ext = out
                .file_path
                .extension()
                .and_then(|e| e.to_str())
                .unwrap_or("mp4");
            let tag = track_file_suffix(spec, out.index, downloaded.len());
            let dest = cli.save_dir.join(format!("{save_name}{tag}.{ext}"));
            tokio::fs::copy(&out.file_path, &dest).await?;
            log::info!("Saved: {}", dest.display());
        }
    } else if downloaded.len() == 1 {
        let ext = downloaded[0]
            .file_path
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or(mux_format.extension());
        let dest = cli.save_dir.join(format!("{save_name}.{ext}"));
        tokio::fs::copy(&downloaded[0].file_path, &dest).await?;
        log::info!("Saved: {}", dest.display());
    } else {
        let final_output = cli
            .save_dir
            .join(format!("{save_name}.{}", mux_format.extension()));
        log::info!(
            "Muxing {} tracks -> {}",
            downloaded.len(),
            final_output.display()
        );
        mux_tracks(
            &downloaded,
            &MuxOptions {
                ffmpeg_path: cli.ffmpeg_binary_path.clone(),
                format: mux_format,
                output_path: final_output.clone(),
                use_concat_demuxer: false,
                keep_temp_files: !cli.del_after_done,
                apply_aac_bsf: true,
            },
        )
        .await?;
        log::info!("Done: {}", final_output.display());
    }

    if cli.del_after_done && tmp_dir.exists() {
        let _ = tokio::fs::remove_dir_all(&tmp_dir).await;
    }

    Ok(())
}

fn track_file_suffix(spec: &StreamSpec, idx: usize, total: usize) -> String {
    if total <= 1 {
        return String::new();
    }
    if let Some(res) = &spec.resolution {
        format!("_{res}")
    } else if let Some(lang) = &spec.language {
        format!("_{lang}_{idx}")
    } else {
        format!("_track{idx}")
    }
}

/// Expands `@args.txt` arguments and auto-loads `m3u8dl.conf` next to the binary if present.
fn expand_config_and_arg_files(raw_args: Vec<String>) -> Result<Vec<String>> {
    let mut out = Vec::new();
    if let Some(bin) = raw_args.first() {
        out.push(bin.clone());
    }

    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
    {
        let conf = dir.join("m3u8dl.conf");
        if conf.is_file()
            && let Ok(text) = std::fs::read_to_string(conf)
            && let Ok(parsed) = shell_words::split(&text)
        {
            out.extend(parsed);
        }
    }

    for arg in raw_args.into_iter().skip(1) {
        if let Some(file_path) = arg.strip_prefix('@')
            && Path::new(file_path).is_file()
        {
            let text = std::fs::read_to_string(file_path)?;
            out.extend(shell_words::split(&text)?);
        } else {
            out.push(arg);
        }
    }

    Ok(out)
}

fn parse_headers(raw: &[String]) -> HashMap<String, String> {
    let mut map = HashMap::new();
    for item in raw {
        if let Some((k, v)) = item.split_once(':') {
            map.insert(k.trim().to_string(), v.trim().to_string());
        }
    }
    map
}

fn print_stream_table(streams: &[StreamSpec]) {
    let term_cols = Term::stdout().size().1 as usize;
    let compact = term_cols > 0 && term_cols < 80;

    println!("\nAvailable streams:");
    for (i, s) in streams.iter().enumerate() {
        let kind = match s.media_type {
            Some(MediaType::Video) => "Video",
            Some(MediaType::Audio) => "Audio",
            Some(MediaType::Subtitles) => "Sub  ",
            Some(MediaType::ClosedCaptions) => "CC   ",
            None => "Track",
        };
        let detail = s
            .resolution
            .as_deref()
            .or(s.channels.as_deref())
            .unwrap_or("");
        let bw = s
            .bandwidth
            .map(|b| format!("{}/s", format_bytes(b / 8)))
            .unwrap_or_default();
        let codec = s.codecs.as_deref().unwrap_or("");
        let lang = s.language.as_deref().unwrap_or("");
        let dur = s
            .playlist
            .as_ref()
            .map(|p| {
                if p.is_live {
                    "LIVE".to_string()
                } else {
                    format_duration(p.total_duration)
                }
            })
            .unwrap_or_default();

        if compact {
            let mut parts: Vec<String> = Vec::new();
            if !detail.is_empty() {
                parts.push(detail.to_string());
            }
            if !bw.is_empty() {
                parts.push(bw);
            }
            if !codec.is_empty() {
                parts.push(codec.to_string());
            }
            if !lang.is_empty() {
                parts.push(lang.to_string());
            }
            if !dur.is_empty() {
                parts.push(dur);
            }
            println!("[{i:>2}] {kind} | {}", parts.join(" | "));
        } else {
            let lang_col = if lang.is_empty() {
                String::new()
            } else {
                format!(" | {lang}")
            };
            println!("[{i:>2}] {kind} | {detail:<10} | {bw:<11} | {codec:<14}{lang_col} | {dur}");
        }
    }
    println!();
}

fn select_streams(cli: &Cli, streams: &mut [StreamSpec]) -> Result<Vec<StreamSpec>> {
    let has_filter = cli.auto_select
        || cli.select_video.is_some()
        || cli.select_audio.is_some()
        || cli.select_subtitle.is_some();

    if has_filter {
        let mut chosen = Vec::new();
        chosen.extend(filter_by_type(
            streams,
            MediaType::Video,
            cli.select_video.as_deref().or(Some("best")),
        )?);
        chosen.extend(filter_by_type(
            streams,
            MediaType::Audio,
            cli.select_audio.as_deref().or(Some("best")),
        )?);
        if !cli.drop_subtitle {
            chosen.extend(filter_by_type(
                streams,
                MediaType::Subtitles,
                cli.select_subtitle.as_deref().or(Some("all")),
            )?);
        }
        return Ok(chosen);
    }

    print!("Select tracks (e.g. `0 8`, `all`, or Enter for best): ");
    io::stdout().flush()?;
    let mut line = String::new();
    io::stdin().read_line(&mut line)?;
    let trimmed = line.trim();

    if trimmed.is_empty() {
        let mut chosen = Vec::new();
        chosen.extend(filter_by_type(streams, MediaType::Video, Some("best"))?);
        chosen.extend(filter_by_type(streams, MediaType::Audio, Some("best"))?);
        return Ok(chosen);
    }
    if trimmed.eq_ignore_ascii_case("all") {
        return Ok(streams.to_vec());
    }

    let mut chosen = Vec::new();
    for token in trimmed.split(|c: char| c.is_whitespace() || c == ',') {
        if let Ok(idx) = token.parse::<usize>()
            && let Some(spec) = streams.get(idx)
        {
            chosen.push(spec.clone());
        }
    }
    Ok(chosen)
}

fn filter_by_type(
    streams: &[StreamSpec],
    target_type: MediaType,
    rule: Option<&str>,
) -> Result<Vec<StreamSpec>> {
    let Some(rule_str) = rule else {
        return Ok(Vec::new());
    };

    let mut matching: Vec<StreamSpec> = streams
        .iter()
        .filter(|s| s.media_type == Some(target_type))
        .cloned()
        .collect();

    if matching.is_empty() {
        return Ok(Vec::new());
    }

    matching.sort_by_key(|s| s.bandwidth.unwrap_or(0));

    match rule_str.to_ascii_lowercase().as_str() {
        "best" => Ok(matching.pop().into_iter().collect()),
        "worst" => Ok(matching.into_iter().take(1).collect()),
        "all" => Ok(matching),
        pattern => {
            let re = Regex::new(pattern).map_err(|e| {
                m3u8dl::error::M3u8dlError::Parse(format!("Invalid filter regex: {e}"))
            })?;
            Ok(matching
                .into_iter()
                .filter(|s| {
                    let haystack = format!(
                        "{} {} {} {}",
                        s.resolution.as_deref().unwrap_or(""),
                        s.language.as_deref().unwrap_or(""),
                        s.name.as_deref().unwrap_or(""),
                        s.codecs.as_deref().unwrap_or("")
                    );
                    re.is_match(&haystack)
                })
                .collect())
        }
    }
}

fn parse_speed_limit(input: &str) -> Option<u64> {
    let s = input.trim().to_ascii_uppercase();
    if let Some(num) = s.strip_suffix('M') {
        num.parse::<f64>()
            .ok()
            .map(|v| (v * 1024.0 * 1024.0) as u64)
    } else if let Some(num) = s.strip_suffix('K') {
        num.parse::<f64>().ok().map(|v| (v * 1024.0) as u64)
    } else {
        s.parse::<u64>().ok()
    }
}

fn parse_record_limit(input: &str) -> Option<u64> {
    if let Some(secs) = parse_iso8601_duration(input) {
        return Some(secs as u64);
    }
    let parts: Vec<&str> = input.trim().split(':').collect();
    match parts.len() {
        1 => parts[0].parse().ok(),
        2 => {
            let m: u64 = parts[0].parse().ok()?;
            let s: u64 = parts[1].parse().ok()?;
            Some(m * 60 + s)
        }
        3 => {
            let h: u64 = parts[0].parse().ok()?;
            let m: u64 = parts[1].parse().ok()?;
            let s: u64 = parts[2].parse().ok()?;
            Some(h * 3600 + m * 60 + s)
        }
        _ => None,
    }
}

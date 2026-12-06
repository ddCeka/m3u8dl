use anyhow::{Context, Result};
use clap::{Parser, ValueEnum};
use m3u8dl::common::crypto::parse_hex_bytes;
use m3u8dl::common::entity::{EncryptMethod, MediaType, OutputFile, StreamSpec};
use m3u8dl::common::http::{HttpClient, HttpConfig};
use m3u8dl::common::util::{format_bytes, format_duration, infer_save_name, sanitize_file_name};
use m3u8dl::downloader::manager::{DownloadConfig, DownloadManager};
use m3u8dl::muxer::decryptor::{DecryptEngine, DecryptOptions, decrypt_track};
use m3u8dl::muxer::ffmpeg::{MuxFormat, MuxOptions, mux_tracks, probe_media_info};
use m3u8dl::parser::extractor::{ExtractorOptions, StreamDispatcher};
use regex::Regex;
use std::collections::HashMap;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use tokio::fs;
use tokio_util::sync::CancellationToken;
use tracing_subscriber::EnvFilter;

#[derive(Debug, Clone, Copy, ValueEnum)]
enum CliDecryptEngine {
    Mp4decrypt,
    ShakaPackager,
    Ffmpeg,
}

impl From<CliDecryptEngine> for DecryptEngine {
    fn from(val: CliDecryptEngine) -> Self {
        match val {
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
    fn from(val: CliMuxFormat) -> Self {
        match val {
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
    #[arg(long)]
    save_dir: Option<PathBuf>,

    /// Set output file name
    #[arg(long)]
    save_name: Option<String>,

    /// Set temporary file directory
    #[arg(long)]
    tmp_dir: Option<PathBuf>,

    /// Override base URL for relative manifest segments
    #[arg(long)]
    base_url: Option<String>,

    /// Number of concurrent download threads
    #[arg(long, default_value_t = 16)]
    thread_count: usize,

    /// Retry count per segment or manifest request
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

    /// Custom proxy URL (e.g. `http://127.0.0.1:8888`)
    #[arg(long)]
    custom_proxy: Option<String>,

    /// Disable system proxy usage
    #[arg(long, default_value_t = false)]
    no_system_proxy: bool,

    /// Decryption keys in `KID:KEY` or `KEY` hex format
    #[arg(long)]
    key: Vec<String>,

    /// Read decryption keys line-by-line from a text file
    #[arg(long)]
    key_text_file: Option<PathBuf>,

    /// Override HLS decryption method (`AES-128`, `AES-128-ECB`, `CENC`, `NONE`)
    #[arg(long)]
    custom_hls_method: Option<String>,

    /// Override HLS decryption key (hex string or path to 16-byte key file)
    #[arg(long)]
    custom_hls_key: Option<String>,

    /// Override HLS initialization vector in hex
    #[arg(long)]
    custom_hls_iv: Option<String>,

    /// External CENC decryption engine
    #[arg(long, value_enum, default_value_t = CliDecryptEngine::Mp4decrypt)]
    decryption_engine: CliDecryptEngine,

    /// Path to `mp4decrypt` or `shaka-packager` binary
    #[arg(long)]
    decryption_binary_path: Option<PathBuf>,

    /// Path to `ffmpeg` binary
    #[arg(long)]
    ffmpeg_binary_path: Option<PathBuf>,

    /// Select video streams by regex or `best`/`worst`/`all`
    #[arg(short = 'v', long)]
    select_video: Option<String>,

    /// Select audio streams by regex or `best`/`worst`/`all`
    #[arg(short = 'a', long)]
    select_audio: Option<String>,

    /// Select subtitle streams by regex or `best`/`worst`/`all`
    #[arg(short = 's', long)]
    select_subtitle: Option<String>,

    /// Automatically pick best video, best audio, and all subtitles without prompting
    #[arg(long, default_value_t = false)]
    auto_select: bool,

    /// Filter out HLS segments matching ad URL regex keywords
    #[arg(long)]
    ad_keyword: Vec<String>,

    /// Mux downloaded tracks after completion
    #[arg(short = 'M', long, default_value_t = false)]
    mux_after_done: bool,

    /// Output container format when muxing
    #[arg(long, value_enum, default_value_t = CliMuxFormat::Mp4)]
    mux_format: CliMuxFormat,

    /// Skip binary merge and keep raw segment files
    #[arg(long, default_value_t = false)]
    skip_merge: bool,

    /// Continue merging even if some segments fail to download
    #[arg(long, default_value_t = false)]
    skip_merge_error: bool,

    /// Keep temporary track files after muxing
    #[arg(long, default_value_t = false)]
    del_after_done: bool,

    /// Maximum live recording duration in `HH:MM:SS` or seconds
    #[arg(long)]
    live_record_limit: Option<String>,

    /// Download selected tracks sequentially instead of concurrently
    #[arg(long, default_value_t = false)]
    no_concurrent_download: bool,
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .init();

    let raw_args = expand_config_args(std::env::args().collect()).await?;
    let cli = Cli::parse_from(raw_args);

    let cancel = CancellationToken::new();
    let cancel_signal = cancel.clone();
    tokio::spawn(async move {
        if tokio::signal::ctrl_c().await.is_ok() {
            tracing::warn!("Ctrl+C received, stopping downloads gracefully...");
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

    let mut keys = cli.key.clone();
    if let Some(key_file) = &cli.key_text_file {
        let text = fs::read_to_string(key_file)
            .await
            .with_context(|| format!("Failed to read key file: {}", key_file.display()))?;
        for line in text.lines() {
            let trimmed = line.trim();
            if !trimmed.is_empty() && !trimmed.starts_with('#') {
                keys.push(trimmed.to_string());
            }
        }
    }

    let custom_key = resolve_custom_hls_key(cli.custom_hls_key.as_deref()).await?;
    let custom_iv = cli
        .custom_hls_iv
        .as_deref()
        .map(parse_hex_bytes)
        .transpose()?;

    let dispatcher = StreamDispatcher::new(
        http.clone(),
        ExtractorOptions {
            base_url_override: cli.base_url.clone(),
            custom_method: cli.custom_hls_method.clone(),
            custom_key,
            custom_iv,
            ad_keywords: cli.ad_keyword.clone(),
        },
    );

    tracing::info!("Extracting manifest: {}", cli.input);
    let (extractor, _ctx, all_streams) = dispatcher.extract(&cli.input, headers).await?;
    print_stream_table(&all_streams);

    let mut selected = select_streams(&all_streams, &cli)?;
    if selected.is_empty() {
        tracing::warn!("No streams selected. Exiting.");
        return Ok(());
    }

    let save_dir = cli.save_dir.clone().unwrap_or_else(|| PathBuf::from("."));
    let save_name = cli
        .save_name
        .as_deref()
        .map(sanitize_file_name)
        .unwrap_or_else(|| infer_save_name(&cli.input));
    let tmp_dir = cli
        .tmp_dir
        .clone()
        .unwrap_or_else(|| save_dir.join(format!("{save_name}_tmp")));

    fs::create_dir_all(&save_dir).await?;

    let dl_manager = DownloadManager::new(
        http,
        DownloadConfig {
            tmp_dir: tmp_dir.clone(),
            save_name: save_name.clone(),
            thread_count: cli.thread_count,
            max_speed_bytes_per_sec: cli.max_speed.as_deref().and_then(parse_speed_limit),
            skip_merge_error: cli.skip_merge_error,
            live_record_limit_secs: cli
                .live_record_limit
                .as_deref()
                .and_then(parse_duration_limit),
            concurrent_download: !cli.no_concurrent_download,
        },
        cancel,
    );

    let mut outputs = dl_manager
        .download_tracks(extractor.as_ref(), &mut selected)
        .await?;

    if !keys.is_empty() {
        let decrypt_opts = DecryptOptions {
            engine: cli.decryption_engine.into(),
            binary_path: cli.decryption_binary_path.clone(),
            keys,
        };
        for (out, spec) in outputs.iter_mut().zip(selected.iter()) {
            let needs_external_decrypt = spec
                .playlist
                .as_ref()
                .and_then(|p| p.media_parts.first())
                .and_then(|part| part.media_segments.first())
                .is_some_and(|seg| {
                    matches!(
                        seg.encrypt_info.method,
                        EncryptMethod::Cenc
                            | EncryptMethod::SampleAes
                            | EncryptMethod::SampleAesCtr
                    )
                });

            if needs_external_decrypt {
                let decrypted_path = out.file_path.with_extension("dec.mp4");
                tracing::info!("Decrypting track #{}...", out.index);
                decrypt_track(&out.file_path, &decrypted_path, &decrypt_opts).await?;
                out.file_path = decrypted_path;
            }
        }
    }

    for out in &mut outputs {
        if let Ok(infos) = probe_media_info(cli.ffmpeg_binary_path.as_deref(), &out.file_path).await
        {
            out.mediainfos = infos;
        }
    }

    if cli.mux_after_done && outputs.len() > 1 {
        let format: MuxFormat = cli.mux_format.into();
        let final_output = save_dir.join(format!("{save_name}.{}", format.extension()));
        tracing::info!(
            "Muxing {} tracks into {}",
            outputs.len(),
            final_output.display()
        );

        let has_ts_audio = outputs.iter().any(|o| {
            o.file_path
                .extension()
                .and_then(|e| e.to_str())
                .is_some_and(|ext| {
                    ext.eq_ignore_ascii_case("ts") || ext.eq_ignore_ascii_case("aac")
                })
        });

        mux_tracks(
            &outputs,
            &MuxOptions {
                ffmpeg_path: cli.ffmpeg_binary_path.clone(),
                format,
                output_path: final_output.clone(),
                use_concat_demuxer: false,
                keep_temp_files: !cli.del_after_done,
                apply_aac_bsf: has_ts_audio,
            },
        )
        .await?;

        if cli.del_after_done {
            let _ = fs::remove_dir_all(&tmp_dir).await;
        }
        tracing::info!("Completed: {}", final_output.display());
    } else {
        for out in &outputs {
            let ext = out
                .file_path
                .extension()
                .and_then(|e| e.to_str())
                .unwrap_or("mp4");
            let suffix = out
                .lang_code
                .as_deref()
                .map(|l| format!(".{l}"))
                .unwrap_or_default();
            let dest = if outputs.len() == 1 {
                save_dir.join(format!("{save_name}.{ext}"))
            } else {
                save_dir.join(format!("{save_name}{suffix}.{ext}"))
            };
            fs::rename(&out.file_path, &dest)
                .await
                .or_else(|_| std::fs::copy(&out.file_path, &dest).map(|_| ()))?;
            tracing::info!("Saved: {}", dest.display());
        }
        if cli.del_after_done {
            let _ = fs::remove_dir_all(&tmp_dir).await;
        }
    }

    Ok(())
}

/// Expands `@file` response files and default `m3u8dl.conf` arguments placed next to the binary.
async fn expand_config_args(mut args: Vec<String>) -> Result<Vec<String>> {
    let mut expanded = Vec::with_capacity(args.len());
    if let Some(bin) = args.first() {
        expanded.push(bin.clone());
    }

    if let Ok(exe_path) = std::env::current_exe()
        && let Some(exe_dir) = exe_path.parent()
    {
        let default_conf = exe_dir.join("m3u8dl.conf");
        if default_conf.is_file()
            && let Ok(content) = fs::read_to_string(&default_conf).await
            && let Ok(tokens) = shell_words::split(&content)
        {
            expanded.extend(tokens);
        }
    }

    for arg in args.drain(1..) {
        if let Some(path_str) = arg.strip_prefix('@') {
            let content = fs::read_to_string(path_str)
                .await
                .with_context(|| format!("Failed to read response file: {path_str}"))?;
            let tokens = shell_words::split(&content)
                .with_context(|| format!("Invalid quoting in response file: {path_str}"))?;
            expanded.extend(tokens);
        } else {
            expanded.push(arg);
        }
    }

    Ok(expanded)
}

fn parse_headers(raw_headers: &[String]) -> HashMap<String, String> {
    let mut map = HashMap::new();
    for entry in raw_headers {
        if let Some((k, v)) = entry.split_once(':') {
            map.insert(k.trim().to_string(), v.trim().to_string());
        }
    }
    map
}

async fn resolve_custom_hls_key(input: Option<&str>) -> Result<Option<Vec<u8>>> {
    let Some(raw) = input else {
        return Ok(None);
    };
    let path = Path::new(raw);
    if path.is_file() {
        let bytes = fs::read(path).await?;
        return Ok(Some(bytes));
    }
    Ok(Some(parse_hex_bytes(raw)?))
}

fn parse_speed_limit(spec: &str) -> Option<u64> {
    let s = spec.trim().to_ascii_uppercase();
    if let Some(num) = s.strip_suffix('G') {
        num.trim()
            .parse::<f64>()
            .ok()
            .map(|v| (v * 1024.0 * 1024.0 * 1024.0) as u64)
    } else if let Some(num) = s.strip_suffix('M') {
        num.trim()
            .parse::<f64>()
            .ok()
            .map(|v| (v * 1024.0 * 1024.0) as u64)
    } else if let Some(num) = s.strip_suffix('K') {
        num.trim().parse::<f64>().ok().map(|v| (v * 1024.0) as u64)
    } else {
        s.parse::<u64>().ok()
    }
}

fn parse_duration_limit(spec: &str) -> Option<u64> {
    let parts: Vec<&str> = spec.trim().split(':').collect();
    match parts.len() {
        1 => parts[0].parse::<u64>().ok(),
        2 => {
            let m = parts[0].parse::<u64>().ok()?;
            let s = parts[1].parse::<u64>().ok()?;
            Some(m * 60 + s)
        }
        3 => {
            let h = parts[0].parse::<u64>().ok()?;
            let m = parts[1].parse::<u64>().ok()?;
            let s = parts[2].parse::<u64>().ok()?;
            Some(h * 3600 + m * 60 + s)
        }
        _ => None,
    }
}

fn print_stream_table(streams: &[StreamSpec]) {
    println!("\nAvailable streams:");
    for (idx, s) in streams.iter().enumerate() {
        let kind = s
            .media_type
            .map(|t| format!("{t:?}"))
            .unwrap_or_else(|| "Unknown".into());
        let res = s.resolution.as_deref().unwrap_or("-");
        let bw = s
            .bandwidth
            .map(|b| format!("{}/s", format_bytes(b / 8)))
            .unwrap_or_else(|| "-".into());
        let lang = s.language.as_deref().unwrap_or("-");
        let name = s.name.as_deref().unwrap_or("-");
        let codecs = s.codecs.as_deref().unwrap_or("-");
        let dur = s
            .playlist
            .as_ref()
            .map(|p| format_duration(p.total_duration))
            .unwrap_or_else(|| "-".into());

        println!(
            "  [{idx:>2}] {kind:<9} | {res:<10} | {bw:<11} | {codecs:<14} | lang={lang:<6} | {name} ({dur})"
        );
    }
    println!();
}

fn select_streams(streams: &[StreamSpec], cli: &Cli) -> Result<Vec<StreamSpec>> {
    let has_explicit_filter =
        cli.select_video.is_some() || cli.select_audio.is_some() || cli.select_subtitle.is_some();

    if cli.auto_select || has_explicit_filter {
        let mut chosen = Vec::new();

        let video_rule =
            cli.select_video
                .as_deref()
                .unwrap_or(if cli.auto_select { "best" } else { "" });
        if !video_rule.is_empty() {
            chosen.extend(filter_by_rule(streams, MediaType::Video, video_rule)?);
        }

        let audio_rule =
            cli.select_audio
                .as_deref()
                .unwrap_or(if cli.auto_select { "best" } else { "" });
        if !audio_rule.is_empty() {
            chosen.extend(filter_by_rule(streams, MediaType::Audio, audio_rule)?);
        }

        let sub_rule = cli
            .select_subtitle
            .as_deref()
            .unwrap_or(if cli.auto_select { "all" } else { "" });
        if !sub_rule.is_empty() {
            chosen.extend(filter_by_rule(streams, MediaType::Subtitles, sub_rule)?);
        }

        return Ok(chosen);
    }

    if streams.len() == 1 {
        return Ok(streams.to_vec());
    }

    print!("Enter stream indices separated by comma or space (e.g. `0 1`, or `all`): ");
    io::stdout().flush()?;

    let mut input = String::new();
    io::stdin().read_line(&mut input)?;
    let trimmed = input.trim();

    if trimmed.eq_ignore_ascii_case("all") {
        return Ok(streams.to_vec());
    }

    let mut chosen = Vec::new();
    for token in trimmed.split([',', ' ']).filter(|t| !t.is_empty()) {
        if let Ok(idx) = token.parse::<usize>()
            && let Some(spec) = streams.get(idx)
        {
            chosen.push(spec.clone());
        }
    }

    Ok(chosen)
}

fn filter_by_rule(
    streams: &[StreamSpec],
    target_type: MediaType,
    rule: &str,
) -> Result<Vec<StreamSpec>> {
    let mut matching: Vec<StreamSpec> = streams
        .iter()
        .filter(|s| {
            s.media_type == Some(target_type)
                || (target_type == MediaType::Video && s.media_type.is_none())
        })
        .cloned()
        .collect();

    if matching.is_empty() {
        return Ok(Vec::new());
    }

    matching.sort_by_key(|s| s.bandwidth.unwrap_or(0));

    match rule.trim().to_ascii_lowercase().as_str() {
        "all" => Ok(matching),
        "best" => Ok(matching.into_iter().rev().take(1).collect()),
        "worst" => Ok(matching.into_iter().take(1).collect()),
        "none" | "false" => Ok(Vec::new()),
        pattern => {
            let re = Regex::new(pattern)
                .map_err(|e| anyhow::anyhow!("Invalid selection regex '{pattern}': {e}"))?;
            Ok(matching
                .into_iter()
                .filter(|s| {
                    let haystack = format!(
                        "{} {} {} {} {}",
                        s.resolution.as_deref().unwrap_or(""),
                        s.language.as_deref().unwrap_or(""),
                        s.name.as_deref().unwrap_or(""),
                        s.codecs.as_deref().unwrap_or(""),
                        s.bandwidth.unwrap_or(0)
                    );
                    re.is_match(&haystack)
                })
                .collect())
        }
    }
}

use crate::common::util::find_binary;
use crate::error::{M3u8dlError, Result};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use tokio::process::Command;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DecryptEngine {
    Mp4Decrypt,
    ShakaPackager,
    Ffmpeg,
}

#[derive(Debug, Clone)]
pub struct DecryptOptions {
    pub engine: DecryptEngine,
    pub binary_path: Option<PathBuf>,
    /// Keys formatted as `KID:KEY` or raw `KEY` hex strings.
    pub keys: Vec<String>,
}

/// Decrypts an encrypted MP4/M4A/TS track using an external DRM tool (`mp4decrypt`, `shaka-packager`, or `ffmpeg`).
pub async fn decrypt_track(
    input_path: &Path,
    output_path: &Path,
    options: &DecryptOptions,
) -> Result<()> {
    if options.keys.is_empty() {
        return Err(M3u8dlError::Crypto(
            "Decryption requested but no keys were provided".into(),
        ));
    }

    match options.engine {
        DecryptEngine::Mp4Decrypt => run_mp4decrypt(input_path, output_path, options).await,
        DecryptEngine::ShakaPackager => run_shaka_packager(input_path, output_path, options).await,
        DecryptEngine::Ffmpeg => run_ffmpeg_decrypt(input_path, output_path, options).await,
    }
}

async fn run_mp4decrypt(
    input_path: &Path,
    output_path: &Path,
    options: &DecryptOptions,
) -> Result<()> {
    let bin = find_binary(options.binary_path.as_deref(), "mp4decrypt")?;
    let mut cmd = Command::new(&bin);
    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());

    for raw_key in &options.keys {
        cmd.arg("--key");
        // mp4decrypt requires `KID:KEY`; default to track index `1` when only a bare key is supplied.
        if raw_key.contains(':') {
            cmd.arg(raw_key);
        } else {
            cmd.arg(format!("1:{raw_key}"));
        }
    }

    cmd.arg(input_path).arg(output_path);

    let output = cmd.output().await?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(M3u8dlError::ExternalTool {
            tool: "mp4decrypt".into(),
            message: stderr.trim().to_string(),
        });
    }

    Ok(())
}

async fn run_shaka_packager(
    input_path: &Path,
    output_path: &Path,
    options: &DecryptOptions,
) -> Result<()> {
    let bin = find_binary(options.binary_path.as_deref(), "shaka-packager")?;
    let mut cmd = Command::new(&bin);
    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());

    let stream_arg = format!(
        "in={},stream=0,output={}",
        input_path.display(),
        output_path.display()
    );
    cmd.arg(stream_arg).arg("--enable_raw_key_decryption");

    for raw_key in &options.keys {
        let formatted = if let Some((kid, key)) = raw_key.split_once(':') {
            format!("label=:key_id={kid}:key={key}")
        } else {
            format!("label=:key_id=00000000000000000000000000000000:key={raw_key}")
        };
        cmd.arg("--keys").arg(formatted);
    }

    let output = cmd.output().await?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(M3u8dlError::ExternalTool {
            tool: "shaka-packager".into(),
            message: stderr.trim().to_string(),
        });
    }

    Ok(())
}

async fn run_ffmpeg_decrypt(
    input_path: &Path,
    output_path: &Path,
    options: &DecryptOptions,
) -> Result<()> {
    let bin = find_binary(options.binary_path.as_deref(), "ffmpeg")?;
    let first_key = options
        .keys
        .first()
        .ok_or_else(|| M3u8dlError::Crypto("Missing key for ffmpeg decryption".into()))?;
    let key_hex = first_key
        .split_once(':')
        .map(|(_, k)| k)
        .unwrap_or(first_key);

    let output = Command::new(&bin)
        .arg("-y")
        .arg("-decryption_key")
        .arg(key_hex)
        .arg("-i")
        .arg(input_path)
        .arg("-c")
        .arg("copy")
        .arg(output_path)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .await?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(M3u8dlError::ExternalTool {
            tool: "ffmpeg".into(),
            message: stderr.trim().to_string(),
        });
    }

    Ok(())
}

use crate::error::{M3u8dlError, Result};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use url::Url;

const INVALID_FILENAME_CHARS: &[char] = &['<', '>', ':', '"', '/', '\\', '|', '?', '*'];

/// Replaces OS-illegal filename characters and trims trailing dots/spaces required by Windows.
pub fn sanitize_file_name(name: &str) -> String {
    let cleaned: String = name
        .chars()
        .map(|c| {
            if INVALID_FILENAME_CHARS.contains(&c) || c.is_control() {
                '_'
            } else {
                c
            }
        })
        .collect();

    let trimmed = cleaned.trim().trim_end_matches(['.', ' ']);
    if trimmed.is_empty() {
        "output".to_string()
    } else {
        trimmed.to_string()
    }
}

/// Truncates a filename safely on UTF-8 char boundaries, appending a short SHA-256 suffix to prevent collisions.
pub fn truncate_file_name(name: &str, max_bytes: usize) -> String {
    if name.len() <= max_bytes {
        return name.to_string();
    }

    let mut hasher = Sha256::new();
    hasher.update(name.as_bytes());
    let hash_hex = hex::encode(hasher.finalize());
    let suffix = format!("_{}", &hash_hex[..8]);

    let budget = max_bytes.saturating_sub(suffix.len());
    let mut end = 0;
    for (idx, ch) in name.char_indices() {
        if idx + ch.len_utf8() > budget {
            break;
        }
        end = idx + ch.len_utf8();
    }

    format!("{}{}", &name[..end], suffix)
}

/// Resolves a relative segment or playlist URI against a base manifest URL.
pub fn combine_url(base_url: &str, relative_url: &str) -> Result<String> {
    let trimmed = relative_url.trim();
    if trimmed.starts_with("http://")
        || trimmed.starts_with("https://")
        || trimmed.starts_with("data:")
    {
        return Ok(trimmed.to_string());
    }

    let base = Url::parse(base_url)?;
    let joined = base.join(trimmed)?;
    Ok(joined.to_string())
}

/// Extracts a clean base filename from a URL path, falling back to a timestamp if absent.
pub fn infer_save_name(input_url: &str) -> String {
    if let Ok(parsed) = Url::parse(input_url)
        && let Some(stem) = parsed
            .path_segments()
            .and_then(|mut s| s.rfind(|seg| !seg.is_empty()))
            .and_then(|file| Path::new(file).file_stem())
            .and_then(|s| s.to_str())
    {
        let sanitized = sanitize_file_name(stem);
        if !sanitized.is_empty() && sanitized != "output" {
            return truncate_file_name(&sanitized, 180);
        }
    }

    let now = chrono::Local::now().format("%Y%m%d_%H%M%S");
    format!("m3u8dl_{now}")
}

/// Formats byte counts into human-readable units (e.g., `12.45 MB`).
pub fn format_bytes(bytes: u64) -> String {
    const UNITS: &[&str] = &["B", "KB", "MB", "GB", "TB"];
    let mut size = bytes as f64;
    let mut unit_idx = 0;

    while size >= 1024.0 && unit_idx < UNITS.len() - 1 {
        size /= 1024.0;
        unit_idx += 1;
    }

    if unit_idx == 0 {
        format!("{bytes} B")
    } else {
        format!("{size:.2} {}", UNITS[unit_idx])
    }
}

/// Formats seconds into `HH:MM:SS` or `MM:SS`.
pub fn format_duration(total_secs: f64) -> String {
    let secs = total_secs.max(0.0).round() as u64;
    let h = secs / 3600;
    let m = (secs % 3600) / 60;
    let s = secs % 60;

    if h > 0 {
        format!("{h:02}:{m:02}:{s:02}")
    } else {
        format!("{m:02}:{s:02}")
    }
}

/// Resolves an external binary from an explicit CLI path, next to the current executable, or in `PATH`.
pub fn find_binary(custom_path: Option<&Path>, tool_name: &str) -> Result<PathBuf> {
    if let Some(path) = custom_path {
        if path.is_file() {
            return Ok(path.to_path_buf());
        }
        return Err(M3u8dlError::ExternalTool {
            tool: tool_name.to_string(),
            message: format!("Specified path does not exist: {}", path.display()),
        });
    }

    // Check alongside the m3u8dl executable first to mirror N_m3u8DL-RE portable folder behavior.
    if let Ok(exe_path) = std::env::current_exe()
        && let Some(exe_dir) = exe_path.parent()
    {
        let candidate = exe_dir.join(if cfg!(windows) {
            format!("{tool_name}.exe")
        } else {
            tool_name.to_string()
        });
        if candidate.is_file() {
            return Ok(candidate);
        }
    }

    which::which(tool_name).map_err(|_| M3u8dlError::ExternalTool {
        tool: tool_name.to_string(),
        message: format!("'{tool_name}' not found in executable directory or system PATH"),
    })
}

/// Parses ISO-8601 durations (e.g., `PT1H2M3.5S`) commonly found in DASH MPD manifests.
pub fn parse_iso8601_duration(input: &str) -> Option<f64> {
    let s = input.trim().strip_prefix("PT")?;
    let mut total = 0.0;
    let mut num_buf = String::new();

    for ch in s.chars() {
        if ch.is_ascii_digit() || ch == '.' {
            num_buf.push(ch);
        } else {
            let val: f64 = num_buf.parse().ok()?;
            num_buf.clear();
            match ch {
                'H' => total += val * 3600.0,
                'M' => total += val * 60.0,
                'S' => total += val,
                _ => return None,
            }
        }
    }

    Some(total)
}

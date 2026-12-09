use crate::error::{M3u8dlError, Result};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::path::{Path, PathBuf};
use url::Url;

const INVALID_FILENAME_CHARS: &[char] = &['<', '>', ':', '"', '/', '\\', '|', '?', '*'];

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

pub fn truncate_file_name(name: &str, max_bytes: usize) -> String {
    if name.len() <= max_bytes {
        return name.to_string();
    }

    let mut hasher = DefaultHasher::new();
    name.hash(&mut hasher);
    let hash_hex = format!("{:016x}", hasher.finish());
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

fn utc_timestamp_compact() -> String {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);

    let sod = secs % 86_400;
    let hour = sod / 3600;
    let min = (sod % 3600) / 60;
    let sec = sod % 60;

    // Civil date from Unix days (Howard Hinnant's algorithm)
    let z = (secs / 86_400) as i64 + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if month <= 2 { y + 1 } else { y };

    format!("{year:04}{month:02}{day:02}_{hour:02}{min:02}{sec:02}")
}

pub fn infer_save_name(input_url: &str) -> String {
    if let Ok(parsed) = Url::parse(input_url)
        && let Some(segments) = parsed.path_segments()
    {
        let non_empty: Vec<&str> = segments.filter(|s| !s.is_empty()).collect();
        if let Some(&last) = non_empty.last() {
            let last_stem = Path::new(last)
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or(last);

            let candidate = if last_stem.eq_ignore_ascii_case("manifest") && non_empty.len() >= 2 {
                let prev = non_empty[non_empty.len() - 2];
                Path::new(prev)
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .unwrap_or(last_stem)
            } else {
                last_stem
            };

            let sanitized = sanitize_file_name(candidate);
            if !sanitized.is_empty() && sanitized != "output" {
                return truncate_file_name(&sanitized, 180);
            }
        }
    }

    format!("m3u8dl_{}", utc_timestamp_compact())
}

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

    let bin_name = if cfg!(windows) {
        format!("{tool_name}.exe")
    } else {
        tool_name.to_string()
    };

    if let Ok(exe_path) = std::env::current_exe()
        && let Some(exe_dir) = exe_path.parent()
    {
        let candidate = exe_dir.join(&bin_name);
        if candidate.is_file() {
            return Ok(candidate);
        }
    }

    if let Some(paths) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&paths) {
            let candidate = dir.join(&bin_name);
            if candidate.is_file() {
                return Ok(candidate);
            }
        }
    }

    Err(M3u8dlError::ExternalTool {
        tool: tool_name.to_string(),
        message: format!("'{tool_name}' not found in executable directory or system PATH"),
    })
}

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

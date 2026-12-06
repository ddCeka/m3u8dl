use crate::common::entity::{EncryptInfo, EncryptMethod};
use crate::error::{M3u8dlError, Result};
use aes::cipher::{BlockDecryptMut, KeyInit, KeyIvInit, block_padding::Pkcs7};

type Aes128CbcDec = cbc::Decryptor<aes::Aes128>;
type Aes256CbcDec = cbc::Decryptor<aes::Aes256>;
type Aes128EcbDec = ecb::Decryptor<aes::Aes128>;
type Aes256EcbDec = ecb::Decryptor<aes::Aes256>;

/// Decrypts raw segment bytes in-place according to HLS/manifest encryption metadata.
pub fn decrypt_segment(data: &[u8], info: &EncryptInfo, media_sequence: u64) -> Result<Vec<u8>> {
    match info.method {
        EncryptMethod::None => Ok(data.to_vec()),
        EncryptMethod::Aes128 => {
            let key = info
                .key
                .as_deref()
                .ok_or_else(|| M3u8dlError::Crypto("Missing AES key".into()))?;
            let iv = resolve_iv(info.iv.as_deref(), media_sequence)?;
            decrypt_cbc(data, key, &iv)
        }
        EncryptMethod::Aes128Ecb => {
            let key = info
                .key
                .as_deref()
                .ok_or_else(|| M3u8dlError::Crypto("Missing AES-ECB key".into()))?;
            decrypt_ecb(data, key)
        }
        // CENC and Sample-AES require external tools (mp4decrypt/ffmpeg) after download.
        EncryptMethod::Cenc | EncryptMethod::SampleAes | EncryptMethod::SampleAesCtr => {
            Ok(data.to_vec())
        }
        other => Err(M3u8dlError::Crypto(format!(
            "Unsupported inline decryption method: {other:?}"
        ))),
    }
}

/// Derives a 16-byte IV from explicit bytes or falls back to the big-endian media sequence per RFC 8216.
fn resolve_iv(explicit_iv: Option<&[u8]>, media_sequence: u64) -> Result<[u8; 16]> {
    match explicit_iv {
        Some(iv) if iv.len() == 16 => {
            let mut out = [0u8; 16];
            out.copy_from_slice(iv);
            Ok(out)
        }
        Some(iv) => Err(M3u8dlError::Crypto(format!(
            "Invalid IV length: expected 16 bytes, got {}",
            iv.len()
        ))),
        None => {
            let mut out = [0u8; 16];
            out[8..].copy_from_slice(&media_sequence.to_be_bytes());
            Ok(out)
        }
    }
}

fn decrypt_cbc(data: &[u8], key: &[u8], iv: &[u8; 16]) -> Result<Vec<u8>> {
    let mut buf = data.to_vec();
    let decrypted = match key.len() {
        16 => Aes128CbcDec::new_from_slices(key, iv)
            .map_err(|e| M3u8dlError::Crypto(e.to_string()))?
            .decrypt_padded_mut::<Pkcs7>(&mut buf)
            .map_err(|e| M3u8dlError::Crypto(format!("AES-128-CBC unpad failed: {e}")))?,
        32 => Aes256CbcDec::new_from_slices(key, iv)
            .map_err(|e| M3u8dlError::Crypto(e.to_string()))?
            .decrypt_padded_mut::<Pkcs7>(&mut buf)
            .map_err(|e| M3u8dlError::Crypto(format!("AES-256-CBC unpad failed: {e}")))?,
        len => {
            return Err(M3u8dlError::Crypto(format!(
                "Unsupported AES key length: {len} bytes"
            )));
        }
    };
    Ok(decrypted.to_vec())
}

fn decrypt_ecb(data: &[u8], key: &[u8]) -> Result<Vec<u8>> {
    let mut buf = data.to_vec();
    let decrypted = match key.len() {
        16 => Aes128EcbDec::new_from_slices(key)
            .map_err(|e| M3u8dlError::Crypto(e.to_string()))?
            .decrypt_padded_mut::<Pkcs7>(&mut buf)
            .map_err(|e| M3u8dlError::Crypto(format!("AES-128-ECB unpad failed: {e}")))?,
        32 => Aes256EcbDec::new_from_slices(key)
            .map_err(|e| M3u8dlError::Crypto(e.to_string()))?
            .decrypt_padded_mut::<Pkcs7>(&mut buf)
            .map_err(|e| M3u8dlError::Crypto(format!("AES-256-ECB unpad failed: {e}")))?,
        len => {
            return Err(M3u8dlError::Crypto(format!(
                "Unsupported AES key length: {len} bytes"
            )));
        }
    };
    Ok(decrypted.to_vec())
}

/// Parses a `0x`-prefixed or plain hex string into raw bytes for `#EXT-X-KEY` IVs and CLI keys.
pub fn parse_hex_bytes(input: &str) -> Result<Vec<u8>> {
    let trimmed = input
        .trim()
        .strip_prefix("0x")
        .or_else(|| input.trim().strip_prefix("0X"))
        .unwrap_or(input.trim());
    hex::decode(trimmed).map_err(|e| M3u8dlError::Crypto(format!("Invalid hex string: {e}")))
}

use aes::cipher::{BlockEncryptMut, KeyInit, KeyIvInit, block_padding::Pkcs7};
use m3u8dl::common::crypto::{decrypt_segment, parse_hex_bytes};
use m3u8dl::common::entity::{EncryptInfo, EncryptMethod};

type Aes128CbcEnc = cbc::Encryptor<aes::Aes128>;
type Aes256CbcEnc = cbc::Encryptor<aes::Aes256>;
type Aes128EcbEnc = ecb::Encryptor<aes::Aes128>;

fn encrypt_aes128_cbc(plaintext: &[u8], key: &[u8; 16], iv: &[u8; 16]) -> Vec<u8> {
    let mut buf = vec![0u8; plaintext.len() + 16];
    buf[..plaintext.len()].copy_from_slice(plaintext);
    Aes128CbcEnc::new_from_slices(key, iv)
        .unwrap()
        .encrypt_padded_mut::<Pkcs7>(&mut buf, plaintext.len())
        .unwrap()
        .to_vec()
}

fn encrypt_aes256_cbc(plaintext: &[u8], key: &[u8; 32], iv: &[u8; 16]) -> Vec<u8> {
    let mut buf = vec![0u8; plaintext.len() + 16];
    buf[..plaintext.len()].copy_from_slice(plaintext);
    Aes256CbcEnc::new_from_slices(key, iv)
        .unwrap()
        .encrypt_padded_mut::<Pkcs7>(&mut buf, plaintext.len())
        .unwrap()
        .to_vec()
}

fn encrypt_aes128_ecb(plaintext: &[u8], key: &[u8; 16]) -> Vec<u8> {
    let mut buf = vec![0u8; plaintext.len() + 16];
    buf[..plaintext.len()].copy_from_slice(plaintext);
    Aes128EcbEnc::new_from_slices(key)
        .unwrap()
        .encrypt_padded_mut::<Pkcs7>(&mut buf, plaintext.len())
        .unwrap()
        .to_vec()
}

#[test]
fn decrypts_aes128_cbc_with_explicit_iv() {
    let key = [0x01u8; 16];
    let iv = [0x02u8; 16];
    let plaintext = b"MPEG-TS mock segment payload for AES-128-CBC";
    let ciphertext = encrypt_aes128_cbc(plaintext, &key, &iv);

    let info = EncryptInfo {
        method: EncryptMethod::Aes128,
        key: Some(key.to_vec()),
        iv: Some(iv.to_vec()),
        key_uri: None,
        kid: None,
    };

    let decrypted = decrypt_segment(&ciphertext, &info, 999).unwrap();
    assert_eq!(decrypted, plaintext);
}

#[test]
fn decrypts_aes128_cbc_with_rfc8216_sequence_iv_fallback() {
    let key = [0xAAu8; 16];
    let media_sequence: u64 = 0x0102_0304_0506_0708;

    // RFC 8216 Section 5.2: big-endian 64-bit sequence number right-aligned in a 16-byte buffer.
    let mut expected_iv = [0u8; 16];
    expected_iv[8..].copy_from_slice(&media_sequence.to_be_bytes());

    let plaintext = b"Segment encrypted with sequence-derived IV";
    let ciphertext = encrypt_aes128_cbc(plaintext, &key, &expected_iv);

    let info = EncryptInfo {
        method: EncryptMethod::Aes128,
        key: Some(key.to_vec()),
        iv: None,
        key_uri: None,
        kid: None,
    };

    let decrypted = decrypt_segment(&ciphertext, &info, media_sequence).unwrap();
    assert_eq!(decrypted, plaintext);
}

#[test]
fn decrypts_aes256_cbc() {
    let key = [0x55u8; 32];
    let iv = [0x11u8; 16];
    let plaintext = b"AES-256-CBC stream payload";
    let ciphertext = encrypt_aes256_cbc(plaintext, &key, &iv);

    let info = EncryptInfo {
        method: EncryptMethod::Aes128,
        key: Some(key.to_vec()),
        iv: Some(iv.to_vec()),
        key_uri: None,
        kid: None,
    };

    let decrypted = decrypt_segment(&ciphertext, &info, 0).unwrap();
    assert_eq!(decrypted, plaintext);
}

#[test]
fn decrypts_aes128_ecb() {
    let key = [0x77u8; 16];
    let plaintext = b"AES-128-ECB stream payload";
    let ciphertext = encrypt_aes128_ecb(plaintext, &key);

    let info = EncryptInfo {
        method: EncryptMethod::Aes128Ecb,
        key: Some(key.to_vec()),
        iv: None,
        key_uri: None,
        kid: None,
    };

    let decrypted = decrypt_segment(&ciphertext, &info, 0).unwrap();
    assert_eq!(decrypted, plaintext);
}

#[test]
fn passes_through_unencrypted_and_cenc_segments() {
    let payload = b"raw-encrypted-mp4-box-bytes";

    let none_info = EncryptInfo::default();
    assert_eq!(decrypt_segment(payload, &none_info, 0).unwrap(), payload);

    let cenc_info = EncryptInfo {
        method: EncryptMethod::Cenc,
        key: None,
        iv: None,
        key_uri: None,
        kid: Some("12345678123412341234123412341234".into()),
    };
    assert_eq!(decrypt_segment(payload, &cenc_info, 0).unwrap(), payload);
}

#[test]
fn parses_hex_strings_with_or_without_prefix() {
    assert_eq!(
        parse_hex_bytes("0x000102030405060708090a0b0c0d0e0f").unwrap(),
        vec![0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15]
    );
    assert_eq!(
        parse_hex_bytes("0Xdeadbeef").unwrap(),
        vec![0xde, 0xad, 0xbe, 0xef]
    );
    assert_eq!(
        parse_hex_bytes("  cafebabe  ").unwrap(),
        vec![0xca, 0xfe, 0xba, 0xbe]
    );
    assert!(parse_hex_bytes("0xZZZZ").is_err());
}

#[test]
fn rejects_invalid_key_or_iv_lengths() {
    let bad_iv = EncryptInfo {
        method: EncryptMethod::Aes128,
        key: Some(vec![0u8; 16]),
        iv: Some(vec![0u8; 8]),
        key_uri: None,
        kid: None,
    };
    assert!(decrypt_segment(&[0u8; 16], &bad_iv, 0).is_err());

    let bad_key = EncryptInfo {
        method: EncryptMethod::Aes128,
        key: Some(vec![0u8; 10]),
        iv: Some(vec![0u8; 16]),
        key_uri: None,
        kid: None,
    };
    assert!(decrypt_segment(&[0u8; 16], &bad_key, 0).is_err());
}

//! VidFast / VidCore v3 ("vm-key-v2" + section + workflow) protocol codec.
//! Pure Rust crypto: P-256 ECDH/ECDSA, HKDF-SHA256, AES-256-GCM.

use crate::{CryptoError, aes_gcm_decrypt, hmac_sha256, sha256};
use base64::{
    Engine as _,
    engine::general_purpose::{STANDARD_NO_PAD, URL_SAFE_NO_PAD as B64U},
};
use p256::{PublicKey, ecdh::SharedSecret};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Debug, thiserror::Error)]
pub enum V3Error {
    #[error("V3 invalid manifest")]
    InvalidManifest,
    #[error("V3 section decryption failed")]
    SectionDecrypt,
    #[error("V3 envelope decryption failed")]
    EnvelopeDecrypt,
    #[error("V3 crypto error: {0}")]
    Crypto(#[from] CryptoError),
    #[error("V3 serialization error: {0}")]
    Serde(#[from] serde_json::Error),
    #[error("V3 curve error")]
    Curve,
    #[error("V3 base64 error")]
    Base64,
    #[error("V3 protocol: {0}")]
    Protocol(&'static str),
}

/// Canonical JSON: top-level keys sorted lexicographically (what the browser does).
pub fn canon_json<T: Serialize>(value: &T) -> Result<Vec<u8>, V3Error> {
    let v = serde_json::to_value(value)?;
    match v {
        serde_json::Value::Object(obj) => {
            let sorted: BTreeMap<String, serde_json::Value> = obj.into_iter().collect();
            Ok(serde_json::to_vec(&sorted)?)
        }
        other => Ok(serde_json::to_vec(&other)?),
    }
}

pub fn b64u_encode(data: &[u8]) -> String {
    B64U.encode(data)
}

/// Base64 decode that accepts URL-safe or standard alphabets, padded or not.
pub fn b64_any(s: &str) -> Result<Vec<u8>, V3Error> {
    let trimmed = s.trim_end_matches('=');
    if let Ok(v) = B64U.decode(trimmed) {
        return Ok(v);
    }
    let standard: String = s
        .chars()
        .map(|c| match c {
            '-' => '+',
            '_' => '/',
            other => other,
        })
        .collect();
    STANDARD_NO_PAD
        .decode(standard.trim_end_matches('='))
        .map_err(|_| V3Error::Base64)
}

#[derive(Debug, Clone)]
pub struct Manifest {
    pub sections: Vec<Section>,
    pub build_id: String,
    pub package_id: String,
    pub hash_hex: String,
}

#[derive(Debug, Clone)]
pub struct Section {
    pub id: u32,
    pub kind: u8,
    pub region: u8,
}

pub fn parse_manifest(buf: &[u8]) -> Result<Manifest, V3Error> {
    if buf.len() < 4 || &buf[0..4] != b"VFM3" {
        return Err(V3Error::InvalidManifest);
    }
    let mut o = 4usize;
    macro_rules! u8 {
        () => {{
            let v = buf[o];
            o += 1;
            v
        }};
    }
    macro_rules! u16 {
        () => {{
            let v = u16::from_le_bytes([buf[o], buf[o + 1]]);
            o += 2;
            v
        }};
    }
    macro_rules! u32 {
        () => {{
            let v = u32::from_le_bytes([buf[o], buf[o + 1], buf[o + 2], buf[o + 3]]);
            o += 4;
            v
        }};
    }
    macro_rules! skip {
        ($n:expr) => {{
            o += $n;
        }};
    }

    u16!();
    u16!();
    u32!();
    u8!();
    u8!();
    let ns = u16!();
    let ne = u16!();
    u16!();
    u32!();
    u32!();
    u32!();
    skip!(32);
    skip!(16);
    skip!(32);
    u32!();
    u32!();
    u32!();
    u16!();
    u16!();

    let mut sections = Vec::new();
    for _ in 0..ns {
        let id = u32!();
        let kind = u8!();
        let region = u8!();
        u16!();
        u32!();
        u32!();
        u32!();
        u32!();
        skip!(12);
        skip!(32);
        u32!();
        u32!();
        u32!();
        sections.push(Section { id, kind, region });
    }
    for _ in 0..ne {
        u8!();
        u8!();
        u8!();
        u8!();
        u32!();
        u32!();
        u32!();
        u32!();
        u32!();
        u32!();
        u32!();
    }

    let build_id = b64u_encode(&buf[0x20..0x40]);
    let package_id = b64u_encode(&buf[0x40..0x50]);
    let hash_hex: String = sha256(&[buf]).iter().map(|b| format!("{b:02x}")).collect();
    Ok(Manifest {
        sections,
        build_id,
        package_id,
        hash_hex,
    })
}

#[derive(Debug, Clone, Default)]
pub struct Vmc3 {
    pub values: Vec<serde_json::Value>,
}

pub fn parse_vmc3(buf: &[u8]) -> Result<Vmc3, V3Error> {
    if buf.len() < 4 || &buf[0..4] != b"VMC3" {
        return Err(V3Error::Protocol("not VMC3"));
    }
    let mut o = 4usize;
    macro_rules! u16 {
        () => {{
            let v = u16::from_le_bytes([buf[o], buf[o + 1]]);
            o += 2;
            v
        }};
    }
    macro_rules! u32 {
        () => {{
            let v = u32::from_le_bytes([buf[o], buf[o + 1], buf[o + 2], buf[o + 3]]);
            o += 4;
            v
        }};
    }
    u16!();
    u16!();
    let count = u32!() as usize;
    let mut values = Vec::new();
    for _ in 0..count {
        let t = buf[o];
        o += 1;
        match t {
            0 | 1 => values.push(serde_json::Value::Null),
            2 => values.push(serde_json::Value::Bool(false)),
            3 => values.push(serde_json::Value::Bool(true)),
            4 => {
                let f = f64::from_le_bytes(buf[o..o + 8].try_into().unwrap_or([0; 8]));
                o += 8;
                values.push(match serde_json::Number::from_f64(f) {
                    Some(n) => serde_json::Value::Number(n),
                    None => serde_json::Value::Null,
                });
            }
            5 => {
                let n = u32!() as usize;
                let s = String::from_utf8_lossy(buf.get(o..o + n).unwrap_or(&[])).into_owned();
                o += n;
                values.push(serde_json::Value::String(s));
            }
            6 => {
                let n = buf[o] as usize;
                o += 1;
                let s = String::from_utf8_lossy(buf.get(o..o + n).unwrap_or(&[])).into_owned();
                o += n;
                values.push(serde_json::Value::String(s));
            }
            7 => {
                let n = u32!() as usize;
                let units: Vec<u16> = buf
                    .get(o..o + 2 * n)
                    .unwrap_or(&[])
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .map(|c| u16::from_le_bytes(*c))
                    .collect();
                o += 2 * n;
                values.push(serde_json::Value::String(String::from_utf16_lossy(&units)));
            }
            _ => return Err(V3Error::Protocol("VMC3 value type")),
        }
    }
    Ok(Vmc3 { values })
}

/// Pick the single 11-char workflow action identifier out of a constant table.
pub fn pick_action(values: &[serde_json::Value]) -> Result<String, V3Error> {
    let mut found = Vec::new();
    for v in values {
        let Some(s) = v.as_str() else { continue };
        if s.len() != 11 {
            continue;
        }
        if !s
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        {
            continue;
        }
        let has_digit = s.bytes().any(|b| b.is_ascii_digit());
        let has_sep = s.bytes().any(|b| b == b'-' || b == b'_');
        let has_upper = s.bytes().any(|b| b.is_ascii_uppercase());
        let has_lower = s.bytes().any(|b| b.is_ascii_lowercase());
        if !(has_digit || has_sep) || !has_upper || !has_lower {
            continue;
        }
        let mut run = 0usize;
        let mut longest = 0usize;
        for b in s.bytes() {
            if b.is_ascii_lowercase() {
                run += 1;
                longest = longest.max(run);
            } else {
                run = 0;
            }
        }
        if longest > 3 {
            continue;
        }
        found.push(s.to_string());
    }
    match found.len() {
        1 => Ok(found.remove(0)),
        _ => Err(V3Error::Protocol("workflow action")),
    }
}

/// HKDF-SHA256 (RFC 5869) extract-then-expand.
pub fn hkdf_sha256(salt: &[u8], ikm: &[u8], info: &[u8], len: usize) -> Result<Vec<u8>, V3Error> {
    let prk = hmac_sha256(salt, ikm)?;
    let mut okm = Vec::with_capacity(len);
    let mut prev: Vec<u8> = Vec::new();
    let mut counter = 1u8;
    while okm.len() < len {
        let mut data = Vec::with_capacity(prev.len() + info.len() + 1);
        data.extend_from_slice(&prev);
        data.extend_from_slice(info);
        data.push(counter);
        let block = hmac_sha256(&prk, &data)?;
        prev = block.to_vec();
        okm.extend_from_slice(&block);
        counter = counter.saturating_add(1);
        if counter == 0 {
            break;
        }
    }
    okm.truncate(len);
    Ok(okm)
}

/// A decrypted-response envelope as received from the wire.
pub struct Envelope<'a> {
    pub kind: &'a str,
    pub digest: &'a [u8],
    pub header: &'a serde_json::Value,
    pub cipher: &'a str,
}

/// Decrypt a `{header, cipher}` response envelope.
pub fn decrypt_envelope(
    shared: &SharedSecret,
    build_id: &str,
    binding: &str,
    envelope: Envelope<'_>,
    namespace: &str,
) -> Result<Vec<u8>, V3Error> {
    let Envelope {
        kind,
        digest: request_digest,
        header,
        cipher: cipher_b64,
    } = envelope;
    let salt = b64_any(
        header
            .get("salt")
            .and_then(|v| v.as_str())
            .ok_or(V3Error::EnvelopeDecrypt)?,
    )?;
    let nonce = b64_any(
        header
            .get("nonce")
            .and_then(|v| v.as_str())
            .ok_or(V3Error::EnvelopeDecrypt)?,
    )?;
    let info = format!(
        "{}/response/v3/{}/{}/{}/{}",
        namespace,
        build_id,
        binding,
        kind,
        b64u_encode(request_digest)
    );
    let key = hkdf_sha256(
        &salt,
        shared.raw_secret_bytes().as_slice(),
        info.as_bytes(),
        32,
    )?;
    let aad = canon_json(header)?;
    let ciphertext = b64_any(cipher_b64)?;
    let plaintext =
        aes_gcm_decrypt(&key, &nonce, &aad, &ciphertext).map_err(|_| V3Error::EnvelopeDecrypt)?;
    Ok(plaintext.to_vec())
}

/// Decrypt a `.vfs` section file.
pub fn decrypt_section(key: &[u8], buf: &[u8], namespace: &str) -> Result<Vec<u8>, V3Error> {
    if buf.len() < 4 || &buf[0..4] != b"VFS3" {
        return Err(V3Error::Protocol("not VFS3"));
    }
    let mut o = 4usize;
    macro_rules! u16 {
        () => {{
            let v = u16::from_le_bytes([buf[o], buf[o + 1]]);
            o += 2;
            v
        }};
    }
    macro_rules! u32 {
        () => {{
            let v = u32::from_le_bytes([buf[o], buf[o + 1], buf[o + 2], buf[o + 3]]);
            o += 4;
            v
        }};
    }

    u16!();
    u16!();
    u32!();
    o += 1; // type
    o += 1; // flags
    u16!();
    u32!();
    let payload_len = u32!() as usize;
    let nonce = buf.get(o..o + 12).ok_or(V3Error::SectionDecrypt)?.to_vec();
    o += 12;
    o += 32; // digest
    o += 16; // reserved
    o += 12; // aad tag
    if o != 96 {
        return Err(V3Error::SectionDecrypt);
    }
    let header = &buf[0..96];
    let ct = buf.get(o..o + payload_len).ok_or(V3Error::SectionDecrypt)?;

    let mut aad = format!("{namespace}/vm/v3/section-aad\0").into_bytes();
    aad.extend_from_slice(header);

    let plaintext = aes_gcm_decrypt(key, &nonce, &aad, ct).map_err(|_| V3Error::SectionDecrypt)?;
    Ok(plaintext.to_vec())
}

/// Rebuild an uncompressed SEC1 P-256 public key from base64url x/y.
pub fn server_public_key(x_b64u: &str, y_b64u: &str) -> Result<PublicKey, V3Error> {
    let x = b64_any(x_b64u)?;
    let y = b64_any(y_b64u)?;
    if x.len() != 32 || y.len() != 32 {
        return Err(V3Error::Curve);
    }
    let mut point = Vec::with_capacity(65);
    point.push(0x04);
    point.extend_from_slice(&x);
    point.extend_from_slice(&y);
    PublicKey::from_sec1_bytes(&point).map_err(|_| V3Error::Curve)
}

#[derive(Debug, Deserialize, Serialize)]
pub struct VmKeyResponse {
    #[serde(default)]
    pub keys: Vec<SectionKey>,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct SectionKey {
    pub id: u32,
    pub key: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex(bytes: &[u8]) -> String {
        bytes.iter().map(|b| format!("{b:02x}")).collect()
    }

    #[test]
    fn hkdf_matches_rfc5869_case_one() -> Result<(), V3Error> {
        let ikm = [0x0bu8; 22];
        let salt: Vec<u8> = (0u8..=12).collect();
        let info: Vec<u8> = (0xf0u8..=0xf9).collect();
        let okm = hkdf_sha256(&salt, &ikm, &info, 42)?;
        assert_eq!(
            hex(&okm),
            "3cb25f25faacd57a90434f64d0362f2a2d2d0a90cf1a5a4c5db02d56ecc4c5bf34007208d5b887185865"
        );
        Ok(())
    }

    #[test]
    fn pick_action_accepts_both_observed_token_shapes() {
        assert_eq!(
            pick_action(&[serde_json::json!("E667VXFGSf8")])
                .ok()
                .as_deref(),
            Some("E667VXFGSf8")
        );
        assert_eq!(
            pick_action(&[serde_json::json!("vbgEt-wzqEE")])
                .ok()
                .as_deref(),
            Some("vbgEt-wzqEE")
        );
    }

    #[test]
    fn pick_action_rejects_identifier_like_literals() {
        assert!(pick_action(&[serde_json::json!("playbackMp4")]).is_err());
        assert!(pick_action(&[serde_json::json!("fetch")]).is_err());
        assert!(pick_action(&[]).is_err());
    }

    #[test]
    fn base64_decoder_accepts_url_safe_and_standard() {
        let bytes = [0xfb, 0xff, 0x00, 0x01];
        assert_eq!(b64_any(&b64u_encode(&bytes)).ok(), Some(bytes.to_vec()));
        let standard = base64::engine::general_purpose::STANDARD.encode(bytes);
        assert_eq!(b64_any(&standard).ok(), Some(bytes.to_vec()));
    }

    #[test]
    fn canonical_json_sorts_keys() {
        let value = serde_json::json!({"b": 2, "a": 1});
        assert_eq!(canon_json(&value).ok(), Some(br#"{"a":1,"b":2}"#.to_vec()));
    }
}

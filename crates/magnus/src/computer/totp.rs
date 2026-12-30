//! Vault-backed RFC 6238 TOTP generation and WebAuthn passkey secret naming
//! for browser identity auto-fill strictly inside the boundary (Phase 1B).
//!
//! Secret material (`otpauth://...` or Base32 TOTP seed, and CDP WebAuthn
//! PKCS#8 passkey credentials) lives only in `Vault` and is never returned
//! in tool output, snapshots, or logs.

use hmac::{Hmac, Mac};
use sha2::{Sha256, Sha512};
use std::time::{SystemTime, UNIX_EPOCH};

const DEFAULT_PERIOD_SECS: u64 = 30;
const DEFAULT_DIGITS: u32 = 6;
const SHA1_BLOCK_BYTES: usize = 64;
const SHA1_OUT_BYTES: usize = 20;

pub(crate) fn totp_secret_name(id: &str) -> String {
    format!("identity/{id}/totp")
}

pub(crate) fn passkeys_secret_name(id: &str) -> String {
    format!("identity/{id}/passkeys")
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TotpAlg {
    Sha1,
    Sha256,
    Sha512,
}

#[derive(Clone, Debug)]
struct ParsedTotp {
    secret: Vec<u8>,
    digits: u32,
    period: u64,
    alg: TotpAlg,
}

fn decode_base32(raw: &str) -> Result<Vec<u8>, String> {
    let mut bits = 0u32;
    let mut acc = 0u32;
    let mut out = Vec::new();
    for ch in raw.chars() {
        if matches!(ch, ' ' | '-' | '\t' | '\r' | '\n' | '=') {
            continue;
        }
        let val = match ch.to_ascii_uppercase() {
            'A'..='Z' => (ch.to_ascii_uppercase() as u32) - ('A' as u32),
            '2'..='7' => 26 + (ch as u32) - ('2' as u32),
            _ => return Err("invalid Base32 character in TOTP secret".into()),
        };
        acc = (acc << 5) | val;
        bits += 5;
        if bits >= 8 {
            bits -= 8;
            out.push(((acc >> bits) & 0xff) as u8);
        }
    }
    if out.is_empty() {
        return Err("TOTP secret is empty".into());
    }
    Ok(out)
}

fn parse_totp_spec(raw: &str) -> Result<ParsedTotp, String> {
    let trimmed = raw.trim();
    if trimmed.to_ascii_lowercase().starts_with("otpauth://") {
        let u = url::Url::parse(trimmed).map_err(|e| format!("invalid otpauth URL: {e}"))?;
        if !u.scheme().eq_ignore_ascii_case("otpauth") || u.host_str().is_none_or(|h| !h.eq_ignore_ascii_case("totp")) {
            return Err("only otpauth://totp URIs are supported".into());
        }
        let mut secret_b32 = None;
        let mut digits = DEFAULT_DIGITS;
        let mut period = DEFAULT_PERIOD_SECS;
        let mut alg = TotpAlg::Sha1;
        for (k, v) in u.query_pairs() {
            match k.to_ascii_lowercase().as_str() {
                "secret" => secret_b32 = Some(v.into_owned()),
                "digits" => {
                    let d: u32 = v.parse().map_err(|_| "invalid TOTP digits".to_string())?;
                    if !(6..=8).contains(&d) {
                        return Err("TOTP digits must be 6, 7, or 8".into());
                    }
                    digits = d;
                }
                "period" => {
                    let p: u64 = v.parse().map_err(|_| "invalid TOTP period".to_string())?;
                    if !(10..=300).contains(&p) {
                        return Err("TOTP period must be between 10 and 300 seconds".into());
                    }
                    period = p;
                }
                "algorithm" => {
                    alg = match v.to_ascii_uppercase().as_str() {
                        "SHA1" => TotpAlg::Sha1,
                        "SHA256" => TotpAlg::Sha256,
                        "SHA512" => TotpAlg::Sha512,
                        _ => return Err("unsupported TOTP algorithm".into()),
                    };
                }
                _ => {}
            }
        }
        let sec = secret_b32.ok_or_else(|| "otpauth URI missing secret parameter".to_string())?;
        return Ok(ParsedTotp { secret: decode_base32(&sec)?, digits, period, alg });
    }
    Ok(ParsedTotp { secret: decode_base32(trimmed)?, digits: DEFAULT_DIGITS, period: DEFAULT_PERIOD_SECS, alg: TotpAlg::Sha1 })
}

/// Minimal FIPS 180-4 SHA-1 used exclusively for RFC 4226 / RFC 6238 TOTP-SHA1.
fn sha1_digest(data: &[u8]) -> [u8; SHA1_OUT_BYTES] {
    let mut h0: u32 = 0x67452301;
    let mut h1: u32 = 0xEFCDAB89;
    let mut h2: u32 = 0x98BADCFE;
    let mut h3: u32 = 0x10325476;
    let mut h4: u32 = 0xC3D2E1F0;

    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut msg = Vec::with_capacity(data.len() + 72);
    msg.extend_from_slice(data);
    msg.push(0x80);
    while (msg.len() % SHA1_BLOCK_BYTES) != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_be_bytes());

    for chunk in msg.as_chunks::<SHA1_BLOCK_BYTES>().0 {
        let mut w = [0u32; 80];
        for (i, word) in w.iter_mut().take(16).enumerate() {
            let off = i * 4;
            *word = u32::from_be_bytes([chunk[off], chunk[off + 1], chunk[off + 2], chunk[off + 3]]);
        }
        for i in 16..80 {
            w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
        }
        let (mut a, mut b, mut c, mut d, mut e) = (h0, h1, h2, h3, h4);
        for (i, &wi) in w.iter().enumerate() {
            let (f, k) = match i {
                0..=19 => ((b & c) | ((!b) & d), 0x5A827999),
                20..=39 => (b ^ c ^ d, 0x6ED9EBA1),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8F1BBCDC),
                _ => (b ^ c ^ d, 0xCA62C1D6),
            };
            let temp = a.rotate_left(5).wrapping_add(f).wrapping_add(e).wrapping_add(k).wrapping_add(wi);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = temp;
        }
        h0 = h0.wrapping_add(a);
        h1 = h1.wrapping_add(b);
        h2 = h2.wrapping_add(c);
        h3 = h3.wrapping_add(d);
        h4 = h4.wrapping_add(e);
    }

    let mut out = [0u8; SHA1_OUT_BYTES];
    out[0..4].copy_from_slice(&h0.to_be_bytes());
    out[4..8].copy_from_slice(&h1.to_be_bytes());
    out[8..12].copy_from_slice(&h2.to_be_bytes());
    out[12..16].copy_from_slice(&h3.to_be_bytes());
    out[16..20].copy_from_slice(&h4.to_be_bytes());
    out
}

fn hmac_sha1(key: &[u8], msg: &[u8]) -> [u8; SHA1_OUT_BYTES] {
    let mut k_block = [0u8; SHA1_BLOCK_BYTES];
    if key.len() > SHA1_BLOCK_BYTES {
        let hashed = sha1_digest(key);
        k_block[..SHA1_OUT_BYTES].copy_from_slice(&hashed);
    } else {
        k_block[..key.len()].copy_from_slice(key);
    }
    let mut ipad = [0x36u8; SHA1_BLOCK_BYTES];
    let mut opad = [0x5cu8; SHA1_BLOCK_BYTES];
    for i in 0..SHA1_BLOCK_BYTES {
        ipad[i] ^= k_block[i];
        opad[i] ^= k_block[i];
    }
    let mut inner = Vec::with_capacity(SHA1_BLOCK_BYTES + msg.len());
    inner.extend_from_slice(&ipad);
    inner.extend_from_slice(msg);
    let inner_hash = sha1_digest(&inner);

    let mut outer = Vec::with_capacity(SHA1_BLOCK_BYTES + SHA1_OUT_BYTES);
    outer.extend_from_slice(&opad);
    outer.extend_from_slice(&inner_hash);
    sha1_digest(&outer)
}

/// Validate a TOTP secret / `otpauth://` URI before storing it in the vault.
pub(crate) fn validate_totp_secret(raw: &str) -> Result<(), String> {
    parse_totp_spec(raw).map(|_| ())
}

/// Compute an RFC 6238 TOTP code at `unix_secs`.
pub(crate) fn generate_totp_at(raw_secret: &str, unix_secs: u64) -> Result<String, String> {
    let spec = parse_totp_spec(raw_secret)?;
    let counter = (unix_secs / spec.period).to_be_bytes();
    let mac_bytes: Vec<u8> = match spec.alg {
        TotpAlg::Sha1 => hmac_sha1(&spec.secret, &counter).to_vec(),
        TotpAlg::Sha256 => {
            let mut mac = Hmac::<Sha256>::new_from_slice(&spec.secret).map_err(|e| e.to_string())?;
            mac.update(&counter);
            mac.finalize().into_bytes().to_vec()
        }
        TotpAlg::Sha512 => {
            let mut mac = Hmac::<Sha512>::new_from_slice(&spec.secret).map_err(|e| e.to_string())?;
            mac.update(&counter);
            mac.finalize().into_bytes().to_vec()
        }
    };
    let offset = (mac_bytes[mac_bytes.len() - 1] & 0x0f) as usize;
    let binary =
        ((u32::from(mac_bytes[offset]) & 0x7f) << 24) | (u32::from(mac_bytes[offset + 1]) << 16) | (u32::from(mac_bytes[offset + 2]) << 8) | u32::from(mac_bytes[offset + 3]);
    let modulus = 10u32.pow(spec.digits);
    let code = binary % modulus;
    Ok(format!("{code:0width$}", width = spec.digits as usize))
}

/// Compute the current RFC 6238 TOTP code at `SystemTime::now()`.
pub(crate) fn generate_totp_now(raw_secret: &str) -> Result<String, String> {
    let secs = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    generate_totp_at(raw_secret, secs)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rfc6238_test_vectors_match_sha1_sha256_and_otpauth_uri() {
        // RFC 6238 Appendix B secret: ASCII "12345678901234567890" -> Base32 GEZDGNBVGY3TQOJQGEZDGNBVGY3TQOJQ
        let b32_sha1 = "GEZDGNBVGY3TQOJQGEZDGNBVGY3TQOJQ";
        let uri_8 = format!("otpauth://totp/Magnus:alice?secret={b32_sha1}&digits=8&period=30&algorithm=SHA1");
        assert_eq!(generate_totp_at(&uri_8, 59).unwrap(), "94287082");
        assert_eq!(generate_totp_at(&uri_8, 1_111_111_109).unwrap(), "07081804");
        assert_eq!(generate_totp_at(b32_sha1, 59).unwrap(), "287082");

        // RFC 6238 SHA-256 32-byte key: "12345678901234567890123456789012"
        let b32_sha256 = "GEZDGNBVGY3TQOJQGEZDGNBVGY3TQOJQGEZDGNBVGY3TQOJQGEZA====";
        let uri_256 = format!("otpauth://totp/Magnus:alice?secret={b32_sha256}&digits=8&period=30&algorithm=SHA256");
        assert_eq!(generate_totp_at(&uri_256, 59).unwrap(), "46119246");
    }
}

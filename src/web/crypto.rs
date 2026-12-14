//! End-to-end application-layer cryptography for Muxloom Web over plain HTTP.
//!
//! Mobile browsers disable WebCrypto (`crypto.subtle`) on non-HTTPS origins such
//! as bare global IPv6 addresses (`http://[240e:...]:8765`). Muxloom Web
//! therefore encrypts every API call and WebSocket frame at the application
//! layer using RFC 8439 ChaCha20-Poly1305, HKDF-SHA256, and PBKDF2-HMAC-SHA256,
//! paired with a matching pure-JS implementation in `assets/crypto.js`.

use std::{
    collections::{HashMap, VecDeque},
    fs,
    net::IpAddr,
    path::Path,
    sync::Mutex,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, anyhow, bail};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// Default PBKDF2-HMAC-SHA256 iterations for password-derived master keys.
/// 100k iterations takes ~15ms in Rust and ~40ms in pure JS on a phone.
pub const PBKDF2_ITERATIONS: u32 = 100_000;

/// Maximum accepted clock skew for handshake timestamps (10 minutes).
const MAX_HANDSHAKE_SKEW_MS: u64 = 10 * 60 * 1_000;
/// Replay-cache retention window for handshake client nonces.
const NONCE_RETENTION: Duration = Duration::from_secs(12 * 60);
/// Idle session lifetime.
const SESSION_TTL: Duration = Duration::from_secs(24 * 60 * 60);
/// Maximum concurrent active web sessions.
const MAX_SESSIONS: usize = 64;
/// Per-IP failed authentication limit within [`AUTH_FAIL_WINDOW`].
const AUTH_FAIL_LIMIT: usize = 12;
const AUTH_FAIL_WINDOW: Duration = Duration::from_secs(5 * 60);

// ---------------------------------------------------------------------------
// ChaCha20-Poly1305 (RFC 8439)
// ---------------------------------------------------------------------------

#[inline]
fn quarter_round(state: &mut [u32; 16], a: usize, b: usize, c: usize, d: usize) {
    state[a] = state[a].wrapping_add(state[b]);
    state[d] ^= state[a];
    state[d] = state[d].rotate_left(16);

    state[c] = state[c].wrapping_add(state[d]);
    state[b] ^= state[c];
    state[b] = state[b].rotate_left(12);

    state[a] = state[a].wrapping_add(state[b]);
    state[d] ^= state[a];
    state[d] = state[d].rotate_left(8);

    state[c] = state[c].wrapping_add(state[d]);
    state[b] ^= state[c];
    state[b] = state[b].rotate_left(7);
}

#[inline]
fn read_le32(slice: &[u8]) -> u32 {
    u32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]])
}

pub fn chacha20_block(key: &[u8; 32], counter: u32, nonce: &[u8; 12]) -> [u8; 64] {
    let initial = [
        0x6170_7865,
        0x3320_646e,
        0x7962_2d32,
        0x6b20_6574,
        read_le32(&key[0..4]),
        read_le32(&key[4..8]),
        read_le32(&key[8..12]),
        read_le32(&key[12..16]),
        read_le32(&key[16..20]),
        read_le32(&key[20..24]),
        read_le32(&key[24..28]),
        read_le32(&key[28..32]),
        counter,
        read_le32(&nonce[0..4]),
        read_le32(&nonce[4..8]),
        read_le32(&nonce[8..12]),
    ];
    let mut state = initial;
    for _ in 0..10 {
        // Column rounds
        quarter_round(&mut state, 0, 4, 8, 12);
        quarter_round(&mut state, 1, 5, 9, 13);
        quarter_round(&mut state, 2, 6, 10, 14);
        quarter_round(&mut state, 3, 7, 11, 15);
        // Diagonal rounds
        quarter_round(&mut state, 0, 5, 10, 15);
        quarter_round(&mut state, 1, 6, 11, 12);
        quarter_round(&mut state, 2, 7, 8, 13);
        quarter_round(&mut state, 3, 4, 9, 14);
    }
    let mut out = [0u8; 64];
    for i in 0..16 {
        let word = state[i].wrapping_add(initial[i]).to_le_bytes();
        out[i * 4..i * 4 + 4].copy_from_slice(&word);
    }
    out
}

pub fn chacha20_xor(key: &[u8; 32], counter: u32, nonce: &[u8; 12], data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(data.len());
    let mut block_counter = counter;
    for chunk in data.chunks(64) {
        let keystream = chacha20_block(key, block_counter, nonce);
        for (byte, ks) in chunk.iter().zip(keystream.iter()) {
            out.push(byte ^ ks);
        }
        block_counter = block_counter.wrapping_add(1);
    }
    out
}

struct Poly1305 {
    r: [u32; 5],
    s: [u32; 4],
    h: [u32; 5],
    buf: [u8; 16],
    buf_len: usize,
}

impl Poly1305 {
    fn new(key: &[u8; 32]) -> Self {
        let r0 = read_le32(&key[0..4]) & 0x03ff_ffff;
        let r1 = (read_le32(&key[3..7]) >> 2) & 0x03ff_ff03;
        let r2 = (read_le32(&key[6..10]) >> 4) & 0x03ff_c0ff;
        let r3 = (read_le32(&key[9..13]) >> 6) & 0x03f0_3fff;
        let r4 = (read_le32(&key[12..16]) >> 8) & 0x000f_ffff;
        Self {
            r: [r0, r1, r2, r3, r4],
            s: [
                read_le32(&key[16..20]),
                read_le32(&key[20..24]),
                read_le32(&key[24..28]),
                read_le32(&key[28..32]),
            ],
            h: [0; 5],
            buf: [0; 16],
            buf_len: 0,
        }
    }

    fn process_block(&mut self, block: &[u8; 16], full: bool) {
        let hibit: u32 = if full { 1 << 24 } else { 0 };
        let r0 = u64::from(self.r[0]);
        let r1 = u64::from(self.r[1]);
        let r2 = u64::from(self.r[2]);
        let r3 = u64::from(self.r[3]);
        let r4 = u64::from(self.r[4]);
        let s1 = r1 * 5;
        let s2 = r2 * 5;
        let s3 = r3 * 5;
        let s4 = r4 * 5;

        let h0 = u64::from(self.h[0]) + u64::from(read_le32(&block[0..4]) & 0x03ff_ffff);
        let h1 = u64::from(self.h[1]) + u64::from((read_le32(&block[3..7]) >> 2) & 0x03ff_ffff);
        let h2 = u64::from(self.h[2]) + u64::from((read_le32(&block[6..10]) >> 4) & 0x03ff_ffff);
        let h3 = u64::from(self.h[3]) + u64::from((read_le32(&block[9..13]) >> 6) & 0x03ff_ffff);
        let h4 = u64::from(self.h[4]) + u64::from((read_le32(&block[12..16]) >> 8) | hibit);

        let d0 = h0 * r0 + h1 * s4 + h2 * s3 + h3 * s2 + h4 * s1;
        let mut d1 = h0 * r1 + h1 * r0 + h2 * s4 + h3 * s3 + h4 * s2;
        let mut d2 = h0 * r2 + h1 * r1 + h2 * r0 + h3 * s4 + h4 * s3;
        let mut d3 = h0 * r3 + h1 * r2 + h2 * r1 + h3 * r0 + h4 * s4;
        let mut d4 = h0 * r4 + h1 * r3 + h2 * r2 + h3 * r1 + h4 * r0;

        let mut c = d0 >> 26;
        let mut h0 = (d0 as u32) & 0x03ff_ffff;
        d1 += c;
        c = d1 >> 26;
        let mut h1 = (d1 as u32) & 0x03ff_ffff;
        d2 += c;
        c = d2 >> 26;
        let h2 = (d2 as u32) & 0x03ff_ffff;
        d3 += c;
        c = d3 >> 26;
        let h3 = (d3 as u32) & 0x03ff_ffff;
        d4 += c;
        c = d4 >> 26;
        let h4 = (d4 as u32) & 0x03ff_ffff;
        h0 += (c as u32) * 5;
        let c2 = h0 >> 26;
        h0 &= 0x03ff_ffff;
        h1 += c2;

        self.h = [h0, h1, h2, h3, h4];
    }

    fn update(&mut self, mut data: &[u8]) {
        if self.buf_len > 0 {
            let need = 16 - self.buf_len;
            let take = need.min(data.len());
            self.buf[self.buf_len..self.buf_len + take].copy_from_slice(&data[..take]);
            self.buf_len += take;
            data = &data[take..];
            if self.buf_len == 16 {
                let block = self.buf;
                self.buf_len = 0;
                self.process_block(&block, true);
            }
        }
        while data.len() >= 16 {
            let mut block = [0u8; 16];
            block.copy_from_slice(&data[..16]);
            self.process_block(&block, true);
            data = &data[16..];
        }
        if !data.is_empty() {
            self.buf[..data.len()].copy_from_slice(data);
            self.buf_len = data.len();
        }
    }

    fn update_pad16(&mut self, len: usize) {
        let rem = len % 16;
        if rem != 0 {
            let zeros = [0u8; 16];
            self.update(&zeros[..16 - rem]);
        }
    }

    fn finish(mut self) -> [u8; 16] {
        if self.buf_len > 0 {
            let mut block = [0u8; 16];
            block[..self.buf_len].copy_from_slice(&self.buf[..self.buf_len]);
            block[self.buf_len] = 1;
            self.process_block(&block, false);
        }

        let mut h0 = self.h[0];
        let mut h1 = self.h[1];
        let mut h2 = self.h[2];
        let mut h3 = self.h[3];
        let mut h4 = self.h[4];

        let mut c = h1 >> 26;
        h1 &= 0x03ff_ffff;
        h2 += c;
        c = h2 >> 26;
        h2 &= 0x03ff_ffff;
        h3 += c;
        c = h3 >> 26;
        h3 &= 0x03ff_ffff;
        h4 += c;
        c = h4 >> 26;
        h4 &= 0x03ff_ffff;
        h0 += c * 5;
        c = h0 >> 26;
        h0 &= 0x03ff_ffff;
        h1 += c;

        // Compute h + 5 - 2^130
        let mut g0 = h0.wrapping_add(5);
        c = g0 >> 26;
        g0 &= 0x03ff_ffff;
        let mut g1 = h1.wrapping_add(c);
        c = g1 >> 26;
        g1 &= 0x03ff_ffff;
        let mut g2 = h2.wrapping_add(c);
        c = g2 >> 26;
        g2 &= 0x03ff_ffff;
        let mut g3 = h3.wrapping_add(c);
        c = g3 >> 26;
        g3 &= 0x03ff_ffff;
        let g4 = h4.wrapping_add(c).wrapping_sub(1 << 26);

        let mut mask = (g4 >> 31).wrapping_sub(1);
        g0 &= mask;
        g1 &= mask;
        g2 &= mask;
        g3 &= mask;
        let g4 = g4 & mask;
        mask = !mask;
        h0 = (h0 & mask) | g0;
        h1 = (h1 & mask) | g1;
        h2 = (h2 & mask) | g2;
        h3 = (h3 & mask) | g3;
        h4 = (h4 & mask) | g4;

        // Combine 26-bit limbs into four 32-bit words
        let w0 = h0 | (h1 << 26);
        let w1 = (h1 >> 6) | (h2 << 20);
        let w2 = (h2 >> 12) | (h3 << 14);
        let w3 = (h3 >> 18) | (h4 << 8);

        let mut f = u64::from(w0) + u64::from(self.s[0]);
        let o0 = f as u32;
        f = u64::from(w1) + u64::from(self.s[1]) + (f >> 32);
        let o1 = f as u32;
        f = u64::from(w2) + u64::from(self.s[2]) + (f >> 32);
        let o2 = f as u32;
        f = u64::from(w3) + u64::from(self.s[3]) + (f >> 32);
        let o3 = f as u32;

        let mut tag = [0u8; 16];
        tag[0..4].copy_from_slice(&o0.to_le_bytes());
        tag[4..8].copy_from_slice(&o1.to_le_bytes());
        tag[8..12].copy_from_slice(&o2.to_le_bytes());
        tag[12..16].copy_from_slice(&o3.to_le_bytes());
        tag
    }
}

pub fn poly1305_mac(key: &[u8; 32], data: &[u8]) -> [u8; 16] {
    let mut mac = Poly1305::new(key);
    mac.update(data);
    mac.finish()
}

fn aead_poly1305_tag(otk: &[u8; 32], aad: &[u8], ciphertext: &[u8]) -> [u8; 16] {
    let mut mac = Poly1305::new(otk);
    mac.update(aad);
    mac.update_pad16(aad.len());
    mac.update(ciphertext);
    mac.update_pad16(ciphertext.len());
    mac.update(&(aad.len() as u64).to_le_bytes());
    mac.update(&(ciphertext.len() as u64).to_le_bytes());
    mac.finish()
}

#[inline]
fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

/// Seal `plaintext` with RFC 8439 ChaCha20-Poly1305, returning `ciphertext || tag(16)`.
pub fn aead_seal(key: &[u8; 32], nonce: &[u8; 12], aad: &[u8], plaintext: &[u8]) -> Vec<u8> {
    let block0 = chacha20_block(key, 0, nonce);
    let mut otk = [0u8; 32];
    otk.copy_from_slice(&block0[..32]);
    let mut out = chacha20_xor(key, 1, nonce, plaintext);
    let tag = aead_poly1305_tag(&otk, aad, &out);
    out.extend_from_slice(&tag);
    out
}

/// Verify tag and decrypt `ciphertext || tag(16)` with RFC 8439 ChaCha20-Poly1305.
pub fn aead_open(
    key: &[u8; 32],
    nonce: &[u8; 12],
    aad: &[u8],
    ciphertext_and_tag: &[u8],
) -> Result<Vec<u8>> {
    if ciphertext_and_tag.len() < 16 {
        bail!("ciphertext truncated");
    }
    let split = ciphertext_and_tag.len() - 16;
    let ciphertext = &ciphertext_and_tag[..split];
    let tag = &ciphertext_and_tag[split..];
    let block0 = chacha20_block(key, 0, nonce);
    let mut otk = [0u8; 32];
    otk.copy_from_slice(&block0[..32]);
    let expected = aead_poly1305_tag(&otk, aad, ciphertext);
    if !ct_eq(tag, &expected) {
        bail!("authentication tag mismatch");
    }
    Ok(chacha20_xor(key, 1, nonce, ciphertext))
}

// ---------------------------------------------------------------------------
// HMAC-SHA256, HKDF-SHA256 (RFC 5869), PBKDF2-HMAC-SHA256 (RFC 6070)
// ---------------------------------------------------------------------------

pub fn hmac_sha256(key: &[u8], message: &[u8]) -> [u8; 32] {
    let mut block_key = [0u8; 64];
    if key.len() > 64 {
        let digest = Sha256::digest(key);
        block_key[..32].copy_from_slice(&digest);
    } else {
        block_key[..key.len()].copy_from_slice(key);
    }
    let mut ipad = [0x36u8; 64];
    let mut opad = [0x5cu8; 64];
    for i in 0..64 {
        ipad[i] ^= block_key[i];
        opad[i] ^= block_key[i];
    }
    let mut inner = Sha256::new();
    inner.update(ipad);
    inner.update(message);
    let inner_hash = inner.finalize();

    let mut outer = Sha256::new();
    outer.update(opad);
    outer.update(inner_hash);
    let out = outer.finalize();
    let mut result = [0u8; 32];
    result.copy_from_slice(&out);
    result
}

pub fn hkdf_extract(salt: &[u8], ikm: &[u8]) -> [u8; 32] {
    let zero = [0u8; 32];
    let salt = if salt.is_empty() { &zero[..] } else { salt };
    hmac_sha256(salt, ikm)
}

pub fn hkdf_expand_32(prk: &[u8; 32], info: &[u8]) -> [u8; 32] {
    let mut input = Vec::with_capacity(info.len() + 1);
    input.extend_from_slice(info);
    input.push(1);
    hmac_sha256(prk, &input)
}

pub fn pbkdf2_hmac_sha256_32(password: &[u8], salt: &[u8], iterations: u32) -> [u8; 32] {
    let mut salt_block = Vec::with_capacity(salt.len() + 4);
    salt_block.extend_from_slice(salt);
    salt_block.extend_from_slice(&1u32.to_be_bytes());
    let mut u = hmac_sha256(password, &salt_block);
    let mut out = u;
    for _ in 1..iterations.max(1) {
        u = hmac_sha256(password, &u);
        for (dst, src) in out.iter_mut().zip(u.iter()) {
            *dst ^= *src;
        }
    }
    out
}

pub fn random_bytes<const N: usize>() -> Result<[u8; N]> {
    let mut bytes = [0u8; N];
    getrandom::getrandom(&mut bytes).map_err(|err| anyhow!("OS RNG failed: {err}"))?;
    Ok(bytes)
}

// ---------------------------------------------------------------------------
// Base64URL (RFC 4648 Section 5, unpadded) & Standard Base64
// ---------------------------------------------------------------------------

const B64URL: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
const B64STD: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

pub fn b64url_encode(input: &[u8]) -> String {
    b64_encode_alphabet(input, B64URL, false)
}

pub fn b64std_encode(input: &[u8]) -> String {
    b64_encode_alphabet(input, B64STD, true)
}

fn b64_encode_alphabet(input: &[u8], alphabet: &[u8; 64], pad: bool) -> String {
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = u32::from(chunk[0]);
        let b1 = chunk.get(1).copied().map(u32::from).unwrap_or(0);
        let b2 = chunk.get(2).copied().map(u32::from).unwrap_or(0);
        let triple = (b0 << 16) | (b1 << 8) | b2;
        out.push(alphabet[((triple >> 18) & 0x3f) as usize] as char);
        out.push(alphabet[((triple >> 12) & 0x3f) as usize] as char);
        if chunk.len() > 1 {
            out.push(alphabet[((triple >> 6) & 0x3f) as usize] as char);
        } else if pad {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(alphabet[(triple & 0x3f) as usize] as char);
        } else if pad {
            out.push('=');
        }
    }
    out
}

pub fn b64url_decode(input: &str) -> Result<Vec<u8>> {
    let trimmed = input.trim().trim_end_matches('=');
    let mut vals = Vec::with_capacity(trimmed.len());
    for byte in trimmed.bytes() {
        let val = match byte {
            b'A'..=b'Z' => byte - b'A',
            b'a'..=b'z' => byte - b'a' + 26,
            b'0'..=b'9' => byte - b'0' + 52,
            b'-' | b'+' => 62,
            b'_' | b'/' => 63,
            _ => bail!("invalid base64 character"),
        };
        vals.push(val);
    }
    if vals.len() % 4 == 1 {
        bail!("invalid base64 length");
    }
    let mut out = Vec::with_capacity((vals.len() * 3) / 4);
    for chunk in vals.chunks(4) {
        let v0 = u32::from(chunk[0]);
        let v1 = u32::from(chunk[1]);
        out.push(((v0 << 2) | (v1 >> 4)) as u8);
        if chunk.len() >= 3 {
            let v2 = u32::from(chunk[2]);
            out.push((((v1 & 0x0f) << 4) | (v2 >> 2)) as u8);
            if chunk.len() == 4 {
                let v3 = u32::from(chunk[3]);
                out.push((((v2 & 0x03) << 6) | v3) as u8);
            }
        }
    }
    Ok(out)
}

// ---------------------------------------------------------------------------
// Key persistence & encrypted session state
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuthMode {
    Key,
    Password,
}

impl AuthMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Key => "key",
            Self::Password => "password",
        }
    }
}

#[derive(Debug, Clone)]
pub struct WebKeyMaterial {
    pub master_key: [u8; 32],
    pub salt: [u8; 16],
    pub auth_mode: AuthMode,
}

#[derive(Debug, Serialize, Deserialize)]
struct StoredKeyFile {
    key: String,
    salt: String,
}

impl WebKeyMaterial {
    /// Load or mint key material for `muxloom web`.
    ///
    /// - If `password` is provided, derives `master_key` via PBKDF2-HMAC-SHA256
    ///   using a persisted random salt so bookmarks/QR keys remain valid across
    ///   restarts while also allowing password entry on new devices.
    /// - Otherwise loads or creates `<state_dir>/web.key` (`0600` on Unix), or
    ///   mints an in-memory key when `ephemeral` is true.
    pub fn load_or_create(
        state_dir: &Path,
        password: Option<&str>,
        rotate: bool,
        ephemeral: bool,
    ) -> Result<Self> {
        let key_path = state_dir.join("web.key");
        let existing = if !rotate && !ephemeral && key_path.exists() {
            fs::read_to_string(&key_path)
                .ok()
                .and_then(|raw| serde_json::from_str::<StoredKeyFile>(&raw).ok())
                .and_then(|stored| {
                    let k = b64url_decode(&stored.key).ok()?;
                    let s = b64url_decode(&stored.salt).ok()?;
                    if k.len() == 32 && s.len() == 16 {
                        let mut key = [0u8; 32];
                        let mut salt = [0u8; 16];
                        key.copy_from_slice(&k);
                        salt.copy_from_slice(&s);
                        Some((key, salt))
                    } else {
                        None
                    }
                })
        } else {
            None
        };

        let (mut key, salt) = match existing {
            Some(pair) => pair,
            None => {
                let fresh_key = random_bytes::<32>()?;
                let fresh_salt = random_bytes::<16>()?;
                if !ephemeral {
                    save_key_file(&key_path, &fresh_key, &fresh_salt)?;
                }
                (fresh_key, fresh_salt)
            }
        };

        let auth_mode = if let Some(pw) = password.filter(|pw| !pw.is_empty()) {
            key = pbkdf2_hmac_sha256_32(pw.as_bytes(), &salt, PBKDF2_ITERATIONS);
            AuthMode::Password
        } else {
            AuthMode::Key
        };

        Ok(Self {
            master_key: key,
            salt,
            auth_mode,
        })
    }

    pub fn key_b64(&self) -> String {
        b64url_encode(&self.master_key)
    }

    pub fn salt_b64(&self) -> String {
        b64url_encode(&self.salt)
    }
}

fn save_key_file(path: &Path, key: &[u8; 32], salt: &[u8; 16]) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("failed to create {}", parent.display()))?;
    }
    let body = serde_json::to_string_pretty(&StoredKeyFile {
        key: b64url_encode(key),
        salt: b64url_encode(salt),
    })?;
    let tmp = path.with_extension("key.tmp");
    fs::write(&tmp, format!("{body}\n"))
        .with_context(|| format!("failed to write {}", tmp.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600));
    }
    fs::rename(&tmp, path).with_context(|| format!("failed to replace {}", path.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o600));
    }
    Ok(())
}

#[derive(Debug, Clone)]
pub struct WebSession {
    pub id: String,
    pub c2s_key: [u8; 32],
    pub s2c_key: [u8; 32],
    pub last_rpc_seq: u64,
    pub last_seen: Instant,
}

#[derive(Debug, Deserialize)]
struct HandshakeReq {
    hello: String,
    ts: u64,
    client_nonce: String,
}

#[derive(Debug, Serialize)]
struct HandshakeRes {
    session_id: String,
    server_nonce: String,
    server_time: u64,
}

#[derive(Debug)]
pub enum HandshakeError {
    RateLimited,
    Unauthorized(String),
    ClockSkew(u64),
}

pub struct SessionManager {
    key: WebKeyMaterial,
    inner: Mutex<SessionStore>,
}

#[derive(Default)]
struct SessionStore {
    sessions: HashMap<String, WebSession>,
    seen_nonces: HashMap<[u8; 16], Instant>,
    auth_failures: HashMap<IpAddr, VecDeque<Instant>>,
}

impl SessionManager {
    pub fn new(key: WebKeyMaterial) -> Self {
        Self {
            key,
            inner: Mutex::new(SessionStore::default()),
        }
    }

    pub fn auth_mode(&self) -> AuthMode {
        self.key.auth_mode
    }

    pub fn salt_b64(&self) -> String {
        self.key.salt_b64()
    }

    pub fn master_key(&self) -> &[u8; 32] {
        &self.key.master_key
    }

    /// Authenticate an encrypted `POST /api/handshake` body (`nonce(12) || ct || tag(16)`).
    /// Returns the encrypted response envelope (`nonce(12) || ct || tag(16)`).
    pub fn handshake(
        &self,
        peer_ip: IpAddr,
        body: &[u8],
    ) -> std::result::Result<Vec<u8>, HandshakeError> {
        let now = Instant::now();
        let mut store = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        prune_failures(&mut store.auth_failures, peer_ip, now);
        if store
            .auth_failures
            .get(&peer_ip)
            .is_some_and(|fails| fails.len() >= AUTH_FAIL_LIMIT)
        {
            return Err(HandshakeError::RateLimited);
        }
        if body.len() < 12 + 16 {
            record_failure(&mut store.auth_failures, peer_ip, now);
            return Err(HandshakeError::Unauthorized("malformed handshake".into()));
        }
        let mut req_nonce = [0u8; 12];
        req_nonce.copy_from_slice(&body[..12]);
        let plaintext = match aead_open(
            &self.key.master_key,
            &req_nonce,
            b"muxloom-handshake-req",
            &body[12..],
        ) {
            Ok(pt) => pt,
            Err(_) => {
                record_failure(&mut store.auth_failures, peer_ip, now);
                return Err(HandshakeError::Unauthorized(
                    "invalid key or password".into(),
                ));
            }
        };
        let req: HandshakeReq = match serde_json::from_slice::<HandshakeReq>(&plaintext) {
            Ok(req) if req.hello == "muxloom-web-v1" => req,
            _ => {
                record_failure(&mut store.auth_failures, peer_ip, now);
                return Err(HandshakeError::Unauthorized(
                    "invalid handshake payload".into(),
                ));
            }
        };
        let now_ms = unix_ms();
        if now_ms.abs_diff(req.ts) > MAX_HANDSHAKE_SKEW_MS {
            return Err(HandshakeError::ClockSkew(now_ms));
        }
        let client_nonce_vec = match b64url_decode(&req.client_nonce) {
            Ok(bytes) if bytes.len() == 16 => bytes,
            _ => {
                return Err(HandshakeError::Unauthorized("invalid client nonce".into()));
            }
        };
        let mut client_nonce = [0u8; 16];
        client_nonce.copy_from_slice(&client_nonce_vec);

        store
            .seen_nonces
            .retain(|_, seen| now.saturating_duration_since(*seen) < NONCE_RETENTION);
        if store.seen_nonces.contains_key(&client_nonce) {
            return Err(HandshakeError::Unauthorized("replayed handshake".into()));
        }
        store.seen_nonces.insert(client_nonce, now);

        // Evict stale sessions and bound capacity.
        store
            .sessions
            .retain(|_, session| now.saturating_duration_since(session.last_seen) < SESSION_TTL);
        while store.sessions.len() >= MAX_SESSIONS {
            if let Some(oldest_id) = store
                .sessions
                .iter()
                .min_by_key(|(_, session)| session.last_seen)
                .map(|(id, _)| id.clone())
            {
                store.sessions.remove(&oldest_id);
            } else {
                break;
            }
        }

        let sid_bytes =
            random_bytes::<16>().map_err(|err| HandshakeError::Unauthorized(err.to_string()))?;
        let session_id = hex_encode(&sid_bytes);
        let server_nonce =
            random_bytes::<16>().map_err(|err| HandshakeError::Unauthorized(err.to_string()))?;

        let mut salt = [0u8; 32];
        salt[..16].copy_from_slice(&client_nonce);
        salt[16..].copy_from_slice(&server_nonce);
        let prk = hkdf_extract(&salt, &self.key.master_key);
        let c2s_key = hkdf_expand_32(&prk, b"muxloom-web-c2s");
        let s2c_key = hkdf_expand_32(&prk, b"muxloom-web-s2c");

        store.sessions.insert(
            session_id.clone(),
            WebSession {
                id: session_id.clone(),
                c2s_key,
                s2c_key,
                last_rpc_seq: 0,
                last_seen: now,
            },
        );
        // Successful auth clears prior failure counter for this IP.
        store.auth_failures.remove(&peer_ip);

        let response = HandshakeRes {
            session_id,
            server_nonce: b64url_encode(&server_nonce),
            server_time: now_ms,
        };
        let payload = serde_json::to_vec(&response)
            .map_err(|err| HandshakeError::Unauthorized(err.to_string()))?;
        let res_nonce =
            random_bytes::<12>().map_err(|err| HandshakeError::Unauthorized(err.to_string()))?;
        let sealed = aead_seal(
            &self.key.master_key,
            &res_nonce,
            b"muxloom-handshake-res",
            &payload,
        );
        let mut envelope = Vec::with_capacity(12 + sealed.len());
        envelope.extend_from_slice(&res_nonce);
        envelope.extend_from_slice(&sealed);
        Ok(envelope)
    }

    /// Decrypt an encrypted RPC envelope (`seq(8 BE) || nonce(12) || ct || tag(16)`).
    /// Returns `(plaintext, seq, s2c_key)` on success.
    pub fn open_rpc(&self, session_id: &str, body: &[u8]) -> Result<(Vec<u8>, u64, [u8; 32])> {
        if body.len() < 8 + 12 + 16 {
            bail!("truncated rpc envelope");
        }
        let seq = u64::from_be_bytes(body[..8].try_into().unwrap());
        let mut nonce = [0u8; 12];
        nonce.copy_from_slice(&body[8..20]);

        let now = Instant::now();
        let mut store = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let Some(session) = store.sessions.get_mut(session_id) else {
            bail!("unknown or expired session");
        };
        if now.saturating_duration_since(session.last_seen) >= SESSION_TTL {
            store.sessions.remove(session_id);
            bail!("session expired");
        }
        if seq == 0 || seq <= session.last_rpc_seq {
            bail!("replayed or out-of-order sequence");
        }
        let aad = rpc_aad("rpc-req", session_id, seq);
        let plaintext = aead_open(&session.c2s_key, &nonce, &aad, &body[20..])?;
        session.last_rpc_seq = seq;
        session.last_seen = now;
        Ok((plaintext, seq, session.s2c_key))
    }

    /// Encrypt an RPC response envelope (`nonce(12) || ct || tag(16)`).
    pub fn seal_rpc_response(
        &self,
        session_id: &str,
        seq: u64,
        s2c_key: &[u8; 32],
        plaintext: &[u8],
    ) -> Result<Vec<u8>> {
        let nonce = random_bytes::<12>()?;
        let aad = rpc_aad("rpc-res", session_id, seq);
        let sealed = aead_seal(s2c_key, &nonce, &aad, plaintext);
        let mut out = Vec::with_capacity(12 + sealed.len());
        out.extend_from_slice(&nonce);
        out.extend_from_slice(&sealed);
        Ok(out)
    }

    /// Derive independent per-WebSocket directional keys from a live session and
    /// a client-provided 16-byte `ws_nonce`.
    pub fn derive_ws_keys(
        &self,
        session_id: &str,
        ws_nonce_b64: &str,
    ) -> Result<([u8; 32], [u8; 32])> {
        let ws_nonce = b64url_decode(ws_nonce_b64)?;
        if ws_nonce.len() != 16 {
            bail!("ws nonce must be 16 bytes");
        }
        let now = Instant::now();
        let mut store = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let Some(session) = store.sessions.get_mut(session_id) else {
            bail!("unknown or expired session");
        };
        if now.saturating_duration_since(session.last_seen) >= SESSION_TTL {
            store.sessions.remove(session_id);
            bail!("session expired");
        }
        session.last_seen = now;
        let mut c2s_info = Vec::with_capacity(7 + 16);
        c2s_info.extend_from_slice(b"ws-c2s:");
        c2s_info.extend_from_slice(&ws_nonce);
        let mut s2c_info = Vec::with_capacity(7 + 16);
        s2c_info.extend_from_slice(b"ws-s2c:");
        s2c_info.extend_from_slice(&ws_nonce);
        Ok((
            hkdf_expand_32(&session.c2s_key, &c2s_info),
            hkdf_expand_32(&session.s2c_key, &s2c_info),
        ))
    }

    pub fn invalidate_session(&self, session_id: &str) {
        let mut store = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        store.sessions.remove(session_id);
    }
}

pub fn rpc_aad(prefix: &str, session_id: &str, seq: u64) -> Vec<u8> {
    let mut aad = Vec::with_capacity(prefix.len() + 1 + session_id.len() + 8);
    aad.extend_from_slice(prefix.as_bytes());
    aad.push(b':');
    aad.extend_from_slice(session_id.as_bytes());
    aad.extend_from_slice(&seq.to_be_bytes());
    aad
}

fn prune_failures(map: &mut HashMap<IpAddr, VecDeque<Instant>>, ip: IpAddr, now: Instant) {
    if let Some(queue) = map.get_mut(&ip) {
        while queue
            .front()
            .is_some_and(|t| now.saturating_duration_since(*t) >= AUTH_FAIL_WINDOW)
        {
            queue.pop_front();
        }
        if queue.is_empty() {
            map.remove(&ip);
        }
    }
}

fn record_failure(map: &mut HashMap<IpAddr, VecDeque<Instant>>, ip: IpAddr, now: Instant) {
    map.entry(ip).or_default().push_back(now);
}

pub fn unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex_decode(s: &str) -> Vec<u8> {
        let clean: String = s.chars().filter(|c| !c.is_whitespace()).collect();
        (0..clean.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&clean[i..i + 2], 16).unwrap())
            .collect()
    }

    #[test]
    fn rfc8439_poly1305_test_vector() {
        let key: [u8; 32] =
            hex_decode("85d6be7857556d337f4452fe42d506a80103808afb0db2fd4abff6af4149f51b")
                .try_into()
                .unwrap();
        let msg = b"Cryptographic Forum Research Group";
        let tag = poly1305_mac(&key, msg);
        assert_eq!(hex_encode(&tag), "a8061dc1305136c6c22b8baf0c0127a9");
    }

    #[test]
    fn rfc8439_aead_chacha20_poly1305_test_vector() {
        let key: [u8; 32] =
            hex_decode("808182838485868788898a8b8c8d8e8f909192939495969798999a9b9c9d9e9f")
                .try_into()
                .unwrap();
        let nonce: [u8; 12] = hex_decode("070000004041424344454647").try_into().unwrap();
        let aad = hex_decode("50515253c0c1c2c3c4c5c6c7");
        let plaintext = b"Ladies and Gentlemen of the class of '99: If I could offer you only one tip for the future, sunscreen would be it.";
        let expected_ct = hex_decode(
            "d31a8d34648e60db7b86afbc53ef7ec2a4aded51296e08fea9e2b5a736ee62d6\
             3dbea45e8ca9671282fafb69da92728b1a71de0a9e060b2905d6a5b67ecd3b36\
             92ddbd7f2d778b8c9803aee328091b58fab324e4fad675945585808b4831d7bc\
             3ff4def08e4b7a9de576d26586cec64b6116",
        );
        let expected_tag = hex_decode("1ae10b594f09e26a7e902ecbd0600691");

        let sealed = aead_seal(&key, &nonce, &aad, plaintext);
        assert_eq!(&sealed[..sealed.len() - 16], expected_ct.as_slice());
        assert_eq!(&sealed[sealed.len() - 16..], expected_tag.as_slice());

        let opened = aead_open(&key, &nonce, &aad, &sealed).unwrap();
        assert_eq!(opened, plaintext);

        // Flipping any ciphertext or AAD bit must fail authentication.
        let mut tampered = sealed.clone();
        tampered[0] ^= 1;
        assert!(aead_open(&key, &nonce, &aad, &tampered).is_err());
        assert!(aead_open(&key, &nonce, b"wrong-aad", &sealed).is_err());
    }

    #[test]
    fn rfc5869_hkdf_and_rfc6070_pbkdf2_vectors() {
        // RFC 5869 Test Case 1 (PRK + first 32 bytes of OKM)
        let ikm = [0x0bu8; 22];
        let salt = hex_decode("000102030405060708090a0b0c");
        let info = hex_decode("f0f1f2f3f4f5f6f7f8f9");
        let prk = hkdf_extract(&salt, &ikm);
        assert_eq!(
            hex_encode(&prk),
            "077709362c2e32df0ddc3f0dc47bba6390b6c73bb50f9c3122ec844ad7c2b3e5"
        );
        let okm32 = hkdf_expand_32(&prk, &info);
        assert_eq!(
            hex_encode(&okm32),
            "3cb25f25faacd57a90434f64d0362f2a2d2d0a90cf1a5a4c5db02d56ecc4c5bf"
        );

        // PBKDF2-HMAC-SHA256 ("password", "salt", 1)
        let dk = pbkdf2_hmac_sha256_32(b"password", b"salt", 1);
        assert_eq!(
            hex_encode(&dk),
            "120fb6cffcf8b32c43e7225256c4f837a86548c92ccc35480805987cb70be17b"
        );
    }

    #[test]
    fn handshake_session_replay_and_rate_limiting() {
        let key = WebKeyMaterial {
            master_key: [0x42u8; 32],
            salt: [0x11u8; 16],
            auth_mode: AuthMode::Key,
        };
        let mgr = SessionManager::new(key.clone());
        let ip: IpAddr = "::1".parse().unwrap();

        let client_nonce = [0x99u8; 16];
        let req_json = serde_json::json!({
            "hello": "muxloom-web-v1",
            "ts": unix_ms(),
            "client_nonce": b64url_encode(&client_nonce),
        });
        let req_nonce = [0x22u8; 12];
        let mut req_env = req_nonce.to_vec();
        req_env.extend_from_slice(&aead_seal(
            &key.master_key,
            &req_nonce,
            b"muxloom-handshake-req",
            &serde_json::to_vec(&req_json).unwrap(),
        ));

        let res_env = mgr.handshake(ip, &req_env).unwrap();
        let res_nonce: [u8; 12] = res_env[..12].try_into().unwrap();
        let res_pt = aead_open(
            &key.master_key,
            &res_nonce,
            b"muxloom-handshake-res",
            &res_env[12..],
        )
        .unwrap();
        let res_val: serde_json::Value = serde_json::from_slice(&res_pt).unwrap();
        let sid = res_val["session_id"].as_str().unwrap();
        let server_nonce = b64url_decode(res_val["server_nonce"].as_str().unwrap()).unwrap();

        // Replaying the exact same handshake fails.
        assert!(matches!(
            mgr.handshake(ip, &req_env),
            Err(HandshakeError::Unauthorized(_))
        ));

        // Derive client-side session keys and exchange an encrypted RPC.
        let mut salt = [0u8; 32];
        salt[..16].copy_from_slice(&client_nonce);
        salt[16..].copy_from_slice(&server_nonce);
        let prk = hkdf_extract(&salt, &key.master_key);
        let c2s = hkdf_expand_32(&prk, b"muxloom-web-c2s");
        let s2c = hkdf_expand_32(&prk, b"muxloom-web-s2c");

        let rpc_nonce = [0x33u8; 12];
        let seq = 1u64;
        let aad = rpc_aad("rpc-req", sid, seq);
        let mut rpc_env = Vec::new();
        rpc_env.extend_from_slice(&seq.to_be_bytes());
        rpc_env.extend_from_slice(&rpc_nonce);
        rpc_env.extend_from_slice(&aead_seal(&c2s, &rpc_nonce, &aad, b"{\"method\":\"ping\"}"));

        let (pt, got_seq, got_s2c) = mgr.open_rpc(sid, &rpc_env).unwrap();
        assert_eq!(pt, b"{\"method\":\"ping\"}");
        assert_eq!(got_seq, 1);
        assert_eq!(got_s2c, s2c);

        // Replaying seq=1 is rejected.
        assert!(mgr.open_rpc(sid, &rpc_env).is_err());

        // Exhausting failed auth attempts triggers rate limit.
        let bad_ip: IpAddr = "2001:db8::99".parse().unwrap();
        for _ in 0..AUTH_FAIL_LIMIT {
            assert!(matches!(
                mgr.handshake(bad_ip, &[0u8; 40]),
                Err(HandshakeError::Unauthorized(_))
            ));
        }
        assert!(matches!(
            mgr.handshake(bad_ip, &[0u8; 40]),
            Err(HandshakeError::RateLimited)
        ));
    }
}

//! BYOND 516 authentication (`0x001a` credential parsing/encoding) and
//! live Hub certificate verification/issuance (`hub.byond.com:6001`).
//!
//! Secret credential material (passwords, password hashes, and raw auth blobs)
//! must never be logged or included in error messages.

use std::collections::HashMap;
use std::fmt;
use std::io::{self, Read, Write};
use std::net::{IpAddr, SocketAddr, TcpStream, ToSocketAddrs};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use md5::{Digest as _, Md5};
use serde::{Deserialize, Serialize};

use crate::byond::{runsub_decrypt, runsub_encrypt};

const BLOB_KEY: &[u8] = b"<|3^\nq\r[";
const DEFAULT_HUB_ADDR: &str = "hub.byond.com:6001";
const DEFAULT_HUB_FALLBACK_ADDR: &str = "hub.byond.com:20002";
const DEFAULT_HUB_POOL_IDLE_TTL: Duration = Duration::from_secs(60);
const DEFAULT_HUB_POOL_MAX_PER_ADDR: usize = 2;
const DEFAULT_HUB_POOL_MAX_ADDRS: usize = 16;
const HUB_PROTOCOL_VERSION: u32 = 516;
const HUB_CLIENT_BUILD: u16 = 1694;

const HUB_MSG_VERSION: u16 = 0x007b;
const HUB_MSG_HELLO: u16 = 0x0042;
const HUB_MSG_ACK: u16 = 0x00db;
const HUB_MSG_CERT_REQUEST: u16 = 0x001c;
const HUB_MSG_CERT_VERIFY: u16 = 0x0048;
const HUB_MSG_RESULT: u16 = 0x0043;
const HUB_MSG_SID_CHALLENGE: u16 = 0x0058;
const HUB_MSG_LOGIN: u16 = 0x0088;
const HUB_MSG_HUB_INFO: u16 = 0x0093;

/// Official BYOND passport ID for `"BYOND.Members"`.
pub const BYOND_MEMBERS_PASSPORT_ID: &str = "14c888926d7a8549";
/// Official BYOND passport name for BYOND Members.
pub const BYOND_MEMBERS_PASSPORT_NAME: &str = "BYOND.Members";

/// Identity and hardware fingerprint claimed in a `C>S 0x001a` packet.
/// The native session records Hub approval separately after the certificate exchange.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParsedAuth {
    pub key: String,
    pub ckey: String,
    pub key_id: u32,
    pub hwid_hex: String,
    pub computer_id: String,
    pub is_guest: bool,
}

impl ParsedAuth {
    /// Fallback anonymous Guest identity for legacy loopback-only test fixtures
    /// that do not construct a stock BYOND 516 `0x001a` record.
    pub fn anonymous_guest() -> Self {
        Self {
            key: String::new(),
            ckey: String::new(),
            key_id: 0,
            hwid_hex: String::new(),
            computer_id: String::new(),
            is_guest: true,
        }
    }
}

/// Verified client metadata returned by the BYOND Hub in a `H>C 0x0043`
/// certificate approval payload (`<cert_hex>[;gender=...&pp=...&medals=...]`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct HubApprovedInfo {
    /// Session re-keying certificate hex string (empty if the Hub returned none).
    pub cert_key: String,
    /// Passport IDs / names granted to the client by the BYOND Hub.
    pub passports: Vec<String>,
    /// True when the client holds the `"BYOND.Members"` passport (`14c888926d7a8549`).
    pub is_byond_member: bool,
    /// Optional Hub-reported gender string (e.g. `"neuter"`, `"male"`, `"female"`).
    pub gender: Option<String>,
    /// Optional raw Hub `medals=...` value.
    pub medals: Option<String>,
}

impl HubApprovedInfo {
    /// Construct an approval carrying only a session re-keying certificate string.
    pub fn with_cert(cert_key: impl Into<String>) -> Self {
        Self {
            cert_key: cert_key.into(),
            ..Self::default()
        }
    }

    /// Check whether this client holds the given passport ID or name (matching
    /// DM's `client.CheckPassport(id)`).
    pub fn has_passport(&self, id: &str) -> bool {
        let needle = id.trim();
        if needle.is_empty() {
            return false;
        }
        if self.is_byond_member
            && (needle.eq_ignore_ascii_case(BYOND_MEMBERS_PASSPORT_ID)
                || needle.eq_ignore_ascii_case(BYOND_MEMBERS_PASSPORT_NAME))
        {
            return true;
        }
        self.passports
            .iter()
            .any(|p| p.eq_ignore_ascii_case(needle))
    }
}

/// Parse a `H>C 0x0043` approval payload (`<cert_hex>[;meta...]`) into [`HubApprovedInfo`].
pub fn parse_hub_approval(msg: &str) -> HubApprovedInfo {
    let (cert_part, meta_part) = match msg.split_once(';') {
        Some((cert, rest)) => (cert.trim(), Some(rest)),
        None => (msg.trim(), None),
    };
    let mut info = HubApprovedInfo {
        cert_key: cert_part.to_owned(),
        ..HubApprovedInfo::default()
    };
    let Some(meta) = meta_part else {
        return info;
    };

    let push_passport = |passports: &mut Vec<String>, token: &str| {
        let clean = token.trim();
        if clean.is_empty() || clean == "0" {
            return;
        }
        if !passports.iter().any(|p| p.eq_ignore_ascii_case(clean)) {
            passports.push(clean.to_owned());
        }
    };

    for part in meta.split(['&', ';']) {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        let Some((raw_k, raw_v)) = part.split_once('=') else {
            continue;
        };
        let key = raw_k.trim().to_ascii_lowercase();
        let val = dmrun_core::encoding::url_decode(raw_v.trim());
        let val_trimmed = val.trim();
        match key.as_str() {
            "gender" if !val_trimmed.is_empty() => {
                info.gender = Some(val_trimmed.to_owned());
            }
            "medals" if !val_trimmed.is_empty() => {
                info.medals = Some(val_trimmed.to_owned());
            }
            "pp" | "passport" | "passports" => {
                if val_trimmed.is_empty() || val_trimmed == "0" {
                    continue;
                }
                for raw_tok in val_trimmed.split(|c: char| {
                    matches!(c, ',' | '|' | ';' | '\n' | '\r' | '\t' | ' ')
                }) {
                    let tok = raw_tok.trim();
                    if tok.is_empty() || tok == "0" {
                        continue;
                    }
                    // Handle optional `id:flag` or `id=flag` forms as well as bare IDs.
                    let base = tok
                        .split_once(':')
                        .or_else(|| tok.split_once('='))
                        .map_or(tok, |(id, _)| id.trim());
                    push_passport(&mut info.passports, base);
                    // Handle concatenated 16-hex-char BYOND passport IDs if present.
                    if base.len() > 16
                        && base.len() % 16 == 0
                        && base.bytes().all(|b| b.is_ascii_hexdigit())
                    {
                        for chunk in base.as_bytes().chunks_exact(16) {
                            if let Ok(hex_id) = std::str::from_utf8(chunk) {
                                push_passport(&mut info.passports, hex_id);
                            }
                        }
                    }
                }
            }
            "member" | "is_member" | "byond_member" => {
                if val_trimmed == "1" || val_trimmed.eq_ignore_ascii_case("true") {
                    info.is_byond_member = true;
                }
            }
            _ => {}
        }
    }

    if info.passports.iter().any(|p| {
        p.eq_ignore_ascii_case(BYOND_MEMBERS_PASSPORT_ID)
            || p.eq_ignore_ascii_case(BYOND_MEMBERS_PASSPORT_NAME)
    }) {
        info.is_byond_member = true;
    }
    info
}

/// Result of a live BYOND Hub certificate check (`0x0048` -> `0x0043`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HubVerifyResult {
    /// Approved by BYOND Hub, carrying the session re-keying certificate hex string
    /// and any Hub-supplied passport/member/gender/medal metadata.
    Approved(HubApprovedInfo),
    HubBanned(String),
    Rejected(String),
}

/// Compute BYOND 516's post-certificate (`0x0036`) RUNSUB re-keying offset
/// from the Hub-supplied certificate hex string (`<len_u8_hex><payload_hex>`).
///
/// Matches stock `libbyond.so`: reads 1-byte hex block count `n`, validates
/// `cert.len() >= 2 + n * 8`, then extracts 8 hex nibbles indexed by
/// `(((key >> shift) & 0xff) * (n * 8)) / 256` for `shift in 0, 4, ..., 28`.
pub fn cert_key_offset(cert: &str, key: u32) -> u32 {
    let bytes = cert.as_bytes();
    if bytes.len() <= 2 {
        return key;
    }
    let trimmed = cert.trim_start();
    let prefix: String = trimmed
        .chars()
        .take(2)
        .take_while(|c| c.is_ascii_hexdigit())
        .collect();
    let Ok(blocks) = u32::from_str_radix(&prefix, 16) else {
        return key;
    };
    let span = blocks << 3;
    if (span as usize) + 2 > bytes.len() {
        return key;
    }
    let scale = span as f32;
    let mut acc = 0u32;
    for i in 0..8u32 {
        let shift = i * 4;
        let byte = (key >> shift) & 0xff;
        let idx = ((byte as f32) * scale * 0.00390625f32) as usize;
        let nib = bytes
            .get(2 + idx)
            .and_then(|&b| (b as char).to_digit(16))
            .unwrap_or(0);
        acc |= nib << shift;
    }
    acc
}

/// Derive the new RUNSUB session key immediately after `S>C 0x0036` (`CERT_REPLY`).
///
/// When the Hub returns a non-empty certificate string, both stock DreamDaemon 516
/// and DreamSeeker 516 advance the session key via
/// `old_key.wrapping_add(cert_key_offset(cert, old_key))` (substituting
/// `0x72eb_a290` if the sum wraps to zero).
pub fn rekey_after_cert(old_key: u32, cert: &str) -> u32 {
    if cert.is_empty() {
        return old_key;
    }
    let next = old_key.wrapping_add(cert_key_offset(cert, old_key));
    if next == 0 {
        0x72eb_a290
    } else {
        next
    }
}

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

/// BYOND's non-standard MSB-first CRC32 (init `0xffffffff`, poly `0x000000af`,
/// no final XOR), used for `client.computer_id` and Guest auth tail checks.
pub fn byond_crc32(data: &[u8]) -> u32 {
    let mut crc = 0xffff_ffffu32;
    for &b in data {
        crc ^= u32::from(b) << 24;
        for _ in 0..8 {
            if crc & 0x8000_0000 != 0 {
                crc = (crc << 1) ^ 0x0000_00af;
            } else {
                crc <<= 1;
            }
        }
    }
    crc
}

fn blob_pass_encrypt(buf: &mut [u8], key: &[u8]) {
    if key.is_empty() {
        return;
    }
    let mut sum = 0u8;
    let mut k = 0usize;
    for i in (0..buf.len()).rev() {
        sum = sum.wrapping_add(buf[i]);
        buf[i] = sum.wrapping_add(key[k]);
        k += 1;
        if k == key.len() {
            k = 0;
        }
    }
}

fn blob_pass_decrypt(buf: &mut [u8], key: &[u8]) {
    if key.is_empty() {
        return;
    }
    let mut sum = 0u8;
    let mut k = 0usize;
    for i in (0..buf.len()).rev() {
        let b = buf[i].wrapping_sub(sum).wrapping_sub(key[k]);
        buf[i] = b;
        sum = sum.wrapping_add(b);
        k += 1;
        if k == key.len() {
            k = 0;
        }
    }
}

/// Encrypt an inner `0x001a` key record with `world.key` (when non-empty) and
/// BYOND's static primary key.
pub fn blob_encrypt(buf: &mut [u8], world_key: &str) {
    if !world_key.is_empty() {
        blob_pass_encrypt(buf, world_key.as_bytes());
    }
    blob_pass_encrypt(buf, BLOB_KEY);
}

/// Decrypt an inner `0x001a` key record using BYOND's static primary key and
/// `world.key` (when non-empty).
pub fn blob_decrypt(buf: &mut [u8], world_key: &str) {
    blob_pass_decrypt(buf, BLOB_KEY);
    if !world_key.is_empty() {
        blob_pass_decrypt(buf, world_key.as_bytes());
    }
}

fn hex_lower(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

/// Decode a stock BYOND 516 `C>S 0x001a` authentication packet body.
pub fn parse_auth_packet(body: &[u8], world_key: &str) -> io::Result<ParsedAuth> {
    if !(16..=4096).contains(&body.len()) {
        return Err(invalid("invalid auth packet length"));
    }
    let origin_end = body
        .iter()
        .position(|&b| b == 0)
        .ok_or_else(|| invalid("missing auth origin terminator"))?;
    if origin_end + 1 >= body.len() || body[origin_end + 1] != 0 {
        return Err(invalid("missing auth blob separator"));
    }
    let blob_start = origin_end + 2;

    let tag = body[body.len() - 6];
    let tail_len = match tag {
        0 => 6usize,
        1..=5 => 12usize,
        t => usize::from(t) + 6,
    };
    if body.len() < blob_start + tail_len + 8 {
        return Err(invalid("truncated auth blob or tail"));
    }
    let blob_end = body.len() - tail_len;

    let mut blob = body[blob_start..blob_end].to_vec();
    blob_decrypt(&mut blob, world_key);
    let key_len = usize::from(blob[0]);
    if key_len < 2 || blob.len() != key_len + 7 || blob[key_len] != 0 {
        return Err(invalid("invalid decrypted auth record length"));
    }

    let xor_csum = blob[..blob.len() - 2].iter().fold(0u8, |a, &b| a ^ b);
    let sum_csum = blob[..blob.len() - 1]
        .iter()
        .fold(0u8, |a, &b| a.wrapping_add(b));
    if xor_csum != blob[blob.len() - 2] || sum_csum != blob[blob.len() - 1] {
        return Err(invalid("auth record checksum mismatch"));
    }

    let raw_slice = &blob[1..key_len];
    if raw_slice.contains(&0) {
        return Err(invalid("interior NUL in auth key"));
    }
    let raw_str = std::str::from_utf8(raw_slice).map_err(|_| invalid("non-UTF8 auth key"))?;
    let raw_key = raw_str.split('|').next().unwrap_or("");
    if raw_key.is_empty() {
        return Err(invalid("empty auth key"));
    }

    let tail = &body[blob_end..];
    if tail[0] != 0 {
        return Err(invalid("invalid auth tail marker"));
    }
    let key_id = u32::from_le_bytes(tail[1..5].try_into().unwrap());
    let (hwid_hex, computer_id) = if tail_len > 21 {
        let hex = hex_lower(&tail[6..22]);
        let cid = byond_crc32(hex.as_bytes()).to_string();
        (hex, cid)
    } else {
        (String::new(), String::new())
    };

    let is_guest = raw_key.eq_ignore_ascii_case("Guest")
        || raw_key
            .strip_prefix("Guest-")
            .is_some_and(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()));
    if is_guest {
        if tail_len < 32 || hwid_hex.is_empty() {
            return Err(invalid("guest auth missing hardware proof"));
        }
        let guest_crc = u32::from_le_bytes(tail[22..26].try_into().unwrap());
        let expected_crc = byond_crc32(format!("Guest{hwid_hex}").as_bytes());
        if guest_crc != expected_crc {
            return Err(invalid("guest hardware checksum mismatch"));
        }
        let key = format!("Guest-{computer_id}");
        let ckey = dmrun_core::keys::ckey(&key);
        Ok(ParsedAuth {
            key,
            ckey,
            key_id,
            hwid_hex,
            computer_id,
            is_guest: true,
        })
    } else {
        let key = raw_key.to_owned();
        let ckey = dmrun_core::keys::ckey(&key);
        if ckey.is_empty() {
            return Err(invalid("named auth produced empty ckey"));
        }
        Ok(ParsedAuth {
            key,
            ckey,
            key_id,
            hwid_hex,
            computer_id,
            is_guest: false,
        })
    }
}

fn build_auth_blob(key: &str, world_key: &str) -> io::Result<Vec<u8>> {
    let bytes = key.as_bytes();
    if bytes.is_empty() || bytes.len() > 240 || bytes.contains(&0) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid auth key length or NUL",
        ));
    }
    let key_len = (bytes.len() + 1) as u8;
    let mut blob = Vec::with_capacity(usize::from(key_len) + 7);
    blob.push(key_len);
    blob.extend_from_slice(bytes);
    blob.push(0);
    blob.extend_from_slice(&[0u8; 4]);
    let xor_csum = blob.iter().fold(0u8, |a, &b| a ^ b);
    blob.push(xor_csum);
    let sum_csum = blob.iter().fold(0u8, |a, &b| a.wrapping_add(b));
    blob.push(sum_csum);
    blob_encrypt(&mut blob, world_key);
    Ok(blob)
}

/// Encode a 47-byte stock BYOND 516 Guest `0x001a` credential packet.
pub fn encode_guest_auth(hwid: [u8; 16]) -> Vec<u8> {
    let blob = build_auth_blob("Guest", "").expect("static Guest fits in auth blob");
    let hwid_hex = hex_lower(&hwid);
    let guest_crc = byond_crc32(format!("Guest{hwid_hex}").as_bytes());
    let mut out = Vec::with_capacity(47);
    out.extend_from_slice(&[0u8, 0u8]);
    out.extend_from_slice(&blob);
    out.push(0);
    out.extend_from_slice(&0u32.to_le_bytes());
    out.push(0);
    out.extend_from_slice(&hwid);
    out.extend_from_slice(&guest_crc.to_le_bytes());
    out.push(0x1a);
    out.extend_from_slice(&0u32.to_le_bytes());
    out.push(0);
    debug_assert_eq!(out.len(), 47);
    out
}

/// Encode a BYOND 516 named-account `0x001a` credential packet (`tag = 0x16`).
pub fn encode_named_auth(
    key: &str,
    key_id: u32,
    hwid: [u8; 16],
    world_key: &str,
) -> io::Result<Vec<u8>> {
    let blob = build_auth_blob(key, world_key)?;
    let mut out = Vec::with_capacity(2 + blob.len() + 28);
    out.extend_from_slice(&[0u8, 0u8]);
    out.extend_from_slice(&blob);
    out.push(0);
    out.extend_from_slice(&key_id.to_le_bytes());
    out.push(0);
    out.extend_from_slice(&hwid);
    out.push(0x16);
    out.extend_from_slice(&0u32.to_le_bytes());
    out.push(0);
    Ok(out)
}

fn hub_addr() -> String {
    dmrun_core::settings::env_var("DMRUN_BYOND_HUB_ADDR")
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| DEFAULT_HUB_ADDR.to_owned())
}

fn write_hub_frame(stream: &mut impl Write, kind: u16, body: &[u8]) -> io::Result<()> {
    let len = u16::try_from(body.len())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "Hub frame too large"))?;
    let mut out = Vec::with_capacity(4 + body.len());
    out.extend_from_slice(&kind.to_be_bytes());
    out.extend_from_slice(&len.to_be_bytes());
    out.extend_from_slice(body);
    stream.write_all(&out)?;
    stream.flush()
}

fn read_hub_frame(stream: &mut impl Read) -> io::Result<(u16, Vec<u8>)> {
    let mut header = [0u8; 4];
    stream.read_exact(&mut header)?;
    let kind = u16::from_be_bytes([header[0], header[1]]);
    let len = u16::from_be_bytes([header[2], header[3]]) as usize;
    Ok((kind, crate::byond::read_body(stream, len)?))
}

fn push_cstring(out: &mut Vec<u8>, s: &str) {
    out.extend(s.as_bytes().iter().copied().filter(|&b| b != 0));
    out.push(0);
}

fn connect_hub(addr: &str, timeout: Duration) -> io::Result<(TcpStream, u32)> {
    let addrs: Vec<SocketAddr> = addr.to_socket_addrs()?.collect();
    let mut last = None;
    let mut stream = None;
    for candidate in addrs {
        match TcpStream::connect_timeout(&candidate, timeout) {
            Ok(s) => {
                stream = Some(s);
                break;
            }
            Err(e) => last = Some(e),
        }
    }
    let mut stream = stream.ok_or_else(|| {
        last.unwrap_or_else(|| io::Error::new(io::ErrorKind::NotFound, "Hub address did not resolve"))
    })?;
    stream.set_nodelay(true)?;
    stream.set_read_timeout(Some(timeout))?;
    stream.set_write_timeout(Some(timeout))?;

    let unix_secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as u32)
        .unwrap_or(0);
    let mut hello = [0u8; 8];
    hello[0..4].copy_from_slice(&HUB_PROTOCOL_VERSION.to_le_bytes());
    hello[4..8].copy_from_slice(&unix_secs.to_le_bytes());
    write_hub_frame(&mut stream, HUB_MSG_VERSION, &hello)?;

    let (kind, body) = read_hub_frame(&mut stream)?;
    if kind != HUB_MSG_HELLO || body.len() < 20 {
        return Err(invalid("unexpected BYOND Hub hello reply"));
    }
    let hub_key = u32::from_le_bytes(body[12..16].try_into().unwrap());

    let mut ack = [0u8; 9];
    ack[0..2].copy_from_slice(&2u16.to_le_bytes());
    ack[2..4].copy_from_slice(&1u16.to_le_bytes());
    ack[4..6].copy_from_slice(&(HUB_PROTOCOL_VERSION as u16).to_le_bytes());
    ack[6..8].copy_from_slice(&HUB_CLIENT_BUILD.to_le_bytes());
    ack[8] = 0;
    write_hub_frame(&mut stream, HUB_MSG_ACK, &ack)?;

    Ok((stream, hub_key))
}

/// Return a stable 32-char lowercase hex MD5 client SID token matching BYOND 516's
/// `gen_token` format for `0x0088` login and `0x0058` SID challenges.
pub(crate) fn hub_client_sid_token() -> &'static str {
    static TOKEN: OnceLock<String> = OnceLock::new();
    TOKEN.get_or_init(|| {
        let mut seed = String::new();
        for path in ["/etc/machine-id", "/var/lib/dbus/machine-id"] {
            if let Ok(raw) = std::fs::read_to_string(path) {
                let trimmed = raw.trim();
                if !trimmed.is_empty() {
                    seed.push_str(trimmed);
                    break;
                }
            }
        }
        if seed.is_empty() {
            for var in ["COMPUTERNAME", "HOSTNAME", "USER", "USERNAME", "HOME", "USERPROFILE"] {
                if let Ok(val) = dmrun_core::settings::env_var(var) {
                    let trimmed = val.trim();
                    if !trimmed.is_empty() {
                        seed.push_str(var);
                        seed.push('=');
                        seed.push_str(trimmed);
                        seed.push(';');
                    }
                }
            }
        }
        let mut hasher = Md5::new();
        hasher.update(b"dmrun-byond-sid-v1:");
        if seed.is_empty() {
            let now = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            hasher.update(now.to_le_bytes());
            hasher.update(std::process::id().to_le_bytes());
        } else {
            hasher.update(seed.as_bytes());
        }
        hex_lower(&hasher.finalize())
    })
}

/// Handle an unencrypted `H>C 0x0058` (`[seed: cstring][need_reply: u8]`) client
/// SID challenge from `hub.byond.com`, sending RUNSUB-encrypted `C>H 0x0058` and
/// re-sending the pending request frame once if `need_reply != 0`.
pub(crate) fn reply_hub_sid_challenge(
    stream: &mut TcpStream,
    hub_key: u32,
    body: &[u8],
    pending_frame: Option<(u16, &[u8])>,
    resent: &mut bool,
) -> io::Result<()> {
    let need_reply = body
        .iter()
        .position(|&b| b == 0)
        .and_then(|nul| body.get(nul + 1).copied())
        .unwrap_or(0);
    if need_reply != 0 {
        let token = hub_client_sid_token();
        let mut sid_plain = Vec::with_capacity(token.len() + 1);
        push_cstring(&mut sid_plain, token);
        let sid_encrypted = runsub_encrypt(&sid_plain, hub_key);
        write_hub_frame(stream, HUB_MSG_SID_CHALLENGE, &sid_encrypted)?;
        if let Some((resend_kind, resend_encrypted)) = pending_frame {
            if !*resent {
                *resent = true;
                write_hub_frame(stream, resend_kind, resend_encrypted)?;
            }
        }
    }
    Ok(())
}

fn hub_read_result_with_resend(
    stream: &mut TcpStream,
    hub_key: u32,
    pending_frame: Option<(u16, &[u8])>,
    latin1: bool,
) -> io::Result<(u8, String)> {
    let mut sid_resent = false;
    for _ in 0..8 {
        let (kind, body) = read_hub_frame(stream)?;
        if kind == HUB_MSG_ACK {
            continue;
        }
        if kind == HUB_MSG_SID_CHALLENGE {
            reply_hub_sid_challenge(stream, hub_key, &body, pending_frame, &mut sid_resent)?;
            continue;
        }
        if kind != HUB_MSG_RESULT {
            return Err(invalid("unexpected BYOND Hub response frame"));
        }
        let plain = runsub_decrypt(&body, hub_key)?;
        if plain.is_empty() {
            return Err(invalid("empty BYOND Hub result"));
        }
        let status = plain[0];
        let msg_bytes = plain[1..].split(|&b| b == 0).next().unwrap_or(&[]);
        let msg = if latin1 {
            decode_latin1_bytes(msg_bytes)
        } else {
            String::from_utf8_lossy(msg_bytes).into_owned()
        };
        return Ok((status, msg));
    }
    Err(invalid("BYOND Hub sent too many control ACKs"))
}

fn exchange_cert_verify(
    stream: &mut TcpStream,
    hub_key: u32,
    plain: &[u8],
) -> io::Result<HubVerifyResult> {
    let encrypted = runsub_encrypt(plain, hub_key);
    write_hub_frame(stream, HUB_MSG_CERT_VERIFY, &encrypted)?;

    let (status, msg) = hub_read_result_with_resend(
        stream,
        hub_key,
        Some((HUB_MSG_CERT_VERIFY, &encrypted)),
        false,
    )?;
    if status > 0 {
        // Hub 0x0043 approval payload is `<cert_hex>[;meta...]`.
        Ok(HubVerifyResult::Approved(parse_hub_approval(&msg)))
    } else if let Some(reason) = msg.strip_prefix("Banned by hub;") {
        Ok(HubVerifyResult::HubBanned(reason.trim().to_owned()))
    } else {
        Ok(HubVerifyResult::Rejected(msg))
    }
}

fn build_cert_verify_payload(
    key_id: u32,
    cert_id: u32,
    ckey: &str,
    client_ip: &str,
    hwid_hex: &str,
    world_hub: &str,
    world_hub_password: &str,
) -> Vec<u8> {
    let mut plain = Vec::with_capacity(
        16 + ckey.len() + client_ip.len() + hwid_hex.len() + world_hub.len() + world_hub_password.len(),
    );
    plain.extend_from_slice(&key_id.to_le_bytes());
    plain.extend_from_slice(&cert_id.to_le_bytes());
    push_cstring(&mut plain, ckey);
    push_cstring(&mut plain, client_ip);
    push_cstring(&mut plain, hwid_hex);
    push_cstring(&mut plain, world_hub);
    push_cstring(&mut plain, world_hub_password);
    plain.push(0);
    plain
}

fn is_stale_conn_error(err: &io::Error) -> bool {
    matches!(
        err.kind(),
        io::ErrorKind::UnexpectedEof
            | io::ErrorKind::BrokenPipe
            | io::ErrorKind::ConnectionReset
            | io::ErrorKind::ConnectionAborted
            | io::ErrorKind::NotConnected
            | io::ErrorKind::WriteZero
    )
}

fn is_conn_alive(stream: &TcpStream) -> bool {
    if stream.set_nonblocking(true).is_err() {
        return false;
    }
    let mut byte = [0u8; 1];
    let alive = match stream.peek(&mut byte) {
        Ok(0) => false,
        Ok(_) => true,
        Err(e) if e.kind() == io::ErrorKind::WouldBlock => true,
        Err(_) => false,
    };
    if stream.set_nonblocking(false).is_err() {
        return false;
    }
    alive
}

struct PooledHubConn {
    stream: TcpStream,
    hub_key: u32,
    last_used: Instant,
}

#[derive(Default)]
struct AddrPoolState {
    idle: Vec<PooledHubConn>,
    in_flight: usize,
}

#[derive(Default)]
struct AddrSlot {
    state: Mutex<AddrPoolState>,
    ready: Condvar,
}

struct InFlightGuard<'a> {
    slot: &'a AddrSlot,
    max_per_addr: usize,
    returned: Option<PooledHubConn>,
}

impl Drop for InFlightGuard<'_> {
    fn drop(&mut self) {
        let mut state = self.slot.state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(conn) = self.returned.take() {
            if state.idle.len() < self.max_per_addr {
                state.idle.push(conn);
            }
        }
        state.in_flight = state.in_flight.saturating_sub(1);
        self.slot.ready.notify_one();
    }
}

/// Persistent pooled BYOND Hub certificate verifier keyed by target Hub address.
///
/// Reuses authenticated Hub TCP sessions (`0x007b` -> `0x0042` -> `0x00db`)
/// across consecutive `0x0048` (`HUB_MSG_CERT_VERIFY`) exchanges to avoid
/// tripping `hub.byond.com:6001` IP rate limits during login waves.
pub struct HubCertPool {
    idle_ttl: Duration,
    max_per_addr: usize,
    addrs: Mutex<HashMap<String, Arc<AddrSlot>>>,
}

impl HubCertPool {
    pub fn new(idle_ttl: Duration, max_per_addr: usize) -> Self {
        Self {
            idle_ttl,
            max_per_addr: max_per_addr.max(1),
            addrs: Mutex::new(HashMap::new()),
        }
    }

    fn slot_for(&self, addr: &str) -> Arc<AddrSlot> {
        let mut map = self.addrs.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(slot) = map.get(addr) {
            return Arc::clone(slot);
        }
        if map.len() >= DEFAULT_HUB_POOL_MAX_ADDRS {
            let idle_ttl = self.idle_ttl;
            let victim = map
                .iter()
                .filter_map(|(k, slot)| {
                    let mut st = slot.state.lock().unwrap_or_else(|e| e.into_inner());
                    st.idle.retain(|c| c.last_used.elapsed() < idle_ttl);
                    (st.in_flight == 0).then(|| {
                        let newest = st.idle.iter().map(|c| c.last_used).max();
                        (k.clone(), newest)
                    })
                })
                .min_by_key(|(_, newest)| *newest)
                .map(|(k, _)| k);
            if let Some(victim) = victim {
                map.remove(&victim);
            }
        }
        let slot = Arc::new(AddrSlot::default());
        map.insert(addr.to_owned(), Arc::clone(&slot));
        slot
    }

    /// Verify a client's Hub certificate against `addr`, reusing an idle Hub
    /// connection when available and transparently reconnecting once if a
    /// cached connection was closed by the peer. Genuine `0x0043` rejections
    /// and Hub bans are never retried.
    pub fn verify_certificate(
        &self,
        addr: &str,
        key_id: u32,
        cert_id: u32,
        ckey: &str,
        client_ip: &str,
        hwid_hex: &str,
        world_hub: &str,
        world_hub_password: &str,
        timeout: Duration,
    ) -> io::Result<HubVerifyResult> {
        let deadline = Instant::now() + timeout;
        let slot = self.slot_for(addr);
        let cached = {
            let mut state = slot.state.lock().unwrap_or_else(|e| e.into_inner());
            loop {
                state.idle.retain(|c| c.last_used.elapsed() < self.idle_ttl);
                if state.in_flight < self.max_per_addr {
                    state.in_flight += 1;
                    break state.idle.pop();
                }
                let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "timed out waiting for pooled BYOND Hub connection",
                    ));
                };
                let (next_state, wait_res) = slot
                    .ready
                    .wait_timeout(state, remaining)
                    .unwrap_or_else(|e| e.into_inner());
                state = next_state;
                if wait_res.timed_out() && state.in_flight >= self.max_per_addr {
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "timed out waiting for pooled BYOND Hub connection",
                    ));
                }
            }
        };
        let mut guard = InFlightGuard {
            slot: &slot,
            max_per_addr: self.max_per_addr,
            returned: None,
        };

        let plain = build_cert_verify_payload(
            key_id,
            cert_id,
            ckey,
            client_ip,
            hwid_hex,
            world_hub,
            world_hub_password,
        );

        if let Some(mut conn) = cached.filter(|c| is_conn_alive(&c.stream)) {
            let remaining = deadline
                .checked_duration_since(Instant::now())
                .ok_or_else(|| io::Error::new(io::ErrorKind::TimedOut, "BYOND Hub verify timed out"))?;
            let reused_attempt = conn
                .stream
                .set_read_timeout(Some(remaining))
                .and_then(|()| conn.stream.set_write_timeout(Some(remaining)))
                .and_then(|()| exchange_cert_verify(&mut conn.stream, conn.hub_key, &plain));
            match reused_attempt {
                Ok(result) => {
                    conn.last_used = Instant::now();
                    guard.returned = Some(conn);
                    return Ok(result);
                }
                Err(err) if is_stale_conn_error(&err) => {
                    // Transparently drop the stale cached socket and retry once on a fresh session.
                    drop(conn);
                }
                Err(err) => return Err(err),
            }
        }

        let remaining = deadline
            .checked_duration_since(Instant::now())
            .ok_or_else(|| io::Error::new(io::ErrorKind::TimedOut, "BYOND Hub verify timed out"))?;
        let (mut stream, hub_key) = connect_hub(addr, remaining)?;
        let result = exchange_cert_verify(&mut stream, hub_key, &plain)?;
        guard.returned = Some(PooledHubConn {
            stream,
            hub_key,
            last_used: Instant::now(),
        });
        Ok(result)
    }
}

static DEFAULT_HUB_CERT_POOL: OnceLock<HubCertPool> = OnceLock::new();

/// Process-wide BYOND Hub certificate verification pool.
pub fn default_hub_cert_pool() -> &'static HubCertPool {
    DEFAULT_HUB_CERT_POOL.get_or_init(|| {
        HubCertPool::new(DEFAULT_HUB_POOL_IDLE_TTL, DEFAULT_HUB_POOL_MAX_PER_ADDR)
    })
}

/// Verify a client's Hub certificate against the configured BYOND Hub using the
/// process-wide persistent connection pool.
pub fn verify_certificate(
    key_id: u32,
    cert_id: u32,
    ckey: &str,
    client_ip: &str,
    hwid_hex: &str,
    world_hub: &str,
    world_hub_password: &str,
    timeout: Duration,
) -> io::Result<HubVerifyResult> {
    verify_certificate_pooled(
        &hub_addr(),
        key_id,
        cert_id,
        ckey,
        client_ip,
        hwid_hex,
        world_hub,
        world_hub_password,
        timeout,
    )
}

/// Verify a client's Hub certificate against `addr` using the process-wide
/// persistent connection pool.
pub fn verify_certificate_pooled(
    addr: &str,
    key_id: u32,
    cert_id: u32,
    ckey: &str,
    client_ip: &str,
    hwid_hex: &str,
    world_hub: &str,
    world_hub_password: &str,
    timeout: Duration,
) -> io::Result<HubVerifyResult> {
    default_hub_cert_pool().verify_certificate(
        addr,
        key_id,
        cert_id,
        ckey,
        client_ip,
        hwid_hex,
        world_hub,
        world_hub_password,
        timeout,
    )
}

/// Verify a client's Hub certificate against `addr` over a fresh single-use Hub
/// TCP connection. Prefer [`verify_certificate`] or [`verify_certificate_pooled`]
/// in production to reuse Hub sessions.
pub fn verify_certificate_at(
    addr: &str,
    key_id: u32,
    cert_id: u32,
    ckey: &str,
    client_ip: &str,
    hwid_hex: &str,
    world_hub: &str,
    world_hub_password: &str,
    timeout: Duration,
) -> io::Result<HubVerifyResult> {
    let (mut stream, hub_key) = connect_hub(addr, timeout)?;
    let plain = build_cert_verify_payload(
        key_id,
        cert_id,
        ckey,
        client_ip,
        hwid_hex,
        world_hub,
        world_hub_password,
    );
    exchange_cert_verify(&mut stream, hub_key, &plain)
}

/// Request a short-lived certificate from the BYOND Hub for a client session.
pub fn request_certificate(
    key_id: u32,
    password_hash: &str,
    timeout: Duration,
) -> io::Result<u32> {
    request_certificate_at(&hub_addr(), key_id, password_hash, timeout)
}

pub fn request_certificate_at(
    addr: &str,
    key_id: u32,
    password_hash: &str,
    timeout: Duration,
) -> io::Result<u32> {
    let (mut stream, hub_key) = connect_hub(addr, timeout)?;
    let mut plain = Vec::with_capacity(5 + password_hash.len());
    plain.extend_from_slice(&key_id.to_le_bytes());
    push_cstring(&mut plain, password_hash);
    let encrypted = runsub_encrypt(&plain, hub_key);
    write_hub_frame(&mut stream, HUB_MSG_CERT_REQUEST, &encrypted)?;

    let (status, msg) = hub_read_result_with_resend(
        &mut stream,
        hub_key,
        Some((HUB_MSG_CERT_REQUEST, &encrypted)),
        false,
    )?;
    if status == 0 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            if msg.is_empty() {
                "BYOND Hub denied certificate request".to_owned()
            } else {
                msg
            },
        ));
    }
    u32::from_str_radix(msg.trim(), 16).map_err(|_| invalid("invalid Hub certificate id"))
}

// ===========================================================================
// BYOND PwordCrypt Level 2 (Traditional Unix DES crypt + MD5)
// ===========================================================================

const CRYPT_B64: &[u8; 64] = b"./0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz";

fn crypt_b64_decode(b: u8) -> u8 {
    match b {
        b'.' => 0,
        b'/' => 1,
        b'0'..=b'9' => b - b'0' + 2,
        b'A'..=b'Z' => b - b'A' + 12,
        b'a'..=b'z' => b - b'a' + 38,
        _ => 0,
    }
}

const DES_PC1_C: [u8; 28] = [
    57, 49, 41, 33, 25, 17, 9, 1, 58, 50, 42, 34, 26, 18, 10, 2, 59, 51, 43, 35, 27, 19, 11, 3,
    60, 52, 44, 36,
];
const DES_PC1_D: [u8; 28] = [
    63, 55, 47, 39, 31, 23, 15, 7, 62, 54, 46, 38, 30, 22, 14, 6, 61, 53, 45, 37, 29, 21, 13, 5,
    28, 20, 12, 4,
];
const DES_PC2: [u8; 48] = [
    14, 17, 11, 24, 1, 5, 3, 28, 15, 6, 21, 10, 23, 19, 12, 4, 26, 8, 16, 7, 27, 20, 13, 2, 41,
    52, 31, 37, 47, 55, 30, 40, 51, 45, 33, 48, 44, 49, 39, 56, 34, 53, 46, 42, 50, 36, 29, 32,
];
const DES_SHIFTS: [u32; 16] = [1, 1, 2, 2, 2, 2, 2, 2, 1, 2, 2, 2, 2, 2, 2, 1];
const DES_E: [u8; 48] = [
    32, 1, 2, 3, 4, 5, 4, 5, 6, 7, 8, 9, 8, 9, 10, 11, 12, 13, 12, 13, 14, 15, 16, 17, 16, 17, 18,
    19, 20, 21, 20, 21, 22, 23, 24, 25, 24, 25, 26, 27, 28, 29, 28, 29, 30, 31, 32, 1,
];
const DES_P: [u8; 32] = [
    16, 7, 20, 21, 29, 12, 28, 17, 1, 15, 23, 26, 5, 18, 31, 10, 2, 8, 24, 14, 32, 27, 3, 9, 19,
    13, 30, 6, 22, 11, 4, 25,
];
const DES_FP: [u8; 64] = [
    40, 8, 48, 16, 56, 24, 64, 32, 39, 7, 47, 15, 55, 23, 63, 31, 38, 6, 46, 14, 54, 22, 62, 30,
    37, 5, 45, 13, 53, 21, 61, 29, 36, 4, 44, 12, 52, 20, 60, 28, 35, 3, 43, 11, 51, 19, 59, 27,
    34, 2, 42, 10, 50, 18, 58, 26, 33, 1, 41, 9, 49, 17, 57, 25,
];
const DES_SBOX: [[u8; 64]; 8] = [
    [
        14, 4, 13, 1, 2, 15, 11, 8, 3, 10, 6, 12, 5, 9, 0, 7, 0, 15, 7, 4, 14, 2, 13, 1, 10, 6,
        12, 11, 9, 5, 3, 8, 4, 1, 14, 8, 13, 6, 2, 11, 15, 12, 9, 7, 3, 10, 5, 0, 15, 12, 8, 2, 4,
        9, 1, 7, 5, 11, 3, 14, 10, 0, 6, 13,
    ],
    [
        15, 1, 8, 14, 6, 11, 3, 4, 9, 7, 2, 13, 12, 0, 5, 10, 3, 13, 4, 7, 15, 2, 8, 14, 12, 0, 1,
        10, 6, 9, 11, 5, 0, 14, 7, 11, 10, 4, 13, 1, 5, 8, 12, 6, 9, 3, 2, 15, 13, 8, 10, 1, 3, 15,
        4, 2, 11, 6, 7, 12, 0, 5, 14, 9,
    ],
    [
        10, 0, 9, 14, 6, 3, 15, 5, 1, 13, 12, 7, 11, 4, 2, 8, 13, 7, 0, 9, 3, 4, 6, 10, 2, 8, 5,
        14, 12, 11, 15, 1, 13, 6, 4, 9, 8, 15, 3, 0, 11, 1, 2, 12, 5, 10, 14, 7, 1, 10, 13, 0, 6,
        9, 8, 7, 4, 15, 14, 3, 11, 5, 2, 12,
    ],
    [
        7, 13, 14, 3, 0, 6, 9, 10, 1, 2, 8, 5, 11, 12, 4, 15, 13, 8, 11, 5, 6, 15, 0, 3, 4, 7, 2,
        12, 1, 10, 14, 9, 10, 6, 9, 0, 12, 11, 7, 13, 15, 1, 3, 14, 5, 2, 8, 4, 3, 15, 0, 6, 10, 1,
        13, 8, 9, 4, 5, 11, 12, 7, 2, 14,
    ],
    [
        2, 12, 4, 1, 7, 10, 11, 6, 8, 5, 3, 15, 13, 0, 14, 9, 14, 11, 2, 12, 4, 7, 13, 1, 5, 0, 15,
        10, 3, 9, 8, 6, 4, 2, 1, 11, 10, 13, 7, 8, 15, 9, 12, 5, 6, 3, 0, 14, 11, 8, 12, 7, 1, 14,
        2, 13, 6, 15, 0, 9, 10, 4, 5, 3,
    ],
    [
        12, 1, 10, 15, 9, 2, 6, 8, 0, 13, 3, 4, 14, 7, 5, 11, 10, 15, 4, 2, 7, 12, 9, 5, 6, 1, 13,
        14, 0, 11, 3, 8, 9, 14, 15, 5, 2, 8, 12, 3, 7, 0, 4, 10, 1, 13, 11, 6, 4, 3, 2, 12, 9, 5,
        15, 10, 11, 14, 1, 7, 6, 0, 8, 13,
    ],
    [
        4, 11, 2, 14, 15, 0, 8, 13, 3, 12, 9, 7, 5, 10, 6, 1, 13, 0, 11, 7, 4, 9, 1, 10, 14, 3, 5,
        12, 2, 15, 8, 6, 1, 4, 11, 13, 12, 3, 7, 14, 10, 15, 6, 8, 0, 5, 9, 2, 6, 11, 13, 8, 1, 4,
        10, 7, 9, 5, 0, 15, 14, 2, 3, 12,
    ],
    [
        13, 2, 8, 4, 6, 15, 11, 1, 10, 9, 3, 14, 5, 0, 12, 7, 1, 15, 13, 8, 10, 3, 7, 4, 12, 5, 6,
        11, 0, 14, 9, 2, 7, 11, 4, 1, 9, 12, 14, 2, 0, 6, 10, 13, 15, 3, 5, 8, 2, 1, 14, 7, 4, 10,
        8, 13, 15, 12, 9, 0, 3, 5, 6, 11,
    ],
];

fn des_key_schedule(password: &str) -> [u64; 16] {
    let mut key_bytes = [0u8; 8];
    for (dst, &b) in key_bytes.iter_mut().zip(password.as_bytes().iter().take(8)) {
        // Traditional Unix DES crypt uses 7-bit ASCII shifted left by 1 (parity bit = 0).
        *dst = (b & 0x7f) << 1;
    }
    let key64 = u64::from_be_bytes(key_bytes);

    let mut c = 0u32;
    for &pos in &DES_PC1_C {
        c = (c << 1) | (((key64 >> (64 - pos)) & 1) as u32);
    }
    let mut d = 0u32;
    for &pos in &DES_PC1_D {
        d = (d << 1) | (((key64 >> (64 - pos)) & 1) as u32);
    }

    let mut subkeys = [0u64; 16];
    for (round, &shift) in DES_SHIFTS.iter().enumerate() {
        c = ((c << shift) | (c >> (28 - shift))) & 0x0fff_ffff;
        d = ((d << shift) | (d >> (28 - shift))) & 0x0fff_ffff;
        let cd = (u64::from(c) << 28) | u64::from(d);
        let mut k = 0u64;
        for &pos in &DES_PC2 {
            k = (k << 1) | ((cd >> (56 - pos)) & 1);
        }
        subkeys[round] = k;
    }
    subkeys
}

/// Pure-Rust implementation of traditional Unix DES `crypt(3)` (25 rounds of
/// salt-perturbed DES over the zero block, returning a 13-char `./0-9A-Za-z` string).
pub fn des_crypt(password: &str, salt: &str) -> String {
    let salt_bytes = salt.as_bytes();
    let s0_ch = salt_bytes.first().copied().unwrap_or(b'.');
    let s1_ch = salt_bytes.get(1).copied().unwrap_or(b'.');
    let s0 = u16::from(crypt_b64_decode(s0_ch));
    let s1 = u16::from(crypt_b64_decode(s1_ch));
    let salt12 = s0 | (s1 << 6);

    // Precompute the 48-entry salt-perturbed E-expansion bit selector.
    let mut e_table = DES_E;
    for i in 0..12 {
        if (salt12 & (1u16 << i)) != 0 {
            e_table.swap(i, i + 24);
        }
    }

    let subkeys = des_key_schedule(password);
    let mut left = 0u32;
    let mut right = 0u32;

    for _ in 0..25 {
        for &subkey in &subkeys {
            let mut expanded = 0u64;
            for &pos in &e_table {
                expanded = (expanded << 1) | u64::from((right >> (32 - pos)) & 1);
            }
            let x = expanded ^ subkey;
            let mut s_out = 0u32;
            for box_idx in 0..8 {
                let bits = ((x >> (42 - box_idx * 6)) & 0x3f) as usize;
                let row = ((bits & 0x20) >> 4) | (bits & 0x01);
                let col = (bits >> 1) & 0x0f;
                let val = DES_SBOX[box_idx][row * 16 + col];
                s_out = (s_out << 4) | u32::from(val);
            }
            let mut f = 0u32;
            for &pos in &DES_P {
                f = (f << 1) | ((s_out >> (32 - pos)) & 1);
            }
            let next_right = left ^ f;
            left = right;
            right = next_right;
        }
        std::mem::swap(&mut left, &mut right);
    }

    let pre_fp = (u64::from(left) << 32) | u64::from(right);
    let mut block = 0u64;
    for &pos in &DES_FP {
        block = (block << 1) | ((pre_fp >> (64 - pos)) & 1);
    }

    let mut out = String::with_capacity(13);
    out.push(s0_ch as char);
    out.push(s1_ch as char);
    for i in 0..11 {
        let shift = 58i32 - (i as i32) * 6;
        let idx = if shift >= 0 {
            ((block >> shift) & 0x3f) as usize
        } else {
            ((block << (-shift)) & 0x3f) as usize
        };
        out.push(CRYPT_B64[idx] as char);
    }
    out
}

/// Stock BYOND 516.1689 `PwordCrypt` Level 2 password hash:
/// `md5_hex(password + des_crypt(password, "DM"))` (32-char lowercase hex).
pub fn pword_crypt_level2(password: &str) -> String {
    let des = des_crypt(password, "DM");
    let mut hasher = Md5::new();
    hasher.update(password.as_bytes());
    hasher.update(des.as_bytes());
    hex_lower(&hasher.finalize())
}

// ===========================================================================
// BYOND Hub Account Login (0x0088), World Resolution (0x0093), Member Status
// ===========================================================================

fn decode_latin1_bytes(bytes: &[u8]) -> String {
    bytes.iter().map(|&b| b as char).collect()
}

fn is_local_test_host(host: &str) -> bool {
    let clean = host.trim().trim_start_matches('[').trim_end_matches(']');
    if clean.eq_ignore_ascii_case("localhost") || clean.to_ascii_lowercase().ends_with(".local") {
        return true;
    }
    clean
        .parse::<IpAddr>()
        .is_ok_and(|ip| ip.is_loopback() || ip.is_unspecified())
}

/// Authenticated BYOND Hub account session returned by [`login_byond_account`].
#[derive(Clone, PartialEq, Eq)]
pub struct ByondLoginResult {
    pub key: String,
    pub ckey: String,
    pub key_id: Option<u32>,
    /// Account 32-bit Hub session secret (`KeyBlob+0x18`) decrypted from the
    /// `BEGIN KEY` roving key payload; used for authenticated Hub `0x0042` handshakes.
    pub key_secret: Option<u32>,
    /// `PwordCrypt` Level 2 hash returned by BYOND Hub login (`0x0088`).
    pub password_hash: String,
    pub key_data: String,
    pub extra: String,
    pub flags: u32,
    pub is_member: Option<bool>,
}

impl fmt::Debug for ByondLoginResult {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ByondLoginResult")
            .field("key", &self.key)
            .field("ckey", &self.ckey)
            .field("key_id", &self.key_id)
            .field(
                "key_secret",
                if self.key_secret.is_some() {
                    &"<redacted>"
                } else {
                    &"None"
                },
            )
            .field("password_hash", &"<redacted>")
            .field("key_data", &"<redacted>")
            .field("extra", &self.extra)
            .field("flags", &self.flags)
            .field("is_member", &self.is_member)
            .finish()
    }
}

fn read_nul_latin1(data: &[u8], pos: &mut usize) -> String {
    if *pos >= data.len() {
        return String::new();
    }
    let slice = &data[*pos..];
    match slice.iter().position(|&b| b == 0) {
        Some(end) => {
            *pos += end + 1;
            decode_latin1_bytes(&slice[..end])
        }
        None => {
            *pos = data.len();
            decode_latin1_bytes(slice)
        }
    }
}

fn parse_key_id_token(raw: &str) -> Option<u32> {
    let s = raw.trim();
    if s.is_empty() {
        return None;
    }
    if let Some(hex) = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")) {
        return u32::from_str_radix(hex, 16).ok();
    }
    s.parse::<u32>().ok()
}

fn decode_roving_uu_armor(input: &[u8]) -> Option<Vec<u8>> {
    let mut pos = 0usize;
    let mut out = Vec::with_capacity(input.len());
    while pos < input.len() {
        let len_ch = input[pos];
        pos += 1;
        let mut rem = 0x60u8.wrapping_sub(len_ch);
        if rem == 0 || rem == 0x40 {
            return Some(out);
        }
        if rem > 0x40 {
            return None;
        }
        while rem > 0 {
            if pos + 4 > input.len() {
                return None;
            }
            let v0 = input[pos].wrapping_sub(0x20);
            let v1 = input[pos + 1].wrapping_sub(0x20);
            let v2 = input[pos + 2].wrapping_sub(0x20);
            let v3 = input[pos + 3].wrapping_sub(0x20);
            pos += 4;
            let b0 = (v3 << 2) | (v2 >> 4);
            let b1 = (v2 << 4) | (v1 >> 2);
            let b2 = (v1 << 6) | v0;
            let take = rem.min(3);
            let triple = [b0, b1, b2];
            out.extend_from_slice(&triple[..usize::from(take)]);
            rem -= take;
        }
        if pos < input.len() && input[pos] == b'\r' {
            pos += 1;
        }
        if pos >= input.len() || input[pos] != b'\n' {
            return None;
        }
        pos += 1;
    }
    Some(out)
}

fn decrypt_roving_key_payload(
    armored: &str,
    password: &str,
    password_hash: &str,
) -> Option<(Option<u32>, Option<u32>)> {
    let normalized = armored.replace("\r\n", "\n");
    let bytes = normalized.as_bytes();
    if bytes.len() < 2 {
        return None;
    }
    let ver = bytes[0];
    if !(b'A'..=b'F').contains(&ver) {
        return None;
    }
    let skip = (0x7ai32 - i32::from(bytes[1])).max(0) as usize;
    let body_start = 2usize.checked_add(skip)?;
    if body_start >= bytes.len() {
        return None;
    }

    let mut buf = decode_roving_uu_armor(&bytes[body_start..])?;
    if buf.len() < 2 {
        return None;
    }

    let secret = match ver {
        b'F' => password_hash.to_owned(),
        b'E' => des_crypt(password, "DM"),
        _ => password.to_owned(),
    };
    if secret.is_empty() {
        return None;
    }
    let pw_key: Vec<u8> = secret
        .as_bytes()
        .iter()
        .enumerate()
        .map(|(i, &b)| b.wrapping_add(i as u8))
        .collect();
    blob_pass_decrypt(&mut buf, &pw_key);

    let len = buf.len();
    let xor_csum = buf[..len - 2].iter().fold(0u8, |a, &b| a ^ b);
    let sum_csum = buf[..len - 1].iter().fold(0u8, |a, &b| a.wrapping_add(b));
    if xor_csum != buf[len - 2] || sum_csum != buf[len - 1] {
        return None;
    }

    let mut pos = 0usize;
    if buf[pos..].starts_with(b"server: ") {
        let nl = buf[pos..].iter().position(|&b| b == b'\n')?;
        pos += nl + 1;
    }
    if buf[pos..].starts_with(b"friends: ") {
        let nul = buf[pos..].iter().position(|&b| b == 0)?;
        pos += nul + 1;
    }
    if buf[pos..].starts_with(b"ds: ") {
        pos += 4;
        while pos + 2 <= len {
            let idx = u16::from_le_bytes([buf[pos], buf[pos + 1]]) ^ 0x59b3;
            pos += 2;
            if idx == 0 {
                break;
            }
            if pos + 4 > len {
                return None;
            }
            let rec_len =
                (u32::from_le_bytes(buf[pos..pos + 4].try_into().ok()?) ^ 0x34ab_c645) as usize;
            pos += 4;
            if pos.checked_add(rec_len)? > len {
                return None;
            }
            pos += rec_len;
        }
    }
    if buf[pos..].starts_with(b"save: ") || buf[pos..].starts_with(b"nave: ") {
        pos += 6;
        if pos + 2 > len {
            return None;
        }
        let slen = u16::from_be_bytes([buf[pos], buf[pos + 1]]) as usize;
        pos += 2;
        if pos.checked_add(slen)? > len {
            return None;
        }
        pos += slen;
    }

    let rem = &buf[pos..];
    let tail_size = match ver {
        b'A' => return None,
        b'B' => 8usize,
        b'C' => 12usize,
        _ => 13usize,
    };
    if rem.len() < tail_size {
        return None;
    }
    let tail = &rem[rem.len() - tail_size..];
    let raw_key_id = u32::from_le_bytes(tail[2..6].try_into().ok()?);
    let key_id = (raw_key_id != 0 && raw_key_id != u32::MAX).then_some(raw_key_id);
    let key_secret = if ver >= b'C' {
        let raw_secret = u32::from_le_bytes(tail[6..10].try_into().ok()?);
        (raw_secret != 0).then_some(raw_secret)
    } else {
        None
    };
    Some((key_id, key_secret))
}

/// Extract canonical BYOND key name, decrypted `key_id` (`KeyBlob+0x14`), and
/// `key_secret` (`KeyBlob+0x18`) from a `BEGIN KEY <Key>\n...\nEND KEY` roving
/// key payload returned by `H>C 0x0088`.
fn parse_roving_key_login(
    key_data: &str,
    password: &str,
    password_hash: &str,
) -> Option<(Option<String>, Option<u32>, Option<u32>)> {
    let rest = key_data.strip_prefix("BEGIN KEY ")?;
    let nl = rest.find('\n')?;
    let header_key = rest[..nl].trim_end_matches('\r').trim();
    let canonical_key = (!header_key.is_empty()).then(|| header_key.to_owned());
    let body_all = &rest[nl + 1..];
    let body = body_all
        .strip_suffix("END KEY\n")
        .or_else(|| body_all.strip_suffix("END KEY\r\n"))
        .or_else(|| body_all.strip_suffix("END KEY"))
        .unwrap_or(body_all);
    let (key_id, key_secret) = decrypt_roving_key_payload(body, password, password_hash)
        .unwrap_or((None, None));
    Some((canonical_key, key_id, key_secret))
}

fn parse_login_identity(submitted_key: &str, key_data: &str, extra: &str) -> (String, Option<u32>, Option<bool>) {
    let submitted_trim = submitted_key.trim();
    let submitted_ckey = dmrun_core::keys::ckey(submitted_trim);
    let mut canonical_key: Option<String> = None;
    let mut key_id: Option<u32> = None;
    let mut is_member: Option<bool> = None;

    for field in [key_data, extra] {
        let trimmed = field.trim();
        if trimmed.is_empty() {
            continue;
        }
        if trimmed.contains('=') {
            for pair in trimmed.split([';', '&']) {
                if let Some((k, v)) = pair.split_once('=') {
                    let k_lc = k.trim().to_ascii_lowercase();
                    let v = v.trim();
                    match k_lc.as_str() {
                        "key" if !v.is_empty() => canonical_key = Some(v.to_owned()),
                        "key_id" | "keyid" | "id" => {
                            if let Some(id) = parse_key_id_token(v) {
                                key_id = Some(id);
                            }
                        }
                        "is_member" | "member" => {
                            is_member = Some(v == "1" || v.eq_ignore_ascii_case("true"));
                        }
                        _ => {}
                    }
                }
            }
        }
        for part in trimmed.split(';') {
            let p = part.trim();
            if p.is_empty() || p.contains('=') {
                continue;
            }
            if key_id.is_none() {
                if let Some(id) = parse_key_id_token(p) {
                    key_id = Some(id);
                    continue;
                }
            }
            if canonical_key.is_none()
                && !submitted_ckey.is_empty()
                && dmrun_core::keys::ckey(p) == submitted_ckey
            {
                canonical_key = Some(p.to_owned());
            }
        }
    }

    let key = canonical_key.unwrap_or_else(|| submitted_trim.to_owned());
    (key, key_id, is_member)
}

enum HubLoginError {
    Transport(String),
    Rejected(String),
}

fn login_byond_account_inner(
    key: &str,
    password: &str,
    hub_host: &str,
    hub_port: u16,
    timeout: Duration,
) -> Result<ByondLoginResult, HubLoginError> {
    let trimmed_key = key.trim();
    if trimmed_key.is_empty() {
        return Err(HubLoginError::Rejected("BYOND key must not be empty".to_owned()));
    }
    if password.is_empty() {
        return Err(HubLoginError::Rejected("BYOND password must not be empty".to_owned()));
    }
    let addr = if hub_host.contains(':') && !hub_host.starts_with('[') {
        format!("[{hub_host}]:{hub_port}")
    } else {
        format!("{hub_host}:{hub_port}")
    };
    let password_hash = pword_crypt_level2(password);
    let password_des = des_crypt(password, "DM");
    let login_password = format!("{password_hash};{password_des}");

    let (mut stream, hub_key) = connect_hub(&addr, timeout)
        .map_err(|e| HubLoginError::Transport(format!("failed to connect to BYOND Hub ({addr}): {e}")))?;

    let sid_token = hub_client_sid_token();
    let mut plain =
        Vec::with_capacity(trimmed_key.len() + 7 + login_password.len() + sid_token.len() + 12);
    push_cstring(&mut plain, trimmed_key);
    push_cstring(&mut plain, "dantom"); // stock BYOND Hub domain (required by hub.byond.com)
    push_cstring(&mut plain, &login_password); // "<level2_md5>;<level1_des>" matching stock byond.exe
    plain.extend_from_slice(&2u32.to_le_bytes()); // crypt_level = 2
    push_cstring(&mut plain, sid_token); // 32-char hex MD5 client SID token

    let encrypted = runsub_encrypt(&plain, hub_key);
    write_hub_frame(&mut stream, HUB_MSG_LOGIN, &encrypted)
        .map_err(|e| HubLoginError::Transport(format!("failed to send BYOND Hub login: {e}")))?;

    let mut sid_resent = false;
    let mut ack_resent = false;
    for _ in 0..8 {
        let (kind, body) = read_hub_frame(&mut stream)
            .map_err(|e| HubLoginError::Transport(format!("failed to read BYOND Hub login reply: {e}")))?;
        if kind == HUB_MSG_ACK {
            if body.first() == Some(&1) && !ack_resent {
                ack_resent = true;
                let mut ack = [0u8; 9];
                ack[0..2].copy_from_slice(&2u16.to_le_bytes());
                ack[2..4].copy_from_slice(&1u16.to_le_bytes());
                ack[4..6].copy_from_slice(&(HUB_PROTOCOL_VERSION as u16).to_le_bytes());
                ack[6..8].copy_from_slice(&HUB_CLIENT_BUILD.to_le_bytes());
                ack[8] = 0;
                write_hub_frame(&mut stream, HUB_MSG_ACK, &ack).map_err(|e| {
                    HubLoginError::Transport(format!("failed to re-ack BYOND Hub login: {e}"))
                })?;
                write_hub_frame(&mut stream, HUB_MSG_LOGIN, &encrypted).map_err(|e| {
                    HubLoginError::Transport(format!("failed to re-send BYOND Hub login: {e}"))
                })?;
            }
            continue;
        }
        if kind == HUB_MSG_SID_CHALLENGE {
            reply_hub_sid_challenge(
                &mut stream,
                hub_key,
                &body,
                Some((HUB_MSG_LOGIN, &encrypted)),
                &mut sid_resent,
            )
            .map_err(|e| {
                HubLoginError::Transport(format!("failed to reply to BYOND Hub SID challenge: {e}"))
            })?;
            continue;
        }
        if kind == HUB_MSG_RESULT {
            let reply = runsub_decrypt(&body, hub_key)
                .map_err(|e| HubLoginError::Transport(format!("corrupt BYOND Hub reply: {e}")))?;
            let msg = if reply.len() > 1 {
                let mut pos = 1;
                read_nul_latin1(&reply, &mut pos)
            } else {
                String::new()
            };
            let reason = if msg.trim().is_empty() {
                "BYOND Hub rejected account login".to_owned()
            } else {
                msg.trim().to_owned()
            };
            return Err(HubLoginError::Rejected(reason));
        }
        if kind != HUB_MSG_LOGIN {
            return Err(HubLoginError::Transport(format!(
                "unexpected BYOND Hub login response frame ({kind:#06x})"
            )));
        }
        let reply = runsub_decrypt(&body, hub_key)
            .map_err(|e| HubLoginError::Transport(format!("corrupt BYOND Hub login reply: {e}")))?;
        if reply.is_empty() {
            return Err(HubLoginError::Transport("empty BYOND Hub login reply".to_owned()));
        }
        let status = reply[0];
        let mut pos = 1usize;
        let key_data = read_nul_latin1(&reply, &mut pos);
        let extra = read_nul_latin1(&reply, &mut pos);
        let flags = reply
            .get(pos..pos + 4)
            .and_then(|b| <[u8; 4]>::try_from(b).ok())
            .map_or(0, u32::from_le_bytes);

        if status == 0 {
            let reason = if !key_data.trim().is_empty() {
                key_data.trim().to_owned()
            } else if !extra.trim().is_empty() {
                extra.trim().to_owned()
            } else {
                "BYOND Hub authentication failed (invalid key or password)".to_owned()
            };
            return Err(HubLoginError::Rejected(reason));
        }

        let roving = parse_roving_key_login(&key_data, password, &password_hash);
        let (parsed_key, parsed_key_id, mut is_member) =
            parse_login_identity(trimmed_key, &key_data, &extra);
        let canonical_key = roving
            .as_ref()
            .and_then(|(k, _, _)| k.clone())
            .unwrap_or(parsed_key);
        let key_id = roving.as_ref().and_then(|(_, id, _)| *id).or(parsed_key_id);
        let key_secret = roving.and_then(|(_, _, secret)| secret);
        let ckey = dmrun_core::keys::ckey(&canonical_key);
        if is_member.is_none() && !ckey.is_empty() && !is_local_test_host(hub_host) {
            is_member = fetch_byond_member_status(&ckey, timeout.min(Duration::from_secs(5)))
                .ok()
                .map(|m| m.is_member);
        }

        return Ok(ByondLoginResult {
            key: canonical_key,
            ckey,
            key_id,
            key_secret,
            password_hash,
            key_data,
            extra,
            flags,
            is_member,
        });
    }

    Err(HubLoginError::Transport("BYOND Hub sent too many control ACKs".to_owned()))
}

/// Authenticate a BYOND account against a specific Hub TCP endpoint using `0x0088`.
///
/// Passwords and password hashes are never logged or included in error messages.
pub fn login_byond_account(
    key: &str,
    password: &str,
    hub_host: &str,
    hub_port: u16,
    timeout: Duration,
) -> Result<ByondLoginResult, String> {
    login_byond_account_inner(key, password, hub_host, hub_port, timeout).map_err(|e| match e {
        HubLoginError::Transport(m) | HubLoginError::Rejected(m) => m,
    })
}

fn split_host_port(addr: &str) -> Option<(&str, u16)> {
    let trimmed = addr.trim();
    if let Some(rest) = trimmed.strip_prefix('[') {
        let (host, port_part) = rest.split_once("]:")?;
        return Some((host, port_part.parse().ok()?));
    }
    let (host, port_part) = trimmed.rsplit_once(':')?;
    Some((host, port_part.parse().ok()?))
}

/// Authenticate a BYOND account against the default BYOND Hub (`hub.byond.com:6001`,
/// falling back to `hub.byond.com:20002` on transport failure, or `DMRUN_BYOND_HUB_ADDR` if set).
pub fn login_byond_account_default(
    key: &str,
    password: &str,
    timeout: Duration,
) -> Result<ByondLoginResult, String> {
    if let Ok(custom) = dmrun_core::settings::env_var("DMRUN_BYOND_HUB_ADDR") {
        if let Some((host, port)) = split_host_port(&custom) {
            return login_byond_account(key, password, host, port, timeout);
        }
    }
    match login_byond_account_inner(key, password, "hub.byond.com", 6001, timeout) {
        Ok(res) => Ok(res),
        Err(HubLoginError::Rejected(msg)) => Err(msg),
        Err(HubLoginError::Transport(first_err)) => {
            login_byond_account_fallback("hub.byond.com", 20002, key, password, timeout, first_err)
        }
    }
}

fn login_byond_account_fallback(
    hub_host: &str,
    hub_port: u16,
    key: &str,
    password: &str,
    timeout: Duration,
    first_err: String,
) -> Result<ByondLoginResult, String> {
    login_byond_account(key, password, hub_host, hub_port, timeout)
        .map_err(|second_err| format!("{first_err}; fallback failed: {second_err}"))
}

/// Concrete server address and metadata resolved from `BYOND.world.<id>` via Hub `0x0093`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResolvedByondWorld {
    pub world_ref: String,
    pub host: String,
    pub port: u16,
    pub title: Option<String>,
    pub status: Option<String>,
    pub players: Option<u32>,
    pub online: bool,
}

/// Normalize `"BYOND.world.<id>"` or `"byond://BYOND.world.<id>"` into `"BYOND.world.<id>"`.
pub fn normalize_byond_world_ref(input: &str) -> Option<String> {
    let mut s = input.trim();
    if s.len() >= 8 && s[..8].eq_ignore_ascii_case("byond://") {
        s = &s[8..];
    }
    s = s.trim_end_matches('/');
    if s.len() > 12 && s[..12].eq_ignore_ascii_case("byond.world.") {
        let digits = &s[12..];
        if !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()) {
            return Some(format!("BYOND.world.{digits}"));
        }
    }
    None
}

/// Case-insensitive check for whether `host` is a `BYOND.world.<digits>` reference
/// (with or without a `byond://` prefix).
pub fn is_byond_world_ref(host: &str) -> bool {
    normalize_byond_world_ref(host).is_some()
}

fn parse_host_and_port_str(raw: &str) -> Option<(String, u16)> {
    let mut s = raw.trim();
    if s.len() >= 8 && s[..8].eq_ignore_ascii_case("byond://") {
        s = &s[8..];
    }
    s = s.split(['/', '?', '#']).next().unwrap_or("").trim();
    if s.is_empty() || is_byond_world_ref(s) {
        return None;
    }
    let (host, port) = split_host_port(s)?;
    if host.is_empty() || port == 0 || is_byond_world_ref(host) {
        return None;
    }
    Some((host.to_owned(), port))
}

fn url_decode_hub_value(raw: &str) -> String {
    let b = raw.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0usize;
    while i < b.len() {
        match b[i] {
            b'%' if i + 2 < b.len() => {
                if let Some(v) = raw
                    .get(i + 1..i + 3)
                    .filter(|hex| hex.bytes().all(|c| c.is_ascii_hexdigit()))
                    .and_then(|hex| u8::from_str_radix(hex, 16).ok())
                {
                    out.push(v);
                    i += 3;
                    continue;
                }
                out.push(b'%');
            }
            b'+' => out.push(b' '),
            c => out.push(c),
        }
        i += 1;
    }
    String::from_utf8(out).unwrap_or_else(|e| decode_latin1_bytes(e.as_bytes()))
}

/// Parse the response returned in `H>C 0x0043` for a `0x0093` BYOND Hub world query
/// (semicolon-delimited URL-encoded `key=value` pairs such as
/// `hubpath=BYOND.world.<id>;expires=1;login=byond%3a%2f%2f1.2.3.4%3a7777;...`,
/// as well as legacy newline-delimited `key: value` lines).
pub fn parse_world_info_response(world_ref: &str, kv_text: &str) -> Result<ResolvedByondWorld, String> {
    let mut url_hp: Option<(String, u16)> = None;
    let mut host_hp: Option<(String, u16)> = None;
    let mut bare_host: Option<String> = None;
    let mut bare_port: Option<u16> = None;
    let mut title: Option<String> = None;
    let mut status: Option<String> = None;
    let mut players: Option<u32> = None;
    let mut online_flag: Option<bool> = None;

    let mut apply_pair = |raw_k: &str, raw_v: &str, url_encoded: bool| {
        let key = raw_k.trim().to_ascii_lowercase();
        let decoded = if url_encoded {
            url_decode_hub_value(raw_v.trim())
        } else {
            raw_v.trim().to_owned()
        };
        let val = decoded.trim();
        if val.is_empty() {
            return;
        }
        match key.as_str() {
            "login" | "url" => {
                let normalized = crate::byond_directory::normalize_byond_url(val, "");
                if let Some(hp) = parse_host_and_port_str(&normalized) {
                    url_hp = Some(hp);
                }
            }
            "host" | "address" => {
                if let Some(hp) = parse_host_and_port_str(val) {
                    host_hp = Some(hp);
                } else if !is_byond_world_ref(val) {
                    bare_host = Some(val.trim_start_matches('[').trim_end_matches(']').to_owned());
                }
            }
            "port" => {
                bare_port = val.parse::<u16>().ok().filter(|&p| p > 0);
            }
            "world online" | "online" => {
                online_flag = Some(
                    val == "1"
                        || val.eq_ignore_ascii_case("true")
                        || val.eq_ignore_ascii_case("yes"),
                );
            }
            "title" | "name" => title = Some(val.to_owned()),
            "status" => status = Some(val.to_owned()),
            "players" => {
                players = val
                    .split_whitespace()
                    .next()
                    .and_then(|tok| tok.parse::<u32>().ok());
            }
            _ => {}
        }
    };

    for raw_line in kv_text.lines() {
        let line = raw_line.trim_end_matches('\r').trim();
        if line.is_empty() {
            continue;
        }
        if let Some((k, v)) = line.split_once(':') {
            // Distinguish `key: value` lines from `k=v;login=byond://...` records.
            if !k.contains('=') && !k.contains(';') {
                apply_pair(k, v, false);
                continue;
            }
        }
        for part in line.split(';') {
            if let Some((k, v)) = part.split_once('=') {
                apply_pair(k, v, true);
            }
        }
    }

    let endpoint = url_hp
        .or(host_hp)
        .or_else(|| Some((bare_host?, bare_port?)));
    let online = online_flag.unwrap_or(endpoint.is_some());
    let Some((host, port)) = endpoint else {
        return Err(if !online {
            format!("BYOND world {world_ref} is offline")
        } else {
            format!("BYOND Hub did not return a reachable host:port for {world_ref}")
        });
    };
    Ok(ResolvedByondWorld {
        world_ref: world_ref.to_owned(),
        host,
        port,
        title,
        status,
        players,
        online,
    })
}

enum HubResolveError {
    Transport(String),
    Rejected(String),
}

fn resolve_byond_world_at_inner(
    hub_addr: &str,
    world_ref: &str,
    timeout: Duration,
) -> Result<ResolvedByondWorld, HubResolveError> {
    let canonical_ref = normalize_byond_world_ref(world_ref)
        .ok_or_else(|| HubResolveError::Rejected(format!("invalid BYOND world reference: {world_ref}")))?;
    let (mut stream, hub_key) = connect_hub(hub_addr, timeout)
        .map_err(|e| HubResolveError::Transport(format!("failed to connect to BYOND Hub ({hub_addr}): {e}")))?;

    let mut plain = Vec::with_capacity(canonical_ref.len() + 1);
    push_cstring(&mut plain, &canonical_ref);
    let encrypted = runsub_encrypt(&plain, hub_key);
    write_hub_frame(&mut stream, HUB_MSG_HUB_INFO, &encrypted)
        .map_err(|e| HubResolveError::Transport(format!("failed to send BYOND Hub world query: {e}")))?;

    let (status, kv_text) = hub_read_result_with_resend(
        &mut stream,
        hub_key,
        Some((HUB_MSG_HUB_INFO, &encrypted)),
        true,
    )
    .map_err(|e| HubResolveError::Transport(format!("failed to read BYOND Hub world reply: {e}")))?;
    if status == 0 {
        let reason = kv_text.trim();
        return Err(HubResolveError::Rejected(if reason.is_empty() {
            format!("BYOND world {canonical_ref} is offline or not listed on the Hub")
        } else {
            reason.to_owned()
        }));
    }
    parse_world_info_response(&canonical_ref, &kv_text).map_err(HubResolveError::Rejected)
}

/// Resolve `"BYOND.world.<id>"` (or `"byond://BYOND.world.<id>"`) against a specific Hub address.
pub fn resolve_byond_world_at(
    hub_addr: &str,
    world_ref: &str,
    timeout: Duration,
) -> Result<ResolvedByondWorld, String> {
    resolve_byond_world_at_inner(hub_addr, world_ref, timeout).map_err(|e| match e {
        HubResolveError::Transport(m) | HubResolveError::Rejected(m) => m,
    })
}

/// Resolve `"BYOND.world.<id>"` (or `"byond://BYOND.world.<id>"`) via the BYOND Hub
/// (`hub.byond.com:6001`, falling back to `hub.byond.com:20002` on transport failure,
/// or `DMRUN_BYOND_HUB_ADDR` if set).
pub fn resolve_byond_world(
    world_ref: &str,
    timeout: Duration,
) -> Result<ResolvedByondWorld, String> {
    if let Ok(custom) = dmrun_core::settings::env_var("DMRUN_BYOND_HUB_ADDR") {
        if !custom.trim().is_empty() {
            return resolve_byond_world_at(custom.trim(), world_ref, timeout);
        }
    }
    match resolve_byond_world_at_inner(DEFAULT_HUB_ADDR, world_ref, timeout) {
        Ok(world) => Ok(world),
        Err(HubResolveError::Rejected(msg)) => Err(msg),
        Err(HubResolveError::Transport(first_err)) => {
            resolve_byond_world_at(DEFAULT_HUB_FALLBACK_ADDR, world_ref, timeout)
                .map_err(|second_err| format!("{first_err}; fallback failed: {second_err}"))
        }
    }
}

/// Member status metadata parsed from `https://www.byond.com/members/<ckey>?format=text`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ByondMemberInfo {
    pub key: String,
    pub ckey: String,
    pub is_member: bool,
    pub joined: Option<String>,
}

fn unquote_member_value(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.len() >= 2 && trimmed.starts_with('"') && trimmed.ends_with('"') {
        let inner = &trimmed[1..trimmed.len() - 1];
        let mut out = String::with_capacity(inner.len());
        let mut chars = inner.chars();
        while let Some(c) = chars.next() {
            if c == '\\' {
                match chars.next() {
                    Some('"') => out.push('"'),
                    Some('\\') => out.push('\\'),
                    Some(other) => out.push(other),
                    None => out.push('\\'),
                }
            } else {
                out.push(c);
            }
        }
        out
    } else {
        trimmed.to_owned()
    }
}

/// Parse ISO-8859-1 bytes from `https://www.byond.com/members/<ckey>?format=text`.
///
/// `is_member` is `true` iff the `general` section contains `is_member = 1`.
pub fn parse_member_text(latin1_bytes: &[u8]) -> ByondMemberInfo {
    let decoded = decode_latin1_bytes(latin1_bytes);
    let mut info = ByondMemberInfo::default();
    let mut in_general = true;

    for raw_line in decoded.lines() {
        let line = raw_line.trim_end_matches('\r');
        if line.trim().is_empty() {
            continue;
        }
        let indented = line.starts_with('\t') || line.starts_with(' ');
        if !indented && !line.contains('=') {
            in_general = line.trim().eq_ignore_ascii_case("general");
            continue;
        }
        if !in_general {
            continue;
        }
        let Some((k, v)) = line.trim().split_once('=') else {
            continue;
        };
        let key = k.trim().to_ascii_lowercase();
        let val = unquote_member_value(v);
        match key.as_str() {
            "key" => info.key = val,
            "ckey" => info.ckey = val,
            "is_member" => info.is_member = val.trim() == "1",
            "joined" if !val.trim().is_empty() => info.joined = Some(val),
            _ => {}
        }
    }

    if info.ckey.is_empty() && !info.key.is_empty() {
        info.ckey = dmrun_core::keys::ckey(&info.key);
    }
    info
}

/// Fetch and parse BYOND member status from an explicit URL (useful for testing).
pub fn fetch_byond_member_status_url(url: &str, timeout: Duration) -> Result<ByondMemberInfo, String> {
    const MAX_MEMBER_BYTES: usize = 256 * 1024;
    let agent = ureq::AgentBuilder::new()
        .timeout_connect(timeout)
        .timeout_read(timeout)
        .timeout(timeout)
        .build();
    let resp = agent
        .get(url)
        .set("User-Agent", "DMRun/1.0")
        .call()
        .map_err(|e| format!("BYOND member lookup failed: {e}"))?;
    let mut bytes = Vec::new();
    resp.into_reader()
        .take((MAX_MEMBER_BYTES + 1) as u64)
        .read_to_end(&mut bytes)
        .map_err(|e| format!("failed reading BYOND member response: {e}"))?;
    if bytes.len() > MAX_MEMBER_BYTES {
        return Err("BYOND member response exceeded size limit".to_owned());
    }
    Ok(parse_member_text(&bytes))
}

/// Fetch BYOND membership info from `https://www.byond.com/members/<ckey>?format=text`.
pub fn fetch_byond_member_status(ckey: &str, timeout: Duration) -> Result<ByondMemberInfo, String> {
    let normalized = dmrun_core::keys::ckey(ckey);
    if normalized.is_empty() {
        return Err("empty BYOND ckey".to_owned());
    }
    let encoded = dmrun_core::encoding::url_encode(&normalized);
    let url = format!("https://www.byond.com/members/{encoded}?format=text");
    fetch_byond_member_status_url(&url, timeout)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;
    use std::thread;

    #[test]
    fn guest_auth_round_trip_is_47_bytes_and_validates_crc() {
        let hwid = [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15];
        let pkt = encode_guest_auth(hwid);
        assert_eq!(pkt.len(), 47);

        let parsed = parse_auth_packet(&pkt, "").unwrap();
        assert!(parsed.is_guest);
        assert_eq!(parsed.key_id, 0);
        assert_eq!(parsed.hwid_hex, "000102030405060708090a0b0c0d0e0f");
        assert_eq!(parsed.computer_id, byond_crc32(parsed.hwid_hex.as_bytes()).to_string());
        assert_eq!(parsed.key, format!("Guest-{}", parsed.computer_id));
        assert_eq!(parsed.ckey, dmrun_core::keys::ckey(&parsed.key));

        let mut tampered = pkt.clone();
        tampered[40] ^= 0x01; // guest CRC field
        assert!(parse_auth_packet(&tampered, "").is_err());
    }


    #[test]
    fn auth_rejects_empty_truncated_corrupt_and_oversized_packets() {
        let mut packet = encode_guest_auth([0x25; 16]);
        for end in [0, 1, 15, 16, 23, packet.len() - 1] {
            assert!(parse_auth_packet(&packet[..end], "").is_err());
        }
        packet[6] ^= 1;
        assert!(parse_auth_packet(&packet, "").is_err());
        assert!(parse_auth_packet(&[0; 4097], "").is_err());
        assert!(read_hub_frame(&mut b"\0\x1a\0\x02x".as_slice()).is_err());
    }

    #[test]
    fn named_auth_round_trip_supports_world_key_and_pipe_suffix() {
        let hwid = [0xaa; 16];
        for world_key in ["", "secret-world-key"] {
            let pkt = encode_named_auth("AliceTest|extra", 0x1234_5678, hwid, world_key).unwrap();
            let parsed = parse_auth_packet(&pkt, world_key).unwrap();
            assert!(!parsed.is_guest);
            assert_eq!(parsed.key, "AliceTest");
            assert_eq!(parsed.ckey, "alicetest");
            assert_eq!(parsed.key_id, 0x1234_5678);
            assert_eq!(parsed.hwid_hex, "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa");
            assert_eq!(parsed.computer_id, byond_crc32(parsed.hwid_hex.as_bytes()).to_string());
            if !world_key.is_empty() {
                assert!(parse_auth_packet(&pkt, "").is_err());
            }
        }
        let mut bad_csum = encode_named_auth("AliceTest", 7, hwid, "").unwrap();
        bad_csum[4] ^= 0xff;
        assert!(parse_auth_packet(&bad_csum, "").is_err());
    }

    fn spawn_mock_hub(reply_status: u8, reply_msg: &'static str, send_ack: bool, expected_kind: u16) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        thread::spawn(move || {
            let (mut sock, _) = listener.accept().unwrap();
            let (kind, body) = read_hub_frame(&mut sock).unwrap();
            assert_eq!(kind, HUB_MSG_VERSION);
            assert_eq!(u32::from_le_bytes(body[0..4].try_into().unwrap()), HUB_PROTOCOL_VERSION);

            let hub_key = 0x9182_7364u32;
            let mut hello = [0u8; 20];
            hello[12..16].copy_from_slice(&hub_key.to_le_bytes());
            write_hub_frame(&mut sock, HUB_MSG_HELLO, &hello).unwrap();

            let (kind, body) = read_hub_frame(&mut sock).unwrap();
            assert_eq!(kind, HUB_MSG_ACK);
            assert_eq!(body.len(), 9);

            let (kind, body) = read_hub_frame(&mut sock).unwrap();
            assert_eq!(kind, expected_kind);
            let _plain = runsub_decrypt(&body, hub_key).unwrap();

            if send_ack {
                write_hub_frame(&mut sock, HUB_MSG_ACK, &[]).unwrap();
            }
            let mut resp = Vec::with_capacity(2 + reply_msg.len());
            resp.push(reply_status);
            resp.extend_from_slice(reply_msg.as_bytes());
            resp.push(0);
            write_hub_frame(&mut sock, HUB_MSG_RESULT, &runsub_encrypt(&resp, hub_key)).unwrap();
        });
        addr
    }

    #[test]
    fn mock_hub_verify_and_request_certificate_handle_all_outcomes() {
        let timeout = Duration::from_secs(2);

        let approved_addr = spawn_mock_hub(1, "", true, HUB_MSG_CERT_VERIFY);
        assert_eq!(
            verify_certificate_at(&approved_addr, 42, 0xbeef, "alicetest", "127.0.0.1", "00".repeat(16).as_str(), "", "", timeout).unwrap(),
            HubVerifyResult::Approved(HubApprovedInfo::with_cert(""))
        );

        let approved_cert_addr = spawn_mock_hub(
            1,
            "0101234567;gender=neuter&pp=0",
            true,
            HUB_MSG_CERT_VERIFY,
        );
        assert_eq!(
            verify_certificate_at(&approved_cert_addr, 42, 0xbeef, "alicetest", "127.0.0.1", "00".repeat(16).as_str(), "", "", timeout).unwrap(),
            HubVerifyResult::Approved(HubApprovedInfo {
                cert_key: "0101234567".into(),
                passports: Vec::new(),
                is_byond_member: false,
                gender: Some("neuter".into()),
                medals: None,
            })
        );

        let approved_member_addr = spawn_mock_hub(
            1,
            "0101234567;gender=female&pp=14c888926d7a8549,abcdef0123456789&medals=m1",
            true,
            HUB_MSG_CERT_VERIFY,
        );
        let HubVerifyResult::Approved(member_info) = verify_certificate_at(
            &approved_member_addr,
            42,
            0xbeef,
            "alicetest",
            "127.0.0.1",
            "00".repeat(16).as_str(),
            "",
            "",
            timeout,
        )
        .unwrap() else {
            panic!("expected Approved");
        };
        assert_eq!(member_info.cert_key, "0101234567");
        assert!(member_info.is_byond_member);
        assert!(member_info.has_passport("14c888926d7a8549"));
        assert!(member_info.has_passport("BYOND.Members"));
        assert!(member_info.has_passport("abcdef0123456789"));
        assert!(!member_info.has_passport("unknown"));
        assert_eq!(member_info.gender.as_deref(), Some("female"));
        assert_eq!(member_info.medals.as_deref(), Some("m1"));

        // Verify post-0x0036 RUNSUB re-keying matches BYOND 516 (`0x46a280`).
        assert_eq!(rekey_after_cert(0x1234_5678, ""), 0x1234_5678);
        // blocks=1 -> span=8; cert payload "01234567":
        // idx(shift) = ((key >> shift) & 0xff) * 8 / 256 = ((key >> shift) & 0xff) >> 5.
        // For key = 0x0000_0000: every byte=0 -> idx=0 -> nibble '0' -> offset=0 -> key stays 0 -> fallback 0x72eb_a290.
        assert_eq!(cert_key_offset("0101234567", 0), 0);
        assert_eq!(rekey_after_cert(0, "0101234567"), 0x72eb_a290);
        // For key = 0xe000_0000:
        // shift=0..16: byte=0 -> idx=0 -> '0'; shift=20: byte=0x00 -> 0; shift=24: byte=0xe0 -> idx=7 -> '7'; shift=28: byte=0x0e -> idx=0 -> '0'.
        let key = 0xe000_0000u32;
        assert_eq!(cert_key_offset("0101234567", key), 0x0700_0000);
        assert_eq!(rekey_after_cert(key, "0101234567"), key.wrapping_add(0x0700_0000));
        // Zero-wrap fallback to 0x72eb_a290.
        assert_eq!(rekey_after_cert(0xffff_ffff, "0111111111"), 0x1111_1110);
        assert_eq!(rekey_after_cert(0xeeee_eeef, "0111111111"), 0x72eb_a290);

        let banned_addr = spawn_mock_hub(0, "Banned by hub; naughty", false, HUB_MSG_CERT_VERIFY);
        assert_eq!(
            verify_certificate_at(&banned_addr, 42, 0xbeef, "alicetest", "127.0.0.1", "00".repeat(16).as_str(), "", "", timeout).unwrap(),
            HubVerifyResult::HubBanned("naughty".into())
        );

        let rejected_addr = spawn_mock_hub(0, "No such certificate.", true, HUB_MSG_CERT_VERIFY);
        assert_eq!(
            verify_certificate_at(&rejected_addr, 42, 0xbeef, "alicetest", "127.0.0.1", "00".repeat(16).as_str(), "", "", timeout).unwrap(),
            HubVerifyResult::Rejected("No such certificate.".into())
        );

        let cert_addr = spawn_mock_hub(1, "00abcdef", true, HUB_MSG_CERT_REQUEST);
        assert_eq!(
            request_certificate_at(&cert_addr, 42, "hash-value", timeout).unwrap(),
            0x00ab_cdef
        );
    }

    fn hub_handshake_server(sock: &mut TcpStream, hub_key: u32) {
        let (kind, body) = read_hub_frame(sock).unwrap();
        assert_eq!(kind, HUB_MSG_VERSION);
        assert_eq!(u32::from_le_bytes(body[0..4].try_into().unwrap()), HUB_PROTOCOL_VERSION);

        let mut hello = [0u8; 20];
        hello[12..16].copy_from_slice(&hub_key.to_le_bytes());
        write_hub_frame(sock, HUB_MSG_HELLO, &hello).unwrap();

        let (kind, body) = read_hub_frame(sock).unwrap();
        assert_eq!(kind, HUB_MSG_ACK);
        assert_eq!(body.len(), 9);
    }

    #[test]
    fn pooled_hub_verifier_reuses_single_tcp_handshake_and_recovers_from_closed_conn() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let timeout = Duration::from_secs(3);

        // 1. Five consecutive verifications execute over ONE single TCP accept / handshake
        //    (5x 0x0048 -> 5x 0x0043), including both approvals and non-retried rejections.
        {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap().to_string();
            let accepts = Arc::new(AtomicUsize::new(0));
            let verifications = Arc::new(AtomicUsize::new(0));
            let accepts_s = Arc::clone(&accepts);
            let verifications_s = Arc::clone(&verifications);

            let server = thread::spawn(move || {
                let (mut sock, _) = listener.accept().unwrap();
                sock.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
                accepts_s.fetch_add(1, Ordering::SeqCst);
                let hub_key = 0x1357_2468u32;
                hub_handshake_server(&mut sock, hub_key);

                for i in 0..5usize {
                    let (kind, body) = read_hub_frame(&mut sock).unwrap();
                    assert_eq!(kind, HUB_MSG_CERT_VERIFY);
                    let plain = runsub_decrypt(&body, hub_key).unwrap();
                    let cert_id = u32::from_le_bytes(plain[4..8].try_into().unwrap());
                    assert_eq!(cert_id, 0x100 + i as u32);
                    verifications_s.fetch_add(1, Ordering::SeqCst);

                    let resp = match i {
                        3 => b"\x00No such certificate.\0".to_vec(),
                        4 => b"\x00Banned by hub; test\0".to_vec(),
                        _ => format!("\x01010123456{i};pp=0\0").into_bytes(),
                    };
                    write_hub_frame(&mut sock, HUB_MSG_RESULT, &runsub_encrypt(&resp, hub_key))
                        .unwrap();
                }
            });

            let hwid = "00".repeat(16);
            for i in 0..5u32 {
                let res = verify_certificate_pooled(
                    &addr,
                    42,
                    0x100 + i,
                    "pooluser",
                    "127.0.0.1",
                    &hwid,
                    "",
                    "",
                    timeout,
                )
                .unwrap();
                match i {
                    3 => assert_eq!(res, HubVerifyResult::Rejected("No such certificate.".into())),
                    4 => assert_eq!(res, HubVerifyResult::HubBanned("test".into())),
                    _ => assert_eq!(res, HubVerifyResult::Approved(HubApprovedInfo::with_cert(format!("010123456{i}")))),
                }
            }
            server.join().unwrap();
            assert_eq!(accepts.load(Ordering::SeqCst), 1);
            assert_eq!(verifications.load(Ordering::SeqCst), 5);
        }

        // 2. If the mock Hub closes the idle connection between calls OR drops mid-request
        //    on a reused socket, the pool transparently reconnects ONCE and succeeds.
        for drop_after_reading_verify in [false, true] {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap().to_string();
            let accepts = Arc::new(AtomicUsize::new(0));
            let accepts_s = Arc::clone(&accepts);
            let (closed_tx, closed_rx) = std::sync::mpsc::channel();

            let server = thread::spawn(move || {
                // First TCP session: serve call #1, then close (either immediately while idle
                // or right after reading call #2's 0x0048 without replying).
                {
                    let (mut sock, _) = listener.accept().unwrap();
                    sock.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
                    accepts_s.fetch_add(1, Ordering::SeqCst);
                    let hub_key = 0x2222_3333u32;
                    hub_handshake_server(&mut sock, hub_key);

                    let (kind, body) = read_hub_frame(&mut sock).unwrap();
                    assert_eq!(kind, HUB_MSG_CERT_VERIFY);
                    let _ = runsub_decrypt(&body, hub_key).unwrap();
                    write_hub_frame(
                        &mut sock,
                        HUB_MSG_RESULT,
                        &runsub_encrypt(b"\x0101aaaaaaaa;pp=0\0", hub_key),
                    )
                    .unwrap();

                    if drop_after_reading_verify {
                        let (kind, _) = read_hub_frame(&mut sock).unwrap();
                        assert_eq!(kind, HUB_MSG_CERT_VERIFY);
                    }
                    drop(sock);
                    let _ = closed_tx.send(());
                }

                // Second TCP session: transparent reconnect serves call #2.
                let (mut sock, _) = listener.accept().unwrap();
                sock.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
                accepts_s.fetch_add(1, Ordering::SeqCst);
                let hub_key = 0x4444_5555u32;
                hub_handshake_server(&mut sock, hub_key);

                let (kind, body) = read_hub_frame(&mut sock).unwrap();
                assert_eq!(kind, HUB_MSG_CERT_VERIFY);
                let _ = runsub_decrypt(&body, hub_key).unwrap();
                write_hub_frame(
                    &mut sock,
                    HUB_MSG_RESULT,
                    &runsub_encrypt(b"\x0101bbbbbbbb;pp=0\0", hub_key),
                )
                .unwrap();
            });

            let pool = HubCertPool::new(Duration::from_secs(60), 2);
            let hwid = "11".repeat(16);
            assert_eq!(
                pool.verify_certificate(&addr, 7, 1, "alice", "127.0.0.1", &hwid, "", "", timeout)
                    .unwrap(),
                HubVerifyResult::Approved(HubApprovedInfo::with_cert("01aaaaaaaa"))
            );
            if !drop_after_reading_verify {
                closed_rx.recv_timeout(Duration::from_secs(2)).unwrap();
                // Allow kernel FIN delivery on loopback.
                thread::sleep(Duration::from_millis(20));
            }
            assert_eq!(
                pool.verify_certificate(&addr, 7, 2, "bob", "127.0.0.1", &hwid, "", "", timeout)
                    .unwrap(),
                HubVerifyResult::Approved(HubApprovedInfo::with_cert("01bbbbbbbb"))
            );
            server.join().unwrap();
            assert_eq!(accepts.load(Ordering::SeqCst), 2);
        }
    }

    #[test]
    fn des_crypt_and_pword_crypt_level2_match_openssl_and_stock_byond() {
        // Cross-checked bit-for-bit against OpenSSL `DES_fcrypt`.
        let des_vectors = [
            ("", "..", "..X8NBuQ4l6uQ"),
            ("password", "..", "..UZoIyj/Hy/c"),
            ("", "aa", "aaQSqAReePlq6"),
            ("foo", "ba", "ba4TuD1iozTxw"),
            ("", "DM", "DM1ERYhbnNjmA"),
            ("password", "DM", "DMNKyNJswdvq2"),
            ("hello", "DM", "DMHwY8Cb1/ftg"),
            ("12345678", "DM", "DMgNFiSYEtRds"),
            ("1234567890", "DM", "DMgNFiSYEtRds"),
            ("TestPass!", "DM", "DM9iFL7fWS/uU"),
            ("a", "DM", "DMMZqs7nB0Pvo"),
            ("byond516", "DM", "DM/59h0vl9m1o"),
            ("byond516", "ZZ", "ZZzOUZ8Dqs/NU"),
        ];
        for (pw, salt, expected) in des_vectors {
            assert_eq!(des_crypt(pw, salt), expected, "des_crypt({pw:?}, {salt:?})");
        }

        let level2_vectors = [
            ("", "7411316aac8a71e0daeeb6e58cbf5fe6"),
            ("password", "61d1a8edf45b66b054ee57d6b45e8296"),
            ("hello", "3ffc2719974e474d0af64a48bf89db7e"),
            ("12345678", "e64bf5cde907d91fbeb3dad5dc5a75de"),
            ("1234567890", "9e8b3bb30e2661e5681c1f0a3e745106"),
            ("TestPass!", "3f4b27f1bb03314c5b2d07923680acad"),
            ("a", "b5b29d587deff17036ae47e9bfebf4f0"),
            ("byond516", "4d84ae36ef1e625550c7e3f11f120e66"),
        ];
        for (pw, expected) in level2_vectors {
            assert_eq!(pword_crypt_level2(pw), expected, "pword_crypt_level2({pw:?})");
        }
    }

    fn encode_roving_uu_armor_for_test(raw: &[u8]) -> String {
        let mut out = String::new();
        for chunk in raw.chunks(45) {
            out.push((0x60u8 - chunk.len() as u8) as char);
            for triple in chunk.chunks(3) {
                let b0 = triple[0];
                let b1 = *triple.get(1).unwrap_or(&0);
                let b2 = *triple.get(2).unwrap_or(&0);
                let v3 = b0 >> 2;
                let v2 = ((b0 & 0x03) << 4) | (b1 >> 4);
                let v1 = ((b1 & 0x0f) << 2) | (b2 >> 6);
                let v0 = b2 & 0x3f;
                out.push((v0 + 0x20) as char);
                out.push((v1 + 0x20) as char);
                out.push((v2 + 0x20) as char);
                out.push((v3 + 0x20) as char);
            }
            out.push('\n');
        }
        out.push('`');
        out.push('\n');
        out
    }

    fn build_roving_key_for_test(
        ver: u8,
        header_key: &str,
        password: &str,
        key_id: u32,
        key_secret: u32,
    ) -> String {
        let mut plain = Vec::new();
        plain.extend_from_slice(b"server: hub.byond.com:6001\n");
        plain.extend_from_slice(b"friends: bob\0");
        plain.extend_from_slice(b"ds: ");
        // One ds record (idx = 1 ^ 0x59b3, len = 3 ^ 0x34abc645, payload = b"abc") + terminator.
        plain.extend_from_slice(&(1u16 ^ 0x59b3).to_le_bytes());
        plain.extend_from_slice(&(3u32 ^ 0x34ab_c645).to_le_bytes());
        plain.extend_from_slice(b"abc");
        plain.extend_from_slice(&(0u16 ^ 0x59b3).to_le_bytes());
        plain.extend_from_slice(b"save: ");
        plain.extend_from_slice(&2u16.to_be_bytes());
        plain.extend_from_slice(b"ok");
        // Signed auth blob placeholder.
        plain.extend_from_slice(&build_auth_blob(header_key, "").unwrap());
        // Tail: u16 day + u32 key_id + u32 key_secret + u8 flags (+ xor & sum checksums).
        plain.extend_from_slice(&0x1234u16.to_le_bytes());
        plain.extend_from_slice(&key_id.to_le_bytes());
        if ver >= b'C' {
            plain.extend_from_slice(&key_secret.to_le_bytes());
        }
        if ver >= b'D' {
            plain.push(0x01);
        }
        let xor_csum = plain.iter().fold(0u8, |a, &b| a ^ b);
        plain.push(xor_csum);
        let sum_csum = plain.iter().fold(0u8, |a, &b| a.wrapping_add(b));
        plain.push(sum_csum);

        let secret = match ver {
            b'F' => pword_crypt_level2(password),
            b'E' => des_crypt(password, "DM"),
            _ => password.to_owned(),
        };
        let pw_key: Vec<u8> = secret
            .as_bytes()
            .iter()
            .enumerate()
            .map(|(i, &b)| b.wrapping_add(i as u8))
            .collect();
        blob_pass_encrypt(&mut plain, &pw_key);

        let skip_bytes = b"xyz"; // skip = 3 => skip_ch = 0x7a - 3 = 'w'
        let armor = encode_roving_uu_armor_for_test(&plain);
        format!(
            "BEGIN KEY {header_key}\n{}{}{}{armor}END KEY\n",
            ver as char,
            (0x7au8 - skip_bytes.len() as u8) as char,
            std::str::from_utf8(skip_bytes).unwrap()
        )
    }

    #[test]
    fn mock_hub_account_login_0x0088_handles_sid_challenge_roving_key_and_rejection() {
        let timeout = Duration::from_secs(2);
        let expected_sid = hub_client_sid_token().to_owned();
        assert_eq!(expected_sid.len(), 32);
        assert!(expected_sid.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')));

        // 1. Success case with H>C 0x0058 challenge -> C>H 0x0058 reply -> re-sent 0x0088
        //    and real BEGIN KEY ('F') roving key response.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let expected_hash = pword_crypt_level2("password");
        let expected_sid_s = expected_sid.clone();
        let roving_key_f = build_roving_key_for_test(b'F', "Alice Test", "password", 123456, 0x9876_5432);
        let server = thread::spawn(move || {
            let (mut sock, _) = listener.accept().unwrap();
            let hub_key = 0x55aa_1234u32;
            hub_handshake_server(&mut sock, hub_key);

            let (kind, body) = read_hub_frame(&mut sock).unwrap();
            assert_eq!(kind, HUB_MSG_LOGIN);
            let plain = runsub_decrypt(&body, hub_key).unwrap();
            let mut pos = 0;
            assert_eq!(read_nul_latin1(&plain, &mut pos), "alicetest");
            assert_eq!(read_nul_latin1(&plain, &mut pos), "dantom");
            assert_eq!(
                read_nul_latin1(&plain, &mut pos),
                format!("{expected_hash};{}", des_crypt("password", "DM"))
            );
            assert_eq!(u32::from_le_bytes(plain[pos..pos + 4].try_into().unwrap()), 2);
            pos += 4;
            assert_eq!(read_nul_latin1(&plain, &mut pos), expected_sid_s);

            // Simulate hub.byond.com issuing an unencrypted H>C 0x0058 SID challenge.
            write_hub_frame(&mut sock, HUB_MSG_SID_CHALLENGE, b"\x00\x01").unwrap();

            // Client must reply with RUNSUB-encrypted C>H 0x0058 [sid\0] and re-send 0x0088.
            let (sid_kind, sid_body) = read_hub_frame(&mut sock).unwrap();
            assert_eq!(sid_kind, HUB_MSG_SID_CHALLENGE);
            let sid_plain = runsub_decrypt(&sid_body, hub_key).unwrap();
            let mut spos = 0;
            assert_eq!(read_nul_latin1(&sid_plain, &mut spos), expected_sid_s);

            let (resent_kind, resent_body) = read_hub_frame(&mut sock).unwrap();
            assert_eq!(resent_kind, HUB_MSG_LOGIN);
            assert_eq!(resent_body, body);

            let mut resp = Vec::new();
            resp.push(1u8);
            push_cstring(&mut resp, &roving_key_f);
            push_cstring(&mut resp, "is_member=1");
            resp.extend_from_slice(&0x0000_0007u32.to_le_bytes());
            write_hub_frame(&mut sock, HUB_MSG_LOGIN, &runsub_encrypt(&resp, hub_key)).unwrap();
        });

        let result = login_byond_account("alicetest", "password", "127.0.0.1", port, timeout).unwrap();
        server.join().unwrap();
        assert_eq!(result.key, "Alice Test");
        assert_eq!(result.ckey, "alicetest");
        assert_eq!(result.key_id, Some(123456));
        assert_eq!(result.key_secret, Some(0x9876_5432));
        assert_eq!(result.flags, 7);
        assert_eq!(result.is_member, Some(true));
        let dbg = format!("{result:?}");
        assert!(!dbg.contains(&result.password_hash));
        assert!(!dbg.contains("BEGIN KEY"));
        assert!(!dbg.contains("2557891634")); // 0x98765432 decimal must be redacted

        // 2. Verify roving key 'E' (DES crypt) decryption too.
        let roving_key_e = build_roving_key_for_test(b'E', "LegacyUser", "TestPass!", 654321, 0x1357_9bdf);
        let parsed_e = parse_roving_key_login(&roving_key_e, "TestPass!", &pword_crypt_level2("TestPass!")).unwrap();
        assert_eq!(parsed_e, (Some("LegacyUser".to_owned()), Some(654321), Some(0x1357_9bdf)));

        // 3. Failure case: status 0 returns clean error message without leaking password/hash.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = thread::spawn(move || {
            let (mut sock, _) = listener.accept().unwrap();
            let hub_key = 0x1122_3344u32;
            hub_handshake_server(&mut sock, hub_key);
            let (kind, _) = read_hub_frame(&mut sock).unwrap();
            assert_eq!(kind, HUB_MSG_LOGIN);
            let mut resp = Vec::new();
            resp.push(0u8);
            push_cstring(&mut resp, "Invalid login.");
            push_cstring(&mut resp, "");
            resp.extend_from_slice(&0u32.to_le_bytes());
            write_hub_frame(&mut sock, HUB_MSG_LOGIN, &runsub_encrypt(&resp, hub_key)).unwrap();
        });

        let err = login_byond_account("AliceTest", "wrongpw", "127.0.0.1", port, timeout).unwrap_err();
        server.join().unwrap();
        assert_eq!(err, "Invalid login.");
        assert!(!err.contains("wrongpw"));
    }

    #[test]
    fn mock_hub_resolve_byond_world_0x0093_handles_live_format_sid_challenge_and_offline() {
        assert!(is_byond_world_ref("BYOND.world.123456"));
        assert!(is_byond_world_ref("byond.world.42"));
        assert!(is_byond_world_ref("byond://BYOND.world.99999"));
        assert!(!is_byond_world_ref("BYOND.world."));
        assert!(!is_byond_world_ref("BYOND.world.abc"));
        assert!(!is_byond_world_ref("play.example.com:7777"));

        // 1. Live 0x0093 semicolon URL-encoded format + H>C 0x0058 challenge/resend.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let expected_sid = hub_client_sid_token().to_owned();
        let server = thread::spawn(move || {
            let (mut sock, _) = listener.accept().unwrap();
            let hub_key = 0x7788_99aau32;
            hub_handshake_server(&mut sock, hub_key);

            let (kind, body) = read_hub_frame(&mut sock).unwrap();
            assert_eq!(kind, HUB_MSG_HUB_INFO);
            let plain = runsub_decrypt(&body, hub_key).unwrap();
            assert_eq!(plain, b"BYOND.world.12345\0");

            write_hub_frame(&mut sock, HUB_MSG_SID_CHALLENGE, b"\x00\x01").unwrap();
            let (sid_kind, sid_body) = read_hub_frame(&mut sock).unwrap();
            assert_eq!(sid_kind, HUB_MSG_SID_CHALLENGE);
            let sid_plain = runsub_decrypt(&sid_body, hub_key).unwrap();
            let mut spos = 0;
            assert_eq!(read_nul_latin1(&sid_plain, &mut spos), expected_sid);

            let (resent_kind, resent_body) = read_hub_frame(&mut sock).unwrap();
            assert_eq!(resent_kind, HUB_MSG_HUB_INFO);
            assert_eq!(resent_body, body);

            let resp = b"\x01hubpath=BYOND.world.12345;expires=1;login=byond%3a%2f%2f198.51.100.42%3a7777;title=Caf%e9+Station;status=Running;players=64;mtime=1;rtime=1\0";
            write_hub_frame(&mut sock, HUB_MSG_RESULT, &runsub_encrypt(resp, hub_key)).unwrap();
        });

        let resolved =
            resolve_byond_world_at(&addr, "byond://byond.world.12345", Duration::from_secs(2))
                .unwrap();
        server.join().unwrap();
        assert_eq!(resolved.world_ref, "BYOND.world.12345");
        assert_eq!(resolved.host, "198.51.100.42");
        assert_eq!(resolved.port, 7777);
        assert_eq!(resolved.title.as_deref(), Some("Café Station"));
        assert_eq!(resolved.status.as_deref(), Some("Running"));
        assert_eq!(resolved.players, Some(64));
        assert!(resolved.online);

        // 2. Offline / unknown world returns status=0 empty message -> clean rejection.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let server = thread::spawn(move || {
            let (mut sock, _) = listener.accept().unwrap();
            let hub_key = 0x1234_5678u32;
            hub_handshake_server(&mut sock, hub_key);
            let (kind, _) = read_hub_frame(&mut sock).unwrap();
            assert_eq!(kind, HUB_MSG_HUB_INFO);
            write_hub_frame(&mut sock, HUB_MSG_RESULT, &runsub_encrypt(b"\x00\0", hub_key)).unwrap();
        });

        let err = resolve_byond_world_at(&addr, "BYOND.world.99999", Duration::from_secs(2)).unwrap_err();
        server.join().unwrap();
        assert!(err.contains("offline or not listed"), "unexpected err: {err}");

        // 3. Legacy newline-delimited Latin-1 `key: value` compatibility.
        let mut legacy = Vec::new();
        legacy.extend_from_slice(b"world online: 1\nurl: byond://198.51.100.43:8888\ntitle: Caf");
        legacy.push(0xe9);
        legacy.extend_from_slice(b" Legacy\nstatus: Lobby\nplayers: 12\n");
        let parsed = parse_world_info_response("BYOND.world.54321", &decode_latin1_bytes(&legacy)).unwrap();
        assert_eq!(parsed.host, "198.51.100.43");
        assert_eq!(parsed.port, 8888);
        assert_eq!(parsed.title.as_deref(), Some("Café Legacy"));
        assert_eq!(parsed.status.as_deref(), Some("Lobby"));
        assert_eq!(parsed.players, Some(12));
    }

    #[test]
    fn parse_member_text_handles_member_non_member_and_latin1() {
        let mut member_raw = Vec::new();
        member_raw.extend_from_slice(b"general\n\tkey = \"Ren");
        member_raw.push(0xe9);
        member_raw.extend_from_slice(b"\"\n\tckey = \"ren\"\n\tjoined = \"2017-03-14\"\n\tis_member = 1\nother\n\tis_member = 0\n");
        let info = parse_member_text(&member_raw);
        assert_eq!(info.key, "René");
        assert_eq!(info.ckey, "ren");
        assert!(info.is_member);
        assert_eq!(info.joined.as_deref(), Some("2017-03-14"));

        let non_member = parse_member_text(b"general\n\tkey = \"FreeUser\"\n\tckey = \"freeuser\"\n\tjoined = \"2024-01-01\"\n");
        assert_eq!(non_member.key, "FreeUser");
        assert_eq!(non_member.ckey, "freeuser");
        assert!(!non_member.is_member);

        let explicit_zero = parse_member_text(b"general\n\tkey = \"ZeroUser\"\n\tis_member = 0\n");
        assert!(!explicit_zero.is_member);
        assert_eq!(explicit_zero.ckey, "zerouser");
    }

    #[test]
    fn parse_hub_approval_extracts_passports_and_byond_member_status() {
        let plain = parse_hub_approval("0101234567;gender=neuter&pp=0");
        assert_eq!(plain.cert_key, "0101234567");
        assert!(!plain.is_byond_member);
        assert!(plain.passports.is_empty());
        assert_eq!(plain.gender.as_deref(), Some("neuter"));

        let member = parse_hub_approval("01deadbeef;pp=14c888926d7a8549;gender=male");
        assert_eq!(member.cert_key, "01deadbeef");
        assert!(member.is_byond_member);
        assert!(member.has_passport(BYOND_MEMBERS_PASSPORT_ID));
        assert!(member.has_passport("BYOND.Members"));
        assert_eq!(member.gender.as_deref(), Some("male"));

        let named = parse_hub_approval("01aabbccdd;pp=BYOND.Members,custom_pp");
        assert!(named.is_byond_member);
        assert!(named.has_passport("14c888926d7a8549"));
        assert!(named.has_passport("custom_pp"));
    }
}

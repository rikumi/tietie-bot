use std::collections::BTreeMap;
use std::net::{IpAddr, Ipv4Addr};
use std::path::Path;
use std::sync::OnceLock;

use aes_gcm::aead::consts::U16;
use aes_gcm::aead::Aead;
use aes_gcm::aes::Aes128;
use aes_gcm::{AesGcm, KeyInit};
use anyhow::{anyhow, Result};
use base64::Engine as _;
use chacha20::cipher::{KeyIvInit, StreamCipher, StreamCipherSeek};
use chacha20::{hchacha, ChaCha20};
use crypto_secretbox::XSalsa20Poly1305;
use hkdf::Hkdf;
use p256::ecdh::diffie_hellman;
use p256::ecdsa::signature::Signer;
use p256::ecdsa::{Signature, SigningKey};
use p256::pkcs8::DecodePrivateKey;
use p256::{PublicKey, SecretKey};
use poly1305::Poly1305;
use rand::RngCore;
use regex::Regex;
use sha2::{Digest, Sha256};

pub const THRIFT_BOOL: u8 = 2;
pub const THRIFT_BYTE: u8 = 3;
pub const THRIFT_DOUBLE: u8 = 4;
pub const THRIFT_I16: u8 = 6;
pub const THRIFT_I32: u8 = 8;
pub const THRIFT_I64: u8 = 10;
pub const THRIFT_STRING: u8 = 11;
pub const THRIFT_STRUCT: u8 = 12;
pub const THRIFT_MAP: u8 = 13;
pub const THRIFT_SET: u8 = 14;
pub const THRIFT_LIST: u8 = 15;

pub const XCHAT_MEDIA_TYPE_IMAGE: i32 = 1;
pub const XCHAT_MEDIA_TYPE_GIF: i32 = 2;

/// Nesting the Thrift reader follows into a value. X's events are a few
/// levels deep; each level costs a stack frame, and a crafted event can nest
/// arbitrarily, which aborts the process on overflow.
const THRIFT_MAX_DEPTH: usize = 64;
const SECRETSTREAM_HEADERBYTES: usize = 24;
const SECRETSTREAM_ABYTES: usize = 17;
const SECRETSTREAM_CHUNK_BYTES: usize = 1024;
const SECRETSTREAM_TAG_MESSAGE: u8 = 0x00;
const SECRETSTREAM_TAG_REKEY: u8 = 0x02;
const SECRETSTREAM_TAG_FINAL: u8 = 0x03;

#[derive(Debug, Clone)]
pub enum ThriftValue {
    Bool(bool),
    Byte(i8),
    Double(f64),
    I16(i16),
    I32(i32),
    I64(i64),
    Bytes(Vec<u8>),
    Struct(BTreeMap<i16, ThriftValue>),
    List(Vec<ThriftValue>),
    Map(Vec<(ThriftValue, ThriftValue)>),
}

impl ThriftValue {
    pub fn as_struct(&self) -> Option<&BTreeMap<i16, ThriftValue>> {
        match self {
            Self::Struct(m) => Some(m),
            _ => None,
        }
    }

    pub fn as_bytes(&self) -> Option<&[u8]> {
        match self {
            Self::Bytes(b) => Some(b),
            _ => None,
        }
    }

    pub fn as_str(&self) -> Option<String> {
        match self {
            Self::Bytes(b) => Some(String::from_utf8_lossy(b).into_owned()),
            _ => None,
        }
    }

    pub fn as_i64(&self) -> Option<i64> {
        match self {
            Self::I16(v) => Some(*v as i64),
            Self::I32(v) => Some(*v as i64),
            Self::I64(v) => Some(*v),
            _ => None,
        }
    }

    pub fn as_list(&self) -> Option<&[ThriftValue]> {
        match self {
            Self::List(l) => Some(l),
            _ => None,
        }
    }
}

#[derive(Default)]
pub struct ThriftWriter {
    buf: Vec<u8>,
}

impl ThriftWriter {
    pub fn new() -> Self {
        Self::default()
    }
    pub fn write_byte(&mut self, v: u8) -> &mut Self {
        self.buf.push(v);
        self
    }
    pub fn write_i16(&mut self, v: i16) -> &mut Self {
        self.buf.extend_from_slice(&v.to_be_bytes());
        self
    }
    pub fn write_i32(&mut self, v: i32) -> &mut Self {
        self.buf.extend_from_slice(&v.to_be_bytes());
        self
    }
    pub fn write_i64(&mut self, v: i64) -> &mut Self {
        self.buf.extend_from_slice(&v.to_be_bytes());
        self
    }
    pub fn write_field_header(&mut self, field_type: u8, id: i16) -> &mut Self {
        self.write_byte(field_type).write_i16(id)
    }
    pub fn write_bool_field(&mut self, id: i16, v: bool) -> &mut Self {
        self.write_field_header(THRIFT_BOOL, id)
            .write_byte(u8::from(v))
    }
    pub fn write_i16_field(&mut self, id: i16, v: i16) -> &mut Self {
        self.write_field_header(THRIFT_I16, id).write_i16(v)
    }
    pub fn write_i32_field(&mut self, id: i16, v: i32) -> &mut Self {
        self.write_field_header(THRIFT_I32, id).write_i32(v)
    }
    pub fn write_i64_field(&mut self, id: i16, v: i64) -> &mut Self {
        self.write_field_header(THRIFT_I64, id).write_i64(v)
    }
    pub fn write_string_field(&mut self, id: i16, v: &str) -> &mut Self {
        self.write_binary_field(id, v.as_bytes())
    }
    pub fn write_binary_field(&mut self, id: i16, v: &[u8]) -> &mut Self {
        self.write_field_header(THRIFT_STRING, id)
            .write_i32(v.len() as i32);
        self.buf.extend_from_slice(v);
        self
    }
    pub fn write_struct_field<F>(&mut self, id: i16, f: F) -> &mut Self
    where
        F: FnOnce(&mut Self),
    {
        self.write_field_header(THRIFT_STRUCT, id);
        f(self);
        self.write_stop()
    }
    pub fn write_list_header(&mut self, elem_type: u8, len: usize) -> &mut Self {
        self.write_byte(elem_type).write_i32(len as i32)
    }
    pub fn write_stop(&mut self) -> &mut Self {
        self.write_byte(0)
    }
    pub fn into_bytes(self) -> Vec<u8> {
        self.buf
    }
}

pub fn decode_thrift_struct(buf: &[u8]) -> Result<BTreeMap<i16, ThriftValue>> {
    let mut pos = 0;
    read_struct(buf, &mut pos, 0)
}

fn read_byte(buf: &[u8], pos: &mut usize) -> Result<u8> {
    if *pos >= buf.len() {
        return Err(anyhow!("unexpected EOF reading byte"));
    }
    let v = buf[*pos];
    *pos += 1;
    Ok(v)
}

fn read_i16(buf: &[u8], pos: &mut usize) -> Result<i16> {
    if *pos + 2 > buf.len() {
        return Err(anyhow!("unexpected EOF reading i16"));
    }
    let v = i16::from_be_bytes([buf[*pos], buf[*pos + 1]]);
    *pos += 2;
    Ok(v)
}

fn read_i32(buf: &[u8], pos: &mut usize) -> Result<i32> {
    if *pos + 4 > buf.len() {
        return Err(anyhow!("unexpected EOF reading i32"));
    }
    let v = i32::from_be_bytes(buf[*pos..*pos + 4].try_into()?);
    *pos += 4;
    Ok(v)
}

fn read_i64(buf: &[u8], pos: &mut usize) -> Result<i64> {
    if *pos + 8 > buf.len() {
        return Err(anyhow!("unexpected EOF reading i64"));
    }
    let v = i64::from_be_bytes(buf[*pos..*pos + 8].try_into()?);
    *pos += 8;
    Ok(v)
}

fn read_value(buf: &[u8], pos: &mut usize, field_type: u8, depth: usize) -> Result<ThriftValue> {
    let container = matches!(
        field_type,
        THRIFT_STRUCT | THRIFT_MAP | THRIFT_SET | THRIFT_LIST
    );
    if container && depth >= THRIFT_MAX_DEPTH {
        return Err(anyhow!("Thrift value nested deeper than {THRIFT_MAX_DEPTH} levels"));
    }
    let depth = depth + usize::from(container);
    match field_type {
        THRIFT_BOOL => Ok(ThriftValue::Bool(read_byte(buf, pos)? != 0)),
        THRIFT_BYTE => Ok(ThriftValue::Byte(read_byte(buf, pos)? as i8)),
        THRIFT_DOUBLE => {
            let bits = read_i64(buf, pos)? as u64;
            Ok(ThriftValue::Double(f64::from_bits(bits)))
        }
        THRIFT_I16 => Ok(ThriftValue::I16(read_i16(buf, pos)?)),
        THRIFT_I32 => Ok(ThriftValue::I32(read_i32(buf, pos)?)),
        THRIFT_I64 => Ok(ThriftValue::I64(read_i64(buf, pos)?)),
        THRIFT_STRING => {
            let len = read_i32(buf, pos)?;
            if len < 0 || *pos + (len as usize) > buf.len() {
                return Err(anyhow!("invalid Thrift string length {len}"));
            }
            let slice = buf[*pos..*pos + (len as usize)].to_vec();
            *pos += len as usize;
            Ok(ThriftValue::Bytes(slice))
        }
        THRIFT_STRUCT => Ok(ThriftValue::Struct(read_struct(buf, pos, depth)?)),
        THRIFT_MAP => {
            let kt = read_byte(buf, pos)?;
            let vt = read_byte(buf, pos)?;
            let size = read_i32(buf, pos)?;
            if size < 0 {
                return Err(anyhow!("negative Thrift map size"));
            }
            let mut items = Vec::with_capacity((size as usize).min(1024));
            for _ in 0..size {
                let k = read_value(buf, pos, kt, depth)?;
                let v = read_value(buf, pos, vt, depth)?;
                items.push((k, v));
            }
            Ok(ThriftValue::Map(items))
        }
        THRIFT_SET | THRIFT_LIST => {
            let et = read_byte(buf, pos)?;
            let size = read_i32(buf, pos)?;
            if size < 0 {
                return Err(anyhow!("negative Thrift list size"));
            }
            let mut items = Vec::with_capacity((size as usize).min(1024));
            for _ in 0..size {
                items.push(read_value(buf, pos, et, depth)?);
            }
            Ok(ThriftValue::List(items))
        }
        other => Err(anyhow!("unsupported Thrift field type {other}")),
    }
}

fn read_struct(buf: &[u8], pos: &mut usize, depth: usize) -> Result<BTreeMap<i16, ThriftValue>> {
    let mut map = BTreeMap::new();
    while *pos < buf.len() {
        let field_type = read_byte(buf, pos)?;
        if field_type == 0 {
            break;
        }
        let field_id = read_i16(buf, pos)?;
        let val = read_value(buf, pos, field_type, depth)?;
        map.insert(field_id, val);
    }
    Ok(map)
}

pub fn to_base64_no_pad(bytes: &[u8]) -> String {
    base64::engine::general_purpose::STANDARD_NO_PAD.encode(bytes)
}

pub fn parse_raw_key_bytes(input: &str) -> Result<Vec<u8>> {
    let t = input.trim();
    if t.len() == 64 && t.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Ok(hex::decode(t)?);
    }
    let normalized = t.replace('-', "+").replace('_', "/");
    let padded = match normalized.len() % 4 {
        2 => format!("{normalized}=="),
        3 => format!("{normalized}="),
        _ => normalized,
    };
    Ok(base64::engine::general_purpose::STANDARD.decode(padded)?)
}

pub fn import_p256_secret_key(raw_input: &str) -> Result<SecretKey> {
    let trimmed = raw_input.trim();
    if trimmed.starts_with('{') {
        let mut val: serde_json::Value = serde_json::from_str(trimmed)?;
        if let Some(obj) = val.as_object_mut() {
            obj.insert("kty".to_string(), serde_json::json!("EC"));
            obj.insert("crv".to_string(), serde_json::json!("P-256"));
        }
        let s = serde_json::to_string(&val)?;
        return Ok(SecretKey::from_jwk_str(&s)?);
    }
    if trimmed.contains("BEGIN PRIVATE KEY") {
        return Ok(SecretKey::from_pkcs8_pem(trimmed)?);
    }
    let raw = parse_raw_key_bytes(trimmed)?;
    if raw.len() == 32 {
        return Ok(SecretKey::from_slice(&raw)?);
    }
    Ok(SecretKey::from_pkcs8_der(&raw)?)
}

pub fn unwrap_conversation_key(
    encrypted_key_bytes: &[u8],
    identity_key: &SecretKey,
) -> Option<Vec<u8>> {
    if encrypted_key_bytes.len() <= 65 || encrypted_key_bytes[0] != 0x04 {
        return None;
    }
    let eph_pub = PublicKey::from_sec1_bytes(&encrypted_key_bytes[..65]).ok()?;
    let shared = diffie_hellman(identity_key.to_nonzero_scalar(), eph_pub.as_affine());
    let mut hasher = Sha256::new();
    hasher.update(shared.raw_secret_bytes().as_slice());
    hasher.update([0u8, 0, 0, 1]);
    hasher.update(&encrypted_key_bytes[..65]);
    let derived = hasher.finalize();

    type Aes128Gcm16 = AesGcm<Aes128, U16>;
    let cipher = Aes128Gcm16::new_from_slice(&derived[0..16]).ok()?;
    let nonce = aes_gcm::Nonce::from_slice(&derived[16..32]);
    cipher.decrypt(nonce, &encrypted_key_bytes[65..]).ok()
}

fn hkdf32(ikm: &[u8], salt: &str, info: &str) -> [u8; 32] {
    let hk = Hkdf::<Sha256>::new(Some(salt.as_bytes()), ikm);
    let mut okm = [0u8; 32];
    hk.expand(info.as_bytes(), &mut okm)
        .expect("32-byte HKDF output");
    okm
}

pub fn derive_message_key(c_key: &[u8], sender_id: &str, message_id: &str) -> [u8; 32] {
    hkdf32(c_key, "xchat-message-key", &format!("{sender_id}:{message_id}"))
}

pub fn derive_attachment_key(message_key: &[u8], attachment_id: &str) -> [u8; 32] {
    hkdf32(message_key, "xchat-attachment-key", attachment_id)
}

pub fn secretbox_easy(plaintext: &[u8], nonce: &[u8; 24], key: &[u8; 32]) -> Result<Vec<u8>> {
    let cipher = XSalsa20Poly1305::new(key.into());
    cipher
        .encrypt(nonce.into(), plaintext)
        .map_err(|_| anyhow!("secretbox encryption failed"))
}

pub fn secretbox_open_easy(boxed: &[u8], nonce: &[u8; 24], key: &[u8; 32]) -> Option<Vec<u8>> {
    if boxed.len() < 16 {
        return None;
    }
    let cipher = XSalsa20Poly1305::new(key.into());
    cipher.decrypt(nonce.into(), boxed).ok()
}

pub fn encrypt_with_secretbox(plaintext: &[u8], key: &[u8; 32]) -> Result<Vec<u8>> {
    let mut nonce = [0u8; 24];
    rand::rngs::OsRng.fill_bytes(&mut nonce);
    let boxed = secretbox_easy(plaintext, &nonce, key)?;
    let mut out = Vec::with_capacity(24 + boxed.len());
    out.extend_from_slice(&nonce);
    out.extend_from_slice(&boxed);
    Ok(out)
}

pub fn decrypt_with_secretbox(payload: &[u8], key: &[u8; 32]) -> Option<Vec<u8>> {
    if payload.len() < 40 {
        return None;
    }
    let nonce: [u8; 24] = payload[..24].try_into().ok()?;
    secretbox_open_easy(&payload[24..], &nonce, key)
}

// Pure Rust libsodium crypto_secretstream_xchacha20poly1305 implementation
struct SecretStreamState {
    key: [u8; 32],
    nonce_tail: [u8; 8],
    counter: u32,
}

impl SecretStreamState {
    fn from_header(key: &[u8; 32], header: &[u8; 24]) -> Self {
        let mut hchacha_in = [0u8; 16];
        hchacha_in.copy_from_slice(&header[..16]);
        let subkey = hchacha::<chacha20::cipher::consts::U10>(key.into(), &hchacha_in.into());
        let mut k = [0u8; 32];
        k.copy_from_slice(subkey.as_slice());
        let mut tail = [0u8; 8];
        tail.copy_from_slice(&header[16..24]);
        Self {
            key: k,
            nonce_tail: tail,
            counter: 1,
        }
    }

    fn nonce12(&self) -> [u8; 12] {
        let mut n = [0u8; 12];
        n[..4].copy_from_slice(&self.counter.to_le_bytes());
        n[4..12].copy_from_slice(&self.nonce_tail);
        n
    }

    fn rekey(&mut self) {
        let nonce = self.nonce12();
        let mut buf = [0u8; 40];
        buf[..32].copy_from_slice(&self.key);
        buf[32..40].copy_from_slice(&self.nonce_tail);
        let mut cipher = ChaCha20::new(&self.key.into(), &nonce.into());
        cipher.apply_keystream(&mut buf);
        self.key.copy_from_slice(&buf[..32]);
        self.nonce_tail.copy_from_slice(&buf[32..40]);
        self.counter = 1;
    }

    fn push(&mut self, plaintext: &[u8], tag: u8) -> Vec<u8> {
        let nonce = self.nonce12();
        let mut cipher = ChaCha20::new(&self.key.into(), &nonce.into());
        let mut otk_block = [0u8; 64];
        cipher.apply_keystream(&mut otk_block);
        let poly_key: [u8; 32] = otk_block[..32].try_into().unwrap();

        let mut tag_block = [0u8; 64];
        tag_block[0] = tag;
        cipher.apply_keystream(&mut tag_block);

        let mut ct = plaintext.to_vec();
        cipher.apply_keystream(&mut ct);

        let mac = compute_secretstream_mac(&poly_key, &tag_block, &ct);
        let mut out = Vec::with_capacity(1 + ct.len() + 16);
        out.push(tag_block[0]);
        out.extend_from_slice(&ct);
        out.extend_from_slice(&mac);

        for (t, m) in self.nonce_tail.iter_mut().zip(mac.iter().take(8)) {
            *t ^= *m;
        }
        self.counter = self.counter.wrapping_add(1);
        if self.counter == 0 || (tag & SECRETSTREAM_TAG_REKEY) != 0 {
            self.rekey();
        }
        out
    }

    fn pull(&mut self, chunk: &[u8]) -> Option<(Vec<u8>, u8)> {
        if chunk.len() < SECRETSTREAM_ABYTES {
            return None;
        }
        let c_tag = chunk[0];
        let ct = &chunk[1..chunk.len() - 16];
        let expected_mac = &chunk[chunk.len() - 16..];

        let nonce = self.nonce12();
        let mut cipher = ChaCha20::new(&self.key.into(), &nonce.into());
        let mut otk_block = [0u8; 64];
        cipher.apply_keystream(&mut otk_block);
        let poly_key: [u8; 32] = otk_block[..32].try_into().unwrap();

        let mut tag_ks = [0u8; 64];
        cipher.apply_keystream(&mut tag_ks);
        let tag = c_tag ^ tag_ks[0];
        let mut tag_block_enc = tag_ks;
        tag_block_enc[0] = c_tag;

        let computed_mac = compute_secretstream_mac(&poly_key, &tag_block_enc, ct);
        let mut diff = 0u8;
        for (a, b) in computed_mac.iter().zip(expected_mac.iter()) {
            diff |= a ^ b;
        }
        if diff != 0 {
            return None;
        }

        let mut pt = ct.to_vec();
        cipher.seek(128u32);
        cipher.apply_keystream(&mut pt);

        for (t, m) in self.nonce_tail.iter_mut().zip(expected_mac.iter().take(8)) {
            *t ^= *m;
        }
        self.counter = self.counter.wrapping_add(1);
        if self.counter == 0 || (tag & SECRETSTREAM_TAG_REKEY) != 0 {
            self.rekey();
        }
        Some((pt, tag))
    }
}

fn compute_secretstream_mac(poly_key: &[u8; 32], tag_block_enc: &[u8; 64], ct: &[u8]) -> [u8; 16] {
    // Matches libsodium's `(0x10 - sizeof(block) + mlen) & 0xf` == `mlen & 0xf`
    let pad_len = ct.len() & 0x0f;
    let mut mac_input = Vec::with_capacity(64 + ct.len() + pad_len + 16);
    mac_input.extend_from_slice(tag_block_enc);
    mac_input.extend_from_slice(ct);
    mac_input.resize(mac_input.len() + pad_len, 0);
    mac_input.extend_from_slice(&0u64.to_le_bytes());
    mac_input.extend_from_slice(&(64u64 + ct.len() as u64).to_le_bytes());

    let poly = Poly1305::new(poly_key.into());
    poly.compute_unpadded(&mac_input).into()
}

pub fn encrypt_secret_stream(plaintext: &[u8], key: &[u8; 32]) -> Vec<u8> {
    let mut header = [0u8; SECRETSTREAM_HEADERBYTES];
    rand::rngs::OsRng.fill_bytes(&mut header);
    let mut state = SecretStreamState::from_header(key, &header);

    let mut out = Vec::new();
    out.extend_from_slice(&header);
    let mut offset = 0;
    loop {
        let end = (offset + SECRETSTREAM_CHUNK_BYTES).min(plaintext.len());
        let tag = if end >= plaintext.len() {
            SECRETSTREAM_TAG_FINAL
        } else {
            SECRETSTREAM_TAG_MESSAGE
        };
        out.extend_from_slice(&state.push(&plaintext[offset..end], tag));
        if end >= plaintext.len() {
            break;
        }
        offset = end;
    }
    out
}

pub fn decrypt_secret_stream(payload: &[u8], key: &[u8; 32]) -> Option<Vec<u8>> {
    if payload.len() < SECRETSTREAM_HEADERBYTES + SECRETSTREAM_ABYTES {
        return None;
    }
    let header: [u8; 24] = payload[..24].try_into().ok()?;
    let mut state = SecretStreamState::from_header(key, &header);
    let chunk_size = SECRETSTREAM_CHUNK_BYTES + SECRETSTREAM_ABYTES;
    let mut out = Vec::new();
    let mut saw_final = false;
    let mut offset = SECRETSTREAM_HEADERBYTES;
    while offset < payload.len() {
        if saw_final {
            return None;
        }
        let end = (offset + chunk_size).min(payload.len());
        let (pt, tag) = state.pull(&payload[offset..end])?;
        out.extend_from_slice(&pt);
        saw_final = tag == SECRETSTREAM_TAG_FINAL;
        offset = end;
    }
    if saw_final {
        Some(out)
    } else {
        None
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct XChatUrlEntity {
    pub start: usize,
    pub end: usize,
    pub url: String,
}

pub fn extract_url_entities(text: &str) -> Vec<XChatUrlEntity> {
    static URL_RE: OnceLock<Regex> = OnceLock::new();
    static TRAIL_RE: OnceLock<Regex> = OnceLock::new();
    let re = URL_RE.get_or_init(|| {
        Regex::new(
            r#"https?://[^\s<>"'`\u{3000}-\u{303F}\u{FF01}-\u{FF0F}\u{FF1A}-\u{FF20}\u{FF3B}-\u{FF40}\u{FF5B}-\u{FF65}]+"#,
        )
        .expect("valid regex")
    });
    let trail = TRAIL_RE.get_or_init(|| Regex::new(r#"[.,;:!?\]}>"']+$"#).expect("valid regex"));

    let mut out = Vec::new();
    for m in re.find_iter(text) {
        let mut url = trail.replace(m.as_str(), "").into_owned();
        while url.ends_with(')') {
            let opens = url.matches('(').count();
            let closes = url.matches(')').count();
            if closes > opens {
                url.pop();
                url = trail.replace(&url, "").into_owned();
            } else {
                break;
            }
        }
        let Ok(parsed) = url::Url::parse(&url) else {
            continue;
        };
        if parsed.scheme() != "http" && parsed.scheme() != "https" {
            continue;
        }
        let start_utf16 = text[..m.start()].encode_utf16().count();
        let len_utf16 = url.encode_utf16().count();
        out.push(XChatUrlEntity {
            start: start_utf16,
            end: start_utf16 + len_utf16,
            url,
        });
    }
    out
}

#[derive(Debug, Clone)]
pub struct XChatOutgoingUrlImage {
    pub media_hash_key: String,
    pub filesize_bytes: i64,
    pub filename: String,
    pub width: Option<i64>,
    pub height: Option<i64>,
}

#[derive(Debug, Clone)]
pub enum XChatOutgoingAttachment {
    Media {
        media_hash_key: String,
        attachment_id: String,
        media_type: i32,
        width: i64,
        height: i64,
        filesize_bytes: i64,
        filename: String,
        plaintext_sha256: Vec<u8>,
    },
    Post {
        rest_id: Option<String>,
        post_url: Option<String>,
        attachment_id: Option<String>,
    },
    Url {
        url: String,
        display_title: Option<String>,
        banner_image: Option<XChatOutgoingUrlImage>,
        favicon_image: Option<XChatOutgoingUrlImage>,
        attachment_id: Option<String>,
    },
}

#[derive(Debug, Clone)]
pub struct XChatReplyTarget {
    pub message_id: String,
    pub sequence_id: String,
    pub sender_id: Option<String>,
    pub sender_display_name: Option<String>,
    pub text: Option<String>,
}

fn write_rich_text_entities(w: &mut ThriftWriter, field_id: i16, entities: &[XChatUrlEntity]) {
    w.write_field_header(THRIFT_LIST, field_id)
        .write_list_header(THRIFT_STRUCT, entities.len());
    for e in entities {
        w.write_i32_field(1, e.start as i32)
            .write_i32_field(2, e.end as i32)
            .write_struct_field(3, |rc| {
                rc.write_struct_field(4, |_| {});
            })
            .write_stop();
    }
}

fn write_url_image(w: &mut ThriftWriter, field_id: i16, img: &XChatOutgoingUrlImage) {
    w.write_struct_field(field_id, |im| {
        im.write_string_field(1, &img.media_hash_key)
            .write_i64_field(2, img.filesize_bytes)
            .write_string_field(3, &img.filename);
        if let (Some(width), Some(height)) = (img.width, img.height) {
            im.write_struct_field(4, |d| {
                d.write_i64_field(1, width).write_i64_field(2, height);
            });
        }
    });
}

pub fn encode_plaintext_message_contents(
    text: &str,
    attachments: &[XChatOutgoingAttachment],
    reply_to: Option<&XChatReplyTarget>,
    entities: &[XChatUrlEntity],
) -> Vec<u8> {
    let mut w = ThriftWriter::new();
    w.write_struct_field(1, |outer| {
        outer.write_struct_field(1, |c| {
            c.write_string_field(1, text);
            write_rich_text_entities(c, 2, entities);
            c.write_field_header(THRIFT_LIST, 3)
                .write_list_header(THRIFT_STRUCT, attachments.len());
            for a in attachments {
                match a {
                    XChatOutgoingAttachment::Post {
                        rest_id,
                        post_url,
                        attachment_id,
                    } => {
                        c.write_struct_field(2, |p| {
                            if let Some(id) = rest_id {
                                p.write_string_field(1, id);
                            }
                            if let Some(u) = post_url {
                                p.write_string_field(2, u);
                            }
                            if let Some(aid) = attachment_id {
                                p.write_string_field(3, aid);
                            }
                        })
                        .write_stop();
                    }
                    XChatOutgoingAttachment::Url {
                        url,
                        display_title,
                        banner_image,
                        favicon_image,
                        attachment_id,
                    } => {
                        c.write_struct_field(3, |u| {
                            u.write_string_field(1, url);
                            if let Some(b) = banner_image {
                                write_url_image(u, 2, b);
                            }
                            if let Some(f) = favicon_image {
                                write_url_image(u, 3, f);
                            }
                            if let Some(t) = display_title {
                                u.write_string_field(4, t);
                            }
                            if let Some(aid) = attachment_id {
                                u.write_string_field(5, aid);
                            }
                        })
                        .write_stop();
                    }
                    XChatOutgoingAttachment::Media {
                        media_hash_key,
                        attachment_id,
                        media_type,
                        width,
                        height,
                        filesize_bytes,
                        filename,
                        plaintext_sha256,
                    } => {
                        c.write_struct_field(1, |m| {
                            m.write_string_field(1, media_hash_key)
                                .write_struct_field(2, |d| {
                                    d.write_i64_field(1, *width).write_i64_field(2, *height);
                                })
                                .write_i32_field(3, *media_type)
                                .write_i64_field(5, *filesize_bytes)
                                .write_string_field(6, filename)
                                .write_string_field(7, attachment_id)
                                .write_binary_field(11, plaintext_sha256);
                        })
                        .write_stop();
                    }
                }
            }
            if let Some(r) = reply_to {
                c.write_struct_field(4, |p| {
                    if let Some(sid) = &r.sender_id {
                        if let Ok(n) = sid.parse::<i64>() {
                            p.write_i64_field(1, n);
                        }
                    }
                    if let Some(t) = &r.text {
                        p.write_string_field(2, t);
                    }
                    if let Some(name) = &r.sender_display_name {
                        p.write_string_field(5, name);
                    }
                    p.write_string_field(6, &r.sequence_id)
                        .write_string_field(7, &r.message_id);
                });
            }
            c.write_i32_field(7, 1);
        });
    })
    .write_stop();
    w.into_bytes()
}

#[derive(Debug, Clone)]
pub struct XChatMediaAttachment {
    pub media_hash_key: String,
    pub key_index: usize,
    pub own_attachment_id: Option<String>,
    pub media_type: Option<i32>,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub filesize_bytes: Option<u64>,
    pub filename: Option<String>,
    pub plaintext_sha256: Option<Vec<u8>>,
}

#[derive(Debug, Clone)]
pub struct DecodedPlaintextContents {
    pub text: String,
    pub forwarded_text: Option<String>,
    pub links: Vec<String>,
    pub reply_sender_id: Option<String>,
    pub reply_sequence_id: Option<String>,
    pub reply_message_id: Option<String>,
    pub media_attachments: Vec<XChatMediaAttachment>,
}

pub fn decode_plaintext_message_contents(buf: &[u8]) -> Result<DecodedPlaintextContents> {
    let fields = decode_thrift_struct(buf)?;
    let inner = fields
        .get(&1)
        .and_then(ThriftValue::as_struct)
        .and_then(|f1| f1.get(&1).and_then(ThriftValue::as_struct).or(Some(f1)))
        .unwrap_or(&fields);
    let reply_preview = inner.get(&4).and_then(ThriftValue::as_struct);
    let forwarded = inner.get(&6).and_then(ThriftValue::as_struct);

    let mut links = Vec::new();
    let mut add_link = |link: Option<String>| {
        if let Some(l) = link {
            if !l.is_empty() && !links.contains(&l) {
                links.push(l);
            }
        }
    };
    let mut media_attachments = Vec::new();
    let mut key_index = 0usize;
    if let Some(list) = inner.get(&3).and_then(ThriftValue::as_list) {
        for item in list {
            let Some(att) = item.as_struct() else {
                continue;
            };
            if att.contains_key(&7) {
                continue;
            }
            if let Some(media) = att.get(&1).and_then(ThriftValue::as_struct) {
                if let Some(mhk) = media.get(&1).and_then(ThriftValue::as_str) {
                    let dims = media.get(&2).and_then(ThriftValue::as_struct);
                    media_attachments.push(XChatMediaAttachment {
                        media_hash_key: mhk,
                        key_index,
                        own_attachment_id: media.get(&7).and_then(ThriftValue::as_str),
                        media_type: media.get(&3).and_then(ThriftValue::as_i64).map(|v| v as i32),
                        width: dims
                            .and_then(|d| d.get(&1))
                            .and_then(ThriftValue::as_i64)
                            .map(|v| v as u32),
                        height: dims
                            .and_then(|d| d.get(&2))
                            .and_then(ThriftValue::as_i64)
                            .map(|v| v as u32),
                        filesize_bytes: media
                            .get(&5)
                            .and_then(ThriftValue::as_i64)
                            .map(|v| v.max(0) as u64),
                        filename: media.get(&6).and_then(ThriftValue::as_str),
                        plaintext_sha256: media
                            .get(&11)
                            .and_then(ThriftValue::as_bytes)
                            .map(|b| b.to_vec()),
                    });
                }
            }
            if let Some(post) = att.get(&2).and_then(ThriftValue::as_struct) {
                let rest_id = post.get(&1).and_then(ThriftValue::as_str);
                let post_url = post
                    .get(&2)
                    .and_then(ThriftValue::as_str)
                    .or_else(|| rest_id.map(|id| format!("https://x.com/i/status/{id}")));
                add_link(post_url);
            }
            for k in [3i16, 4i16] {
                if let Some(card) = att.get(&k).and_then(ThriftValue::as_struct) {
                    add_link(card.get(&1).and_then(ThriftValue::as_str));
                }
            }
            key_index += 1;
        }
    }

    Ok(DecodedPlaintextContents {
        text: inner
            .get(&1)
            .and_then(ThriftValue::as_str)
            .unwrap_or_default(),
        forwarded_text: forwarded
            .and_then(|f| f.get(&1))
            .and_then(ThriftValue::as_str)
            .filter(|s| !s.is_empty()),
        links,
        reply_sender_id: reply_preview.and_then(|r| {
            r.get(&1).and_then(|v| {
                v.as_i64()
                    .map(|n| n.to_string())
                    .or_else(|| v.as_str())
            })
        }),
        reply_sequence_id: reply_preview
            .and_then(|r| r.get(&6))
            .and_then(ThriftValue::as_str)
            .filter(|s| !s.is_empty()),
        reply_message_id: reply_preview
            .and_then(|r| r.get(&7))
            .and_then(ThriftValue::as_str)
            .filter(|s| !s.is_empty()),
        media_attachments,
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct XChatReactionContents {
    pub target_sequence_id: String,
    pub emoji: String,
    pub is_removal: bool,
}

pub fn encode_reaction_contents(r: &XChatReactionContents) -> Vec<u8> {
    let mut w = ThriftWriter::new();
    w.write_struct_field(1, |u| {
        u.write_struct_field(if r.is_removal { 3 } else { 2 }, |f| {
            f.write_string_field(1, &r.target_sequence_id)
                .write_string_field(2, &r.emoji);
        });
    })
    .write_stop();
    w.into_bytes()
}

pub fn decode_reaction_contents(buf: &[u8]) -> Option<XChatReactionContents> {
    let fields = decode_thrift_struct(buf).ok()?;
    let union = fields.get(&1)?.as_struct()?;
    for (fid, is_removal) in [(2i16, false), (3i16, true)] {
        if let Some(r) = union.get(&fid).and_then(ThriftValue::as_struct) {
            if let (Some(seq), Some(emoji)) = (
                r.get(&1).and_then(ThriftValue::as_str),
                r.get(&2).and_then(ThriftValue::as_str),
            ) {
                return Some(XChatReactionContents {
                    target_sequence_id: seq,
                    emoji,
                    is_removal,
                });
            }
        }
    }
    None
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct XChatEditContents {
    pub target_sequence_id: Option<String>,
    pub target_message_id: Option<String>,
    pub updated_text: String,
}

pub fn encode_edit_contents(e: &XChatEditContents) -> Vec<u8> {
    let entities = extract_url_entities(&e.updated_text);
    let mut w = ThriftWriter::new();
    w.write_struct_field(1, |u| {
        u.write_struct_field(4, |f| {
            if let Some(seq) = &e.target_sequence_id {
                f.write_string_field(1, seq);
            }
            f.write_string_field(2, &e.updated_text);
            if !entities.is_empty() {
                write_rich_text_entities(f, 3, &entities);
            }
            if let Some(mid) = &e.target_message_id {
                f.write_string_field(4, mid);
            }
        });
    })
    .write_stop();
    w.into_bytes()
}

pub fn decode_edit_contents(buf: &[u8]) -> Option<XChatEditContents> {
    let fields = decode_thrift_struct(buf).ok()?;
    let edit = fields.get(&1)?.as_struct()?.get(&4)?.as_struct()?;
    let target_sequence_id = edit
        .get(&1)
        .and_then(ThriftValue::as_str)
        .filter(|s| !s.is_empty());
    let target_message_id = edit
        .get(&4)
        .and_then(ThriftValue::as_str)
        .filter(|s| !s.is_empty());
    let updated_text = edit.get(&2).and_then(ThriftValue::as_str)?;
    if target_sequence_id.is_none() && target_message_id.is_none() {
        return None;
    }
    Some(XChatEditContents {
        target_sequence_id,
        target_message_id,
        updated_text,
    })
}

pub fn build_franking_data(
    plaintext_contents: &[u8],
    c_key: &[u8; 32],
    message_id: &str,
    conversation_id: &str,
) -> Result<(Vec<u8>, Vec<u8>)> {
    let mut nonce = [0u8; 32];
    rand::rngs::OsRng.fill_bytes(&mut nonce);
    let conv_bytes = conversation_id.as_bytes();
    let mut inner_hasher = Sha256::new();
    inner_hasher.update(plaintext_contents);
    let inner_digest = inner_hasher.finalize();

    let mut h = Sha256::new();
    h.update(b"xchat-franking");
    h.update(inner_digest);
    h.update([0u8; 4]);
    h.update(nonce);
    h.update(message_id.as_bytes());
    h.update((conv_bytes.len() as i32).to_be_bytes());
    h.update(conv_bytes);
    let franking_tag = h.finalize().to_vec();
    let encrypted_nonce = encrypt_with_secretbox(&nonce, c_key)?;
    Ok((franking_tag, encrypted_nonce))
}

pub fn encode_message_create_event(
    encrypted_contents: &[u8],
    conversation_key_version: &str,
    franking: Option<(&[u8], &[u8])>,
    should_notify: bool,
) -> String {
    let mut w = ThriftWriter::new();
    w.write_binary_field(100, encrypted_contents)
        .write_string_field(101, conversation_key_version)
        .write_bool_field(102, should_notify)
        .write_bool_field(105, false)
        .write_i32_field(106, 1);
    if let Some((tag, enc_nonce)) = franking {
        w.write_struct_field(108, |fw| {
            fw.write_binary_field(1, tag)
                .write_binary_field(2, enc_nonce);
        });
    }
    w.write_i16_field(112, 1).write_stop();
    base64::engine::general_purpose::STANDARD.encode(w.into_bytes())
}

/// Encode an unencrypted XChat `MessageCreateEvent` (omitting `conversation_key_version`,
/// `franking_data`, and `contents_encryption_version`), where field 100 directly carries the
/// plaintext Thrift `MessageEntryHolder`.
pub fn encode_unencrypted_message_create_event(
    plaintext_contents: &[u8],
    should_notify: bool,
) -> String {
    let mut w = ThriftWriter::new();
    w.write_binary_field(100, plaintext_contents)
        .write_bool_field(102, should_notify)
        .write_stop();
    base64::engine::general_purpose::STANDARD.encode(w.into_bytes())
}

pub fn sign_and_encode_message_event_signature(
    message_id: &str,
    sender_user_id: &str,
    conversation_id: &str,
    conversation_key_version: &str,
    encrypted_contents: &[u8],
    public_key_version: &str,
    signing_key: &SecretKey,
) -> String {
    let payload = [
        "MessageCreateEvent",
        message_id,
        sender_user_id,
        conversation_id,
        conversation_key_version,
        &to_base64_no_pad(encrypted_contents),
    ]
    .join(",");
    let sk = SigningKey::from(signing_key);
    let sig: Signature = sk.sign(payload.as_bytes());
    let sig_b64 = to_base64_no_pad(&sig.to_bytes());

    let mut w = ThriftWriter::new();
    w.write_string_field(1, &sig_b64)
        .write_string_field(2, public_key_version)
        .write_string_field(3, "7")
        .write_field_header(THRIFT_LIST, 5)
        .write_list_header(THRIFT_STRUCT, 1)
        .write_string_field(1, sender_user_id)
        .write_string_field(2, public_key_version)
        .write_stop()
        .write_stop();
    base64::engine::general_purpose::STANDARD.encode(w.into_bytes())
}

pub type KeyChangeEntry = (String, String, Option<String>);
pub type KeyChangePayload = (String, Vec<KeyChangeEntry>);

#[derive(Debug, Clone)]
pub struct DecodedXChatEvent {
    pub sequence_id: String,
    pub message_id: String,
    pub sender_id: String,
    pub conversation_id: String,
    pub conversation_token: Option<String>,
    pub timestamp_ms: i64,
    pub signature_public_key_version: Option<String>,
    pub encrypted_contents: Option<Vec<u8>>,
    pub conversation_key_version: Option<String>,
    pub contents_encryption_version: i32,
    pub key_change: Option<KeyChangePayload>,
    /// The event detail is a `MessageCreateEvent`; its contents are missing or
    /// undecryptable only for now, so the event may be retried instead of dropped.
    pub is_message_create: bool,
}

pub fn decode_xchat_encoded_event(encoded_b64: &str) -> Option<DecodedXChatEvent> {
    let raw = base64::engine::general_purpose::STANDARD
        .decode(encoded_b64)
        .ok()?;
    let fields = decode_thrift_struct(&raw).ok()?;
    let sequence_id = fields
        .get(&1)
        .and_then(ThriftValue::as_str)
        .unwrap_or_default();
    let message_id = fields
        .get(&2)
        .and_then(ThriftValue::as_str)
        .unwrap_or_else(|| sequence_id.clone());
    let sender_id = fields
        .get(&3)
        .and_then(ThriftValue::as_str)
        .unwrap_or_default();
    let conversation_id = fields
        .get(&4)
        .and_then(ThriftValue::as_str)
        .unwrap_or_default();
    let conversation_token = fields.get(&5).and_then(ThriftValue::as_str);
    let timestamp_ms = fields
        .get(&6)
        .and_then(ThriftValue::as_str)
        .and_then(|s| s.parse::<i64>().ok())
        .unwrap_or(0);
    let signature_public_key_version = fields
        .get(&9)
        .and_then(ThriftValue::as_struct)
        .and_then(|s| s.get(&2))
        .and_then(ThriftValue::as_str);

    let payload = fields.get(&7).and_then(ThriftValue::as_struct);
    let create = payload.and_then(|p| p.get(&1)).and_then(ThriftValue::as_struct);
    let encrypted_contents = create
        .and_then(|c| c.get(&100))
        .and_then(ThriftValue::as_bytes)
        .map(|b| b.to_vec());
    let conversation_key_version = create
        .and_then(|c| c.get(&101))
        .and_then(ThriftValue::as_str);
    let contents_encryption_version = create
        .and_then(|c| c.get(&112))
        .and_then(ThriftValue::as_i64)
        .unwrap_or(0) as i32;

    let key_change = payload
        .and_then(|p| p.get(&3))
        .and_then(ThriftValue::as_struct)
        .and_then(|kc| {
            let ver = kc.get(&1).and_then(ThriftValue::as_str)?;
            let mut entries = Vec::new();
            if let Some(list) = kc.get(&2).and_then(ThriftValue::as_list) {
                for item in list {
                    if let Some(m) = item.as_struct() {
                        if let (Some(uid), Some(ek)) = (
                            m.get(&1).and_then(ThriftValue::as_str),
                            m.get(&2).and_then(ThriftValue::as_str),
                        ) {
                            entries.push((uid, ek, m.get(&3).and_then(ThriftValue::as_str)));
                        }
                    }
                }
            }
            Some((ver, entries))
        });

    Some(DecodedXChatEvent {
        sequence_id,
        message_id,
        sender_id,
        conversation_id,
        conversation_token,
        timestamp_ms,
        signature_public_key_version,
        encrypted_contents,
        conversation_key_version,
        contents_encryption_version,
        key_change,
        is_message_create: create.is_some(),
    })
}

pub fn is_private_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_private_ipv4(v4),
        IpAddr::V6(v6) => {
            if v6.is_unspecified() || v6.is_loopback() {
                return true;
            }
            if let Some(v4) = v6.to_ipv4_mapped() {
                return is_private_ipv4(v4);
            }
            let seg0 = v6.segments()[0];
            (seg0 & 0xfe00) == 0xfc00 || (seg0 & 0xffc0) == 0xfe80 || (seg0 & 0xff00) == 0xff00
        }
    }
}

fn is_private_ipv4(ip: Ipv4Addr) -> bool {
    let [a, b, _, _] = ip.octets();
    a == 0
        || a == 10
        || (a == 100 && (64..=127).contains(&b))
        || a == 127
        || (a == 169 && b == 254)
        || (a == 172 && (16..=31).contains(&b))
        || (a == 192 && b == 168)
        || a >= 224
}

pub fn is_private_or_local_host(hostname: &str) -> bool {
    let h = hostname
        .trim()
        .trim_matches(|c| c == '[' || c == ']')
        .trim_end_matches('.')
        .to_ascii_lowercase();
    if h.is_empty()
        || h == "localhost"
        || h.ends_with(".localhost")
        || h.ends_with(".local")
        || h.ends_with(".internal")
    {
        return true;
    }
    if let Ok(ip) = h.parse::<IpAddr>() {
        return is_private_ip(ip);
    }
    false
}

pub fn sniff_media_mime(data: &[u8], filename: Option<&str>) -> String {
    if data.starts_with(&[0xFF, 0xD8, 0xFF]) {
        return "image/jpeg".to_string();
    }
    if data.starts_with(&[0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A]) {
        return "image/png".to_string();
    }
    if data.starts_with(b"GIF87a") || data.starts_with(b"GIF89a") {
        return "image/gif".to_string();
    }
    if data.len() >= 12 && &data[0..4] == b"RIFF" && &data[8..12] == b"WEBP" {
        return "image/webp".to_string();
    }
    if data.len() >= 12 && &data[4..8] == b"ftyp" {
        return match &data[8..12] {
            b"heic" | b"heix" | b"hevc" | b"mif1" | b"msf1" => "image/heic".to_string(),
            b"avif" | b"avis" => "image/avif".to_string(),
            b"qt  " => "video/quicktime".to_string(),
            _ => "video/mp4".to_string(),
        };
    }
    filename
        .and_then(|f| mime_guess::from_path(f).first_raw())
        .unwrap_or("application/octet-stream")
        .to_string()
}

pub fn probe_image_size(data: &[u8]) -> Option<(u32, u32)> {
    imagesize::blob_size(data)
        .ok()
        .map(|s| (s.width as u32, s.height as u32))
}

/// Delete cached media older than `max_age`; returns how many files went away.
/// Only files named by a media token are touched, so anything else an operator
/// put in the directory is left alone.
pub async fn prune_xchat_media(cache_dir: &Path, max_age: std::time::Duration) -> usize {
    let Ok(mut entries) = tokio::fs::read_dir(cache_dir).await else {
        return 0;
    };
    let now = std::time::SystemTime::now();
    let mut removed = 0;
    while let Ok(Some(entry)) = entries.next_entry().await {
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        if name.len() != 32 || !name.bytes().all(|b| b.is_ascii_hexdigit()) {
            continue;
        }
        let Ok(meta) = entry.metadata().await else {
            continue;
        };
        let Ok(modified) = meta.modified() else {
            continue;
        };
        let old = now
            .duration_since(modified)
            .is_ok_and(|age| age > max_age);
        if old && tokio::fs::remove_file(entry.path()).await.is_ok() {
            removed += 1;
        }
    }
    removed
}

pub async fn store_xchat_media(cache_dir: &Path, data: &[u8]) -> Result<String> {
    tokio::fs::create_dir_all(cache_dir).await?;
    let mut raw = [0u8; 16];
    rand::rngs::OsRng.fill_bytes(&mut raw);
    let token = hex::encode(raw);
    tokio::fs::write(cache_dir.join(&token), data).await?;
    Ok(token)
}

import crypto from 'node:crypto';
import sodium from 'libsodium-wrappers';

const subtle = crypto.webcrypto.subtle;

// ============================================================================
// Pure TypeScript NaCl crypto_secretbox (XSalsa20-Poly1305)
// Reference: DJB NaCl / TweetNaCl specification
// ============================================================================

const SIGMA = new Uint8Array([
  101, 120, 112, 97, 110, 100, 32, 51,
  50, 45, 98, 121, 116, 101, 32, 107,
]); // "expand 32-byte k"

const rotl32 = (v: number, c: number): number => ((v << c) | (v >>> (32 - c))) >>> 0;

const readU32LE = (b: Uint8Array, o: number): number =>
  (b[o] | (b[o + 1] << 8) | (b[o + 2] << 16) | (b[o + 3] << 24)) >>> 0;

const writeU32LE = (b: Uint8Array, o: number, v: number): void => {
  b[o] = v & 0xff;
  b[o + 1] = (v >>> 8) & 0xff;
  b[o + 2] = (v >>> 16) & 0xff;
  b[o + 3] = (v >>> 24) & 0xff;
};

const salsa20Core = (out: Uint8Array, input: Uint8Array, key: Uint8Array, c: Uint8Array, hsalsa: boolean): void => {
  const j0 = readU32LE(c, 0);
  const j1 = readU32LE(key, 0);
  const j2 = readU32LE(key, 4);
  const j3 = readU32LE(key, 8);
  const j4 = readU32LE(key, 12);
  const j5 = readU32LE(c, 4);
  const j6 = readU32LE(input, 0);
  const j7 = readU32LE(input, 4);
  const j8 = readU32LE(input, 8);
  const j9 = readU32LE(input, 12);
  const j10 = readU32LE(c, 8);
  const j11 = readU32LE(key, 16);
  const j12 = readU32LE(key, 20);
  const j13 = readU32LE(key, 24);
  const j14 = readU32LE(key, 28);
  const j15 = readU32LE(c, 12);

  let x0 = j0, x1 = j1, x2 = j2, x3 = j3;
  let x4 = j4, x5 = j5, x6 = j6, x7 = j7;
  let x8 = j8, x9 = j9, x10 = j10, x11 = j11;
  let x12 = j12, x13 = j13, x14 = j14, x15 = j15;

  for (let i = 0; i < 20; i += 2) {
    x4 ^= rotl32((x0 + x12) >>> 0, 7);
    x8 ^= rotl32((x4 + x0) >>> 0, 9);
    x12 ^= rotl32((x8 + x4) >>> 0, 13);
    x0 ^= rotl32((x12 + x8) >>> 0, 18);

    x9 ^= rotl32((x5 + x1) >>> 0, 7);
    x13 ^= rotl32((x9 + x5) >>> 0, 9);
    x1 ^= rotl32((x13 + x9) >>> 0, 13);
    x5 ^= rotl32((x1 + x13) >>> 0, 18);

    x14 ^= rotl32((x10 + x6) >>> 0, 7);
    x2 ^= rotl32((x14 + x10) >>> 0, 9);
    x6 ^= rotl32((x2 + x14) >>> 0, 13);
    x10 ^= rotl32((x6 + x2) >>> 0, 18);

    x3 ^= rotl32((x15 + x11) >>> 0, 7);
    x7 ^= rotl32((x3 + x15) >>> 0, 9);
    x11 ^= rotl32((x7 + x3) >>> 0, 13);
    x15 ^= rotl32((x11 + x7) >>> 0, 18);

    x1 ^= rotl32((x0 + x3) >>> 0, 7);
    x2 ^= rotl32((x1 + x0) >>> 0, 9);
    x3 ^= rotl32((x2 + x1) >>> 0, 13);
    x0 ^= rotl32((x3 + x2) >>> 0, 18);

    x6 ^= rotl32((x5 + x4) >>> 0, 7);
    x7 ^= rotl32((x6 + x5) >>> 0, 9);
    x4 ^= rotl32((x7 + x6) >>> 0, 13);
    x5 ^= rotl32((x4 + x7) >>> 0, 18);

    x11 ^= rotl32((x10 + x9) >>> 0, 7);
    x8 ^= rotl32((x11 + x10) >>> 0, 9);
    x9 ^= rotl32((x8 + x11) >>> 0, 13);
    x10 ^= rotl32((x9 + x8) >>> 0, 18);

    x12 ^= rotl32((x15 + x14) >>> 0, 7);
    x13 ^= rotl32((x12 + x15) >>> 0, 9);
    x14 ^= rotl32((x13 + x12) >>> 0, 13);
    x15 ^= rotl32((x14 + x13) >>> 0, 18);
  }

  if (hsalsa) {
    writeU32LE(out, 0, x0);
    writeU32LE(out, 4, x5);
    writeU32LE(out, 8, x10);
    writeU32LE(out, 12, x15);
    writeU32LE(out, 16, x6);
    writeU32LE(out, 20, x7);
    writeU32LE(out, 24, x8);
    writeU32LE(out, 28, x9);
  } else {
    writeU32LE(out, 0, (x0 + j0) >>> 0);
    writeU32LE(out, 4, (x1 + j1) >>> 0);
    writeU32LE(out, 8, (x2 + j2) >>> 0);
    writeU32LE(out, 12, (x3 + j3) >>> 0);
    writeU32LE(out, 16, (x4 + j4) >>> 0);
    writeU32LE(out, 20, (x5 + j5) >>> 0);
    writeU32LE(out, 24, (x6 + j6) >>> 0);
    writeU32LE(out, 28, (x7 + j7) >>> 0);
    writeU32LE(out, 32, (x8 + j8) >>> 0);
    writeU32LE(out, 36, (x9 + j9) >>> 0);
    writeU32LE(out, 40, (x10 + j10) >>> 0);
    writeU32LE(out, 44, (x11 + j11) >>> 0);
    writeU32LE(out, 48, (x12 + j12) >>> 0);
    writeU32LE(out, 52, (x13 + j13) >>> 0);
    writeU32LE(out, 56, (x14 + j14) >>> 0);
    writeU32LE(out, 60, (x15 + j15) >>> 0);
  }
};

const xsalsa20Xor = (out: Uint8Array, input: Uint8Array, nonce: Uint8Array, key: Uint8Array): void => {
  const subkey = new Uint8Array(32);
  salsa20Core(subkey, nonce.subarray(0, 16), key, SIGMA, true);

  const counter = new Uint8Array(16);
  counter.set(nonce.subarray(16, 24), 0);

  const block = new Uint8Array(64);
  let offset = 0;
  let remaining = input.length;
  while (remaining > 0) {
    salsa20Core(block, counter, subkey, SIGMA, false);
    const take = Math.min(64, remaining);
    for (let i = 0; i < take; i++) {
      out[offset + i] = input[offset + i] ^ block[i];
    }
    offset += take;
    remaining -= take;
    // Increment 64-bit little-endian block counter at bytes 8..15
    let carry = 1;
    for (let i = 8; i < 16; i++) {
      carry += counter[i];
      counter[i] = carry & 0xff;
      carry >>>= 8;
    }
  }
};

const poly1305Mac = (msg: Uint8Array, key: Uint8Array): Uint8Array => {
  const P = (1n << 130n) - 5n;

  // Clamp r (first 16 bytes, little-endian)
  const rBytes = new Uint8Array(16);
  rBytes.set(key.subarray(0, 16));
  rBytes[3] &= 15;
  rBytes[7] &= 15;
  rBytes[11] &= 15;
  rBytes[15] &= 15;
  rBytes[4] &= 252;
  rBytes[8] &= 252;
  rBytes[12] &= 252;

  let r = 0n;
  for (let i = 15; i >= 0; i--) r = (r << 8n) | BigInt(rBytes[i]);

  let s = 0n;
  for (let i = 31; i >= 16; i--) s = (s << 8n) | BigInt(key[i]);

  let acc = 0n;
  for (let offset = 0; offset < msg.length; offset += 16) {
    const chunkLen = Math.min(16, msg.length - offset);
    let n = 1n;
    for (let i = chunkLen - 1; i >= 0; i--) {
      n = (n << 8n) | BigInt(msg[offset + i]);
    }
    acc = ((acc + n) * r) % P;
  }

  acc = (acc + s) & ((1n << 128n) - 1n);
  const tag = new Uint8Array(16);
  for (let i = 0; i < 16; i++) {
    tag[i] = Number((acc >> BigInt(i * 8)) & 0xffn);
  }
  return tag;
};

/** NaCl crypto_secretbox_easy: returns [16-byte tag || ciphertext] */
export const secretboxEasy = (plaintext: Uint8Array, nonce: Uint8Array, key: Uint8Array): Buffer => {
  if (nonce.length !== 24) throw new Error(`Invalid secretbox nonce length: ${nonce.length}`);
  if (key.length !== 32) throw new Error(`Invalid secretbox key length: ${key.length}`);

  const padded = new Uint8Array(32 + plaintext.length);
  padded.set(plaintext, 32);
  const out = new Uint8Array(padded.length);
  xsalsa20Xor(out, padded, nonce, key);

  const polyKey = out.subarray(0, 32);
  const cipher = out.subarray(32);
  const tag = poly1305Mac(cipher, polyKey);

  const result = Buffer.allocUnsafe(16 + cipher.length);
  result.set(tag, 0);
  result.set(cipher, 16);
  return result;
};

/** NaCl crypto_secretbox_open_easy: takes [16-byte tag || ciphertext], returns plaintext or null */
export const secretboxOpenEasy = (boxed: Uint8Array, nonce: Uint8Array, key: Uint8Array): Buffer | null => {
  if (nonce.length !== 24 || key.length !== 32 || boxed.length < 16) return null;

  const padded = new Uint8Array(32 + boxed.length - 16);
  padded.set(boxed.subarray(16), 32);

  // First 32 bytes of keystream are Poly1305 one-time key
  const zeros32 = new Uint8Array(32);
  const polyKey = new Uint8Array(32);
  xsalsa20Xor(polyKey, zeros32, nonce, key);

  const expectedTag = poly1305Mac(boxed.subarray(16), polyKey);
  const actualTag = boxed.subarray(0, 16);
  if (!crypto.timingSafeEqual(expectedTag, actualTag)) {
    return null;
  }

  const out = new Uint8Array(padded.length);
  xsalsa20Xor(out, padded, nonce, key);
  return Buffer.from(out.subarray(32));
};

// ============================================================================
// Minimal Apache Thrift Binary Protocol encoder / decoder
// ============================================================================

export const THRIFT_BOOL = 2;
export const THRIFT_BYTE = 3;
export const THRIFT_DOUBLE = 4;
export const THRIFT_I16 = 6;
export const THRIFT_I32 = 8;
export const THRIFT_I64 = 10;
export const THRIFT_STRING = 11;
export const THRIFT_STRUCT = 12;
export const THRIFT_MAP = 13;
export const THRIFT_SET = 14;
export const THRIFT_LIST = 15;

export class ThriftWriter {
  private chunks: Buffer[] = [];

  public writeByte(v: number): this {
    const b = Buffer.allocUnsafe(1);
    b[0] = v & 0xff;
    this.chunks.push(b);
    return this;
  }

  public writeI16(v: number): this {
    const b = Buffer.allocUnsafe(2);
    b.writeInt16BE(v, 0);
    this.chunks.push(b);
    return this;
  }

  public writeI32(v: number): this {
    const b = Buffer.allocUnsafe(4);
    b.writeInt32BE(v, 0);
    this.chunks.push(b);
    return this;
  }

  public writeI64(v: bigint | number): this {
    const b = Buffer.allocUnsafe(8);
    b.writeBigInt64BE(BigInt(v), 0);
    this.chunks.push(b);
    return this;
  }

  public writeFieldHeader(type: number, id: number): this {
    return this.writeByte(type).writeI16(id);
  }

  public writeBoolField(id: number, v: boolean): this {
    return this.writeFieldHeader(THRIFT_BOOL, id).writeByte(v ? 1 : 0);
  }

  public writeI16Field(id: number, v: number): this {
    return this.writeFieldHeader(THRIFT_I16, id).writeI16(v);
  }

  public writeI32Field(id: number, v: number): this {
    return this.writeFieldHeader(THRIFT_I32, id).writeI32(v);
  }

  public writeI64Field(id: number, v: bigint | number): this {
    return this.writeFieldHeader(THRIFT_I64, id).writeI64(v);
  }

  public writeStringField(id: number, v: string): this {
    const raw = Buffer.from(v, 'utf8');
    return this.writeBinaryField(id, raw);
  }

  public writeBinaryField(id: number, v: Uint8Array): this {
    this.writeFieldHeader(THRIFT_STRING, id).writeI32(v.length);
    this.chunks.push(Buffer.from(v));
    return this;
  }

  public writeStructField(id: number, writerFn: (w: ThriftWriter) => void): this {
    this.writeFieldHeader(THRIFT_STRUCT, id);
    writerFn(this);
    this.writeStop();
    return this;
  }

  public writeListHeader(elemType: number, length: number): this {
    return this.writeByte(elemType).writeI32(length);
  }

  public writeStop(): this {
    return this.writeByte(0);
  }

  public toBuffer(): Buffer {
    return Buffer.concat(this.chunks);
  }
}

export type ThriftStructMap = Record<number, any>;

export const decodeThriftStruct = (buf: Buffer, start = 0): { fields: ThriftStructMap; end: number } => {
  let pos = start;
  const fields: ThriftStructMap = {};

  const readByte = () => buf[pos++];
  const readI16 = () => {
    const v = buf.readInt16BE(pos);
    pos += 2;
    return v;
  };
  const readI32 = () => {
    const v = buf.readInt32BE(pos);
    pos += 4;
    return v;
  };
  const readI64 = () => {
    const v = buf.readBigInt64BE(pos);
    pos += 8;
    return v;
  };

  const readValue = (t: number): any => {
    switch (t) {
      case THRIFT_BOOL:
        return readByte() !== 0;
      case THRIFT_BYTE:
        return buf.readInt8(pos++);
      case THRIFT_DOUBLE: {
        const v = buf.readDoubleBE(pos);
        pos += 8;
        return v;
      }
      case THRIFT_I16:
        return readI16();
      case THRIFT_I32:
        return readI32();
      case THRIFT_I64:
        return readI64();
      case THRIFT_STRING: {
        const len = readI32();
        const slice = Buffer.from(buf.subarray(pos, pos + len));
        pos += len;
        return slice;
      }
      case THRIFT_STRUCT: {
        const sub = decodeThriftStruct(buf, pos);
        pos = sub.end;
        return sub.fields;
      }
      case THRIFT_MAP: {
        const kt = readByte();
        const vt = readByte();
        const size = readI32();
        const m = new Map<any, any>();
        for (let i = 0; i < size; i++) {
          m.set(readValue(kt), readValue(vt));
        }
        return m;
      }
      case THRIFT_SET:
      case THRIFT_LIST: {
        const et = readByte();
        const size = readI32();
        const arr = [];
        for (let i = 0; i < size; i++) {
          arr.push(readValue(et));
        }
        return arr;
      }
      default:
        throw new Error(`Unsupported Thrift field type ${t} at offset ${pos}`);
    }
  };

  while (pos < buf.length) {
    const fieldType = readByte();
    if (fieldType === 0) break;
    const fieldId = readI16();
    fields[fieldId] = readValue(fieldType);
  }

  return { fields, end: pos };
};

export const thriftStr = (v: unknown): string | undefined => {
  if (Buffer.isBuffer(v)) return v.toString('utf8');
  if (typeof v === 'string') return v;
  return undefined;
};

// ============================================================================
// XChat Crypto Primitives (P-256 ECDH / ECDSA + HKDF + SecretBox + Franking)
// ============================================================================

const toBase64Url = (buf: Uint8Array): string =>
  Buffer.from(buf).toString('base64').replace(/\+/g, '-').replace(/\//g, '_').replace(/=+$/, '');

export const toBase64NoPad = (buf: Uint8Array): string =>
  Buffer.from(buf).toString('base64').replace(/=+$/, '');

const parseKeyBytes = (input: string): Buffer => {
  const trimmed = input.trim();
  if (/^[0-9a-fA-F]{64}$/.test(trimmed)) {
    return Buffer.from(trimmed, 'hex');
  }
  const normalized = trimmed.replace(/-/g, '+').replace(/_/g, '/');
  return Buffer.from(normalized, 'base64');
};

/**
 * Import a P-256 private key from raw 32-byte scalar (hex/base64), PKCS#8 PEM/DER, or JWK JSON.
 */
export const importP256PrivateKey = async (
  rawInput: string,
  usage: 'ECDH' | 'ECDSA',
): Promise<crypto.webcrypto.CryptoKey> => {
  const trimmed = rawInput.trim();
  const algorithm = { name: usage, namedCurve: 'P-256' };
  const keyUsages: crypto.webcrypto.KeyUsage[] = usage === 'ECDH' ? ['deriveBits'] : ['sign'];

  if (trimmed.startsWith('{')) {
    const jwk = JSON.parse(trimmed);
    return await subtle.importKey('jwk', { ...jwk, kty: 'EC', crv: 'P-256', ext: true }, algorithm, true, keyUsages);
  }

  if (trimmed.includes('BEGIN PRIVATE KEY')) {
    const b64 = trimmed
      .replace(/-----BEGIN PRIVATE KEY-----/g, '')
      .replace(/-----END PRIVATE KEY-----/g, '')
      .replace(/\s+/g, '');
    return await subtle.importKey('pkcs8', Buffer.from(b64, 'base64'), algorithm, true, keyUsages);
  }

  const raw = parseKeyBytes(trimmed);
  if (raw.length === 32) {
    const ecdh = crypto.createECDH('prime256v1');
    ecdh.setPrivateKey(raw);
    const pubUncompressed = ecdh.getPublicKey(); // 65 bytes: 0x04 || x(32) || y(32)
    const jwk: crypto.webcrypto.JsonWebKey = {
      kty: 'EC',
      crv: 'P-256',
      d: toBase64Url(raw),
      x: toBase64Url(pubUncompressed.subarray(1, 33)),
      y: toBase64Url(pubUncompressed.subarray(33, 65)),
      ext: true,
    };
    return await subtle.importKey('jwk', jwk, algorithm, true, keyUsages);
  }

  // Fallback: attempt PKCS#8 DER
  return await subtle.importKey('pkcs8', new Uint8Array(raw), algorithm, true, keyUsages);
};

/**
 * Unwrap a P-256 ECIES encrypted conversation key (cKey) from a KeyChange event.
 * Format (version byte 0x04): [65-byte uncompressed ephemeral P-256 pubkey || AES-128-GCM ciphertext+tag]
 */
export const unwrapConversationKey = async (
  encryptedKeyBytes: Uint8Array,
  identityPrivateKey: crypto.webcrypto.CryptoKey,
): Promise<Buffer | null> => {
  if (encryptedKeyBytes.length <= 65 || encryptedKeyBytes[0] !== 0x04) {
    return null;
  }

  const ephemeralPubRaw = Buffer.from(encryptedKeyBytes.subarray(0, 65));
  const ciphertext = Buffer.from(encryptedKeyBytes.subarray(65));

  const ephemeralPubKey = await subtle.importKey(
    'raw',
    ephemeralPubRaw,
    { name: 'ECDH', namedCurve: 'P-256' },
    true,
    [],
  );

  const sharedBits = await subtle.deriveBits(
    { name: 'ECDH', public: ephemeralPubKey },
    identityPrivateKey,
    256,
  );

  const kdfInput = Buffer.concat([
    Buffer.from(sharedBits),
    Buffer.from([0, 0, 0, 1]),
    Buffer.from(ephemeralPubRaw),
  ]);
  const derived = crypto.createHash('sha256').update(kdfInput).digest();
  const aesKeyBytes = derived.subarray(0, 16);
  const iv = derived.subarray(16, 32);

  const aesKey = await subtle.importKey('raw', Buffer.from(aesKeyBytes), { name: 'AES-GCM' }, false, ['decrypt']);
  const plaintext = await subtle.decrypt({ name: 'AES-GCM', iv: Buffer.from(iv) }, aesKey, ciphertext);
  return Buffer.from(plaintext);
};

/** Derive per-message 32-byte SecretBox key using HKDF-SHA256 */
export const deriveMessageKey = (cKey: Uint8Array, senderId: string, messageId: string): Buffer => {
  const derived = crypto.hkdfSync(
    'sha256',
    Buffer.from(cKey),
    Buffer.from('xchat-message-key', 'utf8'),
    Buffer.from(`${senderId}:${messageId}`, 'utf8'),
    32,
  );
  return Buffer.from(derived);
};

/** Encrypt bytes with random 24-byte nonce prepended: [24-byte nonce || 16-byte MAC || ciphertext] */
export const encryptWithSecretBox = (plaintext: Uint8Array, key: Uint8Array): Buffer => {
  const nonce = crypto.randomBytes(24);
  const boxed = secretboxEasy(plaintext, nonce, key);
  return Buffer.concat([nonce, boxed]);
};

/** Decrypt bytes formatted as [24-byte nonce || 16-byte MAC || ciphertext] */
export const decryptWithSecretBox = (payload: Uint8Array, key: Uint8Array): Buffer | null => {
  if (payload.length < 40) return null;
  const nonce = payload.subarray(0, 24);
  const boxed = payload.subarray(24);
  return secretboxOpenEasy(boxed, nonce, key);
};

/** A media file that was already encrypted and uploaded, to be attached to an outgoing message */
export interface XChatOutgoingMediaAttachment {
  mediaHashKey: string;
  attachmentId: string;
  mediaType: number;
  width: number;
  height: number;
  /** Size of the encrypted file as uploaded, which is what X's own SDK puts in this field */
  filesizeBytes: number;
  filename: string;
  plaintextSha256: Buffer;
}

/** Serialize plaintext MessageContents Thrift struct for a message with text and, optionally, media */
/** What a reply says about the message it answers (ReplyingToPreview in thrift/product.thrift) */
export interface XChatReplyTarget {
  messageId: string;
  sequenceId: string;
  senderId?: string;
  senderDisplayName?: string;
  text?: string;
}

export const encodePlaintextMessageContents = (
  text: string,
  attachments: XChatOutgoingMediaAttachment[] = [],
  replyTo?: XChatReplyTarget,
): Buffer => {
  const w = new ThriftWriter();
  w.writeStructField(1, (outer) => {
    outer.writeStructField(1, (contents) => {
      contents.writeStringField(1, text);
      contents.writeFieldHeader(THRIFT_LIST, 2);
      contents.writeListHeader(THRIFT_STRUCT, 0);
      contents.writeFieldHeader(THRIFT_LIST, 3);
      contents.writeListHeader(THRIFT_STRUCT, attachments.length);
      for (const attachment of attachments) {
        // List element: MessageAttachment union, field 1 = MediaAttachment
        contents.writeStructField(1, (media) => {
          media.writeStringField(1, attachment.mediaHashKey);
          media.writeStructField(2, (dimensions) => {
            dimensions.writeI64Field(1, attachment.width);
            dimensions.writeI64Field(2, attachment.height);
          });
          media.writeI32Field(3, attachment.mediaType);
          media.writeI64Field(5, attachment.filesizeBytes);
          media.writeStringField(6, attachment.filename);
          media.writeStringField(7, attachment.attachmentId);
          media.writeBinaryField(11, attachment.plaintextSha256);
        });
        contents.writeStop();
      }
      if (replyTo) {
        // MessageContents field 4 = ReplyingToPreview: the ids place the reply, the rest is the quote shown above it
        contents.writeStructField(4, (preview) => {
          if (replyTo.senderId && /^\d+$/.test(replyTo.senderId)) preview.writeI64Field(1, BigInt(replyTo.senderId));
          if (replyTo.text) preview.writeStringField(2, replyTo.text);
          if (replyTo.senderDisplayName) preview.writeStringField(5, replyTo.senderDisplayName);
          preview.writeStringField(6, replyTo.sequenceId);
          preview.writeStringField(7, replyTo.messageId);
        });
      }
      contents.writeI32Field(7, 1);
    });
  });
  w.writeStop();
  return w.toBuffer();
};

/** MediaType enum of MediaAttachment.type (thrift/product.thrift in xdevplatform/chat-xdk) */
export const XCHAT_MEDIA_TYPE_IMAGE = 1;
export const XCHAT_MEDIA_TYPE_GIF = 2;
export const XCHAT_MEDIA_TYPE_NAMES: Record<number, string> = {
  1: 'image',
  2: 'gif',
  3: 'video',
  4: 'audio',
  5: 'file',
  6: 'svg',
};

export interface XChatMediaAttachment {
  mediaHashKey: string;
  /** Position among the message's attachments, payment receipts excluded; feeds the attachment key */
  keyIndex: number;
  /** MediaAttachment.attachment_id when the sender set one (an empty string counts as set) */
  ownAttachmentId?: string;
  mediaType?: number;
  width?: number;
  height?: number;
  durationMillis?: number;
  filesizeBytes?: number;
  filename?: string;
  plaintextSha256?: Buffer;
}

const thriftNum = (v: unknown): number | undefined => {
  if (typeof v === 'bigint') return Number(v);
  if (typeof v === 'number') return v;
  return undefined;
};

/** Decode decrypted MessageContents Thrift struct */
export const decodePlaintextMessageContents = (
  buf: Buffer,
): {
  text: string;
  /** Text of the message this one forwards; the sender's own comment, if any, is in `text` */
  forwardedText?: string;
  /** Links the message carries as post, URL or card attachments, which may not appear in `text` */
  links: string[];
  replySenderId?: string;
  replyText?: string;
  /** Sequence id and message id of the message this one replies to; either may be missing */
  replySequenceId?: string;
  replyMessageId?: string;
  mediaAttachments: XChatMediaAttachment[];
} => {
  const { fields } = decodeThriftStruct(buf);
  const inner =
    (fields[1] && typeof fields[1] === 'object' && !Buffer.isBuffer(fields[1])
      ? ((fields[1] as ThriftStructMap)[1] as ThriftStructMap | undefined) ?? (fields[1] as ThriftStructMap)
      : fields) as ThriftStructMap;
  const text = thriftStr(inner[1]) ?? '';
  const replyPreview = inner[4] as ThriftStructMap | undefined;

  // MessageContents field 6 = ForwardedMessage { 1: message_text }
  const forwarded = inner[6] as ThriftStructMap | undefined;
  const forwardedText = (forwarded && typeof forwarded === 'object' && thriftStr(forwarded[1])) || undefined;

  // MessageContents field 3 = list<MessageAttachment>; MessageAttachment is a union:
  // 1 media, 2 post { 1: rest_id, 2: post_url }, 3 url { 1: url }, 4 unified card { 1: url },
  // 7 payment receipt.
  const links: string[] = [];
  const addLink = (link: string | undefined) => {
    if (link && !links.includes(link)) links.push(link);
  };
  const mediaAttachments: XChatMediaAttachment[] = [];
  const rawAttachments = Array.isArray(inner[3]) ? (inner[3] as ThriftStructMap[]) : [];
  let keyIndex = 0;
  for (const attachment of rawAttachments) {
    if (!attachment || typeof attachment !== 'object') continue;
    // X clients leave payment receipts out before numbering the rest
    if (attachment[7] !== undefined) continue;
    const media = attachment[1] as ThriftStructMap | undefined;
    const mediaHashKey = media ? thriftStr(media[1]) : undefined;
    if (media && mediaHashKey) {
      const dimensions = media[2] as ThriftStructMap | undefined;
      mediaAttachments.push({
        mediaHashKey,
        keyIndex,
        ownAttachmentId: thriftStr(media[7]),
        mediaType: thriftNum(media[3]),
        width: thriftNum(dimensions?.[1]),
        height: thriftNum(dimensions?.[2]),
        durationMillis: thriftNum(media[4]),
        filesizeBytes: thriftNum(media[5]),
        filename: thriftStr(media[6]),
        plaintextSha256: Buffer.isBuffer(media[11]) ? media[11] : undefined,
      });
    }

    const post = attachment[2] as ThriftStructMap | undefined;
    if (post && typeof post === 'object') {
      const restId = thriftStr(post[1]);
      addLink(thriftStr(post[2]) || (restId ? `https://x.com/i/status/${restId}` : undefined));
    }
    for (const card of [attachment[3], attachment[4]] as Array<ThriftStructMap | undefined>) {
      if (card && typeof card === 'object') addLink(thriftStr(card[1]));
    }
    keyIndex += 1;
  }

  return {
    text,
    forwardedText,
    links,
    // sender_id is an i64 on the wire
    replySenderId:
      replyPreview && ['bigint', 'number'].includes(typeof replyPreview[1])
        ? String(replyPreview[1])
        : replyPreview ? thriftStr(replyPreview[1]) : undefined,
    replyText: replyPreview ? thriftStr(replyPreview[2]) : undefined,
    replySequenceId: (replyPreview && thriftStr(replyPreview[6])) || undefined,
    replyMessageId: (replyPreview && thriftStr(replyPreview[7])) || undefined,
    mediaAttachments,
  };
};

export interface XChatReactionContents {
  /** Sequence id (not message id) of the message the reaction is on */
  targetSequenceId: string;
  emoji: string;
  isRemoval: boolean;
}

/**
 * Decode decrypted contents that are a reaction rather than a message:
 * MessageEntryHolder { 1: MessageEntryContents { 2: reaction_add | 3: reaction_remove } },
 * each { 1: message_sequence_id, 2: emoji }. Returns undefined for anything else.
 */
export const decodeReactionContents = (buf: Buffer): XChatReactionContents | undefined => {
  const { fields } = decodeThriftStruct(buf);
  const union = fields[1] as ThriftStructMap | undefined;
  if (!union || typeof union !== 'object' || Buffer.isBuffer(union)) return undefined;
  for (const [unionField, isRemoval] of [[2, false], [3, true]] as const) {
    const reaction = union[unionField] as ThriftStructMap | undefined;
    if (!reaction || typeof reaction !== 'object' || Buffer.isBuffer(reaction)) continue;
    const targetSequenceId = thriftStr(reaction[1]);
    const emoji = thriftStr(reaction[2]);
    if (targetSequenceId && emoji) return { targetSequenceId, emoji, isRemoval };
  }
  return undefined;
};

/** Serialize the contents of a reaction (or of its removal) on the message with the given sequence id */
export const encodeReactionContents = (reaction: XChatReactionContents): Buffer => {
  const w = new ThriftWriter();
  w.writeStructField(1, (union) => {
    union.writeStructField(reaction.isRemoval ? 3 : 2, (fields) => {
      fields.writeStringField(1, reaction.targetSequenceId);
      fields.writeStringField(2, reaction.emoji);
    });
  });
  w.writeStop();
  return w.toBuffer();
};

export interface XChatEditContents {
  /** The edited message, by sequence id and by message id; a sender may give only one of them */
  targetSequenceId?: string;
  targetMessageId?: string;
  updatedText: string;
}

/**
 * Decode decrypted contents that are an edit of an earlier message:
 * MessageEntryHolder { 1: MessageEntryContents { 4: MessageEdit } }, with
 * MessageEdit { 1: message_sequence_id, 2: updated_text, 3: entities, 4: message_id }.
 * Returns undefined for anything else.
 */
export const decodeEditContents = (buf: Buffer): XChatEditContents | undefined => {
  const { fields } = decodeThriftStruct(buf);
  const union = fields[1] as ThriftStructMap | undefined;
  if (!union || typeof union !== 'object' || Buffer.isBuffer(union)) return undefined;
  const edit = union[4] as ThriftStructMap | undefined;
  if (!edit || typeof edit !== 'object' || Buffer.isBuffer(edit)) return undefined;
  const targetSequenceId = thriftStr(edit[1]) || undefined;
  const targetMessageId = thriftStr(edit[4]) || undefined;
  const updatedText = thriftStr(edit[2]);
  if (updatedText === undefined || (!targetSequenceId && !targetMessageId)) return undefined;
  return { targetSequenceId, targetMessageId, updatedText };
};

/** Serialize the contents of an edit that replaces the text of an earlier message */
export const encodeEditContents = (edit: XChatEditContents): Buffer => {
  const w = new ThriftWriter();
  w.writeStructField(1, (union) => {
    union.writeStructField(4, (fields) => {
      if (edit.targetSequenceId) fields.writeStringField(1, edit.targetSequenceId);
      fields.writeStringField(2, edit.updatedText);
      if (edit.targetMessageId) fields.writeStringField(4, edit.targetMessageId);
    });
  });
  w.writeStop();
  return w.toBuffer();
};

/**
 * Add the variation selector that makes an emoji fully qualified, which is the form X uses:
 * Telegram reports some reactions without it (U+2764 for the red heart, not U+2764 U+FE0F).
 */
export const fullyQualifyEmoji = (emoji: string): string =>
  emoji.replace(/(?![\x00-\x7f])(?!\p{Emoji_Presentation})\p{Emoji}(?![\uFE0F\p{Emoji_Modifier}])/gu, '$&\uFE0F');

/**
 * The id an attachment's key is derived from: its own attachment_id when set, otherwise the
 * message id for the first attachment and `{message_id}#{index}` for later ones.
 */
export const resolveAttachmentId = (
  attachment: Pick<XChatMediaAttachment, 'keyIndex' | 'ownAttachmentId'>,
  messageId: string,
): string => {
  if (attachment.ownAttachmentId !== undefined) return attachment.ownAttachmentId;
  return attachment.keyIndex > 0 ? `${messageId}#${attachment.keyIndex}` : messageId;
};

/** Derive the 32-byte key of one attachment of a message that uses a message key (contents_encryption_version >= 1) */
export const deriveAttachmentKey = (messageKey: Uint8Array, attachmentId: string): Buffer => {
  const derived = crypto.hkdfSync(
    'sha256',
    Buffer.from(messageKey),
    Buffer.from('xchat-attachment-key', 'utf8'),
    Buffer.from(attachmentId, 'utf8'),
    32,
  );
  return Buffer.from(derived);
};

const SECRETSTREAM_CHUNK_BYTES = 1024;

/** Encrypt an XChat media file; the inverse of decryptSecretStream */
export const encryptSecretStream = async (plaintext: Uint8Array, key: Uint8Array): Promise<Buffer> => {
  await sodium.ready;
  if (key.length !== sodium.crypto_secretstream_xchacha20poly1305_KEYBYTES) {
    throw new Error(`Invalid secretstream key length: ${key.length}`);
  }
  const { state, header } = sodium.crypto_secretstream_xchacha20poly1305_init_push(key);
  const parts: Uint8Array[] = [header];
  // An empty file is still one (empty) chunk tagged FINAL
  for (let offset = 0; offset === 0 || offset < plaintext.length; offset += SECRETSTREAM_CHUNK_BYTES) {
    const isLast = offset + SECRETSTREAM_CHUNK_BYTES >= plaintext.length;
    parts.push(
      sodium.crypto_secretstream_xchacha20poly1305_push(
        state,
        plaintext.subarray(offset, offset + SECRETSTREAM_CHUNK_BYTES),
        null,
        isLast
          ? sodium.crypto_secretstream_xchacha20poly1305_TAG_FINAL
          : sodium.crypto_secretstream_xchacha20poly1305_TAG_MESSAGE,
      ),
    );
  }
  return Buffer.concat(parts);
};

/**
 * Decrypt an XChat media file: libsodium crypto_secretstream_xchacha20poly1305,
 * [24-byte header || chunks of up to 1024 plaintext bytes + 17 bytes overhead], last chunk tagged FINAL.
 * Returns null when authentication fails or the stream is truncated.
 */
export const decryptSecretStream = async (payload: Uint8Array, key: Uint8Array): Promise<Buffer | null> => {
  await sodium.ready;
  const headerBytes = sodium.crypto_secretstream_xchacha20poly1305_HEADERBYTES;
  const overhead = sodium.crypto_secretstream_xchacha20poly1305_ABYTES;
  if (key.length !== sodium.crypto_secretstream_xchacha20poly1305_KEYBYTES) return null;
  if (payload.length < headerBytes + overhead) return null;

  const encryptedChunkBytes = SECRETSTREAM_CHUNK_BYTES + overhead;
  const chunks: Uint8Array[] = [];
  let sawFinal = false;
  try {
    const state = sodium.crypto_secretstream_xchacha20poly1305_init_pull(payload.subarray(0, headerBytes), key);
    for (let offset = headerBytes; offset < payload.length; offset += encryptedChunkBytes) {
      // Nothing may follow the chunk tagged FINAL
      if (sawFinal) return null;
      const pulled = sodium.crypto_secretstream_xchacha20poly1305_pull(
        state,
        payload.subarray(offset, Math.min(offset + encryptedChunkBytes, payload.length)),
        null,
      );
      if (!pulled) return null;
      chunks.push(pulled.message);
      sawFinal = pulled.tag === sodium.crypto_secretstream_xchacha20poly1305_TAG_FINAL;
    }
  } catch {
    return null;
  }
  return sawFinal ? Buffer.concat(chunks) : null;
};

/** Compute FrankingData (tag + encrypted nonce) matching XChat web client Gmi/Exs */
export const buildFrankingData = (
  plaintextContents: Uint8Array,
  cKey: Uint8Array,
  messageId: string,
  conversationId: string,
): { frankingTag: Buffer; encryptedNonce: Buffer } => {
  const nonce = crypto.randomBytes(32);
  const contentHash = crypto.createHash('sha256').update(plaintextContents).digest();
  const msgIdBuf = Buffer.from(messageId, 'utf8');
  const convIdBuf = Buffer.from(conversationId, 'utf8');
  const mediaCountBuf = Buffer.alloc(4);
  mediaCountBuf.writeInt32BE(0, 0);
  const convLenBuf = Buffer.alloc(4);
  convLenBuf.writeInt32BE(convIdBuf.length, 0);

  const frankingTag = crypto
    .createHash('sha256')
    .update(Buffer.from('xchat-franking', 'utf8'))
    .update(contentHash)
    .update(mediaCountBuf)
    .update(nonce)
    .update(msgIdBuf)
    .update(convLenBuf)
    .update(convIdBuf)
    .digest();

  const encryptedNonce = encryptWithSecretBox(nonce, cKey);
  return { frankingTag, encryptedNonce };
};

/** Encode MessageCreateEvent Thrift struct to base64 */
export const encodeMessageCreateEvent = (params: {
  encryptedContents: Buffer;
  conversationKeyVersion: string;
  frankingTag?: Buffer;
  encryptedNonce?: Buffer;
  /** should_notify; true unless stated otherwise */
  shouldNotify?: boolean;
}): string => {
  const w = new ThriftWriter();
  w.writeBinaryField(100, params.encryptedContents);
  w.writeStringField(101, params.conversationKeyVersion);
  w.writeBoolField(102, params.shouldNotify ?? true);
  w.writeBoolField(105, false);
  w.writeI32Field(106, 1);
  if (params.frankingTag && params.encryptedNonce) {
    w.writeStructField(108, (fw) => {
      fw.writeBinaryField(1, params.frankingTag!);
      fw.writeBinaryField(2, params.encryptedNonce!);
    });
  }
  w.writeI16Field(112, 1);
  w.writeStop();
  return w.toBuffer().toString('base64');
};

/** Sign a MessageCreateEvent (signature_version = 7) and encode MessageEventSignature Thrift to base64 */
export const signAndEncodeMessageEventSignature = async (params: {
  messageId: string;
  senderUserId: string;
  conversationId: string;
  conversationKeyVersion: string;
  encryptedContents: Buffer;
  publicKeyVersion: string;
  signingPrivateKey: crypto.webcrypto.CryptoKey;
}): Promise<string> => {
  const signingPayload = [
    'MessageCreateEvent',
    params.messageId,
    params.senderUserId,
    params.conversationId,
    params.conversationKeyVersion,
    toBase64NoPad(params.encryptedContents),
  ].join(',');

  const sigBuffer = await subtle.sign(
    { name: 'ECDSA', hash: 'SHA-256' },
    params.signingPrivateKey,
    Buffer.from(signingPayload, 'utf8'),
  );
  const sigB64NoPad = toBase64NoPad(new Uint8Array(sigBuffer));

  const w = new ThriftWriter();
  w.writeStringField(1, sigB64NoPad);
  w.writeStringField(2, params.publicKeyVersion);
  w.writeStringField(3, '7');
  w.writeFieldHeader(THRIFT_LIST, 5);
  w.writeListHeader(THRIFT_STRUCT, 1);
  w.writeStringField(1, params.senderUserId);
  w.writeStringField(2, params.publicKeyVersion);
  w.writeStop();
  w.writeStop();
  return w.toBuffer().toString('base64');
};

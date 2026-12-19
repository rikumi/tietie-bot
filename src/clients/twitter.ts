import crypto from 'node:crypto';
import dns from 'node:dns/promises';
import fs from 'node:fs/promises';
import net from 'node:net';
import path from 'node:path';
import * as cheerio from 'cheerio';
import { EventEmitter } from 'events';
import { imageSize } from 'image-size';
import sodium from 'libsodium-wrappers';
import mime from 'mime-types';
import { fetch as undiciFetch, ProxyAgent, type RequestInit as UndiciRequestInit, type Response as UndiciResponse } from 'undici';

import config, { getServerRoot } from '../config';
import { type FfmpegInfo, type GifProfile, probeFfmpeg, transcodeToGif } from '../utils/ffmpeg';
import {
  applyMessageBridgingPrefix,
  GenericClient,
  GenericMedia,
  GenericMediaThumbnail,
  GenericMessage,
  GenericMessageReaction,
  MessageToEdit,
  MessageToSend,
  prependMessageBridgingPrefix,
} from './base';

const subtle = crypto.webcrypto.subtle;

export const secretboxEasy = async (plaintext: Uint8Array, nonce: Uint8Array, key: Uint8Array): Promise<Buffer> => {
  await sodium.ready;
  if (nonce.length !== 24) throw new Error(`Invalid secretbox nonce length: ${nonce.length}`);
  if (key.length !== 32) throw new Error(`Invalid secretbox key length: ${key.length}`);
  return Buffer.from(sodium.crypto_secretbox_easy(plaintext, nonce, key));
};

export const secretboxOpenEasy = async (boxed: Uint8Array, nonce: Uint8Array, key: Uint8Array): Promise<Buffer | null> => {
  await sodium.ready;
  if (nonce.length !== 24 || key.length !== 32 || boxed.length < 16) return null;
  try {
    return Buffer.from(sodium.crypto_secretbox_open_easy(boxed, nonce, key));
  } catch {
    return null;
  }
};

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
  private push(size: number, fn: (b: Buffer) => void): this {
    const b = Buffer.allocUnsafe(size);
    fn(b);
    this.chunks.push(b);
    return this;
  }
  public writeByte = (v: number) => this.push(1, (b) => { b[0] = v & 0xff; });
  public writeI16 = (v: number) => this.push(2, (b) => b.writeInt16BE(v, 0));
  public writeI32 = (v: number) => this.push(4, (b) => b.writeInt32BE(v, 0));
  public writeI64 = (v: bigint | number) => this.push(8, (b) => b.writeBigInt64BE(BigInt(v), 0));
  public writeFieldHeader = (type: number, id: number) => this.writeByte(type).writeI16(id);
  public writeBoolField = (id: number, v: boolean) => this.writeFieldHeader(THRIFT_BOOL, id).writeByte(v ? 1 : 0);
  public writeI16Field = (id: number, v: number) => this.writeFieldHeader(THRIFT_I16, id).writeI16(v);
  public writeI32Field = (id: number, v: number) => this.writeFieldHeader(THRIFT_I32, id).writeI32(v);
  public writeI64Field = (id: number, v: bigint | number) => this.writeFieldHeader(THRIFT_I64, id).writeI64(v);
  public writeStringField = (id: number, v: string) => this.writeBinaryField(id, Buffer.from(v, 'utf8'));
  public writeBinaryField(id: number, v: Uint8Array): this {
    this.writeFieldHeader(THRIFT_STRING, id).writeI32(v.length);
    this.chunks.push(Buffer.from(v));
    return this;
  }
  public writeStructField(id: number, fn: (w: ThriftWriter) => void): this {
    this.writeFieldHeader(THRIFT_STRUCT, id);
    fn(this);
    return this.writeStop();
  }
  public writeListHeader = (elemType: number, length: number) => this.writeByte(elemType).writeI32(length);
  public writeStop = () => this.writeByte(0);
  public toBuffer = (): Buffer => Buffer.concat(this.chunks);
}

export type ThriftStructMap = Record<number, any>;

const asStruct = (v: unknown): ThriftStructMap | undefined =>
  v && typeof v === 'object' && !Buffer.isBuffer(v) ? (v as ThriftStructMap) : undefined;

export const decodeThriftStruct = (buf: Buffer, start = 0): { fields: ThriftStructMap; end: number } => {
  let pos = start;
  const fields: ThriftStructMap = {};
  const readI16 = () => { const v = buf.readInt16BE(pos); pos += 2; return v; };
  const readI32 = () => { const v = buf.readInt32BE(pos); pos += 4; return v; };
  const readValue = (t: number): any => {
    switch (t) {
      case THRIFT_BOOL: return buf[pos++] !== 0;
      case THRIFT_BYTE: return buf.readInt8(pos++);
      case THRIFT_DOUBLE: { const v = buf.readDoubleBE(pos); pos += 8; return v; }
      case THRIFT_I16: return readI16();
      case THRIFT_I32: return readI32();
      case THRIFT_I64: { const v = buf.readBigInt64BE(pos); pos += 8; return v; }
      case THRIFT_STRING: { const len = readI32(); const s = Buffer.from(buf.subarray(pos, pos + len)); pos += len; return s; }
      case THRIFT_STRUCT: { const sub = decodeThriftStruct(buf, pos); pos = sub.end; return sub.fields; }
      case THRIFT_MAP: {
        const kt = buf[pos++], vt = buf[pos++], size = readI32(), m = new Map<any, any>();
        for (let i = 0; i < size; i++) m.set(readValue(kt), readValue(vt));
        return m;
      }
      case THRIFT_SET:
      case THRIFT_LIST: {
        const et = buf[pos++], size = readI32(), arr = [];
        for (let i = 0; i < size; i++) arr.push(readValue(et));
        return arr;
      }
      default: throw new Error(`Unsupported Thrift field type ${t} at offset ${pos}`);
    }
  };
  while (pos < buf.length) {
    const fieldType = buf[pos++];
    if (fieldType === 0) break;
    fields[readI16()] = readValue(fieldType);
  }
  return { fields, end: pos };
};

export const thriftStr = (v: unknown): string | undefined =>
  Buffer.isBuffer(v) ? v.toString('utf8') : typeof v === 'string' ? v : undefined;

const thriftNum = (v: unknown): number | undefined =>
  typeof v === 'bigint' ? Number(v) : typeof v === 'number' ? v : undefined;

const toBase64Url = (buf: Uint8Array): string => Buffer.from(buf).toString('base64url');
export const toBase64NoPad = (buf: Uint8Array): string => Buffer.from(buf).toString('base64').replace(/=+$/, '');

const parseKeyBytes = (input: string): Buffer => {
  const t = input.trim();
  return /^[0-9a-fA-F]{64}$/.test(t)
    ? Buffer.from(t, 'hex')
    : Buffer.from(t.replace(/-/g, '+').replace(/_/g, '/'), 'base64');
};

export const importP256PrivateKey = async (rawInput: string, usage: 'ECDH' | 'ECDSA'): Promise<crypto.webcrypto.CryptoKey> => {
  const trimmed = rawInput.trim();
  const algorithm = { name: usage, namedCurve: 'P-256' };
  const keyUsages: crypto.webcrypto.KeyUsage[] = usage === 'ECDH' ? ['deriveBits'] : ['sign'];
  if (trimmed.startsWith('{')) {
    return await subtle.importKey('jwk', { ...JSON.parse(trimmed), kty: 'EC', crv: 'P-256', ext: true }, algorithm, true, keyUsages);
  }
  if (trimmed.includes('BEGIN PRIVATE KEY')) {
    const b64 = trimmed.replace(/-----BEGIN PRIVATE KEY-----/g, '')
      .replace(/-----END PRIVATE KEY-----/g, '').replace(/\s+/g, '');
    return await subtle.importKey('pkcs8', Buffer.from(b64, 'base64'), algorithm, true, keyUsages);
  }
  const raw = parseKeyBytes(trimmed);
  if (raw.length === 32) {
    const ecdh = crypto.createECDH('prime256v1');
    ecdh.setPrivateKey(raw);
    const pub = ecdh.getPublicKey();
    return await subtle.importKey(
      'jwk',
      { kty: 'EC', crv: 'P-256', d: toBase64Url(raw), x: toBase64Url(pub.subarray(1, 33)), y: toBase64Url(pub.subarray(33, 65)), ext: true },
      algorithm, true, keyUsages,
    );
  }
  return await subtle.importKey('pkcs8', new Uint8Array(raw), algorithm, true, keyUsages);
};

export const unwrapConversationKey = async (
  encryptedKeyBytes: Uint8Array,
  identityPrivateKey: crypto.webcrypto.CryptoKey,
): Promise<Buffer | null> => {
  if (encryptedKeyBytes.length <= 65 || encryptedKeyBytes[0] !== 0x04) return null;
  const ephemeralPubRaw = Buffer.from(encryptedKeyBytes.subarray(0, 65));
  const ephemeralPubKey = await subtle.importKey('raw', ephemeralPubRaw, { name: 'ECDH', namedCurve: 'P-256' }, true, []);
  const sharedBits = await subtle.deriveBits({ name: 'ECDH', public: ephemeralPubKey }, identityPrivateKey, 256);
  const derived = crypto.createHash('sha256')
    .update(Buffer.concat([Buffer.from(sharedBits), Buffer.from([0, 0, 0, 1]), ephemeralPubRaw]))
    .digest();
  const aesKey = await subtle.importKey('raw', Buffer.from(derived.subarray(0, 16)), { name: 'AES-GCM' }, false, ['decrypt']);
  return Buffer.from(await subtle.decrypt({ name: 'AES-GCM', iv: Buffer.from(derived.subarray(16, 32)) }, aesKey, Buffer.from(encryptedKeyBytes.subarray(65))));
};

const hkdf32 = (ikm: Uint8Array, salt: string, info: string): Buffer =>
  Buffer.from(crypto.hkdfSync('sha256', Buffer.from(ikm), Buffer.from(salt, 'utf8'), Buffer.from(info, 'utf8'), 32));

export const deriveMessageKey = (cKey: Uint8Array, senderId: string, messageId: string): Buffer =>
  hkdf32(cKey, 'xchat-message-key', `${senderId}:${messageId}`);

export const encryptWithSecretBox = async (plaintext: Uint8Array, key: Uint8Array): Promise<Buffer> => {
  const nonce = crypto.randomBytes(24);
  return Buffer.concat([nonce, await secretboxEasy(plaintext, nonce, key)]);
};

export const decryptWithSecretBox = async (payload: Uint8Array, key: Uint8Array): Promise<Buffer | null> =>
  payload.length < 40 ? null : await secretboxOpenEasy(payload.subarray(24), payload.subarray(0, 24), key);

export interface XChatRichTextEntity {
  start: number;
  end: number;
  type: 'url';
}

export interface XChatOutgoingMediaAttachment {
  kind?: 'media';
  mediaHashKey: string; attachmentId: string; mediaType: number;
  width: number; height: number; filesizeBytes: number; filename: string; plaintextSha256: Buffer;
}
export interface XChatOutgoingUrlImage {
  mediaHashKey: string; filesizeBytes: number; filename: string; width?: number; height?: number;
}
export interface XChatOutgoingPostAttachment {
  kind: 'post'; restId?: string; postUrl?: string; attachmentId?: string;
}
export interface XChatOutgoingUrlAttachment {
  kind: 'url'; url: string; displayTitle?: string;
  bannerImage?: XChatOutgoingUrlImage; faviconImage?: XChatOutgoingUrlImage; attachmentId?: string;
}
export type XChatOutgoingAttachment =
  | XChatOutgoingMediaAttachment
  | XChatOutgoingPostAttachment
  | XChatOutgoingUrlAttachment;

export interface XChatReplyTarget {
  messageId: string; sequenceId: string; senderId?: string; senderDisplayName?: string; text?: string;
}

const URL_ENTITY_RE = /https?:\/\/[^\s<>"'`\u3000-\u303F\uFF01-\uFF0F\uFF1A-\uFF20\uFF3B-\uFF40\uFF5B-\uFF65]+/gi;
const TRAILING_PUNCT_RE = /[.,;:!?\]}>"']+$/;

export const extractUrlEntities = (text: string): Array<XChatRichTextEntity & { url: string }> => {
  const results: Array<XChatRichTextEntity & { url: string }> = [];
  for (const match of text.matchAll(URL_ENTITY_RE)) {
    const start = match.index;
    if (start === undefined) continue;
    let url = match[0].replace(TRAILING_PUNCT_RE, '');
    while (url.endsWith(')')) {
      const opens = (url.match(/\(/g) ?? []).length;
      const closes = (url.match(/\)/g) ?? []).length;
      if (closes > opens) url = url.slice(0, -1).replace(TRAILING_PUNCT_RE, '');
      else break;
    }
    try {
      const parsed = new URL(url);
      if (parsed.protocol !== 'http:' && parsed.protocol !== 'https:') continue;
    } catch {
      continue;
    }
    results.push({ start, end: start + url.length, type: 'url', url });
  }
  return results;
};

const writeRichTextEntities = (w: ThriftWriter, fieldId: number, entities: XChatRichTextEntity[]) => {
  w.writeFieldHeader(THRIFT_LIST, fieldId).writeListHeader(THRIFT_STRUCT, entities.length);
  for (const e of entities) {
    w.writeI32Field(1, e.start)
      .writeI32Field(2, e.end)
      .writeStructField(3, (rc) => rc.writeStructField(4, () => {}))
      .writeStop();
  }
};

const writeUrlAttachmentImage = (w: ThriftWriter, fieldId: number, img: XChatOutgoingUrlImage) => {
  w.writeStructField(fieldId, (im) => {
    im.writeStringField(1, img.mediaHashKey)
      .writeI64Field(2, img.filesizeBytes)
      .writeStringField(3, img.filename);
    if (img.width !== undefined && img.height !== undefined) {
      im.writeStructField(4, (d) => d.writeI64Field(1, img.width!).writeI64Field(2, img.height!));
    }
  });
};

export const encodePlaintextMessageContents = (
  text: string,
  attachments: XChatOutgoingAttachment[] = [],
  replyTo?: XChatReplyTarget,
  entities: XChatRichTextEntity[] = extractUrlEntities(text),
): Buffer => {
  const w = new ThriftWriter();
  w.writeStructField(1, (outer) => outer.writeStructField(1, (c) => {
    c.writeStringField(1, text);
    writeRichTextEntities(c, 2, entities);
    c.writeFieldHeader(THRIFT_LIST, 3).writeListHeader(THRIFT_STRUCT, attachments.length);
    for (const a of attachments) {
      if (a.kind === 'post') {
        c.writeStructField(2, (p) => {
          if (a.restId) p.writeStringField(1, a.restId);
          if (a.postUrl) p.writeStringField(2, a.postUrl);
          if (a.attachmentId) p.writeStringField(3, a.attachmentId);
        }).writeStop();
      } else if (a.kind === 'url') {
        c.writeStructField(3, (u) => {
          u.writeStringField(1, a.url);
          if (a.bannerImage) writeUrlAttachmentImage(u, 2, a.bannerImage);
          if (a.faviconImage) writeUrlAttachmentImage(u, 3, a.faviconImage);
          if (a.displayTitle) u.writeStringField(4, a.displayTitle);
          if (a.attachmentId) u.writeStringField(5, a.attachmentId);
        }).writeStop();
      } else {
        c.writeStructField(1, (m) => {
          m.writeStringField(1, a.mediaHashKey)
            .writeStructField(2, (d) => d.writeI64Field(1, a.width).writeI64Field(2, a.height))
            .writeI32Field(3, a.mediaType).writeI64Field(5, a.filesizeBytes)
            .writeStringField(6, a.filename).writeStringField(7, a.attachmentId).writeBinaryField(11, a.plaintextSha256);
        }).writeStop();
      }
    }
    if (replyTo) {
      c.writeStructField(4, (p) => {
        if (replyTo.senderId && /^\d+$/.test(replyTo.senderId)) p.writeI64Field(1, BigInt(replyTo.senderId));
        if (replyTo.text) p.writeStringField(2, replyTo.text);
        if (replyTo.senderDisplayName) p.writeStringField(5, replyTo.senderDisplayName);
        p.writeStringField(6, replyTo.sequenceId).writeStringField(7, replyTo.messageId);
      });
    }
    c.writeI32Field(7, 1);
  })).writeStop();
  return w.toBuffer();
};

export const XCHAT_MEDIA_TYPE_IMAGE = 1;
export const XCHAT_MEDIA_TYPE_GIF = 2;
export const XCHAT_MEDIA_TYPE_NAMES: Record<number, string> = { 1: 'image', 2: 'gif', 3: 'video', 4: 'audio', 5: 'file', 6: 'svg' };

export interface XChatMediaAttachment {
  mediaHashKey: string; keyIndex: number; ownAttachmentId?: string; mediaType?: number;
  width?: number; height?: number; durationMillis?: number; filesizeBytes?: number;
  filename?: string; plaintextSha256?: Buffer;
}

export const decodePlaintextMessageContents = (buf: Buffer) => {
  const { fields } = decodeThriftStruct(buf);
  const f1 = asStruct(fields[1]);
  const inner = (f1 ? asStruct(f1[1]) ?? f1 : fields) as ThriftStructMap;
  const replyPreview = asStruct(inner[4]);
  const forwarded = asStruct(inner[6]);
  const links: string[] = [];
  const addLink = (l: string | undefined) => { if (l && !links.includes(l)) links.push(l); };
  const mediaAttachments: XChatMediaAttachment[] = [];
  let keyIndex = 0;
  for (const att of (Array.isArray(inner[3]) ? inner[3] : []) as ThriftStructMap[]) {
    if (!asStruct(att) || att[7] !== undefined) continue;
    const media = asStruct(att[1]);
    const mediaHashKey = media ? thriftStr(media[1]) : undefined;
    if (media && mediaHashKey) {
      const dims = asStruct(media[2]);
      mediaAttachments.push({
        mediaHashKey, keyIndex, ownAttachmentId: thriftStr(media[7]), mediaType: thriftNum(media[3]),
        width: thriftNum(dims?.[1]), height: thriftNum(dims?.[2]), durationMillis: thriftNum(media[4]),
        filesizeBytes: thriftNum(media[5]), filename: thriftStr(media[6]),
        plaintextSha256: Buffer.isBuffer(media[11]) ? media[11] : undefined,
      });
    }
    const post = asStruct(att[2]);
    if (post) {
      const restId = thriftStr(post[1]);
      addLink(thriftStr(post[2]) || (restId ? `https://x.com/i/status/${restId}` : undefined));
    }
    for (const card of [asStruct(att[3]), asStruct(att[4])]) if (card) addLink(thriftStr(card[1]));
    keyIndex += 1;
  }
  return {
    text: thriftStr(inner[1]) ?? '',
    forwardedText: (forwarded && thriftStr(forwarded[1])) || undefined,
    links,
    replySenderId: replyPreview && ['bigint', 'number'].includes(typeof replyPreview[1])
      ? String(replyPreview[1]) : replyPreview ? thriftStr(replyPreview[1]) : undefined,
    replyText: replyPreview ? thriftStr(replyPreview[2]) : undefined,
    replySequenceId: (replyPreview && thriftStr(replyPreview[6])) || undefined,
    replyMessageId: (replyPreview && thriftStr(replyPreview[7])) || undefined,
    mediaAttachments,
  };
};

export interface XChatReactionContents { targetSequenceId: string; emoji: string; isRemoval: boolean; }

export const decodeReactionContents = (buf: Buffer): XChatReactionContents | undefined => {
  const union = asStruct(decodeThriftStruct(buf).fields[1]);
  if (!union) return undefined;
  for (const [f, isRemoval] of [[2, false], [3, true]] as const) {
    const r = asStruct(union[f]);
    const targetSequenceId = r && thriftStr(r[1]), emoji = r && thriftStr(r[2]);
    if (targetSequenceId && emoji) return { targetSequenceId, emoji, isRemoval };
  }
  return undefined;
};

export const encodeReactionContents = (r: XChatReactionContents): Buffer =>
  new ThriftWriter().writeStructField(1, (u) =>
    u.writeStructField(r.isRemoval ? 3 : 2, (f) => f.writeStringField(1, r.targetSequenceId).writeStringField(2, r.emoji)),
  ).writeStop().toBuffer();

export interface XChatEditContents {
  targetSequenceId?: string; targetMessageId?: string; updatedText: string; entities?: XChatRichTextEntity[];
}

export const decodeEditContents = (buf: Buffer): XChatEditContents | undefined => {
  const edit = asStruct(asStruct(decodeThriftStruct(buf).fields[1])?.[4]);
  if (!edit) return undefined;
  const targetSequenceId = thriftStr(edit[1]) || undefined;
  const targetMessageId = thriftStr(edit[4]) || undefined;
  const updatedText = thriftStr(edit[2]);
  return updatedText !== undefined && (targetSequenceId || targetMessageId)
    ? { targetSequenceId, targetMessageId, updatedText } : undefined;
};

export const encodeEditContents = (e: XChatEditContents): Buffer => {
  const entities = e.entities ?? extractUrlEntities(e.updatedText);
  return new ThriftWriter().writeStructField(1, (u) => u.writeStructField(4, (f) => {
    if (e.targetSequenceId) f.writeStringField(1, e.targetSequenceId);
    f.writeStringField(2, e.updatedText);
    if (entities.length > 0) writeRichTextEntities(f, 3, entities);
    if (e.targetMessageId) f.writeStringField(4, e.targetMessageId);
  })).writeStop().toBuffer();
};

export const fullyQualifyEmoji = (emoji: string): string =>
  emoji.replace(/(?!\p{ASCII})(?!\p{Emoji_Presentation})\p{Emoji}(?![\uFE0F\p{Emoji_Modifier}])/gu, '$&\uFE0F');

export const resolveAttachmentId = (a: Pick<XChatMediaAttachment, 'keyIndex' | 'ownAttachmentId'>, messageId: string): string =>
  a.ownAttachmentId !== undefined ? a.ownAttachmentId : a.keyIndex > 0 ? `${messageId}#${a.keyIndex}` : messageId;

export const deriveAttachmentKey = (messageKey: Uint8Array, attachmentId: string): Buffer =>
  hkdf32(messageKey, 'xchat-attachment-key', attachmentId);

const SECRETSTREAM_CHUNK_BYTES = 1024;

export const encryptSecretStream = async (plaintext: Uint8Array, key: Uint8Array): Promise<Buffer> => {
  await sodium.ready;
  if (key.length !== sodium.crypto_secretstream_xchacha20poly1305_KEYBYTES) {
    throw new Error(`Invalid secretstream key length: ${key.length}`);
  }
  const { state, header } = sodium.crypto_secretstream_xchacha20poly1305_init_push(key);
  const parts: Uint8Array[] = [header];
  for (let o = 0; o === 0 || o < plaintext.length; o += SECRETSTREAM_CHUNK_BYTES) {
    const tag = o + SECRETSTREAM_CHUNK_BYTES >= plaintext.length
      ? sodium.crypto_secretstream_xchacha20poly1305_TAG_FINAL
      : sodium.crypto_secretstream_xchacha20poly1305_TAG_MESSAGE;
    parts.push(sodium.crypto_secretstream_xchacha20poly1305_push(state, plaintext.subarray(o, o + SECRETSTREAM_CHUNK_BYTES), null, tag));
  }
  return Buffer.concat(parts);
};

export const decryptSecretStream = async (payload: Uint8Array, key: Uint8Array): Promise<Buffer | null> => {
  await sodium.ready;
  const hdr = sodium.crypto_secretstream_xchacha20poly1305_HEADERBYTES;
  const ovh = sodium.crypto_secretstream_xchacha20poly1305_ABYTES;
  if (key.length !== sodium.crypto_secretstream_xchacha20poly1305_KEYBYTES || payload.length < hdr + ovh) return null;
  const chunkBytes = SECRETSTREAM_CHUNK_BYTES + ovh;
  const chunks: Uint8Array[] = [];
  let sawFinal = false;
  try {
    const state = sodium.crypto_secretstream_xchacha20poly1305_init_pull(payload.subarray(0, hdr), key);
    for (let o = hdr; o < payload.length; o += chunkBytes) {
      if (sawFinal) return null;
      const pulled = sodium.crypto_secretstream_xchacha20poly1305_pull(state, payload.subarray(o, Math.min(o + chunkBytes, payload.length)), null);
      if (!pulled) return null;
      chunks.push(pulled.message);
      sawFinal = pulled.tag === sodium.crypto_secretstream_xchacha20poly1305_TAG_FINAL;
    }
  } catch { return null; }
  return sawFinal ? Buffer.concat(chunks) : null;
};

export const buildFrankingData = async (
  plaintextContents: Uint8Array, cKey: Uint8Array, messageId: string, conversationId: string,
): Promise<{ frankingTag: Buffer; encryptedNonce: Buffer }> => {
  const nonce = crypto.randomBytes(32);
  const convIdBuf = Buffer.from(conversationId, 'utf8');
  const convLenBuf = Buffer.alloc(4);
  convLenBuf.writeInt32BE(convIdBuf.length, 0);
  const frankingTag = crypto.createHash('sha256')
    .update('xchat-franking')
    .update(crypto.createHash('sha256').update(plaintextContents).digest())
    .update(Buffer.alloc(4))
    .update(nonce)
    .update(messageId)
    .update(convLenBuf)
    .update(convIdBuf)
    .digest();
  return { frankingTag, encryptedNonce: await encryptWithSecretBox(nonce, cKey) };
};

export const encodeMessageCreateEvent = (p: {
  encryptedContents: Buffer; conversationKeyVersion: string;
  frankingTag?: Buffer; encryptedNonce?: Buffer; shouldNotify?: boolean;
}): string => {
  const w = new ThriftWriter()
    .writeBinaryField(100, p.encryptedContents).writeStringField(101, p.conversationKeyVersion)
    .writeBoolField(102, p.shouldNotify ?? true).writeBoolField(105, false).writeI32Field(106, 1);
  if (p.frankingTag && p.encryptedNonce) {
    w.writeStructField(108, (fw) => fw.writeBinaryField(1, p.frankingTag!).writeBinaryField(2, p.encryptedNonce!));
  }
  return w.writeI16Field(112, 1).writeStop().toBuffer().toString('base64');
};

export const signAndEncodeMessageEventSignature = async (p: {
  messageId: string; senderUserId: string; conversationId: string; conversationKeyVersion: string;
  encryptedContents: Buffer; publicKeyVersion: string; signingPrivateKey: crypto.webcrypto.CryptoKey;
}): Promise<string> => {
  const payload = ['MessageCreateEvent', p.messageId, p.senderUserId, p.conversationId, p.conversationKeyVersion, toBase64NoPad(p.encryptedContents)].join(',');
  const sig = toBase64NoPad(new Uint8Array(await subtle.sign({ name: 'ECDSA', hash: 'SHA-256' }, p.signingPrivateKey, Buffer.from(payload, 'utf8'))));
  return new ThriftWriter()
    .writeStringField(1, sig).writeStringField(2, p.publicKeyVersion).writeStringField(3, '7')
    .writeFieldHeader(THRIFT_LIST, 5).writeListHeader(THRIFT_STRUCT, 1)
    .writeStringField(1, p.senderUserId).writeStringField(2, p.publicKeyVersion)
    .writeStop().writeStop().toBuffer().toString('base64');
};

const CACHE_DIR = path.resolve(__dirname, '../../cache/xmedia');
const TOKEN_PATTERN = /^[a-f0-9]{32}$/;

export const sniffMediaMimeType = (buf: Uint8Array, filename?: string): string => {
  const startsWith = (bytes: number[], offset = 0) => bytes.every((b, i) => buf[offset + i] === b);
  const ascii = (start: number, end: number) => Buffer.from(buf.subarray(start, end)).toString('latin1');

  if (startsWith([0xff, 0xd8, 0xff])) return 'image/jpeg';
  if (startsWith([0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a])) return 'image/png';
  if (ascii(0, 6) === 'GIF87a' || ascii(0, 6) === 'GIF89a') return 'image/gif';
  if (ascii(0, 4) === 'RIFF' && ascii(8, 12) === 'WEBP') return 'image/webp';
  if (ascii(4, 8) === 'ftyp') {
    const brand = ascii(8, 12);
    if (['heic', 'heix', 'hevc', 'mif1', 'msf1'].includes(brand)) return 'image/heic';
    if (brand === 'avif' || brand === 'avis') return 'image/avif';
    if (brand === 'qt  ') return 'video/quicktime';
    return 'video/mp4';
  }

  return (filename && mime.lookup(filename)) || 'application/octet-stream';
};

export const probeImageSize = (data: Uint8Array): { width: number; height: number } | undefined => {
  try {
    const { width, height } = imageSize(data);
    return width && height ? { width, height } : undefined;
  } catch {
    return undefined;
  }
};

export const storeXChatMedia = async (data: Uint8Array): Promise<string> => {
  await fs.mkdir(CACHE_DIR, { recursive: true });
  const token = crypto.randomBytes(16).toString('hex');
  await fs.writeFile(path.join(CACHE_DIR, token), data);
  return token;
};

export const readXChatMedia = async (token: string): Promise<Buffer | null> => {
  if (!TOKEN_PATTERN.test(token)) return null;
  try {
    return await fs.readFile(path.join(CACHE_DIR, token));
  } catch {
    return null;
  }
};

export const pruneXChatMediaCache = async (maxAgeMs: number): Promise<number> => {
  let names: string[];
  try {
    names = await fs.readdir(CACHE_DIR);
  } catch {
    return 0;
  }
  const threshold = Date.now() - maxAgeMs;
  let removed = 0;
  for (const name of names) {
    if (!TOKEN_PATTERN.test(name)) continue;
    const filePath = path.join(CACHE_DIR, name);
    try {
      const stat = await fs.stat(filePath);
      if (stat.mtimeMs < threshold) {
        await fs.unlink(filePath);
        removed += 1;
      }
    } catch {
      // The file went away while pruning
    }
  }
  return removed;
};

const TWITTER_WEB_BEARER_TOKEN =
  'AAAAAAAAAAAAAAAAAAAAANRILgAAAAAAnNwIzUejRCOuH5E6I8xnZz4puTs%3D1Zv7ttfk8LF81IUq16cHjhLTvJu4FA33AGWWjCpTnA';
const XCHAT_GRAPHQL_BASE = 'https://api.x.com/graphql';
const QUERY_ID_GET_INITIAL_PAGE = 'YAfk8zGqRyZoqxfpotxgLA';
const QUERY_ID_SEND_MESSAGE_CREATE = 'TWRPP7gnKwV_R8-tE-Dd3Q';
const QUERY_ID_INITIALIZE_MEDIA_UPLOAD = '6M543IPabOfZm7-yyIczdw';
const QUERY_ID_FINALIZE_MEDIA_UPLOAD = '3O4jPQ2hwW9LbqCc-wFmqA';
const XCHAT_MEDIA_TON_BASE = 'https://ton.x.com/i/ton/data';
const XCHAT_MEDIA_DOWNLOAD_BASE = `${XCHAT_MEDIA_TON_BASE}/xchat_media`;
const XCHAT_MEDIA_UPLOAD_PART_BYTES = 512 * 1024;
const UPLOADABLE_IMAGE_MIME_TYPES = ['image/jpeg', 'image/png', 'image/gif', 'image/webp'];
const MAX_GIF_BYTES = 15 * 1024 * 1024;
const DEFAULT_GIF_TARGET_BYTES = 1.5 * 1024 * 1024;
const ANIMATION_GIF_PROFILES: GifProfile[] = [
  { maxWidth: 480, fps: 20, transparent: false },
  { maxWidth: 320, fps: 12.5, transparent: false },
  { maxWidth: 240, fps: 10, transparent: false },
];
const STICKER_GIF_PROFILES: GifProfile[] = [
  { maxWidth: 384, fps: 20, transparent: true, dither: false },
  { maxWidth: 320, fps: 12.5, transparent: true, dither: false },
  { maxWidth: 256, fps: 12.5, transparent: true, dither: false },
];

interface XChatEditContext { senderId: string; bridgingPrefix?: string; media?: GenericMedia; linkSuffix?: string; }
interface OutgoingImageCandidate { source: GenericMedia | GenericMediaThumbnail; isOriginal: boolean; gifProfiles?: GifProfile[]; }

const DEFAULT_MESSAGE_PULL_VERSION = 1788882958;
const TWITTER_USER_AGENT = 'Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/159.0.0.0 Safari/537.36';
const DEFAULT_POLL_INTERVAL_MS = 5500;
const MAX_BACKOFF_MS = 60000;
const AUTH_ERROR_BACKOFF_MS = 5 * 60 * 1000;
const MAX_RATE_LIMIT_WAIT_MS = 16 * 60 * 1000;
const MAX_TRACKED_MESSAGES = 5000;
const MAX_REPLY_QUOTE_CHARS = 500;
const DEFAULT_MAX_MEDIA_BYTES = 20 * 1024 * 1024;
const DEFAULT_MEDIA_CACHE_TTL_HOURS = 72;
const MEDIA_CACHE_PRUNE_INTERVAL_MS = 60 * 60 * 1000;
const LINK_PREVIEW_TIMEOUT_MS = 5000;
const LINK_PREVIEW_MAX_HTML_BYTES = 512 * 1024;
const LINK_PREVIEW_MAX_IMAGE_BYTES = 5 * 1024 * 1024;
const X_POST_URL_RE = /^https?:\/\/(?:www\.|mobile\.)?(?:x\.com|twitter\.com)\/(?:i\/web|[A-Za-z0-9_]+)\/status\/(\d+)/i;

const isPrivateIpv4 = (ip: string): boolean => {
  const parts = ip.split('.').map(Number);
  if (parts.length !== 4 || parts.some((n) => !Number.isInteger(n) || n < 0 || n > 255)) return true;
  const [a, b] = parts;
  return (
    a === 0 ||
    a === 10 ||
    (a === 100 && b >= 64 && b <= 127) ||
    a === 127 ||
    (a === 169 && b === 254) ||
    (a === 172 && b >= 16 && b <= 31) ||
    (a === 192 && b === 168) ||
    a >= 224
  );
};

export const isPrivateIp = (rawIp: string): boolean => {
  const ip = rawIp.toLowerCase().replace(/^\[|\]$/g, '').split('%')[0];
  const ver = net.isIP(ip);
  if (ver === 4) return isPrivateIpv4(ip);
  if (ver !== 6) return false;
  if (ip === '::' || ip === '::1') return true;
  if (ip.startsWith('::ffff:')) {
    const rest = ip.slice(7);
    if (net.isIPv4(rest)) return isPrivateIpv4(rest);
    const hex = /^([0-9a-f]{1,4}):([0-9a-f]{1,4})$/.exec(rest);
    if (hex) {
      const hi = parseInt(hex[1], 16);
      const lo = parseInt(hex[2], 16);
      return isPrivateIpv4(`${hi >> 8}.${hi & 0xff}.${lo >> 8}.${lo & 0xff}`);
    }
    return true;
  }
  return /^(?:f[cd][0-9a-f]{2}|fe[89ab][0-9a-f]|ff[0-9a-f]{2}):/i.test(ip);
};

export const isPrivateOrLocalHost = (hostname: string): boolean => {
  const h = hostname.toLowerCase().replace(/^\[|\]$/g, '').replace(/\.$/, '');
  if (!h || h === 'localhost' || h.endsWith('.localhost') || h.endsWith('.local') || h.endsWith('.internal')) return true;
  return net.isIP(h) !== 0 ? isPrivateIp(h) : false;
};

const readResponseWithLimit = async (res: UndiciResponse, maxBytes: number, truncate = false): Promise<Buffer> => {
  if (!truncate) {
    const declared = Number(res.headers.get('content-length') ?? 0);
    if (declared > maxBytes) {
      await res.body?.cancel().catch(() => {});
      throw new Error(`response is ${declared} bytes, over the ${maxBytes} byte limit`);
    }
  }
  if (!res.body) return Buffer.alloc(0);
  const chunks: Buffer[] = [];
  let total = 0;
  for await (const chunk of res.body) {
    const buf = Buffer.from(chunk);
    if (total + buf.length > maxBytes) {
      if (truncate) {
        chunks.push(buf.subarray(0, maxBytes - total));
        await res.body.cancel().catch(() => {});
        break;
      }
      await res.body.cancel().catch(() => {});
      throw new Error(`response exceeded ${maxBytes} bytes`);
    }
    chunks.push(buf);
    total += buf.length;
  }
  return Buffer.concat(chunks);
};

export interface TwitterClientConfig {
  username?: string; authToken?: string; ct0?: string; identityPrivateKey?: string;
  signingPrivateKey?: string; publicKeyVersion?: string;
  conversationKeys?: Record<string, { key: string; version: string }>;
  pollIntervalMs?: number; groupOnly?: boolean; conversationIds?: string[]; proxy?: string;
  maxMediaBytes?: number; mediaCacheTtlHours?: number; ffmpegPath?: string; gifTargetBytes?: number;
}
export interface XChatUserInfo { userId: string; screenName?: string; name?: string; avatarUrl?: string; }
interface ConversationKeyEntry { version: string; key: Buffer; }
interface XChatConversationState {
  conversationId: string; isGroup: boolean; name?: string; conversationToken?: string;
  participantIds: string[]; latestKeyVersion?: string; keys: Map<string, Buffer>;
}
interface DecodedXChatEvent {
  sequenceId: string; messageId: string; senderId: string; conversationId: string;
  conversationToken?: string; timestampMs: number; signaturePublicKeyVersion?: string;
  messageCreate?: { encryptedContents: Buffer; conversationKeyVersion: string; contentsEncryptionVersion: number; };
  keyChange?: { keyVersion: string; participantKeys: Array<{ userId: string; encryptedKeyB64: string; publicKeyVersion?: string }>; };
}
export type FetchFunction = (input: string, init?: UndiciRequestInit) => Promise<UndiciResponse>;
export interface TwitterClientOptions { config?: TwitterClientConfig; fetchImpl?: FetchFunction; }

const setCapped = <K, V>(map: Map<K, V>, key: K, value: V, limit = MAX_TRACKED_MESSAGES) => {
  map.set(key, value);
  if (map.size > limit) map.delete(map.keys().next().value!);
};

export const decodeXChatEncodedEvent = (encodedBase64: string): DecodedXChatEvent | null => {
  try {
    const { fields } = decodeThriftStruct(Buffer.from(encodedBase64, 'base64'));
    const sequenceId = thriftStr(fields[1]) ?? '';
    const timestampMs = Number(thriftStr(fields[6]));
    const payload = fields[7] as ThriftStructMap | undefined;
    const signature = fields[9] as ThriftStructMap | undefined;
    const result: DecodedXChatEvent = {
      sequenceId,
      messageId: thriftStr(fields[2]) ?? sequenceId,
      senderId: thriftStr(fields[3]) ?? '',
      conversationId: thriftStr(fields[4]) ?? '',
      conversationToken: thriftStr(fields[5]),
      timestampMs: Number.isFinite(timestampMs) && timestampMs > 0 ? timestampMs : Date.now(),
      signaturePublicKeyVersion: signature ? thriftStr(signature[2]) : undefined,
    };
    const create = payload?.[1] as ThriftStructMap | undefined;
    if (create && Buffer.isBuffer(create[100])) {
      result.messageCreate = {
        encryptedContents: create[100],
        conversationKeyVersion: thriftStr(create[101]) ?? '',
        contentsEncryptionVersion: typeof create[112] === 'number' ? create[112] : 0,
      };
    }
    const kc = payload?.[3] as ThriftStructMap | undefined;
    const keyVersion = kc ? thriftStr(kc[1]) ?? '' : '';
    if (kc && keyVersion) {
      result.keyChange = {
        keyVersion,
        participantKeys: ((kc[2] as ThriftStructMap[] | undefined) ?? [])
          .map((i) => ({ userId: thriftStr(i[1]) ?? '', encryptedKeyB64: thriftStr(i[2]) ?? '', publicKeyVersion: thriftStr(i[3]) }))
          .filter((i) => i.userId && i.encryptedKeyB64),
      };
    }
    return result;
  } catch {
    return null;
  }
};

const parseRawKeyBuffer = (input: string): Buffer => {
  const t = input.trim();
  return /^[0-9a-fA-F]{64}$/.test(t) ? Buffer.from(t, 'hex') : Buffer.from(t.replace(/-/g, '+').replace(/_/g, '/'), 'base64');
};

export class TwitterGroupClient extends EventEmitter implements GenericClient {
  private readonly customConfig?: TwitterClientConfig;
  private readonly fetchImpl: FetchFunction;
  private readonly hasCustomFetch: boolean;
  private dispatcher?: ProxyAgent;
  private authToken = '';
  private ct0 = '';
  private selfUserId = '';
  private selfScreenName = '';
  private selfDisplayName = '';
  private publicKeyVersion = '';
  private identityPrivateKey?: crypto.webcrypto.CryptoKey;
  private signingPrivateKey?: crypto.webcrypto.CryptoKey;
  private maxSequenceId?: string;
  private messagePullVersion = DEFAULT_MESSAGE_PULL_VERSION;
  private running = false;
  private initialized = false;
  private pollTimer?: ReturnType<typeof setTimeout>;
  private mediaCachePruneTimer?: ReturnType<typeof setInterval>;
  private ffmpeg?: FfmpegInfo;
  private abortController?: AbortController;
  private consecutiveErrors = 0;
  private lastPollErrorKey = '';
  private rateLimitRemaining?: number;
  private rateLimitResetMs?: number;

  private usersCache = new Map<string, XChatUserInfo>();
  private conversations = new Map<string, XChatConversationState>();
  private processedEventIds = new Set<string>();
  private sequenceIdByMessageId = new Map<string, string>();
  private messageIdBySequenceId = new Map<string, string>();
  private quoteByMessageId = new Map<string, { senderId: string; text: string }>();
  private outgoingReactionUsers = new Map<string, Set<string>>();
  private editContextByMessageId = new Map<string, XChatEditContext>();
  private warnedMissingKeyConversations = new Set<string>();

  public constructor(options: TwitterClientOptions = {}) {
    super();
    this.customConfig = options.config;
    this.fetchImpl = options.fetchImpl ?? undiciFetch;
    this.hasCustomFetch = Boolean(options.fetchImpl);
  }

  private getConfig(): TwitterClientConfig {
    return this.customConfig ?? config.twitter ?? {};
  }

  public async start(): Promise<void> {
    if (this.running) await this.stop();
    const cfg = this.getConfig();
    if (!cfg.authToken || !cfg.ct0) return;

    this.authToken = cfg.authToken.trim();
    this.ct0 = cfg.ct0.trim();
    this.selfScreenName = cfg.username?.replace(/^@/, '') ?? '';
    this.publicKeyVersion = cfg.publicKeyVersion?.trim() ?? '';
    this.dispatcher = cfg.proxy ? new ProxyAgent(cfg.proxy) : undefined;
    this.abortController = new AbortController();
    this.running = true;
    this.initialized = false;
    this.consecutiveErrors = 0;
    this.lastPollErrorKey = '';

    if (cfg.identityPrivateKey) this.identityPrivateKey = await importP256PrivateKey(cfg.identityPrivateKey, 'ECDH');
    if (cfg.signingPrivateKey) this.signingPrivateKey = await importP256PrivateKey(cfg.signingPrivateKey, 'ECDSA');
    for (const [convId, entry] of Object.entries(cfg.conversationKeys ?? {})) {
      if (!entry?.key || !entry?.version) continue;
      const state = this.getOrCreateConversation(convId, convId.startsWith('g'));
      state.keys.set(entry.version, parseRawKeyBuffer(entry.key));
      state.latestKeyVersion = entry.version;
    }

    this.ffmpeg = await probeFfmpeg(cfg.ffmpegPath || 'ffmpeg');
    if (!this.ffmpeg) console.warn('[TwitterGroupClient] ffmpeg not found: GIFs are sent as links and video stickers as still previews');
    else if (!this.ffmpeg.hasLibvpxVp9) console.warn('[TwitterGroupClient] ffmpeg has no libvpx-vp9 decoder: video stickers are converted without transparency');

    void this.pruneMediaCache();
    this.mediaCachePruneTimer = setInterval(() => void this.pruneMediaCache(), MEDIA_CACHE_PRUNE_INTERVAL_MS);
    this.mediaCachePruneTimer.unref();

    const basePollMs = cfg.pollIntervalMs ?? DEFAULT_POLL_INTERVAL_MS;
    try {
      await this.initializeSession();
      this.initialized = true;
      this.scheduleNextPoll(basePollMs);
      const groups = Array.from(this.conversations.values()).filter((c) => c.isGroup);
      console.log(`[TwitterGroupClient] Started XChat client (${groups.length} group(s) discovered, ${groups.filter((g) => g.latestKeyVersion).length} unlocked)`);
    } catch (e: any) {
      if (!this.running || e?.name === 'AbortError') return;
      const retryDelay = this.recordPollFailure(e, basePollMs);
      this.lastPollErrorKey = `${e?.status ?? ''}:${e?.message ?? e}`;
      console.warn(`[TwitterGroupClient] Initial session setup failed (will retry in ${retryDelay}ms):`, e?.message ?? e);
      this.scheduleNextPoll(retryDelay);
    }
  }

  public async stop(): Promise<void> {
    this.running = false;
    this.initialized = false;
    clearTimeout(this.pollTimer);
    clearInterval(this.mediaCachePruneTimer);
    this.pollTimer = undefined;
    this.mediaCachePruneTimer = undefined;
    this.abortController?.abort();
    this.abortController = undefined;
    await this.dispatcher?.close().catch(() => {});
    this.dispatcher = undefined;
  }

  public async getChatTitle(chatId: string): Promise<string | undefined> {
    const conv = this.conversations.get(chatId);
    if (!conv) return undefined;
    if (conv.name?.trim()) return conv.name.trim();
    const otherId = conv.participantIds.find((id) => id !== this.selfUserId);
    const other = otherId ? this.usersCache.get(otherId) : undefined;
    return other?.name || other?.screenName || undefined;
  }

  private buildSenderFields(senderId: string) {
    const u = this.usersCache.get(senderId);
    return {
      userId: senderId,
      userHandle: u?.screenName || senderId,
      userDisplayName: u?.name || u?.screenName || senderId,
      userLink: u?.screenName ? `https://x.com/${u.screenName}` : undefined,
      userAvatarUrl: u?.avatarUrl,
    };
  }

  public async sendMessage(message: MessageToSend): Promise<GenericMessage> {
    if (!this.authToken || !this.ct0) throw new Error('TwitterGroupClient is not initialized');
    if (message.bridgedMessage?.userDisplayName) {
      prependMessageBridgingPrefix(message, `${message.bridgedMessage.userDisplayName}: `);
      applyMessageBridgingPrefix(message);
    }
    const keyEntry = this.getLatestConversationKey(message.chatId);
    if (!keyEntry) {
      throw new Error(
        this.initialized
          ? `No decrypted conversation key (cKey) available for XChat conversation ${message.chatId}`
          : `TwitterGroupClient session is not initialized yet (waiting for recovery) for XChat conversation ${message.chatId}`,
      );
    }
    if (!this.signingPrivateKey || !this.publicKeyVersion) throw new Error('TwitterGroupClient requires signingPrivateKey and publicKeyVersion to send XChat messages');
    if (!this.selfUserId) throw new Error('TwitterGroupClient selfUserId is not resolved');

    const messageId = crypto.randomUUID();
    const msgKey = deriveMessageKey(keyEntry.key, this.selfUserId, messageId);
    const attachments: XChatOutgoingAttachment[] = [];
    let attachedOriginal = false;
    const candidates = this.pickOutgoingImages(message);
    for (const candidate of candidates) {
      try {
        attachments.push(await this.uploadOutgoingImage(candidate, message.chatId, messageId, msgKey));
        attachedOriginal = candidate.isOriginal;
        break;
      } catch (e: any) {
        console.warn(`[TwitterGroupClient] Upload of the ${candidate.isOriginal ? 'image' : 'still preview'} failed:`, e?.message ?? e);
        if (e?.status === 401 || e?.status === 403 || e?.status === 429) break;
      }
    }
    if (candidates.length > 0 && attachments.length === 0) console.warn('[TwitterGroupClient] No image could be attached, sending the media as a link');

    const mediaLink = attachedOriginal ? '' : message.media?.url ?? '';
    setCapped(this.editContextByMessageId, messageId, { senderId: this.selfUserId, linkSuffix: mediaLink });
    const text = `${message.text ?? ''} ${mediaLink}`.trim();
    if (!text && attachments.length === 0) throw new Error('Cannot send empty Twitter XChat message');

    const urlEntities = extractUrlEntities(text);
    if (attachments.length === 0 && urlEntities.length > 0) {
      const previewUrl = urlEntities.find((e) => !mediaLink || e.url !== mediaLink)?.url;
      if (previewUrl) {
        const linkAttachment = await this.buildLinkAttachment(previewUrl, message.chatId, messageId, msgKey);
        if (linkAttachment) attachments.push(linkAttachment);
      }
    }

    const plaintextBuf = encodePlaintextMessageContents(text, attachments, this.resolveReplyTarget(message.messageIdReplied), urlEntities);
    const { decodedReturned, resData } = await this.sendEncryptedContents({
      chatId: message.chatId, messageId, plaintextBuf, keyEntry,
      withFranking: attachments.length === 0, shouldNotify: true, extraVariables: message.platformMessageExtra,
    });
    const returnedId = decodedReturned?.messageId || messageId;
    setCapped(this.quoteByMessageId, returnedId, { senderId: this.selfUserId, text });

    return {
      ...message, clientName: 'twitter', text, chatId: message.chatId, messageId: returnedId,
      userId: this.selfUserId,
      userHandle: this.selfScreenName || this.selfUserId,
      userDisplayName: this.selfDisplayName || this.selfScreenName || config.generalName,
      userLink: this.selfScreenName ? `https://x.com/${this.selfScreenName}` : undefined,
      unixDate: Math.floor((decodedReturned?.timestampMs ?? Date.now()) / 1000),
      platformMessage: decodedReturned ?? resData,
    };
  }

  public async editMessage(message: MessageToEdit): Promise<void> {
    try {
      const targetSequenceId = this.sequenceIdByMessageId.get(message.messageId);
      const context = this.editContextByMessageId.get(message.messageId);
      const keyEntry = this.getLatestConversationKey(message.chatId);
      if (!targetSequenceId || !keyEntry || !context || context.senderId !== this.selfUserId) return;

      if (message.bridgedMessage?.bridgingPrefix) prependMessageBridgingPrefix(message, message.bridgedMessage.bridgingPrefix);
      if (message.bridgedMessage?.userDisplayName) prependMessageBridgingPrefix(message, `${message.bridgedMessage.userDisplayName}: `);
      applyMessageBridgingPrefix(message);
      const updatedText = `${message.text ?? ''} ${context.linkSuffix ?? ''}`.trim();
      if (!updatedText) return;

      await this.sendEncryptedContents({
        chatId: message.chatId, messageId: crypto.randomUUID(),
        plaintextBuf: encodeEditContents({ targetSequenceId, targetMessageId: message.messageId, updatedText }),
        keyEntry, withFranking: false, shouldNotify: false,
      });
    } catch (e: any) {
      console.warn('[TwitterGroupClient] Failed to send edit:', e?.message ?? e);
    }
  }

  private handleIncomingEdit(conv: XChatConversationState, ev: DecodedXChatEvent, edit: XChatEditContents): void {
    const targetMessageId = edit.targetMessageId || (edit.targetSequenceId ? this.messageIdBySequenceId.get(edit.targetSequenceId) : undefined);
    const context = targetMessageId ? this.editContextByMessageId.get(targetMessageId) : undefined;
    if (!targetMessageId || !context) return;
    if (context.senderId !== ev.senderId) {
      console.warn('[TwitterGroupClient] Ignored an edit of a message by someone other than its author');
      return;
    }
    const edited: GenericMessage = {
      clientName: 'twitter', text: edit.updatedText.trim(), ...this.buildSenderFields(ev.senderId),
      chatId: conv.conversationId, messageId: targetMessageId, media: context.media,
      unixDate: Math.floor(ev.timestampMs / 1000), platformMessage: ev,
    };
    if (context.bridgingPrefix) {
      prependMessageBridgingPrefix(edited, context.bridgingPrefix);
      applyMessageBridgingPrefix(edited);
    }
    this.emit('edit-message', edited);
  }

  public async applyReaction(reaction: GenericMessageReaction): Promise<void> {
    const targetSequenceId = this.sequenceIdByMessageId.get(reaction.messageId.replace(/#\d+$/, ''));
    const keyEntry = this.getLatestConversationKey(reaction.chatId);
    if (!targetSequenceId || !keyEntry) return;

    const emoji = fullyQualifyEmoji(reaction.reaction);
    const isRemoval = Boolean(reaction.isRetracted);
    const user = reaction.userId ?? '';
    const usersKey = `${targetSequenceId}|${emoji}`;
    const users = this.outgoingReactionUsers.get(usersKey) ?? new Set<string>();
    const held = users.has(user);
    const setHeld = (hold: boolean) => {
      if (hold) users.add(user);
      else users.delete(user);
      if (users.size > 0) this.outgoingReactionUsers.set(usersKey, users);
      else this.outgoingReactionUsers.delete(usersKey);
    };
    const othersHoldIt = users.size - (held ? 1 : 0) > 0;
    setHeld(!isRemoval);
    if (held === !isRemoval || othersHoldIt) return;

    try {
      await this.sendEncryptedContents({
        chatId: reaction.chatId, messageId: crypto.randomUUID(),
        plaintextBuf: encodeReactionContents({ targetSequenceId, emoji, isRemoval }),
        keyEntry, withFranking: false,
        shouldNotify: !isRemoval && !this.conversations.get(reaction.chatId)?.isGroup,
      });
    } catch (e: any) {
      setHeld(held);
      console.warn('[TwitterGroupClient] Failed to send reaction:', e?.message ?? e);
    }
  }

  private async sendEncryptedContents(params: {
    chatId: string; messageId: string; plaintextBuf: Buffer; keyEntry: ConversationKeyEntry;
    withFranking: boolean; shouldNotify: boolean; extraVariables?: Record<string, unknown>;
  }): Promise<{ decodedReturned: DecodedXChatEvent | null; resData: unknown }> {
    const { chatId, messageId, plaintextBuf, keyEntry } = params;
    if (!this.signingPrivateKey || !this.publicKeyVersion) throw new Error('TwitterGroupClient requires signingPrivateKey and publicKeyVersion to send XChat messages');
    if (!this.selfUserId) throw new Error('TwitterGroupClient selfUserId is not resolved');

    const msgKey = deriveMessageKey(keyEntry.key, this.selfUserId, messageId);
    const encryptedContents = await encryptWithSecretBox(plaintextBuf, msgKey);
    const franking = params.withFranking ? await buildFrankingData(plaintextBuf, keyEntry.key, messageId, chatId) : undefined;
    const variables = {
      conversation_id: chatId, message_id: messageId,
      conversation_token: this.conversations.get(chatId)?.conversationToken,
      encoded_message_create_event: encodeMessageCreateEvent({
        encryptedContents, conversationKeyVersion: keyEntry.version,
        frankingTag: franking?.frankingTag, encryptedNonce: franking?.encryptedNonce, shouldNotify: params.shouldNotify,
      }),
      encoded_message_event_signature: await signAndEncodeMessageEventSignature({
        messageId, senderUserId: this.selfUserId, conversationId: chatId,
        conversationKeyVersion: keyEntry.version, encryptedContents,
        publicKeyVersion: this.publicKeyVersion, signingPrivateKey: this.signingPrivateKey,
      }),
      ...params.extraVariables,
    };

    const resData = await this.xchatRequestJson<{
      data?: { xchat_send_create_message_event?: { encoded_message_event?: string } };
      errors?: Array<{ message?: string }>;
    }>(`${XCHAT_GRAPHQL_BASE}/${QUERY_ID_SEND_MESSAGE_CREATE}/SendMessageCreateMutation`, {
      method: 'POST', headers: { 'content-type': 'application/json' }, body: JSON.stringify({ variables: JSON.stringify(variables) }),
    });
    if (resData.errors?.length) throw new Error(`XChat SendMessageCreateMutation error: ${resData.errors.map((e) => e.message).join('; ')}`);

    const encodedReturned = resData.data?.xchat_send_create_message_event?.encoded_message_event;
    const decodedReturned = encodedReturned ? decodeXChatEncodedEvent(encodedReturned) : null;
    const returnedId = decodedReturned?.messageId || messageId;
    if (decodedReturned?.sequenceId) {
      this.markEventProcessed(decodedReturned.sequenceId);
      this.trackMessageSequence(returnedId, decodedReturned.sequenceId);
    }
    this.markEventProcessed(returnedId);
    return { decodedReturned, resData };
  }

  private resolveReplyTarget(messageIdReplied: string | undefined): XChatReplyTarget | undefined {
    const messageId = messageIdReplied?.replace(/#\d+$/, '');
    const sequenceId = messageId && this.sequenceIdByMessageId.get(messageId);
    if (!messageId || !sequenceId) return undefined;
    const quote = this.quoteByMessageId.get(messageId);
    const sender = quote && this.usersCache.get(quote.senderId);
    return {
      messageId, sequenceId, senderId: quote?.senderId,
      senderDisplayName: quote?.senderId === this.selfUserId
        ? this.selfDisplayName || this.selfScreenName || undefined
        : sender?.name || sender?.screenName || undefined,
      text: quote?.text.slice(0, MAX_REPLY_QUOTE_CHARS),
    };
  }

  private trackMessageSequence(messageId: string, sequenceId: string): void {
    if (!messageId || !sequenceId || messageId === sequenceId) return;
    this.sequenceIdByMessageId.set(messageId, sequenceId);
    this.messageIdBySequenceId.set(sequenceId, messageId);
    if (this.sequenceIdByMessageId.size > MAX_TRACKED_MESSAGES) {
      const [oldestMsg, oldestSeq] = this.sequenceIdByMessageId.entries().next().value!;
      this.sequenceIdByMessageId.delete(oldestMsg);
      this.messageIdBySequenceId.delete(oldestSeq);
    }
  }

  public async fetchProxiedMedia(token: string) {
    const buffer = await readXChatMedia(token);
    return buffer ? { status: 200, contentType: sniffMediaMimeType(buffer), contentLength: String(buffer.length), buffer } : null;
  }

  public async pollOnce(): Promise<void> {
    if (!this.initialized) {
      await this.initializeSession();
      this.initialized = true;
      const groups = Array.from(this.conversations.values()).filter((c) => c.isGroup);
      console.log(`[TwitterGroupClient] Recovered XChat session (${groups.length} group(s) discovered, ${groups.filter((g) => g.latestKeyVersion).length} unlocked)`);
      return;
    }
    await this.processInboxPage(await this.fetchInitialXChatPage(this.maxSequenceId), true);
  }

  private async initializeSession(): Promise<void> {
    await this.processInboxPage(await this.fetchInitialXChatPage(undefined), false);
  }

  private async fetchInitialXChatPage(maxLocalSequenceId?: string): Promise<any> {
    const variables: Record<string, any> = {
      query_settings: { conversation_event_limit: 50, inbox_conversation_event_limit: 10, inbox_conversation_limit: 20, user_event_limit: 100 },
      message_pull_version: this.messagePullVersion,
      include_all_group_member_user_objects: true,
      include_participants_results_for_inbox_preview: true,
      ...(maxLocalSequenceId ? { max_local_sequence_id: maxLocalSequenceId } : {}),
    };
    const url = `${XCHAT_GRAPHQL_BASE}/${QUERY_ID_GET_INITIAL_PAGE}/GetInitialXChatPageQuery?variables=${encodeURIComponent(JSON.stringify(variables))}&features=${encodeURIComponent(JSON.stringify({ android_profile_dark_images_fetch_enabled: false }))}`;
    const data = await this.xchatRequestJson<{ data?: { get_initial_chat_page?: any }; errors?: any[] }>(
      url, { method: 'GET', signal: this.abortController?.signal }, true,
    );
    if (data.errors?.length && !data.data?.get_initial_chat_page) throw new Error(`GetInitialXChatPageQuery failed: ${JSON.stringify(data.errors)}`);
    if (!data.data?.get_initial_chat_page) throw new Error('GetInitialXChatPageQuery returned empty get_initial_chat_page');
    return data.data.get_initial_chat_page;
  }

  private async dispatchDecodedEvent(conv: XChatConversationState, ev: DecodedXChatEvent, emitEvents: boolean): Promise<void> {
    if (ev.sequenceId) this.advanceMaxSequenceId(ev.sequenceId);
    if (ev.conversationToken) conv.conversationToken = ev.conversationToken;
    if (!this.publicKeyVersion && ev.senderId === this.selfUserId && ev.signaturePublicKeyVersion) {
      this.publicKeyVersion = ev.signaturePublicKeyVersion;
    }
    if (ev.keyChange) await this.handleKeyChangeEvent(conv, ev);
    if (ev.messageCreate) await this.handleMessageCreateEvent(conv, ev, emitEvents);
  }

  private async processInboxPage(page: any, emitEvents: boolean): Promise<void> {
    if (page.max_user_sequence_id) this.advanceMaxSequenceId(String(page.max_user_sequence_id));
    if (typeof page.message_pull_version === 'number') this.messagePullVersion = page.message_pull_version;

    if (Array.isArray(page.encoded_message_events) && page.encoded_message_events.length > 0) {
      console.log(`[TwitterGroupClient] Delta poll received ${page.encoded_message_events.length} event(s)`);
      const events = (page.encoded_message_events as unknown[])
        .filter((ev): ev is string => typeof ev === 'string')
        .map(decodeXChatEncodedEvent)
        .filter((ev): ev is DecodedXChatEvent => ev !== null)
        .sort((a, b) => a.sequenceId && b.sequenceId && a.sequenceId !== b.sequenceId
          ? (BigInt(a.sequenceId) < BigInt(b.sequenceId) ? -1 : 1) : a.timestampMs - b.timestampMs);
      for (const ev of events) {
        if (ev.sequenceId) this.advanceMaxSequenceId(ev.sequenceId);
        if (ev.conversationId) await this.dispatchDecodedEvent(this.getOrCreateConversation(ev.conversationId, ev.conversationId.startsWith('g')), ev, emitEvents);
      }
    }

    const items: any[] = page.items ?? [];
    if (items.length === 0) return;

    for (const item of items) {
      const d = item.conversation_detail;
      const convId: string | undefined = d?.conversation_id;
      if (!convId) continue;
      const conv = this.getOrCreateConversation(convId, d.__typename === 'XChatGroupConversationDetail' || convId.startsWith('g'));
      if (d.group_metadata?.group_invite_details?.group_name) conv.name = d.group_metadata.group_invite_details.group_name;
      this.cacheUsersFromResults(d.participants_results);
      this.cacheUsersFromResults(d.group_members_results);
      if (d.group_created_by_user_results) this.cacheUsersFromResults([d.group_created_by_user_results]);
      const memberIds = [...(d.group_members_results ?? []), ...(d.participants_results ?? [])].map((u: any) => String(u.rest_id)).filter(Boolean);
      if (memberIds.length > 0) conv.participantIds = Array.from(new Set(memberIds));
    }
    if (!this.selfUserId) this.inferSelfUserId();

    for (const item of items) {
      const d = item.conversation_detail;
      const convId: string | undefined = d?.conversation_id;
      if (!convId) continue;
      const conv = this.getOrCreateConversation(convId, d.__typename === 'XChatGroupConversationDetail' || convId.startsWith('g'));
      for (const rawEv of (item.latest_conversation_key_change_events ?? []) as unknown[]) {
        const decoded = typeof rawEv === 'string' ? decodeXChatEncodedEvent(rawEv) : null;
        if (decoded) await this.dispatchDecodedEvent(conv, { ...decoded, messageCreate: undefined }, false);
      }
      const messages = ((item.latest_message_events ?? []) as unknown[])
        .filter((ev): ev is string => typeof ev === 'string')
        .map(decodeXChatEncodedEvent)
        .filter((ev): ev is DecodedXChatEvent => ev !== null)
        .sort((a, b) => a.timestampMs - b.timestampMs);
      for (const ev of messages) await this.dispatchDecodedEvent(conv, ev, emitEvents);
    }
  }

  private advanceMaxSequenceId(seqId: string): void {
    if (/^\d+$/.test(seqId) && (!this.maxSequenceId || BigInt(seqId) > BigInt(this.maxSequenceId))) {
      this.maxSequenceId = seqId;
    }
  }

  private async handleKeyChangeEvent(conv: XChatConversationState, ev: DecodedXChatEvent): Promise<void> {
    const kc = ev.keyChange;
    if (!kc) return;
    const myEntry = kc.participantKeys.find((p) => p.userId === this.selfUserId);
    if (myEntry?.publicKeyVersion && !this.publicKeyVersion) this.publicKeyVersion = myEntry.publicKeyVersion;
    if (conv.keys.has(kc.keyVersion)) { conv.latestKeyVersion = kc.keyVersion; return; }
    if (!myEntry || !this.identityPrivateKey) return;
    try {
      const unwrapped = await unwrapConversationKey(Buffer.from(myEntry.encryptedKeyB64, 'base64'), this.identityPrivateKey);
      if (unwrapped?.length === 32) { conv.keys.set(kc.keyVersion, unwrapped); conv.latestKeyVersion = kc.keyVersion; }
    } catch (e: any) {
      console.warn('[TwitterGroupClient] Failed to unwrap conversation key:', e?.message ?? e);
    }
  }

  private async handleMessageCreateEvent(conv: XChatConversationState, ev: DecodedXChatEvent, emitEvents: boolean): Promise<void> {
    this.trackMessageSequence(ev.messageId, ev.sequenceId);
    const dedupeKey = ev.sequenceId || ev.messageId;
    if (!dedupeKey || this.processedEventIds.has(dedupeKey) || this.processedEventIds.has(ev.messageId)) return;
    this.markEventProcessed(dedupeKey);
    if (ev.messageId) this.markEventProcessed(ev.messageId);
    if (!emitEvents || !this.shouldHandleConversation(conv) || ev.senderId === this.selfUserId || !ev.messageCreate) return;

    const mc = ev.messageCreate;
    const cKey = conv.keys.get(mc.conversationKeyVersion) ?? this.getLatestConversationKey(conv.conversationId)?.key;
    if (!cKey) {
      if (!this.warnedMissingKeyConversations.has(conv.conversationId)) {
        this.warnedMissingKeyConversations.add(conv.conversationId);
        console.warn('[TwitterGroupClient] Received encrypted message but no decryption key is configured. Please set twitter.identityPrivateKey (or twitter.conversationKeys) in config.json.');
      }
      return;
    }

    const messageKey = deriveMessageKey(cKey, ev.senderId, ev.messageId);
    const declaresMessageKey = mc.contentsEncryptionVersion >= 1;
    let usesMessageKey = declaresMessageKey;
    let decrypted = await decryptWithSecretBox(mc.encryptedContents, declaresMessageKey ? messageKey : cKey);
    if (!decrypted) {
      decrypted = await decryptWithSecretBox(mc.encryptedContents, declaresMessageKey ? cKey : messageKey);
      usesMessageKey = !declaresMessageKey;
    }
    if (!decrypted) {
      console.warn(`[TwitterGroupClient] Failed to decrypt incoming message (contents encryption v${mc.contentsEncryptionVersion})`);
      return;
    }

    const edit = decodeEditContents(decrypted);
    if (edit) { this.handleIncomingEdit(conv, ev, edit); return; }

    const reaction = decodeReactionContents(decrypted);
    if (reaction) {
      const targetMessageId = this.messageIdBySequenceId.get(reaction.targetSequenceId);
      if (!targetMessageId) return;
      const reactor = this.usersCache.get(ev.senderId);
      this.emit('reaction', {
        clientName: 'twitter', chatId: conv.conversationId, messageId: targetMessageId,
        reaction: reaction.emoji, isRetracted: reaction.isRemoval || undefined,
        userId: ev.senderId, userDisplayName: reactor?.name || reactor?.screenName || ev.senderId,
      } satisfies GenericMessageReaction);
      return;
    }

    const { text, forwardedText, links, mediaAttachments, replyMessageId, replySequenceId, replySenderId } = decodePlaintextMessageContents(decrypted);
    let trimmedText = [forwardedText?.trim(), text.trim()].filter(Boolean).join('\n\n');
    for (const link of links) if (!trimmedText.includes(link)) trimmedText = trimmedText ? `${trimmedText}\n${link}` : link;

    const mediaList: GenericMedia[] = [];
    const notes: string[] = [];
    for (const attachment of mediaAttachments) {
      const typeName = XCHAT_MEDIA_TYPE_NAMES[attachment.mediaType ?? XCHAT_MEDIA_TYPE_IMAGE] ?? 'unknown';
      if ((attachment.mediaType ?? XCHAT_MEDIA_TYPE_IMAGE) !== XCHAT_MEDIA_TYPE_IMAGE) {
        notes.push(`[不支持的附件: ${typeName}]`);
        continue;
      }
      try {
        mediaList.push(await this.fetchIncomingMedia(conv.conversationId, ev.messageId, attachment, cKey, usesMessageKey ? messageKey : undefined));
      } catch (e: any) {
        console.warn('[TwitterGroupClient] Failed to fetch incoming media:', e?.message ?? e);
        notes.push('[图片获取失败]');
      }
    }
    if (!trimmedText && mediaList.length === 0 && notes.length === 0) return;

    const baseMessage: GenericMessage = {
      clientName: 'twitter', text: trimmedText, ...this.buildSenderFields(ev.senderId),
      chatId: conv.conversationId, messageId: ev.messageId, unixDate: Math.floor(ev.timestampMs / 1000), platformMessage: ev,
    };
    const messageIdReplied = replyMessageId || (replySequenceId ? this.messageIdBySequenceId.get(replySequenceId) : undefined);
    if (messageIdReplied) {
      const repliedSenderId = replySenderId || this.quoteByMessageId.get(messageIdReplied)?.senderId;
      const repliedUser = repliedSenderId ? this.usersCache.get(repliedSenderId) : undefined;
      Object.assign(baseMessage, {
        messageIdReplied, userIdReplied: repliedSenderId,
        userNameReplied: repliedUser?.name || repliedUser?.screenName || undefined,
        userLinkReplied: repliedUser?.screenName ? `https://x.com/${repliedUser.screenName}` : undefined,
      });
    }
    setCapped(this.quoteByMessageId, ev.messageId, { senderId: ev.senderId, text: trimmedText });

    const [firstMedia, ...moreMedia] = mediaList;
    const firstMessage: GenericMessage = { ...baseMessage, media: firstMedia };
    const firstPrefix = [forwardedText ? '[转发]' : '', ...notes, firstMedia ? (firstMedia.type === 'photo' ? '[图片]' : '[文件]') : ''].filter(Boolean).join(' ');
    if (firstPrefix) prependMessageBridgingPrefix(firstMessage, `${firstPrefix} `);
    this.emit('message', firstMessage);
    setCapped(this.editContextByMessageId, ev.messageId, { senderId: ev.senderId, bridgingPrefix: firstPrefix ? `${firstPrefix} ` : undefined, media: firstMedia });

    moreMedia.forEach((media, index) => {
      const followUp: GenericMessage = { ...baseMessage, text: '', messageId: `${ev.messageId}#${index + 1}`, media };
      prependMessageBridgingPrefix(followUp, `${media.type === 'photo' ? '[图片]' : '[文件]'} `);
      this.emit('message', followUp);
    });
  }

  private async fetchIncomingMedia(
    conversationId: string, messageId: string, attachment: XChatMediaAttachment, cKey: Buffer, messageKey: Buffer | undefined,
  ): Promise<GenericMedia> {
    const maxBytes = this.getConfig().maxMediaBytes ?? DEFAULT_MAX_MEDIA_BYTES;
    if (attachment.filesizeBytes !== undefined && attachment.filesizeBytes > maxBytes) {
      throw new Error(`attachment is ${attachment.filesizeBytes} bytes, over the ${maxBytes} byte limit`);
    }
    const encrypted = await this.downloadXChatMedia(conversationId, attachment.mediaHashKey, maxBytes);
    const candidateKeys = messageKey ? [deriveAttachmentKey(messageKey, resolveAttachmentId(attachment, messageId)), cKey] : [cKey];
    let plaintext: Buffer | null = null;
    for (const key of candidateKeys) {
      plaintext = await decryptSecretStream(encrypted, key);
      if (plaintext) break;
    }
    if (!plaintext) throw new Error('media decryption failed');
    if (attachment.plaintextSha256 && !crypto.createHash('sha256').update(plaintext).digest().equals(attachment.plaintextSha256)) {
      throw new Error('decrypted media does not match the plaintext_sha256 of the message');
    }
    const mimeType = sniffMediaMimeType(plaintext, attachment.filename);
    const token = await storeXChatMedia(plaintext);
    const ext = mime.extension(mimeType);
    return {
      type: mimeType.startsWith('image/') ? 'photo' : 'file',
      url: `${getServerRoot()}/xmedia/${token}${ext ? `.${ext}` : ''}`,
      mimeType, size: plaintext.length, width: attachment.width, height: attachment.height,
      fetchData: async () => {
        const cached = await readXChatMedia(token);
        if (!cached) throw new Error('cached XChat media has expired');
        return cached;
      },
    };
  }

  private pickOutgoingImages(message: MessageToSend): OutgoingImageCandidate[] {
    const { media } = message;
    if (!media) return message.bridgedMessage?.stickerPreview ? [{ source: message.bridgedMessage.stickerPreview, isOriginal: false }] : [];
    if (media.type === 'photo') return [{ source: media, isOriginal: true }];
    if (media.type === 'sticker') {
      const isVideo = media.mimeType.startsWith('video/');
      return [
        ...(!isVideo ? [{ source: media, isOriginal: true }] : []),
        ...(isVideo && this.ffmpeg ? [{ source: media, isOriginal: true, gifProfiles: STICKER_GIF_PROFILES }] : []),
        ...(media.thumbnail ? [{ source: media.thumbnail, isOriginal: false }] : []),
      ];
    }
    if (media.type === 'video' && media.isAnimation && (this.ffmpeg || media.mimeType === 'image/gif')) {
      return [{ source: media, isOriginal: true, gifProfiles: ANIMATION_GIF_PROFILES }];
    }
    return [];
  }

  private async convertToGif(clip: Buffer, profiles: GifProfile[], maxBytes: number): Promise<Buffer> {
    if (!this.ffmpeg) throw new Error('ffmpeg is not available');
    const targetBytes = Math.min(this.getConfig().gifTargetBytes || DEFAULT_GIF_TARGET_BYTES, maxBytes);
    let smallest: Buffer | undefined;
    for (const profile of profiles) {
      const gif = await transcodeToGif(this.ffmpeg, clip, profile);
      if (gif.length <= targetBytes) return gif;
      if (!smallest || gif.length < smallest.length) smallest = gif;
    }
    if (smallest && smallest.length <= maxBytes) return smallest;
    throw new Error(`the converted GIF is ${smallest?.length ?? 0} bytes, over the ${maxBytes} byte limit`);
  }

  private async uploadOutgoingImage(
    candidate: OutgoingImageCandidate, conversationId: string, messageId: string, messageKey: Buffer,
  ): Promise<XChatOutgoingMediaAttachment> {
    const media = candidate.source;
    const maxBytes = this.getConfig().maxMediaBytes ?? DEFAULT_MAX_MEDIA_BYTES;
    if (media.size !== undefined && media.size > maxBytes) throw new Error(`image is ${media.size} bytes, over the ${maxBytes} byte limit`);

    let plaintext = await this.loadOutgoingMedia(media, maxBytes);
    if (candidate.gifProfiles && sniffMediaMimeType(plaintext) !== 'image/gif') {
      plaintext = await this.convertToGif(plaintext, candidate.gifProfiles, Math.min(MAX_GIF_BYTES, maxBytes));
    }
    const mimeType = sniffMediaMimeType(plaintext);
    if (!UPLOADABLE_IMAGE_MIME_TYPES.includes(mimeType)) throw new Error(`unsupported image format ${mimeType}`);
    const size = probeImageSize(plaintext);
    if (!size) throw new Error('could not read the image dimensions');

    const encrypted = await encryptSecretStream(plaintext, deriveAttachmentKey(messageKey, messageId));
    const mediaHashKey = await this.uploadXChatMedia(conversationId, messageId, encrypted);
    return {
      mediaHashKey, attachmentId: messageId,
      mediaType: mimeType === 'image/gif' ? XCHAT_MEDIA_TYPE_GIF : XCHAT_MEDIA_TYPE_IMAGE,
      width: size.width, height: size.height, filesizeBytes: encrypted.length,
      filename: `image.${mime.extension(mimeType) || 'bin'}`,
      plaintextSha256: crypto.createHash('sha256').update(plaintext).digest(),
    };
  }

  private async canFetchExternalUrl(rawUrl: string): Promise<URL | undefined> {
    let parsed: URL;
    try {
      parsed = new URL(rawUrl);
    } catch {
      return undefined;
    }
    if (parsed.protocol !== 'http:' && parsed.protocol !== 'https:') return undefined;
    if (this.hasCustomFetch) return parsed;
    if (isPrivateOrLocalHost(parsed.hostname)) return undefined;
    if (!this.dispatcher && net.isIP(parsed.hostname.replace(/^\[|\]$/g, '')) === 0) {
      try {
        const records = await dns.lookup(parsed.hostname, { all: true });
        if (records.length === 0 || records.some((r) => isPrivateIp(r.address))) return undefined;
      } catch {
        return undefined;
      }
    }
    return parsed;
  }

  private createPreviewSignal(): AbortSignal {
    const timeout = AbortSignal.timeout(LINK_PREVIEW_TIMEOUT_MS);
    return this.abortController ? AbortSignal.any([this.abortController.signal, timeout]) : timeout;
  }

  private async fetchExternalWithSafeRedirects(
    rawUrl: string, headers: Record<string, string>,
  ): Promise<{ res: UndiciResponse; finalUrl: string } | undefined> {
    let currentUrl = rawUrl;
    for (let hops = 0; hops < 4; hops++) {
      if (!(await this.canFetchExternalUrl(currentUrl))) return undefined;
      const res = await this.fetchImpl(currentUrl, {
        method: 'GET', headers, redirect: 'manual', dispatcher: this.dispatcher, signal: this.createPreviewSignal(),
      });
      if (res.status >= 300 && res.status < 400) {
        const location = res.headers.get('location');
        await res.body?.cancel().catch(() => {});
        if (!location) return undefined;
        try { currentUrl = new URL(location, currentUrl).toString(); } catch { return undefined; }
        continue;
      }
      return { res, finalUrl: currentUrl };
    }
    return undefined;
  }

  private async fetchLinkMetadata(url: string): Promise<{ displayTitle?: string; bannerUrl?: string; faviconUrl?: string }> {
    const fetched = await this.fetchExternalWithSafeRedirects(url, {
      accept: 'text/html,application/xhtml+xml;q=0.9,*/*;q=0.1',
      'user-agent': TWITTER_USER_AGENT,
    });
    if (!fetched) return {};
    const { res, finalUrl } = fetched;
    if (!res.ok) { await res.body?.cancel().catch(() => {}); return {}; }
    const contentType = res.headers.get('content-type') ?? '';
    if (!/text\/html|application\/xhtml\+xml/i.test(contentType)) {
      await res.body?.cancel().catch(() => {});
      return {};
    }
    const html = (await readResponseWithLimit(res, LINK_PREVIEW_MAX_HTML_BYTES, true)).toString('utf8');
    const $ = cheerio.load(html);
    const meta = (selector: string) => $(selector).first().attr('content')?.trim() || undefined;
    const resolveAsset = (raw?: string) => {
      if (!raw) return undefined;
      try { return new URL(raw, finalUrl).toString(); } catch { return undefined; }
    };
    const rawTitle = meta('meta[property="og:title"]') || meta('meta[name="twitter:title"]') || $('title').first().text().trim() || undefined;
    const displayTitle = rawTitle ? rawTitle.replace(/\s+/g, ' ').slice(0, 200) : undefined;
    const bannerUrl = resolveAsset(
      meta('meta[property="og:image"]') || meta('meta[property="og:image:secure_url"]') || meta('meta[name="twitter:image"]') || meta('meta[name="twitter:image:src"]'),
    );
    const iconLinks = $('link[rel][href]').toArray();
    const findIcon = (predicate: (tokens: string[]) => boolean) =>
      iconLinks
        .find((el) => predicate(($(el).attr('rel') ?? '').toLowerCase().split(/\s+/).filter(Boolean)))
        ?.attribs?.href?.trim();
    const faviconUrl = resolveAsset(
      findIcon((t) => t.includes('apple-touch-icon') || t.includes('apple-touch-icon-precomposed')) ||
      findIcon((t) => t.includes('icon')),
    );
    return { displayTitle, bannerUrl, faviconUrl };
  }

  private async uploadLinkPreviewImage(
    imageUrl: string, conversationId: string, messageId: string, messageKey: Buffer,
  ): Promise<XChatOutgoingUrlImage | undefined> {
    try {
      const fetched = await this.fetchExternalWithSafeRedirects(imageUrl, {
        accept: 'image/*,*/*;q=0.1',
        'user-agent': TWITTER_USER_AGENT,
      });
      if (!fetched) return undefined;
      const { res } = fetched;
      if (!res.ok) { await res.body?.cancel().catch(() => {}); return undefined; }
      const plaintext = await readResponseWithLimit(res, LINK_PREVIEW_MAX_IMAGE_BYTES);
      if (plaintext.length === 0) return undefined;
      const mimeType = sniffMediaMimeType(plaintext);
      if (!UPLOADABLE_IMAGE_MIME_TYPES.includes(mimeType)) return undefined;
      const size = probeImageSize(plaintext);
      const encrypted = await encryptSecretStream(plaintext, deriveAttachmentKey(messageKey, messageId));
      const mediaHashKey = await this.uploadXChatMedia(conversationId, messageId, encrypted);
      return {
        mediaHashKey,
        filesizeBytes: encrypted.length,
        filename: `preview.${mime.extension(mimeType) || 'bin'}`,
        width: size?.width,
        height: size?.height,
      };
    } catch (e: any) {
      console.warn('[TwitterGroupClient] Failed to upload link preview image:', e?.message ?? e);
      return undefined;
    }
  }

  private async buildLinkAttachment(
    url: string, conversationId: string, messageId: string, messageKey: Buffer,
  ): Promise<XChatOutgoingPostAttachment | XChatOutgoingUrlAttachment | undefined> {
    const postMatch = X_POST_URL_RE.exec(url);
    if (postMatch) return { kind: 'post', restId: postMatch[1], postUrl: url, attachmentId: messageId };
    try {
      const { displayTitle, bannerUrl, faviconUrl } = await this.fetchLinkMetadata(url);
      const bannerImage = bannerUrl ? await this.uploadLinkPreviewImage(bannerUrl, conversationId, messageId, messageKey) : undefined;
      const faviconImage = faviconUrl && faviconUrl !== bannerUrl
        ? await this.uploadLinkPreviewImage(faviconUrl, conversationId, messageId, messageKey)
        : undefined;
      return { kind: 'url', url, displayTitle, bannerImage, faviconImage, attachmentId: messageId };
    } catch (e: any) {
      console.warn('[TwitterGroupClient] Failed to hydrate link preview metadata:', e?.message ?? e);
      return { kind: 'url', url, attachmentId: messageId };
    }
  }

  private async loadOutgoingMedia(media: GenericMedia | GenericMediaThumbnail, maxBytes: number): Promise<Buffer> {
    let data: Buffer;
    if (media.fetchData) {
      data = await media.fetchData();
    } else {
      const res = await this.fetchImpl(media.url, { method: 'GET', signal: this.abortController?.signal });
      if (!res.ok) { await res.body?.cancel().catch(() => {}); throw new Error(`could not read the image (HTTP ${res.status})`); }
      data = Buffer.from(await res.arrayBuffer());
    }
    if (data.length === 0 || data.length > maxBytes) throw new Error(`image is ${data.length} bytes, outside the 1..${maxBytes} byte range`);
    return data;
  }

  private async uploadXChatMedia(conversationId: string, messageId: string, encrypted: Buffer): Promise<string> {
    const mutate = async <T>(queryId: string, operationName: string, variables: Record<string, unknown>) => {
      const res = await this.xchatRequestJson<{ data?: T; errors?: Array<{ message?: string }> }>(
        `${XCHAT_GRAPHQL_BASE}/${queryId}/${operationName}`,
        {
          method: 'POST', headers: { 'content-type': 'application/json' },
          body: JSON.stringify({ operationName, variables, extensions: { persistedQuery: { version: 1, sha256Hash: queryId } } }),
          signal: this.abortController?.signal,
        },
      );
      if (res.errors?.length) throw new Error(`${operationName} error: ${res.errors.map((e) => e.message).join('; ')}`);
      return res.data;
    };

    const init = (await mutate<{ xchat_initialize_media_upload?: { resume_upload_url?: string; media_hash_key?: string; resume_id?: string; upload_error?: string } }>(
      QUERY_ID_INITIALIZE_MEDIA_UPLOAD, 'InitializeXChatMediaUploadMutation',
      { conversation_id: conversationId, message_id: messageId, total_bytes: String(encrypted.length) },
    ))?.xchat_initialize_media_upload;
    if (init?.upload_error) throw new Error(`upload refused: ${init.upload_error}`);
    if (!init?.resume_upload_url?.startsWith('/') || !init.media_hash_key || !init.resume_id) throw new Error('upload initialization returned no upload target');

    let numParts = 0;
    for (let offset = 0; offset < encrypted.length; offset += XCHAT_MEDIA_UPLOAD_PART_BYTES) {
      const res = await this.fetchImpl(`${XCHAT_MEDIA_TON_BASE}${init.resume_upload_url}&partNumber=${numParts}`, {
        method: 'POST', headers: { ...this.buildTonHeaders(), 'content-type': 'application/octet-stream' },
        body: encrypted.subarray(offset, offset + XCHAT_MEDIA_UPLOAD_PART_BYTES),
        dispatcher: this.dispatcher, signal: this.abortController?.signal,
      });
      await res.body?.cancel().catch(() => {});
      if (res.status > 204) throw new Error(`upload of part ${numParts} failed (HTTP ${res.status})`);
      numParts += 1;
    }

    const fin = await mutate<{ xchat_finalize_media_upload?: { upload_error?: string } }>(
      QUERY_ID_FINALIZE_MEDIA_UPLOAD, 'FinalizeXChatMediaUploadMutation',
      { conversation_id: conversationId, message_id: messageId, media_hash_key: init.media_hash_key, resume_id: init.resume_id, num_parts: String(numParts), ttl_msec: null },
    );
    if (fin?.xchat_finalize_media_upload?.upload_error) throw new Error(`upload not finalized: ${fin.xchat_finalize_media_upload.upload_error}`);
    return init.media_hash_key;
  }

  private buildTonHeaders(): Record<string, string> {
    return {
      authorization: `Bearer ${TWITTER_WEB_BEARER_TOKEN}`,
      cookie: `auth_token=${this.authToken}; ct0=${this.ct0}`,
      'x-csrf-token': this.ct0,
      accept: '*/*',
      origin: 'https://x.com',
      referer: 'https://x.com/',
      'user-agent': TWITTER_USER_AGENT,
    };
  }

  private async downloadXChatMedia(conversationId: string, mediaHashKey: string, maxBytes: number): Promise<Buffer> {
    const esc = (s: string) => encodeURIComponent(s).replace(/%3A/gi, ':');
    const res = await this.fetchImpl(`${XCHAT_MEDIA_DOWNLOAD_BASE}/${esc(conversationId)}/${esc(mediaHashKey)}`, {
      method: 'GET', headers: this.buildTonHeaders(), dispatcher: this.dispatcher, signal: this.abortController?.signal,
    });
    if (!res.ok) { await res.body?.cancel().catch(() => {}); throw new Error(`media download failed (HTTP ${res.status})`); }
    const maxEncryptedBytes = Math.ceil(maxBytes * 1.02) + 64;
    const declared = Number(res.headers.get('content-length') ?? 0);
    if (declared > maxEncryptedBytes) { await res.body?.cancel().catch(() => {}); throw new Error(`media is ${declared} bytes, over the ${maxBytes} byte limit`); }
    const encrypted = Buffer.from(await res.arrayBuffer());
    if (encrypted.length > maxEncryptedBytes) throw new Error(`media is ${encrypted.length} bytes, over the ${maxBytes} byte limit`);
    return encrypted;
  }

  private async pruneMediaCache(): Promise<void> {
    const ttlHours = this.getConfig().mediaCacheTtlHours ?? DEFAULT_MEDIA_CACHE_TTL_HOURS;
    try {
      const removed = await pruneXChatMediaCache(ttlHours * 60 * 60 * 1000);
      if (removed > 0) console.log(`[TwitterGroupClient] Pruned ${removed} cached media file(s) older than ${ttlHours}h`);
    } catch (e: any) {
      console.warn('[TwitterGroupClient] Failed to prune media cache:', e?.message ?? e);
    }
  }

  private getOrCreateConversation(conversationId: string, isGroup: boolean): XChatConversationState {
    let state = this.conversations.get(conversationId);
    if (!state) {
      state = { conversationId, isGroup, participantIds: [], keys: new Map() };
      this.conversations.set(conversationId, state);
    } else if (isGroup) state.isGroup = true;
    return state;
  }

  private getLatestConversationKey(conversationId: string): ConversationKeyEntry | undefined {
    const conv = this.conversations.get(conversationId);
    if (!conv || conv.keys.size === 0) return undefined;
    if (conv.latestKeyVersion && conv.keys.has(conv.latestKeyVersion)) {
      return { version: conv.latestKeyVersion, key: conv.keys.get(conv.latestKeyVersion)! };
    }
    const [version, key] = Array.from(conv.keys.entries()).slice(-1)[0];
    return { version, key };
  }

  private cacheUsersFromResults(results: any[] | undefined): void {
    if (!Array.isArray(results)) return;
    for (const item of results) {
      const userId = String(item?.rest_id ?? item?.result?.rest_id ?? '');
      if (!userId) continue;
      const core = item?.result?.core;
      const avatar = item?.result?.avatar?.image_url as string | undefined;
      const prev = this.usersCache.get(userId);
      this.usersCache.set(userId, {
        userId, screenName: core?.screen_name ?? prev?.screenName, name: core?.name ?? prev?.name,
        avatarUrl: avatar ? avatar.replace(/_normal(\.\w+)$/, '_400x400$1') : prev?.avatarUrl,
      });
    }
  }

  private inferSelfUserId(): void {
    const target = this.selfScreenName.toLowerCase();
    if (target) {
      for (const u of this.usersCache.values()) {
        if (u.screenName?.toLowerCase() === target) {
          this.selfUserId = u.userId; this.selfScreenName = u.screenName; this.selfDisplayName = u.name || u.screenName;
          return;
        }
      }
    }
    const convs = Array.from(this.conversations.values()).filter((c) => c.participantIds.length > 0);
    if (convs.length === 0) return;
    const candidates = new Set(convs[0].participantIds);
    for (const conv of convs.slice(1)) {
      const members = new Set(conv.participantIds);
      for (const id of candidates) if (!members.has(id)) candidates.delete(id);
    }
    if (candidates.size === 1) {
      const [id] = candidates;
      const u = this.usersCache.get(id);
      this.selfUserId = id;
      if (u) { this.selfScreenName = u.screenName ?? this.selfScreenName; this.selfDisplayName = u.name ?? u.screenName ?? this.selfDisplayName; }
    }
  }

  private shouldHandleConversation(conv: XChatConversationState): boolean {
    const cfg = this.getConfig();
    if (cfg.conversationIds?.length) return cfg.conversationIds.includes(conv.conversationId);
    return cfg.groupOnly !== false ? conv.isGroup : true;
  }

  private recordPollFailure(e: any, base: number): number {
    this.consecutiveErrors += 1;
    if (typeof e?.retryAfterMs === 'number' && e.retryAfterMs > 0) {
      return Math.min(e.retryAfterMs, MAX_RATE_LIMIT_WAIT_MS);
    }
    const maxBackoff = e?.status === 401 || e?.status === 403 ? AUTH_ERROR_BACKOFF_MS : MAX_BACKOFF_MS;
    return Math.min(base * Math.pow(2, Math.min(this.consecutiveErrors, 6)), maxBackoff);
  }

  private scheduleNextPoll(delayMs: number): void {
    if (!this.running) return;
    this.pollTimer = setTimeout(async () => {
      if (!this.running) return;
      const base = this.getConfig().pollIntervalMs ?? DEFAULT_POLL_INTERVAL_MS;
      let nextDelay = base;
      try {
        const hadErrors = this.consecutiveErrors;
        await this.pollOnce();
        if (hadErrors > 0) console.log(`[TwitterGroupClient] Poll recovered after ${hadErrors} error(s)`);
        this.consecutiveErrors = 0;
        this.lastPollErrorKey = '';
        nextDelay = this.computeAdaptivePollDelay(base);
      } catch (e: any) {
        if (!this.running || e?.name === 'AbortError') return;
        nextDelay = this.recordPollFailure(e, base);
        const errKey = `${e?.status ?? ''}:${e?.message ?? e}`;
        const isNewError = errKey !== this.lastPollErrorKey;
        this.lastPollErrorKey = errKey;
        const msg = `[TwitterGroupClient] Poll error #${this.consecutiveErrors} (retry in ${nextDelay}ms):`;
        if (isNewError || this.consecutiveErrors === 1 || this.consecutiveErrors === 3 || this.consecutiveErrors % 10 === 0) {
          console.warn(msg, e?.message ?? e);
        } else {
          console.log(msg, e?.message ?? e);
        }
      }
      this.scheduleNextPoll(nextDelay);
    }, delayMs);
  }

  private computeAdaptivePollDelay(baseInterval: number): number {
    if (this.rateLimitRemaining === undefined || this.rateLimitResetMs === undefined) return baseInterval;
    const timeUntilReset = this.rateLimitResetMs - Date.now();
    if (timeUntilReset <= 0) return baseInterval;
    const usable = this.rateLimitRemaining - 10;
    if (usable <= 0) {
      const waitMs = Math.min(timeUntilReset + 1000, MAX_RATE_LIMIT_WAIT_MS);
      console.warn(`[TwitterGroupClient] Poll rate-limit buffer reached (remaining=${this.rateLimitRemaining}), pausing ${waitMs}ms until reset`);
      return waitMs;
    }
    return Math.max(baseInterval, Math.min(Math.ceil(timeUntilReset / usable) + 250, 60000));
  }

  private summarizeErrorBody(rawBody: string): string {
    const trimmed = rawBody.trim();
    if (!trimmed) return '';
    try {
      const parsed = JSON.parse(trimmed) as { errors?: Array<{ code?: number; message?: string }>; detail?: string; title?: string };
      if (Array.isArray(parsed.errors) && parsed.errors.length > 0) {
        return parsed.errors
          .map((item) => [item.code !== undefined ? `code=${item.code}` : '', item.message ?? ''].filter(Boolean).join(': '))
          .filter(Boolean)
          .join('; ')
          .slice(0, 200);
      }
      if (parsed.title || parsed.detail) return [parsed.title, parsed.detail].filter(Boolean).join(': ').slice(0, 200);
    } catch {
      // Non-JSON response (e.g. Cloudflare/HTML)
    }
    return trimmed.replace(/\s+/g, ' ').slice(0, 200);
  }

  private async xchatRequestJson<T>(url: string, init: UndiciRequestInit = {}, trackPollRateLimit = false, allowCsrfRetry = true): Promise<T> {
    const res = await this.fetchImpl(url, {
      ...init,
      headers: {
        ...this.buildTonHeaders(),
        'x-twitter-auth-type': 'OAuth2Session',
        'x-twitter-active-user': 'yes',
        accept: 'application/json',
        'apollo-require-preflight': 'true',
        ...(init.headers as Record<string, string> | undefined),
      },
      dispatcher: this.dispatcher,
    });
    const setCookies: string[] = typeof (res.headers as any).getSetCookie === 'function'
      ? (res.headers as any).getSetCookie()
      : res.headers.get('set-cookie') ? [res.headers.get('set-cookie')!] : [];
    let ct0Updated = false;
    for (const c of setCookies) {
      const m = /(?:^|;\s*)ct0=([^;]+)/.exec(c);
      if (m?.[1] && m[1] !== this.ct0) { this.ct0 = m[1]; ct0Updated = true; }
    }
    if (trackPollRateLimit) {
      const rem = Number(res.headers.get('x-rate-limit-remaining'));
      const rst = Number(res.headers.get('x-rate-limit-reset'));
      if (res.headers.get('x-rate-limit-remaining') !== null && Number.isFinite(rem)) this.rateLimitRemaining = rem;
      if (res.headers.get('x-rate-limit-reset') !== null && Number.isFinite(rst)) this.rateLimitResetMs = rst * 1000;
    }
    if (res.status === 403 && ct0Updated && allowCsrfRetry) {
      await res.body?.cancel().catch(() => {});
      return await this.xchatRequestJson<T>(url, init, trackPollRateLimit, false);
    }
    const label = url.split('?')[0];
    if (res.status === 429) {
      const detail = this.summarizeErrorBody(await res.text().catch(() => ''));
      const rst = res.headers.get('x-rate-limit-reset');
      const err: any = new Error(`XChat API rate limited (429) on ${label}${detail ? `: ${detail}` : ''}`);
      err.status = 429;
      err.retryAfterMs = rst ? Math.max(5000, Number(rst) * 1000 - Date.now() + 1500) : 60000;
      throw err;
    }
    if (!res.ok) {
      const detail = this.summarizeErrorBody(await res.text().catch(() => ''));
      const err: any = new Error(`XChat API request failed (HTTP ${res.status}) on ${label}${detail ? `: ${detail}` : ''}`);
      err.status = res.status;
      throw err;
    }
    return (await res.json()) as T;
  }

  private markEventProcessed(eventId: string): void {
    this.processedEventIds.add(eventId);
    if (this.processedEventIds.size > MAX_TRACKED_MESSAGES) {
      const oldest = this.processedEventIds.values().next().value;
      if (oldest) this.processedEventIds.delete(oldest);
    }
  }
}

const TWITTER_CLIENT_SINGLETON_KEY = Symbol.for('tietie-bot.twitterClient');
const defaultTwitterClient: TwitterGroupClient =
  ((globalThis as Record<symbol, TwitterGroupClient | undefined>)[TWITTER_CLIENT_SINGLETON_KEY] ??=
    new TwitterGroupClient());

export default defaultTwitterClient;

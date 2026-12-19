import crypto from 'node:crypto';
import sodium from 'libsodium-wrappers';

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

const URL_ENTITY_RE = /https?:\/\/[^\s<>"'`]+/gi;
const TRAILING_PUNCT_RE = /[.,;:!?\]}>"'，。；：！？】》」』]+$/;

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

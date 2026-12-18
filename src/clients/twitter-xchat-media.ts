import crypto from 'node:crypto';
import fs from 'node:fs/promises';
import path from 'node:path';
import mime from 'mime-types';

/**
 * Decrypted XChat media is written here and served by /xmedia/<token>, so that bridged
 * platforms can fetch it by URL like any other media. Files are plaintext: keep the TTL short.
 */
const CACHE_DIR = path.resolve(__dirname, '../../cache/xmedia');
const TOKEN_PATTERN = /^[a-f0-9]{32}$/;

/** XChat attachments carry no mime type, so it is read from the decrypted bytes, then the filename */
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

/** Pixel size of a JPEG, PNG, GIF or WebP image, read from its header */
export const probeImageSize = (data: Uint8Array): { width: number; height: number } | undefined => {
  const buf = Buffer.from(data.buffer, data.byteOffset, data.byteLength);
  const mimeType = sniffMediaMimeType(buf);

  if (mimeType === 'image/png' && buf.length >= 24) {
    return { width: buf.readUInt32BE(16), height: buf.readUInt32BE(20) };
  }
  if (mimeType === 'image/gif' && buf.length >= 10) {
    return { width: buf.readUInt16LE(6), height: buf.readUInt16LE(8) };
  }
  if (mimeType === 'image/webp' && buf.length >= 30) {
    const format = buf.toString('latin1', 12, 16);
    if (format === 'VP8X') return { width: buf.readUIntLE(24, 3) + 1, height: buf.readUIntLE(27, 3) + 1 };
    if (format === 'VP8 ') return { width: buf.readUInt16LE(26) & 0x3fff, height: buf.readUInt16LE(28) & 0x3fff };
    if (format === 'VP8L') {
      const bits = buf.readUInt32LE(21);
      return { width: (bits & 0x3fff) + 1, height: ((bits >>> 14) & 0x3fff) + 1 };
    }
    return undefined;
  }
  if (mimeType === 'image/jpeg') {
    // Walk the segments up to the first start-of-frame marker
    let offset = 2;
    while (offset + 9 < buf.length) {
      if (buf[offset] !== 0xff) return undefined;
      const marker = buf[offset + 1];
      if (marker === 0xff) {
        offset += 1;
        continue;
      }
      const isStartOfFrame = marker >= 0xc0 && marker <= 0xcf && ![0xc4, 0xc8, 0xcc].includes(marker);
      if (isStartOfFrame) {
        return { width: buf.readUInt16BE(offset + 7), height: buf.readUInt16BE(offset + 5) };
      }
      offset += 2 + buf.readUInt16BE(offset + 2);
    }
  }
  return undefined;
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

/** Delete cached media older than maxAgeMs; returns how many files were removed */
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

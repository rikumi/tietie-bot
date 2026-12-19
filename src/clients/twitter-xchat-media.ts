import crypto from 'node:crypto';
import fs from 'node:fs/promises';
import path from 'node:path';
import { imageSize } from 'image-size';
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

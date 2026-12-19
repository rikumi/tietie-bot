import { IncomingMessage, ServerResponse } from 'http';
import { Agent, request } from 'https';
import mime from 'mime-types';
import telegramClient from '../../clients/telegram';
import { getTelegramFileId } from 'src/database/tgfile';

const telegramFileAgent = new Agent({ keepAlive: true, autoSelectFamilyAttemptTimeout: 5000 });
const UPSTREAM_TIMEOUT_MS = 30_000;

export const fetchUpstreamStream = (url: URL | string, attempts = 2): Promise<IncomingMessage> =>
  new Promise<IncomingMessage>((resolve, reject) => {
    const req = request(url, { agent: telegramFileAgent, timeout: UPSTREAM_TIMEOUT_MS });
    req.once('response', (res) => resolve(res));
    req.once('timeout', () => req.destroy(new Error(`Upstream request timed out after ${UPSTREAM_TIMEOUT_MS}ms`)));
    req.once('error', (err) => {
      if (attempts > 1) {
        fetchUpstreamStream(url, attempts - 1).then(resolve, reject);
      } else {
        reject(err);
      }
    });
    req.end();
  });

export const ROUTE = /^\/f\/([^.]+)\.([\w-]+)(\.gz)?$/;
export default async (_req: IncomingMessage, res: ServerResponse) => {
  const [id, ext, gz] = [RegExp.$1, RegExp.$2, !!RegExp.$3];
  const mimeType = mime.lookup(ext);
  if (!id || !mimeType) return void res.writeHead(404, 'Not Found').end();
  const fileId = id.length <= 20 ? await getTelegramFileId(id) : id;
  if (!fileId) return void res.writeHead(404, 'Not Found').end();
  let url: URL;
  try {
    url = await telegramClient.bot.telegram.getFileLink(fileId);
  } catch (e: any) {
    const desc = String(e?.response?.description ?? e?.message ?? '');
    if (e?.response?.error_code === 400 && /file is too big/i.test(desc)) {
      console.warn('[Server] TelegramFileHandler file is too big for Bot API download');
      return void res.writeHead(413, 'Payload Too Large').end();
    }
    throw e;
  }
  console.log('[Server] TelegramFileHandler fetching url:', url.toString().replace(/\/bot[^/]+\//, '/bot[redacted]/'));
  let fetchRes: IncomingMessage;
  try {
    fetchRes = await fetchUpstreamStream(url);
  } catch (e: any) {
    console.warn('[Server] TelegramFileHandler upstream error:', e?.message ?? e);
    return void res.writeHead(502, 'Bad Gateway').end();
  }
  if ((fetchRes.statusCode ?? 500) >= 400) {
    fetchRes.resume();
    return void res.writeHead(fetchRes.statusCode === 404 ? 404 : 502).end();
  }
  console.log('[Server] TelegramFileHandler got headers:', mimeType, fetchRes.headers['content-length']);
  const headers: Record<string, string> = {
    'content-type': mimeType,
    ...(fetchRes.headers['content-length'] ? { 'content-length': fetchRes.headers['content-length'] } : {}),
    ...(gz ? { 'content-encoding': 'gzip' } : {}),
  };
  res.writeHead(200, 'OK', headers);
  fetchRes.on('error', (e) => {
    console.warn('[Server] TelegramFileHandler stream error:', e?.message ?? e);
    if (!res.writableEnded) res.destroy();
  });
  fetchRes.pipe(res);
};

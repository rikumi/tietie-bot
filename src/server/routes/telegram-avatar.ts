import { IncomingMessage, ServerResponse } from 'http';
import telegramClient from '../../clients/telegram';
import { fetchUpstreamStream } from './telegram-file';

export const ROUTE = /^\/tavatar\/(.+)$/;
export default async (_req: IncomingMessage, res: ServerResponse) => {
  const userId = parseInt(RegExp.$1, 10);
  if (!Number.isFinite(userId)) return void res.writeHead(404, 'Not Found').end();
  const { photos } = await telegramClient.bot.telegram.getUserProfilePhotos(userId);
  const photoId = photos?.[0]?.[0]?.file_id;
  if (!photoId) return void res.writeHead(404, 'Not Found').end();
  const url = await telegramClient.bot.telegram.getFileLink(photoId);
  let fetchRes: IncomingMessage;
  try {
    fetchRes = await fetchUpstreamStream(url);
  } catch (e: any) {
    console.warn('[Server] TelegramAvatarHandler upstream error:', e?.message ?? e);
    return void res.writeHead(502, 'Bad Gateway').end();
  }
  if ((fetchRes.statusCode ?? 500) >= 400) {
    fetchRes.resume();
    return void res.writeHead(fetchRes.statusCode === 404 ? 404 : 502).end();
  }
  console.log('[Server] TelegramAvatarHandler got headers:', 'image/jpeg', fetchRes.headers['content-length']);
  const headers: Record<string, string> = {
    'content-type': 'image/jpeg',
    ...(fetchRes.headers['content-length'] ? { 'content-length': fetchRes.headers['content-length'] } : {}),
  };
  res.writeHead(200, 'OK', headers);
  fetchRes.on('error', (e) => {
    console.warn('[Server] TelegramAvatarHandler stream error:', e?.message ?? e);
    if (!res.writableEnded) res.destroy();
  });
  fetchRes.pipe(res);
};

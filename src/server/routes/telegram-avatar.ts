import { IncomingMessage, ServerResponse } from 'http';
import { request } from 'https';
import telegramClient from '../../clients/telegram';

export const ROUTE = /^\/tavatar\/(.+)$/;
export default async (_req: IncomingMessage, res: ServerResponse) => {
  const { photos } = await telegramClient.bot.telegram.getUserProfilePhotos(parseInt(RegExp.$1, 10));
  const url = await telegramClient.bot.telegram.getFileLink(photos[0][0].file_id);
  const fetchRes = await new Promise<IncomingMessage>((r) => request(url).on('response', r).end());
  console.log('[Server] TelegramFileHandler got headers:', 'image/jpeg', fetchRes.headers['content-length']);
  res.writeHead(200, 'OK', { 'content-type': 'image/jpeg', 'content-length': fetchRes.headers['content-length'] });
  fetchRes.pipe(res);
};

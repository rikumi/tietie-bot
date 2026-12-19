import { IncomingMessage, ServerResponse } from 'http';
import { request } from 'https';
import mime from 'mime-types';
import telegramClient from '../../clients/telegram';
import { getTelegramFileId } from 'src/database/tgfile';

export const ROUTE = /^\/f\/([^.]+)\.([\w-]+)(\.gz)?$/;
export default async (_req: IncomingMessage, res: ServerResponse) => {
  const [id, ext, gz] = [RegExp.$1, RegExp.$2, !!RegExp.$3];
  const mimeType = mime.lookup(ext);
  if (!id || !mimeType) return void res.writeHead(404, 'Not Found').end();
  const fileId = id.length <= 20 ? await getTelegramFileId(id) : id;
  const url = await telegramClient.bot.telegram.getFileLink(fileId);
  console.log('[Server] TelegramFileHandler fetching url:', url.toString());
  const fetchRes = await new Promise<IncomingMessage>((r) => request(url).on('response', r).end());
  console.log('[Server] TelegramFileHandler got headers:', mimeType, fetchRes.headers['content-length']);
  const headers: any = {
    'content-type': mimeType,
    'content-length': fetchRes.headers['content-length'],
    ...(gz ? { 'content-encoding': 'gzip' } : {}),
  };
  res.writeHead(200, 'OK', headers);
  fetchRes.pipe(res);
};

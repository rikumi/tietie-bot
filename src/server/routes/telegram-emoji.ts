import { IncomingMessage, ServerResponse } from 'http';
import telegramClient, { fileIdToTGSPreviewUrl, fileIdToUrl } from '../../clients/telegram';

export const ROUTE = /^\/tgmoji\/(.+)$/;
export default async (_req: IncomingMessage, res: ServerResponse) => {
  const [sticker] = await telegramClient.bot.telegram.getCustomEmojiStickers([RegExp.$1]);
  const url = sticker?.is_animated
    ? await fileIdToTGSPreviewUrl(sticker.file_id, sticker.file_unique_id!)
    : await fileIdToUrl(sticker.file_id, sticker.file_unique_id!, sticker.is_video ? 'video/webm' : 'image/jpeg');
  res.writeHead(302, 'Found', { Location: url }).end();
};

import { IncomingMessage, ServerResponse } from 'http';
import { fileIdToUrl } from '../../clients/telegram';
import { getTelegramFileId } from 'src/database/tgfile';

export const ROUTE = /^\/(tgs|tgsuniq)\/(.*?)$/;
export default async (_req: IncomingMessage, res: ServerResponse) => {
  const [isUnique, id] = [RegExp.$1 === 'tgsuniq', RegExp.$2];
  if (!id) return void res.writeHead(404, 'Not Found').end();
  const url = await fileIdToUrl(isUnique ? await getTelegramFileId(id) : id, null, 'application/json', true);
  console.log('[Server] TelegramStickerHandler fetching url:', url.toString());
  res
    .writeHead(200, 'OK', { 'content-type': 'text/html' })
    .end(
      `<!DOCTYPE html><html><head><meta charset="utf-8"><title>贴贴 Bot TGS Player</title><script src="https://unpkg.com/@dotlottie/player-component@latest/dist/dotlottie-player.mjs" type="module"></script></head><body><dotlottie-player src="${url}" background="transparent" speed="1" style="width: 300px; height: 300px" direction="1" playMode="normal" loop controls autoplay></dotlottie-player></body></html>`,
    );
};

import { IncomingMessage, ServerResponse } from 'http';
import { getOriginalUrl } from 'src/database/shorturl';

export const ROUTE = /^\/s\/(.+)$/;
export default async (_req: IncomingMessage, res: ServerResponse) => {
  const url = RegExp.$1 && (await getOriginalUrl(RegExp.$1));
  if (!url) return void res.writeHead(404, 'Not Found').end();
  res.writeHead(302, 'Redirecting', { location: url }).end();
};

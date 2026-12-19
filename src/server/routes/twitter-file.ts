import { IncomingMessage, ServerResponse } from 'http';
import twitterClient from '../../clients/twitter';

export const ROUTE = /^\/xmedia\/([a-f0-9]+)(?:\.[\w-]+)?$/;
export default async (req: IncomingMessage, res: ServerResponse) => {
  const token = ROUTE.exec(req.url?.split(/[?#]/)[0] ?? '')?.[1];
  const result = token ? await twitterClient.fetchProxiedMedia(token) : null;
  if (!result) return void res.writeHead(404, 'Not Found').end();
  if (result.status < 200 || result.status >= 300) return void res.writeHead(result.status).end();
  res
    .writeHead(200, 'OK', {
      'Content-Type': result.contentType,
      'X-Content-Type-Options': 'nosniff',
      ...(result.contentLength ? { 'Content-Length': result.contentLength } : {}),
    })
    .end(result.buffer);
};

import { IncomingMessage, ServerResponse } from 'http';
import twitterClient from '../../clients/twitter';

export const ROUTE = /^\/xmedia\/([a-f0-9]+)(?:\.[\w-]+)?$/;

const fileHandler = async (req: IncomingMessage, res: ServerResponse) => {
  const pathname = req.url?.split(/[?#]/)[0] ?? '';
  const match = ROUTE.exec(pathname);
  const token = match?.[1];

  if (!token) {
    res.writeHead(404, 'Not Found').end();
    return;
  }

  const result = await twitterClient.fetchProxiedMedia(token);
  if (!result) {
    res.writeHead(404, 'Not Found').end();
    return;
  }

  if (result.status < 200 || result.status >= 300) {
    res.writeHead(result.status).end();
    return;
  }

  const headers: Record<string, string> = {
    'Content-Type': result.contentType,
    // The bytes come from other chat participants: never let a browser guess a type for them
    'X-Content-Type-Options': 'nosniff',
  };
  if (result.contentLength) {
    headers['Content-Length'] = result.contentLength;
  }

  res.writeHead(200, 'OK', headers);
  res.end(result.buffer);
};

export default fileHandler;

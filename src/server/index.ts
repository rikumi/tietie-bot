import http, { IncomingMessage, ServerResponse } from 'http';
import fs from 'fs';
import path from 'path';
import config from '../config';

const routesDir = path.resolve(__dirname, 'routes');
const handlers = fs.readdirSync(routesDir, { recursive: true })
  .map((f) => f.toString())
  .filter((f) => f.endsWith('.ts'))
  .map((file) => {
    try {
      const { default: handler, ROUTE } = require(path.resolve(routesDir, file));
      console.log('[Server] Registered route:', file);
      return { route: ROUTE ?? file.replace(/\.ts$/, ''), handler };
    } catch (e) {
      console.warn('[Server] Registering route failed:', e);
    }
  })
  .filter(Boolean) as { route: string | RegExp; handler: (req: IncomingMessage, res: ServerResponse) => any }[];

const maskIdentifier = (value: string) =>
  value.length <= 6 ? '***' : `${value.slice(0, 3)}…${value.slice(-2)}`;

export const sanitizeServerPath = (pathname: string): string => {
  const mFile = /^\/(f|xmedia)\/([^./]+)((?:\.[\w-]+)*)$/.exec(pathname);
  if (mFile) return `/${mFile[1]}/${maskIdentifier(mFile[2])}${mFile[3]}`;
  const mMxc = /^\/mxc\/([^/]+)\/(.+)$/.exec(pathname);
  if (mMxc) return `/mxc/${mMxc[1]}/${maskIdentifier(mMxc[2])}`;
  const mId = /^\/(tgs|tgsuniq|s|tavatar|tgmoji)\/(.+)$/.exec(pathname);
  if (mId) return `/${mId[1]}/${maskIdentifier(mId[2])}`;
  return pathname;
};

const server = http.createServer(async (req, res) => {
  let handled = false;
  const pathname = req.url?.split(/[?#]/)[0].replace(/(?<=.)\/$/g, '') ?? '';
  for (const { route, handler } of handlers) {
    if (typeof route === 'string' ? route === pathname : route.test(pathname)) {
      console.warn('[Server] Allowed request:', req.method ?? 'GET', sanitizeServerPath(pathname));
      handled = true;
      try {
        await handler(req, res);
      } catch (e) {
        console.error('[Server] handler error:', sanitizeServerPath(pathname), e);
        if (!res.headersSent) res.writeHead(500, 'Internal Server Error').end();
        else if (!res.writableEnded) res.end();
      }
      break;
    }
  }
  if (!handled) res.writeHead(404).end();
});

export const startServer = () => server.listen(config.server.port ?? 8383);

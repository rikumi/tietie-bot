import http, { IncomingMessage, ServerResponse } from 'http';
import fs from 'fs';
import path from 'path';
import config from '../config';

const routesDir = path.resolve(__dirname, 'routes');
const handlers = fs
  .readdirSync(routesDir, { recursive: true })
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

const server = http.createServer(async (req, res) => {
  let handled = false;
  const pathname = req.url?.split(/\?#/g)[0].replace(/(?<=.)\/$/g, '') ?? '';
  for (const { route, handler } of handlers) {
    if (typeof route === 'string' ? route === pathname : route.test(pathname)) {
      console.log('[Server] Handling route', pathname);
      try {
        handled = true;
        await handler(req, res);
      } catch (e) {
        console.error('[Server] handler error:', e);
        handled = false;
      }
    }
  }
  if (!handled) {
    console.warn('[Server] No handler for', pathname);
    res.writeHead(404).end();
  }
});

export const startServer = () => server.listen(config.server.port ?? 8383);

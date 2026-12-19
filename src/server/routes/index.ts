import { IncomingMessage, ServerResponse } from 'http';
import config from '../../config';

export const ROUTE = '/';
export default (_req: IncomingMessage, res: ServerResponse) =>
  res.writeHead(302, 'Moved', { Location: config.server.fallbackUrl || 'https://rkm.mx' }).end();

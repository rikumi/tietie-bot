import { IncomingMessage, ServerResponse } from 'http';
import matrixClient from '../../clients/matrix';

export const ROUTE = /^\/mxc\/(.+)\/(.+)$/;
export default async (_req: IncomingMessage, res: ServerResponse) => {
  const [serverDomain, fileId] = [RegExp.$1, RegExp.$2];
  if (!serverDomain || !fileId) return void res.writeHead(404, 'Not Found').end();
  const fetchRes = await matrixClient.bot.doRequest(
    'GET',
    `/_matrix/client/v1/media/download/${serverDomain}/${fileId}`,
    null,
    null,
    60000,
    true,
    'application/json',
    true,
  );
  const headers = {
    'Content-Disposition': fetchRes.headers['content-disposition'],
    'Content-Length': fetchRes.headers['content-length'],
    'Content-Type': fetchRes.headers['content-type'],
  };
  console.log('MatrixFileHandler fetchRes', headers, fetchRes.body);
  res.writeHead(200, 'OK', headers).end(fetchRes.body);
};

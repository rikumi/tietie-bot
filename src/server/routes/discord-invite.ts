import { IncomingMessage, ServerResponse } from 'http';
import discordBot from 'src/clients/discord-bot';

export const ROUTE = /^\/discord-invite$/;
export default async (_req: IncomingMessage, res: ServerResponse) =>
  res.writeHead(302, 'Redirecting', { location: discordBot.getInviteLink() }).end();

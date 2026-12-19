import './utils/log-sink-setup';
import fs from 'fs';
import path from 'path';
import * as paren from './commands/paren';
import * as repeat from './commands/repeat';
import * as video from './commands/set_video';
import * as tietie from './commands/tietie';
import * as autoreact from './commands/autoreact';
import clients from './clients';
import { GenericMessage } from './clients/base';
import { startServer } from './server';
import config from './config';
import { notifyAllUpdateReceivers } from './utils/update';
import { consumeLastMigrationReport, formatBridgeMigrationReport, init as initBridgeDb } from './database/bridge';

process.on('uncaughtException', (e) => console.error(e));
process.on('unhandledRejection', (e) => { throw e; });

const commandMap = new Map<string, any>();

const handleMessage = async (message: GenericMessage) => {
  if (/@(\w+bot)\b/.test(message.text)) {
    const bots = [config.telegram?.username, config.discord?.username, config.matrix?.username, config.twitter?.username].filter(Boolean);
    if (!bots.includes(RegExp.$1)) { clients.bridgeMessage({ ...message }); return; }
    message.text = message.text.replace(/@\w+bot\b/g, '');
  }
  autoreact.handleMessage(message);
  if (!message.text.startsWith('/')) {
    clients.bridgeMessage({ ...message });
    repeat.handleGeneralMessage(message);
    paren.handleGeneralMessage(message);
    return;
  }
  const module = commandMap.get(message.text.trim().split(' ')[0].substring(1));
  if (!module) {
    clients.bridgeMessage({ ...message });
    if ((await video.handleMessage(message)) !== false) return;
    if ((await tietie.handleMessage(message)) !== false) return;
    return;
  }
  try {
    const result = await module.handleSlashCommand?.(message);
    if (!message.disableBridging) clients.bridgeMessage({ ...message });
    if (result) clients.sendBotMessage({ clientName: message.clientName, chatId: message.chatId, text: result });
  } catch (e: any) {
    console.error(e);
    clients.sendBotMessage({ clientName: message.clientName, chatId: message.chatId, text: 'Error: ' + e.message });
  }
};

(async () => {
  await clients.start();
  await initBridgeDb().catch((e) => console.error('[BridgeV2] Failed to initialize bridge database', e));
  const migrationReport = consumeLastMigrationReport();
  if (migrationReport) {
    const chunks = await formatBridgeMigrationReport(migrationReport, (c, id) => clients.getChatTitle(c, id));
    for (const chunk of chunks) console.warn(chunk);
  }
  clients.on('message', handleMessage);
  clients.on('edit-message', (m) => clients.bridgeEditedMessage(m));
  clients.on('reaction', (r) => clients.bridgeReaction(r));
  clients.on('sent-message', (m: GenericMessage) => {
    autoreact.handleMessage(m).catch((e) => console.error('[AutoReact] Failed on sent-message', e));
  });

  const commandsDir = path.resolve(__dirname, 'commands');
  for (const fileName of fs.readdirSync(commandsDir)) {
    if (fileName === path.basename(__filename) || !fileName.endsWith('.ts')) continue;
    const name = fileName.replace(/\.ts$/, '');
    const filePath = path.resolve(commandsDir, fileName);
    commandMap.set(name, await import(filePath));
    console.log('[CommandHandlers] registered command:', name, filePath);
  }

  clients.setCommandList(
    Array.from(commandMap.entries()).filter(([, m]) => !!m.USAGE).map(([command, m]) => ({ command, description: m.USAGE })),
  );
  startServer();
  notifyAllUpdateReceivers('tietie-bot 已成功重新启动').catch((e) => console.error('[Startup] notifyAllUpdateReceivers failed', e));
})();

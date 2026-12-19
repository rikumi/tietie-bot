import './utils/log-sink-setup';

import fs from 'fs';
import path from 'path';

import * as paren from './commands/paren';
import * as repeat from './commands/repeat';
import * as video from './commands/set_video';
import * as tietie from './commands/tietie';
import * as autoreact from './commands/autoreact';

import clients from './clients';
import { GenericMessage, GenericMessageReaction } from './clients/base';
import defaultClientSet from './clients';
import { startServer } from './server';
import config from './config';
import { notifyAllUpdateReceivers } from './utils/update';

process.on('uncaughtException', (e) => { console.error(e); });
process.on('unhandledRejection', (e) => { throw e; });

const commandMap = new Map<string, any>();

const handleMessage = async (message: GenericMessage) => {
  // filter out messages mentioning other bots
  if (/@(\w+bot)\b/.test(message.text)) {
    const botUsernames = [
      config.telegram?.username,
      config.discord?.username,
      config.matrix?.username,
      config.twitter?.username,
    ].filter(Boolean);
    if (!botUsernames.includes(RegExp.$1)) {
      clients.bridgeMessage({ ...message });
      return;
    }
    message.text = message.text.replace(/@\w+bot\b/g, '');
  }
  autoreact.handleMessage(message);
  // 各种非 slash commands
  if (!message.text.startsWith('/')) {
    clients.bridgeMessage({ ...message });
    repeat.handleGeneralMessage(message);
    paren.handleGeneralMessage(message);
    return;
  }
  // 调用 slash commands
  const module = commandMap.get(message.text.trim().split(' ')[0].substring(1));
  if (!module) {
    clients.bridgeMessage({ ...message });
    if (await video.handleMessage(message) !== false) return;
    if (await tietie.handleMessage(message) !== false) return;
    return;
  };
  try {
    const result = await module.handleSlashCommand?.(message);
    // 如果设置了 disableBridging，则不转发到其他平台
    if (!message.disableBridging) {
      clients.bridgeMessage({ ...message });
    }

    if (result) defaultClientSet.sendBotMessage({
      clientName: message.clientName,
      chatId: message.chatId,
      text: result,
      // messageIdReplied: message.messageId,
    });
  } catch (e: any) {
    console.error(e);
    defaultClientSet.sendBotMessage({
      clientName: message.clientName,
      chatId: message.chatId,
      text: 'Error: ' + e.message,
      // messageIdReplied: message.messageId,
    });
  }
};

const handleEditedMessage = async (message: GenericMessage) => {
  clients.bridgeEditedMessage(message);
};

const handleReaction = async (reaction: GenericMessageReaction) => {
  clients.bridgeReaction(reaction);
};

(async () => {
  await clients.start();
  clients.on('message', handleMessage);
  clients.on('edit-message', handleEditedMessage);
  clients.on('reaction', handleReaction);

  for (const fileName of fs.readdirSync(path.resolve(__dirname, 'commands'))) {
    if (fileName === __filename) continue;
    const commandName = fileName.replace(/\.ts$/, '');
    const filePath = path.resolve(__dirname, 'commands', fileName);
    commandMap.set(commandName, await import(filePath));
    console.log('[CommandHandlers] registered command:', commandName, filePath);
  }

  clients.setCommandList(
    Array.from(commandMap.entries())
      .filter(([, module]) => !!module.USAGE)
      .map(([command, module]) => ({ command, description: module.USAGE }))
  );

  startServer();
  notifyAllUpdateReceivers('tietie-bot 已成功重新启动');
})();

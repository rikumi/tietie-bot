import { GenericMessage } from '../clients/base';
import { setParenEnabled, isParenEnabled } from '../database/paren';
import defaultClientSet from '../clients';

export const USAGE = `<on|off> 开启/关闭括号平衡功能`;

export const handleSlashCommand = async (message: GenericMessage) => {
  const str = message.text.split(/\s+/)[1];
  if (!['on', 'off'].includes(str)) {
    const cur = await isParenEnabled(message.clientName, message.chatId);
    return `当前会话括号平衡功能已${cur ? '开启' : '关闭'}，使用 /paren ${cur ? 'off' : 'on'} 来切换`;
  }
  await setParenEnabled(message.clientName, message.chatId, str === 'on');
  return `已为当前会话${str === 'on' ? '开启' : '关闭'}括号平衡功能。`;
};

export const handleGeneralMessage = async (message: GenericMessage) => {
  if (!(await isParenEnabled(message.clientName, message.chatId))) return false;
  const diff = (message.text.match(/[(（]/g)?.length ?? 0) - (message.text.match(/[）)]/g)?.length ?? 0);
  if (diff <= 0) return false;
  defaultClientSet.sendBotMessage({
    clientName: message.clientName,
    chatId: message.chatId,
    text: '）'.repeat(diff),
    messageIdReplied: message.messageId,
  });
  return true;
};

import { GenericMessage } from '../clients/base';
import { setRepeatEnabled, isRepeatEnabled } from '../database/repeat';
import defaultClientSet from '../clients';

export const USAGE = `<on|off> 开启/关闭感叹句复读功能`;

export const handleSlashCommand = async (message: GenericMessage) => {
  const str = message.text.split(/\s+/)[1];
  if (!['on', 'off'].includes(str)) {
    const cur = await isRepeatEnabled(message.clientName, message.chatId);
    return `当前会话感叹句复读功能已${cur ? '开启' : '关闭'}，使用 /repeat ${cur ? 'off' : 'on'} 来切换`;
  }
  await setRepeatEnabled(message.clientName, message.chatId, str === 'on');
  return `已为当前会话${str === 'on' ? '开启' : '关闭'}感叹句复读功能。`;
};

export const handleGeneralMessage = async (message: GenericMessage) => {
  if (
    !(await isRepeatEnabled(message.clientName, message.chatId)) ||
    message.text.length > 30 ||
    !/[!！]$/.test(message.text)
  )
    return false;
  let text = message.text.replace(/[!！]+$/, '！');
  if (text.includes('我') && text.includes('你')) text = text.replace(/你/g, '伊').replace(/我/g, '你');
  if (text.includes('我')) text = text.replace(/我/g, '你');
  defaultClientSet.sendBotMessage({
    clientName: message.clientName,
    chatId: message.chatId,
    text: text.repeat(3),
    messageIdReplied: message.messageId,
  });
  return true;
};

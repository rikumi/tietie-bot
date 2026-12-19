import { setTietieEnabled, isTietieEnabled } from '../database/tietie';
import { isAutodelEnabled } from 'src/database/autodel';
import {
  applyMessageBridgingPrefix,
  GenericMessage,
  GenericMessageEntity,
  prependMessageBridgingPrefix,
} from 'src/clients/base';
import defaultClientSet from 'src/clients';
import telegram from 'src/clients/telegram';
import config from '../config';

export const USAGE = `<on|off> 开启/关闭任意非 ASCII 指令贴贴功能`;

export const handleSlashCommand = async (message: GenericMessage) => {
  const str = message.text.split(/\s+/)[1];
  if (!['on', 'off'].includes(str)) return '用法: /tietie <on|off>';
  await setTietieEnabled(message.clientName, message.chatId, str === 'on');
  return `已为当前会话${str === 'on' ? '开启' : '关闭'}贴贴功能。`;
};

const utf16Length = (str: string) => Buffer.from(str, 'utf16le').length / 2;

export const handleMessage = async (message: GenericMessage) => {
  const command = message.text!.trim().split(/\s+/)[0].replace(/^\//, '');
  if (!/[\u2E00-\uFFFF]/.test(command) || !(await isTietieEnabled(message.clientName, message.chatId))) return false;

  const replied = message.messageReplied;
  const first = replied?.entities?.[0];
  const repliedMention =
    replied &&
    replied.userHandle === (config as any)[message.clientName]?.username &&
    first?.offset === 0 &&
    first.url &&
    !first.url.startsWith('https://httpbin.org/') &&
    !replied?.text?.startsWith(first.url)
      ? first
      : undefined;

  const senderLink = message.userLink;
  const receiverLink = repliedMention ? repliedMention.url! : (message.userLinkReplied ?? message.userLink!);
  const senderName = message.userDisplayName ?? '?';
  const receiverName =
    receiverLink === senderLink
      ? '自己'
      : repliedMention
        ? replied!.text.slice(0, repliedMention.length)
        : (message.userNameReplied ?? '自己');

  const [action, ...rest] = message.text.slice(1).split(/\s+/);
  const suffix = rest.join(' ').trim();
  const result = { text: '', entities: [] as GenericMessageEntity[] };
  prependMessageBridgingPrefix(result, `${receiverName} ${suffix}！`);
  applyMessageBridgingPrefix(result);
  result.entities.unshift({ type: 'link', offset: 0, length: utf16Length(receiverName), url: receiverLink });
  prependMessageBridgingPrefix(result, `${senderName} ${action}${suffix || action.includes('了') ? '' : '了'} `);
  applyMessageBridgingPrefix(result);
  result.entities.unshift({ type: 'link', offset: 0, length: utf16Length(senderName), url: senderLink });

  const shouldAutodel = await isAutodelEnabled(message.userId);
  if (shouldAutodel && message.clientName === 'telegram') {
    telegram.bot.telegram.deleteMessage(message.chatId, Number(message.messageId)).catch(() => {});
  }
  defaultClientSet.sendBotMessage({
    clientName: message.clientName,
    chatId: message.chatId,
    messageIdReplied: shouldAutodel ? undefined : message.messageId,
    ...result,
    platformMessageExtra: { disable_web_page_preview: true },
  });
};

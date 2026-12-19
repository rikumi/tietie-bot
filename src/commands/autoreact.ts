import { GenericMessage } from 'src/clients/base';
import defaultClientSet from 'src/clients';
import { TELEGRAM_EMOJI } from 'src/clients/telegram';
import { deleteAutoReact, getAutoReact, setAutoReact } from 'src/database/autoreact';

export { TELEGRAM_EMOJI };
export const USAGE = `<keyword> <emoji> | del <keyword> 为本会话中的特定关键词消息设置自动回应`;

export const handleMessage = async (message: GenericMessage) => {
  const first = (await getAutoReact(message.clientName, message.chatId))
    .map((r) => ({ ...r, position: message.text.indexOf(r.keyword) }))
    .filter((r) => r.position !== -1)
    .sort((a, b) => a.position - b.position)[0];
  if (first) defaultClientSet.reactToMessage(message, first.emoji_name);
};

export const handleSlashCommand = async (message: GenericMessage) => {
  const [, keyword, emoji] = message.text.trim().split(/\s+/);
  if (!keyword || !emoji) {
    const records = await getAutoReact(message.clientName, message.chatId);
    return [
      `当前会话将根据 ${records.length} 条规则自动回应：`,
      records.map((r) => `消息包含 "${r.keyword}": 回应 "${r.emoji_name}"`).join('\n'),
      `使用 /autoreact ${USAGE}`,
    ]
      .filter(Boolean)
      .join('\n\n');
  }
  if (keyword === 'del') await deleteAutoReact(message.clientName, message.chatId, emoji);
  else {
    if (!TELEGRAM_EMOJI.includes(emoji))
      return `请使用 Telegram 支持的 Emoji Reactions 之一：\n${TELEGRAM_EMOJI.join('')}`;
    await setAutoReact(message.clientName, message.chatId, keyword, emoji);
  }
  await defaultClientSet.reactToMessage(message, '👌');
};

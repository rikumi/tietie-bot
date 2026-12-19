import { GenericMessage } from 'src/clients/base';
import telegramBotClient from 'src/clients/telegram';

export const USAGE = `[newTag] 查看或更改被回复群成员的头衔`;

export const handleSlashCommand = async (message: GenericMessage) => {
  const newTag = message.text.trim().replace(/^\S*\s*/, '');
  const userId = message.userIdReplied || message.userId;
  const isSelf = userId === message.userId;
  const label = isSelf ? '你' : `${message.userNameReplied} `;
  const { telegram } = telegramBotClient.bot;
  if (newTag) {
    if (message.clientName !== 'telegram') return '只有 telegram 用户可以查看和设置头衔。';
    if (
      !isSelf &&
      !(await telegram.getChatAdministrators(message.chatId)).some((a) => String(a.user.id) === message.userId)
    ) {
      return '只有管理员可以更改别人的头衔。';
    }
    try {
      await telegram.callApi('setChatMemberTag' as any, { chat_id: message.chatId, user_id: userId, tag: newTag });
      return;
    } catch {
      return '更改头衔失败，请检查参数';
    }
  }
  const member: any = await telegram.getChatMember(message.chatId, Number(userId));
  const tag = member.tag || member.custom_title;
  return tag ? `${label}目前的头衔是 ${tag}。` : `${label}目前没有头衔。`;
};

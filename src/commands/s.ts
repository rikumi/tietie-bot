import { GenericMessage } from 'src/clients/base';
import defaultClientSet from 'src/clients';
import { addSticker, getSticker } from '../database/sticker';

export const USAGE = `<贴纸名称> 发送已收藏的贴纸 | 回复贴纸消息并使用 /s <名称> 收藏该贴纸`;

export const handleSlashCommand = async (message: GenericMessage) => {
  const stickerName = message.text.trim().split(/\s+/).slice(1).join(' ').trim();
  message.disableBridging = true;
  const replyLocal = async (text: string) => {
    await defaultClientSet.sendBotMessage({
      clientName: message.clientName,
      chatId: message.chatId,
      text: `${text}\n本消息仅在当前平台可见`,
      disableBridging: true,
      messageIdReplied: message.messageId,
    });
    return undefined;
  };
  if (message.clientName === 'telegram') return await replyLocal('请在第三方平台使用该功能');
  if (!stickerName) return await replyLocal('用法: /s <贴纸名称>');

  const media = (message.messageReplied?.bridgedMessage ?? message.messageReplied)?.media;
  if (media?.type === 'sticker' && media.telegramFileId) {
    if (await getSticker(message.userId, message.clientName, stickerName)) {
      return await replyLocal(`你已经使用过名称 "${stickerName}" 收藏了其他贴纸，请使用不同的名称。`);
    }
    await addSticker(message.userId, message.clientName, stickerName, media.telegramFileId);
    return await replyLocal(`已收藏贴纸为 "${stickerName}"。`);
  }

  const sticker = await getSticker(message.userId, message.clientName, stickerName);
  if (!sticker) return await replyLocal(`未找到名称为 "${stickerName}" 的贴纸。`);
  const senderName = message.userDisplayName || message.userHandle || 'Unknown';
  await defaultClientSet.sendBotMessage({
    clientName: message.clientName,
    chatId: message.chatId,
    text: senderName,
    disableBridging: true,
    media: { type: 'sticker', url: '', mimeType: 'image/jpeg', size: 0, telegramFileId: sticker.telegram_file_id },
    bridgedMessage: { ...message, userDisplayName: senderName, userHandle: message.userHandle || senderName },
  });
};

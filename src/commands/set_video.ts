import { GenericMessage } from 'src/clients/base';
import { setVideoReply, getVideoReply } from '../database/video_reply';
import defaultClientSet from 'src/clients';
import { fileIdToUrl } from 'src/clients/telegram';

export const USAGE = `<command> 将被引用的视频设置为视频指令`;

export const handleMessage = async (message: GenericMessage) => {
  if (!message.text.startsWith('/')) return false;
  const videoId = await getVideoReply(message.clientName, message.chatId, message.text.slice(1).split(/\s+/)[0]);
  if (!videoId) return false;
  defaultClientSet.sendBotMessage({
    clientName: message.clientName,
    chatId: message.chatId,
    text: '',
    messageIdReplied: message.messageId,
    media: {
      type: 'video',
      url: /^https?:/.test(videoId) ? videoId : await fileIdToUrl(videoId, null, 'video/mp4'),
      mimeType: 'video/mp4',
      size: 0,
    },
  });
  return true;
};

export const handleSlashCommand = async (message: GenericMessage) => {
  const command = message.text.trim().split(/\s+/)[1];
  if (!command || message.messageReplied?.media?.type !== 'video')
    return '用法：引用视频消息并回复 /set_video <响应指令名>';
  await setVideoReply(message.clientName, message.chatId, command, message.messageReplied.media.url);
  return 'OK';
};

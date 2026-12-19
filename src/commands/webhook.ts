import { GenericMessage } from 'src/clients/base';
import { isDiscordWebhookEnabled, setDiscordWebhookEnabled } from 'src/database/discord';

export const USAGE = `<on|off> 开启/关闭 Discord Webhook 假人功能`;

export const handleSlashCommand = async (message: GenericMessage) => {
  const control = message.text.split(/\s+/)[1];
  if (message.clientName !== 'discord') return '此命令仅在 Discord 上可用。';
  if (!['on', 'off'].includes(control)) {
    const cur = await isDiscordWebhookEnabled(message.chatId);
    return `当前会话 Discord Webhook 假人功能已${cur ? '开启' : '关闭'}，使用 /discord webhook ${cur ? 'off' : 'on'} 来切换`;
  }
  await setDiscordWebhookEnabled(message.chatId, control === 'on');
  return `已为当前会话${control === 'on' ? '开启' : '关闭'} Discord Webhook 假人功能。`;
};

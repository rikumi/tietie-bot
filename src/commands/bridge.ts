import defaultClientSet, { DefaultClientSet } from 'src/clients';
import { GenericMessage } from 'src/clients/base';
import { getBridgeGroup, registerBridge, removeBridge } from 'src/database/bridge';
import { getServerRoot } from '../config';

export const USAGE = `<platform> <chatId> | list | rm 加入/合并桥接组、查看组内会话或退出当前桥接组`;

const formatChatLabel = async (clientName: string, chatId: string, isCurrent = false) => {
  const title = await defaultClientSet.getChatTitle(clientName, chatId);
  return `${clientName}: ${chatId}${title ? `「${title}」` : ''}${isCurrent ? '（当前会话）' : ''}`;
};

export const handleSlashCommand = async (message: GenericMessage) => {
  const [clientName, chatId] = message.text.split(/\s+/).slice(1);
  if (clientName === 'rm') {
    const { removed, dissolved } = await removeBridge(message.clientName, message.chatId);
    if (!removed) return '当前会话未加入任何桥接组。';
    return dissolved
      ? '已将当前会话移出桥接组（原桥接组剩余会话不足 2 个，已自动解散）。'
      : '已将当前会话移出桥接组，不再与组内其他会话互通。';
  }
  if (clientName === 'list') {
    const group = await getBridgeGroup(message.clientName, message.chatId);
    if (!group) return '当前会话尚未加入任何桥接组。';
    const lines = await Promise.all(
      group.members.map(async (m) => `- ${await formatChatLabel(m.clientName, m.chatId, m.clientName === message.clientName && m.chatId === message.chatId)}`),
    );
    return `当前桥接组共有 ${group.members.length} 个会话（组内会话自动两两互通）：\n\n${lines.join('\n')}`;
  }
  if (!clientName || !chatId) {
    return [
      `当前会话：${message.clientName} ${message.chatId}`,
      '',
      '在另一会话中发送以下命令即可加入同一桥接组（组内会话自动两两互通；若双方分属不同桥接组，将自动合并）：',
      `/bridge ${message.clientName} ${message.chatId}`,
      '',
      '其他用法：',
      '- /bridge list 查看当前桥接组内的所有会话',
      '- /bridge rm 将当前会话移出所在桥接组',
    ].join('\n');
  }
  if (!(DefaultClientSet.CLIENT_NAMES as readonly string[]).includes(clientName)) {
    return `平台名无效，可用平台：${DefaultClientSet.CLIENT_NAMES.join(', ')}`;
  }
  if (clientName === message.clientName && chatId === message.chatId) {
    return '不能将当前会话与自身加入同一桥接组。';
  }

  const result = await registerBridge(message.clientName, message.chatId, clientName, chatId);
  const targetLabel = await formatChatLabel(clientName, chatId);
  if (result?.alreadyInSameGroup) {
    return `当前会话与 ${targetLabel} 已在同一桥接组中（当前共 ${result.members.length} 个会话，组内两两互通）。`;
  }
  const summary = result?.merged
    ? `已合并两个桥接组，当前桥接组共有 ${result.members.length} 个会话（组内会话自动两两互通）。`
    : `已将当前会话与 ${targetLabel} 加入同一桥接组（当前共 ${result?.members.length ?? 2} 个会话，组内会话自动两两互通）。`;
  const text = [
    summary,
    '',
    clientName === 'discord-bot'
      ? `点击链接邀请 Bot 到 Discord 服务器（如果是带锁频道，请给予加入权限）：\n${getServerRoot()}/discord-invite\n`
      : '',
  ]
    .join('\n')
    .trim();
  await defaultClientSet.sendBotMessage({
    clientName: message.clientName,
    chatId: message.chatId,
    text,
    platformMessageExtra: { disable_web_page_preview: true },
  });
};

import { getBridgedChats, removeBridge } from 'src/database/bridge';
import {
  applyMessageBridgingPrefix, prependMessageBridgingPrefix,
  type GenericClient, type GenericMessage, type GenericMessageReaction, type MessageToEdit, type MessageToSend,
} from './base';
import { EventEmitter } from 'events';

export { applyMessageBridgingPrefix, prependMessageBridgingPrefix };

const TTL_MS = 1000 * 60 * 60 * 10;
const chatKey = (clientName: string, chatId: string) => `${clientName}|${chatId}`;
const msgKey = (clientName: string, chatId: string, messageId: string) => `${clientName}|${chatId}|${messageId}`;

interface BridgedMessageGroup {
  messages: Map<string, [string, string | undefined]>;
  reactions: GenericMessageReaction[];
}

export class DefaultClientSet extends EventEmitter {
  public readonly clients = new Map<string, GenericClient>();
  private messageGroups = new Map<string, BridgedMessageGroup>();
  private handlingRemovedChats = new Set<string>();
  public static readonly CLIENT_NAMES = ['telegram', 'discord', 'discord-bot', 'matrix', 'twitter'] as const;

  public async start() {
    for (const name of DefaultClientSet.CLIENT_NAMES) await this.registerAndStartClient(name);
  }

  private async forEachBridge<T>(
    clientName: string,
    chatId: string,
    fn: (toClientName: string, toChatId: string, toClient: GenericClient) => Promise<T | undefined>,
  ) {
    const peers = await getBridgedChats(clientName, chatId);
    return await Promise.all(
      peers.map(async ({ clientName: name, chatId: toChatId }) => {
        const client = this.clients.get(name);
        return client ? await fn(name, toChatId, client) : undefined;
      }),
    );
  }

  public async bridgeMessage(fromMessage: GenericMessage & MessageToSend): Promise<GenericMessage[]> {
    if (fromMessage.disableBridging) return [];
    const hasCommand = /^\/\w+\b/.test(fromMessage.text);
    const rawText = fromMessage.text;
    applyMessageBridgingPrefix(fromMessage);

    let group: BridgedMessageGroup | undefined;
    const ensureGroup = () => {
      if (!group) {
        group = this.messageGroups.get(msgKey(fromMessage.clientName, fromMessage.chatId, fromMessage.messageId)) ?? {
          messages: new Map(),
          reactions: [],
        };
        this.registerMessageInGroup(group, fromMessage.clientName, fromMessage.chatId, fromMessage.messageId, fromMessage.mediaMessageId);
      }
      return group;
    };

    const results = await this.forEachBridge(fromMessage.clientName, fromMessage.chatId, async (toClientName, toChatId, toClient) => {
      const toMessageIdReplied = fromMessage.messageIdReplied
        ? this.convertRecentMessageId(fromMessage.clientName, fromMessage.chatId, fromMessage.messageIdReplied, toClientName, toChatId)?.[0]
        : undefined;
      try {
        const toMessage = await toClient.sendMessage({
          clientName: toClientName, text: fromMessage.text, chatId: toChatId, media: fromMessage.media,
          messageIdReplied: toMessageIdReplied, entities: fromMessage.entities,
          bridgedMessage: {
            ...fromMessage,
            userHandle: (!fromMessage.isServiceMessage && fromMessage.userHandle) || '',
            userDisplayName: (!fromMessage.isServiceMessage && fromMessage.userDisplayName) || '',
          },
        });
        this.registerMessageInGroup(ensureGroup(), toClientName, toChatId, toMessage.messageId, toMessage.mediaMessageId);
        if (hasCommand) toClient.callOtherBotCommand?.(rawText, toChatId);
        return toMessage;
      } catch (e) {
        console.error(`[DefaultClientSet] Failed to bridge message to ${toClientName}:${toChatId}`, e);
        await this.handlePossibleRemovedChat(toClientName, toChatId, toClient, e);
      }
    });
    return results.filter(Boolean) as GenericMessage[];
  }

  public async bridgeEditedMessage(fromMessage: GenericMessage & MessageToEdit): Promise<void> {
    await this.forEachBridge(fromMessage.clientName, fromMessage.chatId, async (toClientName, toChatId, toClient) => {
      const ids = this.convertRecentMessageId(fromMessage.clientName, fromMessage.chatId, fromMessage.messageId, toClientName, toChatId);
      if (!ids) return;
      try {
        await toClient.editMessage({
          clientName: toClientName, chatId: toChatId, messageId: ids[0], mediaMessageId: ids[1],
          text: fromMessage.text, media: fromMessage.media, entities: fromMessage.entities,
          bridgedMessage: {
            ...fromMessage,
            userHandle: fromMessage.isServiceMessage ? undefined : fromMessage.userHandle,
            userDisplayName: fromMessage.isServiceMessage ? undefined : fromMessage.userDisplayName,
          },
        });
      } catch (e) {
        console.error(`[DefaultClientSet] Failed to bridge edit to ${toClientName}:${toChatId}`, e);
        await this.handlePossibleRemovedChat(toClientName, toChatId, toClient, e);
      }
    });
  }

  public async bridgeReaction(fromReaction: GenericMessageReaction): Promise<void> {
    const group = this.messageGroups.get(msgKey(fromReaction.clientName, fromReaction.chatId, fromReaction.messageId));
    if (group) {
      const rKey = (r: GenericMessageReaction) => `${r.clientName}|${r.chatId}|${r.userId}|${r.reaction}`;
      const targetKey = rKey(fromReaction);
      group.reactions = fromReaction.isRetracted
        ? group.reactions.filter((r) => rKey(r) !== targetKey)
        : [...group.reactions.filter((r) => rKey(r) !== targetKey), fromReaction];
    }
    await this.forEachBridge(fromReaction.clientName, fromReaction.chatId, async (toClientName, toChatId, toClient) => {
      const toMessageId = group?.messages.get(chatKey(toClientName, toChatId))?.[0];
      if (!toMessageId) return;
      try {
        await toClient.applyReaction?.({ ...fromReaction, chatId: toChatId, messageId: toMessageId });
      } catch (e) {
        console.error(`[DefaultClientSet] Failed to bridge reaction to ${toClientName}:${toChatId}`, e);
        await this.handlePossibleRemovedChat(toClientName, toChatId, toClient, e);
      }
    });
  }

  public async sendBotMessage(message: MessageToSend) {
    const client = this.clients.get(message.clientName);
    if (!client) return;
    let sent: GenericMessage;
    try {
      sent = await client.sendMessage(message);
    } catch (e) {
      await this.handlePossibleRemovedChat(message.clientName, message.chatId, client, e);
      throw e;
    }
    return [sent, ...(await this.bridgeMessage({ ...sent, isServiceMessage: true, disableBridging: message.disableBridging }))];
  }

  public async replicateMessageForUser(message: GenericMessage & MessageToSend) {
    const client = this.clients.get(message.clientName);
    if (!client) return;
    return [await client.sendMessage(message), ...(await this.bridgeMessage(message))];
  }

  public async editBotMessage(message: GenericMessage & MessageToEdit) {
    const client = this.clients.get(message.clientName);
    if (!client) return;
    await client.editMessage(message);
    await this.bridgeEditedMessage({ ...message, isServiceMessage: true });
  }

  public async reactToMessage(message: GenericMessage, emoji: string) {
    const client = this.clients.get(message.clientName);
    if (!client) return;
    await client.applyReaction?.({ clientName: message.clientName, chatId: message.chatId, messageId: message.messageId, reaction: emoji });
    await this.forEachBridge(message.clientName, message.chatId, async (toClientName, toChatId, toClient) => {
      const targetId = this.convertRecentMessageId(message.clientName, message.chatId, message.messageId, toClientName, toChatId)?.[0];
      if (!targetId) return;
      try {
        await toClient.applyReaction?.({ clientName: toClientName, chatId: toChatId, messageId: targetId, reaction: emoji });
      } catch (e) {
        console.error(`[DefaultClientSet] Failed to react on ${toClientName}:${toChatId}`, e);
        await this.handlePossibleRemovedChat(toClientName, toChatId, toClient, e);
      }
    });
  }

  public async getAllReactionsForMessage(message: GenericMessage): Promise<GenericMessageReaction[]> {
    const group = this.messageGroups.get(msgKey(message.clientName, message.chatId, message.messageId));
    return group ? [...group.reactions] : [];
  }

  public convertRecentMessageId(rc: string, rch: string, rm: string, lc: string, lch: string): [string, string | undefined] | undefined {
    return this.messageGroups.get(msgKey(rc, rch, rm))?.messages.get(chatKey(lc, lch));
  }

  public async setCommandList(commandList: { command: string; description: string }[]) {
    await Promise.all(Array.from(this.clients.values()).map((c) => c.setCommandList?.(commandList)));
  }

  public async getChatTitle(clientName: string, chatId: string, timeoutMs = 5000): Promise<string | undefined> {
    const client = this.clients.get(clientName);
    if (!client?.getChatTitle) return undefined;
    let timer: ReturnType<typeof setTimeout> | undefined;
    try {
      const result = await Promise.race([
        client.getChatTitle(chatId),
        new Promise<undefined>((resolve) => {
          timer = setTimeout(() => resolve(undefined), timeoutMs);
          timer.unref();
        }),
      ]);
      return typeof result === 'string' && result.trim() ? result.trim() : undefined;
    } catch {
      return undefined;
    } finally {
      if (timer) clearTimeout(timer);
    }
  }

  private async handlePossibleRemovedChat(clientName: string, chatId: string, client: GenericClient, error: unknown): Promise<void> {
    if (!client.isPossiblyKickedError?.(error) || !client.verifyRemovedFromChat) return;
    const key = chatKey(clientName, chatId);
    if (this.handlingRemovedChats.has(key)) return;
    this.handlingRemovedChats.add(key);
    try {
      const confirmed = await client.verifyRemovedFromChat(chatId, error).catch(() => false);
      if (!confirmed) {
        console.warn(`[BridgeV2] 收到疑似被移出报错但经核验仍在会话或状态不确定，保留桥接: ${clientName}:${chatId}`);
        return;
      }
      const peers = await getBridgedChats(clientName, chatId);
      const title = await this.getChatTitle(clientName, chatId, 3000);
      const { removed, dissolved } = await removeBridge(clientName, chatId);
      if (!removed) return;

      const label = `${clientName}: ${chatId}${title ? `「${title}」` : ''}`;
      console.warn(`[BridgeV2] 已确认机器人不在会话 ${label} 中，已自动将其从桥接组移除${dissolved ? '（原桥接组已自动解散）' : ''}`);

      const notice = [
        `检测到机器人已不在会话 ${label} 中，已自动将该会话移出当前桥接组。`,
        dissolved ? '原桥接组剩余会话不足 2 个，已自动解散。' : '',
      ]
        .filter(Boolean)
        .join('\n');

      await Promise.allSettled(
        peers.map(async (peer) => {
          const peerClient = this.clients.get(peer.clientName);
          if (!peerClient) return;
          try {
            await peerClient.sendMessage({
              clientName: peer.clientName,
              chatId: peer.chatId,
              text: notice,
              disableBridging: true,
            });
          } catch (notifyErr) {
            console.warn(`[BridgeV2] 通知同组会话 ${peer.clientName}:${peer.chatId} 失败:`, (notifyErr as any)?.message ?? notifyErr);
          }
        }),
      );
    } finally {
      this.handlingRemovedChats.delete(key);
    }
  }

  private async registerAndStartClient(clientName: string) {
    try {
      const client: GenericClient = (await import('./' + clientName)).default;
      client.on('message', (m) => this.emit('message', m));
      client.on('edit-message', (m) => this.emit('edit-message', m));
      client.on('reaction', (r) => this.emit('reaction', r));
      client.on('bot-message', (m) => {
        this.sendBotMessage(m).catch((e) => console.error('[DefaultClientSet] Failed to send bot-message', e));
      });
      client.on('sent-message', (m) => this.emit('sent-message', m));
      this.clients.set(clientName, client);
      await client.start();
    } catch (e) {
      this.clients.delete(clientName);
      console.warn('[DefaultClientSet] Failed to initialize bot', clientName, e);
    }
  }

  private registerMessageInGroup(
    group: BridgedMessageGroup,
    clientName: string,
    chatId: string,
    messageId: string,
    mediaMessageId?: string,
  ) {
    group.messages.set(chatKey(clientName, chatId), [messageId, mediaMessageId]);
    const bindRef = (id: string) => {
      const ref = msgKey(clientName, chatId, id);
      this.messageGroups.set(ref, group);
      setTimeout(() => {
        if (this.messageGroups.get(ref) === group) this.messageGroups.delete(ref);
      }, TTL_MS).unref();
    };
    bindRef(messageId);
    if (mediaMessageId && mediaMessageId !== messageId) bindRef(mediaMessageId);
  }
}

export default new DefaultClientSet();

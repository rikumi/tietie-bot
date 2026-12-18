import { getUnidirectionalBridgesByChat } from 'src/database/bridge';
import type { GenericClient, GenericMessage, GenericMessageReaction, MessageToEdit, MessageToSend } from './base';
import { EventEmitter } from 'events';

export const prependMessageBridgingPrefix = (message: Pick<GenericMessage, 'text' | 'entities' | 'bridgingPrefix'>, prefix: string) => {
  message.bridgingPrefix = prefix + (message.bridgingPrefix ?? '');
};

export const applyMessageBridgingPrefix = (message: Pick<GenericMessage, 'text' | 'entities' | 'bridgingPrefix'>) => {
  const prefix = message.bridgingPrefix ?? '';
  const prefixLength = Buffer.from(prefix, 'utf16le').length / 2;
  message.text = prefix + message.text;
  message.entities = message.entities?.map(entity => ({
    ...entity,
    offset: entity.offset + prefixLength,
  }));
  message.bridgingPrefix = undefined;
};

export class DefaultClientSet extends EventEmitter {
  public readonly clients = new Map<string, GenericClient>();
  private recentBridgedMessages = new Map<string, [string, string | undefined]>();
  private recentBridgedReactions = new Map<string, GenericMessageReaction[]>();
  public static readonly CLIENT_NAMES = ['telegram', 'discord', 'discord-bot', 'matrix', 'twitter'] as const;

  public async start() {
    for (const clientName of DefaultClientSet.CLIENT_NAMES) {
      await this.registerAndStartClient(clientName);
    }
  }

  public async bridgeMessage(fromMessage: GenericMessage & MessageToSend): Promise<GenericMessage[]> {
    if (fromMessage.disableBridging) return [];
    const hasCommand = /^\/\w+\b/.test(fromMessage.text);
    const rawText = fromMessage.text;
    applyMessageBridgingPrefix(fromMessage);
    const bridges = await getUnidirectionalBridgesByChat(fromMessage.clientName, fromMessage.chatId);
    const results = await Promise.all(bridges.map(async ({ toClient: toClientName, toChatId }) => {
      const toClient = this.clients.get(toClientName);
      if (!toClient) return;
      const toMessageIdReplied = fromMessage.messageIdReplied
        ? this.convertRecentMessageId(fromMessage.clientName, fromMessage.chatId, fromMessage.messageIdReplied, toClientName, toChatId)?.[0]
        : undefined;

      try {
        const toMessage = await toClient.sendMessage({
          clientName: toClientName,
          text: fromMessage.text,
          chatId: toChatId,
          media: fromMessage.media,
          messageIdReplied: toMessageIdReplied,
          bridgedMessage: {
            ...fromMessage,
            userHandle: !fromMessage.isServiceMessage && fromMessage.userHandle || '',
            userDisplayName: !fromMessage.isServiceMessage && fromMessage.userDisplayName || '',
          },
          entities: fromMessage.entities,
        });
        // build bidirectional message id mapping
        this.recordRecentMessageId(fromMessage.clientName, fromMessage.chatId, fromMessage.messageId, toClientName, toChatId, toMessage.messageId, toMessage.mediaMessageId);
        this.recordRecentMessageId(toClientName, toChatId, toMessage.messageId, fromMessage.clientName, fromMessage.chatId, fromMessage.messageId, undefined);
        if (toMessage.mediaMessageId) {
          this.recordRecentMessageId(toClientName, toChatId, toMessage.mediaMessageId, fromMessage.clientName, fromMessage.chatId, fromMessage.messageId, undefined);
        }
        if (hasCommand) {
          toClient.callOtherBotCommand?.(rawText, toChatId);
        }
        return toMessage;
      } catch (e) {
        console.error(e);
        return;
      }
    }));
    return results.filter(Boolean) as GenericMessage[];
  }

  public async bridgeEditedMessage(fromMessage: GenericMessage & MessageToEdit): Promise<void> {
    const bridges = await getUnidirectionalBridgesByChat(fromMessage.clientName, fromMessage.chatId);
    await Promise.all(bridges.map(async ({ toClient: toClientName, toChatId }) => {
      const toClient = this.clients.get(toClientName);
      if (!toClient) return;
      const messageIdsToEdit = this.convertRecentMessageId(fromMessage.clientName, fromMessage.chatId, fromMessage.messageId, toClientName, toChatId);
      if (!messageIdsToEdit) return;
      const [messageIdToEdit, mediaMessageIdToEdit] = messageIdsToEdit;
      toClient.editMessage({
        clientName: toClientName,
        chatId: toChatId,
        messageId: messageIdToEdit,
        mediaMessageId: mediaMessageIdToEdit,
        text: fromMessage.text,
        media: fromMessage.media,
        entities: fromMessage.entities,
        bridgedMessage: {
          ...fromMessage,
          userHandle: fromMessage.isServiceMessage ? undefined : fromMessage.userHandle,
          userDisplayName: fromMessage.isServiceMessage ? undefined : fromMessage.userDisplayName,
        },
      });
    }));
  }

  public async bridgeReaction(fromReaction: GenericMessageReaction): Promise<void> {
    const bridges = await getUnidirectionalBridgesByChat(fromReaction.clientName, fromReaction.chatId);
    await Promise.all(bridges.map(async ({ toClient: toClientName, toChatId }) => {
      const toClient = this.clients.get(toClientName);
      if (!toClient) return;
      const [toMessageId] = this.convertRecentMessageId(fromReaction.clientName, fromReaction.chatId, fromReaction.messageId, toClientName, toChatId) ?? [];
      if (!toMessageId) return;
      const toReaction = { ...fromReaction, chatId: toChatId, messageId: toMessageId };
      toClient.applyReaction?.(toReaction);
      // build bidirectional message id mapping
      this.recordRecentReaction(fromReaction.clientName, fromReaction.chatId, fromReaction.messageId, toClientName, toChatId, toReaction);
      this.recordRecentReaction(toClientName, toChatId, toMessageId, fromReaction.clientName, fromReaction.chatId, fromReaction);
    }));
  }

  public async sendBotMessage(message: MessageToSend) {
    const client = this.clients.get(message.clientName);
    if (!client) return;
    const messageSent = await client.sendMessage(message);
    const messagesBridged = await this.bridgeMessage({
      ...messageSent,
      isServiceMessage: true,
      disableBridging: message.disableBridging,
    });
    return [messageSent, ...messagesBridged];
  }

  public async replicateMessageForUser(message: GenericMessage & MessageToSend) {
    const client = this.clients.get(message.clientName);
    if (!client) return;
    const messageSent = await client.sendMessage(message);
    const messagesBridged = await this.bridgeMessage(message);
    return [messageSent, ...messagesBridged];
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
    const bridges = await getUnidirectionalBridgesByChat(message.clientName, message.chatId);
    await Promise.all(bridges.map(async ({ toClient: toClientName, toChatId }) => {
      const toClient = this.clients.get(toClientName);
      if (!toClient) return;
      const targetMessageIds = this.convertRecentMessageId(message.clientName, message.chatId, message.messageId, toClientName, toChatId);
      if (!targetMessageIds) return;
      const [targetMessageId] = targetMessageIds;
      toClient.applyReaction?.({ clientName: toClientName, chatId: toChatId, messageId: targetMessageId, reaction: emoji });
    }));
  }

  public async getAllReactionsForMessage(message: GenericMessage): Promise<GenericMessageReaction[]> {
    const { clientName, chatId, messageId } = message;
    const bridges = await getUnidirectionalBridgesByChat(clientName, chatId);

    return bridges.flatMap(({ toClient: toClientName, toChatId }) => {
      const toClient = this.clients.get(toClientName);
      if (!toClient) return;
      const toMessageId = this.convertRecentMessageId(clientName, chatId, messageId, toClientName, toChatId)?.[0];
      if (!toMessageId) return;
      const key = `${clientName}|${chatId}|${messageId}|${toClientName}|${toChatId}`;
      return this.recentBridgedReactions.get(key);
    }).filter(Boolean) as GenericMessageReaction[];
  }

  public convertRecentMessageId(remoteClientName: string, remoteChatId: string, remoteMessageId: string, localClientName: string, localChatId: string): [string, string | undefined] | undefined {
    const key = `${remoteClientName}|${remoteChatId}|${remoteMessageId}|${localClientName}|${localChatId}`;
    const bridgedMessageIds = this.recentBridgedMessages.get(key);
    if (!bridgedMessageIds) return;
    return bridgedMessageIds;
  }

  public async setCommandList(commandList: { command: string; description: string }[]) {
    await Promise.all(Array.from(this.clients.values()).map(async (client) => {
      return await client.setCommandList?.(commandList);
    }));
  }

  private async registerAndStartClient(clientName: string) {
    try {
      const client: GenericClient = (await import('./' + clientName)).default;
      client.on('message', (message) => {
        this.emit('message', message);
      });
      client.on('edit-message', (message) => {
        this.emit('edit-message', message);
      });
      client.on('reaction', (reaction) => {
        this.emit('reaction', reaction);
      });
      this.clients.set(clientName, client);
      await client.start();
    } catch (e) {
      console.warn('[DefaultClientSet] Failed to initialize bot', clientName, e);
    }
  }

  private recordRecentMessageId(remoteClientName: string, remoteChatId: string, remoteMessageId: string, localClientName: string, localChatId: string, localMessageId: string, localMediaMessageId?: string) {
    const key = `${remoteClientName}|${remoteChatId}|${remoteMessageId}|${localClientName}|${localChatId}`;
    this.recentBridgedMessages.set(key, [localMessageId, localMediaMessageId]);
    // some poor handling of cache eviction
    setTimeout(() => this.recentBridgedMessages.delete(key), 1000 * 60 * 60 * 10);
  }

  private recordRecentReaction(remoteClientName: string, remoteChatId: string, remoteMessageId: string, localClientName: string, localChatId: string, localReaction: GenericMessageReaction) {
    const key = `${remoteClientName}|${remoteChatId}|${remoteMessageId}|${localClientName}|${localChatId}`;
    if (localReaction.isRetracted) {
      this.recentBridgedReactions.set(key, this.recentBridgedReactions.get(key)?.filter(reaction => `${reaction.userId}|${reaction.reaction}` !== `${localReaction.userId}|${localReaction.reaction}`) ?? []);
    } else {
      this.recentBridgedReactions.set(key, [...(this.recentBridgedReactions.get(key) ?? []), localReaction]);
    }
    // some poor handling of cache eviction
    setTimeout(() => this.recentBridgedReactions.delete(key), 1000 * 60 * 60 * 10);
  }
}

const defaultClientSet = new DefaultClientSet();
export default defaultClientSet;

import { getUnidirectionalBridgesByChat } from 'src/database/bridge';
import {
  applyMessageBridgingPrefix,
  prependMessageBridgingPrefix,
  type GenericClient,
  type GenericMessage,
  type GenericMessageReaction,
  type MessageToEdit,
  type MessageToSend,
} from './base';
import { EventEmitter } from 'events';

export { applyMessageBridgingPrefix, prependMessageBridgingPrefix };

const TTL_MS = 1000 * 60 * 60 * 10;
const mapKey = (a: string, ac: string, am: string, b: string, bc: string) => `${a}|${ac}|${am}|${b}|${bc}`;

export class DefaultClientSet extends EventEmitter {
  public readonly clients = new Map<string, GenericClient>();
  private recentBridgedMessages = new Map<string, [string, string | undefined]>();
  private recentBridgedReactions = new Map<string, GenericMessageReaction[]>();
  public static readonly CLIENT_NAMES = ['telegram', 'discord', 'discord-bot', 'matrix', 'twitter'] as const;

  public async start() {
    for (const name of DefaultClientSet.CLIENT_NAMES) await this.registerAndStartClient(name);
  }

  private async forEachBridge<T>(
    clientName: string,
    chatId: string,
    fn: (toClientName: string, toChatId: string, toClient: GenericClient) => Promise<T | undefined>,
  ) {
    const bridges = await getUnidirectionalBridgesByChat(clientName, chatId);
    return await Promise.all(
      bridges.map(async ({ toClient: name, toChatId }) => {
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
    const results = await this.forEachBridge(
      fromMessage.clientName,
      fromMessage.chatId,
      async (toClientName, toChatId, toClient) => {
        const toMessageIdReplied = fromMessage.messageIdReplied
          ? this.convertRecentMessageId(
              fromMessage.clientName,
              fromMessage.chatId,
              fromMessage.messageIdReplied,
              toClientName,
              toChatId,
            )?.[0]
          : undefined;
        try {
          const toMessage = await toClient.sendMessage({
            clientName: toClientName,
            text: fromMessage.text,
            chatId: toChatId,
            media: fromMessage.media,
            messageIdReplied: toMessageIdReplied,
            entities: fromMessage.entities,
            bridgedMessage: {
              ...fromMessage,
              userHandle: (!fromMessage.isServiceMessage && fromMessage.userHandle) || '',
              userDisplayName: (!fromMessage.isServiceMessage && fromMessage.userDisplayName) || '',
            },
          });
          this.recordRecentMessageId(
            fromMessage.clientName,
            fromMessage.chatId,
            fromMessage.messageId,
            toClientName,
            toChatId,
            toMessage.messageId,
            toMessage.mediaMessageId,
          );
          this.recordRecentMessageId(
            toClientName,
            toChatId,
            toMessage.messageId,
            fromMessage.clientName,
            fromMessage.chatId,
            fromMessage.messageId,
          );
          if (toMessage.mediaMessageId)
            this.recordRecentMessageId(
              toClientName,
              toChatId,
              toMessage.mediaMessageId,
              fromMessage.clientName,
              fromMessage.chatId,
              fromMessage.messageId,
            );
          if (hasCommand) toClient.callOtherBotCommand?.(rawText, toChatId);
          return toMessage;
        } catch (e) {
          console.error(e);
        }
      },
    );
    return results.filter(Boolean) as GenericMessage[];
  }

  public async bridgeEditedMessage(fromMessage: GenericMessage & MessageToEdit): Promise<void> {
    await this.forEachBridge(fromMessage.clientName, fromMessage.chatId, async (toClientName, toChatId, toClient) => {
      const ids = this.convertRecentMessageId(
        fromMessage.clientName,
        fromMessage.chatId,
        fromMessage.messageId,
        toClientName,
        toChatId,
      );
      if (!ids) return;
      toClient.editMessage({
        clientName: toClientName,
        chatId: toChatId,
        messageId: ids[0],
        mediaMessageId: ids[1],
        text: fromMessage.text,
        media: fromMessage.media,
        entities: fromMessage.entities,
        bridgedMessage: {
          ...fromMessage,
          userHandle: fromMessage.isServiceMessage ? undefined : fromMessage.userHandle,
          userDisplayName: fromMessage.isServiceMessage ? undefined : fromMessage.userDisplayName,
        },
      });
    });
  }

  public async bridgeReaction(fromReaction: GenericMessageReaction): Promise<void> {
    await this.forEachBridge(fromReaction.clientName, fromReaction.chatId, async (toClientName, toChatId, toClient) => {
      const [toMessageId] =
        this.convertRecentMessageId(
          fromReaction.clientName,
          fromReaction.chatId,
          fromReaction.messageId,
          toClientName,
          toChatId,
        ) ?? [];
      if (!toMessageId) return;
      const toReaction = { ...fromReaction, chatId: toChatId, messageId: toMessageId };
      toClient.applyReaction?.(toReaction);
      this.recordRecentReaction(
        fromReaction.clientName,
        fromReaction.chatId,
        fromReaction.messageId,
        toClientName,
        toChatId,
        toReaction,
      );
      this.recordRecentReaction(
        toClientName,
        toChatId,
        toMessageId,
        fromReaction.clientName,
        fromReaction.chatId,
        fromReaction,
      );
    });
  }

  public async sendBotMessage(message: MessageToSend) {
    const client = this.clients.get(message.clientName);
    if (!client) return;
    const sent = await client.sendMessage(message);
    return [
      sent,
      ...(await this.bridgeMessage({ ...sent, isServiceMessage: true, disableBridging: message.disableBridging })),
    ];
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
    await client.applyReaction?.({
      clientName: message.clientName,
      chatId: message.chatId,
      messageId: message.messageId,
      reaction: emoji,
    });
    await this.forEachBridge(message.clientName, message.chatId, async (toClientName, toChatId, toClient) => {
      const targetId = this.convertRecentMessageId(
        message.clientName,
        message.chatId,
        message.messageId,
        toClientName,
        toChatId,
      )?.[0];
      if (targetId)
        toClient.applyReaction?.({ clientName: toClientName, chatId: toChatId, messageId: targetId, reaction: emoji });
    });
  }

  public async getAllReactionsForMessage(message: GenericMessage): Promise<GenericMessageReaction[]> {
    const { clientName, chatId, messageId } = message;
    const bridges = await getUnidirectionalBridgesByChat(clientName, chatId);
    return bridges
      .flatMap(({ toClient, toChatId }) => {
        if (
          !this.clients.has(toClient) ||
          !this.convertRecentMessageId(clientName, chatId, messageId, toClient, toChatId)?.[0]
        )
          return;
        return this.recentBridgedReactions.get(mapKey(clientName, chatId, messageId, toClient, toChatId));
      })
      .filter(Boolean) as GenericMessageReaction[];
  }

  public convertRecentMessageId(
    rc: string,
    rch: string,
    rm: string,
    lc: string,
    lch: string,
  ): [string, string | undefined] | undefined {
    return this.recentBridgedMessages.get(mapKey(rc, rch, rm, lc, lch));
  }

  public async setCommandList(commandList: { command: string; description: string }[]) {
    await Promise.all(Array.from(this.clients.values()).map((c) => c.setCommandList?.(commandList)));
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
      console.warn('[DefaultClientSet] Failed to initialize bot', clientName, e);
    }
  }

  private recordRecentMessageId(
    rc: string,
    rch: string,
    rm: string,
    lc: string,
    lch: string,
    lm: string,
    lmm?: string,
  ) {
    const key = mapKey(rc, rch, rm, lc, lch);
    this.recentBridgedMessages.set(key, [lm, lmm]);
    setTimeout(() => this.recentBridgedMessages.delete(key), TTL_MS).unref();
  }

  private recordRecentReaction(
    rc: string,
    rch: string,
    rm: string,
    lc: string,
    lch: string,
    reaction: GenericMessageReaction,
  ) {
    const key = mapKey(rc, rch, rm, lc, lch);
    const cur = this.recentBridgedReactions.get(key) ?? [];
    this.recentBridgedReactions.set(
      key,
      reaction.isRetracted
        ? cur.filter((r) => `${r.userId}|${r.reaction}` !== `${reaction.userId}|${reaction.reaction}`)
        : [...cur, reaction],
    );
    setTimeout(() => this.recentBridgedReactions.delete(key), TTL_MS).unref();
  }
}

export default new DefaultClientSet();

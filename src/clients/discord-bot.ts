import { EventEmitter } from 'events';
import discord, { escapeMarkdown, Events, GatewayIntentBits, Interaction, Message, Routes, TextChannel, Webhook } from 'discord.js';
import { applyMessageBridgingPrefix, GenericClient, GenericMessage, GenericMessageEntity, GenericMessageReaction, MessageToEdit, MessageToSend, prependMessageBridgingPrefix, ReactionStack, renderEntities } from './base';
import { convertDiscordMessage, convertDismoji, extractDiscordMedia } from './discord';
import config from '../config';
import { isDiscordWebhookEnabled } from 'src/database/discord';

export class DiscordBotClient extends EventEmitter implements GenericClient {
  public rest?: discord.REST;
  public client?: discord.Client;
  public botReady?: Promise<void>;
  private webhookForChannel = new Map<string, discord.Webhook>();
  private reactions = new ReactionStack();

  public async start(): Promise<void> {
    if (this.client) this.stop();
    if (!config['discord-bot']?.token) return;
    this.rest = new discord.REST({ version: '10' }).setToken(config['discord-bot'].token);
    this.client = new discord.Client({
      intents: [GatewayIntentBits.Guilds, GatewayIntentBits.GuildMessages, GatewayIntentBits.MessageContent],
    });

    this.client.on(Events.MessageCreate, async (message) => {
      if (message.author.id === this.client?.user?.id || (!message.content && !message.attachments?.size)) return;
      if (message.webhookId && [...this.webhookForChannel.values()].some((w) => w.id === message.webhookId)) return;
      this.emit('message', await this.transformMessage(message));
    });
    this.client.on(Events.InteractionCreate, (interaction) => {
      if (interaction.isChatInputCommand()) this.emit('message', this.transformInteraction(interaction));
    });
    const emitReaction = (isRetracted?: boolean) => (interaction: any, user: any) =>
      this.emit('reaction', {
        clientName: 'discord-bot', chatId: interaction.message.channelId, userId: user.id,
        messageId: interaction.message.id, reaction: convertDismoji(interaction.emoji.name!) ?? '👀', isRetracted,
      } satisfies GenericMessageReaction);
    this.client.on(Events.MessageReactionAdd, emitReaction());
    this.client.on(Events.MessageReactionRemove, emitReaction(true));

    this.botReady = new Promise<void>((resolve, reject) => {
      this.client!.once(Events.ClientReady, () => resolve());
      this.client!.login(config['discord-bot'].token).catch((err) => {
        this.client?.destroy();
        this.client = undefined;
        reject(err);
      });
    });
    await this.botReady;
    console.log(`[DiscordBotClient] Started! Bot invite link: ${this.getInviteLink()}`);
  }

  public async stop(): Promise<void> {
    this.client?.destroy();
    this.client = undefined;
  }

  private async resolveTarget(message: MessageToSend, formatReplyPrefix: boolean) {
    const channel = await this.client?.channels.fetch(message.chatId);
    if (!channel?.isSendable()) throw new Error(`Channel ${message.chatId} is not found or not sendable`);
    const shouldSpoof = message.bridgedMessage?.userDisplayName && channel instanceof TextChannel;
    const target = (shouldSpoof && (await this.getWebhookForChannel(channel))) || channel;
    const isWebhook = target instanceof Webhook;

    if (formatReplyPrefix && message.messageIdReplied && isWebhook) {
      try {
        const replied = await channel.messages.fetch(message.messageIdReplied);
        prependMessageBridgingPrefix(message, `[回复给 ${replied.author.username}: ${replied.content.slice(0, 10)}...]: `);
      } catch {
        prependMessageBridgingPrefix(message, `[回复给 未知消息]: `);
      }
      applyMessageBridgingPrefix(message);
    }
    if (!isWebhook && message.bridgedMessage?.userDisplayName) {
      prependMessageBridgingPrefix(message, `${message.bridgedMessage.userHandle}: `);
      applyMessageBridgingPrefix(message);
    }
    const content = `${this.renderEntitiesToDFM(message.entities ?? [], message.text)} ${message.media?.url ?? ''}`.trim();
    const reply = message.messageIdReplied && !isWebhook ? { messageReference: message.messageIdReplied } : undefined;
    return { target, isWebhook, content, reply };
  }

  public async sendMessage(message: MessageToSend): Promise<GenericMessage> {
    const { target, isWebhook, content, reply } = await this.resolveTarget(message, true);
    const hasExtraPayload = Boolean(
      message.platformMessageExtra?.files?.length ||
      message.platformMessageExtra?.embeds?.length ||
      message.platformMessageExtra?.stickers?.length,
    );
    const sent = await target.send({
      username: isWebhook ? message.bridgedMessage?.userDisplayName : undefined,
      avatarURL: isWebhook ? message.bridgedMessage?.userAvatarUrl : undefined,
      content: content || (hasExtraPayload ? undefined : '[空消息]'),
      reply,
      ...message.platformMessageExtra,
    });
    return await this.transformMessage(sent);
  }

  public async editMessage(message: MessageToEdit): Promise<void> {
    const { target, content, reply } = await this.resolveTarget(message, false);
    if (!content && !message.platformMessageExtra) return;
    const edit = target instanceof Webhook ? target.editMessage.bind(target) : target.messages.edit.bind(target.messages);
    await edit(message.messageId, { content: content || undefined, reply, ...message.platformMessageExtra });
  }

  public async applyReaction(reaction: GenericMessageReaction) {
    if (reaction.isRetracted) return await this.retractReaction(reaction);
    const { chatId, messageId, reaction: emoji } = reaction;
    const channel = await this.client?.channels.fetch(chatId);
    if (!channel?.isSendable()) return;
    this.reactions.push(`${chatId}|${messageId}`, emoji);
    await (await channel.messages.fetch(messageId))?.react(emoji);
  }

  public async retractReaction(reaction: GenericMessageReaction) {
    const { chatId, messageId, reaction: emoji } = reaction;
    const channel = await this.client?.channels.fetch(chatId);
    if (!channel?.isSendable()) return;
    const message = await channel.messages.fetch(messageId);
    const last = this.reactions.remove(`${chatId}|${messageId}`, emoji);
    if (last) await message?.react(last);
    else await message?.reactions.removeAll();
  }

  public async setCommandList(_commandList: { command: string; description: string }[]): Promise<void> {
    await this.rest?.put(Routes.applicationCommands(config['discord-bot'].clientId), { body: [] });
  }

  public async getChatTitle(chatId: string): Promise<string | undefined> {
    const channel: any = await this.client?.channels.fetch(chatId);
    if (!channel) return undefined;
    if (channel.guild?.name && channel.name) return `${channel.guild.name} / #${channel.name}`;
    return channel.name || undefined;
  }

  public isPossiblyKickedError(error: unknown): boolean {
    const e: any = error;
    return e?.code === 50001 || e?.code === 10003;
  }

  public async verifyRemovedFromChat(chatId: string): Promise<boolean> {
    if (!this.client) return false;
    try {
      const channel = await this.client.channels.fetch(chatId, { force: true });
      return !channel;
    } catch (e) {
      return this.isPossiblyKickedError(e);
    }
  }

  public getInviteLink() {
    return `https://discordapp.com/oauth2/authorize?client_id=${config['discord-bot'].clientId}&permissions=8533303838112832&scope=bot`;
  }

  private async transformMessage(message: Message): Promise<GenericMessage> {
    const attachments = [...message.attachments.values()];
    const reference = message.reference ? await message.fetchReference().catch(() => undefined) : undefined;
    const name = message.author?.globalName ?? message.author?.username;
    return {
      clientName: 'discord-bot',
      text: convertDiscordMessage(message.content ?? '') + (attachments.length > 1 ? ' ' + attachments.map((a) => a.url).join(' ') : ''),
      userId: message.author?.id, userHandle: name, userDisplayName: name,
      userLink: message.author?.id ? `https://discord.com/channels/@me/${message.author.id}` : undefined,
      chatId: message.channelId, messageId: message.id,
      media: extractDiscordMedia(attachments),
      messageIdReplied: reference?.id,
      messageReplied: reference && (await this.transformMessage(reference)),
      userIdReplied: reference?.author?.id,
      platformMessage: message,
      unixDate: Math.floor(new Date(message.createdTimestamp).getTime() / 1000),
      isServiceMessage: !!message.author?.bot,
    };
  }

  private async transformInteraction(interaction: Interaction): Promise<GenericMessage> {
    const name = interaction.user.globalName ?? interaction.user.username;
    return {
      clientName: 'discord-bot', text: interaction.toString(),
      userId: interaction.user.id, userHandle: name, userDisplayName: name,
      chatId: interaction.channelId!, messageId: interaction.id,
      platformMessage: interaction,
      unixDate: Math.floor(new Date(interaction.createdTimestamp).getTime() / 1000),
      isServiceMessage: !!interaction.user.bot,
    };
  }

  private async getWebhookForChannel(channel: TextChannel): Promise<Webhook | undefined> {
    if (!(await isDiscordWebhookEnabled(channel.id))) return undefined;
    try {
      if (!this.webhookForChannel.has(channel.id)) {
        const existing = (await channel.fetchWebhooks()).find((w) => w.applicationId === config['discord-bot'].clientId);
        const webhook = existing ?? (await channel.createWebhook({
          name: this.client?.user?.displayName ?? config.generalName,
          avatar: this.client?.user?.avatarURL() ?? '',
        }));
        this.webhookForChannel.set(channel.id, webhook);
      }
      return this.webhookForChannel.get(channel.id)!;
    } catch (e) {
      console.error(`Failed to create webhook for channel ${channel.id}: ${e}`);
    }
  }

  private renderEntitiesToDFM(entities: GenericMessageEntity[], text: string): string {
    const tagMap: Record<string, string> = { bold: '**', italic: '_', strikethrough: '~~', underline: '__', mention: '[@', link: '[' };
    return renderEntities(entities, text, escapeMarkdown, (e, isOpen) => {
      const tag = tagMap[e.type] || e.type;
      return !tag.startsWith('[') || isOpen ? (isOpen ? `\u200D${tag}` : `${tag}\u200D`) : `](${e.url})`;
    });
  }
}

export default new DiscordBotClient();

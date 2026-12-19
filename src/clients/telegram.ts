import { EventEmitter } from 'events';
import https from 'https';
import { Context, Telegraf } from 'telegraf';
import type { ChatMemberUpdated, Message, MessageEntity, MessageReactionUpdated, TelegramEmoji, Update, User } from 'telegraf/types';
import mime from 'mime-types';
import { applyMessageBridgingPrefix, GenericClient, GenericMessage, GenericMessageEntity, GenericMessageReaction, MessageToEdit, MessageToSend, prependMessageBridgingPrefix, ReactionStack } from './base';
import config, { getServerRoot } from '../config';
import { setTelegramFileId } from 'src/database/tgfile';

export const TELEGRAM_EMOJI = '👍,👎,❤,🔥,🥰,👏,😁,🤔,🤯,😱,🤬,😢,🎉,🤩,🤮,💩,🙏,👌,🕊,🤡,🥱,🥴,😍,🐳,❤‍🔥,🌚,🌭,💯,🤣,⚡,🍌,🏆,💔,🤨,😐,🍓,🍾,💋,🖕,😈,😴,😭,🤓,👻,👨‍💻,👀,🎃,🙈,😇,😨,🤝,✍,🤗,🫡,🎅,🎄,☃,💅,🤪,🗿,🆒,💘,🙉,🦄,😘,💊,🙊,😎,👾,🤷‍♂,🤷,🤷‍♀,😡'.split(',');

const MEDIA_SCALING = 1 / 3;
const serverRoot = getServerRoot();

const resolveUniqueFileId = async (fileId: string, fileUniqueId: string | null, label: string) => {
  if (!fileUniqueId) return null;
  try {
    await setTelegramFileId(fileUniqueId, fileId);
    return fileUniqueId;
  } catch (e) {
    console.warn(`[TelegramBotClient] ${label} error`, e);
    return null;
  }
};

export const fileIdToUrl = async (fileId: string, fileUniqueId: string | null, mimeType: string, gzipped = false) => {
  const id = (await resolveUniqueFileId(fileId, fileUniqueId, 'fileIdToUrl')) ?? fileId;
  return `${serverRoot}/f/${id}.${mime.extension(mimeType)}${gzipped ? '.gz' : ''}`;
};

export const toTelegramReactionEmoji = (emoji: string): TelegramEmoji =>
  ([emoji, emoji.replace(/\uFE0F/g, '')].find((c) => TELEGRAM_EMOJI.includes(c)) ?? '👀') as TelegramEmoji;

export const userIdToAvatarUrl = (userId: number) => `${serverRoot}/tavatar/${userId}`;

export const fileIdToTGSPreviewUrl = async (fileId: string, fileUniqueId: string | null) => {
  const id = await resolveUniqueFileId(fileId, fileUniqueId, 'fileIdToTGSPreviewUrl');
  return id ? `${serverRoot}/tgsuniq/${id}` : `${serverRoot}/tgs/${fileId}`;
};

const toTelegramEntities = (entities?: GenericMessageEntity[]) =>
  entities?.map((e) => ({
    type: e.type.replace(/^(link|mention)$/, 'text_link') as any,
    offset: e.offset, length: e.length, url: e.url, language: e.codeLanguage,
  }));

const telegramApiAgent = new https.Agent({ keepAlive: true, autoSelectFamilyAttemptTimeout: 5000 });

export class TelegramBotClient extends EventEmitter implements GenericClient<Message, User, any> {
  public bot: Telegraf<Context<Update>> = new Telegraf(config.telegram.token, { telegram: { agent: telegramApiAgent } });
  private reactions = new ReactionStack();
  private selfUserId?: number;

  public constructor() {
    super();
    this.bot.on('message', async (ctx: Context<Update.MessageUpdate>) => {
      if (!ctx.message || ctx.message.date * 1000 < Date.now() - 10000) return;
      const msg = await this.transformMessage(ctx.message);
      if (msg) this.emit('message', msg);
    });
    this.bot.on('edited_message', async (ctx: Context<Update.EditedMessageUpdate>) => {
      const msg = await this.transformMessage(ctx.editedMessage!);
      if (msg) this.emit('edit-message', msg);
    });
    this.bot.on('chat_member', async (ctx: Context<Update.ChatMemberUpdate>) => {
      const { old_chat_member: oldM, new_chat_member: newM } = ctx.chatMember;
      const tag = (m: any) => m.tag || m.custom_title || '(空)';
      if (tag(oldM) !== tag(newM) && newM.status !== 'left') this.handleTagChange(ctx.chatMember, tag(newM));
    });
    this.bot.on('message_reaction', (ctx: Context<Update.MessageReactionUpdate>) => this.handleReactionChange(ctx.messageReaction));
  }

  public async start(): Promise<void> {
    this.bot
      .launch({ allowedUpdates: ['message', 'edited_message', 'chat_member', 'poll', 'message_reaction'] })
      .catch((e) => console.error('[TelegramBotClient] Polling launch failed:', e));
  }

  public async stop(): Promise<void> {
    this.bot.stop();
  }

  private applyPrefix(message: MessageToSend) {
    if (message.bridgedMessage?.userDisplayName) {
      prependMessageBridgingPrefix(message, `${message.bridgedMessage.userDisplayName}: `);
      applyMessageBridgingPrefix(message);
    }
  }

  private async callWithRateLimitRetry<T>(fn: () => Promise<T>, maxRetries = 2): Promise<T> {
    for (let attempt = 0; ; attempt++) {
      try {
        return await fn();
      } catch (e: any) {
        const retryAfter = Number(e?.response?.parameters?.retry_after);
        if (e?.response?.error_code !== 429 || !Number.isFinite(retryAfter) || retryAfter > 15 || attempt >= maxRetries) {
          throw e;
        }
        await new Promise((r) => setTimeout(r, Math.max(retryAfter, 1) * 1000 + 500));
      }
    }
  }

  private isTelegramRemoteUrlFetchError(e: any): boolean {
    const desc = String(e?.response?.description ?? e?.message ?? '');
    return e?.response?.error_code === 400 && /failed to get HTTP URL content|wrong file identifier\/HTTP URL specified/i.test(desc);
  }

  public async sendMessage(message: MessageToSend): Promise<GenericMessage> {
    this.applyPrefix(message);
    const method = ({
      sticker: 'sendSticker',
      photo: (message.media?.size ?? 0) < 5000000 ? 'sendPhoto' : 'sendDocument',
      video: 'sendVideo',
      file: 'sendDocument',
    } as const)[message.media?.type as 'sticker' | 'photo' | 'video' | 'file'] ?? 'sendMessage';

    const options = {
      reply_to_message_id: message.messageIdReplied ? Number(message.messageIdReplied) : undefined,
      caption: message.media ? message.text : undefined,
      [message.media ? 'caption_entities' : 'entities']: toTelegramEntities(message.entities),
      disable_notification: true,
      ...message.platformMessageExtra,
    };
    const content = message.media?.telegramFileId ?? message.media?.url ?? message.text;
    let sent: any;
    let fellBackToText = false;
    try {
      sent = await this.callWithRateLimitRetry(() => (this.bot.telegram as any)[method](message.chatId, content, options));
    } catch (e) {
      if (!message.media || !this.isTelegramRemoteUrlFetchError(e)) throw e;
      if (message.media.fetchData) {
        try {
          const source = await message.media.fetchData();
          sent = await this.callWithRateLimitRetry(() =>
            (this.bot.telegram as any)[method](message.chatId, { source }, options),
          );
        } catch (uploadErr) {
          console.warn('[TelegramBotClient] Direct media upload fallback failed, falling back to link:', (uploadErr as any)?.message ?? uploadErr);
        }
      }
      if (!sent) {
        fellBackToText = true;
        const fallbackText = `${message.text} ${message.media.url ?? ''}`.trim();
        sent = await this.callWithRateLimitRetry(() =>
          this.bot.telegram.sendMessage(message.chatId, fallbackText, {
            reply_to_message_id: options.reply_to_message_id,
            entities: toTelegramEntities(message.entities),
            disable_notification: true,
            ...message.platformMessageExtra,
          }),
        );
      }
    }
    if (message.media?.type === 'sticker' && !fellBackToText) {
      const second = await this.callWithRateLimitRetry(() => this.bot.telegram.sendMessage(message.chatId, message.text, options));
      return { ...message, ...(await this.transformMessage(sent)), mediaMessageId: String(sent.message_id), messageId: String(second.message_id) };
    }
    const result: GenericMessage = { ...message, ...(await this.transformMessage(sent)) };
    this.emit('sent-message', result);
    return result;
  }

  public async editMessage(message: MessageToEdit): Promise<void> {
    this.applyPrefix(message);
    const entities = toTelegramEntities(message.entities);
    if (!message.media) {
      await this.callWithRateLimitRetry(() =>
        this.bot.telegram.editMessageText(message.chatId, Number(message.messageId), undefined, message.text, { entities }),
      );
      return;
    }
    if (message.media.type === 'sticker') return;
    const mediaType = message.media.type === 'file' ? 'document' : message.media.type;
    const mediaUrl = message.media.url!;
    await this.callWithRateLimitRetry(() =>
      this.bot.telegram.editMessageMedia(message.chatId, Number(message.messageId), undefined, {
        type: mediaType,
        media: mediaUrl,
        caption: message.text,
        caption_entities: entities,
      }),
    );
  }

  public async applyReaction(reaction: GenericMessageReaction) {
    if (reaction.isRetracted) return await this.retractReaction(reaction);
    const { chatId, messageId, reaction: emoji } = reaction;
    this.reactions.push(`${chatId}|${messageId}`, emoji);
    await this.callWithRateLimitRetry(() =>
      this.bot.telegram.setMessageReaction(chatId, Number(messageId), [{ type: 'emoji', emoji: toTelegramReactionEmoji(emoji) }]),
    );
  }

  public async retractReaction(reaction: GenericMessageReaction) {
    const { chatId, messageId, reaction: emoji } = reaction;
    const last = this.reactions.remove(`${chatId}|${messageId}`, emoji);
    await this.callWithRateLimitRetry(() =>
      this.bot.telegram.setMessageReaction(chatId, Number(messageId), last ? [{ type: 'emoji', emoji: toTelegramReactionEmoji(last) }] : []),
    );
  }

  public async setCommandList(commandList: { command: string; description: string }[]): Promise<void> {
    await this.bot.telegram.setMyCommands(commandList);
  }

  public async getChatTitle(chatId: string): Promise<string | undefined> {
    const chat: any = await this.bot.telegram.getChat(chatId);
    const title = chat?.title || [chat?.first_name, chat?.last_name].filter(Boolean).join(' ') || chat?.username;
    return typeof title === 'string' && title.trim() ? title.trim() : undefined;
  }

  public isPossiblyKickedError(error: unknown): boolean {
    const e: any = error;
    const code = e?.response?.error_code;
    const desc = String(e?.response?.description ?? e?.message ?? '');
    if (code === 403) {
      return /bot was kicked|bot is not a member|chat was deleted|group chat was deactivated|bot was blocked/i.test(desc);
    }
    if (code === 400) {
      return /chat not found|group chat was upgraded to a supergroup/i.test(desc);
    }
    return false;
  }

  public async verifyRemovedFromChat(chatId: string): Promise<boolean> {
    try {
      if (!this.selfUserId) {
        const me = await this.bot.telegram.getMe();
        this.selfUserId = me.id;
      }
      const member = await this.bot.telegram.getChatMember(chatId, this.selfUserId);
      return member.status === 'left' || member.status === 'kicked';
    } catch (e: any) {
      return this.isPossiblyKickedError(e);
    }
  }

  public async transformMessage(message: Message): Promise<GenericMessage> {
    const text = ('text' in message && message.text) || ('caption' in message && message.caption) || '';
    const reply = 'reply_to_message' in message ? message.reply_to_message : undefined;
    const rawEntities: MessageEntity[] | undefined = 'entities' in message ? (message as any).entities : undefined;
    const result: GenericMessage = {
      clientName: 'telegram', text,
      userId: String(message.from!.id),
      userHandle: this.getUserHandle(message.from),
      userDisplayName: this.getUserDisplayName(message.from),
      userLink: this.getUserLink(message.from),
      userAvatarUrl: message.from ? userIdToAvatarUrl(message.from.id) : undefined,
      chatId: String(message.chat.id),
      messageId: String(message.message_id),
      messageIdReplied: reply ? String(reply.message_id) : undefined,
      messageReplied: reply ? await this.transformMessage(reply) : undefined,
      userIdReplied: reply?.from ? String(reply.from.id) : undefined,
      userNameReplied: reply ? this.getUserDisplayName(reply.from) : undefined,
      userLinkReplied: reply ? this.getUserLink(reply.from) : undefined,
      platformMessage: message,
      unixDate: message.date,
      entities: rawEntities?.map((e) => this.transformEntity(e, text)).filter(Boolean) as any[],
    };

    if (rawEntities?.some((e) => e.type === 'spoiler')) {
      const buf = Buffer.from(text, 'utf16le');
      for (const s of rawEntities.filter((e) => e.type === 'spoiler')) {
        for (let i = 0; i < s.length; i++) buf.write('\u2588', (s.offset + i) * 2, 2, 'utf16le');
      }
      result.text = buf.toString('utf16le');
    }
    if ('poll' in message) {
      const p: any = message.poll;
      const anon = p.is_anonymous;
      result.text = `[${anon ? '匿名投票' : '投票'}] ${p.question ?? ''}\n\n${p.description ?? ''}\n\n${p.options.map((o: any) => `- ${o.text}${anon ? '' : ` (${o.voter_count} 人投票)`}`).join('\n')}\n\n${p.total_voter_count} 人已投票`;
    }
    if (rawEntities?.some((e) => e.type === 'custom_emoji')) prependMessageBridgingPrefix(result, '[点击 emoji 查看对应自定义表情] ');
    if ('forward_origin' in message || 'forward_from' in message) prependMessageBridgingPrefix(result, `[转发自 ${this.transformForwardOrigin(message)}] `);

    const sticker = 'sticker' in message ? message.sticker : undefined;
    const photo = 'photo' in message ? message.photo.slice(-1)[0] : undefined;
    const video = 'video' in message ? message.video : 'animation' in message ? message.animation : undefined;
    const audio = 'audio' in message ? message.audio : undefined;
    const file = 'document' in message ? message.document : undefined;
    const att: any = video ?? photo ?? audio ?? sticker ?? file;
    const thumb = att?.thumbnail;
    const thumbnail = thumb && {
      url: await fileIdToUrl(thumb.file_id, thumb.file_unique_id, 'image/jpeg'),
      width: Math.round(thumb.width * MEDIA_SCALING), height: Math.round(thumb.height * MEDIA_SCALING),
      size: thumb.file_size, mimeType: 'image/jpeg', fetchData: () => this.downloadFile(thumb.file_id),
    };
    if (!att?.file_id) return result;

    const { file_id: fileId, file_unique_id: fileUniqueId } = att;
    if (sticker?.is_animated) {
      prependMessageBridgingPrefix(result, `[${sticker.emoji ?? '🖼️'} TGS 贴纸] ${await fileIdToTGSPreviewUrl(fileId, fileUniqueId!)} `);
      result.stickerPreview = thumbnail;
    } else if (photo && 'has_media_spoiler' in message && message.has_media_spoiler) {
      prependMessageBridgingPrefix(result, `[带有内容警告的媒体] ${await fileIdToUrl(fileId, fileUniqueId!, 'image/jpeg')} `);
    } else {
      const [prefix, type, mimeType, extra] = sticker
        ? [`[${sticker.emoji ?? '🖼️'} 贴纸] `, 'sticker' as const, sticker.is_video ? 'video/webm' : 'image/jpeg', { width: Math.round(sticker.width * MEDIA_SCALING), height: Math.round(sticker.height * MEDIA_SCALING), telegramFileId: sticker.file_id }]
        : video
          ? ['[视频] ', 'video' as const, video.mime_type ?? 'video/mp4', { width: Math.round(video.width * MEDIA_SCALING), height: Math.round(video.height * MEDIA_SCALING), isAnimation: 'animation' in message || undefined }]
          : photo
            ? ['[图片] ', 'photo' as const, 'image/jpeg', { width: Math.round(photo.width * MEDIA_SCALING), height: Math.round(photo.height * MEDIA_SCALING) }]
            : ['[文件] ', 'file' as const, (file ?? audio)?.mime_type ?? 'application/octet-stream', {}];
      prependMessageBridgingPrefix(result, prefix);
      result.media = {
        type, mimeType, size: att.file_size ?? 0, thumbnail, ...extra,
        url: await fileIdToUrl(fileId, fileUniqueId!, mimeType),
        fetchData: () => this.downloadFile(fileId),
      };
    }
    return result;
  }

  private async downloadFile(fileId: string): Promise<Buffer> {
    const res = await fetch(await this.bot.telegram.getFileLink(fileId));
    if (!res.ok) throw new Error(`Telegram file download failed (HTTP ${res.status})`);
    return Buffer.from(await res.arrayBuffer());
  }

  private handleTagChange(chatMember: ChatMemberUpdated, newTag: string) {
    this.emit('bot-message', {
      clientName: 'telegram',
      chatId: String(chatMember.chat.id),
      text: `${this.getUserDisplayName(chatMember.old_chat_member.user)} 的头衔已变更为 ${newTag}。(/tag)`,
    });
  }

  private handleReactionChange(reactions: MessageReactionUpdated) {
    const emit = (list: any[], isRetracted?: boolean) => {
      for (const r of list) {
        this.emit('reaction', {
          clientName: 'telegram', chatId: String(reactions.chat.id), userId: String(reactions.user?.id),
          messageId: String(reactions.message_id),
          userDisplayName: isRetracted ? undefined : this.getUserDisplayName(reactions.user),
          reaction: r.type === 'emoji' ? r.emoji : '👀',
          isRetracted,
          customReactionUrl: !isRetracted && r.type === 'custom_emoji' ? `${serverRoot}/tgmoji/${r.custom_emoji_id}` : undefined,
        } satisfies GenericMessageReaction);
      }
    };
    emit(reactions.old_reaction.filter((r: any) => !reactions.new_reaction.includes(r)), true);
    emit(reactions.new_reaction.filter((r: any) => !reactions.old_reaction.includes(r)));
  }

  private getUserHandle = (user?: User): string => user?.username ?? this.getUserDisplayName(user);
  private getUserDisplayName = (user?: User): string => `${user?.first_name ?? ''} ${user?.last_name ?? ''}`.trim();
  private getUserLink = (user?: User): string | undefined => user && (user.username ? `https://t.me/${user.username}` : `tg://user?id=${user.id}`);

  private transformForwardOrigin(message: any) {
    const o = message.forward_origin;
    return o?.sender_user_name || o?.sender_chat?.title || o?.chat?.title || message.forward_sender_name
      || this.getUserDisplayName(o?.sender_user || o?.chat || o?.sender_chat || message.forward_from) || '未知会话';
  }

  private transformEntity(entity: MessageEntity, text: string): GenericMessageEntity | undefined {
    const { type, offset, length } = entity;
    if (['bold', 'italic', 'underline', 'strikethrough', 'blockquote', 'code', 'pre'].includes(type)) return { type: type as any, offset, length };
    if (type === 'text_link') return { type: 'link', offset, length, url: entity.url };
    if (type === 'text_mention') return { type: 'mention', offset, length, url: this.getUserLink(entity.user) };
    if (type === 'custom_emoji') return { type: 'link', offset, length, url: `${serverRoot}/tgmoji/${entity.custom_emoji_id}` };
    if ((type as any) === 'expandable_blockquote') return { type: 'blockquote', offset, length };
    const sub = Buffer.from(text, 'utf16le').subarray(offset * 2, (offset + length) * 2).toString('utf16le');
    if (type === 'url') return { type: 'link', offset, length, url: sub };
    if (type === 'spoiler') return { type: 'link', offset, length, url: `https://httpbin.org/base64/${encodeURIComponent(Buffer.from(text).toString('base64'))}` };
    if (type === 'mention') return { type: 'mention', offset, length, url: `https://t.me/${sub.replace(/^@/, '')}` };
  }
}

export default new TelegramBotClient();

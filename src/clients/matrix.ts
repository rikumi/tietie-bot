import { EventEmitter } from 'events';
import fs from 'fs';
import path from 'path';
import util from 'util';
import { fetch, Agent } from 'undici';
import { load as $ } from 'cheerio';
import { MatrixClient, SimpleFsStorageProvider, AutojoinRoomsMixin, IWhoAmI } from 'matrix-bot-sdk';
import config, { getServerRoot } from '../config';
import { applyMessageBridgingPrefix, GenericClient, GenericMedia, GenericMessage, GenericMessageEntity, GenericMessageReaction, MessageToEdit, MessageToSend, prependMessageBridgingPrefix, renderEntities } from './base';

const escapeHTML = (str: string) => str.replace(/[&<>"']/g, (c) => ({ '&': '&amp;', '<': '&lt;', '>': '&gt;', '"': '&quot;', "'": '&#039;' }[c]!));
const mxcLogFile = path.resolve(__dirname, '../../matrix-log.txt');
if (fs.existsSync(mxcLogFile)) fs.rmSync(mxcLogFile, { recursive: true, force: true });
const mxcLog = (text: string) => fs.appendFileSync(mxcLogFile, `[${new Date().toISOString().replace(/T/, ' ').trim()}] ${text}\n`);

export const mxcToUrl = (mxcUri: string) => `${getServerRoot()}/mxc/${mxcUri.replace(/^mxc:\/\//, '')}`;

export class MatrixUserBotClient extends EventEmitter implements GenericClient<any, any, any> {
  public bot!: MatrixClient;
  public botInfo?: IWhoAmI;
  private cachedMedia = new Map<string, string>();
  private recentReceivedReactions = new Map<string, GenericMessageReaction>();
  private recentSentReactions = new Map<string, string>();
  private outgoingReactionUsers = new Map<string, Set<string>>();
  private pendingMediaUpload?: Promise<void>;

  public constructor() {
    super();
    const accessToken = config.matrix?.token;
    if (!accessToken) return;
    const storage = new SimpleFsStorageProvider(path.resolve(__dirname, '../../matrix-bot-storage.json'));
    this.bot = new MatrixClient('https://' + (config.matrix.server || 'matrix.org'), accessToken, storage);
    this.bot.on('room.message', this.handleMessage);
    this.bot.on('room.redaction', this.handleRedaction);
    this.bot.on('room.event', (roomId, msg) => {
      if (msg.type === 'm.sticker') this.handleMessage(roomId, msg);
      if (msg.type === 'm.reaction') this.handleReaction(roomId, msg);
    });
    AutojoinRoomsMixin.setupOnClient(this.bot);
    this.fetchBotInfo();
    process.on('SIGINT', async () => { await this.pendingMediaUpload; process.exit(0); });
  }

  public async start(): Promise<void> { this.bot?.start(); }
  public async stop(): Promise<void> { this.bot?.stop(); }

  public async getChatTitle(chatId: string): Promise<string | undefined> {
    if (!this.bot) return undefined;
    try {
      const nameState = await this.bot.getRoomStateEvent(chatId, 'm.room.name', '');
      if (typeof nameState?.name === 'string' && nameState.name.trim()) return nameState.name.trim();
    } catch {}
    try {
      const aliasState = await this.bot.getRoomStateEvent(chatId, 'm.room.canonical_alias', '');
      if (typeof aliasState?.alias === 'string' && aliasState.alias.trim()) return aliasState.alias.trim();
    } catch {}
    return undefined;
  }

  public isPossiblyKickedError(error: unknown): boolean {
    const e: any = error;
    const errcode = e?.errcode ?? e?.body?.errcode;
    const desc = String(e?.error ?? e?.body?.error ?? e?.message ?? '');
    if (errcode === 'M_NOT_FOUND') return true;
    return errcode === 'M_FORBIDDEN' && /not in room|not a member|kicked|banned/i.test(desc);
  }

  public async verifyRemovedFromChat(chatId: string): Promise<boolean> {
    if (!this.bot) return false;
    try {
      const joined = await this.bot.getJoinedRooms();
      return Array.isArray(joined) && !joined.includes(chatId);
    } catch {
      return false;
    }
  }

  private applyPrefix(message: MessageToSend) {
    if (message.bridgedMessage?.userDisplayName) {
      prependMessageBridgingPrefix(message, `${message.bridgedMessage.userDisplayName}: `);
      applyMessageBridgingPrefix(message);
    }
  }

  private async buildMediaPayload(media: GenericMedia, body: string) {
    const { type, mimeType, width, height, size, url, thumbnail } = media;
    const matrixType = type === 'sticker' && !mimeType.startsWith('image/') ? 'video' : type === 'photo' ? 'image' : type;
    return {
      matrixType,
      content: {
        body,
        msgtype: 'm.' + matrixType,
        url: await this.getMxcUriAndBeginUpload(url!),
        info: {
          w: width, h: height, mimetype: mimeType!, size: size!,
          thumbnail_url: thumbnail && (await this.getMxcUriAndBeginUpload(thumbnail.url)),
          thumbnail_info: thumbnail && { w: thumbnail.width, h: thumbnail.height, mimetype: thumbnail.mimeType, size: thumbnail.size },
        },
      },
    };
  }

  private async sendEventWithRetry(roomId: string, eventType: string, content: any, maxRetries = 2): Promise<string> {
    for (let attempt = 0; ; attempt++) {
      try {
        return await this.bot.sendEvent(roomId, eventType, content);
      } catch (e: any) {
        const isRateLimited = e?.errcode === 'M_LIMIT_EXCEEDED' || e?.statusCode === 429;
        if (!isRateLimited || attempt >= maxRetries) throw e;
        const retryMs = Math.min(Math.max(Number(e?.retryAfterMs ?? e?.body?.retry_after_ms ?? 1500), 200), 10_000);
        await new Promise((r) => setTimeout(r, retryMs + 100));
      }
    }
  }

  public async sendMessage(message: MessageToSend): Promise<GenericMessage> {
    this.applyPrefix(message);
    let mediaMessageId: string | undefined;
    if (message.media) {
      const { matrixType, content } = await this.buildMediaPayload(message.media, '');
      mediaMessageId = await this.sendEventWithRetry(message.chatId, matrixType === 'sticker' ? 'm.sticker' : 'm.room.message', {
        ...content, 'mx.rkm.tietie-bot.message': message,
      });
    }
    const messageId = await this.sendEventWithRetry(message.chatId, 'm.room.message', {
      body: message.text,
      format: message.entities ? 'org.matrix.custom.html' : undefined,
      formatted_body: message.entities ? this.renderEntitiesToHTML(message.entities, message.text) : message.text,
      msgtype: 'm.text',
      'm.relates_to': message.messageIdReplied ? { 'm.in_reply_to': { event_id: message.messageIdReplied } } : undefined,
      'mx.rkm.tietie-bot.message': message,
    });
    return {
      ...message, clientName: 'matrix', messageId, mediaMessageId,
      userId: this.botInfo!.user_id, userHandle: this.botInfo!.user_id, userDisplayName: this.botInfo!.user_id,
      platformMessage: { id: messageId, content: message.text }, unixDate: Math.floor(Date.now() / 1000),
    };
  }

  public async editMessage(message: MessageToEdit): Promise<void> {
    this.applyPrefix(message);
    if (message.media && message.mediaMessageId) {
      const { content } = await this.buildMediaPayload(message.media, '[已编辑媒体]');
      await this.sendEventWithRetry(message.chatId, 'm.room.message', {
        body: '[已编辑媒体]', msgtype: content.msgtype, 'mx.rkm.tietie-bot.message': message,
        'm.new_content': content,
        'm.relates_to': { rel_type: 'm.replace', event_id: message.mediaMessageId },
      });
    }
    await this.sendEventWithRetry(message.chatId, 'm.room.message', {
      body: `* ${message.text}`, msgtype: 'm.text',
      'm.new_content': {
        body: message.text,
        format: message.entities ? 'org.matrix.custom.html' : undefined,
        formatted_body: message.entities ? this.renderEntitiesToHTML(message.entities, message.text) : message.text,
        msgtype: 'm.text',
      },
      'm.relates_to': { rel_type: 'm.replace', event_id: message.messageId },
    });
  }

  public async applyReaction(reaction: GenericMessageReaction) {
    if (reaction.isRetracted) return await this.retractReaction(reaction);
    const { chatId, messageId, reaction: emoji } = reaction;
    const key = `${messageId}|${emoji}`;
    const user = reaction.userId ?? '';
    const users = this.outgoingReactionUsers.get(key) ?? new Set<string>();
    const alreadySent = users.size > 0 || this.recentSentReactions.has(key);
    users.add(user);
    this.outgoingReactionUsers.set(key, users);
    if (alreadySent) return;
    try {
      const eventId = await this.sendEventWithRetry(chatId, 'm.reaction', {
        'm.relates_to': { rel_type: 'm.annotation', event_id: messageId, key: emoji },
      });
      this.recentSentReactions.set(key, eventId);
      setTimeout(() => {
        this.recentSentReactions.delete(key);
        this.outgoingReactionUsers.delete(key);
      }, 1000 * 60 * 60).unref();
    } catch (e: any) {
      if (e?.errcode === 'M_DUPLICATE_ANNOTATION') return;
      users.delete(user);
      if (users.size === 0) this.outgoingReactionUsers.delete(key);
      throw e;
    }
  }

  public async retractReaction(reaction: GenericMessageReaction) {
    const key = `${reaction.messageId}|${reaction.reaction}`;
    const users = this.outgoingReactionUsers.get(key);
    if (users) {
      users.delete(reaction.userId ?? '');
      if (users.size > 0) return;
      this.outgoingReactionUsers.delete(key);
    }
    const eventId = this.recentSentReactions.get(key);
    if (!eventId) return;
    this.recentSentReactions.delete(key);
    await this.sendEventWithRetry(reaction.chatId, 'm.room.redaction', { redacts: eventId });
  }

  private async transformMessage(message: any, roomId: string): Promise<GenericMessage> {
    const attType = message.content.info?.mimetype?.split('/')[0];
    const edited = message.content['m.new_content'];
    const getBody = (m: any) => (m.formatted_body ? $(m.formatted_body.split(/<\/\s*mx-reply\s*>/i).pop()).text() : m.body);
    const media = attType ? {
      type: ({ image: 'photo', video: 'video' } as any)[attType] || 'file',
      url: mxcToUrl(message.content.url), mimeType: message.content.info?.mimetype, size: message.content.info?.size,
    } : undefined;
    const repliedId = message.content['m.relates_to']?.['m.in_reply_to']?.event_id;
    const repliedMsg = repliedId && (await this.bot.getEvent(roomId, repliedId).catch(console.error));
    const [senderUser, repliedUser] = await Promise.all([
      this.bot.getUserProfile(message.sender).catch(console.error),
      repliedMsg ? this.bot.getUserProfile(repliedMsg.sender).catch(console.error) : undefined,
    ]);
    const handle = message.sender.match(/\w+/)[0];
    const result: GenericMessage = {
      clientName: 'matrix', text: getBody(edited ?? message.content),
      userId: message.sender, userHandle: handle, userDisplayName: senderUser?.displayname ?? handle,
      userLink: `https://matrix.to/#/${message.sender}`,
      userAvatarUrl: senderUser?.avatar_url ? mxcToUrl(senderUser.avatar_url) : undefined,
      chatId: roomId, messageId: edited ? message.content['m.relates_to'].event_id : message.event_id,
      media, messageIdReplied: repliedId,
      messageReplied: repliedMsg ? await this.transformMessage(repliedMsg, roomId) : undefined,
      userIdReplied: repliedMsg?.sender, userNameReplied: repliedId && repliedUser?.displayname,
      platformMessage: message, unixDate: Math.floor(message.origin_server_ts / 1000),
    };
    if (result.media?.url) {
      try {
        const res = await fetch(media!.url, { method: 'HEAD' });
        console.log('MatrixUserBotClient HEAD media finished:', res.status);
      } catch (e) {
        console.warn('MatrixUserBotClient HEAD media error, falling back to text link:', e);
        return { ...result, media: undefined, text: `${result.text} \n\n[损坏或异步的媒体文件] ${result.media.url}`.trim() };
      }
    }
    return result;
  }

  private handleMessage = async (roomId: string, message: any) => {
    if ('mx.rkm.tietie-bot.message' in message.content) return;
    const msg = await this.transformMessage(message, roomId);
    if (msg.userId === this.botInfo?.user_id) return;
    this.emit(message.content['m.new_content'] ? 'edit-message' : 'message', msg);
  };

  private handleReaction = async (roomId: string, message: any) => {
    if (message.sender === this.botInfo?.user_id) return;
    const sender = await this.bot.getUserProfile(message.sender).catch(console.error);
    const reaction: GenericMessageReaction = {
      clientName: 'matrix', chatId: roomId, messageId: message.content['m.relates_to'].event_id,
      userId: message.sender, userDisplayName: sender?.displayname ?? message.sender.match(/\w+/)[0],
      reaction: message.content['m.relates_to'].key,
    };
    this.recentReceivedReactions.set(message.event_id, reaction);
    setTimeout(() => this.recentReceivedReactions.delete(message.event_id), 1000 * 60 * 60).unref();
    this.emit('reaction', reaction);
  };

  private handleRedaction = async (roomId: string, message: any) => {
    const reaction = this.recentReceivedReactions.get(message.content.redacts);
    if (!reaction) return;
    const sender = await this.bot.getUserProfile(message.sender).catch(console.error);
    this.emit('reaction', {
      clientName: 'matrix', chatId: roomId, messageId: reaction.messageId,
      userId: message.sender, userDisplayName: sender?.displayname ?? message.sender.match(/\w+/)[0],
      reaction: reaction.reaction, isRetracted: true,
    } satisfies GenericMessageReaction);
  };

  private async fetchBotInfo() {
    try {
      this.botInfo = await this.bot.getWhoAmI();
      console.log('[MatrixUserBotClient] fetchBotInfo finish', this.botInfo);
    } catch (e) {
      console.error('[MatrixUserBotClient] fetchBotInfo error, retry in 5s', e);
      setTimeout(() => this.fetchBotInfo(), 5000).unref();
    }
  }

  private async getMxcUriAndBeginUpload(url: string) {
    const existing = this.cachedMedia.get(url);
    if (existing) return existing;
    while (this.pendingMediaUpload) await this.pendingMediaUpload;
    mxcLog(`Fetching MXC URI for ${url}`);
    const uriPromise = this.bot.doRequest('POST', '/_matrix/media/v1/create').then((res) => {
      mxcLog(`Fetched MXC URI for ${url}: ${res.content_uri}`);
      return res.content_uri;
    });
    this.pendingMediaUpload = Promise.race([
      uriPromise.then((uri) => this.uploadToMxcUri(uri, url)),
      new Promise<void>((r) => setTimeout(r, 60000)),
    ]).finally(() => { this.pendingMediaUpload = undefined; });
    return await uriPromise;
  }

  private async uploadToMxcUri(mxcUri: string, url: string) {
    mxcLog(`Uploading to MXC URI ${mxcUri}`);
    const [, serverName, mediaId] = /^mxc:\/\/(.*?)\/(.+)$/.exec(mxcUri)!;
    for (let retry = 0; retry < 3; retry++) {
      try {
        const res = await fetch(url, { dispatcher: new Agent({ connect: { rejectUnauthorized: false } }) });
        const contentType = res.headers.get('Content-Type') ?? res.headers.get('content-type') ?? 'application/octet-stream';
        const buffer = Buffer.from(await res.arrayBuffer());
        console.log('[MatrixUserBotClient] Uploading to Matrix:', mxcUri);
        await this.bot.doRequest('PUT', `/_matrix/media/v3/upload/${serverName}/${mediaId}`, { filename: contentType.replace(/\//g, '.') }, buffer, 60000, undefined, contentType);
        this.cachedMedia.set(url, mxcUri);
        mxcLog(`Uploaded to MXC URI ${mxcUri}`);
        break;
      } catch (e) {
        mxcLog(`Failed to upload to MXC URI ${mxcUri} for ${url}, scheduling retry: ${util.inspect(e)}`);
        await new Promise<void>((r) => setTimeout(r, 60000));
      }
    }
  }

  public async flushMedia(mxcUri: string) {
    if (!mxcUri) return;
    const [, serverName, mediaId] = /^mxc:\/\/(.*?)\/(.+)$/.exec(mxcUri)!;
    await this.bot.doRequest('PUT', `/_matrix/media/v3/upload/${serverName}/${mediaId}`, { filename: 'invalid' }, Buffer.from('Resource failed to upload'), 60000, undefined, 'text/plain');
  }

  private renderEntitiesToHTML(entities: GenericMessageEntity[], text: string): string {
    const tagMap: Record<string, string> = { bold: 'strong', italic: 'em', strikethrough: 'del', underline: 'u', mention: 'a', link: 'a', newline: 'br' };
    return renderEntities(entities, text, escapeHTML, (e, isOpen) => {
      const tag = tagMap[e.type] || e.type;
      return isOpen ? `<${tag}${e.url ? ` href="${e.url.replace(/"/g, '&quot;')}"` : ''}>` : `</${tag}>`;
    }, true);
  }
}

export default new MatrixUserBotClient();

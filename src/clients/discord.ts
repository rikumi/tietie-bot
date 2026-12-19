import crypto from 'node:crypto';
import * as dismoji from 'discord-emoji';
import { EventEmitter } from 'events';
import { fetch as undiciFetch, WebSocket as UndiciWebSocket, type RequestInit as UndiciRequestInit, type Response as UndiciResponse } from 'undici';

import { applyMessageBridgingPrefix, GenericClient, GenericMessage, MessageToEdit, MessageToSend, prependMessageBridgingPrefix } from './base';
import config from '../config';

const DISCORD_API_BASE = 'https://discord.com/api/v9';
const DISCORD_GATEWAY_URL = 'wss://gateway.discord.gg/?encoding=json&v=9';
const DISCORD_EPOCH = 1420070400000n;

const CHROME_USER_AGENT =
  'Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/159.0.0.0 Safari/537.36';
const CHROME_VERSION = '159.0.0.0';
const CHROME_SEC_CH_UA = '"Chromium";v="159", "Not;A=Brand";v="24", "Google Chrome";v="159"';
const FALLBACK_CLIENT_BUILD_NUMBER = 697750;
const GATEWAY_CAPABILITIES = 30717;

const NON_RECOVERABLE_CLOSE_CODES = new Set([4004, 4010, 4011, 4012, 4013, 4014]);
const SPAM_MODE_INTERVAL = 3000;
const SPAM_MODE_COUNT = 10;

export const convertDismoji = (emojiName: string): string | undefined => {
  for (const category of Object.keys(dismoji)) {
    const emoji = (dismoji as any)[category][emojiName];
    if (typeof emoji === 'string') return emoji;
  }
  return undefined;
};

export const convertDiscordMessage = (text: string) =>
  text
    .replace(/([\u04c7-\u0591\u05D0-\u05EA\u05F0-\u05F4\u0600-\u06FF\uFE70-\uFEFF])/g, '$1\u202C')
    .replace(/\\/g, '')
    .replace(/:(\w+):/g, (match, emojiName) => convertDismoji(emojiName) ?? match);

export const extractDiscordMedia = (attachments: any[]) => {
  const single = attachments.length === 1 ? attachments[0] : undefined;
  if (!single) return undefined;
  const contentType: string = single.contentType ?? single.content_type ?? '';
  return {
    type: ({ image: 'photo', video: 'video' } as Record<string, 'photo' | 'video'>)[contentType.split('/')[0]] || ('file' as const),
    url: single.url,
    mimeType: contentType,
    size: single.size,
  };
};

const generateSnowflakeNonce = (): string => ((BigInt(Date.now()) - DISCORD_EPOCH) << 22n).toString();

export const buildDiscordSuperProperties = (buildNumber: number) => ({
  os: 'Windows', browser: 'Chrome', device: '', system_locale: 'zh-CN', has_client_mods: false,
  browser_user_agent: CHROME_USER_AGENT, browser_version: CHROME_VERSION, os_version: '10',
  referrer: '', referring_domain: '', referrer_current: '', referring_domain_current: '',
  release_channel: 'stable', client_build_number: buildNumber, client_event_source: null,
});

interface SpamModeState { spamMessageCount: number; lastMessageTimestamp: number; }
export interface DiscordUserBotOptions {
  token?: string; username?: string; buildNumber?: number;
  fetchImpl?: (input: string, init?: UndiciRequestInit) => Promise<UndiciResponse>;
  createWebSocket?: (url: string, headers: Record<string, string>) => any;
}

export class DiscordUserBotClient extends EventEmitter implements GenericClient {
  private readonly customOptions: DiscordUserBotOptions;
  private readonly fetchImpl: (input: string, init?: UndiciRequestInit) => Promise<UndiciResponse>;
  private readonly createWebSocketImpl: (url: string, headers: Record<string, string>) => any;

  private token = '';
  private configuredUsername = '';
  private selfUserId = '';
  private selfUsername = '';
  private buildNumber = FALLBACK_CLIENT_BUILD_NUMBER;
  private superProperties = buildDiscordSuperProperties(FALLBACK_CLIENT_BUILD_NUMBER);
  private superPropertiesB64 = Buffer.from(JSON.stringify(this.superProperties)).toString('base64');

  private ws: any;
  private running = false;
  private shuttingDown = false;
  private sessionId?: string;
  private resumeGatewayUrl?: string;
  private lastSequence: number | null = null;
  private lastHeartbeatAcked = true;
  private heartbeatTimer?: ReturnType<typeof setInterval>;
  private heartbeatInitialTimer?: ReturnType<typeof setTimeout>;
  private reconnectTimer?: ReturnType<typeof setTimeout>;
  private reconnectAttempts = 0;

  private readyResolve?: () => void;
  private readyReject?: (err: Error) => void;
  public botReady?: Promise<void>;

  private guilds = new Map<string, any>();
  private spamModeStateMap = new Map<string, SpamModeState>();
  private signalHandlersRegistered = false;

  public constructor(options: DiscordUserBotOptions = {}) {
    super();
    this.customOptions = options;
    this.fetchImpl = options.fetchImpl ?? undiciFetch;
    this.createWebSocketImpl = options.createWebSocket ?? ((url, headers) => new UndiciWebSocket(url, { headers }));
  }

  private settleReady(err?: Error): void {
    const resolve = this.readyResolve;
    const reject = this.readyReject;
    this.readyResolve = undefined;
    this.readyReject = undefined;
    if (err) reject?.(err);
    else resolve?.();
  }

  public async start(): Promise<void> {
    if (this.running) await this.stop();
    const token = (this.customOptions.token ?? config.discord?.token ?? '').trim();
    if (!token) return;

    this.token = token;
    this.configuredUsername = (this.customOptions.username ?? config.discord?.username ?? '').trim();
    this.running = true;
    this.shuttingDown = false;
    this.reconnectAttempts = 0;

    this.buildNumber = this.customOptions.buildNumber ?? (await this.fetchLatestBuildNumber());
    this.superProperties = buildDiscordSuperProperties(this.buildNumber);
    this.superPropertiesB64 = Buffer.from(JSON.stringify(this.superProperties)).toString('base64');

    this.registerShutdownHooks();
    this.botReady = new Promise<void>((resolve, reject) => { this.readyResolve = resolve; this.readyReject = reject; });
    this.connectGateway(false);
    await this.botReady;
  }

  public async stop(): Promise<void> {
    this.running = false;
    this.shuttingDown = true;
    this.clearTimers();
    try { this.ws?.close(1000, 'Normal shutdown'); } catch {}
    this.ws = undefined;
    this.readyResolve = undefined;
    this.readyReject = undefined;
  }

  private applyDiscordPrefix(message: MessageToSend): string {
    if (!this.token) throw new Error('DiscordUserBotClient is not initialized');
    if (message.bridgedMessage?.userDisplayName) {
      prependMessageBridgingPrefix(message, `${message.bridgedMessage.userHandle}: `);
      applyMessageBridgingPrefix(message);
    }
    return `${message.text} ${message.media?.url ?? ''}`.trim();
  }

  public async sendMessage(message: MessageToSend): Promise<GenericMessage> {
    const content = this.applyDiscordPrefix(message);
    const body: Record<string, any> = {
      content: content || (message.platformMessageExtra?.embeds?.length || message.platformMessageExtra?.sticker_ids?.length ? '' : '[空消息]'),
      nonce: generateSnowflakeNonce(),
      tts: false,
      flags: 0,
      ...message.platformMessageExtra,
      ...(message.messageIdReplied ? {
        message_reference: { channel_id: message.chatId, message_id: message.messageIdReplied, fail_if_not_exists: false },
      } : {}),
    };
    return this.transformMessage(await this.discordRequestJson<any>(`channels/${message.chatId}/messages`, { method: 'POST', body: JSON.stringify(body) }));
  }

  public async editMessage(message: MessageToEdit): Promise<void> {
    const content = this.applyDiscordPrefix(message);
    if (!content) return;
    await this.discordRequestJson(`channels/${message.chatId}/messages/${message.messageId}`, {
      method: 'PATCH',
      body: JSON.stringify({ content }),
    });
  }

  public async getChatTitle(chatId: string): Promise<string | undefined> {
    for (const guild of this.guilds.values()) {
      const ch = guild?.channels?.find((c: any) => c?.id === chatId);
      if (ch?.name) return guild.name ? `${guild.name} / #${ch.name}` : `#${ch.name}`;
    }
    if (!this.token) return undefined;
    const ch = await this.discordRequestJson<any>(`channels/${chatId}`, { method: 'GET' });
    if (!ch?.name) return undefined;
    const guildName = ch.guild_id ? this.guilds.get(ch.guild_id)?.name : undefined;
    return guildName ? `${guildName} / #${ch.name}` : `#${ch.name}`;
  }

  public isPossiblyKickedError(error: unknown): boolean {
    const msg = String((error as any)?.message ?? error ?? '');
    return (
      (/\(HTTP 403\)/.test(msg) && /"code"\s*:\s*50001\b/.test(msg)) ||
      (/\(HTTP 404\)/.test(msg) && /"code"\s*:\s*10003\b/.test(msg))
    );
  }

  public async verifyRemovedFromChat(chatId: string): Promise<boolean> {
    if (!this.token) return false;
    try {
      await this.discordRequestJson<any>(`channels/${chatId}`, { method: 'GET' });
      return false;
    } catch (e) {
      return this.isPossiblyKickedError(e);
    }
  }

  public async callOtherBotCommand(text: string, chatId: string): Promise<void> {
    const guildId = Array.from(this.guilds.values()).find((g: any) => g.channels?.some((c: any) => c.id === chatId))?.id;
    if (!guildId) return;
    const commands = await this.discordRequestJson<any>(`guilds/${guildId}/application-command-index`, { method: 'GET' });
    const [commandName, ...args] = text.substring(1).split(/\s+/);
    const command = commands?.application_commands?.find((c: any) => c.name === commandName);
    if (!command) return;

    await this.discordRequestJson('interactions', {
      method: 'POST',
      body: JSON.stringify({
        type: 2, application_id: command.application_id, guild_id: guildId, channel_id: chatId,
        session_id: this.sessionId ?? crypto.randomBytes(16).toString('hex'),
        data: {
          version: command.version, id: command.id, name: command.name, type: command.type ?? 1,
          options: command.options?.length && args.length
            ? command.options.slice(0, args.length).map((opt: any, i: number) => ({ type: opt.type ?? 3, name: opt.name, value: args[i] }))
            : [],
          application_command: command, attachments: [],
        },
        nonce: generateSnowflakeNonce(),
      }),
    });
  }

  private connectGateway(attemptResume: boolean): void {
    if (!this.running) return;
    this.clearTimers();
    const url = attemptResume && this.resumeGatewayUrl
      ? `${this.resumeGatewayUrl.replace(/\/$/, '')}/?encoding=json&v=9`
      : DISCORD_GATEWAY_URL;
    const ws = this.createWebSocketImpl(url, {
      'User-Agent': CHROME_USER_AGENT, Origin: 'https://discord.com', 'Accept-Language': 'zh-CN,zh;q=0.9,en;q=0.8',
    });
    this.ws = ws;
    this.lastHeartbeatAcked = true;

    ws.addEventListener('message', (event: any) => {
      if (this.ws !== ws) return;
      try {
        const raw = typeof event.data === 'string' ? event.data : Buffer.from(event.data).toString('utf8');
        this.handleGatewayPayload(JSON.parse(raw), attemptResume);
      } catch (e) {
        console.warn('[DiscordUserBotClient] Failed to parse gateway message:', e);
      }
    });
    ws.addEventListener('error', (event: any) => {
      if (this.ws === ws && !this.shuttingDown) console.warn('[DiscordUserBotClient] WebSocket error:', event?.message ?? event?.error ?? event);
    });
    ws.addEventListener('close', (event: any) => {
      if (this.ws !== ws) return;
      this.ws = undefined;
      this.clearHeartbeatTimers();
      if (this.shuttingDown || !this.running) return;
      const code: number = event?.code ?? 0;
      const reason: string = event?.reason ?? '';
      if (NON_RECOVERABLE_CLOSE_CODES.has(code)) {
        console.error(`[DiscordUserBotClient] Gateway closed with non-recoverable code ${code} (${reason || 'auth/session error'}). Stopping reconnects to prevent token invalidation loop.`);
        this.running = false;
        this.settleReady(new Error(`Discord Gateway authentication/session failed (code ${code})`));
        return;
      }
      this.scheduleReconnect(Boolean(this.sessionId && code !== 1000), `Gateway closed (${code}${reason ? ': ' + reason : ''})`);
    });
  }

  private handleGatewayPayload(payload: any, attemptResume: boolean): void {
    const { op, t, s, d } = payload;
    if (typeof s === 'number') this.lastSequence = s;
    switch (op) {
      case 10:
        this.startHeartbeating(d?.heartbeat_interval ?? 41250);
        this.sendGatewayPacket(attemptResume && this.sessionId && this.lastSequence !== null
          ? { op: 6, d: { token: this.token, session_id: this.sessionId, seq: this.lastSequence } }
          : {
              op: 2,
              d: {
                token: this.token, capabilities: GATEWAY_CAPABILITIES, properties: this.superProperties,
                presence: { status: 'online', since: 0, activities: [], afk: false },
                compress: false, client_state: { guild_versions: {} },
              },
            });
        break;
      case 1: this.sendGatewayPacket({ op: 1, d: this.lastSequence }); break;
      case 11: this.lastHeartbeatAcked = true; break;
      case 7: this.reconnectWithClose(true, 'Server requested RECONNECT'); break;
      case 9: {
        const resumable = d === true;
        if (!resumable) { this.sessionId = undefined; this.resumeGatewayUrl = undefined; this.lastSequence = null; }
        this.closeActiveSocketQuietly();
        this.scheduleReconnect(resumable, `INVALID_SESSION (resumable=${resumable})`, resumable ? 1500 : 2500 + Math.floor(Math.random() * 2500));
        break;
      }
      case 0: this.handleDispatch(t, d); break;
    }
  }

  private handleDispatch(eventName: string, data: any): void {
    switch (eventName) {
      case 'READY':
        this.selfUserId = data?.user?.id ?? '';
        this.selfUsername = data?.user?.username ?? this.configuredUsername;
        this.sessionId = data?.session_id;
        this.resumeGatewayUrl = data?.resume_gateway_url;
        this.reconnectAttempts = 0;
        this.guilds.clear();
        for (const guild of data?.guilds ?? []) if (guild?.id) this.guilds.set(guild.id, guild);
        console.log(`[DiscordUserBotClient] Connected as ${this.selfUsername} (build ${this.buildNumber}, ${this.guilds.size} guilds)`);
        this.settleReady();
        break;
      case 'RESUMED':
        this.reconnectAttempts = 0;
        console.log('[DiscordUserBotClient] Session resumed successfully');
        this.settleReady();
        break;
      case 'GUILD_CREATE':
      case 'GUILD_UPDATE':
        if (data?.id) this.guilds.set(data.id, data);
        break;
      case 'GUILD_DELETE':
        if (data?.id) this.guilds.delete(data.id);
        break;
      case 'MESSAGE_CREATE': {
        if (!data || this.isSelfAuthor(data.author)) return;
        const msg = this.transformMessage(data);
        const now = Date.now();
        const spam = this.spamModeStateMap.get(msg.chatId) ?? { spamMessageCount: 0, lastMessageTimestamp: 0 };
        if (now - spam.lastMessageTimestamp < SPAM_MODE_INTERVAL) {
          spam.spamMessageCount += 1;
          spam.lastMessageTimestamp = now;
          this.spamModeStateMap.set(msg.chatId, spam);
          if (spam.spamMessageCount >= SPAM_MODE_COUNT) {
            if (spam.spamMessageCount === SPAM_MODE_COUNT) {
              this.emit('bot-message', { clientName: 'discord', chatId: msg.chatId, text: '收到消息过于频繁，已进入防水模式，接下来连续收到的消息将不被处理和转发' });
            }
            return;
          }
        } else {
          this.spamModeStateMap.set(msg.chatId, { spamMessageCount: 0, lastMessageTimestamp: now });
        }
        this.emit('message', msg);
        break;
      }
      case 'MESSAGE_UPDATE':
        if (!data?.author || this.isSelfAuthor(data.author)) return;
        this.emit(data.interaction ? 'message' : 'edit-message', this.transformMessage(data));
        break;
    }
  }

  private isSelfAuthor(author: any): boolean {
    return Boolean(author && ((this.selfUserId && author.id === this.selfUserId) || (this.configuredUsername && author.username === this.configuredUsername)));
  }

  private startHeartbeating(intervalMs: number): void {
    this.clearHeartbeatTimers();
    this.lastHeartbeatAcked = true;
    const sendHeartbeat = () => {
      if (!this.ws || this.ws.readyState !== 1) return;
      if (!this.lastHeartbeatAcked) { this.reconnectWithClose(true, 'Heartbeat ACK timeout (zombie connection)'); return; }
      this.lastHeartbeatAcked = false;
      this.sendGatewayPacket({ op: 1, d: this.lastSequence });
    };
    this.heartbeatInitialTimer = setTimeout(() => {
      sendHeartbeat();
      this.heartbeatTimer = setInterval(sendHeartbeat, intervalMs);
    }, Math.floor(intervalMs * (0.2 + Math.random() * 0.6)));
  }

  private reconnectWithClose(attemptResume: boolean, reason: string): void {
    this.closeActiveSocketQuietly();
    this.scheduleReconnect(attemptResume, reason, 1500);
  }

  private closeActiveSocketQuietly(): void {
    this.clearHeartbeatTimers();
    const ws = this.ws;
    this.ws = undefined;
    try { ws?.close(4000, 'Reconnecting'); } catch {}
  }

  private scheduleReconnect(attemptResume: boolean, reason: string, explicitDelayMs?: number): void {
    if (!this.running || this.shuttingDown) return;
    clearTimeout(this.reconnectTimer);
    this.reconnectAttempts += 1;
    const delayMs = explicitDelayMs ?? Math.min(2000 * Math.pow(2, Math.min(this.reconnectAttempts - 1, 5)), 60000);
    const logReconnect = this.reconnectAttempts === 1 && attemptResume ? console.log : console.warn;
    logReconnect(`[DiscordUserBotClient] ${reason}; reconnecting in ${delayMs}ms (resume=${attemptResume})`);
    this.reconnectTimer = setTimeout(() => { this.reconnectTimer = undefined; this.connectGateway(attemptResume); }, delayMs);
  }

  private sendGatewayPacket(packet: unknown): void {
    if (this.ws?.readyState === 1) this.ws.send(JSON.stringify(packet));
  }

  private clearHeartbeatTimers(): void {
    clearTimeout(this.heartbeatInitialTimer);
    clearInterval(this.heartbeatTimer);
    this.heartbeatInitialTimer = undefined;
    this.heartbeatTimer = undefined;
  }

  private clearTimers(): void {
    this.clearHeartbeatTimers();
    clearTimeout(this.reconnectTimer);
    this.reconnectTimer = undefined;
  }

  private registerShutdownHooks(): void {
    if (this.signalHandlersRegistered) return;
    this.signalHandlersRegistered = true;
    const handleSignal = () => {
      if (!this.ws || !this.running) return;
      this.shuttingDown = true;
      this.running = false;
      this.clearTimers();
      try { this.ws.close(1000, 'Process shutdown'); } catch {}
    };
    process.once('SIGINT', handleSignal);
    process.once('SIGTERM', handleSignal);
  }

  private async fetchLatestBuildNumber(): Promise<number> {
    try {
      const loginRes = await this.fetchImpl('https://discord.com/login', {
        method: 'GET',
        headers: { 'user-agent': CHROME_USER_AGENT, accept: 'text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8', 'accept-language': 'zh-CN,zh;q=0.9,en;q=0.8' },
      });
      if (!loginRes.ok) return FALLBACK_CLIENT_BUILD_NUMBER;
      const allAssets = Array.from(new Set((await loginRes.text()).match(/\/assets\/[a-zA-Z0-9._-]+\.js/g) ?? []));
      const assetPaths = [...allAssets.filter((p) => p.startsWith('/assets/web.')), ...allAssets.filter((p) => !p.startsWith('/assets/web.'))];
      for (const assetPath of assetPaths.slice(0, 6)) {
        const jsRes = await this.fetchImpl(`https://discord.com${assetPath}`, {
          method: 'GET',
          headers: { 'user-agent': CHROME_USER_AGENT, referer: 'https://discord.com/login' },
        });
        if (!jsRes.ok) continue;
        const match = /(?:buildNumber|build_number)["']?\s*[:=,]\s*["'](\d{5,7})["']/.exec(await jsRes.text());
        const parsed = match?.[1] ? Number(match[1]) : NaN;
        if (Number.isFinite(parsed) && parsed > 200000) return parsed;
      }
    } catch (e: any) {
      console.warn('[DiscordUserBotClient] Could not fetch latest build number, using fallback:', e?.message ?? e);
    }
    return FALLBACK_CLIENT_BUILD_NUMBER;
  }

  private buildRestHeaders(extraHeaders?: Record<string, string>): Record<string, string> {
    return {
      authorization: this.token,
      'user-agent': CHROME_USER_AGENT,
      'content-type': 'application/json',
      accept: '*/*',
      'accept-language': 'zh-CN,zh;q=0.9,en;q=0.8',
      'sec-ch-ua': CHROME_SEC_CH_UA,
      'sec-ch-ua-mobile': '?0',
      'sec-ch-ua-platform': '"Windows"',
      'sec-fetch-dest': 'empty',
      'sec-fetch-mode': 'cors',
      'sec-fetch-site': 'same-origin',
      'x-super-properties': this.superPropertiesB64,
      'x-discord-locale': 'zh-CN',
      'x-discord-timezone': 'Asia/Shanghai',
      'x-debug-options': 'bugReporterEnabled',
      origin: 'https://discord.com',
      referer: 'https://discord.com/channels/@me',
      ...extraHeaders,
    };
  }

  private async discordRequestJson<T>(endpoint: string, init: UndiciRequestInit = {}): Promise<T> {
    const extraHeaders = (init.headers as Record<string, string> | undefined) ?? {};
    const res = await this.fetchImpl(`${DISCORD_API_BASE}/${endpoint}`, {
      ...init,
      headers: this.buildRestHeaders(extraHeaders),
    });

    if (!res.ok) {
      const bodyText = await res.text().catch(() => '');
      throw new Error(`Discord REST ${init.method ?? 'GET'} ${endpoint} failed (HTTP ${res.status}): ${bodyText.slice(0, 300)}`);
    }

    if (res.status === 204) {
      return undefined as T;
    }
    return (await res.json()) as T;
  }

  private transformMessage(message: any): GenericMessage {
    const attachments: any[] = message.attachments ?? [];
    const name = message.author?.global_name ?? message.author?.username;
    return {
      clientName: 'discord',
      text: convertDiscordMessage(message.content ?? '') + (attachments.length > 1 ? ' ' + attachments.map((a) => a.url).join(' ') : ''),
      userId: message.author?.id,
      userHandle: name,
      userDisplayName: name,
      chatId: message.channel_id,
      messageId: message.id,
      media: extractDiscordMedia(attachments),
      messageIdReplied: message.referenced_message?.id,
      messageReplied: message.referenced_message && this.transformMessage(message.referenced_message),
      userIdReplied: message.referenced_message?.author?.id,
      platformMessage: message,
      unixDate: Math.floor(new Date(message.timestamp).getTime() / 1000),
      isServiceMessage: !!message.author?.bot,
    };
  }
}

export default new DiscordUserBotClient();

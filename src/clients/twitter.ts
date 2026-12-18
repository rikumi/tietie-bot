import crypto from 'crypto';
import { EventEmitter } from 'events';
import mime from 'mime-types';
import { fetch as undiciFetch, FormData as UndiciFormData, ProxyAgent, type RequestInit as UndiciRequestInit, type Response as UndiciResponse } from 'undici';

import config from '../config';
import { GenericClient, GenericMedia, GenericMessage, GenericMessageEntity, GenericMessageReaction, MessageToEdit, MessageToSend } from './base';
import { applyMessageBridgingPrefix, prependMessageBridgingPrefix } from '.';

const TWITTER_WEB_BEARER_TOKEN =
  'AAAAAAAAAAAAAAAAAAAAANRILgAAAAAAnNwIzUejRCOuH5E6I8xnZz4puTs%3D1Zv7ttfk8LF81IUq16cHjhLTvJu4FA33AGWWjCpTnA';
const TWITTER_API_BASE = 'https://x.com/i/api/1.1';
const TWITTER_UPLOAD_URL = 'https://upload.x.com/i/media/upload.json';
const TWITTER_USER_AGENT =
  'Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36';

const DEFAULT_POLL_INTERVAL_MS = 4000;
const MAX_BACKOFF_MS = 60000;
const MAX_DM_TEXT_LENGTH = 10000;
const MEDIA_UPLOAD_CHUNK_SIZE = 2 * 1024 * 1024;
const MEDIA_PROXY_TTL_MS = 1000 * 60 * 60 * 6;
const MAX_MEDIA_PROXY_ENTRIES = 1000;
const MAX_PROCESSED_MESSAGE_IDS = 5000;
const MAX_RECENT_MESSAGES = 2000;
const REACTION_CACHE_TTL_MS = 1000 * 60 * 60;

const MAX_MEDIA_SIZE_BYTES = {
  dm_image: 5 * 1024 * 1024,
  dm_gif: 15 * 1024 * 1024,
  dm_video: 15 * 1024 * 1024,
} as const;

const LEGACY_REACTION_KEY_TO_EMOJI: Record<string, string> = {
  funny: '😂',
  surprised: '😲',
  sad: '😢',
  like: '❤️',
  excited: '🔥',
  agree: '👍',
  disagree: '👎',
};

const DM_COMMON_QUERY_PARAMS: Record<string, string> = {
  nsfw_filtering_enabled: 'false',
  filter_low_quality: 'false',
  include_quality: 'all',
  include_profile_interstitial_type: '1',
  include_blocking: '1',
  include_blocked_by: '1',
  include_followed_by: '1',
  include_want_retweets: '1',
  include_mute_edge: '1',
  include_can_dm: '1',
  include_can_media_tag: '1',
  include_ext_is_blue_verified: '1',
  include_ext_verified_type: '1',
  include_ext_profile_image_shape: '1',
  skip_status: '1',
  dm_secret_conversations_enabled: 'false',
  krs_registration_enabled: 'true',
  cards_platform: 'Web-12',
  include_cards: '1',
  include_ext_alt_text: 'true',
  include_ext_limited_action_results: 'true',
  include_quote_count: 'true',
  include_reply_count: '1',
  tweet_mode: 'extended',
  include_ext_views: 'true',
  include_groups: 'true',
  include_inbox_timelines: 'true',
  include_ext_media_color: 'true',
  supports_reactions: 'true',
  supports_edit: 'true',
  include_ext_edit_control: 'true',
  ext: 'mediaColor,altText,mediaStats,highlightedLabel,voiceInfo,editControl',
};

export interface TwitterClientConfig {
  username?: string;
  authToken?: string;
  ct0?: string;
  pollIntervalMs?: number;
  groupOnly?: boolean;
  conversationIds?: string[];
  proxy?: string;
}

export interface TwitterUser {
  id_str?: string;
  id?: number | string;
  name?: string;
  screen_name?: string;
  profile_image_url_https?: string;
}

export interface TwitterConversation {
  conversation_id: string;
  type?: 'GROUP_DM' | 'ONE_TO_ONE' | string;
  name?: string;
  sort_event_id?: string;
  participants?: Array<{ user_id: string }>;
}

export interface TwitterUrlEntity {
  url: string;
  expanded_url?: string;
  display_url?: string;
  indices?: [number, number];
}

export interface TwitterMediaVariant {
  bitrate?: number;
  content_type?: string;
  url: string;
}

export interface TwitterMediaObject {
  id_str?: string;
  type?: 'photo' | 'video' | 'animated_gif' | string;
  url?: string;
  media_url_https?: string;
  original_info?: {
    width?: number;
    height?: number;
  };
  sizes?: {
    large?: { w?: number; h?: number };
    medium?: { w?: number; h?: number };
    small?: { w?: number; h?: number };
    thumb?: { w?: number; h?: number };
  };
  video_info?: {
    variants?: TwitterMediaVariant[];
  };
}

export interface TwitterMessageAttachment {
  photo?: TwitterMediaObject;
  video?: TwitterMediaObject;
  animated_gif?: TwitterMediaObject;
  tweet?: {
    id?: string;
    url?: string;
    expanded_url?: string;
    status?: {
      id_str?: string;
      user?: TwitterUser;
    };
  };
  card?: {
    url?: string;
  };
}

export interface TwitterReplyData {
  id: string;
  time?: string;
  sender_id?: string;
  text?: string;
  entities?: {
    urls?: TwitterUrlEntity[];
  };
  attachment?: TwitterMessageAttachment;
}

export interface TwitterMessageReactionItem {
  id?: string;
  time?: string;
  sender_id: string;
  reaction_key?: string;
  emoji_reaction?: string;
}

export interface TwitterMessageData {
  id: string;
  time?: string;
  sender_id: string;
  recipient_id?: string;
  text?: string;
  entities?: {
    urls?: TwitterUrlEntity[];
  };
  attachment?: TwitterMessageAttachment;
  reply_data?: TwitterReplyData;
  message_reactions?: TwitterMessageReactionItem[];
}

export interface TwitterDMMessageEntry {
  id: string;
  time?: string;
  conversation_id: string;
  request_id?: string;
  message_data: TwitterMessageData;
}

export interface TwitterDMReactionEntry {
  id?: string;
  time?: string;
  conversation_id: string;
  message_id: string;
  sender_id: string;
  reaction_key?: string;
  emoji_reaction?: string;
}

export interface TwitterDMEntry {
  message?: TwitterDMMessageEntry;
  reaction_create?: TwitterDMReactionEntry;
  reaction_delete?: TwitterDMReactionEntry;
}

export interface TwitterInboxState {
  cursor?: string;
  last_seen_event_id?: string;
  entries?: TwitterDMEntry[];
  users?: Record<string, TwitterUser>;
  conversations?: Record<string, TwitterConversation>;
}

interface MediaProxyRecord {
  url: string;
  mimeType: string;
  expiresAt: number;
}

export type FetchFunction = (input: string, init?: UndiciRequestInit) => Promise<UndiciResponse>;

export interface TwitterClientOptions {
  config?: TwitterClientConfig;
  fetchImpl?: FetchFunction;
  serverHost?: string;
}

export const decodeHtmlEntities = (text: string): string => {
  return text
    .replace(/&amp;/g, '&')
    .replace(/&lt;/g, '<')
    .replace(/&gt;/g, '>')
    .replace(/&quot;/g, '"')
    .replace(/&#39;/g, "'")
    .replace(/&#x27;/gi, "'")
    .replace(/&#x2F;/gi, '/');
};

export const resolveReactionEmoji = (reactionKey?: string, emojiReaction?: string): string | undefined => {
  if (emojiReaction && emojiReaction.trim()) {
    return emojiReaction.trim();
  }
  if (!reactionKey) return undefined;
  const trimmed = reactionKey.trim();
  if (!trimmed || trimmed === 'emoji') return undefined;
  return LEGACY_REACTION_KEY_TO_EMOJI[trimmed] ?? trimmed;
};

export const expandMessageText = (
  rawText: string,
  urls: TwitterUrlEntity[] = [],
  attachmentMediaUrl?: string,
): { text: string; entities: GenericMessageEntity[] } => {
  let text = decodeHtmlEntities(rawText);
  const entities: GenericMessageEntity[] = [];

  if (attachmentMediaUrl) {
    text = text.split(attachmentMediaUrl).join('');
  }

  for (const urlEntity of urls) {
    if (!urlEntity.url) continue;
    if (attachmentMediaUrl && urlEntity.url === attachmentMediaUrl) continue;
    const replacement = urlEntity.expanded_url || urlEntity.url;
    text = text.split(urlEntity.url).join(replacement);
  }

  text = text.trim();

  // Build link entities for expanded URLs still present in the text
  const seenOffsets = new Set<number>();
  for (const urlEntity of urls) {
    if (attachmentMediaUrl && urlEntity.url === attachmentMediaUrl) continue;
    const target = urlEntity.expanded_url || urlEntity.url;
    if (!target || target === attachmentMediaUrl) continue;
    let searchFrom = 0;
    while (searchFrom < text.length) {
      const idx = text.indexOf(target, searchFrom);
      if (idx === -1) break;
      if (!seenOffsets.has(idx)) {
        seenOffsets.add(idx);
        entities.push({
          type: 'link',
          offset: idx,
          length: target.length,
          url: target,
        });
      }
      searchFrom = idx + target.length;
    }
  }

  entities.sort((a, b) => a.offset - b.offset);
  return { text, entities };
};

const getMediaCategoryForMime = (mimeType: string): keyof typeof MAX_MEDIA_SIZE_BYTES | undefined => {
  const normalized = mimeType.split(';')[0].trim().toLowerCase();
  if (normalized === 'image/gif') return 'dm_gif';
  if (normalized === 'image/jpeg' || normalized === 'image/jpg' || normalized === 'image/png' || normalized === 'image/webp') {
    return 'dm_image';
  }
  if (normalized === 'video/mp4' || normalized === 'video/quicktime') {
    return 'dm_video';
  }
  return undefined;
};

const normalizeUploadMimeType = (mimeType: string): string => {
  const normalized = mimeType.split(';')[0].trim().toLowerCase();
  return normalized === 'image/jpg' ? 'image/jpeg' : normalized;
};

export class TwitterGroupClient extends EventEmitter implements GenericClient {
  private readonly customConfig?: TwitterClientConfig;
  private readonly fetchImpl: FetchFunction;
  private readonly serverHostOverride?: string;

  private dispatcher: ProxyAgent | undefined;
  private authToken = '';
  private ct0 = '';
  private selfUserId = '';
  private selfScreenName = '';
  private selfDisplayName = '';

  private cursor: string | undefined;
  private initialized = false;
  private reactionWriteUnsupported = false;
  private running = false;
  private pollTimer: ReturnType<typeof setTimeout> | undefined;
  private abortController: AbortController | undefined;
  private consecutiveErrors = 0;

  private usersCache = new Map<string, TwitterUser>();
  private conversationsCache = new Map<string, TwitterConversation>();
  private conversationSortEventIds = new Map<string, string>();
  private processedMessageIds = new Set<string>();
  private recentMessages = new Map<string, GenericMessage>();
  private knownMessageReactions = new Map<string, Map<string, GenericMessageReaction>>();
  private mediaProxyMap = new Map<string, MediaProxyRecord>();
  private messageReactionStackMap = new Map<string, string[]>();

  public constructor(options: TwitterClientOptions = {}) {
    super();
    this.customConfig = options.config;
    this.fetchImpl = options.fetchImpl ?? undiciFetch;
    this.serverHostOverride = options.serverHost;
  }

  private getConfig(): TwitterClientConfig {
    return this.customConfig ?? config.twitter ?? {};
  }

  private getServerRoot(): string {
    const host = this.serverHostOverride ?? config.server?.host ?? 'localhost';
    return /^https?:/.test(host) ? host : 'https://' + host;
  }

  public async start(): Promise<void> {
    if (this.running) {
      await this.stop();
    }

    const twitterConfig = this.getConfig();
    if (!twitterConfig.authToken || !twitterConfig.ct0) {
      return;
    }

    this.authToken = twitterConfig.authToken.trim();
    this.ct0 = twitterConfig.ct0.trim();
    this.selfScreenName = twitterConfig.username?.replace(/^@/, '') ?? '';
    this.dispatcher = twitterConfig.proxy ? new ProxyAgent(twitterConfig.proxy) : undefined;
    this.abortController = new AbortController();
    this.running = true;
    this.consecutiveErrors = 0;

    await this.initializeSession();
    this.scheduleNextPoll(twitterConfig.pollIntervalMs ?? DEFAULT_POLL_INTERVAL_MS);

    const groupCount = Array.from(this.conversationsCache.values()).filter(c => this.isGroupConversation(c.conversation_id)).length;
    console.log(
      `[TwitterGroupClient] Started as @${this.selfScreenName || this.selfUserId} (${groupCount} group conversations discovered)`,
    );
  }

  public async stop(): Promise<void> {
    this.running = false;
    if (this.pollTimer) {
      clearTimeout(this.pollTimer);
      this.pollTimer = undefined;
    }
    this.abortController?.abort();
    this.abortController = undefined;
    if (this.dispatcher) {
      await this.dispatcher.close().catch(() => {});
      this.dispatcher = undefined;
    }
  }

  public async sendMessage(message: MessageToSend): Promise<GenericMessage> {
    if (!this.authToken || !this.ct0) {
      throw new Error('TwitterGroupClient is not initialized');
    }

    if (message.bridgedMessage?.userDisplayName) {
      prependMessageBridgingPrefix(message, `${message.bridgedMessage.userDisplayName}: `);
      applyMessageBridgingPrefix(message);
    }

    let text = message.text ?? '';
    let mediaId: string | undefined;

    if (message.media?.url) {
      try {
        mediaId = await this.uploadMediaFromUrl(message.media);
      } catch (e) {
        console.warn('[TwitterGroupClient] Media upload failed, falling back to URL:', e);
      }
      if (!mediaId) {
        text = `${text} ${message.media.url}`.trim();
      }
    }

    if (!text && !mediaId) {
      throw new Error('Cannot send empty Twitter DM without text or media');
    }

    if (text.length > MAX_DM_TEXT_LENGTH) {
      text = text.slice(0, MAX_DM_TEXT_LENGTH - 3) + '...';
    }

    const requestId = crypto.randomUUID();
    const payload: Record<string, any> = {
      conversation_id: message.chatId,
      text,
      request_id: requestId,
      dm_users: false,
      include_groups: true,
      include_inbox_timelines: true,
      supports_reactions: true,
      cards_platform: 'Web-12',
      include_cards: 1,
      ext: DM_COMMON_QUERY_PARAMS.ext,
      ...(message.platformMessageExtra ?? {}),
    };

    if (mediaId) {
      payload.media_id = mediaId;
    }
    if (message.messageIdReplied) {
      payload.reply_to_dm_id = message.messageIdReplied;
    }

    const data = await this.twitterRequestJson<{ entries?: TwitterDMEntry[]; users?: Record<string, TwitterUser> }>(
      `${TWITTER_API_BASE}/dm/new2.json`,
      {
        method: 'POST',
        headers: {
          'content-type': 'application/json',
        },
        body: JSON.stringify(payload),
      },
    );

    if (data.users) {
      this.mergeUsers(data.users);
    }

    const sentEntry = data.entries?.find(entry => entry.message?.request_id === requestId)?.message
      ?? data.entries?.find(entry => entry.message)?.message;

    const sentMessageId = sentEntry?.id ?? sentEntry?.message_data?.id ?? requestId;
    this.markMessageProcessed(sentMessageId);

    const genericMessage: GenericMessage = {
      ...message,
      clientName: 'twitter',
      text,
      chatId: message.chatId,
      messageId: sentMessageId,
      userId: this.selfUserId,
      userHandle: this.selfScreenName || this.selfUserId,
      userDisplayName: this.selfDisplayName || this.selfScreenName || config.generalName,
      userLink: this.selfScreenName ? `https://x.com/${this.selfScreenName}` : undefined,
      unixDate: sentEntry?.time ? Math.floor(Number(sentEntry.time) / 1000) : Math.floor(Date.now() / 1000),
      platformMessage: sentEntry ?? data,
    };

    this.recordRecentMessage(genericMessage);
    return genericMessage;
  }

  public async editMessage(_message: MessageToEdit): Promise<void> {
    // Standard Twitter/X Web DM API does not reliably support editing messages across accounts.
  }

  public async applyReaction(reaction: GenericMessageReaction): Promise<void> {
    if (!this.authToken || !this.ct0) return;

    if (reaction.isRetracted) {
      await this.retractReaction(reaction);
      return;
    }

    const { chatId, messageId, reaction: emoji } = reaction;
    const key = `${chatId}|${messageId}`;
    const existing = this.messageReactionStackMap.get(key) ?? [];
    this.messageReactionStackMap.set(key, [...existing, emoji]);
    const timer = setTimeout(() => this.messageReactionStackMap.delete(key), REACTION_CACHE_TTL_MS);
    timer.unref?.();

    await this.postReactionMutation('new', chatId, messageId, emoji);
  }

  public async retractReaction(reaction: GenericMessageReaction): Promise<void> {
    if (!this.authToken || !this.ct0) return;

    const { chatId, messageId, reaction: emoji } = reaction;
    const key = `${chatId}|${messageId}`;
    const existing = this.messageReactionStackMap.get(key) ?? [];
    const remaining = existing.filter(e => e !== emoji);
    const previousEmoji = remaining.slice(-1)[0];

    if (previousEmoji) {
      this.messageReactionStackMap.set(key, remaining);
      await this.postReactionMutation('new', chatId, messageId, previousEmoji);
      return;
    }

    this.messageReactionStackMap.delete(key);
    await this.postReactionMutation('delete', chatId, messageId, emoji);
  }

  public registerMediaProxy(url: string, mimeType: string): string {
    this.cleanupExpiredMediaProxies();
    const token = crypto.randomBytes(16).toString('hex');
    this.mediaProxyMap.set(token, {
      url,
      mimeType,
      expiresAt: Date.now() + MEDIA_PROXY_TTL_MS,
    });
    if (this.mediaProxyMap.size > MAX_MEDIA_PROXY_ENTRIES) {
      const oldestKey = this.mediaProxyMap.keys().next().value;
      if (oldestKey) this.mediaProxyMap.delete(oldestKey);
    }

    const ext = mime.extension(mimeType);
    return `${this.getServerRoot()}/xmedia/${token}${ext ? '.' + ext : ''}`;
  }

  public async fetchProxiedMedia(token: string): Promise<{
    status: number;
    contentType: string;
    contentLength?: string;
    buffer: Buffer;
  } | null> {
    const record = this.mediaProxyMap.get(token);
    if (!record || record.expiresAt < Date.now()) {
      this.mediaProxyMap.delete(token);
      return null;
    }

    const res = await this.twitterFetch(record.url, { method: 'GET' });
    const arrayBuffer = await res.arrayBuffer();
    return {
      status: res.status,
      contentType: res.headers.get('content-type') || record.mimeType || 'application/octet-stream',
      contentLength: res.headers.get('content-length') ?? String(arrayBuffer.byteLength),
      buffer: Buffer.from(arrayBuffer),
    };
  }

  public async pollOnce(): Promise<void> {
    if (!this.initialized) {
      await this.initializeSession();
      return;
    }

    const state = await this.fetchInboxState(false);
    const updatedConversations = this.collectConversationsNeedingBackfill(state);
    this.hydrateInboxState(state, true);

    for (const conversationId of updatedConversations) {
      if (!this.running) break;
      try {
        const timeline = await this.fetchConversationTimeline(conversationId);
        if (timeline) {
          this.hydrateInboxState(timeline, true);
        }
      } catch (e: any) {
        if (e?.name === 'AbortError') return;
        console.warn(`[TwitterGroupClient] Failed to backfill conversation ${conversationId}:`, e?.message ?? e);
      }
    }
  }

  private async initializeSession(): Promise<void> {
    const state = await this.fetchInboxState(true);
    this.hydrateInboxState(state, false);
    this.initialized = true;

    if (!this.selfUserId) {
      this.inferSelfUserId(state);
    }

    for (const conv of this.conversationsCache.values()) {
      if (this.isGroupConversation(conv.conversation_id)) {
        console.log(`[TwitterGroupClient] Group conversation: ${conv.conversation_id} (${conv.name || 'Unnamed Group'})`);
      }
    }
  }

  private async fetchInboxState(includeDmUsers: boolean): Promise<TwitterInboxState> {
    const params = new URLSearchParams({
      ...DM_COMMON_QUERY_PARAMS,
      dm_users: includeDmUsers ? 'true' : 'false',
    });

    const data = await this.twitterRequestJson<{ inbox_initial_state?: TwitterInboxState }>(
      `${TWITTER_API_BASE}/dm/inbox_initial_state.json?${params.toString()}`,
      {
        method: 'GET',
        signal: this.abortController?.signal,
      },
    );

    if (!data.inbox_initial_state) {
      throw new Error('Twitter inbox_initial_state response did not contain inbox_initial_state');
    }

    return data.inbox_initial_state;
  }

  private async fetchConversationTimeline(conversationId: string): Promise<TwitterInboxState | undefined> {
    const params = new URLSearchParams({
      ...DM_COMMON_QUERY_PARAMS,
      dm_users: 'false',
    });

    const data = await this.twitterRequestJson<{ conversation_timeline?: TwitterInboxState }>(
      `${TWITTER_API_BASE}/dm/conversation/${encodeURIComponent(conversationId)}.json?${params.toString()}`,
      {
        method: 'GET',
        signal: this.abortController?.signal,
      },
    );

    return data.conversation_timeline;
  }

  private collectConversationsNeedingBackfill(state: TwitterInboxState): string[] {
    if (!state.conversations) return [];
    const entryIdsInSnapshot = new Set<string>();
    for (const entry of state.entries ?? []) {
      const id = entry.message?.id || entry.message?.message_data?.id;
      if (id) entryIdsInSnapshot.add(id);
    }

    const toBackfill: string[] = [];
    for (const [id, conv] of Object.entries(state.conversations)) {
      const conversationId = conv.conversation_id || id;
      const sortEventId = conv.sort_event_id;
      if (!sortEventId) continue;

      const prevSortEventId = this.conversationSortEventIds.get(conversationId);
      if (
        prevSortEventId !== sortEventId &&
        this.shouldHandleConversation(conversationId, conv) &&
        !this.processedMessageIds.has(sortEventId) &&
        !entryIdsInSnapshot.has(sortEventId)
      ) {
        toBackfill.push(conversationId);
      }
    }
    return toBackfill;
  }

  private inferSelfUserId(state: TwitterInboxState): void {
    const configuredUsername = this.selfScreenName.toLowerCase();
    if (configuredUsername && state.users) {
      for (const user of Object.values(state.users)) {
        if (user.screen_name?.toLowerCase() === configuredUsername && user.id_str) {
          this.selfUserId = user.id_str;
          this.selfScreenName = user.screen_name;
          this.selfDisplayName = user.name ?? user.screen_name;
          return;
        }
      }
    }

    // Fallback: user present in every conversation is the authenticated account
    const conversations = Object.values(state.conversations ?? {}).filter(c => (c.participants?.length ?? 0) > 0);
    if (conversations.length === 0) return;

    const candidateIds = new Set(conversations[0].participants!.map(p => p.user_id));
    for (const conv of conversations.slice(1)) {
      const participantIds = new Set(conv.participants!.map(p => p.user_id));
      for (const id of candidateIds) {
        if (!participantIds.has(id)) {
          candidateIds.delete(id);
        }
      }
    }

    if (candidateIds.size === 1) {
      const [id] = candidateIds;
      this.selfUserId = id;
      const user = this.usersCache.get(id);
      if (user) {
        this.selfScreenName = user.screen_name ?? this.selfScreenName;
        this.selfDisplayName = user.name ?? this.selfScreenName;
      }
    }
  }

  private hydrateInboxState(state: TwitterInboxState, emitEvents: boolean): void {
    if (state.cursor) {
      this.cursor = state.cursor;
    }
    if (state.users) {
      this.mergeUsers(state.users);
    }
    if (state.conversations) {
      for (const [id, conv] of Object.entries(state.conversations)) {
        const conversationId = conv.conversation_id || id;
        this.conversationsCache.set(conversationId, {
          ...this.conversationsCache.get(conversationId),
          ...conv,
          conversation_id: conversationId,
        });
        if (conv.sort_event_id) {
          this.conversationSortEventIds.set(conversationId, conv.sort_event_id);
        }
      }
    }

    const entries = [...(state.entries ?? [])].sort((a, b) => {
      const timeA = Number(a.message?.time ?? a.reaction_create?.time ?? a.reaction_delete?.time ?? 0);
      const timeB = Number(b.message?.time ?? b.reaction_create?.time ?? b.reaction_delete?.time ?? 0);
      return timeA - timeB;
    });

    for (const entry of entries) {
      if (entry.message) {
        this.handleIncomingMessageEntry(entry.message, emitEvents);
      } else if (entry.reaction_create && emitEvents) {
        this.handleIncomingReactionEntry(entry.reaction_create, false);
      } else if (entry.reaction_delete && emitEvents) {
        this.handleIncomingReactionEntry(entry.reaction_delete, true);
      }
    }
  }

  private handleIncomingMessageEntry(entry: TwitterDMMessageEntry, emitEvent: boolean): void {
    const messageId = entry.id || entry.message_data?.id;
    if (!messageId) {
      return;
    }

    if (entry.message_data?.message_reactions !== undefined) {
      this.syncMessageReactionsSnapshot(entry.conversation_id, messageId, entry.message_data.message_reactions, emitEvent);
    }

    if (this.processedMessageIds.has(messageId)) {
      return;
    }
    this.markMessageProcessed(messageId);

    const genericMessage = this.transformMessageEntry(entry);
    this.recordRecentMessage(genericMessage);

    if (!emitEvent) return;
    if (!this.shouldHandleConversation(entry.conversation_id)) return;
    if (entry.message_data.sender_id === this.selfUserId) return;
    if (!genericMessage.text && !genericMessage.media) return;

    this.emit('message', genericMessage);
  }

  private syncMessageReactionsSnapshot(
    conversationId: string,
    messageId: string,
    reactions: TwitterMessageReactionItem[],
    emitEvents: boolean,
  ): void {
    if (!this.shouldHandleConversation(conversationId)) return;

    const nextMap = new Map<string, GenericMessageReaction>();
    for (const item of reactions) {
      if (item.sender_id === this.selfUserId) continue;
      const emoji = resolveReactionEmoji(item.reaction_key, item.emoji_reaction);
      if (!emoji) continue;
      const user = this.usersCache.get(item.sender_id);
      const key = `${item.sender_id}|${emoji}`;
      nextMap.set(key, {
        clientName: 'twitter',
        chatId: conversationId,
        messageId,
        reaction: emoji,
        isRetracted: false,
        userId: item.sender_id,
        userDisplayName: user?.name || user?.screen_name || item.sender_id,
      });
    }

    const prevMap = this.knownMessageReactions.get(messageId);
    this.knownMessageReactions.set(messageId, nextMap);
    if (this.knownMessageReactions.size > MAX_RECENT_MESSAGES) {
      const oldestKey = this.knownMessageReactions.keys().next().value;
      if (oldestKey) this.knownMessageReactions.delete(oldestKey);
    }

    if (!emitEvents) return;

    for (const [key, reaction] of nextMap.entries()) {
      if (!prevMap?.has(key)) {
        this.emit('reaction', reaction);
      }
    }
    if (prevMap) {
      for (const [key, prevReaction] of prevMap.entries()) {
        if (!nextMap.has(key)) {
          this.emit('reaction', { ...prevReaction, isRetracted: true });
        }
      }
    }
  }

  private handleIncomingReactionEntry(entry: TwitterDMReactionEntry, isRetracted: boolean): void {
    if (!this.shouldHandleConversation(entry.conversation_id)) return;
    if (entry.sender_id === this.selfUserId) return;

    const emoji = resolveReactionEmoji(entry.reaction_key, entry.emoji_reaction);
    if (!emoji) return;

    const user = this.usersCache.get(entry.sender_id);
    const reaction: GenericMessageReaction = {
      clientName: 'twitter',
      chatId: entry.conversation_id,
      messageId: entry.message_id,
      reaction: emoji,
      isRetracted,
      userId: entry.sender_id,
      userDisplayName: user?.name || user?.screen_name || entry.sender_id,
    };

    this.emit('reaction', reaction);
  }

  private transformMessageEntry(entry: TwitterDMMessageEntry): GenericMessage {
    const data = entry.message_data;
    const sender = this.usersCache.get(data.sender_id);
    const media = this.extractMedia(data.attachment);
    const attachmentShortUrl =
      data.attachment?.photo?.url ??
      data.attachment?.video?.url ??
      data.attachment?.animated_gif?.url;

    const { text: baseText, entities } = expandMessageText(
      data.text ?? '',
      data.entities?.urls ?? [],
      media ? attachmentShortUrl : undefined,
    );

    let text = baseText;
    const tweetUrl = this.extractAttachedTweetUrl(data.attachment);
    if (tweetUrl && !text.includes(tweetUrl)) {
      text = text ? `${text}\n${tweetUrl}` : tweetUrl;
    }

    const messageReplied = data.reply_data
      ? this.resolveRepliedMessage(entry.conversation_id, data.reply_data)
      : undefined;

    const replyAuthor = data.reply_data?.sender_id ? this.usersCache.get(data.reply_data.sender_id) : undefined;
    const timestampMs = Number(data.time ?? entry.time ?? Date.now());

    return {
      clientName: 'twitter',
      text,
      userId: data.sender_id,
      userHandle: sender?.screen_name ?? data.sender_id,
      userDisplayName: sender?.name || sender?.screen_name || data.sender_id,
      userLink: sender?.screen_name ? `https://x.com/${sender.screen_name}` : undefined,
      userAvatarUrl: sender?.profile_image_url_https?.replace(/_normal(\.\w+)$/, '_400x400$1'),
      chatId: entry.conversation_id,
      messageId: entry.id || data.id,
      unixDate: Number.isFinite(timestampMs) ? Math.floor(timestampMs / 1000) : Math.floor(Date.now() / 1000),
      media,
      entities: entities.length > 0 ? entities : undefined,
      messageIdReplied: data.reply_data?.id,
      userIdReplied: data.reply_data?.sender_id,
      userNameReplied: replyAuthor?.name || replyAuthor?.screen_name || data.reply_data?.sender_id,
      userLinkReplied: replyAuthor?.screen_name ? `https://x.com/${replyAuthor.screen_name}` : undefined,
      messageReplied,
      platformMessage: entry,
    };
  }

  private resolveRepliedMessage(conversationId: string, replyData: TwitterReplyData): GenericMessage {
    const cached = this.recentMessages.get(replyData.id);
    if (cached) return cached;

    const sender = replyData.sender_id ? this.usersCache.get(replyData.sender_id) : undefined;
    const media = this.extractMedia(replyData.attachment);
    const { text } = expandMessageText(replyData.text ?? '', replyData.entities?.urls ?? []);

    return {
      clientName: 'twitter',
      text,
      userId: replyData.sender_id ?? '',
      userHandle: sender?.screen_name ?? replyData.sender_id,
      userDisplayName: sender?.name || sender?.screen_name || replyData.sender_id,
      userLink: sender?.screen_name ? `https://x.com/${sender.screen_name}` : undefined,
      chatId: conversationId,
      messageId: replyData.id,
      unixDate: replyData.time ? Math.floor(Number(replyData.time) / 1000) : undefined,
      media,
    };
  }

  private extractMedia(attachment?: TwitterMessageAttachment): GenericMedia | undefined {
    if (!attachment) return undefined;

    if (attachment.photo?.media_url_https) {
      const photo = attachment.photo;
      const sourceUrl = photo.media_url_https!;
      const mimeType = (mime.lookup(sourceUrl.split('?')[0]) || 'image/jpeg') as string;
      const width = photo.original_info?.width ?? photo.sizes?.large?.w;
      const height = photo.original_info?.height ?? photo.sizes?.large?.h;
      return {
        type: 'photo',
        url: this.registerMediaProxy(sourceUrl, mimeType),
        mimeType,
        size: 0,
        width,
        height,
      };
    }

    const videoObj = attachment.video ?? attachment.animated_gif;
    if (videoObj) {
      const mp4Variants = (videoObj.video_info?.variants ?? [])
        .filter(v => v.url && (!v.content_type || v.content_type.startsWith('video/')))
        .sort((a, b) => (b.bitrate ?? 0) - (a.bitrate ?? 0));
      const bestVariant = mp4Variants[0];
      if (!bestVariant) return undefined;

      const mimeType = bestVariant.content_type || 'video/mp4';
      const width = videoObj.original_info?.width ?? videoObj.sizes?.large?.w;
      const height = videoObj.original_info?.height ?? videoObj.sizes?.large?.h;
      const thumbnailUrl = videoObj.media_url_https
        ? this.registerMediaProxy(videoObj.media_url_https, (mime.lookup(videoObj.media_url_https.split('?')[0]) || 'image/jpeg') as string)
        : undefined;

      return {
        type: 'video',
        url: this.registerMediaProxy(bestVariant.url, mimeType),
        mimeType,
        size: 0,
        width,
        height,
        thumbnail: thumbnailUrl
          ? {
              url: thumbnailUrl,
              width,
              height,
              mimeType: 'image/jpeg',
            }
          : undefined,
      };
    }

    return undefined;
  }

  private extractAttachedTweetUrl(attachment?: TwitterMessageAttachment): string | undefined {
    const tweet = attachment?.tweet;
    if (!tweet) return undefined;
    if (tweet.expanded_url) return tweet.expanded_url;
    const tweetId = tweet.status?.id_str ?? tweet.id;
    const screenName = tweet.status?.user?.screen_name;
    if (tweetId && screenName) {
      return `https://x.com/${screenName}/status/${tweetId}`;
    }
    return tweet.url;
  }

  private async uploadMediaFromUrl(media: GenericMedia): Promise<string | undefined> {
    const response = await this.fetchImpl(media.url, {
      method: 'GET',
      dispatcher: this.dispatcher,
    });
    if (!response.ok) {
      throw new Error(`Failed to download media ${media.url}: HTTP ${response.status}`);
    }

    const rawBuffer = Buffer.from(await response.arrayBuffer());
    const detectedMime =
      media.mimeType ||
      response.headers.get('content-type')?.split(';')[0]?.trim() ||
      (mime.lookup(media.url.split('?')[0]) || 'application/octet-stream');

    const mediaCategory = getMediaCategoryForMime(detectedMime);
    if (!mediaCategory) {
      return undefined;
    }

    if (rawBuffer.length === 0 || rawBuffer.length > MAX_MEDIA_SIZE_BYTES[mediaCategory]) {
      return undefined;
    }

    const uploadMime = normalizeUploadMimeType(detectedMime);

    // Step 1: INIT
    const initParams = new URLSearchParams({
      command: 'INIT',
      total_bytes: String(rawBuffer.length),
      media_type: uploadMime,
      media_category: mediaCategory,
      shared: 'true',
    });
    const initRes = await this.twitterRequestJson<{ media_id_string?: string; media_id?: number }>(
      `${TWITTER_UPLOAD_URL}?${initParams.toString()}`,
      { method: 'POST' },
    );
    const mediaId = initRes.media_id_string ?? (initRes.media_id ? String(initRes.media_id) : undefined);
    if (!mediaId) {
      throw new Error('Twitter media INIT did not return media_id');
    }

    // Step 2: APPEND chunks
    let segmentIndex = 0;
    for (let offset = 0; offset < rawBuffer.length; offset += MEDIA_UPLOAD_CHUNK_SIZE) {
      const chunk = rawBuffer.subarray(offset, Math.min(offset + MEDIA_UPLOAD_CHUNK_SIZE, rawBuffer.length));
      const formData = new UndiciFormData();
      formData.append('media', new Blob([chunk], { type: uploadMime }), `chunk_${segmentIndex}`);

      const appendParams = new URLSearchParams({
        command: 'APPEND',
        media_id: mediaId,
        segment_index: String(segmentIndex),
      });
      const appendRes = await this.twitterFetch(`${TWITTER_UPLOAD_URL}?${appendParams.toString()}`, {
        method: 'POST',
        body: formData as any,
      });
      if (!appendRes.ok) {
        const bodyText = await appendRes.text().catch(() => '');
        throw new Error(`Twitter media APPEND failed (HTTP ${appendRes.status}): ${bodyText}`);
      }
      segmentIndex += 1;
    }

    // Step 3: FINALIZE
    const finalizeParams = new URLSearchParams({
      command: 'FINALIZE',
      media_id: mediaId,
    });
    const finalizeRes = await this.twitterRequestJson<{
      media_id_string?: string;
      processing_info?: {
        state: 'pending' | 'in_progress' | 'succeeded' | 'failed';
        check_after_secs?: number;
        error?: { message?: string };
      };
    }>(`${TWITTER_UPLOAD_URL}?${finalizeParams.toString()}`, { method: 'POST' });

    // Step 4: STATUS polling for video / GIF processing
    let processingInfo = finalizeRes.processing_info;
    let statusChecks = 0;
    while (processingInfo && (processingInfo.state === 'pending' || processingInfo.state === 'in_progress')) {
      statusChecks += 1;
      if (statusChecks > 30) {
        throw new Error('Twitter media processing timed out');
      }
      const waitMs = Math.max(1, processingInfo.check_after_secs ?? 2) * 1000;
      await new Promise(resolve => setTimeout(resolve, waitMs));

      const statusParams = new URLSearchParams({
        command: 'STATUS',
        media_id: mediaId,
      });
      const statusRes = await this.twitterRequestJson<{
        processing_info?: {
          state: 'pending' | 'in_progress' | 'succeeded' | 'failed';
          check_after_secs?: number;
          error?: { message?: string };
        };
      }>(`${TWITTER_UPLOAD_URL}?${statusParams.toString()}`, { method: 'GET' });
      processingInfo = statusRes.processing_info;
    }

    if (processingInfo?.state === 'failed') {
      throw new Error(`Twitter media processing failed: ${processingInfo.error?.message || 'unknown error'}`);
    }

    return finalizeRes.media_id_string ?? mediaId;
  }

  private async postReactionMutation(
    action: 'new' | 'delete',
    conversationId: string,
    dmId: string,
    emoji: string,
  ): Promise<void> {
    if (this.reactionWriteUnsupported) return;

    const body = new URLSearchParams({
      conversation_id: conversationId,
      id: dmId,
      dm_id: dmId,
      reaction_key: 'emoji',
      emoji_reaction: emoji,
    });

    const res = await this.twitterFetch(`${TWITTER_API_BASE}/dm/reaction/${action}.json`, {
      method: 'POST',
      headers: {
        'content-type': 'application/x-www-form-urlencoded',
      },
      body: body.toString(),
    });

    if (!res.ok) {
      const errorText = await res.text().catch(() => '');
      if (res.status === 401 || res.status === 404) {
        this.reactionWriteUnsupported = true;
        console.warn(`[TwitterGroupClient] Reaction write endpoint unavailable (HTTP ${res.status}), disabling outgoing reactions: ${errorText}`);
        return;
      }
      throw new Error(`Twitter DM reaction ${action} failed (HTTP ${res.status}): ${errorText}`);
    }
  }

  private shouldHandleConversation(conversationId: string, convOverride?: TwitterConversation): boolean {
    const twitterConfig = this.getConfig();
    if (twitterConfig.conversationIds && twitterConfig.conversationIds.length > 0) {
      return twitterConfig.conversationIds.includes(conversationId);
    }
    const groupOnly = twitterConfig.groupOnly !== false;
    if (!groupOnly) return true;
    return this.isGroupConversation(conversationId, convOverride);
  }

  private isGroupConversation(conversationId: string, convOverride?: TwitterConversation): boolean {
    const conv = convOverride ?? this.conversationsCache.get(conversationId);
    if (conv?.type) {
      return conv.type === 'GROUP_DM';
    }
    // 1-on-1 DM conversation IDs are formatted as "<smallerUserId>-<largerUserId>"
    return !conversationId.includes('-');
  }

  private scheduleNextPoll(delayMs: number): void {
    if (!this.running) return;
    this.pollTimer = setTimeout(async () => {
      if (!this.running) return;
      const baseInterval = this.getConfig().pollIntervalMs ?? DEFAULT_POLL_INTERVAL_MS;
      let nextDelay = baseInterval;

      try {
        await this.pollOnce();
        this.consecutiveErrors = 0;
      } catch (e: any) {
        if (!this.running || e?.name === 'AbortError') return;
        this.consecutiveErrors += 1;
        if (typeof e?.retryAfterMs === 'number' && e.retryAfterMs > 0) {
          nextDelay = Math.min(e.retryAfterMs, MAX_BACKOFF_MS);
        } else {
          nextDelay = Math.min(baseInterval * Math.pow(2, Math.min(this.consecutiveErrors, 5)), MAX_BACKOFF_MS);
        }
        console.warn(`[TwitterGroupClient] Poll error (retry in ${nextDelay}ms):`, e?.message ?? e);
      }

      this.scheduleNextPoll(nextDelay);
    }, delayMs);
  }

  private buildHeaders(extraHeaders?: Record<string, string>): Record<string, string> {
    return {
      authorization: `Bearer ${TWITTER_WEB_BEARER_TOKEN}`,
      cookie: `auth_token=${this.authToken}; ct0=${this.ct0}`,
      'x-csrf-token': this.ct0,
      'x-twitter-auth-type': 'OAuth2Session',
      'x-twitter-active-user': 'yes',
      'x-twitter-client-language': 'en',
      'user-agent': TWITTER_USER_AGENT,
      origin: 'https://x.com',
      referer: 'https://x.com/messages',
      ...(extraHeaders ?? {}),
    };
  }

  private async twitterFetch(url: string, init: UndiciRequestInit = {}): Promise<UndiciResponse> {
    const extraHeaders = (init.headers as Record<string, string> | undefined) ?? {};
    const res = await this.fetchImpl(url, {
      ...init,
      headers: this.buildHeaders(extraHeaders),
      dispatcher: this.dispatcher,
    });

    this.syncCsrfTokenFromResponse(res);
    return res;
  }

  private async twitterRequestJson<T>(url: string, init: UndiciRequestInit = {}): Promise<T> {
    const res = await this.twitterFetch(url, init);
    if (res.status === 429) {
      const resetHeader = res.headers.get('x-rate-limit-reset');
      const retryAfterMs = resetHeader
        ? Math.max(1000, Number(resetHeader) * 1000 - Date.now() + 1000)
        : 15000;
      const err: any = new Error(`Twitter API rate limited (429) on ${url}`);
      err.status = 429;
      err.retryAfterMs = retryAfterMs;
      throw err;
    }

    if (!res.ok) {
      const bodyText = await res.text().catch(() => '');
      const err: any = new Error(`Twitter API request failed (HTTP ${res.status}) on ${url}: ${bodyText.slice(0, 300)}`);
      err.status = res.status;
      throw err;
    }

    return (await res.json()) as T;
  }

  private syncCsrfTokenFromResponse(res: UndiciResponse): void {
    const setCookies: string[] =
      typeof (res.headers as any).getSetCookie === 'function'
        ? (res.headers as any).getSetCookie()
        : res.headers.get('set-cookie')
          ? [res.headers.get('set-cookie')!]
          : [];

    for (const cookieStr of setCookies) {
      const match = /(?:^|;\s*)ct0=([^;]+)/.exec(cookieStr);
      if (match && match[1] && match[1] !== this.ct0) {
        this.ct0 = match[1];
      }
    }
  }

  private mergeUsers(users: Record<string, TwitterUser>): void {
    for (const [id, user] of Object.entries(users)) {
      const userId = user.id_str ?? id;
      this.usersCache.set(userId, { ...this.usersCache.get(userId), ...user, id_str: userId });
    }
  }

  private markMessageProcessed(messageId: string): void {
    this.processedMessageIds.add(messageId);
    if (this.processedMessageIds.size > MAX_PROCESSED_MESSAGE_IDS) {
      const oldest = this.processedMessageIds.values().next().value;
      if (oldest) this.processedMessageIds.delete(oldest);
    }
  }

  private recordRecentMessage(message: GenericMessage): void {
    this.recentMessages.set(message.messageId, message);
    if (this.recentMessages.size > MAX_RECENT_MESSAGES) {
      const oldest = this.recentMessages.keys().next().value;
      if (oldest) this.recentMessages.delete(oldest);
    }
  }

  private cleanupExpiredMediaProxies(): void {
    const now = Date.now();
    for (const [token, record] of this.mediaProxyMap.entries()) {
      if (record.expiresAt < now) {
        this.mediaProxyMap.delete(token);
      }
    }
  }
}

const TWITTER_CLIENT_SINGLETON_KEY = Symbol.for('tietie-bot.twitterClient');
const defaultTwitterClient: TwitterGroupClient =
  ((globalThis as Record<symbol, TwitterGroupClient | undefined>)[TWITTER_CLIENT_SINGLETON_KEY] ??=
    new TwitterGroupClient());

export default defaultTwitterClient;

import crypto from 'node:crypto';
import { EventEmitter } from 'events';
import { fetch as undiciFetch, ProxyAgent, type RequestInit as UndiciRequestInit, type Response as UndiciResponse } from 'undici';

import config from '../config';
import { GenericClient, GenericMessage, MessageToEdit, MessageToSend } from './base';
import { applyMessageBridgingPrefix, prependMessageBridgingPrefix } from '.';
import {
  buildFrankingData,
  decodePlaintextMessageContents,
  decodeThriftStruct,
  decryptWithSecretBox,
  deriveMessageKey,
  encodeMessageCreateEvent,
  encodePlaintextMessageContents,
  encryptWithSecretBox,
  importP256PrivateKey,
  signAndEncodeMessageEventSignature,
  thriftStr,
  type ThriftStructMap,
  unwrapConversationKey,
} from './twitter-xchat-crypto';

const TWITTER_WEB_BEARER_TOKEN =
  'AAAAAAAAAAAAAAAAAAAAANRILgAAAAAAnNwIzUejRCOuH5E6I8xnZz4puTs%3D1Zv7ttfk8LF81IUq16cHjhLTvJu4FA33AGWWjCpTnA';
const XCHAT_GRAPHQL_BASE = 'https://api.x.com/graphql';
const QUERY_ID_GET_INITIAL_PAGE = 'YAfk8zGqRyZoqxfpotxgLA';
const QUERY_ID_SEND_MESSAGE_CREATE = 'TWRPP7gnKwV_R8-tE-Dd3Q';
const DEFAULT_MESSAGE_PULL_VERSION = 1788882958;
const TWITTER_USER_AGENT =
  'Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/159.0.0.0 Safari/537.36';

const DEFAULT_POLL_INTERVAL_MS = 5500;
const MAX_BACKOFF_MS = 60000;
const MAX_RATE_LIMIT_WAIT_MS = 16 * 60 * 1000;
const MAX_PROCESSED_EVENTS = 5000;

export interface TwitterClientConfig {
  username?: string;
  authToken?: string;
  ct0?: string;
  identityPrivateKey?: string;
  signingPrivateKey?: string;
  publicKeyVersion?: string;
  conversationKeys?: Record<string, { key: string; version: string }>;
  pollIntervalMs?: number;
  groupOnly?: boolean;
  conversationIds?: string[];
  proxy?: string;
}

export interface XChatUserInfo {
  userId: string;
  screenName?: string;
  name?: string;
  avatarUrl?: string;
}

interface ConversationKeyEntry {
  version: string;
  key: Buffer;
}

interface XChatConversationState {
  conversationId: string;
  isGroup: boolean;
  name?: string;
  conversationToken?: string;
  participantIds: string[];
  latestKeyVersion?: string;
  keys: Map<string, Buffer>;
}

interface DecodedXChatEvent {
  sequenceId: string;
  messageId: string;
  senderId: string;
  conversationId: string;
  conversationToken?: string;
  timestampMs: number;
  messageCreate?: {
    encryptedContents: Buffer;
    conversationKeyVersion: string;
  };
  keyChange?: {
    keyVersion: string;
    participantKeys: Array<{
      userId: string;
      encryptedKeyB64: string;
      publicKeyVersion?: string;
    }>;
  };
  signaturePublicKeyVersion?: string;
}

export type FetchFunction = (input: string, init?: UndiciRequestInit) => Promise<UndiciResponse>;

export interface TwitterClientOptions {
  config?: TwitterClientConfig;
  fetchImpl?: FetchFunction;
}

export const decodeXChatEncodedEvent = (encodedBase64: string): DecodedXChatEvent | null => {
  try {
    const { fields } = decodeThriftStruct(Buffer.from(encodedBase64, 'base64'));
    const sequenceId = thriftStr(fields[1]) ?? '';
    const messageId = thriftStr(fields[2]) ?? sequenceId;
    const senderId = thriftStr(fields[3]) ?? '';
    const conversationId = thriftStr(fields[4]) ?? '';
    const conversationToken = thriftStr(fields[5]);
    const timestampStr = thriftStr(fields[6]);
    const timestampMs = timestampStr ? Number(timestampStr) : Date.now();
    const payload = fields[7] as ThriftStructMap | undefined;
    const signature = fields[9] as ThriftStructMap | undefined;

    const result: DecodedXChatEvent = {
      sequenceId,
      messageId,
      senderId,
      conversationId,
      conversationToken,
      timestampMs: Number.isFinite(timestampMs) ? timestampMs : Date.now(),
      signaturePublicKeyVersion: signature ? thriftStr(signature[2]) : undefined,
    };

    // payload field 1 = MessageCreateEvent
    const createStruct = payload?.[1] as ThriftStructMap | undefined;
    if (createStruct && Buffer.isBuffer(createStruct[100])) {
      result.messageCreate = {
        encryptedContents: createStruct[100],
        conversationKeyVersion: thriftStr(createStruct[101]) ?? '',
      };
    }

    // payload field 3 = ConversationKeyChangeEvent
    const keyChangeStruct = payload?.[3] as ThriftStructMap | undefined;
    if (keyChangeStruct) {
      const keyVersion = thriftStr(keyChangeStruct[1]) ?? '';
      const rawList = (keyChangeStruct[2] as ThriftStructMap[] | undefined) ?? [];
      const participantKeys = rawList
        .map((item) => ({
          userId: thriftStr(item[1]) ?? '',
          encryptedKeyB64: thriftStr(item[2]) ?? '',
          publicKeyVersion: thriftStr(item[3]),
        }))
        .filter((item) => item.userId && item.encryptedKeyB64);

      if (keyVersion) {
        result.keyChange = { keyVersion, participantKeys };
      }
    }

    return result;
  } catch {
    return null;
  }
};

const parseRawKeyBuffer = (input: string): Buffer => {
  const trimmed = input.trim();
  if (/^[0-9a-fA-F]{64}$/.test(trimmed)) return Buffer.from(trimmed, 'hex');
  return Buffer.from(trimmed.replace(/-/g, '+').replace(/_/g, '/'), 'base64');
};

export class TwitterGroupClient extends EventEmitter implements GenericClient {
  private readonly customConfig?: TwitterClientConfig;
  private readonly fetchImpl: FetchFunction;

  private dispatcher: ProxyAgent | undefined;
  private authToken = '';
  private ct0 = '';
  private selfUserId = '';
  private selfScreenName = '';
  private selfDisplayName = '';
  private publicKeyVersion = '';
  private identityPrivateKey: crypto.webcrypto.CryptoKey | undefined;
  private signingPrivateKey: crypto.webcrypto.CryptoKey | undefined;

  private maxSequenceId: string | undefined;
  private messagePullVersion = DEFAULT_MESSAGE_PULL_VERSION;
  private running = false;
  private pollTimer: ReturnType<typeof setTimeout> | undefined;
  private abortController: AbortController | undefined;
  private consecutiveErrors = 0;
  private rateLimitRemaining: number | undefined;
  private rateLimitResetMs: number | undefined;

  private usersCache = new Map<string, XChatUserInfo>();
  private conversations = new Map<string, XChatConversationState>();
  private processedEventIds = new Set<string>();
  private warnedMissingKeyConversations = new Set<string>();

  public constructor(options: TwitterClientOptions = {}) {
    super();
    this.customConfig = options.config;
    this.fetchImpl = options.fetchImpl ?? undiciFetch;
  }

  private getConfig(): TwitterClientConfig {
    return this.customConfig ?? config.twitter ?? {};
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
    this.publicKeyVersion = twitterConfig.publicKeyVersion?.trim() ?? '';
    this.dispatcher = twitterConfig.proxy ? new ProxyAgent(twitterConfig.proxy) : undefined;
    this.abortController = new AbortController();
    this.running = true;
    this.consecutiveErrors = 0;

    if (twitterConfig.identityPrivateKey) {
      this.identityPrivateKey = await importP256PrivateKey(twitterConfig.identityPrivateKey, 'ECDH');
    }
    if (twitterConfig.signingPrivateKey) {
      this.signingPrivateKey = await importP256PrivateKey(twitterConfig.signingPrivateKey, 'ECDSA');
    }

    // Load any static conversation keys provided in config
    if (twitterConfig.conversationKeys) {
      for (const [convId, entry] of Object.entries(twitterConfig.conversationKeys)) {
        if (!entry?.key || !entry?.version) continue;
        const state = this.getOrCreateConversation(convId, convId.startsWith('g'));
        state.keys.set(entry.version, parseRawKeyBuffer(entry.key));
        state.latestKeyVersion = entry.version;
      }
    }

    await this.initializeSession();
    this.scheduleNextPoll(twitterConfig.pollIntervalMs ?? DEFAULT_POLL_INTERVAL_MS);

    const groups = Array.from(this.conversations.values()).filter((c) => c.isGroup);
    const unlockedCount = groups.filter((g) => Boolean(g.latestKeyVersion)).length;
    console.log(
      `[TwitterGroupClient] Started XChat client (${groups.length} group(s) discovered, ${unlockedCount} unlocked)`,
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

    const text = `${message.text ?? ''} ${message.media?.url ?? ''}`.trim();
    if (!text) {
      throw new Error('Cannot send empty Twitter XChat message');
    }

    const conv = this.conversations.get(message.chatId);
    const keyEntry = this.getLatestConversationKey(message.chatId);
    if (!keyEntry) {
      throw new Error(`No decrypted conversation key (cKey) available for XChat conversation ${message.chatId}`);
    }
    if (!this.signingPrivateKey || !this.publicKeyVersion) {
      throw new Error('TwitterGroupClient requires signingPrivateKey and publicKeyVersion to send XChat messages');
    }
    if (!this.selfUserId) {
      throw new Error('TwitterGroupClient selfUserId is not resolved');
    }

    const messageId = crypto.randomUUID();
    const plaintextBuf = encodePlaintextMessageContents(text);
    const msgKey = deriveMessageKey(keyEntry.key, this.selfUserId, messageId);
    const encryptedContents = encryptWithSecretBox(plaintextBuf, msgKey);
    const { frankingTag, encryptedNonce } = buildFrankingData(plaintextBuf, keyEntry.key, messageId, message.chatId);

    const encodedCreateEvent = encodeMessageCreateEvent({
      encryptedContents,
      conversationKeyVersion: keyEntry.version,
      frankingTag,
      encryptedNonce,
    });

    const encodedSignature = await signAndEncodeMessageEventSignature({
      messageId,
      senderUserId: this.selfUserId,
      conversationId: message.chatId,
      conversationKeyVersion: keyEntry.version,
      encryptedContents,
      publicKeyVersion: this.publicKeyVersion,
      signingPrivateKey: this.signingPrivateKey,
    });

    const variables = {
      conversation_id: message.chatId,
      message_id: messageId,
      conversation_token: conv?.conversationToken,
      encoded_message_create_event: encodedCreateEvent,
      encoded_message_event_signature: encodedSignature,
      ...(message.platformMessageExtra ?? {}),
    };

    const resData = await this.xchatRequestJson<{
      data?: {
        xchat_send_create_message_event?: {
          encoded_message_event?: string;
        };
      };
      errors?: Array<{ message?: string }>;
    }>(`${XCHAT_GRAPHQL_BASE}/${QUERY_ID_SEND_MESSAGE_CREATE}/SendMessageCreateMutation`, {
      method: 'POST',
      headers: { 'content-type': 'application/json' },
      body: JSON.stringify({ variables: JSON.stringify(variables) }),
    });

    if (resData.errors?.length) {
      throw new Error(`XChat SendMessageCreateMutation error: ${resData.errors.map((e) => e.message).join('; ')}`);
    }

    const encodedReturned = resData.data?.xchat_send_create_message_event?.encoded_message_event;
    const decodedReturned = encodedReturned ? decodeXChatEncodedEvent(encodedReturned) : null;
    const returnedId = decodedReturned?.messageId || messageId;
    if (decodedReturned?.sequenceId) this.markEventProcessed(decodedReturned.sequenceId);
    this.markEventProcessed(returnedId);

    return {
      ...message,
      clientName: 'twitter',
      text,
      chatId: message.chatId,
      messageId: returnedId,
      userId: this.selfUserId,
      userHandle: this.selfScreenName || this.selfUserId,
      userDisplayName: this.selfDisplayName || this.selfScreenName || config.generalName,
      userLink: this.selfScreenName ? `https://x.com/${this.selfScreenName}` : undefined,
      unixDate: Math.floor((decodedReturned?.timestampMs ?? Date.now()) / 1000),
      platformMessage: decodedReturned ?? resData,
    };
  }

  public async editMessage(_message: MessageToEdit): Promise<void> {
    // Plain-text v1 does not edit XChat messages.
  }

  /** Retained for compatibility with src/server/routes/twitter-file.ts */
  public async fetchProxiedMedia(_token: string): Promise<{
    status: number;
    contentType: string;
    contentLength?: string;
    buffer: Buffer;
  } | null> {
    return null;
  }

  public async pollOnce(): Promise<void> {
    const page = await this.fetchInitialXChatPage(this.maxSequenceId);
    await this.processInboxPage(page, true);
  }

  private async initializeSession(): Promise<void> {
    const page = await this.fetchInitialXChatPage(undefined);
    await this.processInboxPage(page, false);
  }

  private async fetchInitialXChatPage(maxLocalSequenceId?: string): Promise<any> {
    const variables: Record<string, any> = {
      query_settings: {
        conversation_event_limit: 50,
        inbox_conversation_event_limit: 10,
        inbox_conversation_limit: 20,
        user_event_limit: 100,
      },
      message_pull_version: this.messagePullVersion,
      include_all_group_member_user_objects: true,
      include_participants_results_for_inbox_preview: true,
    };
    if (maxLocalSequenceId) {
      variables.max_local_sequence_id = maxLocalSequenceId;
    }
    const features = { android_profile_dark_images_fetch_enabled: false };
    const url = `${XCHAT_GRAPHQL_BASE}/${QUERY_ID_GET_INITIAL_PAGE}/GetInitialXChatPageQuery?variables=${encodeURIComponent(
      JSON.stringify(variables),
    )}&features=${encodeURIComponent(JSON.stringify(features))}`;

    const data = await this.xchatRequestJson<{ data?: { get_initial_chat_page?: any }; errors?: any[] }>(
      url,
      {
        method: 'GET',
        signal: this.abortController?.signal,
      },
      true,
    );

    if (data.errors?.length && !data.data?.get_initial_chat_page) {
      throw new Error(`GetInitialXChatPageQuery failed: ${JSON.stringify(data.errors)}`);
    }
    const page = data.data?.get_initial_chat_page;
    if (!page) {
      throw new Error('GetInitialXChatPageQuery returned empty get_initial_chat_page');
    }
    return page;
  }

  private async processInboxPage(page: any, emitEvents: boolean): Promise<void> {
    if (page.max_user_sequence_id) {
      this.advanceMaxSequenceId(String(page.max_user_sequence_id));
    }
    if (typeof page.message_pull_version === 'number') {
      this.messagePullVersion = page.message_pull_version;
    }

    // Incremental response: XChatGetMessageEventsPageResponse -> page.encoded_message_events
    if (Array.isArray(page.encoded_message_events) && page.encoded_message_events.length > 0) {
      console.log(`[TwitterGroupClient] Delta poll received ${page.encoded_message_events.length} event(s)`);
      const decodedEvents = (page.encoded_message_events as unknown[])
        .filter((ev): ev is string => typeof ev === 'string')
        .map(decodeXChatEncodedEvent)
        .filter((ev): ev is DecodedXChatEvent => ev !== null)
        .sort((a, b) => {
          if (a.sequenceId && b.sequenceId && a.sequenceId !== b.sequenceId) {
            return BigInt(a.sequenceId) < BigInt(b.sequenceId) ? -1 : 1;
          }
          return a.timestampMs - b.timestampMs;
        });

      for (const ev of decodedEvents) {
        if (ev.sequenceId) this.advanceMaxSequenceId(ev.sequenceId);
        if (!ev.conversationId) continue;
        const conv = this.getOrCreateConversation(ev.conversationId, ev.conversationId.startsWith('g'));
        if (ev.conversationToken) conv.conversationToken = ev.conversationToken;
        if (!this.publicKeyVersion && ev.senderId === this.selfUserId && ev.signaturePublicKeyVersion) {
          this.publicKeyVersion = ev.signaturePublicKeyVersion;
        }
        if (ev.keyChange) {
          await this.handleKeyChangeEvent(conv, ev);
        }
        if (ev.messageCreate) {
          await this.handleMessageCreateEvent(conv, ev, emitEvents);
        }
      }
    }

    const items: any[] = page.items ?? [];
    if (items.length === 0) return;

    // First pass: cache users, conversation metadata, and infer selfUserId
    for (const item of items) {
      const detail = item.conversation_detail;
      const convId: string | undefined = detail?.conversation_id;
      if (!convId) continue;

      const isGroup = detail.__typename === 'XChatGroupConversationDetail' || convId.startsWith('g');
      const conv = this.getOrCreateConversation(convId, isGroup);

      const inviteName = detail.group_metadata?.group_invite_details?.group_name;
      if (inviteName) conv.name = inviteName;

      this.cacheUsersFromResults(detail.participants_results);
      this.cacheUsersFromResults(detail.group_members_results);
      if (detail.group_created_by_user_results) {
        this.cacheUsersFromResults([detail.group_created_by_user_results]);
      }

      const memberIds: string[] = [
        ...(detail.group_members_results ?? []).map((u: any) => String(u.rest_id)).filter(Boolean),
        ...(detail.participants_results ?? []).map((u: any) => String(u.rest_id)).filter(Boolean),
      ];
      if (memberIds.length > 0) {
        conv.participantIds = Array.from(new Set(memberIds));
      }
    }

    if (!this.selfUserId) {
      this.inferSelfUserId();
    }

    // Second pass: unwrap conversation keys and process message events
    for (const item of items) {
      const detail = item.conversation_detail;
      const convId: string | undefined = detail?.conversation_id;
      if (!convId) continue;
      const conv = this.getOrCreateConversation(convId, detail.__typename === 'XChatGroupConversationDetail' || convId.startsWith('g'));

      // Process key change events first so cKeys are ready before decrypting messages
      const keyEvents: string[] = item.latest_conversation_key_change_events ?? [];
      for (const rawEv of keyEvents) {
        if (typeof rawEv !== 'string') continue;
        const decoded = decodeXChatEncodedEvent(rawEv);
        if (!decoded) continue;
        if (decoded.sequenceId) this.advanceMaxSequenceId(decoded.sequenceId);
        if (decoded.conversationToken) conv.conversationToken = decoded.conversationToken;
        if (decoded.keyChange) {
          await this.handleKeyChangeEvent(conv, decoded);
        }
      }

      // Process message events in chronological order
      const rawMessages: string[] = item.latest_message_events ?? [];
      const decodedMessages = rawMessages
        .filter((ev): ev is string => typeof ev === 'string')
        .map(decodeXChatEncodedEvent)
        .filter((ev): ev is DecodedXChatEvent => ev !== null)
        .sort((a, b) => a.timestampMs - b.timestampMs);

      for (const ev of decodedMessages) {
        if (ev.sequenceId) this.advanceMaxSequenceId(ev.sequenceId);
        if (ev.conversationToken) conv.conversationToken = ev.conversationToken;
        if (!this.publicKeyVersion && ev.senderId === this.selfUserId && ev.signaturePublicKeyVersion) {
          this.publicKeyVersion = ev.signaturePublicKeyVersion;
        }
        if (ev.keyChange) {
          await this.handleKeyChangeEvent(conv, ev);
        }
        if (ev.messageCreate) {
          await this.handleMessageCreateEvent(conv, ev, emitEvents);
        }
      }
    }
  }

  private advanceMaxSequenceId(seqId: string): void {
    if (!/^\d+$/.test(seqId)) return;
    if (!this.maxSequenceId || BigInt(seqId) > BigInt(this.maxSequenceId)) {
      this.maxSequenceId = seqId;
    }
  }

  private async handleKeyChangeEvent(conv: XChatConversationState, ev: DecodedXChatEvent): Promise<void> {
    const kc = ev.keyChange;
    if (!kc) return;

    const myEntry = kc.participantKeys.find((p) => p.userId === this.selfUserId);
    if (myEntry?.publicKeyVersion && !this.publicKeyVersion) {
      this.publicKeyVersion = myEntry.publicKeyVersion;
    }

    if (conv.keys.has(kc.keyVersion)) {
      conv.latestKeyVersion = kc.keyVersion;
      return;
    }

    if (!myEntry || !this.identityPrivateKey) return;

    try {
      const encryptedBytes = Buffer.from(myEntry.encryptedKeyB64, 'base64');
      const unwrapped = await unwrapConversationKey(encryptedBytes, this.identityPrivateKey);
      if (unwrapped && unwrapped.length === 32) {
        conv.keys.set(kc.keyVersion, unwrapped);
        conv.latestKeyVersion = kc.keyVersion;
      }
    } catch (e: any) {
      console.warn('[TwitterGroupClient] Failed to unwrap conversation key:', e?.message ?? e);
    }
  }

  private async handleMessageCreateEvent(
    conv: XChatConversationState,
    ev: DecodedXChatEvent,
    emitEvents: boolean,
  ): Promise<void> {
    const dedupeKey = ev.sequenceId || ev.messageId;
    if (!dedupeKey || this.processedEventIds.has(dedupeKey) || this.processedEventIds.has(ev.messageId)) {
      return;
    }
    this.markEventProcessed(dedupeKey);
    if (ev.messageId) this.markEventProcessed(ev.messageId);

    if (!emitEvents) return;
    if (!this.shouldHandleConversation(conv)) return;
    if (ev.senderId === this.selfUserId) return;

    const mc = ev.messageCreate;
    if (!mc) return;

    const cKey = conv.keys.get(mc.conversationKeyVersion) ?? this.getLatestConversationKey(conv.conversationId)?.key;
    if (!cKey) {
      if (!this.warnedMissingKeyConversations.has(conv.conversationId)) {
        this.warnedMissingKeyConversations.add(conv.conversationId);
        console.warn(
          '[TwitterGroupClient] Received encrypted message but no decryption key is configured. Please set twitter.identityPrivateKey (or twitter.conversationKeys) in config.json.',
        );
      }
      return;
    }

    const msgKey = deriveMessageKey(cKey, ev.senderId, ev.messageId);
    const decrypted = decryptWithSecretBox(mc.encryptedContents, msgKey);
    if (!decrypted) {
      console.warn('[TwitterGroupClient] Failed to decrypt incoming message');
      return;
    }

    const { text } = decodePlaintextMessageContents(decrypted);
    const trimmedText = text.trim();
    if (!trimmedText) return;

    const sender = this.usersCache.get(ev.senderId);
    const genericMessage: GenericMessage = {
      clientName: 'twitter',
      text: trimmedText,
      userId: ev.senderId,
      userHandle: sender?.screenName || ev.senderId,
      userDisplayName: sender?.name || sender?.screenName || ev.senderId,
      userLink: sender?.screenName ? `https://x.com/${sender.screenName}` : undefined,
      userAvatarUrl: sender?.avatarUrl,
      chatId: conv.conversationId,
      messageId: ev.messageId,
      unixDate: Math.floor(ev.timestampMs / 1000),
      platformMessage: ev,
    };

    this.emit('message', genericMessage);
  }

  private getOrCreateConversation(conversationId: string, isGroup: boolean): XChatConversationState {
    let state = this.conversations.get(conversationId);
    if (!state) {
      state = {
        conversationId,
        isGroup,
        participantIds: [],
        keys: new Map(),
      };
      this.conversations.set(conversationId, state);
    } else if (isGroup) {
      state.isGroup = true;
    }
    return state;
  }

  private getLatestConversationKey(conversationId: string): ConversationKeyEntry | undefined {
    const conv = this.conversations.get(conversationId);
    if (!conv || conv.keys.size === 0) return undefined;
    if (conv.latestKeyVersion && conv.keys.has(conv.latestKeyVersion)) {
      return { version: conv.latestKeyVersion, key: conv.keys.get(conv.latestKeyVersion)! };
    }
    const [version, key] = Array.from(conv.keys.entries()).slice(-1)[0];
    return { version, key };
  }

  private cacheUsersFromResults(results: any[] | undefined): void {
    if (!Array.isArray(results)) return;
    for (const item of results) {
      const userId = item?.rest_id ? String(item.rest_id) : item?.result?.rest_id ? String(item.result.rest_id) : '';
      if (!userId) continue;
      const core = item?.result?.core;
      const avatar = item?.result?.avatar?.image_url as string | undefined;
      const prev = this.usersCache.get(userId);
      this.usersCache.set(userId, {
        userId,
        screenName: core?.screen_name ?? prev?.screenName,
        name: core?.name ?? prev?.name,
        avatarUrl: avatar ? avatar.replace(/_normal(\.\w+)$/, '_400x400$1') : prev?.avatarUrl,
      });
    }
  }

  private inferSelfUserId(): void {
    const configuredScreenName = this.selfScreenName.toLowerCase();
    if (configuredScreenName) {
      for (const user of this.usersCache.values()) {
        if (user.screenName?.toLowerCase() === configuredScreenName) {
          this.selfUserId = user.userId;
          this.selfScreenName = user.screenName;
          this.selfDisplayName = user.name || user.screenName;
          return;
        }
      }
    }

    // Fallback: user present in every discovered conversation
    const convsWithMembers = Array.from(this.conversations.values()).filter((c) => c.participantIds.length > 0);
    if (convsWithMembers.length === 0) return;

    const candidates = new Set(convsWithMembers[0].participantIds);
    for (const conv of convsWithMembers.slice(1)) {
      const members = new Set(conv.participantIds);
      for (const id of candidates) {
        if (!members.has(id)) candidates.delete(id);
      }
    }

    if (candidates.size === 1) {
      const [id] = candidates;
      this.selfUserId = id;
      const user = this.usersCache.get(id);
      if (user) {
        this.selfScreenName = user.screenName ?? this.selfScreenName;
        this.selfDisplayName = user.name ?? user.screenName ?? this.selfDisplayName;
      }
    }
  }

  private shouldHandleConversation(conv: XChatConversationState): boolean {
    const twitterConfig = this.getConfig();
    if (twitterConfig.conversationIds && twitterConfig.conversationIds.length > 0) {
      return twitterConfig.conversationIds.includes(conv.conversationId);
    }
    const groupOnly = twitterConfig.groupOnly !== false;
    return groupOnly ? conv.isGroup : true;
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
        nextDelay = this.computeAdaptivePollDelay(baseInterval);
      } catch (e: any) {
        if (!this.running || e?.name === 'AbortError') return;
        this.consecutiveErrors += 1;
        if (typeof e?.retryAfterMs === 'number' && e.retryAfterMs > 0) {
          nextDelay = Math.min(e.retryAfterMs, MAX_RATE_LIMIT_WAIT_MS);
        } else {
          nextDelay = Math.min(baseInterval * Math.pow(2, Math.min(this.consecutiveErrors, 5)), MAX_BACKOFF_MS);
        }
        console.warn(`[TwitterGroupClient] Poll error (retry in ${nextDelay}ms):`, e?.message ?? e);
      }

      this.scheduleNextPoll(nextDelay);
    }, delayMs);
  }

  private computeAdaptivePollDelay(baseInterval: number): number {
    if (this.rateLimitRemaining === undefined || this.rateLimitResetMs === undefined) {
      return baseInterval;
    }
    const timeUntilReset = this.rateLimitResetMs - Date.now();
    if (timeUntilReset <= 0) return baseInterval;

    // Reserve 10 requests as buffer for concurrent web sessions
    const usableRemaining = this.rateLimitRemaining - 10;
    if (usableRemaining <= 0) {
      const waitMs = Math.min(timeUntilReset + 1000, MAX_RATE_LIMIT_WAIT_MS);
      console.warn(`[TwitterGroupClient] Poll rate-limit buffer reached (remaining=${this.rateLimitRemaining}), pausing ${waitMs}ms until reset`);
      return waitMs;
    }
    const pacedInterval = Math.ceil(timeUntilReset / usableRemaining) + 250;
    return Math.max(baseInterval, Math.min(pacedInterval, 60000));
  }

  private buildHeaders(extraHeaders?: Record<string, string>): Record<string, string> {
    return {
      authorization: `Bearer ${TWITTER_WEB_BEARER_TOKEN}`,
      cookie: `auth_token=${this.authToken}; ct0=${this.ct0}`,
      'x-csrf-token': this.ct0,
      'x-twitter-auth-type': 'OAuth2Session',
      'x-twitter-active-user': 'yes',
      accept: 'application/json',
      'apollo-require-preflight': 'true',
      origin: 'https://x.com',
      referer: 'https://x.com/',
      'user-agent': TWITTER_USER_AGENT,
      ...(extraHeaders ?? {}),
    };
  }

  private async xchatRequestJson<T>(
    url: string,
    init: UndiciRequestInit = {},
    trackPollRateLimit = false,
  ): Promise<T> {
    const extraHeaders = (init.headers as Record<string, string> | undefined) ?? {};
    const res = await this.fetchImpl(url, {
      ...init,
      headers: this.buildHeaders(extraHeaders),
      dispatcher: this.dispatcher,
    });

    this.syncCsrfTokenFromResponse(res);
    if (trackPollRateLimit) {
      this.syncRateLimitFromResponse(res);
    }

    const endpointLabel = url.split('?')[0];
    if (res.status === 429) {
      const resetHeader = res.headers.get('x-rate-limit-reset');
      const retryAfterMs = resetHeader ? Math.max(5000, Number(resetHeader) * 1000 - Date.now() + 1500) : 60000;
      const err: any = new Error(`XChat API rate limited (429) on ${endpointLabel}`);
      err.status = 429;
      err.retryAfterMs = retryAfterMs;
      throw err;
    }

    if (!res.ok) {
      const err: any = new Error(`XChat API request failed (HTTP ${res.status}) on ${endpointLabel}`);
      err.status = res.status;
      throw err;
    }

    return (await res.json()) as T;
  }

  private syncRateLimitFromResponse(res: UndiciResponse): void {
    const remainingHeader = res.headers.get('x-rate-limit-remaining');
    const resetHeader = res.headers.get('x-rate-limit-reset');
    if (remainingHeader !== null) {
      const parsed = Number(remainingHeader);
      if (Number.isFinite(parsed)) this.rateLimitRemaining = parsed;
    }
    if (resetHeader !== null) {
      const parsed = Number(resetHeader);
      if (Number.isFinite(parsed)) this.rateLimitResetMs = parsed * 1000;
    }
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

  private markEventProcessed(eventId: string): void {
    this.processedEventIds.add(eventId);
    if (this.processedEventIds.size > MAX_PROCESSED_EVENTS) {
      const oldest = this.processedEventIds.values().next().value;
      if (oldest) this.processedEventIds.delete(oldest);
    }
  }
}

const TWITTER_CLIENT_SINGLETON_KEY = Symbol.for('tietie-bot.twitterClient');
const defaultTwitterClient: TwitterGroupClient =
  ((globalThis as Record<symbol, TwitterGroupClient | undefined>)[TWITTER_CLIENT_SINGLETON_KEY] ??=
    new TwitterGroupClient());

export default defaultTwitterClient;

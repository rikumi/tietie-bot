import crypto from 'node:crypto';
import { EventEmitter } from 'events';
import mime from 'mime-types';
import { fetch as undiciFetch, ProxyAgent, type RequestInit as UndiciRequestInit, type Response as UndiciResponse } from 'undici';

import config from '../config';
import { type FfmpegInfo, type GifProfile, probeFfmpeg, transcodeToGif } from '../utils/ffmpeg';
import {
  GenericClient,
  GenericMedia,
  GenericMediaThumbnail,
  GenericMessage,
  GenericMessageReaction,
  MessageToEdit,
  MessageToSend,
} from './base';
import { applyMessageBridgingPrefix, prependMessageBridgingPrefix } from '.';
import {
  buildFrankingData,
  decodeEditContents,
  decodePlaintextMessageContents,
  decodeReactionContents,
  decodeThriftStruct,
  decryptSecretStream,
  decryptWithSecretBox,
  deriveAttachmentKey,
  deriveMessageKey,
  encodeMessageCreateEvent,
  encodeEditContents,
  encodePlaintextMessageContents,
  encodeReactionContents,
  encryptSecretStream,
  encryptWithSecretBox,
  fullyQualifyEmoji,
  importP256PrivateKey,
  resolveAttachmentId,
  signAndEncodeMessageEventSignature,
  thriftStr,
  type ThriftStructMap,
  unwrapConversationKey,
  XCHAT_MEDIA_TYPE_GIF,
  XCHAT_MEDIA_TYPE_IMAGE,
  XCHAT_MEDIA_TYPE_NAMES,
  XChatReplyTarget,
  type XChatMediaAttachment,
  type XChatOutgoingMediaAttachment,
  type XChatEditContents,
} from './twitter-xchat-crypto';
import {
  probeImageSize,
  pruneXChatMediaCache,
  readXChatMedia,
  sniffMediaMimeType,
  storeXChatMedia,
} from './twitter-xchat-media';

const TWITTER_WEB_BEARER_TOKEN =
  'AAAAAAAAAAAAAAAAAAAAANRILgAAAAAAnNwIzUejRCOuH5E6I8xnZz4puTs%3D1Zv7ttfk8LF81IUq16cHjhLTvJu4FA33AGWWjCpTnA';
const XCHAT_GRAPHQL_BASE = 'https://api.x.com/graphql';
const QUERY_ID_GET_INITIAL_PAGE = 'YAfk8zGqRyZoqxfpotxgLA';
const QUERY_ID_SEND_MESSAGE_CREATE = 'TWRPP7gnKwV_R8-tE-Dd3Q';
const QUERY_ID_INITIALIZE_MEDIA_UPLOAD = '6M543IPabOfZm7-yyIczdw';
const QUERY_ID_FINALIZE_MEDIA_UPLOAD = '3O4jPQ2hwW9LbqCc-wFmqA';
const XCHAT_MEDIA_TON_BASE = 'https://ton.x.com/i/ton/data';
const XCHAT_MEDIA_DOWNLOAD_BASE = `${XCHAT_MEDIA_TON_BASE}/xchat_media`;
const XCHAT_MEDIA_UPLOAD_PART_BYTES = 512 * 1024;
/** Image formats that are uploaded as XChat image attachments; anything else is sent as a link */
const UPLOADABLE_IMAGE_MIME_TYPES = ['image/jpeg', 'image/png', 'image/gif', 'image/webp'];
/** A GIF attachment on X is a real .gif file; larger ones are not accepted */
const MAX_GIF_BYTES = 15 * 1024 * 1024;
/**
 * A GIF is many times the size of the clip it comes from (a 230 KB photographic video sticker is
 * 5 MB at 384 px and 20 fps), and everyone in the chat downloads it. Conversions aim for this size.
 */
const DEFAULT_GIF_TARGET_BYTES = 1.5 * 1024 * 1024;
/**
 * How clips are turned into GIFs, best quality first: the first result within the target size is
 * sent, so simple clips stay sharp and only heavy ones are shrunk.
 */
const ANIMATION_GIF_PROFILES: GifProfile[] = [
  { maxWidth: 480, fps: 20, transparent: false },
  { maxWidth: 320, fps: 12.5, transparent: false },
  { maxWidth: 240, fps: 10, transparent: false },
];
// Stickers are mostly flat-coloured drawings, which dithering only makes noisy and larger
const STICKER_GIF_PROFILES: GifProfile[] = [
  { maxWidth: 384, fps: 20, transparent: true, dither: false },
  { maxWidth: 320, fps: 12.5, transparent: true, dither: false },
  { maxWidth: 256, fps: 12.5, transparent: true, dither: false },
];

/** What is kept about a recent message so that an edit of it can be bridged */
interface XChatEditContext {
  /** Only the author may edit a message */
  senderId: string;
  /** Incoming messages: the media label the bridged copy starts with, and its media */
  bridgingPrefix?: string;
  media?: GenericMedia;
  /** Outgoing messages: the media link that was appended to the text */
  linkSuffix?: string;
}

interface OutgoingImageCandidate {
  source: GenericMedia | GenericMediaThumbnail;
  /** False for a still preview standing in for media X cannot show */
  isOriginal: boolean;
  /** Set when the source is a clip that has to become a GIF first */
  gifProfiles?: GifProfile[];
}
const DEFAULT_MESSAGE_PULL_VERSION = 1788882958;
const TWITTER_USER_AGENT =
  'Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/159.0.0.0 Safari/537.36';

const DEFAULT_POLL_INTERVAL_MS = 5500;
const MAX_BACKOFF_MS = 60000;
const MAX_RATE_LIMIT_WAIT_MS = 16 * 60 * 1000;
const MAX_PROCESSED_EVENTS = 5000;
const MAX_TRACKED_MESSAGES = 5000;
const MAX_REPLY_QUOTE_CHARS = 500;
const DEFAULT_MAX_MEDIA_BYTES = 20 * 1024 * 1024;
const DEFAULT_MEDIA_CACHE_TTL_HOURS = 72;
const MEDIA_CACHE_PRUNE_INTERVAL_MS = 60 * 60 * 1000;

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
  /** Attachments larger than this are neither downloaded nor uploaded (default 20 MB) */
  maxMediaBytes?: number;
  /** How long decrypted media stays in the local cache behind /xmedia (default 72 hours) */
  mediaCacheTtlHours?: number;
  /** ffmpeg binary used to turn GIFs and video stickers into .gif files (default "ffmpeg" on the PATH) */
  ffmpegPath?: string;
  /** Size converted GIFs are kept under where possible, by lowering their resolution and frame rate (default 1.5 MB) */
  gifTargetBytes?: number;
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
    /** 0 = contents and media under the conversation key, >= 1 = under a per-message key */
    contentsEncryptionVersion: number;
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
        contentsEncryptionVersion: typeof createStruct[112] === 'number' ? createStruct[112] : 0,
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
  private mediaCachePruneTimer: ReturnType<typeof setInterval> | undefined;
  private ffmpeg: FfmpegInfo | undefined;
  private abortController: AbortController | undefined;
  private consecutiveErrors = 0;
  private rateLimitRemaining: number | undefined;
  private rateLimitResetMs: number | undefined;

  private usersCache = new Map<string, XChatUserInfo>();
  private conversations = new Map<string, XChatConversationState>();
  private processedEventIds = new Set<string>();
  // Reactions name their target by sequence id, the bridge knows messages by message id
  private sequenceIdByMessageId = new Map<string, string>();
  private messageIdBySequenceId = new Map<string, string>();
  // Who wrote each recent message and what it said: the quote a reply to it carries
  private quoteByMessageId = new Map<string, { senderId: string; text: string }>();
  // Who asked for each reaction this account has put on a message, keyed by `${sequenceId}|${emoji}`
  private outgoingReactionUsers = new Map<string, Set<string>>();
  // What an edit of a recent message needs to know about it
  private editContextByMessageId = new Map<string, XChatEditContext>();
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

    this.ffmpeg = await probeFfmpeg(twitterConfig.ffmpegPath || 'ffmpeg');
    if (!this.ffmpeg) {
      console.warn('[TwitterGroupClient] ffmpeg not found: GIFs are sent as links and video stickers as still previews');
    } else if (!this.ffmpeg.hasLibvpxVp9) {
      console.warn('[TwitterGroupClient] ffmpeg has no libvpx-vp9 decoder: video stickers are converted without transparency');
    }

    void this.pruneMediaCache();
    this.mediaCachePruneTimer = setInterval(() => void this.pruneMediaCache(), MEDIA_CACHE_PRUNE_INTERVAL_MS);
    this.mediaCachePruneTimer.unref();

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
    if (this.mediaCachePruneTimer) {
      clearInterval(this.mediaCachePruneTimer);
      this.mediaCachePruneTimer = undefined;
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

    // The upload is bound to the id of the message that will carry it, so the id comes first
    const messageId = crypto.randomUUID();
    const msgKey = deriveMessageKey(keyEntry.key, this.selfUserId, messageId);

    // Photos and stickers travel as encrypted image attachments. Any other media, and an image
    // whose upload fails, is sent as a link in the text instead.
    const attachments: XChatOutgoingMediaAttachment[] = [];
    let attachedOriginal = false;
    const candidates = this.pickOutgoingImages(message);
    for (const candidate of candidates) {
      try {
        attachments.push(await this.uploadOutgoingImage(candidate, message.chatId, messageId, msgKey));
        attachedOriginal = candidate.isOriginal;
        break;
      } catch (e: any) {
        console.warn(
          `[TwitterGroupClient] Upload of the ${candidate.isOriginal ? 'image' : 'still preview'} failed:`,
          e?.message ?? e,
        );
      }
    }
    if (candidates.length > 0 && attachments.length === 0) {
      console.warn('[TwitterGroupClient] No image could be attached, sending the media as a link');
    }

    // The link stays whenever the media itself did not make it: nothing was attached, or only a still preview was
    const mediaLink = attachedOriginal ? '' : message.media?.url ?? '';
    this.rememberEditContext(messageId, { senderId: this.selfUserId, linkSuffix: mediaLink });
    const text = `${message.text ?? ''} ${mediaLink}`.trim();
    if (!text && attachments.length === 0) {
      throw new Error('Cannot send empty Twitter XChat message');
    }

    const plaintextBuf = encodePlaintextMessageContents(text, attachments, this.resolveReplyTarget(message.messageIdReplied));
    // The franking tag covers messages without media only; messages with media go out
    // without franking data, as the reference clients (chat-xdk, mautrix-twitter) send theirs.
    const { decodedReturned, resData } = await this.sendEncryptedContents({
      chatId: message.chatId,
      messageId,
      plaintextBuf,
      keyEntry,
      withFranking: attachments.length === 0,
      shouldNotify: true,
      extraVariables: message.platformMessageExtra,
    });
    const returnedId = decodedReturned?.messageId || messageId;
    this.rememberQuote(returnedId, this.selfUserId, text);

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

  /**
   * Replace the text of a message this account sent. Attachments cannot be changed by an edit, so
   * for a message with media only its text follows. Never throws: the bridge does not await edits.
   */
  public async editMessage(message: MessageToEdit): Promise<void> {
    try {
      const targetSequenceId = this.sequenceIdByMessageId.get(message.messageId);
      const context = this.editContextByMessageId.get(message.messageId);
      const keyEntry = this.getLatestConversationKey(message.chatId);
      // Without the sequence id (the message's echo has not arrived, or it predates this process)
      // there is nothing to point the edit at; X lets an account edit its own messages only.
      if (!targetSequenceId || !keyEntry || !context || context.senderId !== this.selfUserId) return;

      // Rebuild the text the way sendMessage built it: sender name, media label, text, media link
      if (message.bridgedMessage?.bridgingPrefix) {
        prependMessageBridgingPrefix(message, message.bridgedMessage.bridgingPrefix);
      }
      if (message.bridgedMessage?.userDisplayName) {
        prependMessageBridgingPrefix(message, `${message.bridgedMessage.userDisplayName}: `);
      }
      applyMessageBridgingPrefix(message);
      const updatedText = `${message.text ?? ''} ${context.linkSuffix ?? ''}`.trim();
      if (!updatedText) return;

      await this.sendEncryptedContents({
        chatId: message.chatId,
        messageId: crypto.randomUUID(),
        plaintextBuf: encodeEditContents({ targetSequenceId, targetMessageId: message.messageId, updatedText }),
        keyEntry,
        withFranking: false,
        // X's own clients do not notify about an edit
        shouldNotify: false,
      });
    } catch (e: any) {
      console.warn('[TwitterGroupClient] Failed to send edit:', e?.message ?? e);
    }
  }

  /** An X user changed the text of one of their messages */
  private handleIncomingEdit(conv: XChatConversationState, ev: DecodedXChatEvent, edit: XChatEditContents): void {
    const targetMessageId =
      edit.targetMessageId || (edit.targetSequenceId ? this.messageIdBySequenceId.get(edit.targetSequenceId) : undefined);
    const context = targetMessageId ? this.editContextByMessageId.get(targetMessageId) : undefined;
    // A message from before this process started was never bridged by it, so there is nothing to edit
    if (!targetMessageId || !context) return;
    // The edit's target is inside the encrypted contents, where the server cannot check it:
    // only the author of a message may change it.
    if (context.senderId !== ev.senderId) {
      console.warn('[TwitterGroupClient] Ignored an edit of a message by someone other than its author');
      return;
    }

    const sender = this.usersCache.get(ev.senderId);
    const edited: GenericMessage = {
      clientName: 'twitter',
      text: edit.updatedText.trim(),
      userId: ev.senderId,
      userHandle: sender?.screenName || ev.senderId,
      userDisplayName: sender?.name || sender?.screenName || ev.senderId,
      userLink: sender?.screenName ? `https://x.com/${sender.screenName}` : undefined,
      userAvatarUrl: sender?.avatarUrl,
      chatId: conv.conversationId,
      messageId: targetMessageId,
      media: context.media,
      unixDate: Math.floor(ev.timestampMs / 1000),
      platformMessage: ev,
    };
    // The bridge applies this prefix to new messages but not to edits, so it goes into the text here
    if (context.bridgingPrefix) {
      prependMessageBridgingPrefix(edited, context.bridgingPrefix);
      applyMessageBridgingPrefix(edited);
    }
    this.emit('edit-message', edited);
  }

  private rememberEditContext(messageId: string, context: XChatEditContext): void {
    if (!messageId) return;
    this.editContextByMessageId.set(messageId, context);
    if (this.editContextByMessageId.size > MAX_TRACKED_MESSAGES) {
      this.editContextByMessageId.delete(this.editContextByMessageId.keys().next().value!);
    }
  }

  /**
   * Put a reaction on a message, or take it off again. Every bridged user reacts through this one
   * account, so a reaction is added when the first of them asks for it and removed when the last
   * one retracts it. Never throws: the bridge does not await reactions.
   */
  public async applyReaction(reaction: GenericMessageReaction): Promise<void> {
    // A message with several images was bridged as `${id}#1`, `${id}#2`, ... of one X message
    const targetSequenceId = this.sequenceIdByMessageId.get(reaction.messageId.replace(/#\d+$/, ''));
    const keyEntry = this.getLatestConversationKey(reaction.chatId);
    if (!targetSequenceId || !keyEntry) return;

    const emoji = fullyQualifyEmoji(reaction.reaction);
    const isRemoval = Boolean(reaction.isRetracted);
    const user = reaction.userId ?? '';
    const usersKey = `${targetSequenceId}|${emoji}`;
    const users = this.outgoingReactionUsers.get(usersKey) ?? new Set<string>();
    const held = users.has(user);
    const setHeld = (hold: boolean) => {
      if (hold) users.add(user);
      else users.delete(user);
      if (users.size > 0) this.outgoingReactionUsers.set(usersKey, users);
      else this.outgoingReactionUsers.delete(usersKey);
    };

    const othersHoldIt = users.size - (held ? 1 : 0) > 0;
    setHeld(!isRemoval);
    // Nothing changes on X when this user repeats themself or someone else still holds the reaction
    if (held === !isRemoval || othersHoldIt) return;

    try {
      await this.sendEncryptedContents({
        chatId: reaction.chatId,
        messageId: crypto.randomUUID(),
        plaintextBuf: encodeReactionContents({ targetSequenceId, emoji, isRemoval }),
        keyEntry,
        withFranking: false,
        // X's own clients notify about a new reaction in one-to-one chats only, and never about a removal
        shouldNotify: !isRemoval && !this.conversations.get(reaction.chatId)?.isGroup,
      });
    } catch (e: any) {
      // X did not take the change, so this user's reaction is back to what it was
      setHeld(held);
      console.warn('[TwitterGroupClient] Failed to send reaction:', e?.message ?? e);
    }
  }

  /** Encrypt, sign and send one MessageCreateEvent: the shared tail of messages and reactions */
  private async sendEncryptedContents(params: {
    chatId: string;
    messageId: string;
    plaintextBuf: Buffer;
    keyEntry: ConversationKeyEntry;
    withFranking: boolean;
    shouldNotify: boolean;
    extraVariables?: Record<string, unknown>;
  }): Promise<{ decodedReturned: DecodedXChatEvent | null; resData: unknown }> {
    const { chatId, messageId, plaintextBuf, keyEntry } = params;
    if (!this.signingPrivateKey || !this.publicKeyVersion) {
      throw new Error('TwitterGroupClient requires signingPrivateKey and publicKeyVersion to send XChat messages');
    }
    if (!this.selfUserId) {
      throw new Error('TwitterGroupClient selfUserId is not resolved');
    }

    const msgKey = deriveMessageKey(keyEntry.key, this.selfUserId, messageId);
    const encryptedContents = encryptWithSecretBox(plaintextBuf, msgKey);
    const franking = params.withFranking ? buildFrankingData(plaintextBuf, keyEntry.key, messageId, chatId) : undefined;

    const encodedCreateEvent = encodeMessageCreateEvent({
      encryptedContents,
      conversationKeyVersion: keyEntry.version,
      frankingTag: franking?.frankingTag,
      encryptedNonce: franking?.encryptedNonce,
      shouldNotify: params.shouldNotify,
    });

    const encodedSignature = await signAndEncodeMessageEventSignature({
      messageId,
      senderUserId: this.selfUserId,
      conversationId: chatId,
      conversationKeyVersion: keyEntry.version,
      encryptedContents,
      publicKeyVersion: this.publicKeyVersion,
      signingPrivateKey: this.signingPrivateKey,
    });

    const variables = {
      conversation_id: chatId,
      message_id: messageId,
      conversation_token: this.conversations.get(chatId)?.conversationToken,
      encoded_message_create_event: encodedCreateEvent,
      encoded_message_event_signature: encodedSignature,
      ...(params.extraVariables ?? {}),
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
    if (decodedReturned?.sequenceId) {
      this.markEventProcessed(decodedReturned.sequenceId);
      this.trackMessageSequence(returnedId, decodedReturned.sequenceId);
    }
    this.markEventProcessed(returnedId);
    return { decodedReturned, resData };
  }

  /**
   * What a reply has to say about its target. Without the target's sequence id (a message from
   * before this process started, or one of ours whose echo has not arrived yet) there is no way
   * to point at it, and the message goes out as an ordinary one.
   */
  private resolveReplyTarget(messageIdReplied: string | undefined): XChatReplyTarget | undefined {
    // A message with several images was bridged as `${id}#1`, `${id}#2`, ... of one X message
    const messageId = messageIdReplied?.replace(/#\d+$/, '');
    const sequenceId = messageId && this.sequenceIdByMessageId.get(messageId);
    if (!messageId || !sequenceId) return undefined;
    const quote = this.quoteByMessageId.get(messageId);
    const sender = quote && this.usersCache.get(quote.senderId);
    return {
      messageId,
      sequenceId,
      senderId: quote?.senderId,
      senderDisplayName:
        quote?.senderId === this.selfUserId
          ? this.selfDisplayName || this.selfScreenName || undefined
          : sender?.name || sender?.screenName || undefined,
      text: quote?.text.slice(0, MAX_REPLY_QUOTE_CHARS),
    };
  }

  private rememberQuote(messageId: string, senderId: string, text: string): void {
    if (!messageId || !senderId) return;
    this.quoteByMessageId.set(messageId, { senderId, text });
    if (this.quoteByMessageId.size > MAX_TRACKED_MESSAGES) {
      this.quoteByMessageId.delete(this.quoteByMessageId.keys().next().value!);
    }
  }

  private trackMessageSequence(messageId: string, sequenceId: string): void {
    if (!messageId || !sequenceId || messageId === sequenceId) return;
    this.sequenceIdByMessageId.set(messageId, sequenceId);
    this.messageIdBySequenceId.set(sequenceId, messageId);
    if (this.sequenceIdByMessageId.size > MAX_TRACKED_MESSAGES) {
      const [oldestMessageId, oldestSequenceId] = this.sequenceIdByMessageId.entries().next().value!;
      this.sequenceIdByMessageId.delete(oldestMessageId);
      this.messageIdBySequenceId.delete(oldestSequenceId);
    }
  }

  /** Serves decrypted XChat media from the local cache for src/server/routes/twitter-file.ts */
  public async fetchProxiedMedia(token: string): Promise<{
    status: number;
    contentType: string;
    contentLength?: string;
    buffer: Buffer;
  } | null> {
    const buffer = await readXChatMedia(token);
    if (!buffer) return null;
    return {
      status: 200,
      contentType: sniffMediaMimeType(buffer),
      contentLength: String(buffer.length),
      buffer,
    };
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
    // Learned from every event, this account's own messages coming back included: a reaction
    // can only be bridged for a message whose two ids are both known.
    this.trackMessageSequence(ev.messageId, ev.sequenceId);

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

    // contents_encryption_version 0 encrypts under the conversation key, >= 1 under a per-message key.
    // The declared version is tried first; the other one only covers senders that mislabel it.
    const messageKey = deriveMessageKey(cKey, ev.senderId, ev.messageId);
    const declaresMessageKey = mc.contentsEncryptionVersion >= 1;
    let usesMessageKey = declaresMessageKey;
    let decrypted = decryptWithSecretBox(mc.encryptedContents, declaresMessageKey ? messageKey : cKey);
    if (!decrypted) {
      decrypted = decryptWithSecretBox(mc.encryptedContents, declaresMessageKey ? cKey : messageKey);
      usesMessageKey = !declaresMessageKey;
    }
    if (!decrypted) {
      console.warn(
        `[TwitterGroupClient] Failed to decrypt incoming message (contents encryption v${mc.contentsEncryptionVersion})`,
      );
      return;
    }

    const edit = decodeEditContents(decrypted);
    if (edit) {
      this.handleIncomingEdit(conv, ev, edit);
      return;
    }

    const reaction = decodeReactionContents(decrypted);
    if (reaction) {
      const targetMessageId = this.messageIdBySequenceId.get(reaction.targetSequenceId);
      // A reaction on a message from before this process started cannot be placed
      if (!targetMessageId) return;
      const reactor = this.usersCache.get(ev.senderId);
      this.emit('reaction', {
        clientName: 'twitter',
        chatId: conv.conversationId,
        messageId: targetMessageId,
        reaction: reaction.emoji,
        isRetracted: reaction.isRemoval || undefined,
        userId: ev.senderId,
        userDisplayName: reactor?.name || reactor?.screenName || ev.senderId,
      } satisfies GenericMessageReaction);
      return;
    }

    const { text, forwardedText, links, mediaAttachments, replyMessageId, replySequenceId, replySenderId } =
      decodePlaintextMessageContents(decrypted);
    // X shows a forwarded message above the sender's own comment. A shared post or link may
    // travel as an attachment only, so every link the text lacks is added on its own line.
    let trimmedText = [forwardedText?.trim(), text.trim()].filter(Boolean).join('\n\n');
    for (const link of links) {
      if (!trimmedText.includes(link)) {
        trimmedText = trimmedText ? `${trimmedText}\n${link}` : link;
      }
    }

    const mediaList: GenericMedia[] = [];
    const notes: string[] = [];
    for (const attachment of mediaAttachments) {
      const typeName = XCHAT_MEDIA_TYPE_NAMES[attachment.mediaType ?? XCHAT_MEDIA_TYPE_IMAGE] ?? 'unknown';
      if ((attachment.mediaType ?? XCHAT_MEDIA_TYPE_IMAGE) !== XCHAT_MEDIA_TYPE_IMAGE) {
        notes.push(`[不支持的附件: ${typeName}]`);
        continue;
      }
      try {
        mediaList.push(
          await this.fetchIncomingMedia(conv.conversationId, ev.messageId, attachment, cKey, usesMessageKey ? messageKey : undefined),
        );
      } catch (e: any) {
        console.warn('[TwitterGroupClient] Failed to fetch incoming media:', e?.message ?? e);
        notes.push('[图片获取失败]');
      }
    }

    if (!trimmedText && mediaList.length === 0 && notes.length === 0) return;

    const sender = this.usersCache.get(ev.senderId);
    const baseMessage: GenericMessage = {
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
    // The bridge knows X messages by message id; a reply may name its target by sequence id only
    const messageIdReplied =
      replyMessageId || (replySequenceId ? this.messageIdBySequenceId.get(replySequenceId) : undefined);
    if (messageIdReplied) {
      const repliedSenderId = replySenderId || this.quoteByMessageId.get(messageIdReplied)?.senderId;
      const repliedUser = repliedSenderId ? this.usersCache.get(repliedSenderId) : undefined;
      baseMessage.messageIdReplied = messageIdReplied;
      baseMessage.userIdReplied = repliedSenderId;
      baseMessage.userNameReplied = repliedUser?.name || repliedUser?.screenName || undefined;
      baseMessage.userLinkReplied = repliedUser?.screenName ? `https://x.com/${repliedUser.screenName}` : undefined;
    }
    this.rememberQuote(ev.messageId, ev.senderId, trimmedText);

    // A generic message carries one media item: the first one travels with the text,
    // every further one becomes a follow-up message of its own.
    const [firstMedia, ...moreMedia] = mediaList;
    const firstMessage: GenericMessage = { ...baseMessage, media: firstMedia };
    const firstPrefix = [forwardedText ? '[转发]' : '', ...notes, firstMedia ? this.describeMedia(firstMedia) : '']
      .filter(Boolean)
      .join(' ');
    if (firstPrefix) prependMessageBridgingPrefix(firstMessage, `${firstPrefix} `);
    this.emit('message', firstMessage);
    this.rememberEditContext(ev.messageId, {
      senderId: ev.senderId,
      bridgingPrefix: firstPrefix ? `${firstPrefix} ` : undefined,
      media: firstMedia,
    });

    moreMedia.forEach((media, index) => {
      const followUp: GenericMessage = {
        ...baseMessage,
        text: '',
        messageId: `${ev.messageId}#${index + 1}`,
        media,
      };
      prependMessageBridgingPrefix(followUp, `${this.describeMedia(media)} `);
      this.emit('message', followUp);
    });
  }

  private describeMedia(media: GenericMedia): string {
    return media.type === 'photo' ? '[图片]' : '[文件]';
  }

  /** Download one attachment, decrypt it, cache the plaintext and describe it as generic media */
  private async fetchIncomingMedia(
    conversationId: string,
    messageId: string,
    attachment: XChatMediaAttachment,
    cKey: Buffer,
    messageKey: Buffer | undefined,
  ): Promise<GenericMedia> {
    const maxBytes = this.getConfig().maxMediaBytes ?? DEFAULT_MAX_MEDIA_BYTES;
    if (attachment.filesizeBytes !== undefined && attachment.filesizeBytes > maxBytes) {
      throw new Error(`attachment is ${attachment.filesizeBytes} bytes, over the ${maxBytes} byte limit`);
    }

    const encrypted = await this.downloadXChatMedia(conversationId, attachment.mediaHashKey, maxBytes);

    // Media follows the key of the message that carries it: a per-attachment key derived from
    // the message key, or the conversation key itself. The other one is a fallback only.
    const candidateKeys = messageKey
      ? [deriveAttachmentKey(messageKey, resolveAttachmentId(attachment, messageId)), cKey]
      : [cKey];
    let plaintext: Buffer | null = null;
    for (const key of candidateKeys) {
      plaintext = await decryptSecretStream(encrypted, key);
      if (plaintext) break;
    }
    if (!plaintext) {
      throw new Error('media decryption failed');
    }

    if (attachment.plaintextSha256) {
      const actual = crypto.createHash('sha256').update(plaintext).digest();
      if (!actual.equals(attachment.plaintextSha256)) {
        throw new Error('decrypted media does not match the plaintext_sha256 of the message');
      }
    }

    const mimeType = sniffMediaMimeType(plaintext, attachment.filename);
    const token = await storeXChatMedia(plaintext);
    const extension = mime.extension(mimeType);
    return {
      type: mimeType.startsWith('image/') ? 'photo' : 'file',
      url: `${this.getServerRoot()}/xmedia/${token}${extension ? `.${extension}` : ''}`,
      mimeType,
      size: plaintext.length,
      width: attachment.width,
      height: attachment.height,
    };
  }

  /**
   * The images that can stand for a message's media on X, best first: the media itself when it is
   * an image or can be turned into a GIF, then a still preview for stickers X cannot show.
   */
  private pickOutgoingImages(message: MessageToSend): OutgoingImageCandidate[] {
    const { media } = message;
    if (!media) {
      const preview = message.bridgedMessage?.stickerPreview;
      return preview ? [{ source: preview, isOriginal: false }] : [];
    }
    if (media.type === 'photo') {
      return [{ source: media, isOriginal: true }];
    }
    if (media.type === 'sticker') {
      const isVideo = media.mimeType.startsWith('video/');
      return [
        ...(!isVideo ? [{ source: media, isOriginal: true }] : []),
        ...(isVideo && this.ffmpeg ? [{ source: media, isOriginal: true, gifProfiles: STICKER_GIF_PROFILES }] : []),
        ...(media.thumbnail ? [{ source: media.thumbnail, isOriginal: false }] : []),
      ];
    }
    // A "GIF" from another platform is usually a silent MP4; one that is a real .gif needs no ffmpeg
    if (media.type === 'video' && media.isAnimation && (this.ffmpeg || media.mimeType === 'image/gif')) {
      return [{ source: media, isOriginal: true, gifProfiles: ANIMATION_GIF_PROFILES }];
    }
    return [];
  }

  /**
   * Turn a clip into a GIF X accepts. Profiles are tried from the best down until one comes out
   * within the target size; if none does, the smallest result is sent as long as X would take it.
   */
  private async convertToGif(clip: Buffer, profiles: GifProfile[], maxBytes: number): Promise<Buffer> {
    if (!this.ffmpeg) {
      throw new Error('ffmpeg is not available');
    }
    const targetBytes = Math.min(this.getConfig().gifTargetBytes || DEFAULT_GIF_TARGET_BYTES, maxBytes);
    let smallest: Buffer | undefined;
    for (const profile of profiles) {
      const gif = await transcodeToGif(this.ffmpeg, clip, profile);
      if (gif.length <= targetBytes) return gif;
      if (!smallest || gif.length < smallest.length) smallest = gif;
    }
    if (smallest && smallest.length <= maxBytes) return smallest;
    throw new Error(`the converted GIF is ${smallest?.length ?? 0} bytes, over the ${maxBytes} byte limit`);
  }

  /** Read an image, encrypt it for one message and upload it; returns the attachment to put in that message */
  private async uploadOutgoingImage(
    candidate: OutgoingImageCandidate,
    conversationId: string,
    messageId: string,
    messageKey: Buffer,
  ): Promise<XChatOutgoingMediaAttachment> {
    const media = candidate.source;
    const maxBytes = this.getConfig().maxMediaBytes ?? DEFAULT_MAX_MEDIA_BYTES;
    if (media.size !== undefined && media.size > maxBytes) {
      throw new Error(`image is ${media.size} bytes, over the ${maxBytes} byte limit`);
    }

    let plaintext = await this.loadOutgoingMedia(media, maxBytes);
    if (candidate.gifProfiles && sniffMediaMimeType(plaintext) !== 'image/gif') {
      plaintext = await this.convertToGif(plaintext, candidate.gifProfiles, Math.min(MAX_GIF_BYTES, maxBytes));
    }
    const mimeType = sniffMediaMimeType(plaintext);
    if (!UPLOADABLE_IMAGE_MIME_TYPES.includes(mimeType)) {
      throw new Error(`unsupported image format ${mimeType}`);
    }
    // Sizes on generic media may be scaled down for display, so the real one is read from the file
    const size = probeImageSize(plaintext);
    if (!size) {
      throw new Error('could not read the image dimensions');
    }

    // The first attachment of a message is keyed by the message id itself
    const attachmentId = messageId;
    const encrypted = await encryptSecretStream(plaintext, deriveAttachmentKey(messageKey, attachmentId));
    const mediaHashKey = await this.uploadXChatMedia(conversationId, messageId, encrypted);

    return {
      mediaHashKey,
      attachmentId,
      mediaType: mimeType === 'image/gif' ? XCHAT_MEDIA_TYPE_GIF : XCHAT_MEDIA_TYPE_IMAGE,
      width: size.width,
      height: size.height,
      filesizeBytes: encrypted.length,
      filename: `image.${mime.extension(mimeType) || 'bin'}`,
      plaintextSha256: crypto.createHash('sha256').update(plaintext).digest(),
    };
  }

  private async loadOutgoingMedia(media: GenericMedia | GenericMediaThumbnail, maxBytes: number): Promise<Buffer> {
    let data: Buffer;
    if (media.fetchData) {
      data = await media.fetchData();
    } else {
      const res = await this.fetchImpl(media.url, { method: 'GET', signal: this.abortController?.signal });
      if (!res.ok) {
        await res.body?.cancel().catch(() => {});
        throw new Error(`could not read the image (HTTP ${res.status})`);
      }
      data = Buffer.from(await res.arrayBuffer());
    }
    if (data.length === 0 || data.length > maxBytes) {
      throw new Error(`image is ${data.length} bytes, outside the 1..${maxBytes} byte range`);
    }
    return data;
  }

  /** Initialize, upload in parts and finalize one encrypted media file; returns its media hash key */
  private async uploadXChatMedia(conversationId: string, messageId: string, encrypted: Buffer): Promise<string> {
    const mutate = async <T>(queryId: string, operationName: string, variables: Record<string, unknown>) => {
      const res = await this.xchatRequestJson<{ data?: T; errors?: Array<{ message?: string }> }>(
        `${XCHAT_GRAPHQL_BASE}/${queryId}/${operationName}`,
        {
          method: 'POST',
          headers: { 'content-type': 'application/json' },
          body: JSON.stringify({
            operationName,
            variables,
            extensions: { persistedQuery: { version: 1, sha256Hash: queryId } },
          }),
          signal: this.abortController?.signal,
        },
      );
      if (res.errors?.length) {
        throw new Error(`${operationName} error: ${res.errors.map((e) => e.message).join('; ')}`);
      }
      return res.data;
    };

    const initData = await mutate<{
      xchat_initialize_media_upload?: {
        resume_upload_url?: string;
        media_hash_key?: string;
        resume_id?: string;
        upload_error?: string;
      };
    }>(QUERY_ID_INITIALIZE_MEDIA_UPLOAD, 'InitializeXChatMediaUploadMutation', {
      conversation_id: conversationId,
      message_id: messageId,
      total_bytes: String(encrypted.length),
    });
    const init = initData?.xchat_initialize_media_upload;
    if (init?.upload_error) {
      throw new Error(`upload refused: ${init.upload_error}`);
    }
    if (!init?.resume_upload_url?.startsWith('/') || !init.media_hash_key || !init.resume_id) {
      throw new Error('upload initialization returned no upload target');
    }

    let numParts = 0;
    for (let offset = 0; offset < encrypted.length; offset += XCHAT_MEDIA_UPLOAD_PART_BYTES) {
      const res = await this.fetchImpl(`${XCHAT_MEDIA_TON_BASE}${init.resume_upload_url}&partNumber=${numParts}`, {
        method: 'POST',
        headers: { ...this.buildTonHeaders(), 'content-type': 'application/octet-stream' },
        body: encrypted.subarray(offset, offset + XCHAT_MEDIA_UPLOAD_PART_BYTES),
        dispatcher: this.dispatcher,
        signal: this.abortController?.signal,
      });
      await res.body?.cancel().catch(() => {});
      if (res.status > 204) {
        throw new Error(`upload of part ${numParts} failed (HTTP ${res.status})`);
      }
      numParts += 1;
    }

    const finalizeData = await mutate<{ xchat_finalize_media_upload?: { upload_error?: string } }>(
      QUERY_ID_FINALIZE_MEDIA_UPLOAD,
      'FinalizeXChatMediaUploadMutation',
      {
        conversation_id: conversationId,
        message_id: messageId,
        media_hash_key: init.media_hash_key,
        resume_id: init.resume_id,
        num_parts: String(numParts),
        ttl_msec: null,
      },
    );
    if (finalizeData?.xchat_finalize_media_upload?.upload_error) {
      throw new Error(`upload not finalized: ${finalizeData.xchat_finalize_media_upload.upload_error}`);
    }
    return init.media_hash_key;
  }

  /** ton.x.com takes the session credentials but none of the GraphQL client headers */
  private buildTonHeaders(): Record<string, string> {
    return {
      authorization: `Bearer ${TWITTER_WEB_BEARER_TOKEN}`,
      cookie: `auth_token=${this.authToken}; ct0=${this.ct0}`,
      'x-csrf-token': this.ct0,
      accept: '*/*',
      origin: 'https://x.com',
      referer: 'https://x.com/',
      'user-agent': TWITTER_USER_AGENT,
    };
  }

  private async downloadXChatMedia(conversationId: string, mediaHashKey: string, maxBytes: number): Promise<Buffer> {
    // ton.x.com takes the conversation id in its usual colon form
    const escape = (segment: string) => encodeURIComponent(segment).replace(/%3A/gi, ':');
    const url = `${XCHAT_MEDIA_DOWNLOAD_BASE}/${escape(conversationId)}/${escape(mediaHashKey)}`;

    const res = await this.fetchImpl(url, {
      method: 'GET',
      headers: this.buildTonHeaders(),
      dispatcher: this.dispatcher,
      signal: this.abortController?.signal,
    });

    if (!res.ok) {
      await res.body?.cancel().catch(() => {});
      throw new Error(`media download failed (HTTP ${res.status})`);
    }

    // Encryption adds a 24-byte header and 17 bytes per 1024-byte chunk, about 2% in all
    const maxEncryptedBytes = Math.ceil(maxBytes * 1.02) + 64;
    const declaredLength = Number(res.headers.get('content-length') ?? 0);
    if (declaredLength > maxEncryptedBytes) {
      await res.body?.cancel().catch(() => {});
      throw new Error(`media is ${declaredLength} bytes, over the ${maxBytes} byte limit`);
    }

    const encrypted = Buffer.from(await res.arrayBuffer());
    if (encrypted.length > maxEncryptedBytes) {
      throw new Error(`media is ${encrypted.length} bytes, over the ${maxBytes} byte limit`);
    }
    return encrypted;
  }

  private getServerRoot(): string {
    const host: string = config.server?.host ?? '';
    return /^https?:/.test(host) ? host : `https://${host}`;
  }

  private async pruneMediaCache(): Promise<void> {
    const ttlHours = this.getConfig().mediaCacheTtlHours ?? DEFAULT_MEDIA_CACHE_TTL_HOURS;
    try {
      const removed = await pruneXChatMediaCache(ttlHours * 60 * 60 * 1000);
      if (removed > 0) {
        console.log(`[TwitterGroupClient] Pruned ${removed} cached media file(s) older than ${ttlHours}h`);
      }
    } catch (e: any) {
      console.warn('[TwitterGroupClient] Failed to prune media cache:', e?.message ?? e);
    }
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

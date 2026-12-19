export interface GenericMessage {
  clientName: string;
  text: string;
  userId: string;
  userHandle?: string;
  userDisplayName?: string;
  userLink?: string;
  userAvatarUrl?: string;
  chatId: string;
  messageId: string;
  mediaMessageId?: string;
  unixDate?: number;
  media?: GenericMedia;
  entities?: GenericMessageEntity[];
  messageReplied?: GenericMessage;
  bridgingPrefix?: string;
  stickerPreview?: GenericMediaThumbnail;
  isServiceMessage?: boolean;
  messageIdReplied?: string;
  userIdReplied?: string;
  userNameReplied?: string;
  userLinkReplied?: string;
  disableBridging?: boolean;
  platformMessage?: any;
  bridgedMessage?: GenericMessage;
}

export interface GenericMedia {
  type: 'sticker' | 'photo' | 'video' | 'file';
  url: string;
  thumbnail?: GenericMediaThumbnail;
  mimeType: string;
  size: number;
  width?: number;
  height?: number;
  telegramFileId?: string;
  isAnimation?: boolean;
  fetchData?: () => Promise<Buffer>;
}

export interface GenericMediaThumbnail {
  url: string;
  width?: number;
  height?: number;
  size?: number;
  mimeType: string;
  fetchData?: () => Promise<Buffer>;
}

export interface GenericMessageEntity {
  type: 'bold' | 'italic' | 'strikethrough' | 'underline' | 'code' | 'pre' | 'mention' | 'blockquote' | 'link';
  offset: number;
  length: number;
  url?: string;
  codeLanguage?: string;
}

export interface GenericMessageReaction {
  clientName: string;
  chatId: string;
  messageId: string;
  reaction: string;
  isRetracted?: boolean;
  customReactionUrl?: string;
  userId?: string;
  userDisplayName?: string;
}

export interface GenericClient<_T = any, _U = any, _V = {}> {
  start(): Promise<void>;
  stop(): Promise<void>;
  on(eventName: 'message', handler: (message: GenericMessage) => void): void;
  on(eventName: 'edit-message', handler: (message: GenericMessage) => void): void;
  on(eventName: 'reaction', handler: (reaction: GenericMessageReaction) => void): void;
  on(eventName: 'bot-message', handler: (message: MessageToSend) => void): void;
  on(eventName: 'sent-message', handler: (message: GenericMessage) => void): void;
  sendMessage(message: MessageToSend): Promise<GenericMessage>;
  editMessage(message: MessageToEdit): Promise<void>;
  applyReaction?(reaction: GenericMessageReaction): Promise<void>;
  callOtherBotCommand?(text: string, chatId: string): Promise<void>;
  setCommandList?(commandList: { command: string; description: string }[]): Promise<void>;
  getChatTitle?(chatId: string): Promise<string | undefined>;
  isPossiblyKickedError?(error: unknown): boolean;
  verifyRemovedFromChat?(chatId: string, error?: unknown): Promise<boolean>;
}

export interface MessageToSend {
  clientName: string;
  text: string;
  chatId: string;
  media?: GenericMedia;
  messageIdReplied?: string;
  platformMessageExtra?: any;
  bridgedMessage?: GenericMessage;
  entities?: GenericMessageEntity[];
  disableBridging?: boolean;
}

export interface MessageToEdit extends MessageToSend {
  messageId: string;
  mediaMessageId?: string;
  isServiceMessage?: boolean;
  userId?: string;
  userHandle?: string;
  userDisplayName?: string;
}

export const prependMessageBridgingPrefix = (
  message: Pick<GenericMessage, 'text' | 'entities' | 'bridgingPrefix'>,
  prefix: string,
) => {
  message.bridgingPrefix = prefix + (message.bridgingPrefix ?? '');
};

export const applyMessageBridgingPrefix = (
  message: Pick<GenericMessage, 'text' | 'entities' | 'bridgingPrefix'>,
) => {
  const prefix = message.bridgingPrefix ?? '';
  const prefixLength = Buffer.from(prefix, 'utf16le').length / 2;
  message.text = prefix + message.text;
  message.entities = message.entities?.map((entity) => ({ ...entity, offset: entity.offset + prefixLength }));
  message.bridgingPrefix = undefined;
};

export const renderEntities = (
  entities: GenericMessageEntity[],
  text: string,
  escapeText: (chunk: string) => string,
  formatTag: (entity: GenericMessageEntity, isOpen: boolean) => string,
  includeNewlines = false,
): string => {
  const list = entities.slice();
  if (includeNewlines) {
    const nl = /\n/g;
    while (nl.exec(text)) list.push({ type: 'newline' as any, offset: nl.lastIndex, length: 0 });
  }
  const tags = list
    .flatMap((e) =>
      ((e.type as any) === 'newline' ? [e.offset] : [e.offset, e.offset + e.length]).map((position) => {
        const isOpen = position === e.offset;
        return { tag: formatTag(e, isOpen), position, isClose: !isOpen };
      }),
    )
    .sort((a, b) => (a.position === b.position ? Number(a.isClose) - Number(b.isClose) : b.position - a.position));

  const buf = Buffer.from(text, 'utf16le');
  const stack: string[] = [];
  let last = buf.length / 2;
  for (const { tag, position } of tags) {
    stack.push(escapeText(buf.subarray(position * 2, last * 2).toString('utf16le')), tag);
    last = position;
  }
  stack.push(escapeText(buf.subarray(0, last * 2).toString('utf16le')));
  return stack.reverse().join('');
};

export class ReactionStack {
  private map = new Map<string, string[]>();
  private timers = new Map<string, ReturnType<typeof setTimeout>>();
  public push(key: string, emoji: string, ttlMs = 1000 * 60 * 60): void {
    this.map.set(key, [...(this.map.get(key) ?? []), emoji]);
    clearTimeout(this.timers.get(key));
    const timer = setTimeout(() => {
      this.map.delete(key);
      this.timers.delete(key);
    }, ttlMs);
    timer.unref();
    this.timers.set(key, timer);
  }
  public remove(key: string, emoji: string): string | undefined {
    const next = (this.map.get(key) ?? []).filter((e) => e !== emoji);
    const last = next.at(-1);
    if (last) {
      this.map.set(key, next);
    } else {
      this.map.delete(key);
      clearTimeout(this.timers.get(key));
      this.timers.delete(key);
    }
    return last;
  }
}

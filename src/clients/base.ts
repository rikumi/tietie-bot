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
  /**
   * Still image of a sticker that the message carries only as a link (an animated sticker),
   * for targets that can show an image but not the sticker itself.
   */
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
  /** A short, silent, looping clip: what chat apps call a GIF, whatever the file format */
  isAnimation?: boolean;
  /** Reads the file from its source platform, for targets that re-upload it instead of linking `url` */
  fetchData?: () => Promise<Buffer>;
}

export interface GenericMediaThumbnail {
  url: string;
  width?: number;
  height?: number;
  size?: number;
  mimeType: string;
  /** Reads the thumbnail from its source platform, like GenericMedia.fetchData */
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

export interface GenericClient<T = any, U = any, V = {}> {
  start(): Promise<void>;
  stop(): Promise<void>;

  on(eventName: 'message', handler: (message: GenericMessage) => void): void;
  on(eventName: 'edit-message', handler: (message: GenericMessage) => void): void;
  on(eventName: 'reaction', handler: (reaction: GenericMessageReaction) => void): void;

  sendMessage(message: MessageToSend): Promise<GenericMessage>;
  editMessage(message: MessageToEdit): Promise<void>;

  applyReaction?(reaction: GenericMessageReaction): Promise<void>;

  callOtherBotCommand?(text: string, chatId: string): Promise<void>;
  setCommandList?(commandList: { command: string; description: string }[]): Promise<void>;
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

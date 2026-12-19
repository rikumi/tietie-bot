import util from 'node:util';

export type LogSinkLevel = 'warn' | 'all';

export interface LogSinkOptions {
  /** Token of the bot that posts the logs */
  token: string;
  /** Chat the logs are posted to */
  chatId: string | number;
  /** 'warn' forwards console.warn and console.error; 'all' forwards console.log and console.info too */
  level?: LogSinkLevel;
  /** Values that must never reach the chat (tokens, cookies, keys); each is replaced before sending */
  secrets?: string[];
  /** At most one message is posted per interval. Telegram allows a bot 20 messages a minute in a group. */
  flushIntervalMs?: number;
  apiRoot?: string;
  fetchImpl?: typeof fetch;
}

export interface LogSink {
  /** Post what is waiting now; resolves when the buffer is empty or Telegram refuses */
  flush(): Promise<void>;
  /** Put console back as it was and stop posting */
  uninstall(): void;
}

type ConsoleMethod = 'log' | 'info' | 'warn' | 'error';

const TELEGRAM_MESSAGE_LIMIT = 4096;
/** One entry (a long stack trace, a dumped object) may not crowd everything else out of a message */
const MAX_ENTRY_CHARS = 1500;
/** Kept while Telegram is unreachable or slower than the logs come in; older entries are dropped beyond it */
const MAX_BUFFERED_CHARS = 64 * 1024;
const LEVEL_TAGS: Record<ConsoleMethod, string> = { log: '', info: '', warn: '⚠️ ', error: '❌ ' };
const BOT_TOKEN_PATTERN = /\b\d{6,}:[A-Za-z0-9_-]{30,}/g;

/**
 * Copy console output to a Telegram chat, so a deployment without log access can still be
 * diagnosed. Entries are batched into one message per interval and secrets are blanked out.
 * Console keeps printing as before, and nothing here can throw into the code that logs.
 */
export const installLogSink = (options: LogSinkOptions): LogSink => {
  const methods: ConsoleMethod[] = options.level === 'all' ? ['log', 'info', 'warn', 'error'] : ['warn', 'error'];
  const fetchImpl = options.fetchImpl ?? fetch;
  const url = `${options.apiRoot ?? 'https://api.telegram.org'}/bot${options.token}/sendMessage`;
  // Short values would blank out ordinary words
  const secrets = [options.token, ...(options.secrets ?? [])].filter((s) => typeof s === 'string' && s.length >= 8);
  const originals = new Map<ConsoleMethod, (...args: unknown[]) => void>();

  let buffer: string[] = [];
  let bufferedChars = 0;
  let dropped = 0;
  let sending: Promise<void> | undefined;
  let pausedUntil = 0;
  let lastFailureReport = 0;

  const redact = (text: string): string => {
    let result = text;
    for (const secret of secrets) result = result.split(secret).join('[redacted]');
    return result.replace(BOT_TOKEN_PATTERN, '[redacted]');
  };

  const reportFailure = (reason: string) => {
    // Through the real console, or the failure would be queued for the chat that just refused it
    if (Date.now() - lastFailureReport < 60_000) return;
    lastFailureReport = Date.now();
    originals.get('error')?.call(console, `[LogSink] Could not post logs to Telegram: ${redact(reason)}`);
  };

  const enqueue = (method: ConsoleMethod, args: unknown[]) => {
    let entry = redact(util.formatWithOptions({ colors: false, depth: 3, breakLength: 120 }, ...args));
    if (entry.length > MAX_ENTRY_CHARS) entry = `${entry.slice(0, MAX_ENTRY_CHARS)}… (+${entry.length - MAX_ENTRY_CHARS})`;
    entry = LEVEL_TAGS[method] + entry;
    buffer.push(entry);
    bufferedChars += entry.length + 1;
    while (bufferedChars > MAX_BUFFERED_CHARS && buffer.length > 1) {
      bufferedChars -= buffer.shift()!.length + 1;
      dropped += 1;
    }
  };

  /** Take as many waiting entries as fit in one message */
  const takeMessage = (): { text: string; entries: string[]; droppedBefore: number } => {
    const droppedBefore = dropped;
    const header = droppedBefore > 0 ? `(${droppedBefore} earlier log entries dropped)\n` : '';
    const entries: string[] = [];
    let length = header.length;
    while (buffer.length > 0 && length + buffer[0].length + 1 <= TELEGRAM_MESSAGE_LIMIT) {
      const entry = buffer.shift()!;
      entries.push(entry);
      length += entry.length + 1;
      bufferedChars -= entry.length + 1;
    }
    dropped = 0;
    return { text: header + entries.join('\n'), entries, droppedBefore };
  };

  const putBack = (message: { entries: string[]; droppedBefore: number }) => {
    buffer = [...message.entries, ...buffer];
    bufferedChars += message.entries.reduce((sum, entry) => sum + entry.length + 1, 0);
    dropped += message.droppedBefore;
  };

  /** Post one message; false when nothing was sent and it is not worth trying again right now */
  const sendOne = async (): Promise<boolean> => {
    if (buffer.length === 0 || Date.now() < pausedUntil) return false;
    const message = takeMessage();
    try {
      const res = await fetchImpl(url, {
        method: 'POST',
        headers: { 'content-type': 'application/json' },
        body: JSON.stringify({
          chat_id: options.chatId,
          text: message.text,
          disable_notification: true,
          link_preview_options: { is_disabled: true },
        }),
        signal: AbortSignal.timeout(15_000),
      });
      if (res.ok) return true;

      const body = (await res.json().catch(() => undefined)) as
        | { description?: string; parameters?: { retry_after?: number } }
        | undefined;
      if (res.status === 429) {
        // Too fast: keep the entries and wait as long as Telegram says
        pausedUntil = Date.now() + (body?.parameters?.retry_after ?? 30) * 1000;
        putBack(message);
      } else {
        // Wrong chat, bot not in it, ...: sending the same entries again would not help, so they go
        reportFailure(`HTTP ${res.status} ${body?.description ?? ''}`.trim());
      }
      return false;
    } catch (e: any) {
      putBack(message);
      pausedUntil = Date.now() + 30_000;
      reportFailure(e?.message ?? String(e));
      return false;
    }
  };

  const tick = () => {
    if (sending) return;
    sending = sendOne()
      .then(() => undefined)
      .finally(() => {
        sending = undefined;
      });
  };

  for (const method of methods) {
    const original = console[method] as (...args: unknown[]) => void;
    originals.set(method, original);
    console[method] = (...args: unknown[]) => {
      original.apply(console, args);
      try {
        enqueue(method, args);
      } catch {
        // Logging must never break the code that logs
      }
    };
  }

  const timer = setInterval(tick, options.flushIntervalMs ?? 3000);
  timer.unref();

  return {
    async flush() {
      await sending;
      while (await sendOne());
    },
    uninstall() {
      clearInterval(timer);
      for (const [method, original] of originals) console[method] = original as any;
      originals.clear();
    },
  };
};

/** Every string in a config object that sits under a key naming a credential */
export const collectConfigSecrets = (config: unknown): string[] => {
  const secrets: string[] = [];
  const visit = (value: unknown, key: string) => {
    if (typeof value === 'string') {
      if (/token|key|secret|password|ct0|cookie/i.test(key) && !/version/i.test(key) && value) secrets.push(value);
    } else if (value && typeof value === 'object') {
      for (const [childKey, child] of Object.entries(value)) visit(child, childKey);
    }
  };
  visit(config, '');
  return secrets;
};

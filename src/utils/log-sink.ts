import util from 'node:util';

export type LogSinkLevel = 'warn' | 'all';
export interface LogSinkOptions {
  token: string;
  chatId: string | number;
  level?: LogSinkLevel;
  secrets?: string[];
  flushIntervalMs?: number;
  apiRoot?: string;
  fetchImpl?: typeof fetch;
}
export interface LogSink { flush(): Promise<void>; uninstall(): void; }

type ConsoleMethod = 'log' | 'info' | 'warn' | 'error';
const TELEGRAM_MESSAGE_LIMIT = 4096;
const MAX_ENTRY_CHARS = 1500;
const MAX_BUFFERED_CHARS = 64 * 1024;
const LEVEL_TAGS: Record<ConsoleMethod, string> = { log: '', info: '', warn: '⚠️ ', error: '❌ ' };
const BOT_TOKEN_PATTERN = /\b\d{6,}:[A-Za-z0-9_-]{30,}/g;
const NODE_DEPRECATION_WARNING_PATTERN = /^\(node:\d+\) \[DEP\d+\] DeprecationWarning:/;

export const installLogSink = (options: LogSinkOptions): LogSink => {
  const methods: ConsoleMethod[] = options.level === 'all' ? ['log', 'info', 'warn', 'error'] : ['warn', 'error'];
  const fetchImpl = options.fetchImpl ?? fetch;
  const url = `${options.apiRoot ?? 'https://api.telegram.org'}/bot${options.token}/sendMessage`;
  const secrets = [options.token, ...(options.secrets ?? [])].filter((s) => typeof s === 'string' && s.length >= 8);
  const originals = new Map<ConsoleMethod, (...args: unknown[]) => void>();

  let buffer: string[] = [];
  let bufferedChars = 0;
  let dropped = 0;
  let sending: Promise<void> | undefined;
  let pausedUntil = 0;
  let lastFailureReport = 0;

  const redact = (text: string) =>
    secrets.reduce((acc, s) => acc.split(s).join('[redacted]'), text).replace(BOT_TOKEN_PATTERN, '[redacted]');

  const reportFailure = (reason: string) => {
    if (Date.now() - lastFailureReport < 60_000) return;
    lastFailureReport = Date.now();
    originals.get('error')?.call(console, `[LogSink] Could not post logs to Telegram: ${redact(reason)}`);
  };

  const enqueue = (method: ConsoleMethod, args: unknown[]) => {
    let entry = redact(util.formatWithOptions({ colors: false, depth: 3, breakLength: 120 }, ...args));
    if (NODE_DEPRECATION_WARNING_PATTERN.test(entry)) return;
    if (entry.length > MAX_ENTRY_CHARS) entry = `${entry.slice(0, MAX_ENTRY_CHARS)}… (+${entry.length - MAX_ENTRY_CHARS})`;
    entry = LEVEL_TAGS[method] + entry;
    buffer.push(entry);
    bufferedChars += entry.length + 1;
    while (bufferedChars > MAX_BUFFERED_CHARS && buffer.length > 1) {
      bufferedChars -= buffer.shift()!.length + 1;
      dropped += 1;
    }
  };

  const takeMessage = () => {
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

  const putBack = (msg: { entries: string[]; droppedBefore: number }) => {
    buffer = [...msg.entries, ...buffer];
    bufferedChars += msg.entries.reduce((sum, e) => sum + e.length + 1, 0);
    dropped += msg.droppedBefore;
  };

  const sendOne = async (): Promise<boolean> => {
    if (buffer.length === 0 || Date.now() < pausedUntil) return false;
    const msg = takeMessage();
    try {
      const res = await fetchImpl(url, {
        method: 'POST',
        headers: { 'content-type': 'application/json' },
        body: JSON.stringify({ chat_id: options.chatId, text: msg.text, disable_notification: true, link_preview_options: { is_disabled: true } }),
        signal: AbortSignal.timeout(15_000),
      });
      if (res.ok) return true;
      const body = (await res.json().catch(() => undefined)) as { description?: string; parameters?: { retry_after?: number } } | undefined;
      if (res.status === 429) {
        pausedUntil = Date.now() + (body?.parameters?.retry_after ?? 30) * 1000;
        putBack(msg);
      } else {
        reportFailure(`HTTP ${res.status} ${body?.description ?? ''}`.trim());
      }
      return false;
    } catch (e: any) {
      putBack(msg);
      pausedUntil = Date.now() + 30_000;
      reportFailure(e?.message ?? String(e));
      return false;
    }
  };

  for (const method of methods) {
    const original = console[method] as (...args: unknown[]) => void;
    originals.set(method, original);
    console[method] = (...args: unknown[]) => {
      original.apply(console, args);
      try { enqueue(method, args); } catch {}
    };
  }

  const timer = setInterval(() => {
    if (!sending) sending = sendOne().then(() => undefined).finally(() => { sending = undefined; });
  }, options.flushIntervalMs ?? 3000);
  timer.unref();

  return {
    async flush() { await sending; while (await sendOne()); },
    uninstall() {
      clearInterval(timer);
      for (const [m, orig] of originals) console[m] = orig as any;
      originals.clear();
    },
  };
};

export const collectConfigSecrets = (config: unknown): string[] => {
  const secrets: string[] = [];
  const visit = (value: unknown, key: string) => {
    if (typeof value === 'string') {
      if (/token|key|secret|password|ct0|cookie/i.test(key) && !/version/i.test(key) && value) secrets.push(value);
    } else if (value && typeof value === 'object') {
      for (const [k, v] of Object.entries(value)) visit(v, k);
    }
  };
  visit(config, '');
  return secrets;
};

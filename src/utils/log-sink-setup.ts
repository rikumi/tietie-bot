// Imported first by src/index.ts, for its side effect: logs written while the clients are
// being constructed are forwarded too.
import config from '../config';
import { collectConfigSecrets, installLogSink } from './log-sink';

const logConfig = config.log as { chatId?: string | number; token?: string; level?: 'warn' | 'all' } | undefined;
// A bot of its own keeps the logs flowing when the main bot is the thing that is broken;
// without one the main bot posts them.
const token = logConfig?.token || config.telegram?.token;

if (logConfig?.chatId && token) {
  installLogSink({
    token,
    chatId: logConfig.chatId,
    level: logConfig.level === 'all' ? 'all' : 'warn',
    secrets: collectConfigSecrets(config),
  });
  console.warn(`[LogSink] Forwarding ${logConfig.level === 'all' ? 'all logs' : 'warnings and errors'} to this chat`);
}

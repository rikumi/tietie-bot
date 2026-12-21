'use strict';

// Embedded QuickJS-NG command runner glue.
// Host injects: __host_config, __host_log, __host_list_commands, __host_resolve_read,
// __host_db_exec, __host_db_query, __host_db_run, __host_sha256_hex, __host_finish,
// __host_sleep, __host_fetch_open, __host_fetch_read_all, __host_fetch_read_chunk,
// __host_fetch_cancel, __host_rpc.

(function initRuntime(g) {
  const formatLogArgs = (args) =>
    args
      .map((a) => {
        if (typeof a === 'string') return a;
        if (a instanceof Error) return a.stack || `${a.name}: ${a.message}`;
        try {
          return JSON.stringify(a);
        } catch (_) {
          return String(a);
        }
      })
      .join(' ');

  g.console = {
    log: (...args) => g.__host_log('info', formatLogArgs(args)),
    info: (...args) => g.__host_log('info', formatLogArgs(args)),
    debug: (...args) => g.__host_log('info', formatLogArgs(args)),
    warn: (...args) => g.__host_log('warn', formatLogArgs(args)),
    error: (...args) => g.__host_log('warn', formatLogArgs(args)),
  };

  // Minimal Buffer polyfill supporting utf8 / utf16le / hex / base64 for migrated scripts & pure-JS libs.
  function utf8Encode(str) {
    const out = [];
    for (let i = 0; i < str.length; i++) {
      let cp = str.charCodeAt(i);
      if (cp >= 0xd800 && cp <= 0xdbff && i + 1 < str.length) {
        const lo = str.charCodeAt(i + 1);
        if (lo >= 0xdc00 && lo <= 0xdfff) {
          cp = 0x10000 + ((cp - 0xd800) << 10) + (lo - 0xdc00);
          i++;
        }
      }
      if (cp < 0x80) out.push(cp);
      else if (cp < 0x800) out.push(0xc0 | (cp >> 6), 0x80 | (cp & 0x3f));
      else if (cp < 0x10000) out.push(0xe0 | (cp >> 12), 0x80 | ((cp >> 6) & 0x3f), 0x80 | (cp & 0x3f));
      else out.push(0xf0 | (cp >> 18), 0x80 | ((cp >> 12) & 0x3f), 0x80 | ((cp >> 6) & 0x3f), 0x80 | (cp & 0x3f));
    }
    return new Uint8Array(out);
  }

  function utf16leEncode(str) {
    const out = new Uint8Array(str.length * 2);
    for (let i = 0; i < str.length; i++) {
      const code = str.charCodeAt(i);
      out[i * 2] = code & 0xff;
      out[i * 2 + 1] = code >> 8;
    }
    return out;
  }

  function bytesToHex(bytes) {
    let s = '';
    for (let i = 0; i < bytes.length; i++) {
      s += bytes[i].toString(16).padStart(2, '0');
    }
    return s;
  }

  function attachBufferHelpers(u8) {
    u8.toString = function toString(enc = 'utf8') {
      const e = String(enc).toLowerCase();
      if (e === 'hex') return bytesToHex(this);
      let out = '';
      for (let i = 0; i < this.length; i++) out += String.fromCharCode(this[i]);
      return out;
    };
    return u8;
  }

  if (typeof g.Buffer === 'undefined') {
    g.Buffer = {
      isBuffer: (v) => v instanceof Uint8Array,
      from(input, encoding = 'utf8') {
        if (input instanceof Uint8Array) return attachBufferHelpers(new Uint8Array(input));
        if (Array.isArray(input)) return attachBufferHelpers(new Uint8Array(input));
        const str = String(input ?? '');
        const enc = String(encoding).toLowerCase();
        if (enc === 'utf16le' || enc === 'ucs2' || enc === 'ucs-2') {
          return attachBufferHelpers(utf16leEncode(str));
        }
        return attachBufferHelpers(utf8Encode(str));
      },
      alloc(size, fill = 0) {
        const u8 = new Uint8Array(size);
        if (fill) u8.fill(fill);
        return attachBufferHelpers(u8);
      },
      concat(list) {
        const total = list.reduce((a, b) => a + b.length, 0);
        const out = new Uint8Array(total);
        let offset = 0;
        for (const item of list) {
          out.set(item, offset);
          offset += item.length;
        }
        return attachBufferHelpers(out);
      },
    };
  }

  // Non-blocking timers backed by host tokio::time::sleep
  let nextTimerId = 1;
  const activeTimers = new Set();
  g.sleep = (ms) => g.__host_sleep(Number(ms) || 0);
  g.setTimeout = function setTimeout(fn, delay = 0, ...args) {
    const id = nextTimerId++;
    activeTimers.add(id);
    g.__host_sleep(Number(delay) || 0).then(() => {
      if (!activeTimers.delete(id)) return;
      if (typeof fn === 'function') fn(...args);
    });
    return id;
  };
  g.clearTimeout = function clearTimeout(id) {
    activeTimers.delete(id);
  };

  function createHeaders(entries) {
    const map = new Map();
    for (const pair of Array.isArray(entries) ? entries : []) {
      if (!Array.isArray(pair) || pair.length < 2) continue;
      const k = String(pair[0]).toLowerCase();
      const v = String(pair[1]);
      if (map.has(k)) {
        map.set(k, `${map.get(k)}, ${v}`);
      } else {
        map.set(k, v);
      }
    }
    return {
      get(name) {
        const key = String(name || '').toLowerCase();
        return map.has(key) ? map.get(key) : null;
      },
      has(name) {
        return map.has(String(name || '').toLowerCase());
      },
      entries() {
        return map.entries();
      },
      keys() {
        return map.keys();
      },
      values() {
        return map.values();
      },
      forEach(cb, thisArg) {
        for (const [k, v] of map.entries()) cb.call(thisArg, v, k, this);
      },
      toObject() {
        const obj = {};
        for (const [k, v] of map.entries()) obj[k] = v;
        return obj;
      },
      [Symbol.iterator]() {
        return map.entries();
      },
    };
  }

  // Standard + streaming fetch() backed by host reqwest::Client
  g.fetch = async function fetch(url, init) {
    const raw = await g.__host_fetch_open(String(url), JSON.stringify(init || {}));
    const parsed = JSON.parse(raw);
    const streamId = Number(parsed.streamId || 0);
    const headers = createHeaders(parsed.headers);
    let closed = false;
    let bodyUsed = false;

    const readChunk = async () => {
      if (closed) return { done: true, value: undefined };
      const chunkRaw = await g.__host_fetch_read_chunk(streamId);
      const chunk = JSON.parse(chunkRaw);
      if (chunk.done) {
        closed = true;
        return { done: true, value: undefined };
      }
      return { done: false, value: String(chunk.value ?? '') };
    };

    const cancel = async () => {
      if (closed) return;
      closed = true;
      await g.__host_fetch_cancel(streamId);
    };

    const body = {
      getReader() {
        bodyUsed = true;
        return {
          read: readChunk,
          cancel,
          releaseLock() {},
        };
      },
      cancel,
      [Symbol.asyncIterator]() {
        bodyUsed = true;
        return {
          next: readChunk,
          async return() {
            await cancel();
            return { done: true, value: undefined };
          },
        };
      },
    };

    async function* sse() {
      bodyUsed = true;
      let buffer = '';
      try {
        while (true) {
          const { done, value } = await readChunk();
          if (value) buffer += value;
          buffer = buffer.replace(/\r\n/g, '\n');
          let sepIdx;
          while ((sepIdx = buffer.indexOf('\n\n')) !== -1) {
            const frame = buffer.slice(0, sepIdx);
            buffer = buffer.slice(sepIdx + 2);
            const ev = parseSseFrame(frame);
            if (ev) yield ev;
          }
          if (done) {
            const tail = buffer.trim();
            if (tail) {
              const ev = parseSseFrame(tail);
              if (ev) yield ev;
            }
            break;
          }
        }
      } finally {
        await cancel();
      }
    }

    function parseSseFrame(frame) {
      let event = 'message';
      let id = undefined;
      const dataLines = [];
      for (const line of frame.split('\n')) {
        if (!line || line.startsWith(':')) continue;
        const colon = line.indexOf(':');
        const field = colon === -1 ? line : line.slice(0, colon);
        let val = colon === -1 ? '' : line.slice(colon + 1);
        if (val.startsWith(' ')) val = val.slice(1);
        if (field === 'data') dataLines.push(val);
        else if (field === 'event') event = val;
        else if (field === 'id') id = val;
      }
      if (dataLines.length === 0) return null;
      return { event, id, data: dataLines.join('\n') };
    }

    return {
      ok: Boolean(parsed.ok),
      status: Number(parsed.status ?? 0),
      headers,
      body,
      get bodyUsed() {
        return bodyUsed;
      },
      cancel,
      sse,
      async text() {
        if (closed) return '';
        bodyUsed = true;
        closed = true;
        return await g.__host_fetch_read_all(streamId);
      },
      async json() {
        const t = await this.text();
        return JSON.parse(t);
      },
    };
  };

  // Minimal process shim for pure-JS npm libraries that inspect process.env
  if (typeof g.process === 'undefined') {
    g.process = { env: {}, versions: { quickjs: 'ng' }, platform: 'quickjs' };
  }
  if (typeof g.global === 'undefined') {
    g.global = g;
  }

  const hostConfig = JSON.parse(g.__host_config || '{}');
  const commandsDir = String(hostConfig.commandsDir || '');
  const dbPath = String(hostConfig.dbPath || '');

  const normalizeParams = (params) => {
    if (params.length === 1 && Array.isArray(params[0])) return params[0];
    return params;
  };

  // Direct in-process SQLite binding backed by host's single rusqlite::Connection (zero lock contention)
  const db = {
    path: dbPath,
    exec(sql) {
      g.__host_db_exec(String(sql));
    },
    get(sql, ...params) {
      const rows = JSON.parse(g.__host_db_query(String(sql), JSON.stringify(normalizeParams(params))));
      return rows.length > 0 ? rows[0] : undefined;
    },
    all(sql, ...params) {
      return JSON.parse(g.__host_db_query(String(sql), JSON.stringify(normalizeParams(params))));
    },
    run(sql, ...params) {
      return JSON.parse(g.__host_db_run(String(sql), JSON.stringify(normalizeParams(params))));
    },
    transaction(fn) {
      g.__host_db_exec('BEGIN IMMEDIATE');
      try {
        const result = fn(db);
        g.__host_db_exec('COMMIT');
        return result;
      } catch (err) {
        try {
          g.__host_db_exec('ROLLBACK');
        } catch (_) {}
        throw err;
      }
    },
  };

  const callHost = async (method, params) => {
    const raw = await g.__host_rpc(method, JSON.stringify(params ?? {}));
    return JSON.parse(raw);
  };

  // JS string.length is already UTF-16 code unit count (matching Telegram / Matrix entity offsets)
  const utf16Length = (str) => String(str ?? '').length;

  const ctx = {
    db,
    config: hostConfig,
    commandsDir,
    sleep: g.sleep,
    sendBotMessage: (message) => callHost('send_bot_message', { message }),
    editBotMessage: (targetsOrMsg, textOrOpts) => {
      const targets = Array.isArray(targetsOrMsg)
        ? targetsOrMsg
        : targetsOrMsg
          ? [targetsOrMsg]
          : [];
      const opts =
        typeof textOrOpts === 'string'
          ? { text: textOrOpts }
          : textOrOpts && typeof textOrOpts === 'object'
            ? textOrOpts
            : { text: '' };
      return callHost('edit_bot_message', {
        targets,
        text: String(opts.text ?? ''),
        entities: opts.entities ?? null,
        platformMessageExtra: opts.platformMessageExtra ?? null,
        isServiceMessage: opts.isServiceMessage !== undefined ? Boolean(opts.isServiceMessage) : true,
      });
    },
    editMessage: (message) => callHost('edit_message', { message }),
    deleteMessage: (clientName, chatId, messageId) =>
      callHost('delete_message', { clientName, chatId: String(chatId), messageId: String(messageId) }),
    reactToMessage: (message, emoji) => callHost('react_to_message', { message, emoji }),
    getAllReactionsForMessage: (message) => callHost('get_all_reactions_for_message', { message }),
    getBridgedChats: (clientName, chatId) =>
      callHost('get_bridged_chats', { clientName, chatId: String(chatId) }),
    telegram: {
      callApi: (method, payload) => callHost('telegram_call_api', { method, payload: payload ?? {} }),
      fileIdToUrl: (fileId, fileUniqueId, mimeType, gzipped = false) =>
        callHost('telegram_file_id_to_url', {
          fileId,
          fileUniqueId: fileUniqueId ?? null,
          mimeType: mimeType || 'application/octet-stream',
          gzipped: Boolean(gzipped),
        }),
    },
    helpers: {
      utf16Length,
      TELEGRAM_EMOJI: Array.isArray(hostConfig.telegramEmoji) ? hostConfig.telegramEmoji : [],
    },
  };

  // Built-in virtual modules for CommonJS `require()`
  const builtinModules = {
    crypto: {
      createHash(alg) {
        if (String(alg).toLowerCase() !== 'sha256') {
          throw new Error(`Unsupported hash algorithm in embedded QuickJS: ${alg}`);
        }
        let acc = '';
        return {
          update(data) {
            acc += typeof data === 'string' ? data : String(data);
            return this;
          },
          digest(encoding) {
            const hex = g.__host_sha256_hex(acc);
            if (!encoding || String(encoding).toLowerCase() === 'hex') return hex;
            throw new Error(`Unsupported digest encoding: ${encoding}`);
          },
        };
      },
    },
    buffer: { Buffer: g.Buffer },
    path: {
      sep: '/',
      join: (...parts) => parts.filter(Boolean).join('/').replace(/\/+/g, '/'),
      dirname: (p) => {
        const s = String(p).replace(/\/+$/, '');
        const idx = s.lastIndexOf('/');
        return idx <= 0 ? '/' : s.slice(0, idx);
      },
      basename: (p) => {
        const s = String(p).replace(/\/+$/, '');
        const idx = s.lastIndexOf('/');
        return idx === -1 ? s : s.slice(idx + 1);
      },
      extname: (p) => {
        const b = builtinModules.path.basename(p);
        const idx = b.lastIndexOf('.');
        return idx <= 0 ? '' : b.slice(idx);
      },
    },
  };
  builtinModules['node:crypto'] = builtinModules.crypto;
  builtinModules['node:buffer'] = builtinModules.buffer;
  builtinModules['node:path'] = builtinModules.path;

  const cjsCache = Object.create(null);

  function loadCjsFromMeta(meta) {
    if (Object.prototype.hasOwnProperty.call(cjsCache, meta.path)) {
      return cjsCache[meta.path].exports;
    }
    const mod = { exports: {}, filename: meta.path, id: meta.path, loaded: false };
    cjsCache[meta.path] = mod;
    try {
      if (meta.isJson) {
        mod.exports = JSON.parse(meta.content);
      } else {
        const localRequire = makeRequire(meta.dir);
        const fn = new Function('exports', 'require', 'module', '__filename', '__dirname', meta.content);
        fn.call(mod.exports, mod.exports, localRequire, mod, meta.path, meta.dir);
      }
      mod.loaded = true;
      return mod.exports;
    } catch (err) {
      delete cjsCache[meta.path];
      throw err;
    }
  }

  function makeRequire(fromDir) {
    const req = function require(specifier) {
      const spec = String(specifier);
      if (Object.prototype.hasOwnProperty.call(builtinModules, spec)) {
        return builtinModules[spec];
      }
      const raw = g.__host_resolve_read(fromDir, spec);
      if (!raw) {
        throw new Error(`Cannot find module '${spec}' from '${fromDir}'`);
      }
      const meta = JSON.parse(raw);
      return loadCjsFromMeta(meta);
    };
    req.cache = cjsCache;
    return req;
  }

  const modules = [];
  const slashMap = new Map();

  async function loadModuleFile(fileName) {
    const isMjs = /\.mjs$/i.test(fileName);
    const spec = './' + fileName;
    if (isMjs) {
      return await import(spec);
    }
    const raw = g.__host_resolve_read(commandsDir, spec);
    if (!raw) {
      throw new Error(`Command file not readable: ${fileName}`);
    }
    const meta = JSON.parse(raw);
    try {
      return loadCjsFromMeta(meta);
    } catch (err) {
      const msg = String(err && err.message ? err.message : err);
      if (
        err instanceof SyntaxError ||
        msg.includes('import') ||
        msg.includes('export')
      ) {
        return await import(spec);
      }
      throw err;
    }
  }

  async function loadCommands() {
    modules.length = 0;
    slashMap.clear();
    const files = JSON.parse(g.__host_list_commands());
    const metas = [];

    for (const fileName of files) {
      try {
        const imported = await loadModuleFile(fileName);
        const def =
          imported && typeof imported.default === 'object' && imported.default !== null
            ? imported.default
            : null;
        const pick = (key) =>
          imported && imported[key] !== undefined ? imported[key] : def ? def[key] : undefined;

        const baseName = fileName.replace(/\.(c|m)?js$/i, '');
        const name = String(pick('name') || pick('NAME') || baseName).trim();
        if (!name) continue;

        const rawAliases = pick('aliases') ?? pick('ALIASES');
        const aliases = Array.isArray(rawAliases)
          ? rawAliases.map((s) => String(s).trim()).filter(Boolean)
          : [];
        const rawUsage = pick('usage') ?? pick('USAGE');
        const usage = rawUsage !== undefined && rawUsage !== null ? String(rawUsage) : null;

        const schema = pick('schema') ?? pick('SCHEMA');
        if (typeof schema === 'string' && schema.trim()) {
          db.exec(schema);
        } else if (Array.isArray(schema)) {
          for (const sql of schema) {
            if (typeof sql === 'string' && sql.trim()) db.exec(sql);
          }
        }

        const initFn = pick('init');
        if (typeof initFn === 'function') {
          await initFn(ctx);
        }

        const handleSlashCommand =
          typeof pick('handleSlashCommand') === 'function' ? pick('handleSlashCommand') : null;
        const handleAllMessages =
          typeof pick('handleAllMessages') === 'function' ? pick('handleAllMessages') : null;
        const handleMessageFn = pick('handleMessage') ?? pick('handleGeneralMessage');
        const handleMessage = typeof handleMessageFn === 'function' ? handleMessageFn : null;
        const handleUnknownSlash =
          typeof pick('handleUnknownSlash') === 'function' ? pick('handleUnknownSlash') : null;

        const entry = {
          name,
          aliases,
          usage,
          handleSlashCommand,
          handleAllMessages,
          handleMessage,
          handleUnknownSlash,
        };
        modules.push(entry);
        if (handleSlashCommand) {
          slashMap.set(name, entry);
          for (const alias of aliases) {
            if (!slashMap.has(alias)) slashMap.set(alias, entry);
          }
        }
        metas.push({
          name,
          aliases,
          usage,
          hasSlash: Boolean(handleSlashCommand),
          hasAllMessages: Boolean(handleAllMessages),
          hasMessage: Boolean(handleMessage),
          hasUnknownSlash: Boolean(handleUnknownSlash),
        });
      } catch (err) {
        g.__host_log(
          'warn',
          `Failed to load JS command ${fileName}: ${err && err.stack ? err.stack : String(err)}`,
        );
      }
    }
    return JSON.stringify({ commands: metas });
  }

  async function dispatch(method, paramsJson) {
    const params = JSON.parse(paramsJson || '{}');
    switch (method) {
      case 'load':
        return await loadCommands();
      case 'slash': {
        const cmd = String(params.cmd || '');
        const entry = slashMap.get(cmd);
        if (!entry || !entry.handleSlashCommand) {
          return JSON.stringify({ found: false });
        }
        const message = params.message;
        const ret = await entry.handleSlashCommand(ctx, message);
        return JSON.stringify({
          found: true,
          reply: ret === undefined || ret === null ? null : String(ret),
          disableBridging: Boolean(message && message.disableBridging),
        });
      }
      case 'all_messages': {
        const message = params.message;
        for (const entry of modules) {
          if (!entry.handleAllMessages) continue;
          try {
            await entry.handleAllMessages(ctx, message);
          } catch (err) {
            g.__host_log(
              'warn',
              `JS command ${entry.name} handleAllMessages error: ${err && err.stack ? err.stack : String(err)}`,
            );
          }
        }
        return JSON.stringify({ ok: true });
      }
      case 'message': {
        const message = params.message;
        for (const entry of modules) {
          if (!entry.handleMessage) continue;
          try {
            await entry.handleMessage(ctx, message);
          } catch (err) {
            g.__host_log(
              'warn',
              `JS command ${entry.name} handleMessage error: ${err && err.stack ? err.stack : String(err)}`,
            );
          }
        }
        return JSON.stringify({ ok: true });
      }
      case 'unknown_slash': {
        const cmd = String(params.cmd || '');
        const message = params.message;
        for (const entry of modules) {
          if (!entry.handleUnknownSlash) continue;
          try {
            const handled = await entry.handleUnknownSlash(ctx, cmd, message);
            if (handled) return JSON.stringify({ handled: true });
          } catch (err) {
            g.__host_log(
              'warn',
              `JS command ${entry.name} handleUnknownSlash error: ${err && err.stack ? err.stack : String(err)}`,
            );
          }
        }
        return JSON.stringify({ handled: false });
      }
      default:
        throw new Error(`Unknown JS runner method: ${method}`);
    }
  }

  g.__tietie_dispatch = dispatch;
  g.__tietie_start = function startDispatch(callId, method, paramsJson) {
    Promise.resolve()
      .then(() => dispatch(method, paramsJson))
      .then(
        (resStr) => g.__host_finish(callId, true, String(resStr)),
        (err) => {
          const msg =
            err && err.stack
              ? err.stack
              : String(err && err.message ? err.message : err);
          g.__host_finish(callId, false, msg);
        },
      );
  };
})(globalThis);

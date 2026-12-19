import test from 'node:test';
import assert from 'node:assert/strict';
import crypto from 'node:crypto';
import fs from 'node:fs';
import http from 'node:http';
import path from 'node:path';
import { EventEmitter } from 'node:events';

const rootDir = path.resolve(__dirname, '..');
const configPath = path.join(rootDir, 'config.json');
const dbPath = path.join(rootDir, 'database.db');
const createdConfig = !fs.existsSync(configPath);
const createdDb = !fs.existsSync(dbPath);

if (createdConfig) {
  fs.writeFileSync(configPath, fs.readFileSync(path.join(rootDir, 'config.example.json'), 'utf8'));
}

test.after(() => {
  if (createdConfig && fs.existsSync(configPath)) fs.unlinkSync(configPath);
  if (createdDb && fs.existsSync(dbPath)) fs.unlinkSync(dbPath);
});

test('twitter-xchat-crypto: secretbox, Thrift, message/reaction/edit/secretstream/P256 roundtrip', async () => {
  const c = await import('../src/clients/twitter');

  // Secretbox roundtrip + tamper rejection
  const key = crypto.randomBytes(32);
  const nonce = crypto.randomBytes(24);
  const plain = Buffer.from('hello xchat secretbox 世界 🚀');
  const boxed = await c.secretboxEasy(plain, nonce, key);
  const opened = await c.secretboxOpenEasy(boxed, nonce, key);
  assert.deepEqual(opened, plain);
  const tampered = Buffer.from(boxed);
  tampered[0] ^= 0xff;
  assert.equal(await c.secretboxOpenEasy(tampered, nonce, key), null);

  const wrapped = await c.encryptWithSecretBox(plain, key);
  assert.deepEqual(await c.decryptWithSecretBox(wrapped, key), plain);
  assert.equal(await c.decryptWithSecretBox(wrapped.subarray(0, 10), key), null);

  // Thrift roundtrip across types
  const w = new c.ThriftWriter();
  w.writeBoolField(1, true);
  w.writeI16Field(3, 1234);
  w.writeI32Field(4, 987654);
  w.writeI64Field(5, 1234567890123n);
  w.writeStringField(6, 'thrift-ok');
  w.writeStructField(8, (sw) => sw.writeStringField(1, 'nested'));
  w.writeStop();
  const decoded = c.decodeThriftStruct(w.toBuffer());
  assert.equal(decoded.fields[1], true);
  assert.equal(decoded.fields[3], 1234);
  assert.equal(decoded.fields[4], 987654);
  assert.equal(decoded.fields[5], 1234567890123n);
  assert.equal(c.thriftStr(decoded.fields[6]), 'thrift-ok');
  assert.equal(c.thriftStr(decoded.fields[8][1]), 'nested');

  // Key derivations & helpers
  const msgKey = c.deriveMessageKey(key, '100', '200');
  assert.equal(msgKey.length, 32);
  const attId = c.resolveAttachmentId('media-key-1', '100');
  assert.equal(attId, '100');
  assert.equal(c.deriveAttachmentKey(msgKey, attId).length, 32);
  assert.equal(c.fullyQualifyEmoji('❤️'), '❤️');
  assert.equal(c.fullyQualifyEmoji('❤'), '❤️');

  // Plaintext message contents with media + reply
  const encodedMsg = c.encodePlaintextMessageContents(
    'hi there',
    [{
      mediaHashKey: 'mhk1',
      attachmentId: 'att1',
      mediaType: c.XCHAT_MEDIA_TYPE_IMAGE,
      filename: 'a.png',
      width: 100,
      height: 80,
      filesizeBytes: 512,
      plaintextSha256: crypto.createHash('sha256').update('a').digest(),
    }],
    { messageId: 'm0', sequenceId: '10', senderId: '123', text: 'quoted' },
  );
  const decMsg = c.decodePlaintextMessageContents(encodedMsg);
  assert.equal(decMsg.text, 'hi there');
  assert.equal(decMsg.mediaAttachments.length, 1);
  assert.equal(decMsg.mediaAttachments[0].mediaHashKey, 'mhk1');
  assert.equal(decMsg.mediaAttachments[0].width, 100);
  assert.equal(decMsg.replyMessageId, 'm0');

  // Reaction & Edit contents
  const decReact = c.decodeReactionContents(c.encodeReactionContents({ targetSequenceId: 'seq1', emoji: '👍', isRemoval: false }));
  assert.deepEqual(decReact, { targetSequenceId: 'seq1', emoji: '👍', isRemoval: false });
  const decEdit = c.decodeEditContents(c.encodeEditContents({ targetSequenceId: 'seq1', targetMessageId: 'm1', updatedText: 'edited' }));
  assert.deepEqual(decEdit, { targetSequenceId: 'seq1', targetMessageId: 'm1', updatedText: 'edited' });

  // SecretStream multi-chunk roundtrip
  const bigData = crypto.randomBytes(2500);
  const encStream = await c.encryptSecretStream(bigData, msgKey);
  assert.deepEqual(await c.decryptSecretStream(encStream, msgKey), bigData);
  const badStream = Buffer.from(encStream);
  badStream[badStream.length - 1] ^= 1;
  assert.equal(await c.decryptSecretStream(badStream, msgKey), null);

  // Franking + MessageCreateEvent + Signature + P256 import
  const frank = await c.buildFrankingData(encodedMsg, key, 'm1', 'conv1');
  assert.equal(frank.frankingTag.length, 32);
  const ecdsaPair = await crypto.webcrypto.subtle.generateKey({ name: 'ECDSA', namedCurve: 'P-256' }, true, ['sign', 'verify']);
  const pkcs8 = Buffer.from(await crypto.webcrypto.subtle.exportKey('pkcs8', ecdsaPair.privateKey));
  const importedSign = await c.importP256PrivateKey(pkcs8.toString('base64'), 'ECDSA');
  const evtB64 = c.encodeMessageCreateEvent({
    encryptedContents: wrapped,
    conversationKeyVersion: '1',
    frankingTag: frank.frankingTag,
    encryptedNonce: frank.encryptedNonce,
  });
  assert.ok(evtB64.length > 0);
  const sigB64 = await c.signAndEncodeMessageEventSignature({
    messageId: 'm1',
    senderUserId: 'u1',
    conversationId: 'conv1',
    conversationKeyVersion: '1',
    encryptedContents: wrapped,
    publicKeyVersion: '1',
    signingPrivateKey: importedSign,
  });
  assert.ok(sigB64.length > 0);
});

test('twitter-xchat-media: MIME sniffing, image dimension probing, and cache lifecycle', async () => {
  const m = await import('../src/clients/twitter');

  const png = Buffer.alloc(24);
  Buffer.from([0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a]).copy(png, 0);
  png.write('IHDR', 12, 'ascii');
  png.writeUInt32BE(12, 16);
  png.writeUInt32BE(34, 20);
  assert.equal(m.sniffMediaMimeType(png), 'image/png');
  assert.deepEqual(m.probeImageSize(png), { width: 12, height: 34 });

  const gif = Buffer.alloc(14);
  gif.write('GIF89a', 0, 'ascii');
  gif.writeUInt16LE(56, 6);
  gif.writeUInt16LE(78, 8);
  assert.equal(m.sniffMediaMimeType(gif), 'image/gif');
  assert.deepEqual(m.probeImageSize(gif), { width: 56, height: 78 });

  assert.equal(m.sniffMediaMimeType(Buffer.from([0xff, 0xd8, 0xff, 0xe0])), 'image/jpeg');
  assert.equal(m.sniffMediaMimeType(Buffer.from('unknown'), 'doc.pdf'), 'application/pdf');
  assert.equal(m.sniffMediaMimeType(Buffer.from('unknown')), 'application/octet-stream');

  const token = await m.storeXChatMedia(png);
  assert.deepEqual(await m.readXChatMedia(token), png);
  assert.equal(await m.readXChatMedia('../etc/passwd'), null);
  await m.pruneXChatMediaCache(-1);
  assert.equal(await m.readXChatMedia(token), null);
});

test('clients bridging: prefix UTF-16 offset + DefaultClientSet bridgeMessage/edit/reaction', async () => {
  const { DefaultClientSet, prependMessageBridgingPrefix, applyMessageBridgingPrefix } = await import('../src/clients');
  const bridgeDb = await import('../src/database/bridge');
  await bridgeDb.init();

  const msg: any = { text: 'hello', entities: [{ type: 'bold', offset: 0, length: 5 }] };
  prependMessageBridgingPrefix(msg, '🚀 ');
  applyMessageBridgingPrefix(msg);
  assert.equal(msg.text, '🚀 hello');
  assert.equal(msg.entities[0].offset, 3);

  await bridgeDb.registerUnidirectionalBridge('mockA', 'chat1', 'mockB', 'chat2');
  const set = new DefaultClientSet();
  const sent: any[] = [];
  const edited: any[] = [];
  const reacted: any[] = [];

  class StubClient extends EventEmitter {
    async start() {}
    async stop() {}
    async sendMessage(m: any) {
      sent.push(m);
      return { ...m, userId: 'bot', messageId: 'b-' + sent.length };
    }
    async editMessage(m: any) { edited.push(m); }
    async applyReaction(r: any) { reacted.push(r); }
  }
  set.clients.set('mockA', new StubClient() as any);
  set.clients.set('mockB', new StubClient() as any);

  const bridged = await set.bridgeMessage({
    clientName: 'mockA',
    chatId: 'chat1',
    userId: 'u1',
    userDisplayName: 'Alice',
    messageId: 'a-1',
    text: 'ping',
  });
  assert.equal(bridged.length, 1);
  assert.equal(sent[0].chatId, 'chat2');
  assert.equal(set.convertRecentMessageId('mockA', 'chat1', 'a-1', 'mockB', 'chat2')?.[0], 'b-1');

  await set.bridgeEditedMessage({
    clientName: 'mockA',
    chatId: 'chat1',
    userId: 'u1',
    messageId: 'a-1',
    text: 'ping-edited',
  });
  assert.equal(edited.length, 1);
  assert.equal(edited[0].messageId, 'b-1');

  await set.bridgeReaction({
    clientName: 'mockA',
    chatId: 'chat1',
    messageId: 'a-1',
    reaction: '🔥',
    userId: 'u1',
  });
  assert.equal(reacted.length, 1);
  assert.equal(reacted[0].messageId, 'b-1');

  await bridgeDb.removeUnidirectionalBridge('mockA', 'chat1');
});

test('log-sink: secret redaction and real HTTP forwarding to Telegram API', async () => {
  const { collectConfigSecrets, installLogSink } = await import('../src/utils/log-sink');

  const secrets = collectConfigSecrets({ telegram: { token: '123456:ABCDEF_secret_token_value_12345' }, nested: { authToken: 'supersecret1234' } });
  assert.ok(secrets.includes('123456:ABCDEF_secret_token_value_12345'));
  assert.ok(secrets.includes('supersecret1234'));

  const received: any[] = [];
  const srv = http.createServer((req, res) => {
    let body = '';
    req.on('data', (c) => (body += c));
    req.on('end', () => {
      received.push(JSON.parse(body));
      res.writeHead(200, { 'content-type': 'application/json' });
      res.end('{"ok":true}');
    });
  });
  await new Promise<void>((r) => srv.listen(0, '127.0.0.1', r));
  const port = (srv.address() as any).port;

  const sink = installLogSink({
    token: '999999:ABCDEFGHIJKLMNOPQRSTUVWXYZ123456',
    chatId: '42',
    level: 'warn',
    secrets: ['my-secret-value'],
    flushIntervalMs: 50,
    apiRoot: `http://127.0.0.1:${port}`,
  });
  try {
    console.warn('boom with my-secret-value and 123456:ABCDEFGHIJKLMNOPQRSTUVWXYZ123456');
    await sink.flush();
    assert.equal(received.length, 1);
    assert.equal(received[0].chat_id, '42');
    assert.ok(!received[0].text.includes('my-secret-value'));
    assert.ok(!received[0].text.includes('ABCDEFGHIJKLMNOPQRSTUVWXYZ123456'));
  } finally {
    sink.uninstall();
    srv.close();
  }
});

test('database modules: real SQLite roundtrip for foods, drinks, autoreact, paren, repeat', async () => {
  const foods = await import('../src/database/foods');
  const drinks = await import('../src/database/drinks');
  const autoreact = await import('../src/database/autoreact');
  const paren = await import('../src/database/paren');
  const repeat = await import('../src/database/repeat');

  await Promise.all([foods.init(), drinks.init(), autoreact.init(), paren.init(), repeat.init()]);

  await foods.setMyFoods(['ramen'], 't-chat', 'u1');
  assert.ok((await foods.getMyFoods('t-chat', 'u1')).some((f: any) => f.name === 'ramen' || f === 'ramen'));

  await drinks.addDrink(['tea'], 't-chat');
  assert.ok((await drinks.checkDrinks(['tea'], 't-chat')).length > 0);

  await autoreact.setAutoReact('t-client', 't-chat', 'kw', '👍');
  assert.equal((await autoreact.getAutoReact('t-client', 't-chat')).find((r: any) => r.keyword === 'kw')?.emoji_name, '👍');
  await autoreact.deleteAutoReact('t-client', 't-chat', 'kw');

  await paren.setParenEnabled('t-client', 't-chat', true);
  assert.equal(await paren.isParenEnabled('t-client', 't-chat'), true);

  await repeat.setRepeatEnabled('t-client', 't-chat', true);
  assert.equal(await repeat.isRepeatEnabled('t-client', 't-chat'), true);

  const tietie = await import('../src/database/tietie');
  const autodel = await import('../src/database/autodel');
  const discordDb = await import('../src/database/discord');
  const shorturl = await import('../src/database/shorturl');
  const tgfile = await import('../src/database/tgfile');
  await Promise.all([tietie.init(), autodel.init(), discordDb.init(), shorturl.init(), tgfile.init()]);

  assert.equal(await tietie.isTietieEnabled('t-client', 't-new'), true);
  await tietie.setTietieEnabled('t-client', 't-new', false);
  assert.equal(await tietie.isTietieEnabled('t-client', 't-new'), false);

  assert.equal(await autodel.isAutodelEnabled('u-1'), false);
  await autodel.setAutodelEnabled('u-1', true);
  assert.equal(await autodel.isAutodelEnabled('u-1'), true);

  assert.equal(await discordDb.isDiscordWebhookEnabled('ch-1'), true);
  await discordDb.setDiscordWebhookEnabled('ch-1', false);
  assert.equal(await discordDb.isDiscordWebhookEnabled('ch-1'), false);

  const short = await shorturl.createShortUrl('https://example.org/abc');
  const shortId = short.split('/s/')[1];
  assert.equal(await shorturl.getOriginalUrl(shortId), 'https://example.org/abc');

  await tgfile.setTelegramFileId('uniq-1', 'file-v1');
  await tgfile.setTelegramFileId('uniq-1', 'file-v2');
  assert.equal(await tgfile.getTelegramFileId('uniq-1'), 'file-v2');
});

test('shared abstractions: renderEntities, ReactionStack, discord helpers, and expand command', async () => {
  const { renderEntities, ReactionStack } = await import('../src/clients/base');
  const { convertDiscordMessage, extractDiscordMedia } = await import('../src/clients/discord');
  const expandCmd = await import('../src/commands/expand');

  const html = renderEntities(
    [{ type: 'bold', offset: 0, length: 2 }, { type: 'link', offset: 3, length: 4, url: 'https://x.com' }],
    'hi\nlink',
    (s) => s.replace(/&/g, '&amp;'),
    (e, isOpen) => {
      const tag = ({ bold: 'strong', link: 'a', newline: 'br' } as any)[e.type] || e.type;
      return isOpen ? `<${tag}${e.url ? ` href="${e.url}"` : ''}>` : `</${tag}>`;
    },
    true,
  );
  assert.equal(html, '<strong>hi</strong>\n<br><a href="https://x.com">link</a>');

  const stack = new ReactionStack();
  stack.push('k', '👍');
  stack.push('k', '🔥');
  assert.equal(stack.remove('k', '🔥'), '👍');
  assert.equal(stack.remove('k', '👍'), undefined);

  assert.equal(convertDiscordMessage('\\:fire:'), '🔥');
  assert.deepEqual(extractDiscordMedia([{ url: 'https://a/1.png', content_type: 'image/png', size: 10 }]), {
    type: 'photo', url: 'https://a/1.png', mimeType: 'image/png', size: 10,
  });

  const expanded = await expandCmd.handleSlashCommand({ text: '/expand a{b,c{d,e}}f' } as any);
  assert.equal(expanded, 'abf\nacdf\nacef');

  // ReactionStack timer refresh keeps newer reaction alive past earlier TTL
  const timedStack = new ReactionStack();
  timedStack.push('t1', '👍', 40);
  await new Promise((r) => setTimeout(r, 25));
  timedStack.push('t1', '🔥', 80);
  await new Promise((r) => setTimeout(r, 25));
  assert.equal(timedStack.remove('t1', '🔥'), '👍');

  // createToggleTable rejects unsafe SQL identifiers
  const { createToggleTable } = await import('../src/database');
  assert.throws(() => createToggleTable('bad; DROP TABLE users', [['chat_id', 'TEXT']]), /Invalid SQL toggle table/);
  assert.throws(() => createToggleTable('ok_table', [['bad col', 'TEXT']]), /Invalid SQL toggle table/);
  assert.throws(() => createToggleTable('ok_table', [['chat_id', 'VARCHAR(10);--']]), /Invalid SQL toggle table/);
});

test('TwitterGroupClient: incoming decrypt/edit/reaction and outgoing sendMessage over local HTTP', async () => {
  const { TwitterGroupClient } = await import('../src/clients/twitter');
  const c = await import('../src/clients/twitter');
  const { fetch: undiciFetch } = await import('undici');

  const convKey = crypto.randomBytes(32);
  const ecdsa = await crypto.webcrypto.subtle.generateKey({ name: 'ECDSA', namedCurve: 'P-256' }, true, ['sign', 'verify']);
  const pkcs8B64 = Buffer.from(await crypto.webcrypto.subtle.exportKey('pkcs8', ecdsa.privateKey)).toString('base64');

  const encodeEvent = (p: { seq: string; msgId: string; senderId: string; convId: string; encrypted: Buffer }) =>
    new c.ThriftWriter()
      .writeStringField(1, p.seq)
      .writeStringField(2, p.msgId)
      .writeStringField(3, p.senderId)
      .writeStringField(4, p.convId)
      .writeStringField(6, String(Date.now()))
      .writeStructField(7, (pl) =>
        pl.writeStructField(1, (mc) =>
          mc.writeBinaryField(100, p.encrypted).writeStringField(101, 'v1').writeI16Field(112, 1),
        ),
      )
      .writeStop()
      .toBuffer()
      .toString('base64');

  const msgPlain = c.encodePlaintextMessageContents('hello from X');
  const msgEnc = await c.encryptWithSecretBox(msgPlain, c.deriveMessageKey(convKey, '200', 'm-in-1'));
  const editPlain = c.encodeEditContents({ targetSequenceId: '1001', targetMessageId: 'm-in-1', updatedText: 'edited from X' });
  const editEnc = await c.encryptWithSecretBox(editPlain, c.deriveMessageKey(convKey, '200', 'm-edit-1'));
  const reactPlain = c.encodeReactionContents({ targetSequenceId: '1001', emoji: '👍', isRemoval: false });
  const reactEnc = await c.encryptWithSecretBox(reactPlain, c.deriveMessageKey(convKey, '200', 'm-react-1'));

  let pollCount = 0;
  const postedMutations: any[] = [];
  const srv = http.createServer((req, res) => {
    let body = '';
    req.on('data', (ch) => (body += ch));
    req.on('end', () => {
      res.writeHead(200, { 'content-type': 'application/json' });
      if (req.url?.includes('GetInitialXChatPageQuery')) {
        pollCount++;
        if (pollCount === 1) {
          res.end(JSON.stringify({
            data: {
              get_initial_chat_page: {
                max_user_sequence_id: '1000',
                items: [{
                  conversation_detail: {
                    conversation_id: 'g123',
                    __typename: 'XChatGroupConversationDetail',
                    participants_results: [
                      { rest_id: '100', result: { rest_id: '100', core: { screen_name: 'botuser', name: 'Bot' } } },
                      { rest_id: '200', result: { rest_id: '200', core: { screen_name: 'alice', name: 'Alice' } } },
                    ],
                  },
                  latest_message_events: [],
                }],
              },
            },
          }));
        } else {
          res.end(JSON.stringify({
            data: {
              get_initial_chat_page: {
                max_user_sequence_id: '1003',
                encoded_message_events: [
                  encodeEvent({ seq: '1001', msgId: 'm-in-1', senderId: '200', convId: 'g123', encrypted: msgEnc }),
                  encodeEvent({ seq: '1002', msgId: 'm-edit-1', senderId: '200', convId: 'g123', encrypted: editEnc }),
                  encodeEvent({ seq: '1003', msgId: 'm-react-1', senderId: '200', convId: 'g123', encrypted: reactEnc }),
                ],
              },
            },
          }));
        }
        return;
      }
      postedMutations.push(JSON.parse(body));
      res.end(JSON.stringify({ data: { xchat_send_create_message_event: {} } }));
    });
  });
  await new Promise<void>((r) => srv.listen(0, '127.0.0.1', r));
  const port = (srv.address() as any).port;

  const client = new TwitterGroupClient({
    config: {
      username: 'botuser',
      authToken: 'tok',
      ct0: 'csrf',
      signingPrivateKey: pkcs8B64,
      publicKeyVersion: '1',
      conversationKeys: { g123: { key: convKey.toString('hex'), version: 'v1' } },
      pollIntervalMs: 60_000,
    },
    fetchImpl: (input, init) => {
      const target = input.replace(/^https:\/\/[^/]+/, `http://127.0.0.1:${port}`);
      return undiciFetch(target, init);
    },
  });

  const receivedMsgs: any[] = [];
  const receivedEdits: any[] = [];
  const receivedReacts: any[] = [];
  client.on('message', (m) => receivedMsgs.push(m));
  client.on('edit-message', (m) => receivedEdits.push(m));
  client.on('reaction', (r) => receivedReacts.push(r));

  try {
    await client.start();
    await client.pollOnce();
    assert.equal(receivedMsgs.length, 1);
    assert.equal(receivedMsgs[0].text, 'hello from X');
    assert.equal(receivedEdits.length, 1);
    assert.equal(receivedEdits[0].text, 'edited from X');
    assert.equal(receivedReacts.length, 1);
    assert.equal(receivedReacts[0].reaction, '👍');

    const sent = await client.sendMessage({ clientName: 'twitter', chatId: 'g123', text: 'reply back' });
    assert.equal(sent.text, 'reply back');
    assert.equal(postedMutations.length, 1);
  } finally {
    await client.stop();
    srv.close();
  }
});

test('DiscordUserBotClient: gateway READY, MESSAGE_CREATE, spam-mode bot-message event, and REST sendMessage', async () => {
  const { DiscordUserBotClient } = await import('../src/clients/discord');
  const { fetch: undiciFetch } = await import('undici');

  const restCalls: { method: string; url: string; body: any }[] = [];
  const srv = http.createServer((req, res) => {
    let body = '';
    req.on('data', (ch) => (body += ch));
    req.on('end', () => {
      restCalls.push({ method: req.method!, url: req.url!, body: body ? JSON.parse(body) : null });
      res.writeHead(200, { 'content-type': 'application/json' });
      res.end(JSON.stringify({
        id: 'd-sent-1',
        channel_id: 'ch1',
        content: body ? JSON.parse(body).content : '',
        author: { id: 'self1', username: 'bot' },
        attachments: [],
        timestamp: new Date().toISOString(),
      }));
    });
  });
  await new Promise<void>((r) => srv.listen(0, '127.0.0.1', r));
  const port = (srv.address() as any).port;

  let socketListeners: Record<string, ((e: any) => void)[]> = {};
  const fakeWs = {
    readyState: 1,
    addEventListener(ev: string, fn: (e: any) => void) { (socketListeners[ev] ??= []).push(fn); },
    send() {},
    close() {},
  };
  const emitWs = (payload: any) => {
    for (const fn of socketListeners.message ?? []) fn({ data: JSON.stringify(payload) });
  };

  const client = new DiscordUserBotClient({
    token: 'disc-tok',
    username: 'bot',
    buildNumber: 697750,
    fetchImpl: (input, init) => undiciFetch(input.replace(/^https:\/\/discord\.com/, `http://127.0.0.1:${port}`), init),
    createWebSocket: () => fakeWs,
  });

  const msgs: any[] = [];
  const botMsgs: any[] = [];
  client.on('message', (m) => msgs.push(m));
  client.on('bot-message', (m) => botMsgs.push(m));

  try {
    const startPromise = client.start();
    await new Promise((r) => setTimeout(r, 10));
    emitWs({ op: 10, d: { heartbeat_interval: 60_000 } });
    emitWs({ op: 0, t: 'READY', s: 1, d: { user: { id: 'self1', username: 'bot' }, session_id: 's1', guilds: [] } });
    await startPromise;

    for (let i = 0; i < 12; i++) {
      emitWs({
        op: 0, t: 'MESSAGE_CREATE', s: i + 2,
        d: { id: `m-${i}`, channel_id: 'ch1', content: `msg ${i}`, author: { id: 'u2', username: 'bob' }, attachments: [], timestamp: new Date().toISOString() },
      });
    }
    assert.equal(msgs.length, 10);
    assert.equal(botMsgs.length, 1);
    assert.ok(botMsgs[0].text.includes('防水模式'));

    const sent = await client.sendMessage({ clientName: 'discord', chatId: 'ch1', text: 'hi discord' });
    assert.equal(sent.messageId, 'd-sent-1');
    assert.equal(restCalls.length, 1);
  } finally {
    await client.stop();
    srv.close();
  }
});

test('HTTP routes: shorturl 404/302 and twitter-file 200/404 with nosniff', async () => {
  const shorturlDb = await import('../src/database/shorturl');
  const shorturlRoute = (await import('../src/server/routes/shorturl')).default;
  const twitterFileRoute = (await import('../src/server/routes/twitter-file')).default;
  const media = await import('../src/clients/twitter');

  await shorturlDb.init();
  const short = await shorturlDb.createShortUrl('https://example.com/target');
  const shortId = short.split('/s/')[1];

  const png = Buffer.alloc(24);
  Buffer.from([0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a]).copy(png, 0);
  const token = await media.storeXChatMedia(png);

  const srv = http.createServer(async (req, res) => {
    const pathname = req.url?.split(/[?#]/)[0] ?? '';
    if (/^\/s\/(.+)$/.test(pathname)) return await shorturlRoute(req, res);
    if (/^\/xmedia\/([a-f0-9]+)(?:\.[\w-]+)?$/.test(pathname)) return await twitterFileRoute(req, res);
    res.writeHead(404).end();
  });
  await new Promise<void>((r) => srv.listen(0, '127.0.0.1', r));
  const port = (srv.address() as any).port;

  try {
    const r404 = await fetch(`http://127.0.0.1:${port}/s/nonexistent`, { redirect: 'manual' });
    assert.equal(r404.status, 404);
    const r302 = await fetch(`http://127.0.0.1:${port}/s/${shortId}`, { redirect: 'manual' });
    assert.equal(r302.status, 302);
    assert.equal(r302.headers.get('location'), 'https://example.com/target');

    const m200 = await fetch(`http://127.0.0.1:${port}/xmedia/${token}.png`);
    assert.equal(m200.status, 200);
    assert.equal(m200.headers.get('content-type'), 'image/png');
    assert.equal(m200.headers.get('x-content-type-options'), 'nosniff');
    assert.deepEqual(Buffer.from(await m200.arrayBuffer()), png);

    const m404 = await fetch(`http://127.0.0.1:${port}/xmedia/00000000000000000000000000000000.png`);
    assert.equal(m404.status, 404);
  } finally {
    await media.pruneXChatMediaCache(-1);
    srv.close();
  }
});

test('TwitterGroupClient: outgoing URL entities, UrlAttachment preview hydration/upload, and PostAttachment', async () => {
  const { TwitterGroupClient } = await import('../src/clients/twitter');
  const c = await import('../src/clients/twitter');
  const { fetch: undiciFetch } = await import('undici');

  // Verify UTF-16 entity offsets with surrogate-pair emoji, CJK punctuation, and CJK URL paths
  const entities = c.extractUrlEntities('🎉 check (https://example.com/a(b))。');
  assert.equal(entities.length, 1);
  assert.equal(entities[0].url, 'https://example.com/a(b)');
  assert.equal(entities[0].start, 10);
  assert.equal(entities[0].end, 34);

  const cjkSplit = c.extractUrlEntities('看https://example.com/path，挺好的 https://zh.wikipedia.org/wiki/贴贴。');
  assert.deepEqual(
    cjkSplit.map((e) => ({ url: e.url, start: e.start, end: e.end })),
    [
      { url: 'https://example.com/path', start: 1, end: 25 },
      { url: 'https://zh.wikipedia.org/wiki/贴贴', start: 30, end: 62 },
    ],
  );

  // Verify edit contents carry URL RichTextEntity in field 3
  const editedWithUrl = c.encodeEditContents({ targetSequenceId: '1', updatedText: 'go https://example.com/edit' });
  const editedStruct = c.decodeThriftStruct(editedWithUrl).fields[1][4];
  assert.equal(editedStruct[3].length, 1);
  assert.equal(editedStruct[3][0][1], 3);
  assert.equal(editedStruct[3][0][2], 27);

  // Verify SSRF host/IP checks do not false-positive on fc*/fd* domains while blocking private ranges
  for (const okHost of ['fc2.com', 'fda.gov', 'fdroid.org', '8.8.8.8', '2606:4700:4700::1111']) {
    assert.equal(c.isPrivateOrLocalHost(okHost), false, `expected ${okHost} to be allowed`);
  }
  for (const blocked of ['localhost', 'a.localhost', 'box.local', 'svc.internal', '127.0.0.1', '10.0.0.1', '100.64.0.1', '169.254.169.254', '172.16.0.1', '192.168.1.1', '::1', 'fc00::1', 'fd12:3456::1', 'fe80::1', '::ffff:127.0.0.1', '::ffff:7f00:1']) {
    assert.equal(c.isPrivateOrLocalHost(blocked), true, `expected ${blocked} to be blocked`);
  }

  // Build minimal valid 2x3 PNG for banner & favicon
  const png = Buffer.alloc(24);
  Buffer.from([0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x48, 0x44, 0x52]).copy(png, 0);
  png.writeUInt32BE(2, 16);
  png.writeUInt32BE(3, 20);

  const convKey = crypto.randomBytes(32);
  const ecdsa = await crypto.webcrypto.subtle.generateKey({ name: 'ECDSA', namedCurve: 'P-256' }, true, ['sign', 'verify']);
  const signingKey = Buffer.from(await crypto.webcrypto.subtle.exportKey('pkcs8', ecdsa.privateKey)).toString('base64');

  const postedMessages: any[] = [];
  const uploadedParts = new Map<string, Buffer[]>();
  let uploadSeq = 0;

  const srv = http.createServer((req, res) => {
    const chunks: Buffer[] = [];
    req.on('data', (ch) => chunks.push(Buffer.from(ch)));
    req.on('end', () => {
      const rawBody = Buffer.concat(chunks);
      const url = req.url ?? '';
      if (url === '/rikumi/tietie-bot/pull/21') {
        res.writeHead(200, { 'content-type': 'text/html; charset=utf-8' });
        res.end('<html><head><meta property="og:title" content="PR #21 · tietie-bot"><meta property="og:image" content="/og.png"><link rel="icon" href="/fav.png"></head></html>');
        return;
      }
      if (url === '/og.png' || url === '/fav.png') {
        res.writeHead(200, { 'content-type': 'image/png' });
        res.end(png);
        return;
      }
      if (url === '/large-page') {
        const head = '<html><head><meta property="og:title" content="Large Page Title"><link rel="Shortcut Icon" href="/fav.png"></head><body>';
        const padding = 'x'.repeat(600 * 1024);
        const body = `${head}${padding}</body></html>`;
        res.writeHead(200, { 'content-type': 'text/html; charset=utf-8', 'content-length': String(Buffer.byteLength(body)) });
        res.end(body);
        return;
      }
      if (url === '/broken-page') {
        res.writeHead(500);
        res.end('server error');
        return;
      }
      if (url.includes('/i/ton/data/upload')) {
        const m = /hash=([^&]+)/.exec(url);
        if (m) {
          const arr = uploadedParts.get(m[1]) ?? [];
          arr.push(rawBody);
          uploadedParts.set(m[1], arr);
        }
        res.writeHead(200);
        res.end();
        return;
      }
      res.writeHead(200, { 'content-type': 'application/json' });
      if (url.includes('GetInitialXChatPageQuery')) {
        res.end(JSON.stringify({
          data: {
            get_initial_chat_page: {
              max_user_sequence_id: '1000',
              items: [{
                conversation_detail: {
                  conversation_id: 'g123',
                  __typename: 'XChatGroupConversationDetail',
                  participants_results: [{ rest_id: '100', result: { rest_id: '100', core: { screen_name: 'botuser', name: 'Bot' } } }],
                },
                latest_message_events: [],
              }],
            },
          },
        }));
        return;
      }
      const parsed = JSON.parse(rawBody.toString('utf8'));
      if (url.includes('InitializeXChatMediaUploadMutation')) {
        uploadSeq += 1;
        const hashKey = `mediahash_${uploadSeq}`;
        res.end(JSON.stringify({
          data: {
            xchat_initialize_media_upload: {
              resume_upload_url: `/upload?hash=${hashKey}`,
              media_hash_key: hashKey,
              resume_id: `res_${uploadSeq}`,
            },
          },
        }));
        return;
      }
      if (url.includes('FinalizeXChatMediaUploadMutation')) {
        res.end(JSON.stringify({ data: { xchat_finalize_media_upload: {} } }));
        return;
      }
      postedMessages.push(typeof parsed.variables === 'string' ? JSON.parse(parsed.variables) : parsed.variables);
      res.end(JSON.stringify({ data: { xchat_send_create_message_event: {} } }));
    });
  });
  await new Promise<void>((r) => srv.listen(0, '127.0.0.1', r));
  const port = (srv.address() as any).port;

  const client = new TwitterGroupClient({
    config: {
      username: 'botuser',
      authToken: 'tok',
      ct0: 'csrf',
      signingPrivateKey: signingKey,
      publicKeyVersion: '1',
      conversationKeys: { g123: { key: convKey.toString('hex'), version: 'v1' } },
      pollIntervalMs: 60_000,
    },
    fetchImpl: (input, init) => {
      const target = input.replace(/^https:\/\/[^/]+/, `http://127.0.0.1:${port}`);
      return undiciFetch(target, init);
    },
  });

  const decryptSent = async (vars: any) => {
    const mce = c.decodeThriftStruct(Buffer.from(vars.encoded_message_create_event, 'base64')).fields;
    const msgKey = c.deriveMessageKey(convKey, '100', vars.message_id);
    const plain = await c.decryptWithSecretBox(mce[100], msgKey);
    assert.ok(plain, 'should decrypt outgoing message');
    const holder = c.decodeThriftStruct(plain).fields;
    return { inner: holder[1][1], decoded: c.decodePlaintextMessageContents(plain), msgKey };
  };

  try {
    await client.start();

    // 1. Bridged GitHub URL -> RichTextEntity + hydrated UrlAttachment with encrypted banner & favicon
    await client.sendMessage({
      clientName: 'twitter',
      chatId: 'g123',
      text: 'https://github.com/rikumi/tietie-bot/pull/21',
      bridgedMessage: { userDisplayName: 'IceCode New' } as any,
    });
    assert.equal(postedMessages.length, 1);
    const first = await decryptSent(postedMessages[0]);
    assert.equal(first.decoded.text, 'IceCode New: https://github.com/rikumi/tietie-bot/pull/21');
    assert.deepEqual(first.decoded.links, ['https://github.com/rikumi/tietie-bot/pull/21']);
    assert.equal(first.inner[2].length, 1);
    assert.equal(first.inner[2][0][1], 'IceCode New: '.length);
    assert.equal(first.inner[2][0][2], 'IceCode New: https://github.com/rikumi/tietie-bot/pull/21'.length);
    const urlAtt = first.inner[3][0][3];
    assert.equal(c.thriftStr(urlAtt[1]), 'https://github.com/rikumi/tietie-bot/pull/21');
    assert.equal(c.thriftStr(urlAtt[4]), 'PR #21 · tietie-bot');
    assert.equal(c.thriftStr(urlAtt[5]), postedMessages[0].message_id);
    const bannerHash = c.thriftStr(urlAtt[2][1]);
    const faviconHash = c.thriftStr(urlAtt[3][1]);
    assert.ok(bannerHash && faviconHash);
    const decryptedBanner = await c.decryptSecretStream(
      Buffer.concat(uploadedParts.get(bannerHash)!),
      c.deriveAttachmentKey(first.msgKey, postedMessages[0].message_id),
    );
    assert.deepEqual(decryptedBanner, png);

    // 2. X/Twitter post URL -> RichTextEntity + PostAttachment (no HTML fetch)
    await client.sendMessage({
      clientName: 'twitter',
      chatId: 'g123',
      text: 'look https://x.com/rikumi/status/1900000000000000001',
    });
    assert.equal(postedMessages.length, 2);
    const second = await decryptSent(postedMessages[1]);
    const postAtt = second.inner[3][0][2];
    assert.equal(c.thriftStr(postAtt[1]), '1900000000000000001');
    assert.equal(c.thriftStr(postAtt[2]), 'https://x.com/rikumi/status/1900000000000000001');
    assert.equal(c.thriftStr(postAtt[3]), postedMessages[1].message_id);

    // 3. Broken external page -> still sends UrlAttachment with URL + clickable entity
    await client.sendMessage({
      clientName: 'twitter',
      chatId: 'g123',
      text: 'https://example.com/broken-page',
    });
    assert.equal(postedMessages.length, 3);
    const third = await decryptSent(postedMessages[2]);
    assert.equal(third.inner[2].length, 1);
    assert.equal(c.thriftStr(third.inner[3][0][3][1]), 'https://example.com/broken-page');
    assert.equal(third.inner[3][0][3][4], undefined);

    // 4. Large (>512KB) HTML page -> truncates safely and still hydrates title + case-insensitive favicon
    await client.sendMessage({
      clientName: 'twitter',
      chatId: 'g123',
      text: 'https://example.com/large-page',
    });
    assert.equal(postedMessages.length, 4);
    const fourth = await decryptSent(postedMessages[3]);
    const largeAtt = fourth.inner[3][0][3];
    assert.equal(c.thriftStr(largeAtt[4]), 'Large Page Title');
    assert.ok(c.thriftStr(largeAtt[3][1]));
  } finally {
    await client.stop();
    srv.close();
  }
});

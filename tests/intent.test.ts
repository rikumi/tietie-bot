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

  await bridgeDb.registerBridge('mockA', 'chat1', 'mockB', 'chat2');
  await bridgeDb.registerBridge('mockB', 'chat2', 'mockC', 'chat3');
  const set = new DefaultClientSet();
  const sent: any[] = [];
  const edited: any[] = [];
  const reacted: any[] = [];

  class StubClient extends EventEmitter {
    async start() {}
    async stop() {}
    async sendMessage(m: any) {
      sent.push(m);
      return { ...m, userId: 'bot', messageId: `${m.clientName}-msg-${sent.length}` };
    }
    async editMessage(m: any) { edited.push(m); }
    async applyReaction(r: any) { reacted.push(r); }
  }
  set.clients.set('mockA', new StubClient() as any);
  set.clients.set('mockB', new StubClient() as any);
  set.clients.set('mockC', new StubClient() as any);

  const bridged = await set.bridgeMessage({
    clientName: 'mockA',
    chatId: 'chat1',
    userId: 'u1',
    userDisplayName: 'Alice',
    messageId: 'a-1',
    text: 'ping',
  });
  assert.equal(bridged.length, 2);
  const bId = set.convertRecentMessageId('mockA', 'chat1', 'a-1', 'mockB', 'chat2')?.[0];
  const cId = set.convertRecentMessageId('mockA', 'chat1', 'a-1', 'mockC', 'chat3')?.[0];
  assert.ok(bId && cId);
  // Transitive message group: B can resolve C's copy directly without going through A
  assert.equal(set.convertRecentMessageId('mockB', 'chat2', bId!, 'mockC', 'chat3')?.[0], cId);

  await set.bridgeEditedMessage({
    clientName: 'mockA',
    chatId: 'chat1',
    userId: 'u1',
    messageId: 'a-1',
    text: 'ping-edited',
  });
  assert.equal(edited.length, 2);

  await set.bridgeReaction({
    clientName: 'mockB',
    chatId: 'chat2',
    messageId: bId!,
    reaction: '🔥',
    userId: 'u2',
  });
  assert.equal(reacted.length, 2);
  assert.ok(reacted.some((r) => r.chatId === 'chat1' && r.messageId === 'a-1'));
  assert.ok(reacted.some((r) => r.chatId === 'chat3' && r.messageId === cId));
  assert.equal((await set.getAllReactionsForMessage({ clientName: 'mockC', chatId: 'chat3', messageId: cId! } as any)).length, 1);

  await bridgeDb.removeBridge('mockA', 'chat1');
  await bridgeDb.removeBridge('mockB', 'chat2');
  await bridgeDb.removeBridge('mockC', 'chat3');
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

test('TwitterGroupClient: recovers from initial HTTP 403 and retries once when ct0 rotates', async () => {
  const { TwitterGroupClient } = await import('../src/clients/twitter');
  const { fetch: undiciFetch } = await import('undici');

  const convKey = crypto.randomBytes(32);
  const ecdsa = await crypto.webcrypto.subtle.generateKey({ name: 'ECDSA', namedCurve: 'P-256' }, true, ['sign', 'verify']);
  const signingKey = Buffer.from(await crypto.webcrypto.subtle.exportKey('pkcs8', ecdsa.privateKey)).toString('base64');

  let stage = 0;
  const seenCsrf: string[] = [];
  const srv = http.createServer((req, res) => {
    let body = '';
    req.on('data', (ch) => (body += ch));
    req.on('end', () => {
      seenCsrf.push(String(req.headers['x-csrf-token'] ?? ''));
      if (req.url?.includes('GetInitialXChatPageQuery')) {
        stage += 1;
        if (stage === 1) {
          res.writeHead(403, { 'content-type': 'application/json' });
          res.end(JSON.stringify({ errors: [{ code: 326, message: 'temporarily locked' }] }));
          return;
        }
        if (stage === 2) {
          res.writeHead(403, {
            'content-type': 'application/json',
            'set-cookie': 'ct0=rotated-csrf-token; Path=/; Secure',
          });
          res.end(JSON.stringify({ errors: [{ code: 353, message: 'csrf mismatch' }] }));
          return;
        }
        res.writeHead(200, { 'content-type': 'application/json' });
        res.end(JSON.stringify({
          data: {
            get_initial_chat_page: {
              max_user_sequence_id: '2000',
              items: [{
                conversation_detail: {
                  conversation_id: 'g999',
                  __typename: 'XChatGroupConversationDetail',
                  participants_results: [
                    { rest_id: '100', result: { rest_id: '100', core: { screen_name: 'botuser', name: 'Bot' } } },
                  ],
                },
                latest_message_events: [],
              }],
            },
          },
        }));
        return;
      }
      res.writeHead(200, { 'content-type': 'application/json' });
      res.end(JSON.stringify({ data: { xchat_send_create_message_event: {} } }));
    });
  });
  await new Promise<void>((r) => srv.listen(0, '127.0.0.1', r));
  const port = (srv.address() as any).port;

  const client = new TwitterGroupClient({
    config: {
      username: 'botuser',
      authToken: 'tok',
      ct0: 'initial-csrf',
      signingPrivateKey: signingKey,
      publicKeyVersion: '1',
      conversationKeys: { g999: { key: convKey.toString('hex'), version: 'v1' } },
      pollIntervalMs: 60_000,
    },
    fetchImpl: (input, init) => undiciFetch(input.replace(/^https:\/\/[^/]+/, `http://127.0.0.1:${port}`), init),
  });

  try {
    // 1. Initial 403 should not crash start()
    await client.start();
    // 2. Sending to a conversation without a preloaded key reports waiting for recovery
    await assert.rejects(
      () => client.sendMessage({ clientName: 'twitter', chatId: 'g-unloaded', text: 'hi' }),
      /waiting for recovery/,
    );
    // 3. Next poll hits 403 with rotated ct0 cookie and automatically retries with rotated token
    await client.pollOnce();
    assert.deepEqual(seenCsrf, ['initial-csrf', 'initial-csrf', 'rotated-csrf-token']);
    // 4. After recovery, sending works with the rotated ct0
    const sent = await client.sendMessage({ clientName: 'twitter', chatId: 'g999', text: 'recovered!' });
    assert.equal(sent.text, 'recovered!');
    assert.equal(seenCsrf[seenCsrf.length - 1], 'rotated-csrf-token');
  } finally {
    await client.stop();
    srv.close();
  }
});

test('log-sink, server path sanitization, and upstream error handling', async () => {
  const { installLogSink } = await import('../src/utils/log-sink');
  const { sanitizeServerPath } = await import('../src/server');
  const { fetchUpstreamStream } = await import('../src/server/routes/telegram-file');

  assert.equal(sanitizeServerPath('/f/AgACAgIAAxkBA123456.jpg'), '/f/AgA…56.jpg');
  assert.equal(sanitizeServerPath('/xmedia/0123456789abcdef0123456789abcdef.png'), '/xmedia/012…ef.png');
  assert.equal(sanitizeServerPath('/mxc/matrix.org/FjIgNAKaFbQBHIHvgAoEdPBz'), '/mxc/matrix.org/FjI…Bz');
  assert.equal(sanitizeServerPath('/s/short1234'), '/s/sho…34');
  assert.equal(sanitizeServerPath('/tavatar/432451705'), '/tavatar/432…05');
  assert.equal(sanitizeServerPath('/github-webhook'), '/github-webhook');

  // Node DeprecationWarning is suppressed from Telegram sink while real errors still forward
  const forwarded: string[] = [];
  const sink = installLogSink({
    token: '999999:ABCDEFGHIJKLMNOPQRSTUVWXYZ123456',
    chatId: '42',
    level: 'warn',
    flushIntervalMs: 60_000,
    fetchImpl: (async (_url: any, init: any) => {
      forwarded.push(JSON.parse(String(init.body)).text);
      return new Response('{"ok":true}', { status: 200 });
    }) as any,
  });
  try {
    console.error('(node:12345) [DEP0060] DeprecationWarning: The `util._extend` API is deprecated.');
    console.error('real runtime failure');
    await sink.flush();
    assert.equal(forwarded.length, 1);
    assert.ok(forwarded[0].includes('real runtime failure'));
    assert.ok(!forwarded[0].includes('DEP0060'));
  } finally {
    sink.uninstall();
  }

  // Upstream connection error rejects cleanly instead of throwing uncaughtException
  await assert.rejects(() => fetchUpstreamStream('https://127.0.0.1:1/unreachable', 1));
});

test('MatrixUserBotClient: reaction deduplication, refcounted retract, and M_LIMIT_EXCEEDED retry', async () => {
  const { MatrixUserBotClient } = await import('../src/clients/matrix');
  const client = new MatrixUserBotClient();
  const events: Array<{ roomId: string; type: string; content: any }> = [];
  let rateLimitOnce = true;
  (client as any).bot = {
    async sendEvent(roomId: string, type: string, content: any) {
      if (rateLimitOnce && type === 'm.room.message') {
        rateLimitOnce = false;
        const err: any = new Error('Too Many Requests');
        err.errcode = 'M_LIMIT_EXCEEDED';
        err.statusCode = 429;
        err.retryAfterMs = 10;
        throw err;
      }
      events.push({ roomId, type, content });
      return `ev-${events.length}`;
    },
  };
  (client as any).botInfo = { user_id: '@bot:matrix.org' };

  await client.applyReaction({ clientName: 'matrix', chatId: '!r:m', messageId: '$m1', userId: 'u1', reaction: '👍' });
  await client.applyReaction({ clientName: 'matrix', chatId: '!r:m', messageId: '$m1', userId: 'u2', reaction: '👍' });
  assert.equal(events.length, 1);

  await client.applyReaction({ clientName: 'matrix', chatId: '!r:m', messageId: '$m1', userId: 'u1', reaction: '👍', isRetracted: true });
  assert.equal(events.length, 1);

  await client.applyReaction({ clientName: 'matrix', chatId: '!r:m', messageId: '$m1', userId: 'u2', reaction: '👍', isRetracted: true });
  assert.equal(events.length, 2);
  assert.equal(events[1].type, 'm.room.redaction');
  assert.equal(events[1].content.redacts, 'ev-1');

  const sent = await client.sendMessage({ clientName: 'matrix', chatId: '!r:m', text: 'hello matrix' });
  assert.equal(sent.messageId, 'ev-3');
});

test('TelegramBotClient: media URL fetch fallback and /del command guard', async () => {
  const { TelegramBotClient } = await import('../src/clients/telegram');
  const delCmd = await import('../src/commands/del');
  const client = new TelegramBotClient();

  const calls: Array<{ method: string; arg: any }> = [];
  const fakeTgMsg = {
    message_id: 77,
    date: Math.floor(Date.now() / 1000),
    chat: { id: -1001, type: 'supergroup' },
    from: { id: 1, is_bot: true, first_name: 'Bot' },
    text: 'ok',
  };
  (client as any).bot = {
    telegram: {
      async sendPhoto(_chatId: any, content: any) {
        calls.push({ method: 'sendPhoto', arg: content });
        if (typeof content === 'string') {
          const err: any = new Error('400: Bad Request: failed to get HTTP URL content');
          err.response = { ok: false, error_code: 400, description: 'Bad Request: failed to get HTTP URL content' };
          throw err;
        }
        return fakeTgMsg;
      },
      async sendMessage(_chatId: any, text: string) {
        calls.push({ method: 'sendMessage', arg: text });
        return { ...fakeTgMsg, text };
      },
    },
  };

  // 1. When URL fetch fails and fetchData is present, falls back to direct Buffer upload
  const buf = Buffer.from('fake-jpg');
  await client.sendMessage({
    clientName: 'telegram',
    chatId: '-1001',
    text: 'caption',
    media: { type: 'photo', url: 'https://example.com/a.jpg', mimeType: 'image/jpeg', size: 100, fetchData: async () => buf },
  });
  assert.equal(calls.length, 2);
  assert.equal(calls[0].method, 'sendPhoto');
  assert.equal(calls[0].arg, 'https://example.com/a.jpg');
  assert.deepEqual(calls[1].arg, { source: buf });

  // 2. When URL fetch fails and fetchData is absent, falls back to text link
  calls.length = 0;
  await client.sendMessage({
    clientName: 'telegram',
    chatId: '-1001',
    text: 'caption',
    media: { type: 'photo', url: 'https://example.com/b.jpg', mimeType: 'image/jpeg', size: 100 },
  });
  assert.equal(calls.length, 2);
  assert.equal(calls[1].method, 'sendMessage');
  assert.equal(calls[1].arg, 'caption https://example.com/b.jpg');

  // 3. /del ignores messages without messageIdReplied
  const defaultTg = (await import('../src/clients/telegram')).default;
  const origDelete = defaultTg.bot.telegram.deleteMessage;
  let deletedIds: number[] = [];
  (defaultTg.bot.telegram as any).deleteMessage = async (_chatId: any, id: number) => {
    deletedIds.push(id);
    throw new Error("Bad Request: message can't be deleted");
  };
  try {
    delCmd.handleSlashCommand({ clientName: 'telegram', chatId: '-1001', messageId: '10', userId: '1', text: '/del' } as any);
    assert.deepEqual(deletedIds, []);
    delCmd.handleSlashCommand({ clientName: 'telegram', chatId: '-1001', messageId: '10', messageIdReplied: '9', userId: '1', text: '/del' } as any);
    await new Promise((r) => setTimeout(r, 10));
    assert.deepEqual(deletedIds, [9]);
  } finally {
    (defaultTg.bot.telegram as any).deleteMessage = origDelete;
  }
});

test('bridge-v2: connected-component migration, locked concurrent group merges, orphan cleanup, and /bridge command', async () => {
  const { getDatabase } = await import('../src/database');
  const bridgeDb = await import('../src/database/bridge');
  const bridgeCmd = await import('../src/commands/bridge');

  await bridgeDb.init();
  const db = await getDatabase();

  // 1. Connectivity migration from legacy `bridge` table (unidirectional + chained + separate component + self-loop)
  await db.run(`CREATE TABLE IF NOT EXISTS bridge (from_client TEXT NOT NULL, from_chat_id TEXT NOT NULL, to_client TEXT NOT NULL, to_chat_id TEXT NOT NULL)`);
  await db.run(`INSERT INTO bridge VALUES ('migA', '1', 'migB', '2')`);
  await db.run(`INSERT INTO bridge VALUES ('migB', '2', 'migC', '3')`);
  await db.run(`INSERT INTO bridge VALUES ('migC', '3', 'migB', '2')`);
  await db.run(`INSERT INTO bridge VALUES ('migD', '4', 'migE', '5')`);
  await db.run(`INSERT INTO bridge VALUES ('migSelf', '9', 'migSelf', '9')`);

  await bridgeDb.init();

  const legacyStillExists = await db.get(`SELECT name FROM sqlite_master WHERE type = 'table' AND name = 'bridge'`);
  assert.equal(legacyStillExists, undefined);

  const migrationReport = bridgeDb.consumeLastMigrationReport();
  assert.ok(migrationReport);
  assert.equal(migrationReport.legacyRowCount, 5);
  assert.equal(bridgeDb.consumeLastMigrationReport(), undefined);
  const formattedChunks = await bridgeDb.formatBridgeMigrationReport(migrationReport, async (c, id) =>
    c === 'migA' && id === '1' ? '测试主群' : c === 'migD' && id === '4' ? '测试副群' : undefined,
  );
  const formattedAll = formattedChunks.join('\n');
  assert.ok(formattedAll.includes('bridge -> bridge_v2 迁移'));
  assert.ok(formattedAll.includes('migA: 1「测试主群」'));
  assert.ok(formattedAll.includes('migD: 4「测试副群」'));
  assert.ok(formattedAll.includes('migC: 3'));

  const gA = await bridgeDb.getBridgeGroup('migA', '1');
  const gC = await bridgeDb.getBridgeGroup('migC', '3');
  const gD = await bridgeDb.getBridgeGroup('migD', '4');
  assert.ok(gA && gC && gD);
  assert.equal(gA.groupId, gC.groupId);
  assert.notEqual(gA.groupId, gD.groupId);
  assert.equal(gA.members.length, 3);
  assert.equal((await bridgeDb.getBridgedChats('migA', '1')).length, 2);
  assert.equal(await bridgeDb.getBridgeGroup('migSelf', '9'), undefined);

  // 2. Concurrent locked merge across three distinct groups
  const r1 = await bridgeDb.registerBridge('cg1', 'a', 'cg1', 'b');
  const r2 = await bridgeDb.registerBridge('cg2', 'a', 'cg2', 'b');
  const r3 = await bridgeDb.registerBridge('cg3', 'a', 'cg3', 'b');
  assert.ok(r1 && r2 && r3);
  assert.equal(new Set([r1.groupId, r2.groupId, r3.groupId]).size, 3);

  const [m1, m2] = await Promise.all([
    bridgeDb.registerBridge('cg1', 'b', 'cg2', 'a'),
    bridgeDb.registerBridge('cg2', 'b', 'cg3', 'a'),
  ]);
  assert.equal(m1?.merged, true);
  assert.equal(m2?.merged, true);

  const sameGroupRes = await bridgeDb.registerBridge('cg1', 'a', 'cg3', 'b');
  assert.equal(sameGroupRes?.alreadyInSameGroup, true);
  assert.equal(sameGroupRes?.merged, false);

  const finalGroup = await bridgeDb.getBridgeGroup('cg1', 'a');
  assert.ok(finalGroup);
  assert.equal(finalGroup.members.length, 6);
  for (const [c, id] of [['cg1', 'b'], ['cg2', 'a'], ['cg2', 'b'], ['cg3', 'a'], ['cg3', 'b']]) {
    assert.equal((await bridgeDb.getBridgeGroup(c, id))?.groupId, finalGroup.groupId);
  }

  // 3. /bridge command copy & removing members cleans up orphan singletons
  const helpOutput = await bridgeCmd.handleSlashCommand({
    clientName: 'migD', chatId: '4', messageId: '1', userId: 'u1', text: '/bridge',
  } as any);
  assert.ok(helpOutput?.includes('自动合并'));
  assert.ok(helpOutput?.includes('/bridge migD 4'));

  const listOutput = await bridgeCmd.handleSlashCommand({
    clientName: 'migD', chatId: '4', messageId: '1', userId: 'u1', text: '/bridge list',
  } as any);
  assert.ok(listOutput?.includes('当前桥接组共有 2 个会话'));
  assert.ok(listOutput?.includes('migE: 5'));
  assert.ok(!listOutput?.includes('间接绑定'));

  const rmDissolvedOutput = await bridgeCmd.handleSlashCommand({
    clientName: 'migD', chatId: '4', messageId: '2', userId: 'u1', text: '/bridge rm',
  } as any);
  assert.ok(rmDissolvedOutput?.includes('自动解散'));
  assert.equal(await bridgeDb.getBridgeGroup('migD', '4'), undefined);
  assert.equal(await bridgeDb.getBridgeGroup('migE', '5'), undefined);
  assert.deepEqual(await bridgeDb.removeBridge('migD', '4'), { removed: false, dissolved: false });

  // Clean up test rows from bridge_v2
  for (const [c, id] of [
    ['migA', '1'], ['migB', '2'], ['migC', '3'],
    ['cg1', 'a'], ['cg1', 'b'], ['cg2', 'a'], ['cg2', 'b'], ['cg3', 'a'], ['cg3', 'b'],
  ]) {
    await bridgeDb.removeBridge(c, id);
  }
});

test('bridge-v2 kicked-chat handling: verifies platform membership, notifies peers, removes kicked chat, and avoids false positives', async () => {
  const { DefaultClientSet } = await import('../src/clients');
  const { TelegramBotClient } = await import('../src/clients/telegram');
  const { DiscordUserBotClient } = await import('../src/clients/discord');
  const { MatrixUserBotClient } = await import('../src/clients/matrix');
  const bridgeDb = await import('../src/database/bridge');
  await bridgeDb.init();

  // 1. Platform-specific error classifiers & verifiers
  const tg = new TelegramBotClient();
  assert.equal(tg.isPossiblyKickedError({ response: { error_code: 403, description: 'Forbidden: bot was kicked from the group chat' } }), true);
  assert.equal(tg.isPossiblyKickedError({ response: { error_code: 400, description: 'Bad Request: group chat was upgraded to a supergroup chat' } }), true);
  assert.equal(tg.isPossiblyKickedError({ response: { error_code: 429, description: 'Too Many Requests' } }), false);
  (tg as any).bot = {
    telegram: {
      async getMe() { return { id: 999 }; },
      async getChatMember(chatId: string) {
        if (chatId === '-100-still-in') return { status: 'restricted' };
        if (chatId === '-100-left') return { status: 'kicked' };
        const err: any = new Error('Forbidden');
        err.response = { error_code: 403, description: 'Forbidden: bot was kicked from the group chat' };
        throw err;
      },
    },
  };
  assert.equal(await tg.verifyRemovedFromChat('-100-still-in'), false);
  assert.equal(await tg.verifyRemovedFromChat('-100-left'), true);
  assert.equal(await tg.verifyRemovedFromChat('-4028005184'), true);

  const dc = new DiscordUserBotClient();
  assert.equal(dc.isPossiblyKickedError(new Error('Discord REST POST channels/1/messages failed (HTTP 403): {"message": "缺少权限", "code": 50001}')), true);
  assert.equal(dc.isPossiblyKickedError(new Error('Discord REST POST channels/1/messages failed (HTTP 404): {"message": "未知频道", "code": 10003}')), true);
  assert.equal(dc.isPossiblyKickedError(new Error('Discord REST POST channels/1/messages failed (HTTP 403): {"message": "Missing Permissions", "code": 50013}')), false);

  const mx = new MatrixUserBotClient();
  assert.equal(mx.isPossiblyKickedError({ errcode: 'M_FORBIDDEN', error: 'User not in room' }), true);
  assert.equal(mx.isPossiblyKickedError({ errcode: 'M_LIMIT_EXCEEDED', error: 'Too Many Requests' }), false);
  (mx as any).bot = { async getJoinedRooms() { return ['!still:matrix.org']; } };
  assert.equal(await mx.verifyRemovedFromChat('!still:matrix.org'), false);
  assert.equal(await mx.verifyRemovedFromChat('!kicked:matrix.org'), true);

  // 2. End-to-end DefaultClientSet: confirmed kicked -> notifies peers & removes from bridge_v2
  await bridgeDb.registerBridge('kickA', '1', 'kickB', '2');
  await bridgeDb.registerBridge('kickB', '2', 'kickC', '3');
  const set = new DefaultClientSet();
  const sentA: any[] = [];
  const sentB: any[] = [];
  let sendAttemptsC = 0;

  class NormalStub extends EventEmitter {
    constructor(private out: any[]) { super(); }
    async start() {}
    async stop() {}
    async sendMessage(m: any) { this.out.push(m); return { ...m, userId: 'bot', messageId: `m-${this.out.length}` }; }
    async editMessage() {}
  }
  class KickedStub extends EventEmitter {
    constructor(private confirmRemoved: boolean) { super(); }
    async start() {}
    async stop() {}
    async sendMessage(): Promise<any> { sendAttemptsC++; throw new Error('kicked!'); }
    async editMessage() {}
    isPossiblyKickedError() { return true; }
    async verifyRemovedFromChat() { return this.confirmRemoved; }
  }

  set.clients.set('kickA', new NormalStub(sentA) as any);
  set.clients.set('kickB', new NormalStub(sentB) as any);
  set.clients.set('kickC', new KickedStub(true) as any);

  await set.bridgeMessage({
    clientName: 'kickA', chatId: '1', userId: 'u1', userDisplayName: 'Alice', messageId: 'msg-1', text: 'hello',
  });
  assert.equal(sendAttemptsC, 1);
  assert.equal(await bridgeDb.getBridgeGroup('kickC', '3'), undefined);
  assert.equal((await bridgeDb.getBridgeGroup('kickA', '1'))?.members.length, 2);
  assert.ok(sentA.some((m) => m.text.includes('kickC: 3') && m.text.includes('移出当前桥接组')));
  assert.ok(sentB.some((m) => m.text.includes('kickC: 3') && m.text.includes('移出当前桥接组')));

  // Next message from A no longer tries to bridge to kicked C
  await set.bridgeMessage({
    clientName: 'kickA', chatId: '1', userId: 'u1', userDisplayName: 'Alice', messageId: 'msg-2', text: 'hello again',
  });
  assert.equal(sendAttemptsC, 1);

  // 3. False positive protection: verifyRemovedFromChat === false preserves bridge & sends no notice
  await bridgeDb.registerBridge('keepX', '1', 'keepY', '2');
  const sentX: any[] = [];
  set.clients.set('keepX', new NormalStub(sentX) as any);
  set.clients.set('keepY', new KickedStub(false) as any);
  await set.bridgeMessage({
    clientName: 'keepX', chatId: '1', userId: 'u1', userDisplayName: 'Alice', messageId: 'msg-3', text: 'test',
  });
  assert.equal((await bridgeDb.getBridgeGroup('keepY', '2'))?.members.length, 2);
  assert.equal(sentX.length, 0);

  for (const [c, id] of [['kickA', '1'], ['kickB', '2'], ['keepX', '1'], ['keepY', '2']]) {
    await bridgeDb.removeBridge(c, id);
  }
});

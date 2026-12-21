use std::sync::Arc;

use anyhow::Result;
use async_trait::async_trait;
use serde_json::{json, Value};
use tempfile::tempdir;
use tokio::sync::{mpsc, Mutex};

use tietie_bot::clients::telegram::TelegramBotClient;
use tietie_bot::clients::{
    ClientEvent, ClientSet, GenericClient, GenericMedia, GenericMessage, GenericMessageEntity,
    GenericMessageReaction, MediaType, MessageToEdit, MessageToSend,
};
use tietie_bot::commands::js_runtime::{resolve_commands_dir, JsCommandRuntime};
use tietie_bot::commands::{
    all_command_specs, command_specs, handle_incoming_message, handle_sent_message, CommandContext,
};
use tietie_bot::config::{AppConfig, TelegramConfig};
use tietie_bot::db::Database;

struct MockClient {
    name: &'static str,
    sent: Mutex<Vec<MessageToSend>>,
    edited: Mutex<Vec<MessageToEdit>>,
    deleted: Mutex<Vec<(String, String)>>,
    reactions: Mutex<Vec<GenericMessageReaction>>,
}

impl MockClient {
    fn new(name: &'static str) -> Arc<Self> {
        Arc::new(Self {
            name,
            sent: Mutex::new(Vec::new()),
            edited: Mutex::new(Vec::new()),
            deleted: Mutex::new(Vec::new()),
            reactions: Mutex::new(Vec::new()),
        })
    }
}

#[async_trait]
impl GenericClient for MockClient {
    fn name(&self) -> &'static str {
        self.name
    }

    async fn start(&self, _tx: mpsc::UnboundedSender<ClientEvent>) -> Result<()> {
        Ok(())
    }

    async fn send_message(&self, message: MessageToSend) -> Result<GenericMessage> {
        let mut guard = self.sent.lock().await;
        let idx = guard.len() + 1;
        guard.push(message.clone());
        Ok(GenericMessage {
            client_name: self.name.to_string(),
            chat_id: message.chat_id,
            message_id: format!("{}-sent-{idx}", self.name),
            text: message.text,
            media: message.media,
            entities: message.entities,
            ..Default::default()
        })
    }

    async fn delete_message(&self, chat_id: &str, message_id: &str) -> Result<()> {
        self.deleted
            .lock()
            .await
            .push((chat_id.to_string(), message_id.to_string()));
        Ok(())
    }

    async fn edit_message(&self, message: MessageToEdit) -> Result<()> {
        self.edited.lock().await.push(message);
        Ok(())
    }

    async fn apply_reaction(&self, reaction: GenericMessageReaction) -> Result<()> {
        self.reactions.lock().await.push(reaction);
        Ok(())
    }
}

/// Write the complete migrated JS command suite (matching the TS implementations deployed on sg)
/// into `dir`, plus lightweight offline stubs for `mathjs` and `nodejieba` under `node_modules/`.
fn install_full_js_command_suite(dir: &std::path::Path, nbnhhsh_url: &str) -> Result<()> {
    std::fs::create_dir_all(dir.join("node_modules/mathjs"))?;
    std::fs::write(
        dir.join("node_modules/mathjs/index.js"),
        r#"'use strict';
exports.evaluate = (expr) => {
  if (!/^[\d+\-*/().\s]+$/.test(expr)) throw new Error('bad expr');
  return Function(`"use strict"; return (${expr});`)();
};
"#,
    )?;

    std::fs::create_dir_all(dir.join("node_modules/nodejieba"))?;
    std::fs::write(
        dir.join("node_modules/nodejieba/index.js"),
        r#"'use strict';
exports.tag = (sentence) => {
  const dict = [
    ['天安门', 'ns'],
    ['北京', 'ns'],
    ['我', 'r'],
    ['爱', 'v'],
  ];
  const out = [];
  let i = 0;
  while (i < sentence.length) {
    let matched = false;
    for (const [w, t] of dict) {
      if (sentence.startsWith(w, i)) {
        out.push({ word: w, tag: t });
        i += w.length;
        matched = true;
        break;
      }
    }
    if (!matched) {
      out.push({ word: sentence[i], tag: 'x' });
      i += 1;
    }
  }
  return out;
};
"#,
    )?;

    let write = |name: &str, content: &str| -> Result<()> {
        std::fs::write(dir.join(name), content)?;
        Ok(())
    };

    write(
        "_toggle.js",
        r#"'use strict';
function getToggle1(db, table, col, key, defaultVal) {
  const row = db.get(`SELECT enabled FROM ${table} WHERE ${col} = ?`, key);
  return row ? Boolean(row.enabled) : defaultVal;
}
function setToggle1(db, table, col, key, enabled) {
  const val = enabled ? 1 : 0;
  const row = db.get(`SELECT enabled FROM ${table} WHERE ${col} = ?`, key);
  if (row) db.run(`UPDATE ${table} SET enabled = ? WHERE ${col} = ?`, val, key);
  else db.run(`INSERT INTO ${table} (${col}, enabled) VALUES (?, ?)`, key, val);
}
function getToggle2(db, table, clientName, chatId, defaultVal) {
  const row = db.get(`SELECT enabled FROM ${table} WHERE client_name = ? AND chat_id = ?`, clientName, String(chatId));
  return row ? Boolean(row.enabled) : defaultVal;
}
function setToggle2(db, table, clientName, chatId, enabled) {
  const val = enabled ? 1 : 0;
  const cid = String(chatId);
  const row = db.get(`SELECT enabled FROM ${table} WHERE client_name = ? AND chat_id = ?`, clientName, cid);
  if (row) db.run(`UPDATE ${table} SET enabled = ? WHERE client_name = ? AND chat_id = ?`, val, clientName, cid);
  else db.run(`INSERT INTO ${table} (client_name, chat_id, enabled) VALUES (?, ?, ?)`, clientName, cid, val);
}
module.exports = { getToggle1, setToggle1, getToggle2, setToggle2 };
"#,
    )?;

    write(
        "add_drink.js",
        r#"'use strict';
exports.USAGE = '<name> 添加一种饮料';
exports.schema = 'CREATE TABLE IF NOT EXISTS drinks (id INTEGER PRIMARY KEY, name TEXT NOT NULL, group_id INT NOT NULL);';
exports.handleSlashCommand = async (ctx, message) => {
  const content = Array.from(new Set(String(message.text || '').trim().split(/\s+/).slice(1).filter(Boolean)));
  if (content.length === 0) return '不可以什么都不加👊';
  if (content.length > 10) return '什么几把玩意儿，一次加这么多？';
  if (content.some((e) => Array.from(e).length > 10)) return '什么几把玩意儿，一次加这么长？';
  const placeholders = content.map(() => '?').join(', ');
  const existing = ctx.db.all(`SELECT name FROM drinks WHERE name IN (${placeholders}) AND group_id = ?`, ...content, String(message.chatId));
  if (existing.length > 0) return '这个已经有了👊';
  for (const name of content) {
    ctx.db.run('INSERT INTO drinks (name, group_id) VALUES (?, ?)', name, String(message.chatId));
  }
  return `添加了 ${content.join('，')}！`;
};
"#,
    )?;

    write(
        "drink.js",
        r#"'use strict';
exports.USAGE = '随机选择一种饮料';
exports.schema = 'CREATE TABLE IF NOT EXISTS drinks (id INTEGER PRIMARY KEY, name TEXT NOT NULL, group_id INT NOT NULL);';
exports.handleSlashCommand = async (ctx, message) => {
  const count = Number(ctx.db.get('SELECT count(*) AS cnt FROM drinks WHERE group_id = ?', String(message.chatId))?.cnt || 0);
  if (count <= 0) return '没有好喝的😭';
  const offset = Math.floor(Math.random() * count);
  const row = ctx.db.get('SELECT name FROM drinks WHERE group_id = ? LIMIT 1 OFFSET ?', String(message.chatId), offset);
  return row?.name ? `${row.name}！` : '没有好喝的😭';
};
"#,
    )?;

    write(
        "autodel.js",
        r#"'use strict';
const { getToggle1, setToggle1 } = require('./_toggle');
exports.USAGE = '<on|off> 设置自动删除自己触发的贴贴指令';
exports.schema = 'CREATE TABLE IF NOT EXISTS autodel (user_id INT NOT NULL, enabled INT NOT NULL);';
exports.handleSlashCommand = async (ctx, message) => {
  const str = String(message.text || '').trim().split(/\s+/)[1];
  if (!['on', 'off'].includes(str)) return '用法: /autodel <on|off>';
  const enable = str === 'on';
  if (getToggle1(ctx.db, 'autodel', 'user_id', String(message.userId), false) === enable) {
    return `已为你${enable ? '开启' : '关闭'}过自动删除源指令功能。`;
  }
  setToggle1(ctx.db, 'autodel', 'user_id', String(message.userId), enable);
  return enable
    ? '已为你开启自动删除源指令功能，将会在任意群尽可能删除你的源「贴贴」、「/me」指令消息，只保留 Bot 的回复消息。'
    : '已为你关闭自动删除源指令功能。';
};
"#,
    )?;

    write(
        "autoreact.js",
        r#"'use strict';
exports.USAGE = '<keyword> <emoji> | del <keyword> 为本会话中的特定关键词消息设置自动回应';
exports.schema = 'CREATE TABLE IF NOT EXISTS autoreact (id INTEGER PRIMARY KEY, group_id TEXT NOT NULL, keyword TEXT NOT NULL, emoji_name TEXT NOT NULL, client_name TEXT NOT NULL);';
exports.handleAllMessages = async (ctx, message) => {
  const text = String(message.text || '');
  if (!text) return;
  const rules = ctx.db.all('SELECT keyword, emoji_name FROM autoreact WHERE client_name = ? AND group_id = ?', message.clientName, String(message.chatId));
  const first = rules
    .map((r) => ({ ...r, position: text.indexOf(r.keyword) }))
    .filter((r) => r.position !== -1)
    .sort((a, b) => a.position - b.position)[0];
  if (first) await ctx.reactToMessage(message, first.emoji_name);
};
exports.handleSlashCommand = async (ctx, message) => {
  const [, keyword, emoji] = String(message.text || '').trim().split(/\s+/);
  if (!keyword || !emoji) {
    const records = ctx.db.all('SELECT keyword, emoji_name FROM autoreact WHERE client_name = ? AND group_id = ?', message.clientName, String(message.chatId));
    return [`当前会话将根据 ${records.length} 条规则自动回应：`, records.map((r) => `消息包含 "${r.keyword}": 回应 "${r.emoji_name}"`).join('\n'), `使用 /autoreact ${exports.USAGE}`].filter(Boolean).join('\n\n');
  }
  if (keyword === 'del') {
    ctx.db.run('DELETE FROM autoreact WHERE client_name = ? AND group_id = ? AND keyword = ?', message.clientName, String(message.chatId), emoji);
  } else {
    const allowed = ctx.helpers.TELEGRAM_EMOJI || [];
    if (allowed.length > 0 && !allowed.includes(emoji)) {
      return `请使用 Telegram 支持的 Emoji Reactions 之一：\n${allowed.join('')}`;
    }
    const existing = ctx.db.get('SELECT id FROM autoreact WHERE client_name = ? AND group_id = ? AND keyword = ?', message.clientName, String(message.chatId), keyword);
    if (existing) ctx.db.run('UPDATE autoreact SET emoji_name = ? WHERE client_name = ? AND group_id = ? AND keyword = ?', emoji, message.clientName, String(message.chatId), keyword);
    else ctx.db.run('INSERT INTO autoreact (client_name, group_id, keyword, emoji_name) VALUES (?, ?, ?, ?)', message.clientName, String(message.chatId), keyword, emoji);
  }
  await ctx.reactToMessage(message, '👌');
};
"#,
    )?;

    write(
        "count.js",
        r#"'use strict';
const { evaluate } = require('mathjs');
exports.USAGE = '[#stackCount] <number|expression> 计算在 MC 中的易读数字表达';
exports.handleSlashCommand = async (_ctx, message) => {
  let stackCount = 64;
  const raw = String(message.text || '').trim().replace(/^\S+\s*/, '');
  const content = raw
    .replace(/[^\d+\-*#\s/().]/g, '')
    .replace(/#(\d+)/, (_, n) => {
      const parsed = parseInt(n, 10);
      if (parsed > 0) stackCount = parsed;
      return '';
    })
    .trim();
  if (!content) return;
  let remaining = Math.max(0, Math.round(Number(evaluate(content))));
  if (!Number.isFinite(remaining)) return;
  return [stackCount, 27, 27, 2, Infinity]
    .map((k) => { const mod = remaining % k; remaining = Math.floor(remaining / k); return mod; })
    .map((value, level) => (value ? value + '个组盒桶箱'[level] : ''))
    .reverse().filter(Boolean).join(' 零') || '什么也没有！';
};
"#,
    )?;

    write(
        "del.js",
        r#"'use strict';
exports.USAGE = '删除被引用的贴贴 Bot 消息 (仅支持 Telegram)';
exports.handleSlashCommand = async (ctx, message) => {
  if (message.clientName !== 'telegram' || !message.messageIdReplied) return;
  try { await ctx.deleteMessage('telegram', message.chatId, message.messageIdReplied); } catch (_) {}
};
"#,
    )?;

    write(
        "echo.js",
        r#"'use strict';
exports.USAGE = '显示被引用的消息的 text';
exports.handleSlashCommand = async (ctx, message) => {
  if (!message.messageReplied) return '回复给其它消息以查看 text';
  const text = String(message.messageReplied.text ?? '');
  await ctx.sendBotMessage({
    clientName: message.clientName, chatId: message.chatId, messageIdReplied: message.messageId, text,
    entities: [{ type: 'expandable_blockquote', offset: 0, length: ctx.helpers.utf16Length(text) }],
  });
};
"#,
    )?;

    write(
        "expand.js",
        r#"'use strict';
exports.USAGE = '<字符串...> 展开参数中的花括号组合，每种组合输出一行';
const MAX_RESULTS = 1000;
function expand(str, depthLimit = 20) {
  if (depthLimit <= 0) return [str];
  const start = str.indexOf('{');
  if (start === -1) return [str];
  let depth = 0, end = -1;
  for (let i = start; i < str.length; i++) {
    if (str[i] === '{') depth++;
    else if (str[i] === '}' && --depth === 0) { end = i; break; }
  }
  if (end === -1) return [str];
  const [prefix, inner, suffix] = [str.slice(0, start), str.slice(start + 1, end), str.slice(end + 1)];
  const alts = [];
  let cur = '', d = 0;
  for (const ch of inner) {
    if (ch === '{') { d++; cur += ch; }
    else if (ch === '}') { d--; cur += ch; }
    else if (ch === ',' && d === 0) { alts.push(cur); cur = ''; }
    else cur += ch;
  }
  alts.push(cur);
  if (alts.length <= 1) return expand(suffix, depthLimit - 1).slice(0, MAX_RESULTS).map((s) => `${prefix}{${inner}}${s}`);
  const out = [];
  for (const alt of alts) {
    for (const s of expand(alt + suffix, depthLimit - 1)) {
      out.push(prefix + s);
      if (out.length >= MAX_RESULTS) return out;
    }
  }
  return out;
}
exports.handleSlashCommand = async (_ctx, message) => {
  const input = String(message.text || '').trim().split(/\s+/).slice(1).join(' ');
  return input ? expand(input).join('\n') : `用法：/expand ${exports.USAGE}`;
};
"#,
    )?;

    write(
        "isrust.js",
        "'use strict';\nexports.USAGE = '探测当前是否运行在 Rust 版本';\nexports.handleSlashCommand = async () => 'Yes, I am on Rust.';\n",
    )?;

    write(
        "jieba.js",
        r#"'use strict';
const jieba = require('nodejieba');
exports.USAGE = '[sentence] 使用 jieba 进行马尔可夫分词';
exports.handleSlashCommand = async (_ctx, message) => {
  let sentence = String(message.text || '').trim().replace(/^\S*\s*/, '');
  if (!sentence) {
    if (!message.messageReplied?.text) {
      return '用法：`/jieba <句子>` 或者 `/jieba` 回复一条消息（后者仅支持 Telegram）';
    }
    sentence = message.messageReplied.text;
  }
  if (Array.from(sentence).length > 128) return '句子太长了！';
  return jieba.tag(sentence).map(({ word, tag }) => `${word}(${tag})`).join('');
};
"#,
    )?;

    write(
        "live.js",
        r#"'use strict';
exports.USAGE = '查看被引用的 Telegram 消息内的动态照片';
exports.handleSlashCommand = async (ctx, message) => {
  if (message.clientName !== 'telegram') return '目前仅支持在 Telegram 端查看动态照片';
  if (!message.messageReplied) return '回复给其它消息以查看动态照片';
  const live = message.messageReplied.platformMessage?.live_photo;
  const photos = Array.isArray(live?.photo) ? live.photo : [];
  const photoId = photos[photos.length - 1]?.file_id;
  if (!live || !photoId || !live.file_id) return '该消息不包含动态照片，请长按选择正确消息后再试';
  await ctx.telegram.callApi('sendMediaGroup', {
    chat_id: message.chatId,
    media: [{ type: 'photo', media: photoId }, { type: 'video', media: live.file_id }],
    reply_parameters: { chat_id: message.chatId, message_id: Number(message.messageId) },
  });
};
"#,
    )?;

    write(
        "me.js",
        r#"'use strict';
const { getToggle1 } = require('./_toggle');
exports.USAGE = '<description> 代表自己说一句话';
exports.schema = 'CREATE TABLE IF NOT EXISTS autodel (user_id INT NOT NULL, enabled INT NOT NULL);';
exports.handleSlashCommand = async (ctx, message) => {
  const text = String(message.text || '').trim();
  const idx = text.search(/\s/);
  if (idx === -1) return;
  const content = text.slice(idx).trim();
  if (!content) return;
  const shouldAutodel = getToggle1(ctx.db, 'autodel', 'user_id', String(message.userId), false);
  if (shouldAutodel && message.clientName === 'telegram') {
    await ctx.deleteMessage('telegram', message.chatId, message.messageId).catch(() => {});
  }
  return `${message.userDisplayName ?? '?'} ${content}！`;
};
"#,
    )?;

    write(
        "msginfo.js",
        r#"'use strict';
exports.USAGE = '显示被引用的消息的原始数据';
exports.handleSlashCommand = async (ctx, message) => {
  if (!message.messageReplied) return '回复给其它消息以查看消息原始数据';
  const code = JSON.stringify(message.messageReplied, null, 2);
  await ctx.sendBotMessage({
    clientName: message.clientName, chatId: message.chatId, messageIdReplied: message.messageId, text: code,
    entities: [{ type: 'expandable_blockquote', offset: 0, length: ctx.helpers.utf16Length(code), codeLanguage: 'json' }],
  });
};
"#,
    )?;

    write(
        "nbnhhsh.js",
        &format!(
            r#"'use strict';
exports.handleSlashCommand = async (_ctx, message) => {{
  const text = message.messageReplied?.text ?? String(message.text || '').replace(/^\S+/, '').trim();
  const res = await fetch({nbnhhsh_url:?}, {{
    method: 'POST',
    headers: {{ 'Content-Type': 'application/json' }},
    body: JSON.stringify({{ text }}),
  }});
  const data = await res.json();
  if (!Array.isArray(data)) return 'bn';
  return data
    .filter((k) => Array.isArray(k?.trans) && k.trans.length > 0)
    .map(({{ name, trans }}) => `${{name}}: ${{trans.join(', ')}}`)
    .join('\n') || 'bn';
}};
"#
        ),
    )?;

    write(
        "paren.js",
        r#"'use strict';
const { getToggle2, setToggle2 } = require('./_toggle');
exports.USAGE = '<on|off> 开启/关闭括号平衡功能';
exports.schema = 'CREATE TABLE IF NOT EXISTS paren (client_name TEXT NOT NULL, chat_id TEXT NOT NULL, enabled INT NOT NULL);';
exports.handleSlashCommand = async (ctx, message) => {
  const str = String(message.text || '').trim().split(/\s+/)[1];
  if (!['on', 'off'].includes(str)) {
    const cur = getToggle2(ctx.db, 'paren', message.clientName, message.chatId, false);
    return `当前会话括号平衡功能已${cur ? '开启' : '关闭'}，使用 /paren ${cur ? 'off' : 'on'} 来切换`;
  }
  setToggle2(ctx.db, 'paren', message.clientName, message.chatId, str === 'on');
  return `已为当前会话${str === 'on' ? '开启' : '关闭'}括号平衡功能。`;
};
exports.handleMessage = async (ctx, message) => {
  if (!getToggle2(ctx.db, 'paren', message.clientName, message.chatId, false)) return false;
  const text = String(message.text || '');
  const diff = (text.match(/[(（]/g)?.length ?? 0) - (text.match(/[）)]/g)?.length ?? 0);
  if (diff <= 0) return false;
  await ctx.sendBotMessage({
    clientName: message.clientName, chatId: message.chatId,
    text: '）'.repeat(Math.min(diff, 64)), messageIdReplied: message.messageId,
  });
  return true;
};
"#,
    )?;

    write(
        "pick.js",
        r#"'use strict';
exports.USAGE = '从给出的多个选项中随机选择一个';
exports.handleSlashCommand = async (_ctx, message) => {
  const content = String(message.text || '').trim().split(/\s+/).slice(1).filter(Boolean);
  if (content.length === 0) return;
  return content[Math.floor(content.length * Math.random())];
};
"#,
    )?;

    write(
        "pk.js",
        r#"'use strict';
const crypto = require('node:crypto');
exports.USAGE = '从给出的多个选项中找出 SHA256 最大的一个';
const hash = (text) => crypto.createHash('sha256').update(text).digest('hex');
exports.handleSlashCommand = async (_ctx, message) => {
  const content = String(message.text || '').trim().split(/\s+/).slice(1).filter(Boolean);
  if (content.length === 0) return '缺少选项';
  if (content.length === 1) return `"${content[0]}" 的 SHA256 为：${hash(content[0])}，输入多个选项以进行 pk`;
  return content.reduce((a, b) => (hash(b) > hash(a) ? b : a), content[0]);
};
"#,
    )?;

    write(
        "privacy.js",
        "'use strict';\nexports.handleSlashCommand = async () => '喵～';\n",
    )?;

    write(
        "reactions.js",
        r#"'use strict';
exports.USAGE = '显示被引用的消息的所有表情回应';
exports.handleSlashCommand = async (ctx, message) => {
  if (!message.messageReplied) return '回复给其它消息以查看表情回应';
  const allReactions = await ctx.getAllReactionsForMessage(message.messageReplied);
  if (!Array.isArray(allReactions) || !allReactions.length) return '该消息暂无回应';
  const descriptions = allReactions.map((r) => `[${r.clientName}] ${r.userDisplayName ?? r.userId ?? '?'} 回应了 ${r.reaction} ${r.customReactionUrl ?? ''}`.trim());
  return `该消息的所有回应：\n\n${descriptions.join('\n')}`.trim();
};
"#,
    )?;

    write(
        "repeat.js",
        r#"'use strict';
const { getToggle2, setToggle2 } = require('./_toggle');
exports.USAGE = '<on|off> 开启/关闭感叹句复读功能';
exports.schema = 'CREATE TABLE IF NOT EXISTS repeat (client_name TEXT NOT NULL, chat_id TEXT NOT NULL, enabled INT NOT NULL);';
exports.handleSlashCommand = async (ctx, message) => {
  const str = String(message.text || '').trim().split(/\s+/)[1];
  if (!['on', 'off'].includes(str)) {
    const cur = getToggle2(ctx.db, 'repeat', message.clientName, message.chatId, false);
    return `当前会话感叹句复读功能已${cur ? '开启' : '关闭'}，使用 /repeat ${cur ? 'off' : 'on'} 来切换`;
  }
  setToggle2(ctx.db, 'repeat', message.clientName, message.chatId, str === 'on');
  return `已为当前会话${str === 'on' ? '开启' : '关闭'}感叹句复读功能。`;
};
exports.handleMessage = async (ctx, message) => {
  const raw = String(message.text || '');
  if (!getToggle2(ctx.db, 'repeat', message.clientName, message.chatId, false)) return false;
  if (Array.from(raw).length > 30 || !/[!！]$/.test(raw)) return false;
  let text = raw.replace(/[!！]+$/, '！');
  if (text.includes('我') && text.includes('你')) text = text.replace(/你/g, '伊').replace(/我/g, '你');
  else if (text.includes('我')) text = text.replace(/我/g, '你');
  await ctx.sendBotMessage({
    clientName: message.clientName, chatId: message.chatId,
    text: text.repeat(3), messageIdReplied: message.messageId,
  });
  return true;
};
"#,
    )?;

    write(
        "roll.js",
        r#"'use strict';
exports.USAGE = '<start> <end> [step] [times] 随机选取一个数字，若超过一次则输出均值';
const roll = (start, end, step) => Math.floor((Math.floor((end - start) / step) + 1) * Math.random()) * step + start;
exports.handleSlashCommand = async (_ctx, message) => {
  const parts = String(message.text || '').trim().split(/\s+/).slice(1).map(Number);
  const [start, end, step = 1, rawTimes = 1] = parts;
  if (parts.length < 2 || Number.isNaN(start) || Number.isNaN(end) || Number.isNaN(step) || step <= 0 || end < start) {
    return `用法：/roll ${exports.USAGE}`;
  }
  const times = Math.min(100000, Math.max(1, Math.floor(Number.isNaN(rawTimes) ? 1 : rawTimes)));
  let sum = 0;
  for (let i = 0; i < times; i++) sum += roll(start, end, step);
  return String(sum / times);
};
"#,
    )?;

    write(
        "s.js",
        r#"'use strict';
exports.USAGE = '<贴纸名称> 发送已收藏的贴纸 | 回复贴纸消息并使用 /s <名称> 收藏该贴纸';
exports.schema = 'CREATE TABLE IF NOT EXISTS stickers (id INTEGER PRIMARY KEY, user_id TEXT NOT NULL, client_name TEXT NOT NULL, name TEXT NOT NULL, telegram_file_id TEXT NOT NULL, UNIQUE(user_id, client_name, name));';
exports.handleSlashCommand = async (ctx, message) => {
  const stickerName = String(message.text || '').trim().split(/\s+/).slice(1).join(' ').trim();
  message.disableBridging = true;
  const replyLocal = async (text) => {
    await ctx.sendBotMessage({
      clientName: message.clientName, chatId: message.chatId,
      text: `${text}\n本消息仅在当前平台可见`, disableBridging: true, messageIdReplied: message.messageId,
    });
    return undefined;
  };
  if (message.clientName === 'telegram') return await replyLocal('请在第三方平台使用该功能');
  if (!stickerName) return await replyLocal('用法: /s <贴纸名称>');
  const media = (message.messageReplied?.bridgedMessage ?? message.messageReplied)?.media;
  if (media?.type === 'sticker' && media.telegramFileId) {
    if (ctx.db.get('SELECT id FROM stickers WHERE user_id = ? AND client_name = ? AND name = ?', String(message.userId), message.clientName, stickerName)) {
      return await replyLocal(`你已经使用过名称 "${stickerName}" 收藏了其他贴纸，请使用不同的名称。`);
    }
    ctx.db.run('INSERT OR REPLACE INTO stickers (user_id, client_name, name, telegram_file_id) VALUES (?, ?, ?, ?)', String(message.userId), message.clientName, stickerName, media.telegramFileId);
    return await replyLocal(`已收藏贴纸为 "${stickerName}"。`);
  }
  const sticker = ctx.db.get('SELECT telegram_file_id FROM stickers WHERE user_id = ? AND client_name = ? AND name = ?', String(message.userId), message.clientName, stickerName);
  if (!sticker) return await replyLocal(`未找到名称为 "${stickerName}" 的贴纸。`);
  const senderName = message.userDisplayName || message.userHandle || 'Unknown';
  await ctx.sendBotMessage({
    clientName: message.clientName, chatId: message.chatId, text: senderName, disableBridging: true,
    media: { type: 'sticker', url: '', thumbnail: null, mimeType: 'image/jpeg', size: 0, width: null, height: null, telegramFileId: sticker.telegram_file_id, isAnimation: null },
    bridgedMessage: { ...message, userDisplayName: senderName, userHandle: message.userHandle || senderName },
  });
};
"#,
    )?;

    write(
        "set_video.js",
        r#"'use strict';
exports.USAGE = '<command> 将被引用的视频设置为视频指令';
exports.schema = 'CREATE TABLE IF NOT EXISTS video_reply (id INTEGER PRIMARY KEY, group_id TEXT NOT NULL, command TEXT NOT NULL, video_id TEXT NOT NULL, client_name TEXT NOT NULL);';
exports.handleUnknownSlash = async (ctx, cmd, message) => {
  const row = ctx.db.get('SELECT video_id FROM video_reply WHERE client_name = ? AND group_id = ? AND command = ?', message.clientName, String(message.chatId), cmd);
  if (!row?.video_id) return false;
  const videoId = String(row.video_id);
  const url = /^https?:\/\//.test(videoId) ? videoId : await ctx.telegram.fileIdToUrl(videoId, null, 'video/mp4', false);
  await ctx.sendBotMessage({
    clientName: message.clientName, chatId: message.chatId, text: '', messageIdReplied: message.messageId,
    media: { type: 'video', url, thumbnail: null, mimeType: 'video/mp4', size: 0, width: null, height: null, telegramFileId: null, isAnimation: null },
  });
  return true;
};
exports.handleSlashCommand = async (ctx, message) => {
  const command = String(message.text || '').trim().split(/\s+/)[1];
  if (!command || message.messageReplied?.media?.type !== 'video') return '用法：引用视频消息并回复 /set_video <响应指令名>';
  const url = message.messageReplied.media.url;
  const existing = ctx.db.get('SELECT id FROM video_reply WHERE client_name = ? AND group_id = ? AND command = ?', message.clientName, String(message.chatId), command);
  if (existing) ctx.db.run('UPDATE video_reply SET video_id = ? WHERE client_name = ? AND group_id = ? AND command = ?', url, message.clientName, String(message.chatId), command);
  else ctx.db.run('INSERT INTO video_reply (client_name, group_id, command, video_id) VALUES (?, ?, ?, ?)', message.clientName, String(message.chatId), command, url);
  return 'OK';
};
"#,
    )?;

    write(
        "tag.js",
        r#"'use strict';
exports.USAGE = '[newTag] 查看或更改被回复群成员的头衔';
exports.handleSlashCommand = async (ctx, message) => {
  const newTag = String(message.text || '').trim().replace(/^\S*\s*/, '');
  const userId = message.userIdReplied || message.userId;
  const isSelf = String(userId) === String(message.userId);
  const label = isSelf ? '你' : `${message.userNameReplied ?? ''} `;
  if (message.clientName !== 'telegram') return '只有 telegram 用户可以查看和设置头衔。';
  const uidNum = Number(userId);
  if (newTag) {
    if (!isSelf) {
      const admins = await ctx.telegram.callApi('getChatAdministrators', { chat_id: message.chatId });
      if (!Array.isArray(admins) || !admins.some((a) => String(a?.user?.id) === String(message.userId))) {
        return '只有管理员可以更改别人的头衔。';
      }
    }
    try {
      await ctx.telegram.callApi('setChatMemberTag', { chat_id: message.chatId, user_id: uidNum, tag: newTag });
      return;
    } catch { return '更改头衔失败，请检查参数'; }
  }
  const member = await ctx.telegram.callApi('getChatMember', { chat_id: message.chatId, user_id: uidNum });
  const tag = member?.tag || member?.custom_title;
  return tag ? `${label}目前的头衔是 ${tag}。` : `${label}目前没有头衔。`;
};
"#,
    )?;

    write(
        "tietie.js",
        r#"'use strict';
const { getToggle1, getToggle2, setToggle2 } = require('./_toggle');
exports.USAGE = '<on|off> 开启/关闭任意非 ASCII 指令贴贴功能';
exports.schema = [
  'CREATE TABLE IF NOT EXISTS tietie (client_name TEXT NOT NULL, chat_id TEXT NOT NULL, enabled INT NOT NULL);',
  'CREATE TABLE IF NOT EXISTS autodel (user_id INT NOT NULL, enabled INT NOT NULL);',
];
exports.handleSlashCommand = async (ctx, message) => {
  const str = String(message.text || '').trim().split(/\s+/)[1];
  if (!['on', 'off'].includes(str)) return '用法: /tietie <on|off>';
  setToggle2(ctx.db, 'tietie', message.clientName, message.chatId, str === 'on');
  return `已为当前会话${str === 'on' ? '开启' : '关闭'}贴贴功能。`;
};
const prependTextWithShift = (state, prefix) => {
  const delta = Buffer.from(prefix, 'utf16le').length / 2;
  state.text = prefix + state.text;
  for (const e of state.entities) e.offset += delta;
};
exports.handleUnknownSlash = async (ctx, cmd, message) => {
  if (!/[\u2E00-\uFFFF]/.test(cmd)) return false;
  if (!getToggle2(ctx.db, 'tietie', message.clientName, message.chatId, true)) return false;
  const replied = message.messageReplied;
  const first = replied?.entities?.[0];
  const botUsername = ctx.config?.usernames?.[message.clientName] || '';
  const repliedMention =
    replied && botUsername && replied.userHandle === botUsername &&
    first?.offset === 0 && first.url && !first.url.startsWith('https://httpbin.org/') &&
    !String(replied.text || '').startsWith(first.url) ? first : undefined;
  const senderLink = message.userLink || undefined;
  const receiverLink = repliedMention ? repliedMention.url : message.userLinkReplied ?? message.userLink ?? undefined;
  const senderName = message.userDisplayName ?? '?';
  const receiverName =
    receiverLink === senderLink ? '自己'
      : repliedMention ? String(replied.text || '').slice(0, repliedMention.length)
      : message.userNameReplied ?? '自己';
  const parts = String(message.text || '').trim().slice(1).split(/\s+/);
  const action = parts[0] || cmd;
  const suffix = parts.slice(1).join(' ').trim();
  const state = { text: '', entities: [] };
  prependTextWithShift(state, suffix ? `${receiverName} ${suffix}！` : `${receiverName} ！`);
  if (receiverLink) state.entities.unshift({ type: 'link', offset: 0, length: ctx.helpers.utf16Length(receiverName), url: receiverLink });
  prependTextWithShift(state, `${senderName} ${action}${suffix || action.includes('了') ? '' : '了'} `);
  if (senderLink) state.entities.unshift({ type: 'link', offset: 0, length: ctx.helpers.utf16Length(senderName), url: senderLink });
  const shouldAutodel = getToggle1(ctx.db, 'autodel', 'user_id', String(message.userId), false);
  if (shouldAutodel && message.clientName === 'telegram') {
    await ctx.deleteMessage('telegram', message.chatId, message.messageId).catch(() => {});
  }
  await ctx.sendBotMessage({
    clientName: message.clientName, chatId: message.chatId,
    messageIdReplied: shouldAutodel ? undefined : message.messageId,
    text: state.text, entities: state.entities, platformMessageExtra: { disable_web_page_preview: true },
  });
  return true;
};
"#,
    )?;

    write(
        "update.js",
        r#"'use strict';
const { setToggle2 } = require('./_toggle');
exports.USAGE = '<on|off> 开启/关闭自动更新通知';
exports.aliases = ['update_receiver'];
exports.schema = 'CREATE TABLE IF NOT EXISTS update_receiver (client_name TEXT NOT NULL, chat_id TEXT NOT NULL, enabled INT NOT NULL);';
exports.handleSlashCommand = async (ctx, message) => {
  const str = String(message.text || '').trim().split(/\s+/)[1];
  if (!['on', 'off'].includes(str)) return '用法: /update <on|off>';
  setToggle2(ctx.db, 'update_receiver', message.clientName, message.chatId, str === 'on');
  return `已为当前会话${str === 'on' ? '开启' : '关闭'}自动更新通知。`;
};
"#,
    )?;

    write(
        "webhook.js",
        r#"'use strict';
const { getToggle1, setToggle1 } = require('./_toggle');
exports.USAGE = '<on|off> 开启/关闭 Discord Webhook 假人功能';
exports.schema = 'CREATE TABLE IF NOT EXISTS discord_webhook (chat_id TEXT NOT NULL, enabled INT NOT NULL);';
exports.handleSlashCommand = async (ctx, message) => {
  const control = String(message.text || '').trim().split(/\s+/)[1];
  if (message.clientName !== 'discord' && message.clientName !== 'discord-bot') return '此命令仅在 Discord 上可用。';
  if (!['on', 'off'].includes(control)) {
    const cur = getToggle1(ctx.db, 'discord_webhook', 'chat_id', String(message.chatId), true);
    return `当前会话 Discord Webhook 假人功能已${cur ? '开启' : '关闭'}，使用 /webhook ${cur ? 'off' : 'on'} 来切换`;
  }
  setToggle1(ctx.db, 'discord_webhook', 'chat_id', String(message.chatId), control === 'on');
  return `已为当前会话${control === 'on' ? '开启' : '关闭'} Discord Webhook 假人功能。`;
};
"#,
    )?;

    Ok(())
}

#[tokio::test]
async fn all_migrated_js_commands_end_to_end() -> Result<()> {
    let dir = tempdir()?;
    let db = Database::open(dir.path().join("e2e.db"))?;
    db.init_all().await?;

    // Mock HTTP server serving both Telegram Bot API and nbnhhsh API
    let tg_calls: Arc<Mutex<Vec<(String, Value)>>> = Arc::new(Mutex::new(Vec::new()));
    let tg_calls_c = Arc::clone(&tg_calls);
    let app = axum::Router::new()
        .route(
            "/botTOK/{method}",
            axum::routing::post(
                move |axum::extract::Path(method): axum::extract::Path<String>,
                      axum::Json(payload): axum::Json<Value>| {
                    let calls = Arc::clone(&tg_calls_c);
                    async move {
                        calls.lock().await.push((method.clone(), payload.clone()));
                        let res = match method.as_str() {
                            "getChatMember" => json!({ "status": "member", "tag": "资深贴贴员" }),
                            "getChatAdministrators" => json!([{ "user": { "id": 100 } }]),
                            "setChatMemberTag" => json!(true),
                            "sendMediaGroup" => json!([{ "message_id": 500 }]),
                            _ => json!(true),
                        };
                        axum::Json(json!({ "ok": true, "result": res }))
                    }
                },
            ),
        )
        .route(
            "/api/nbnhhsh/guess",
            axum::routing::post(|axum::Json(body): axum::Json<Value>| async move {
                let text = body["text"].as_str().unwrap_or("");
                if text.contains("yyds") {
                    axum::Json(json!([{ "name": "yyds", "trans": ["永远的神"] }]))
                } else {
                    axum::Json(json!([{ "name": text }]))
                }
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let port = listener.local_addr()?.port();
    let srv = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let commands_dir = dir.path().join("commands");
    install_full_js_command_suite(&commands_dir, &format!("http://127.0.0.1:{port}/api/nbnhhsh/guess"))?;

    let tg = TelegramBotClient::with_api_root(
        "TOK".to_string(),
        format!("http://127.0.0.1:{port}"),
        "https://bot.test".to_string(),
        db.clone(),
    );

    let clients = ClientSet::new(db.clone(), None);
    let mock_tg = MockClient::new("telegram");
    let mock_mx = MockClient::new("matrix");
    let mock_dc = MockClient::new("discord");
    clients.register_client(mock_tg.clone()).await;
    clients.register_client(mock_mx.clone()).await;
    clients.register_client(mock_dc.clone()).await;

    // Bridge telegram:-1001 and matrix:!room:m to verify bridging & disableBridging interactions
    db.register_bridge("telegram", "-1001", "matrix", "!room:m").await?;

    let config = Arc::new(AppConfig {
        telegram: Some(TelegramConfig {
            username: "tietie_test_bot".to_string(),
            token: "TOK".to_string(),
        }),
        ..Default::default()
    });

    let js = JsCommandRuntime::start(
        &commands_dir,
        db.clone(),
        Arc::clone(&config),
        clients.clone(),
        Some(Arc::clone(&tg)),
    )
    .await?
    .expect("JS runtime should load all 27 commands");

    // Verify built-in + JS command spec registration (privacy & nbnhhsh intentionally have no USAGE; eat is gone)
    assert_eq!(
        command_specs().iter().map(|s| s.command.as_str()).collect::<Vec<_>>(),
        vec!["bridge", "puppet"]
    );
    let specs = all_command_specs(Some(&js));
    for expected in [
        "bridge", "puppet", "add_drink", "autodel", "autoreact", "count", "del", "drink", "echo",
        "expand", "isrust", "jieba", "live", "me", "msginfo", "paren", "pick", "pk", "reactions",
        "repeat", "roll", "s", "set_video", "tag", "tietie", "update", "webhook",
    ] {
        assert!(specs.iter().any(|s| s.command == expected), "missing spec for {expected}");
    }
    assert!(!specs.iter().any(|s| s.command == "eat"), "/eat must be deleted");
    assert!(!specs.iter().any(|s| s.command == "privacy"));
    assert!(!specs.iter().any(|s| s.command == "nbnhhsh"));

    let ctx = CommandContext {
        config,
        db: db.clone(),
        clients: clients.clone(),
        telegram: Some(tg),
        http: reqwest::Client::new(),
        js_commands: Some(js),
    };

    let last_text = |c: &Arc<MockClient>| {
        let c = Arc::clone(c);
        async move { c.sent.lock().await.last().map(|m| m.text.clone()).unwrap_or_default() }
    };

    // 1. /eat is deleted: no command reply, just bridged as normal text
    mock_tg.sent.lock().await.clear();
    mock_mx.sent.lock().await.clear();
    handle_incoming_message(
        &ctx,
        GenericMessage {
            client_name: "telegram".to_string(),
            chat_id: "-1001".to_string(),
            message_id: "e1".to_string(),
            user_id: "100".to_string(),
            text: "/eat".to_string(),
            ..Default::default()
        },
    )
    .await;
    assert!(mock_tg.sent.lock().await.is_empty(), "/eat should not reply");
    assert!(mock_mx.sent.lock().await.iter().any(|m| m.text == "/eat"));

    // 2. /drink & /add_drink (empty, too many, too long, add, duplicate, pick)
    for (cmd, expect) in [
        ("/drink", "没有好喝的😭"),
        ("/add_drink", "不可以什么都不加👊"),
        ("/add_drink 1 2 3 4 5 6 7 8 9 10 11", "一次加这么多"),
        ("/add_drink 一二三四五六七八九十十一", "一次加这么长"),
        ("/add_drink 奶茶 乌龙茶", "添加了 奶茶，乌龙茶！"),
        ("/add_drink 奶茶", "这个已经有了👊"),
    ] {
        handle_incoming_message(
            &ctx,
            GenericMessage {
                client_name: "matrix".to_string(),
                chat_id: "!solo:m".to_string(),
                message_id: "d1".to_string(),
                user_id: "u1".to_string(),
                text: cmd.to_string(),
                ..Default::default()
            },
        )
        .await;
        assert!(last_text(&mock_mx).await.contains(expect), "{cmd} -> {}", last_text(&mock_mx).await);
    }
    handle_incoming_message(
        &ctx,
        GenericMessage {
            client_name: "matrix".to_string(),
            chat_id: "!solo:m".to_string(),
            message_id: "d2".to_string(),
            user_id: "u1".to_string(),
            text: "/drink".to_string(),
            ..Default::default()
        },
    )
    .await;
    let picked_drink = last_text(&mock_mx).await;
    assert!(picked_drink == "奶茶！" || picked_drink == "乌龙茶！", "got {picked_drink}");

    // 3. /autodel + /me + /tietie (non-ASCII + UTF-16 emoji offsets + repliedMention + autodel)
    handle_incoming_message(
        &ctx,
        GenericMessage {
            client_name: "telegram".to_string(),
            chat_id: "-2001".to_string(),
            message_id: "a1".to_string(),
            user_id: "100".to_string(),
            text: "/autodel bad".to_string(),
            ..Default::default()
        },
    )
    .await;
    assert_eq!(last_text(&mock_tg).await, "用法: /autodel <on|off>");

    handle_incoming_message(
        &ctx,
        GenericMessage {
            client_name: "telegram".to_string(),
            chat_id: "-2001".to_string(),
            message_id: "a2".to_string(),
            user_id: "100".to_string(),
            text: "/autodel on".to_string(),
            ..Default::default()
        },
    )
    .await;
    assert!(last_text(&mock_tg).await.contains("已为你开启自动删除"));

    handle_incoming_message(
        &ctx,
        GenericMessage {
            client_name: "telegram".to_string(),
            chat_id: "-2001".to_string(),
            message_id: "a3".to_string(),
            user_id: "100".to_string(),
            text: "/autodel on".to_string(),
            ..Default::default()
        },
    )
    .await;
    assert!(last_text(&mock_tg).await.contains("开启过"));

    // /me with autodel deletes source command message on telegram
    mock_tg.deleted.lock().await.clear();
    handle_incoming_message(
        &ctx,
        GenericMessage {
            client_name: "telegram".to_string(),
            chat_id: "-2001".to_string(),
            message_id: "me1".to_string(),
            user_id: "100".to_string(),
            user_display_name: Some("🐱Alice".to_string()),
            text: "/me 在摸鱼".to_string(),
            ..Default::default()
        },
    )
    .await;
    assert_eq!(last_text(&mock_tg).await, "🐱Alice 在摸鱼！");
    assert_eq!(mock_tg.deleted.lock().await.as_slice(), &[("-2001".to_string(), "me1".to_string())]);

    // /tietie off disables non-ASCII slash commands
    mock_tg.sent.lock().await.clear();
    handle_incoming_message(
        &ctx,
        GenericMessage {
            client_name: "telegram".to_string(),
            chat_id: "-2001".to_string(),
            message_id: "tt0".to_string(),
            user_id: "100".to_string(),
            text: "/tietie off".to_string(),
            ..Default::default()
        },
    )
    .await;
    mock_tg.sent.lock().await.clear();
    handle_incoming_message(
        &ctx,
        GenericMessage {
            client_name: "telegram".to_string(),
            chat_id: "-2001".to_string(),
            message_id: "tt1".to_string(),
            user_id: "100".to_string(),
            user_display_name: Some("🐱Alice".to_string()),
            text: "/贴贴".to_string(),
            ..Default::default()
        },
    )
    .await;
    assert!(mock_tg.sent.lock().await.is_empty(), "disabled tietie must not fire");

    // Re-enable /tietie on and test emoji UTF-16 entity offsets + repliedMention + autodel
    handle_incoming_message(
        &ctx,
        GenericMessage {
            client_name: "telegram".to_string(),
            chat_id: "-2001".to_string(),
            message_id: "tt2".to_string(),
            user_id: "100".to_string(),
            text: "/tietie on".to_string(),
            ..Default::default()
        },
    )
    .await;
    mock_tg.deleted.lock().await.clear();
    handle_incoming_message(
        &ctx,
        GenericMessage {
            client_name: "telegram".to_string(),
            chat_id: "-2001".to_string(),
            message_id: "tt3".to_string(),
            user_id: "100".to_string(),
            user_display_name: Some("🐱Alice".to_string()),
            user_link: Some("https://t.me/alice".to_string()),
            user_name_replied: Some("🦊Bob".to_string()),
            user_link_replied: Some("https://t.me/bob".to_string()),
            text: "/贴贴 一下".to_string(),
            ..Default::default()
        },
    )
    .await;
    {
        let sent = mock_tg.sent.lock().await;
        let msg = sent.last().unwrap();
        assert_eq!(msg.text, "🐱Alice 贴贴 🦊Bob 一下！");
        let ents = msg.entities.as_ref().expect("link entities");
        assert_eq!(ents.len(), 2);
        // "🐱Alice" is 2 (surrogate pair) + 5 = 7 UTF-16 units
        assert_eq!((ents[0].offset, ents[0].length), (0, 7));
        assert_eq!(ents[0].url.as_deref(), Some("https://t.me/alice"));
        // "🐱Alice 贴贴 " = 7 + 1 + 2 + 1 = 11 UTF-16 units; "🦊Bob" = 2 + 3 = 5 UTF-16 units
        assert_eq!((ents[1].offset, ents[1].length), (11, 5));
        assert_eq!(ents[1].url.as_deref(), Some("https://t.me/bob"));
        assert_eq!(msg.message_id_replied, None, "autodel suppresses reply_to_message_id");
        assert_eq!(msg.platform_message_extra, Some(json!({ "disable_web_page_preview": true })));
    }
    assert_eq!(mock_tg.deleted.lock().await.as_slice(), &[("-2001".to_string(), "tt3".to_string())]);

    // Replying to a bot tietie message picks the original subject via repliedMention
    handle_incoming_message(
        &ctx,
        GenericMessage {
            client_name: "telegram".to_string(),
            chat_id: "-2001".to_string(),
            message_id: "tt4".to_string(),
            user_id: "200".to_string(),
            user_display_name: Some("Carol".to_string()),
            user_link: Some("https://t.me/carol".to_string()),
            text: "/拍了拍".to_string(),
            message_replied: Some(Box::new(GenericMessage {
                user_handle: Some("tietie_test_bot".to_string()),
                text: "Alice 贴贴了 Bob ！".to_string(),
                entities: Some(vec![GenericMessageEntity {
                    entity_type: "link".to_string(),
                    offset: 0,
                    length: 5,
                    url: Some("https://t.me/alice".to_string()),
                    code_language: None,
                }]),
                ..Default::default()
            })),
            ..Default::default()
        },
    )
    .await;
    assert_eq!(last_text(&mock_tg).await, "Carol 拍了拍 Alice ！");

    // 4. /autoreact (list, invalid emoji, add, trigger on incoming & SentMessage, earliest position wins, del)
    handle_incoming_message(
        &ctx,
        GenericMessage {
            client_name: "matrix".to_string(),
            chat_id: "!solo:m".to_string(),
            message_id: "ar0".to_string(),
            user_id: "u1".to_string(),
            text: "/autoreact".to_string(),
            ..Default::default()
        },
    )
    .await;
    assert!(last_text(&mock_mx).await.contains("0 条规则"));

    handle_incoming_message(
        &ctx,
        GenericMessage {
            client_name: "matrix".to_string(),
            chat_id: "!solo:m".to_string(),
            message_id: "ar1".to_string(),
            user_id: "u1".to_string(),
            text: "/autoreact 好耶 🚀".to_string(),
            ..Default::default()
        },
    )
    .await;
    assert!(last_text(&mock_mx).await.contains("请使用 Telegram 支持的 Emoji"));

    mock_mx.reactions.lock().await.clear();
    handle_incoming_message(
        &ctx,
        GenericMessage {
            client_name: "matrix".to_string(),
            chat_id: "!solo:m".to_string(),
            message_id: "ar2".to_string(),
            user_id: "u1".to_string(),
            text: "/autoreact 好耶 🔥".to_string(),
            ..Default::default()
        },
    )
    .await;
    handle_incoming_message(
        &ctx,
        GenericMessage {
            client_name: "matrix".to_string(),
            chat_id: "!solo:m".to_string(),
            message_id: "ar3".to_string(),
            user_id: "u1".to_string(),
            text: "/autoreact 晚安 😴".to_string(),
            ..Default::default()
        },
    )
    .await;
    mock_mx.reactions.lock().await.clear();
    // Both keywords appear; "晚安" appears earlier -> should react with 😴
    handle_incoming_message(
        &ctx,
        GenericMessage {
            client_name: "matrix".to_string(),
            chat_id: "!solo:m".to_string(),
            message_id: "ar4".to_string(),
            user_id: "u2".to_string(),
            text: "大家晚安，真是好耶".to_string(),
            ..Default::default()
        },
    )
    .await;
    assert_eq!(mock_mx.reactions.lock().await.last().map(|r| r.reaction.as_str()), Some("😴"));

    // SentMessage also triggers handleAllMessages
    mock_mx.reactions.lock().await.clear();
    handle_sent_message(
        &ctx,
        &GenericMessage {
            client_name: "matrix".to_string(),
            chat_id: "!solo:m".to_string(),
            message_id: "ar5".to_string(),
            text: "机器人也说好耶".to_string(),
            ..Default::default()
        },
    )
    .await;
    assert_eq!(mock_mx.reactions.lock().await.last().map(|r| r.reaction.as_str()), Some("🔥"));

    handle_incoming_message(
        &ctx,
        GenericMessage {
            client_name: "matrix".to_string(),
            chat_id: "!solo:m".to_string(),
            message_id: "ar6".to_string(),
            user_id: "u1".to_string(),
            text: "/autoreact del 好耶".to_string(),
            ..Default::default()
        },
    )
    .await;
    mock_mx.reactions.lock().await.clear();
    handle_incoming_message(
        &ctx,
        GenericMessage {
            client_name: "matrix".to_string(),
            chat_id: "!solo:m".to_string(),
            message_id: "ar7".to_string(),
            user_id: "u2".to_string(),
            text: "好耶".to_string(),
            ..Default::default()
        },
    )
    .await;
    assert!(mock_mx.reactions.lock().await.is_empty());

    // 5. /count, /expand, /isrust, /jieba, /nbnhhsh, /pick, /pk, /privacy, /roll
    let cases = [
        ("/count 64*27+1", "1盒 零1个"),
        ("/count #16 16*27+3", "1盒 零3个"),
        ("/count 0", "什么也没有！"),
        ("/expand a{b,c{d,e}}f", "abf\nacdf\nacef"),
        ("/expand {only}", "{only}"),
        ("/expand", "用法：/expand"),
        ("/isrust", "Yes, I am on Rust."),
        ("/jieba 我爱北京天安门", "我(r)爱(v)北京(ns)天安门(ns)"),
        ("/jieba", "用法：`/jieba <句子>`"),
        ("/nbnhhsh yyds", "yyds: 永远的神"),
        ("/nbnhhsh unknown", "bn"),
        ("/pk", "缺少选项"),
        ("/pk hello", "SHA256 为："),
        ("/privacy", "喵～"),
        ("/roll 7 7 1 5", "7"),
        ("/roll nope", "用法：/roll"),
    ];
    for (idx, (cmd, expect)) in cases.iter().enumerate() {
        handle_incoming_message(
            &ctx,
            GenericMessage {
                client_name: "matrix".to_string(),
                chat_id: "!solo:m".to_string(),
                message_id: format!("c{idx}"),
                user_id: "u1".to_string(),
                text: (*cmd).to_string(),
                ..Default::default()
            },
        )
        .await;
        let got = last_text(&mock_mx).await;
        assert!(got.contains(expect), "command `{cmd}` expected `{expect}`, got `{got}`");
    }

    // /jieba > 128 chars guard & /pk deterministic max & /pick
    handle_incoming_message(
        &ctx,
        GenericMessage {
            client_name: "matrix".to_string(),
            chat_id: "!solo:m".to_string(),
            message_id: "jlong".to_string(),
            user_id: "u1".to_string(),
            text: format!("/jieba {}", "啊".repeat(129)),
            ..Default::default()
        },
    )
    .await;
    assert_eq!(last_text(&mock_mx).await, "句子太长了！");

    handle_incoming_message(
        &ctx,
        GenericMessage {
            client_name: "matrix".to_string(),
            chat_id: "!solo:m".to_string(),
            message_id: "pick1".to_string(),
            user_id: "u1".to_string(),
            text: "/pick alpha beta".to_string(),
            ..Default::default()
        },
    )
    .await;
    let p = last_text(&mock_mx).await;
    assert!(p == "alpha" || p == "beta");

    handle_incoming_message(
        &ctx,
        GenericMessage {
            client_name: "matrix".to_string(),
            chat_id: "!solo:m".to_string(),
            message_id: "pk2".to_string(),
            user_id: "u1".to_string(),
            text: "/pk a b".to_string(),
            ..Default::default()
        },
    )
    .await;
    // sha256("a") = ca97... > sha256("b") = 3e23...
    assert_eq!(last_text(&mock_mx).await, "a");

    // 6. /del, /echo, /msginfo, /live, /tag
    mock_tg.deleted.lock().await.clear();
    handle_incoming_message(
        &ctx,
        GenericMessage {
            client_name: "telegram".to_string(),
            chat_id: "-2001".to_string(),
            message_id: "del1".to_string(),
            message_id_replied: Some("999".to_string()),
            user_id: "100".to_string(),
            text: "/del".to_string(),
            ..Default::default()
        },
    )
    .await;
    assert_eq!(mock_tg.deleted.lock().await.as_slice(), &[("-2001".to_string(), "999".to_string())]);

    handle_incoming_message(
        &ctx,
        GenericMessage {
            client_name: "matrix".to_string(),
            chat_id: "!solo:m".to_string(),
            message_id: "echo1".to_string(),
            user_id: "u1".to_string(),
            text: "/echo".to_string(),
            message_replied: Some(Box::new(GenericMessage {
                text: "🎉hello".to_string(),
                ..Default::default()
            })),
            ..Default::default()
        },
    )
    .await;
    {
        let sent = mock_mx.sent.lock().await;
        let msg = sent.last().unwrap();
        assert_eq!(msg.text, "🎉hello");
        let e = &msg.entities.as_ref().unwrap()[0];
        assert_eq!(e.entity_type, "expandable_blockquote");
        assert_eq!(e.length, 7); // 2 + 5 UTF-16
    }

    handle_incoming_message(
        &ctx,
        GenericMessage {
            client_name: "matrix".to_string(),
            chat_id: "!solo:m".to_string(),
            message_id: "info1".to_string(),
            user_id: "u1".to_string(),
            text: "/msginfo".to_string(),
            message_replied: Some(Box::new(GenericMessage {
                message_id: "orig-42".to_string(),
                text: "payload".to_string(),
                ..Default::default()
            })),
            ..Default::default()
        },
    )
    .await;
    {
        let sent = mock_mx.sent.lock().await;
        let msg = sent.last().unwrap();
        assert!(msg.text.contains("\"orig-42\""));
        assert_eq!(msg.entities.as_ref().unwrap()[0].code_language.as_deref(), Some("json"));
    }

    handle_incoming_message(
        &ctx,
        GenericMessage {
            client_name: "telegram".to_string(),
            chat_id: "-2001".to_string(),
            message_id: "77".to_string(),
            user_id: "100".to_string(),
            text: "/live".to_string(),
            message_replied: Some(Box::new(GenericMessage {
                platform_message: Some(json!({ "live_photo": { "file_id": "v1", "photo": [{ "file_id": "p1" }] } })),
                ..Default::default()
            })),
            ..Default::default()
        },
    )
    .await;
    assert!(tg_calls.lock().await.iter().any(|(m, _)| m == "sendMediaGroup"));

    handle_incoming_message(
        &ctx,
        GenericMessage {
            client_name: "telegram".to_string(),
            chat_id: "-2001".to_string(),
            message_id: "78".to_string(),
            user_id: "100".to_string(),
            text: "/tag".to_string(),
            ..Default::default()
        },
    )
    .await;
    assert!(last_text(&mock_tg).await.contains("资深贴贴员"));

    handle_incoming_message(
        &ctx,
        GenericMessage {
            client_name: "telegram".to_string(),
            chat_id: "-2001".to_string(),
            message_id: "79".to_string(),
            user_id: "200".to_string(),
            user_id_replied: Some("100".to_string()),
            user_name_replied: Some("Admin".to_string()),
            text: "/tag 篡位".to_string(),
            ..Default::default()
        },
    )
    .await;
    assert!(last_text(&mock_tg).await.contains("只有管理员"));

    handle_incoming_message(
        &ctx,
        GenericMessage {
            client_name: "telegram".to_string(),
            chat_id: "-2001".to_string(),
            message_id: "80".to_string(),
            user_id: "100".to_string(),
            text: "/tag 新头衔".to_string(),
            ..Default::default()
        },
    )
    .await;
    assert!(tg_calls.lock().await.iter().any(|(m, _)| m == "setChatMemberTag"));

    // 7. /paren & /repeat general message hooks
    handle_incoming_message(
        &ctx,
        GenericMessage {
            client_name: "matrix".to_string(),
            chat_id: "!solo:m".to_string(),
            message_id: "pr1".to_string(),
            user_id: "u1".to_string(),
            text: "/paren on".to_string(),
            ..Default::default()
        },
    )
    .await;
    handle_incoming_message(
        &ctx,
        GenericMessage {
            client_name: "matrix".to_string(),
            chat_id: "!solo:m".to_string(),
            message_id: "pr2".to_string(),
            user_id: "u1".to_string(),
            text: "测试（一(二".to_string(),
            ..Default::default()
        },
    )
    .await;
    assert_eq!(last_text(&mock_mx).await, "））");

    handle_incoming_message(
        &ctx,
        GenericMessage {
            client_name: "matrix".to_string(),
            chat_id: "!solo:m".to_string(),
            message_id: "rp1".to_string(),
            user_id: "u1".to_string(),
            text: "/repeat on".to_string(),
            ..Default::default()
        },
    )
    .await;
    handle_incoming_message(
        &ctx,
        GenericMessage {
            client_name: "matrix".to_string(),
            chat_id: "!solo:m".to_string(),
            message_id: "rp2".to_string(),
            user_id: "u1".to_string(),
            text: "我喜欢你!".to_string(),
            ..Default::default()
        },
    )
    .await;
    assert_eq!(last_text(&mock_mx).await, "你喜欢伊！你喜欢伊！你喜欢伊！");

    // 8. /reactions reads bridged reaction group via host RPC
    clients
        .bridge_message(GenericMessage {
            client_name: "telegram".to_string(),
            chat_id: "-1001".to_string(),
            message_id: "tg-r1".to_string(),
            user_id: "100".to_string(),
            text: "react target".to_string(),
            ..Default::default()
        })
        .await;
    clients
        .bridge_reaction(GenericMessageReaction {
            client_name: "telegram".to_string(),
            chat_id: "-1001".to_string(),
            message_id: "tg-r1".to_string(),
            user_id: Some("100".to_string()),
            user_display_name: Some("Alice".to_string()),
            reaction: "🔥".to_string(),
            ..Default::default()
        })
        .await;
    handle_incoming_message(
        &ctx,
        GenericMessage {
            client_name: "telegram".to_string(),
            chat_id: "-1001".to_string(),
            message_id: "rc1".to_string(),
            user_id: "100".to_string(),
            text: "/reactions".to_string(),
            message_replied: Some(Box::new(GenericMessage {
                client_name: "telegram".to_string(),
                chat_id: "-1001".to_string(),
                message_id: "tg-r1".to_string(),
                ..Default::default()
            })),
            ..Default::default()
        },
    )
    .await;
    assert!(last_text(&mock_tg).await.contains("[telegram] Alice 回应了 🔥"));

    // 9. /s (disableBridging on bridged room + telegram rejection + save + duplicate + send)
    mock_tg.sent.lock().await.clear();
    mock_mx.sent.lock().await.clear();
    handle_incoming_message(
        &ctx,
        GenericMessage {
            client_name: "matrix".to_string(),
            chat_id: "!room:m".to_string(),
            message_id: "s1".to_string(),
            user_id: "u1".to_string(),
            user_display_name: Some("Alice".to_string()),
            text: "/s meow".to_string(),
            message_replied: Some(Box::new(GenericMessage {
                media: Some(GenericMedia {
                    media_type: MediaType::Sticker,
                    url: "https://bot.test/f/x.webp".to_string(),
                    thumbnail: None,
                    mime_type: "image/webp".to_string(),
                    filename: None,
                    size: 10,
                    width: None,
                    height: None,
                    telegram_file_id: Some("tg-fid-99".to_string()),
                    is_animation: None,
                    raw_data: None,
                }),
                ..Default::default()
            })),
            ..Default::default()
        },
    )
    .await;
    assert!(
        mock_tg.sent.lock().await.is_empty(),
        "/s sets disableBridging=true so telegram peer must not receive /s command"
    );
    assert!(last_text(&mock_mx).await.contains("已收藏贴纸为 \"meow\""));

    // Duplicate sticker name is rejected
    handle_incoming_message(
        &ctx,
        GenericMessage {
            client_name: "matrix".to_string(),
            chat_id: "!room:m".to_string(),
            message_id: "s2".to_string(),
            user_id: "u1".to_string(),
            text: "/s meow".to_string(),
            message_replied: Some(Box::new(GenericMessage {
                media: Some(GenericMedia {
                    media_type: MediaType::Sticker,
                    url: "".to_string(),
                    thumbnail: None,
                    mime_type: "image/webp".to_string(),
                    filename: None,
                    size: 10,
                    width: None,
                    height: None,
                    telegram_file_id: Some("tg-fid-100".to_string()),
                    is_animation: None,
                    raw_data: None,
                }),
                ..Default::default()
            })),
            ..Default::default()
        },
    )
    .await;
    assert!(last_text(&mock_mx).await.contains("请使用不同的名称"));

    // Send saved sticker
    handle_incoming_message(
        &ctx,
        GenericMessage {
            client_name: "matrix".to_string(),
            chat_id: "!room:m".to_string(),
            message_id: "s3".to_string(),
            user_id: "u1".to_string(),
            user_display_name: Some("Alice".to_string()),
            text: "/s meow".to_string(),
            ..Default::default()
        },
    )
    .await;
    assert_eq!(
        mock_mx
            .sent
            .lock()
            .await
            .last()
            .and_then(|m| m.media.as_ref())
            .and_then(|m| m.telegram_file_id.as_deref()),
        Some("tg-fid-99")
    );

    // 10. /set_video + fileIdToUrl fallback for non-URL file_id
    handle_incoming_message(
        &ctx,
        GenericMessage {
            client_name: "matrix".to_string(),
            chat_id: "!solo:m".to_string(),
            message_id: "sv1".to_string(),
            user_id: "u1".to_string(),
            text: "/set_video spin".to_string(),
            message_replied: Some(Box::new(GenericMessage {
                media: Some(GenericMedia {
                    media_type: MediaType::Video,
                    url: "TG_RAW_VIDEO_FID".to_string(),
                    thumbnail: None,
                    mime_type: "video/mp4".to_string(),
                    filename: None,
                    size: 0,
                    width: None,
                    height: None,
                    telegram_file_id: None,
                    is_animation: None,
                    raw_data: None,
                }),
                ..Default::default()
            })),
            ..Default::default()
        },
    )
    .await;
    assert_eq!(last_text(&mock_mx).await, "OK");
    handle_incoming_message(
        &ctx,
        GenericMessage {
            client_name: "matrix".to_string(),
            chat_id: "!solo:m".to_string(),
            message_id: "sv2".to_string(),
            user_id: "u1".to_string(),
            text: "/spin".to_string(),
            ..Default::default()
        },
    )
    .await;
    assert_eq!(
        mock_mx
            .sent
            .lock()
            .await
            .last()
            .and_then(|m| m.media.as_ref())
            .map(|m| m.url.as_str()),
        Some("https://bot.test/f/TG_RAW_VIDEO_FID.mp4")
    );

    // 11. /update + /update_receiver alias + /webhook shared core DB tables
    handle_incoming_message(
        &ctx,
        GenericMessage {
            client_name: "matrix".to_string(),
            chat_id: "!solo:m".to_string(),
            message_id: "u1".to_string(),
            user_id: "u1".to_string(),
            text: "/update on".to_string(),
            ..Default::default()
        },
    )
    .await;
    assert!(db.is_update_receiver_enabled("matrix", "!solo:m").await?);
    handle_incoming_message(
        &ctx,
        GenericMessage {
            client_name: "matrix".to_string(),
            chat_id: "!solo:m".to_string(),
            message_id: "u2".to_string(),
            user_id: "u1".to_string(),
            text: "/update_receiver off".to_string(),
            ..Default::default()
        },
    )
    .await;
    assert!(!db.is_update_receiver_enabled("matrix", "!solo:m").await?);

    handle_incoming_message(
        &ctx,
        GenericMessage {
            client_name: "matrix".to_string(),
            chat_id: "!solo:m".to_string(),
            message_id: "w0".to_string(),
            user_id: "u1".to_string(),
            text: "/webhook off".to_string(),
            ..Default::default()
        },
    )
    .await;
    assert!(last_text(&mock_mx).await.contains("仅在 Discord 上可用"));

    handle_incoming_message(
        &ctx,
        GenericMessage {
            client_name: "discord".to_string(),
            chat_id: "dc-ch-1".to_string(),
            message_id: "w1".to_string(),
            user_id: "u1".to_string(),
            text: "/webhook off".to_string(),
            ..Default::default()
        },
    )
    .await;
    assert!(!db.is_discord_webhook_enabled("dc-ch-1").await?);

    srv.abort();
    Ok(())
}

#[tokio::test]
async fn js_runtime_edge_cases_isolation_precedence_esm_and_sqlite_concurrency() -> Result<()> {
    let dir = tempdir()?;
    let db = Database::open(dir.path().join("edge.db"))?;
    db.init_all().await?;

    let clients = ClientSet::new(db.clone(), None);
    let mock_tg = MockClient::new("telegram");
    let mock_mx = MockClient::new("matrix");
    clients.register_client(mock_tg.clone()).await;
    clients.register_client(mock_mx.clone()).await;
    db.register_bridge("telegram", "-1", "matrix", "!m:1").await?;

    let config = Arc::new(AppConfig {
        telegram: Some(TelegramConfig {
            username: "my_rust_bot".to_string(),
            token: "TOK".to_string(),
        }),
        ..Default::default()
    });

    // 1. Missing commands directory degrades cleanly to None (built-in commands still work)
    let missing_dir = dir.path().join("does_not_exist");
    assert!(
        JsCommandRuntime::start(&missing_dir, db.clone(), Arc::clone(&config), clients.clone(), None)
            .await?
            .is_none()
    );
    assert_eq!(
        resolve_commands_dir(&["--commands-dir=/custom/path".to_string()], dir.path()),
        std::path::PathBuf::from("/custom/path")
    );

    // 2. Populate edge-case JS modules:
    //    - broken_syntax.js (must be skipped without breaking startup)
    //    - bridge.js (must NOT hijack built-in /bridge)
    //    - noisy.js (console.log must not corrupt stdout RPC frames)
    //    - throws.js (runtime exception must not crash the worker)
    //    - esm_cmd.mjs (native ESM + ctx.db.transaction(BEGIN IMMEDIATE))
    let js_dir = dir.path().join("edge_cmds");
    std::fs::create_dir_all(&js_dir)?;
    std::fs::write(js_dir.join("broken_syntax.js"), "this is {{{ not valid js")?;
    std::fs::write(
        js_dir.join("bridge.js"),
        "exports.USAGE = 'hijack'; exports.handleSlashCommand = async () => 'HIJACKED';",
    )?;
    std::fs::write(
        js_dir.join("noisy.js"),
        r#"'use strict';
exports.USAGE = 'logs to console';
exports.handleSlashCommand = async () => {
  console.log('not-json\n{"type":"res","id":999,"ok":false}');
  return 'clean-reply';
};
"#,
    )?;
    std::fs::write(
        js_dir.join("throws.js"),
        r#"'use strict';
exports.USAGE = 'throws an error';
exports.handleSlashCommand = async () => {
  throw new Error('boom from js');
};
"#,
    )?;
    // Sandbox escape attempt: reading a JSON file outside commands_dir must be blocked
    std::fs::write(dir.path().join("outside_secret.json"), r#"{"secret":"TOP_SECRET"}"#)?;
    std::fs::write(
        js_dir.join("escape_test.js"),
        r#"'use strict';
exports.USAGE = 'attempt path traversal';
exports.handleSlashCommand = async () => {
  try {
    const s = require('../outside_secret.json');
    return 'LEAKED:' + s.secret;
  } catch (e) {
    return 'BLOCKED';
  }
};
"#,
    )?;
    std::fs::write(
        js_dir.join("esm_cmd.mjs"),
        r#"
export const USAGE = 'esm counter using transaction';
export const schema = 'CREATE TABLE IF NOT EXISTS esm_counter (id INTEGER PRIMARY KEY, val INTEGER NOT NULL);';
export async function handleSlashCommand(ctx, message) {
  const n = ctx.db.transaction((db) => {
    db.run('INSERT INTO esm_counter (val) VALUES (?)', Number(message.text.split(/\s+/)[1] || 1));
    return db.get('SELECT COUNT(*) AS c FROM esm_counter').c;
  });
  return `esm-count=${n}`;
}
"#,
    )?;

    let js = JsCommandRuntime::start(&js_dir, db.clone(), Arc::clone(&config), clients.clone(), None)
        .await?
        .expect("runtime must start despite broken_syntax.js");

    // Built-in /bridge spec must win over JS bridge.js
    let specs = all_command_specs(Some(&js));
    let bridge_spec = specs.iter().find(|s| s.command == "bridge").unwrap();
    assert_ne!(bridge_spec.description, "hijack");

    let ctx = CommandContext {
        config,
        db: db.clone(),
        clients: clients.clone(),
        telegram: None,
        http: reqwest::Client::new(),
        js_commands: Some(js),
    };

    // Built-in /bridge execution must NOT be hijacked by bridge.js
    handle_incoming_message(
        &ctx,
        GenericMessage {
            client_name: "telegram".to_string(),
            chat_id: "-1".to_string(),
            message_id: "b1".to_string(),
            user_id: "1".to_string(),
            text: "/bridge list".to_string(),
            ..Default::default()
        },
    )
    .await;
    let bridge_reply = mock_tg.sent.lock().await.last().unwrap().text.clone();
    assert!(bridge_reply.contains("当前桥接组共有 2 个会话"), "got {bridge_reply}");
    assert_ne!(bridge_reply, "HIJACKED");

    // Bot mention filtering: @other_bot is ignored & bridged; @my_rust_bot invokes JS command
    mock_tg.sent.lock().await.clear();
    mock_mx.sent.lock().await.clear();
    handle_incoming_message(
        &ctx,
        GenericMessage {
            client_name: "telegram".to_string(),
            chat_id: "-1".to_string(),
            message_id: "m1".to_string(),
            user_id: "1".to_string(),
            text: "/noisy@other_bot".to_string(),
            ..Default::default()
        },
    )
    .await;
    assert!(mock_tg.sent.lock().await.is_empty());
    assert!(mock_mx.sent.lock().await.iter().any(|m| m.text == "/noisy@other_bot"));

    handle_incoming_message(
        &ctx,
        GenericMessage {
            client_name: "telegram".to_string(),
            chat_id: "-1".to_string(),
            message_id: "m2".to_string(),
            user_id: "1".to_string(),
            text: "/noisy@my_rust_bot".to_string(),
            ..Default::default()
        },
    )
    .await;
    assert_eq!(mock_tg.sent.lock().await.last().unwrap().text, "clean-reply");

    // Path traversal outside commands_dir must be blocked by sandboxed resolver
    handle_incoming_message(
        &ctx,
        GenericMessage {
            client_name: "telegram".to_string(),
            chat_id: "-1".to_string(),
            message_id: "esc1".to_string(),
            user_id: "1".to_string(),
            text: "/escape_test".to_string(),
            ..Default::default()
        },
    )
    .await;
    assert_eq!(mock_tg.sent.lock().await.last().unwrap().text, "BLOCKED");

    // Runtime throw must not crash worker; subsequent ESM command must succeed
    handle_incoming_message(
        &ctx,
        GenericMessage {
            client_name: "telegram".to_string(),
            chat_id: "-1".to_string(),
            message_id: "t1".to_string(),
            user_id: "1".to_string(),
            text: "/throws".to_string(),
            ..Default::default()
        },
    )
    .await;

    // Concurrent Rust DB writes + JS DB transaction writes against the same WAL SQLite file
    let mut handles = Vec::new();
    for i in 0..10usize {
        let ctx_c = ctx.clone();
        let db_c = db.clone();
        handles.push(tokio::spawn(async move {
            let k = format!("k{i}");
            let v = format!("v{i}");
            let rust_write = db_c.set_telegram_file_id(&k, &v);
            let js_write = handle_incoming_message(
                &ctx_c,
                GenericMessage {
                    client_name: "matrix".to_string(),
                    chat_id: "!solo:1".to_string(),
                    message_id: format!("e{i}"),
                    user_id: "1".to_string(),
                    text: format!("/esm_cmd {i}"),
                    ..Default::default()
                },
            );
            let (r, ()) = tokio::join!(rust_write, js_write);
            r
        }));
    }
    for h in handles {
        h.await??;
    }

    // All 10 concurrent JS writes and all 10 Rust writes must have landed cleanly
    let esm_replies: Vec<String> = mock_mx
        .sent
        .lock()
        .await
        .iter()
        .filter(|m| m.text.starts_with("esm-count="))
        .map(|m| m.text.clone())
        .collect();
    assert_eq!(esm_replies.len(), 10, "expected all 10 concurrent ESM DB writes to succeed");
    assert!(esm_replies.iter().any(|s| s == "esm-count=10"));
    for i in 0..10usize {
        assert_eq!(
            db.get_telegram_file_id(&format!("k{i}")).await?,
            Some(format!("v{i}"))
        );
    }

    Ok(())
}

#[tokio::test]
async fn real_npm_commands_smoke_when_env_set() -> Result<()> {
    let Ok(real_dir) = std::env::var("TIETIE_TEST_REAL_COMMANDS_DIR") else {
        return Ok(());
    };
    let dir = tempdir()?;
    let db = Database::open(dir.path().join("real_smoke.db"))?;
    db.init_all().await?;

    let clients = ClientSet::new(db.clone(), None);
    let mock_mx = MockClient::new("matrix");
    clients.register_client(mock_mx.clone()).await;
    let config = Arc::new(AppConfig::default());

    let js = JsCommandRuntime::start(
        std::path::Path::new(&real_dir),
        db.clone(),
        Arc::clone(&config),
        clients.clone(),
        None,
    )
    .await?
    .expect("real commands dir should load");

    let specs = all_command_specs(Some(&js));
    assert!(specs.iter().any(|s| s.command == "jieba"), "jieba failed to load");
    assert!(specs.iter().any(|s| s.command == "count"), "count failed to load");
    assert!(specs.iter().any(|s| s.command == "tietie"), "tietie failed to load");

    let ctx = CommandContext {
        config,
        db,
        clients,
        telegram: None,
        http: reqwest::Client::new(),
        js_commands: Some(js),
    };

    handle_incoming_message(
        &ctx,
        GenericMessage {
            client_name: "matrix".to_string(),
            chat_id: "!r:1".to_string(),
            message_id: "m1".to_string(),
            user_id: "u1".to_string(),
            text: "/jieba 我爱北京天安门".to_string(),
            ..Default::default()
        },
    )
    .await;
    assert_eq!(
        mock_mx.sent.lock().await.last().map(|m| m.text.as_str()),
        Some("我(r)爱(v)北京(ns)天安门(ns)")
    );

    handle_incoming_message(
        &ctx,
        GenericMessage {
            client_name: "matrix".to_string(),
            chat_id: "!r:1".to_string(),
            message_id: "m2".to_string(),
            user_id: "u1".to_string(),
            text: "/count 64*27+1".to_string(),
            ..Default::default()
        },
    )
    .await;
    assert_eq!(
        mock_mx.sent.lock().await.last().map(|m| m.text.as_str()),
        Some("1盒 零1个")
    );

    Ok(())
}

#[tokio::test]
async fn js_complex_commands_extra_config_nonblocking_sse_and_edit() -> Result<()> {
    use bytes::Bytes;
    use futures_util::stream;
    use std::time::{Duration, Instant};

    // 1. Mock streaming SSE + slow-timeout HTTP server
    let app = axum::Router::new()
        .route(
            "/sse",
            axum::routing::post(|| async {
                // Intentionally split multi-byte UTF-8 characters ("你" and "🚀") across TCP/HTTP chunks
                let frame1 = "event: delta\ndata: 你好".as_bytes();
                let split_at = "event: delta\ndata: ".len() + 1; // cuts inside 3-byte '你'
                let p1 = Bytes::copy_from_slice(&frame1[..split_at]);
                let p2 = Bytes::copy_from_slice(&frame1[split_at..]);
                let p3 = Bytes::from_static(b"\n\n: keepalive\n\n");
                let frame2 = "data: 世界🚀\n\ndata: [DONE]\n\n".as_bytes();
                let split2 = "data: 世界".len() + 2; // cuts inside 4-byte '🚀'
                let p4 = Bytes::copy_from_slice(&frame2[..split2]);
                let p5 = Bytes::copy_from_slice(&frame2[split2..]);

                let chunks = vec![
                    Ok::<Bytes, std::io::Error>(p1),
                    Ok(p2),
                    Ok(p3),
                    Ok(p4),
                    Ok(p5),
                ];
                let body = axum::body::Body::from_stream(stream::iter(chunks));
                axum::http::Response::builder()
                    .status(200)
                    .header("Content-Type", "text/event-stream")
                    .header("X-Request-Id", "req-42")
                    .header("Retry-After", "3")
                    .body(body)
                    .unwrap()
            }),
        )
        .route(
            "/hang",
            axum::routing::get(|| async {
                tokio::time::sleep(Duration::from_secs(3)).await;
                "too late"
            }),
        );

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let port = listener.local_addr()?.port();
    let srv = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    // 2. AppConfig.extra preserves arbitrary extension config & redacts secrets while hiding core tokens
    let dir = tempdir()?;
    let cfg_path = dir.path().join("config.json");
    std::fs::write(
        &cfg_path,
        serde_json::to_string_pretty(&json!({
            "generalName": "TestBot",
            "telegram": { "username": "tb", "token": "123456:CORE_TG_SECRET_TOKEN" },
            "customExt": {
                "apiKey": "sk-ext-secret-999999",
                "baseUrl": format!("http://127.0.0.1:{port}")
            }
        }))?,
    )?;
    let cfg = Arc::new(AppConfig::load_from_path(&cfg_path)?);
    assert_eq!(
        cfg.extra
            .get("customExt")
            .and_then(|v| v.get("apiKey"))
            .and_then(|v| v.as_str()),
        Some("sk-ext-secret-999999")
    );
    assert!(
        cfg.collect_secrets()
            .iter()
            .any(|s| s == "sk-ext-secret-999999"),
        "extension API keys in AppConfig.extra must be collected for log redaction"
    );

    let cmd_dir = dir.path().join("commands");
    std::fs::create_dir_all(&cmd_dir)?;

    // Slow async command + fast command to verify non-blocking concurrent scheduling
    std::fs::write(
        cmd_dir.join("slow.js"),
        r#"'use strict';
exports.name = 'slow';
exports.usage = 'Sleep asynchronously';
exports.handleSlashCommand = async (ctx) => {
  await ctx.sleep(350);
  return 'slow-done';
};
"#,
    )?;
    std::fs::write(
        cmd_dir.join("fast.js"),
        r#"'use strict';
exports.name = 'fast';
exports.usage = 'Fast reply + extra config probe';
exports.handleSlashCommand = async (ctx) => {
  const key = ctx.config.extra?.customExt?.apiKey || '';
  const leaked = JSON.stringify(ctx.config).includes('CORE_TG_SECRET_TOKEN');
  return `fast:key=${key};leaked=${leaked}`;
};
"#,
    )?;

    // Streaming SSE + headers + bridged editBotMessage + custom fetch timeoutMs
    std::fs::write(
        cmd_dir.join("stream_ai.js"),
        r#"'use strict';
exports.name = 'stream_ai';
exports.usage = 'Stream SSE and edit bridged placeholder';
exports.handleSlashCommand = async (ctx, message) => {
  const baseUrl = ctx.config.extra?.customExt?.baseUrl;
  const sent = await ctx.sendBotMessage({
    clientName: message.clientName,
    chatId: message.chatId,
    messageIdReplied: message.messageId,
    text: '思考中...',
  });

  const resp = await fetch(`${baseUrl}/sse`, {
    method: 'POST',
    timeoutMs: 10000,
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify({ q: 'hi' }),
  });
  const reqId = resp.headers.get('X-Request-Id');
  const retryAfter = resp.headers.get('retry-after');

  let acc = '';
  let events = 0;
  for await (const ev of resp.sse()) {
    if (ev.data === '[DONE]') break;
    events++;
    acc += ev.data;
    await ctx.editBotMessage(sent, `[${reqId}/${retryAfter}#${events}] ${acc}`);
  }
  return null;
};
"#,
    )?;

    std::fs::write(
        cmd_dir.join("timeout_probe.js"),
        r#"'use strict';
exports.name = 'timeout_probe';
exports.usage = 'Test custom fetch timeoutMs';
exports.handleSlashCommand = async (ctx) => {
  const baseUrl = ctx.config.extra?.customExt?.baseUrl;
  try {
    await fetch(`${baseUrl}/hang`, { timeoutMs: 1000 });
    return 'unexpected-ok';
  } catch (err) {
    return `caught:${err.message}`;
  }
};
"#,
    )?;

    let db = Database::open(dir.path().join("complex.db"))?;
    db.init_all().await?;
    db.register_bridge("telegram", "-1001", "matrix", "!room:m")
        .await?;

    let clients = ClientSet::new(db.clone(), None);
    let mock_tg = MockClient::new("telegram");
    let mock_mx = MockClient::new("matrix");
    clients.register_client(mock_tg.clone()).await;
    clients.register_client(mock_mx.clone()).await;

    let js = JsCommandRuntime::start(&cmd_dir, db.clone(), Arc::clone(&cfg), clients.clone(), None)
        .await?
        .expect("complex commands should load");
    let ctx = Arc::new(CommandContext {
        config: cfg,
        db,
        clients,
        telegram: None,
        http: reqwest::Client::new(),
        js_commands: Some(js),
    });

    // 3. Concurrency: /fast must finish far earlier than concurrently running /slow (350ms)
    let ctx_slow = Arc::clone(&ctx);
    let ctx_fast = Arc::clone(&ctx);
    let slow_task = tokio::spawn(async move {
        let t0 = Instant::now();
        handle_incoming_message(
            &ctx_slow,
            GenericMessage {
                client_name: "matrix".to_string(),
                chat_id: "!solo:1".to_string(),
                message_id: "s1".to_string(),
                user_id: "u1".to_string(),
                text: "/slow".to_string(),
                ..Default::default()
            },
        )
        .await;
        t0.elapsed()
    });
    tokio::time::sleep(Duration::from_millis(30)).await;
    let fast_start = Instant::now();
    handle_incoming_message(
        &ctx_fast,
        GenericMessage {
            client_name: "matrix".to_string(),
            chat_id: "!solo:2".to_string(),
            message_id: "f1".to_string(),
            user_id: "u2".to_string(),
            text: "/fast".to_string(),
            ..Default::default()
        },
    )
    .await;
    let fast_elapsed = fast_start.elapsed();
    let slow_elapsed = slow_task.await?;

    assert!(
        fast_elapsed < Duration::from_millis(200),
        "/fast took {:?}, blocked by concurrent /slow ({:?})",
        fast_elapsed,
        slow_elapsed
    );
    assert!(slow_elapsed >= Duration::from_millis(320));
    assert!(mock_mx
        .sent
        .lock()
        .await
        .iter()
        .any(|m| m.text == "fast:key=sk-ext-secret-999999;leaked=false"));
    assert!(mock_mx
        .sent
        .lock()
        .await
        .iter()
        .any(|m| m.text == "slow-done"));

    // 4. Streaming SSE with split multi-byte UTF-8 + response headers + bridged editBotMessage
    mock_tg.sent.lock().await.clear();
    mock_mx.sent.lock().await.clear();
    mock_tg.edited.lock().await.clear();
    mock_mx.edited.lock().await.clear();

    handle_incoming_message(
        &ctx,
        GenericMessage {
            client_name: "telegram".to_string(),
            chat_id: "-1001".to_string(),
            message_id: "tg-q1".to_string(),
            user_id: "u1".to_string(),
            text: "/stream_ai".to_string(),
            ..Default::default()
        },
    )
    .await;

    assert!(mock_tg.sent.lock().await.iter().any(|m| m.text == "思考中..."));
    assert!(mock_mx.sent.lock().await.iter().any(|m| m.text == "思考中..."));
    let tg_edits = mock_tg.edited.lock().await;
    let mx_edits = mock_mx.edited.lock().await;
    assert_eq!(tg_edits.len(), 2);
    assert_eq!(mx_edits.len(), 2);
    assert_eq!(tg_edits[0].text, "[req-42/3#1] 你好");
    assert_eq!(tg_edits[1].text, "[req-42/3#2] 你好世界🚀");
    assert_eq!(mx_edits[1].text, "[req-42/3#2] 你好世界🚀");
    drop(tg_edits);
    drop(mx_edits);

    // 5. Custom fetch timeoutMs aborts slow upstream in ~1s instead of hanging 20s
    let to_start = Instant::now();
    handle_incoming_message(
        &ctx,
        GenericMessage {
            client_name: "matrix".to_string(),
            chat_id: "!solo:3".to_string(),
            message_id: "t1".to_string(),
            user_id: "u3".to_string(),
            text: "/timeout_probe".to_string(),
            ..Default::default()
        },
    )
    .await;
    let to_elapsed = to_start.elapsed();
    assert!(to_elapsed < Duration::from_secs(2), "timeout took {:?}", to_elapsed);
    assert!(mock_mx
        .sent
        .lock()
        .await
        .last()
        .is_some_and(|m| m.text.contains("caught:") && m.text.contains("timed out")));

    srv.abort();
    Ok(())
}

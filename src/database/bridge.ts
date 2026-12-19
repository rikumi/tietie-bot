import crypto from 'node:crypto';
import { Mutex } from 'await-semaphore';
import { getDatabase, type IDatabase } from '.';

export interface BridgedChat {
  clientName: string;
  chatId: string;
}

export interface BridgeGroup {
  groupId: string;
  members: BridgedChat[];
}

export interface RegisterBridgeResult extends BridgeGroup {
  merged: boolean;
  alreadyInSameGroup: boolean;
}

export interface RemoveBridgeResult {
  removed: boolean;
  dissolved: boolean;
}

export interface BridgeMigrationReport {
  legacyRowCount: number;
  groups: BridgeGroup[];
}

const bridgeMutex = new Mutex();
let initialized = false;
let lastMigrationReport: BridgeMigrationReport | undefined;

const chatKey = (clientName: string, chatId: string) => `${clientName}\0${chatId}`;
const parseChatKey = (key: string): BridgedChat => {
  const sep = key.indexOf('\0');
  return { clientName: key.slice(0, sep), chatId: key.slice(sep + 1) };
};

const withBridgeTransaction = async <T>(fn: (db: IDatabase) => Promise<T>): Promise<T> =>
  await bridgeMutex.use(async () => {
    const db = await getDatabase();
    await db.run('BEGIN IMMEDIATE');
    try {
      const result = await fn(db);
      await db.run('COMMIT');
      return result;
    } catch (e) {
      await db.run('ROLLBACK').catch(() => {});
      throw e;
    }
  });

const queryAllGroups = async (db: IDatabase): Promise<BridgeGroup[]> => {
  const rows = await db.all<{ group_id: string; client_name: string; chat_id: string }>(
    `SELECT group_id, client_name, chat_id FROM bridge_v2 ORDER BY group_id, client_name, chat_id`,
  );
  const byGroup = new Map<string, BridgedChat[]>();
  for (const row of rows) {
    const list = byGroup.get(row.group_id) ?? [];
    list.push({ clientName: row.client_name, chatId: row.chat_id });
    byGroup.set(row.group_id, list);
  }
  return Array.from(byGroup.entries())
    .map(([groupId, members]) => ({ groupId, members }))
    .filter((g) => g.members.length >= 2);
};

const ensureSchemaAndMigrate = async (db: IDatabase): Promise<void> => {
  await db.run(
    `CREATE TABLE IF NOT EXISTS bridge_v2 (group_id TEXT NOT NULL, client_name TEXT NOT NULL, chat_id TEXT NOT NULL, PRIMARY KEY (client_name, chat_id))`,
  );
  await db.run(`CREATE INDEX IF NOT EXISTS bridge_v2_group_index ON bridge_v2 (group_id)`);

  const legacyTable = await db.get<{ name: string }>(`SELECT name FROM sqlite_master WHERE type = 'table' AND name = 'bridge'`);
  if (!legacyTable) return;

  const legacyRows = await db.all<{ from_client: string; from_chat_id: string; to_client: string; to_chat_id: string }>(
    `SELECT from_client, from_chat_id, to_client, to_chat_id FROM bridge`,
  );
  const existingRows = await db.all<{ group_id: string; client_name: string; chat_id: string }>(
    `SELECT group_id, client_name, chat_id FROM bridge_v2`,
  );

  // Compute undirected connected components over existing bridge_v2 groups and legacy bridge edges
  const parent = new Map<string, string>();
  const find = (x: string): string => {
    let root = x;
    while (parent.get(root) !== root) root = parent.get(root)!;
    let cur = x;
    while (cur !== root) {
      const next = parent.get(cur)!;
      parent.set(cur, root);
      cur = next;
    }
    return root;
  };
  const ensureNode = (x: string) => {
    if (!parent.has(x)) parent.set(x, x);
  };
  const union = (a: string, b: string) => {
    ensureNode(a);
    ensureNode(b);
    const ra = find(a);
    const rb = find(b);
    if (ra !== rb) parent.set(rb, ra);
  };

  const existingGroupByNode = new Map<string, string>();
  const existingByGroup = new Map<string, string[]>();
  for (const row of existingRows) {
    const key = chatKey(row.client_name, row.chat_id);
    ensureNode(key);
    existingGroupByNode.set(key, row.group_id);
    const list = existingByGroup.get(row.group_id) ?? [];
    list.push(key);
    existingByGroup.set(row.group_id, list);
  }
  for (const members of existingByGroup.values()) {
    for (let i = 1; i < members.length; i++) union(members[0], members[i]);
  }

  for (const row of legacyRows) {
    if (!row.from_client || !row.from_chat_id || !row.to_client || !row.to_chat_id) continue;
    const a = chatKey(row.from_client, row.from_chat_id);
    const b = chatKey(row.to_client, row.to_chat_id);
    if (a === b) continue;
    union(a, b);
  }

  const components = new Map<string, string[]>();
  for (const node of parent.keys()) {
    const root = find(node);
    const list = components.get(root) ?? [];
    list.push(node);
    components.set(root, list);
  }

  for (const nodes of components.values()) {
    if (nodes.length < 2) continue;
    const reusedGroupId = nodes.map((n) => existingGroupByNode.get(n)).find(Boolean);
    const groupId = reusedGroupId ?? crypto.randomUUID();
    for (const node of nodes) {
      const { clientName, chatId } = parseChatKey(node);
      await db.run(
        `INSERT OR REPLACE INTO bridge_v2 (group_id, client_name, chat_id) VALUES (?, ?, ?)`,
        [groupId, clientName, chatId],
      );
    }
  }

  const hasBackup = await db.get<{ name: string }>(`SELECT name FROM sqlite_master WHERE type = 'table' AND name = 'bridge_legacy'`);
  if (hasBackup) {
    await db.run(`DROP TABLE bridge`);
  } else {
    await db.run(`ALTER TABLE bridge RENAME TO bridge_legacy`);
  }

  const groups = await queryAllGroups(db);
  lastMigrationReport = { legacyRowCount: legacyRows.length, groups };
  console.log(`[Database] Migrated legacy bridge table (${legacyRows.length} rows) into ${groups.length} bridge_v2 group(s)`);
};

export const init = async (): Promise<void> => {
  await withBridgeTransaction(ensureSchemaAndMigrate);
  initialized = true;
};

export const consumeLastMigrationReport = (): BridgeMigrationReport | undefined => {
  const report = lastMigrationReport;
  lastMigrationReport = undefined;
  return report;
};

export const formatBridgeMigrationReport = async (
  report: BridgeMigrationReport,
  resolveTitle?: (clientName: string, chatId: string) => Promise<string | undefined>,
  maxChunkChars = 1400,
): Promise<string[]> => {
  const header = `[BridgeV2] 已完成 bridge -> bridge_v2 迁移（处理旧记录 ${report.legacyRowCount} 条，共 ${report.groups.length} 个桥接组）`;
  if (report.groups.length === 0) return [`${header}：未生成有效桥接组`];

  const blocks = await Promise.all(
    report.groups.map(async (group, idx) => {
      const memberLines = await Promise.all(
        group.members.map(async (m) => {
          const title = resolveTitle ? await resolveTitle(m.clientName, m.chatId).catch(() => undefined) : undefined;
          return `  - ${m.clientName}: ${m.chatId}${title ? `「${title}」` : ''}`;
        }),
      );
      return `桥接组 #${idx + 1}（${group.members.length} 个会话，ID: ${group.groupId.slice(0, 8)}）：\n${memberLines.join('\n')}`;
    }),
  );

  const chunks: string[] = [];
  let current = `${header}：\n`;
  const pushPiece = (piece: string) => {
    const next = current ? `${current}\n${piece}` : piece;
    if (current && next.length > maxChunkChars) {
      chunks.push(current.trimEnd());
      current = `[BridgeV2] 迁移桥接组列表（续）：\n${piece}`;
    } else {
      current = next;
    }
  };
  for (const block of blocks) {
    if (block.length <= maxChunkChars - 40) {
      pushPiece(block);
    } else {
      for (const line of block.split('\n')) pushPiece(line);
    }
  }
  if (current) chunks.push(current.trimEnd());
  return chunks;
};

const ensureInitialized = async (): Promise<void> => {
  if (!initialized) await init();
};

const queryGroupMembers = async (db: IDatabase, groupId: string): Promise<BridgedChat[]> =>
  (
    await db.all<{ client_name: string; chat_id: string }>(
      `SELECT client_name, chat_id FROM bridge_v2 WHERE group_id = ? ORDER BY client_name, chat_id`,
      [groupId],
    )
  ).map((row) => ({ clientName: row.client_name, chatId: row.chat_id }));

export const getBridgedChats = async (clientName: string, chatId: string): Promise<BridgedChat[]> => {
  await ensureInitialized();
  const db = await getDatabase();
  const rows = await db.all<{ client_name: string; chat_id: string }>(
    `SELECT b2.client_name, b2.chat_id
     FROM bridge_v2 b1
     JOIN bridge_v2 b2 ON b1.group_id = b2.group_id
     WHERE b1.client_name = ? AND b1.chat_id = ?
       AND NOT (b2.client_name = ? AND b2.chat_id = ?)
     ORDER BY b2.client_name, b2.chat_id`,
    [clientName, chatId, clientName, chatId],
  );
  return rows.map((row) => ({ clientName: row.client_name, chatId: row.chat_id }));
};

export const getBridgeGroup = async (clientName: string, chatId: string): Promise<BridgeGroup | undefined> => {
  await ensureInitialized();
  const db = await getDatabase();
  const row = await db.get<{ group_id: string }>(
    `SELECT group_id FROM bridge_v2 WHERE client_name = ? AND chat_id = ?`,
    [clientName, chatId],
  );
  if (!row) return undefined;
  const members = await queryGroupMembers(db, row.group_id);
  if (members.length < 2) return undefined;
  return { groupId: row.group_id, members };
};

export const registerBridge = async (
  aClient: string,
  aChatId: string,
  bClient: string,
  bChatId: string,
): Promise<RegisterBridgeResult | undefined> => {
  if (aClient === bClient && aChatId === bChatId) return undefined;
  await ensureInitialized();
  return await withBridgeTransaction(async (db) => {
    const rowA = await db.get<{ group_id: string }>(
      `SELECT group_id FROM bridge_v2 WHERE client_name = ? AND chat_id = ?`,
      [aClient, aChatId],
    );
    const rowB = await db.get<{ group_id: string }>(
      `SELECT group_id FROM bridge_v2 WHERE client_name = ? AND chat_id = ?`,
      [bClient, bChatId],
    );

    let groupId: string;
    let merged = false;
    let alreadyInSameGroup = false;

    if (!rowA && !rowB) {
      groupId = crypto.randomUUID();
      await db.run(`INSERT INTO bridge_v2 (group_id, client_name, chat_id) VALUES (?, ?, ?)`, [groupId, aClient, aChatId]);
      await db.run(`INSERT INTO bridge_v2 (group_id, client_name, chat_id) VALUES (?, ?, ?)`, [groupId, bClient, bChatId]);
    } else if (rowA && !rowB) {
      groupId = rowA.group_id;
      await db.run(`INSERT INTO bridge_v2 (group_id, client_name, chat_id) VALUES (?, ?, ?)`, [groupId, bClient, bChatId]);
    } else if (!rowA && rowB) {
      groupId = rowB.group_id;
      await db.run(`INSERT INTO bridge_v2 (group_id, client_name, chat_id) VALUES (?, ?, ?)`, [groupId, aClient, aChatId]);
    } else if (rowA!.group_id === rowB!.group_id) {
      groupId = rowA!.group_id;
      alreadyInSameGroup = true;
    } else {
      groupId = rowA!.group_id;
      await db.run(`UPDATE bridge_v2 SET group_id = ? WHERE group_id = ?`, [groupId, rowB!.group_id]);
      merged = true;
    }

    const members = await queryGroupMembers(db, groupId);
    return { groupId, merged, alreadyInSameGroup, members };
  });
};

export const removeBridge = async (clientName: string, chatId: string): Promise<RemoveBridgeResult> => {
  await ensureInitialized();
  return await withBridgeTransaction(async (db) => {
    const row = await db.get<{ group_id: string }>(
      `SELECT group_id FROM bridge_v2 WHERE client_name = ? AND chat_id = ?`,
      [clientName, chatId],
    );
    if (!row) return { removed: false, dissolved: false };
    await db.run(`DELETE FROM bridge_v2 WHERE client_name = ? AND chat_id = ?`, [clientName, chatId]);
    const remaining = await db.get<{ cnt: number }>(`SELECT COUNT(*) AS cnt FROM bridge_v2 WHERE group_id = ?`, [row.group_id]);
    let dissolved = false;
    if ((remaining?.cnt ?? 0) < 2) {
      await db.run(`DELETE FROM bridge_v2 WHERE group_id = ?`, [row.group_id]);
      dissolved = true;
    }
    return { removed: true, dissolved };
  });
};

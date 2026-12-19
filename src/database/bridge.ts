import { getDatabase } from '.';

export const init = async () => {
  const db = await getDatabase();
  await db.run(
    `CREATE TABLE IF NOT EXISTS bridge (from_client TEXT NOT NULL, from_chat_id TEXT NOT NULL, to_client TEXT NOT NULL, to_chat_id TEXT NOT NULL)`,
  );
  await db.run(`CREATE INDEX IF NOT EXISTS bridge_index ON bridge (from_client, from_chat_id)`);
};

export const getUnidirectionalBridgesByChat = async (fromClient: string, fromChatId: string) =>
  (
    await (
      await getDatabase()
    ).all(`SELECT * FROM bridge WHERE from_client = ? AND from_chat_id = ?`, [fromClient, fromChatId])
  ).map((b) => ({ toClient: b.to_client, toChatId: b.to_chat_id }));

export const getBidirectionalBridgesByChat = async (clientName: string, chatId: string) =>
  (
    await (
      await getDatabase()
    ).all(`SELECT * FROM bridge WHERE from_client = ? AND from_chat_id = ? OR to_client = ? AND to_chat_id = ?`, [
      clientName,
      chatId,
      clientName,
      chatId,
    ])
  ).map((b) => ({
    fromClient: b.from_client,
    fromChatId: b.from_chat_id,
    toClient: b.to_client,
    toChatId: b.to_chat_id,
  }));

export const registerUnidirectionalBridge = async (
  fromClient: string,
  fromChatId: string,
  toClient: string,
  toChatId: string,
) => {
  const db = await getDatabase();
  const params = [fromClient, fromChatId, toClient, toChatId];
  if (
    await db.get(
      `SELECT * FROM bridge WHERE from_client = ? AND from_chat_id = ? AND to_client = ? AND to_chat_id = ?`,
      params,
    )
  )
    return;
  await db.run(`INSERT INTO bridge (from_client, from_chat_id, to_client, to_chat_id) VALUES (?, ?, ?, ?)`, params);
};

export const registerBidirectionalBridge = async (a: string, ac: string, b: string, bc: string) => {
  await registerUnidirectionalBridge(a, ac, b, bc);
  await registerUnidirectionalBridge(b, bc, a, ac);
};

export const removeUnidirectionalBridge = async (fromClient: string, fromChatId: string) =>
  (await getDatabase()).run(`DELETE FROM bridge WHERE from_client = ? AND from_chat_id = ?`, [fromClient, fromChatId]);

export const removeBidirectionalBridge = async (clientName: string, chatId: string) =>
  (await getDatabase()).run(
    `DELETE FROM bridge WHERE from_client = ? AND from_chat_id = ? OR to_client = ? AND to_chat_id = ?`,
    [clientName, chatId, clientName, chatId],
  );

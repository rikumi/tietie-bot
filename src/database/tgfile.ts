import { getDatabase } from '.';

export const init = async () => {
  await (
    await getDatabase()
  ).run(`CREATE TABLE IF NOT EXISTS tgfile (file_unique_id TEXT PRIMARY KEY, file_id TEXT NOT NULL)`);
};

export const setTelegramFileId = async (fileUniqueId: string, latestFileId: string) => {
  await (
    await getDatabase()
  ).run(`INSERT OR REPLACE INTO tgfile (file_unique_id, file_id) VALUES (?, ?)`, [fileUniqueId, latestFileId]);
};

export const getTelegramFileId = async (fileUniqueId: string) =>
  (await (await getDatabase()).get(`SELECT * FROM tgfile WHERE file_unique_id = ?`, [fileUniqueId]))?.file_id;

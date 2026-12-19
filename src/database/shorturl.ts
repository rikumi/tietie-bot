import crypto from 'crypto';
import { getDatabase } from '.';
import { getServerRoot } from '../config';

export const init = async () => {
  await (await getDatabase()).run(`CREATE TABLE IF NOT EXISTS short_url (id TEXT PRIMARY KEY, url TEXT NOT NULL)`);
};

export const createShortUrl = async (url: string) => {
  const db = await getDatabase();
  let id = '';
  for (let i = 0; ; i++) {
    id = crypto.createHash('sha256').update(`${url}|${i}`).digest('hex').substring(0, 8).toLowerCase();
    const exists = await getOriginalUrl(id);
    if (!exists) {
      await db.run(`INSERT INTO short_url (id, url) VALUES (?, ?)`, [id, url]);
      break;
    }
    if (exists === url) break;
  }
  return `${getServerRoot()}/s/${id}`;
};

export const getOriginalUrl = async (id: string) =>
  (await (await getDatabase()).get(`SELECT * FROM short_url WHERE id = ?`, [id]))?.url;

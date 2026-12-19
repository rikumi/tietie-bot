import { getDatabase } from '.';

export const init = async () => {
  await (
    await getDatabase()
  ).run(`CREATE TABLE IF NOT EXISTS drinks (id INTEGER PRIMARY KEY, name TEXT NOT NULL, group_id INT NOT NULL)`);
};

export const checkDrinks = async (names: string[], groupId: string) =>
  (await getDatabase()).all(
    `SELECT name FROM drinks WHERE name IN (${names.map(() => '?').join(', ')}) AND group_id = ?`,
    [...names, groupId],
  );

export const addDrink = async (names: string[], groupId: string) => {
  const db = await getDatabase();
  return await Promise.all(
    names.map((name) => db.run(`INSERT INTO drinks (name, group_id) VALUES (?, ?)`, [name, groupId])),
  );
};

export const pickDrink = async (groupId: string) => {
  const db = await getDatabase();
  const count = (await db.get(`SELECT count(*) FROM drinks WHERE group_id = ?`, [groupId]))['count(*)'];
  if (count === 0) return;
  return (
    await db.get(`SELECT name FROM drinks WHERE group_id = ? LIMIT 1 OFFSET ?`, [
      groupId,
      Math.floor(Math.random() * count),
    ])
  ).name;
};

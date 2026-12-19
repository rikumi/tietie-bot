import path from 'path';
import fs from 'fs';

export interface IDatabase {
  run(sql: string, params?: any[]): Promise<number>;
  get<T = any>(sql: string, params?: any[]): Promise<T | undefined>;
  all<T = any>(sql: string, params?: any[]): Promise<T[]>;
  prepare(sql: string): Promise<{
    run(params?: any[]): Promise<number>;
    get<T = any>(params?: any[]): Promise<T | undefined>;
    all<T = any>(params?: any[]): Promise<T[]>;
    finalize(): Promise<void>;
  }>;
}

const norm = (params?: any[]) =>
  (params ?? []).map((v) => (v === undefined ? null : typeof v === 'boolean' ? Number(v) : v));
const plain = <T>(row: T | undefined): T | undefined => (row && typeof row === 'object' ? { ...row } : row);

const openNodeSqlite = async (dbPath: string): Promise<IDatabase> => {
  // @ts-ignore built-in node:sqlite available in Node 22.5+
  const { DatabaseSync } = await import('node:sqlite');
  const rawDb = new DatabaseSync(dbPath);
  const wrap = (stmt: any) => ({
    run: async (p?: any[]) => Number(stmt.run(...norm(p))?.changes ?? 0),
    get: async <T = any>(p?: any[]) => plain(stmt.get(...norm(p)) as T | undefined),
    all: async <T = any>(p?: any[]) => (stmt.all(...norm(p)) as T[]).map((r) => plain(r) as T),
    finalize: async () => {},
  });
  return {
    run: (sql, p) => wrap(rawDb.prepare(sql)).run(p),
    get: (sql, p) => wrap(rawDb.prepare(sql)).get(p),
    all: (sql, p) => wrap(rawDb.prepare(sql)).all(p),
    prepare: async (sql) => wrap(rawDb.prepare(sql)),
  };
};

const dbPath = path.resolve(__dirname, '../../database.db');
const dbPromise = (async (): Promise<IDatabase> => {
  try {
    // @ts-ignore
    const { Database } = await import('sqlite-async');
    return await Database.open(dbPath);
  } catch (e: any) {
    console.warn('[Database] sqlite-async unavailable, falling back to node:sqlite:', e?.message ?? e);
    return await openNodeSqlite(dbPath);
  }
})();

export const getDatabase = () => dbPromise;

const SQL_IDENT_RE = /^[a-zA-Z_][a-zA-Z0-9_]*$/;
const SQL_TYPE_RE = /^(?:TEXT|INT|INTEGER|REAL|BLOB)$/i;

export const createToggleTable = (table: string, cols: [string, string][], defaultEnabled = false) => {
  if (
    !SQL_IDENT_RE.test(table) ||
    cols.length === 0 ||
    cols.some(([c, t]) => !SQL_IDENT_RE.test(c) || !SQL_TYPE_RE.test(t))
  ) {
    throw new Error(`Invalid SQL toggle table definition: ${table}`);
  }
  const names = cols.map(([c]) => c);
  const where = names.map((c) => `${c} = ?`).join(' AND ');
  return {
    init: async () => {
      const db = await getDatabase();
      await db.run(
        `CREATE TABLE IF NOT EXISTS ${table} (${cols.map(([c, t]) => `${c} ${t} NOT NULL`).join(', ')}, enabled INT NOT NULL)`,
      );
    },
    set: async (keys: string[], isEnabled: boolean) => {
      const db = await getDatabase();
      const exists = await db.get(`SELECT * FROM ${table} WHERE ${where}`, keys);
      if (exists) await db.run(`UPDATE ${table} SET enabled = ? WHERE ${where}`, [+isEnabled, ...keys]);
      else
        await db.run(
          `INSERT INTO ${table} (${names.join(', ')}, enabled) VALUES (${names.map(() => '?').join(', ')}, ?)`,
          [...keys, +isEnabled],
        );
    },
    isEnabled: async (keys: string[]) => {
      const db = await getDatabase();
      const record = await db.get(`SELECT enabled FROM ${table} WHERE ${where}`, keys);
      return defaultEnabled ? !record || !!record.enabled : Boolean(record && record.enabled);
    },
  };
};

fs.readdirSync(__dirname).forEach((fileName) => {
  if (fileName === path.basename(__filename) || !fileName.endsWith('.ts')) return;
  import(path.resolve(__dirname, fileName)).then(({ init }) => init?.());
});

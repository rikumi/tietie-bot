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
  }>
}

const normalizeParams = (params?: any[]): any[] => {
  if (!params) return [];
  return params.map((value) => {
    if (value === undefined) return null;
    if (typeof value === 'boolean') return Number(value);
    return value;
  });
};

const toPlainRow = <T>(row: T | undefined): T | undefined => {
  if (row && typeof row === 'object') {
    return { ...row };
  }
  return row;
};

const openNodeSqlite = async (dbPath: string): Promise<IDatabase> => {
  // @ts-ignore built-in node:sqlite available in Node 22.5+ / Node 26
  const { DatabaseSync } = await import('node:sqlite');
  const rawDb = new DatabaseSync(dbPath);

  return {
    async run(sql: string, params?: any[]): Promise<number> {
      const result = rawDb.prepare(sql).run(...normalizeParams(params));
      return Number(result?.changes ?? 0);
    },
    async get<T = any>(sql: string, params?: any[]): Promise<T | undefined> {
      const row = rawDb.prepare(sql).get(...normalizeParams(params)) as T | undefined;
      return toPlainRow(row);
    },
    async all<T = any>(sql: string, params?: any[]): Promise<T[]> {
      const rows = rawDb.prepare(sql).all(...normalizeParams(params)) as T[];
      return rows.map((row) => toPlainRow(row) as T);
    },
    async prepare(sql: string) {
      const stmt = rawDb.prepare(sql);
      return {
        async run(params?: any[]): Promise<number> {
          const result = stmt.run(...normalizeParams(params));
          return Number(result?.changes ?? 0);
        },
        async get<T = any>(params?: any[]): Promise<T | undefined> {
          return toPlainRow(stmt.get(...normalizeParams(params)) as T | undefined);
        },
        async all<T = any>(params?: any[]): Promise<T[]> {
          return (stmt.all(...normalizeParams(params)) as T[]).map((row) => toPlainRow(row) as T);
        },
        async finalize(): Promise<void> {},
      };
    },
  };
};

const dbPath = path.resolve(__dirname, '../../database.db');

const dbPromise = (async (): Promise<IDatabase> => {
  try {
    // @ts-ignore
    const { Database } = await import('sqlite-async');
    const db: IDatabase = await Database.open(dbPath);
    return db;
  } catch (e: any) {
    console.warn('[Database] sqlite-async unavailable, falling back to node:sqlite:', e?.message ?? e);
    return await openNodeSqlite(dbPath);
  }
})();

export const getDatabase = () => dbPromise;

fs.readdirSync(__dirname).forEach((fileName) => {
  if (fileName === __filename) return;
  const file = path.resolve(__dirname, fileName);
  if (!/\.ts$/.test(file)) return;
  import(file).then(({ init }) => init?.());
});

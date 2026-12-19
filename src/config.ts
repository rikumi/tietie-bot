import fs from 'fs';
import path from 'path';

const config = JSON.parse(fs.readFileSync(path.resolve(__dirname, '../config.json'), 'utf8')) as any;
export const getServerRoot = () => {
  const host: string = config.server?.host ?? '';
  return /^https?:/.test(host) ? host : `https://${host}`;
};
export default config;

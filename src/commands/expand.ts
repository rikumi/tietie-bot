import { GenericMessage } from '../clients/base';

export const USAGE = `<字符串...> 展开参数中的花括号组合，每种组合输出一行`;

function expand(str: string): string[] {
  const start = str.indexOf('{');
  if (start === -1) return [str];
  let depth = 0,
    end = -1;
  for (let i = start; i < str.length; i++) {
    if (str[i] === '{') depth++;
    else if (str[i] === '}' && --depth === 0) {
      end = i;
      break;
    }
  }
  if (end === -1) return [str];
  const [prefix, inner, suffix] = [str.slice(0, start), str.slice(start + 1, end), str.slice(end + 1)];
  const alts: string[] = [];
  let cur = '',
    d = 0;
  for (const ch of inner) {
    if (ch === '{') {
      d++;
      cur += ch;
    } else if (ch === '}') {
      d--;
      cur += ch;
    } else if (ch === ',' && d === 0) {
      alts.push(cur);
      cur = '';
    } else cur += ch;
  }
  alts.push(cur);
  if (alts.length <= 1) return expand(suffix).map((s) => `${prefix}{${inner}}${s}`);
  return alts.flatMap((alt) => expand(alt + suffix).map((s) => prefix + s));
}

export const handleSlashCommand = async (message: GenericMessage) => {
  const input = message.text.trim().split(/\s+/).slice(1).join(' ');
  return input ? expand(input).join('\n') : `用法：/expand ${USAGE}`;
};

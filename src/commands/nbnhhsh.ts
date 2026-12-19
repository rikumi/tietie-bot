import { GenericMessage } from '../clients/base';

interface NbnhhshEntry {
  name: string;
  trans?: string[];
}

export const handleSlashCommand = async (message: GenericMessage) => {
  const text = message.messageReplied?.text ?? message.text.replace(/^\S+/, '');
  const res = await fetch('https://lab.magiconch.com/api/nbnhhsh/guess', {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify({ text }),
  });
  const data = (await res.json()) as NbnhhshEntry[];
  return data
    .filter((k): k is NbnhhshEntry & { trans: string[] } => Array.isArray(k.trans))
    .map(({ name, trans }) => `${name}: ${trans.join(', ')}`).join('\n') || 'bn';
};

import path from 'path';
import cp from 'child_process';
import { getUpdateReceivers } from 'src/database/update';
import defaultClientSet from 'src/clients';

const cwd = path.resolve(__dirname, '..');
const exec = (command: string) =>
  new Promise<string>((resolve, reject) => cp.exec(command, { cwd }, (err, stdout) => (err ? reject(err) : resolve(String(stdout)))));

export const getCurrentBranchName = async () => (await exec('git branch --show-current')).trim();

export const unsafeUpdateBot = async (
  branch?: string,
  onPullFinished?: (pullResult: string) => Promise<void>,
  onBranchSwitched?: (pullResult: string, switchBranchResult: string) => Promise<void>,
) => {
  await exec('git stash');
  const pullResult = await exec('git pull');
  await onPullFinished?.(pullResult);
  if (pullResult.trim() === 'Already up to date.') return;
  if (branch && /^[\w/]+$/.test(branch)) await onBranchSwitched?.(pullResult, await exec(`git switch ${branch}`));
  cp.spawnSync('pnpm', ['i'], { cwd });
  cp.spawn('npm', ['run', 'restart'], { cwd }).unref();
};

export const notifyAllUpdateReceivers = async (title: string, content = '') => {
  const receivers = await getUpdateReceivers();
  await Promise.all(
    receivers.map((r) =>
      defaultClientSet
        .sendBotMessage({
          clientName: r.clientName,
          chatId: r.chatId,
          text: `${title}\n\n${content}`.trim(),
          entities: [{ type: 'bold' as const, offset: 0, length: Buffer.from(title, 'utf16le').length / 2 }],
        })
        .catch((e) => console.error(`[Update] Failed to notify ${r.clientName}:${r.chatId}`, e)),
    ),
  );
};

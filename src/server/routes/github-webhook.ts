import { IncomingMessage, ServerResponse } from 'http';
import { getStreamContent } from 'src/utils/stream';
import { getCurrentBranchName, notifyAllUpdateReceivers, unsafeUpdateBot } from 'src/utils/update';

export const ROUTE = '/github-webhook';
export default async (req: IncomingMessage, res: ServerResponse) => {
  const body = JSON.parse((await getStreamContent(req)).toString('utf-8'));
  console.log('/github-webhook', req.headers, JSON.stringify(body, null, 2));
  if ((req.headers['X-GitHub-Event'] || req.headers['x-github-event']) !== 'push') return;
  const { ref, commits, head_commit: headCommit } = body;
  const changelog = commits.map((c: any) => c.message.split('\n')[0]).join('\n');
  if (ref === `refs/heads/${await getCurrentBranchName()}` && !headCommit?.message?.includes('skip ci')) {
    await notifyAllUpdateReceivers('tietie-bot 正在接收更新：', changelog).catch((e) =>
      console.warn('/github-webhook notifyAllUpdateReceivers failed:', e),
    );
    unsafeUpdateBot();
  }
  res.writeHead(200).end();
};

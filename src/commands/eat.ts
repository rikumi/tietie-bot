import { GenericMessage } from 'src/clients/base';
import { getMyFoods, pickFood, setMyFoods } from 'src/database/foods';
import { fetch } from 'undici';

const MAX_FOODS_PER_USER = 10;
export const USAGE = `[foods] | list | clear 随机选择一种食物或设置/查询自己推荐的食物，每位用户不可超过 ${MAX_FOODS_PER_USER} 个选项`;
const fmtFoods = (items: { name: string; count: number }[]) =>
  items.map(({ name, count }) => (count <= 1 ? name : `${name}(*${count})`)).join(', ');

export const handleSlashCommand = async (message: GenericMessage) => {
  const content = message.text.trim().split(/\s+/).slice(1);
  if (!content.length) {
    const r = await pickFood(message.chatId);
    return r
      ? `猜你想吃：${r.name} (${r.count} 次推荐)`
      : `本会话还未添加任何食物，每人可使用 /eat [foods] 推荐最多 ${MAX_FOODS_PER_USER} 个。`;
  }
  if (content[0] === 'list') {
    const list = fmtFoods(await getMyFoods(message.chatId, message.userId));
    return list
      ? `你推荐了以下食物（排名不分先后，多次重复可提高出现概率）：\n${list}`
      : `你还未在本会话内推荐你喜爱的食物，使用 /eat [foods] 设置最多 ${MAX_FOODS_PER_USER} 个。`;
  }
  if (content[0] === 'clear') {
    await setMyFoods([], message.chatId, message.userId);
    return '已成功清除你推荐的食物。';
  }
  if (content.length > MAX_FOODS_PER_USER) return `每位用户在本会话内不可推荐超过 ${MAX_FOODS_PER_USER} 种食物。`;
  const failures = (
    await Promise.all(
      content.map(async (name) =>
        (await fetch(`https://zh.wikipedia.org/wiki/${encodeURIComponent(name)}`)).status >= 400 ? name : null,
      ),
    )
  ).filter(Boolean);
  if (failures.length) return `以下词条未在维基百科收录，如果你想吃它，不妨去创建个词条：\n${failures.join(', ')}`;
  await setMyFoods(content, message.chatId, message.userId);
  return `已成功重置你推荐的食物：（排名不分先后，多次重复可提高出现概率）：\n${fmtFoods(await getMyFoods(message.chatId, message.userId))}`;
};

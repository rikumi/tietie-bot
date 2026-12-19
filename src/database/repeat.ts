import { createToggleTable } from '.';

const store = createToggleTable('repeat', [
  ['client_name', 'TEXT'],
  ['chat_id', 'TEXT'],
]);
export const init = store.init;
export const setRepeatEnabled = (clientName: string, chatId: string, isEnabled: boolean) =>
  store.set([clientName, chatId], isEnabled);
export const isRepeatEnabled = (clientName: string, chatId: string) => store.isEnabled([clientName, chatId]);

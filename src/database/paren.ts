import { createToggleTable } from '.';

const store = createToggleTable('paren', [
  ['client_name', 'TEXT'],
  ['chat_id', 'TEXT'],
]);
export const init = store.init;
export const setParenEnabled = (clientName: string, chatId: string, isEnabled: boolean) =>
  store.set([clientName, chatId], isEnabled);
export const isParenEnabled = (clientName: string, chatId: string) => store.isEnabled([clientName, chatId]);

import { createToggleTable } from '.';

const store = createToggleTable(
  'tietie',
  [
    ['client_name', 'TEXT'],
    ['chat_id', 'TEXT'],
  ],
  true,
);
export const init = store.init;
export const setTietieEnabled = (clientName: string, chatId: string, isEnabled: boolean) =>
  store.set([clientName, chatId], isEnabled);
export const isTietieEnabled = (clientName: string, chatId: string) => store.isEnabled([clientName, chatId]);

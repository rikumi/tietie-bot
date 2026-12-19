import { createToggleTable, getDatabase } from '.';

const store = createToggleTable('update_receiver', [
  ['client_name', 'TEXT'],
  ['chat_id', 'TEXT'],
]);
export const init = store.init;
export const setUpdateReceiverEnabled = (clientName: string, chatId: string, isEnabled: boolean) =>
  store.set([clientName, chatId], isEnabled);
export const isUpdateReceiverEnabled = (clientName: string, chatId: string) => store.isEnabled([clientName, chatId]);
export const getUpdateReceivers = async () =>
  (await getDatabase()).all(`SELECT client_name clientName, chat_id chatId FROM update_receiver WHERE enabled = 1`, []);

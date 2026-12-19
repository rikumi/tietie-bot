import { createToggleTable } from '.';

const store = createToggleTable('autodel', [['user_id', 'INT']]);
export const init = store.init;
export const setAutodelEnabled = (userId: string, isEnabled: boolean) => store.set([userId], isEnabled);
export const isAutodelEnabled = (userId: string) => store.isEnabled([userId]);

import { createToggleTable } from '.';

const store = createToggleTable('discord_webhook', [['chat_id', 'TEXT']], true);
export const init = store.init;
export const setDiscordWebhookEnabled = (chatId: string, isEnabled: boolean) => store.set([chatId], isEnabled);
export const isDiscordWebhookEnabled = (chatId: string) => store.isEnabled([chatId]);

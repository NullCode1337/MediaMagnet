import { settings } from "$lib/stores/settings.svelte";

export const uiState = $state({
  innerWidth: 0,
  innerHeight: 0,
  isMaximized: false,
  headlessMode: false,
  activeTab: "home" as "downloads" | "home" | "settings",
  settingsListTick: 0,

  returnToSettingsList() {
    this.settingsListTick += 1;
  },

  get showCustom() {
    return settings.config?.custom_titlebar ?? true;
  },

  get headless() {
    return this.headlessMode && !this.isMaximized;
  },
});

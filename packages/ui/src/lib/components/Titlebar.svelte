<script lang="ts">
  import {
    X,
    Minus,
    Plus,
    Expand,
    Copy,
    Square,
    Maximize2,
  } from "@lucide/svelte";
  import { uiState } from "$lib/stores/store.svelte";
  import { settings } from "$lib/stores/settings.svelte";
  import { transport } from "$lib/stores/transport.svelte";
  import { onMount, tick } from "svelte";
  import logo from "$lib/assets/favicon.png";

  let { currentPlatform = "windows" }: { currentPlatform?: string } = $props();

  const appWindow = transport.window;
  const barType = $derived(settings.config?.custom_titlebar_type || "system");
  const isMac = $derived(
    barType === "mac" || (barType === "system" && currentPlatform === "macos"),
  );

  let syncSeq = 0;
  let busy = false;
  let pendingRestore = false;

  async function syncWindowState() {
    const seq = ++syncSeq;
    const max = await appWindow.isMaximized();
    if (seq !== syncSeq) return;
    uiState.isMaximized = max;
    if (busy) return;

    if (max && uiState.headlessMode) {
      uiState.headlessMode = false;
      pendingRestore = true;
      await appWindow.setAlwaysOnTop(false);
    } else if (!max && pendingRestore && !uiState.headlessMode) {
      pendingRestore = false;
      await appWindow.setSize(800, 650);
      await appWindow.center();
    }
  }

  let lastResizeAt = 0;
  let shield: HTMLDivElement | null = null;

  const nextPaint = () =>
    Promise.race([
      new Promise<void>((r) =>
        requestAnimationFrame(() => requestAnimationFrame(() => r())),
      ),
      new Promise<void>((r) => setTimeout(r, 100)),
    ]);

  async function raiseShield() {
    if (shield) return;
    shield = document.createElement("div");
    shield.setAttribute("aria-hidden", "true");
    shield.style.cssText =
      "position:fixed;inset:0;z-index:2147483647;background:var(--background,#000);pointer-events:none;";
    document.body.appendChild(shield);
    await nextPaint(); // make sure the opaque buffer is committed before resizing
  }

  function dropShield() {
    shield?.remove();
    shield = null;
  }

  function settle(min = 200, max = 700, quiet = 100) {
    return new Promise<void>((resolve) => {
      const start = performance.now();
      const check = () => {
        const now = performance.now();
        if (
          now - start >= max ||
          (now - start >= min && now - lastResizeAt >= quiet)
        ) {
          resolve();
          return;
        }
        setTimeout(check, 16);
      };
      check();
    });
  }

  async function headless() {
    if (busy) return;
    busy = true;
    try {
      await raiseShield();
      if (!uiState.headlessMode) {
        // Query fresh; uiState.isMaximized may lag behind the OS.
        if (await appWindow.isMaximized()) await appWindow.unmaximize();
        uiState.isMaximized = false;
        pendingRestore = false;
        await appWindow.setAlwaysOnTop(true);
        await appWindow.setSize(200, 200);
        await settle();
        uiState.headlessMode = true;
      } else {
        await appWindow.setAlwaysOnTop(false);
        await appWindow.setSize(800, 650);
        await settle();
        await appWindow.center();
        uiState.headlessMode = false;
      }
      await tick();
      await nextPaint();
    } finally {
      dropShield();
      busy = false;
      void syncWindowState();
    }
  }

  onMount(() => {
    const unlisten = appWindow.onResized(() => {
      lastResizeAt = performance.now();
      syncWindowState();
    });
    syncWindowState();
    return unlisten;
  });
</script>

{#if uiState.showCustom}
  <div
    data-tauri-drag-region
    data-titlebar
    class="h-10 w-full bg-sidebar flex items-center shrink-0 select-none border-b pointer-events-auto! z-9999"
    class:px-4={isMac}
  >
    <div
      class="flex items-center gap-3 px-4 pointer-events-none"
      class:px-4={!isMac}
      class:ml-auto={isMac}
    >
      <img src={logo} alt="logo" class="w-5 h-5" />
      {#if !uiState.headless}
        <span
          class="text-xs font-medium text-muted-foreground tracking-wider"
        >
          MediaMagnet
        </span>
      {/if}
    </div>

    {#if !isMac}
      <div class="flex h-full ml-auto">
        <button
          onclick={headless}
          class="inline-flex items-center justify-center w-10 h-full hover:bg-muted transition-colors"
          aria-label={uiState.headless ? "Restore" : "Minimize"}
        >
          {#if uiState.headless}
            <Maximize2 size={14} />
          {:else}
            <Minus size={14} />
          {/if}
        </button>

        {#if !uiState.headless}
          <button
            onclick={() => appWindow.toggleMaximize()}
            class="inline-flex items-center justify-center w-10 h-full hover:bg-muted transition-colors"
            aria-label={uiState.isMaximized ? "Restore" : "Maximize"}
          >
            {#if uiState.isMaximized}
              <Copy size={12} />
            {:else}
              <Square size={12} />
            {/if}
          </button>
        {/if}

        <button
          onclick={() => appWindow.close()}
          class="inline-flex items-center justify-center w-12 h-full hover:bg-destructive hover:text-white transition-colors"
          aria-label="Close"
        >
          <X size={16} />
        </button>
      </div>
    {:else}
      <div class="flex items-center gap-2 group/traffic order-first">
        <button
          onclick={() => appWindow.close()}
          class="w-3 h-3 rounded-full bg-[#ff5f56] border border-[#e0443e] flex items-center justify-center relative active:brightness-75 transition-all text-[#4c0002]"
          aria-label="Close"
        >
          <span
            class="opacity-0 group-hover/traffic:opacity-100 transition-opacity pointer-events-none flex items-center justify-center"
          >
            <X size={8} strokeWidth={4} />
          </span>
        </button>

        <button
          onclick={headless}
          class="w-3 h-3 rounded-full bg-[#ffbd2e] border border-[#dea123] flex items-center justify-center relative active:brightness-75 transition-all text-[#5c3e00]"
          aria-label={uiState.headless ? "Restore" : "Minimize"}
        >
          <span
            class="opacity-0 group-hover/traffic:opacity-100 transition-opacity pointer-events-none flex items-center justify-center"
          >
            {#if uiState.headless}
              <Plus size={8} strokeWidth={4} />
            {:else}
              <Minus size={8} strokeWidth={4} />
            {/if}
          </span>
        </button>

        {#if !uiState.headless}
          <button
            onclick={() => appWindow.toggleMaximize()}
            class="w-3 h-3 rounded-full bg-[#27c93f] border border-[#1a9c2b] flex items-center justify-center relative active:brightness-75 transition-all text-[#004d05]"
            aria-label="Maximize"
          >
            <span
              class="opacity-0 group-hover/traffic:opacity-100 transition-opacity pointer-events-none flex items-center justify-center rotate-45"
            >
              <Expand size={7} strokeWidth={3.5} />
            </span>
          </button>
        {:else}
          <div class="w-3 h-3" aria-hidden="true"></div>
        {/if}
      </div>
    {/if}
  </div>
{/if}

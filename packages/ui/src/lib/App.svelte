<script lang="ts">
  import { onMount } from "svelte";
  import { SvelteMap, SvelteSet } from "svelte/reactivity";
  import { ModeWatcher, mode } from "mode-watcher";
  import { randomId } from "@mediamagnet/api";
  import type {
    DownloadOptions,
    DownloadTask,
    HistoryItem,
    PendingDownload,
    TransportEvent,
  } from "@mediamagnet/api";

  import { Button } from "$lib/components/ui/button";
  import * as Dialog from "$lib/components/ui/dialog";
  import Input from "$lib/components/ui/input/input.svelte";

  import { Clipboard, Play, Plus } from "@lucide/svelte";

  import AddTask from "$lib/components/AddTask.svelte";
  import Sidebar from "$lib/components/Sidebar.svelte";
  import WebHome from "$lib/components/WebHome.svelte";
  import Downloader from "$lib/components/Downloader.svelte";
  import DownloaderCard from "$lib/components/DownloaderCard.svelte";
  import Settings from "$lib/components/Settings.svelte";
  import Titlebar from "$lib/components/Titlebar.svelte";

  import logo from "$lib/assets/favicon.png";
  import { uiState } from "$lib/stores/store.svelte";
  import { extractUrls } from "./utils";
  import { settings } from "$lib/stores/settings.svelte";
  import { transport } from "$lib/stores/transport.svelte";
  import { updater } from "$lib/stores/updater.svelte";
  import { toast, Toaster } from "svelte-sonner";

  // eslint-disable-next-line svelte/prefer-writable-derived
  let isCollapsed = $state(false);
  let urlInput = $state("");
  let urlInputEl = $state<HTMLInputElement | null>(null);
  let addTaskOpen = $state(false);
  let diskUsage = $state(0);
  let currentPlatform = $state("");
  let hour24 = $state(false);

  const isWebLayout = $derived(
    transport.kind === "http" && uiState.innerWidth >= 640,
  );

  let tasks = $state<DownloadTask[]>([]);
  let history = $state<HistoryItem[]>([]);
  const cancelled = new SvelteMap<string, { url: string; task?: DownloadTask }>();
  const cancelling = new SvelteSet<string>();

  let failedOpen = $state(false);
  let failedUrls = $state<string[]>([]);
  let pendingReady = $state(false);
  let savedPendingKey = "";

  let anyDownloading = $derived(tasks.some((t) => t.isDownloading));
  let headlessProgress = $derived(
    tasks.length === 0
      ? 0
      : tasks.reduce((sum, t) => sum + t.progress, 0) / tasks.length,
  );

  let mobileTabIndex = $derived.by(() => {
    switch (uiState.activeTab) {
      case "home":
        return 0;
      case "downloads":
        return 1;
      case "settings":
        return 2;
      default:
        return 1;
    }
  });

  function updateTask(id: string, patch: Partial<DownloadTask>) {
    // Events also arrive for jobs owned by other tabs.
    const task = tasks.find((t) => t.id === id);
    if (task) Object.assign(task, patch);
  }

  function removeTask(id: string) {
    tasks = tasks.filter((t) => t.id !== id);
  }

  async function startDownload(
    input: string,
    existingId?: string,
    options?: DownloadOptions,
  ): Promise<string | null> {
    const matches = transport.extractUrls
      ? await transport.extractUrls(input)
      : extractUrls(input);

    if (!matches || matches.length === 0) {
      await transport.notify("No valid URLs found in input");
      return "No valid URLs found in input";
    }

    for (const url of matches) {
      const isDuplicate = tasks.some((t) => t.url === url && t.isDownloading);
      if (isDuplicate) {
        await transport.notify(`Already downloading: ${url}`);
        continue;
      }

      const paused = !existingId
        ? tasks.find((t) => t.url === url && t.isPaused)
        : undefined;
      if (paused) {
        if (!options) {
          await resumeDownload(paused.id);
          continue;
        }
        await transport.cancel(paused.id, paused.url).catch(() => {});
        removeTask(paused.id);
      } else if (!existingId) {
        tasks = tasks.filter(
          (t) => t.url !== url || t.isDownloading || t.isPaused,
        );
      }

      const id = existingId || randomId();

      if (existingId) {
        updateTask(id, {
          isDownloading: true,
          isPaused: false,
          status: "Resuming…",
          error: null,
        });
      } else {
        tasks = [
          ...tasks,
          {
            id,
            url: url,
            status: "Queued…",
            progress: 0,
            isDownloading: true,
            isPaused: false,
            error: null,
            backend: options?.backend ?? null,
            overrides: options?.overrides ?? null,
          },
        ];
      }

      try {
        if (existingId && transport.resume) await transport.resume(existingId);
        else await transport.download(url, id, options);
      } catch (e) {
        const error = String(e);
        updateTask(id, {
          error,
          isDownloading: false,
          isPaused: false,
          status: "Error",
        });
        window.setTimeout(() => removeTask(id), 2000);
        return error;
      }

      if (uiState.innerWidth >= 640) uiState.activeTab = "downloads";
    }

    return null;
  }

  async function addTasks(
    urls: string[],
    options: DownloadOptions,
  ): Promise<string | null> {
    for (const url of urls) {
      const failure = await startDownload(url, undefined, options);
      if (failure) return failure;
    }
    return null;
  }

  async function retryDownload(url: string, options?: DownloadOptions) {
    await startDownload(url, undefined, options);
  }

  /** A browser reload loses the task list; the host still knows its jobs. */
  async function restoreJobs() {
    if (!transport.listJobs) return;
    try {
      const jobs = await transport.listJobs();
      const active = jobs
        .filter((job) => job.state === "running" || job.state === "paused")
        .filter((job) => !tasks.some((task) => task.id === job.id))
        .map<DownloadTask>((job) => ({
          id: job.id,
          url: job.url,
          status: job.state === "paused" ? "Paused" : "Downloading…",
          progress: 0,
          isDownloading: job.state === "running",
          isPaused: job.state === "paused",
          error: null,
          backend: null,
          overrides: null,
        }));
      if (active.length > 0) tasks = [...active, ...tasks];
    } catch (err) {
      console.error("[MediaMagnet] failed to restore jobs:", err);
    }
  }

  /** Offers the URLs that failed before the last desktop restart. */
  async function checkFailedDownloads() {
    if (transport.kind !== "desktop" || !transport.pendingFailedDownloads) return;
    try {
      const all = await transport.pendingFailedDownloads();
      if (all.length === 0) return;
      const urls = all.filter((u) => !tasks.some((t) => t.url === u));
      if (urls.length === 0) {
        await transport.clearFailedDownloads?.();
        return;
      }
      failedUrls = urls;
      failedOpen = true;
    } catch (err) {
      console.error("[MediaMagnet] failed to load failed downloads:", err);
    }
  }

  async function resolveFailedDownloads(download: boolean) {
    const urls = failedUrls;
    failedOpen = false;
    try {
      if (download && urls.length > 0) await addTasks(urls, {});
    } finally {
      try {
        await transport.clearFailedDownloads?.();
      } catch (err) {
        console.error("[MediaMagnet] failed to clear failed downloads:", err);
      }
    }
  }

  /** Restarts jobs that were still downloading or restores paused jobs on launch. */
  async function restorePendingDownloads() {
    if (transport.kind !== "desktop" || !transport.pendingDownloads) {
      pendingReady = true;
      return;
    }
    try {
      const jobs = await transport.pendingDownloads();
      const pending = jobs.filter(
        (job) => job.url && !tasks.some((task) => task.url === job.url),
      );
      let activeCount = 0;
      for (const job of pending) {
        if (job.paused) {
          tasks = [
            ...tasks,
            {
              id: randomId(),
              url: job.url,
              status: "Paused",
              progress: 0,
              isDownloading: false,
              isPaused: true,
              error: null,
              backend: job.backend ?? null,
              overrides: job.overrides ?? null,
            },
          ];
          continue;
        }
        activeCount += 1;
        await startDownload(job.url, undefined, {
          backend: job.backend ?? null,
          overrides: job.overrides ?? null,
        });
      }
      if (activeCount > 0) {
        toast(
          `Resuming ${activeCount} download${activeCount === 1 ? "" : "s"}…`,
        );
      }
    } catch (err) {
      console.error("[MediaMagnet] failed to restore downloads:", err);
    } finally {
      pendingReady = true;
    }
  }

  const activePending = $derived(
    tasks
      .filter((task) => task.isDownloading || task.isPaused)
      .map((task) => ({
        url: task.url,
        backend: task.backend ?? null,
        overrides: task.overrides ?? null,
        paused: task.isPaused,
      })),
  );
  const activePendingKey = $derived(JSON.stringify(activePending));

  $effect(() => {
    const key = activePendingKey;
    if (
      !pendingReady ||
      transport.kind !== "desktop" ||
      !transport.savePendingDownloads ||
      key === savedPendingKey
    ) {
      return;
    }
    savedPendingKey = key;
    const jobs = $state.snapshot(activePending) as PendingDownload[];
    void transport
      .savePendingDownloads(jobs)
      .catch((err) =>
        console.error("[MediaMagnet] failed to save pending downloads:", err),
      );
  });

  onMount(() => {
    void (async () => {
      await restoreJobs();
      await restorePendingDownloads();
      await checkFailedDownloads();
    })();
  });

  async function pasteOrDownload() {
    const fromClip = !urlInput;
    try {
      const src = fromClip ? (await transport.readClipboard())?.trim() : urlInput;
      await startDownload(src);
      urlInput = "";
    } catch (err) {
      await transport.notify(err instanceof Error ? err.message : String(err));
      if (fromClip) urlInputEl?.focus();
    }
  }

  async function pauseDownload(id: string) {
    try {
      await transport.pause(id);
      updateTask(id, {
        isPaused: true,
        isDownloading: false,
        status: "Paused",
      });
    } catch (err) {
      await transport.notify("Failed to pause: " + err);
    }
  }

  async function resumeDownload(id: string) {
    const task = tasks.find((t) => t.id === id);
    if (task) {
      await startDownload(task.url, id, {
        backend: task.backend ?? null,
        overrides: task.overrides ?? null,
      });
    }
  }

  function scheduleCancelledCleanup(
    id: string,
    entry: { url: string; task?: DownloadTask },
    delayMs = 5000,
  ) {
    window.setTimeout(() => {
      if (cancelled.get(id) === entry) cancelled.delete(id);
    }, delayMs);
  }

  async function cancelDownload(id: string, url: string) {
    if (cancelling.has(id)) return;
    cancelling.add(id);
    const task = tasks.find((t) => t.id === id);
    const entry = { url: task?.url ?? url, task };
    cancelled.set(id, entry);
    removeTask(id);
    try {
      await transport.cancel(id, url);
    } catch (err) {
      await transport.notify("Failed to cancel: " + err);
    } finally {
      cancelling.delete(id);
      scheduleCancelledCleanup(id, entry, 30000);
    }
  }

  async function stopAllDownloads() {
    const targets = tasks.filter((t) => t.isDownloading || t.isPaused);
    const entries: Array<[string, { url: string; task?: DownloadTask }]> = [];
    for (const t of targets) {
      const entry = { url: t.url, task: t };
      cancelled.set(t.id, entry);
      cancelling.add(t.id);
      entries.push([t.id, entry]);
      removeTask(t.id);
    }
    try {
      await transport.cancelAll();
    } catch (err) {
      await transport.notify("Failed to stop all: " + err);
    } finally {
      for (const [id, entry] of entries) {
        cancelling.delete(id);
        scheduleCancelledCleanup(id, entry, 30000);
      }
    }
  }

  function addToHistory(
    url: string,
    status: "success" | "error",
    error?: string,
    source?: DownloadTask,
    id?: string,
    files?: string[],
  ) {
    history = [
      {
        id: id ?? source?.id,
        url,
        name: url,
        timestamp: new Date().toLocaleTimeString(undefined, {
          hour: "numeric",
          minute: "2-digit",
          hourCycle: hour24 ? "h23" : "h12",
        }),
        status,
        error,
        files,
        backend: source?.backend ?? null,
        overrides: source?.overrides ?? null,
      },
      ...history,
    ].slice(0, 20);
  }

  function handleEvent(event: TransportEvent) {
    switch (event.type) {
      case "notification":
        toast(event.message);
        break;

      case "download-started":
        updateTask(event.id, {
          isDownloading: true,
          isPaused: false,
          error: null,
        });
        break;

      case "download-progress":
        updateTask(event.id, { progress: event.value });
        break;

      case "download-status":
        if (!tasks.find((t) => t.id === event.id)?.isPaused) {
          updateTask(event.id, { status: event.value });
        }
        break;

      case "download-error": {
        const cancelledInfo = cancelled.get(event.id);
        const task = tasks.find((t) => t.id === event.id) ?? cancelledInfo?.task;
        const isCancelled =
          cancelled.has(event.id) ||
          event.value.trim().toLowerCase() === "download cancelled";
        if (isCancelled) {
          const url = task?.url ?? cancelledInfo?.url ?? event.id;
          const entry = { url, task };
          cancelled.set(event.id, entry);
          history = history.filter((item) => item.id !== event.id);
          addToHistory(url, "error", "Download cancelled", task, event.id);
          removeTask(event.id);
          scheduleCancelledCleanup(event.id, entry);
          return;
        }
        if (task?.isPaused) return;
        updateTask(event.id, {
          error: event.value,
          isDownloading: false,
          status: "Error",
        });
        addToHistory(task?.url ?? event.id, "error", event.value, task, event.id);
        window.setTimeout(() => removeTask(event.id), 2000);
        break;
      }

      case "download-finished": {
        const cancelledInfo = cancelled.get(event.id);
        if (cancelledInfo) {
          removeTask(event.id);
          scheduleCancelledCleanup(event.id, cancelledInfo);
          return;
        }
        const task = tasks.find((t) => t.id === event.id);
        if (task?.isPaused) return;
        if (task) {
          addToHistory(
            task.url,
            "success",
            undefined,
            task,
            undefined,
            event.files ?? [],
          );
        }
        updateTask(event.id, {
          isDownloading: false,
          status: "Complete",
          progress: 100,
        });
        removeTask(event.id);
        break;
      }

      case "download-state":
        if (event.value === "paused") {
          updateTask(event.id, { isDownloading: false, isPaused: true });
        } else if (event.value === "finished") {
          const task = tasks.find((t) => t.id === event.id);
          history = history.filter(
            (item) => item.id !== event.id && (!task || item.url !== task.url),
          );
          removeTask(event.id);
        }
        break;
    }
  }

  async function updateDiskSpace() {
    try {
      diskUsage = await transport.freeSpace();
    } catch (err) {
      toast("Disk fetch failed: " + err);
    }
  }

  async function autoUpdateBackends() {
    const id = toast.loading("Updating backends…");
    try {
      const result = await transport.updateTools();
      if (result.ok) {
        toast.success("Backends updated", { id });
      } else {
        toast.error("Backend update failed", {
          id,
          description: result.error,
        });
      }
    } catch (e) {
      toast.error("Backend update failed", {
        id,
        description: e instanceof Error ? e.message : String(e),
      });
    }
  }

  const refreshClock = () => {
    void transport
      .uses24HourClock()
      .then((value) => (hour24 = value))
      .catch(() => {});
  };

  onMount(() => {
    currentPlatform = transport.platform();
    // Re-read on focus so a changed system toggle applies to new entries.
    refreshClock();
    window.addEventListener("focus", refreshClock);
    const cleanupClock = () => window.removeEventListener("focus", refreshClock);

    // The browser has no storage figure to show; only the desktop sidebar does.
    if (transport.kind !== "desktop") return cleanupClock;
    void updater.start();
    if (settings.config?.auto_update_backends) void autoUpdateBackends();
    updateDiskSpace();
    const interval = setInterval(updateDiskSpace, 60000);
    return () => {
      cleanupClock();
      clearInterval(interval);
    };
  });

  $effect(() => {
    isCollapsed = uiState.innerWidth < 1024;
  });

  $effect(() => {
    if (uiState.innerWidth >= 640 && uiState.activeTab === "home") {
      uiState.activeTab = "downloads";
    }
  });

  $effect(() => transport.subscribe(handleEvent));

  $effect(() => {
    const targetTheme = mode.current;
    if (!targetTheme) return;
    const dark = targetTheme === "dark";
    if (settings.config && settings.config.dark_mode !== dark) {
      void settings.update({ dark_mode: dark });
    }
  });
</script>

<ModeWatcher />

<svelte:window
  bind:innerWidth={uiState.innerWidth}
  bind:innerHeight={uiState.innerHeight}
/>

<Toaster
  theme={mode.current === "dark" ? "dark" : "light"}
  expand={false}
  position="bottom-right"
  toastOptions={{
    style:
      "background: var(--toast-bg); color: var(--toast-text); border: 1px solid var(--toast-border);",
  }}
/>

<div
  class="flex flex-col h-dvh w-full bg-background text-foreground overflow-hidden"
  style="padding-top: env(safe-area-inset-top); padding-bottom: env(safe-area-inset-bottom); padding-left: env(safe-area-inset-left); padding-right: env(safe-area-inset-right);"
>
  {#if transport.kind === "desktop"}
    <div class="relative z-100">
      <Titlebar {currentPlatform} />
    </div>
  {/if}

  <AddTask bind:open={addTaskOpen} {addTasks} />

  <Dialog.Root bind:open={failedOpen}>
    <Dialog.Content class="sm:max-w-2xl gap-0 bg-sidebar">
      <Dialog.Header class="pb-4">
        <Dialog.Title class="pr-10 text-base font-bold">
          Resume failed downloads?
        </Dialog.Title>
        <Dialog.Description class="text-sm text-muted-foreground">
          {failedUrls.length} download{failedUrls.length === 1 ? "" : "s"} failed
          before the last restart. Download {failedUrls.length === 1
            ? "it"
            : "them"} now?
        </Dialog.Description>
      </Dialog.Header>

      <div
        class="max-h-64 select-text overflow-y-auto rounded-xl bg-muted/50 px-3 py-2.5 scrollbar-thin"
      >
        <ul class="flex flex-col gap-1.5">
          {#each failedUrls as url (url)}
            <li
              class="break-all font-mono text-xs leading-relaxed text-foreground"
            >
              {url}
            </li>
          {/each}
        </ul>
      </div>

      <Dialog.Footer
        class="mt-5 gap-2 border-t-0 bg-transparent mx-0 mb-0 p-0"
      >
        <Button
          variant="outline"
          class="rounded-xl cursor-pointer"
          onclick={() => resolveFailedDownloads(false)}
        >
          Don't download
        </Button>
        <Button
          class="rounded-xl cursor-pointer"
          onclick={() => resolveFailedDownloads(true)}
        >
          Download {failedUrls.length === 1 ? "it" : "all"}
        </Button>
      </Dialog.Footer>
    </Dialog.Content>
  </Dialog.Root>

  {#if uiState.headless}
    <div class="relative flex items-center justify-center h-full w-full">
      <svg
        class="absolute w-32 h-32 -rotate-90 transition-transform duration-500 {anyDownloading
          ? 'animate-[spin_4s_linear_infinite]'
          : ''}"
      >
        <circle
          cx="64"
          cy="64"
          r="58"
          fill="transparent"
          stroke="currentColor"
          stroke-width="4"
          class="text-muted/20"
        />
        <circle
          cx="64"
          cy="64"
          r="58"
          fill="transparent"
          stroke="currentColor"
          stroke-width="4"
          stroke-dasharray="364.4"
          stroke-dashoffset={364.4 - (364.4 * headlessProgress) / 100}
          class="text-primary transition-all duration-300 ease-out"
          stroke-linecap="round"
        />
      </svg>

      <Button
        onclick={pasteOrDownload}
        class="w-30 h-30 rounded-full shadow-2xl transition-all z-10 cursor-pointer {anyDownloading
          ? 'scale-90'
          : 'hover:scale-105'}"
      >
        {#if anyDownloading}
          <Plus class="size-8" />
        {:else}
          <Clipboard class="size-8" />
        {/if}
      </Button>
    </div>
  {:else if isWebLayout}
    <WebHome
      bind:urlInput
      bind:urlInputEl
      onSubmit={pasteOrDownload}
      {tasks}
      bind:history
      pauseTask={pauseDownload}
      resumeTask={resumeDownload}
      cancelTask={cancelDownload}
      {stopAllDownloads}
      {retryDownload}
      onAddTask={() => (addTaskOpen = true)}
    />
  {:else}
    <div class="flex flex-1 w-full min-h-0 overflow-hidden relative">
      {#if transport.kind === "desktop"}
        <Sidebar
          bind:isCollapsed
          {diskUsage}
          {currentPlatform}
          onAddTask={() => (addTaskOpen = true)}
        />
      {:else}
        <!-- the website navigates from the top bar; keep the mobile pill -->
        <div class="contents sm:hidden">
          <Sidebar
            bind:isCollapsed
            {diskUsage}
            {currentPlatform}
            onAddTask={() => (addTaskOpen = true)}
          />
        </div>
      {/if}

      <main
        class="flex flex-col h-full w-full max-h-full min-h-0 bg-background text-foreground overflow-hidden"
      >
        <header
          class="hidden sm:flex h-20 items-center px-8 bg-background/50 sticky top-0 z-10 gap-4 shrink-0
            {transport.kind === 'http' ? 'justify-center' : ''}"
        >
          <div
            class="flex items-center gap-2 px-2 {transport.kind === 'http'
              ? 'w-full max-w-2xl'
              : 'flex-1 max-w-full mx-auto sm:max-w-5xl'}"
          >
            <div class="relative flex-1">
              <form
                onsubmit={(e) => {
                  e.preventDefault();
                  pasteOrDownload();
                }}
              >
                <Input
                  placeholder="Enter URL"
                  bind:ref={urlInputEl}
                  bind:value={urlInput}
                  class="pr-10 h-11 bg-muted/30 focus-visible:ring-1"
                />
              </form>
            </div>

            <Button
              onclick={pasteOrDownload}
              class="h-11 bg-primary px-6 gap-2 cursor-pointer hover:bg-primary/80"
            >
              {#if urlInput === ""}
                <Clipboard size={16} />
                Paste
              {:else}
                <Play size={16} />
                Download
              {/if}
            </Button>
          </div>
        </header>

        <div class="flex-1 w-full overflow-hidden relative min-h-0">
          <div
            class="sm:hidden w-full h-full flex transition-transform duration-300 ease-out"
            style="transform: translateX(-{mobileTabIndex * 100}%);"
          >
            <div
              class="w-full h-full shrink-0 overflow-y-auto px-6 pt-4 pb-32 flex flex-col"
            >
              <div class="my-auto w-full flex flex-col">
                <div
                  class="max-w-md mx-auto w-full flex flex-col items-center gap-3"
                >
                  <div
                    class="flex flex-row items-center justify-center gap-2 w-full"
                  >
                    <img
                      src={logo}
                      alt="logo"
                      class="w-12 h-12 object-contain"
                    />
                    <h2
                      class="text-2xl font-bold tracking-tight text-foreground leading-none"
                    >
                      MediaMagnet
                    </h2>
                  </div>

                  <div class="w-full flex items-center gap-2">
                    <form
                      onsubmit={(e) => {
                        e.preventDefault();
                        pasteOrDownload();
                      }}
                      class="flex-1"
                    >
                      <Input
                        placeholder="Enter URL"
                        bind:value={urlInput}
                        bind:ref={urlInputEl}
                        class="h-12 bg-muted/40 focus-visible:ring-1 text-sm rounded-xl w-full"
                      />
                    </form>
                    <Button
                      variant="secondary"
                      onclick={pasteOrDownload}
                      class="h-12 w-12 bg-primary text-primary-foreground shrink-0 rounded-xl shadow-md flex items-center justify-center"
                    >
                      {#if urlInput === ""}
                        <Clipboard size={18} />
                      {:else}
                        <Play size={18} />
                      {/if}
                    </Button>
                  </div>
                </div>

                {#if tasks.length > 0}
                  <div class="max-w-md mx-auto w-full mt-6">
                    <DownloaderCard
                      {tasks}
                      pauseTask={pauseDownload}
                      resumeTask={resumeDownload}
                      cancelTask={cancelDownload}
                    />
                  </div>
                {/if}
              </div>
            </div>

            <div
              class="w-full h-full max-h-full shrink-0 overflow-y-auto p-6 pb-32"
            >
              <div class="max-w-5xl mx-auto w-full">
                <Downloader
                  {tasks}
                  bind:history
                  showTasks={false}
                  pauseTask={pauseDownload}
                  resumeTask={resumeDownload}
                  cancelTask={cancelDownload}
                  {stopAllDownloads}
                  {retryDownload}
                />
              </div>
            </div>

            <div
              class="w-full h-full max-h-full shrink-0 overflow-hidden bg-background"
            >
              <Settings isCollapsed={true} />
            </div>
          </div>

          <div
            class="hidden sm:block w-full h-full p-8 overflow-y-auto overflow-x-hidden scrollbar-thin pb-12"
          >
            <div class="max-w-full w-full flex flex-col gap-8 mx-auto">
              <Downloader
                {tasks}
                bind:history
                pauseTask={pauseDownload}
                resumeTask={resumeDownload}
                cancelTask={cancelDownload}
                {stopAllDownloads}
                {retryDownload}
              />
            </div>
          </div>
        </div>
      </main>
    </div>
  {/if}
</div>

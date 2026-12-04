<script lang="ts">
  import Section from "$lib/components/Settings/parts/SECTION.svelte";
  import FileEditor from "$lib/components/FileEditor.svelte";
  import { Button } from "$lib/components/ui/button";
  import { transport } from "$lib/stores/transport.svelte";
  import { onMount } from "svelte";
  import { toast } from "svelte-sonner";
  import * as Icons from "@lucide/svelte";

  // Cookie jars live in the desktop's local store or the browser's localStorage;
  // the server keeps none. Only the desktop can reveal a file on disk.
  const isDesktop = transport.kind === "desktop";

  let cookieDomain = $state("");
  let cookieRawContent = $state("");
  let savedCookies = $state<Record<string, string>>({});

  let editorOpen = $state(false);
  let editorDomain = $state("");
  let editorPath = $state("");
  let editorValue = $state("");

  async function loadCookies() {
    try {
      savedCookies = await transport.getCookies();
    } catch (e) {
      console.error(e);
    }
  }

  async function importCookie() {
    try {
      const selected = await transport.open({
        multiple: false,
        filters: [
          { name: "Cookie Files", extensions: ["txt", "json", "cookies"] },
        ],
      });
      if (selected) {
        cookieRawContent = await transport.readTextFile(selected);
        const file = selected.split(/[\\/]/).pop() ?? "";
        cookieDomain = file
          .replace(/\.(txt|json|cookies)$/i, "")
          .replace(/^www\./i, "")
          .toLowerCase();
        toast("Added cookie information to editor");
      }
    } catch (e) {
      toast("Failed to import cookie: " + e);
    }
  }

  function isCookie(content: string): { valid: boolean; error?: string } {
    const trimmed = content.trim();
    if (!trimmed)
      return { valid: false, error: "Cookie content cannot be empty" };
    if (trimmed.startsWith("[") || trimmed.startsWith("{")) {
      try {
        const parsed: unknown = JSON.parse(trimmed);
        const items = Array.isArray(parsed)
          ? parsed
          : parsed && typeof parsed === "object" && "cookies" in parsed
            ? (parsed as { cookies: unknown }).cookies
            : [parsed];
        const ok =
          Array.isArray(items) &&
          items.length > 0 &&
          items.every(
            (c) =>
              c &&
              typeof c === "object" &&
              ("domain" in c || "name" in c),
          );
        return ok
          ? { valid: true }
          : { valid: false, error: "JSON contains no valid cookie entries" };
      } catch (e) {
        return { valid: false, error: String(e) };
      }
    }
    const ok = trimmed.split(/\r?\n/).some((line) => {
      const s = line.trim();
      if (!s) return false;
      if (s.startsWith("#") && !s.toLowerCase().startsWith("#httponly_"))
        return false;
      return line.split("\t").length === 7;
    });
    if (ok) return { valid: true };
    return {
      valid: false,
      error: "Content must be valid JSON or Netscape format",
    };
  }

  // Cookie files are matched against URLs by name, so "." must survive: the store
  // only rewrites separators that could escape the cookie directory.
  function saveCookieDomain(domain: string): string {
    return domain.trim().toLowerCase().replace(/[\\/]/g, "");
  }

  // The SPA keeps cookies in localStorage and reports bare names, not paths;
  // file actions are only meaningful for a real desktop file.
  function cookieFile(path: string): string | null {
    return isDesktop && /[\\/]/.test(path) ? path : null;
  }

  async function saveCookies() {
    const v = isCookie(cookieRawContent);
    if (!v.valid) {
      toast("Failed to save cookie: " + v.error);
      return;
    }
    try {
      await transport.saveCookie(saveCookieDomain(cookieDomain), {
        type: "Content",
        value: cookieRawContent,
      });
      cookieDomain = "";
      cookieRawContent = "";
      await loadCookies();
    } catch (e) {
      toast("Failed to save cookie: " + e);
    }
  }

  async function openCookieFile(path: string) {
    try {
      await transport.openPath(path);
    } catch (e) {
      toast("Failed to open cookie file: " + e);
    }
  }

  async function copyText(text: string, message: string) {
    try {
      await transport.writeClipboard(text);
      toast(message);
    } catch (e) {
      toast("Failed to copy: " + e);
    }
  }

  async function copyCookieContent(path: string) {
    try {
      await transport.writeClipboard(await transport.getCookieContent(path));
      toast("Cookie content copied");
    } catch (e) {
      toast("Failed to copy cookie content: " + e);
    }
  }

  async function openCookieEditor(domain: string, path: string) {
    try {
      const content = await transport.getCookieContent(path);
      editorDomain = domain;
      editorPath = path;
      editorValue = content;
      editorOpen = true;
    } catch (e) {
      toast("Failed to open cookie file: " + e);
    }
  }

  async function saveCookieEditor(next: string) {
    const v = isCookie(next);
    if (!v.valid) throw new Error(v.error ?? "Invalid cookie content");
    await transport.saveCookie(editorDomain, { type: "Content", value: next });
    await loadCookies();
    toast("Cookie saved");
  }

  async function deleteCookie(domain: string, path: string) {
    const ok = await transport.ask(`Delete cookies for ${domain}?`, {
      title: "MediaMagnet",
      kind: "warning",
      okLabel: "Delete",
      cancelLabel: "Cancel",
    });
    if (ok) {
      await transport.deleteCookie(path);
      await loadCookies();
    }
  }

  async function clearAllCookies() {
    const ok = await transport.ask("Delete ALL cookies?", {
      title: "WARNING",
      kind: "warning",
      okLabel: "Delete",
      cancelLabel: "Cancel",
    });
    if (ok) {
      await transport.clearCookies();
      await loadCookies();
    }
  }

  onMount(loadCookies);
</script>

{#snippet importIcon()}<Icons.FileUp size={14} />{/snippet}
{#snippet trashIcon()}<Icons.Trash2 size={14} />{/snippet}
{#snippet openFileIcon()}<Icons.FolderOpen size={14} />{/snippet}
{#snippet copyPathIcon()}<Icons.Link2 size={14} />{/snippet}
{#snippet copyContentIcon()}<Icons.ClipboardCopy size={14} />{/snippet}
{#snippet cookieIcon()}<Icons.Cookie size={16} />{/snippet}
{#snippet cookieEmptyIcon()}<Icons.Cookie size={28} />{/snippet}

{#snippet cookieEditorNode()}
  <div class="flex flex-col gap-2.5 px-4 py-4">
    <label for="cookie_content" class="flex flex-col gap-0.5">
      <span class="text-sm font-medium leading-5">Cookie Content</span>
    </label>
    <textarea
      id="cookie_content"
      bind:value={cookieRawContent}
      class="flex min-h-32 w-full resize-y rounded-xl border border-transparent bg-background/70
             px-3.5 py-2.5 font-mono text-xs leading-relaxed text-foreground overscroll-contain
             ring-1 ring-border/40 placeholder:text-muted-foreground/60
             focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring/50"
      placeholder={"[ { 'domain': '.google.com', ... } ]  or  # Netscape format..."}
    ></textarea>
    <Button
      class="mt-1 h-11 w-full cursor-pointer rounded-xl"
      disabled={!cookieDomain || !cookieRawContent}
      onclick={saveCookies}
    >
      Save Cookie
    </Button>
  </div>
{/snippet}

<Section
  config={{
    title: "Cookies",

    headerActions: [
      {
        label: "Import",
        variant: "outline",
        onclick: importCookie,
        icon: importIcon,
      },
      {
        label: "Clear",
        variant: "destructive",
        onclick: clearAllCookies,
        icon: trashIcon,
      },
    ],

    sections: [
      {
        label: "Add Cookie",
        items: [
          {
            type: "input",
            id: "cookie_domain",
            label: "Domain",
            value: cookieDomain,
            onchange: (v: string) => (cookieDomain = v),
            placeholder: "google",
            monospace: true,
          },
          { type: "custom", node: cookieEditorNode },
        ],
      },

      {
        label: "Active Cookies",
        items: [
          {
            type: "list",
            emptyMessage: "No cookies saved",
            emptyIcon: cookieEmptyIcon,
            entries: Object.entries(savedCookies).map(([domain, path]) => {
              const file = cookieFile(path);
              return {
                id: domain,
                label: domain.toUpperCase(),
                icon: cookieIcon,
                onclick: () => openCookieEditor(domain, path),
                actions: [
                  ...(file
                    ? [
                        {
                          label: "Open file",
                          icon: openFileIcon,
                          onclick: () => openCookieFile(file),
                        },
                        {
                          label: "Copy file location",
                          icon: copyPathIcon,
                          onclick: () =>
                            copyText(file, "Cookie file location copied"),
                        },
                      ]
                    : []),
                  {
                    label: "Copy cookie content",
                    icon: copyContentIcon,
                    onclick: () => copyCookieContent(path),
                  },
                ],
                ondelete: () => deleteCookie(domain, path),
              };
            }),
          },
        ],
      },
    ],
  }}
/>

<FileEditor
  bind:open={editorOpen}
  title={editorDomain || "Cookie file"}
  subtitle={cookieFile(editorPath) ?? "Stored in this browser"}
  value={editorValue}
  onsave={saveCookieEditor}
/>
